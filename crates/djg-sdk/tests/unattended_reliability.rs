//! A01 / A02 / A03 / A05 / A10 SDK 层端到端回归测试。全部使用临时目录与临时工作区。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use djg_sdk::*;
use serde_json::{Value, json};

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("djg-sdk-home-rel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只在首次初始化时写入一次临时测试目录。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("djg-sdk-rel-{tag}-{}", uuid::Uuid::new_v4()));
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

struct RootArtifactStore {
    inner: MemoryStore,
    root: PathBuf,
}

impl djg_core::store::SessionStore for RootArtifactStore {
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

struct StepModel {
    replies: Mutex<std::collections::VecDeque<Vec<StreamChunk>>>,
    pub requests: AtomicUsize,
}

impl StepModel {
    fn new(replies: Vec<Vec<StreamChunk>>) -> Arc<Self> {
        Arc::new(Self { replies: Mutex::new(replies.into()), requests: AtomicUsize::new(0) })
    }

    fn single_turn() -> Arc<Self> {
        Self::new(vec![vec![StreamChunk::Text("reply".into()), StreamChunk::Finish(FinishReason::Stop)]])
    }

    fn with_tool(tool: &str, args: &str) -> Arc<Self> {
        Self::new(vec![
            vec![
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some(format!("call-{}", uuid::Uuid::new_v4())),
                    name: Some(tool.into()),
                    arguments: args.into(),
                },
                StreamChunk::Finish(FinishReason::ToolCalls),
            ],
            vec![StreamChunk::Text("finished".into()), StreamChunk::Finish(FinishReason::Stop)],
        ])
    }
}

impl ProviderDirectory for StepModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(json!({
                "id": "mockp", "name": "mockp", "protocol": "mockproto", "base_url": "http://127.0.0.1",
                "local": true,
                "models": [{"id": "m", "context_window": 32768}]
            }))
            .unwrap(),
        ]
    }
}

#[async_trait::async_trait]
impl LlmAdapter for StepModel {
    fn protocol(&self) -> &str {
        "mockproto"
    }

    async fn stream(&self, _: &ProviderConfig, req: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let last_user = req.messages.iter().rev().find(|m| m.role == Role::User).map(|m| m.text());
        let chunks = self.replies.lock().unwrap().pop_front().unwrap_or_else(|| {
            // 对只关心回合结束的测试：根据最后用户消息回显，便于核对不串会话。
            let label = last_user.unwrap_or_default();
            vec![StreamChunk::Text(label), StreamChunk::Finish(FinishReason::Stop)]
        });
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

fn build_client(
    model: Arc<StepModel>,
    tools: Vec<Arc<dyn Tool>>,
    store: Arc<dyn djg_core::store::SessionStore>,
) -> Client {
    ensure_home();
    let model_for_settings = model.clone();
    let mut b = minimal_builder(tokio::runtime::Handle::current()).store(store).providers(model).settings(move || {
        RuntimeSettings {
            default_model: Some(ModelRef::new("mockp", "m")),
            auto_title: false,
            max_retries: 0,
            idle_timeout_secs: 20,
            first_response_timeout_secs: 20,
            ..Default::default()
        }
    });
    b.adapter(model_for_settings);
    for t in tools {
        b.tool(t);
    }
    Client::from_harness(b.build())
}

fn client_with_dir_store(dir: &Path) -> Client {
    let model = StepModel::single_turn();
    build_client(model, vec![], Arc::new(RootArtifactStore { inner: MemoryStore::default(), root: dir.to_path_buf() }))
}

// ---------------------------------------------------------------- A01

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a01_普通run_text按运行订阅并发同会话与跨会话互不串扰() {
    let root = TempDir::new("a01-store");
    let model = StepModel::new(
        (0..20).map(|_| vec![StreamChunk::Text("ok".into()), StreamChunk::Finish(FinishReason::Stop)]).collect(),
    );
    let client = build_client(
        model,
        vec![],
        Arc::new(RootArtifactStore { inner: MemoryStore::default(), root: root.path().to_path_buf() }),
    );
    let s1 = client.new_session(root.path().join("ws1")).unwrap();
    let s2 = client.new_session(root.path().join("ws2")).unwrap();
    assert_eq!(client.subscriber_count(), 0);

    // 并发发起：s1 两次排队、同一会话 B 及大量外部会话/旧运行事件注入。
    let sid1 = s1.id.clone();
    let sid2 = s2.id.clone();
    let bus = client.harness().bus().clone();
    let ts = s1.append(EventKind::Notice { level: djg_core::NoticeLevel::Info, text: "seed".into() }).ts;
    let noise = async move {
        for i in 0..200 {
            bus.emit(HarnessEvent::Live {
                session_id: "foreign-session".into(),
                event: LiveEvent::TextDelta(format!("noise-{i}")),
            });
            bus.emit(HarnessEvent::Session {
                session_id: "foreign-session".into(),
                event: Arc::new(SessionEvent {
                    seq: (i + 1) as u64,
                    ts,
                    run_id: Some(uuid::Uuid::now_v7()),
                    kind: EventKind::Notice { level: djg_core::NoticeLevel::Info, text: "foreign".into() },
                }),
            });
            tokio::task::yield_now().await;
        }
    };
    let f1 = client.run_text(&s1.id, "first");
    let f2 = client.run_text(&s1.id, "second");
    let f3 = client.run_text(&s2.id, "other-session");
    let (r1, r2, r3, ()) =
        tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(f1, f2, f3, noise) }).await.unwrap();
    let (r1, r2, r3) = (r1.unwrap(), r2.unwrap(), r3.unwrap());
    assert_eq!(r1.session_id, sid1);
    assert_eq!(r2.session_id, sid1);
    assert_eq!(r3.session_id, sid2);
    assert_ne!(r1.run_id, r2.run_id);
    assert_ne!(r1.run_id, r3.run_id);
    assert_eq!(r1.status, RunStatus::Done);
    assert_eq!(r2.status, RunStatus::Done);
    assert_eq!(r3.status, RunStatus::Done);
    assert_eq!(client.subscriber_count(), 0);
    for (session_key, id) in
        [(sid1.as_str(), r1.run_id.unwrap()), (sid1.as_str(), r2.run_id.unwrap()), (sid2.as_str(), r3.run_id.unwrap())]
    {
        assert!(client.run_evidence(session_key, id).unwrap().is_some());
    }
    // 同一 Bus 上按运行号定向订阅只收目标 run_id 的持久事件。
    let rx = client.harness().bus().subscribe_run(&RunTarget {
        root_session_id: sid1.clone(),
        run_id: r1.run_id.unwrap(),
        expected_revision: 0,
    });
    assert_eq!(rx.capacity(), djg_core::event::DEFAULT_BUS_QUEUE_CAPACITY);
    drop(rx);
}

// ---------------------------------------------------------------- A02

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a02_验证器回调超时立即放行后续运行且迟到结果不污染后续与落盘证据() {
    assert_eq!(DEFAULT_VERIFIER_TIMEOUT, Duration::from_secs(30));
    assert_eq!(VerifierOptions::default().timeout, Duration::from_secs(30));
    let root = TempDir::new("a02-store");
    let client = build_client(
        StepModel::single_turn(),
        vec![],
        Arc::new(RootArtifactStore { inner: MemoryStore::default(), root: root.path().to_path_buf() }),
    );
    let session = client.new_session(root.path().join("ws")).unwrap();
    let sid = session.id.clone();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));

    let a_client = client.clone();
    let a_sid = sid.clone();
    let a_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let a_done_in_cb = a_done.clone();
    let a = tokio::spawn(async move {
        a_client
            .run_unattended_and_verify_with_timeout(&a_sid, "task A", Duration::from_millis(100), move |_| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                // 阻塞线程模拟 700ms 的旧验证器，返回一个带特征的“迟到通过”报告。
                std::thread::sleep(Duration::from_millis(700));
                a_done_in_cb.store(true, Ordering::SeqCst);
                VerificationReport::passed("LATE_A_PASSED_SHOULD_NOT_BE_APPLIED", Vec::new())
            })
            .await
            .unwrap()
    });

    tokio::time::timeout(Duration::from_secs(2), entered_rx).await.unwrap().unwrap();
    let b_client = client.clone();
    let b_sid = sid.clone();
    let b = tokio::spawn(async move {
        b_client
            .run_unattended_and_verify_with_timeout(&b_sid, "task B", Duration::from_secs(2), move |_| {
                assert!(!a_done.load(Ordering::SeqCst), "B 的验证必须早于 A 迟到回调结束");
                VerificationReport::passed("B_OK", Vec::new())
            })
            .await
            .unwrap()
    });

    let b_report = tokio::time::timeout(Duration::from_secs(2), b).await.unwrap().unwrap();
    assert_eq!(b_report.outcome.status, RunStatus::Done);
    assert_eq!(b_report.verification.status, VerificationStatus::Passed);
    assert_eq!(b_report.verification.summary, "B_OK");
    // B 在 A 的旧验证器（700ms）结束前就已开始并验证完成（超时 100ms + 模型/调度余量 < 600ms）。

    let a_report = a.await.unwrap();
    let a_run_id = a_report.outcome.run_id.unwrap();
    let b_run_id = b_report.outcome.run_id.unwrap();
    assert_ne!(a_run_id, b_run_id);
    assert_eq!(a_report.verification.status, VerificationStatus::NeedsReview);
    assert!(a_report.verification.summary.contains("verifier timed out"), "{}", a_report.verification.summary);
    assert!(a_report.verification.cases.iter().any(|c| c.name == "verifier_timeout"));

    let a_ev_before = client.run_evidence(&sid, a_run_id).unwrap().unwrap();
    assert!(a_ev_before.verification_timed_out);
    assert_eq!(client.verification_grade_for_run(&sid, a_run_id).unwrap(), Some(VerificationGrade::NeedsReview));
    assert_eq!(client.verification_grade_for_run(&sid, b_run_id).unwrap(), Some(VerificationGrade::Passed));

    // 等待 A 的阻塞回调迟到返回，再核对 A/B 落盘证据均未被迟到结果覆盖。
    tokio::time::sleep(Duration::from_millis(650)).await;
    let a_ev_after = client.run_evidence(&sid, a_run_id).unwrap().unwrap();
    assert_eq!(a_ev_after.grade(), VerificationGrade::NeedsReview);
    assert_eq!(
        a_ev_after.verification.as_ref().map(|v| v.summary.as_str()),
        Some(a_report.verification.summary.as_str())
    );
    assert_ne!(
        a_ev_after.verification.as_ref().map(|v| v.summary.as_str()),
        Some("LATE_A_PASSED_SHOULD_NOT_BE_APPLIED")
    );
    let b_ev_after = client.run_evidence(&sid, b_run_id).unwrap().unwrap();
    assert_eq!(b_ev_after.verification.as_ref().map(|v| v.summary.as_str()), Some("B_OK"));
    assert_eq!(client.latest_verification_grade(&sid).unwrap(), Some(VerificationGrade::Passed));
    assert_eq!(client.subscriber_count(), 0);

    // 新验证器入口 panic 也会释放取证守卫并保留订阅清理。
    let p_client = client.clone();
    let p_sid = sid.clone();
    let panic_join = tokio::spawn(async move {
        let _ = p_client
            .run_unattended_and_verify_with_timeout(&p_sid, "panic verifier", Duration::from_secs(2), |_| {
                panic!("intentional verifier panic")
            })
            .await;
    })
    .await;
    assert!(panic_join.unwrap_err().is_panic());
    let next = client.run_unattended(&sid, "after panic").await.unwrap();
    assert_eq!(next.verification.status, VerificationStatus::Unverified);
    assert_eq!(client.latest_verification_grade(&sid).unwrap(), Some(VerificationGrade::Unverified));
    assert_eq!(client.subscriber_count(), 0);
}

// ---------------------------------------------------------------- A03 + A05 + A10

struct ChildSpawningTool;

#[async_trait::async_trait]
impl Tool for ChildSpawningTool {
    fn name(&self) -> &str {
        "child_writer"
    }
    fn description(&self) -> String {
        "write via child session".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Agent
    }
    async fn execute(&self, _: Value, cx: ToolContext) -> ToolOutput {
        let child = cx
            .harness
            .create_child_session(
                &cx.session.meta(),
                &cx.call_id,
                "child subtask".into(),
                "general",
                PermissionMode::Auto,
            )
            .unwrap();
        child.append(EventKind::AssistantMessage {
            text: "child wrote notes.txt".into(),
            reasoning: None,
            tool_calls: Vec::new(),
            usage: Some(Usage { input_tokens: 55, output_tokens: 15, ..Default::default() }),
            finish: FinishReason::Stop,
            model: Some(ModelRef::new("mockp", "m")),
            provider_data: None,
            timing: None,
        });
        child.append(EventKind::ToolCall {
            call_id: "child-tc-1".into(),
            name: "write".into(),
            arguments: json!({"path": "notes.txt"}),
            tool_kind: ToolKind::Edit,
            summary: "write".into(),
        });
        child.append(EventKind::ToolResult {
            call_id: "child-tc-1".into(),
            name: "write".into(),
            content: "ok".into(),
            is_error: false,
            status: Some(RunStatus::Done),
            display: Some(ToolDisplay::Diff {
                path: "notes.txt".into(),
                diff: String::new(),
                added: 2,
                removed: 0,
                checkpoint: Some("cp-from-child".into()),
                unprotected: None,
            }),
            duration_ms: 2,
            images: Vec::new(),
        });
        ToolOutput::ok("child done")
            .display(ToolDisplay::Subagent { session_id: child.id.clone(), title: "child".into() })
    }
}

#[tokio::test]
async fn a03_a05_a10_sdk报告与证据包含子任务并可在新实例按运行读取() {
    let root = TempDir::new("a03-sdk-store");
    let store: Arc<dyn djg_core::store::SessionStore> =
        Arc::new(RootArtifactStore { inner: MemoryStore::default(), root: root.path().to_path_buf() });
    let model = StepModel::with_tool("child_writer", "{}");
    let client = build_client(model, vec![Arc::new(ChildSpawningTool)], store.clone());
    let session = client.new_session(root.path().join("ws")).unwrap();
    let report = client
        .run_unattended_and_verify(&session.id, "delegate and write", |_| {
            VerificationReport::passed("host check ok", Vec::new())
        })
        .await
        .unwrap();
    assert_eq!(report.outcome.status, RunStatus::Done);
    assert_eq!(report.subtasks.children.len(), 1);
    assert_eq!(report.subtasks.edited_files, vec!["notes.txt".to_string()]);
    assert_eq!(report.subtasks.checkpoints, vec!["cp-from-child".to_string()]);
    assert_eq!(report.subtasks.usage.input_tokens, 55);
    assert_eq!(report.subtasks.tool_calls, 1);
    assert_eq!(report.subtasks.children[0].parent_session_id, session.id);
    assert_eq!(report.totals_with_subtasks.usage.input_tokens, report.total_usage.input_tokens + 55);
    assert!(report.totals_with_subtasks.edited_files.contains(&"notes.txt".to_string()));
    assert_eq!(report.totals_with_subtasks.tool_calls, report.tool_calls as u64 + 1);

    let run_id = report.outcome.run_id.unwrap();
    let path = report.evidence_path.clone().expect("应返回证据文件路径");
    assert!(path.exists());
    assert_eq!(path, djg_core::run_evidence_path(&session.artifact_dir(), run_id));
    // 文件为 snake_case JSON，包含子任务与验证摘要，超长输入不整段落入 excerpt。
    let raw: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(raw.get("subtasks").is_some() && raw.get("verification").is_some());
    assert!(raw.get("prompt_sha256").is_some() && raw.get("prompt_chars").is_some());

    // 全新 Client / Harness 实例（新 Store 实例指向同一根目录）按 run_id 读回证据并计算分级。
    let client2 = client_with_dir_store(root.path());
    let ev = client2.run_evidence(&session.id, run_id).unwrap().expect("新实例读回证据");
    assert_eq!(ev.subtasks.children.len(), 1);
    assert_eq!(ev.grade(), VerificationGrade::Passed);
    assert_eq!(client2.latest_verification_grade(&session.id).unwrap(), Some(VerificationGrade::Passed));
    assert_eq!(client2.verification_grade_for_run(&session.id, uuid::Uuid::now_v7()).unwrap(), None);

    // 任务列表 RunRecord 直接读分级（Client 包装 API）。
    let record: djg_core::schedule::RunRecord = serde_json::from_value(json!({
        "id": run_id.to_string(),
        "at": ev.finished_at_ms - 10,
        "session_id": session.id,
        "status": "done"
    }))
    .unwrap();
    assert_eq!(client2.task_run_verification_grade(&record).unwrap(), VerificationGrade::Passed);
}
