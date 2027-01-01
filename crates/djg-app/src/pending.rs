//! 等你处理的事：工具调用的审批、模型向你提的问题。固定在输入框上方，处理完才继续。

use djg_core::{AllowScope, ApprovalRequest, PendingInteraction, QuestionRequest, Risk};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;

use crate::kit::{self, mono, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::rows::COLUMN;
use crate::theme::{Tone, tone_colors};

/// 输入框上方的面板：当前会话最早的一项待处理事项。
pub struct PendingPanel {
    model: Entity<Model>,
    root: Option<String>,
    approval: Option<(String, Entity<ApprovalCard>)>,
    question: Option<(String, Entity<QuestionCard>)>,
    _observe: Subscription,
}

impl PendingPanel {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        Self { model, root: None, approval: None, question: None, _observe: observe }
    }

    pub fn set_root(&mut self, root: String) {
        self.root = Some(root);
    }
}

impl PendingPanel {
    /// 「项目 · 会话 · 来自子任务「…」」：让人不进会话也知道是谁在问。
    fn origin_line(&self, pending: &PendingInteraction, cx: &App) -> AnyElement {
        let (session_id, root_id) = match pending {
            PendingInteraction::Approval(a) => (&a.session_id, &a.root_session_id),
            PendingInteraction::Question(q) => (&q.session_id, &q.root_session_id),
        };
        let m = self.model.read(cx);
        let root = m.core.harness.cached_meta(root_id);
        let mut parts: Vec<String> = Vec::new();
        if let Some(meta) = &root {
            parts.push(kit::dir_name(&meta.workspace));
            parts.push(if meta.title.is_empty() { ::djg_l10n::t!("新对话").to_owned() } else { meta.title.clone() });
        }
        if session_id != root_id
            && let Some(child) = m.core.harness.cached_meta(session_id)
        {
            parts.push(::djg_l10n::t!("来自子任务「{name}」"; name: child.title));
        }
        div().px_2().child(note(parts.join(" · "), cx)).into_any_element()
    }
}

impl Render for PendingPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (first, next_preview, total) = {
            let m = self.model.read(cx);
            match self.root.as_deref().or_else(|| m.selected()) {
                Some(sid) => {
                    let list = m.pending_for(sid);
                    let next = list.get(1).map(|p| match p {
                        PendingInteraction::Approval(r) => r.summary.clone(),
                        PendingInteraction::Question(q) => q.preview.clone().unwrap_or_default(),
                    });
                    (list.first().map(|p| (*p).clone()), next, list.len())
                }
                None => (None, None, 0),
            }
        };
        // 在任务中心里看不到它属于哪个项目、哪个会话，所以补一行出处；在对话里不需要。
        let origin = self.root.as_ref().and(first.as_ref()).map(|p| self.origin_line(p, cx));
        let card: Option<AnyElement> = match first {
            Some(PendingInteraction::Approval(req)) => {
                if self.approval.as_ref().is_none_or(|(id, _)| *id != req.id) {
                    let model = self.model.clone();
                    let id = req.id.clone();
                    self.approval = Some((id, cx.new(|cx| ApprovalCard::new(model, req, window, cx))));
                }
                self.approval.as_ref().map(|(_, c)| c.clone().into_any_element())
            }
            Some(PendingInteraction::Question(req)) => {
                if self.question.as_ref().is_none_or(|(id, _)| *id != req.id) {
                    let model = self.model.clone();
                    let id = req.id.clone();
                    self.question = Some((id, cx.new(|cx| QuestionCard::new(model, req, window, cx))));
                }
                self.question.as_ref().map(|(_, c)| c.clone().into_any_element())
            }
            None => {
                self.approval = None;
                self.question = None;
                None
            }
        };
        div().w_full().max_w(px(COLUMN)).when_some(card, |this, card| {
            this.child(v_flex().gap_1p5().children(origin).child(card).when(total > 1, |this| {
                let text = match next_preview.filter(|s| !s.is_empty()) {
                    Some(next) => ::djg_l10n::t!("还有 {} 项在排队 · 下一项：{next}", total - 1; next: next),
                    None => ::djg_l10n::t!("还有 {} 项在排队", total - 1),
                };
                this.child(div().px_2().child(note(text, cx)))
            }))
        })
    }
}

/// 待处理卡片的外框：左边一道色条表示轻重。
fn frame(tone: Tone, cx: &App) -> Div {
    let theme = cx.theme();
    let (_, ink, edge) = tone_colors(tone, theme.is_dark());
    v_flex()
        .w_full()
        .gap_2p5()
        .p_3p5()
        .rounded(px(14.))
        .border_1()
        .border_color(edge)
        .relative()
        .overflow_hidden()
        .bg(theme.background)
        .when(!theme.is_dark(), |this| this.shadow_sm())
        .child(div().absolute().top_0().bottom_0().left_0().w(px(4.)).bg(ink))
}

// ---- 审批 -------------------------------------------------------------------------------------

struct ApprovalCard {
    model: Entity<Model>,
    req: ApprovalRequest,
    feedback: Entity<InputState>,
    focus: gpui::FocusHandle,
    denying: bool,
    _sub: Subscription,
}

impl ApprovalCard {
    fn new(model: Entity<Model>, req: ApprovalRequest, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let feedback = cx.new(|cx| {
            InputState::new(window, cx).placeholder(::djg_l10n::t!("告诉模型为什么不行，或者让它换个做法（可留空）"))
        });
        let sub = cx.subscribe_in(&feedback, window, |this, _, event: &InputEvent, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.deny(cx);
            }
        });
        Self { model, req, feedback, focus: cx.focus_handle(), denying: false, _sub: sub }
    }

    fn allow(&self, scope: AllowScope, cx: &mut Context<Self>) {
        let id = self.req.id.clone();
        self.model.update(cx, |m, cx| m.allow(&id, scope, cx));
    }

    fn deny(&self, cx: &mut Context<Self>) {
        let id = self.req.id.clone();
        let text = self.feedback.read(cx).value().trim().to_string();
        let feedback = (!text.is_empty()).then_some(text);
        self.model.update(cx, |m, cx| m.deny(&id, feedback, cx));
    }
}

fn approval_scopes(req: &ApprovalRequest) -> (bool, bool) {
    let high = req.risk == Risk::High;
    let labeled = req.scope_label.is_some();
    (labeled && (!high || req.tool_kind == djg_core::ToolKind::Computer), labeled && !high)
}

impl Render for ApprovalCard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let req = &self.req;
        let high = req.risk == Risk::High;
        let this = cx.entity();
        let command_like = matches!(req.tool_kind, djg_core::ToolKind::Execute);

        let detail = req.detail.as_ref().filter(|d| !d.trim().is_empty() && **d != req.summary).map(|d| {
            let diff = crate::rows::looks_like_diff(d);
            let body = if diff {
                v_flex().py_1().children(crate::rows::diff_lines(d, usize::MAX, cx)).into_any_element()
            } else {
                div().px_2p5().py_2().child(crate::rows::clean_terminal(d)).into_any_element()
            };
            div()
                .id("approval-detail")
                .max_h(px(180.))
                .overflow_y_scrollbar()
                .rounded(px(8.))
                .bg(theme.muted.opacity(0.6))
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .line_height(relative(1.5))
                .child(body)
        });

        let (allow_session, allow_always) = approval_scopes(req);

        frame(if high { Tone::Bad } else { Tone::Warn }, cx)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(move |this, ev: &gpui::KeyDownEvent, _, cx| {
                if this.denying {
                    if ev.keystroke.key == "escape" {
                        this.denying = false;
                        cx.notify();
                    }
                    return;
                }
                let m = &ev.keystroke.modifiers;
                if m.platform || m.control || m.alt {
                    return;
                }
                match ev.keystroke.key.as_str() {
                    "y" | "enter" => this.allow(AllowScope::Once, cx),
                    "s" if allow_session => this.allow(AllowScope::Session, cx),
                    "n" | "escape" => this.deny(cx),
                    _ => {}
                }
            }))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Icon::new(if high { IconName::ShieldAlert } else { IconName::ShieldCheck })
                            .size_4()
                            .text_color(if high { theme.danger } else { theme.warning }),
                    )
                    .child(div().text_sm().font_semibold().child(if high {
                        ::djg_l10n::t!("高风险操作，需要你确认")
                    } else {
                        ::djg_l10n::t!("需要你确认")
                    }))
                    .child(tag(Tone::Quiet, req.tool_kind.label(), cx))
                    .child(div().flex_1())
                    .child(note(req.tool.clone(), cx)),
            )
            .child(
                div()
                    .text_sm()
                    .line_height(relative(1.5))
                    .when(command_like, |this| this.font_family(theme.mono_font_family.clone()).text_xs())
                    .child(req.summary.clone()),
            )
            .when(!req.reason.is_empty(), |this| this.child(note(req.reason.clone(), cx)))
            .children(detail)
            .when(!req.paths.is_empty(), |this| {
                this.child(v_flex().gap_0p5().children(req.paths.iter().take(6).map(|p| mono(p.clone(), cx).text_xs())))
            })
            .when_some(req.restore, |this, forecast| {
                let line = note(forecast.label().to_string(), cx);
                this.child(if forecast.is_eligible() { line } else { line.text_color(theme.warning) })
            })
            .when_some(req.scope_label.clone().filter(|_| allow_session), |this, label| {
                this.child(note(
                    if allow_always {
                        ::djg_l10n::t!("「本会话允许」「始终允许」适用于：{label}"; label: label)
                    } else {
                        label
                    },
                    cx,
                ))
            })
            .child(if self.denying {
                v_flex()
                    .gap_2()
                    .child(Input::new(&self.feedback))
                    .child(
                        h_flex()
                            .gap_2()
                            .justify_end()
                            .child({
                                let this = this.clone();
                                Button::new("deny-cancel").small().outline().label(::djg_l10n::t!("返回")).on_click(
                                    move |_, _, cx| {
                                        this.update(cx, |this, cx| {
                                            this.denying = false;
                                            cx.notify();
                                        })
                                    },
                                )
                            })
                            .child({
                                let this = this.clone();
                                Button::new("deny-confirm")
                                    .small()
                                    .danger()
                                    .label(::djg_l10n::t!("拒绝并发送"))
                                    .on_click(move |_, _, cx| this.update(cx, |this, cx| this.deny(cx)))
                            }),
                    )
                    .into_any_element()
            } else {
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child({
                        let this = this.clone();
                        Button::new("allow-once")
                            .small()
                            .primary()
                            .label(::djg_l10n::t!("允许一次 (Y)"))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.allow(AllowScope::Once, cx)))
                    })
                    .when(allow_session, |row| {
                        let this = this.clone();
                        row.child(
                            Button::new("allow-session")
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("本会话允许 (S)"))
                                .on_click(move |_, _, cx| {
                                    this.update(cx, |this, cx| this.allow(AllowScope::Session, cx))
                                }),
                        )
                    })
                    .when(allow_always, |row| {
                        let this = this.clone();
                        row.child(
                            Button::new("allow-always").small().outline().label(::djg_l10n::t!("始终允许")).on_click(
                                move |_, _, cx| this.update(cx, |this, cx| this.allow(AllowScope::Always, cx)),
                            ),
                        )
                    })
                    .child(div().flex_1())
                    .child({
                        let this = this.clone();
                        Button::new("deny")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("拒绝 (N)"))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.deny(cx)))
                    })
                    .child({
                        let this = this.clone();
                        Button::new("deny-with-note").small().ghost().label(::djg_l10n::t!("拒绝并说明…")).on_click(
                            move |_, window, cx| {
                                this.update(cx, |this, cx| {
                                    this.denying = true;
                                    this.feedback.update(cx, |f, cx| f.focus(window, cx));
                                    cx.notify();
                                })
                            },
                        )
                    })
                    .into_any_element()
            })
    }
}

// ---- 提问 -------------------------------------------------------------------------------------

struct QuestionCard {
    model: Entity<Model>,
    req: QuestionRequest,
    /// 每道题选中的选项序号。
    picked: Vec<Vec<usize>>,
    /// 每道题「其他」的自填文字。
    other: Vec<Entity<InputState>>,
}

fn toggle_picked(list: &mut Vec<usize>, multi: bool, option: usize) {
    if let Some(at) = list.iter().position(|o| *o == option) {
        list.remove(at);
    } else if multi {
        list.push(option);
    } else {
        *list = vec![option];
    }
}

fn build_answers(
    items: &[djg_core::interaction::QuestionItem],
    picked: &[Vec<usize>],
    typed: &[String],
) -> Option<Vec<Vec<String>>> {
    let mut answers = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let typed = typed.get(i).map(String::as_str).unwrap_or("").trim();
        let selected = picked.get(i).map(Vec::as_slice).unwrap_or(&[]);
        let mut answer: Vec<String> = Vec::new();
        if item.multi_select || typed.is_empty() {
            answer.extend(selected.iter().filter_map(|o| item.options.get(*o)).map(|o| o.label.clone()));
        }
        if !typed.is_empty() {
            answer.push(typed.to_string());
        }
        if answer.is_empty() {
            return None;
        }
        answers.push(answer);
    }
    Some(answers)
}

impl QuestionCard {
    fn new(model: Entity<Model>, req: QuestionRequest, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let other = req
            .items
            .iter()
            .map(|item| {
                let placeholder = if item.options.is_empty() {
                    ::djg_l10n::t!("输入你的回答")
                } else {
                    ::djg_l10n::t!("或者输入你自己的回答…")
                };
                cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
            })
            .collect();
        let picked = vec![Vec::new(); req.items.len()];
        Self { model, req, picked, other }
    }

    fn toggle(&mut self, question: usize, option: usize, cx: &mut Context<Self>) {
        if let Some(item) = self.req.items.get(question)
            && let Some(list) = self.picked.get_mut(question)
        {
            toggle_picked(list, item.multi_select, option);
            cx.notify();
        }
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed: Vec<String> = self.other.iter().map(|input| input.read(cx).value().to_string()).collect();
        let Some(answers) = build_answers(&self.req.items, &self.picked, &typed) else {
            kit::warn(window, cx, ::djg_l10n::t!("先回答所有问题，或者点「跳过」"));
            return;
        };
        let id = self.req.id.clone();
        self.model.update(cx, |m, cx| m.answer(&id, Some(answers), cx));
    }

    fn skip(&mut self, cx: &mut Context<Self>) {
        let id = self.req.id.clone();
        self.model.update(cx, |m, cx| m.answer(&id, None, cx));
    }
}

impl Render for QuestionCard {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let this = cx.entity();
        let req = &self.req;

        let preview = req.preview.as_ref().filter(|p| !p.trim().is_empty()).map(|p| {
            div()
                .id("question-preview")
                .max_h(px(280.))
                .overflow_y_scrollbar()
                .px_3()
                .py_2()
                .rounded(px(10.))
                .bg(theme.muted.opacity(0.5))
                .text_sm()
                .child(
                    TextView::markdown(SharedString::from(format!("preview-{}", req.id)), p.clone()).selectable(true),
                )
        });

        let questions = req.items.iter().enumerate().map(|(qi, item)| {
            let picked = self.picked[qi].clone();
            v_flex()
                .gap_1p5()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .when_some(item.header.clone(), |this, h| this.child(tag(Tone::Info, h, cx)))
                        .child(div().text_sm().font_medium().child(item.question.clone()))
                        .when(item.multi_select, |this| this.child(note(::djg_l10n::t!("可多选"), cx))),
                )
                .children(item.options.iter().enumerate().map(|(oi, option)| {
                    let on = picked.contains(&oi);
                    let this = this.clone();
                    let icon = match (item.multi_select, on) {
                        (true, true) => IconName::SquareCheck,
                        (true, false) => IconName::Square,
                        (false, true) => IconName::CircleCheck,
                        (false, false) => IconName::Circle,
                    };
                    h_flex()
                        .id(("option", qi * 100 + oi))
                        .gap_2()
                        .items_start()
                        .px_2p5()
                        .py_1p5()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(if on { theme.primary } else { theme.border })
                        .when(on, |this| this.bg(theme.primary.opacity(0.07)))
                        .cursor_pointer()
                        .hover(|style| style.bg(theme.muted.opacity(0.6)))
                        .on_click(move |_, _, cx| this.update(cx, |this, cx| this.toggle(qi, oi, cx)))
                        .child(div().mt(px(2.)).child(Icon::new(icon).size_4().text_color(if on {
                            theme.primary
                        } else {
                            theme.muted_foreground
                        })))
                        .child(
                            v_flex()
                                .min_w_0()
                                .child(div().text_sm().child(option.label.clone()))
                                .when_some(option.description.clone().filter(|d| !d.is_empty()), |this, d| {
                                    this.child(note(d, cx))
                                }),
                        )
                }))
                .child(Input::new(&self.other[qi]))
        });

        frame(Tone::Info, cx)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::MessageSquare).size_4().text_color(theme.primary))
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("需要你回答"))),
            )
            .children(preview)
            .child(v_flex().gap_3().children(questions))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child({
                        let this = this.clone();
                        Button::new("question-skip")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("跳过"))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.skip(cx)))
                    })
                    .child({
                        let this = this.clone();
                        Button::new("question-submit")
                            .small()
                            .primary()
                            .label(::djg_l10n::t!("提交"))
                            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.submit(window, cx)))
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use djg_core::ToolKind;
    use djg_core::interaction::{ApprovalRequest, QuestionItem, QuestionOption, QuestionRequest, Risk};
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{ApprovalCard, PendingPanel, QuestionCard};
    use crate::model::Model;
    use crate::testkit::{boot, draw, open};

    #[gpui_kit::test]
    fn approval_and_question_cards_render(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));

        let (window, _) = open(cx, |_, cx| cx.new(|cx| PendingPanel::new(model.clone(), cx)));
        draw(cx, window);

        let req = ApprovalRequest {
            id: "req-1".into(),
            session_id: "s1".into(),
            root_session_id: "s1".into(),
            call_id: "c1".into(),
            tool: "bash".into(),
            tool_kind: ToolKind::Execute,
            summary: "cargo test".into(),
            detail: Some("diff --git a/x b/x\n+hello".into()),
            paths: vec!["src/main.rs".into()],
            reason: "run tests".into(),
            risk: Risk::Normal,
            scope_label: Some("cargo test".into()),
            args_digest: String::new(),
            policy_revision: 0,
            restore: None,
        };
        assert_eq!(super::approval_scopes(&req), (true, true));
        let mut desktop = req.clone();
        desktop.tool_kind = ToolKind::Computer;
        desktop.risk = Risk::High;
        assert_eq!(super::approval_scopes(&desktop), (true, false));
        desktop.scope_label = None;
        assert_eq!(super::approval_scopes(&desktop), (false, false));
        let (w_app, card) = open(cx, |window, cx| cx.new(|cx| ApprovalCard::new(model.clone(), req, window, cx)));
        draw(cx, w_app);
        card.update(cx, |c, cx| {
            c.denying = true;
            cx.notify();
        });
        draw(cx, w_app);

        let qreq = QuestionRequest {
            id: "q-1".into(),
            session_id: "s1".into(),
            root_session_id: "s1".into(),
            call_id: "c2".into(),
            items: vec![QuestionItem {
                header: Some("k1".into()),
                question: "Which target?".into(),
                options: vec![QuestionOption { label: "x64".into(), description: None }],
                multi_select: false,
            }],
            preview: Some("target?".into()),
        };
        let (w_q, _) = open(cx, |window, cx| cx.new(|cx| QuestionCard::new(model, qreq, window, cx)));
        draw(cx, w_q);
    }
}

#[cfg(test)]
mod pending_extra_tests {
    use djg_core::interaction::{QuestionItem, QuestionOption};

    use super::{build_answers, toggle_picked};

    fn item(labels: &[&str], multi: bool) -> QuestionItem {
        QuestionItem {
            header: None,
            question: "q".into(),
            options: labels.iter().map(|label| QuestionOption { label: (*label).into(), description: None }).collect(),
            multi_select: multi,
        }
    }

    #[test]
    fn single_select_replaces_and_toggles_off_same_option() {
        let mut list = Vec::new();
        toggle_picked(&mut list, false, 1);
        assert_eq!(list, vec![1]);
        toggle_picked(&mut list, false, 2);
        assert_eq!(list, vec![2]);
        toggle_picked(&mut list, false, 2);
        assert!(list.is_empty());
    }

    #[test]
    fn multi_select_accumulates_and_removes_only_clicked_option() {
        let mut list = Vec::new();
        toggle_picked(&mut list, true, 3);
        toggle_picked(&mut list, true, 1);
        toggle_picked(&mut list, true, 5);
        assert_eq!(list, vec![3, 1, 5]);
        toggle_picked(&mut list, true, 1);
        assert_eq!(list, vec![3, 5]);
    }

    #[test]
    fn single_select_typed_answer_overrides_options_after_trimming() {
        let items = [item(&["A", "B"], false)];
        let picked = vec![vec![0, 1]];
        assert_eq!(build_answers(&items, &picked, &["  自定义  ".to_string()]).unwrap(), vec![vec!["自定义"]]);
        assert_eq!(build_answers(&items, &picked, &["   ".to_string()]).unwrap(), vec![vec!["A", "B"]]);
    }

    #[test]
    fn multi_select_combines_valid_options_with_typed_answer() {
        let items = [item(&["甲", "乙", "丙"], true)];
        let picked = vec![vec![2, 99, 0]];
        let typed = vec![" 其他 ".to_string()];
        assert_eq!(build_answers(&items, &picked, &typed).unwrap(), vec![vec!["丙", "甲", "其他"]]);
    }

    #[test]
    fn unanswered_question_returns_none_and_short_slices_are_safe() {
        let items = [item(&["A"], false), item(&[], false)];
        assert!(build_answers(&items, &[vec![0]], &[]).is_none());
        assert!(build_answers(&items, &[vec![], vec![0]], &["only first".to_string(), String::new()]).is_none());
        assert_eq!(build_answers(&[], &[], &[]), Some(Vec::new()));
    }
}
