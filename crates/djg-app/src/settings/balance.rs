//! 服务商卡片上的「查询余额」与自适应自动刷新。
//!
//! 刷新频率策略（间隔均指距上次刷新完成的间隔）：
//! - 近 1 小时无推理请求：6 小时一次；近 1 小时有请求但近 10 分钟安静：2 小时一次。
//! - 近 10 分钟有请求：按频率分 30 分钟 / 20 分钟 / 10 分钟档，最短不低于 10 分钟。
//! - 首次查询或手动点「查询余额」都会复用上次命中的接口（缓存命中接口时每次只发 1 个请求），并重置冷却计时。
//! - 自动刷新串行执行（同时最多 1 个后台刷新），限流 429 立即退避（30 分钟起翻倍，尊重 Retry-After），可单独开关。

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use djg_plugins::balance::{
    BalanceError, BalanceHint, IDLE_REFRESH_SECS, RelayBalance, RequestActivity, fetch_provider_balance_with_hint,
    format_amount, next_refresh_due_ms, provider_jitter_ms, rate_limit_backoff_ms,
};
use djg_plugins::billing::Filter;

use super::SettingsView;
use crate::kit::{note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

const TICK_SECS: u64 = 60;

enum State {
    Running,
    Done(Result<Box<RelayBalance>, String>),
}

struct PassOutcome {
    id: String,
    activity: RequestActivity,
    snapshot_finished_ms: i64,
    result: Option<Result<RelayBalance, BalanceError>>,
}

#[derive(Clone)]
struct Slot {
    auto: bool,
    hint: Option<BalanceHint>,
    last_finished_ms: i64,
    consecutive_failures: u32,
    rl_strikes: u32,
    rate_limit_until_ms: Option<i64>,
    interval_secs: u64,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            auto: true,
            hint: None,
            last_finished_ms: 0,
            consecutive_failures: 0,
            rl_strikes: 0,
            rate_limit_until_ms: None,
            interval_secs: IDLE_REFRESH_SECS,
        }
    }
}

struct WorkItem {
    id: String,
    provider: djg_core::ProviderConfig,
    hint: Option<BalanceHint>,
    last_finished_ms: i64,
    failures: u32,
    rl_until: Option<i64>,
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn read_activity(wb: &djg_plugins::workbench::Workbench, provider_id: &str, now: i64) -> RequestActivity {
    let count = |from: i64| {
        wb.totals(&Filter {
            provider_id: Some(provider_id.to_string()),
            from_ms: Some(from),
            to_ms: Some(now),
            ..Default::default()
        })
        .map(|t| t.requests)
        .unwrap_or(0)
    };
    RequestActivity { last_10m: count(now - 10 * 60 * 1000), last_1h: count(now - 60 * 60 * 1000) }
}

pub(super) struct BalancePanel {
    model: Entity<Model>,
    states: HashMap<String, State>,
    slots: HashMap<String, Slot>,
    gens: HashMap<String, u64>,
    auto_pass_running: bool,
}

impl BalancePanel {
    pub fn new(model: Entity<Model>, cx: &mut Context<SettingsView>) -> Self {
        // 定时器每次触发只查本地账本计数；首次触发也在 60 秒后，打开设置页不会立即产生网络请求。
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(TICK_SECS)).await;
                if this.update(cx, |this, cx| this.balance.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self { model, states: HashMap::new(), slots: HashMap::new(), gens: HashMap::new(), auto_pass_running: false }
    }

    pub fn button(&self, provider_id: &str, view: &Entity<SettingsView>) -> Button {
        let running = matches!(self.states.get(provider_id), Some(State::Running));
        let id = provider_id.to_string();
        let view = view.clone();
        Button::new(SharedString::from(format!("query-balance-{provider_id}")))
            .small()
            .outline()
            .icon(IconName::Coins)
            .label(::djg_l10n::t!("查询余额"))
            .tooltip(::djg_l10n::t!("用推理 API Key 按常见协议查询余额或用量"))
            .disabled(running)
            .on_click(move |_, _, cx| {
                view.update(cx, |v, cx| v.balance.query(&id, cx));
            })
    }

    fn query(&mut self, id: &str, cx: &mut Context<SettingsView>) {
        if matches!(self.states.get(id), Some(State::Running)) {
            return;
        }
        let (provider, config, wb, runtime) = {
            let m = self.model.read(cx);
            let Some(provider) = m.provider(id).cloned() else {
                self.states.insert(id.to_string(), State::Done(Err(::djg_l10n::t!("找不到这个服务商").to_string())));
                cx.notify();
                return;
            };
            (provider, m.core.config.clone(), m.core.workbench.clone(), m.core.harness.runtime().clone())
        };
        let slot = self.slots.entry(id.to_string()).or_default();
        slot.auto = true;
        slot.rate_limit_until_ms = None;
        let hint = slot.hint.clone();

        let ticket = {
            let entry = self.gens.entry(id.to_string()).or_insert(0);
            *entry += 1;
            *entry
        };
        self.states.insert(id.to_string(), State::Running);
        cx.notify();
        let id = id.to_string();
        cx.spawn(async move |this, cx| {
            let (result, activity, finished_ms) = cx
                .background_executor()
                .spawn(async move {
                    let result = runtime.block_on(fetch_provider_balance_with_hint(config, &provider, hint.as_ref()));
                    let activity = read_activity(&wb, &provider.id, now_ms());
                    (result, activity, now_ms())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.balance.gens.get(&id).copied() != Some(ticket) || this.model.read(cx).provider(&id).is_none() {
                    return;
                }
                this.balance.apply_fetch_outcome(&id, result, activity, finished_ms);
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_fetch_outcome(
        &mut self,
        id: &str,
        result: Result<RelayBalance, BalanceError>,
        activity: RequestActivity,
        finished_ms: i64,
    ) {
        let slot = self.slots.entry(id.to_string()).or_default();
        slot.last_finished_ms = finished_ms;
        match &result {
            Ok(b) => {
                if b.source_hint.is_some() {
                    slot.hint = b.source_hint.clone();
                }
                slot.consecutive_failures = 0;
                slot.rl_strikes = 0;
                slot.rate_limit_until_ms = None;
            }
            Err(e) => {
                slot.consecutive_failures = slot.consecutive_failures.saturating_add(1);
                if e.rate_limited {
                    slot.rl_strikes = slot.rl_strikes.saturating_add(1);
                    slot.rate_limit_until_ms =
                        Some(finished_ms.saturating_add(rate_limit_backoff_ms(slot.rl_strikes, e.retry_after_secs)));
                }
            }
        }
        let due = next_refresh_due_ms(
            finished_ms,
            activity,
            slot.consecutive_failures,
            slot.rate_limit_until_ms,
            provider_jitter_ms(id),
        );
        slot.interval_secs = ((due - finished_ms).max(60_000) as u64) / 1000;
        self.states.insert(
            id.to_string(),
            match result {
                Ok(b) => State::Done(Ok(Box::new(b))),
                Err(e) => State::Done(Err(e.message)),
            },
        );
    }

    fn tick(&mut self, cx: &mut Context<SettingsView>) {
        if self.auto_pass_running {
            return;
        }
        self.slots.retain(|id, _| self.model.read(cx).provider(id).is_some());
        let items: Vec<WorkItem> = self
            .slots
            .iter()
            .filter(|(id, slot)| slot.auto && !matches!(self.states.get(id.as_str()), Some(State::Running)))
            .filter_map(|(id, slot)| {
                let provider = self.model.read(cx).provider(id)?.clone();
                Some(WorkItem {
                    id: id.clone(),
                    provider,
                    hint: slot.hint.clone(),
                    last_finished_ms: slot.last_finished_ms,
                    failures: slot.consecutive_failures,
                    rl_until: slot.rate_limit_until_ms,
                })
            })
            .collect();
        if items.is_empty() {
            return;
        }
        self.auto_pass_running = true;
        let (config, wb, runtime) = {
            let m = self.model.read(cx);
            (m.core.config.clone(), m.core.workbench.clone(), m.core.harness.runtime().clone())
        };
        // 串行执行本次到期刷新：任何时刻后台自动刷新最多 1 个请求在跑。
        cx.spawn(async move |this, cx| {
            let outcomes: Vec<PassOutcome> = cx
                .background_executor()
                .spawn(async move {
                    let _ = wb.status();
                    let mut out = Vec::new();
                    for item in items {
                        let now = now_ms();
                        let activity = read_activity(&wb, &item.id, now);
                        let due = next_refresh_due_ms(
                            item.last_finished_ms,
                            activity,
                            item.failures,
                            item.rl_until,
                            provider_jitter_ms(&item.id),
                        );
                        let result = if now >= due {
                            Some(runtime.block_on(fetch_provider_balance_with_hint(
                                config.clone(),
                                &item.provider,
                                item.hint.as_ref(),
                            )))
                        } else {
                            None
                        };
                        out.push(PassOutcome {
                            id: item.id,
                            activity,
                            snapshot_finished_ms: item.last_finished_ms,
                            result,
                        });
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.balance.auto_pass_running = false;
                for item in outcomes {
                    let Some(slot) = this.balance.slots.get(&item.id).cloned() else { continue };
                    if slot.last_finished_ms != item.snapshot_finished_ms
                        || this.model.read(cx).provider(&item.id).is_none()
                    {
                        continue;
                    }
                    match item.result {
                        Some(r) => this.balance.apply_fetch_outcome(&item.id, r, item.activity, now_ms()),
                        None => {
                            let due = next_refresh_due_ms(
                                item.snapshot_finished_ms,
                                item.activity,
                                slot.consecutive_failures,
                                slot.rate_limit_until_ms,
                                0,
                            );
                            let remain = (due - now_ms()).max(60_000) as u64;
                            if let Some(slot) = this.balance.slots.get_mut(&item.id) {
                                slot.interval_secs = remain / 1000;
                            }
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn render_status(&self, provider_id: &str, view: &Entity<SettingsView>, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        let slot = self.slots.get(provider_id);
        let state = self.states.get(provider_id)?;
        let el =
            match state {
                State::Running => h_flex().gap_2().child(note(::djg_l10n::t!("正在查询余额…"), cx)).into_any_element(),
                State::Done(Err(msg)) => {
                    let cool = slot.and_then(|s| s.rate_limit_until_ms).is_some_and(|t| t > now_ms());
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(if cool {
                            tag(Tone::Warn, ::djg_l10n::t!("限流退避中"), cx)
                        } else {
                            tag(Tone::Bad, ::djg_l10n::t!("余额查询失败"), cx)
                        })
                        .child(div().flex_1().min_w_0().text_xs().text_color(theme.danger).child(msg.clone()))
                        .into_any_element()
                }
                State::Done(Ok(info)) => {
                    let (badge, amount) = match info.remaining {
                        Some(rem) => (tag(Tone::Good, ::djg_l10n::t!("余额"), cx), format_amount(rem, &info.unit)),
                        None => match (info.used, info.total) {
                            (Some(used), _) => {
                                (tag(Tone::Info, ::djg_l10n::t!("累计用量"), cx), format_amount(used, &info.unit))
                            }
                            (None, Some(total)) => {
                                (tag(Tone::Info, ::djg_l10n::t!("额度上限"), cx), format_amount(total, &info.unit))
                            }
                            (None, None) => (tag(Tone::Warn, ::djg_l10n::t!("未返回余额"), cx), String::new()),
                        },
                    };
                    let mut parts: Vec<String> = Vec::new();
                    if info.remaining.is_some() {
                        match (info.total, info.used) {
                            (Some(t), Some(u)) => parts.push(::djg_l10n::t!(
                                "总额 {total} · 已用 {used}";
                                total: format_amount(t, &info.unit),
                                used: format_amount(u, &info.unit)
                            )),
                            (Some(t), None) => {
                                parts.push(::djg_l10n::t!("总额 {total}"; total: format_amount(t, &info.unit)))
                            }
                            (None, Some(u)) => {
                                parts.push(::djg_l10n::t!("已用 {used}"; used: format_amount(u, &info.unit)))
                            }
                            (None, None) => {}
                        }
                    }
                    if let Some(c) = info.today_cost {
                        parts.push(::djg_l10n::t!("今日实扣 {cost}"; cost: format_amount(c, &info.unit)));
                    }
                    if let Some(name) = &info.plan_name {
                        parts.push(::djg_l10n::t!("套餐：{name}"; name: name.clone()));
                    }
                    if let Some(note) = &info.note {
                        parts.push(note.clone());
                    }
                    parts.push(::djg_l10n::t!("接口 {path}"; path: info.source_path.clone()));
                    if let Some(slot) = slot
                        && slot.auto
                    {
                        let dur = djg_l10n::units::duration_secs(slot.interval_secs.max(60));
                        parts.push(::djg_l10n::t!("自动刷新约 {dur}"; dur: dur));
                    }

                    let auto_on = slot.is_none_or(|s| s.auto);
                    let auto_btn_id = format!("auto-balance-{provider_id}");
                    let view = view.clone();
                    let id_for_btn = provider_id.to_string();
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex().gap_2().items_center().child(badge).when(!amount.is_empty(), |row| {
                                row.child(div().text_sm().font_semibold().child(amount))
                            }),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(parts.join(" · ")),
                                )
                                .child(
                                    Button::new(SharedString::from(auto_btn_id))
                                        .ghost()
                                        .xsmall()
                                        .label(if auto_on {
                                            ::djg_l10n::t!("自动刷新：开")
                                        } else {
                                            ::djg_l10n::t!("自动刷新：关")
                                        })
                                        .tooltip(::djg_l10n::t!(
                                            "无请求时每 6 小时刷新；有请求时按请求频率缩短间隔，最短 10 分钟"
                                        ))
                                        .on_click(move |_, _, cx| {
                                            view.update(cx, |v, cx| {
                                                let slot = v.balance.slots.entry(id_for_btn.clone()).or_default();
                                                slot.auto = !slot.auto;
                                                cx.notify();
                                            })
                                        }),
                                ),
                        )
                        .into_any_element()
                }
            };
        Some(el)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use djg_plugins::balance::RelayBalance;
    use djg_plugins::config::{PROTOCOL_OPENAI_CHAT, ProviderEntry};
    use gpui_kit::{AppContext as _, Entity, TestAppContext};

    use super::{SettingsView, State, now_ms};
    use crate::model::Model;
    use crate::settings::SettingsTab;
    use crate::testkit::{boot, draw, open};

    struct CountingServer {
        origin: String,
        hits: Arc<AtomicUsize>,
    }

    fn serve_conn(mut stream: TcpStream, hits: Arc<AtomicUsize>) {
        hits.fetch_add(1, Ordering::Relaxed);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 8192];
        let mut n = 0;
        let header_end = loop {
            if let Some(pos) = buf[..n].windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if n == buf.len() {
                return;
            }
            match stream.read(&mut buf[n..]) {
                Ok(0) | Err(_) => return,
                Ok(k) => n += k,
            }
        };
        let head_so_far = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut content_len = 0usize;
        for line in head_so_far.split("\r\n").skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        while n < header_end + content_len {
            if n == buf.len() {
                break;
            }
            match stream.read(&mut buf[n..]) {
                Ok(0) | Err(_) => break,
                Ok(k) => n += k,
            }
        }
        let body = br#"{"balance":3.25,"remaining":3.25,"unit":"USD"}"#;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(body);
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }

    fn start_server() -> CountingServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => serve_conn(s, h.clone()),
                    Err(_) => break,
                }
            }
        });
        CountingServer { origin: format!("http://{addr}"), hits }
    }

    fn setup_relay(
        cx: &mut TestAppContext,
        origin: &str,
        id: &str,
    ) -> (crate::testkit::Rig, Entity<Model>, gpui_kit::AnyWindowHandle, Entity<SettingsView>) {
        let (rig, core) = boot(&[]);
        core.config
            .update(|c| {
                c.providers.insert(
                    id.to_string(),
                    ProviderEntry {
                        name: Some("余额中转".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(format!("{origin}/v1")),
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        core.config.credentials().set(id, "sk-ui-test").unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |v, cx| v.select(SettingsTab::Models, cx));
        (rig, model, window, view)
    }

    fn wait_idle(cx: &mut TestAppContext, id: &str, view: &Entity<SettingsView>) {
        let start = Instant::now();
        loop {
            cx.run_until_parked();
            if view.read_with(cx, |v, _| !matches!(v.balance.states.get(id), Some(State::Running)))
                && !view.read_with(cx, |v, _| v.balance.auto_pass_running)
            {
                break;
            }
            assert!(start.elapsed() < Duration::from_secs(15), "余额任务未完成");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[gpui_kit::test]
    fn balance_query_from_card_reaches_done_and_renders_all_states(cx: &mut TestAppContext) {
        let server = start_server();
        let (_rig, _model, window, view) = setup_relay(cx, &server.origin, "balance-relay");
        view.update(cx, |v, cx| v.balance.query("balance-relay", cx));
        wait_idle(cx, "balance-relay", &view);
        assert_eq!(server.hits.load(Ordering::Relaxed), 1, "首个候选即命中，应只发 1 个请求");
        view.update(cx, |v, _| match v.balance.states.get("balance-relay") {
            Some(State::Done(Ok(info))) => {
                assert_eq!(info.remaining, Some(3.25));
                assert_eq!(info.unit, "USD");
            }
            _ => panic!("应查询到余额"),
        });
        draw(cx, window);

        view.update(cx, |v, cx| {
            v.balance.states.insert(
                "balance-relay".into(),
                State::Done(Ok(Box::new(RelayBalance {
                    remaining: None,
                    total: None,
                    used: Some(0.0123),
                    unit: "USD".into(),
                    today_cost: None,
                    plan_name: None,
                    note: Some("仅累计用量".into()),
                    source_path: "/v1/dashboard/billing/subscription".into(),
                    source_hint: None,
                }))),
            );
            cx.notify();
        });
        draw(cx, window);

        view.update(cx, |v, cx| {
            v.balance.states.insert("balance-relay".into(), State::Done(Err("HTTP 401 无权限".into())));
            cx.notify();
        });
        draw(cx, window);

        view.update(cx, |v, cx| {
            v.balance.states.insert("balance-relay".into(), State::Running);
            cx.notify();
        });
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn auto_refresh_idle_six_hours_hint_and_backoff_guards(cx: &mut TestAppContext) {
        use djg_plugins::balance::IDLE_REFRESH_SECS;

        let server = start_server();
        let (_rig, _model, _window, view) = setup_relay(cx, &server.origin, "auto-relay");
        view.update(cx, |v, cx| v.balance.query("auto-relay", cx));
        wait_idle(cx, "auto-relay", &view);
        let base_hits = server.hits.load(Ordering::Relaxed);
        assert_eq!(base_hits, 1);
        assert!(view.read_with(cx, |v, _| v.balance.slots["auto-relay"].auto));

        // 空闲且距上次完成 5 小时：tick 不应发任何网络请求
        view.update(cx, |v, cx| {
            let slot = v.balance.slots.get_mut("auto-relay").unwrap();
            slot.last_finished_ms = now_ms() - (IDLE_REFRESH_SECS as i64 - 3600) * 1000;
            v.balance.tick(cx);
            cx.notify();
        });
        wait_idle(cx, "auto-relay", &view);
        assert_eq!(server.hits.load(Ordering::Relaxed), base_hits, "空闲未满 6 小时不得自动刷新");

        // 空闲已超过 6 小时 + 抖动：tick 自动刷新一次，且只复用缓存接口（1 个请求）
        view.update(cx, |v, cx| {
            let slot = v.balance.slots.get_mut("auto-relay").unwrap();
            slot.last_finished_ms = now_ms() - (IDLE_REFRESH_SECS as i64 + 120) * 1000;
            v.balance.tick(cx);
            cx.notify();
        });
        wait_idle(cx, "auto-relay", &view);
        assert_eq!(server.hits.load(Ordering::Relaxed), base_hits + 1, "6 小时后自动刷新一次且只打 1 个请求");

        // 限流退避截止点在未来时，即使已超过普通间隔也不刷
        view.update(cx, |v, cx| {
            let slot = v.balance.slots.get_mut("auto-relay").unwrap();
            slot.last_finished_ms = now_ms() - 12 * 3600 * 1000;
            slot.rate_limit_until_ms = Some(now_ms() + 30 * 60 * 1000);
            v.balance.tick(cx);
            cx.notify();
        });
        wait_idle(cx, "auto-relay", &view);
        assert_eq!(server.hits.load(Ordering::Relaxed), base_hits + 1, "限流退避期间不得自动刷新");

        // 用户关掉自动刷新后，到期也不自动刷；手动查询仍可用
        view.update(cx, |v, cx| {
            let slot = v.balance.slots.get_mut("auto-relay").unwrap();
            slot.rate_limit_until_ms = None;
            slot.last_finished_ms = now_ms() - 12 * 3600 * 1000;
            slot.auto = false;
            v.balance.tick(cx);
            cx.notify();
        });
        wait_idle(cx, "auto-relay", &view);
        assert_eq!(server.hits.load(Ordering::Relaxed), base_hits + 1, "关闭自动刷新后不得后台请求");

        view.update(cx, |v, cx| v.balance.query("auto-relay", cx));
        wait_idle(cx, "auto-relay", &view);
        assert_eq!(server.hits.load(Ordering::Relaxed), base_hits + 2, "手动查询随时可用且走缓存接口");
    }
}
