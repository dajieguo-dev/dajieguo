//! 项目上下文管理（方案 P10）：排除规则对工具、历史、摘要和系统提示的效果，固定的文件，预算与报告。
//! 用进程内的模拟模型记录每一次真实发出的请求，核对的是「发给模型的到底是什么」。
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use djg_core::comparison::{ComparisonError, ComparisonState, Draft, Scope};
use djg_core::schedule::RunStatus;
use djg_core::*;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const SECRET: &str = "TOKEN-ABC-SECRET";

struct Providers;

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        let models = json!([
            {"id": "wide", "context_window": 200_000},
            {"id": "narrow", "context_window": 20_000},
            {"id": "tiny", "context_window": 60}
        ]);
        vec![
            serde_json::from_value(json!({
                "id": "test", "name": "test", "protocol": "local", "base_url": "local", "api_key": "key",
                "models": models
            }))
            .unwrap(),
        ]
    }
}

type RequestHook = Box<dyn Fn(usize) + Send + Sync>;

/// 按脚本回话并记下每个请求；脚本用完了就回一句「done」。
#[derive(Default)]
struct Script {
    requests: Mutex<Vec<LlmRequest>>,
    replies: Mutex<VecDeque<Vec<StreamChunk>>>,
    /// 每次收到请求时调用，参数是这是第几个请求（从 1 数）。
    on_request: Mutex<Option<RequestHook>>,
}

impl Script {
    fn say(&self, text: &str) {
        self.replies.lock().push_back(vec![StreamChunk::Text(text.into()), StreamChunk::Finish(FinishReason::Stop)]);
    }

    fn call(&self, id: &str, name: &str, args: Value) {
        self.replies.lock().push_back(vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: Some(id.into()),
                name: Some(name.into()),
                arguments: args.to_string(),
            },
            StreamChunk::Finish(FinishReason::ToolCalls),
        ]);
    }
}

#[async_trait]
impl LlmAdapter for Script {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        let n = {
            let mut requests = self.requests.lock();
            requests.push(request);
            requests.len()
        };
        if let Some(hook) = self.on_request.lock().as_ref() {
            hook(n);
        }
        let chunks = self
            .replies
            .lock()
            .pop_front()
            .unwrap_or_else(|| vec![StreamChunk::Text("done".into()), StreamChunk::Finish(FinishReason::Stop)]);
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

fn arg_path(args: &Value, workspace: &Path) -> Vec<PathBuf> {
    args.get("path").and_then(Value::as_str).map(|raw| tool::resolve_path(workspace, raw)).into_iter().collect()
}

/// 读文件的工具：真的去读，并数它被执行了几次。
#[derive(Default)]
struct ReadFile {
    runs: AtomicUsize,
}

#[async_trait]
impl Tool for ReadFile {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> String {
        "read".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        arg_path(args, workspace)
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let path = tool::resolve_path(&cx.workspace, args["path"].as_str().unwrap_or_default());
        match std::fs::read_to_string(path) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

/// 搜索类的工具：结果由测试指定。
#[derive(Default)]
struct Grep {
    runs: AtomicUsize,
    output: Mutex<String>,
}

#[async_trait]
impl Tool for Grep {
    fn name(&self) -> &str {
        "grep"
    }
    fn description(&self) -> String {
        "grep".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Search
    }
    fn lists_tree(&self) -> bool {
        true
    }
    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        let paths = arg_path(args, workspace);
        if paths.is_empty() { vec![workspace.to_path_buf()] } else { paths }
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        self.runs.fetch_add(1, Ordering::SeqCst);
        ToolOutput::ok(self.output.lock().clone())
    }
}

type Stored = (Vec<PinnedFile>, Vec<Exclusion>);

/// 内存里的项目规则：按文件夹存，`broken` 有值时一律读不出来。
#[derive(Default)]
struct Rules {
    by_dir: Mutex<HashMap<PathBuf, Stored>>,
    broken: Mutex<Option<String>>,
}

impl ProjectContext for Rules {
    fn rules(&self, workspace: &Path) -> Result<ContextRules, String> {
        if let Some(reason) = self.broken.lock().clone() {
            return Err(reason);
        }
        let (pins, exclusions) = self.by_dir.lock().get(workspace).cloned().unwrap_or_default();
        ContextRules::new(workspace, pins, exclusions)
    }
}

struct Rig {
    harness: Harness,
    script: Arc<Script>,
    rules: Arc<Rules>,
    read: Arc<ReadFile>,
    grep: Arc<Grep>,
    dir: PathBuf,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn model(name: &str) -> ModelRef {
    ModelRef::new("test", name)
}

struct FakeOutputReader;

#[async_trait]
impl Tool for FakeOutputReader {
    fn name(&self) -> &str {
        "read_output"
    }
    fn description(&self) -> String {
        "Read archived output".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::err("not used in this test")
    }
}

impl Rig {
    fn new() -> Self {
        Self::with_output_reader(false)
    }

    fn with_output_reader(enabled: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-p10-{}", new_id()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("secret")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("secret/key.txt"), format!("{SECRET}\n")).unwrap();
        let script = Arc::new(Script::default());
        let rules = Arc::new(Rules::default());
        let (read, grep) = (Arc::new(ReadFile::default()), Arc::new(Grep::default()));
        let mut builder = Harness::builder(tokio::runtime::Handle::current())
            .providers(Arc::new(Providers))
            .project_context(rules.clone())
            .settings(|| RuntimeSettings {
                default_model: Some(model("wide")),
                auto_title: false,
                keep_recent_steps: 1,
                max_retries: 0,
                ..Default::default()
            });
        builder.adapter(script.clone()).tool(read.clone()).tool(grep.clone());
        if enabled {
            builder.tool(Arc::new(FakeOutputReader));
        }
        Self { harness: builder.build(), script, rules, read, grep, dir }
    }

    fn session(&self) -> Arc<Session> {
        self.harness.new_session(self.dir.clone()).unwrap()
    }

    async fn send(&self, session: &Arc<Session>, text: &str) {
        self.harness.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.harness.agent(session).wait_idle()).await.unwrap();
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.script.requests.lock().clone()
    }

    fn rules_of(&self, dir: &Path) -> (Vec<PinnedFile>, Vec<Exclusion>) {
        self.rules.by_dir.lock().get(dir).cloned().unwrap_or_default()
    }

    /// 用户加了一条路径排除规则。
    fn exclude(&self, pattern: &str) {
        let roots = ContextRules::empty(&self.dir).roots().to_vec();
        let pattern = normalize_pattern(&roots, pattern).unwrap();
        let exclusion = Exclusion { id: new_id(), kind: ExclusionKind::Path, pattern, created_at: now_ms() };
        self.rules.by_dir.lock().entry(self.dir.clone()).or_default().1.push(exclusion);
    }

    /// 用户固定了一个文件（或其中一段），返回固定项的 id。
    fn pin(&self, path: &str, range: Option<(u32, u32)>) -> String {
        let (pins, exclusions) = self.rules_of(&self.dir);
        let rules = ContextRules::new(&self.dir, pins, exclusions).unwrap();
        let pin = rules.new_pin(path, range.map(|r| r.0), range.map(|r| r.1), None).unwrap();
        let id = pin.id.clone();
        self.rules.by_dir.lock().entry(self.dir.clone()).or_default().0.push(pin);
        id
    }

    fn edit_pin(&self, id: &str, f: impl FnOnce(&mut PinnedFile)) {
        let mut by_dir = self.rules.by_dir.lock();
        let pin = by_dir.get_mut(&self.dir).unwrap().0.iter_mut().find(|p| p.id == id).unwrap();
        f(pin);
    }

    fn report(&self, session: &Session) -> ContextReport {
        self.harness.context_report(session).unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// 一个请求里模型能看到的全部文字：系统提示、每条消息的正文和工具调用的参数。
fn everything(request: &LlmRequest) -> String {
    let mut out = request.system.clone();
    for message in &request.messages {
        out.push('\n');
        out.push_str(&message.text());
        for call in &message.tool_calls {
            out.push('\n');
            out.push_str(&call.arguments.to_string());
        }
    }
    out
}

fn error_notices(session: &Session) -> Vec<String> {
    session
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::Notice { level: NoticeLevel::Error, text } => Some(text),
            _ => None,
        })
        .collect()
}

fn tool_results(session: &Session) -> Vec<(String, bool)> {
    session
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ToolResult { content, is_error, .. } => Some((content, is_error)),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------- 工具调用

#[tokio::test]
async fn 没有被排除的文件照常读取() {
    let rig = Rig::new();
    rig.exclude("secret/");
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "src/main.rs"}));
    rig.send(&s, "read main").await;
    assert_eq!(rig.read.runs.load(Ordering::SeqCst), 1);
    assert!(everything(rig.requests().last().unwrap()).contains("fn main() {}"));
}

#[tokio::test]
async fn 被排除的文件拒绝读取且工具不会执行() {
    let rig = Rig::new();
    rig.exclude("secret/");
    let s = rig.session();
    // 相对路径、绝对路径、带 .. 的写法都要挡住
    rig.script.call("c1", "read", json!({"path": "secret/key.txt"}));
    rig.script.call("c2", "read", json!({"path": rig.dir.join("secret/key.txt")}));
    rig.script.call("c3", "read", json!({"path": "src/../secret/key.txt"}));
    rig.send(&s, "read the key").await;

    assert_eq!(rig.read.runs.load(Ordering::SeqCst), 0, "an excluded file is never opened");
    let results = tool_results(&s);
    assert_eq!(results.len(), 3);
    for (content, is_error) in &results {
        assert!(is_error, "the refusal is an error result the model can see");
        assert!(content.contains("key.txt"), "it names the path that was refused");
        assert!(!content.contains(SECRET));
    }
    for request in rig.requests() {
        assert!(!everything(&request).contains(SECRET), "the body never reaches the model");
    }
}

#[tokio::test]
async fn 符号链接绕不过排除规则() {
    #[cfg(unix)]
    {
        let rig = Rig::new();
        rig.exclude("secret/");
        std::os::unix::fs::symlink(rig.dir.join("secret"), rig.dir.join("src/shortcut")).unwrap();
        let s = rig.session();
        rig.script.call("c1", "read", json!({"path": "src/shortcut/key.txt"}));
        rig.send(&s, "take a shortcut").await;
        assert_eq!(rig.read.runs.load(Ordering::SeqCst), 0);
        assert!(tool_results(&s)[0].1);
    }
}

#[tokio::test]
async fn 规则读不出来时拒绝调用且不发请求() {
    let rig = Rig::new();
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "src/main.rs"}));
    // 第一个请求发出之后规则库坏了：工具调用要被拦下，而不是当作没有规则放行
    let rules = rig.rules.clone();
    *rig.script.on_request.lock() = Some(Box::new(move |n| {
        if n == 1 {
            *rules.broken.lock() = Some("db is read-only".into());
        }
    }));
    rig.send(&s, "read main").await;

    assert_eq!(rig.read.runs.load(Ordering::SeqCst), 0, "the call is refused instead of waved through");
    let results = tool_results(&s);
    assert!(results[0].1 && results[0].0.contains("db is read-only"));
    assert_eq!(rig.requests().len(), 1, "the next step sends nothing while the rules cannot be read");
    assert_eq!(s.run_outcome().0, RunStatus::Failed);
    assert!(error_notices(&s).iter().any(|text| text.contains("db is read-only")));
}

#[tokio::test]
async fn 规则读不出来时第一步就不发请求() {
    let rig = Rig::new();
    let s = rig.session();
    *rig.rules.broken.lock() = Some("db is read-only".into());
    rig.send(&s, "hello").await;
    assert!(rig.requests().is_empty());
    assert_eq!(s.run_outcome().0, RunStatus::Failed);
    assert!(error_notices(&s).iter().any(|text| text.contains("db is read-only")));
}

// ---------------------------------------------------------------- 历史

#[tokio::test]
async fn 规则加入之前读到的正文不再发给模型且调用与结果仍然配对() {
    let rig = Rig::new();
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "secret/key.txt", "note": format!("copied {SECRET}")}));
    rig.script.say("finished reading");
    rig.send(&s, "read the key").await;
    assert_eq!(rig.read.runs.load(Ordering::SeqCst), 1);
    assert!(everything(rig.requests().last().unwrap()).contains(SECRET), "before the rule the model sees it");

    rig.exclude("secret/");
    rig.send(&s, "continue").await;
    let request = rig.requests().last().unwrap().clone();
    assert!(!everything(&request).contains(SECRET), "after the rule not even the history carries it");

    let call_message = request.messages.iter().find(|m| !m.tool_calls.is_empty()).unwrap();
    assert_eq!(call_message.tool_calls[0].id, "c1");
    assert_eq!(call_message.tool_calls[0].arguments, json!({"path": "secret/key.txt"}), "only the path is kept");
    let result = request.messages.iter().find(|m| m.role == Role::Tool).unwrap();
    assert_eq!(result.tool_call_id.as_deref(), Some("c1"), "the pairing survives the masking");

    // 会话记录本身不动：用户在对话里仍然能看到当时读到了什么
    assert!(s.messages().iter().any(|m| m.text().contains(SECRET)));
    assert!(tool_results(&s)[0].0.contains(SECRET));
}

#[tokio::test]
async fn 去掉排除规则后历史里的结果又回来了() {
    let rig = Rig::new();
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "secret/key.txt"}));
    rig.send(&s, "read the key").await;
    rig.exclude("secret/");
    rig.send(&s, "second").await;
    assert!(!everything(rig.requests().last().unwrap()).contains(SECRET));

    rig.rules.by_dir.lock().get_mut(&rig.dir).unwrap().1.clear();
    rig.send(&s, "third").await;
    assert!(everything(rig.requests().last().unwrap()).contains(SECRET), "the rule is the only thing hiding it");
}

#[tokio::test]
async fn 搜索结果按取得时间屏蔽_规则之后取得的保留() {
    let rig = Rig::new();
    let s = rig.session();
    *rig.grep.output.lock() = format!("src/main.rs:1: fn main\nsecret/key.txt:1: {SECRET}");
    rig.script.call("g1", "grep", json!({}));
    rig.send(&s, "search").await;
    assert!(everything(rig.requests().last().unwrap()).contains(SECRET));

    tokio::time::sleep(Duration::from_millis(20)).await;
    rig.exclude("secret/");
    tokio::time::sleep(Duration::from_millis(20)).await;
    // 规则之后的搜索会自己跳过被排除的文件（这里的模拟工具直接给出干净的结果）
    *rig.grep.output.lock() = "src/main.rs:1: CLEAN-SECOND".into();
    rig.script.call("g2", "grep", json!({}));
    rig.send(&s, "search again").await;

    let request = rig.requests().last().unwrap().clone();
    let all = everything(&request);
    assert!(!all.contains(SECRET), "the result fetched before the rule may hold excluded lines");
    assert!(all.contains("CLEAN-SECOND"), "the result fetched after the rule is trusted");
    assert_eq!(rig.report(&s).masked_results, 1);
}

#[tokio::test]
async fn 没有规则时发出的历史和会话记录完全一致() {
    let rig = Rig::new();
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "secret/key.txt"}));
    rig.send(&s, "read the key").await;
    rig.send(&s, "one more").await;
    let sent = rig.requests().last().unwrap().messages.clone();
    let mut expected = s.messages();
    expected.pop(); // 最后一条是模型这次的回复，请求发出时还没有
    assert_eq!(sent, expected);
}

/// 比较的每一路都有了结果。
async fn compared(rig: &Rig, id: &str) -> ComparisonState {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(state) = rig.harness.comparison(id)
                && state.finished()
            {
                return state;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the comparison finishes")
}

#[tokio::test]
async fn 多模型比较的快照也遵守排除规则() {
    let rig = Rig::new();
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "secret/key.txt", "note": format!("copied {SECRET}")}));
    rig.script.say("finished reading");
    rig.send(&s, "read the key").await;
    assert_eq!(rig.read.runs.load(Ordering::SeqCst), 1);
    assert!(everything(rig.requests().last().unwrap()).contains(SECRET), "before the rule the model sees it");

    rig.exclude("secret/");
    rig.send(&s, "now compare").await;
    let question = s
        .events()
        .iter()
        .find(|e| matches!(&e.kind, EventKind::UserMessage { parts, .. } if parts.iter().any(|p| matches!(p, Part::Text { text } if text == "now compare"))))
        .unwrap()
        .seq;
    let before = rig.requests().len();
    let draft = Draft {
        session: s.id.clone(),
        question_seq: question,
        scope: Scope::Full,
        images: true,
        criteria: String::new(),
        targets: vec![model("wide"), model("narrow")],
    };
    let id = rig.harness.start_comparison(&draft, &[]).unwrap();
    let state = compared(&rig, &id).await;
    assert!(state.targets.iter().all(|t| t.text == "done"), "{:?}", state.targets);

    let sent: Vec<_> = rig.requests().split_off(before);
    assert_eq!(sent.len(), 2);
    for request in &sent {
        let all = everything(request);
        assert!(!all.contains(SECRET), "the excluded body never reaches a candidate: {all}");
        assert!(all.contains("[tool call: read") && all.contains("[tool result: read]"), "{all}");
        assert!(all.contains("secret/key.txt"), "only the path is kept");
        assert!(request.tools.is_empty());
    }
    // 会话记录本身不动
    assert!(tool_results(&s)[0].0.contains(SECRET));
}

#[tokio::test]
async fn 规则读不出来时不开始比较() {
    let rig = Rig::new();
    let s = rig.session();
    rig.send(&s, "first").await;
    let question = s.events().iter().find(|e| matches!(e.kind, EventKind::UserMessage { .. })).unwrap().seq;
    let before = rig.requests().len();
    *rig.rules.broken.lock() = Some("db is read-only".into());
    let draft = Draft {
        session: s.id.clone(),
        question_seq: question,
        scope: Scope::Full,
        images: true,
        criteria: String::new(),
        targets: vec![model("wide"), model("narrow")],
    };
    let error = rig.harness.start_comparison(&draft, &[]).unwrap_err();
    assert!(matches!(&error, ComparisonError::Failed(reason) if reason.contains("db is read-only")), "{error:?}");
    assert_eq!(rig.requests().len(), before, "no candidate gets anything while the rules cannot be read");
}

// ---------------------------------------------------------------- 压缩

async fn compact(rig: &Rig, session: &Arc<Session>) -> Result<(), String> {
    compaction::compact(&rig.harness.agent(session), &CancellationToken::new()).await
}

/// 读过密钥的三轮对话。
async fn three_turns_with_secret(rig: &Rig) -> Arc<Session> {
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "secret/key.txt"}));
    rig.script.say("a1");
    rig.send(&s, "m1").await;
    rig.send(&s, "m2").await;
    rig.send(&s, "m3").await;
    s
}

#[tokio::test]
async fn 压缩时喂给摘要模型的历史也先屏蔽() {
    let rig = Rig::new();
    let s = three_turns_with_secret(&rig).await;
    rig.exclude("secret/");
    rig.script.say("## Goal\nsummary");
    compact(&rig, &s).await.unwrap();

    let request = rig.requests().pop().unwrap();
    let all = everything(&request);
    assert!(all.contains("m1"), "this is the summarizer request: it carries the early history");
    assert!(!all.contains(SECRET), "the excluded body must not flow into a new summary");
}

#[tokio::test]
async fn 规则读不出来时不压缩() {
    let rig = Rig::new();
    let s = three_turns_with_secret(&rig).await;
    let before = rig.requests().len();
    *rig.rules.broken.lock() = Some("db is read-only".into());
    let error = compact(&rig, &s).await.unwrap_err();
    assert!(error.contains("db is read-only"));
    assert_eq!(rig.requests().len(), before, "no summary request is made without the rules");
}

#[tokio::test]
async fn 摘要生成之前就进过对话的内容要提示新建干净对话() {
    let rig = Rig::new();
    let s = three_turns_with_secret(&rig).await;
    rig.script.say("## Goal\nsummary");
    compact(&rig, &s).await.unwrap();

    // 没有排除规则：没什么要提醒的
    let report = rig.report(&s);
    assert!(!report.summary_exposed && !report.needs_clean_session());

    // 排除了不相干的路径：仍然没有
    rig.exclude("docs/");
    assert!(!rig.report(&s).summary_exposed);

    // 排除了读过的路径：旧摘要里可能留着，去不掉
    rig.exclude("secret/");
    let report = rig.report(&s);
    assert!(report.summary_exposed, "the summary was written from history that included the file");
    assert!(report.needs_clean_session());
}

#[tokio::test]
async fn 压缩后重新估算历史变小() {
    let rig = Rig::new();
    let s = rig.session();
    for text in ["m1", "m2", "m3"] {
        rig.script.say(&"x".repeat(2000));
        rig.send(&s, text).await;
    }
    let before = rig.report(&s);
    rig.script.say("short summary");
    compact(&rig, &s).await.unwrap();
    let after = rig.report(&s);
    assert!(after.history_tokens < before.history_tokens, "{} < {}", after.history_tokens, before.history_tokens);
    assert_eq!(after.fixed_tokens(), before.fixed_tokens(), "compaction cannot touch the fixed part");
}

// ---------------------------------------------------------------- 固定的文件

#[tokio::test]
async fn 固定的文件每次请求都带上而且读的是现在的内容() {
    let rig = Rig::new();
    rig.pin("src/main.rs", None);
    let s = rig.session();
    rig.send(&s, "hello").await;
    let system = rig.requests().last().unwrap().system.clone();
    assert!(system.contains("<pinned-file>") && system.contains("fn main() {}"));
    assert!(system.contains("src/main.rs"));

    std::fs::write(rig.dir.join("src/main.rs"), "fn main() { changed(); }\n").unwrap();
    rig.send(&s, "again").await;
    let system = rig.requests().last().unwrap().system.clone();
    assert!(system.contains("changed()"), "the model gets the file as it is now, not as it was when pinned");
    assert!(!system.contains("fn main() {}"));
}

#[tokio::test]
async fn 只固定选定的行范围并带行号() {
    let rig = Rig::new();
    let lines: Vec<String> = (1..=10).map(|n| format!("line-{n}")).collect();
    std::fs::write(rig.dir.join("src/lines.txt"), lines.join("\n")).unwrap();
    rig.pin("src/lines.txt", Some((3, 5)));
    let s = rig.session();
    rig.send(&s, "hello").await;
    let system = rig.requests().last().unwrap().system.clone();
    assert!(system.contains("     3\tline-3") && system.contains("     5\tline-5"));
    assert!(!system.contains("line-2") && !system.contains("line-6"), "only the chosen range is sent");
}

#[tokio::test]
async fn 固定项过期缺失或被排除时不发送并说明原因() {
    let rig = Rig::new();
    let id = rig.pin("src/main.rs", None);
    std::fs::write(rig.dir.join("src/other.rs"), "fn other() {}\n").unwrap();
    rig.pin("src/other.rs", None);
    let s = rig.session();
    let issue_of = |report: &ContextReport, label: &str| {
        report.entries.iter().find(|e| e.label.starts_with(label)).unwrap_or_else(|| panic!("no {label}")).issue.clone()
    };

    // 平时没有问题，也发送了
    let report = rig.report(&s);
    assert_eq!(issue_of(&report, "src/main.rs"), None);
    assert!(rig.harness.prompt_breakdown(&s.meta(), &model("wide")).text.contains("fn main() {}"));

    // 过期
    rig.edit_pin(&id, |pin| pin.expires_at = Some(now_ms() - 1000));
    let report = rig.report(&s);
    assert_eq!(issue_of(&report, "src/main.rs"), Some(PartIssue::Expired));
    let system = rig.harness.prompt_breakdown(&s.meta(), &model("wide")).text;
    assert!(!system.contains("fn main() {}") && system.contains("fn other() {}"), "only the expired one is dropped");

    // 缺失
    rig.edit_pin(&id, |pin| pin.expires_at = None);
    std::fs::remove_file(rig.dir.join("src/main.rs")).unwrap();
    assert_eq!(issue_of(&rig.report(&s), "src/main.rs"), Some(PartIssue::Missing));

    // 被排除规则挡住
    rig.exclude("src/other.rs");
    let report = rig.report(&s);
    assert_eq!(issue_of(&report, "src/other.rs"), Some(PartIssue::Excluded));
    assert!(!rig.harness.prompt_breakdown(&s.meta(), &model("wide")).text.contains("fn other() {}"));
}

#[tokio::test]
async fn 固定的文件改过之后提示已变化而发送的是新内容() {
    let rig = Rig::new();
    rig.pin("src/main.rs", None);
    let s = rig.session();
    let changed = |report: &ContextReport| report.entries.iter().any(|e| e.issue == Some(PartIssue::Changed));
    assert!(!changed(&rig.report(&s)));
    std::fs::write(rig.dir.join("src/main.rs"), "fn main() { more(); }\n").unwrap();
    assert!(changed(&rig.report(&s)));
}

#[tokio::test]
async fn 子任务不带主对话固定的文件() {
    let rig = Rig::new();
    rig.pin("src/main.rs", None);
    let s = rig.session();
    let child =
        rig.harness.create_child_session(&s.meta(), "call", "child".into(), "general", PermissionMode::Ask).unwrap();
    assert!(rig.harness.prompt_breakdown(&s.meta(), &model("wide")).section("pins").is_some());
    assert!(rig.harness.prompt_breakdown(&child.meta(), &model("wide")).section("pins").is_none());
}

/// 一个有 `lines` 行的大文件，每行约 18 个 token。
fn big_file(rig: &Rig, name: &str, lines: usize) {
    let text: String = (0..lines).map(|n| format!("line {n}: {}\n", "x".repeat(60))).collect();
    std::fs::write(rig.dir.join(name), text).unwrap();
}

#[tokio::test]
async fn 固定项把窗口占满时不发请求并提示缩减() {
    let rig = Rig::new();
    big_file(&rig, "src/a.txt", 500);
    big_file(&rig, "src/b.txt", 500);
    rig.pin("src/a.txt", None);
    rig.pin("src/b.txt", None);
    let s = rig.session();
    rig.harness.update_session(&s.id, SessionPatch { model: Some(model("narrow")), ..Default::default() }).unwrap();

    let report = rig.report(&s);
    assert!(report.fixed_overflow(), "two big pins leave no room in a 20k window");
    rig.send(&s, "hello").await;
    assert!(rig.requests().is_empty(), "nothing is sent, and nothing is silently dropped");
    assert_eq!(s.run_outcome().0, RunStatus::Failed);
    assert_eq!(error_notices(&s).len(), 1);

    // 换一个窗口大的模型就可以了
    rig.harness.update_session(&s.id, SessionPatch { model: Some(model("wide")), ..Default::default() }).unwrap();
    assert!(!rig.report(&s).fixed_overflow());
    rig.send(&s, "again").await;
    assert_eq!(rig.requests().len(), 1);
    assert!(rig.requests()[0].system.contains("line 0:") && rig.requests()[0].system.contains("line 499:"));
}

#[tokio::test]
async fn 没有固定项时固定开销超窗也不发送() {
    let rig = Rig::new();
    let s = rig.session();
    rig.harness.update_session(&s.id, SessionPatch { model: Some(model("tiny")), ..Default::default() }).unwrap();
    // 系统提示和工具定义本身就比这个窗口大，压缩历史无法腾出空间。
    let report = rig.report(&s);
    assert!(report.fixed_tokens() + report.budget.reserve > report.budget.window);
    rig.send(&s, "hello").await;
    assert!(rig.requests().is_empty());
    assert_eq!(s.run_outcome().0, RunStatus::Failed);
}

// ---------------------------------------------------------------- 报告

#[tokio::test]
async fn 报告里各行加起来就是整个系统提示() {
    let rig = Rig::new();
    rig.pin("src/main.rs", None);
    rig.pin("secret/key.txt", None);
    let s = rig.session();
    let report = rig.report(&s);
    let sum: u64 = report.entries.iter().map(|e| e.tokens).sum();
    assert_eq!(sum, report.system_tokens);
    let system = rig.harness.build_system_prompt(&s.meta(), &report.model);
    assert_eq!(report.system_tokens, compaction::estimate_text_tokens(&system), "the report prices the real prompt");
}

#[tokio::test]
async fn 换模型文件改动和跨项目之后重新估算() {
    let rig = Rig::new();
    let other = std::env::temp_dir().join(format!("djg-p10-other-{}", new_id()));
    std::fs::create_dir_all(&other).unwrap();
    rig.pin("src/main.rs", None);
    let s = rig.session();
    let elsewhere = rig.harness.new_session(other.clone()).unwrap();

    let first = rig.report(&s);
    assert_eq!(first.budget.window, 200_000);
    assert!(first.entries.iter().any(|e| e.group == ContextGroup::Pinned && e.tokens > 0));

    // 换模型：窗口和压缩线跟着变
    rig.harness.update_session(&s.id, SessionPatch { model: Some(model("narrow")), ..Default::default() }).unwrap();
    let narrow = rig.report(&s);
    assert_eq!(narrow.budget.window, 20_000);
    assert!(narrow.budget.budget < first.budget.budget);
    assert_eq!(narrow.model, model("narrow"));

    // 改文件：固定的内容变长，估算跟着变
    std::fs::write(rig.dir.join("src/main.rs"), "fn main() {}\n".repeat(200)).unwrap();
    let grown = rig.report(&s);
    assert!(grown.system_tokens > first.system_tokens, "{} > {}", grown.system_tokens, first.system_tokens);

    // 跨项目：另一个文件夹没有这些固定项
    let other_report = rig.harness.context_report(&elsewhere).unwrap();
    assert!(other_report.entries.iter().all(|e| e.group != ContextGroup::Pinned));
    assert!(other_report.system_tokens < grown.system_tokens);
    std::fs::remove_dir_all(other).ok();
}

#[tokio::test]
async fn 报告里历史估算和实际请求用的是同一份屏蔽后的消息() {
    let rig = Rig::new();
    std::fs::write(rig.dir.join("secret/big.txt"), "classified ".repeat(400)).unwrap();
    let s = rig.session();
    rig.script.call("c1", "read", json!({"path": "secret/big.txt"}));
    rig.send(&s, "read the big file").await;
    let open = rig.report(&s);
    rig.exclude("secret/");
    let masked = rig.report(&s);
    assert_eq!(masked.masked_results, 1);
    assert!(masked.needs_clean_session(), "the conversation already held excluded content");
    assert!(masked.history_tokens < open.history_tokens, "the big body is gone from the estimate");

    rig.send(&s, "continue").await;
    let sent = rig.requests().last().unwrap().clone();
    let next_message = compaction::estimate_tokens(&[Message::user("continue")]);
    assert_eq!(compaction::estimate_tokens(&sent.messages), masked.history_tokens + next_message);
}

#[tokio::test]
async fn 规则读不出来时报告也报错() {
    let rig = Rig::new();
    let s = rig.session();
    *rig.rules.broken.lock() = Some("db is read-only".into());
    assert_eq!(rig.harness.context_report(&s).unwrap_err(), "db is read-only");
}

#[tokio::test]
async fn 已排除的历史不计入压缩收益() {
    let rig = Rig::new();
    let s = rig.session();
    std::fs::write(rig.dir.join("secret/key.txt"), "z".repeat(16000)).unwrap();
    rig.script.call("read-private", "read", json!({"path":"secret/key.txt"}));
    rig.script.say("done");
    rig.send(&s, "read").await;
    rig.send(&s, "next").await;
    rig.exclude("secret/");
    let before = rig.report(&s);
    assert_eq!(before.masked_results, 1);
    rig.script.say(&"y".repeat(4000));
    assert!(compact(&rig, &s).await.is_err());
    assert_eq!(rig.report(&s).history_tokens, before.history_tokens);
    assert!(!s.events().iter().any(|e| matches!(e.kind, EventKind::Compaction { .. })));
}

#[tokio::test]
async fn 未知来源的旧附件在新增排除规则后不能回读() {
    let rig = Rig::new();
    let s = rig.session();
    let id = new_id();
    assert!(rig.harness.can_read_output(&s, &id).unwrap());
    rig.exclude("secret/");
    assert!(!rig.harness.can_read_output(&s, &id).unwrap());
    assert!(!rig.harness.can_read_output(&s, "../other").unwrap());
}

#[tokio::test]
async fn 自适应先收起旧结果且回读遵守新规则() {
    let rig = Rig::with_output_reader(true);
    let s = rig.session();
    rig.harness.update_session(&s.id, SessionPatch { model: Some(model("narrow")), ..Default::default() }).unwrap();
    let raw = "q".repeat(5000);
    for n in 0..12 {
        let name = format!("secret/output{n}.txt");
        std::fs::write(rig.dir.join(&name), &raw).unwrap();
        rig.script.call(&format!("read{n}"), "read", json!({"path":name}));
        rig.script.say("done");
        rig.send(&s, &format!("inspect {n}")).await;
    }
    let dir = s.artifact_dir();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    {
        let ids = s
            .events()
            .into_iter()
            .find_map(|event| match event.kind {
                EventKind::Compaction { pruned_outputs, .. } if !pruned_outputs.is_empty() => Some(pruned_outputs),
                _ => None,
            })
            .expect("the earlier results were archived");
        assert_eq!(rig.requests().len(), 24, "no extra summary request");
        assert!(
            rig.requests()
                .last()
                .unwrap()
                .messages
                .iter()
                .any(|msg| msg.text().contains("Earlier tool output archived"))
        );
        for id in ids.values() {
            assert_eq!(std::fs::read_to_string(dir.join(format!("{id}.txt"))).unwrap(), raw);
            assert!(rig.harness.can_read_output(&s, id).unwrap());
        }
        rig.exclude("secret/");
        for id in ids.values() {
            assert!(!rig.harness.can_read_output(&s, id).unwrap());
        }
    }
}
