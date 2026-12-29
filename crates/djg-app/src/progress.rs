//! 执行进度：在底部对话框上方展示 Agent 通过 `todo_write` 维护的待办与完成进度。
//!
//! `strip`：输入框上方的精简进度条，一眼看到当前进行中的步骤与完成度，点击可展开/收起完整清单。

use djg_core::{TodoItem, TodoStatus};

use crate::model::Model;
use crate::prelude::*;
use crate::theme::{Tone, tone_solid};

fn todo_counts(todos: &[TodoItem]) -> (usize, usize) {
    let done = todos.iter().filter(|t| t.status == TodoStatus::Completed).count();
    (done, todos.len())
}

fn current_label(todos: &[TodoItem]) -> String {
    if let Some(active) = todos.iter().find(|t| t.status == TodoStatus::InProgress) {
        return active.active_form.as_deref().filter(|s| !s.trim().is_empty()).unwrap_or(&active.content).to_string();
    }
    if let Some(pending) = todos.iter().find(|t| t.status == TodoStatus::Pending) {
        return pending.content.clone();
    }
    ::djg_l10n::t!("全部进度已完成").to_string()
}

fn todo_list(todos: &[TodoItem], cx: &App) -> Div {
    let theme = cx.theme();
    let dark = theme.is_dark();
    v_flex().gap_1p5().children(todos.iter().map(|item| {
        let (icon, color) = match item.status {
            TodoStatus::Completed => (IconName::CircleCheck, tone_solid(Tone::Good, dark)),
            TodoStatus::InProgress => (IconName::CircleDot, theme.primary),
            TodoStatus::Pending => (IconName::Circle, theme.muted_foreground),
        };
        let text = match (&item.status, &item.active_form) {
            (TodoStatus::InProgress, Some(active)) if !active.trim().is_empty() => active.clone(),
            _ => item.content.clone(),
        };
        h_flex()
            .gap_2()
            .items_start()
            .child(div().mt(px(2.)).flex_shrink_0().child(Icon::new(icon).size_3p5().text_color(color)))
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
}

/// 输入框上方的实时进度条：展示当前维护的进度摘要，点击可展开/收起完整清单。
pub fn strip(model: &Entity<Model>, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    let todos = model.read(cx).current().map(|v| v.transcript.todos.clone())?;
    if todos.is_empty() {
        return None;
    }
    let expanded = window.use_keyed_state("composer-progress-expanded", cx, |_, _| false);
    let is_expanded = *expanded.read(cx);
    let (done, total) = todo_counts(&todos);
    let ratio = if total == 0 { 0. } else { (done as f32 / total as f32).clamp(0., 1.) };
    let all_done = done == total;
    let theme = cx.theme();
    let dark = theme.is_dark();
    let accent = if all_done { tone_solid(Tone::Good, dark) } else { theme.primary };
    let label = current_label(&todos);

    Some(
        v_flex()
            .w_full()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(if dark { 0.20 } else { 0.28 }))
            .rounded_t(px(15.))
            .child(
                h_flex()
                    .id("composer-progress-strip")
                    .w_full()
                    .px_3()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.muted.opacity(0.45)))
                    .on_click(move |_, _, cx| {
                        expanded.update(cx, |open, cx| {
                            *open = !*open;
                            cx.notify();
                        });
                    })
                    .child(
                        Icon::new(if all_done { IconName::CircleCheck } else { IconName::ListTodo })
                            .size_3p5()
                            .text_color(accent),
                    )
                    .child(div().flex_1().min_w_0().truncate().text_xs().text_color(theme.foreground).child(label))
                    .child(
                        div()
                            .w(px(56.))
                            .h(px(4.))
                            .rounded_full()
                            .overflow_hidden()
                            .bg(theme.border)
                            .child(div().h_full().w(relative(ratio)).rounded_full().bg(accent)),
                    )
                    .child(div().text_xs().text_color(theme.muted_foreground).child(format!("{done}/{total}")))
                    .child(
                        Icon::new(if is_expanded { IconName::ChevronUp } else { IconName::ChevronDown })
                            .size_3p5()
                            .text_color(theme.muted_foreground),
                    ),
            )
            .when(is_expanded, |this| {
                this.child(
                    div()
                        .w_full()
                        .px_3()
                        .pt_1()
                        .pb_2p5()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.6))
                        .child(todo_list(&todos, cx)),
                )
            })
            .into_any_element(),
    )
}
