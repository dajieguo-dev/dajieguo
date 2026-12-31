//! `CleanupPlan::exclude_sessions`（S04 预览逐项排除）：确认排除同时作用于计划项、候选文件与真实执行。

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use chrono::Utc;
use djg_core::store::SessionStore;
use djg_plugins::storage::{self, RecoveredPolicy};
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
        let home =
            std::env::temp_dir().join(format!("djg-plan-exclude-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&home).unwrap();
        let paths = AppPaths::at(home.join("data"));
        paths.ensure().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let core = boot_at(paths.clone(), runtime.handle().clone());
        Self { home, paths, core, _runtime: runtime }
    }

    fn store(&self) -> JsonlStore {
        JsonlStore::new(self.paths.sessions_dir()).unwrap()
    }

    fn make_session(&self, id: &str, archived: bool, parent: Option<&str>) -> djg_core::session::SessionMeta {
        let old = Utc::now() - chrono::TimeDelta::days(40);
        let mut value = serde_json::json!({
            "id": id,
            "title": format!("标题 {id}"),
            "workspace": self.home,
            "created_at": old,
            "updated_at": old,
        });
        if archived {
            value["archived_at"] = serde_json::json!(old);
        }
        if let Some(root) = parent {
            value["parent"] = serde_json::json!({
                "session_id": id,
                "root_session_id": root,
                "call_id": "c1",
                "depth": 1,
            });
        }
        let meta: djg_core::session::SessionMeta = serde_json::from_value(value).unwrap();
        self.store().create(&meta).unwrap();
        meta
    }

    fn artifact(&self, session: &str, name: &str, bytes: usize) -> PathBuf {
        let path = self.paths.sessions_dir().join(format!("{session}.artifacts/{name}"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![b'x'; bytes]).unwrap();
        path
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.core.harness.shutdown();
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn 排除同时移除归档项与附件项并真实阻止删除() {
    let rig = Rig::new("mixed");
    rig.make_session("s1", true, None);
    rig.make_session("s2", true, None);
    rig.make_session("s3", false, None);
    rig.artifact("s1", "shot.png", 100);
    let s2_png = rig.artifact("s2", "shot.png", 200);
    let s3_png = rig.artifact("s3", "old.png", 300);
    let old_time = SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
    fs::File::options().write(true).open(&s3_png).unwrap().set_modified(old_time).unwrap();
    rig.store()
        .save_meta(&{
            let mut m = rig.store().meta("s3").unwrap().unwrap();
            m.updated_at = Utc::now();
            m
        })
        .unwrap();

    rig.core
        .config
        .update(|c| {
            c.storage.archived_days = 30;
            c.storage.screenshot_days = 30;
        })
        .unwrap();
    let settings = rig.core.config.get().storage.clone();
    let mut plan = storage::preview(&rig.paths, &settings, &HashSet::new(), SystemTime::now()).unwrap();
    assert_eq!(plan.archived, 2, "s1、s2 命中归档规则");
    assert!(plan.candidate_files().any(|c| c.path == s3_png), "s3 未归档但有到期截图候选");

    let mut excluded = HashSet::new();
    excluded.insert("s2".to_owned());
    excluded.insert("s3".to_owned());
    let removed = plan.exclude_sessions(&excluded);
    assert_eq!(removed, 2, "移除 s2 的归档删除项与 s3 的附件项");
    assert_eq!(plan.archived, 1);
    assert_eq!(plan.attachment_bytes[0], 0, "s3 的截图字节不再计入附件汇总");
    assert!(!plan.candidate_files().any(|c| c.path == s3_png));
    assert_eq!(plan.archived_sessions().map(|u| u.id.as_str()).collect::<Vec<_>>(), vec!["s1"]);
    assert_eq!(plan.planned_session_count(), 1);

    let status = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap();
    let result = status.last_run.unwrap();
    assert!(result.deleted >= 1, "{result:?}");
    assert!(rig.store().meta("s1").unwrap().is_none(), "未排除的 s1 被删除");
    assert!(rig.store().meta("s2").unwrap().is_some(), "被排除的 s2 必须保留");
    assert!(s2_png.exists(), "被排除会话 s2 的附件必须保留");
    assert!(rig.store().meta("s3").unwrap().is_some(), "被排除的 s3 必须保留");
    assert!(s3_png.exists(), "被排除会话 s3 的候选附件绝不能通过附件类别被删");
}

#[test]
fn 排除子会话编号也移除所属家族计划项() {
    let rig = Rig::new("family");
    rig.make_session("root", true, None);
    rig.make_session("kid", false, Some("root"));
    rig.artifact("kid", "shot.png", 50);
    let usage = storage::scan(&rig.paths).sessions.into_iter().find(|u| u.id == "root").unwrap();
    assert_eq!(usage.family.len(), 2);

    let mut plan = storage::session_deletion(usage);
    let mut excluded = HashSet::new();
    excluded.insert("kid".to_owned());
    assert_eq!(plan.exclude_sessions(&excluded), 1, "按家族成员 id 排除同样命中整个计划项");
    assert!(plan.is_empty());
}

#[test]
fn 排除手动删除计划后重算恢复文件与保留标记() {
    let rig = Rig::new("recovered");
    rig.make_session("d1", false, None);
    rig.artifact("d1", "recovered-notes.txt", 123);
    storage::set_session_never_auto_clean(&rig.paths, "d1", true).unwrap();
    let usage = storage::scan(&rig.paths).sessions.into_iter().find(|u| u.id == "d1").unwrap();

    let mut plan = storage::session_deletion_with(usage, RecoveredPolicy::Keep);
    assert_eq!(plan.recovered_summary().0, 1);
    assert!(plan.recovered_summary().1 >= 123);
    assert_eq!(plan.never_auto_clean_manual, vec!["d1".to_owned()]);

    assert_eq!(plan.exclude_sessions(&HashSet::new()), 0);
    assert_eq!(plan.recovered_summary().0, 1);

    let mut excluded = HashSet::new();
    excluded.insert("d1".to_owned());
    assert_eq!(plan.exclude_sessions(&excluded), 1);
    assert_eq!(plan.recovered_summary(), (0, 0));
    assert_eq!(plan.archive_bytes, 0);
    assert!(plan.never_auto_clean_manual.is_empty());
    assert!(plan.is_empty());
}
