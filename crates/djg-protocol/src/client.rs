//! 客户端协议（T08）：面向 stdio / 本机 IPC / TS / Python SDK 的请求、响应、通知与结构化错误。
//!
//! 修订号等 `u64` 大整数统一使用十进制字符串传输（[`WireRevision`]），
//! 避免超出 JavaScript 安全整数范围（`2^53 - 1`）时丢精度。
//! 默认消息与错误不包含凭据、完整配置或内部推理文本。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{FinishReason, ProtocolVersion};

/// 客户端协议版本（独立于驱动协议版本演进）。
pub const CLIENT_VERSION: ProtocolVersion = ProtocolVersion { major: 1, minor: 0 };

/// stdio 事件发送队列默认字节上限（4 MiB），只限制事件车道，不占用控制响应车道。
pub const DEFAULT_EVENT_QUEUE_MAX_BYTES: usize = 4 * 1024 * 1024;
/// stdio 事件发送队列默认条数上限。
pub const DEFAULT_EVENT_QUEUE_MAX_ITEMS: usize = 1024;
/// stdio 队列里允许积压的瞬态通知默认上限。
pub const MAX_TRANSIENT_QUEUED: usize = 512;
/// stdio 控制响应车道条数硬上限（事件积压不会占用该车道）。
pub const DEFAULT_CONTROL_QUEUE_MAX_ITEMS: usize = 1024;
/// stdio 控制响应车道字节硬上限；超过后主动断开，避免无限占用内存。
pub const DEFAULT_CONTROL_QUEUE_MAX_BYTES: usize = 16 * 1024 * 1024;
/// stdio `initialize` 应答中声明队列限制的字段结构。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StdioQueueLimits {
    pub max_event_queue_bytes: usize,
    pub max_event_queue_items: usize,
    pub max_transient_queued: usize,
    pub max_control_queue_bytes: usize,
    pub max_control_queue_items: usize,
}

impl Default for StdioQueueLimits {
    fn default() -> Self {
        Self {
            max_event_queue_bytes: DEFAULT_EVENT_QUEUE_MAX_BYTES,
            max_event_queue_items: DEFAULT_EVENT_QUEUE_MAX_ITEMS,
            max_transient_queued: MAX_TRANSIENT_QUEUED,
            max_control_queue_bytes: DEFAULT_CONTROL_QUEUE_MAX_BYTES,
            max_control_queue_items: DEFAULT_CONTROL_QUEUE_MAX_ITEMS,
        }
    }
}

/// 大整数修订号的 JSON 安全表示：在 JS/TS 中以十进制字符串无损往返。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WireRevision(pub u64);

impl Serialize for WireRevision {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for WireRevision {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        s.parse::<u64>().map(WireRevision).map_err(serde::de::Error::custom)
    }
}

/// 客户端请求的目标运行绑定。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientRunTarget {
    pub root_session_id: String,
    pub run_id: String,
    pub expected_revision: WireRevision,
}

/// 审批决策。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientApprovalDecision {
    AllowOnce,
    Deny {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
}

/// 客户端发起的请求。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum ClientRequest {
    Ping,
    Shutdown,
    Initialize {
        protocol_version: ProtocolVersion,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        client_name: Option<String>,
    },
    #[serde(rename = "session/create", alias = "session_create")]
    SessionCreate {
        workspace: String,
    },
    #[serde(rename = "session/list", alias = "session_list")]
    SessionList,
    #[serde(rename = "session/resume", alias = "session_resume")]
    SessionResume {
        session_id: String,
    },
    #[serde(rename = "run/start", alias = "run_start")]
    RunStart {
        session_id: String,
        text: String,
        /// 幂等键：同一服务进程内重复提交相同键与参数直接返回原运行，不重复执行。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idempotency_key: Option<String>,
    },
    #[serde(rename = "run/status", alias = "run_status")]
    RunStatus {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    #[serde(rename = "run/result", alias = "run_result")]
    RunResult {
        run_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
    #[serde(rename = "run/cancel", alias = "run_cancel")]
    RunCancel {
        target: ClientRunTarget,
    },
    #[serde(rename = "run/pause", alias = "run_pause")]
    RunPause {
        target: ClientRunTarget,
    },
    #[serde(rename = "run/resume", alias = "run_resume")]
    RunResume {
        target: ClientRunTarget,
    },
    #[serde(rename = "approval/resolve", alias = "approval_resolve")]
    ApprovalResolve {
        interaction_id: String,
        call_id: String,
        root_session_id: String,
        policy_revision: WireRevision,
        decision: ClientApprovalDecision,
    },
    #[serde(rename = "question/resolve", alias = "question_resolve")]
    QuestionResolve {
        interaction_id: String,
        call_id: String,
        root_session_id: String,
        /// `None` 表示用户取消回答。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answers: Option<Vec<Vec<String>>>,
    },
    #[serde(rename = "event/subscribe", alias = "event_subscribe")]
    EventSubscribe {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after_seq: Option<WireRevision>,
        /// 仅回放到此序号（含），不创建或更改实时订阅。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_until_seq: Option<WireRevision>,
        /// 单次回放页大小上限（1..=1000，默认 1000）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay_limit: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subscription_id: Option<String>,
    },
    #[serde(rename = "event/unsubscribe", alias = "event_unsubscribe")]
    EventUnsubscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subscription_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
    },
}

/// 结构化错误码（中英文环境下机器字段保持一致）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientErrorCode {
    InvalidRequest,
    UnsupportedVersion,
    NotFound,
    StaleRevision,
    ReadOnly,
    Unauthorized,
    NotSupported,
    Internal,
    RunNotFound,
    ResultExpired,
    TaskFailed,
}

/// 结构化错误载荷（禁止包含凭据、完整配置或内部推理）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientError {
    pub code: ClientErrorCode,
    pub message: String,
}

/// 客户端请求响应。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientResponse {
    Pong {
        pong: bool,
    },
    Initialized {
        protocol_version: ProtocolVersion,
        capabilities: Vec<String>,
    },
    Session {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_seq: Option<WireRevision>,
    },
    Sessions {
        sessions: Vec<SessionSummary>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_cursor: Option<String>,
    },
    RunAccepted {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<ClientRunTarget>,
    },
    Control {
        result: String,
    },
    Subscribed {
        session_id: String,
        watermark_seq: WireRevision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subscription_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<ReplayWindow>,
    },
    Ok,
    Error {
        error: ClientError,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayWindow {
    pub count: usize,
    /// 实时订阅保留最新一页时，较早的匹配事件是否需要另行补读。
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_seq: Option<WireRevision>,
    /// 仅回放时有下一页才返回，传回 `after_seq` 即可继续。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after_seq: Option<WireRevision>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub title: String,
    pub last_seq: WireRevision,
}

/// 服务端推送的客户端事件通知。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ClientNotification {
    /// 已落盘的会话事件投影。
    CommittedEvent {
        session_id: String,
        seq: WireRevision,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        payload: Option<Value>,
    },
    /// 瞬态流式文本增量（与已提交记录分开传递）。
    LiveTextDelta {
        session_id: String,
        delta: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
    },
    /// 重试时清空当前步骤临时流式内容。
    LiveReset { session_id: String },
    /// 需要用户审批的工具调用。
    ApprovalRequested {
        interaction_id: String,
        session_id: String,
        root_session_id: String,
        call_id: String,
        tool: String,
        policy_revision: WireRevision,
    },
    /// 需要用户回答的问题。
    QuestionRequested { interaction_id: String, session_id: String, root_session_id: String, call_id: String },
    /// 运行终态。`run/status` 与 `run/result` 的查询结果也复用该结构，
    /// 未结束时 `status` 为 `"running"` 且不附终态专属字段。
    RunFinished {
        session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        run_id: Option<String>,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_reason: Option<FinishReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// 兼容字段，与 model_reply_count 含义相同。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_count: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_reply_count: Option<u64>,
        /// 账本记录已交给模型适配器的次数。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_request_count: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retry_count: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed_request_count: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_tokens: Option<u64>,
        /// 按当前生效单价累计的费用（`currency` 指定货币单位，通常为 USD；未定价时省略）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        currency: Option<String>,
        /// 限制/提前终止原因（如预算、步数、长度限制等机器码）。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        restrictions: Vec<String>,
        /// `TurnFinished` 附带的结构化失败类别。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn wire_revision_roundtrips_above_js_safe_integer() {
        let big = (1_u64 << 53) + 12345;
        let max = u64::MAX;
        for v in [0, 42, big, max] {
            let encoded = serde_json::to_value(WireRevision(v)).unwrap();
            assert_eq!(encoded, json!(v.to_string()), "must encode as decimal string for JS safety");
            let decoded: WireRevision = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded.0, v);
        }
    }

    #[test]
    fn client_requests_and_responses_roundtrip_without_sensitive_fields() {
        let big_rev = WireRevision((1_u64 << 54) + 7);
        let samples = vec![
            ClientRequest::Initialize { protocol_version: CLIENT_VERSION, client_name: Some("test-ui".into()) },
            ClientRequest::SessionCreate { workspace: "/tmp/ws".into() },
            ClientRequest::SessionList,
            ClientRequest::SessionResume { session_id: "s1".into() },
            ClientRequest::RunStart { session_id: "s1".into(), text: "fix bug".into(), idempotency_key: None },
            ClientRequest::RunStart {
                session_id: "s1".into(),
                text: "retry".into(),
                idempotency_key: Some("req-1".into()),
            },
            ClientRequest::RunStatus { run_id: "r1".into(), session_id: Some("s1".into()) },
            ClientRequest::RunResult { run_id: "r1".into(), session_id: None },
            ClientRequest::RunCancel {
                target: ClientRunTarget {
                    root_session_id: "s1".into(),
                    run_id: "r1".into(),
                    expected_revision: big_rev,
                },
            },
            ClientRequest::ApprovalResolve {
                interaction_id: "i1".into(),
                call_id: "c1".into(),
                root_session_id: "s1".into(),
                policy_revision: big_rev,
                decision: ClientApprovalDecision::AllowOnce,
            },
            ClientRequest::QuestionResolve {
                interaction_id: "q1".into(),
                call_id: "c2".into(),
                root_session_id: "s1".into(),
                answers: None,
            },
            ClientRequest::EventSubscribe {
                session_id: "s1".into(),
                after_seq: Some(big_rev),
                replay_until_seq: None,
                replay_limit: None,
                run_id: None,
                subscription_id: Some("sub-1".into()),
            },
            ClientRequest::EventUnsubscribe { subscription_id: Some("sub-1".into()), session_id: None },
        ];
        for req in samples {
            let wire = serde_json::to_value(&req).unwrap();
            let text = wire.to_string();
            for forbidden in ["api_key", "secret", "reasoning", "password"] {
                assert!(!text.contains(forbidden), "unexpected sensitive key {forbidden} in {text}");
            }
            let back: ClientRequest = serde_json::from_value(wire).unwrap();
            assert_eq!(back, req);
        }

        let err_resp = ClientResponse::Error {
            error: ClientError { code: ClientErrorCode::StaleRevision, message: "revision changed".into() },
        };
        let wire = serde_json::to_value(&err_resp).unwrap();
        assert_eq!(serde_json::from_value::<ClientResponse>(wire).unwrap(), err_resp);

        let notif = ClientNotification::ApprovalRequested {
            interaction_id: "i1".into(),
            session_id: "child".into(),
            root_session_id: "root".into(),
            call_id: "c1".into(),
            tool: "edit".into(),
            policy_revision: big_rev,
        };
        let wire = serde_json::to_value(&notif).unwrap();
        assert_eq!(serde_json::from_value::<ClientNotification>(wire).unwrap(), notif);
    }
}
