//! 配置：内存里是一份聚合的 `Config`，磁盘上按 5 个分片 TOML 文件保存在 `<数据目录>/config/` 下。
//!
//! 未迁移的旧版 `<数据目录>/config.toml` 仍可读取与热重载，首次写入时自动迁移并改名备份。

mod presets;
mod sections;
mod shards;
mod store;

pub use crate::gateway::{GatewayKeyEntry, GatewaySettings};
pub use crate::storage::CleanupSettings;
pub use presets::{
    DEEPSEEK_ID, PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES, ProviderPreset,
    api_key_console_url, guess_limits, guess_model_info, guess_reasoning, guess_vision, is_sensitive_header,
    normalize_website_url, output_limit, preset_entry, preset_website_url, presets, protocol_label, protocol_short,
    protocols, secret_header_credential_key,
};
pub use sections::{
    AgentSettings, AppMode, AuditSettings, ComputerSettings, Defaults, MemorySettings, NetworkSettings,
    NotificationSettings, PermissionSettings, ProjectMemorySettings, ProviderEntry, SandboxSettings, ScheduleSettings,
    SkillsSettings, TabState, UiSettings, WindowState, WorkspaceSettings, WorktreeSettings,
};
pub use shards::ConfigShard;
pub use store::{ConfigStore, KeySource};

use djg_core::ModelRef;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub defaults: Defaults,
    pub agent: AgentSettings,
    pub memory: MemorySettings,
    pub project_compaction: IndexMap<String, djg_core::settings::ProjectCompaction>,
    pub native_compaction_models: Vec<ModelRef>,
    pub sandbox: SandboxSettings,
    pub permissions: PermissionSettings,
    pub computer: ComputerSettings,
    pub network: NetworkSettings,
    pub audit: AuditSettings,
    pub workspace: WorkspaceSettings,
    pub schedule: ScheduleSettings,
    pub notifications: NotificationSettings,
    pub billing: crate::billing::BillingSettings,
    /// 任务路由：按任务类型挑模型的规则（默认关）。
    pub routing: djg_core::RoutingConfig,
    /// 规划模式双模型编排（先强模型规划，后普通模型执行）。
    pub plan: djg_core::PlanModeConfig,
    /// 隐私脱敏（默认关）。
    pub privacy: djg_core::RedactConfig,
    pub worktree: WorktreeSettings,
    /// MCP 外部服务：总开关默认关。
    pub mcp: crate::mcp::McpSettings,
    /// 本地模型 API 网关：默认关，开启后供其他软件调用本软件配置的模型。
    pub gateway: crate::gateway::GatewaySettings,
    /// 技能管理与多目录软链接同步设置。
    pub skills: SkillsSettings,
    pub storage: CleanupSettings,
    pub ui: UiSettings,
    pub providers: IndexMap<String, ProviderEntry>,
    /// 路由组列表（虚拟模型 `group/<id>`）。放在最后：TOML 数组表要排在普通字段后面。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub routing_groups: Vec<djg_core::RoutingGroup>,
    /// 具名模型方案预设。放在最后：TOML 数组表要排在普通字段后面。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<djg_core::ModelProfile>,
}
