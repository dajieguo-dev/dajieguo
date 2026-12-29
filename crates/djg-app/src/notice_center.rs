//! 通知中心：把「等你审批」「没做完」「预算」「存储故障」「检查组汇总」集中在一处，
//! 可以按种类筛选、标已读、点回原来的位置，也在这里决定哪些种类要提醒、要不要弹系统通知。
//!
//! 提醒只记状态和跳转位置，不保存命令、差异、文件内容或模型回复；审批只能在对话里原来的审批卡片上处理，
//! 这里没有任何可执行的授权。记什么、什么时候记在 `djg_plugins::workbench::alerts`；
//! 什么时候弹系统通知在 `model.rs` 的 `deliver_notes`。

use chrono::{Local, NaiveDate, TimeZone as _};
use djg_plugins::Config;
use djg_plugins::workbench::notify::{KINDS, Notification};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::switch::Switch;

use crate::kit::{self, Segmented, card, hint, note, setting_row, tag};
use crate::loginitem;
use crate::model::Model;
use crate::prelude::*;
use crate::schedules::when;
use crate::settings::update_config;
use crate::theme::Tone;

/// 一次最多列出多少条（库里本来也只留最近 500 条）。
const LIMIT: usize = 200;

pub fn open(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| NoticeCenter::new(model, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("通知中心")))
            .w(px(760.))
            .h(px(640.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    List,
    Settings,
}

pub(crate) struct NoticeCenter {
    model: Entity<Model>,
    page: Page,
    /// 0 是全部，其余是 `KINDS[序号 - 1]`。
    kind: usize,
    unread_only: bool,
    notes: Vec<Notification>,
    /// 每一种的未读数，和 `KINDS` 同序。
    unread: [u32; KINDS.len()],
    /// 上次取数时 Model 的提醒版本和筛选条件；变了才重新取，不在每一帧里查库。
    loaded: Option<(u64, usize, bool)>,
    _watch: Subscription,
}

impl NoticeCenter {
    fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        // 新提醒到了、审批被处理了，窗口开着也要跟着变
        let watch = cx.observe(&model, |_, _, cx| cx.notify());
        Self {
            _watch: watch,
            model,
            page: Page::List,
            kind: 0,
            unread_only: false,
            notes: Vec::new(),
            unread: [0; KINDS.len()],
            loaded: None,
        }
    }

    fn reload(&mut self, cx: &App) {
        let m = self.model.read(cx);
        let kind = (self.kind > 0).then(|| KINDS[self.kind - 1]);
        self.notes = m.core.workbench.notifications(kind, self.unread_only, LIMIT).unwrap_or_default();
        for (ix, kind) in KINDS.iter().enumerate() {
            self.unread[ix] = m.core.workbench.unread_notifications_of(kind).unwrap_or(0);
        }
        self.loaded = Some((m.notes_rev, self.kind, self.unread_only));
    }

    // ---- 动作 ----

    /// 提醒变了：让 Model 重新数未读，窗口和侧栏上的数字跟着变。
    fn changed(&self, cx: &mut Context<Self>) {
        self.model.update(cx, |m, cx| {
            m.refresh_note_counts();
            cx.notify();
        });
    }

    fn mark_read(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        if let Err(e) = self.model.read(cx).core.workbench.mark_notifications_read(&ids) {
            log::warn!("标记提醒已读失败：{e}");
        }
        self.changed(cx);
    }

    fn mark_all_read(&mut self, cx: &mut Context<Self>) {
        if let Err(e) = self.model.read(cx).core.workbench.mark_all_notifications_read() {
            log::warn!("标记提醒已读失败：{e}");
        }
        self.changed(cx);
    }

    fn delete(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Err(e) = self.model.read(cx).core.workbench.delete_notification(id) {
            log::warn!("删除提醒失败：{e}");
        }
        self.changed(cx);
    }

    fn clear_read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.model.read(cx).core.workbench.clear_read_notifications() {
            Ok(n) => kit::ok(window, cx, ::djg_l10n::t!("已清除 {n} 条已读提醒"; n: n)),
            Err(e) => kit::fail(window, cx, ::djg_l10n::t!("清除提醒失败：{e}"; e: e)),
        }
        self.changed(cx);
    }

    fn set_filter(&mut self, kind: usize, unread_only: bool, cx: &mut Context<Self>) {
        self.kind = kind;
        self.unread_only = unread_only;
        cx.notify();
    }

    /// 回到那个会话（审批卡片、失败的那一轮都在里面）。会话已经不在了就说一声，并把这条标为已读。
    fn open_session(&mut self, note_id: &str, session_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let exists = self.model.read(cx).core.harness.session(session_id).is_ok();
        if !exists {
            kit::warn(window, cx, ::djg_l10n::t!("这个对话已经不在了。"));
            self.mark_read(vec![note_id.to_owned()], cx);
            return;
        }
        window.close_all_dialogs(cx);
        let session_id = session_id.to_owned();
        self.model.update(cx, |m, cx| m.select(Some(session_id), cx));
    }

    fn open_report(&self, day: NaiveDate, window: &mut Window, cx: &mut Context<Self>) {
        window.close_all_dialogs(cx);
        crate::checks::open_report_on(self.model.clone(), day, window, cx);
    }

    // ---- 画 ----

    fn header(&self, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let unread = self.model.read(cx).unread_notes;
        let list_label =
            if unread > 0 { ::djg_l10n::t!("提醒（{n}）"; n: unread) } else { ::djg_l10n::t!("提醒").to_owned() };
        let pages = Segmented::new("notice-pages", [list_label, ::djg_l10n::t!("设置").to_owned()], self.page as usize)
            .compact()
            .on_select({
                let this = this.clone();
                move |ix, _, cx| {
                    let page = if *ix == 0 { Page::List } else { Page::Settings };
                    this.update(cx, |view, cx| {
                        view.page = page;
                        cx.notify();
                    })
                }
            });
        let tools = h_flex().gap_2().items_center().when(self.page == Page::List, |row| {
            row.child(
                Checkbox::new("notice-unread-only")
                    .label(::djg_l10n::t!("只看未读"))
                    .checked(self.unread_only)
                    .on_change({
                        let this = this.clone();
                        move |on, _, cx| {
                            let on = *on;
                            this.update(cx, |view, cx| {
                                let kind = view.kind;
                                view.set_filter(kind, on, cx)
                            })
                        }
                    }),
            )
            .child(
                Button::new("notice-read-all")
                    .small()
                    .outline()
                    .label(::djg_l10n::t!("全部标为已读"))
                    .disabled(unread == 0)
                    .on_click({
                        let this = this.clone();
                        move |_, _, cx| this.update(cx, |view, cx| view.mark_all_read(cx))
                    }),
            )
            .child(
                Button::new("notice-clear-read")
                    .small()
                    .ghost()
                    .label(::djg_l10n::t!("清除已读"))
                    .on_click(move |_, window, cx| this.update(cx, |view, cx| view.clear_read(window, cx))),
            )
        });
        h_flex().gap_3().items_center().flex_wrap().child(pages).child(div().flex_1()).child(tools).into_any_element()
    }

    /// 按种类筛选；有未读的种类标出数字。
    fn filters(&self, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let with_count = |label: &str, n: u32| if n > 0 { format!("{label} {n}") } else { label.to_owned() };
        let mut labels = vec![::djg_l10n::t!("全部").to_owned()];
        labels.extend(KINDS.iter().enumerate().map(|(ix, kind)| with_count(kind_label(kind), self.unread[ix])));
        Segmented::new("notice-kinds", labels, self.kind)
            .compact()
            .on_select(move |ix, _, cx| {
                let ix = *ix;
                this.update(cx, |view, cx| {
                    let unread_only = view.unread_only;
                    view.set_filter(ix, unread_only, cx)
                })
            })
            .into_any_element()
    }

    fn list_body(&self, cx: &Context<Self>) -> Div {
        if self.notes.is_empty() {
            let filtered = self.kind > 0 || self.unread_only;
            return v_flex().child(
                card(cx)
                    .child(hint(
                        if filtered {
                            ::djg_l10n::t!("没有符合条件的提醒。")
                        } else {
                            ::djg_l10n::t!("还没有提醒。")
                        },
                        cx,
                    ))
                    .when(!filtered, |card| {
                        card.child(note(
                            ::djg_l10n::t!(
                                "有操作在等你审批、你发起的一轮没做完、预算用到 80% 或会话存不进磁盘时，这里会留一条。"
                            ),
                            cx,
                        ))
                    }),
            );
        }
        v_flex().gap_2().children(self.notes.iter().enumerate().map(|(ix, item)| self.note_card(ix, item, cx)))
    }

    fn note_card(&self, ix: usize, item: &Notification, cx: &Context<Self>) -> Div {
        let this = cx.entity();
        let theme = cx.theme();
        let unread = item.unread();
        // 审批和提问：还在等就醒目地标出来，已经处理了就淡一点
        let waiting = item.interaction_id().map(|id| self.model.read(cx).interaction_pending(id));
        let (id, session) = (item.id.clone(), item.session_id.clone());
        let day = (item.kind == "summary")
            .then(|| item.reason_code.as_deref().and_then(|at| at.parse::<i64>().ok()))
            .flatten()
            .and_then(|at| Local.timestamp_millis_opt(at).single())
            .map(|t| t.date_naive());
        card(cx)
            .p_3()
            .gap_1()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .when(unread, |row| row.child(kit::tone_dot(Tone::Info, cx)))
                    .child(kind_tag(&item.kind, cx))
                    .when_some(waiting, |row, waiting| {
                        row.child(if waiting {
                            tag(Tone::Warn, ::djg_l10n::t!("等待处理"), cx)
                        } else {
                            tag(Tone::Quiet, ::djg_l10n::t!("已处理"), cx)
                        })
                    })
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .when(unread, |title| title.font_semibold())
                            .child(item.title.clone()),
                    )
                    .child(div().flex_1())
                    .child(note(when(item.created_at), cx)),
            )
            .when(!item.body.is_empty(), |card| {
                card.child(div().text_xs().text_color(theme.muted_foreground).line_clamp(6).child(item.body.clone()))
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .when_some(day, |row, day| {
                        let this = this.clone();
                        row.child(
                            Button::new(("note-day", ix))
                                .small()
                                .outline()
                                .icon(IconName::ListChecks)
                                .label(::djg_l10n::t!("看这一天的日报"))
                                .on_click(move |_, window, cx| {
                                    this.update(cx, |view, cx| view.open_report(day, window, cx))
                                }),
                        )
                    })
                    .when_some(session, |row, session| {
                        let (this, id) = (this.clone(), id.clone());
                        let go = Button::new(("note-open", ix))
                            .small()
                            .icon(IconName::MessageSquare)
                            .label(if waiting == Some(true) {
                                ::djg_l10n::t!("去处理")
                            } else {
                                ::djg_l10n::t!("查看会话")
                            })
                            .on_click(move |_, window, cx| {
                                this.update(cx, |view, cx| view.open_session(&id, &session, window, cx))
                            });
                        row.child(if waiting == Some(true) { go.primary() } else { go.outline() })
                    })
                    .when(unread, |row| {
                        let (this, id) = (this.clone(), id.clone());
                        row.child(
                            Button::new(("note-read", ix)).small().ghost().label(::djg_l10n::t!("标为已读")).on_click(
                                move |_, _, cx| {
                                    let ids = vec![id.clone()];
                                    this.update(cx, |view, cx| view.mark_read(ids, cx))
                                },
                            ),
                        )
                    })
                    .child(div().flex_1())
                    .child(kit::icon_button(
                        ("note-delete", ix),
                        IconName::Trash,
                        ::djg_l10n::t!("删除"),
                        move |_, _, cx| this.update(cx, |view, cx| view.delete(&id, cx)),
                    )),
            )
    }

    fn settings_body(&self, cx: &Context<Self>) -> Div {
        let model = self.model.clone();
        let config = self.model.read(cx).core.config.get();
        let installed = loginitem::app_bundle().is_some();
        let mut rows = card(cx);
        // 系统通知靠 macOS 的通知中心；别的系统上没有，就只在应用里提醒
        if cfg!(target_os = "macos") {
            rows = rows.child(setting_row(
                ::djg_l10n::t!("系统通知"),
                if installed {
                    ::djg_l10n::t!("有新的提醒时在系统通知中心弹一条，只写状态，不含命令、差异或回复内容。关掉时，定时任务仍按「设置 → 定时任务」里的开关通知。")
                } else {
                    ::djg_l10n::t!("只有从安装包启动的应用才能设置")
                },
                Switch::new("notice-system").checked(config.notifications.system).disabled(!installed).on_change({
                    let model = model.clone();
                    move |on, window, cx| {
                        let on = *on;
                        update_config(&model, window, cx, move |c| c.notifications.system = on);
                        if on && model.read(cx).core.config.get().notifications.system {
                            crate::notifications::request_permission();
                        }
                    }
                }),
                cx,
            ));
        }
        for (ix, kind) in KINDS.into_iter().enumerate() {
            let muted = config.notifications.is_muted(kind);
            rows = rows.child(setting_row(
                kind_name(kind),
                kind_about(kind),
                Switch::new(("notice-kind-on", ix)).checked(!muted).on_change({
                    let model = model.clone();
                    move |on, window, cx| {
                        let on = *on;
                        update_config(&model, window, cx, move |c| set_muted(c, kind, !on))
                    }
                }),
                cx,
            ));
        }
        v_flex()
            .gap_3()
            .child(rows)
            .child(note(::djg_l10n::t!("关掉的种类仍会记在通知中心里，只是不计入未读，也不弹系统通知。"), cx))
    }
}

impl Render for NoticeCenter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rev = self.model.read(cx).notes_rev;
        if self.loaded != Some((rev, self.kind, self.unread_only)) {
            self.reload(cx);
        }
        let body = match self.page {
            Page::List => self.list_body(cx),
            Page::Settings => self.settings_body(cx),
        };
        v_flex()
            .size_full()
            .min_h_0()
            .gap_3()
            .p_4()
            .child(hint(
                ::djg_l10n::t!(
                    "只记状态和跳转位置，不保存命令、差异、文件内容或回复；批准或拒绝只能在对话里的审批卡片上进行。"
                ),
                cx,
            ))
            .child(self.header(cx))
            .when(self.page == Page::List, |this| this.child(self.filters(cx)))
            .child(v_flex().id("notice-body").flex_1().min_h_0().overflow_y_scroll().gap_2().child(body))
    }
}

/// 把某一类提醒静音，或取消静音。
fn set_muted(config: &mut Config, kind: &str, muted: bool) {
    let list = &mut config.notifications.muted;
    list.retain(|item| item != kind);
    if muted {
        list.push(kind.to_owned());
    }
}

/// 列表上的短标签。
fn kind_label(kind: &str) -> &'static str {
    match kind {
        "approval" => ::djg_l10n::t!("审批"),
        "failure" => ::djg_l10n::t!("失败"),
        "budget" => ::djg_l10n::t!("预算"),
        "storage" => ::djg_l10n::t!("存储"),
        "summary" => ::djg_l10n::t!("检查组"),
        _ => ::djg_l10n::t!("提醒"),
    }
}

fn kind_tag(kind: &str, cx: &App) -> impl IntoElement {
    let tone = match kind {
        "failure" => Tone::Bad,
        "summary" => Tone::Info,
        "approval" | "budget" | "storage" => Tone::Warn,
        _ => Tone::Quiet,
    };
    tag(tone, kind_label(kind), cx)
}

/// 设置里每一种的名字。
fn kind_name(kind: &str) -> &'static str {
    match kind {
        "approval" => ::djg_l10n::t!("等你审批"),
        "failure" => ::djg_l10n::t!("运行失败"),
        "budget" => ::djg_l10n::t!("预算"),
        "storage" => ::djg_l10n::t!("存储故障"),
        "summary" => ::djg_l10n::t!("检查组汇总"),
        _ => ::djg_l10n::t!("其他"),
    }
}

/// 设置里每一种的说明。
fn kind_about(kind: &str) -> &'static str {
    match kind {
        "approval" => ::djg_l10n::t!("有操作或问题在等你回答；Agent 会一直停在那里。"),
        "failure" => ::djg_l10n::t!("你发起的一轮没有做完（鉴权、网络、模型报错等）；自己点停止不算。"),
        "budget" => ::djg_l10n::t!("预算用到 80% 和 100% 时。"),
        "storage" => ::djg_l10n::t!("对话存不进磁盘（空间满了、没有权限）时，每天最多一条。"),
        "summary" => ::djg_l10n::t!("检查组这一批全部跑完时。"),
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use djg_core::event::{HarnessEvent, LiveEvent};
    use djg_core::interaction::{ApprovalRequest, Risk};
    use djg_core::schedule::{Schedule, Task};
    use djg_core::tool::ToolKind;
    use djg_plugins::workbench::notify::Notification;
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{NoticeCenter, set_muted};
    use crate::model::{Model, system_text};
    use crate::settings::update_config;
    use crate::testkit::{boot, draw, open};

    fn note(key: &str, kind: &str) -> Notification {
        let mut note = Notification::new(key, kind, format!("title {key}"));
        note.body = "first line\nsecond line".into();
        note
    }

    fn request(id: &str, root: &str) -> ApprovalRequest {
        ApprovalRequest {
            id: id.into(),
            session_id: root.into(),
            root_session_id: root.into(),
            call_id: "c1".into(),
            tool: "bash".into(),
            tool_kind: ToolKind::Execute,
            summary: "ls".into(),
            detail: None,
            paths: Vec::new(),
            reason: "r".into(),
            risk: Risk::Normal,
            scope_label: None,
            policy_revision: 1,
            args_digest: "d".into(),
            restore: None,
        }
    }

    fn unread_of(cx: &mut TestAppContext, model: &gpui_kit::Entity<Model>) -> u32 {
        model.read_with(cx, |m, _| m.unread_notes)
    }

    #[gpui_kit::test]
    fn the_list_filters_by_kind_and_by_unread(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        for (key, kind) in [("a", "approval"), ("f", "failure"), ("b", "budget"), ("s1", "summary"), ("s2", "summary")]
        {
            core.workbench.notify(&note(key, kind)).unwrap();
        }
        let read = core.workbench.notifications(Some("budget"), false, 5).unwrap().remove(0);
        core.workbench.mark_notifications_read(&[read.id]).unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |_, cx| cx.new(|cx| NoticeCenter::new(model.clone(), cx)));
        draw(cx, window);

        assert_eq!(view.read_with(cx, |v, _| v.notes.len()), 5);
        // approval、failure、budget、storage、summary 的未读数
        assert_eq!(view.read_with(cx, |v, _| v.unread), [1, 1, 0, 0, 2]);

        // 只看检查组
        view.update(cx, |v, cx| v.set_filter(5, false, cx));
        draw(cx, window);
        assert_eq!(view.read_with(cx, |v, _| v.notes.len()), 2);
        // 只看未读（全部种类）：已读的预算不在
        view.update(cx, |v, cx| v.set_filter(0, true, cx));
        draw(cx, window);
        let kinds = view.read_with(cx, |v, _| v.notes.iter().map(|n| n.kind.clone()).collect::<Vec<_>>());
        assert_eq!(kinds.len(), 4);
        assert!(!kinds.iter().any(|kind| kind == "budget"), "{kinds:?}");
        // 种类和未读叠加
        view.update(cx, |v, cx| v.set_filter(3, true, cx));
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| v.notes.is_empty()), "the only budget note is already read");
    }

    #[gpui_kit::test]
    fn notes_can_be_read_deleted_and_cleared_and_the_counts_follow(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        for key in ["k0", "k1", "k2", "k3"] {
            core.workbench.notify(&note(key, "failure")).unwrap();
        }
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        assert_eq!(unread_of(cx, &model), 4);
        let (window, view) = open(cx, |_, cx| cx.new(|cx| NoticeCenter::new(model.clone(), cx)));
        draw(cx, window);

        let ids = view.read_with(cx, |v, _| v.notes.iter().map(|n| n.id.clone()).collect::<Vec<_>>());
        view.update(cx, |v, cx| v.mark_read(vec![ids[0].clone()], cx));
        assert_eq!(unread_of(cx, &model), 3);
        view.update(cx, |v, cx| v.delete(&ids[1], cx));
        assert_eq!(unread_of(cx, &model), 2, "deleting an unread note lowers the count");
        draw(cx, window);
        assert_eq!(view.read_with(cx, |v, _| v.notes.len()), 3, "the list reloaded without the deleted one");

        view.update(cx, |v, cx| v.mark_all_read(cx));
        assert_eq!(unread_of(cx, &model), 0);
        cx.update_window(window, |_, window, cx| view.update(cx, |v, cx| v.clear_read(window, cx))).unwrap();
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| v.notes.is_empty()), "read notes are cleared");
    }

    #[gpui_kit::test]
    fn an_approval_note_shows_whether_it_still_waits(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        let mut approval = note("approval:i1", "approval");
        approval.session_id = Some("root".into());
        core.workbench.notify(&approval).unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |_, cx| cx.new(|cx| NoticeCenter::new(model.clone(), cx)));

        let live = |event| HarnessEvent::Live { session_id: "root".into(), event };
        model.update(cx, |m, cx| m.apply(vec![live(LiveEvent::ApprovalRequested(request("i1", "root")))], cx));
        assert!(model.read_with(cx, |m, _| m.interaction_pending("i1")));
        draw(cx, window);
        model.update(cx, |m, cx| m.apply(vec![live(LiveEvent::InteractionResolved { id: "i1".into() })], cx));
        assert!(!model.read_with(cx, |m, _| m.interaction_pending("i1")));
        draw(cx, window);
        assert_eq!(view.read_with(cx, |v, _| v.notes.len()), 1);
    }

    #[gpui_kit::test]
    fn muting_a_kind_is_saved_in_the_config(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |_, cx| cx.new(|cx| NoticeCenter::new(model.clone(), cx)));
        view.update(cx, |v, cx| {
            v.page = super::Page::Settings;
            cx.notify();
        });
        draw(cx, window);

        let muted =
            |cx: &mut TestAppContext| model.read_with(cx, |m, _| m.core.config.get().notifications.muted.clone());
        cx.update_window(window, |_, window, cx| {
            update_config(&model, window, cx, |c| set_muted(c, "budget", true));
            update_config(&model, window, cx, |c| set_muted(c, "budget", true));
            update_config(&model, window, cx, |c| set_muted(c, "summary", true));
        })
        .unwrap();
        assert_eq!(muted(cx), ["budget", "summary"], "muting twice does not duplicate");
        cx.update_window(window, |_, window, cx| update_config(&model, window, cx, |c| set_muted(c, "budget", false)))
            .unwrap();
        assert_eq!(muted(cx), ["summary"]);
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn opening_a_session_reads_its_approval_and_failure_notes_only(cx: &mut TestAppContext) {
        let (rig, core) = boot(&[]);
        let session = core.harness.new_session(rig.dir.clone()).unwrap();
        for (key, kind, sid) in [
            ("approval:i1", "approval", Some(&session.id)),
            ("failure:r1:auth", "failure", Some(&session.id)),
            ("budget:day:80", "budget", Some(&session.id)),
            ("failure:r2:auth", "failure", None),
        ] {
            let mut n = note(key, kind);
            n.session_id = sid.cloned();
            core.workbench.notify(&n).unwrap();
        }
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        assert_eq!(unread_of(cx, &model), 4);
        let id = session.id.clone();
        model.update(cx, |m, cx| m.select(Some(id), cx));
        assert_eq!(unread_of(cx, &model), 2, "the budget note and the note without a session stay unread");
    }

    #[gpui_kit::test]
    fn a_note_for_the_session_in_front_is_read_at_once_only_while_the_app_is_active(cx: &mut TestAppContext) {
        let (rig, core) = boot(&[]);
        let session = core.harness.new_session(rig.dir.clone()).unwrap();
        let workbench = core.workbench.clone();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let id = session.id.clone();
        model.update(cx, |m, cx| m.select(Some(id), cx));

        let mut approval = note("approval:i1", "approval");
        approval.session_id = Some(session.id.clone());
        workbench.notify(&approval).unwrap();
        // 没有窗口在前台：用户不一定看着，要留着
        model.update(cx, |m, cx| m.apply(vec![HarnessEvent::NotesChanged], cx));
        assert_eq!(unread_of(cx, &model), 1);

        // 窗口在前台、又正看着这个会话：已经亲眼看到了
        let (window, _view) = open(cx, |_, cx| cx.new(|cx| NoticeCenter::new(model.clone(), cx)));
        cx.update_window(window, |_, window, _| window.activate_window()).unwrap();
        let mut failure = note("failure:r1:auth", "failure");
        failure.session_id = Some(session.id.clone());
        workbench.notify(&failure).unwrap();
        model.update(cx, |m, cx| m.apply(vec![HarnessEvent::NotesChanged], cx));
        assert_eq!(unread_of(cx, &model), 0, "both notes of the session in front are read");
    }

    #[gpui_kit::test]
    fn only_unattended_notes_follow_the_schedule_notification_switch(cx: &mut TestAppContext) {
        let (rig, core) = boot(&[]);
        let mine = core.harness.new_session(rig.dir.clone()).unwrap();
        let task = Task::new("nightly", "check", Schedule::Every { minutes: 5 }, 0);
        let scheduled = core.harness.new_scheduled_session(rig.dir.clone(), &task, "nightly".into()).unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));

        let with_session = |key: &str, sid: &str| {
            let mut n = note(key, "failure");
            n.session_id = Some(sid.into());
            n
        };
        model.read_with(cx, |m, _| {
            assert!(m.unattended(&with_session("a", &scheduled.id)), "a scheduled run runs without anyone watching");
            assert!(!m.unattended(&with_session("b", &mine.id)), "my own session is attended");
            assert!(m.unattended(&note("summary:g:1", "summary")), "a group summary comes from the scheduler");
            assert!(m.unattended(&note("skip:t:1", "failure")), "a skipped run comes from the scheduler");
            assert!(!m.unattended(&note("storage:save:today", "storage")), "a storage problem concerns the user");
        });
    }

    #[test]
    fn system_notifications_carry_status_only() {
        let mut approval = note("approval:i1", "approval");
        approval.body = "a command is waiting for you".into();
        assert_eq!(system_text(&approval), "title approval:i1", "approvals show the title only");
        let mut storage = note("storage:save:today", "storage");
        storage.body = "os error 28 at /Users/someone/.dajieguo".into();
        assert_eq!(system_text(&storage), "title storage:save:today", "paths from errors stay inside the app");
        let failure = note("failure:r1:auth", "failure");
        let text = system_text(&failure);
        assert!(text.contains("title failure:r1:auth") && text.contains("first line"), "{text}");
        assert!(!text.contains("second line"), "only the first line of the body is shown: {text}");
    }
}
