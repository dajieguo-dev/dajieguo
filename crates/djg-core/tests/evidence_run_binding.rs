//! P0 验证证据跨轮错配回归：显式 run_id 严格绑定、旧记录唯一确认判据、重启后读取与字段兼容。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use djg_core::evidence::{RunEvidence, VerificationReport, bound_evidence_index, run_record_agent_run_id};
use djg_core::schedule::{RunRecord, RunStatus, Task};
use djg_core::store::{MemoryStore, SessionStore};
use djg_core::{Harness, RuntimeSettings, SessionEvent, SessionMeta};
use serde_json::json;
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("djg-ev-bind-{tag}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct DiskArtifactStore {
    inner: MemoryStore,
    root: PathBuf,
}

impl SessionStore for DiskArtifactStore {
    fn durable(&self) -> bool {
        false
    }
    fn create(&self, meta: &SessionMeta) -> std::io::Result<()> {
        self.inner.create(meta)
    }
    fn append(&self, id: &str, event: &SessionEvent) -> std::io::Result<()> {
        self.inner.append(id, event)
    }
    fn save_meta(&self, meta: &SessionMeta) -> std::io::Result<()> {
        self.inner.save_meta(meta)
    }
    fn load(&self, id: &str) -> std::io::Result<Option<(SessionMeta, Vec<SessionEvent>)>> {
        self.inner.load(id)
    }
    fn list(&self) -> std::io::Result<Vec<SessionMeta>> {
        self.inner.list()
    }
    fn delete(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete(id)
    }
    fn artifact_dir(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.artifacts"))
    }
}

fn harness_at(root: &Path) -> Harness {
    let store = Arc::new(DiskArtifactStore { inner: MemoryStore::default(), root: root.to_path_buf() });
    Harness::builder(tokio::runtime::Handle::current())
        .store(store)
        .settings(|| RuntimeSettings { auto_title: false, ..Default::default() })
        .build()
}

fn passed_evidence(session_id: &str, run_id: Uuid, start: i64, end: i64) -> RunEvidence {
    RunEvidence {
        session_id: session_id.to_owned(),
        run_id,
        status: RunStatus::Done,
        verification: Some(VerificationReport::passed("all green", Vec::new())),
        started_at_ms: start,
        finished_at_ms: end,
        ..Default::default()
    }
}

fn record(
    id: Option<String>,
    agent_run_id: Option<Uuid>,
    session_id: &str,
    status: RunStatus,
    at: i64,
    end: i64,
) -> RunRecord {
    serde_json::from_value(json!({
        "id": id,
        "agent_run_id": agent_run_id,
        "session_id": session_id,
        "status": status,
        "at": at,
        "finished_at": end,
        "message": "",
    }))
    .unwrap()
}

#[test]
fn run_record_agent_run_id字段向后兼容且可落盘读回() {
    // 旧 JSON 没有 agent_run_id 字段：正常反序列化为 None
    let legacy: RunRecord = serde_json::from_value(json!({
        "id": "abc",
        "session_id": "s1",
        "status": "done",
        "at": 1000,
        "message": "ok"
    }))
    .unwrap();
    assert_eq!(legacy.agent_run_id, None);
    assert_eq!(run_record_agent_run_id(&legacy), None);

    // new_id() 生成的 32 位无连字符 id 也能解析为 UUID 作为旧记录的明确运行号
    let simple_id = djg_core::new_id();
    let simple = record(Some(simple_id.clone()), None, "s1", RunStatus::Done, 1000, 2000);
    assert_eq!(run_record_agent_run_id(&simple).map(|u| u.simple().to_string()), Some(simple_id.clone()));

    // 显式 agent_run_id 优先于 id，序列化字段名为 snake_case 且再次读回不变
    let rid = Uuid::now_v7();
    let explicit = record(Some(simple_id), Some(rid), "s1", RunStatus::Failed, 1000, 2000);
    assert_eq!(run_record_agent_run_id(&explicit), Some(rid));
    let text = serde_json::to_string(&explicit).unwrap();
    assert!(text.contains("\"agent_run_id\""));
    let back: RunRecord = serde_json::from_str(&text).unwrap();
    assert_eq!(back, explicit);
}

#[test]
fn 证据绑定_显式运行号绝不跨轮且旧记录只在唯一可确认时采用() {
    let day_ms = 86_400_000i64;
    let base = 1_700_000_000_000i64;
    let r1 = Uuid::now_v7();
    let r2 = Uuid::now_v7();
    let e1 = passed_evidence("s", r1, base, base + 5_000);
    let e2 = RunEvidence {
        session_id: "s".into(),
        run_id: r2,
        status: RunStatus::Failed,
        started_at_ms: base + day_ms,
        finished_at_ms: base + day_ms + 5_000,
        ..Default::default()
    };
    let list = vec![e1.clone(), e2.clone()];

    // 显式 run_id：只认完全一致，r2 无证据时不退到 r1
    assert_eq!(
        bound_evidence_index(
            std::slice::from_ref(&e1),
            "s",
            Some(r2),
            RunStatus::Failed,
            e2.started_at_ms,
            Some(e2.finished_at_ms)
        ),
        None
    );
    assert_eq!(bound_evidence_index(&list, "s", Some(r1), RunStatus::Done, base, Some(base + 5_000)), Some(0));
    assert_eq!(bound_evidence_index(&list, "other", Some(r1), RunStatus::Done, base, Some(base + 5_000)), None);

    // 旧记录无 run_id：窗口内唯一且终态一致才采用
    assert_eq!(bound_evidence_index(&list, "s", None, RunStatus::Done, base - 1_000, Some(base + 6_000)), Some(0));
    assert_eq!(
        bound_evidence_index(
            &list,
            "s",
            None,
            RunStatus::Failed,
            e2.started_at_ms - 1_000,
            Some(e2.finished_at_ms + 1_000),
        ),
        Some(1)
    );
    // 终态不一致（Failed 记录不采用 Done 证据）与跨窗口歧义都不采用
    assert_eq!(bound_evidence_index(&list, "s", None, RunStatus::Failed, base - 1_000, Some(base + 6_000)), None);
    assert_eq!(bound_evidence_index(&list, "s", None, RunStatus::Done, base, Some(base + day_ms + 5_000)), None);
    assert_eq!(bound_evidence_index(&list, "s", None, RunStatus::Running, base, Some(base + 5_000)), None);
    assert_eq!(bound_evidence_index(&list, "s", None, RunStatus::Done, 0, Some(0)), None);

    // 同一窄窗口内有两条候选也视为歧义
    let twin = passed_evidence("s", Uuid::now_v7(), base + 100, base + 900);
    let ambiguous = vec![e1.clone(), twin];
    assert_eq!(bound_evidence_index(&ambiguous, "s", None, RunStatus::Done, base, Some(base + 5_000)), None);
}

#[tokio::test]
async fn harness跨重启按运行号读证据且两轮相反结果互不串扰() {
    let dir = TempDir::new("harness");
    let day_ms = 86_400_000i64;
    let base = 1_700_000_000_000i64;
    let session_id = format!("sess-{}", djg_core::new_id());
    let r1 = Uuid::now_v7();
    let r2 = Uuid::now_v7();

    {
        let h = harness_at(dir.path());
        h.save_run_evidence(&passed_evidence(&session_id, r1, base, base + 5_000)).unwrap();
        h.shutdown();
    }

    // 模拟重启后的新 Harness 实例读取同一数据目录
    let h = harness_at(dir.path());
    // 记录使用 32 位无连字符 id（new_id 格式）与带连字符 run_id 字符串格式都必须精确命中
    let rec1 = record(Some(r1.simple().to_string()), None, &session_id, RunStatus::Done, base, base + 5_000);
    let rec1_hyphen = record(Some(r1.to_string()), None, &session_id, RunStatus::Done, base, base + 5_000);
    // 第二轮在一天之后、终态 Failed、没有自己的证据文件
    let rec2 = record(
        Some(r2.simple().to_string()),
        Some(r2),
        &session_id,
        RunStatus::Failed,
        base + day_ms,
        base + day_ms + 5_000,
    );

    assert_eq!(h.task_run_verification_grade(&rec1).unwrap(), djg_core::VerificationGrade::Passed);
    assert_eq!(h.task_run_verification_grade(&rec1_hyphen).unwrap(), djg_core::VerificationGrade::Passed);
    assert_eq!(h.task_run_verification_grade(&rec2).unwrap(), djg_core::VerificationGrade::Unverified);
    assert!(h.task_run_evidence(&rec2).unwrap().is_none());
    assert_eq!(rec2.status, RunStatus::Failed);

    // Task::last_run / recent_runs 路径同样不串轮
    let mut task = Task::new("t", "p", djg_core::schedule::Schedule::Every { minutes: 60 }, base);
    task.recent_runs = vec![rec1.clone()];
    task.last_run = Some(rec2.clone());
    assert_eq!(h.task_verification_grade(&task).unwrap(), djg_core::VerificationGrade::Unverified);
    task.last_run = Some(rec1.clone());
    assert_eq!(h.task_verification_grade(&task).unwrap(), djg_core::VerificationGrade::Passed);

    // 第二轮自身有 Failed 证据：返回 Failed 验证结论，第一轮仍 Passed
    let ev2_failed = RunEvidence {
        session_id: session_id.clone(),
        run_id: r2,
        status: RunStatus::Done,
        verification: Some(VerificationReport::failed("case failed", Vec::new())),
        started_at_ms: base + day_ms,
        finished_at_ms: base + day_ms + 5_000,
        ..Default::default()
    };
    assert_eq!(ev2_failed.grade(), djg_core::VerificationGrade::Failed);
    h.save_run_evidence(&ev2_failed).unwrap();
    assert_eq!(h.task_run_verification_grade(&rec2).unwrap(), djg_core::VerificationGrade::Failed);
    assert_eq!(h.task_run_verification_grade(&rec1).unwrap(), djg_core::VerificationGrade::Passed);

    // 第二轮执行终态 Failed 但未跑验证器（verification 为 None）：验证等级为 Unverified，不冒充验证器判了 Failed
    let ev2_exec_failed = RunEvidence { status: RunStatus::Failed, verification: None, ..ev2_failed.clone() };
    h.save_run_evidence(&ev2_exec_failed).unwrap();
    assert_eq!(ev2_exec_failed.status, RunStatus::Failed);
    assert_eq!(h.task_run_verification_grade(&rec2).unwrap(), djg_core::VerificationGrade::Unverified);
    assert_eq!(h.task_run_verification_grade(&rec1).unwrap(), djg_core::VerificationGrade::Passed);

    // 无 id / 无 agent_run_id 的旧格式记录：真实磁盘证据下只有窗口唯一且终态一致才采用，有歧义一律 Unverified
    let legacy_rec1 = record(None, None, &session_id, RunStatus::Done, base, base + 5_000);
    assert_eq!(h.task_run_verification_grade(&legacy_rec1).unwrap(), djg_core::VerificationGrade::Passed);
    let legacy_spanning = record(None, None, &session_id, RunStatus::Done, base, base + day_ms + 5_000);
    assert_eq!(h.task_run_verification_grade(&legacy_spanning).unwrap(), djg_core::VerificationGrade::Unverified);
    // 第一轮附近再放一条窗口内候选，制造同会话两个候选的歧义 → 旧记录不再采用
    h.save_run_evidence(&passed_evidence(&session_id, Uuid::now_v7(), base + 200, base + 1_000)).unwrap();
    assert_eq!(h.task_run_verification_grade(&legacy_rec1).unwrap(), djg_core::VerificationGrade::Unverified);
    h.shutdown();
}
