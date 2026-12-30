//! 每次推进只提交一个宿主动作。工具批次保留模型顺序，调用编号由宿主分配。
use super::*;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DriverRequest {
    pub protocol: ProtocolVersion,
    pub session_id: String,
    pub run_id: String,
    pub step: u32,
    pub max_steps: u32,
    pub state: Value,
    pub event: DriverEvent,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Transition {
    pub state: Value,
    pub action: HostAction,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolRequest {
    pub identity: ToolIdentity,
    pub arguments: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub name: String,
    pub content: String,
    pub is_error: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DriverEvent {
    Started { input: String, model: Option<ModelRef>, tools: Vec<ToolDescriptor> },
    Model { text: String, finish: FinishReason, calls: Vec<ToolCall> },
    Tools { results: Vec<ToolResult> },
    Context { system: String, messages: Vec<ContextMessage>, tools: Vec<ToolDescriptor> },
    Compacted { error: Option<String> },
    Checkpoint { sequence: u64 },
    Waited,
    Continue { instruction: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ContextMessage {
    pub role: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HostAction {
    RequestModel {
        model: Option<ModelRef>,
        instruction: Option<String>,
    },
    /// 只接受完整的原始模型批次，不能修改已生成的参数。
    ExecutePending,
    RejectPending {
        reason: String,
    },
    /// 独立发起调用（包括子任务和提问），必须携带已发现的定义身份。
    CallTools {
        calls: Vec<ToolRequest>,
    },
    BuildContext,
    Compact {
        focus: String,
        local: bool,
    },
    Checkpoint,
    Wait {
        millis: u64,
    },
    Finish {
        text: Option<String>,
    },
    Fail {
        message: String,
    },
}
