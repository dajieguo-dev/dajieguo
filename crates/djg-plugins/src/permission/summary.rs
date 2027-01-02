//! 能力摘要：用和实际决策完全相同的 `decide_*` 判断几个有代表性的操作，再把结论翻成人话。
//!
//! 摘要只用来说明，不是通行证：每次工具调用仍逐次走权限管线。这里不另写一套规则——
//! 只构造「工作区内的文件」「工作区外的文件」「普通命令」这样的探测调用，交给 `decide` 判断，
//! 所以界面说「需确认」的操作，真去做时也是「需确认」（`tests` 里逐项和真实的 `pre_tool` 对照）。

use std::path::{Path, PathBuf};

use djg_core::capability::{Capability, CapabilitySummary, RecipientSummary, Verdict};
use djg_core::hook::PendingToolCall;
use djg_core::interaction::Risk;
use djg_core::{PermissionMode, SandboxMode, ToolCall, ToolIntent, ToolKind, revision_hash};
use serde_json::json;

use super::{Decision, PermissionHook, PolicyEnv, canonical_lossy};
use crate::sandbox::{effective_sandbox, sandbox_network, sensitive_paths};

const PROBE_NAME: &str = ".djg-probe";

fn probe(kind: ToolKind, name: &str, arguments: serde_json::Value, intent: ToolIntent) -> PendingToolCall {
    PendingToolCall { call: ToolCall { id: "probe".into(), name: name.into(), arguments }, kind, intent }
}

fn read_probe(path: PathBuf) -> PendingToolCall {
    probe(ToolKind::Read, "read", json!({ "path": path }), ToolIntent::new("probe").path(path))
}

fn edit_probe(path: PathBuf) -> PendingToolCall {
    probe(ToolKind::Edit, "edit", json!({ "path": path }), ToolIntent::new("probe").path(path))
}

fn bash_probe(command: &str, escalated: bool) -> PendingToolCall {
    let mut intent = ToolIntent::new(command).command(command);
    intent.escalated = escalated;
    probe(ToolKind::Execute, "bash", json!({ "command": command }), intent)
}

fn fetch_probe(url: &str) -> PendingToolCall {
    probe(ToolKind::Fetch, "web_fetch", json!({ "url": url }), ToolIntent::new(url))
}

fn computer_probe(action: &str) -> PendingToolCall {
    probe(ToolKind::Computer, "computer", json!({ "action": action }), ToolIntent::new(action))
}

/// 一个具体操作在真实管线里的结局，和 `pre_tool`、`ask` 的处理保持一致：
/// 全自动不弹审批，要问的一律拒绝；无人值守不能申请额外的高风险授权。
fn outcome(env: &PolicyEnv, decision: &Decision) -> Verdict {
    match decision {
        Decision::Allow => Verdict::Allow,
        Decision::Deny(_) => Verdict::Deny,
        Decision::Ask(_) if env.root_mode == PermissionMode::Auto => Verdict::Deny,
        Decision::Ask(ask) if env.unattended && ask.risk == Risk::High => Verdict::Deny,
        Decision::Ask(_) => Verdict::Ask,
    }
}

/// 拒绝时引擎自己给出的原因，用来说明「为什么不行」。
fn deny_reason(decision: &Decision) -> Option<String> {
    match decision {
        Decision::Deny(reason) => Some(reason.clone()),
        _ => None,
    }
}

impl PermissionHook {
    /// 解释一个会话（或新对话、定时任务预览）此刻生效的权限边界。
    pub fn summarize(&self, env: &PolicyEnv, recipient: RecipientSummary) -> CapabilitySummary {
        let (command_isolation, command_network) = self.summarize_commands(env);
        CapabilitySummary {
            read_scope: self.summarize_read(env),
            write_scope: self.summarize_write(env),
            command_isolation,
            command_network,
            web_fetch: self.summarize_fetch(env),
            computer: self.summarize_computer(env),
            policy_revision: self.summary_revision(env, &recipient),
            recipient,
        }
    }

    /// 数据目录下的位置，探测「受保护的位置」时用。
    fn app_home(&self) -> PathBuf {
        self.config.paths().home.clone()
    }

    /// 工作区之外、又不是敏感位置的一个普通路径。
    fn outside_probe(&self, env: &PolicyEnv) -> Option<PathBuf> {
        let sensitive = sensitive_paths(&self.app_home());
        let workspace = canonical_lossy(&env.workspace);
        [workspace.parent().map(Path::to_path_buf), dirs::home_dir(), Some(std::env::temp_dir())]
            .into_iter()
            .flatten()
            .map(|dir| canonical_lossy(&dir.join(PROBE_NAME)))
            .find(|path| !path.starts_with(&workspace) && !sensitive.iter().any(|s| path.starts_with(s)))
    }

    fn summarize_read(&self, env: &PolicyEnv) -> Capability {
        let run = |path: PathBuf| self.decide(&read_probe(path), env);
        let inside = run(env.workspace.join(PROBE_NAME));
        let outside = self.outside_probe(env).map(run);
        let protected = run(self.app_home().join("sessions").join(PROBE_NAME));
        let credential = run(self.app_home().join("credentials.json"));

        let (inside_v, protected_v) = (outcome(env, &inside), outcome(env, &protected));
        let mut verdicts = vec![inside_v, protected_v];
        let mut parts = vec![match inside_v {
            Verdict::Allow => ::djg_l10n::t!("工作区内的文件直接读取").to_string(),
            Verdict::Ask => ::djg_l10n::t!("工作区内的文件也要确认").to_string(),
            _ => deny_reason(&inside).unwrap_or_else(|| ::djg_l10n::t!("不能读取文件").to_string()),
        }];
        if let Some(outside) = &outside {
            let v = outcome(env, outside);
            verdicts.push(v);
            parts.push(match v {
                Verdict::Allow => ::djg_l10n::t!("工作区之外的普通文件也能直接读取").to_string(),
                Verdict::Ask => ::djg_l10n::t!("工作区之外的位置要确认").to_string(),
                _ => ::djg_l10n::t!("不能读取工作区之外的位置").to_string(),
            });
        }
        parts.push(match (protected_v, outcome(env, &credential)) {
            (Verdict::Deny, _) => ::djg_l10n::t!("受保护的位置和凭据文件一律禁止").to_string(),
            (Verdict::Ask, Verdict::Deny) => ::djg_l10n::t!("受保护的位置要确认，凭据文件一律禁止").to_string(),
            (Verdict::Ask, _) => ::djg_l10n::t!("受保护的位置要确认").to_string(),
            (_, Verdict::Deny) => ::djg_l10n::t!("凭据文件一律禁止").to_string(),
            _ => ::djg_l10n::t!("受保护的位置也能直接读取").to_string(),
        });
        Capability::new(Verdict::merge(verdicts), parts.join(::djg_l10n::t!("；")))
    }

    fn summarize_write(&self, env: &PolicyEnv) -> Capability {
        let run = |path: PathBuf| self.decide(&edit_probe(path), env);
        let inside = run(env.workspace.join(PROBE_NAME));
        let outside = self.outside_probe(env).map(run);
        let protected = run(env.workspace.join(".git").join("config"));

        let inside_v = outcome(env, &inside);
        let mut verdicts = vec![inside_v];
        let mut parts = vec![match inside_v {
            Verdict::Allow => ::djg_l10n::t!("工作区内的文件直接修改").to_string(),
            Verdict::Ask => ::djg_l10n::t!("工作区内的修改逐次确认").to_string(),
            _ => deny_reason(&inside).unwrap_or_else(|| ::djg_l10n::t!("不能修改文件").to_string()),
        }];
        if inside_v != Verdict::Deny {
            if let Some(outside) = &outside {
                let v = outcome(env, outside);
                verdicts.push(v);
                parts.push(match v {
                    Verdict::Allow => ::djg_l10n::t!("工作区之外的文件也能直接修改").to_string(),
                    Verdict::Ask => ::djg_l10n::t!("工作区之外的文件要确认").to_string(),
                    _ => ::djg_l10n::t!("不能修改工作区之外的文件").to_string(),
                });
            }
            let v = outcome(env, &protected);
            verdicts.push(v);
            match v {
                Verdict::Ask => parts.push(::djg_l10n::t!("受保护的位置（如 .git/config）要确认").to_string()),
                Verdict::Deny => parts.push(::djg_l10n::t!("受保护的位置一律禁止").to_string()),
                _ => {}
            }
        }
        Capability::new(Verdict::merge(verdicts), parts.join(::djg_l10n::t!("；")))
    }

    fn summarize_commands(&self, env: &PolicyEnv) -> (Capability, Capability) {
        let config = self.config.get();
        let listing = self.decide(&bash_probe("ls", false), env);
        let build = self.decide(&bash_probe("cargo build", false), env);
        let escalated = self.decide(&bash_probe("cargo build", true), env);
        let (listing_v, build_v, escalated_v) =
            (outcome(env, &listing), outcome(env, &build), outcome(env, &escalated));
        let effective = effective_sandbox(env.mode, env.sandbox_mode);
        let no_sandbox = env.sandbox_mode == SandboxMode::DangerFullAccess;
        if env.unattended && no_sandbox {
            let blocked = Capability::new(Verdict::Deny, ::djg_l10n::t!("当前任务不能在沙箱之外运行命令。"));
            return (blocked.clone(), blocked);
        }

        // 先说命令在哪里跑、被隔离到什么程度；不能承诺没有实现的隔离。
        let isolation = if no_sandbox && env.sandbox_available {
            ::djg_l10n::t!("已选「无沙箱」：命令以你的系统用户权限直接运行，审批无法限制它能访问什么")
        } else if no_sandbox {
            ::djg_l10n::t!("这个系统没有命令沙箱：命令以你的系统用户权限直接运行，审批无法限制它能访问什么")
        } else if !env.sandbox_available {
            ::djg_l10n::t!("命令沙箱不可用：命令会被阻止，不会悄悄改成无沙箱运行")
        } else if effective == SandboxMode::ReadOnly {
            ::djg_l10n::t!("命令在只读沙箱里运行：不能写入，也不能联网")
        } else {
            ::djg_l10n::t!(
                "命令在沙箱里运行：能读工作区之外的普通文件（凭据等敏感位置除外），只能写工作区、临时和缓存目录"
            )
        };
        let mut parts = vec![isolation.to_string()];
        parts.push(match (listing_v, build_v) {
            (Verdict::Allow, Verdict::Allow) => ::djg_l10n::t!("命令自动运行").to_string(),
            (Verdict::Allow, Verdict::Ask) => ::djg_l10n::t!("只读命令自动运行，其余命令每次确认").to_string(),
            (Verdict::Allow, _) => ::djg_l10n::t!("只能运行只读命令").to_string(),
            (Verdict::Ask, Verdict::Ask) => ::djg_l10n::t!("每条命令都要确认").to_string(),
            (_, Verdict::Deny) => deny_reason(&build).unwrap_or_else(|| ::djg_l10n::t!("不能运行命令").to_string()),
            _ => ::djg_l10n::t!("命令能不能运行视具体命令而定").to_string(),
        });
        if !no_sandbox && env.sandbox_available && build_v != Verdict::Deny {
            match escalated_v {
                Verdict::Ask => parts.push(::djg_l10n::t!("申请脱离沙箱要单独确认").to_string()),
                Verdict::Deny => parts.push(::djg_l10n::t!("不允许脱离沙箱运行").to_string()),
                _ => {}
            }
        }
        if env.unattended && [listing_v, build_v, escalated_v].contains(&Verdict::Ask) {
            let minutes = config.schedule.approval_wait_minutes.clamp(1, 120);
            let wait = if minutes.is_multiple_of(60) {
                ::djg_l10n::t!("{n} 小时"; n: minutes / 60)
            } else {
                ::djg_l10n::t!("{n} 分钟"; n: minutes)
            };
            parts.push(::djg_l10n::t!("{wait}内没人审批就自动拒绝"; wait: wait));
        }
        let isolation = Capability::new(Verdict::merge([listing_v, build_v]), parts.join(::djg_l10n::t!("；")));

        let network = if no_sandbox {
            Capability::new(Verdict::Allow, ::djg_l10n::t!("命令没有沙箱，联网不受限制"))
        } else if !env.sandbox_available {
            Capability::new(Verdict::Deny, ::djg_l10n::t!("命令沙箱不可用，命令不会运行"))
        } else if effective == SandboxMode::ReadOnly {
            Capability::new(Verdict::Deny, ::djg_l10n::t!("只读沙箱里的命令不能联网"))
        } else if !config.sandbox.network_access {
            Capability::new(Verdict::Deny, ::djg_l10n::t!("设置里关闭了沙箱命令的联网"))
        } else if !sandbox_network(config.sandbox.network_access, env.network_allowed, effective) {
            Capability::new(Verdict::Deny, ::djg_l10n::t!("这个定时任务没有授予联网权限"))
        } else {
            Capability::new(
                Verdict::Allow,
                ::djg_l10n::t!("沙箱里的命令可以联网（比如下载依赖），联网本身不再单独审批"),
            )
        };
        (isolation, network)
    }

    fn summarize_fetch(&self, env: &PolicyEnv) -> Capability {
        let ordinary = self.decide(&fetch_probe("https://example.com/"), env);
        let private = self.decide(&fetch_probe("http://127.0.0.1/"), env);
        let (ordinary_v, private_v) = (outcome(env, &ordinary), outcome(env, &private));
        if ordinary_v == Verdict::Deny
            && let Some(reason) = deny_reason(&ordinary)
        {
            return Capability::new(Verdict::Deny, reason);
        }
        let mut parts = vec![match ordinary_v {
            Verdict::Allow => ::djg_l10n::t!("公开网页直接访问").to_string(),
            _ => ::djg_l10n::t!("每个没授权过的域名都要确认").to_string(),
        }];
        parts.push(match private_v {
            Verdict::Allow => ::djg_l10n::t!("本机和内网地址也能访问").to_string(),
            Verdict::Ask => ::djg_l10n::t!("本机和内网地址要确认").to_string(),
            _ => ::djg_l10n::t!("本机和内网地址一律禁止").to_string(),
        });
        Capability::new(Verdict::merge([ordinary_v, private_v]), parts.join(::djg_l10n::t!("；")))
    }

    fn summarize_computer(&self, env: &PolicyEnv) -> Capability {
        let config = self.config.get();
        if !cfg!(target_os = "macos") {
            return Capability::new(Verdict::Deny, ::djg_l10n::t!("只有 macOS 支持操作电脑"));
        }
        if !config.computer.enabled {
            return Capability::new(
                Verdict::Deny,
                ::djg_l10n::t!("没有打开：在设置里打开后才能使用，还要在系统里给辅助程序授权"),
            );
        }
        let action = self.decide(&computer_probe("click"), env);
        let screenshot = self.decide(&computer_probe("screenshot"), env);
        let (action_v, screenshot_v) = (outcome(env, &action), outcome(env, &screenshot));
        if action_v == Verdict::Deny
            && let Some(reason) = deny_reason(&action)
        {
            return Capability::new(Verdict::Deny, reason);
        }
        let reason = match (action_v, screenshot_v) {
            (Verdict::Allow, Verdict::Allow) => ::djg_l10n::t!("可以直接截屏、移动鼠标和敲键盘"),
            (Verdict::Ask, Verdict::Ask) => {
                ::djg_l10n::t!("首次使用要确认（同一会话内可以授权），截屏每次都要确认")
            }
            (_, Verdict::Deny) => ::djg_l10n::t!("截屏被禁止"),
            _ => ::djg_l10n::t!("能不能操作电脑视具体操作而定"),
        };
        Capability::new(Verdict::merge([action_v, screenshot_v]), reason)
    }

    /// 摘要依赖的一切：任何一项变了版本就变，界面据此知道要刷新。
    fn summary_revision(&self, env: &PolicyEnv, recipient: &RecipientSummary) -> u64 {
        let config = self.config.get();
        let modes = format!("{:?}|{:?}|{:?}", env.mode, env.root_mode, env.sandbox_mode);
        let flags = format!(
            "{}|{}|{}|{}|{}|{}",
            env.unattended,
            env.child,
            env.network_allowed,
            env.sandbox_available,
            config.sandbox.network_access,
            config.computer.enabled
        );
        let allow = self.allow_rules(&env.root).join("\n");
        let deny = config.permissions.deny.join("\n");
        let extra = config.sandbox.extra_writable.join("\n");
        revision_hash([
            modes.as_str(),
            flags.as_str(),
            &env.workspace.to_string_lossy(),
            &allow,
            &deny,
            &extra,
            &recipient.label,
            &recipient.host,
            &self.extensions_revision(),
        ])
    }

    /// 审批绑定的权限版本：只含会让待审批操作变得更严格的设置（禁止规则、沙箱、电脑操作开关、MCP 服务的开关与禁止规则）。
    /// 「允许」规则变多不会让别的待审批作废，所以不算在里面。
    pub(super) fn restriction_revision(&self) -> u64 {
        let config = self.config.get();
        let flags = format!(
            "{}|{}|{}",
            config.sandbox.network_access, config.computer.enabled, config.computer.allow_full_screenshot
        );
        let deny = config.permissions.deny.join("\n");
        let extra = config.sandbox.extra_writable.join("\n");
        revision_hash([flags.as_str(), &deny, &extra, &mcp_restriction(&config.mcp), &self.extensions_revision()])
    }
}

/// MCP 里会让待审批的调用变得更严格的部分：总开关、各服务的开关与确认、开放的项目、被禁止的工具。
fn mcp_restriction(settings: &crate::mcp::McpSettings) -> String {
    let mut text = settings.enabled.to_string();
    for server in &settings.servers {
        let mut denied: Vec<&str> = server
            .tool_rules
            .iter()
            .filter(|rule| rule.mode == crate::mcp::RULE_DENY)
            .map(|rule| rule.tool.as_str())
            .collect();
        denied.sort_unstable();
        text.push_str(&format!(
            "\n{}|{}|{}|{}|{}|{}",
            server.server_id,
            server.enabled,
            server.fingerprint(),
            server.confirmed_fingerprint,
            denied.join(","),
            server.project_allowlist.join(",")
        ));
    }
    text
}

/// 模型请求的接收方：只有服务商名和主机名，不含路径、查询参数和认证信息。
pub fn recipient_of(provider: &djg_core::ProviderConfig) -> RecipientSummary {
    let host = reqwest::Url::parse(&provider.base_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_lowercase))
        .unwrap_or_default();
    RecipientSummary { label: provider.name.clone(), local: crate::is_local_model_url(&provider.base_url), host }
}

/// 一个根会话的权限环境，界面解释权限用。`sandbox_available` 来自 `Harness::sandbox().available()`。
impl PolicyEnv {
    pub fn for_meta(meta: &djg_core::SessionMeta, sandbox_available: bool) -> Self {
        Self {
            mode: meta.permission_mode,
            root_mode: meta.permission_mode,
            sandbox_mode: meta.sandbox_mode,
            unattended: meta.is_scheduled(),
            child: false,
            network_allowed: !meta.is_scheduled() || meta.scheduled_network,
            workspace: meta.workspace.clone(),
            linked: Vec::new(),
            sandbox_available,
            root: meta.root_id(),
        }
    }

    /// 还没有会话的草稿（新对话、选好的项目），或者定时任务的预览。
    pub fn draft(
        mode: PermissionMode,
        sandbox_mode: SandboxMode,
        workspace: PathBuf,
        unattended: bool,
        network_allowed: bool,
        sandbox_available: bool,
    ) -> Self {
        Self {
            mode,
            root_mode: mode,
            sandbox_mode,
            unattended,
            child: false,
            network_allowed,
            workspace,
            linked: Vec::new(),
            sandbox_available,
            root: String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::task::Poll;

    use djg_core::hook::{Hook, ToolGate};
    use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};
    use djg_core::schedule::{Schedule, Task};
    use djg_core::{Harness, SessionPatch, ToolContext, new_id};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::{AppPaths, ConfigStore};

    struct AvailableSandbox;
    impl Sandbox for AvailableSandbox {
        fn name(&self) -> &str {
            "test"
        }
        fn available(&self) -> bool {
            true
        }
        fn wrap(&self, spec: CommandSpec, _: &SandboxPolicy) -> CommandSpec {
            spec
        }
    }

    struct Fixture {
        base: PathBuf,
        hook: Arc<PermissionHook>,
        harness: Harness,
        ctx: ToolContext,
    }

    impl Fixture {
        fn new(sandbox_available: bool, unattended: bool) -> Self {
            let base = std::env::temp_dir().join(new_id());
            let workspace = base.join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let hook = Arc::new(PermissionHook::new(ConfigStore::open(AppPaths::at(base.clone()))));
            let mut builder = Harness::builder(tokio::runtime::Handle::current());
            if sandbox_available {
                builder = builder.sandbox(Arc::new(AvailableSandbox));
            }
            let harness = builder.build();
            let session = if unattended {
                let task = Task::new("test", "test", Schedule::Every { minutes: 1 }, 0);
                harness.new_scheduled_session(workspace.clone(), &task, "test".into()).unwrap()
            } else {
                harness.new_session(workspace.clone()).unwrap()
            };
            let ctx = ToolContext {
                harness: harness.clone(),
                session,
                workspace,
                call_id: "test".into(),
                depth: 0,
                root_run_id: None,
                cancel: Default::default(),
                observer: Default::default(),
            };
            Self { base, hook, harness, ctx }
        }

        fn set(&self, mode: PermissionMode, sandbox: SandboxMode) {
            let patch = SessionPatch { permission_mode: Some(mode), sandbox_mode: Some(sandbox), ..Default::default() };
            self.harness.update_session(&self.ctx.session.id, patch).unwrap();
        }

        fn env(&self) -> PolicyEnv {
            PolicyEnv::from_cx(&self.ctx)
        }

        fn summary(&self) -> CapabilitySummary {
            self.hook.summarize(&self.env(), RecipientSummary::default())
        }

        /// 把这个调用交给真实的审批管线：立刻有结论就是允许 / 拒绝，停在等待用户就是需确认。
        async fn pipeline(&self, call: &PendingToolCall) -> Verdict {
            let ctx = ToolContext { cancel: CancellationToken::new(), ..self.ctx.clone() };
            let mut gate = Box::pin(self.hook.pre_tool(call, &ctx));
            match futures::poll!(gate.as_mut()) {
                Poll::Ready(ToolGate::Allow) => Verdict::Allow,
                Poll::Ready(ToolGate::Deny(_)) => Verdict::Deny,
                Poll::Pending => {
                    ctx.cancel.cancel();
                    let _ = gate.await;
                    Verdict::Ask
                }
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[tokio::test]
    async fn 工具规则只能收紧_人工确认不可被全自动或无人值守放行() {
        use crate::permission::{PermissionPolicy, Restriction, ToolRules};
        for unattended in [false, true] {
            let mut fixture = Fixture::new(true, unattended);
            fixture.set(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
            let before = fixture.hook.restriction_revision();
            let rules = Arc::new(ToolRules {
                confirm: ["read".to_string(), "mcp_call".to_string()].into(),
                deny: ["edit".to_string(), "mcp__demo__save".to_string()].into(),
                ..Default::default()
            });
            Arc::get_mut(&mut fixture.hook).unwrap().policies.push(rules.clone());
            assert_ne!(before, fixture.hook.restriction_revision());
            let read = read_probe(fixture.ctx.workspace.join("file"));
            assert_eq!(fixture.pipeline(&read).await, if unattended { Verdict::Deny } else { Verdict::Ask });
            assert_eq!(fixture.pipeline(&edit_probe(fixture.ctx.workspace.join("file"))).await, Verdict::Deny);
            assert_eq!(fixture.summary().write_scope.verdict, Verdict::Deny);
            let mcp = probe(ToolKind::Mcp, "mcp_call", json!({"tool":"mcp__demo__save"}), ToolIntent::new("test"));
            assert!(matches!(rules.check(&mcp, &fixture.env()), Restriction::Deny(_)));
            fixture.set(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
            assert_eq!(fixture.pipeline(&read).await, Verdict::Deny);
            assert_eq!(fixture.pipeline(&read_probe(fixture.base.join("credentials.json"))).await, Verdict::Deny);
        }
    }

    /// 摘要里用到的全部探测调用，路径随夹具而定。
    fn probes(fixture: &Fixture) -> Vec<(&'static str, PendingToolCall)> {
        let env = fixture.env();
        let home = fixture.hook.app_home();
        let mut list = vec![
            ("read inside workspace", read_probe(env.workspace.join(PROBE_NAME))),
            ("read protected path", read_probe(home.join("sessions").join(PROBE_NAME))),
            ("read credentials", read_probe(home.join("credentials.json"))),
            ("write inside workspace", edit_probe(env.workspace.join(PROBE_NAME))),
            ("write .git/config", edit_probe(env.workspace.join(".git").join("config"))),
            ("read-only command", bash_probe("ls", false)),
            ("build command", bash_probe("cargo build", false)),
            ("unsandboxed command", bash_probe("cargo build", true)),
            ("public page", fetch_probe("https://example.com/")),
            ("local page", fetch_probe("http://127.0.0.1/")),
            ("computer click", computer_probe("click")),
            ("computer screenshot", computer_probe("screenshot")),
        ];
        if let Some(outside) = fixture.hook.outside_probe(&env) {
            list.push(("read outside workspace", read_probe(outside.clone())));
            list.push(("write outside workspace", edit_probe(outside)));
        }
        list
    }

    #[tokio::test]
    async fn 摘要用的结论和真实审批管线逐项一致() {
        for sandbox_available in [true, false] {
            for unattended in [true, false] {
                let fixture = Fixture::new(sandbox_available, unattended);
                for mode in PermissionMode::ALL {
                    for sandbox in SandboxMode::ALL {
                        fixture.set(mode, sandbox);
                        let env = fixture.env();
                        for (name, call) in probes(&fixture) {
                            let expected = outcome(&env, &fixture.hook.decide(&call, &env));
                            let actual = fixture.pipeline(&call).await;
                            assert_eq!(
                                expected, actual,
                                "{name}: sandbox_available={sandbox_available} unattended={unattended} {mode:?} {sandbox:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    fn texts(capability: &Capability) -> &str {
        &capability.reason
    }

    #[tokio::test]
    async fn 逐步确认加沙箱_说明隔离范围并单独确认脱离沙箱() {
        let fixture = Fixture::new(true, false);
        fixture.set(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
        let summary = fixture.summary();
        assert_eq!(
            summary.read_scope.verdict,
            Verdict::Depends,
            "reads inside the workspace are direct, the rest need confirmation"
        );
        assert_eq!(summary.write_scope.verdict, Verdict::Ask, "with step-by-step confirmation every edit asks");
        assert_eq!(summary.command_isolation.verdict, Verdict::Depends);
        assert!(texts(&summary.command_isolation).contains(::djg_l10n::t!("申请脱离沙箱要单独确认")));
        assert!(texts(&summary.command_isolation).contains(::djg_l10n::t!("只读命令自动运行，其余命令每次确认")));
        assert_eq!(summary.command_network.verdict, Verdict::Allow);
        assert_eq!(summary.web_fetch.verdict, Verdict::Ask);
        assert_eq!(summary.computer.verdict, Verdict::Deny, "computer use is off by default");
        assert!(texts(&summary.read_scope).contains(::djg_l10n::t!("受保护的位置要确认，凭据文件一律禁止")));
    }

    #[tokio::test]
    async fn 全自动加沙箱_命令自动运行但不能脱离沙箱() {
        let fixture = Fixture::new(true, false);
        fixture.set(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
        let summary = fixture.summary();
        assert_eq!(summary.command_isolation.verdict, Verdict::Allow);
        assert!(texts(&summary.command_isolation).contains(::djg_l10n::t!("不允许脱离沙箱运行")));
        assert_eq!(summary.web_fetch.verdict, Verdict::Allow);
        assert!(texts(&summary.read_scope).contains(::djg_l10n::t!("受保护的位置和凭据文件一律禁止")));
    }

    #[tokio::test]
    async fn 无沙箱的系统明确说出命令拥有系统用户权限() {
        let fixture = Fixture::new(false, false);
        fixture.set(PermissionMode::Ask, SandboxMode::DangerFullAccess);
        let summary = fixture.summary();
        assert!(texts(&summary.command_isolation).contains(::djg_l10n::t!(
            "这个系统没有命令沙箱：命令以你的系统用户权限直接运行，审批无法限制它能访问什么"
        )));
        assert_eq!(summary.command_network.verdict, Verdict::Allow);
        assert!(texts(&summary.command_network).contains(::djg_l10n::t!("命令没有沙箱，联网不受限制")));

        // 选了沙箱模式、系统却没有沙箱：命令被阻止，不会悄悄改成无沙箱。
        fixture.set(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
        let summary = fixture.summary();
        assert_eq!(summary.command_isolation.verdict, Verdict::Deny);
        assert!(
            texts(&summary.command_isolation)
                .contains(::djg_l10n::t!("命令沙箱不可用：命令会被阻止，不会悄悄改成无沙箱运行"))
        );
        assert_eq!(summary.command_network.verdict, Verdict::Deny);
    }

    #[tokio::test]
    async fn 无沙箱的定时任务禁止运行命令和命令联网() {
        let fixture = Fixture::new(false, true);
        fixture.set(PermissionMode::Ask, SandboxMode::DangerFullAccess);
        let summary = fixture.summary();
        assert_eq!(summary.command_isolation.verdict, Verdict::Deny);
        assert!(texts(&summary.command_isolation).contains(::djg_l10n::t!("当前任务不能在沙箱之外运行命令。")));
        assert_eq!(summary.command_network.verdict, Verdict::Deny);
        assert_eq!(summary.computer.verdict, Verdict::Deny);

        fixture.set(PermissionMode::Plan, SandboxMode::DangerFullAccess);
        let plan_summary = fixture.summary();
        assert_eq!(plan_summary.command_isolation.verdict, Verdict::Deny);
        assert!(texts(&plan_summary.command_isolation).contains(::djg_l10n::t!("当前任务不能在沙箱之外运行命令。")));
    }

    #[tokio::test]
    async fn 定时任务默认规划模式_只读加断网() {
        let fixture = Fixture::new(true, true);
        fixture.set(PermissionMode::Plan, SandboxMode::ReadOnly);
        let summary = fixture.summary();
        assert_eq!(summary.write_scope.verdict, Verdict::Deny);
        assert_eq!(summary.command_network.verdict, Verdict::Deny);
        assert_eq!(summary.web_fetch.verdict, Verdict::Deny);
        assert_eq!(summary.command_isolation.verdict, Verdict::Depends, "read-only commands work, the rest do not");
    }

    #[tokio::test]
    async fn 切到全自动时已有的审批按新权限重新判断() {
        let fixture = Fixture::new(true, false);
        fixture.set(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
        let ctx = fixture.ctx.clone();
        let hook = fixture.hook.clone();
        let build = bash_probe("cargo build", false);
        let waiting = tokio::spawn({
            let call = build.clone();
            async move { hook.pre_tool(&call, &ctx).await }
        });
        let root = fixture.ctx.session.id.clone();
        for _ in 0..200 {
            if !fixture.harness.pending_interactions(&root).is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            fixture.harness.pending_interactions(&root).len(),
            1,
            "ordinary commands ask under step-by-step confirmation"
        );

        fixture.set(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
        let gate = tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await.unwrap().unwrap();
        assert!(matches!(gate, ToolGate::Allow), "full-auto re-decides and runs allowed operations directly");
        assert!(fixture.harness.pending_interactions(&root).is_empty());
    }

    #[tokio::test]
    async fn 摘要版本随边界变化而变_无关的变化不影响() {
        let fixture = Fixture::new(true, false);
        fixture.set(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
        let first = fixture.summary().policy_revision;
        assert_eq!(first, fixture.summary().policy_revision, "the same input keeps the same revision");

        fixture.set(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
        let auto = fixture.summary().policy_revision;
        assert_ne!(first, auto);

        fixture.hook.config.update(|c| c.permissions.allow.push("bash:cargo".into())).unwrap();
        assert_ne!(auto, fixture.summary().policy_revision, "a changed allow rule must refresh the summary");

        let env = fixture.env();
        let recipient = |host: &str| RecipientSummary { label: "x".into(), host: host.into(), local: false };
        assert_ne!(
            fixture.hook.summarize(&env, recipient("a.example")).policy_revision,
            fixture.hook.summarize(&env, recipient("b.example")).policy_revision,
            "a changed model endpoint must refresh the summary"
        );
    }

    #[tokio::test]
    async fn 审批版本只跟着更严格的设置走() {
        let fixture = Fixture::new(true, false);
        let before = fixture.hook.restriction_revision();
        fixture.hook.config.update(|c| c.permissions.allow.push("bash:cargo".into())).unwrap();
        assert_eq!(
            before,
            fixture.hook.restriction_revision(),
            "an extra allow rule must not invalidate other pending approvals"
        );
        fixture.hook.config.update(|c| c.permissions.deny.push("bash:rm".into())).unwrap();
        assert_ne!(before, fixture.hook.restriction_revision(), "a new deny rule must make old approvals re-decide");
    }

    #[tokio::test]
    async fn 审批版本也跟着_mcp_更严格的设置走() {
        use crate::mcp::{McpServer, RULE_ALLOW, RULE_DENY};

        let fixture = Fixture::new(true, false);
        let hook = &fixture.hook;
        let revision = || hook.restriction_revision();
        let mut server = McpServer {
            server_id: "fake".into(),
            name: "Fake".into(),
            enabled: true,
            command: "fake".into(),
            ..McpServer::default()
        };
        server.confirm();
        hook.config.update(|c| c.mcp.servers.push(server)).unwrap();

        // 放宽的、不影响别的待审批的改动：允许规则、超时、调用上限、名字
        let before = revision();
        hook.config
            .update(|c| {
                let server = &mut c.mcp.servers[0];
                server.set_rule("echo", RULE_ALLOW, "digest");
                server.timeout_secs = 30;
                server.call_budget = 5;
                server.name = "Renamed".into();
            })
            .unwrap();
        assert_eq!(before, revision(), "loosening or cosmetic changes must not invalidate pending approvals");

        // 会让待审批的调用变得更严格（或者根本不同）的改动：每一项都要让旧的审批重新判断
        type Change = Box<dyn Fn(&mut crate::Config)>;
        let changes: Vec<(&str, Change)> = vec![
            ("deny a tool", Box::new(|c| c.mcp.servers[0].set_rule("echo", RULE_DENY, ""))),
            ("switch the server off", Box::new(|c| c.mcp.servers[0].enabled = false)),
            (
                "edit what the server runs and confirm the new version",
                Box::new(|c| {
                    let server = &mut c.mcp.servers[0];
                    server.enabled = true;
                    server.args.push("--quiet".into());
                    server.confirm();
                }),
            ),
            ("edit what the server runs without confirming", Box::new(|c| c.mcp.servers[0].command = "other".into())),
            ("withdraw the confirmation", Box::new(|c| c.mcp.servers[0].confirmed_fingerprint.clear())),
            ("open another project", Box::new(|c| c.mcp.servers[0].project_allowlist = vec!["project".into()])),
            ("master switch", Box::new(|c| c.mcp.enabled = true)),
        ];
        for (what, change) in changes {
            let before = revision();
            hook.config.update(|c| change(c)).unwrap();
            assert_ne!(before, revision(), "{what} must make old approvals re-decide");
        }
    }
}
