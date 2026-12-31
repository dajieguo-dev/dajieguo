//! 聊天主区：转录列表（或欢迎页）、状态行、待处理卡片与输入区。

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use djg_core::transcript::Item;
use djg_core::{AgentStatus, Part};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::message_scroller::{MessageScroller, MessageScrollerState};

use crate::composer::Composer;
use crate::kit::{self, tag};
use crate::metrics::MetricsBar;
use crate::model::{Model, ModelEvent};
use crate::pending::PendingPanel;
use crate::prelude::*;
use crate::rows::{self, COLUMN, DisplayRow};
use crate::sessionpanel::SessionPanel;
use crate::theme::Tone;
use crate::welcome::Welcome;

/// 一个对话的列表状态：滚动位置、当前展示行，以及每一行上次测量时的签名。
struct Scroll {
    state: Entity<MessageScrollerState>,
    rows: Rc<Vec<DisplayRow>>,
    /// 签名变了才让列表重新量这一行的高度。
    sigs: Vec<u64>,
    open_rev: u64,
    busy: bool,
}

pub struct ChatView {
    model: Entity<Model>,
    /// 每个看过的对话各有一份，来回切换时各自的滚动位置都留着。
    scrollers: HashMap<String, Scroll>,
    composer: Entity<Composer>,
    automation: Entity<crate::automation::AutomationPanel>,
    metrics: Entity<MetricsBar>,
    pending: Entity<PendingPanel>,
    welcome: Entity<Welcome>,
    session_panel: Entity<SessionPanel>,
    info_open: bool,
    find_open: bool,
    find_input: Entity<InputState>,
    find_ix: usize,
    find_cache: Option<(String, u64, Vec<usize>)>,
    /// 当前会话在 `/sleep` 倒计时中时，每秒触发一次重绘以刷新倒计时显示。
    sleep_ticker: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

impl ChatView {
    pub fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let composer = cx.new(|cx| Composer::new(model.clone(), window, cx));
        let automation = cx.new(|cx| crate::automation::AutomationPanel::new(model.clone(), composer.clone(), cx));
        let metrics = cx.new(|cx| MetricsBar::new(model.clone(), cx));
        let pending = cx.new(|cx| PendingPanel::new(model.clone(), cx));
        let welcome = cx.new(|cx| Welcome::new(model.clone(), window, cx));
        let weak = cx.weak_entity();
        let session_panel = cx.new(|cx| {
            SessionPanel::new(model.clone(), cx).with_close(move |_, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.info_open = false;
                    cx.notify();
                });
            })
        });
        let find_input = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("在当前对话中查找…")));
        let pulse = model.read(cx).stream_pulse.clone();
        let subs = vec![
            cx.observe(&model, |this, _, cx| {
                this.sync(cx);
                cx.notify();
            }),
            cx.observe(&pulse, |this, _, cx| {
                this.sync(cx);
                cx.notify();
            }),
            cx.subscribe_in(&find_input, window, |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Change => {
                    this.find_ix = 0;
                    this.jump_to_find_match(cx);
                    cx.notify();
                }
                InputEvent::PressEnter { shift, .. } => {
                    this.step_find(if *shift { -1 } else { 1 }, cx);
                }
                _ => {}
            }),
            cx.subscribe_in(&model, window, |this, _, event: &ModelEvent, window, cx| match event {
                ModelEvent::ScrollToEnd => {
                    if let Some(scroller) = this.current_scroller(cx) {
                        scroller.update(cx, |s, cx| s.scroll_to_end(cx));
                    }
                }
                ModelEvent::FindInChat => {
                    this.find_open = true;
                    this.find_input.update(cx, |input, cx| input.focus(window, cx));
                    cx.notify();
                }
                ModelEvent::ToggleSessionInfo if this.model.read(cx).current().is_some() => {
                    this.info_open = !this.info_open;
                    cx.notify();
                }
                _ => {}
            }),
        ];
        let mut this = Self {
            model,
            scrollers: HashMap::new(),
            composer,
            automation,
            metrics,
            pending,
            welcome,
            session_panel,
            info_open: false,
            find_open: false,
            find_input,
            find_ix: 0,
            find_cache: None,
            sleep_ticker: None,
            _subs: subs,
        };
        this.sync(cx);
        this
    }

    fn current_scroll(&self, cx: &App) -> Option<(Entity<MessageScrollerState>, Rc<Vec<DisplayRow>>)> {
        let id = self.model.read(cx).selected()?;
        self.scrollers.get(id).map(|sc| (sc.state.clone(), sc.rows.clone()))
    }

    fn current_scroller(&self, cx: &App) -> Option<Entity<MessageScrollerState>> {
        let id = self.model.read(cx).selected()?;
        self.scrollers.get(id).map(|sc| sc.state.clone())
    }

    /// 让列表的行数与行高跟上转录：第一次看这个对话就新建列表状态；否则只处理变了的行。
    fn sync(&mut self, cx: &mut Context<Self>) {
        // 看过的记录里已经没有的对话，它的列表状态也不用留了
        let seen: HashSet<String> = self.model.read(cx).recent_chats().map(str::to_string).collect();
        self.scrollers.retain(|id, _| seen.contains(id));

        let Some(id) = self.sync_current(cx) else {
            self.sleep_ticker = None;
            return;
        };
        self.sync_sleep_ticker(cx);
        self.follow_focus(&id, cx);
    }

    fn sync_sleep_ticker(&mut self, cx: &mut Context<Self>) {
        let sleeping = self.model.read(cx).current_status() == AgentStatus::Sleeping;
        if sleeping {
            if self.sleep_ticker.is_none() {
                self.sleep_ticker = Some(cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                        let keep = this
                            .update(cx, |this, cx| {
                                let active = this.model.read(cx).current_status() == AgentStatus::Sleeping;
                                if active {
                                    cx.notify();
                                } else {
                                    this.sleep_ticker = None;
                                }
                                active
                            })
                            .unwrap_or(false);
                        if !keep {
                            break;
                        }
                    }
                }));
            }
        } else {
            self.sleep_ticker = None;
        }
    }

    /// 把当前会话的展示行与签名同步到列表状态。
    fn sync_current(&mut self, cx: &mut Context<Self>) -> Option<String> {
        let (id, rows, dirty_from, open_rev, busy) = {
            let m = self.model.read(cx);
            let v = m.current()?;
            let busy = m.status(&v.meta.id).is_busy();
            let rows = rows::build_display_rows(&v.transcript.items, busy, |key| m.open_state(&v.meta.id, key));
            let dirty_from = v.transcript.take_dirty_from();
            (v.meta.id.clone(), rows, dirty_from, m.open_revision(), busy)
        };
        let rows = Rc::new(rows);
        let len = rows.len();

        let Some(scroll) = self.scrollers.get_mut(&id) else {
            let sigs = self.compute_sigs(cx, &rows, 0..len);
            let state = cx.new(|cx| MessageScrollerState::new(0, cx));
            state.update(cx, |s, cx| s.reset(sigs.len(), cx));
            self.scrollers.insert(id.clone(), Scroll { state, rows, sigs, open_rev, busy });
            return Some(id);
        };

        let old = std::mem::take(&mut scroll.sigs);
        // 行数、展开状态或忙闲变化会影响中间过程分组，这时全量重算签名；
        // 纯流式追加只重算脏区间附近的行，其余沿用上次签名，避免每帧为所有行分配 key 字符串。
        let full = old.len() != len || scroll.open_rev != open_rev || scroll.busy != busy;
        let threshold = dirty_from.saturating_sub(2);
        let mut sigs = Vec::with_capacity(len);
        let mut dirty_rows: Vec<usize> = Vec::new();
        {
            let m = self.model.read(cx);
            let v = m.current().expect("view exists for synced id");
            for (ix, row) in rows.iter().enumerate() {
                let touch = match row {
                    DisplayRow::Item { ix: item_ix, .. } => *item_ix >= threshold,
                    DisplayRow::Process { range, .. } => range.end > threshold,
                };
                if full || touch || ix >= old.len() {
                    let sig = rows::display_row_signature(m, &v.meta.id, &v.transcript.items, row);
                    if old.get(ix).copied() != Some(sig) {
                        dirty_rows.push(ix);
                    }
                    sigs.push(sig);
                } else {
                    sigs.push(old[ix]);
                }
            }
        }
        scroll.state.update(cx, |s, cx| {
            let common = old.len().min(len);
            // 把相邻的脏行合并成连续区间一次 remeasure，代替逐行 remeasure_items。
            let mut run: Option<std::ops::Range<usize>> = None;
            for ix in dirty_rows {
                if ix >= common {
                    continue;
                }
                match &mut run {
                    Some(r) if ix <= r.end.saturating_add(3) => r.end = ix + 1,
                    Some(_) => {
                        if let Some(r) = run.take() {
                            s.remeasure_items(r, cx);
                        }
                        run = Some(ix..ix + 1);
                    }
                    None => run = Some(ix..ix + 1),
                }
            }
            if let Some(r) = run {
                s.remeasure_items(r, cx);
            }
            if old.len() != len {
                s.splice(common..old.len(), len - common, cx);
            }
        });
        scroll.rows = rows;
        scroll.sigs = sigs;
        scroll.open_rev = open_rev;
        scroll.busy = busy;
        Some(id)
    }

    fn compute_sigs(&self, cx: &App, rows: &[DisplayRow], range: std::ops::Range<usize>) -> Vec<u64> {
        let m = self.model.read(cx);
        let Some(v) = m.current() else { return Vec::new() };
        rows[range].iter().map(|row| rows::display_row_signature(m, &v.meta.id, &v.transcript.items, row)).collect()
    }

    /// 任务中心点了「定位」：对话列表准备好以后滚到那个事件；落在折叠的中间过程里就先展开。
    fn follow_focus(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(seq) = self.model.update(cx, |m, _| m.take_focus_seq(id)) else { return };
        let Some(item_ix) = self.model.read(cx).view(id).and_then(|v| v.transcript.index_of_seq(seq)) else { return };
        let collapsed_key = self.scrollers.get(id).and_then(|scroll| {
            scroll.rows.iter().find_map(|row| match row {
                DisplayRow::Process { key, range, expanded: false } if range.contains(&item_ix) => Some(key.clone()),
                _ => None,
            })
        });
        if let Some(key) = collapsed_key {
            self.model.update(cx, |m, cx| m.set_open(id, &key, true, cx));
            self.sync_current(cx);
        }
        let Some(scroll) = self.scrollers.get(id) else { return };
        let Some(display_ix) = scroll.rows.iter().position(|row| match row {
            DisplayRow::Item { ix, .. } => *ix == item_ix,
            DisplayRow::Process { range, .. } => range.contains(&item_ix),
        }) else {
            return;
        };
        scroll.state.update(cx, |s, cx| {
            s.scroll_to_item(display_ix, cx);
        });
    }

    /// 查询串和转录版本都没变时直接复用上次匹配下标，避免查找栏打开时每帧全量 to_lowercase 分配。
    fn find_matches_cached(&mut self, cx: &App) -> Vec<usize> {
        let query = self.find_input.read(cx).value().trim().to_lowercase();
        self.find_cached_with(&query, cx).unwrap_or_default()
    }

    fn find_cached_with(&mut self, query: &str, cx: &App) -> Option<Vec<usize>> {
        let rev = self.model.read(cx).current()?.transcript.rev;
        if let Some(cached) = &self.find_cache
            && cached.0 == query
            && cached.1 == rev
        {
            return Some(cached.2.clone());
        }
        let matches = self.compute_find_matches(query, cx);
        self.find_cache = Some((query.to_string(), rev, matches.clone()));
        Some(matches)
    }

    fn compute_find_matches(&self, query: &str, cx: &App) -> Vec<usize> {
        if query.is_empty() {
            return Vec::new();
        }
        let m = self.model.read(cx);
        let Some(v) = m.current() else { return Vec::new() };
        v.transcript
            .items
            .iter()
            .enumerate()
            .filter_map(|(ix, item)| {
                let matched = match item {
                    Item::User { parts, .. } => {
                        parts.iter().any(|p| matches!(p, Part::Text { text } if text.to_lowercase().contains(query)))
                    }
                    Item::Assistant(a) => {
                        a.text.to_lowercase().contains(query) || a.reasoning.to_lowercase().contains(query)
                    }
                    Item::Tool(t) => {
                        t.name.to_lowercase().contains(query)
                            || t.summary.to_lowercase().contains(query)
                            || t.output.as_ref().is_some_and(|o| o.to_lowercase().contains(query))
                    }
                    Item::Notice { text, .. } => text.to_lowercase().contains(query),
                    Item::Compaction { summary, .. } => summary.to_lowercase().contains(query),
                    Item::Sleep(s) => s.raw.to_lowercase().contains(query) || "sleep".contains(query),
                };
                matched.then_some(ix)
            })
            .collect()
    }

    fn step_find(&mut self, delta: isize, cx: &mut Context<Self>) {
        let matches = self.find_matches_cached(cx);
        if matches.is_empty() {
            return;
        }
        let len = matches.len() as isize;
        self.find_ix = (self.find_ix as isize + delta).rem_euclid(len) as usize;
        self.jump_to_find_match(cx);
        cx.notify();
    }

    fn jump_to_find_match(&mut self, cx: &mut Context<Self>) {
        let matches = self.find_matches_cached(cx);
        let Some(&item_ix) = matches.get(self.find_ix) else { return };
        let Some(id) = self.model.read(cx).selected().map(str::to_string) else { return };
        let collapsed_key = self.scrollers.get(&id).and_then(|scroll| {
            scroll.rows.iter().find_map(|row| match row {
                DisplayRow::Process { key, range, expanded: false } if range.contains(&item_ix) => Some(key.clone()),
                _ => None,
            })
        });
        if let Some(key) = collapsed_key {
            self.model.update(cx, |m, cx| m.set_open(&id, &key, true, cx));
            self.sync_current(cx);
        }
        let Some(scroll) = self.scrollers.get(&id) else { return };
        if let Some(display_ix) = scroll.rows.iter().position(|row| match row {
            DisplayRow::Item { ix, .. } => *ix == item_ix,
            DisplayRow::Process { range, .. } => range.contains(&item_ix),
        }) {
            scroll.state.update(cx, |s, cx| s.scroll_to_item(display_ix, cx));
        }
    }

    fn find_bar(&self, matches: Option<Vec<usize>>, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.find_open {
            return None;
        }
        let theme = cx.theme();
        let matches = matches.unwrap_or_default();
        let count_text = if self.find_input.read(cx).value().trim().is_empty() {
            String::new()
        } else if matches.is_empty() {
            ::djg_l10n::t!("0 处匹配").to_string()
        } else {
            format!("{} / {}", self.find_ix + 1, matches.len())
        };
        let this = cx.entity();
        Some(
            h_flex()
                .w_full()
                .px_4()
                .py_1p5()
                .gap_2()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(0.35))
                .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, _, cx| {
                    if ev.keystroke.key == "escape" {
                        this.find_open = false;
                        cx.notify();
                    }
                }))
                .child(Icon::new(IconName::Search).size_3p5().text_color(theme.muted_foreground))
                .child(div().flex_1().max_w(px(320.)).child(Input::new(&self.find_input).small()))
                .when(!count_text.is_empty(), |row| {
                    row.child(div().text_xs().text_color(theme.muted_foreground).child(count_text))
                })
                .child({
                    let this = this.clone();
                    Button::new("find-prev")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ChevronUp)
                        .disabled(matches.is_empty())
                        .on_click(move |_, _, cx| this.update(cx, |this, cx| this.step_find(-1, cx)))
                })
                .child({
                    let this = this.clone();
                    Button::new("find-next")
                        .ghost()
                        .xsmall()
                        .icon(IconName::ChevronDown)
                        .disabled(matches.is_empty())
                        .on_click(move |_, _, cx| this.update(cx, |this, cx| this.step_find(1, cx)))
                })
                .child({
                    let this = this.clone();
                    Button::new("find-close").ghost().xsmall().icon(IconName::X).on_click(move |_, _, cx| {
                        this.update(cx, |this, cx| {
                            this.find_open = false;
                            cx.notify();
                        })
                    })
                })
                .into_any_element(),
        )
    }

    /// 输入框上方的一行：模型在忙什么、网络在重试。
    fn status_line(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        let m = self.model.read(cx);
        let view = m.current()?;
        let status = m.status(&view.meta.id);
        let waiting = m.waiting_user(&view.meta.id);
        let retry = view.transcript.retrying.clone();
        let text = match status {
            AgentStatus::Idle => None,
            _ if waiting => None,
            AgentStatus::Thinking => Some(::djg_l10n::t!("模型正在思考…")),
            AgentStatus::RunningTools => Some(::djg_l10n::t!("正在执行工具…")),
            AgentStatus::Compacting => Some(::djg_l10n::t!("正在压缩上下文…")),
            AgentStatus::Sleeping => Some(::djg_l10n::t!("正在等待倒计时…")),
            AgentStatus::WaitingUser => None,
        };
        if text.is_none() && retry.is_none() {
            return None;
        }
        Some(
            h_flex()
                .w_full()
                .max_w(px(COLUMN))
                .px_1()
                .gap_2()
                .items_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .when_some(text, |this, text| this.child(kit::busy_spinner(Some(theme.primary))).child(text))
                .when_some(retry, |this, message| {
                    this.child(tag(Tone::Warn, ::djg_l10n::t!("正在重试"), cx))
                        .child(div().min_w_0().truncate().child(message))
                })
                .into_any_element(),
        )
    }
}

impl Render for ChatView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (has_session, is_work, selecting_mode) = {
            let m = self.model.read(cx);
            (m.current().is_some(), m.is_work_mode(), m.needs_mode_selection())
        };
        let status = self.status_line(cx);

        let scroll = self.current_scroll(cx);
        let body: AnyElement = if let Some((scroller, display_rows)) = scroll.filter(|_| has_session) {
            let model = self.model.clone();
            let id = SharedString::from(format!("transcript-{}", self.model.read(cx).selected().unwrap_or_default()));
            MessageScroller::new(id, scroller, move |ix, _, cx| rows::render_display_row(&model, &display_rows, ix, cx))
                .scrollbar(true)
                .jump_button(true)
                .with_jump_button_label(::djg_l10n::t!("回到最新"))
                .with_row_style(StyleRefinement::default().pb_0())
                .with_list_style(StyleRefinement::default().px_4().pt_4().pb(px(24.)))
                .with_bottom_fade(theme.background)
                .into_any_element()
        } else {
            div().size_full().child(self.welcome.clone()).into_any_element()
        };

        let find_matches = if has_session && self.find_open { Some(self.find_matches_cached(cx)) } else { None };
        let find_bar = self.find_bar(find_matches, cx);

        let session_overlay = has_session.then(|| {
            if self.info_open {
                div()
                    .id("session-info-overlay")
                    .absolute()
                    .top_3()
                    .right_3()
                    .w(px(340.))
                    .h(px(520.))
                    .max_h(relative(0.92))
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .rounded(px(12.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .shadow_lg()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(self.session_panel.clone())
                    .into_any_element()
            } else {
                let this = cx.entity();
                div()
                    .absolute()
                    .top_3()
                    .right_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover.opacity(0.94))
                    .shadow_sm()
                    .child(
                        Button::new("session-info-toggle")
                            .ghost()
                            .small()
                            .icon(IconName::Info)
                            .tooltip(::djg_l10n::t!("会话信息"))
                            .on_click(move |_, _, cx| {
                                this.update(cx, |this, cx| {
                                    this.info_open = true;
                                    cx.notify();
                                });
                            }),
                    )
                    .into_any_element()
            }
        });

        v_flex()
            .size_full()
            .min_w_0()
            .bg(theme.background)
            .children(find_bar)
            .child(div().relative().flex_1().min_h_0().child(body).children(session_overlay))
            .when(!selecting_mode, |this| {
                this.child(
                    v_flex()
                        .w_full()
                        .flex_shrink_0()
                        .items_center()
                        .gap_2()
                        .px_4()
                        .pb_4()
                        .pt_1()
                        .children(status)
                        .child(self.pending.clone())
                        .when(has_session, |col| col.child(self.automation.clone()))
                        .child(self.composer.clone())
                        .when(!is_work, |col| col.child(self.metrics.clone())),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::ChatView;
    use crate::model::Model;
    use crate::testkit::{boot, draw, open};

    #[gpui_kit::test]
    fn chat_view_renders_welcome_and_find_bar(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| ChatView::new(model.clone(), window, cx)));
        draw(cx, window);

        let s1 = model.update(cx, |m, _| m.core.harness.new_session(m.workspace.clone()).unwrap());
        model.update(cx, |m, cx| m.select(Some(s1.id.clone()), cx));
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |v, cx| {
                v.find_open = true;
                v.find_input.update(cx, |input, cx| input.set_value("hello", window, cx));
                cx.notify();
            });
        })
        .unwrap();
        draw(cx, window);
    }
}
