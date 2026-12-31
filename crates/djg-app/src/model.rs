//! 界面共用的状态：会话列表、每个会话的转录投影、待处理的审批与提问、当前选择。
//!
//! 引擎的事件在后台线程产生，这里在 GPUI 的主线程上把它们折进状态；
//! 所有视图只读这份状态，改状态都走这里的方法。

use std::cell::{Ref, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;

use djg_core::schedule::Task;
use djg_core::transcript::Transcript;
use djg_core::{
    AgentStatus, AllowScope, Answers, ApprovalDecision, Choice, HarnessEvent, LiveEvent, ModelRef, Outcome, Part,
    PendingInteraction, PermissionMode, PreferenceProblem, ProviderConfig, QueuedMessage, ReasoningEffort, RouteError,
    RouteQuery, SandboxMode, SendMode, SessionMeta, SessionPatch, TaskKind, ToolDisplay,
};
use djg_plugins::App as Core;
use djg_plugins::config::{AppMode, TabState, UiSettings};
use djg_plugins::prompts::OversizedInstruction;
use djg_plugins::workbench::WorktreeRecord;
use djg_plugins::workbench::notify::Notification;
use djg_plugins::workbench::workspace::WorkspaceEntry;
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, SharedString, Window};

use crate::kit;
use crate::settings::SettingsTab;
use crate::tabs::{AttachmentTarget, DiffTarget, Tab, TabId, TabKind, Tabs};

/// 不属于任何项目的对话在界面上的名字。
pub fn global_label() -> &'static str {
    ::djg_l10n::t!("全局任务")
}

/// 侧边栏排序方式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SidebarSort {
    #[default]
    Custom,
    Recent,
}

impl SidebarSort {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Custom => "custom",
            Self::Recent => "recent",
        }
    }

    pub fn parse(s: Option<&str>) -> Self {
        match s {
            Some("recent") => Self::Recent,
            _ => Self::Custom,
        }
    }
}

/// 左右侧栏的宽度范围（逻辑像素）。右侧栏没有上限：想把对话压窄、把右边拉宽都行，
/// 只受窗口宽度和对话区最小宽度的限制。
pub const SIDEBAR_MIN: f32 = 220.;
pub const SIDEBAR_MAX: f32 = 520.;
pub const SIDEBAR_DEFAULT: f32 = 272.;
pub const PANEL_MIN: f32 = 280.;
pub const PANEL_DEFAULT: f32 = 420.;
/// 中间的对话区至少这么宽，再窄输入框下面的按钮和状态栏就放不下了。只有窗口窄到连两个缩到最小的侧栏
/// （220 + 280）都放不下它的时候，对话区才会比它更窄。
pub const CHAT_MIN: f32 = 420.;

/// 还没有会话时（新对话的草稿）composer 上选的设置；发出第一条消息时带进新会话。
#[derive(Clone, Debug)]
pub struct Draft {
    pub model: Option<ModelRef>,
    pub effort: ReasoningEffort,
    pub mode: PermissionMode,
    pub sandbox: SandboxMode,
    pub tool_mode: djg_core::ToolMode,
    /// 这个新对话放进独立工作目录（只管这一个新对话，发出第一条消息之后就关掉）。
    pub worktree: bool,
    pub memory_mode: Option<djg_core::memory::MemoryMode>,
}

/// 当前项目能不能在输入框上提供「独立工作目录」：后台看一眼它是不是有提交的 Git 仓库。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeOffer {
    /// 可以：项目现在所在的分支（游离 HEAD 时没有）。
    Ready { branch: Option<String> },
    /// 不是仓库、还没有提交、没装 git：不提供。
    Unavailable,
}

/// 探测结果多久之后重新看一遍（仓库可能刚有了第一次提交）。
const OFFER_TTL: Duration = Duration::from_secs(30);

/// 标了任务类型之后，按规则会选谁：输入框上方预览条的内容。
#[derive(Clone)]
pub struct RoutePreview {
    pub kind: TaskKind,
    pub outcome: Result<Outcome, RouteError>,
}

/// 输入框草稿的键：每个会话一份，每个项目的新对话各一份（互不串味）。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DraftKey {
    Session(String),
    NewChat(PathBuf),
}

/// 预览缓存的键：这些都没变，预览就不用重算（设置、服务商变了在 `config_changed` 里清缓存）。
#[derive(Clone, PartialEq, Eq)]
struct PreviewStamp {
    chat: DraftKey,
    kind: TaskKind,
    busy: bool,
    /// 会话上一次有动静的时间（毫秒）：每一轮做完都会变，账本里的用量跟着变。
    updated_at: Option<i64>,
    model: Option<ModelRef>,
    workspace: PathBuf,
}

/// 对话消息附件标签页要展示的内容。
#[derive(Clone)]
pub enum AttachmentContent {
    Text { name: String, kind: String, content: String },
    Image { media_type: String, image: Arc<gpui_kit::Image> },
}

/// 一个已加载会话在界面里的样子。
pub struct SessionView {
    pub meta: SessionMeta,
    pub transcript: Transcript,
    last_seq: u64,
    /// 用户消息里解码后的图片缓存：`(事件序号, 该消息内图片序号)` → 可直接渲染的图片。
    pub user_images: HashMap<(u64, usize), Arc<gpui_kit::Image>>,
    _storage_guard: Arc<dyn Send + Sync>,
}

/// 恢复进输入框的文件附件草稿。
#[derive(Clone, Debug)]
pub struct ComposerFileDraft {
    pub name: String,
    pub kind: String,
    pub text: String,
    pub source_path: Option<PathBuf>,
}

/// 恢复进输入框的图片附件草稿（原始字节）。
#[derive(Clone, Debug)]
pub struct ComposerImageDraft {
    pub media_type: String,
    pub bytes: Vec<u8>,
    pub name: Option<String>,
}

/// 通知视图做事情的事件（状态变化本身走 `cx.notify()`）。
#[derive(Clone, Debug)]
pub enum ModelEvent {
    /// 把键盘焦点给输入框。
    FocusComposer,
    /// 把文字放进输入框。
    Fill(String),
    /// 把正文与文件、图片附件一起放回输入框（「编辑并重发」、队列撤回修改）。
    FillDraft { text: String, files: Vec<ComposerFileDraft>, images: Vec<ComposerImageDraft> },
    /// 把没发出去的文字还给输入框：排队的消息撤回、停止时清掉的队列。
    /// 输入框里已经有字就接在这段后面，不覆盖。
    Restore(String),
    /// 聊天区滚到最新处（用户刚发了消息）。
    ScrollToEnd,
    /// 弹出设置（全局前置的模态框）；带页就翻到那一页，已经开着也只是翻页。
    OpenSettings(Option<SettingsTab>),
    /// 在输入框光标处插入文字（比如文件树里的「加入对话」）。
    Insert(String),
    /// 把键盘焦点给前台的终端标签。
    FocusTerminal,
    /// 开一个新终端，工作目录是这个文件夹。
    NewTerminal(PathBuf),
    /// 弹出会话搜索（顶栏上的放大镜、⌘K）。
    OpenSearch,
    /// 打开当前对话内查找（⌘F）。
    /// 在当前对话里打开查找栏（⌘F）。
    FindInChat,
    /// 切换对话右上角的会话信息浮窗（⌘⇧I）。
    ToggleSessionInfo,
    /// 一句不打断操作的提示（权限刚变化、审批已被别处处理……）。
    Notice(String),
    /// 即将加载的指令文件（`AGENTS.md` / `CLAUDE.md`）超过设定阈值，弹窗提醒用户优化。
    OversizedInstructions { files: Vec<OversizedInstruction>, threshold_kb: u64 },
}

impl EventEmitter<ModelEvent> for Model {}

/// 高频流式增量通知脉冲：仅由 `ChatView` 与 `MetricsBar` 订阅，避免逐 Token 输出唤醒全应用 20+ 处视图重绘。
pub struct StreamPulse;

/// 定时任务页的展示快照：任务清单，和哪些任务的接收方变了。设置页每一帧都要读，而取一次要深拷贝整张清单
/// （每条任务带着最近一百次运行）、再逐个去问项目偏好（一次数据库查询），所以只在清单真的换了的时候重取。
#[derive(Default)]
pub(crate) struct ScheduleView {
    /// 取这份清单时调度器的版本；还没取过是 `None`。
    revision: Option<u64>,
    /// 上次核对「接收方变了没有」的时刻。项目偏好和模型服务的地址改了没有广播，隔一会儿要重新核对。
    checked: Option<Instant>,
    pub(crate) tasks: Vec<Task>,
    /// 模型服务的接收方和用户上次确认的不一样的任务（编号）。
    moved: HashSet<String>,
}

/// 「接收方变了没有」多久重新核对一遍。配置本身就是一秒一读，比这更快也看不到更新的东西。
const RECIPIENT_RECHECK: Duration = Duration::from_secs(1);

impl ScheduleView {
    /// 这个任务的模型服务接收方和用户上次确认的不一样：打开任务重新保存之前它不会运行。
    pub(crate) fn recipient_changed(&self, task: &Task) -> bool {
        self.moved.contains(&task.id)
    }
}

pub struct Model {
    pub core: Core,
    pub stream_pulse: Entity<StreamPulse>,
    /// 右侧栏里的标签：页面（文件、Git、会话详情）、文件、Diff、终端。中间主区没有标签，
    /// 只放 `chat` 这一个对话；要同时看别的东西，就在右侧栏里开标签。
    pub tabs: Tabs,
    /// 中间主区正在看的对话（`None` 是新对话的草稿）。
    chat: Option<String>,
    pub task_center_open: bool,
    /// 要在某个对话里滚到的事件序号（任务中心「定位到这里」）：对话列表准备好以后取走。
    focus_seq: Option<(String, u64)>,
    /// 看过的对话，供顶栏的后退、前进。
    history: ChatHistory,
    /// 左侧栏（会话列表）。
    pub sidebar_open: bool,
    pub sidebar_width: f32,
    /// 右侧栏（一排标签加当前标签的内容）：开着没有、多宽。
    pub panel_open: bool,
    pub panel_width: f32,
    /// 当前项目：文件树、Git 面板、新终端和新对话都以它为根。点开会话时跟着会话走。
    pub workspace: PathBuf,
    /// 侧栏里「已归档」一节是否展开（每次启动都是收起的）。
    pub archived_open: bool,
    pub draft: Draft,
    /// 草稿的模型和思考强度是按哪个项目取的：项目换了就重新取（同一个项目里手动选的保留）。
    draft_for: PathBuf,
    /// 这个项目选定的模型现在用不了：草稿里先显示全局默认，输入框上提示，发送时被拒绝并说明原因。
    draft_problem: Option<PreferenceProblem>,
    /// 各项目偏好里的上下文上限（工作区 → 选定的模型和上限）：用量条每帧都要读，不能每次都去查库。
    /// 偏好或配置变了就清空重取。
    window_limits: RefCell<HashMap<PathBuf, Option<(ModelRef, u64)>>>,
    /// 任务路由：下一条消息标的任务类型，以及它属于哪个对话（或哪个项目的新对话草稿）。
    /// 发出去、换了对话、手动选了模型就清掉：它只管这一条。
    route_mark: Option<(DraftKey, TaskKind)>,
    /// 路由预览的缓存：算一次要读上下文、估价，输入框每帧都要读，不能每帧重算。
    route_cache: RefCell<Option<(PreviewStamp, RoutePreview)>>,
    /// 定时任务页的快照：调度器的清单换了才重取，见 [`ScheduleView`]。
    schedule_view: RefCell<ScheduleView>,
    /// 独立工作目录的全部登记（含已清理的），新的在前：侧栏把里面的会话归回原项目，标题和输入框上的提示也查它。
    worktrees: Vec<WorktreeRecord>,
    workspaces: Vec<WorkspaceEntry>,
    workspace_paths: RefCell<Vec<PathBuf>>,
    /// 会话 → 它的独立目录是从哪个项目文件夹建的（侧栏每帧都要查）。
    worktree_homes: HashMap<String, PathBuf>,
    /// 输入框上「独立工作目录」的探测结果：只对记着的那个项目文件夹有效。
    worktree_offer: Option<(PathBuf, WorktreeOffer, Instant)>,
    /// 正在探测的项目文件夹（同一个别重复探测）。
    worktree_probing: Option<PathBuf>,
    /// 打开了开关的新对话：原工作目录里没提交的改动和没跟踪的新文件各有多少（它们不会带进独立目录）。
    worktree_pending: Option<(usize, usize)>,
    /// 正在建独立目录（大仓库要几秒）：这时新对话不能再发。
    worktree_preparing: bool,
    /// 上一次没建成的原因，留在输入框上方，直到下一次尝试或关掉开关。
    worktree_error: Option<String>,
    sessions: Vec<SessionMeta>,
    layout_loaded: bool,
    /// Provider 清单的缓存：每帧都要读，配置变了（`config_changed`）才重取。
    providers: Vec<ProviderConfig>,
    views: HashMap<String, SessionView>,
    interactions: Vec<PendingInteraction>,
    statuses: HashMap<String, AgentStatus>,
    notified_runs: HashMap<String, i64>,
    /// 调度器的状态变过几次：日报等界面据此决定要不要重新取数，不必每一帧都去折会话。
    pub schedules_rev: u64,
    /// 多模型比较有过几次进展（某一路出了新内容、结束或被取消）：比较对话据此重新取数。
    pub comparisons_rev: u64,
    /// 站内提醒里还没看的有几条。
    pub unread_notes: u32,
    /// 其中检查组汇总有几条：任务中心和设置里「检查日报」按钮上的数字。
    pub unread_summaries: u32,
    /// 站内提醒变过几次（新增、已读、删除）：通知中心据此决定要不要重新取数。
    pub notes_rev: u64,
    pub(crate) storage_cleanup_running: bool,
    pub(crate) storage_cleanup_rev: u64,
    pub(crate) storage_cleanup_error: Option<String>,
    /// 已经弹过系统通知的站内提醒；启动时已经躺在那里的不再弹。
    delivered_notes: HashSet<String>,
    /// 每个会话、以及每个项目的新对话草稿输入框里没发出去的文字。
    drafts: HashMap<DraftKey, String>,
    /// 用户手动展开/收起过的卡片：`会话/行标识` → 是否展开。没记录的走各自的默认。
    open: HashMap<String, HashMap<String, bool>>,
    open_rev: u64,
    /// 侧栏里收起了的项目（工作区路径），会记进配置文件。
    collapsed: HashSet<String>,
    /// 用户主动添加到侧栏的项目目录。
    sidebar_projects: Vec<String>,
    /// 侧栏置顶的项目路径。
    pinned_projects: HashSet<String>,
    /// 侧栏项目的自定义排序顺序。
    project_order: Vec<String>,
    /// 每个项目内会话的自定义排序顺序。
    session_order: HashMap<String, Vec<String>>,
    /// 侧栏排序方式。
    pub sidebar_sort: SidebarSort,
    /// 侧栏是否只显示未读会话。
    pub unread_only: bool,
    /// 前台的文件编辑器该拿键盘焦点了（编辑器自己在画的时候取走这个请求，它可能还在读文件）。
    editor_focus: bool,
    /// 已经弹窗提醒过「体积过大」的指令文件路径：同一次运行里不重复打扰；优化回阈值以内后再超过会重新提醒。
    warned_instructions: HashSet<PathBuf>,
    /// 下一个旁白提问标签编号。
    next_side_question_id: u64,
    next_browser_id: u64,
    /// 打开新浏览器标签时带入的初始地址（建好 `BrowserView` 后取走）。
    pub pending_browser_urls: std::collections::HashMap<u64, String>,
    /// 打开新附件标签时带入的内容（建好 `AttachmentView` 后取走）。
    pub pending_attachments: HashMap<AttachmentTarget, AttachmentContent>,
    /// 运行监控面板的固定目标；为空时跟随当前选中的会话。
    pub harness_monitor_pin: Option<crate::harness_monitor::MonitorPin>,
    /// 各会话的有界诊断追踪器（独立于聊天视图可见性，不复制逐 Token 正文）。
    pub diagnostics: HashMap<String, djg_core::DiagnosticTracker>,
    /// 工作目录探测代次：切换项目时丢弃旧项目的慢探测结果。
    worktree_probe_gen: u64,
    /// 工作目录未提交改动计数代次：连续开关时丢弃过期结果。
    worktree_pending_gen: u64,
    /// 这是离线演示窗口里的那个 Model：欢迎页不放项目选择和连接模型的卡片。
    pub demo: bool,
}

impl Model {
    pub fn new(core: Core, cx: &mut Context<Self>) -> Self {
        let settings = core.harness.settings();
        let config = core.config.get();
        // 上次用的项目；没有（第一次用、文件夹没了）就是全局任务的工作文件夹，不再拿整个主目录当工作区
        let workspace = config
            .ui
            .last_workspace
            .as_deref()
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .or_else(|| core.config.ensure_default_workspace().ok())
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("/"));
        let draft = Draft {
            model: settings.default_model.clone().or_else(|| core.harness.fallback_model()),
            effort: settings.default_reasoning_effort,
            mode: settings.default_permission_mode,
            sandbox: settings.default_sandbox_mode,
            tool_mode: settings.default_tool_mode,
            worktree: false,
            memory_mode: None,
        };
        let collapsed = config.ui.collapsed_projects.iter().cloned().collect();
        let sidebar_projects = config.ui.sidebar_projects.clone();
        let pinned_projects = config.ui.pinned_projects.iter().cloned().collect();
        let project_order = config.ui.project_order.clone();
        let session_order = config.ui.session_order.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let sidebar_sort = SidebarSort::parse(config.ui.sidebar_sort.as_deref());
        let interactions = core.harness.interactions().pending_all();
        let core_providers = core.harness.providers();

        let rx = core.harness.subscribe();
        cx.spawn(async move |this, cx| {
            while let Ok(first) = rx.recv().await {
                // 稍等一帧，把这段时间里到的事件一起处理：流式输出每秒几十个片段，
                // 不必每个片段都重绘一次。
                cx.background_executor().timer(Duration::from_millis(16)).await;
                let mut batch = vec![first];
                while let Ok(more) = rx.try_recv() {
                    batch.push(more);
                    if batch.len() >= 2048 {
                        break;
                    }
                }
                if this.update(cx, |model, cx| model.apply(batch, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        let notified_runs =
            core.schedules.list().into_iter().filter_map(|task| Some((task.id, task.last_run?.finished_at?))).collect();
        let unread = core.workbench.notifications(None, true, 100).unwrap_or_default();
        let unread_notes = core.workbench.unread_notifications().unwrap_or(0);
        let unread_summaries = core.workbench.unread_notifications_of("summary").unwrap_or(0);
        let delivered_notes = unread.into_iter().map(|note| note.id).collect();
        let stream_pulse = cx.new(|_| StreamPulse);
        let mut this = Self {
            stream_pulse,
            tabs: Tabs::default(),
            history: ChatHistory::new(None),
            chat: None,
            task_center_open: false,
            focus_seq: None,
            sidebar_open: true,
            sidebar_width: config
                .ui
                .sidebar_width
                .map_or(SIDEBAR_DEFAULT, |w| (w as f32).clamp(SIDEBAR_MIN, SIDEBAR_MAX)),
            panel_open: config.ui.panel_open.unwrap_or(false),
            panel_width: config.ui.panel_width.map_or(PANEL_DEFAULT, |w| (w as f32).max(PANEL_MIN)),
            draft_for: workspace.clone(),
            draft_problem: None,
            window_limits: RefCell::default(),
            route_mark: None,
            route_cache: RefCell::default(),
            schedule_view: RefCell::default(),
            worktrees: Vec::new(),
            workspace_paths: RefCell::default(),
            workspaces: core.workbench.workspaces().unwrap_or_default(),
            worktree_homes: HashMap::new(),
            worktree_offer: None,
            worktree_probing: None,
            worktree_pending: None,
            worktree_preparing: false,
            worktree_error: None,
            workspace,
            archived_open: false,
            draft,
            sessions: Vec::new(),
            layout_loaded: false,
            providers: core_providers,
            views: HashMap::new(),
            interactions,
            statuses: HashMap::new(),
            notified_runs,
            schedules_rev: 0,
            comparisons_rev: 0,
            unread_notes,
            unread_summaries,
            notes_rev: 0,
            storage_cleanup_running: false,
            storage_cleanup_rev: 0,
            storage_cleanup_error: None,
            delivered_notes,
            drafts: HashMap::new(),
            open: HashMap::new(),
            open_rev: 0,
            collapsed,
            sidebar_projects,
            pinned_projects,
            project_order,
            session_order,
            sidebar_sort,
            unread_only: false,
            editor_focus: false,
            next_side_question_id: 1,
            next_browser_id: 1,
            pending_browser_urls: std::collections::HashMap::new(),
            pending_attachments: HashMap::new(),
            harness_monitor_pin: None,
            diagnostics: HashMap::new(),
            worktree_probe_gen: 0,
            worktree_pending_gen: 0,
            warned_instructions: HashSet::new(),
            demo: false,
            core,
        };
        // 草稿里的模型要按这个项目的偏好取，不是直接用全局默认
        this.refresh_draft();
        this.load_worktrees();
        this
    }

    // ---- 读 ----------------------------------------------------------------------------------

    /// 顶层会话（含已归档的），最近活动的在前。
    pub fn sessions(&self) -> &[SessionMeta] {
        &self.sessions
    }

    /// 中间主区正在看的对话的会话 id（新对话草稿没有）。
    pub fn selected(&self) -> Option<&str> {
        self.chat.as_deref()
    }

    /// 输入框草稿的键：每个会话一份，每个项目的新对话各一份。
    pub fn chat_key(&self) -> DraftKey {
        match &self.chat {
            Some(id) => DraftKey::Session(id.clone()),
            None => DraftKey::NewChat(self.workspace.clone()),
        }
    }

    /// 顶栏上的后退、前进能不能点。
    pub fn can_go_back(&self) -> bool {
        self.history.can_back()
    }

    pub fn can_go_forward(&self) -> bool {
        self.history.can_forward()
    }

    /// 最近看过的对话（含当前这个）：聊天区只给它们留着滚动位置。
    pub fn recent_chats(&self) -> impl Iterator<Item = &str> {
        self.history.ids()
    }

    pub fn is_project_collapsed(&self, workspace: &Path) -> bool {
        self.collapsed.contains(&workspace.display().to_string())
    }

    /// 定时任务页的快照：调度器的清单换了才重新取；清单没换的话，接收方最多隔 [`RECIPIENT_RECHECK`] 核对一遍。
    pub(crate) fn schedule_view(&self) -> Ref<'_, ScheduleView> {
        {
            let mut view = self.schedule_view.borrow_mut();
            let revision = self.core.schedules.revision();
            let relisted = view.revision != Some(revision);
            let due = view.checked.is_none_or(|at| at.elapsed() >= RECIPIENT_RECHECK);
            if relisted {
                view.tasks = self.core.schedules.list();
                view.revision = Some(revision);
            }
            if relisted || due {
                view.moved = view
                    .tasks
                    .iter()
                    .filter(|task| self.core.schedules.recipient_changed(task))
                    .map(|task| task.id.clone())
                    .collect();
                view.checked = Some(Instant::now());
            }
        }
        self.schedule_view.borrow()
    }

    /// 关掉窗口后，应用要不要留在后台：有会到点运行的定时任务，且设置里没关。
    /// 只有 macOS 这样：靠 Dock 图标把窗口再打开；Windows、Linux 上应用没有可以找回窗口的地方（没有托盘图标），
    /// 关掉窗口就是退出。
    pub fn stays_in_background(&self) -> bool {
        cfg!(target_os = "macos")
            && self.core.config.get().schedule.keep_running
            && (self.core.schedules.has_active() || self.has_activity())
    }

    /// 进程级定时检查，窗口关掉而应用还在运行时也会继续。仅正式桌面入口启动。
    pub(crate) fn start_storage_cleanup(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(60)).await;
                if this
                    .update(cx, |model, cx| {
                        let settings = &model.core.config.get().storage;
                        if settings.automatic && settings.has_rules() {
                            model.run_storage_cleanup(None, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(crate) fn storage_protected(&self) -> HashSet<String> {
        let mut ids: HashSet<_> = self
            .drafts
            .iter()
            .filter_map(|(key, text)| match key {
                DraftKey::Session(id) if !text.is_empty() => Some(id.clone()),
                _ => None,
            })
            .collect();
        ids.extend(self.chat.iter().cloned());
        ids.extend(self.statuses.keys().cloned());
        ids.extend(self.interactions.iter().map(|interaction| interaction.root_session_id().to_owned()));
        ids
    }

    pub(crate) fn run_storage_cleanup(
        &mut self,
        plan: Option<djg_plugins::storage::CleanupPlan>,
        cx: &mut Context<Self>,
    ) {
        use djg_plugins::storage;

        if self.storage_cleanup_running {
            return;
        }
        self.storage_cleanup_running = true;
        let core = self.core.clone();
        let protected = self.storage_protected();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match plan {
                        Some(plan) => storage::run_manual(&core, plan, &protected).map(Some),
                        None => storage::run_due(&core, &protected, chrono::Utc::now()),
                    }
                })
                .await;
            let _ = this.update(cx, |model, cx| {
                model.storage_cleanup_running = false;
                match result {
                    Ok(Some(status)) => {
                        model.storage_cleanup_error = None;
                        model.storage_cleanup_rev += 1;
                        if let Some(run) = status.last_run.filter(|run| run.deleted > 0) {
                            let mut order_changed = false;
                            for id in run.deleted_ids {
                                order_changed |= model.clear_deleted_session_ui(&id);
                            }
                            if order_changed {
                                model.save_sidebar_layout();
                            }
                            model.refresh_note_counts();
                            if model.layout_loaded {
                                model.refresh_sessions();
                                model.save_ui();
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(e) => {
                        log::warn!("存储清理失败：{e}");
                        let message = if e.kind() == std::io::ErrorKind::WouldBlock {
                            ::djg_l10n::t!("另一个应用实例正在清理存储。").to_string()
                        } else {
                            e.to_string()
                        };
                        model.storage_cleanup_error = Some(message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 全局任务（不属于任何项目的对话）的工作文件夹。
    pub fn global_dir(&self) -> PathBuf {
        self.core.config.default_workspace()
    }

    /// 这个文件夹是不是全局任务的工作文件夹。
    pub fn is_global(&self, path: &Path) -> bool {
        path == self.global_dir()
    }

    pub fn workspace_label(&self, path: &Path) -> Option<&str> {
        self.workspace_entry(path).filter(|entry| entry.enabled || entry.independent).map(|entry| entry.name.as_str())
    }

    pub fn workspace_entries(&self) -> &[WorkspaceEntry] {
        &self.workspaces
    }

    pub fn workspace_entry(&self, path: &Path) -> Option<&WorkspaceEntry> {
        self.workspaces.iter().find(|entry| entry.path == path)
    }

    pub fn is_independent_workspace(&self, path: &Path) -> bool {
        if self.workspace_entry(path).is_some_and(|entry| entry.independent) {
            return true;
        }
        let managed = self.core.paths.home.join("workspace-dirs");
        path.starts_with(&managed)
    }

    pub fn recent_project_paths(&self) -> Vec<PathBuf> {
        self.core
            .config
            .get()
            .ui
            .recent_workspaces
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.is_dir() && !self.is_independent_workspace(p))
            .collect()
    }

    /// 面向界面的工作区摘要说明，不暴露内部 `workspace-dirs/<uuid>` 路径。
    pub fn workspace_summary(&self, path: &Path) -> Option<String> {
        let entry = self.workspace_entry(path)?;
        if !entry.enabled && !entry.independent {
            return None;
        }
        if !entry.enabled {
            return Some(::djg_l10n::t!("{}（已归档）", entry.name));
        }
        let mut lines = Vec::new();
        if entry.independent {
            if entry.folders.is_empty() {
                lines.push(::djg_l10n::t!("独立工作区 · 暂未关联目录").to_string());
            } else {
                lines.push(::djg_l10n::t!("独立工作区 · {} 个关联目录", entry.folders.len()));
            }
        } else {
            lines.push(::djg_l10n::t!("主目录：{}", kit::tilde(&entry.path)));
        }
        for folder in entry.folders.iter().take(6) {
            lines.push(format!("· {}", kit::tilde(folder)));
        }
        if entry.folders.len() > 6 {
            lines.push(::djg_l10n::t!("…… 还有 {} 个目录", entry.folders.len() - 6));
        }
        Some(lines.join("\n"))
    }

    /// 删除独立工作区：先归档其会话，再删库记录与 `workspace.md` / 内部目录，保留全部关联目录。
    pub fn delete_workspace(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let ws = self.core.workbench.workspace_by_id(id)?;
        if !ws.independent {
            return Err(::djg_l10n::t!("项目工作区不支持删除，请改为停用或归档。").into());
        }
        let primary = ws.primary.clone();
        let ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|meta| {
                !meta.is_archived() && self.worktree_homes.get(&meta.id).unwrap_or(&meta.workspace) == &primary
            })
            .map(|meta| meta.id.clone())
            .collect();
        for sid in ids {
            let _ = self.core.harness.archive_session(&sid, true);
            self.views.remove(&sid);
            self.forget_chat(&sid);
        }
        self.core.workbench.delete_workspace(id)?;
        let key = primary.display().to_string();
        self.sidebar_projects.retain(|p| p != &key);
        self.pinned_projects.remove(&key);
        self.project_order.retain(|p| p != &key);
        self.session_order.remove(&key);
        if self.collapsed.remove(&key) {
            self.save_collapsed();
        }
        self.save_sidebar_layout();
        let _ = self.core.config.update(|c| {
            c.ui.recent_workspaces.retain(|p| p != &key);
            if c.ui.last_workspace.as_deref() == Some(key.as_str()) {
                c.ui.last_workspace = None;
            }
        });
        self.refresh_sessions();
        self.reload_workspaces(cx);
        if self.workspace == primary {
            let _ = self.start_global_chat(cx);
        }
        self.save_ui();
        cx.notify();
        Ok(())
    }

    /// 切换到已有对话。空工作区使用它自己的新对话草稿。
    pub fn switch_workspace(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let ws = self.core.workbench.workspace_by_id(id)?;
        if !ws.enabled || !ws.primary.is_dir() {
            return Err(::djg_l10n::t!("工作区当前不可打开，请在管理工作区中检查状态。").into());
        }
        self.reload_workspaces(cx);
        if let Some(session) = self
            .sessions
            .iter()
            .filter(|meta| self.group_of(meta) == ws.primary && !meta.is_archived())
            .max_by_key(|meta| session_activity_time(meta))
        {
            let id = session.id.clone();
            self.browse_project(ws.primary, cx);
            self.select(Some(id), cx);
        } else {
            self.set_workspace(ws.primary, cx);
        }
        Ok(())
    }

    /// 文件树和 @ 补全共用同一份目录快照。工具运行时仍会独立核对目录身份。
    pub fn workspace_paths(&self) -> Vec<PathBuf> {
        let mut paths = self.workspace_paths.borrow_mut();
        if paths.first() != Some(&self.workspace) {
            paths.clear();
            paths.push(self.workspace.clone());
            if !self.workspaces.is_empty()
                && !self.is_global(&self.workspace)
                && let Ok(Some(layout)) = self.core.harness.workspace_for_path(&self.workspace)
            {
                paths.extend(layout.linked);
            }
        }
        paths.clone()
    }

    pub fn reload_workspaces(&mut self, cx: &mut Context<Self>) {
        self.workspace_paths.get_mut().clear();
        if let Ok(workspaces) = self.core.workbench.workspaces() {
            self.workspaces = workspaces;
        }
        self.route_cache.borrow_mut().take();
        cx.notify();
    }

    /// 文件夹在界面上的名字：全局任务的工作文件夹在办公模式叫「办公文件夹」、其余叫「全局任务」，其余用文件夹名。
    pub fn project_label(&self, path: &Path) -> String {
        if self.is_global(path) {
            if self.is_work_mode() {
                return ::djg_l10n::t!("办公文件夹").to_string();
            }
            return global_label().to_string();
        }
        if let Some(label) = self.workspace_label(path) {
            return label.to_owned();
        }
        match self.worktree_containing(path) {
            // 独立目录的名字是时间戳，没有信息量：写成「项目 · 分支」
            Some(rec) => ::djg_l10n::t!(
                "{project} · {branch}";
                project: kit::dir_name(&rec.origin_dir),
                branch: rec.branch.as_str()
            ),
            None => kit::dir_name(path),
        }
    }

    pub fn view(&self, id: &str) -> Option<&SessionView> {
        self.views.get(id)
    }

    pub fn current(&self) -> Option<&SessionView> {
        self.selected().and_then(|id| self.views.get(id))
    }

    pub fn status(&self, id: &str) -> AgentStatus {
        self.statuses.get(id).copied().unwrap_or_default()
    }

    pub fn is_busy(&self, id: &str) -> bool {
        self.status(id).is_busy() || self.interactions.iter().any(|p| p.root_session_id() == id)
    }

    pub fn current_busy(&self) -> bool {
        self.selected().is_some_and(|id| self.is_busy(id))
    }

    /// 测试里直接让界面认为某个会话在忙：忙闲平时靠事件告知，而测试平台会把别的线程来的事件判成「不确定」。
    #[cfg(test)]
    pub(crate) fn pretend_busy(&mut self, id: &str) {
        self.statuses.insert(id.to_owned(), AgentStatus::Thinking);
    }

    /// 某个根会话下等着用户处理的审批与提问（含子 Agent 发起的）。
    pub fn pending_for(&self, root: &str) -> Vec<&PendingInteraction> {
        self.interactions.iter().filter(|p| p.root_session_id() == root).collect()
    }

    pub fn waiting_user(&self, root: &str) -> bool {
        self.interactions.iter().any(|p| p.root_session_id() == root)
    }

    /// 这个审批或提问还在等用户处理吗（通知中心据此区分「等着处理」和「已经处理」）。
    pub fn interaction_pending(&self, id: &str) -> bool {
        self.interactions.iter().any(|p| p.id() == id)
    }

    pub fn providers(&self) -> &[ProviderConfig] {
        &self.providers
    }

    pub fn provider(&self, id: &str) -> Option<&ProviderConfig> {
        self.providers.iter().find(|p| p.id == id)
    }

    /// 还没配好任何能用的模型（没有密钥，也不是本地服务）。
    pub fn needs_setup(&self) -> bool {
        !self.providers.iter().any(|p| p.api_key.is_some() || is_local(p))
    }

    /// 当前生效的使用模式：未设置时（含老用户升级）默认按编程模式运行。
    pub fn app_mode(&self) -> AppMode {
        self.core.config.get().ui.app_mode.unwrap_or(AppMode::Coding)
    }

    /// 当前是否处于办公模式。
    pub fn is_work_mode(&self) -> bool {
        self.app_mode().is_work()
    }

    /// 全新首次打开时展示「办公 / 编程」模式选择；老用户（已有会话、工作区或已配模型）不弹窗打扰。
    pub fn needs_mode_selection(&self) -> bool {
        if self.demo {
            return false;
        }
        let cfg = self.core.config.get();
        cfg.ui.app_mode.is_none()
            && !cfg.ui.onboarding_dismissed
            && self.sessions.is_empty()
            && cfg.ui.last_workspace.is_none()
            && cfg.ui.recent_workspaces.is_empty()
            && self.needs_setup()
    }

    /// 切换使用模式并立即落盘。`first_pick` 为真表示来自首次打开引导。
    pub fn set_app_mode(&mut self, mode: AppMode, first_pick: bool, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.config.update(|c| c.ui.app_mode = Some(mode)).map_err(|e| e.to_string())?;
        if mode.is_work() {
            self.task_center_open = false;
            self.draft.worktree = false;
            let dock = cx.try_global::<crate::terminaldock::DockHandle>().map(|h| h.0.clone());
            let to_close: Vec<TabId> = self
                .tabs
                .list()
                .iter()
                .filter(|t| match &t.kind {
                    TabKind::Git | TabKind::NetworkMonitor | TabKind::Diff(_) => true,
                    TabKind::Terminal(n) => dock.as_ref().is_none_or(|d| !d.read(cx).busy(*n, cx)),
                    _ => false,
                })
                .map(|t| t.id)
                .collect();
            if !to_close.is_empty() {
                self.close_tabs(to_close, cx);
            }
            if first_pick {
                self.panel_open = false;
            }
            self.start_global_chat(cx)?;
        }
        cx.notify();
        Ok(())
    }

    /// 这个会话能用的上下文窗口大小（token）：模型自己的，再受项目偏好里的上限约束（和引擎压缩时用的是同一个算法）。
    pub fn context_window(&self, meta: &SessionMeta) -> u64 {
        let default = self.core.harness.settings().default_context_window;
        let Some(model) = self.core.harness.resolve_model(meta) else { return default };
        let nominal =
            self.provider(&model.provider).and_then(|p| p.model(&model.model)?.context_window).unwrap_or(default);
        let limit = self
            .window_limits
            .borrow_mut()
            .entry(meta.workspace.clone())
            .or_insert_with(|| match self.core.harness.project_preference(&meta.workspace) {
                Ok(Some(preference)) => preference.context_limit.map(|limit| (preference.model, limit)),
                _ => None,
            })
            .clone()
            .filter(|(preferred, _)| *preferred == model)
            .map(|(_, limit)| limit);
        djg_core::limited_window(nominal, limit)
    }

    pub fn open_state(&self, sid: &str, key: &str) -> Option<bool> {
        self.open.get(sid).and_then(|m| m.get(key)).copied()
    }

    pub fn open_revision(&self) -> u64 {
        self.open_rev
    }

    pub fn set_open(&mut self, sid: &str, key: &str, open: bool, cx: &mut Context<Self>) {
        self.open.entry(sid.to_string()).or_default().insert(key.to_string(), open);
        self.open_rev += 1;
        cx.notify();
    }

    pub fn draft_text(&self, key: &DraftKey) -> String {
        self.drafts.get(key).cloned().unwrap_or_default()
    }

    pub fn keep_draft_text(&mut self, key: DraftKey, text: String) {
        if text.is_empty() {
            self.drafts.remove(&key);
        } else {
            self.drafts.insert(key, text);
        }
    }

    // ---- 事件 --------------------------------------------------------------------------------

    pub(crate) fn apply(&mut self, batch: Vec<HarnessEvent>, cx: &mut Context<Self>) {
        let mut refresh = false;
        let mut subagents = false;
        let mut redraw = false;
        let mut stream_redraw = false;
        let mut notes_dirty = false;
        let mut schedules_dirty = false;
        for event in batch {
            match event {
                HarnessEvent::Session { session_id, event } => {
                    if matches!(
                        event.kind,
                        djg_core::EventKind::UserMessage { injected: false, .. }
                            | djg_core::EventKind::SleepStarted { .. }
                    ) && self.diagnostics.get(&session_id).is_none_or(|t| event.seq > t.last_seq())
                    {
                        self.diagnostics.insert(
                            session_id.clone(),
                            djg_core::DiagnosticTracker::new(
                                &session_id,
                                event.run_id,
                                djg_core::DEFAULT_ACTIVITY_CAPACITY,
                            ),
                        );
                    }
                    if let Some(t) = self.diagnostics.get_mut(&session_id)
                        && event.run_id == t.run_id()
                    {
                        t.apply_session_event(&session_id, &event);
                    }
                    if let Some(view) = self.views.get_mut(&session_id)
                        && event.seq > view.last_seq
                    {
                        subagents |= matches!(
                            event.kind,
                            djg_core::EventKind::ToolResult { display: Some(ToolDisplay::Subagent { .. }), .. }
                        );
                        redraw = true;
                        collect_user_images(&mut view.user_images, &event);
                        crate::rows::apply_event(&mut view.transcript, &event);
                        view.last_seq = event.seq;
                    }
                }
                HarnessEvent::Live { session_id, event } => {
                    let is_stream_delta = matches!(
                        &event,
                        LiveEvent::TextDelta(_)
                            | LiveEvent::ReasoningDelta(_)
                            | LiveEvent::ToolArgs { .. }
                            | LiveEvent::ToolProgress { .. }
                            | LiveEvent::Throughput { .. }
                    );
                    // 仅将带明确运行编号的瞬态活动并入时间线。审批、提问和控制状态直接取宿主快照。
                    if let LiveEvent::Diagnostic(d) = &event
                        && let Some(run) = d.run_id()
                        && let Some(t) = self.diagnostics.get_mut(&session_id)
                    {
                        t.apply_live_event(&session_id, Some(run), &event);
                    }
                    // 不可见会话的增量没有对应的卡片。状态、审批、任务等全局变化仍需刷新。
                    if is_stream_delta && !self.views.contains_key(&session_id) {
                        continue;
                    }
                    if is_stream_delta {
                        stream_redraw = true;
                    } else {
                        redraw = true;
                    }
                    subagents |= matches!(&event, LiveEvent::ToolDisplay { display: ToolDisplay::Subagent { .. }, .. });
                    match &event {
                        LiveEvent::Status(status) => {
                            let was_busy = self.statuses.get(&session_id).is_some_and(AgentStatus::is_busy);
                            if status.is_busy() {
                                self.statuses.insert(session_id.clone(), *status);
                            } else {
                                self.statuses.remove(&session_id);
                            }
                            if was_busy
                                && *status == AgentStatus::Idle
                                && self.selected() != Some(session_id.as_str())
                                && !self.waiting_user(&session_id)
                                && self.core.harness.set_session_unread(&session_id, true).is_ok()
                            {
                                refresh = true;
                            }
                        }
                        // 「等你审批」的站内提醒和系统通知由记录线程记成提醒，随后以 `NotesChanged` 到这里
                        LiveEvent::ApprovalRequested(r) => {
                            self.interactions.push(PendingInteraction::Approval(r.clone()));
                        }
                        LiveEvent::QuestionRequested(q) => {
                            self.interactions.push(PendingInteraction::Question(q.clone()));
                        }
                        LiveEvent::InteractionResolved { id } => {
                            self.interactions.retain(|p| p.id() != id);
                        }
                        _ => {}
                    }
                    if let Some(view) = self.views.get_mut(&session_id) {
                        view.transcript.apply_live(&event);
                    }
                }
                HarnessEvent::SessionsChanged => refresh = true,
                // 定时任务的清单与状态由界面直接问调度器要，这里只要重画
                HarnessEvent::SchedulesChanged => {
                    redraw = true;
                    self.schedules_rev += 1;
                    schedules_dirty = true;
                    notes_dirty = true;
                }
                HarnessEvent::NotesChanged => {
                    redraw = true;
                    notes_dirty = true;
                }
                // 比较的内容由比较对话自己向引擎要，这里只要告诉它有新进展
                HarnessEvent::ComparisonChanged { .. } => {
                    redraw = true;
                    self.comparisons_rev += 1;
                }
            }
        }
        if schedules_dirty {
            let notify = self.core.config.get().schedule.notify;
            let mut to_notify = Vec::new();
            for task in self.core.schedules.list() {
                if let Some(run) = &task.last_run
                    && let Some(finished) = run.finished_at
                    && self.notified_runs.insert(task.id.clone(), finished) != Some(finished)
                    && notify
                    // 失败、平台不支持、检查组的整批结果由站内提醒统一说，不在这里每项再弹一条
                    && !self.core.schedules.reported_in_notes(&task, run)
                {
                    let approval_pending = !run.session_id.is_empty() && !self.pending_for(&run.session_id).is_empty();
                    to_notify.push((task.id.clone(), task.name.clone(), finished, run.clone(), approval_pending));
                }
            }
            if !to_notify.is_empty() {
                let harness = self.core.harness.clone();
                // 证据读盘放在后台线程；算好后只发一条细分通知（identifier 与旧逻辑相同，不叠加）
                cx.spawn(async move |_, cx| {
                    let bodies = cx
                        .background_executor()
                        .spawn(async move {
                            to_notify
                                .into_iter()
                                .map(|(task_id, task_name, finished, run, approval_pending)| {
                                    let id = format!("schedule-{task_id}-{finished}");
                                    let body = crate::verification::schedule_completion_body(
                                        &harness,
                                        &task_name,
                                        &run,
                                        approval_pending,
                                    );
                                    (id, body)
                                })
                                .collect::<Vec<_>>()
                        })
                        .await;
                    for (id, body) in bodies {
                        crate::notifications::send(&id, &body);
                    }
                })
                .detach();
            }
        }
        if notes_dirty {
            self.deliver_notes(cx);
        }
        if refresh && self.layout_loaded {
            self.refresh_sessions();
        }
        if redraw || refresh {
            self.trim_views(!cx.windows().is_empty());
            // 新的子会话只会出现在工具卡片上，流式输出期间不必每帧扫描整份转录。
            if subagents || refresh {
                self.load_subagent_views();
            }
            cx.notify();
        } else if stream_redraw {
            self.stream_pulse.update(cx, |_, cx| cx.notify());
        }
    }

    /// 提醒有了变化（新增、已读、删除）：重新数一遍没读的（总数与检查组汇总），并让通知中心重新取数。
    pub fn refresh_note_counts(&mut self) {
        self.unread_notes = self.core.workbench.unread_notifications().unwrap_or(self.unread_notes);
        self.unread_summaries = self.core.workbench.unread_notifications_of("summary").unwrap_or(self.unread_summaries);
        self.notes_rev += 1;
    }

    /// 站内提醒有了变化：更新未读数；新出现的未读提醒按设置弹一条系统通知（同一条只弹一次）。
    fn deliver_notes(&mut self, cx: &App) {
        // 应用在前台、正看着的那个会话里发生的事，用户已经亲眼看到了，不算未读也不弹通知
        if cx.active_window().is_some()
            && let Some(open) = self.chat.as_deref()
            && let Err(e) = self.core.workbench.mark_session_notifications_read(open, &["approval", "failure"])
        {
            log::warn!("标记正在看的会话的提醒已读失败：{e}");
        }
        let Ok((total, summaries, unread)) = self.core.workbench.notes_snapshot(30) else { return };
        self.unread_notes = total;
        self.unread_summaries = summaries;
        self.notes_rev += 1;
        let config = self.core.config.get();
        for note in unread {
            if !self.delivered_notes.insert(note.id.clone()) {
                continue;
            }
            // 「系统通知」总开关打开就都弹；否则只有无人值守时发生的（定时任务），跟「定时任务通知」开关走。
            // 静音的种类一记下来就是已读，不会走到这里。
            let wanted = config.notifications.system || (config.schedule.notify && self.unattended(&note));
            if wanted && !config.notifications.is_muted(&note.kind) {
                crate::notifications::send(&format!("note-{}", note.id), &system_text(&note));
            }
        }
    }

    /// 这条提醒是不是在没人守着的时候发生的：定时任务的会话、跳过的运行、检查组汇总。
    pub(crate) fn unattended(&self, note: &Notification) -> bool {
        match note.session_id.as_deref() {
            Some(id) => self.core.harness.cached_meta(id).is_some_and(|meta| meta.is_scheduled()),
            None => note.kind == "summary" || note.dedupe_key.starts_with("skip:"),
        }
    }

    fn refresh_sessions(&mut self) {
        self.sessions = self.core.harness.list_sessions();
        for view in self.views.values_mut() {
            if let Some(meta) = self.core.harness.cached_meta(&view.meta.id) {
                view.meta = meta;
            }
        }
        // 别处把会话删掉了：看过的记录里也不留它；正看着它就换成新对话
        let gone: Vec<String> = self
            .history
            .ids()
            .filter(|id| !self.sessions.iter().any(|m| m.id == *id) && self.core.harness.session(id).is_err())
            .map(str::to_string)
            .collect();
        for id in gone {
            self.views.remove(&id);
            self.forget_chat(&id);
        }
    }

    /// 这个会话不在了（删除、归档）：看过的记录里去掉它；正看着它就换成新对话。
    fn forget_chat(&mut self, id: &str) {
        let viewing = self.chat.as_deref() == Some(id);
        self.history.forget(id);
        if viewing {
            self.chat = None;
            self.history.visit(None);
        }
    }

    /// 草稿、导航、滚动位置和卡片开关独立保存。空闲转录随用随读，保留进行中的流式片段。
    pub fn trim_views(&mut self, window_open: bool) {
        self.views.retain(|id, view| {
            let root = view.meta.parent.as_ref().map_or(id.as_str(), |p| p.root_session_id.as_str());
            (window_open && self.chat.as_deref() == Some(root))
                || self.statuses.get(root).is_some_and(AgentStatus::is_busy)
                || self.statuses.get(id).is_some_and(AgentStatus::is_busy)
                || self.core.harness.agent_status(id).is_busy()
        });
    }

    /// 转录里出现了子 Agent 卡片，就把它的会话也载入，卡片才能显示进度，用量也才算得全。
    /// 子 Agent 还可能再派子 Agent，所以一层层找下去，直到没有新的可载入。
    fn load_subagent_views(&mut self) {
        let Some(root) = self.current().map(|v| v.meta.id.clone()) else { return };
        loop {
            let wanted: Vec<String> = self
                .views
                .values()
                .filter(|v| v.meta.id == root || v.meta.parent.as_ref().is_some_and(|p| p.root_session_id == root))
                .flat_map(|v| v.transcript.items.iter())
                .filter_map(|item| match item {
                    djg_core::transcript::Item::Tool(t) => match &t.display {
                        Some(ToolDisplay::Subagent { session_id, .. }) => Some(session_id.clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .filter(|id| !self.views.contains_key(id))
                .collect();
            let before = self.views.len();
            for id in wanted {
                self.ensure_view(&id);
            }
            // 没有载入任何新的（会话文件没了之类）就停，免得原地打转
            if self.views.len() == before {
                break;
            }
        }
    }

    /// 某个对话名下已载入的子 Agent 会话（含子 Agent 再派的）。
    pub fn family_views<'a>(&'a self, root: &'a str) -> impl Iterator<Item = &'a SessionView> + 'a {
        self.views.values().filter(move |v| v.meta.parent.as_ref().is_some_and(|p| p.root_session_id == root))
    }

    /// 载入一个会话的转录。重复调用无害。
    pub fn ensure_view(&mut self, id: &str) -> bool {
        if self.views.contains_key(id) {
            return true;
        }
        let harness = &self.core.harness;
        let storage_guard = harness.retain_session_view(id);
        let project = || {
            let mut last_seq = 0;
            let mut transcript = Transcript::default();
            let mut user_images = HashMap::new();
            let meta = harness.read_session(id, |e| {
                last_seq = e.seq;
                collect_user_images(&mut user_images, e);
                crate::rows::apply_event(&mut transcript, e);
            })?;
            Ok::<_, djg_core::Error>(SessionView {
                meta,
                transcript,
                last_seq,
                user_images,
                _storage_guard: storage_guard.clone(),
            })
        };
        let Ok(mut view) = project() else { return false };
        if view.meta.storage_needs_repair && harness.loaded_meta(id).is_none() {
            // 损坏的旧记录仍由引擎按只读恢复规则载入，去掉有歧义的压缩切点并显示警告。
            drop(view);
            let Ok(_session) = harness.session(id) else { return false };
            let Ok(recovered) = project() else { return false };
            view = recovered;
        }
        self.views.insert(id.to_string(), view);
        true
    }

    // ---- 写 ----------------------------------------------------------------------------------

    /// 在中间主区打开一个对话（`None` 是新对话），记进后退、前进的历史。
    pub fn select(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        if let Some(id) = &id {
            if !self.ensure_view(id) {
                return;
            }
            if self.sessions.iter().any(|m| &m.id == id && m.unread)
                && self.core.harness.set_session_unread(id, false).is_ok()
            {
                self.refresh_sessions();
            }
            // 点开了会话：它名下「等你审批」「没做完」的提醒已经看到了，不必再催
            match self.core.workbench.mark_session_notifications_read(id, &["approval", "failure"]) {
                Ok(0) => {}
                Ok(_) => self.refresh_note_counts(),
                Err(e) => log::warn!("标记会话的提醒已读失败：{e}"),
            }
        }
        self.history.visit(id.clone());
        self.show_chat(id, cx);
    }

    /// 换中间主区的对话：当前项目跟着对话走，焦点给输入框，记下来。
    fn show_chat(&mut self, id: Option<String>, cx: &mut Context<Self>) {
        self.task_center_open = false;
        self.chat = id;
        self.trim_views(true);
        self.follow_chat();
        self.load_subagent_views();
        self.save_ui();
        self.check_instructions(cx);
        cx.emit(ModelEvent::FocusComposer);
        cx.notify();
    }

    pub fn new_chat(&mut self, cx: &mut Context<Self>) {
        // 在独立目录里的会话旁边开新对话：新对话属于原来的项目，不接着用那个目录
        if let Some(origin) = self.worktree_containing(&self.workspace).map(|rec| rec.origin_dir.clone()) {
            self.workspace = origin;
            self.sync_draft();
        }
        self.draft.memory_mode = None;
        self.select(None, cx);
    }

    pub fn set_chat_memory(
        &mut self,
        mode: Option<djg_core::memory::MemoryMode>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        if let Some(id) = self.selected() {
            self.core
                .harness
                .session(id)
                .and_then(|session| session.set_memory_mode(mode))
                .map_err(|e| e.to_string())?;
        } else {
            self.draft.memory_mode = mode;
        }
        cx.notify();
        Ok(())
    }

    pub fn chat_memory_mode(&self) -> Option<djg_core::memory::MemoryMode> {
        self.selected()
            .and_then(|id| self.core.harness.session(id).ok())
            .map_or(self.draft.memory_mode, |session| session.meta().memory_mode)
    }

    pub fn toggle_task_center(&mut self, cx: &mut Context<Self>) {
        self.task_center_open = !self.task_center_open;
        cx.notify();
    }

    /// 打开对话并滚到某个事件。会话已经没有了就什么都不做（不会悄悄新建，更不会重新执行）。
    pub fn open_at(&mut self, id: String, seq: u64, cx: &mut Context<Self>) {
        self.focus_seq = Some((id.clone(), seq));
        self.select(Some(id.clone()), cx);
        if self.chat.as_deref() != Some(id.as_str()) {
            self.focus_seq = None;
        }
    }

    /// 取走要滚到的位置（只在它属于这个对话时）。
    pub fn take_focus_seq(&mut self, id: &str) -> Option<u64> {
        match self.focus_seq.take() {
            Some((target, seq)) if target == id => Some(seq),
            other => {
                self.focus_seq = other;
                None
            }
        }
    }

    /// 把没发出去的文字还给某个对话的输入框。对话正开着就直接交给输入框；
    /// 不在眼前的存进它的草稿，已有的字排在后面，谁也不覆盖谁。
    pub fn restore_draft(&mut self, id: &str, text: String, cx: &mut Context<Self>) {
        if text.is_empty() {
            return;
        }
        if self.chat.as_deref() == Some(id) {
            cx.emit(ModelEvent::Restore(text));
            return;
        }
        let key = DraftKey::Session(id.to_string());
        let merged = match self.drafts.get(&key) {
            Some(current) if !current.trim().is_empty() => format!("{text}\n\n{current}"),
            _ => text,
        };
        self.drafts.insert(key, merged);
        cx.notify();
    }

    /// 后退到上一个看的对话。
    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        self.travel(-1, cx);
    }

    /// 前进到后退之前看的那个对话。
    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        self.travel(1, cx);
    }

    fn travel(&mut self, step: isize, cx: &mut Context<Self>) {
        while let Some(entry) = self.history.step(step) {
            // 会话已经没有了（被别处删掉），跳过去找下一项
            if let Some(id) = &entry
                && !self.ensure_view(id)
            {
                continue;
            }
            self.show_chat(entry, cx);
            return;
        }
    }

    /// 弹出会话搜索。
    pub fn open_search(&mut self, cx: &mut Context<Self>) {
        cx.emit(ModelEvent::OpenSearch);
    }

    /// 打开当前对话内查找。
    pub fn open_find_in_chat(&mut self, cx: &mut Context<Self>) {
        cx.emit(ModelEvent::FindInChat);
    }

    /// 切换对话右上角的会话信息浮窗。
    pub fn toggle_session_info(&mut self, cx: &mut Context<Self>) {
        cx.emit(ModelEvent::ToggleSessionInfo);
    }

    /// 把文字放进输入框并聚焦（办公文档预览的「让 AI 修改」等入口使用）。
    pub fn fill_composer(&mut self, text: String, cx: &mut Context<Self>) {
        cx.emit(ModelEvent::Fill(text));
    }

    /// 把正文和文件、图片附件一起放回输入框（例如「编辑并重发」）。
    pub fn fill_composer_draft(
        &mut self,
        text: String,
        files: Vec<ComposerFileDraft>,
        images: Vec<ComposerImageDraft>,
        cx: &mut Context<Self>,
    ) {
        cx.emit(ModelEvent::FillDraft { text, files, images });
    }

    /// 弹出设置（模态框，盖在整个窗口之上）；已经开着就只是把它留在那里。
    pub fn show_settings(&mut self, cx: &mut Context<Self>) {
        cx.emit(ModelEvent::OpenSettings(None));
    }

    /// 弹出设置并翻到某一页。
    pub fn show_settings_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        cx.emit(ModelEvent::OpenSettings(Some(tab)));
    }

    /// 弹出设置的「关于」。
    pub fn show_about(&mut self, cx: &mut Context<Self>) {
        self.show_settings_tab(SettingsTab::About, cx);
    }

    // ---- 右侧栏的标签 --------------------------------------------------------------------------

    /// 前台标签（或它的内容）变了以后统一收尾：记下来、通知界面。`before` 是改动之前的前台标签；
    /// 换到了终端就把焦点给它，换到了文件就把光标交给编辑器（点文件树预览除外，见 `open_file`）。
    fn tabs_changed(&mut self, before: Option<TabId>, cx: &mut Context<Self>) {
        let changed = self.tabs.active_id() != before;
        let front = self.tabs.active().map(|t| &t.kind);
        self.editor_focus = changed && matches!(front, Some(TabKind::File(_)));
        if changed && matches!(front, Some(TabKind::Terminal(_))) {
            cx.emit(ModelEvent::FocusTerminal);
        }
        // 最后一个标签关掉了：焦点不能留在已经没有的编辑器、终端上
        if self.tabs.is_empty() {
            cx.emit(ModelEvent::FocusComposer);
        }
        self.save_ui();
        cx.notify();
    }

    /// 让当前项目跟着对话走：对话属于哪个项目，文件树、Git 和新终端就以哪个为根；
    /// 项目折叠着就展开，被选中的会话不该藏在折叠的分组里。
    fn follow_chat(&mut self) {
        let Some(view) = self.chat.as_deref().and_then(|id| self.views.get(id)) else { return };
        let (workspace, group, archived) =
            (view.meta.workspace.clone(), self.group_of(&view.meta), view.meta.is_archived());
        self.workspace = workspace;
        if !archived {
            // 独立目录里的会话在侧栏里归在创建它的项目下面
            self.expand_project(&group);
        }
        self.sync_draft();
    }

    /// 打开窗口时再恢复转录，登录后只在后台待命时不用读历史。
    pub fn show_active(&mut self) {
        if !self.layout_loaded {
            self.sessions = self.core.harness.list_sessions();
            let ui = &self.core.config.get().ui;
            (self.chat, self.tabs) = restore_layout(ui, |id| self.sessions.iter().any(|m| m.id == id));
            self.history = ChatHistory::new(self.chat.clone());
            self.layout_loaded = true;
        }
        if let Some(id) = self.chat.clone()
            && !self.ensure_view(&id)
        {
            self.forget_chat(&id);
        }
        self.follow_chat();
        self.load_subagent_views();
    }

    pub fn activate_tab(&mut self, id: TabId, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        if self.tabs.activate(id) {
            self.tabs_changed(before, cx);
        }
    }

    /// 前台标签的内容拿键盘焦点（右侧栏收起后，焦点回到对话的输入框）。
    fn focus_content(&mut self, cx: &mut Context<Self>) {
        cx.emit(ModelEvent::FocusComposer);
    }

    /// 编辑器在画自己的时候来取：有人请求过焦点就返回真，并且只给一次。
    pub fn take_editor_focus(&mut self) -> bool {
        std::mem::take(&mut self.editor_focus)
    }

    /// 打开右侧栏的一个页面标签（文件树、Git、会话详情）；已经开着就切过去。
    pub fn open_page(&mut self, kind: TabKind, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        self.panel_open = true;
        self.tabs.open(kind, false);
        self.tabs_changed(before, cx);
    }

    /// 打开「运行监控」标签。`pin` 为 `Some` 时固定到指定运行；为 `None` 时跟随当前会话。
    pub fn open_harness_monitor(&mut self, pin: Option<crate::harness_monitor::MonitorPin>, cx: &mut Context<Self>) {
        self.harness_monitor_pin = pin;
        self.open_page(TabKind::HarnessMonitor, cx);
    }

    /// 打开文件。`preview` 为真是预览标签（下一次预览会替换它）。
    /// 预览是点一下文件树的结果，焦点留在文件树上；正式打开（双击、新建……）才把光标交给编辑器。
    pub fn open_file(&mut self, path: PathBuf, preview: bool, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        self.panel_open = true;
        self.tabs.open(TabKind::File(path), preview);
        self.tabs_changed(before, cx);
        self.editor_focus = !preview && matches!(self.tabs.active().map(|t| &t.kind), Some(TabKind::File(_)));
    }

    pub fn open_diff(&mut self, target: DiffTarget, preview: bool, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        self.panel_open = true;
        self.tabs.open(TabKind::Diff(target), preview);
        self.tabs_changed(before, cx);
    }

    /// 在右侧栏标签页里只读打开对话消息附带的文件或图片。
    pub fn open_attachment(&mut self, target: AttachmentTarget, content: AttachmentContent, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        self.panel_open = true;
        let kind = TabKind::Attachment(target.clone());
        if self.tabs.find(&kind).is_none() {
            self.pending_attachments.insert(target, content);
        }
        self.tabs.open(kind, false);
        self.tabs_changed(before, cx);
    }

    /// 读取用户消息中已缓存的解码图片。
    pub fn user_image(&self, sid: &str, seq: u64, img_ix: usize) -> Option<Arc<gpui_kit::Image>> {
        self.views.get(sid)?.user_images.get(&(seq, img_ix)).cloned()
    }

    /// 终端启动好了：在右侧栏里给它开一个标签，切过去。
    pub fn terminal_started(&mut self, id: u64, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        self.panel_open = true;
        self.tabs.open(TabKind::Terminal(id), false);
        self.tabs_changed(before, cx);
    }

    /// 在右侧栏里开一个新的旁白提问标签，不打断主对话。
    pub fn open_side_question(&mut self, cx: &mut Context<Self>) {
        let _ = self.open_side_question_tab(cx);
    }

    /// 在右侧栏里开一个新的旁白提问标签，不打断主对话，返回打开后的标签 ID。
    pub fn open_side_question_tab(&mut self, cx: &mut Context<Self>) -> TabId {
        let id = self.next_side_question_id;
        self.next_side_question_id += 1;
        let before = self.tabs.active_id();
        self.panel_open = true;
        let tab_id = self.tabs.open(TabKind::SideQuestion(id), false);
        self.tabs_changed(before, cx);
        tab_id
    }

    /// 按优先顺序返回已打开的旁白提问标签 ID（当前激活的排最前，其余按最近打开倒序）。
    pub fn side_question_tab_ids(&self) -> Vec<TabId> {
        let mut ids = Vec::new();
        if let Some(tab) = self.tabs.active()
            && matches!(tab.kind, TabKind::SideQuestion(_))
        {
            ids.push(tab.id);
        }
        for tab in self.tabs.list().iter().rev() {
            if matches!(tab.kind, TabKind::SideQuestion(_)) && !ids.contains(&tab.id) {
                ids.push(tab.id);
            }
        }
        ids
    }

    /// 聚焦指定的旁白提问标签并展开右侧栏。
    pub fn focus_side_question_tab(&mut self, id: TabId, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        self.panel_open = true;
        self.tabs.activate(id);
        self.tabs_changed(before, cx);
    }

    /// 直接关掉标签，不问（有没保存的改动、还在跑的命令要先由界面问过）。
    pub fn close_tabs(&mut self, ids: Vec<TabId>, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        for id in ids {
            self.tabs.close(id);
        }
        self.tabs_changed(before, cx);
    }

    pub fn reopen_tab(&mut self, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        if self.tabs.reopen().is_some() {
            self.panel_open = true;
            self.tabs_changed(before, cx);
        }
    }

    /// 往后（>0）或往前（<0）切一个标签；右侧栏没开就先打开。
    pub fn cycle_tab(&mut self, step: isize, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        if self.tabs.cycle(step).is_some() {
            self.panel_open = true;
            self.tabs_changed(before, cx);
        }
    }

    /// 切到第 `n` 个标签（从 0 数）；超出就是最后一个。
    pub fn nth_tab(&mut self, n: usize, cx: &mut Context<Self>) {
        let before = self.tabs.active_id();
        if self.tabs.nth(n).is_some() {
            self.panel_open = true;
            self.tabs_changed(before, cx);
        }
    }

    pub fn move_tab(&mut self, id: TabId, to: usize, cx: &mut Context<Self>) {
        self.tabs.move_to(id, to);
        self.save_ui();
        cx.notify();
    }

    pub fn pin_tab(&mut self, id: TabId, pinned: bool, cx: &mut Context<Self>) {
        self.tabs.set_pinned(id, pinned);
        self.save_ui();
        cx.notify();
    }

    /// 预览标签变成正式标签（双击标签、开始编辑）。
    pub fn keep_tab(&mut self, id: TabId, cx: &mut Context<Self>) {
        self.tabs.keep_open(id);
        cx.notify();
    }

    pub fn set_file_dirty(&mut self, path: &Path, dirty: bool, cx: &mut Context<Self>) {
        self.tabs.set_dirty(path, dirty);
        cx.notify();
    }

    /// 有没保存的修改的文件标签。
    pub fn dirty_files(&self) -> Vec<(TabId, PathBuf)> {
        self.tabs
            .list()
            .iter()
            .filter(|t| t.dirty)
            .filter_map(|t| match &t.kind {
                TabKind::File(path) => Some((t.id, path.clone())),
                _ => None,
            })
            .collect()
    }

    /// 文件或文件夹改了名：里面已经打开的文件标签跟着换路径。返回换了路径的标签。
    pub fn files_renamed(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) -> Vec<(TabId, PathBuf)> {
        let moved: Vec<(TabId, PathBuf)> = self
            .tabs
            .list()
            .iter()
            .filter_map(|t| match &t.kind {
                TabKind::File(path) => path
                    .strip_prefix(from)
                    .ok()
                    .map(|rest| (t.id, if rest.as_os_str().is_empty() { to.to_path_buf() } else { to.join(rest) })),
                _ => None,
            })
            .collect();
        for (id, path) in &moved {
            self.tabs.retarget(*id, TabKind::File(path.clone()));
        }
        if !moved.is_empty() {
            self.save_ui();
            cx.notify();
        }
        moved
    }

    /// 文件或文件夹被删了：里面打开着的文件标签一起关掉。
    pub fn close_files_under(&mut self, path: &Path, cx: &mut Context<Self>) {
        let ids: Vec<TabId> = self
            .tabs
            .list()
            .iter()
            .filter(|t| matches!(&t.kind, TabKind::File(p) if p.starts_with(path)))
            .map(|t| t.id)
            .collect();
        if !ids.is_empty() {
            self.close_tabs(ids, cx);
        }
    }

    /// 标签上显示的名字。终端的名字由终端面板按它的工作目录或前台命令另起（见 `TerminalDock::label`）。
    pub fn tab_title(&self, tab: &Tab) -> SharedString {
        match &tab.kind {
            TabKind::Files => ::djg_l10n::t!("文件").into(),
            TabKind::Git => "Git".into(),
            TabKind::File(path) => file_name(path).into(),
            TabKind::Diff(target) => crate::tabs::diff_title(target).into(),
            TabKind::Terminal(_) => ::djg_l10n::t!("终端").into(),
            TabKind::Browser(n) => format!("{} #{n}", ::djg_l10n::t!("浏览器")).into(),
            TabKind::SideQuestion(n) => ::djg_l10n::t!("旁白提问 #{n}"; n: n).into(),
            TabKind::CostCenter => {
                if self.is_work_mode() {
                    ::djg_l10n::t!("费用与预算").into()
                } else {
                    ::djg_l10n::t!("成本与效率").into()
                }
            }
            TabKind::NetworkMonitor => ::djg_l10n::t!("透明监控").into(),
            TabKind::HarnessMonitor => ::djg_l10n::t!("运行监控").into(),
            TabKind::Deliverables => ::djg_l10n::t!("本次文件").into(),
            TabKind::Attachment(target) => target.name.clone().into(),
        }
    }

    /// 顶栏与窗口标题上的对话名字。
    pub fn chat_title(&self) -> SharedString {
        match self.selected() {
            None => ::djg_l10n::t!("新对话").into(),
            Some(id) => self
                .sessions
                .iter()
                .find(|m| m.id == id)
                .map(|m| m.title.clone())
                .or_else(|| self.views.get(id).map(|v| v.meta.title.clone()))
                .unwrap_or_else(|| ::djg_l10n::t!("对话").to_string())
                .into(),
        }
    }

    /// 把当前对话、右侧栏的标签与各处大小记进配置，下次启动接着用；和已记的一样就不写文件。
    pub fn save_ui(&self) {
        // 只在后台运行、从未打开窗口时，不能用空布局覆盖上次的对话和标签。
        if !self.layout_loaded {
            return;
        }
        let mut tabs = Vec::new();
        let mut active = None;
        for tab in self.tabs.list() {
            let (kind, target) = match &tab.kind {
                TabKind::Files => ("files", String::new()),
                TabKind::Git => ("git", String::new()),
                TabKind::File(path) => ("file", path.display().to_string()),
                TabKind::CostCenter => ("cost_center", String::new()),
                TabKind::NetworkMonitor => ("network_monitor", String::new()),
                TabKind::HarnessMonitor => ("harness_monitor", String::new()),
                TabKind::Deliverables => ("deliverables", String::new()),
                // Diff 看的是某一刻的改动，终端是活的进程，内置浏览器是活的页面，旁白提问与附件预览都是临时标签，都不跟着重启
                TabKind::Diff(_)
                | TabKind::Terminal(_)
                | TabKind::Browser(_)
                | TabKind::SideQuestion(_)
                | TabKind::Attachment(_) => continue,
            };
            if Some(tab.id) == self.tabs.active_id() {
                active = Some(tabs.len());
            }
            tabs.push(TabState { kind: kind.to_string(), target, pinned: tab.pinned });
        }
        let panel_tabs = Some(tabs);
        let chat = self.chat.clone();
        let width =
            (self.sidebar_width.round() as u32 != SIDEBAR_DEFAULT as u32).then(|| self.sidebar_width.round() as u32);
        let panel_width =
            (self.panel_width.round() as u32 != PANEL_DEFAULT as u32).then(|| self.panel_width.round() as u32);
        let panel_open = self.panel_open.then_some(true);
        let ui = self.core.config.get().ui.clone();
        if ui.panel_tabs == panel_tabs
            && ui.panel_active_tab == active
            && ui.current_chat == chat
            && ui.sidebar_width == width
            && ui.panel_width == panel_width
            && ui.panel_open == panel_open
        {
            return;
        }
        let result = self.core.config.update(|c| {
            c.ui.panel_tabs = panel_tabs;
            c.ui.panel_active_tab = active;
            c.ui.current_chat = chat;
            c.ui.sidebar_width = width;
            c.ui.panel_width = panel_width;
            c.ui.panel_open = panel_open;
        });
        if let Err(e) = result {
            log::warn!("保存对话、标签与布局失败：{e}");
        }
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.sidebar_open = !self.sidebar_open;
        cx.notify();
    }

    /// 展开/收起右侧栏（顶栏右端的按钮、快捷键与菜单）。
    pub fn toggle_panel(&mut self, cx: &mut Context<Self>) {
        self.panel_open = !self.panel_open;
        self.panel_changed(cx);
    }

    /// 右侧栏开合之后：记下来；收起时把键盘焦点还给对话的输入框。
    fn panel_changed(&mut self, cx: &mut Context<Self>) {
        self.save_ui();
        if !self.panel_open {
            self.focus_content(cx);
        }
        cx.notify();
    }

    /// 拖动侧栏边缘时调用；退出时由 `save_ui` 记下。
    pub fn set_sidebar_width(&mut self, width: f32, cx: &mut Context<Self>) {
        self.sidebar_width = width.clamp(SIDEBAR_MIN, SIDEBAR_MAX);
        cx.notify();
    }

    pub fn set_panel_width(&mut self, width: f32, cx: &mut Context<Self>) {
        self.panel_width = width.max(PANEL_MIN);
        cx.notify();
    }

    /// 终端（⌃`）：前台就是终端的话收起右侧栏；否则打开右侧栏，切到最近用的终端，一个都没有就开一个。
    pub fn toggle_terminal(&mut self, cx: &mut Context<Self>) {
        if self.panel_open && matches!(self.tabs.active().map(|t| &t.kind), Some(TabKind::Terminal(_))) {
            self.panel_open = false;
            self.panel_changed(cx);
            return;
        }
        match self.tabs.recent_terminal() {
            Some(id) => {
                self.panel_open = true;
                self.activate_tab(id, cx);
                cx.emit(ModelEvent::FocusTerminal);
                cx.notify();
            }
            None => {
                let dir = self.workspace.clone();
                self.open_terminal_at(dir, cx);
            }
        }
    }

    /// 在这个文件夹里开一个新终端，标签放进右侧栏（没开就先打开）。
    pub fn open_terminal_at(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        self.panel_open = true;
        cx.emit(ModelEvent::NewTerminal(dir));
        cx.notify();
    }

    /// 打开一个新的内置浏览器标签（默认打开 `url` 或空白提示页）。
    pub fn open_browser(&mut self, url: Option<String>, cx: &mut Context<Self>) -> (TabId, u64) {
        let number = self.next_browser_id;
        self.next_browser_id += 1;
        let before = self.tabs.active_id();
        self.panel_open = true;
        let id = self.tabs.open(TabKind::Browser(number), false);
        if let Some(url) = url {
            self.pending_browser_urls.insert(number, url);
        }
        self.tabs_changed(before, cx);
        (id, number)
    }

    /// 把文字放进输入框（比如文件树里的「加入对话」）。
    pub fn insert_into_chat(&mut self, text: String, cx: &mut Context<Self>) {
        cx.emit(ModelEvent::Insert(text));
    }

    /// 展开/收起侧栏里的一个项目。
    pub fn toggle_project(&mut self, workspace: &Path, cx: &mut Context<Self>) {
        let key = workspace.display().to_string();
        if !self.collapsed.remove(&key) {
            self.collapsed.insert(key);
        }
        self.save_collapsed();
        cx.notify();
    }

    /// 项目收起着就展开它：新会话、被选中的会话不该藏在折叠的分组里。
    fn expand_project(&mut self, workspace: &Path) {
        if self.collapsed.remove(&workspace.display().to_string()) {
            self.save_collapsed();
        }
    }

    fn save_collapsed(&self) {
        let mut list: Vec<String> = self.collapsed.iter().cloned().collect();
        list.sort();
        if let Err(e) = self.core.config.update(|c| c.ui.collapsed_projects = list) {
            log::warn!("保存侧栏折叠状态失败：{e}");
        }
    }

    pub fn toggle_archived(&mut self, cx: &mut Context<Self>) {
        self.archived_open = !self.archived_open;
        cx.notify();
    }

    /// 换当前项目（文件树、Git、新终端的根），并记进「最近使用」。不动已经打开的标签。
    pub fn browse_project(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.workspace = path.clone();
        self.sync_draft();
        self.check_instructions(cx);
        // 全局任务的默认文件夹不是「项目」，不进最近使用；独立工作区的内部目录也不进最近项目列表
        if !self.is_global(&path) {
            let shown = path.display().to_string();
            let is_independent = self.is_independent_workspace(&path);
            let _ = self.core.config.update(|c| {
                c.ui.last_workspace = Some(shown.clone());
                if !is_independent {
                    c.ui.recent_workspaces.retain(|p| p != &shown);
                    c.ui.recent_workspaces.insert(0, shown.clone());
                    c.ui.recent_workspaces.truncate(12);
                }
            });
        }
        cx.notify();
    }

    /// 检查当前工作目录和全局指令里即将加载的 `AGENTS.md`（或回退的 `CLAUDE.md`）是否超过配置的阈值；
    /// 新发现超限时通过事件通知窗口弹窗提醒用户优化，同一次运行里不重复打扰。
    pub fn check_instructions(&mut self, cx: &mut Context<Self>) {
        if self.demo || self.is_work_mode() {
            return;
        }
        let threshold_kb = self.core.config.get().agent.instruction_warn_kb;
        let threshold_bytes = threshold_kb.saturating_mul(1024);
        let global = self.core.paths.global_instructions();
        let oversized =
            djg_plugins::prompts::oversized_instructions(&self.core.harness, &self.workspace, &global, threshold_bytes);
        let current: HashSet<&PathBuf> = oversized.iter().map(|item| &item.path).collect();
        let workspace = self.workspace.canonicalize().unwrap_or_else(|_| self.workspace.clone());
        // 只清当前工作目录和全局指令里已经缩小回阈值以内的记录，切去别的项目时不丢掉原项目的记录
        self.warned_instructions.retain(|p| current.contains(p) || (p != &global && !p.starts_with(&workspace)));
        let fresh: Vec<OversizedInstruction> =
            oversized.into_iter().filter(|item| self.warned_instructions.insert(item.path.clone())).collect();
        if !fresh.is_empty() {
            cx.emit(ModelEvent::OversizedInstructions { files: fresh, threshold_kb });
        }
    }

    /// 阈值改了以后清空已提醒记录，让新阈值重新生效。
    pub fn reset_instruction_warnings(&mut self) {
        self.warned_instructions.clear();
    }

    /// 用这个文件夹开始一个新对话：换项目，并切到新对话。
    pub fn set_workspace(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.is_global(&path) {
            let _ = self.start_global_chat(cx);
            return;
        }
        let key = path.display().to_string();
        if !self.workspace_entry(&path).is_some_and(|entry| entry.independent) && !self.sidebar_projects.contains(&key)
        {
            self.sidebar_projects.push(key);
            self.save_sidebar_layout();
        }
        self.browse_project(path, cx);
        // 已有会话的文件夹不能改；换文件夹就是开始一个新对话
        self.new_chat(cx);
    }

    pub fn is_project_pinned(&self, workspace: &Path) -> bool {
        self.pinned_projects.contains(&workspace.display().to_string())
    }

    fn save_sidebar_layout(&self) {
        let mut pinned: Vec<String> = self.pinned_projects.iter().cloned().collect();
        pinned.sort();
        let projects = self.sidebar_projects.clone();
        let project_order = self.project_order.clone();
        let session_order: std::collections::BTreeMap<String, Vec<String>> =
            self.session_order.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let sort = (self.sidebar_sort != SidebarSort::Custom).then(|| self.sidebar_sort.as_str().to_string());
        if let Err(e) = self.core.config.update(|c| {
            c.ui.sidebar_projects = projects;
            c.ui.pinned_projects = pinned;
            c.ui.project_order = project_order;
            c.ui.session_order = session_order;
            c.ui.sidebar_sort = sort;
        }) {
            log::warn!("保存侧栏布局失败：{e}");
        }
    }

    /// 把一个目录主动添加到侧边栏项目列表，并切换到该目录的新对话。
    pub fn add_project(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.is_global(&path) {
            let _ = self.start_global_chat(cx);
            return;
        }
        let key = path.display().to_string();
        if !self.sidebar_projects.contains(&key) {
            self.sidebar_projects.push(key.clone());
        }
        if !self.project_order.contains(&key) {
            self.project_order.insert(0, key);
        }
        self.expand_project(&path);
        self.save_sidebar_layout();
        self.browse_project(path, cx);
        self.new_chat(cx);
    }

    /// 从侧边栏移除一个主动添加的项目目录（不删除磁盘文件）。
    pub fn remove_sidebar_project(&mut self, workspace: &Path, cx: &mut Context<Self>) {
        let key = workspace.display().to_string();
        self.sidebar_projects.retain(|p| p != &key);
        self.pinned_projects.remove(&key);
        self.project_order.retain(|p| p != &key);
        if self.collapsed.remove(&key) {
            self.save_collapsed();
        }
        self.save_sidebar_layout();
        cx.notify();
    }

    /// 从侧边栏移除一个项目目录：归档它下面的未归档会话，并从侧边栏列表里移掉该目录（不删除磁盘文件）。
    pub fn remove_project(&mut self, workspace: &Path, cx: &mut Context<Self>) -> Result<usize, String> {
        let ids: Vec<String> = self
            .sessions
            .iter()
            .filter(|meta| {
                !meta.is_archived() && self.worktree_homes.get(&meta.id).unwrap_or(&meta.workspace) == workspace
            })
            .map(|meta| meta.id.clone())
            .collect();
        let mut archived = 0;
        let mut first_err: Option<String> = None;
        for id in ids {
            match self.core.harness.archive_session(&id, true) {
                Ok(()) => {
                    self.views.remove(&id);
                    self.forget_chat(&id);
                    archived += 1;
                }
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.to_string());
                    }
                }
            }
        }
        if let Some(err) = first_err {
            if archived > 0 {
                self.refresh_sessions();
                self.save_ui();
                cx.notify();
            }
            return Err(err);
        }
        let key = workspace.display().to_string();
        self.sidebar_projects.retain(|p| p != &key);
        self.pinned_projects.remove(&key);
        self.project_order.retain(|p| p != &key);
        if self.collapsed.remove(&key) {
            self.save_collapsed();
        }
        self.save_sidebar_layout();
        self.refresh_sessions();
        self.save_ui();
        cx.notify();
        Ok(archived)
    }

    pub fn toggle_pin_project(&mut self, workspace: &Path, cx: &mut Context<Self>) {
        let key = workspace.display().to_string();
        if !self.pinned_projects.remove(&key) {
            self.pinned_projects.insert(key);
        }
        self.save_sidebar_layout();
        cx.notify();
    }

    pub fn set_all_projects_collapsed(&mut self, workspaces: &[PathBuf], collapsed: bool, cx: &mut Context<Self>) {
        let mut changed = false;
        for ws in workspaces {
            let key = ws.display().to_string();
            if collapsed {
                changed |= self.collapsed.insert(key);
            } else {
                changed |= self.collapsed.remove(&key);
            }
        }
        if changed {
            self.save_collapsed();
            cx.notify();
        }
    }

    pub fn set_sidebar_sort(&mut self, sort: SidebarSort, cx: &mut Context<Self>) {
        if self.sidebar_sort == sort {
            return;
        }
        self.sidebar_sort = sort;
        self.save_sidebar_layout();
        cx.notify();
    }

    pub fn toggle_unread_only(&mut self, cx: &mut Context<Self>) {
        self.unread_only = !self.unread_only;
        cx.notify();
    }

    /// 返回侧边栏展示的「项目 → 会话列表」（按置顶层级、排序方式及自定义顺序排好）。
    /// 侧栏专属「工作区」区块：展示全部已启用独立工作区（含空工作区）和仍有活跃会话的已归档独立工作区。
    pub fn sidebar_workspace_groups(&self) -> Vec<(WorkspaceEntry, Vec<usize>)> {
        let waiting: HashSet<String> = self.interactions.iter().map(|p| p.root_session_id().to_string()).collect();
        let mut by_path: HashMap<PathBuf, Vec<usize>> = HashMap::new();
        for (ix, meta) in self.sessions.iter().enumerate() {
            if meta.is_archived() {
                continue;
            }
            if self.unread_only && !meta.unread && !waiting.contains(&meta.id) {
                continue;
            }
            let home = self.worktree_homes.get(&meta.id).unwrap_or(&meta.workspace);
            if self.is_independent_workspace(home) {
                by_path.entry(home.clone()).or_default().push(ix);
            }
        }
        let mut groups = Vec::new();
        for entry in &self.workspaces {
            if !entry.independent {
                continue;
            }
            let mut list = by_path.remove(&entry.path).unwrap_or_default();
            if self.unread_only {
                if list.is_empty() {
                    continue;
                }
            } else if !entry.enabled && list.is_empty() {
                continue;
            }
            let ws_key = entry.path.display().to_string();
            let order = self.session_order.get(&ws_key);
            list.sort_by(|&a, &b| compare_sessions(&self.sessions[a], &self.sessions[b], order, self.sidebar_sort));
            groups.push((entry.clone(), list));
        }
        groups
    }

    pub fn sidebar_groups(&self) -> Vec<(PathBuf, Vec<usize>)> {
        let waiting: HashSet<String> = self.interactions.iter().map(|p| p.root_session_id().to_string()).collect();
        compute_sidebar_groups(
            &self.sessions,
            &self.sidebar_projects,
            &self.pinned_projects,
            &self.project_order,
            &self.session_order,
            self.sidebar_sort,
            self.unread_only,
            &waiting,
            &self.worktree_homes,
        )
        .into_iter()
        .filter(|(path, _)| !self.is_independent_workspace(path))
        .collect()
    }

    /// 拖拽项目到另一个项目位置（仅限同置顶层级内）。
    pub fn reorder_project(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) {
        if from == to || self.is_project_pinned(from) != self.is_project_pinned(to) {
            return;
        }
        let baseline: Vec<String> = self.sidebar_groups().into_iter().map(|(w, _)| w.display().to_string()).collect();
        let from_key = from.display().to_string();
        let to_key = to.display().to_string();
        if !reorder_in_list(&mut self.project_order, baseline, &from_key, &to_key) {
            return;
        }
        self.sidebar_sort = SidebarSort::Custom;
        self.save_sidebar_layout();
        cx.notify();
    }

    /// 拖拽会话到同项目内另一个会话位置（仅限同项目且同置顶层级内）。
    pub fn reorder_session(&mut self, workspace: &Path, from_id: &str, to_id: &str, cx: &mut Context<Self>) {
        if from_id == to_id {
            return;
        }
        let groups = self.sidebar_groups();
        let Some((_, list)) = groups.iter().find(|(w, _)| w == workspace) else { return };
        let Some(from_meta) = list.iter().map(|&i| &self.sessions[i]).find(|m| m.id == from_id) else { return };
        let Some(to_meta) = list.iter().map(|&i| &self.sessions[i]).find(|m| m.id == to_id) else { return };
        if from_meta.pinned != to_meta.pinned {
            return;
        }
        let baseline: Vec<String> = list.iter().map(|&i| self.sessions[i].id.clone()).collect();
        let ws_key = workspace.display().to_string();
        let entry = self.session_order.entry(ws_key).or_default();
        if !reorder_in_list(entry, baseline, from_id, to_id) {
            return;
        }
        self.sidebar_sort = SidebarSort::Custom;
        self.save_sidebar_layout();
        cx.notify();
    }

    /// 换全局任务的默认文件夹（`None` 是恢复成数据目录下的 `workspace`）。
    /// 当前正停在旧的默认文件夹上，就一起换过去；已有的全局任务仍留在原来的文件夹里。
    pub fn set_global_dir(&mut self, dir: Option<PathBuf>, cx: &mut Context<Self>) -> Result<(), String> {
        let was_global = self.is_global(&self.workspace);
        let text = dir.map(|d| d.display().to_string());
        self.core
            .config
            .update(|c| c.workspace.default_dir = text)
            .map_err(|e| ::djg_l10n::t!("保存设置失败：{e}"; e: e))?;
        if was_global {
            self.workspace =
                self.core.config.ensure_default_workspace().map_err(|e| ::djg_l10n::t!("无法创建文件夹：{e}"; e: e))?;
            self.sync_draft();
            self.check_instructions(cx);
        }
        cx.notify();
        Ok(())
    }

    /// 不选项目，开始一个全局任务：工作文件夹是设置里的默认文件夹（没有就建出来）。
    /// 它不算「最近使用的项目」，不进最近列表。
    pub fn start_global_chat(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let dir = self
            .core
            .config
            .ensure_default_workspace()
            .map_err(|e| ::djg_l10n::t!("无法创建默认工作文件夹：{e}"; e: e))?;
        if self.workspace_entry(&self.workspace).is_some_and(|entry| entry.independent && !entry.enabled) {
            let _ = self.core.config.update(|c| c.ui.last_workspace = None);
        }
        self.workspace = dir;
        self.sync_draft();
        self.new_chat(cx);
        cx.notify();
        Ok(())
    }

    /// 设置里选的「连续发送」方式：助手还在工作时又发消息，是排队还是打断。
    pub fn send_mode(&self) -> SendMode {
        self.core.config.get().agent.send_mode
    }

    /// 发送一条消息；没有当前会话就先建一个。
    /// 助手还在工作时按「连续发送」的设置处理；`flip` 为真就这一条临时用另一种。
    pub fn send(&mut self, text: String, flip: bool, cx: &mut Context<Self>) -> Result<(), String> {
        self.send_with(text, flip, None, cx)
    }

    /// 发送一条消息；`route` 是任务路由选出的模型：先写进会话（新对话就是刚建出来的那个），再发这一条。
    /// 接收方变了的会话要调用方先确认过（`confirm_model_recipient`），这里不替用户确认。
    pub fn send_with(
        &mut self,
        text: String,
        flip: bool,
        route: Option<Choice>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        self.send_parts(text, Vec::new(), flip, route, cx)
    }

    /// 发送带图片附件的消息；文字和图片至少有一样。
    pub fn send_parts(
        &mut self,
        text: String,
        images: Vec<Part>,
        flip: bool,
        route: Option<Choice>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let text = text.trim().to_string();
        if text.is_empty() && images.is_empty() {
            return Ok(());
        }
        let id = match self.selected() {
            Some(id) => id.to_string(),
            None if self.worktree_preparing => {
                return Err(::djg_l10n::t!("正在创建独立工作目录，建好之后再发。").to_string());
            }
            // 新对话要放进独立工作目录：目录要先建出来（大仓库要几秒），建好了才有会话，消息在那之后发出
            None if self.draft.worktree && self.worktree_enabled() => {
                return self.send_in_new_worktree(text, images, flip, route, cx);
            }
            None => self.start_session()?,
        };
        self.deliver(&id, text, images, flip, route, cx)
    }

    /// 把一条消息交给会话：先按路由换模型，再发出去。
    fn deliver(
        &mut self,
        id: &str,
        text: String,
        images: Vec<Part>,
        flip: bool,
        route: Option<Choice>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let id = id.to_string();
        if let Some(choice) = &route {
            self.core.harness.apply_route(&id, choice).map_err(|e| e.to_string())?;
            self.refresh_sessions();
        }
        // 在已归档的会话里接着聊，它就回到列表里；同时清除未读状态
        if self.current().is_some_and(|v| v.meta.is_archived()) {
            self.core.harness.archive_session(&id, false).map_err(|e| e.to_string())?;
        }
        if self.current().is_some_and(|v| v.meta.unread) {
            let _ = self.core.harness.set_session_unread(&id, false);
        }
        let base_mode = if self.core.harness.agent_status(&id) == AgentStatus::Sleeping {
            SendMode::Queue
        } else {
            self.send_mode()
        };
        let mode = if flip { base_mode.other() } else { base_mode };
        self.check_instructions(cx);
        let mut parts = Vec::with_capacity(images.len() + usize::from(!text.is_empty()));
        if !text.is_empty() {
            parts.push(Part::text(text));
        }
        parts.extend(images);
        self.core.harness.send_message(&id, parts, mode).map_err(|e| e.to_string())?;
        // 标的任务类型只管这一条
        self.route_mark = None;
        cx.emit(ModelEvent::ScrollToEnd);
        cx.notify();
        Ok(())
    }

    /// 当前选中会话的运行状态（未选中会话时为空闲）。
    pub fn current_status(&self) -> AgentStatus {
        self.selected().map_or(AgentStatus::Idle, |id| self.status(id))
    }

    /// 发送一条 `/sleep` 延迟等待指令：无会话时先新建会话，正在等待时默认排在后面。
    pub fn send_sleep(
        &mut self,
        spec: djg_core::SleepSpec,
        raw: String,
        flip: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let id = match self.selected() {
            Some(id) => id.to_string(),
            None if self.worktree_preparing => {
                return Err(::djg_l10n::t!("正在创建独立工作目录，建好之后再发。").to_string());
            }
            None => self.start_session()?,
        };
        if self.current().is_some_and(|v| v.meta.is_archived()) {
            self.core.harness.archive_session(&id, false).map_err(|e| e.to_string())?;
        }
        if self.current().is_some_and(|v| v.meta.unread) {
            let _ = self.core.harness.set_session_unread(&id, false);
        }
        let base_mode = if self.core.harness.agent_status(&id) == AgentStatus::Sleeping {
            SendMode::Queue
        } else {
            self.send_mode()
        };
        let mode = if flip { base_mode.other() } else { base_mode };
        self.core.harness.send_sleep(&id, djg_core::QueuedSleep { spec, raw }, mode).map_err(|e| e.to_string())?;
        let status = self.core.harness.agent_status(&id);
        if status.is_busy() {
            self.statuses.insert(id, status);
        }
        cx.emit(ModelEvent::ScrollToEnd);
        cx.notify();
        Ok(())
    }

    /// 跳过当前正在进行的 `/sleep` 倒计时，立即继续执行队列中的下一条消息。
    pub fn skip_sleep(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.core.harness.skip_sleep(id) {
            cx.notify();
        }
    }

    /// 取消当前正在进行的 `/sleep` 倒计时（若后面还排着消息，保留并暂停队列）。
    pub fn stop_sleep(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(snap) = self.core.harness.run_snapshot(id) {
            let target = djg_core::RunTarget {
                root_session_id: id.to_owned(),
                run_id: snap.run_id,
                expected_revision: snap.revision,
            };
            self.core.harness.control(&target, djg_core::RunAction::Stop);
        } else {
            self.core.harness.interrupt(id);
        }
        cx.notify();
    }

    // ---- 独立工作目录 -------------------------------------------------------------------------

    /// 设置里的总开关。关掉只是不再提供「新对话放进独立目录」，已经建好的照常管理。
    pub fn worktree_enabled(&self) -> bool {
        self.core.config.get().worktree.enabled
    }

    /// 全部登记（含已清理的），新的在前。
    pub fn worktrees(&self) -> &[WorktreeRecord] {
        &self.worktrees
    }

    fn load_worktrees(&mut self) {
        match self.core.workbench.worktrees_all() {
            Ok(list) => {
                self.worktree_homes = list
                    .iter()
                    .filter_map(|record| Some((record.session_id.clone()?, record.origin_dir.clone())))
                    .collect();
                self.worktrees = list;
            }
            Err(e) => log::warn!("读取独立工作目录的登记失败：{e}"),
        }
    }

    /// 建好、合入、清理之后重新读一遍登记。
    pub fn reload_worktrees(&mut self, cx: &mut Context<Self>) {
        self.load_worktrees();
        cx.notify();
    }

    /// 这个会话是不是在某个独立目录里做的。
    pub fn worktree_of(&self, session: &str) -> Option<&WorktreeRecord> {
        self.worktrees.iter().find(|record| record.session_id.as_deref() == Some(session))
    }

    /// 这个路径落在哪个独立目录里（目录清理了也算：里面的旧会话还认得出来）。
    pub fn worktree_containing(&self, path: &Path) -> Option<&WorktreeRecord> {
        self.worktrees.iter().find(|record| record.contains(path))
    }

    /// 侧栏里这个会话归哪个项目：独立目录里的会话归回创建它的项目文件夹，其余就是它自己的工作文件夹。
    pub fn group_of(&self, meta: &SessionMeta) -> PathBuf {
        self.worktree_homes.get(&meta.id).cloned().unwrap_or_else(|| meta.workspace.clone())
    }

    /// 输入框上要不要提供「独立工作目录」：设置开着、现在是新对话、当前项目是有提交的仓库。
    /// 提供的话，返回项目现在所在的分支（游离 HEAD 时是 `Some(None)`）。
    pub fn worktree_offer(&self) -> Option<Option<&str>> {
        if self.selected().is_some() || !self.worktree_enabled() {
            return None;
        }
        match &self.worktree_offer {
            Some((dir, WorktreeOffer::Ready { branch }, _)) if *dir == self.workspace => Some(branch.as_deref()),
            _ => None,
        }
    }

    pub fn worktree_preparing(&self) -> bool {
        self.worktree_preparing
    }

    pub fn worktree_error(&self) -> Option<&str> {
        self.worktree_error.as_deref()
    }

    /// 打开了开关的新对话：原工作目录里没提交的改动数和没跟踪的新文件数（还没数出来是 `None`）。
    pub fn worktree_pending(&self) -> Option<(usize, usize)> {
        self.worktree_pending
    }

    /// 后台看一眼当前项目是不是有提交的 Git 仓库。结果一会儿到；探测过了（30 秒内）就不重复。
    pub fn probe_worktree(&mut self, cx: &mut Context<Self>) {
        let dir = self.workspace.clone();
        if self.is_global(&dir) || self.worktree_probing.as_ref() == Some(&dir) {
            return;
        }
        if self.worktree_offer.as_ref().is_some_and(|(seen, _, at)| *seen == dir && at.elapsed() < OFFER_TTL) {
            return;
        }
        self.worktree_probing = Some(dir.clone());
        self.worktree_probe_gen += 1;
        let probe_gen = self.worktree_probe_gen;
        cx.spawn(async move |this, cx| {
            let probed = dir.clone();
            let offer = cx
                .background_executor()
                .spawn(async move {
                    match djg_plugins::worktree::probe(&probed) {
                        Some(probe) if probe.has_commits => WorktreeOffer::Ready { branch: probe.branch },
                        _ => WorktreeOffer::Unavailable,
                    }
                })
                .await;
            let _ = this.update(cx, |model, cx| {
                // 无论是否切走了项目，都要清掉与当前目录匹配的探测中标记，避免切回原项目时永久卡在 probing。
                if model.worktree_probing.as_ref() == Some(&dir) {
                    model.worktree_probing = None;
                }
                if model.worktree_probe_gen != probe_gen || model.workspace != dir {
                    return;
                }
                model.worktree_offer = Some((dir, offer, Instant::now()));
                cx.notify();
            });
        })
        .detach();
    }

    /// 打开或关掉这个新对话的「独立工作目录」。打开时顺便数一数原工作目录里没提交的改动：它们带不过去，要提前说。
    pub fn set_worktree_draft(&mut self, on: bool, cx: &mut Context<Self>) {
        let on = on && self.worktree_offer().is_some();
        self.draft.worktree = on;
        self.worktree_error = None;
        self.worktree_pending = None;
        self.worktree_pending_gen += 1;
        if on {
            let dir = self.workspace.clone();
            let pending_gen = self.worktree_pending_gen;
            cx.spawn(async move |this, cx| {
                let counted = dir.clone();
                let counts = cx
                    .background_executor()
                    .spawn(async move { djg_plugins::worktree::pending_changes(&counted) })
                    .await;
                let _ = this.update(cx, |model, cx| {
                    if model.worktree_pending_gen == pending_gen && model.draft.worktree && model.workspace == dir {
                        model.worktree_pending = counts;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        cx.notify();
    }

    /// 新对话放进独立目录发出第一条消息：先在后台建目录，建好了再开会话、发消息。
    /// 调用方已经把文字清出了输入框；没建成就用 `Restore` 还回去。
    fn send_in_new_worktree(
        &mut self,
        text: String,
        images: Vec<Part>,
        flip: bool,
        route: Option<Choice>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        // 会话开不出来（项目选定的模型用不了……）就别白建一个目录
        self.core.harness.starting_model(&self.workspace).map_err(|problem| problem.to_string())?;
        let (workbench, paths, dir) = (self.core.workbench.clone(), self.core.paths.clone(), self.workspace.clone());
        let draft_snapshot = self.draft.clone();
        let origin_dir = dir.clone();
        self.worktree_preparing = true;
        self.worktree_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let created = cx
                .background_executor()
                .spawn(async move { djg_plugins::worktree::create(&workbench, &paths, &dir) })
                .await;
            let _ = this.update(cx, |model, cx| {
                model.worktree_created(created, origin_dir, draft_snapshot, text, images, flip, route, cx)
            });
        })
        .detach();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn worktree_created(
        &mut self,
        created: Result<djg_plugins::worktree::Created, String>,
        origin_dir: PathBuf,
        draft_snapshot: Draft,
        text: String,
        images: Vec<Part>,
        flip: bool,
        route: Option<Choice>,
        cx: &mut Context<Self>,
    ) {
        self.worktree_preparing = false;
        let still_on_origin_new_chat = self.chat.is_none() && self.workspace == origin_dir;
        let outcome = created.and_then(|created| {
            self.load_worktrees();
            let id =
                self.start_session_in_with_draft(Some(&created.record), &draft_snapshot, still_on_origin_new_chat)?;
            self.deliver(&id, text.clone(), images, flip, route, cx)?;
            Ok(created)
        });
        match outcome {
            Ok(created) => {
                if still_on_origin_new_chat {
                    self.worktree_error = None;
                }
                if created.modified + created.untracked > 0 {
                    cx.emit(ModelEvent::Notice(::djg_l10n::t!(
                        "已在独立工作目录里开始。原工作目录有 {modified} 处没提交的修改、{untracked} 个新文件，它们没有带进来。";
                        modified: created.modified,
                        untracked: created.untracked
                    )));
                }
            }
            Err(e) => {
                // 仅当用户仍停留在发起请求的新对话页时才写错误提示并还回输入框，避免把旧项目报错串到其他项目。
                if still_on_origin_new_chat {
                    self.worktree_error = Some(e.clone());
                    cx.emit(ModelEvent::Restore(text));
                }
                cx.emit(ModelEvent::Notice(::djg_l10n::t!("没能在独立工作目录里开始，消息没有发出：{e}"; e: e)));
            }
        }
        cx.notify();
    }

    // ---- 任务路由 ----------------------------------------------------------------------------

    /// 设置里开了任务路由、也配了规则的任务类型（输入框上的任务类型按钮据此显示哪些）。
    pub fn routable_kinds(&self) -> Vec<TaskKind> {
        let routing = self.core.harness.settings().routing;
        if !routing.enabled {
            return Vec::new();
        }
        TaskKind::ALL.into_iter().filter(|kind| routing.rule(*kind).is_some()).collect()
    }

    /// 这一条消息标的任务类型。换了对话、规则被关掉或删掉之后，标记作废。
    pub fn route_marked(&self) -> Option<TaskKind> {
        let (chat, kind) = self.route_mark.as_ref()?;
        (*chat == self.chat_key() && self.routable_kinds().contains(kind)).then_some(*kind)
    }

    /// 清掉标的任务类型（换了对话、手动选了模型）。
    pub fn clear_task_mark(&mut self) {
        self.route_mark = None;
    }

    /// 给下一条消息标上任务类型（`None` 是取消）。只标记，不改会话的模型：发送时才按规则选。
    pub fn mark_task(&mut self, kind: Option<TaskKind>, cx: &mut Context<Self>) {
        self.route_mark = kind.map(|kind| (self.chat_key(), kind));
        self.route_cache.borrow_mut().take();
        cx.notify();
    }

    /// 这一轮按规则会用哪个模型。只读：不改会话、不发请求；`input` 是这一条要发的内容。
    pub fn plan_route(&self, kind: TaskKind, input: &[Part]) -> Result<Outcome, RouteError> {
        let workspace = self.current().map_or_else(|| self.workspace.clone(), |view| view.meta.workspace.clone());
        self.core.harness.plan_route(&RouteQuery { kind, workspace: &workspace, session: self.selected(), input })
    }

    /// 换一家服务商重试（调用方已经让用户确认过费用和接收方）：引擎把候选现算一遍，
    /// 确认接收方、换模型，再发一条「请继续」。
    pub fn retry_elsewhere(&mut self, id: &str, model: &ModelRef, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.retry_elsewhere(id, model, true).map_err(|e| e.to_string())?;
        self.refresh_sessions();
        cx.emit(ModelEvent::ScrollToEnd);
        cx.notify();
        Ok(())
    }

    /// 预览缓存的键：这些都没变，预览就不用重算。
    fn preview_stamp(&self, kind: TaskKind) -> PreviewStamp {
        let view = self.current();
        PreviewStamp {
            chat: self.chat_key(),
            kind,
            busy: self.current_busy(),
            updated_at: view.map(|view| view.meta.updated_at.timestamp_millis()),
            model: self.current_model(),
            workspace: view.map_or_else(|| self.workspace.clone(), |view| view.meta.workspace.clone()),
        }
    }

    /// 输入框上方的预览：标了任务类型才有。会话和设置没变就用缓存；发送时会按真正要发的内容重算一遍。
    pub fn route_preview(&self) -> Option<RoutePreview> {
        let kind = self.route_marked()?;
        let stamp = self.preview_stamp(kind);
        if let Some((cached, preview)) = &*self.route_cache.borrow()
            && *cached == stamp
        {
            return Some(preview.clone());
        }
        // 这时输入还没写完：只按已有的上下文估算，加一个空输入
        let preview = RoutePreview { kind, outcome: self.plan_route(kind, &[Part::text("")]) };
        *self.route_cache.borrow_mut() = Some((stamp, preview.clone()));
        Some(preview)
    }

    /// 当前对话里排着队、还没开始处理的消息。
    pub fn queued(&self) -> Vec<QueuedMessage> {
        self.current()
            .map(|view| {
                let harness = &self.core.harness;
                if view.meta.pending_inputs.is_empty() {
                    harness.agent_queue(&view.meta.id).unwrap_or_default()
                } else {
                    // 旧快照里可能还列着已经写入事件日志的消息，按回放结果去重。
                    harness.queued_messages(&view.meta.id)
                }
            })
            .unwrap_or_default()
    }

    /// 把排着队的一条消息撤回来，返回它的文字（已经开始处理的撤不回）。
    pub fn unqueue(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) -> Option<String> {
        let session = self.selected()?;
        match self.core.harness.cancel_queued(session, id) {
            Ok(msg) => {
                cx.notify();
                msg.map(|m| m.text())
            }
            Err(e) => {
                kit::fail(window, cx, e.to_string());
                None
            }
        }
    }

    pub fn start_queued(&mut self, id: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.selected() else { return };
        if let Err(e) = self.core.harness.start_queued(session, id) {
            kit::fail(window, cx, e.to_string());
        }
        cx.notify();
    }

    /// 用草稿上的设置建一个新会话并选中。
    fn start_session(&mut self) -> Result<String, String> {
        self.start_session_in(None)
    }

    /// 同上；`worktree` 是它的独立工作目录：会话的工作文件夹就在里面，登记里记下是哪个会话。
    fn start_session_in(&mut self, worktree: Option<&WorktreeRecord>) -> Result<String, String> {
        let draft = self.draft.clone();
        self.start_session_in_with_draft(worktree, &draft, true)
    }

    fn start_session_in_with_draft(
        &mut self,
        worktree: Option<&WorktreeRecord>,
        draft: &Draft,
        focus_chat: bool,
    ) -> Result<String, String> {
        if worktree.is_none() && self.is_global(&self.workspace) {
            // 默认文件夹可能被用户删了：发第一条消息时补建
            self.core
                .config
                .ensure_default_workspace()
                .map_err(|e| ::djg_l10n::t!("无法创建默认工作文件夹：{e}"; e: e))?;
        }
        let workspace = worktree.map_or_else(|| self.workspace.clone(), WorktreeRecord::workspace);
        let session = self.core.harness.new_session(workspace).map_err(|e| e.to_string())?;
        let id = session.id.clone();
        if let Some(mode) = draft.memory_mode {
            session.set_memory_mode(Some(mode)).map_err(|e| e.to_string())?;
        }
        if let Some(record) = worktree {
            if let Err(e) = self.core.workbench.worktree_bind_session(&record.id, &id) {
                log::warn!("记录独立工作目录属于哪个会话失败：{e}");
            }
            self.load_worktrees();
            if focus_chat {
                self.draft.worktree = false;
                self.worktree_pending = None;
            }
        }
        let patch = SessionPatch {
            model: draft.model.clone(),
            reasoning_effort: Some(draft.effort),
            permission_mode: Some(draft.mode),
            sandbox_mode: Some(draft.sandbox),
            tool_mode: Some(draft.tool_mode),
        };
        if let Err(e) = self.core.harness.update_session(&id, patch) {
            log::warn!("应用草稿设置失败：{e}");
        }
        self.refresh_sessions();
        self.ensure_view(&id);
        let group = worktree.map_or_else(|| self.workspace.clone(), |record| record.origin_dir.clone());
        self.expand_project(&group);
        if focus_chat {
            // 新对话原地变成这个会话
            self.chat = Some(id.clone());
            self.history.replace_current(self.chat.clone());
            if worktree.is_some() {
                // 文件树、Git 面板和新终端跟到独立目录里去
                self.follow_chat();
            }
        }
        self.save_ui();
        Ok(id)
    }

    /// 停下当前对话正在做的事。排着队没来得及处理的消息一并清掉，文字还给输入框，不让打好的字白费。
    pub fn interrupt(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.selected() {
            let dropped = self.core.harness.interrupt(id);
            let text = dropped.iter().map(QueuedMessage::text).collect::<Vec<_>>().join("\n\n");
            if !text.is_empty() {
                cx.emit(ModelEvent::Restore(text));
            }
        }
        cx.notify();
    }

    pub fn compact(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.compact(id).map_err(|e| e.to_string())?;
        cx.notify();
        Ok(())
    }

    pub fn rename_session(&mut self, id: &str, title: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.rename_session(id, title).map_err(|e| e.to_string())?;
        self.refresh_sessions();
        cx.notify();
        Ok(())
    }

    /// 归档会话：停下它正在做的事，从主列表收进「已归档」；记录原样保留，随时可以恢复。
    pub fn archive_session(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.archive_session(id, true).map_err(|e| e.to_string())?;
        self.views.remove(id);
        self.forget_chat(id);
        self.refresh_sessions();
        self.save_ui();
        cx.notify();
        Ok(())
    }

    pub fn unarchive_session(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.archive_session(id, false).map_err(|e| e.to_string())?;
        self.refresh_sessions();
        cx.notify();
        Ok(())
    }

    pub fn delete_session(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.interrupt(id);
        self.core.harness.delete_session(id).map_err(|e| e.to_string())?;
        self.finish_delete_session(id, cx);
        Ok(())
    }

    /// 强制删除会话：普通删除因锁异常、快照失步或文件残缺失败时使用。
    pub fn force_delete_session(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.force_delete_session(id).map_err(|e| e.to_string())?;
        self.finish_delete_session(id, cx);
        Ok(())
    }

    /// 自动修复损坏或保存失败的会话，并刷新该会话视图与列表。
    pub fn repair_session(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.repair_session(id).map_err(|e| e.to_string())?;
        self.views.remove(id);
        if self.selected() == Some(id) {
            self.ensure_view(id);
        }
        self.refresh_sessions();
        cx.notify();
        Ok(())
    }

    fn finish_delete_session(&mut self, id: &str, cx: &mut Context<Self>) {
        // 提醒只记跳转位置：会话没了，指向它的提醒也一起清掉，不留点不开的条目
        if let Err(e) = self.core.workbench.purge_notifications_of_session(id) {
            log::warn!("清理会话的提醒失败：{e}");
        }
        self.refresh_note_counts();
        if self.clear_deleted_session_ui(id) {
            self.save_sidebar_layout();
        }
        self.refresh_sessions();
        self.save_ui();
        cx.notify();
    }

    fn clear_deleted_session_ui(&mut self, id: &str) -> bool {
        self.views.remove(id);
        self.drafts.remove(&DraftKey::Session(id.to_string()));
        let mut order_changed = false;
        for list in self.session_order.values_mut() {
            let before = list.len();
            list.retain(|item| item != id);
            order_changed |= list.len() != before;
        }
        self.forget_chat(id);
        order_changed
    }

    pub fn pin_session(&mut self, id: &str, pinned: bool, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.pin_session(id, pinned).map_err(|e| e.to_string())?;
        self.refresh_sessions();
        cx.notify();
        Ok(())
    }

    pub fn set_session_unread(&mut self, id: &str, unread: bool, cx: &mut Context<Self>) -> Result<(), String> {
        self.core.harness.set_session_unread(id, unread).map_err(|e| e.to_string())?;
        self.refresh_sessions();
        cx.notify();
        Ok(())
    }

    pub fn fork_session(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.fork_with_history(id, false, cx)
    }

    pub(crate) fn fork_before_compaction(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.fork_with_history(id, true, cx)
    }

    fn fork_with_history(&mut self, id: &str, before_compaction: bool, cx: &mut Context<Self>) -> Result<(), String> {
        let forked = if before_compaction {
            self.core.harness.fork_session_before_compaction(id)
        } else {
            self.core.harness.fork_session(id)
        }
        .map_err(|e| e.to_string())?;
        let ws_key = forked.workspace().display().to_string();
        if let Some(order) = self.session_order.get_mut(&ws_key)
            && let Some(pos) = order.iter().position(|x| x == id)
        {
            order.insert(pos + 1, forked.id.clone());
            self.save_sidebar_layout();
        }
        self.refresh_sessions();
        self.select(Some(forked.id.clone()), cx);
        Ok(())
    }

    /// 审批：带着用户看到的那一条的身份交给引擎，核对一致才放行。
    /// 权限在用户看的时候变了，就让引擎按新的权限重新判断这次操作，不放行、也不悄悄丢掉。
    pub fn resolve_approval(
        &mut self,
        id: &str,
        decision: ApprovalDecision,
        cx: &mut Context<Self>,
    ) -> djg_core::ControlResult {
        let guard = self.interactions.iter().find(|p| p.id() == id).map(PendingInteraction::guard);
        let result = guard.map_or(djg_core::ControlResult::AlreadyDone, |guard| {
            self.core.harness.resolve_approval_checked(&guard, decision)
        });
        if result == djg_core::ControlResult::Stale {
            self.core.harness.resolve_approval(id, ApprovalDecision::Recheck);
            cx.emit(ModelEvent::Notice(::djg_l10n::t!("权限刚刚发生变化，已按新的权限重新判断这次操作。").to_string()));
        }
        // 立即从列表去掉，不等引擎回报；晚到的 InteractionResolved 再去一次也无妨
        self.interactions.retain(|p| p.id() != id);
        cx.notify();
        result
    }

    pub fn allow(&mut self, id: &str, scope: AllowScope, cx: &mut Context<Self>) {
        self.resolve_approval(id, ApprovalDecision::Allow(scope), cx);
    }

    pub fn deny(&mut self, id: &str, feedback: Option<String>, cx: &mut Context<Self>) {
        self.resolve_approval(id, ApprovalDecision::Deny { feedback }, cx);
    }

    pub fn answer(&mut self, id: &str, answers: Option<Answers>, cx: &mut Context<Self>) {
        if let Some(guard) = self.interactions.iter().find(|p| p.id() == id).map(PendingInteraction::guard) {
            self.core.harness.resolve_question_checked(&guard, answers);
        }
        self.interactions.retain(|p| p.id() != id);
        cx.notify();
    }

    // ---- 当前会话 / 草稿上的设置 ---------------------------------------------------------------

    pub fn current_model(&self) -> Option<ModelRef> {
        match self.current() {
            Some(v) => v.meta.model.clone(),
            None => self.draft.model.clone(),
        }
    }

    pub fn current_effort(&self) -> ReasoningEffort {
        self.current().map(|v| v.meta.reasoning_effort).unwrap_or(self.draft.effort)
    }

    pub fn current_mode(&self) -> PermissionMode {
        self.current().map(|v| v.meta.permission_mode).unwrap_or(self.draft.mode)
    }

    pub fn current_sandbox(&self) -> SandboxMode {
        self.current().map(|v| v.meta.sandbox_mode).unwrap_or(self.draft.sandbox)
    }

    pub fn current_tool_mode(&self) -> djg_core::ToolMode {
        self.current().map(|v| v.meta.tool_mode).unwrap_or(self.draft.tool_mode)
    }

    /// 当前会话（没有会话时是新对话的草稿）此刻生效的权限边界，输入框和设置页拿去画给用户看。
    pub fn capability_summary(&self) -> djg_core::capability::CapabilitySummary {
        use djg_plugins::permission::{PolicyEnv, recipient_of};
        let sandbox_available = self.core.harness.sandbox().available();
        let env = match self.current() {
            Some(view) => PolicyEnv::for_meta(&view.meta, sandbox_available),
            None => PolicyEnv::draft(
                self.draft.mode,
                self.draft.sandbox,
                self.workspace.clone(),
                false,
                true,
                sandbox_available,
            ),
        };
        let recipient =
            self.current_model().and_then(|model| self.provider(&model.provider).map(recipient_of)).unwrap_or_default();
        self.core.permissions.summarize(&env, recipient)
    }

    pub fn set_model(&mut self, model: ModelRef, cx: &mut Context<Self>) {
        self.patch(SessionPatch { model: Some(model.clone()), ..Default::default() }, |d| d.model = Some(model), cx);
    }

    /// 用户在输入框里手动选了模型：这一条不再按任务路由的规则选，再把焦点还给输入框。
    pub fn pick_model(&mut self, model: ModelRef, cx: &mut Context<Self>) {
        self.route_mark = None;
        self.set_model(model, cx);
        cx.emit(ModelEvent::FocusComposer);
    }

    pub fn set_effort(&mut self, effort: ReasoningEffort, cx: &mut Context<Self>) {
        self.patch(SessionPatch { reasoning_effort: Some(effort), ..Default::default() }, |d| d.effort = effort, cx);
    }

    pub fn set_mode(&mut self, mode: PermissionMode, cx: &mut Context<Self>) {
        match self.selected().map(str::to_string) {
            Some(id) => {
                match self.core.harness.switch_permission_mode(&id, mode) {
                    Ok(Some(warn)) => log::info!("{warn}"),
                    Ok(None) => {}
                    Err(e) => log::warn!("切换权限模式失败：{e}"),
                }
                self.refresh_sessions();
            }
            None => {
                let prev = self.draft.mode;
                self.draft.mode = mode;
                let s = self.core.harness.settings();
                if s.plan.auto_switch && prev != mode {
                    if mode == PermissionMode::Plan {
                        if let Some((planner, effort)) = self.core.harness.resolve_planner_target() {
                            self.draft.model = Some(planner);
                            if let Some(e) = effort {
                                self.draft.effort = e;
                            }
                        }
                    } else if prev == PermissionMode::Plan {
                        if let Some(executor) = s.plan.executor_model {
                            self.draft.model = Some(executor);
                        }
                        if let Some(e) = s.plan.executor_effort {
                            self.draft.effort = e;
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    pub fn set_sandbox(&mut self, sandbox: SandboxMode, cx: &mut Context<Self>) {
        self.patch(SessionPatch { sandbox_mode: Some(sandbox), ..Default::default() }, |d| d.sandbox = sandbox, cx);
    }

    pub fn set_tool_mode(&mut self, tool_mode: djg_core::ToolMode, cx: &mut Context<Self>) {
        self.patch(SessionPatch { tool_mode: Some(tool_mode), ..Default::default() }, |d| d.tool_mode = tool_mode, cx);
    }

    /// 有当前会话就改会话，没有就改草稿。
    fn patch(&mut self, patch: SessionPatch, on_draft: impl FnOnce(&mut Draft), cx: &mut Context<Self>) {
        match self.selected().map(str::to_string) {
            Some(id) => {
                if let Err(e) = self.core.harness.update_session(&id, patch) {
                    log::warn!("修改会话设置失败：{e}");
                }
                self.refresh_sessions();
            }
            None => on_draft(&mut self.draft),
        }
        cx.notify();
    }

    /// 新对话草稿的模型和思考强度：当前项目的偏好，没有偏好就是全局默认。手动选的也丢掉，所以只在
    /// 换了项目、偏好变了这类「该重新取」的时候调用。偏好现在用不了（服务商没了、模型没了、地址变了）时，
    /// 草稿先显示全局默认并记下原因：输入框上提示，真发送时开新会话会被拒绝。
    pub fn refresh_draft(&mut self) {
        match self.core.harness.starting_model(&self.workspace) {
            Ok(start) => {
                self.draft.model = start.model;
                self.draft.effort = start.reasoning_effort;
                self.draft_problem = None;
            }
            Err(problem) => {
                let settings = self.core.harness.settings();
                self.draft.model = settings.default_model.or_else(|| self.core.harness.fallback_model());
                self.draft.effort = settings.default_reasoning_effort;
                self.draft_problem = Some(problem);
            }
        }
        self.draft_for = self.workspace.clone();
    }

    /// 当前项目换了（换文件夹、点开别的项目的对话）：新对话的草稿跟着取那个项目的偏好。
    /// 还在同一个项目里，手动选的模型保留。
    fn sync_draft(&mut self) {
        if self.draft_for != self.workspace {
            // 换了项目：上一个项目里打开的「独立工作目录」开关不带过来
            self.draft.worktree = false;
            self.worktree_pending = None;
            self.worktree_error = None;
            self.refresh_draft();
        }
    }

    /// 新对话现在用不了项目选定的模型的原因。已经有对话时看的是对话自己的模型，没有这回事。
    pub fn draft_problem(&self) -> Option<&PreferenceProblem> {
        self.chat.is_none().then_some(self.draft_problem.as_ref()).flatten()
    }

    /// 项目设置里保存或清除了模型偏好。
    pub fn project_model_changed(&mut self, cx: &mut Context<Self>) {
        self.window_limits.borrow_mut().clear();
        // 项目限定在本机与否会改变任务路由的结果，对话自己没有动静时缓存的预览也要重算
        self.route_cache.borrow_mut().take();
        // 项目偏好的接收方变了：定时任务的「接收方变了」马上重新核对
        self.schedule_view.get_mut().checked = None;
        self.refresh_draft();
        cx.notify();
    }

    /// 设置页改了配置（Provider、默认值）后调用：草稿重新取默认，所有视图重绘。
    pub fn config_changed(&mut self, cx: &mut Context<Self>) {
        // MCP 服务的开关、确认、开放的项目可能刚改过：该启动的启动，该停的停
        if self.core.permissions.has_mcp() {
            self.core.mcp.reconcile();
        }
        self.providers = self.core.harness.providers();
        self.window_limits.borrow_mut().clear();
        self.route_cache.borrow_mut().take();
        // 模型服务的地址可能改了：定时任务的「接收方变了」马上重新核对
        self.schedule_view.get_mut().checked = None;
        // 界面语言可能改了：换了的话，组件库和菜单也跟着换，整扇窗口重画
        let before = djg_l10n::code();
        djg_plugins::apply_locale(&self.core.config.get());
        if before != djg_l10n::code() {
            gpui_kit::component::set_locale(djg_l10n::component_locale());
            crate::shell::install_menus(cx);
            cx.notify();
        }
        let settings = self.core.harness.settings();
        let model_ok = self
            .draft
            .model
            .as_ref()
            .is_some_and(|m| self.provider(&m.provider).is_some_and(|p| p.model(&m.model).is_some()));
        if !model_ok {
            self.draft.model = settings.default_model.or_else(|| self.core.harness.fallback_model());
        }
        // 项目选定的服务商、模型、地址可能刚被改了：问题出现或消失时，草稿重新按项目取
        let problem = self.core.harness.starting_model(&self.workspace).err();
        if problem.is_some() != self.draft_problem.is_some() {
            self.refresh_draft();
        } else {
            self.draft_problem = problem;
        }
        cx.notify();
    }

    /// 设置页改了「新对话的默认设置」：还没开始的新对话跟着换。
    pub fn apply_defaults(&mut self, cx: &mut Context<Self>) {
        let settings = self.core.harness.settings();
        self.draft = Draft {
            model: settings.default_model.or_else(|| self.core.harness.fallback_model()),
            effort: settings.default_reasoning_effort,
            mode: settings.default_permission_mode,
            sandbox: settings.default_sandbox_mode,
            tool_mode: settings.default_tool_mode,
            // 要不要放进独立目录不是「默认设置」，不跟着变
            worktree: self.draft.worktree,
            memory_mode: self.draft.memory_mode,
        };
        // 模型和思考强度仍以当前项目的偏好为先
        self.refresh_draft();
        cx.notify();
    }

    /// 流式更新时只需知道有没有活动，不必逐个检查历史会话。
    pub fn has_activity(&self) -> bool {
        !self.statuses.is_empty() || !self.interactions.is_empty() || self.core.harness.jobs().running_count() > 0
    }

    /// 是否有会话正在执行 `/sleep` 倒计时等待。
    pub fn has_sleeping(&self) -> bool {
        self.statuses.values().any(|s| *s == AgentStatus::Sleeping)
    }

    /// 正在运行的任务数（退出前提示用）。
    pub fn busy_count(&self) -> usize {
        self.sessions.iter().filter(|m| self.is_busy(&m.id)).count() + self.core.harness.jobs().running_count()
    }

    /// 退出前：中断所有还在跑的会话，终止它们的后台任务。
    pub fn shutdown(&self) {
        self.core.harness.shutdown();
        // 电脑操作辅助程序是我们拉起来的，一起收掉
        self.core.computer.shutdown_blocking();
        // MCP 的本机程序也是：先请它们自己退出，不行再强杀
        self.core.mcp.shutdown_blocking();
    }

    /// 窗口标题：当前对话的名字。
    pub fn title(&self) -> SharedString {
        self.chat_title()
    }
}

/// 看过的对话，供「后退 / 前进」；和浏览器的历史一样，后退之后又去了别处，往前的那一截就丢掉。
struct ChatHistory {
    entries: Vec<Option<String>>,
    at: usize,
}

/// 最多记住这么多项。
const HISTORY_LIMIT: usize = 50;

impl ChatHistory {
    fn new(current: Option<String>) -> Self {
        Self { entries: vec![current], at: 0 }
    }

    fn can_back(&self) -> bool {
        self.at > 0
    }

    fn can_forward(&self) -> bool {
        self.at + 1 < self.entries.len()
    }

    /// 去了一个新的对话：接在当前这一项后面（往前的那一截丢掉）；和当前这一项一样就不记。
    fn visit(&mut self, chat: Option<String>) {
        if self.entries[self.at] == chat {
            return;
        }
        self.entries.truncate(self.at + 1);
        self.entries.push(chat);
        if self.entries.len() > HISTORY_LIMIT {
            self.entries.remove(0);
        }
        self.at = self.entries.len() - 1;
    }

    /// 往后退（`step` < 0）或往前进（> 0）几项，返回落在的那一项；已经到头了就是 `None`。
    fn step(&mut self, step: isize) -> Option<Option<String>> {
        let to = self.at.checked_add_signed(step).filter(|&to| to < self.entries.len())?;
        self.at = to;
        Some(self.entries[to].clone())
    }

    /// 当前这一项换成别的：新对话发出了第一条消息，变成了一个真的会话。
    fn replace_current(&mut self, chat: Option<String>) {
        self.entries[self.at] = chat;
    }

    /// 这个会话没了：从历史里去掉，因此挨在一起的重复项合并。
    fn forget(&mut self, id: &str) {
        let mut kept: Vec<Option<String>> = Vec::new();
        let mut at = 0;
        for (ix, entry) in self.entries.iter().enumerate() {
            let removed = entry.as_deref() == Some(id);
            if !removed && kept.last() != Some(entry) {
                kept.push(entry.clone());
            }
            // 当前位置跟着「当前项，或它之前最近的、留下来的那一项」
            if ix <= self.at && !kept.is_empty() {
                at = kept.len() - 1;
            }
        }
        if kept.is_empty() {
            kept.push(None);
        }
        self.entries = kept;
        self.at = at;
    }

    fn ids(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().filter_map(|entry| entry.as_deref())
    }
}

/// 启动时按记下的布局重建：中间主区的对话，和右侧栏的标签。会话已经没有、文件已经不在的跳过。
/// 旧版本把对话和文件放在同一排标签里、右侧栏只有一页，没有 `panel_tabs` 时从它们迁移。
fn restore_layout(ui: &UiSettings, alive: impl Fn(&str) -> bool) -> (Option<String>, Tabs) {
    let mut chat = ui.current_chat.clone().filter(|id| alive(id));
    let (states, active) = match &ui.panel_tabs {
        Some(states) => (states.clone(), ui.panel_active_tab),
        None => {
            let mut files = Vec::new();
            let (mut front_chat, mut first_chat, mut front_file) = (None, None, None);
            for (ix, state) in ui.tabs.iter().enumerate() {
                match state.kind.as_str() {
                    "chat" if alive(&state.target) => {
                        first_chat.get_or_insert_with(|| state.target.clone());
                        if ui.active_tab == Some(ix) {
                            front_chat = Some(state.target.clone());
                        }
                    }
                    "file" => {
                        if ui.active_tab == Some(ix) {
                            front_file = Some(files.len());
                        }
                        files.push(state.clone());
                    }
                    _ => {}
                }
            }
            chat = chat.or(front_chat).or(first_chat);
            // 旧版右侧栏开着的那一页，成为第一个标签并停在它上面（会话详情已移至对话右上角浮窗）
            if ui.panel_open == Some(true) {
                let page = match ui.panel_page.as_deref() {
                    Some("git") => "git",
                    _ => "files",
                };
                files.insert(0, TabState { kind: page.to_string(), target: String::new(), pinned: false });
                (files, Some(0))
            } else {
                (files, front_file)
            }
        }
    };
    let mut items = Vec::new();
    let mut front = None;
    for (ix, state) in states.iter().enumerate() {
        let kind = match state.kind.as_str() {
            "files" => TabKind::Files,
            "git" => TabKind::Git,
            "cost_center" => TabKind::CostCenter,
            "network_monitor" => TabKind::NetworkMonitor,
            "harness_monitor" => TabKind::HarnessMonitor,
            "deliverables" => TabKind::Deliverables,
            "file" if Path::new(&state.target).is_file() => TabKind::File(PathBuf::from(&state.target)),
            _ => continue,
        };
        if active == Some(ix) {
            front = Some(items.len());
        }
        items.push((kind, state.pinned));
    }
    (chat, Tabs::restore(items, front))
}

/// 路径的最后一段。
pub fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string())
}

/// 本机上的模型服务（不需要密钥）。
pub fn is_local(p: &ProviderConfig) -> bool {
    djg_plugins::is_local_model_url(&p.base_url)
}

#[allow(clippy::too_many_arguments)]
fn compute_sidebar_groups(
    sessions: &[SessionMeta],
    sidebar_projects: &[String],
    pinned_projects: &HashSet<String>,
    project_order: &[String],
    session_order: &HashMap<String, Vec<String>>,
    sort: SidebarSort,
    unread_only: bool,
    waiting_ids: &HashSet<String>,
    // 独立工作目录里的会话 → 创建它的项目文件夹：它们归在那个项目下面
    homes: &HashMap<String, PathBuf>,
) -> Vec<(PathBuf, Vec<usize>)> {
    let mut map: HashMap<PathBuf, Vec<usize>> = HashMap::new();
    for (ix, meta) in sessions.iter().enumerate() {
        if meta.is_archived() {
            continue;
        }
        if unread_only && !meta.unread && !waiting_ids.contains(&meta.id) {
            continue;
        }
        map.entry(homes.get(&meta.id).unwrap_or(&meta.workspace).clone()).or_default().push(ix);
    }
    if !unread_only {
        for p in sidebar_projects {
            let path = PathBuf::from(p);
            if path.is_dir() {
                map.entry(path).or_default();
            }
        }
    }

    let mut groups: Vec<(PathBuf, Vec<usize>)> = map
        .into_iter()
        .map(|(workspace, mut list)| {
            let ws_key = workspace.display().to_string();
            let order = session_order.get(&ws_key);
            list.sort_by(|&a, &b| compare_sessions(&sessions[a], &sessions[b], order, sort));
            (workspace, list)
        })
        .collect();

    groups.sort_by(|(wa, la), (wb, lb)| {
        let ka = wa.display().to_string();
        let kb = wb.display().to_string();
        let pa = pinned_projects.contains(&ka);
        let pb = pinned_projects.contains(&kb);
        // 置顶项目始终排在未置顶项目之前
        pb.cmp(&pa).then_with(|| match sort {
            SidebarSort::Recent => {
                let ta = la.iter().map(|&ix| session_activity_time(&sessions[ix])).max();
                let tb = lb.iter().map(|&ix| session_activity_time(&sessions[ix])).max();
                tb.cmp(&ta).then_with(|| ka.cmp(&kb))
            }
            SidebarSort::Custom => {
                let ia = project_order.iter().position(|x| x == &ka);
                let ib = project_order.iter().position(|x| x == &kb);
                match (ia, ib) {
                    (Some(a), Some(b)) => a.cmp(&b),
                    // 未排过序的新项目排在本层级前面，再按最近活动排
                    (None, Some(_)) => std::cmp::Ordering::Less,
                    (Some(_), None) => std::cmp::Ordering::Greater,
                    (None, None) => {
                        let ta = la.iter().map(|&ix| session_activity_time(&sessions[ix])).max();
                        let tb = lb.iter().map(|&ix| session_activity_time(&sessions[ix])).max();
                        tb.cmp(&ta).then_with(|| ka.cmp(&kb))
                    }
                }
            }
        })
    });

    groups
}

fn session_activity_time(meta: &SessionMeta) -> chrono::DateTime<chrono::Utc> {
    meta.last_completed_at.unwrap_or(meta.updated_at)
}

fn compare_sessions(
    a: &SessionMeta,
    b: &SessionMeta,
    order: Option<&Vec<String>>,
    sort: SidebarSort,
) -> std::cmp::Ordering {
    // 置顶会话始终排在未置顶会话之前
    b.pinned.cmp(&a.pinned).then_with(|| match sort {
        SidebarSort::Recent => session_activity_time(b).cmp(&session_activity_time(a)),
        SidebarSort::Custom => {
            let ia = order.and_then(|o| o.iter().position(|x| x == &a.id));
            let ib = order.and_then(|o| o.iter().position(|x| x == &b.id));
            match (ia, ib) {
                (Some(x), Some(y)) => x.cmp(&y),
                (None, Some(_)) => std::cmp::Ordering::Less,
                (Some(_), None) => std::cmp::Ordering::Greater,
                (None, None) => session_activity_time(b).cmp(&session_activity_time(a)),
            }
        }
    })
}

/// 以当前可见顺序 `baseline` 为基线，将 `from` 移动到 `to` 的位置，并保留不在当前基线里的隐藏项。
fn reorder_in_list(list: &mut Vec<String>, mut baseline: Vec<String>, from: &str, to: &str) -> bool {
    let Some(from_ix) = baseline.iter().position(|x| x == from) else { return false };
    let Some(to_ix) = baseline.iter().position(|x| x == to) else { return false };
    if from_ix == to_ix {
        return false;
    }
    let item = baseline.remove(from_ix);
    baseline.insert(to_ix, item);
    for old in list.iter() {
        if !baseline.contains(old) {
            baseline.push(old.clone());
        }
    }
    *list = baseline;
    true
}

/// 系统通知上写什么：只有状态。审批、存储故障只写标题（正文里可能带路径或系统的原始报错），
/// 其余再带上正文的第一行。
pub fn system_text(note: &Notification) -> String {
    let detail = match note.kind.as_str() {
        "approval" | "storage" => "",
        _ => note.body.lines().next().unwrap_or_default(),
    };
    if detail.is_empty() {
        note.title.clone()
    } else {
        ::djg_l10n::t!("{title}：{detail}"; title: note.title, detail: detail)
    }
}

/// 定时任务结束时的系统通知正文：标题是应用名「大结果」，完成时写「已拿到」与之呼应。
#[cfg(test)]
pub fn schedule_notification_text(status: djg_core::schedule::RunStatus) -> &'static str {
    match status {
        djg_core::schedule::RunStatus::Done => ::djg_l10n::t!("已拿到"),
        _ => status.label(),
    }
}

/// 从用户消息事件中解码附带的图片，供聊天区缩略图与右侧栏标签页直接展示。
fn collect_user_images(cache: &mut HashMap<(u64, usize), Arc<gpui_kit::Image>>, event: &djg_core::SessionEvent) {
    let djg_core::EventKind::UserMessage { parts, .. } = &event.kind else { return };
    let mut img_ix = 0usize;
    for part in parts {
        let Part::Image { media_type, data, .. } = part else { continue };
        let ix = img_ix;
        img_ix += 1;
        if data.is_empty() || cache.contains_key(&(event.seq, ix)) {
            continue;
        }
        let Some(format) = image_format_from_mime(media_type) else { continue };
        let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else { continue };
        if bytes.is_empty() {
            continue;
        }
        cache.insert((event.seq, ix), Arc::new(gpui_kit::Image::from_bytes(format, bytes)));
    }
}

fn image_format_from_mime(mime: &str) -> Option<gpui_kit::ImageFormat> {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => Some(gpui_kit::ImageFormat::Png),
        "image/jpeg" | "image/jpg" => Some(gpui_kit::ImageFormat::Jpeg),
        "image/gif" => Some(gpui_kit::ImageFormat::Gif),
        "image/webp" => Some(gpui_kit::ImageFormat::Webp),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use djg_core::{PermissionMode, ReasoningEffort, SandboxMode, message::Usage};

    fn fake_session(id: &str, ws: &str, pinned: bool, unread: bool, mins_ago: i64) -> SessionMeta {
        let ts = chrono::Utc::now() - TimeDelta::minutes(mins_ago);
        SessionMeta {
            id: id.to_string(),
            title: id.to_string(),
            title_locked: true,
            workspace: PathBuf::from(ws),
            created_at: ts,
            updated_at: ts,
            model: None,
            model_recipient: None,
            global_workspace: None,
            memory_project: None,
            memory_mode: None,
            token_budget: None,
            reserved_tokens: 0,
            storage_needs_repair: false,
            pending_inputs: Vec::new(),
            scheduled_network: false,
            reasoning_effort: ReasoningEffort::High,
            permission_mode: PermissionMode::Ask,
            sandbox_mode: SandboxMode::WorkspaceWrite,
            tool_mode: djg_core::ToolMode::Full,
            parent: None,
            profile: None,
            role: None,
            usage: Usage::default(),
            archived_at: None,
            schedule_task_id: None,
            schedule_group_id: None,
            schedule_run_id: None,
            pinned,
            unread,
            last_completed_at: Some(ts),
            latest_run: None,
            forked_from_session_id: None,
            forked_through_seq: None,
            pre_plan_model: None,
            pre_plan_effort: None,
        }
    }

    #[test]
    fn 侧栏分组按置顶与自定义顺序分层排列() {
        let dir_a = std::env::temp_dir();
        let dir_b = std::env::current_dir().unwrap();
        let ka = dir_a.display().to_string();
        let kb = dir_b.display().to_string();

        let sessions = vec![
            fake_session("s1", &ka, false, false, 10),
            fake_session("s2", &ka, true, false, 30),
            fake_session("s3", &kb, false, true, 5),
        ];

        let mut pinned_projects = HashSet::new();
        pinned_projects.insert(ka.clone());

        let mut session_order = HashMap::new();
        session_order.insert(ka.clone(), vec!["s1".to_string(), "s2".to_string()]);

        let groups = compute_sidebar_groups(
            &sessions,
            &[],
            &pinned_projects,
            &[kb.clone(), ka.clone()],
            &session_order,
            SidebarSort::Custom,
            false,
            &HashSet::new(),
            &HashMap::new(),
        );
        // 置顶项目 A 排在 B 前面
        assert_eq!(groups[0].0, dir_a);
        assert_eq!(groups[1].0, dir_b);
        // 置顶会话 s2 即使在 order 中靠后也排在 s1 前面
        assert_eq!(groups[0].1.iter().map(|&i| sessions[i].id.as_str()).collect::<Vec<_>>(), ["s2", "s1"]);

        // 只看未读时只剩 s3 及其项目
        let unread_groups = compute_sidebar_groups(
            &sessions,
            std::slice::from_ref(&ka),
            &pinned_projects,
            &[],
            &session_order,
            SidebarSort::Custom,
            true,
            &HashSet::new(),
            &HashMap::new(),
        );
        assert_eq!(unread_groups.len(), 1);
        assert_eq!(unread_groups[0].0, dir_b);
        assert_eq!(sessions[unread_groups[0].1[0]].id, "s3");
    }

    #[test]
    fn 拖拽重排保留隐藏项() {
        let mut order = vec!["a".into(), "hidden".into(), "b".into(), "c".into()];
        let ok = reorder_in_list(&mut order, vec!["a".into(), "b".into(), "c".into()], "c", "a");
        assert!(ok);
        assert_eq!(order, vec!["c", "a", "b", "hidden"]);
    }

    fn some(id: &str) -> Option<String> {
        Some(id.to_string())
    }

    fn tab(kind: &str, target: &str) -> TabState {
        TabState { kind: kind.to_string(), target: target.to_string(), pinned: false }
    }

    /// 临时目录里放几个真实的文件（恢复布局时只认还在的文件）。
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("djg-layout-{name}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str) -> String {
            let path = self.0.join(name);
            std::fs::write(&path, "x").unwrap();
            path.display().to_string()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn kinds(tabs: &Tabs) -> Vec<TabKind> {
        tabs.list().iter().map(|t| t.kind.clone()).collect()
    }

    #[test]
    fn 后退前进接在当前项后面且往前的一截会丢掉() {
        let mut history = ChatHistory::new(some("a"));
        history.visit(some("b"));
        history.visit(some("c"));
        assert!(history.can_back() && !history.can_forward());
        assert_eq!(history.step(-1), Some(some("b")));
        assert!(history.can_back() && history.can_forward());
        // 后退之后去了别处：往前的那一截不再有
        history.visit(some("d"));
        assert!(!history.can_forward());
        assert_eq!(history.step(-1), Some(some("b")));
        assert_eq!(history.step(-1), Some(some("a")));
        assert_eq!(history.step(-1), None);
        // 去的就是当前这一项，不记
        history.visit(some("a"));
        assert!(!history.can_back() && history.can_forward());
        // 新对话发出第一条消息变成真会话：换掉当前这一项
        history.replace_current(some("e"));
        assert_eq!(history.step(1), Some(some("b")));
        assert_eq!(history.step(-1), Some(some("e")));
    }

    #[test]
    fn 历史最多记住五十项() {
        let mut history = ChatHistory::new(some("0"));
        for n in 1..=60 {
            history.visit(some(&n.to_string()));
        }
        assert_eq!(history.entries.len(), HISTORY_LIMIT);
        assert_eq!(history.entries[0], some("11"));
        assert_eq!(history.at, HISTORY_LIMIT - 1);
    }

    #[test]
    fn 会话删掉后从历史里去掉并合并挨着的重复项() {
        let mut history = ChatHistory::new(some("a"));
        history.visit(some("b"));
        history.visit(some("a"));
        history.visit(some("c"));
        // [a, b, a, c]：去掉 b 之后两个 a 挨在一起，合成一个；当前仍是 c
        history.forget("b");
        assert_eq!(history.entries, vec![some("a"), some("c")]);
        assert_eq!(history.at, 1);
        // 当前项没了，落在它前面最近留下来的那一项上
        history.forget("c");
        assert_eq!(history.entries, vec![some("a")]);
        assert_eq!(history.at, 0);
        // 一个都不剩就是新对话
        history.forget("a");
        assert_eq!(history.entries, vec![None]);
        assert_eq!(history.ids().count(), 0);
    }

    #[test]
    fn 新格式的右侧栏标签原样恢复且跳过已经不存在的文件() {
        let scratch = Scratch::new("new");
        let a = scratch.file("a.rs");
        let ui = UiSettings {
            current_chat: some("s1"),
            panel_tabs: Some(vec![
                tab("git", ""),
                tab("file", &a),
                tab("file", "/missing/b.rs"),
                tab("session", ""),
                tab("files", ""),
            ]),
            panel_active_tab: Some(4),
            ..Default::default()
        };
        let (chat, tabs) = restore_layout(&ui, |id| id == "s1");
        assert_eq!(chat, some("s1"));
        assert_eq!(kinds(&tabs), vec![TabKind::Git, TabKind::File(PathBuf::from(&a)), TabKind::Files]);
        // 丢掉不存在的文件和已移除的 session 标签后，序号指向的文件树仍在前台
        assert_eq!(tabs.active().map(|t| t.kind.clone()), Some(TabKind::Files));
        // 会话已经没了就是新对话
        assert_eq!(restore_layout(&ui, |_| false).0, None);
    }

    #[test]
    fn 旧版配置迁移_对话标签成为当前对话_文件标签进右侧栏() {
        let scratch = Scratch::new("old");
        let (a, b) = (scratch.file("a.rs"), scratch.file("b.rs"));
        let old = UiSettings {
            tabs: vec![tab("chat", "s1"), tab("file", &a), tab("chat", "s2"), tab("file", &b)],
            active_tab: Some(2),
            panel_open: Some(true),
            panel_page: Some("git".to_string()),
            ..Default::default()
        };
        let (chat, tabs) = restore_layout(&old, |_| true);
        // 前台是 s2，就看 s2；旧版右侧栏开着的那一页成为第一个标签并停在它上面，文件标签跟在后面
        assert_eq!(chat, some("s2"));
        assert_eq!(
            kinds(&tabs),
            vec![TabKind::Git, TabKind::File(PathBuf::from(&a)), TabKind::File(PathBuf::from(&b))]
        );
        assert_eq!(tabs.active().map(|t| t.kind.clone()), Some(TabKind::Git));
        // 前台的 s2 已经没了：退到第一个还在的对话
        assert_eq!(restore_layout(&old, |id| id == "s1").0, some("s1"));

        // 右侧栏本来关着：前台是文件标签就停在它上面，对话取第一个
        let closed = UiSettings { active_tab: Some(3), panel_open: None, panel_page: None, ..old };
        let (chat, tabs) = restore_layout(&closed, |_| true);
        assert_eq!(chat, some("s1"));
        assert_eq!(kinds(&tabs), vec![TabKind::File(PathBuf::from(&a)), TabKind::File(PathBuf::from(&b))]);
        assert_eq!(tabs.active().map(|t| t.kind.clone()), Some(TabKind::File(PathBuf::from(&b))));
    }

    #[test]
    fn 什么都没记过就是新对话和空的右侧栏() {
        let (chat, tabs) = restore_layout(&UiSettings::default(), |_| true);
        assert_eq!(chat, None);
        assert!(tabs.is_empty());
    }
}

/// 任务路由在界面状态里的几处细节：预览缓存什么时候作废、标记属于哪个对话。
#[cfg(test)]
mod route_tests {
    use djg_core::{AgentStatus, Missing, Outcome, TaskKind};
    use gpui_kit::TestAppContext;

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use crate::routing_bar::fixture::{World, llama, pro, world};

    /// 开一个新会话并选中它。
    fn open_chat(w: &World, cx: &mut TestAppContext) -> String {
        let id = w.core.harness.new_session(w.dir.clone()).unwrap().id.clone();
        w.model.update(cx, |m, cx| m.select(Some(id.clone()), cx));
        cx.run_until_parked();
        assert_eq!(w.selected(cx).as_deref(), Some(id.as_str()));
        id
    }

    /// 项目选定只用本机的模型（直接写进库里，不通知界面）。
    fn limit_project_to_local(w: &World) {
        let project = w.core.workbench.project_for(&w.dir).unwrap();
        w.core
            .workbench
            .set_project_model(&djg_plugins::workbench::models::ProjectModel {
                project_id: project,
                provider_id: "ollama".into(),
                model_id: "llama3".into(),
                reasoning_effort: None,
                context_limit: None,
                recipient: w.core.harness.recipient_for(Some(&llama()), None).unwrap(),
                updated_at: 0,
            })
            .unwrap();
    }

    fn chosen_model(w: &World, cx: &mut TestAppContext) -> (djg_core::ModelRef, Vec<Vec<Missing>>) {
        match w.model.read_with(cx, |m, _| m.route_preview()).expect("a task kind is marked").outcome {
            Ok(Outcome::Chosen(choice)) => (choice.model, choice.skipped.iter().map(|s| s.missing.clone()).collect()),
            other => panic!("expected a choice, got {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn 标记只属于标它的那个对话(cx: &mut TestAppContext) {
        let w = world(cx);
        let first = open_chat(&w, cx);
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), Some(TaskKind::Plan));
        // 不经过输入框（换对话时它会把标记清掉），模型自己也认得这个标记不是这个对话的
        let second = w.core.harness.new_session(w.dir.clone()).unwrap().id.clone();
        assert_ne!(first, second);
        w.model.update(cx, |m, cx| m.select(Some(second), cx));
        cx.run_until_parked();
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), None);
    }

    #[gpui_kit::test]
    fn 预览缓存的键盯着任务类型忙闲会话动静和模型(cx: &mut TestAppContext) {
        let w = world(cx);
        let id = open_chat(&w, cx);
        w.model.update(cx, |m, _| {
            assert!(m.current().is_some(), "the chat is loaded");
            let base = m.preview_stamp(TaskKind::Plan);
            assert!(m.preview_stamp(TaskKind::Plan) == base, "nothing changed, same key");
            assert!(m.preview_stamp(TaskKind::Edit) != base, "another kind of task");

            // 忙闲：一轮做完的最后一个动静可能只是状态变回空闲，会话本身没有变化
            m.statuses.insert(id.clone(), AgentStatus::Thinking);
            assert!(m.preview_stamp(TaskKind::Plan) != base, "busy");
            m.statuses.remove(&id);
            assert!(m.preview_stamp(TaskKind::Plan) == base);

            // 会话上一次有动静的时间：每一轮做完历史和用量都变了
            let view = m.views.get_mut(&id).unwrap();
            let before = view.meta.updated_at;
            view.meta.updated_at = before + chrono::TimeDelta::milliseconds(5);
            assert!(m.preview_stamp(TaskKind::Plan) != base, "the session moved on");
            m.views.get_mut(&id).unwrap().meta.updated_at = before;
            assert!(m.preview_stamp(TaskKind::Plan) == base);

            // 当前模型
            let original = m.views.get(&id).unwrap().meta.model.clone();
            m.views.get_mut(&id).unwrap().meta.model = Some(llama());
            assert!(m.preview_stamp(TaskKind::Plan) != base, "another model");
            m.views.get_mut(&id).unwrap().meta.model = original;
            assert!(m.preview_stamp(TaskKind::Plan) == base);
        });
    }

    #[gpui_kit::test]
    fn 重新标上任务类型就重算预览(cx: &mut TestAppContext) {
        let w = world(cx);
        open_chat(&w, cx);
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        assert_eq!(chosen_model(&w, cx).0, pro());
        // 项目的偏好从库里直接改了，界面没有收到通知：缓存着的预览还是旧的
        limit_project_to_local(&w);
        assert_eq!(chosen_model(&w, cx).0, pro(), "same key, cached");
        // 取消再标上：重算，这回云端候选因为项目限定在本机被跳过
        w.model.update(cx, |m, cx| m.mark_task(None, cx));
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        let (model, skipped) = chosen_model(&w, cx);
        assert_eq!((model, skipped), (llama(), vec![vec![Missing::LocalOnly]]));
    }

    #[gpui_kit::test]
    fn 项目的模型偏好变了预览跟着重算(cx: &mut TestAppContext) {
        let w = world(cx);
        open_chat(&w, cx);
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        assert_eq!(chosen_model(&w, cx).0, pro());
        // 这个对话自己没有任何动静，项目设置里却改成了只用本机的模型
        limit_project_to_local(&w);
        w.model.update(cx, |m, cx| m.project_model_changed(cx));
        let (model, skipped) = chosen_model(&w, cx);
        assert_eq!((model, skipped), (llama(), vec![vec![Missing::LocalOnly]]));
    }

    #[test]
    fn 定时任务完成通知写已拿到() {
        use crate::model::schedule_notification_text;
        use djg_core::schedule::RunStatus;
        assert_eq!(schedule_notification_text(RunStatus::Done), ::djg_l10n::t!("已拿到"));
        assert_eq!(schedule_notification_text(RunStatus::Interrupted), RunStatus::Interrupted.label());
    }
}
