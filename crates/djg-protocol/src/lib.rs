//! Harness 消息协议。仅依赖序列化和异步接口宏，不包含宿主执行代码。
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod tool_identity;
pub use tool_identity::*;

/// 主版本不同不可互通；次版本仅追加能力，要求的次版本不可高于宿主。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolVersion {
    pub major: u16,
    pub minor: u16,
}

pub const VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 0 };

impl ProtocolVersion {
    pub fn supports(self, required: Self) -> bool {
        self.major == required.major && self.minor >= required.minor
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider: String,
    pub model: String,
}

impl ModelRef {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self { provider: provider.into(), model: model.into() }
    }

    /// `provider/model`
    pub fn label(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// 解析后的参数；模型给出非法 JSON 时保存为 `Value::String(原始文本)`。
    pub arguments: Value,
}

impl ToolCall {
    /// 参数是否是「解析失败而保留的原始文本」。
    pub fn args_invalid(&self) -> bool {
        self.arguments.is_string()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    #[default]
    Stop,
    ToolCalls,
    Length,
    ContentFilter,
    Interrupted,
    Error,
    /// 模型输出陷入持续重复循环，重试后仍复读而被引擎自动中止（保留有效前缀，但任务未正常完成）。
    LoopAborted,
}

mod driver;
pub use driver::*;

pub mod client;
pub use client::{
    CLIENT_VERSION, ClientApprovalDecision, ClientError, ClientErrorCode, ClientNotification, ClientRequest,
    ClientResponse, ClientRunTarget, SessionSummary, StdioQueueLimits, WireRevision,
};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn 兼容范围与旧消息格式固定() {
        assert!(VERSION.supports(VERSION));
        assert!(!VERSION.supports(ProtocolVersion { major: 2, minor: 0 }));
        assert!(!VERSION.supports(ProtocolVersion { major: 1, minor: 1 }));
        let old = json!({"id":"c","name":"lookup","arguments":{"path":"a"}});
        let call: ToolCall = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(serde_json::to_value(call).unwrap(), old);
        assert_eq!(serde_json::to_value(FinishReason::ToolCalls).unwrap(), "tool_calls");
    }

    #[test]
    fn 驱动可跨语言传输并拒绝未知动作() {
        let wire = json!({"state":{"turn":2},"action":{"type":"request_model","model":null,"instruction":"verify"}});
        let step: Transition = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(step).unwrap(), wire);
        assert!(serde_json::from_value::<HostAction>(json!({"type":"unsupported"})).is_err());
        let event = DriverEvent::Tools {
            results: vec![ToolResult {
                call_id: "c".into(),
                name: "read".into(),
                content: "ok".into(),
                is_error: false,
            }],
        };
        assert_eq!(serde_json::from_value::<DriverEvent>(serde_json::to_value(&event).unwrap()).unwrap(), event);
    }
}
