//! 本机存储统计、保留规则和清理。

use std::rc::Rc;

use djg_plugins::config::CleanupSettings;
use djg_plugins::storage::{self, CleanupPlan, CleanupStatus, Kind, Overview, SessionUsage};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;

use super::SettingsView;
use crate::kit::{self, Segmented, card, hint, note, section, setting_row, tag};
use crate::prelude::*;
use crate::theme::Tone;

const PAGE_SIZE: usize = 20;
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
        let revision = self.model.read(cx).storage_cleanup_rev;
        if !self.storage.scanning && (self.storage.overview.is_none() || self.storage.revision != revision) {
            self.storage.plan = None;
            self.refresh_storage(window, cx);
        }
    }

    fn refresh_storage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage.scanning {
            return;
        }
        let model = self.model.read(cx);
        let paths = model.core.paths.clone();
        let revision = model.storage_cleanup_rev;
        self.storage.scanning = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let (overview, status) = cx
                .background_executor()
                .spawn(async move { (storage::scan(&paths), storage::read_status(&paths)) })
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.storage.overview = Some(Rc::new(overview));
                match status {
                    Ok(status) => {
                        this.storage.status = status;
                        this.storage.status_error = None;
                    }
                    Err(e) => this.storage.status_error = Some(e.to_string()),
                }
                this.storage.scanning = false;
                this.storage.revision = revision;
                cx.notify();
            });
        })
        .detach();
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
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let used_settings = settings.clone();
            let result = cx
                .background_executor()
                .spawn(
                    async move { storage::preview(&paths, &used_settings, &protected, std::time::SystemTime::now()) },
                )
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.storage.previewing = false;
                if this.model.read(cx).core.config.get().storage == settings {
                    match result {
                        Ok(plan) => this.storage.plan = Some(Rc::new(plan)),
                        Err(e) => kit::fail(window, cx, ::djg_l10n::t!("无法预览清理：{e}"; e: e)),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_retention(&mut self, edit: impl FnOnce(&mut CleanupSettings), window: &mut Window, cx: &mut Context<Self>) {
        let result = self.model.read(cx).core.config.update(|c| edit(&mut c.storage));
        match result {
            Ok(()) => {
                self.storage.plan = None;
                self.model.update(cx, |model, cx| model.config_changed(cx));
            }
            Err(e) => kit::fail(window, cx, ::djg_l10n::t!("保存设置失败：{e}"; e: e)),
        }
        cx.notify();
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
            this.update(cx, |this, cx| {
                if this.model.read(cx).storage_cleanup_running {
                    kit::warn(window, cx, ::djg_l10n::t!("正在清理存储…"));
                    return;
                }
                this.storage.plan = None;
                this.model.update(cx, |model, cx| model.run_storage_cleanup(Some((*plan).clone()), cx));
            });
        });
    }

    fn cleanup_card(&self, mut settings: CleanupSettings, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let model = self.model.read(cx);
        let cleaning = model.storage_cleanup_running;
        let error = model.storage_cleanup_error.as_ref().or(self.storage.status_error.as_ref()).cloned();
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

        card(cx)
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
            ))
            .when_some(self.storage.plan.clone(), |card, plan| card.child(self.plan_view(plan, cleaning, cx)))
    }

    fn plan_view(&self, plan: Rc<CleanupPlan>, cleaning: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let total = plan.archive_bytes + plan.attachment_bytes.iter().sum::<u64>() + plan.log_bytes;
        let details = ::djg_l10n::t!(
            "归档会话 {count} 个（{archives}） · 截图 {screenshots} · 完整输出 {outputs} · 恢复版本 {checkpoints} · 轮换日志 {logs}";
            count: plan.archived, archives: kit::file_size(plan.archive_bytes),
            screenshots: kit::file_size(plan.attachment_bytes[0]), outputs: kit::file_size(plan.attachment_bytes[1]),
            checkpoints: kit::file_size(plan.attachment_bytes[2]), logs: kit::file_size(plan.log_bytes)
        );
        let title = if plan.is_empty() {
            ::djg_l10n::t!("没有符合规则的数据").to_string()
        } else {
            ::djg_l10n::t!("预计释放约 {size}"; size: kit::file_size(total))
        };
        let this = cx.entity();
        v_flex()
            .gap_2()
            .p_3()
            .rounded(px(8.))
            .bg(cx.theme().muted.opacity(0.5))
            .child(
                h_flex().gap_2().justify_between().child(div().text_sm().font_semibold().child(title)).child(
                    Button::new("storage-execute")
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("立即清理…"))
                        .disabled(cleaning || plan.is_empty())
                        .on_click({
                            let plan = plan.clone();
                            let details = details.clone();
                            move |_, window, cx| {
                                this.update(cx, |this, cx| {
                                    if this.storage.plan.as_ref().is_some_and(|current| Rc::ptr_eq(&plan, current)) {
                                        this.confirm_plan(
                                            plan.clone(),
                                            ::djg_l10n::t!("按当前规则清理").to_string(),
                                            ::djg_l10n::t!("{details}\n删除的对话、附件和日志无法恢复。"; details: details),
                                            window,
                                            cx,
                                        );
                                    }
                                })
                            }
                        }),
                ),
            )
            .child(note(details, cx))
            .when(plan.archived > 0, |view| {
                const SAMPLE: usize = 5;
                let mut names = plan.archived_sessions().take(SAMPLE).map(display_title).collect::<Vec<_>>();
                if plan.archived > SAMPLE {
                    names.push(::djg_l10n::t!("另有 {count} 个归档会话"; count: plan.archived - SAMPLE));
                }
                view.child(note(names.join(" · "), cx))
            })
            .when(plan.skipped > 0 || plan.failed > 0, |view| {
                view.child(note(
                    ::djg_l10n::t!("预览跳过 {skipped} 项，读取失败 {failed} 项"; skipped: plan.skipped, failed: plan.failed),
                    cx,
                ))
            })
    }

    fn session_row(&self, usage: &SessionUsage, disabled: bool, cx: &Context<Self>) -> impl IntoElement + use<> {
        let title = display_title(usage);
        let breakdown = ::djg_l10n::t!(
            "对话 {transcript} · 截图 {screenshots} · 完整输出 {outputs} · 恢复版本 {checkpoints}";
            transcript: kit::file_size(usage.transcript), screenshots: kit::file_size(usage.screenshots),
            outputs: kit::file_size(usage.outputs), checkpoints: kit::file_size(usage.checkpoints)
        );
        let this = cx.entity();
        let clean_usage = usage.clone();
        let delete_usage = usage.clone();
        let protected = disabled || usage.updated_at.is_none() || usage.pending;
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
                                this.update(cx, |this, cx| this.confirm_plan(
                                    Rc::new(storage::session_deletion(delete_usage.clone())),
                                    ::djg_l10n::t!("删除「{title}」"; title: display_title(&delete_usage)),
                                    ::djg_l10n::t!(
                                        "将永久删除对话和全部附件（约 {size}）。"; size: kit::file_size(delete_usage.total())
                                    ),
                                    window,
                                    cx,
                                ))
                            }),
                    ),
            )
            .child(note(breakdown, cx))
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
            .when_some(self.storage.overview.as_ref(), |view, overview| {
                view.child(self.sessions_card(overview, cleaning, cx))
            })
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
}
