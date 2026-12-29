//! 按任务路由模型（方案 P07）：确定性的选择、缺什么条件、本机限定绝不转云、接收方确认、
//! 记录可追溯、换模型时清掉别家的私有数据、失败后换一家重试要先确认。
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use djg_core::billing::{Grant, LedgerError, Quote, RequestLedger, RequestPlan, RequestReceipt};
use djg_core::schedule::RunStatus;
use djg_core::store::{MemoryStore, SessionStore};
use djg_core::transcript::{Item, Transcript};
use djg_core::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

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

struct Providers(Mutex<Vec<ProviderConfig>>);

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        self.0.lock().clone()
    }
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
                model("max", 100_000, true, true),
                model("flaky", 100_000, true, true),
                model("picky", 100_000, true, true),
                model("small", 100_000, false, true),
                model("plain", 100_000, true, false),
                model("tool-a", 100_000, true, true),
            ],
        ),
        provider("cloud-b", "fake", "https://b.example/v1", false, true, vec![model("steady", 1_000_000, true, true)]),
        provider("home", "fake", "http://localhost:11434/v1", true, false, vec![model("llama", 100_000, false, true)]),
        provider("nokey", "fake", "https://n.example/v1", false, false, vec![model("m", 100_000, true, true)]),
        provider("odd", "unheard-of", "https://o.example/v1", false, true, vec![model("m", 100_000, true, true)]),
    ]
}

/// 每个模型都会给出思考内容和私有数据；`flaky` 一直报服务端错误，`picky` 一直说请求有问题，`hang` 一直不返回，
/// 名字带 `tool` 的先调一次工具。
#[derive(Default)]
struct Fake {
    seen: Mutex<Vec<Seen>>,
}

#[derive(Clone)]
struct Seen {
    model: String,
    messages: Vec<Message>,
    /// 请求里带的工具定义的名字。
    tools: Vec<String>,
    system: String,
}

#[async_trait]
impl LlmAdapter for Fake {
    fn protocol(&self) -> &str {
        "fake"
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        self.seen.lock().push(Seen {
            model: request.model.clone(),
            messages: request.messages.clone(),
            tools: request.tools.iter().map(|tool| tool.name.clone()).collect(),
            system: request.system.clone(),
        });
        if request.model == "flaky" {
            return Err(LlmError::Server { status: 503, message: "down".into() });
        }
        if request.model == "picky" {
            return Err(LlmError::BadRequest { status: 400, message: "no".into() });
        }
        if request.model == "hang" {
            std::future::pending::<()>().await;
        }
        let data = json!({"protocol": "fake", "model": request.model, "signature": "sig"});
        let call_tool = request.model.starts_with("tool") && !request.messages.iter().any(|m| m.role == Role::Tool);
        let mut chunks =
            vec![StreamChunk::Reasoning(format!("thinking-by-{}", request.model)), StreamChunk::ProviderData(data)];
        if call_tool {
            chunks.push(StreamChunk::ToolCallDelta {
                index: 0,
                id: Some("call-1".into()),
                name: Some("sample".into()),
                arguments: json!({"path": "sample"}).to_string(),
            });
            chunks.push(StreamChunk::Finish(FinishReason::ToolCalls));
        } else {
            chunks.push(StreamChunk::Text(format!("answer-by-{}", request.model)));
            chunks.push(StreamChunk::Finish(FinishReason::Stop));
        }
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
        json!({"required": ["path"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("contents")
    }
}

/// 定义长得离谱的工具：让「工具定义占多少上下文」看得出来。
struct Bulky;

#[async_trait]
impl Tool for Bulky {
    fn name(&self) -> &str {
        "bulky"
    }
    fn description(&self) -> String {
        "x".repeat(400_000)
    }
    fn parameters(&self) -> Value {
        json!({})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("contents")
    }
}

/// 系统提示里只写一句话：这一轮对模型可见的工具有哪些。
struct ToolNames;

impl PromptSection for ToolNames {
    fn id(&self) -> &str {
        "tool-names"
    }
    fn order(&self) -> i32 {
        0
    }
    fn render(&self, cx: &PromptContext<'_>) -> Option<String> {
        Some(format!("tools: {}", cx.tools.join(",")))
    }
}

/// 只记账不收费的账本：`refuse` 里写了某个模型就让估价拒绝它；`begins` 数真正登记了几次。
#[derive(Default)]
struct Ledger {
    refuse: Mutex<HashMap<String, String>>,
    quotes: Mutex<Vec<(String, u64, bool)>>,
    begins: AtomicUsize,
}

struct Receipt;

impl RequestReceipt for Receipt {
    fn dispatched(&self) -> Result<(), String> {
        Ok(())
    }
    fn release(&self, _: &str) {}
    fn finish(&self, _: Option<Usage>, _: bool) {}
}

impl RequestLedger for Ledger {
    fn begin(&self, _: RequestPlan) -> Result<Grant, LedgerError> {
        self.begins.fetch_add(1, Ordering::SeqCst);
        Ok(Grant { receipt: Box::new(Receipt), max_output: None, notices: Vec::new() })
    }

    fn quote(&self, plan: &RequestPlan) -> Quote {
        let label = plan.record.model.label();
        self.quotes.lock().push((label.clone(), plan.estimated_input, plan.has_images));
        Quote { refused: self.refuse.lock().get(&label).cloned(), ..Quote::default() }
    }
}

#[derive(Default)]
struct Prefs {
    by_dir: Mutex<HashMap<PathBuf, ModelPreference>>,
    broken: Mutex<Option<String>>,
}

impl ProjectModels for Prefs {
    fn preference(&self, workspace: &Path) -> Result<Option<ModelPreference>, String> {
        if let Some(reason) = self.broken.lock().clone() {
            return Err(reason);
        }
        Ok(self.by_dir.lock().get(workspace).cloned())
    }
}

struct Rig {
    harness: Harness,
    providers: Arc<Providers>,
    routing: Arc<Mutex<RoutingConfig>>,
    fake: Arc<Fake>,
    ledger: Arc<Ledger>,
    prefs: Arc<Prefs>,
    store: Arc<MemoryStore>,
    dir: PathBuf,
}

fn rule(kind: TaskKind, effort: Option<ReasoningEffort>, models: &[(&str, &str)]) -> RouteRule {
    RouteRule {
        kind,
        reasoning_effort: effort,
        models: models.iter().map(|(provider, id)| ModelRef::new(*provider, *id)).collect(),
    }
}

fn rig(rules: Vec<RouteRule>) -> Rig {
    rig_with(rules, Vec::new())
}

/// `extra` 是除了 `sample` 之外再注册的工具。
fn rig_with(rules: Vec<RouteRule>, extra: Vec<Arc<dyn Tool>>) -> Rig {
    let providers = Arc::new(Providers(Mutex::new(standard())));
    let routing = Arc::new(Mutex::new(RoutingConfig { enabled: true, revision: 7, rules }));
    let fake = Arc::new(Fake::default());
    let ledger = Arc::new(Ledger::default());
    let prefs = Arc::new(Prefs::default());
    let store = Arc::new(MemoryStore::default());
    let settings = routing.clone();
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(store.clone())
        .providers(providers.clone())
        .project_models(prefs.clone())
        .ledger(ledger.clone())
        .settings(move || RuntimeSettings {
            default_model: Some(ModelRef::new("cloud-a", "max")),
            auto_title: false,
            max_retries: 0,
            first_response_timeout_secs: 5,
            routing: settings.lock().clone(),
            ..Default::default()
        });
    builder.adapter(fake.clone()).tool(Arc::new(Sample)).section(Arc::new(ToolNames));
    for tool in extra {
        builder.tool(tool);
    }
    Rig {
        harness: builder.build(),
        providers,
        routing,
        fake,
        ledger,
        prefs,
        store,
        dir: std::env::temp_dir().join(format!("djg-p07-{}", new_id())),
    }
}

impl Rig {
    fn session(&self) -> Arc<Session> {
        std::fs::create_dir_all(&self.dir).unwrap();
        self.harness.new_session(self.dir.clone()).unwrap()
    }

    async fn say(&self, session: &Arc<Session>, text: &str) {
        self.harness.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
        tokio::time::timeout(Duration::from_secs(5), self.harness.agent(session).wait_idle()).await.unwrap();
    }

    fn plan(&self, kind: TaskKind, session: Option<&Session>, input: &[Part]) -> Result<Outcome, RouteError> {
        let id = session.map(|s| s.id.as_str());
        self.harness.plan_route(&RouteQuery { kind, workspace: &self.dir, session: id, input })
    }

    fn prefer(&self, provider: &str, model: &str) {
        let model = ModelRef::new(provider, model);
        let recipient = self.harness.recipient_for(Some(&model), None).unwrap();
        let preference = ModelPreference { model, reasoning_effort: None, context_limit: None, recipient };
        self.prefs.by_dir.lock().insert(self.dir.clone(), preference);
    }

    /// 发给某个模型的请求（按发出的先后）。
    fn requests_to(&self, model: &str) -> Vec<Seen> {
        self.fake.seen.lock().iter().filter(|seen| seen.model == model).cloned().collect()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn chosen(outcome: Result<Outcome, RouteError>) -> Choice {
    match outcome {
        Ok(Outcome::Chosen(choice)) => *choice,
        other => panic!("expected a chosen model: {other:?}"),
    }
}

fn blocked(outcome: Result<Outcome, RouteError>) -> Blocked {
    match outcome {
        Ok(Outcome::Blocked(blocked)) => blocked,
        other => panic!("expected no usable candidate: {other:?}"),
    }
}

fn text_input(text: &str) -> Vec<Part> {
    vec![Part::text(text)]
}

#[tokio::test]
async fn 同样的规则和输入永远选出同一个模型() {
    let rig = rig(vec![rule(
        TaskKind::Plan,
        Some(ReasoningEffort::Max),
        &[("nokey", "m"), ("cloud-b", "steady"), ("cloud-a", "max")],
    )]);
    let session = rig.session();
    let input = text_input("plan it");
    let first = rig.plan(TaskKind::Plan, Some(&session), &input).unwrap();
    for _ in 0..10 {
        assert_eq!(rig.plan(TaskKind::Plan, Some(&session), &input).unwrap(), first);
    }
    let choice = chosen(Ok(first));
    assert_eq!(choice.model, ModelRef::new("cloud-b", "steady"));
    assert_eq!((choice.index, choice.revision), (1, 7));
    assert_eq!(choice.reasoning_effort, Some(ReasoningEffort::Max));
    assert_eq!(choice.skipped.len(), 1);

    // 服务商清单换个排列：结果不变
    rig.providers.0.lock().reverse();
    assert_eq!(chosen(rig.plan(TaskKind::Plan, Some(&session), &input)), choice);
    // 新对话（还没有会话）也一样
    let fresh = chosen(rig.plan(TaskKind::Plan, None, &input));
    assert_eq!(fresh.model, choice.model);
    // 路由本身只是估算：没有登记过任何一次请求，也没有真的发出任何东西
    assert_eq!(rig.ledger.begins.load(Ordering::SeqCst), 0);
    assert!(rig.fake.seen.lock().is_empty());
}

#[tokio::test]
async fn 总开关关着或没有规则时不动原来的模型() {
    let rig = rig(vec![rule(TaskKind::Plan, None, &[("cloud-b", "steady")])]);
    let session = rig.session();
    let input = text_input("hi");
    assert!(matches!(rig.plan(TaskKind::Review, Some(&session), &input), Ok(Outcome::Unrouted(Unrouted::NoRule))));
    rig.routing.lock().enabled = false;
    assert!(matches!(rig.plan(TaskKind::Plan, Some(&session), &input), Ok(Outcome::Unrouted(Unrouted::Off))));
    assert_eq!(session.meta().model, Some(ModelRef::new("cloud-a", "max")));
}

#[tokio::test]
async fn 候选缺什么条件都写清楚() {
    let rig = rig(vec![
        rule(
            TaskKind::Edit,
            None,
            &[("nokey", "m"), ("odd", "m"), ("cloud-a", "plain"), ("gone", "x"), ("cloud-a", "max")],
        ),
        rule(TaskKind::Review, None, &[("cloud-a", "small"), ("cloud-a", "max")]),
        rule(TaskKind::Plan, None, &[("cloud-a", "max"), ("cloud-b", "steady")]),
    ]);
    let session = rig.session();
    let codes = |found: &Blocked| -> Vec<Vec<&'static str>> {
        found.rejected.iter().map(|r| r.missing.iter().map(Missing::code).collect()).collect()
    };

    // 没有密钥、没有这个协议的适配器、不支持工具、服务商不存在、账本拒绝：每个候选缺的都不一样
    rig.ledger.refuse.lock().insert("cloud-a/max".into(), "budget used up this month".into());
    let found = blocked(rig.plan(TaskKind::Edit, Some(&session), &text_input("change it")));
    assert_eq!(codes(&found), [vec!["key"], vec!["protocol"], vec!["tools"], vec!["gone"], vec!["price"]]);
    assert_eq!(found.rejected[1].missing, [Missing::Protocol("unheard-of".into())]);
    assert_eq!(found.rejected[4].missing, [Missing::Price("budget used up this month".into())]);
    assert_eq!(found.revision, 7);
    // 给用户看的一句话把每个候选都列出来，不只列第一个
    let text = found.text();
    for rejected in &found.rejected {
        assert!(text.contains(&rejected.model.label()), "{} is missing from: {text}", rejected.model.label());
    }
    rig.ledger.refuse.lock().clear();

    // 这一轮带了图片：不支持图片的候选被跳过，选下一个
    let image = vec![
        Part::text("look at this"),
        Part::Image { media_type: "image/png".into(), data: "AAAA".into(), name: None },
    ];
    let choice = chosen(rig.plan(TaskKind::Review, Some(&session), &image));
    assert_eq!(choice.model, ModelRef::new("cloud-a", "max"));
    assert_eq!(choice.skipped[0].missing, [Missing::Images]);
    assert!(rig.ledger.quotes.lock().iter().any(|(label, _, has_images)| label == "cloud-a/max" && *has_images));
    // 没带图片就不要求
    assert_eq!(chosen(rig.plan(TaskKind::Review, Some(&session), &text_input("take a look"))).model.model, "small");

    // 上下文太大：窗口只有 10 万的放不下，选窗口 100 万的；估算算上了这一轮的输入
    let huge = text_input(&"x".repeat(500_000));
    let choice = chosen(rig.plan(TaskKind::Plan, Some(&session), &huge));
    assert_eq!(choice.model, ModelRef::new("cloud-b", "steady"));
    let Missing::Context { need, budget } = choice.skipped[0].missing[0].clone() else { panic!("{choice:?}") };
    assert!(need > 120_000 && budget < 100_000, "need={need} budget={budget}");
    assert!(rig.ledger.quotes.lock().iter().any(|(label, input, _)| label == "cloud-b/steady" && *input == need));
}

#[tokio::test]
async fn 本机限定的项目和会话绝不路由到云端() {
    let rig = rig(vec![
        rule(TaskKind::Plan, None, &[("cloud-a", "max"), ("home", "llama")]),
        rule(TaskKind::Review, None, &[("cloud-a", "max"), ("cloud-b", "steady")]),
    ]);
    let input = text_input("plan it");

    // 项目选定了本机模型：云端候选被跳过；规则里只有云端候选就宁可没有结果
    rig.prefer("home", "llama");
    let choice = chosen(rig.plan(TaskKind::Plan, None, &input));
    assert_eq!((choice.model.clone(), choice.local), (ModelRef::new("home", "llama"), true));
    assert_eq!(choice.skipped[0].missing, [Missing::LocalOnly]);
    let found = blocked(rig.plan(TaskKind::Review, None, &input));
    assert!(found.rejected.iter().all(|r| r.missing == [Missing::LocalOnly]), "{found:?}");
    // 已经开出来的会话也一样：它的历史只发给了本机
    let local = rig.session();
    assert_eq!(local.meta().model, Some(ModelRef::new("home", "llama")));
    rig.say(&local, "hello").await;
    assert_eq!(rig.requests_to("llama").len(), 1);
    // 项目偏好后来没了，会话的历史仍然只发给过本机：继续限定在本机
    rig.prefs.by_dir.lock().clear();
    assert_eq!(chosen(rig.plan(TaskKind::Plan, Some(&local), &input)).model, ModelRef::new("home", "llama"));
    assert!(
        blocked(rig.plan(TaskKind::Review, Some(&local), &input))
            .rejected
            .iter()
            .all(|r| r.missing == [Missing::LocalOnly])
    );
    // 按云端发过历史的会话没有这个限制，新对话（什么都没发过）也没有
    let cloud = rig.session();
    rig.harness
        .update_session(&cloud.id, SessionPatch { model: Some(ModelRef::new("cloud-a", "max")), ..Default::default() })
        .unwrap();
    rig.say(&cloud, "hello").await;
    assert_eq!(chosen(rig.plan(TaskKind::Review, Some(&cloud), &input)).model, ModelRef::new("cloud-a", "max"));
    assert_eq!(chosen(rig.plan(TaskKind::Review, None, &input)).model, ModelRef::new("cloud-a", "max"));
}

#[tokio::test]
async fn 接收方变了的会话要先确认才能应用路由() {
    let rig = rig(vec![rule(TaskKind::Review, Some(ReasoningEffort::Low), &[("cloud-b", "steady")])]);
    let session = rig.session();
    rig.say(&session, "chat a little first").await;
    let choice = chosen(rig.plan(TaskKind::Review, Some(&session), &text_input("review")));
    assert!(choice.recipient_changes, "a different provider is a different recipient");

    // 没确认：不能应用，会话原样
    let before = session.meta();
    assert!(rig.harness.apply_route(&session.id, &choice).is_err());
    assert_eq!(session.meta().model, before.model);
    assert!(session.events().iter().all(|e| !matches!(&e.kind, EventKind::SettingsChanged { route: Some(_), .. })));

    // 用户确认之后才行
    rig.harness.confirm_model_recipient(&session.id, &choice.model).unwrap();
    rig.harness.apply_route(&session.id, &choice).unwrap();
    let meta = session.meta();
    assert_eq!(meta.model, Some(ModelRef::new("cloud-b", "steady")));
    assert_eq!(meta.reasoning_effort, ReasoningEffort::Low);

    // 新对话（还没发过东西）不需要确认
    let fresh = rig.session();
    let again = chosen(rig.plan(TaskKind::Review, Some(&fresh), &text_input("review")));
    rig.harness.apply_route(&fresh.id, &again).unwrap();
    assert_eq!(fresh.meta().model, Some(ModelRef::new("cloud-b", "steady")));
}

#[tokio::test]
async fn 应用路由会留下带规则版本的记录并在转录里留一条提示() {
    let rig = rig(vec![rule(TaskKind::Review, None, &[("nokey", "m"), ("cloud-b", "steady")])]);
    let session = rig.session();
    let choice = chosen(rig.plan(TaskKind::Review, Some(&session), &text_input("review")));
    rig.harness.apply_route(&session.id, &choice).unwrap();

    let trace = session
        .events()
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::SettingsChanged { route: Some(trace), .. } => Some(trace.clone()),
            _ => None,
        })
        .expect("a route record");
    assert_eq!((trace.kind, trace.revision, trace.index), (TaskKind::Review, 7, 1));
    assert_eq!(trace.model, ModelRef::new("cloud-b", "steady"));
    assert_eq!(trace.skipped.len(), 1);
    assert_eq!(
        (trace.skipped[0].model.clone(), trace.skipped[0].missing.clone()),
        (ModelRef::new("nokey", "m"), vec!["key".to_string()])
    );

    // 存储里有这条记录；落盘（JSON）再读回来原样还在，没有这个字段的老记录也读得出来
    let stored = rig.store.load(&session.id).unwrap().unwrap().1;
    let event = stored
        .iter()
        .find(|e| matches!(&e.kind, EventKind::SettingsChanged { route: Some(_), .. }))
        .expect("the record is stored");
    let line = serde_json::to_string(event).unwrap();
    let read: SessionEvent = serde_json::from_str(&line).unwrap();
    assert!(matches!(&read.kind, EventKind::SettingsChanged { route: Some(t), .. } if *t == trace));
    let old = r#"{"seq":3,"ts":"2026-01-01T00:00:00Z","type":"settings_changed","model":{"provider":"a","model":"b"}}"#;
    let old: SessionEvent = serde_json::from_str(old).unwrap();
    assert!(matches!(old.kind, EventKind::SettingsChanged { route: None, model: Some(_), .. }));
    let manual = serde_json::to_string(&SessionEvent {
        seq: 4,
        ts: chrono::Utc::now(),
        run_id: None,
        kind: EventKind::SettingsChanged {
            model: None,
            reasoning_effort: None,
            permission_mode: None,
            sandbox_mode: None,
            tool_mode: None,
            route: None,
        },
    })
    .unwrap();
    assert!(!manual.contains("route"), "a manual switch writes nothing new: {manual}");

    // 转录里是一条提示；手动换模型不留这样的提示
    let id = session.id.clone();
    let transcript = Transcript::from_events(&session.events());
    assert_eq!(transcript.items.iter().filter(|item| matches!(item, Item::Notice { .. })).count(), 1);
    rig.harness
        .update_session(&id, SessionPatch { model: Some(ModelRef::new("cloud-a", "small")), ..Default::default() })
        .unwrap();
    let transcript = Transcript::from_events(&session.events());
    assert_eq!(transcript.items.iter().filter(|item| matches!(item, Item::Notice { .. })).count(), 1);
}

#[tokio::test]
async fn 换模型之后别家的思考内容和私有数据不带过去且工具调用配对不变() {
    let rig = rig(vec![rule(TaskKind::Review, None, &[("cloud-b", "steady")])]);
    let session = rig.session();
    let tool_a = ModelRef::new("cloud-a", "tool-a");
    rig.harness
        .update_session(&session.id, SessionPatch { model: Some(tool_a.clone()), ..Default::default() })
        .unwrap();
    // 在 tool-a 上跑一轮：它先调一次工具，再回答；每一步都带着自己的思考内容和私有数据
    rig.say(&session, "read it").await;
    let first = rig.requests_to("tool-a");
    assert_eq!(first.len(), 2, "one step for the tool call, one for the answer");
    let own = first[1].messages.iter().find(|m| m.role == Role::Assistant).expect("the step before");
    assert_eq!(own.reasoning.as_deref(), Some("thinking-by-tool-a"), "a model gets back its own reasoning");
    assert!(own.provider_data.is_some(), "and its own private data");
    assert!(
        session
            .events()
            .iter()
            .any(|e| matches!(&e.kind, EventKind::AssistantMessage { model: Some(m), .. } if *m == tool_a)),
        "every assistant step records which model wrote it"
    );

    // 路由到另一家：用户先确认接收方，然后发一轮
    let choice = chosen(rig.plan(TaskKind::Review, Some(&session), &text_input("review")));
    rig.harness.confirm_model_recipient(&session.id, &choice.model).unwrap();
    rig.harness.apply_route(&session.id, &choice).unwrap();
    rig.say(&session, "review it").await;
    let steady = rig.requests_to("steady");
    assert_eq!(steady.len(), 1);
    let messages = &steady[0].messages;
    let assistants: Vec<_> = messages.iter().filter(|m| m.role == Role::Assistant).collect();
    assert_eq!(assistants.len(), 2, "the history itself is kept");
    assert!(assistants.iter().all(|m| m.reasoning.is_none() && m.provider_data.is_none()), "nothing foreign is sent");
    // 工具调用和结果仍然成对、顺序不变
    let call = assistants.iter().find(|m| !m.tool_calls.is_empty()).expect("the tool call is kept");
    assert_eq!(call.tool_calls[0].id, "call-1");
    let call_at = messages.iter().position(|m| std::ptr::eq(m, *call)).unwrap();
    assert_eq!(messages[call_at + 1].role, Role::Tool);
    assert_eq!(messages[call_at + 1].tool_call_id.as_deref(), Some("call-1"));

    // 事件日志里原来的内容不动：以后切回 tool-a，它自己写下的还在
    let events = session.events();
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::AssistantMessage { reasoning: Some(r), provider_data: Some(_), model: Some(m), .. }
            if r == "thinking-by-tool-a" && *m == tool_a
    )));
    rig.harness.confirm_model_recipient(&session.id, &tool_a).unwrap();
    rig.harness
        .update_session(&session.id, SessionPatch { model: Some(tool_a.clone()), ..Default::default() })
        .unwrap();
    rig.say(&session, "come back").await;
    let back = rig.requests_to("tool-a");
    let last = &back.last().unwrap().messages;
    let own: Vec<_> = last.iter().filter(|m| m.role == Role::Assistant && m.reasoning.is_some()).collect();
    assert!(!own.is_empty(), "its own reasoning comes back");
    assert!(own.iter().all(|m| m.reasoning.as_deref() == Some("thinking-by-tool-a")), "and only its own");
}

#[tokio::test]
async fn 助手忙着时不路由也不换模型子任务也不参与() {
    let rig = rig(vec![
        rule(TaskKind::Plan, None, &[("cloud-b", "steady")]),
        // 和会话现在用的是同一家服务商：不用确认接收方，应用不了就只可能是因为忙着
        rule(TaskKind::Review, None, &[("cloud-a", "small")]),
    ]);
    let session = rig.session();
    rig.harness
        .update_session(
            &session.id,
            SessionPatch { model: Some(ModelRef::new("cloud-a", "hang")), ..Default::default() },
        )
        .unwrap();
    let input = text_input("plan");
    let choice = chosen(rig.plan(TaskKind::Plan, Some(&session), &input));
    let same_provider = chosen(rig.plan(TaskKind::Review, Some(&session), &input));
    assert!(!same_provider.recipient_changes);
    rig.harness.send_message(&session.id, vec![Part::text("begin")], SendMode::Queue).unwrap();
    for _ in 0..100 {
        if rig.harness.agent_status(&session.id).is_busy() && !rig.requests_to("hang").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(rig.harness.agent_status(&session.id).is_busy());
    assert_eq!(rig.plan(TaskKind::Plan, Some(&session), &input), Err(RouteError::Busy));
    assert!(rig.harness.apply_route(&session.id, &choice).is_err());
    let refused = rig.harness.apply_route(&session.id, &same_provider).unwrap_err();
    assert_eq!(refused.to_string(), RouteError::Busy.to_string());
    assert_eq!(session.meta().model, Some(ModelRef::new("cloud-a", "hang")), "nothing changed under a running turn");

    // 停下之后又可以了
    rig.harness.interrupt(&session.id);
    tokio::time::timeout(Duration::from_secs(5), rig.harness.agent(&session).wait_idle()).await.unwrap();
    assert!(rig.plan(TaskKind::Plan, Some(&session), &input).is_ok());

    // 子任务有自己的模型偏好，不参与路由
    let child = rig
        .harness
        .create_child_session(&session.meta(), "call", "child".into(), "general", PermissionMode::Ask)
        .unwrap();
    assert_eq!(rig.plan(TaskKind::Plan, Some(&child), &input), Err(RouteError::Child));
    assert!(rig.harness.apply_route(&child.id, &choice).is_err());
}

#[tokio::test]
async fn 项目偏好读不出来时不路由() {
    let rig = rig(vec![rule(TaskKind::Plan, None, &[("cloud-b", "steady")])]);
    let session = rig.session();
    *rig.prefs.broken.lock() = Some("disk-gone".into());
    // 新对话和已有的会话都一样：偏好读不出来，不能当作没有偏好去选云端模型
    for existing in [None, Some(&*session)] {
        let Err(RouteError::Failed(reason)) = rig.plan(TaskKind::Plan, existing, &text_input("plan")) else {
            panic!("an unreadable preference must stop routing")
        };
        assert!(reason.contains("disk-gone"), "{reason}");
    }
    *rig.prefs.broken.lock() = None;
    assert!(rig.plan(TaskKind::Plan, Some(&session), &text_input("plan")).is_ok());
}

#[tokio::test]
async fn 服务商那边失败后换一家重试要先确认并重新核对候选() {
    let rig = rig(vec![rule(
        TaskKind::Edit,
        None,
        &[("cloud-a", "flaky"), ("cloud-a", "small"), ("cloud-b", "steady"), ("home", "llama")],
    )]);
    let session = rig.session();
    assert!(rig.harness.retry_hint(&session.id).is_none(), "nothing has failed yet");
    let choice = chosen(rig.plan(TaskKind::Edit, Some(&session), &text_input("change it")));
    assert_eq!(choice.model, ModelRef::new("cloud-a", "flaky"));
    rig.harness.apply_route(&session.id, &choice).unwrap();
    rig.say(&session, "change it").await;
    assert_eq!(session.meta().latest_run.as_ref().and_then(|run| run.status), Some(RunStatus::Failed));

    // 失败了，而且是路由选的模型、服务商那边的问题：给出换一家重试的入口
    let hint = rig.harness.retry_hint(&session.id).expect("a retry hint");
    assert_eq!((hint.failure, hint.trace.model.clone()), (FailureKind::Server, ModelRef::new("cloud-a", "flaky")));
    // 候选里同一家服务商的不列（换了模型还是同一家）；其余的此刻过得了关的都列
    let options = rig.harness.retry_options(&session.id).unwrap();
    assert_eq!(options.iter().map(|c| c.model.label()).collect::<Vec<_>>(), ["cloud-b/steady", "home/llama"]);

    // 没确认一律拒绝：失败的请求可能已经计费，换一家会再收一次
    let steady = ModelRef::new("cloud-b", "steady");
    assert!(rig.harness.retry_elsewhere(&session.id, &steady, false).is_err());
    assert_eq!(session.meta().model, Some(ModelRef::new("cloud-a", "flaky")), "refusing changes nothing");
    // 不在候选里的（同一家的、规则之外的）不行，哪怕带了确认
    for outside in [ModelRef::new("cloud-a", "small"), ModelRef::new("cloud-a", "max"), ModelRef::new("nokey", "m")] {
        assert!(rig.harness.retry_elsewhere(&session.id, &outside, true).is_err(), "{outside:?}");
    }
    // 界面上的清单可能过期：服务商被删了，现算一遍就发现不能用了
    rig.providers.0.lock().retain(|p| p.id != "cloud-b");
    assert!(rig.harness.retry_elsewhere(&session.id, &steady, true).is_err());
    rig.providers.0.lock().push(provider(
        "cloud-b",
        "fake",
        "https://b.example/v1",
        false,
        true,
        vec![model("steady", 1_000_000, true, true)],
    ));

    // 确认之后：切到这个候选、记下新的路由记录、发一条「请继续」，这一轮做完
    rig.harness.retry_elsewhere(&session.id, &steady, true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), rig.harness.agent(&session).wait_idle()).await.unwrap();
    assert_eq!(session.meta().model, Some(steady.clone()));
    assert_eq!(session.meta().latest_run.as_ref().and_then(|run| run.status), Some(RunStatus::Done));
    let seen = rig.requests_to("steady");
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].messages.last().map(Message::text), Some(djg_core::routing::retry_text().to_string()));
    let traces: Vec<_> = session
        .events()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::SettingsChanged { route: Some(t), .. } => Some((t.model.label(), t.index)),
            _ => None,
        })
        .collect();
    assert_eq!(traces, [("cloud-a/flaky".to_string(), 0), ("cloud-b/steady".to_string(), 2)]);
    // 成功了就不再提示换一家
    assert!(rig.harness.retry_hint(&session.id).is_none());
}

#[tokio::test]
async fn 手动换过模型或没走过路由的会话不提示换一家重试() {
    let rig = rig(vec![rule(TaskKind::Edit, None, &[("cloud-a", "flaky"), ("cloud-b", "steady")])]);
    // 没走过路由：模型坏了也不是路由的事
    let plain = rig.session();
    rig.harness
        .update_session(
            &plain.id,
            SessionPatch { model: Some(ModelRef::new("cloud-a", "flaky")), ..Default::default() },
        )
        .unwrap();
    rig.say(&plain, "try").await;
    assert_eq!(plain.meta().latest_run.as_ref().and_then(|run| run.status), Some(RunStatus::Failed));
    assert!(rig.harness.retry_hint(&plain.id).is_none());
    assert!(rig.harness.retry_options(&plain.id).is_err());

    // 走过路由、失败了，但用户随后手动换了模型：不再替他回到规则里
    let routed = rig.session();
    let choice = chosen(rig.plan(TaskKind::Edit, Some(&routed), &text_input("edit")));
    rig.harness.apply_route(&routed.id, &choice).unwrap();
    rig.say(&routed, "change it").await;
    assert!(rig.harness.retry_hint(&routed.id).is_some());
    rig.harness
        .update_session(
            &routed.id,
            SessionPatch { model: Some(ModelRef::new("cloud-a", "small")), ..Default::default() },
        )
        .unwrap();
    assert!(rig.harness.retry_hint(&routed.id).is_none());
}

#[tokio::test]
async fn 总开关关着时什么都不查() {
    let rig = rig(vec![rule(TaskKind::Plan, None, &[("cloud-b", "steady")])]);
    rig.routing.lock().enabled = false;
    let session = rig.session();
    // 项目偏好读不出来：开着时会拦下，关着就根本不碰它
    *rig.prefs.broken.lock() = Some("disk-gone".into());
    let outcome = rig.plan(TaskKind::Plan, Some(&session), &text_input("plan"));
    assert!(matches!(outcome, Ok(Outcome::Unrouted(Unrouted::Off))), "{outcome:?}");
    let outcome = rig.plan(TaskKind::Plan, None, &text_input("plan"));
    assert!(matches!(outcome, Ok(Outcome::Unrouted(Unrouted::Off))), "{outcome:?}");
}

#[tokio::test]
async fn 有历史却查不出发给了谁就当作只能发给本机() {
    let rig = rig(vec![rule(TaskKind::Review, None, &[("cloud-b", "steady"), ("home", "llama")])]);
    let fresh = rig.session();
    // 老会话：有历史，却没有记下接收方（早先的版本不记），它用的服务商后来也从设置里删了
    let old = rig.session();
    old.append(EventKind::UserMessage {
        parts: vec![Part::text("an old question")],
        injected: false,
        queued_id: None,
        model: None,
    });
    assert_eq!(old.meta().model_recipient, None);
    rig.providers.0.lock().retain(|p| p.id != "cloud-a");
    let choice = chosen(rig.plan(TaskKind::Review, Some(&old), &text_input("review")));
    assert_eq!(choice.model, ModelRef::new("home", "llama"), "it may have been sent anywhere, so keep it local");
    assert_eq!(choice.skipped[0].model, ModelRef::new("cloud-b", "steady"));
    assert_eq!(choice.skipped[0].missing, [Missing::LocalOnly]);
    // 什么都没发过的会话没有这个顾虑
    let choice = chosen(rig.plan(TaskKind::Review, Some(&fresh), &text_input("review")));
    assert_eq!(choice.model, ModelRef::new("cloud-b", "steady"));
}

#[tokio::test]
async fn 记下的接收方已经认不出来时当作只能发给本机() {
    let rig = rig(vec![rule(TaskKind::Review, None, &[("cloud-b", "steady"), ("home", "llama")])]);
    let session = rig.session();
    rig.say(&session, "hello").await;
    assert!(session.meta().model_recipient.is_some());
    assert_eq!(chosen(rig.plan(TaskKind::Review, Some(&session), &text_input("review"))).model.provider, "cloud-b");

    // 服务商换了地址：记下的接收方对不上任何一个现有的服务商，没法说它是不是本机
    rig.providers.0.lock().iter_mut().find(|p| p.id == "cloud-a").unwrap().base_url = "https://moved.example/v1".into();
    let choice = chosen(rig.plan(TaskKind::Review, Some(&session), &text_input("review")));
    assert_eq!(choice.model, ModelRef::new("home", "llama"));
    assert_eq!(choice.skipped[0].missing, [Missing::LocalOnly]);
}

#[tokio::test]
async fn 历史里带过图片的会话也要选支持图片的模型() {
    let rig = rig(vec![rule(TaskKind::Review, None, &[("cloud-a", "small"), ("cloud-a", "max")])]);
    let session = rig.session();
    session.append(EventKind::UserMessage {
        parts: vec![
            Part::text("what is this?"),
            Part::Image { media_type: "image/png".into(), data: "AAAA".into(), name: None },
        ],
        injected: false,
        queued_id: None,
        model: None,
    });
    // 这一轮只有文字，但历史里有图片：不支持图片的 small 被跳过
    let choice = chosen(rig.plan(TaskKind::Review, Some(&session), &text_input("and now?")));
    assert_eq!(choice.model, ModelRef::new("cloud-a", "max"));
    assert_eq!(choice.skipped[0].missing, [Missing::Images]);
    // 没有图片的会话照旧
    let plain = rig.session();
    assert_eq!(chosen(rig.plan(TaskKind::Review, Some(&plain), &text_input("hi"))).model.model, "small");
}

#[tokio::test]
async fn 上下文估算把系统提示和工具定义也算上() {
    // 一个定义长得离谱的工具：只有把工具定义算进去，10 万窗口的模型才放不下
    let rig =
        rig_with(vec![rule(TaskKind::Plan, None, &[("cloud-a", "max"), ("cloud-b", "steady")])], vec![Arc::new(Bulky)]);
    let session = rig.session();
    let choice = chosen(rig.plan(TaskKind::Plan, Some(&session), &text_input("hi")));
    assert_eq!(choice.model, ModelRef::new("cloud-b", "steady"));
    let Missing::Context { need, budget } = choice.skipped[0].missing[0].clone() else { panic!("{choice:?}") };
    assert!(need > budget && need >= 100_000, "need={need} budget={budget}");
    // 没有这个工具的话，同样的一句话 10 万窗口的模型绰绰有余
    let light = rig_with(vec![rule(TaskKind::Plan, None, &[("cloud-a", "max")])], Vec::new());
    let session = light.session();
    assert_eq!(chosen(light.plan(TaskKind::Plan, Some(&session), &text_input("hi"))).model.model, "max");
}

#[tokio::test]
async fn 请求本身被拒绝的失败不提示换一家重试() {
    let rig = rig(vec![rule(TaskKind::Edit, None, &[("cloud-a", "picky"), ("cloud-b", "steady")])]);
    let session = rig.session();
    let choice = chosen(rig.plan(TaskKind::Edit, Some(&session), &text_input("change it")));
    assert_eq!(choice.model, ModelRef::new("cloud-a", "picky"));
    rig.harness.apply_route(&session.id, &choice).unwrap();
    rig.say(&session, "change it").await;
    let run = session.meta().latest_run.clone().unwrap();
    assert_eq!((run.status, run.failure), (Some(RunStatus::Failed), Some(FailureKind::BadRequest)));
    // 请求本身有问题，换一家也一样：不提示，也没有候选可选
    assert!(rig.harness.retry_hint(&session.id).is_none());
    assert!(rig.harness.retry_options(&session.id).is_err());
}

#[tokio::test]
async fn 标成不支持工具的模型请求里不带工具定义系统提示也不提工具() {
    let rig = rig(vec![rule(TaskKind::Summarize, None, &[("cloud-a", "plain")])]);
    let session = rig.session();
    // 总结不要求工具，不支持工具的 plain 被选中
    let choice = chosen(rig.plan(TaskKind::Summarize, Some(&session), &text_input("summarize")));
    assert_eq!(choice.model, ModelRef::new("cloud-a", "plain"));
    rig.harness.apply_route(&session.id, &choice).unwrap();
    rig.say(&session, "summarize it").await;
    let seen = rig.requests_to("plain");
    assert_eq!(seen.len(), 1);
    assert!(seen[0].tools.is_empty(), "a model without tool support gets no tool definitions: {:?}", seen[0].tools);
    assert_eq!(seen[0].system, "tools:", "and the prompt doesn't mention any");
    assert_eq!(session.meta().latest_run.as_ref().and_then(|run| run.status), Some(RunStatus::Done));
    // 上下文报告也不把根本不会发出去的工具定义算进去
    assert_eq!(rig.harness.context_report(&session).unwrap().tools_tokens, 0);

    // 别的模型照常带
    rig.harness
        .update_session(
            &session.id,
            SessionPatch { model: Some(ModelRef::new("cloud-a", "max")), ..Default::default() },
        )
        .unwrap();
    rig.say(&session, "and again").await;
    let seen = rig.requests_to("max");
    assert_eq!(
        (seen[0].tools.clone(), seen[0].system.clone()),
        (vec!["sample".to_string()], "tools: sample".to_string())
    );
    assert!(rig.harness.context_report(&session).unwrap().tools_tokens > 0);

    // 只有设置里明确标成不支持的才不用工具，没登记的模型和服务商都当作能用
    let uses = |provider: &str, model: &str| rig.harness.model_uses_tools(&ModelRef::new(provider, model));
    assert_eq!(
        (uses("cloud-a", "plain"), uses("cloud-a", "max"), uses("cloud-a", "unlisted"), uses("nowhere", "any")),
        (false, true, true, true)
    );
}

#[tokio::test]
async fn 压缩时发给摘要模型的历史也不带别家模型的思考内容和私有数据() {
    let rig = rig(Vec::new());
    let session = rig.session();
    // 先用 max 聊了很多轮，每一轮它都留下了思考内容和私有数据
    for round in 0..8 {
        rig.say(&session, &format!("round {round} {}", "project notes ".repeat(40))).await;
    }
    assert!(rig.requests_to("max").len() >= 8);
    // 换成同一家的 small 再压缩：摘要请求发给 small，max 留下的东西不能跟着去
    rig.harness
        .update_session(
            &session.id,
            SessionPatch { model: Some(ModelRef::new("cloud-a", "small")), ..Default::default() },
        )
        .unwrap();
    let agent = rig.harness.agent(&session);
    djg_core::compaction::compact(&agent, &CancellationToken::new()).await.unwrap();
    let seen = rig.requests_to("small");
    assert_eq!(seen.len(), 1, "the summary request");
    let history: Vec<_> = seen[0].messages.iter().filter(|m| m.role == Role::Assistant).collect();
    assert!(history.len() >= 2, "some of max's earlier answers are in the summary input");
    assert!(
        history.iter().all(|m| m.reasoning.is_none() && m.provider_data.is_none()),
        "another model's reasoning and private data must not be sent: {history:?}"
    );
}

#[tokio::test]
async fn 默认模型设为路由组且首个成员故障时可自动切换并完整记账() {
    #[derive(Default)]
    struct CountingLedger {
        started: Arc<Mutex<Vec<(String, String)>>>,
        settled: Arc<Mutex<Vec<(String, String, u64)>>>,
    }
    struct Handle {
        provider: String,
        model: String,
        settled: Arc<Mutex<Vec<(String, String, u64)>>>,
    }
    impl RequestReceipt for Handle {
        fn dispatched(&self) -> Result<(), String> {
            Ok(())
        }
        fn finish(&self, usage: Option<Usage>, _aborted: bool) {
            let out = usage.map_or(0, |u| u.output_tokens);
            self.settled.lock().push((self.provider.clone(), self.model.clone(), out));
        }
        fn release(&self, _reason: &str) {}
    }
    impl RequestLedger for CountingLedger {
        fn begin(&self, plan: RequestPlan) -> Result<Grant, LedgerError> {
            let provider = plan.record.model.provider.clone();
            let model = plan.record.model.model.clone();
            self.started.lock().push((provider.clone(), model.clone()));
            Ok(Grant {
                receipt: Box::new(Handle { provider, model, settled: self.settled.clone() }),
                max_output: None,
                notices: Vec::new(),
            })
        }
    }

    let ledger = Arc::new(CountingLedger::default());
    let fake = Arc::new(Fake::default());
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(Arc::new(Providers(Mutex::new(standard()))))
        .ledger(ledger.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new(djg_core::GROUP_PROVIDER, "primary-group")),
            auto_title: false,
            max_retries: 0,
            first_response_timeout_secs: 5,
            routing_groups: vec![djg_core::RoutingGroup {
                id: "primary-group".into(),
                name: "Primary group".into(),
                description: String::new(),
                strategy: djg_core::RouteStrategy::Ordered,
                affinity: djg_core::AffinityMode::Auto,
                enabled: true,
                members: vec![djg_core::GroupMember::new("cloud-a/flaky"), djg_core::GroupMember::new("cloud-a/max")],
            }],
            ..Default::default()
        });
    builder.adapter(fake.clone());
    let harness = builder.build();

    let session = harness.new_session(PathBuf::from("/tmp")).unwrap();
    harness.send_message(&session.id, vec![Part::text("hello group")], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(5), harness.agent(&session).wait_idle()).await.unwrap();

    assert_eq!(session.meta().latest_run.as_ref().and_then(|r| r.status), Some(RunStatus::Done));
    let seen_models: Vec<String> = fake.seen.lock().iter().map(|s| s.model.clone()).collect();
    assert_eq!(seen_models, vec!["flaky".to_string(), "max".to_string()]);
    // 路由组故障转移的备用成员同样走完整账本登记与结算
    let started = ledger.started.lock().clone();
    assert!(started.contains(&("cloud-a".into(), "flaky".into())));
    assert!(started.contains(&("cloud-a".into(), "max".into())));
    let settled = ledger.settled.lock().clone();
    assert!(settled.iter().any(|(p, m, _)| p == "cloud-a" && m == "max"));
}

#[tokio::test]
async fn 多账号轮换不触发配置变更误报且主账号失效时自动切备用账号并记账() {
    #[derive(Default)]
    struct KeyAwareAdapter {
        seen_keys: Mutex<Vec<Option<String>>>,
    }
    #[async_trait]
    impl LlmAdapter for KeyAwareAdapter {
        fn protocol(&self) -> &str {
            "fake"
        }
        async fn stream(&self, provider: &ProviderConfig, _request: LlmRequest) -> Result<ChunkStream, LlmError> {
            self.seen_keys.lock().push(provider.api_key.clone());
            if provider.api_key.as_deref() == Some("bad-key-1") {
                return Err(LlmError::Auth("invalid key".into()));
            }
            let chunks = vec![
                StreamChunk::Text("ok-from-backup".into()),
                StreamChunk::Usage(Usage { input_tokens: 10, output_tokens: 5, ..Default::default() }),
                StreamChunk::Finish(FinishReason::Stop),
            ];
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
        }
    }

    #[derive(Default)]
    struct KeyLedger {
        dispatched: Arc<AtomicUsize>,
        finished: Arc<AtomicUsize>,
    }
    struct KeyHandle {
        dispatched: Arc<AtomicUsize>,
        finished: Arc<AtomicUsize>,
    }
    impl RequestReceipt for KeyHandle {
        fn dispatched(&self) -> Result<(), String> {
            self.dispatched.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
        fn finish(&self, _usage: Option<Usage>, _aborted: bool) {
            self.finished.fetch_add(1, Ordering::Relaxed);
        }
        fn release(&self, _reason: &str) {}
    }
    impl RequestLedger for KeyLedger {
        fn begin(&self, _plan: RequestPlan) -> Result<Grant, LedgerError> {
            Ok(Grant {
                receipt: Box::new(KeyHandle { dispatched: self.dispatched.clone(), finished: self.finished.clone() }),
                max_output: None,
                notices: Vec::new(),
            })
        }
    }

    let mut p =
        provider("cloud-a", "fake", "https://a.example/v1", false, true, vec![model("max", 100_000, true, true)]);
    p.api_key = Some("primary-unrelated".into());
    p.keys = vec![
        djg_core::KeyAccount {
            id: "k1".into(),
            name: "Primary key".into(),
            api_key: Some("bad-key-1".into()),
            weight: 1,
            ..Default::default()
        },
        djg_core::KeyAccount {
            id: "k2".into(),
            name: "Backup key".into(),
            api_key: Some("good-key-2".into()),
            weight: 1,
            ..Default::default()
        },
    ];

    let adapter = Arc::new(KeyAwareAdapter::default());
    let ledger = Arc::new(KeyLedger::default());
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(Arc::new(Providers(Mutex::new(vec![p]))))
        .ledger(ledger.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new("cloud-a", "max")),
            auto_title: false,
            max_retries: 0,
            first_response_timeout_secs: 5,
            ..Default::default()
        });
    builder.adapter(adapter.clone());
    let harness = builder.build();

    let session = harness.new_session(PathBuf::from("/tmp")).unwrap();
    harness.send_message(&session.id, vec![Part::text("use backup key")], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(5), harness.agent(&session).wait_idle()).await.unwrap();

    assert_eq!(session.meta().latest_run.as_ref().and_then(|r| r.status), Some(RunStatus::Done));
    let keys = adapter.seen_keys.lock().clone();
    assert_eq!(keys, vec![Some("bad-key-1".into()), Some("good-key-2".into())]);
    assert_eq!(ledger.dispatched.load(Ordering::Relaxed), 2);
    assert!(ledger.finished.load(Ordering::Relaxed) >= 1);
}

#[tokio::test]
async fn 模型持续复读被中止后保留有效前缀但明确标记任务失败() {
    #[derive(Default)]
    struct LoopingAdapter {
        calls: AtomicUsize,
    }
    #[async_trait]
    impl LlmAdapter for LoopingAdapter {
        fn protocol(&self) -> &str {
            "fake"
        }
        async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> Result<ChunkStream, LlmError> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let phrase = "Let me double-check the configuration file and inspect all modules carefully. ";
            let mut chunks = vec![StreamChunk::Text("Valid opening analysis.\n".into())];
            for _ in 0..8 {
                chunks.push(StreamChunk::Text(phrase.into()));
            }
            chunks.push(StreamChunk::Finish(FinishReason::Stop));
            Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
        }
    }

    let adapter = Arc::new(LoopingAdapter::default());
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(Arc::new(Providers(Mutex::new(standard()))))
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new("cloud-a", "max")),
            auto_title: false,
            max_retries: 1,
            first_response_timeout_secs: 5,
            ..Default::default()
        });
    builder.adapter(adapter.clone());
    let harness = builder.build();

    let session = harness.new_session(PathBuf::from("/tmp")).unwrap();
    harness.send_message(&session.id, vec![Part::text("analyze")], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(5), harness.agent(&session).wait_idle()).await.unwrap();

    // 初次复读会重试 1 次，再次复读后中止
    assert_eq!(adapter.calls.load(Ordering::Relaxed), 2);
    let (status, _) = session.run_outcome();
    assert_eq!(status, RunStatus::Failed, "repetition loop abort must not report Done");
    assert_eq!(session.meta().latest_run.as_ref().and_then(|r| r.status), Some(RunStatus::Failed));

    // 保留有效前缀且 finish 明确标记为 LoopAborted
    let last_assistant = session
        .events()
        .into_iter()
        .rev()
        .find_map(|e| match e.kind {
            EventKind::AssistantMessage { text, finish, .. } => Some((text, finish)),
            _ => None,
        })
        .expect("assistant message should be recorded");
    assert!(last_assistant.0.starts_with("Valid opening analysis."));
    assert_eq!(last_assistant.1, FinishReason::LoopAborted);
}
