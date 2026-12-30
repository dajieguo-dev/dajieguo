use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use djg_core::tool::{FileObserver, content_digest};
use djg_core::{Harness, Session, ToolContext};
use djg_plugins::checkpoint::{self, FileCheckpoint, ReadError};
use djg_plugins::storage::{Kind, clean, clean_old_checkpoints};
use djg_plugins::store_jsonl::JsonlStore;
use serde_json::json;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("djg-ckpt-store-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn plain_session(root: &Path, tag: &str) -> (Harness, Arc<Session>, PathBuf) {
    let ws = root.join(format!("ws-{tag}"));
    fs::create_dir_all(&ws).unwrap();
    let store = Arc::new(JsonlStore::new(root.join(format!("sessions-{tag}"))).unwrap());
    let harness = Harness::builder(tokio::runtime::Handle::current()).store(store).build();
    let session = harness.new_session(ws.clone()).unwrap();
    (harness, session, ws)
}

fn age(path: &Path, secs: u64) {
    let t = SystemTime::now() - Duration::from_secs(secs);
    fs::OpenOptions::new().write(true).open(path).unwrap().set_modified(t).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 真实_write_检查点经公开_read_restore_恢复并找回新建文件() {
    let root = TempRoot::new("real-write");
    let ws = root.0.join("workspace");
    fs::create_dir_all(&ws).unwrap();
    let app = djg_plugins::boot_at(djg_plugins::AppPaths::at(root.0.join("data")), tokio::runtime::Handle::current());
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let cx = || ToolContext {
        harness: app.harness.clone(),
        session: session.clone(),
        call_id: djg_core::new_id(),
        cancel: Default::default(),
        workspace: ws.clone(),
        observer: obs.clone(),
        depth: 0,
        root_run_id: None,
    };
    let write_tool = app.harness.tools().get("write").unwrap();

    let first = write_tool.execute(json!({"path": "note.txt", "content": "v1\n"}), cx()).await;
    let id1 = match first.display {
        Some(djg_core::ToolDisplay::Diff { checkpoint: Some(id), .. }) => id,
        other => panic!("第一次写入应带恢复点编号：{other:?}"),
    };
    let second = write_tool.execute(json!({"path": "note.txt", "content": "v2\n"}), cx()).await;
    let id2 = match second.display {
        Some(djg_core::ToolDisplay::Diff { checkpoint: Some(id), .. }) => id,
        other => panic!("覆盖写入应带恢复点编号：{other:?}"),
    };
    assert_ne!(id1, id2);
    assert!(checkpoint::available(&session, &id1) && checkpoint::available_in(&session.artifact_dir(), &id2));

    let cp1 = checkpoint::read(&session.artifact_dir(), &id1).unwrap();
    assert_eq!(
        (cp1.path.as_path(), cp1.before.as_deref(), cp1.after.as_str()),
        (ws.join("note.txt").as_path(), None, "v1\n")
    );
    let cp2 = checkpoint::read(&session.artifact_dir(), &id2).unwrap();
    assert_eq!((cp2.before.as_deref(), cp2.after.as_str()), (Some("v1\n"), "v2\n"));

    checkpoint::restore(&session, &id2).unwrap();
    assert_eq!(fs::read_to_string(ws.join("note.txt")).unwrap(), "v1\n");

    checkpoint::restore(&session, &id1).unwrap();
    assert!(!ws.join("note.txt").exists(), "恢复新建文件的前一状态（无文件）应把文件移出工作区");
    let recovered: Vec<PathBuf> = fs::read_dir(session.artifact_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("recovered-")))
        .collect();
    assert_eq!(recovered.len(), 1);
    assert_eq!(fs::read_to_string(&recovered[0]).unwrap(), "v1\n");

    assert!(checkpoint::restore(&session, "never-existed").is_err());
    assert!(matches!(checkpoint::read(&session.artifact_dir(), "never-existed"), Err(ReadError::Gone)));
    assert!(matches!(checkpoint::read(&session.artifact_dir(), "../../outside"), Err(ReadError::Gone)));
    assert!(!checkpoint::available_in(&session.artifact_dir(), "../../outside"));

    app.harness.shutdown();
    drop(session);
    drop(app);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checkpoint_read_损坏文件报_damaged_且_hash_文件名防_id_穿越() {
    let root = TempRoot::new("ckpt-read");
    let (harness, session, _ws) = plain_session(&root.0, "a");
    let artifacts = session.artifact_dir();
    let dir = artifacts.join("checkpoints");
    fs::create_dir_all(&dir).unwrap();

    assert!(matches!(checkpoint::read(&artifacts, "missing"), Err(ReadError::Gone)));
    assert!(!ReadError::Gone.message().is_empty());

    let bad_id = "damaged-call";
    let bad_file = dir.join(format!("{}.json", content_digest(bad_id.as_bytes())));
    fs::write(&bad_file, b"{broken json").unwrap();
    assert!(checkpoint::available_in(&artifacts, bad_id), "文件存在即可用性探测为真");
    assert!(matches!(checkpoint::read(&artifacts, bad_id), Err(ReadError::Damaged(_))));

    let traversal_id = "../../evil";
    assert!(!checkpoint::available_in(&artifacts, traversal_id));
    assert!(matches!(checkpoint::read(&artifacts, traversal_id), Err(ReadError::Gone)));
    assert!(!root.0.join("evil").exists());
    harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_batch_成功顺序回调与新建文件移入_recovered() {
    let root = TempRoot::new("batch-ok");
    let (harness, session, ws) = plain_session(&root.0, "a");
    fs::create_dir_all(session.artifact_dir()).unwrap();

    let a = ws.join("a.txt");
    let b = ws.join("b.txt");
    let new_file = ws.join("new.txt");
    fs::write(&a, "a1").unwrap();
    fs::write(&b, "b1").unwrap();
    fs::write(&new_file, "n1").unwrap();
    let files = vec![
        FileCheckpoint { path: a.clone(), before: Some("a0".into()), after: "a1".into() },
        FileCheckpoint { path: new_file.clone(), before: None, after: "n1".into() },
        FileCheckpoint { path: b.clone(), before: Some("b0".into()), after: "b1".into() },
    ];

    let mut progress = Vec::new();
    let report = checkpoint::restore_batch(&session, &files, |done, total, path| {
        progress.push((done, total, path.to_path_buf()));
    });
    assert!(report.is_ok(), "{report:?}");
    assert!(report.error(&ws).is_none());
    assert_eq!(report.restored, vec![a.clone(), new_file.clone(), b.clone()]);
    assert_eq!(progress, vec![(0, 3, a.clone()), (1, 3, new_file.clone()), (2, 3, b.clone())]);
    assert_eq!(fs::read_to_string(&a).unwrap(), "a0");
    assert_eq!(fs::read_to_string(&b).unwrap(), "b0");
    assert!(!new_file.exists());

    let recovered: Vec<PathBuf> = fs::read_dir(session.artifact_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("recovered-")))
        .collect();
    assert_eq!(recovered.len(), 1);
    assert_eq!(fs::read_to_string(&recovered[0]).unwrap(), "n1");
    harness.shutdown();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_预检拒绝符号链接目录逃逸和符号链接文件且整批零写入() {
    let root = TempRoot::new("symlink-escape");
    let (harness, session, ws) = plain_session(&root.0, "a");
    let outside = root.0.join("outside");
    fs::create_dir_all(outside.join("real_dir")).unwrap();
    fs::write(outside.join("real_dir/f.txt"), "after").unwrap();
    fs::write(outside.join("real.txt"), "after").unwrap();

    std::os::unix::fs::symlink(outside.join("real_dir"), ws.join("sub_link")).unwrap();
    std::os::unix::fs::symlink(outside.join("real.txt"), ws.join("file_link.txt")).unwrap();

    let good = ws.join("good.txt");
    fs::write(&good, "g1").unwrap();
    let good_cp = FileCheckpoint { path: good.clone(), before: Some("g0".into()), after: "g1".into() };
    let escapes = [
        FileCheckpoint { path: ws.join("sub_link/f.txt"), before: Some("before".into()), after: "after".into() },
        FileCheckpoint { path: ws.join("file_link.txt"), before: Some("before".into()), after: "after".into() },
    ];

    for escape in &escapes {
        let good_item =
            FileCheckpoint { path: good_cp.path.clone(), before: good_cp.before.clone(), after: good_cp.after.clone() };
        let escape_item =
            FileCheckpoint { path: escape.path.clone(), before: escape.before.clone(), after: escape.after.clone() };
        let mut progress_calls = 0usize;
        let report = checkpoint::restore_batch(&session, &[good_item, escape_item], |_, _, _| {
            progress_calls += 1;
        });
        assert!(!report.is_ok());
        assert_eq!(report.refused.as_ref().map(|(p, _)| p), Some(&escape.path));
        assert!(report.restored.is_empty() && report.failed.is_none() && report.waiting.is_empty());
        assert_eq!(progress_calls, 0, "预检失败发生在任何 progress 回调和写盘之前");
        assert!(report.error(&ws).is_some());
        assert_eq!(fs::read_to_string(&good).unwrap(), "g1");
    }
    assert_eq!(fs::read_to_string(outside.join("real_dir/f.txt")).unwrap(), "after");
    assert_eq!(fs::read_to_string(outside.join("real.txt")).unwrap(), "after");
    harness.shutdown();
}

#[test]
fn storage_按时间清理恢复版本与附件软链接清理不碰外部目标() {
    let root = TempRoot::new("storage-clean");
    let sessions_dir = root.0.join("sessions");
    let s1_art = sessions_dir.join("s1.artifacts");
    let ckpt_dir = s1_art.join("checkpoints");
    fs::create_dir_all(&ckpt_dir).unwrap();

    let cp = FileCheckpoint { path: root.0.join("w/a.txt"), before: Some("x".into()), after: "y".into() };
    let old_json = ckpt_dir.join("old.json");
    let new_json = ckpt_dir.join("new.json");
    fs::write(&old_json, serde_json::to_vec(&cp).unwrap()).unwrap();
    fs::write(&new_json, serde_json::to_vec(&cp).unwrap()).unwrap();
    age(&old_json, 7200);
    let old_size = fs::metadata(&old_json).unwrap().len();

    fs::create_dir_all(sessions_dir.join("s2.artifacts")).unwrap();
    let ignored_json = root.0.join("not_artifacts/checkpoints/ignored.json");
    fs::create_dir_all(ignored_json.parent().unwrap()).unwrap();
    fs::write(&ignored_json, b"{}").unwrap();
    age(&ignored_json, 7200);

    let cutoff = SystemTime::now() - Duration::from_secs(3600);
    let freed = clean_old_checkpoints(&sessions_dir, cutoff).unwrap();
    assert_eq!(freed, old_size);
    assert!(!old_json.exists() && new_json.exists());
    assert!(ignored_json.exists(), "非 .artifacts 目录不属于会话附件，不应清理");
    assert_eq!(clean_old_checkpoints(&sessions_dir, cutoff).unwrap(), 0);

    #[cfg(unix)]
    let link_size = {
        let external_target = root.0.join("keep_me.bin");
        fs::write(&external_target, vec![b'z'; 100]).unwrap();
        let evil_link = s1_art.join("evil.png");
        std::os::unix::fs::symlink(&external_target, &evil_link).unwrap();
        fs::symlink_metadata(&evil_link).unwrap().len()
    };
    #[cfg(not(unix))]
    let link_size = 0u64;

    fs::write(s1_art.join("shot.jpg"), b"0123456789").unwrap();
    fs::write(s1_art.join("out.txt"), b"01234567890123456789").unwrap();
    fs::write(s1_art.join("keep.dat"), b"unknown kind").unwrap();
    fs::create_dir_all(s1_art.join("nested_dir")).unwrap();
    fs::write(s1_art.join("nested_dir/inner.txt"), "keep dir").unwrap();

    let cleaned = clean(&sessions_dir, &["s1".to_string()], &[Kind::Screenshots, Kind::Outputs]).unwrap();
    assert_eq!(cleaned, link_size + 10 + 20);
    #[cfg(unix)]
    {
        assert!(fs::symlink_metadata(s1_art.join("evil.png")).is_err(), "只移除符号链接本身");
        assert_eq!(fs::read(root.0.join("keep_me.bin")).unwrap(), vec![b'z'; 100], "软链接指向的外部文件不能被波及");
    }
    assert!(!s1_art.join("shot.jpg").exists() && !s1_art.join("out.txt").exists());
    assert!(s1_art.join("keep.dat").exists() && s1_art.join("nested_dir/inner.txt").exists());
    assert!(new_json.exists());

    let new_size = fs::metadata(&new_json).unwrap().len();
    let freed_ck = clean(&sessions_dir, &["s1".to_string()], &[Kind::Checkpoints]).unwrap();
    assert!(freed_ck >= new_size);
    assert!(!ckpt_dir.exists(), "清完全部恢复版本后空目录应收掉");
    assert_eq!(clean(&sessions_dir, &["missing".to_string()], &[Kind::Checkpoints]).unwrap(), 0);
}
