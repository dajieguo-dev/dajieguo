use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::task::Poll;

use djg_core::hook::{Hook, PendingToolCall, ToolGate};
use djg_core::interaction::{AllowScope, ApprovalDecision, Risk};
use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};
use djg_core::schedule::{Schedule, Task};
use djg_core::tool::{Tool, ToolFilter, ToolOutput};
use djg_core::{
    Harness, PermissionMode, ProviderConfig, ProviderQuirks, SandboxMode, SessionPatch, ToolCall, ToolContext,
    ToolEffect, ToolIntent, ToolKind,
};
use djg_plugins::AppPaths;
use djg_plugins::config::ConfigStore;
use djg_plugins::permission::{
    PermissionHook, PermissionPolicy, PolicyEnv, Restriction, ScopeRules, ToolRules, recipient_of,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("djg-plugins-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct StubSandbox;

impl Sandbox for StubSandbox {
    fn name(&self) -> &str {
        "stub"
    }

    fn available(&self) -> bool {
        true
    }

    fn wrap(&self, spec: CommandSpec, _: &SandboxPolicy) -> CommandSpec {
        spec
    }
}

#[derive(Debug)]
enum Gate {
    Allow,
    Deny,
    Ask(Risk, Option<String>),
}

struct Fixture {
    config: Arc<ConfigStore>,
    hook: Arc<PermissionHook>,
    harness: Harness,
    ctx: ToolContext,
    _base: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let base = TempDir::new("perm-rules");
        let workspace = base.0.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = ConfigStore::open(AppPaths::at(base.0.join("data")));
        let hook = Arc::new(PermissionHook::new(config.clone()));
        let harness = Harness::builder(tokio::runtime::Handle::current()).sandbox(Arc::new(StubSandbox)).build();
        let session = harness.new_session(workspace.clone()).unwrap();
        harness
            .update_session(
                &session.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Ask),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let ctx = ToolContext {
            harness: harness.clone(),
            session,
            workspace,
            call_id: "rule-call".into(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Default::default(),
        };
        Self { config, hook, harness, ctx, _base: base }
    }

    fn set_mode(&self, mode: PermissionMode, sandbox: SandboxMode) {
        self.harness
            .update_session(
                &self.ctx.session.id,
                SessionPatch { permission_mode: Some(mode), sandbox_mode: Some(sandbox), ..Default::default() },
            )
            .unwrap();
    }

    async fn run_gate(&self, ctx: &ToolContext, call: &PendingToolCall) -> Gate {
        pipeline(&self.hook, &self.harness, ctx, call).await
    }

    async fn tool_call(&self, kind: ToolKind, name: &str, args: Value, intent: ToolIntent) -> Gate {
        let call =
            PendingToolCall { call: ToolCall { id: "c1".into(), name: name.into(), arguments: args }, kind, intent };
        self.run_gate(&self.ctx, &call).await
    }
}

async fn pipeline(hook: &PermissionHook, harness: &Harness, base_ctx: &ToolContext, call: &PendingToolCall) -> Gate {
    let ctx = ToolContext { cancel: CancellationToken::new(), ..base_ctx.clone() };
    let mut gate = Box::pin(hook.pre_tool(call, &ctx));
    match futures::poll!(gate.as_mut()) {
        Poll::Ready(ToolGate::Allow) => Gate::Allow,
        Poll::Ready(ToolGate::Deny(_)) => Gate::Deny,
        Poll::Pending => {
            let card = harness.interactions().pending_all().into_iter().next();
            let (risk, scope_label) = match card {
                Some(djg_core::PendingInteraction::Approval(a)) => (a.risk, a.scope_label),
                _ => (Risk::Normal, None),
            };
            ctx.cancel.cancel();
            let _ = gate.await;
            Gate::Ask(risk, scope_label)
        }
    }
}

fn pending_call(kind: ToolKind, name: &str, args: Value, paths: Vec<PathBuf>) -> PendingToolCall {
    let mut intent = ToolIntent::new("test");
    for p in paths {
        intent = intent.path(p);
    }
    PendingToolCall { call: ToolCall { id: "p1".into(), name: name.into(), arguments: args }, kind, intent }
}

#[tokio::test]
async fn 读取编辑路径规则与敏感位置边界() {
    let f = Fixture::new();
    let outside_dir = f._base.0.join("outside");
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside_file = outside_dir.join("a.txt");
    std::fs::write(&outside_file, "ok").unwrap();
    // 父目录真实存在、目标经 .. 回到外部目录时仍按归一化后的真实路径匹配。
    let via_dotdot = f.ctx.workspace.join("..").join("outside/a.txt");

    f.config.update(|c| c.permissions.deny = vec![format!("read:{}", outside_dir.display())]).unwrap();
    assert!(matches!(
        f.tool_call(ToolKind::Read, "read", json!({}), ToolIntent::new("r").path(via_dotdot.clone())).await,
        Gate::Deny
    ));
    // 同前缀的兄弟目录名不能被误判为命中目录规则。
    let sibling = f._base.0.join("outside-sibling/a.txt");
    f.config.update(|c| c.permissions.deny = vec![format!("read:{}", outside_dir.display())]).unwrap();
    assert!(matches!(
        f.tool_call(ToolKind::Read, "read", json!({}), ToolIntent::new("r").path(sibling.clone())).await,
        Gate::Ask(Risk::High, Some(_))
    ));

    // 交互模式下 allow read 放行目录外读取；Auto 下工作区外读取默认拒绝但允许规则可放行。
    f.config
        .update(|c| {
            c.permissions.deny.clear();
            c.permissions.allow = vec![format!("read:{}", outside_dir.display())];
        })
        .unwrap();
    assert!(matches!(
        f.tool_call(ToolKind::Read, "read", json!({}), ToolIntent::new("r").path(outside_file.clone())).await,
        Gate::Allow
    ));
    f.set_mode(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(ToolKind::Read, "read", json!({}), ToolIntent::new("r").path(outside_file.clone())).await,
        Gate::Allow
    ));

    // 数据目录凭据文件直接拒绝，其他敏感子目录在交互确认模式下高风险询问、Auto 下拒绝。
    let cred_path = f.config.paths().home.join("credentials.json");
    f.set_mode(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(ToolKind::Read, "read", json!({}), ToolIntent::new("r").path(cred_path)).await,
        Gate::Deny
    ));
    let session_file = f.config.paths().home.join("sessions/x.jsonl");
    assert!(matches!(
        f.tool_call(ToolKind::Read, "read", json!({}), ToolIntent::new("r").path(session_file.clone())).await,
        Gate::Ask(Risk::High, None)
    ));
    f.set_mode(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(ToolKind::Read, "read", json!({}), ToolIntent::new("r").path(session_file)).await,
        Gate::Deny
    ));

    // 工作区外编辑与 .git 保护位置。
    let outside_edit = outside_dir.join("new.txt");
    f.config.update(|c| c.permissions.allow = vec![]).unwrap();
    f.set_mode(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(ToolKind::Edit, "edit", json!({}), ToolIntent::new("e").path(outside_edit.clone())).await,
        Gate::Ask(Risk::High, Some(_))
    ));
    f.config.update(|c| c.permissions.allow = vec![format!("edit:{}", outside_dir.display())]).unwrap();
    assert!(matches!(
        f.tool_call(ToolKind::Edit, "edit", json!({}), ToolIntent::new("e").path(outside_edit.clone())).await,
        Gate::Allow
    ));
    f.set_mode(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(ToolKind::Edit, "edit", json!({}), ToolIntent::new("e").path(outside_edit.clone())).await,
        Gate::Allow
    ));
    f.config.update(|c| c.permissions.allow = vec![]).unwrap();
    assert!(matches!(
        f.tool_call(ToolKind::Edit, "edit", json!({}), ToolIntent::new("e").path(outside_edit)).await,
        Gate::Deny
    ));

    let hook_file = f.ctx.workspace.join(".git/hooks/pre-commit");
    f.set_mode(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(ToolKind::Edit, "edit", json!({}), ToolIntent::new("e").path(hook_file.clone())).await,
        Gate::Ask(Risk::High, None)
    ));
    f.set_mode(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(ToolKind::Edit, "edit", json!({}), ToolIntent::new("e").path(hook_file)).await,
        Gate::Deny
    ));

    // 只读沙箱与规划模式禁止编辑（禁止规则优先于模式）。
    f.set_mode(PermissionMode::AutoEdit, SandboxMode::ReadOnly);
    assert!(matches!(
        f.tool_call(ToolKind::Edit, "edit", json!({}), ToolIntent::new("e").path(f.ctx.workspace.join("a"))).await,
        Gate::Deny
    ));
    f.config.update(|c| c.permissions.deny = vec![format!("edit:{}", outside_dir.display())]).unwrap();
    assert!(matches!(
        f.tool_call(ToolKind::Edit, "edit", json!({}), ToolIntent::new("e").path(outside_dir.join("denied.txt"))).await,
        Gate::Deny
    ));
}

#[tokio::test]
async fn 联网与浏览器域名规则内网限制及无人值守覆盖() {
    let f = Fixture::new();
    f.config.update(|c| c.permissions.allow = vec!["fetch:Example.COM".into()]).unwrap();

    for url in ["https://example.com/a", "https://sub.example.com/a", "https://EXAMPLE.COM./a"] {
        assert!(
            matches!(
                f.tool_call(ToolKind::Fetch, "web_fetch", json!({"url": url}), ToolIntent::new("u")).await,
                Gate::Allow
            ),
            "{url} 应命中允许域名"
        );
    }
    for url in ["https://notexample.com/", "https://example.com.evil.invalid/"] {
        assert!(
            matches!(
                f.tool_call(ToolKind::Fetch, "web_fetch", json!({"url": url}), ToolIntent::new("u")).await,
                Gate::Ask(Risk::Normal, Some(_))
            ),
            "{url} 不应被域名后缀欺骗"
        );
    }

    // 显式 fetch 允许规则在交互模式下也能放行内网；无人值守下内网仍拒绝。
    f.config.update(|c| c.permissions.allow = vec!["fetch:127.0.0.1".into(), "fetch:localhost".into()]).unwrap();
    assert!(matches!(
        f.tool_call(ToolKind::Fetch, "web_fetch", json!({"url": "http://127.0.0.1:8080/"}), ToolIntent::new("u")).await,
        Gate::Allow
    ));

    let mut task = Task::new("net-task", "prompt", Schedule::Every { minutes: 10 }, 0);
    task.allow_network = true;
    task.permission_mode = PermissionMode::Auto;
    task.sandbox_mode = SandboxMode::WorkspaceWrite;
    let session = f.harness.new_scheduled_session(f.ctx.workspace.clone(), &task, "r".into()).unwrap();
    let scheduled_ctx = ToolContext { session, ..f.ctx.clone() };
    for url in ["http://127.0.0.1:8080/", "http://localhost/", "http://2130706433/", "http://[::1]/"] {
        let call = pending_call(ToolKind::Fetch, "web_fetch", json!({"url": url}), vec![]);
        assert!(matches!(f.run_gate(&scheduled_ctx, &call).await, Gate::Deny), "无人值守内网访问应拒绝：{url}");
    }

    // 域名禁止规则在 Auto 模式下也优先生效。
    f.config.update(|c| c.permissions.deny = vec!["fetch:blocked.example".into()]).unwrap();
    f.set_mode(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(
            ToolKind::Fetch,
            "web_fetch",
            json!({"url": "https://sub.blocked.example/x"}),
            ToolIntent::new("u")
        )
        .await,
        Gate::Deny
    ));

    // 浏览器导航（含 batch 子步骤）命中 fetch 禁止规则；纯只读 batch 放行；eval_js 高风险。
    f.config.update(|c| c.permissions.deny = vec!["fetch:deny.example".into()]).unwrap();
    f.set_mode(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
    for args in [
        json!({"action":"navigate","url":"sub.deny.example/page"}),
        json!({"backend":"chrome","action":"navigate","url":"sub.deny.example/page"}),
        json!({"action":"open_tab","url":"deny.example:3000"}),
    ] {
        assert!(matches!(f.tool_call(ToolKind::Browser, "browser", args, ToolIntent::new("b")).await, Gate::Deny));
    }
    for args in [
        json!({"action":"screenshot"}),
        json!({"action":"batch","steps":[{"action":"snapshot"},{"action":"screenshot"}]}),
        json!({"backend":"edge","action":"resume","tab_id":42}),
        json!({"backend":"chrome","action":"screenshot"}),
    ] {
        assert!(matches!(
            f.tool_call(ToolKind::Browser, "browser", args, ToolIntent::new("b")).await,
            Gate::Ask(Risk::High, None)
        ));
    }
    assert!(matches!(
        f.tool_call(
            ToolKind::Browser,
            "browser",
            json!({"action": "batch", "steps": [
                {"action": "snapshot"},
                {"action": "navigate", "url": "https://sub.deny.example/page"}
            ]}),
            ToolIntent::new("b")
        )
        .await,
        Gate::Deny
    ));
    assert!(matches!(
        f.tool_call(
            ToolKind::Browser,
            "browser",
            json!({"action": "batch", "steps": [{"action": "snapshot"}, {"action": "console_logs"}]}),
            ToolIntent::new("b")
        )
        .await,
        Gate::Allow
    ));
    assert!(matches!(
        f.tool_call(
            ToolKind::Browser,
            "browser",
            json!({"action": "batch", "steps": [{"action": "snapshot"}, {"action": "eval_js"}]}),
            ToolIntent::new("b")
        )
        .await,
        Gate::Ask(Risk::High, None)
    ));
    f.set_mode(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(
            ToolKind::Browser,
            "browser",
            json!({"action":"resume","backend":"chrome","tab_id":42}),
            ToolIntent::new("b")
        )
        .await,
        Gate::Deny
    ));
    f.set_mode(PermissionMode::Plan, SandboxMode::WorkspaceWrite);
    assert!(matches!(
        f.tool_call(ToolKind::Browser, "browser", json!({"action": "snapshot"}), ToolIntent::new("b")).await,
        Gate::Deny
    ));
}

#[tokio::test]
async fn 电脑操作会话授权不扩散到截屏与全局禁止() {
    let f = Fixture::new();
    f.set_mode(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
    let click = pending_call(ToolKind::Computer, "computer", json!({"action": "click"}), vec![]);
    assert!(matches!(f.run_gate(&f.ctx, &click).await, Gate::Ask(Risk::High, Some(_))));

    // 走一次真实审批选择「本会话允许」，之后 click 不再问，但 screenshot 每次仍问。
    let ctx = ToolContext { cancel: CancellationToken::new(), ..f.ctx.clone() };
    let hook = f.hook.clone();
    let call = click.clone();
    let waiting = tokio::spawn(async move { hook.pre_tool(&call, &ctx).await });
    let mut approved = false;
    for _ in 0..200 {
        if let Some(card) = f.harness.interactions().pending_all().into_iter().next() {
            assert!(f.harness.interactions().resolve_approval(card.id(), ApprovalDecision::Allow(AllowScope::Session)));
            approved = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(approved, "应出现电脑操作审批卡片");
    let gate = tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await.unwrap().unwrap();
    assert!(matches!(gate, ToolGate::Allow));

    assert!(matches!(f.run_gate(&f.ctx, &click).await, Gate::Allow));
    let screenshot = pending_call(ToolKind::Computer, "computer", json!({"action": "screenshot"}), vec![]);
    assert!(matches!(f.run_gate(&f.ctx, &screenshot).await, Gate::Ask(Risk::High, None)));

    // 即使配置 allow 里手写 computer:use，也不替代会话授权（每次新规则校验仍问截图以外的行为由会话规则决定）；
    // deny 的 computer:use 则始终拒绝。
    f.config.update(|c| c.permissions.deny = vec![" computer:use ".into()]).unwrap();
    assert!(matches!(f.run_gate(&f.ctx, &click).await, Gate::Deny));

    // 子任务与无人值守均拒绝电脑操作。
    f.config.update(|c| c.permissions.deny.clear()).unwrap();
    let child_ctx = ToolContext { depth: 1, ..f.ctx.clone() };
    assert!(matches!(f.run_gate(&child_ctx, &click).await, Gate::Deny));
}

#[tokio::test]
async fn 无外部工具宿主时拒绝外部工具与代理入口() {
    let f = Fixture::new();
    f.set_mode(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
    for (name, args) in [
        ("mcp__demo__echo", json!({})),
        (djg_plugins::mcp::MCP_CALL_NAME, json!({"tool": "mcp__demo__echo", "arguments": {}})),
        (djg_plugins::mcp::MCP_CALL_NAME, json!({"tool": 42})),
    ] {
        assert!(
            matches!(f.tool_call(ToolKind::Mcp, name, args, ToolIntent::new("m")).await, Gate::Deny),
            "{name} 无宿主必须拒绝"
        );
    }
}

struct DummyTool {
    name: &'static str,
    kind: ToolKind,
}

#[async_trait::async_trait]
impl Tool for DummyTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> String {
        "dummy".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn kind(&self) -> ToolKind {
        self.kind
    }

    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("ok")
    }
}

#[test]
fn 工具规则与范围规则的检查及可见性一致() {
    let meta_dir = TempDir::new("scope-meta");
    let meta = {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let harness = Harness::builder(rt.handle().clone()).build();
        let session = harness.new_session(meta_dir.0.join("ws")).unwrap();
        session.meta()
    };
    let env =
        PolicyEnv::draft(PermissionMode::Ask, SandboxMode::WorkspaceWrite, PathBuf::from("/tmp"), false, true, true);

    let rules = ToolRules {
        only: Some(["read".to_string(), "mcp_call".to_string()].into()),
        deny: BTreeSet::from(["mcp__demo__write".to_string()]),
        confirm: BTreeSet::from(["read".to_string()]),
    };
    let read_tool = DummyTool { name: "read", kind: ToolKind::Read };
    let edit_tool = DummyTool { name: "edit", kind: ToolKind::Edit };
    assert!(ToolFilter::allows(&rules, &read_tool, &meta));
    assert!(!ToolFilter::allows(&rules, &edit_tool, &meta));

    let read_call = pending_call(ToolKind::Read, "read", json!({}), vec![]);
    assert!(matches!(rules.check(&read_call, &env), Restriction::Confirm(_)));

    // mcp_call 代理入口必须同时满足入口与目标别名限制。
    let allowed_alias = pending_call(
        ToolKind::Mcp,
        djg_plugins::mcp::MCP_CALL_NAME,
        json!({"tool": "mcp__demo__read", "arguments": {}}),
        vec![],
    );
    let only_mcp_call =
        ToolRules { only: Some([djg_plugins::mcp::MCP_CALL_NAME.to_string()].into()), ..Default::default() };
    assert!(matches!(only_mcp_call.check(&allowed_alias, &env), Restriction::Deny(_)));

    let deny_alias = ToolRules {
        deny: BTreeSet::from(["mcp__demo__write".to_string()]),
        only: None,
        confirm: BTreeSet::from(["mcp__demo__write".to_string()]),
    };
    let write_alias =
        pending_call(ToolKind::Mcp, djg_plugins::mcp::MCP_CALL_NAME, json!({"tool": "mcp__demo__write"}), vec![]);
    assert!(matches!(deny_alias.check(&write_alias, &env), Restriction::Deny(_)));
    assert_eq!(rules.revision(), rules.revision());

    // ScopeRules：可写路径相对工作区解析，空路径拒绝，命令因无法落实文件级限制而 fail-closed。
    let ws = env.workspace.clone();
    let scope = ScopeRules {
        writable_paths: Some(vec![PathBuf::from("src")]),
        allowed_hosts: Some(BTreeSet::from(["Example.com.".into(), "  ".into()])),
        forbid_interaction: true,
    };
    let edit_in = pending_call(ToolKind::Edit, "edit", json!({}), vec![ws.join("src/lib.rs")]);
    assert!(matches!(scope.check(&edit_in, &env), Restriction::Inherit));
    let edit_out = pending_call(ToolKind::Edit, "edit", json!({}), vec![ws.join("src-other/a.rs")]);
    assert!(matches!(scope.check(&edit_out, &env), Restriction::Deny(_)));
    let edit_empty = pending_call(ToolKind::Edit, "edit", json!({}), vec![]);
    assert!(matches!(scope.check(&edit_empty, &env), Restriction::Deny(_)));

    let fetch_sub = pending_call(ToolKind::Fetch, "web_fetch", json!({"url": "https://api.example.com/x"}), vec![]);
    assert!(matches!(scope.check(&fetch_sub, &env), Restriction::Inherit));
    let fetch_evil = pending_call(ToolKind::Fetch, "web_fetch", json!({"url": "https://example.com.evil/x"}), vec![]);
    assert!(matches!(scope.check(&fetch_evil, &env), Restriction::Deny(_)));
    let fetch_invalid = pending_call(ToolKind::Fetch, "web_fetch", json!({"url": "not-a-url"}), vec![]);
    assert!(matches!(scope.check(&fetch_invalid, &env), Restriction::Deny(_)));

    let exec = pending_call(ToolKind::Execute, "bash", json!({"command": "ls"}), vec![]);
    assert!(matches!(scope.check(&exec, &env), Restriction::Deny(_)));
    let ro_env = PolicyEnv { sandbox_mode: SandboxMode::ReadOnly, ..env.clone() };
    let only_paths = ScopeRules { writable_paths: Some(vec![ws.join("src")]), ..Default::default() };
    assert!(matches!(only_paths.check(&exec, &ro_env), Restriction::Inherit));

    for kind in [ToolKind::Computer, ToolKind::Browser, ToolKind::Mcp] {
        let call = pending_call(kind, "x", json!({}), vec![]);
        assert!(matches!(scope.check(&call, &env), Restriction::Deny(_)), "{kind:?} 无法收窄副作用应拒绝");
    }
    let ask_user = pending_call(ToolKind::Other, "ask_user_question", json!({}), vec![]);
    assert!(matches!(scope.check(&ask_user, &env), Restriction::Deny(_)));

    let scope_tool_filter =
        ScopeRules { writable_paths: Some(vec![]), allowed_hosts: Some(BTreeSet::new()), forbid_interaction: true };
    assert!(!ToolFilter::allows(&scope_tool_filter, &edit_tool, &meta));
    let fetch_tool = DummyTool { name: "web_fetch", kind: ToolKind::Fetch };
    assert!(!ToolFilter::allows(&scope_tool_filter, &fetch_tool, &meta));
    let ask_tool = DummyTool { name: "ask_user_question", kind: ToolKind::Other };
    assert!(!ToolFilter::allows(&scope_tool_filter, &ask_tool, &meta));
    assert!(ToolFilter::allows(&scope_tool_filter, &read_tool, &meta));

    // 自定义 Interactive effect 也被 forbid_interaction 隐藏。
    struct InteractiveTool;
    #[async_trait::async_trait]
    impl Tool for InteractiveTool {
        fn name(&self) -> &str {
            "custom_prompt"
        }
        fn description(&self) -> String {
            String::new()
        }
        fn parameters(&self) -> Value {
            json!({})
        }
        fn kind(&self) -> ToolKind {
            ToolKind::Other
        }
        fn extra_effects(&self) -> &[ToolEffect] {
            &[ToolEffect::Interactive]
        }
        async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
            ToolOutput::ok("")
        }
    }
    assert!(!ToolFilter::allows(&scope_tool_filter, &InteractiveTool, &meta));
}

#[tokio::test]
async fn 能力摘要草稿环境与会话元数据及接收方脱敏() {
    let f = Fixture::new();
    let mut env =
        PolicyEnv::draft(PermissionMode::Ask, SandboxMode::WorkspaceWrite, f.ctx.workspace.clone(), false, true, true);
    assert!(!env.child && !env.unattended && env.root.is_empty());
    let summary = f.hook.summarize(&env, Default::default());
    assert_eq!(summary.command_network.verdict, djg_core::capability::Verdict::Allow);
    assert_eq!(summary.command_isolation.verdict, djg_core::capability::Verdict::Depends);

    env.sandbox_available = false;
    let no_sb = f.hook.summarize(&env, Default::default());
    assert_eq!(no_sb.command_isolation.verdict, djg_core::capability::Verdict::Deny);
    assert_eq!(no_sb.command_network.verdict, djg_core::capability::Verdict::Deny);
    assert_ne!(summary.policy_revision, no_sb.policy_revision);

    // 定时任务元数据映射：network_allowed 跟随 scheduled_network。
    let mut task = Task::new("meta-task", "prompt", Schedule::Every { minutes: 5 }, 0);
    task.allow_network = false;
    let session = f.harness.new_scheduled_session(f.ctx.workspace.clone(), &task, "r".into()).unwrap();
    let mut meta = session.meta();
    assert!(meta.is_scheduled());
    let env_off = PolicyEnv::for_meta(&meta, true);
    assert!(env_off.unattended && !env_off.network_allowed && !env_off.child);
    assert_eq!(env_off.root, meta.root_id());
    meta.scheduled_network = true;
    let env_on = PolicyEnv::for_meta(&meta, true);
    assert!(env_on.network_allowed);

    let provider = |base_url: &str| ProviderConfig {
        id: "p".into(),
        name: "Provider X".into(),
        protocol: "openai-chat".into(),
        base_url: base_url.into(),
        api_key: Some("sk-secret".into()),
        api_key_env: None,
        headers: Default::default(),
        model_headers: Default::default(),
        keys: vec![],
        models: vec![],
        quirks: ProviderQuirks::default(),
        local: false,
    };
    let remote = recipient_of(&provider("https://User:Pass@Example.COM:8443/v1?api_key=secret#frag"));
    assert_eq!(remote.label, "Provider X");
    assert_eq!(remote.host, "example.com");
    assert!(!remote.local);

    let local = recipient_of(&provider("http://127.0.0.1:11434/v1"));
    assert_eq!(local.host, "127.0.0.1");
    assert!(local.local);

    let invalid = recipient_of(&provider("not a url"));
    assert_eq!(invalid.host, "");
    assert!(!invalid.local);
}
