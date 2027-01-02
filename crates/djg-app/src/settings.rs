//! 设置：模型服务与密钥、通用、权限与沙箱、电脑操作、定时任务、Agent、技能、关于。它不是一个页面，而是盖在整个窗口上的模态框（由 `Shell` 弹出）。
//!
//! 每个控件改动即保存（写 `~/.dajieguo/config/` 下对应分片文件或凭据文件，旧配置首次写入自动迁移），引擎每次请求时重新读取，不用重启。

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use djg_computer::proto::{Permission, Status};
use djg_computer::{ComputerHost, HostError};
use djg_core::{
    BUDGET_OUTPUT_FALLBACK, CompactionStrategy, DEFAULT_MAX_OUTPUT_TOKENS, ModelInfo, ModelRef, OutputLimit,
    PermissionMode, ProviderConfig, ReasoningEffort, SandboxMode, SendMode, ToolDispatchStrategy,
    TruncatedToolCallsPolicy,
};
use djg_plugins::config::{
    AppMode, Config, KeySource, PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES,
    ProviderEntry, ProviderPreset, guess_model_info, normalize_website_url, output_limit, preset_entry,
    preset_website_url, presets, protocol_label, protocols,
};
use djg_plugins::credentials::CredentialStatus;
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;

use crate::kit::{self, Segmented, card, field, hint, mono, note, section, setting_row, tag};
use crate::links;
use crate::model::{Model, is_local};
use crate::modelpicker::ModelPicker;
use crate::network_monitor::NetworkMonitor;
use crate::prelude::*;
use crate::schedules;
use crate::theme::{self, Appearance, Tone};
use crate::updates;

mod account;
mod balance;
mod community;
mod gateway;
mod mcp;
mod mcp_form;
mod pricing;
mod protocol;
mod skills;
mod storage;

/// 下拉选项选中后要做的事。
type PickAction = Box<dyn Fn(&mut Window, &mut App)>;
/// 下拉里的一项：显示文字、是不是当前值、选中后的动作。
type PickItem = (String, bool, PickAction);

/// 设置里的页。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingsTab {
    Models,
    Gateway,
    Pricing,
    General,
    Permissions,
    Computer,
    Schedules,
    Agent,
    Community,
    Skills,
    Mcp,
    NetworkMonitor,
    Storage,
    Account,
    About,
}

impl SettingsTab {
    const ALL: [SettingsTab; 15] = [
        SettingsTab::Models,
        SettingsTab::Gateway,
        SettingsTab::Pricing,
        SettingsTab::General,
        SettingsTab::Permissions,
        SettingsTab::Computer,
        SettingsTab::Schedules,
        SettingsTab::Agent,
        SettingsTab::Community,
        SettingsTab::Skills,
        SettingsTab::Mcp,
        SettingsTab::NetworkMonitor,
        SettingsTab::Storage,
        SettingsTab::Account,
        SettingsTab::About,
    ];

    fn label(self) -> &'static str {
        match self {
            SettingsTab::Models => ::djg_l10n::t!("模型服务"),
            SettingsTab::Gateway => ::djg_l10n::t!("API 网关"),
            SettingsTab::Pricing => ::djg_l10n::t!("模型计价"),
            SettingsTab::General => ::djg_l10n::t!("通用"),
            SettingsTab::Permissions => ::djg_l10n::t!("权限与沙箱"),
            SettingsTab::Computer => ::djg_l10n::t!("电脑操作"),
            SettingsTab::Schedules => ::djg_l10n::t!("定时任务"),
            SettingsTab::Agent => "Agent",
            SettingsTab::Community => ::djg_l10n::t!("插件中心"),
            SettingsTab::Skills => ::djg_l10n::t!("技能"),
            SettingsTab::Mcp => "MCP",
            SettingsTab::NetworkMonitor => ::djg_l10n::t!("透明监控"),
            SettingsTab::Storage => ::djg_l10n::t!("存储"),
            SettingsTab::Account => ::djg_l10n::t!("账号与同步"),
            SettingsTab::About => ::djg_l10n::t!("关于"),
        }
    }

    fn icon(self) -> IconName {
        match self {
            SettingsTab::Models => IconName::Server,
            SettingsTab::Gateway => IconName::Globe,
            SettingsTab::Pricing => IconName::Coins,
            SettingsTab::General => IconName::SlidersHorizontal,
            SettingsTab::Permissions => IconName::ShieldCheck,
            SettingsTab::Computer => IconName::MousePointerClick,
            SettingsTab::Schedules => IconName::Clock,
            SettingsTab::Agent => IconName::Bot,
            SettingsTab::Community => IconName::Blocks,
            SettingsTab::Skills => IconName::Package,
            SettingsTab::Mcp => IconName::Plug,
            SettingsTab::NetworkMonitor => IconName::Server,
            SettingsTab::Storage => IconName::Database,
            SettingsTab::Account => IconName::Globe,
            SettingsTab::About => IconName::Info,
        }
    }

    fn visible(self, is_work: bool) -> bool {
        if !cfg!(target_os = "macos") && self == SettingsTab::Computer {
            return false;
        }
        if is_work && matches!(self, SettingsTab::Pricing | SettingsTab::Agent) {
            return false;
        }
        true
    }
}

/// 一次「测试连接」的结果。
enum Probe {
    Running,
    Ok(String),
    Failed(String),
}

/// 电脑操作页上，辅助程序的最新情况。
#[derive(Default)]
struct ComputerPanel {
    /// 辅助进程报告的状态；`None` 是没在运行（或还没问过）。
    status: Option<Status>,
    /// 连不上、启动不了的原因。
    problem: Option<String>,
    /// 有一个操作在进行（授权、重启、测试）。
    busy: bool,
    /// 轮询在跑。
    polling: bool,
    /// 用户去系统设置里给屏幕录制授权了：回到本窗口时把辅助程序重启一次，授权才会生效。
    awaiting_restart: bool,
    /// 最近一次测试截屏。
    test: Option<TestShot>,
    /// 这一页上次被画出来的时间：设置关掉以后，轮询自己停下。
    seen: Option<Instant>,
    /// 操作代次：防止在途轮询结果覆盖用户主动发起的授权/重启/测试状态。
    op_gen: u64,
}

struct TestShot {
    path: PathBuf,
    width: u32,
    height: u32,
    text: String,
}

impl Drop for TestShot {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct SettingsView {
    model: Entity<Model>,
    tab: SettingsTab,
    panel: ComputerPanel,
    /// 每个 Provider 一个密钥输入框，用到时才建。
    keys: HashMap<String, Entity<InputState>>,
    /// 每个 Provider 一个「添加模型」输入框。
    model_inputs: HashMap<String, Entity<InputState>>,
    probes: HashMap<String, Probe>,
    balance: balance::BalancePanel,
    protocol_panel: protocol::ProtocolPanel,
    probe_gen: HashMap<String, u64>,
    /// 环境里检测到、但用户还没添加的预设服务商密钥（只知道存在，不读值）。
    detected_keys: Vec<ProviderPreset>,
    allow_input: Entity<InputState>,
    deny_input: Entity<InputState>,
    writable: Entity<TextareaState>,
    instructions: Entity<TextareaState>,
    global_preferences: Entity<TextareaState>,
    instruction_warn_kb: Entity<InputState>,
    proxy: Entity<InputState>,
    storage: storage::StoragePanel,
    pricing: pricing::PricingPanel,
    skills: skills::SkillsPanel,
    community: community::Panel,
    mcp: mcp::McpPanel,
    gateway: gateway::GatewayPanel,
    netmon: Option<Entity<NetworkMonitor>>,
    account: account::AccountPanel,
    _sync_watch: Task<()>,
    /// MCP 服务的连接状态一变就重画（连上了、断了、工具清单更新了）。
    _mcp_watch: Task<()>,
    _gateway_watch: Task<()>,
    _community_watch: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl SettingsView {
    pub fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = model.read(cx).core.config.get();
        let allow_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(::djg_l10n::t!("例如 bash:cargo test 或 edit:/Users/me/proj"))
        });
        let deny_input = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("例如 bash:rm -rf")));
        let writable =
            cx.new(|cx| TextareaState::new(window, cx).rows(6).default_value(config.sandbox.extra_writable.join("\n")));
        let instructions = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(6)
                .placeholder(::djg_l10n::t!("追加到系统提示末尾的话，比如代码风格、回复语言、禁忌…"))
                .default_value(config.agent.custom_instructions.clone())
        });
        let preferences = model.read(cx).core.workbench.global_preferences().unwrap_or_default();
        let global_preferences =
            cx.new(|cx| TextareaState::new(window, cx).rows(5).default_value(preferences.join("\n")));
        let instruction_warn_kb = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(djg_plugins::prompts::DEFAULT_INSTRUCTION_WARN_KB.to_string())
                .default_value(config.agent.instruction_warn_kb.to_string())
        });
        let proxy = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(::djg_l10n::t!("留空则读取系统环境变量，例如 http://127.0.0.1:7890"))
                .default_value(config.network.proxy.clone().unwrap_or_default())
        });
        let subs = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            cx.subscribe_in(&allow_input, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.add_rule(true, window, cx);
                }
            }),
            cx.subscribe_in(&deny_input, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.add_rule(false, window, cx);
                }
            }),
            cx.subscribe_in(&instruction_warn_kb, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.save_instruction_warn_kb(window, cx);
                }
            }),
        ];
        let mcp_watch = mcp::watch(&model, cx);
        let gateway_watch = gateway::watch(&model, cx);
        let community_watch = model.read(cx).core.community.as_ref().map(|center| center.subscribe());
        let community_watch = community_watch.map(|mut changes| {
            cx.spawn(async move |this, cx| {
                while changes.changed().await.is_ok() {
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            })
        });
        let sync_watch = account::watch(&model, cx);
        let initial_account_url = model.read(cx).core.sync.custom_server_url();
        let mut view = Self {
            balance: balance::BalancePanel::new(model.clone(), cx),
            protocol_panel: protocol::ProtocolPanel::new(model.clone()),
            model,
            tab: SettingsTab::Models,
            panel: ComputerPanel::default(),
            keys: HashMap::new(),
            model_inputs: HashMap::new(),
            probes: HashMap::new(),
            probe_gen: HashMap::new(),
            detected_keys: Vec::new(),
            allow_input,
            deny_input,
            writable,
            instructions,
            global_preferences,
            instruction_warn_kb,
            proxy,
            storage: Default::default(),
            pricing: pricing::PricingPanel::new(window, cx),
            skills: skills::SkillsPanel::new(window, cx),
            community: Default::default(),
            mcp: Default::default(),
            gateway: gateway::GatewayPanel::new(&config.gateway, window, cx),
            netmon: None,
            account: account::AccountPanel::new(initial_account_url.as_deref(), window, cx),
            _sync_watch: sync_watch,
            _mcp_watch: mcp_watch,
            _gateway_watch: gateway_watch,
            _community_watch: community_watch,
            _subs: subs,
        };
        view.refresh_detected_keys(cx);
        view
    }

    fn refresh_detected_keys(&mut self, cx: &mut Context<Self>) {
        let config = self.model.read(cx).core.config.clone();
        cx.spawn(async move |this, cx| {
            let found = cx.background_executor().spawn(async move { config.detected_preset_keys() }).await;
            let _ = this.update(cx, |this, cx| {
                this.detected_keys = found;
                cx.notify();
            });
        })
        .detach();
    }

    fn add_detected_preset(&mut self, preset: ProviderPreset, window: &mut Window, cx: &mut Context<Self>) {
        let entry = preset_entry(&preset);
        let id = preset.id.to_string();
        let name = preset.name;
        let saved_id = id.clone();
        self.edit(window, cx, move |c| {
            c.providers.entry(saved_id).or_insert(entry);
        });
        fetch_provider_models(&self.model, &id, window, cx);
        self.detected_keys.retain(|p| p.id != preset.id);
        kit::ok(window, cx, ::djg_l10n::t!("已添加 {name}"; name: name));
        cx.notify();
    }

    /// 保存 `AGENTS.md` 过大提醒阈值（单位 KB；0 表示关闭提醒）。
    fn save_instruction_warn_kb(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.instruction_warn_kb.read(cx).value().trim().to_string();
        let Ok(kb) = raw.parse::<u64>() else {
            kit::warn(window, cx, ::djg_l10n::t!("请输入 0 或正整数（单位 KB）"));
            return;
        };
        if kb > 1_048_576 {
            kit::warn(window, cx, ::djg_l10n::t!("阈值过大，请输入不超过 1048576 KB 的数值"));
            return;
        }
        self.edit(window, cx, move |c| c.agent.instruction_warn_kb = kb);
        self.model.update(cx, |m, _| m.reset_instruction_warnings());
        kit::ok(window, cx, ::djg_l10n::t!("已保存"));
    }

    /// 翻到某一页（菜单里的「关于」、欢迎页的「使用其他服务商」都从这里进来）。
    pub fn select(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.tab = tab;
            // 项目清单每次进 MCP 页重新取：期间可能新开了项目
            self.mcp.projects = None;
            // 每次重新进入技能页也重新扫描，及时反映外部工具的目录变化
            if tab == SettingsTab::Skills {
                self.skills.overview = None;
            }

            cx.notify();
        }
    }

    fn edit(&self, window: &mut Window, cx: &mut Context<Self>, f: impl FnOnce(&mut Config)) {
        update_config(&self.model, window, cx, f);
    }

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.model.read(cx).providers().iter().map(|p| p.id.clone()).collect();
        for id in ids {
            if let Entry::Vacant(slot) = self.keys.entry(id.clone()) {
                let input =
                    cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(::djg_l10n::t!("粘贴 API Key")));
                let sub_id = id.clone();
                cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.save_key(&sub_id, window, cx);
                    }
                })
                .detach();
                slot.insert(input);
            }
            if let Entry::Vacant(slot) = self.model_inputs.entry(id.clone()) {
                let input = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("手动添加模型 ID")));
                let sub_id = id.clone();
                cx.subscribe_in(&input, window, move |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.add_model(&sub_id, window, cx);
                    }
                })
                .detach();
                slot.insert(input);
            }
        }
    }

    // ---- 动作 --------------------------------------------------------------------------------

    fn save_key(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.keys.get(id).cloned() else { return };
        let key = input.read(cx).value().trim().to_string();
        if key.is_empty() {
            kit::warn(window, cx, ::djg_l10n::t!("先粘贴密钥"));
            return;
        }
        match self.model.read(cx).core.config.credentials().set(id, &key) {
            Ok(()) => {
                self.bump_probe_gen(id);
                self.probes.remove(id);
                input.update(cx, |i, cx| i.set_value("", window, cx));
                self.model.update(cx, |m, cx| m.config_changed(cx));
                kit::ok(window, cx, ::djg_l10n::t!("密钥已保存"));
            }
            Err(e) => kit::fail(window, cx, ::djg_l10n::t!("保存密钥失败：{e}"; e: e)),
        }
    }

    fn remove_key(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.model.read(cx).core.config.credentials().remove(id) {
            Ok(()) => {
                self.bump_probe_gen(id);
                self.probes.remove(id);
                self.model.update(cx, |m, cx| m.config_changed(cx));
                kit::ok(window, cx, ::djg_l10n::t!("已移除保存的密钥"));
            }
            Err(e) => kit::fail(window, cx, ::djg_l10n::t!("移除失败：{e}"; e: e)),
        }
    }

    /// 连一下服务商的 `/models`；`merge` 为真时把拿到的模型并进配置。
    fn probe(&mut self, id: &str, merge: bool, window: &mut Window, cx: &mut Context<Self>) {
        let ticket = self.bump_probe_gen(id);
        let future = match probe_models(&self.model, id, cx) {
            Ok(f) => f,
            Err(e) => {
                self.probes.insert(id.to_string(), Probe::Failed(e));
                cx.notify();
                return;
            }
        };
        self.probes.insert(id.to_string(), Probe::Running);
        cx.notify();
        let id = id.to_string();
        cx.spawn_in(window, async move |this, cx| {
            let result = future.await;
            let _ = this.update_in(cx, |this, window, cx| {
                // 校验代次且服务商仍存在，避免旧探测覆盖新配置状态或把过期模型并入配置。
                if this.probe_gen.get(&id).copied() != Some(ticket) || this.model.read(cx).provider(&id).is_none() {
                    return;
                }
                match result {
                    Ok(models) => {
                        let count = models.len();
                        if merge {
                            merge_models(&this.model, &id, models, window, cx);
                        }
                        let text = if merge {
                            ::djg_l10n::t!("连接正常，服务商共有 {count} 个模型，已并入列表"; count: count)
                        } else {
                            ::djg_l10n::t!("连接正常，服务商共有 {count} 个模型"; count: count)
                        };
                        this.probes.insert(id, Probe::Ok(text));
                    }
                    Err(e) => {
                        this.probes.insert(id, Probe::Failed(e));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn bump_probe_gen(&mut self, id: &str) -> u64 {
        let entry = self.probe_gen.entry(id.to_string()).or_insert(0);
        *entry += 1;
        *entry
    }

    fn test_model(&mut self, model: ModelRef, window: &mut Window, cx: &mut Context<Self>) {
        let harness = self.model.read(cx).core.harness.clone();
        let provider = model.provider.clone();
        let label = model.model.clone();
        let ticket = self.bump_probe_gen(&provider);
        self.probes.insert(provider.clone(), Probe::Running);
        cx.notify();
        let (send, result) = tokio::sync::oneshot::channel();
        let request_harness = harness.clone();
        harness.spawn(async move {
            let _ = send.send(request_harness.test_model(&model).await);
        });
        cx.spawn_in(window, async move |view, cx| {
            let probe = match result.await {
                Ok(Ok(())) => Probe::Ok(::djg_l10n::t!("模型 {label} 已成功回复。"; label: label)),
                Ok(Err(e)) => Probe::Failed(e.to_string()),
                Err(e) => Probe::Failed(e.to_string()),
            };
            let _ = view.update_in(cx, |this, _, cx| {
                if this.probe_gen.get(&provider).copied() != Some(ticket)
                    || this.model.read(cx).provider(&provider).is_none()
                {
                    return;
                }
                this.probes.insert(provider, probe);
                cx.notify();
            });
        })
        .detach();
    }

    fn add_model(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.model_inputs.get(id).cloned() else { return };
        let name = input.read(cx).value().trim().to_string();
        if name.is_empty() {
            return;
        }
        input.update(cx, |i, cx| i.set_value("", window, cx));
        // 看图、思考、上下文与输出上限，凭名字猜；猜得不对可以在模型标签上改
        merge_models(&self.model, id, vec![guess_model_info(&name)], window, cx);
    }

    /// 改某个模型的元数据（看图、思考的开关）。
    fn patch_model(
        &mut self,
        id: &str,
        model_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut ModelInfo),
    ) {
        let (id, model_id) = (id.to_string(), model_id.to_string());
        let mut models = self.model.read(cx).core.config.effective_entry(&id).map(|e| e.models).unwrap_or_default();
        if let Some(m) = models.iter_mut().find(|m| m.id == model_id) {
            f(m);
        }
        self.edit(window, cx, move |c| {
            c.providers.entry(id).or_default().models = models;
        });
    }

    /// 切换一个模型「支持图片」的标记：电脑操作的截图只会发给标了的模型。
    fn toggle_images(&mut self, id: &str, model_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.patch_model(id, model_id, window, cx, |m| m.images = !m.images);
    }

    /// 切换一个模型「支持工具调用」的标记：标成不支持的，不会向它发送工具定义，任务路由也不会把要用工具的任务安排给它。
    fn toggle_tools(&mut self, id: &str, model_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.patch_model(id, model_id, window, cx, |m| m.tools = !m.tools);
    }

    /// 切换一个模型「支持思考」的标记：Anthropic、OpenAI Responses 与 Gemini 只有标了的模型才会带思考参数。
    fn toggle_reasoning(&mut self, id: &str, model_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.patch_model(id, model_id, window, cx, |m| m.reasoning = !m.reasoning);
    }

    /// 点开一个模型的上下文窗口与最大输出。
    fn limits_dialog(&mut self, id: &str, model_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let info = self
            .model
            .read(cx)
            .core
            .config
            .effective_entry(id)
            .and_then(|entry| entry.models.into_iter().find(|m| m.id == model_id));
        if let Some(info) = info {
            model_limits_dialog(self.model.clone(), id, info, window, cx);
        }
    }

    fn remove_model(&mut self, id: &str, model_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (id, model_id) = (id.to_string(), model_id.to_string());
        let existing = self.model.read(cx).core.config.effective_entry(&id).map(|e| e.models).unwrap_or_default();
        let kept: Vec<ModelInfo> = existing.into_iter().filter(|m| m.id != model_id).collect();
        self.edit(window, cx, move |c| {
            c.providers.entry(id).or_default().models = kept;
        });
    }

    fn add_rule(&mut self, allow: bool, window: &mut Window, cx: &mut Context<Self>) {
        let input = if allow { self.allow_input.clone() } else { self.deny_input.clone() };
        let rule = input.read(cx).value().trim().to_string();
        if rule.is_empty() {
            return;
        }
        if !["bash:", "edit:", "fetch:", "computer:"].iter().any(|p| rule.starts_with(p)) {
            kit::warn(window, cx, ::djg_l10n::t!("规则要以 bash:、edit:、fetch: 或 computer: 开头"));
            return;
        }
        input.update(cx, |i, cx| i.set_value("", window, cx));
        self.edit(window, cx, move |c| {
            let list = if allow { &mut c.permissions.allow } else { &mut c.permissions.deny };
            if !list.contains(&rule) {
                list.push(rule);
            }
        });
    }

    fn remove_rule(&mut self, allow: bool, rule: String, window: &mut Window, cx: &mut Context<Self>) {
        self.edit(window, cx, move |c| {
            let list = if allow { &mut c.permissions.allow } else { &mut c.permissions.deny };
            list.retain(|r| *r != rule);
        });
    }

    // ---- 各页 --------------------------------------------------------------------------------

    fn provider_card(&self, p: &ProviderConfig, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let model = self.model.clone();
        let source = self.model.read(cx).core.config.key_source(&p.id);
        let local = is_local(p);
        let key_tag = match (&source, local) {
            (KeySource::Stored, _) => tag(Tone::Good, ::djg_l10n::t!("已保存密钥"), cx),
            (KeySource::Env(var), _) => tag(Tone::Info, ::djg_l10n::t!("来自环境变量 {var}"; var: var), cx),
            (KeySource::None, true) => tag(Tone::Quiet, ::djg_l10n::t!("本地服务，无需密钥"), cx),
            (KeySource::None, false) => tag(Tone::Warn, ::djg_l10n::t!("未配置密钥"), cx),
        };
        let probe_line = self.probes.get(&p.id).map(|probe| match probe {
            Probe::Running => h_flex().gap_2().child(note(::djg_l10n::t!("正在连接…"), cx)).into_any_element(),
            Probe::Ok(text) => h_flex()
                .gap_2()
                .child(tag(Tone::Good, ::djg_l10n::t!("成功"), cx))
                .child(note(text.clone(), cx))
                .into_any_element(),
            Probe::Failed(text) => h_flex()
                .gap_2()
                .items_start()
                .child(tag(Tone::Bad, ::djg_l10n::t!("失败"), cx))
                .child(div().flex_1().min_w_0().text_xs().text_color(theme.danger).child(text.clone()))
                .into_any_element(),
        });
        let running = matches!(self.probes.get(&p.id), Some(Probe::Running));
        let id = p.id.clone();
        let website = self.model.read(cx).core.config.provider_website(&p.id);
        let website_for_btn = website.clone();
        let website_for_edit = website.clone();
        let name_for_web = p.name.clone();

        card(cx)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_base().font_semibold().child(p.name.clone()))
                    .child(key_tag)
                    .child(self.protocol_panel.protocol_button(&p.protocol, &id, &this, cx))
                    .child(div().flex_1())
                    .when_some(website_for_btn, |row, url| {
                        let tip = SharedString::from(url.clone());
                        row.child(
                            Button::new(SharedString::from(format!("open-site-{id}")))
                                .small()
                                .outline()
                                .icon(IconName::ExternalLink)
                                .label(::djg_l10n::t!("官网"))
                                .tooltip(tip)
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                    })
                    .child({
                        let (this, id) = (this.clone(), id.clone());
                        Button::new(SharedString::from(format!("test-{id}")))
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("测试连接"))
                            .disabled(running)
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| this.probe(&id, false, window, cx))
                            })
                    })
                    .child({
                        let (this, id) = (this.clone(), id.clone());
                        Button::new(SharedString::from(format!("fetch-{id}")))
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("获取模型"))
                            .disabled(running)
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| this.probe(&id, true, window, cx))
                            })
                    })
                    .child(self.balance.button(&id, &this))
                    .when_some(p.models.first().map(|model| ModelRef::new(id.clone(), model.id.clone())), |row, test| {
                        let this = this.clone();
                        row.child(Button::new(SharedString::from(format!("test-model-{id}"))).small().outline()
                            .label(::djg_l10n::t!("试聊"))
                            .disabled(running)
                            .on_click(move |_, window, cx| {
                                let (this, test) = (this.clone(), test.clone());
                                kit::confirm(window, cx,
                                    ::djg_l10n::t!("发送一条试聊消息？"),
                                    ::djg_l10n::t!("会向模型 {} 发一条固定短消息。服务商可能计费。", test.model),
                                    ::djg_l10n::t!("发送"), false,
                                    move |window, cx| this.update(cx, |view, cx| view.test_model(test.clone(), window, cx)));
                            }))
                    })
                    .child({
                        let (view, model, id, name) = (this.clone(), model.clone(), id.clone(), p.name.clone());
                        Button::new(SharedString::from(format!("drop-{id}")))
                            .small()
                            .ghost()
                            .icon(IconName::Trash)
                            .tooltip(::djg_l10n::t!("删除这个服务商"))
                            .on_click(move |_, window, cx| {
                                let (view, model, id) = (view.clone(), model.clone(), id.clone());
                                kit::confirm(
                                    window,
                                    cx,
                                    ::djg_l10n::t!("删除服务商？"),
                                    ::djg_l10n::t!("「{name}」的配置与保存的密钥会被删除。已有会话里用到它的模型不会再可用。"; name: name),
                                    ::djg_l10n::t!("删除"),
                                    true,
                                    move |window, cx| {
                                        let id = id.clone();
                                        if let Err(e) = model.read(cx).core.config.remove_provider_credentials(&id) {
                                            kit::fail(window, cx, ::djg_l10n::t!("移除失败：{e}"; e: e));
                                            return;
                                        }
                                        let invalid_id = id.clone();
                                        view.update(cx, |this, _| {
                                            this.bump_probe_gen(&invalid_id);
                                            this.probes.remove(&invalid_id);
                                        });
                                        update_config(&model, window, cx, move |c| {
                                            c.providers.shift_remove(&id);
                                        });
                                    },
                                );
                            })
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::Globe).size_3p5().text_color(theme.muted_foreground))
                    .child(mono(p.base_url.clone(), cx).text_xs().text_color(theme.muted_foreground))
                    .child(div().flex_1())
                    .child(self.protocol_panel.detect_button(&id, &this))
                    .child({
                        let (model, id, name) = (model.clone(), id.clone(), name_for_web);
                        match website_for_edit {
                            Some(cur_url) => Button::new(SharedString::from(format!("edit-site-{id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Pencil)
                                .tooltip(::djg_l10n::t!("修改官网地址（当前：{url}）"; url: cur_url))
                                .on_click(move |_, window, cx| {
                                    provider_website_dialog(model.clone(), &id, &name, window, cx)
                                }),
                            None => Button::new(SharedString::from(format!("set-site-{id}")))
                                .ghost()
                                .xsmall()
                                .icon(IconName::ExternalLink)
                                .label(::djg_l10n::t!("设置官网"))
                                .tooltip(::djg_l10n::t!("设置服务商官网地址，方便一键打开"))
                                .on_click(move |_, window, cx| {
                                    provider_website_dialog(model.clone(), &id, &name, window, cx)
                                }),
                        }
                    }),
            )
            .child(match self.keys.get(&p.id) {
                Some(input) => h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(input)))
                    .child({
                        let (this, id) = (this.clone(), id.clone());
                        Button::new(SharedString::from(format!("save-key-{id}")))
                            .primary()
                            .label(::djg_l10n::t!("保存密钥"))
                            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.save_key(&id, window, cx)))
                    })
                    .when(source == KeySource::Stored, |row| {
                        let (this, id) = (this.clone(), id.clone());
                        row.child(
                            Button::new(SharedString::from(format!("rm-key-{id}"))).outline().label(::djg_l10n::t!("移除")).on_click(
                                move |_, window, cx| this.update(cx, |this, cx| this.remove_key(&id, window, cx)),
                            ),
                        )
                    })
                    .into_any_element(),
                None => div().into_any_element(),
            })
            .children(probe_line)
            .children(self.protocol_panel.render_status(&p.id, cx))
            .children(self.balance.render_status(&p.id, &this, cx))
            .child(self.model_chips(p, cx))
            .into_any_element()
    }

    fn model_chips(&self, p: &ProviderConfig, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let id = p.id.clone();
        // 聊天补全协议的思考参数由服务商预设决定，不看模型上的标记
        let thinks_by_flag = p.protocol != PROTOCOL_OPENAI_CHAT;
        v_flex()
            .gap_2()
            .child(div().text_sm().font_medium().child(::djg_l10n::t!("模型（{}）", p.models.len())))
            .child(h_flex().flex_wrap().gap_1p5().children(p.models.iter().map(|info| {
                let (this, id, mid) = (this.clone(), id.clone(), info.id.clone());
                let limits = limits_text(info);
                let sees = info.images;
                let thinks = info.reasoning;
                let tools = info.tools;
                let chip_label = SharedString::from(format!("{} · {}", info.display_name(), limits));
                let chip_tip = SharedString::from(if info.display_name() == info.id {
                    chip_label.to_string()
                } else {
                    format!("{} ({}) · {}", info.display_name(), info.id, limits)
                });
                h_flex()
                    .max_w_full()
                    .gap_1()
                    .items_center()
                    .pl_2p5()
                    .pr_1()
                    .py_0p5()
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border)
                    .text_xs()
                    .child(
                        div()
                            .id(SharedString::from(format!("chip-label-{id}-{mid}")))
                            .min_w_0()
                            .truncate()
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(chip_tip.clone()).build(window, cx)
                            })
                            .child(chip_label),
                    )
                    .child(
                        Button::new(SharedString::from(format!("limits-{id}-{mid}")))
                            .flex_shrink_0()
                            .ghost()
                            .xsmall()
                            .icon(IconName::Pencil)
                            .tooltip(::djg_l10n::t!("上下文窗口与最大输出：点开修改"))
                            .on_click({
                                let (this, id, mid) = (this.clone(), id.clone(), mid.clone());
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.limits_dialog(&id, &mid, window, cx))
                                }
                            }),
                    )
                    .when(thinks_by_flag, |chip| {
                        let (this, id, mid) = (this.clone(), id.clone(), mid.clone());
                        chip.child(
                            Button::new(SharedString::from(format!("think-model-{id}-{mid}")))
                                .ghost()
                                .xsmall()
                                .icon(Icon::new(IconName::Brain).text_color(if thinks {
                                    theme.primary
                                } else {
                                    theme.muted_foreground.opacity(0.6)
                                }))
                                .tooltip(if thinks {
                                    ::djg_l10n::t!("支持思考：会按「思考强度」带上思考参数（点一下关闭）")
                                } else {
                                    ::djg_l10n::t!("不支持思考：不带思考参数（模型确实能思考时，点一下打开）")
                                })
                                .on_click(move |_, window, cx| {
                                    this.update(cx, |this, cx| this.toggle_reasoning(&id, &mid, window, cx))
                                }),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("tools-model-{id}-{mid}")))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::Wrench).text_color(if tools {
                                theme.primary
                            } else {
                                theme.muted_foreground.opacity(0.6)
                            }))
                            .tooltip(if tools {
                                ::djg_l10n::t!("支持工具调用：任务路由会把要用工具的任务安排给它（点一下关闭）")
                            } else {
                                ::djg_l10n::t!("不支持工具调用：不会向它发送工具定义，任务路由也不会把要用工具的任务安排给它（模型确实能用工具时，点一下打开）")
                            })
                            .on_click({
                                let (this, id, mid) = (this.clone(), id.clone(), mid.clone());
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.toggle_tools(&id, &mid, window, cx))
                                }
                            }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("img-model-{id}-{mid}")))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(if sees { IconName::Eye } else { IconName::EyeOff }).text_color(if sees {
                                theme.primary
                            } else {
                                theme.muted_foreground.opacity(0.6)
                            }))
                            .tooltip(if sees {
                                ::djg_l10n::t!("支持图片输入：电脑操作会把截图发给它（点一下关闭）")
                            } else {
                                ::djg_l10n::t!("不支持图片输入：电脑操作只给它界面文字（模型确实能看图时，点一下打开）")
                            })
                            .on_click({
                                let (this, id, mid) = (this.clone(), id.clone(), mid.clone());
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.toggle_images(&id, &mid, window, cx))
                                }
                            }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("rm-model-{id}-{mid}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip(::djg_l10n::t!("从列表移除"))
                            .on_click({
                                let mid = mid.clone();
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.remove_model(&id, &mid, window, cx))
                                }
                            }),
                    )
            })))
            .child(match self.model_inputs.get(&p.id) {
                Some(input) => h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(input)))
                    .child({
                        let (this, id) = (this.clone(), p.id.clone());
                        Button::new(SharedString::from(format!("add-model-{id}")))
                            .outline()
                            .label(::djg_l10n::t!("添加"))
                            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.add_model(&id, window, cx)))
                    })
                    .into_any_element(),
                None => div().into_any_element(),
            })
            .into_any_element()
    }

    fn models_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.clone();
        let providers = self.model.read(cx).providers().to_vec();
        let cards: Vec<AnyElement> = providers.iter().map(|p| self.provider_card(p, cx)).collect();
        // 密钥文件有问题时不能让界面显示成「未配置」：原件保留着，用户该修复或删掉它，而不是重新填一遍。
        let credential_warning = match self.model.read(cx).core.config.credentials().status() {
            CredentialStatus::Ready => None,
            CredentialStatus::Corrupt => Some(::djg_l10n::t!(
                "密钥文件无法解析，已原样保留，新的密钥暂时无法保存。修复或移走 credentials.json 后重启应用即可。"
            )),
            CredentialStatus::Unreadable(_) => Some(::djg_l10n::t!(
                "密钥文件读不了（权限或被占用），已保留原件，新的密钥暂时无法保存。解决后重启应用即可。"
            )),
        };
        let detected_cards: Vec<AnyElement> = {
            let this = cx.entity();
            let configured = self.model.read(cx).providers();
            self.detected_keys
                .iter()
                .filter(|preset| !configured.iter().any(|p| p.id == preset.id))
                .cloned()
                .enumerate()
                .map(|(ix, preset)| {
                    let this = this.clone();
                    let name = preset.name;
                    let env = preset.api_key_env;
                    card(cx)
                        .child(setting_row(
                            ::djg_l10n::t!("检测到 {env}"; env: env),
                            ::djg_l10n::t!(
                                "应用不会自动读取或启用它。如需使用 {name}，请点击右侧按钮添加。";
                                name: name
                            ),
                            Button::new(("use-detected-preset", ix))
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("添加 {name}"; name: name))
                                .on_click(move |_, window, cx| {
                                    let preset = preset.clone();
                                    this.update(cx, |this, cx| this.add_detected_preset(preset, window, cx));
                                }),
                            cx,
                        ))
                        .into_any_element()
                })
                .collect()
        };
        let routing_summary = crate::routing_manager::summary(self.model.read(cx));
        let routing_model = self.model.clone();
        let import_tools_card = {
            let scan_model = model.clone();
            let file_model = model.clone();
            card(cx).child(setting_row(
                ::djg_l10n::t!("从其他工具导入 API"),
                ::djg_l10n::t!(
                    "自动检测 Codex、Claude Code、OpenCode、Gemini CLI 的配置文件与相关环境变量，也可手动选择配置文件。"
                ),
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("scan-tool-imports")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("检测并导入…"))
                            .on_click(move |_, window, cx| {
                                crate::import_tools::open_scan_dialog(scan_model.clone(), window, cx)
                            }),
                    )
                    .child(
                        Button::new("pick-tool-import-file")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("选择配置文件…"))
                            .on_click(move |_, window, cx| {
                                crate::import_tools::pick_file_dialog(file_model.clone(), window, cx)
                            }),
                    ),
                cx,
            ))
        };
        v_flex()
            .gap_4()
            .children(credential_warning.map(|text| hint(text, cx)))
            .child(section(
                ::djg_l10n::t!("模型服务"),
                ::djg_l10n::t!("密钥只保存在本机，请求直接发给对应服务商。"),
                Button::new("add-provider")
                    .primary()
                    .small()
                    .icon(IconName::Plus)
                    .label(::djg_l10n::t!("添加服务商"))
                    .on_click(move |_, window, cx| add_provider_dialog(model.clone(), window, cx)),
                cx,
            ))
            .child(import_tools_card)
            .children(detected_cards)
            .when(cards.is_empty(), |col| {
                col.child(card(cx).child(hint(
                    ::djg_l10n::t!("还没有添加模型服务。点击右上角「添加服务商」配置云端 API 或本地模型。"),
                    cx,
                )))
            })
            .children(cards)
            .child(card(cx).child(setting_row(
                ::djg_l10n::t!("任务路由"),
                ::djg_l10n::t!(
                    "给输入框里的一条消息标上任务类型（规划、代码修改、审查、总结），就按你定的规则选模型；默认关闭，也不会自己猜任务类型。{summary}";
                    summary: routing_summary
                ),
                Button::new("manage-routing").small().outline().label(::djg_l10n::t!("设置规则…")).on_click(
                    move |_, window, cx| crate::routing_manager::open(routing_model.clone(), window, cx),
                ),
                cx,
            )))
            .into_any_element()
    }

    fn general_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.clone();
        let this = cx.entity();
        let (config, providers, global_dir) = {
            let m = self.model.read(cx);
            (m.core.config.get(), m.providers().to_vec(), m.global_dir())
        };
        let appearance = Appearance::parse(&config.ui.theme);
        let default_model = match (&config.defaults.provider, &config.defaults.model) {
            (Some(p), Some(m)) => Some(ModelRef::new(p.clone(), m.clone())),
            _ => None,
        };

        let model_label = default_model
            .as_ref()
            .map(|d| {
                providers
                    .iter()
                    .find(|p| p.id == d.provider)
                    .and_then(|p| p.model(&d.model))
                    .map(|i| i.display_name().to_string())
                    .unwrap_or_else(|| d.model.clone())
            })
            .unwrap_or_else(|| ::djg_l10n::t!("自动选择").to_string());

        // 语言：跟随系统，或者十种语言里的一种
        let lang_pick = {
            let detected = djg_l10n::LANGUAGES[djg_l10n::released_setting(None)];
            let choices: Vec<(&'static str, String)> = std::iter::once((
                djg_l10n::AUTO,
                ::djg_l10n::t!("跟随系统（{name}）"; name: detected.name).to_string(),
            ))
            .chain(
                djg_l10n::LANGUAGES
                    .iter()
                    .filter(|language| djg_l10n::released_languages().iter().any(|code| code == language.code))
                    .map(|l| (l.code, l.name.to_string())),
            )
            .collect();
            let current = config.ui.locale.clone();
            let label = choices.iter().find(|(code, _)| *code == current).or(choices.first()).map(|(_, n)| n.clone());
            let picked = current.clone();
            let model = model.clone();
            Button::new("locale-pick")
                .small()
                .outline()
                .label(label.unwrap_or_default())
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.min_w(px(220.));
                    for (code, name) in &choices {
                        let (click_model, code) = (model.clone(), *code);
                        menu = menu.item(PopupMenuItem::new(name.clone()).checked(code == picked).on_click(
                            move |_, window, cx| {
                                update_config(&click_model, window, cx, move |c| c.ui.locale = code.to_string());
                            },
                        ));
                    }
                    menu
                })
        };

        // 新对话的默认模型：和对话里选模型是同一个带搜索的选择器，多一项「自动选择」
        let model_pick = {
            let model_tip = model_label.clone();
            let trigger = Button::new("default-model")
                .small()
                .outline()
                .label(model_label)
                .tooltip(model_tip)
                .dropdown_caret(true);
            let on_pick = {
                let model = model.clone();
                move |choice: Option<ModelRef>, window: &mut Window, cx: &mut App| {
                    update_config(&model, window, cx, move |c| {
                        c.defaults.provider = choice.as_ref().map(|c| c.provider.clone());
                        c.defaults.model = choice.map(|c| c.model);
                    });
                    model.update(cx, |m, cx| m.apply_defaults(cx));
                }
            };
            ModelPicker::new("default-model-picker", &model, trigger, default_model.clone(), on_pick)
                .with_auto()
                .anchor(Anchor::TopRight)
        };

        let enum_pick = |id: &'static str, label: &'static str, items: Vec<PickItem>| {
            let items = std::rc::Rc::new(items);
            Button::new(id).small().outline().label(label).dropdown_caret(true).dropdown_menu(move |menu, _, _| {
                let mut menu = menu.min_w(px(180.));
                for (ix, (text, checked, _)) in items.iter().enumerate() {
                    let items = items.clone();
                    menu = menu.item(
                        PopupMenuItem::new(text.clone())
                            .checked(*checked)
                            .on_click(move |_, window, cx| (items[ix].2)(window, cx)),
                    );
                }
                menu
            })
        };

        let mode_pick = enum_pick(
            "default-mode",
            config.defaults.permission_mode.label(),
            PermissionMode::ALL
                .iter()
                .map(|mode| {
                    let (model, mode) = (model.clone(), *mode);
                    let f: PickAction = Box::new(move |window, cx| {
                        update_config(&model, window, cx, move |c| c.defaults.permission_mode = mode);
                        model.update(cx, |m, cx| m.apply_defaults(cx));
                    });
                    (mode.label().to_string(), mode == config.defaults.permission_mode, f)
                })
                .collect(),
        );
        let sandbox_pick = enum_pick(
            "default-sandbox",
            config.defaults.sandbox_mode.label(),
            SandboxMode::ALL
                .iter()
                .map(|mode| {
                    let (model, mode) = (model.clone(), *mode);
                    let f: PickAction = Box::new(move |window, cx| {
                        update_config(&model, window, cx, move |c| c.defaults.sandbox_mode = mode);
                        model.update(cx, |m, cx| m.apply_defaults(cx));
                    });
                    (mode.label().to_string(), mode == config.defaults.sandbox_mode, f)
                })
                .collect(),
        );
        let tool_mode_pick = enum_pick(
            "default-tool-mode",
            config.defaults.tool_mode.label(),
            djg_core::ToolMode::ALL
                .iter()
                .map(|mode| {
                    let (model, mode) = (model.clone(), *mode);
                    let f: PickAction = Box::new(move |window, cx| {
                        update_config(&model, window, cx, move |c| c.defaults.tool_mode = mode);
                        model.update(cx, |m, cx| m.apply_defaults(cx));
                    });
                    (mode.label().to_string(), mode == config.defaults.tool_mode, f)
                })
                .collect(),
        );
        let effort_pick = enum_pick(
            "default-effort",
            config.defaults.reasoning_effort.short_label(),
            ReasoningEffort::ALL
                .iter()
                .map(|effort| {
                    let (model, effort) = (model.clone(), *effort);
                    let f: PickAction = Box::new(move |window, cx| {
                        update_config(&model, window, cx, move |c| c.defaults.reasoning_effort = effort);
                        model.update(cx, |m, cx| m.apply_defaults(cx));
                    });
                    (effort.short_label().to_string(), effort == config.defaults.reasoning_effort, f)
                })
                .collect(),
        );

        let app_mode = model.read(cx).app_mode();
        let is_work = app_mode.is_work();
        v_flex()
            .gap_4()
            .child(section(::djg_l10n::t!("通用"), "", div(), cx))
            .child(
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("使用模式"),
                        ::djg_l10n::t!("随时切换，对话、文件与配置完全互通。"),
                        Segmented::new(
                            "app-mode",
                            AppMode::ALL.map(|m| m.label()),
                            AppMode::ALL.iter().position(|m| *m == app_mode).unwrap_or(1),
                        )
                        .compact()
                        .on_select({
                            let model = model.clone();
                            move |ix, window, cx| {
                                let next = AppMode::ALL[*ix];
                                if let Err(e) = model.update(cx, |m, cx| m.set_app_mode(next, false, cx)) {
                                    kit::fail(window, cx, e);
                                }
                            }
                        }),
                        cx,
                    ))
                    .child(hint(app_mode.description(), cx)),
            )
            .child(card(cx).child(setting_row(::djg_l10n::t!("语言"), ::djg_l10n::t!("界面、提示和报错用的语言。改完立刻生效；选了某一种就不再跟随系统。"), lang_pick, cx)))
            .child(
                card(cx).child(setting_row(
                    ::djg_l10n::t!("外观"),
                    "",
                    Segmented::new(
                        "appearance",
                        Appearance::ALL.map(|a| a.label()),
                        Appearance::ALL.iter().position(|a| *a == appearance).unwrap_or(0),
                    )
                    .compact()
                    .on_select({
                        let model = model.clone();
                        move |ix, window, cx| {
                            let next = Appearance::ALL[*ix];
                            update_config(&model, window, cx, move |c| c.ui.theme = next.as_str().to_string());
                            theme::apply(next, Some(window), cx);
                        }
                    }),
                    cx,
                )),
            )
            .child(
                card(cx).child(setting_row(
                    ::djg_l10n::t!("防止电脑休眠"),
                    ::djg_l10n::t!(
                        "应用运行期间保持电脑不自动休眠，确保 /sleep 延迟执行、长任务和定时任务不被系统休眠打断（屏幕仍可正常息屏）。"
                    ),
                    Switch::new("prevent-sleep").checked(config.ui.prevent_sleep).on_change({
                        let model = model.clone();
                        move |&on, window, cx| {
                            update_config(&model, window, cx, move |c| c.ui.prevent_sleep = on);
                        }
                    }),
                    cx,
                )),
            )
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("新对话的默认设置")))
                    .child(setting_row(::djg_l10n::t!("模型"), ::djg_l10n::t!("新对话开始时选中的模型"), model_pick, cx))
                    .child(setting_row(::djg_l10n::t!("权限模式"), "", mode_pick, cx))
                    .when(!is_work, |card| card.child(setting_row(::djg_l10n::t!("命令沙箱"), "", sandbox_pick, cx)))
                    .child(setting_row(
                        ::djg_l10n::t!("工具模式"),
                        ::djg_l10n::t!("按需精简工具与系统提示，减少静态 Token 消耗并提升专注度"),
                        tool_mode_pick,
                        cx,
                    ))
                    .child(setting_row(::djg_l10n::t!("思考强度"), "", effort_pick, cx)),
            )
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("全局任务")))
                    .child(hint(
                        ::djg_l10n::t!("新对话里选「不选择项目」时，Agent 在这个文件夹里工作，适合不属于某个项目的杂事。换了文件夹以后，已有的全局任务仍留在原来的文件夹里。"),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                mono(kit::tilde(&global_dir), cx)
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .px_2p5()
                                    .py_1p5()
                                    .rounded(px(8.))
                                    .bg(cx.theme().muted.opacity(0.5)),
                            )
                            .child({
                                let model = model.clone();
                                Button::new("global-dir-pick")
                                    .outline()
                                    .label(::djg_l10n::t!("更改…"))
                                    .on_click(move |_, _, cx| pick_global_dir(model.clone(), cx))
                            })
                            .child({
                                let model = model.clone();
                                Button::new("global-dir-reset")
                                    .outline()
                                    .label(::djg_l10n::t!("恢复默认"))
                                    .disabled(config.workspace.default_dir.is_none())
                                    .on_click(move |_, window, cx| {
                                        if let Err(e) = model.update(cx, |m, cx| m.set_global_dir(None, cx)) {
                                            kit::fail(window, cx, e);
                                        }
                                    })
                            })
                            .child({
                                let dir = global_dir.clone();
                                Button::new("global-dir-reveal").outline().label(kit::reveal_label()).on_click(
                                    move |_, window, cx| match std::fs::create_dir_all(&dir) {
                                        Ok(()) => cx.reveal_path(&dir),
                                        Err(e) => kit::fail(window, cx, ::djg_l10n::t!("无法创建文件夹：{e}"; e: e)),
                                    },
                                )
                            }),
                    ),
            )
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("网络代理")))
                    .child(hint(::djg_l10n::t!("访问模型服务时使用。留空则沿用系统环境变量（HTTPS_PROXY 等）。"), cx))
                    .child(h_flex().gap_2().child(div().flex_1().child(Input::new(&self.proxy))).child({
                        let this = this.clone();
                        Button::new("save-proxy").primary().label(::djg_l10n::t!("保存")).on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                let text = this.proxy.read(cx).value().trim().to_string();
                                this.edit(window, cx, move |c| {
                                    c.network.proxy = (!text.is_empty()).then_some(text);
                                });
                                kit::ok(window, cx, ::djg_l10n::t!("已保存"));
                            })
                        })
                    })),
            )
            .when(is_work, |view| {
                let this = this.clone();
                view.child(
                    card(cx)
                        .child(div().text_sm().font_semibold().child(::djg_l10n::t!("个人偏好说明")))
                        .child(hint(
                            ::djg_l10n::t!("追加给 AI 的长期要求，例如常用文风、输出格式、汇报习惯。"),
                            cx,
                        ))
                        .child(Textarea::new(&self.instructions))
                        .child(h_flex().child(
                            Button::new("save-work-instructions")
                                .small()
                                .primary()
                                .label(::djg_l10n::t!("保存"))
                                .on_click(move |_, window, cx| {
                                    this.update(cx, |this, cx| {
                                        let text = this.instructions.read(cx).value().to_string();
                                        this.edit(window, cx, move |c| c.agent.custom_instructions = text);
                                        kit::ok(window, cx, ::djg_l10n::t!("已保存"));
                                    })
                                }),
                        )),
                )
            })
            .when(!is_work, |view| {
                let cfg = self.model.read(cx).core.config.get();
                let net = cfg.network.clone();
                let audit = cfg.audit.clone();
                let this_net = this.clone();
                let this_audit = this.clone();
                let this_bg = this.clone();
                let this_tab = this.clone();
                view.child(card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("透明监控与运行审计")))
                    .child(
                        setting_row(
                            ::djg_l10n::t!("禁止后台自动联网"),
                            ::djg_l10n::t!("开启后跳过启动时的价格库自动刷新和后台自动检查更新；手动检查更新与正常对话不受影响。"),
                            Switch::new("settings-disable-bg-net").checked(net.disable_background_requests).on_click(
                                move |on, window, cx| {
                                    let on = *on;
                                    this_bg.update(cx, |this, cx| {
                                        this.edit(window, cx, move |c| c.network.disable_background_requests = on);
                                    });
                                },
                            ),
                            cx,
                        ),
                    )
                    .child(
                        setting_row(
                            ::djg_l10n::t!("网络访问监控"),
                            ::djg_l10n::t!("默认关闭。开启后记录应用发出的全部网络请求（含模型服务、MCP、网页抓取、更新检查与价格库），仅保存在本机且支持自动清理和内容截断。"),
                            Switch::new("settings-netmon-enabled").checked(net.monitor_enabled).on_click(
                                move |on, window, cx| {
                                    let on = *on;
                                    this_net.update(cx, |this, cx| {
                                        this.edit(window, cx, move |c| c.network.monitor_enabled = on);
                                    });
                                },
                            ),
                            cx,
                        ),
                    )
                    .child(hint(
                        ::djg_l10n::t!(
                            "网络策略：最多 {entries} 条 · 保留 {days} 天 · 上限 {mb} MB · 单条截断 {kb} KB（0 表示不限）";
                            entries: net.monitor_max_entries,
                            days: net.monitor_max_age_days,
                            mb: net.monitor_max_storage_mb,
                            kb: net.monitor_max_body_kb
                        ),
                        cx,
                    ))
                    .child(
                        setting_row(
                            ::djg_l10n::t!("运行操作审计"),
                            ::djg_l10n::t!("默认关闭。开启后记录本机工具调用与结果、权限审批、配置分段变更与系统事件（压缩、路由切换、提醒、轮次结束），仅保存在本机且支持自动清理和内容截断。"),
                            Switch::new("settings-audit-enabled").checked(audit.enabled).on_click(
                                move |on, window, cx| {
                                    let on = *on;
                                    this_audit.update(cx, |this, cx| {
                                        this.edit(window, cx, move |c| c.audit.enabled = on);
                                    });
                                },
                            ),
                            cx,
                        ),
                    )
                    .child(hint(
                        ::djg_l10n::t!(
                            "审计策略：最多 {entries} 条 · 保留 {days} 天 · 上限 {mb} MB · 单条截断 {kb} KB（0 表示不限）";
                            entries: audit.max_entries,
                            days: audit.max_age_days,
                            mb: audit.max_storage_mb,
                            kb: audit.max_body_kb
                        ),
                        cx,
                    ))
                    .child(
                        h_flex().gap_2().child(
                            Button::new("settings-open-netmon")
                                .outline()
                                .label(::djg_l10n::t!("打开透明监控面板"))
                                .on_click(move |_, _, cx| {
                                    this_tab.update(cx, |this, cx| this.select(SettingsTab::NetworkMonitor, cx));
                                }),
                        ),
                    ))
            })
            .into_any_element()
    }

    fn rule_card(&self, allow: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let config = self.model.read(cx).core.config.get();
        let rules = if allow { config.permissions.allow.clone() } else { config.permissions.deny.clone() };
        let input = if allow { &self.allow_input } else { &self.deny_input };
        card(cx)
            .child(div().text_sm().font_semibold().child(if allow {
                ::djg_l10n::t!("始终允许的规则")
            } else {
                ::djg_l10n::t!("始终拒绝的规则")
            }))
            .child(hint(
                if allow {
                    ::djg_l10n::t!("匹配的操作不再询问。审批时点「始终允许」会自动加到这里。")
                } else {
                    ::djg_l10n::t!("匹配的操作直接拒绝，不会询问；全自动模式下同样生效。")
                },
                cx,
            ))
            .children(rules.iter().enumerate().map(|(ix, rule)| {
                let (this, rule) = (this.clone(), rule.clone());
                h_flex()
                    .gap_2()
                    .items_center()
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(8.))
                    .bg(theme.muted.opacity(0.5))
                    .child(div().flex_1().min_w_0().truncate().child(mono(rule.clone(), cx).text_xs()))
                    .child(
                        Button::new(("rule", ix + if allow { 0 } else { 10_000 }))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip(::djg_l10n::t!("删除这条规则"))
                            .on_click(move |_, window, cx| {
                                let rule = rule.clone();
                                this.update(cx, |this, cx| this.remove_rule(allow, rule, window, cx))
                            }),
                    )
            }))
            .when(rules.is_empty(), |this| this.child(note(::djg_l10n::t!("还没有规则"), cx)))
            .child(h_flex().gap_2().child(div().flex_1().child(Input::new(input))).child({
                let this = this.clone();
                Button::new(if allow { "add-allow" } else { "add-deny" })
                    .outline()
                    .label(::djg_l10n::t!("添加"))
                    .on_click(move |_, window, cx| this.update(cx, |this, cx| this.add_rule(allow, window, cx)))
            }))
            .into_any_element()
    }

    fn permissions_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.clone();
        let this = cx.entity();
        let (config, available) = {
            let m = self.model.read(cx);
            (m.core.config.get(), m.core.harness.sandbox().available())
        };
        let workspace = model.read(cx).workspace.canonicalize().ok();
        let environment = workspace
            .as_ref()
            .and_then(|path| config.sandbox.workspace_environment.get(path))
            .cloned()
            .unwrap_or_default()
            .join(", ");
        let environment_row = workspace.map(|path| {
            let model = model.clone();
            let current = environment.clone();
            setting_row(
                ::djg_l10n::t!("当前工作区额外环境变量"),
                ::djg_l10n::t!("仅显示变量名。允许后，交互会话的命令可以读取这些值。"),
                h_flex()
                    .gap_2()
                    .child(Button::new("project-env-edit").small().outline().label(::djg_l10n::t!("编辑")).on_click({
                        let (model, path) = (model.clone(), path.clone());
                        move |_, window, cx| {
                            let (model, path) = (model.clone(), path.clone());
                            kit::prompt(
                                window,
                                cx,
                                crate::model::file_name(&path),
                                ::djg_l10n::t!("变量名，用逗号分隔"),
                                current.clone(),
                                ::djg_l10n::t!("保存"),
                                move |names, _, cx| {
                                    let names: Vec<String> = names
                                        .split(',')
                                        .map(str::trim)
                                        .filter(|name| !name.is_empty())
                                        .map(str::to_string)
                                        .collect();
                                    if names.is_empty()
                                        || names.iter().any(|name| {
                                            !djg_plugins::shell_env::can_share_with_agent(name)
                                                || !name
                                                    .as_bytes()
                                                    .first()
                                                    .is_some_and(|ch| ch.is_ascii_alphabetic() || *ch == b'_')
                                                || !name.bytes().all(|ch| ch == b'_' || ch.is_ascii_alphanumeric())
                                        })
                                    {
                                        return Err(
                                            ::djg_l10n::t!("请输入有效的环境变量名，启动配置变量不能共享。").into()
                                        );
                                    }
                                    model
                                        .read(cx)
                                        .core
                                        .config
                                        .update(|cfg| {
                                            cfg.sandbox.workspace_environment.insert(path.clone(), names);
                                        })
                                        .map_err(|e| e.to_string())?;
                                    model.update(cx, |m, cx| m.config_changed(cx));
                                    Ok(())
                                },
                            );
                        }
                    }))
                    .child(
                        Button::new("project-env-clear")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("清除"))
                            .disabled(environment.is_empty())
                            .on_click(move |_, window, cx| {
                                let path = path.clone();
                                update_config(&model, window, cx, move |cfg| {
                                    cfg.sandbox.workspace_environment.remove(&path);
                                });
                            }),
                    ),
                cx,
            )
        });
        let allow = self.rule_card(true, cx);
        let deny = self.rule_card(false, cx);
        // 新对话按默认设置能做什么：和输入框里的「现在能做什么」用同一套判断，只是对象是默认值。
        let summary = {
            let m = model.read(cx);
            let env = djg_plugins::permission::PolicyEnv::draft(
                config.defaults.permission_mode,
                config.defaults.sandbox_mode,
                m.workspace.clone(),
                false,
                true,
                available,
            );
            let recipient = config
                .defaults
                .provider
                .as_deref()
                .and_then(|id| m.provider(id))
                .map(djg_plugins::permission::recipient_of)
                .unwrap_or_default();
            m.core.permissions.summarize(&env, recipient)
        };
        let is_work = model.read(cx).is_work_mode();
        v_flex()
            .gap_4()
            .child(section(
                if is_work { ::djg_l10n::t!("权限与安全") } else { ::djg_l10n::t!("权限与沙箱") },
                ::djg_l10n::t!("决定 Agent 能做什么、哪些要先问你。"),
                div(),
                cx,
            ))
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("新对话的默认边界")))
                    .child(hint(
                        ::djg_l10n::t!("按默认的权限模式和沙箱，新对话现在能做什么。已有对话以输入框旁「现在能做什么」为准。"),
                        cx,
                    ))
                    .child(crate::capability::summary_view(&summary, cx))
                    .when(cfg!(unix), |card| card.child(hint(::djg_l10n::t!("需要独立窗口时，可以指定 Chrome 或 Edge。默认使用临时身份，可在对话的「操作进度」中保留登录。手动接管后，恢复控制需要单独批准，全自动模式会拒绝恢复。"),cx))),
            )
            .child(
                card(cx)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("命令沙箱")))
                            .child(if available {
                                tag(Tone::Good, ::djg_l10n::t!("macOS Seatbelt 可用"), cx)
                            } else {
                                tag(Tone::Warn, ::djg_l10n::t!("此系统没有可用的沙箱"), cx)
                            }),
                    )
                    .child(hint(::djg_l10n::t!("命令沙箱限制写入范围，并保护凭据与历史会话。全自动模式按所选沙箱运行命令，定时任务只能在沙箱内运行。"), cx))
                    .when(!available, |card| {
                        card.child(hint(
                            ::djg_l10n::t!("这个系统没有命令沙箱：命令直接在你的电脑上运行，权限只靠「逐步确认」把关，建议保持默认的「逐步确认」。定时任务里不能运行命令。"),
                            cx,
                        ))
                    })
                    .when(available, |card| {
                        card.child(setting_row(
                        ::djg_l10n::t!("沙箱内允许联网"),
                        ::djg_l10n::t!("关闭后，工作区可写模式下的命令也无法访问网络（只读模式始终断网）"),
                        Switch::new("sandbox-network").checked(config.sandbox.network_access).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.sandbox.network_access = on)
                            }
                        }),
                        cx,
                    ))
                    })
                    .when(available && !is_work, |card| {
                        card.child(field(
                            ::djg_l10n::t!("额外可写目录"),
                            v_flex()
                                .gap_2()
                                .child(Textarea::new(&self.writable))
                                .child(note(::djg_l10n::t!("每行一个，支持 ~。通常是包管理器与构建工具的缓存目录。"), cx))
                                .child(h_flex().child({
                                    let this = this.clone();
                                    Button::new("save-writable").small().primary().label(::djg_l10n::t!("保存")).on_click(move |_, window, cx| {
                                        this.update(cx, |this, cx| {
                                            let lines: Vec<String> = this
                                                .writable
                                                .read(cx)
                                                .value()
                                                .lines()
                                                .map(|l| l.trim().to_string())
                                                .filter(|l| !l.is_empty())
                                                .collect();
                                            this.edit(window, cx, move |c| c.sandbox.extra_writable = lines);
                                            kit::ok(window, cx, ::djg_l10n::t!("已保存"));
                                        })
                                    })
                                })),
                        ))
                    })
            )
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("文件修改的恢复版本")))
                    .child(hint(
                        ::djg_l10n::t!("Agent 改文件前会尽量留下恢复版本，用来撤销。工作区之外的文件、太大的文件、不是普通文件的目标，或恢复空间用完时，留不下。"),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("没有恢复点就不写"),
                        ::djg_l10n::t!("开启后，留不下恢复版本的修改直接拒绝，不写入。默认关闭：照常写入，并在改动卡片上说明这次没有恢复版本。命令行产生的改动不在恢复范围内。"),
                        Switch::new("require-restore-point").checked(config.permissions.require_restore_point).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.permissions.require_restore_point = on)
                            }
                        }),
                        cx,
                    )),
            )
            .when_some(environment_row.filter(|_| !is_work), |view, row| {
                view.child(card(cx).child(row).child(note(environment, cx)))
            })
            .child(allow)
            .child(deny)
            .child(note(::djg_l10n::t!("规则写法：bash:命令前缀（如 bash:cargo test）、edit:目录（如 edit:/Users/me/proj/src）、fetch:域名（如 fetch:docs.rs）、computer:use（操作电脑）。"), cx))
            .into_any_element()
    }

    // ---- 电脑操作 ----------------------------------------------------------------------------

    fn computer_host(&self, cx: &App) -> Arc<ComputerHost> {
        self.model.read(cx).core.computer.clone()
    }

    fn computer_apply(&mut self, result: Result<Option<Status>, HostError>) {
        match result {
            Ok(status) => {
                if status.as_ref().is_some_and(|s| s.screen_recording) {
                    self.panel.awaiting_restart = false;
                }
                self.panel.status = status;
                self.panel.problem = None;
            }
            Err(e) => {
                self.panel.status = None;
                self.panel.problem = Some(e.to_string());
            }
        }
    }

    /// 这一页开着的时候，隔几秒问一次辅助程序现在的状态：用户在系统设置里授权完回来，这里自己就会变。
    /// 用户从系统设置回到本窗口时，如果刚申请过屏幕录制，顺手把辅助程序重启一次——授权要重启后才会生效。
    fn computer_poll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.polling {
            return;
        }
        self.panel.polling = true;
        let runtime = self.model.read(cx).core.harness.runtime().clone();
        cx.spawn_in(window, async move |this, cx| {
            let mut was_active = true;
            loop {
                let step = this.update_in(cx, |this, window, cx| {
                    let visible = this.tab == SettingsTab::Computer
                        && this.panel.seen.is_some_and(|t| t.elapsed() < Duration::from_secs(8));
                    if !visible {
                        this.panel.test = None;
                        this.panel.polling = false;
                        return None;
                    }
                    let active = window.is_window_active();
                    let restart = active && !was_active && this.panel.awaiting_restart;
                    let enabled = this.model.read(cx).core.config.get().computer.enabled;
                    Some((this.computer_host(cx), active, restart, enabled, this.panel.busy, this.panel.op_gen))
                });
                let Ok(Some((host, active, restart, enabled, busy, poll_gen))) = step else { break };
                if !busy {
                    was_active = active;
                } else if !active {
                    was_active = false;
                }
                if !busy {
                    let result = runtime
                        .spawn(async move {
                            if restart {
                                host.restart().await.map(Some)
                            } else if enabled {
                                host.status().await.map(Some)
                            } else {
                                Ok(host.peek_status().await)
                            }
                        })
                        .await;
                    let applied = this.update_in(cx, |this, _, cx| {
                        // 轮询在途期间若用户发起了授权/重启/测试操作，丢弃旧轮询结果避免覆盖新状态或误清 awaiting_restart。
                        if this.panel.busy || this.panel.op_gen != poll_gen {
                            return;
                        }
                        match result {
                            Ok(r) => this.computer_apply(r),
                            Err(e) => this.panel.problem = Some(e.to_string()),
                        }
                        if restart {
                            this.panel.awaiting_restart = false;
                        }
                        cx.notify();
                    });
                    if applied.is_err() {
                        break;
                    }
                }
                cx.background_executor().timer(Duration::from_secs(2)).await;
            }
        })
        .detach();
    }

    /// 在后台跑一个辅助程序的调用，完成后把状态更新到页面上。
    fn computer_run<Fut>(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        work: impl FnOnce(Arc<ComputerHost>) -> Fut,
    ) where
        Fut: Future<Output = Result<Status, HostError>> + Send + 'static,
    {
        if self.panel.busy {
            return;
        }
        self.panel.op_gen += 1;
        self.panel.busy = true;
        cx.notify();
        let handle = self.model.read(cx).core.harness.runtime().spawn(work(self.computer_host(cx)));
        cx.spawn_in(window, async move |this, cx| {
            let result = handle.await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.panel.busy = false;
                match result {
                    Ok(r) => this.computer_apply(r.map(Some)),
                    Err(e) => this.panel.problem = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn request_permission(&mut self, permission: Permission, window: &mut Window, cx: &mut Context<Self>) {
        if permission == Permission::ScreenRecording {
            self.panel.awaiting_restart = true;
        }
        self.computer_run(window, cx, move |host| async move { host.request_permission(permission, true).await });
    }

    fn computer_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel.busy {
            return;
        }
        self.panel.busy = true;
        cx.notify();
        let host = self.computer_host(cx);
        let dir = self.model.read(cx).core.paths.computer_dir();
        self.panel.op_gen += 1;
        self.panel.test = None;
        let handle = self.model.read(cx).core.harness.runtime().spawn(async move {
            // 每次换一个文件名：同一路径的图片界面会当成没变
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
            let path = dir.join(format!("preview-{stamp}.jpg"));
            let (width, height, text) = host.preview_screenshot(&path).await?;
            Ok::<_, HostError>(TestShot { path, width, height, text })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = handle.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.panel.busy = false;
                match result {
                    Ok(Ok(shot)) => {
                        this.panel.test = Some(shot);
                        kit::ok(window, cx, ::djg_l10n::t!("截屏正常"));
                    }
                    Ok(Err(e)) => kit::fail(window, cx, ::djg_l10n::t!("测试截屏失败：{e}"; e: e)),
                    Err(e) => kit::fail(window, cx, ::djg_l10n::t!("测试截屏失败：{e}"; e: e)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn permission_row(
        &self,
        id: &'static str,
        permission: Permission,
        title: &'static str,
        description: &'static str,
        granted: Option<bool>,
        cx: &mut Context<Self>,
    ) -> Div {
        let this = cx.entity();
        let usable = self.model.read(cx).core.computer.availability().is_ok();
        let (tone, label) = match granted {
            Some(true) => (Tone::Good, ::djg_l10n::t!("已授权")),
            Some(false) => (Tone::Warn, ::djg_l10n::t!("未授权")),
            None => (Tone::Quiet, ::djg_l10n::t!("未知")),
        };
        let busy = self.panel.busy;
        setting_row(
            title,
            description,
            h_flex().gap_2().items_center().child(tag(tone, label, cx)).when(granted != Some(true), |row| {
                row.child(
                    Button::new(id)
                        .small()
                        .primary()
                        .label(::djg_l10n::t!("授权…"))
                        .disabled(busy || !usable)
                        .on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| this.request_permission(permission, window, cx))
                        }),
                )
            }),
            cx,
        )
    }

    fn computer_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let model = self.model.clone();
        let host = self.computer_host(cx);
        let computer_config = self.model.read(cx).core.config.get().computer.clone();
        let enabled = computer_config.enabled;
        let availability = host.availability();
        let usable = availability.is_ok();
        let busy = self.panel.busy;
        let status = self.panel.status.clone();

        let (helper_tag, helper_problem) = match (&availability, &status, &self.panel.problem) {
            (Err(e), _, _) => (tag(Tone::Bad, ::djg_l10n::t!("不可用"), cx), Some(e.to_string())),
            (_, Some(s), _) => (tag(Tone::Good, ::djg_l10n::t!("运行中 · v{}", s.version), cx), None),
            (_, None, Some(p)) => (tag(Tone::Bad, ::djg_l10n::t!("出错"), cx), Some(p.clone())),
            (_, None, None) => (tag(Tone::Quiet, ::djg_l10n::t!("未运行"), cx), None),
        };
        let helper_where = match host.helper_path() {
            Some(path) if host.helper_is_bundle() => kit::tilde(path),
            Some(path) => ::djg_l10n::t!("{}（开发模式：授权算在启动它的终端上）", kit::tilde(path)),
            None => ::djg_l10n::t!("没有找到辅助程序").to_string(),
        };
        let machine = status.as_ref().map(|s| {
            let screens: Vec<String> = s
                .displays
                .iter()
                .map(|d| format!("{}×{}{}", d.width, d.height, if d.scale > 1.5 { " @2x" } else { "" }))
                .collect();
            ::djg_l10n::t!(
                "macOS {} · {} 个显示器（{}）",
                s.os_version,
                screens.len(),
                screens.join(::djg_l10n::t!("、"))
            )
        });

        let both_granted = status.as_ref().is_some_and(|s| s.screen_recording && s.accessibility);
        let can_test = status.as_ref().is_some_and(|s| s.screen_recording);
        let test_card = self.panel.test.as_ref().map(|t| {
            let theme = cx.theme();
            let scale = (420. / t.width.max(1) as f32).min(260. / t.height.max(1) as f32).min(1.);
            v_flex().gap_2().child(note(format!("{}×{} · {}", t.width, t.height, t.text), cx)).child(
                div()
                    .w(px(t.width as f32 * scale))
                    .h(px(t.height as f32 * scale))
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border)
                    .overflow_hidden()
                    .child(img(t.path.clone()).size_full().object_fit(ObjectFit::Cover)),
            )
        });

        let screen = self.permission_row(
            "computer-grant-screen",
            Permission::ScreenRecording,
            ::djg_l10n::t!("屏幕录制"),
            ::djg_l10n::t!("截屏，让模型看到屏幕上有什么"),
            status.as_ref().map(|s| s.screen_recording),
            cx,
        );
        let accessibility = self.permission_row(
            "computer-grant-ax",
            Permission::Accessibility,
            ::djg_l10n::t!("辅助功能"),
            ::djg_l10n::t!("读取界面结构，移动鼠标、点击、敲键盘"),
            status.as_ref().map(|s| s.accessibility),
            cx,
        );

        v_flex()
            .gap_4()
            .child(section(::djg_l10n::t!("电脑操作"), ::djg_l10n::t!("让 Agent 看屏幕、动鼠标、敲键盘，替你操作其他应用。默认关闭。"), div(), cx))
            .child(card(cx).child(setting_row(
                ::djg_l10n::t!("允许 Agent 操作电脑"),
                ::djg_l10n::t!("开启后，全自动会话可直接操作电脑，其他会话首次操作需要批准。定时任务和子任务不能操作电脑。"),
                Switch::new("computer-enabled").checked(enabled).on_change({
                    let (model, this) = (model.clone(), this.clone());
                    move |on, window, cx| {
                        let on = *on;
                        update_config(&model, window, cx, move |c| c.computer.enabled = on);
                        if on {
                            this.update(cx, |this, cx| {
                                this.computer_run(window, cx, |host| async move { host.status().await })
                            });
                        }
                    }
                }),
                cx,
            )))
            .child(card(cx).child(setting_row(
                ::djg_l10n::t!("允许申请整屏截图"),
                ::djg_l10n::t!("关闭时只允许截取指定屏幕区域。全自动模式直接截图，其他模式每次截图都需要批准。"),
                Switch::new("computer-full-shot").checked(computer_config.allow_full_screenshot).disabled(!enabled).on_change({
                    let model = model.clone();
                    move |on, window, cx| update_config(&model, window, cx, |cfg| cfg.computer.allow_full_screenshot = *on)
                }),
                cx,
            )))
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("辅助程序与系统授权")))
                    .child(hint(
                        ::djg_l10n::t!("屏幕录制、辅助功能这两项授权属于一个独立的小程序「大结果 Computer」，不是主程序本身——系统弹窗和系统设置里出现的、要打勾的都是它。授权一次长期有效，更新应用不会让授权失效。"),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("辅助程序"),
                        helper_where,
                        h_flex().gap_2().items_center().child(helper_tag).child(
                            Button::new("computer-restart")
                                .small()
                                .outline()
                                .label(if status.is_some() { ::djg_l10n::t!("重启") } else { ::djg_l10n::t!("启动") })
                                .disabled(busy || !usable)
                                .on_click({
                                    let this = this.clone();
                                    move |_, window, cx| {
                                        this.update(cx, |this, cx| {
                                            this.computer_run(window, cx, |host| async move { host.restart().await })
                                        })
                                    }
                                }),
                        ),
                        cx,
                    ))
                    .children(helper_problem.map(|p| div().text_xs().text_color(cx.theme().danger).child(p)))
                    .child(screen)
                    .child(accessibility)
                    .child(note(
                        ::djg_l10n::t!("点「授权…」会打开系统设置，并在它下方浮出一个小窗：列表里找不到要授权的 App 时，把小窗里的图标直接拖进列表就行；列表里已经有的，照常在那里打开开关。"),
                        cx,
                    ))
                    .when(self.panel.awaiting_restart, |card| {
                        card.child(note(
                            ::djg_l10n::t!("在系统设置里打好勾以后回到这里，辅助程序会自动重启一次让屏幕录制生效；系统若问「退出并重新打开」，选重新打开即可。"),
                            cx,
                        ))
                    })
                    .children(machine.map(|m| note(m, cx))),
            )
            .child(
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("测试"),
                        ::djg_l10n::t!("本地预览整屏，检查录屏授权。不会将预览发给模型。"),
                        Button::new("computer-test")
                            .small()
                            .outline()
                            .icon(IconName::Monitor)
                            .label(::djg_l10n::t!("测试截屏"))
                            .disabled(busy || !can_test)
                            .loading(busy)
                            .on_click({
                                let this = this.clone();
                                move |_, window, cx| this.update(cx, |this, cx| this.computer_test(window, cx))
                            }),
                        cx,
                    ))
                    .children(test_card),
            )
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("用起来是什么样")))
                    .child(note(::djg_l10n::t!("· 看得了图的模型会收到截图；其他模型改用界面的文字结构（在「模型服务」里点模型旁的眼睛图标标记它能不能看图）。"), cx))
                    .child(note(::djg_l10n::t!("· 内置浏览器和系统浏览器使用不同的登录状态。需要操作外部浏览器时，请指明应用和窗口。"), cx))
                    .child(note(::djg_l10n::t!("· 需要接管时，停止对话或关闭电脑操作。已发出的点击和按键无法撤回。"), cx))
                    .child(note(::djg_l10n::t!("· 操作结果默认显示界面文字。请求截图时，除全自动模式外，每次都需批准。"), cx))
                    .child(note(::djg_l10n::t!("· 锁屏时不会操作；不会往密码框里输入，不会读取密码管理器，也不会替你退出登录或强制退出。"), cx))
                    .child(note(::djg_l10n::t!("· 规划模式和子任务里不能用。想彻底禁止，在「权限与沙箱」里添加拒绝规则 computer:use。"), cx))
                    .when(enabled && !both_granted && status.is_some(), |card| {
                        card.child(note(::djg_l10n::t!("还有授权没打开，打开前模型调用会失败并提示你来这里授权。"), cx))
                    }),
            )
            .into_any_element()
    }

    fn agent_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.clone();
        let this = cx.entity();
        let config = self.model.read(cx).core.config.get();
        let agent = config.agent.clone();
        let global = self.model.read(cx).core.paths.global_instructions();
        let roles_summary = crate::roles_manager::summary(self.model.read(cx));

        let pick = |id: &'static str, labels: Vec<String>, selected: usize, apply: fn(&mut Config, usize)| {
            let model = model.clone();
            Segmented::new(id, labels, selected).compact().on_select(move |ix, window, cx| {
                let ix = *ix;
                update_config(&model, window, cx, move |c| apply(c, ix))
            })
        };
        let nearest = |value: f32, options: &[f32]| {
            options
                .iter()
                .enumerate()
                .min_by(|a, b| (a.1 - value).abs().total_cmp(&(b.1 - value).abs()))
                .map(|(i, _)| i)
                .unwrap_or(0)
        };
        const THRESHOLDS: [f32; 4] = [0.6, 0.7, 0.8, 0.9];
        const KEEP_STEPS: [usize; 5] = [2, 4, 6, 10, 15];
        const COMPACT_MAX_TOKENS: [Option<u32>; 5] = [None, Some(4_096), Some(8_192), Some(16_384), Some(32_768)];
        const RETRIES: [u32; 4] = [2, 4, 6, 8];
        const STEPS: [u32; 4] = [50, 100, 200, 400];
        const LIMITS: [usize; 4] = [10_000, 30_000, 60_000, 120_000];
        const DEPTHS: [u32; 3] = [1, 2, 3];
        const SUBAGENT_COUNTS: [usize; 5] = [2, 4, 8, 16, 32];
        const BUDGETS: [Option<u64>; 5] = [None, Some(200_000), Some(500_000), Some(1_000_000), Some(2_000_000)];
        const TIMEOUTS: [u64; 5] = [0, 600, 1800, 3600, 7200];
        let at = |list: &[u32], v: u32| list.iter().position(|x| *x == v).unwrap_or(0);
        // 配置文件里手写了列表之外的值时，多给一个按钮显示它，别把它误显示成「不限制」
        let budget_labels = {
            let mut labels: Vec<String> = BUDGETS
                .iter()
                .map(|b| match b {
                    None => ::djg_l10n::t!("不限制").to_string(),
                    Some(n) => kit::tokens(*n),
                })
                .collect();
            if !BUDGETS.contains(&agent.session_token_budget) {
                labels.extend(agent.session_token_budget.map(kit::tokens));
            }
            labels
        };
        let budget_selected = BUDGETS.iter().position(|b| *b == agent.session_token_budget).unwrap_or(BUDGETS.len());
        let timeout_label = |secs: u64| match secs {
            0 => ::djg_l10n::t!("不限制").to_string(),
            s if s.is_multiple_of(3_600) => ::djg_l10n::t!("{n} 小时"; n: s / 3_600),
            s if s.is_multiple_of(60) => ::djg_l10n::t!("{n} 分钟"; n: s / 60),
            s => ::djg_l10n::units::duration_secs(s),
        };
        let mut timeout_labels: Vec<String> = TIMEOUTS.iter().map(|s| timeout_label(*s)).collect();
        if !TIMEOUTS.contains(&agent.turn_timeout_secs) {
            timeout_labels.push(timeout_label(agent.turn_timeout_secs));
        }
        let timeout_selected = TIMEOUTS.iter().position(|s| *s == agent.turn_timeout_secs).unwrap_or(TIMEOUTS.len());
        let mut keep_labels: Vec<String> = KEEP_STEPS.iter().map(|n| n.to_string()).collect();
        if !KEEP_STEPS.contains(&agent.keep_recent_steps) {
            keep_labels.push(agent.keep_recent_steps.to_string());
        }
        let keep_selected = KEEP_STEPS.iter().position(|n| *n == agent.keep_recent_steps).unwrap_or(KEEP_STEPS.len());
        let compact_max_label = |v: Option<u32>| match v {
            None => ::djg_l10n::t!("自动").to_string(),
            Some(n) => kit::tokens(u64::from(n)),
        };
        let mut compact_max_labels: Vec<String> = COMPACT_MAX_TOKENS.iter().map(|v| compact_max_label(*v)).collect();
        if !COMPACT_MAX_TOKENS.contains(&agent.compaction_max_tokens) {
            compact_max_labels.push(compact_max_label(agent.compaction_max_tokens));
        }
        let compact_max_selected = COMPACT_MAX_TOKENS
            .iter()
            .position(|v| *v == agent.compaction_max_tokens)
            .unwrap_or(COMPACT_MAX_TOKENS.len());

        v_flex()
            .gap_4()
            .child(section("Agent", "", div(), cx))
            .child(
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("连续发送"),
                        ::djg_l10n::t!(
                            "助手还在工作时又发了新消息。排队：{}；打断：{}。输入框里按 {} 可以让某一条临时用另一种",
                            SendMode::Queue.description(),
                            SendMode::Interrupt.description(),
                            crate::composer::SECONDARY_ENTER
                        ),
                        pick(
                            "seg-send-mode",
                            SendMode::ALL.iter().map(|m| m.label().to_string()).collect(),
                            SendMode::ALL.iter().position(|m| *m == agent.send_mode).unwrap_or(0),
                            |c, ix| c.agent.send_mode = SendMode::ALL[ix],
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("自动起标题"),
                        ::djg_l10n::t!("第一轮对话结束后，让模型给会话取个名字"),
                        Switch::new("auto-title").checked(agent.auto_title).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.agent.auto_title = on)
                            }
                        }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("单轮最多步数"),
                        ::djg_l10n::t!("一次任务里模型最多调用几轮，防止失控"),
                        pick(
                            "seg-steps",
                            STEPS.iter().map(|s| s.to_string()).collect(),
                            at(&STEPS, agent.max_steps),
                            |c, ix| c.agent.max_steps = STEPS[ix],
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("单个会话的用量上限"),
                        ::djg_l10n::t!("预计用掉的 Token 超过这个数，就不再向模型发请求（含子任务、标题和压缩）。只对新建的会话生效"),
                        pick("seg-budget", budget_labels, budget_selected, |c, ix| {
                            if let Some(budget) = BUDGETS.get(ix) {
                                c.agent.session_token_budget = *budget;
                            }
                        }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("单轮时间上限"),
                        ::djg_l10n::t!("一轮对话运行超过这么久就自动停止，防止卡住后一直占着"),
                        pick("seg-turn-timeout", timeout_labels, timeout_selected, |c, ix| {
                            if let Some(secs) = TIMEOUTS.get(ix) {
                                c.agent.turn_timeout_secs = *secs;
                            }
                        }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("网络错误重试次数"),
                        ::djg_l10n::t!("遇到 5xx 与限流时的重试上限（指数退避）"),
                        pick(
                            "seg-retries",
                            RETRIES.iter().map(|s| s.to_string()).collect(),
                            at(&RETRIES, agent.max_retries),
                            |c, ix| c.agent.max_retries = RETRIES[ix],
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("工具输出上限"),
                        ::djg_l10n::t!("超过的部分只保留首尾，完整内容存成文件交给模型按需读取"),
                        pick(
                            "seg-limit",
                            LIMITS.iter().map(|s| kit::tokens(*s as u64)).collect(),
                            LIMITS.iter().position(|x| *x == agent.tool_output_limit).unwrap_or(1),
                            |c, ix| c.agent.tool_output_limit = LIMITS[ix],
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("子任务最大层数"),
                        ::djg_l10n::t!("子 Agent 还能不能再派生子 Agent"),
                        pick(
                            "seg-depth",
                            DEPTHS.iter().map(|s| s.to_string()).collect(),
                            at(&DEPTHS, agent.subagent_max_depth),
                            |c, ix| c.agent.subagent_max_depth = DEPTHS[ix],
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("子任务最大数量"),
                        ::djg_l10n::t!("同时运行的子 Agent 数量上限（含前台和后台）"),
                        pick(
                            "seg-subagent-count",
                            SUBAGENT_COUNTS.iter().map(|s| s.to_string()).collect(),
                            SUBAGENT_COUNTS.iter().position(|x| *x == agent.subagent_max_count).unwrap_or(2),
                            |c, ix| c.agent.subagent_max_count = SUBAGENT_COUNTS[ix],
                        ),
                        cx,
                    ))
                    .child({
                        let sub_model = agent.subagent_model.clone();
                        let sub_label = sub_model.as_ref().map_or_else(
                            || ::djg_l10n::t!("跟随主任务").to_string(),
                            |picked| match self.model.read(cx).provider(&picked.provider) {
                                Some(provider) => format!(
                                    "{} · {}",
                                    provider.name,
                                    provider
                                        .model(&picked.model)
                                        .map_or(picked.model.as_str(), |info| info.display_name())
                                ),
                                None => picked.label(),
                            },
                        );
                        let trigger = Button::new("subagent-model")
                            .small()
                            .outline()
                            .label(sub_label.clone())
                            .tooltip(sub_label)
                            .dropdown_caret(true);
                        let picker = ModelPicker::new(
                            "subagent-model-picker",
                            &model,
                            trigger,
                            sub_model.clone(),
                            {
                                let model = model.clone();
                                move |choice: Option<djg_core::ModelRef>, window: &mut Window, cx: &mut App| {
                                    if let Some(choice) = choice {
                                        update_config(&model, window, cx, move |c| {
                                            c.agent.subagent_model = Some(choice);
                                        });
                                    }
                                }
                            },
                        )
                        .ready_only()
                        .anchor(Anchor::TopRight);
                        let quick_light_btn = sub_model.is_none().then(|| {
                            let m = self.model.read(cx);
                            let main = m.core.harness.settings().default_model?;
                            let is_light = |id: &str| {
                                let lower = id.to_ascii_lowercase();
                                ["flash", "mini", "haiku", "lite", "nano", "fast", "small"]
                                    .iter()
                                    .any(|kw| lower.contains(kw))
                            };
                            // 当前主模型本身已是轻量档时不再额外推荐
                            if is_light(&main.model) {
                                return None;
                            }
                            let provider = m.provider(&main.provider)?;
                            // 同服务商内挑一个更轻量的兄弟模型（如 flash / mini / haiku / lite / nano），天然同接收方免额外确认
                            let sibling = provider
                                .models
                                .iter()
                                .find(|info| info.id != main.model && info.tools && is_light(&info.id))?;
                            let choice = djg_core::ModelRef::new(provider.id.clone(), sibling.id.clone());
                            let name = sibling.display_name().to_string();
                            let model = model.clone();
                            Some(
                                Button::new("subagent-model-quick-light")
                                    .xsmall()
                                    .ghost()
                                    .label(::djg_l10n::t!("一键选用 {name}"; name: name))
                                    .tooltip(::djg_l10n::t!(
                                        "选用同一服务商下的轻量模型承担子任务，降低 Token 成本且不切换接收方"
                                    ))
                                    .on_click(move |_, window, cx| {
                                        let choice = choice.clone();
                                        update_config(&model, window, cx, move |c| {
                                            c.agent.subagent_model = Some(choice);
                                        });
                                    }),
                            )
                        }).flatten();
                        let clear_btn = sub_model.as_ref().map(|_| {
                            let model = model.clone();
                            Button::new("subagent-model-clear")
                                .xsmall()
                                .ghost()
                                .label(::djg_l10n::t!("跟随主任务"))
                                .on_click(move |_, window, cx| {
                                    update_config(&model, window, cx, |c| {
                                        c.agent.subagent_model = None;
                                    });
                                })
                        });
                        setting_row(
                            ::djg_l10n::t!("子任务默认模型"),
                            ::djg_l10n::t!(
                                "主任务派生子任务时默认使用的模型（例如更快、更便宜的模型）；角色单独设置了偏好模型时以角色为准。"
                            ),
                            h_flex().gap_2().items_center().children(quick_light_btn).children(clear_btn).child(picker),
                            cx,
                        )
                    })
                    .child({
                        let sub_summary = agent
                            .subagent_model
                            .as_ref()
                            .and_then(|picked| self.model.read(cx).provider(&picked.provider))
                            .map(djg_plugins::permission::recipient_of);
                        let desc = match sub_summary {
                            Some(summary) => ::djg_l10n::t!(
                                "允许把子任务发往其他模型服务（如 {name}（{host}））。关闭时，如果与主任务服务商不同，会自动沿用主任务模型。";
                                name: summary.label,
                                host: summary.host
                            ),
                            None => ::djg_l10n::t!(
                                "开启后，子任务（含默认模型和角色偏好的模型）可以直接使用与主任务不同的服务商；关闭时只会切换到同一服务商下的模型。"
                            )
                            .to_string(),
                        };
                        setting_row(
                            ::djg_l10n::t!("允许子任务跨服务商使用模型"),
                            desc,
                            Switch::new("subagent-allow-cross-provider")
                                .checked(agent.subagent_allow_cross_provider)
                                .on_change({
                                    let model = model.clone();
                                    move |on, window, cx| {
                                        let on = *on;
                                        update_config(&model, window, cx, move |c| {
                                            c.agent.subagent_allow_cross_provider = on;
                                        });
                                    }
                                }),
                            cx,
                        )
                    })
                    .when(
                        !agent.subagent_allow_cross_provider
                            && agent.subagent_model.as_ref().is_some_and(|sub| {
                                let m = self.model.read(cx);
                                let default_model = m.core.harness.settings().default_model;
                                let sub_r = m.core.harness.recipient_for(Some(sub), None);
                                let def_r = default_model
                                    .as_ref()
                                    .and_then(|d| m.core.harness.recipient_for(Some(d), None));
                                sub_r.is_some() && def_r.is_some() && sub_r != def_r
                            }),
                        |card| {
                            card.child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().warning)
                                    .child(::djg_l10n::t!(
                                        "提示：所选子任务默认模型与当前默认主任务模型属于不同服务商。不开启上方开关时，跨服务商启动会自动沿用主任务模型。"
                                    )),
                            )
                        },
                    )
                    .child(setting_row(
                        ::djg_l10n::t!("AGENTS.md 过大提醒阈值"),
                        ::djg_l10n::t!("加载的 AGENTS.md（含全局指令）超过这个大小时弹窗提醒优化；填 0 关闭提醒"),
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(div().w(px(88.)).child(Input::new(&self.instruction_warn_kb).small()))
                            .child(div().text_xs().text_color(cx.theme().muted_foreground).child("KB"))
                            .child({
                                let this = this.clone();
                                Button::new("save-instruction-warn-kb")
                                    .small()
                                    .primary()
                                    .label(::djg_l10n::t!("保存"))
                                    .on_click(move |_, window, cx| {
                                        this.update(cx, |this, cx| this.save_instruction_warn_kb(window, cx))
                                    })
                            }),
                        cx,
                    )),
            )
            .child(section(::djg_l10n::t!("上下文压缩"), "", div(), cx))
            .child(
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("自动压缩"),
                        ::djg_l10n::t!("接近容量时自动整理较早对话。手动压缩和超出模型窗口时的处理可以分别使用。"),
                        Switch::new("auto-compact").checked(agent.auto_compact).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.agent.auto_compact = on)
                            }
                        }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("自适应压缩"),
                        ::djg_l10n::t!("根据实际用量和近期工具输出提前留出空间。优先收起可恢复的旧输出，再生成摘要。"),
                        Switch::new("adaptive-compact").checked(agent.adaptive_compaction).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.agent.adaptive_compaction = on)
                            }
                        }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("压缩策略"),
                        agent.compaction_strategy.description(),
                        pick(
                            "seg-compaction-strategy",
                            CompactionStrategy::ALL.iter().map(|s| s.label().to_string()).collect(),
                            CompactionStrategy::ALL
                                .iter()
                                .position(|s| *s == agent.compaction_strategy)
                                .unwrap_or(0),
                            |c, ix| c.agent.compaction_strategy = CompactionStrategy::ALL[ix],
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("自动压缩阈值"),
                        ::djg_l10n::t!("上下文占用超过这个比例，就把较早的对话压缩成摘要"),
                        pick(
                            "seg-threshold",
                            THRESHOLDS.iter().map(|t| format!("{:.0}%", t * 100.)).collect(),
                            nearest(agent.compaction_threshold, &THRESHOLDS),
                            |c, ix| c.agent.compaction_threshold = THRESHOLDS[ix],
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("保留最近步数"),
                        ::djg_l10n::t!("自适应模式下，默认步数会按容量调整。手动选择其他步数或 Token 预算可覆盖。"),
                        pick("seg-keep-steps", keep_labels, keep_selected, |c, ix| {
                            if let Some(steps) = KEEP_STEPS.get(ix) {
                                c.agent.keep_recent_steps = *steps;
                            }
                        }),
                        cx,
                    ))
                    .when(agent.compaction_strategy != CompactionStrategy::LocalTrim, |c| {
                        c.child(setting_row(
                            ::djg_l10n::t!("摘要输出上限"),
                            ::djg_l10n::t!("单次压缩摘要允许生成的最大 Token 数；「自动」会按策略与模型能力自动分配（推理模型更宽裕）"),
                            pick("seg-compact-max-tokens", compact_max_labels, compact_max_selected, |c, ix| {
                                if let Some(limit) = COMPACT_MAX_TOKENS.get(ix) {
                                    c.agent.compaction_max_tokens = *limit;
                                }
                            }),
                            cx,
                        ))
                    }),
            )
            .child(
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("超出模型窗口时"),
                        ::djg_l10n::t!("自动压缩阈值关闭后，这项设置仍然生效。"),
                        pick("overflow-recovery", vec![
                            ::djg_l10n::t!("模型摘要").into(),
                            ::djg_l10n::t!("仅本地裁剪").into(),
                            ::djg_l10n::t!("停止").into(),
                        ], match agent.overflow_recovery {
                            djg_core::settings::OverflowRecovery::Summarize => 0,
                            djg_core::settings::OverflowRecovery::Local => 1,
                            djg_core::settings::OverflowRecovery::Stop => 2,
                        }, |c, ix| c.agent.overflow_recovery = [
                            djg_core::settings::OverflowRecovery::Summarize,
                            djg_core::settings::OverflowRecovery::Local,
                            djg_core::settings::OverflowRecovery::Stop,
                        ][ix]), cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("按 Token 保留近期消息"),
                        ::djg_l10n::t!("估算保留预算，压缩时仍会保留完整的工具调用组。"),
                        pick("tail-tokens", vec![::djg_l10n::t!("按步数").into(), "4,000".into(), "8,000".into(), "16,000".into()],
                            match agent.keep_recent_tokens { None => 0, Some(4000) => 1, Some(8000) => 2, _ => 3 },
                            |c, ix| c.agent.keep_recent_tokens = [None, Some(4000), Some(8000), Some(16000)][ix]), cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("摘要复用对话前缀"),
                        ::djg_l10n::t!("有实际缓存命中、已配置单价且预计更便宜时，摘要请求可以沿用对话开头。"),
                        Switch::new("compact-prefix").checked(agent.compact_reuse_prefix).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.agent.compact_reuse_prefix = on);
                            }
                        }), cx,
                    )),
            )
            .child(card(cx).child(setting_row(
                ::djg_l10n::t!("在后台准备摘要"),
                ::djg_l10n::t!("开启前缀复用后，可以提前生成一次候选摘要。即使未采用也可能产生费用。"),
                Switch::new("compact-background").checked(agent.compact_background).on_change({
                    let model = model.clone();
                    move |on, window, cx| {
                        let on = *on;
                        update_config(&model, window, cx, move |c| c.agent.compact_background = on);
                    }
                }),
                cx,
            )))
            .child(section(
                ::djg_l10n::t!("执行与恢复策略"),
                ::djg_l10n::t!("主循环默认采用基准测试验证的最优策略，可按需调整或一键恢复默认。"),
                Button::new("reset-loop-strategies")
                    .small()
                    .outline()
                    .disabled(!agent.has_custom_loop_strategies())
                    .label(::djg_l10n::t!("恢复默认"))
                    .on_click({
                        let model = model.clone();
                        move |_, window, cx| {
                            update_config(&model, window, cx, |c| c.agent.reset_loop_strategies());
                            kit::ok(window, cx, ::djg_l10n::t!("已恢复默认策略"));
                        }
                    }),
                cx,
            ))
            .child({
                const PARALLEL_LIMITS: [usize; 5] = [1, 2, 4, 8, 16];
                let parallel_selected =
                    PARALLEL_LIMITS.iter().position(|&n| n >= agent.max_parallel_tools).unwrap_or(PARALLEL_LIMITS.len() - 1);
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("工具并发调度"),
                        agent.tool_dispatch_strategy.description(),
                        pick(
                            "seg-tool-dispatch",
                            ToolDispatchStrategy::ALL.iter().map(|s| s.label().to_string()).collect(),
                            ToolDispatchStrategy::ALL
                                .iter()
                                .position(|s| *s == agent.tool_dispatch_strategy)
                                .unwrap_or(0),
                            |c, ix| c.agent.tool_dispatch_strategy = ToolDispatchStrategy::ALL[ix],
                        ),
                        cx,
                    ))
                    .when(agent.tool_dispatch_strategy != ToolDispatchStrategy::Serial, |c| {
                        c.child(setting_row(
                            ::djg_l10n::t!("最大并发工具数"),
                            ::djg_l10n::t!("同一批可并发工具同时执行的数量上限"),
                            pick(
                                "seg-max-parallel-tools",
                                PARALLEL_LIMITS.iter().map(|n| n.to_string()).collect(),
                                parallel_selected,
                                |c, ix| {
                                    if let Some(&n) = PARALLEL_LIMITS.get(ix) {
                                        c.agent.max_parallel_tools = n;
                                    }
                                },
                            ),
                            cx,
                        ))
                    })
                    .child(setting_row(
                        ::djg_l10n::t!("超限前先裁剪长工具输出"),
                        ::djg_l10n::t!("上下文超限时先保留超长工具输出的首尾再重试，避免立刻触发整轮摘要压缩"),
                        Switch::new("overflow-prune-outputs").checked(agent.overflow_prune_tool_outputs).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.agent.overflow_prune_tool_outputs = on);
                            }
                        }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("压缩后保留近期用户原话"),
                        ::djg_l10n::t!("摘要覆盖本回合较早的用户指令时，在预算内补回用户原话，防止需求细节丢失"),
                        Switch::new("retain-recent-users")
                            .checked(agent.retain_recent_users_after_compaction)
                            .on_change({
                                let model = model.clone();
                                move |on, window, cx| {
                                    let on = *on;
                                    update_config(&model, window, cx, move |c| {
                                        c.agent.retain_recent_users_after_compaction = on;
                                    });
                                }
                            }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("回合结束时提交已就绪后台摘要"),
                        ::djg_l10n::t!("自然结束且达到阈值时直接提交已完成的后台摘要，不额外调用模型"),
                        Switch::new("commit-ready-summary")
                            .checked(agent.commit_ready_summary_on_stop)
                            .on_change({
                                let model = model.clone();
                                move |on, window, cx| {
                                    let on = *on;
                                    update_config(&model, window, cx, move |c| {
                                        c.agent.commit_ready_summary_on_stop = on;
                                    });
                                }
                            }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("回合结束前处理系统通知"),
                        ::djg_l10n::t!("回合准备结束时优先消费待处理的系统通知（不抢占用户排队消息）"),
                        Switch::new("drain-system-mail")
                            .checked(agent.drain_system_mail_before_stop)
                            .on_change({
                                let model = model.clone();
                                move |on, window, cx| {
                                    let on = *on;
                                    update_config(&model, window, cx, move |c| {
                                        c.agent.drain_system_mail_before_stop = on;
                                    });
                                }
                            }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("工具调用被截断时"),
                        agent.truncated_tool_calls.description(),
                        pick(
                            "seg-truncated-calls",
                            TruncatedToolCallsPolicy::ALL.iter().map(|p| p.label().to_string()).collect(),
                            TruncatedToolCallsPolicy::ALL
                                .iter()
                                .position(|p| *p == agent.truncated_tool_calls)
                                .unwrap_or(0),
                            |c, ix| c.agent.truncated_tool_calls = TruncatedToolCallsPolicy::ALL[ix],
                        ),
                        cx,
                    ))
            })
            .child({
                use djg_core::memory::MemoryMode;
                let modes = [MemoryMode::Off, MemoryMode::ReadOnly, MemoryMode::Suggest, MemoryMode::Explicit, MemoryMode::AutoSaveExplicit];
                let selected = modes.iter().position(|v| *v == config.memory.project_default).unwrap_or(2);
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("项目记忆默认设置"),
                        ::djg_l10n::t!("项目和会话可各自收紧范围。自动保存只接受明确要求记住的项目约定。"),
                        pick("memory-default", modes.map(|m| m.label().to_owned()).to_vec(), selected,
                            |c, ix| c.memory.project_default = [MemoryMode::Off, MemoryMode::ReadOnly, MemoryMode::Suggest,
                                MemoryMode::Explicit, MemoryMode::AutoSaveExplicit][ix]), cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("读取全局偏好"),
                        ::djg_l10n::t!("在不同项目和全局任务中使用你保存的个人偏好。"),
                        Switch::new("global-memory").checked(config.memory.global_enabled).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.memory.global_enabled = on);
                            }
                        }), cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("允许向云端发送全局偏好"),
                        ::djg_l10n::t!("启用后，下面的偏好可能随对话发给所选的云端模型。"),
                        Switch::new("global-memory-cloud").checked(config.memory.global_cloud).on_change({
                            let model = model.clone();
                            move |on, window, cx| {
                                let on = *on;
                                update_config(&model, window, cx, move |c| c.memory.global_cloud = on);
                            }
                        }), cx,
                    ))
                    .child(hint(::djg_l10n::t!("每行填写一条全局偏好，最多 20 条。请勿写入凭据或项目资料。"), cx))
                    .child(Textarea::new(&self.global_preferences))
                    .child(Button::new("save-global-memory").small().outline().label(::djg_l10n::t!("保存全局偏好")).on_click({
                        let editor = self.global_preferences.clone();
                        let model = model.clone();
                        move |_, window, cx| {
                            let text = editor.read(cx).value().to_string();
                            let items = text.lines().filter(|s| !s.trim().is_empty())
                                .map(djg_core::memory::clean_memory_text).collect::<Result<Vec<_>, _>>();
                            match items {
                                Ok(items) => match model.read(cx).core.workbench.save_global_preferences(&items) {
                                    Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("已保存")),
                                    Err(e) => kit::fail(window, cx, e),
                                },
                                Err(e) => kit::fail(window, cx, e),
                            }
                        }
                    }))
            })
            .child(
                card(cx).child(setting_row(
                    ::djg_l10n::t!("子任务角色"),
                    ::djg_l10n::t!(
                        "主任务派生子任务时可以选一个角色：说明、能用的工具、是不是只读，以及步数、用量和层数上限。{summary}";
                        summary: roles_summary
                    ),
                    Button::new("manage-roles").small().outline().label(::djg_l10n::t!("管理角色…")).on_click({
                        let model = model.clone();
                        move |_, window, cx| crate::roles_manager::open(model.clone(), window, cx)
                    }),
                    cx,
                )),
            )
            .child(
                card(cx).child(setting_row(
                    ::djg_l10n::t!("独立工作目录"),
                    ::djg_l10n::t!(
                        "新对话可以放进 Git 工作树：专用分支加专用目录，几个任务改同一个文件互不覆盖。关掉只是输入框里不再提供这个选项，已经建好的目录照常管理，也不会被删除。"
                    ),
                    Switch::new("worktree-enabled").checked(config.worktree.enabled).on_change({
                        let model = model.clone();
                        move |on, window, cx| {
                            let on = *on;
                            update_config(&model, window, cx, move |c| c.worktree.enabled = on)
                        }
                    }),
                    cx,
                )),
            )
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("自定义指令")))
                    .child(hint(
                        ::djg_l10n::t!("追加到系统提示末尾，对所有会话生效。改动会让提示缓存重新建立一次。"),
                        cx,
                    ))
                    .child(Textarea::new(&self.instructions))
                    .child(
                        h_flex()
                            .gap_3()
                            .items_center()
                            .child({
                                let this = this.clone();
                                Button::new("save-instructions")
                                    .primary()
                                    .small()
                                    .label(::djg_l10n::t!("保存"))
                                    .on_click(move |_, window, cx| {
                                        this.update(cx, |this, cx| {
                                            let text = this.instructions.read(cx).value().to_string();
                                            this.edit(window, cx, move |c| c.agent.custom_instructions = text);
                                            kit::ok(window, cx, ::djg_l10n::t!("已保存"));
                                        })
                                    })
                            })
                            .child(note(
                                ::djg_l10n::t!(
                                    "项目里的 AGENTS.md / CLAUDE.md 与全局文件 {} 也会被读取。",
                                    kit::tilde(&global)
                                ),
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    fn about_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let (home, sessions, workspace, log_file) = {
            let m = self.model.read(cx);
            (
                m.core.paths.home.clone(),
                m.core.paths.sessions_dir(),
                m.global_dir(),
                m.core.paths.logs_dir().join("dajieguo.log"),
            )
        };
        let version = env!("CARGO_PKG_VERSION");
        let this = cx.entity();
        let harness = self.model.read(cx).core.harness.clone();
        let scheduling_ok = self.model.read(cx).core.schedules.storage_error().is_none();
        let diagnostics = format!(
            "Dajieguo {}\nOS: {}\nArchitecture: {}\nSandbox available: {}\nConversation storage healthy: {}\nScheduler storage healthy: {}\n",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            harness.sandbox().available(),
            harness.storage_warning().is_none(),
            scheduling_ok,
        );
        let export_home = home.clone();
        let auto_check = updates::auto_check(&self.model, cx);
        v_flex()
            .gap_4()
            .child(
                h_flex().gap_4().items_center().child(img("brand/icon.png").size(px(72.)).flex_shrink_0()).child(
                    v_flex()
                        .gap_0p5()
                        .child(div().text_xl().font_semibold().child(djg_l10n::app_name()))
                        .child(hint(::djg_l10n::t!("版本 {version} · 本地 AI 编程工作台"; version: version), cx)),
                ),
            )
            .child(card(cx).child(setting_row(
                ::djg_l10n::t!("离线演示"),
                ::djg_l10n::t!(
                    "不需要密钥：在临时文件夹里让模拟模型改一个文件，走一遍拒绝、批准和恢复。不联网，关掉就删除。"
                ),
                {
                    let model = self.model.clone();
                    Button::new("open-demo")
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("打开演示"))
                        .on_click(move |_, window, cx| crate::demo::open(model.clone(), window, cx))
                },
                cx,
            )))
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("更新")))
                    .child(setting_row(
                        ::djg_l10n::t!("检查更新"),
                        if cfg!(target_os = "macos") {
                            ::djg_l10n::t!("新版本由官网发布；更新包带有签名，验证通过才会安装")
                        } else {
                            ::djg_l10n::t!("新版本由官网发布；发现新版本时带你去官网的下载页，装上就是升级")
                        },
                        Button::new("check-updates")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("检查更新"))
                            .on_click(|_, _, cx| updates::check(cx)),
                        cx,
                    ))
                    .when_some(auto_check, |this_card, on| {
                        let this = this.clone();
                        let model = self.model.clone();
                        this_card.child(setting_row(
                            ::djg_l10n::t!("自动检查更新"),
                            if cfg!(target_os = "macos") {
                                ::djg_l10n::t!("每天检查一次；发现新版本时先问你，不会自己安装")
                            } else {
                                ::djg_l10n::t!("启动时检查，之后每天一次；发现新版本时先问你，不会自己安装")
                            },
                            Switch::new("auto-check-updates").checked(on).on_change(move |on, _, cx| {
                                updates::set_auto_check(&model, cx, *on);
                                this.update(cx, |_, cx| cx.notify());
                            }),
                            cx,
                        ))
                    })
                    .when(auto_check.is_none(), |this_card| {
                        this_card.child(hint(
                            ::djg_l10n::t!(
                                "这是开发版（不是从安装包启动的），没有自动更新。要用最新版，请到官网下载。"
                            ),
                            cx,
                        ))
                    }),
            )
            .child(
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("数据目录"),
                        ::djg_l10n::t!("配置、凭据、技能都在这里"),
                        h_flex().gap_3().items_center().child(mono(kit::tilde(&home), cx).text_xs()).child(
                            Button::new("reveal-home").small().outline().label(kit::reveal_label()).on_click(
                                move |_, _, cx| {
                                    cx.reveal_path(&home);
                                },
                            ),
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("全局任务成果"),
                        ::djg_l10n::t!("清理会话或卸载前，请备份这个目录及自定义项目目录。"),
                        Button::new("reveal-workspace")
                            .small()
                            .outline()
                            .label(kit::reveal_label())
                            .on_click(move |_, _, cx| cx.reveal_path(&workspace)),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("会话记录"),
                        ::djg_l10n::t!("每个会话一个文件，追加写入，可随时备份或删除"),
                        mono(kit::tilde(&sessions), cx).text_xs(),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("诊断摘要"),
                        ::djg_l10n::t!("仅包含版本、系统和组件状态。"),
                        Button::new("export-diagnostics").small().outline().label(::djg_l10n::t!("预览导出")).on_click(
                            move |_, window, cx| {
                                let (diagnostics, export_home) = (diagnostics.clone(), export_home.clone());
                                kit::confirm(
                                    window,
                                    cx,
                                    ::djg_l10n::t!("导出诊断摘要？"),
                                    diagnostics.clone(),
                                    ::djg_l10n::t!("导出"),
                                    false,
                                    move |window, cx| {
                                        kit::save_text(
                                            &export_home,
                                            "dajieguo-diagnostics.txt",
                                            diagnostics.clone(),
                                            window,
                                            cx,
                                        );
                                    },
                                );
                            },
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("运行日志"),
                        ::djg_l10n::t!("程序出了问题时，原因会记在这里"),
                        Button::new("reveal-log").small().outline().label(kit::reveal_label()).on_click(
                            move |_, _, cx| {
                                cx.reveal_path(&log_file);
                            },
                        ),
                        cx,
                    )),
            )
            .child(
                card(cx).child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new("feedback")
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("问题反馈"))
                                .on_click(|_, _, cx| cx.open_url("https://dajieguo.dev/help#contact")),
                        )
                        .child(
                            Button::new("link-help")
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("使用指南"))
                                .on_click(|_, _, cx| cx.open_url(links::HELP)),
                        )
                        .child(
                            Button::new("link-site")
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("官网"))
                                .on_click(|_, _, cx| cx.open_url(links::SITE)),
                        )
                        .child(
                            Button::new("link-privacy")
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("隐私说明"))
                                .on_click(|_, _, cx| cx.open_url(links::PRIVACY)),
                        )
                        .child(
                            Button::new("link-licenses")
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("开源许可"))
                                .on_click(|_, _, cx| links::open_licenses(cx)),
                        ),
                ),
            )
            .into_any_element()
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_inputs(window, cx);
        let this = cx.entity();
        let is_work = self.model.read(cx).is_work_mode();
        if !self.tab.visible(is_work) {
            self.tab = SettingsTab::General;
        }
        let tab = self.tab;
        if tab == SettingsTab::Computer {
            self.panel.seen = Some(Instant::now());
            self.computer_poll(window, cx);
        }
        if tab == SettingsTab::Storage {
            self.open_storage(window, cx);
        }
        if tab == SettingsTab::Skills {
            self.open_skills(window, cx);
        }
        if tab == SettingsTab::NetworkMonitor && self.netmon.is_none() {
            self.netmon = Some(cx.new(|cx| NetworkMonitor::new(self.model.clone(), window, cx)));
        }
        // 透明监控内部有自己的滚动列表和详情区，直接铺满右侧，不再套外层的整体滚动与限宽
        let full_height = tab == SettingsTab::NetworkMonitor;
        let content = match tab {
            SettingsTab::Models => self.models_tab(cx),
            SettingsTab::Gateway => self.gateway_tab(cx),
            SettingsTab::Pricing => self.pricing_tab(cx),
            SettingsTab::General => self.general_tab(cx),
            SettingsTab::Permissions => self.permissions_tab(cx),
            SettingsTab::Computer => self.computer_tab(cx),
            SettingsTab::Schedules => schedules::tab(&self.model, cx),
            SettingsTab::Agent => self.agent_tab(cx),
            SettingsTab::Community => self.community_tab(cx),
            SettingsTab::Skills => self.skills_tab(cx),
            SettingsTab::Mcp => self.mcp_tab(cx),
            SettingsTab::NetworkMonitor => self.netmon.as_ref().unwrap().clone().into_any_element(),
            SettingsTab::Storage => self.storage_tab(cx),
            SettingsTab::Account => self.account_tab(window, cx),
            SettingsTab::About => self.about_tab(cx),
        };
        let theme = cx.theme();

        // 整个设置是弹出的模态框里的内容：左边页签，右边内容，右上角关闭。
        // 不画整块背景色：模态框的圆角由外面的对话框负责，这里只画线与悬停色，免得方角戳出圆角。
        h_flex()
            .size_full()
            .relative()
            .child(
                v_flex()
                    .id("settings-navigation")
                    .overflow_y_scroll()
                    .w(px(210.))
                    .h_full()
                    .flex_shrink_0()
                    .gap_0p5()
                    .px_3()
                    .pt_6()
                    .pb_4()
                    .border_r_1()
                    .border_color(theme.border)
                    .child(div().px_2p5().pb_2().text_lg().font_semibold().child(::djg_l10n::t!("设置")))
                    // 电脑操作只有 macOS 有
                    .children(SettingsTab::ALL.iter().filter(|t| t.visible(is_work)).map(|t| {
                        let t = *t;
                        let this = this.clone();
                        h_flex()
                            .id(("settings-tab", t as usize))
                            .w_full()
                            .h(px(34.))
                            .flex_shrink_0()
                            .gap_2()
                            .px_2p5()
                            .items_center()
                            .rounded(px(8.))
                            .cursor_pointer()
                            .text_sm()
                            .when(t == tab, |this| {
                                this.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground).font_medium()
                            })
                            .when(t != tab, |this| this.hover(|style| style.bg(theme.muted.opacity(0.7))))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| {
                                    this.select(t, cx);
                                    if t == SettingsTab::Account {
                                        this.start_account_devices_refresh(window, cx);
                                    }
                                });
                            })
                            .child(Icon::new(t.icon()).size_4().flex_shrink_0())
                            .child(div().flex_1().min_w_0().truncate().child(t.label()))
                    })),
            )
            .child(if full_height {
                // 顶部留出关闭按钮的位置
                div().flex_1().min_w_0().h_full().pt_10().overflow_hidden().child(content).into_any_element()
            } else {
                div()
                    .id(("settings-scroll", tab as usize))
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_y_scrollbar()
                    .child(div().w_full().flex().justify_center().child(
                        // 右边多留一些：右上角的关闭按钮压在这一带上，别和各页标题行右端的按钮撞在一起
                        v_flex().w_full().max_w(px(1100.)).pl_8().pr_12().py_6().child(content),
                    ))
                    .into_any_element()
            })
            .child(
                div().absolute().top_3().right_3().child(
                    Button::new("settings-close")
                        .ghost()
                        .small()
                        .icon(IconName::Close)
                        .tooltip(::djg_l10n::t!("关闭（Esc）"))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}

/// 弹出系统的选文件夹对话框，选中的文件夹成为全局任务的默认工作文件夹。
fn pick_global_dir(model: Entity<Model>, cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(::djg_l10n::t!("选择全局任务的工作文件夹").into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(paths))) = picked.await
            && let Some(path) = paths.into_iter().next()
            && let Err(e) = model.update(cx, |m, cx| m.set_global_dir(Some(path), cx))
        {
            log::warn!("{e}");
        }
    })
    .detach();
}

// ---- 配置读写 ---------------------------------------------------------------------------------

/// 改配置并保存；失败给出提示。改完让界面重取一遍 Provider 清单。
pub fn update_config(model: &Entity<Model>, window: &mut Window, cx: &mut App, f: impl FnOnce(&mut Config)) {
    let saved = model.read(cx).core.config.update(f);
    match saved {
        Ok(()) => model.update(cx, |m, cx| m.config_changed(cx)),
        Err(e) => kit::fail(window, cx, ::djg_l10n::t!("保存设置失败：{e}"; e: e)),
    }
}

/// 把一批模型并进某个 Provider 的列表：已有的保留，用户改过的元数据不动，只更新服务端这次报的输出上限
/// （这次没报就留着上次的）。
pub(crate) fn merge_models(
    model: &Entity<Model>,
    id: &str,
    fetched: Vec<ModelInfo>,
    window: &mut Window,
    cx: &mut App,
) {
    let id = id.to_string();
    let existing = model.read(cx).core.config.effective_entry(&id).map(|e| e.models).unwrap_or_default();
    let mut merged = existing;
    for info in fetched {
        match merged.iter_mut().find(|m| m.id == info.id) {
            Some(known) => {
                known.listed_max_output_tokens = info.listed_max_output_tokens.or(known.listed_max_output_tokens)
            }
            None => merged.push(info),
        }
    }
    update_config(model, window, cx, move |c| {
        c.providers.entry(id).or_default().models = merged;
    });
}

/// 添加预设服务商后异步拉取模型列表并合并进配置；任务挂在 Model 上，弹窗关闭后照常跑完。
pub(crate) fn fetch_provider_models(model: &Entity<Model>, id: &str, window: &Window, cx: &mut App) {
    let Ok(future) = probe_models(model, id, cx) else { return };
    let model_ent = model.clone();
    let id = id.to_string();
    let window_handle = window.window_handle();
    model.update(cx, |_, mcx| {
        mcx.spawn(async move |_, cx| {
            if let Ok(models) = future.await
                && !models.is_empty()
            {
                let _ = window_handle.update(cx, |_, window, cx| {
                    merge_models(&model_ent, &id, models, window, cx);
                });
            }
        })
        .detach();
    });
}

/// 向服务商拉模型列表（在 tokio 运行时里发请求）。
fn probe_models(
    model: &Entity<Model>,
    id: &str,
    cx: &App,
) -> Result<impl Future<Output = Result<Vec<ModelInfo>, String>> + 'static, String> {
    let m = model.read(cx);
    let provider = m.provider(id).cloned().ok_or_else(|| ::djg_l10n::t!("找不到这个服务商").to_string())?;
    let adapter = m
        .core
        .harness
        .adapter(&provider.protocol)
        .ok_or_else(|| ::djg_l10n::t!("不支持的协议「{}」", provider.protocol))?;
    let handle =
        m.core.harness.runtime().spawn(async move { adapter.list_models(&provider).await.map_err(|e| e.to_string()) });
    Ok(async move { handle.await.map_err(|e| e.to_string())? })
}

// ---- 模型的上下文与输出 -------------------------------------------------------------------------

/// 模型标签上「上下文 / 输出」两个数；输出上限显示实际会用的那个（服务端报的、填的、估的或默认的）。
fn limits_text(info: &ModelInfo) -> String {
    let output = kit::tokens(u64::from(output_limit(Some(info), &info.id).tokens()));
    match info.context_window {
        Some(context) => {
            ::djg_l10n::t!("上下文 {context} · 输出 {output}"; context: kit::tokens(context), output: output)
        }
        None => ::djg_l10n::t!("输出 {output}"; output: output),
    }
}

/// 输入框里的 token 数：留空是 `Ok(None)`；「200000」「200k」「1.5M」都认，别的写法是 `Err`。
/// 上下文窗口和最大输出都用它：两个数都不会超过 u32。
fn parse_tokens(text: &str) -> Result<Option<u32>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let (number, scale) = match text.chars().last() {
        Some('k' | 'K') => (&text[..text.len() - 1], 1_000.),
        Some('m' | 'M') => (&text[..text.len() - 1], 1_000_000.),
        _ => (text, 1.),
    };
    number
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n > 0.)
        .map(|n| (n * scale).round())
        .filter(|n| *n <= f64::from(u32::MAX))
        .map(|n| Some(n as u32))
        .ok_or(())
}

/// 一个模型的上下文窗口与最大输出：填的数记在模型上，留空就交给应用自己定。
struct ModelLimits {
    model: Entity<Model>,
    provider: String,
    id: String,
    /// 服务端的模型列表报的输出上限：它不随输入框变，开着对话框时「现在用的是」按它算。
    listed: Option<u32>,
    context: Entity<InputState>,
    output: Entity<InputState>,
}

fn model_limits_dialog(model: Entity<Model>, provider: &str, info: ModelInfo, window: &mut Window, cx: &mut App) {
    let form = cx.new(|cx| ModelLimits::new(model, provider, info, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let submit = form.clone();
        dialog
            .title(::djg_l10n::t!("模型设置"))
            .w(px(520.))
            .on_ok(move |_, window, cx| {
                submit.update(cx, |form, cx| form.submit(window, cx));
                false
            })
            .child(form.clone())
    });
}

impl ModelLimits {
    fn new(model: Entity<Model>, provider: &str, info: ModelInfo, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let shown = |n: Option<u64>| n.map(|n| n.to_string()).unwrap_or_default();
        let context = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(::djg_l10n::t!("留空：用默认值"))
                .default_value(shown(info.context_window))
        });
        let output = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(::djg_l10n::t!("留空：服务端报的，否则按模型名估，再不行用默认值"))
                .default_value(shown(info.max_output_tokens.map(u64::from)))
        });
        Self {
            model,
            provider: provider.to_string(),
            id: info.id.clone(),
            listed: info.listed_max_output_tokens,
            context,
            output,
        }
    }

    /// 两个输入框现在对应的数，以及按它们算出来会生效的上下文与输出上限各自的来源。
    fn effective(&self, cx: &App) -> Result<(u64, &'static str, OutputLimit), ()> {
        let context = parse_tokens(&self.context.read(cx).value())?;
        let output = parse_tokens(&self.output.read(cx).value())?;
        let mut probe = ModelInfo::new(&self.id);
        probe.max_output_tokens = output;
        probe.listed_max_output_tokens = self.listed;
        let (context, context_source) = match context {
            Some(context) => (u64::from(context), ::djg_l10n::t!("你填的")),
            None => (self.model.read(cx).core.harness.settings().default_context_window, ::djg_l10n::t!("默认值")),
        };
        Ok((context, context_source, output_limit(Some(&probe), &self.id)))
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let context = match parse_tokens(&self.context.read(cx).value()) {
            Ok(context) => context,
            Err(()) => {
                kit::warn(window, cx, ::djg_l10n::t!("上下文窗口要填一个 token 数，例如 200000、200k 或 1.5M"));
                return;
            }
        };
        let output = match parse_tokens(&self.output.read(cx).value()) {
            Ok(output) => output,
            Err(()) => {
                kit::warn(window, cx, ::djg_l10n::t!("最大输出要填一个 token 数，例如 256000、256k 或 1.5M"));
                return;
            }
        };
        let (provider, id) = (self.provider.clone(), self.id.clone());
        let mut models =
            self.model.read(cx).core.config.effective_entry(&provider).map(|e| e.models).unwrap_or_default();
        if let Some(m) = models.iter_mut().find(|m| m.id == id) {
            m.context_window = context.map(u64::from);
            m.max_output_tokens = output;
        }
        let saved = self.model.read(cx).core.config.update(move |c| {
            c.providers.entry(provider).or_default().models = models;
        });
        if let Err(e) = saved {
            kit::fail(window, cx, ::djg_l10n::t!("保存设置失败：{e}"; e: e));
            return;
        }
        self.model.update(cx, |m, cx| m.config_changed(cx));
        window.close_dialog(cx);
    }
}

impl Render for ModelLimits {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let theme = cx.theme();
        let default_window = self.model.read(cx).core.harness.settings().default_context_window;
        let status = match self.effective(cx) {
            // 现在用的是：按输入框里填的算，保存之后就是这个数
            Ok((context, context_source, limit)) => {
                let (output, output_source) = match limit {
                    OutputLimit::Listed(n) => (u64::from(n), ::djg_l10n::t!("服务端的模型列表报告，以它为准")),
                    OutputLimit::Configured(n) => (u64::from(n), ::djg_l10n::t!("你填的")),
                    OutputLimit::Guessed(n) => (u64::from(n), ::djg_l10n::t!("按模型名估计")),
                    OutputLimit::Default => (u64::from(DEFAULT_MAX_OUTPUT_TOKENS), ::djg_l10n::t!("默认值")),
                };
                note(
                    ::djg_l10n::t!("现在用的是：上下文 {context}（{context_source}）· 输出 {output}（{output_source}）";
                        context: kit::tokens(context), context_source: context_source, output: kit::tokens(output), output_source: output_source),
                    cx,
                )
                .into_any_element()
            }
            Err(()) => div()
                .text_xs()
                .text_color(theme.danger)
                .child(::djg_l10n::t!("填一个 token 数，例如 200000、200k 或 1.5M；留空表示交给应用"))
                .into_any_element(),
        };
        v_flex()
            .gap_3()
            .child(mono(self.id.clone(), cx))
            .child(field(::djg_l10n::t!("上下文窗口（token）"), Input::new(&self.context)))
            .child(field(::djg_l10n::t!("最大输出（token）"), Input::new(&self.output)))
            .child(status)
            .child(note(
                ::djg_l10n::t!(
                    "留空就交给应用：上下文用默认值 {default_window}；输出上限依次取服务端模型列表报告的、按模型名估计的、默认的 {default_output}。设了 Token 预算的任务只按这里填的上限预留，没填的每次请求最多输出 {budget_fallback}。";
                    default_window: kit::tokens(default_window),
                    default_output: kit::tokens(u64::from(DEFAULT_MAX_OUTPUT_TOKENS)),
                    budget_fallback: kit::tokens(u64::from(BUDGET_OUTPUT_FALLBACK))
                ),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("model-limits-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("model-limits-ok")
                            .primary()
                            .label(::djg_l10n::t!("保存"))
                            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.submit(window, cx))),
                    ),
            )
    }
}

// ---- 添加服务商 -------------------------------------------------------------------------------

/// 添加服务商时可选的预设。
fn add_presets() -> Vec<ProviderPreset> {
    presets()
}

struct AddProvider {
    model: Entity<Model>,
    preset: usize,
    /// 接口协议，选预设时带出预设的，也可以自己改。
    protocol: String,
    name: Entity<InputState>,
    base_url: Entity<InputState>,
    website: Entity<InputState>,
    key_env: Entity<InputState>,
    key: Entity<InputState>,
    busy: bool,
    proto_busy: bool,
    proto_status: Option<Result<String, String>>,
}

pub fn add_provider_dialog(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let form = cx.new(|cx| AddProvider::new(model, window, cx));
    let first_open = std::cell::Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first_open.replace(false) {
            form.update(cx, |form, cx| form.name.update(cx, |i, cx| i.focus(window, cx)));
        }
        let submit = form.clone();
        dialog
            .title(::djg_l10n::t!("添加模型服务"))
            .w(px(520.))
            .on_ok(move |_, window, cx| {
                submit.update(cx, |form, cx| form.submit(window, cx));
                false
            })
            .child(form.clone())
    });
}

impl AddProvider {
    fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("显示名称")));
        let base_url = cx.new(|cx| InputState::new(window, cx).placeholder("https://api.example.com/v1"));
        let website = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(::djg_l10n::t!("可选：服务商官网或控制台地址，如 https://platform.example.com"))
        });
        let key_env = cx.new(|cx| {
            InputState::new(window, cx).placeholder(::djg_l10n::t!("可选：从哪个环境变量读取密钥，如 OPENAI_API_KEY"))
        });
        let key = cx.new(|cx| {
            InputState::new(window, cx).masked(true).placeholder(::djg_l10n::t!("API Key（本地服务可留空）"))
        });
        let default_ix = add_presets().iter().position(|p| p.id == "custom").unwrap_or(0);
        let mut form = Self {
            model,
            preset: default_ix,
            protocol: PROTOCOL_OPENAI_CHAT.into(),
            name,
            base_url,
            website,
            key_env,
            key,
            busy: false,
            proto_busy: false,
            proto_status: None,
        };
        form.apply_preset(default_ix, window, cx);
        form
    }

    fn apply_preset(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.preset = ix;
        self.proto_status = None;
        let Some(preset) = add_presets().into_iter().nth(ix) else { return };
        self.protocol = preset.protocol.to_string();
        let (name, url, site, env) = if preset.id == "custom" {
            (String::new(), String::new(), String::new(), String::new())
        } else {
            (
                preset.name.to_string(),
                preset.base_url.to_string(),
                preset.website.to_string(),
                preset.api_key_env.to_string(),
            )
        };
        self.name.update(cx, |i, cx| i.set_value(name, window, cx));
        self.base_url.update(cx, |i, cx| i.set_value(url, window, cx));
        self.website.update(cx, |i, cx| i.set_value(site, window, cx));
        self.key_env.update(cx, |i, cx| i.set_value(env, window, cx));
        cx.notify();
    }

    fn detect_protocol(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.proto_busy {
            return;
        }
        let url = self.base_url.read(cx).value().trim().trim_end_matches('/').to_string();
        if url.is_empty() {
            kit::warn(window, cx, ::djg_l10n::t!("先填写接口地址"));
            return;
        }
        let key = self.key.read(cx).value().trim().to_string();
        let local = djg_plugins::is_local_model_url(&url);
        let p = ProviderConfig {
            id: "detect-protocol".to_string(),
            name: self.name.read(cx).value().trim().to_string(),
            protocol: self.protocol.clone(),
            base_url: url,
            api_key: (!key.is_empty()).then_some(key),
            api_key_env: None,
            headers: Default::default(),
            model_headers: Default::default(),
            keys: Vec::new(),
            models: Vec::new(),
            quirks: Default::default(),
            local,
        };
        let (config, runtime) = {
            let m = self.model.read(cx);
            (m.core.config.clone(), m.core.harness.runtime().clone())
        };
        self.proto_busy = true;
        self.proto_status = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let out =
                cx.background_executor()
                    .spawn(async move {
                        runtime.block_on(djg_plugins::protocol_detect::detect_provider_protocols(config, &p))
                    })
                    .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.proto_busy = false;
                this.proto_status = match out {
                    Ok(det) => {
                        let installed = this.model.read(cx).core.harness.protocols();
                        let det = protocol::filter_installed(det, &installed);
                        let cur = this.protocol.clone();
                        match det.preferred(&cur).cloned() {
                            Some(pref) => {
                                let names = protocol::supported_names(&det.protocol_ids());
                                let chosen = protocol_label(&pref.protocol).to_string();
                                this.protocol = pref.protocol.clone();
                                let cur_url = this.base_url.read(cx).value().trim().trim_end_matches('/').to_string();
                                if pref.base_url != cur_url {
                                    let nb = pref.base_url.clone();
                                    this.base_url.update(cx, |i, cx| i.set_value(nb, window, cx));
                                }
                                Some(Ok(::djg_l10n::t!(
                                    "支持：{supported}；已选 {chosen}";
                                    supported: names,
                                    chosen: chosen
                                )))
                            }
                            None => {
                                Some(Err(::djg_l10n::t!("未检测到支持的推理协议，请检查接口地址、密钥权限或模型分组")
                                    .to_string()))
                            }
                        }
                    }
                    Err(e) => Some(Err(e)),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let name = self.name.read(cx).value().trim().to_string();
        let url = self.base_url.read(cx).value().trim().trim_end_matches('/').to_string();
        let raw_website = self.website.read(cx).value().to_string();
        let env = self.key_env.read(cx).value().trim().to_string();
        let key = self.key.read(cx).value().trim().to_string();
        if name.is_empty() || url.is_empty() {
            kit::warn(window, cx, ::djg_l10n::t!("名称和接口地址都要填"));
            return;
        }
        if !url.starts_with("http://") && !url.starts_with("https://") {
            kit::warn(window, cx, ::djg_l10n::t!("接口地址要以 http:// 或 https:// 开头"));
            return;
        }
        let website = match normalize_website_url(&raw_website) {
            Ok(w) => w,
            Err(msg) => {
                kit::warn(window, cx, msg);
                return;
            }
        };
        let preset = add_presets().into_iter().nth(self.preset);

        // 取一个没被占用的 id
        let base: String = match &preset {
            Some(p) if p.id != "custom" => p.id.to_string(),
            _ => {
                let slug: String = name
                    .to_lowercase()
                    .chars()
                    .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                    .collect::<String>()
                    .trim_matches('-')
                    .to_string();
                if slug.is_empty() { "custom".to_string() } else { slug }
            }
        };
        let taken: Vec<String> = self.model.read(cx).providers().iter().map(|p| p.id.clone()).collect();
        let mut id = base.clone();
        let mut n = 2;
        while taken.contains(&id) {
            id = format!("{base}-{n}");
            n += 1;
        }

        // 聊天补全协议才有这两个兼容开关；换成别的协议就不带
        if self.model.read(cx).core.harness.adapter(&self.protocol).is_none() {
            kit::warn(window, cx, ::djg_l10n::t!("未安装模型协议：{}", self.protocol));
            return;
        }
        let chat_quirks = self.protocol == PROTOCOL_OPENAI_CHAT;
        let defaults = preset.as_ref().map(preset_entry).unwrap_or_default();
        let entry = ProviderEntry {
            name: Some(name),
            protocol: Some(self.protocol.to_string()),
            base_url: Some(url),
            website,
            api_key_env: (!env.is_empty()).then_some(env),
            models: defaults.models,
            send_reasoning: preset.as_ref().filter(|_| chat_quirks).map(|p| p.send_reasoning),
            thinking_param: preset.as_ref().filter(|_| chat_quirks).map(|p| p.thinking_param),
            stream_usage: defaults.stream_usage,
            max_tokens_field: defaults.max_tokens_field,
            ..Default::default()
        };
        let new_id = id.clone();
        let saved = self.model.read(cx).core.config.update(move |c| {
            c.providers.insert(new_id, entry);
        });
        if let Err(e) = saved {
            kit::fail(window, cx, ::djg_l10n::t!("保存失败：{e}"; e: e));
            return;
        }
        if !key.is_empty()
            && let Err(e) = self.model.read(cx).core.config.credentials().set(&id, &key)
        {
            kit::fail(window, cx, ::djg_l10n::t!("保存密钥失败：{e}"; e: e));
        }
        self.model.update(cx, |m, cx| m.config_changed(cx));

        // 顺手把模型列表拉下来；拉不到也不影响添加
        self.busy = true;
        cx.notify();
        let model = self.model.clone();
        let future = probe_models(&model, &id, cx);
        cx.spawn_in(window, async move |this, cx| {
            let fetched = match future {
                Ok(f) => f.await,
                Err(e) => Err(e),
            };
            let _ = this.update_in(cx, |this, window, cx| {
                match fetched {
                    Ok(models) if !models.is_empty() => {
                        let count = models.len();
                        merge_models(&this.model, &id, models, window, cx);
                        kit::ok(window, cx, ::djg_l10n::t!("已添加，获取到 {count} 个模型"; count: count));
                    }
                    Ok(_) => kit::warn(window, cx, ::djg_l10n::t!("已添加，但服务商没有返回模型，可以手动添加模型 ID")),
                    Err(e) => kit::warn(window, cx, ::djg_l10n::t!("已添加，但获取模型列表失败：{e}"; e: e)),
                }
                this.busy = false;
                window.close_dialog(cx);
            });
        })
        .detach();
    }
}

/// 接口地址输入框上方的提示：这个协议的地址该怎么写。
fn protocol_hint(protocol: &str) -> &'static str {
    match protocol {
        PROTOCOL_OPENAI_RESPONSES => ::djg_l10n::t!("写到 /v1 为止，请求发往 /responses"),
        PROTOCOL_ANTHROPIC => ::djg_l10n::t!("写到域名即可，请求发往 /v1/messages"),
        PROTOCOL_GEMINI => ::djg_l10n::t!("写到 /v1beta 为止"),
        PROTOCOL_OPENAI_CHAT => ::djg_l10n::t!("写到 /v1 为止，请求发往 /chat/completions"),
        _ => ::djg_l10n::t!("按协议插件的说明填写"),
    }
}

impl Render for AddProvider {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let all = add_presets();
        let current = all.get(self.preset).map(|p| p.name).unwrap_or(::djg_l10n::t!("选择预设"));
        let preset_pick = {
            let this = this.clone();
            let names: Vec<&'static str> = all.iter().map(|p| p.name).collect();
            let selected = self.preset;
            Button::new("preset-pick").outline().w_full().label(current).dropdown_caret(true).dropdown_menu(
                move |menu, _, _| {
                    let mut menu = menu.min_w(px(300.));
                    for (ix, name) in names.iter().enumerate() {
                        let this = this.clone();
                        menu = menu.item(PopupMenuItem::new(*name).checked(ix == selected).on_click(
                            move |_, window, cx| this.update(cx, |this, cx| this.apply_preset(ix, window, cx)),
                        ));
                    }
                    menu
                },
            )
        };
        let protocol_pick = {
            let this = this.clone();
            let selected = self.protocol.clone();
            let mut installed = self.model.read(cx).core.harness.protocols();
            let builtins = protocols();
            installed.sort_by_key(|name| builtins.iter().position(|(id, _, _)| id == name).unwrap_or(usize::MAX));
            Button::new("protocol-pick")
                .outline()
                .w_full()
                .label(protocol_label(&selected).to_string())
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.min_w(px(300.));
                    for id in installed.iter().cloned() {
                        let label = protocol_label(&id).to_string();
                        let this = this.clone();
                        menu =
                            menu.item(PopupMenuItem::new(label).checked(id == selected).on_click(move |_, _, cx| {
                                this.update(cx, |this, cx| {
                                    this.protocol = id.clone();
                                    cx.notify();
                                })
                            }));
                    }
                    menu
                })
        };
        v_flex()
            .gap_3()
            .child(field(::djg_l10n::t!("预设"), preset_pick))
            .child(field(
                ::djg_l10n::t!("接口协议"),
                v_flex()
                    .gap_2()
                    .child(h_flex().gap_2().child(div().flex_1().child(protocol_pick)).child({
                        let this = this.clone();
                        Button::new("detect-add-protocol")
                            .outline()
                            .label(::djg_l10n::t!("检测协议"))
                            .loading(self.proto_busy)
                            .disabled(self.proto_busy)
                            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.detect_protocol(window, cx)))
                    }))
                    .children(self.proto_status.as_ref().map(|r| match r {
                        Ok(text) => div().text_xs().text_color(cx.theme().muted_foreground).child(text.clone()),
                        Err(text) => div().text_xs().text_color(cx.theme().danger).child(text.clone()),
                    })),
            ))
            .child(field(::djg_l10n::t!("名称"), Input::new(&self.name)))
            .child(field(::djg_l10n::t!("接口地址（{}）", protocol_hint(&self.protocol)), Input::new(&self.base_url)))
            .child(field(::djg_l10n::t!("官网地址（可选）"), Input::new(&self.website)))
            .child(field(::djg_l10n::t!("密钥环境变量"), Input::new(&self.key_env)))
            .child(field("API Key", Input::new(&self.key)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("add-provider-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("add-provider-ok")
                            .primary()
                            .label(::djg_l10n::t!("添加并获取模型"))
                            .loading(self.busy)
                            .disabled(self.busy)
                            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.submit(window, cx))),
                    ),
            )
    }
}

// ---- 编辑服务商官网 ---------------------------------------------------------------------------

struct ProviderWebsite {
    model: Entity<Model>,
    id: String,
    name: String,
    input: Entity<InputState>,
    preset_default: Option<&'static str>,
}

fn provider_website_dialog(model: Entity<Model>, id: &str, name: &str, window: &mut Window, cx: &mut App) {
    let form = cx.new(|cx| ProviderWebsite::new(model, id, name, window, cx));
    let first_open = std::cell::Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first_open.replace(false) {
            form.update(cx, |form, cx| form.input.update(cx, |i, cx| i.focus(window, cx)));
        }
        let submit = form.clone();
        dialog
            .title(::djg_l10n::t!("服务商官网"))
            .w(px(480.))
            .on_ok(move |_, window, cx| {
                submit.update(cx, |form, cx| form.submit(window, cx));
                false
            })
            .child(form.clone())
    });
}

impl ProviderWebsite {
    fn new(model: Entity<Model>, id: &str, name: &str, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let current = model.read(cx).core.config.provider_website(id).unwrap_or_default();
        let preset_default = preset_website_url(id);
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(::djg_l10n::t!("输入 https://...（留空则清除官网链接）"))
                .default_value(current)
        });
        Self { model, id: id.to_string(), name: name.to_string(), input, preset_default }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.input.read(cx).value().to_string();
        let normalized = match normalize_website_url(&raw) {
            Ok(w) => w,
            Err(msg) => {
                kit::warn(window, cx, msg);
                return;
            }
        };
        let id = self.id.clone();
        // 对内置预设来说，留空保存为 Some("") 以显式覆盖预设默认官网。
        let stored =
            if normalized.is_none() && self.preset_default.is_some() { Some(String::new()) } else { normalized };
        update_config(&self.model, window, cx, move |c| {
            if let Some(entry) = c.providers.get_mut(&id) {
                entry.website = stored;
            }
        });
        kit::ok(window, cx, ::djg_l10n::t!("已保存官网地址"));
        window.close_dialog(cx);
    }
}

impl Render for ProviderWebsite {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let preview_url = normalize_website_url(&self.input.read(cx).value()).ok().flatten();
        let default_url = self.preset_default;
        v_flex()
            .gap_3()
            .child(hint(
                ::djg_l10n::t!("为「{name}」设置官网或控制台地址，方便在服务商卡片上点击一键打开。"; name: self.name),
                cx,
            ))
            .child(field(::djg_l10n::t!("官网地址"), Input::new(&self.input)))
            .when_some(default_url, |col, url| {
                let this = this.clone();
                col.child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(hint(::djg_l10n::t!("预设默认：{url}"; url: url), cx))
                        .child(
                            Button::new("site-reset-default")
                                .small()
                                .ghost()
                                .label(::djg_l10n::t!("恢复默认"))
                                .on_click(move |_, window, cx| {
                                    this.update(cx, |this, cx| {
                                        this.input.update(cx, |i, cx| i.set_value(url, window, cx));
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .when_some(preview_url, |row, url| {
                        row.child(
                            Button::new("site-preview")
                                .outline()
                                .icon(IconName::ExternalLink)
                                .label(::djg_l10n::t!("打开预览"))
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                    })
                    .child(
                        Button::new("site-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("site-save").primary().label(::djg_l10n::t!("保存")).on_click(
                        move |_, window, cx| {
                            this.update(cx, |this, cx| this.submit(window, cx));
                        },
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};

    use djg_core::{Missing, Outcome, TaskKind};

    use super::{SettingsTab, SettingsView};
    use crate::model::Model;
    use crate::routing_bar::fixture::{llama, llama2, world};
    use crate::testkit::{boot, draw, open};

    /// 每一页都能画出来：布局或绘制里的 panic 会在这里暴露。电脑操作页会去连辅助进程，不在无头测试里画。
    #[gpui_kit::test]
    fn every_settings_page_draws(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        for tab in SettingsTab::ALL.into_iter().filter(|tab| *tab != SettingsTab::Computer) {
            view.update(cx, |view, cx| view.select(tab, cx));
            draw(cx, window);
            cx.run_until_parked();
            draw(cx, window);
        }
    }

    #[gpui_kit::test]
    fn 插件中心逐个展开功能附加插件(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let center = core.community.clone().unwrap();
        center.apply(&center.snapshot(), djg_plugins::community::Action::Enable, "evidence").unwrap();
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        for id in ["evidence", "no-exec", "tdd", "concise"] {
            view.update(cx, |view, cx| {
                view.select(SettingsTab::Community, cx);
                view.community.expanded = Some(id.into());
                cx.notify();
            });
            draw(cx, window);
            cx.run_until_parked();
            draw(cx, window);
        }
    }

    #[gpui_kit::test]
    fn 账号页已登录待配对与已配对状态都能画出来且不触发网络请求(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        core.config.credentials().set("account:refresh_token", "fake-local-session-for-ui-test").unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |view, cx| {
            view.select(SettingsTab::Account, cx);
            // 渲染账号页本身不触发设备请求；设备读取只发生在用户点击标签或登录/刷新按钮之后
            view.account.devices = Some(Vec::new());
        });
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
    }

    /// 模型标签上的「上下文 / 输出」：输出上限显示实际会用的那个数，服务端报的排在填的前面。
    #[test]
    fn 模型标签上的输出上限按优先级显示() {
        use djg_core::ModelInfo;

        use super::{limits_text, parse_tokens};
        use crate::kit::tokens;

        let mut info = ModelInfo::new("m");
        // 填的、服务端都没说：默认的 256k
        assert!(limits_text(&info).contains(&tokens(u64::from(djg_core::DEFAULT_MAX_OUTPUT_TOKENS))));
        info.max_output_tokens = Some(8_192);
        let filled = limits_text(&info);
        assert!(filled.contains(&tokens(8_192)) && !filled.contains(&tokens(64_000)), "{filled}");
        // 服务端的模型列表报了就以它为准
        info.listed_max_output_tokens = Some(64_000);
        let listed = limits_text(&info);
        assert!(listed.contains(&tokens(64_000)) && !listed.contains(&tokens(8_192)), "{listed}");
        info.context_window = Some(1_000_000);
        assert!(limits_text(&info).contains(&tokens(1_000_000)));

        assert_eq!(parse_tokens(""), Ok(None));
        assert_eq!(parse_tokens(" 200k "), Ok(Some(200_000)));
        assert_eq!(parse_tokens("1.5M"), Ok(Some(1_500_000)));
        assert_eq!(parse_tokens("200000"), Ok(Some(200_000)));
        for bad in ["0", "-5", "abc", "k", "inf", "1e300"] {
            assert_eq!(parse_tokens(bad), Err(()), "{bad}");
        }
        assert_eq!(parse_tokens("4294967295"), Ok(Some(u32::MAX)));
    }

    /// 模型设置对话框画得出来（服务端报了的、填错的都画一遍），「现在用的是」按输入框里填的算、服务端报的优先。
    #[gpui_kit::test]
    fn 模型设置对话框画得出来_现在用的是按输入框算(cx: &mut TestAppContext) {
        use djg_core::{ModelInfo, OutputLimit};

        let w = world(cx);
        let mut info = ModelInfo::new("llama3");
        info.context_window = Some(8_000);
        info.listed_max_output_tokens = Some(4_096);
        let (window, form) = open(cx, {
            let model = w.model.clone();
            move |window, cx| cx.new(|cx| super::ModelLimits::new(model, "ollama2", info, window, cx))
        });
        draw(cx, window);
        // 填的比服务端报的大：还是按服务端报的
        let seen = form.read_with(cx, |form, cx| {
            let (context, context_source, limit) = form.effective(cx).unwrap();
            (context, context_source, limit)
        });
        assert_eq!(seen, (8_000, ::djg_l10n::t!("你填的"), OutputLimit::Listed(4_096)));

        cx.update_window(window, |_, window, cx| {
            form.update(cx, |form, cx| {
                form.output.update(cx, |i, cx| i.set_value("abc".to_string(), window, cx));
                assert_eq!(form.effective(cx), Err(()));
            });
        })
        .unwrap();
        draw(cx, window);
    }

    /// 模型设置对话框把填的数记到模型上；「获取模型」只更新服务端报的输出上限，用户填的不动。
    #[gpui_kit::test]
    fn 模型设置对话框保存填的数_获取模型更新服务端报的上限(cx: &mut TestAppContext) {
        use djg_core::{ModelInfo, OutputLimit};
        use djg_plugins::config::output_limit;

        let w = world(cx);
        let model = w.model.clone();
        let (window, _view) = open(cx, {
            let model = model.clone();
            move |window, cx| cx.new(|cx| SettingsView::new(model, window, cx))
        });
        let entry = |w: &crate::routing_bar::fixture::World| w.core.config.effective_entry("ollama2").unwrap().models;

        // 对话框里填什么就记什么
        let info = entry(&w).remove(0);
        cx.update_window(window, |_, window, cx| {
            let form = cx.new(|cx| super::ModelLimits::new(model.clone(), "ollama2", info, window, cx));
            form.update(cx, |form, cx| {
                form.context.update(cx, |i, cx| i.set_value("200k".to_string(), window, cx));
                form.output.update(cx, |i, cx| i.set_value("1.5M".to_string(), window, cx));
                // 「现在用的是」按输入框里填的算
                let (_, context_source, limit) = form.effective(cx).unwrap();
                assert_eq!((context_source, limit), (::djg_l10n::t!("你填的"), OutputLimit::Configured(1_500_000)));
                form.submit(window, cx);
            });
        })
        .unwrap();
        let saved = entry(&w);
        assert_eq!(saved.len(), 1);
        assert_eq!((saved[0].context_window, saved[0].max_output_tokens), (Some(200_000), Some(1_500_000)));

        // 「获取模型」：已有的模型只更新服务端报的输出上限，填的不动；新模型并进来
        let mut fetched = ModelInfo::new("llama3");
        fetched.listed_max_output_tokens = Some(4_096);
        cx.update_window(window, |_, window, cx| {
            super::merge_models(&model, "ollama2", vec![fetched, ModelInfo::new("llama4")], window, cx)
        })
        .unwrap();
        let merged = entry(&w);
        assert_eq!(merged.len(), 2);
        assert_eq!(
            (merged[0].context_window, merged[0].max_output_tokens, merged[0].listed_max_output_tokens),
            (Some(200_000), Some(1_500_000), Some(4_096))
        );
        // 服务端报的排在填的前面
        assert_eq!(output_limit(Some(&merged[0]), "llama3"), OutputLimit::Listed(4_096));
    }

    /// 模型标签上的「支持工具」开关：写进配置，任务路由据此跳过它；手动选它不受影响。
    #[gpui_kit::test]
    fn 模型标签上的支持工具开关写进配置并影响任务路由(cx: &mut TestAppContext) {
        let w = world(cx);
        let model = w.model.clone();
        let (window, view) = open(cx, move |window, cx| cx.new(|cx| SettingsView::new(model, window, cx)));
        view.update(cx, |view, cx| view.select(SettingsTab::Models, cx));
        draw(cx, window);

        let tools = |w: &crate::routing_bar::fixture::World, provider: &str| {
            w.core.config.effective_entry(provider).unwrap().models[0].tools
        };
        assert!(tools(&w, "ollama2"), "every model is assumed to use tools");
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.toggle_tools("ollama2", "llama3", window, cx));
        })
        .unwrap();
        assert!(!tools(&w, "ollama2") && tools(&w, "ollama"), "only that model changed");
        draw(cx, window);

        // 审查任务要用工具：规则里第一个候选 ollama2 被跳过，写明原因；没有影响手动选它
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Review), cx));
        let choice = match w.model.read_with(cx, |m, _| m.route_preview()).unwrap().outcome {
            Ok(Outcome::Chosen(choice)) => *choice,
            other => panic!("expected a choice, got {other:?}"),
        };
        assert_eq!(choice.model, llama());
        assert_eq!(
            (choice.skipped[0].model.clone(), choice.skipped[0].missing.clone()),
            (llama2(), vec![Missing::Tools])
        );
        w.model.update(cx, |m, cx| m.pick_model(llama2(), cx));
        assert_eq!(w.model.read_with(cx, |m, _| m.current_model()), Some(llama2()));

        // 再点一下恢复
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.toggle_tools("ollama2", "llama3", window, cx));
        })
        .unwrap();
        assert!(tools(&w, "ollama2"));
    }

    #[gpui_kit::test]
    fn 设置页可以配置agents_md过大提醒阈值并校验非法输入(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |view, cx| view.select(SettingsTab::Agent, cx));
        draw(cx, window);

        assert_eq!(core.config.get().agent.instruction_warn_kb, 40);

        // 非法输入不覆盖配置
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.instruction_warn_kb.update(cx, |i, cx| i.set_value("abc", window, cx));
                view.save_instruction_warn_kb(window, cx);
            });
        })
        .unwrap();
        assert_eq!(core.config.get().agent.instruction_warn_kb, 40);

        // 改为 64 KB
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.instruction_warn_kb.update(cx, |i, cx| i.set_value("64", window, cx));
                view.save_instruction_warn_kb(window, cx);
            });
        })
        .unwrap();
        assert_eq!(core.config.get().agent.instruction_warn_kb, 64);

        // 改为 0 关闭提醒
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.instruction_warn_kb.update(cx, |i, cx| i.set_value("0", window, cx));
                view.save_instruction_warn_kb(window, cx);
            });
        })
        .unwrap();
        assert_eq!(core.config.get().agent.instruction_warn_kb, 0);
    }

    #[gpui_kit::test]
    fn provider_cards_draw_with_custom_and_preset_websites(cx: &mut TestAppContext) {
        let w = world(cx);
        w.core
            .config
            .update(|c| {
                use djg_plugins::config::{PROTOCOL_OPENAI_CHAT, ProviderEntry};
                c.providers.insert(
                    "deepseek".into(),
                    ProviderEntry {
                        name: Some("DeepSeek".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some("https://api.deepseek.com".into()),
                        ..Default::default()
                    },
                );
                c.providers.insert(
                    "custom-relay".into(),
                    ProviderEntry {
                        name: Some("My Relay".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some("https://relay.example.com/v1".into()),
                        website: Some("https://console.relay.example.com".into()),
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        w.model.update(cx, |m, cx| m.config_changed(cx));
        let model = w.model.clone();
        let (window, view) = open(cx, move |window, cx| cx.new(|cx| SettingsView::new(model, window, cx)));
        view.update(cx, |v, cx| v.select(SettingsTab::Models, cx));
        draw(cx, window);
        assert_eq!(w.core.config.provider_website("deepseek").as_deref(), Some("https://platform.deepseek.com"));
        assert_eq!(
            w.core.config.provider_website("custom-relay").as_deref(),
            Some("https://console.relay.example.com")
        );
    }
}
