//! 一次运行失败的原因，结构化记录，供任务中心、成本中心和重复失败统计使用。
//! 只存原因类别，不存服务商返回的正文。

use serde::{Deserialize, Serialize};

use crate::LlmError;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    Auth,
    RateLimit,
    ContextOverflow,
    Server,
    BadRequest,
    Network,
    Protocol,
    Timeout,
    Config,
    /// 费用或 Token 预算不允许继续。
    Budget,
    /// 当前平台不支持（例如没有沙箱时定时任务不能执行命令）。
    Platform,
    /// 同一个工具调用反复失败。
    ToolFailed,
    /// 反复读取同样的内容、没有进展。
    Loop,
    /// 达到单回合的步数上限。
    StepLimit,
    Unknown,
}

impl FailureKind {
    pub const ALL: [Self; 15] = [
        Self::Auth,
        Self::RateLimit,
        Self::ContextOverflow,
        Self::Server,
        Self::BadRequest,
        Self::Network,
        Self::Protocol,
        Self::Timeout,
        Self::Config,
        Self::Budget,
        Self::Platform,
        Self::ToolFailed,
        Self::Loop,
        Self::StepLimit,
        Self::Unknown,
    ];

    /// 从落盘的原因代码还原；没见过的代码返回 `None`（界面按「未知原因」显示）。
    pub fn parse(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.code() == code)
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimit => "rate_limit",
            Self::ContextOverflow => "context_overflow",
            Self::Server => "server",
            Self::BadRequest => "bad_request",
            Self::Network => "network",
            Self::Protocol => "protocol",
            Self::Timeout => "timeout",
            Self::Config => "config",
            Self::Budget => "budget",
            Self::Platform => "platform",
            Self::ToolFailed => "tool_failed",
            Self::Loop => "loop",
            Self::StepLimit => "step_limit",
            Self::Unknown => "unknown",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auth => ::djg_l10n::t!("认证失败"),
            Self::RateLimit => ::djg_l10n::t!("请求过于频繁"),
            Self::ContextOverflow => ::djg_l10n::t!("上下文超出限制"),
            Self::Server => ::djg_l10n::t!("服务端错误"),
            Self::BadRequest => ::djg_l10n::t!("请求被拒绝"),
            Self::Network => ::djg_l10n::t!("网络错误"),
            Self::Protocol => ::djg_l10n::t!("响应不完整"),
            Self::Timeout => ::djg_l10n::t!("响应超时"),
            Self::Config => ::djg_l10n::t!("配置问题"),
            Self::Budget => ::djg_l10n::t!("预算限制"),
            Self::Platform => ::djg_l10n::t!("平台限制"),
            Self::ToolFailed => ::djg_l10n::t!("工具反复失败"),
            Self::Loop => ::djg_l10n::t!("没有进展"),
            Self::StepLimit => ::djg_l10n::t!("达到步数上限"),
            Self::Unknown => ::djg_l10n::t!("未知原因"),
        }
    }

    /// 预算和平台限制不归为模型失败：不增加连续失败计数，也不打断它。
    pub fn neutral(self) -> bool {
        matches!(self, Self::Budget | Self::Platform)
    }

    pub fn from_llm(err: &LlmError) -> Self {
        match err {
            LlmError::Auth(_) => Self::Auth,
            LlmError::RateLimit { .. } => Self::RateLimit,
            LlmError::ContextOverflow(_) => Self::ContextOverflow,
            LlmError::Server { .. } => Self::Server,
            LlmError::BadRequest { .. } => Self::BadRequest,
            LlmError::Network(_) => Self::Network,
            LlmError::Protocol(_) => Self::Protocol,
            LlmError::IdleTimeout => Self::Timeout,
            LlmError::Config(_) => Self::Config,
            LlmError::Budget(_) => Self::Budget,
            LlmError::Cancelled => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 原因代码可以还原且互不重复() {
        let mut seen = std::collections::HashSet::new();
        for kind in FailureKind::ALL {
            assert!(seen.insert(kind.code()), "duplicate code: {}", kind.code());
            assert_eq!(FailureKind::parse(kind.code()), Some(kind));
            assert!(!kind.label().is_empty());
        }
        assert_eq!(FailureKind::parse("nope"), None);
    }
}
