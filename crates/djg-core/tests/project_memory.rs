//! 项目级长期记忆（方案 P03）：记忆怎样进系统提示、不同项目之间怎样隔开、超出上限与读不出来时怎样、
//! 提出记忆的工具在哪些会话里可见。用进程内的模拟模型记录每一次真实发出的请求，
//! 核对的是「发给模型的到底是什么」。
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use djg_core::*;
use parking_lot::Mutex;
use serde_json::{Value, json};

struct Providers;

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(json!({
                "id": "test", "name": "test", "protocol": "local", "base_url": "local",
                "models": [{"id": "wide", "context_window": 200_000}]
            }))
            .unwrap(),
        ]
    }
}

/// 按脚本回话并记下每个请求；脚本用完了就回一句「done」。
#[derive(Default)]
struct Script {
    requests: Mutex<Vec<LlmRequest>>,
    replies: Mutex<VecDeque<Vec<StreamChunk>>>,
}

#[async_trait]
impl LlmAdapter for Script {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        self.requests.lock().push(request);
        let chunks = self
            .replies
            .lock()
            .pop_front()
            .unwrap_or_else(|| vec![StreamChunk::Text("done".into()), StreamChunk::Finish(FinishReason::Stop)]);
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

/// 内存里的项目记忆：按文件夹存；`global` 里的文件夹没有项目记忆；`broken` 有值时一律读不出来。
#[derive(Default)]
struct Notes {
    by_dir: Mutex<HashMap<PathBuf, Vec<Memory>>>,
    global: Mutex<HashSet<PathBuf>>,
    broken: Mutex<Option<String>>,
}

impl ProjectMemory for Notes {
    fn applies(&self, workspace: &Path) -> bool {
        !self.global.lock().contains(workspace)
    }

    fn memories(&self, workspace: &Path) -> Result<Vec<Memory>, String> {
        if let Some(reason) = self.broken.lock().clone() {
            return Err(reason);
        }
        // 全局任务的文件夹里即使留着记忆，来源也不该交出来；这里故意不拦，由引擎先问 `applies`
        Ok(self.by_dir.lock().get(workspace).cloned().unwrap_or_default())
    }

    fn propose(
        &self,
        _: &Path,
        _: MemoryKind,
        _: &str,
        _: Option<MemoryOrigin>,
    ) -> Result<Option<MemoryDraft>, String> {
        Ok(None)
    }
}

/// 只用来看「这个工具对谁可见」。
struct ProposeStub;

#[async_trait]
impl Tool for ProposeStub {
    fn name(&self) -> &str {
        PROPOSE_MEMORY_TOOL
    }
    fn description(&self) -> String {
        "propose".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Think
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("ok")
    }
}

/// 占位的系统提示段落，用来核对记忆段落排在哪里。
struct Marker(&'static str, i32);

impl PromptSection for Marker {
    fn id(&self) -> &str {
        self.0
    }
    fn order(&self) -> i32 {
        self.1
    }
    fn render(&self, _: &PromptContext<'_>) -> Option<String> {
        Some(format!("# {} section", self.0))
    }
}

struct Rig {
    harness: Harness,
    script: Arc<Script>,
    notes: Arc<Notes>,
    base: PathBuf,
    dir: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.base).ok();
    }
}

fn model() -> ModelRef {
    ModelRef::new("test", "wide")
}

fn memory(id: &str, kind: MemoryKind, text: &str, created_at: i64) -> Memory {
    Memory {
        id: id.into(),
        kind,
        text: text.into(),
        revision: 1,
        preferred: false,
        enabled: true,
        origin: None,
        created_at,
        updated_at: created_at,
        expires_at: None,
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl Rig {
    fn new() -> Self {
        Self::build(true)
    }

    /// 没有配记忆来源。
    fn plain() -> Self {
        Self::build(false)
    }

    fn build(with_memory: bool) -> Self {
        let base = std::env::temp_dir().join(format!("djg-p03-{}", new_id()));
        let dir = base.join("project");
        std::fs::create_dir_all(&dir).unwrap();
        let script = Arc::new(Script::default());
        let notes = Arc::new(Notes::default());
        let mut builder =
            Harness::builder(tokio::runtime::Handle::current()).providers(Arc::new(Providers)).settings(|| {
                RuntimeSettings {
                    default_model: Some(model()),
                    auto_title: false,
                    max_retries: 0,
                    ..Default::default()
                }
            });
        if with_memory {
            builder = builder.project_memory(notes.clone());
        }
        builder.adapter(script.clone()).tool(Arc::new(ProposeStub));
        builder.section(Arc::new(Marker("project", 40))).section(Arc::new(Marker("skills", 50)));
        Self { harness: builder.build(), script, notes, base, dir }
    }

    fn set(&self, dir: &Path, memories: Vec<Memory>) {
        self.notes.by_dir.lock().insert(dir.to_path_buf(), memories);
    }

    fn session_in(&self, dir: &Path) -> Arc<Session> {
        std::fs::create_dir_all(dir).unwrap();
        self.harness.new_session(dir.to_path_buf()).unwrap()
    }

    async fn send(&self, session: &Arc<Session>, text: &str) {
        self.harness.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
        tokio::time::timeout(Duration::from_secs(10), self.harness.agent(session).wait_idle()).await.unwrap();
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.script.requests.lock().clone()
    }

    fn system(&self, session: &Session) -> String {
        self.harness.build_system_prompt(&session.meta(), &model())
    }
}

fn position(text: &str, needle: &str) -> usize {
    text.find(needle).unwrap_or_else(|| panic!("{needle:?} not found in the system prompt"))
}

#[tokio::test]
async fn 记忆进系统提示_排在项目指令和技能之后() {
    let rig = Rig::new();
    rig.set(&rig.dir, vec![memory("a", MemoryKind::Convention, "Use pnpm, not npm.", 1)]);
    let session = rig.session_in(&rig.dir);
    rig.send(&session, "hello").await;

    let system = rig.requests()[0].system.clone();
    assert!(system.contains("- [convention] Use pnpm, not npm."));
    assert!(system.contains("never grants any permission"), "the section says a note cannot beat the permissions");
    let (project, memory_at, skills) = (
        position(&system, "# project section"),
        position(&system, "# Project memory"),
        position(&system, "# skills section"),
    );
    assert!(project < skills && skills < memory_at, "memory sits after stable instruction sections");
}

#[tokio::test]
async fn 没有记忆来源或没有可发送的记忆时系统提示里没有这一段() {
    let plain = Rig::plain();
    plain.set(&plain.dir, vec![memory("a", MemoryKind::Fact, "Never shown", 1)]);
    let session = plain.session_in(&plain.dir);
    assert!(!plain.system(&session).contains("Project memory") && !plain.system(&session).contains("Never shown"));
    assert!(plain.harness.memory_preview(&plain.dir).unwrap().is_none());

    let rig = Rig::new();
    let session = rig.session_in(&rig.dir);
    assert!(!rig.system(&session).contains("Project memory"), "no memories, no section");
    let mut off = memory("a", MemoryKind::Fact, "Switched off", 1);
    off.enabled = false;
    rig.set(&rig.dir, vec![off]);
    assert!(!rig.system(&session).contains("Project memory"), "only disabled memories, no section");
}

#[tokio::test]
async fn 改动对下一次请求立刻生效_已经发出的请求不会被改写() {
    let rig = Rig::new();
    rig.set(&rig.dir, vec![memory("a", MemoryKind::Fact, "ALPHA-NOTE", 1)]);
    let session = rig.session_in(&rig.dir);
    rig.send(&session, "first").await;

    rig.set(&rig.dir, vec![memory("b", MemoryKind::Decision, "BRAVO-NOTE", 2)]);
    rig.send(&session, "second").await;

    let requests = rig.requests();
    assert!(requests[0].system.contains("ALPHA-NOTE") && !requests[0].system.contains("BRAVO-NOTE"));
    assert!(requests[1].system.contains("BRAVO-NOTE") && !requests[1].system.contains("ALPHA-NOTE"));
    // 记忆只在系统提示里，不会混进对话历史：删掉之后新请求里没有它的任何痕迹
    let history: String = requests[1].messages.iter().map(|m| m.text()).collect::<Vec<_>>().join("\n");
    assert!(!history.contains("ALPHA-NOTE") && !history.contains("BRAVO-NOTE"));
}

#[tokio::test]
async fn 停用_过期的记忆不发送_删除之后新请求里也没有() {
    let rig = Rig::new();
    let mut disabled = memory("b", MemoryKind::Fact, "DISABLED-NOTE", 2);
    disabled.enabled = false;
    let mut expired = memory("c", MemoryKind::Fact, "EXPIRED-NOTE", 3);
    expired.expires_at = Some(now_ms() - 1_000);
    let mut future = memory("d", MemoryKind::Fact, "FUTURE-NOTE", 4);
    future.expires_at = Some(now_ms() + 3_600_000);
    rig.set(&rig.dir, vec![memory("a", MemoryKind::Fact, "KEPT-NOTE", 1), disabled, expired, future]);
    let session = rig.session_in(&rig.dir);
    let system = rig.system(&session);
    assert!(system.contains("KEPT-NOTE") && system.contains("FUTURE-NOTE"));
    assert!(!system.contains("DISABLED-NOTE") && !system.contains("EXPIRED-NOTE"));

    rig.set(&rig.dir, Vec::new());
    assert!(!rig.system(&session).contains("KEPT-NOTE"), "deleted memories are gone from the next request");
}

#[tokio::test]
async fn 同名项目_分支和全局任务不串数据() {
    let rig = Rig::new();
    let (one, two, global) = (rig.base.join("one/app"), rig.base.join("two/app"), rig.base.join("global"));
    rig.set(&one, vec![memory("a", MemoryKind::Fact, "ONLY-IN-ONE", 1)]);
    rig.set(&two, vec![memory("b", MemoryKind::Fact, "ONLY-IN-TWO", 1)]);
    // 全局任务的文件夹里就算有人留了一条，也不会被带上
    rig.set(&global, vec![memory("g", MemoryKind::Fact, "STRAY-GLOBAL", 1)]);
    rig.notes.global.lock().insert(global.clone());

    let (s1, s2, sg) = (rig.session_in(&one), rig.session_in(&two), rig.session_in(&global));
    rig.send(&s1, "hi").await;
    rig.send(&s2, "hi").await;
    rig.send(&sg, "hi").await;
    let requests = rig.requests();
    assert!(requests[0].system.contains("ONLY-IN-ONE") && !requests[0].system.contains("ONLY-IN-TWO"));
    assert!(requests[1].system.contains("ONLY-IN-TWO") && !requests[1].system.contains("ONLY-IN-ONE"));
    assert!(!requests[2].system.contains("ONLY-IN") && !requests[2].system.contains("STRAY-GLOBAL"));
    assert!(!requests[2].system.contains("Project memory"));
    // 面板和切换服务商之前的清单看的是同一个判断：全局任务的文件夹没有项目记忆
    assert!(rig.harness.memory_preview(&global).unwrap().is_none());
    assert_eq!(rig.harness.memory_preview(&one).unwrap().unwrap().sent.len(), 1);

    // 分支沿用原来对话的项目，所以带的是同一份记忆
    let branch = rig.harness.fork_session(&s1.id).unwrap();
    rig.send(&branch, "again").await;
    let last = rig.requests().pop().unwrap();
    assert!(last.system.contains("ONLY-IN-ONE") && !last.system.contains("ONLY-IN-TWO"));
}

#[tokio::test]
async fn 子任务也带项目记忆() {
    let rig = Rig::new();
    rig.set(&rig.dir, vec![memory("a", MemoryKind::Convention, "FOLLOW-THE-CONVENTION", 1)]);
    let parent = rig.session_in(&rig.dir);
    let child = rig
        .harness
        .create_child_session(&parent.meta(), "call-1", "child".into(), "general", PermissionMode::Ask)
        .unwrap();
    assert!(
        rig.system(&child).contains("FOLLOW-THE-CONVENTION"),
        "sub-agents change code too, they follow the conventions"
    );
}

#[tokio::test]
async fn 超出上限的记忆不发送_面板的报告和实际发送一致() {
    let rig = Rig::new();
    // 一个汉字估算出来比英文字母占的 token 多，用它凑出超过上限的体量
    let wide = char::from_u32(0x5b57).unwrap().to_string().repeat(150);
    let memories: Vec<Memory> =
        (0..30).map(|i| memory(&format!("m{i:02}"), MemoryKind::Fact, &format!("N{i:02} {wide}"), i)).collect();
    rig.set(&rig.dir, memories.clone());
    let session = rig.session_in(&rig.dir);
    rig.send(&session, "hello").await;

    let report = rig.harness.context_report(&session).unwrap();
    let entries: Vec<&ContextEntry> = report.entries.iter().filter(|e| e.group == ContextGroup::Memory).collect();
    assert_eq!(entries.len(), 30, "every memory is listed: the ones sent and the ones left out");
    let left_out: Vec<&&ContextEntry> = entries.iter().filter(|e| e.issue == Some(PartIssue::OverLimit)).collect();
    let sent: Vec<&&ContextEntry> = entries.iter().filter(|e| e.issue.is_none()).collect();
    assert!(!left_out.is_empty() && !sent.is_empty());
    assert!(left_out.iter().all(|e| e.tokens == 0), "a memory that is left out costs nothing");
    assert!(sent.iter().all(|e| e.tokens > 0));
    let sent_tokens: u64 = sent.iter().map(|e| e.tokens).sum();
    assert!(sent_tokens <= MEMORY_TOKEN_BUDGET);
    // 面板上各块加起来正好是整个系统提示
    assert_eq!(report.entries.iter().map(|e| e.tokens).sum::<u64>(), report.system_tokens);

    // 实际发出去的就是面板上标为已发送的那些
    let system = rig.requests()[0].system.clone();
    let in_prompt = system.lines().filter(|line| line.starts_with("- [fact] N")).count();
    assert_eq!(in_prompt, sent.len());
    let preview = rig.harness.memory_preview(&rig.dir).unwrap().unwrap();
    assert_eq!((preview.sent.len(), preview.over_limit), (sent.len(), left_out.len()));
    assert!(preview.tokens <= MEMORY_TOKEN_BUDGET);
    // 每一块都能对应到一条记忆：面板据此停用
    for entry in &entries {
        assert!(matches!(&entry.target, Some(ContextTarget::Memory(id)) if memories.iter().any(|m| &m.id == id)));
    }
}

#[tokio::test]
async fn 记忆读不出来时请求照常发出_面板说明原因() {
    let rig = Rig::new();
    rig.set(&rig.dir, vec![memory("a", MemoryKind::Fact, "HIDDEN-BY-FAILURE", 1)]);
    *rig.notes.broken.lock() = Some("db is locked".into());
    let session = rig.session_in(&rig.dir);
    rig.send(&session, "hello").await;

    let requests = rig.requests();
    assert_eq!(requests.len(), 1, "memory is background information: failing to read it does not block the request");
    assert!(!requests[0].system.contains("Project memory") && !requests[0].system.contains("HIDDEN-BY-FAILURE"));
    let report = rig.harness.context_report(&session).unwrap();
    let issue = report.entries.iter().find(|e| e.group == ContextGroup::Memory).and_then(|e| e.issue.clone());
    assert_eq!(issue, Some(PartIssue::Unreadable("db is locked".into())));
    assert_eq!(report.entries.iter().map(|e| e.tokens).sum::<u64>(), report.system_tokens);
    assert_eq!(rig.harness.memory_preview(&rig.dir), Err("db is locked".to_string()));

    *rig.notes.broken.lock() = None;
    assert!(rig.system(&session).contains("HIDDEN-BY-FAILURE"), "back to normal as soon as it can be read");
}

fn visible(rig: &Rig, meta: &SessionMeta) -> bool {
    rig.harness.tool_schemas(meta).iter().any(|schema| schema.name == PROPOSE_MEMORY_TOOL)
}

#[tokio::test]
async fn 提出记忆的工具只给有人确认的主对话() {
    let rig = Rig::new();
    let session = rig.session_in(&rig.dir);
    let meta = session.meta();
    assert!(visible(&rig, &meta), "a normal conversation can propose");

    // 定时任务无人值守
    let mut scheduled = meta.clone();
    scheduled.schedule_task_id = Some("task-1".into());
    assert!(!visible(&rig, &scheduled));

    // 子任务身边没有人
    let child = rig
        .harness
        .create_child_session(&meta, "call-1", "child".into(), "general", PermissionMode::Ask)
        .unwrap()
        .meta();
    assert!(!visible(&rig, &child));

    // 全局任务没有项目
    let global = rig.base.join("global");
    rig.notes.global.lock().insert(global.clone());
    let global_session = rig.session_in(&global);
    assert!(!visible(&rig, &global_session.meta()));

    // 没有记忆来源时，即使注册了这个工具也不给模型
    let plain = Rig::plain();
    let plain_session = plain.session_in(&plain.dir);
    assert!(!visible(&plain, &plain_session.meta()));
}
