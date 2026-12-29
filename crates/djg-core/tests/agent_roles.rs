//! 子任务角色（方案 P04）：角色能收紧什么、不能放宽什么，启动后固定的版本，删除与缺失，层数与用量上限。
//! 用进程内的模拟模型驱动真实的 Agent 循环和子任务后端，核对的是「子任务实际拿到了什么、做成了什么」。
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use djg_core::schedule::RunStatus;
use djg_core::store::MemoryStore;
use djg_core::subagent::{MIN_ROLE_BUDGET, SubagentRequest};
use djg_core::*;
use parking_lot::Mutex;
use serde_json::{Value, json};

struct Providers;

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        let models = json!([{"id": "wide", "context_window": 200_000}, {"id": "narrow", "context_window": 100_000}]);
        ["test", "other"]
            .into_iter()
            .map(|id| {
                serde_json::from_value(json!({
                    "id": id, "name": id, "protocol": "local", "base_url": format!("local-{id}"), "models": models
                }))
                .unwrap()
            })
            .collect()
    }
}

type Fallback = Box<dyn Fn(&LlmRequest) -> Vec<StreamChunk> + Send + Sync>;

/// 按脚本回话并记下每个请求；队列用完后交给 `fallback`，没有就回一句「done」。
#[derive(Default)]
struct Script {
    requests: Mutex<Vec<LlmRequest>>,
    replies: Mutex<VecDeque<Vec<StreamChunk>>>,
    fallback: Mutex<Option<Fallback>>,
}

fn reply_say(text: &str) -> Vec<StreamChunk> {
    vec![StreamChunk::Text(text.into()), StreamChunk::Finish(FinishReason::Stop)]
}

fn reply_call(id: &str, name: &str, args: Value) -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolCallDelta {
            index: 0,
            id: Some(id.into()),
            name: Some(name.into()),
            arguments: args.to_string(),
        },
        StreamChunk::Finish(FinishReason::ToolCalls),
    ]
}

impl Script {
    fn say(&self, text: &str) {
        self.replies.lock().push_back(reply_say(text));
    }

    fn call(&self, id: &str, name: &str, args: Value) {
        self.replies.lock().push_back(reply_call(id, name, args));
    }
}

/// 子任务的第一句话：用它分辨一个请求是主任务发的还是子任务发的。
const CHILD_PROMPT: &str = "child-task";

fn from_child(req: &LlmRequest) -> bool {
    req.messages.first().is_some_and(|m| m.text() == CHILD_PROMPT)
}

#[async_trait]
impl LlmAdapter for Script {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        let queued = self.replies.lock().pop_front();
        let chunks = match queued {
            Some(chunks) => chunks,
            None => match self.fallback.lock().as_ref() {
                Some(fallback) => fallback(&request),
                None => reply_say("done"),
            },
        };
        self.requests.lock().push(request);
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

/// 自己建的角色放在内存里，测试随时改。
#[derive(Default)]
struct Roles(Mutex<Vec<AgentRole>>);

impl Roles {
    fn set(&self, roles: Vec<AgentRole>) {
        *self.0.lock() = roles;
    }
}

impl RoleDirectory for Roles {
    fn custom_roles(&self) -> Vec<AgentRole> {
        self.0.lock().clone()
    }
}

/// 数执行次数的桩工具。`write` 真的会写文件，用来确认修改类的工具没有被执行。
struct Stub {
    name: &'static str,
    kind: ToolKind,
    available: bool,
    runs: AtomicUsize,
}

impl Stub {
    fn new(name: &'static str, kind: ToolKind) -> Arc<Self> {
        Arc::new(Self { name, kind, available: true, runs: AtomicUsize::new(0) })
    }

    fn unavailable(name: &'static str, kind: ToolKind) -> Arc<Self> {
        Arc::new(Self { name, kind, available: false, runs: AtomicUsize::new(0) })
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for Stub {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> String {
        self.name.into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        self.kind
    }
    fn available(&self) -> bool {
        self.available
    }
    async fn execute(&self, _: Value, cx: ToolContext) -> ToolOutput {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if self.kind == ToolKind::Edit {
            std::fs::write(cx.workspace.join("written.txt"), "changed").unwrap();
        }
        ToolOutput::ok(format!("{} ran", self.name))
    }
}

/// 和真正的 `subagent` 工具做一样的事：把角色交给子任务后端。
struct Delegate;

#[async_trait]
impl Tool for Delegate {
    fn name(&self) -> &str {
        "subagent"
    }
    fn description(&self) -> String {
        "delegate".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"kind": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Agent
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let role = args["kind"].as_str().unwrap_or("general").to_string();
        let request = SubagentRequest { description: "task".into(), prompt: CHILD_PROMPT.into(), role };
        let out = cx.harness.subagent_backend().run(&cx, request, Box::new(|_| {})).await;
        if out.is_error { ToolOutput::err(out.text) } else { ToolOutput::ok(out.text) }
    }
}

fn model(provider: &str, name: &str) -> ModelRef {
    ModelRef::new(provider, name)
}

fn role(id: &str) -> AgentRole {
    AgentRole { id: id.into(), name: id.into(), ..Default::default() }
}

struct Options {
    depth: u32,
    steps: u32,
    budget: Option<u64>,
}

impl Default for Options {
    fn default() -> Self {
        Self { depth: 2, steps: 200, budget: None }
    }
}

struct Rig {
    harness: Harness,
    script: Arc<Script>,
    roles: Arc<Roles>,
    read: Arc<Stub>,
    write: Arc<Stub>,
    computer: Arc<Stub>,
    store: Arc<MemoryStore>,
    /// 全局的层数上限和步数上限：设置每次现读，测试可以中途调。
    depth: Arc<AtomicU32>,
    steps: Arc<AtomicU32>,
    dir: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

impl Rig {
    fn new() -> Self {
        Self::with(Options::default())
    }

    fn with(options: Options) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-p04-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = Arc::new(Script::default());
        let roles = Arc::new(Roles::default());
        let store = Arc::new(MemoryStore::default());
        let (depth, steps) = (Arc::new(AtomicU32::new(options.depth)), Arc::new(AtomicU32::new(options.steps)));
        let (read, write, computer) = (
            Stub::new("read", ToolKind::Read),
            Stub::new("write", ToolKind::Edit),
            Stub::new("computer", ToolKind::Computer),
        );
        let harness = Self::build(&script, &roles, &store, &depth, &steps, options.budget, [&read, &write, &computer]);
        Self { harness, script, roles, read, write, computer, store, depth, steps, dir }
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        script: &Arc<Script>,
        roles: &Arc<Roles>,
        store: &Arc<MemoryStore>,
        depth: &Arc<AtomicU32>,
        steps: &Arc<AtomicU32>,
        budget: Option<u64>,
        stubs: [&Arc<Stub>; 3],
    ) -> Harness {
        let (depth, steps) = (depth.clone(), steps.clone());
        let mut builder = Harness::builder(tokio::runtime::Handle::current())
            .providers(Arc::new(Providers))
            .roles(roles.clone())
            .store(store.clone())
            .settings(move || RuntimeSettings {
                default_model: Some(model("test", "wide")),
                auto_title: false,
                max_retries: 0,
                subagent_max_depth: depth.load(Ordering::SeqCst),
                max_steps: steps.load(Ordering::SeqCst),
                session_token_budget: budget,
                ..Default::default()
            });
        builder.adapter(script.clone());
        for stub in stubs {
            builder.tool(stub.clone());
        }
        builder
            .tool(Stub::new("grep", ToolKind::Search))
            .tool(Stub::new("bash", ToolKind::Execute))
            .tool(Stub::unavailable("ghost", ToolKind::Read))
            .tool(Arc::new(Delegate));
        builder.build()
    }

    fn root(&self) -> Arc<Session> {
        self.harness.new_session(self.dir.clone()).unwrap()
    }

    async fn run(&self, session: &Arc<Session>, text: &str) {
        self.harness.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
        tokio::time::timeout(Duration::from_secs(20), self.harness.agent(session).wait_idle()).await.unwrap();
    }

    /// 按角色开一个子会话（不运行它）。
    fn spawn(&self, parent: &SessionMeta, role: &str) -> Arc<Session> {
        let launch = self.harness.launch_role(parent, role).unwrap();
        self.harness.create_role_session(parent, "call", "child".into(), &launch).unwrap()
    }

    fn names(&self, meta: &SessionMeta) -> Vec<String> {
        self.harness.tool_schemas(meta).into_iter().map(|schema| schema.name).collect()
    }

    fn can_delegate(&self, meta: &SessionMeta) -> bool {
        self.names(meta).iter().any(|name| name == "subagent")
    }

    fn context_of(&self, session: &Arc<Session>) -> ToolContext {
        ToolContext {
            harness: self.harness.clone(),
            session: session.clone(),
            call_id: "call".into(),
            cancel: Default::default(),
            workspace: self.dir.clone(),
            observer: Default::default(),
            depth: session.meta().depth(),
            root_run_id: None,
        }
    }

    fn requests(&self) -> Vec<LlmRequest> {
        self.script.requests.lock().clone()
    }
}

fn results(session: &Session) -> Vec<(String, bool)> {
    session
        .events()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ToolResult { name, is_error, .. } => Some((name, is_error)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn 角色目录_内置的在前_写得不对或撞了标识的不生效但说明原因() {
    let rig = Rig::new();
    rig.roles.set(vec![AgentRole { builtin: true, ..role("scout") }, role("general"), role("Bad Id"), role("scout")]);
    let catalog = rig.harness.role_catalog();
    let ids: Vec<&str> = catalog.roles.iter().map(|r| r.id.as_str()).collect();
    let n = AgentRole::BUILTIN_IDS.len();
    assert_eq!(ids, ["general", "explore", "review", "test-analysis", "verifier", "scout"]);
    assert!(catalog.roles[..n].iter().all(|r| r.builtin));
    assert!(!catalog.roles[n].builtin, "a file cannot make its own role look built-in");
    let problems: Vec<&str> = catalog.problems.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(problems, ["general", "Bad Id", "scout"]);
    assert!(catalog.problems.iter().all(|p| !p.reason.is_empty()));
    assert!(rig.harness.role("scout").is_some() && rig.harness.role("Bad Id").is_none());

    rig.roles.set((0..MAX_CUSTOM_ROLES + 5).map(|i| role(&format!("r{i}"))).collect());
    let catalog = rig.harness.role_catalog();
    assert_eq!((catalog.roles.len(), catalog.problems.len()), (n + MAX_CUSTOM_ROLES, 5));
}

#[tokio::test]
async fn 子任务可用的工具清单_不含子任务永远碰不到的和不可用的() {
    let rig = Rig::new();
    let names = |rig: &Rig| rig.harness.child_tools().iter().map(|tool| tool.name().to_string()).collect::<Vec<_>>();
    // 电脑操作（子任务不碰）、不可用的工具不在清单里，主任务的工具里没有的更不会有
    assert_eq!(names(&rig), ["read", "write", "grep", "bash", "subagent"]);
    // 全局不让子任务再派生时，清单里也没有 subagent
    rig.depth.store(1, Ordering::SeqCst);
    assert_eq!(names(&rig), ["read", "write", "grep", "bash"]);
}

#[tokio::test]
async fn 只读角色要求修改时拒绝_修改类的工具和电脑操作都碰不到() {
    let rig = Rig::new();
    let root = rig.root();
    rig.script.call("c1", "subagent", json!({"kind": "review"}));
    rig.script.call("w1", "write", json!({"path": "written.txt"}));
    rig.script.call("k1", "computer", json!({}));
    rig.script.say("nothing was changed");
    rig.script.say("done");
    rig.run(&root, "review it").await;

    assert_eq!(rig.write.runs(), 0, "the edit tool never ran");
    assert_eq!(rig.computer.runs(), 0);
    assert!(!rig.dir.join("written.txt").exists());
    assert_eq!(root.run_outcome().0, RunStatus::Done);

    let children = rig.harness.child_sessions(&root.id);
    assert_eq!(children.len(), 1);
    let meta = &children[0];
    assert_eq!(meta.profile.as_deref(), Some(REVIEW_ROLE));
    let pin = meta.role.as_ref().expect("the role is pinned into the child");
    assert!(pin.read_only && pin.revision == 1 && !pin.instructions.is_empty());
    assert_eq!((meta.permission_mode, meta.sandbox_mode), (PermissionMode::Plan, SandboxMode::ReadOnly));
    // 模型一开始就没拿到这两个工具；它硬要调用，得到的是错误而不是执行
    let names = rig.names(meta);
    assert!(names.contains(&"read".to_string()));
    assert!(!names.contains(&"write".to_string()) && !names.contains(&"computer".to_string()));
    let child = rig.harness.session(&meta.id).unwrap();
    assert_eq!(results(&child), [("write".to_string(), true), ("computer".to_string(), true)]);
}

#[tokio::test]
async fn 只读从父任务一路继承_通用角色在只读任务下派生也是只读() {
    let rig = Rig::new();
    let root = rig.root();
    let explore = rig.spawn(&root.meta(), EXPLORE_ROLE);
    let grandchild = rig.harness.launch_role(&explore.meta(), GENERAL_ROLE).unwrap();
    assert!(grandchild.pin.read_only, "a general role under a read-only parent stays read-only");
    assert_eq!((grandchild.mode, grandchild.sandbox), (PermissionMode::Plan, SandboxMode::ReadOnly));
    let session = rig.harness.create_role_session(&explore.meta(), "call", "g".into(), &grandchild).unwrap();
    assert!(!rig.names(&session.meta()).contains(&"write".to_string()));

    // 不管权限模式现在是什么，只读的子任务都看不到修改类的工具（老版本写下的、会话文件被改过的也一样）
    let mut launch = rig.harness.launch_role(&root.meta(), REVIEW_ROLE).unwrap();
    launch.mode = PermissionMode::Auto;
    let odd = [
        rig.harness
            .create_child_session(&root.meta(), "call", "odd".into(), EXPLORE_ROLE, PermissionMode::Auto)
            .unwrap(),
        rig.harness.create_role_session(&root.meta(), "call", "odd".into(), &launch).unwrap(),
    ];
    for session in odd {
        let names = rig.names(&session.meta());
        assert!(names.contains(&"read".to_string()), "{names:?}");
        assert!(!names.contains(&"write".to_string()) && !names.contains(&"computer".to_string()), "{names:?}");
    }

    // 旧版本写下的探索子任务没有角色快照，照样算只读
    let legacy = rig
        .harness
        .create_child_session(&root.meta(), "call", "old".into(), EXPLORE_ROLE, PermissionMode::Plan)
        .unwrap();
    assert!(legacy.meta().role.is_none() && legacy.meta().read_only());
    let from_legacy = rig.harness.launch_role(&legacy.meta(), GENERAL_ROLE).unwrap();
    assert!(from_legacy.pin.read_only);
    assert_eq!(from_legacy.mode, PermissionMode::Plan);
}

#[tokio::test]
async fn 只读子任务的权限模式不跟着根会话走() {
    let rig = Rig::new();
    let root = rig.root();
    rig.harness
        .update_session(
            &root.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::DangerFullAccess),
                ..Default::default()
            },
        )
        .unwrap();
    for id in [EXPLORE_ROLE, REVIEW_ROLE, TEST_ANALYSIS_ROLE] {
        let cx = rig.context_of(&rig.spawn(&root.meta(), id));
        assert_eq!(cx.root_permission_mode(), PermissionMode::Auto);
        assert_eq!(cx.permission_mode(), PermissionMode::Plan, "{id} stays in plan mode while the root runs in auto");
        assert_eq!(cx.sandbox_mode(), SandboxMode::ReadOnly);
    }
    let general = rig.context_of(&rig.spawn(&root.meta(), GENERAL_ROLE));
    assert_eq!(general.permission_mode(), PermissionMode::Auto, "a general child follows the root");
    assert_eq!(general.sandbox_mode(), SandboxMode::DangerFullAccess);
}

#[tokio::test]
async fn 找不到的角色直接拒绝_不会悄悄换成通用角色() {
    let rig = Rig::new();
    let root = rig.root();
    let err = rig.harness.launch_role(&root.meta(), "ghost-writer").unwrap_err();
    for id in ["general", "explore", "review", "test-analysis", "ghost-writer"] {
        assert!(err.contains(id), "the refusal names the missing role and lists the real ones: {err}");
    }
    let out = rig
        .harness
        .subagent_backend()
        .run(
            &rig.context_of(&root),
            SubagentRequest { description: "t".into(), prompt: CHILD_PROMPT.into(), role: "ghost-writer".into() },
            Box::new(|_| panic!("no child session may start")),
        )
        .await;
    assert!(out.is_error && out.session_id.is_empty());
    assert!(rig.harness.child_sessions(&root.id).is_empty());
    assert!(rig.requests().is_empty(), "nothing was sent to a model");

    // 同样的事经过模型调用工具发生：错误结果回到主任务，没有子会话
    rig.script.call("c1", "subagent", json!({"kind": "ghost-writer"}));
    rig.script.say("done");
    rig.run(&root, "go").await;
    assert_eq!(results(&root), [("subagent".to_string(), true)]);
    assert!(rig.harness.child_sessions(&root.id).is_empty());
}

#[tokio::test]
async fn 有效工具取父任务和角色的交集_平台和任务类型的限制仍然生效() {
    let rig = Rig::with(Options { depth: 3, ..Default::default() });
    rig.roles.set(vec![
        AgentRole { tools: Some(["read", "write", "computer", "ghost"].map(String::from).to_vec()), ..role("scoped") },
        AgentRole { tools: Some(["write", "bash", "subagent"].map(String::from).to_vec()), ..role("narrow") },
        AgentRole { tools: Some(["read", "write"].map(String::from).to_vec()), read_only: true, ..role("viewer") },
    ]);
    let root = rig.root();
    let all = rig.names(&root.meta());
    assert!(all.contains(&"computer".to_string()) && !all.contains(&"ghost".to_string()));

    // 不限制工具：能用的就是任务类型和平台允许的（子任务没有电脑操作，不可用的工具不暴露）
    let general = rig.spawn(&root.meta(), GENERAL_ROLE);
    assert_eq!(rig.names(&general.meta()), ["read", "write", "grep", "bash", "subagent"]);

    // 名单里写了电脑操作和不可用的工具，也不会因此多出来
    let scoped = rig.spawn(&root.meta(), "scoped");
    assert_eq!(rig.names(&scoped.meta()), ["read", "write"]);
    assert_eq!(
        scoped.meta().role.unwrap().tools,
        Some(["read", "write", "computer", "ghost"].map(String::from).to_vec())
    );

    // 再往下派生：取父任务名单和自己名单的交集，不会比父任务多
    let grandchild = rig.spawn(&scoped.meta(), "narrow");
    assert_eq!(rig.names(&grandchild.meta()), ["write"]);
    assert_eq!(grandchild.meta().role.unwrap().tools, Some(vec!["write".to_string()]));

    // 只读角色的名单里有 write 也用不了
    let viewer = rig.spawn(&root.meta(), "viewer");
    assert_eq!(rig.names(&viewer.meta()), ["read"]);

    // 没有交集就一个工具也没有，并且在子会话里说明
    let nothing = rig.harness.launch_role(&scoped.meta(), "viewer").unwrap();
    assert_eq!(nothing.pin.tools, Some(vec!["read".to_string(), "write".to_string()]));
    rig.roles.set(vec![AgentRole { tools: Some(vec!["bash".to_string()]), ..role("bash-only") }]);
    let empty = rig.harness.launch_role(&scoped.meta(), "bash-only").unwrap();
    assert_eq!(empty.pin.tools, Some(Vec::new()));
    assert_eq!(empty.notices.len(), 1);
    let session = rig.harness.create_role_session(&scoped.meta(), "call", "e".into(), &empty).unwrap();
    assert!(rig.names(&session.meta()).is_empty());
    assert!(session.events().iter().any(|e| matches!(e.kind, EventKind::Notice { .. })));
}

#[tokio::test]
async fn 已启动的子任务固定角色版本_改了角色只影响之后启动的() {
    let rig = Rig::new();
    let v1 = AgentRole {
        revision: 1,
        instructions: "v1 rules".into(),
        tools: Some(vec!["read".into(), "grep".into()]),
        ..role("scout")
    };
    rig.roles.set(vec![v1.clone()]);
    let root = rig.root();
    let first = rig.spawn(&root.meta(), "scout");

    rig.roles.set(vec![AgentRole {
        revision: 2,
        instructions: "v2 rules".into(),
        tools: Some(vec!["read".into()]),
        read_only: true,
        ..v1
    }]);
    let second = rig.spawn(&root.meta(), "scout");

    let (a, b) = (first.meta().role.unwrap(), second.meta().role.unwrap());
    assert_eq!((a.revision, a.instructions.as_str(), a.read_only), (1, "v1 rules", false));
    assert_eq!((b.revision, b.instructions.as_str(), b.read_only), (2, "v2 rules", true));
    assert_eq!(rig.names(&first.meta()), ["read", "grep"], "the running task keeps the tools it started with");
    assert_eq!(rig.names(&second.meta()), ["read"]);
    assert!(
        first.meta().permission_mode != PermissionMode::Plan && second.meta().permission_mode == PermissionMode::Plan
    );

    // 换一个引擎、从存储里读回来，固定的版本还在
    let (script, roles) = (Arc::new(Script::default()), Arc::new(Roles::default()));
    let (read, write, computer) = (
        Stub::new("read", ToolKind::Read),
        Stub::new("write", ToolKind::Edit),
        Stub::new("computer", ToolKind::Computer),
    );
    let reopened = Rig::build(&script, &roles, &rig.store, &rig.depth, &rig.steps, None, [&read, &write, &computer]);
    let restored = reopened.session(&first.id).unwrap().meta();
    assert_eq!(restored.role, first.meta().role);
    assert_eq!(restored.profile.as_deref(), Some("scout"));
}

#[tokio::test]
async fn 删除角色不破坏历史_已启动的任务照常_之后再选它会被拒绝() {
    let rig = Rig::new();
    rig.roles.set(vec![AgentRole {
        instructions: "keep to the tests".into(),
        tools: Some(vec!["read".into()]),
        ..role("scout")
    }]);
    let root = rig.root();
    rig.script.call("c1", "subagent", json!({"kind": "scout"}));
    rig.script.say("report from scout");
    rig.script.say("done");
    rig.run(&root, "go").await;
    let child_id = rig.harness.child_sessions(&root.id)[0].id.clone();
    let before = rig.harness.session(&child_id).unwrap();
    let (history, tools) = (before.events().len(), rig.names(&before.meta()));
    assert_eq!(tools, ["read"]);

    // 用户删掉了这个角色
    rig.roles.set(Vec::new());
    assert!(rig.harness.role("scout").is_none());
    let child = rig.harness.session(&child_id).unwrap();
    assert_eq!(child.events().len(), history, "the history of the finished child is untouched");
    let pin = child.meta().role.expect("the child still carries the role it ran with");
    assert_eq!((pin.id.as_str(), pin.instructions.as_str()), ("scout", "keep to the tests"));
    assert_eq!(rig.names(&child.meta()), ["read"], "the pinned restrictions still apply");

    // 之后再选它：拒绝，不会换成通用角色
    let requests_before = rig.requests().len();
    rig.script.call("c2", "subagent", json!({"kind": "scout"}));
    rig.script.say("done");
    rig.run(&root, "again").await;
    assert_eq!(results(&root).last(), Some(&("subagent".to_string(), true)));
    assert_eq!(rig.harness.child_sessions(&root.id).len(), 1, "no new child was started");
    assert_eq!(rig.requests().len() - requests_before, 2, "only the root spoke");
}

#[tokio::test]
async fn 层数取全局和角色里较严的_全局调小立刻生效() {
    let rig = Rig::with(Options { depth: 5, ..Default::default() });
    rig.roles.set(vec![
        AgentRole { max_depth: Some(0), ..role("flat") },
        AgentRole { max_depth: Some(1), ..role("shallow") },
        AgentRole { max_depth: Some(3), ..role("deep") },
    ]);
    let root = rig.root();
    assert!(rig.can_delegate(&root.meta()));

    // 层数为 0 的角色不能再派生
    let flat = rig.spawn(&root.meta(), "flat");
    assert!(!rig.can_delegate(&flat.meta()));
    assert!(
        rig.harness.launch_role(&flat.meta(), GENERAL_ROLE).is_err(),
        "the backend refuses too, not only the schema"
    );

    // 层数为 1：自己可以派生一层，再往下的就不行了
    let shallow = rig.spawn(&root.meta(), "shallow");
    assert!(rig.can_delegate(&shallow.meta()));
    let grandchild = rig.spawn(&shallow.meta(), GENERAL_ROLE);
    assert_eq!(grandchild.meta().role.unwrap().max_child_depth, Some(2), "the limit is inherited down the tree");
    assert!(!rig.can_delegate(&grandchild.meta()));
    assert!(rig.harness.launch_role(&grandchild.meta(), GENERAL_ROLE).is_err());

    // 角色想放得比全局更深也没用
    rig.depth.store(2, Ordering::SeqCst);
    let deep = rig.spawn(&root.meta(), "deep");
    assert!(rig.can_delegate(&deep.meta()), "depth 1 < global 2");
    let below = rig.spawn(&deep.meta(), GENERAL_ROLE);
    assert!(!rig.can_delegate(&below.meta()), "depth 2 reaches the global limit despite the role's 3 levels");

    // 全局的上限调小：已经在跑的子任务马上受限
    rig.depth.store(1, Ordering::SeqCst);
    assert!(!rig.can_delegate(&deep.meta()));
    assert!(rig.harness.launch_role(&deep.meta(), GENERAL_ROLE).is_err());
    assert!(rig.can_delegate(&root.meta()));
    rig.depth.store(0, Ordering::SeqCst);
    assert!(!rig.can_delegate(&root.meta()));
}

#[tokio::test]
async fn 循环委派被层数上限阻断() {
    let rig = Rig::new();
    *rig.script.fallback.lock() = Some(Box::new(|req| {
        let answered = req.messages.last().is_some_and(|m| m.role == Role::Tool);
        if answered { reply_say("stop") } else { reply_call("again", "subagent", json!({"kind": "general"})) }
    }));
    let root = rig.root();
    rig.run(&root, "keep delegating").await;

    let children = rig.harness.child_sessions(&root.id);
    let mut depths: Vec<u32> = children.iter().map(SessionMeta::depth).collect();
    depths.sort();
    assert_eq!(depths, [1, 2], "the chain stops at the global limit of 2");
    assert_eq!(rig.requests().len(), 6, "root, child and grandchild asked twice each, nothing ran away");
    let deepest = rig.harness.session(&children.iter().find(|m| m.depth() == 2).unwrap().id).unwrap();
    assert_eq!(results(&deepest), [("subagent".to_string(), true)], "the deepest cannot delegate any further");
    assert_eq!(root.run_outcome().0, RunStatus::Done);
}

#[tokio::test]
async fn 用量额度取角色和父任务剩下的较小者() {
    let rig = Rig::with(Options { budget: Some(10_000), ..Default::default() });
    rig.roles.set(vec![
        AgentRole { budget: Some(50_000), ..role("big") },
        AgentRole { budget: Some(2_000), ..role("small") },
        role("plain"),
    ]);
    let root = rig.root();
    let mut meta = root.meta();
    meta.reserved_tokens = 7_000;
    let budget = |id: &str| rig.harness.launch_role(&meta, id).unwrap().token_budget;
    assert_eq!(budget("big"), Some(3_000), "capped by what the parent has left");
    assert_eq!(budget("small"), Some(2_000), "the role's own limit is stricter");
    assert_eq!(budget("plain"), None, "no limit of its own: only the parent's budget applies, through the root");

    // 往下一层：父任务自己有额度时，和根上剩下的一起比
    let child = rig
        .harness
        .create_role_session(&meta, "call", "c".into(), &rig.harness.launch_role(&meta, "small").unwrap())
        .unwrap();
    assert_eq!(child.meta().token_budget, Some(2_000));
    let mut child_meta = child.meta();
    child_meta.reserved_tokens = 500;
    assert_eq!(rig.harness.launch_role(&child_meta, "big").unwrap().token_budget, Some(1_500));
    child_meta.reserved_tokens = 2_000;
    assert!(rig.harness.launch_role(&child_meta, "big").is_err(), "nothing left, no more sub-agents");

    // 额度用完了：不再派生
    meta.reserved_tokens = 10_000;
    assert!(rig.harness.launch_role(&meta, "big").is_err());

    // 根上没有额度：角色自己的上限照常
    let free = Rig::new();
    free.roles.set(vec![AgentRole { budget: Some(50_000), ..role("big") }]);
    let root = free.root();
    assert_eq!(free.harness.launch_role(&root.meta(), "big").unwrap().token_budget, Some(50_000));
}

#[tokio::test]
async fn 子任务的请求也算在主任务的额度里() {
    let rig = Rig::with(Options { budget: Some(1_000_000), ..Default::default() });
    rig.roles.set(vec![role("plain")]);
    let root = rig.root();
    // 每次请求发出去的时候，主任务已经预留了多少
    let seen = Arc::new(Mutex::new(Vec::new()));
    let asked = Arc::new(AtomicU32::new(0));
    *rig.script.fallback.lock() = Some(Box::new({
        let (root, seen) = (root.clone(), seen.clone());
        move |req| {
            seen.lock().push((from_child(req), root.meta().reserved_tokens));
            if from_child(req) || asked.fetch_add(1, Ordering::SeqCst) > 0 {
                reply_say("done")
            } else {
                reply_call("c1", "subagent", json!({"kind": "plain"}))
            }
        }
    }));
    rig.run(&root, "go").await;

    let seen = seen.lock().clone();
    assert_eq!(seen.iter().map(|(child, _)| *child).collect::<Vec<_>>(), [false, true, false]);
    let child = rig.harness.session(&rig.harness.child_sessions(&root.id)[0].id).unwrap();
    assert_eq!(child.meta().token_budget, None, "the role has no limit of its own");
    assert_eq!(child.meta().reserved_tokens, 0, "so nothing is booked on the child itself");
    assert!(seen[0].1 > 0, "the root's first request booked something: {seen:?}");
    assert!(
        seen[1].1 > seen[0].1,
        "the child's request is booked on the root's budget too, not only the root's own: {seen:?}"
    );
    assert!(seen[2].1 > seen[1].1, "the root's own second request books more: {seen:?}");
}

#[tokio::test]
async fn 角色的用量上限挡住子任务_主任务不受牵连() {
    let rig = Rig::new();
    rig.roles.set(vec![AgentRole { budget: Some(MIN_ROLE_BUDGET), ..role("thrifty") }]);
    let root = rig.root();
    // 子任务只拿到一次发请求的机会：第一次请求把额度预留完，第二次被挡住（不会消耗脚本里的回复）
    rig.script.call("c1", "subagent", json!({"kind": "thrifty"}));
    rig.script.call("r1", "read", json!({"path": "a"}));
    rig.script.say("done");
    rig.run(&root, "go").await;

    let children = rig.harness.child_sessions(&root.id);
    assert_eq!(children.len(), 1);
    let child = rig.harness.session(&children[0].id).unwrap();
    assert_eq!(child.meta().token_budget, Some(MIN_ROLE_BUDGET));
    assert_eq!(child.run_outcome().0, RunStatus::Failed);
    assert_eq!(child.meta().latest_run.and_then(|run| run.failure), Some(FailureKind::Budget));
    assert!(child.meta().reserved_tokens > 0);
    assert_eq!(rig.read.runs(), 1, "the budget stops the child before its second step");
    assert_eq!(rig.requests().len(), 3, "root, child once, root again");
    // 失败的是子任务：错误作为工具结果回到主任务，主任务自己照常结束
    assert_eq!(results(&root), [("subagent".to_string(), true)]);
    assert_eq!(root.run_outcome().0, RunStatus::Done);
}

#[tokio::test]
async fn 角色的步数上限不能超过全局的() {
    let rig = Rig::new();
    rig.roles.set(vec![
        AgentRole { max_steps: Some(2), ..role("brief") },
        AgentRole { max_steps: Some(50), ..role("long") },
    ]);
    *rig.script.fallback.lock() =
        Some(Box::new(
            |req| {
                if from_child(req) { reply_call("r", "read", json!({"path": "a"})) } else { reply_say("done") }
            },
        ));

    let root = rig.root();
    rig.script.call("c1", "subagent", json!({"kind": "brief"}));
    rig.run(&root, "go").await;
    let children = rig.harness.child_sessions(&root.id);
    let child = rig.harness.session(&children[0].id).unwrap();
    assert_eq!(rig.read.runs(), 2, "the role allows two steps");
    assert_eq!(child.meta().latest_run.and_then(|run| run.failure), Some(FailureKind::StepLimit));

    // 角色写的比全局大：全局的上限说了算
    rig.steps.store(3, Ordering::SeqCst);
    rig.script.call("c2", "subagent", json!({"kind": "long"}));
    rig.run(&root, "again").await;
    assert_eq!(rig.read.runs(), 2 + 3, "the global limit of 3 wins over the role's 50");
}

#[tokio::test]
async fn 角色不能自动换接收方_同一个服务下换模型可以() {
    let rig = Rig::new();
    rig.roles.set(vec![
        AgentRole { model_preference: Some(model("test", "narrow")), ..role("same-service") },
        AgentRole { model_preference: Some(model("other", "wide")), ..role("elsewhere") },
        AgentRole { model_preference: Some(model("missing", "x")), ..role("vanished") },
        AgentRole { model_preference: Some(model("test", "wide")), ..role("same-model") },
    ]);
    let root = rig.root();
    let parent_model = root.meta().model.clone();
    assert_eq!(parent_model, Some(model("test", "wide")));

    // 还没发过请求（接收方没记下来）和已经发过请求，判断结果一样
    for round in 0..2 {
        if round == 1 {
            rig.run(&root, "hello").await;
            assert!(root.meta().model_recipient.is_some());
        }
        let meta = root.meta();
        let same = rig.harness.launch_role(&meta, "same-service").unwrap();
        assert_eq!(same.model, Some(model("test", "narrow")));
        assert!(same.notices.is_empty());
        let session = rig.harness.create_role_session(&meta, "call", "s".into(), &same).unwrap();
        assert_eq!(session.meta().model, Some(model("test", "narrow")));
        assert_eq!(session.meta().model_recipient, meta.model_recipient, "the recipient is the parent's, unchanged");

        let away = rig.harness.launch_role(&meta, "elsewhere").unwrap();
        assert_eq!(away.model, None, "another recipient is never switched to automatically");
        assert_eq!(away.notices.len(), 1);
        assert!(away.notices[0].contains("other/wide"));
        let session = rig.harness.create_role_session(&meta, "call", "a".into(), &away).unwrap();
        assert_eq!(session.meta().model, parent_model, "the child keeps the parent's model");
        assert!(session.events().iter().any(
            |e| matches!(&e.kind, EventKind::Notice { level: NoticeLevel::Warn, text } if text.contains("other/wide"))
        ));

        let gone = rig.harness.launch_role(&meta, "vanished").unwrap();
        assert!(gone.model.is_none() && gone.notices.len() == 1);

        let same_model = rig.harness.launch_role(&meta, "same-model").unwrap();
        assert!(
            same_model.model.is_none() && same_model.notices.is_empty(),
            "already the parent's model, nothing to say"
        );
    }
}

#[tokio::test]
async fn 角色不能放宽权限_模式和沙箱只跟父任务() {
    let rig = Rig::new();
    let root = rig.root();
    let mut parent = root.meta();
    for mode in PermissionMode::ALL {
        for sandbox in SandboxMode::ALL {
            parent.permission_mode = mode;
            parent.sandbox_mode = sandbox;
            let general = rig.harness.launch_role(&parent, GENERAL_ROLE).unwrap();
            assert_eq!((general.mode, general.sandbox), (mode, sandbox), "a general child gets what the parent has");
            for id in [EXPLORE_ROLE, REVIEW_ROLE, TEST_ANALYSIS_ROLE] {
                let launch = rig.harness.launch_role(&parent, id).unwrap();
                assert_eq!((launch.mode, launch.sandbox), (PermissionMode::Plan, SandboxMode::ReadOnly), "{id}");
            }
        }
    }
    // 一个自己建的、什么限制都没写的角色，权限也不会比通用角色多
    rig.roles.set(vec![role("plain")]);
    parent.permission_mode = PermissionMode::Ask;
    parent.sandbox_mode = SandboxMode::WorkspaceWrite;
    let plain = rig.harness.launch_role(&parent, "plain").unwrap();
    assert_eq!((plain.mode, plain.sandbox), (PermissionMode::Ask, SandboxMode::WorkspaceWrite));
}

#[tokio::test]
async fn 全局子任务默认模型与跨服务商开关() {
    let dir = std::env::temp_dir().join(format!("djg-submodel-{}", new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let roles = Arc::new(Roles::default());
    roles.set(vec![
        AgentRole { model_preference: Some(model("test", "narrow")), ..role("role-same") },
        AgentRole { model_preference: Some(model("other", "wide")), ..role("role-cross") },
    ]);
    let sub_model = Arc::new(parking_lot::Mutex::new(Some(model("other", "wide"))));
    let allow_cross = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let harness = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers))
        .roles(roles)
        .store(Arc::new(MemoryStore::default()))
        .settings({
            let sub_model = sub_model.clone();
            let allow_cross = allow_cross.clone();
            move || RuntimeSettings {
                default_model: Some(model("test", "wide")),
                subagent_model: sub_model.lock().clone(),
                subagent_allow_cross_provider: allow_cross.load(Ordering::SeqCst),
                auto_title: false,
                ..Default::default()
            }
        })
        .build();

    let root = harness.new_session(dir.clone()).unwrap();
    let parent = root.meta();
    let other_recipient = harness.recipient_for(Some(&model("other", "wide")), None).unwrap();

    // 1. 默认不允许跨服务商：全局子任务模型回退到父任务模型，并给出提示
    let blocked = harness.launch_role(&parent, EXPLORE_ROLE).unwrap();
    assert_eq!(blocked.model, None);
    assert_eq!(blocked.notices.len(), 1);
    assert!(blocked.notices[0].contains("other/wide"));

    // 2. 开启跨服务商开关：内置角色使用全局默认模型，且记录新接收方
    allow_cross.store(true, Ordering::SeqCst);
    let global_child = harness.launch_role(&parent, EXPLORE_ROLE).unwrap();
    assert_eq!(global_child.model, Some(model("other", "wide")));
    assert_eq!(global_child.model_recipient.as_deref(), Some(other_recipient.as_str()));
    assert!(global_child.notices.is_empty());
    let session = harness.create_role_session(&parent, "call", "explore".into(), &global_child).unwrap();
    assert_eq!(session.meta().model, Some(model("other", "wide")));
    assert_eq!(session.meta().model_recipient.as_deref(), Some(other_recipient.as_str()));

    // 3. 角色自带 model_preference 优先于全局默认模型
    let overridden = harness.launch_role(&parent, "role-same").unwrap();
    assert_eq!(overridden.model, Some(model("test", "narrow")));
    assert!(overridden.notices.is_empty());

    // 4. 跨服务商角色偏好在开关打开时也能生效
    let cross_role = harness.launch_role(&parent, "role-cross").unwrap();
    assert_eq!(cross_role.model, Some(model("other", "wide")));
    assert_eq!(cross_role.model_recipient.as_deref(), Some(other_recipient.as_str()));
    assert!(cross_role.notices.is_empty());

    // 5. 关闭全局默认模型后恢复跟随父任务
    *sub_model.lock() = None;
    let inherit = harness.launch_role(&parent, GENERAL_ROLE).unwrap();
    assert_eq!(inherit.model, None);
    assert_eq!(inherit.model_recipient, None);
    assert!(inherit.notices.is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}
