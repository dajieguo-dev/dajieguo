//! 离线演示窗口：不需要密钥，在临时文件夹里让「模拟模型」改一个文件，
//! 走一遍「提议修改 → 拒绝 → 批准 → 恢复」。
//!
//! 窗口里是一个完整的对话界面，背后是另一个独立的内核（`djg_plugins::demo`）：
//! 只有模拟模型、只有读文件和改文件两个工具、数据都在临时目录里。关掉窗口，临时目录整个删掉。
//! 演示里的会话、统计都不会混进真实的项目和账本。

use std::time::Duration;

use djg_plugins::demo::{Demo, Sample};

use crate::chat::ChatView;
use crate::kit::{self, card, hint, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::settings::SettingsTab;
use crate::theme::Tone;

const SIZE: (f32, f32) = (860., 700.);

/// 打开演示窗口。`host` 是正式应用的 Model：用它的运行时，也用它去打开设置。
pub fn open(host: Entity<Model>, window: &mut Window, cx: &mut App) {
    let runtime = host.read(cx).core.harness.runtime().clone();
    let (core, demo) = match djg_plugins::demo::boot(runtime) {
        Ok(booted) => booted,
        Err(e) => return kit::fail(window, cx, ::djg_l10n::t!("无法准备演示用的临时文件夹：{e}"; e: e)),
    };
    let view = cx.new(|cx| DemoView::new(host, core, demo, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("离线演示")))
            .w(px(SIZE.0))
            .h(px(SIZE.1))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

/// 演示走到哪一步了。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Step {
    /// 还没发出请求。
    Start,
    /// 模型提议了修改，等你决定。
    Decide,
    /// 拒绝过了，文件原封不动；再来一次，这回批准。
    Retry,
    Restore,
    Done,
}

/// 推进步骤时看的几件事。
struct Facts {
    /// 演示里已经有对话了。
    selected: bool,
    /// 有审批卡在等你决定。
    waiting: bool,
    busy: bool,
    sample: Sample,
}

/// 下一步：只前进，不后退；一个条件都不满足就留在原处。
fn advance(step: Step, seen_waiting: bool, facts: &Facts) -> Step {
    match step {
        Step::Start if facts.selected => Step::Decide,
        // 首次就批准的也能练习恢复，等写入事件落盘再显示按钮。
        Step::Decide | Step::Retry if !facts.busy && facts.sample == Sample::Fixed => Step::Restore,
        Step::Restore if facts.sample == Sample::Broken => Step::Done,
        // 审批卡出现过又没了、模型也收了尾，文件没变：说明刚才拒绝了
        Step::Decide if seen_waiting && !facts.waiting && !facts.busy => Step::Retry,
        step => step,
    }
}

struct DemoView {
    host: Entity<Model>,
    /// 演示窗口里的那个 Model（独立的内核）。
    model: Entity<Model>,
    chat: Entity<ChatView>,
    demo: Demo,
    harness: djg_core::Harness,
    step: Step,
    /// 出现过等你决定的审批卡。
    seen_waiting: bool,
}

impl DemoView {
    fn new(
        host: Entity<Model>,
        core: djg_plugins::App,
        demo: Demo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let harness = core.harness.clone();
        let model = cx.new(|cx| {
            let mut model = Model::new(core, cx);
            model.demo = true;
            model
        });
        model.update(cx, |m, cx| m.set_workspace(demo.workspace.clone(), cx));
        let chat = cx.new(|cx| ChatView::new(model.clone(), window, cx));
        cx.observe(&model, |this, _, cx| this.sync(cx)).detach();
        // 示例文件的状态不经过引擎的事件：隔一会儿自己看一眼
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(400)).await;
                if this.update(cx, |this, cx| this.sync(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self { host, model, chat, demo, harness, step: Step::Start, seen_waiting: false }
    }

    /// 按对话和示例文件的状态推进步骤，变了才重绘。
    fn sync(&mut self, cx: &mut Context<Self>) {
        let facts = {
            let m = self.model.read(cx);
            let selected = m.selected();
            Facts {
                selected: selected.is_some(),
                waiting: selected.is_some_and(|id| m.waiting_user(id)),
                busy: m.current_busy(),
                sample: self.demo.sample(),
            }
        };
        let seen_waiting = self.seen_waiting || facts.waiting;
        let step = advance(self.step, seen_waiting, &facts);
        if step != self.step || seen_waiting != self.seen_waiting {
            self.step = step;
            self.seen_waiting = seen_waiting;
            cx.notify();
        }
    }

    fn send(&mut self, text: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = self.model.update(cx, |m, cx| m.send(text.to_string(), false, cx)) {
            kit::fail(window, cx, e);
        }
    }

    /// 每一步给你看什么、让你做什么。
    fn guide(&self, cx: &mut Context<Self>) -> (&'static str, &'static str, Option<AnyElement>) {
        let this = cx.entity();
        match self.step {
            Step::Start => (
                ::djg_l10n::t!("第 1 步 · 发出一个请求"),
                ::djg_l10n::t!(
                    "message.txt 里有个拼写错误。点下面的按钮，让模拟模型帮你改正（也可以在底部输入框里自己写，模拟模型不看内容，都按同一个剧本走）。"
                ),
                Some(
                    Button::new("demo-send")
                        .primary()
                        .label(::djg_l10n::t!("发送示例请求"))
                        .on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                this.send(::djg_l10n::t!("请把 message.txt 里的拼写错误改正。"), window, cx)
                            })
                        })
                        .into_any_element(),
                ),
            ),
            Step::Decide => (
                ::djg_l10n::t!("第 2 步 · 看清楚再决定"),
                ::djg_l10n::t!(
                    "模型想修改 message.txt，下面的审批卡写明了要改哪个文件、改什么、改坏了能不能恢复。先点「拒绝」：文件不会有任何变化。"
                ),
                None,
            ),
            Step::Retry => {
                // 第二次请求已经发出、正在等你批准：不再给「再发一次」，不然会在审批卡后面排上第二条
                let in_flight = {
                    let m = self.model.read(cx);
                    m.current_busy() || m.selected().is_some_and(|id| m.waiting_user(id))
                };
                if in_flight {
                    (
                        ::djg_l10n::t!("第 3 步 · 再来一次，这回批准"),
                        ::djg_l10n::t!("请求发出了。看一眼下面的审批卡，这回点「允许」，让修改真的发生。"),
                        None,
                    )
                } else {
                    (
                        ::djg_l10n::t!("第 3 步 · 再来一次，这回批准"),
                        ::djg_l10n::t!("刚才拒绝了，文件原封不动。再发一次请求，这回点「允许」，让修改真的发生。"),
                        Some(
                            Button::new("demo-retry")
                                .primary()
                                .label(::djg_l10n::t!("再发一次"))
                                .on_click(move |_, window, cx| {
                                    this.update(cx, |this, cx| {
                                        this.send(
                                            ::djg_l10n::t!("再试一次：把 message.txt 里的拼写错误改正。"),
                                            window,
                                            cx,
                                        )
                                    })
                                })
                                .into_any_element(),
                        ),
                    )
                }
            }
            Step::Restore => (
                ::djg_l10n::t!("第 4 步 · 恢复原文"),
                ::djg_l10n::t!("文件已改为「Hello, world!」。现在用修改前的恢复点撤销这次编辑。"),
                Some(
                    Button::new("demo-restore")
                        .primary()
                        .label(::djg_l10n::t!("恢复原文"))
                        .on_click(move |_, window, cx| {
                            this.update(cx, |this, cx| {
                                let model = this.model.read(cx);
                                let Some(id) = model.selected() else { return };
                                if model.current_busy() {
                                    return;
                                }
                                let result = this
                                    .harness
                                    .session(id)
                                    .map_err(|e| e.to_string())
                                    .and_then(|session| this.demo.restore_sample(&session));
                                if let Err(e) = result {
                                    kit::fail(window, cx, e);
                                } else {
                                    this.sync(cx);
                                }
                            })
                        })
                        .into_any_element(),
                ),
            ),
            Step::Done => (
                ::djg_l10n::t!("演示完成"),
                ::djg_l10n::t!("已恢复到「Hello, worl!」。在自己的项目中，也可以先查看差异，再恢复有恢复点的修改。"),
                Some({
                    let host = self.host.clone();
                    Button::new("demo-connect")
                        .primary()
                        .label(::djg_l10n::t!("连接真实模型"))
                        .on_click(move |_, window, cx| {
                            window.close_dialog(cx);
                            host.update(cx, |m, cx| m.show_settings_tab(SettingsTab::Models, cx));
                        })
                        .into_any_element()
                }),
            ),
        }
    }
}

impl Drop for DemoView {
    /// 关掉演示：停掉里面还在跑的，再把整个临时文件夹删掉。
    fn drop(&mut self) {
        self.harness.shutdown();
        self.demo.cleanup();
    }
}

impl Render for DemoView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let (title, body, action) = self.guide(cx);
        let steps = [Step::Start, Step::Decide, Step::Retry, Step::Restore, Step::Done];
        let reached = steps.iter().position(|s| *s == self.step).unwrap_or(0);
        v_flex()
            .size_full()
            .child(
                v_flex()
                    .gap_2()
                    .p_4()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_base().font_semibold().child(::djg_l10n::t!("离线演示")))
                            .child(tag(Tone::Warn, ::djg_l10n::t!("离线演示 · 模拟模型"), cx)),
                    )
                    .child(hint(
                        ::djg_l10n::t!(
                            "这里不联网、不需要密钥，也碰不到你的项目：模拟模型按剧本改一个临时文件，关掉窗口就整个删掉。"
                        ),
                        cx,
                    ))
                    .child(
                        card(cx)
                            .child(h_flex().gap_1p5().children(steps.iter().enumerate().map(|(ix, _)| {
                                div()
                                    .h(px(4.))
                                    .flex_1()
                                    .rounded_full()
                                    .bg(if ix <= reached { cx.theme().primary } else { cx.theme().muted })
                            })))
                            .child(div().text_sm().font_semibold().child(title))
                            .child(hint(body, cx))
                            .children(action),
                    ),
            )
            .child(div().flex_1().min_h_0().child(self.chat.clone()))
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{Facts, Sample, Step, advance};
    use crate::chat::ChatView;
    use crate::model::Model;
    use crate::testkit::{boot, draw, open};

    fn facts(selected: bool, waiting: bool, busy: bool, sample: Sample) -> Facts {
        Facts { selected, waiting, busy, sample }
    }

    #[test]
    fn the_steps_only_move_forward_with_the_demo() {
        // 发出请求 → 等你决定
        assert_eq!(advance(Step::Start, false, &facts(false, false, false, Sample::Broken)), Step::Start);
        assert_eq!(advance(Step::Start, false, &facts(true, false, true, Sample::Broken)), Step::Decide);
        // 审批卡还在、或模型还在忙：留在这一步
        assert_eq!(advance(Step::Decide, true, &facts(true, true, false, Sample::Broken)), Step::Decide);
        assert_eq!(advance(Step::Decide, true, &facts(true, false, true, Sample::Broken)), Step::Decide);
        // 没出现过审批卡就没有「拒绝」可言
        assert_eq!(advance(Step::Decide, false, &facts(true, false, false, Sample::Broken)), Step::Decide);
        // 拒绝了：卡没了、模型收了尾、文件原样
        assert_eq!(advance(Step::Decide, true, &facts(true, false, false, Sample::Broken)), Step::Retry);
        // 批准了：文件被改；第一次就批准也能恢复
        assert_eq!(advance(Step::Retry, true, &facts(true, false, false, Sample::Fixed)), Step::Restore);
        assert_eq!(advance(Step::Decide, true, &facts(true, false, true, Sample::Fixed)), Step::Decide);
        assert_eq!(advance(Step::Decide, true, &facts(true, false, false, Sample::Fixed)), Step::Restore);
        assert_eq!(advance(Step::Restore, true, &facts(true, false, false, Sample::Broken)), Step::Done);
        assert_eq!(advance(Step::Done, true, &facts(true, false, false, Sample::Fixed)), Step::Done);
    }

    /// 这个进程建的演示目录（名字里带进程号）。
    fn demo_dirs() -> Vec<std::path::PathBuf> {
        let prefix = format!("dajieguo-demo-{}-", std::process::id());
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .map(|entry| entry.path())
            .collect()
    }

    #[gpui_kit::test]
    fn the_demo_window_draws_and_removes_its_folder_when_closed(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let host = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, _chat) = open(cx, |window, cx| cx.new(|cx| ChatView::new(host.clone(), window, cx)));

        cx.update_window(window, |_, window, cx| super::open(host.clone(), window, cx)).unwrap();
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
        let dirs = demo_dirs();
        assert_eq!(dirs.len(), 1, "opening the demo creates exactly one temp folder");
        assert_eq!(
            std::fs::read_to_string(dirs[0].join("project/message.txt")).unwrap(),
            "Hello, worl!\n",
            "the sample file starts out with its typo"
        );

        // 关掉窗口：后台线程把整个临时文件夹删掉
        cx.update_window(window, |_, window, cx| window.close_dialog(cx)).unwrap();
        draw(cx, window);
        cx.run_until_parked();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !demo_dirs().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(demo_dirs().is_empty(), "closing the demo removes its temp folder");
    }
}
