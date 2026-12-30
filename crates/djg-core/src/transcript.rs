//! 会话投影：把事件日志（+ 流式瞬态事件）折叠成可直接渲染的条目列表。
//! GUI 与 CLI 共用。

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::event::{AgentStatus, ApprovalOutcome, EventKind, FinishReason, LiveEvent, NoticeLevel, SessionEvent};
use crate::interaction::PendingInteraction;
use crate::llm::ModelRef;
use crate::message::{Part, StepTiming, Usage};
use crate::tool::{TodoItem, ToolDisplay, ToolImage, ToolKind};

// 工具条目带着完整的展示数据，比别的条目大。条目都按序号存在一个 Vec 里，装箱要改动大量匹配，省不了多少内存。
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum Item {
    User { seq: u64, parts: Vec<Part>, injected: bool, model: Option<ModelRef> },
    Assistant(AssistantItem),
    Tool(ToolItem),
    Notice { seq: u64, level: NoticeLevel, text: String },
    Compaction { seq: u64, summary: String, tokens_before: u64, tokens_after: Option<u64> },
    Sleep(SleepItem),
}

#[derive(Clone, Debug)]
pub struct SleepItem {
    pub seq: u64,
    pub sleep_id: String,
    pub raw: String,
    pub started_at: DateTime<Utc>,
    pub wake_at: DateTime<Utc>,
    pub total_secs: u64,
    pub outcome: Option<crate::sleep::SleepOutcome>,
    pub elapsed_secs: Option<u64>,
}

impl Item {
    /// 这一条是由哪个事件（序号）生成的。
    pub fn seq(&self) -> u64 {
        match self {
            Item::User { seq, .. } | Item::Notice { seq, .. } | Item::Compaction { seq, .. } => *seq,
            Item::Assistant(a) => a.seq,
            Item::Tool(t) => t.seq,
            Item::Sleep(s) => s.seq,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct AssistantItem {
    pub seq: u64,
    pub text: String,
    pub reasoning: String,
    pub streaming: bool,
    pub model: Option<ModelRef>,
    pub usage: Option<Usage>,
    pub timing: Option<StepTiming>,
    pub finish: Option<FinishReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolState {
    /// 参数还在流式生成。
    Preparing,
    /// 已声明，尚未开始。
    Pending,
    Running,
    Done,
    Failed,
    Denied,
    Interrupted,
}

impl ToolState {
    pub fn is_finished(&self) -> bool {
        matches!(self, ToolState::Done | ToolState::Failed | ToolState::Denied | ToolState::Interrupted)
    }
}

#[derive(Clone, Debug)]
pub struct ToolItem {
    pub seq: u64,
    pub call_id: String,
    pub name: String,
    pub kind: ToolKind,
    pub summary: String,
    pub arguments: Value,
    pub state: ToolState,
    pub output: Option<String>,
    /// 仅用于桌面转录，记录卡片中间省略的行数，以便切换语言时重新生成提示。
    pub omitted_lines: usize,
    pub display: Option<ToolDisplay>,
    /// 工具带回的图片（截图），文件在会话的 artifacts 目录里。
    pub images: Vec<ToolImage>,
    pub duration_ms: Option<u64>,
    /// 执行中的实时输出。
    pub live_output: String,
    pub approval: Option<ApprovalOutcome>,
    pub feedback: Option<String>,
    live_index: Option<usize>,
}

impl ToolItem {
    fn new(seq: u64, call_id: String, name: String) -> Self {
        Self {
            seq,
            call_id,
            summary: name.clone(),
            name,
            kind: ToolKind::Other,
            arguments: Value::Null,
            state: ToolState::Pending,
            output: None,
            omitted_lines: 0,
            display: None,
            images: Vec::new(),
            duration_ms: None,
            live_output: String::new(),
            approval: None,
            feedback: None,
            live_index: None,
        }
    }
}

/// 一步（一次模型调用）的统计。
#[derive(Clone, Debug)]
pub struct StepStat {
    pub seq: u64,
    pub ts: DateTime<Utc>,
    /// 属于第几轮，从 1 起；第一条消息之前出现的步算第 0 轮。
    pub turn: u32,
    pub usage: Option<Usage>,
    pub timing: Option<StepTiming>,
    pub tool_calls: u32,
    pub finish: FinishReason,
}

impl StepStat {
    /// 这一步的生成速度（token/s）。
    pub fn tps(&self) -> Option<f32> {
        self.timing.and_then(|t| t.tps())
    }

    /// 这一步之后的上下文规模（输入 + 输出）。
    pub fn context(&self) -> Option<u64> {
        self.usage.filter(|u| u.input_tokens > 0).map(|u| u.input_tokens + u.output_tokens)
    }

    /// 这一步的缓存命中率（0~1）。
    pub fn cache_hit(&self) -> Option<f32> {
        self.usage.filter(|u| u.input_tokens > 0 && u.knows_cache_hit()).map(|u| u.cache_hit_ratio())
    }
}

/// 一轮：从一条消息开始，到下一条消息之前为止。
#[derive(Clone, Debug)]
pub struct TurnStat {
    /// 从 1 起。
    pub index: u32,
    pub seq: u64,
    pub started: DateTime<Utc>,
    /// 这一轮最后一件事发生的时刻。
    pub ended: DateTime<Utc>,
    /// 这条消息的头一行。
    pub preview: String,
    /// 系统注入的（后台任务完成通知等），不是你发的。
    pub injected: bool,
    pub steps: u32,
    pub tool_calls: u32,
    pub usage: Usage,
}

/// 正在流出的这一步的速度。
#[derive(Clone, Copy, Debug)]
pub struct LiveSpeed {
    pub tps: f32,
    /// 这一步到现在流出的估算 token 数。
    pub tokens: u64,
}

/// 一个会话里所有有速度记录的步的汇总。
#[derive(Clone, Copy, Debug)]
pub struct SpeedStats {
    /// 有速度记录的步数。
    pub measured: usize,
    /// 最近一步的速度。
    pub last: f32,
    /// 整体速度：总 token ÷ 总生成时长。长的步占的分量更大，比逐步求平均更接近实际体感。
    pub avg: f32,
    pub median: f32,
    pub min: f32,
    pub max: f32,
    /// 平均首字延迟（所有有耗时记录的步）。
    pub ttft_avg_ms: u32,
    /// 有速度记录的步一共生成的 token 数与花的时间。
    pub tokens: u64,
    pub gen_ms: u64,
}

#[derive(Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    /// 每次变化自增，UI 用来判断是否需要重绘。
    pub rev: u64,
    pub status: AgentStatus,
    pub retrying: Option<String>,
    pub pending: Vec<PendingInteraction>,
    pub todos: Vec<TodoItem>,
    pub total_usage: Usage,
    /// 最近一次模型调用后的上下文规模（input + output），压缩后清空。
    pub context_tokens: Option<u64>,
    pub last_cache_hit: Option<f32>,
    /// 每一步（模型调用）的统计，按发生顺序。
    pub steps: Vec<StepStat>,
    /// 每一轮的统计，按发生顺序。
    pub turns: Vec<TurnStat>,
    /// 正在流出的这一步的速度；这一步结束、重试或开始别的事时清掉。
    pub live_speed: Option<LiveSpeed>,
    pub jobs_rev: u64,
    live_start: Option<usize>,
    /// call_id → 最近一次出现的 `Item::Tool` 下标（与原先反向线性查找取最后一条一致）；找不到时回退线性并自愈。
    tool_pos: std::collections::HashMap<String, usize>,
    /// 上次 `take_dirty_from` 以来有内容变化的最早条目下标（`usize::MAX` 表示干净）。
    dirty_from: std::cell::Cell<usize>,
}

impl Transcript {
    pub fn from_events(events: &[SessionEvent]) -> Self {
        let mut t = Transcript::default();
        for e in events {
            t.apply_event(e);
        }
        t
    }

    fn clear_live(&mut self) {
        if let Some(i) = self.live_start.take() {
            self.items.truncate(i);
            self.tool_pos.retain(|_, ix| *ix < i);
            self.mark_dirty(i);
        }
    }

    fn mark_dirty(&self, ix: usize) {
        let prev = self.dirty_from.get();
        self.dirty_from.set(if prev == usize::MAX { ix } else { prev.min(ix) });
    }

    pub fn take_dirty_from(&self) -> usize {
        self.dirty_from.replace(usize::MAX)
    }

    fn index_tool(&mut self, ix: usize) {
        if let Some(Item::Tool(t)) = self.items.get(ix)
            && !t.call_id.is_empty()
        {
            self.tool_pos.insert(t.call_id.clone(), ix);
        }
    }

    fn push_item(&mut self, item: Item) {
        self.mark_dirty(self.items.len());
        let ix = self.items.len();
        self.items.push(item);
        self.index_tool(ix);
    }

    /// 事件序号对应的条目位置：找第一条序号不小于它的（被折叠进别的条目的事件落在下一条上）。
    pub fn index_of_seq(&self, seq: u64) -> Option<usize> {
        // 流式中的条目序号还没定，不能假设整体有序，逐条找
        self.items.iter().position(|item| item.seq() >= seq).or_else(|| self.items.len().checked_sub(1))
    }

    pub fn find_tool_mut(&mut self, call_id: &str) -> Option<&mut ToolItem> {
        if let Some(&ix) = self.tool_pos.get(call_id)
            && matches!(self.items.get(ix), Some(Item::Tool(t)) if t.call_id == call_id)
        {
            self.mark_dirty(ix);
            return match &mut self.items[ix] {
                Item::Tool(t) => Some(t),
                _ => unreachable!(),
            };
        }
        let pos = self.items.iter().rposition(|it| matches!(it, Item::Tool(t) if t.call_id == call_id))?;
        self.mark_dirty(pos);
        if !call_id.is_empty() {
            self.tool_pos.insert(call_id.to_string(), pos);
        }
        match &mut self.items[pos] {
            Item::Tool(t) => Some(t),
            _ => unreachable!(),
        }
    }

    pub fn apply_event(&mut self, e: &SessionEvent) {
        self.project(e, false);
    }

    /// 桌面转录只展示图片数量、工具摘要和卡片。有专用卡片时不再保留给模型的另一份原文。
    /// 完整图片、参数和结果仍在会话事件中，继续对话、分支和导出都从事件读取。
    pub fn apply_display_event(&mut self, e: &SessionEvent) {
        self.project(e, true);
    }

    fn project(&mut self, e: &SessionEvent, display_only: bool) {
        self.rev += 1;
        if let Some(context) = &mut self.context_tokens {
            *context = context.saturating_add(crate::compaction::added_tokens(&e.kind));
        }
        // 这一轮里发生的事都把它的结束时刻往后推；设置与标题的改动随时可能发生，不算
        if !matches!(
            e.kind,
            EventKind::UserMessage { .. } | EventKind::SettingsChanged { .. } | EventKind::TitleChanged { .. }
        ) && let Some(turn) = self.turns.last_mut()
        {
            turn.ended = e.ts;
        }
        match &e.kind {
            EventKind::UserMessage { parts, injected, model, .. } => {
                self.clear_live();
                // 进入下一轮对话且上一轮进度已全部完成时，不再展示上一轮的进度。
                if !*injected && crate::tool::todos_all_completed(&self.todos) {
                    self.todos.clear();
                }
                let visible = parts
                    .iter()
                    .map(|part| match part {
                        Part::Image { media_type, name, .. } if display_only => {
                            Part::Image { media_type: media_type.clone(), name: name.clone(), data: String::new() }
                        }
                        _ => part.clone(),
                    })
                    .collect();
                self.push_item(Item::User { seq: e.seq, parts: visible, injected: *injected, model: model.clone() });
                self.turns.push(TurnStat {
                    index: self.turns.len() as u32 + 1,
                    seq: e.seq,
                    started: e.ts,
                    ended: e.ts,
                    preview: preview_of(parts),
                    injected: *injected,
                    steps: 0,
                    tool_calls: 0,
                    usage: Usage::default(),
                });
            }
            EventKind::AssistantMessage { text, reasoning, tool_calls, usage, finish, model, timing, .. } => {
                self.clear_live();
                self.live_speed = None;
                self.retrying = None;
                if !text.is_empty() || reasoning.is_some() {
                    self.push_item(Item::Assistant(AssistantItem {
                        seq: e.seq,
                        text: text.clone(),
                        reasoning: reasoning.clone().unwrap_or_default(),
                        streaming: false,
                        model: model.clone(),
                        usage: *usage,
                        timing: *timing,
                        finish: Some(*finish),
                    }));
                }
                self.steps.push(StepStat {
                    seq: e.seq,
                    ts: e.ts,
                    turn: self.turns.len() as u32,
                    usage: *usage,
                    timing: *timing,
                    tool_calls: tool_calls.len() as u32,
                    finish: *finish,
                });
                if let Some(turn) = self.turns.last_mut() {
                    turn.steps += 1;
                    turn.tool_calls += tool_calls.len() as u32;
                    if let Some(u) = usage {
                        turn.usage.add(u);
                    }
                }
                for c in tool_calls {
                    let mut t = ToolItem::new(e.seq, c.id.clone(), c.name.clone());
                    if !display_only {
                        t.arguments = c.arguments.clone();
                    }
                    self.push_item(Item::Tool(t));
                }
                if let Some(u) = usage {
                    self.total_usage.add(u);
                    if u.input_tokens > 0 {
                        self.context_tokens = Some(u.input_tokens.saturating_add(u.output_tokens));
                        self.last_cache_hit = Some(u.cache_hit_ratio());
                    }
                }
            }
            EventKind::ToolCall { call_id, name, arguments, tool_kind, summary } => {
                if let Some(t) = self.find_tool_mut(call_id) {
                    t.kind = *tool_kind;
                    t.summary = summary.clone();
                    if !display_only {
                        t.arguments = arguments.clone();
                    }
                    t.state = ToolState::Running;
                } else {
                    let mut t = ToolItem::new(e.seq, call_id.clone(), name.clone());
                    t.kind = *tool_kind;
                    t.summary = summary.clone();
                    if !display_only {
                        t.arguments = arguments.clone();
                    }
                    t.state = ToolState::Running;
                    self.push_item(Item::Tool(t));
                }
            }
            EventKind::ToolResult { call_id, name, content, is_error, display, duration_ms, images, status } => {
                if let Some(ToolDisplay::Todos { items }) = display {
                    self.todos = items.clone();
                }
                let interrupted = match status {
                    Some(s) => *s == crate::schedule::RunStatus::Interrupted,
                    None => {
                        content.starts_with("[已中断") // l10n:ignore
                            || content.as_bytes().get(..12).is_some_and(|s| s.eq_ignore_ascii_case(b"[interrupted"))
                    }
                };
                let apply = |t: &mut ToolItem| {
                    t.omitted_lines = 0;
                    t.output = (!display_only || display.is_none()).then(|| content.clone());
                    t.display = display.clone();
                    t.images = images.clone();
                    t.duration_ms = Some(*duration_ms);
                    t.live_output = String::new();
                    t.state = if !*is_error {
                        ToolState::Done
                    } else if interrupted {
                        ToolState::Interrupted
                    } else if t.approval == Some(ApprovalOutcome::Denied) {
                        ToolState::Denied
                    } else {
                        ToolState::Failed
                    };
                };
                if let Some(t) = self.find_tool_mut(call_id) {
                    apply(t);
                } else {
                    let mut t = ToolItem::new(e.seq, call_id.clone(), name.clone());
                    apply(&mut t);
                    self.push_item(Item::Tool(t));
                }
            }
            EventKind::ApprovalResolved { call_id, outcome, feedback, .. } => {
                if let Some(t) = self.find_tool_mut(call_id) {
                    t.approval = Some(*outcome);
                    t.feedback = feedback.clone();
                }
            }
            EventKind::Compaction { summary, tokens_before, tokens_after, pruned_outputs, .. } => {
                self.context_tokens = None;
                self.push_item(Item::Compaction {
                    seq: e.seq,
                    summary: if summary.is_empty() && !pruned_outputs.is_empty() {
                        ::djg_l10n::t!("已收起较早的工具输出，可按需读取原文。").into()
                    } else {
                        summary.clone()
                    },
                    tokens_before: *tokens_before,
                    tokens_after: *tokens_after,
                });
            }
            EventKind::Notice { level, text } => {
                self.clear_live();
                self.push_item(Item::Notice { seq: e.seq, level: *level, text: text.clone() });
            }
            EventKind::SleepStarted { sleep_id, raw, wake_at, total_secs, .. } => {
                self.clear_live();
                self.push_item(Item::Sleep(SleepItem {
                    seq: e.seq,
                    sleep_id: sleep_id.clone(),
                    raw: raw.clone(),
                    started_at: e.ts,
                    wake_at: *wake_at,
                    total_secs: *total_secs,
                    outcome: None,
                    elapsed_secs: None,
                }));
            }
            EventKind::SleepFinished { sleep_id, outcome, elapsed_secs } => {
                if let Some((ix, Item::Sleep(s))) = self
                    .items
                    .iter_mut()
                    .enumerate()
                    .rev()
                    .find(|(_, item)| matches!(item, Item::Sleep(s) if s.sleep_id == *sleep_id))
                {
                    s.outcome = Some(*outcome);
                    s.elapsed_secs = Some(*elapsed_secs);
                    self.mark_dirty(ix);
                }
            }
            // 任务路由做的切换留一条提示，说清楚按哪条规则选了谁；手动切换不留
            EventKind::SettingsChanged { route: Some(route), .. } => {
                self.clear_live();
                self.push_item(Item::Notice { seq: e.seq, level: NoticeLevel::Info, text: route.text() });
            }
            EventKind::SettingsChanged { .. } | EventKind::TitleChanged { .. } | EventKind::TurnFinished { .. } => {}
        }
    }

    fn live_assistant(&mut self) -> &mut AssistantItem {
        let start = *self.live_start.get_or_insert(self.items.len());
        let has = matches!(self.items.get(start), Some(Item::Assistant(a)) if a.streaming);
        if !has {
            self.mark_dirty(start);
            self.items.insert(start, Item::Assistant(AssistantItem { streaming: true, ..Default::default() }));
            self.index_tool(start);
        }
        match &mut self.items[start] {
            Item::Assistant(a) => a,
            _ => unreachable!(),
        }
    }

    pub fn apply_live(&mut self, ev: &LiveEvent) {
        self.rev += 1;
        match ev {
            LiveEvent::Status(s) => {
                self.mark_dirty(0);
                self.status = *s;
                // 状态一变，上一段流就结束了（或者新的一步刚开始，还没有速度）
                self.live_speed = None;
                if matches!(s, AgentStatus::Idle) {
                    self.retrying = None;
                }
            }
            LiveEvent::Reset => {
                self.clear_live();
                self.live_speed = None;
            }
            LiveEvent::Throughput { tps, tokens } => {
                let last = self.items.len().saturating_sub(1);
                self.mark_dirty(last);
                self.live_speed = Some(LiveSpeed { tps: *tps, tokens: *tokens });
            }
            LiveEvent::TextDelta(t) => {
                self.retrying = None;
                self.live_assistant().text.push_str(t);
            }
            LiveEvent::ReasoningDelta(t) => {
                self.retrying = None;
                self.live_assistant().reasoning.push_str(t);
            }
            LiveEvent::ToolArgs { index, call_id, name, delta: _ } => {
                self.retrying = None;
                let start = *self.live_start.get_or_insert(self.items.len());
                self.mark_dirty(start);
                let found = self.items[start..]
                    .iter()
                    .position(|it| matches!(it, Item::Tool(t) if t.live_index == Some(*index)));
                match found.map(|off| start + off) {
                    Some(ix) => {
                        if let Item::Tool(t) = &mut self.items[ix] {
                            if let Some(n) = name
                                && t.name.is_empty()
                            {
                                t.name = n.clone();
                                t.summary = n.clone();
                            }
                            if let Some(id) = call_id
                                && t.call_id.is_empty()
                            {
                                t.call_id = id.clone();
                            }
                            if !t.call_id.is_empty() {
                                let cid = t.call_id.clone();
                                self.tool_pos.insert(cid, ix);
                            }
                        }
                    }
                    None => {
                        let mut t =
                            ToolItem::new(0, call_id.clone().unwrap_or_default(), name.clone().unwrap_or_default());
                        t.state = ToolState::Preparing;
                        t.live_index = Some(*index);
                        self.push_item(Item::Tool(t));
                    }
                }
            }
            LiveEvent::ToolProgress { call_id, chunk } => {
                if let Some(t) = self.find_tool_mut(call_id) {
                    t.live_output.push_str(chunk);
                    const MAX: usize = 24_000;
                    if t.live_output.len() > MAX {
                        let mut cut = t.live_output.len() - MAX;
                        while !t.live_output.is_char_boundary(cut) {
                            cut += 1;
                        }
                        t.live_output.drain(..cut);
                    }
                }
            }
            LiveEvent::ToolDisplay { call_id, display } => {
                if let Some(t) = self.find_tool_mut(call_id) {
                    t.omitted_lines = 0;
                    t.display = Some(display.clone());
                }
            }
            LiveEvent::Retrying { message, .. } => {
                self.retrying = Some(message.clone());
            }
            LiveEvent::ApprovalRequested(r) => {
                self.pending.push(PendingInteraction::Approval(r.clone()));
            }
            LiveEvent::QuestionRequested(q) => {
                self.pending.push(PendingInteraction::Question(q.clone()));
            }
            LiveEvent::InteractionResolved { id } => {
                self.pending.retain(|p| p.id() != id);
            }
            LiveEvent::JobsChanged | LiveEvent::RunControlChanged => {
                self.jobs_rev += 1;
            }
            LiveEvent::Diagnostic(_) => {}
        }
    }

    /// 最后一条助手文字（CLI 输出用）。
    pub fn last_assistant_text(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|i| match i {
            Item::Assistant(a) if !a.text.is_empty() => Some(a.text.as_str()),
            _ => None,
        })
    }

    /// 工具调用的总次数（模型发起的，不论有没有放行）。
    pub fn tool_call_count(&self) -> u32 {
        self.steps.iter().map(|s| s.tool_calls).sum()
    }

    /// 压缩过几次上下文。
    pub fn compaction_count(&self) -> usize {
        self.items.iter().filter(|i| matches!(i, Item::Compaction { .. })).count()
    }

    /// 所有有速度记录的步的汇总；一步都没有（旧会话，或每一步都太短）时为空。
    pub fn speed_stats(&self) -> Option<SpeedStats> {
        let timed: Vec<StepTiming> = self.steps.iter().filter_map(|s| s.timing).collect();
        let mut rates: Vec<f32> = timed.iter().filter_map(|t| t.tps()).collect();
        let last = self.steps.iter().rev().find_map(|s| s.tps())?;
        let measured = rates.len();
        let (tokens, gen_ms) = timed
            .iter()
            .filter(|t| t.tps().is_some())
            .fold((0u64, 0u64), |(tokens, ms), t| (tokens + t.tokens as u64, ms + t.gen_ms as u64));
        rates.sort_by(f32::total_cmp);
        let median =
            if measured % 2 == 1 { rates[measured / 2] } else { (rates[measured / 2 - 1] + rates[measured / 2]) / 2.0 };
        Some(SpeedStats {
            measured,
            last,
            avg: tokens as f32 * 1000.0 / gen_ms.max(1) as f32,
            median,
            min: rates[0],
            max: rates[measured - 1],
            ttft_avg_ms: (timed.iter().map(|t| t.ttft_ms as u64).sum::<u64>() / timed.len() as u64) as u32,
            tokens,
            gen_ms,
        })
    }
}

/// 一条消息的头一行（最长 120 个字符），跳过附带文件的 XML 块；只有附件或图片时给出简洁标识。
fn preview_of(parts: &[Part]) -> String {
    let mut first_file: Option<String> = None;
    let mut line: Option<String> = None;
    for p in parts {
        let Part::Text { text } = p else { continue };
        let (files, body) = crate::message::extract_attached_files(text);
        if first_file.is_none()
            && let Some(file) = files.first()
        {
            first_file = Some(file.name.clone());
        }
        if let Some(found) = body.lines().map(str::trim).find(|l| !l.is_empty()) {
            line = Some(found.to_string());
            break;
        }
    }
    match line {
        Some(l) => l.chars().take(120).collect(),
        None if first_file.is_some() => format!("[{}]", first_file.unwrap()).chars().take(120).collect(),
        None if parts.iter().any(|p| matches!(p, Part::Image { .. })) => ::djg_l10n::t!("[图片]").to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_of_seq_finds_the_first_item_at_or_after_the_event() {
        let mut t = Transcript::default();
        for seq in [2, 5, 9] {
            t.items.push(Item::Notice { seq, level: NoticeLevel::Info, text: String::new() });
        }
        assert_eq!(t.index_of_seq(5), Some(1));
        assert_eq!(t.index_of_seq(6), Some(2), "an event folded into a later item lands on that item");
        assert_eq!(t.index_of_seq(1), Some(0));
        assert_eq!(t.index_of_seq(99), Some(2), "past the end lands on the last item");
        assert_eq!(Transcript::default().index_of_seq(1), None);
    }

    #[test]
    fn completed_todos_clear_on_next_user_turn_while_incomplete_remain() {
        let mut t = Transcript::default();
        let todo_result = |seq: u64, status: crate::tool::TodoStatus| SessionEvent {
            seq,
            ts: Utc::now(),
            run_id: None,
            kind: EventKind::ToolResult {
                call_id: format!("c{seq}"),
                name: "todo_write".into(),
                content: "ok".into(),
                is_error: false,
                display: Some(ToolDisplay::Todos {
                    items: vec![TodoItem { content: "任务".into(), status, active_form: None }],
                }),
                duration_ms: 1,
                images: vec![],
                status: None,
            },
        };
        let user = |seq: u64, injected: bool| SessionEvent {
            seq,
            ts: Utc::now(),
            run_id: None,
            kind: EventKind::UserMessage { parts: vec![Part::text("hi")], injected, queued_id: None, model: None },
        };

        t.apply_event(&user(1, false));
        t.apply_event(&todo_result(2, crate::tool::TodoStatus::Completed));
        assert_eq!(t.todos.len(), 1, "completed todos stay visible during the turn");

        t.apply_event(&user(3, true));
        assert_eq!(t.todos.len(), 1, "injected system message stays in the same turn");

        t.apply_event(&user(4, false));
        assert!(t.todos.is_empty(), "completed todos clear when entering the next turn");

        t.apply_event(&todo_result(5, crate::tool::TodoStatus::InProgress));
        t.apply_event(&user(6, false));
        assert_eq!(t.todos.len(), 1, "incomplete todos remain visible into the next turn");
    }
}
