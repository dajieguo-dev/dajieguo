//! 运行监控（Harness Monitor）的只读诊断类型与有界增量追踪器。
//!
//! 只采集有界的结构化摘要（阶段、关联编号、等待对象、耗时、计数与状态），
//! **不保存**原始提示、隐藏推理、工具参数与正文、环境变量、认证头或任意 JSON 载荷。

use std::collections::VecDeque;

use chrono::Utc;
use uuid::Uuid;

use crate::control::{RunControl, RunOwner, RunSnapshot};
use crate::event::{AgentStatus, EventKind, LiveEvent, SessionEvent};
use crate::failure::FailureKind;
use crate::interaction::PendingInteraction;
use crate::job::{JobInfo, JobStatus};
use crate::runstate::{LiveFacts, Overlay, RunFacts, RunState, classify};
use crate::schedule::RunStatus;

/// 默认保留的活动条数上限；超出后丢弃最旧的非进行中记录并累加缺口计数。
pub const DEFAULT_ACTIVITY_CAPACITY: usize = 512;

/// 跨会话/跨运行区分工具调用的完整键：两个会话复用同一个 `call_id` 不会串联。
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ActivityKey {
    pub root_session_id: String,
    pub run_id: Option<Uuid>,
    pub session_id: String,
    pub call_id: String,
}

impl ActivityKey {
    pub fn new(
        root_session_id: impl Into<String>,
        run_id: Option<Uuid>,
        session_id: impl Into<String>,
        call_id: impl Into<String>,
    ) -> Self {
        Self { root_session_id: root_session_id.into(), run_id, session_id: session_id.into(), call_id: call_id.into() }
    }
}

/// 诊断数据的来源与完整性说明：缺失、只读或有缺口时如实标注，不伪造实时状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataSource {
    /// 来自本进程正在运行或刚更新的实时信号。
    Live,
    /// 来自已落盘的会话事件历史，不含瞬态重试/流式状态。
    HistoryOnly,
    /// 其他进程持有写锁：仅只读查看。
    ReadOnlyOtherProcess,
    /// 当前运行未采集到对应诊断信息。
    NotCaptured,
    /// 增量缓冲出现缺口（`missed` 为已知丢失或裁剪的条数），需要重新拉取快照。
    Gap { missed: u64 },
}

impl DataSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Live => ::djg_l10n::t!("本机实时"),
            Self::HistoryOnly => ::djg_l10n::t!("仅历史"),
            Self::ReadOnlyOtherProcess => ::djg_l10n::t!("其他进程只读"),
            Self::NotCaptured => ::djg_l10n::t!("未采集"),
            Self::Gap { .. } => ::djg_l10n::t!("有缺口"),
        }
    }

    pub fn is_live(self) -> bool {
        matches!(self, Self::Live)
    }
}

/// 运行监控面板首屏展示的细分阶段（结合控制状态、待处理交互与当前 `AgentStatus`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MonitorPhase {
    Idle,
    Thinking,
    RunningTools,
    WaitingApproval,
    WaitingAnswer,
    Compacting,
    Sleeping,
    PauseRequested,
    Paused,
    Stopping,
    QueuePaused,
    Queued,
    Done,
    Failed,
    Interrupted,
    Skipped,
    Unverified,
}

impl MonitorPhase {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => ::djg_l10n::t!("空闲"),
            Self::Thinking => ::djg_l10n::t!("等待模型"),
            Self::RunningTools => ::djg_l10n::t!("运行工具"),
            Self::WaitingApproval => ::djg_l10n::t!("等待审批"),
            Self::WaitingAnswer => ::djg_l10n::t!("等待回答"),
            Self::Compacting => ::djg_l10n::t!("压缩上下文"),
            Self::Sleeping => ::djg_l10n::t!("定时睡眠"),
            Self::PauseRequested => ::djg_l10n::t!("已请求暂停"),
            Self::Paused => ::djg_l10n::t!("已暂停"),
            Self::Stopping => ::djg_l10n::t!("停止中"),
            Self::QueuePaused => ::djg_l10n::t!("队列暂停"),
            Self::Queued => ::djg_l10n::t!("排队中"),
            Self::Done => ::djg_l10n::t!("已完成"),
            Self::Failed => ::djg_l10n::t!("已失败"),
            Self::Interrupted => ::djg_l10n::t!("已中断"),
            Self::Skipped => ::djg_l10n::t!("已跳过"),
            Self::Unverified => ::djg_l10n::t!("待核对"),
        }
    }

    pub fn is_waiting_user(self) -> bool {
        matches!(self, Self::WaitingApproval | Self::WaitingAnswer)
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Thinking
                | Self::RunningTools
                | Self::WaitingApproval
                | Self::WaitingAnswer
                | Self::Compacting
                | Self::Sleeping
                | Self::PauseRequested
                | Self::Stopping
        )
    }
}

/// 根据引擎事实与当前 `AgentStatus` 推导细分阶段。
pub fn classify_phase(facts: &RunFacts, status: AgentStatus) -> MonitorPhase {
    let view = classify(facts);
    match view.state {
        RunState::Stopping => MonitorPhase::Stopping,
        RunState::Pausing => MonitorPhase::PauseRequested,
        RunState::WaitingApproval => MonitorPhase::WaitingApproval,
        RunState::WaitingAnswer => MonitorPhase::WaitingAnswer,
        RunState::Paused => MonitorPhase::Paused,
        RunState::QueuePaused => MonitorPhase::QueuePaused,
        RunState::Queued => MonitorPhase::Queued,
        RunState::Done => MonitorPhase::Done,
        RunState::Failed => MonitorPhase::Failed,
        RunState::Interrupted => MonitorPhase::Interrupted,
        RunState::Skipped => MonitorPhase::Skipped,
        RunState::Unverified => MonitorPhase::Unverified,
        RunState::Idle => MonitorPhase::Idle,
        RunState::Running => match status {
            AgentStatus::Thinking => MonitorPhase::Thinking,
            AgentStatus::RunningTools => MonitorPhase::RunningTools,
            AgentStatus::WaitingUser => MonitorPhase::WaitingApproval,
            AgentStatus::Compacting => MonitorPhase::Compacting,
            AgentStatus::Sleeping => MonitorPhase::Sleeping,
            AgentStatus::Idle => MonitorPhase::RunningTools,
        },
    }
}

/// 当前正在等待的具体对象（不包含工具参数或正文）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WaitTarget {
    Approval { interaction_id: String, session_id: String, call_id: String, tool: String },
    Question { interaction_id: String, session_id: String, call_id: String },
    ModelRetry { attempt: u32, delay_ms: u64 },
    Tool { session_id: String, call_id: String, tool: String },
    BackgroundJob { job_id: String, session_id: String, label: String },
    Sleep { sleep_id: String, wake_at_ms: i64 },
}

/// 活动时间线里的条目类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityKind {
    DriverStep,
    ModelAttempt,
    Backoff,
    ToolCall,
    Subtask,
    Compaction,
    Sleep,
    BackgroundJob,
}

impl ActivityKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::DriverStep => ::djg_l10n::t!("步骤"),
            Self::ModelAttempt => ::djg_l10n::t!("模型请求"),
            Self::Backoff => ::djg_l10n::t!("退避"),
            Self::ToolCall => ::djg_l10n::t!("工具"),
            Self::Subtask => ::djg_l10n::t!("子任务"),
            Self::Compaction => ::djg_l10n::t!("压缩"),
            Self::Sleep => ::djg_l10n::t!("睡眠"),
            Self::BackgroundJob => ::djg_l10n::t!("后台任务"),
        }
    }
}

/// 单条活动的终态/进行状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivityState {
    Running,
    Waiting,
    Done,
    Failed,
    Retrying,
    Cancelled,
    Unknown,
}

impl ActivityState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => ::djg_l10n::t!("进行中"),
            Self::Waiting => ::djg_l10n::t!("等待中"),
            Self::Done => ::djg_l10n::t!("完成"),
            Self::Failed => ::djg_l10n::t!("失败"),
            Self::Retrying => ::djg_l10n::t!("重试"),
            Self::Cancelled => ::djg_l10n::t!("已取消"),
            Self::Unknown => ::djg_l10n::t!("未知"),
        }
    }
}

/// 工具等待的具体原因（不含参数或策略正文）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolWaitReason {
    ConcurrencyLimit,
    ExclusiveBarrier,
    OrderCommit { blocker_call_id: String },
    Hook,
}

impl ToolWaitReason {
    pub fn label(&self) -> String {
        match self {
            Self::ConcurrencyLimit => ::djg_l10n::t!("等待并发槽位").to_owned(),
            Self::ExclusiveBarrier => ::djg_l10n::t!("等待独占排空").to_owned(),
            Self::OrderCommit { blocker_call_id } => {
                ::djg_l10n::t!("等待前序提交（{}）", blocker_call_id)
            }
            Self::Hook => ::djg_l10n::t!("等待 Hook").to_owned(),
        }
    }
}

/// 引擎在模型请求、退避与工具调度边界发出的低频结构化诊断事件（不含正文/参数/密钥）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DiagnosticEvent {
    ModelAttemptStarted {
        run_id: Option<Uuid>,
        attempt: u32,
        request_id: String,
    },
    ModelFirstChunk {
        run_id: Option<Uuid>,
        request_id: String,
        ttft_ms: u64,
    },
    ModelAttemptEnded {
        run_id: Option<Uuid>,
        request_id: String,
        duration_ms: u64,
        state: ActivityState,
        failure: Option<FailureKind>,
    },
    BackoffStarted {
        run_id: Option<Uuid>,
        attempt: u32,
        delay_ms: u64,
    },
    ToolDispatched {
        run_id: Option<Uuid>,
        call_id: String,
        tool: String,
        batch_index: usize,
    },
    ToolExecuted {
        run_id: Option<Uuid>,
        call_id: String,
        tool: String,
        exec_ms: u64,
        failed: bool,
    },
    ToolWaiting {
        run_id: Option<Uuid>,
        call_id: String,
        tool: String,
        reason: ToolWaitReason,
    },
    ToolCommitted {
        run_id: Option<Uuid>,
        call_id: String,
        tool: String,
        wait_commit_ms: u64,
        total_ms: u64,
        failed: bool,
    },
}

impl DiagnosticEvent {
    pub fn run_id(&self) -> Option<Uuid> {
        match self {
            Self::ModelAttemptStarted { run_id, .. }
            | Self::ModelFirstChunk { run_id, .. }
            | Self::ModelAttemptEnded { run_id, .. }
            | Self::BackoffStarted { run_id, .. }
            | Self::ToolDispatched { run_id, .. }
            | Self::ToolExecuted { run_id, .. }
            | Self::ToolWaiting { run_id, .. }
            | Self::ToolCommitted { run_id, .. } => *run_id,
        }
    }
}

/// 时间线上的有界结构化活动记录（无正文、无参数、无任意 JSON）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorActivity {
    pub id: u64,
    pub parent_id: Option<u64>,
    pub session_id: String,
    pub run_id: Option<Uuid>,
    pub kind: ActivityKind,
    /// 简短可读标签（工具名、动作类型等，不含敏感正文）。
    pub label: String,
    pub call_id: Option<String>,
    pub request_id: Option<String>,
    pub step_index: Option<usize>,
    pub attempt: Option<u32>,
    pub state: ActivityState,
    pub started_at_ms: i64,
    pub duration_ms: Option<u64>,
    /// 模型首块延迟（ms）。
    pub ttft_ms: Option<u64>,
    /// 工具实际执行耗时（不含等待前序提交的时间）。
    pub exec_ms: Option<u64>,
    /// 工具执行完成后等待提交的耗时。
    pub wait_commit_ms: Option<u64>,
    /// 当前等待原因（如按序提交阻塞调用、独占屏障等）。
    pub wait_reason: Option<ToolWaitReason>,
    pub seq: Option<u64>,
    pub failure: Option<FailureKind>,
}

/// 一次运行的完整只读诊断快照，用于打开面板时首屏展示及重连后基准对齐。
#[derive(Clone, Debug)]
pub struct RunDiagnosticSnapshot {
    pub root_session_id: String,
    pub session_title: String,
    pub project: Option<String>,
    pub run_id: Option<Uuid>,
    pub owner: RunOwner,
    pub control: Option<RunControl>,
    pub revision: u64,
    pub phase: MonitorPhase,
    pub run_state: RunState,
    pub overlay: Overlay,
    pub source: DataSource,
    pub queue_paused: bool,
    pub queued: usize,
    pub step_index: usize,
    pub max_steps: Option<usize>,
    pub last_seq: u64,
    pub started_at_ms: Option<i64>,
    pub last_progress_at_ms: Option<i64>,
    pub updated_at_ms: i64,
    pub waiting: Vec<WaitTarget>,
    pub activities: Vec<MonitorActivity>,
    pub dropped_activities: u64,
    pub anomalies: u32,
    pub throughput_tps: Option<u32>,
    pub step_tokens: u64,
}

pub(crate) struct DiagnosticFacts<'a> {
    pub root_session_id: String,
    pub session_title: String,
    pub project: Option<String>,
    pub owner: RunOwner,
    pub snapshot: Option<&'a RunSnapshot>,
    pub status: AgentStatus,
    pub pending: &'a [PendingInteraction],
    pub jobs: &'a [JobInfo],
    pub latest: Option<Option<RunStatus>>,
    pub last_seq: u64,
    pub save_failed: bool,
}

impl RunDiagnosticSnapshot {
    /// 冻结视图与历史记录直接由同一份快照生成摘要，不再回看当前运行。
    pub fn redacted_summary(&self) -> RedactedDiagnosticSummary {
        let mut t = DiagnosticTracker::new(&self.root_session_id, self.run_id, DEFAULT_ACTIVITY_CAPACITY);
        t.activities = self.activities.iter().cloned().collect();
        t.dropped_activities = self.dropped_activities;
        t.anomalies = self.anomalies;
        t.build_redacted_summary(Some(self))
    }

    /// 用于界面标题的运行短 ID（取 UUID 末 4 字节，避开 v7 共享的时间前缀）。
    pub fn run_short_id(&self) -> Option<String> {
        self.run_id.map(|id| id.simple().to_string()[24..].to_owned())
    }

    pub(crate) fn from_facts(input: DiagnosticFacts<'_>) -> Self {
        let DiagnosticFacts {
            root_session_id,
            session_title,
            project,
            owner,
            snapshot,
            status,
            pending,
            jobs,
            latest,
            last_seq,
            save_failed,
        } = input;
        let approvals = pending.iter().filter(|p| matches!(p, PendingInteraction::Approval(_))).count();
        let questions = pending.iter().filter(|p| matches!(p, PendingInteraction::Question(_))).count();
        let background = jobs.iter().any(|j| matches!(j.status, JobStatus::Running));
        let queued = snapshot.map_or(0, |s| s.queued);
        let live = snapshot.map(|s| LiveFacts {
            control: s.control,
            busy: s.status.is_busy() || background,
            queue_paused: s.queue_paused,
        });
        let facts = RunFacts {
            owner,
            live,
            approvals,
            questions,
            background,
            queued,
            idle_queue_paused: false,
            save_failed,
            latest,
        };
        let view = classify(&facts);
        let phase = classify_phase(&facts, status);
        let source = if owner == RunOwner::OtherProcess {
            DataSource::ReadOnlyOtherProcess
        } else if snapshot.is_some() || background || approvals > 0 || questions > 0 {
            DataSource::Live
        } else if latest.is_some() || last_seq > 0 {
            DataSource::HistoryOnly
        } else {
            DataSource::NotCaptured
        };

        let mut waiting = Vec::new();
        for item in pending {
            match item {
                PendingInteraction::Approval(a) => waiting.push(WaitTarget::Approval {
                    interaction_id: a.id.clone(),
                    session_id: a.session_id.clone(),
                    call_id: a.call_id.clone(),
                    tool: a.tool.clone(),
                }),
                PendingInteraction::Question(q) => waiting.push(WaitTarget::Question {
                    interaction_id: q.id.clone(),
                    session_id: q.session_id.clone(),
                    call_id: q.call_id.clone(),
                }),
            }
        }
        for job in jobs.iter().filter(|j| matches!(j.status, JobStatus::Running)) {
            waiting.push(WaitTarget::BackgroundJob {
                job_id: job.id.clone(),
                session_id: job.session_id.clone(),
                label: job.label.clone(),
            });
        }

        let now_ms = Utc::now().timestamp_millis();
        Self {
            root_session_id,
            session_title,
            project,
            run_id: snapshot.map(|s| s.run_id),
            owner,
            control: snapshot.map(|s| s.control),
            revision: snapshot.map_or(0, |s| s.revision),
            phase,
            run_state: view.state,
            overlay: view.overlay,
            source,
            queue_paused: view.queue_paused,
            queued,
            step_index: 0,
            max_steps: None,
            last_seq,
            started_at_ms: None,
            last_progress_at_ms: None,
            updated_at_ms: now_ms,
            waiting,
            activities: Vec::new(),
            dropped_activities: 0,
            anomalies: 0,
            throughput_tps: None,
            step_tokens: 0,
        }
    }
}

/// 脱敏后的单条活动记录（仅允许字段与临时别名）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RedactedActivity {
    pub id: u64,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    pub kind: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rel_start_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_commit_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
}

/// 脱敏后的诊断摘要（可安全复制预览或导出为本地诊断 JSON）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RedactedDiagnosticSummary {
    pub schema_version: u32,
    pub session: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
    pub phase: String,
    pub source: String,
    pub waiting_count: usize,
    pub dropped_activities: u64,
    pub anomalies: u32,
    pub activities: Vec<RedactedActivity>,
}

impl RedactedDiagnosticSummary {
    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default()
    }
}

/// 有界的增量诊断追踪器：支持中途接入快照、按序号去重、隔离跨运行迟到增量、`Reset` 只清当前步临时统计。
#[derive(Clone, Debug)]
pub struct DiagnosticTracker {
    root_session_id: String,
    run_id: Option<Uuid>,
    capacity: usize,
    next_activity_id: u64,
    last_seq: u64,
    phase: MonitorPhase,
    source: DataSource,
    step_index: usize,
    step_tokens: u64,
    throughput_tps: Option<u32>,
    anomalies: u32,
    dropped_activities: u64,
    needs_resnapshot: bool,
    last_progress_at_ms: Option<i64>,
    waiting: Vec<WaitTarget>,
    activities: VecDeque<MonitorActivity>,
}

impl DiagnosticTracker {
    pub fn new(root_session_id: impl Into<String>, run_id: Option<Uuid>, capacity: usize) -> Self {
        Self {
            root_session_id: root_session_id.into(),
            run_id,
            capacity: capacity.max(1),
            next_activity_id: 1,
            last_seq: 0,
            phase: MonitorPhase::Idle,
            source: DataSource::NotCaptured,
            step_index: 0,
            step_tokens: 0,
            throughput_tps: None,
            anomalies: 0,
            dropped_activities: 0,
            needs_resnapshot: false,
            last_progress_at_ms: None,
            waiting: Vec::new(),
            activities: VecDeque::new(),
        }
    }

    /// 用新快照重置或对齐基准。切换了 `root_session_id` 或 `run_id` 时丢弃旧轮活动。
    pub fn attach_snapshot(&mut self, snap: &RunDiagnosticSnapshot) {
        let switched = self.root_session_id != snap.root_session_id || self.run_id != snap.run_id;
        if switched {
            self.activities.clear();
            self.last_seq = 0;
            self.next_activity_id = 1;
            self.step_index = snap.step_index;
            self.step_tokens = 0;
            self.throughput_tps = None;
            self.anomalies = 0;
            self.dropped_activities = 0;
        }
        self.root_session_id = snap.root_session_id.clone();
        self.run_id = snap.run_id;
        self.last_seq = self.last_seq.max(snap.last_seq);
        self.phase = snap.phase;
        self.source = snap.source;
        self.waiting = snap.waiting.clone();
        self.last_progress_at_ms =
            if switched { snap.last_progress_at_ms } else { self.last_progress_at_ms.max(snap.last_progress_at_ms) };
        self.needs_resnapshot = false;
    }

    pub fn root_session_id(&self) -> &str {
        &self.root_session_id
    }

    pub fn run_id(&self) -> Option<Uuid> {
        self.run_id
    }

    pub fn last_seq(&self) -> u64 {
        self.last_seq
    }

    pub fn phase(&self) -> MonitorPhase {
        self.phase
    }

    pub fn source(&self) -> DataSource {
        self.source
    }

    pub fn step_index(&self) -> usize {
        self.step_index
    }

    pub fn step_tokens(&self) -> u64 {
        self.step_tokens
    }

    pub fn throughput_tps(&self) -> Option<u32> {
        self.throughput_tps
    }

    pub fn anomalies(&self) -> u32 {
        self.anomalies
    }

    pub fn dropped_activities(&self) -> u64 {
        self.dropped_activities
    }

    pub fn needs_resnapshot(&self) -> bool {
        self.needs_resnapshot
    }

    pub fn last_progress_at_ms(&self) -> Option<i64> {
        self.last_progress_at_ms
    }

    pub fn waiting(&self) -> &[WaitTarget] {
        &self.waiting
    }

    pub fn activities(&self) -> impl DoubleEndedIterator<Item = &MonitorActivity> + ExactSizeIterator {
        self.activities.iter()
    }

    pub fn activity_count(&self) -> usize {
        self.activities.len()
    }

    /// 标记出现了事件缺口（例如队列滞后或被裁剪），提示 UI 重新拉取快照。
    pub fn mark_gap(&mut self, missed: u64) {
        self.dropped_activities = self.dropped_activities.saturating_add(missed);
        self.source = DataSource::Gap { missed: self.dropped_activities };
        self.needs_resnapshot = true;
    }

    /// 从已落盘的 `SessionEvent` 补读持久历史部分：按 `seq` 去重，不伪造瞬态耗时或实时状态。
    pub fn seed_from_history(&mut self, session_id: &str, events: &[SessionEvent]) -> usize {
        let mut applied = 0;
        for event in events {
            if self.apply_session_event(session_id, event) {
                applied += 1;
            }
        }
        if applied > 0 && !self.source.is_live() {
            self.source = DataSource::HistoryOnly;
        }
        applied
    }

    /// 生成只含允许字段的脱敏诊断摘要：
    /// 所有运行、会话、请求与工具编号均替换为本次摘要内一致的临时别名（如 `run-1`、`req-1`、`call-1`），
    /// 不包含提示正文、路径、命令、工具参数、异常文本、认证头或私有驱动状态。
    pub fn build_redacted_summary(&self, snap: Option<&RunDiagnosticSnapshot>) -> RedactedDiagnosticSummary {
        let mut sess_map = std::collections::HashMap::<String, String>::new();
        let mut run_map = std::collections::HashMap::<Uuid, String>::new();
        let mut req_map = std::collections::HashMap::<String, String>::new();
        let mut call_map = std::collections::HashMap::<String, String>::new();

        let alias_sess = |map: &mut std::collections::HashMap<String, String>, id: &str| {
            let next = map.len() + 1;
            map.entry(id.to_owned()).or_insert_with(|| format!("sess-{next}")).clone()
        };
        let alias_run = |map: &mut std::collections::HashMap<Uuid, String>, id: Uuid| {
            let next = map.len() + 1;
            map.entry(id).or_insert_with(|| format!("run-{next}")).clone()
        };
        let alias_req = |map: &mut std::collections::HashMap<String, String>, id: &str| {
            let next = map.len() + 1;
            map.entry(id.to_owned()).or_insert_with(|| format!("req-{next}")).clone()
        };
        let alias_call = |map: &mut std::collections::HashMap<String, String>, id: &str| {
            let next = map.len() + 1;
            map.entry(id.to_owned()).or_insert_with(|| format!("call-{next}")).clone()
        };

        let phase = snap.map_or(self.phase, |s| s.phase);
        let source = snap.map_or(self.source, |s| s.source);
        let run_alias = snap.and_then(|s| s.run_id).or(self.run_id).map(|id| alias_run(&mut run_map, id));
        let root_alias = alias_sess(&mut sess_map, &self.root_session_id);
        let base_ts = self.activities.front().map(|a| a.started_at_ms);

        let activities = self
            .activities
            .iter()
            .map(|act| RedactedActivity {
                id: act.id,
                session: alias_sess(&mut sess_map, &act.session_id),
                run: act.run_id.map(|id| alias_run(&mut run_map, id)),
                kind: format!("{:?}", act.kind),
                state: format!("{:?}", act.state),
                request: act.request_id.as_deref().map(|id| alias_req(&mut req_map, id)),
                call: act.call_id.as_deref().map(|id| alias_call(&mut call_map, id)),
                rel_start_ms: base_ts.map(|b| act.started_at_ms.saturating_sub(b).max(0) as u64),
                duration_ms: act.duration_ms,
                ttft_ms: act.ttft_ms,
                exec_ms: act.exec_ms,
                wait_commit_ms: act.wait_commit_ms,
                wait_kind: act.wait_reason.as_ref().map(|r| match r {
                    ToolWaitReason::ConcurrencyLimit => "concurrency_limit".to_owned(),
                    ToolWaitReason::ExclusiveBarrier => "exclusive_barrier".to_owned(),
                    ToolWaitReason::OrderCommit { blocker_call_id } => {
                        format!("order_commit:{}", alias_call(&mut call_map, blocker_call_id))
                    }
                    ToolWaitReason::Hook => "hook".to_owned(),
                }),
                failure: act.failure.map(|f| format!("{f:?}")),
            })
            .collect();

        RedactedDiagnosticSummary {
            schema_version: 1,
            session: root_alias,
            run: run_alias,
            phase: format!("{phase:?}"),
            source: match source {
                DataSource::Live => "live".to_owned(),
                DataSource::HistoryOnly => "history_only".to_owned(),
                DataSource::ReadOnlyOtherProcess => "read_only_other_process".to_owned(),
                DataSource::NotCaptured => "not_captured".to_owned(),
                DataSource::Gap { missed } => format!("gap:{missed}"),
            },
            waiting_count: snap.map_or(self.waiting.len(), |s| s.waiting.len()),
            dropped_activities: self.dropped_activities,
            anomalies: self.anomalies,
            activities,
        }
    }

    /// 吸收一条结构化诊断事件（模型尝试、首块、退避、工具执行与等待提交拆分）。
    fn apply_diagnostic(&mut self, session_id: &str, diag: &DiagnosticEvent, now_ms: i64) {
        match diag {
            DiagnosticEvent::ModelAttemptStarted { run_id, attempt, request_id } => {
                self.waiting.retain(|w| !matches!(w, WaitTarget::ModelRetry { .. }));
                if let Some(a) = self.activities.back_mut()
                    && a.kind == ActivityKind::Backoff
                {
                    a.state = ActivityState::Done;
                }
                self.push_activity(MonitorActivity {
                    id: 0,
                    parent_id: None,
                    session_id: session_id.to_owned(),
                    run_id: (*run_id).or(self.run_id),
                    kind: ActivityKind::ModelAttempt,
                    label: ::djg_l10n::t!("模型请求").to_owned(),
                    call_id: None,
                    request_id: Some(request_id.clone()),
                    step_index: Some(self.step_index),
                    attempt: Some(*attempt),
                    state: ActivityState::Running,
                    started_at_ms: now_ms,
                    duration_ms: None,
                    ttft_ms: None,
                    exec_ms: None,
                    wait_commit_ms: None,
                    wait_reason: None,
                    seq: None,
                    failure: None,
                });
            }
            DiagnosticEvent::ModelFirstChunk { request_id, ttft_ms, .. } => {
                if let Some(a) =
                    self.activities.iter_mut().rev().find(|a| a.request_id.as_deref() == Some(request_id.as_str()))
                {
                    a.ttft_ms = Some(*ttft_ms);
                }
            }
            DiagnosticEvent::ModelAttemptEnded { request_id, duration_ms, state, failure, .. } => {
                if matches!(state, ActivityState::Failed | ActivityState::Retrying) {
                    self.anomalies = self.anomalies.saturating_add(1);
                }
                if let Some(a) =
                    self.activities.iter_mut().rev().find(|a| a.request_id.as_deref() == Some(request_id.as_str()))
                {
                    a.state = *state;
                    a.duration_ms = Some(*duration_ms);
                    a.failure = *failure;
                }
            }
            DiagnosticEvent::BackoffStarted { run_id, attempt, delay_ms } => {
                self.waiting.retain(|w| !matches!(w, WaitTarget::ModelRetry { .. }));
                self.waiting.push(WaitTarget::ModelRetry { attempt: *attempt, delay_ms: *delay_ms });
                self.push_activity(MonitorActivity {
                    id: 0,
                    parent_id: None,
                    session_id: session_id.to_owned(),
                    run_id: (*run_id).or(self.run_id),
                    kind: ActivityKind::Backoff,
                    label: ::djg_l10n::t!("退避重试").to_owned(),
                    call_id: None,
                    request_id: None,
                    step_index: Some(self.step_index),
                    attempt: Some(*attempt),
                    state: ActivityState::Waiting,
                    started_at_ms: now_ms,
                    duration_ms: Some(*delay_ms),
                    ttft_ms: None,
                    exec_ms: None,
                    wait_commit_ms: None,
                    wait_reason: None,
                    seq: None,
                    failure: None,
                });
            }
            DiagnosticEvent::ToolDispatched { run_id, call_id, tool, .. } => {
                self.push_activity(MonitorActivity {
                    id: 0,
                    parent_id: None,
                    session_id: session_id.to_owned(),
                    run_id: (*run_id).or(self.run_id),
                    kind: ActivityKind::ToolCall,
                    label: tool.clone(),
                    call_id: Some(call_id.clone()),
                    request_id: None,
                    step_index: Some(self.step_index),
                    attempt: None,
                    state: ActivityState::Running,
                    started_at_ms: now_ms,
                    duration_ms: None,
                    ttft_ms: None,
                    exec_ms: None,
                    wait_commit_ms: None,
                    wait_reason: None,
                    seq: None,
                    failure: None,
                });
            }
            DiagnosticEvent::ToolExecuted { call_id, exec_ms, failed, .. } => {
                if let Some(a) = self
                    .activities
                    .iter_mut()
                    .rev()
                    .find(|a| a.session_id == session_id && a.call_id.as_deref() == Some(call_id.as_str()))
                {
                    a.exec_ms = Some(*exec_ms);
                    a.state = if *failed { ActivityState::Failed } else { ActivityState::Waiting };
                }
            }
            DiagnosticEvent::ToolWaiting { call_id, reason, .. } => {
                if let Some(a) = self
                    .activities
                    .iter_mut()
                    .rev()
                    .find(|a| a.session_id == session_id && a.call_id.as_deref() == Some(call_id.as_str()))
                {
                    a.state = ActivityState::Waiting;
                    a.wait_reason = Some(reason.clone());
                }
            }
            DiagnosticEvent::ToolCommitted { call_id, wait_commit_ms, total_ms, failed, .. } => {
                if *failed {
                    self.anomalies = self.anomalies.saturating_add(1);
                }
                self.waiting.retain(|w| !matches!(w, WaitTarget::Tool { session_id: s, call_id: c, .. } if s == session_id && c == call_id));
                if let Some(a) = self
                    .activities
                    .iter_mut()
                    .rev()
                    .find(|a| a.session_id == session_id && a.call_id.as_deref() == Some(call_id.as_str()))
                {
                    a.wait_commit_ms = Some(*wait_commit_ms);
                    a.duration_ms = Some(*total_ms);
                    a.wait_reason = None;
                    a.state = if *failed { ActivityState::Failed } else { ActivityState::Done };
                }
            }
        }
    }

    fn push_activity(&mut self, mut activity: MonitorActivity) {
        activity.id = self.next_activity_id;
        self.next_activity_id += 1;
        if self.activities.len() >= self.capacity {
            // 优先丢弃最旧的已结束条目，避免长时间运行把正在进行的活动挤掉。
            if let Some(ix) =
                self.activities.iter().position(|a| !matches!(a.state, ActivityState::Running | ActivityState::Waiting))
            {
                self.activities.remove(ix);
            } else {
                self.activities.pop_front();
            }
            self.dropped_activities = self.dropped_activities.saturating_add(1);
        }
        self.activities.push_back(activity);
    }

    /// 应用一条已落盘的 `SessionEvent`。返回 `true` 表示该事件被吸收，`false` 表示已去重或不属于当前会话/运行。
    pub fn apply_session_event(&mut self, session_id: &str, event: &SessionEvent) -> bool {
        if session_id != self.root_session_id {
            return false;
        }
        if let (Some(tracked), Some(ev_run)) = (self.run_id, event.run_id)
            && tracked != ev_run
        {
            return false;
        }
        if event.seq <= self.last_seq {
            return false;
        }
        self.last_seq = event.seq;
        let ts_ms = event.ts.timestamp_millis();
        self.last_progress_at_ms = Some(ts_ms);

        match &event.kind {
            EventKind::AssistantMessage { timing, .. } => {
                self.step_index = self.step_index.saturating_add(1);
                if let Some(a) = self.activities.back_mut()
                    && a.kind == ActivityKind::ModelAttempt
                    && a.request_id.is_some()
                    && a.seq.is_none()
                {
                    a.seq = Some(event.seq);
                    return true;
                }
                let duration_ms = timing.as_ref().map(|t| u64::from(t.ttft_ms).saturating_add(u64::from(t.gen_ms)));
                self.push_activity(MonitorActivity {
                    id: 0,
                    parent_id: None,
                    session_id: session_id.to_owned(),
                    run_id: event.run_id.or(self.run_id),
                    kind: ActivityKind::ModelAttempt,
                    label: ::djg_l10n::t!("模型回复").to_owned(),
                    call_id: None,
                    request_id: None,
                    step_index: Some(self.step_index),
                    attempt: None,
                    state: ActivityState::Done,
                    started_at_ms: ts_ms,
                    duration_ms,
                    ttft_ms: timing.as_ref().map(|t| u64::from(t.ttft_ms)),
                    exec_ms: None,
                    wait_commit_ms: None,
                    wait_reason: None,
                    seq: Some(event.seq),
                    failure: None,
                });
            }
            EventKind::ToolCall { call_id, name, .. } => {
                if let Some(a) = self.activities.iter_mut().rev().find(|a| {
                    a.kind == ActivityKind::ToolCall && a.call_id.as_ref() == Some(call_id) && a.seq.is_none()
                }) {
                    a.seq = Some(event.seq);
                    self.waiting.push(WaitTarget::Tool {
                        session_id: session_id.into(),
                        call_id: call_id.clone(),
                        tool: name.clone(),
                    });
                    return true;
                }
                self.push_activity(MonitorActivity {
                    id: 0,
                    parent_id: None,
                    session_id: session_id.to_owned(),
                    run_id: event.run_id.or(self.run_id),
                    kind: ActivityKind::ToolCall,
                    label: name.clone(),
                    call_id: Some(call_id.clone()),
                    request_id: None,
                    step_index: Some(self.step_index),
                    attempt: None,
                    state: ActivityState::Running,
                    started_at_ms: ts_ms,
                    duration_ms: None,
                    ttft_ms: None,
                    exec_ms: None,
                    wait_commit_ms: None,
                    wait_reason: None,
                    seq: Some(event.seq),
                    failure: None,
                });
                self.waiting.push(WaitTarget::Tool {
                    session_id: session_id.to_owned(),
                    call_id: call_id.clone(),
                    tool: name.clone(),
                });
            }
            EventKind::ToolResult { call_id, is_error, duration_ms, .. } => {
                if *is_error {
                    self.anomalies = self.anomalies.saturating_add(1);
                }
                self.waiting.retain(|w| !matches!(w, WaitTarget::Tool { session_id: s, call_id: c, .. } if s == session_id && c == call_id));
                if let Some(a) = self
                    .activities
                    .iter_mut()
                    .rev()
                    .find(|a| a.session_id == session_id && a.call_id.as_deref() == Some(call_id))
                {
                    a.state = if *is_error { ActivityState::Failed } else { ActivityState::Done };
                    a.duration_ms = Some(*duration_ms);
                }
            }
            EventKind::Compaction { .. } => {
                self.push_activity(MonitorActivity {
                    id: 0,
                    parent_id: None,
                    session_id: session_id.to_owned(),
                    run_id: event.run_id.or(self.run_id),
                    kind: ActivityKind::Compaction,
                    label: ::djg_l10n::t!("压缩上下文").to_owned(),
                    call_id: None,
                    request_id: None,
                    step_index: Some(self.step_index),
                    attempt: None,
                    state: ActivityState::Done,
                    started_at_ms: ts_ms,
                    duration_ms: None,
                    ttft_ms: None,
                    exec_ms: None,
                    wait_commit_ms: None,
                    wait_reason: None,
                    seq: Some(event.seq),
                    failure: None,
                });
            }
            EventKind::SleepStarted { sleep_id, wake_at, .. } => {
                self.phase = MonitorPhase::Sleeping;
                self.waiting
                    .push(WaitTarget::Sleep { sleep_id: sleep_id.clone(), wake_at_ms: wake_at.timestamp_millis() });
                self.push_activity(MonitorActivity {
                    id: 0,
                    parent_id: None,
                    session_id: session_id.to_owned(),
                    run_id: event.run_id.or(self.run_id),
                    kind: ActivityKind::Sleep,
                    label: ::djg_l10n::t!("定时睡眠").to_owned(),
                    call_id: Some(sleep_id.clone()),
                    request_id: None,
                    step_index: Some(self.step_index),
                    attempt: None,
                    state: ActivityState::Waiting,
                    started_at_ms: ts_ms,
                    duration_ms: None,
                    ttft_ms: None,
                    exec_ms: None,
                    wait_commit_ms: None,
                    wait_reason: None,
                    seq: Some(event.seq),
                    failure: None,
                });
            }
            EventKind::SleepFinished { sleep_id, elapsed_secs, .. } => {
                self.waiting.retain(|w| !matches!(w, WaitTarget::Sleep { sleep_id: s, .. } if s == sleep_id));
                if let Some(a) = self
                    .activities
                    .iter_mut()
                    .rev()
                    .find(|a| a.kind == ActivityKind::Sleep && a.call_id.as_deref() == Some(sleep_id))
                {
                    a.state = ActivityState::Done;
                    a.duration_ms = Some(elapsed_secs.saturating_mul(1000));
                }
            }
            EventKind::TurnFinished { status, failure, .. } => {
                self.phase = match status {
                    RunStatus::Done => MonitorPhase::Done,
                    RunStatus::Failed => MonitorPhase::Failed,
                    RunStatus::Interrupted => MonitorPhase::Interrupted,
                    RunStatus::Running => MonitorPhase::Unverified,
                };
                if matches!(status, RunStatus::Failed) {
                    self.anomalies = self.anomalies.saturating_add(1);
                }
                if let Some(f) = failure
                    && let Some(a) = self.activities.back_mut()
                    && a.failure.is_none()
                {
                    a.failure = Some(*f);
                }
                for a in &mut self.activities {
                    if matches!(a.state, ActivityState::Waiting | ActivityState::Running) {
                        a.state = if *status == RunStatus::Interrupted {
                            ActivityState::Cancelled
                        } else {
                            ActivityState::Unknown
                        };
                    }
                }
                self.waiting.clear();
                self.throughput_tps = None;
            }
            _ => {}
        }
        true
    }

    /// 应用一条瞬态 `LiveEvent`。不复制逐 Token 文本或工具输出正文。
    /// `event_run_id` 为 `Some` 且与追踪的 `run_id` 不一致时直接忽略，防止迟到信号污染新轮。
    pub fn apply_live_event(&mut self, session_id: &str, event_run_id: Option<Uuid>, event: &LiveEvent) -> bool {
        if let (Some(tracked), Some(ev_run)) = (self.run_id, event_run_id)
            && tracked != ev_run
        {
            return false;
        }
        // 审批/提问事件可来自子会话（`root_session_id` 匹配即可），其余瞬态事件限定根会话。
        let matches_session = match event {
            LiveEvent::ApprovalRequested(req) => req.root_session_id == self.root_session_id,
            LiveEvent::QuestionRequested(req) => req.root_session_id == self.root_session_id,
            LiveEvent::InteractionResolved { .. } => true,
            _ => session_id == self.root_session_id,
        };
        if !matches_session {
            return false;
        }

        if let LiveEvent::Diagnostic(d) = event
            && self.run_id.is_some()
            && d.run_id() != self.run_id
        {
            return false;
        }
        let now_ms = Utc::now().timestamp_millis();
        match event {
            LiveEvent::Status(status) => {
                self.phase = match status {
                    AgentStatus::Idle => self.phase,
                    AgentStatus::Thinking => MonitorPhase::Thinking,
                    AgentStatus::RunningTools => MonitorPhase::RunningTools,
                    AgentStatus::WaitingUser => MonitorPhase::WaitingApproval,
                    AgentStatus::Compacting => MonitorPhase::Compacting,
                    AgentStatus::Sleeping => MonitorPhase::Sleeping,
                };
                self.source = DataSource::Live;
                self.last_progress_at_ms = Some(now_ms);
            }
            LiveEvent::Reset => {
                // 只清除当前步的临时流式统计，不清空历史活动或前序步骤。
                self.step_tokens = 0;
                self.throughput_tps = None;
                self.waiting.retain(|w| !matches!(w, WaitTarget::ModelRetry { .. }));
            }
            LiveEvent::Retrying { attempt, delay_ms, .. } => {
                // 旧客户端仍接收 Retrying，不能重复计入结构化退避。
                if self.activities.back().is_some_and(|a| {
                    a.kind == ActivityKind::Backoff && a.attempt == Some(*attempt) && a.state == ActivityState::Waiting
                }) {
                    return false;
                }
                self.anomalies = self.anomalies.saturating_add(1);
                self.waiting.retain(|w| !matches!(w, WaitTarget::ModelRetry { .. }));
                self.waiting.push(WaitTarget::ModelRetry { attempt: *attempt, delay_ms: *delay_ms });
                self.push_activity(MonitorActivity {
                    id: 0,
                    parent_id: None,
                    session_id: session_id.to_owned(),
                    run_id: event_run_id.or(self.run_id),
                    kind: ActivityKind::Backoff,
                    label: ::djg_l10n::t!("退避重试").to_owned(),
                    call_id: None,
                    request_id: None,
                    step_index: Some(self.step_index),
                    attempt: Some(*attempt),
                    state: ActivityState::Retrying,
                    started_at_ms: now_ms,
                    duration_ms: Some(*delay_ms),
                    ttft_ms: None,
                    exec_ms: None,
                    wait_commit_ms: None,
                    wait_reason: None,
                    seq: None,
                    failure: None,
                });
                self.last_progress_at_ms = Some(now_ms);
            }
            LiveEvent::Throughput { tps, tokens } => {
                self.throughput_tps = Some((*tps).max(0.).round() as u32);
                self.step_tokens = *tokens;
                self.last_progress_at_ms = Some(now_ms);
            }
            LiveEvent::ApprovalRequested(req) => {
                self.phase = MonitorPhase::WaitingApproval;
                if !self
                    .waiting
                    .iter()
                    .any(|w| matches!(w, WaitTarget::Approval { interaction_id, .. } if interaction_id == &req.id))
                {
                    self.waiting.push(WaitTarget::Approval {
                        interaction_id: req.id.clone(),
                        session_id: req.session_id.clone(),
                        call_id: req.call_id.clone(),
                        tool: req.tool.clone(),
                    });
                }
                self.last_progress_at_ms = Some(now_ms);
            }
            LiveEvent::QuestionRequested(req) => {
                self.phase = MonitorPhase::WaitingAnswer;
                if !self
                    .waiting
                    .iter()
                    .any(|w| matches!(w, WaitTarget::Question { interaction_id, .. } if interaction_id == &req.id))
                {
                    self.waiting.push(WaitTarget::Question {
                        interaction_id: req.id.clone(),
                        session_id: req.session_id.clone(),
                        call_id: req.call_id.clone(),
                    });
                }
                self.last_progress_at_ms = Some(now_ms);
            }
            LiveEvent::InteractionResolved { id } => {
                self.waiting.retain(|w| match w {
                    WaitTarget::Approval { interaction_id, .. } | WaitTarget::Question { interaction_id, .. } => {
                        interaction_id != id
                    }
                    _ => true,
                });
                self.last_progress_at_ms = Some(now_ms);
            }
            LiveEvent::RunControlChanged | LiveEvent::JobsChanged => {
                self.needs_resnapshot = true;
                self.last_progress_at_ms = Some(now_ms);
            }
            LiveEvent::Diagnostic(diag) => {
                self.apply_diagnostic(session_id, diag, now_ms);
                self.source = DataSource::Live;
                self.last_progress_at_ms = Some(now_ms);
            }
            // 不为监控复制逐 Token 文本或工具输出正文。
            LiveEvent::TextDelta(_)
            | LiveEvent::ReasoningDelta(_)
            | LiveEvent::ToolArgs { .. }
            | LiveEvent::ToolProgress { .. }
            | LiveEvent::ToolDisplay { .. } => {
                self.last_progress_at_ms = Some(now_ms);
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::FinishReason;
    use crate::interaction::{ApprovalRequest, QuestionRequest, Risk};
    use crate::tool::ToolKind;

    fn base_facts() -> RunFacts {
        RunFacts {
            owner: RunOwner::ThisProcess,
            live: Some(LiveFacts { control: RunControl::Running, busy: true, queue_paused: false }),
            approvals: 0,
            questions: 0,
            background: false,
            queued: 0,
            idle_queue_paused: false,
            save_failed: false,
            latest: Some(Some(RunStatus::Running)),
        }
    }

    #[test]
    fn classify_phase_covers_all_required_states() {
        let mut f = base_facts();
        assert_eq!(classify_phase(&f, AgentStatus::Thinking), MonitorPhase::Thinking);
        assert_eq!(classify_phase(&f, AgentStatus::RunningTools), MonitorPhase::RunningTools);
        assert_eq!(classify_phase(&f, AgentStatus::Compacting), MonitorPhase::Compacting);
        assert_eq!(classify_phase(&f, AgentStatus::Sleeping), MonitorPhase::Sleeping);

        f.approvals = 1;
        assert_eq!(classify_phase(&f, AgentStatus::RunningTools), MonitorPhase::WaitingApproval);
        f.approvals = 0;
        f.questions = 1;
        assert_eq!(classify_phase(&f, AgentStatus::RunningTools), MonitorPhase::WaitingAnswer);

        f.questions = 0;
        f.live = Some(LiveFacts { control: RunControl::PauseRequested, busy: true, queue_paused: false });
        assert_eq!(classify_phase(&f, AgentStatus::RunningTools), MonitorPhase::PauseRequested);
        f.live = Some(LiveFacts { control: RunControl::Paused, busy: false, queue_paused: false });
        assert_eq!(classify_phase(&f, AgentStatus::Idle), MonitorPhase::Paused);
        f.live = Some(LiveFacts { control: RunControl::Stopping, busy: true, queue_paused: false });
        assert_eq!(classify_phase(&f, AgentStatus::RunningTools), MonitorPhase::Stopping);

        f.live = None;
        f.latest = Some(Some(RunStatus::Done));
        assert_eq!(classify_phase(&f, AgentStatus::Idle), MonitorPhase::Done);
        f.latest = Some(Some(RunStatus::Failed));
        assert_eq!(classify_phase(&f, AgentStatus::Idle), MonitorPhase::Failed);
        f.latest = Some(Some(RunStatus::Interrupted));
        assert_eq!(classify_phase(&f, AgentStatus::Idle), MonitorPhase::Interrupted);
        f.latest = Some(None);
        assert_eq!(classify_phase(&f, AgentStatus::Idle), MonitorPhase::Unverified);
        f.latest = None;
        assert_eq!(classify_phase(&f, AgentStatus::Idle), MonitorPhase::Idle);
    }

    #[test]
    fn tracker_deduplicates_boundary_events_and_isolates_runs() {
        let run_a = Uuid::new_v4();
        let run_b = Uuid::new_v4();
        let mut t = DiagnosticTracker::new("s1", Some(run_a), 16);
        let snap = RunDiagnosticSnapshot::from_facts(DiagnosticFacts {
            root_session_id: "s1".into(),
            session_title: "demo".into(),
            project: None,
            owner: RunOwner::ThisProcess,
            snapshot: Some(&RunSnapshot {
                run_id: run_a,
                control: RunControl::Running,
                revision: 1,
                status: AgentStatus::Thinking,
                queued: 0,
                queue_paused: false,
            }),
            status: AgentStatus::Thinking,
            pending: &[],
            jobs: &[],
            latest: None,
            last_seq: 5,
            save_failed: false,
        });
        t.attach_snapshot(&snap);

        let ev_old = SessionEvent {
            seq: 5,
            ts: Utc::now(),
            run_id: Some(run_a),
            kind: EventKind::AssistantMessage {
                text: "secret".into(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: None,
                finish: FinishReason::Stop,
                model: None,
                provider_data: None,
                timing: None,
            },
        };
        assert!(!t.apply_session_event("s1", &ev_old), "boundary seq must not double count");

        let ev_other_run = SessionEvent { seq: 6, run_id: Some(run_b), ..ev_old.clone() };
        assert!(!t.apply_session_event("s1", &ev_other_run), "other run must be ignored");

        let ev_other_session = SessionEvent { seq: 6, ..ev_old.clone() };
        assert!(!t.apply_session_event("s2", &ev_other_session), "other session must be ignored");

        let ev_new = SessionEvent { seq: 6, ..ev_old };
        assert!(t.apply_session_event("s1", &ev_new));
        assert_eq!(t.step_index(), 1);
        assert_eq!(t.activity_count(), 1);
    }

    #[test]
    fn reset_only_clears_current_step_transient_stats() {
        let run = Uuid::new_v4();
        let mut t = DiagnosticTracker::new("s1", Some(run), 16);
        t.apply_live_event("s1", Some(run), &LiveEvent::Throughput { tps: 42.3, tokens: 120 });
        t.apply_live_event("s1", Some(run), &LiveEvent::Retrying { attempt: 1, delay_ms: 1500, message: "429".into() });
        assert_eq!(t.throughput_tps(), Some(42));
        assert_eq!(t.step_tokens(), 120);
        assert_eq!(t.activity_count(), 1);

        t.apply_live_event("s1", Some(run), &LiveEvent::Reset);
        assert_eq!(t.throughput_tps(), None);
        assert_eq!(t.step_tokens(), 0);
        assert_eq!(t.activity_count(), 1, "history activity must remain after Reset");
        assert!(t.waiting().is_empty(), "retry wait cleared on Reset");
    }

    #[test]
    fn tracker_tracks_child_approval_and_bounds_buffer() {
        let run = Uuid::new_v4();
        let mut t = DiagnosticTracker::new("root", Some(run), 3);
        let req = ApprovalRequest {
            id: "int-1".into(),
            session_id: "child-1".into(),
            root_session_id: "root".into(),
            call_id: "c1".into(),
            tool: "edit".into(),
            tool_kind: ToolKind::Edit,
            summary: "edit file".into(),
            detail: None,
            paths: Vec::new(),
            reason: "needs approval".into(),
            risk: Risk::Normal,
            scope_label: None,
            policy_revision: 1,
            args_digest: String::new(),
            restore: None,
        };
        assert!(t.apply_live_event("child-1", Some(run), &LiveEvent::ApprovalRequested(req)));
        assert_eq!(t.phase(), MonitorPhase::WaitingApproval);
        assert_eq!(t.waiting().len(), 1);

        let q = QuestionRequest {
            id: "q-1".into(),
            session_id: "child-1".into(),
            root_session_id: "root".into(),
            call_id: "c2".into(),
            items: Vec::new(),
            preview: None,
        };
        assert!(t.apply_live_event("child-1", Some(run), &LiveEvent::QuestionRequested(q)));
        assert_eq!(t.waiting().len(), 2);

        assert!(t.apply_live_event("root", Some(run), &LiveEvent::InteractionResolved { id: "int-1".into() }));
        assert_eq!(t.waiting().len(), 1);

        // 超过上限 3 后应丢弃旧条目并累加 dropped_activities
        for seq in 1..=6 {
            let ev = SessionEvent {
                seq,
                ts: Utc::now(),
                run_id: Some(run),
                kind: EventKind::Compaction {
                    summary: String::new(),
                    first_kept_seq: 0,
                    tokens_before: 100,
                    tokens_after: Some(50),
                    native: None,
                    protected_user_seq: None,
                    pruned_outputs: Default::default(),
                },
            };
            t.apply_session_event("root", &ev);
        }
        assert_eq!(t.activity_count(), 3);
        assert_eq!(t.dropped_activities(), 3);
    }

    #[test]
    fn tracker_separates_model_attempts_backoff_and_tool_wait_commit() {
        let run = Uuid::new_v4();
        let mut t = DiagnosticTracker::new("s1", Some(run), 32);

        // H04：一个逻辑步骤内，首次限流 + 退避 + 第二次成功
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ModelAttemptStarted {
                run_id: Some(run),
                attempt: 1,
                request_id: "req-1".into(),
            }),
        );
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ModelAttemptEnded {
                run_id: Some(run),
                request_id: "req-1".into(),
                duration_ms: 800,
                state: ActivityState::Retrying,
                failure: Some(FailureKind::RateLimit),
            }),
        );
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::BackoffStarted { run_id: Some(run), attempt: 2, delay_ms: 2000 }),
        );
        assert!(!t.apply_live_event(
            "s1",
            None,
            &LiveEvent::Retrying { attempt: 2, delay_ms: 2000, message: String::new() }
        ));
        assert!(!t.apply_live_event(
            "s1",
            None,
            &LiveEvent::Diagnostic(DiagnosticEvent::BackoffStarted {
                run_id: Some(Uuid::new_v4()),
                attempt: 5,
                delay_ms: 1
            })
        ));
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ModelAttemptStarted {
                run_id: Some(run),
                attempt: 2,
                request_id: "req-2".into(),
            }),
        );
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ModelFirstChunk {
                run_id: Some(run),
                request_id: "req-2".into(),
                ttft_ms: 350,
            }),
        );
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ModelAttemptEnded {
                run_id: Some(run),
                request_id: "req-2".into(),
                duration_ms: 1400,
                state: ActivityState::Done,
                failure: None,
            }),
        );

        assert!(!t.waiting().iter().any(|w| matches!(w, WaitTarget::ModelRetry { .. })));
        let attempts: Vec<_> = t.activities().filter(|a| a.kind == ActivityKind::ModelAttempt).collect();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].request_id.as_deref(), Some("req-1"));
        assert_eq!(attempts[0].state, ActivityState::Retrying);
        assert_eq!(attempts[1].request_id.as_deref(), Some("req-2"));
        assert_eq!(attempts[1].ttft_ms, Some(350));
        assert_eq!(attempts[1].state, ActivityState::Done);
        assert_eq!(t.activities().filter(|a| a.kind == ActivityKind::Backoff).count(), 1);

        // H05：#2 先于 #1 执行完成，拆分 exec_ms 与 wait_commit_ms
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ToolDispatched {
                run_id: Some(run),
                call_id: "c2".into(),
                tool: "read".into(),
                batch_index: 1,
            }),
        );
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ToolExecuted {
                run_id: Some(run),
                call_id: "c2".into(),
                tool: "read".into(),
                exec_ms: 1000,
                failed: false,
            }),
        );
        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ToolWaiting {
                run_id: Some(run),
                call_id: "c2".into(),
                tool: "read".into(),
                reason: ToolWaitReason::OrderCommit { blocker_call_id: "c1".into() },
            }),
        );
        let mid = t.activities().find(|a| a.call_id.as_deref() == Some("c2")).unwrap();
        assert_eq!(mid.exec_ms, Some(1000));
        assert_eq!(mid.wait_reason, Some(ToolWaitReason::OrderCommit { blocker_call_id: "c1".into() }));

        t.apply_live_event(
            "s1",
            Some(run),
            &LiveEvent::Diagnostic(DiagnosticEvent::ToolCommitted {
                run_id: Some(run),
                call_id: "c2".into(),
                tool: "read".into(),
                wait_commit_ms: 8000,
                total_ms: 9000,
                failed: false,
            }),
        );
        let done = t.activities().find(|a| a.call_id.as_deref() == Some("c2")).unwrap();
        assert_eq!(done.exec_ms, Some(1000));
        assert_eq!(done.wait_commit_ms, Some(8000));
        assert_eq!(done.duration_ms, Some(9000));
        assert_eq!(done.state, ActivityState::Done);
        assert_eq!(done.wait_reason, None);
    }

    #[test]
    fn redacted_summary_aliases_ids_and_strips_sensitive_markers() {
        let run = Uuid::new_v4();
        let mut t = DiagnosticTracker::new("SECRET_SESSION_PATH", Some(run), 16);
        let events = vec![
            SessionEvent {
                seq: 1,
                ts: Utc::now(),
                run_id: Some(run),
                kind: EventKind::ToolCall {
                    call_id: "SECRET_CALL_ID".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command": "SECRET_CMD", "auth": "SECRET_TOKEN"}),
                    tool_kind: ToolKind::Execute,
                    summary: "SECRET_SUMMARY".into(),
                },
            },
            SessionEvent {
                seq: 2,
                ts: Utc::now(),
                run_id: Some(run),
                kind: EventKind::ToolResult {
                    call_id: "SECRET_CALL_ID".into(),
                    name: "bash".into(),
                    content: "SECRET_OUTPUT".into(),
                    is_error: false,
                    status: None,
                    display: None,
                    duration_ms: 42,
                    images: Vec::new(),
                },
            },
        ];
        assert_eq!(t.seed_from_history("SECRET_SESSION_PATH", &events), 2);
        // 再次补读同一批历史必须去重，不重复计数
        assert_eq!(t.seed_from_history("SECRET_SESSION_PATH", &events), 0);
        assert_eq!(t.source(), DataSource::HistoryOnly);

        let json = t.build_redacted_summary(None).to_json_pretty();
        for marker in
            ["SECRET_SESSION_PATH", "SECRET_CALL_ID", "SECRET_CMD", "SECRET_TOKEN", "SECRET_SUMMARY", "SECRET_OUTPUT"]
        {
            assert!(!json.contains(marker), "redacted summary leaked {marker}");
        }
        assert!(json.contains("\"sess-1\""));
        assert!(json.contains("\"call-1\""));
        assert!(json.contains("\"history_only\""));
    }

    #[test]
    fn stress_100k_deltas_and_10k_activities_stays_bounded() {
        let run = Uuid::new_v4();
        let mut t = DiagnosticTracker::new("s1", Some(run), DEFAULT_ACTIVITY_CAPACITY);
        for i in 0..100_000_u64 {
            t.apply_live_event("s1", Some(run), &LiveEvent::Throughput { tps: 50.0, tokens: i });
        }
        assert_eq!(t.activity_count(), 0, "streaming throughput deltas must not bloat activity list");

        for seq in 1..=10_000_u64 {
            let ev = SessionEvent {
                seq,
                ts: Utc::now(),
                run_id: Some(run),
                kind: EventKind::Compaction {
                    summary: String::new(),
                    first_kept_seq: 0,
                    tokens_before: 100,
                    tokens_after: Some(50),
                    native: None,
                    protected_user_seq: None,
                    pruned_outputs: Default::default(),
                },
            };
            t.apply_session_event("s1", &ev);
        }
        assert_eq!(t.activity_count(), DEFAULT_ACTIVITY_CAPACITY);
        assert_eq!(t.dropped_activities(), 10_000 - DEFAULT_ACTIVITY_CAPACITY as u64);

        t.mark_gap(5);
        assert!(t.needs_resnapshot());
        assert!(
            matches!(t.source(), DataSource::Gap { missed } if missed == 10_005 - DEFAULT_ACTIVITY_CAPACITY as u64)
        );
    }
}
