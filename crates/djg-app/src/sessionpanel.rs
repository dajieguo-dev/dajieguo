//! 浮窗里的「会话信息」页：会话的名字与文件夹、上下文用量、待办、后台任务、子任务与详情。

use std::rc::Rc;

use djg_core::job::{JobKind, JobStatus};
use djg_core::transcript::Item;
use djg_core::{TodoStatus, ToolDisplay};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::scroll::ScrollableElement as _;

use crate::kit::{self, hint, mono, note, section, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::sidebar::rename_dialog;
use crate::theme::{Tone, tone_solid};

type CloseHandler = Rc<dyn Fn(&mut Window, &mut App)>;

pub struct SessionPanel {
    model: Entity<Model>,
    on_close: Option<CloseHandler>,
    _observe: Subscription,
}

impl SessionPanel {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        Self { model, on_close: None, _observe: observe }
    }

    /// 浮窗模式下在标题右侧显示关闭按钮。
    pub fn with_close(mut self, f: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(f));
        self
    }
}

/// 一行「名字 — 值」。
fn row(name: &'static str, value: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .gap_3()
        .py_1()
        .items_start()
        .justify_between()
        .child(div().flex_shrink_0().text_sm().text_color(cx.theme().muted_foreground).child(name))
        .child(div().min_w_0().text_sm().text_right().truncate().child(value))
}

impl Render for SessionPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let m = self.model.read(cx);
        let frame = v_flex().size_full();

        let Some(view) = m.current() else {
            return frame
                .p_4()
                .child(hint(::djg_l10n::t!("开始一个对话后，这里会显示上下文用量、待办和后台任务。"), cx))
                .into_any_element();
        };
        let meta = &view.meta;
        let transcript = &view.transcript;
        let model = self.model.clone();

        let is_work = m.is_work_mode();
        let open_monitor = {
            let model = self.model.clone();
            Button::new("session-open-monitor")
                .small()
                .outline()
                .icon(IconName::Activity)
                .label(::djg_l10n::t!("运行监控"))
                .on_click(move |_, _, cx| {
                    model.update(cx, |m, cx| m.open_harness_monitor(None, cx));
                })
        };

        let health_tools = {
            let id_health = meta.id.clone();
            let id_details = meta.id.clone();
            let m_health = self.model.clone();
            let m_details = self.model.clone();
            h_flex()
                .gap_2()
                .child(
                    Button::new("session-health-check")
                        .small()
                        .outline()
                        .icon(IconName::HeartPulse)
                        .label(::djg_l10n::t!("健康检查"))
                        .on_click(move |_, window, cx| {
                            crate::session_health::open(
                                m_health.clone(),
                                id_health.clone(),
                                crate::session_health::HealthTab::Health,
                                window,
                                cx,
                            );
                        }),
                )
                .child(
                    Button::new("session-details-open")
                        .small()
                        .outline()
                        .icon(IconName::ClipboardList)
                        .label(::djg_l10n::t!("会话详情"))
                        .on_click(move |_, window, cx| {
                            crate::session_health::open(
                                m_details.clone(),
                                id_details.clone(),
                                crate::session_health::HealthTab::Details,
                                window,
                                cx,
                            );
                        }),
                )
        };

        let review_turn = if is_work {
            let model = self.model.clone();
            Button::new("session-deliverables")
                .small()
                .outline()
                .icon(IconName::FileCheck)
                .label(::djg_l10n::t!("查看本次文件"))
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.open_page(crate::tabs::TabKind::Deliverables, cx)))
        } else {
            let (model, id) = (self.model.clone(), meta.id.clone());
            Button::new("session-review-turn")
                .small()
                .outline()
                .label(::djg_l10n::t!("审查本轮的文件修改…"))
                .on_click(move |_, window, cx| crate::review_dialog::open(model.clone(), id.clone(), window, cx))
        };

        // ---- 上下文 ----
        let window_size = m.context_window(meta);
        let used = transcript.context_tokens;
        let ratio = used.map(|u| (u as f32 / window_size.max(1) as f32).clamp(0., 1.)).unwrap_or(0.);
        let threshold = m.core.config.get().agent.compaction_threshold;
        let bar_tone = if ratio >= threshold {
            Tone::Bad
        } else if ratio >= threshold * 0.8 {
            Tone::Warn
        } else {
            Tone::Info
        };
        let compact = {
            let (model, id) = (self.model.clone(), meta.id.clone());
            Button::new("session-compact")
                .xsmall()
                .outline()
                .label(::djg_l10n::t!("压缩"))
                .tooltip(::djg_l10n::t!("把较早的对话浓缩成摘要，腾出上下文"))
                .disabled(m.is_busy(&meta.id))
                .on_click(move |_, window, cx| {
                    if let Err(e) = model.update(cx, |m, cx| m.compact(&id, cx)) {
                        kit::warn(window, cx, e);
                    }
                })
        };
        let context = v_flex()
            .gap_2()
            .child(section(::djg_l10n::t!("上下文"), "", compact, cx))
            .child(
                div().w_full().h(px(6.)).rounded_full().bg(theme.muted).child(
                    div()
                        .h_full()
                        .w(relative(ratio.max(if used.is_some() { 0.01 } else { 0. })))
                        .rounded_full()
                        .bg(tone_solid(bar_tone, dark)),
                ),
            )
            .child(
                h_flex()
                    .justify_between()
                    .text_sm()
                    .child(match used {
                        Some(u) => format!("{} / {}", kit::tokens(u), kit::tokens(window_size)),
                        None => format!("— / {}", kit::tokens(window_size)),
                    })
                    .child(div().text_color(theme.muted_foreground).child(match used {
                        Some(_) => format!("{:.0}%", ratio * 100.),
                        None => ::djg_l10n::t!("尚未调用").to_string(),
                    })),
            )
            .child(note(
                ::djg_l10n::t!("超过 {p0}% 时自动压缩较早的对话"; p0: format!("{0:.0}", threshold * 100.)),
                cx,
            ));

        // ---- 用量 ----
        let usage = meta.usage;
        let cache_hit = transcript.last_cache_hit;
        let usage_block = v_flex()
            .gap_0p5()
            .child(section(::djg_l10n::t!("本会话用量"), "", div(), cx))
            .child(row(::djg_l10n::t!("输入"), kit::tokens(usage.input_tokens), cx))
            .child(row(::djg_l10n::t!("输出"), kit::tokens(usage.output_tokens), cx))
            .child(row(::djg_l10n::t!("缓存命中"), kit::tokens(usage.cache_read_tokens), cx))
            .when(usage.reasoning_tokens > 0, |this| {
                this.child(row(::djg_l10n::t!("思考"), kit::tokens(usage.reasoning_tokens), cx))
            })
            .when_some(cache_hit, |this, hit| {
                this.child(row(::djg_l10n::t!("最近一次缓存命中率"), format!("{:.0}%", hit * 100.), cx))
            });

        // ---- 待办 ----
        let todos = (!transcript.todos.is_empty()).then(|| {
            let done = transcript.todos.iter().filter(|t| t.status == TodoStatus::Completed).count();
            v_flex()
                .gap_1p5()
                .child(section(
                    ::djg_l10n::t!("待办"),
                    ::djg_l10n::t!("{done}/{} 已完成", transcript.todos.len(); done: done),
                    div(),
                    cx,
                ))
                .children(transcript.todos.iter().map(|item| {
                    let (icon, color) = match item.status {
                        TodoStatus::Completed => (IconName::CircleCheck, tone_solid(Tone::Good, dark)),
                        TodoStatus::InProgress => (IconName::CircleDot, theme.primary),
                        TodoStatus::Pending => (IconName::Circle, theme.muted_foreground),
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
                                .child(item.content.clone()),
                        )
                }))
        });

        // ---- 后台任务 ----
        let jobs = m.core.harness.jobs_of(&meta.id);
        let jobs_block = (!jobs.is_empty()).then(|| {
            v_flex()
                .gap_2()
                .child(section(::djg_l10n::t!("后台任务"), ::djg_l10n::t!("{} 个", jobs.len()), div(), cx))
                .children(jobs.iter().map(|job| {
                    let tone = match &job.status {
                        JobStatus::Running => Tone::Info,
                        JobStatus::Completed { exit_code: Some(0) | None } => Tone::Good,
                        JobStatus::Killed => Tone::Quiet,
                        _ => Tone::Bad,
                    };
                    let running = job.status.is_running();
                    let id = job.id.clone();
                    let model = model.clone();
                    v_flex()
                        .gap_1()
                        .p_2p5()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Icon::new(if job.kind == JobKind::Subagent {
                                        IconName::Bot
                                    } else {
                                        IconName::SquareTerminal
                                    })
                                    .size_3p5()
                                    .text_color(theme.muted_foreground),
                                )
                                .child(div().flex_1().min_w_0().truncate().text_sm().child(job.label.clone()))
                                .child(tag(tone, job.status.label(), cx)),
                        )
                        .when(running, |this| {
                            this.child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(note(::djg_l10n::t!("编号 {}", job.id), cx))
                                    .child(
                                        Button::new(SharedString::from(format!("job-kill-{}", job.id)))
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
                                    ),
                            )
                        })
                }))
        });

        // ---- 子任务 ----
        let subs: Vec<(String, String)> = transcript
            .items
            .iter()
            .filter_map(|i| match i {
                Item::Tool(t) => match &t.display {
                    Some(ToolDisplay::Subagent { session_id, title }) => Some((session_id.clone(), title.clone())),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let subs_block = (!subs.is_empty()).then(|| {
            v_flex()
                .gap_1p5()
                .child(section(::djg_l10n::t!("子任务"), ::djg_l10n::t!("{} 个", subs.len()), div(), cx))
                .children(subs.iter().map(|(sid, title)| {
                    let running = m.status(sid).is_busy();
                    let sub_model_tag = m
                        .view(sid)
                        .and_then(|v| {
                            let child_model = v.meta.model.as_ref()?;
                            (meta.model.as_ref() != Some(child_model)).then_some(child_model)
                        })
                        .map(|model_ref| {
                            let short = m
                                .provider(&model_ref.provider)
                                .and_then(|p| p.model(&model_ref.model))
                                .map_or(model_ref.model.as_str(), |info| info.display_name())
                                .to_string();
                            tag(Tone::Quiet, short, cx)
                        });
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(div().flex_1().min_w_0().truncate().text_sm().child(title.clone()))
                        .children(sub_model_tag)
                        .child(if running {
                            tag(Tone::Info, ::djg_l10n::t!("运行中"), cx)
                        } else {
                            tag(Tone::Good, ::djg_l10n::t!("已结束"), cx)
                        })
                }))
        });

        // ---- 名字与文件夹（顶上） ----
        let session_id = meta.id.clone();
        let workspace = meta.workspace.clone();
        let global = m.is_global(&workspace);
        let header = v_flex()
            .flex_shrink_0()
            .gap_1()
            .px_4()
            .pt_4()
            .pb_3()
            .border_b_1()
            .border_color(theme.sidebar_border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child({
                        let (model, id, title) = (self.model.clone(), meta.id.clone(), meta.title.clone());
                        div()
                            .id("session-title")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_base()
                            .font_semibold()
                            .cursor_pointer()
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(::djg_l10n::t!("点击重命名"))
                                    .build(window, cx)
                            })
                            .on_click({
                                let title = title.clone();
                                move |_, window, cx| rename_dialog(model.clone(), id.clone(), title.clone(), window, cx)
                            })
                            .child(title)
                    })
                    .when_some(self.on_close.clone(), |row, on_close| {
                        row.child(
                            Button::new("session-info-close")
                                .ghost()
                                .xsmall()
                                .icon(IconName::X)
                                .tooltip(::djg_l10n::t!("关闭"))
                                .on_click(move |_, window, cx| on_close(window, cx)),
                        )
                    }),
            )
            .child({
                let ws = workspace.clone();
                let full = workspace.display().to_string();
                h_flex()
                    .id("session-folder")
                    .gap_1()
                    .items_center()
                    .min_w_0()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.primary))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(kit::reveal_hint(&full)).build(window, cx)
                    })
                    .on_click(move |_, _, cx| cx.reveal_path(&ws))
                    .child(
                        Icon::new(if global { IconName::Globe } else { IconName::Folder }).size_3p5().flex_shrink_0(),
                    )
                    .child(div().min_w_0().truncate().child(if global {
                        ::djg_l10n::t!("{} · {}", crate::model::global_label(), kit::tilde(&workspace))
                    } else {
                        kit::tilde(&workspace)
                    }))
            });

        // ---- 详情 ----
        let info = v_flex()
            .gap_0p5()
            .child(section(::djg_l10n::t!("详情"), "", div(), cx))
            .child(row(
                ::djg_l10n::t!("模型"),
                meta.model.as_ref().map(|r| r.model.clone()).unwrap_or_else(|| ::djg_l10n::t!("未选择").to_string()),
                cx,
            ))
            .child(row(::djg_l10n::t!("权限"), meta.permission_mode.label(), cx))
            .when(!is_work, |col| col.child(row(::djg_l10n::t!("沙箱"), meta.sandbox_mode.label(), cx)))
            .child(row(::djg_l10n::t!("思考"), meta.reasoning_effort.short_label(), cx))
            .child(row(
                ::djg_l10n::t!("创建于"),
                meta.created_at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string(),
                cx,
            ))
            .child(row(
                ::djg_l10n::t!("会话 ID"),
                div()
                    .id("session-id")
                    .cursor_pointer()
                    .hover(|style| style.text_color(theme.primary))
                    .tooltip(|window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(::djg_l10n::t!("点击复制")).build(window, cx)
                    })
                    .on_click({
                        let id = session_id.clone();
                        move |_, window, cx| kit::copy(window, cx, &id, ::djg_l10n::t!("会话 ID"))
                    })
                    .child(mono(session_id.chars().take(12).collect::<String>(), cx).text_xs()),
                cx,
            ));

        frame
            .child(header)
            .child(
                div().id("session-scroll").flex_1().min_h_0().overflow_y_scrollbar().child(
                    v_flex()
                        .p_4()
                        .gap_5()
                        .child(context)
                        .child(usage_block)
                        .child(review_turn)
                        .child(open_monitor)
                        .child(health_tools)
                        .children(todos)
                        .children(jobs_block)
                        .children(subs_block)
                        .child(info),
                ),
            )
            .into_any_element()
    }
}
