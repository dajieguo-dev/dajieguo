//! P0 #1 与 S09 交叉回归：recovered-* 生命周期独立、自动归档跳过并给出结构化原因、手动删除保留或明确删除。

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use chrono::Utc;
use djg_core::store::SessionStore;
use djg_plugins::checkpoint::{self, FileCheckpoint};
use djg_plugins::storage::{self, CleanupSettings, CleanupSkipReason, Kind, RecoveredPolicy};
use djg_plugins::store_jsonl::JsonlStore;
use djg_plugins::{AppPaths, boot_at};

struct TempHome(PathBuf);

impl TempHome {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Rig {
    home: TempHome,
    paths: AppPaths,
    core: djg_plugins::App,
    _runtime: tokio::runtime::Runtime,
}

impl Rig {
    fn new(tag: &str) -> Self {
        let home = TempHome::new(tag);
        let paths = AppPaths::at(home.0.join("data"));
        paths.ensure().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let core = boot_at(paths.clone(), runtime.handle().clone());
        Self { home, paths, core, _runtime: runtime }
    }

    fn store(&self) -> JsonlStore {
        JsonlStore::new(self.paths.sessions_dir()).unwrap()
    }

    fn archived_meta(&self, id: &str) -> djg_core::session::SessionMeta {
        let old = Utc::now() - chrono::TimeDelta::days(40);
        let meta: djg_core::session::SessionMeta = serde_json::from_value(serde_json::json!({
            "id": id,
            "title": format!("会话 {id}"),
            "workspace": self.home.0.join("ws"),
            "created_at": old,
            "updated_at": old,
            "archived_at": old,
        }))
        .unwrap();
        self.store().create(&meta).unwrap();
        meta
    }

    fn write_file(&self, rel: &str, content: &[u8]) -> PathBuf {
        let path = self.paths.home.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.core.harness.shutdown();
    }
}

#[test]
fn 自动归档遇到恢复文件跳过并给出结构化原因且交叉验证真实恢复产物() {
    let rig = Rig::new("auto-recovered");
    let ws = rig.home.0.join("ws");
    fs::create_dir_all(&ws).unwrap();
    // 用真实文件编辑恢复流程生成 recovered-*：新建文件恢复前一状态（None）后被移到附件目录。
    let new_file = ws.join("brand-new.txt");
    fs::write(&new_file, b"user recovered content").unwrap();
    let session = rig.core.harness.new_session(ws.clone()).unwrap();
    let session_id = session.id.clone();
    let report = checkpoint::restore_batch(
        &session,
        &[FileCheckpoint { path: new_file.clone(), before: None, after: "user recovered content".into() }],
        |_, _, _| {},
    );
    assert!(report.is_ok(), "{:?}", report.error(&ws));
    assert!(!new_file.exists());
    let recovered: Vec<PathBuf> = checkpoint::recovered_paths(&session.artifact_dir()).unwrap();
    assert_eq!(recovered.len(), 1);
    assert_eq!(fs::read(&recovered[0]).unwrap(), b"user recovered content");

    rig.core.harness.archive_session(&session_id, true).unwrap();
    drop(session);
    rig.core.harness.release_idle_sessions();
    let store = rig.store();
    let mut meta = store.meta(&session_id).unwrap().unwrap();
    let old = Utc::now() - chrono::TimeDelta::days(40);
    meta.archived_at = Some(old);
    meta.updated_at = old;
    store.save_meta(&meta).unwrap();

    rig.core
        .config
        .update(|c| {
            c.storage.automatic = true;
            c.storage.archived_days = 30;
            c.storage.checkpoint_days = 30;
            c.storage.scheduled_only = false;
        })
        .unwrap();

    let settings = rig.core.config.get().storage.clone();
    let plan = storage::preview(&rig.paths, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert_eq!(plan.archived, 0);
    assert_eq!(plan.skipped, 1);
    assert!(plan.skip_reasons.iter().any(|s| {
        s.session_id == session_id
            && matches!(s.reason, CleanupSkipReason::RecoveredFiles { count: 1, .. })
            && s.reason.code() == "recovered_files"
    }));

    let status = storage::run_due(&rig.core, &HashSet::new(), Utc::now()).unwrap().unwrap();
    let run = status.last_run.unwrap();
    assert_eq!(run.deleted, 0);
    assert_eq!(run.failed, 0);
    assert!(run.skips.iter().any(|s| matches!(s.reason, CleanupSkipReason::RecoveredFiles { count: 1, .. })));
    assert!(store.meta(&session_id).unwrap().is_some(), "含恢复文件的归档会话不能被自动删除");
    assert!(recovered[0].exists(), "恢复文件本身不能被自动清理删除");
    assert_eq!(fs::read(&recovered[0]).unwrap(), b"user recovered content");

    // S03 历史中也能查到跳过原因
    let history = storage::read_history(&rig.paths).unwrap();
    assert_eq!(history.len(), 1);
    assert!(history[0].skip_reasons.iter().any(|s| s.code == "recovered_files" && s.count == 1));
}

#[test]
fn recovered_独立于普通附件清理与统计且不被误算进可清理空间() {
    let rig = Rig::new("recovered-lifecycle");
    rig.archived_meta("s1");
    rig.write_file("sessions/s1.artifacts/recovered-abc", b"1234567890");
    let shot = rig.write_file("sessions/s1.artifacts/shot.png", b"12345");

    let overview = storage::scan(&rig.paths);
    let u = overview.sessions.iter().find(|s| s.id == "s1").unwrap();
    assert_eq!(u.recovered, 10);
    assert_eq!(u.recovered_count, 1);
    assert_eq!(u.screenshots, 5);
    assert_eq!(u.reclaimable(), 5, "reclaimable 不包含 recovered-*");
    assert_eq!(u.total(), u.transcript + 5 + u.other);

    let family = vec!["s1".to_owned()];
    storage::clean(&rig.paths.sessions_dir(), &family, &[Kind::Screenshots, Kind::Outputs, Kind::Checkpoints]).unwrap();
    assert!(!shot.exists());
    assert!(rig.paths.sessions_dir().join("s1.artifacts/recovered-abc").exists());
}

#[test]
fn 手动删除默认保留恢复文件到独立目录并支持明确确认一并删除() {
    let rig = Rig::new("manual-recovered");
    rig.archived_meta("keep-me");
    let content = b"precious recovered bytes";
    rig.write_file("sessions/keep-me.artifacts/recovered-1", content);
    rig.write_file("sessions/keep-me.artifacts/checkpoints/old.json", b"checkpoint");

    let overview = storage::scan(&rig.paths);
    let usage = overview.sessions.iter().find(|s| s.id == "keep-me").unwrap().clone();
    let plan = storage::session_deletion(usage.clone());
    assert_eq!(plan.recovered_summary(), (1, content.len() as u64));

    let result = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!(result.deleted, 1);
    assert_eq!(result.kept_recovered_files, 1);
    assert_eq!(result.deleted_recovered_files, 0);
    assert_eq!(result.preserved_recovered.len(), 1);
    assert!(result.preserved_recovered[0].starts_with(rig.paths.preserved_recovered_dir()));
    assert_eq!(fs::read(&result.preserved_recovered[0]).unwrap(), content);
    assert!(rig.store().meta("keep-me").unwrap().is_none());
    assert!(!rig.paths.sessions_dir().join("keep-me.jsonl").exists());
    // 保存目录不在 sessions 下，不产生孤立附件目录
    assert!(!rig.paths.sessions_dir().join("keep-me.artifacts").exists());

    // 明确确认删除恢复文件：文件不进入保留目录
    rig.archived_meta("drop-me");
    rig.write_file("sessions/drop-me.artifacts/recovered-2", b"also remove");
    let usage2 = storage::scan(&rig.paths).sessions.into_iter().find(|s| s.id == "drop-me").unwrap();
    let plan2 = storage::session_deletion_with(usage2, RecoveredPolicy::Delete);
    assert_eq!(plan2.recovered_summary(), (1, b"also remove".len() as u64));
    let result2 = storage::run_manual(&rig.core, plan2, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!(result2.deleted, 1);
    assert_eq!(result2.deleted_recovered_files, 1);
    assert_eq!(result2.kept_recovered_files, 0);
    assert!(rig.store().meta("drop-me").unwrap().is_none());
    assert!(!rig.paths.preserved_recovered_dir().join("drop-me").exists());
}

#[test]
fn 执行前新增恢复文件时自动归档复核仍会跳过() {
    let rig = Rig::new("late-recovered");
    rig.archived_meta("s-late");
    let settings = CleanupSettings { archived_days: 30, checkpoint_days: 0, ..Default::default() };
    let plan = storage::preview(&rig.paths, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert_eq!(plan.archived, 1);

    // 预览完成后才出现恢复文件，执行时也必须拦住
    let late = rig.write_file("sessions/s-late.artifacts/recovered-late", b"late recovered");
    let result = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!(result.deleted, 0);
    assert_eq!(result.failed, 0);
    assert!(late.exists());
    assert!(result.skips.iter().any(|s| matches!(s.reason, CleanupSkipReason::RecoveredFiles { .. })));
}

#[test]
fn s09_会话永不自动清理覆盖截图输出恢复版本且手动操作仍显式() {
    let rig = Rig::new("s09-keep");
    rig.archived_meta("kept");
    rig.write_file("sessions/kept.artifacts/a.png", b"png data");
    rig.write_file("sessions/kept.artifacts/out.txt", b"output data");
    rig.write_file("sessions/kept.artifacts/checkpoints/c.json", b"checkpoint data");

    assert!(!storage::get_session_never_auto_clean(&rig.paths, "kept").unwrap());
    storage::set_session_never_auto_clean(&rig.paths, "kept", true).unwrap();
    assert!(storage::get_session_never_auto_clean(&rig.paths, "kept").unwrap());
    assert_eq!(storage::list_session_never_auto_clean(&rig.paths).unwrap(), vec!["kept".to_owned()]);
    // 再次设置幂等
    storage::set_session_never_auto_clean(&rig.paths, "kept", true).unwrap();
    assert_eq!(storage::list_session_never_auto_clean(&rig.paths).unwrap(), vec!["kept".to_owned()]);

    // 旧 meta.json 内容不被改写塞入新字段
    let raw_meta: serde_json::Value =
        serde_json::from_slice(&fs::read(rig.paths.sessions_dir().join("kept.meta.json")).unwrap()).unwrap();
    assert!(raw_meta.get("never_auto_clean").is_none());

    rig.core
        .config
        .update(|c| {
            c.storage.automatic = true;
            c.storage.archived_days = 30;
            c.storage.screenshot_days = 1;
            c.storage.output_days = 1;
            c.storage.checkpoint_days = 1;
            // 把所有附件 mtime 调老，验证即使命中按天规则也跳过
        })
        .unwrap();
    let old = SystemTime::now() - Duration::from_secs(10 * 24 * 3600);
    for name in ["a.png", "out.txt"] {
        let p = rig.paths.sessions_dir().join(format!("kept.artifacts/{name}"));
        let f = fs::OpenOptions::new().write(true).open(&p).unwrap();
        f.set_modified(old).unwrap();
    }
    let cp = rig.paths.sessions_dir().join("kept.artifacts/checkpoints/c.json");
    let cpf = fs::OpenOptions::new().write(true).open(&cp).unwrap();
    cpf.set_modified(old).unwrap();

    let status = storage::run_due(&rig.core, &HashSet::new(), Utc::now()).unwrap().unwrap();
    let run = status.last_run.unwrap();
    assert_eq!((run.deleted, run.deleted_files, run.failed), (0, 0, 0));
    assert!(run.skips.iter().any(|s| matches!(s.reason, CleanupSkipReason::NeverAutoClean { .. })));
    assert!(rig.store().meta("kept").unwrap().is_some());
    for name in ["a.png", "out.txt", "checkpoints/c.json"] {
        assert!(rig.paths.sessions_dir().join("kept.artifacts").join(name).exists(), "{name} must survive auto clean");
    }

    let usage = storage::scan(&rig.paths).sessions.into_iter().find(|s| s.id == "kept").unwrap();
    assert!(usage.never_auto_clean);
    let del_plan = storage::session_deletion(usage);
    assert_eq!(del_plan.never_auto_clean_manual, vec!["kept".to_owned()]);
    let manual = storage::run_manual(&rig.core, del_plan, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!(manual.deleted, 1, "手动删除保持显式，不受永不自动清理标记阻止");
    assert!(rig.store().meta("kept").unwrap().is_none());

    // clear 幂等
    storage::set_session_never_auto_clean(&rig.paths, "kept2", true).unwrap();
    assert!(storage::clear_session_never_auto_clean(&rig.paths, "kept2").unwrap());
    assert!(!storage::clear_session_never_auto_clean(&rig.paths, "kept2").unwrap());
    assert!(!storage::get_session_never_auto_clean(&rig.paths, "kept2").unwrap());
}
