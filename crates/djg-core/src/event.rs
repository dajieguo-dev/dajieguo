use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::interaction::{ApprovalRequest, QuestionRequest};
use crate::llm::{ModelRef, ReasoningEffort};
use crate::message::{Part, StepTiming, ToolCall, Usage};
use crate::settings::{PermissionMode, SandboxMode};
use crate::tool::{ToolDisplay, ToolImage, ToolKind};

pub use djg_protocol::FinishReason;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}

/// 审批的最终结果（审计用）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOutcome {
    AllowedOnce,
    AllowedSession,
    AllowedAlways,
    Denied,
}

/// 追加写入的会话事件。字段一律 snake_case。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionEvent {
    pub seq: u64,
    pub ts: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<uuid::Uuid>,
    #[serde(flatten)]
    pub kind: EventKind,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    UserMessage {
        parts: Vec<Part>,
        /// 系统注入（后台任务完成通知等），不是用户亲手输入。
        #[serde(default)]
        injected: bool,
        /// 入队记录的编号。若事件已经落盘而队列快照尚未更新，恢复时据此去重。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queued_id: Option<u64>,
        /// 发送这一条时绑定的模型（旧会话或系统注入消息没有）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelRef>,
    },
    TurnFinished {
        status: crate::schedule::RunStatus,
        message: String,
        /// 失败的结构化原因；旧版本写下的记录没有。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<crate::FailureKind>,
    },
    AssistantMessage {
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tool_calls: Vec<ToolCall>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default)]
        finish: FinishReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelRef>,
        /// 模型服务要求原样回传的私有数据，见 `Message::provider_data`。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_data: Option<Value>,
        /// 这一步的首字延迟与生成时长（旧会话没有）。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timing: Option<StepTiming>,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
        tool_kind: ToolKind,
        summary: String,
    },
    ToolResult {
        call_id: String,
        name: String,
        content: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<crate::schedule::RunStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<ToolDisplay>,
        #[serde(default)]
        duration_ms: u64,
        /// 工具带回的图片（截图），文件在会话的 artifacts 目录里。
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ToolImage>,
    },
    ApprovalResolved {
        call_id: String,
        summary: String,
        outcome: ApprovalOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
    Compaction {
        summary: String,
        first_kept_seq: u64,
        #[serde(default)]
        tokens_before: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_after: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native: Option<crate::compaction::NativeCheckpoint>,
        /// 长单轮在完整工具批次间切开时，额外保留本轮用户输入的事件号。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protected_user_seq: Option<u64>,
        /// 旧工具结果已留在本会话附件中，按工具结果事件号替换为短引用。
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        pruned_outputs: std::collections::BTreeMap<u64, String>,
    },
    Notice {
        level: NoticeLevel,
        text: String,
    },
    SettingsChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<ModelRef>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<ReasoningEffort>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<PermissionMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox_mode: Option<SandboxMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_mode: Option<crate::settings::ToolMode>,
        /// 这次切换是任务路由做的：按哪条规则、选了谁、跳过了谁。手动切换没有这一项。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<crate::routing::RouteTrace>,
    },
    TitleChanged {
        title: String,
        /// 用户手改或模型生成后锁定，不再自动覆盖。
        #[serde(default)]
        locked: bool,
    },
    /// `/sleep` 延迟等待开始。
    SleepStarted {
        sleep_id: String,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        raw: String,
        wake_at: DateTime<Utc>,
        total_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queued_id: Option<u64>,
    },
    /// `/sleep` 延迟等待结束（自然到点、提前跳过或被取消）。
    SleepFinished {
        sleep_id: String,
        outcome: crate::sleep::SleepOutcome,
        elapsed_secs: u64,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AgentStatus {
    #[default]
    Idle,
    /// 等待模型输出。
    Thinking,
    RunningTools,
    /// 等待用户审批/回答。
    WaitingUser,
    Compacting,
    /// 正在执行 `/sleep` 延迟等待。
    Sleeping,
}

impl AgentStatus {
    pub fn is_busy(&self) -> bool {
        !matches!(self, AgentStatus::Idle)
    }
}

/// 瞬态事件：只推给 UI，不落盘。
#[derive(Clone, Debug)]
pub enum LiveEvent {
    Status(AgentStatus),
    /// 丢弃当前 step 已展示的流式内容（重试时）。
    Reset,
    TextDelta(String),
    ReasoningDelta(String),
    ToolArgs {
        index: usize,
        call_id: Option<String>,
        name: Option<String>,
        delta: String,
    },
    ToolProgress {
        call_id: String,
        chunk: String,
    },
    /// 工具在执行中提前给出的展示信息（如子 Agent 的会话 id）。
    ToolDisplay {
        call_id: String,
        display: ToolDisplay,
    },
    Retrying {
        attempt: u32,
        delay_ms: u64,
        message: String,
    },
    /// 这一步正在流出的速度：最近两秒里每秒生成多少 token（估算值），以及这一步到现在流出了多少。
    Throughput {
        tps: f32,
        tokens: u64,
    },
    ApprovalRequested(ApprovalRequest),
    QuestionRequested(QuestionRequest),
    InteractionResolved {
        id: String,
    },
    JobsChanged,
    RunControlChanged,
    /// 结构化运行诊断事件（低频，不含提示/参数/密钥）。
    Diagnostic(crate::diagnostics::DiagnosticEvent),
}

// Live 事件只在通道里搬运一次，拷贝比给每个 token 增量多一次堆分配便宜。
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum HarnessEvent {
    Session {
        session_id: String,
        event: Arc<SessionEvent>,
    },
    Live {
        session_id: String,
        event: LiveEvent,
    },
    /// 会话增删或元数据（标题/时间/设置）变化。
    SessionsChanged,
    /// 定时任务有变化：增删改、开始或结束一次运行。
    SchedulesChanged,
    /// 站内提醒有新增（审批、失败、预算、存储、汇总）：界面据此刷新未读数、必要时弹系统通知。
    NotesChanged,
    /// 一次多模型比较有了进展：某一路开始、出了新内容、结束或被取消。
    ComparisonChanged {
        id: String,
    },
}

/// 事件广播：每个订阅者一个带「单槽唤醒 + 相邻流式增量合并」的队列。
///
/// - 不再为每个 token 分片分配一个队列节点：相邻的 TextDelta / ReasoningDelta / ToolArgs / ToolProgress
///   直接追加到队尾节点已有的 String 里，Throughput 直接覆盖队尾最新值，顺序与最终内容完全不变。
/// - 唤醒通道容量为 1，消费者只在队列空时才睡眠；慢订阅者积压的是合并后的大块文本而非海量分片。
/// - 订阅者列表用 `RwLock` 读锁遍历（`Weak` 自动失效），生产者之间不争抢全局互斥锁。
pub struct Bus {
    inner: Arc<BusInner>,
}

struct BusInner {
    subs: Mutex<Vec<std::sync::Weak<Sub>>>,
}

impl Default for Bus {
    fn default() -> Self {
        Self { inner: Arc::new(BusInner { subs: Mutex::new(Vec::new()) }) }
    }
}

impl Clone for Bus {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

impl Drop for BusInner {
    fn drop(&mut self) {
        for weak in self.subs.get_mut().iter() {
            if let Some(sub) = weak.upgrade() {
                sub.wake_tx.close();
            }
        }
    }
}

struct Sub {
    queue: Mutex<std::collections::VecDeque<HarnessEvent>>,
    wake_tx: async_channel::Sender<()>,
    wake_rx: async_channel::Receiver<()>,
    skip_high_freq: bool,
    run: Option<crate::RunTarget>,
}

/// 订阅句柄（兼容原先 `async_channel::Receiver` 的 `recv` / `try_recv` / `recv_blocking` 用法）。
#[derive(Clone)]
pub struct BusReceiver {
    sub: Arc<Sub>,
}

impl Drop for Sub {
    fn drop(&mut self) {
        self.wake_tx.close();
    }
}

/// 高频流式增量在订阅队列里可以安全相邻合并（合并后消费方得到的文本/进度序列完全一致）。
fn merge_live_tail(queue: &mut std::collections::VecDeque<HarnessEvent>, ev: &HarnessEvent) -> bool {
    let Some(HarnessEvent::Live { session_id: sid, event: tail_ev }) = queue.back_mut() else { return false };
    let HarnessEvent::Live { session_id: new_sid, event: new_ev } = ev else { return false };
    if sid != new_sid {
        return false;
    }
    match (&mut *tail_ev, new_ev) {
        (LiveEvent::TextDelta(a), LiveEvent::TextDelta(b))
        | (LiveEvent::ReasoningDelta(a), LiveEvent::ReasoningDelta(b)) => {
            a.push_str(b);
            true
        }
        (
            LiveEvent::ToolArgs { index: ai, call_id: aid, name: an, delta: ad },
            LiveEvent::ToolArgs { index: bi, call_id: bid, name: bn, delta: bd },
        ) if ai == bi => {
            if aid.is_none() {
                *aid = bid.clone();
            }
            if an.is_none() {
                *an = bn.clone();
            }
            ad.push_str(bd);
            true
        }
        (
            LiveEvent::ToolProgress { call_id: ac, chunk: achunk },
            LiveEvent::ToolProgress { call_id: bc, chunk: bchunk },
        ) if ac == bc => {
            achunk.push_str(bchunk);
            true
        }
        (LiveEvent::Throughput { .. }, LiveEvent::Throughput { tps, tokens }) => {
            *tail_ev = LiveEvent::Throughput { tps: *tps, tokens: *tokens };
            true
        }
        _ => false,
    }
}

impl Bus {
    pub fn subscribe(&self) -> BusReceiver {
        self.subscribe_inner(false, None)
    }

    /// 只订阅低频与持久事件：跳过逐 token 的流式增量（给后台记账、记录器这类不关心文字片段的消费者用）。
    pub fn subscribe_low_freq(&self) -> BusReceiver {
        self.subscribe_inner(true, None)
    }

    /// 当前仍存活的订阅者数量（顺带清理已释放的弱引用）。
    pub fn subscriber_count(&self) -> usize {
        let mut subs = self.inner.subs.lock();
        subs.retain(|w| w.strong_count() > 0);
        subs.len()
    }

    pub(crate) fn subscribe_run(&self, target: &crate::RunTarget) -> BusReceiver {
        self.subscribe_inner(true, Some(target.clone()))
    }

    fn subscribe_inner(&self, skip_high_freq: bool, run: Option<crate::RunTarget>) -> BusReceiver {
        let (wake_tx, wake_rx) = async_channel::bounded(1);
        let sub = Arc::new(Sub {
            queue: Mutex::new(std::collections::VecDeque::new()),
            wake_tx,
            wake_rx,
            skip_high_freq,
            run,
        });
        self.inner.subs.lock().push(Arc::downgrade(&sub));
        BusReceiver { sub }
    }

    pub fn emit(&self, event: HarnessEvent) {
        self.emit_for_run(event, None);
    }

    pub(crate) fn emit_for_run(&self, event: HarnessEvent, root_run_id: Option<uuid::Uuid>) {
        let skip_high = matches!(
            &event,
            HarnessEvent::Live {
                event: LiveEvent::TextDelta(_)
                    | LiveEvent::ReasoningDelta(_)
                    | LiveEvent::ToolArgs { .. }
                    | LiveEvent::ToolProgress { .. }
                    | LiveEvent::Throughput { .. },
                ..
            }
        );
        let mut subs = self.inner.subs.lock();
        if subs.iter().any(|w| w.strong_count() == 0) {
            subs.retain(|w| w.strong_count() > 0);
        }
        for sub in subs.iter().filter_map(|w| w.upgrade()) {
            if sub.skip_high_freq && skip_high {
                continue;
            }
            if let Some(run) = &sub.run {
                let interaction_matches =
                    |root: &str| root == run.root_session_id && root_run_id.is_none_or(|id| id == run.run_id);
                let matched = match &event {
                    HarnessEvent::Session { session_id, event } => {
                        *session_id == run.root_session_id && event.run_id == Some(run.run_id)
                    }
                    HarnessEvent::Live { event: LiveEvent::ApprovalRequested(req), .. } => {
                        interaction_matches(&req.root_session_id)
                    }
                    HarnessEvent::Live { event: LiveEvent::QuestionRequested(req), .. } => {
                        interaction_matches(&req.root_session_id)
                    }
                    _ => false,
                };
                if !matched {
                    continue;
                }
            }
            {
                let mut q = sub.queue.lock();
                if merge_live_tail(&mut q, &event) {
                    drop(q);
                    let _ = sub.wake_tx.try_send(());
                    continue;
                }
                q.push_back(event.clone());
            }
            let _ = sub.wake_tx.try_send(());
        }
    }
}

impl BusReceiver {
    fn pop(&self) -> Option<HarnessEvent> {
        self.sub.queue.lock().pop_front()
    }

    pub async fn recv(&self) -> Result<HarnessEvent, async_channel::RecvError> {
        loop {
            if let Some(ev) = self.pop() {
                return Ok(ev);
            }
            match self.sub.wake_rx.recv().await {
                Ok(()) => {}
                Err(_) => {
                    // 唤醒端关闭后队列可能还有尾包；排空后再报关闭。
                    return self.pop().ok_or(async_channel::RecvError);
                }
            }
        }
    }

    pub fn recv_blocking(&self) -> Result<HarnessEvent, async_channel::RecvError> {
        loop {
            if let Some(ev) = self.pop() {
                return Ok(ev);
            }
            match self.sub.wake_rx.recv_blocking() {
                Ok(()) => {}
                Err(_) => return self.pop().ok_or(async_channel::RecvError),
            }
        }
    }

    pub fn try_recv(&self) -> Result<HarnessEvent, async_channel::TryRecvError> {
        // 先清掉陈旧唤醒记号再取队列：若生产者恰在清记号前推了事件，队列里能取到；若在清记号后推，生产者会补新记号。
        while self.sub.wake_rx.try_recv().is_ok() {}
        if let Some(ev) = self.pop() {
            return Ok(ev);
        }
        if self.sub.wake_rx.is_closed() {
            return Err(async_channel::TryRecvError::Closed);
        }
        Err(async_channel::TryRecvError::Empty)
    }
}

#[cfg(test)]
mod bus_tests {
    use super::*;

    #[test]
    fn 相邻流式增量合并保序且不丢内容_低频过滤() {
        let bus = Bus::default();
        let rx = bus.subscribe();
        let low = bus.subscribe_low_freq();
        for i in 0..100 {
            bus.emit(HarnessEvent::Live { session_id: "s".into(), event: LiveEvent::TextDelta(format!("w{i} ")) });
        }
        bus.emit(HarnessEvent::Live { session_id: "s".into(), event: LiveEvent::Status(AgentStatus::Thinking) });
        bus.emit(HarnessEvent::Live { session_id: "s".into(), event: LiveEvent::TextDelta("tail".into()) });
        let mut expected = String::new();
        for i in 0..100 {
            expected.push_str(&format!("w{i} "));
        }
        match rx.try_recv() {
            Ok(HarnessEvent::Live { event: LiveEvent::TextDelta(t), .. }) => assert_eq!(t, expected),
            other => panic!("expected merged TextDelta, got {other:?}"),
        }
        assert!(matches!(rx.try_recv(), Ok(HarnessEvent::Live { event: LiveEvent::Status(_), .. })));
        match rx.try_recv() {
            Ok(HarnessEvent::Live { event: LiveEvent::TextDelta(t), .. }) => assert_eq!(t, "tail"),
            other => panic!("expected tail, got {other:?}"),
        }
        assert!(rx.try_recv().is_err());
        // 低频订阅者跳过了全部 TextDelta，只剩 Status
        assert!(matches!(low.try_recv(), Ok(HarnessEvent::Live { event: LiveEvent::Status(_), .. })));
        assert!(low.try_recv().is_err());
    }

    #[tokio::test]
    async fn 消费追赶后唤醒通道无残留死锁() {
        let bus = Bus::default();
        let rx = bus.subscribe();
        bus.emit(HarnessEvent::NotesChanged);
        assert!(matches!(rx.recv().await, Ok(HarnessEvent::NotesChanged)));
        bus.emit(HarnessEvent::SchedulesChanged);
        assert!(matches!(rx.try_recv(), Ok(HarnessEvent::SchedulesChanged)));
        // 再 emit 一个低频事件后 try_recv 能拿到，随后队列与唤醒槽均空。
        bus.emit(HarnessEvent::ComparisonChanged { id: "c".into() });
        assert!(matches!(rx.try_recv(), Ok(HarnessEvent::ComparisonChanged { .. })));
        assert!(rx.try_recv().is_err());
    }
}
