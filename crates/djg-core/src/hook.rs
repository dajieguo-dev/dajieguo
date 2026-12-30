use async_trait::async_trait;

use crate::agent::Agent;
use crate::message::ToolCall;
use crate::tool::{ToolContext, ToolIntent, ToolKind, ToolOutput};

/// 一次即将执行的工具调用。
#[derive(Clone, Debug)]
pub struct PendingToolCall {
    pub call: ToolCall,
    pub kind: ToolKind,
    pub intent: ToolIntent,
}

pub enum ToolGate {
    Allow,
    /// 拒绝执行；原因会作为错误结果返回给模型。
    Deny(String),
}

pub enum TurnVerdict {
    Stop,
    /// 不结束回合，注入一条消息让模型继续。
    Continue(String),
}

/// 管线上的拦截点。所有方法都有默认实现，插件只覆盖需要的。
/// 按 `priority` 升序依次执行，`pre_tool` 遇到第一个 Deny 即停止。
#[async_trait]
pub trait Hook: Send + Sync {
    fn name(&self) -> &str;

    fn priority(&self) -> i32 {
        0
    }

    /// 每个 step 请求模型之前。
    async fn pre_step(&self, _agent: &Agent) {}

    async fn pre_tool(&self, _call: &PendingToolCall, _cx: &ToolContext) -> ToolGate {
        ToolGate::Allow
    }

    /// 绑定本次审批的完整定义。旧钩子仍然每次调用只执行一次。
    async fn pre_resolved_tool(
        &self,
        call: &PendingToolCall,
        cx: &ToolContext,
        _definition: &crate::ToolDescriptor,
    ) -> ToolGate {
        self.pre_tool(call, cx).await
    }

    async fn post_tool(&self, _call: &PendingToolCall, _cx: &ToolContext, _out: &mut ToolOutput) {}

    /// 模型不再调用工具、回合即将结束时。
    async fn turn_stopping(&self, _agent: &Agent) -> TurnVerdict {
        TurnVerdict::Stop
    }
}
