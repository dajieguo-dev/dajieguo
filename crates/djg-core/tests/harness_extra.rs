//! `harness/` 公开 API 补充测试：设置收窄、子任务名额、补丁、搜索与本地 mock 模型流。

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use djg_core::billing::RequestPurpose;
use djg_core::harness::SideQuestionChunk;
use djg_core::llm::CacheHint;
use djg_core::plugin::{Workflow, WorkflowLimits, WorkflowTurn};
use djg_core::store::MessageSearch;
use djg_core::*;
use parking_lot::Mutex;
use serde_json::json;
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "djg-core-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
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

struct Providers(Mutex<Vec<ProviderConfig>>);

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        self.0.lock().clone()
    }
}

fn provider(id: &str, protocol: &str, base_url: &str, models: &[(&str, u64)]) -> ProviderConfig {
    let models: Vec<_> = models.iter().map(|(m, window)| json!({"id": m, "context_window": window})).collect();
    serde_json::from_value(json!({
        "id": id,
        "name": id,
        "protocol": protocol,
        "base_url": base_url,
        "models": models,
    }))
    .unwrap()
}

enum MockReply {
    Chunks(Vec<std::result::Result<StreamChunk, LlmError>>),
    Hang,
    StartErr(LlmError),
}

struct MockLlm {
    protocol: &'static str,
    seen: Mutex<Vec<LlmRequest>>,
    replies: Mutex<VecDeque<MockReply>>,
}

impl MockLlm {
    fn new(protocol: &'static str) -> Arc<Self> {
        Arc::new(Self { protocol, seen: Mutex::new(Vec::new()), replies: Mutex::new(VecDeque::new()) })
    }

    fn push(&self, chunks: Vec<std::result::Result<StreamChunk, LlmError>>) {
        self.replies.lock().push_back(MockReply::Chunks(chunks));
    }
}

#[async_trait::async_trait]
impl LlmAdapter for MockLlm {
    fn protocol(&self) -> &str {
        self.protocol
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        self.seen.lock().push(request);
        match self.replies.lock().pop_front() {
            Some(MockReply::Chunks(chunks)) => Ok(Box::pin(futures::stream::iter(chunks))),
            Some(MockReply::Hang) => Ok(Box::pin(futures::stream::pending())),
            Some(MockReply::StartErr(err)) => Err(err),
            None => {
                let chunks = [Ok(StreamChunk::Text("default".into())), Ok(StreamChunk::Finish(FinishReason::Stop))];
                Ok(Box::pin(futures::stream::iter(chunks)))
            }
        }
    }
}

struct SettingsForWorkflow {
    parallel: Option<usize>,
    output: Option<usize>,
}

struct IdleTurn;

impl WorkflowTurn for IdleTurn {
    fn after_tools(&self, _: bool, _: bool, _: bool) {}
}

impl Workflow for SettingsForWorkflow {
    fn begin(&self, _: &SessionMeta) -> Box<dyn WorkflowTurn> {
        Box::new(IdleTurn)
    }
    fn limits(&self, _: &SessionMeta) -> WorkflowLimits {
        WorkflowLimits { parallel: self.parallel, output_chars: self.output }
    }
}

type SearchRows = std::result::Result<Vec<(String, u64, String)>, String>;

struct IndexMock {
    calls: Mutex<Vec<(String, usize)>>,
    rows: Mutex<SearchRows>,
}

impl Default for IndexMock {
    fn default() -> Self {
        Self { calls: Mutex::new(Vec::new()), rows: Mutex::new(Ok(Vec::new())) }
    }
}

impl MessageSearch for IndexMock {
    fn search_candidates(
        &self,
        query_lower: &str,
        limit: usize,
    ) -> std::result::Result<Vec<(String, u64, String)>, String> {
        self.calls.lock().push((query_lower.to_owned(), limit));
        self.rows.lock().clone()
    }
}

fn limits_profile(name: &str, max_steps: Option<usize>, max_parallel: Option<usize>) -> HarnessProfile {
    HarnessProfile {
        version: HARNESS_PROFILE_VERSION,
        name: name.into(),
        driver: None,
        allow_tools: None,
        deny_tools: Default::default(),
        confirm_tools: Default::default(),
        max_steps,
        max_parallel_tools: max_parallel,
    }
}

#[test]
fn new_id_generates_unique_simple_uuid_v7_strings() {
    let mut all = HashSet::new();
    for _ in 0..256 {
        let id = new_id();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        assert_eq!(id.as_bytes()[12], b'7', "版本号应为 UUID v7");
        assert!(matches!(id.as_bytes()[16], b'8' | b'9' | b'a' | b'b'));
        assert!(all.insert(id), "生成的 id 不应重复");
    }
}

#[tokio::test]
async fn profile_limits_wrap_live_host_settings_and_workflow_limits_narrow_them() {
    let host = Arc::new(Mutex::new(RuntimeSettings {
        max_steps: 100,
        max_parallel_tools: 10,
        tool_output_limit: 20_000,
        max_model_requests: 6,
        ..Default::default()
    }));
    let host_for_builder = host.clone();
    let h = Harness::builder(tokio::runtime::Handle::current())
        .settings(move || host_for_builder.lock().clone())
        .profile_limits(limits_profile("p1", Some(40), Some(8)))
        .profile_limits(limits_profile("p2", Some(60), Some(4)))
        .workflow(Arc::new(SettingsForWorkflow { parallel: Some(3), output: Some(5_000) }))
        .build();

    let s1 = h.settings();
    assert_eq!((s1.max_steps, s1.max_parallel_tools), (40, 4), "多层 profile_limits 都取最小值");
    assert_eq!((s1.tool_output_limit, s1.max_model_requests), (20_000, 6));

    {
        let mut current = host.lock();
        current.max_steps = 12;
        current.max_parallel_tools = 2;
        current.tool_output_limit = 777;
    }
    let live = h.settings();
    assert_eq!((live.max_steps, live.max_parallel_tools, live.tool_output_limit), (12, 2, 777));

    let dir = TempDir::new("profile-workflow");
    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let narrowed = h.settings_for(&session.meta());
    assert_eq!((narrowed.max_steps, narrowed.max_parallel_tools, narrowed.tool_output_limit), (12, 2, 777));
    h.shutdown();

    let h_clamped = Harness::builder(tokio::runtime::Handle::current())
        .settings(|| RuntimeSettings { max_parallel_tools: 5, tool_output_limit: 1000, ..Default::default() })
        .workflow(Arc::new(SettingsForWorkflow { parallel: Some(0), output: Some(1) }))
        .build();
    let dir2 = TempDir::new("workflow-clamp");
    let meta2 = h_clamped.new_session(dir2.path().to_path_buf()).unwrap().meta();
    let clamped = h_clamped.settings_for(&meta2);
    assert_eq!(clamped.max_parallel_tools, 1, "workflow parallel=0 被钳到最小安全值 1");
    assert_eq!(clamped.tool_output_limit, 512, "workflow output_chars 先钳到至少 512 再与宿主上限取最小");
    let h_low_host = Harness::builder(tokio::runtime::Handle::current())
        .settings(|| RuntimeSettings { tool_output_limit: 100, ..Default::default() })
        .workflow(Arc::new(SettingsForWorkflow { parallel: None, output: Some(10) }))
        .build();
    let meta3 = h_low_host.new_session(dir2.path().to_path_buf()).unwrap().meta();
    assert_eq!(h_low_host.settings_for(&meta3).tool_output_limit, 100);
    h_clamped.shutdown();
    h_low_host.shutdown();
}

#[tokio::test]
async fn subagent_slots_enforce_limit_release_on_drop_and_clamp_zero() {
    let h = Harness::builder(tokio::runtime::Handle::current())
        .settings(|| RuntimeSettings { subagent_max_count: 2, ..Default::default() })
        .build();
    let slot1 = h.try_acquire_subagent().unwrap();
    let slot2 = h.try_acquire_subagent().unwrap();
    let err = h.try_acquire_subagent().err().expect("第三个名额应被拒绝");
    assert!(err.contains('2'));
    drop(slot1);
    let slot3 = h.try_acquire_subagent().expect("释放后名额可再次获取");
    drop((slot2, slot3));
    assert!(h.try_acquire_subagent().is_ok());
    h.shutdown();

    let zero = Harness::builder(tokio::runtime::Handle::current())
        .settings(|| RuntimeSettings { subagent_max_count: 0, ..Default::default() })
        .build();
    let _one = zero.try_acquire_subagent().expect("上限 0 按最小 1 处理");
    assert!(zero.try_acquire_subagent().is_err());
    zero.shutdown();
}

#[tokio::test]
async fn session_patch_only_records_changed_fields_and_rename_trims() {
    let dir = TempDir::new("session-patch");
    let initial_model = ModelRef::new("p", "m1");
    let next_model = ModelRef::new("p", "m2");
    let h = Harness::builder(tokio::runtime::Handle::current())
        .settings(move || RuntimeSettings {
            default_model: Some(initial_model.clone()),
            default_reasoning_effort: ReasoningEffort::Medium,
            default_permission_mode: PermissionMode::Ask,
            default_sandbox_mode: SandboxMode::WorkspaceWrite,
            default_tool_mode: ToolMode::Full,
            auto_title: false,
            ..Default::default()
        })
        .build();
    let session = h.new_session(dir.path().to_path_buf()).unwrap();

    h.update_session(&session.id, SessionPatch::default()).unwrap();
    h.update_session(
        &session.id,
        SessionPatch {
            model: Some(session.meta().model.unwrap()),
            reasoning_effort: Some(ReasoningEffort::Medium),
            permission_mode: Some(PermissionMode::Ask),
            sandbox_mode: Some(SandboxMode::WorkspaceWrite),
            tool_mode: Some(ToolMode::Full),
        },
    )
    .unwrap();
    assert_eq!(session.events().len(), 0, "无变化的补丁不写 SettingsChanged");

    let patch = SessionPatch {
        model: Some(next_model.clone()),
        reasoning_effort: Some(ReasoningEffort::Low),
        permission_mode: Some(PermissionMode::Plan),
        sandbox_mode: Some(SandboxMode::ReadOnly),
        tool_mode: Some(ToolMode::Minimal),
    };
    h.update_session(&session.id, patch.clone()).unwrap();
    let meta = session.meta();
    assert_eq!(meta.model.as_ref(), Some(&next_model));
    assert_eq!(meta.reasoning_effort, ReasoningEffort::Low);
    assert_eq!(meta.permission_mode, PermissionMode::Plan);
    assert_eq!(meta.sandbox_mode, SandboxMode::ReadOnly);
    assert_eq!(meta.tool_mode, ToolMode::Minimal);

    let events = session.events();
    assert_eq!(events.len(), 1);
    match &events[0].kind {
        EventKind::SettingsChanged { model, reasoning_effort, permission_mode, sandbox_mode, tool_mode, route } => {
            assert_eq!(model.as_ref(), Some(&next_model));
            assert_eq!(*reasoning_effort, Some(ReasoningEffort::Low));
            assert_eq!(*permission_mode, Some(PermissionMode::Plan));
            assert_eq!(*sandbox_mode, Some(SandboxMode::ReadOnly));
            assert_eq!(*tool_mode, Some(ToolMode::Minimal));
            assert!(route.is_none());
        }
        other => panic!("应产生 SettingsChanged，实际为 {other:?}"),
    }

    h.update_session(&session.id, patch).unwrap();
    assert_eq!(session.events().len(), 1, "重复相同补丁仍是 no-op");
    h.rename_session(&session.id, "   \n").unwrap();
    assert_eq!(session.events().len(), 1, "空白标题不改名也不写事件");
    assert!(h.rename_session("missing-session", "   ").is_ok());
    assert!(h.rename_session("missing-session", "有效标题").is_err());
    h.rename_session(&session.id, "  新标题  ").unwrap();
    assert_eq!(session.meta().title, "新标题");
    assert!(session.meta().title_locked);
    h.shutdown();
}

#[tokio::test]
async fn search_scan_excludes_hidden_and_child_content_and_returns_first_hit() {
    let dir = TempDir::new("search-scan");
    let h = Harness::builder(tokio::runtime::Handle::current()).build();
    let root = h.new_session(dir.path().to_path_buf()).unwrap();
    let child = h.create_child_session(&root.meta(), "call-c", "child".into(), "general", PermissionMode::Ask).unwrap();

    let first = root.append(EventKind::UserMessage {
        parts: vec![Part::text("  alpha \n\t needle   beta  ")],
        injected: false,
        queued_id: None,
        model: None,
    });
    root.append(EventKind::AssistantMessage {
        text: "later needle".into(),
        reasoning: Some("secret-reason".into()),
        tool_calls: Vec::new(),
        usage: None,
        finish: FinishReason::Stop,
        model: None,
        provider_data: None,
        timing: None,
    });
    root.append(EventKind::UserMessage {
        parts: vec![Part::text("injected-only")],
        injected: true,
        queued_id: None,
        model: None,
    });
    root.append(EventKind::ToolResult {
        call_id: "c1".into(),
        name: "read".into(),
        content: "tool-only".into(),
        is_error: false,
        status: None,
        display: None,
        duration_ms: 1,
        images: Vec::new(),
    });
    root.append(EventKind::Notice { level: NoticeLevel::Info, text: "notice-only".into() });
    child.append(EventKind::UserMessage {
        parts: vec![Part::text("child-needle")],
        injected: false,
        queued_id: None,
        model: None,
    });

    let hits = h.search_session_hits("NEEDLE");
    assert_eq!(hits.len(), 1);
    let hit = &hits[&root.id];
    assert_eq!(hit.session_id, root.id);
    assert_eq!(hit.seq, first.seq);
    assert_eq!(hit.snippet, "alpha needle beta", "空白折叠后首个命中片段不应带省略号");

    for hidden in ["child-needle", "injected-only", "secret-reason", "tool-only", "notice-only"] {
        assert!(h.search_session_messages(hidden).is_empty(), "不应命中 {hidden}");
    }
    assert!(h.search_session_messages("  \t\n ").is_empty());
    h.shutdown();
}

#[tokio::test]
async fn search_index_filters_rows_and_falls_back_on_unicode_case_or_index_error() {
    let dir = TempDir::new("search-index");
    let index = Arc::new(IndexMock::default());
    let h = Harness::builder(tokio::runtime::Handle::current()).message_search(index.clone()).build();
    let root = h.new_session(dir.path().to_path_buf()).unwrap();
    let child = h.create_child_session(&root.meta(), "call-i", "child".into(), "general", PermissionMode::Ask).unwrap();
    let plain_event = root.append(EventKind::UserMessage {
        parts: vec![Part::text("real target résumé plain")],
        injected: false,
        queued_id: None,
        model: None,
    });

    *index.rows.lock() = Ok(vec![
        (child.id.clone(), 1, "child target body".into()),
        ("unknown-session".into(), 2, "unknown target body".into()),
        (root.id.clone(), 3, "body without keyword".into()),
        (root.id.clone(), 4, "first target body".into()),
        (root.id.clone(), 5, "second target body".into()),
    ]);
    let hits = h.search_session_hits("target");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[&root.id].seq, 4);
    assert_eq!(hits[&root.id].snippet, "first target body");
    assert_eq!(index.calls.lock().as_slice(), [("target".to_owned(), 50_000)]);

    let calls_before_unicode = index.calls.lock().len();
    let unicode_hits = h.search_session_hits("RÉSUMÉ");
    assert!(unicode_hits.contains_key(&root.id), "非 ASCII 大小写敏感查询走完整扫描");
    assert_eq!(index.calls.lock().len(), calls_before_unicode, "扫描路径不调用索引");

    *index.rows.lock() = Err("index unavailable".into());
    let fallback_hits = h.search_session_hits("plain");
    assert_eq!(fallback_hits[&root.id].seq, plain_event.seq, "索引报错时回退扫描日志");

    assert!(h.search_session_hits("").is_empty());
    h.shutdown();
}

#[tokio::test]
async fn search_snippet_handles_multibyte_cjk_and_short_text() {
    let dir = TempDir::new("snippet-cjk");
    let h = Harness::builder(tokio::runtime::Handle::current()).build();
    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let long_text = format!("{}{}{}", "前".repeat(40), "目标", "后".repeat(40));
    session.append(EventKind::UserMessage {
        parts: vec![Part::text(long_text)],
        injected: false,
        queued_id: None,
        model: None,
    });
    session.append(EventKind::UserMessage {
        parts: vec![Part::text("prefix 目标 suffix")],
        injected: false,
        queued_id: None,
        model: None,
    });

    let hits = h.search_session_hits("目标");
    let snippet = &hits[&session.id].snippet;
    assert!(snippet.starts_with('…') && snippet.ends_with('…'));
    assert!(snippet.contains("目标"));
    assert_eq!(snippet.chars().count(), 46, "省略号各 1 字符，正文窗口取 44 个字符");
    h.shutdown();

    let h_short = Harness::builder(tokio::runtime::Handle::current()).build();
    let dir2 = TempDir::new("snippet-short");
    let s2 = h_short.new_session(dir2.path().to_path_buf()).unwrap();
    s2.append(EventKind::UserMessage {
        parts: vec![Part::text("prefix 目标 suffix")],
        injected: false,
        queued_id: None,
        model: None,
    });
    assert_eq!(h_short.search_session_hits("目标")[&s2.id].snippet, "prefix 目标 suffix");
    h_short.shutdown();
}

#[tokio::test]
async fn test_model_validates_provider_protocol_and_nonblank_text() {
    let mock = MockLlm::new("mock");
    let mut builder =
        Harness::builder(tokio::runtime::Handle::current()).providers(Arc::new(Providers(Mutex::new(vec![
            provider("p1", "mock", "local", &[("m", 64_000)]),
            provider("p2", "missing-proto", "local", &[("m2", 64_000)]),
        ]))));
    builder.adapter(mock.clone());
    let h = builder.build();

    assert!(matches!(h.test_model(&ModelRef::new("absent", "m")).await, Err(LlmError::Config(_))));
    assert!(matches!(h.test_model(&ModelRef::new("p2", "m2")).await, Err(LlmError::Config(_))));
    assert!(mock.seen.lock().is_empty(), "配置错误时不应调用适配器");

    mock.replies.lock().push_back(MockReply::StartErr(LlmError::Auth("bad-key".into())));
    assert!(matches!(h.test_model(&ModelRef::new("p1", "m")).await, Err(LlmError::Auth(_))));

    mock.push(vec![
        Ok(StreamChunk::Text("   ".into())),
        Ok(StreamChunk::Reasoning("thinking-only".into())),
        Ok(StreamChunk::Finish(FinishReason::Stop)),
    ]);
    assert!(matches!(h.test_model(&ModelRef::new("p1", "m")).await, Err(LlmError::Config(_))));

    mock.push(vec![
        Ok(StreamChunk::Text("O".into())),
        Ok(StreamChunk::Text("K".into())),
        Ok(StreamChunk::Finish(FinishReason::Stop)),
    ]);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), h.test_model(&ModelRef::new("p1", "m"))).await.unwrap().is_ok()
    );

    let reqs = mock.seen.lock();
    assert_eq!(reqs.len(), 3);
    for req in reqs.iter() {
        assert_eq!(req.model, "m");
        assert_eq!(req.max_tokens, Some(96));
        assert_eq!(req.reasoning_effort, ReasoningEffort::Off);
        assert!(req.system.is_empty() && req.tools.is_empty());
        assert_eq!(req.messages.len(), 1);
        assert_eq!(req.messages[0].text(), "Reply OK");
    }
    drop(reqs);
    h.shutdown();
}

#[tokio::test]
async fn ask_model_collects_only_text_and_honors_stream_errors_and_timeout() {
    let mock = MockLlm::new("mock");
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(vec![provider("p1", "mock", "local", &[("m", 64_000)])]))));
    builder.adapter(mock.clone());
    let h = builder.build();
    let model = ModelRef::new("p1", "m");

    assert!(matches!(
        h.ask_model(
            &ModelRef::new("absent", "m"),
            RequestPurpose::Chat,
            String::new(),
            "p".into(),
            None,
            Duration::from_secs(1)
        )
        .await,
        Err(LlmError::Config(_))
    ));

    mock.push(vec![
        Ok(StreamChunk::Reasoning("hidden".into())),
        Ok(StreamChunk::Text("你".into())),
        Ok(StreamChunk::Text(String::new())),
        Ok(StreamChunk::Text("好".into())),
        Ok(StreamChunk::Finish(FinishReason::Stop)),
    ]);
    let text = tokio::time::timeout(
        Duration::from_secs(2),
        h.ask_model(&model, RequestPurpose::Chat, "sys".into(), "prompt".into(), Some(123), Duration::from_secs(1)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(text, "你好");
    {
        let reqs = mock.seen.lock();
        let req = reqs.last().unwrap();
        assert_eq!(req.system, "sys");
        assert_eq!(req.messages[0].text(), "prompt");
        assert_eq!(req.max_tokens, Some(123));
        assert_eq!(req.cache_hint, CacheHint::Disabled);
        assert!(req.cache_key.is_none());
        assert_eq!(req.reasoning_effort, ReasoningEffort::Off);
    }

    mock.push(vec![Ok(StreamChunk::Text("partial".into())), Err(LlmError::Network("dropped".into()))]);
    let partial = tokio::time::timeout(
        Duration::from_secs(2),
        h.ask_model(&model, RequestPurpose::Chat, String::new(), "p".into(), None, Duration::from_secs(1)),
    )
    .await
    .unwrap();
    assert!(matches!(partial, Err(LlmError::Network(_))));

    mock.replies.lock().push_back(MockReply::Hang);
    let timed_out = tokio::time::timeout(
        Duration::from_secs(2),
        h.ask_model(&model, RequestPurpose::Chat, String::new(), "p".into(), None, Duration::from_millis(30)),
    )
    .await
    .expect("ask_model 自身超时必须在测试保护时间内返回");
    assert!(matches!(timed_out, Err(LlmError::IdleTimeout)));

    mock.push(vec![Ok(StreamChunk::Text("after".into())), Ok(StreamChunk::Finish(FinishReason::Stop))]);
    let after = tokio::time::timeout(
        Duration::from_secs(2),
        h.ask_model(&model, RequestPurpose::Chat, String::new(), "p".into(), None, Duration::from_secs(1)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(after, "after");
    h.shutdown();
}

#[tokio::test]
async fn complete_text_maps_non_stop_finish_reasons_and_cancellation() {
    let dir = TempDir::new("complete-text");
    let mock = MockLlm::new("mock");
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(vec![provider("p1", "mock", "local", &[("m", 128_000)])]))))
        .settings(|| RuntimeSettings { auto_title: false, ..Default::default() });
    builder.adapter(mock.clone());
    let h = builder.build();
    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let model = ModelRef::new("p1", "m");
    let cancel = CancellationToken::new();

    let run = |chunks: Vec<std::result::Result<StreamChunk, LlmError>>| {
        mock.push(chunks);
        let token = cancel.clone();
        let h = h.clone();
        let s = session.clone();
        let m = model.clone();
        async move {
            tokio::time::timeout(
                Duration::from_secs(3),
                h.complete_text(
                    &s,
                    &m,
                    RequestPurpose::Chat,
                    "sys".into(),
                    vec![Message::user("hi")],
                    Some(256),
                    ReasoningEffort::Low,
                    &token,
                ),
            )
            .await
            .expect("complete_text 不应挂起")
        }
    };

    assert!(matches!(
        run(vec![Ok(StreamChunk::Text("cut".into())), Ok(StreamChunk::Finish(FinishReason::Length))]).await,
        Err(LlmError::Protocol(_))
    ));
    assert!(matches!(
        run(vec![Ok(StreamChunk::Text("filtered".into())), Ok(StreamChunk::Finish(FinishReason::ContentFilter))]).await,
        Err(LlmError::Protocol(_))
    ));
    assert!(matches!(
        run(vec![
            Ok(StreamChunk::ToolCallDelta {
                index: 0,
                id: Some("tc".into()),
                name: Some("read".into()),
                arguments: "{}".into(),
            }),
            Ok(StreamChunk::Finish(FinishReason::Stop)),
        ])
        .await,
        Err(LlmError::Protocol(_))
    ));
    assert!(matches!(run(vec![Ok(StreamChunk::Finish(FinishReason::Interrupted))]).await, Err(LlmError::Protocol(_))));
    assert!(matches!(run(vec![Ok(StreamChunk::Text("no-finish".into()))]).await, Err(LlmError::Protocol(_))));
    assert_eq!(
        run(vec![Ok(StreamChunk::Text("ok".into())), Ok(StreamChunk::Finish(FinishReason::Stop))]).await.unwrap(),
        "ok"
    );

    let seen_before = mock.seen.lock().len();
    let pre_cancelled = CancellationToken::new();
    pre_cancelled.cancel();
    let cancelled = tokio::time::timeout(
        Duration::from_secs(2),
        h.complete_text(
            &session,
            &model,
            RequestPurpose::Chat,
            String::new(),
            vec![Message::user("hi")],
            None,
            ReasoningEffort::Off,
            &pre_cancelled,
        ),
    )
    .await
    .unwrap();
    assert!(matches!(cancelled, Err(LlmError::Cancelled)));
    assert_eq!(mock.seen.lock().len(), seen_before);
    h.shutdown();
}

async fn drain_side_question(
    mut rx: tokio::sync::mpsc::UnboundedReceiver<std::result::Result<SideQuestionChunk, String>>,
) -> Vec<std::result::Result<SideQuestionChunk, String>> {
    let mut out = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(item) = rx.recv().await {
            out.push(item);
        }
    })
    .await
    .expect("旁白提问流应在限定时间内结束");
    out
}

#[tokio::test]
async fn start_side_question_streams_text_and_reasoning_without_writing_session() {
    let dir = TempDir::new("side-question");
    let mock = MockLlm::new("mock");
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(vec![provider("p1", "mock", "local", &[("m", 32_000)])]))))
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new("p1", "m")),
            auto_title: false,
            ..Default::default()
        });
    builder.adapter(mock.clone());
    let h = builder.build();
    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let events_before = session.events().len();
    mock.push(vec![
        Ok(StreamChunk::Text(String::new())),
        Ok(StreamChunk::Reasoning("why".into())),
        Ok(StreamChunk::Reasoning(String::new())),
        Ok(StreamChunk::Text("A".into())),
        Ok(StreamChunk::Usage(Usage::default())),
        Ok(StreamChunk::Text("B".into())),
        Ok(StreamChunk::Finish(FinishReason::Stop)),
    ]);

    let (rx, _cancel) = h.start_side_question(
        ModelRef::new("p1", "m"),
        "sys".into(),
        vec![Message::user("q")],
        ReasoningEffort::Low,
        Some(session.id.clone()),
        None,
        true,
    );
    let got = drain_side_question(rx).await;
    assert_eq!(
        got,
        vec![
            Ok(SideQuestionChunk::Reasoning("why".into())),
            Ok(SideQuestionChunk::Text("A".into())),
            Ok(SideQuestionChunk::Text("B".into())),
        ]
    );
    assert_eq!(session.events().len(), events_before, "旁白提问不写会话事件");
    {
        let reqs = mock.seen.lock();
        let req = reqs.last().unwrap();
        assert_eq!(req.model, "m");
        assert_eq!(req.reasoning_effort, ReasoningEffort::Low);
        assert!(req.cache_key.as_deref().is_some_and(|key| key.starts_with("djg-sq-")));
        assert!(req.tools.is_empty());
        assert!(req.max_tokens.is_some_and(|tokens| tokens > 0));
    }

    mock.push(vec![Ok(StreamChunk::Text("custom".into()))]);
    let (rx, _cancel) = h.start_side_question(
        ModelRef::new("p1", "m"),
        String::new(),
        vec![Message::user("q2")],
        ReasoningEffort::Off,
        Some(session.id.clone()),
        Some("explicit-cache".into()),
        true,
    );
    assert_eq!(drain_side_question(rx).await, vec![Ok(SideQuestionChunk::Text("custom".into()))]);
    assert_eq!(mock.seen.lock().last().unwrap().cache_key.as_deref(), Some("explicit-cache"));
    h.shutdown();
}

#[tokio::test]
async fn start_side_question_recipient_guard_overflow_and_midstream_cancel() {
    let dir = TempDir::new("side-question-guards");
    let mock = MockLlm::new("mock");
    let providers = vec![
        provider("p1", "mock", "https://one.invalid", &[("m1", 32_000)]),
        provider("p2", "mock", "https://two.invalid", &[("m2", 32_000), ("tiny", 8_000)]),
    ];
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(providers))))
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new("p1", "m1")),
            auto_title: false,
            ..Default::default()
        });
    builder.adapter(mock.clone());
    let h = builder.build();
    let session = h.new_session(dir.path().to_path_buf()).unwrap();

    let (rx, _cancel) = h.start_side_question(
        ModelRef::new("p2", "m2"),
        String::new(),
        vec![Message::user("q")],
        ReasoningEffort::Off,
        Some(session.id.clone()),
        None,
        false,
    );
    let refused = drain_side_question(rx).await;
    assert_eq!(refused.len(), 1);
    assert!(refused[0].is_err());
    assert!(mock.seen.lock().is_empty(), "未授权跨接收方时不发送请求");

    mock.push(vec![Ok(StreamChunk::Text("allowed".into()))]);
    let (rx, _cancel) = h.start_side_question(
        ModelRef::new("p2", "m2"),
        String::new(),
        vec![Message::user("q")],
        ReasoningEffort::Off,
        Some(session.id.clone()),
        None,
        true,
    );
    assert_eq!(drain_side_question(rx).await, vec![Ok(SideQuestionChunk::Text("allowed".into()))]);

    let (rx, _cancel) = h.start_side_question(
        ModelRef::new("p2", "tiny"),
        String::new(),
        vec![Message::user("a".repeat(40_000))],
        ReasoningEffort::Off,
        None,
        None,
        true,
    );
    let overflow = drain_side_question(rx).await;
    assert_eq!(overflow.len(), 1);
    assert!(overflow[0].is_err());
    assert!(mock.seen.lock().iter().all(|r| r.model != "tiny"), "上下文超限时不调用适配器");

    mock.replies.lock().push_back(MockReply::Hang);
    let m2_seen_before = mock.seen.lock().iter().filter(|r| r.model == "m2").count();
    let (rx, cancel) = h.start_side_question(
        ModelRef::new("p2", "m2"),
        String::new(),
        vec![Message::user("wait")],
        ReasoningEffort::Off,
        None,
        None,
        true,
    );
    tokio::time::timeout(Duration::from_secs(2), async {
        while mock.seen.lock().iter().filter(|r| r.model == "m2").count() <= m2_seen_before {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("旁白流应先到达 mock 适配器");
    drop(cancel);
    let mut rx = rx;
    let after_cancel = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.expect("取消后流应立即关闭");
    assert!(after_cancel.is_none(), "流式中途取消不应再发错误块");
    h.shutdown();
}

#[tokio::test]
async fn search_snippet_unicode_lowercase_expansion_and_whitespace_query() {
    let dir = TempDir::new("snippet-unicode");
    let h = Harness::builder(tokio::runtime::Handle::current()).build();
    let s = h.new_session(dir.path().to_path_buf()).unwrap();
    s.append(EventKind::UserMessage {
        parts: vec![Part::text(format!("{}needle", "İ".repeat(100)))],
        injected: false,
        queued_id: None,
        model: None,
    });
    s.append(EventKind::UserMessage {
        parts: vec![Part::text(format!("{}Résumé\nend", "前".repeat(80)))],
        injected: false,
        queued_id: None,
        model: None,
    });

    let hits = h.search_session_hits("needle");
    let snippet = &hits[&s.id].snippet;
    assert!(snippet.contains("needle"), "展开小写后摘要仍须包含命中词：{snippet}");
    let ws_hits = h.search_session_hits("RÉSUMÉ\nend");
    let ws_snippet = &ws_hits[&s.id].snippet;
    assert!(ws_snippet.contains("Résumé end"), "带换行查询折叠后仍须命中正文：{ws_snippet}");
    h.shutdown();
}
