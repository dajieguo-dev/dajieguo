//! 用进程内模型重放多轮响应，验证从输入到持久化的完整执行路径。
use async_trait::async_trait;
use djg_core::schedule::RunStatus;
use djg_core::store::MemoryStore;
use djg_core::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

struct Model {
    case: &'static str,
    requests: Mutex<Vec<Vec<String>>>,
}
impl ProviderDirectory for Model {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(
                json!({"id":"test","name":"test","protocol":"local","base_url":"local","models":[{"id":"test"}]}),
            )
            .unwrap(),
        ]
    }
}
#[async_trait]
impl LlmAdapter for Model {
    fn protocol(&self) -> &str {
        "local"
    }
    async fn stream(&self, _: &ProviderConfig, r: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        let n = {
            let mut requests = self.requests.lock();
            requests.push(r.messages.iter().map(Message::text).collect());
            requests.len()
        };
        let call = || StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("call".into()),
            name: Some("sample".into()),
            arguments: json!({"path":"sample"}).to_string(),
        };
        let chunks = match self.case {
            "malformed" | "missing_arg" => vec![
                call(),
                StreamChunk::ToolCallDelta {
                    index: 1,
                    id: Some("other".into()),
                    name: Some("sample".into()),
                    arguments: if self.case == "malformed" { "{".into() } else { String::new() },
                },
                StreamChunk::Finish(FinishReason::ToolCalls),
            ],
            "gui_failure" if n == 1 => {
                let mut chunks = ["gui_browser", "gui_computer", "sample"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, name)| StreamChunk::ToolCallDelta {
                        index,
                        id: Some(format!("gui-{index}")),
                        name: Some(name.into()),
                        arguments: json!({"path":"sample"}).to_string(),
                    })
                    .collect::<Vec<_>>();
                chunks.push(StreamChunk::Finish(FinishReason::ToolCalls));
                chunks
            }
            "unchanged" => vec![call(), StreamChunk::Finish(FinishReason::ToolCalls)],
            "hang" => std::future::pending().await,
            "truncate" => vec![call(), StreamChunk::Finish(FinishReason::Length)],
            "filter" => vec![call(), StreamChunk::Finish(FinishReason::ContentFilter)],
            "short" if n == 1 => vec![call(), StreamChunk::Finish(FinishReason::ToolCalls)],
            "short" if r.messages.iter().any(|m| m.text().len() > 1000) => {
                return Err(LlmError::ContextOverflow("overflow".into()));
            }
            "partial" => vec![StreamChunk::Text("partial".into()), StreamChunk::Finish(FinishReason::Length)],
            "repeat" => vec![
                StreamChunk::ToolCallDelta { index: 0, id: None, name: Some("missing".into()), arguments: "{}".into() },
                StreamChunk::Finish(FinishReason::ToolCalls),
            ],
            _ => vec![StreamChunk::Text(format!("output{n}")), StreamChunk::Finish(FinishReason::Stop)],
        };
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

struct Sample;
#[async_trait]
impl Tool for Sample {
    fn name(&self) -> &str {
        "sample"
    }
    fn description(&self) -> String {
        "sample".into()
    }
    fn parameters(&self) -> Value {
        json!({"required":["path"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("x".repeat(4000))
    }
}

fn setup(case: &'static str, store: Arc<MemoryStore>) -> (Harness, Arc<Session>, Arc<Model>) {
    let model = Arc::new(Model { case, requests: Mutex::default() });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(store)
        .providers(model.clone())
        .settings(move || RuntimeSettings {
            auto_title: false,
            keep_recent_steps: 2,
            first_response_timeout_secs: 1,
            max_retries: if case == "hang" { 0 } else { 1 },
            ..Default::default()
        });
    builder.adapter(model.clone()).tool(Arc::new(Sample));
    let h = builder.build();
    let s = h.new_session(std::env::temp_dir()).unwrap();
    (h, s, model)
}
async fn send(h: &Harness, s: &Arc<Session>, msg: &str) {
    h.send_message(&s.id, vec![Part::text(msg)], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(4), h.agent(s).wait_idle()).await.unwrap();
}
#[tokio::test]
async fn 截断与过滤均不执行工具且不会假报成功() {
    for case in ["truncate", "filter", "malformed", "missing_arg"] {
        let (h, s, model) = setup(case, Default::default());
        send(&h, &s, "run").await;
        assert!(
            !s.events().iter().any(|e| matches!(e.kind, EventKind::ToolCall { .. } | EventKind::ToolResult { .. }))
        );
        assert_eq!(s.run_outcome().0, RunStatus::Failed);
        assert_eq!(model.requests.lock().len(), if case == "filter" { 1 } else { 2 });
    }
}
#[tokio::test]
async fn 未收到响应头也会超时() {
    let (h, s, _) = setup("hang", Default::default());
    send(&h, &s, "run").await;
    assert_eq!(s.run_outcome().0, RunStatus::Failed);
}
#[tokio::test]
async fn 同样的错误不会循环到步数上限() {
    let (h, s, m) = setup("repeat", Default::default());
    send(&h, &s, "run").await;
    assert_eq!(s.run_outcome().0, RunStatus::Failed);
    assert_eq!(m.requests.lock().len(), 3);
}
#[tokio::test]
async fn 一步即溢出时可恢复且保留工具原文() {
    let (h, s, _) = setup("short", Default::default());
    send(&h, &s, "start").await;
    assert_eq!(s.run_outcome().0, RunStatus::Done);
    assert!(s.messages().iter().any(|m| m.text().len() == 4000));
}
#[tokio::test]
async fn 二次压缩继承摘要且分支保留切点与附件() {
    let (h, s, m) = setup("normal", Default::default());
    for msg in ["first", "second", "third"] {
        send(&h, &s, &format!("{msg} {}", "context ".repeat(80))).await;
    }
    let a = h.agent(&s);
    compaction::compact(&a, &CancellationToken::new()).await.unwrap();
    std::fs::create_dir_all(s.artifact_dir().join("checkpoints")).unwrap();
    std::fs::write(s.artifact_dir().join("checkpoints/one"), "old").unwrap();
    let branch = h.fork_session(&s.id).unwrap();
    assert_eq!(s.messages(), branch.messages());
    assert_eq!(std::fs::read(branch.artifact_dir().join("checkpoints/one")).unwrap(), b"old");
    std::fs::remove_dir_all(branch.artifact_dir()).unwrap();
    std::fs::remove_dir_all(s.artifact_dir()).unwrap();
    send(&h, &s, "fourth").await;
    compaction::compact(&a, &CancellationToken::new()).await.unwrap();
    let requests = m.requests.lock();
    let last = requests.last().unwrap();
    assert!(last[0].contains("output4"));
    assert!(!last.iter().any(|x| x == "first"));
}
#[tokio::test]
async fn 截断摘要不能提交且子任务返回失败() {
    let (h, s, _) = setup("partial", Default::default());
    for msg in ["first", "second", "third"] {
        send(&h, &s, msg).await;
    }
    let before = s.messages();
    assert!(compaction::compact(&h.agent(&s), &CancellationToken::new()).await.is_err());
    assert_eq!(s.messages(), before);
    let cx = ToolContext {
        harness: h.clone(),
        session: s.clone(),
        call_id: "id".into(),
        cancel: CancellationToken::new(),
        workspace: s.workspace(),
        observer: Default::default(),
        depth: 0,
        root_run_id: None,
    };
    let out = h
        .subagent_backend()
        .run(
            &cx,
            subagent::SubagentRequest {
                description: "test".into(),
                prompt: "test".into(),
                role: subagent::GENERAL_ROLE.into(),
            },
            Box::new(|_| {}),
        )
        .await;
    assert!(out.is_error);
}

#[tokio::test]
async fn 拖动保留输入顺序且重启不会自动发送() {
    let store = Arc::new(MemoryStore::default());
    let (h, s, _) = setup("hang", store.clone());
    for text in ["running", "first", "second", "third"] {
        h.send_message(&s.id, vec![Part::text(text)], SendMode::Queue).unwrap();
    }
    let q = h.queued_messages(&s.id);
    assert_eq!(q.len(), 3);
    h.reorder_queued(&s.id, q[2].id, q[0].id).unwrap();
    h.reorder_queued(&s.id, q[0].id, q[1].id).unwrap();
    assert_eq!(
        h.queued_messages(&s.id).iter().map(QueuedMessage::text).collect::<Vec<_>>(),
        ["third", "second", "first"]
    );
    assert_eq!(s.messages().len(), 1);
    h.shutdown();
    h.agent(&s).wait_idle().await;
    let (h, _, m) = setup("normal", store);
    let restored = h.session(&s.id).unwrap();
    assert!(h.queue_paused(&s.id));
    assert_eq!(h.queued_messages(&s.id).len(), 3);
    assert!(m.requests.lock().is_empty());
    assert_eq!(h.cancel_queued(&s.id, q[1].id).unwrap().unwrap().text(), "second");
    h.reorder_queued(&s.id, q[1].id, q[0].id).unwrap();
    h.start_queued(&s.id, None).unwrap();
    h.agent(&restored).wait_idle().await;
    let requests = m.requests.lock();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].last().unwrap(), "third");
    assert_eq!(requests[1].last().unwrap(), "first");
    assert!(restored.meta().pending_inputs.is_empty());
}

#[tokio::test]
async fn 单独发送恢复项不会顺带执行其他消息() {
    let store = Arc::new(MemoryStore::default());
    let (h, s, _) = setup("hang", store.clone());
    for text in ["running", "one", "two"] {
        h.send_message(&s.id, vec![Part::text(text)], SendMode::Queue).unwrap();
    }
    h.shutdown();
    h.agent(&s).wait_idle().await;
    let (h, _, m) = setup("normal", store);
    let q = h.queued_messages(&s.id);
    h.start_queued(&s.id, Some(q[1].id)).unwrap();
    h.agent(&h.session(&s.id).unwrap()).wait_idle().await;
    assert_eq!(m.requests.lock().len(), 1);
    assert_eq!(h.queued_messages(&s.id)[0].text(), "one");
    assert!(h.queue_paused(&s.id));
}

#[tokio::test]
async fn 连续只读查询结果无变化时暂停() {
    let (h, s, model) = setup("unchanged", Default::default());
    send(&h, &s, "run").await;
    assert_eq!(s.run_outcome().0, RunStatus::Failed);
    assert_eq!(model.requests.lock().len(), 5);
}

#[tokio::test]
async fn 长会话压缩后只构造有效尾部且界面增量与引擎一致() {
    let (_, s, _) = setup("normal", Default::default());
    for _ in 0..5000 {
        s.append(EventKind::UserMessage {
            parts: vec![Part::text("x".repeat(1024))],
            injected: false,
            queued_id: None,
            model: None,
        });
    }
    let last = s.append(EventKind::UserMessage {
        parts: vec![Part::text("last")],
        injected: false,
        queued_id: None,
        model: None,
    });
    s.append(EventKind::Compaction {
        summary: "summary".into(),
        first_kept_seq: last.seq,
        tokens_before: 1_280_000,
        tokens_after: None,
        native: None,
        protected_user_seq: None,
        pruned_outputs: Default::default(),
    });
    for _ in 0..500 {
        let current = s.messages();
        assert_eq!(current.len(), 2);
        assert_eq!(current[1].text(), "last");
    }
    s.append(EventKind::AssistantMessage {
        text: "ok".into(),
        reasoning: None,
        tool_calls: vec![],
        usage: Some(Usage { input_tokens: 100, output_tokens: 10, ..Default::default() }),
        finish: FinishReason::Stop,
        model: None,
        provider_data: None,
        timing: None,
    });
    s.append(EventKind::UserMessage { parts: vec![Part::text("next")], injected: false, queued_id: None, model: None });
    let view = transcript::Transcript::from_events(&s.events());
    assert_eq!(s.last_context_tokens(), Some(116));
    assert_eq!(view.context_tokens, s.last_context_tokens());
}

#[tokio::test]
async fn 摘要能从真实会话日志里按运行找回回复与步数() {
    let (h, s, _) = setup("normal", Default::default());
    send(&h, &s, "one").await;
    let first = s.meta().latest_run.unwrap().id;
    send(&h, &s, "two").await;
    let second = s.meta().latest_run.unwrap().id;
    assert_ne!(first, second);
    let events = s.events();
    // 新日志显式关联回复，旧日志仍须按起止边界得到相同摘要。
    let ids: Vec<_> =
        events.iter().filter(|e| matches!(e.kind, EventKind::AssistantMessage { .. })).map(|e| e.run_id).collect();
    assert_eq!(ids, [Some(first), Some(second)]);
    let mut legacy = events.clone();
    for e in &mut legacy {
        if matches!(e.kind, EventKind::AssistantMessage { .. }) {
            e.run_id = None;
        }
    }
    for log in [&events, &legacy] {
        let (a, b) = (runstate::digest(first, log), runstate::digest(second, log));
        assert_eq!((a.reply.as_str(), a.steps, a.status), ("output1", 1, Some(RunStatus::Done)));
        assert_eq!((b.reply.as_str(), b.steps, b.status), ("output2", 1, Some(RunStatus::Done)));
        assert!(a.last_seq < b.first_seq, "events of the two runs must not mix");
    }
}

/// 记录有没有真的执行的工具，种类可以换。
struct Counted {
    kind: ToolKind,
    ran: Arc<AtomicUsize>,
}
#[async_trait]
impl Tool for Counted {
    fn name(&self) -> &str {
        "sample"
    }
    fn description(&self) -> String {
        "counted".into()
    }
    fn parameters(&self) -> Value {
        json!({"required":["path"]})
    }
    fn kind(&self) -> ToolKind {
        self.kind
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        self.ran.fetch_add(1, Ordering::SeqCst);
        ToolOutput::ok("ran")
    }
}

/// 会话记录写不进去的存储：其余都交给内存存储。
#[derive(Default)]
struct FullDisk {
    memory: MemoryStore,
    full: AtomicBool,
}
impl djg_core::store::SessionStore for FullDisk {
    fn create(&self, meta: &SessionMeta) -> std::io::Result<()> {
        self.memory.create(meta)
    }
    fn append(&self, id: &str, event: &SessionEvent) -> std::io::Result<()> {
        if self.full.load(Ordering::Relaxed) {
            return Err(std::io::Error::other("no space left"));
        }
        self.memory.append(id, event)
    }
    fn save_meta(&self, meta: &SessionMeta) -> std::io::Result<()> {
        self.memory.save_meta(meta)
    }
    fn load(&self, id: &str) -> std::io::Result<Option<(SessionMeta, Vec<SessionEvent>)>> {
        self.memory.load(id)
    }
    fn list(&self) -> std::io::Result<Vec<SessionMeta>> {
        self.memory.list()
    }
    fn delete(&self, id: &str) -> std::io::Result<()> {
        self.memory.delete(id)
    }
    fn artifact_dir(&self, id: &str) -> std::path::PathBuf {
        self.memory.artifact_dir(id)
    }
}

#[tokio::test]
async fn 会话记录存不下时_会改动东西的工具暂停_只读的照常执行() {
    for (kind, paused) in [
        (ToolKind::Read, false),
        (ToolKind::Edit, true),
        (ToolKind::Execute, true),
        (ToolKind::Computer, true),
        (ToolKind::Mcp, true),
    ] {
        let store = Arc::new(FullDisk::default());
        store.full.store(true, Ordering::Relaxed);
        let model = Arc::new(Model { case: "short", requests: Mutex::default() });
        let ran = Arc::new(AtomicUsize::new(0));
        let mut builder = Harness::builder(tokio::runtime::Handle::current())
            .store(store)
            .providers(model.clone())
            .settings(|| RuntimeSettings { auto_title: false, first_response_timeout_secs: 1, ..Default::default() });
        builder.adapter(model.clone()).tool(Arc::new(Counted { kind, ran: ran.clone() }));
        let h = builder.build();
        let s = h.new_session(std::env::temp_dir()).unwrap();
        send(&h, &s, "run").await;
        assert!(s.save_error().is_some(), "{kind:?}: the record could not be saved");
        let result = s.events().into_iter().find_map(|e| match e.kind {
            EventKind::ToolResult { is_error, .. } => Some(is_error),
            _ => None,
        });
        assert_eq!(ran.load(Ordering::SeqCst), usize::from(!paused), "{kind:?} ran or not");
        assert_eq!(result, Some(paused), "{kind:?} error flag");
    }
}

struct ScriptedCompactModel {
    prefix: bool,
    replies: Mutex<std::collections::VecDeque<std::result::Result<Vec<StreamChunk>, LlmError>>>,
    seen: Mutex<Vec<LlmRequest>>,
}

impl ProviderDirectory for ScriptedCompactModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(json!({
                "id": "test",
                "name": "test",
                "protocol": self.protocol(),
                "base_url": "local",
                "models": [{"id": "test", "context_window": 128000, "max_output_tokens": 32768}]
            }))
            .unwrap(),
        ]
    }
}

#[async_trait]
impl LlmAdapter for ScriptedCompactModel {
    fn protocol(&self) -> &str {
        "scripted"
    }
    fn compaction_prefix(&self, _: &ProviderConfig, _: &str) -> llm::PrefixReuse {
        if self.prefix { llm::PrefixReuse::Read } else { llm::PrefixReuse::Disabled }
    }
    async fn stream(&self, _: &ProviderConfig, r: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        self.seen.lock().push(r);
        let next = self
            .replies
            .lock()
            .pop_front()
            .unwrap_or_else(|| Ok(vec![StreamChunk::Text("ok".into()), StreamChunk::Finish(FinishReason::Stop)]));
        let chunks = next?;
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

async fn setup_scripted_compact(
    compact_replies: Vec<std::result::Result<Vec<StreamChunk>, LlmError>>,
) -> (Harness, Arc<Session>, Arc<ScriptedCompactModel>) {
    setup_compact(compact_replies, false, 4).await
}

async fn setup_compact(
    compact_replies: Vec<std::result::Result<Vec<StreamChunk>, LlmError>>,
    prefix: bool,
    max_retries: u32,
) -> (Harness, Arc<Session>, Arc<ScriptedCompactModel>) {
    let mut replies = std::collections::VecDeque::new();
    // 构造 3 轮历史（其中第 1 轮带工具调用），确保压缩时有可拍平的工具记录
    replies.push_back(Ok(vec![
        StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("call_1".into()),
            name: Some("sample".into()),
            arguments: json!({"path": "a.rs"}).to_string(),
        },
        StreamChunk::Finish(FinishReason::ToolCalls),
    ]));
    replies.push_back(Ok(vec![StreamChunk::Text("done1".into()), StreamChunk::Finish(FinishReason::Stop)]));
    replies.push_back(Ok(vec![StreamChunk::Text("done2".into()), StreamChunk::Finish(FinishReason::Stop)]));
    replies.push_back(Ok(vec![
        StreamChunk::Text("done3".into()),
        StreamChunk::Usage(Usage { input_tokens: 5400, cache_read_tokens: 4600, ..Default::default() }),
        StreamChunk::Finish(FinishReason::Stop),
    ]));
    replies.extend(compact_replies);

    let model = Arc::new(ScriptedCompactModel { prefix, replies: Mutex::new(replies), seen: Mutex::default() });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(move || RuntimeSettings {
            auto_title: false,
            keep_recent_steps: 2,
            compact_reuse_prefix: prefix,
            compact_max_attempts: 3,
            max_retries,
            ..Default::default()
        });
    builder.adapter(model.clone()).tool(Arc::new(Sample));
    let builder = if prefix { builder.ledger(Arc::new(CompactLedger)) } else { builder };
    let h = builder.build();
    let s = h.new_session(std::env::temp_dir()).unwrap();
    for msg in ["first", "second", "third"] {
        send(
            &h,
            &s,
            &format!("{msg} {}", "context ".repeat(if prefix { if msg == "first" { 2000 } else { 10 } } else { 160 })),
        )
        .await;
    }
    model.seen.lock().clear();
    (h, s, model)
}

#[tokio::test]
async fn 压缩遇到截断工具调用空回复或溢出均可自动重试恢复() {
    // 1. 首次 Length 截断 -> 自动放大 max_tokens 并附加精简提示重试成功
    let (h, s, m) = setup_scripted_compact(vec![
        Ok(vec![StreamChunk::Text("cut off".into()), StreamChunk::Finish(FinishReason::Length)]),
        Ok(vec![StreamChunk::Text("## Goal\nconcise summary".into()), StreamChunk::Finish(FinishReason::Stop)]),
    ])
    .await;
    compaction::compact(&h.agent(&s), &CancellationToken::new()).await.unwrap();
    {
        let reqs = m.seen.lock();
        assert_eq!(reqs.len(), 2);
        assert!(reqs[1].max_tokens > reqs[0].max_tokens, "length retry should expand max_tokens");
        assert!(
            reqs.iter().all(|r| r.messages.iter().all(|msg| msg.role != Role::Tool && msg.tool_calls.is_empty())),
            "compaction request must not carry raw Role::Tool or tool_calls"
        );
    }

    // 2. 首次误发 ToolCalls -> 第二次空回复 -> 第三次成功
    let (h, s, m) = setup_scripted_compact(vec![
        Ok(vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: Some("bad".into()),
                name: Some("sample".into()),
                arguments: "{}".into(),
            },
            StreamChunk::Finish(FinishReason::ToolCalls),
        ]),
        Ok(vec![StreamChunk::Text("   ".into()), StreamChunk::Finish(FinishReason::Stop)]),
        Ok(vec![StreamChunk::Text("## Goal\nrecovered".into()), StreamChunk::Finish(FinishReason::Stop)]),
    ])
    .await;
    compaction::compact(&h.agent(&s), &CancellationToken::new()).await.unwrap();
    assert_eq!(m.seen.lock().len(), 3);

    // 3. 首次 ContextOverflow -> 缩减预算重试成功
    let (h, s, m) = setup_scripted_compact(vec![
        Err(LlmError::ContextOverflow("too long".into())),
        Ok(vec![StreamChunk::Text("## Goal\nshrunk".into()), StreamChunk::Finish(FinishReason::Stop)]),
    ])
    .await;
    compaction::compact(&h.agent(&s), &CancellationToken::new()).await.unwrap();
    assert_eq!(m.seen.lock().len(), 2);
}

#[tokio::test]
async fn 本地裁剪策略不调用模型即可完成压缩() {
    let model = Arc::new(ScriptedCompactModel {
        prefix: false,
        replies: Mutex::new(std::collections::VecDeque::from([
            Ok(vec![StreamChunk::Text("done1".into()), StreamChunk::Finish(FinishReason::Stop)]),
            Ok(vec![StreamChunk::Text("done2".into()), StreamChunk::Finish(FinishReason::Stop)]),
            Ok(vec![StreamChunk::Text("done3".into()), StreamChunk::Finish(FinishReason::Stop)]),
        ])),
        seen: Mutex::default(),
    });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(|| RuntimeSettings {
            auto_title: false,
            keep_recent_steps: 2,
            compaction_strategy: CompactionStrategy::LocalTrim,
            ..Default::default()
        });
    builder.adapter(model.clone());
    let h = builder.build();
    let s = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &s, &format!("first goal {}", "detailed context ".repeat(80))).await;
    for msg in ["second", "third"] {
        send(&h, &s, msg).await;
    }
    model.seen.lock().clear();

    compaction::compact(&h.agent(&s), &CancellationToken::new()).await.unwrap();
    assert!(model.seen.lock().is_empty(), "LocalTrim must not call the model");
    assert!(
        s.events()
            .iter()
            .any(|e| matches!(&e.kind, EventKind::Compaction { summary, .. } if summary.contains("first goal"))),
        "local summary should preserve the original user goal"
    );
}

struct CompactLedger;

impl djg_core::billing::RequestLedger for CompactLedger {
    fn begin(
        &self,
        _: djg_core::billing::RequestPlan,
    ) -> Result<djg_core::billing::Grant, djg_core::billing::LedgerError> {
        Ok(djg_core::billing::Grant { receipt: Box::new(CompactReceipt), max_output: None, notices: Vec::new() })
    }

    fn estimate_cost(&self, _: &ModelRef, usage: &Usage, _: bool) -> Option<djg_core::billing::Money> {
        Some(djg_core::billing::Money {
            currency: "USD".into(),
            units: i128::from(usage.input_tokens.saturating_sub(usage.cache_read_tokens)) * 10
                + i128::from(usage.cache_read_tokens),
        })
    }
}

struct CompactReceipt;
impl djg_core::billing::RequestReceipt for CompactReceipt {
    fn dispatched(&self) -> std::result::Result<(), String> {
        Ok(())
    }
    fn release(&self, _: &str) {}
    fn finish(&self, _: Option<Usage>, _: bool) {}
}

#[tokio::test]
async fn 复用前缀的截断和审核拦截遵守请求上限() {
    for (reason, retries) in [(FinishReason::Length, 0), (FinishReason::ContentFilter, 3)] {
        let (h, s, model) = setup_compact(vec![Ok(vec![StreamChunk::Finish(reason)])], true, retries).await;
        assert!(compaction::compact(&h.agent(&s), &CancellationToken::new()).await.is_err());
        let requests = model.seen.lock();
        assert_eq!(requests.len(), 1, "compaction must not retry");
        assert_eq!(requests[0].tools.len(), 1, "exercise the prefix reuse branch");
        assert!(!s.events().iter().any(|e| matches!(e.kind, EventKind::Compaction { .. })));
    }
}

#[tokio::test]
async fn 长单轮压缩后保留当前目标和完整工具结果() {
    let calls = (1..=3).map(|n| {
        Ok(vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: Some(format!("call_{n}")),
                name: Some("sample".into()),
                arguments: json!({"path": format!("file{n}.rs")}).to_string(),
            },
            StreamChunk::Finish(FinishReason::ToolCalls),
        ])
    });
    let replies = calls
        .chain([
            Ok(vec![StreamChunk::Text("done".into()), StreamChunk::Finish(FinishReason::Stop)]),
            Ok(vec![StreamChunk::Text("Earlier actions recorded.".into()), StreamChunk::Finish(FinishReason::Stop)]),
        ])
        .collect();
    let model = Arc::new(ScriptedCompactModel { prefix: false, replies: Mutex::new(replies), seen: Mutex::default() });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(|| RuntimeSettings { auto_title: false, keep_recent_tokens: Some(1050), ..Default::default() });
    builder.adapter(model).tool(Arc::new(Sample));
    let h = builder.build();
    let s = h.new_session(std::env::temp_dir()).unwrap();
    let goal = "Keep the user's exact requirement during the entire task.";
    send(&h, &s, goal).await;
    compaction::compact(&h.agent(&s), &CancellationToken::new()).await.unwrap();
    let projected = s.messages();
    assert_eq!(projected.iter().filter(|m| m.text() == goal).count(), 1);
    let calls: Vec<_> = projected.iter().flat_map(|m| &m.tool_calls).map(|call| call.id.as_str()).collect();
    let results: Vec<_> = projected.iter().filter_map(|m| m.tool_call_id.as_deref()).collect();
    assert_eq!(calls, ["call_3"]);
    assert_eq!(calls, results);
    let branch = h.fork_session_before_compaction(&s.id).unwrap();
    assert_eq!(branch.messages().iter().flat_map(|m| &m.tool_calls).count(), 3);
    assert_eq!(branch.messages().iter().filter(|m| m.text() == goal).count(), 1);
}

#[tokio::test]
async fn 回答过程中切换模型后后续消息按各自绑定的模型发送() {
    struct MultiModel {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        calls: Mutex<Vec<(String, String)>>,
    }
    impl ProviderDirectory for MultiModel {
        fn providers(&self) -> Vec<ProviderConfig> {
            vec![
                serde_json::from_value(json!({
                    "id": "multi",
                    "name": "multi",
                    "protocol": "local",
                    "base_url": "local",
                    "models": [
                        {"id": "model-a"},
                        {"id": "model-b"},
                        {"id": "model-c"}
                    ]
                }))
                .unwrap(),
            ]
        }
    }
    #[async_trait]
    impl LlmAdapter for MultiModel {
        fn protocol(&self) -> &str {
            "local"
        }
        async fn stream(&self, _: &ProviderConfig, r: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            let last_user =
                r.messages.iter().rev().find(|m| m.role == Role::User).map(Message::text).unwrap_or_default();
            let first = {
                let mut calls = self.calls.lock();
                calls.push((r.model.clone(), last_user.clone()));
                calls.len() == 1
            };
            if first {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let chunks = vec![
                StreamChunk::Text(format!("reply:{}:{}", r.model, last_user)),
                StreamChunk::Finish(FinishReason::Stop),
            ];
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
        }
    }

    let model = Arc::new(MultiModel {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        calls: Mutex::default(),
    });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(|| RuntimeSettings { auto_title: false, max_retries: 0, ..Default::default() });
    builder.adapter(model.clone());
    let h = builder.build();
    let s = h.new_session(std::env::temp_dir()).unwrap();

    let a = ModelRef::new("multi", "model-a");
    let b = ModelRef::new("multi", "model-b");
    let c = ModelRef::new("multi", "model-c");

    // 1. 先用 model-a 发出第一条消息
    h.update_session(&s.id, SessionPatch { model: Some(a.clone()), ..Default::default() }).unwrap();
    h.send_message(&s.id, vec![Part::text("q1")], SendMode::Queue).unwrap();
    model.entered.notified().await;

    // 2. 第一条回答中切换到 model-b，发第二条（排队）
    h.update_session(&s.id, SessionPatch { model: Some(b.clone()), ..Default::default() }).unwrap();
    h.send_message(&s.id, vec![Part::text("q2")], SendMode::Queue).unwrap();

    // 3. 再切换到 model-c，发第三条（排队）
    h.update_session(&s.id, SessionPatch { model: Some(c.clone()), ..Default::default() }).unwrap();
    h.send_message(&s.id, vec![Part::text("q3")], SendMode::Queue).unwrap();

    // 队列里的消息各自带上发送时绑定的模型
    let queued = h.queued_messages(&s.id);
    assert_eq!(queued.len(), 2);
    assert_eq!(queued[0].text(), "q2");
    assert_eq!(queued[0].model.as_ref(), Some(&b));
    assert_eq!(queued[1].text(), "q3");
    assert_eq!(queued[1].model.as_ref(), Some(&c));

    // 重排队列后，模型绑定依然跟着各自消息走
    h.reorder_queued(&s.id, queued[1].id, queued[0].id).unwrap();
    let reordered = h.queued_messages(&s.id);
    assert_eq!(reordered[0].text(), "q3");
    assert_eq!(reordered[0].model.as_ref(), Some(&c));
    assert_eq!(reordered[1].text(), "q2");
    assert_eq!(reordered[1].model.as_ref(), Some(&b));
    // 排回 q2 -> q3 再放行
    h.reorder_queued(&s.id, reordered[1].id, reordered[0].id).unwrap();

    model.release.notify_one();
    h.agent(&s).wait_idle().await;

    // 三条请求实际使用的模型各自正确
    assert_eq!(
        *model.calls.lock(),
        vec![
            ("model-a".to_string(), "q1".to_string()),
            ("model-b".to_string(), "q2".to_string()),
            ("model-c".to_string(), "q3".to_string()),
        ]
    );

    // 事件日志与转录里也记下了每条用户消息对应的模型
    let user_models: Vec<_> = s
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::UserMessage { injected: false, model, .. } => Some(model),
            _ => None,
        })
        .collect();
    assert_eq!(user_models, vec![Some(a.clone()), Some(b.clone()), Some(c.clone())]);

    let transcript = transcript::Transcript::from_events(&s.events());
    let item_models: Vec<_> = transcript
        .items
        .into_iter()
        .filter_map(|item| match item {
            transcript::Item::User { injected: false, model, .. } => Some(model),
            _ => None,
        })
        .collect();
    assert_eq!(item_models, vec![Some(a), Some(b), Some(c)]);
}

#[tokio::test]
async fn 回答过程中跨服务商切换模型不打断在途回合且新消息按新模型执行() {
    struct MultiProvider {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        calls: Mutex<Vec<(String, String, String)>>,
    }
    impl ProviderDirectory for MultiProvider {
        fn providers(&self) -> Vec<ProviderConfig> {
            vec![
                serde_json::from_value(json!({
                    "id": "prov-a",
                    "name": "Provider A",
                    "protocol": "local",
                    "base_url": "https://a.example",
                    "models": [{"id": "model-a"}]
                }))
                .unwrap(),
                serde_json::from_value(json!({
                    "id": "prov-b",
                    "name": "Provider B",
                    "protocol": "local",
                    "base_url": "https://b.example",
                    "models": [{"id": "model-b"}]
                }))
                .unwrap(),
                serde_json::from_value(json!({
                    "id": "prov-c",
                    "name": "Provider C",
                    "protocol": "local",
                    "base_url": "https://c.example",
                    "models": [{"id": "model-c"}]
                }))
                .unwrap(),
            ]
        }
    }
    #[async_trait]
    impl LlmAdapter for MultiProvider {
        fn protocol(&self) -> &str {
            "local"
        }
        async fn stream(&self, p: &ProviderConfig, r: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            let last_user =
                r.messages.iter().rev().find(|m| m.role == Role::User).map(Message::text).unwrap_or_default();
            let first = {
                let mut calls = self.calls.lock();
                calls.push((p.id.clone(), r.model.clone(), last_user.clone()));
                calls.len() == 1
            };
            if first {
                self.entered.notify_one();
                self.release.notified().await;
            }
            let chunks = if last_user == "q1" && !r.messages.iter().any(|m| m.role == Role::Tool) {
                vec![
                    StreamChunk::ToolCallDelta {
                        index: 0,
                        id: Some("call-1".into()),
                        name: Some("sample".into()),
                        arguments: r#"{"path":"a.txt"}"#.into(),
                    },
                    StreamChunk::Finish(FinishReason::ToolCalls),
                ]
            } else {
                vec![
                    StreamChunk::Text(format!("reply:{}:{}:{}", p.id, r.model, last_user)),
                    StreamChunk::Finish(FinishReason::Stop),
                ]
            };
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
        }
    }

    let model = Arc::new(MultiProvider {
        entered: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        calls: Mutex::default(),
    });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(|| RuntimeSettings { auto_title: false, max_retries: 0, ..Default::default() });
    builder.adapter(model.clone());
    builder.tool(Arc::new(Sample));
    let h = builder.build();
    let s = h.new_session(std::env::temp_dir()).unwrap();

    let a = ModelRef::new("prov-a", "model-a");
    let b = ModelRef::new("prov-b", "model-b");
    let c = ModelRef::new("prov-c", "model-c");

    h.update_session(&s.id, SessionPatch { model: Some(a.clone()), ..Default::default() }).unwrap();
    h.send_message(&s.id, vec![Part::text("q1")], SendMode::Queue).unwrap();
    model.entered.notified().await;

    // 回答进行中跨服务商确认并切换到 prov-b
    assert!(h.needs_model_recipient_confirmation(&s.id, &b));
    h.confirm_model_recipient(&s.id, &b).unwrap();
    assert!(!h.needs_model_recipient_confirmation(&s.id, &b));
    assert!(h.needs_model_recipient_confirmation(&s.id, &c));
    h.update_session(&s.id, SessionPatch { model: Some(b.clone()), ..Default::default() }).unwrap();

    // 在途回合的接收方指纹仍为 prov-a，确保下一步工具回调请求不会失败
    let recip_a = h.recipient_for(Some(&a), None);
    let recip_b = h.recipient_for(Some(&b), None);
    assert_eq!(s.meta().model_recipient, recip_a);

    // 排队发送新消息，绑定为 prov-b/model-b
    h.send_message(&s.id, vec![Part::text("q2")], SendMode::Queue).unwrap();

    model.release.notify_one();
    h.agent(&s).wait_idle().await;

    // prov-a 完成工具调用前后的两步，随后 q2 使用 prov-b 执行
    assert_eq!(
        *model.calls.lock(),
        vec![
            ("prov-a".to_string(), "model-a".to_string(), "q1".to_string()),
            ("prov-a".to_string(), "model-a".to_string(), "q1".to_string()),
            ("prov-b".to_string(), "model-b".to_string(), "q2".to_string()),
        ]
    );
    assert_eq!(s.meta().model_recipient, recip_b);
}

#[tokio::test]
async fn sleep_等待结束后按顺序依次执行后续排队消息() {
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    struct EchoLlm(Arc<Mutex<Vec<String>>>);
    impl ProviderDirectory for EchoLlm {
        fn providers(&self) -> Vec<ProviderConfig> {
            vec![
                serde_json::from_value(
                    json!({"id":"mock","name":"mock","protocol":"mock","base_url":"mock","models":[{"id":"m"}]}),
                )
                .unwrap(),
            ]
        }
    }
    #[async_trait]
    impl LlmAdapter for EchoLlm {
        fn protocol(&self) -> &str {
            "mock"
        }
        async fn stream(&self, _p: &ProviderConfig, r: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            let last_user =
                r.messages.iter().rev().find(|m| m.role == Role::User).map(Message::text).unwrap_or_default();
            self.0.lock().push(last_user.clone());
            let chunks = vec![StreamChunk::Text(format!("ok:{last_user}")), StreamChunk::Finish(FinishReason::Stop)];
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
        }
    }

    let llm = Arc::new(EchoLlm(calls.clone()));
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(llm.clone())
        .settings(|| RuntimeSettings { auto_title: false, max_retries: 0, ..Default::default() });
    b.adapter(llm);
    let h = b.build();
    let s = h.new_session(std::env::temp_dir()).unwrap();

    // 发送 1 秒的 /sleep，紧接着连发三条消息
    h.send_sleep(&s.id, QueuedSleep { spec: SleepSpec::Duration { secs: 1 }, raw: "1s".into() }, SendMode::Queue)
        .unwrap();
    assert_eq!(h.agent_status(&s.id), AgentStatus::Sleeping);
    h.send_message(&s.id, vec![Part::text("msg-1")], SendMode::Queue).unwrap();
    h.send_message(&s.id, vec![Part::text("msg-2")], SendMode::Queue).unwrap();
    h.send_message(&s.id, vec![Part::text("msg-3")], SendMode::Queue).unwrap();
    assert_eq!(h.queued_messages(&s.id).len(), 3);

    h.agent(&s).wait_idle().await;

    assert_eq!(*calls.lock(), vec!["msg-1", "msg-2", "msg-3"]);
    let transcript = transcript::Transcript::from_events(&s.events());
    let sleep_item = transcript.items.iter().find_map(|item| match item {
        transcript::Item::Sleep(s) => Some(s),
        _ => None,
    });
    assert_eq!(sleep_item.and_then(|s| s.outcome), Some(SleepOutcome::Completed));
}

#[tokio::test]
async fn sleep_提前跳过立即执行后续消息_取消则暂停队列() {
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    struct EchoLlm(Arc<Mutex<Vec<String>>>);
    impl ProviderDirectory for EchoLlm {
        fn providers(&self) -> Vec<ProviderConfig> {
            vec![
                serde_json::from_value(
                    json!({"id":"mock","name":"mock","protocol":"mock","base_url":"mock","models":[{"id":"m"}]}),
                )
                .unwrap(),
            ]
        }
    }
    #[async_trait]
    impl LlmAdapter for EchoLlm {
        fn protocol(&self) -> &str {
            "mock"
        }
        async fn stream(&self, _p: &ProviderConfig, r: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            let last_user =
                r.messages.iter().rev().find(|m| m.role == Role::User).map(Message::text).unwrap_or_default();
            self.0.lock().push(last_user.clone());
            let chunks = vec![StreamChunk::Text(format!("ok:{last_user}")), StreamChunk::Finish(FinishReason::Stop)];
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
        }
    }

    let llm = Arc::new(EchoLlm(calls.clone()));
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(llm.clone())
        .settings(|| RuntimeSettings { auto_title: false, max_retries: 0, ..Default::default() });
    b.adapter(llm);
    let h = b.build();
    let s = h.new_session(std::env::temp_dir()).unwrap();

    // 1. 提前跳过：60s 的 sleep 被跳过后，后续消息立刻执行
    h.send_sleep(&s.id, QueuedSleep { spec: SleepSpec::Duration { secs: 60 }, raw: "60s".into() }, SendMode::Queue)
        .unwrap();
    h.send_message(&s.id, vec![Part::text("after-skip")], SendMode::Queue).unwrap();
    assert!(h.skip_sleep(&s.id));
    h.agent(&s).wait_idle().await;
    assert_eq!(*calls.lock(), vec!["after-skip"]);

    // 2. 取消等待：sleep 记录为 Cancelled，排队的消息保留并暂停
    h.send_sleep(&s.id, QueuedSleep { spec: SleepSpec::Duration { secs: 60 }, raw: "60s".into() }, SendMode::Queue)
        .unwrap();
    h.send_message(&s.id, vec![Part::text("stay-queued")], SendMode::Queue).unwrap();
    let snap = h.run_snapshot(&s.id).unwrap();
    let target = RunTarget { root_session_id: s.id.clone(), run_id: snap.run_id, expected_revision: snap.revision };
    assert_eq!(h.control(&target, RunAction::Stop).0, ControlResult::Accepted);
    h.agent(&s).wait_idle().await;

    assert_eq!(*calls.lock(), vec!["after-skip"]);
    assert!(h.queue_paused(&s.id));
    assert_eq!(h.queued_messages(&s.id).len(), 1);
    assert_eq!(h.queued_messages(&s.id)[0].text(), "stay-queued");

    let outcomes: Vec<_> = s
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::SleepFinished { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect();
    assert_eq!(outcomes, vec![SleepOutcome::Skipped, SleepOutcome::Cancelled]);
}

struct SessionTools;
impl ToolSource for SessionTools {
    fn tools_for(&self, _: &SessionMeta) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(Sample)]
    }
}

#[tokio::test]
async fn 动态只读工具同样在第五次相同查询时暂停() {
    let model = Arc::new(Model { case: "unchanged", requests: Mutex::default() });
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .providers(model.clone())
        .settings(|| RuntimeSettings { max_steps: 8, auto_title: false, ..Default::default() });
    b.adapter(model.clone()).tool_source(Arc::new(SessionTools));
    let h = b.build();
    let session = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &session, "run").await;
    assert_eq!(model.requests.lock().len(), 5);
    assert!(matches!(
        session.events().last().unwrap().kind,
        EventKind::TurnFinished { failure: Some(FailureKind::Loop), .. }
    ));
}

struct SlowHook(&'static str);
#[async_trait]
impl Hook for SlowHook {
    fn name(&self) -> &str {
        "slow"
    }
    async fn pre_step(&self, _: &Agent) {
        if self.0 == "step" {
            std::future::pending().await
        }
    }
    async fn pre_tool(&self, _: &PendingToolCall, _: &ToolContext) -> ToolGate {
        if self.0 == "pre" {
            std::future::pending().await
        }
        ToolGate::Allow
    }
    async fn post_tool(&self, _: &PendingToolCall, _: &ToolContext, _: &mut ToolOutput) {
        if self.0 == "post" {
            std::future::pending().await
        }
    }
    async fn turn_stopping(&self, _: &Agent) -> TurnVerdict {
        std::future::pending().await
    }
}

#[tokio::test]
async fn 回合超时能取消所有异步钩子并配对工具结果() {
    futures::future::join_all(["step", "pre", "post", "stop"].map(|phase| async move {
        let model =
            Arc::new(Model { case: if phase == "stop" { "normal" } else { "unchanged" }, requests: Mutex::default() });
        let mut b = Harness::builder(tokio::runtime::Handle::current())
            .providers(model.clone())
            .settings(|| RuntimeSettings { turn_timeout_secs: 1, auto_title: false, ..Default::default() });
        b.adapter(model).tool(Arc::new(Sample)).hook(Arc::new(SlowHook(phase)));
        let h = b.build();
        let session = h.new_session(std::env::temp_dir()).unwrap();
        send(&h, &session, "run").await;
        assert_eq!(session.run_outcome().0, RunStatus::Interrupted, "{phase}");
        let events = session.events();
        assert_eq!(
            events.iter().filter(|e| matches!(e.kind, EventKind::ToolResult { .. })).count(),
            usize::from(matches!(phase, "pre" | "post"))
        );
    }))
    .await;
}

#[tokio::test]
async fn 插件单例冲突报告两个来源() {
    let mut plugins = PluginSet::<()>::default();
    for id in ["one", "two"] {
        plugins.add(Plugin::new(id, |b, _| Ok(b.store(Arc::new(MemoryStore::default()))))).unwrap();
    }
    let b = plugins.install(Harness::builder(tokio::runtime::Handle::current()), &mut ()).unwrap();
    assert!(b.try_build().is_err_and(|e| e.to_string().contains("store (one, two)")));
}

struct Lookup(String);
#[async_trait]
impl Tool for Lookup {
    fn name(&self) -> &str {
        "lookup"
    }
    fn description(&self) -> String {
        self.0.clone()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{(self.0.clone()):{"type":"string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("ok")
    }
}
struct ProjectTools;
impl ToolSource for ProjectTools {
    fn tools_for(&self, meta: &SessionMeta) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(Lookup(meta.workspace.file_name().unwrap().to_string_lossy().into_owned()))]
    }
}

#[tokio::test]
async fn 同名动态工具不能跨项目共享参数或描述() {
    let mut b = Harness::builder(tokio::runtime::Handle::current());
    b.tool_source(Arc::new(ProjectTools));
    let h = b.build();
    for project in ["a", "b", "a"] {
        let meta = h.new_session(std::env::temp_dir().join(project)).unwrap().meta();
        let shown = h.tool_schemas(&meta).remove(0);
        assert_eq!(shown.description, project);
        assert_eq!(shown.parameters, h.session_tool("lookup", &meta).unwrap().parameters());
    }
}

#[derive(Default)]
struct ChangingTool {
    revision: AtomicUsize,
    calls: AtomicUsize,
}

#[async_trait]
impl Tool for ChangingTool {
    fn name(&self) -> &str {
        "sample"
    }
    fn description(&self) -> String {
        "sample".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn extra_effects(&self) -> &[ToolEffect] {
        &[ToolEffect::Write]
    }
    fn definition_revision(&self) -> u64 {
        self.revision.load(Ordering::SeqCst) as u64
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolOutput::ok("done")
    }
}

#[async_trait]
impl Hook for ChangingTool {
    fn name(&self) -> &str {
        "rotate"
    }
    async fn pre_tool(&self, _: &PendingToolCall, _: &ToolContext) -> ToolGate {
        self.revision.fetch_add(1, Ordering::SeqCst);
        ToolGate::Allow
    }
}

#[tokio::test]
async fn 工具身份带有插件来源且审批期间换版不执行() {
    let tool = Arc::new(ChangingTool::default());
    let mut set = PluginSet::<()>::default();
    let registered = tool.clone();
    set.add(Plugin::new("custom", move |mut b, _| {
        b.tool(registered.clone()).hook(registered).tool_source(Arc::new(ProjectTools));
        Ok(b)
    }))
    .unwrap();
    let model = Arc::new(Model { case: "short", requests: Mutex::default() });
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .providers(model.clone())
        .settings(|| RuntimeSettings { auto_title: false, ..Default::default() });
    b.adapter(model);
    let h = set.install(b, &mut ()).unwrap().build();
    let s = h.new_session(std::env::temp_dir().join("project")).unwrap();
    let mut meta = s.meta();
    let d = h.resolve_tool("sample", &meta).unwrap().descriptor;
    assert_eq!(d.identity.plugin_id, "custom");
    assert!(d.capabilities.has(ToolEffect::Read) && d.capabilities.has(ToolEffect::Write));
    assert!(!d.capabilities.parallel && !d.capabilities.is_query());
    let other = h.resolve_tool("lookup", &meta).unwrap().descriptor;
    assert_eq!(other.identity.plugin_id, "custom");
    assert_ne!(other.identity.source_id, d.identity.source_id);
    meta.permission_mode = PermissionMode::Plan;
    assert!(h.resolve_tool("sample", &meta).is_none());
    send(&h, &s, "run").await;
    assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
    assert!(s.events().iter().any(|e| matches!(e.kind, EventKind::ToolResult { is_error: true, .. })));
    assert_ne!(h.resolve_tool("sample", &s.meta()).unwrap().descriptor.identity, d.identity);
}

struct DynamicEdit(Arc<AtomicUsize>);
impl ToolSource for DynamicEdit {
    fn source_id(&self) -> Option<&str> {
        Some("edits")
    }
    fn tools_for(&self, _: &SessionMeta) -> Vec<Arc<dyn Tool>> {
        vec![Arc::new(Counted { kind: ToolKind::Edit, ran: self.0.clone() })]
    }
}

#[derive(Clone, Default)]
struct ObserveEdits(Arc<AtomicBool>);
impl plugin::Workflow for ObserveEdits {
    fn begin(&self, _: &SessionMeta) -> Box<dyn plugin::WorkflowTurn> {
        Box::new(self.clone())
    }
    fn limits(&self, _: &SessionMeta) -> plugin::WorkflowLimits {
        Default::default()
    }
}
impl plugin::WorkflowTurn for ObserveEdits {
    fn after_tools(&self, failed: bool, _: bool, edited: bool) {
        self.0.store(!failed && edited, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn 旧工作流接收动态编辑信号且重复来源与重复策略均报错() {
    let runtime = tokio::runtime::Handle::current();
    let workflow = Arc::new(ObserveEdits::default());
    let source = Arc::new(DynamicEdit(Arc::default()));
    let mut duplicate = Harness::builder(runtime.clone());
    duplicate.tool_source(source.clone()).tool_source(source.clone());
    assert!(duplicate.try_build().is_err());
    assert!(
        Harness::builder(runtime.clone()).workflow(workflow.clone()).workflow(workflow.clone()).try_build().is_err()
    );
    let model = Arc::new(Model { case: "short", requests: Mutex::default() });
    let mut b = Harness::builder(runtime)
        .providers(model.clone())
        .workflow(workflow.clone())
        .settings(|| RuntimeSettings { auto_title: false, ..Default::default() });
    b.adapter(model).tool_source(source.clone());
    let h = b.build();
    let session = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &session, "run").await;
    assert_eq!(source.0.load(Ordering::SeqCst), 1);
    assert!(workflow.0.load(Ordering::SeqCst));
}

struct GuiTool(&'static str, ToolKind);
#[async_trait]
impl Tool for GuiTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> String {
        self.0.into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn kind(&self) -> ToolKind {
        self.1
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        assert_eq!(self.0, "gui_browser", "failure must stop the dependent desktop action");
        ToolOutput::err("simulated browser disconnect")
    }
}

#[tokio::test]
async fn 浏览器失败暂停同批桌面动作() {
    for tool_dispatch_strategy in ToolDispatchStrategy::ALL {
        let model = Arc::new(Model { case: "gui_failure", requests: Mutex::default() });
        let mut builder = Harness::builder(tokio::runtime::Handle::current())
            .store(Arc::new(MemoryStore::default()))
            .providers(model.clone())
            .settings(move || RuntimeSettings { tool_dispatch_strategy, auto_title: false, ..Default::default() });
        builder
            .adapter(model)
            .tool(Arc::new(GuiTool("gui_browser", ToolKind::Browser)))
            .tool(Arc::new(GuiTool("gui_computer", ToolKind::Computer)))
            .tool(Arc::new(Sample));
        let harness = builder.build();
        let session = harness.new_session(std::env::temp_dir()).unwrap();
        send(&harness, &session, "run").await;
        let results = session
            .events()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::ToolResult { name, content, is_error, .. } => Some((name, content, is_error)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results.len(), 3);
        assert!(results[0].2 && results[0].1.contains("simulated browser disconnect"));
        assert!(results[1].2);
        assert_eq!(results[2].0, "sample");
        assert!(!results[2].2);
    }
}
