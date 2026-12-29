use std::time::Duration;

use async_trait::async_trait;
use futures::stream::BoxStream;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::FinishReason;
use crate::message::{Message, Usage};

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Off,
    Low,
    Medium,
    #[default]
    High,
    #[serde(rename = "xhigh", alias = "x_high")]
    XHigh,
    Max,
}

impl ReasoningEffort {
    pub const ALL: [ReasoningEffort; 6] = [Self::Off, Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max];

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// 把接口里常见的档位名转成枚举（兼容 `"none"` / `"minimal"` / `"xhigh"` / `"x_high"`）。
    pub fn from_api_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" => Some(Self::Off),
            "minimal" | "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "x_high" | "x-high" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    /// 档位在强弱序上的位置（0 最弱，5 最强）。
    pub fn rank(&self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Low => 1,
            Self::Medium => 2,
            Self::High => 3,
            Self::XHigh => 4,
            Self::Max => 5,
        }
    }

    /// 若模型声明了支持的档位列表，就把当前档位贴合到最近的一档；列表为空则原样返回。
    pub fn clamp_to(&self, supported: &[ReasoningEffort]) -> ReasoningEffort {
        if supported.is_empty() || supported.contains(self) {
            return *self;
        }
        let target = self.rank() as i16;
        supported
            .iter()
            .copied()
            .min_by_key(|e| {
                let d = (e.rank() as i16 - target).abs();
                // 等距时偏向更强一档（更接近用户期望的深度）
                (d, -(e.rank() as i16))
            })
            .unwrap_or(*self)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Off => ::djg_l10n::t!("关闭思考"),
            Self::Low => ::djg_l10n::t!("思考：低"),
            Self::Medium => ::djg_l10n::t!("思考：中"),
            Self::High => ::djg_l10n::t!("思考：高"),
            Self::XHigh => ::djg_l10n::t!("思考：超高"),
            Self::Max => ::djg_l10n::t!("思考：最大"),
        }
    }

    /// 不带「思考」二字的短名：已经写着「思考」的地方（设置、检查器）用。
    pub fn short_label(&self) -> &'static str {
        match self {
            Self::Off => ::djg_l10n::t!("关闭"),
            Self::Low => ::djg_l10n::t!("低"),
            Self::Medium => ::djg_l10n::t!("中"),
            Self::High => ::djg_l10n::t!("高"),
            Self::XHigh => ::djg_l10n::t!("超高"),
            Self::Max => ::djg_l10n::t!("最大"),
        }
    }
}

/// 不知道一个模型单次最多能输出多少时，按这个数向服务端要。要少了，长的回答和思考会被截断；
/// 服务端不接受这个数时会自动去掉，见 `djg-plugins` 里各协议的回退。
pub const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 256_000;

/// 设了 Token 预算的会话里，用户没填输出上限的模型每次请求按多少输出预留（请求带的上限也被它压住）。
/// 预算是按请求累加的，不能拿估出来的 256k 去占位。
pub const BUDGET_OUTPUT_FALLBACK: u32 = 4_096;

/// 模型单次输出的上限，以及这个数是从哪来的。服务端的模型列表报的最准，其次是用户在设置里填的；
/// 这两样都没有时凭模型名估，估不出才用默认值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputLimit {
    Listed(u32),
    Configured(u32),
    Guessed(u32),
    Default,
}

impl OutputLimit {
    pub fn tokens(&self) -> u32 {
        match self {
            Self::Listed(tokens) | Self::Configured(tokens) | Self::Guessed(tokens) => *tokens,
            Self::Default => DEFAULT_MAX_OUTPUT_TOKENS,
        }
    }

    /// 是不是我们自己估的：服务端不认这种上限时，可以悄悄去掉它重发；服务端报的、用户填的照常报错。
    pub fn is_estimated(&self) -> bool {
        matches!(self, Self::Guessed(_) | Self::Default)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// 服务商的模型列表接口报的单次输出上限；有就以它为准，比 `max_output_tokens` 优先。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listed_max_output_tokens: Option<u32>,
    #[serde(default)]
    pub reasoning: bool,
    /// 可选：模型明确支持的思考档位列表（从服务商 `/models` 或配置里来）。为空时按协议默认全档位展示。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_efforts: Vec<ReasoningEffort>,
    #[serde(default)]
    pub images: bool,
    /// 能调用工具。默认能（所有已有的配置都当作能）；标成不能的，不会向它发送工具定义（有的服务收到会直接报错），
    /// 任务路由也不会把要用工具的任务安排给它，手动选它照旧可以聊。
    #[serde(default = "yes", skip_serializing_if = "is_true")]
    pub tools: bool,
    /// 可选：每百万输入 token 单价（用于路由组 `Cheapest` 策略排序）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_price_per_m: Option<f64>,
    /// 可选：每百万输出 token 单价（用于路由组 `Cheapest` 策略排序）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_price_per_m: Option<f64>,
}

impl ModelInfo {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: None,
            context_window: None,
            max_output_tokens: None,
            listed_max_output_tokens: None,
            reasoning: false,
            reasoning_efforts: Vec::new(),
            images: false,
            tools: true,
            input_price_per_m: None,
            output_price_per_m: None,
        }
    }

    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

/// 各家 OpenAI 兼容服务的差异开关。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderQuirks {
    /// 把历史里的 reasoning_content 原样回传（DeepSeek 思考模式必须）。
    #[serde(default)]
    pub send_reasoning: bool,
    /// 发送 DeepSeek 风格的 `thinking` + `reasoning_effort` 参数。
    #[serde(default)]
    pub thinking_param: bool,
    /// 请求里携带 `stream_options.include_usage`。
    #[serde(default = "yes")]
    pub stream_usage: bool,
    /// 输出上限字段名，默认 `max_tokens`。
    #[serde(default = "default_max_tokens_field")]
    pub max_tokens_field: String,
    /// Anthropic：对静态前缀（工具清单 + 稳定系统提示）启用 `ttl: "1h"` 扩展缓存（写 2.0× / 读 0.1×）。
    #[serde(default)]
    pub anthropic_cache_ttl_1h: bool,
    /// OpenAI 兼容协议：发送 `prompt_cache_key` 作为分布式后端路由亲和键（`api.openai.com` 默认开启）。
    #[serde(default)]
    pub prompt_cache_key: bool,
    /// 可选：OpenAI `prompt_cache_retention`（如 `"24h"`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_retention: Option<String>,
}

fn yes() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_max_tokens_field() -> String {
    "max_tokens".to_string()
}

impl Default for ProviderQuirks {
    fn default() -> Self {
        Self {
            send_reasoning: false,
            thinking_param: false,
            stream_usage: true,
            max_tokens_field: default_max_tokens_field(),
            anthropic_cache_ttl_1h: false,
            prompt_cache_key: false,
            prompt_cache_retention: None,
        }
    }
}

/// 服务商下的单个 API Key 账号（借鉴 magpie `internal/provider/keys.go`）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct KeyAccount {
    /// 稳定标识（凭据存储键名后缀或指纹）。
    pub id: String,
    /// 展示名称（如 `主账号`、`备用 Key`）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// 可选：从哪个环境变量读取该 Key。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// 已解析好的密钥（不序列化到配置）。
    #[serde(skip)]
    pub api_key: Option<String>,
    /// 是否暂时禁用。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub off: bool,
    /// 权重（默认 1）。
    #[serde(default = "one_u32")]
    pub weight: u32,
    /// 可选：限定该 Key 仅用于某一种协议。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
}

fn one_u32() -> u32 {
    1
}

impl KeyAccount {
    /// 用于界面与日志的脱敏名称（绝不暴露完整密钥）。
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.clone();
        }
        if let Some(env) = self.api_key_env.as_deref().filter(|s| !s.is_empty()) {
            return format!("${env}");
        }
        format!("#{}", &self.id[..self.id.len().min(6)])
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ProviderConfig {
    pub id: String,
    pub name: String,
    /// 协议适配器名，如 `openai-chat`。
    pub protocol: String,
    pub base_url: String,
    /// 已解析好的密钥（环境变量 / 凭据文件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// 该 Provider 约定的密钥环境变量名，仅用于缺密钥时的提示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub headers: IndexMap<String, String>,
    /// 按模型覆盖的自定义请求头（键是模型 id，忽略大小写覆盖 `headers`）。
    #[serde(default, skip_serializing_if = "IndexMap::is_empty")]
    pub model_headers: IndexMap<String, IndexMap<String, String>>,
    /// 多 API Key 账号列表（用于轮询/故障转移）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<KeyAccount>,
    #[serde(default)]
    pub models: Vec<ModelInfo>,
    #[serde(default)]
    pub quirks: ProviderQuirks,
    /// 服务就在这台电脑上（回环地址）：发给它的内容不会离开本机。由配置里的服务地址算出来，
    /// 不单独保存；任务路由靠它判断「只能用本机模型」。
    #[serde(default)]
    pub local: bool,
}

impl ProviderConfig {
    pub fn model(&self, id: &str) -> Option<&ModelInfo> {
        self.models.iter().find(|m| m.id == id)
    }

    /// 比较两个 Provider 配置是否等价（忽略多账号轮换导致本次请求切换的 `api_key`）：
    /// 除 `api_key` 外的所有字段必须完全一致，且 `self.api_key` 必须是 `other.api_key`
    /// 或 `other.keys` 中某个启用账号的密钥。
    pub fn same_except_active_key(&self, other: &Self) -> bool {
        let Self {
            id,
            name,
            protocol,
            base_url,
            api_key,
            api_key_env,
            headers,
            model_headers,
            keys,
            models,
            quirks,
            local,
        } = self;
        let same_rest = id == &other.id
            && name == &other.name
            && protocol == &other.protocol
            && base_url == &other.base_url
            && api_key_env == &other.api_key_env
            && headers == &other.headers
            && model_headers == &other.model_headers
            && keys == &other.keys
            && models == &other.models
            && quirks == &other.quirks
            && local == &other.local;
        if !same_rest {
            return false;
        }
        if api_key == &other.api_key {
            return true;
        }
        other.keys.iter().any(|k| {
            !k.off && k.protocol.as_deref().is_none_or(|p| p.is_empty() || p == other.protocol) && k.api_key == *api_key
        })
    }
}

/// 用户的 Provider/模型清单（运行时可变，每次请求时读取）。
pub trait ProviderDirectory: Send + Sync {
    fn providers(&self) -> Vec<ProviderConfig>;
    fn provider(&self, id: &str) -> Option<ProviderConfig> {
        self.providers().into_iter().find(|p| p.id == id)
    }

    /// 一个模型单次输出的上限和它的来源。默认只认配置里的：服务端的模型列表报的优先，其次是填的。
    /// 凭模型名估需要各家模型的知识，由实现方补在后面；都没有就是 `None`，用默认值。
    fn output_limit(&self, provider_id: &str, model: &str) -> Option<OutputLimit> {
        let info = self.provider(provider_id).and_then(|p| p.model(model).cloned())?;
        info.listed_max_output_tokens
            .map(OutputLimit::Listed)
            .or_else(|| info.max_output_tokens.map(OutputLimit::Configured))
    }
}

#[derive(Default)]
pub struct EmptyProviders;

impl ProviderDirectory for EmptyProviders {
    fn providers(&self) -> Vec<ProviderConfig> {
        Vec::new()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ToolSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// 给支持显式缓存断点的适配器提供请求用途与稳定系统段的边界。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheHint {
    #[default]
    Default,
    SystemPrefix(usize),
    Disabled,
}

#[derive(Clone, Debug)]
pub struct LlmRequest {
    pub model: String,
    pub system: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSchema>,
    pub max_tokens: Option<u32>,
    /// `max_tokens` 这个数从哪来。调用方自己定的小上限（起标题、写摘要）不留，按模型算出来的才留：适配器据此判断
    /// 服务端拒绝这个上限时要不要悄悄去掉它，见 [`OutputLimit::is_estimated`]。
    pub limit_source: Option<OutputLimit>,
    pub cache_hint: CacheHint,
    /// 稳定的会话级缓存路由键（供 OpenAI `prompt_cache_key` 等使用）。
    pub cache_key: Option<String>,
    pub temperature: Option<f32>,
    pub reasoning_effort: ReasoningEffort,
}

#[derive(Clone, Debug)]
pub enum StreamChunk {
    Text(String),
    Reasoning(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: String,
    },
    /// 这一步的私有回传数据（思考签名等）。一步里最多一次，后到的覆盖先到的；被中断的步骤不会保存它。
    ProviderData(Value),
    Usage(Usage),
    Finish(FinishReason),
}

pub type ChunkStream = BoxStream<'static, Result<StreamChunk, LlmError>>;

/// 文案要说用户的语言，所以 Display 手写、走 `t!`，不用 thiserror 的属性（属性里只能是字面量）。
#[derive(Clone, Debug)]
pub enum LlmError {
    Auth(String),
    RateLimit {
        message: String,
        retry_after: Option<Duration>,
    },
    ContextOverflow(String),
    Server {
        status: u16,
        message: String,
    },
    BadRequest {
        status: u16,
        message: String,
    },
    Network(String),
    Protocol(String),
    IdleTimeout,
    Config(String),
    /// 费用预算不允许发出这次请求。文案可以直接给用户看。
    Budget(String),
    Cancelled,
}

impl std::fmt::Display for LlmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth(m) => f.write_str(&::djg_l10n::t!("认证失败：{m}"; m: m)),
            Self::RateLimit { message, .. } => {
                f.write_str(&::djg_l10n::t!("请求过于频繁：{message}"; message: message))
            }
            Self::ContextOverflow(m) => f.write_str(&::djg_l10n::t!("上下文超出模型限制：{m}"; m: m)),
            Self::Server { status, message } => {
                f.write_str(&::djg_l10n::t!("服务端错误（{status}）：{message}"; status: status, message: message))
            }
            Self::BadRequest { status, message } => {
                f.write_str(&::djg_l10n::t!("请求被拒绝（{status}）：{message}"; status: status, message: message))
            }
            Self::Network(m) => f.write_str(&::djg_l10n::t!("网络错误：{m}"; m: m)),
            Self::Protocol(m) => f.write_str(&::djg_l10n::t!("响应解析失败：{m}"; m: m)),
            Self::IdleTimeout => f.write_str(::djg_l10n::t!("模型长时间没有响应")),
            Self::Config(m) => f.write_str(&::djg_l10n::t!("配置错误：{m}"; m: m)),
            Self::Budget(m) => f.write_str(m),
            Self::Cancelled => f.write_str(::djg_l10n::t!("已取消")),
        }
    }
}

impl std::error::Error for LlmError {}

impl LlmError {
    pub fn retryable(&self) -> bool {
        matches!(
            self,
            LlmError::RateLimit { .. } | LlmError::Server { .. } | LlmError::Network(_) | LlmError::IdleTimeout
        )
    }

    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            LlmError::RateLimit { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

#[async_trait]
pub trait LlmAdapter: Send + Sync {
    /// 协议名，与 `ProviderConfig::protocol` 对应。
    fn protocol(&self) -> &str;

    async fn stream(&self, provider: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError>;

    fn supports_native_compaction(&self, _provider: &ProviderConfig, _model: &str) -> bool {
        false
    }

    async fn native_compaction_stream(
        &self,
        _provider: &ProviderConfig,
        _request: LlmRequest,
    ) -> Result<ChunkStream, LlmError> {
        Err(LlmError::Config(::djg_l10n::t!("模型服务未启用原生压缩。").into()))
    }

    /// 拉取服务端模型列表（用于设置页「获取模型」与连通性测试）。
    async fn list_models(&self, _provider: &ProviderConfig) -> Result<Vec<ModelInfo>, LlmError> {
        Ok(Vec::new())
    }
}

/// 本地缓存：记录请求时报错「不支持图片输入」的模型。
/// 默认空集合，表示默认所有模型都支持图片输入；一旦某个模型在带图请求时明确报错不支持图片，
/// 就把它记在这里并原子落盘，下一次请求自动移除图片。
pub struct ImageSupportCache {
    path: Option<std::path::PathBuf>,
    unsupported: parking_lot::Mutex<std::collections::BTreeSet<String>>,
}

impl ImageSupportCache {
    pub fn in_memory() -> Self {
        Self { path: None, unsupported: parking_lot::Mutex::new(std::collections::BTreeSet::new()) }
    }

    pub fn open(path: std::path::PathBuf) -> Self {
        let mut set = std::collections::BTreeSet::new();
        if path.exists() {
            match std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok()) {
                Some(items) => set.extend(items),
                None => log::warn!("无法读取图片支持缓存文件：{}", path.display()),
            }
        }
        Self { path: Some(path), unsupported: parking_lot::Mutex::new(set) }
    }

    pub fn is_unsupported(&self, model: &ModelRef) -> bool {
        self.unsupported.lock().contains(&model.label())
    }

    pub fn mark_unsupported(&self, model: &ModelRef) {
        let key = model.label();
        let mut set = self.unsupported.lock();
        if !set.insert(key) {
            return;
        }
        self.persist_locked(&set);
    }

    pub fn clear(&self, model: &ModelRef) {
        let key = model.label();
        let mut set = self.unsupported.lock();
        if !set.remove(&key) {
            return;
        }
        self.persist_locked(&set);
    }

    fn persist_locked(&self, set: &std::collections::BTreeSet<String>) {
        let Some(path) = &self.path else { return };
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            log::warn!("无法创建图片支持缓存目录 {}：{e}", parent.display());
            return;
        }
        let items: Vec<&String> = set.iter().collect();
        let Ok(json) = serde_json::to_string_pretty(&items) else { return };
        let tmp = path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, json).and_then(|_| std::fs::rename(&tmp, path)) {
            let _ = std::fs::remove_file(&tmp);
            log::warn!("无法写入图片支持缓存 {}：{e}", path.display());
        }
    }
}

/// 判断服务端报错是否在说「当前模型不支持图片输入」。
/// 仅在本次请求实际包含图片且返回 `LlmError::BadRequest` 时调用。
pub fn looks_like_image_unsupported(message: &str) -> bool {
    let m = message.to_lowercase();
    const PATTERNS: &[&str] = &[
        "does not support image",
        "doesn't support image",
        "do not support image",
        "don't support image",
        "not support image",
        "image input is not supported",
        "image input modality is not enabled",
        "images are not supported",
        "image is not supported",
        "image_url is only supported",
        "image_url is not supported",
        "input_image is not supported",
        "unknown variant `image_url`",
        "unknown variant 'image_url'",
        "unknown variant \"image_url\"",
        "unknown variant `input_image`",
        "unknown variant 'input_image'",
        "unknown variant `image`",
        "unknown variant 'image'",
        "unsupported content type: image",
        "invalid content type. image_url",
        "does not support vision",
        "doesn't support vision",
        "vision is not supported",
        "not a vision model",
        "not a multimodal model",
        "multimodal input is not supported",
        "does not support multimodal",
        "inline data is not supported",
        "inlinedata is not supported",
        "expected string, got array",
        "invalid type: sequence, expected a string",
        "content must be a string",
        "chatcompletionrequestusermessagecontent",
        // l10n:ignore —— 匹配服务端返回的中文错误原文
        "不支持图片",
        // l10n:ignore —— 匹配服务端返回的中文错误原文
        "不支持图像",
        // l10n:ignore —— 匹配服务端返回的中文错误原文
        "不支持多模态",
        // l10n:ignore —— 匹配服务端返回的中文错误原文
        "不支持视觉",
    ];
    PATTERNS.iter().any(|p| m.contains(p))
}

#[cfg(test)]
mod image_support_tests {
    use super::*;

    #[test]
    fn 缓存默认空并支持落盘与重载() {
        let dir = std::env::temp_dir().join(format!("djg-img-cache-{}", crate::new_id()));
        let path = dir.join("no-image-models.json");
        let model = ModelRef::new("openai", "text-only-model");

        let cache = ImageSupportCache::open(path.clone());
        assert!(!cache.is_unsupported(&model));

        cache.mark_unsupported(&model);
        assert!(cache.is_unsupported(&model));

        // 重新打开后依然存在
        let reloaded = ImageSupportCache::open(path.clone());
        assert!(reloaded.is_unsupported(&model));
        assert!(!reloaded.is_unsupported(&ModelRef::new("openai", "gpt-4o")));

        reloaded.clear(&model);
        assert!(!reloaded.is_unsupported(&model));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 识别常见不支持图片的报错文案() {
        for msg in [
            "This model does not support image input.",
            "image_url is only supported by certain models",
            "unknown variant `image_url`, expected `text`",
            "Image input modality is not enabled for models/foo",
            "model does not support vision",
            "Invalid type: sequence, expected a string",
            "该模型不支持图片输入",
            "模型不支持多模态",
        ] {
            assert!(looks_like_image_unsupported(msg), "should match: {msg}");
        }
        for msg in
            ["rate limit exceeded", "invalid api key", "maximum context length exceeded", "max_tokens must be <= 4096"]
        {
            assert!(!looks_like_image_unsupported(msg), "should not match: {msg}");
        }
    }
}
