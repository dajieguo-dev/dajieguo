//! 我的工作台：跨项目看每一次运行的状态，在一处审批、暂停、停止，查看结果。
//!
//! 状态怎么定见 `djg_core::runstate`（方案 5.2 的优先级表）。这里只管把引擎此刻的事实收集起来、
//! 筛选排序、画出来，并把用户的操作原样（带着点击时看到的版本）交给引擎；
//! 引擎说「已过期」「只读」就照实告诉用户，不替他重试。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike as _, Local, NaiveDate, TimeDelta, TimeZone as _, Timelike as _, Utc};
use djg_core::runstate::{self, LiveFacts, Overlay, RunDigest, RunFacts, RunState};
use djg_core::schedule::{RunStatus, Task};
use djg_core::{
    AgentStatus, ControlResult, FailureKind, ModelRef, PendingInteraction, QueuedMessage, RunAction, RunSnapshot,
    RunTarget,
};
use djg_plugins::billing::{
    Breakdown, Filter, ModelTelemetry, Telemetry, Totals, TrendBucket, TrendPoint, format_units, midnight_ms,
};
use gpui_kit::component::chart::AreaChart;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use uuid::Uuid;

use crate::kit::{self, Pick, Segmented, dropdown, hint, note, tag};
use crate::model::{Model, ModelEvent};
use crate::pending::PendingPanel;
use crate::prelude::*;
use crate::theme::Tone;

/// 宽窄两种版面下一行的高度（含行距）；虚拟列表要求同一种版面里每行一样高。
const ROW_WIDE: f32 = 64.;
const ROW_NARROW: f32 = 104.;
/// 中间区域窄于这个宽度，费用与时间折到第二行，停止收进菜单。
const NARROW_BELOW: f32 = 760.;
/// 右侧结果抽屉的宽度；中间区域放不下它和一份像样的列表时，抽屉改为盖住列表。
const DRAWER_W: f32 = 400.;
const DRAWER_INLINE_FROM: f32 = 1040.;
/// 隔多久重新读一次费用与（进行中的）结果摘要。
const TICK: Duration = Duration::from_secs(4);

// ---- 行与纯逻辑 -------------------------------------------------------------------------------

/// 列表里的一行。定时任务没来得及开出会话就失败、或被跳过的行没有 `root`。
#[derive(Clone)]
struct Row {
    key: String,
    root: Option<String>,
    title: String,
    workspace: PathBuf,
    project: String,
    state: RunState,
    overlay: Overlay,
    queue_paused: bool,
    scheduled: bool,
    task_id: Option<String>,
    model: Option<ModelRef>,
    /// 排序与日期筛选用的时间：没结局的是开始时间，有结局的是结束时间。
    when: DateTime<Utc>,
    run_id: Option<Uuid>,
    snapshot: Option<RunSnapshot>,
    approvals: Vec<String>,
    questions: Vec<String>,
    queued: usize,
    failure: Option<FailureKind>,
    message: String,
    missing_dir: bool,
    grade_query: Option<crate::verification::GradeQuery>,
}

fn row_run_status(state: RunState) -> RunStatus {
    match state {
        RunState::Done => RunStatus::Done,
        RunState::Failed => RunStatus::Failed,
        RunState::Interrupted | RunState::Unverified => RunStatus::Interrupted,
        _ => RunStatus::Running,
    }
}

impl Row {
    fn interactions(&self) -> impl Iterator<Item = &str> {
        self.approvals.iter().chain(&self.questions).map(String::as_str)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum StatusFilter {
    #[default]
    All,
    Pending,
    Running,
    Finished,
    Attention,
}

impl StatusFilter {
    const ALL: [Self; 5] = [Self::All, Self::Pending, Self::Running, Self::Finished, Self::Attention];

    fn label(self) -> &'static str {
        match self {
            Self::All => ::djg_l10n::t!("全部状态"),
            Self::Pending => ::djg_l10n::t!("待处理"),
            Self::Running => ::djg_l10n::t!("进行中"),
            Self::Finished => ::djg_l10n::t!("已结束"),
            Self::Attention => ::djg_l10n::t!("需要关注"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum OriginFilter {
    #[default]
    All,
    Manual,
    Scheduled,
}

impl OriginFilter {
    const ALL: [Self; 3] = [Self::All, Self::Manual, Self::Scheduled];

    fn label(self) -> &'static str {
        match self {
            Self::All => ::djg_l10n::t!("全部来源"),
            Self::Manual => ::djg_l10n::t!("手动"),
            Self::Scheduled => ::djg_l10n::t!("定时"),
        }
    }
}

#[derive(Clone, Default)]
struct Filters {
    /// 0 今天 · 1 近七天 · 2 本月 · 3 全部
    range: usize,
    workspace: Option<PathBuf>,
    status: StatusFilter,
    origin: OriginFilter,
    model: Option<ModelRef>,
}

impl Filters {
    /// 有没有用户设的筛选（时间范围不算）。
    fn narrowed(&self) -> bool {
        self.workspace.is_some()
            || self.status != StatusFilter::All
            || self.origin != OriginFilter::All
            || self.model.is_some()
    }
}

/// 范围的起点（含）。「全部」没有起点。
fn range_start(range: usize, today: NaiveDate) -> Option<DateTime<Utc>> {
    let first = match range {
        0 => today,
        1 => today - TimeDelta::days(6),
        2 => NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today),
        _ => return None,
    };
    Utc.timestamp_millis_opt(midnight_ms(first, false)).single()
}

/// 上一周期的时间区间（左闭右开，UTC 毫秒），用于计算环比变化；「全部」没有上一周期。
fn previous_window_ms(range: usize, today: NaiveDate) -> Option<(i64, i64)> {
    match range {
        0 => Some((midnight_ms(today - TimeDelta::days(1), false), midnight_ms(today, false))),
        1 => Some((midnight_ms(today - TimeDelta::days(13), false), midnight_ms(today - TimeDelta::days(6), false))),
        2 => {
            let this_month = NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today);
            let prev_month = if today.month() == 1 {
                NaiveDate::from_ymd_opt(today.year() - 1, 12, 1)
            } else {
                NaiveDate::from_ymd_opt(today.year(), today.month() - 1, 1)
            }
            .unwrap_or(this_month - TimeDelta::days(30));
            Some((midnight_ms(prev_month, false), midnight_ms(this_month, false)))
        }
        _ => None,
    }
}

/// 趋势图的时间粒度：今天按小时，其余范围按天。
fn trend_bucket_for(range: usize) -> TrendBucket {
    if range == 0 { TrendBucket::Hour } else { TrendBucket::Day }
}

/// 除了「状态」以外的筛选：页头统计的口径。还没有结局的运行不受日期限制（昨天开始、还在跑的也要看见）。
fn in_scope(row: &Row, f: &Filters, since: Option<DateTime<Utc>>) -> bool {
    if f.workspace.as_ref().is_some_and(|w| *w != row.workspace) {
        return false;
    }
    match f.origin {
        OriginFilter::Manual if row.scheduled => return false,
        OriginFilter::Scheduled if !row.scheduled => return false,
        _ => {}
    }
    if f.model.as_ref().is_some_and(|m| row.model.as_ref() != Some(m)) {
        return false;
    }
    row.state.is_open() || since.is_none_or(|s| row.when >= s)
}

fn status_matches(row: &Row, status: StatusFilter) -> bool {
    match status {
        StatusFilter::All => true,
        StatusFilter::Pending => row.state.needs_you(),
        StatusFilter::Running => row.state.is_open(),
        StatusFilter::Finished => row.state.is_finished(),
        StatusFilter::Attention => matches!(row.state, RunState::Failed | RunState::Interrupted | RunState::Unverified),
    }
}

/// 默认顺序：要你处理的最前，其次还在动的，再往后排队和已结束的（越新越前）。
fn order(rows: &mut [Row]) {
    rows.sort_by(|a, b| {
        a.state.rank().cmp(&b.state.rank()).then_with(|| b.when.cmp(&a.when)).then_with(|| a.key.cmp(&b.key))
    });
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Stats {
    /// 未决的审批与提问，按交互编号去重。
    pending: usize,
    running: usize,
    done: usize,
    attention: usize,
}

fn stats(rows: &[&Row]) -> Stats {
    let pending: HashSet<&str> = rows.iter().flat_map(|r| r.interactions()).collect();
    Stats {
        pending: pending.len(),
        running: rows.iter().filter(|r| r.state.is_open() && !r.state.needs_you()).count(),
        done: rows.iter().filter(|r| r.state == RunState::Done).count(),
        attention: rows.iter().filter(|r| status_matches(r, StatusFilter::Attention)).count(),
    }
}

/// 这一行此刻允许哪些操作。引擎还会再核对一次（版本、归属），这里只决定画哪些按钮。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Controls {
    review: bool,
    pause: bool,
    resume: bool,
    stop: bool,
    stop_clear: bool,
    pause_queue: bool,
    resume_queue: bool,
}

fn controls(row: &Row) -> Controls {
    let mut c = Controls { review: row.state.needs_you(), ..Controls::default() };
    // 没有运行在跑、排着的消息被暂停着：只有「继续队列」（清空要进会话里一条条处理）
    if row.snapshot.is_none() && row.state == RunState::QueuePaused && row.overlay == Overlay::None {
        c.resume_queue = true;
        return c;
    }
    // 不是本进程在跑的（别的窗口、命令行、已经结束的）一个控制按钮都不给
    if row.snapshot.is_none() || row.overlay == Overlay::ReadOnly {
        return c;
    }
    if matches!(row.state, RunState::Stopping) {
        return c;
    }
    c.stop = row.state.is_open() && row.state != RunState::QueuePaused && row.state != RunState::Queued;
    // 存盘出了问题：不开放新的写操作，只留紧急停止
    if row.overlay == Overlay::Unsaved {
        return c;
    }
    match row.state {
        RunState::Pausing | RunState::Paused => c.resume = true,
        RunState::Running | RunState::WaitingApproval | RunState::WaitingAnswer if !row.scheduled => c.pause = true,
        _ => {}
    }
    if row.queued > 0 {
        c.stop_clear = true;
        if row.queue_paused {
            c.resume_queue = true;
        } else {
            c.pause_queue = true;
        }
    }
    if matches!(row.state, RunState::QueuePaused | RunState::Queued) {
        c.stop = false;
    }
    c
}

/// 项目在列表里的名字。两个目录同名（比如各自的 `api`）时带上位置，不让用户猜是哪一个。
fn workspace_labels(paths: &[PathBuf], base: impl Fn(&Path) -> String) -> HashMap<PathBuf, String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    let names: Vec<String> = paths.iter().map(|p| base(p)).collect();
    for name in &names {
        *counts.entry(name.clone()).or_default() += 1;
    }
    paths
        .iter()
        .zip(names)
        .map(|(path, name)| {
            let label = if counts[&name] > 1 { format!("{name} · {}", kit::tilde(path)) } else { name };
            (path.clone(), label)
        })
        .collect()
}

/// 抽屉里项目那一行：名字加位置；同名项目的名字里已经带着位置，不再写第二遍。
fn project_line(project: &str, workspace: &Path) -> String {
    let place = kit::tilde(workspace);
    if project.ends_with(&place) { project.to_owned() } else { format!("{project} · {place}") }
}

/// 读出来的摘要还能不能用：在跑的运行隔一会儿重读一次；结束的运行不会再变，
/// 但前提是读的时候它已经结束（在它还没结束时读的，结束后要重读，不然会停在等审批那一刻）。
fn digest_is_fresh(run_open: bool, loaded_while_open: bool, age: Duration) -> bool {
    if run_open { age < TICK } else { !loaded_while_open }
}

fn narrow(center_width: f32) -> bool {
    center_width < NARROW_BELOW
}

fn drawer_inline(center_width: f32) -> bool {
    center_width >= DRAWER_INLINE_FROM
}

/// 把已结算和还占着预留的金额加在一起，按币种分开写；没有任何金额就是 `None`。
fn estimate(totals: &Totals) -> Option<String> {
    let mut sums: BTreeMap<&str, i128> = BTreeMap::new();
    for (currency, units) in totals.amounts.iter().chain(&totals.held) {
        *sums.entry(currency.as_str()).or_default() += units;
    }
    (!sums.is_empty())
        .then(|| sums.into_iter().map(|(c, u)| format!("{c} {}", format_units(u, c))).collect::<Vec<_>>().join(" · "))
}

fn tone(state: RunState) -> Tone {
    match state {
        RunState::WaitingApproval | RunState::WaitingAnswer | RunState::Unverified | RunState::Interrupted => {
            Tone::Warn
        }
        RunState::Running | RunState::Pausing | RunState::Stopping => Tone::Info,
        RunState::Done => Tone::Good,
        RunState::Failed => Tone::Bad,
        RunState::Paused | RunState::QueuePaused | RunState::Queued | RunState::Skipped | RunState::Idle => Tone::Quiet,
    }
}

/// 一行里状态标签后面的那句说明：正在做什么，或为什么停在这里。
fn subline(row: &Row) -> String {
    let first = |text: &str| text.lines().next().unwrap_or_default().chars().take(120).collect::<String>();
    let base = match row.state {
        RunState::WaitingApproval => ::djg_l10n::t!("{n} 项操作等你审批"; n: row.approvals.len()),
        RunState::WaitingAnswer => ::djg_l10n::t!("{n} 个问题等你回答"; n: row.questions.len()),
        RunState::Pausing => ::djg_l10n::t!("等当前这一步结束后暂停").to_owned(),
        RunState::Paused => ::djg_l10n::t!("已暂停，继续后会重新核对权限和预算").to_owned(),
        RunState::QueuePaused => ::djg_l10n::t!("队列已暂停，{n} 条消息没有自动开始"; n: row.queued),
        RunState::Stopping => ::djg_l10n::t!("正在停止，等待引擎确认").to_owned(),
        RunState::Queued => ::djg_l10n::t!("{n} 条消息排队中"; n: row.queued),
        RunState::Running => match row.snapshot.as_ref().map(|s| s.status) {
            Some(AgentStatus::Thinking) => ::djg_l10n::t!("模型正在思考").to_owned(),
            Some(AgentStatus::RunningTools) => ::djg_l10n::t!("正在执行工具").to_owned(),
            Some(AgentStatus::Compacting) => ::djg_l10n::t!("正在压缩上下文").to_owned(),
            Some(AgentStatus::Sleeping) => ::djg_l10n::t!("正在等待倒计时").to_owned(),
            _ => ::djg_l10n::t!("后台还有命令在运行").to_owned(),
        },
        RunState::Failed => match row.failure {
            Some(kind) if row.message.is_empty() => kind.label().to_owned(),
            // 引擎给的失败说明常常自己就以原因开头，不再重复一遍
            Some(kind) if row.message.starts_with(kind.label()) => first(&row.message),
            Some(kind) => format!("{} · {}", kind.label(), first(&row.message)),
            None => first(&row.message),
        },
        RunState::Interrupted | RunState::Skipped | RunState::Done => first(&row.message),
        RunState::Unverified => ::djg_l10n::t!("只有开始记录，无法确认结果").to_owned(),
        RunState::Idle => String::new(),
    };
    // 这次运行还在进行、后面又排着消息：不点开菜单也看得出来（排队中、队列暂停这两种状态自己已经写了条数）
    if row.queued > 0 && row.state.is_open() && !matches!(row.state, RunState::Queued | RunState::QueuePaused) {
        return format!("{base} · {}", ::djg_l10n::t!("另有 {n} 条消息排队"; n: row.queued));
    }
    base
}

/// 失败原因对应的下一步建议。
fn advice(kind: FailureKind) -> &'static str {
    match kind {
        FailureKind::Auth => ::djg_l10n::t!("检查模型服务商的密钥是否有效、是否已过期。"),
        FailureKind::RateLimit => ::djg_l10n::t!("服务商在限流，稍等一会儿再试，或换一个模型。"),
        FailureKind::ContextOverflow => ::djg_l10n::t!("对话太长，先压缩上下文，或换一个上下文更大的模型。"),
        FailureKind::Server | FailureKind::Network | FailureKind::Timeout => {
            ::djg_l10n::t!("多半是网络或服务商的临时问题，确认网络后可以再试一次。")
        }
        FailureKind::BadRequest | FailureKind::Protocol => {
            ::djg_l10n::t!("服务商拒绝了请求或返回不完整，换一个模型或检查接口地址。")
        }
        FailureKind::Config => ::djg_l10n::t!("检查模型和服务商的设置。"),
        FailureKind::Budget => ::djg_l10n::t!("费用或 Token 预算不允许继续，到成本与效率里调整预算后再继续。"),
        FailureKind::Platform => ::djg_l10n::t!("当前平台不支持这项检查（比如没有沙箱时定时任务不能执行命令）。"),
        FailureKind::ToolFailed | FailureKind::Loop | FailureKind::StepLimit => {
            ::djg_l10n::t!("它没有取得进展，换个说法重新布置任务，或缩小范围。")
        }
        FailureKind::Unknown => ::djg_l10n::t!("没有记录到更具体的原因，可以打开会话查看过程。"),
    }
}

/// 把指令带着点击时看到的版本交给引擎，再把结果如实告诉用户。
fn control(
    model: &Entity<Model>,
    root: &str,
    (run_id, revision): (Uuid, u64),
    action: RunAction,
    window: &mut Window,
    cx: &mut App,
) {
    let target = RunTarget { root_session_id: root.to_owned(), run_id, expected_revision: revision };
    let (result, dropped) = model.read(cx).core.harness.control(&target, action);
    let text = dropped.iter().map(QueuedMessage::text).collect::<Vec<_>>().join("\n\n");
    model.update(cx, |m, cx| {
        m.restore_draft(root, text, cx);
        cx.notify();
    });
    match result {
        ControlResult::Accepted => {}
        ControlResult::AlreadyDone => kit::info(window, cx, ::djg_l10n::t!("这次运行已经结束了。")),
        ControlResult::Stale => kit::warn(window, cx, ::djg_l10n::t!("它的状态刚刚变了，请看清最新状态再操作。")),
        ControlResult::ReadOnly => {
            kit::warn(window, cx, ::djg_l10n::t!("这次运行属于别的窗口或命令行，这里只能查看。"))
        }
        ControlResult::NotSupported => kit::info(window, cx, ::djg_l10n::t!("这类任务不支持这个操作。")),
    }
}

// ---- 加载 -------------------------------------------------------------------------------------

/// 从本机账本读出的费用：每次运行一份，加上这个范围的合计。
#[derive(Default)]
struct Costs {
    by_run: HashMap<String, Totals>,
    total: Totals,
    loaded: bool,
    error: Option<String>,
}

/// 工作台统计看板数据：当前范围、上一周期、今日/昨日、趋势序列与模型排行。
#[derive(Default)]
struct Analytics {
    current: Telemetry,
    previous: Option<Telemetry>,
    today: Telemetry,
    yesterday: Telemetry,
    trend: Vec<TrendPoint>,
    range: usize,
    by_model: Vec<ModelTelemetry>,
    loaded: bool,
    error: Option<String>,
}

struct DigestState {
    root: String,
    run: Uuid,
    loaded_at: Instant,
    /// 读的时候这次运行还没结束：它之后还会变，结束了要重读一遍。
    was_open: bool,
    result: Result<RunDigest, String>,
}

enum Entry {
    Item { label: String, icon: IconName, run: Pick },
    Separator,
}

/// 一个「⋯」按钮，点开是一组操作。
fn action_menu(id: SharedString, entries: Vec<Entry>) -> impl IntoElement {
    let entries = Rc::new(entries);
    Button::new(id).ghost().small().icon(IconName::Ellipsis).tooltip(::djg_l10n::t!("更多")).dropdown_menu(
        move |menu, _, _| {
            let mut menu = menu.min_w(px(220.));
            for entry in entries.iter() {
                menu = match entry {
                    Entry::Separator => menu.item(PopupMenuItem::separator()),
                    Entry::Item { label, icon, run } => {
                        let run = run.clone();
                        menu.item(
                            PopupMenuItem::new(label.clone())
                                .icon(*icon)
                                .on_click(move |_, window, cx| run(window, cx)),
                        )
                    }
                };
            }
            menu
        },
    )
}

pub struct TaskCenter {
    model: Entity<Model>,
    filters: Filters,
    /// 筛选并排好序的行，列表直接按它画。
    rows: Vec<Row>,
    stats: Stats,
    /// 项目、模型下拉的候选。
    workspaces: Vec<(PathBuf, String)>,
    models: Vec<ModelRef>,
    /// 一共有多少会话行（筛选前），用来区分「还没有任务」和「筛选后没有」。
    total_rows: usize,
    selected: Option<String>,
    narrow: bool,
    inline_drawer: bool,
    scroll: UniformListScrollHandle,
    pending: Entity<PendingPanel>,
    costs: Costs,
    analytics: Analytics,
    stats_open: bool,
    /// 趋势图维度：0 Token 用量 · 1 调用次数 · 2 平均耗时 · 3 首 Token 耗时
    trend_metric: usize,
    costs_loading: bool,
    costs_stale: bool,
    digest: Option<DigestState>,
    digest_loading: bool,
    generation: u64,
    _observe: Subscription,
}

/// 任务中心行上的分级查询：绑定到会话最近一轮的真实 Agent 运行号（没有最近运行时也不回退「最近一份证据」）。
fn session_grade_query(
    session_id: &str,
    latest: Option<&djg_core::session::LatestRun>,
) -> crate::verification::GradeQuery {
    crate::verification::GradeQuery::Evidence { session_id: session_id.to_owned(), run_id: latest.map(|r| r.id) }
}

impl TaskCenter {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let pending = cx.new(|cx| PendingPanel::new(model.clone(), cx));
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(TICK).await;
                let alive = this.update(cx, |this, cx| {
                    if this.model.read(cx).task_center_open {
                        this.costs_stale = true;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            model,
            filters: Filters::default(),
            rows: Vec::new(),
            stats: Stats::default(),
            workspaces: Vec::new(),
            models: Vec::new(),
            total_rows: 0,
            selected: None,
            narrow: false,
            inline_drawer: true,
            scroll: UniformListScrollHandle::new(),
            pending,
            costs: Costs::default(),
            analytics: Analytics::default(),
            stats_open: true,
            trend_metric: 0,
            costs_loading: false,
            costs_stale: true,
            digest: None,
            digest_loading: false,
            generation: 0,
            _observe: observe,
        }
    }

    // ---- 收集事实 ----

    /// 从引擎、会话列表和定时任务收集每一行，筛选、排序、统计。
    fn rebuild(&mut self, cx: &App) {
        let m = self.model.read(cx);
        let harness = &m.core.harness;
        let active_jobs = harness.jobs().active_run_ids();
        let today = Local::now().date_naive();
        let since = range_start(self.filters.range, today);

        let mut all: Vec<Row> = Vec::new();
        let mut paths: Vec<PathBuf> = Vec::new();
        for meta in m.sessions().iter().filter(|s| !s.is_child()) {
            if let Some(row) = self.session_row(m, meta, &active_jobs) {
                paths.push(row.workspace.clone());
                all.push(row);
            }
        }
        for task in m.core.schedules.list() {
            self.unattached_rows(m, &task, &mut all, &mut paths);
        }
        paths.sort();
        paths.dedup();
        let labels = workspace_labels(&paths, |p| m.project_label(p));
        for row in &mut all {
            if let Some(label) = labels.get(&row.workspace) {
                row.project.clone_from(label);
            }
        }
        self.workspaces = paths.iter().map(|p| (p.clone(), labels.get(p).cloned().unwrap_or_default())).collect();
        let mut models: Vec<ModelRef> = all.iter().filter_map(|r| r.model.clone()).collect();
        models.sort_by(|a, b| (&a.provider, &a.model).cmp(&(&b.provider, &b.model)));
        models.dedup();
        self.models = models;
        self.total_rows = all.len();

        let scope: Vec<Row> = all.into_iter().filter(|r| in_scope(r, &self.filters, since)).collect();
        self.stats = stats(&scope.iter().collect::<Vec<_>>());
        // 「已完成」只数这个范围内结束的；待处理是此刻的事，不受范围限制（已在 in_scope 里放行）
        self.rows = scope.into_iter().filter(|r| status_matches(r, self.filters.status)).collect();
        order(&mut self.rows);
        if let Some(key) = &self.selected
            && !self.rows.iter().any(|r| &r.key == key)
        {
            self.selected = None;
        }
    }

    fn session_row(&self, m: &Model, meta: &djg_core::SessionMeta, active_jobs: &HashSet<Uuid>) -> Option<Row> {
        let harness = &m.core.harness;
        let snapshot = harness.run_snapshot(&meta.id);
        let interactions = m.pending_for(&meta.id);
        let approvals: Vec<String> = interactions
            .iter()
            .filter(|p| matches!(p, PendingInteraction::Approval(_)))
            .map(|p| p.id().to_owned())
            .collect();
        let questions: Vec<String> = interactions
            .iter()
            .filter(|p| matches!(p, PendingInteraction::Question(_)))
            .map(|p| p.id().to_owned())
            .collect();
        let latest = meta.latest_run.as_ref();
        let queued = snapshot.as_ref().map_or(meta.pending_inputs.len(), |s| s.queued);
        let facts = RunFacts {
            owner: harness.run_owner(&meta.id),
            live: snapshot.as_ref().map(|s| LiveFacts {
                control: s.control,
                busy: s.status.is_busy(),
                queue_paused: s.queue_paused,
            }),
            approvals: approvals.len(),
            questions: questions.len(),
            background: latest.is_some_and(|r| active_jobs.contains(&r.id)),
            queued,
            // 停止本次之后、或重启后恢复的队列：没有运行在跑，但消息被暂停着，不会自己开始
            idle_queue_paused: snapshot.is_none() && queued > 0 && harness.queue_paused(&meta.id),
            save_failed: meta.storage_needs_repair,
            latest: latest.map(|r| r.status),
        };
        let view = runstate::classify(&facts);
        // 从没运行过的空会话不是任务；归档的只在还没结束时才出现
        if view.state == RunState::Idle || (meta.is_archived() && !view.state.is_open()) {
            return None;
        }
        let when = match latest {
            Some(run) if view.state.is_open() => run.started_at,
            Some(run) => run.finished_at.unwrap_or(meta.updated_at),
            None => meta.updated_at,
        };
        Some(Row {
            key: meta.id.clone(),
            root: Some(meta.id.clone()),
            title: djg_core::session::display_title(&meta.title).to_owned(),
            workspace: meta.workspace.clone(),
            project: m.project_label(&meta.workspace),
            state: view.state,
            overlay: view.overlay,
            queue_paused: view.queue_paused,
            scheduled: meta.is_scheduled(),
            task_id: meta.schedule_task_id.clone(),
            model: meta.model.clone(),
            when,
            run_id: latest.map(|r| r.id),
            snapshot,
            approvals,
            questions,
            queued,
            failure: latest.and_then(|r| r.failure),
            message: latest.map(|r| r.message.clone()).unwrap_or_default(),
            missing_dir: !meta.workspace.as_os_str().is_empty() && !meta.workspace.is_dir(),
            grade_query: Some(session_grade_query(&meta.id, latest)),
        })
    }

    /// 定时任务没有会话的几种结局：到点被跳过，或者还没来得及开出会话就失败了。没有会话就不给「打开」。
    fn unattached_rows(&self, m: &Model, task: &Task, out: &mut Vec<Row>, paths: &mut Vec<PathBuf>) {
        let workspace = task.workspace.as_deref().map(PathBuf::from).unwrap_or_else(|| m.global_dir());
        let ts = |ms: i64| Utc.timestamp_millis_opt(ms).single().unwrap_or_else(Utc::now);
        let base = |key: String, state: RunState, when: i64, message: String| Row {
            key,
            root: None,
            title: task.name.clone(),
            workspace: workspace.clone(),
            project: m.project_label(&workspace),
            state,
            overlay: Overlay::None,
            queue_paused: false,
            scheduled: true,
            task_id: Some(task.id.clone()),
            model: task.model.clone(),
            when: ts(when),
            run_id: None,
            snapshot: None,
            approvals: Vec::new(),
            questions: Vec::new(),
            queued: 0,
            failure: None,
            message,
            missing_dir: !workspace.is_dir(),
            grade_query: None,
        };
        for skip in &task.recent_skips {
            out.push(base(format!("skip:{}:{}", task.id, skip.at), RunState::Skipped, skip.at, skip.reason.clone()));
            paths.push(workspace.clone());
        }
        for run in task.recent_runs.iter().chain(&task.last_run).filter(|r| r.session_id.is_empty()) {
            let state = match run.status {
                RunStatus::Done => RunState::Done,
                RunStatus::Failed => RunState::Failed,
                RunStatus::Interrupted => RunState::Interrupted,
                RunStatus::Running => RunState::Unverified,
            };
            let key = format!("run:{}:{}", task.id, run.at);
            if out.iter().any(|r| r.key == key) {
                continue;
            }
            let mut row = base(key, state, run.finished_at.unwrap_or(run.at), run.message.clone());
            row.grade_query = Some(crate::verification::GradeQuery::TaskRun(Box::new(run.clone())));
            out.push(row);
            paths.push(workspace.clone());
        }
    }

    // ---- 异步读取 ----

    /// 重新读费用与统计。范围或筛选变了，或定时器到点就调用。
    fn load_costs(&mut self, cx: &mut Context<Self>) {
        if self.costs_loading {
            return;
        }
        self.costs_loading = true;
        self.costs_stale = false;
        self.generation += 1;
        let generation = self.generation;
        let wb = self.model.read(cx).core.workbench.clone();
        let range = self.filters.range;
        let today = Local::now().date_naive();
        let from_ms = range_start(range, today).map(|t| t.timestamp_millis());
        let prev_window = previous_window_ms(range, today);
        let today_ms = midnight_ms(today, false);
        let yesterday_ms = midnight_ms(today - TimeDelta::days(1), false);
        let bucket = trend_bucket_for(range);
        let workspace = self.filters.workspace.clone();
        let origin = match self.filters.origin {
            OriginFilter::All => None,
            OriginFilter::Manual => Some("manual".to_owned()),
            OriginFilter::Scheduled => Some("scheduled".to_owned()),
        };
        let model_filter = self.filters.model.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    wb.status()?;
                    let everything = Filter { from_ms, ..Filter::default() };
                    let by_run = wb
                        .breakdown(&everything, Breakdown::Run)?
                        .into_iter()
                        .map(|g| (g.key, g.totals))
                        .collect::<HashMap<_, _>>();
                    let project_id = match workspace {
                        Some(path) => Some(wb.project_for(&path)?),
                        None => None,
                    };
                    let base = Filter {
                        project_id,
                        origin,
                        provider_id: model_filter.as_ref().map(|m| m.provider.clone()),
                        model_id: model_filter.as_ref().map(|m| m.model.clone()),
                        ..Filter::default()
                    };
                    let scoped = Filter { from_ms, ..base.clone() };
                    let total = wb.totals(&scoped)?;
                    let current = wb.telemetry(&scoped)?;
                    let previous = match prev_window {
                        Some((p_from, p_to)) => {
                            Some(wb.telemetry(&Filter { from_ms: Some(p_from), to_ms: Some(p_to), ..base.clone() })?)
                        }
                        None => None,
                    };
                    let today_stats = wb.telemetry(&Filter { from_ms: Some(today_ms), ..base.clone() })?;
                    let yesterday_stats =
                        wb.telemetry(&Filter { from_ms: Some(yesterday_ms), to_ms: Some(today_ms), ..base.clone() })?;
                    let trend = wb.telemetry_trend(&scoped, bucket)?;
                    let by_model = wb.telemetry_by_model(&scoped, 4)?;
                    Ok::<_, String>((
                        by_run,
                        total,
                        Analytics {
                            current,
                            previous,
                            today: today_stats,
                            yesterday: yesterday_stats,
                            trend,
                            range,
                            by_model,
                            loaded: true,
                            error: None,
                        },
                    ))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                this.costs_loading = false;
                match result {
                    Ok((by_run, total, analytics)) => {
                        this.costs = Costs { by_run, total, loaded: true, error: None };
                        this.analytics = analytics;
                    }
                    Err(e) => {
                        this.costs.error = Some(e.clone());
                        this.analytics.error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 读出选中那一行最近一次运行的过程，折成结果摘要（只读本机会话记录，不调用模型）。
    fn load_digest(&mut self, root: String, run: Uuid, open: bool, cx: &mut Context<Self>) {
        if self.digest_loading {
            return;
        }
        self.digest_loading = true;
        let harness = self.model.read(cx).core.harness.clone();
        cx.spawn(async move |this, cx| {
            let id = root.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut events = Vec::new();
                    harness.read_session(&id, |e| events.push(e.clone())).map_err(|e| e.to_string())?;
                    Ok::<_, String>(runstate::digest(run, &events))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.digest_loading = false;
                this.digest = Some(DigestState { root, run, loaded_at: Instant::now(), was_open: open, result });
                cx.notify();
            });
        })
        .detach();
    }

    fn select(&mut self, row: &Row, cx: &mut Context<Self>) {
        self.selected = Some(row.key.clone());
        if let Some(root) = &row.root {
            self.pending.update(cx, |p, _| p.set_root(root.clone()));
        }
        // 换了一行就清掉旧的摘要，不让上一行的结果挂在这一行下面
        if self.digest.as_ref().is_some_and(|d| Some(&d.root) != row.root.as_ref() || Some(d.run) != row.run_id) {
            self.digest = None;
        }
        cx.notify();
    }

    fn set_filters(&mut self, apply: impl FnOnce(&mut Filters), reload: bool, cx: &mut Context<Self>) {
        apply(&mut self.filters);
        if reload {
            self.costs_stale = true;
        }
        cx.notify();
    }

    // ---- 画 ----

    fn header(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let model = self.model.clone();
        let is_work = model.read(cx).is_work_mode();
        let range_labels =
            [::djg_l10n::t!("今天"), ::djg_l10n::t!("近七天"), ::djg_l10n::t!("本月"), ::djg_l10n::t!("全部")];
        let cost = if let Some(error) = &self.costs.error {
            ::djg_l10n::t!("费用统计不可用：{e}"; e: error)
        } else if !self.costs.loaded {
            ::djg_l10n::t!("费用统计中…").to_owned()
        } else {
            let mut text = estimate(&self.costs.total).unwrap_or_else(|| "—".to_owned());
            if self.costs.total.unpriced > 0 {
                text.push_str(&::djg_l10n::t!("（含 {n} 次未计价）"; n: self.costs.total.unpriced));
            }
            text
        };
        let stat = |label: &'static str, n: usize, tone: Tone| {
            h_flex().gap_1().items_center().child(note(label, cx)).child(
                div()
                    .text_sm()
                    .font_semibold()
                    .text_color(if n > 0 && tone == Tone::Warn { theme.warning } else { theme.foreground })
                    .child(n.to_string()),
            )
        };
        v_flex()
            .gap_2()
            .p_4()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .flex_wrap()
                    .child(div().text_lg().font_semibold().child(if is_work {
                        ::djg_l10n::t!("任务中心")
                    } else {
                        ::djg_l10n::t!("我的工作台")
                    }))
                    .child(Segmented::new("task-range", range_labels, self.filters.range).compact().on_select({
                        let this = this.clone();
                        move |ix, _, cx| {
                            let ix = *ix;
                            this.update(cx, |this, cx| this.set_filters(|f| f.range = ix, true, cx));
                        }
                    }))
                    .child(div().flex_1())
                    .child(
                        Button::new("run-compare-open")
                            .small()
                            .outline()
                            .icon(IconName::GitCompare)
                            .label(::djg_l10n::t!("运行对比"))
                            .on_click({
                                let model = model.clone();
                                move |_, window, cx| crate::run_compare::open(model.clone(), window, cx)
                            }),
                    )
                    .child(
                        Button::new("deliverables-library")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("交付物库"))
                            .on_click({
                                let model = model.clone();
                                move |_, window, cx| crate::deliverables::open_library(model.clone(), window, cx)
                            }),
                    )
                    .child(
                        Button::new("check-report")
                            .small()
                            .outline()
                            .label(if self.model.read(cx).unread_summaries > 0 {
                                ::djg_l10n::t!("检查日报（{n}）"; n: self.model.read(cx).unread_summaries)
                            } else {
                                ::djg_l10n::t!("检查日报").to_owned()
                            })
                            .on_click({
                                let model = model.clone();
                                move |_, window, cx| crate::checks::open_report(model.clone(), window, cx)
                            }),
                    )
                    .when(!is_work, |row| {
                        row.child(
                            Button::new("toggle-stats")
                                .small()
                                .outline()
                                .label(if self.stats_open {
                                    ::djg_l10n::t!("收起统计")
                                } else {
                                    ::djg_l10n::t!("展开统计")
                                })
                                .on_click({
                                    let this = this.clone();
                                    move |_, _, cx| {
                                        this.update(cx, |this, cx| {
                                            this.stats_open = !this.stats_open;
                                            cx.notify();
                                        })
                                    }
                                }),
                        )
                    })
                    .child(
                        Button::new("cost-center")
                            .small()
                            .outline()
                            .label(if is_work {
                                ::djg_l10n::t!("费用与预算")
                            } else {
                                ::djg_l10n::t!("成本与效率")
                            })
                            .on_click({
                                let model = model.clone();
                                move |_, window, cx| crate::cost_center::open(model.clone(), window, cx)
                            }),
                    )
                    .child(
                        Button::new("leave-task-center")
                            .small()
                            .ghost()
                            .label(::djg_l10n::t!("返回对话"))
                            .on_click(move |_, _, cx| model.update(cx, |m, cx| m.toggle_task_center(cx))),
                    ),
            )
            .child(
                h_flex()
                    .gap_4()
                    .items_center()
                    .flex_wrap()
                    .child(stat(::djg_l10n::t!("待处理"), self.stats.pending, Tone::Warn))
                    .child(stat(::djg_l10n::t!("进行中"), self.stats.running, Tone::Info))
                    .child(stat(::djg_l10n::t!("已完成"), self.stats.done, Tone::Good))
                    .child(stat(::djg_l10n::t!("需要关注"), self.stats.attention, Tone::Warn))
                    .child(div().flex_1())
                    .when(!is_work, |row| {
                        row.child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(note(::djg_l10n::t!("预计费用"), cx))
                                .child(div().text_sm().font_semibold().child(cost)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn filter_bar(&self, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let is_work = self.model.read(cx).is_work_mode();
        let pick = |apply: Rc<dyn Fn(&mut Filters)>, reload: bool| -> Pick {
            let this = this.clone();
            Rc::new(move |_: &mut Window, cx: &mut App| {
                let apply = apply.clone();
                this.update(cx, |this, cx| this.set_filters(|f| apply(f), reload, cx));
            })
        };
        let project_label = self
            .filters
            .workspace
            .as_ref()
            .and_then(|w| self.workspaces.iter().find(|(p, _)| p == w).map(|(_, l)| l.clone()))
            .unwrap_or_else(|| ::djg_l10n::t!("全部项目").to_owned());
        let mut project_items: Vec<(String, bool, Pick)> = vec![(
            ::djg_l10n::t!("全部项目").to_owned(),
            self.filters.workspace.is_none(),
            pick(Rc::new(|f| f.workspace = None), true),
        )];
        for (path, label) in &self.workspaces {
            let target = path.clone();
            project_items.push((
                label.clone(),
                self.filters.workspace.as_ref() == Some(path),
                pick(Rc::new(move |f| f.workspace = Some(target.clone())), true),
            ));
        }
        let status_items: Vec<(String, bool, Pick)> = StatusFilter::ALL
            .into_iter()
            .map(|s| (s.label().to_owned(), self.filters.status == s, pick(Rc::new(move |f| f.status = s), false)))
            .collect();
        let origin_items: Vec<(String, bool, Pick)> = OriginFilter::ALL
            .into_iter()
            .map(|o| (o.label().to_owned(), self.filters.origin == o, pick(Rc::new(move |f| f.origin = o), true)))
            .collect();
        let mut model_items: Vec<(String, bool, Pick)> = vec![(
            ::djg_l10n::t!("全部模型").to_owned(),
            self.filters.model.is_none(),
            pick(Rc::new(|f| f.model = None), true),
        )];
        for m in &self.models {
            let target = m.clone();
            model_items.push((
                m.model.clone(),
                self.filters.model.as_ref() == Some(m),
                pick(Rc::new(move |f| f.model = Some(target.clone())), true),
            ));
        }
        let model_label =
            self.filters.model.as_ref().map_or_else(|| ::djg_l10n::t!("全部模型").to_owned(), |m| m.model.clone());
        h_flex()
            .gap_2()
            .px_4()
            .py_2()
            .flex_wrap()
            .items_center()
            .child(dropdown("task-filter-project", project_label, project_items))
            .child(dropdown("task-filter-status", self.filters.status.label(), status_items))
            .child(dropdown("task-filter-origin", self.filters.origin.label(), origin_items))
            .when(!is_work, |bar| bar.child(dropdown("task-filter-model", model_label, model_items)))
            .when(self.filters.narrowed(), |bar| {
                let this = this.clone();
                bar.child(Button::new("task-filter-clear").small().ghost().label(::djg_l10n::t!("清除筛选")).on_click(
                    move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            let range = this.filters.range;
                            this.filters = Filters { range, ..Filters::default() };
                            this.costs_stale = true;
                            cx.notify();
                        })
                    },
                ))
            })
            .into_any_element()
    }

    /// 每一行右边的按钮：主操作、当前允许的控制，其余收进菜单。
    /// 抽屉里也放一份控制（`in_drawer`）：不再有「查看」这个主操作，「打开会话」在抽屉底部已经有了。
    fn row_actions(&self, row: &Row, narrow: bool, in_drawer: bool, cx: &Context<Self>) -> AnyElement {
        let c = controls(row);
        let this = cx.entity();
        let model = self.model.clone();
        let key = row.key.clone();
        let mut inline: Vec<AnyElement> = Vec::new();
        let mut entries: Vec<Entry> = Vec::new();

        let primary = match row.state {
            _ if in_drawer => None,
            RunState::WaitingApproval => Some(::djg_l10n::t!("审批")),
            RunState::WaitingAnswer => Some(::djg_l10n::t!("回答")),
            RunState::Done => Some(::djg_l10n::t!("查看结果")),
            RunState::Failed | RunState::Interrupted => Some(::djg_l10n::t!("查看原因")),
            RunState::Unverified => Some(::djg_l10n::t!("核对")),
            _ => None,
        };
        if let Some(label) = primary {
            let (this, row) = (this.clone(), row.clone());
            inline.push(
                Button::new(SharedString::from(format!("task-primary-{key}")))
                    .small()
                    .when(c.review, |b| b.primary())
                    .when(!c.review, |b| b.outline())
                    .label(label)
                    .on_click(move |_, _, cx| this.update(cx, |this, cx| this.select(&row, cx)))
                    .into_any_element(),
            );
        }

        // 指令要带着点击时看到的运行号和版本；没有运行在跑时只有「继续队列」，它不看这两样
        let handle = match (&row.snapshot, row.run_id) {
            (Some(s), _) => Some((s.run_id, s.revision)),
            (None, run) if c.resume_queue => Some((run.unwrap_or_default(), 0)),
            _ => None,
        };
        if let (Some(handle), Some(root)) = (handle, row.root.clone()) {
            let title = row.title.clone();
            let act = |action: RunAction, confirm: Option<(String, String)>| -> Pick {
                let (model, root) = (model.clone(), root.clone());
                Rc::new(move |window: &mut Window, cx: &mut App| {
                    let (model, root) = (model.clone(), root.clone());
                    match &confirm {
                        Some((title, message)) => kit::confirm(
                            window,
                            cx,
                            title.clone(),
                            message.clone(),
                            ::djg_l10n::t!("确认"),
                            true,
                            move |window, cx| control(&model, &root, handle, action, window, cx),
                        ),
                        None => control(&model, &root, handle, action, window, cx),
                    }
                })
            };
            let button = |id: &str, label: &'static str, run: Pick| {
                Button::new(SharedString::from(format!("{id}-{key}")))
                    .small()
                    .outline()
                    .label(label)
                    // 点控制按钮只做这件事，不要同时选中这一行、打开它的抽屉
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        run(window, cx)
                    })
                    .into_any_element()
            };
            if c.pause {
                let run = act(RunAction::Pause, None);
                if narrow {
                    entries
                        .push(Entry::Item { label: ::djg_l10n::t!("暂停").to_owned(), icon: IconName::Pause, run });
                } else {
                    inline.push(button("task-pause", ::djg_l10n::t!("暂停"), run));
                }
            }
            if c.resume {
                let run = act(RunAction::Resume, None);
                if narrow {
                    entries.push(Entry::Item { label: ::djg_l10n::t!("继续").to_owned(), icon: IconName::Play, run });
                } else {
                    inline.push(button("task-resume", ::djg_l10n::t!("继续"), run));
                }
            }
            if c.stop {
                let run = act(RunAction::Stop, None);
                if narrow {
                    // 窄窗里停止放进菜单，并写明要停的是哪一个任务
                    entries.push(Entry::Item {
                        label: ::djg_l10n::t!("停止本次：{title}"; title: kit_truncate(&title, 24)),
                        icon: IconName::Square,
                        run,
                    });
                } else {
                    inline.push(button("task-stop", ::djg_l10n::t!("停止本次"), run));
                }
            }
            if c.pause_queue {
                entries.push(Entry::Item {
                    label: ::djg_l10n::t!("暂停队列").to_owned(),
                    icon: IconName::Pause,
                    run: act(RunAction::PauseQueue, None),
                });
            }
            if c.resume_queue {
                let run = act(RunAction::ResumeQueue, None);
                if row.snapshot.is_none() && !narrow {
                    // 没有运行在跑时，继续队列就是这一行要做的事，放在外面
                    inline.push(button("task-resume-queue", ::djg_l10n::t!("继续队列"), run));
                } else {
                    entries.push(Entry::Item {
                        label: ::djg_l10n::t!("继续队列").to_owned(),
                        icon: IconName::Play,
                        run,
                    });
                }
            }
            if c.stop_clear {
                entries.push(Entry::Item {
                    label: ::djg_l10n::t!("停止并清空排队的消息…").to_owned(),
                    icon: IconName::Trash,
                    run: act(
                        RunAction::StopAndClear,
                        Some((
                            ::djg_l10n::t!("停止并清空排队的消息？").to_owned(),
                            ::djg_l10n::t!("会停止「{title}」这次运行，并把 {n} 条还没开始的消息放回它的输入框，不会丢。"; title: title.clone(), n: row.queued),
                        )),
                    ),
                });
            }
        }

        if let Some(root) = row.root.clone()
            && !in_drawer
        {
            if !entries.is_empty() {
                entries.push(Entry::Separator);
            }
            let model = model.clone();
            entries.push(Entry::Item {
                label: ::djg_l10n::t!("打开会话").to_owned(),
                icon: IconName::MessageSquare,
                run: Rc::new(move |_, cx| model.update(cx, |m, cx| m.select(Some(root.clone()), cx))),
            });
        }
        if row.scheduled
            && let Some(task_id) = row.task_id.clone()
        {
            let model = self.model.clone();
            let title = row.title.clone();
            entries.push(Entry::Item {
                label: ::djg_l10n::t!("暂停后续计划…").to_owned(),
                icon: IconName::Pause,
                run: Rc::new(move |window, cx| {
                    let (model, task_id) = (model.clone(), task_id.clone());
                    kit::confirm(
                        window,
                        cx,
                        ::djg_l10n::t!("暂停后续计划？"),
                        ::djg_l10n::t!("「{title}」不会再按计划运行，已经开始的这一次不受影响。想恢复时在「定时任务」里重新启用。"; title: title.clone()),
                        ::djg_l10n::t!("暂停"),
                        false,
                        move |window, cx| {
                            let result = model.read(cx).core.schedules.set_enabled(&task_id, false);
                            if let Err(e) = result {
                                kit::fail(window, cx, e);
                            }
                            model.update(cx, |_, cx| cx.notify());
                        },
                    );
                }),
            });
        }
        if row.missing_dir {
            let (model, workspace) = (self.model.clone(), row.workspace.clone());
            entries.push(Entry::Item {
                label: ::djg_l10n::t!("重新绑定目录…").to_owned(),
                icon: IconName::FolderSearch,
                run: Rc::new(move |_, cx| rebind(&model, &workspace, cx)),
            });
        }
        if row.run_id.is_some() || row.root.is_some() || row.task_id.is_some() {
            if !entries.is_empty() {
                entries.push(Entry::Separator);
            }
            let model = model.clone();
            let seed = crate::result_card::ResultCardSeed {
                session_id: row.root.clone().unwrap_or_default(),
                run_id: row.run_id,
                task_id: row.task_id.clone(),
                at_ms: row.when.timestamp_millis(),
                status: row_run_status(row.state),
                title: row.title.clone(),
            };
            entries.push(Entry::Item {
                label: ::djg_l10n::t!("结果卡片").to_owned(),
                icon: IconName::ClipboardList,
                run: Rc::new(move |window, cx| {
                    crate::result_card::open(model.clone(), seed.clone(), window, cx);
                }),
            });
            if matches!(row.state, RunState::Failed | RunState::Interrupted) {
                let model = self.model.clone();
                let (sid, rid, tid, at) = (
                    row.root.clone().unwrap_or_default(),
                    row.run_id,
                    row.task_id.clone(),
                    row.when.timestamp_millis(),
                );
                entries.push(Entry::Item {
                    label: ::djg_l10n::t!("重试（先看副作用）…").to_owned(),
                    icon: IconName::RotateCcw,
                    run: Rc::new(move |window, cx| {
                        crate::result_card::request_retry(model.clone(), sid.clone(), rid, tid.clone(), at, window, cx);
                    }),
                });
            }
        }

        h_flex()
            .gap_1()
            .items_center()
            .flex_shrink_0()
            .children(inline)
            .when(!entries.is_empty(), |actions| {
                actions.child(action_menu(SharedString::from(format!("task-menu-{key}")), entries))
            })
            .into_any_element()
    }

    fn row(&self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(row) = self.rows.get(ix) else { return div().into_any_element() };
        let theme = cx.theme();
        let this = cx.entity();
        let narrow = self.narrow;
        let is_work = self.model.read(cx).is_work_mode();
        let selected = self.selected.as_deref() == Some(row.key.as_str());
        let cost = row.run_id.and_then(|r| self.costs.by_run.get(&r.to_string()));
        let cost_text = match cost {
            Some(t) => estimate(t)
                .unwrap_or_else(|| if t.unpriced > 0 { ::djg_l10n::t!("未计价").to_owned() } else { "—".to_owned() }),
            None => "—".to_owned(),
        };
        let when = kit::short_rel_time(row.when);
        let sub = subline(row);
        let click = {
            let (this, row) = (this.clone(), row.clone());
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| this.update(cx, |this, cx| this.select(&row, cx))
        };
        let tags = h_flex()
            .gap_1()
            .items_center()
            .flex_shrink_0()
            .child(tag(tone(row.state), row.state.label(), cx))
            .when(row.queue_paused && row.state != RunState::QueuePaused, |t| {
                t.child(tag(Tone::Quiet, ::djg_l10n::t!("队列暂停"), cx))
            })
            .when(row.overlay == Overlay::ReadOnly, |t| t.child(tag(Tone::Quiet, ::djg_l10n::t!("只读"), cx)))
            .when(row.overlay == Overlay::Unsaved, |t| t.child(tag(Tone::Bad, ::djg_l10n::t!("未保存"), cx)))
            .when(row.missing_dir, |t| t.child(tag(Tone::Warn, ::djg_l10n::t!("目录失联"), cx)))
            .when_some(row.grade_query.clone(), |t, q| t.child(crate::verification::grade_element(q, &self.model, cx)))
            .when(row.scheduled, |t| t.child(Icon::new(IconName::Clock).size_3().text_color(theme.muted_foreground)));
        let actions = self.row_actions(row, narrow, false, cx);
        let frame = h_flex()
            .id(SharedString::from(format!("task-row-{}", row.key)))
            .w_full()
            .h_full()
            .px_3()
            .py_2()
            .gap_3()
            .rounded(px(10.))
            .border_1()
            .border_color(if selected { theme.primary } else { theme.border })
            .bg(if selected { theme.primary.opacity(0.05) } else { theme.background })
            .cursor_pointer()
            .hover(|style| style.bg(theme.muted.opacity(0.4)))
            .on_click(click);

        let body = if narrow {
            frame
                .items_start()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .text_color(theme.muted_foreground)
                                        .truncate()
                                        .child(row.project.clone()),
                                )
                                .child(tags),
                        )
                        .child(div().text_sm().font_medium().truncate().child(row.title.clone()))
                        .child(
                            note(
                                if is_work {
                                    format!("{sub} · {when}")
                                } else {
                                    format!("{sub} · {cost_text} · {when}")
                                },
                                cx,
                            )
                            .truncate(),
                        ),
                )
                .child(actions)
                .into_any_element()
        } else {
            frame
                .items_center()
                .child(
                    div()
                        .id(SharedString::from(format!("task-project-{}", row.key)))
                        .w(px(150.))
                        .flex_shrink_0()
                        .text_sm()
                        .font_medium()
                        .truncate()
                        .tooltip({
                            let path = kit::tilde(&row.workspace);
                            move |window, cx| gpui_kit::component::tooltip::Tooltip::new(path.clone()).build(window, cx)
                        })
                        .child(row.project.clone()),
                )
                .child(div().w(px(215.)).flex_shrink_0().child(tags))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().text_sm().truncate().child(row.title.clone()))
                        .child(note(sub, cx).truncate()),
                )
                .when(!is_work, |frame| {
                    frame.child(div().w(px(110.)).flex_shrink_0().text_right().text_sm().child(cost_text))
                })
                .child(div().w(px(64.)).flex_shrink_0().text_right().child(note(when, cx)))
                .child(actions)
                .into_any_element()
        };
        div().w_full().h(px(if narrow { ROW_NARROW } else { ROW_WIDE })).pb(px(8.)).child(body).into_any_element()
    }

    fn empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.clone();
        let theme = cx.theme();
        if self.total_rows == 0 {
            v_flex()
                .p_8()
                .gap_3()
                .items_center()
                .child(Icon::new(IconName::ListChecks).size_8().text_color(theme.muted_foreground))
                .child(div().text_base().font_medium().child(::djg_l10n::t!("还没有任务")))
                .child(hint(
                    ::djg_l10n::t!("在对话里布置一件事，或在「定时任务」里安排一次检查，它们都会出现在这里。"),
                    cx,
                ))
                .child(
                    Button::new("task-empty-new")
                        .primary()
                        .label(::djg_l10n::t!("新建对话"))
                        .on_click(move |_, _, cx| model.update(cx, |m, cx| m.new_chat(cx))),
                )
                .into_any_element()
        } else {
            v_flex()
                .p_8()
                .gap_2()
                .items_center()
                .child(hint(::djg_l10n::t!("没有符合筛选条件的任务。"), cx))
                .when(self.filters.narrowed(), |b| {
                    let this = cx.entity();
                    b.child(
                        Button::new("task-empty-clear").small().outline().label(::djg_l10n::t!("清除筛选")).on_click(
                            move |_, _, cx| {
                                this.update(cx, |this, cx| {
                                    let range = this.filters.range;
                                    this.filters = Filters { range, ..Filters::default() };
                                    this.costs_stale = true;
                                    cx.notify();
                                })
                            },
                        ),
                    )
                })
                .into_any_element()
        }
    }

    // ---- 结果抽屉 ----

    fn drawer(&mut self, row: &Row, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let model = self.model.clone();
        let close = {
            let this = this.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                this.update(cx, |this, cx| {
                    this.selected = None;
                    cx.notify();
                })
            }
        };
        let digest = self.digest.as_ref().filter(|d| Some(&d.root) == row.root.as_ref() && Some(d.run) == row.run_id);
        let cost = row.run_id.and_then(|r| self.costs.by_run.get(&r.to_string()));

        let monitor_btn = row.root.as_ref().map(|root_id| {
            let model = model.clone();
            let pin = crate::harness_monitor::MonitorPin { root_session_id: root_id.clone(), run_id: row.run_id };
            Button::new("task-drawer-monitor")
                .xsmall()
                .outline()
                .icon(IconName::Activity)
                .label(::djg_l10n::t!("运行监控"))
                .on_click(move |_, _, cx| {
                    let pin = pin.clone();
                    model.update(cx, |m, cx| m.open_harness_monitor(Some(pin), cx));
                })
        });

        let rc_seed = crate::result_card::ResultCardSeed {
            session_id: row.root.clone().unwrap_or_default(),
            run_id: row.run_id,
            task_id: row.task_id.clone(),
            at_ms: row.when.timestamp_millis(),
            status: row_run_status(row.state),
            title: row.title.clone(),
        };
        let result_card_btn = (row.run_id.is_some() || row.root.is_some()).then(|| {
            let model = model.clone();
            Button::new("task-drawer-result-card")
                .xsmall()
                .outline()
                .icon(IconName::ClipboardList)
                .label(::djg_l10n::t!("结果卡片"))
                .on_click(move |_, window, cx| {
                    crate::result_card::open(model.clone(), rc_seed.clone(), window, cx);
                })
        });

        let head = h_flex()
            .gap_2()
            .items_start()
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(tag(tone(row.state), row.state.label(), cx))
                            .when_some(row.grade_query.clone(), |h, q| {
                                h.child(crate::verification::grade_element(q, &model, cx))
                            })
                            .child(note(
                                if row.scheduled { ::djg_l10n::t!("定时") } else { ::djg_l10n::t!("手动") },
                                cx,
                            )),
                    )
                    .child(div().text_base().font_semibold().child(row.title.clone()))
                    .child(note(project_line(&row.project, &row.workspace), cx)),
            )
            .child(h_flex().gap_1p5().items_center().children(result_card_btn).children(monitor_btn))
            .child(kit::icon_button("task-drawer-close", IconName::X, ::djg_l10n::t!("关闭"), close));

        // 这一次运行现在允许的控制（暂停、继续、停止……）：窄窗里抽屉盖住了列表，不然得先关掉抽屉才能停
        let c = controls(row);
        let actions = (c.pause || c.resume || c.stop || c.pause_queue || c.resume_queue || c.stop_clear)
            .then(|| self.row_actions(row, false, true, cx));

        let mut body = v_flex().gap_3().p_4();

        if row.overlay == Overlay::ReadOnly {
            body = body.child(hint(::djg_l10n::t!("这次运行属于别的窗口或命令行，这里只能查看，不能操作。"), cx));
        }
        if row.overlay == Overlay::Unsaved {
            body = body.child(hint(::djg_l10n::t!("这个会话没能存盘，暂不开放新的写操作；仍可以停止本次运行。"), cx));
        }
        if row.state.needs_you() && row.root.is_some() {
            body = body
                .child(self.pending.clone())
                .child(note(::djg_l10n::t!("每一项都要单独确认，这里不提供跨项目的一键放行。"), cx));
        }
        if row.state == RunState::Pausing {
            body = body.child(hint(
                ::djg_l10n::t!(
                    "已发出的请求或正在执行的命令会自然结束，随后在下一步之前暂停；运行中的外部进程不会被冻结。"
                ),
                cx,
            ));
        }
        if matches!(row.state, RunState::Failed | RunState::Interrupted | RunState::Unverified | RunState::Skipped) {
            let reason = match row.state {
                RunState::Unverified => ::djg_l10n::t!(
                    "只有开始记录，重启后无法确认它的结局。证据都保留着，先打开会话核对，再决定要不要重新做。"
                )
                .to_owned(),
                _ => {
                    let kind =
                        row.failure.or_else(|| digest.and_then(|d| d.result.as_ref().ok()).and_then(|d| d.failure));
                    let mut text = kind.map_or_else(String::new, |k| format!("{}\n{}", k.label(), advice(k)));
                    if !row.message.is_empty() {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str(&row.message);
                    }
                    text
                }
            };
            if !reason.is_empty() {
                body = body.child(
                    v_flex()
                        .gap_1()
                        .p_3()
                        .rounded(px(10.))
                        .bg(theme.muted.opacity(0.5))
                        .child(div().text_sm().font_semibold().child(::djg_l10n::t!("原因")))
                        .child(div().text_sm().child(reason)),
                );
            }
        }

        // 结果：只有会话在的时候才有
        match (&row.root, digest) {
            (None, _) => {
                body =
                    body.child(hint(::djg_l10n::t!("这次没有开出会话，所以没有过程可看，也不会有「打开」入口。"), cx));
            }
            (Some(_), None) => {
                body = body.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Spinner::new().xsmall())
                        .child(note(::djg_l10n::t!("正在读取这次运行的记录…"), cx)),
                );
            }
            (Some(root), Some(state)) => match &state.result {
                Err(e) => {
                    body = body.child(hint(::djg_l10n::t!("找不到这次运行的记录：{e}"; e: e), cx));
                }
                Ok(digest) => body = self.result_sections(body, root, digest, cost, row.state.is_open(), &*cx),
            },
        }

        // 后台作业
        if let Some(run) = row.run_id {
            let harness = model.read(cx).core.harness.clone();
            let jobs = harness.jobs().list_run(run);
            if !jobs.is_empty() {
                body = body.child(self.section(::djg_l10n::t!("后台作业"), cx)).children(jobs.into_iter().map(|job| {
                    let harness = harness.clone();
                    let id = job.id.clone();
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().flex_1().min_w_0().truncate().text_sm().child(job.label.clone()))
                        .child(note(job.status.label(), cx))
                        .when(job.status.is_running() && row.overlay != Overlay::ReadOnly, |line| {
                            line.child(
                                Button::new(SharedString::from(format!("task-job-{id}")))
                                    .small()
                                    .outline()
                                    .label(::djg_l10n::t!("停止"))
                                    .on_click(move |_, _, _| {
                                        harness.jobs().kill(&id);
                                    }),
                            )
                        })
                }));
            }
        }

        let footer = h_flex().gap_2().p_3().border_t_1().border_color(theme.border).child(div().flex_1()).when_some(
            row.root.clone(),
            |f, root| {
                let (m1, root1) = (model.clone(), root.clone());
                let last = digest.and_then(|d| d.result.as_ref().ok()).map(|d| d.reply_seq.unwrap_or(d.last_seq));
                f.when_some(last, move |f, seq| {
                    let (m, root) = (m1.clone(), root1.clone());
                    f.child(
                        Button::new("task-jump-result")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("定位到结果"))
                            .on_click(move |_, _, cx| m.update(cx, |m, cx| m.open_at(root.clone(), seq, cx))),
                    )
                })
                .child(
                    Button::new("task-open-session").small().primary().label(::djg_l10n::t!("打开会话")).on_click({
                        let model = model.clone();
                        move |_, _, cx| model.update(cx, |m, cx| m.select(Some(root.clone()), cx))
                    }),
                )
            },
        );

        v_flex()
            .id("task-drawer")
            .h_full()
            .min_h_0()
            .w(px(if self.inline_drawer { DRAWER_W } else { 0. }))
            .when(!self.inline_drawer, |d| d.w_full())
            .flex_shrink_0()
            .border_l_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(div().p_4().pb_0().child(head))
            .children(actions.map(|actions| div().px_4().pt_2().child(actions)))
            .child(div().id("task-drawer-scroll").flex_1().min_h_0().overflow_y_scrollbar().child(body))
            .child(footer)
            .into_any_element()
    }

    fn section(&self, title: &'static str, cx: &App) -> Div {
        div().pt_1().text_xs().font_semibold().text_color(cx.theme().muted_foreground).child(title)
    }

    fn result_sections(
        &self,
        mut body: Div,
        root: &str,
        d: &RunDigest,
        cost: Option<&Totals>,
        open: bool,
        cx: &App,
    ) -> Div {
        let theme = cx.theme();
        let model = self.model.clone();
        let locate = |id: String, seq: u64| {
            let (model, root) = (model.clone(), root.to_owned());
            kit::icon_button(
                SharedString::from(format!("locate-{id}")),
                IconName::Crosshair,
                ::djg_l10n::t!("在会话里定位"),
                move |_, _, cx| model.update(cx, |m, cx| m.open_at(root.clone(), seq, cx)),
            )
        };

        if !d.reply.is_empty() {
            let text: String = d.reply.chars().take(900).collect();
            let more = d.reply.chars().count() > 900;
            body = body
                .child(self.section(::djg_l10n::t!("最后回复"), cx))
                .child(div().text_sm().child(if more { format!("{text}…") } else { text }))
                .child(note(
                    ::djg_l10n::t!("这是模型自己的说法，只是一条证据；下面的命令和文件改动才是实际发生的事。"),
                    cx,
                ));
        }
        if !d.commands.is_empty() {
            body = body.child(self.section(::djg_l10n::t!("执行的命令"), cx)).children(
                d.commands.iter().enumerate().map(|(i, c)| {
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Icon::new(if c.failed { IconName::CircleX } else { IconName::CircleCheck })
                                .size_4()
                                .text_color(if c.failed { theme.danger } else { theme.success }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(theme.mono_font_family.clone())
                                .text_xs()
                                .child(c.command.clone()),
                        )
                        .child(note(
                            match c.exit_code {
                                Some(code) => format!("exit {code} · {}", kit::duration_ms(c.duration_ms)),
                                None => kit::duration_ms(c.duration_ms),
                            },
                            cx,
                        ))
                        .child(locate(format!("cmd-{i}"), c.seq))
                }),
            );
        }
        if !d.files.is_empty() {
            body = body.child(self.section(::djg_l10n::t!("文件改动"), cx)).children(d.files.iter().enumerate().map(
                |(i, f)| {
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(theme.mono_font_family.clone())
                                .text_xs()
                                .child(f.path.clone()),
                        )
                        .child(note(format!("+{} −{}", f.added, f.removed), cx))
                        .child(locate(format!("file-{i}"), f.seq))
                },
            ));
        }
        if !d.subtasks.is_empty() {
            body = body.child(self.section(::djg_l10n::t!("子任务"), cx)).children(d.subtasks.iter().enumerate().map(
                |(i, s)| {
                    let (model, child) = (model.clone(), s.session_id.clone());
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Icon::new(if s.failed { IconName::CircleX } else { IconName::CircleCheck })
                                .size_4()
                                .text_color(if s.failed { theme.danger } else { theme.success }),
                        )
                        .child(div().flex_1().min_w_0().truncate().text_sm().child(s.title.clone()))
                        .child(
                            Button::new(SharedString::from(format!("task-sub-{i}")))
                                .small()
                                .ghost()
                                .label(::djg_l10n::t!("打开"))
                                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.select(Some(child.clone()), cx))),
                        )
                },
            ));
        }
        // 还在跑、或者等着审批的运行，没有结果的调用只是还没做完，不是「状态不明」
        if !open && !d.unknown.is_empty() {
            body = body
                .child(self.section(::djg_l10n::t!("状态不明的调用"), cx))
                .child(note(
                    ::djg_l10n::t!("下面这些调用发出去了，但没有记录到结果：不能当作成功，也不能当作没发生。"),
                    cx,
                ))
                .children(d.unknown.iter().enumerate().map(|(i, u)| {
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Icon::new(IconName::TriangleAlert).size_4().text_color(theme.warning))
                        .child(
                            div().flex_1().min_w_0().truncate().text_sm().child(format!("{} · {}", u.tool, u.summary)),
                        )
                        .child(locate(format!("unknown-{i}"), u.seq))
                }));
        }

        if self.model.read(cx).is_work_mode() {
            return body;
        }

        let mut facts = vec![::djg_l10n::t!("{n} 步"; n: d.steps)];
        if d.usage.input_tokens + d.usage.output_tokens > 0 {
            facts.push(::djg_l10n::t!("输入 {i} · 输出 {o}"; i: kit::tokens(d.usage.input_tokens), o: kit::tokens(d.usage.output_tokens)));
        }
        if d.denied > 0 {
            facts.push(::djg_l10n::t!("拒绝了 {n} 次"; n: d.denied));
        }
        if d.failed_commands() > 0 {
            facts.push(::djg_l10n::t!("{n} 条命令失败"; n: d.failed_commands()));
        }
        body.child(self.section(::djg_l10n::t!("用量与费用"), cx)).child(note(facts.join(" · "), cx)).child(note(
            match cost.and_then(estimate) {
                Some(text) => ::djg_l10n::t!("按本机单价估算：{cost}，不等于服务商账单"; cost: text),
                None => ::djg_l10n::t!("没有这次运行的费用记录（未配置单价，或还没有请求）").to_owned(),
            },
            cx,
        ))
    }
}

/// 太长的名字截成固定的字数。
fn kit_truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}…")
}

/// 目录丢了：让用户指个新位置，项目身份、历史和费用都沿用。
fn rebind(model: &Entity<Model>, workspace: &Path, cx: &mut App) {
    let (model, old) = (model.clone(), workspace.to_path_buf());
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(::djg_l10n::t!("选择新的项目文件夹").into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(paths))) = picked.await
            && let Some(new) = paths.into_iter().next()
        {
            model.update(cx, |m, cx| {
                let wb = m.core.workbench.clone();
                let notice = match wb.project_for(&old).and_then(|id| wb.rebind_project(&id, &new)) {
                    Ok(()) => ::djg_l10n::t!("已重新绑定到 {path}"; path: kit::tilde(&new)),
                    Err(e) => e,
                };
                cx.emit(ModelEvent::Notice(notice));
                cx.notify();
            });
        }
    })
    .detach();
}

impl Render for TaskCenter {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_work = self.model.read(cx).is_work_mode();
        let background = cx.theme().background;
        let width = crate::shell::chat_width(window, self.model.read(cx));
        self.narrow = narrow(width);
        self.inline_drawer = drawer_inline(width);
        self.rebuild(cx);
        if self.costs_stale && !self.costs_loading {
            self.load_costs(cx);
        }
        let selected = self.selected.as_ref().and_then(|key| self.rows.iter().find(|r| &r.key == key)).cloned();
        if let Some(row) = &selected
            && let (Some(root), Some(run)) = (&row.root, row.run_id)
        {
            let fresh = self.digest.as_ref().is_some_and(|d| {
                &d.root == root
                    && d.run == run
                    && digest_is_fresh(row.state.is_open(), d.was_open, d.loaded_at.elapsed())
            });
            if !fresh {
                self.load_digest(root.clone(), run, row.state.is_open(), cx);
            }
        }
        let list: AnyElement = if self.rows.is_empty() {
            self.empty(cx)
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .px_4()
                .pt_2()
                .child(
                    uniform_list(
                        "task-rows",
                        self.rows.len(),
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                            range.filter(|ix| *ix < this.rows.len()).map(|ix| this.row(ix, cx)).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .size_full(),
                )
                .vertical_scrollbar(&self.scroll)
                .into_any_element()
        };
        let drawer = selected.map(|row| self.drawer(&row, cx));
        let show_list = self.inline_drawer || drawer.is_none();

        // h_flex 把子项按内容高度居中：列表这一列要写 h_full，列表才有可滚动的高度，不然是 0 高、整片空白
        v_flex()
            .size_full()
            .min_h_0()
            .bg(background)
            .child(self.header(cx))
            .when(!is_work && self.stats_open, |this| this.child(self.stats_panel(cx)))
            .child(self.filter_bar(cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .when(show_list, |body| body.child(v_flex().h_full().flex_1().min_w_0().min_h_0().child(list)))
                    .children(drawer),
            )
    }
}

impl TaskCenter {
    /// 我的工作台统计看板：核心指标卡片、多维度变化趋势图、以及模型用量分布。
    fn stats_panel(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let a = &self.analytics;
        if let Some(error) = &a.error {
            return div()
                .px_4()
                .py_2p5()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(0.14))
                .child(hint(::djg_l10n::t!("统计数据暂不可用：{e}"; e: error), cx))
                .into_any_element();
        }
        if !a.loaded {
            return h_flex()
                .px_4()
                .py_3()
                .gap_2()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(0.14))
                .child(Spinner::new().xsmall().color(theme.primary))
                .child(note(::djg_l10n::t!("正在汇总工作台统计…"), cx))
                .into_any_element();
        }

        let cur = &a.current;
        let prev = a.previous.as_ref();
        let today = &a.today;
        let yesterday = &a.yesterday;

        // 1. LLM 调用次数
        let calls_delta = prev.and_then(|p| delta_badge(f64::from(cur.requests), f64::from(p.requests), false, cx));
        let calls_sub = if cur.released > 0 {
            ::djg_l10n::t!("已完成 {s} · 未计 {r}"; s: cur.settled, r: cur.released)
        } else {
            ::djg_l10n::t!("已完成 {s} 次"; s: cur.settled)
        };

        // 2. 总 Token 用量
        let tokens_delta =
            prev.and_then(|p| delta_badge(cur.total_tokens() as f64, p.total_tokens() as f64, false, cx));
        let mut tokens_sub = format!("↑{} ↓{}", kit::tokens(cur.input_tokens), kit::tokens(cur.output_tokens));
        if let Some(hit) = cur.cache_hit_ratio() {
            tokens_sub.push_str(&::djg_l10n::t!(" · 缓存 {p}%"; p: format!("{:.0}", hit * 100.)));
        }

        // 3. 今日用量（始终展示今天，并与昨日对比）
        let today_delta = delta_badge(today.total_tokens() as f64, yesterday.total_tokens() as f64, false, cx);
        let today_sub = if today.total_duration_ms > 0 {
            ::djg_l10n::t!("{n} 次调用 · 耗时 {d}"; n: today.requests, d: kit::duration_ms(today.total_duration_ms))
        } else {
            ::djg_l10n::t!("{n} 次调用"; n: today.requests)
        };

        // 4. 总耗时与平均耗时
        let dur_delta = prev.and_then(|p| {
            let (Some(c_avg), Some(p_avg)) = (cur.avg_duration_ms(), p.avg_duration_ms()) else { return None };
            delta_badge(c_avg as f64, p_avg as f64, true, cx)
        });
        let dur_val =
            if cur.total_duration_ms > 0 { kit::duration_ms(cur.total_duration_ms) } else { "—".to_owned() };
        let dur_sub = match cur.avg_duration_ms() {
            Some(ms) => ::djg_l10n::t!("单次平均 {d}"; d: kit::duration_ms(ms)),
            None => ::djg_l10n::t!("暂无耗时样本").to_owned(),
        };

        // 5. 首 Token 耗时（TTFT）
        let ttft_delta = prev.and_then(|p| {
            let (Some(c_t), Some(p_t)) = (cur.avg_ttft_ms(), p.avg_ttft_ms()) else { return None };
            delta_badge(c_t as f64, p_t as f64, true, cx)
        });
        let ttft_val = cur.avg_ttft_ms().map(kit::duration_ms).unwrap_or_else(|| "—".to_owned());
        let ttft_sub = match cur.p95_ttft_ms {
            Some(ms) => ::djg_l10n::t!("P95 {d}"; d: kit::duration_ms(ms)),
            None => ::djg_l10n::t!("新请求自动采集").to_owned(),
        };

        // 6. 延迟与生成速度
        let speed_val = match cur.avg_tps() {
            Some(tps) if tps >= 100. => format!("{tps:.0} t/s"),
            Some(tps) => format!("{tps:.1} t/s"),
            None => cur.avg_duration_ms().map(kit::duration_ms).unwrap_or_else(|| "—".to_owned()),
        };
        let speed_title =
            if cur.avg_tps().is_some() { ::djg_l10n::t!("生成速度") } else { ::djg_l10n::t!("平均延迟") };
        let speed_sub = match cur.p95_duration_ms {
            Some(ms) => ::djg_l10n::t!("P95 延迟 {d}"; d: kit::duration_ms(ms)),
            None => ::djg_l10n::t!("暂无延迟样本").to_owned(),
        };

        let cards = h_flex()
            .gap_2p5()
            .flex_wrap()
            .child(metric_card(
                ::djg_l10n::t!("LLM 调用"),
                ::djg_l10n::t!("{n} 次"; n: cur.requests),
                calls_delta,
                calls_sub,
                cx,
            ))
            .child(metric_card(
                ::djg_l10n::t!("总 Token"),
                kit::tokens(cur.total_tokens()),
                tokens_delta,
                tokens_sub,
                cx,
            ))
            .child(metric_card(
                ::djg_l10n::t!("今日用量"),
                kit::tokens(today.total_tokens()),
                today_delta,
                today_sub,
                cx,
            ))
            .child(metric_card(::djg_l10n::t!("累计耗时"), dur_val, dur_delta, dur_sub, cx))
            .child(metric_card(::djg_l10n::t!("首 Token 耗时"), ttft_val, ttft_delta, ttft_sub, cx))
            .child(metric_card(speed_title, speed_val, None, speed_sub, cx));

        let trend_card = self.trend_card(cx);
        let model_card = self.model_card(cx);
        let lower: AnyElement = if self.narrow {
            v_flex().gap_2p5().child(trend_card).child(model_card).into_any_element()
        } else {
            h_flex()
                .gap_2p5()
                .items_stretch()
                .child(div().flex_1().min_w_0().child(trend_card))
                .child(div().w(px(360.)).flex_shrink_0().child(model_card))
                .into_any_element()
        };

        v_flex()
            .gap_2p5()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(if theme.is_dark() { 0.16 } else { 0.22 }))
            .child(cards)
            .child(lower)
            .into_any_element()
    }

    /// 趋势面积图卡片：可切换 Token / 调用次数 / 平均耗时 / 首 Token 耗时。
    fn trend_card(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let metric_labels =
            [::djg_l10n::t!("Token"), ::djg_l10n::t!("调用"), ::djg_l10n::t!("耗时"), ::djg_l10n::t!("首 Token")];
        let granularity =
            if self.analytics.range == 0 { ::djg_l10n::t!("按小时") } else { ::djg_l10n::t!("按天") };
        let now = Local::now();
        let points = build_trend_series(&self.analytics.trend, self.analytics.range, now, self.trend_metric);
        let has_nonzero = points.iter().any(|p| p.y > 0.);
        let chart_body: AnyElement = if points.len() < 2 || !has_nonzero {
            div()
                .w_full()
                .h(px(116.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(6.))
                .bg(theme.muted.opacity(0.35))
                .child(hint(::djg_l10n::t!("当前范围内暂无趋势数据"), cx))
                .into_any_element()
        } else {
            let max_y = points.iter().map(|p| p.y).fold(0., f64::max);
            let top = nice_ceil(max_y * 1.12);
            let non_zero_vals: Vec<f64> = points.iter().filter(|p| p.y > 0.).map(|p| p.y).collect();
            let avg_line =
                (!non_zero_vals.is_empty()).then(|| non_zero_vals.iter().sum::<f64>() / non_zero_vals.len() as f64);
            let every = (points.len() / 6).max(1);
            type AxisFmt = fn(f64) -> String;
            let (name, axis_fmt, tip_fmt): (&'static str, AxisFmt, AxisFmt) = match self.trend_metric {
                0 => (::djg_l10n::t!("Token 用量"), axis_tokens, |v| kit::tokens(v.round().max(0.) as u64)),
                1 => (
                    ::djg_l10n::t!("调用次数"),
                    |v| format!("{:.0}", v),
                    |v| ::djg_l10n::t!("{n} 次"; n: v.round().max(0.) as u64),
                ),
                2 => (::djg_l10n::t!("平均耗时"), axis_ms, |v| kit::duration_ms(v.round().max(0.) as u64)),
                _ => (::djg_l10n::t!("首 Token 耗时"), axis_ms, |v| kit::duration_ms(v.round().max(0.) as u64)),
            };
            let color = theme.primary;
            let mut chart = AreaChart::new(points)
                .id(("workbench-trend", self.trend_metric))
                .x(|p: &ChartPoint| p.x.clone())
                .y(|p: &ChartPoint| p.y)
                .stroke(color)
                .fill(color.opacity(0.16))
                .name(name)
                .linear()
                .tick_margin(every)
                .y_axis(true)
                .y_tick_count(3)
                .y_padding(0., 0.)
                .y_domain(0., top)
                .y_tick_format(axis_fmt)
                .tooltip_title(|p| p.title.clone())
                .tooltip_value(move |_, _, v| tip_fmt(v).into());
            if let Some(avg) = avg_line {
                chart = chart.reference_line(avg);
            }
            div().w_full().h(px(116.)).child(chart).into_any_element()
        };

        v_flex()
            .gap_2()
            .p_3()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(div().text_xs().font_semibold().child(::djg_l10n::t!("变化趋势")))
                    .child(tag(Tone::Quiet, granularity, cx))
                    .child(div().flex_1())
                    .child(
                        Segmented::new("workbench-trend-metric", metric_labels, self.trend_metric).compact().on_select(
                            move |ix, _, cx| {
                                let ix = *ix;
                                this.update(cx, |this, cx| {
                                    this.trend_metric = ix;
                                    cx.notify();
                                });
                            },
                        ),
                    ),
            )
            .child(chart_body)
            .into_any_element()
    }

    /// 模型分布排行卡片（Top 4）。
    fn model_card(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let models = &self.analytics.by_model;
        let total_tokens = self.analytics.current.total_tokens().max(1);
        let body: AnyElement = if models.is_empty() {
            div()
                .flex_1()
                .min_h(px(116.))
                .flex()
                .items_center()
                .justify_center()
                .child(hint(::djg_l10n::t!("暂无模型调用记录"), cx))
                .into_any_element()
        } else {
            v_flex()
                .gap_2p5()
                .children(models.iter().enumerate().map(|(ix, m)| {
                    let share = (m.total_tokens() as f32 / total_tokens as f32).clamp(0.03, 1.);
                    let percent = (m.total_tokens() as f64 * 100.0 / total_tokens as f64).round() as u64;
                    let full_name: SharedString = format!("{}/{}", m.provider_id, m.model_id).into();
                    let (rank_bg, rank_fg) = if ix == 0 {
                        (theme.primary.opacity(0.16), theme.primary)
                    } else {
                        (theme.muted.opacity(0.45), theme.muted_foreground)
                    };
                    let mut stats = vec![
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(Icon::new(IconName::Zap).size_3p5())
                            .child(::djg_l10n::t!("{n} 次"; n: m.requests))
                            .into_any_element(),
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(Icon::new(IconName::Coins).size_3p5())
                            .child(kit::tokens(m.total_tokens()))
                            .into_any_element(),
                    ];
                    if let Some(ttft) = m.avg_ttft_ms() {
                        stats.push(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(Icon::new(IconName::Clock).size_3p5())
                                .child(format!("{} {}", ::djg_l10n::t!("首 Token"), kit::duration_ms(ttft)))
                                .into_any_element(),
                        );
                    } else if let Some(dur) = m.avg_duration_ms() {
                        stats.push(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(Icon::new(IconName::Clock).size_3p5())
                                .child(format!("{} {}", ::djg_l10n::t!("耗时"), kit::duration_ms(dur)))
                                .into_any_element(),
                        );
                    }

                    h_flex()
                        .w_full()
                        .items_start()
                        .gap_2()
                        .child(
                            div()
                                .w(px(22.))
                                .h(px(22.))
                                .flex_shrink_0()
                                .rounded(px(6.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .font_semibold()
                                .bg(rank_bg)
                                .text_color(rank_fg)
                                .child((ix + 1).to_string()),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .w_full()
                                        .items_start()
                                        .gap_1p5()
                                        .child(
                                            div()
                                                .mt(px(2.))
                                                .flex_shrink_0()
                                                .child(Icon::new(IconName::Bot).size_3p5().text_color(theme.primary)),
                                        )
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "model-name-{}-{}",
                                                    m.provider_id, m.model_id
                                                )))
                                                .flex_1()
                                                .min_w_0()
                                                .text_xs()
                                                .font_medium()
                                                .tooltip(move |window, cx| {
                                                    gpui_kit::component::tooltip::Tooltip::new(full_name.clone())
                                                        .build(window, cx)
                                                })
                                                .child(m.model_id.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .text_xs()
                                                .text_color(theme.muted_foreground)
                                                .child(format!("{percent}%")),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .w_full()
                                        .flex_wrap()
                                        .gap_2()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .children(stats),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(4.))
                                        .rounded_full()
                                        .bg(theme.muted)
                                        .overflow_hidden()
                                        .child(div().h_full().w(relative(share)).bg(theme.primary.opacity(0.75))),
                                ),
                        )
                }))
                .into_any_element()
        };

        v_flex()
            .h_full()
            .gap_2()
            .p_3()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(Icon::new(IconName::Layers).size_3p5().text_color(theme.muted_foreground))
                    .child(div().text_xs().font_semibold().child(::djg_l10n::t!("模型分布"))),
            )
            .child(body)
            .into_any_element()
    }
}

/// 一张核心指标卡。
fn metric_card(title: &'static str, value: String, delta: Option<AnyElement>, sub: String, cx: &App) -> AnyElement {
    let theme = cx.theme();
    v_flex()
        .flex_1()
        .min_w(px(150.))
        .gap_1()
        .px_3()
        .py_2p5()
        .rounded(px(8.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(div().text_xs().text_color(theme.muted_foreground).child(title))
        .child(
            h_flex()
                .gap_1p5()
                .items_center()
                .min_h(px(30.))
                .child(div().text_lg().font_semibold().text_color(theme.foreground).child(value))
                .children(delta),
        )
        .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(sub))
        .into_any_element()
}

/// 环比变化徽章：`lower_is_better` 为 true 时下降标绿、上升标橙（用于耗时/延迟/TTFT）。
fn delta_badge(current: f64, previous: f64, lower_is_better: bool, cx: &App) -> Option<AnyElement> {
    if previous <= 0. {
        return (current > 0.).then(|| tag(Tone::Info, ::djg_l10n::t!("新增"), cx).into_any_element());
    }
    let pct = ((current - previous) / previous) * 100.;
    if pct.abs() < 0.5 {
        return Some(tag(Tone::Quiet, ::djg_l10n::t!("持平"), cx).into_any_element());
    }
    let up = pct > 0.;
    let tone = if lower_is_better { if up { Tone::Warn } else { Tone::Good } } else { Tone::Quiet };
    let arrow = if up { "↑" } else { "↓" };
    let text = format!("{arrow}{:.0}%", pct.abs().min(999.));
    Some(tag(tone, text, cx).into_any_element())
}

#[derive(Clone)]
struct ChartPoint {
    x: SharedString,
    title: SharedString,
    y: f64,
}

fn trend_value(p: &TrendPoint, metric: usize) -> f64 {
    match metric {
        0 => p.total_tokens() as f64,
        1 => f64::from(p.requests),
        2 => p.avg_duration_ms().unwrap_or(0) as f64,
        _ => p.avg_ttft_ms().unwrap_or(0) as f64,
    }
}

/// 按时间范围把稀疏的趋势桶补齐成连续序列（今天按小时，其余按天），便于绘制平滑曲线。
fn build_trend_series(raw: &[TrendPoint], range: usize, now: DateTime<Local>, metric: usize) -> Vec<ChartPoint> {
    let map: HashMap<&str, &TrendPoint> = raw.iter().map(|p| (p.bucket.as_str(), p)).collect();
    let today = now.date_naive();
    if range == 0 {
        let max_hour = now.hour().max(1);
        let prefix = today.format("%Y-%m-%d").to_string();
        return (0..=max_hour)
            .map(|h| {
                let key = format!("{prefix} {h:02}");
                let y = map.get(key.as_str()).map_or(0., |p| trend_value(p, metric));
                let x = format!("{h:02}:00");
                let title = ::djg_l10n::t!("今天 {t}"; t: &x);
                ChartPoint { x: x.into(), title: title.into(), y }
            })
            .collect();
    }

    let start = match range {
        1 => today - TimeDelta::days(6),
        2 => NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today),
        _ => {
            let earliest = raw
                .first()
                .and_then(|p| NaiveDate::parse_from_str(&p.bucket, "%Y-%m-%d").ok())
                .unwrap_or(today - TimeDelta::days(6));
            earliest.max(today - TimeDelta::days(29))
        }
    };
    let mut out = Vec::new();
    let mut day = start;
    while day <= today {
        let key = day.format("%Y-%m-%d").to_string();
        let y = map.get(key.as_str()).map_or(0., |p| trend_value(p, metric));
        let x = day.format("%m-%d").to_string();
        out.push(ChartPoint { x: x.into(), title: key.into(), y });
        day += TimeDelta::days(1);
    }
    out
}

fn axis_tokens(v: f64) -> String {
    kit::tokens(v.round().max(0.) as u64)
}

fn axis_ms(v: f64) -> String {
    kit::duration_ms(v.round().max(0.) as u64)
}

fn nice_ceil(max: f64) -> f64 {
    if max <= 0. {
        return 1.;
    }
    let pow = 10f64.powf(max.log10().floor());
    [1., 2., 2.5, 5., 10.].iter().map(|m| m * pow).find(|n| *n >= max).unwrap_or(10. * pow)
}

#[cfg(test)]
mod tests {
    // 不能 `use super::*`：它会把 gpui 的 `test` 属性带进来，盖掉标准库的 `#[test]`
    use std::path::PathBuf;

    use chrono::{NaiveDate, TimeDelta, Utc};
    use djg_core::runstate::{Overlay, RunState};
    use djg_core::{AgentStatus, FailureKind, RunControl, RunSnapshot};
    use uuid::Uuid;

    use super::{
        Controls, Filters, OriginFilter, Row, StatusFilter, controls, digest_is_fresh, drawer_inline, in_scope, narrow,
        order, project_line, range_start, session_grade_query, stats, status_matches, subline, workspace_labels,
    };

    #[test]
    fn 任务中心分级查询只绑定目标轮运行号且缺证据不给已通过() {
        use djg_core::VerificationGrade;
        use djg_core::evidence::{RunEvidence, VerificationReport};
        use djg_core::schedule::RunStatus;
        use djg_core::session::LatestRun;

        let (_rig, core) = crate::testkit::boot(&[]);
        let harness = &core.harness;
        let sid = format!("sess-{}", djg_core::new_id());
        let r1 = Uuid::now_v7();
        let r2 = Uuid::now_v7();
        let base = chrono::Utc::now().timestamp_millis() - 86_400_000;
        harness
            .save_run_evidence(&RunEvidence {
                session_id: sid.clone(),
                run_id: r1,
                status: RunStatus::Done,
                verification: Some(VerificationReport::passed("ok", Vec::new())),
                started_at_ms: base,
                finished_at_ms: base + 5_000,
                ..Default::default()
            })
            .unwrap();

        // 第一轮：任务中心行查询得到 Passed
        let latest1 = LatestRun {
            id: r1,
            started_at: chrono::Utc::now() - TimeDelta::days(1),
            finished_at: Some(chrono::Utc::now() - TimeDelta::days(1)),
            status: Some(RunStatus::Done),
            message: String::new(),
            failure: None,
        };
        let q1 = session_grade_query(&sid, Some(&latest1));
        assert_eq!(q1.compute(harness), VerificationGrade::Passed);

        // 第二轮（不同 run_id、相隔一天、终态 Failed、无自身证据）：行状态为 Failed，分级查询绝不 Passed
        let latest2 = LatestRun {
            id: r2,
            started_at: chrono::Utc::now(),
            finished_at: Some(chrono::Utc::now()),
            status: Some(RunStatus::Failed),
            message: "boom".into(),
            failure: None,
        };
        let q2 = session_grade_query(&sid, Some(&latest2));
        assert_eq!(q2.compute(harness), VerificationGrade::Unverified);
        assert_ne!(q2.compute(harness), VerificationGrade::Passed);
        // 未指定 run_id 的旧路径同样只锚定 latest_run（此处用 q1 的 run_id 查询，不吃 r1 最新证据的错配）
        let q_none = session_grade_query(&sid, None);
        assert_eq!(q_none.compute(harness), VerificationGrade::Unverified);

        // 补上第二轮自身的失败证据后返回 Failed
        harness
            .save_run_evidence(&RunEvidence {
                session_id: sid.clone(),
                run_id: r2,
                status: RunStatus::Done,
                verification: Some(VerificationReport::failed("bad", Vec::new())),
                started_at_ms: base + 86_400_000,
                finished_at_ms: base + 86_400_000 + 5_000,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(q2.compute(harness), VerificationGrade::Failed);
        assert_eq!(q1.compute(harness), VerificationGrade::Passed);
        core.harness.shutdown();
    }

    fn row(key: &str, state: RunState, minutes_ago: i64) -> Row {
        Row {
            key: key.to_owned(),
            root: Some(key.to_owned()),
            title: key.to_owned(),
            workspace: PathBuf::from(format!("/work/{key}")),
            project: key.to_owned(),
            state,
            overlay: Overlay::None,
            queue_paused: false,
            scheduled: false,
            task_id: None,
            model: None,
            when: Utc::now() - TimeDelta::minutes(minutes_ago),
            run_id: None,
            snapshot: None,
            approvals: Vec::new(),
            questions: Vec::new(),
            queued: 0,
            failure: None,
            message: String::new(),
            missing_dir: false,
            grade_query: None,
        }
    }

    fn live(mut r: Row, control: RunControl) -> Row {
        r.snapshot = Some(RunSnapshot {
            run_id: Uuid::new_v4(),
            control,
            revision: 7,
            status: AgentStatus::Thinking,
            queued: r.queued,
            queue_paused: r.queue_paused,
        });
        r
    }

    #[test]
    fn rows_sort_by_what_needs_you_then_running_then_newest_finished() {
        let mut rows = vec![
            row("done-old", RunState::Done, 90),
            row("running", RunState::Running, 5),
            row("failed-new", RunState::Failed, 2),
            row("waiting", RunState::WaitingApproval, 30),
            row("queued", RunState::Queued, 1),
            row("done-new", RunState::Done, 10),
        ];
        order(&mut rows);
        let keys: Vec<&str> = rows.iter().map(|r| r.key.as_str()).collect();
        assert_eq!(keys, ["waiting", "running", "queued", "failed-new", "done-new", "done-old"]);
    }

    #[test]
    fn header_pending_count_dedupes_by_interaction_id() {
        let mut a = row("a", RunState::WaitingApproval, 1);
        a.approvals = vec!["i1".into(), "i2".into()];
        let mut b = row("b", RunState::WaitingAnswer, 1);
        b.questions = vec!["i2".into(), "i3".into()];
        let c = row("c", RunState::Done, 1);
        let s = stats(&[&a, &b, &c]);
        assert_eq!(s.pending, 3, "the same interaction listed under two rows counts once");
        assert_eq!(s.done, 1);
        assert_eq!(s.running, 0, "rows waiting for you are not counted as running");
    }

    #[test]
    fn open_runs_ignore_the_date_range_but_finished_ones_do_not() {
        let since = Some(Utc::now() - TimeDelta::hours(1));
        let filters = Filters::default();
        let old_running = row("r", RunState::Running, 60 * 24);
        let old_done = row("d", RunState::Done, 60 * 24);
        let new_done = row("n", RunState::Done, 5);
        assert!(in_scope(&old_running, &filters, since));
        assert!(!in_scope(&old_done, &filters, since));
        assert!(in_scope(&new_done, &filters, since));
        assert!(in_scope(&old_done, &filters, None), "the all-time range has no start");
    }

    #[test]
    fn filters_combine_and_status_filter_is_separate_from_scope() {
        let mut scheduled = row("s", RunState::Failed, 3);
        scheduled.scheduled = true;
        let manual = row("m", RunState::Failed, 3);
        let f = Filters { origin: OriginFilter::Scheduled, ..Filters::default() };
        assert!(in_scope(&scheduled, &f, None));
        assert!(!in_scope(&manual, &f, None));
        let f = Filters { workspace: Some(PathBuf::from("/work/m")), ..Filters::default() };
        assert!(in_scope(&manual, &f, None));
        assert!(!in_scope(&scheduled, &f, None));
        assert!(status_matches(&manual, StatusFilter::Attention));
        assert!(!status_matches(&manual, StatusFilter::Finished) || manual.state.is_finished());
        assert!(status_matches(&row("w", RunState::WaitingAnswer, 1), StatusFilter::Pending));
    }

    #[test]
    fn controls_follow_who_owns_the_run() {
        // a run of this process that is working: pause and stop
        let running = live(row("a", RunState::Running, 1), RunControl::Running);
        assert_eq!(controls(&running), Controls { pause: true, stop: true, ..Controls::default() });

        // scheduled runs cannot be paused, only stopped
        let mut scheduled = live(row("b", RunState::Running, 1), RunControl::Running);
        scheduled.scheduled = true;
        assert_eq!(controls(&scheduled), Controls { stop: true, ..Controls::default() });

        // paused: resume and stop
        let paused = live(row("c", RunState::Paused, 1), RunControl::Paused);
        assert_eq!(controls(&paused), Controls { resume: true, stop: true, ..Controls::default() });

        // someone else's run or a finished one: nothing to control
        let mut other = live(row("d", RunState::Running, 1), RunControl::Running);
        other.overlay = Overlay::ReadOnly;
        assert_eq!(controls(&other), Controls::default());
        assert_eq!(controls(&row("e", RunState::Done, 1)), Controls::default());

        // a failed save leaves only the emergency stop
        let mut unsaved = live(row("f", RunState::Running, 1), RunControl::Running);
        unsaved.overlay = Overlay::Unsaved;
        assert_eq!(controls(&unsaved), Controls { stop: true, ..Controls::default() });

        // waiting for approval: review, pause and stop
        let mut waiting = live(row("g", RunState::WaitingApproval, 1), RunControl::Running);
        waiting.approvals = vec!["i".into()];
        let c = controls(&waiting);
        assert!(c.review && c.pause && c.stop);

        // stopping: no second stop
        let stopping = live(row("h", RunState::Stopping, 1), RunControl::Stopping);
        assert_eq!(controls(&stopping), Controls::default());
    }

    #[test]
    fn queued_messages_offer_clear_and_pause_queue_separately() {
        let mut r = live(row("a", RunState::Running, 1), RunControl::Running);
        r.queued = 2;
        let c = controls(&r);
        assert!(c.stop && c.stop_clear && c.pause_queue && !c.resume_queue);

        let mut paused = live(row("b", RunState::QueuePaused, 1), RunControl::Running);
        paused.queued = 2;
        paused.queue_paused = true;
        let c = controls(&paused);
        assert!(!c.stop, "there is nothing running to stop");
        assert!(c.stop_clear && c.resume_queue && !c.pause_queue);

        // 运行已经结束、消息还被暂停着：只能继续队列；别的进程的、存盘出问题的都不给
        let mut idle = row("c", RunState::QueuePaused, 1);
        idle.queued = 2;
        idle.queue_paused = true;
        assert_eq!(controls(&idle), Controls { resume_queue: true, ..Controls::default() });
        idle.overlay = Overlay::ReadOnly;
        assert_eq!(controls(&idle), Controls::default());
        idle.overlay = Overlay::Unsaved;
        assert_eq!(controls(&idle), Controls::default());
    }

    #[test]
    fn same_named_projects_get_their_location_in_the_label() {
        let paths = vec![PathBuf::from("/a/api"), PathBuf::from("/b/api"), PathBuf::from("/a/web")];
        let labels = workspace_labels(&paths, |p| p.file_name().unwrap().to_string_lossy().into_owned());
        assert_ne!(labels[&paths[0]], labels[&paths[1]]);
        assert!(labels[&paths[0]].starts_with("api · "));
        assert_eq!(labels[&paths[2]], "web");
    }

    #[test]
    fn a_digest_read_while_the_run_was_open_is_read_again_once_it_ends() {
        let young = std::time::Duration::from_secs(1);
        let old = std::time::Duration::from_secs(60);
        // 还在跑：隔一会儿重读
        assert!(digest_is_fresh(true, true, young));
        assert!(!digest_is_fresh(true, true, old));
        // 已经结束、读的时候也已经结束：不会再变，不必重读
        assert!(digest_is_fresh(false, false, old));
        // 读的时候还没结束，现在结束了：一定要重读
        assert!(!digest_is_fresh(false, true, young));
    }

    #[test]
    fn the_drawer_does_not_repeat_a_location_the_label_already_has() {
        let ws = PathBuf::from("/a/api");
        assert_eq!(project_line("web", &ws), format!("web · {}", crate::kit::tilde(&ws)));
        let paths = vec![ws.clone(), PathBuf::from("/b/api")];
        let labels = workspace_labels(&paths, |p| p.file_name().unwrap().to_string_lossy().into_owned());
        assert_eq!(project_line(&labels[&ws], &ws), labels[&ws]);
    }

    #[test]
    fn a_running_row_says_how_many_messages_wait_behind_it() {
        let mut r = row("a", RunState::Running, 1);
        let plain = subline(&r);
        assert!(!plain.contains(" · "));
        r.queued = 3;
        let with_queue = subline(&r);
        assert!(with_queue.starts_with(&plain) && with_queue.contains('3'), "{with_queue}");
        // 排队中、队列暂停这两种状态自己已经写了条数，不再重复
        for state in [RunState::Queued, RunState::QueuePaused] {
            let mut r = row("b", state, 1);
            r.queued = 3;
            assert_eq!(subline(&r).matches('3').count(), 1, "{state:?}");
        }
        // 已经结束的运行不写
        let mut done = row("c", RunState::Done, 1);
        done.queued = 3;
        assert_eq!(subline(&done), subline(&row("c", RunState::Done, 1)));
    }

    #[test]
    fn a_failure_message_that_already_starts_with_the_reason_is_not_repeated() {
        let mut r = row("a", RunState::Failed, 1);
        r.failure = Some(FailureKind::Auth);
        r.message = format!("{}: invalid api key", FailureKind::Auth.label());
        assert_eq!(subline(&r), r.message);
        r.message = "invalid api key".into();
        assert_eq!(subline(&r), format!("{} · invalid api key", FailureKind::Auth.label()));
    }

    #[gpui_kit::test]
    fn 模型分布卡片带长模型名与图标能画出来(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::{AppContext as _, Entity, Render, Window};

        use super::{ModelTelemetry, TaskCenter};
        use crate::model::Model;
        use crate::testkit::{boot, draw, open};

        struct Preview(Entity<TaskCenter>);
        impl Render for Preview {
            fn render(&mut self, _: &mut Window, cx: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
                self.0.read(cx).model_card(cx)
            }
        }

        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let center = cx.new(|cx| TaskCenter::new(model, cx));
        center.update(cx, |this, _| {
            this.analytics.by_model = (0..4)
                .map(|i| ModelTelemetry {
                    provider_id: "openrouter".into(),
                    model_id: format!("anthropic/claude-sonnet-4-20260514-extended-context-{i}"),
                    requests: 12 + i,
                    input_tokens: 120_000,
                    output_tokens: 30_000,
                    ttft_sum_ms: 900_000,
                    ttft_samples: 10,
                    ..ModelTelemetry::default()
                })
                .collect();
        });
        let (window, _) = open(cx, move |_, cx| cx.new(|_| Preview(center.clone())));
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
    }

    #[test]
    fn layout_switches_on_the_center_width() {
        assert!(narrow(600.));
        assert!(!narrow(900.));
        assert!(!drawer_inline(900.), "the drawer covers the list when there is not enough room for both");
        assert!(drawer_inline(1200.));
    }

    #[test]
    fn ranges_start_at_local_midnight() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        let day = range_start(0, today).unwrap();
        let week = range_start(1, today).unwrap();
        let month = range_start(2, today).unwrap();
        assert!(week < day && month < week, "a longer range starts earlier");
        assert!(range_start(3, today).is_none());
    }
}
