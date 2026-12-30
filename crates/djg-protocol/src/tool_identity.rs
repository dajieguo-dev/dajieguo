//! 工具定义的可移植部分。能力按并集计算，不能撤回宿主推导的约束。
use crate::ToolSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ToolIdentity {
    pub plugin_id: String,
    pub source_id: String,
    pub name: String,
    pub revision: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    Read,
    Write,
    Execute,
    Network,
    Computer,
    Browser,
    External,
    Interactive,
    Delegate,
    Office,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCapabilities {
    pub effects: Vec<ToolEffect>,
    pub parallel: bool,
    pub plan_only: bool,
    pub lists_tree: bool,
}

impl ToolCapabilities {
    pub fn has(&self, effect: ToolEffect) -> bool {
        self.effects.contains(&effect)
    }

    pub fn is_query(&self) -> bool {
        !self.effects.is_empty()
            && self.effects.iter().all(|e| matches!(e, ToolEffect::Read | ToolEffect::Network | ToolEffect::Office))
            && (self.has(ToolEffect::Read) || self.has(ToolEffect::Network))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolDescriptor {
    pub identity: ToolIdentity,
    pub capabilities: ToolCapabilities,
    pub schema: ToolSchema,
}
