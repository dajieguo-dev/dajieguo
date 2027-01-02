use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use chrono::Utc;
use futures::StreamExt;
use parking_lot::{Mutex, RwLock};

use crate::agent::{Agent, Inbound, QueuedMessage};
use crate::billing::{RequestLedger, RequestReceipt};
use crate::comparison::{ComparisonStore, Registry};
use crate::context::{PinnedFilesSection, ProjectContext};
use crate::control::{
    ControlResult, InteractionGuard, PolicySource, RunAction, RunControl, RunOwner, RunSnapshot, RunTarget,
};
use crate::error::{Error, Result};
use crate::event::{AgentStatus, Bus, EventKind, HarnessEvent, SessionEvent};
use crate::hook::Hook;
use crate::interaction::{Answers, ApprovalDecision, Interactions, PendingInteraction};
use crate::job::{JobInfo, JobManager, JobStatus};
use crate::llm::{
    ChunkStream, EmptyProviders, LlmAdapter, LlmError, ModelRef, OutputLimit, ProviderConfig, ProviderDirectory,
    ReasoningEffort, StreamChunk,
};
use crate::memory::{MemorySection, PROPOSE_MEMORY_TOOL, ProjectMemory};
use crate::message::{Part, Usage};
use crate::project::{ModelPreference, PreferenceProblem, ProjectModels, StartingModel};
use crate::prompt::{PromptBreakdown, PromptContext, PromptSection, SectionText};
use crate::sandbox::{NoSandbox, Sandbox};
use crate::session::{ParentLink, Session, SessionMeta, default_title};
use crate::settings::{PermissionMode, RuntimeSettings, SandboxMode, SendMode, ToolMode};
use crate::skill::SkillCatalog;
use crate::store::{MemoryStore, SessionStore, WriterState};
use crate::subagent::{EXPLORE_ROLE, InProcessSubagents, NoRoles, RoleDirectory, RoleLaunch, RolePin, SubagentBackend};
use crate::tool::{FileObserver, Registration, ResolvedTool, Tool, ToolRegistry, ToolSource};

pub fn new_id() -> String {
    uuid::Uuid::now_v7().simple().to_string()
}

/// 会话设置补丁：只改给出的字段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageSearchHit {
    pub session_id: String,
    pub seq: u64,
    pub snippet: String,
}

fn fold_search_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn search_event_text<'a>(event: &'a SessionEvent, query_lower: &str) -> Option<&'a str> {
    let q_folded = fold_search_ws(query_lower);
    match &event.kind {
        EventKind::UserMessage { injected: false, parts, .. } => parts.iter().find_map(|part| match part {
            Part::Text { text } if fold_search_ws(text).to_lowercase().contains(&q_folded) => Some(text.as_str()),
            _ => None,
        }),
        EventKind::AssistantMessage { text, .. } if fold_search_ws(text).to_lowercase().contains(&q_folded) => {
            Some(text.as_str())
        }
        _ => None,
    }
}

fn extract_search_snippet(text: &str, query_lower: &str) -> String {
    let folded = fold_search_ws(text);
    // 小写可能一对多展开（如 İ -> i\u{307}），lower 的字节偏移不等于 folded 的字符下标，显式记录映射避免错位与下溢
    let mut lower = String::with_capacity(folded.len());
    let mut char_at_byte = Vec::with_capacity(folded.len() + 1);
    for (ci, ch) in folded.chars().enumerate() {
        for lc in ch.to_lowercase() {
            for _ in 0..lc.len_utf8() {
                char_at_byte.push(ci);
            }
            lower.push(lc);
        }
    }
    let total = folded.chars().count();
    char_at_byte.push(total);
    let q_folded = fold_search_ws(query_lower);
    let q_lower = q_folded.to_lowercase();
    let Some(byte_pos) = lower.find(&q_lower) else {
        return folded.chars().take(48).collect();
    };
    let match_start = char_at_byte[byte_pos];
    let match_end = char_at_byte[byte_pos + q_lower.len()];
    let start = match_start.saturating_sub(14);
    let end = (match_end + 28).min(total).max(start);
    let mut s = String::new();
    if start > 0 {
        s.push('…');
    }
    s.extend(folded.chars().skip(start).take(end - start));
    if end < total {
        s.push('…');
    }
    s
}

#[derive(Clone, Debug, Default)]
pub struct SessionPatch {
    pub model: Option<ModelRef>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub permission_mode: Option<PermissionMode>,
    pub sandbox_mode: Option<SandboxMode>,
    pub tool_mode: Option<crate::settings::ToolMode>,
}

/// 开子会话要定下的几样东西。
struct ChildSpec {
    profile: String,
    mode: PermissionMode,
    sandbox: SandboxMode,
    role: Option<RolePin>,
    model: Option<ModelRef>,
    model_recipient: Option<String>,
    token_budget: Option<u64>,
}

type SettingsFn = Arc<dyn Fn() -> RuntimeSettings + Send + Sync>;
type ProjectCompactionLookup = Arc<dyn Fn(&str) -> Option<crate::settings::ProjectCompaction> + Send + Sync>;

/// 动态读取并发上限的模型请求名额控制器：改配置后下一次请求立即生效。
pub(crate) struct RequestLimiter {
    in_flight: Mutex<usize>,
    notify: tokio::sync::Notify,
    settings: SettingsFn,
}

pub struct RequestPermit(Arc<RequestLimiter>);

impl Drop for RequestPermit {
    fn drop(&mut self) {
        let mut n = self.0.in_flight.lock();
        *n = n.saturating_sub(1);
        self.0.notify.notify_waiters();
    }
}

impl RequestLimiter {
    fn new(settings: SettingsFn) -> Arc<Self> {
        Arc::new(Self { in_flight: Mutex::new(0), notify: tokio::sync::Notify::new(), settings })
    }

    pub(crate) async fn acquire(self: &Arc<Self>) -> RequestPermit {
        loop {
            let notified = self.notify.notified();
            // 必须在检查 in_flight 之前完成等待注册，否则并发 Drop 的 notify_waiters() 会丢失唤醒。
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let limit = (self.settings)().max_model_requests.clamp(1, 1024);
                let mut n = self.in_flight.lock();
                if *n < limit {
                    *n += 1;
                    return RequestPermit(self.clone());
                }
            }
            notified.await;
        }
    }
}

struct Source {
    owner: &'static str,
    id: String,
    implementation: Arc<dyn ToolSource>,
}
impl Source {
    fn tools(&self, meta: &SessionMeta) -> impl Iterator<Item = Registration> {
        self.implementation.tools_for(meta).into_iter().map(|tool| Registration::new(self.owner, self.id.clone(), tool))
    }
}

struct Inner {
    rt: tokio::runtime::Handle,
    bus: Bus,
    store: Arc<dyn SessionStore>,
    providers: Arc<dyn ProviderDirectory>,
    adapters: HashMap<String, Arc<dyn LlmAdapter>>,
    tools: ToolRegistry,
    /// 随会话变化的工具来源（MCP 等）。
    tool_sources: Vec<Source>,
    plugins: Vec<&'static str>,
    filters: Vec<Arc<dyn crate::tool::ToolFilter>>,
    workflow: Option<Arc<dyn crate::plugin::Workflow>>,
    agent_driver: Option<Arc<dyn crate::AgentDriver>>,
    retention: Arc<dyn crate::compaction::RetentionPolicy>,
    hooks: Vec<Arc<dyn Hook>>,
    sections: Vec<Arc<dyn PromptSection>>,
    sandbox: Arc<dyn Sandbox>,
    skills: Option<Arc<dyn SkillCatalog>>,
    subagent: Arc<dyn SubagentBackend>,
    settings: SettingsFn,
    project_compaction: Option<ProjectCompactionLookup>,
    ledger: Option<Arc<dyn RequestLedger>>,
    policy: Option<Arc<dyn PolicySource>>,
    project_models: Option<Arc<dyn ProjectModels>>,
    workspace_source: Option<Arc<dyn crate::workspace::WorkspaceSource>>,
    project_context: Option<Arc<dyn ProjectContext>>,
    project_memory: Option<Arc<dyn ProjectMemory>>,
    roles: Arc<dyn RoleDirectory>,
    /// 多模型比较：正在进行的，和存下来的比较记录。
    comparisons: Registry,
    interactions: Interactions,
    jobs: JobManager,
    requests: Arc<RequestLimiter>,
    health: Arc<crate::routing_group::ModelHealth>,
    redactor: Arc<crate::redact::Redactor>,
    image_cache: Arc<crate::llm::ImageSupportCache>,
    active_subagents: std::sync::atomic::AtomicUsize,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    /// 会话可见的原始工具列表（未按 available/角色过滤）缓存，键含各 ToolSource 的 revision。
    agents: Mutex<HashMap<String, Agent>>,
    // 文件版本校验跟着会话走，不因回收 Agent 而失效。
    observers: Mutex<HashMap<String, Arc<FileObserver>>>,
    loading: RwLock<()>,
    /// 按会话的载入/离线元数据更新互斥锁。锁顺序：`loading` → `session_gates` → `sessions` → `Session` 内部锁。
    session_gates: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    list_cache: Mutex<Option<HashMap<String, SessionMeta>>>,
    message_search: Option<Arc<dyn crate::store::MessageSearch>>,
}

/// 引擎入口。可廉价克隆。
#[derive(Clone)]
pub struct Harness(Arc<Inner>);

/// 正在运行的子 Agent 并发名额，丢弃时自动归还。
pub struct SubagentSlot {
    inner: Arc<Inner>,
}

impl Drop for SubagentSlot {
    fn drop(&mut self) {
        self.inner.active_subagents.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

mod llm;
pub use llm::SideQuestionChunk;
pub(crate) use llm::TextCompletion;

pub struct HarnessBuilder {
    pub(crate) installing: Option<&'static str>,
    owners: HashMap<&'static str, &'static str>,
    conflict: Option<String>,
    rt: tokio::runtime::Handle,
    bus: Bus,
    store: Arc<dyn SessionStore>,
    providers: Arc<dyn ProviderDirectory>,
    adapters: Vec<Arc<dyn LlmAdapter>>,
    tools: Vec<(&'static str, Arc<dyn Tool>)>,
    tool_sources: Vec<Source>,
    plugins: Vec<&'static str>,
    filters: Vec<Arc<dyn crate::tool::ToolFilter>>,
    workflow: Option<Arc<dyn crate::plugin::Workflow>>,
    agent_driver: Option<Arc<dyn crate::AgentDriver>>,
    retention: Arc<dyn crate::compaction::RetentionPolicy>,
    hooks: Vec<Arc<dyn Hook>>,
    sections: Vec<Arc<dyn PromptSection>>,
    sandbox: Arc<dyn Sandbox>,
    skills: Option<Arc<dyn SkillCatalog>>,
    subagent: Arc<dyn SubagentBackend>,
    settings: SettingsFn,
    project_compaction: Option<ProjectCompactionLookup>,
    ledger: Option<Arc<dyn RequestLedger>>,
    policy: Option<Arc<dyn PolicySource>>,
    project_models: Option<Arc<dyn ProjectModels>>,
    workspace_source: Option<Arc<dyn crate::workspace::WorkspaceSource>>,
    project_context: Option<Arc<dyn ProjectContext>>,
    project_memory: Option<Arc<dyn ProjectMemory>>,
    roles: Arc<dyn RoleDirectory>,
    comparison_store: Option<Arc<dyn ComparisonStore>>,
    message_search: Option<Arc<dyn crate::store::MessageSearch>>,
    image_cache: Arc<crate::llm::ImageSupportCache>,
}

impl HarnessBuilder {
    fn claim(&mut self, slot: &'static str) {
        let owner = self.installing.unwrap_or("host");
        if let Some(previous) = self.owners.insert(slot, owner) {
            // 最终账本和权限由宿主强制绑定。普通单例通过替换整个具名插件来换实现。
            if self.installing.is_none() && matches!(slot, "ledger" | "policy") {
                return;
            }
            self.conflict.get_or_insert_with(|| format!("{slot} ({previous}, {owner})"));
        }
    }

    pub fn store(mut self, s: Arc<dyn SessionStore>) -> Self {
        self.claim("store");
        self.store = s;
        self
    }

    pub fn providers(mut self, p: Arc<dyn ProviderDirectory>) -> Self {
        self.claim("providers");
        self.providers = p;
        self
    }

    /// 本地「不支持图片输入」的模型缓存；默认仅内存、空集合（所有模型默认支持图片）。
    pub fn image_support_cache(mut self, cache: Arc<crate::llm::ImageSupportCache>) -> Self {
        self.claim("image_cache");
        self.image_cache = cache;
        self
    }

    pub fn ledger(mut self, ledger: Arc<dyn RequestLedger>) -> Self {
        self.claim("ledger");
        self.ledger = Some(ledger);
        self
    }

    /// 权限版本的来源（审批绑定它）。
    pub fn policy(mut self, policy: Arc<dyn PolicySource>) -> Self {
        self.claim("policy");
        self.policy = Some(policy);
        self
    }

    /// 项目级模型偏好的来源（没有就都跟随全局默认）。
    pub fn project_models(mut self, source: Arc<dyn ProjectModels>) -> Self {
        self.claim("project_models");
        self.project_models = Some(source);
        self
    }

    /// 项目级上下文规则（固定的文件、排除规则）的来源（没有就没有任何固定和排除）。
    pub fn project_context(mut self, source: Arc<dyn ProjectContext>) -> Self {
        self.claim("project_context");
        self.project_context = Some(source);
        self
    }

    /// 项目级长期记忆的来源（没有就没有记忆，也不给模型提出记忆的工具）。
    pub fn project_memory(mut self, source: Arc<dyn ProjectMemory>) -> Self {
        self.claim("project_memory");
        self.project_memory = Some(source);
        self
    }

    /// 用户自己建的子任务角色的来源（没有就只有内置角色）。
    pub fn roles(mut self, source: Arc<dyn RoleDirectory>) -> Self {
        self.claim("roles");
        self.roles = source;
        self
    }

    /// 多模型比较记录的存放处（没有就只在内存里留最近几次，退出就没了）。
    pub fn comparison_store(mut self, store: Arc<dyn ComparisonStore>) -> Self {
        self.claim("comparison_store");
        self.comparison_store = Some(store);
        self
    }

    pub fn message_search(mut self, source: Arc<dyn crate::store::MessageSearch>) -> Self {
        self.claim("message_search");
        self.message_search = Some(source);
        self
    }

    pub fn adapter(&mut self, a: Arc<dyn LlmAdapter>) -> &mut Self {
        self.adapters.push(a);
        self
    }

    pub fn tool(&mut self, t: Arc<dyn Tool>) -> &mut Self {
        self.tools.push((self.installing.unwrap_or("host"), t));
        self
    }

    pub fn hook(&mut self, h: Arc<dyn Hook>) -> &mut Self {
        self.hooks.push(h);
        self
    }

    /// 加一个随会话变化的工具来源（MCP 等）。它给出的工具不进全局注册表，只有它认可的会话看得到。
    pub fn tool_source(&mut self, source: Arc<dyn ToolSource>) -> &mut Self {
        let owner = self.installing.unwrap_or("host");
        let index = self.tool_sources.iter().filter(|s| s.owner == owner).count();
        let id = source.source_id().map_or_else(|| format!("dynamic:{index}"), |id| format!("named:{id}"));
        if self.tool_sources.iter().any(|s| s.owner == owner && s.id == id) {
            self.conflict = Some(format!("tool_source ({owner}, {id})"));
        }
        self.tool_sources.push(Source { owner, id, implementation: source });
        self
    }

    pub fn has_tool_source(&self, source: &Arc<dyn ToolSource>) -> bool {
        self.tool_sources.iter().any(|registered| Arc::ptr_eq(&registered.implementation, source))
    }

    pub fn section(&mut self, s: Arc<dyn PromptSection>) -> &mut Self {
        self.sections.push(s);
        self
    }

    pub fn sandbox(mut self, s: Arc<dyn Sandbox>) -> Self {
        self.claim("sandbox");
        self.sandbox = s;
        self
    }

    pub fn skills(mut self, s: Arc<dyn SkillCatalog>) -> Self {
        self.claim("skills");
        self.skills = Some(s);
        self
    }

    pub fn subagent_backend(mut self, s: Arc<dyn SubagentBackend>) -> Self {
        self.claim("subagent");
        self.subagent = s;
        self
    }

    pub fn project_compaction(
        mut self,
        lookup: impl Fn(&str) -> Option<crate::settings::ProjectCompaction> + Send + Sync + 'static,
    ) -> Self {
        self.claim("project_compaction");
        self.project_compaction = Some(Arc::new(lookup));
        self
    }

    pub fn settings(mut self, f: impl Fn() -> RuntimeSettings + Send + Sync + 'static) -> Self {
        self.claim("settings");
        self.settings = Arc::new(f);
        self
    }

    /// 在宿主现有设置上收窄步数与并发，不覆盖自定义设置源。
    pub fn profile_limits(mut self, profile: crate::HarnessProfile) -> Self {
        let existing = self.settings;
        self.settings = Arc::new(move || {
            let mut settings = existing();
            profile.restrict_settings(&mut settings);
            settings
        });
        self
    }

    pub fn workspaces(mut self, source: Arc<dyn crate::workspace::WorkspaceSource>) -> Self {
        self.claim("workspace_source");
        self.workspace_source = Some(source);
        self
    }

    pub fn bus(&self) -> Bus {
        self.bus.clone()
    }

    /// 替换事件总线（可用于配置更小的有界订阅缓存做积压测试或宿主自定义总线）。
    pub fn event_bus(mut self, bus: Bus) -> Self {
        self.bus = bus;
        self
    }

    pub(crate) fn check_plugin(&self, id: &'static str) -> Result<()> {
        if self.plugins.contains(&id) {
            return Err(Error::msg(::djg_l10n::t!("插件名称无效或重复：{}", id)));
        }
        Ok(())
    }

    pub(crate) fn record_plugin(&mut self, id: &'static str) -> Result<()> {
        self.check_plugin(id)?;
        self.plugins.push(id);
        Ok(())
    }

    /// 可见性取所有限制的交集；模型可见的列表和实际执行路径共用它。
    pub fn tool_filter(&mut self, filter: Arc<dyn crate::tool::ToolFilter>) -> &mut Self {
        self.filters.push(filter);
        self
    }

    /// 完整回合驱动与受限工作流独立注册。工作流仍控制工具屏障以内的调度和策略。
    pub fn agent_driver(mut self, driver: Arc<dyn crate::AgentDriver>) -> Self {
        self.claim("agent_driver");
        self.agent_driver = Some(driver);
        self
    }

    pub fn workflow(mut self, workflow: Arc<dyn crate::plugin::Workflow>) -> Self {
        self.claim("workflow");
        self.workflow = Some(workflow);
        self
    }

    pub fn retention_policy(mut self, policy: Arc<dyn crate::compaction::RetentionPolicy>) -> Self {
        self.claim("retention");
        self.retention = policy;
        self
    }

    /// 按同名原位替换，保留工具声明在模型提示词中的顺序。
    pub fn replace_tool(&mut self, tool: Arc<dyn Tool>) -> Result<()> {
        let slot = self
            .tools
            .iter_mut()
            .find(|(_, t)| t.name() == tool.name())
            .ok_or_else(|| Error::msg(::djg_l10n::t!("没有可替换的组件：{}", tool.name())))?;
        *slot = (self.installing.unwrap_or("host"), tool);
        Ok(())
    }

    pub fn replace_adapter(&mut self, adapter: Arc<dyn LlmAdapter>) -> Result<()> {
        let slot = self
            .adapters
            .iter_mut()
            .find(|a| a.protocol() == adapter.protocol())
            .ok_or_else(|| Error::msg(::djg_l10n::t!("没有可替换的组件：{}", adapter.protocol())))?;
        *slot = adapter;
        Ok(())
    }

    pub fn replace_section(&mut self, section: Arc<dyn PromptSection>) -> Result<()> {
        let slot = self
            .sections
            .iter_mut()
            .find(|s| s.id() == section.id())
            .ok_or_else(|| Error::msg(::djg_l10n::t!("没有可替换的组件：{}", section.id())))?;
        *slot = section;
        Ok(())
    }

    pub fn build(self) -> Harness {
        self.try_build().expect("invalid harness configuration")
    }

    pub fn try_build(mut self) -> Result<Harness> {
        if let Some(conflict) = self.conflict {
            return Err(Error::msg(::djg_l10n::t!("组件名称无效或重复：{} / {}", "singleton", conflict)));
        }
        self.hooks.sort_by_key(|h| h.priority());
        if self.workspace_source.is_some() {
            self.sections.push(Arc::new(crate::workspace::WorkspaceSection));
        }
        if self.project_context.is_some() {
            self.sections.push(Arc::new(PinnedFilesSection));
        }
        if self.project_memory.is_some() {
            self.sections.push(Arc::new(MemorySection));
        }
        self.sections.sort_by_key(|s| s.order());
        fn unique<'a>(kind: &str, ids: impl Iterator<Item = &'a str>) -> Result<()> {
            let mut seen = std::collections::HashSet::new();
            for id in ids {
                if id.trim().is_empty() || id.trim() != id || id.contains(char::is_control) || !seen.insert(id) {
                    return Err(Error::msg(::djg_l10n::t!("组件名称无效或重复：{} / {}", kind, id)));
                }
            }
            Ok(())
        }
        if let Some(driver) = &self.agent_driver {
            unique("agent_driver", std::iter::once(driver.id()))?;
            if !djg_protocol::VERSION.supports(driver.protocol_version()) {
                return Err(Error::msg(::djg_l10n::t!("不支持回合驱动 {} 要求的协议版本。", driver.id())));
            }
        }
        unique("tool", self.tools.iter().map(|(_, t)| t.name()))?;
        unique("protocol", self.adapters.iter().map(|a| a.protocol()))?;
        unique("hook", self.hooks.iter().map(|h| h.name()))?;
        unique("prompt", self.sections.iter().map(|s| s.id()))?;
        let tools = ToolRegistry::default();
        for (owner, t) in self.tools {
            tools.register_owned(owner, t);
        }
        let adapters = self.adapters.into_iter().map(|a| (a.protocol().to_string(), a)).collect();
        let settings_for_jobs = self.settings.clone();
        let settings_for_requests = self.settings.clone();
        let inner = Arc::new(Inner {
            interactions: Interactions::new(self.bus.clone()),
            jobs: JobManager::with_limit(
                self.bus.clone(),
                self.rt.clone(),
                Arc::new(move || settings_for_jobs().max_background_jobs),
            ),
            requests: RequestLimiter::new(settings_for_requests),
            rt: self.rt,
            bus: self.bus,
            store: self.store,
            providers: self.providers,
            adapters,
            tools,
            tool_sources: self.tool_sources,
            plugins: self.plugins,
            filters: self.filters,
            workflow: self.workflow,
            agent_driver: self.agent_driver,
            retention: self.retention,
            hooks: self.hooks,
            sections: self.sections,
            sandbox: self.sandbox,
            skills: self.skills,
            subagent: self.subagent,
            settings: self.settings,
            project_compaction: self.project_compaction,
            ledger: self.ledger,
            policy: self.policy,
            project_models: self.project_models,
            workspace_source: self.workspace_source,
            project_context: self.project_context,
            project_memory: self.project_memory,
            roles: self.roles,
            comparisons: Registry::new(self.comparison_store),
            health: Arc::new(crate::routing_group::ModelHealth::new()),
            redactor: Arc::new(crate::redact::Redactor::new()),
            image_cache: self.image_cache,
            active_subagents: std::sync::atomic::AtomicUsize::new(0),
            sessions: Mutex::new(HashMap::new()),
            agents: Mutex::new(HashMap::new()),
            observers: Mutex::new(HashMap::new()),
            loading: RwLock::new(()),
            session_gates: Mutex::new(HashMap::new()),
            list_cache: Mutex::new(None),
            message_search: self.message_search,
        });
        let weak: Weak<Inner> = Arc::downgrade(&inner);
        inner.jobs.set_on_finish(Arc::new(move |info, tail| {
            if let Some(inner) = weak.upgrade() {
                Harness(inner).on_job_finished(info, tail);
            }
        }));
        Ok(Harness(inner))
    }
}

impl Harness {
    pub fn builder(rt: tokio::runtime::Handle) -> HarnessBuilder {
        HarnessBuilder {
            installing: None,
            owners: HashMap::new(),
            conflict: None,
            rt,
            bus: Bus::default(),
            store: Arc::new(MemoryStore::default()),
            providers: Arc::new(EmptyProviders),
            adapters: Vec::new(),
            tools: Vec::new(),
            tool_sources: Vec::new(),
            plugins: Vec::new(),
            filters: Vec::new(),
            workflow: None,
            agent_driver: None,
            retention: Arc::new(crate::compaction::AdaptiveRetention),
            hooks: Vec::new(),
            sections: Vec::new(),
            sandbox: Arc::new(NoSandbox),
            skills: None,
            subagent: Arc::new(InProcessSubagents),
            settings: Arc::new(RuntimeSettings::default),
            project_compaction: None,
            ledger: None,
            policy: None,
            project_models: None,
            workspace_source: None,
            project_context: None,
            project_memory: None,
            roles: Arc::new(NoRoles),
            comparison_store: None,
            message_search: None,
            image_cache: Arc::new(crate::llm::ImageSupportCache::in_memory()),
        }
    }

    // ---- 基础设施访问 ----

    pub fn plugins(&self) -> &[&'static str] {
        &self.0.plugins
    }

    pub(crate) fn workspace_source(&self) -> Option<&dyn crate::workspace::WorkspaceSource> {
        self.0.workspace_source.as_deref()
    }

    pub fn agent_driver(&self) -> Option<&dyn crate::AgentDriver> {
        self.0.agent_driver.as_deref()
    }

    pub(crate) fn workflow(&self) -> Option<&dyn crate::plugin::Workflow> {
        self.0.workflow.as_deref()
    }

    pub fn retention_policy(&self) -> &dyn crate::compaction::RetentionPolicy {
        self.0.retention.as_ref()
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.0.rt
    }

    pub fn spawn<F>(&self, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        self.0.rt.spawn(fut);
    }

    pub fn bus(&self) -> &Bus {
        &self.0.bus
    }

    pub fn store_handle(&self) -> std::sync::Arc<dyn crate::store::SessionStore> {
        self.0.store.clone()
    }

    /// 按会话序号补读已提交事件并返回历史/实时切换点。
    pub fn replay_session_events(
        &self,
        session_id: &str,
        from_seq: u64,
        to_seq: u64,
    ) -> std::io::Result<crate::event::PersistedPage> {
        crate::event::read_persisted_range(self.store_handle().as_ref(), session_id, from_seq, to_seq)
    }

    /// 同时在途的模型请求的名额。
    pub(crate) fn request_slots(&self) -> Arc<RequestLimiter> {
        self.0.requests.clone()
    }

    pub(crate) fn ledger(&self) -> Option<&Arc<dyn RequestLedger>> {
        self.0.ledger.as_ref()
    }

    pub(crate) fn comparisons(&self) -> &Registry {
        &self.0.comparisons
    }

    pub fn subscribe(&self) -> crate::event::BusReceiver {
        self.0.bus.subscribe()
    }

    pub fn settings_for(&self, meta: &SessionMeta) -> RuntimeSettings {
        let mut settings = self.settings();
        if let Some(lookup) = &self.0.project_compaction {
            let project = meta
                .memory_project
                .clone()
                .or_else(|| self.project_memory()?.project_id(&meta.workspace).ok().flatten());
            if meta.global_workspace != Some(true)
                && let Some(policy) = project.and_then(|id| lookup(&id))
            {
                policy.apply(&mut settings);
            }
        }
        if let Some(workflow) = self.workflow() {
            let limits = workflow.limits(meta);
            if let Some(cap) = limits.parallel {
                settings.max_parallel_tools = settings.max_parallel_tools.min(cap.max(1));
            }
            if let Some(cap) = limits.output_chars {
                settings.tool_output_limit = settings.tool_output_limit.min(cap.max(512));
            }
        }
        if let Some(budget) = &meta.run_budget {
            if let Some(cap) = budget.max_steps {
                settings.max_steps = settings.max_steps.min(cap.max(1));
            }
            if let Some(cap) = budget.max_parallel_tools {
                settings.max_parallel_tools = settings.max_parallel_tools.min(cap.max(1) as usize);
            }
            if let Some(secs) = budget.timeout_secs.filter(|s| *s > 0) {
                settings.turn_timeout_secs = crate::task_spec::min_nonzero(settings.turn_timeout_secs, secs);
            }
            if let Some(tokens) = budget.token_budget {
                settings.session_token_budget =
                    Some(settings.session_token_budget.map_or(tokens, |old| old.min(tokens)));
            }
        }
        settings
    }

    pub fn settings(&self) -> RuntimeSettings {
        (self.0.settings)()
    }

    pub fn tools(&self) -> &ToolRegistry {
        &self.0.tools
    }

    pub fn hooks(&self) -> &[Arc<dyn Hook>] {
        &self.0.hooks
    }

    pub fn sandbox(&self) -> &Arc<dyn Sandbox> {
        &self.0.sandbox
    }

    pub fn skills(&self) -> Option<&Arc<dyn SkillCatalog>> {
        self.0.skills.as_ref()
    }

    pub fn interactions(&self) -> &Interactions {
        &self.0.interactions
    }

    pub fn jobs(&self) -> &JobManager {
        &self.0.jobs
    }

    pub fn subagent_backend(&self) -> &Arc<dyn SubagentBackend> {
        &self.0.subagent
    }

    /// 运行态的模型健康、冷却、TTFT/TPS 速度与缓存亲和跟踪器。
    pub fn health(&self) -> &Arc<crate::routing_group::ModelHealth> {
        &self.0.health
    }

    /// 进程级内存隐私脱敏器（映射表永不落盘）。
    pub fn redactor(&self) -> &Arc<crate::redact::Redactor> {
        &self.0.redactor
    }

    /// 占一个并发子 Agent 名额；达到 `subagent_max_count` 上限时返回错误。名额随返回值丢弃自动归还。
    pub fn try_acquire_subagent(&self) -> Result<SubagentSlot, String> {
        use std::sync::atomic::Ordering;
        let limit = self.settings().subagent_max_count.max(1);
        let mut current = self.0.active_subagents.load(Ordering::Relaxed);
        loop {
            if current >= limit {
                return Err(::djg_l10n::t!(
                    "同时运行的子 Agent 数量已达上限（{limit} 个），请等待已有子任务结束后再发起。";
                    limit: limit
                ));
            }
            match self.0.active_subagents.compare_exchange_weak(
                current,
                current + 1,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(SubagentSlot { inner: self.0.clone() }),
                Err(actual) => current = actual,
            }
        }
    }

    pub fn providers(&self) -> Vec<ProviderConfig> {
        self.0.providers.providers()
    }

    pub fn provider(&self, id: &str) -> Option<ProviderConfig> {
        self.0.providers.provider(id)
    }

    /// 返回稳定的协议列表，供前端发现编译进来的适配器。
    pub fn protocols(&self) -> Vec<String> {
        let mut names: Vec<_> = self.0.adapters.keys().cloned().collect();
        names.sort();
        names
    }

    pub fn adapter(&self, protocol: &str) -> Option<Arc<dyn LlmAdapter>> {
        self.0.adapters.get(protocol).cloned()
    }

    /// 这个模型单次最多输出多少 token、这个数从哪来。请求里的输出上限、上下文里给输出留的地方都用它。
    pub fn output_limit(&self, model: &ModelRef) -> OutputLimit {
        self.0.providers.output_limit(&model.provider, &model.model).unwrap_or(OutputLimit::Default)
    }

    /// 会话实际使用的模型：会话自己选的 → 默认模型 → 第一个可用的。
    pub fn resolve_model(&self, meta: &SessionMeta) -> Option<ModelRef> {
        meta.model.clone().or_else(|| self.settings().default_model).or_else(|| self.fallback_model())
    }

    /// 会话的模型能不能看图：默认所有模型都支持图片，只有请求时报错不支持并被记录到本地缓存的模型才当作不支持。
    pub fn sees_images(&self, meta: &SessionMeta) -> bool {
        let Some(model) = self.resolve_model(meta) else { return false };
        !self.model_lacks_images(&model)
    }

    /// 本地缓存里是否已经记录了「该模型不支持图片输入」。
    pub fn model_lacks_images(&self, model: &ModelRef) -> bool {
        self.0.image_cache.is_unsupported(model)
    }

    /// 记录某个模型在请求时报错不支持图片，下一次请求将自动移除图片。
    pub fn mark_model_image_unsupported(&self, model: &ModelRef) {
        self.0.image_cache.mark_unsupported(model);
    }

    /// 这个模型用不用工具：设置里标成「不支持工具调用」的不用（请求里不带工具定义，系统提示也不提工具），
    /// 别的都用，没登记的模型也当作能用。
    pub fn model_uses_tools(&self, model: &ModelRef) -> bool {
        self.provider(&model.provider).and_then(|p| p.model(&model.model).map(|m| m.tools)).unwrap_or(true)
    }

    /// 没有任何默认设置时，取第一个有密钥的 Provider 的第一个模型。
    pub fn fallback_model(&self) -> Option<ModelRef> {
        let providers = self.providers();
        providers
            .iter()
            .find(|p| p.api_key.is_some() && !p.models.is_empty())
            .or_else(|| providers.iter().find(|p| !p.models.is_empty()))
            .map(|p| ModelRef::new(p.id.clone(), p.models[0].id.clone()))
    }

    // ---- 项目级模型偏好 ----

    /// 项目在设置里选的偏好，原样返回，不核对它现在还能不能用。没有偏好是 `Ok(None)`。
    pub fn project_preference(&self, workspace: &Path) -> Result<Option<ModelPreference>, PreferenceProblem> {
        match &self.0.project_models {
            Some(source) => source.preference(workspace).map_err(PreferenceProblem::Unreadable),
            None => Ok(None),
        }
    }

    /// 新会话在这个工作区里用什么模型起步：项目偏好，没有就是全局默认。偏好现在用不了就报错，
    /// 不退回全局默认——限定在本机的项目不能悄悄把内容发去云端。
    pub fn starting_model(&self, workspace: &Path) -> Result<StartingModel, PreferenceProblem> {
        let global = self.global_start();
        let Some(preference) = self.project_preference(workspace)? else { return Ok(global) };
        let model = preference.model;
        let provider = self.provider(&model.provider).ok_or_else(|| PreferenceProblem::ProviderGone(model.clone()))?;
        if provider.model(&model.model).is_none() {
            return Err(PreferenceProblem::ModelGone(model));
        }
        if model_recipient(&provider) != preference.recipient {
            return Err(PreferenceProblem::RecipientChanged(model));
        }
        Ok(StartingModel {
            model: Some(model),
            reasoning_effort: preference.reasoning_effort.unwrap_or(global.reasoning_effort),
            from_project: true,
        })
    }

    /// 全局默认的起步模型和思考强度（不看任何项目的偏好）。
    fn global_start(&self) -> StartingModel {
        let settings = self.settings();
        StartingModel {
            model: settings.default_model.clone().or_else(|| self.fallback_model()),
            reasoning_effort: settings.default_reasoning_effort,
            from_project: false,
        }
    }

    /// 这个会话这一步能用的上下文窗口（token）：模型自己的（没写就用默认值），再受项目偏好里的上限约束。
    /// 上限只对偏好里选定的那个模型生效，会话手动换了别的模型就不再受它约束。
    pub fn context_window_for(&self, meta: &SessionMeta, model: &ModelRef) -> u64 {
        let nominal = self.nominal_window(model);
        let limit = match self.project_preference(&meta.workspace) {
            Ok(Some(preference)) if preference.model == *model => preference.context_limit,
            _ => None,
        };
        crate::project::limited_window(nominal, limit)
    }

    /// 把本步检测到的提示词缓存命中下降归因记入工作台账本（用于成本与效率中心展示）。
    pub(crate) fn record_cache_miss(&self, session_id: &str, reasons: &str) {
        if let Some(ledger) = &self.0.ledger {
            ledger.record_cache_miss(session_id, reasons);
        }
    }

    // ---- 提示词与工具可见性 ----

    pub fn tool_visible(&self, tool: &dyn Tool, meta: &SessionMeta) -> bool {
        if crate::task_spec::task_scope_for_root(&meta.root_id())
            .is_some_and(|scope| crate::task_spec::scope_hides_tool(&scope, tool))
        {
            return false;
        }
        if !meta.tool_mode.allows_tool(tool.name(), tool.kind())
            || !self.0.filters.iter().all(|filter| filter.allows(tool, meta))
        {
            return false;
        }
        if !tool.available() {
            return false;
        }
        use crate::ToolEffect::*;
        let caps = crate::tool::capabilities(tool, false);
        let plan = meta.permission_mode == PermissionMode::Plan;
        let depth = meta.depth();
        let unattended = depth > 0 || meta.is_scheduled();
        if caps.plan_only && !plan
            || (plan || meta.read_only()) && (caps.has(Write) || caps.has(Computer) || caps.has(Browser))
            || unattended && (caps.has(Computer) || caps.has(Browser) || caps.has(Interactive))
            || caps.has(External) && (unattended || plan || meta.read_only())
            || caps.has(Delegate) && depth >= self.delegation_limit(meta)
            || meta.tool_mode == ToolMode::Code && caps.has(Office)
            || tool
                .extra_effects()
                .iter()
                .copied()
                .filter_map(crate::ToolKind::from_effect)
                .any(|kind| !meta.tool_mode.allows_tool(tool.name(), kind))
        {
            return false;
        }
        // 角色限定了工具：只有名单里的能用（名单已经和父任务的限制取过交集）
        if let Some(allowed) = meta.role.as_ref().and_then(|role| role.tools.as_ref())
            && !allowed.iter().any(|name| name == tool.name())
        {
            return false;
        }
        // 提出记忆草稿要等用户确认：子任务和无人值守的定时任务身边没有人，全局任务没有项目，都不给这个工具
        !(tool.name() == PROPOSE_MEMORY_TOOL
            && (depth > 0 || meta.is_scheduled() || !self.project_memory_mode(meta).proposes()))
    }

    /// 这个会话名下的全部工具（还没按模式和角色筛）：全局注册的，加上各个动态来源只给它的那些。
    /// 动态来源的工具不能和已有的重名，重名的丢掉。
    /// 每次都调用各来源的 `tools_for`：来源内部可以缓存结果，但 `tools_for` 本身承担断线重连等维护触发职责，不能跳过。
    fn session_tools(&self, meta: &SessionMeta) -> Vec<Registration> {
        let mut all = self.0.tools.registrations();
        if self.0.tool_sources.is_empty() {
            return all;
        }
        let mut names: std::collections::HashSet<String> = all.iter().map(|t| t.tool.name().to_string()).collect();
        let mut dynamic: Vec<Registration> = Vec::new();
        for source in &self.0.tool_sources {
            for tool in source.tools(meta) {
                if names.insert(tool.tool.name().to_string()) {
                    dynamic.push(tool);
                }
            }
        }
        // 动态工具（MCP 等）按名字确定性排序后再追加到末尾，避免重连或返回顺序抖动破坏前缀缓存。
        dynamic.sort_by(|a, b| a.tool.name().cmp(b.tool.name()));
        all.extend(dynamic);
        all
    }

    /// 按名字找这个会话能用的工具（不看模式，要不要给得再用 [`Self::tool_visible`] 判断）。
    pub fn session_tool(&self, name: &str, meta: &SessionMeta) -> Option<Arc<dyn Tool>> {
        self.session_registration(name, meta).map(|r| r.tool)
    }

    fn session_registration(&self, name: &str, meta: &SessionMeta) -> Option<Registration> {
        self.0.tools.registration(name).or_else(|| {
            self.0.tool_sources.iter().flat_map(|source| source.tools(meta)).find(|r| r.tool.name() == name)
        })
    }

    pub fn resolve_tool(&self, name: &str, meta: &SessionMeta) -> Option<ResolvedTool> {
        self.session_registration(name, meta)
            .filter(|r| self.tool_visible(r.tool.as_ref(), meta))
            .map(Registration::resolve)
    }

    pub fn resolved_tools(&self, meta: &SessionMeta) -> Vec<ResolvedTool> {
        if meta.tool_mode == ToolMode::Chat {
            return Vec::new();
        }
        self.session_tools(meta)
            .into_iter()
            .filter(|r| self.tool_visible(r.tool.as_ref(), meta))
            .map(Registration::resolve)
            .collect()
    }

    pub fn visible_tools(&self, meta: &SessionMeta) -> Vec<Arc<dyn Tool>> {
        if meta.tool_mode == crate::settings::ToolMode::Chat {
            return Vec::new();
        }
        self.session_tools(meta).into_iter().map(|r| r.tool).filter(|t| self.tool_visible(t.as_ref(), meta)).collect()
    }

    /// 子任务有可能用到的工具，给界面列「角色可以限定哪些工具」用。以一个最普通的子任务（通用角色、深度 1、
    /// 逐步确认）看哪些工具对它可见，现算，不另外维护一份名单；实际用的时候还会再和父任务的限制取交集。
    pub fn child_tools(&self) -> Vec<Arc<dyn Tool>> {
        let mut root = self.fresh_meta(PathBuf::new(), String::new(), false, None, self.global_start());
        root.tool_mode = crate::settings::ToolMode::Full;
        let spec = ChildSpec {
            profile: crate::subagent::GENERAL_ROLE.to_string(),
            mode: PermissionMode::Ask,
            sandbox: SandboxMode::WorkspaceWrite,
            role: None,
            model: None,
            model_recipient: None,
            token_budget: None,
        };
        self.visible_tools(&self.child_meta(&root, "", String::new(), spec))
    }

    pub fn build_system_prompt(&self, meta: &SessionMeta, model: &ModelRef) -> String {
        self.prompt_breakdown(meta, model).text
    }

    /// 系统提示和它的来源。发给模型的就是 `text`；「上下文」面板按 `sections` 算每一块占多少，
    /// 两边是同一次渲染，不会对不上。
    pub fn prompt_breakdown(&self, meta: &SessionMeta, model: &ModelRef) -> PromptBreakdown {
        let schemas = self.tool_schemas_for(meta, model);
        self.prompt_with_tools(meta, model, &schemas)
    }

    pub(crate) fn prompt_with_tools(
        &self,
        meta: &SessionMeta,
        model: &ModelRef,
        schemas: &[crate::llm::ToolSchema],
    ) -> PromptBreakdown {
        let tools: Vec<String> = schemas.iter().map(|schema| schema.name.clone()).collect();
        let cx = PromptContext {
            harness: self,
            meta,
            workspace: &meta.workspace,
            tools: &tools,
            model,
            model_label: model.label(),
        };
        let mut sections = Vec::new();
        for section in &self.0.sections {
            let Some((text, parts)) = section.render_with_parts(&cx) else { continue };
            let text = text.trim().to_string();
            // 没有文字但有拆出的块（比如固定的文件都出了问题）也留着，面板要能看到
            if text.is_empty() && parts.is_empty() {
                continue;
            }
            sections.push(SectionText { id: section.id().to_string(), parts, text });
        }
        let text = sections.iter().map(|s| s.text.as_str()).filter(|t| !t.is_empty()).collect::<Vec<_>>().join("\n\n");
        PromptBreakdown { text, sections }
    }

    /// 这个会话这一步给模型看的工具定义。
    pub fn tool_schemas(&self, meta: &SessionMeta) -> Vec<crate::llm::ToolSchema> {
        self.resolved_tools(meta).iter().map(|t| t.descriptor.schema.clone()).collect()
    }

    /// 真正发给 `model` 的工具定义：不支持工具的模型一个都不带。
    pub fn tool_schemas_for(&self, meta: &SessionMeta, model: &ModelRef) -> Vec<crate::llm::ToolSchema> {
        if self.model_uses_tools(model) { self.tool_schemas(meta) } else { Vec::new() }
    }

    pub(crate) fn project_context(&self) -> Option<&Arc<dyn ProjectContext>> {
        self.0.project_context.as_ref()
    }

    /// 项目记忆的来源。没有配置就没有记忆这个功能。
    pub fn project_memory(&self) -> Option<&Arc<dyn ProjectMemory>> {
        self.0.project_memory.as_ref()
    }

    pub(crate) fn role_directory(&self) -> &Arc<dyn RoleDirectory> {
        &self.0.roles
    }

    // ---- 会话 ----

    fn insert_session(&self, mut meta: SessionMeta) -> Result<Arc<Session>> {
        if meta.memory_project.is_none() && meta.global_workspace != Some(true) {
            meta.memory_project =
                self.project_memory().and_then(|source| source.project_id(&meta.workspace).ok().flatten());
        }
        let session = Session::create(meta, self.0.store.clone(), self.0.bus.clone())?;
        self.0.sessions.lock().insert(session.id.clone(), session.clone());
        if let Some(cache) = self.0.list_cache.lock().as_mut() {
            cache.insert(session.id.clone(), session.meta());
        }
        self.0.bus.emit(HarnessEvent::SessionsChanged);
        Ok(session)
    }

    /// 新会话的模型、思考强度来自这个工作区所在项目的偏好，没有偏好就是全局默认；
    /// 偏好现在用不了（服务商没了、模型没了、地址变了）就报错，不退回全局默认。
    pub fn new_session(&self, workspace: PathBuf) -> Result<Arc<Session>> {
        let start = self.starting_model(&workspace).map_err(|problem| Error::msg(problem.to_string()))?;
        self.insert_session(self.fresh_meta(workspace, default_title().to_string(), false, None, start))
    }

    /// 定时任务到点开出来的会话：标题固定，记着是哪个任务开的。其余设置（模型、权限……）由调用方随后用 `update_session` 定。
    pub fn new_scheduled_session(
        &self,
        workspace: PathBuf,
        task: &crate::schedule::Task,
        title: String,
    ) -> Result<Arc<Session>> {
        // 任务自己选了模型：显式选择优先，项目的偏好用不了也不该连累它；没选才跟着项目走
        let start = if task.model.is_some() {
            self.global_start()
        } else {
            self.starting_model(&workspace).map_err(|problem| Error::msg(problem.to_string()))?
        };
        let mut meta = self.fresh_meta(workspace, title, true, Some(task.id.clone()), start);
        meta.schedule_run_id = task.last_run.as_ref().and_then(|run| run.id.as_ref()?.parse().ok());
        meta.schedule_group_id = task.workflow.as_ref().map(|group| group.id.clone());
        meta.token_budget = task.token_budget;
        if let Some(budget) = task.task_spec.as_ref().and_then(|spec| spec.budget.clone()) {
            meta.token_budget = match (meta.token_budget, budget.token_budget) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            meta.run_budget = Some(budget);
        }
        meta.scheduled_network = task.allow_network;
        meta.global_workspace = Some(task.workspace.is_none());
        meta.memory_mode = task
            .read_project_memory
            .map(|allow| if allow { crate::memory::MemoryMode::ReadOnly } else { crate::memory::MemoryMode::Off });
        self.insert_session(meta)
    }

    pub(crate) fn fresh_meta(
        &self,
        workspace: PathBuf,
        title: String,
        title_locked: bool,
        schedule_task_id: Option<String>,
        start: StartingModel,
    ) -> SessionMeta {
        let s = self.settings();
        let now = Utc::now();
        let global_workspace = self.project_memory().map(|source| !source.applies(&workspace));
        SessionMeta {
            id: new_id(),
            title,
            title_locked,
            global_workspace,
            memory_project: None,
            memory_mode: None,
            workspace,
            model_recipient: None,
            token_budget: s.session_token_budget,
            run_budget: None,
            reserved_tokens: 0,
            storage_needs_repair: false,
            pending_inputs: Vec::new(),
            scheduled_network: false,
            created_at: now,
            updated_at: now,
            model: start.model,
            reasoning_effort: start.reasoning_effort,
            permission_mode: s.default_permission_mode,
            sandbox_mode: s.default_sandbox_mode,
            tool_mode: s.default_tool_mode,
            parent: None,
            profile: None,
            role: None,
            usage: Usage::default(),
            archived_at: None,
            schedule_task_id,
            schedule_group_id: None,
            schedule_run_id: None,
            pinned: false,
            unread: false,
            last_completed_at: None,
            latest_run: None,
            forked_from_session_id: None,
            forked_through_seq: None,
            pre_plan_model: None,
            pre_plan_effort: None,
        }
    }

    /// 开一个没有角色快照的子会话：角色标识 `profile` 和权限模式由调用方定，不做任何角色限制。
    /// 子任务工具走的是 [`Self::create_role_session`]；这条留给不经过角色的内部用途和各 crate 的测试
    /// （`profile` 是探索角色时仍然只读，和旧版本写下的子会话一致）。
    pub fn create_child_session(
        &self,
        parent: &SessionMeta,
        call_id: &str,
        title: String,
        profile: &str,
        mode: PermissionMode,
    ) -> Result<Arc<Session>> {
        let sandbox = if profile == EXPLORE_ROLE { SandboxMode::ReadOnly } else { parent.sandbox_mode };
        let spec = ChildSpec {
            profile: profile.to_string(),
            mode,
            sandbox,
            role: None,
            model: None,
            model_recipient: None,
            token_budget: None,
        };
        self.insert_session(self.child_meta(parent, call_id, title, spec))
    }

    /// 按角色的启动方案开子会话：角色固定成快照写进元数据，偏好的模型和用量额度也在这里定下。
    pub fn create_role_session(
        &self,
        parent: &SessionMeta,
        call_id: &str,
        title: String,
        launch: &RoleLaunch,
    ) -> Result<Arc<Session>> {
        let spec = ChildSpec {
            profile: launch.pin.id.clone(),
            mode: launch.mode,
            sandbox: launch.sandbox,
            role: Some(launch.pin.clone()),
            model: launch.model.clone(),
            model_recipient: launch.model_recipient.clone(),
            token_budget: launch.token_budget,
        };
        let session = self.insert_session(self.child_meta(parent, call_id, title, spec))?;
        for text in &launch.notices {
            session.append(EventKind::Notice { level: crate::NoticeLevel::Warn, text: text.clone() });
        }
        Ok(session)
    }

    fn child_meta(&self, parent: &SessionMeta, call_id: &str, title: String, spec: ChildSpec) -> SessionMeta {
        let now = Utc::now();
        SessionMeta {
            id: new_id(),
            title,
            title_locked: true,
            workspace: parent.workspace.clone(),
            model_recipient: spec.model_recipient.or_else(|| parent.model_recipient.clone()),
            global_workspace: parent.global_workspace,
            memory_project: parent.memory_project.clone(),
            memory_mode: parent.memory_mode,
            token_budget: spec.token_budget,
            run_budget: parent.run_budget.clone(),
            reserved_tokens: 0,
            storage_needs_repair: false,
            pending_inputs: Vec::new(),
            scheduled_network: false,
            created_at: now,
            updated_at: now,
            model: spec.model.or_else(|| parent.model.clone()),
            reasoning_effort: parent.reasoning_effort,
            permission_mode: spec.mode,
            sandbox_mode: spec.sandbox,
            tool_mode: parent.tool_mode,
            parent: Some(ParentLink {
                session_id: parent.id.clone(),
                root_session_id: parent.root_id(),
                call_id: call_id.to_string(),
                depth: parent.depth() + 1,
                root_run_id: parent
                    .parent
                    .as_ref()
                    .and_then(|p| p.root_run_id)
                    .or_else(|| self.active_run(&parent.id).map(|(id, _)| id)),
            }),
            profile: Some(spec.profile),
            role: spec.role,
            usage: Usage::default(),
            archived_at: None,
            schedule_task_id: None,
            schedule_group_id: None,
            schedule_run_id: None,
            pinned: false,
            unread: false,
            last_completed_at: None,
            latest_run: None,
            forked_from_session_id: None,
            forked_through_seq: None,
            pre_plan_model: None,
            pre_plan_effort: None,
        }
    }

    pub fn session(&self, id: &str) -> Result<Arc<Session>> {
        // 先共享持 loading（只与删除/回收互斥，别的会话照常加载），再拿按会话的加载锁，避免两个线程重复读整份日志。
        let _loading = self.0.loading.read();
        if let Some(s) = self.0.sessions.lock().get(id) {
            return Ok(s.clone());
        }
        let gate = self.session_gate(id);
        let _gate = gate.lock();
        if let Some(s) = self.0.sessions.lock().get(id) {
            return Ok(s.clone());
        }
        let (meta, events) =
            self.0.store.load(id)?.ok_or_else(|| Error::msg(::djg_l10n::t!("会话不存在：{id}"; id: id)))?;
        let session = Session::restore(meta, events, self.0.store.clone(), self.0.bus.clone());
        let mut sessions = self.0.sessions.lock();
        Ok(sessions.entry(id.to_string()).or_insert(session).clone())
    }

    fn session_gate(&self, id: &str) -> Arc<Mutex<()>> {
        let mut gates = self.0.session_gates.lock();
        if gates.len() > 4096 {
            gates.retain(|_, g| Arc::strong_count(g) > 1);
        }
        gates.entry(id.to_owned()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    }

    /// 界面只载入转录时也保留一个引用，让存储维护跳过正在看的会话。
    pub fn retain_session_view(&self, id: &str) -> Arc<dyn Send + Sync> {
        let _loading = self.0.loading.read();
        let gate = self.session_gate(id);
        let _guard = gate.lock();
        gate.clone()
    }

    /// 浏览、搜索和导出不用常驻完整日志。已有写入者时直接借用内存快照，包含尚未保存的事件。
    /// 回调在读锁内执行，不能重入会话或存储。
    pub fn read_session(&self, id: &str, mut visit: impl FnMut(&SessionEvent)) -> Result<SessionMeta> {
        let loaded = self.0.sessions.lock().get(id).cloned();
        if let Some(session) = loaded {
            session.with_events(|events| events.iter().for_each(visit));
            return Ok(session.meta());
        }
        self.0.store.scan(id, &mut |e| visit(&e))?.ok_or_else(|| Error::msg(::djg_l10n::t!("会话不存在：{id}"; id: id)))
    }

    pub fn loaded_meta(&self, id: &str) -> Option<SessionMeta> {
        self.0.sessions.lock().get(id).map(|session| session.meta())
    }

    /// 轻量读取会话元数据：已载入的读内存，未载入的只读 `.meta.json`（或轻量 `store.meta`），
    /// 不为了读一个权限/沙箱标志把整份 `.jsonl` 事件载入内存或扫一遍磁盘。
    pub fn lightweight_meta(&self, id: &str) -> Option<SessionMeta> {
        if let Some(meta) = self.loaded_meta(id) {
            return Some(meta);
        }
        self.0.store.meta(id).ok().flatten()
    }

    /// 有些变更通知抵达界面时，会话已经回收，最新元数据在列表缓存里。
    pub fn cached_meta(&self, id: &str) -> Option<SessionMeta> {
        self.loaded_meta(id).or_else(|| self.0.list_cache.lock().as_ref()?.get(id).cloned())
    }

    pub fn artifact_dir(&self, id: &str) -> PathBuf {
        self.0.store.artifact_dir(id)
    }

    /// 搜索用户和模型的可见消息，不索引推理、工具参数与附件。
    pub fn search_session_messages(&self, query: &str) -> std::collections::HashSet<String> {
        self.search_session_hits(query).into_keys().collect()
    }

    /// 搜索用户和模型的可见消息，返回每个会话首个命中事件的位置与摘要片段。
    pub fn search_session_hits(&self, query: &str) -> HashMap<String, MessageSearchHit> {
        if query.trim().is_empty() {
            return HashMap::new();
        }
        let query_lower = query.to_lowercase();
        // SQLite lower/LIKE 只对 ASCII 做大小写折叠；非 ASCII 字母若带大小写变化就交给完整 Unicode 回退路径，保证结果一字不差。
        let sqlite_case_safe = query.chars().all(|c| c.is_ascii() || (c.is_lowercase() == c.is_uppercase()));
        if sqlite_case_safe && let Some(hits) = self.search_via_index(&query_lower) {
            return hits;
        }
        self.search_by_scan(&query_lower)
    }

    fn search_via_index(&self, query_lower: &str) -> Option<HashMap<String, MessageSearchHit>> {
        let backend = self.0.message_search.as_ref()?;
        let rows = backend.search_candidates(query_lower, 50_000).ok()?;
        // 与旧逻辑一致：只在顶层会话（非子 Agent）里取每个会话第一条命中的位置与摘要。
        let mut cache = self.0.list_cache.lock();
        if cache.is_none() {
            *cache = Some(self.0.store.list().unwrap_or_default().into_iter().map(|m| (m.id.clone(), m)).collect());
        }
        let map = cache.as_ref().expect("list cache initialized");
        let mut out = HashMap::new();
        for (sid, seq, body) in rows {
            if out.contains_key(&sid) {
                continue;
            }
            if !map.get(&sid).is_some_and(|m| !m.is_child()) {
                continue;
            }
            if !body.to_lowercase().contains(query_lower) {
                continue;
            }
            let snippet = extract_search_snippet(&body, query_lower);
            out.insert(sid.clone(), MessageSearchHit { session_id: sid, seq, snippet });
        }
        Some(out)
    }

    fn search_by_scan(&self, query_lower: &str) -> HashMap<String, MessageSearchHit> {
        let ids: Vec<_> = {
            let mut cache = self.0.list_cache.lock();
            let map = cache.get_or_insert_with(|| {
                self.0.store.list().unwrap_or_default().into_iter().map(|m| (m.id.clone(), m)).collect()
            });
            map.values().filter(|m| !m.is_child()).map(|m| m.id.clone()).collect()
        };
        let mut out = HashMap::new();
        for id in ids {
            let hit: Option<(u64, String)> = {
                let loaded = self.0.sessions.lock().get(&id).cloned();
                if let Some(session) = loaded {
                    session.with_events(|events| {
                        events.iter().find_map(|e| {
                            search_event_text(e, query_lower).map(|t| (e.seq, extract_search_snippet(t, query_lower)))
                        })
                    })
                } else {
                    self.0
                        .store
                        .first_matching_event(&id, &|e| search_event_text(e, query_lower).is_some())
                        .ok()
                        .flatten()
                        .and_then(|ev| {
                            search_event_text(&ev, query_lower)
                                .map(|t| (ev.seq, extract_search_snippet(t, query_lower)))
                        })
                }
            };
            if let Some((seq, snippet)) = hit {
                out.insert(id.clone(), MessageSearchHit { session_id: id, seq, snippet });
            }
        }
        out
    }

    /// 顶层会话列表（不含子 Agent 会话），按更新时间倒序。
    pub fn list_sessions(&self) -> Vec<SessionMeta> {
        let mut list: Vec<_> = {
            let mut cache = self.0.list_cache.lock();
            let map = cache.get_or_insert_with(|| {
                self.0.store.list().unwrap_or_default().into_iter().map(|m| (m.id.clone(), m)).collect()
            });
            let sessions = self.0.sessions.lock();
            map.values()
                .filter(|m| !m.is_child())
                .map(|m| sessions.get(&m.id).map_or_else(|| m.clone(), |s| s.meta()))
                .collect()
        };
        list.sort_by_key(|m| std::cmp::Reverse(m.updated_at));
        list
    }

    /// 一个顶层会话名下的全部子 Agent 会话（含子任务再派出的）。整轮审查要顺着它们找到子任务改过的文件；
    /// 读的是会话列表的缓存，不碰每个会话的日志。
    pub fn child_sessions(&self, root_id: &str) -> Vec<SessionMeta> {
        let mut cache = self.0.list_cache.lock();
        let map = cache.get_or_insert_with(|| {
            self.0.store.list().unwrap_or_default().into_iter().map(|m| (m.id.clone(), m)).collect()
        });
        map.values().filter(|m| m.parent.as_ref().is_some_and(|p| p.root_session_id == root_id)).cloned().collect()
    }

    /// 这个顶层会话和它名下所有子 Agent 会话（自己排在最后）。
    fn family_of(&self, id: &str) -> Vec<String> {
        let mut ids: Vec<String> = self
            .0
            .store
            .list()
            .unwrap_or_default()
            .into_iter()
            .filter(|m| m.parent.as_ref().is_some_and(|p| p.root_session_id == id))
            .map(|m| m.id)
            .collect();
        ids.push(id.to_string());
        ids
    }

    pub fn delete_session(&self, id: &str) -> Result<()> {
        let _loading = self.0.loading.write();
        let family = self.family_of(id);
        let _writers = family.iter().rev().map(|cid| self.0.store.claim(cid)).collect::<std::io::Result<Vec<_>>>()?;
        self.delete_family(id, &family)
    }

    /// 在会话未被载入或写入时维护整个会话族。调用前可用 release_idle_sessions 回收闲置会话。
    /// 先锁住根及所有子会话，再读最新元数据核对预览；维护期间不让本进程重新载入这些会话。
    pub fn maintain_idle_session(
        &self,
        id: &str,
        children: &[String],
        eligible: impl Fn(&SessionMeta) -> bool,
        delete: bool,
        clean: impl FnOnce() -> std::io::Result<()>,
    ) -> Result<bool> {
        let Some(_loading) = self.0.loading.try_read() else { return Ok(false) };
        let ids = || std::iter::once(id).chain(children.iter().map(String::as_str));
        let gates: Vec<_> = ids().map(|cid| self.session_gate(cid)).collect();
        let mut guards = Vec::new();
        for gate in &gates {
            let Some(guard) = gate.try_lock() else { return Ok(false) };
            // 这里和 session_gates 各持一个引用。其他引用来自界面或正在加载的会话。
            if Arc::strong_count(gate) > 2 {
                return Ok(false);
            }
            guards.push(guard);
        }
        let sessions = self.0.sessions.lock();
        if ids().any(|cid| sessions.contains_key(cid)) {
            return Ok(false);
        }
        drop(sessions);
        let active_jobs = self.0.jobs.active_sessions();
        if ids().any(|cid| active_jobs.contains(cid) || self.0.store.writer_state(cid) != WriterState::Free) {
            return Ok(false);
        }
        let mut writers = Vec::new();
        for cid in ids() {
            match self.0.store.claim(cid) {
                Ok(writer) => writers.push(writer),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e.into()),
            }
        }
        let Some(meta) = self.0.store.meta(id)? else { return Ok(false) };
        if meta.id != id || meta.is_child() || !eligible(&meta) {
            return Ok(false);
        }
        for cid in children {
            let Some(child) = self.0.store.meta(cid)? else { return Ok(false) };
            if child.id != *cid || !child.is_child() || child.root_id() != id || !child.pending_inputs.is_empty() {
                return Ok(false);
            }
        }
        if delete {
            // 删除前探测日志损坏；只读元数据里的修复标志不会写盘。
            for cid in ids() {
                if self.0.store.scan(cid, &mut |_| {})?.is_none_or(|meta| meta.storage_needs_repair) {
                    return Ok(false);
                }
            }
            if !eligible(&meta) {
                return Ok(false);
            }
            let mut family = children.to_vec();
            family.push(id.to_owned());
            self.delete_family(id, &family)?;
        } else {
            clean()?;
        }
        Ok(true)
    }

    fn delete_family(&self, id: &str, family: &[String]) -> Result<()> {
        for cid in family {
            if let Some(session) = self.0.sessions.lock().remove(cid) {
                session.mark_deleted();
            }
            if let Some(agent) = self.0.agents.lock().remove(cid) {
                agent.interrupt();
            }
            self.0.jobs.forget_session(cid);
            self.0.observers.lock().remove(cid);
            self.0.store.delete(cid)?;
            if let Some(search) = &self.0.message_search
                && let Err(e) = search.remove_session(cid)
            {
                log::warn!("删除会话 {cid} 的搜索索引失败：{e}");
            }
            if let Some(cache) = self.0.list_cache.lock().as_mut() {
                cache.remove(cid);
            }
        }
        // 会话没了，它的比较记录（里面有各家模型对它的内容的回答）也要一起清掉
        self.forget_comparisons(id);
        self.0.bus.emit(HarnessEvent::SessionsChanged);
        Ok(())
    }

    /// 强制删除一个会话及其子会话：即使写锁异常、快照失步或文件残缺，也会直接中断并清除。
    pub fn force_delete_session(&self, id: &str) -> Result<()> {
        let _loading = self.0.loading.write();
        let family = self.family_of(id);
        for cid in &family {
            if let Some(session) = self.0.sessions.lock().remove(cid) {
                session.mark_deleted();
            }
            if let Some(agent) = self.0.agents.lock().remove(cid) {
                agent.interrupt();
            }
            self.0.jobs.forget_session(cid);
            self.0.observers.lock().remove(cid);
            let _ = self.0.store.force_delete(cid);
            if let Some(search) = &self.0.message_search
                && let Err(e) = search.remove_session(cid)
            {
                log::warn!("强制删除会话 {cid} 的搜索索引失败：{e}");
            }
            if let Some(cache) = self.0.list_cache.lock().as_mut() {
                cache.remove(cid);
            }
        }
        self.forget_comparisons(id);
        self.0.bus.emit(HarnessEvent::SessionsChanged);
        Ok(())
    }

    /// 自动修复损坏或保存失败的会话：备份原日志并以内存中的完整可读记录原子重建磁盘文件。
    pub fn repair_session(&self, id: &str) -> Result<()> {
        if let Some(agent) = self.0.agents.lock().get(id).cloned() {
            agent.interrupt();
        }
        let session = self.session(id)?;
        session.repair()?;
        if let Some(cache) = self.0.list_cache.lock().as_mut() {
            cache.insert(id.to_string(), session.meta());
        }
        self.0.bus.emit(HarnessEvent::SessionsChanged);
        Ok(())
    }

    /// 归档（`archived = true`）或恢复一个顶层会话。记录原样保留在磁盘上，只是不再出现在主列表里。
    /// 归档前先停掉它正在做的事（中断回合、结束后台任务），免得它在看不见的地方继续跑。
    pub fn archive_session(&self, id: &str, archived: bool) -> Result<()> {
        let _loading = self.0.loading.read();
        let gate = self.session_gate(id);
        let _gate = gate.lock();
        let loaded = self.0.sessions.lock().get(id).cloned();
        if let Some(session) = loaded {
            let _writer = session.claim_writer()?;
            if archived {
                for cid in &self.family_of(id) {
                    if let Some(agent) = self.0.agents.lock().get(cid).cloned() {
                        agent.pause();
                    }
                    self.0.jobs.kill_all_for(cid);
                }
            }
            session.set_archived(archived.then(Utc::now));
            if let Some(cache) = self.0.list_cache.lock().as_mut() {
                cache.insert(id.to_string(), session.meta());
            }
            return Ok(());
        }
        // 未载入的会话只读元数据写回，不把整份事件日志载入常驻内存。
        let writer = self.0.store.claim(id)?;
        let mut meta = self.0.store.meta(id)?.ok_or_else(|| Error::msg(::djg_l10n::t!("会话不存在：{id}"; id: id)))?;
        if archived {
            for cid in &self.family_of(id) {
                if let Some(agent) = self.0.agents.lock().get(cid).cloned() {
                    agent.pause();
                }
                self.0.jobs.kill_all_for(cid);
            }
        }
        if (meta.archived_at.is_some()) == archived {
            drop(writer);
            return Ok(());
        }
        meta.archived_at = archived.then(Utc::now);
        self.0.store.save_meta(&meta)?;
        if let Some(cache) = self.0.list_cache.lock().as_mut() {
            cache.insert(id.to_string(), meta);
        }
        drop(writer);
        self.0.store.clear_snapshot(id);
        self.0.bus.emit(HarnessEvent::SessionsChanged);
        Ok(())
    }

    /// 轮换历史时只归档未被用户接手的自动会话，不中断任务，不删除附件。
    pub fn archive_old_run(&self, id: &str) -> Result<()> {
        let session = self.session(id)?;
        let meta = session.meta();
        if !meta.is_scheduled()
            || meta.pinned
            || meta.is_archived()
            || meta.storage_needs_repair
            || !meta.pending_inputs.is_empty()
            || self.agent_status(id).is_busy()
            || session.save_error().is_some()
        {
            return Ok(());
        }
        let touched = session.with_events(|events| {
            let mut started = false;
            events.iter().any(|e| match e.kind {
                EventKind::UserMessage { injected: false, .. } => std::mem::replace(&mut started, true),
                EventKind::TitleChanged { locked: true, .. } => true,
                _ => false,
            })
        });
        if touched {
            return Ok(());
        }
        let _writer = session.claim_writer()?;
        session.set_archived(Some(Utc::now()));
        if let Some(e) = session.save_error() {
            return Err(Error::msg(e));
        }
        if let Some(cache) = self.0.list_cache.lock().as_mut() {
            cache.insert(id.to_owned(), session.meta());
        }
        Ok(())
    }

    pub fn pin_session(&self, id: &str, pinned: bool) -> Result<()> {
        let _loading = self.0.loading.read();
        let gate = self.session_gate(id);
        let _gate = gate.lock();
        if let Some(session) = self.0.sessions.lock().get(id).cloned() {
            let _writer = session.claim_writer()?;
            session.set_pinned(pinned);
            if let Some(cache) = self.0.list_cache.lock().as_mut() {
                cache.insert(id.to_string(), session.meta());
            }
            return Ok(());
        }
        let writer = self.0.store.claim(id)?;
        let mut meta = self.0.store.meta(id)?.ok_or_else(|| Error::msg(::djg_l10n::t!("会话不存在：{id}"; id: id)))?;
        if meta.pinned != pinned {
            meta.pinned = pinned;
            self.0.store.save_meta(&meta)?;
            if let Some(cache) = self.0.list_cache.lock().as_mut() {
                cache.insert(id.to_string(), meta);
            }
            self.0.bus.emit(HarnessEvent::SessionsChanged);
        }
        drop(writer);
        self.0.store.clear_snapshot(id);
        Ok(())
    }

    pub fn set_session_unread(&self, id: &str, unread: bool) -> Result<()> {
        // 共享持 loading（不阻塞其它会话的加载），按会话 gate 保证本进程不会同时用旧元数据新建或改写同一 Session。
        let _loading = self.0.loading.read();
        let gate = self.session_gate(id);
        let _gate = gate.lock();
        let loaded = self.0.sessions.lock().get(id).cloned();
        if let Some(session) = loaded {
            let _writer = session.claim_writer()?;
            session.set_unread(unread);
            if let Some(cache) = self.0.list_cache.lock().as_mut() {
                cache.insert(id.to_string(), session.meta());
            }
            return Ok(());
        }
        let writer = self.0.store.claim(id)?;
        let mut meta = self.read_session(id, |_| {})?;
        if meta.storage_needs_repair || meta.id != id {
            return Err(Error::msg(::djg_l10n::t!(
                "会话记录异常，原文件已保留。请从侧栏创建分支以恢复可读消息，或导出文本。"
            )));
        }
        if meta.unread != unread {
            meta.unread = unread;
            self.0.store.save_meta(&meta)?;
            if let Some(cache) = self.0.list_cache.lock().as_mut() {
                cache.insert(id.to_string(), meta);
            }
            self.0.bus.emit(HarnessEvent::SessionsChanged);
        }
        drop(writer);
        self.0.store.clear_snapshot(id);
        Ok(())
    }

    /// 从现有会话分叉出一个新会话，保留历史消息与会话配置，不污染原会话。
    pub fn fork_session(&self, id: &str) -> Result<Arc<Session>> {
        self.fork_session_with_history(id, false)
    }

    /// 以最近一次压缩之前的记录开分支，继续沿用当前权限和记忆设置。
    pub fn fork_session_before_compaction(&self, id: &str) -> Result<Arc<Session>> {
        self.fork_session_with_history(id, true)
    }

    fn fork_session_with_history(&self, id: &str, before_compaction: bool) -> Result<Arc<Session>> {
        let src = self.session(id)?;
        let src_meta = src.meta();
        let mut src_events = src.events();
        if before_compaction {
            let index = src_events
                .iter()
                .rposition(|event| matches!(event.kind, EventKind::Compaction { .. }))
                .ok_or_else(|| Error::msg(::djg_l10n::t!("这个会话还没有压缩记录。")))?;
            src_events.truncate(index);
        }
        let now = Utc::now();
        let meta = SessionMeta {
            id: new_id(),
            title: ::djg_l10n::t!("{title}（分支）"; title: src_meta.title),
            title_locked: true,
            workspace: src_meta.workspace,
            created_at: now,
            updated_at: now,
            model: src_meta.model,
            model_recipient: src_meta.model_recipient,
            global_workspace: src_meta.global_workspace,
            memory_project: src_meta.memory_project,
            memory_mode: src_meta.memory_mode,
            token_budget: self.settings().session_token_budget,
            run_budget: None,
            reserved_tokens: 0,
            storage_needs_repair: false,
            pending_inputs: Vec::new(),
            scheduled_network: false,
            reasoning_effort: src_meta.reasoning_effort,
            permission_mode: src_meta.permission_mode,
            sandbox_mode: src_meta.sandbox_mode,
            tool_mode: src_meta.tool_mode,
            parent: None,
            profile: None,
            role: None,
            usage: Usage::default(),
            archived_at: None,
            schedule_task_id: None,
            schedule_group_id: None,
            schedule_run_id: None,
            pinned: false,
            unread: false,
            last_completed_at: src_meta.last_completed_at,
            latest_run: None,
            forked_from_session_id: Some(id.to_owned()),
            forked_through_seq: Some(src_events.last().map_or(0, |event| event.seq)),
            pre_plan_model: None,
            pre_plan_effort: None,
        };
        let _writer = self.0.store.claim(&meta.id)?;
        self.0.store.create(&meta)?;
        let source = src.artifact_dir();
        let target = self.0.store.artifact_dir(&meta.id);
        let copy = || -> Result<Vec<SessionEvent>> {
            if source.try_exists()? {
                copy_artifacts(&source, &target)?;
            }
            let mut cloned_events = Vec::new();
            for mut event in src_events {
                if matches!(event.kind, EventKind::TitleChanged { .. }) {
                    continue;
                }
                // 留下序号空洞，压缩切点、界面锚点仍指向原事件。
                if let EventKind::ToolResult { content, .. } = &mut event.kind
                    && let (Some(from), Some(to)) = (source.to_str(), target.to_str())
                    && content.contains(from)
                {
                    *content = content.replace(from, to);
                }
                self.0.store.append(&meta.id, &event)?;
                cloned_events.push(event);
            }
            Ok(cloned_events)
        };
        let cloned_events = copy().inspect_err(|_| {
            let _ = self.0.store.delete(&meta.id);
        })?;
        let session = Session::restore(meta.clone(), cloned_events, self.0.store.clone(), self.0.bus.clone());
        self.0.sessions.lock().insert(session.id.clone(), session.clone());
        if let Some(cache) = self.0.list_cache.lock().as_mut() {
            cache.insert(session.id.clone(), meta);
        }
        self.0.bus.emit(HarnessEvent::SessionsChanged);
        Ok(session)
    }

    pub fn rename_session(&self, id: &str, title: &str) -> Result<()> {
        let title = title.trim();
        if title.is_empty() {
            return Ok(());
        }
        let session = self.session(id)?;
        let _writer = session.claim_writer()?;
        session.append(EventKind::TitleChanged { title: title.to_string(), locked: true });
        Ok(())
    }

    pub fn update_session(&self, id: &str, patch: SessionPatch) -> Result<()> {
        let session = self.session(id)?;
        let meta = session.meta();
        let model = patch.model.filter(|m| meta.model.as_ref() != Some(m));
        let reasoning_effort = patch.reasoning_effort.filter(|r| *r != meta.reasoning_effort);
        let permission_mode = patch.permission_mode.filter(|p| *p != meta.permission_mode);
        let sandbox_mode = patch.sandbox_mode.filter(|s| *s != meta.sandbox_mode);
        let tool_mode = patch.tool_mode.filter(|t| *t != meta.tool_mode);
        if model.is_none()
            && reasoning_effort.is_none()
            && permission_mode.is_none()
            && sandbox_mode.is_none()
            && tool_mode.is_none()
        {
            return Ok(());
        }
        let _writer = session.claim_writer()?;
        session.append(EventKind::SettingsChanged {
            model,
            reasoning_effort,
            permission_mode,
            sandbox_mode,
            tool_mode,
            route: None,
        });
        if permission_mode.is_some() || sandbox_mode.is_some() {
            let root = meta.root_id();
            self.0.interactions.permissions_changed(&root, permission_mode == Some(PermissionMode::Auto));
            if let Some(agent) = self.0.agents.lock().get(&root).cloned() {
                agent.policy_changed();
            }
        }
        Ok(())
    }

    /// 解析当前配置下「规划阶段」应使用的强模型与思考强度：
    /// 优先取 `[plan].planner_model`，否则若开启任务路由则取 `TaskKind::Plan` 规则首个可用模型。
    pub fn resolve_planner_target(&self) -> Option<(ModelRef, Option<ReasoningEffort>)> {
        let s = self.settings();
        if let Some(model) = s.plan.planner_model {
            return Some((model, s.plan.planner_effort));
        }
        if s.routing.enabled
            && let Some(rule) = s.routing.rule(crate::routing::TaskKind::Plan)
            && let Some(model) = rule.models.first().cloned()
        {
            return Some((model, s.plan.planner_effort.or(rule.reasoning_effort)));
        }
        None
    }

    /// 解析当前配置与会话下「执行阶段」应使用的普通模型与思考强度：
    /// 优先取 `[plan].executor_model`，否则若开启任务路由则取 `TaskKind::Edit` 规则首个可用模型，再否则恢复进入规划模式前的模型。
    pub fn resolve_executor_target(&self, meta: &SessionMeta) -> Option<(ModelRef, Option<ReasoningEffort>)> {
        let s = self.settings();
        if let Some(model) = s.plan.executor_model {
            return Some((model, s.plan.executor_effort));
        }
        if s.routing.enabled
            && let Some(rule) = s.routing.rule(crate::routing::TaskKind::Edit)
            && let Some(model) = rule.models.first().cloned()
        {
            return Some((model, s.plan.executor_effort.or(rule.reasoning_effort)));
        }
        meta.pre_plan_model.clone().map(|model| (model, s.plan.executor_effort.or(meta.pre_plan_effort)))
    }

    /// 解析一个候选模型（支持 `group/<id>` 路由组虚拟模型展开与健康策略排序）。
    /// 如果不是路由组或组内没有可用真实模型，原样返回。
    pub fn resolve_effective_model(
        &self,
        session_id: Option<&str>,
        model: &ModelRef,
    ) -> (ModelRef, Option<ReasoningEffort>) {
        self.group_candidates(session_id, model).into_iter().next().unwrap_or_else(|| (model.clone(), None))
    }

    /// 返回 `model` 对应的全部有序候选（非路由组时只有它自己；路由组时按策略与亲和排序，健康成员在前）。
    pub fn group_candidates(
        &self,
        session_id: Option<&str>,
        model: &ModelRef,
    ) -> Vec<(ModelRef, Option<ReasoningEffort>)> {
        self.group_candidates_for_input(session_id, model, 0)
    }

    /// 同 [`Self::group_candidates`]，并参考 `estimated_input` 避免把放不下当前请求的窗口排在最前。
    pub fn group_candidates_for_input(
        &self,
        session_id: Option<&str>,
        model: &ModelRef,
        estimated_input: u64,
    ) -> Vec<(ModelRef, Option<ReasoningEffort>)> {
        if !crate::routing_group::is_group_ref(model) {
            return vec![(model.clone(), None)];
        }
        let s = self.settings();
        let Some(group) = s.routing_groups.iter().find(|g| g.id == model.model && g.enabled) else {
            return vec![(model.clone(), None)];
        };
        let expanded = crate::routing_group::expand_group(&group.id, &s.routing_groups);
        if expanded.is_empty() {
            return vec![(model.clone(), None)];
        }
        let providers = self.providers();
        let seats: Vec<crate::routing_group::Seat> = expanded
            .iter()
            .map(|(mref, _, weight)| {
                let key = mref.label();
                let info = providers.iter().find(|p| p.id == mref.provider).and_then(|p| p.model(&mref.model));
                let speed = self.0.health.speed(&key);
                let mut seat = crate::routing_group::Seat::new(key.clone());
                seat.weight = *weight;
                seat.resting = self.0.health.is_resting(&key);
                seat.usage_count = self.0.health.usage_count(&key);
                seat.context_window = info.and_then(|i| i.context_window);
                seat.price = info.and_then(|i| match (i.input_price_per_m, i.output_price_per_m) {
                    (Some(inp), Some(out)) => Some(inp + out * 3.0),
                    (Some(inp), None) => Some(inp),
                    _ => None,
                });
                seat.ttft_ms = speed.as_ref().map(|sp| sp.ttft_ms);
                seat.tps = speed.as_ref().map(|sp| sp.tps);
                seat
            })
            .collect();
        let mut order = crate::routing_group::order_seats(&group.id, group.strategy, &seats, Some(&self.0.health));
        // 若已知估算输入 token，将明确装不下该输入的成员排到后面
        if estimated_input > 0 {
            let (fits, too_small): (Vec<usize>, Vec<usize>) =
                order.into_iter().partition(|&i| seats[i].context_window.is_none_or(|w| w > estimated_input));
            order = fits;
            order.extend(too_small);
        }

        // 未过期的会话亲和成员放到最前面（Strict 或非冷却状态下）
        let affinity_key = session_id.map(|sid| format!("{sid}|group/{}", group.id));
        if group.affinity != crate::routing_group::AffinityMode::Off
            && let Some(akey) = affinity_key.as_deref()
            && let Some(stuck_label) = self.0.health.stuck(akey, group.affinity.ttl())
            && let Some(pos) = order.iter().position(|&idx| expanded[idx].0.label() == stuck_label)
            && (group.affinity == crate::routing_group::AffinityMode::Strict
                || !self.0.health.is_resting(&expanded[order[pos]].0.label()))
        {
            let idx = order.remove(pos);
            order.insert(0, idx);
        }

        if let Some(&first_idx) = order.first()
            && group.affinity != crate::routing_group::AffinityMode::Off
            && let Some(akey) = affinity_key.as_deref()
        {
            self.0.health.stick(akey, &expanded[first_idx].0.label());
        }

        order.into_iter().map(|i| (expanded[i].0.clone(), expanded[i].1)).collect()
    }

    /// 获取一个共享的并发模型请求名额（供内部引擎与本地 API 网关共用 `max_model_requests`）。
    pub async fn acquire_request_permit(&self) -> RequestPermit {
        self.0.requests.acquire().await
    }

    /// 返回某服务商按优先级排好序的全部可用 API Key 候选列表（会话亲和 + 平滑加权 + 跳过冷却中的 Key）。
    /// 每项为 `(要使用的 api_key, 对应的 health_key)`。
    pub fn ordered_provider_keys(
        &self,
        session_id: Option<&str>,
        provider: &ProviderConfig,
    ) -> Vec<(Option<String>, Option<String>)> {
        let usable: Vec<&crate::llm::KeyAccount> = provider
            .keys
            .iter()
            .filter(|k| {
                !k.off
                    && k.api_key.is_some()
                    && k.protocol.as_deref().is_none_or(|p| p.is_empty() || p == provider.protocol)
            })
            .collect();
        if usable.is_empty() {
            return vec![(provider.api_key.clone(), None)];
        }
        let affinity_key = session_id.map(|sid| format!("{sid}|key/{}", provider.id));
        let seats: Vec<crate::routing_group::Seat> = usable
            .iter()
            .map(|k| {
                let hkey = format!("{}#{}", provider.id, k.id);
                let mut seat = crate::routing_group::Seat::new(hkey.clone());
                seat.weight = k.weight.max(1);
                seat.resting = self.0.health.is_resting(&hkey);
                seat.usage_count = self.0.health.usage_count(&hkey);
                seat
            })
            .collect();
        let strategy = if usable.iter().any(|k| k.weight > 1) {
            crate::routing_group::RouteStrategy::Weighted
        } else {
            crate::routing_group::RouteStrategy::Smart
        };
        let mut order =
            crate::routing_group::order_seats(&format!("keys:{}", provider.id), strategy, &seats, Some(&self.0.health));
        if let Some(akey) = affinity_key.as_deref()
            && let Some(stuck_id) = self.0.health.stuck(akey, crate::routing_group::SESSION_AFFINITY_TTL)
            && !self.0.health.is_resting(&stuck_id)
            && let Some(pos) = order.iter().position(|&idx| format!("{}#{}", provider.id, usable[idx].id) == stuck_id)
        {
            let idx = order.remove(pos);
            order.insert(0, idx);
        }
        let mut out: Vec<(Option<String>, Option<String>)> = order
            .into_iter()
            .map(|idx| {
                let picked = usable[idx];
                (picked.api_key.clone(), Some(format!("{}#{}", provider.id, picked.id)))
            })
            .collect();
        // 若主 `api_key` 与多 Key 列表都不同，作为末位兜底候选一并参与故障转移
        if let Some(primary) = provider.api_key.as_deref().filter(|k| !k.trim().is_empty())
            && !usable.iter().any(|k| k.api_key.as_deref() == Some(primary))
        {
            out.push((Some(primary.to_string()), Some(format!("{}#primary", provider.id))));
        }
        if let Some((_, Some(first_hkey))) = out.first()
            && let Some(akey) = affinity_key.as_deref()
        {
            self.0.health.stick(akey, first_hkey);
        }
        out
    }

    /// 为配有多 API Key 的服务商选出当前最佳可用 Key（会话亲和 + 平滑加权 + 跳过冷却中的 Key）。
    /// 返回 `(要使用的 api_key, 若来自多 Key 列表则为对应的 health_key)`。
    pub(crate) fn select_provider_key(
        &self,
        session_id: Option<&str>,
        provider: &ProviderConfig,
    ) -> (Option<String>, Option<String>) {
        self.ordered_provider_keys(session_id, provider)
            .into_iter()
            .next()
            .unwrap_or_else(|| (provider.api_key.clone(), None))
    }

    /// 切换会话权限模式，并在启用了规划模式双模型切换时自动完成「强模型规划 ↔ 普通模型执行」切换。
    /// 若目标模型会改变数据接收方且会话已有历史，不会擅自切换模型，而是返回提示文本供界面引导用户确认。
    pub fn switch_permission_mode(&self, id: &str, target_mode: PermissionMode) -> Result<Option<String>> {
        let session = self.session(id)?;
        let before = session.meta();
        if before.permission_mode == target_mode {
            return Ok(None);
        }
        let s = self.settings();
        let mut next_model: Option<ModelRef> = None;
        let mut next_effort: Option<ReasoningEffort> = None;
        let mut notice: Option<String> = None;
        let mut blocked_notice: Option<String> = None;

        if s.plan.auto_switch {
            if target_mode == PermissionMode::Plan {
                // 记录进入规划模式前的模型与思考强度
                session.set_pre_plan_state(before.model.clone(), Some(before.reasoning_effort));
                if let Some((planner, effort)) = self.resolve_planner_target() {
                    let (effective, group_effort) = self.resolve_effective_model(Some(id), &planner);
                    let changes_recipient =
                        self.needs_model_recipient_confirmation(id, &effective) && !session.messages().is_empty();
                    if changes_recipient {
                        blocked_notice = Some(::djg_l10n::t!(
                            "已进入规划模式，但规划模型 {model} 使用不同的服务商，未自动切换（请手动确认切换）。";
                            model: effective.label()
                        ));
                    } else if before.model.as_ref() != Some(&effective) {
                        next_model = Some(effective.clone());
                        next_effort = effort.or(group_effort);
                        notice = Some(::djg_l10n::t!(
                            "规划模式：已自动切换到规划模型 {model}。";
                            model: effective.label()
                        ));
                    } else if let Some(e) = effort.or(group_effort)
                        && e != before.reasoning_effort
                    {
                        next_effort = Some(e);
                    }
                }
            } else if before.permission_mode == PermissionMode::Plan {
                let target = self.resolve_executor_target(&before);
                let _ = session.take_pre_plan_state();
                if let Some((executor, effort)) = target {
                    let (effective, group_effort) = self.resolve_effective_model(Some(id), &executor);
                    let changes_recipient =
                        self.needs_model_recipient_confirmation(id, &effective) && !session.messages().is_empty();
                    if changes_recipient {
                        blocked_notice = Some(::djg_l10n::t!(
                            "已退出规划模式，但执行模型 {model} 使用不同的服务商，未自动切换（请手动确认切换）。";
                            model: effective.label()
                        ));
                    } else if before.model.as_ref() != Some(&effective) {
                        next_model = Some(effective.clone());
                        next_effort = effort.or(group_effort);
                        notice = Some(::djg_l10n::t!(
                            "执行阶段：已自动切换到执行模型 {model}。";
                            model: effective.label()
                        ));
                    } else if let Some(e) = effort.or(group_effort)
                        && e != before.reasoning_effort
                    {
                        next_effort = Some(e);
                    }
                }
            }
        }

        self.update_session(
            id,
            SessionPatch {
                model: next_model,
                reasoning_effort: next_effort,
                permission_mode: Some(target_mode),
                sandbox_mode: None,
                tool_mode: None,
            },
        )?;
        if let Some(text) = notice.as_ref().or(blocked_notice.as_ref()) {
            session.append(EventKind::Notice {
                level: if blocked_notice.is_some() { crate::NoticeLevel::Warn } else { crate::NoticeLevel::Info },
                text: text.clone(),
            });
        }
        Ok(blocked_notice)
    }

    /// 没有会话时（定时任务）按同样的规则选出模型，返回它的请求接收方指纹；没有可用的模型就是 `None`。
    /// 没有显式选模型时，按 `workspace` 所在项目的偏好选（和新会话一样）：项目偏好变了，接收方指纹跟着变，
    /// 定时任务就会停下来等用户重新确认。偏好现在用不了也是 `None`，这时运行自己会报清楚的原因。
    pub fn recipient_for(&self, model: Option<&ModelRef>, workspace: Option<&Path>) -> Option<String> {
        let model = match (model, workspace) {
            (Some(model), _) => model.clone(),
            (None, Some(workspace)) => self.starting_model(workspace).ok()?.model?,
            (None, None) => self.settings().default_model.or_else(|| self.fallback_model())?,
        };
        self.effective_recipient(None, &model)
    }

    /// 解析目标模型（含路由组展开后的首选成员）的请求接收方指纹。
    pub fn effective_recipient(&self, session_id: Option<&str>, model: &ModelRef) -> Option<String> {
        let resolved = if crate::routing_group::is_group_ref(model) {
            self.group_candidates_for_input(session_id, model, 0)
                .into_iter()
                .next()
                .map(|(m, _)| m)
                .unwrap_or_else(|| model.clone())
        } else {
            model.clone()
        };
        self.provider(&resolved.provider).map(|provider| model_recipient(&provider))
    }

    pub fn needs_model_recipient_confirmation(&self, id: &str, model: &ModelRef) -> bool {
        let Ok(session) = self.session(id) else { return false };
        let Some(recipient) = self.effective_recipient(Some(id), model) else { return false };
        if session.is_model_recipient_confirmed(&recipient) {
            return false;
        }
        let resolved_provider = if crate::routing_group::is_group_ref(model) {
            self.group_candidates_for_input(Some(id), model, 0)
                .into_iter()
                .next()
                .map(|(m, _)| m.provider)
                .unwrap_or_else(|| model.provider.clone())
        } else {
            model.provider.clone()
        };
        let meta = session.meta();
        meta.model_recipient.as_ref().map_or_else(
            || meta.model.is_some_and(|previous| previous.provider != resolved_provider),
            |previous| previous != &recipient,
        )
    }

    pub fn confirm_model_recipient(&self, id: &str, model: &ModelRef) -> Result<()> {
        let provider = self.provider(&model.provider).ok_or_else(|| Error::msg(::djg_l10n::t!("找不到模型服务。")))?;
        let recipient = model_recipient(&provider);
        let session = self.session(id)?;
        if self.agent_status(id).is_busy() {
            session.allow_model_recipient(&recipient)?;
        } else {
            session.set_model_recipient(&recipient, true)?;
        }
        Ok(())
    }

    pub fn storage_warning(&self) -> Option<String> {
        self.storage_error(false)
    }

    /// 只读的旧会话需要另建分支，不影响定时任务创建新会话。
    pub fn scheduled_storage_warning(&self) -> Option<String> {
        self.storage_error(true)
    }

    pub fn has_unsaved_sessions(&self) -> bool {
        self.unsaved_session().is_some()
    }

    /// 返回首个保存失败（且非只读损坏会话）的 `(会话 ID, 标题)`，方便界面定位与跳转。
    pub fn unsaved_session(&self) -> Option<(String, String)> {
        self.0
            .sessions
            .lock()
            .values()
            .find(|s| !s.needs_repair() && s.save_error().is_some())
            .map(|s| (s.id.clone(), s.meta().title))
    }

    /// 返回首个存在保存或损坏问题的会话 `(会话 ID, 标题, 是否属于损坏日志)`，供界面提供定位、自动修复与强制删除。
    pub fn problematic_session(&self) -> Option<(String, String, bool)> {
        let sessions = self.0.sessions.lock();
        if let Some(s) = sessions.values().find(|s| !s.needs_repair() && s.save_error().is_some()) {
            return Some((s.id.clone(), s.meta().title, false));
        }
        sessions
            .values()
            .find(|s| s.needs_repair() && s.save_error().is_some())
            .map(|s| (s.id.clone(), s.meta().title, true))
    }

    fn storage_error(&self, skip_damaged: bool) -> Option<String> {
        if !self.0.store.durable() {
            return Some(::djg_l10n::t!("会话存储不可用。本次运行的记录仅保存在内存中，退出后会丢失。").into());
        }
        let sessions = self.0.sessions.lock();
        if let Some((title, error)) =
            sessions.values().filter(|s| !s.needs_repair()).find_map(|s| s.save_error().map(|e| (s.meta().title, e)))
        {
            let detail = if title.trim().is_empty() {
                error
            } else {
                let short: String = title.chars().take(40).collect();
                format!("[{short}] {error}")
            };
            return Some(
                ::djg_l10n::t!("有会话尚未保存。请检查磁盘空间和目录权限，再重试保存。{error}"; error: detail),
            );
        }
        if !skip_damaged
            && let Some(error) = sessions.values().filter(|s| s.needs_repair()).find_map(|s| s.save_error())
        {
            return Some(error);
        }
        None
    }

    /// 仅回收能从磁盘完整重建的会话。并发载入尚未入表时跳过，避免旧快照重新入表。
    pub fn release_idle_sessions(&self) {
        if !self.0.store.durable() {
            return;
        }
        let Some(_loading) = self.0.loading.try_write() else { return };
        {
            let mut agents = self.0.agents.lock();
            let active = self.0.jobs.active_sessions();
            agents.retain(|id, agent| active.contains(id) || !agent.can_release());
        }
        let mut cache = self.0.list_cache.lock();
        let mut released = Vec::new();
        self.0.sessions.lock().retain(|id, session| {
            let Some(session) = Arc::get_mut(session) else { return true };
            if !session.can_release() {
                return true;
            }
            if let Some(meta) = cache.as_mut().and_then(|map| map.get_mut(id)) {
                *meta = session.meta();
            }
            released.push(id.clone());
            false
        });
        drop(cache);
        for id in released {
            self.0.store.clear_snapshot(&id);
        }
    }

    pub fn retry_session_saves(&self) {
        let sessions: Vec<_> = self.0.sessions.lock().values().cloned().collect();
        for session in sessions {
            if !session.needs_repair() && session.save_error().is_some() {
                session.retry_save();
            }
        }
    }

    // ---- Agent ----

    pub fn agent(&self, session: &Arc<Session>) -> Agent {
        let mut agents = self.0.agents.lock();
        agents
            .entry(session.id.clone())
            .or_insert_with(|| {
                let observer = self.0.observers.lock().entry(session.id.clone()).or_default().clone();
                Agent::with_observer(self.clone(), session.clone(), observer)
            })
            .clone()
    }

    /// 发一条用户消息。助手空闲就直接开始；忙着时按 `mode`：
    /// 排队（等这一轮做完再处理），或打断（停下这一轮，连同它派出去的子任务，马上处理这一条）。
    pub fn send_message(&self, session_id: &str, parts: Vec<Part>, mode: SendMode) -> Result<()> {
        let session = self.session(session_id)?;
        if self.agent(&session).send_user(parts, mode)? {
            self.0.jobs.kill_subagents_for(session_id);
        }
        Ok(())
    }

    /// 发一条 `/sleep` 延迟等待指令。助手空闲时立即开始倒计时；忙着时按 `mode` 排队或打断。
    pub fn send_sleep(&self, session_id: &str, sleep: crate::QueuedSleep, mode: SendMode) -> Result<()> {
        let session = self.session(session_id)?;
        if self.agent(&session).send_sleep(sleep, mode)? {
            self.0.jobs.kill_subagents_for(session_id);
        }
        Ok(())
    }

    /// 跳过当前正在进行的 `/sleep` 倒计时，立即继续执行队列里的下一条消息。
    pub fn skip_sleep(&self, session_id: &str) -> bool {
        let agent = self.0.agents.lock().get(session_id).cloned();
        agent.is_some_and(|a| a.skip_sleep())
    }

    /// 中断这个会话：停下手头的回合和它派出去的子任务，清掉排着队的消息。
    /// 返回被清掉的用户消息，界面可以把文字还给用户，不让打好的字白费。
    pub fn interrupt(&self, session_id: &str) -> Vec<QueuedMessage> {
        let agent = self.0.agents.lock().get(session_id).cloned();
        let dropped = agent.map(|a| a.interrupt()).unwrap_or_default();
        self.0.jobs.kill_subagents_for(session_id);
        dropped
    }

    /// 浏览旧会话时只查运行中的队列，没有 Agent 就由界面使用回放后的快照。
    pub fn agent_queue(&self, session_id: &str) -> Option<Vec<QueuedMessage>> {
        let agent = self.0.agents.lock().get(session_id).cloned()?;
        Some(agent.queued_messages())
    }

    pub fn queued_messages(&self, session_id: &str) -> Vec<QueuedMessage> {
        let Ok(session) = self.session(session_id) else { return Vec::new() };
        self.agent_queue(session_id).unwrap_or_else(|| session.meta().pending_inputs)
    }

    pub fn queue_paused(&self, id: &str) -> bool {
        let agent = self.0.agents.lock().get(id).cloned();
        agent.map_or_else(|| !self.queued_messages(id).is_empty(), |a| a.queue_paused())
    }

    pub fn reorder_queued(&self, session_id: &str, from: u64, to: u64) -> Result<()> {
        self.agent(&self.session(session_id)?).reorder_queued(from, to)
    }

    pub fn cancel_queued(&self, session_id: &str, id: u64) -> Result<Option<QueuedMessage>> {
        self.agent(&self.session(session_id)?).cancel_queued(id)
    }

    pub fn start_queued(&self, session_id: &str, id: Option<u64>) -> Result<()> {
        if self.agent(&self.session(session_id)?).start_queued(id)? {
            self.0.jobs.kill_subagents_for(session_id);
        }
        Ok(())
    }

    /// 退出应用前：中断所有会话（含子 Agent），终止所有后台任务。
    pub fn shutdown(&self) {
        let agents: Vec<_> = self.0.agents.lock().values().cloned().collect();
        for agent in agents {
            agent.pause();
        }
        self.0.jobs.kill_all();
    }

    pub fn compact(&self, session_id: &str) -> Result<()> {
        self.compact_with_focus(session_id, "", false)
    }

    pub fn compact_with_focus(&self, session_id: &str, focus: &str, local: bool) -> Result<()> {
        let session = self.session(session_id)?;
        let _writer = session.claim_writer()?;
        self.agent(&session).send(Inbound::Compact { focus: focus.chars().take(1200).collect(), local });
        Ok(())
    }

    /// 定时任务等待根会话及所有子会话清理完成，再结算共享预算。
    pub async fn wait_tree_idle(&self, id: &str) {
        loop {
            let agents: Vec<_> = self.0.agents.lock().values().cloned().collect();
            let pending: Vec<_> =
                agents.into_iter().filter(|a| a.status().is_busy() && a.session().meta().root_id() == id).collect();
            if pending.is_empty() {
                break;
            }
            for agent in pending {
                agent.wait_idle().await;
            }
        }
    }

    pub fn agent_status(&self, session_id: &str) -> AgentStatus {
        self.0.agents.lock().get(session_id).map(|a| a.status()).unwrap_or(AgentStatus::Idle)
    }

    /// 这个顶层会话此刻正在进行的运行；空闲时没有。
    pub fn run_snapshot(&self, session_id: &str) -> Option<RunSnapshot> {
        let agent = self.0.agents.lock().get(session_id).cloned()?;
        agent.snapshot()
    }

    /// 兼容旧调用：运行 ID 与控制状态。
    pub fn active_run(&self, session_id: &str) -> Option<(uuid::Uuid, RunControl)> {
        self.run_snapshot(session_id).map(|s| (s.run_id, s.control))
    }

    /// 写入权在谁手里。别的进程持有时，任务中心只读展示，不放控制按钮。
    pub fn run_owner(&self, session_id: &str) -> RunOwner {
        if self.0.agents.lock().get(session_id).is_some_and(|a| a.snapshot().is_some()) {
            return RunOwner::ThisProcess;
        }
        match self.0.store.writer_state(session_id) {
            WriterState::HeldElsewhere => RunOwner::OtherProcess,
            WriterState::HeldHere => RunOwner::ThisProcess,
            WriterState::Free => RunOwner::Nobody,
        }
    }

    /// 采集指定根会话的只读运行诊断快照（不启动网络记录、审计或额外日志）。
    pub fn run_diagnostics(&self, root_session_id: &str) -> crate::diagnostics::RunDiagnosticSnapshot {
        self.diagnostics_for_run(root_session_id, None, None)
    }

    /// 固定历史运行时只读取它自己的事件区间，绝不借用活跃运行的审批、控制或阶段。
    pub fn diagnostics_for_run(
        &self,
        id: &str,
        pin: Option<uuid::Uuid>,
        tracker: Option<&crate::DiagnosticTracker>,
    ) -> crate::RunDiagnosticSnapshot {
        use crate::diagnostics::{
            DEFAULT_ACTIVITY_CAPACITY, DiagnosticFacts, DiagnosticTracker, RunDiagnosticSnapshot,
        };
        let active = self.run_snapshot(id);
        let session = self.session(id).ok();
        let meta = session.as_ref().map(|s| s.meta());
        let historical = pin.is_some() && active.as_ref().map(|s| s.run_id) != pin;
        let snapshot = active.as_ref().filter(|_| !historical);
        let pending = if historical { Vec::new() } else { self.pending_interactions(id) };
        let jobs = if historical { Vec::new() } else { self.jobs_of(id) };
        let owner = if historical { RunOwner::Nobody } else { self.run_owner(id) };
        let save_failed = session.as_ref().is_some_and(|s| s.save_error().is_some());
        let status = snapshot.map_or(AgentStatus::Idle, |s| s.status);
        let render = |events: &[SessionEvent]| {
            let start_event = |e: &SessionEvent| {
                matches!(e.kind, EventKind::UserMessage { injected: false, .. } | EventKind::SleepStarted { .. })
            };
            let target = pin
                .or_else(|| snapshot.map(|s| s.run_id))
                .or_else(|| events.iter().rev().find(|e| start_event(e)).and_then(|e| e.run_id));
            // 兼容旧日志：只有起止事件带运行编号，中间记录由持久化边界限定。
            let start = events.iter().rposition(|e| e.run_id == target && start_event(e));
            let range = if let Some(start) = start {
                let tail = &events[start..];
                let end = tail.iter().skip(1).position(|e| {
                    start_event(e) || matches!(e.kind, EventKind::TurnFinished { .. } | EventKind::SleepFinished { .. })
                });
                let len = end.map_or(tail.len(), |i| i + 1 + usize::from(!start_event(&tail[i + 1])));
                &tail[..len]
            } else {
                &[]
            };
            let last_seq = range.last().map_or(0, |e| e.seq);
            let latest = range.last().map(|e| match &e.kind {
                EventKind::TurnFinished { status, .. } => Some(*status),
                EventKind::SleepFinished { outcome, .. } => {
                    Some(if matches!(outcome, crate::sleep::SleepOutcome::Cancelled) {
                        crate::schedule::RunStatus::Interrupted
                    } else {
                        crate::schedule::RunStatus::Done
                    })
                }
                _ => None,
            });
            let mut snap = RunDiagnosticSnapshot::from_facts(DiagnosticFacts {
                root_session_id: id.into(),
                session_title: meta.as_ref().map(|m| m.title.clone()).unwrap_or_default(),
                project: meta.as_ref().and_then(|m| m.workspace.file_name()).map(|n| n.to_string_lossy().into_owned()),
                owner,
                snapshot,
                status,
                pending: &pending,
                jobs: &jobs,
                latest,
                last_seq,
                save_failed,
            });
            snap.run_id = target;
            snap.started_at_ms = range.first().map(|e| e.ts.timestamp_millis());
            snap.last_progress_at_ms = range.last().map(|e| e.ts.timestamp_millis());
            let mut history;
            let t = if let Some(t) = tracker.filter(|t| {
                t.root_session_id() == id && t.run_id() == target && t.last_seq() >= last_seq && !t.needs_resnapshot()
            }) {
                t
            } else {
                history = DiagnosticTracker::new(id, target, DEFAULT_ACTIVITY_CAPACITY);
                history.seed_from_history(id, range);
                history.attach_snapshot(&snap);
                &history
            };
            snap.step_index = t.step_index();
            snap.dropped_activities = t.dropped_activities();
            snap.anomalies = t.anomalies();
            if snapshot.is_some() {
                snap.last_progress_at_ms = snap.last_progress_at_ms.max(t.last_progress_at_ms());
                snap.throughput_tps = t.throughput_tps();
                snap.step_tokens = t.step_tokens();
            }
            snap.activities = t.activities().cloned().collect();
            if !snap.source.is_live() {
                for a in &mut snap.activities {
                    if matches!(a.state, crate::ActivityState::Running | crate::ActivityState::Waiting) {
                        a.state = crate::ActivityState::Unknown;
                    }
                }
            }
            snap
        };
        match session.as_ref() {
            Some(s) => s.with_events(render),
            None => render(&[]),
        }
    }

    /// 对一次运行下指令，只影响 `target` 指定的那一次。返回结果和被清掉的排队消息（供界面写回草稿）。
    /// 先阻止新派发，再取消这次运行的令牌、交互与后台作业；不会对别的会话广播。
    pub fn control(&self, target: &RunTarget, action: RunAction) -> (ControlResult, Vec<QueuedMessage>) {
        let id = &target.root_session_id;
        let queue_action = matches!(action, RunAction::PauseQueue | RunAction::ResumeQueue);
        let agent = if queue_action {
            self.session(id).ok().map(|session| self.agent(&session))
        } else {
            self.0.agents.lock().get(id).cloned()
        };
        let Some(agent) = agent else {
            return match self.run_owner(id) {
                RunOwner::OtherProcess => (ControlResult::ReadOnly, Vec::new()),
                _ => (ControlResult::AlreadyDone, Vec::new()),
            };
        };
        let (result, dropped) = agent.control(target, action);
        if result == ControlResult::Accepted && matches!(action, RunAction::Stop | RunAction::StopAndClear) {
            self.0.jobs.kill_subagents_for(id);
            // 待审批的交互属于被停掉的运行，一并结束，免得界面上留着点不了的卡片。
            self.0.interactions.cancel_root(id);
        }
        (result, dropped)
    }

    /// 兼容旧调用：停止或暂停指定运行。
    pub fn control_run(&self, session_id: &str, run_id: uuid::Uuid, action: RunAction) -> bool {
        let revision = self.run_snapshot(session_id).map_or(0, |s| s.revision);
        let target = RunTarget { root_session_id: session_id.to_owned(), run_id, expected_revision: revision };
        self.control(&target, action).0 == ControlResult::Accepted
    }

    /// 当前的权限版本：根会话的模式、沙箱，加上规则与设置（由权限插件提供）。审批绑定它。
    pub fn policy_revision(&self, root_session_id: &str) -> u64 {
        let mut linked = Vec::new();
        let (mode, sandbox) =
            self.session(root_session_id).map_or((PermissionMode::default(), SandboxMode::default()), |s| {
                let meta = s.meta();
                linked = self.linked_roots(&meta);
                (meta.permission_mode, meta.sandbox_mode)
            });
        let external = self.0.policy.as_ref().map_or(0, |p| p.revision(root_session_id));
        crate::control::revision_hash([
            format!("{mode:?}").as_str(),
            format!("{sandbox:?}").as_str(),
            &external.to_string(),
            &format!("{linked:?}"),
        ])
    }

    // ---- 交互 ----

    pub fn resolve_approval(&self, id: &str, decision: ApprovalDecision) -> bool {
        self.0.interactions.resolve_approval(id, decision)
    }

    /// 核对身份与权限版本后再审批：用户看到的不是引擎里那一条（或权限已变）就返回 `Stale`。
    pub fn resolve_approval_checked(&self, guard: &InteractionGuard, decision: ApprovalDecision) -> ControlResult {
        let current = self.policy_revision(&guard.root_session_id);
        self.0.interactions.resolve_approval_checked(guard, decision, current)
    }

    pub fn resolve_question_checked(&self, guard: &InteractionGuard, answers: Option<Answers>) -> ControlResult {
        self.0.interactions.resolve_question_checked(guard, answers)
    }

    pub fn resolve_question(&self, id: &str, answers: Option<Answers>) -> bool {
        self.0.interactions.resolve_question(id, answers)
    }

    pub fn pending_interactions(&self, root_session_id: &str) -> Vec<PendingInteraction> {
        self.0.interactions.pending_for(root_session_id)
    }

    pub fn jobs_of(&self, session_id: &str) -> Vec<JobInfo> {
        self.0.jobs.list(session_id)
    }

    fn on_job_finished(&self, info: &JobInfo, tail: &str) {
        if matches!(info.status, JobStatus::Killed) {
            return;
        }
        let agent = self.0.agents.lock().get(&info.session_id).cloned();
        let Some(agent) = agent else { return };
        let mut text =
            ::djg_l10n::t!("<job-notification>\n后台任务 {}「{}」{}。\n", info.id, info.label, info.status.label());
        if !tail.trim().is_empty() {
            text.push_str(::djg_l10n::t!("输出末尾：\n"));
            text.push_str(tail.trim_end());
            text.push('\n');
        }
        text.push_str("</job-notification>");
        agent.send(Inbound::Injected(text));
    }
}

fn copy_artifacts(source: &std::path::Path, target: &std::path::Path) -> std::io::Result<()> {
    if !source.symlink_metadata()?.is_dir() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let dest = target.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_artifacts(&entry.path(), &dest)?;
        } else if kind.is_file() {
            std::fs::copy(entry.path(), dest)?;
        }
    }
    Ok(())
}

/// 计算服务商的数据接收方指纹（`id`、`protocol` 与规范化 `base_url` 的 SHA-256 摘要）。
pub fn model_recipient_for(provider: &ProviderConfig) -> String {
    model_recipient(provider)
}

pub(crate) fn model_recipient(provider: &ProviderConfig) -> String {
    use sha2::{Digest, Sha256};
    let mut digest = Sha256::new();
    digest.update(provider.id.as_bytes());
    digest.update([0]);
    digest.update(provider.protocol.as_bytes());
    digest.update([0]);
    digest.update(provider.base_url.trim().trim_end_matches('/').as_bytes());
    crate::hex_lower(&digest.finalize())
}

pub(crate) struct UsageReceipt {
    pub(crate) handle: Box<dyn RequestReceipt>,
    usage: Option<Usage>,
    complete: bool,
    error: Option<LlmError>,
    failed: bool,
    /// 已经收到过正文、思考或工具调用：此后的错误意味着服务商已经开始处理，不能当作被拒绝。
    content: bool,
    /// 已经释放预留（没有产生费用），析构时不再结算。
    released: bool,
    started: std::time::Instant,
    first_token: Option<std::time::Instant>,
}

impl Drop for UsageReceipt {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        if self.failed || self.error.is_some() {
            self.handle.record_failure();
        }
        // 流一开头就被服务商拒绝（限流、认证、参数错误）且没有任何用量：没有产生费用。
        if self.usage.is_none()
            && !self.content
            && let Some(e) = &self.error
            && rejected(e)
        {
            self.handle.release(failure_code(e));
            return;
        }
        let now = std::time::Instant::now();
        let duration_ms = now.saturating_duration_since(self.started).as_millis() as u64;
        let ttft_ms = self.first_token.map(|t| t.saturating_duration_since(self.started).as_millis() as u64);
        let gen_ms = self.first_token.map(|t| now.saturating_duration_since(t).as_millis() as u64);
        self.handle.record_timing(crate::billing::RequestTiming { ttft_ms, gen_ms, duration_ms });
        self.handle.finish(self.usage, self.complete && self.error.is_none());
    }
}

/// 服务商在处理前就明确拒绝的错误。
fn rejected(e: &LlmError) -> bool {
    matches!(
        e,
        LlmError::Auth(_)
            | LlmError::RateLimit { .. }
            | LlmError::ContextOverflow(_)
            | LlmError::BadRequest { .. }
            | LlmError::Config(_)
            | LlmError::Budget(_)
    )
}

fn failure_code(e: &LlmError) -> &'static str {
    crate::FailureKind::from_llm(e).code()
}

impl UsageReceipt {
    pub(crate) fn new(handle: Box<dyn RequestReceipt>) -> Self {
        Self {
            handle,
            usage: None,
            complete: false,
            error: None,
            failed: false,
            content: false,
            released: false,
            started: std::time::Instant::now(),
            first_token: None,
        }
    }

    /// 请求发出后被服务商明确拒绝：释放预留；其他错误保留预留等用量核对。
    pub(crate) fn rejected_by(&mut self, e: &LlmError) {
        if rejected(e) {
            self.handle.record_failure();
            self.released = true;
            self.handle.release(failure_code(e));
        } else {
            self.failed = true;
        }
    }

    /// 没有发出就放弃（Token 预算不够等）。
    pub(crate) fn release(&mut self, reason: &str) {
        self.released = true;
        self.handle.release(reason);
    }

    fn observe(&mut self, chunk: &std::result::Result<StreamChunk, LlmError>) {
        match chunk {
            Ok(StreamChunk::Usage(usage)) => self.usage = Some(*usage),
            Ok(StreamChunk::Finish(reason)) => {
                self.failed |= *reason == crate::FinishReason::Error;
                self.complete = !matches!(
                    reason,
                    crate::FinishReason::Interrupted | crate::FinishReason::Error | crate::FinishReason::LoopAborted
                );
            }
            // 空文本/空思考分片属于网络保活心跳，不算有效模型内容，不得提前记录首 Token 时间。
            Ok(StreamChunk::Text(t)) if t.is_empty() => {}
            Ok(StreamChunk::Reasoning(r)) if r.is_empty() => {}
            Ok(_) => {
                self.content = true;
                self.first_token.get_or_insert_with(std::time::Instant::now);
            }
            Err(e) => self.error = Some(e.clone()),
        }
    }
}

pub(crate) fn track_usage(stream: ChunkStream, receipt: Option<UsageReceipt>) -> ChunkStream {
    let Some(mut receipt) = receipt else { return stream };
    Box::pin(stream.inspect(move |chunk| receipt.observe(chunk)))
}

#[cfg(test)]
mod plan_and_keys_tests {
    use super::*;
    use crate::llm::{KeyAccount, ModelInfo, ProviderQuirks};
    use crate::settings::PlanModeConfig;

    struct StaticProviders(Vec<ProviderConfig>);
    impl ProviderDirectory for StaticProviders {
        fn providers(&self) -> Vec<ProviderConfig> {
            self.0.clone()
        }
    }

    fn make_provider(id: &str, url: &str, models: &[&str], keys: Vec<KeyAccount>) -> ProviderConfig {
        ProviderConfig {
            id: id.into(),
            name: id.into(),
            protocol: "openai-chat".into(),
            base_url: url.into(),
            api_key: Some("primary-key".into()),
            api_key_env: None,
            headers: Default::default(),
            model_headers: Default::default(),
            keys,
            models: models.iter().map(|m| ModelInfo::new(*m)).collect(),
            quirks: ProviderQuirks::default(),
            local: false,
        }
    }

    #[tokio::test]
    async fn 规划模式双模型切换与退出恢复及接收方保护() {
        let rt = tokio::runtime::Handle::current();
        let settings = RuntimeSettings {
            default_model: Some(ModelRef::new("same", "normal")),
            default_reasoning_effort: ReasoningEffort::Low,
            plan: PlanModeConfig {
                auto_switch: true,
                planner_model: Some(ModelRef::new("same", "strong")),
                planner_effort: Some(ReasoningEffort::Max),
                executor_model: None, // 未指定时应自动恢复进入规划前的模型
                executor_effort: None,
            },
            ..Default::default()
        };
        let harness = Harness::builder(rt)
            .providers(Arc::new(StaticProviders(vec![
                make_provider("same", "https://api.example.com/v1", &["normal", "strong"], vec![]),
                make_provider("other", "https://other.example.com/v1", &["strong2"], vec![]),
            ])))
            .settings(move || settings.clone())
            .build();
        let session = harness.new_session(std::env::temp_dir()).unwrap();
        assert_eq!(session.meta().model, Some(ModelRef::new("same", "normal")));

        // 进入规划模式 -> 自动切到强模型 + Max 思考强度
        let warn = harness.switch_permission_mode(&session.id, PermissionMode::Plan).unwrap();
        assert!(warn.is_none());
        assert_eq!(session.meta().model, Some(ModelRef::new("same", "strong")));
        assert_eq!(session.meta().reasoning_effort, ReasoningEffort::Max);
        assert_eq!(session.meta().pre_plan_model, Some(ModelRef::new("same", "normal")));

        // 退出规划模式 -> 自动恢复进入前的普通模型 + Low 思考强度
        let warn = harness.switch_permission_mode(&session.id, PermissionMode::AutoEdit).unwrap();
        assert!(warn.is_none());
        assert_eq!(session.meta().model, Some(ModelRef::new("same", "normal")));
        assert_eq!(session.meta().reasoning_effort, ReasoningEffort::Low);
        assert!(session.meta().pre_plan_model.is_none());
    }

    #[tokio::test]
    async fn 多密钥轮换跳过冷却中的_key() {
        let rt = tokio::runtime::Handle::current();
        let harness = Harness::builder(rt).build();
        let k1 = KeyAccount {
            id: "k1".into(),
            name: "Key 1".into(),
            api_key: Some("secret-1".into()),
            weight: 1,
            ..Default::default()
        };
        let k2 = KeyAccount {
            id: "k2".into(),
            name: "Key 2".into(),
            api_key: Some("secret-2".into()),
            weight: 1,
            ..Default::default()
        };
        let p = make_provider("demo", "https://api.example.com/v1", &["m1"], vec![k1, k2]);

        let (key_a, id_a) = harness.select_provider_key(Some("s1"), &p);
        assert_eq!(key_a.as_deref(), Some("secret-1"));
        assert_eq!(id_a.as_deref(), Some("demo#k1"));

        // 同一会话在 k1 健康期间应保持亲和，即使权重更高也不会来回跳 Key 破坏提示词缓存
        let (key_same, id_same) = harness.select_provider_key(Some("s1"), &p);
        assert_eq!(key_same.as_deref(), Some("secret-1"));
        assert_eq!(id_same.as_deref(), Some("demo#k1"));

        // 将 k1 标为冷却后应自动选到 k2
        harness.health().mark_failed("demo#k1", "429");
        let (key_b, id_b) = harness.select_provider_key(Some("s1"), &p);
        assert_eq!(key_b.as_deref(), Some("secret-2"));
        assert_eq!(id_b.as_deref(), Some("demo#k2"));
    }

    #[test]
    fn 空心跳分片不提前触发首_token_计时() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        struct TimingHandle(Arc<Mutex<Option<crate::billing::RequestTiming>>>);
        impl crate::billing::RequestReceipt for TimingHandle {
            fn dispatched(&self) -> Result<(), String> {
                Ok(())
            }
            fn record_timing(&self, timing: crate::billing::RequestTiming) {
                *self.0.lock() = Some(timing);
            }
            fn release(&self, _: &str) {}
            fn finish(&self, _: Option<crate::Usage>, _: bool) {}
        }

        let captured = Arc::new(Mutex::new(None));
        {
            let mut receipt = super::UsageReceipt::new(Box::new(TimingHandle(captured.clone())));
            receipt.observe(&Ok(crate::StreamChunk::Text(String::new())));
            assert!(receipt.first_token.is_none());
            assert!(!receipt.content);
            std::thread::sleep(std::time::Duration::from_millis(35));
            receipt.observe(&Ok(crate::StreamChunk::Text("hello".into())));
            assert!(receipt.first_token.is_some());
            assert!(receipt.content);
            receipt.observe(&Ok(crate::StreamChunk::Finish(crate::FinishReason::Stop)));
        }
        let timing = captured.lock().expect("timing should be recorded");
        assert!(
            timing.ttft_ms.is_some_and(|ms| ms >= 30),
            "ttft_ms should reflect real first token latency, got {:?}",
            timing.ttft_ms
        );
    }
}
