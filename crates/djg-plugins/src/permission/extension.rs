//! 权限扩展与内置策略取交集。允许名单用于限定范围，不能授予内置策略未给出的权限。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use djg_core::tool::ToolFilter;
use djg_core::{PendingToolCall, SandboxMode, SessionMeta, Tool, ToolEffect, ToolKind};

use super::PolicyEnv;

pub enum Restriction {
    /// 使用现有判断，不提升权限。
    Inherit,
    /// 仅可人工批准一次，不允许持久化为放行规则。
    Confirm(String),
    Deny(String),
}

/// 判断必须无副作用，能力摘要也会调用。动态规则变化时必须更新版本。
pub trait PermissionPolicy: Send + Sync {
    fn id(&self) -> &str;
    fn revision(&self) -> u64;
    fn check(&self, call: &PendingToolCall, env: &PolicyEnv) -> Restriction;
}

/// 按工具名限定范围，适用于脚本、定制发行版和子任务。空的显式允许名单禁止所有工具。
#[derive(Default)]
pub struct ToolRules {
    pub only: Option<BTreeSet<String>>,
    pub deny: BTreeSet<String>,
    pub confirm: BTreeSet<String>,
}

impl ToolRules {
    fn permits(&self, name: &str) -> bool {
        !self.deny.contains(name) && self.only.as_ref().is_none_or(|names| names.contains(name))
    }

    /// 同一份不可变规则用于模型可见性与实际工具调用。
    pub fn plugin(self) -> crate::AppPlugin {
        crate::AppPlugin::new("access.tools", move |mut b, services| {
            let rules = Arc::new(self);
            b.tool_filter(rules.clone());
            services.restrict(rules)?;
            Ok(b)
        })
    }
}

impl ToolFilter for ToolRules {
    fn allows(&self, tool: &dyn Tool, _: &SessionMeta) -> bool {
        self.permits(tool.name())
    }
}

impl PermissionPolicy for ToolRules {
    fn id(&self) -> &str {
        "access.tools"
    }

    fn revision(&self) -> u64 {
        djg_core::revision_hash([format!("{:?}|{:?}|{:?}", self.only, self.deny, self.confirm).as_str()])
    }

    fn check(&self, call: &PendingToolCall, _: &PolicyEnv) -> Restriction {
        // MCP 的延迟调用入口和实际目标都要通过，不允许用分发入口绕开别名限制。
        let name = call.call.name.as_str();
        let alias = (name == crate::mcp::MCP_CALL_NAME)
            .then(|| crate::mcp::resolve_mcp_call_alias(&call.call.arguments))
            .flatten();
        let names = std::iter::once(name).chain(alias.as_deref());
        for target in names.clone() {
            if !self.permits(target) {
                return Restriction::Deny(::djg_l10n::t!("当前工具规则禁止调用 {}", target));
            }
        }
        for target in names {
            if self.confirm.contains(target) {
                return Restriction::Confirm(::djg_l10n::t!("当前工具规则要求每次人工确认 {}", target));
            }
        }
        Restriction::Inherit
    }
}

/// 按任务收窄可写路径、联网域名和交互权限；无法精确落实限制时直接拒绝（fail-closed）。
#[derive(Clone, Debug, Default)]
pub struct ScopeRules {
    /// `None` 表示不额外收窄；`Some([])` 表示禁止全部编辑；非空时只允许匹配到的路径或目录。
    pub writable_paths: Option<Vec<PathBuf>>,
    /// `None` 表示不额外收窄；`Some({})` 表示禁止全部联网；非空时只允许列表内的域名及其子域名。
    pub allowed_hosts: Option<BTreeSet<String>>,
    /// 为 `true` 时隐藏并拒绝 `ask_user_question`、`exit_plan_mode` 等需要人工交互的工具。
    pub forbid_interaction: bool,
}

impl ScopeRules {
    /// 同一份不可变范围规则同时约束工具可见性与实际执行管线（含子任务）。
    pub fn plugin(self) -> crate::AppPlugin {
        crate::AppPlugin::new("access.scope", move |mut b, services| {
            let rules = Arc::new(self);
            b.tool_filter(rules.clone());
            services.restrict(rules)?;
            Ok(b)
        })
    }

    fn host_allowed(allowed: &BTreeSet<String>, host: &str) -> bool {
        let host = host.trim().trim_end_matches('.').to_lowercase();
        allowed.iter().any(|entry| {
            let h = entry.trim().trim_end_matches('.').to_lowercase();
            !h.is_empty() && (host == h || host.ends_with(&format!(".{h}")))
        })
    }
}

impl ToolFilter for ScopeRules {
    fn allows(&self, tool: &dyn Tool, _: &SessionMeta) -> bool {
        if self.forbid_interaction && djg_core::tool::capabilities(tool, false).has(ToolEffect::Interactive) {
            return false;
        }
        if self.writable_paths.as_ref().is_some_and(Vec::is_empty) && tool.kind() == ToolKind::Edit {
            return false;
        }
        if self.allowed_hosts.as_ref().is_some_and(BTreeSet::is_empty) && tool.kind() == ToolKind::Fetch {
            return false;
        }
        true
    }
}

impl PermissionPolicy for ScopeRules {
    fn id(&self) -> &str {
        "access.scope"
    }

    fn revision(&self) -> u64 {
        djg_core::revision_hash([format!(
            "{:?}|{:?}|{}",
            self.writable_paths, self.allowed_hosts, self.forbid_interaction
        )
        .as_str()])
    }

    fn check(&self, call: &PendingToolCall, env: &PolicyEnv) -> Restriction {
        if self.forbid_interaction && matches!(call.call.name.as_str(), "ask_user_question" | "exit_plan_mode") {
            return Restriction::Deny(::djg_l10n::t!("当前无人值守任务禁止请求人工交互。").into());
        }
        match call.kind {
            ToolKind::Edit => {
                if let Some(allowed) = &self.writable_paths {
                    if call.intent.paths.is_empty() {
                        return Restriction::Deny(
                            ::djg_l10n::t!("无法确认修改目标路径，当前任务范围已拒绝执行。").into(),
                        );
                    }
                    let resolved_allowed: Vec<PathBuf> = allowed
                        .iter()
                        .map(|p| {
                            let full = if p.is_absolute() { p.clone() } else { env.workspace.join(p) };
                            super::canonical_lossy(&full)
                        })
                        .collect();
                    for p in &call.intent.paths {
                        let target = super::canonical_lossy(p);
                        if !resolved_allowed.iter().any(|base| super::path_starts_with(&target, base)) {
                            return Restriction::Deny(::djg_l10n::t!("当前任务范围禁止修改 {}", p.display()));
                        }
                    }
                }
            }
            ToolKind::Fetch => {
                if let Some(hosts) = &self.allowed_hosts {
                    let Some(host) = super::host_of(&super::fetch_url_of(call)) else {
                        return Restriction::Deny(
                            ::djg_l10n::t!("无法确认联网目标域名，当前任务范围已拒绝访问。").into(),
                        );
                    };
                    if !Self::host_allowed(hosts, &host) {
                        return Restriction::Deny(::djg_l10n::t!("当前任务范围禁止联网访问 {host}。"; host: host));
                    }
                }
            }
            ToolKind::Execute => {
                if self.writable_paths.is_some() && env.sandbox_mode != SandboxMode::ReadOnly {
                    return Restriction::Deny(
                        ::djg_l10n::t!("当前任务收窄了可写路径，命令沙箱无法落实文件级写入限制，已拒绝执行。").into(),
                    );
                }
                if self.allowed_hosts.is_some() {
                    return Restriction::Deny(
                        ::djg_l10n::t!("当前任务收窄了网络目标，命令沙箱无法落实域名级联网限制，已拒绝执行。").into(),
                    );
                }
            }
            ToolKind::Computer | ToolKind::Browser | ToolKind::Mcp
                if self.writable_paths.is_some() || self.allowed_hosts.is_some() =>
            {
                return Restriction::Deny(::djg_l10n::t!("当前任务范围无法约束此类工具的副作用，已拒绝执行。").into());
            }
            _ => {}
        }
        Restriction::Inherit
    }
}
