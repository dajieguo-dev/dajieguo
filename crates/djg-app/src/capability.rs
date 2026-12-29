//! 权限边界的说明：把引擎给出的 `CapabilitySummary` 画成几行「操作 · 结论 · 原因」。
//!
//! 输入框的小弹层、设置页和定时任务的预览共用 `summary_view`。摘要只用来说明当前设置，
//! 不是通行证：每次操作仍会逐项判断，所以界面上也这么写。

use djg_core::capability::{CapabilitySummary, Verdict};
use gpui_kit::component::popover::Popover;

use crate::kit;
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

/// 结论的颜色：允许（不打扰地做）偏醒目，需确认偏提醒，禁止最重。
pub fn verdict_tone(verdict: Verdict) -> Tone {
    match verdict {
        Verdict::Allow => Tone::Good,
        Verdict::Ask => Tone::Warn,
        Verdict::Deny => Tone::Bad,
        Verdict::Depends => Tone::Info,
    }
}

/// 模型请求发往哪里：本机服务不出这台电脑，其余只显示主机名。
fn recipient_line(summary: &CapabilitySummary) -> String {
    let recipient = &summary.recipient;
    if recipient.host.is_empty() && recipient.label.is_empty() {
        return ::djg_l10n::t!("还没有选模型，模型请求不会发出。").to_string();
    }
    if recipient.local {
        return ::djg_l10n::t!("模型请求只发给本机上的 {label}，不会离开这台电脑。"; label: recipient.label.clone());
    }
    ::djg_l10n::t!(
        "对话、文件内容和命令输出会作为模型请求发给 {label}（{host}）。"; label: recipient.label.clone(), host: recipient.host.clone()
    )
}

/// 一份摘要画成几行。
pub fn summary_view(summary: &CapabilitySummary, cx: &App) -> Div {
    let muted = cx.theme().muted_foreground;
    let rows = summary.rows().into_iter().map(|(title, capability)| {
        v_flex()
            .gap_0p5()
            .child(h_flex().gap_2().items_center().child(div().text_sm().font_medium().child(title)).child(kit::tag(
                verdict_tone(capability.verdict),
                capability.verdict.label(),
                cx,
            )))
            .child(div().text_xs().text_color(muted).child(capability.reason.clone()))
    });
    v_flex()
        .gap_2p5()
        .children(rows)
        .child(div().text_xs().text_color(muted).child(recipient_line(summary)))
        .child(kit::hint(::djg_l10n::t!("这只是对当前设置的说明，每次操作仍会逐项判断。"), cx))
}

/// 输入框旁的小弹层：打开时现算一次，模式、沙箱、模型变了就跟着变。
struct CapabilityPanel {
    model: Entity<Model>,
    _observe: Subscription,
}

impl CapabilityPanel {
    fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        Self { model, _observe: observe }
    }
}

impl Render for CapabilityPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let summary = self.model.read(cx).capability_summary();
        v_flex()
            .gap_2()
            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("现在能做什么")))
            .child(summary_view(&summary, cx))
    }
}

/// 输入框工具栏上的按钮，点开看当前权限边界。
pub fn button(model: &Entity<Model>, window: &mut Window, cx: &mut App) -> impl IntoElement {
    let panel = window.use_keyed_state("capability-panel", cx, {
        let model = model.clone();
        move |_, cx| CapabilityPanel::new(model, cx)
    });
    Popover::new("capability-popover")
        .anchor(Anchor::BottomLeft)
        .appearance(true)
        .p_4()
        .w(px(360.))
        .trigger(
            Button::new("capability-trigger")
                .ghost()
                .small()
                .icon(IconName::ShieldQuestionMark)
                .tooltip(::djg_l10n::t!("现在能做什么：查看当前的权限边界")),
        )
        .content(move |_, _, _| panel.clone())
}
