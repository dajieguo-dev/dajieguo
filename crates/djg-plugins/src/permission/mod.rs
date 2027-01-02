//! 权限与审批：把「权限模式 + 沙箱 + 规则 + 命令分析」落实成每次工具调用的 允许 / 拒绝 / 询问。
//!
//! 规则格式（`config/security.toml` 的 `permissions.allow/deny` 与「本会话允许」共用，旧版在 `config.toml`）：
//! `bash:<命令前缀>`、`edit:<目录>`、`read:<目录>`、`fetch:<域名>`、`computer:use`（操作电脑）。

mod extension;
mod shell;
mod summary;
pub mod task_scope;

pub use extension::{PermissionPolicy, Restriction, ScopeRules, ToolRules};
pub use summary::recipient_of;
pub use task_scope::TaskScopePolicy;

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use djg_core::hook::{Hook, PendingToolCall, ToolGate};
use djg_core::interaction::{AllowScope, ApprovalDecision, ApprovalRequest, Risk};
use djg_core::{ApprovalOutcome, EventKind, PermissionMode, SandboxMode, ToolContext, ToolKind, new_id};
use parking_lot::Mutex;

use crate::config::ConfigStore;
use crate::tools::expand_tilde;

struct Rule {
    texts: Vec<String>,
    label: String,
}

struct Ask {
    reason: String,
    risk: Risk,
    rule: Option<Rule>,
}

enum Decision {
    Allow,
    Deny(String),
    Ask(Ask),
}

/// 做权限判断要用到的环境。从工具调用上下文提取，也可以为界面的能力摘要手工构造，
/// 两边走同一套 `decide_*`，摘要才不会和实际决策说两种话。
#[derive(Clone, Debug)]
pub struct PolicyEnv {
    /// 本会话自己的权限模式（探索子任务保留只读）。
    pub mode: PermissionMode,
    /// 根会话的权限模式，审批策略跟随它。
    pub root_mode: PermissionMode,
    pub sandbox_mode: SandboxMode,
    /// 定时任务（无人值守），含它名下的子任务。
    pub unattended: bool,
    /// 是子任务（深度大于 0）。
    pub child: bool,
    /// 工具能不能联网（定时任务默认不能）。
    pub network_allowed: bool,
    pub workspace: PathBuf,
    pub linked: Vec<PathBuf>,
    /// 命令沙箱在这个平台上是否真的可用。
    pub sandbox_available: bool,
    /// 根会话 id，「本会话允许」的规则按它存。
    pub root: String,
}

impl PolicyEnv {
    pub(crate) fn from_cx(cx: &ToolContext) -> Self {
        Self {
            mode: cx.permission_mode(),
            root_mode: cx.root_permission_mode(),
            sandbox_mode: cx.sandbox_mode(),
            unattended: cx.unattended(),
            child: cx.depth > 0,
            network_allowed: cx.network_allowed(),
            workspace: cx.workspace.clone(),
            linked: cx.harness.linked_roots(&cx.session.meta()).iter().map(|p| canonical_lossy(p)).collect(),
            sandbox_available: cx.harness.sandbox().available(),
            root: cx.session.meta().root_id(),
        }
    }
}

pub struct PermissionHook {
    policies: Vec<Arc<dyn PermissionPolicy>>,
    config: Arc<ConfigStore>,
    /// 根会话 id → 「本会话允许」的规则。
    session_rules: Mutex<HashMap<String, Vec<String>>>,
    /// MCP 服务：知道一个工具名对应哪个服务、工具说明现在的摘要是什么。没有它就不会放行任何 MCP 工具。
    mcp: Option<Arc<crate::mcp::McpHost>>,
}

impl PermissionHook {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self { policies: vec![], config, session_rules: Mutex::new(HashMap::new()), mcp: None }
    }

    pub fn has_mcp(&self) -> bool {
        self.mcp.is_some()
    }

    pub fn with_mcp(mut self, host: Arc<crate::mcp::McpHost>) -> Self {
        self.mcp = Some(host);
        self
    }

    pub(crate) fn with_policies(mut self, policies: Vec<Arc<dyn PermissionPolicy>>) -> Self {
        self.policies = policies;
        self
    }

    fn extensions_revision(&self) -> String {
        self.policies.iter().map(|p| format!("{}:{}", p.id(), p.revision())).collect::<Vec<_>>().join("\n")
    }

    fn allow_rules(&self, root: &str) -> Vec<String> {
        let mut rules = self.config.get().permissions.allow.clone();
        if let Some(extra) = self.session_rules.lock().get(root) {
            rules.extend(extra.iter().cloned());
        }
        rules
    }

    fn deny_rules(&self) -> Vec<String> {
        self.config.get().permissions.deny.clone()
    }

    fn decide(&self, call: &PendingToolCall, env: &PolicyEnv) -> Decision {
        let mut decision = self.builtin_decision(call, env);
        if matches!(decision, Decision::Deny(_)) {
            return decision;
        }
        // 按根会话注册的任务范围对全部 PermissionHook 实例生效（含 headless/demo/测试直接构造的实例）。
        if let Some(rules) = task_scope::rules_for_root(&env.root)
            && let Restriction::Deny(reason) = rules.check(call, env)
        {
            return Decision::Deny(reason);
        }
        for policy in &self.policies {
            match policy.check(call, env) {
                Restriction::Inherit => {}
                Restriction::Deny(reason) => return Decision::Deny(reason),
                Restriction::Confirm(reason) => {
                    // 保留原审批原因，但不继承「始终允许」或普通风险免确认。
                    let reason = match decision {
                        Decision::Ask(ask) => format!("{}\n{reason}", ask.reason),
                        _ => reason,
                    };
                    decision = Decision::Ask(Ask { reason, risk: Risk::High, rule: None });
                }
            }
        }
        decision
    }

    fn builtin_decision(&self, call: &PendingToolCall, env: &PolicyEnv) -> Decision {
        let allow = self.allow_rules(&env.root);
        let deny = self.deny_rules();
        let mode = env.mode;
        match call.kind {
            ToolKind::Think | ToolKind::Agent | ToolKind::Other => Decision::Allow,
            ToolKind::Read | ToolKind::Search => self.decide_read(call, env, mode, &allow, &deny),
            ToolKind::Edit => self.decide_edit(call, env, mode, &allow, &deny),
            ToolKind::Execute => self.decide_bash(call, env, mode, &allow, &deny),
            ToolKind::Fetch => {
                if !env.network_allowed {
                    return Decision::Deny(::djg_l10n::t!("此定时任务未授予工具联网权限。").into());
                }
                let host = host_of(&fetch_url_of(call));
                if let Some(host) = &host
                    && (fetch_rule_matches(&deny, host) || env.unattended && private_host(host))
                {
                    return Decision::Deny(::djg_l10n::t!("当前权限禁止网络访问 {host}。"; host: host));
                }
                if env.root_mode == PermissionMode::Auto { Decision::Allow } else { self.decide_fetch(call, &allow) }
            }
            ToolKind::Computer if env.unattended || env.child => {
                Decision::Deny(::djg_l10n::t!("定时任务和子任务不能操作电脑。").into())
            }
            ToolKind::Computer => self.decide_computer(call, env, mode, &deny),
            ToolKind::Browser if env.unattended || env.child => {
                Decision::Deny(::djg_l10n::t!("定时任务和子任务不能操作浏览器。").into())
            }
            ToolKind::Browser => self.decide_browser(call, mode, &deny),
            ToolKind::Mcp => self.decide_mcp(call, env, &allow),
        }
    }

    // ---- 读取 ----

    fn decide_read(
        &self,
        call: &PendingToolCall,
        env: &PolicyEnv,
        mode: PermissionMode,
        allow: &[String],
        deny: &[String],
    ) -> Decision {
        let sensitive = crate::sandbox::sensitive_paths(&self.config.paths().home);
        let workspace = canonical_lossy(&env.workspace);
        // 全自动且有人在用：沙箱里的命令本来就能读工作区之外的普通文件（依赖源码、系统头文件……），
        // 读取工具不必为普通文件弹审批；受保护的位置仍受权限约束。
        let roam = mode == PermissionMode::Auto && !env.unattended;
        for p in &call.intent.paths {
            let c = canonical_lossy(p);
            if read_rule_matches(deny, &c) {
                return Decision::Deny(::djg_l10n::t!("读取 {} 被权限规则禁止。", p.display()));
            }
            let is_sensitive = sensitive.iter().any(|s| path_starts_with(&c, s));
            if is_sensitive {
                if env.root_mode == PermissionMode::Auto
                    || env.unattended
                    || crate::sandbox::credential_path(&c, &self.config.paths().home)
                {
                    return Decision::Deny(::djg_l10n::t!("当前权限禁止读取 {}", p.display()));
                }
                return Decision::Ask(Ask {
                    reason: ::djg_l10n::t!("要读取受保护的位置：{}", p.display()),
                    risk: Risk::High,
                    rule: None,
                });
            }
            if !roam
                && !c.starts_with(&workspace)
                && !env.linked.iter().any(|root| c.starts_with(root))
                && !read_rule_matches(allow, &c)
            {
                if env.root_mode == PermissionMode::Auto || env.unattended {
                    return Decision::Deny(::djg_l10n::t!("当前权限禁止读取 {}", p.display()));
                }
                let dir = if c.is_dir() { &c } else { c.parent().unwrap_or(&c) };
                return Decision::Ask(Ask {
                    reason: ::djg_l10n::t!("要读取工作区之外的位置：{}", p.display()),
                    risk: Risk::High,
                    rule: Some(Rule {
                        texts: vec![format!("read:{}", dir.display())],
                        label: ::djg_l10n::t!("读取 {} 下的文件", dir.display()),
                    }),
                });
            }
        }
        Decision::Allow
    }

    // ---- 编辑 ----

    fn decide_edit(
        &self,
        call: &PendingToolCall,
        env: &PolicyEnv,
        mode: PermissionMode,
        allow: &[String],
        deny: &[String],
    ) -> Decision {
        let ws = canonical_lossy(&env.workspace);
        let sensitive = crate::sandbox::sensitive_paths(&self.config.paths().home);

        if let Some(why) = denied_edit(call, deny) {
            return Decision::Deny(why);
        }
        if env.sandbox_mode == SandboxMode::ReadOnly {
            return Decision::Deny(::djg_l10n::t!("当前是只读沙箱，不能修改文件。").into());
        }
        if mode == PermissionMode::Plan {
            return Decision::Deny(
                ::djg_l10n::t!("规划模式下不能修改文件。先完成调研和计划，再用 exit_plan_mode 提交给用户批准。")
                    .to_string(),
            );
        }
        if self.config.get().permissions.require_restore_point
            && let Some(why) = call.intent.restore.filter(|forecast| !forecast.is_eligible())
        {
            return Decision::Deny(::djg_l10n::t!("已开启「没有恢复点就不写」：{why}"; why: why.label()));
        }

        let mut outside: Option<&PathBuf> = None;
        for p in &call.intent.paths {
            let c = canonical_lossy(p);
            let protected = is_git_protected(&c) || sensitive.iter().any(|s| path_starts_with(&c, s));
            let outside_workspace = !c.starts_with(&ws) && !env.linked.iter().any(|root| c.starts_with(root));
            if crate::sandbox::credential_path(&c, &self.config.paths().home)
                || env.unattended && (outside_workspace || protected)
                || mode == PermissionMode::Auto
                    && (protected
                        || outside_workspace
                            && env.sandbox_mode != SandboxMode::DangerFullAccess
                            && !edit_rule_matches(allow, p))
            {
                return Decision::Deny(::djg_l10n::t!("当前权限禁止修改 {}", p.display()));
            }
            if protected {
                return Decision::Ask(Ask {
                    reason: ::djg_l10n::t!("这会修改受保护的位置：{}", p.display()),
                    risk: Risk::High,
                    rule: None,
                });
            }
            if outside_workspace && mode != PermissionMode::Auto {
                outside = Some(p);
            }
        }
        if let Some(p) = outside {
            if edit_rule_matches(allow, p) {
                return Decision::Allow;
            }
            let dir = p.parent().unwrap_or(p).to_path_buf();
            return Decision::Ask(Ask {
                reason: ::djg_l10n::t!("要修改工作区之外的文件：{}", p.display()),
                risk: Risk::High,
                rule: Some(Rule {
                    texts: vec![format!("edit:{}", dir.display())],
                    label: ::djg_l10n::t!("{} 下的所有编辑", dir.display()),
                }),
            });
        }
        if matches!(mode, PermissionMode::AutoEdit | PermissionMode::Auto)
            || call.intent.paths.iter().all(|p| edit_rule_matches(allow, p))
        {
            return Decision::Allow;
        }
        // 不为关联目录创建永久放行规则，移除关联后应立即恢复目录外审批。
        if !env.linked.is_empty() && call.intent.paths.iter().any(|p| !canonical_lossy(p).starts_with(&ws)) {
            return Decision::Ask(Ask {
                reason: ::djg_l10n::t!("需要你确认对关联目录的修改").to_string(),
                risk: Risk::Normal,
                rule: None,
            });
        }
        let rule_dir = common_edit_subdir(&call.intent.paths, &env.workspace).unwrap_or_else(|| env.workspace.clone());
        let label = if rule_dir == env.workspace {
            ::djg_l10n::t!("工作区内的所有文件编辑").to_string()
        } else {
            ::djg_l10n::t!("{} 下的所有编辑", rule_dir.display())
        };
        Decision::Ask(Ask {
            reason: ::djg_l10n::t!("需要你确认这次文件修改").to_string(),
            risk: Risk::Normal,
            rule: Some(Rule { texts: vec![format!("edit:{}", rule_dir.display())], label }),
        })
    }

    // ---- 命令 ----

    fn decide_bash(
        &self,
        call: &PendingToolCall,
        env: &PolicyEnv,
        mode: PermissionMode,
        allow: &[String],
        deny: &[String],
    ) -> Decision {
        let sandbox_mode = env.sandbox_mode;
        let a = shell::analyze(command_of(call));
        let readonly = shell::is_readonly(&a);

        if let Some(why) = denied_bash(&a, deny) {
            return Decision::Deny(why);
        }

        let outside_sandbox = call.intent.escalated || sandbox_mode == SandboxMode::DangerFullAccess;
        if !outside_sandbox && !env.sandbox_available {
            return Decision::Deny(::djg_l10n::t!("命令沙箱不可用，已阻止执行。").into());
        }
        if outside_sandbox
            && (mode == PermissionMode::Plan
                || sandbox_mode == SandboxMode::ReadOnly
                || env.unattended
                || mode == PermissionMode::Auto && sandbox_mode != SandboxMode::DangerFullAccess)
        {
            return Decision::Deny(::djg_l10n::t!("当前任务不能在沙箱之外运行命令。").into());
        }
        let app_home = self.config.paths().home.clone();
        let user_home = dirs::home_dir();
        let homes: Vec<&Path> = std::iter::once(app_home.as_path()).chain(user_home.as_deref()).collect();
        if let Some(why) = shell::catastrophic_reason(&a, &homes) {
            return Decision::Deny(::djg_l10n::t!("这条命令{why}，不会执行。"; why: why));
        }
        if mode == PermissionMode::Plan {
            return if readonly {
                Decision::Allow
            } else {
                Decision::Deny(
                    ::djg_l10n::t!(
                        "规划模式下只能运行只读命令（如 ls、git status、grep）。需要修改文件或运行构建时，\
先用 exit_plan_mode 提交计划。"
                    )
                    .to_string(),
                )
            };
        }

        if mode == PermissionMode::Auto && !env.unattended && sandbox_mode != SandboxMode::DangerFullAccess {
            return Decision::Allow;
        }

        // 开着沙箱时，其它可审批的模式需要单独确认模型的越界请求。
        if call.intent.escalated && sandbox_mode != SandboxMode::DangerFullAccess {
            return Decision::Ask(Ask {
                reason: ::djg_l10n::t!("模型请求在沙箱之外运行这条命令：{}", call.intent.summary),
                risk: Risk::High,
                rule: None,
            });
        }

        let dangerous = shell::dangerous_reason(&a, &env.workspace);
        let allow_prefixes = bash_prefixes(allow);
        if dangerous.is_none()
            && !a.complex
            && !a.writes_file
            && !a.segments.is_empty()
            && a.segments.iter().all(|s| {
                shell::readonly_segment(&s.words) || allow_prefixes.iter().any(|p| shell::matches_prefix(&s.words, p))
            })
        {
            return Decision::Allow;
        }

        if let Some(why) = dangerous {
            if mode == PermissionMode::Auto {
                return Decision::Deny(::djg_l10n::t!("这条命令{why}，不会执行。"; why: why));
            }
            return Decision::Ask(Ask {
                reason: ::djg_l10n::t!("这条命令{why}"; why: why),
                risk: Risk::High,
                rule: None,
            });
        }

        if mode == PermissionMode::Auto {
            return Decision::Allow;
        }
        Decision::Ask(Ask {
            reason: ::djg_l10n::t!("需要你确认是否运行这条命令").to_string(),
            risk: Risk::Normal,
            rule: self.bash_rule(&a),
        })
    }

    /// 检查浏览器导航动作（含 batch 子步骤）是否命中 `permissions.deny` 的 `fetch:<host>` 规则。
    fn denied_browser_host(args: &serde_json::Value, action: &str, deny: &[String]) -> Option<String> {
        if matches!(action, "navigate" | "open_tab") {
            let url = args.get("url").and_then(serde_json::Value::as_str)?;
            return crate::browser::denied_host(url, deny);
        } else if action == "batch"
            && let Some(steps) = args.get("steps").and_then(serde_json::Value::as_array)
        {
            for step in steps {
                let sub =
                    step.get("action").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
                if let Some(host) = Self::denied_browser_host(step, &sub, deny) {
                    return Some(host);
                }
            }
        }
        None
    }

    /// 生成「允许同类」规则；复合/复杂命令返回 `None`。
    fn bash_rule(&self, a: &shell::Analysis) -> Option<Rule> {
        if a.complex || a.writes_file || a.segments.is_empty() {
            return None;
        }
        let mut prefixes: Vec<Vec<String>> = Vec::new();
        for seg in &a.segments {
            if shell::readonly_segment(&seg.words) {
                continue;
            }
            let p = shell::rule_prefix(&seg.words)?;
            if !prefixes.contains(&p) {
                prefixes.push(p);
            }
        }
        if prefixes.is_empty() {
            return None;
        }
        let label =
            prefixes.iter().map(|p| format!("`{}`", p.join(" "))).collect::<Vec<_>>().join(::djg_l10n::t!("、"));
        Some(Rule {
            texts: prefixes.iter().map(|p| format!("bash:{}", p.join(" "))).collect(),
            label: ::djg_l10n::t!("以 {label} 开头的命令"; label: label),
        })
    }

    // ---- 联网 ----

    fn decide_fetch(&self, call: &PendingToolCall, allow: &[String]) -> Decision {
        let url = fetch_url_of(call);
        let Some(host) = host_of(&url) else {
            return Decision::Allow; // 交给工具报告 URL 无效
        };
        if fetch_rule_matches(allow, &host) {
            return Decision::Allow;
        }
        if private_host(&host) {
            return Decision::Ask(Ask {
                reason: ::djg_l10n::t!("要访问本机或内网地址：{host}"; host: host),
                risk: Risk::High,
                rule: Some(Rule {
                    texts: vec![format!("fetch:{host}")],
                    label: ::djg_l10n::t!("域名 {host}"; host: host),
                }),
            });
        }
        Decision::Ask(Ask {
            reason: ::djg_l10n::t!("需要联网访问 {host}"; host: host),
            risk: Risk::Normal,
            rule: Some(Rule {
                texts: vec![format!("fetch:{host}")], label: ::djg_l10n::t!("域名 {host}"; host: host)
            }),
        })
    }

    // ---- 操作电脑 ----

    /// 浏览器文字观测免确认，截图与脚本单独确认；禁止域名规则对导航同样生效。
    fn decide_browser(&self, call: &PendingToolCall, mode: PermissionMode, deny: &[String]) -> Decision {
        if mode == PermissionMode::Plan {
            return Decision::Deny(
                ::djg_l10n::t!("规划模式下不能操作浏览器。先完成调研和计划，再用 exit_plan_mode 提交给用户批准。")
                    .to_string(),
            );
        }
        let action = call
            .call
            .arguments
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if let Some(host) = Self::denied_browser_host(&call.call.arguments, &action, deny) {
            return Decision::Deny(::djg_l10n::t!("规则禁止访问 {host}。"; host: host));
        }
        if action == "resume" {
            if mode == PermissionMode::Auto {
                return Decision::Deny(
                    ::djg_l10n::t!("独立浏览器已交给用户。请切换到需要确认的模式，再批准恢复控制。").into(),
                );
            }
            return Decision::Ask(Ask {
                reason: ::djg_l10n::t!("确认已完成手动操作，并允许对话重新读取和控制这个独立浏览器标签。").into(),
                risk: Risk::High,
                rule: None,
            });
        }
        if mode == PermissionMode::Auto {
            return Decision::Allow;
        }
        let args = &call.call.arguments;
        let steps = if action == "batch" {
            args.get("steps").and_then(serde_json::Value::as_array).map(Vec::as_slice).unwrap_or_default()
        } else {
            std::slice::from_ref(args)
        };
        let mut script = false;
        let mut capture = false;
        let mut read_only = !steps.is_empty();
        for step in steps {
            match step
                .get("action")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase()
                .as_str()
            {
                "snapshot" | "list_tabs" | "wait_for" | "download_status" | "handoff" | "recover" => {}
                "console_logs" if step.get("clear").and_then(serde_json::Value::as_bool) != Some(true) => {}
                "screenshot" => capture = true,
                "eval_js" => script = true,
                _ => read_only = false,
            }
        }
        if read_only && !script && !capture {
            return Decision::Allow;
        }
        let mut reason = if matches!(args["backend"].as_str(), Some("chrome" | "edge")) {
            ::djg_l10n::t!("这项操作会控制本对话的独立浏览器窗口。它使用此对话的浏览器身份。").to_string()
        } else {
            ::djg_l10n::t!("这项操作会控制内置浏览器，需要你确认。").to_string()
        };
        if script {
            reason.push_str(::djg_l10n::t!("脚本可以读取和修改已登录页面的内容。"));
        }
        if capture {
            reason.push_str(::djg_l10n::t!("网页截图会保存在会话中，并可能发送给支持图像的模型服务。"));
        }
        Decision::Ask(Ask { reason, risk: if script || capture { Risk::High } else { Risk::Normal }, rule: None })
    }

    fn decide_computer(
        &self,
        call: &PendingToolCall,
        env: &PolicyEnv,
        mode: PermissionMode,
        deny: &[String],
    ) -> Decision {
        if computer_rule(deny) {
            return Decision::Deny(computer_denied().to_string());
        }
        if mode == PermissionMode::Plan {
            return Decision::Deny(
                ::djg_l10n::t!("规划模式下不能操作电脑。先完成调研和计划，再用 exit_plan_mode 提交给用户批准。")
                    .to_string(),
            );
        }
        if mode == PermissionMode::Auto {
            return Decision::Allow;
        }
        let args = &call.call.arguments;
        let action = args.get("action").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_ascii_lowercase();
        let batch_has_screenshot = action == "batch"
            && args.get("steps").and_then(serde_json::Value::as_array).is_some_and(|steps| {
                steps.iter().any(|step| {
                    let sub = step.get("action").and_then(serde_json::Value::as_str).unwrap_or("").trim();
                    sub.eq_ignore_ascii_case("screenshot")
                        || sub.eq_ignore_ascii_case("zoom")
                        || matches!(
                            step.get("observe").and_then(serde_json::Value::as_str),
                            Some("screenshot" | "both")
                        )
                })
            });
        let screenshot = matches!(action.as_str(), "screenshot" | "zoom")
            || matches!(args.get("observe").and_then(serde_json::Value::as_str), Some("screenshot" | "both"))
            || batch_has_screenshot;
        if screenshot {
            return Decision::Ask(Ask {
                reason: if matches!(action.as_str(), "screenshot" | "zoom") && args.get("region").is_some() {
                    ::djg_l10n::t!("截图范围见上方。截图会保存在会话中，支持图像的模型服务可能收到截图。").into()
                } else {
                    ::djg_l10n::t!("这项操作可能捕获整个显示器。截图会保存在会话中，支持图像的模型服务可能收到截图。")
                        .into()
                },
                risk: Risk::High,
                rule: None,
            });
        }
        if self.session_rules.lock().get(&env.root).is_some_and(|rules| computer_rule(rules)) {
            return Decision::Allow;
        }
        Decision::Ask(Ask {
            reason: ::djg_l10n::t!("要操作你的电脑：读取界面、移动鼠标、敲键盘").to_string(),
            risk: Risk::High,
            rule: Some(Rule {
                texts: vec![COMPUTER_RULE.to_string()],
                label: ::djg_l10n::t!("操作这台电脑").to_string(),
            }),
        })
    }

    // ---- MCP ----

    /// 外部 MCP 服务的工具：做什么、碰什么都由服务决定，大结果判断不了，所以每次调用都问；
    /// 只有用户对这个工具明确说过「允许」、而且工具的说明和参数自那以后没变过，才不再问。
    fn decide_mcp(&self, call: &PendingToolCall, env: &PolicyEnv, allow: &[String]) -> Decision {
        use crate::mcp::{Hint, RULE_ALLOW, RULE_DENY, session_rule};
        if env.unattended || env.child {
            return Decision::Deny(::djg_l10n::t!("定时任务和子任务不能使用 MCP 工具。").into());
        }
        if env.mode == PermissionMode::Plan {
            return Decision::Deny(::djg_l10n::t!("规划模式下不能使用 MCP 工具。").into());
        }
        let alias = if call.call.name == crate::mcp::MCP_CALL_NAME {
            match crate::mcp::resolve_mcp_call_alias(&call.call.arguments) {
                Some(a) => a,
                None => {
                    return Decision::Deny(
                        ::djg_l10n::t!("请先通过 mcp_tool_search 查出有效的 MCP 工具别名，再用 mcp_call 调用。").into(),
                    );
                }
            }
        } else {
            call.call.name.clone()
        };
        let Some(target) = self.mcp.as_ref().and_then(|host| host.target(&alias)) else {
            return Decision::Deny(
                ::djg_l10n::t!("这个 MCP 工具现在不可用：服务已被移除，或者它不再提供这个工具。").into(),
            );
        };
        let config = self.config.get();
        let Some(server) = config
            .mcp
            .server(&target.server_id)
            .filter(|server| config.mcp.enabled && server.enabled && server.confirmed())
        else {
            return Decision::Deny(
                ::djg_l10n::t!("MCP 服务「{name}」已关闭，或者它的配置在你确认之后改过。"; name: target.server_name),
            );
        };
        let rule = server.rule_for(&target.tool);
        if rule.is_some_and(|rule| rule.mode == RULE_DENY) {
            return Decision::Deny(::djg_l10n::t!(
                "你禁止了 MCP 服务「{server}」的工具「{tool}」。"; server: target.server_name, tool: target.tool
            ));
        }
        let text = session_rule(&target.server_id, &target.tool, &target.digest);
        if rule.is_some_and(|rule| rule.mode == RULE_ALLOW && rule.digest == target.digest) || allow.contains(&text) {
            return Decision::Allow;
        }
        let mut reason = if rule.is_some() {
            ::djg_l10n::t!(
                "MCP 服务「{server}」的工具「{tool}」的说明或参数在你允许之后变了，需要重新确认。";
                server: target.server_name, tool: target.tool
            )
        } else {
            ::djg_l10n::t!(
                "要调用外部 MCP 服务「{server}」的工具「{tool}」。它做什么由服务决定，大结果判断不了。";
                server: target.server_name, tool: target.tool
            )
        };
        match target.hint {
            Hint::ReadOnly => reason += ::djg_l10n::t!("服务自称这个工具只读（没有验证过）。"),
            Hint::Destructive => reason += ::djg_l10n::t!("服务标注这个工具有破坏性。"),
            Hint::None => {}
        }
        Decision::Ask(Ask {
            reason,
            risk: Risk::Normal,
            rule: Some(Rule {
                texts: vec![text],
                label: ::djg_l10n::t!("MCP 工具「{server} · {tool}」（当前的说明版本）"; server: target.server_name, tool: target.tool),
            }),
        })
    }

    // ---- 询问 ----

    async fn ask(&self, call: &PendingToolCall, cx: &ToolContext, ask: Ask) -> Option<ToolGate> {
        let meta = cx.session.meta();
        let root = meta.root_id();
        let req = ApprovalRequest {
            id: new_id(),
            session_id: cx.session.id.clone(),
            root_session_id: root.clone(),
            call_id: cx.call_id.clone(),
            tool: call.call.name.clone(),
            tool_kind: call.kind,
            summary: call.intent.summary.clone(),
            detail: call.intent.detail.clone(),
            paths: call.intent.paths.iter().map(|p| p.display().to_string()).collect(),
            reason: ask.reason,
            risk: ask.risk,
            scope_label: ask.rule.as_ref().map(|r| r.label.clone()),
            args_digest: djg_core::tool::content_digest(call.call.arguments.to_string().as_bytes()),
            policy_revision: cx.harness.policy_revision(&root),
            restore: call.intent.restore,
        };
        let revision = req.policy_revision;
        let approval = cx.harness.interactions();
        let still_needed = || cx.root_permission_mode() != PermissionMode::Auto;
        let decision = if cx.unattended() && ask.risk == Risk::High {
            ApprovalDecision::Deny { feedback: Some(::djg_l10n::t!("定时任务不能申请额外权限。").into()) }
        } else if cx.unattended() {
            let cancel = cx.cancel.child_token();
            let request = approval.request_approval_for_run(req, &cancel, still_needed, cx.root_run_id);
            tokio::pin!(request);
            tokio::select! {
                decision = &mut request => decision,
                _ = tokio::time::sleep(std::time::Duration::from_secs(u64::from(self.config.get().schedule.approval_wait_minutes.clamp(1, 120)) * 60)) => {
                    cancel.cancel();
                    let _ = request.await;
                    return Some(ToolGate::Deny(::djg_l10n::t!("等待审批超时，本次操作未执行。").into()));
                }
            }
        } else {
            approval.request_approval_for_run(req, &cx.cancel, still_needed, cx.root_run_id).await
        };
        Some(match decision {
            ApprovalDecision::Recheck => return None,
            ApprovalDecision::Allow(scope) => {
                if cx.cancel.is_cancelled() {
                    return Some(ToolGate::Deny(::djg_l10n::t!("任务已中断。").into()));
                }
                if revision != cx.harness.policy_revision(&root) {
                    return Some(ToolGate::Deny(::djg_l10n::t!("工作区或权限已变化，请重新发起操作。").into()));
                }
                if let Decision::Deny(reason) = self.decide(call, &PolicyEnv::from_cx(cx)) {
                    return Some(ToolGate::Deny(reason));
                }
                let outcome = match (scope, &ask.rule) {
                    (AllowScope::Session, Some(rule)) => {
                        let mut map = self.session_rules.lock();
                        let entry = map.entry(root).or_default();
                        for text in &rule.texts {
                            if !entry.contains(text) {
                                entry.push(text.clone());
                            }
                        }
                        ApprovalOutcome::AllowedSession
                    }
                    (AllowScope::Always, Some(rule)) if call.kind != ToolKind::Computer => {
                        // MCP 与全局配置落盘涉及跨进程文件锁和 sync_all，卸载到阻塞线程池避免阻塞 Tokio worker。
                        let (mcp, texts): (Vec<String>, Vec<String>) =
                            rule.texts.iter().cloned().partition(|text| text.starts_with("mcp:"));
                        let mcp_host = self.mcp.clone();
                        let config = self.config.clone();
                        let _ = tokio::task::spawn_blocking(move || {
                            for text in mcp {
                                if let (Some(host), Some((server, tool, digest))) =
                                    (&mcp_host, crate::mcp::parse_session_rule(&text))
                                    && let Err(e) = host.remember_allow(server, tool, digest)
                                {
                                    log::warn!("保存 MCP 工具规则失败：{e}");
                                }
                            }
                            if !texts.is_empty() {
                                let res = config.update(|c| {
                                    for t in texts {
                                        if !c.permissions.allow.contains(&t) {
                                            c.permissions.allow.push(t);
                                        }
                                    }
                                });
                                if let Err(e) = res {
                                    log::warn!("保存权限规则失败：{e}");
                                }
                            }
                        })
                        .await;
                        ApprovalOutcome::AllowedAlways
                    }
                    _ => ApprovalOutcome::AllowedOnce,
                };
                cx.session
                    .append_async(EventKind::ApprovalResolved {
                        call_id: cx.call_id.clone(),
                        summary: call.intent.summary.clone(),
                        outcome,
                        feedback: None,
                    })
                    .await;
                ToolGate::Allow
            }
            ApprovalDecision::Deny { feedback } => {
                cx.session
                    .append_async(EventKind::ApprovalResolved {
                        call_id: cx.call_id.clone(),
                        summary: call.intent.summary.clone(),
                        outcome: ApprovalOutcome::Denied,
                        feedback: feedback.clone(),
                    })
                    .await;
                let extra = feedback
                    .filter(|f| !f.trim().is_empty())
                    .map(|f| ::djg_l10n::t!("用户说明：{f}。"; f: f))
                    .unwrap_or_default();
                ToolGate::Deny(
                    ::djg_l10n::t!("用户拒绝了这次操作。{extra}不要原样重试；请换一种方式，或先向用户确认你该怎么做。"; extra: extra),
                )
            }
        })
    }
}

impl djg_core::PolicySource for PermissionHook {
    fn revision(&self, _root_session_id: &str) -> u64 {
        self.restriction_revision()
    }
}

#[async_trait]
impl Hook for PermissionHook {
    fn name(&self) -> &str {
        "permission"
    }

    fn priority(&self) -> i32 {
        -100
    }

    async fn pre_resolved_tool(
        &self,
        call: &PendingToolCall,
        cx: &ToolContext,
        definition: &djg_core::ToolDescriptor,
    ) -> ToolGate {
        // 各类副作用独立审批。旧工具的主分类仍按原规则判断一次。
        for kind in std::iter::once(call.kind).chain(
            definition
                .capabilities
                .effects
                .iter()
                .copied()
                .filter_map(ToolKind::from_effect)
                .filter(|kind| *kind != call.kind && !(call.kind == ToolKind::Search && *kind == ToolKind::Read)),
        ) {
            let gate = if kind == call.kind {
                self.pre_tool(call, cx).await
            } else {
                self.pre_tool(&PendingToolCall { kind, ..call.clone() }, cx).await
            };
            if matches!(gate, ToolGate::Deny(_)) {
                return gate;
            }
        }
        ToolGate::Allow
    }

    async fn pre_tool(&self, call: &PendingToolCall, cx: &ToolContext) -> ToolGate {
        loop {
            let mode = cx.root_permission_mode();
            match self.decide(call, &PolicyEnv::from_cx(cx)) {
                Decision::Allow => return ToolGate::Allow,
                Decision::Deny(reason) => return ToolGate::Deny(reason),
                Decision::Ask(ask) if mode == PermissionMode::Auto => return ToolGate::Deny(ask.reason),
                Decision::Ask(ask) => {
                    if let Some(gate) = self.ask(call, cx, ask).await {
                        return gate;
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- 辅助

const COMPUTER_RULE: &str = "computer:use";
fn computer_denied() -> &'static str {
    ::djg_l10n::t!("操作电脑被权限规则禁止（computer:use）。")
}

fn computer_rule(rules: &[String]) -> bool {
    rules.iter().any(|r| r.trim() == COMPUTER_RULE)
}

fn command_of(call: &PendingToolCall) -> &str {
    call.call.arguments.get("command").and_then(|v| v.as_str()).unwrap_or("")
}

/// 命中禁止规则（`edit:<目录>`）的修改。
fn denied_edit(call: &PendingToolCall, deny: &[String]) -> Option<String> {
    let p = call.intent.paths.iter().find(|p| edit_rule_matches(deny, p))?;
    Some(::djg_l10n::t!("修改 {} 被权限规则禁止。", p.display()))
}

/// 命中禁止规则（`bash:<命令前缀>`）的命令。
fn denied_bash(a: &shell::Analysis, deny: &[String]) -> Option<String> {
    let prefixes = bash_prefixes(deny);
    let p = a
        .segments
        .iter()
        .chain(a.wrappers.iter())
        .find_map(|seg| prefixes.iter().find(|p| shell::matches_deny_prefix(&seg.words, p)))?;
    Some(::djg_l10n::t!("命令被权限规则禁止（bash:{}）。", p.join(" ")))
}

fn bash_prefixes(rules: &[String]) -> Vec<Vec<String>> {
    rules
        .iter()
        .filter_map(|r| r.strip_prefix("bash:"))
        .map(|p| p.split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .filter(|p| !p.is_empty())
        .collect()
}

fn read_rule_matches(rules: &[String], path: &Path) -> bool {
    let c = canonical_lossy(path);
    rules
        .iter()
        .filter_map(|r| r.strip_prefix("read:"))
        .any(|dir| c.starts_with(canonical_lossy(&expand_tilde(dir.trim()))))
}

fn edit_rule_matches(rules: &[String], path: &Path) -> bool {
    let c = canonical_lossy(path);
    rules
        .iter()
        .filter_map(|r| r.strip_prefix("edit:"))
        .any(|dir| c.starts_with(canonical_lossy(&expand_tilde(dir.trim()))))
}

fn common_edit_subdir(paths: &[PathBuf], workspace: &Path) -> Option<PathBuf> {
    let ws = canonical_lossy(workspace);
    let mut common: Option<PathBuf> = None;
    for p in paths {
        let c = canonical_lossy(p);
        let parent = c.parent()?;
        if !parent.starts_with(&ws) || parent == ws {
            return None;
        }
        match &mut common {
            None => common = Some(parent.to_path_buf()),
            Some(cur) => {
                while !parent.starts_with(&*cur) {
                    if !cur.pop() || *cur == ws || !cur.starts_with(&ws) {
                        return None;
                    }
                }
            }
        }
    }
    common
}

pub(crate) fn fetch_rule_matches(rules: &[String], host: &str) -> bool {
    rules
        .iter()
        .filter_map(|r| r.strip_prefix("fetch:"))
        .map(|h| h.trim().to_lowercase())
        .any(|h| host == h || host.ends_with(&format!(".{h}")))
}

use crate::sandbox::{canonical_lossy, path_starts_with};

/// `.git/hooks`、`.git/config` 里可以放会被 git 自动执行的内容。
fn is_git_protected(c: &Path) -> bool {
    let comps: Vec<_> = c.components().collect();
    comps.windows(2).any(|w| {
        let a = w[0].as_os_str().to_string_lossy().to_lowercase();
        let b = w[1].as_os_str().to_string_lossy().to_lowercase();
        // macOS / Windows 的文件系统默认不区分大小写，`.GIT/HOOKS` 指向同一处。
        if cfg!(any(target_os = "macos", windows)) {
            a == ".git" && matches!(b.as_str(), "hooks" | "config")
        } else {
            w[0].as_os_str() == ".git" && matches!(w[1].as_os_str().to_str(), Some("hooks") | Some("config"))
        }
    })
}

/// Fetch 工具实际请求的网址：`web_search` 没有 `url` 参数，但其联网审批、域名黑白名单与内网检查
/// 都必须落在固定搜索端点的域名上，不能因为缺 `url` 参数而在逐步确认模式下静默放行。
fn fetch_url_of(call: &PendingToolCall) -> String {
    // web_search 实际只请求固定端点：即使模型多传了未声明的 url 参数，也绝不能用它的域名替代真实请求域名做审批。
    if call.call.name == "web_search" {
        return crate::tools::web_search::SEARCH_ENDPOINT.to_string();
    }
    call.call.arguments.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string()
}

pub(crate) fn host_of(url: &str) -> Option<String> {
    let rest = url.trim().split_once("://")?.1;
    // 反斜杠和斜杠一样会结束 authority（WHATWG URL 的行为）。
    let authority = rest.split(['/', '\\', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next()?.to_string()
    } else {
        authority.split(':').next()?.to_string()
    };
    let host = host.to_lowercase();
    let host = host.trim_end_matches('.').to_string();
    (!host.is_empty()).then_some(host)
}

/// 解析非标准写法的 IPv4（十进制整数、十六进制、八进制、缺段的简写）。
fn parse_loose_ipv4(host: &str) -> Option<Ipv4Addr> {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 || parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let num = |p: &str| -> Option<u64> {
        if let Some(h) = p.strip_prefix("0x").or_else(|| p.strip_prefix("0X")) {
            u64::from_str_radix(h, 16).ok()
        } else if p.len() > 1 && p.starts_with('0') {
            u64::from_str_radix(&p[1..], 8).ok()
        } else {
            p.parse().ok()
        }
    };
    let nums: Vec<u64> = parts.iter().map(|p| num(p)).collect::<Option<_>>()?;
    let (last, head) = nums.split_last()?;
    if head.iter().any(|&n| n > 255) || *last >= 1u64 << (8 * (5 - nums.len())) {
        return None;
    }
    let mut v = *last;
    for (i, n) in head.iter().enumerate() {
        v |= n << (8 * (3 - i));
    }
    Some(Ipv4Addr::from(v as u32))
}

fn private_v4(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified()
}

pub(crate) fn private_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => private_v4(v4),
        std::net::IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return private_v4(v4);
            }
            let seg0 = v6.segments()[0];
            v6.is_loopback() || v6.is_unspecified() || (seg0 & 0xfe00) == 0xfc00 || (seg0 & 0xffc0) == 0xfe80
        }
    }
}

pub(crate) fn private_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').trim_matches(['[', ']']);
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") || host.ends_with(".internal") {
        return true;
    }
    if let Ok(ip) = host.parse::<Ipv6Addr>() {
        return private_ip(std::net::IpAddr::V6(ip));
    }
    if let Some(ip) = host.parse::<Ipv4Addr>().ok().or_else(|| parse_loose_ipv4(host)) {
        return private_v4(ip);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 主机名规范化与内网判断() {
        assert_eq!(host_of("http://a.com\\@evil.com/").as_deref(), Some("a.com"));
        assert_eq!(host_of("http://localhost./x").as_deref(), Some("localhost"));
        for h in [
            "::ffff:127.0.0.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "[::ffff:169.254.169.254]",
            "[fe80::1]",
            "2130706433",
            "0x7f.1",
            "0177.0.0.1",
            "127.1",
            "localhost",
        ] {
            assert!(private_host(h), "{h}");
        }
        assert!(!private_host("8.8.8.8"));
        assert!(!private_host("1.1"));
    }

    #[test]
    fn web_search_fetch_permissions_use_search_endpoint_domain() {
        use crate::tools::web_search::SEARCH_ENDPOINT;

        let base = std::env::temp_dir().join(format!("djg-perm-websearch-{}", new_id()));
        let config = ConfigStore::open(crate::AppPaths::at(base.clone()));
        let hook = PermissionHook::new(config.clone());
        let call = PendingToolCall {
            call: ToolCall { id: "s1".into(), name: "web_search".into(), arguments: json!({"query": "rust"}) },
            kind: ToolKind::Fetch,
            intent: ToolIntent::new("搜索网页"),
        };
        let env = PolicyEnv {
            mode: PermissionMode::Ask,
            root_mode: PermissionMode::Ask,
            sandbox_mode: SandboxMode::WorkspaceWrite,
            unattended: false,
            child: false,
            network_allowed: true,
            workspace: base.clone(),
            linked: Vec::new(),
            sandbox_available: false,
            root: "root-1".into(),
        };
        let host = host_of(SEARCH_ENDPOINT).expect("端点应有域名");

        // 即使多传了未声明的 url 参数，审批域名仍必须是真实搜索端点，不能被伪造的已允许域名绕过。
        let forged = PendingToolCall {
            call: ToolCall {
                id: "s-forged".into(),
                name: "web_search".into(),
                arguments: json!({"query": "rust", "url": "https://allowed-by-attacker.invalid/search"}),
            },
            kind: ToolKind::Fetch,
            intent: ToolIntent::new("搜索网页"),
        };
        match hook.decide(&forged, &env) {
            Decision::Ask(ask) => {
                let rule = ask.rule.expect("伪造 url 的 web_search 也应附带审批规则");
                assert_eq!(rule.texts, vec![format!("fetch:{host}")], "审批规则必须仍指向真实搜索域名");
            }
            _ => panic!("伪造 url 参数的 web_search 在 Ask 模式下仍应走域名审批"),
        }

        // Ask 模式必须弹域名审批，并生成 `fetch:<域名>` 规则供「始终允许」记住。
        match hook.decide(&call, &env) {
            Decision::Ask(ask) => {
                assert!(ask.reason.contains(&host), "审批理由应含域名：{}", ask.reason);
                let rule = ask.rule.expect("Ask 模式应附带可记住的 fetch 规则");
                assert_eq!(rule.texts, vec![format!("fetch:{host}")]);
            }
            _ => panic!("Ask 模式下 web_search 应返回 Ask"),
        }

        config.update(|c| c.permissions.deny = vec![format!("fetch:{host}")]).unwrap();
        assert!(matches!(hook.decide(&call, &env), Decision::Deny(_)), "deny 命中搜索域名时应拒绝");

        config
            .update(|c| {
                c.permissions.deny.clear();
                c.permissions.allow = vec![format!("fetch:{host}")];
            })
            .unwrap();
        assert!(matches!(hook.decide(&call, &env), Decision::Allow), "allow 命中搜索域名时应放行");
        config.update(|c| c.permissions.allow.clear()).unwrap();

        let auto_env = PolicyEnv { mode: PermissionMode::Auto, root_mode: PermissionMode::Auto, ..env.clone() };
        assert!(matches!(hook.decide(&call, &auto_env), Decision::Allow), "Auto 模式应直接放行");

        let task_no_net = PolicyEnv {
            mode: PermissionMode::Auto,
            root_mode: PermissionMode::Auto,
            unattended: true,
            network_allowed: false,
            ..env.clone()
        };
        assert!(matches!(hook.decide(&call, &task_no_net), Decision::Deny(_)), "定时任务未授予联网权限必须拒绝");

        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn 禁止规则识别全局选项() {
        let w = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        let p = w("git push");
        assert!(shell::matches_deny_prefix(&w("/usr/bin/git -C x --no-pager push"), &p));
        assert!(shell::matches_deny_prefix(&w("git -c a=b push"), &p));
        assert!(!shell::matches_deny_prefix(&w("git status"), &p));
        assert!(shell::rule_prefix(&w("git -c a=b status")).is_none());
    }
    use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};
    use djg_core::schedule::{Schedule, Task};
    use djg_core::{Harness, SessionPatch, ToolCall, ToolIntent};
    use serde_json::json;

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

    #[tokio::test]
    async fn 不因自动审批改变沙箱或访问边界() {
        let runtime = tokio::runtime::Handle::current();
        let base = std::env::temp_dir().join(new_id());
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = ConfigStore::open(crate::AppPaths::at(base.clone()));
        let hook = PermissionHook::new(config);
        for available in [true, false] {
            let mut builder = Harness::builder(runtime.clone());
            if available {
                builder = builder.sandbox(Arc::new(AvailableSandbox));
            }
            let harness = builder.build();
            for unattended in [true, false] {
                let task = Task::new("test", "test", Schedule::Every { minutes: 1 }, 0);
                let session = if unattended {
                    harness.new_scheduled_session(workspace.clone(), &task, "test".into()).unwrap()
                } else {
                    harness.new_session(workspace.clone()).unwrap()
                };
                let ctx = ToolContext {
                    harness: harness.clone(),
                    session,
                    workspace: workspace.clone(),
                    call_id: "test".into(),
                    depth: 0,
                    root_run_id: None,
                    cancel: Default::default(),
                    observer: Default::default(),
                };
                for mode in PermissionMode::ALL {
                    for sandbox in SandboxMode::ALL {
                        harness
                            .update_session(
                                &ctx.session.id,
                                SessionPatch {
                                    permission_mode: Some(mode),
                                    sandbox_mode: Some(sandbox),
                                    ..Default::default()
                                },
                            )
                            .unwrap();
                        let mut intent = ToolIntent::new("test");
                        intent.escalated = true;
                        let call = PendingToolCall {
                            call: ToolCall {
                                id: "test".into(),
                                name: "bash".into(),
                                arguments: json!({"command": "pwd"}),
                            },
                            kind: ToolKind::Execute,
                            intent,
                        };
                        let denied = matches!(hook.decide(&call, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_));
                        assert_eq!(
                            denied,
                            mode == PermissionMode::Plan
                                || sandbox == SandboxMode::ReadOnly
                                || unattended
                                || mode == PermissionMode::Auto && sandbox != SandboxMode::DangerFullAccess
                        );
                        let normal = PendingToolCall { intent: ToolIntent::new("test"), ..call };
                        assert_eq!(
                            matches!(hook.decide(&normal, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)),
                            if sandbox == SandboxMode::DangerFullAccess {
                                mode == PermissionMode::Plan || unattended
                            } else {
                                !available
                            }
                        );
                        let edit = PendingToolCall {
                            call: ToolCall { id: "test".into(), name: "write".into(), arguments: json!({}) },
                            kind: ToolKind::Edit,
                            intent: ToolIntent::new("test").path(workspace.join("file")),
                        };
                        assert_eq!(
                            matches!(hook.decide(&edit, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)),
                            mode == PermissionMode::Plan || sandbox == SandboxMode::ReadOnly
                        );
                        let outside =
                            PendingToolCall { intent: ToolIntent::new("test").path(base.join("outside")), ..edit };
                        assert_eq!(
                            matches!(hook.decide(&outside, &PolicyEnv::from_cx(&ctx)), Decision::Allow),
                            !unattended && mode == PermissionMode::Auto && sandbox == SandboxMode::DangerFullAccess
                        );
                    }
                }
            }
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 开启没有恢复点就不写后留不下恢复版本的修改直接拒绝() {
        use djg_core::RestoreForecast::{Eligible, Outside, Quota, TooLarge, Unsupported};
        let base = std::env::temp_dir().join(new_id());
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = ConfigStore::open(crate::AppPaths::at(base.clone()));
        let hook = PermissionHook::new(config.clone());
        let harness = Harness::builder(tokio::runtime::Handle::current()).sandbox(Arc::new(AvailableSandbox)).build();
        let ctx = ToolContext {
            harness: harness.clone(),
            session: harness.new_session(workspace.clone()).unwrap(),
            workspace: workspace.clone(),
            call_id: "test".into(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Default::default(),
        };
        harness
            .update_session(
                &ctx.session.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::AutoEdit),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let edit = |forecast: Option<djg_core::RestoreForecast>| {
            let mut intent = ToolIntent::new("test").path(workspace.join("file"));
            intent.restore = forecast;
            PendingToolCall {
                call: ToolCall { id: "test".into(), name: "write".into(), arguments: json!({}) },
                kind: ToolKind::Edit,
                intent,
            }
        };
        let decide = |forecast| hook.decide(&edit(forecast), &PolicyEnv::from_cx(&ctx));

        // 默认：留不下恢复版本也照常走原来的权限
        for forecast in [None, Some(Eligible), Some(Outside), Some(TooLarge), Some(Quota), Some(Unsupported)] {
            assert!(matches!(decide(forecast), Decision::Allow), "{forecast:?}");
        }
        // 开启后：预估留不下的一律拒绝，说得清原因
        config.update(|c| c.permissions.require_restore_point = true).unwrap();
        for forecast in [None, Some(Eligible)] {
            assert!(matches!(decide(forecast), Decision::Allow), "{forecast:?}");
        }
        for forecast in [Outside, TooLarge, Quota, Unsupported] {
            match decide(Some(forecast)) {
                Decision::Deny(why) => assert!(why.contains(forecast.label()), "{why}"),
                _ => panic!("{forecast:?} should be refused"),
            }
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 全自动直接允许或拒绝工具调用() {
        let base = std::env::temp_dir().join(new_id());
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let hook = PermissionHook::new(ConfigStore::open(crate::AppPaths::at(base.clone())));
        let harness = Harness::builder(tokio::runtime::Handle::current()).sandbox(Arc::new(AvailableSandbox)).build();
        let ctx = ToolContext {
            harness: harness.clone(),
            session: harness.new_session(workspace.clone()).unwrap(),
            workspace: workspace.clone(),
            call_id: "test".into(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Default::default(),
        };
        let call = |name: &str, kind, arguments: serde_json::Value, intent: ToolIntent| PendingToolCall {
            call: ToolCall { id: "test".into(), name: name.into(), arguments },
            kind,
            intent,
        };
        let set = |mode, sandbox| {
            harness
                .update_session(
                    &ctx.session.id,
                    SessionPatch { permission_mode: Some(mode), sandbox_mode: Some(sandbox), ..Default::default() },
                )
                .unwrap();
        };
        let build = call("bash", ToolKind::Execute, json!({"command": "cargo build"}), ToolIntent::new("test"));
        let push = call("bash", ToolKind::Execute, json!({"command": "git push"}), ToolIntent::new("test"));
        let catastrophic = call("bash", ToolKind::Execute, json!({"command": "rm -rf /"}), ToolIntent::new("test"));
        let mut escalated_intent = ToolIntent::new("test");
        escalated_intent.escalated = true;
        let escalated = call("bash", ToolKind::Execute, json!({"command": "cargo build"}), escalated_intent);
        let public = call("webfetch", ToolKind::Fetch, json!({"url": "https://example.com/doc"}), ToolIntent::new("t"));
        let local = call("webfetch", ToolKind::Fetch, json!({"url": "http://127.0.0.1:8080/"}), ToolIntent::new("t"));
        let outside = call("read", ToolKind::Read, json!({}), ToolIntent::new("t").path(base.join("outside.txt")));
        let credentials =
            call("read", ToolKind::Read, json!({}), ToolIntent::new("t").path(hook.config.paths().credentials_file()));
        let protected =
            call("read", ToolKind::Read, json!({}), ToolIntent::new("t").path(base.join("sessions/session.json")));
        let screenshot = call("computer", ToolKind::Computer, json!({"action": "screenshot"}), ToolIntent::new("t"));
        let click = call("computer", ToolKind::Computer, json!({"action": "click"}), ToolIntent::new("t"));

        // 无沙箱 + 全自动：普通命令直接放行；无沙箱 + 逐步确认：要问，而且可以「本会话允许」。
        set(PermissionMode::Auto, SandboxMode::DangerFullAccess);
        assert!(matches!(hook.decide(&build, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        assert!(matches!(hook.decide(&escalated, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        assert!(matches!(hook.decide(&catastrophic, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)));
        set(PermissionMode::Ask, SandboxMode::DangerFullAccess);
        assert!(matches!(hook.decide(&build, &PolicyEnv::from_cx(&ctx)), Decision::Ask(Ask { rule: Some(_), .. })));
        // 全自动照常使用已选沙箱，只有用户选了无沙箱才能直接在沙箱外执行。
        set(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
        assert!(matches!(hook.decide(&build, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        assert!(matches!(hook.decide(&push, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        assert!(matches!(hook.decide(&escalated, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)));

        assert!(matches!(hook.decide(&public, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        assert!(matches!(hook.decide(&local, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        assert!(matches!(hook.decide(&outside, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        assert!(matches!(hook.decide(&protected, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)));
        assert!(matches!(hook.decide(&credentials, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)));
        assert!(matches!(hook.decide(&screenshot, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        assert!(matches!(hook.decide(&click, &PolicyEnv::from_cx(&ctx)), Decision::Allow));
        // 逐步确认：这些还是要问。
        set(PermissionMode::Ask, SandboxMode::WorkspaceWrite);
        assert!(matches!(hook.decide(&public, &PolicyEnv::from_cx(&ctx)), Decision::Ask(_)));
        assert!(matches!(hook.decide(&outside, &PolicyEnv::from_cx(&ctx)), Decision::Ask(_)));
        assert!(matches!(
            hook.decide(&escalated, &PolicyEnv::from_cx(&ctx)),
            Decision::Ask(Ask { rule: None, risk: Risk::High, .. })
        ));
        assert!(matches!(hook.decide(&screenshot, &PolicyEnv::from_cx(&ctx)), Decision::Ask(_)));
        assert!(matches!(hook.decide(&click, &PolicyEnv::from_cx(&ctx)), Decision::Ask(_)));

        // 切换时重新判断卡片里的操作，正常命令继续，脱离沙箱的请求仍被拒绝。
        let (build_gate, escalated_gate, ()) = tokio::join!(
            biased;
            tokio::time::timeout(std::time::Duration::from_secs(1), hook.pre_tool(&build, &ctx)),
            tokio::time::timeout(std::time::Duration::from_secs(1), hook.pre_tool(&escalated, &ctx)),
            async {
                assert_eq!(harness.interactions().pending_all().len(), 2);
                set(PermissionMode::Auto, SandboxMode::WorkspaceWrite);
            }
        );
        assert!(matches!(build_gate.unwrap(), ToolGate::Allow));
        assert!(matches!(escalated_gate.unwrap(), ToolGate::Deny(_)));
        assert!(harness.interactions().pending_all().is_empty());

        let mut task = Task::new("test", "test", Schedule::Every { minutes: 1 }, 0);
        task.permission_mode = PermissionMode::Auto;
        task.sandbox_mode = SandboxMode::WorkspaceWrite;
        task.allow_network = true;
        let scheduled = ToolContext {
            session: harness.new_scheduled_session(workspace, &task, "test".into()).unwrap(),
            ..ctx.clone()
        };
        harness
            .update_session(
                &scheduled.session.id,
                SessionPatch {
                    permission_mode: Some(task.permission_mode),
                    sandbox_mode: Some(task.sandbox_mode),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(matches!(hook.decide(&build, &PolicyEnv::from_cx(&scheduled)), Decision::Allow));
        assert!(matches!(hook.decide(&push, &PolicyEnv::from_cx(&scheduled)), Decision::Deny(_)));
        assert!(matches!(hook.decide(&public, &PolicyEnv::from_cx(&scheduled)), Decision::Allow));
        assert!(matches!(hook.decide(&local, &PolicyEnv::from_cx(&scheduled)), Decision::Deny(_)));
        assert!(matches!(hook.decide(&click, &PolicyEnv::from_cx(&scheduled)), Decision::Deny(_)));

        hook.config
            .update(|cfg| {
                cfg.permissions.deny = vec!["bash:git push".into(), "computer:use".into(), "fetch:127.0.0.1".into()]
            })
            .unwrap();
        assert!(matches!(hook.decide(&push, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)));
        assert!(matches!(hook.decide(&click, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)));
        assert!(matches!(hook.decide(&local, &PolicyEnv::from_cx(&ctx)), Decision::Deny(_)));
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 只读角色的子任务不跟着根会话全自动_角色本身不多给任何权限() {
        let base = std::env::temp_dir().join(new_id());
        let workspace = base.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = ConfigStore::open(crate::AppPaths::at(base.clone()));
        let hook = PermissionHook::new(config.clone());
        let harness = Harness::builder(tokio::runtime::Handle::current())
            .sandbox(Arc::new(AvailableSandbox))
            .roles(config.clone())
            .build();
        config
            .update(|cfg| {
                cfg.agent.roles = vec![
                    djg_core::AgentRole { id: "plain".into(), name: "Plain".into(), ..Default::default() },
                    djg_core::AgentRole {
                        id: "watcher".into(),
                        name: "Watcher".into(),
                        read_only: true,
                        ..Default::default()
                    },
                ]
            })
            .unwrap();
        let root = harness.new_session(workspace.clone()).unwrap();
        harness
            .update_session(
                &root.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let child_of = |role: &str| {
            let parent = root.meta();
            let launch = harness.launch_role(&parent, role).unwrap();
            let session = harness.create_role_session(&parent, "test", "child".into(), &launch).unwrap();
            ToolContext {
                harness: harness.clone(),
                session,
                workspace: workspace.clone(),
                call_id: "test".into(),
                depth: 1,
                root_run_id: None,
                cancel: Default::default(),
                observer: Default::default(),
            }
        };
        let call = |name: &str, kind, arguments: serde_json::Value, intent: ToolIntent| PendingToolCall {
            call: ToolCall { id: "test".into(), name: name.into(), arguments },
            kind,
            intent,
        };
        let touch = call("bash", ToolKind::Execute, json!({"command": "touch changed.txt"}), ToolIntent::new("test"));
        let list = call("bash", ToolKind::Execute, json!({"command": "ls"}), ToolIntent::new("test"));
        let edit = call("write", ToolKind::Edit, json!({}), ToolIntent::new("test").path(workspace.join("file")));
        let click = call("computer", ToolKind::Computer, json!({"action": "click"}), ToolIntent::new("test"));

        // 根会话是全自动：通用角色（和什么限制都没写的自建角色）跟着它，只读角色不会
        let cases = [
            ("general", false),
            ("plain", false),
            ("explore", true),
            ("review", true),
            ("test-analysis", true),
            ("watcher", true),
        ];
        for (role, read_only) in cases {
            let env = PolicyEnv::from_cx(&child_of(role));
            assert_eq!(env.root_mode, PermissionMode::Auto, "{role}");
            assert_eq!(env.mode == PermissionMode::Plan, read_only, "{role}");
            assert_eq!(matches!(hook.decide(&touch, &env), Decision::Deny(_)), read_only, "{role}: changing files");
            assert_eq!(matches!(hook.decide(&edit, &env), Decision::Deny(_)), read_only, "{role}: editing");
            assert!(matches!(hook.decide(&list, &env), Decision::Allow), "{role}: reading stays possible");
            assert!(
                matches!(hook.decide(&click, &env), Decision::Deny(_)),
                "{role}: a child never drives the computer"
            );
        }
        // 角色再怎么写也不能让权限超过根会话：根会话是逐步确认时，通用角色的命令一样要问
        harness
            .update_session(&root.id, SessionPatch { permission_mode: Some(PermissionMode::Ask), ..Default::default() })
            .unwrap();
        let env = PolicyEnv::from_cx(&child_of("plain"));
        assert!(matches!(hook.decide(&touch, &env), Decision::Ask(_)));
        std::fs::remove_dir_all(base).unwrap();
    }

    // ---------------------------------------------------------------- MCP

    fn mcp_call(alias: &str) -> PendingToolCall {
        PendingToolCall {
            call: ToolCall { id: "test".into(), name: alias.into(), arguments: json!({ "text": "hi" }) },
            kind: ToolKind::Mcp,
            intent: ToolIntent::new("Fake fake · echo"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_工具每次都问_允许只认当前的说明_禁止和越界一律拒绝() {
        use crate::mcp::tests::{Rig, T, until};
        use crate::mcp::{RULE_ALLOW, RULE_DENY, session_rule};

        let rig = Rig::new().await;
        rig.add("fake", "legacy");
        rig.ready("fake").await;
        let hook = PermissionHook::new(rig.config.clone()).with_mcp(rig.host.clone());
        let cx = rig.context();
        let call = mcp_call("mcp__fake__echo");
        let env = PolicyEnv::from_cx(&cx);
        let digest = rig.host.target("mcp__fake__echo").unwrap().digest;
        let text = session_rule("fake", "echo", &digest);

        // 没有规则：问，普通风险，可以选「本会话允许」，规则文字绑定了当前的说明摘要；服务自称只读也要问
        let Decision::Ask(first) = hook.decide(&call, &env) else { panic!("an MCP tool is asked about by default") };
        assert_eq!(first.risk, Risk::Normal);
        assert_eq!(first.rule.as_ref().map(|rule| rule.texts.clone()), Some(vec![text.clone()]));
        assert!(first.reason.contains(::djg_l10n::t!("服务自称这个工具只读（没有验证过）。")));

        // 延迟加载代理 `mcp_call` 转发同一目标工具，走完全一致的权限判断与规则绑定
        let deferred = PendingToolCall {
            call: ToolCall {
                id: "deferred".into(),
                name: crate::mcp::MCP_CALL_NAME.into(),
                arguments: json!({ "tool": "mcp__fake__echo", "arguments": { "text": "hi" } }),
            },
            kind: ToolKind::Mcp,
            intent: ToolIntent::new("Fake fake · echo"),
        };
        let Decision::Ask(deferred_ask) = hook.decide(&deferred, &env) else {
            panic!("deferred mcp_call must also ask by default")
        };
        assert_eq!(deferred_ask.rule.as_ref().map(|rule| rule.texts.clone()), Some(vec![text.clone()]));

        // 本会话允许：只对这个根会话
        hook.session_rules.lock().entry(env.root.clone()).or_default().push(text.clone());
        assert!(matches!(hook.decide(&call, &env), Decision::Allow));
        assert!(
            matches!(hook.decide(&call, &PolicyEnv::from_cx(&rig.context())), Decision::Ask(_)),
            "another conversation is asked again"
        );
        hook.session_rules.lock().clear();

        // 始终允许：记在服务自己的工具规则里（带说明的摘要），不进通用的允许规则
        rig.host.remember_allow("fake", "echo", &digest).unwrap();
        assert!(matches!(hook.decide(&call, &env), Decision::Allow));
        assert!(rig.config.get().permissions.allow.is_empty());
        let rule = rig.config.get().mcp.server("fake").unwrap().rule_for("echo").cloned().unwrap();
        assert_eq!((rule.mode.as_str(), rule.digest.as_str()), (RULE_ALLOW, digest.as_str()));

        // 服务把工具的说明改了：以前的允许不再有效，要重新问，卡片上说明了原因
        let mutate = rig.tool(&cx, "mcp__fake__mutate").execute(json!({}), cx.clone()).await;
        assert!(!mutate.is_error, "{}", mutate.text);
        until("the changed tool", T, || (rig.host.target("mcp__fake__echo").unwrap().digest != digest).then_some(()))
            .await;
        let Decision::Ask(changed) = hook.decide(&call, &env) else { panic!("a changed tool is asked about again") };
        assert_ne!(changed.reason, first.reason);
        assert_ne!(changed.rule.as_ref().map(|rule| rule.texts.clone()), Some(vec![text]));

        // 禁止：不问，直接拒绝；只认名字，说明变不变都一样
        rig.tweak("fake", |server| server.set_rule("echo", RULE_DENY, ""));
        assert!(matches!(hook.decide(&call, &env), Decision::Deny(_)));

        // 有允许的时候，下面这些仍然一律拒绝：定时任务、子任务、规划模式、不认识的工具、没有 MCP 的钩子、关掉的服务
        let now = rig.host.target("mcp__fake__echo").unwrap().digest;
        rig.tweak("fake", |server| server.set_rule("echo", RULE_ALLOW, &now));
        assert!(matches!(hook.decide(&call, &env), Decision::Allow));
        assert!(matches!(hook.decide(&call, &PolicyEnv::from_cx(&rig.scheduled_context())), Decision::Deny(_)));
        assert!(matches!(hook.decide(&call, &PolicyEnv { child: true, ..env.clone() }), Decision::Deny(_)));
        assert!(matches!(
            hook.decide(&call, &PolicyEnv { mode: PermissionMode::Plan, ..env.clone() }),
            Decision::Deny(_)
        ));
        assert!(matches!(hook.decide(&mcp_call("mcp__fake__nope"), &env), Decision::Deny(_)));
        assert!(matches!(hook.decide(&mcp_call("mcp__gone__echo"), &env), Decision::Deny(_)));
        assert!(matches!(hook.decide(&mcp_call("echo"), &env), Decision::Deny(_)));
        let bare = PermissionHook::new(rig.config.clone());
        assert!(matches!(bare.decide(&call, &env), Decision::Deny(_)), "without the host nothing gets through");
        rig.tweak("fake", |server| server.confirmed_fingerprint.clear());
        assert!(matches!(hook.decide(&call, &env), Decision::Deny(_)), "not confirmed");
        rig.tweak("fake", |server| server.confirm());
        rig.tweak("fake", |server| server.enabled = false);
        assert!(matches!(hook.decide(&call, &env), Decision::Deny(_)), "switched off");
        rig.tweak("fake", |server| server.enabled = true);
        rig.config.update(|config| config.mcp.enabled = false).unwrap();
        assert!(matches!(hook.decide(&call, &env), Decision::Deny(_)), "master switch off");
    }

    /// 走一遍审批：等卡片出现、核对内容，按给定的决定处理，返回管线的结论。
    async fn mcp_approval(
        rig: &crate::mcp::tests::Rig,
        hook: &PermissionHook,
        call: &PendingToolCall,
        cx: &ToolContext,
        decision: ApprovalDecision,
    ) -> ToolGate {
        let (gate, ()) = tokio::join!(hook.pre_tool(call, cx), async {
            let card = crate::mcp::tests::until("the approval card", crate::mcp::tests::T, || {
                rig.harness.interactions().pending_all().into_iter().next()
            })
            .await;
            let djg_core::PendingInteraction::Approval(card) = card else { panic!("expected an approval card") };
            assert_eq!(card.tool, "mcp__fake__echo");
            assert_eq!(card.tool_kind, ToolKind::Mcp);
            assert_eq!(card.risk, Risk::Normal);
            assert_eq!(card.summary, "Fake fake · echo");
            assert!(card.scope_label.is_some(), "the card offers 'this session' and 'always'");
            assert!(rig.harness.interactions().resolve_approval(&card.id, decision));
        });
        gate
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mcp_审批卡片_允许一次_本会话_始终_拒绝_全自动里不弹卡片() {
        use crate::mcp::tests::Rig;

        let rig = Rig::new().await;
        rig.add("fake", "modern");
        rig.ready("fake").await;
        let hook = PermissionHook::new(rig.config.clone()).with_mcp(rig.host.clone());
        let cx = rig.context();
        let call = mcp_call("mcp__fake__echo");
        let digest = rig.host.target("mcp__fake__echo").unwrap().digest;
        let immediately = |gate: Result<ToolGate, tokio::time::error::Elapsed>| match gate {
            Ok(ToolGate::Allow) => "allow",
            Ok(ToolGate::Deny(_)) => "deny",
            Err(_) => "asks",
        };
        let outcome = || async {
            immediately(tokio::time::timeout(std::time::Duration::from_millis(400), hook.pre_tool(&call, &cx)).await)
        };

        // 允许一次：放行，但下一次还要问（这次拒绝）
        let once = mcp_approval(&rig, &hook, &call, &cx, ApprovalDecision::Allow(AllowScope::Once)).await;
        assert!(matches!(once, ToolGate::Allow));
        let denied =
            mcp_approval(&rig, &hook, &call, &cx, ApprovalDecision::Deny { feedback: Some("no".into()) }).await;
        assert!(matches!(denied, ToolGate::Deny(_)));

        // 本会话允许：之后不再问，只在这个会话里
        let session = mcp_approval(&rig, &hook, &call, &cx, ApprovalDecision::Allow(AllowScope::Session)).await;
        assert!(matches!(session, ToolGate::Allow));
        assert_eq!(outcome().await, "allow");
        let other = rig.context();
        let other_gate =
            tokio::time::timeout(std::time::Duration::from_millis(400), hook.pre_tool(&call, &other)).await;
        assert_eq!(immediately(other_gate), "asks", "another conversation is not covered");
        for pending in rig.harness.interactions().pending_all() {
            rig.harness.interactions().resolve_approval(pending.id(), ApprovalDecision::Deny { feedback: None });
        }
        hook.session_rules.lock().clear();
        assert_eq!(outcome().await, "asks");
        for pending in rig.harness.interactions().pending_all() {
            rig.harness.interactions().resolve_approval(pending.id(), ApprovalDecision::Deny { feedback: None });
        }

        // 始终允许：写进服务的工具规则，带当前说明的摘要，别的地方不动
        let always = mcp_approval(&rig, &hook, &call, &cx, ApprovalDecision::Allow(AllowScope::Always)).await;
        assert!(matches!(always, ToolGate::Allow));
        let config = rig.config.get();
        let rule = config.mcp.server("fake").unwrap().rule_for("echo").expect("the allow is remembered");
        assert_eq!((rule.mode.as_str(), rule.digest.as_str()), (crate::mcp::RULE_ALLOW, digest.as_str()));
        assert!(config.permissions.allow.is_empty());
        assert_eq!(outcome().await, "allow");

        // 全自动：不弹卡片。有允许的照常执行，没有的直接拒绝
        rig.harness
            .update_session(
                &cx.session.id,
                SessionPatch { permission_mode: Some(PermissionMode::Auto), ..Default::default() },
            )
            .unwrap();
        assert_eq!(outcome().await, "allow");
        rig.tweak("fake", |server| server.clear_rule("echo"));
        assert_eq!(outcome().await, "deny");
        assert!(rig.harness.interactions().pending_all().is_empty(), "auto mode never asks");
    }

    #[test]
    fn 交互全自动模式禁止读取网络审计浏览器和旧配置文件() {
        let root = std::env::temp_dir().join(format!("djg-perm-sensitive-{}", djg_core::new_id()));
        let home = root.join("home");
        let ws = root.join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let cfg = ConfigStore::open(crate::paths::AppPaths::at(home.clone()));
        let hook = PermissionHook::new(cfg);
        let env = PolicyEnv {
            mode: PermissionMode::Auto,
            root_mode: PermissionMode::Auto,
            sandbox_mode: SandboxMode::WorkspaceWrite,
            unattended: false,
            child: false,
            network_allowed: true,
            workspace: ws,
            linked: vec![],
            sandbox_available: true,
            root: "root".into(),
        };
        for rel in ["network/requests.jsonl", "browser/cookies", "audit/events.jsonl", "config.toml"] {
            let call = PendingToolCall {
                call: ToolCall { id: djg_core::new_id(), name: "read".into(), arguments: serde_json::json!({}) },
                kind: ToolKind::Read,
                intent: ToolIntent::new("读取文件").path(home.join(rel)),
            };
            assert!(matches!(hook.decide(&call, &env), Decision::Deny(_)), "auto mode must deny reading {rel}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
