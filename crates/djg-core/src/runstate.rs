//! 任务中心怎样给一次运行定状态、怎样把它的过程折成一份结果摘要。
//!
//! 只做纯计算：输入是此刻能确认的事实（引擎的运行快照、待处理的交互、持久化的终态），
//! 输出是给用户看的状态；界面不再自己拼一堆 if。优先级就是方案 5.2 的那张表，从上往下第一条命中的为准。

use uuid::Uuid;

use crate::control::{RunControl, RunOwner};
use crate::event::{ApprovalOutcome, EventKind, SessionEvent};
use crate::failure::FailureKind;
use crate::message::Usage;
use crate::schedule::RunStatus;
use crate::tool::{ToolDisplay, ToolKind};

/// 本进程里这次运行此刻的样子。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LiveFacts {
    pub control: RunControl,
    /// 模型、工具、压缩或子任务有一个还在做。
    pub busy: bool,
    /// 队列暂停：当前这一轮照常做完，下一条不自动开始。
    pub queue_paused: bool,
}

/// 判断状态要用到的全部事实。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunFacts {
    pub owner: RunOwner,
    /// 本进程没有在跑的运行时为空。
    pub live: Option<LiveFacts>,
    /// 等你批准的操作数、等你回答的问题数（含子会话发起的）。
    pub approvals: usize,
    pub questions: usize,
    /// 这次运行关联的后台命令还没结束：顶层 Agent 空闲不代表已经做完。
    pub background: bool,
    /// 还没开始的用户输入数。
    pub queued: usize,
    /// 没有进行中的运行，但排着的消息被暂停着（「停止本次」之后，或重启后恢复的队列）：
    /// 它们不会自己开始，要用户点继续。有进行中的运行时看 `LiveFacts::queue_paused`。
    pub idle_queue_paused: bool,
    /// 会话没能存盘，或来源已损坏。
    pub save_failed: bool,
    /// 持久化的最近一次运行：`None` 是还没有运行记录，`Some(None)` 是只有开始记录、没有终态。
    pub latest: Option<Option<RunStatus>>,
}

/// 一次运行此刻对用户显示的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RunState {
    Stopping,
    Pausing,
    WaitingApproval,
    WaitingAnswer,
    Paused,
    QueuePaused,
    Running,
    Queued,
    Done,
    Failed,
    Interrupted,
    /// 定时任务到点没有运行（上一次还没做完、没有权限……）。
    Skipped,
    /// 只有开始记录，重启后无法确认结局：保留证据，人工确认后才能发起新尝试。
    Unverified,
    /// 还没有运行过。
    Idle,
}

impl RunState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stopping => ::djg_l10n::t!("停止中"),
            Self::Pausing => ::djg_l10n::t!("暂停中"),
            Self::WaitingApproval => ::djg_l10n::t!("等待审批"),
            Self::WaitingAnswer => ::djg_l10n::t!("等待回答"),
            Self::Paused => ::djg_l10n::t!("已暂停"),
            Self::QueuePaused => ::djg_l10n::t!("队列暂停"),
            Self::Running => ::djg_l10n::t!("正在执行"),
            Self::Queued => ::djg_l10n::t!("排队中"),
            Self::Done => ::djg_l10n::t!("已完成"),
            Self::Failed => ::djg_l10n::t!("已失败"),
            Self::Interrupted => ::djg_l10n::t!("已中断"),
            Self::Skipped => ::djg_l10n::t!("已跳过"),
            Self::Unverified => ::djg_l10n::t!("待核对"),
            Self::Idle => ::djg_l10n::t!("尚无运行"),
        }
    }

    /// 列表里的先后：要你处理的最前，其次还在动的，再往后是排队和已经结束的（结束的按时间）。
    pub fn rank(self) -> u8 {
        match self {
            Self::WaitingApproval | Self::WaitingAnswer => 0,
            Self::Stopping | Self::Pausing | Self::Paused | Self::QueuePaused => 1,
            Self::Running => 2,
            Self::Queued => 3,
            _ => 4,
        }
    }

    /// 还没有结局：在跑、等着、暂停着或排着队。
    pub fn is_open(self) -> bool {
        self.rank() <= 3
    }

    /// 要用户动手（审批、回答）。
    pub fn needs_you(self) -> bool {
        matches!(self, Self::WaitingApproval | Self::WaitingAnswer)
    }

    pub fn is_finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Interrupted | Self::Skipped)
    }
}

/// 状态之外的提醒：不改变「它在做什么」，但决定能不能再写。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overlay {
    None,
    /// 没能存盘或来源损坏：不开放新的写操作。
    Unsaved,
    /// 写入权在别的进程手里：只能看。
    ReadOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunView {
    pub state: RunState,
    pub overlay: Overlay,
    /// 队列被暂停了（当前这一轮可能仍在跑）。
    pub queue_paused: bool,
}

/// 按方案 5.2 的优先级，从事实得出状态。
pub fn classify(f: &RunFacts) -> RunView {
    let overlay = if f.save_failed {
        Overlay::Unsaved
    } else if f.owner == RunOwner::OtherProcess {
        Overlay::ReadOnly
    } else {
        Overlay::None
    };
    let busy = f.live.is_some_and(|l| l.busy) || f.background;
    let queue_paused = f.live.is_some_and(|l| l.queue_paused) || (f.idle_queue_paused && f.queued > 0);
    let control = f.live.map(|l| l.control);
    let persisted_open = matches!(f.latest, Some(None) | Some(Some(RunStatus::Running)));

    let state = if control == Some(RunControl::Stopping) {
        RunState::Stopping
    } else if control == Some(RunControl::PauseRequested) {
        RunState::Pausing
    } else if f.approvals > 0 {
        RunState::WaitingApproval
    } else if f.questions > 0 {
        RunState::WaitingAnswer
    } else if control == Some(RunControl::Paused) {
        RunState::Paused
    } else if queue_paused && !busy {
        RunState::QueuePaused
    } else if busy {
        RunState::Running
    } else if f.owner == RunOwner::OtherProcess && persisted_open {
        // 别的进程握着写锁、这次运行又没有终态：它多半还在那边跑，只是我们不能控制
        RunState::Running
    } else if f.queued > 0 {
        RunState::Queued
    } else {
        match f.latest {
            Some(Some(RunStatus::Done)) => RunState::Done,
            Some(Some(RunStatus::Failed)) => RunState::Failed,
            Some(Some(RunStatus::Interrupted)) => RunState::Interrupted,
            Some(_) => RunState::Unverified,
            None => RunState::Idle,
        }
    };
    RunView { state, overlay, queue_paused }
}

// ---- 结果摘要 ---------------------------------------------------------------------------------

/// 一条实际执行过的命令。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandRun {
    pub seq: u64,
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    /// 退出码非零，或工具自己报了错。
    pub failed: bool,
}

/// 一个文件在这次运行里的改动（同一个文件的多次编辑合并）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub seq: u64,
    pub path: String,
    pub added: u32,
    pub removed: u32,
    pub edits: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subtask {
    pub seq: u64,
    pub session_id: String,
    pub title: String,
    pub failed: bool,
}

/// 发出了调用却没有记录到结果的工具：状态不明，不能当作成功，也不能当作没发生。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownCall {
    pub seq: u64,
    pub tool: String,
    pub summary: String,
}

/// 一次运行的结果摘要。全部来自事件日志里已经落盘的事实，不调用模型。
#[derive(Clone, Debug, Default)]
pub struct RunDigest {
    pub run_id: Option<Uuid>,
    pub first_seq: u64,
    pub last_seq: u64,
    /// 最后一段助手文字（模型自己的说法，只是一条证据）。
    pub reply: String,
    pub reply_seq: Option<u64>,
    pub commands: Vec<CommandRun>,
    /// 发出过几次执行命令的调用（不论有没有带回命令的详情；被挡下的也算）。
    pub command_calls: u32,
    pub files: Vec<FileChange>,
    pub subtasks: Vec<Subtask>,
    pub unknown: Vec<UnknownCall>,
    pub usage: Usage,
    /// 模型来回了几步。
    pub steps: u32,
    pub denied: u32,
    /// 因为这个系统没有命令沙箱而被挡下的命令数。
    pub platform_blocked: u32,
    /// 做过改文件、操作电脑、调用外部（MCP）服务这类有副作用的调用；命令另算，因为单看命令名判断不了。
    pub wrote: bool,
    pub status: Option<RunStatus>,
    pub message: String,
    pub failure: Option<FailureKind>,
    pub finished_seq: Option<u64>,
}

impl RunDigest {
    /// 失败的命令数。
    pub fn failed_commands(&self) -> usize {
        self.commands.iter().filter(|c| c.failed).count()
    }

    /// 这次运行没有任何已知的副作用：没改文件、没操作电脑、没跑过命令、没有状态不明的调用。
    /// 命令一律不算「只读」（模型说它是检查、命令名像检查都不足以判定）。
    pub fn proven_read_only(&self) -> bool {
        !self.wrote && self.commands.is_empty() && self.command_calls == 0 && self.unknown.is_empty()
    }
}

/// 把一个会话里属于 `run_id` 的事件折成摘要。事件按序号排好；别的运行的事件一律不碰。
///
/// 旧会话日志里只有一次运行的开头（用户消息）和结局（`TurnFinished`）带运行编号，中间的回复、调用、结果都没有：
/// 按序号往下走，开头之后、结局（或下一次运行的开头）之前没有编号的事件，都归这一次运行。
pub fn digest(run_id: Uuid, events: &[SessionEvent]) -> RunDigest {
    fold(Some(run_id), events)
}

/// 把整个会话折成摘要：定时任务开出来的会话只有它自己那一次运行，不必再按运行编号筛。
pub fn digest_session(events: &[SessionEvent]) -> RunDigest {
    fold(None, events)
}

/// 命令沙箱用不了时工具给的回答；定时任务在没有沙箱的系统上碰到它，就是「平台不支持这项检查」。
fn is_platform_denial(content: &str) -> bool {
    content == ::djg_l10n::t!("命令沙箱不可用，已阻止执行。")
}

fn fold(run: Option<Uuid>, events: &[SessionEvent]) -> RunDigest {
    let mut fold = SessionFold::start(run);
    for event in events {
        fold.push(event);
    }
    fold.finish()
}

/// 边读边折的摘要：事件一次给一个（[`Self::push`]），最后 [`Self::finish`] 取结果。
/// 整个会话都在内存里时用 [`digest`] / [`digest_session`] 就行；要回看一个没加载的会话时用这个，
/// 边从磁盘读边折，不必先把整份日志读进来。
pub struct SessionFold {
    run: Option<Uuid>,
    d: RunDigest,
    calls: Vec<(u64, String, String, String)>, // (seq, call_id, name, summary)
    answered: std::collections::HashSet<String>,
    first: bool,
    /// 眼下走到哪一次运行里：从它的开头（不是插话）起，到它的结局为止
    current: Option<Uuid>,
}

impl SessionFold {
    pub fn new() -> Self {
        Self::default()
    }

    /// 只折属于 `run` 的事件；`None` 是整个会话。
    fn start(run: Option<Uuid>) -> Self {
        Self {
            run,
            d: RunDigest { run_id: run, ..RunDigest::default() },
            calls: Vec::new(),
            answered: std::collections::HashSet::new(),
            first: true,
            current: None,
        }
    }

    /// 再折进去一个事件；要按序号从小到大给。
    pub fn push(&mut self, event: &SessionEvent) {
        let Self { run, d, calls, answered, first, current } = self;
        if let (EventKind::UserMessage { injected: false, .. }, Some(id)) = (&event.kind, event.run_id) {
            *current = Some(id);
        }
        let owner = event.run_id.or(*current);
        if matches!(event.kind, EventKind::TurnFinished { .. }) {
            *current = None;
        }
        if run.is_some_and(|run| owner != Some(run)) {
            return;
        }
        if *first {
            d.first_seq = event.seq;
            *first = false;
        }
        d.last_seq = event.seq;
        match &event.kind {
            EventKind::AssistantMessage { text, usage, .. } => {
                d.steps += 1;
                if let Some(u) = usage {
                    d.usage.add(u);
                }
                if !text.trim().is_empty() {
                    d.reply = text.trim().to_owned();
                    d.reply_seq = Some(event.seq);
                }
            }
            EventKind::ToolCall { call_id, name, tool_kind, summary, .. } => {
                // 外部服务的工具有没有副作用，调用方说了不算（说明里的「只读」提示也是服务自己写的）
                if matches!(tool_kind, ToolKind::Edit | ToolKind::Computer | ToolKind::Browser | ToolKind::Mcp) {
                    d.wrote = true;
                }
                if *tool_kind == ToolKind::Execute {
                    d.command_calls += 1;
                }
                calls.push((event.seq, call_id.clone(), name.clone(), summary.clone()));
            }
            EventKind::ToolResult { call_id, is_error, status, display, duration_ms, content, .. } => {
                answered.insert(call_id.clone());
                if *is_error && is_platform_denial(content) {
                    d.platform_blocked += 1;
                }
                let failed = *is_error || matches!(status, Some(RunStatus::Failed | RunStatus::Interrupted));
                match display {
                    Some(ToolDisplay::Command { command, exit_code, .. }) => d.commands.push(CommandRun {
                        seq: event.seq,
                        command: command.clone(),
                        exit_code: *exit_code,
                        duration_ms: *duration_ms,
                        failed: failed || exit_code.is_some_and(|c| c != 0),
                    }),
                    Some(ToolDisplay::Diff { path, added, removed, .. }) => {
                        d.wrote = true;
                        match d.files.iter_mut().find(|f| f.path == *path) {
                            Some(file) => {
                                file.added += added;
                                file.removed += removed;
                                file.edits += 1;
                            }
                            None => d.files.push(FileChange {
                                seq: event.seq,
                                path: path.clone(),
                                added: *added,
                                removed: *removed,
                                edits: 1,
                            }),
                        }
                    }
                    Some(ToolDisplay::Subagent { session_id, title }) => d.subtasks.push(Subtask {
                        seq: event.seq,
                        session_id: session_id.clone(),
                        title: title.clone(),
                        failed,
                    }),
                    _ => {}
                }
            }
            EventKind::ApprovalResolved { outcome: ApprovalOutcome::Denied, .. } => d.denied += 1,
            EventKind::TurnFinished { status, message, failure } => {
                d.status = Some(*status);
                d.message.clone_from(message);
                d.failure = *failure;
                d.finished_seq = Some(event.seq);
            }
            _ => {}
        }
    }

    /// 事件都给完了，取摘要。
    pub fn finish(mut self) -> RunDigest {
        self.d.unknown = std::mem::take(&mut self.calls)
            .into_iter()
            .filter(|(_, call_id, ..)| !self.answered.contains(call_id))
            .map(|(seq, _, tool, summary)| UnknownCall { seq, tool, summary })
            .collect();
        self.d
    }
}

impl Default for SessionFold {
    fn default() -> Self {
        Self::start(None)
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;

    use super::*;
    use crate::event::FinishReason;

    fn facts() -> RunFacts {
        RunFacts {
            owner: RunOwner::ThisProcess,
            live: None,
            approvals: 0,
            questions: 0,
            background: false,
            queued: 0,
            idle_queue_paused: false,
            save_failed: false,
            latest: Some(Some(RunStatus::Done)),
        }
    }

    fn live(control: RunControl, busy: bool) -> Option<LiveFacts> {
        Some(LiveFacts { control, busy, queue_paused: false })
    }

    fn state(f: RunFacts) -> RunState {
        classify(&f).state
    }

    #[test]
    fn priority_follows_the_table_from_top_to_bottom() {
        // stopping beats waiting, waiting beats paused, paused beats running
        let mut f = facts();
        f.live = live(RunControl::Stopping, true);
        f.approvals = 2;
        assert_eq!(state(f), RunState::Stopping);

        f.live = live(RunControl::PauseRequested, true);
        assert_eq!(state(f), RunState::Pausing);

        f.live = live(RunControl::Paused, false);
        assert_eq!(state(f), RunState::WaitingApproval);

        f.approvals = 0;
        f.questions = 1;
        assert_eq!(state(f), RunState::WaitingAnswer);

        f.questions = 0;
        assert_eq!(state(f), RunState::Paused);

        f.live = live(RunControl::Running, true);
        assert_eq!(state(f), RunState::Running);

        f.live = None;
        f.background = true;
        assert_eq!(state(f), RunState::Running, "an idle top-level agent with a live background job is still running");

        f.background = false;
        f.queued = 1;
        assert_eq!(state(f), RunState::Queued);

        f.queued = 0;
        assert_eq!(state(f), RunState::Done);
    }

    #[test]
    fn queue_pause_only_shows_when_nothing_else_is_running() {
        let mut f = facts();
        f.live = Some(LiveFacts { control: RunControl::Running, busy: false, queue_paused: true });
        f.queued = 2;
        let view = classify(&f);
        assert_eq!(view.state, RunState::QueuePaused);
        assert!(view.queue_paused);

        f.live = Some(LiveFacts { control: RunControl::Running, busy: true, queue_paused: true });
        let view = classify(&f);
        assert_eq!(view.state, RunState::Running);
        assert!(view.queue_paused, "the current run keeps going but the paused queue stays visible");
    }

    #[test]
    fn a_paused_queue_with_nothing_running_does_not_look_like_it_is_about_to_start() {
        let mut f = facts();
        f.queued = 2;
        assert_eq!(state(f), RunState::Queued);

        // 停止本次之后：运行已经结束，排着的消息保留但被暂停
        f.idle_queue_paused = true;
        let view = classify(&f);
        assert_eq!(view.state, RunState::QueuePaused);
        assert!(view.queue_paused);

        // 没有排着的消息，就没有什么可暂停的
        f.queued = 0;
        let view = classify(&f);
        assert_eq!(view.state, RunState::Done);
        assert!(!view.queue_paused);
    }

    #[test]
    fn persisted_outcomes_map_one_to_one() {
        let mut f = facts();
        for (status, expected) in [
            (Some(RunStatus::Done), RunState::Done),
            (Some(RunStatus::Failed), RunState::Failed),
            (Some(RunStatus::Interrupted), RunState::Interrupted),
            (Some(RunStatus::Running), RunState::Unverified),
            (None, RunState::Unverified),
        ] {
            f.latest = Some(status);
            assert_eq!(state(f), expected);
        }
        f.latest = None;
        assert_eq!(state(f), RunState::Idle);
    }

    #[test]
    fn other_process_and_save_failure_overlay_the_real_state() {
        let mut f = facts();
        f.owner = RunOwner::OtherProcess;
        f.latest = Some(None);
        let view = classify(&f);
        assert_eq!(view.state, RunState::Running, "a run with no outcome that someone else holds is probably running");
        assert_eq!(view.overlay, Overlay::ReadOnly);

        f.latest = Some(Some(RunStatus::Done));
        assert_eq!(classify(&f).state, RunState::Done);

        f.owner = RunOwner::ThisProcess;
        f.save_failed = true;
        f.live = live(RunControl::Running, true);
        let view = classify(&f);
        assert_eq!(view.state, RunState::Running, "a failed save does not hide that the run is still going");
        assert_eq!(view.overlay, Overlay::Unsaved);
    }

    #[test]
    fn rank_puts_what_needs_you_first() {
        let order = [RunState::WaitingApproval, RunState::Paused, RunState::Running, RunState::Queued, RunState::Done];
        assert!(order.windows(2).all(|w| w[0].rank() < w[1].rank()));
        assert_eq!(RunState::Failed.rank(), RunState::Done.rank());
        assert!(RunState::Running.is_open() && !RunState::Done.is_open());
    }

    // ---- 摘要 ----

    fn event(seq: u64, run: Uuid, kind: EventKind) -> SessionEvent {
        SessionEvent { seq, ts: Utc::now(), run_id: Some(run), kind }
    }

    fn call(seq: u64, run: Uuid, id: &str, kind: ToolKind) -> SessionEvent {
        event(
            seq,
            run,
            EventKind::ToolCall {
                call_id: id.into(),
                name: "tool".into(),
                arguments: json!({}),
                tool_kind: kind,
                summary: format!("call {id}"),
            },
        )
    }

    fn result(seq: u64, run: Uuid, id: &str, display: Option<ToolDisplay>, is_error: bool) -> SessionEvent {
        event(
            seq,
            run,
            EventKind::ToolResult {
                call_id: id.into(),
                name: "tool".into(),
                content: String::new(),
                is_error,
                status: None,
                display,
                duration_ms: 12,
                images: Vec::new(),
            },
        )
    }

    fn reply(seq: u64, run: Uuid, text: &str) -> SessionEvent {
        event(
            seq,
            run,
            EventKind::AssistantMessage {
                text: text.into(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: Some(Usage { input_tokens: 100, output_tokens: 10, ..Usage::default() }),
                finish: FinishReason::Stop,
                model: None,
                provider_data: None,
                timing: None,
            },
        )
    }

    fn command(command: &str, exit_code: Option<i32>) -> ToolDisplay {
        ToolDisplay::Command { command: command.into(), output: String::new(), exit_code, truncated: false }
    }

    #[test]
    fn digest_collects_checks_changes_and_ignores_other_runs() {
        let (old, run) = (Uuid::new_v4(), Uuid::new_v4());
        let events = vec![
            reply(1, old, "old run reply"),
            call(2, run, "a", ToolKind::Execute),
            result(3, run, "a", Some(command("cargo test", Some(1))), false),
            call(4, run, "b", ToolKind::Edit),
            result(
                5,
                run,
                "b",
                Some(ToolDisplay::Diff {
                    path: "src/lib.rs".into(),
                    diff: String::new(),
                    added: 3,
                    removed: 1,
                    checkpoint: None,
                    unprotected: None,
                }),
                false,
            ),
            call(6, run, "c", ToolKind::Edit),
            result(
                7,
                run,
                "c",
                Some(ToolDisplay::Diff {
                    path: "src/lib.rs".into(),
                    diff: String::new(),
                    added: 2,
                    removed: 0,
                    checkpoint: None,
                    unprotected: None,
                }),
                false,
            ),
            call(8, run, "d", ToolKind::Execute),
            result(9, run, "d", Some(command("cargo test", Some(0))), false),
            reply(10, run, "all green"),
            event(
                11,
                run,
                EventKind::TurnFinished { status: RunStatus::Done, message: "all green".into(), failure: None },
            ),
        ];
        let d = digest(run, &events);
        assert_eq!(d.first_seq, 2);
        assert_eq!(d.last_seq, 11);
        assert_eq!(d.reply, "all green");
        assert_eq!(d.reply_seq, Some(10));
        assert_eq!(d.commands.len(), 2);
        assert!(d.commands[0].failed && !d.commands[1].failed);
        assert_eq!(d.failed_commands(), 1);
        assert_eq!(d.files.len(), 1, "edits to one file are merged");
        assert_eq!((d.files[0].added, d.files[0].removed, d.files[0].edits), (5, 1, 2));
        assert!(d.wrote);
        assert!(!d.proven_read_only());
        assert_eq!(d.usage.input_tokens, 100, "usage of other runs is not counted");
        assert_eq!(d.status, Some(RunStatus::Done));
        assert_eq!(d.finished_seq, Some(11));
        assert!(d.unknown.is_empty());
    }

    #[test]
    fn digest_reports_calls_without_a_result_as_unknown() {
        let run = Uuid::new_v4();
        let events = vec![
            call(1, run, "a", ToolKind::Read),
            result(2, run, "a", None, false),
            call(3, run, "b", ToolKind::Execute),
        ];
        let d = digest(run, &events);
        assert_eq!(d.unknown.len(), 1);
        assert_eq!(d.unknown[0].seq, 3);
        assert!(!d.proven_read_only(), "an unknown call may have had side effects");
        assert_eq!(d.status, None);
    }

    #[test]
    fn a_session_digest_covers_every_run_and_sees_platform_blocks() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut blocked = result(2, a, "x", None, true);
        if let EventKind::ToolResult { content, .. } = &mut blocked.kind {
            *content = ::djg_l10n::t!("命令沙箱不可用，已阻止执行。").to_owned();
        }
        let events = vec![call(1, a, "x", ToolKind::Execute), blocked, reply(3, b, "gave up")];
        let d = digest_session(&events);
        assert_eq!(d.platform_blocked, 1);
        assert_eq!(d.reply, "gave up");
        assert_eq!(digest(a, &events).platform_blocked, 1);
        assert_eq!(digest(b, &events).platform_blocked, 0, "other runs are not mixed in");
    }

    #[test]
    fn feeding_the_events_one_at_a_time_gives_the_same_digest() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let mut blocked = result(2, a, "x", None, true);
        if let EventKind::ToolResult { content, .. } = &mut blocked.kind {
            *content = ::djg_l10n::t!("命令沙箱不可用，已阻止执行。").to_owned();
        }
        let events = vec![
            call(1, a, "x", ToolKind::Execute),
            blocked,
            call(3, a, "y", ToolKind::Execute),
            result(4, a, "y", Some(command("ls", Some(0))), false),
            call(5, a, "z", ToolKind::Read),
            reply(6, b, "gave up"),
        ];
        let mut fold = SessionFold::new();
        for event in &events {
            fold.push(event);
        }
        let streamed = fold.finish();
        let whole = digest_session(&events);
        let shape = |d: &RunDigest| {
            (
                d.first_seq,
                d.last_seq,
                d.steps,
                d.command_calls,
                d.platform_blocked,
                d.wrote,
                d.reply.clone(),
                d.commands.clone(),
                d.unknown.clone(),
            )
        };
        assert_eq!(streamed.platform_blocked, 1);
        assert_eq!(streamed.unknown.len(), 1, "the read that never answered");
        assert_eq!(shape(&streamed), shape(&whole));
    }

    #[test]
    fn a_run_that_only_read_things_is_provably_read_only() {
        let run = Uuid::new_v4();
        let events = vec![call(1, run, "a", ToolKind::Read), result(2, run, "a", None, false), reply(3, run, "done")];
        assert!(digest(run, &events).proven_read_only());
        // 命令只要发出过就不算：哪怕没带回命令详情，也不能说它没动过什么
        let events =
            vec![call(1, run, "b", ToolKind::Execute), result(2, run, "b", None, false), reply(3, run, "done")];
        let d = digest(run, &events);
        assert!(d.commands.is_empty() && d.command_calls == 1);
        assert!(!d.proven_read_only());
    }

    #[test]
    fn an_external_mcp_tool_call_is_never_provably_read_only() {
        let run = Uuid::new_v4();
        let events = vec![call(1, run, "m", ToolKind::Mcp), result(2, run, "m", None, false), reply(3, run, "done")];
        let d = digest(run, &events);
        assert!(d.wrote, "an external tool may have changed something");
        assert!(!d.proven_read_only());
    }

    #[test]
    fn digest_counts_denials_and_subtask_failures() {
        let run = Uuid::new_v4();
        let events = vec![
            event(
                1,
                run,
                EventKind::ApprovalResolved {
                    call_id: "x".into(),
                    summary: String::new(),
                    outcome: ApprovalOutcome::Denied,
                    feedback: None,
                },
            ),
            call(2, run, "s", ToolKind::Agent),
            result(3, run, "s", Some(ToolDisplay::Subagent { session_id: "child".into(), title: "scan".into() }), true),
        ];
        let d = digest(run, &events);
        assert_eq!(d.denied, 1);
        assert_eq!(d.subtasks.len(), 1);
        assert!(d.subtasks[0].failed);
    }

    /// 真实的会话日志只有运行的开头和结局带编号，摘要要按先后顺序把中间的事件归给它们。
    #[test]
    fn digest_attributes_events_without_a_run_id_to_the_run_around_them() {
        let (first, crashed, second) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let bare = |mut e: SessionEvent| {
            e.run_id = None;
            e
        };
        let user = |seq, run, injected| {
            event(seq, run, EventKind::UserMessage { parts: Vec::new(), injected, queued_id: None, model: None })
        };
        let finished = |seq, run| {
            event(seq, run, EventKind::TurnFinished { status: RunStatus::Done, message: "ok".into(), failure: None })
        };
        let events = vec![
            user(1, first, false),
            bare(call(2, first, "a", ToolKind::Execute)),
            bare(result(3, first, "a", Some(command("cargo test", Some(0))), false)),
            bare(user(4, first, true)),
            bare(reply(5, first, "first done")),
            finished(6, first),
            // 结局之后的事件（改标题、提示）不归任何一次运行
            bare(event(7, first, EventKind::TitleChanged { title: "t".into(), locked: false })),
            user(8, crashed, false),
            bare(reply(9, crashed, "half way")),
            // 上一次没有结局，就被下一次运行的开头顶掉了
            user(10, second, false),
            bare(reply(11, second, "second done")),
            finished(12, second),
        ];
        let a = digest(first, &events);
        assert_eq!((a.first_seq, a.last_seq, a.finished_seq), (1, 6, Some(6)));
        assert_eq!((a.reply.as_str(), a.steps, a.commands.len()), ("first done", 1, 1));
        let c = digest(crashed, &events);
        assert_eq!((c.first_seq, c.last_seq, c.status), (8, 9, None));
        assert_eq!(c.reply, "half way");
        let b = digest(second, &events);
        assert_eq!((b.first_seq, b.last_seq), (10, 12));
        assert_eq!((b.reply.as_str(), b.steps, b.commands.len()), ("second done", 1, 0));
        assert_eq!(b.usage.input_tokens, 100, "only this run's usage is counted");
    }
}
