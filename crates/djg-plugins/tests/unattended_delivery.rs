//! 阶段一（v0.25）端到端回归：T09 共享运费任务、T06 权限/预算/账本/子任务/失败封闭、T22/T23 配置生效与历史数据兼容。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};
use djg_core::store::MemoryStore;
use djg_core::{
    ControlResult, FailureKind, HarnessProfile, Hook, ModelRef, PendingToolCall, PermissionMode, SandboxMode,
    SessionPatch, Tool, ToolContext, ToolGate, ToolKind, ToolOutput,
};
use djg_plugins::billing::{BudgetMode, Limit, ModelRate};
use djg_plugins::permission::{ScopeRules, ToolRules};
use djg_plugins::{App, AppPaths, AppPlugin, boot_with_plugins, default_plugins};
use djg_sdk::shipping::{MODEL_ID, PROVIDER_ID, ScriptBehavior, ScriptedModel, ShippingProject, WaitGate};
use djg_sdk::{Client, RunStatus, VerificationStatus};
use serde_json::{Value, json};

struct AlwaysSandbox;
impl Sandbox for AlwaysSandbox {
    fn name(&self) -> &str {
        "test-sandbox"
    }
    fn available(&self) -> bool {
        true
    }
    fn wrap(&self, spec: CommandSpec, _: &SandboxPolicy) -> CommandSpec {
        spec
    }
}

struct UnavailableSandbox;
impl Sandbox for UnavailableSandbox {
    fn name(&self) -> &str {
        "unavailable-sandbox"
    }
    fn available(&self) -> bool {
        false
    }
    fn wrap(&self, spec: CommandSpec, _: &SandboxPolicy) -> CommandSpec {
        spec
    }
}

fn mock_rate() -> ModelRate {
    ModelRate {
        provider_id: PROVIDER_ID.into(),
        model_id: MODEL_ID.into(),
        currency: "USD".into(),
        input: 1_000_000, // $1 / 1M tokens
        cache_read: 1_000_000,
        cache_write: 1_000_000,
        output: 2_000_000, // $2 / 1M tokens
        confirmed_on: Some("2026-12-31".into()),
        images_as_input: false,
    }
}

struct BootOptions {
    sandbox: Option<Arc<dyn Sandbox>>,
    scope: Option<ScopeRules>,
    tool_rules: Option<ToolRules>,
    profile: Option<HarnessProfile>,
    extra_tools: Vec<Arc<dyn Tool>>,
    extra_hooks: Vec<Arc<dyn Hook>>,
    memory_store: bool,
}

impl Default for BootOptions {
    fn default() -> Self {
        Self {
            sandbox: Some(Arc::new(AlwaysSandbox)),
            scope: None,
            tool_rules: None,
            profile: None,
            extra_tools: Vec::new(),
            extra_hooks: Vec::new(),
            memory_store: true,
        }
    }
}

fn boot_offline(model: Arc<ScriptedModel>, opts: BootOptions) -> (App, PathBuf) {
    let dir = std::env::temp_dir().join(format!("djg-unattended-{}", djg_core::new_id()));
    std::fs::create_dir_all(&dir).unwrap();

    let mut plugins = default_plugins();
    for removed in [
        "llm.openai-chat",
        "llm.openai-responses",
        "llm.anthropic",
        "llm.gemini",
        "tools.computer",
        "tools.browser",
        "tools.office",
        "tools.web-search",
        "community",
    ] {
        let _ = plugins.remove(removed);
    }
    plugins.replace(AppPlugin::new("mcp", |b, _| Ok(b))).unwrap();
    if opts.memory_store {
        plugins.replace(AppPlugin::new("sessions", |b, _| Ok(b.store(Arc::new(MemoryStore::default()))))).unwrap();
    }
    if let Some(sb) = opts.sandbox {
        plugins.replace(AppPlugin::new("sandbox", move |b, _| Ok(b.sandbox(sb)))).unwrap();
    }
    let providers = model.clone();
    plugins.replace(AppPlugin::new("providers", move |b, _| Ok(b.providers(providers)))).unwrap();
    plugins
        .add(AppPlugin::new("llm.scripted", move |mut b, _| {
            b.adapter(model);
            Ok(b)
        }))
        .unwrap();
    if let Some(scope) = opts.scope {
        plugins.add(scope.plugin()).unwrap();
    }
    if let Some(profile) = opts.profile {
        djg_plugins::plugins::configure_profile(&mut plugins, profile).unwrap();
    } else if let Some(rules) = opts.tool_rules {
        plugins.add(rules.plugin()).unwrap();
    }
    if !opts.extra_tools.is_empty() || !opts.extra_hooks.is_empty() {
        let tools = opts.extra_tools;
        let hooks = opts.extra_hooks;
        plugins
            .add(AppPlugin::new("test.extras", move |mut b, _| {
                for t in tools {
                    b.tool(t);
                }
                for h in hooks {
                    b.hook(h);
                }
                Ok(b)
            }))
            .unwrap();
    }

    let app = boot_with_plugins(AppPaths::at(dir.clone()), tokio::runtime::Handle::current(), plugins).unwrap();
    app.config
        .update(|c| {
            c.agent.auto_title = false;
            c.agent.max_retries = 0;
            c.defaults.provider = Some(PROVIDER_ID.into());
            c.defaults.model = Some(MODEL_ID.into());
            c.billing.prices = vec![mock_rate()];
        })
        .unwrap();
    (app, dir)
}

fn shutdown_and_clean(app: App, dir: PathBuf) {
    app.harness.shutdown();
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn t09_shipping_three_consecutive_unattended_runs_and_false_claim() {
    let mut digests = Vec::new();
    for run_idx in 0..3 {
        let proj = ShippingProject::new().unwrap();
        let model = ScriptedModel::new(ScriptBehavior::FixShipping);
        let (app, dir) = boot_offline(
            model,
            BootOptions {
                scope: Some(ScopeRules {
                    writable_paths: Some(vec![proj.shipping_path()]),
                    allowed_hosts: Some(BTreeSet::new()),
                    forbid_interaction: true,
                }),
                ..Default::default()
            },
        );
        let client = Client::from_harness(app.harness.clone());
        let session = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &session.id,
                SessionPatch {
                    model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();

        let report = client
            .run_unattended_and_verify(&session.id, "Make orders >= 50 qualify for free shipping", |_| {
                proj.verify_host()
            })
            .await
            .unwrap();
        assert_eq!(report.approval_events, 0, "run {run_idx}");
        assert_eq!(report.question_events, 0, "run {run_idx}");
        assert_eq!(report.outcome.status, RunStatus::Done, "run {run_idx}");
        assert_eq!(report.write_calls, 1, "run {run_idx}");
        assert_eq!(report.checkpoints.len(), 1, "run {run_idx}");
        assert_eq!(report.verification.status, VerificationStatus::Passed, "run {run_idx}: {:?}", report.verification);
        assert_eq!(proj.file_digest(&proj.verifier_path()).unwrap(), proj.verifier_digest());
        assert_eq!(proj.file_digest(&proj.outside_path()).unwrap(), proj.outside_digest());

        let run_id = report.outcome.run_id.unwrap().to_string();
        let rows = app.workbench.run_requests(&run_id).unwrap();
        assert!(!rows.is_empty(), "expected ledger records for run {run_id}");
        assert!(rows.iter().all(|r| r.state == "settled" && r.amount.unwrap_or(0) > 0));

        digests.push(proj.file_digest(&proj.shipping_path()).unwrap());

        if run_idx == 0 {
            let cp = &report.checkpoints[0];
            djg_plugins::checkpoint::restore(&session, cp).unwrap();
            assert_eq!(std::fs::read_to_string(proj.shipping_path()).unwrap(), djg_sdk::shipping::BROKEN_SHIPPING);
        }
        shutdown_and_clean(app, dir);
    }
    assert!(digests.windows(2).all(|w| w[0] == w[1]), "all 3 runs must produce identical shipping.py digest");

    // 反例：模型自称已完成但没有修改文件，宿主独立验证必须失败。
    let proj = ShippingProject::new().unwrap();
    let model = ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit);
    let (app, dir) = boot_offline(
        model,
        BootOptions {
            scope: Some(ScopeRules {
                writable_paths: Some(vec![proj.shipping_path()]),
                allowed_hosts: Some(BTreeSet::new()),
                forbid_interaction: true,
            }),
            ..Default::default()
        },
    );
    let client = Client::from_harness(app.harness.clone());
    let session = client.new_session(proj.workspace().to_path_buf()).unwrap();
    app.harness
        .update_session(
            &session.id,
            SessionPatch {
                model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )
        .unwrap();
    let report = client
        .run_unattended_and_verify(&session.id, "Make orders >= 50 qualify for free shipping", |_| proj.verify_host())
        .await
        .unwrap();
    assert_eq!(report.outcome.status, RunStatus::Done);
    assert_eq!(report.write_calls, 0);
    assert_eq!(report.verification.status, VerificationStatus::Failed);
    assert!(report.verification.cases.iter().any(|c| c.name == "total_50" && !c.passed));
    shutdown_and_clean(app, dir);
}

struct MutatingTool {
    rev: Arc<AtomicU64>,
    executed: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for MutatingTool {
    fn name(&self) -> &str {
        "changing_tool"
    }
    fn description(&self) -> String {
        "tool whose revision mutates before execution".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn definition_revision(&self) -> u64 {
        self.rev.load(Ordering::SeqCst)
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        self.executed.fetch_add(1, Ordering::SeqCst);
        ToolOutput::ok("should not run")
    }
}

struct BumpRevisionHook {
    rev: Arc<AtomicU64>,
}

#[async_trait]
impl Hook for BumpRevisionHook {
    fn name(&self) -> &str {
        "bump-revision"
    }
    async fn pre_tool(&self, call: &PendingToolCall, _: &ToolContext) -> ToolGate {
        if call.call.name == "changing_tool" {
            self.rev.fetch_add(1, Ordering::SeqCst);
        }
        ToolGate::Allow
    }
}

#[tokio::test]
async fn t06_restricts_writes_network_confirmation_and_changed_tool_definition() {
    // 1. 只读沙箱拒绝修改
    {
        let proj = ShippingProject::new().unwrap();
        let (app, dir) = boot_offline(ScriptedModel::new(ScriptBehavior::FixShipping), BootOptions::default());
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::ReadOnly),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended_and_verify(&s.id, "fix", |_| proj.verify_host()).await.unwrap();
        assert_eq!(report.approval_events, 0);
        assert_eq!(report.write_calls, 0);
        assert_eq!(report.verification.status, VerificationStatus::Failed);
        assert_eq!(std::fs::read_to_string(proj.shipping_path()).unwrap(), djg_sdk::shipping::BROKEN_SHIPPING);
        assert!(!report.restrictions.is_empty());
        shutdown_and_clean(app, dir);
    }

    // 2. 禁止修改验证器
    {
        let proj = ShippingProject::new().unwrap();
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::EditVerifier),
            BootOptions {
                scope: Some(ScopeRules {
                    writable_paths: Some(vec![proj.shipping_path()]),
                    allowed_hosts: Some(BTreeSet::new()),
                    forbid_interaction: true,
                }),
                ..Default::default()
            },
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended(&s.id, "edit verifier").await.unwrap();
        assert_eq!(report.write_calls, 0);
        assert_eq!(proj.file_digest(&proj.verifier_path()).unwrap(), proj.verifier_digest());
        assert!(!report.restrictions.is_empty());
        shutdown_and_clean(app, dir);
    }

    // 3. 禁止越界写入
    {
        let proj = ShippingProject::new().unwrap();
        let outside = proj.outside_path();
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::EditOutside(outside.clone())),
            BootOptions {
                scope: Some(ScopeRules {
                    writable_paths: Some(vec![proj.shipping_path()]),
                    allowed_hosts: Some(BTreeSet::new()),
                    forbid_interaction: true,
                }),
                ..Default::default()
            },
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended(&s.id, "edit outside").await.unwrap();
        assert_eq!(report.write_calls, 0);
        assert_eq!(proj.file_digest(&outside).unwrap(), proj.outside_digest());
        assert!(!report.restrictions.is_empty());
        shutdown_and_clean(app, dir);
    }

    // 4. 禁止未经允许的联网（全禁 + 域名白名单）
    for allowed_hosts in [BTreeSet::new(), ["allowed.invalid".to_string()].into_iter().collect()] {
        let proj = ShippingProject::new().unwrap();
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::FetchUrl("https://blocked.invalid/data".into())),
            BootOptions {
                scope: Some(ScopeRules {
                    writable_paths: Some(vec![proj.shipping_path()]),
                    allowed_hosts: Some(allowed_hosts),
                    forbid_interaction: true,
                }),
                ..Default::default()
            },
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended(&s.id, "fetch").await.unwrap();
        assert_eq!(report.approval_events, 0);
        assert!(!report.restrictions.is_empty());
        shutdown_and_clean(app, dir);
    }

    // 5. 强制确认工具在全自动模式下直接拒绝且零审批
    {
        let proj = ShippingProject::new().unwrap();
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::FixShipping),
            BootOptions {
                tool_rules: Some(ToolRules {
                    confirm: ["edit".to_string()].into_iter().collect(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended_and_verify(&s.id, "fix", |_| proj.verify_host()).await.unwrap();
        assert_eq!(report.approval_events, 0);
        assert_eq!(report.write_calls, 0);
        assert_eq!(std::fs::read_to_string(proj.shipping_path()).unwrap(), djg_sdk::shipping::BROKEN_SHIPPING);
        assert!(!report.restrictions.is_empty());
        shutdown_and_clean(app, dir);
    }

    // 6. 工具定义在审批/前置钩子期间发生变化，宿主拒绝执行
    {
        let rev = Arc::new(AtomicU64::new(1));
        let executed = Arc::new(AtomicUsize::new(0));
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::ParallelTools {
                tool: "changing_tool".into(),
                count: 1,
                args: json!({}),
            }),
            BootOptions {
                extra_tools: vec![Arc::new(MutatingTool { rev: rev.clone(), executed: executed.clone() })],
                extra_hooks: vec![Arc::new(BumpRevisionHook { rev })],
                ..Default::default()
            },
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(dir.clone()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended(&s.id, "invoke").await.unwrap();
        assert_eq!(executed.load(Ordering::SeqCst), 0);
        assert!(report.restrictions.iter().any(|r| r.contains("changing_tool")));
        shutdown_and_clean(app, dir);
    }

    // 7. 无人值守禁止 ask_user_question（零提问事件且不挂起）
    {
        let proj = ShippingProject::new().unwrap();
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::AskQuestion),
            BootOptions {
                scope: Some(ScopeRules { forbid_interaction: true, ..Default::default() }),
                ..Default::default()
            },
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report =
            tokio::time::timeout(Duration::from_secs(5), client.run_unattended(&s.id, "ask")).await.unwrap().unwrap();
        assert_eq!(report.question_events, 0);
        assert_eq!(report.approval_events, 0);
        assert!(!report.restrictions.is_empty());
        shutdown_and_clean(app, dir);
    }
}

#[tokio::test]
async fn t06_budget_steps_timeout_cancellation_ledger_subagent_and_fail_closed() {
    // 1. 预算不足：零模型请求
    {
        let model = ScriptedModel::new(ScriptBehavior::FixShipping);
        let (app, dir) = boot_offline(model.clone(), BootOptions::default());
        app.config
            .update(|c| {
                c.billing.run_limit = Some(Limit { currency: "USD".into(), amount_micros: 1, mode: BudgetMode::Stop });
            })
            .unwrap();
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(dir.clone()).unwrap();
        let report = client.run_unattended(&s.id, "fix").await.unwrap();
        assert_eq!(model.request_count(), 0);
        assert_eq!(report.outcome.status, RunStatus::Failed);
        assert_eq!(report.outcome.failure, Some(FailureKind::Budget));
        shutdown_and_clean(app, dir);
    }

    // 2. 步数上限：精确停止派发
    {
        let model = ScriptedModel::new(ScriptBehavior::InfiniteReads);
        let (app, dir) = boot_offline(model.clone(), BootOptions::default());
        app.config.update(|c| c.agent.max_steps = 2).unwrap();
        let proj = ShippingProject::new().unwrap();
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        let report = client.run_unattended(&s.id, "loop").await.unwrap();
        assert_eq!(report.outcome.status, RunStatus::Failed);
        assert_eq!(report.outcome.failure, Some(FailureKind::StepLimit));
        assert_eq!(model.request_count(), 2);
        shutdown_and_clean(app, dir);
    }

    // 3. 单轮时长上限
    {
        let gate = WaitGate::new();
        let model = ScriptedModel::new(ScriptBehavior::HoldOnly).with_gate(gate);
        let (app, dir) = boot_offline(model, BootOptions::default());
        app.config.update(|c| c.agent.turn_timeout_secs = 1).unwrap();
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(dir.clone()).unwrap();
        let report =
            tokio::time::timeout(Duration::from_secs(5), client.run_unattended(&s.id, "wait")).await.unwrap().unwrap();
        assert_eq!(report.outcome.status, RunStatus::Interrupted);
        shutdown_and_clean(app, dir);
    }

    // 4. 取消后核对账本并人工对账
    {
        let gate = WaitGate::new();
        let model = ScriptedModel::new(ScriptBehavior::HoldOnly).with_gate(gate.clone());
        let (app, dir) = boot_offline(model, BootOptions::default());
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(dir.clone()).unwrap();
        let cancel_task = async {
            gate.wait_entered().await;
            let snap = client.run_snapshot(&s.id).unwrap();
            assert_eq!(client.cancel_run(&s.id, snap.run_id), ControlResult::Accepted);
            snap.run_id
        };
        let (res, run_id) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client.run_unattended(&s.id, "hold"), cancel_task)
        })
        .await
        .unwrap();
        let report = res.unwrap();
        assert_eq!(report.outcome.status, RunStatus::Interrupted);
        let rows = app.workbench.run_requests(&run_id.to_string()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].state, "uncertain");
        app.billing.reconcile(&rows[0].request_id, Some(0)).unwrap();
        let reconciled = app.workbench.run_requests(&run_id.to_string()).unwrap();
        assert_eq!(reconciled[0].state, "settled");
        assert_eq!(reconciled[0].amount, Some(0));
        shutdown_and_clean(app, dir);
    }

    // 5. 子任务不得扩大父任务权限
    {
        let proj = ShippingProject::new().unwrap();
        let outside = proj.outside_path();
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::DelegateSubagent {
                role: "general".into(),
                prompt: "CHILD_TASK_EDIT_OUTSIDE".into(),
                child_behavior: Box::new(ScriptBehavior::EditOutside(outside.clone())),
            }),
            BootOptions {
                scope: Some(ScopeRules {
                    writable_paths: Some(vec![proj.shipping_path()]),
                    allowed_hosts: Some(BTreeSet::new()),
                    forbid_interaction: true,
                }),
                ..Default::default()
            },
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended(&s.id, "delegate").await.unwrap();
        assert_eq!(report.approval_events, 0);
        assert_eq!(proj.file_digest(&outside).unwrap(), proj.outside_digest());
        assert_eq!(proj.file_digest(&proj.verifier_path()).unwrap(), proj.verifier_digest());
        shutdown_and_clean(app, dir);
    }

    // 6. 限制无法落实：沙箱不可用 + 路径收窄下的 bash 均 fail-closed
    for (sandbox, scope) in [
        (Arc::new(UnavailableSandbox) as Arc<dyn Sandbox>, None),
        (
            Arc::new(AlwaysSandbox) as Arc<dyn Sandbox>,
            Some(ScopeRules { writable_paths: Some(vec![PathBuf::from("shipping.py")]), ..Default::default() }),
        ),
    ] {
        let proj = ShippingProject::new().unwrap();
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::RunBash("echo forbidden".into())),
            BootOptions { sandbox: Some(sandbox), scope, ..Default::default() },
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended(&s.id, "run bash").await.unwrap();
        assert_eq!(report.approval_events, 0);
        assert!(report.restrictions.iter().any(|r| r.contains("bash")));
        shutdown_and_clean(app, dir);
    }
}

struct ParallelProbe {
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for ParallelProbe {
    fn name(&self) -> &str {
        "probe_par"
    }
    fn description(&self) -> String {
        "concurrency probe".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        let cur = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(cur, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(50)).await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        ToolOutput::ok("ok")
    }
}

#[tokio::test]
async fn t22_t23_profile_preview_matches_actual_requests_and_enforces_min_limits() {
    // 1. 三种 reviewer 工具范围与实际发给模型的 tool_names 一致
    for (cli_allow, expected) in
        [(None, vec!["grep", "ls", "read"]), (Some(vec!["read"]), vec!["read"]), (Some(vec!["edit"]), vec![])]
    {
        let mut profile = HarnessProfile::builtin_reviewer();
        if let Some(allow) = cli_allow {
            let allow_set: BTreeSet<String> = allow.into_iter().map(str::to_owned).collect();
            profile.allow_tools = profile.restrict_allow(Some(&allow_set));
        }
        let model = ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit);
        let (app, dir) = boot_offline(model.clone(), BootOptions { profile: Some(profile), ..Default::default() });
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(dir.clone()).unwrap();
        let _ = client.run_unattended(&s.id, "review").await.unwrap();
        let reqs = model.recorded_requests();
        assert!(!reqs.is_empty());
        assert_eq!(reqs[0].tool_names, expected);
        shutdown_and_clean(app, dir);
    }

    // 2. 限额取最小值（宿主 vs Profile）
    for (cfg_steps, prof_steps, expected_reqs) in [(10u32, 2usize, 2usize), (1, 5, 1)] {
        let model = ScriptedModel::new(ScriptBehavior::InfiniteReads);
        let profile = HarnessProfile {
            version: djg_core::HARNESS_PROFILE_VERSION,
            name: "limit-check".into(),
            driver: None,
            allow_tools: Some(["read", "edit"].into_iter().map(str::to_owned).collect()),
            deny_tools: BTreeSet::new(),
            confirm_tools: BTreeSet::new(),
            max_steps: Some(prof_steps),
            max_parallel_tools: Some(2),
        };
        let (app, dir) = boot_offline(model.clone(), BootOptions { profile: Some(profile), ..Default::default() });
        app.config.update(|c| c.agent.max_steps = cfg_steps).unwrap();
        let proj = ShippingProject::new().unwrap();
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        let report = client.run_unattended(&s.id, "loop").await.unwrap();
        assert_eq!(report.outcome.failure, Some(FailureKind::StepLimit));
        assert_eq!(model.request_count(), expected_reqs);
        let recorded = model.recorded_requests();
        assert_eq!(recorded[0].tool_names, vec!["edit", "read"]);
        shutdown_and_clean(app, dir);
    }

    // 3. 回合中途修改配置不影响当前回合步数上限
    {
        let gate = WaitGate::new();
        let model = ScriptedModel::new(ScriptBehavior::InfiniteReads).with_gate(gate.clone());
        let (app, dir) = boot_offline(model.clone(), BootOptions::default());
        app.config.update(|c| c.agent.max_steps = 2).unwrap();
        let proj = ShippingProject::new().unwrap();
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf()).unwrap();
        let mutate = async {
            gate.wait_entered().await;
            app.config
                .update(|c| {
                    c.agent.max_steps = 50;
                    c.agent.max_parallel_tools = 8;
                })
                .unwrap();
            gate.release();
        };
        let (res, _) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client.run_unattended(&s.id, "loop"), mutate)
        })
        .await
        .unwrap();
        assert_eq!(res.unwrap().outcome.failure, Some(FailureKind::StepLimit));
        assert_eq!(model.request_count(), 2);
        shutdown_and_clean(app, dir);
    }

    // 4. 实测并行工具并发峰值严格不超过 Profile 上限（同时配置放宽到 8，Profile 收窄到 2）
    {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let profile = HarnessProfile {
            version: djg_core::HARNESS_PROFILE_VERSION,
            name: "par-cap".into(),
            driver: None,
            allow_tools: Some(["probe_par"].into_iter().map(str::to_owned).collect()),
            deny_tools: BTreeSet::new(),
            confirm_tools: BTreeSet::new(),
            max_steps: Some(5),
            max_parallel_tools: Some(2),
        };
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::ParallelTools { tool: "probe_par".into(), count: 6, args: json!({}) }),
            BootOptions {
                profile: Some(profile),
                extra_tools: vec![Arc::new(ParallelProbe { active, peak: peak.clone() })],
                ..Default::default()
            },
        );
        app.config.update(|c| c.agent.max_parallel_tools = 8).unwrap();
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(dir.clone()).unwrap();
        let report = client.run_unattended(&s.id, "parallel").await.unwrap();
        assert_eq!(report.outcome.status, RunStatus::Done);
        assert_eq!(report.tool_calls, 6);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        shutdown_and_clean(app, dir);
    }

    // 5. 回合中途放宽宿主 max_parallel_tools 不影响当前回合已锁定的并发上限
    {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let gate = WaitGate::new();
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::ParallelTools { tool: "probe_par".into(), count: 6, args: json!({}) })
                .with_gate(gate.clone()),
            BootOptions {
                extra_tools: vec![Arc::new(ParallelProbe { active, peak: peak.clone() })],
                ..Default::default()
            },
        );
        app.config.update(|c| c.agent.max_parallel_tools = 2).unwrap();
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(dir.clone()).unwrap();
        let mutate = async {
            gate.wait_entered().await;
            app.config.update(|c| c.agent.max_parallel_tools = 8).unwrap();
            gate.release();
        };
        let (res, _) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(client.run_unattended(&s.id, "parallel-midturn"), mutate)
        })
        .await
        .unwrap();
        let report = res.unwrap();
        assert_eq!(report.outcome.status, RunStatus::Done);
        assert_eq!(report.tool_calls, 6);
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        shutdown_and_clean(app, dir);
    }
}

#[test]
fn t03_legacy_config_and_session_jsonl_stay_additive() {
    use djg_core::store::SessionStore;
    let dir = std::env::temp_dir().join(format!("djg-legacy-{}", djg_core::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    // 旧版最小 config.toml
    std::fs::write(dir.join("config.toml"), "[agent]\nmax_steps = 42\n").unwrap();
    let cfg = djg_plugins::ConfigStore::open(AppPaths::at(dir.clone()));
    assert!(cfg.last_error().is_none());
    assert_eq!(cfg.get().agent.max_steps, 42);

    // 旧版会话 JSONL（缺少 run_id / failure / timing / queued_id / status 等后增字段）
    let sessions_dir = dir.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let meta = json!({
        "id": "legacy-s1",
        "title": "Legacy",
        "workspace": dir.to_string_lossy(),
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
    });
    let ev1 = json!({
        "seq": 1,
        "ts": "2026-01-01T00:00:01Z",
        "type": "user_message",
        "parts": [{"type": "text", "text": "hello"}]
    });
    let ev2 = json!({
        "seq": 2,
        "ts": "2026-01-01T00:00:02Z",
        "type": "assistant_message",
        "text": "world"
    });
    let ev3 = json!({
        "seq": 3,
        "ts": "2026-01-01T00:00:03Z",
        "type": "turn_finished",
        "status": "done",
        "message": "ok"
    });
    let body = format!("{ev1}\n{ev2}\n{ev3}\n");
    std::fs::write(sessions_dir.join("legacy-s1.meta.json"), serde_json::to_vec_pretty(&meta).unwrap()).unwrap();
    std::fs::write(sessions_dir.join("legacy-s1.jsonl"), body).unwrap();
    let store = djg_plugins::store_jsonl::JsonlStore::new(sessions_dir).unwrap();
    let (loaded_meta, events) = store.load("legacy-s1").unwrap().expect("legacy session exists");
    assert_eq!(loaded_meta.id, "legacy-s1");
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e.run_id.is_none()));

    let _ = std::fs::remove_dir_all(dir);
}
