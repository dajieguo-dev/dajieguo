use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use djg_core::session::SessionMeta;
use djg_core::store::{SessionStore, WriterState};
use djg_core::{EventKind, NoticeLevel, Part, QueuedMessage, SessionEvent};
use djg_plugins::store_jsonl::JsonlStore;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("djg-store-extra-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn meta_for(id: &str, ws: &Path) -> SessionMeta {
    serde_json::from_value(serde_json::json!({
        "id": id,
        "title": format!("title-{id}"),
        "workspace": ws,
        "created_at": "2025-01-01T00:00:00Z",
        "updated_at": "2025-01-01T00:00:00Z"
    }))
    .unwrap()
}

fn event(seq: u64, kind: EventKind) -> SessionEvent {
    SessionEvent { seq, ts: chrono::Utc::now(), run_id: None, kind }
}

fn notice(seq: u64, text: &str) -> SessionEvent {
    event(seq, EventKind::Notice { level: NoticeLevel::Info, text: text.into() })
}

fn notice_texts(events: &[SessionEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn writer_state_不建锁文件_空批量无副作用_重复创建拒绝且列表跳过坏元数据() {
    let base = TempDirGuard::new("basic");
    let dir = base.0.join("sessions");
    let store = JsonlStore::new(dir.clone()).unwrap();

    assert_eq!(store.writer_state("never"), WriterState::Free);
    assert!(!dir.join("never.lock").exists(), "writer_state 探测不应创建 .lock 文件");
    let (n, res) = store.append_batch("never", &[]);
    assert_eq!(n, 0);
    assert!(res.is_ok());
    assert!(!dir.join("never.lock").exists() && !dir.join("never.jsonl").exists());

    assert!(store.meta("never").unwrap().is_none());
    assert!(store.load("never").unwrap().is_none());
    assert!(store.scan("never", &mut |_| {}).unwrap().is_none());

    let ws = base.0.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let original = meta_for("s1", &ws);
    store.create(&original).unwrap();
    assert!(dir.join("s1.jsonl").exists() && dir.join("s1.meta.json").exists() && dir.join("s1.lock").exists());

    let mut dup = original.clone();
    dup.title = "other title".into();
    let err = store.create(&dup).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(store.meta("s1").unwrap().unwrap().title, "title-s1");

    fs::write(dir.join("meta_only.meta.json"), serde_json::to_vec(&meta_for("meta_only", &ws)).unwrap()).unwrap();
    let (m, events) = store.load("meta_only").unwrap().unwrap();
    assert_eq!(m.id, "meta_only");
    assert!(events.is_empty() && !m.storage_needs_repair);

    fs::write(dir.join("broken.meta.json"), b"{not valid json").unwrap();
    let mut listed = store.list().unwrap();
    listed.sort_by(|a, b| a.id.cmp(&b.id));
    assert_eq!(listed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), vec!["meta_only", "s1"]);
    assert_eq!(store.artifact_dir("s1"), dir.join("s1.artifacts"));
}

#[test]
fn 非递增序号标记修复后_load_剥离压缩并跳号而_scan_保留全部可读事件() {
    let base = TempDirGuard::new("seq");
    let dir = base.0.join("sessions");
    let store = JsonlStore::new(dir.clone()).unwrap();
    let meta = meta_for("s", &base.0);
    store.create(&meta).unwrap();

    let compaction = event(
        2,
        EventKind::Compaction {
            summary: "compact".into(),
            first_kept_seq: 1,
            tokens_before: 10,
            tokens_after: None,
            native: None,
            protected_user_seq: None,
            pruned_outputs: Default::default(),
        },
    );
    store.append_batch("s", &[notice(1, "a"), notice(2, "b")]).1.unwrap();
    store.append_batch("s", &[compaction, notice(3, "c")]).1.unwrap();
    let raw_before = fs::read(dir.join("s.jsonl")).unwrap();

    let (loaded_meta, events) = store.load("s").unwrap().unwrap();
    assert!(loaded_meta.storage_needs_repair);
    assert_eq!(notice_texts(&events), vec!["a", "b", "c"], "load 在序号损坏时去掉压缩切点：{events:?}");
    assert_eq!(events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 4]);

    let mut scanned = Vec::new();
    let scan_meta = store.scan("s", &mut |e| scanned.push(e)).unwrap().unwrap();
    assert!(scan_meta.storage_needs_repair);
    assert_eq!(scanned.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
    assert_eq!(scanned.iter().filter(|e| matches!(e.kind, EventKind::Compaction { .. })).count(), 1);
    assert_eq!(fs::read(dir.join("s.jsonl")).unwrap(), raw_before, "只读 load/scan 不得改写损坏原件");
}

#[test]
fn 已消费排队消息在扫描结果元数据中去重但磁盘元数据不被只读扫描改动() {
    let base = TempDirGuard::new("queue");
    let dir = base.0.join("sessions");
    let store = JsonlStore::new(dir.clone()).unwrap();
    let mut meta = meta_for("q", &base.0);
    meta.pending_inputs = [3u64, 7]
        .into_iter()
        .map(|id| QueuedMessage { id, parts: vec![Part::text(id.to_string())], model: None, sleep: None })
        .collect();
    store.create(&meta).unwrap();
    store
        .append(
            "q",
            &event(
                1,
                EventKind::UserMessage {
                    parts: vec![Part::text("3")],
                    injected: false,
                    queued_id: Some(3),
                    model: None,
                },
            ),
        )
        .unwrap();

    let (loaded_meta, _) = store.load("q").unwrap().unwrap();
    assert_eq!(loaded_meta.pending_inputs.iter().map(|m| m.id).collect::<Vec<_>>(), vec![7]);
    let mut scanned = Vec::new();
    let scan_meta = store.scan("q", &mut |e| scanned.push(e)).unwrap().unwrap();
    assert_eq!(scanned.len(), 1);
    assert_eq!(scan_meta.pending_inputs.iter().map(|m| m.id).collect::<Vec<_>>(), vec![7]);
    assert_eq!(
        store.meta("q").unwrap().unwrap().pending_inputs.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![3, 7],
        "直接读 .meta.json 保持磁盘原文"
    );
}

#[test]
fn 外部追加后旧快照拒绝覆盖元数据_clear_snapshot_后可继续() {
    let base = TempDirGuard::new("snapshot");
    let dir = base.0.join("sessions");
    let store = JsonlStore::new(dir.clone()).unwrap();
    let meta = meta_for("snap", &base.0);
    store.create(&meta).unwrap();
    store.append("snap", &notice(1, "local")).unwrap();
    assert_eq!(store.writer_state("snap"), WriterState::Free);

    let (mut cached_meta, _) = store.load("snap").unwrap().unwrap();
    cached_meta.title = "local rename".into();

    let external = notice(2, "external");
    let mut line = serde_json::to_vec(&external).unwrap();
    line.push(b'\n');
    OpenOptions::new().append(true).open(dir.join("snap.jsonl")).unwrap().write_all(&line).unwrap();

    let err = store.save_meta(&cached_meta).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Other, "快照长度变化时 save_meta 应拒绝用过期视图覆盖");

    store.clear_snapshot("snap");
    store.save_meta(&cached_meta).unwrap();
    store.append("snap", &notice(3, "after")).unwrap();
    let (reloaded, events) = store.load("snap").unwrap().unwrap();
    assert!(!reloaded.storage_needs_repair);
    assert_eq!(reloaded.title, "local rename");
    assert_eq!(notice_texts(&events), vec!["local", "external", "after"]);
}

#[test]
fn delete_清理备份临时附件_force_delete_保留外部持锁文件且释放后可再清() {
    let base = TempDirGuard::new("delete");
    let dir = base.0.join("sessions");
    let store = JsonlStore::new(dir.clone()).unwrap();

    store.create(&meta_for("s1", &base.0)).unwrap();
    store.append("s1", &notice(1, "one")).unwrap();
    let artifacts = store.artifact_dir("s1");
    fs::create_dir_all(&artifacts).unwrap();
    fs::write(artifacts.join("a.txt"), "x").unwrap();
    for suffix in [".jsonl.bak", ".jsonl.bak.v1", ".jsonl.repair.tmp"] {
        fs::write(dir.join(format!("s1{suffix}")), "junk").unwrap();
    }
    fs::write(dir.join("s1.meta.json.tmp"), "junk").unwrap();

    store.delete("s1").unwrap();
    assert!(!dir.join("s1.jsonl").exists() && !dir.join("s1.meta.json").exists() && !artifacts.exists());
    assert!(!dir.join("s1.jsonl.bak").exists() && !dir.join("s1.jsonl.bak.v1").exists());
    assert!(!dir.join("s1.jsonl.repair.tmp").exists() && !dir.join("s1.meta.json.tmp").exists());
    assert!(dir.join("s1.lock").exists(), "常规 delete 不 unlink 锁文件");
    assert!(store.load("s1").unwrap().is_none());

    store.force_delete("s1").unwrap();
    assert!(!dir.join("s1.lock").exists(), "空闲后的 force_delete 会顺手回收锁文件");

    store.create(&meta_for("s2", &base.0)).unwrap();
    let held = OpenOptions::new().read(true).write(true).open(dir.join("s2.lock")).unwrap();
    held.try_lock().unwrap();
    store.force_delete("s2").unwrap();
    assert!(!dir.join("s2.jsonl").exists() && !dir.join("s2.meta.json").exists());
    assert!(dir.join("s2.lock").exists(), "外部持锁时绝不能 unlink 锁文件破坏跨进程互斥");
    assert_eq!(store.writer_state("s2"), WriterState::HeldElsewhere);
    drop(held);
    assert_eq!(store.writer_state("s2"), WriterState::Free);
}

#[test]
fn jsonl_store_与_storage_clean_拒绝路径穿越会话_id() {
    let g = TempDirGuard::new("id-traversal");
    let store_dir = g.0.join("store");
    let store = JsonlStore::new(store_dir.clone()).unwrap();
    let victim_log = g.0.join("victim.jsonl");
    let victim_meta = g.0.join("victim.meta.json");
    fs::write(&victim_log, b"line\n").unwrap();
    fs::write(&victim_meta, b"{}").unwrap();

    assert!(store.force_delete("../victim").is_err());
    assert!(store.delete("../victim").is_err());
    assert!(store.load("../victim").is_err());
    assert!(store.meta("../victim").is_err());
    assert!(store.claim("../escape_lock").is_err());
    let (n, res) = store.append_batch("../victim", &[]);
    assert_eq!(n, 0);
    assert!(res.is_err());
    assert_eq!(store.writer_state("../victim"), WriterState::Free);
    assert!(store.artifact_dir("../victim").starts_with(&store_dir));
    assert!(store.create(&meta_for("../evil", &g.0)).is_err());
    assert!(victim_log.exists() && victim_meta.exists(), "目录外文件不得被删除");
    assert!(!g.0.join("escape_lock.lock").exists());

    let outside = g.0.join("outside.artifacts");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("a.png"), b"data").unwrap();
    let sessions_dir = g.0.join("sessions_clean");
    fs::create_dir_all(&sessions_dir).unwrap();
    assert!(
        djg_plugins::storage::clean(&sessions_dir, &["../outside".into()], &[djg_plugins::storage::Kind::Outputs],)
            .is_err()
    );
    assert!(outside.join("a.png").exists());
}
