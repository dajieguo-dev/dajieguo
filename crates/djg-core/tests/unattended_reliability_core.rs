//! A04–A10 核心机制回归测试（全部使用临时目录与临时数据目录，不触碰真实 ~/.dajieguo）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use djg_core::interaction::{Interactions, QuestionRequest};
use djg_core::schedule::RunStatus;
use djg_core::store::{MemoryStore, SessionStore};
use djg_core::*;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("djg-home-rel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只在首次初始化时写入一次临时测试目录。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("djg-rel-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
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

/// 与 JSONL 存储一致：`artifact_dir(id)` 落在独立的 `<root>/<id>.artifacts` 下，便于测试重启后按目录读证据/意图。
struct ArtifactStore {
    inner: MemoryStore,
    root: PathBuf,
}

impl ArtifactStore {
    fn new(root: PathBuf) -> Self {
        Self { inner: MemoryStore::default(), root }
    }
}

impl SessionStore for ArtifactStore {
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

type Reply = std::result::Result<Vec<StreamChunk>, LlmError>;

struct MockModel {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<LlmRequest>>,
}

impl MockModel {
    fn new(replies: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self { replies: Mutex::new(replies.into()), requests: Mutex::new(Vec::new()) })
    }

    fn call_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

impl ProviderDirectory for MockModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(json!({
                "id": "local", "name": "local", "protocol": "local", "base_url": "local", "local": true,
                "models": [{"id": "test", "context_window": 32768}]
            }))
            .unwrap(),
        ]
    }
}

#[async_trait::async_trait]
impl LlmAdapter for MockModel {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, req: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        self.requests.lock().unwrap().push(req);
        let reply: Reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(vec![StreamChunk::Text("ok".into()), StreamChunk::Finish(FinishReason::Stop)]));
        let items: Vec<std::result::Result<StreamChunk, LlmError>> = match reply {
            Ok(chunks) => chunks.into_iter().map(Ok).collect(),
            Err(e) => vec![Err(e)],
        };
        Ok(Box::pin(futures::stream::iter(items)))
    }
}

struct WriteArgsModel {
    requests: AtomicUsize,
}

impl ProviderDirectory for WriteArgsModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        serde_json::from_value(json!([{
            "id": "local", "name": "local", "protocol": "local", "base_url": "local", "local": true,
            "models": [{"id": "test", "context_window": 32768}]
        }]))
        .unwrap()
    }
}

#[async_trait::async_trait]
impl LlmAdapter for WriteArgsModel {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, req: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        let n = self.requests.fetch_add(1, Ordering::SeqCst);
        let has_tool_result = req.messages.last().is_some_and(|m| m.role == Role::Tool);
        if has_tool_result {
            return Ok(Box::pin(futures::stream::iter([
                Ok(StreamChunk::Text("done".into())),
                Ok(StreamChunk::Finish(FinishReason::Stop)),
            ])));
        }
        let last_user =
            req.messages.iter().rev().find(|m| m.role == Role::User).map(|m| m.text().to_owned()).unwrap_or_default();
        let mut parts = last_user.splitn(3, ':');
        let _cmd = parts.next().unwrap_or_default();
        let path = parts.next().unwrap_or("shared.txt");
        let content = parts.next().unwrap_or_default();
        let args = serde_json::to_string(&json!({"path": path, "content": content})).unwrap();
        let _ = n;
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamChunk::ToolCallDelta {
                index: 0,
                id: Some(format!("wc-{n}")),
                name: Some("write".into()),
                arguments: args,
            }),
            Ok(StreamChunk::Finish(FinishReason::ToolCalls)),
        ])))
    }
}

struct FixedTool {
    name: &'static str,
    kind: ToolKind,
    output: &'static str,
    fail: bool,
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl Tool for FixedTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> String {
        self.name.into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        self.kind
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail { ToolOutput::err(self.output) } else { ToolOutput::ok(self.output) }
    }
}

struct DiskWriteTool;

#[async_trait::async_trait]
impl Tool for DiskWriteTool {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> String {
        "test write".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        args.get("path")
            .and_then(Value::as_str)
            .map(|p| djg_core::tool::resolve_path(workspace, p))
            .into_iter()
            .collect()
    }
    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("shared.txt");
        ToolIntent::new("write").path(crate::tool::resolve_path(&cx.workspace, path))
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("shared.txt");
        let content = args.get("content").and_then(Value::as_str).unwrap_or("");
        let p = crate::tool::resolve_path(&cx.workspace, path);
        std::fs::write(&p, content).unwrap();
        ToolOutput::ok("written").display(ToolDisplay::Diff {
            path: path.into(),
            diff: String::new(),
            added: 1,
            removed: 0,
            checkpoint: None,
            unprotected: None,
        })
    }
}

struct DenyEditHook;

#[async_trait::async_trait]
impl Hook for DenyEditHook {
    fn name(&self) -> &str {
        "deny-edit"
    }
    async fn pre_tool(&self, call: &PendingToolCall, _: &ToolContext) -> ToolGate {
        if call.call.name == "blocked_tool" {
            ToolGate::Deny("permission denied by scope policy".into())
        } else {
            ToolGate::Allow
        }
    }
}

fn settings() -> RuntimeSettings {
    RuntimeSettings {
        auto_title: false,
        max_steps: 8,
        max_retries: 0,
        idle_timeout_secs: 20,
        first_response_timeout_secs: 20,
        default_model: Some(ModelRef::new("local", "test")),
        ..Default::default()
    }
}

fn builder_with_model(model: Arc<MockModel>) -> HarnessBuilder {
    let mut b = Harness::builder(tokio::runtime::Handle::current()).providers(model.clone());
    b.adapter(model);
    b
}

fn build_model_harness(model: Arc<MockModel>, tools: Vec<Arc<dyn Tool>>, hooks: Vec<Arc<dyn Hook>>) -> Harness {
    ensure_home();
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(settings);
    b.adapter(model);
    for t in tools {
        b.tool(t);
    }
    for h in hooks {
        b.hook(h);
    }
    b.build()
}

fn tc(id: &str, name: &str, args: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolCallDelta { index: 0, id: Some(id.into()), name: Some(name.into()), arguments: args.into() },
        StreamChunk::Finish(FinishReason::ToolCalls),
    ]
}

fn text_reply(text: &str) -> Vec<StreamChunk> {
    vec![StreamChunk::Text(text.into()), StreamChunk::Finish(FinishReason::Stop)]
}

async fn run_turn(h: &Harness, session: &Arc<Session>) -> (uuid::Uuid, RunStatus) {
    let target = h.agent(session).try_start_user(vec![Part::text("go")]).unwrap().unwrap();
    h.agent(session).wait_idle().await;
    (target.run_id, session.meta().latest_run.and_then(|r| r.status).unwrap_or(RunStatus::Done))
}

async fn run_user_text(h: &Harness, session: &Arc<Session>, text: &str) -> uuid::Uuid {
    let t = h.agent(session).try_start_user(vec![Part::text(text)]).unwrap().unwrap();
    h.agent(session).wait_idle().await;
    t.run_id
}

// ---------------------------------------------------------------- A04

#[tokio::test]
async fn a04_工具管线四个边界产生对应结构化限制且保留字符串列表() {
    let model = MockModel::new(vec![
        Ok(vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: Some("c-deny".into()),
                name: Some("blocked_tool".into()),
                arguments: "{}".into(),
            },
            StreamChunk::ToolCallDelta {
                index: 1,
                id: Some("c-bad".into()),
                name: Some("plain_tool".into()),
                arguments: "{}".into(),
            },
            StreamChunk::ToolCallDelta {
                index: 2,
                id: Some("c-fail".into()),
                name: Some("failing_tool".into()),
                arguments: "{}".into(),
            },
            StreamChunk::Finish(FinishReason::ToolCalls),
        ]),
        Ok(text_reply("done")),
    ]);
    let deny_tool = Arc::new(FixedTool {
        name: "blocked_tool",
        kind: ToolKind::Read,
        output: "ran",
        fail: false,
        calls: AtomicUsize::new(0),
    });
    let plain_tool = Arc::new(FixedTool {
        name: "plain_tool",
        kind: ToolKind::Read,
        output: "参数错误：缺少必填参数 path（invalid arguments）",
        fail: true,
        calls: AtomicUsize::new(0),
    });
    let fail_tool = Arc::new(FixedTool {
        name: "failing_tool",
        kind: ToolKind::Read,
        output: "internal tool crash code 17",
        fail: true,
        calls: AtomicUsize::new(0),
    });
    let h = build_model_harness(
        model.clone(),
        vec![deny_tool.clone(), plain_tool.clone(), fail_tool.clone()],
        vec![Arc::new(DenyEditHook)],
    );
    let dir = TempDir::new("a04");
    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let (run_id, _status) = run_turn(&h, &session).await;
    assert_eq!(deny_tool.calls.load(Ordering::SeqCst), 0);
    assert_eq!(plain_tool.calls.load(Ordering::SeqCst), 1);
    assert_eq!(fail_tool.calls.load(Ordering::SeqCst), 1);

    let details = restrictions_for_run(&session.id, run_id);
    let kind_of = |cid: &str| details.iter().find(|d| d.call_id.as_deref() == Some(cid)).map(|d| d.kind);
    assert_eq!(kind_of("c-deny"), Some(LimitationKind::PermissionDenied));
    assert_eq!(kind_of("c-bad"), Some(LimitationKind::InvalidArguments));
    assert_eq!(kind_of("c-fail"), Some(LimitationKind::ExecutionFailed));

    // 预算边界：模型请求被预算拒绝（LlmError::Budget -> FailureKind::Budget）登记 budget_exceeded。
    let budget_model = MockModel::new(vec![Err(LlmError::Budget("预算不足，运行被停止".into()))]);
    let hb = build_model_harness(budget_model, vec![], vec![]);
    let bs = hb.new_session(dir.path().to_path_buf()).unwrap();
    let (brun, bstatus) = run_turn(&hb, &bs).await;
    assert_eq!(bstatus, RunStatus::Failed);
    let bdetails = restrictions_for_run(&bs.id, brun);
    assert!(bdetails.iter().any(|d| d.kind == LimitationKind::BudgetExceeded), "{bdetails:?}");
    assert!(
        bs.events()
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnFinished { failure: Some(FailureKind::Budget), .. }))
    );

    assert_eq!(classify_tool_error("x", "user cancelled", false), LimitationKind::Cancelled);
    h.shutdown();
    hb.shutdown();
}

// ---------------------------------------------------------------- A06

fn make_intent(
    session: &Session,
    call_id: &str,
    tool: &str,
    args: &Value,
    run_id: Option<uuid::Uuid>,
) -> WriteIntentRecord {
    let (path, expected) = expected_file_change(tool, args, &session.workspace(), &[]);
    WriteIntentRecord {
        session_id: session.id.clone(),
        run_id,
        call_id: call_id.into(),
        tool: tool.into(),
        path,
        expected,
        policy_revision: 7,
        permission_mode: session.meta().permission_mode,
        created_at_ms: 100,
        closed: false,
        resolution: None,
    }
}

#[tokio::test]
async fn a06_三种中断点恢复核对文件且不重复副作用() {
    let root = TempDir::new("a06-store");
    let store = Arc::new(ArtifactStore::new(root.path().to_path_buf()));
    let model = MockModel::new(vec![]);
    let h = builder_with_model(model).store(store.clone()).settings(settings).build();
    let ws = TempDir::new("a06-ws");
    let session = h.new_session(ws.path().to_path_buf()).unwrap();

    // 1. 写入前中断：磁盘仍是旧内容 -> outcome_unknown，绝不写文件。
    let f1 = ws.path().join("p1.txt");
    std::fs::write(&f1, b"before").unwrap();
    let m1 = std::fs::metadata(&f1).unwrap().modified().unwrap();
    let rec1 = make_intent(&session, "call-before", "write", &json!({"path": "p1.txt", "content": "after"}), None);
    djg_core::recovery::begin_write_intent(&session.artifact_dir(), &rec1).unwrap();
    let res1 = recover_interrupted_tools(&session, None, |_| true).unwrap();
    assert_eq!(res1.len(), 1);
    assert_eq!(res1[0].action, RecoveryAction::OutcomeUnknown);
    assert_eq!(serde_json::to_value(res1[0].action).unwrap(), json!("outcome_unknown"));
    assert_eq!(std::fs::read_to_string(&f1).unwrap(), "before");
    assert_eq!(std::fs::metadata(&f1).unwrap().modified().unwrap(), m1);
    let results_for_c1 = || {
        session
            .events()
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::ToolResult { call_id, is_error: true, .. } if call_id == "call-before"))
            .count()
    };
    assert_eq!(results_for_c1(), 1);
    assert!(recover_interrupted_tools(&session, None, |_| true).unwrap().is_empty());
    assert_eq!(results_for_c1(), 1);

    // 2. 写入后、回执落盘前中断：磁盘已是预期内容 -> 确认结果，不重写文件、不重复执行工具。
    let f2 = ws.path().join("p2.txt");
    std::fs::write(&f2, b"old").unwrap();
    let tool_side_effects = AtomicUsize::new(0);
    let rec2 =
        make_intent(&session, "call-after-write", "write", &json!({"path": "p2.txt", "content": "new-body"}), None);
    djg_core::recovery::begin_write_intent(&session.artifact_dir(), &rec2).unwrap();
    // 模拟工具进程内完成落盘副作用，随后进程在回执落盘前“中断”。
    tool_side_effects.fetch_add(1, Ordering::SeqCst);
    std::fs::write(&f2, b"new-body").unwrap();
    let mtime_after_write = std::fs::metadata(&f2).unwrap().modified().unwrap();
    let res2 = recover_interrupted_tools(&session, None, |_| true).unwrap();
    assert_eq!(res2.len(), 1);
    assert_eq!(res2[0].action, RecoveryAction::ConfirmedFromDisk);
    assert_eq!(tool_side_effects.load(Ordering::SeqCst), 1);
    assert_eq!(std::fs::metadata(&f2).unwrap().modified().unwrap(), mtime_after_write);
    assert_eq!(std::fs::read_to_string(&f2).unwrap(), "new-body");
    let c2_results: Vec<_> = session
        .events()
        .into_iter()
        .filter(|e| matches!(&e.kind, EventKind::ToolResult { call_id, .. } if call_id == "call-after-write"))
        .collect();
    assert_eq!(c2_results.len(), 1);
    assert!(matches!(c2_results[0].kind, EventKind::ToolResult { is_error: false, .. }));
    assert!(recover_interrupted_tools(&session, None, |_| true).unwrap().is_empty());
    assert_eq!(
        session
            .events()
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::ToolResult { call_id, .. } if call_id == "call-after-write"))
            .count(),
        1
    );

    // 3. 回执落盘后、关闭意图前中断：识别已有回执，直接复用，不重复追加也不重写。
    let f3 = ws.path().join("p3.txt");
    std::fs::write(&f3, b"v0").unwrap();
    let rec3 = make_intent(&session, "call-after-receipt", "write", &json!({"path": "p3.txt", "content": "v1"}), None);
    djg_core::recovery::begin_write_intent(&session.artifact_dir(), &rec3).unwrap();
    std::fs::write(&f3, b"v1").unwrap();
    let m3 = std::fs::metadata(&f3).unwrap().modified().unwrap();
    session.append(EventKind::ToolResult {
        call_id: "call-after-receipt".into(),
        name: "write".into(),
        content: "ok original receipt".into(),
        is_error: false,
        status: Some(RunStatus::Done),
        display: None,
        duration_ms: 1,
        images: Vec::new(),
    });
    let res3 = recover_interrupted_tools(&session, None, |_| true).unwrap();
    assert_eq!(res3.len(), 1);
    assert_eq!(res3[0].action, RecoveryAction::AlreadyRecorded);
    assert_eq!(std::fs::metadata(&f3).unwrap().modified().unwrap(), m3);
    let c3_results: Vec<_> = session
        .events()
        .into_iter()
        .filter(|e| matches!(&e.kind, EventKind::ToolResult { call_id, .. } if call_id == "call-after-receipt"))
        .collect();
    assert_eq!(c3_results.len(), 1);
    assert_eq!(
        djg_core::recovery::load_write_intent(&session.artifact_dir(), "call-after-receipt")
            .unwrap()
            .unwrap()
            .resolution
            .as_deref(),
        Some("already_recorded")
    );

    // 4. 授权/权限失效：直接拒绝恢复执行，即使磁盘匹配也不确认放行，不触碰文件。
    let f4 = ws.path().join("p4.txt");
    std::fs::write(&f4, b"revoked").unwrap();
    let rec4 = make_intent(&session, "call-revoked", "write", &json!({"path": "p4.txt", "content": "revoked"}), None);
    djg_core::recovery::begin_write_intent(&session.artifact_dir(), &rec4).unwrap();
    let res4 = recover_interrupted_tools(&session, None, |_| false).unwrap();
    assert_eq!(res4[0].action, RecoveryAction::PermissionRejected);
    assert!(res4[0].message.contains("permission_denied"));
    assert_eq!(std::fs::read_to_string(&f4).unwrap(), "revoked");

    // 5. 非幂等 / 无法预知结果的工具：按 outcome_unknown 收尾，不重跑。
    let rec5 = WriteIntentRecord {
        expected: None,
        ..make_intent(&session, "call-bash", "bash", &json!({"command": "echo x"}), None)
    };
    djg_core::recovery::begin_write_intent(&session.artifact_dir(), &rec5).unwrap();
    let res5 = recover_interrupted_tools(&session, None, |_| true).unwrap();
    assert_eq!(res5[0].action, RecoveryAction::OutcomeUnknown);
    h.shutdown();
}

struct IntentProbeTool {
    saw_open_intent_before_write: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl Tool for IntentProbeTool {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> String {
        "probe write".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        args.get("path").and_then(Value::as_str).map(|p| crate::tool::resolve_path(workspace, p)).into_iter().collect()
    }
    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        ToolIntent::new("write").path(crate::tool::resolve_path(
            &cx.workspace,
            args.get("path").and_then(Value::as_str).unwrap_or("probe.txt"),
        ))
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let loaded = djg_core::recovery::load_write_intent(&cx.session.artifact_dir(), &cx.call_id).unwrap();
        if loaded.as_ref().is_some_and(|r| !r.closed && r.expected.is_some()) {
            self.saw_open_intent_before_write.store(true, Ordering::SeqCst);
        }
        let rel = args.get("path").and_then(Value::as_str).unwrap_or("probe.txt");
        let content = args.get("content").and_then(Value::as_str).unwrap_or("");
        std::fs::write(cx.workspace.join(rel), content).unwrap();
        ToolOutput::ok("ok")
    }
}

#[tokio::test]
async fn a06_真实工具管线写前落意图回执后关闭意图() {
    ensure_home();
    let model = MockModel::new(vec![
        Ok(tc("w-real-1", "write", "{\"path\":\"probe.txt\",\"content\":\"expected-content\"}")),
        Ok(text_reply("ok")),
    ]);
    let saw = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let root = TempDir::new("a06-pipe-store");
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(ArtifactStore::new(root.path().to_path_buf())))
        .providers(model.clone())
        .settings(settings);
    b.adapter(model);
    b.tool(Arc::new(IntentProbeTool { saw_open_intent_before_write: saw.clone() }));
    let h = b.build();
    let ws = TempDir::new("a06-pipe-ws");
    let session = h.new_session(ws.path().to_path_buf()).unwrap();
    run_turn(&h, &session).await;
    assert!(saw.load(Ordering::SeqCst), "工具执行前必须已落盘未关闭的写前意图");
    assert!(djg_core::recovery::load_write_intent(&session.artifact_dir(), "w-real-1").unwrap().unwrap().closed);
    assert!(h.recover_interrupted_tools(&session.id, None).unwrap().is_empty());
    // 默认权限版本匹配的未完成意图：磁盘与预期一致时直接确认恢复，无需重写文件。
    let pos_args = json!({"path": "probe.txt", "content": "expected-content"});
    let (pos_path, pos_expected) = expected_file_change("write", &pos_args, &session.workspace(), &[]);
    let pos_rec = WriteIntentRecord {
        session_id: session.id.clone(),
        run_id: None,
        call_id: "w-positive-recover".into(),
        tool: "write".into(),
        path: pos_path,
        expected: pos_expected,
        policy_revision: h.policy_revision(&session.meta().root_id()),
        permission_mode: session.meta().permission_mode,
        created_at_ms: 101,
        closed: false,
        resolution: None,
    };
    djg_core::recovery::begin_write_intent(&session.artifact_dir(), &pos_rec).unwrap();
    let pos_out = h.recover_interrupted_tools(&session.id, None).unwrap();
    assert_eq!(pos_out.len(), 1);
    assert_eq!(pos_out[0].action, RecoveryAction::ConfirmedFromDisk);
    h.shutdown();
}

// ---------------------------------------------------------------- A06 · 回执落盘失败 / T27 真实管线断点

/// 事件日志可按开关拒绝追加；意图目录（`artifact_dir/tool-intents`）与工作区始终可写。
/// 用于精确注入「文件写入成功、会话回执追加失败、意图文件仍可写」。
struct ReceiptFaultStore {
    inner: MemoryStore,
    root: PathBuf,
    fail_append: Arc<AtomicBool>,
}

impl SessionStore for ReceiptFaultStore {
    fn durable(&self) -> bool {
        false
    }
    fn create(&self, meta: &SessionMeta) -> std::io::Result<()> {
        self.inner.create(meta)
    }
    fn append(&self, id: &str, event: &SessionEvent) -> std::io::Result<()> {
        if self.fail_append.load(Ordering::SeqCst) {
            return Err(std::io::Error::other("disk full: session log"));
        }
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

/// 真实 `write` 工具：每次执行先向旁路日志追加一行（独立观察者，不经会话存储，重启后仍可数），
/// 再写目标文件；可选在写入后打开「回执追加失败」开关，精确停在效果发生后、回执落盘前。
struct ObservedWriteTool {
    journal: PathBuf,
    fail_append_after_write: Option<Arc<AtomicBool>>,
}

#[async_trait::async_trait]
impl Tool for ObservedWriteTool {
    fn name(&self) -> &str {
        "write"
    }
    fn description(&self) -> String {
        "observed write".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}, "content": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        args.get("path").and_then(Value::as_str).map(|p| crate::tool::resolve_path(workspace, p)).into_iter().collect()
    }
    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        ToolIntent::new("write").path(crate::tool::resolve_path(
            &cx.workspace,
            args.get("path").and_then(Value::as_str).unwrap_or("target.txt"),
        ))
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        use std::io::Write;
        let rel = args.get("path").and_then(Value::as_str).unwrap_or("target.txt");
        let content = args.get("content").and_then(Value::as_str).unwrap_or("");
        // 独立观察者先记账：无论后续发生什么，这一次副作用都已发生。
        let mut journal = std::fs::OpenOptions::new().create(true).append(true).open(&self.journal).unwrap();
        writeln!(journal, "{rel}").unwrap();
        journal.sync_all().unwrap();
        std::fs::write(cx.workspace.join(rel), content).unwrap();
        if let Some(flag) = &self.fail_append_after_write {
            flag.store(true, Ordering::SeqCst);
        }
        ToolOutput::ok("written")
    }
}

fn receipt_fault_setup(tag: &str, fail: bool) -> (Arc<AtomicBool>, Arc<ReceiptFaultStore>, PathBuf) {
    let fail_append = Arc::new(AtomicBool::new(fail));
    let root = TempDir::new(tag);
    let journal = root.path().join("write-journal.log");
    let store = Arc::new(ReceiptFaultStore {
        inner: MemoryStore::default(),
        root: root.path().to_path_buf(),
        fail_append: fail_append.clone(),
    });
    (fail_append, store, journal)
}

fn observed_write_harness(
    store: Arc<ReceiptFaultStore>,
    journal: PathBuf,
    replies: Vec<Reply>,
    fail_append_after_write: Option<Arc<AtomicBool>>,
) -> Harness {
    let model = MockModel::new(replies);
    let mut b =
        Harness::builder(tokio::runtime::Handle::current()).store(store).providers(model.clone()).settings(settings);
    b.adapter(model);
    b.tool(Arc::new(ObservedWriteTool { journal, fail_append_after_write }));
    b.build()
}

/// 模拟重启：新 Harness 实例只从磁盘加载会话，内存里未落盘的事件随之消失。
fn reopen_harness(store: Arc<ReceiptFaultStore>) -> Harness {
    let model = MockModel::new(vec![]);
    let mut b =
        Harness::builder(tokio::runtime::Handle::current()).store(store).providers(model.clone()).settings(settings);
    b.adapter(model);
    b.build()
}

fn journal_lines(journal: &Path) -> usize {
    std::fs::read_to_string(journal).map(|s| s.lines().filter(|l| !l.trim().is_empty()).count()).unwrap_or(0)
}

fn tool_results_for(session: &Session, call_id: &str) -> Vec<SessionEvent> {
    session
        .events()
        .into_iter()
        .filter(|e| matches!(&e.kind, EventKind::ToolResult { call_id: cid, .. } if cid == call_id))
        .collect()
}

fn intent_of(session: &Session, call_id: &str) -> WriteIntentRecord {
    djg_core::recovery::load_write_intent(&session.artifact_dir(), call_id).unwrap().unwrap()
}

fn write_call(call_id: &str, content: &str) -> Reply {
    Ok(tc(call_id, "write", &format!(r#"{{"path":"target.txt","content":"{content}"}}"#)))
}

#[tokio::test]
async fn a06_回执追加失败时保留意图_同进程恢复不补第二条回执_保存成功后按回执关闭() {
    ensure_home();
    let (fail_append, store, journal) = receipt_fault_setup("a06-pending-store", false);
    let h = observed_write_harness(
        store.clone(),
        journal.clone(),
        vec![write_call("w-pending", "expected-content"), Ok(text_reply("done"))],
        Some(fail_append.clone()),
    );
    let ws = TempDir::new("a06-pending-ws");
    let session = h.new_session(ws.path().to_path_buf()).unwrap();
    run_turn(&h, &session).await;

    // 故障已发生：文件写入成功（观察者记 1 次），回执追加失败只留在内存。
    assert_eq!(journal_lines(&journal), 1);
    assert_eq!(std::fs::read_to_string(ws.path().join("target.txt")).unwrap(), "expected-content");
    assert!(session.save_error().is_some(), "回执追加失败应留下保存错误");
    assert_eq!(tool_results_for(&session, "w-pending").len(), 1, "内存中有一条回执");
    let (_, on_disk) = store.load(&session.id).unwrap().unwrap();
    assert!(
        !on_disk.iter().any(|e| matches!(&e.kind, EventKind::ToolResult { call_id, .. } if call_id == "w-pending")),
        "磁盘上没有回执"
    );
    assert!(on_disk.iter().any(|e| matches!(&e.kind, EventKind::ToolCall { call_id, .. } if call_id == "w-pending")));

    // 核心断言：意图仍然打开。修复前这里会被关闭为 completed，重启后恢复扫描直接跳过这笔写入。
    let intent = intent_of(&session, "w-pending");
    assert!(!intent.closed, "回执未落盘时不得关闭写前意图");
    assert_eq!(intent.resolution, None);

    // 同进程恢复：回执只在内存 → 不补第二条回执、不改意图、不核对磁盘。
    assert!(recover_interrupted_tools(&session, None, |_| true).unwrap().is_empty());
    assert_eq!(tool_results_for(&session, "w-pending").len(), 1, "不得补写第二条回执");
    assert!(!intent_of(&session, "w-pending").closed);
    assert_eq!(journal_lines(&journal), 1);

    // 保存恢复后：回执落盘 → 按回执关闭意图并复用已有结果，写入次数不变。
    fail_append.store(false, Ordering::SeqCst);
    session.retry_save();
    assert!(session.save_error().is_none());
    let outcomes = recover_interrupted_tools(&session, None, |_| true).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].action, RecoveryAction::AlreadyRecorded);
    assert_eq!(tool_results_for(&session, "w-pending").len(), 1, "复用回执，不追加第二条");
    let closed = intent_of(&session, "w-pending");
    assert!(closed.closed);
    assert_eq!(closed.resolution.as_deref(), Some("already_recorded"));
    assert_eq!(journal_lines(&journal), 1);
    assert!(recover_interrupted_tools(&session, None, |_| true).unwrap().is_empty());
    h.shutdown();
}

#[tokio::test]
async fn a06_回执追加失败时保留意图_重启后仍能找到未确认写入并完成核对且写入恰好一次() {
    ensure_home();
    let (fail_append, store, journal) = receipt_fault_setup("a06-restart-store", false);
    let h = observed_write_harness(
        store.clone(),
        journal.clone(),
        vec![write_call("w-restart", "expected-content"), Ok(text_reply("done"))],
        Some(fail_append.clone()),
    );
    let ws = TempDir::new("a06-restart-ws");
    let session = h.new_session(ws.path().to_path_buf()).unwrap();
    let session_id = session.id.clone();
    run_turn(&h, &session).await;
    assert!(!intent_of(&session, "w-restart").closed);
    h.shutdown();

    // 模拟重启：存储恢复，新实例只从磁盘加载——内存里那条回执随之消失。
    fail_append.store(false, Ordering::SeqCst);
    let h2 = reopen_harness(store.clone());
    let restored = h2.session(&session_id).unwrap();
    assert!(tool_results_for(&restored, "w-restart").is_empty(), "重启后内存回执不存在");
    let target = ws.path().join("target.txt");
    let mtime = std::fs::metadata(&target).unwrap().modified().unwrap();

    // 恢复补写仍遇到存储错误。再次启动后应能继续核对，而且不能重写目标文件。
    fail_append.store(true, Ordering::SeqCst);
    assert!(h2.recover_interrupted_tools(&session_id, None).is_err());
    assert!(!intent_of(&restored, "w-restart").closed);
    h2.shutdown();

    fail_append.store(false, Ordering::SeqCst);
    let h2 = reopen_harness(store.clone());
    let restored = h2.session(&session_id).unwrap();
    assert!(tool_results_for(&restored, "w-restart").is_empty());

    let outcomes = h2.recover_interrupted_tools(&session_id, None).unwrap();
    assert_eq!(outcomes.len(), 1, "重启后必须还能找到这笔未确认的写入");
    assert_eq!(outcomes[0].action, RecoveryAction::ConfirmedFromDisk);
    let results = tool_results_for(&restored, "w-restart");
    assert_eq!(results.len(), 1, "恢复只补一条确认回执");
    assert!(matches!(results[0].kind, EventKind::ToolResult { is_error: false, .. }));
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "expected-content");
    assert_eq!(std::fs::metadata(&target).unwrap().modified().unwrap(), mtime, "核对不重写文件");
    assert_eq!(journal_lines(&journal), 1, "独立观察者：整个生命周期写入恰好一次");
    let closed = intent_of(&restored, "w-restart");
    assert!(closed.closed);
    assert_eq!(closed.resolution.as_deref(), Some("confirmed_from_disk"));
    assert!(h2.recover_interrupted_tools(&session_id, None).unwrap().is_empty(), "再次扫描无事可做");
    h2.shutdown();
}

#[tokio::test]
async fn t27_真实管线三个断点_执行前零副作用_回执后复用不重写() {
    ensure_home();

    // 断点 1 · 执行前：会话记录已无法保存时，写工具在派发前被拒绝——零副作用、不产生意图，重启后可核对为零。
    let (fail_append, store, journal) = receipt_fault_setup("t27-before-store", true);
    let h = observed_write_harness(
        store.clone(),
        journal.clone(),
        vec![write_call("w-before", "never"), Ok(text_reply("done"))],
        None,
    );
    let ws = TempDir::new("t27-before-ws");
    let session = h.new_session(ws.path().to_path_buf()).unwrap();
    let session_id = session.id.clone();
    run_turn(&h, &session).await;
    assert_eq!(journal_lines(&journal), 0, "未派发：观察者零次写入");
    assert!(!ws.path().join("target.txt").exists());
    let results = tool_results_for(&session, "w-before");
    assert_eq!(results.len(), 1);
    assert!(matches!(results[0].kind, EventKind::ToolResult { is_error: true, .. }));
    assert!(
        djg_core::recovery::load_write_intent(&session.artifact_dir(), "w-before").unwrap().is_none(),
        "派发前拒绝不产生写前意图"
    );
    h.shutdown();
    fail_append.store(false, Ordering::SeqCst);
    let h2 = reopen_harness(store.clone());
    assert!(h2.recover_interrupted_tools(&session_id, None).unwrap().is_empty());
    assert!(!ws.path().join("target.txt").exists(), "重启后确认零副作用");
    assert_eq!(journal_lines(&journal), 0);
    h2.shutdown();

    // 断点 2 · 效果发生后、回执落盘前：由 a06_回执追加失败时保留意图_重启后… 覆盖（观察者计 1 次，重启后按磁盘确认）。

    // 断点 3 · 回执落盘后：意图随回执关闭；若在回执落盘后、关闭意图前中断，重启后复用回执且不重写。
    let (fail_append, store, journal) = receipt_fault_setup("t27-after-store", false);
    let h = observed_write_harness(
        store.clone(),
        journal.clone(),
        vec![write_call("w-after", "expected-content"), Ok(text_reply("done"))],
        None,
    );
    let ws = TempDir::new("t27-after-ws");
    let session = h.new_session(ws.path().to_path_buf()).unwrap();
    let session_id = session.id.clone();
    run_turn(&h, &session).await;
    assert!(session.save_error().is_none());
    assert_eq!(journal_lines(&journal), 1);
    let intent = intent_of(&session, "w-after");
    assert!(intent.closed, "回执已落盘 → 意图正常关闭");
    assert_eq!(intent.resolution.as_deref(), Some("completed"));
    h.shutdown();

    let h2 = reopen_harness(store.clone());
    assert!(h2.recover_interrupted_tools(&session_id, None).unwrap().is_empty(), "正常路径重启后无事可做");
    h2.shutdown();

    let reopened = WriteIntentRecord { closed: false, resolution: None, ..intent };
    let target = ws.path().join("target.txt");
    let h3 = reopen_harness(store.clone());
    let restored = h3.session(&session_id).unwrap();
    djg_core::recovery::begin_write_intent(&restored.artifact_dir(), &reopened).unwrap();
    let mtime = std::fs::metadata(&target).unwrap().modified().unwrap();
    let outcomes = h3.recover_interrupted_tools(&session_id, None).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].action, RecoveryAction::AlreadyRecorded);
    assert_eq!(tool_results_for(&restored, "w-after").len(), 1, "复用已有回执，不追加第二条");
    assert_eq!(std::fs::metadata(&target).unwrap().modified().unwrap(), mtime, "不重写文件");
    assert_eq!(journal_lines(&journal), 1, "独立观察者：写入恰好一次");
    assert_eq!(intent_of(&restored, "w-after").resolution.as_deref(), Some("already_recorded"));
    assert!(!fail_append.load(Ordering::SeqCst));
    h3.shutdown();
}

#[tokio::test]
async fn a06_反例_意图若在回执落盘前被关闭_恢复扫描会跳过这笔写入() {
    // 修复前的行为：回执只留在内存时意图已被关闭。保留此对照用例说明「意图关闭必须有持久回执作依据」。
    let root = TempDir::new("a06-control-store");
    let store = Arc::new(ArtifactStore::new(root.path().to_path_buf()));
    let h = builder_with_model(MockModel::new(vec![])).store(store.clone()).settings(settings).build();
    let ws = TempDir::new("a06-control-ws");
    let session = h.new_session(ws.path().to_path_buf()).unwrap();
    std::fs::write(ws.path().join("c.txt"), "written-but-unconfirmed").unwrap();
    let rec = make_intent(
        &session,
        "call-premature",
        "write",
        &json!({"path": "c.txt", "content": "written-but-unconfirmed"}),
        None,
    );
    djg_core::recovery::begin_write_intent(&session.artifact_dir(), &rec).unwrap();
    djg_core::recovery::close_write_intent(&session.artifact_dir(), "call-premature", "completed").unwrap();
    assert!(
        recover_interrupted_tools(&session, None, |_| true).unwrap().is_empty(),
        "被提前关闭的意图对恢复不可见——这正是修复所要避免的遗失"
    );
    h.shutdown();
}

#[tokio::test]
async fn a06_命令_电脑操作与无法预知的编辑中断后均以结果未知收尾且不重跑() {
    let root = TempDir::new("a06-unknown-store");
    let store = Arc::new(ArtifactStore::new(root.path().to_path_buf()));
    let h = builder_with_model(MockModel::new(vec![])).store(store.clone()).settings(settings).build();
    let ws = TempDir::new("a06-unknown-ws");
    let session = h.new_session(ws.path().to_path_buf()).unwrap();
    std::fs::write(ws.path().join("dup.txt"), "a\na\n").unwrap();
    let cases: [(&str, &Value); 3] = [
        ("bash", &json!({"command": "git commit -am x"})),
        ("computer", &json!({"action": "click", "x": 120, "y": 340})),
        ("edit", &json!({"path": "dup.txt", "old_string": "a", "new_string": "b"})),
    ];
    for (tool, args) in cases {
        let call_id = format!("call-unknown-{tool}");
        let rec = make_intent(&session, &call_id, tool, args, None);
        assert!(rec.expected.is_none(), "{tool} 无法预知写入后内容");
        djg_core::recovery::begin_write_intent(&session.artifact_dir(), &rec).unwrap();
        let outcomes = recover_interrupted_tools(&session, None, |_| true).unwrap();
        assert_eq!(outcomes.len(), 1, "{tool}");
        assert_eq!(outcomes[0].action, RecoveryAction::OutcomeUnknown, "{tool}");
        assert_eq!(intent_of(&session, &call_id).resolution.as_deref(), Some("outcome_unknown"), "{tool}");
    }
    // 多处匹配的 edit 没有被重跑：文件原样。
    assert_eq!(std::fs::read_to_string(ws.path().join("dup.txt")).unwrap(), "a\na\n");
    h.shutdown();
}

// ---------------------------------------------------------------- A07

#[tokio::test]
async fn a07_跨会话写冲突按warn与error策略处理且不同文件不受影响() {
    ensure_home();
    let model = Arc::new(WriteArgsModel { requests: AtomicUsize::new(0) });
    let root = TempDir::new("a07-store");
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(ArtifactStore::new(root.path().to_path_buf())))
        .providers(model.clone())
        .settings(settings);
    b.adapter(model);
    b.tool(Arc::new(DiskWriteTool));
    let h = b.build();
    let ws = TempDir::new("a07-shared-ws");
    let s1 = h.new_session(ws.path().to_path_buf()).unwrap();
    let s2 = h.new_session(ws.path().to_path_buf()).unwrap();
    assert_eq!(WorkspaceWriteTracker::global().policy_for(&s2.meta().root_id()), WorkspaceConflictPolicy::Warn);

    run_user_text(&h, &s1, "write:shared.txt:from-s1").await;
    assert_eq!(std::fs::read_to_string(ws.path().join("shared.txt")).unwrap(), "from-s1");

    // Error 策略：s2 覆盖 shared.txt 被拒绝，其他文件可写。
    WorkspaceWriteTracker::global().set_policy(&s2.meta().root_id(), WorkspaceConflictPolicy::Error);
    let t2 = run_user_text(&h, &s2, "write:shared.txt:from-s2").await;
    assert_eq!(std::fs::read_to_string(ws.path().join("shared.txt")).unwrap(), "from-s1");
    assert!(s2.events().iter().any(|e| matches!(&e.kind, EventKind::ToolResult { is_error: true, content, .. } if content.contains("跨会话写入冲突") || content.contains("cross-session write conflict"))));
    assert!(restrictions_for_run(&s2.id, t2).iter().any(|d| d.kind == LimitationKind::WorkspaceConflict));

    run_user_text(&h, &s2, "write:other.txt:separate").await;
    assert_eq!(std::fs::read_to_string(ws.path().join("other.txt")).unwrap(), "separate");

    // Warn 策略：写入放行，记录警告事件与冲突记录，且报告证据把未阻断冲突标为 needs_review。
    WorkspaceWriteTracker::global().set_policy(&s2.meta().root_id(), WorkspaceConflictPolicy::Warn);
    let t_warn = run_user_text(&h, &s2, "write:shared.txt:warn-write").await;
    assert_eq!(std::fs::read_to_string(ws.path().join("shared.txt")).unwrap(), "warn-write");
    assert!(
        s2.events().iter().any(|e| {
            e.run_id == Some(t_warn) && matches!(e.kind, EventKind::Notice { level: NoticeLevel::Warn, .. })
        })
    );
    let conflicts = WorkspaceWriteTracker::global().conflicts_for_run(&s2.meta().root_id(), t_warn);
    assert!(!conflicts.is_empty() && conflicts.iter().all(|c| !c.blocked));

    // Isolate 策略：另一会话在共享目录发起冲突写入被拒绝并提示使用独立 worktree。
    WorkspaceWriteTracker::global().set_policy(&s1.meta().root_id(), WorkspaceConflictPolicy::Isolate);
    run_user_text(&h, &s1, "write:shared.txt:iso-write").await;
    assert_eq!(std::fs::read_to_string(ws.path().join("shared.txt")).unwrap(), "warn-write");
    assert!(s1.events().iter().any(
        |e| matches!(&e.kind, EventKind::ToolResult { is_error: true, content, .. } if content.contains("worktree"))
    ));
    WorkspaceWriteTracker::global().clear_policy(&s1.meta().root_id());
    WorkspaceWriteTracker::global().clear_policy(&s2.meta().root_id());
    h.shutdown();
}

// ---------------------------------------------------------------- A08

#[tokio::test]
async fn a08_交互与旁白提问及退避在取消同时就绪时优先取消() {
    let bus = djg_core::event::Bus::default();
    let inter = Interactions::new(bus.clone());
    let rx = bus.subscribe();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let req = QuestionRequest {
        id: "q-pre".into(),
        session_id: "s".into(),
        root_session_id: "s".into(),
        call_id: "call-q".into(),
        items: Vec::new(),
        preview: None,
    };
    assert!(inter.ask(req, &cancel).await.is_none());
    assert!(inter.pending_all().is_empty(), "预取消的提问在取消分支结束后必须清理挂起项");
    assert!(rx.try_recv().is_ok(), "保留原有广播语义，提问请求先广播再由取消结束");

    // 同时就绪：提问已挂起后，同一同步临界窗口内先 cancel 再 resolve，biased select 必须先走取消分支。
    for round in 0..8 {
        let token = CancellationToken::new();
        let id = format!("q-sim-{round}");
        let fut = inter.ask(
            QuestionRequest {
                id: id.clone(),
                session_id: "s".into(),
                root_session_id: "s".into(),
                call_id: format!("call-{round}"),
                items: Vec::new(),
                preview: None,
            },
            &token,
        );
        tokio::pin!(fut);
        // 首次 poll 注册 pending 后挂起
        assert!(futures::poll!(&mut fut).is_pending());
        token.cancel();
        assert!(inter.resolve_question(&id, Some(vec![vec!["ans".into()]])));
        assert!(fut.await.is_none(), "取消与回答同时 ready 时必须返回取消");
    }

    let token = CancellationToken::new();
    let backoff = wait_backoff_or_cancel(&token, Duration::ZERO);
    token.cancel();
    assert!(!backoff.await, "退避零延迟同时就绪时取消优先");

    // 旁白提问：响应立即可用但取消已发出/丢弃 -> 不推送任何模型增量。
    let model = MockModel::new(vec![Ok(text_reply("side answer"))]);
    let h = builder_with_model(model.clone()).settings(settings).build();
    let (mut rx, cancel_tx) = h.start_side_question(
        ModelRef::new("local", "test"),
        "system".into(),
        vec![Message::user("hi")],
        ReasoningEffort::default(),
        None,
        None,
        true,
    );
    cancel_tx.send(()).unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap();
    assert!(first.is_none(), "已取消的旁白提问不应产出模型正文，收到 {first:?}");
    assert_eq!(model.call_count(), 0, "取消已就绪时旁白请求不应发出模型调用");

    let (mut rx2, cancel_tx2) = h.start_side_question(
        ModelRef::new("local", "test"),
        "system".into(),
        vec![Message::user("hi")],
        ReasoningEffort::default(),
        None,
        None,
        true,
    );
    drop(cancel_tx2);
    let first2 = tokio::time::timeout(Duration::from_secs(2), rx2.recv()).await.unwrap();
    assert!(first2.is_none(), "丢弃取消发送端应立即关闭旁白流");
    h.shutdown();
}

// ---------------------------------------------------------------- A09

#[tokio::test]
async fn a09_有界缓存溢出显式上报缺口并支持按seq补读与实时去重() {
    ensure_home();
    let small_bus = djg_core::event::Bus::with_capacity(4);
    let model = MockModel::new(vec![]);
    let h = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .event_bus(small_bus.clone())
        .settings(settings)
        .build();
    let session = h.new_session(std::env::temp_dir()).unwrap();
    let rx = small_bus.subscribe_low_freq_with_capacity(4);
    assert_eq!(rx.capacity(), 4);
    let mut stream = RunEventStream::new(rx.clone(), session.id.clone());

    for i in 0..20 {
        session.append(EventKind::Notice { level: NoticeLevel::Info, text: format!("n{i}") });
    }
    assert_eq!(rx.skipped_count(), 16);
    assert!(rx.lagged_count() >= 1);
    assert!(stream.lagged_count() >= 1);

    let first = tokio::time::timeout(Duration::from_secs(2), stream.next()).await.unwrap().unwrap();
    let RunStreamItem::Gap(gap) = first else { panic!("expected explicit gap item, got {first:?}") };
    assert_eq!(gap.skipped, 16);
    assert_eq!(gap.from_seq, Some(1));
    assert_eq!(gap.to_seq, Some(16));

    // 补读期间又落盘了两条（seq 21、22），随后再落盘一条（seq 23）。
    session.append(EventKind::Notice { level: NoticeLevel::Info, text: "21".into() });
    session.append(EventKind::Notice { level: NoticeLevel::Info, text: "22".into() });
    let store = h.store_handle();
    let filled = stream.backfill(store.as_ref(), &gap).unwrap();
    assert_eq!(filled.live_switch_seq, 22);
    let seqs: Vec<u64> = filled.events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (1..=22).collect::<Vec<_>>());

    session.append(EventKind::Notice { level: NoticeLevel::Info, text: "23".into() });
    let next = tokio::time::timeout(Duration::from_secs(2), stream.next()).await.unwrap().unwrap();
    assert_eq!(next.seq(), Some(23), "补读后的实时流不应重复交付已补读或缓存中 <= switch_seq 的事件");
    assert!(!next.is_transient());

    // 直接范围补读接口：按 seq 返回精确区间和明确切换点。
    let page = h.replay_session_events(&session.id, 5, 8).unwrap();
    assert_eq!(page.events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![5, 6, 7, 8]);
    assert_eq!(page.live_switch_seq, 23);
    let client_page = read_persisted_range(store.as_ref(), &session.id, 2, 3).unwrap();
    assert_eq!(client_page.events.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);

    // 瞬态增量与持久事件明确区分。
    let full_rx = small_bus.subscribe_with_capacity(16);
    small_bus.emit(HarnessEvent::Live { session_id: session.id.clone(), event: LiveEvent::TextDelta("t".into()) });
    let item = full_rx.try_next_item().unwrap();
    assert!(item.is_transient());
    h.shutdown();
}

// ---------------------------------------------------------------- A05 + A10

#[tokio::test]
async fn a05_证据原子写重启实例可读回且旧会话返回none() {
    let root = TempDir::new("a05-store");
    let sid = "session-a05-1".to_string();
    let run_id = uuid::Uuid::now_v7();
    let evidence = RunEvidence {
        session_id: sid.clone(),
        run_id,
        prompt_sha256: RunEvidence::prompt_fingerprint("目标").0,
        prompt_chars: 2,
        prompt_excerpt: "目标".into(),
        status: RunStatus::Done,
        termination_reason: "done".into(),
        verification: Some(VerificationReport::passed("ok", Vec::new())),
        usage: Usage { input_tokens: 10, output_tokens: 5, ..Default::default() },
        finished_at_ms: 1000,
        last_event_seq: 9,
        ..Default::default()
    };
    let artifact_dir = root.path().join(format!("{sid}.artifacts"));
    let path = save_run_evidence(&artifact_dir, &evidence).unwrap();
    let expected_path = artifact_dir.join("run-evidence").join(format!("{run_id}.json"));
    assert_eq!(path, expected_path);
    assert!(path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    // 序列化只含 snake_case 键，旧 JSON 缺少新增字段时用 default 读回。
    let value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(value.get("prompt_sha256").is_some() && value.get("run_id").is_some());
    let minimal: RunEvidence = serde_json::from_value(json!({"session_id": "s", "run_id": run_id})).unwrap();
    assert_eq!(minimal.status, RunStatus::Interrupted);
    assert!(minimal.subtasks.children.is_empty());

    // 模拟进程重启：全新 ArtifactStore + Harness 实例（同一磁盘根目录）按 run_id / session_id 读回。
    let h2 = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(ArtifactStore::new(root.path().to_path_buf())))
        .settings(settings)
        .build();
    let read_back = h2.run_evidence(&sid, run_id).unwrap().expect("重启后应能读回证据");
    assert_eq!(read_back.prompt_chars, evidence.prompt_chars);
    assert_eq!(read_back.verification.unwrap().status, VerificationStatus::Passed);
    assert!(h2.run_evidence(&sid, uuid::Uuid::now_v7()).unwrap().is_none());
    assert!(h2.run_evidence("legacy-session-no-evidence", run_id).unwrap().is_none());
    assert!(h2.latest_verification_grade("legacy-session-no-evidence").unwrap().is_none());

    // 多会话并发写各自证据文件互不覆盖。
    let mut handles = Vec::new();
    for idx in 0..8 {
        let own_artifact = root.path().join(format!("{sid}-{idx}.artifacts"));
        let own_session = format!("{sid}-{idx}");
        handles.push(std::thread::spawn(move || {
            for _ in 0..5 {
                let rid = uuid::Uuid::now_v7();
                let ev = RunEvidence {
                    session_id: own_session.clone(),
                    run_id: rid,
                    status: RunStatus::Done,
                    ..Default::default()
                };
                save_run_evidence(&own_artifact, &ev).unwrap();
                assert!(load_run_evidence(&own_artifact, rid).unwrap().is_some());
            }
        }));
    }
    for handle in handles {
        handle.join().unwrap();
    }
    let leftovers: Vec<_> = std::fs::read_dir(run_evidence_dir(&artifact_dir))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "tmp"))
        .collect();
    assert!(leftovers.is_empty());
    h2.shutdown();
}

#[tokio::test]
async fn a10_四种验证分级各覆盖且支持按运行最近与任务记录查询() {
    let passed = VerificationReport::passed("ok", Vec::new());
    let failed = VerificationReport::failed("bad", Vec::new());
    let needs = VerificationReport::needs_review("verifier timed out", Vec::new());
    assert_eq!(compute_verification_grade(RunStatus::Done, Some(&passed), None), VerificationGrade::Passed);
    assert_eq!(compute_verification_grade(RunStatus::Done, Some(&failed), None), VerificationGrade::Failed);
    assert_eq!(compute_verification_grade(RunStatus::Done, None, None), VerificationGrade::Unverified);
    assert_eq!(compute_verification_grade(RunStatus::Done, Some(&needs), None), VerificationGrade::NeedsReview);

    let root = TempDir::new("a10-store");
    let store = Arc::new(ArtifactStore::new(root.path().to_path_buf()));
    let h = Harness::builder(tokio::runtime::Handle::current()).store(store).settings(settings).build();
    let session = h.new_session(root.path().to_path_buf()).unwrap();
    let run_id = uuid::Uuid::now_v7();
    let ev = RunEvidence {
        session_id: session.id.clone(),
        run_id,
        status: RunStatus::Done,
        verification: Some(passed.clone()),
        started_at_ms: 100,
        finished_at_ms: 200,
        ..Default::default()
    };
    h.save_run_evidence(&ev).unwrap();
    assert_eq!(h.verification_grade_for_run(&session.id, run_id).unwrap(), Some(VerificationGrade::Passed));
    assert_eq!(h.latest_verification_grade(&session.id).unwrap(), Some(VerificationGrade::Passed));

    // 证据出现未阻断冲突时升级为 NeedsReview。
    let mut conflict_ev = ev.clone();
    conflict_ev.needs_review = true;
    assert_eq!(conflict_ev.grade(), VerificationGrade::NeedsReview);
    conflict_ev.needs_review = false;
    conflict_ev.workspace_conflicts.push(WorkspaceConflictRecord {
        path: PathBuf::from("a"),
        workspace: PathBuf::from("."),
        session_id: session.id.clone(),
        other_session_id: "other".into(),
        policy: WorkspaceConflictPolicy::Warn,
        blocked: false,
        message: "conflict".into(),
        run_id: Some(run_id),
    });
    assert_eq!(conflict_ev.grade(), VerificationGrade::NeedsReview);

    // 任务列表 RunRecord 路径：按 session_id + run_id（record.id）定位证据。
    let record: djg_core::schedule::RunRecord = serde_json::from_value(json!({
        "id": run_id.to_string(),
        "at": 100,
        "session_id": session.id,
        "status": "done",
        "finished_at": 200
    }))
    .unwrap();
    assert_eq!(h.task_run_verification_grade(&record).unwrap(), VerificationGrade::Passed);
    let mut failed_ev = ev.clone();
    failed_ev.status = RunStatus::Done;
    failed_ev.verification = Some(failed);
    assert_eq!(failed_ev.grade(), VerificationGrade::Failed);
    h.shutdown();
}

struct DelegateChildTool;

#[async_trait::async_trait]
impl Tool for DelegateChildTool {
    fn name(&self) -> &str {
        "delegate_child"
    }
    fn description(&self) -> String {
        "spawn two child sessions and edit files".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Agent
    }
    async fn execute(&self, _: Value, cx: ToolContext) -> ToolOutput {
        for (idx, (file, cp, tokens)) in
            [("child-a.txt", "cp-child-a", 100u64), ("child-b.txt", "cp-child-b", 200u64)].into_iter().enumerate()
        {
            let child = cx
                .harness
                .create_child_session(
                    &cx.session.meta(),
                    &format!("{}-{idx}", cx.call_id),
                    format!("子任务 {idx}"),
                    "general",
                    PermissionMode::Auto,
                )
                .unwrap();
            child.append(EventKind::AssistantMessage {
                text: format!("child-{idx} finished"),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: Some(Usage { input_tokens: tokens, output_tokens: 30, ..Default::default() }),
                finish: FinishReason::Stop,
                model: Some(ModelRef::new("local", "test")),
                provider_data: None,
                timing: None,
            });
            child.append(EventKind::ToolCall {
                call_id: format!("child-call-{idx}"),
                name: "write".into(),
                arguments: json!({"path": file}),
                tool_kind: ToolKind::Edit,
                summary: "write".into(),
            });
            child.append(EventKind::ToolResult {
                call_id: format!("child-call-{idx}"),
                name: "write".into(),
                content: "ok".into(),
                is_error: false,
                status: Some(RunStatus::Done),
                display: Some(ToolDisplay::Diff {
                    path: file.into(),
                    diff: String::new(),
                    added: 1,
                    removed: 1,
                    checkpoint: Some(cp.into()),
                    unprotected: None,
                }),
                duration_ms: 3,
                images: Vec::new(),
            });
            // 同一文件再写一次验证去重保留最后写入。
            child.append(EventKind::ToolResult {
                call_id: format!("child-rewrite-{idx}"),
                name: "write".into(),
                content: "ok".into(),
                is_error: false,
                status: Some(RunStatus::Done),
                display: Some(ToolDisplay::Diff {
                    path: file.into(),
                    diff: String::new(),
                    added: 1,
                    removed: 1,
                    checkpoint: None,
                    unprotected: None,
                }),
                duration_ms: 1,
                images: Vec::new(),
            });
        }
        ToolOutput::ok("children completed")
    }
}

#[tokio::test]
async fn a03_子任务写入恢复点工具用量合并并保留父子归属() {
    ensure_home();
    let model = MockModel::new(vec![Ok(tc("root-delegate-1", "delegate_child", "{}")), Ok(text_reply("root done"))]);
    let h = build_model_harness(model, vec![Arc::new(DelegateChildTool)], vec![]);
    let ws = TempDir::new("a03-ws");
    let root = h.new_session(ws.path().to_path_buf()).unwrap();
    let (root_run, _) = run_turn(&h, &root).await;
    let sub = h.collect_subtask_evidence(&root.id, root_run);
    assert_eq!(sub.children.len(), 2, "{sub:?}");
    assert_eq!(sub.edited_files.len(), 2);
    assert!(sub.edited_files.contains(&"child-a.txt".into()) && sub.edited_files.contains(&"child-b.txt".into()));
    assert_eq!(sub.checkpoints.len(), 2);
    assert_eq!(sub.tool_calls, 2);
    assert_eq!(sub.write_calls, 4);
    assert_eq!(sub.request_count, 2);
    assert_eq!(sub.usage.input_tokens, 300);
    assert_eq!(sub.usage.output_tokens, 60);
    for child in &sub.children {
        assert_ne!(child.session_id, root.id);
        assert_eq!(child.parent_session_id, root.id);
        assert_eq!(child.root_session_id, root.id);
        assert_eq!(child.root_run_id, Some(root_run));
        assert_eq!(child.edited_files.len(), 1);
        assert!(child.summary.starts_with("child-"));
    }
    h.shutdown();
}
