//! 右侧栏「旁白提问」（Side Question）：在不打断主对话的前提下，独立进行轻量问答。
//!
//! 可选携带当前主对话的最近上下文作为背景；不写入主会话 JSONL，不触发工具调用。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use djg_core::harness::SideQuestionChunk;
use djg_core::transcript::{Item, ToolState};
use djg_core::{Message, ModelRef, Part, ToolDisplay};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::text::TextView;

use crate::kit::{self, note};
use crate::model::Model;
use crate::prelude::*;

const MAX_CONTEXT_CHARS: usize = 16_000;
const MAX_ENTRY_CHARS: usize = 4_000;
const MAX_CONTEXT_TURNS: usize = 8;
const MAX_TOOL_SUMMARIES: usize = 24;
const MAX_TOOL_ERROR_CHARS: usize = 160;
const CONTEXT_OPEN_TAG: &str = "<main_conversation_context>";
const CONTEXT_CLOSE_TAG: &str = "</main_conversation_context>";

#[derive(Clone)]
struct Turn {
    role_user: bool,
    text: String,
    reasoning: String,
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ContextSnapshot {
    text: String,
    turns: usize,
    chars: usize,
    tool_count: usize,
    has_compaction: bool,
}

#[derive(Clone, Debug)]
struct ContextEntry {
    text: String,
    is_user: bool,
    is_tool: bool,
}

fn clip_head_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    if max_chars <= 3 {
        return text.chars().take(max_chars).collect();
    }
    let keep = max_chars - 1;
    let head = keep * 2 / 3;
    let tail = keep - head;
    let prefix: String = text.chars().take(head).collect();
    let suffix: String = text.chars().skip(total - tail).collect();
    format!("{prefix}…{suffix}")
}

fn tool_state_label(state: ToolState) -> &'static str {
    match state {
        ToolState::Preparing => "preparing",
        ToolState::Pending => "pending",
        ToolState::Running => "running",
        ToolState::Done => "done",
        ToolState::Failed => "failed",
        ToolState::Denied => "denied",
        ToolState::Interrupted => "interrupted",
    }
}

fn tool_error_snippet(tool: &djg_core::transcript::ToolItem) -> Option<String> {
    if !matches!(tool.state, ToolState::Failed | ToolState::Denied) {
        return None;
    }
    let raw = tool.output.as_deref().or(match &tool.display {
        Some(ToolDisplay::Command { output, .. }) => Some(output.as_str()),
        Some(ToolDisplay::Text { text }) => Some(text.as_str()),
        _ => None,
    })?;
    let line = raw.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(clip_head_tail(line, MAX_TOOL_ERROR_CHARS))
}

fn format_user_parts(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            Part::Text { text } => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            Part::Image { name, .. } => Some(match name.as_deref().filter(|n| !n.trim().is_empty()) {
                Some(n) => format!("[image: {n}]"),
                None => "[image]".to_string(),
            }),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 从转录投影提取主对话背景上下文：
/// 先按消息类型筛选（避免连续工具调用挤占名额），再按轮次和字符预算从新到旧整条选取。
fn build_context_snapshot(
    items: &[Item],
    workspace: Option<&Path>,
    title: Option<&str>,
    max_chars: usize,
) -> Option<ContextSnapshot> {
    let mut compaction_summary: Option<String> = None;
    let mut entries_rev: Vec<ContextEntry> = Vec::new();
    let mut user_turns = 0usize;
    let mut tool_count = 0usize;

    for item in items.iter().rev() {
        match item {
            Item::Compaction { summary, .. } => {
                let trimmed = summary.trim();
                if !trimmed.is_empty() {
                    compaction_summary = Some(trimmed.to_string());
                }
                break;
            }
            Item::User { injected: false, parts, .. } => {
                let text = format_user_parts(parts);
                if text.is_empty() {
                    continue;
                }
                entries_rev.push(ContextEntry {
                    text: format!("User: {}", clip_head_tail(&text, MAX_ENTRY_CHARS)),
                    is_user: true,
                    is_tool: false,
                });
                user_turns += 1;
                if user_turns >= MAX_CONTEXT_TURNS {
                    break;
                }
            }
            Item::Assistant(a) if !a.text.trim().is_empty() => {
                entries_rev.push(ContextEntry {
                    text: format!("Assistant: {}", clip_head_tail(a.text.trim(), MAX_ENTRY_CHARS)),
                    is_user: false,
                    is_tool: false,
                });
            }
            Item::Tool(t) if tool_count < MAX_TOOL_SUMMARIES => {
                let summary = if t.summary.trim().is_empty() { t.name.as_str() } else { t.summary.trim() };
                let label = tool_state_label(t.state);
                let mut line = format!("[Tool {label}: {}]", clip_head_tail(summary, 180));
                if let Some(err) = tool_error_snippet(t) {
                    line.push_str(&format!(" error: {err}"));
                }
                entries_rev.push(ContextEntry { text: line, is_user: false, is_tool: true });
                tool_count += 1;
            }
            _ => {}
        }
    }

    if entries_rev.is_empty() && compaction_summary.is_none() {
        return None;
    }

    let mut header_lines = Vec::new();
    if let Some(ws) = workspace {
        header_lines.push(format!("Workspace: {}", ws.display()));
    }
    if let Some(t) = title.map(str::trim).filter(|t| !t.is_empty()) {
        header_lines.push(format!("Session: {t}"));
    }

    let framing_len = CONTEXT_OPEN_TAG.len() + CONTEXT_CLOSE_TAG.len() + 4;
    let header_block = if header_lines.is_empty() { String::new() } else { header_lines.join("\n") };
    let mut reserved = framing_len + header_block.chars().count();
    let compaction_block = compaction_summary.map(|s| {
        let cap = (max_chars / 4).max(200);
        let clipped = clip_head_tail(&s, cap);
        format!("[Compaction summary]\n{clipped}")
    });
    if let Some(ref c) = compaction_block {
        reserved += c.chars().count() + 2;
    }
    let body_budget = max_chars.saturating_sub(reserved);

    let mut kept_rev: Vec<ContextEntry> = Vec::new();
    let mut used = 0usize;
    for entry in entries_rev {
        let len = entry.text.chars().count();
        let cost = if kept_rev.is_empty() { len } else { len + 2 };
        if used + cost <= body_budget {
            used += cost;
            kept_rev.push(entry);
        } else if kept_rev.is_empty() && body_budget > 0 {
            let clipped = clip_head_tail(&entry.text, body_budget);
            kept_rev.push(ContextEntry { text: clipped, ..entry });
            break;
        }
    }

    if kept_rev.is_empty() && compaction_block.is_none() {
        return None;
    }

    let kept_turns = kept_rev.iter().filter(|e| e.is_user).count();
    let kept_tools = kept_rev.iter().filter(|e| e.is_tool).count();
    let has_compaction = compaction_block.is_some();

    kept_rev.reverse();
    let mut sections = Vec::new();
    if !header_block.is_empty() {
        sections.push(header_block);
    }
    if let Some(c) = compaction_block {
        sections.push(c);
    }
    if !kept_rev.is_empty() {
        let transcript = kept_rev.into_iter().map(|e| e.text).collect::<Vec<_>>().join("\n\n");
        sections.push(transcript);
    }
    let inner = sections.join("\n\n");
    let chars = inner.chars().count();
    let text = format!("{CONTEXT_OPEN_TAG}\n{inner}\n{CONTEXT_CLOSE_TAG}");

    Some(ContextSnapshot { text, turns: kept_turns, chars, tool_count: kept_tools, has_compaction })
}

/// 将已完成的有效轮次转为 LLM 消息，并合并相邻同角色消息以兼容严格交替角色校验的协议。
fn build_messages(turns: &[Turn]) -> Vec<Message> {
    let mut messages: Vec<Message> = Vec::new();
    for turn in turns {
        if turn.text.trim().is_empty() {
            continue;
        }
        let is_user = turn.role_user;
        if let Some(last) = messages.last_mut() {
            let same_role = matches!(
                (is_user, last.role),
                (true, djg_core::message::Role::User) | (false, djg_core::message::Role::Assistant)
            );
            if same_role && let Some(Part::Text { text }) = last.parts.last_mut() {
                text.push_str("\n\n");
                text.push_str(&turn.text);
                continue;
            }
        }
        messages.push(if is_user { Message::user(turn.text.clone()) } else { Message::assistant(turn.text.clone()) });
    }
    messages
}

fn resolved_model(m: &Model) -> Option<ModelRef> {
    m.current_model().or_else(|| m.core.harness.fallback_model())
}

fn snapshot_for_session(m: &Model, session_id: &str) -> Option<ContextSnapshot> {
    let view = m.view(session_id)?;
    let title = (!view.meta.title.trim().is_empty()).then_some(view.meta.title.as_str());
    build_context_snapshot(&view.transcript.items, Some(&view.meta.workspace), title, MAX_CONTEXT_CHARS)
}

fn format_chars_compact(chars: usize) -> String {
    if chars >= 1000 { format!("{:.1}k", chars as f64 / 1000.0) } else { chars.to_string() }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SideQuestionScope {
    session_id: Option<String>,
    workspace: Option<PathBuf>,
    project_id: Option<String>,
    recipient: Option<String>,
}

fn current_scope(m: &Model) -> SideQuestionScope {
    let session_id = m.selected().map(str::to_owned);
    let workspace = session_id
        .as_deref()
        .and_then(|id| m.view(id).map(|v| v.meta.workspace.clone()))
        .or_else(|| Some(m.workspace.clone()));
    let project_id = workspace
        .as_deref()
        .and_then(|ws| m.core.harness.project_memory().and_then(|pm| pm.project_id(ws).ok().flatten()));
    let recipient =
        resolved_model(m).and_then(|model| m.core.harness.effective_recipient(session_id.as_deref(), &model));
    SideQuestionScope { session_id, workspace, project_id, recipient }
}

pub struct SideQuestionView {
    model: Entity<Model>,
    cache_key: String,
    turns: Vec<Turn>,
    include_context: bool,
    bound_session_id: Option<String>,
    bound_workspace: Option<PathBuf>,
    bound_project_id: Option<String>,
    bound_recipient: Option<String>,
    confirmed_recipients: HashSet<String>,
    pinned_context: Option<ContextSnapshot>,
    streaming: bool,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    generation: u64,
    stream_task: Option<Task<()>>,
    input: Entity<TextareaState>,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl SideQuestionView {
    pub fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 5)
                .placeholder(::djg_l10n::t!("问个旁白问题…（不打断主对话）"))
                .submit_on_enter(true)
        });
        let subs = vec![
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { shift: false, .. } = event {
                    this.submit(window, cx);
                }
            }),
            // 监听主状态变更，切换会话/项目/模型/新增消息时即时刷新顶栏与上下文徽标。
            cx.observe(&model, |this, model, cx| {
                if this.turns.is_empty() && !this.streaming && this.pinned_context.is_none() {
                    let scope = current_scope(model.read(cx));
                    this.apply_scope(scope);
                }
                cx.notify();
            }),
        ];
        let scope = current_scope(model.read(cx));
        let cache_key = format!("djg-sq-{}", djg_core::harness::new_id());
        Self {
            model,
            cache_key,
            turns: Vec::new(),
            include_context: true,
            bound_session_id: scope.session_id,
            bound_workspace: scope.workspace,
            bound_project_id: scope.project_id,
            bound_recipient: scope.recipient,
            confirmed_recipients: HashSet::new(),
            pinned_context: None,
            streaming: false,
            cancel: None,
            generation: 0,
            stream_task: None,
            input,
            scroll: ScrollHandle::new(),
            _subs: subs,
        }
    }

    fn apply_scope(&mut self, scope: SideQuestionScope) {
        self.bound_session_id = scope.session_id;
        self.bound_workspace = scope.workspace;
        self.bound_project_id = scope.project_id;
        self.bound_recipient = scope.recipient;
    }

    /// 判断本旁白标签是否可安全复用给当前的 `/btw`：
    /// 必须空闲，且若已有历史问答或已固定快照，来源会话、项目身份与模型接收方必须全部一致。
    pub fn matches_current_scope(&self, m: &Model) -> bool {
        if self.streaming {
            return false;
        }
        if self.turns.is_empty() && self.pinned_context.is_none() {
            return true;
        }
        let cur = current_scope(m);
        self.bound_session_id == cur.session_id
            && self.bound_workspace == cur.workspace
            && self.bound_project_id == cur.project_id
            && self.bound_recipient == cur.recipient
    }

    fn effective_session_id(&self, m: &Model) -> Option<String> {
        if self.turns.is_empty() && !self.streaming && self.pinned_context.is_none() {
            m.selected().map(str::to_owned)
        } else {
            self.bound_session_id.clone()
        }
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.stop(cx);
        self.turns.clear();
        self.pinned_context = None;
        self.confirmed_recipients.clear();
        let scope = current_scope(self.model.read(cx));
        self.apply_scope(scope);
        self.cache_key = format!("djg-sq-{}", djg_core::harness::new_id());
        cx.notify();
    }

    fn rebind_to_current(&mut self, cx: &mut Context<Self>) {
        self.stop(cx);
        // 切换到当前主会话/项目时一并清空旧会话问答与快照，避免跨会话混杂历史。
        self.turns.clear();
        self.pinned_context = None;
        self.confirmed_recipients.clear();
        let scope = current_scope(self.model.read(cx));
        self.apply_scope(scope);
        self.cache_key = format!("djg-sq-{}", djg_core::harness::new_id());
        cx.notify();
    }

    fn refresh_context(&mut self, cx: &mut Context<Self>) {
        let m = self.model.read(cx);
        let sid = self.effective_session_id(m);
        self.bound_session_id = sid.clone();
        self.pinned_context = sid.as_deref().and_then(|id| snapshot_for_session(m, id));
        cx.notify();
    }

    fn stop(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.stream_task = None;
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }
        self.streaming = false;
        cx.notify();
    }

    fn ensure_context_snapshot(&mut self, cx: &App) -> Option<ContextSnapshot> {
        if !self.include_context {
            return None;
        }
        // 多轮旁白提问内复用首次捕获的快照，避免每轮改写 system 破坏提示词缓存。
        if let Some(ref snap) = self.pinned_context {
            return Some(snap.clone());
        }
        let m = self.model.read(cx);
        let sid = self.effective_session_id(m);
        self.bound_session_id = sid.clone();
        let snap = sid.as_deref().and_then(|id| snapshot_for_session(m, id));
        self.pinned_context = snap.clone();
        snap
    }

    /// 供主输入框 `/btw <问题>` 直接发起并发旁路提问：不打断主对话、不污染主上下文。
    /// 若当前正在流式回答则返回 `false`，由调用方另开新旁白标签处理。
    pub fn ask_btw(&mut self, question: String, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.streaming {
            return false;
        }
        let q = question.trim().to_string();
        if q.is_empty() {
            self.input.update(cx, |input, cx| input.focus(window, cx));
            return true;
        }
        self.include_context = true;
        self.input.update(cx, |input, cx| input.set_value(q, window, cx));
        self.submit(window, cx);
        true
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.streaming {
            return;
        }
        let question = self.input.read(cx).value().trim().to_string();
        if question.is_empty() {
            return;
        }
        let (harness, target_model, target_recipient, effective_sid, scope_label) = {
            let m = self.model.read(cx);
            let target = resolved_model(m);
            let sid = self.effective_session_id(m);
            let recipient = target.as_ref().and_then(|model| m.core.harness.effective_recipient(sid.as_deref(), model));
            let label = sid
                .as_deref()
                .and_then(|id| m.view(id))
                .map(|v| {
                    let title = djg_core::session::display_title(&v.meta.title);
                    format!("{} ({})", title, v.meta.workspace.display())
                })
                .or_else(|| self.bound_workspace.as_ref().map(|p| p.display().to_string()))
                .unwrap_or_else(|| ::djg_l10n::t!("当前旁白上下文").to_string());
            (m.core.harness.clone(), target, recipient, sid, label)
        };
        let Some(target_model) = target_model else {
            kit::warn(window, cx, ::djg_l10n::t!("请先配置或选择一个模型"));
            return;
        };

        let carries_prior = !self.turns.is_empty()
            || (self.include_context && (self.pinned_context.is_some() || effective_sid.is_some()));
        let tab_recipient_changed = carries_prior
            && self.bound_recipient.as_deref().is_some_and(|prev| target_recipient.as_deref() != Some(prev));
        let session_recipient_changed = self.include_context
            && effective_sid
                .as_deref()
                .is_some_and(|sid| harness.needs_model_recipient_confirmation(sid, &target_model));
        let already_confirmed = target_recipient.as_deref().is_some_and(|r| self.confirmed_recipients.contains(r));

        if (tab_recipient_changed || session_recipient_changed) && !already_confirmed {
            let this = cx.entity();
            let target_label = target_model.label();
            let confirmed_recipient = target_recipient.clone();
            kit::confirm(
                window,
                cx,
                ::djg_l10n::t!("确认将上下文发往新模型服务？"),
                ::djg_l10n::t!(
                    "此旁白标签关联「{scope}」的对话背景或问答历史，当前目标模型为「{target}」。继续发送将把这些内容发给该模型服务；如不希望跨服务发送，请取消并新建旁白标签。";
                    scope: scope_label,
                    target: target_label
                ),
                ::djg_l10n::t!("确认发送"),
                false,
                move |window, cx| {
                    this.update(cx, |this, cx| {
                        if let Some(ref r) = confirmed_recipient {
                            this.confirmed_recipients.insert(r.clone());
                            this.bound_recipient = Some(r.clone());
                        }
                        this.dispatch_submit(question.clone(), true, window, cx);
                    });
                },
            );
            return;
        }

        self.dispatch_submit(question, already_confirmed, window, cx);
    }

    fn dispatch_submit(
        &mut self,
        question: String,
        allow_recipient_transfer: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.streaming {
            return;
        }
        let (harness, target_model, effort, fresh_scope) = {
            let m = self.model.read(cx);
            let target = resolved_model(m);
            let effort = m.current_effort();
            let scope = current_scope(m);
            (m.core.harness.clone(), target, effort, scope)
        };
        let Some(target_model) = target_model else {
            kit::warn(window, cx, ::djg_l10n::t!("请先配置或选择一个模型"));
            return;
        };

        if self.turns.is_empty() && self.pinned_context.is_none() {
            self.apply_scope(fresh_scope);
        }
        let ctx_snapshot = self.ensure_context_snapshot(cx);
        let session_id = if self.include_context { self.bound_session_id.clone() } else { None };
        if self.bound_recipient.is_none() {
            self.bound_recipient = harness.effective_recipient(session_id.as_deref(), &target_model);
        }

        self.input.update(cx, |input, cx| input.set_value("", window, cx));
        self.turns.push(Turn { role_user: true, text: question, reasoning: String::new(), error: None });
        let reply_ix = self.turns.len();
        self.turns.push(Turn { role_user: false, text: String::new(), reasoning: String::new(), error: None });

        let mut system = String::from(
            "You are answering a quick side question from the user in a side panel while their main coding conversation continues uninterrupted. Be concise, direct, and helpful.",
        );
        if let Some(ctx) = ctx_snapshot {
            system.push_str("\n\nRecent context from the main conversation:\n");
            system.push_str(&ctx.text);
        }

        let messages = build_messages(&self.turns[..reply_ix]);
        let (mut rx, cancel) = harness.start_side_question(
            target_model,
            system,
            messages,
            effort,
            session_id,
            Some(self.cache_key.clone()),
            allow_recipient_transfer,
        );
        self.generation += 1;
        let ticket = self.generation;
        self.cancel = Some(cancel);
        self.streaming = true;
        self.scroll.scroll_to_bottom();
        cx.notify();

        // 保存 Task 句柄并校验代次，避免 stop/clear/重新提交后旧流残留 chunk 污染新回复或清空新流取消句柄。
        self.stream_task = Some(cx.spawn_in(window, async move |this, cx| {
            while let Some(msg) = rx.recv().await {
                let ok = this.update(cx, |this, cx| {
                    if this.generation != ticket {
                        return;
                    }
                    if let Some(turn) = this.turns.get_mut(reply_ix) {
                        match msg {
                            Ok(SideQuestionChunk::Text(delta)) => turn.text.push_str(&delta),
                            Ok(SideQuestionChunk::Reasoning(delta)) => turn.reasoning.push_str(&delta),
                            Err(err) => turn.error = Some(err),
                        }
                    }
                    this.scroll.scroll_to_bottom();
                    cx.notify();
                });
                if ok.is_err() {
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                if this.generation != ticket {
                    return;
                }
                this.streaming = false;
                this.cancel = None;
                this.stream_task = None;
                cx.notify();
            });
        }));
    }
}

impl Render for SideQuestionView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let this = cx.entity();
        let (model_name, cur_scope, effective_sid, preview_snapshot) = {
            let m = self.model.read(cx);
            let target = resolved_model(m);
            let name = crate::composer::model_label(&self.model, &target, cx);
            let cur_scope = current_scope(m);
            let effective = self.effective_session_id(m);
            let snap = if self.include_context {
                self.pinned_context.clone().or_else(|| effective.as_deref().and_then(|id| snapshot_for_session(m, id)))
            } else {
                None
            };
            (name, cur_scope, effective, snap)
        };
        let has_main = effective_sid.is_some();
        let session_switched = (!self.turns.is_empty() || self.pinned_context.is_some())
            && (self.bound_session_id != cur_scope.session_id
                || self.bound_workspace != cur_scope.workspace
                || self.bound_project_id != cur_scope.project_id);

        let header = h_flex()
            .w_full()
            .h(px(38.))
            .flex_shrink_0()
            .px_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(Icon::new(IconName::MessageSquarePlus).size_3p5().text_color(theme.muted_foreground))
            .child(div().text_xs().font_semibold().truncate().child(model_name))
            .child(div().flex_1())
            .when(has_main, |row| {
                let this = this.clone();
                let on = self.include_context;
                row.child(
                    Button::new("sq-context")
                        .ghost()
                        .xsmall()
                        .selected(on)
                        .label(::djg_l10n::t!("携带主对话"))
                        .tooltip(::djg_l10n::t!("把主对话最近几轮作为背景发给旁白提问"))
                        .on_click(move |_, _, cx| {
                            this.update(cx, |this, cx| {
                                this.include_context = !this.include_context;
                                if this.include_context {
                                    this.pinned_context = None;
                                }
                                cx.notify();
                            })
                        }),
                )
            })
            .when(!self.turns.is_empty(), |row| {
                let this = this.clone();
                row.child(
                    Button::new("sq-clear")
                        .ghost()
                        .xsmall()
                        .label(::djg_l10n::t!("清空"))
                        .on_click(move |_, _, cx| this.update(cx, |this, cx| this.clear(cx))),
                )
            });

        let context_bar = if has_main && self.include_context {
            let status_text = match &preview_snapshot {
                Some(snap) => {
                    let size = format_chars_compact(snap.chars);
                    if snap.tool_count > 0 {
                        ::djg_l10n::t!(
                            "已携带 {turns} 轮 · {tools} 次工具 · 约 {size} 字";
                            turns: snap.turns,
                            tools: snap.tool_count,
                            size: size
                        )
                    } else {
                        ::djg_l10n::t!(
                            "已携带 {turns} 轮 · 约 {size} 字";
                            turns: snap.turns,
                            size: size
                        )
                    }
                }
                None => ::djg_l10n::t!("主对话暂无可携带内容").to_string(),
            };
            let pinned = self.pinned_context.is_some();
            let this_refresh = this.clone();
            Some(
                h_flex()
                    .w_full()
                    .flex_shrink_0()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.35))
                    .child(div().text_xs().text_color(theme.muted_foreground).truncate().flex_1().child(status_text))
                    .when(pinned, |row| {
                        row.child(
                            Button::new("sq-refresh-ctx")
                                .ghost()
                                .xsmall()
                                .label(::djg_l10n::t!("刷新"))
                                .tooltip(::djg_l10n::t!("重新抓取主对话最新上下文"))
                                .on_click(move |_, _, cx| this_refresh.update(cx, |this, cx| this.refresh_context(cx))),
                        )
                    }),
            )
        } else {
            None
        };

        let switch_banner =
            if session_switched {
                let this_rebind = this.clone();
                Some(
                    h_flex()
                        .w_full()
                        .flex_shrink_0()
                        .px_3()
                        .py_1p5()
                        .gap_2()
                        .items_center()
                        .border_b_1()
                        .border_color(theme.border)
                        .bg(theme.primary.opacity(if theme.is_dark() { 0.14 } else { 0.07 }))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .flex_1()
                                .truncate()
                                .child(::djg_l10n::t!("主对话已切换，当前仍绑定原会话")),
                        )
                        .child(
                            Button::new("sq-rebind").ghost().xsmall().label(::djg_l10n::t!("切换")).on_click(
                                move |_, _, cx| this_rebind.update(cx, |this, cx| this.rebind_to_current(cx)),
                            ),
                        ),
                )
            } else {
                None
            };

        let body = if self.turns.is_empty() {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .p_6()
                .gap_2()
                .child(Icon::new(IconName::MessageSquarePlus).size_6().text_color(theme.muted_foreground))
                .child(div().text_sm().font_medium().child(::djg_l10n::t!("旁白提问")))
                .child(note(::djg_l10n::t!("在这里随时提问或查概念，不会打断或污染左侧主对话。"), cx).text_center())
                .into_any_element()
        } else {
            let tint = theme.primary.opacity(if theme.is_dark() { 0.20 } else { 0.09 });
            let last_ix = self.turns.len().saturating_sub(1);
            v_flex()
                .id("sq-messages")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                .p_3()
                .gap_3()
                .children(self.turns.iter().enumerate().map(|(ix, turn)| {
                    if turn.role_user {
                        h_flex()
                            .w_full()
                            .justify_end()
                            .child(
                                div()
                                    .max_w(relative(0.88))
                                    .px_3()
                                    .py_2()
                                    .rounded(px(12.))
                                    .rounded_br(px(4.))
                                    .bg(tint)
                                    .text_sm()
                                    .line_height(relative(1.5))
                                    .child(turn.text.clone()),
                            )
                            .into_any_element()
                    } else {
                        let is_active_stream = self.streaming && ix == last_ix;
                        if turn.text.is_empty() && turn.error.is_none() && is_active_stream {
                            let hint = turn
                                .reasoning
                                .lines()
                                .rev()
                                .map(str::trim)
                                .find(|l| !l.is_empty())
                                .map(|l| clip_head_tail(l, 72));
                            v_flex()
                                .gap_1()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(Spinner::new().xsmall().color(theme.primary))
                                        .child(::djg_l10n::t!("正在思考…")),
                                )
                                .when_some(hint, |col, h| {
                                    col.child(div().text_xs().text_color(theme.muted_foreground).truncate().child(h))
                                })
                                .into_any_element()
                        } else if turn.text.is_empty() && turn.error.is_none() {
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(::djg_l10n::t!("模型未返回内容。"))
                                .into_any_element()
                        } else {
                            let copy_text = turn.text.clone();
                            let insert_text = turn.text.clone();
                            let model = self.model.clone();
                            let has_text = !turn.text.is_empty();
                            v_flex()
                                .w_full()
                                .gap_1()
                                .when(has_text, |col| {
                                    col.child(
                                        div().w_full().text_sm().line_height(relative(1.6)).child(
                                            TextView::markdown(("sq-md", ix), turn.text.clone()).selectable(true),
                                        ),
                                    )
                                })
                                .when_some(turn.error.clone(), |col, err| {
                                    col.child(
                                        div()
                                            .w_full()
                                            .px_3()
                                            .py_2()
                                            .rounded(px(8.))
                                            .bg(theme.danger.opacity(0.1))
                                            .text_xs()
                                            .text_color(theme.danger)
                                            .child(err),
                                    )
                                })
                                .when(!is_active_stream && has_text, |col| {
                                    col.child(
                                        h_flex()
                                            .gap_1()
                                            .child(kit::icon_button(
                                                ("sq-copy", ix),
                                                IconName::Copy,
                                                ::djg_l10n::t!("复制回答"),
                                                move |_, window, cx| {
                                                    kit::copy(window, cx, &copy_text, ::djg_l10n::t!("回答"))
                                                },
                                            ))
                                            .child(kit::icon_button(
                                                ("sq-to-main", ix),
                                                IconName::ArrowUpRight,
                                                ::djg_l10n::t!("插入到主对话输入框"),
                                                move |_, _, cx| {
                                                    let t = insert_text.clone();
                                                    model.update(cx, |m, cx| m.insert_into_chat(t, cx));
                                                },
                                            )),
                                    )
                                })
                                .into_any_element()
                        }
                    }
                }))
                .into_any_element()
        };

        let send_btn = if self.streaming {
            Button::new("sq-stop")
                .small()
                .outline()
                .icon(IconName::CircleStop)
                .on_click(move |_, _, cx| this.update(cx, |this, cx| this.stop(cx)))
        } else {
            Button::new("sq-send")
                .small()
                .primary()
                .icon(IconName::ArrowUp)
                .on_click(move |_, window, cx| this.update(cx, |this, cx| this.submit(window, cx)))
        };

        let composer = h_flex()
            .w_full()
            .flex_shrink_0()
            .p_2p5()
            .gap_2()
            .items_end()
            .border_t_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme.border)
                    .px_2p5()
                    .py_1()
                    .child(Textarea::new(&self.input).appearance(false).bordered(false)),
            )
            .child(send_btn);

        v_flex()
            .size_full()
            .min_w_0()
            .bg(theme.background)
            .child(header)
            .when_some(context_bar, |col, bar| col.child(bar))
            .when_some(switch_banner, |col, banner| col.child(banner))
            .child(div().flex_1().min_h_0().child(body))
            .child(composer)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use djg_core::transcript::Transcript;
    use djg_core::{EventKind, FinishReason, Part, SessionEvent, ToolKind};
    use gpui_kit::{AppContext as _, TestAppContext};
    use serde_json::json;

    use super::{MAX_CONTEXT_CHARS, SideQuestionView, Turn, build_context_snapshot, build_messages};
    use crate::model::Model;
    use crate::tabs::TabKind;
    use crate::testkit::{boot, draw, open};

    fn ev(seq: u64, kind: EventKind) -> SessionEvent {
        SessionEvent { seq, ts: chrono::Utc::now(), run_id: None, kind }
    }

    #[gpui_kit::test]
    fn side_question_tab_opens_and_renders_turns(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));

        model.update(cx, |m, cx| m.open_side_question(cx));
        let has_tab = model.read_with(cx, |m, _| {
            m.panel_open && matches!(m.tabs.active().map(|t| &t.kind), Some(TabKind::SideQuestion(1)))
        });
        assert!(has_tab);

        let (window, view) = open(cx, |window, cx| cx.new(|cx| SideQuestionView::new(model, window, cx)));
        draw(cx, window);

        view.update(cx, |v, cx| {
            v.turns.push(Turn {
                role_user: true,
                text: "What is Rc vs Arc?".into(),
                reasoning: String::new(),
                error: None,
            });
            v.turns.push(Turn {
                role_user: false,
                text: "`Arc` is thread-safe.".into(),
                reasoning: String::new(),
                error: None,
            });
            cx.notify();
        });
        draw(cx, window);
    }

    #[test]
    fn context_snapshot_survives_many_trailing_tool_calls() {
        let mut events = vec![
            ev(
                1,
                EventKind::UserMessage {
                    parts: vec![Part::text("请排查侧边栏提问没带上下文的问题")],
                    injected: false,
                    queued_id: None,
                    model: None,
                },
            ),
            ev(
                2,
                EventKind::AssistantMessage {
                    text: "我先检查一下相关代码。".into(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: None,
                    finish: FinishReason::ToolCalls,
                    model: None,
                    provider_data: None,
                    timing: None,
                },
            ),
        ];
        for i in 0..20u64 {
            events.push(ev(
                10 + i,
                EventKind::ToolCall {
                    call_id: format!("c{i}"),
                    name: "read_file".into(),
                    arguments: json!({ "path": format!("src/file_{i}.rs") }),
                    tool_kind: ToolKind::Read,
                    summary: format!("read src/file_{i}.rs"),
                },
            ));
        }
        let transcript = Transcript::from_events(&events);
        let snap = build_context_snapshot(
            &transcript.items,
            Some(Path::new("/repo/dajieguo")),
            Some("侧边栏审查"),
            MAX_CONTEXT_CHARS,
        )
        .expect("should keep user/assistant context despite 20 trailing tools");
        assert_eq!(snap.turns, 1);
        assert!(snap.text.contains("请排查侧边栏提问没带上下文的问题"));
        assert!(snap.text.contains("我先检查一下相关代码。"));
        assert!(snap.text.contains("Workspace: /repo/dajieguo"));
        assert!(snap.text.contains("Session: 侧边栏审查"));
        assert!(snap.text.contains("[Tool running: read src/file_19.rs]"));
    }

    #[test]
    fn context_snapshot_includes_compaction_summary() {
        let events = vec![
            ev(
                1,
                EventKind::UserMessage {
                    parts: vec![Part::text("老问题")],
                    injected: false,
                    queued_id: None,
                    model: None,
                },
            ),
            ev(
                2,
                EventKind::Compaction {
                    summary: "此前已完成 auth 模块重构。".into(),
                    tokens_before: 10_000,
                    tokens_after: Some(2_000),
                    first_kept_seq: 3,
                    protected_user_seq: None,
                    pruned_outputs: std::collections::BTreeMap::new(),
                    native: None,
                },
            ),
            ev(
                3,
                EventKind::UserMessage {
                    parts: vec![Part::text("继续检查测试")],
                    injected: false,
                    queued_id: None,
                    model: None,
                },
            ),
        ];
        let transcript = Transcript::from_events(&events);
        let snap = build_context_snapshot(&transcript.items, None, None, MAX_CONTEXT_CHARS).unwrap();
        assert!(snap.has_compaction);
        assert!(snap.text.contains("此前已完成 auth 模块重构。"));
        assert!(snap.text.contains("继续检查测试"));
        assert!(!snap.text.contains("老问题"));
    }

    #[test]
    fn context_snapshot_drops_oldest_entries_before_newest() {
        let events = vec![
            ev(
                1,
                EventKind::UserMessage {
                    parts: vec![Part::text("a".repeat(800))],
                    injected: false,
                    queued_id: None,
                    model: None,
                },
            ),
            ev(
                2,
                EventKind::UserMessage {
                    parts: vec![Part::text("最新问题很关键")],
                    injected: false,
                    queued_id: None,
                    model: None,
                },
            ),
        ];
        let transcript = Transcript::from_events(&events);
        let snap = build_context_snapshot(&transcript.items, None, None, 200).unwrap();
        assert!(snap.text.contains("最新问题很关键"));
        assert!(!snap.text.contains(&"a".repeat(100)));
    }

    #[test]
    fn build_messages_merges_adjacent_same_role_turns() {
        let turns = vec![
            Turn { role_user: true, text: "first".into(), reasoning: String::new(), error: None },
            Turn { role_user: false, text: String::new(), reasoning: String::new(), error: Some("boom".into()) },
            Turn { role_user: true, text: "second".into(), reasoning: String::new(), error: None },
        ];
        let msgs = build_messages(&turns);
        assert_eq!(msgs.len(), 1);
        assert!(matches!(msgs[0].role, djg_core::message::Role::User));
        assert!(msgs[0].parts.iter().any(|p| matches!(p, Part::Text { text } if text == "first\n\nsecond")));
    }

    #[gpui_kit::test]
    fn side_question_isolates_scope_across_sessions_and_providers(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));

        let ws_a = std::env::temp_dir().join(format!("sq-a-{}", djg_core::new_id()));
        let ws_b = std::env::temp_dir().join(format!("sq-b-{}", djg_core::new_id()));
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();

        let sid_a = model.update(cx, |m, cx| {
            m.set_workspace(ws_a.clone(), cx);
            let s = m.core.harness.new_session(ws_a.clone()).unwrap();
            let id = s.id.clone();
            m.select(Some(id.clone()), cx);
            id
        });
        let sid_b = model.update(cx, |m, _| m.core.harness.new_session(ws_b.clone()).unwrap().id.clone());

        let (window, view) = open(cx, |window, cx| cx.new(|cx| SideQuestionView::new(model.clone(), window, cx)));

        // 在会话 A 下记录一轮旁白提问与上下文绑定
        view.update(cx, |v, _| {
            v.turns.push(Turn {
                role_user: true,
                text: "Project A secret question".into(),
                reasoning: String::new(),
                error: None,
            });
            v.bound_session_id = Some(sid_a.clone());
            v.bound_workspace = Some(ws_a.clone());
            v.bound_recipient = Some("provider-a".into());
        });

        // 切到项目 B 的会话 B 后，旧旁白标签不得被 `/btw` 复用
        model.update(cx, |m, cx| {
            m.set_workspace(ws_b.clone(), cx);
            m.select(Some(sid_b.clone()), cx);
        });
        let reusable_in_b = view.read_with(cx, |v, cx| v.matches_current_scope(model.read(cx)));
        assert!(!reusable_in_b, "切换项目/会话后旧旁白标签不应被复用");

        // 切回会话 A，但若模型接收方变化同样不可复用
        model.update(cx, |m, cx| {
            m.set_workspace(ws_a.clone(), cx);
            m.select(Some(sid_a.clone()), cx);
        });
        let reusable_diff_recipient = view.read_with(cx, |v, cx| v.matches_current_scope(model.read(cx)));
        assert!(!reusable_diff_recipient, "模型接收方变化时旧旁白标签不应被复用");

        // 手动「切换」到当前会话时必须清空旧问答，避免跨项目残留
        view.update(cx, |v, cx| v.rebind_to_current(cx));
        let cleared = view.read_with(cx, |v, _| v.turns.is_empty() && v.pinned_context.is_none());
        assert!(cleared, "rebind_to_current 应清空旧会话历史与快照");
        draw(cx, window);

        let _ = std::fs::remove_dir_all(&ws_a);
        let _ = std::fs::remove_dir_all(&ws_b);
    }
}
