//! Q06 历史版本迁移：旧版单文件配置、早期 JSONL/meta 会话、较早版本工作台 SQLite 完整升级。
//! 全部使用临时目录和临时 `DAJIEGUO_HOME`，不触碰真实用户数据。

use std::fs;
use std::path::PathBuf;
use std::sync::Once;

use djg_core::store::SessionStore;
use djg_core::{EventKind, FinishReason, SessionEvent};
use djg_plugins::AppPaths;
use djg_plugins::config::{Config, ConfigShard, ConfigStore};
use djg_plugins::store_jsonl::JsonlStore;
use djg_plugins::workbench::Workbench;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        ensure_isolated_home();
        let path =
            std::env::temp_dir().join(format!("djg-migration-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn ensure_isolated_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("djg-migration-env-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        // SAFETY: Once 保证每个测试进程只写一次该环境变量，且指向独立临时目录。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

const LEGACY_V1_CONFIG: &str = r#"[defaults]
provider = "relay"
model = "legacy-model"

[providers.relay]
name = "Legacy Relay"
protocol = "openai-chat"
base_url = "https://relay.example.com/v1"
api_key_env = "RELAY_API_KEY"

[[providers.relay.models]]
id = "legacy-model"

[agent]
max_steps = 42
custom_instructions = "legacy instructions"
auto_compact = true

[permissions]
allow = ["bash:pwd", "bash:ls"]

[sandbox]
network_access = false

[storage]
automatic = true
checkpoint_days = 12
archived_days = 30

[ui]
theme = "dark"
locale = "zh-CN"
"#;

#[test]
fn 旧版单文件_config_toml_自动拆分分片_备份保留且迁移幂等() {
    let temp = TempDir::new("config");
    let paths = AppPaths::at(temp.0.join("data-home"));
    paths.ensure().unwrap();
    fs::write(paths.config_file(), LEGACY_V1_CONFIG).unwrap();

    let expected: Config = toml_edit::de::from_str(LEGACY_V1_CONFIG).expect("legacy v1 config parses");
    assert_eq!(expected.storage.max_total_attachment_bytes, 0, "newer storage fields default to 0");
    assert_eq!(expected.agent.max_steps, 42);

    let store = ConfigStore::open(paths.clone());
    assert!(!store.is_migrated(), "opening legacy config must not migrate until write");
    assert_eq!(*store.get(), expected, "legacy config values load before migration");
    assert!(store.last_error().is_none());
    assert_eq!(store.config_paths(), vec![paths.config_file()]);

    // 首次写入触发正式自动迁移路径（闭包不修改任何字段，迁移前后配置应完全等价）。
    store.update(|_| ()).expect("first update migrates legacy config");
    assert!(store.is_migrated());
    assert_eq!(*store.get(), expected, "migrated config equals pre-migration config");
    assert_eq!(fs::read_to_string(paths.config_version_file()).unwrap(), "1\n");
    assert!(!paths.config_file().exists(), "legacy config.toml renamed away");
    assert_eq!(
        fs::read_to_string(paths.home.join("config.toml.v1.bak")).unwrap(),
        LEGACY_V1_CONFIG,
        "original v1 config preserved verbatim in backup"
    );
    for shard in ConfigShard::ALL {
        assert!(paths.config_shard_file(shard.file_name()).is_file(), "missing shard {}", shard.file_name());
    }
    assert!(fs::read_to_string(paths.config_shard_file("models.toml")).unwrap().contains("[providers.relay]"));
    assert!(fs::read_to_string(paths.config_shard_file("agent.toml")).unwrap().contains("max_steps = 42"));
    assert!(fs::read_to_string(paths.config_shard_file("security.toml")).unwrap().contains("network_access = false"));
    assert!(fs::read_to_string(paths.config_shard_file("app.toml")).unwrap().contains("checkpoint_days = 12"));
    assert!(fs::read_to_string(paths.config_shard_file("ui.toml")).unwrap().contains("theme = \"dark\""));

    let shard_bytes_before: Vec<Vec<u8>> =
        ConfigShard::ALL.iter().map(|id| fs::read(paths.config_shard_file(id.file_name())).unwrap()).collect();

    // 再次打开与再次迁移幂等：不产生新备份、不改写分片。
    assert!(!store.migrate().unwrap());
    let reopened = ConfigStore::open(paths.clone());
    assert!(reopened.is_migrated());
    assert_eq!(*reopened.get(), expected);
    assert!(!reopened.migrate().unwrap());
    let backup_count = fs::read_dir(&paths.home)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("config.toml.v1"))
        .count();
    assert_eq!(backup_count, 1, "idempotent reopen/migrate must not create extra backups");
    for (id, before) in ConfigShard::ALL.iter().zip(&shard_bytes_before) {
        assert_eq!(&fs::read(paths.config_shard_file(id.file_name())).unwrap(), before);
    }

    // 后续保存写入分片，分片字段名保持 snake_case，且 config.toml 不复活。
    reopened
        .update(|c| {
            c.agent.max_steps = 99;
            c.ui.sidebar_width = Some(321);
        })
        .unwrap();
    assert!(fs::read_to_string(paths.config_shard_file("agent.toml")).unwrap().contains("max_steps = 99"));
    assert!(fs::read_to_string(paths.config_shard_file("ui.toml")).unwrap().contains("sidebar_width = 321"));
    assert_eq!(
        fs::read(paths.config_shard_file("models.toml")).unwrap(),
        shard_bytes_before[0],
        "unrelated models shard not rewritten"
    );
    assert!(!paths.config_file().exists());

    let saved = ConfigStore::open(paths.clone()).get();
    assert_eq!(saved.agent.max_steps, 99);
    assert_eq!(saved.ui.sidebar_width, Some(321));
    let value = serde_json::to_value(saved.as_ref()).unwrap();
    assert_snake_case_keys(&value);
}

fn assert_snake_case_keys(value: &Value) {
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                assert!(
                    key.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
                    "non snake_case key found: {key}"
                );
                assert_snake_case_keys(child);
            }
        }
        Value::Array(items) => items.iter().for_each(assert_snake_case_keys),
        _ => {}
    }
}

#[test]
fn 旧版会话_jsonl_与_meta_缺新字段默认补齐_追加后旧行逐字节保留() {
    let temp = TempDir::new("jsonl");
    let dir = temp.0.join("sessions");
    fs::create_dir_all(&dir).unwrap();
    let store = JsonlStore::new(dir.clone()).unwrap();

    let id = "legacy-jsonl-1";
    let meta_json = json!({
        "id": id,
        "title": "旧版会话标题",
        "workspace": temp.0.join("workspace"),
        "created_at": "2025-01-05T10:00:00Z",
        "updated_at": "2025-01-05T10:05:00Z",
        "usage": {"input_tokens": 321, "output_tokens": 45}
    });
    fs::write(dir.join(format!("{id}.meta.json")), serde_json::to_vec_pretty(&meta_json).unwrap()).unwrap();

    // 早期 schema 事件：没有 run_id、queued_id、model、finish、timing，usage 只有 input/output_tokens，
    // tool_result 没有 is_error / duration_ms，turn_finished 没有 failure。
    let old_values = [
        json!({
            "seq": 1, "ts": "2025-01-05T10:00:01Z", "type": "user_message",
            "parts": [{"type": "text", "text": "旧问题：如何修改配置？"}]
        }),
        json!({
            "seq": 2, "ts": "2025-01-05T10:00:02Z", "type": "assistant_message",
            "text": "旧回答：修改 config.toml。", "usage": {"input_tokens": 100, "output_tokens": 20}
        }),
        json!({
            "seq": 3, "ts": "2025-01-05T10:00:03Z", "type": "tool_call",
            "call_id": "call_old_1", "name": "read", "arguments": {"path": "config.toml"},
            "tool_kind": "read", "summary": "read config.toml"
        }),
        json!({
            "seq": 4, "ts": "2025-01-05T10:00:04Z", "type": "tool_result",
            "call_id": "call_old_1", "name": "read", "content": "file body"
        }),
        json!({
            "seq": 5, "ts": "2025-01-05T10:00:05Z", "type": "turn_finished",
            "status": "done", "message": "完成"
        }),
    ];
    let mut log_bytes = Vec::new();
    for v in &old_values {
        serde_json::to_writer(&mut log_bytes, v).unwrap();
        log_bytes.push(b'\n');
    }
    fs::write(dir.join(format!("{id}.jsonl")), &log_bytes).unwrap();

    let (loaded_meta, events) = store.load(id).unwrap().expect("legacy session exists");
    assert!(!loaded_meta.storage_needs_repair, "valid legacy lines need no repair");
    assert_eq!(loaded_meta.title, "旧版会话标题");
    assert_eq!(loaded_meta.usage.input_tokens, 321);
    assert_eq!(loaded_meta.usage.cache_read_tokens, 0);
    assert!(loaded_meta.usage.cache_read_reported.is_none());
    assert!(loaded_meta.archived_at.is_none() && !loaded_meta.pinned && !loaded_meta.unread);
    assert_eq!(events.len(), 5);
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
    assert!(events.iter().all(|e| e.run_id.is_none()), "old events default run_id to None");
    assert!(matches!(&events[0].kind, EventKind::UserMessage { injected: false, queued_id: None, model: None, .. }));
    match &events[1].kind {
        EventKind::AssistantMessage { text, finish, usage: Some(u), model: None, timing: None, .. } => {
            assert_eq!(text, "旧回答：修改 config.toml。");
            assert_eq!(*finish, FinishReason::Stop);
            assert_eq!(u.input_tokens, 100);
            assert_eq!(u.output_tokens, 20);
            assert_eq!(u.cache_write_tokens, 0);
            assert_eq!(u.reasoning_tokens, 0);
            assert!(u.cache_read_reported.is_none());
        }
        other => panic!("unexpected second event: {other:?}"),
    }
    assert!(matches!(&events[3].kind, EventKind::ToolResult { is_error: false, duration_ms: 0, .. }));
    assert!(matches!(&events[4].kind, EventKind::TurnFinished { failure: None, .. }));

    let mut scanned = Vec::new();
    store.scan(id, &mut |e| scanned.push(e)).unwrap().unwrap();
    assert_eq!(scanned.len(), 5, "scan also restores all legacy messages");

    // 通过正式追加接口写一条含全部新字段的新事件，并保存更新后的 meta。
    let new_run_id = uuid::Uuid::new_v4();
    let new_event: SessionEvent = serde_json::from_value(json!({
        "seq": 6,
        "ts": "2025-01-05T10:10:00Z",
        "run_id": new_run_id,
        "type": "assistant_message",
        "text": "升级后追加的新回答",
        "finish": "stop",
        "usage": {
            "input_tokens": 50, "output_tokens": 10, "cache_read_tokens": 12,
            "cache_read_reported": true, "cache_write_tokens": 3, "reasoning_tokens": 2
        }
    }))
    .unwrap();
    store.append(id, &new_event).unwrap();
    let mut updated_meta = loaded_meta.clone();
    updated_meta.title = "升级后重命名".to_owned();
    updated_meta.pinned = true;
    store.save_meta(&updated_meta).unwrap();

    // 新实例重新打开模拟重启，确认旧行原文逐字节未变、新字段与旧字段完整恢复。
    let reopened_store = JsonlStore::new(dir.clone()).unwrap();
    let raw_after = fs::read(dir.join(format!("{id}.jsonl"))).unwrap();
    assert!(raw_after.starts_with(&log_bytes), "original legacy JSONL lines must stay byte-identical");
    let (meta2, events2) = reopened_store.load(id).unwrap().unwrap();
    assert!(!meta2.storage_needs_repair);
    assert_eq!(meta2.title, "升级后重命名");
    assert!(meta2.pinned);
    assert_eq!(events2.len(), 6);
    for (idx, old) in old_values.iter().enumerate() {
        let expected_event: SessionEvent = serde_json::from_value(old.clone()).unwrap();
        let actual_value = serde_json::to_value(&events2[idx]).unwrap();
        let expected_value = serde_json::to_value(&expected_event).unwrap();
        assert_eq!(actual_value, expected_value, "legacy event {idx} content/order preserved");
    }
    assert_eq!(events2[5].run_id, Some(new_run_id));
    assert_eq!(reopened_store.list().unwrap().len(), 1);
}

fn extract_const_sql(src: &str, name: &str) -> String {
    let normalized;
    let src = if src.contains("\r\n") {
        normalized = src.replace("\r\n", "\n");
        &normalized[..]
    } else {
        src
    };
    let marker = format!("const {name}: &str = \"");
    let start = src.find(&marker).unwrap_or_else(|| panic!("missing SQL constant {name}")) + marker.len();
    let end = src[start..].find("\";\n").unwrap_or_else(|| panic!("unterminated SQL constant {name}")) + start;
    src[start..end].to_owned()
}

fn extract_schema_version(src: &str) -> i64 {
    let marker = "const SCHEMA_VERSION: i64 = ";
    let start = src.find(marker).expect("SCHEMA_VERSION constant") + marker.len();
    let end = src[start..].find(';').expect("SCHEMA_VERSION terminator") + start;
    src[start..end].trim().parse().expect("numeric SCHEMA_VERSION")
}

#[test]
fn 旧版工作台_sqlite_从较早版本升级_数据逐字段保留且重开幂等() {
    let src = include_str!("../src/workbench/mod.rs");
    let latest_version = extract_schema_version(src);

    for start_version in [6i64, 14] {
        let temp = TempDir::new(&format!("workbench-v{start_version}"));
        let paths = AppPaths::at(temp.0.join("data"));
        fs::create_dir_all(paths.workbench_dir()).unwrap();
        let project_path = temp.0.join("legacy-project");
        fs::create_dir_all(&project_path).unwrap();

        {
            let conn = Connection::open(paths.workbench_db()).unwrap();
            conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;").unwrap();
            for v in 1..=start_version {
                let sql = extract_const_sql(src, &format!("SCHEMA_V{v}"));
                conn.execute_batch(&sql).unwrap_or_else(|e| panic!("apply historical V{v} failed: {e}"));
            }
            conn.pragma_update(None, "user_version", start_version).unwrap();
            let project_str = project_path.to_string_lossy().to_string();

            conn.execute(
                "INSERT INTO projects (project_id, path, name, created_at, last_seen_at) VALUES ('proj-marker-1', ?1, 'legacy-proj', 111, 222)",
                params![project_str],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO runs (run_id, project_id, session_id, root_session_id, origin, started_at, finished_at, status, summary) \
                 VALUES ('run-marker-1', 'proj-marker-1', 'sess-marker-1', 'sess-marker-1', 'manual', 1000, 2000, 'done', 'legacy summary marker')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO price_versions (price_id, provider_id, model_id, currency, input, cache_read, cache_write, output, effective_from) \
                 VALUES (1, 'provider-legacy', 'model-legacy', 'USD', 100, 10, 5, 200, 1000)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO model_requests (request_id, owner, state, purpose, provider_id, model_id, recipient, project_id, session_id, run_id, started_at, price_id, currency, amount, input_tokens, complete) \
                 VALUES ('req-marker-1', 'owner-marker', 'settled', 'chat', 'provider-legacy', 'model-legacy', 'recipient-hash', 'proj-marker-1', 'sess-marker-1', 'run-marker-1', 1500, 1, 'USD', 42, 123, 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO notifications (notification_id, dedupe_key, kind, title, body, created_at) \
                 VALUES ('notif-marker-1', 'dedupe-marker-1', 'info', 'legacy title', 'legacy body', 1600)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO project_memories (memory_id, project_id, kind, text, created_at, updated_at) \
                 VALUES ('mem-marker-1', 'proj-marker-1', 'fact', 'legacy memory text', 1700, 1701)",
                [],
            )
            .unwrap();
            if start_version >= 14 {
                conn.execute(
                    "INSERT INTO workspaces (project_id, name, enabled, folders, revision) VALUES ('proj-marker-1', 'legacy-ws', 1, '[\"/tmp/legacy-ws\"]', 3)",
                    [],
                )
                .unwrap();
            }
        }

        let wb = Workbench::open(&paths);
        wb.status().expect("workbench database opens cleanly");
        assert_workbench_rows(&wb, start_version);
        let integrity = wb.integrity_check().expect("integrity_check runs");
        assert!(integrity.ok && integrity.foreign_key_violations == 0, "integrity after upgrade: {integrity:?}");

        let backup_path = paths.workbench_db().with_extension(format!("sqlite3.v{start_version}.bak"));
        assert!(backup_path.is_file(), "pre-upgrade backup created at {}", backup_path.display());
        let backup = Connection::open(&backup_path).unwrap();
        let backup_version: i64 = backup.pragma_query_value(None, "user_version", |r| r.get(0)).unwrap();
        assert_eq!(backup_version, start_version);
        let backup_summary: String =
            backup.query_row("SELECT summary FROM runs WHERE run_id = 'run-marker-1'", [], |r| r.get(0)).unwrap();
        assert_eq!(backup_summary, "legacy summary marker");
        drop(backup);
        drop(wb);

        let backup_files_before = count_upgrade_backups(&paths);
        let reopened = Workbench::open(&paths);
        reopened.status().expect("reopened workbench opens cleanly");
        assert_workbench_rows(&reopened, start_version);
        assert!(reopened.integrity_check().unwrap().ok);
        assert_eq!(count_upgrade_backups(&paths), backup_files_before, "reopen is idempotent without new backups");
        assert!(latest_version >= 15, "sanity check schema version parsed");
    }
}

fn assert_workbench_rows(wb: &Workbench, start_version: i64) {
    assert!(wb.run_request_counts("run-marker-1").unwrap().is_none(), "旧账本的派发状态保持未知");
    let src = include_str!("../src/workbench/mod.rs");
    let latest = extract_schema_version(src);
    wb.read(|c| {
        let version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
        assert_eq!(version, latest, "schema user_version upgraded to latest");
        assert!(version > start_version);

        let project: (String, String, i64, i64) = c.query_row(
            "SELECT path, name, created_at, last_seen_at FROM projects WHERE project_id = 'proj-marker-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!(project.1, "legacy-proj");
        assert_eq!((project.2, project.3), (111, 222));

        let run: (String, String, i64, i64) = c.query_row(
            "SELECT status, summary, started_at, finished_at FROM runs WHERE run_id = 'run-marker-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        assert_eq!((run.0.as_str(), run.1.as_str()), ("done", "legacy summary marker"));
        assert_eq!((run.2, run.3), (1000, 2000));

        let req: (i64, i64) = c.query_row(
            "SELECT amount, input_tokens FROM model_requests WHERE request_id = 'req-marker-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(req, (42, 123));

        if start_version < 7 {
            let comparison_id: Option<String> =
                c.query_row("SELECT comparison_id FROM model_requests WHERE request_id = 'req-marker-1'", [], |r| {
                    r.get(0)
                })?;
            assert_eq!(comparison_id, None, "V7 column defaults to NULL");
        }
        if start_version < 9 {
            let ttft: Option<i64> =
                c.query_row("SELECT ttft_ms FROM model_requests WHERE request_id = 'req-marker-1'", [], |r| r.get(0))?;
            assert_eq!(ttft, None, "V9 timing column defaults to NULL");
        }
        if start_version < 13 {
            let reason: Option<String> = c.query_row(
                "SELECT cache_miss_reason FROM model_requests WHERE request_id = 'req-marker-1'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(reason, None, "V13 column defaults to NULL");
        }

        let notif: (String, String) =
            c.query_row("SELECT title, body FROM notifications WHERE notification_id = 'notif-marker-1'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        assert_eq!((notif.0.as_str(), notif.1.as_str()), ("legacy title", "legacy body"));

        let memory: (String, i64) =
            c.query_row("SELECT text, preferred FROM project_memories WHERE memory_id = 'mem-marker-1'", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        assert_eq!(memory.0, "legacy memory text");
        assert_eq!(memory.1, 0, "new preferred column defaults to 0");

        if start_version >= 14 {
            let independent: i64 =
                c.query_row("SELECT independent FROM workspaces WHERE project_id = 'proj-marker-1'", [], |r| r.get(0))?;
            assert_eq!(independent, 0, "V15 workspaces.independent defaults to 0");
        }

        for table in ["comparisons", "worktrees", "global_preferences", "workspaces", "session_fts"] {
            let found: i64 =
                c.query_row("SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1", [table], |r| {
                    r.get(0)
                })?;
            assert_eq!(found, 1, "expected table {table} exists after upgrade");
        }
        Ok(())
    })
    .expect("workbench rows verified");
}

fn count_upgrade_backups(paths: &AppPaths) -> usize {
    fs::read_dir(paths.workbench_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with("state.sqlite3.v") && name.ends_with(".bak")
        })
        .count()
}
