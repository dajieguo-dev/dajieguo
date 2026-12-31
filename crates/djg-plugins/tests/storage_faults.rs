//! Q02 故障注入集成测试：只读目录、删除失败、真实权限失败后的自动清理恢复重试。
//! 磁盘写满注入与模拟进程中途崩溃在 `storage/cleanup.rs` 单元测试（`cfg(test)` 钩子）中覆盖。
#![cfg(unix)]

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::Utc;
use djg_core::store::SessionStore;
use djg_plugins::storage::{self, CleanupRunState, Kind};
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
        let home = std::env::temp_dir().join(format!("djg-fault-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&home).unwrap();
        let paths = AppPaths::at(home.join("data"));
        paths.ensure().unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let core = boot_at(paths.clone(), runtime.handle().clone());
        Self { home, paths, core, _runtime: runtime }
    }

    fn archived_old(&self, id: &str) {
        let old = Utc::now() - chrono::TimeDelta::days(40);
        let meta: djg_core::session::SessionMeta = serde_json::from_value(serde_json::json!({
            "id": id, "title": id, "workspace": self.home, "created_at": old, "updated_at": old, "archived_at": old,
        }))
        .unwrap();
        JsonlStore::new(self.paths.sessions_dir()).unwrap().create(&meta).unwrap();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.core.harness.shutdown();
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[cfg(unix)]
struct ChmodRestore {
    path: PathBuf,
    mode: u32,
}

#[cfg(unix)]
impl Drop for ChmodRestore {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

/// 判断只读权限在当前用户下是否真的生效（root 下 chmod 拦不住，返回 false 让调用方跳过）。
#[cfg(unix)]
fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".probe-{}", djg_core::new_id()));
    match fs::write(&probe, b"x") {
        Ok(()) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

#[cfg(unix)]
#[test]
fn 只读附件目录导致逐文件删除失败但不误删也不中断整批() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new("ro-artifacts");
    rig.make_ro_session_files();
    let f1 = rig.paths.sessions_dir().join("ro.artifacts/a.png");
    let f2 = rig.paths.sessions_dir().join("ro.artifacts/b.png");
    let artifacts_dir = rig.paths.sessions_dir().join("ro.artifacts");
    let _restore = ChmodRestore { path: artifacts_dir.clone(), mode: 0o755 };
    fs::set_permissions(&artifacts_dir, fs::Permissions::from_mode(0o555)).unwrap();
    if dir_writable(&artifacts_dir) {
        // root 运行环境无法靠权限模拟，跳过（不当作失败）
        fs::set_permissions(&artifacts_dir, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }

    let plan = storage::session_attachments(
        storage::scan(&rig.paths).sessions.into_iter().find(|s| s.id == "ro").unwrap(),
        &[Kind::Screenshots],
    );
    // 注意：上面 plan 在目录变只读后构造，列文件本身只读可行，指纹读取只读也可行
    let result = storage::run_manual(&rig.core, plan, &HashSet::new()).unwrap().last_run.unwrap();
    assert_eq!(result.deleted_files, 0);
    assert_eq!(result.failed_files, 2, "两个文件都尝试删除并如实记录失败：{result:?}");
    assert!(f1.exists() && f2.exists(), "只读目录里文件不能被删掉");
}

impl Rig {
    fn make_ro_session_files(&self) {
        self.archived_old("ro");
        let dir = self.paths.sessions_dir().join("ro.artifacts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.png"), b"12345").unwrap();
        fs::write(dir.join("b.png"), b"67890").unwrap();
    }
}

#[cfg(unix)]
#[test]
fn 只读会话目录删除失败后保留可重试认领_权限恢复后不等周期立即重试() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new("ro-sessions-retry");
    rig.archived_old("ro-arch");
    rig.core
        .config
        .update(|c| {
            c.storage.automatic = true;
            c.storage.archived_days = 30;
            c.storage.checkpoint_days = 0;
            c.storage.interval_days = 7;
        })
        .unwrap();

    let sessions_dir = rig.paths.sessions_dir();
    let _restore = ChmodRestore { path: sessions_dir.clone(), mode: 0o755 };
    fs::set_permissions(&sessions_dir, fs::Permissions::from_mode(0o555)).unwrap();
    if dir_writable(&sessions_dir) {
        fs::set_permissions(&sessions_dir, fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }

    let now = Utc::now();
    let first = storage::run_due(&rig.core, &HashSet::new(), now).unwrap();
    assert!(first.is_some(), "到了清理周期应当执行（并失败）");
    assert!(rig.store_meta_exists("ro-arch"), "删除失败后元数据必须还在，不能丢会话");

    let claim = storage::read_pending_claim(&rig.paths).unwrap().expect("失败后保留可重试认领记录");
    assert_eq!(claim.state, CleanupRunState::Failed);
    assert_eq!(claim.done_session_ids.len(), 0);

    // 恢复目录写权限，远未到 7 天周期，立即重试并完成
    fs::set_permissions(&sessions_dir, fs::Permissions::from_mode(0o755)).unwrap();
    let second = storage::run_due(&rig.core, &HashSet::new(), now + chrono::TimeDelta::minutes(5)).unwrap();
    let status = second.expect("有未完成认领时不等周期立即重试");
    assert!(status.last_run.unwrap().resumed_claim);
    assert!(!rig.store_meta_exists("ro-arch"), "重试后目标会话已清理");
    assert!(storage::read_pending_claim(&rig.paths).unwrap().is_none());
}

impl Rig {
    fn store_meta_exists(&self, id: &str) -> bool {
        JsonlStore::new(self.paths.sessions_dir()).unwrap().meta(id).unwrap().is_some()
    }
}
