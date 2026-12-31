//! 输入框上的任务路由：任务类型按钮、预览条、失败后换一家服务商重试的提示条。
//!
//! 用户给这一条消息标上任务类型（规划、代码修改、审查、总结），预览条就显示按规则会用哪个模型、
//! 大概花多少、跳过了哪几个候选；发送时引擎会按真正要发的内容重新核对一遍。用户随时可以不按规则，
//! 直接用输入框里选的模型。挑谁、能不能挑都在引擎里（`djg_core::routing`），这里只负责显示和确认。

use djg_core::billing::{Money, Quote};
use djg_core::{Choice, ModelRef, Outcome, RetryHint, RouteError, TaskKind};
use djg_plugins::billing::{UNITS, decimals, format_units};
use gpui_kit::component::Side;
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;

use crate::composer::{described, model_label, switch_warning};
use crate::kit::{self, note, tag};
use crate::model::{Model, RoutePreview};
use crate::prelude::*;
use crate::theme::Tone;

/// 一笔估价的写法：币种加金额；小得显示不出来的写成「<0.01」，别显示成 0.00，让人以为不要钱。
pub(crate) fn money_text(money: &Money) -> String {
    let text = format_units(money.units, &money.currency);
    if money.units > 0 && text.chars().all(|c| matches!(c, '0' | '.')) {
        let least = format_units(UNITS / 10i128.pow(decimals(&money.currency)), &money.currency);
        format!("{} <{least}", money.currency)
    } else {
        format!("{} {text}", money.currency)
    }
}

/// 这一次请求大概要花多少：连最长的输出一起最多多少；输出上限不明就只说输入部分；没设单价就直说。
/// 只是估价，不是账单：真正花多少以账本为准。
pub fn cost_text(quote: &Quote) -> String {
    match (&quote.at_most, &quote.input) {
        (Some(most), _) => ::djg_l10n::t!("最多约 {amount}"; amount: money_text(most)),
        (None, Some(input)) => ::djg_l10n::t!("输入约 {amount}"; amount: money_text(input)),
        (None, None) => ::djg_l10n::t!("没设单价，不估价").to_string(),
    }
}

// ---- 任务类型按钮 -----------------------------------------------------------------------------

/// 输入框工具栏上的任务类型按钮：选一个，这一条消息就按规则选模型；只管这一条。
/// `kinds` 是配了规则的任务类型。
pub fn kind_picker(
    model: &Entity<Model>,
    kinds: Vec<TaskKind>,
    marked: Option<TaskKind>,
    compact: bool,
) -> impl IntoElement {
    let model = model.clone();
    let button = Button::new("pick-task").ghost().small().icon(IconName::GitFork);
    let button = match marked {
        Some(kind) if !compact => button
            .label(kind.label())
            .tooltip(::djg_l10n::t!("任务类型：这一条按设置里的规则选模型"))
            .dropdown_caret(true),
        Some(kind) => button.tooltip(::djg_l10n::t!("任务类型：{kind}（这一条按规则选模型）"; kind: kind.label())),
        None => button.tooltip(::djg_l10n::t!("任务类型：标上之后，这一条按设置里的规则选模型")),
    };
    button.dropdown_menu(move |menu, _, cx| {
        let mut menu = menu.min_w(px(300.)).check_side(Side::Right);
        for kind in kinds.iter().copied() {
            let model = model.clone();
            menu = menu.item(
                described(kind.label(), kind.description(), marked == Some(kind), cx)
                    .on_click(move |_, _, cx| model.update(cx, |m, cx| m.mark_task(Some(kind), cx))),
            );
        }
        if marked.is_some() {
            let model = model.clone();
            menu = menu.separator().item(
                PopupMenuItem::new(::djg_l10n::t!("不按规则：用现在选的模型"))
                    .on_click(move |_, _, cx| model.update(cx, |m, cx| m.mark_task(None, cx))),
            );
        }
        menu
    })
}

// ---- 预览条 -----------------------------------------------------------------------------------

/// 输入框上方的一条：按规则这一条会用谁、花多少，右边是「用现在选的模型」。
pub fn preview_strip(model: &Entity<Model>, preview: &RoutePreview, cx: &App) -> impl IntoElement + use<> {
    let (muted, border, warning) = {
        let theme = cx.theme();
        (theme.muted_foreground, theme.border, theme.warning)
    };
    let clear = {
        let model = model.clone();
        Button::new("route-clear")
            .ghost()
            .xsmall()
            .icon(IconName::X)
            .label(::djg_l10n::t!("用现在选的模型"))
            .tooltip(::djg_l10n::t!("不按规则选：这一条用输入框里现在选的模型"))
            .on_click(move |_, _, cx| model.update(cx, |m, cx| m.mark_task(None, cx)))
    };
    let body = match &preview.outcome {
        Ok(Outcome::Chosen(choice)) => chosen(model, choice, cx),
        Ok(Outcome::Blocked(blocked)) => v_flex()
            .gap_0p5()
            .child(div().text_sm().text_color(warning).child(::djg_l10n::t!(
                "没有能用的候选：{kind}任务，规则第 {revision} 版";
                kind: blocked.kind.label(),
                revision: blocked.revision
            )))
            .children(blocked.rejected.iter().map(|rejected| note(rejected.text(), cx)))
            .child(note(::djg_l10n::t!("到设置里补上缺的条件，或者这一条先用现在选的模型。"), cx))
            .into_any_element(),
        Ok(Outcome::Unrouted(_)) => note(::djg_l10n::t!("这种任务没有规则，这一条用现在选的模型。"), cx).into_any_element(),
        Err(RouteError::Busy) => note(
            ::djg_l10n::t!("助手还在忙：这一条先排队，沿用现在的模型（任务路由只在两轮之间换模型）。"),
            cx,
        )
        .into_any_element(),
        Err(error) => div()
            .text_sm()
            .text_color(warning)
            .child(::djg_l10n::t!("{kind}任务没法按规则选模型：{reason}"; kind: preview.kind.label(), reason: error.to_string()))
            .into_any_element(),
    };
    h_flex()
        .w_full()
        .px_3()
        .py_1p5()
        .gap_2()
        .items_start()
        .border_b_1()
        .border_color(border)
        .child(div().pt_0p5().text_color(muted).child(Icon::new(IconName::GitFork).small()))
        .child(div().flex_1().min_w_0().child(body))
        .child(div().flex_shrink_0().child(clear))
}

/// 选好了：哪种任务用谁，思考强度、估价、规则版本、跳过了谁，以及要不要先确认服务商。
fn chosen(model: &Entity<Model>, choice: &Choice, cx: &App) -> AnyElement {
    let name = model_label(model, &Some(choice.model.clone()), cx);
    let mut facts = Vec::new();
    if let Some(effort) = choice.reasoning_effort {
        facts.push(effort.label().to_string());
    }
    facts.push(cost_text(&choice.quote));
    facts.push(::djg_l10n::t!("规则第 {revision} 版"; revision: choice.revision));
    let skipped = (!choice.skipped.is_empty()).then(|| {
        let list = choice.skipped.iter().map(|rejected| rejected.text()).collect::<Vec<_>>().join("\n");
        let tip = ::djg_l10n::t!("跳过了：\n{list}"; list: list);
        div()
            .id("route-skipped")
            .text_xs()
            .text_color(cx.theme().warning)
            .child(::djg_l10n::t!("跳过了 {n} 个候选"; n: choice.skipped.len()))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
    });
    v_flex()
        .gap_0p5()
        .child(
            h_flex()
                .flex_wrap()
                .gap_x_2()
                .items_center()
                .child(
                    div()
                        .text_sm()
                        .child(::djg_l10n::t!("{kind}任务按规则用 {model}"; kind: choice.kind.label(), model: name)),
                )
                .when(choice.recipient_changes, |row| {
                    row.child(tag(Tone::Warn, ::djg_l10n::t!("换了服务商，发送前先确认"), cx))
                }),
        )
        .child(h_flex().flex_wrap().gap_x_2().items_center().child(note(facts.join(" · "), cx)).children(skipped))
        .into_any_element()
}

// ---- 换一家重试 -------------------------------------------------------------------------------

/// 上一轮是路由选的模型、因服务商那边的问题失败了：问一句要不要换规则里的另一家重试。
pub fn retry_strip(model: &Entity<Model>, session: &str, hint: &RetryHint, cx: &App) -> impl IntoElement + use<> {
    let (muted, border, warning) = {
        let theme = cx.theme();
        (theme.muted_foreground, theme.border, theme.warning)
    };
    let (model, session) = (model.clone(), session.to_owned());
    h_flex()
        .w_full()
        .px_3()
        .py_1p5()
        .gap_2()
        .items_center()
        .border_b_1()
        .border_color(border)
        .child(div().text_color(warning).child(Icon::new(IconName::TriangleAlert).small()))
        .child(div().flex_1().min_w_0().text_xs().text_color(muted).child(::djg_l10n::t!(
            "上一轮因服务商的问题失败了（{reason}）。这种任务的规则里可能还有别家可以试。";
            reason: hint.failure.label()
        )))
        .child(
            Button::new("retry-elsewhere")
                .xsmall()
                .outline()
                .icon(IconName::RefreshCw)
                .label(::djg_l10n::t!("换一家重试"))
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, cx| retry_menu(menu, &model, &session, cx)),
        )
}

/// 菜单：规则里别家服务商此刻能用的候选（点开才现算，不在每一帧里算）。
fn retry_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    model: &Entity<Model>,
    session: &str,
    cx: &mut App,
) -> gpui_kit::component::menu::PopupMenu {
    let menu = menu.min_w(px(300.));
    let options = model.read(cx).core.harness.retry_options(session);
    let choices = match options {
        Ok(choices) if !choices.is_empty() => choices,
        Ok(_) => {
            return menu.item(
                PopupMenuItem::new(::djg_l10n::t!("规则里没有别家服务商能用：检查密钥、预算和规则")).disabled(true),
            );
        }
        Err(error) => return menu.item(PopupMenuItem::new(error.to_string()).disabled(true)),
    };
    let muted = cx.theme().muted_foreground;
    let mut menu = menu;
    for (ix, choice) in choices.into_iter().enumerate() {
        let name = model_label(model, &Some(choice.model.clone()), cx);
        let detail = cost_text(&choice.quote);
        let tip = SharedString::from(if name == choice.model.model {
            name.clone()
        } else {
            format!("{name} ({})", choice.model.model)
        });
        let target = choice.model.clone();
        let (model, session) = (model.clone(), session.to_owned());
        menu = menu.item(
            PopupMenuItem::element(move |_, _| {
                let tip = tip.clone();
                v_flex()
                    .id(("retry-menu-item", ix))
                    .min_w_0()
                    .w_full()
                    .py_0p5()
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .child(div().min_w_0().truncate().text_sm().child(name.clone()))
                    .child(div().min_w_0().truncate().text_xs().text_color(muted).child(detail.clone()))
            })
            .on_click(move |_, window, cx| confirm_retry(&model, &session, target.clone(), window, cx)),
        );
    }
    menu
}

/// 换一家重试的确认说明：先说失败的那次请求可能已经计费、换一家会再收一次费，再说历史会发给谁。
pub(crate) fn retry_warning(m: &Model, session: &str, target: &ModelRef) -> String {
    let cost = ::djg_l10n::t!("失败的那次请求可能已经计费，换一家会再收一次费。");
    format!("{cost}\n\n{}", switch_warning(m, session, target))
}

/// 换一家重试要先确认：失败的那次请求可能已经计费，换一家会再收一次费，历史也会发给新的接收方。
pub(crate) fn confirm_retry(
    model: &Entity<Model>,
    session: &str,
    target: djg_core::ModelRef,
    window: &mut Window,
    cx: &mut App,
) {
    let message = retry_warning(model.read(cx), session, &target);
    let (model, session) = (model.clone(), session.to_owned());
    kit::confirm(
        window,
        cx,
        ::djg_l10n::t!("换一家服务商重试？"),
        message,
        ::djg_l10n::t!("确认重试"),
        false,
        move |window, cx| {
            let result = model.update(cx, |m, cx| m.retry_elsewhere(&session, &target, cx));
            if let Err(e) = result {
                kit::fail(window, cx, e);
            }
        },
    );
}

/// 任务路由的界面测试共用的现场：一个有密钥的云端服务商（DeepSeek），两个「本机」服务商（地址是 127.0.0.1:9，
/// 连接马上被拒绝，不会真的发出请求），四种任务各一条规则。
#[cfg(test)]
pub(crate) mod fixture {
    use std::path::PathBuf;
    use std::time::Duration;

    use djg_core::{EventKind, ModelInfo, ModelRef, ReasoningEffort, RouteRule, RouteTrace, TaskKind};
    use djg_plugins::{App as Core, ProviderEntry};
    use gpui_kit::{AppContext as _, Entity, TestAppContext};

    use crate::model::Model;
    use crate::testkit::{Rig, boot};

    pub const KEY: &str = concat!("sk-", "p07-test-key-0123456789");

    pub fn pro() -> ModelRef {
        ModelRef::new("deepseek", "deepseek-v4-pro")
    }

    pub fn flash() -> ModelRef {
        ModelRef::new("deepseek", "deepseek-v4-flash")
    }

    pub fn llama() -> ModelRef {
        ModelRef::new("ollama", "llama3")
    }

    pub fn llama2() -> ModelRef {
        ModelRef::new("ollama2", "llama3")
    }

    pub fn rule(kind: TaskKind, effort: Option<ReasoningEffort>, models: &[ModelRef]) -> RouteRule {
        RouteRule { kind, reasoning_effort: effort, models: models.to_vec() }
    }

    pub struct World {
        pub _rig: Rig,
        pub core: Core,
        pub model: Entity<Model>,
        pub dir: PathBuf,
    }

    /// 一个本机服务商：地址连不上。
    pub fn local_provider(name: &str, url: &str) -> ProviderEntry {
        ProviderEntry {
            name: Some(name.into()),
            protocol: Some("openai-chat".into()),
            base_url: Some(url.into()),
            models: vec![ModelInfo::new("llama3")],
            ..Default::default()
        }
    }

    pub fn world(cx: &mut TestAppContext) -> World {
        let (rig, core) = boot(&[]);
        core.config
            .update(|c| {
                // 云端服务商：地址是解析不出来的域名（请求发不出去）；密钥只认下面存的那一个，不看环境变量
                let preset =
                    djg_plugins::config::presets().into_iter().find(|p| p.id == "deepseek").expect("deepseek preset");
                let mut deepseek = djg_plugins::config::preset_entry(&preset);
                deepseek.models = ["deepseek-v4-pro", "deepseek-v4-flash"]
                    .into_iter()
                    .map(djg_plugins::config::guess_model_info)
                    .collect();
                deepseek.base_url = Some("https://cloud.invalid/v1".into());
                deepseek.api_key_env = Some("DJG_P07_TEST_NO_SUCH_VARIABLE".into());
                c.providers.insert("deepseek".into(), deepseek);
                c.providers.insert("ollama".into(), local_provider("Ollama", "http://127.0.0.1:9/v1"));
                c.providers.insert("ollama2".into(), local_provider("Ollama 2", "http://127.0.0.1:9/v1"));
                c.defaults.provider = Some("deepseek".into());
                c.defaults.model = Some("deepseek-v4-flash".into());
                // 失败了就是失败了，别在测试里等重试
                c.agent.max_retries = 0;
                c.routing = c.routing.updated(
                    true,
                    vec![
                        rule(TaskKind::Plan, Some(ReasoningEffort::Max), &[pro(), llama()]),
                        rule(TaskKind::Edit, None, &[flash()]),
                        rule(TaskKind::Review, None, &[llama2(), llama()]),
                        rule(TaskKind::Summarize, None, &[llama()]),
                    ],
                );
            })
            .unwrap();
        core.config.credentials().set("deepseek", KEY).unwrap();
        let dir = core.config.ensure_default_workspace().unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        model.update(cx, |m, cx| m.config_changed(cx));
        model.update(cx, |m, _| m.show_active());
        World { _rig: rig, core, model, dir }
    }

    impl World {
        /// 改配置并让界面知道。
        pub fn configure(&self, cx: &mut TestAppContext, edit: impl FnOnce(&mut djg_plugins::Config)) {
            self.core.config.update(edit).unwrap();
            self.model.update(cx, |m, cx| m.config_changed(cx));
        }

        pub fn selected(&self, cx: &mut TestAppContext) -> Option<String> {
            self.model.read_with(cx, |m, _| m.selected().map(str::to_owned))
        }

        /// 等这个会话做完这一轮（连不上本机服务商，一轮很快就失败收场）。
        pub fn wait_idle(&self, id: &str) {
            for _ in 0..500 {
                if !self.core.harness.agent_status(id).is_busy() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            panic!("the agent never went idle");
        }

        /// 会话里每一次路由留下的记录，先后顺序。
        pub fn traces(&self, id: &str) -> Vec<RouteTrace> {
            let session = self.core.harness.session(id).unwrap();
            session
                .events()
                .iter()
                .filter_map(|e| match &e.kind {
                    EventKind::SettingsChanged { route: Some(trace), .. } => Some(trace.clone()),
                    _ => None,
                })
                .collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use djg_core::billing::{Money, Quote};
    use djg_plugins::billing::UNITS;

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{cost_text, money_text};

    fn money(units: i128, currency: &str) -> Money {
        Money { units, currency: currency.into() }
    }

    #[test]
    fn 估价的写法() {
        // 1 元 = 1e12 个最小单位
        assert_eq!(money_text(&money(UNITS * 3 / 2, "CNY")), "CNY 1.50");
        assert_eq!(money_text(&money(UNITS * 12, "USD")), "USD 12.00");
        // 日元没有小数
        assert_eq!(money_text(&money(UNITS * 30, "JPY")), "JPY 30");
        // 小得显示不出来的，写成「<最小单位」，别写成 0.00
        assert_eq!(money_text(&money(UNITS / 1000, "CNY")), "CNY <0.01");
        assert_eq!(money_text(&money(UNITS / 1000, "JPY")), "JPY <1");
        // 真的是 0 就是 0
        assert_eq!(money_text(&money(0, "CNY")), "CNY 0.00");
    }

    #[test]
    fn 估价说明连输出一起最多多少没有单价就直说() {
        let quote =
            Quote { input: Some(money(UNITS / 10, "CNY")), at_most: Some(money(UNITS / 2, "CNY")), refused: None };
        let text = cost_text(&quote);
        assert!(text.contains("CNY 0.50") && !text.contains("CNY 0.10"), "the cap with the longest output: {text}");
        let text = cost_text(&Quote { at_most: None, ..quote });
        assert!(text.contains("CNY 0.10"), "input only when the output limit is unknown: {text}");
        assert_eq!(cost_text(&Quote::default()), ::djg_l10n::t!("没设单价，不估价"));
    }
}

/// 任务路由在输入框上的样子和行为：任务类型按钮、预览条、标记的作废。
#[cfg(test)]
mod ui_tests {
    use djg_core::{Missing, Outcome, ReasoningEffort, TaskKind};
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    use super::fixture::{World, llama, pro, world};
    use crate::composer::Composer;
    use crate::model::RoutePreview;
    use crate::testkit::{draw, open};

    fn composer(cx: &mut TestAppContext, w: &World) -> (AnyWindowHandle, Entity<Composer>) {
        let model = w.model.clone();
        let (window, view) = open(cx, move |window, cx| cx.new(|cx| Composer::new(model, window, cx)));
        cx.run_until_parked();
        draw(cx, window);
        (window, view)
    }

    fn preview(w: &World, cx: &mut TestAppContext) -> RoutePreview {
        w.model.read_with(cx, |m, _| m.route_preview()).expect("a task kind is marked")
    }

    fn chosen(preview: &RoutePreview) -> djg_core::Choice {
        match &preview.outcome {
            Ok(Outcome::Chosen(choice)) => (**choice).clone(),
            other => panic!("expected a chosen model, got {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn 只有开了总开关又配了规则的任务才能标上(cx: &mut TestAppContext) {
        let w = world(cx);
        let kinds = w.model.read_with(cx, |m, _| m.routable_kinds());
        assert_eq!(kinds, TaskKind::ALL, "all four have a rule");

        // 没有规则的任务类型标不上
        w.configure(cx, |c| {
            let rules = c.routing.rules.iter().filter(|r| r.kind != TaskKind::Review).cloned().collect();
            c.routing = c.routing.updated(true, rules);
        });
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Review), cx));
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), None);
        assert_eq!(w.model.read_with(cx, |m, _| m.routable_kinds().len()), 3);
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), Some(TaskKind::Plan));

        // 总开关一关，标记作废、按钮也没有了；打开后标记不会自己回来
        w.configure(cx, |c| c.routing = c.routing.updated(false, c.routing.rules.clone()));
        assert_eq!(w.model.read_with(cx, |m, _| (m.route_marked(), m.routable_kinds().len())), (None, 0));
        assert!(w.model.read_with(cx, |m, _| m.route_preview()).is_none());
        let (window, _) = composer(cx, &w);
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn 预览说明选了谁跳过了谁设置变了立刻跟着变(cx: &mut TestAppContext) {
        let w = world(cx);
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        let first = chosen(&preview(&w, cx));
        assert_eq!((first.model.clone(), first.index), (pro(), 0));
        assert_eq!(first.reasoning_effort, Some(ReasoningEffort::Max));
        assert!(first.skipped.is_empty() && !first.recipient_changes);
        assert_eq!(first.revision, 1);

        // 同样的会话和设置，再取一次是同一个结果（读的是缓存，也不会变）
        assert_eq!(chosen(&preview(&w, cx)).model, pro());

        // 在设置里把它标成不支持工具：预览立刻换成下一个候选，并写明跳过了谁、缺什么
        let mut models = w.core.config.effective_entry("deepseek").unwrap().models;
        models.iter_mut().filter(|m| m.id == "deepseek-v4-pro").for_each(|m| m.tools = false);
        w.configure(cx, |c| c.providers.entry("deepseek".into()).or_default().models = models);
        let second = chosen(&preview(&w, cx));
        assert_eq!((second.model.clone(), second.index), (llama(), 1));
        assert_eq!(second.skipped.len(), 1);
        assert_eq!(second.skipped[0].model, pro());
        assert_eq!(second.skipped[0].missing, [Missing::Tools]);
        let (window, _) = composer(cx, &w);
        draw(cx, window);
    }
}
