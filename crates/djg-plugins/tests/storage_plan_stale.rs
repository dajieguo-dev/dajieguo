//! P0 #2 清理计划精确范围与失效复核，以及 S08 空扫描/纯日志跳过完整会话复扫。

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use chrono::Utc;
use djg_core::store::SessionStore;
use djg_plugins::storage::{self, Kind, stale_plan_error};
use djg_plugins::store_jsonl::JsonlStore;
use djg_plugins::{AppPaths, boot_at};

struct Rig {
    home: PathBuf,
    paths: AppPaths,
    core: djg_plugins::App,
    _runtime: tokio::runtime::Runtime,
}

impl Rig {
    fn new(tag: &str) -> Self {
        let home = std::env::temp_dir().join(format!("djg-plan-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&home).unwrap();
        let paths = AppPaths::at(home.join("data"));
        paths.ensure().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let core = boot_at(paths.clone(), runtime.handle().clone());
        Self { home, paths, core, _runtime: runtime }
    }

    fn make_session(&self, id: &str) -> djg_core::session::SessionMeta {
        let now = Utc::now();
        let meta: djg_core::session::SessionMeta = serde_json::from_value(serde_json::json!({
            "id": id, "title": id, "workspace": self.home, "created_at": now, "updated_at": now,
        }))
        .unwrap();
        JsonlStore::new(self.paths.sessions_dir()).unwrap().create(&meta).unwrap();
        meta
    }

    fn png(&self, session: &str, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.paths.sessions_dir().join(format!("{session}.artifacts/{name}"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        path
    }

    fn usage(&self, id: &str) -> djg_plugins::storage::SessionUsage {
        storage::scan(&self.paths).sessions.into_iter().find(|s| s.id == id).unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.core.harness.shutdown();
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn 预览后新增的同类型文件不会被删除() {
    let rig = Rig::new("add-after-preview");
    rig.make_session("s1");
    let first = rig.png("s1", "a.png", b"abc");
    let plan = storage::session_attachments(rig.usage("s1"), &[Kind::Screenshots]);
    assert_eq!(plan.attachment_bytes[0], 3);
    assert_eq!(plan.candidate_files().count(), 1);

    let added = rig.png("s1", "b.png", b"xyz");
    let result = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!((result.deleted_files, result.freed, result.skipped_files), (1, 3, 0));
    assert!(!first.exists());
    assert!(added.exists(), "预览后新增的附件绝不能被删除");
}

#[test]
fn 预览后同大小替换且_mtime_相同的文件被识别并跳过() {
    let rig = Rig::new("replace-same-size");
    rig.make_session("s1");
    let original = rig.png("s1", "shot.png", b"old");
    let original_meta = fs::metadata(&original).unwrap();
    let original_mtime = original_meta.modified().unwrap();

    let plan = storage::session_attachments(rig.usage("s1"), &[Kind::Screenshots]);
    assert_eq!(plan.candidate_files().count(), 1);

    // 同大小覆盖并恢复相同 mtime：inode 与内容采样指纹都会变
    fs::write(&original, b"new").unwrap();
    fs::File::options().write(true).open(&original).unwrap().set_modified(original_mtime).unwrap();
    // 确认大小和 mtime 确实与计划时一致（模拟审查复现条件）
    assert_eq!(fs::metadata(&original).unwrap().modified().unwrap(), original_mtime);
    assert_eq!(fs::metadata(&original).unwrap().len(), 3);

    let result = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!((result.deleted_files, result.freed, result.skipped_files), (0, 0, 1));
    assert_eq!(fs::read(&original).unwrap(), b"new", "被替换过的文件必须跳过保留");
}

#[test]
fn 预览后文件被外部删除不会报错或误删新文件() {
    let rig = Rig::new("deleted-after-preview");
    rig.make_session("s1");
    let target = rig.png("s1", "gone.png", b"abc");
    let keep = rig.png("s1", "keep.png", b"12345");
    let plan = storage::session_attachments(rig.usage("s1"), &[Kind::Screenshots]);
    fs::remove_file(&target).unwrap();

    let result = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!(result.failed, 0);
    assert_eq!(result.failed_files, 0);
    assert_eq!(result.deleted_files, 1);
    assert_eq!(result.skipped_files, 1);
    assert!(!keep.exists(), "另一个未变化的计划内文件正常删除");
    assert!(!rig.paths.sessions_dir().join("s1.artifacts/gone.png").exists());
}

#[test]
fn 预览过期返回明确_stale_错误且不删文件() {
    let rig = Rig::new("expired");
    rig.make_session("s1");
    let f = rig.png("s1", "a.png", b"abc");
    let mut plan = storage::session_attachments(rig.usage("s1"), &[Kind::Screenshots]);
    plan.expires_at = Some(SystemTime::now() - Duration::from_secs(1));

    let err = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap_err();
    let stale = stale_plan_error(&err).expect("structured stale error");
    assert_eq!(stale.code, "expired");
    assert!(f.exists());
}

#[test]
fn 候选大面积失效要求重新扫描且不删剩余文件() {
    let rig = Rig::new("mass-invalidated");
    rig.make_session("s1");
    let mut paths = Vec::new();
    for i in 0..12 {
        paths.push(rig.png("s1", &format!("p{i}.png"), b"abc"));
    }
    let plan = storage::session_attachments(rig.usage("s1"), &[Kind::Screenshots]);
    for p in &paths[..11] {
        fs::remove_file(p).unwrap();
    }

    let err = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap_err();
    let stale = stale_plan_error(&err).expect("mass invalidation should be stale");
    assert_eq!(stale.code, "mass_invalidated");
    assert!(paths[11].exists(), "大面积失效时应整体拒绝执行，最后一个文件也不删");
}

#[test]
fn 目录代际替换后旧计划失效() {
    let rig = Rig::new("root-replaced");
    rig.make_session("s1");
    let f = rig.png("s1", "a.png", b"abc");
    let plan = storage::session_attachments(rig.usage("s1"), &[Kind::Screenshots]);
    // 删除并重建整个 sessions 目录（新 inode 代际）
    let moved = rig.paths.home.join("sessions-old");
    fs::rename(rig.paths.sessions_dir(), &moved).unwrap();
    fs::create_dir_all(rig.paths.sessions_dir()).unwrap();

    let err = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap_err();
    assert_eq!(stale_plan_error(&err).map(|s| s.code.as_str()), Some("root_replaced"));
    assert!(moved.join("s1.artifacts/a.png").exists() && f.parent().is_some());
}

#[test]
fn s08_只需要清理日志时跳过完整会话复扫() {
    let rig = Rig::new("s08-log-only");
    for i in 0..20 {
        let id = format!("s{i}");
        rig.make_session(&id);
        rig.png(&id, "a.png", b"some image bytes");
    }
    let old = SystemTime::now() - Duration::from_secs(40 * 24 * 3600);
    let log_dir = rig.paths.logs_dir();
    fs::create_dir_all(&log_dir).unwrap();
    let rotated = log_dir.join("dajieguo.log.1");
    fs::write(&rotated, b"old rotated log").unwrap();
    fs::File::create(log_dir.join("dajieguo.log")).unwrap();

    rig.core
        .config
        .update(|c| {
            c.storage.automatic = true;
            c.storage.log_days = 30;
            c.storage.archived_days = 0;
            c.storage.screenshot_days = 0;
            c.storage.output_days = 0;
            c.storage.checkpoint_days = 0;
        })
        .unwrap();
    let rotated_old = rotated.clone();
    {
        let f = fs::OpenOptions::new().write(true).open(&rotated_old).unwrap();
        f.set_modified(old).unwrap();
    }

    let status = storage::run_due(&rig.core, &HashSet::new(), Utc::now()).unwrap().unwrap();
    let run = status.last_run.unwrap();
    assert_eq!(run.freed, 15);
    assert!(!rotated.exists());
    assert_eq!(run.full_scan_sessions, 0, "纯日志清理绝不能做全量会话复扫");
    let store = JsonlStore::new(rig.paths.sessions_dir()).unwrap();
    for i in 0..20 {
        assert!(store.meta(&format!("s{i}")).unwrap().is_some());
    }
}
