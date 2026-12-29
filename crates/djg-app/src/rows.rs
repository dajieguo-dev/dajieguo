//! 转录里每一行怎么画：用户消息、助手文字与思考过程、工具卡片、提示与压缩分隔。
//!
//! 一行对应转录里的一个条目。这里只读 `Model`，点击展开/收起也只是改 `Model` 里的开关；
//! 行高变了要不要重新测量，由 `signature` 告诉聊天区。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::Path;

use djg_core::transcript::{AssistantItem, Item, SleepItem, ToolItem, ToolState, Transcript};
use djg_core::{
    AgentStatus, ApprovalOutcome, FinishReason, NoticeLevel, Part, SleepOutcome, TodoStatus, ToolDisplay, ToolKind,
};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::text::TextView;

use crate::kit::{self, mono, note, tag};
use crate::model::{AttachmentContent, ComposerFileDraft, ComposerImageDraft, Model};
use crate::prelude::*;
use crate::tabs::AttachmentTarget;
use crate::theme::{Tone, tone_colors, tone_solid};

/// 对话一列的最大宽度：窗口再宽，一行字也不拉成横幅。
pub const COLUMN: f32 = 780.;

/// 命令输出、diff 等在卡片里最多显示这么高，再多就在里面滚动。
const BODY_MAX_H: f32 = 320.;

/// 输出太长时只保留前后各这么多行。
const HEAD_LINES: usize = 120;
const TAIL_LINES: usize = 160;
const DIFF_LINES: usize = 400;

// ---- 展示行与中间过程折叠 ---------------------------------------------------------------------

/// 聊天区里实际渲染的一行：要么对应转录里的某一条，要么是一组已完成的中间过程折叠条。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayRow {
    /// 对应 `transcript.items[ix]`；`in_process` 表示正处在某个已展开的中间过程组里。
    Item { ix: usize, in_process: bool },
    /// 一轮对话里最终回复之前的中间过程（思考与工具调用）。
    Process { key: String, range: Range<usize>, expanded: bool },
}

/// 一条助手消息是否属于本轮的最终回复（流式已结束、有正文、非工具调用/中断/出错）。
fn is_final_reply(item: &Item) -> bool {
    matches!(
        item,
        Item::Assistant(a)
            if !a.streaming
                && !a.text.trim().is_empty()
                && matches!(a.finish, Some(FinishReason::Stop | FinishReason::Length | FinishReason::ContentFilter))
    )
}

/// 写入进度的工具调用默认不在对话列表中展示，统一在底部对话框区域展示。
fn is_hidden_todo(item: &Item) -> bool {
    matches!(
        item,
        Item::Tool(t)
            if t.state != ToolState::Failed
                && (t.name == "todo_write" || matches!(t.display, Some(ToolDisplay::Todos { .. })))
    )
}

/// 一条记录是否属于中间步骤（工具调用或中间助手发言，不含被隐藏的进度写入）。
fn is_process_step(item: &Item) -> bool {
    !is_hidden_todo(item) && matches!(item, Item::Tool(_) | Item::Assistant(_))
}

/// 把转录条目整理成聊天区展示行：每段 Agent 执行完成后，把本轮最后回复之前的中间过程默认折叠为一行。
pub fn build_display_rows(items: &[Item], busy: bool, is_open: impl Fn(&str) -> Option<bool>) -> Vec<DisplayRow> {
    let mut rows = Vec::with_capacity(items.len());
    let mut seg_start = 0;

    for (ix, item) in items.iter().enumerate() {
        if matches!(item, Item::User { .. } | Item::Sleep(_)) {
            // 后面已经有新消息或等待指令，说明前一段 Agent 执行已经结束
            push_turn_rows(&mut rows, items, seg_start..ix, false, &is_open);
            rows.push(DisplayRow::Item { ix, in_process: false });
            seg_start = ix + 1;
        }
    }

    push_turn_rows(&mut rows, items, seg_start..items.len(), busy, &is_open);
    rows
}

fn push_visible_item(rows: &mut Vec<DisplayRow>, items: &[Item], ix: usize, in_process: bool) {
    if items.get(ix).is_some_and(is_hidden_todo) {
        return;
    }
    rows.push(DisplayRow::Item { ix, in_process });
}

fn push_turn_rows(
    rows: &mut Vec<DisplayRow>,
    items: &[Item],
    range: Range<usize>,
    is_busy_turn: bool,
    is_open: &impl Fn(&str) -> Option<bool>,
) {
    let seg_start = range.start;
    let seg_end = range.end;
    if seg_start >= seg_end {
        return;
    }

    if !is_busy_turn
        && let Some(rel_last) = items[seg_start..seg_end].iter().rposition(is_process_step)
        && is_final_reply(&items[seg_start + rel_last])
        && let Some(rel_first) = items[seg_start..seg_start + rel_last].iter().position(is_process_step)
    {
        let proc_start = seg_start + rel_first;
        let last_ix = seg_start + rel_last;
        for i in seg_start..proc_start {
            push_visible_item(rows, items, i, false);
        }
        let seq = items[last_ix].seq();
        let group_key = if seq > 0 { format!("p{seq}") } else { format!("p-ix{last_ix}") };
        let expanded = is_open(&group_key).unwrap_or(false);
        rows.push(DisplayRow::Process { key: group_key, range: proc_start..last_ix, expanded });
        if expanded {
            for i in proc_start..last_ix {
                push_visible_item(rows, items, i, true);
            }
        }
        for i in last_ix..seg_end {
            push_visible_item(rows, items, i, false);
        }
        return;
    }

    for i in seg_start..seg_end {
        push_visible_item(rows, items, i, false);
    }
}

fn process_stats(items: &[Item], range: Range<usize>) -> (usize, usize, usize) {
    let (mut steps, mut tools, mut failed) = (0, 0, 0);
    for item in items.get(range).unwrap_or(&[]) {
        if is_hidden_todo(item) {
            continue;
        }
        match item {
            Item::Assistant(_) => steps += 1,
            Item::Tool(t) => {
                tools += 1;
                if t.state == ToolState::Failed {
                    failed += 1;
                }
            }
            _ => {}
        }
    }
    (steps, tools, failed)
}

/// 一个展示行的签名：签名变了，聊天区就重新测量这一行。
pub fn display_row_signature(m: &Model, sid: &str, items: &[Item], row: &DisplayRow) -> u64 {
    match row {
        DisplayRow::Item { ix, in_process } => {
            let mut h = DefaultHasher::new();
            in_process.hash(&mut h);
            if let Some(item) = items.get(*ix) {
                signature(m, sid, *ix, item).hash(&mut h);
            }
            h.finish()
        }
        DisplayRow::Process { key, range, expanded } => {
            let mut h = DefaultHasher::new();
            6u8.hash(&mut h);
            key.hash(&mut h);
            expanded.hash(&mut h);
            process_stats(items, range.clone()).hash(&mut h);
            h.finish()
        }
    }
}

// ---- 行的标识与签名 ---------------------------------------------------------------------------

/// 一行在会话里的稳定标识（展开状态按它记）。
pub fn key(item: &Item, ix: usize) -> String {
    match item {
        Item::User { seq, .. } => format!("u{seq}"),
        Item::Assistant(a) if a.seq > 0 => format!("a{}", a.seq),
        Item::Assistant(_) => "a-live".to_string(),
        Item::Tool(t) if !t.call_id.is_empty() => format!("t{}", t.call_id),
        Item::Tool(_) => format!("t-live{ix}"),
        Item::Notice { seq, .. } => format!("n{seq}"),
        Item::Compaction { seq, .. } => format!("c{seq}"),
        Item::Sleep(s) => format!("s{}", s.seq),
    }
}

/// 一行里影响高度的东西的摘要：摘要变了，聊天区就重新测量这一行。
pub fn signature(m: &Model, sid: &str, ix: usize, item: &Item) -> u64 {
    let mut h = DefaultHasher::new();
    m.is_work_mode().hash(&mut h);
    m.open_state(sid, &key(item, ix)).hash(&mut h);
    match item {
        Item::User { parts, injected, model, .. } => {
            1u8.hash(&mut h);
            injected.hash(&mut h);
            model.as_ref().map(|m| (&m.provider, &m.model)).hash(&mut h);
            parts.iter().map(part_len).sum::<usize>().hash(&mut h);
        }
        Item::Assistant(a) => {
            2u8.hash(&mut h);
            (a.text.len(), a.reasoning.len(), a.streaming, a.usage.is_some(), a.timing.is_some()).hash(&mut h);
            a.finish.map(|f| f as u8).hash(&mut h);
        }
        Item::Tool(t) => {
            3u8.hash(&mut h);
            (t.state as u8, t.summary.len(), t.live_output.len(), t.feedback.is_some()).hash(&mut h);
            t.output.as_ref().map(|o| o.len()).hash(&mut h);
            t.omitted_lines.hash(&mut h);
            t.images.len().hash(&mut h);
            t.approval.map(|a| a as u8).hash(&mut h);
            m.status(sid).is_busy().hash(&mut h);
            if let Some(d) = &t.display {
                display_signature(d, m).hash(&mut h);
            }
        }
        Item::Notice { text, .. } => {
            4u8.hash(&mut h);
            text.len().hash(&mut h);
        }
        Item::Compaction { summary, .. } => {
            5u8.hash(&mut h);
            summary.len().hash(&mut h);
        }
        Item::Sleep(s) => {
            7u8.hash(&mut h);
            let active = s.outcome.is_none() && m.status(sid) == AgentStatus::Sleeping;
            active.hash(&mut h);
            s.outcome.map(|o| o as u8).hash(&mut h);
            s.raw.len().hash(&mut h);
        }
    }
    h.finish()
}

fn part_len(p: &Part) -> usize {
    match p {
        Part::Text { text } => text.len(),
        Part::Image { .. } | Part::ImageRef { .. } => 1,
    }
}

fn display_signature(d: &ToolDisplay, m: &Model) -> u64 {
    let mut h = DefaultHasher::new();
    match d {
        ToolDisplay::Text { text } => text.len().hash(&mut h),
        ToolDisplay::Command { output, exit_code, .. } => (output.len(), *exit_code).hash(&mut h),
        ToolDisplay::Diff { diff, .. } => diff.len().hash(&mut h),
        ToolDisplay::FileRead { to_line, .. } => to_line.hash(&mut h),
        ToolDisplay::Matches { lines, .. } => lines.len().hash(&mut h),
        ToolDisplay::Todos { items } => items.iter().map(|i| i.status as u8).collect::<Vec<_>>().hash(&mut h),
        ToolDisplay::Subagent { session_id, .. } => {
            if let Some(v) = m.view(session_id) {
                v.transcript.items.len().hash(&mut h);
                m.status(session_id).is_busy().hash(&mut h);
                if let Some(Item::Assistant(a)) =
                    v.transcript.items.iter().rev().find(|i| matches!(i, Item::Assistant(_)))
                {
                    a.text.len().hash(&mut h);
                }
                for item in &v.transcript.items {
                    if let Item::Tool(t) = item {
                        (t.state as u8).hash(&mut h);
                    }
                }
            }
        }
        ToolDisplay::Job { job_id } => {
            if let Some(info) = m.core.harness.jobs().info(job_id) {
                info.status.label().hash(&mut h);
            }
        }
        ToolDisplay::Markdown { text } => text.len().hash(&mut h),
    }
    h.finish()
}

// ---- 一行 -------------------------------------------------------------------------------------

/// 第 `display_ix` 个展示行。
pub fn render_display_row(model: &Entity<Model>, rows: &[DisplayRow], display_ix: usize, cx: &App) -> AnyElement {
    let m = model.read(cx);
    let Some(view) = m.current() else { return div().into_any_element() };
    let items = &view.transcript.items;
    let Some(row) = rows.get(display_ix) else { return div().into_any_element() };
    let prev = display_ix.checked_sub(1).and_then(|p| rows.get(p));
    let sid = view.meta.id.clone();
    let busy = m.status(&sid).is_busy();
    let gap = gap_before_display(prev, row, items);

    let (body, in_process) = match row {
        DisplayRow::Process { key, range, expanded } => {
            (process_row(model, &sid, key, items, range.clone(), *expanded, cx), false)
        }
        DisplayRow::Item { ix, in_process } => {
            let Some(item) = items.get(*ix) else { return div().into_any_element() };
            let key = key(item, *ix);
            let open = m.open_state(&sid, &key);
            let body = match item {
                Item::User { seq, parts, injected, model: msg_model } => {
                    // 子任务里的消息不做多模型比较
                    let compare = (!injected && !view.meta.is_child()).then(|| (model.clone(), sid.clone(), *seq));
                    let model_name = msg_model.as_ref().map(|_| crate::composer::model_label(model, msg_model, cx));
                    user_row(model, &sid, *seq, parts, *injected, model_name, compare, *ix, cx)
                }
                Item::Assistant(a) => assistant_row(model, &sid, &key, *ix, a, busy, open, cx),
                Item::Tool(t) => tool_row(model, &sid, &key, *ix, t, busy, open, cx),
                Item::Notice { level, text, .. } => notice_row(*level, text, cx),
                Item::Compaction { summary, tokens_before, .. } => {
                    compaction_row(model, &sid, &key, summary, *tokens_before, open.unwrap_or(false), cx)
                }
                Item::Sleep(s) => {
                    let active = s.outcome.is_none() && m.status(&sid) == AgentStatus::Sleeping;
                    let queued_count = if active { m.queued().len() } else { 0 };
                    sleep_row(model, &sid, s, active, queued_count, cx)
                }
            };
            (body, *in_process)
        }
    };

    let theme = cx.theme();
    let inner = div().w_full().max_w(px(COLUMN)).child(if in_process {
        div().w_full().pl_3().border_l_2().border_color(theme.border.opacity(0.7)).child(body).into_any_element()
    } else {
        body
    });
    div().w_full().flex().justify_center().pt(px(gap)).child(inner).into_any_element()
}

fn gap_before_display(prev: Option<&DisplayRow>, cur: &DisplayRow, items: &[Item]) -> f32 {
    let Some(prev) = prev else { return 8. };
    match (prev, cur) {
        (DisplayRow::Item { ix, .. }, DisplayRow::Process { .. }) => {
            if matches!(items.get(*ix), Some(Item::User { .. })) { 18. } else { 14. }
        }
        (DisplayRow::Process { .. }, DisplayRow::Process { .. }) => 12.,
        (DisplayRow::Process { expanded: true, .. }, DisplayRow::Item { in_process: true, .. }) => 8.,
        (DisplayRow::Process { .. }, DisplayRow::Item { ix, .. }) => match items.get(*ix) {
            Some(Item::User { injected: false, .. }) => 28.,
            _ => 14.,
        },
        (DisplayRow::Item { ix: p, .. }, DisplayRow::Item { ix: c, .. }) => match (items.get(*p), items.get(*c)) {
            (Some(p), Some(c)) => gap_before(Some(p), c),
            _ => 12.,
        },
    }
}

fn process_row(
    model: &Entity<Model>,
    sid: &str,
    key: &str,
    items: &[Item],
    range: Range<usize>,
    expanded: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let (steps, tools, failed) = process_stats(items, range);
    let summary = match (steps, tools) {
        (s, t) if s > 0 && t > 0 => ::djg_l10n::t!("中间过程 · {s} 步思考 · {t} 次工具调用"; s: s, t: t),
        (0, t) if t > 0 => ::djg_l10n::t!("中间过程 · {t} 次工具调用"; t: t),
        (s, 0) if s > 0 => ::djg_l10n::t!("中间过程 · {s} 步思考"; s: s),
        _ => ::djg_l10n::t!("中间过程").to_string(),
    };
    let (model, sid, key) = (model.clone(), sid.to_string(), key.to_string());
    h_flex()
        .id(SharedString::from(format!("process-{key}")))
        .w_full()
        .gap_2()
        .px_3()
        .py_1p5()
        .items_center()
        .rounded(px(8.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted.opacity(if theme.is_dark() { 0.22 } else { 0.30 }))
        .cursor_pointer()
        .hover(|style| style.bg(theme.muted.opacity(0.55)).text_color(theme.foreground))
        .text_xs()
        .text_color(theme.muted_foreground)
        .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_open(&sid, &key, !expanded, cx)))
        .child(Icon::new(IconName::Layers).size_3p5())
        .child(div().flex_1().min_w_0().truncate().child(summary))
        .when(failed > 0, |this| this.child(tag(Tone::Bad, ::djg_l10n::t!("{} 次失败", failed), cx)))
        .child(Icon::new(if expanded { IconName::ChevronUp } else { IconName::ChevronDown }).size_3p5())
        .into_any_element()
}

fn gap_before(prev: Option<&Item>, cur: &Item) -> f32 {
    let Some(prev) = prev else { return 8. };
    match (prev, cur) {
        (_, Item::User { injected: false, .. }) => 28.,
        (Item::Tool(_), Item::Tool(_)) => 6.,
        (_, Item::Tool(_)) => 10.,
        (Item::User { .. }, Item::Assistant(_)) => 18.,
        (_, Item::Assistant(_)) => 14.,
        (_, Item::Compaction { .. }) => 18.,
        (_, Item::Sleep(_)) => 18.,
        _ => 12.,
    }
}

// ---- 用户 -------------------------------------------------------------------------------------

fn user_text(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|p| match p {
            Part::Text { text } => Some(text.as_str()),
            Part::Image { .. } | Part::ImageRef { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 把用户消息（正文 + 图片 Part）拆回输入框草稿的 `(干净正文, 文件附件, 图片附件)`；base64 解码失败的图片跳过。
pub(crate) fn composer_draft_from_parts(parts: &[Part]) -> (String, Vec<ComposerFileDraft>, Vec<ComposerImageDraft>) {
    use base64::Engine as _;

    let text = user_text(parts);
    let (files, body_text) = djg_core::extract_attached_files(&text);
    let file_drafts = files
        .into_iter()
        .map(|f| ComposerFileDraft {
            name: f.name,
            kind: f.kind,
            text: f.content,
            source_path: f.source_path.map(std::path::PathBuf::from),
        })
        .collect();
    let image_drafts = parts
        .iter()
        .filter_map(|p| match p {
            Part::Image { media_type, data, name } => base64::engine::general_purpose::STANDARD
                .decode(data)
                .ok()
                .map(|bytes| ComposerImageDraft { media_type: media_type.clone(), bytes, name: name.clone() }),
            _ => None,
        })
        .collect();
    (body_text, file_drafts, image_drafts)
}

/// `compare` 是（模型，会话，这条消息的序号）：给了就在消息旁边放「多模型比较」按钮。
#[allow(clippy::too_many_arguments)]
fn user_row(
    model: &Entity<Model>,
    sid: &str,
    seq: u64,
    parts: &[Part],
    injected: bool,
    model_name: Option<String>,
    compare: Option<(Entity<Model>, String, u64)>,
    ix: usize,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let text = user_text(parts);
    let (attached_files, body_text) = djg_core::extract_attached_files(&text);
    let image_parts: Vec<(&str, Option<&str>)> = parts
        .iter()
        .filter_map(|p| match p {
            Part::Image { media_type, name, .. } => Some((media_type.as_str(), name.as_deref())),
            _ => None,
        })
        .collect();
    let images = image_parts.len();

    if injected {
        // 系统代发的消息（后台任务完成通知等）：小字一行，不冒充用户
        let first = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('<'))
            .unwrap_or(::djg_l10n::t!("系统通知"))
            .to_string();
        return h_flex()
            .w_full()
            .gap_2()
            .items_center()
            .justify_center()
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(Icon::new(IconName::Bell).size_3p5())
            .child(div().min_w_0().truncate().child(first))
            .into_any_element();
    }

    let tint = theme.primary.opacity(if theme.is_dark() { 0.20 } else { 0.09 });
    let group: SharedString = format!("user-{ix}").into();
    let copy_text = if body_text.is_empty() { text.clone() } else { body_text.clone() };
    let edit_parts = parts.to_vec();
    let can_act = !body_text.is_empty() || !attached_files.is_empty() || images > 0;
    let file_names: Vec<String> = attached_files.iter().map(|f| f.name.clone()).collect();

    let image_strip = (!image_parts.is_empty()).then(|| {
        let items = image_parts.iter().enumerate().map(|(img_ix, (media_type, name))| {
            let display_name = name
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| ::djg_l10n::t!("图片 {n}"; n: img_ix + 1));
            let decoded = model.read(cx).user_image(sid, seq, img_ix);
            if let Some(image) = decoded {
                let tip = ::djg_l10n::t!("{name} · 点击在侧边栏查看大图"; name: display_name);
                let model = model.clone();
                let target = AttachmentTarget {
                    session_id: sid.to_string(),
                    seq,
                    index: 10_000 + img_ix,
                    name: display_name.clone(),
                };
                let content = AttachmentContent::Image { media_type: (*media_type).to_string(), image: image.clone() };
                div()
                    .id(SharedString::from(format!("user-img-{ix}-{img_ix}")))
                    .size(px(72.))
                    .flex_shrink_0()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background.opacity(0.4))
                    .overflow_hidden()
                    .cursor_pointer()
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        model.update(cx, |m, cx| m.open_attachment(target.clone(), content.clone(), cx));
                    })
                    .child(img(image).size_full().object_fit(ObjectFit::Cover))
                    .into_any_element()
            } else {
                h_flex()
                    .id(SharedString::from(format!("user-img-chip-{ix}-{img_ix}")))
                    .px_2()
                    .py_0p5()
                    .gap_1p5()
                    .items_center()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border.opacity(0.75))
                    .bg(theme.background.opacity(if theme.is_dark() { 0.35 } else { 0.65 }))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(Icon::new(IconName::Image).size_3p5().flex_shrink_0())
                    .child(div().max_w(px(240.)).truncate().child(display_name))
                    .into_any_element()
            }
        });
        h_flex().gap_2().flex_wrap().items_center().children(items)
    });

    let file_strip = (!attached_files.is_empty()).then(|| {
        let links = attached_files.into_iter().enumerate().map(|(file_ix, file)| {
            let icon = kit::file_icon(Path::new(&file.name));
            let tip = ::djg_l10n::t!("点击在侧边栏查看 {name}"; name: file.name);
            let label = file.name.clone();
            let model = model.clone();
            let target = AttachmentTarget { session_id: sid.to_string(), seq, index: file_ix, name: file.name.clone() };
            let content = AttachmentContent::Text { name: file.name, kind: file.kind, content: file.content };
            h_flex()
                .id(SharedString::from(format!("user-file-{ix}-{file_ix}")))
                .px_2()
                .py_0p5()
                .gap_1p5()
                .items_center()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border.opacity(0.75))
                .bg(theme.background.opacity(if theme.is_dark() { 0.35 } else { 0.65 }))
                .cursor_pointer()
                .hover(|s| s.bg(theme.primary.opacity(0.14)).border_color(theme.primary.opacity(0.5)))
                .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    model.update(cx, |m, cx| m.open_attachment(target.clone(), content.clone(), cx));
                })
                .child(Icon::new(icon).size_3p5().flex_shrink_0().text_color(theme.primary))
                .child(div().max_w(px(280.)).truncate().text_sm().text_color(theme.primary).underline().child(label))
        });
        h_flex().gap_1p5().flex_wrap().items_center().children(links)
    });

    h_flex()
        .w_full()
        .group(group.clone())
        .gap_1p5()
        .items_center()
        .justify_end()
        .when_some(compare.clone(), |row, (model, sid, _)| {
            row.child(
                kit::icon_button(
                    ("fork-user", ix),
                    IconName::GitFork,
                    ::djg_l10n::t!("分支对话"),
                    move |_, window, cx| match model.update(cx, |m, cx| m.fork_session(&sid, cx)) {
                        Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("已创建分支对话")),
                        Err(e) => kit::fail(window, cx, e),
                    },
                )
                .opacity(0.)
                .group_hover(group.clone(), |style| style.opacity(1.)),
            )
        })
        .when_some(compare.clone().filter(|_| can_act), |row, (model, _, _)| {
            let edit_parts = edit_parts.clone();
            row.child(
                kit::icon_button(
                    ("edit-user", ix),
                    IconName::Pencil,
                    ::djg_l10n::t!("编辑并重发"),
                    move |_, _, cx| {
                        let (body, files, images) = composer_draft_from_parts(&edit_parts);
                        model
                            .update(cx, |m, cx| m.fill_composer_draft(body.clone(), files.clone(), images.clone(), cx));
                    },
                )
                .opacity(0.)
                .group_hover(group.clone(), |style| style.opacity(1.)),
            )
        })
        .when_some(compare, |row, (model, sid, seq)| {
            row.child(
                kit::icon_button(
                    ("compare-user", ix),
                    IconName::Columns2,
                    ::djg_l10n::t!("多模型比较"),
                    move |_, window, cx| crate::comparison_dialog::open(model.clone(), sid.clone(), seq, window, cx),
                )
                .opacity(0.)
                .group_hover(group.clone(), |style| style.opacity(1.)),
            )
        })
        .child(
            kit::icon_button(("copy-user", ix), IconName::Copy, ::djg_l10n::t!("复制"), move |_, window, cx| {
                kit::copy(window, cx, &copy_text, ::djg_l10n::t!("消息"))
            })
            .opacity(0.)
            .group_hover(group, |style| style.opacity(1.)),
        )
        .child({
            let tip_text = body_text.clone();
            let tip_files = file_names;
            let tip_model = model_name;
            let has_tip = !tip_text.is_empty() || !tip_files.is_empty() || images > 0 || tip_model.is_some();
            v_flex()
                .id(SharedString::from(format!("user-bubble-{ix}")))
                .max_w(relative(0.84))
                .px_4()
                .py_2p5()
                .gap_1p5()
                .rounded(px(18.))
                .rounded_br(px(6.))
                .bg(tint)
                .text_size(px(15.))
                .line_height(relative(1.55))
                .when(has_tip, |this| {
                    this.tooltip(move |_, cx| {
                        crate::composer::message_tooltip(
                            tip_text.clone(),
                            tip_files.clone(),
                            images,
                            tip_model.clone(),
                            cx,
                        )
                    })
                })
                .children(image_strip)
                .children(file_strip)
                .when(!body_text.is_empty(), |this| this.child(body_text))
        })
        .into_any_element()
}

// ---- 助手 -------------------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn assistant_row(
    model: &Entity<Model>,
    sid: &str,
    key: &str,
    ix: usize,
    a: &AssistantItem,
    busy: bool,
    open: Option<bool>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let waiting = a.streaming && a.text.is_empty();
    let reasoning_open = open.unwrap_or(waiting);
    let has_reasoning = !a.reasoning.trim().is_empty();
    let finished_turn = !a.streaming && !matches!(a.finish, Some(FinishReason::ToolCalls) | None);

    v_flex()
        .w_full()
        .gap_2()
        .when(has_reasoning || (waiting && !has_reasoning), |this| {
            this.child(reasoning_block(model, sid, key, ix, a, waiting, reasoning_open, cx))
        })
        .when(!a.text.is_empty(), |this| {
            let id: SharedString = format!("{sid}:{key}:text").into();
            this.child(
                div()
                    .w_full()
                    .text_size(px(15.))
                    .line_height(relative(1.65))
                    .child(TextView::markdown(id, a.text.clone()).selectable(true)),
            )
        })
        .when(finished_turn, |this| this.child(assistant_footer(model, ix, a, busy, cx)))
        .text_color(theme.foreground)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn reasoning_block(
    model: &Entity<Model>,
    sid: &str,
    key: &str,
    ix: usize,
    a: &AssistantItem,
    waiting: bool,
    open: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let reasoning_id = SharedString::from(format!("{sid}:{key}:reasoning"));
    let (model, sid, key) = (model.clone(), sid.to_string(), key.to_string());
    let has_text = !a.reasoning.trim().is_empty();
    let label: AnyElement = if waiting {
        kit::thinking_label(
            if has_text { ::djg_l10n::t!("正在思考") } else { ::djg_l10n::t!("正在思考…") },
            ("shimmer", ix),
            theme.muted_foreground,
        )
    } else {
        div().child(::djg_l10n::t!("思考过程")).into_any_element()
    };
    let header = h_flex()
        .id(("reasoning", ix))
        .gap_1p5()
        .items_center()
        .text_sm()
        .text_color(theme.muted_foreground)
        .when(has_text, |this| {
            this.cursor_pointer()
                .hover(|style| style.text_color(theme.foreground))
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_open(&sid, &key, !open, cx)))
        })
        .child(Icon::new(IconName::Brain).size_3p5())
        .child(label)
        .when(has_text, |this| {
            this.child(Icon::new(if open { IconName::ChevronUp } else { IconName::ChevronDown }).size_3p5())
        });

    let body = open.then(|| {
        div()
            .mt_1p5()
            .ml_1()
            .pl_3()
            .border_l_2()
            .border_color(theme.border)
            .text_sm()
            .line_height(relative(1.6))
            .text_color(theme.muted_foreground)
            .child(ChainedScroll::new(reasoning_id, 260., a.reasoning.trim().to_string()))
    });
    v_flex().w_full().child(header).children(body).into_any_element()
}

fn assistant_footer(model: &Entity<Model>, ix: usize, a: &AssistantItem, busy: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let text = a.text.clone();
    let usage = a.usage.map(|u| {
        let mut s = format!("↑{} ↓{}", kit::tokens(u.input_tokens), kit::tokens(u.output_tokens));
        if u.input_tokens > 0 && u.cache_read_tokens > 0 {
            s.push_str(&::djg_l10n::t!(" · 缓存命中 {p0}%"; p0: format!("{0:.0}", u.cache_hit_ratio() * 100.)));
        }
        if let Some(tps) = a.timing.and_then(|t| t.tps()) {
            s.push_str(&format!(" · {} t/s", if tps >= 100. { format!("{tps:.0}") } else { format!("{tps:.1}") }));
        }
        s
    });
    let warning = match a.finish {
        Some(FinishReason::Length) => Some(::djg_l10n::t!("输出被长度上限截断")),
        Some(FinishReason::ContentFilter) => Some(::djg_l10n::t!("被内容审核拦截")),
        Some(FinishReason::LoopAborted) => Some(::djg_l10n::t!("输出重复循环已中止")),
        Some(FinishReason::Error) => Some(::djg_l10n::t!("模型调用出错")),
        Some(FinishReason::Interrupted) => Some(::djg_l10n::t!("已中断")),
        _ => None,
    };
    h_flex()
        .gap_2()
        .items_center()
        .text_xs()
        .text_color(theme.muted_foreground)
        .when(!text.is_empty(), |this| {
            let text_word = text.clone();
            let text_md = text.clone();
            let model_word = model.clone();
            let model_md = model.clone();
            this.child(kit::icon_button(
                ("copy-answer", ix),
                IconName::Copy,
                ::djg_l10n::t!("复制回答"),
                move |_, window, cx| kit::copy(window, cx, &text, ::djg_l10n::t!("回答")),
            ))
            .child(kit::icon_button(
                ("export-answer-word", ix),
                IconName::FileText,
                ::djg_l10n::t!("导出回答为 Word (.docx)"),
                move |_, window, cx| {
                    cx.stop_propagation();
                    export_answer_text(
                        model_word.clone(),
                        text_word.clone(),
                        djg_plugins::export::TextExportFormat::Docx,
                        window,
                        cx,
                    );
                },
            ))
            .child(kit::icon_button(
                ("export-answer-markdown", ix),
                IconName::File,
                ::djg_l10n::t!("导出回答为 Markdown (.md)"),
                move |_, window, cx| {
                    cx.stop_propagation();
                    export_answer_text(
                        model_md.clone(),
                        text_md.clone(),
                        djg_plugins::export::TextExportFormat::Markdown,
                        window,
                        cx,
                    );
                },
            ))
        })
        .when_some(warning, |this, w| this.child(tag(Tone::Warn, w, cx)))
        .when(
            !busy
                && matches!(
                    a.finish,
                    Some(
                        FinishReason::Length
                            | FinishReason::Error
                            | FinishReason::Interrupted
                            | FinishReason::LoopAborted
                    )
                ),
            |this| {
                let model = model.clone();
                let label = if a.finish == Some(FinishReason::Length) {
                    ::djg_l10n::t!("继续生成")
                } else {
                    ::djg_l10n::t!("重试")
                };
                this.child(
                    Button::new(("retry-answer", ix)).ghost().xsmall().icon(IconName::Play).label(label).on_click(
                        move |_, window, cx| {
                            let res = model.update(cx, |m, cx| m.send(::djg_l10n::t!("请继续").to_string(), false, cx));
                            if let Err(e) = res {
                                kit::warn(window, cx, e);
                            }
                        },
                    ),
                )
            },
        )
        .when_some(usage, |this, u| this.child(u))
        .into_any_element()
}

/// 选保存目录后把回答导出为 Word / Markdown，后台写盘，成功后通知并在右侧预览。
fn export_answer_text(
    model: Entity<Model>,
    text: String,
    format: djg_plugins::export::TextExportFormat,
    window: &mut Window,
    cx: &mut App,
) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(::djg_l10n::t!("选择导出保存位置").into()),
    });
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = picked.await else { return };
        let Some(dir) = paths.into_iter().next() else { return };
        let result = cx
            .background_executor()
            .spawn(async move { djg_plugins::export::export_markdown_text(&text, &dir, format) })
            .await;
        let _ = handle.update(cx, |_, window, cx| match result {
            Ok(out_path) => {
                kit::ok(window, cx, ::djg_l10n::t!("已导出：{path}"; path: out_path.display()));
                model.update(cx, |m, cx| m.open_file(out_path, false, cx));
            }
            Err(e) => kit::fail(window, cx, e),
        });
    })
    .detach();
}

// ---- 工具卡片 ---------------------------------------------------------------------------------

fn kind_icon(kind: ToolKind) -> IconName {
    match kind {
        ToolKind::Read => IconName::FileText,
        ToolKind::Edit => IconName::FilePen,
        ToolKind::Execute => IconName::SquareTerminal,
        ToolKind::Search => IconName::Search,
        ToolKind::Fetch => IconName::Globe,
        ToolKind::Think => IconName::Brain,
        ToolKind::Agent => IconName::Bot,
        ToolKind::Computer => IconName::MousePointerClick,
        ToolKind::Browser => IconName::Globe,
        ToolKind::Mcp => IconName::Plug,
        ToolKind::Other => IconName::Wrench,
    }
}

/// 界面上看到的状态：会话已经空闲却还没结果的调用，是被中断了。
fn shown_state(state: ToolState, busy: bool) -> ToolState {
    if !busy && !state.is_finished() { ToolState::Interrupted } else { state }
}

/// 卡片默认是不是展开的。
fn default_open(t: &ToolItem, state: ToolState) -> bool {
    match state {
        ToolState::Failed => true,
        ToolState::Running => !t.live_output.is_empty(),
        ToolState::Done => matches!(&t.display, Some(ToolDisplay::Diff { diff, .. }) if diff.lines().count() <= 60),
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn tool_row(
    model: &Entity<Model>,
    sid: &str,
    key: &str,
    ix: usize,
    t: &ToolItem,
    busy: bool,
    open: Option<bool>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let state = shown_state(t.state, busy);
    let open = open.unwrap_or_else(|| default_open(t, state));
    let body = if open { tool_body(model, sid, t, state, ix, cx) } else { None };
    let expandable = tool_has_body(t, state);

    let is_work = model.read(cx).is_work_mode();
    let action_label = if is_work { work_tool_label(t) } else { t.kind.label() };
    let summary = if t.summary.is_empty() || t.state == ToolState::Preparing && t.summary == t.name {
        if is_work {
            ::djg_l10n::t!("正在{}…", action_label)
        } else if t.name.is_empty() {
            ::djg_l10n::t!("正在准备工具调用…").to_string()
        } else {
            ::djg_l10n::t!("准备调用 {}…", t.name)
        }
    } else {
        t.summary.clone()
    };
    let monospace =
        !is_work && matches!(t.kind, ToolKind::Execute | ToolKind::Search | ToolKind::Read | ToolKind::Edit);
    let (model, sid, key) = (model.clone(), sid.to_string(), key.to_string());

    let status: AnyElement = match state {
        ToolState::Preparing | ToolState::Pending | ToolState::Running => kit::busy_spinner(Some(theme.primary)),
        ToolState::Done => {
            Icon::new(IconName::Check).size_3p5().text_color(tone_solid(Tone::Good, theme.is_dark())).into_any_element()
        }
        ToolState::Failed => Icon::new(IconName::CircleX).size_3p5().text_color(theme.danger).into_any_element(),
        ToolState::Denied => tag(Tone::Warn, ::djg_l10n::t!("已拒绝"), cx).into_any_element(),
        ToolState::Interrupted => tag(Tone::Quiet, ::djg_l10n::t!("已中断"), cx).into_any_element(),
    };
    let approval_note = match t.approval {
        Some(ApprovalOutcome::AllowedSession) => Some(::djg_l10n::t!("本会话已允许")),
        Some(ApprovalOutcome::AllowedAlways) => Some(::djg_l10n::t!("已始终允许")),
        _ => None,
    };

    let header = h_flex()
        .id(("tool", ix))
        .w_full()
        .gap_2()
        .px_3()
        .py_2()
        .items_center()
        .when(expandable, |this| {
            this.cursor_pointer()
                .hover(|style| style.bg(theme.muted.opacity(0.6)))
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_open(&sid, &key, !open, cx)))
        })
        .child(Icon::new(kind_icon(t.kind)).size_4().text_color(theme.muted_foreground))
        // 待办/提问这类工具，图标加摘要已经够说明白了，不再重复一个「思考」
        .when(t.kind != ToolKind::Think, |this| {
            this.child(div().flex_shrink_0().text_xs().text_color(theme.muted_foreground).child(action_label))
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_sm()
                .when(monospace, |this| this.font_family(theme.mono_font_family.clone()).text_xs())
                .text_color(theme.foreground.opacity(0.9))
                .child(summary),
        )
        .when_some(approval_note, |this, n| this.child(note(n, cx)))
        .child(status)
        .when_some(t.duration_ms.filter(|ms| *ms >= 500), |this, ms| this.child(note(kit::duration_ms(ms), cx)))
        .when(expandable, |this| {
            this.child(
                Icon::new(if open { IconName::ChevronUp } else { IconName::ChevronDown })
                    .size_3p5()
                    .text_color(theme.muted_foreground),
            )
        });

    v_flex()
        .w_full()
        .rounded(px(10.))
        .border_1()
        .border_color(if state == ToolState::Failed { theme.danger.opacity(0.45) } else { theme.border })
        .bg(theme.muted.opacity(if theme.is_dark() { 0.28 } else { 0.35 }))
        .overflow_hidden()
        .child(header)
        .when_some(body, |this, body| this.child(div().border_t_1().border_color(theme.border).child(body)))
        .into_any_element()
}

/// 办公模式下把工具名转成更通俗的动作名称。
fn work_tool_label(t: &ToolItem) -> &'static str {
    match t.name.as_str() {
        "bash" => ::djg_l10n::t!("执行处理脚本"),
        "read" | "read_output" => ::djg_l10n::t!("读取文件"),
        "write" => ::djg_l10n::t!("生成文件"),
        "edit" => ::djg_l10n::t!("修改文件"),
        "ls" => ::djg_l10n::t!("查看文件夹"),
        "glob" => ::djg_l10n::t!("查找文件"),
        "grep" => ::djg_l10n::t!("检索内容"),
        "web_fetch" => ::djg_l10n::t!("查阅网页"),
        "browser" => ::djg_l10n::t!("操作浏览器"),
        "computer" => ::djg_l10n::t!("操作电脑"),
        "subagent" => ::djg_l10n::t!("协作任务"),
        "skill" => ::djg_l10n::t!("加载技能"),
        "skill_search" => ::djg_l10n::t!("搜索技能"),
        "ask_user_question" => ::djg_l10n::t!("向你确认"),
        "exit_plan_mode" => ::djg_l10n::t!("提交方案"),
        "propose_memory" => ::djg_l10n::t!("记录偏好"),
        "office_read" => ::djg_l10n::t!("读取办公文档"),
        "office_write" => ::djg_l10n::t!("生成办公文档"),
        "office_edit" => ::djg_l10n::t!("修改办公文档"),
        "office_convert" => ::djg_l10n::t!("转换文档格式"),
        name if name.starts_with("mcp__") => ::djg_l10n::t!("外部工具"),
        _ => t.kind.label(),
    }
}

/// 这张卡片展开后有没有东西可看。
fn tool_has_body(t: &ToolItem, state: ToolState) -> bool {
    match state {
        ToolState::Preparing => false,
        ToolState::Denied => true,
        _ => {
            t.display.is_some()
                || t.output.as_ref().is_some_and(|o| !o.trim().is_empty())
                || !t.live_output.is_empty()
                || !t.images.is_empty()
        }
    }
}

/// 卡片展开后的内容：工具自己的展示，加上它带回来的图片（截图）。
fn tool_body(
    model: &Entity<Model>,
    sid: &str,
    t: &ToolItem,
    state: ToolState,
    ix: usize,
    cx: &App,
) -> Option<AnyElement> {
    let text = tool_text_body(model, t, state, ix, cx);
    let images = tool_images(model, sid, t, ix, cx);
    // 没有留下恢复版本时，说明为什么（旧会话没有这项记录，就不显示）
    let unprotected = match &t.display {
        Some(ToolDisplay::Diff { checkpoint: None, unprotected: Some(why), .. }) if state == ToolState::Done => {
            Some(div().px_2().py_1().text_xs().text_color(cx.theme().warning).child(why.label()).into_any_element())
        }
        _ => None,
    };
    if text.is_none() && images.is_none() && unprotected.is_none() {
        return None;
    }
    Some(v_flex().children(text).children(images).children(unprotected).into_any_element())
}

/// 工具带回的图片缩略图：点一下在编辑器标签里看大图。
fn tool_images(model: &Entity<Model>, sid: &str, t: &ToolItem, ix: usize, cx: &App) -> Option<AnyElement> {
    if t.images.is_empty() {
        return None;
    }
    let theme = cx.theme();
    let dir = model.read(cx).core.harness.artifact_dir(sid);
    let thumbs = t.images.iter().enumerate().map(|(i, image)| {
        let path = dir.join(&image.file);
        // 按原图的比例放进 360×240 的框里
        let (w, h) = (image.width.max(1) as f32, image.height.max(1) as f32);
        let scale = (360. / w).min(240. / h).min(1.);
        let (model, open_path) = (model.clone(), path.clone());
        div()
            .id(SharedString::from(format!("{}:{ix}:img{i}", t.call_id)))
            .w(px(w * scale))
            .h(px(h * scale))
            .flex_shrink_0()
            .rounded(px(6.))
            .border_1()
            .border_color(theme.border)
            .overflow_hidden()
            .cursor_pointer()
            .tooltip(|window, cx| {
                gpui_kit::component::tooltip::Tooltip::new(::djg_l10n::t!("在编辑器中查看原图")).build(window, cx)
            })
            .on_click(move |_, _, cx| {
                let path = open_path.clone();
                model.update(cx, |m, cx| m.open_file(path, false, cx))
            })
            .child(img(path).size_full().object_fit(ObjectFit::Cover))
    });
    Some(h_flex().px_3().py_2().gap_2().flex_wrap().children(thumbs).into_any_element())
}

fn tool_text_body(model: &Entity<Model>, t: &ToolItem, state: ToolState, ix: usize, cx: &App) -> Option<AnyElement> {
    let theme = cx.theme();
    if state == ToolState::Denied {
        let text = match &t.feedback {
            Some(f) if !f.trim().is_empty() => ::djg_l10n::t!("你拒绝了这次调用，并说明：{}", f.trim()),
            _ => ::djg_l10n::t!("你拒绝了这次调用。").to_string(),
        };
        return Some(div().px_3().py_2().text_sm().text_color(theme.muted_foreground).child(text).into_any_element());
    }
    let id = |part: &str| -> SharedString { format!("{}:{ix}:{part}", t.call_id).into() };

    match &t.display {
        Some(ToolDisplay::Command { command, output, exit_code, truncated }) => {
            Some(command_block(id("cmd"), command, output, t.omitted_lines, *exit_code, *truncated, cx))
        }
        Some(ToolDisplay::Diff { path, diff, added, removed, .. }) => {
            Some(diff_block(model, id("diff"), path, diff, *added, *removed, cx))
        }
        Some(ToolDisplay::FileRead { path, from_line, to_line, total_lines }) => Some(
            div()
                .px_3()
                .py_2()
                .child(path_link(model, id("path"), path, cx))
                .child(note(::djg_l10n::t!("第 {from_line}–{to_line} 行，共 {total_lines} 行"; from_line: from_line, to_line: to_line, total_lines: total_lines), cx))
                .into_any_element(),
        ),
        Some(ToolDisplay::Matches { summary, lines }) => {
            let text = lines.iter().take(60).cloned().collect::<Vec<_>>().join("\n");
            let more = lines.len().saturating_sub(60);
            Some(
                v_flex()
                    .child(div().px_3().pt_2().child(note(summary.clone(), cx)))
                    .child(scroll_text(id("matches"), &text, 0, false, cx))
                    .when(more > 0, |this| this.child(div().px_3().pb_2().child(note(::djg_l10n::t!("…还有 {more} 行"; more: more), cx))))
                    .into_any_element(),
            )
        }
        Some(ToolDisplay::Todos { items }) => Some(todos_block(items, cx)),
        Some(ToolDisplay::Subagent { session_id, title }) => Some(subagent_block(model, session_id, title, cx)),
        Some(ToolDisplay::Job { job_id }) => Some(job_block(model, job_id, cx)),
        Some(ToolDisplay::Markdown { text }) => Some(
            div()
                .px_3()
                .py_2()
                .text_sm()
                .child(TextView::markdown(id("md"), text.clone()).selectable(true))
                .into_any_element(),
        ),
        Some(ToolDisplay::Text { text }) => Some(scroll_text(id("text"), text, t.omitted_lines, state == ToolState::Failed, cx)),
        None => {
            // 还在跑的命令：显示实时输出；其余：模型看到的原文
            let (text, failed) = if !t.live_output.is_empty() && !state.is_finished() {
                (t.live_output.as_str(), false)
            } else {
                (t.output.as_deref().unwrap_or_default(), state == ToolState::Failed)
            };
            (!text.trim().is_empty()).then(|| scroll_text(id("out"), text, t.omitted_lines, failed, cx))
        }
    }
}

/// 独立滚动的小框：每个 `id` 各自记位置（避免所有框同步滚动），
/// 而且滚到顶/底（或者内容没溢出）时不吞掉滚轮事件，让外层对话列表继续往该方向滚动。
#[derive(IntoElement)]
struct ChainedScroll {
    id: ElementId,
    max_h: f32,
    child: AnyElement,
}

impl ChainedScroll {
    fn new(id: impl Into<ElementId>, max_h: f32, child: impl IntoElement) -> Self {
        Self { id: id.into(), max_h, child: child.into_any_element() }
    }
}

/// 监听滚轮事件：只在框内还能往该方向继续滚动时才拦住事件，避免冒泡到外层；
/// 滚到顶/底或内容没溢出时放行，让外层对话列表继续往该方向滚动。
struct ScrollChainGuard {
    handle: ScrollHandle,
}

impl IntoElement for ScrollChainGuard {
    type Element = Self;
    fn into_element(self) -> Self {
        self
    }
}

impl Element for ScrollChainGuard {
    type RequestLayoutState = ();
    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        let style = Style {
            position: Position::Absolute,
            size: size(relative(1.).into(), relative(1.).into()),
            ..Default::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        _cx: &mut App,
    ) -> Hitbox {
        window.insert_hitbox(bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        hitbox: &mut Hitbox,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let hitbox = hitbox.clone();
        let handle = self.handle.clone();
        let line_height = window.line_height();
        let should_consume = std::rc::Rc::new(std::cell::Cell::new(false));
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| match phase {
            DispatchPhase::Capture => {
                let mut consume = false;
                if hitbox.should_handle_scroll(window) {
                    let delta_y = event.delta.pixel_delta(line_height).y;
                    let max_y = handle.max_offset().y;
                    if max_y > px(0.5) && delta_y != px(0.) {
                        let offset_y = handle.offset().y;
                        let at_top = delta_y > px(0.) && offset_y >= px(-0.5);
                        let at_bottom = delta_y < px(0.) && offset_y <= -max_y + px(0.5);
                        consume = !at_top && !at_bottom;
                    }
                }
                should_consume.set(consume);
            }
            DispatchPhase::Bubble => {
                if should_consume.replace(false) {
                    cx.stop_propagation();
                }
            }
        });
    }
}

impl RenderOnce for ChainedScroll {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let handle = window.use_keyed_state(self.id.clone(), cx, |_, _| ScrollHandle::default()).read(cx).clone();
        let area_id = (self.id.clone(), "area");
        let scrollbar_id = (self.id.clone(), "scrollbar");
        let show_scrollbar = !window.is_inspector_picking(cx);
        div()
            .id(self.id)
            .relative()
            .max_h(px(self.max_h))
            .overflow_hidden()
            // 必须放在 area 前面：GPUI 的 Bubble 阶段按注册逆序派发，
            // 这样 area 先处理滚轮滚动，ScrollChainGuard 再决定是否阻止继续冒泡到外层对话列表。
            .child(ScrollChainGuard { handle: handle.clone() })
            .child(div().id(area_id).max_h(px(self.max_h)).overflow_y_scroll().track_scroll(&handle).child(self.child))
            // 不用 .vertical_scrollbar(&handle)：它内部用调用点行号做滚动条 id，
            // 多张卡片同时渲染时会撞 id、共享悬停/拖动状态。这里显式按框 id 区分。
            .when(show_scrollbar, |this| {
                this.child(div().absolute().inset_0().child(
                    gpui_kit::component::scroll::Scrollbar::vertical(&handle).id(scrollbar_id).viewport_from_layout(),
                ))
            })
    }
}

/// 一段等宽文字，太高就在里面滚动；输出里的终端控制符先去掉，过长的中间省略。
fn scroll_text(id: SharedString, text: &str, omitted: usize, failed: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let clean = squeeze(text, omitted);
    ChainedScroll::new(
        id,
        BODY_MAX_H,
        div()
            .px_3()
            .py_2()
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .line_height(relative(1.5))
            .text_color(if failed { theme.danger } else { theme.foreground.opacity(0.85) })
            .child(clean),
    )
    .into_any_element()
}

fn command_block(
    id: SharedString,
    command: &str,
    output: &str,
    omitted: usize,
    exit_code: Option<i32>,
    truncated: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let failed = exit_code.is_some_and(|c| c != 0);
    let output = squeeze(output, omitted);
    v_flex()
        .child(
            div()
                .px_3()
                .pt_2()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(format!("$ {}", command.trim())),
        )
        .when(!output.trim().is_empty(), |this| {
            this.child(ChainedScroll::new(
                id,
                BODY_MAX_H,
                div()
                    .px_3()
                    .py_2()
                    .font_family(theme.mono_font_family.clone())
                    .text_xs()
                    .line_height(relative(1.5))
                    .text_color(theme.foreground.opacity(0.85))
                    .child(output),
            ))
        })
        .child(
            h_flex()
                .px_3()
                .pb_2()
                .pt_1()
                .gap_2()
                .when(failed, |this| {
                    this.child(tag(Tone::Bad, ::djg_l10n::t!("退出码 {}", exit_code.unwrap_or(-1)), cx))
                })
                .when(truncated, |this| {
                    this.child(note(::djg_l10n::t!("输出过长，已截断（完整内容保存在会话文件里）"), cx))
                }),
        )
        .into_any_element()
}

/// 一段 unified diff 逐行着色：加的行绿底、删的行红底、`@@` 行蓝字；最多 `max` 行。
pub fn diff_lines(diff: &str, max: usize, cx: &App) -> Vec<Div> {
    let theme = cx.theme();
    let dark = theme.is_dark();
    let (add_bg, add_ink, _) = tone_colors(Tone::Good, dark);
    let (del_bg, del_ink, _) = tone_colors(Tone::Bad, dark);
    let hunk_ink = tone_colors(Tone::Info, dark).1;
    diff.lines()
        .take(max)
        .map(|line| {
            let header = line.starts_with("+++") || line.starts_with("---");
            let (bg, ink) = if header {
                (None, theme.muted_foreground)
            } else if line.starts_with('+') {
                (Some(add_bg), add_ink)
            } else if line.starts_with('-') {
                (Some(del_bg), del_ink)
            } else if line.starts_with("@@") {
                (None, hunk_ink)
            } else {
                (None, theme.foreground.opacity(0.75))
            };
            div().w_full().px_3().when_some(bg, |this, bg| this.bg(bg)).text_color(ink).child(if line.is_empty() {
                " ".to_string()
            } else {
                line.to_string()
            })
        })
        .collect()
}

/// 文本是不是一份 unified diff（审批卡里的预览用）。
pub fn looks_like_diff(text: &str) -> bool {
    let mut lines = text.lines();
    lines.next().is_some_and(|l| l.starts_with("--- ")) && lines.next().is_some_and(|l| l.starts_with("+++ "))
}

/// 卡片里的文件路径：点一下在编辑器标签里打开这个文件（相对路径按当前对话的文件夹算）。
fn path_link(model: &Entity<Model>, id: SharedString, path: &str, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let target = {
        let p = std::path::PathBuf::from(path);
        if p.is_absolute() { p } else { model.read(cx).workspace.join(p) }
    };
    let model = model.clone();
    let hover = theme.primary;
    mono(path.to_string(), cx)
        .text_xs()
        .id(id)
        .cursor_pointer()
        .hover(move |style| style.text_color(hover).underline())
        .tooltip(|window, cx| {
            gpui_kit::component::tooltip::Tooltip::new(::djg_l10n::t!("在编辑器中打开")).build(window, cx)
        })
        .on_click(move |_, _, cx| {
            let target = target.clone();
            model.update(cx, |m, cx| m.open_file(target, false, cx))
        })
}

fn diff_block(
    model: &Entity<Model>,
    id: SharedString,
    path: &str,
    diff: &str,
    added: u32,
    removed: u32,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let dark = theme.is_dark();
    let total = diff.lines().count();
    let mono_font = theme.mono_font_family.clone();

    v_flex()
        .child(
            h_flex()
                .px_3()
                .py_1p5()
                .gap_2()
                .items_center()
                .child(div().flex_1().min_w_0().truncate().child(path_link(
                    model,
                    format!("{id}:path").into(),
                    path,
                    cx,
                )))
                .child(div().text_xs().text_color(tone_solid(Tone::Good, dark)).child(format!("+{added}")))
                .child(div().text_xs().text_color(tone_solid(Tone::Bad, dark)).child(format!("−{removed}"))),
        )
        .child(ChainedScroll::new(
            id,
            BODY_MAX_H + 40.,
            v_flex()
                .py_1()
                .font_family(mono_font)
                .text_xs()
                .line_height(relative(1.5))
                .children(diff_lines(diff, DIFF_LINES, cx)),
        ))
        .when(total > DIFF_LINES, |this| {
            this.child(div().px_3().py_1p5().child(note(::djg_l10n::t!("…还有 {} 行未显示", total - DIFF_LINES), cx)))
        })
        .into_any_element()
}

fn todos_block(items: &[djg_core::TodoItem], cx: &App) -> AnyElement {
    let theme = cx.theme();
    let dark = theme.is_dark();
    v_flex()
        .px_3()
        .py_2()
        .gap_1p5()
        .children(items.iter().map(|item| {
            let (icon, color) = match item.status {
                TodoStatus::Completed => (IconName::CircleCheck, tone_solid(Tone::Good, dark)),
                TodoStatus::InProgress => (IconName::CircleDot, theme.primary),
                TodoStatus::Pending => (IconName::Circle, theme.muted_foreground),
            };
            let text = match (&item.status, &item.active_form) {
                (TodoStatus::InProgress, Some(active)) if !active.is_empty() => active.clone(),
                _ => item.content.clone(),
            };
            h_flex()
                .gap_2()
                .items_start()
                .child(div().mt(px(2.)).child(Icon::new(icon).size_3p5().text_color(color)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_sm()
                        .when(item.status == TodoStatus::Completed, |this| {
                            this.line_through().text_color(theme.muted_foreground)
                        })
                        .child(text),
                )
        }))
        .into_any_element()
}

fn subagent_block(model: &Entity<Model>, session_id: &str, title: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let m = model.read(cx);
    let running = m.status(session_id).is_busy();
    let view = m.view(session_id);
    let tools: Vec<&ToolItem> = view
        .map(|v| {
            v.transcript
                .items
                .iter()
                .filter_map(|i| match i {
                    Item::Tool(t) => Some(t),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    let skipped = tools.len().saturating_sub(6);
    let answer = view.and_then(|v| {
        v.transcript.items.iter().rev().find_map(|i| match i {
            Item::Assistant(a) if !a.text.trim().is_empty() && !a.streaming => Some(a.text.trim().to_string()),
            _ => None,
        })
    });
    // 子任务用的是哪个角色（启动时固定下来的那份，角色之后改了、删了这里照旧）；通用角色不用特别标
    let role = view.and_then(|v| v.meta.role.as_ref()).filter(|pin| pin.id != djg_core::GENERAL_ROLE).map(|pin| {
        let text = if pin.revision > 1 {
            ::djg_l10n::t!("{name} · 第 {n} 版"; name: pin.name, n: pin.revision)
        } else {
            pin.name.clone()
        };
        tag(if pin.read_only { Tone::Info } else { Tone::Quiet }, text, cx)
    });
    // 子任务用了和父任务不同的模型时，直接标出来，方便确认省钱/加速配置生效
    let child_model_tag = view
        .and_then(|v| {
            let child_model = v.meta.model.as_ref()?;
            let parent_model =
                v.meta.parent.as_ref().and_then(|p| m.view(&p.session_id)).and_then(|pv| pv.meta.model.as_ref());
            (parent_model != Some(child_model)).then_some(child_model)
        })
        .map(|model_ref| {
            let short = m
                .provider(&model_ref.provider)
                .and_then(|p| p.model(&model_ref.model))
                .map_or(model_ref.model.as_str(), |info| info.display_name())
                .to_string();
            tag(Tone::Quiet, short, cx)
        });

    v_flex()
        .px_3()
        .py_2()
        .gap_1p5()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().text_sm().font_medium().child(title.to_string()))
                .child(if running {
                    tag(Tone::Info, ::djg_l10n::t!("运行中"), cx)
                } else {
                    tag(Tone::Good, ::djg_l10n::t!("已结束"), cx)
                })
                .children(role)
                .children(child_model_tag),
        )
        .when(skipped > 0, |this| this.child(note(::djg_l10n::t!("前面还有 {skipped} 步"; skipped: skipped), cx)))
        .children(tools.iter().skip(skipped).map(|t| {
            let state = shown_state(t.state, running);
            h_flex()
                .gap_2()
                .items_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(Icon::new(kind_icon(t.kind)).size_3p5())
                .child(div().flex_1().min_w_0().truncate().child(t.summary.clone()))
                .child(match state {
                    ToolState::Done => Icon::new(IconName::Check).size_3().into_any_element(),
                    ToolState::Failed | ToolState::Denied => Icon::new(IconName::CircleX).size_3().into_any_element(),
                    ToolState::Interrupted => Icon::new(IconName::Pause).size_3().into_any_element(),
                    _ => kit::busy_spinner(None),
                })
        }))
        .when_some(answer.filter(|_| !running), |this, answer| {
            let short: String = answer.chars().take(600).collect();
            this.child(
                div()
                    .mt_1()
                    .pt_1p5()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_sm()
                    .text_color(theme.foreground.opacity(0.85))
                    .child(if answer.chars().count() > 600 { format!("{short}…") } else { short }),
            )
        })
        .into_any_element()
}

fn job_block(model: &Entity<Model>, job_id: &str, cx: &App) -> AnyElement {
    let m = model.read(cx);
    let Some(info) = m.core.harness.jobs().info(job_id) else {
        return div().px_3().py_2().child(note(::djg_l10n::t!("这个后台任务已经不在了"), cx)).into_any_element();
    };
    let running = info.status.is_running();
    let tone = match &info.status {
        s if s.is_running() => Tone::Info,
        djg_core::job::JobStatus::Completed { exit_code: Some(0) | None } => Tone::Good,
        djg_core::job::JobStatus::Killed => Tone::Quiet,
        _ => Tone::Bad,
    };
    let (model, id) = (model.clone(), job_id.to_string());
    h_flex()
        .px_3()
        .py_2()
        .gap_2()
        .items_center()
        .child(div().flex_1().min_w_0().truncate().text_sm().child(info.label.clone()))
        .child(tag(tone, info.status.label(), cx))
        .when(running, |this| {
            this.child(
                Button::new(SharedString::from(format!("kill-{job_id}")))
                    .xsmall()
                    .outline()
                    .label(::djg_l10n::t!("终止"))
                    .on_click(move |_, _, cx| {
                        let id = id.clone();
                        model.update(cx, |m, cx| {
                            m.core.harness.jobs().kill(&id);
                            cx.notify();
                        });
                    }),
            )
        })
        .into_any_element()
}

// ---- 提示与分隔 --------------------------------------------------------------------------------

fn notice_row(level: NoticeLevel, text: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let (tone, icon) = match level {
        NoticeLevel::Info => (Tone::Quiet, IconName::Info),
        NoticeLevel::Warn => (Tone::Warn, IconName::TriangleAlert),
        NoticeLevel::Error => (Tone::Bad, IconName::CircleAlert),
    };
    let (wash, ink, edge) = tone_colors(tone, theme.is_dark());
    h_flex()
        .w_full()
        .justify_center()
        .child(
            h_flex()
                .max_w(relative(0.92))
                .gap_2()
                .items_start()
                .px_3()
                .py_1p5()
                .rounded(px(10.))
                .border_1()
                .border_color(edge)
                .bg(wash)
                .text_color(ink)
                .text_xs()
                .line_height(relative(1.5))
                .child(div().mt(px(1.)).child(Icon::new(icon).size_3p5()))
                .child(div().min_w_0().child(text.to_string())),
        )
        .into_any_element()
}

fn compaction_row(
    model: &Entity<Model>,
    sid: &str,
    key: &str,
    summary: &str,
    tokens_before: u64,
    open: bool,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let (model, sid, key) = (model.clone(), sid.to_string(), key.to_string());
    let label = if tokens_before > 0 {
        ::djg_l10n::t!("已压缩较早的对话（约 {} tokens）", kit::tokens(tokens_before))
    } else {
        ::djg_l10n::t!("已压缩较早的对话").to_string()
    };
    let line = || div().flex_1().h(px(1.)).bg(theme.border);
    v_flex()
        .w_full()
        .gap_2()
        .child(
            h_flex()
                .id(SharedString::from(format!("compaction-{key}")))
                .w_full()
                .gap_3()
                .items_center()
                .cursor_pointer()
                .text_xs()
                .text_color(theme.muted_foreground)
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_open(&sid, &key, !open, cx)))
                .child(line())
                .child(
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(label)
                        .child(Icon::new(if open { IconName::ChevronUp } else { IconName::ChevronDown }).size_3()),
                )
                .child(line()),
        )
        .when(open, |this| {
            this.child(
                div()
                    .px_3()
                    .py_2()
                    .rounded(px(10.))
                    .bg(theme.muted.opacity(0.5))
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(summary.to_string()),
            )
        })
        .into_any_element()
}

fn sleep_row(
    model: &Entity<Model>,
    sid: &str,
    sleep: &SleepItem,
    active: bool,
    queued_count: usize,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let now_utc = chrono::Utc::now();
    let now_local = chrono::Local::now();

    if active {
        let remaining = (sleep.wake_at - now_utc).num_seconds().max(0) as u64;
        let elapsed = (now_utc - sleep.started_at).num_seconds().max(0) as u64;
        let progress =
            if sleep.total_secs > 0 { (elapsed as f32 / sleep.total_secs as f32).clamp(0.0, 1.0) } else { 1.0 };
        let countdown = djg_core::sleep::format_countdown(remaining);
        let target = djg_core::sleep::format_target_time(sleep.wake_at, now_local);
        let subtitle = if queued_count > 0 {
            ::djg_l10n::t!(
                "预计于 {target} 继续 · 后续 {n} 条消息将依次执行";
                target: target,
                n: queued_count
            )
        } else {
            ::djg_l10n::t!(
                "预计于 {target} 继续 · 可继续发送后续指令，倒计时结束后将依次执行";
                target: target
            )
        };
        let skip_btn = {
            let (model, sid) = (model.clone(), sid.to_string());
            Button::new(SharedString::from(format!("sleep-skip-{}", sleep.seq)))
                .xsmall()
                .outline()
                .icon(IconName::Play)
                .label(::djg_l10n::t!("立即继续"))
                .tooltip(::djg_l10n::t!("结束等待，立刻执行后续消息"))
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.skip_sleep(&sid, cx)))
        };
        let cancel_btn = {
            let (model, sid) = (model.clone(), sid.to_string());
            Button::new(SharedString::from(format!("sleep-cancel-{}", sleep.seq)))
                .xsmall()
                .ghost()
                .icon(IconName::X)
                .label(::djg_l10n::t!("取消"))
                .tooltip(::djg_l10n::t!("取消等待并暂停后续队列"))
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.stop_sleep(&sid, cx)))
        };

        return v_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2p5()
            .rounded(px(12.))
            .border_1()
            .border_color(theme.primary.opacity(0.35))
            .bg(theme.primary.opacity(if theme.is_dark() { 0.09 } else { 0.05 }))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(IconName::Timer).size_4().text_color(theme.primary))
                            .child(
                                div()
                                    .text_sm()
                                    .font_medium()
                                    .text_color(theme.foreground)
                                    .child(::djg_l10n::t!("倒计时等待中")),
                            )
                            .when(!sleep.raw.is_empty(), |row| {
                                row.child(
                                    div()
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(6.))
                                        .bg(theme.muted.opacity(0.7))
                                        .text_xs()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(theme.muted_foreground)
                                        .child(format!("/sleep {}", sleep.raw)),
                                )
                            }),
                    )
                    .child(h_flex().gap_1().items_center().child(skip_btn).child(cancel_btn)),
            )
            .child(
                h_flex()
                    .w_full()
                    .items_baseline()
                    .gap_3()
                    .flex_wrap()
                    .child(
                        div()
                            .text_2xl()
                            .font_semibold()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(theme.primary)
                            .child(countdown),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(subtitle)),
            )
            .child(
                div()
                    .w_full()
                    .h(px(4.))
                    .rounded_full()
                    .overflow_hidden()
                    .bg(theme.muted.opacity(0.7))
                    .child(div().h_full().w(relative(progress)).rounded_full().bg(theme.primary)),
            )
            .into_any_element();
    }

    // 已结束的等待：收成紧凑的水平状态条
    let elapsed = sleep.elapsed_secs.unwrap_or(0);
    let elapsed_str = kit::duration_ms(elapsed.saturating_mul(1_000));
    let total_str = kit::duration_ms(sleep.total_secs.saturating_mul(1_000));
    let (icon, icon_color, text) = match sleep.outcome {
        Some(SleepOutcome::Completed) => {
            let target = djg_core::sleep::format_target_time(sleep.wake_at, now_local);
            let (_, ink, _) = tone_colors(Tone::Good, theme.is_dark());
            (
                IconName::Check,
                ink,
                ::djg_l10n::t!("等待结束 · 已等待 {elapsed}（于 {target} 继续）"; elapsed: elapsed_str, target: target),
            )
        }
        Some(SleepOutcome::Skipped) => (
            IconName::Play,
            theme.muted_foreground,
            ::djg_l10n::t!("已提前继续 · 已等 {elapsed} / {total}"; elapsed: elapsed_str, total: total_str),
        ),
        Some(SleepOutcome::Cancelled) | None => (
            IconName::X,
            theme.muted_foreground,
            ::djg_l10n::t!("已取消等待 · 已等 {elapsed} / {total}"; elapsed: elapsed_str, total: total_str),
        ),
    };
    h_flex()
        .w_full()
        .px_3()
        .py_1p5()
        .gap_2()
        .items_center()
        .rounded(px(8.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.muted.opacity(if theme.is_dark() { 0.22 } else { 0.30 }))
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(Icon::new(icon).size_3p5().text_color(icon_color))
        .child(div().flex_1().min_w_0().truncate().child(text))
        .when(!sleep.raw.is_empty(), |row| {
            row.child(
                div()
                    .flex_shrink_0()
                    .font_family(theme.mono_font_family.clone())
                    .text_color(theme.muted_foreground.opacity(0.8))
                    .child(format!("/sleep {}", sleep.raw)),
            )
        })
        .into_any_element()
}

// ---- 文本整理 ---------------------------------------------------------------------------------

/// 去掉终端控制序列（颜色、光标），并把回车覆盖的进度行折成最后一版。
pub fn clean_terminal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for n in chars.by_ref() {
                        if ('@'..='~').contains(&n) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(n) = chars.next() {
                        if n == '\u{7}' || (n == '\u{1b}' && chars.peek() == Some(&'\\')) {
                            if n == '\u{1b}' {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                _ => {
                    chars.next();
                }
            }
        } else if c == '\r' {
            // 回车加换行就是普通换行；单独的回车是这一行被重写，丢掉已有的内容
            if chars.peek() != Some(&'\n') {
                let start = out.rfind('\n').map(|i| i + 1).unwrap_or(0);
                out.truncate(start);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// 只在展示副本里提前去掉卡片本来就不显示的中间行。落盘和送给模型的原文不变。
pub fn apply_event(transcript: &mut Transcript, event: &djg_core::SessionEvent) {
    transcript.apply_display_event(event);
    let djg_core::EventKind::ToolResult { call_id, .. } = &event.kind else { return };
    let Some(tool) = transcript.find_tool_mut(call_id) else { return };
    let text = match &mut tool.display {
        Some(ToolDisplay::Command { output, .. }) => output,
        Some(ToolDisplay::Text { text }) => text,
        None => {
            let Some(output) = &mut tool.output else { return };
            output
        }
        _ => return,
    };
    tool.omitted_lines = trim_output(text);
}

const LINE_LIMIT: usize = HEAD_LINES + TAIL_LINES + 20;

fn trim_output(text: &mut String) -> usize {
    if text.lines().nth(LINE_LIMIT).is_none() {
        return 0;
    }
    let clean = clean_terminal(text);
    let lines = clean.trim_end().lines();
    let count = lines.clone().count();
    if count <= LINE_LIMIT {
        return 0;
    }
    *text = lines.clone().take(HEAD_LINES).chain(lines.skip(count - TAIL_LINES)).collect::<Vec<_>>().join("\n");
    count - HEAD_LINES - TAIL_LINES
}

/// 实时输出还没整理过，与提前整理好的历史记录显示同样的头尾和省略提示。
fn squeeze(text: &str, omitted: usize) -> String {
    let clean;
    let text = if omitted == 0 {
        clean = clean_terminal(text);
        clean.trim_end()
    } else {
        text
    };
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() < HEAD_LINES + TAIL_LINES || (omitted == 0 && lines.len() <= LINE_LIMIT) {
        return lines.join("\n");
    }
    let skipped = lines.len() + omitted - HEAD_LINES - TAIL_LINES;
    let mut out = lines[..HEAD_LINES].join("\n");
    out.push_str(&::djg_l10n::t!("\n… 省略 {skipped} 行 …\n"; skipped: skipped));
    out.push_str(&lines[lines.len() - TAIL_LINES..].join("\n"));
    out
}

#[cfg(test)]
mod tests {
    use djg_core::transcript::{AssistantItem, Item, Transcript};
    use djg_core::{EventKind, FinishReason, NoticeLevel, Part, SessionEvent, ToolCall, ToolKind};

    use super::{
        DisplayRow, HEAD_LINES, LINE_LIMIT, TAIL_LINES, build_display_rows, composer_draft_from_parts, squeeze,
        trim_output,
    };

    #[test]
    fn composer_draft_recovers_files_with_body_and_round_trips() {
        let block_a = djg_core::format_attached_file_block(
            "a.txt",
            "text",
            "第一行\n第二行",
            Some(std::path::Path::new("/tmp/a.txt")),
        );
        let block_b = djg_core::format_attached_file_block("b.rs", "rs", "fn main() {}", None);
        let parts = vec![Part::text(format!("{block_a}\n\n{block_b}\n\n帮我总结"))];

        let (body, files, images) = composer_draft_from_parts(&parts);
        assert_eq!(body, "帮我总结");
        assert!(images.is_empty());
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].name, "a.txt");
        assert_eq!(files[0].kind, "text");
        assert_eq!(files[0].text, "第一行\n第二行");
        assert_eq!(files[0].source_path.as_deref(), Some(std::path::Path::new("/tmp/a.txt")));
        assert_eq!(files[1].name, "b.rs");
        assert_eq!(files[1].source_path, None);

        // 再发出去后再拆回来，内容保持一致
        let re_block_a = djg_core::format_attached_file_block(
            &files[0].name,
            &files[0].kind,
            &files[0].text,
            files[0].source_path.as_deref(),
        );
        let re_block_b = djg_core::format_attached_file_block(&files[1].name, &files[1].kind, &files[1].text, None);
        let re_parts = vec![Part::text(format!("{re_block_a}\n\n{re_block_b}\n\n{body}"))];
        let (body2, files2, _) = composer_draft_from_parts(&re_parts);
        assert_eq!(body2, body);
        assert_eq!(files2.len(), 2);
        assert_eq!(files2[0].text, files[0].text);
        assert_eq!(files2[0].source_path, files[0].source_path);
        assert_eq!(files2[1].text, files[1].text);
    }

    #[test]
    fn composer_draft_recovers_file_only_without_body() {
        let block =
            djg_core::format_attached_file_block("only.txt", "text", "", Some(std::path::Path::new("/tmp/only.txt")));
        let (body, files, images) = composer_draft_from_parts(&[Part::text(block)]);
        assert!(body.is_empty());
        assert!(images.is_empty());
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "only.txt");
        assert_eq!(files[0].text, "");
        assert_eq!(files[0].source_path.as_deref(), Some(std::path::Path::new("/tmp/only.txt")));
    }

    #[test]
    fn composer_draft_recovers_images_and_skips_bad_base64() {
        use base64::Engine as _;

        let png = b"\x89PNG\r\n\x1a\nfake-bytes".to_vec();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&png);
        let parts = vec![
            Part::text("看图"),
            Part::Image { media_type: "image/png".into(), data: b64, name: Some("p.png".into()) },
            Part::Image { media_type: "image/png".into(), data: "not valid base64!!".into(), name: None },
        ];
        let (body, files, images) = composer_draft_from_parts(&parts);
        assert_eq!(body, "看图");
        assert!(files.is_empty());
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");
        assert_eq!(images[0].bytes, png);
        assert_eq!(images[0].name.as_deref(), Some("p.png"));
    }

    #[test]
    fn composer_draft_round_trips_body_and_content_containing_closing_tag() {
        let content = "前置\n</file>\n后置";
        let body = "用户自己写的 </file> 段落\n\n以及第二段";
        let block = djg_core::format_attached_file_block(
            "close.md",
            "markdown",
            content,
            Some(std::path::Path::new("/tmp/close.md")),
        );
        let parts = vec![Part::text(format!("{block}\n\n{body}"))];

        let (got_body, files, _) = composer_draft_from_parts(&parts);
        assert_eq!(got_body, body);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].text, content);

        let re_block = djg_core::format_attached_file_block(
            &files[0].name,
            &files[0].kind,
            &files[0].text,
            files[0].source_path.as_deref(),
        );
        let (got_body2, files2, _) = composer_draft_from_parts(&[Part::text(format!("{re_block}\n\n{got_body}"))]);
        assert_eq!(got_body2, body);
        assert_eq!(files2[0].text, content);
    }

    fn event(seq: u64, kind: EventKind) -> SessionEvent {
        SessionEvent { seq, ts: chrono::Utc::now(), run_id: None, kind }
    }

    fn user_item(seq: u64, text: &str) -> Item {
        Item::User { seq, parts: vec![Part::Text { text: text.to_string() }], injected: false, model: None }
    }

    fn assistant_item(seq: u64, text: &str, streaming: bool, finish: Option<FinishReason>) -> Item {
        Item::Assistant(AssistantItem {
            seq,
            text: text.to_string(),
            reasoning: String::new(),
            streaming,
            finish,
            ..Default::default()
        })
    }

    fn tool_item(seq: u64, call_id: &str) -> Item {
        let t = Transcript::from_events(&[event(
            seq,
            EventKind::ToolCall {
                call_id: call_id.to_string(),
                name: "read_file".to_string(),
                arguments: serde_json::json!({}),
                tool_kind: ToolKind::Read,
                summary: "read_file a.rs".to_string(),
            },
        )]);
        t.items.into_iter().next().expect("tool item")
    }

    #[test]
    fn 历史与实时输出的头尾和省略提示一致() {
        for count in [0, 1, LINE_LIMIT, LINE_LIMIT + 1, 3200] {
            let mut output = (0..count).map(|n| format!("\x1b[32m{n}\x1b[0m\rline {n}\r\n")).collect::<String>();
            let expected = squeeze(&output, 0);
            let omitted = trim_output(&mut output);
            assert_eq!(squeeze(&output, omitted), expected);
            if count > LINE_LIMIT {
                assert_eq!(output.lines().count(), HEAD_LINES + TAIL_LINES);
                assert_eq!(omitted, count - HEAD_LINES - TAIL_LINES);
            }
        }
    }

    #[test]
    fn 给出最后回复后自动折叠前面的中间过程() {
        let items = vec![
            user_item(1, "帮我看看代码"),
            Item::Notice { seq: 2, level: NoticeLevel::Info, text: "已切换模型".to_string() },
            assistant_item(3, "先读一下文件", false, Some(FinishReason::ToolCalls)),
            tool_item(4, "c1"),
            tool_item(5, "c2"),
            assistant_item(6, "已经看完了，结论如下", false, Some(FinishReason::Stop)),
        ];

        // 默认折叠：路由提示保留在外面，中间步骤（2..5）折叠为一行
        let collapsed = build_display_rows(&items, false, |_| None);
        assert_eq!(
            collapsed,
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Item { ix: 1, in_process: false },
                DisplayRow::Process { key: "p6".to_string(), range: 2..5, expanded: false },
                DisplayRow::Item { ix: 5, in_process: false },
            ]
        );

        // 手动展开后，折叠条下方按顺序显示所有中间步骤
        let expanded = build_display_rows(&items, false, |k| (k == "p6").then_some(true));
        assert_eq!(
            expanded,
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Item { ix: 1, in_process: false },
                DisplayRow::Process { key: "p6".to_string(), range: 2..5, expanded: true },
                DisplayRow::Item { ix: 2, in_process: true },
                DisplayRow::Item { ix: 3, in_process: true },
                DisplayRow::Item { ix: 4, in_process: true },
                DisplayRow::Item { ix: 5, in_process: false },
            ]
        );
    }

    #[test]
    fn 一轮里有多段回复时只保留最后一段且执行中不提前折叠() {
        let items = vec![
            user_item(1, "帮我重构并验证"),
            assistant_item(2, "先做第一步", false, Some(FinishReason::Stop)),
            tool_item(3, "c1"),
            assistant_item(4, "第一步完成，再跑测试", false, Some(FinishReason::Stop)),
            tool_item(5, "c2"),
            assistant_item(6, "全部完成，测试通过", false, Some(FinishReason::Stop)),
            Item::Notice { seq: 7, level: NoticeLevel::Info, text: "已自动压缩".to_string() },
        ];

        // 正在执行中：当前轮先不折叠
        let running = build_display_rows(&items, true, |_| None);
        assert_eq!(running.len(), items.len());
        assert!(running.iter().all(|row| matches!(row, DisplayRow::Item { in_process: false, .. })));

        // 执行完成后：把最后回复之前的所有中间回复与工具调用统一折成一行
        let finished = build_display_rows(&items, false, |_| None);
        assert_eq!(
            finished,
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Process { key: "p6".to_string(), range: 1..5, expanded: false },
                DisplayRow::Item { ix: 5, in_process: false },
                DisplayRow::Item { ix: 6, in_process: false },
            ]
        );

        // 下一轮仍在执行中时，上一轮依然保持折叠，当前轮保持展开
        let mut next_turn = items;
        next_turn.push(user_item(8, "继续"));
        next_turn.push(tool_item(9, "c3"));
        next_turn.push(assistant_item(10, "中间说明", false, Some(FinishReason::Stop)));
        let busy_next = build_display_rows(&next_turn, true, |_| None);
        assert_eq!(
            busy_next,
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Process { key: "p6".to_string(), range: 1..5, expanded: false },
                DisplayRow::Item { ix: 5, in_process: false },
                DisplayRow::Item { ix: 6, in_process: false },
                DisplayRow::Item { ix: 7, in_process: false },
                DisplayRow::Item { ix: 8, in_process: false },
                DisplayRow::Item { ix: 9, in_process: false },
            ]
        );
    }

    #[test]
    fn 无中间过程或仍在流式输出时不折叠() {
        // 纯问答：不产生折叠条
        let simple = vec![user_item(1, "你好"), assistant_item(2, "你好！", false, Some(FinishReason::Stop))];
        assert_eq!(
            build_display_rows(&simple, false, |_| None),
            vec![DisplayRow::Item { ix: 0, in_process: false }, DisplayRow::Item { ix: 1, in_process: false },]
        );

        // 正在流式输出最终回复：先不折叠
        let streaming =
            vec![user_item(1, "改一下代码"), tool_item(2, "c1"), assistant_item(0, "正在总结…", true, None)];
        assert_eq!(
            build_display_rows(&streaming, true, |_| None),
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Item { ix: 1, in_process: false },
                DisplayRow::Item { ix: 2, in_process: false },
            ]
        );

        // 中断/出错：保留过程展开方便排查
        let interrupted = vec![
            user_item(1, "跑一下测试"),
            tool_item(2, "c1"),
            assistant_item(3, "部分输出", false, Some(FinishReason::Interrupted)),
        ];
        assert_eq!(
            build_display_rows(&interrupted, false, |_| None),
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Item { ix: 1, in_process: false },
                DisplayRow::Item { ix: 2, in_process: false },
            ]
        );
    }

    #[test]
    fn 多轮对话各自独立折叠且互不影响() {
        let mut t = Transcript::default();
        t.apply_event(&event(
            1,
            EventKind::UserMessage {
                parts: vec![Part::Text { text: "第一轮".into() }],
                injected: false,
                queued_id: None,
                model: None,
            },
        ));
        t.apply_event(&event(
            2,
            EventKind::AssistantMessage {
                text: String::new(),
                reasoning: None,
                tool_calls: vec![ToolCall { id: "c1".into(), name: "read".into(), arguments: serde_json::json!({}) }],
                usage: None,
                finish: FinishReason::ToolCalls,
                model: None,
                timing: None,
                provider_data: None,
            },
        ));
        t.apply_event(&event(
            3,
            EventKind::AssistantMessage {
                text: "第一轮答复".into(),
                reasoning: None,
                tool_calls: vec![],
                usage: None,
                finish: FinishReason::Stop,
                model: None,
                timing: None,
                provider_data: None,
            },
        ));
        t.apply_event(&event(
            4,
            EventKind::UserMessage {
                parts: vec![Part::Text { text: "第二轮".into() }],
                injected: false,
                queued_id: None,
                model: None,
            },
        ));
        t.apply_event(&event(
            5,
            EventKind::AssistantMessage {
                text: "我再查一下".into(),
                reasoning: None,
                tool_calls: vec![ToolCall { id: "c2".into(), name: "grep".into(), arguments: serde_json::json!({}) }],
                usage: None,
                finish: FinishReason::ToolCalls,
                model: None,
                timing: None,
                provider_data: None,
            },
        ));
        t.apply_event(&event(
            6,
            EventKind::AssistantMessage {
                text: "第二轮答复".into(),
                reasoning: None,
                tool_calls: vec![],
                usage: None,
                finish: FinishReason::Stop,
                model: None,
                timing: None,
                provider_data: None,
            },
        ));

        // 只展开第一轮，第二轮保持默认折叠
        let rows = build_display_rows(&t.items, false, |k| (k == "p3").then_some(true));
        assert_eq!(
            rows,
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Process { key: "p3".to_string(), range: 1..2, expanded: true },
                DisplayRow::Item { ix: 1, in_process: true },
                DisplayRow::Item { ix: 2, in_process: false },
                DisplayRow::Item { ix: 3, in_process: false },
                DisplayRow::Process { key: "p6".to_string(), range: 4..6, expanded: false },
                DisplayRow::Item { ix: 6, in_process: false },
            ]
        );
    }

    #[test]
    fn 进度写入工具默认不在对话列表展示() {
        let todo_ok = {
            let mut t = Transcript::default();
            t.apply_event(&event(
                2,
                EventKind::ToolCall {
                    call_id: "todo1".to_string(),
                    name: "todo_write".to_string(),
                    arguments: serde_json::json!({}),
                    tool_kind: ToolKind::Think,
                    summary: "更新待办清单".to_string(),
                },
            ));
            t.items.into_iter().next().expect("todo tool")
        };
        let todo_failed = {
            let mut t = Transcript::default();
            t.apply_event(&event(
                4,
                EventKind::ToolResult {
                    call_id: "todo2".to_string(),
                    name: "todo_write".to_string(),
                    content: "bad args".to_string(),
                    is_error: true,
                    display: None,
                    duration_ms: 1,
                    images: vec![],
                    status: None,
                },
            ));
            t.items.into_iter().next().expect("failed todo tool")
        };
        let items = vec![
            user_item(1, "做任务"),
            todo_ok,
            tool_item(3, "c1"),
            todo_failed,
            assistant_item(5, "已完成", false, Some(FinishReason::Stop)),
        ];

        let collapsed = build_display_rows(&items, false, |_| None);
        assert_eq!(
            collapsed,
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Process { key: "p5".to_string(), range: 2..4, expanded: false },
                DisplayRow::Item { ix: 4, in_process: false },
            ]
        );

        let expanded = build_display_rows(&items, false, |k| (k == "p5").then_some(true));
        assert_eq!(
            expanded,
            vec![
                DisplayRow::Item { ix: 0, in_process: false },
                DisplayRow::Process { key: "p5".to_string(), range: 2..4, expanded: true },
                DisplayRow::Item { ix: 2, in_process: true },
                DisplayRow::Item { ix: 3, in_process: true },
                DisplayRow::Item { ix: 4, in_process: false },
            ]
        );
    }
}
