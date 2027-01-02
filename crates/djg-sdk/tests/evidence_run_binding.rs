//! P0 SDK 层验证证据跨轮错配回归：真实运行产出证据 + 缺证据失败轮查询。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use djg_core::evidence::{RunEvidence, VerificationReport, run_evidence_path};
use djg_core::schedule::{RunRecord, RunStatus, Task};
use djg_core::store::{MemoryStore, SessionStore};
use djg_core::{
    ChunkStream, LlmAdapter, LlmError, LlmRequest, ModelRef, ProviderConfig, ProviderDirectory, RuntimeSettings,
    SessionEvent, SessionMeta, StreamChunk,
};
use djg_sdk::{Client, FinishReason, RunStatus as SdkRunStatus, minimal_builder};
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("djg-sdk-ev-bind-{}", uuid::Uuid::new_v4()));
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

fn ensure_home(dir: &Path) {
    // SAFETY: 每个测试二进制内只写一次临时数据目录，不碰真实 ~/.dajieguo。
    unsafe { std::env::set_var("DAJIEGUO_HOME", dir) };
}

struct RootStore {
    inner: MemoryStore,
    root: PathBuf,
}

impl SessionStore for RootStore {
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

struct MockModel {
    fail: AtomicBool,
}

impl ProviderDirectory for MockModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(json!({
                "id": "mockp",
                "name": "mockp",
                "protocol": "mockproto-bind",
                "base_url": "http://127.0.0.1:9",
                "models": [{"id": "m"}]
            }))
            .unwrap(),
        ]
    }
}

#[async_trait]
impl LlmAdapter for MockModel {
    fn protocol(&self) -> &str {
        "mockproto-bind"
    }

    async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(LlmError::Auth("simulated auth failure".into()));
        }
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(StreamChunk::Text("done".into())),
            Ok(StreamChunk::Finish(FinishReason::Stop)),
        ])))
    }
}

fn build_client(store: Arc<dyn SessionStore>, model: Arc<MockModel>) -> Client {
    let model_for_settings = model.clone();
    let mut b = minimal_builder(tokio::runtime::Handle::current()).store(store).providers(model).settings(move || {
        RuntimeSettings {
            default_model: Some(ModelRef::new("mockp", "m")),
            auto_title: false,
            max_retries: 0,
            idle_timeout_secs: 10,
            first_response_timeout_secs: 10,
            ..Default::default()
        }
    });
    b.adapter(model_for_settings);
    Client::from_harness(b.build())
}

fn run_record_json(value: Value) -> RunRecord {
    serde_json::from_value(value).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sdk查询第二轮无证据失败轮绝不借第一轮通过证据且重启后一致() {
    let dir = TempDir::new();
    ensure_home(dir.path());
    let store = Arc::new(RootStore { inner: MemoryStore::default(), root: dir.path().join("store") });
    let model = Arc::new(MockModel { fail: AtomicBool::new(false) });
    let client = build_client(store.clone(), model.clone());

    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    let session = client.new_session(ws).unwrap();
    let sid = session.id.clone();

    // 第一轮：真实跑通并通过宿主验证器 → 落盘 Passed 证据
    let r1 = client
        .run_unattended_and_verify(&sid, "round 1", |_| VerificationReport::passed("round1 ok", Vec::new()))
        .await
        .unwrap();
    assert_eq!(r1.outcome.status, SdkRunStatus::Done);
    let run1 = r1.outcome.run_id.unwrap();
    assert_eq!(client.verification_grade_for_run(&sid, run1).unwrap(), Some(djg_core::VerificationGrade::Passed));

    // 第二轮：同一失败路径真实跑出 Failed 终态与不同 run_id，随后模拟证据持久化失败（删除第二轮证据文件）
    model.fail.store(true, Ordering::SeqCst);
    let r2 = client.run_unattended(&sid, "round 2").await.unwrap();
    let run2 = r2.outcome.run_id.unwrap();
    assert_ne!(run1, run2);
    assert_eq!(r2.outcome.status, SdkRunStatus::Failed);
    let p2 = run_evidence_path(&client.harness().artifact_dir(&sid), run2);
    assert!(p2.exists(), "SDK 默认会先写第二轮证据文件，用于模拟落盘失败前确实存在");
    std::fs::remove_file(&p2).unwrap();

    // 有显式 agent_run_id 的第二轮记录
    let rec2: RunRecord = run_record_json(json!({
        "id": run2.simple().to_string(),
        "agent_run_id": run2,
        "session_id": sid,
        "status": "failed",
        "at": chrono_ms_now() - 10_000,
        "finished_at": chrono_ms_now(),
        "message": "auth failed"
    }));
    assert_eq!(rec2.status, RunStatus::Failed);
    assert_eq!(client.task_run_verification_grade(&rec2).unwrap(), djg_core::VerificationGrade::Unverified);
    assert_ne!(client.task_run_verification_grade(&rec2).unwrap(), djg_core::VerificationGrade::Passed);
    assert_eq!(client.verification_grade_for_run(&sid, run2).unwrap(), None);
    assert!(client.run_evidence(&sid, run2).unwrap().is_none());
    assert_eq!(client.verification_grade_for_run(&sid, run1).unwrap(), Some(djg_core::VerificationGrade::Passed));

    // task_verification_grade 走 last_run / recent_runs 也不会串到第一轮
    let mut task = Task::new("t", "p", djg_core::schedule::Schedule::Every { minutes: 60 }, chrono_ms_now());
    task.recent_runs = vec![run_record_json(json!({
        "id": run1.to_string(), "session_id": sid, "status": "done", "at": chrono_ms_now() - 86_400_000, "finished_at": chrono_ms_now() - 86_399_000
    }))];
    task.last_run = Some(rec2.clone());
    assert_eq!(client.task_verification_grade(&task).unwrap(), djg_core::VerificationGrade::Unverified);

    // 无 agent_run_id 的旧记录：id 为 32 位无连字符 run_id 或带连字符 UUID 都能精确命中第一轮，而不会配错第二轮
    let legacy_rec1_simple = run_record_json(json!({
        "id": run1.simple().to_string(), "session_id": sid, "status": "done", "at": chrono_ms_now() - 100_000, "finished_at": chrono_ms_now()
    }));
    assert_eq!(client.task_run_verification_grade(&legacy_rec1_simple).unwrap(), djg_core::VerificationGrade::Passed);

    // 模拟重启后的第二个 Client（共享底层存储与证据目录）结论一致
    let client2 = build_client(store.clone(), model.clone());
    assert_eq!(client2.task_run_verification_grade(&rec2).unwrap(), djg_core::VerificationGrade::Unverified);
    assert_eq!(client2.task_run_verification_grade(&legacy_rec1_simple).unwrap(), djg_core::VerificationGrade::Passed);

    // 第二轮自身有 Failed 验证证据时，SDK 查询返回 Failed 而非 Unverified/Passed
    let ev2 = RunEvidence {
        session_id: sid.clone(),
        run_id: run2,
        status: RunStatus::Done,
        verification: Some(djg_sdk::VerificationReport::failed("round2 verify failed", Vec::new())),
        started_at_ms: chrono_ms_now() - 5_000,
        finished_at_ms: chrono_ms_now(),
        ..Default::default()
    };
    client.harness().save_run_evidence(&ev2).unwrap();
    assert_eq!(client.task_run_verification_grade(&rec2).unwrap(), djg_core::VerificationGrade::Failed);
    assert_eq!(client.verification_grade_for_run(&sid, run2).unwrap(), Some(djg_core::VerificationGrade::Failed));
    assert_eq!(client2.task_run_verification_grade(&rec2).unwrap(), djg_core::VerificationGrade::Failed);

    client.harness().shutdown();
    client2.harness().shutdown();
}

fn chrono_ms_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}
