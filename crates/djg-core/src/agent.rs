//! Agent：一个会话对应一个 Agent，负责 turn/step 循环。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures::StreamExt;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::compaction;
use crate::context::ContextBudget;
use crate::control::{ControlResult, RunAction, RunControl, RunSnapshot, RunTarget};
use crate::event::{AgentStatus, EventKind, FinishReason, HarnessEvent, LiveEvent, NoticeLevel};
use crate::harness::Harness;
use crate::hook::{PendingToolCall, ToolGate, TurnVerdict};
use crate::llm::{LlmError, LlmRequest, ModelRef, ReasoningEffort, StreamChunk};
use crate::message::{Message, Part, StepTiming, ToolCall, Usage};
use crate::plugin::driver::{Command, Signal};
use crate::schedule::RunStatus;
use crate::session::{Session, SessionMeta, is_default_title};
use crate::settings::SendMode;
use crate::tool::{FileObserver, ToolContext, ToolImage, ToolImageData, ToolKind, ToolOutput, limit_text};

mod dispatch;
mod driver;
mod history;
mod tracked;

use tracked::{FinishNotice, StartNotice};

static VERIFICATION_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
pub use tracked::{TrackedRun, VerificationGuard, VerificationOffer};

/// 发给 Agent 的输入。
#[derive(Clone, Debug)]
pub enum Inbound {
    User(Vec<Part>),
    /// `/sleep` 延迟等待指令：到达指定时长或时刻后再继续队列里的下一条。
    Sleep(QueuedSleep),
    /// 系统注入（后台任务完成通知等）。
    Injected(String),
    /// 手动压缩上下文。
    Compact {
        focus: String,
        local: bool,
    },
}

/// 排队中的 `/sleep` 延迟等待指令。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QueuedSleep {
    pub spec: crate::sleep::SleepSpec,
    /// 用户输入的原始时间描述（如 `"15m"`、`"明天 09:00"`）。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub raw: String,
}

/// 排着队、还没开始处理的一条用户消息（或 `/sleep` 延迟等待指令）。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct QueuedMessage {
    /// 在队列里的编号：撤回、立即发送时用它指认是哪一条。
    pub id: u64,
    pub parts: Vec<Part>,
    /// 发送这条消息时绑定的模型（旧数据没有，运行时回退到会话当前模型）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    /// 若为 `Some`，表示这是一条 `/sleep` 延迟等待指令。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sleep: Option<QueuedSleep>,
}

impl QueuedMessage {
    /// 文字部分（图片不算），多段之间换行；`/sleep` 项返回 `/sleep <raw>`。
    pub fn text(&self) -> String {
        if let Some(sleep) = &self.sleep {
            return if sleep.raw.is_empty() {
                format!("/sleep {}", sleep.spec.short_label(chrono::Local::now()))
            } else {
                format!("/sleep {}", sleep.raw)
            };
        }
        self.parts
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[derive(Clone)]
pub struct Agent(Arc<AgentInner>);

struct AgentInner {
    harness: Harness,
    session: Arc<Session>,
    control: Mutex<Control>,
    status_tx: watch::Sender<AgentStatus>,
    run_control: watch::Sender<RunControl>,
    turn_cancel: Mutex<CancellationToken>,
    sleep_skip: Mutex<CancellationToken>,
    observer: Arc<FileObserver>,
    title_pending: AtomicBool,
    compact_retry_after_tokens: AtomicU64,
    background_compaction: Mutex<Option<tokio::task::JoinHandle<Result<compaction::Candidate, String>>>>,
    background_retry_at: Mutex<Option<Instant>>,
    /// 上一步请求的缓存指纹，用于发现缓存命中率骤降时在日志里归因。
    cache_probe: Mutex<Option<CacheProbe>>,
    /// 运行控制版本，见 `RunSnapshot::revision`。
    revision: AtomicU64,
}

#[derive(Clone)]
struct CacheProbe {
    model: String,
    tools_digest: String,
    system_prefix_digest: String,
    system_full_digest: String,
    last_compaction_seq: Option<u64>,
    cache_read_tokens: u64,
    sent_at: Instant,
}

fn cache_probe_from(
    model: &str,
    tools: &[crate::llm::ToolSchema],
    system: &str,
    cache_hint: crate::llm::CacheHint,
    last_compaction_seq: Option<u64>,
    cache_read_tokens: u64,
) -> CacheProbe {
    let prefix = match cache_hint {
        crate::llm::CacheHint::SystemPrefix(at) if at <= system.len() && system.is_char_boundary(at) => &system[..at],
        _ => system,
    };
    CacheProbe {
        model: model.to_string(),
        tools_digest: crate::tool::content_digest(&serde_json::to_vec(tools).unwrap_or_default()),
        system_prefix_digest: crate::tool::content_digest(prefix.as_bytes()),
        system_full_digest: crate::tool::content_digest(system.as_bytes()),
        last_compaction_seq,
        cache_read_tokens,
        sent_at: Instant::now(),
    }
}

fn cache_miss_reasons(prev: &CacheProbe, cur: &CacheProbe) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if prev.model != cur.model {
        reasons.push("model_switched");
    }
    if prev.tools_digest != cur.tools_digest {
        reasons.push("tools_changed");
    }
    if prev.system_prefix_digest != cur.system_prefix_digest {
        reasons.push("system_prefix_changed");
    } else if prev.system_full_digest != cur.system_full_digest {
        reasons.push("system_dynamic_changed");
    }
    if prev.last_compaction_seq != cur.last_compaction_seq {
        reasons.push("compacted");
    }
    if cur.sent_at.saturating_duration_since(prev.sent_at) >= Duration::from_secs(5 * 60) {
        reasons.push("idle_ttl_expired");
    }
    if reasons.is_empty() {
        reasons.push("upstream_or_unknown");
    }
    reasons
}

/// 队列里的一项。
#[derive(Clone)]
struct Entry {
    id: u64,
    msg: Inbound,
    /// 发送这条消息时绑定的模型（仅用户消息使用）。
    model: Option<ModelRef>,
    /// 打断式发来的：插在普通排队的消息前面。
    urgent: bool,
}

struct ActiveSleep {
    sleep_id: String,
    started_at: chrono::DateTime<chrono::Utc>,
    wake_at: chrono::DateTime<chrono::Utc>,
}

struct TurnStart {
    workflow: Option<Box<dyn crate::plugin::WorkflowTurn>>,
    finish_notice: Option<FinishNotice>,
    compact: Option<(String, bool)>,
    sleep: Option<ActiveSleep>,
    model: Option<ModelRef>,
    cancel: CancellationToken,
    skip: CancellationToken,
}

struct Control {
    inbox: VecDeque<Entry>,
    // 仅在本进程有效，按消息编号关联，排队重排不改变接收方。
    starts: HashMap<u64, StartNotice>,
    writer: Option<crate::store::WriterGuard>,
    paused: bool,
    run_id: Option<uuid::Uuid>,
}

impl Entry {
    fn is_user_queued(&self) -> bool {
        matches!(self.msg, Inbound::User(_) | Inbound::Sleep(_))
    }

    fn to_queued_message(&self) -> Option<QueuedMessage> {
        match &self.msg {
            Inbound::User(parts) => {
                Some(QueuedMessage { id: self.id, parts: parts.clone(), model: self.model.clone(), sleep: None })
            }
            Inbound::Sleep(sleep) => {
                Some(QueuedMessage { id: self.id, parts: Vec::new(), model: None, sleep: Some(sleep.clone()) })
            }
            _ => None,
        }
    }
}

impl Control {
    fn users(&self) -> Vec<QueuedMessage> {
        self.inbox.iter().filter_map(Entry::to_queued_message).collect()
    }

    fn push(&mut self, msg: Inbound, model: Option<ModelRef>, urgent: bool) -> u64 {
        let entry = Entry { id: uuid::Uuid::new_v4().as_u128() as u64, msg, model, urgent };
        let id = entry.id;
        if urgent {
            // 排到最前面，但在已经等着的打断消息后面：连着打断两次，还是先发的先处理
            let at = self.inbox.iter().take_while(|e| e.urgent).count();
            self.inbox.insert(at, entry);
        } else {
            self.inbox.push_back(entry);
        }
        id
    }
}

#[derive(Default, Clone)]
struct RawCall {
    id: String,
    name: String,
    args: String,
}

#[derive(Default)]
struct StepAcc {
    text: String,
    reasoning: String,
    calls: Vec<RawCall>,
    invalid_batch: bool,
    usage: Option<Usage>,
    finish: Option<FinishReason>,
    provider_data: Option<Value>,
    /// 一创建就开始计时（紧接着就是发请求），所以首字延迟里含建立连接的时间。
    meter: StreamMeter,
}

/// 多久给界面报一次瞬时速度。
const SPEED_REPORT_EVERY: Duration = Duration::from_millis(250);
/// 瞬时速度按最近多久的流出量算：太短会抖，太长跟不上变化。
const SPEED_WINDOW: Duration = Duration::from_secs(2);

/// 量一次流式生成：首字延迟、生成时长，并且每隔一会儿给界面报一次瞬时速度。
///
/// 流里只有文字、没有 token 数，所以先按文本估算；这一步结束、拿到服务商回报的用量后再折算（`finish`）。
struct StreamMeter {
    /// 发出请求的时刻。
    started: Instant,
    first: Option<Instant>,
    last: Instant,
    /// 流出的全部内容的估算 token。用小数累加，免得逐块取整攒出误差。
    total: f32,
    /// 其中第一块之后流出的部分。
    after_first: f32,
    /// 最近一两秒里的（时刻，`after_first`）采样，瞬时速度按它算。
    samples: VecDeque<(Instant, f32)>,
    last_report: Instant,
}

impl Default for StreamMeter {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            first: None,
            last: now,
            total: 0.0,
            after_first: 0.0,
            samples: VecDeque::new(),
            last_report: now,
        }
    }
}

impl StreamMeter {
    /// 记下一块内容（`tokens` 是它的估算 token 数）。该给界面报速度时返回
    /// （最近两秒每秒生成的 token 数，这一步到现在流出的估算 token 数）。
    fn record(&mut self, now: Instant, tokens: f32) -> Option<(f32, u64)> {
        self.last = now;
        self.total += tokens;
        if self.first.is_none() {
            // 第一块只用来定起点：它是在这一刻之前生成的，算不进这之后的速度
            self.first = Some(now);
            self.last_report = now;
            self.samples.push_back((now, 0.0));
            return None;
        }
        self.after_first += tokens;
        if now.duration_since(self.last_report) < SPEED_REPORT_EVERY {
            return None;
        }
        self.last_report = now;
        self.samples.push_back((now, self.after_first));
        while self.samples.len() > 2 && now.duration_since(self.samples[0].0) > SPEED_WINDOW {
            self.samples.pop_front();
        }
        let (since, before) = self.samples[0];
        let secs = now.duration_since(since).as_secs_f32();
        (secs >= 0.1).then(|| ((self.after_first - before) / secs, self.total.round() as u64))
    }

    /// 这一步结束后的耗时记录；一块内容都没收到（比如直接报错）就没有。
    ///
    /// `reasoning_streamed`：思考内容有没有流出来。没流出来的思考也算在服务商回报的输出量里，
    /// 得扣掉：它是在首字之前想完的，算进来会把速度算成飞快。
    fn finish(&self, usage: Option<&Usage>, reasoning_streamed: bool) -> Option<StepTiming> {
        let first = self.first?;
        let reported = usage.map(|u| {
            if reasoning_streamed { u.output_tokens } else { u.output_tokens.saturating_sub(u.reasoning_tokens) }
        });
        let tokens = match reported {
            // 回报的量按「第一块之后流出的比例」折算，比纯估算准；
            // 但和流里看得见的内容差得太远，说明有没流出来也没单独报数的部分（隐藏的思考），这时只信估算
            Some(n) if n > 0 && self.total > 0.0 && (0.4..=2.5).contains(&(n as f32 / self.total)) => {
                n as f32 * self.after_first / self.total
            }
            _ => self.after_first,
        };
        let ms = |d: Duration| d.as_millis().min(u32::MAX as u128) as u32;
        Some(StepTiming {
            ttft_ms: ms(first.duration_since(self.started)),
            gen_ms: ms(self.last.duration_since(first)),
            tokens: tokens.round() as u32,
        })
    }
}

/// 一段文本约合多少 token（小数）：ASCII 约 4 字符一个，其它（中日韩等）约 0.7 个一字。
fn rough_tokens(s: &str) -> f32 {
    let (mut ascii, mut other) = (0u32, 0u32);
    for c in s.chars() {
        if c.is_ascii() {
            ascii += 1;
        } else {
            other += 1;
        }
    }
    ascii as f32 / 4.0 + other as f32 * 0.7
}

enum StreamEnd {
    Done(StepAcc),
    /// 检测到文本或思考流陷入重复死循环，已主动中止流以止损。
    LoopDetected(StepAcc),
    Cancelled(StepAcc),
    Failed(LlmError),
}

enum StepOutcome {
    Continue,
    Finished,
    Interrupted,
    Failed(crate::FailureKind),
}

struct StepMsgCache {
    emergency: u32,
    events_rev: u64,
    exclusions: Vec<crate::Exclusion>,
    roots: Vec<std::path::PathBuf>,
    has_path_rules: bool,
    system: String,
    tools: Vec<crate::llm::ToolSchema>,
    base_messages: Vec<Message>,
}

#[derive(Default)]
struct TurnState {
    driver: Option<driver::DriverRun>,
    definitions: Vec<Arc<crate::ToolDescriptor>>,
    steps: u32,
    max_parallel_tools: usize,
    history_floor: u64,
    workflow: Option<Box<dyn crate::plugin::WorkflowTurn>>,
    last_failure: Option<String>,
    failures: u32,
    last_read: Option<(String, Vec<String>)>,
    unchanged_reads: u32,
    /// 预防性自动压缩失败后的冷却步数：避免单回合内每一步都重复失败刷屏，
    /// 真正触发 `ContextOverflow` 时不受此冷却限制。
    auto_compact_cooldown: u32,
    /// 本轮因非工具长输出 `FinishReason::Length` 自动续写的次数（每轮最多 1 次）。
    length_continuations: u8,
    /// 下一步需要临时附加不落盘的续写引导提示。
    pending_continuation: bool,
}

impl TurnState {
    fn definition(&self, name: &str) -> Option<&Arc<crate::ToolDescriptor>> {
        self.definitions.iter().find(|t| t.identity.name == name)
    }

    fn drive(&mut self, signal: Signal) -> Command {
        self.workflow.as_mut().map_or(Command::Inherit, |w| w.drive(signal))
    }
}

impl Agent {
    pub fn new(harness: Harness, session: Arc<Session>) -> Agent {
        Self::with_observer(harness, session, Arc::default())
    }

    pub(crate) fn with_observer(harness: Harness, session: Arc<Session>, observer: Arc<FileObserver>) -> Agent {
        let (status_tx, _rx) = watch::channel(AgentStatus::Idle);
        let inbox: VecDeque<_> = session
            .meta()
            .pending_inputs
            .into_iter()
            .map(|m| {
                let msg = match m.sleep {
                    Some(sleep) => Inbound::Sleep(sleep),
                    None => Inbound::User(m.parts),
                };
                Entry { id: m.id, msg, model: m.model, urgent: false }
            })
            .collect();
        let paused = !inbox.is_empty();
        Agent(Arc::new(AgentInner {
            harness,
            session,
            control: Mutex::new(Control { inbox, starts: HashMap::new(), writer: None, paused, run_id: None }),
            status_tx,
            run_control: watch::channel(RunControl::Running).0,
            turn_cancel: Mutex::new(CancellationToken::new()),
            sleep_skip: Mutex::new(CancellationToken::new()),
            observer,
            title_pending: AtomicBool::new(false),
            compact_retry_after_tokens: AtomicU64::new(0),
            background_compaction: Mutex::new(None),
            background_retry_at: Mutex::new(None),
            cache_probe: Mutex::new(None),
            revision: AtomicU64::new(1),
        }))
    }

    /// 正在驱动回合或生成标题的任务持有自己的 Agent，也不能丢下队列或状态订阅者。
    pub(crate) fn can_release(&mut self) -> bool {
        let Some(inner) = Arc::get_mut(&mut self.0) else { return false };
        let control = inner.control.get_mut();
        control.writer.is_none() && control.inbox.is_empty() && inner.status_tx.receiver_count() == 0
    }

    pub fn session(&self) -> &Arc<Session> {
        &self.0.session
    }

    pub fn harness(&self) -> &Harness {
        &self.0.harness
    }

    pub fn status(&self) -> AgentStatus {
        *self.0.status_tx.borrow()
    }

    pub fn status_watch(&self) -> watch::Receiver<AgentStatus> {
        self.0.status_tx.subscribe()
    }

    /// 等到 Agent 空闲。需在 `send` 之后调用（send 会同步地把状态置为忙）。
    pub async fn wait_idle(&self) {
        let mut rx = self.status_watch();
        let _ = rx.wait_for(|s| *s == AgentStatus::Idle).await.map(|_| ());
    }

    pub fn queued_messages(&self) -> Vec<QueuedMessage> {
        self.0.control.lock().users()
    }

    pub fn queue_paused(&self) -> bool {
        self.0.control.lock().paused
    }

    /// 只重排用户输入的槽位，不移动手动压缩和后台通知。拖动时已经出队的消息不再参与排序。
    pub fn reorder_queued(&self, from: u64, to: u64) -> crate::Result<()> {
        let mut c = self.0.control.lock();
        let mut users = c.users();
        let (Some(a), Some(b)) = (users.iter().position(|m| m.id == from), users.iter().position(|m| m.id == to))
        else {
            return Ok(());
        };
        if a == b {
            return Ok(());
        }
        let moved = users.remove(a);
        users.insert(b, moved);
        self.0.session.save_queue(users.clone())?;
        for (entry, user) in c.inbox.iter_mut().filter(|e| e.is_user_queued()).zip(users) {
            entry.id = user.id;
            entry.msg = match user.sleep {
                Some(sleep) => Inbound::Sleep(sleep),
                None => Inbound::User(user.parts),
            };
            entry.model = user.model;
        }
        Ok(())
    }

    pub fn cancel_queued(&self, id: u64) -> crate::Result<Option<QueuedMessage>> {
        let mut c = self.0.control.lock();
        let Some(ix) = c.inbox.iter().position(|e| e.id == id && e.is_user_queued()) else {
            return Ok(None);
        };
        let mut users = c.users();
        users.retain(|m| m.id != id);
        self.0.session.save_queue(users)?;
        if let Some(entry) = c.inbox.remove(ix) {
            c.starts.remove(&entry.id);
            if c.inbox.is_empty() {
                c.paused = false;
            }
            return Ok(entry.to_queued_message());
        }
        Ok(None)
    }

    /// 恢复队列，或把指定项提到队首立刻执行。已暂停时单独发送不连带执行其余旧消息。
    pub fn start_queued(&self, id: Option<u64>) -> crate::Result<bool> {
        let mut c = self.0.control.lock();
        let writer = self.0.session.claim_writer()?;
        if let Some(id) = id {
            let Some(ix) = c.inbox.iter().position(|e| e.id == id && e.is_user_queued()) else {
                return Ok(false);
            };
            if c.writer.is_some() && c.paused {
                return Err(crate::Error::msg(::djg_l10n::t!("请先恢复排队任务。")));
            }
            let mut entry = c.inbox.remove(ix).expect("queue entry");
            let was_urgent = entry.urgent;
            entry.urgent = true;
            c.inbox.push_front(entry);
            if c.writer.is_some() {
                if let Err(e) = self.0.session.save_queue(c.users()) {
                    let mut entry = c.inbox.pop_front().expect("queue entry");
                    entry.urgent = was_urgent;
                    c.inbox.insert(ix, entry);
                    return Err(e);
                }
                self.0.turn_cancel.lock().cancel();
                return Ok(true);
            }
        } else {
            c.paused = false;
        }
        if c.writer.is_none()
            && let Some(entry) = c.inbox.pop_front()
        {
            c.paused &= !c.inbox.is_empty();
            let started = c.starts.remove(&entry.id);
            self.launch(&mut c, writer, entry.msg, entry.model, Some(entry.id), started);
        }
        Ok(false)
    }

    pub fn send(&self, msg: Inbound) {
        if let Err(e) = self.deliver(msg, None, false) {
            log::warn!("无法投递会话消息：{e}");
        }
    }

    pub fn send_user(&self, parts: Vec<Part>, mode: SendMode) -> crate::Result<bool> {
        let model = self.resolve_model(&self.0.session.meta());
        self.deliver(Inbound::User(parts), model, mode == SendMode::Interrupt)
    }

    /// 发送一条 `/sleep` 延迟等待指令。助手空闲时立即开始倒计时；忙着时按 `mode` 排队或打断。
    pub fn send_sleep(&self, sleep: QueuedSleep, mode: SendMode) -> crate::Result<bool> {
        self.deliver(Inbound::Sleep(sleep), None, mode == SendMode::Interrupt)
    }

    /// 跳过当前正在进行的 `/sleep` 倒计时，立即继续执行队列中的下一条消息。
    pub fn skip_sleep(&self) -> bool {
        if self.status() != AgentStatus::Sleeping {
            return false;
        }
        self.0.sleep_skip.lock().cancel();
        true
    }

    fn deliver(&self, msg: Inbound, model: Option<ModelRef>, interrupt: bool) -> crate::Result<bool> {
        self.deliver_tracked(msg, model, interrupt, None)
    }

    /// 订阅这条消息实际出队时的运行目标。排队项被移除时，接收端关闭。
    pub fn submit_user(&self, parts: Vec<Part>) -> crate::Result<oneshot::Receiver<RunTarget>> {
        let (tx, rx) = oneshot::channel();
        let model = self.resolve_model(&self.0.session.meta());
        self.deliver_tracked(Inbound::User(parts), model, false, Some(StartNotice::Target(tx)))?;
        Ok(rx)
    }

    /// 在运行开始时建立本轮订阅，并在执行结束后通知调用方取证。
    #[doc(hidden)]
    pub fn submit_tracked_user(&self, parts: Vec<Part>, verify: bool) -> crate::Result<oneshot::Receiver<TrackedRun>> {
        let (started, rx) = oneshot::channel();
        let model = self.resolve_model(&self.0.session.meta());
        self.deliver_tracked(Inbound::User(parts), model, false, Some(StartNotice::Tracked { started, verify }))?;
        Ok(rx)
    }

    /// 需要立即取得运行编号的客户端不隐式排队。检查与启动在同一临界区完成。
    pub fn try_start_user(&self, parts: Vec<Part>) -> crate::Result<Option<RunTarget>> {
        let model = self.resolve_model(&self.0.session.meta());
        let mut c = self.0.control.lock();
        if c.writer.is_some() || !c.inbox.is_empty() {
            return Ok(None);
        }
        let writer = self.0.session.claim_writer()?;
        self.launch(&mut c, writer, Inbound::User(parts), model, None, None);
        Ok(Some(self.started_target(&c)))
    }

    fn started_target(&self, c: &Control) -> RunTarget {
        RunTarget {
            root_session_id: self.0.session.id.clone(),
            run_id: c.run_id.expect("turn already started"),
            expected_revision: self.0.revision.load(Ordering::SeqCst),
        }
    }

    fn deliver_tracked(
        &self,
        msg: Inbound,
        model: Option<ModelRef>,
        interrupt: bool,
        started: Option<StartNotice>,
    ) -> crate::Result<bool> {
        let mut c = self.0.control.lock();
        let writer = self.0.session.claim_writer()?;
        if c.writer.is_none() {
            self.launch(&mut c, writer, msg, model, None, started);
            return Ok(false);
        }
        let user = matches!(msg, Inbound::User(_) | Inbound::Sleep(_));
        if c.paused && user {
            return Err(crate::Error::msg(::djg_l10n::t!("请先恢复排队任务。")));
        }
        let id = c.push(msg, model, interrupt);
        if user && let Err(e) = self.0.session.save_queue(c.users()) {
            let ix = if interrupt { c.inbox.iter().take_while(|e| e.urgent).count() - 1 } else { c.inbox.len() - 1 };
            c.inbox.remove(ix);
            return Err(e);
        }
        if let Some(tx) = started {
            c.starts.insert(id, tx);
        }
        if interrupt {
            self.0.turn_cancel.lock().cancel();
        }
        Ok(interrupt)
    }

    fn launch(
        &self,
        c: &mut Control,
        writer: crate::store::WriterGuard,
        msg: Inbound,
        model: Option<ModelRef>,
        id: Option<u64>,
        started: Option<StartNotice>,
    ) {
        c.writer = Some(writer);
        let initial = if matches!(msg, Inbound::Sleep(_)) { AgentStatus::Sleeping } else { AgentStatus::Thinking };
        self.set_status(initial);
        let first = self.begin(c, msg, model, id, started);
        let this = self.clone();
        self.0.harness.runtime().spawn(async move { this.drive(first).await });
    }

    fn begin(
        &self,
        control: &mut Control,
        msg: Inbound,
        model: Option<ModelRef>,
        id: Option<u64>,
        started: Option<StartNotice>,
    ) -> TurnStart {
        let compact = match &msg {
            Inbound::Compact { focus, local } => Some((focus.clone(), *local)),
            _ => None,
        };
        let meta = self.0.session.meta();
        control.run_id =
            Some(meta.schedule_run_id.filter(|_| meta.latest_run.is_none()).unwrap_or_else(uuid::Uuid::now_v7));
        self.set_run_control(RunControl::Running);
        self.bump_revision();
        let finish_notice = match started {
            Some(StartNotice::Target(tx)) => {
                let _ = tx.send(self.started_target(control));
                None
            }
            Some(StartNotice::Tracked { started, verify }) if !started.is_closed() => {
                let target = self.started_target(control);
                let events = self.0.harness.bus().subscribe_run(&target);
                let (finished, rx) = oneshot::channel();
                let run_id = target.run_id;
                let generation = VERIFICATION_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                started.send(TrackedRun { target, events, finished: rx }).ok().map(|()| FinishNotice {
                    finished,
                    workspace: verify.then(|| meta.workspace.clone()),
                    run_id,
                    generation,
                })
            }
            _ => None,
        };
        let sleep = match msg {
            Inbound::Sleep(sleep) => {
                let now = chrono::Utc::now();
                let (wake_at, total_secs) = sleep.spec.resolve(now);
                let sleep_id = uuid::Uuid::now_v7().to_string();
                self.0.session.append_many_for_run(
                    vec![EventKind::SleepStarted {
                        sleep_id: sleep_id.clone(),
                        raw: sleep.raw,
                        wake_at,
                        total_secs,
                        queued_id: id,
                    }],
                    control.run_id,
                );
                Some(ActiveSleep { sleep_id, started_at: now, wake_at })
            }
            other => {
                self.record_inbound(other, model.clone(), id, control.run_id);
                None
            }
        };
        let cancel = self.new_turn_token();
        let skip = self.new_sleep_skip_token();
        let workflow = if sleep.is_none() && compact.is_none() {
            self.0.harness.workflow().map(|workflow| workflow.begin(&meta))
        } else {
            None
        };
        TurnStart { compact, sleep, model, cancel, skip, workflow, finish_notice }
    }

    /// 运行控制版本加一：新运行、控制状态变化、队列暂停切换、权限变化时调用。
    pub(crate) fn bump_revision(&self) {
        self.0.revision.fetch_add(1, Ordering::SeqCst);
    }

    /// 权限或沙箱变了：用户手里旧的控制按钮过期，要刷新后再点。
    pub(crate) fn policy_changed(&self) {
        self.bump_revision();
        self.live(LiveEvent::RunControlChanged);
    }

    /// 当前这次运行的样子；没有正在进行的运行返回 `None`。
    pub fn snapshot(&self) -> Option<RunSnapshot> {
        let control = self.0.control.lock();
        let run_id = control.run_id?;
        Some(RunSnapshot {
            run_id,
            control: *self.0.run_control.borrow(),
            revision: self.0.revision.load(Ordering::SeqCst),
            status: self.status(),
            queued: control.users().len(),
            queue_paused: control.paused,
        })
    }

    fn set_run_control(&self, state: RunControl) {
        if self.0.run_control.send_replace(state) != state {
            self.bump_revision();
            self.live(LiveEvent::RunControlChanged);
        }
    }

    /// 对指定的一次运行下指令。返回结果和被清掉的排队消息（只有「停止并清空」才会有）。
    pub(crate) fn control(&self, target: &RunTarget, action: RunAction) -> (ControlResult, Vec<QueuedMessage>) {
        use ControlResult::{Accepted, AlreadyDone, NotSupported, Stale};
        let mut control = self.0.control.lock();
        match action {
            RunAction::PauseQueue => {
                if control.paused || control.users().is_empty() {
                    return (AlreadyDone, Vec::new());
                }
                control.paused = true;
                drop(control);
                self.policy_changed();
                return (Accepted, Vec::new());
            }
            RunAction::ResumeQueue => {
                if !control.paused {
                    return (AlreadyDone, Vec::new());
                }
                drop(control);
                let result = match self.start_queued(None) {
                    Ok(_) => Accepted,
                    Err(e) => {
                        log::warn!("恢复队列失败：{e}");
                        ControlResult::ReadOnly
                    }
                };
                self.policy_changed();
                return (result, Vec::new());
            }
            _ => {}
        }
        if control.run_id != Some(target.run_id) {
            return (AlreadyDone, Vec::new());
        }
        let state = *self.0.run_control.borrow();
        // 暂停和继续取决于看到的状态，版本不一致就让用户刷新；停止永远安全，不因版本过期而拒绝。
        let fresh = self.0.revision.load(Ordering::SeqCst) == target.expected_revision;
        match action {
            RunAction::Pause => {
                if self.0.session.meta().is_scheduled() || self.status() == AgentStatus::Sleeping {
                    return (NotSupported, Vec::new());
                }
                if !fresh {
                    return (Stale, Vec::new());
                }
                if state != RunControl::Running {
                    return (AlreadyDone, Vec::new());
                }
                self.set_run_control(RunControl::PauseRequested);
            }
            RunAction::Resume => {
                if !fresh {
                    return (Stale, Vec::new());
                }
                if !matches!(state, RunControl::Paused | RunControl::PauseRequested) {
                    return (AlreadyDone, Vec::new());
                }
                self.set_run_control(RunControl::Running);
            }
            RunAction::Stop | RunAction::StopAndClear => {
                if state == RunControl::Stopping {
                    return (AlreadyDone, Vec::new());
                }
                let mut dropped = Vec::new();
                control.inbox.retain(Entry::is_user_queued);
                if action == RunAction::StopAndClear {
                    dropped = control.users();
                    if !dropped.is_empty() && self.0.session.save_queue(Vec::new()).is_err() {
                        // 队列没能清掉就保持暂停，消息仍在，不丢也不自动继续。
                        control.paused = true;
                        return (ControlResult::ReadOnly, Vec::new());
                    }
                    control.inbox.clear();
                    control.starts.clear();
                    control.paused = false;
                } else {
                    control.paused = !control.inbox.is_empty();
                }
                self.set_run_control(RunControl::Stopping);
                self.abort_background_compaction();
                self.0.turn_cancel.lock().cancel();
                self.0.harness.jobs().kill_run(target.run_id);
                return (Accepted, dropped);
            }
            RunAction::PauseQueue | RunAction::ResumeQueue => unreachable!("queue actions are handled earlier"),
        }
        (Accepted, Vec::new())
    }

    async fn before_dispatch(&self, cancel: &CancellationToken) -> bool {
        let mut state = self.0.run_control.subscribe();
        loop {
            {
                let _control = self.0.control.lock();
                if cancel.is_cancelled() {
                    return false;
                }
                let current = *state.borrow_and_update();
                match current {
                    RunControl::Running => return true,
                    RunControl::Stopping => return false,
                    RunControl::PauseRequested => self.set_run_control(RunControl::Paused),
                    RunControl::Paused => {}
                }
            }
            if cancel.is_cancelled() {
                return false;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return false,
                _ = state.changed() => {}
            }
        }
    }

    /// 退出和归档只暂停队列。重新打开时必须显式恢复。
    pub fn pause(&self) {
        self.abort_background_compaction();
        let mut c = self.0.control.lock();
        c.inbox.retain(Entry::is_user_queued);
        c.paused = !c.inbox.is_empty();
        self.0.turn_cancel.lock().cancel();
    }

    /// 换上新一轮的取消令牌。调用时要拿着 `control` 这把锁：取下一条和换令牌是一步，
    /// 打断（同样拿着这把锁）不会落在两者之间。
    fn new_turn_token(&self) -> CancellationToken {
        let cancel = CancellationToken::new();
        *self.0.turn_cancel.lock() = cancel.clone();
        cancel
    }

    fn new_sleep_skip_token(&self) -> CancellationToken {
        let skip = CancellationToken::new();
        *self.0.sleep_skip.lock() = skip.clone();
        skip
    }

    /// 中断当前这一轮，并清掉排着的输入。返回被清掉的用户消息，界面可以把文字还给用户。
    pub fn interrupt(&self) -> Vec<QueuedMessage> {
        self.abort_background_compaction();
        let mut c = self.0.control.lock();
        let dropped = c.users();
        self.0.turn_cancel.lock().cancel();
        if !dropped.is_empty() && self.0.session.save_queue(Vec::new()).is_err() {
            c.paused = true;
            return Vec::new();
        }
        c.inbox.clear();
        c.starts.clear();
        c.paused = false;
        dropped
    }

    pub fn resolve_model(&self, meta: &SessionMeta) -> Option<ModelRef> {
        self.0.harness.resolve_model(meta)
    }

    fn set_status(&self, s: AgentStatus) {
        let old = self.0.status_tx.send_replace(s);
        if old != s {
            self.live(LiveEvent::Status(s));
        }
    }

    fn live(&self, event: LiveEvent) {
        self.0.harness.bus().emit(HarnessEvent::Live { session_id: self.0.session.id.clone(), event });
    }

    fn notice(&self, level: NoticeLevel, text: impl Into<String>) {
        self.0.session.append(EventKind::Notice { level, text: text.into() });
    }

    /// 一轮一轮地处理：做完手上这一轮，再从队里取下一条，队空了就回到空闲。
    async fn drive(self, first: TurnStart) {
        struct DriveGuard {
            agent: Agent,
            active: bool,
        }
        impl Drop for DriveGuard {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                self.agent.abort_background_compaction();
                let run_id = {
                    let mut c = self.agent.0.control.lock();
                    let run_id = c.run_id.take();
                    c.writer = None;
                    c.paused = !c.inbox.is_empty();
                    run_id
                };
                if let Some(run_id) = run_id {
                    self.agent.0.harness.jobs().kill_run(run_id);
                }
                self.agent.set_run_control(RunControl::Running);
                self.agent.set_status(AgentStatus::Idle);
                log::error!("会话 {} 的运行循环异常终止，已强制释放写锁并恢复空闲状态", self.agent.0.session.id);
            }
        }

        let mut guard = DriveGuard { agent: self.clone(), active: true };
        let mut next = Some(first);
        while let Some(TurnStart { compact, sleep, model, cancel, skip, workflow, finish_notice }) = next {
            if let Some(active) = sleep {
                // `/sleep` 倒计时不受单轮超时限制，且按真实系统时钟校验（支持机器休眠唤醒后准时继续）。
                self.run_sleep(active, cancel, skip).await;
            } else {
                let timeout = self.0.harness.settings_for(&self.0.session.meta()).turn_timeout_secs;
                let run = self.run_turn(compact, model, cancel.clone(), workflow);
                tokio::pin!(run);
                if timeout == 0 {
                    run.await;
                } else {
                    tokio::select! {
                        biased;
                        _=&mut run=>{},
                        _=tokio::time::sleep(Duration::from_secs(timeout))=>{
                            cancel.cancel();
                            self.notice(NoticeLevel::Warn,::djg_l10n::t!("本轮已达到时间上限，正在停止。"));
                            run.await;
                        }
                    }
                }
            }
            if let Some(mut notice) = finish_notice {
                // 本轮已经结束。持有会话写权到取证完成，但不占控制锁。
                self.0.control.lock().run_id = None;
                if self.0.session.save_error().is_some() {
                    notice.workspace = None;
                }
                notice.complete().await;
            }
            next = {
                let mut c = self.0.control.lock();
                if self.0.session.save_error().is_some() && !c.inbox.is_empty() {
                    c.paused = true;
                }
                match if c.paused { None } else { c.inbox.pop_front() } {
                    Some(entry) => {
                        let status = if matches!(entry.msg, Inbound::Sleep(_)) {
                            AgentStatus::Sleeping
                        } else {
                            AgentStatus::Thinking
                        };
                        self.set_status(status);
                        let started = c.starts.remove(&entry.id);
                        Some(self.begin(&mut c, entry.msg, entry.model, Some(entry.id), started))
                    }
                    None => {
                        self.abort_background_compaction();
                        c.run_id = None;
                        self.0.session.mark_completed(chrono::Utc::now());
                        c.writer = None;
                        self.set_status(AgentStatus::Idle);
                        guard.active = false;
                        None
                    }
                }
            };
        }
    }

    async fn run_sleep(&self, active: ActiveSleep, cancel: CancellationToken, skip: CancellationToken) {
        use crate::sleep::SleepOutcome;
        self.set_status(AgentStatus::Sleeping);
        let outcome = loop {
            if cancel.is_cancelled() {
                break SleepOutcome::Cancelled;
            }
            if skip.is_cancelled() {
                break SleepOutcome::Skipped;
            }
            let now = chrono::Utc::now();
            if now >= active.wake_at {
                break SleepOutcome::Completed;
            }
            let rem = (active.wake_at - now).to_std().unwrap_or(Duration::ZERO);
            let step = rem.min(Duration::from_secs(1));
            if cancel.is_cancelled() {
                break SleepOutcome::Cancelled;
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break SleepOutcome::Cancelled,
                _ = skip.cancelled() => break SleepOutcome::Skipped,
                _ = tokio::time::sleep(step) => {}
            }
        };
        let elapsed_secs = (chrono::Utc::now() - active.started_at).num_seconds().max(0) as u64;
        self.0.session.append_for_run(
            EventKind::SleepFinished { sleep_id: active.sleep_id, outcome, elapsed_secs },
            self.run_id(),
        );
    }

    fn append_inbound(&self, msg: Inbound) {
        self.record_inbound(msg, None, None, None);
    }

    fn record_inbound(
        &self,
        msg: Inbound,
        model: Option<ModelRef>,
        queued_id: Option<u64>,
        run_id: Option<uuid::Uuid>,
    ) {
        match msg {
            Inbound::User(parts) => {
                if parts.is_empty() {
                    return;
                }
                let mut kinds = Vec::with_capacity(2);
                if let Some(title) = self.provisional_title(&parts) {
                    kinds.push(EventKind::TitleChanged { title, locked: false });
                }
                kinds.push(EventKind::UserMessage { parts, injected: false, queued_id, model: model.clone() });
                if let Some(event) = self.0.session.append_many_for_run(kinds, run_id).into_iter().last() {
                    self.remember_without_tools(&event, model.as_ref());
                }
            }
            Inbound::Injected(text) => {
                self.0.session.append(EventKind::UserMessage {
                    parts: vec![Part::text(text)],
                    injected: true,
                    queued_id: None,
                    model: None,
                });
            }
            Inbound::Compact { .. } | Inbound::Sleep(_) => {}
        }
    }

    fn remember_without_tools(&self, event: &crate::SessionEvent, turn_model: Option<&ModelRef>) {
        use crate::memory::{MemoryKind, MemoryMode, MemoryOrigin};
        let h = &self.0.harness;
        let meta = self.0.session.meta();
        let mode = h.project_memory_mode(&meta);
        if !mode.proposes() || meta.is_scheduled() || meta.is_child() {
            return;
        }
        let Some(source) = h.project_memory() else { return };
        let Some(model) = turn_model.cloned().or_else(|| self.resolve_model(&meta)) else { return };
        if h.model_uses_tools(&model) {
            return;
        }
        let EventKind::UserMessage { parts, .. } = &event.kind else { return };
        let Some(text) = crate::memory::explicit_preference(parts) else { return };
        let origin = Some(MemoryOrigin { session_id: meta.id, event_seq: event.seq });
        if mode == MemoryMode::AutoSaveExplicit {
            match source.save_explicit(&meta.workspace, MemoryKind::Convention, &text, origin.clone()) {
                Ok(true) => {
                    self.notice(
                        NoticeLevel::Info,
                        ::djg_l10n::t!("已保存项目偏好，30 天后到期，可在项目记忆设置中撤销。"),
                    );
                    return;
                }
                Ok(false) => {}
                Err(error) => {
                    self.notice(NoticeLevel::Warn, error);
                    return;
                }
            }
        }
        match source.propose(&meta.workspace, MemoryKind::Convention, &text, origin) {
            Ok(Some(_)) => self.notice(NoticeLevel::Info, ::djg_l10n::t!("已提出记忆建议。请在项目记忆设置中确认。")),
            Ok(None) => {}
            Err(error) => self.notice(NoticeLevel::Warn, error),
        }
    }

    /// 取走排队中的系统注入消息（后台任务完成通知等），并进正在做的这一轮。
    /// 用户消息和 Compact 都留在队里，等这一轮做完再按顺序处理。
    fn claim_injected(&self) -> Vec<String> {
        let mut c = self.0.control.lock();
        let mut taken = Vec::new();
        c.inbox.retain(|e| match &e.msg {
            Inbound::Injected(text) => {
                taken.push(text.clone());
                false
            }
            _ => true,
        });
        taken
    }

    fn provisional_title(&self, parts: &[Part]) -> Option<String> {
        if !self.0.session.with_meta(|meta| !meta.is_child() && !meta.title_locked && is_default_title(&meta.title)) {
            return None;
        }
        let text: String = parts
            .iter()
            .filter_map(|p| match p {
                Part::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" ");
        let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            return None;
        }
        let mut out: String = line.chars().take(28).collect();
        if line.chars().count() > 28 {
            out.push('…');
        }
        Some(out)
    }

    async fn run_turn(
        &self,
        compact: Option<(String, bool)>,
        turn_model: Option<ModelRef>,
        cancel: CancellationToken,
        workflow: Option<Box<dyn crate::plugin::WorkflowTurn>>,
    ) {
        if let Some((focus, local)) = compact {
            if !self.before_dispatch(&cancel).await {
                return;
            }
            self.set_status(AgentStatus::Compacting);
            match compaction::compact_manually(self, &cancel, &focus, local).await {
                Ok(()) => {}
                Err(e) => self.notice(NoticeLevel::Warn, ::djg_l10n::t!("压缩失败：{e}"; e: e)),
            }
            return;
        }

        let settings = self.0.harness.settings_for(&self.0.session.meta());
        // 子任务的角色可以把单轮步数上限设得比全局的更小，不能更大
        let max_steps = self
            .0
            .session
            .meta()
            .role
            .and_then(|role| role.max_steps)
            .map_or(settings.max_steps, |steps| steps.min(settings.max_steps));
        let mut ts = TurnState {
            driver: self.0.harness.agent_driver().map(|_| self.start_driver(turn_model.as_ref())),
            max_parallel_tools: settings.max_parallel_tools.max(1),
            history_floor: self.0.session.with_active_events(|events| events.first().map_or(0, |e| e.seq)),
            workflow,
            ..TurnState::default()
        };
        let mut interrupted = false;
        let mut failure = None;
        loop {
            if !self.before_dispatch(&cancel).await {
                interrupted = true;
                break;
            }
            if ts.driver.as_ref().is_none_or(|d| d.pending.is_empty()) {
                for text in self.claim_injected() {
                    if let Some(driver) = &mut ts.driver {
                        driver.injected.push(text.clone());
                    }
                    self.append_inbound(Inbound::Injected(text));
                }
            }
            for hook in self.0.harness.hooks() {
                if cancel.run_until_cancelled(hook.pre_step(self)).await.is_none() {
                    break;
                }
            }
            if cancel.is_cancelled() {
                interrupted = true;
                break;
            }
            ts.steps += 1;
            if ts.steps > max_steps {
                self.notice(
                    NoticeLevel::Error,
                    ::djg_l10n::t!("本回合已执行 {} 步，达到上限，已暂停。回复「继续」可以接着做。", max_steps),
                );
                failure = Some(crate::FailureKind::StepLimit);
                break;
            }
            let outcome = if let Some(driver) = self.0.harness.agent_driver() {
                self.advance_driver(driver, &mut ts, &cancel, turn_model.as_ref(), max_steps).await
            } else {
                self.run_step(&cancel, &mut ts, turn_model.as_ref()).await
            };
            match outcome {
                StepOutcome::Continue => continue,
                StepOutcome::Finished => {
                    // 只收系统引导，用户排队的下一轮、定时等待和手动压缩保持原有顺序。
                    let settings = self.0.harness.settings_for(&self.0.session.meta());
                    let mail = self.0.control.lock().inbox.iter().any(|e| matches!(e.msg, Inbound::Injected(_)));
                    let decision = ts.drive(if mail { Signal::Mail } else { Signal::Stop });
                    let take_mail = match decision {
                        Command::TakeMail => true,
                        Command::Finish => false,
                        _ => settings.drain_system_mail_before_stop,
                    };
                    if ts.driver.is_none() && take_mail && mail {
                        continue;
                    }
                    let mut again: Option<String> = None;
                    for hook in self.0.harness.hooks() {
                        if let Some(TurnVerdict::Continue(msg)) =
                            cancel.run_until_cancelled(hook.turn_stopping(self)).await
                        {
                            again = Some(msg);
                            break;
                        }
                    }
                    if cancel.is_cancelled() {
                        interrupted = true;
                        break;
                    }
                    match again {
                        Some(msg) => {
                            if let Some(driver) = &mut ts.driver {
                                driver.event = Some(djg_protocol::DriverEvent::Continue { instruction: msg.clone() });
                            }
                            self.append_inbound(Inbound::Injected(msg));
                            continue;
                        }
                        None => {
                            let stop_decision = if mail { Command::Inherit } else { decision };
                            let install_ready = match stop_decision {
                                Command::InstallReady => true,
                                Command::Finish => false,
                                _ => settings.commit_ready_summary_on_stop,
                            };
                            if install_ready && !cancel.is_cancelled() {
                                self.install_ready_summary(&cancel).await;
                            }
                            break;
                        }
                    }
                }
                StepOutcome::Interrupted => {
                    interrupted = true;
                    break;
                }
                StepOutcome::Failed(kind) => {
                    failure = Some(kind);
                    break;
                }
            }
        }
        if let Some(driver) = &ts.driver
            && !driver.pending.is_empty()
        {
            self.interrupt_remaining(&driver.pending);
        }
        let (status, message) = if interrupted || cancel.is_cancelled() {
            self.notice(NoticeLevel::Info, ::djg_l10n::t!("已中断"));
            (crate::schedule::RunStatus::Interrupted, ::djg_l10n::t!("这次运行被中断了").into())
        } else {
            self.0.session.run_outcome()
        };
        let run_id = self.0.control.lock().run_id;
        let failure =
            (status == crate::schedule::RunStatus::Failed).then(|| failure.unwrap_or(crate::FailureKind::Unknown));
        if failure == Some(crate::FailureKind::Budget)
            && let Some(rid) = run_id
        {
            crate::restriction::record_restriction(
                &self.0.session.id,
                Some(rid),
                crate::restriction::RestrictionDetail {
                    tool: "model".into(),
                    call_id: None,
                    kind: crate::LimitationKind::BudgetExceeded,
                    message: message.clone(),
                    run_id: Some(rid),
                },
            );
        }
        self.0.session.append_for_run(EventKind::TurnFinished { status, message, failure }, run_id);
        self.after_turn();
    }

    // 仅提交已完成且仍适用的候选，不延迟交付，不发起新的计费请求。
    async fn install_ready_summary(&self, cancel: &CancellationToken) {
        let settings = self.0.harness.settings_for(&self.0.session.meta());
        if !settings.auto_compact || !settings.compact_background {
            return;
        }
        let task = self.0.background_compaction.lock().take_if(|task| task.is_finished());
        if let Some(task) = task
            && let Ok(Ok(candidate)) = task.await
            && let Ok(report) = self.0.harness.context_report(&self.0.session)
            && report.estimated_total() >= report.budget.budget
        {
            let _ = candidate.install(self, cancel, compaction::CompactionTrigger::Threshold);
        }
    }

    fn after_turn(&self) {
        self.0.session.flush_meta();
        self.maybe_generate_title();
    }

    fn abort_background_compaction(&self) {
        if let Some(task) = self.0.background_compaction.lock().take() {
            task.abort();
        }
    }

    fn start_background_compaction(&self, cancel: &CancellationToken) {
        let mut slot = self.0.background_compaction.lock();
        if slot.is_some() {
            return;
        }
        let mut retry = self.0.background_retry_at.lock();
        if retry.is_some_and(|at| Instant::now() < at) {
            return;
        }
        *retry = Some(Instant::now() + Duration::from_secs(240));
        let cancel = cancel.child_token();
        let agent = self.clone();
        *slot = Some(
            self.0.harness.runtime().spawn(async move { compaction::prepare_in_background(&agent, &cancel).await }),
        );
    }

    async fn compact_automatically(&self, cancel: &CancellationToken, keep: Option<u64>) -> Result<(), String> {
        let task = self.0.background_compaction.lock().take();
        if let Some(task) = task {
            if task.is_finished() {
                match task.await {
                    Ok(Ok(candidate)) => {
                        return candidate.install(self, cancel, compaction::CompactionTrigger::Threshold);
                    }
                    Ok(Err(error))
                        if error == ::djg_l10n::t!("当前没有可复用的摘要前缀。")
                            || error == ::djg_l10n::t!("已取消") =>
                    {
                        // 未实际发出计费请求，直接回退到前台自动压缩。
                    }
                    Ok(Err(error)) => return Err(error),
                    Err(_) => {
                        // 后台任务被中止或异常退出，回退到前台自动压缩。
                    }
                }
            } else {
                task.abort();
                // 已派发的后台请求可能已经计费，不能马上再发一份。
                return Err(::djg_l10n::t!("上下文已变更，请重新压缩。").into());
            }
        }
        compaction::compact_automatically(self, cancel, keep).await
    }

    async fn run_step(
        &self,
        cancel: &CancellationToken,
        ts: &mut TurnState,
        turn_model: Option<&ModelRef>,
    ) -> StepOutcome {
        let h = &self.0.harness;
        let session = &self.0.session;
        let meta = session.meta();
        let settings = h.settings_for(&meta);

        let Some(requested_model) = turn_model.cloned().or_else(|| self.resolve_model(&meta)) else {
            self.notice(
                NoticeLevel::Error,
                ::djg_l10n::t!("还没有可用的模型。请先在「设置 → 模型服务」里添加 Provider 并填入 API Key。"),
            );
            return StepOutcome::Failed(crate::FailureKind::Config);
        };
        let (model, group_effort, resolved_group_candidates) = if crate::routing_group::is_group_ref(&requested_model) {
            let valid: Vec<(ModelRef, Option<ReasoningEffort>)> = h
                .group_candidates(Some(&session.id), &requested_model)
                .into_iter()
                .filter(|(m, _)| h.provider(&m.provider).is_some())
                .collect();
            let Some((first_model, first_effort)) = valid.first().cloned() else {
                self.notice(
                    NoticeLevel::Error,
                    ::djg_l10n::t!("路由组「{}」没有可用的成员模型，请检查设置。", requested_model.model),
                );
                return StepOutcome::Failed(crate::FailureKind::Config);
            };
            (first_model, first_effort, Some(valid))
        } else {
            (requested_model.clone(), None, None)
        };
        let Some(provider) = h.provider(&model.provider) else {
            self.notice(NoticeLevel::Error, ::djg_l10n::t!("找不到 Provider「{}」，请检查设置。", model.provider));
            return StepOutcome::Failed(crate::FailureKind::Config);
        };
        if let Some(expected) = &meta.memory_project
            && !h
                .project_memory()
                .is_some_and(|source| source.project_id(&meta.workspace).is_ok_and(|id| id.as_ref() == Some(expected)))
        {
            self.notice(
                NoticeLevel::Error,
                ::djg_l10n::t!("这个会话的项目目录身份已变更。请重新绑定项目，或在当前目录新建对话。"),
            );
            return StepOutcome::Failed(crate::FailureKind::Config);
        }
        // 窗口还要受项目偏好里的上下文上限约束
        let (context_budget, growth) = h.session_context_budget(session, &model);
        let ContextBudget { window, reserve, budget, .. } = context_budget;
        let input_capacity = context_budget.input_capacity();

        // 项目的上下文规则读不出来就不发请求：当作没有规则放行，可能把用户排除的内容发出去
        let rules = match h.context_rules(&meta.workspace) {
            Ok(rules) => rules,
            Err(e) => {
                self.notice(
                    NoticeLevel::Error,
                    ::djg_l10n::t!("读取这个项目的上下文规则失败，为避免把被排除的内容发给模型，这一步没有发出请求：{e}"; e: e),
                );
                return StepOutcome::Failed(crate::FailureKind::Config);
            }
        };
        // 标成「不支持工具」的模型不发工具定义：有的服务（比如本机的一些模型）收到会直接报错，
        // 任务路由才能把总结这类不用工具的任务交给它们
        let tools = h.tool_schemas_for(&meta, &model);
        let breakdown = h.prompt_with_tools(&meta, &model, &tools);
        let overhead = compaction::estimate_text_tokens(&breakdown.text)
            + compaction::estimate_text_tokens(&serde_json::to_string(&tools).unwrap_or_default());
        // 用户固定的文件让压缩不掉的部分（系统提示、工具、固定内容）加上预留的输出超过了窗口：
        // 自动压缩腾不出地方，只能先让用户缩减，不能悄悄丢掉安全说明或工具定义
        let pinned = breakdown.section("pins").map_or(0, |s| compaction::estimate_text_tokens(&s.text));
        if pinned > 0 && overhead > input_capacity {
            self.notice(
                NoticeLevel::Error,
                ::djg_l10n::t!(
                    "固定的文件太多了：系统提示、工具和固定内容约 {fixed} token，加上预留的输出 {reserve}，已经超过了上下文窗口 {window}。请在「上下文」里取消固定一些文件、缩小固定的行范围，或者换一个窗口更大的模型。";
                    fixed: ::djg_l10n::units::tokens(overhead),
                    reserve: ::djg_l10n::units::tokens(reserve),
                    window: ::djg_l10n::units::tokens(window)
                ),
            );
            return StepOutcome::Failed(crate::FailureKind::Config);
        }
        if overhead > input_capacity {
            self.notice(
                NoticeLevel::Error,
                ::djg_l10n::t!("系统提示和工具定义超过上下文容量，请缩减背景资料或换用窗口更大的模型。"),
            );
            return StepOutcome::Failed(crate::FailureKind::Config);
        }
        let current_input = session.with_events(|events| {
            events
                .iter()
                .rev()
                .find_map(|event| match event.kind {
                    EventKind::UserMessage { injected: false, .. } => Some(compaction::added_tokens(&event.kind)),
                    _ => None,
                })
                .unwrap_or_default()
        });
        if overhead.saturating_add(current_input) > input_capacity {
            self.notice(
                NoticeLevel::Error,
                ::djg_l10n::t!("当前输入无法放入上下文，请保留原稿并分段发送，或换用窗口更大的模型。"),
            );
            return StepOutcome::Failed(crate::FailureKind::Protocol);
        }
        let vision = !h.model_lacks_images(&model);
        let (mut messages, pre_rev) = h.request_messages_rev(session, &rules, &model);
        compaction::apply_native_checkpoint(h, session, &model, &rules, &breakdown.text, &tools, &mut messages);
        crate::context::resolve_history_images(session, &mut messages, vision);
        if !vision {
            crate::context::strip_images(&mut messages);
        }
        let context = compaction::estimate_tokens(&messages).saturating_add(overhead);
        if settings.auto_compact
            && context <= input_capacity
            && context > budget
            && context >= self.0.compact_retry_after_tokens.load(Ordering::Relaxed)
        {
            if ts.auto_compact_cooldown > 0 {
                ts.auto_compact_cooldown -= 1;
            } else {
                self.set_status(AgentStatus::Compacting);
                let keep = h.retention_policy().keep_tokens(&settings, context_budget, growth, overhead);
                let result = if ts.drive(Signal::Pressure) != Command::Summarize
                    && settings.adaptive_compaction
                    && compaction::prune_tool_outputs(self, &model, &rules, context_budget, growth, context, cancel)
                {
                    self.abort_background_compaction();
                    Ok(())
                } else {
                    self.compact_automatically(cancel, keep).await
                };
                match result {
                    Ok(()) => {
                        ts.auto_compact_cooldown = 2;
                        self.0.compact_retry_after_tokens.store(0, Ordering::Relaxed);
                    }
                    Err(e) if ::djg_l10n::is_translation_of(compaction::NOTHING_TO_COMPACT, &e) => {
                        ts.auto_compact_cooldown = 2
                    }
                    Err(e) => {
                        ts.auto_compact_cooldown = 3;
                        self.0.compact_retry_after_tokens.store(context + (window / 20).max(256), Ordering::Relaxed);
                        self.notice(NoticeLevel::Warn, ::djg_l10n::t!("自动压缩失败：{e}"; e: e));
                    }
                }
            }
        }
        if !settings.compact_background || !settings.auto_compact {
            self.abort_background_compaction();
        } else if settings.compact_reuse_prefix
            && settings.compaction_strategy != crate::CompactionStrategy::LocalTrim
            && !meta.is_scheduled()
            && !meta.is_child()
            && context >= budget.saturating_mul(3) / 4
            && context < budget
        {
            self.start_background_compaction(cancel);
        }
        // 循环内复用已投影并套用过原生检查点与图片的消息基底；只有事件、规则或提示词变了才重推历史。
        let mut msg_cache = StepMsgCache {
            emergency: 0,
            events_rev: pre_rev,
            exclusions: rules.exclusions().to_vec(),
            roots: rules.roots().to_vec(),
            has_path_rules: rules.has_path_rules(),
            system: breakdown.text,
            tools: tools.clone(),
            base_messages: messages,
        };
        let mut emergency = 0;
        let mut pruned = false;
        let mut fail_truncated = false;
        let mut regenerate = false;
        let mut loop_retry = false;
        let continue_truncated = std::mem::take(&mut ts.pending_continuation);
        let idle = Duration::from_secs(settings.idle_timeout_secs.max(10));

        let mut attempt = 0u32;
        // 这一步里真正发出请求的次数（含重试、压缩后重发），账本按它区分每次尝试。
        let mut requests = 0u32;
        let mut context_refreshes = 0;
        let acc = loop {
            self.set_status(AgentStatus::Thinking);
            if !self.before_dispatch(cancel).await {
                return StepOutcome::Interrupted;
            }
            let Ok(rules) = h.context_rules(&meta.workspace) else {
                self.notice(NoticeLevel::Error, ::djg_l10n::t!("上下文规则已变化，请检查后重试。"));
                return StepOutcome::Failed(crate::FailureKind::Config);
            };
            ts.definitions = if h.model_uses_tools(&model) {
                h.resolved_tools(&meta).into_iter().map(|t| t.descriptor).collect()
            } else {
                Vec::new()
            };
            let tools: Vec<_> = ts.definitions.iter().map(|t| t.schema.clone()).collect();
            let breakdown = h.prompt_with_tools(&meta, &model, &tools);
            let cache_hint = breakdown.cache_hint();
            let system = breakdown.text;
            let overhead = compaction::estimate_text_tokens(&system)
                + compaction::estimate_text_tokens(&serde_json::to_string(&tools).unwrap_or_default());
            let rev_now = session.events_revision();
            let hit = msg_cache.emergency == emergency
                && msg_cache.events_rev == rev_now
                && msg_cache.has_path_rules == rules.has_path_rules()
                && msg_cache.exclusions == rules.exclusions()
                && msg_cache.roots == rules.roots()
                && msg_cache.system == system
                && msg_cache.tools == tools;
            if !hit {
                let (mut base, rev) = h.request_messages_rev(session, &rules, &model);
                if emergency == 0 {
                    compaction::apply_native_checkpoint(h, session, &model, &rules, &system, &tools, &mut base);
                }
                crate::context::resolve_history_images(session, &mut base, vision);
                if !vision {
                    crate::context::strip_images(&mut base);
                }
                msg_cache = StepMsgCache {
                    emergency,
                    events_rev: rev,
                    exclusions: rules.exclusions().to_vec(),
                    roots: rules.roots().to_vec(),
                    has_path_rules: rules.has_path_rules(),
                    system: system.clone(),
                    tools: tools.clone(),
                    base_messages: base,
                };
            }
            let mut built_rev = msg_cache.events_rev;
            let mut messages = msg_cache.base_messages.clone();
            if emergency == 0
                && !pruned
                && rules.exclusions().is_empty()
                && match ts.drive(Signal::History) {
                    Command::RetainUsers => true,
                    _ => settings.retain_recent_users_after_compaction,
                }
            {
                history::retain_users(session, &mut messages, ts.history_floor, budget.saturating_sub(overhead));
            }
            if pruned {
                history::prune_observations(&mut messages);
            }
            let mut estimated_now = compaction::estimate_tokens(&messages) + overhead;
            if emergency > 0 || estimated_now > input_capacity {
                if messages.first().is_some_and(|msg| {
                    msg.provider_data.as_ref().is_some_and(|data| data.get("native_compaction").is_some())
                }) {
                    let (raw, raw_rev) = h.request_messages_rev(session, &rules, &model);
                    messages = raw;
                    built_rev = raw_rev;
                    crate::context::resolve_history_images(session, &mut messages, vision);
                    if !vision {
                        crate::context::strip_images(&mut messages);
                    }
                }
                if settings.overflow_recovery != crate::settings::OverflowRecovery::Stop {
                    if emergency == 0
                        && !pruned
                        && match ts.drive(Signal::Overflow) {
                            Command::PruneRetry => true,
                            Command::Summarize => false,
                            _ => settings.overflow_prune_tool_outputs,
                        }
                        && history::prune_observations(&mut messages)
                    {
                        pruned = true;
                    }
                    if !pruned || emergency > 0 || compaction::estimate_tokens(&messages) + overhead > input_capacity {
                        compaction::emergency_trim(&mut messages, emergency);
                    }
                }
                estimated_now = compaction::estimate_tokens(&messages) + overhead;
                if estimated_now > input_capacity {
                    if emergency == 0 && settings.overflow_recovery != crate::settings::OverflowRecovery::Stop {
                        emergency = 1;
                        self.set_status(AgentStatus::Compacting);
                        if compaction::compact_for_overflow(self, cancel).await.is_ok() {
                            continue;
                        }
                    }
                    self.notice(
                        NoticeLevel::Error,
                        ::djg_l10n::t!("当前输入无法放入上下文，请保留原稿并分段发送，或换用窗口更大的模型。"),
                    );
                    return StepOutcome::Failed(crate::FailureKind::Protocol);
                }
            }
            if regenerate {
                messages.push(Message::user(
                    "The entire tool batch was discarded. Retry with one complete tool call and valid JSON arguments.",
                ));
            } else if loop_retry {
                messages.push(Message::user(
                    "Your previous output entered a repetition loop and was aborted. Do not repeat yourself; answer concisely and move forward.",
                ));
            } else if continue_truncated {
                messages.push(Message::user(
                    "Continue directly from where your previous message was cut off. Do not repeat any text already written.",
                ));
            }
            if let Some(todos) = pending_carryover_todos(session) {
                messages.push(Message::user(format_todo_carryover(&todos)));
            }
            let estimated_input = compaction::estimate_tokens(&messages).saturating_add(overhead);
            if estimated_input > input_capacity {
                self.notice(
                    NoticeLevel::Error,
                    ::djg_l10n::t!("当前输入无法放入上下文，请保留原稿并分段发送，或换用窗口更大的模型。"),
                );
                return StepOutcome::Failed(crate::FailureKind::Protocol);
            }
            let effective_effort = match (group_effort, meta.reasoning_effort) {
                (Some(effort), ReasoningEffort::High) => effort,
                (_, effort) => effort,
            };
            let req = LlmRequest {
                model: model.model.clone(),
                system: system.clone(),
                tools: tools.clone(),
                messages,
                max_tokens: None,
                limit_source: None,
                cache_hint,
                cache_key: None,
                temperature: None,
                reasoning_effort: effective_effort,
            };
            let last_compaction_seq = session.with_active_events(|events| {
                events.iter().rev().find(|e| matches!(e.kind, EventKind::Compaction { .. })).map(|e| e.seq)
            });
            requests += 1;
            let stale_context = AtomicBool::new(false);
            let validate = |current: &crate::ProviderConfig, outgoing: &LlmRequest| {
                let current_meta = session.meta();
                let current_rules = h.context_rules(&current_meta.workspace).map_err(LlmError::Config)?;
                let current_tools = h.tool_schemas_for(&current_meta, &model);
                // derive_context 是 (events_rev, rules 排除/根目录, workspace, target model) 的纯函数：
                // 事件版本号未变且规则未变时，重推出来的历史必然与已构建历史完全一致，无需再深拷贝整份历史比对。
                // 多账号轮换只切换本次请求的 api_key，不视作配置变更。
                if !current.same_except_active_key(&provider)
                    || current_meta.workspace != meta.workspace
                    || current_meta.reasoning_effort != meta.reasoning_effort
                    || outgoing.messages.first().is_some_and(|message| {
                        message.provider_data.as_ref().is_some_and(|data| data.get("native_compaction").is_some())
                    }) && !h
                        .adapter(&current.protocol)
                        .is_some_and(|adapter| adapter.supports_native_compaction(current, &model.model))
                    || rules.exclusions() != current_rules.exclusions()
                    || rules.roots() != current_rules.roots()
                    || current_rules.has_path_rules() != rules.has_path_rules()
                    || turn_model.cloned().or_else(|| self.resolve_model(&current_meta)).as_ref()
                        != Some(&requested_model)
                    || current_tools != outgoing.tools
                    || h.prompt_with_tools(&current_meta, &model, &current_tools).text != outgoing.system
                    || session.events_revision() != built_rev
                {
                    stale_context.store(true, Ordering::Relaxed);
                    return Err(LlmError::Config(::djg_l10n::t!("等待发送期间上下文发生了变化，请重试。").into()));
                }
                Ok(())
            };
            let req_has_images = req.messages.iter().any(|m| m.parts.iter().any(|p| matches!(p, Part::Image { .. })));
            match self
                .stream_once(
                    &requested_model,
                    resolved_group_candidates.as_deref(),
                    req,
                    requests,
                    cancel,
                    idle,
                    &validate,
                )
                .await
            {
                StreamEnd::Done(mut acc) => {
                    if matches!(acc.finish, Some(FinishReason::Stop | FinishReason::ToolCalls))
                        && let Some(usage) = &acc.usage
                    {
                        session.record_context_usage(
                            &model,
                            &crate::harness::model_recipient(&provider),
                            estimated_input,
                            usage.input_tokens,
                        );
                        if usage.knows_cache_hit() {
                            let cur = cache_probe_from(
                                &model.label(),
                                &tools,
                                &system,
                                cache_hint,
                                last_compaction_seq,
                                usage.cache_read_tokens,
                            );
                            let mut slot = self.0.cache_probe.lock();
                            if let Some(prev) = slot.as_ref()
                                && prev.cache_read_tokens >= 1024
                                && cur.cache_read_tokens.saturating_mul(2) < prev.cache_read_tokens
                            {
                                let reasons = cache_miss_reasons(prev, &cur);
                                let joined = reasons.join(",");
                                self.0.harness.record_cache_miss(&session.id, &joined);
                                log::info!(
                                    "提示词缓存命中下降：session={} model={} prev_read={} cur_read={} reasons={}",
                                    session.id,
                                    cur.model,
                                    prev.cache_read_tokens,
                                    cur.cache_read_tokens,
                                    joined
                                );
                            }
                            *slot = Some(cur);
                        }
                    }
                    let has_calls = !acc.calls.is_empty() || acc.invalid_batch;
                    let malformed = acc.invalid_batch
                        || acc.calls.iter().any(|r| {
                            if r.name.trim().is_empty() {
                                return true;
                            }
                            let args = if r.args.trim().is_empty() { "{}" } else { &r.args };
                            let Ok(Value::Object(args)) = serde_json::from_str::<Value>(args) else { return true };
                            tools
                                .iter()
                                .find(|t| t.name == r.name)
                                .and_then(|t| t.parameters.get("required"))
                                .and_then(Value::as_array)
                                .is_some_and(|keys| {
                                    keys.iter()
                                        .filter_map(Value::as_str)
                                        .any(|k| args.get(k).is_none_or(Value::is_null))
                                })
                        });
                    if has_calls
                        && !acc.invalid_batch
                        && acc.finish == Some(FinishReason::Length)
                        && acc.calls.iter().all(|c| !c.name.trim().is_empty())
                        && match ts.drive(Signal::TruncatedCalls) {
                            Command::FailCalls => true,
                            _ => settings.truncated_tool_calls == crate::settings::TruncatedToolCallsPolicy::FailEach,
                        }
                    {
                        // 不信任任何一项的参数，私有供应商数据也可能携带截断的参数。
                        for call in &mut acc.calls {
                            call.args.clear();
                        }
                        acc.provider_data = None;
                        fail_truncated = true;
                        break acc;
                    }
                    if has_calls && (malformed || acc.finish != Some(FinishReason::ToolCalls)) {
                        self.live(LiveEvent::Reset);
                        if attempt == 0
                            && settings.max_retries > 0
                            && matches!(acc.finish, Some(FinishReason::Length | FinishReason::ToolCalls))
                        {
                            attempt += 1;
                            self.notice(
                                NoticeLevel::Warn,
                                ::djg_l10n::t!("工具调用不完整，整批未执行，正在重新生成。"),
                            );
                            regenerate = true;
                            continue;
                        }
                        self.notice(NoticeLevel::Error, ::djg_l10n::t!("工具调用不完整，已停止，整批调用均未执行。"));
                        return StepOutcome::Failed(crate::FailureKind::Protocol);
                    }
                    if acc.finish.is_none() || (!has_calls && acc.finish == Some(FinishReason::ToolCalls)) {
                        acc.finish = Some(FinishReason::Error);
                    }
                    break acc;
                }
                StreamEnd::LoopDetected(mut acc) => {
                    self.live(LiveEvent::Reset);
                    if !loop_retry && attempt == 0 && settings.max_retries > 0 {
                        attempt += 1;
                        loop_retry = true;
                        self.notice(
                            NoticeLevel::Warn,
                            ::djg_l10n::t!("检测到模型输出陷入重复循环，已中止并尝试重新生成。"),
                        );
                        continue;
                    }
                    // 重试后仍复读：裁去尾部重复垃圾，保留有效前缀，并明确标记为 LoopAborted（非正常完成）。
                    if let Some(cut) = detect_repetition_loop(&acc.text) {
                        acc.text.truncate(cut);
                    }
                    if let Some(cut) = detect_repetition_loop(&acc.reasoning) {
                        acc.reasoning.truncate(cut);
                    }
                    acc.calls.clear();
                    acc.finish = Some(FinishReason::LoopAborted);
                    self.notice(NoticeLevel::Warn, ::djg_l10n::t!("模型输出出现持续重复循环，已自动中止以节省用量。"));
                    break acc;
                }
                StreamEnd::Cancelled(acc) => {
                    self.finish_interrupted(acc, &model);
                    return StepOutcome::Interrupted;
                }
                StreamEnd::Failed(err) => {
                    self.live(LiveEvent::Reset);
                    if cancel.is_cancelled() {
                        return StepOutcome::Interrupted;
                    }
                    if stale_context.load(Ordering::Relaxed) && context_refreshes < 2 {
                        context_refreshes += 1;
                        continue;
                    }
                    if matches!(err, LlmError::ContextOverflow(_))
                        && emergency < 2
                        && settings.overflow_recovery != crate::settings::OverflowRecovery::Stop
                    {
                        // 服务端实际拒绝后的同一步重试。只有请求正文真的变短才值得重发。
                        if !pruned
                            && emergency == 0
                            && match ts.drive(Signal::Overflow) {
                                Command::PruneRetry => true,
                                Command::Summarize => false,
                                _ => settings.overflow_prune_tool_outputs,
                            }
                            && history::prune_observations(&mut msg_cache.base_messages)
                        {
                            pruned = true;
                            self.notice(
                                NoticeLevel::Info,
                                ::djg_l10n::t!("上下文超限，已保留工具输出首尾，正在重试。"),
                            );
                            continue;
                        }
                        emergency += 1;
                        self.notice(NoticeLevel::Info, ::djg_l10n::t!("上下文超出模型限制，正在压缩后重试…"));
                        self.set_status(AgentStatus::Compacting);
                        if let Err(e) = compaction::compact_for_overflow(self, cancel).await
                            && !::djg_l10n::is_translation_of(compaction::NOTHING_TO_COMPACT, &e)
                        {
                            self.notice(NoticeLevel::Warn, ::djg_l10n::t!("上下文超出模型限制，且压缩失败：{e}"; e: e));
                        }
                        if cancel.is_cancelled() {
                            return StepOutcome::Interrupted;
                        }
                        continue;
                    }
                    if err.retryable() && attempt < settings.max_retries {
                        attempt += 1;
                        let delay = err.retry_after().unwrap_or_else(|| backoff(attempt));
                        let delay_ms = delay.as_millis() as u64;
                        self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::BackoffStarted {
                            run_id: self.run_id(),
                            attempt,
                            delay_ms,
                        }));
                        self.live(LiveEvent::Retrying { attempt, delay_ms, message: err.to_string() });
                        if !wait_backoff_or_cancel(cancel, delay).await {
                            return StepOutcome::Interrupted;
                        }
                        continue;
                    }
                    if req_has_images
                        && matches!(&err, LlmError::BadRequest { message, .. } if crate::llm::looks_like_image_unsupported(message))
                    {
                        h.mark_model_image_unsupported(&model);
                        self.notice(
                            NoticeLevel::Warn,
                            ::djg_l10n::t!("当前模型不支持图片输入，已记录到本地缓存；下次请求将自动删除图片。"),
                        );
                    }
                    self.notice(NoticeLevel::Error, error_text(&err));
                    return StepOutcome::Failed(crate::FailureKind::from_llm(&err));
                }
            }
        };

        let StepAcc { text, reasoning, calls, usage, finish, provider_data, meter, .. } = acc;
        let timing = meter.finish(usage.as_ref(), !reasoning.is_empty());
        let tool_calls = finalize_calls(calls);
        let finish = finish.unwrap_or(if tool_calls.is_empty() { FinishReason::Stop } else { FinishReason::ToolCalls });
        let mut recorded_calls = tool_calls.clone();
        let mut concealed = false;
        for call in &mut recorded_calls {
            concealed |= crate::memory::omit_memory_argument(call);
        }
        session.append_for_run(
            EventKind::AssistantMessage {
                text: text.clone(),
                reasoning: (!concealed && !reasoning.is_empty()).then(|| reasoning.clone()),
                tool_calls: recorded_calls,
                usage,
                finish,
                model: Some(model.clone()),
                provider_data: if concealed { None } else { provider_data },
                timing,
            },
            self.run_id(),
        );

        // 模型给出的调用尚未审批。完整驱动只能整体接受或拒绝，实际参数由宿主持有。
        if let Some(driver) = &mut ts.driver
            && !fail_truncated
        {
            driver.event = Some(djg_protocol::DriverEvent::Model { text, finish, calls: tool_calls.clone() });
            driver.pending = tool_calls;
            return StepOutcome::Continue;
        }
        if tool_calls.is_empty() {
            match finish {
                FinishReason::Length => {
                    if ts.drive(Signal::TruncatedText) != Command::Finish
                        && !text.trim().is_empty()
                        && ts.length_continuations < 1
                        && !cancel.is_cancelled()
                    {
                        ts.length_continuations += 1;
                        ts.pending_continuation = true;
                        self.notice(NoticeLevel::Info, ::djg_l10n::t!("输出达到单次长度上限，正在自动续写剩余内容…"));
                        return StepOutcome::Continue;
                    }
                    self.notice(
                        NoticeLevel::Warn,
                        ::djg_l10n::t!("模型输出达到长度上限，内容被截断。可以回复「继续」让它接着写。"),
                    );
                }
                FinishReason::ContentFilter => {
                    self.notice(NoticeLevel::Warn, ::djg_l10n::t!("内容被服务端的安全策略拦截。"))
                }
                FinishReason::LoopAborted => {
                    return StepOutcome::Failed(crate::FailureKind::Protocol);
                }
                _ => {
                    if text.trim().is_empty() && reasoning.trim().is_empty() {
                        self.notice(NoticeLevel::Warn, ::djg_l10n::t!("模型没有返回任何内容。"));
                    }
                }
            }
            return StepOutcome::Finished;
        }

        self.run_batch(tool_calls, ts, cancel, fail_truncated).await
    }

    async fn run_batch(
        &self,
        tool_calls: Vec<ToolCall>,
        ts: &mut TurnState,
        cancel: &CancellationToken,
        fail_truncated: bool,
    ) -> StepOutcome {
        let session = &self.0.session;
        self.set_status(AgentStatus::RunningTools);
        let signature = tool_calls
            .iter()
            .map(|c| (&c.name, &c.arguments, ts.definition(&c.name).map(|d| &d.identity)))
            .collect::<Vec<_>>();
        let fingerprint = crate::tool::content_digest(&serde_json::to_vec(&signature).unwrap_or_default());
        let count = tool_calls.len();
        let driver_order = ts.driver.as_ref().map(|_| {
            tool_calls.iter().enumerate().map(|(i, c)| (c.id.clone(), i)).collect::<std::collections::HashMap<_, _>>()
        });
        let only_reads = tool_calls.iter().all(|c| ts.definition(&c.name).is_some_and(|d| d.capabilities.is_query()));
        let edits: Vec<_> = if ts.workflow.is_some() {
            tool_calls
                .iter()
                .filter(|c| ts.definition(&c.name).is_some_and(|d| d.capabilities.has(crate::ToolEffect::Write)))
                .map(|c| c.id.clone())
                .collect()
        } else {
            vec![]
        };
        if fail_truncated {
            for call in tool_calls {
                self.record_result(
                    &call,
                    ToolOutput::err(::djg_l10n::t!("模型输出被截断，整批工具均未执行。请重新提交完整的调用。")),
                    Instant::now(),
                    cancel,
                )
                .await;
            }
        } else {
            self.execute_calls(tool_calls, cancel, ts).await;
        }
        if cancel.is_cancelled() {
            return StepOutcome::Interrupted;
        }
        // 只比较无副作用的查询。命令轮询、后台任务等待以及有变化的输出不受影响。
        let read = only_reads.then(|| {
            session.with_events(|events| {
                let mut results = events
                    .iter()
                    .rev()
                    .filter_map(|e| match &e.kind {
                        EventKind::ToolResult { content, .. } => Some(crate::tool::content_digest(content.as_bytes())),
                        _ => None,
                    })
                    .take(count)
                    .collect::<Vec<_>>();
                results.sort_unstable();
                (fingerprint.clone(), results)
            })
        });
        if read.is_some() && ts.last_read == read {
            ts.unchanged_reads += 1;
        } else {
            ts.unchanged_reads = 1;
        }
        ts.last_read = read;
        if ts.unchanged_reads >= 5 {
            self.notice(
                NoticeLevel::Error,
                ::djg_l10n::t!("连续五次查询的参数和结果都相同，已暂停。请换一种方式继续。"),
            );
            return StepOutcome::Failed(crate::FailureKind::Loop);
        }
        let failed = session.last_batch_failed(count);
        if let Some(workflow) = &ts.workflow {
            let edited = !edits.is_empty()
                && session.with_events(|events| {
                    events
                        .iter()
                        .rev()
                        .filter_map(|e| match &e.kind {
                            EventKind::ToolResult { call_id, is_error, .. } => Some((call_id, is_error)),
                            _ => None,
                        })
                        .take(count)
                        .any(|(id, error)| !error && edits.contains(id))
                });
            workflow.after_tools(failed, ts.unchanged_reads > 1, edited);
        }
        if failed {
            if ts.last_failure.as_ref() != Some(&fingerprint) {
                ts.failures = 0;
            }
            ts.last_failure = Some(fingerprint);
            ts.failures += 1;
            if ts.failures >= 3 {
                self.notice(
                    NoticeLevel::Error,
                    ::djg_l10n::t!("相同的工具调用已连续失败三次，已暂停。请检查错误后再继续。"),
                );
                return StepOutcome::Failed(crate::FailureKind::ToolFailed);
            }
            if ts.failures == 2 {
                self.append_inbound(Inbound::Injected(
                    ::djg_l10n::t!("相同的工具调用已连续失败两次，请换一种方法。").into(),
                ));
            }
        } else {
            ts.failures = 0;
        }
        if cancel.is_cancelled() {
            return StepOutcome::Interrupted;
        }
        let decision = ts.drive(if failed { Signal::ToolsFailed } else { Signal::ToolsDone });
        if let Some(driver) = &mut ts.driver {
            driver.event = Some(self.driver_results(count, driver_order.as_ref()));
            StepOutcome::Continue
        } else if decision == Command::Checkpoint {
            StepOutcome::Finished
        } else {
            StepOutcome::Continue
        }
    }

    pub(super) fn run_id(&self) -> Option<uuid::Uuid> {
        self.snapshot().map(|s| s.run_id)
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_once(
        &self,
        model: &ModelRef,
        pre_resolved_candidates: Option<&[(ModelRef, Option<ReasoningEffort>)]>,
        req: LlmRequest,
        attempt: u32,
        cancel: &CancellationToken,
        idle: Duration,
        validate: &(dyn Fn(&crate::ProviderConfig, &LlmRequest) -> Result<(), LlmError> + Sync),
    ) -> StreamEnd {
        let mut acc = StepAcc::default();
        let req_started = Instant::now();
        let request_id = crate::harness::new_id();
        let run_id = self.run_id();
        let mut saw_first_chunk = false;
        self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelAttemptStarted {
            run_id,
            attempt,
            request_id: request_id.clone(),
        }));
        let mut stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelAttemptEnded {
                    run_id,
                    request_id,
                    duration_ms: req_started.elapsed().as_millis() as u64,
                    state: crate::diagnostics::ActivityState::Cancelled,
                    failure: None,
                }));
                return StreamEnd::Cancelled(acc);
            }
            s = self.0.harness.llm_stream_with_candidates(
                &self.0.session,
                model,
                pre_resolved_candidates,
                if self.0.session.meta().is_child() {
                    crate::billing::RequestPurpose::Child
                } else {
                    crate::billing::RequestPurpose::Chat
                },
                attempt,
                req,
                false,
                validate,
            ) => match s {
                Ok(s) => s,
                Err(e) => {
                    let state = if e.retryable() {
                        crate::diagnostics::ActivityState::Retrying
                    } else {
                        crate::diagnostics::ActivityState::Failed
                    };
                    self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelAttemptEnded {
                        run_id,
                        request_id,
                        duration_ms: req_started.elapsed().as_millis() as u64,
                        state,
                        failure: Some(crate::FailureKind::from_llm(&e)),
                    }));
                    return StreamEnd::Failed(e);
                }
            },
        };
        let mut last_loop_check_bytes = 0usize;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelAttemptEnded {
                        run_id,
                        request_id,
                        duration_ms: req_started.elapsed().as_millis() as u64,
                        state: crate::diagnostics::ActivityState::Cancelled,
                        failure: None,
                    }));
                    return StreamEnd::Cancelled(acc);
                }
                n = tokio::time::timeout(idle, stream.next()) => n,
            };
            match next {
                Err(_) => {
                    self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelAttemptEnded {
                        run_id,
                        request_id,
                        duration_ms: req_started.elapsed().as_millis() as u64,
                        state: crate::diagnostics::ActivityState::Failed,
                        failure: Some(crate::FailureKind::from_llm(&LlmError::IdleTimeout)),
                    }));
                    return StreamEnd::Failed(LlmError::IdleTimeout);
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    let state = if e.retryable() {
                        crate::diagnostics::ActivityState::Retrying
                    } else {
                        crate::diagnostics::ActivityState::Failed
                    };
                    self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelAttemptEnded {
                        run_id,
                        request_id,
                        duration_ms: req_started.elapsed().as_millis() as u64,
                        state,
                        failure: Some(crate::FailureKind::from_llm(&e)),
                    }));
                    return StreamEnd::Failed(e);
                }
                Ok(Some(Ok(chunk))) => {
                    if !saw_first_chunk {
                        saw_first_chunk = true;
                        self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelFirstChunk {
                            run_id,
                            request_id: request_id.clone(),
                            ttft_ms: req_started.elapsed().as_millis() as u64,
                        }));
                    }
                    let tokens = self.apply_chunk(&mut acc, chunk);
                    if tokens > 0.0
                        && let Some((tps, tokens)) = acc.meter.record(Instant::now(), tokens)
                    {
                        self.live(LiveEvent::Throughput { tps, tokens });
                    }
                    let total_bytes = acc.text.len() + acc.reasoning.len();
                    if total_bytes.saturating_sub(last_loop_check_bytes) >= 128 {
                        last_loop_check_bytes = total_bytes;
                        if detect_repetition_loop(&acc.text).is_some()
                            || detect_repetition_loop(&acc.reasoning).is_some()
                        {
                            self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelAttemptEnded {
                                run_id,
                                request_id,
                                duration_ms: req_started.elapsed().as_millis() as u64,
                                state: crate::diagnostics::ActivityState::Failed,
                                failure: None,
                            }));
                            return StreamEnd::LoopDetected(acc);
                        }
                    }
                }
            }
        }
        self.live(LiveEvent::Diagnostic(crate::diagnostics::DiagnosticEvent::ModelAttemptEnded {
            run_id,
            request_id,
            duration_ms: req_started.elapsed().as_millis() as u64,
            state: crate::diagnostics::ActivityState::Done,
            failure: None,
        }));
        StreamEnd::Done(acc)
    }

    /// 把一块流式内容并进这一步；返回这块内容约合多少 token（不是内容的块返回 0），用来量速度。
    fn apply_chunk(&self, acc: &mut StepAcc, chunk: StreamChunk) -> f32 {
        match chunk {
            StreamChunk::Text(t) => {
                if t.is_empty() {
                    return 0.0;
                }
                let tokens = rough_tokens(&t);
                acc.text.push_str(&t);
                self.live(LiveEvent::TextDelta(t));
                tokens
            }
            StreamChunk::Reasoning(t) => {
                if t.is_empty() {
                    return 0.0;
                }
                let tokens = rough_tokens(&t);
                acc.reasoning.push_str(&t);
                self.live(LiveEvent::ReasoningDelta(t));
                tokens
            }
            StreamChunk::ToolCallDelta { index, id, name, arguments } => {
                if index >= 128 {
                    acc.invalid_batch = true;
                    return 0.0;
                }
                let tokens = name.as_deref().map_or(0.0, rough_tokens) + rough_tokens(&arguments);
                if acc.calls.len() <= index {
                    acc.calls.resize(index + 1, RawCall::default());
                }
                let c = &mut acc.calls[index];
                if let Some(id) = &id
                    && c.id.is_empty()
                {
                    c.id = id.clone();
                }
                if let Some(n) = &name
                    && c.name.is_empty()
                {
                    c.name = n.clone();
                }
                c.args.push_str(&arguments);
                let delta = if c.name == crate::memory::PROPOSE_MEMORY_TOOL || c.name.is_empty() {
                    String::new()
                } else {
                    arguments
                };
                self.live(LiveEvent::ToolArgs { index, call_id: id, name, delta });
                tokens
            }
            StreamChunk::ProviderData(v) => {
                acc.provider_data = Some(v);
                0.0
            }
            StreamChunk::Usage(u) => {
                acc.usage = Some(u);
                0.0
            }
            StreamChunk::Finish(r) => {
                acc.finish = Some(r);
                0.0
            }
        }
    }

    /// 流被用户中断：保留已输出的文字，丢弃不完整的工具调用。
    /// 私有回传数据（思考签名）也不留：它对应的是完整的一步，残缺的这一步没有可信的签名。
    fn finish_interrupted(&self, acc: StepAcc, model: &ModelRef) {
        if acc.text.trim().is_empty() {
            return;
        }
        let timing = acc.meter.finish(acc.usage.as_ref(), !acc.reasoning.is_empty());
        self.0.session.append_for_run(
            EventKind::AssistantMessage {
                text: acc.text,
                reasoning: (!acc.reasoning.is_empty()).then_some(acc.reasoning),
                tool_calls: Vec::new(),
                usage: acc.usage,
                finish: FinishReason::Interrupted,
                model: Some(model.clone()),
                provider_data: None,
                timing,
            },
            self.run_id(),
        );
    }

    // ---- 工具执行 ----

    async fn record_result(
        &self,
        call: &ToolCall,
        out: ToolOutput,
        started: Instant,
        cancel: &CancellationToken,
    ) -> bool {
        let mut content = self.finalize_text(call, &out.text);
        let expected = out.images.len();
        let images = self.save_images(&call.id, out.images);
        let mut is_error = out.is_error;
        if images.len() < expected {
            content.push_str(&::djg_l10n::t!(
                "\n有 {} 张图片未能保存。请检查磁盘空间和目录权限。",
                expected - images.len()
            ));
            if matches!(call.name.as_str(), "browser" | "computer") {
                content.push_str(::djg_l10n::t!("请用 full: true 重新观察，不要重复提交之前的操作。"));
            }
            is_error = true;
        }
        self.0
            .session
            .append_async_for_run(
                self.run_id(),
                EventKind::ToolResult {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    content,
                    is_error,
                    status: Some(if !is_error {
                        RunStatus::Done
                    } else if cancel.is_cancelled() {
                        RunStatus::Interrupted
                    } else {
                        RunStatus::Failed
                    }),
                    display: out.display,
                    duration_ms: started.elapsed().as_millis() as u64,
                    images,
                },
            )
            .await;
        is_error
    }

    /// 工具带回的图片存进会话的 artifacts 目录，事件里只留引用。保留可用图片，调用方检查数量并报告缺失。
    fn save_images(&self, call_id: &str, images: Vec<ToolImageData>) -> Vec<ToolImage> {
        if images.is_empty() {
            return Vec::new();
        }
        let dir = self.0.session.artifact_dir();
        if std::fs::create_dir_all(&dir).is_err() {
            return Vec::new();
        }
        let stem = format!("{}-{}", safe_file_stem(call_id).chars().take(80).collect::<String>(), crate::new_id());
        images
            .into_iter()
            .enumerate()
            .filter_map(|(i, img)| {
                let ext = match img.media_type.as_str() {
                    "image/png" => "png",
                    "image/jpeg" => "jpg",
                    "image/webp" => "webp",
                    _ => "img",
                };
                let file = format!("{stem}.{}.{ext}", i + 1);
                std::fs::write(dir.join(&file), &img.bytes).ok()?;
                Some(ToolImage { file, media_type: img.media_type, width: img.width, height: img.height })
            })
            .collect()
    }

    fn finalize_text(&self, call: &ToolCall, text: &str) -> String {
        let limit = self.0.harness.tool_output_chars(&self.0.session);
        let (shown, truncated) = limit_text(text, limit);
        if !truncated {
            return shown;
        }
        let dir = self.0.session.artifact_dir();
        let id = crate::new_id();
        let origin = self
            .0
            .session
            .with_active_events(|events| {
                events.iter().rev().find_map(|event| match &event.kind {
                    EventKind::ToolCall { call_id, .. } if call_id == &call.id => {
                        Some(compaction::OutputOrigin::Call(event.seq))
                    }
                    _ => None,
                })
            })
            .unwrap_or(compaction::OutputOrigin::Unknown);
        let saved = compaction::persist_output(&dir, &id, text, &origin).is_ok();
        if saved {
            ::djg_l10n::t!("{shown}\n\n[输出过长已截断。用 read_output 工具分段读取，output_id 为 {id}。]"; shown: shown,id:id)
        } else {
            shown
        }
    }

    // ---- 标题 ----

    fn maybe_generate_title(&self) {
        let h = &self.0.harness;
        let meta = self.0.session.meta();
        if meta.is_child() || meta.title_locked || !h.settings().auto_title {
            return;
        }
        let Some(model) = self.resolve_model(&meta) else {
            return;
        };
        let (first_user, first_assistant) = self.0.session.with_events(|events| {
            let first_user = events.iter().find_map(|e| match &e.kind {
                EventKind::UserMessage { parts, injected: false, .. } => Some(
                    parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            });
            let first_assistant = events.iter().find_map(|e| match &e.kind {
                EventKind::AssistantMessage { text, .. } if !text.trim().is_empty() => Some(text.clone()),
                _ => None,
            });
            (first_user, first_assistant)
        });
        let (Some(user), Some(assistant)) = (first_user, first_assistant) else {
            return;
        };
        if self.0.title_pending.swap(true, Ordering::SeqCst) {
            return;
        }
        let this = self.clone();
        h.spawn(async move {
            // 无论正常结束、提前返回还是 panic，都要把 title_pending 复位
            struct Reset(Agent);
            impl Drop for Reset {
                fn drop(&mut self) {
                    self.0.0.title_pending.store(false, Ordering::SeqCst);
                }
            }
            let _reset = Reset(this.clone());
            let prompt =
                ::djg_l10n::t!("用户的第一条消息：\n{}\n\n助手回复的开头：\n{}",
                clip(&user, 600),
                clip(&assistant, 400)
            );
            let result = this
                .0
                .harness
                .complete_text(
                    &this.0.session,
                    &model,
                    crate::billing::RequestPurpose::Title,
                    ::djg_l10n::t!("你负责给对话起标题。只输出标题本身：不超过 14 个汉字或 6 个英文单词；不要引号、句号、前缀或任何解释；使用用户的语言。").to_string(),
                    vec![Message::user(prompt)],
                    Some(48),
                    ReasoningEffort::Off,
                    &CancellationToken::new(),
                )
                .await;
            if let Ok(raw) = result {
                let title = clean_title(&raw);
                if !title.is_empty() && let Ok(_writer) = this.0.session.claim_writer() && !this.0.session.meta().title_locked {
                    this.0.session.append(EventKind::TitleChanged {
                        title,
                        locked: true,
                    });
                }
            }
        });
    }
}

/// 把 call id 变成可以放进文件名的片段。
fn safe_file_stem(call_id: &str) -> String {
    call_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect()
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn clean_title(raw: &str) -> String {
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let line = line.trim_start_matches(['#', '*', '-', ' ']).trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '“' | '”' | '‘' | '’' | '「' | '」' | '《' | '》' | '`' | '。' | '.' | '！' | '!' | ' '
        )
    });
    let line = line.strip_prefix(::djg_l10n::t!("标题：")).unwrap_or(line).trim();
    line.chars().take(30).collect()
}

fn backoff(attempt: u32) -> Duration {
    let base = 1000u64 * (1u64 << (attempt.saturating_sub(1)).min(5));
    let jitter = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_millis() as u64 % 400)
        .unwrap_or(0);
    Duration::from_millis(base.min(20_000) + jitter)
}

fn error_text(err: &LlmError) -> String {
    match err {
        LlmError::Auth(_) => ::djg_l10n::t!("{err}\n请在「设置 → 模型服务」里检查 API Key 与服务地址。"; err: err),
        LlmError::Config(_) | LlmError::Budget(_) => err.to_string(),
        _ => ::djg_l10n::t!("模型请求失败：{err}"; err: err),
    }
}

fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

/// 若本轮（最后一条非注入 `UserMessage` 之后）尚未更新待办清单，
/// 且上一轮留下了未完成的待办，则返回该待办列表，供注入到对话末尾。
fn pending_carryover_todos(session: &Session) -> Option<Vec<crate::tool::TodoItem>> {
    session.with_active_events(pending_carryover_todos_in_events)
}

fn pending_carryover_todos_in_events(events: &[crate::SessionEvent]) -> Option<Vec<crate::tool::TodoItem>> {
    let last_user_ix = events.iter().rposition(|e| matches!(e.kind, EventKind::UserMessage { injected: false, .. }))?;
    let updated_this_turn = events[last_user_ix + 1..].iter().any(|e| {
        matches!(&e.kind, EventKind::ToolResult { display: Some(crate::tool::ToolDisplay::Todos { .. }), .. })
    });
    if updated_this_turn {
        return None;
    }
    let prev_todos = events[..last_user_ix].iter().rev().find_map(|e| match &e.kind {
        EventKind::ToolResult { display: Some(crate::tool::ToolDisplay::Todos { items }), .. } => Some(items),
        _ => None,
    })?;
    crate::tool::has_incomplete_todos(prev_todos).then(|| prev_todos.to_vec())
}

fn format_todo_carryover(todos: &[crate::tool::TodoItem]) -> String {
    let mut lines = String::from("<system-reminder>\nPrevious turn ended with an incomplete todo list:\n");
    for item in todos {
        let status = match item.status {
            crate::tool::TodoStatus::Pending => "pending",
            crate::tool::TodoStatus::InProgress => "in_progress",
            crate::tool::TodoStatus::Completed => "completed",
        };
        lines.push_str(&format!("- [{status}] {}\n", item.content));
    }
    lines.push_str(
        "\nReview this list against the current conversation and workspace state:\n\
- If any items are still unfinished and relevant, continue completing them and update their status with `todo_write`.\n\
- If they are already completed, mark them `completed` with `todo_write`.\n\
- If new steps are needed, update the list with `todo_write`.\n\
</system-reminder>",
    );
    lines
}

fn finalize_calls(raw: Vec<RawCall>) -> Vec<ToolCall> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for r in raw {
        if r.name.trim().is_empty() {
            continue;
        }
        let mut id = if r.id.is_empty() { format!("call_{}", short_id()) } else { r.id };
        while !seen.insert(id.clone()) {
            id = format!("{id}_{}", short_id());
        }
        let arguments = if r.args.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str::<Value>(&r.args) {
                Ok(v) => v,
                Err(_) => Value::String(r.args),
            }
        };
        out.push(ToolCall { id, name: r.name, arguments });
    }
    out
}

/// 检测流式文本/推理末尾是否陷入复读死循环；命中时返回建议保留的前缀字节位置（保证落在 UTF-8 边界）。
fn detect_repetition_loop(s: &str) -> Option<usize> {
    const WINDOW_BYTES: usize = 3072;
    const BLOCK_REPEATS: usize = 5;
    const MIN_BLOCK: usize = 48;
    const MAX_BLOCK: usize = 512;
    const LINE_REPEATS: usize = 8;

    if s.len() < MIN_BLOCK * BLOCK_REPEATS {
        return None;
    }

    // 仅扫描末尾 WINDOW_BYTES 窗口，对齐到合法 UTF-8 起点
    let mut start = s.len().saturating_sub(WINDOW_BYTES);
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    let tail = &s[start..];
    let n = tail.len();

    // 模式 A：检查末尾是否存在周期 P ∈ [48, 512] 字节、连续出现 5 次的完全相同块
    let max_p = MAX_BLOCK.min(n / BLOCK_REPEATS);
    let mut p = MIN_BLOCK;
    while p <= max_p {
        let block_start = n - p;
        if tail.is_char_boundary(block_start) {
            let unit = &tail[block_start..];
            // 忽略纯空白或纯标点/分隔线（如 Markdown 表格线、横线）
            let meaningful = unit.chars().filter(|c| c.is_alphanumeric()).count() >= 8;
            if meaningful {
                let mut matched = true;
                for k in 2..=BLOCK_REPEATS {
                    let prev_start = n - k * p;
                    let prev_end = n - (k - 1) * p;
                    if !tail.is_char_boundary(prev_start) || &tail[prev_start..prev_end] != unit {
                        matched = false;
                        break;
                    }
                }
                if matched {
                    // 保留首次出现的 1 份，裁掉后面 4 份复读
                    let cut = start + (n - (BLOCK_REPEATS - 1) * p);
                    return Some(cut);
                }
            }
        }
        p += 1;
    }

    // 模式 B：检查末尾连续 8 条非空长行完全一致
    let recent_lines: Vec<&str> =
        tail.lines().rev().map(str::trim).filter(|l| !l.is_empty()).take(LINE_REPEATS).collect();
    if recent_lines.len() == LINE_REPEATS {
        let first = recent_lines[0];
        let meaningful = first.len() >= 24 && first.chars().filter(|c| c.is_alphanumeric()).count() >= 8;
        if meaningful && recent_lines.iter().all(|&l| l == first) {
            let approx_cut = start + n.saturating_sub(first.len() * (LINE_REPEATS - 1));
            let mut cut = approx_cut.min(s.len());
            while cut > 0 && !s.is_char_boundary(cut) {
                cut -= 1;
            }
            return Some(cut);
        }
    }

    None
}

/// 可取消的退避等待：`true` 表示退避完成，`false` 表示已取消（同时就绪时取消优先）。
pub async fn wait_backoff_or_cancel(cancel: &CancellationToken, delay: Duration) -> bool {
    if cancel.is_cancelled() {
        return false;
    }
    tokio::select! {
        biased;
        _ = cancel.cancelled() => false,
        _ = tokio::time::sleep(delay) => !cancel.is_cancelled(),
    }
}

#[cfg(test)]
mod todo_carryover_tests {
    use super::{format_todo_carryover, pending_carryover_todos_in_events};
    use crate::tool::{TodoItem, TodoStatus, ToolDisplay};
    use crate::{EventKind, Part, SessionEvent};

    fn ev(seq: u64, kind: EventKind) -> SessionEvent {
        SessionEvent { seq, ts: chrono::Utc::now(), run_id: None, kind }
    }

    fn user(seq: u64, injected: bool) -> SessionEvent {
        ev(seq, EventKind::UserMessage { parts: vec![Part::text("next")], injected, queued_id: None, model: None })
    }

    fn todo(seq: u64, status: TodoStatus) -> SessionEvent {
        ev(
            seq,
            EventKind::ToolResult {
                call_id: format!("c{seq}"),
                name: "todo_write".into(),
                content: "ok".into(),
                is_error: false,
                display: Some(ToolDisplay::Todos {
                    items: vec![TodoItem { content: "完成测试".into(), status, active_form: None }],
                }),
                duration_ms: 1,
                images: vec![],
                status: None,
            },
        )
    }

    #[test]
    fn carries_incomplete_todos_into_next_turn_until_updated() {
        let events = vec![user(1, false), todo(2, TodoStatus::InProgress), user(3, false)];
        let carried = pending_carryover_todos_in_events(&events).expect("should carry over incomplete todos");
        assert_eq!(carried.len(), 1);
        assert!(format_todo_carryover(&carried).contains("[in_progress] 完成测试"));

        // 本轮已经更新了进度后不再重复注入
        let updated =
            vec![user(1, false), todo(2, TodoStatus::InProgress), user(3, false), todo(4, TodoStatus::Completed)];
        assert!(pending_carryover_todos_in_events(&updated).is_none());

        // 上一轮全部完成时不注入
        let completed = vec![user(1, false), todo(2, TodoStatus::Completed), user(3, false)];
        assert!(pending_carryover_todos_in_events(&completed).is_none());
    }

    #[test]
    fn 复读死循环检测_精准命中块复读与行复读_正常文本不误报() {
        let normal = "fn main() {\n    println!(\"hello\");\n}\n".repeat(3);
        assert!(super::detect_repetition_loop(&normal).is_none());

        // 英文块连续复读 5 次
        let phrase = "Let me double-check the configuration file and inspect all modules carefully. ";
        let looped_en = format!("Opening summary.\n{}", phrase.repeat(5));
        let cut = super::detect_repetition_loop(&looped_en).expect("english block loop");
        assert!(looped_en[..cut].starts_with("Opening summary."));
        assert!(cut < looped_en.len());

        // 中文块连续复读 5 次（验证 UTF-8 字符边界安全）
        let zh = "我需要先重新核对一遍刚才读取到的配置文件内容，确保路径没有写错。";
        let looped_zh = format!("开始分析：\n{}", zh.repeat(5));
        let cut_zh = super::detect_repetition_loop(&looped_zh).expect("chinese block loop");
        assert!(looped_zh.is_char_boundary(cut_zh));

        // 重复行循环（8 行以上相同长行）
        let line = "- waiting for the next verification step to finish cleanly\n";
        let looped_lines = format!("Header\n{}", line.repeat(9));
        assert!(super::detect_repetition_loop(&looped_lines).is_some());

        // 纯分隔线或空白不误报
        let sep = "------------------------------------------------------------\n".repeat(10);
        assert!(super::detect_repetition_loop(&sep).is_none());
    }
}
