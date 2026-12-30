//! 对话底部的指标栏：生成速度、轮次与步数、token 用量、缓存命中率、上下文占比。
//! 每一项点开，在它上方弹出详情：曲线、统计与说明。

use chrono::Utc;
use djg_core::transcript::{LiveSpeed, SpeedStats, StepStat, TurnStat};
use djg_core::{AgentStatus, Usage};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::chart::AreaChart;
use gpui_kit::component::popover::Popover;

use crate::kit::{self, dot, hint, note, tag};
use crate::model::{Model, SessionView};
use crate::prelude::*;
use crate::rows::COLUMN;
use crate::theme::{Tone, tone_solid};

/// 曲线最多画最近多少步。
const MAX_POINTS: usize = 48;
/// 步数表里列出最近多少轮。
const MAX_TURNS: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Metric {
    Speed,
    Steps,
    Tokens,
    Cache,
    Context,
}

impl Metric {
    const ALL: [Metric; 5] = [Metric::Speed, Metric::Steps, Metric::Tokens, Metric::Cache, Metric::Context];

    fn key(self) -> &'static str {
        match self {
            Metric::Speed => "speed",
            Metric::Steps => "steps",
            Metric::Tokens => "tokens",
            Metric::Cache => "cache",
            Metric::Context => "context",
        }
    }

    fn icon(self) -> IconName {
        match self {
            Metric::Speed => IconName::Zap,
            Metric::Steps => IconName::Layers,
            Metric::Tokens => IconName::Coins,
            Metric::Cache => IconName::Database,
            Metric::Context => IconName::Gauge,
        }
    }

    fn title(self) -> &'static str {
        match self {
            Metric::Speed => ::djg_l10n::t!("生成速度"),
            Metric::Steps => ::djg_l10n::t!("轮次与步数"),
            Metric::Tokens => ::djg_l10n::t!("Token 用量"),
            Metric::Cache => ::djg_l10n::t!("缓存命中率"),
            Metric::Context => ::djg_l10n::t!("上下文"),
        }
    }

    fn width(self) -> f32 {
        match self {
            Metric::Steps => 440.,
            _ => 400.,
        }
    }
}

/// 这个对话此刻的各项数字：栏上的小字和每个详情都从这里取。
struct Facts<'a> {
    view: &'a SessionView,
    status: AgentStatus,
    busy: bool,
    speed: Option<SpeedStats>,
    live: Option<LiveSpeed>,
    /// 对话自己的用量。
    own: Usage,
    /// 它名下子 Agent 的用量，以及这些子 Agent 的会话数与步数。
    sub: Usage,
    sub_sessions: usize,
    sub_steps: usize,
    context_used: Option<u64>,
    context_window: u64,
    threshold: f32,
    auto_compact: bool,
}

impl<'a> Facts<'a> {
    fn of(m: &'a Model, view: &'a SessionView) -> Self {
        let t = &view.transcript;
        let mut sub = Usage::default();
        let (mut sub_sessions, mut sub_steps) = (0, 0);
        for child in m.family_views(&view.meta.id) {
            sub.add(&child.transcript.total_usage);
            sub_sessions += 1;
            sub_steps += child.transcript.steps.len();
        }
        let h = &m.core.harness;
        let budget = h.resolve_model(&view.meta).map(|model| {
            h.session(&view.meta.id).map_or_else(
                |_| h.context_budget(&view.meta, &model),
                |session| h.session_context_budget(&session, &model).0,
            )
        });
        Self {
            view,
            status: m.status(&view.meta.id),
            busy: m.is_busy(&view.meta.id),
            speed: t.speed_stats(),
            live: t.live_speed,
            own: t.total_usage,
            sub,
            sub_sessions,
            sub_steps,
            context_used: t.context_tokens,
            context_window: m.context_window(&view.meta),
            threshold: budget.map_or(h.settings().compaction_threshold, |b| b.budget as f32 / b.window.max(1) as f32),
            auto_compact: h.settings_for(&view.meta).auto_compact,
        }
    }

    /// 整个对话用掉的 token：输入 + 输出，含子 Agent。
    fn total(&self) -> u64 {
        self.own.input_tokens + self.own.output_tokens + self.sub.input_tokens + self.sub.output_tokens
    }

    /// 输入里命中缓存的比例；还没有输入时没有。
    fn cache_ratio(&self) -> Option<f32> {
        (self.own.input_tokens > 0 && self.own.knows_cache_hit()).then(|| self.own.cache_hit_ratio())
    }

    fn context_ratio(&self) -> Option<f32> {
        self.context_used.map(|u| (u as f32 / self.context_window.max(1) as f32).clamp(0., 1.))
    }

    fn context_tone(&self) -> Tone {
        match self.context_ratio() {
            Some(r) if r > 0.85 => Tone::Bad,
            Some(r) if r > 0.65 => Tone::Warn,
            _ => Tone::Quiet,
        }
    }

    /// 栏上这一项的小字，和它的语气（决定颜色）。
    fn chip(&self, metric: Metric) -> (String, Tone) {
        let t = &self.view.transcript;
        match metric {
            Metric::Speed => match (self.live, self.speed) {
                (Some(l), _) => (format!("{} t/s", rate(l.tps)), Tone::Info),
                (None, Some(s)) => (format!("{} t/s", rate(s.last)), Tone::Quiet),
                _ if self.status == AgentStatus::Thinking => ("… t/s".to_string(), Tone::Quiet),
                _ => ("– t/s".to_string(), Tone::Quiet),
            },
            Metric::Steps => (::djg_l10n::t!("{} 轮 · {} 步", t.turns.len(), t.steps.len()), Tone::Quiet),
            Metric::Tokens => (format!("{} tokens", kit::tokens(self.total())), Tone::Quiet),
            Metric::Cache => match self.cache_ratio() {
                Some(r) => (::djg_l10n::t!("缓存 {p0}%"; p0: format!("{0:.0}", r * 100.)), Tone::Quiet),
                None if self.own.input_tokens > 0 => (::djg_l10n::t!("缓存未提供").into(), Tone::Quiet),
                None => (::djg_l10n::t!("缓存 –").to_string(), Tone::Quiet),
            },
            Metric::Context => match self.context_ratio() {
                Some(r) => (::djg_l10n::t!("上下文 {p0}%"; p0: format!("{0:.0}", r * 100.)), self.context_tone()),
                None => (::djg_l10n::t!("上下文 –").to_string(), Tone::Quiet),
            },
        }
    }
}

/// 速度的写法：100 以上不要小数。
fn rate(v: f32) -> String {
    if v >= 100. { format!("{v:.0}") } else { format!("{v:.1}") }
}

// ---- 栏 ---------------------------------------------------------------------------------------

pub struct MetricsBar {
    model: Entity<Model>,
    /// 与 `Metric::ALL` 一一对应的详情。
    panels: Vec<Entity<MetricPanel>>,
    _observe: Vec<Subscription>,
}

impl MetricsBar {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let panels =
            Metric::ALL.iter().map(|&metric| cx.new(|cx| MetricPanel::new(model.clone(), metric, cx))).collect();
        let pulse = model.read(cx).stream_pulse.clone();
        let observe = vec![cx.observe(&model, |_, _, cx| cx.notify()), cx.observe(&pulse, |_, _, cx| cx.notify())];
        Self { model, panels, _observe: observe }
    }
}

impl Render for MetricsBar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (muted, primary, dark) = {
            let theme = cx.theme();
            (theme.muted_foreground, theme.primary, theme.is_dark())
        };
        let disclaimer = div()
            .min_w_0()
            .truncate()
            .text_xs()
            .text_color(muted)
            .child(::djg_l10n::t!("AI 会出错，重要改动先看一眼，别变大后果。"));

        let m = self.model.read(cx);
        let Some(view) = m.current() else {
            return h_flex().w_full().max_w(px(COLUMN)).justify_center().child(disclaimer);
        };
        let facts = Facts::of(m, view);
        let chips = Metric::ALL.iter().zip(&self.panels).map(|(&metric, panel)| {
            let (text, tone) = facts.chip(metric);
            let color = match tone {
                Tone::Quiet => muted,
                Tone::Info => primary,
                tone => tone_solid(tone, dark),
            };
            let trigger = Button::new(SharedString::from(format!("metric-{}", metric.key())))
                .ghost()
                .xsmall()
                .icon(metric.icon())
                .label(text)
                .text_color(color);
            let panel = panel.clone();
            Popover::new(SharedString::from(format!("metric-pop-{}", metric.key())))
                .anchor(Anchor::BottomLeft)
                .appearance(true)
                .p_4()
                .w(px(metric.width()))
                .trigger(trigger)
                .content(move |_, _, _| panel.clone())
        });

        let open_monitor = {
            let model = self.model.clone();
            Button::new("metric-open-monitor")
                .ghost()
                .xsmall()
                .icon(IconName::Activity)
                .label(::djg_l10n::t!("运行监控"))
                .on_click(move |_, _, cx| {
                    model.update(cx, |m, cx| m.open_harness_monitor(None, cx));
                })
        };

        h_flex()
            .w_full()
            .max_w(px(COLUMN))
            .px_1()
            .gap_3()
            .items_center()
            .child(h_flex().flex_shrink_0().gap_0p5().children(chips).child(open_monitor))
            .child(div().flex_1().min_w_0().flex().justify_end().child(disclaimer))
    }
}

// ---- 详情 -------------------------------------------------------------------------------------

struct MetricPanel {
    model: Entity<Model>,
    metric: Metric,
    _observe: Vec<Subscription>,
}

impl MetricPanel {
    fn new(model: Entity<Model>, metric: Metric, cx: &mut Context<Self>) -> Self {
        let pulse = model.read(cx).stream_pulse.clone();
        let observe = vec![cx.observe(&model, |_, _, cx| cx.notify()), cx.observe(&pulse, |_, _, cx| cx.notify())];
        Self { model, metric, _observe: observe }
    }
}

impl Render for MetricPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.model.read(cx);
        let Some(view) = m.current() else { return div().into_any_element() };
        let facts = Facts::of(m, view);
        let body = match self.metric {
            Metric::Speed => speed_panel(&facts, cx),
            Metric::Steps => steps_panel(&facts, cx),
            Metric::Tokens => tokens_panel(&facts, cx),
            Metric::Cache => cache_panel(&facts, cx),
            Metric::Context => context_panel(&facts, &self.model, cx),
        };
        v_flex().w_full().gap_3().child(heading(self.metric, cx)).child(body).into_any_element()
    }
}

fn heading(metric: Metric, cx: &App) -> Div {
    h_flex()
        .gap_2()
        .items_center()
        .child(Icon::new(metric.icon()).size_4().text_color(cx.theme().muted_foreground))
        .child(div().text_sm().font_semibold().child(metric.title()))
}

/// 一个大数字，后面跟单位或一句话。
fn big(value: impl Into<SharedString>, caption: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .gap_2()
        .items_baseline()
        .child(div().text_size(px(30.)).line_height(relative(1.1)).font_semibold().child(value.into()))
        .child(div().min_w_0().text_sm().text_color(cx.theme().muted_foreground).child(caption.into()))
}

/// 一行「名字 — 值」，名字前面带一个色点：和堆叠条上的颜色对得上。
fn legend(color: Hsla, name: impl Into<SharedString>, value: impl Into<SharedString>, cx: &App) -> Div {
    h_flex()
        .gap_3()
        .items_center()
        .justify_between()
        .text_sm()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .child(dot(color))
                .child(div().text_color(cx.theme().muted_foreground).child(name.into())),
        )
        .child(div().text_right().child(value.into()))
}

/// 两列的小统计：上面名字，下面数字。
fn stat_grid(cells: Vec<(&'static str, String)>, cx: &App) -> Div {
    let muted = cx.theme().muted_foreground;
    v_flex().gap_2().children(cells.chunks(2).map(|row| {
        h_flex().gap_3().children(row.iter().map(|(name, value)| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_xs().text_color(muted).child(*name))
                .child(div().text_sm().font_medium().truncate().child(value.clone()))
        }))
    }))
}

fn footnote(lines: &[String], cx: &App) -> Div {
    v_flex().gap_1().children(lines.iter().map(|l| note(l.clone(), cx)))
}

/// 一段按比例横着排的色条。
fn stacked_bar(parts: &[(Hsla, f32)], cx: &App) -> Div {
    h_flex()
        .w_full()
        .h(px(8.))
        .rounded_full()
        .overflow_hidden()
        .bg(cx.theme().muted)
        .children(parts.iter().map(|(color, share)| div().h_full().w(relative(share.clamp(0., 1.))).bg(*color)))
}

#[derive(Clone)]
struct Point {
    x: SharedString,
    title: SharedString,
    y: f64,
}

/// 把一个数写成文字。
type Fmt = fn(f64) -> String;

/// 一条面积曲线。`domain` 把纵轴钉在固定范围，`lines` 是画虚线的参考值，
/// `axis` 是纵轴刻度的写法，`tip` 是悬停时数值的写法。
fn trend(
    id: &'static str,
    points: Vec<Point>,
    domain: (f64, f64),
    lines: &[f64],
    name: &'static str,
    (axis, tip): (Fmt, Fmt),
    cx: &App,
) -> AnyElement {
    let color = cx.theme().primary;
    let every = (points.len() / 6).max(1);
    let mut chart = AreaChart::new(points)
        .id(id)
        .x(|p: &Point| p.x.clone())
        .y(|p: &Point| p.y)
        .stroke(color)
        .fill(color.opacity(0.16))
        .name(name)
        .linear()
        .tick_margin(every)
        .y_axis(true)
        .y_tick_count(3)
        .y_padding(0., 0.)
        .y_domain(domain.0, domain.1)
        .y_tick_format(axis)
        .tooltip_title(|p| p.title.clone())
        .tooltip_value(move |_, _, v| tip(v).into());
    for line in lines {
        chart = chart.reference_line(*line);
    }
    div().w_full().h(px(132.)).child(chart).into_any_element()
}

/// 纵轴上的 token 数：50K、1M，不带多余的小数
fn axis_tokens(v: f64) -> String {
    kit::tokens(v.round().max(0.) as u64)
}

/// 把最大值向上取到「整」一点的数（1、2、2.5、5 乘以十的幂），纵轴的刻度才好读。
fn nice_ceil(max: f64) -> f64 {
    if max <= 0. {
        return 1.;
    }
    let pow = 10f64.powf(max.log10().floor());
    [1., 2., 2.5, 5., 10.].iter().map(|m| m * pow).find(|n| *n >= max).unwrap_or(10. * pow)
}

/// 曲线画不出来时（一两个点）占位的那句话。
fn too_few(text: &str, cx: &App) -> AnyElement {
    div()
        .w_full()
        .h(px(60.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(8.))
        .bg(cx.theme().muted.opacity(0.5))
        .child(hint(text.to_string(), cx))
        .into_any_element()
}

/// 最近 `MAX_POINTS` 步里给得出值的那些，连同它们是第几步。
fn recent_steps<T>(steps: &[StepStat], pick: impl Fn(&StepStat) -> Option<T>) -> Vec<(usize, &StepStat, T)> {
    let all: Vec<_> = steps.iter().enumerate().filter_map(|(i, s)| pick(s).map(|v| (i + 1, s, v))).collect();
    let skip = all.len().saturating_sub(MAX_POINTS);
    all.into_iter().skip(skip).collect()
}

fn step_point(n: usize, s: &StepStat, y: f64) -> Point {
    Point { x: n.to_string().into(), title: ::djg_l10n::t!("第 {n} 步 · 第 {} 轮", s.turn; n: n).into(), y }
}

// ---- 速度 -------------------------------------------------------------------------------------

fn speed_panel(f: &Facts, cx: &App) -> Div {
    let steps = &f.view.transcript.steps;
    let (value, caption, live) = match (f.live, f.speed) {
        (Some(l), _) => (rate(l.tps), ::djg_l10n::t!("tokens/秒 · 正在生成").to_string(), true),
        (None, Some(s)) => (rate(s.last), ::djg_l10n::t!("tokens/秒 · 上一步").to_string(), false),
        _ if f.status == AgentStatus::Thinking => {
            ("—".to_string(), ::djg_l10n::t!("等模型吐出第一个字…").to_string(), false)
        }
        _ => ("—".to_string(), ::djg_l10n::t!("还没有速度记录").to_string(), false),
    };

    let mut points: Vec<Point> =
        recent_steps(steps, |s| s.tps()).into_iter().map(|(n, s, tps)| step_point(n, s, tps as f64)).collect();
    if let Some(l) = f.live {
        points.push(Point {
            x: ::djg_l10n::t!("现在").into(),
            title: ::djg_l10n::t!("正在生成（估算）").into(),
            y: l.tps as f64,
        });
    }
    let chart = if points.len() >= 2 {
        let avg = f.speed.map(|s| s.avg as f64);
        let top = nice_ceil(points.iter().map(|p| p.y).fold(0., f64::max));
        trend(
            "metric-speed-chart",
            points,
            (0., top),
            avg.as_slice(),
            ::djg_l10n::t!("速度"),
            (|v| format!("{v:.0}"), |v| format!("{} t/s", rate(v as f32))),
            cx,
        )
    } else {
        too_few(::djg_l10n::t!("至少完成两步才画得出曲线"), cx)
    };

    let stats = f.speed.map(|s| {
        stat_grid(
            vec![
                (::djg_l10n::t!("平均速度"), format!("{} t/s", rate(s.avg))),
                (::djg_l10n::t!("中位数"), format!("{} t/s", rate(s.median))),
                (::djg_l10n::t!("最快"), format!("{} t/s", rate(s.max))),
                (::djg_l10n::t!("最慢"), format!("{} t/s", rate(s.min))),
                (::djg_l10n::t!("首字延迟（平均）"), kit::duration_ms(s.ttft_avg_ms as u64)),
                (
                    ::djg_l10n::t!("生成用时"),
                    format!("{} · {} tokens", kit::duration_ms(s.gen_ms), kit::tokens(s.tokens)),
                ),
            ],
            cx,
        )
    });

    let measured = f.speed.map_or(0, |s| s.measured);
    let mut lines = vec![
        ::djg_l10n::t!("速度 = 输出 token ÷ 生成用时（从第一个字出来到最后一个字）。首字之前的等待和工具执行不算在内；太短的一步不统计，目前 {measured} / {} 步有记录。",
        steps.len()
    ; measured: measured),
    ];
    if live {
        lines.push(
            ::djg_l10n::t!("正在生成时的数字是按文本估算的实时值，这一步结束后以服务商回报的用量为准。").to_string(),
        );
    }

    v_flex().gap_3().child(big(value, caption, cx)).child(chart).children(stats).child(footnote(&lines, cx))
}

// ---- 轮次与步数 -------------------------------------------------------------------------------

fn steps_panel(f: &Facts, cx: &App) -> Div {
    let t = &f.view.transcript;
    let (turns, steps) = (t.turns.len(), t.steps.len());
    let now = Utc::now();
    let running = f.busy.then(|| t.turns.last()).flatten();
    let caption = running.map(|turn| {
        ::djg_l10n::t!(
            "正在进行第 {} 轮：已 {} 步 · 用时 {}",
            turn.index,
            turn.steps,
            kit::duration_ms((now - turn.started).num_milliseconds().max(0) as u64)
        )
    });

    let mut cells = vec![
        (
            ::djg_l10n::t!("平均每轮"),
            if turns > 0 {
                ::djg_l10n::t!("{p0} 步"; p0: format!("{0:.1}", steps as f32 / turns as f32))
            } else {
                "—".to_string()
            },
        ),
        (::djg_l10n::t!("工具调用"), ::djg_l10n::t!("{} 次", t.tool_call_count())),
    ];
    if f.sub_sessions > 0 {
        cells.push((::djg_l10n::t!("子任务"), ::djg_l10n::t!("{} 个 · {} 步", f.sub_sessions, f.sub_steps)));
    }
    if t.compaction_count() > 0 {
        cells.push((::djg_l10n::t!("上下文压缩"), ::djg_l10n::t!("{} 次", t.compaction_count())));
    }

    let rows = t
        .turns
        .iter()
        .rev()
        .take(MAX_TURNS)
        .map(|turn| turn_row(turn, running.is_some_and(|r| r.index == turn.index), cx));
    let older = turns.saturating_sub(MAX_TURNS);

    v_flex()
        .gap_3()
        .child(big(::djg_l10n::t!("{turns} 轮 · {steps} 步"; turns: turns, steps: steps), "", cx))
        .children(caption.map(|c| hint(c, cx)))
        .child(stat_grid(cells, cx))
        .when(turns > 0, |this| {
            this.child(
                v_flex()
                    .gap_2()
                    .child(div().text_xs().text_color(cx.theme().muted_foreground).child(::djg_l10n::t!("最近的几轮")))
                    .child(v_flex().gap_2p5().children(rows))
                    .when(older > 0, |this| this.child(note(::djg_l10n::t!("还有更早的 {older} 轮没有列出"; older: older), cx))),
            )
        })
        .child(footnote(
            &[::djg_l10n::t!("一轮 = 一条消息（你发的，或后台任务完成后系统代发的）从开始处理到处理完；一步 = 一次模型调用，调用工具之后接着想，算新的一步。").to_string()],
            cx,
        ))
}

fn turn_row(turn: &TurnStat, running: bool, cx: &App) -> Div {
    let theme = cx.theme();
    let span = if running {
        (Utc::now() - turn.started).num_milliseconds()
    } else {
        (turn.ended - turn.started).num_milliseconds()
    };
    let mut detail = ::djg_l10n::t!(
        "{} 步 · 工具 {} 次 · {} tokens",
        turn.steps,
        turn.tool_calls,
        kit::tokens(turn.usage.input_tokens + turn.usage.output_tokens)
    );
    if span > 0 {
        detail.push_str(&format!(" · {}", kit::duration_ms(span as u64)));
    }
    if running {
        detail.push_str(::djg_l10n::t!("（进行中）"));
    }
    let preview =
        if turn.preview.is_empty() { ::djg_l10n::t!("（空消息）").to_string() } else { turn.preview.clone() };
    h_flex()
        .gap_2()
        .items_start()
        .child(
            div()
                .flex_shrink_0()
                .w(px(20.))
                .text_xs()
                .text_color(theme.muted_foreground)
                .pt(px(1.))
                .child(turn.index.to_string()),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .when(turn.injected, |this| this.child(tag(Tone::Quiet, ::djg_l10n::t!("系统"), cx)))
                        .child(div().min_w_0().truncate().text_sm().child(preview)),
                )
                .child(note(detail, cx)),
        )
}

// ---- Token 用量 -------------------------------------------------------------------------------

fn tokens_panel(f: &Facts, cx: &App) -> Div {
    let theme = cx.theme();
    let u = f.own;
    let sub_total = f.sub.input_tokens + f.sub.output_tokens;
    let own_total = u.input_tokens + u.output_tokens;
    let total = f.total();
    let hit = u.cache_read_tokens.min(u.input_tokens);
    let miss = u.input_tokens - hit;

    // 绿：命中缓存的输入（便宜）；灰：没命中的输入；蓝：输出；黄：子任务
    let dark = theme.is_dark();
    let (c_hit, c_miss, c_out, c_sub) = (
        tone_solid(Tone::Good, dark),
        theme.muted_foreground.opacity(0.5),
        theme.primary,
        tone_solid(Tone::Warn, dark),
    );
    let share = |n: u64| if total == 0 { 0. } else { n as f32 / total as f32 };
    let bar = stacked_bar(
        &[(c_hit, share(hit)), (c_miss, share(miss)), (c_out, share(u.output_tokens)), (c_sub, share(sub_total))],
        cx,
    );

    let steps = f.view.transcript.steps.len().max(1) as u64;
    let biggest = f.view.transcript.steps.iter().filter_map(|s| s.usage).map(|u| u.input_tokens).max().unwrap_or(0);

    v_flex()
        .gap_3()
        .child(big(kit::tokens(total), ::djg_l10n::t!("tokens · 输入 + 输出"), cx))
        .child(bar)
        .child(
            v_flex()
                .gap_1p5()
                .child(legend(c_hit, ::djg_l10n::t!("输入 · 命中缓存"), kit::tokens(hit), cx))
                .child(legend(c_miss, ::djg_l10n::t!("输入 · 未命中"), kit::tokens(miss), cx))
                .child(legend(
                    c_out,
                    ::djg_l10n::t!("输出"),
                    if u.reasoning_tokens > 0 {
                        ::djg_l10n::t!(
                            "{}（其中思考 {}）",
                            kit::tokens(u.output_tokens),
                            kit::tokens(u.reasoning_tokens)
                        )
                    } else {
                        kit::tokens(u.output_tokens)
                    },
                    cx,
                ))
                .when(f.sub_sessions > 0, |this| {
                    this.child(legend(
                        c_sub,
                        ::djg_l10n::t!("子任务（{} 个）", f.sub_sessions),
                        kit::tokens(sub_total),
                        cx,
                    ))
                }),
        )
        .child(stat_grid(
            {
                let mut cells = vec![
                    (::djg_l10n::t!("平均每步输入"), kit::tokens(u.input_tokens / steps)),
                    (::djg_l10n::t!("平均每步输出"), kit::tokens(u.output_tokens / steps)),
                    (::djg_l10n::t!("单步最大输入"), kit::tokens(biggest)),
                ];
                if f.sub_sessions > 0 {
                    cells.push((::djg_l10n::t!("对话自己"), kit::tokens(own_total)));
                }
                cells
            },
            cx,
        ))
        .child(footnote(
            &[
                ::djg_l10n::t!(
                    "每一步都会把整个对话重新发给模型，所以累计的输入远大于上下文的大小；命中缓存的部分通常更便宜。"
                )
                .to_string(),
                ::djg_l10n::t!("子任务（子 Agent）用掉的 token 也算在总数里。").to_string(),
            ],
            cx,
        ))
}

// ---- 缓存命中率 -------------------------------------------------------------------------------

fn cache_panel(f: &Facts, cx: &App) -> Div {
    let steps = &f.view.transcript.steps;
    let u = f.own;
    let hit = u.cache_read_tokens.min(u.input_tokens);

    let (value, caption) = match f.cache_ratio() {
        Some(r) => (
            format!("{:.1}%", r * 100.),
            ::djg_l10n::t!("{} / {} 输入 token 命中", kit::tokens(hit), kit::tokens(u.input_tokens)),
        ),
        None if u.input_tokens > 0 => ("—".to_string(), ::djg_l10n::t!("服务商未提供缓存用量").into()),
        None => ("—".to_string(), ::djg_l10n::t!("还没有调用过模型").to_string()),
    };

    let points: Vec<Point> = recent_steps(steps, |s| s.cache_hit())
        .into_iter()
        .map(|(n, s, r)| step_point(n, s, (r * 100.) as f64))
        .collect();
    let chart = if points.len() >= 2 {
        let overall = f.cache_ratio().map(|r| (r * 100.) as f64);
        trend(
            "metric-cache-chart",
            points,
            (0., 100.),
            overall.as_slice(),
            ::djg_l10n::t!("命中率"),
            (|v| format!("{v:.0}%"), |v| format!("{v:.0}%")),
            cx,
        )
    } else {
        too_few(::djg_l10n::t!("至少完成两步才画得出曲线"), cx)
    };

    let last = steps.iter().rev().find_map(|s| s.cache_hit());
    let mut cells = vec![
        (::djg_l10n::t!("最近一步"), last.map_or("—".to_string(), |r| format!("{:.0}%", r * 100.))),
        (::djg_l10n::t!("未命中的输入"), kit::tokens(u.input_tokens - hit)),
    ];
    if u.cache_write_tokens > 0 {
        cells.push((::djg_l10n::t!("写入缓存"), kit::tokens(u.cache_write_tokens)));
    }

    v_flex().gap_3().child(big(value, caption, cx)).child(chart).child(stat_grid(cells, cx)).child(footnote(
        &[
            ::djg_l10n::t!("输入里被服务商缓存命中的比例。命中的部分通常更便宜、响应更快；系统提示和前面的消息保持不变，才容易命中。")
                .to_string(),
            ::djg_l10n::t!("没有缓存数据时显示未提供。虚线是整个对话的平均值。").to_string(),
        ],
        cx,
    ))
}

// ---- 上下文 -----------------------------------------------------------------------------------

fn context_panel(f: &Facts, model: &Entity<Model>, cx: &App) -> Div {
    let theme = cx.theme();
    let dark = theme.is_dark();
    let t = &f.view.transcript;
    let window = f.context_window;
    let ratio = f.context_ratio();

    let (value, caption) = match (ratio, f.context_used) {
        (Some(r), Some(used)) => {
            (format!("{:.0}%", r * 100.), format!("{} / {}", kit::tokens(used), kit::tokens(window)))
        }
        _ => ("—".to_string(), ::djg_l10n::t!("窗口 {}", kit::tokens(window))),
    };

    let tone = match f.context_tone() {
        Tone::Quiet => Tone::Info,
        tone => tone,
    };
    let bar = div()
        .relative()
        .w_full()
        .h(px(8.))
        .rounded_full()
        .overflow_hidden()
        .bg(theme.muted)
        .child(div().h_full().w(relative(ratio.map_or(0., |r| r.max(0.01)))).rounded_full().bg(tone_solid(tone, dark)))
        .when(f.auto_compact, |bar| {
            bar.child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(relative(f.threshold.clamp(0., 1.)))
                    .w(px(2.))
                    .bg(theme.foreground.opacity(0.55)),
            )
        });

    let points: Vec<Point> =
        recent_steps(&t.steps, |s| s.context()).into_iter().map(|(n, s, used)| step_point(n, s, used as f64)).collect();
    let chart = if points.len() >= 2 {
        // 窗口很大（动辄 100 万）时，把纵轴拉到窗口那么高，曲线就贴在底下看不出变化：只拉到数据高度的一点点上面；
        // 阈值线落在范围外就不画，上面的进度条已经说明了离阈值多远
        let limit = window as f64 * f.threshold as f64;
        let top = nice_ceil(points.iter().map(|p| p.y).fold(0., f64::max) * 1.1).min(window as f64);
        trend(
            "metric-context-chart",
            points,
            (0., top),
            &[limit],
            ::djg_l10n::t!("上下文"),
            (axis_tokens, |v| kit::tokens(v as u64)),
            cx,
        )
    } else {
        too_few(::djg_l10n::t!("至少完成两步才画得出曲线"), cx)
    };

    let limit = (window as f64 * f.threshold as f64) as u64;
    let mut cells = vec![
        (::djg_l10n::t!("模型窗口"), kit::tokens(window)),
        (
            ::djg_l10n::t!("距自动压缩"),
            match f.context_used {
                _ if !f.auto_compact => ::djg_l10n::t!("已关闭").into(),
                Some(used) if used < limit => ::djg_l10n::t!("还剩约 {}", kit::tokens(limit - used)),
                Some(_) => ::djg_l10n::t!("已到阈值").to_string(),
                None => "—".to_string(),
            },
        ),
    ];
    let compactions = t.compaction_count();
    cells.push((::djg_l10n::t!("已压缩"), ::djg_l10n::t!("{compactions} 次"; compactions: compactions)));
    if let Some((before, after)) = t.items.iter().rev().find_map(|i| match i {
        djg_core::transcript::Item::Compaction { tokens_before, tokens_after, .. } => {
            Some((*tokens_before, *tokens_after))
        }
        _ => None,
    }) {
        cells.push((::djg_l10n::t!("上次压缩前"), kit::tokens(before)));
        if let Some(after) = after {
            cells.push((::djg_l10n::t!("上次压缩后"), kit::tokens(after)));
        }
    }

    let compact = {
        let (model, id) = (model.clone(), f.view.meta.id.clone());
        Button::new("metric-compact")
            .xsmall()
            .outline()
            .label(::djg_l10n::t!("压缩上下文"))
            .tooltip(::djg_l10n::t!("把较早的对话浓缩成摘要，腾出上下文"))
            .disabled(f.busy)
            .on_click(move |_, window, cx| {
                if let Err(e) = model.update(cx, |m, cx| m.compact(&id, cx)) {
                    kit::warn(window, cx, e);
                }
            })
    };

    let manage = {
        let (model, id) = (model.clone(), f.view.meta.id.clone());
        let workspace = f.view.meta.workspace.clone();
        Button::new("metric-context-manage")
            .xsmall()
            .outline()
            .label(::djg_l10n::t!("管理上下文…"))
            .tooltip(::djg_l10n::t!("看下一次请求带上什么、各占多少，固定文件，排除不想让模型看到的内容"))
            .on_click(move |_, window, cx| {
                crate::context_manager::open(model.clone(), workspace.clone(), Some(id.clone()), window, cx)
            })
    };

    let mut notes = vec![
        ::djg_l10n::t!("上下文 = 最近一次调用时的输入 + 输出，也就是下一次要带上的对话规模。超过 {p0}%（竖线处）会自动压缩较早的对话。"; p0: format!("{0:.0}", f.threshold * 100.)),
    ];
    if f.context_used.is_none() {
        notes.push(::djg_l10n::t!("刚压缩过，或者还没调用过模型：下一次调用后恢复数字。").to_string());
    }

    v_flex()
        .gap_3()
        .child(big(value, caption, cx))
        .child(bar)
        .child(chart)
        .child(stat_grid(cells, cx))
        .child(footnote(&notes, cx))
        .child(h_flex().gap_2().child(compact).child(manage))
}

#[cfg(test)]
mod metrics_extra_tests {
    use std::collections::HashSet;

    use chrono::Utc;
    use djg_core::Usage;
    use djg_core::transcript::StepStat;

    use super::{MAX_POINTS, Metric, axis_tokens, nice_ceil, rate, recent_steps};

    fn step(seq: u64, input: Option<u64>) -> StepStat {
        StepStat {
            seq,
            ts: Utc::now(),
            turn: ((seq - 1) / 4 + 1) as u32,
            usage: input.map(|input| Usage { input_tokens: input, output_tokens: 3, ..Usage::default() }),
            timing: None,
            tool_calls: 0,
            finish: Default::default(),
        }
    }

    #[test]
    fn rate_formats_precision_by_magnitude() {
        assert_eq!(rate(0.0), "0.0");
        assert_eq!(rate(7.25), "7.2");
        assert_eq!(rate(99.94), "99.9");
        assert_eq!(rate(100.0), "100");
        assert_eq!(rate(1234.56), "1235");
    }

    #[test]
    fn nice_ceil_picks_readable_steps_across_magnitudes() {
        for (input, expected) in [
            (-3.0, 1.0),
            (0.0, 1.0),
            (1.0, 1.0),
            (1.01, 2.0),
            (2.5, 2.5),
            (2.500_1, 5.0),
            (5.1, 10.0),
            (12.0, 20.0),
            (0.25, 0.25),
            (0.26, 0.5),
            (999.0, 1000.0),
        ] {
            let got = nice_ceil(input);
            assert!((got - expected).abs() < 1e-9, "nice_ceil({input}) = {got}, expected {expected}");
        }
    }

    #[test]
    fn axis_tokens_rounds_and_clamps_negative_values() {
        assert_eq!(axis_tokens(-10.0), crate::kit::tokens(0));
        assert_eq!(axis_tokens(0.4), crate::kit::tokens(0));
        assert_eq!(axis_tokens(12_500.4), crate::kit::tokens(12_500));
        assert_eq!(axis_tokens(12_500.6), crate::kit::tokens(12_501));
    }

    #[test]
    fn recent_steps_keeps_step_numbers_and_caps_value_count() {
        let steps: Vec<_> = (1..=60).map(|i| step(i, Some(i * 10))).collect();
        let picked = recent_steps(&steps, |s| s.context());
        assert_eq!(picked.len(), MAX_POINTS);
        assert_eq!(picked.first().map(|(n, _, v)| (*n, *v)), Some((13, 133)));
        assert_eq!(picked.last().map(|(n, _, v)| (*n, *v)), Some((60, 603)));
        assert_eq!(picked[0].1.seq, 13);

        let sparse: Vec<_> = (1..=60).map(|i| step(i, (i % 2 == 1).then_some(i))).collect();
        let picked = recent_steps(&sparse, |s| s.context());
        assert_eq!(picked.len(), 30);
        assert!(picked.iter().all(|(n, _, _)| n % 2 == 1));
        assert_eq!(recent_steps(&[], |s| s.context()).len(), 0);
    }

    #[test]
    fn metric_metadata_keys_are_unique_and_widths_match_layout() {
        let keys: HashSet<_> = Metric::ALL.iter().map(|m| m.key()).collect();
        assert_eq!(keys.len(), Metric::ALL.len());
        assert_eq!(Metric::ALL.len(), 5);
        for metric in Metric::ALL {
            assert_eq!(metric.width(), if metric == Metric::Steps { 440.0 } else { 400.0 });
            assert!(!metric.title().is_empty());
        }
    }
}
