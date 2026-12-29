//! 多模型比较（方案 P08）：快照固定且每个候选一字不差、没有工具、每个目标单独核对、先全部预留再发请求、
//! 一路出事不影响别的、取消不把已经发出的请求当作免费、比较不碰原会话。
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use djg_core::billing::{Grant, LedgerError, Money, Quote, RequestLedger, RequestPlan, RequestPurpose, RequestReceipt};
use djg_core::comparison::*;
use djg_core::store::MemoryStore;
use djg_core::*;
use futures::StreamExt as _;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::Notify;

/// 一个服务商：`url` 写在这里，`local` 表示它就在本机；没有 `key` 就是没填密钥。
fn provider(id: &str, protocol: &str, url: &str, local: bool, key: bool, models: Vec<Value>) -> ProviderConfig {
    let mut value = json!({
        "id": id, "name": id, "protocol": protocol, "base_url": url, "local": local, "models": models,
    });
    if key {
        value["api_key"] = json!("key");
    }
    serde_json::from_value(value).unwrap()
}

fn model(id: &str, window: u64, images: bool, tools: bool) -> Value {
    json!({"id": id, "context_window": window, "max_output_tokens": 4096, "images": images, "tools": tools})
}

fn standard() -> Vec<ProviderConfig> {
    vec![
        provider(
            "cloud-a",
            "fake",
            "https://a.example/v1",
            false,
            true,
            vec![
                model("steady", 100_000, true, true),
                model("other", 100_000, true, true),
                model("flaky", 100_000, true, true),
                model("picky", 100_000, true, true),
                model("cut", 100_000, true, true),
                model("slow", 100_000, true, true),
                model("hang", 100_000, true, true),
                model("stall", 100_000, true, true),
                model("huge", 100_000, true, true),
                model("trickle", 100_000, true, true),
                model("noimg", 100_000, false, true),
                model("tiny", 600, true, true),
                model("plain", 100_000, true, false),
            ],
        ),
        provider("cloud-b", "fake", "https://b.example/v1", false, true, vec![model("steady2", 100_000, true, true)]),
        provider("home", "fake", "http://localhost:11434/v1", true, false, vec![model("llama", 100_000, false, true)]),
        provider("home2", "fake", "http://localhost:11435/v1", true, false, vec![model("qwen", 100_000, false, true)]),
        provider("nokey", "fake", "https://n.example/v1", false, false, vec![model("m", 100_000, true, true)]),
        provider("odd", "unheard-of", "https://o.example/v1", false, true, vec![model("m", 100_000, true, true)]),
    ]
}

struct Providers(Vec<ProviderConfig>);

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        self.0.clone()
    }
}

/// 每个模型都给出思考内容和用量；`flaky` 一直报服务端错误，`picky` 一直说请求有问题，`hang` 一直不返回，
/// `cut` 说了半句就断流，`stall` 说了半句就再也不出声，`huge` 一口气说得远超上限，
/// `slow` 说完上半句后等 `gate` 才说下半句，`trickle` 每放行一次 `gate` 才多说一段。
#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<Seen>>,
    gate: Arc<Notify>,
}

#[derive(Clone)]
struct Seen {
    model: String,
    system: String,
    messages: Vec<Message>,
    /// 请求里带的工具定义的名字。
    tools: Vec<String>,
    max_tokens: Option<u32>,
    effort: ReasoningEffort,
}

fn ok(chunk: StreamChunk) -> Result<StreamChunk, LlmError> {
    Ok(chunk)
}

#[async_trait]
impl LlmAdapter for Fake {
    fn protocol(&self) -> &str {
        "fake"
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        self.seen.lock().push(Seen {
            model: request.model.clone(),
            system: request.system.clone(),
            messages: request.messages.clone(),
            tools: request.tools.iter().map(|tool| tool.name.clone()).collect(),
            max_tokens: request.max_tokens,
            effort: request.reasoning_effort,
        });
        let usage = Usage { input_tokens: 100, output_tokens: 20, ..Usage::default() };
        match request.model.as_str() {
            "flaky" => Err(LlmError::Server { status: 503, message: "down".into() }),
            "picky" => Err(LlmError::BadRequest { status: 400, message: "no".into() }),
            "hang" => {
                std::future::pending::<()>().await;
                unreachable!()
            }
            "cut" => Ok(Box::pin(futures::stream::iter(vec![
                ok(StreamChunk::Text("partial".into())),
                Err(LlmError::Network("reset".into())),
            ]))),
            // 说了半句就再也不出声，连接却一直开着
            "stall" => Ok(Box::pin(
                futures::stream::iter(vec![ok(StreamChunk::Text("started ".into()))]).chain(futures::stream::pending()),
            )),
            // 一口气说得远远超过上限
            "huge" => {
                let chunk = |letter: &str| ok(StreamChunk::Text(letter.repeat(MAX_OUTPUT_CHARS * 3 / 4)));
                Ok(Box::pin(futures::stream::iter(vec![
                    chunk("a"),
                    chunk("b"),
                    ok(StreamChunk::Usage(usage)),
                    ok(StreamChunk::Finish(FinishReason::Stop)),
                ])))
            }
            // 一小段一小段地说：每放行一次闸门才多说一段，说着的时候一直没有结束
            "trickle" => {
                let (first, second) = (self.gate.clone(), self.gate.clone());
                let one = futures::stream::iter(vec![ok(StreamChunk::Text("one ".into()))]);
                let two = futures::stream::once(async move {
                    first.notified().await;
                    ok(StreamChunk::Text("two ".into()))
                });
                let three = futures::stream::once(async move {
                    second.notified().await;
                    ok(StreamChunk::Text("three".into()))
                });
                let end = futures::stream::iter(vec![
                    ok(StreamChunk::Usage(usage)),
                    ok(StreamChunk::Finish(FinishReason::Stop)),
                ]);
                Ok(Box::pin(one.chain(two).chain(three).chain(end)))
            }
            "slow" => {
                let gate = self.gate.clone();
                let head = futures::stream::iter(vec![ok(StreamChunk::Text("first half ".into()))]);
                let tail = futures::stream::once(async move {
                    gate.notified().await;
                    ok(StreamChunk::Text("second half".into()))
                });
                let end = futures::stream::iter(vec![
                    ok(StreamChunk::Usage(usage)),
                    ok(StreamChunk::Finish(FinishReason::Stop)),
                ]);
                Ok(Box::pin(head.chain(tail).chain(end)))
            }
            name => Ok(Box::pin(futures::stream::iter(vec![
                ok(StreamChunk::Reasoning(format!("thinking-by-{name}"))),
                ok(StreamChunk::Text(format!("answer-by-{name}"))),
                ok(StreamChunk::Usage(usage)),
                ok(StreamChunk::Finish(FinishReason::Stop)),
            ]))),
        }
    }
}

/// 账本在每一路请求上看到的步骤。
#[derive(Clone, Debug, PartialEq)]
enum Step {
    Begin(String),
    Dispatched,
    Release(String),
    Finish { complete: bool, usage: bool },
}

type Log = Arc<Mutex<Vec<(String, Step)>>>;

/// 只记账不收费的账本：`refuse_quote` 让估价拒绝某个模型（界面上就是「预算不够」），`refuse_begin` 让预留拒绝它
/// （估价之后预算变了）；`tighten` 收紧某个模型的输出上限。
#[derive(Default)]
struct Ledger {
    log: Log,
    plans: Mutex<Vec<RequestPlan>>,
    refuse_quote: Mutex<HashMap<String, String>>,
    refuse_begin: Mutex<HashMap<String, String>>,
    tighten: Mutex<HashMap<String, u32>>,
    notices: Mutex<Vec<String>>,
}

struct Receipt {
    id: String,
    log: Log,
}

impl Receipt {
    fn note(&self, step: Step) {
        self.log.lock().push((self.id.clone(), step));
    }
}

impl RequestReceipt for Receipt {
    fn dispatched(&self) -> Result<(), String> {
        self.note(Step::Dispatched);
        Ok(())
    }
    fn release(&self, reason: &str) {
        self.note(Step::Release(reason.to_owned()));
    }
    fn finish(&self, usage: Option<Usage>, complete: bool) {
        self.note(Step::Finish { complete, usage: usage.is_some() });
    }
}

impl RequestLedger for Ledger {
    fn begin(&self, plan: RequestPlan) -> Result<Grant, LedgerError> {
        let label = plan.record.model.label();
        if let Some(reason) = self.refuse_begin.lock().get(&label) {
            return Err(LedgerError::Refused(reason.clone()));
        }
        let id = plan.record.id.clone();
        self.log.lock().push((id.clone(), Step::Begin(label.clone())));
        self.plans.lock().push(plan);
        Ok(Grant {
            receipt: Box::new(Receipt { id, log: self.log.clone() }),
            max_output: self.tighten.lock().get(&label).copied(),
            notices: self.notices.lock().clone(),
        })
    }

    fn quote(&self, plan: &RequestPlan) -> Quote {
        let label = plan.record.model.label();
        Quote {
            at_most: Some(Money { units: 2_000_000_000, currency: "USD".into() }),
            refused: self.refuse_quote.lock().get(&label).cloned(),
            ..Quote::default()
        }
    }
}

impl Ledger {
    /// 某个模型这一路请求在账本里走过的步骤；没登记过就是空的。
    fn steps(&self, model: &ModelRef) -> Vec<Step> {
        let label = model.label();
        let Some(id) = self.plans.lock().iter().find(|p| p.record.model.label() == label).map(|p| p.record.id.clone())
        else {
            return Vec::new();
        };
        self.log.lock().iter().filter(|(request, _)| *request == id).map(|(_, step)| step.clone()).collect()
    }

    /// 所有请求的步骤，按发生的先后。
    fn order(&self) -> Vec<Step> {
        self.log.lock().iter().map(|(_, step)| step.clone()).collect()
    }

    fn plan_of(&self, model: &ModelRef) -> RequestPlan {
        let label = model.label();
        self.plans.lock().iter().find(|p| p.record.model.label() == label).cloned().expect("the model was reserved")
    }
}

/// 内存里的比较记录。
#[derive(Default)]
struct Store {
    saved: Mutex<HashMap<String, ComparisonState>>,
    deleted: Mutex<Vec<String>>,
}

impl ComparisonStore for Store {
    fn save(&self, state: &ComparisonState) -> Result<(), String> {
        self.saved.lock().insert(state.id.clone(), state.clone());
        Ok(())
    }
    fn load(&self, id: &str) -> Result<Option<ComparisonState>, String> {
        Ok(self.saved.lock().get(id).cloned())
    }
    fn list(&self, session: &str, limit: usize) -> Result<Vec<ComparisonState>, String> {
        let mut found: Vec<_> = self.saved.lock().values().filter(|s| s.session == session).cloned().collect();
        found.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        found.truncate(limit);
        Ok(found)
    }
    fn delete_session(&self, session: &str) -> Result<(), String> {
        self.saved.lock().retain(|_, s| s.session != session);
        self.deleted.lock().push(session.to_owned());
        Ok(())
    }
}

struct Rig {
    harness: Harness,
    fake: Arc<Fake>,
    ledger: Arc<Ledger>,
    store: Arc<Store>,
    dir: PathBuf,
}

fn m(provider: &str, model: &str) -> ModelRef {
    ModelRef::new(provider, model)
}

/// 会话里可用的一个只读工具。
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
        json!({"required": ["path"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("contents")
    }
}

fn rig() -> Rig {
    rig_with(8, 30)
}

/// `max_model_requests` 是同时最多几个模型请求；`first_response_secs` 是等第一块内容的期限。
fn rig_with(max_model_requests: usize, first_response_secs: u64) -> Rig {
    let fake = Arc::new(Fake::default());
    let ledger = Arc::new(Ledger::default());
    let store = Arc::new(Store::default());
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(Arc::new(Providers(standard())))
        .ledger(ledger.clone())
        .comparison_store(store.clone())
        .settings(move || RuntimeSettings {
            default_model: Some(m("cloud-a", "steady")),
            auto_title: false,
            max_retries: 0,
            first_response_timeout_secs: first_response_secs,
            // 引擎里的下限就是 10 秒：「说了半句就不出声」的测试只能等这么久
            idle_timeout_secs: 10,
            max_model_requests,
            ..Default::default()
        });
    // 会话自己有工具可用：比较的候选仍然一个都不该拿到
    builder.tool(Arc::new(Sample));
    builder.adapter(fake.clone());
    Rig {
        harness: builder.build(),
        fake,
        ledger,
        store,
        dir: std::env::temp_dir().join(format!("djg-p08-{}", new_id())),
    }
}

fn user(session: &Session, parts: Vec<Part>) -> u64 {
    session.append(EventKind::UserMessage { parts, injected: false, queued_id: None, model: None }).seq
}

fn assistant(session: &Session, text: &str, calls: Vec<ToolCall>) {
    session.append(EventKind::AssistantMessage {
        text: text.into(),
        reasoning: Some("private thoughts".into()),
        tool_calls: calls,
        usage: None,
        finish: FinishReason::Stop,
        model: Some(m("cloud-a", "steady")),
        provider_data: Some(json!({"signature": "sig"})),
        timing: None,
    });
}

fn tool_result(session: &Session, call_id: &str, name: &str, content: &str) {
    session.append(EventKind::ToolResult {
        call_id: call_id.into(),
        name: name.into(),
        content: content.into(),
        is_error: false,
        status: None,
        display: None,
        duration_ms: 0,
        images: Vec::new(),
    });
}

fn text(text: &str) -> Vec<Part> {
    vec![Part::text(text)]
}

/// 第二个问题之前的对话：一次工具调用、一段思考和私有数据，之后还有后续的回答和第三个问题。
struct Talk {
    first: u64,
    second: u64,
    third: u64,
}

impl Rig {
    fn session(&self) -> Arc<Session> {
        std::fs::create_dir_all(&self.dir).unwrap();
        self.harness.new_session(self.dir.clone()).unwrap()
    }

    fn talk(&self, session: &Session) -> Talk {
        let first = user(session, text("first question"));
        assistant(
            session,
            "I will look",
            vec![ToolCall { id: "c1".into(), name: "read_file".into(), arguments: json!({"path": "a.rs"}) }],
        );
        tool_result(session, "c1", "read_file", "file contents");
        assistant(session, "done reading", Vec::new());
        let second = user(session, text("second question"));
        assistant(session, "answer 2", Vec::new());
        let third = user(session, text("third question"));
        Talk { first, second, third }
    }

    fn draft(&self, session: &Session, question: u64, models: &[ModelRef]) -> Draft {
        Draft {
            session: session.id.clone(),
            question_seq: question,
            scope: Scope::Full,
            images: true,
            criteria: String::new(),
            targets: models.to_vec(),
        }
    }

    /// 不需要确认的比较直接开始。
    fn start(&self, draft: &Draft) -> String {
        self.harness.start_comparison(draft, &[]).expect("the comparison starts")
    }

    async fn until(&self, id: &str, what: impl Fn(&ComparisonState) -> bool) -> ComparisonState {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(state) = self.harness.comparison(id)
                    && what(&state)
                {
                    return state;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the comparison reaches the expected state")
    }

    /// 每一路都有了结果，并且这份结果已经存进了存储。
    async fn finished(&self, id: &str) -> ComparisonState {
        let state = self.until(id, ComparisonState::finished).await;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if self.store.saved.lock().get(id).is_some_and(ComparisonState::finished) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the finished comparison is saved");
        state
    }

    fn seen(&self, model: &str) -> Vec<Seen> {
        self.fake.seen.lock().iter().filter(|seen| seen.model == model).cloned().collect()
    }

    fn requests(&self) -> usize {
        self.fake.seen.lock().len()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn target<'a>(state: &'a ComparisonState, model: &ModelRef) -> &'a TargetState {
    state.targets.iter().find(|t| t.model == *model).expect("the model is one of the targets")
}

fn planned<'a>(plan: &'a Plan, model: &ModelRef) -> &'a TargetPlan {
    plan.targets.iter().find(|t| t.model == *model).expect("the model is one of the targets")
}

// ---- 快照 ----

#[tokio::test]
async fn 每个候选收到一字不差的快照_工具历史拍平成文字_没有工具() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let draft = rig.draft(&session, talk.second, &[m("cloud-a", "steady"), m("cloud-a", "other")]);
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    let id = rig.start(&draft);
    let state = rig.finished(&id).await;

    let expected = vec![
        Message::user("first question"),
        Message::assistant("I will look\n[tool call: read_file {\"path\":\"a.rs\"}]"),
        Message::user("[tool result: read_file]\nfile contents"),
        Message::assistant("done reading"),
        Message::user("second question"),
    ];
    let (steady, other) = (rig.seen("steady"), rig.seen("other"));
    assert_eq!((steady.len(), other.len()), (1, 1), "each candidate is asked exactly once");
    assert_eq!(steady[0].messages, expected, "the history is flattened and stops at the question");
    assert_eq!(other[0].messages, expected, "every candidate receives the same messages");
    assert_eq!(steady[0].system, other[0].system);
    assert!(steady[0].system.contains("no tools are available"), "{}", steady[0].system);
    assert!(steady[0].tools.is_empty() && other[0].tools.is_empty(), "candidates get no tools");
    for message in &steady[0].messages {
        assert!(matches!(message.role, Role::User | Role::Assistant));
        assert!(message.tool_calls.is_empty() && message.tool_call_id.is_none());
        assert!(message.reasoning.is_none() && message.provider_data.is_none());
    }
    let sent = steady[0].messages.iter().map(Message::text).collect::<Vec<_>>().join("\n");
    assert!(!sent.contains("third question") && !sent.contains("answer 2"), "later turns are not part of it");

    assert_eq!(plan.messages, 5);
    assert_eq!(plan.digest.len(), 64);
    assert_eq!(state.digest, plan.digest, "the recorded digest is the one the user was shown");
    assert_eq!((state.messages, state.question.as_str()), (5, "second question"));
    assert!(plan.tokens > 0 && plan.targets.iter().all(|t| t.input_tokens > plan.tokens));
}

#[tokio::test]
async fn 之后会话里再发生什么都不影响已经固定的快照() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let before = rig.harness.plan_comparison(&rig.draft(&session, talk.second, &[m("cloud-a", "steady")])).unwrap();
    // 会话继续往下走：又问了几个问题、有了回答
    user(&session, text("a much later question"));
    assistant(&session, "a much later answer", Vec::new());
    let after = rig.harness.plan_comparison(&rig.draft(&session, talk.second, &[m("cloud-a", "steady")])).unwrap();
    assert_eq!(before.digest, after.digest, "the same question always gives the same snapshot");
    // 选的是更晚的问题就是另一份快照
    let later = rig.harness.plan_comparison(&rig.draft(&session, talk.third, &[m("cloud-a", "steady")])).unwrap();
    assert_ne!(before.digest, later.digest);
    assert!(later.messages > before.messages);
}

#[tokio::test]
async fn 发送范围_整段_最近几条_只发问题() {
    let rig = rig();
    let session = rig.session();
    for turn in 1..=5 {
        user(&session, text(&format!("u{turn}")));
        assistant(&session, &format!("a{turn}"), Vec::new());
    }
    let last = user(&session, text("u6"));
    let models = [m("cloud-a", "steady"), m("cloud-a", "other")];
    let mut draft = rig.draft(&session, last, &models);

    draft.scope = Scope::Full;
    assert_eq!(rig.harness.plan_comparison(&draft).unwrap().messages, 11);

    // 最近几条：从中间切开时不能以助手的话开头
    draft.scope = Scope::Recent;
    let recent = rig.harness.plan_comparison(&draft).unwrap();
    assert_eq!(recent.messages, 5, "the leading assistant message is dropped");
    let id = rig.start(&draft);
    rig.finished(&id).await;
    let sent = &rig.seen("steady")[0].messages;
    assert_eq!(sent.iter().map(Message::text).collect::<Vec<_>>(), ["u4", "a4", "u5", "a5", "u6"]);
    assert_eq!(sent[0].role, Role::User);

    draft.scope = Scope::Question;
    let alone = rig.harness.plan_comparison(&draft).unwrap();
    assert_eq!(alone.messages, 1);
    assert!(alone.tokens < recent.tokens);
    assert_ne!(alone.digest, recent.digest);
}

#[tokio::test]
async fn 图片不勾就一张不发_勾上列进附件清单_模型不支持图片就不能发() {
    let rig = rig();
    let session = rig.session();
    let image = Part::Image { media_type: "image/png".into(), data: "AAAA".into(), name: Some("shot.png".into()) };
    user(&session, text("earlier"));
    assistant(&session, "ok", Vec::new());
    user(&session, vec![image.clone()]);
    assistant(&session, "seen", Vec::new());
    let question = user(&session, vec![Part::text("look at this"), image.clone()]);
    let models = [m("cloud-a", "steady"), m("cloud-a", "noimg")];

    // 不带图片：没有附件，消息里只留一句说明，不支持图片的模型也能比
    let mut draft = rig.draft(&session, question, &models);
    draft.images = false;
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert!(plan.attachments.is_empty());
    assert_eq!(plan.omitted_images, 2);
    assert!(plan.targets.iter().all(|t| t.missing.is_empty()), "{:?}", plan.targets);
    let id = rig.start(&draft);
    rig.finished(&id).await;
    for model in ["steady", "noimg"] {
        let sent = &rig.seen(model)[0].messages;
        assert!(sent.iter().flat_map(|m| &m.parts).all(|p| matches!(p, Part::Text { .. })), "no image is sent");
        assert!(sent.iter().any(|m| m.text() == "[image omitted]"), "a message that held only an image keeps a note");
    }

    // 带图片：每张都列进附件清单，不支持图片的模型被挡下，一个请求也不发
    draft.images = true;
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert_eq!(
        plan.attachments,
        vec![
            Attachment { name: "shot.png".into(), media_type: "image/png".into(), bytes: 3 },
            Attachment { name: "shot.png".into(), media_type: "image/png".into(), bytes: 3 },
        ]
    );
    assert_eq!(plan.omitted_images, 0);
    assert_eq!(planned(&plan, &m("cloud-a", "noimg")).missing, vec![Missing::Images]);
    assert!(planned(&plan, &m("cloud-a", "steady")).ready());
    let before = rig.requests();
    let blocked = rig.harness.start_comparison(&draft, &[]).unwrap_err();
    assert_eq!(blocked, ComparisonError::Blocked(vec![(m("cloud-a", "noimg"), vec![Missing::Images])]));
    assert_eq!(rig.requests(), before, "nothing is sent when one candidate cannot take the images");
}

#[tokio::test]
async fn 任务标准跟着问题发给每个候选_也记在比较里() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "other")];
    let plain = rig.harness.plan_comparison(&rig.draft(&session, talk.second, &models)).unwrap();
    let mut draft = rig.draft(&session, talk.second, &models);
    draft.criteria = "  be short and give one example  ".into();
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert_ne!(plan.digest, plain.digest, "the standard is part of the input summary");
    assert_eq!(plan.messages, plain.messages, "it rides along with the question, not as another message");

    let id = rig.start(&draft);
    let state = rig.finished(&id).await;
    assert_eq!(state.criteria, "be short and give one example");
    for model in ["steady", "other"] {
        let last = rig.seen(model)[0].messages.last().cloned().unwrap();
        let sent = last.text();
        assert!(sent.starts_with("second question"), "{sent}");
        assert!(sent.ends_with("be short and give one example"), "{sent}");
    }

    draft.criteria = "x".repeat(MAX_CRITERIA_CHARS + 1);
    assert_eq!(rig.harness.plan_comparison(&draft).unwrap_err(), ComparisonError::Criteria);
}

#[tokio::test]
async fn 压缩过的会话_压缩之前的问题没法原样比较_之后的可以() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    session.append(EventKind::Compaction {
        summary: "the early summary".into(),
        first_kept_seq: talk.second,
        tokens_before: 1_000,
        tokens_after: None,
        native: None,
        protected_user_seq: None,
        pruned_outputs: Default::default(),
    });
    let models = [m("cloud-a", "steady"), m("cloud-a", "other")];
    assert_eq!(
        rig.harness.plan_comparison(&rig.draft(&session, talk.first, &models)).unwrap_err(),
        ComparisonError::Compacted
    );
    let plan = rig.harness.plan_comparison(&rig.draft(&session, talk.second, &models)).unwrap();
    assert!(plan.messages >= 1);
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    rig.finished(&id).await;
    let sent = rig.seen("steady")[0].messages.iter().map(Message::text).collect::<Vec<_>>().join("\n");
    assert!(sent.contains("the early summary") && sent.contains("second question"), "{sent}");
}

#[tokio::test]
async fn 问题和目标数量不对时给出明确的原因() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let two = [m("cloud-a", "steady"), m("cloud-a", "other")];

    // 不是用户发的消息（助手的回答、系统代发的）、不存在的消息
    let answer = session.events().iter().find(|e| matches!(e.kind, EventKind::AssistantMessage { .. })).unwrap().seq;
    let injected = session
        .append(EventKind::UserMessage {
            parts: text("sent by the system"),
            injected: true,
            queued_id: None,
            model: None,
        })
        .seq;
    for seq in [answer, injected, 9_999] {
        assert_eq!(
            rig.harness.plan_comparison(&rig.draft(&session, seq, &two)).unwrap_err(),
            ComparisonError::NoQuestion
        );
    }
    // 目标：至少 2 个才叫比较，最多 3 个，同一个不能选两次
    let one = rig.draft(&session, talk.second, &two[..1]);
    assert_eq!(rig.harness.start_comparison(&one, &[]).unwrap_err(), ComparisonError::Targets);
    let four = rig.draft(
        &session,
        talk.second,
        &[m("cloud-a", "steady"), m("cloud-a", "other"), m("cloud-a", "plain"), m("cloud-b", "steady2")],
    );
    assert_eq!(rig.harness.plan_comparison(&four).unwrap_err(), ComparisonError::Targets);
    assert_eq!(rig.harness.start_comparison(&four, &[]).unwrap_err(), ComparisonError::Targets);
    let twice = rig.draft(&session, talk.second, &[m("cloud-a", "steady"), m("cloud-a", "steady")]);
    assert_eq!(rig.harness.plan_comparison(&twice).unwrap_err(), ComparisonError::Duplicate(m("cloud-a", "steady")));
    assert_eq!(rig.requests(), 0);
    assert!(rig.ledger.order().is_empty(), "nothing was reserved by any of these");

    // 子任务里的消息不做比较
    let child = rig
        .harness
        .create_child_session(&session.meta(), "call-1", "child".into(), GENERAL_ROLE, PermissionMode::default())
        .unwrap();
    let asked = user(&child, text("child question"));
    assert_eq!(rig.harness.plan_comparison(&rig.draft(&child, asked, &two)).unwrap_err(), ComparisonError::Child);
}

// ---- 逐个目标核对 ----

#[tokio::test]
async fn 有一个目标发不了整次比较就不开始_缺什么都说清楚() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    rig.ledger.refuse_quote.lock().insert(m("cloud-a", "flaky").label(), "monthly budget used up".into());
    let models = [m("nokey", "m"), m("odd", "m"), m("cloud-a", "flaky")];
    let draft = rig.draft(&session, talk.second, &models);
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert_eq!(planned(&plan, &m("nokey", "m")).missing, vec![Missing::Key]);
    assert_eq!(planned(&plan, &m("odd", "m")).missing, vec![Missing::Protocol("unheard-of".into())]);
    assert_eq!(planned(&plan, &m("cloud-a", "flaky")).missing, vec![Missing::Price("monthly budget used up".into())]);
    let gone = rig.draft(&session, talk.second, &[m("cloud-a", "steady"), m("cloud-a", "vanished")]);
    assert_eq!(
        planned(&rig.harness.plan_comparison(&gone).unwrap(), &m("cloud-a", "vanished")).missing,
        [Missing::Gone]
    );

    let error = rig.harness.start_comparison(&draft, &[]).unwrap_err();
    let ComparisonError::Blocked(list) = error else { panic!("expected the targets to be blocked") };
    assert_eq!(list.len(), 3, "every blocked target is reported, not just the first");
    assert_eq!(rig.requests(), 0);
    assert!(rig.ledger.order().is_empty(), "nothing is reserved when the plan is blocked");
}

#[tokio::test]
async fn 上下文放不进小窗口的模型被挡下_缩小范围后可以() {
    let rig = rig();
    let session = rig.session();
    for turn in 0..6 {
        user(&session, text(&format!("question {turn} {}", "filler ".repeat(120))));
        assistant(&session, &format!("answer {turn} {}", "filler ".repeat(120)), Vec::new());
    }
    let last = user(&session, text("the real question"));
    let models = [m("cloud-a", "steady"), m("cloud-a", "tiny")];
    let mut draft = rig.draft(&session, last, &models);
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert!(matches!(planned(&plan, &m("cloud-a", "tiny")).missing.as_slice(), [Missing::Context { .. }]));
    assert!(rig.harness.start_comparison(&draft, &[]).is_err());

    draft.scope = Scope::Question;
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert!(plan.targets.iter().all(TargetPlan::ready), "{:?}", plan.targets);
    let id = rig.start(&draft);
    rig.finished(&id).await;
}

#[tokio::test]
async fn 不支持工具的模型也能比_它们本来就不用工具() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let draft = rig.draft(&session, talk.second, &[m("cloud-a", "plain"), m("cloud-a", "steady")]);
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert!(plan.targets.iter().all(TargetPlan::ready), "{:?}", plan.targets);
    let id = rig.start(&draft);
    let state = rig.finished(&id).await;
    assert!(state.targets.iter().all(|t| t.status == TargetStatus::Done));
    assert!(rig.seen("plain")[0].tools.is_empty());
}

#[tokio::test]
async fn 只能发本机的会话_云端模型被挡下_本机模型可以() {
    let rig = rig();
    let session = rig.session();
    rig.harness
        .update_session(&session.id, SessionPatch { model: Some(m("home", "llama")), ..SessionPatch::default() })
        .unwrap();
    let talk = rig.talk(&session);
    let draft = rig.draft(&session, talk.second, &[m("home", "llama"), m("cloud-a", "steady")]);
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert!(plan.local_only);
    assert_eq!(planned(&plan, &m("cloud-a", "steady")).missing, vec![Missing::LocalOnly]);
    assert!(planned(&plan, &m("home", "llama")).ready());
    assert!(matches!(rig.harness.start_comparison(&draft, &[]), Err(ComparisonError::Blocked(_))));
    assert_eq!(rig.requests(), 0, "local-only content never reaches a cloud service");

    // 两个本机模型：可以比较；另一台本机服务也是新的接收方，要确认
    let local = rig.draft(&session, talk.second, &[m("home", "llama"), m("home2", "qwen")]);
    let plan = rig.harness.plan_comparison(&local).unwrap();
    assert!(plan.local_only && plan.targets.iter().all(TargetPlan::ready));
    assert!(!planned(&plan, &m("home", "llama")).needs_confirmation);
    assert!(planned(&plan, &m("home2", "qwen")).needs_confirmation);
    assert_eq!(
        rig.harness.start_comparison(&local, &[]).unwrap_err(),
        ComparisonError::Unconfirmed(vec![m("home2", "qwen")])
    );
    let id = rig.harness.start_comparison(&local, &[m("home2", "qwen")]).unwrap();
    let state = rig.finished(&id).await;
    assert!(state.local_only && state.targets.iter().all(|t| t.local));
}

#[tokio::test]
async fn 新的接收方逐个确认_确认也不改会话记着的接收方() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    rig.harness.confirm_model_recipient(&session.id, &m("cloud-a", "steady")).unwrap();
    let recorded = session.meta().model_recipient.clone();
    assert!(recorded.is_some());
    let events = session.events().len();

    let draft = rig.draft(&session, talk.second, &[m("cloud-a", "steady"), m("cloud-b", "steady2")]);
    let plan = rig.harness.plan_comparison(&draft).unwrap();
    assert!(!planned(&plan, &m("cloud-a", "steady")).needs_confirmation, "the same recipient needs no new consent");
    assert!(planned(&plan, &m("cloud-b", "steady2")).needs_confirmation);
    assert_ne!(planned(&plan, &m("cloud-b", "steady2")).recipient, planned(&plan, &m("cloud-a", "steady")).recipient);

    // 没确认：一个请求也不发、预算也不预留
    assert_eq!(
        rig.harness.start_comparison(&draft, &[]).unwrap_err(),
        ComparisonError::Unconfirmed(vec![m("cloud-b", "steady2")])
    );
    // 确认了别的模型不算
    assert!(matches!(
        rig.harness.start_comparison(&draft, &[m("cloud-a", "steady")]),
        Err(ComparisonError::Unconfirmed(_))
    ));
    assert_eq!(rig.requests(), 0);
    assert!(rig.ledger.order().is_empty());

    let id = rig.harness.start_comparison(&draft, &[m("cloud-b", "steady2")]).unwrap();
    let state = rig.finished(&id).await;
    assert!(state.targets.iter().all(|t| t.status == TargetStatus::Done));
    assert_eq!(session.meta().model_recipient, recorded, "comparing does not change who the session was sent to");
    assert_eq!(session.events().len(), events, "and writes nothing into the session");
}

#[tokio::test]
async fn 查不出会话发给过谁时_本机的目标也要确认_云端的目标挡下() {
    let rig = rig();
    let session = rig.session();
    // 会话用的模型所在的服务商后来被删掉了，内容发给过谁已经查不出来：只能当作不能离开本机，哪个目标都算新的接收方
    rig.harness
        .update_session(&session.id, SessionPatch { model: Some(m("removed", "gone")), ..SessionPatch::default() })
        .unwrap();
    let talk = rig.talk(&session);
    assert!(session.meta().model_recipient.is_none());

    let local = rig.draft(&session, talk.second, &[m("home", "llama"), m("home2", "qwen")]);
    let plan = rig.harness.plan_comparison(&local).unwrap();
    assert!(plan.local_only);
    assert!(plan.targets.iter().all(|t| t.ready() && t.needs_confirmation), "{:?}", plan.targets);
    assert_eq!(
        rig.harness.start_comparison(&local, &[]).unwrap_err(),
        ComparisonError::Unconfirmed(vec![m("home", "llama"), m("home2", "qwen")])
    );
    assert_eq!(rig.requests(), 0);
    assert!(rig.ledger.order().is_empty());

    let mixed = rig.draft(&session, talk.second, &[m("home", "llama"), m("cloud-a", "steady")]);
    let plan = rig.harness.plan_comparison(&mixed).unwrap();
    assert_eq!(planned(&plan, &m("cloud-a", "steady")).missing, vec![Missing::LocalOnly]);
}

// ---- 预算与派发 ----

#[tokio::test]
async fn 全部预留成功之后才开始发请求() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "other"), m("cloud-b", "steady2")];
    let id =
        rig.harness.start_comparison(&rig.draft(&session, talk.second, &models), &[m("cloud-b", "steady2")]).unwrap();
    let state = rig.finished(&id).await;
    assert_eq!(state.targets.len(), 3);
    let order = rig.ledger.order();
    let last_begin = order.iter().rposition(|s| matches!(s, Step::Begin(_))).unwrap();
    let first_dispatch = order.iter().position(|s| *s == Step::Dispatched).unwrap();
    assert!(last_begin < first_dispatch, "every reservation is made before any request is sent: {order:?}");
    for model in &models {
        let steps = rig.ledger.steps(model);
        assert!(
            matches!(
                steps.as_slice(),
                [Step::Begin(_), Step::Dispatched, Step::Finish { complete: true, usage: true }]
            ),
            "{steps:?}"
        );
    }
}

#[tokio::test]
async fn 有一路预留不下来就一个请求也不发_已经预留的全部释放() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "other"), m("cloud-b", "steady2")];
    rig.ledger.refuse_begin.lock().insert(m("cloud-b", "steady2").label(), "budget is gone".into());
    let draft = rig.draft(&session, talk.second, &models);
    let error = rig.harness.start_comparison(&draft, &[m("cloud-b", "steady2")]).unwrap_err();
    assert_eq!(error, ComparisonError::Refused { model: m("cloud-b", "steady2"), reason: "budget is gone".into() });
    assert!(error.to_string().contains("budget is gone"));

    assert_eq!(rig.requests(), 0, "no request went out");
    for model in &models[..2] {
        assert!(
            matches!(rig.ledger.steps(model).as_slice(), [Step::Begin(_), Step::Release(reason)] if reason == "comparison_not_started"),
            "{:?}",
            rig.ledger.steps(model)
        );
    }
    assert!(!rig.ledger.order().contains(&Step::Dispatched));
    assert!(rig.harness.comparisons_for(&session.id).is_empty(), "no comparison record exists");
    assert!(rig.store.saved.lock().is_empty());
}

#[tokio::test]
async fn 账本收紧的输出上限用在请求上_比较不属于会话正在跑的那一轮() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    rig.ledger.tighten.lock().insert(m("cloud-a", "steady").label(), 100);
    let models = [m("cloud-a", "steady"), m("cloud-a", "other")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    rig.finished(&id).await;
    assert_eq!(rig.seen("steady")[0].max_tokens, Some(100), "the ledger's tightened limit wins");
    assert_eq!(rig.seen("other")[0].max_tokens, Some(4096), "otherwise the model's own limit applies");

    for model in &models {
        let plan = rig.ledger.plan_of(model);
        assert_eq!(plan.record.purpose, RequestPurpose::Comparison);
        assert_eq!(plan.record.comparison_id.as_deref(), Some(id.as_str()));
        assert_eq!(plan.record.session_id.as_deref(), Some(session.id.as_str()));
        assert!(plan.record.run_id.is_none() && plan.record.task_id.is_none() && plan.record.group_id.is_none());
        assert_eq!(plan.output_limit, Some(4096), "the plan states the model's own limit; the grant may tighten it");
        assert!(plan.estimated_input > 0);
    }
}

#[tokio::test]
async fn 会话正在跑一轮时也能比较_请求不记到那一轮头上() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    // 会话自己的这一轮停在「等模型回答」：它有运行编号，比较的请求不能算在它头上
    rig.harness
        .update_session(&session.id, SessionPatch { model: Some(m("cloud-a", "hang")), ..SessionPatch::default() })
        .unwrap();
    rig.harness.send_message(&session.id, text("keep going"), SendMode::Queue).unwrap();
    let (run, _) = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(active) = rig.harness.active_run(&session.id) {
                return active;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the turn is running");

    let models = [m("cloud-a", "steady"), m("cloud-a", "other")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    rig.finished(&id).await;

    assert_eq!(rig.harness.active_run(&session.id).map(|(id, _)| id), Some(run), "the turn went on undisturbed");
    assert_eq!(
        rig.ledger.plan_of(&m("cloud-a", "hang")).record.run_id,
        Some(run),
        "the turn's own request does belong to the run"
    );
    for model in &models {
        assert_eq!(rig.ledger.plan_of(model).record.run_id, None, "{} is not part of the running turn", model.label());
    }
    rig.harness.interrupt(&session.id);
}

#[tokio::test]
async fn 比较的思考强度跟着会话() {
    let rig = rig();
    let session = rig.session();
    rig.harness
        .update_session(
            &session.id,
            SessionPatch { reasoning_effort: Some(ReasoningEffort::Low), ..Default::default() },
        )
        .unwrap();
    let talk = rig.talk(&session);
    let id = rig.start(&rig.draft(&session, talk.second, &[m("cloud-a", "steady"), m("cloud-a", "other")]));
    let state = rig.finished(&id).await;
    assert_eq!(state.effort, ReasoningEffort::Low);
    assert_eq!(rig.seen("steady")[0].effort, ReasoningEffort::Low);
    assert_eq!(rig.seen("other")[0].effort, ReasoningEffort::Low);
}

// ---- 各路互不影响 ----

#[tokio::test]
async fn 一路失败一路断流_不影响另一路的结果() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "cut"), m("cloud-a", "flaky")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    let state = rig.finished(&id).await;

    let done = target(&state, &models[0]);
    assert_eq!(done.status, TargetStatus::Done);
    assert_eq!(done.text, "answer-by-steady");
    assert_eq!(done.finish, Some(FinishReason::Stop));
    assert_eq!(done.usage.map(|u| (u.input_tokens, u.output_tokens)), Some((100, 20)));
    assert!(done.first_ms.is_some() && done.elapsed_ms.is_some() && done.started_at.is_some());
    assert!(done.failure.is_none());
    assert!(done.checks().iter().all(Check::ok) && done.checks().contains(&Check::Complete));

    let cut = target(&state, &models[1]);
    assert_eq!(cut.status, TargetStatus::Failed);
    assert_eq!(cut.text, "partial", "what arrived before the cut is kept");
    assert_eq!(cut.failure_kind, Some(FailureKind::Network));
    assert!(cut.failure.as_deref().is_some_and(|f| f.contains("reset")), "{:?}", cut.failure);
    assert!(cut.checks().iter().any(|c| !c.ok()));

    let flaky = target(&state, &models[2]);
    assert_eq!(flaky.status, TargetStatus::Failed);
    assert!(flaky.text.is_empty());
    assert_eq!(flaky.failure_kind, Some(FailureKind::Server));

    // 账本：成功的结算；断流的收到过内容，按未完成留着待核对；服务端错误无法确定有没有产生费用，也不释放
    assert!(matches!(rig.ledger.steps(&models[0]).last(), Some(Step::Finish { complete: true, usage: true })));
    assert!(matches!(rig.ledger.steps(&models[1]).last(), Some(Step::Finish { complete: false, .. })));
    let flaky_steps = rig.ledger.steps(&models[2]);
    assert!(matches!(flaky_steps.last(), Some(Step::Finish { complete: false, usage: false })), "{flaky_steps:?}");
    assert!(!flaky_steps.iter().any(|s| matches!(s, Step::Release(_))), "an unknown outcome is never treated as free");
}

#[tokio::test]
async fn 服务商明确拒绝的请求释放预留_别的照常完成() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "picky")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    let state = rig.finished(&id).await;
    assert_eq!(target(&state, &models[0]).status, TargetStatus::Done);
    let picky = target(&state, &models[1]);
    assert_eq!(picky.status, TargetStatus::Failed);
    assert_eq!(picky.failure_kind, Some(FailureKind::BadRequest));
    let steps = rig.ledger.steps(&models[1]);
    assert!(matches!(steps.last(), Some(Step::Release(_))), "a rejected request produced no cost: {steps:?}");
}

#[tokio::test]
async fn 迟迟不返回的一路按首包期限结束_已经发出的请求保留预留() {
    let rig = rig_with(8, 1);
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "hang")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    let state = rig.finished(&id).await;
    assert_eq!(target(&state, &models[0]).status, TargetStatus::Done);
    let hung = target(&state, &models[1]);
    assert_eq!(hung.status, TargetStatus::Failed);
    assert_eq!(hung.failure_kind, Some(FailureKind::Timeout));
    let steps = rig.ledger.steps(&models[1]);
    assert!(
        matches!(steps.as_slice(), [Step::Begin(_), Step::Dispatched, Step::Finish { complete: false, usage: false }]),
        "{steps:?}"
    );
}

/// 说了半句就不出声的一路要等满空闲期限（引擎里最短 10 秒），所以这条测试要跑十几秒。
#[tokio::test]
async fn 说了半句就不再出声的一路按空闲期限结束_留下已收到的文字_请求保留预留() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "stall")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    let state = rig.finished(&id).await;
    assert_eq!(target(&state, &models[0]).status, TargetStatus::Done, "the other candidate is not held up");
    let stalled = target(&state, &models[1]);
    assert_eq!(stalled.status, TargetStatus::Failed);
    assert_eq!(stalled.failure_kind, Some(FailureKind::Timeout));
    assert_eq!(stalled.text, "started ", "what arrived before the silence is kept");
    assert!(
        stalled.elapsed_ms.is_some_and(|ms| ms >= 10_000),
        "it waited out the idle period: {:?}",
        stalled.elapsed_ms
    );
    let steps = rig.ledger.steps(&models[1]);
    assert!(
        matches!(steps.as_slice(), [Step::Begin(_), Step::Dispatched, Step::Finish { complete: false, usage: false }]),
        "a request that went out is never treated as free: {steps:?}"
    );
}

#[tokio::test]
async fn 回答超过字数上限就截断_标明没有完整() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "huge")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    let state = rig.finished(&id).await;

    let huge = target(&state, &models[1]);
    assert_eq!(huge.status, TargetStatus::Done, "the stream itself ended normally");
    assert!(huge.truncated);
    assert_eq!(huge.text.chars().count(), MAX_OUTPUT_CHARS, "exactly up to the limit, not a character more");
    assert!(huge.text.starts_with('a') && huge.text.ends_with('b'));
    assert!(huge.checks().contains(&Check::Incomplete { reason: Some(FinishReason::Stop), truncated: true }));
    let normal = target(&state, &models[0]);
    assert!(!normal.truncated && normal.checks().contains(&Check::Complete));
}

#[tokio::test]
async fn 一边生成一边通知界面_不用等这一路结束() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let rx = rig.harness.subscribe();
    let models = [m("cloud-a", "steady"), m("cloud-a", "trickle")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    rig.until(&id, |s| target(s, &models[0]).status == TargetStatus::Done && target(s, &models[1]).text == "one ")
        .await;
    // 等其他的变化都通知完，再放行下一段：之后收到的任何通知，只可能是为这一段文字发的
    tokio::time::sleep(Duration::from_millis(500)).await;
    while rx.try_recv().is_ok() {}

    rig.fake.gate.notify_one();
    rig.until(&id, |s| target(s, &models[1]).text == "one two ").await;
    let told = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match rx.try_recv() {
                Ok(HarnessEvent::ComparisonChanged { id: changed }) => {
                    assert_eq!(changed, id);
                    return;
                }
                Ok(other) => panic!("a comparison must not emit {other:?}"),
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
    })
    .await;
    assert!(told.is_ok(), "the new text is announced while the candidate is still talking");
    assert_eq!(target(&rig.harness.comparison(&id).unwrap(), &models[1]).status, TargetStatus::Running);

    rig.fake.gate.notify_one();
    let state = rig.finished(&id).await;
    assert_eq!(target(&state, &models[1]).text, "one two three");
}

#[tokio::test]
async fn 取消其中一路_保留已经收到的文字_已发出的请求不当作免费() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "slow")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    rig.until(&id, |s| target(s, &models[1]).text == "first half ").await;

    assert!(rig.harness.cancel_comparison(&id, Some(1)));
    let state = rig.finished(&id).await;
    assert_eq!(target(&state, &models[0]).status, TargetStatus::Done, "the other candidate carries on");
    let slow = target(&state, &models[1]);
    assert_eq!(slow.status, TargetStatus::Cancelled);
    assert_eq!(slow.text, "first half ", "the partial answer stays visible");
    assert!(slow.failure.is_some());
    let steps = rig.ledger.steps(&models[1]);
    assert!(
        matches!(steps.as_slice(), [Step::Begin(_), Step::Dispatched, Step::Finish { complete: false, .. }]),
        "{steps:?}"
    );
    assert!(!steps.iter().any(|s| matches!(s, Step::Release(_))), "a request already sent is never released");
}

#[tokio::test]
async fn 取消全部_每一路都停下() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "slow"), m("cloud-a", "hang"), m("cloud-a", "steady")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    // steady 很快就结束；slow 说了半句、hang 还没有回应
    rig.until(&id, |s| target(s, &models[0]).text == "first half " && target(s, &models[2]).status.finished()).await;
    assert!(rig.harness.cancel_comparison(&id, None));
    let state = rig.finished(&id).await;
    assert_eq!(target(&state, &models[0]).status, TargetStatus::Cancelled);
    assert_eq!(target(&state, &models[1]).status, TargetStatus::Cancelled);
    assert_eq!(target(&state, &models[2]).status, TargetStatus::Done, "an answer that already arrived is kept");
    for model in &models[..2] {
        let steps = rig.ledger.steps(model);
        assert!(matches!(steps.last(), Some(Step::Finish { complete: false, .. })), "{steps:?}");
        assert!(!steps.iter().any(|s| matches!(s, Step::Release(_))), "{steps:?}");
    }
    assert!(state.finished_at.is_some());
}

#[tokio::test]
async fn 排队中的一路被取消_根本没发出_预留释放() {
    // 同时只允许 1 个模型请求：第二路在排队
    let rig = rig_with(1, 30);
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "slow"), m("cloud-a", "steady")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    let state = rig.until(&id, |s| target(s, &models[0]).text == "first half ").await;
    assert_eq!(target(&state, &models[1]).status, TargetStatus::Queued);
    // 排队的时候预算已经预留了
    assert!(matches!(rig.ledger.steps(&models[1]).as_slice(), [Step::Begin(_)]));

    assert!(rig.harness.cancel_comparison(&id, Some(1)));
    rig.until(&id, |s| target(s, &models[1]).status == TargetStatus::Cancelled).await;
    assert!(
        matches!(rig.ledger.steps(&models[1]).as_slice(), [Step::Begin(_), Step::Release(reason)] if reason == "cancelled"),
        "{:?}",
        rig.ledger.steps(&models[1])
    );
    assert!(rig.seen("steady").is_empty(), "a request that never left is not sent");

    rig.fake.gate.notify_one();
    let state = rig.finished(&id).await;
    let slow = target(&state, &models[0]);
    assert_eq!((slow.status, slow.text.as_str()), (TargetStatus::Done, "first half second half"));
}

#[tokio::test]
async fn 并发名额有限时排队的一路等到名额再发() {
    let rig = rig_with(1, 30);
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "slow"), m("cloud-a", "steady")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    rig.until(&id, |s| target(s, &models[0]).text == "first half ").await;
    // 两路都预留了，但只有拿到名额的那一路发出了请求
    let order = rig.ledger.order();
    assert_eq!(order.iter().filter(|s| matches!(s, Step::Begin(_))).count(), 2);
    assert_eq!(order.iter().filter(|s| **s == Step::Dispatched).count(), 1);
    assert!(rig.seen("steady").is_empty());

    rig.fake.gate.notify_one();
    let state = rig.finished(&id).await;
    assert!(state.targets.iter().all(|t| t.status == TargetStatus::Done));
    assert_eq!(rig.seen("steady").len(), 1);
}

// ---- 不碰原会话 ----

#[tokio::test]
async fn 比较不写进原会话_界面只收到比较自己的事件() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let before =
        (session.events().len(), session.messages(), session.meta().reserved_tokens, session.meta().model_recipient);
    let rx = rig.harness.subscribe();
    let models = [m("cloud-a", "steady"), m("cloud-a", "other")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    rig.finished(&id).await;

    let after =
        (session.events().len(), session.messages(), session.meta().reserved_tokens, session.meta().model_recipient);
    assert_eq!(before, after, "the session's transcript, context and bookkeeping are untouched");
    let mut changed = 0;
    while let Ok(event) = rx.try_recv() {
        match event {
            HarnessEvent::ComparisonChanged { id: changed_id } => {
                assert_eq!(changed_id, id);
                changed += 1;
            }
            other => panic!("a comparison must not emit {other:?}"),
        }
    }
    assert!(changed >= 3, "the view is told about progress: {changed}");
    // 比较的回答没有进入主上下文
    let context = session.messages().iter().map(Message::text).collect::<Vec<_>>().join("\n");
    assert!(!context.contains("answer-by-steady") && !context.contains("answer-by-other"));
    assert!(session.meta().usage == Usage::default(), "the candidates' tokens are not added to the session's usage");
}

#[tokio::test]
async fn 记录存进存储_退出时没做完的显示成已取消() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let models = [m("cloud-a", "steady"), m("cloud-a", "other")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    let state = rig.finished(&id).await;
    assert_eq!(rig.store.saved.lock().get(&id), Some(&state), "the saved record is the final state");
    // 结束之后不再占内存，仍然读得到
    let listed = rig.harness.comparisons_for(&session.id);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0], state);
    assert_eq!(rig.harness.comparison(&id), Some(state.clone()));
    assert!(!rig.harness.cancel_comparison(&id, None), "a finished comparison has nothing left to cancel");

    // 应用退出时留下的半截记录：这个进程里没有在跑它，不能一直显示「生成中」
    let mut orphan = state.clone();
    orphan.id = "orphan".into();
    orphan.created_at += 1;
    orphan.finished_at = None;
    orphan.targets[0].status = TargetStatus::Running;
    orphan.targets[0].text = "half".into();
    orphan.targets[1].status = TargetStatus::Queued;
    rig.store.save(&orphan).unwrap();
    let loaded = rig.harness.comparison("orphan").unwrap();
    assert!(loaded.targets.iter().all(|t| t.status == TargetStatus::Cancelled && t.failure.is_some()));
    assert_eq!(loaded.targets[0].text, "half", "what had arrived stays");
    let listed = rig.harness.comparisons_for(&session.id);
    assert_eq!(listed.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["orphan", id.as_str()], "newest first");
    assert!(rig.harness.comparisons_for("someone-else").is_empty());
    assert!(rig.harness.comparison("missing").is_none());
}

#[tokio::test]
async fn 同一个问题可以比较多次_每次独立记录() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let draft = rig.draft(&session, talk.second, &[m("cloud-a", "steady"), m("cloud-a", "other")]);
    let first = rig.start(&draft);
    rig.finished(&first).await;
    tokio::time::sleep(Duration::from_millis(3)).await;
    let second = rig.start(&draft);
    rig.finished(&second).await;
    assert_ne!(first, second);
    let listed = rig.harness.comparisons_for(&session.id);
    assert_eq!(listed.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [second.clone(), first.clone()]);
    assert_eq!(listed[0].digest, listed[1].digest, "the same input gives the same summary");
    let ids: Vec<_> = rig.ledger.plans.lock().iter().map(|p| p.record.comparison_id.clone().unwrap()).collect();
    assert_eq!(ids.iter().filter(|id| **id == first).count(), 2, "each run's requests share its own comparison id");
    assert_eq!(ids.iter().filter(|id| **id == second).count(), 2);
}

#[tokio::test]
async fn 会话的比较列表_新的在前_进行中的显示它此刻的样子() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    // 先开始一次停在半路的，再开始并做完另一次：进行中的那次开始得更早，所以排在后面
    let models = [m("cloud-a", "steady"), m("cloud-a", "slow")];
    let running = rig.start(&rig.draft(&session, talk.first, &models));
    rig.until(&running, |s| target(s, &models[1]).text == "first half ").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let done = rig.start(&rig.draft(&session, talk.second, &[m("cloud-a", "steady"), m("cloud-a", "other")]));
    rig.finished(&done).await;

    let listed = rig.harness.comparisons_for(&session.id);
    assert_eq!(listed.iter().map(|s| s.id.clone()).collect::<Vec<_>>(), [done.clone(), running.clone()]);
    let live = &listed[1];
    assert!(!live.finished());
    let slow = target(live, &models[1]);
    assert_eq!(
        slow.status,
        TargetStatus::Running,
        "an unfinished comparison is shown as it is now, not as a stale record"
    );
    assert_eq!(slow.text, "first half ");

    rig.harness.cancel_comparison(&running, None);
    rig.finished(&running).await;
}

#[tokio::test]
async fn 账本给的提示记在比较里() {
    let rig = rig();
    rig.ledger.notices.lock().push("80% of the monthly budget is used".into());
    let session = rig.session();
    let talk = rig.talk(&session);
    let id = rig.start(&rig.draft(&session, talk.second, &[m("cloud-a", "steady"), m("cloud-a", "other")]));
    let state = rig.finished(&id).await;
    assert_eq!(state.notices, vec!["80% of the monthly budget is used".to_owned()], "the same notice is not repeated");
}

#[tokio::test]
async fn 删除会话时停掉进行中的比较并删掉记录() {
    let rig = rig();
    let session = rig.session();
    let talk = rig.talk(&session);
    let done = rig.start(&rig.draft(&session, talk.first, &[m("cloud-a", "steady"), m("cloud-a", "other")]));
    rig.finished(&done).await;
    let models = [m("cloud-a", "steady"), m("cloud-a", "slow")];
    let id = rig.start(&rig.draft(&session, talk.second, &models));
    rig.until(&id, |s| target(s, &models[1]).text == "first half ").await;

    rig.harness.delete_session(&session.id).unwrap();
    // 进行中的那一路被停掉，请求照常结算
    tokio::time::timeout(Duration::from_secs(10), async {
        while !matches!(rig.ledger.steps(&models[1]).last(), Some(Step::Finish { .. })) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the running candidate is stopped and settled");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(rig.store.saved.lock().is_empty(), "no record is left behind: {:?}", rig.store.saved.lock().keys());
    assert_eq!(rig.store.deleted.lock().as_slice(), std::slice::from_ref(&session.id));
    assert!(rig.harness.comparison(&id).is_none() && rig.harness.comparison(&done).is_none());
    assert!(rig.harness.comparisons_for(&session.id).is_empty());
}

// ---- 本地检查 ----

fn finished_target(status: TargetStatus, finish: Option<FinishReason>, text: &str) -> TargetState {
    TargetState {
        model: m("cloud-a", "steady"),
        recipient: String::new(),
        local: false,
        request_id: "r".into(),
        status,
        text: text.into(),
        truncated: false,
        failure: None,
        failure_kind: None,
        finish,
        usage: None,
        started_at: None,
        first_ms: None,
        elapsed_ms: None,
    }
}

#[test]
fn 本地检查只数事实() {
    // 还没结束：不下结论
    assert!(finished_target(TargetStatus::Running, None, "partial").checks().is_empty());
    // 正常结束，代码块配对
    let done = finished_target(TargetStatus::Done, Some(FinishReason::Stop), "intro\n```rust\nfn main() {}\n```\nbye");
    assert_eq!(
        done.checks(),
        vec![Check::Complete, Check::Size { chars: 34, lines: 5 }, Check::Code { blocks: 1, unclosed: false }]
    );
    assert!(done.checks().iter().all(Check::ok));
    // 代码块没闭合
    let open = finished_target(TargetStatus::Done, Some(FinishReason::Stop), "```\nfn main() {");
    assert!(open.checks().contains(&Check::Code { blocks: 1, unclosed: true }));
    assert!(open.checks().iter().any(|c| !c.ok()));
    // 达到输出上限
    let cut = finished_target(TargetStatus::Done, Some(FinishReason::Length), "long");
    assert_eq!(cut.checks()[0], Check::Incomplete { reason: Some(FinishReason::Length), truncated: false });
    assert!(!cut.checks()[0].ok());
    // 太长被截掉
    let mut long = finished_target(TargetStatus::Done, Some(FinishReason::Stop), "long");
    long.truncated = true;
    assert_eq!(long.checks()[0], Check::Incomplete { reason: Some(FinishReason::Stop), truncated: true });
    // 失败、取消：保留已经收到的，不算「正常结束」
    let failed = finished_target(TargetStatus::Failed, None, "partial");
    assert_eq!(failed.checks()[0], Check::Incomplete { reason: None, truncated: false });
    let cancelled = finished_target(TargetStatus::Cancelled, Some(FinishReason::Stop), "partial");
    assert_eq!(cancelled.checks()[0], Check::Incomplete { reason: None, truncated: false });
    // 一个字也没有
    assert_eq!(finished_target(TargetStatus::Done, Some(FinishReason::Stop), "  \n ").checks(), vec![Check::Empty]);
    assert!(finished_target(TargetStatus::Failed, None, "").checks().is_empty());
}

#[test]
fn 每秒生成速度在数据不足时不给() {
    let mut target = finished_target(TargetStatus::Done, Some(FinishReason::Stop), "x");
    assert_eq!(target.tokens_per_second(), None);
    target.usage = Some(Usage { output_tokens: 200, ..Usage::default() });
    target.first_ms = Some(500);
    target.elapsed_ms = Some(2_500);
    let speed = target.tokens_per_second().expect("enough data");
    assert!((speed - 100.0).abs() < 1.0, "{speed}");
}
