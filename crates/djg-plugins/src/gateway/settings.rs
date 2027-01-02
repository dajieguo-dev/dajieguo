//! 本地模型 API 网关的配置数据结构（存于 `config/app.toml` 的 `[gateway]` 段，默认关闭）。
//!
//! 密钥值绝不落盘到 TOML 配置，统一保存在 `credentials.json`（权限 0600）的 `gateway:<id>` 条目中，
//! 且在账号同步中被显式排除。

use djg_core::ModelRef;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

/// 默认监听地址（仅回环，不对局域网开放）。
pub const DEFAULT_GATEWAY_BIND: &str = "127.0.0.1";
/// 默认监听端口（避开 magpie 的 3425，方便同机共存）。
pub const DEFAULT_GATEWAY_PORT: u16 = 3426;
/// 托管网关密钥前缀。
pub const GATEWAY_KEY_PREFIX: &str = "sk-djg-";
/// 凭据库里网关密钥的键前缀。
pub const GATEWAY_CRED_PREFIX: &str = "gateway:";
/// 最多允许配置的网关密钥条数。
pub const MAX_GATEWAY_KEYS: usize = 64;

/// 某条网关密钥在 `credentials.json` 中的存储键名。
pub fn gateway_credential_key(id: &str) -> String {
    format!("{GATEWAY_CRED_PREFIX}{id}")
}

/// 网关支持的对外协议类型（每个协议可独立开关，并可选绑定独立端口并行启动）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayProtocol {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
    Gemini,
    Ollama,
}

impl GatewayProtocol {
    pub const ALL: [GatewayProtocol; 5] =
        [Self::OpenAiChat, Self::OpenAiResponses, Self::Anthropic, Self::Gemini, Self::Ollama];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai_chat",
            Self::OpenAiResponses => "openai_responses",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Ollama => "ollama",
        }
    }

    /// 解析 CLI 或配置传入的协议名（兼容 snake_case、kebab-case 与常用简称）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "openai_chat" | "openai" | "chat" => Some(Self::OpenAiChat),
            "openai_responses" | "responses" => Some(Self::OpenAiResponses),
            "anthropic" | "claude" | "messages" => Some(Self::Anthropic),
            "gemini" | "google" => Some(Self::Gemini),
            "ollama" => Some(Self::Ollama),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAiChat => "OpenAI Chat",
            Self::OpenAiResponses => "OpenAI Responses",
            Self::Anthropic => "Anthropic Messages",
            Self::Gemini => "Google Gemini",
            Self::Ollama => "Ollama",
        }
    }

    /// 供界面展示的代表路径提示。
    pub fn path_hint(self) -> &'static str {
        match self {
            Self::OpenAiChat => "/v1/chat/completions",
            Self::OpenAiResponses => "/v1/responses",
            Self::Anthropic => "/v1/messages",
            Self::Gemini => "/v1beta/models",
            Self::Ollama => "/api/chat · /api/generate · /api/tags",
        }
    }
}

/// 单个协议的开关与可选独立端口设置。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtocolEndpointSettings {
    pub enabled: bool,
    /// 为空时复用主端口；填写端口号时并行启动该端口的独立监听器。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
}

impl Default for ProtocolEndpointSettings {
    fn default() -> Self {
        Self { enabled: true, port: None }
    }
}

/// 全部对外协议的开关与端口配置。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProtocolEndpointsSettings {
    pub openai_chat: ProtocolEndpointSettings,
    pub openai_responses: ProtocolEndpointSettings,
    pub anthropic: ProtocolEndpointSettings,
    pub gemini: ProtocolEndpointSettings,
    pub ollama: ProtocolEndpointSettings,
}

impl ProtocolEndpointsSettings {
    pub fn get(&self, proto: GatewayProtocol) -> &ProtocolEndpointSettings {
        match proto {
            GatewayProtocol::OpenAiChat => &self.openai_chat,
            GatewayProtocol::OpenAiResponses => &self.openai_responses,
            GatewayProtocol::Anthropic => &self.anthropic,
            GatewayProtocol::Gemini => &self.gemini,
            GatewayProtocol::Ollama => &self.ollama,
        }
    }

    pub fn get_mut(&mut self, proto: GatewayProtocol) -> &mut ProtocolEndpointSettings {
        match proto {
            GatewayProtocol::OpenAiChat => &mut self.openai_chat,
            GatewayProtocol::OpenAiResponses => &mut self.openai_responses,
            GatewayProtocol::Anthropic => &mut self.anthropic,
            GatewayProtocol::Gemini => &mut self.gemini,
            GatewayProtocol::Ollama => &mut self.ollama,
        }
    }

    pub fn is_enabled(&self, proto: GatewayProtocol) -> bool {
        self.get(proto).enabled
    }

    pub fn effective_port(&self, proto: GatewayProtocol, main_port: u16) -> u16 {
        self.get(proto).port.filter(|p| *p > 0).unwrap_or(main_port)
    }
}

/// 一条由配置规划出的待启动 HTTP 监听器（多个共用同一端口的协议会自动合并到同一监听器）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedListener {
    pub bind_spec: String,
    pub port: u16,
    pub is_main: bool,
    pub protocols: Vec<GatewayProtocol>,
}

/// 一条具名网关密钥的元数据（不包含明文密钥）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayKeyEntry {
    pub id: String,
    pub name: String,
    /// 脱敏前缀（如 `sk-djg-ab12…cd34`），仅供界面和日志展示。
    pub key_prefix: String,
    pub enabled: bool,
    /// 允许访问的模型匹配模式（空数组表示全部模型；支持 `*`、`provider/*`、`provider/model`、`group/<id>`）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_models: Vec<String>,
    /// 仅对该密钥生效的模型别名映射。
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub aliases: IndexMap<String, String>,
    /// 可选过期时间（Unix 毫秒时间戳；为空表示永不过期）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at_ms: Option<i64>,
    pub created_at_ms: i64,
}

impl GatewayKeyEntry {
    pub fn display_name(&self) -> &str {
        if self.name.trim().is_empty() { &self.key_prefix } else { self.name.as_str() }
    }

    pub fn is_expired(&self, now_ms: i64) -> bool {
        self.expires_at_ms.is_some_and(|exp| exp > 0 && now_ms >= exp)
    }
}

/// 网关审计日志与老数据压缩策略（存于 `config/app.toml` 的 `[gateway.audit]` 段）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayAuditSettings {
    /// 是否将脱敏审计事件落盘到 `<home>/gateway/audit.jsonl`（默认开启）。
    pub enabled: bool,
    /// 是否同时记录目录查询（`/v1/models`、`/api/tags`、`/health` 等低价值噪声，默认关闭）。
    pub log_catalog_requests: bool,
    /// 后台定时清理与压缩周期（小时）；0 表示关闭定时任务（仍保留阈值触发与手动触发）。
    pub cleanup_interval_hours: u32,
    /// 审计明细保留天数；超出部分将被压缩为数值统计后从明细中移除（0 表示不按时间清理）。
    pub detail_retention_days: u32,
    /// 审计明细最大保留条数；超出部分从最旧开始压缩（0 表示不限条数）。
    pub max_detail_entries: u32,
    /// 审计明细文件体积上限（MiB）；超出部分从最旧开始压缩（0 表示不限体积）。
    pub max_detail_storage_mb: u32,
    /// 是否永久留存压缩后的每日数值统计（请求数、Token、延迟与拒绝次数等，不含正文或密钥）。
    pub keep_rollups_forever: bool,
    /// 仅在 `keep_rollups_forever = false` 时生效：数值统计桶保留天数（0 表示不按时间清理）。
    pub rollup_retention_days: u32,
}

impl Default for GatewayAuditSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            log_catalog_requests: false,
            cleanup_interval_hours: 6,
            detail_retention_days: 14,
            max_detail_entries: 20_000,
            max_detail_storage_mb: 32,
            keep_rollups_forever: true,
            rollup_retention_days: 365,
        }
    }
}

/// 本地模型 API 网关设置。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewaySettings {
    /// 是否随应用自动启动网关（默认关闭）。
    pub enabled: bool,
    /// 监听地址（默认 `127.0.0.1`）。当 `allow_lan` 为真时实际绑定 `0.0.0.0`（或显式非回环地址）。
    pub bind_addr: String,
    /// 主监听端口（默认 `3426`）。未单独指定端口的协议会复用该端口。
    pub port: u16,
    /// 允许局域网其他设备连接。开启后非本机或经反向代理转发的请求必须携带有效网关密钥。
    pub allow_lan: bool,
    /// 即使请求来自本机回环地址，也必须携带有效网关密钥。
    pub require_auth_on_loopback: bool,
    /// 是否在 `/v1/models` 列表中同时暴露不带 `provider/` 前缀的裸模型名。
    pub expose_bare_models: bool,
    /// 当客户端传入空模型名、`default` 或 `auto` 时使用的默认模型。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<ModelRef>,
    /// 全局模型别名（例如 `fast -> deepseek/deepseek-chat`、`coding -> group/daily`）。
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub aliases: IndexMap<String, String>,
    /// 各协议独立开关与可选独立端口。
    pub protocols: ProtocolEndpointsSettings,
    /// 审计日志、定期清理与数值压缩策略。
    pub audit: GatewayAuditSettings,
    /// 已创建的网关密钥元数据列表。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<GatewayKeyEntry>,
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: DEFAULT_GATEWAY_BIND.to_string(),
            port: DEFAULT_GATEWAY_PORT,
            allow_lan: false,
            require_auth_on_loopback: false,
            expose_bare_models: false,
            default_model: None,
            aliases: IndexMap::new(),
            protocols: ProtocolEndpointsSettings::default(),
            audit: GatewayAuditSettings::default(),
            keys: Vec::new(),
        }
    }
}

impl GatewaySettings {
    /// 根据 `allow_lan` 与 `bind_addr` 计算实际监听主机。
    pub fn effective_host(&self) -> &str {
        if self.allow_lan {
            let trimmed = self.bind_addr.trim();
            if trimmed.is_empty() || trimmed == "127.0.0.1" || trimmed.eq_ignore_ascii_case("localhost") {
                "0.0.0.0"
            } else {
                trimmed
            }
        } else {
            let trimmed = self.bind_addr.trim();
            if trimmed.is_empty() { DEFAULT_GATEWAY_BIND } else { trimmed }
        }
    }

    /// 把指定端口与有效监听主机拼成 socket 地址字符串。
    pub fn bind_spec_for_port(&self, port: u16) -> String {
        let host = self.effective_host();
        if host.contains(':') && !host.starts_with('[') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
    }

    /// 根据配置计算主端口的实际绑定地址字符串。
    pub fn effective_bind_addr(&self) -> String {
        self.bind_spec_for_port(self.port)
    }

    /// 规划全部需要并行启动的监听器（共用同一端口的启用协议合并为同一个监听器，主端口排在最前）。
    pub fn planned_listeners(&self) -> Vec<PlannedListener> {
        let mut by_port: IndexMap<u16, Vec<GatewayProtocol>> = IndexMap::new();
        for proto in GatewayProtocol::ALL {
            if !self.protocols.is_enabled(proto) {
                continue;
            }
            let port = self.protocols.effective_port(proto, self.port);
            by_port.entry(port).or_default().push(proto);
        }
        let mut out: Vec<PlannedListener> = by_port
            .into_iter()
            .map(|(port, protocols)| PlannedListener {
                bind_spec: self.bind_spec_for_port(port),
                port,
                is_main: port == self.port,
                protocols,
            })
            .collect();
        out.sort_by_key(|l| (!l.is_main, l.port));
        out
    }

    /// 供界面展示和本机客户端复制的基础地址（即使绑定 `0.0.0.0` 也返回本机可达的 `http://127.0.0.1:<port>`）。
    pub fn local_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// 返回指定协议实际对外可达的本机 URL（优先独立端口，否则主端口）。
    pub fn protocol_local_url(&self, proto: GatewayProtocol) -> String {
        format!("http://127.0.0.1:{}", self.protocols.effective_port(proto, self.port))
    }

    pub fn validate_port(port: u16) -> Result<(), String> {
        if port == 0 {
            return Err(::djg_l10n::t!("端口必须在 1 到 65535 之间。").to_string());
        }
        Ok(())
    }

    /// 解析可选独立端口输入框（留空返回 `Ok(None)`，表示复用主端口）。
    pub fn parse_optional_port(raw: &str) -> Result<Option<u16>, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let port = trimmed.parse::<u16>().map_err(|_| ::djg_l10n::t!("端口必须在 1 到 65535 之间。").to_string())?;
        Self::validate_port(port)?;
        Ok(Some(port))
    }

    pub fn validate_alias(from: &str, to: &str) -> Result<(), String> {
        if from.trim().is_empty() {
            return Err(::djg_l10n::t!("别名不能为空。").to_string());
        }
        if to.trim().is_empty() {
            return Err(::djg_l10n::t!("目标模型不能为空。").to_string());
        }
        Ok(())
    }
}
