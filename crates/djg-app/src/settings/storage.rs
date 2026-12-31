//! 本机存储统计、保留规则、容量上限、清理预览与历史、异常体检和数据库维护。

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::SystemTime;

use djg_plugins::config::CleanupSettings;
use djg_plugins::storage::{
    self, CleanupClaim, CleanupHistoryEntry, CleanupPlan, CleanupResult, CleanupRunState, CleanupStatus, Kind,
    Overview, RecoveredPolicy, SessionUsage,
};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;

use super::SettingsView;
use crate::kit::{self, Segmented, card, hint, note, section, setting_row, tag};
use crate::prelude::*;
use crate::theme::Tone;

mod diag;
mod logic;
mod maintenance;

use diag::DiagState;
use maintenance::DbMaintState;

const PAGE_SIZE: usize = 20;
const PREVIEW_COLLAPSED: usize = 5;
const PREVIEW_SEARCH_LIMIT: usize = 50;
const ATTACHMENTS: [Kind; 3] = [Kind::Screenshots, Kind::Outputs, Kind::Checkpoints];

#[derive(Default)]
pub(super) struct StoragePanel {
    overview: Option<Rc<Overview>>,
    status: CleanupStatus,
    status_error: Option<String>,
    scanning: bool,
    previewing: bool,
    revision: u64,
    filter: usize,
    sort: usize,
    page: usize,
    search: Option<Entity<InputState>>,
    _search_sub: Option<Subscription>,
    plan: Option<Rc<CleanupPlan>>,
    // S05 容量上限与磁盘提醒
    cap_total_mb: Option<Entity<InputState>>,
    cap_session_mb: Option<Entity<InputState>>,
    cap_disk_mb: Option<Entity<InputState>>,
    _cap_subs: Vec<Subscription>,
    // S04 预览展开、搜索与逐项排除
    preview_expanded: bool,
    preview_search: Option<Entity<InputState>>,
    _preview_search_sub: Option<Subscription>,
    preview_excluded: HashSet<String>,
    // S02 待恢复认领与 S03 历史
    pending_claim: Option<CleanupClaim>,
    history: Vec<CleanupHistoryEntry>,
    // P0 #1/#2 手动清理执行跟踪、结果与失效提示
    model_sub: Option<Subscription>,
    watching_cleanup: bool,
    saw_cleaning_running: bool,
    last_result: Option<CleanupResult>,
    stale_plan: Option<(String, String)>,
    // S06 体检与 S10 数据库维护
    diag: DiagState,
    db: DbMaintState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Retention {
    Interval,
    Archives,
    Screenshots,
    Outputs,
    Checkpoints,
    Logs,
}

impl Retention {
    fn id(self) -> &'static str {
        match self {
            Self::Interval => "storage-interval",
            Self::Archives => "storage-archives",
            Self::Screenshots => "storage-screenshots",
            Self::Outputs => "storage-outputs",
            Self::Checkpoints => "storage-checkpoints",
            Self::Logs => "storage-logs",
        }
    }

    fn field(self, settings: &mut CleanupSettings) -> &mut u32 {
        match self {
            Self::Interval => &mut settings.interval_days,
            Self::Archives => &mut settings.archived_days,
            Self::Screenshots => &mut settings.screenshot_days,
            Self::Outputs => &mut settings.output_days,
            Self::Checkpoints => &mut settings.checkpoint_days,
            Self::Logs => &mut settings.log_days,
        }
    }

    fn label(self, days: u32) -> String {
        if self == Self::Interval {
            return ::djg_l10n::t!("每 {days} 天"; days: days.clamp(1, storage::MAX_DAYS));
        }
        if days == 0 || days > storage::MAX_DAYS {
            return ::djg_l10n::t!("一直保留").to_string();
        }
        ::djg_l10n::t!("{days} 天"; days: days)
    }
}

fn reset_preview_selection(storage: &mut StoragePanel) {
    storage.preview_excluded.clear();
    storage.preview_expanded = false;
}

fn skip_summary_text(pairs: &[(&'static str, usize)]) -> String {
    pairs.iter().map(|(label, count)| format!("{label} {count}")).collect::<Vec<_>>().join(" · ")
}

impl SettingsView {
    pub(super) fn open_storage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage.search.is_none() {
            let search = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("搜索会话标题或编号")));
            self.storage._search_sub = Some(cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.storage.page = 0;
                    cx.notify();
                }
            }));
            self.storage.search = Some(search);
        }
        if self.storage.preview_search.is_none() {
            let input = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("搜索会话标题或编号")));
            self.storage._preview_search_sub = Some(cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
            self.storage.preview_search = Some(input);
        }
        if self.storage.cap_total_mb.is_none() {
            let cfg = self.model.read(cx).core.config.get().storage.clone();
            let make_input = |value: u64, window: &mut Window, cx: &mut Context<Self>| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(::djg_l10n::t!("非负整数 MB，0 表示关闭"))
                        .default_value(logic::bytes_to_mb_text(value))
                })
            };
            let total = make_input(cfg.max_total_attachment_bytes, window, cx);
            let session = make_input(cfg.max_session_attachment_bytes, window, cx);
            let disk = make_input(cfg.min_free_disk_bytes, window, cx);
            for input in [&total, &session, &disk] {
                self.storage._cap_subs.push(cx.subscribe_in(
                    input,
                    window,
                    |this, _, event: &InputEvent, window, cx| {
                        if matches!(event, InputEvent::PressEnter { .. }) {
                            this.save_capacity_limits(window, cx);
                        }
                    },
                ));
            }
            self.storage.cap_total_mb = Some(total);
            self.storage.cap_session_mb = Some(session);
            self.storage.cap_disk_mb = Some(disk);
        }
        if self.storage.model_sub.is_none() {
            self.storage.model_sub = Some(cx.observe(&self.model, |this, model, cx| {
                let running = model.read(cx).storage_cleanup_running;
                this.on_model_cleanup_state(running, cx);
            }));
        }
        if self.storage.db.usage.is_none() && !self.storage.db.loading {
            self.refresh_db_usage(cx);
        }
        let revision = self.model.read(cx).storage_cleanup_rev;
        if !self.storage.scanning && (self.storage.overview.is_none() || self.storage.revision != revision) {
            self.storage.plan = None;
            reset_preview_selection(&mut self.storage);
            self.refresh_storage(window, cx);
        }
    }

    pub(super) fn refresh_storage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage.scanning {
            return;
        }
        let model = self.model.read(cx);
        let paths = model.core.paths.clone();
        let revision = model.storage_cleanup_rev;
        self.storage.scanning = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let (overview, status, history, claim) = cx
                .background_executor()
                .spawn({
                    let paths = paths.clone();
                    async move {
                        let overview = storage::scan(&paths);
                        let status = storage::read_status(&paths);
                        let history = storage::read_history(&paths).unwrap_or_default();
                        let claim = storage::read_pending_claim(&paths).ok().flatten();
                        (overview, status, history, claim)
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.storage.overview = Some(Rc::new(overview));
                match status {
                    Ok(status) => {
                        if this.storage.history.is_empty() && !status.history.is_empty() {
                            this.storage.history = status.history.clone();
                        }
                        this.storage.status = status;
                        this.storage.status_error = None;
                    }
                    Err(e) => this.storage.status_error = Some(e.to_string()),
                }
                this.storage.history = history;
                this.storage.pending_claim = claim;
                this.storage.scanning = false;
                this.storage.revision = revision;
                cx.notify();
            });
        })
        .detach();
    }

    fn on_model_cleanup_state(&mut self, running: bool, cx: &mut Context<Self>) {
        if !self.storage.watching_cleanup {
            return;
        }
        if running {
            self.storage.saw_cleaning_running = true;
            return;
        }
        if !self.storage.saw_cleaning_running {
            return;
        }
        self.storage.watching_cleanup = false;
        self.storage.saw_cleaning_running = false;
        let model = self.model.read(cx);
        let error = model.storage_cleanup_error.clone();
        let paths = model.core.paths.clone();
        if let Some(err) = error {
            if let Some(code) = logic::stale_code_from_message(&err) {
                self.storage.stale_plan = Some((code.to_string(), err));
                self.storage.plan = None;
                reset_preview_selection(&mut self.storage);
            }
            cx.notify();
            return;
        }
        self.storage.stale_plan = None;
        self.storage.plan = None;
        reset_preview_selection(&mut self.storage);
        cx.spawn(async move |this, cx| {
            let (overview, status, history, claim) = cx
                .background_executor()
                .spawn(async move {
                    let overview = storage::scan(&paths);
                    let status = storage::read_status(&paths);
                    let history = storage::read_history(&paths).unwrap_or_default();
                    let claim = storage::read_pending_claim(&paths).ok().flatten();
                    (overview, status, history, claim)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.storage.overview = Some(Rc::new(overview));
                if let Ok(status) = status {
                    this.storage.last_result = status.last_run.clone();
                    if this.storage.history.is_empty() {
                        this.storage.history = status.history.clone();
                    }
                    this.storage.status = status;
                    this.storage.status_error = None;
                }
                this.storage.history = history;
                this.storage.pending_claim = claim;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn preview_cleanup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        if model.storage_cleanup_running || self.storage.previewing {
            return;
        }
        let paths = model.core.paths.clone();
        let protected = model.storage_protected();
        let settings = model.core.config.get().storage.clone();
        self.storage.previewing = true;
        self.storage.plan = None;
        self.storage.stale_plan = None;
        self.storage.last_result = None;
        reset_preview_selection(&mut self.storage);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let used_settings = settings.clone();
            let result = cx
                .background_executor()
                .spawn(async move { storage::preview(&paths, &used_settings, &protected, SystemTime::now()) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.storage.previewing = false;
                if this.model.read(cx).core.config.get().storage == settings {
                    match result {
                        Ok(plan) => {
                            reset_preview_selection(&mut this.storage);
                            this.storage.plan = Some(Rc::new(plan));
                        }
                        Err(e) => kit::fail(window, cx, ::djg_l10n::t!("无法预览清理：{e}"; e: e)),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn rescan_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.storage.stale_plan = None;
        self.storage.last_result = None;
        if self.model.read(cx).core.config.get().storage.has_rules() {
            self.preview_cleanup(window, cx);
        } else {
            self.refresh_storage(window, cx);
            kit::info(window, cx, ::djg_l10n::t!("存储统计已刷新，请重新预览要清理的内容"));
        }
        cx.notify();
    }

    fn execute_manual_plan(&mut self, plan: CleanupPlan, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.read(cx).storage_cleanup_running {
            kit::warn(window, cx, ::djg_l10n::t!("正在清理存储…"));
            return;
        }
        if let Err(stale) = plan.check_fresh(SystemTime::now()) {
            self.storage.stale_plan = Some((stale.code, stale.detail));
            self.storage.plan = None;
            reset_preview_selection(&mut self.storage);
            kit::warn(window, cx, ::djg_l10n::t!("预览已失效，已取消本次删除，请重新扫描"));
            cx.notify();
            return;
        }
        self.storage.stale_plan = None;
        self.storage.last_result = None;
        self.storage.plan = None;
        reset_preview_selection(&mut self.storage);
        self.storage.watching_cleanup = true;
        self.storage.saw_cleaning_running = true;
        self.model.update(cx, |model, cx| model.run_storage_cleanup(Some(plan), cx));
        cx.notify();
    }

    fn save_retention(&mut self, edit: impl FnOnce(&mut CleanupSettings), window: &mut Window, cx: &mut Context<Self>) {
        let result = self.model.read(cx).core.config.update(|c| edit(&mut c.storage));
        match result {
            Ok(()) => {
                self.storage.plan = None;
                reset_preview_selection(&mut self.storage);
                self.model.update(cx, |model, cx| model.config_changed(cx));
            }
            Err(e) => kit::fail(window, cx, ::djg_l10n::t!("保存设置失败：{e}"; e: e)),
        }
        cx.notify();
    }

    fn save_capacity_limits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(total_in), Some(session_in), Some(disk_in)) =
            (self.storage.cap_total_mb.clone(), self.storage.cap_session_mb.clone(), self.storage.cap_disk_mb.clone())
        else {
            return;
        };
        let total_text = total_in.read(cx).value().to_string();
        let session_text = session_in.read(cx).value().to_string();
        let disk_text = disk_in.read(cx).value().to_string();
        let total = match logic::parse_mb_bytes(&total_text) {
            Ok(v) => v,
            Err(e) => {
                kit::fail(window, cx, ::djg_l10n::t!("附件总量上限无效：{e}"; e: e));
                return;
            }
        };
        let session = match logic::parse_mb_bytes(&session_text) {
            Ok(v) => v,
            Err(e) => {
                kit::fail(window, cx, ::djg_l10n::t!("单会话附件上限无效：{e}"; e: e));
                return;
            }
        };
        let disk = match logic::parse_mb_bytes(&disk_text) {
            Ok(v) => v,
            Err(e) => {
                kit::fail(window, cx, ::djg_l10n::t!("磁盘剩余空间提醒阈值无效：{e}"; e: e));
                return;
            }
        };
        self.save_retention(
            move |s| {
                s.max_total_attachment_bytes = total;
                s.max_session_attachment_bytes = session;
                s.min_free_disk_bytes = disk;
            },
            window,
            cx,
        );
        kit::ok(window, cx, ::djg_l10n::t!("容量设置已保存"));
    }

    fn set_automatic(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !on {
            self.save_retention(|settings| settings.automatic = false, window, cx);
            return;
        }
        let this = cx.entity();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("开启自动清理"),
            ::djg_l10n::t!("应用运行时会定期执行下方的保留规则。已过期的数据可能在下次检查时删除，清理后无法恢复。"),
            ::djg_l10n::t!("开启"),
            true,
            move |window, cx| {
                this.update(cx, |this, cx| this.save_retention(|settings| settings.automatic = true, window, cx))
            },
        );
    }

    fn set_archive_rule(
        &mut self,
        days: Option<u32>,
        scheduled_only: Option<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.model.read(cx).core.config.get();
        let old = &current.storage;
        let edit = move |settings: &mut CleanupSettings| {
            if let Some(days) = days {
                settings.archived_days = days;
            }
            if let Some(scheduled_only) = scheduled_only {
                settings.scheduled_only = scheduled_only;
            }
        };
        let broader = days.is_some_and(|days| days > 0 && (old.archived_days == 0 || days < old.archived_days))
            || (old.archived_days > 0 && old.scheduled_only && scheduled_only == Some(false));
        if old.automatic && broader {
            let this = cx.entity();
            kit::confirm(
                window,
                cx,
                ::djg_l10n::t!("修改归档删除规则"),
                ::djg_l10n::t!("新规则可能永久删除更多归档会话，包含对话和附件。"),
                ::djg_l10n::t!("保存"),
                true,
                move |window, cx| this.update(cx, |this, cx| this.save_retention(edit, window, cx)),
            );
        } else {
            self.save_retention(edit, window, cx);
        }
    }

    fn choose_days(&mut self, field: Retention, days: u32, window: &mut Window, cx: &mut Context<Self>) {
        if field == Retention::Archives {
            self.set_archive_rule(Some(days), None, window, cx);
        } else {
            self.save_retention(move |settings| *field.field(settings) = days, window, cx);
        }
    }

    fn retention_picker(
        &self,
        field: Retention,
        days: u32,
        disabled: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let this = cx.entity();
        Button::new(field.id())
            .small()
            .outline()
            .label(field.label(days))
            .dropdown_caret(true)
            .disabled(disabled)
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.min_w(px(140.));
                let options: &[u32] =
                    if field == Retention::Interval { &[1, 3, 7, 14, 30] } else { &[0, 7, 14, 30, 60, 90, 180, 365] };
                for &option in options {
                    let this = this.clone();
                    menu = menu.item(PopupMenuItem::new(field.label(option)).checked(days == option).on_click(
                        move |_, window, cx| this.update(cx, |this, cx| this.choose_days(field, option, window, cx)),
                    ));
                }
                let this = this.clone();
                menu.separator().item(PopupMenuItem::new(::djg_l10n::t!("自定义天数…")).on_click(
                    move |_, window, cx| {
                        let this = this.clone();
                        kit::prompt(
                            window,
                            cx,
                            ::djg_l10n::t!("自定义天数"),
                            ::djg_l10n::t!("输入 1 到 {max} 之间的整数"; max: storage::MAX_DAYS),
                            days.clamp(1, storage::MAX_DAYS).to_string(),
                            ::djg_l10n::t!("保存"),
                            move |value, window, cx| {
                                let days = value
                                    .trim()
                                    .parse::<u32>()
                                    .ok()
                                    .filter(|n| (1..=storage::MAX_DAYS).contains(n))
                                    .ok_or_else(
                                        || ::djg_l10n::t!("输入 1 到 {max} 之间的整数"; max: storage::MAX_DAYS),
                                    )?;
                                this.update(cx, |this, cx| this.choose_days(field, days, window, cx));
                                Ok(())
                            },
                        );
                    },
                ))
            })
    }

    fn confirm_plan(
        &mut self,
        plan: Rc<CleanupPlan>,
        title: String,
        message: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity();
        kit::confirm(window, cx, title, message, ::djg_l10n::t!("清理"), true, move |window, cx| {
            this.update(cx, |this, cx| this.execute_manual_plan((*plan).clone(), window, cx));
        });
    }

    fn retry_pending_claim(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.model.read(cx).storage_cleanup_running {
            return;
        }
        self.storage.watching_cleanup = true;
        self.storage.saw_cleaning_running = true;
        self.storage.last_result = None;
        self.model.update(cx, |model, cx| model.run_storage_cleanup(None, cx));
        cx.notify();
    }

    fn confirm_clear_claim(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = self.model.read(cx).core.paths.clone();
        let this = cx.entity();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("放弃未完成清理的重试记录"),
            ::djg_l10n::t!("清除后下次自动清理会按当前规则重新扫描；已经删除的内容不会恢复。"),
            ::djg_l10n::t!("清除记录"),
            true,
            move |window, cx| {
                let paths = paths.clone();
                this.update(cx, |_, cx| {
                    cx.spawn_in(window, async move |this, cx| {
                        let result =
                            cx.background_executor().spawn(async move { storage::clear_pending_claim(&paths) }).await;
                        let _ = this.update_in(cx, |this, window, cx| match result {
                            Ok(_) => {
                                this.storage.pending_claim = None;
                                kit::ok(window, cx, ::djg_l10n::t!("已清除重试记录"));
                                cx.notify();
                            }
                            Err(e) => kit::fail(window, cx, ::djg_l10n::t!("清除失败：{e}"; e: e)),
                        });
                    })
                    .detach();
                });
            },
        );
    }

    fn pending_claim_banner(&self, settings: &CleanupSettings, cx: &mut Context<Self>) -> Option<Div> {
        let claim = self.storage.pending_claim.as_ref()?;
        let this = cx.entity();
        let cleaning = self.model.read(cx).storage_cleanup_running;
        let automatic = settings.automatic;
        let state_label = match claim.state {
            CleanupRunState::Unexecuted => ::djg_l10n::t!("待执行"),
            CleanupRunState::Partial => ::djg_l10n::t!("部分完成"),
            CleanupRunState::Failed => ::djg_l10n::t!("执行失败"),
        };
        let retry = Button::new("storage-claim-retry")
            .small()
            .outline()
            .label(::djg_l10n::t!("立即继续"))
            .tooltip(::djg_l10n::t!("需开启自动清理；续跑时跳过已完成的会话"))
            .disabled(cleaning || !automatic)
            .on_click({
                let this = this.clone();
                move |_, window, cx| this.update(cx, |this, cx| this.retry_pending_claim(window, cx))
            });
        let discard = Button::new("storage-claim-clear")
            .small()
            .ghost()
            .label(::djg_l10n::t!("放弃重试"))
            .disabled(cleaning)
            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.confirm_clear_claim(window, cx)));
        let mut box_view = v_flex()
            .gap_1p5()
            .p_3()
            .rounded(px(8.))
            .bg(cx.theme().muted.opacity(0.6))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(tag(Tone::Warn, ::djg_l10n::t!("上次清理未全部完成"), cx))
                    .child(note(
                        ::djg_l10n::t!(
                            "状态：{state} · 已尝试 {attempt} 次 · 已完成 {done} 项 · 已释放约 {size}"; state: state_label, attempt: claim.attempt, done: claim.done_session_ids.len(), size: kit::file_size(claim.freed_bytes)
                        ),
                        cx,
                    )),
            )
            .child(note(
                if automatic {
                    ::djg_l10n::t!("将在下次自动清理时自动恢复重试剩余项，也可点「立即继续」现在续跑。").to_string()
                } else {
                    ::djg_l10n::t!("开启自动清理后会在下次检查时恢复重试；也可点「放弃重试」清除该记录。").to_string()
                },
                cx,
            ));
        if let Some(err) = &claim.last_error {
            box_view = box_view.child(note(::djg_l10n::t!("上次错误：{e}"; e: err), cx));
        }
        Some(box_view.child(h_flex().gap_2().justify_end().child(retry).child(discard)))
    }

    fn result_banner(&self, home_recovered: std::path::PathBuf, cx: &mut Context<Self>) -> Option<Div> {
        let result = self.storage.last_result.as_ref()?;
        let this = cx.entity();
        let mut col = v_flex()
            .gap_1()
            .p_3()
            .rounded(px(8.))
            .bg(cx.theme().muted.opacity(0.5))
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div().text_xs().font_semibold().child(if result.automatic {
                            ::djg_l10n::t!("最近一次自动清理已完成").to_string()
                        } else {
                            ::djg_l10n::t!("本次手动清理已完成").to_string()
                        }),
                    )
                    .child(
                        Button::new("storage-result-dismiss")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| {
                                this.storage.last_result = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(note(
                ::djg_l10n::t!(
                    "删除会话 {ds} 个，释放约 {size} · 删除文件 {df} 个 · 跳过文件 {sf} 个 · 失败文件 {ff} 个";
                    ds: result.deleted, size: kit::file_size(result.freed),
                    df: result.deleted_files, sf: result.skipped_files, ff: result.failed_files
                ),
                cx,
            ))
            .child(note(
                ::djg_l10n::t!("跳过 {skipped} 项 · 会话失败 {failed} 项"; skipped: result.skipped, failed: result.failed),
                cx,
            ));
        let skip_pairs = logic::aggregate_counts(result.skips.iter().map(|s| (s.reason.code(), 1)));
        if !skip_pairs.is_empty() {
            col = col.child(note(::djg_l10n::t!("跳过原因：{reasons}"; reasons: skip_summary_text(&skip_pairs)), cx));
        }
        if result.kept_recovered_files > 0 || !result.preserved_recovered.is_empty() {
            let dir = logic::recovered_save_dir(&home_recovered, "", &result.preserved_recovered);
            let count = result.kept_recovered_files.max(result.preserved_recovered.len());
            let open_dir = dir.clone();
            col = col.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(note(
                        ::djg_l10n::t!("已保留 {count} 项恢复文件，保存于 {dir}"; count: count, dir: kit::tilde(&dir)),
                        cx,
                    ))
                    .child(
                        Button::new("storage-open-preserved")
                            .ghost()
                            .xsmall()
                            .label(::djg_l10n::t!("打开目录"))
                            .on_click(move |_, _, cx| cx.reveal_path(&open_dir)),
                    ),
            );
        }
        if result.deleted_recovered_files > 0 {
            col = col.child(note(
                ::djg_l10n::t!("已按要求一并删除恢复文件 {count} 项"; count: result.deleted_recovered_files),
                cx,
            ));
        }
        if let Some(warning) = &result.disk_warning {
            col = col.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(tag(Tone::Warn, ::djg_l10n::t!("磁盘剩余空间不足"), cx))
                    .child(note(
                        ::djg_l10n::t!("当前可用 {free}，提醒阈值 {threshold}"; free: kit::file_size(warning.free_bytes), threshold: kit::file_size(warning.threshold_bytes)),
                        cx,
                    )),
            );
        }
        Some(col)
    }

    fn stale_banner(&self, cx: &mut Context<Self>) -> Option<Div> {
        let (code, detail) = self.storage.stale_plan.as_ref()?;
        let this = cx.entity();
        let reason = logic::stale_code_label(code);
        let rescan = Button::new("storage-stale-rescan")
            .small()
            .primary()
            .label(::djg_l10n::t!("重新扫描"))
            .disabled(self.model.read(cx).storage_cleanup_running || self.storage.previewing)
            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.rescan_preview(window, cx)));
        let this2 = cx.entity();
        let dismiss = Button::new("storage-stale-dismiss").small().ghost().label(::djg_l10n::t!("知道了")).on_click(
            move |_, _, cx| {
                this2.update(cx, |this, cx| {
                    this.storage.stale_plan = None;
                    cx.notify();
                })
            },
        );
        Some(
            v_flex()
                .gap_1p5()
                .p_3()
                .rounded(px(8.))
                .bg(cx.theme().muted.opacity(0.7))
                .child(
                    h_flex().gap_2().items_center().flex_wrap().child(tag(Tone::Warn, reason, cx)).child(
                        div().text_sm().font_medium().child(
                            ::djg_l10n::t!("预览已失效（{reason}），已取消本次删除，请重新扫描"; reason: reason),
                        ),
                    ),
                )
                .child(note(detail.clone(), cx))
                .child(h_flex().gap_2().justify_end().child(dismiss).child(rescan)),
        )
    }

    fn capacity_block(&self, settings: &CleanupSettings, paths: &djg_plugins::AppPaths, cx: &mut Context<Self>) -> Div {
        let this = cx.entity();
        let cap = storage::capacity_status(paths, settings, self.storage.overview.as_deref());
        let input_row = |title: &str, desc: &str, input: &Option<Entity<InputState>>, cx: &App| {
            let control = input
                .as_ref()
                .map_or_else(|| div().child(""), |input| div().w(px(140.)).child(Input::new(input).small()));
            setting_row(
                title.to_owned(),
                desc.to_owned(),
                h_flex().gap_2().items_center().child(control).child(note("MB", cx)),
                cx,
            )
        };
        let limit_text =
            |bytes: u64| if bytes == 0 { ::djg_l10n::t!("不限").to_string() } else { kit::file_size(bytes) };
        let free_text = cap.free_disk_bytes.map(kit::file_size).unwrap_or_else(|| ::djg_l10n::t!("未知").to_string());
        let mut col = v_flex()
            .gap_1()
            .pt_2()
            .child(div().text_xs().font_semibold().child(::djg_l10n::t!("容量上限与磁盘提醒")))
            .child(input_row(
                ::djg_l10n::t!("附件总量上限"),
                ::djg_l10n::t!("全部会话可清理附件总量上限，0 表示不限；超限后预览会优先挑选旧附件。"),
                &self.storage.cap_total_mb,
                cx,
            ))
            .child(input_row(
                ::djg_l10n::t!("单会话附件上限"),
                ::djg_l10n::t!("单个会话可清理附件上限，0 表示不限。"),
                &self.storage.cap_session_mb,
                cx,
            ))
            .child(input_row(
                ::djg_l10n::t!("磁盘剩余空间提醒"),
                ::djg_l10n::t!("磁盘可用空间低于该值时提醒，0 表示关闭提醒。"),
                &self.storage.cap_disk_mb,
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .items_center()
                    .child(note(::djg_l10n::t!("单位为 MB（1 MB = 1024² 字节），三个值同时校验后保存。"), cx))
                    .child(
                        Button::new("storage-save-caps")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("保存容量设置"))
                            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.save_capacity_limits(window, cx))),
                    ),
            )
            .child(
                note(
                    ::djg_l10n::t!(
                        "当前可清理附件 {cur} · 总量上限 {tl} · 单会话上限 {sl} · 磁盘可用 {free}"; cur: kit::file_size(cap.attachment_bytes), tl: limit_text(cap.total_limit_bytes), sl: limit_text(cap.session_limit_bytes), free: free_text
                    ),
                    cx,
                ),
            );
        if cap.over_total_limit {
            col = col.child(note(::djg_l10n::t!("当前可清理附件总量已超过设定的总量上限。"), cx));
        }
        if cap.over_session_limit_sessions > 0 {
            col = col.child(note(
                ::djg_l10n::t!("有 {count} 个会话超过单会话附件上限"; count: cap.over_session_limit_sessions),
                cx,
            ));
        }
        if let Some(w) = &cap.disk_warning {
            col = col.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(tag(Tone::Warn, ::djg_l10n::t!("磁盘剩余空间不足"), cx))
                    .child(note(
                        ::djg_l10n::t!("当前可用 {free}，提醒阈值 {threshold}"; free: kit::file_size(w.free_bytes), threshold: kit::file_size(w.threshold_bytes)),
                        cx,
                    )),
            );
        }
        col
    }

    fn cleanup_card(&self, mut settings: CleanupSettings, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let model = self.model.read(cx);
        let cleaning = model.storage_cleanup_running;
        let raw_error = model.storage_cleanup_error.as_ref().or(self.storage.status_error.as_ref()).cloned();
        let error =
            raw_error.filter(|e| self.storage.stale_plan.is_none() && logic::stale_code_from_message(e).is_none());
        let next = self.storage.status.next_run(&settings);
        let last_run = self.storage.status.last_run.as_ref();
        let can_preview = settings.has_rules() && !cleaning && !self.storage.previewing;
        let automatic = settings.automatic;
        let scheduled_only = settings.scheduled_only;
        let row = |field: Retention, title: &str, description: &str, settings: &mut CleanupSettings| {
            setting_row(
                title.to_owned(),
                description.to_owned(),
                self.retention_picker(field, *field.field(settings), cleaning, cx),
                cx,
            )
        };
        let scope = Segmented::new(
            "storage-archive-scope",
            [::djg_l10n::t!("所有归档"), ::djg_l10n::t!("仅定时任务")],
            usize::from(scheduled_only),
        )
        .compact()
        .on_select({
            let this = this.clone();
            move |ix, window, cx| this.update(cx, |this, cx| this.set_archive_rule(None, Some(*ix == 1), window, cx))
        });
        let preserved_root = self.model.read(cx).core.paths.preserved_recovered_dir();
        let paths = self.model.read(cx).core.paths.clone();

        let mut card_view = card(cx)
            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("保留与清理")))
            .child(setting_row(
                ::djg_l10n::t!("自动清理"),
                ::djg_l10n::t!("只在应用运行时检查。重新打开应用后，会补做一次到期清理。"),
                Switch::new("storage-automatic").checked(automatic).on_click({
                    let this = this.clone();
                    move |on, window, cx| this.update(cx, |this, cx| this.set_automatic(*on, window, cx))
                }),
                cx,
            ))
            .child(row(Retention::Interval, ::djg_l10n::t!("清理频率"), "", &mut settings))
            .child(row(
                Retention::Archives,
                ::djg_l10n::t!("归档会话"),
                ::djg_l10n::t!("从归档时间算起。到期会永久删除对话和全部附件，置顶会话会保留。"),
                &mut settings,
            ))
            .child(setting_row(::djg_l10n::t!("归档删除范围"), "", scope, cx))
            .child(row(
                Retention::Screenshots,
                ::djg_l10n::t!("截图"),
                ::djg_l10n::t!("按附件保存时间计算，清理后只保留文字说明。"),
                &mut settings,
            ))
            .child(row(
                Retention::Outputs,
                ::djg_l10n::t!("完整工具输出"),
                ::djg_l10n::t!("清理后只保留对话中可见的输出片段。"),
                &mut settings,
            ))
            .child(row(
                Retention::Checkpoints,
                ::djg_l10n::t!("恢复版本"),
                ::djg_l10n::t!("清理后无法用这些版本撤销 Agent 的文件改动。"),
                &mut settings,
            ))
            .child(row(
                Retention::Logs,
                ::djg_l10n::t!("轮换日志"),
                ::djg_l10n::t!("仅删除上一次轮换下来的应用日志。"),
                &mut settings,
            ))
            .child(self.capacity_block(&settings, &paths, cx))
            .when_some(self.pending_claim_banner(&settings, cx), |card, banner| card.child(banner))
            .child(hint(
                ::djg_l10n::t!("清理会跳过正在查看、运行、写入或有待处理消息的会话。附件规则也适用于未归档会话。"),
                cx,
            ))
            .when(automatic && settings.has_rules(), |card| {
                let next = next.filter(|at| *at > chrono::Utc::now()).map(local_time);
                card.child(note(
                    next.map_or_else(
                        || ::djg_l10n::t!("自动清理将在下次检查时运行。").to_string(),
                        |at| ::djg_l10n::t!("下次自动清理预计在 {at}"; at: at),
                    ),
                    cx,
                ))
            })
            .when_some(last_run, |card, run| {
                let time = run.finished_at.map(local_time).unwrap_or_default();
                let mode = if run.automatic { ::djg_l10n::t!("自动清理") } else { ::djg_l10n::t!("手动清理") };
                card.child(note(
                    ::djg_l10n::t!(
                        "{time} · {mode} · 删除 {deleted} 个会话 · 处理约 {size} · 跳过 {skipped} 项 · 失败 {failed} 项";
                        time: time, mode: mode, deleted: run.deleted, size: kit::file_size(run.freed),
                        skipped: run.skipped, failed: run.failed
                    ),
                    cx,
                ))
            })
            .when_some(error, |card, e| card.child(hint(::djg_l10n::t!("清理失败：{e}"; e: e), cx)))
            .when_some(self.stale_banner(cx), |card, banner| card.child(banner))
            .when_some(self.result_banner(preserved_root, cx), |card, banner| card.child(banner))
            .child(setting_row(
                ::djg_l10n::t!("按当前规则清理"),
                ::djg_l10n::t!("可以先查看本次预计清理的范围，再决定是否执行。"),
                Button::new("storage-preview")
                    .small()
                    .outline()
                    .disabled(!can_preview)
                    .label(if cleaning {
                        ::djg_l10n::t!("正在清理存储…")
                    } else if self.storage.previewing {
                        ::djg_l10n::t!("正在预览…")
                    } else {
                        ::djg_l10n::t!("预览清理")
                    })
                    .on_click(move |_, window, cx| this.update(cx, |this, cx| this.preview_cleanup(window, cx))),
                cx,
            ));
        if let Some(plan) = self.storage.plan.clone() {
            card_view = card_view.child(self.plan_view(plan, cleaning, cx));
        }
        card_view
    }

    fn plan_view(&self, plan: Rc<CleanupPlan>, cleaning: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let excluded = &self.storage.preview_excluded;
        let all_sessions: Vec<&SessionUsage> = plan.archived_sessions().collect();
        let selected_archived: Vec<&SessionUsage> =
            all_sessions.iter().copied().filter(|u| !excluded.contains(&u.id)).collect();
        let selected_archive_bytes: u64 = selected_archived.iter().map(|u| u.total()).sum();
        let selected_total = selected_archive_bytes + plan.attachment_bytes.iter().sum::<u64>() + plan.log_bytes;
        let details = ::djg_l10n::t!(
            "归档会话 {count} 个（{archives}） · 截图 {screenshots} · 完整输出 {outputs} · 恢复版本 {checkpoints} · 轮换日志 {logs}";
            count: selected_archived.len(), archives: kit::file_size(selected_archive_bytes),
            screenshots: kit::file_size(plan.attachment_bytes[0]), outputs: kit::file_size(plan.attachment_bytes[1]),
            checkpoints: kit::file_size(plan.attachment_bytes[2]), logs: kit::file_size(plan.log_bytes)
        );
        let title = if selected_archived.is_empty() && plan.is_empty() {
            ::djg_l10n::t!("没有符合规则的数据").to_string()
        } else if excluded.is_empty() {
            ::djg_l10n::t!("预计释放约 {size}"; size: kit::file_size(selected_total))
        } else {
            ::djg_l10n::t!("已排除部分会话，剩余预计释放约 {size}"; size: kit::file_size(selected_total))
        };
        let this = cx.entity();
        let execute_this = cx.entity();
        let query = self.storage.preview_search.as_ref().map(|i| i.read(cx).value().to_string()).unwrap_or_default();
        let filtered = logic::filter_sessions(&all_sessions, &query);
        let searching = !query.trim().is_empty();
        let shown: Vec<&SessionUsage> = if self.storage.preview_expanded || searching {
            filtered
                .iter()
                .copied()
                .take(if self.storage.preview_expanded { filtered.len() } else { PREVIEW_SEARCH_LIMIT })
                .collect()
        } else {
            filtered.iter().copied().take(PREVIEW_COLLAPSED).collect()
        };
        let included_total = all_sessions.iter().filter(|u| !excluded.contains(&u.id)).count();
        let expand_label =
            if self.storage.preview_expanded { ::djg_l10n::t!("收起") } else { ::djg_l10n::t!("展开全部") };
        let expand_this = this.clone();
        let select_all_this = this.clone();

        let mut view = v_flex()
            .gap_2()
            .p_3()
            .rounded(px(8.))
            .bg(cx.theme().muted.opacity(0.5))
            .child(
                h_flex().gap_2().justify_between().items_center().child(div().text_sm().font_semibold().child(title)).child(
                    Button::new("storage-execute")
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("立即清理…"))
                        .disabled(cleaning || plan.is_empty())
                        .on_click({
                            let plan = plan.clone();
                            let excluded = excluded.clone();
                            move |_, window, cx| {
                                execute_this.update(cx, |this, cx| {
                                    if !this.storage.plan.as_ref().is_some_and(|current| Rc::ptr_eq(&plan, current)) {
                                        return;
                                    }
                                    let mut adjusted = (*plan).clone();
                                    adjusted.exclude_sessions(&excluded);
                                    if adjusted.is_empty() {
                                        kit::info(window, cx, ::djg_l10n::t!("没有选中任何待清理项"));
                                        return;
                                    }
                                    let total = adjusted.archive_bytes
                                        + adjusted.attachment_bytes.iter().sum::<u64>()
                                        + adjusted.log_bytes;
                                    let details = ::djg_l10n::t!(
                                        "将释放约 {size}：归档会话 {count} 个（{archives}），截图 {screenshots}，完整输出 {outputs}，恢复版本 {checkpoints}，日志 {logs}";
                                        size: kit::file_size(total), count: adjusted.archived, archives: kit::file_size(adjusted.archive_bytes),
                                        screenshots: kit::file_size(adjusted.attachment_bytes[0]), outputs: kit::file_size(adjusted.attachment_bytes[1]),
                                        checkpoints: kit::file_size(adjusted.attachment_bytes[2]), logs: kit::file_size(adjusted.log_bytes)
                                    );
                                    let msg = if excluded.is_empty() {
                                        ::djg_l10n::t!("{details}\n删除的对话、附件和日志无法恢复。"; details: details)
                                    } else {
                                        let excl = ::djg_l10n::t!("本次已排除 {count} 个会话，不参与清理。"; count: excluded.len());
                                        format!("{details}\n{excl}\n{}", ::djg_l10n::t!("删除的对话、附件和日志无法恢复。"))
                                    };
                                    this.confirm_plan(
                                        Rc::new(adjusted),
                                        ::djg_l10n::t!("按当前规则清理").to_string(),
                                        msg,
                                        window,
                                        cx,
                                    );
                                })
                            }
                        }),
                ),
            )
            .child(note(details, cx))
            .when_some(logic::preview_ttl_text(plan.expires_at, SystemTime::now()), |view, ttl| view.child(note(ttl, cx)));

        if !plan.skip_reasons.is_empty() {
            let pairs = logic::aggregate_counts(plan.skip_reasons.iter().map(|s| (s.reason.code(), 1)));
            view = view.child(note(::djg_l10n::t!("跳过原因：{reasons}"; reasons: skip_summary_text(&pairs)), cx));
        }

        if !all_sessions.is_empty() {
            view = view
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .child(note(
                            ::djg_l10n::t!(
                                "候选会话已选 {sel} / {total} 个（勾选纳入清理，取消勾选排除）";
                                sel: included_total, total: all_sessions.len()
                            ),
                            cx,
                        ))
                        .child(
                            h_flex()
                                .gap_1()
                                .child(
                                    Button::new("storage-plan-all")
                                        .ghost()
                                        .xsmall()
                                        .label(::djg_l10n::t!("全部包含"))
                                        .disabled(excluded.is_empty())
                                        .on_click(move |_, _, cx| {
                                            select_all_this.update(cx, |this, cx| {
                                                this.storage.preview_excluded.clear();
                                                cx.notify();
                                            })
                                        }),
                                )
                                .child(
                                    Button::new("storage-plan-expand").ghost().xsmall().label(expand_label).on_click(
                                        move |_, _, cx| {
                                            expand_this.update(cx, |this, cx| {
                                                this.storage.preview_expanded = !this.storage.preview_expanded;
                                                cx.notify();
                                            })
                                        },
                                    ),
                                ),
                        ),
                )
                .when_some(self.storage.preview_search.clone(), |view, input| view.child(Input::new(&input).small()));

            let rows = shown.into_iter().enumerate().map(|(ix, usage)| {
                let id = usage.id.clone();
                let included = !excluded.contains(&id);
                let title = display_title(usage);
                let size = kit::file_size(usage.total());
                let this = this.clone();
                h_flex()
                    .gap_2()
                    .items_center()
                    .px_1()
                    .py_0p5()
                    .child(Checkbox::new(("storage-plan-item", ix)).checked(included).label(title).on_change(
                        move |on, _, cx| {
                            let id = id.clone();
                            let on = *on;
                            this.update(cx, |this, cx| {
                                if on {
                                    this.storage.preview_excluded.remove(&id);
                                } else {
                                    this.storage.preview_excluded.insert(id);
                                }
                                cx.notify();
                            });
                        },
                    ))
                    .child(div().flex_1())
                    .child(note(size, cx))
            });
            let mut list = v_flex().id("storage-plan-candidates").max_h(px(280.)).overflow_y_scroll().children(rows);
            if searching && filtered.len() > PREVIEW_SEARCH_LIMIT {
                list = list.child(note(
                    ::djg_l10n::t!("搜索匹配较多，仅显示前 {count} 个，可继续输入缩小范围"; count: PREVIEW_SEARCH_LIMIT),
                    cx,
                ));
            }
            view = view.child(list);
            if !self.storage.preview_expanded && !searching && all_sessions.len() > PREVIEW_COLLAPSED {
                view = view.child(note(
                    ::djg_l10n::t!("另有 {count} 个归档会话"; count: all_sessions.len() - PREVIEW_COLLAPSED),
                    cx,
                ));
            }
            if included_total == 0 {
                view = view.child(hint(::djg_l10n::t!("所有候选会话都已排除，执行时不会清理它们。"), cx));
            }
        }

        view.when(plan.skipped > 0 || plan.failed > 0, |view| {
            view.child(note(
                ::djg_l10n::t!("预览跳过 {skipped} 项，读取失败 {failed} 项"; skipped: plan.skipped, failed: plan.failed),
                cx,
            ))
        })
    }

    fn set_never_auto_clean(&mut self, session_id: &str, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        let paths = self.model.read(cx).core.paths.clone();
        let id = session_id.to_owned();
        let had_plan = self.storage.plan.is_some();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let paths = paths.clone();
                    let id = id.clone();
                    async move { storage::set_session_never_auto_clean(&paths, &id, on) }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(()) => {
                        if had_plan {
                            this.preview_cleanup(window, cx);
                        }
                        this.refresh_storage(window, cx);
                    }
                    Err(e) => {
                        kit::fail(window, cx, ::djg_l10n::t!("保存设置失败：{e}"; e: e));
                        this.refresh_storage(window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_delete_dialog(&mut self, usage: SessionUsage, window: &mut Window, cx: &mut Context<Self>) {
        if usage.updated_at.is_none() || usage.pending {
            return;
        }
        let base_plan = storage::session_deletion(usage.clone());
        let (recovered_count, recovered_bytes) = base_plan.recovered_summary();
        let policy = Rc::new(RefCell::new(RecoveredPolicy::Keep));
        let title = display_title(&usage);
        let total_size = kit::file_size(usage.total());
        let session_id = usage.id.clone();
        let never_auto = usage.never_auto_clean || !base_plan.never_auto_clean_manual.is_empty();
        let view = cx.entity();

        window.open_dialog(cx, move |dialog, _window, _cx| {
            let current = *policy.borrow();
            let policy_for_seg = policy.clone();
            let policy_for_ok = policy.clone();
            let policy_for_btn = policy.clone();
            let seg_ix = usize::from(current == RecoveredPolicy::Delete);
            let mut body = v_flex()
                .gap_3()
                .child(note(
                    ::djg_l10n::t!("将永久删除对话和全部附件（约 {size}）。"; size: total_size),
                    _cx,
                ))
                .child(if recovered_count > 0 {
                    hint(
                        ::djg_l10n::t!("包含 {count} 项用户恢复文件（{size}）"; count: recovered_count, size: kit::file_size(recovered_bytes)),
                        _cx,
                    )
                } else {
                    hint(::djg_l10n::t!("该会话当前没有 recovered-* 恢复文件。"), _cx)
                })
                .child(Segmented::new(
                    "storage-del-recovered-policy",
                    [::djg_l10n::t!("保留恢复文件"), ::djg_l10n::t!("连同恢复文件一起删除")],
                    seg_ix,
                ).compact().on_select(move |ix, window, _| {
                    *policy_for_seg.borrow_mut() = if *ix == 1 { RecoveredPolicy::Delete } else { RecoveredPolicy::Keep };
                    window.refresh();
                }))
                .child(note(
                    if current == RecoveredPolicy::Keep {
                        ::djg_l10n::t!("恢复文件会移到数据目录 recovered/{id}/ 子目录下保留。"; id: session_id)
                    } else {
                        ::djg_l10n::t!("恢复文件会随会话一起永久删除，无法找回。").to_string()
                    },
                    _cx,
                ));
            if never_auto {
                body = body.child(note(
                    ::djg_l10n::t!("此会话已标记「永不自动清理」，手动删除仍会执行。"),
                    _cx,
                ));
            }
            let usage_for_ok = usage.clone();
            let usage_for_btn = usage.clone();
            let view_for_ok = view.clone();
            let view_for_btn = view.clone();
            dialog
                .title(::djg_l10n::t!("删除「{title}」"; title: title))
                .w(px(520.))
                .child(body)
                .on_ok(move |_, window, cx| {
                    let policy = *policy_for_ok.borrow();
                    view_for_ok.update(cx, |this, cx| {
                        this.execute_manual_plan(
                            storage::session_deletion_with(usage_for_ok.clone(), policy),
                            window,
                            cx,
                        );
                    });
                    true
                })
                .footer(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(
                            Button::new("storage-del-cancel")
                                .label(::djg_l10n::t!("取消"))
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("storage-del-confirm")
                                .danger()
                                .label(::djg_l10n::t!("删除会话"))
                                .on_click(move |_, window, cx| {
                                    let policy = *policy_for_btn.borrow();
                                    let plan = storage::session_deletion_with(usage_for_btn.clone(), policy);
                                    window.close_dialog(cx);
                                    view_for_btn.update(cx, |this, cx| this.execute_manual_plan(plan, window, cx));
                                }),
                        ),
                )
        });
    }

    fn session_row(&self, usage: &SessionUsage, disabled: bool, cx: &Context<Self>) -> impl IntoElement + use<> {
        let title = display_title(usage);
        let breakdown = ::djg_l10n::t!(
            "对话 {transcript} · 截图 {screenshots} · 完整输出 {outputs} · 恢复版本 {checkpoints}";
            transcript: kit::file_size(usage.transcript), screenshots: kit::file_size(usage.screenshots),
            outputs: kit::file_size(usage.outputs), checkpoints: kit::file_size(usage.checkpoints)
        );
        let this = cx.entity();
        let keep_this = cx.entity();
        let clean_usage = usage.clone();
        let delete_usage = usage.clone();
        let protected = disabled || usage.updated_at.is_none() || usage.pending;
        let keep_id = usage.id.clone();
        let keep_tooltip = ::djg_l10n::t!("只限制自动清理；手动删除和手动清理附件仍会执行");
        v_flex()
            .gap_1()
            .px_2p5()
            .py_2()
            .rounded(px(8.))
            .bg(cx.theme().muted.opacity(0.5))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().truncate().text_sm().font_medium().child(title))
                    .when(usage.never_auto_clean, |row| {
                        row.child(tag(Tone::Info, ::djg_l10n::t!("永不自动清理"), cx))
                    })
                    .when(usage.recovered > 0, |row| {
                        row.child(tag(Tone::Warn, ::djg_l10n::t!("恢复文件 {size}"; size: kit::file_size(usage.recovered)), cx))
                    })
                    .when(usage.pinned, |row| row.child(tag(Tone::Quiet, ::djg_l10n::t!("已置顶"), cx)))
                    .when_some(usage.archived_at, |row, at| row.child(tag(
                        Tone::Quiet, ::djg_l10n::t!("归档于 {date}"; date: local_date(at)), cx
                    )))
                    .child(div().flex_shrink_0().text_sm().child(kit::file_size(usage.total())))
                    .child(
                        Button::new(SharedString::from(format!("storage-clean-{}", usage.id)))
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("清理附件…"))
                            .dropdown_caret(true)
                            .disabled(protected || usage.reclaimable() == 0)
                            .dropdown_menu({
                                let this = this.clone();
                                move |menu, _, _| {
                                    [
                                        (::djg_l10n::t!("全部可清理附件"), ATTACHMENTS.as_slice()),
                                        (::djg_l10n::t!("截图"), &ATTACHMENTS[0..1]),
                                        (::djg_l10n::t!("完整工具输出"), &ATTACHMENTS[1..2]),
                                        (::djg_l10n::t!("恢复版本"), &ATTACHMENTS[2..3]),
                                    ]
                                    .into_iter()
                                    .filter(|(_, kinds)| kinds.iter().any(|&kind| clean_usage.size_of(kind) > 0))
                                    .fold(menu, |menu, (label, kinds)| {
                                        let this = this.clone();
                                        let usage = clean_usage.clone();
                                        let size = kit::file_size(kinds.iter().map(|&kind| usage.size_of(kind)).sum());
                                        menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                                            this.update(cx, |this, cx| this.confirm_plan(
                                                Rc::new(storage::session_attachments(usage.clone(), kinds)),
                                                ::djg_l10n::t!("清理「{title}」的附件"; title: display_title(&usage)),
                                                ::djg_l10n::t!(
                                                    "将清理「{category}」（约 {size}），保留对话文字。被清理的附件无法恢复。";
                                                    category: label, size: size
                                                ),
                                                window,
                                                cx,
                                            ))
                                        }))
                                    })
                                }
                            }),
                    )
                    .child(
                        Button::new(SharedString::from(format!("storage-delete-{}", usage.id)))
                            .small()
                            .ghost()
                            .icon(IconName::Trash)
                            .tooltip(::djg_l10n::t!("删除会话"))
                            .disabled(protected)
                            .on_click(move |_, window, cx| {
                                let usage = delete_usage.clone();
                                this.update(cx, |this, cx| this.open_delete_dialog(usage, window, cx))
                            }),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(note(breakdown, cx)))
                    .child(
                        Switch::new(SharedString::from(format!("storage-keep-{}", keep_id)))
                            .checked(usage.never_auto_clean)
                            .label(::djg_l10n::t!("永不自动清理"))
                            .tooltip(keep_tooltip)
                            .on_click(move |on, window, cx| {
                                let id = keep_id.clone();
                                let on = *on;
                                keep_this.update(cx, |this, cx| this.set_never_auto_clean(&id, on, window, cx));
                            }),
                    ),
            )
    }

    fn history_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut view = card(cx)
            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("清理历史")))
            .child(note(::djg_l10n::t!("记录最近最多 20 次自动或手动清理，新的排在前面。"), cx));
        if self.storage.history.is_empty() {
            return view.child(note(::djg_l10n::t!("还没有清理记录"), cx));
        }
        for entry in &self.storage.history {
            let time = entry.finished_at.map(local_time).unwrap_or_else(|| ::djg_l10n::t!("时间未知").to_string());
            let mode = if entry.automatic { ::djg_l10n::t!("自动清理") } else { ::djg_l10n::t!("手动清理") };
            let categories =
                entry.categories.iter().map(|c| logic::history_category_label(c)).collect::<Vec<_>>().join(" · ");
            let mut row = v_flex()
                .gap_0p5()
                .px_2p5()
                .py_2()
                .rounded(px(8.))
                .bg(cx.theme().muted.opacity(0.4))
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .flex_wrap()
                        .child(tag(if entry.automatic { Tone::Info } else { Tone::Quiet }, mode, cx))
                        .child(div().text_xs().font_medium().child(time))
                        .when(!categories.is_empty(), |r| r.child(note(categories, cx))),
                )
                .child(note(
                    ::djg_l10n::t!(
                        "释放 {size} · 删除会话 {ds} 个 · 删除文件 {df} 个 · 跳过 {sk} 项 · 失败 {fail} 项";
                        size: kit::file_size(entry.freed_bytes), ds: entry.deleted_sessions, df: entry.deleted_files, sk: entry.skipped, fail: entry.failed
                    ),
                    cx,
                ));
            let pairs = logic::aggregate_counts(entry.skip_reasons.iter().map(|s| (s.code.as_str(), s.count)));
            if !pairs.is_empty() {
                row =
                    row.child(note(::djg_l10n::t!("主要跳过原因：{reasons}"; reasons: skip_summary_text(&pairs)), cx));
            }
            if entry.recovered_kept_files > 0 {
                row = row.child(note(::djg_l10n::t!("保留恢复文件 {count} 项"; count: entry.recovered_kept_files), cx));
            }
            view = view.child(row);
        }
        view
    }

    fn sessions_card(&self, overview: &Overview, cleaning: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let query = self.storage.search.as_ref().map(|input| input.read(cx).value().trim().to_lowercase());
        let filter = self.storage.filter;
        let sort = self.storage.sort;
        let mut matches: Vec<_> = overview
            .sessions
            .iter()
            .filter(|usage| {
                (filter == 0 || (filter == 1 && !usage.archived) || (filter == 2 && usage.archived))
                    && query.as_ref().is_none_or(|query| {
                        query.is_empty()
                            || usage.title.to_lowercase().contains(query)
                            || usage.id.to_lowercase().contains(query)
                    })
            })
            .collect();
        if sort == 1 {
            matches.sort_by_key(|usage| std::cmp::Reverse(usage.updated_at));
        }
        let pages = matches.len().div_ceil(PAGE_SIZE);
        let page = self.storage.page.min(pages.saturating_sub(1));
        let protected = self.model.read(cx).storage_protected();
        let range = matches.into_iter().skip(page * PAGE_SIZE).take(PAGE_SIZE);
        let page_button = |id, label, target, disabled| {
            let this = this.clone();
            Button::new(id).small().outline().label(label).disabled(disabled).on_click(move |_, _, cx| {
                this.update(cx, |this, cx| {
                    this.storage.page = target;
                    cx.notify();
                })
            })
        };
        card(cx)
            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("按会话")))
            .child(note(::djg_l10n::t!("「永不自动清理」只影响自动规则；手动删除会话或手动清理附件不受它阻止。"), cx))
            .when_some(self.storage.search.clone(), |card, search| card.child(Input::new(&search).small()))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .justify_between()
                    .child(
                        Segmented::new(
                            "storage-filter",
                            [::djg_l10n::t!("全部"), ::djg_l10n::t!("未归档"), ::djg_l10n::t!("已归档")],
                            filter,
                        )
                        .compact()
                        .on_select({
                            let this = this.clone();
                            move |value, _, cx| {
                                this.update(cx, |this, cx| {
                                    this.storage.filter = *value;
                                    this.storage.page = 0;
                                    cx.notify();
                                })
                            }
                        }),
                    )
                    .child(
                        Segmented::new("storage-sort", [::djg_l10n::t!("占用最大"), ::djg_l10n::t!("最近更新")], sort)
                            .compact()
                            .on_select({
                                let this = this.clone();
                                move |value, _, cx| {
                                    this.update(cx, |this, cx| {
                                        this.storage.sort = *value;
                                        this.storage.page = 0;
                                        cx.notify();
                                    })
                                }
                            }),
                    ),
            )
            .children(range.map(|usage| self.session_row(usage, cleaning || protected.contains(&usage.id), cx)))
            .when(pages == 0, |card| card.child(note(::djg_l10n::t!("没有符合条件的会话"), cx)))
            .when(pages > 1, |card| {
                card.child(
                    h_flex()
                        .gap_2()
                        .justify_end()
                        .child(page_button("storage-prev", ::djg_l10n::t!("上一页"), page.saturating_sub(1), page == 0))
                        .child(note(::djg_l10n::t!("第 {page} 页，共 {total} 页"; page: page + 1, total: pages), cx))
                        .child(page_button("storage-next", ::djg_l10n::t!("下一页"), page + 1, page + 1 >= pages)),
                )
            })
    }

    pub(super) fn storage_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let model = self.model.read(cx);
        let cleaning = model.storage_cleanup_running;
        let settings = model.core.config.get().storage.clone();
        let home = model.core.paths.home.clone();
        let refresh = Button::new("storage-refresh")
            .small()
            .outline()
            .label(::djg_l10n::t!("重新统计"))
            .disabled(cleaning || self.storage.scanning)
            .on_click({
                let this = this.clone();
                move |_, window, cx| this.update(cx, |this, cx| this.refresh_storage(window, cx))
            });
        let head = section(
            ::djg_l10n::t!("存储"),
            ::djg_l10n::t!("查看本机数据占用，管理会话、附件和保留规则。"),
            refresh,
            cx,
        );
        let row = |title, description, bytes| {
            setting_row(title, description, div().text_sm().child(kit::file_size(bytes)), cx)
        };
        let totals = self.storage.overview.as_ref().map(|overview| {
            let archived = |usage: &SessionUsage| if usage.archived { usage.total() } else { 0 };
            card(cx)
                .child(setting_row(
                    ::djg_l10n::t!("已统计合计"),
                    "",
                    div().text_base().font_semibold().child(kit::file_size(overview.total())),
                    cx,
                ))
                .child(row(
                    ::djg_l10n::t!("会话与附件"),
                    ::djg_l10n::t!("含对话、截图、完整工具输出、恢复版本和其他附件"),
                    overview.sum(SessionUsage::total),
                ))
                .child(setting_row(
                    ::djg_l10n::t!("其中已归档"),
                    ::djg_l10n::t!("{count} 个会话"; count: overview.sessions.iter().filter(|usage| usage.archived).count()),
                    div().text_sm().child(kit::file_size(overview.sum(archived))),
                    cx,
                ))
                .child(row(::djg_l10n::t!("对话记录"), "", overview.sum(|s| s.transcript)))
                .child(row(::djg_l10n::t!("截图"), "", overview.sum(|s| s.screenshots)))
                .child(row(::djg_l10n::t!("完整工具输出"), "", overview.sum(|s| s.outputs)))
                .child(row(::djg_l10n::t!("恢复版本"), "", overview.sum(|s| s.checkpoints)))
                .child(row(::djg_l10n::t!("其他附件"), "", overview.sum(|s| s.other)))
                .child(row(::djg_l10n::t!("日志"), ::djg_l10n::t!("应用当前和上一次轮换的日志"), overview.logs))
                .child(setting_row(
                    ::djg_l10n::t!("网络与审计记录"),
                    ::djg_l10n::t!("网络 {network} · 审计 {audit}"; network: kit::file_size(overview.network_logs), audit: kit::file_size(overview.audit_logs)),
                    Button::new("storage-monitor").small().outline().label(::djg_l10n::t!("管理…")).on_click({
                        let this = this.clone();
                        move |_, _, cx| this.update(cx, |this, cx| this.select(super::SettingsTab::NetworkMonitor, cx))
                    }),
                    cx,
                ))
                .child(row(
                    ::djg_l10n::t!("工作台数据库"),
                    ::djg_l10n::t!("含运行记录、费用账本和提醒"),
                    overview.workbench,
                ))
        });

        let utilities = card(cx)
            .child(setting_row(
                ::djg_l10n::t!("导出对话"),
                ::djg_l10n::t!("把对话导出为 Markdown 文件。"),
                Button::new("storage-export").small().outline().label(::djg_l10n::t!("导出…")).on_click({
                    let model = self.model.clone();
                    move |_, window, cx| {
                        crate::export_dialog::open(model.clone(), crate::export_dialog::Start::Blank, window, cx)
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("本机数据目录"),
                "",
                Button::new("storage-reveal")
                    .small()
                    .outline()
                    .label(kit::reveal_label())
                    .on_click(move |_, _, cx| cx.reveal_path(&home)),
                cx,
            ));

        v_flex()
            .gap_4()
            .child(head)
            .when_some(totals, |view, totals| view.child(totals))
            .when(self.storage.overview.is_none(), |view| view.child(note(::djg_l10n::t!("正在统计…"), cx)))
            .child(self.cleanup_card(settings, cx))
            .child(self.history_card(cx))
            .when_some(self.storage.overview.as_ref(), |view, overview| {
                view.child(self.sessions_card(overview, cleaning, cx))
            })
            .child(self.diagnostics_card(self.storage.overview.as_deref(), cx))
            .child(self.db_maintenance_card(cx))
            .child(utilities)
            .child(note(
                ::djg_l10n::t!("此处只统计应用记录。项目、全局任务和独立工作目录中的文件由各自的工作区管理。"),
                cx,
            ))
            .into_any_element()
    }
}

fn display_title(usage: &SessionUsage) -> String {
    if usage.title.trim().is_empty() { usage.id.chars().take(8).collect() } else { usage.title.clone() }
}

fn local_time(at: chrono::DateTime<chrono::Utc>) -> String {
    at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string()
}

fn local_date(at: chrono::DateTime<chrono::Utc>) -> String {
    at.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use djg_core::store::SessionStore as _;
    use djg_plugins::{storage, store_jsonl::JsonlStore};
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::SettingsView;
    use crate::model::Model;
    use crate::settings::SettingsTab;
    use crate::testkit::{boot, draw, open};

    #[gpui_kit::test]
    fn the_storage_page_previews_cleans_and_rescans(cx: &mut TestAppContext) {
        let (rig, core) = boot(&[]);
        let session = core.harness.new_session(rig.dir.clone()).unwrap();
        let dir = session.artifact_dir();
        std::fs::create_dir_all(dir.join("checkpoints")).unwrap();
        std::fs::write(dir.join("shot.png"), vec![b'x'; 4000]).unwrap();
        std::fs::write(dir.join("checkpoints/a.json"), vec![b'x'; 50]).unwrap();
        std::fs::File::options()
            .write(true)
            .open(dir.join("shot.png"))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(45 * 86_400))
            .unwrap();
        drop(session);
        core.config
            .update(|c| {
                c.storage.screenshot_days = 30;
                c.storage.checkpoint_days = 0;
            })
            .unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |view, cx| view.select(SettingsTab::Storage, cx));
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
        let overview = view.read_with(cx, |view, _| view.storage.overview.clone()).expect("storage scan");
        assert_eq!(overview.sessions.len(), 1);
        assert_eq!(overview.sum(|usage| usage.screenshots), 4000);

        cx.update_window(window, |_, window, cx| view.update(cx, |view, cx| view.preview_cleanup(window, cx))).unwrap();
        cx.run_until_parked();
        let plan = view.read_with(cx, |view, _| view.storage.plan.clone()).expect("storage preview");
        assert_eq!(plan.attachment_bytes, [4000, 0, 0]);
        model.update(cx, |model, cx| model.run_storage_cleanup(Some((*plan).clone()), cx));
        cx.run_until_parked();
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
        assert!(!dir.join("shot.png").exists());
        assert!(dir.join("checkpoints/a.json").exists());
        let overview = view.read_with(cx, |view, _| view.storage.overview.clone()).expect("storage rescan");
        assert_eq!(overview.sum(|usage| usage.screenshots), 0);
        assert_eq!(overview.sum(|usage| usage.checkpoints), 50);
        assert_eq!(view.read_with(cx, |view, _| view.storage.status.last_run.as_ref().unwrap().freed), 4000);
    }

    #[gpui_kit::test]
    fn automatic_storage_cleanup_runs_without_an_open_window(cx: &mut TestAppContext) {
        let (rig, core) = boot(&[]);
        let id = core.harness.new_session(rig.dir.clone()).unwrap().id.clone();
        core.harness.release_idle_sessions();
        let store = JsonlStore::new(core.paths.sessions_dir()).unwrap();
        let mut meta = store.meta(&id).unwrap().unwrap();
        let old = chrono::Utc::now() - chrono::TimeDelta::days(45);
        meta.updated_at = old;
        meta.archived_at = Some(old);
        store.save_meta(&meta).unwrap();
        core.config
            .update(|c| {
                c.storage.automatic = true;
                c.storage.archived_days = 30;
            })
            .unwrap();
        let paths = core.paths.clone();
        let model = cx.update(|cx| {
            cx.new(|cx| {
                let model = Model::new(core, cx);
                Model::start_storage_cleanup(cx);
                model
            })
        });
        cx.run_until_parked();
        assert!(store.meta(&id).unwrap().is_some());
        cx.executor().advance_clock(Duration::from_secs(60));
        cx.run_until_parked();
        assert!(store.meta(&id).unwrap().is_none());
        assert_eq!(storage::read_status(&paths).unwrap().last_run.unwrap().deleted, 1);
        assert_eq!(model.read_with(cx, |model, _| model.storage_cleanup_rev), 1);
    }

    #[gpui_kit::test]
    fn manual_delete_keep_preserves_recovered_and_stale_plan_is_blocked(cx: &mut TestAppContext) {
        use std::fs;

        use djg_plugins::storage::RecoveredPolicy;

        let (rig, core) = boot(&[]);
        let paths = core.paths.clone();
        let session = core.harness.new_session(rig.dir.clone()).unwrap();
        let id = session.id.clone();
        let artifact_dir = session.artifact_dir().to_path_buf();
        fs::create_dir_all(&artifact_dir).unwrap();
        fs::write(artifact_dir.join("recovered-user.txt"), b"keep me").unwrap();
        drop(session);
        core.harness.release_idle_sessions();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |view, cx| view.select(SettingsTab::Storage, cx));
        for _ in 0..2 {
            draw(cx, window);
            cx.run_until_parked();
        }
        draw(cx, window);

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.set_never_auto_clean(&id, true, window, cx))
        })
        .unwrap();
        for _ in 0..3 {
            cx.run_until_parked();
            draw(cx, window);
        }
        assert!(storage::get_session_never_auto_clean(&paths, &id).unwrap());

        let usage = view.read_with(cx, |view, _| view.storage.overview.as_ref().unwrap().sessions[0].clone());
        assert!(usage.never_auto_clean);

        let store = JsonlStore::new(paths.sessions_dir()).unwrap();
        let mut stale = storage::session_deletion(usage.clone());
        stale.expires_at = Some(SystemTime::now() - Duration::from_secs(10));
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.execute_manual_plan(stale, window, cx))
        })
        .unwrap();
        assert!(view.read_with(cx, |view, _| view.storage.stale_plan.is_some()));
        assert!(store.meta(&id).unwrap().is_some(), "过期预览不得删除会话");

        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.storage.stale_plan = None;
                view.execute_manual_plan(storage::session_deletion_with(usage, RecoveredPolicy::Keep), window, cx);
            })
        })
        .unwrap();
        for _ in 0..4 {
            cx.run_until_parked();
            draw(cx, window);
        }
        assert!(store.meta(&id).unwrap().is_none(), "永不自动清理不应阻止手动删除");
        assert!(
            paths.preserved_recovered_dir().join(&id).join("recovered-user.txt").is_file(),
            "恢复文件应保留到 recovered 目录"
        );
        let result = view.read_with(cx, |view, _| view.storage.last_result.clone()).expect("cleanup result recorded");
        assert!(!result.preserved_recovered.is_empty() || result.kept_recovered_files > 0);
    }

    #[gpui_kit::test]
    fn capacity_limits_reject_invalid_input_atomically(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        let config = core.config.clone();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |view, cx| view.select(SettingsTab::Storage, cx));
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);

        let set_all =
            |view: &gpui_kit::Entity<SettingsView>, cx: &mut gpui_kit::TestAppContext, total: &str, session: &str| {
                let (total_in, session_in) = view.read_with(cx, |view, _| {
                    (view.storage.cap_total_mb.clone().unwrap(), view.storage.cap_session_mb.clone().unwrap())
                });
                cx.update_window(window, |_, window, cx| {
                    total_in.update(cx, |i, cx| i.set_value(total, window, cx));
                    session_in.update(cx, |i, cx| i.set_value(session, window, cx));
                })
                .unwrap();
            };
        set_all(&view, cx, "abc", "256");
        cx.update_window(window, |_, window, cx| view.update(cx, |view, cx| view.save_capacity_limits(window, cx)))
            .unwrap();
        assert_eq!(config.get().storage.max_total_attachment_bytes, 0);
        assert_eq!(config.get().storage.max_session_attachment_bytes, 0);

        set_all(&view, cx, "512", "256");
        cx.update_window(window, |_, window, cx| view.update(cx, |view, cx| view.save_capacity_limits(window, cx)))
            .unwrap();
        assert_eq!(config.get().storage.max_total_attachment_bytes, 512 * super::logic::MB_BYTES);
        assert_eq!(config.get().storage.max_session_attachment_bytes, 256 * super::logic::MB_BYTES);
    }
}
