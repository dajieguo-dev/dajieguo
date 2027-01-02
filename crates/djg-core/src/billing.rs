//! 记账接口：每次真正发往模型服务的请求（含重试、标题、压缩、连接测试）都先过账本。
//! 接口只传用量和归属，正文、令牌与认证头不进入账本。

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{ModelRef, Usage};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestPurpose {
    Chat,
    Child,
    Title,
    Compact,
    Test,
    Comparison,
    Analysis,
    Gateway,
}

impl RequestPurpose {
    pub const ALL: [Self; 8] = [
        Self::Chat,
        Self::Child,
        Self::Title,
        Self::Compact,
        Self::Test,
        Self::Comparison,
        Self::Analysis,
        Self::Gateway,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Child => "child",
            Self::Title => "title",
            Self::Compact => "compact",
            Self::Test => "test",
            Self::Comparison => "comparison",
            Self::Analysis => "analysis",
            Self::Gateway => "gateway",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == text)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Chat => ::djg_l10n::t!("对话"),
            Self::Child => ::djg_l10n::t!("子任务"),
            Self::Title => ::djg_l10n::t!("标题"),
            Self::Compact => ::djg_l10n::t!("压缩"),
            Self::Test => ::djg_l10n::t!("连接测试"),
            Self::Comparison => ::djg_l10n::t!("模型比较"),
            Self::Analysis => ::djg_l10n::t!("分析"),
            Self::Gateway => ::djg_l10n::t!("API 网关"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelRequestRecord {
    pub id: String,
    pub model: ModelRef,
    pub recipient: String,
    pub purpose: RequestPurpose,
    /// 同一个逻辑步骤里第几次真正发出的请求（从 1 开始）。
    #[serde(default = "first_attempt")]
    pub attempt: u32,
    pub started_at: DateTime<Utc>,
    pub session_id: Option<String>,
    pub root_session_id: Option<String>,
    pub run_id: Option<Uuid>,
    /// 由哪个定时任务触发（手动运行没有）。
    #[serde(default)]
    pub task_id: Option<String>,
    /// 任务所属的检查组。
    #[serde(default)]
    pub group_id: Option<String>,
    /// 属于哪一次多模型比较（不是比较发出的请求没有）。同一次比较的几路请求共用它。
    #[serde(default)]
    pub comparison_id: Option<String>,
    pub workspace: Option<PathBuf>,
}

fn first_attempt() -> u32 {
    1
}

/// 发出请求前交给账本的全部信息。
#[derive(Clone, Debug)]
pub struct RequestPlan {
    pub record: ModelRequestRecord,
    /// 含系统提示和工具定义的保守输入估计。
    pub estimated_input: u64,
    /// 请求允许生成的上限；`None` 表示由服务商决定。
    pub output_limit: Option<u32>,
    pub has_images: bool,
}

/// 账本批准了这次请求。
pub struct Grant {
    pub receipt: Box<dyn RequestReceipt>,
    /// 预算不够时账本会收紧输出上限；调用方必须用这个值替换请求里的 `max_tokens`。
    pub max_output: Option<u32>,
    /// 需要告诉用户的话（预算首次跨过 80%、本地记账异常等），已经按当前语言写好。
    pub notices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LedgerError {
    /// 预算不允许发出这次请求；文案可以直接给用户看。
    Refused(String),
    /// 本地账本写不进去，而这次请求受金额限制，所以不能继续。
    Unavailable(String),
}

impl From<String> for LedgerError {
    fn from(message: String) -> Self {
        Self::Unavailable(message)
    }
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(m) | Self::Unavailable(m) => f.write_str(m),
        }
    }
}

/// 一笔金额：`units` 是 `1e-12` 个货币单位（和账本里的分子一致），`currency` 是三位币种代码。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Money {
    pub units: i128,
    pub currency: String,
}

/// 发请求之前先问账本：这样一次请求大概要花多少、预算让不让发。只读，不登记、不预留。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Quote {
    /// 输入部分最多要花多少（全部输入按最贵的输入价算）；没设单价就是 `None`。
    pub input: Option<Money>,
    /// 连最长的输出一起，最多要花多少；没设单价、或输出上限不明时是 `None`。
    pub at_most: Option<Money>,
    /// 账本不让发的原因（预算不够、没设单价而预算要求按金额算……），文案可以直接给用户看。
    pub refused: Option<String>,
}

pub trait RequestLedger: Send + Sync {
    /// 请求前登记并预留。在启用强制预算时，无法预留就拒绝。
    fn begin(&self, plan: RequestPlan) -> Result<Grant, LedgerError>;

    /// 同样的计划，`begin` 会怎么处理：只估价和核对预算，什么都不写。给任务路由和多模型比较在真正发请求之前挑选用。
    /// 默认实现什么都不知道，也不拦。
    fn quote(&self, _plan: &RequestPlan) -> Quote {
        Quote::default()
    }

    /// 用已有单价估算指定的缓存读写与普通输入比例。不代替硬预算的保守报价。
    fn estimate_cost(&self, _model: &ModelRef, _usage: &crate::Usage, _has_images: bool) -> Option<Money> {
        None
    }

    /// 记录某个会话最近一笔请求的提示词缓存命中下降归因（逗号分隔的短码）。
    fn record_cache_miss(&self, _session_id: &str, _reasons: &str) {}

    /// 按运行查询账本确认的模型尝试，缺少记录能力时返回 None。
    fn run_request_counts(&self, _run_id: &str) -> Option<RunRequestCounts> {
        None
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunRequestCounts {
    pub dispatched: u64,
    pub retried: u64,
    pub failed: u64,
}

/// 单次模型请求的耗时与首字延迟（毫秒）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequestTiming {
    /// 首 token 耗时（发出请求到收到首个内容块）。
    pub ttft_ms: Option<u64>,
    /// 生成耗时（首个内容块到流结束）。
    pub gen_ms: Option<u64>,
    /// 端到端总耗时（发出请求到流结束）。
    pub duration_ms: u64,
}

pub trait RequestReceipt: Send + Sync {
    /// 紧接在网络请求发出之前调用。写不进账本就返回错误，调用方不得发出请求。
    fn dispatched(&self) -> Result<(), String>;
    /// 确定没有产生费用（根本没发出，或服务商明确拒绝了请求）：释放预留。
    fn release(&self, reason: &str);
    /// 标记适配器明确报告的失败。取消和无法判断结果的请求保留原状态。
    fn record_failure(&self) {}
    /// 记录本次请求的耗时与首 token 延迟（在 `finish` 之前调用）。
    fn record_timing(&self, _timing: RequestTiming) {}
    /// 结算。重复调用同一用量不会重复计费；`complete` 表示用量是否来自完整的响应。
    fn finish(&self, usage: Option<Usage>, complete: bool);
}
