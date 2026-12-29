//! 权限扩展与内置策略取交集。允许名单用于限定范围，不能授予内置策略未给出的权限。

use std::collections::BTreeSet;
use std::sync::Arc;

use djg_core::tool::ToolFilter;
use djg_core::{PendingToolCall, SessionMeta, Tool};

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
