//! 配置的各顶级段落数据结构与默认值（字段名和 serde 属性保持与旧版 `config.toml` 完全一致）。

use std::path::PathBuf;

use djg_core::{
    AgentRole, ModelInfo, ModelRef, PermissionMode, ReasoningEffort, RuntimeSettings, SandboxMode, SendMode,
};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Defaults {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub reasoning_effort: ReasoningEffort,
    pub permission_mode: PermissionMode,
    pub sandbox_mode: SandboxMode,
    /// 默认工具模式：full（完整）| code（纯编程，无浏览器/桌面/联网/MCP）| minimal（极简 Pi 4 工具）| chat（纯对话，无工具）。
    #[serde(default)]
    pub tool_mode: djg_core::ToolMode,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            provider: None,
            model: None,
            reasoning_effort: ReasoningEffort::High,
            permission_mode: PermissionMode::Ask,
            // 有可用命令沙箱的平台默认启用：macOS 用 Seatbelt，Linux 在宿主机装有可用
            // Bubblewrap（bwrap）时同样默认 workspace-write；都没有时（如 Windows，
            // 或未装 bwrap 的 Linux）保持无沙箱配逐步确认。
            sandbox_mode: if cfg!(target_os = "macos") || crate::sandbox::bwrap_available() {
                SandboxMode::WorkspaceWrite
            } else {
                SandboxMode::DangerFullAccess
            },
            tool_mode: djg_core::ToolMode::Full,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentSettings {
    pub max_steps: u32,
    pub max_retries: u32,
    pub idle_timeout_secs: u64,
    pub first_response_timeout_secs: u64,
    pub turn_timeout_secs: u64,
    pub max_model_requests: usize,
    pub max_background_jobs: usize,
    pub session_token_budget: Option<u64>,
    pub auto_compact: bool,
    pub adaptive_compaction: bool,
    #[serde(serialize_with = "short_f32")]
    pub compaction_threshold: f32,
    pub compaction_strategy: djg_core::CompactionStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compaction_max_tokens: Option<u32>,
    pub keep_recent_steps: usize,
    pub keep_recent_tokens: Option<u64>,
    pub overflow_recovery: djg_core::settings::OverflowRecovery,
    pub compact_reuse_prefix: bool,
    pub compact_background: bool,
    pub compact_max_attempts: u32,
    pub compact_cost_limit: Option<djg_core::settings::CompactionCost>,
    /// 超大窗口模型的日常有效工作区软上限（token）：`None` 采用默认 400K，`Some(0)` 表示不限制。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_context_cap: Option<u64>,
    pub tool_output_limit: usize,
    pub max_parallel_tools: usize,
    pub tool_dispatch_strategy: djg_core::ToolDispatchStrategy,
    pub overflow_prune_tool_outputs: bool,
    pub retain_recent_users_after_compaction: bool,
    pub commit_ready_summary_on_stop: bool,
    pub drain_system_mail_before_stop: bool,
    pub truncated_tool_calls: djg_core::TruncatedToolCallsPolicy,
    pub subagent_max_depth: u32,
    pub subagent_max_count: usize,
    /// 允许子任务（含默认模型和角色偏好模型）跨服务商使用与父任务不同的模型接收方。
    #[serde(default)]
    pub subagent_allow_cross_provider: bool,
    pub auto_title: bool,
    /// 助手还在工作时又发了新消息：排队等它做完，还是打断它。输入框里按 ⌘↵ 可以临时用另一种。
    pub send_mode: SendMode,
    pub custom_instructions: String,
    /// `AGENTS.md`（或 `CLAUDE.md`）体积超过多少 KB 时弹窗提醒优化；`0` 表示关闭提醒。
    pub instruction_warn_kb: u64,
    /// 子任务默认模型（未指定时沿用父任务模型；角色自带 `model_preference` 时以角色为准）。
    /// 放在普通字段之后：TOML 表要排在标量字段后面。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subagent_model: Option<ModelRef>,
    /// 自己建的子任务角色（`[[agent.roles]]`）。放在最后：配置文件里表要排在普通字段后面。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<AgentRole>,
}

/// f32 直接当 f64 写会变成 `0.800000011920929`；按最短的十进制写法转一下，配置文件里就是 `0.8`。
fn short_f32<S: serde::Serializer>(v: &f32, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_f64(v.to_string().parse().unwrap_or_else(|_| f64::from(*v)))
}

impl Default for AgentSettings {
    fn default() -> Self {
        let d = RuntimeSettings::default();
        Self {
            max_steps: d.max_steps,
            max_retries: d.max_retries,
            idle_timeout_secs: d.idle_timeout_secs,
            first_response_timeout_secs: d.first_response_timeout_secs,
            turn_timeout_secs: d.turn_timeout_secs,
            max_model_requests: d.max_model_requests,
            max_background_jobs: d.max_background_jobs,
            session_token_budget: d.session_token_budget,
            auto_compact: d.auto_compact,
            adaptive_compaction: d.adaptive_compaction,
            compaction_threshold: d.compaction_threshold,
            compaction_strategy: d.compaction_strategy,
            compaction_max_tokens: d.compaction_max_tokens,
            keep_recent_steps: d.keep_recent_steps,
            keep_recent_tokens: d.keep_recent_tokens,
            overflow_recovery: d.overflow_recovery,
            compact_reuse_prefix: d.compact_reuse_prefix,
            compact_background: d.compact_background,
            compact_max_attempts: d.compact_max_attempts,
            compact_cost_limit: d.compact_cost_limit,
            effective_context_cap: None,
            tool_output_limit: d.tool_output_limit,
            max_parallel_tools: d.max_parallel_tools,
            tool_dispatch_strategy: d.tool_dispatch_strategy,
            overflow_prune_tool_outputs: d.overflow_prune_tool_outputs,
            retain_recent_users_after_compaction: d.retain_recent_users_after_compaction,
            commit_ready_summary_on_stop: d.commit_ready_summary_on_stop,
            drain_system_mail_before_stop: d.drain_system_mail_before_stop,
            truncated_tool_calls: d.truncated_tool_calls,
            subagent_max_depth: d.subagent_max_depth,
            subagent_max_count: d.subagent_max_count,
            subagent_allow_cross_provider: d.subagent_allow_cross_provider,
            auto_title: d.auto_title,
            send_mode: SendMode::default(),
            custom_instructions: String::new(),
            instruction_warn_kb: crate::prompts::DEFAULT_INSTRUCTION_WARN_KB,
            subagent_model: d.subagent_model,
            roles: Vec::new(),
        }
    }
}

impl AgentSettings {
    /// 把主循环执行与恢复策略恢复为基准测试验证的默认值。
    pub fn reset_loop_strategies(&mut self) {
        let d = RuntimeSettings::default();
        self.tool_dispatch_strategy = d.tool_dispatch_strategy;
        self.max_parallel_tools = d.max_parallel_tools;
        self.overflow_prune_tool_outputs = d.overflow_prune_tool_outputs;
        self.retain_recent_users_after_compaction = d.retain_recent_users_after_compaction;
        self.commit_ready_summary_on_stop = d.commit_ready_summary_on_stop;
        self.drain_system_mail_before_stop = d.drain_system_mail_before_stop;
        self.truncated_tool_calls = d.truncated_tool_calls;
    }

    /// 是否存在偏离默认值的执行与恢复策略配置。
    pub fn has_custom_loop_strategies(&self) -> bool {
        let d = RuntimeSettings::default();
        self.tool_dispatch_strategy != d.tool_dispatch_strategy
            || self.max_parallel_tools != d.max_parallel_tools
            || self.overflow_prune_tool_outputs != d.overflow_prune_tool_outputs
            || self.retain_recent_users_after_compaction != d.retain_recent_users_after_compaction
            || self.commit_ready_summary_on_stop != d.commit_ready_summary_on_stop
            || self.drain_system_mail_before_stop != d.drain_system_mail_before_stop
            || self.truncated_tool_calls != d.truncated_tool_calls
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SandboxSettings {
    /// workspace-write 模式下命令是否可以联网（read-only 一律断网）。
    pub network_access: bool,
    /// workspace-write 额外可写目录（构建缓存等），支持 `~`。
    pub extra_writable: Vec<String>,
    pub workspace_environment: std::collections::BTreeMap<PathBuf, Vec<String>>,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            network_access: true,
            workspace_environment: std::collections::BTreeMap::new(),
            extra_writable: [
                "~/.cargo/registry",
                "~/.cargo/git",
                "~/.rustup",
                "~/.npm",
                "~/.pnpm-store",
                "~/Library/pnpm",
                "~/.local/share/pnpm",
                "~/.cache",
                "~/Library/Caches",
                "~/.gradle/caches",
                "~/.m2/repository",
                "~/go/pkg",
                "~/.bun/install/cache",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PermissionSettings {
    /// 规则格式：`bash:<命令前缀>`、`edit:<目录>`、`fetch:<域名>`、`computer:use`。
    pub allow: Vec<String>,
    pub deny: Vec<String>,
    /// 没法保存改动前的版本（恢复点）就不写文件：工作区之外、文件太大、空间用完时直接拒绝。
    pub require_restore_point: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiSettings {
    /// light | dark | system
    pub theme: String,
    /// 界面语言：`auto`（跟随系统）或者十种语言的代码之一（zh-CN、zh-TW、en、ja、ko、es、fr、de、pt-BR、ru）。
    pub locale: String,
    pub recent_workspaces: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_workspace: Option<String>,
    /// 侧栏里收起了的项目（工作区路径）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub collapsed_projects: Vec<String>,
    /// 上次退出时主窗口的位置与大小，下次启动照样摆好。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowState>,
    /// 左侧栏（会话列表）宽度（逻辑像素）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<u32>,
    /// 右侧栏停在哪一页：files | git | session。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_page: Option<String>,
    /// 右侧栏宽度（逻辑像素）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_width: Option<u32>,
    /// 右侧栏是否开着；没有记录就是关着。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_open: Option<bool>,
    /// 终端面板高度（逻辑像素）。终端现在是右侧栏里的标签，不再有这个高度；旧配置里的值留着不动。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub terminal_height: Option<u32>,
    /// 退出时中间主区正在看的对话（会话 id）；没有记录就是新对话。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_chat: Option<String>,
    /// 退出时右侧栏里的标签（页面与文件），下次启动恢复。`None` 是还没有写过（旧版本的配置），
    /// 这时从下面的 `tabs`、`active_tab` 和 `panel_page` 迁移。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_tabs: Option<Vec<TabState>>,
    /// `panel_tabs` 里退出时处于前台的那个的序号。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub panel_active_tab: Option<usize>,
    /// 旧版本退出时打开着的标签（对话与文件）；新版本只在升级后第一次启动时读它，不再写。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<TabState>,
    /// 旧版本 `tabs` 里退出时处于前台的那个的序号。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_tab: Option<usize>,
    /// 用户主动添加到侧边栏的项目目录。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sidebar_projects: Vec<String>,
    /// 侧边栏置顶的项目路径列表。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pinned_projects: Vec<String>,
    /// 侧边栏项目的自定义排序顺序。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub project_order: Vec<String>,
    /// 每个项目内会话的自定义排序顺序。
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub session_order: std::collections::BTreeMap<String, Vec<String>>,
    /// 侧边栏排序方式：`custom` 或 `recent`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidebar_sort: Option<String>,
    /// 启动时和之后每天检查官网有没有新版本（Windows、Linux；macOS 的更新由 Sparkle 管，开关记在系统偏好里）。
    pub auto_check_updates: bool,
    /// 已经提示过的新版本：同一个新版本只自动提示一次（手动点「检查更新」不受影响）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notified_update: Option<String>,
    /// 首次使用的引导点过「稍后再说」：欢迎页不再放引导卡片（设置的「关于」里仍能打开离线演示）。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub onboarding_dismissed: bool,
    /// 使用模式：`work`（办公模式）| `coding`（编程模式）。`None` 表示尚未选择，老用户自动按编程模式运行。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_mode: Option<AppMode>,
    /// 防止电脑休眠（默认开启）：应用运行期间阻止系统自动休眠，确保 `/sleep`、长任务与定时任务不被打断。
    pub prevent_sleep: bool,
}

/// 使用模式：办公模式（聚焦文档、资料整理与日常任务）或编程模式（完整开发工作台）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppMode {
    Work,
    Coding,
}

impl AppMode {
    pub const ALL: [AppMode; 2] = [AppMode::Work, AppMode::Coding];

    pub fn is_work(self) -> bool {
        matches!(self, Self::Work)
    }

    pub fn is_coding(self) -> bool {
        matches!(self, Self::Coding)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Work => ::djg_l10n::t!("办公模式"),
            Self::Coding => ::djg_l10n::t!("编程模式"),
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Work => ::djg_l10n::t!("办公"),
            Self::Coding => ::djg_l10n::t!("编程"),
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Work => {
                ::djg_l10n::t!("聚焦文档、资料整理、网页调研与定时任务，隐藏 Git、终端与代码指标等开发工具。")
            }
            Self::Coding => {
                ::djg_l10n::t!("完整开发工作台，保留文件树、Git、Diff 审查、终端、独立工作目录与命令沙箱控制。")
            }
        }
    }
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            theme: "system".to_string(),
            locale: djg_l10n::AUTO.to_string(),
            recent_workspaces: Vec::new(),
            last_workspace: None,
            collapsed_projects: Vec::new(),
            window: None,
            sidebar_width: None,
            panel_page: None,
            panel_width: None,
            panel_open: None,
            terminal_height: None,
            current_chat: None,
            panel_tabs: None,
            panel_active_tab: None,
            tabs: Vec::new(),
            active_tab: None,
            sidebar_projects: Vec::new(),
            pinned_projects: Vec::new(),
            project_order: Vec::new(),
            session_order: std::collections::BTreeMap::new(),
            sidebar_sort: None,
            auto_check_updates: true,
            notified_update: None,
            onboarding_dismissed: false,
            app_mode: None,
            prevent_sleep: true,
        }
    }
}

/// 一个要在下次启动时恢复的标签。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct TabState {
    /// files（文件树）| git | session（会话详情）| file（文件）；旧版本还会写 chat（对话）。
    pub kind: String,
    /// 文件的绝对路径（旧版本的 chat 是会话 id）；页面没有目标。
    pub target: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
}

/// 主窗口的位置与大小（逻辑像素）。位置是相对主屏左上角的。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WindowState {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// 电脑操作：让 Agent 看屏幕、动鼠标、敲键盘。涉及整台电脑，所以默认关着。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ComputerSettings {
    /// 打开后模型才看得到 `computer` 工具（还需要在系统里给辅助程序授权）。
    pub enabled: bool,
    pub allow_full_screenshot: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NetworkSettings {
    /// 访问模型服务时使用的代理，如 `http://127.0.0.1:7890`。留空则读取环境变量。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    /// 是否开启网络访问监控（默认关闭）。开启后记录全部网络请求内容，包含更新检查等。
    pub monitor_enabled: bool,
    /// 最多保留多少条记录（0 表示不按条数限制）。
    pub monitor_max_entries: u32,
    /// 最多保留最近多少天的记录（0 表示不按天数限制）。
    pub monitor_max_age_days: u32,
    /// 监控记录总大小上限（MB，0 表示不按大小限制）。
    pub monitor_max_storage_mb: u32,
    /// 单条请求体/响应体截断上限（KB，0 表示不截断）。
    pub monitor_max_body_kb: u32,
    /// 禁止后台自动联网（如价格库自动刷新与自动更新检查）；用户主动点击检查更新或发起对话不受影响。
    pub disable_background_requests: bool,
}

impl Default for NetworkSettings {
    fn default() -> Self {
        Self {
            proxy: None,
            monitor_enabled: false,
            monitor_max_entries: 500,
            monitor_max_age_days: 7,
            monitor_max_storage_mb: 50,
            monitor_max_body_kb: 64,
            disable_background_requests: false,
        }
    }
}

/// 运行操作审计配置（`app.toml` 的 `[audit]`，默认关闭）。
/// 开启后记录本机工具调用、权限审批、配置变更与系统事件（压缩、路由切换、提醒等）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AuditSettings {
    /// 是否开启运行操作审计（默认关闭）。
    pub enabled: bool,
    /// 最多保留多少条记录（0 表示不按条数限制）。
    pub max_entries: u32,
    /// 最多保留最近多少天的记录（0 表示不按天数限制）。
    pub max_age_days: u32,
    /// 审计记录总大小上限（MB，0 表示不按大小限制）。
    pub max_storage_mb: u32,
    /// 单条参数/输出内容截断上限（KB，0 表示不截断）。
    pub max_body_kb: u32,
}

impl Default for AuditSettings {
    fn default() -> Self {
        Self { enabled: false, max_entries: 1000, max_age_days: 7, max_storage_mb: 50, max_body_kb: 32 }
    }
}

/// 不属于任何项目的「全局任务」用的工作文件夹。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorkspaceSettings {
    /// 留空时编程模式用数据目录下的 `workspace`，办公模式用文稿目录下的 `大结果`。支持以 `~` 开头。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_dir: Option<String>,
}

/// 定时任务的运行方式。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ScheduleSettings {
    /// 有启用的定时任务时，关掉窗口只是把应用藏起来（从 Dock 点开即可），任务才能到点照常执行。
    pub keep_running: bool,
    /// 每个任务保留在主列表里的运行次数，0 表示不自动归档。
    pub keep_runs: u32,
    pub notify: bool,
    pub daily_token_budget: Option<u64>,
    pub approval_wait_minutes: u16,
}

impl Default for ScheduleSettings {
    fn default() -> Self {
        Self { keep_running: true, keep_runs: 30, notify: false, daily_token_budget: None, approval_wait_minutes: 15 }
    }
}

/// 通知中心：哪些提醒要提示、要不要弹系统通知。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct NotificationSettings {
    /// 新提醒同时弹一条系统通知，只写状态、不写正文。默认关闭；只有 macOS 有系统通知，其余系统只有应用内提醒。
    pub system: bool,
    /// 静音的提醒种类（`approval / failure / budget / storage / summary`）：照样记下，但一开始就算已读，
    /// 不计入未读数，也不弹系统通知。静音不影响任务本身怎么运行。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub muted: Vec<String>,
}

impl NotificationSettings {
    pub fn is_muted(&self, kind: &str) -> bool {
        self.muted.iter().any(|k| k == kind)
    }
}

/// 独立工作目录（Git Worktree）：新任务可以放进从当前提交拉出来的专用目录里做，彼此改文件互不覆盖。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct WorktreeSettings {
    /// 关掉后输入框里不再提供「独立工作目录」；已经建好的目录和任务照常保留、照常能在项目菜单里管理。
    pub enabled: bool,
}

impl Default for WorktreeSettings {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProviderEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// 自定义服务商官网或控制台地址（仅支持 http:// 或 https://；空字符串表示显式清除预设默认值）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub website: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub headers: IndexMap<String, String>,
    /// 存放在凭据库中的敏感请求头名（值保存在 `credentials.json`，不落盘到配置文件）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub secret_headers: Vec<String>,
    /// 按模型覆盖的自定义请求头（键是模型 id，忽略大小写覆盖 `headers`）。
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub model_headers: IndexMap<String, IndexMap<String, String>>,
    /// 多 API Key 账号列表（用于轮询/故障转移）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<djg_core::KeyAccount>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ModelInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_reasoning: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_param: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream_usage: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens_field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anthropic_cache_ttl_1h: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_retention: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ProjectMemorySettings {
    pub mode: Option<djg_core::memory::MemoryMode>,
    pub local_only: bool,
    pub exclude_global: bool,
    pub allowed_providers: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MemorySettings {
    pub project_default: djg_core::memory::MemoryMode,
    pub global_enabled: bool,
    pub global_cloud: bool,
    pub projects: IndexMap<String, ProjectMemorySettings>,
}

impl Default for MemorySettings {
    fn default() -> Self {
        Self {
            project_default: djg_core::memory::MemoryMode::Suggest,
            global_enabled: true,
            global_cloud: false,
            projects: IndexMap::new(),
        }
    }
}

/// 技能管理与多目录软链接同步配置（`app.toml` 的 `[skills]`）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SkillsSettings {
    /// 统一技能目录（软链接同步的源目录）。留空时默认使用 `<数据目录>/skills`（如 `~/.dajieguo/skills`）。支持 `~`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hub_dir: Option<String>,
    /// 启用软链接同步的目标目录路径列表（如 `~/.claude/skills`、`~/.agents/skills`、`~/.cursor/skills`）。支持 `~`。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sync_targets: Vec<String>,
    /// 同步时是否自动把目标目录中的实体技能迁移到统一目录并在原位置留软链接（默认开启）。
    pub collect_to_hub: bool,
    /// 用户手动添加的自定义技能目录（参与搜索、管理与可选同步）。支持 `~`。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub custom_dirs: Vec<String>,
    /// 额外纳入大结果 Agent 加载范围的技能目录。支持 `~`。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub load_dirs: Vec<String>,
    /// 在大结果中全局停用的技能名称（不删除磁盘文件，仅对模型隐藏）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled: Vec<String>,
    /// 技能目录折叠阈值：`None` 自动（超过 24 个或清单超 4000 字符），`Some(0)` 强制全部列出，`Some(n)` 超过 n 个折叠。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub defer_threshold: Option<u32>,
}

impl Default for SkillsSettings {
    fn default() -> Self {
        Self {
            hub_dir: None,
            sync_targets: Vec::new(),
            collect_to_hub: true,
            custom_dirs: Vec::new(),
            load_dirs: Vec::new(),
            disabled: Vec::new(),
            defer_threshold: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 默认沙箱跟随平台可用能力：有沙箱就默认启用，没有才无沙箱。
    #[test]
    fn default_sandbox_follows_platform_capability() {
        let expected = if cfg!(target_os = "macos") || crate::sandbox::bwrap_available() {
            SandboxMode::WorkspaceWrite
        } else {
            SandboxMode::DangerFullAccess
        };
        assert_eq!(Defaults::default().sandbox_mode, expected);
    }
}
