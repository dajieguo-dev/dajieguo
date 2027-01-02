//! 上一公开版 v0.25.7 真实落盘数据升级回归（离线、无网络、不碰真实 HOME / ~/.dajieguo）。
//!
//! 夹具来源见 `tests/fixtures/upgrade/v0.25.7/provenance.json`：由 v0.25.7 tag commit `a14143d…` 的真实
//! `djg` 二进制两轮会话与 `Scheduler` / `Config` 类型序列化生成。本测试把它复制到临时目录后用当前版本
//! `boot_at` 完整打开，核对配置分片迁移与备份、JSONL 旧行字节级不变与新行合法 JSON、定时任务字段保留与
//! `Running` → `Interrupted` / 高权限未审阅停用规则、工作台 SQLite 完整性。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::time::Duration;

use djg_core::schedule::RunStatus;
use djg_core::store::SessionStore as _;
use djg_core::{EventKind, NoticeLevel, Part, PermissionMode};
use djg_plugins::config::{ConfigShard, ConfigStore};
use djg_plugins::store_jsonl::JsonlStore;
use djg_plugins::{AppPaths, boot_at};
use rusqlite::Connection;
use serde_json::Value;

fn ensure_isolated_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("djg-upgrade-fixture-home-{}", djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        // SAFETY: Once 保证进程内只设置一次临时 DAJIEGUO_HOME。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        ensure_isolated_home();
        let p = std::env::temp_dir().join(format!("djg-upgrade-from-rel-{}", djg_core::new_id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn copy_dir(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for e in fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let target = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &target);
        } else {
            fs::copy(e.path(), &target).unwrap();
        }
    }
}

#[test]
fn v0257真实落盘数据升级配置分片_jsonl追加_调度恢复与sqlite完整() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/upgrade/v0.25.7");
    let provenance: Value =
        serde_json::from_str(&fs::read_to_string(fixture.join("provenance.json")).unwrap()).unwrap();
    assert_eq!(provenance["version"], "0.25.7");
    assert_eq!(
        provenance["commit"].as_str().unwrap(),
        "a14143d29ca90a5df669686d20e7844c0d442d678ec75f1f7bbc9f6a2fbfd106"
    );
    assert_eq!(provenance["no_credentials"], Value::Bool(true));

    // 1. 夹具本身完整性核对（哈希与 provenance 一致），并确认无密钥或锁文件混入。
    let file_hashes = provenance["files_sha256"].as_object().unwrap();
    assert!(file_hashes.len() >= 5);
    for (rel, expected) in file_hashes {
        assert!(!rel.ends_with(".lock") && !rel.contains("/owners/"), "夹具不应含锁文件 {rel}");
        let bytes = fs::read(fixture.join(rel)).unwrap();
        assert_eq!(djg_core::sha256_hex(&bytes), expected.as_str().unwrap(), "夹具 {rel} 哈希与来源记录不符");
        if rel.ends_with("config.toml") {
            let text = String::from_utf8(bytes).unwrap();
            assert!(!text.contains("api_key ="), "config.toml 不应内嵌明文 api_key");
        }
    }

    let tmp = TempDir::new();
    let data_home = tmp.0.join("data");
    copy_dir(&fixture, &data_home);
    // 开源合规禁止提交二进制 .sqlite3，测试时从真实旧库导出的 SQL 文本还原到临时目录。
    let sql_dump = fs::read_to_string(data_home.join("workbench/state.sqlite3.sql")).unwrap();
    {
        let conn = Connection::open(data_home.join("workbench/state.sqlite3")).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;\n").unwrap();
        conn.execute_batch(&sql_dump).unwrap();
    }
    fs::remove_file(data_home.join("workbench/state.sqlite3.sql")).unwrap();
    let paths = AppPaths::at(data_home.clone());

    let sid = provenance["session_id"].as_str().unwrap().to_owned();
    let jsonl_path = paths.sessions_dir().join(format!("{sid}.jsonl"));
    let meta_path = paths.sessions_dir().join(format!("{sid}.meta.json"));
    let config_orig_bytes = fs::read(paths.config_file()).unwrap();
    let jsonl_before = fs::read(&jsonl_path).unwrap();
    assert_eq!(djg_core::sha256_hex(&jsonl_before), provenance["expected"]["jsonl_sha256"].as_str().unwrap());
    let old_line_count = jsonl_before.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count();
    assert_eq!(old_line_count as u64, provenance["expected"]["jsonl_line_count"].as_u64().unwrap());
    assert!(paths.config_file().is_file() && !paths.config_version_file().exists(), "升级前应仍是未分片 v1 配置");

    let schedules_before: Value = serde_json::from_str(&fs::read_to_string(paths.schedules_file()).unwrap()).unwrap();
    let sched_task_json = |id: &str| -> Value {
        schedules_before["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == id)
            .cloned()
            .unwrap_or_else(|| panic!("夹具 schedules.json 缺少任务 {id}"))
    };
    let orig_weekly = sched_task_json("old-task-weekly");
    let orig_highpriv = sched_task_json("old-task-highpriv");

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
    let app = boot_at(paths.clone(), rt.handle().clone());

    // 2. 旧配置原样读出非默认自定义项，迁移后 .version / 分片 / .bak 与自定义字段全部正确。
    assert!(!app.config.is_migrated());
    assert!(app.config.last_error().is_none(), "旧配置读取错误：{:?}", app.config.last_error());
    assert_eq!(app.config.get().agent.max_steps, provenance["expected"]["max_steps"].as_u64().unwrap() as u32);
    assert_eq!(
        app.config.get().agent.custom_instructions,
        provenance["expected"]["custom_instructions"].as_str().unwrap()
    );
    assert_eq!(
        app.config.get().storage.checkpoint_days,
        provenance["expected"]["checkpoint_days"].as_u64().unwrap() as u32
    );
    assert_eq!(
        app.config.get().storage.archived_days,
        provenance["expected"]["archived_days"].as_u64().unwrap() as u32
    );

    assert!(app.config.migrate().unwrap(), "首次 migrate 应执行分片迁移");
    assert!(app.config.is_migrated());
    assert!(paths.config_version_file().is_file());
    assert_eq!(fs::read_to_string(paths.config_version_file()).unwrap(), "1\n");
    assert!(!paths.config_file().exists(), "迁移后 config.toml 应改名为 .bak");
    let bak_path = paths.home.join("config.toml.v1.bak");
    assert_eq!(fs::read(&bak_path).unwrap(), config_orig_bytes, "config.toml.v1.bak 必须与旧 config.toml 逐字节一致");
    for shard in ConfigShard::ALL {
        assert!(paths.config_shard_file(shard.file_name()).is_file(), "缺少分片 {}", shard.file_name());
    }

    // 迁移后再次 update 与重新打开，自定义配置值仍保留且不产生新备份。
    app.config.update(|c| c.agent.max_steps = 44).unwrap();
    assert!(!app.config.migrate().unwrap(), "重复 migrate 幂等返回 false");
    let reopened_cfg = ConfigStore::open(paths.clone());
    assert!(reopened_cfg.is_migrated());
    assert_eq!(reopened_cfg.get().agent.max_steps, 44);
    assert_eq!(reopened_cfg.get().agent.custom_instructions, "V0257_UPGRADE_CUSTOM_MARKER_保留自定义指令");
    assert_eq!(reopened_cfg.get().storage.checkpoint_days, 23);
    assert_eq!(reopened_cfg.get().storage.archived_days, 45);
    assert_eq!(reopened_cfg.get().defaults.provider.as_deref(), Some("upgrade-mock"));
    assert_eq!(fs::read(&bak_path).unwrap(), config_orig_bytes);
    let bak_count = fs::read_dir(&paths.home)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("config.toml.v1"))
        .count();
    assert_eq!(bak_count, 1);

    // 3. 会话加载与追加：旧 JSONL 行字节级保留为前缀，追加的每一行都是合法 JSON。
    let session = app.harness.session(&sid).unwrap();
    assert_eq!(fs::read(&jsonl_path).unwrap(), jsonl_before, "加载旧会话不应改写原 JSONL 字节");
    let initial_events = session.events().len();
    assert!(session.events().iter().any(|e| matches!(e.kind, EventKind::UserMessage { .. })));
    assert!(session.events().iter().any(|e| matches!(e.kind, EventKind::AssistantMessage { .. })));

    session.append(EventKind::Notice { level: NoticeLevel::Info, text: "post-upgrade-continue-notice".into() });
    session.append(EventKind::UserMessage {
        parts: vec![Part::Text { text: "post-upgrade user continuation".into() }],
        injected: false,
        queued_id: None,
        model: None,
    });
    session.flush_meta();

    let after_raw = fs::read(&jsonl_path).unwrap();
    assert!(after_raw.starts_with(&jsonl_before), "旧 JSONL 所有字节必须逐字节保留在文件开头");
    let appended = &after_raw[jsonl_before.len()..];
    let appended_lines: Vec<&[u8]> = appended.split(|b| *b == b'\n').filter(|l| !l.is_empty()).collect();
    assert!(appended_lines.len() >= 2, "续写至少追加 2 条事件，实际 {}", appended_lines.len());
    for line in &appended_lines {
        let v: Value = serde_json::from_slice(line).expect("追加的每一行必须是合法 JSON");
        assert!(v.get("seq").is_some() && v.get("type").is_some());
    }
    let total_lines_now = after_raw.split(|b| *b == b'\n').filter(|l| !l.is_empty()).count();
    assert_eq!(total_lines_now, old_line_count + appended_lines.len());
    assert_eq!(session.events().len(), initial_events + appended_lines.len());
    assert_eq!(
        fs::read_to_string(&meta_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["id"].as_str().map(str::to_owned)),
        Some(sid.clone())
    );

    // 全新 JsonlStore 实例重开也能完整读出且无修复标记。
    let fresh_store = JsonlStore::new(paths.sessions_dir()).unwrap();
    let loaded = fresh_store.load(&sid).unwrap().unwrap();
    assert_eq!(loaded.1.len(), total_lines_now);
    assert!(!loaded.0.storage_needs_repair);

    // 4. 工作台 SQLite 升级后完整性 ok 且旧运行/请求账本行仍在。
    let conn = Connection::open(paths.workbench_db()).unwrap();
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
    assert_eq!(integrity, "ok");
    let run_count: i64 = conn.query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0)).unwrap();
    let req_count: i64 = conn.query_row("SELECT COUNT(*) FROM model_requests", [], |r| r.get(0)).unwrap();
    assert!(run_count >= 2 && req_count >= 2, "旧版真实运行账本记录应保留：runs={run_count} reqs={req_count}");
    drop(conn);

    // 5. 调度器启动恢复：Running → Interrupted 持久化；未审阅高权限停用但字段不丢。
    app.schedules.start();
    assert!(app.schedules.storage_error().is_none(), "调度器启动报错：{:?}", app.schedules.storage_error());
    let weekly = app.schedules.get("old-task-weekly").expect("weekly task exists");
    let last_run = weekly.last_run.clone().unwrap();
    assert_eq!(last_run.status, RunStatus::Interrupted);
    assert!(last_run.finished_at.is_some());
    assert_eq!(weekly.prompt, orig_weekly["prompt"].as_str().unwrap());
    assert_eq!(serde_json::to_value(&weekly.schedule).unwrap(), orig_weekly["schedule"]);
    assert_eq!(weekly.token_budget, Some(250_000));

    let high = app.schedules.get("old-task-highpriv").expect("high priv task exists");
    assert!(!high.enabled && high.next_run.is_none(), "未审阅 Auto 高权限任务升级后必须停用");
    assert_eq!(high.permission_mode, PermissionMode::Auto);
    assert_eq!(high.prompt, orig_highpriv["prompt"].as_str().unwrap());
    assert_eq!(serde_json::to_value(&high.schedule).unwrap(), orig_highpriv["schedule"]);

    let saved_sched: Value = serde_json::from_slice(&fs::read(paths.schedules_file()).unwrap()).unwrap();
    let saved_weekly = saved_sched["tasks"].as_array().unwrap().iter().find(|t| t["id"] == "old-task-weekly").unwrap();
    assert_eq!(saved_weekly["last_run"]["status"], "interrupted");

    app.schedules.stop();
    app.harness.shutdown();
    drop(app);
    drop(reopened_cfg);
    drop(fresh_store);
    drop(session);
    rt.shutdown_timeout(Duration::from_secs(3));
}
