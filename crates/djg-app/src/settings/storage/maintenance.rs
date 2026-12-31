//! 工作台数据库维护（S10）：占用明细、完整性检查、安全回收空间（备份 + VACUUM）。

use djg_plugins::workbench::{DatabaseIntegrity, DatabaseUsage, ReclaimReport};

use super::{SettingsView, logic};
use crate::kit::{self, card, hint, note, setting_row, tag};
use crate::prelude::*;
use crate::theme::Tone;

#[derive(Default)]
pub(super) struct DbMaintState {
    pub(super) usage: Option<DatabaseUsage>,
    pub(super) usage_error: Option<String>,
    pub(super) loading: bool,
    pub(super) checking: bool,
    pub(super) reclaiming: bool,
    pub(super) integrity: Option<Result<DatabaseIntegrity, String>>,
    pub(super) reclaim: Option<Result<ReclaimReport, String>>,
}

impl SettingsView {
    pub(super) fn refresh_db_usage(&mut self, cx: &mut Context<Self>) {
        if self.storage.db.loading {
            return;
        }
        let workbench = self.model.read(cx).core.workbench.clone();
        self.storage.db.loading = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let usage = cx.background_executor().spawn(async move { workbench.storage_usage() }).await;
            let _ = this.update(cx, |this, cx| {
                this.storage.db.loading = false;
                match usage {
                    Ok(usage) => {
                        this.storage.db.usage = Some(usage);
                        this.storage.db.usage_error = None;
                    }
                    Err(e) => this.storage.db.usage_error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_db_integrity_check(&mut self, cx: &mut Context<Self>) {
        if self.storage.db.checking || self.storage.db.reclaiming {
            return;
        }
        let workbench = self.model.read(cx).core.workbench.clone();
        self.storage.db.checking = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { workbench.integrity_check() }).await;
            let _ = this.update(cx, |this, cx| {
                this.storage.db.checking = false;
                this.storage.db.integrity = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn confirm_db_reclaim(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage.db.reclaiming || self.storage.db.checking {
            return;
        }
        let this = cx.entity();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("安全回收数据库空间"),
            ::djg_l10n::t!(
                "执行前会先检查数据库完整性并在同目录创建临时备份，然后执行 WAL checkpoint 与 VACUUM。全部验证通过后自动删除备份；若失败，错误信息会给出保留的备份路径。期间请勿退出应用。"
            ),
            ::djg_l10n::t!("回收空间"),
            false,
            move |window, cx| {
                this.update(cx, |this, cx| this.start_db_reclaim(window, cx));
            },
        );
    }

    fn start_db_reclaim(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage.db.reclaiming {
            return;
        }
        let workbench = self.model.read(cx).core.workbench.clone();
        self.storage.db.reclaiming = true;
        self.storage.db.reclaim = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let (result, usage) = cx
                .background_executor()
                .spawn({
                    let workbench = workbench.clone();
                    async move {
                        let result = workbench.reclaim_space();
                        let usage = workbench.storage_usage().ok();
                        (result, usage)
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.storage.db.reclaiming = false;
                match &result {
                    Ok(report) => kit::ok(
                        window,
                        cx,
                        ::djg_l10n::t!("数据库空间回收完成，释放 {size}"; size: kit::file_size(report.freed_bytes)),
                    ),
                    Err(e) => {
                        log::warn!("工作台数据库空间回收失败：{e}");
                        kit::warn(window, cx, ::djg_l10n::t!("空间回收未完成，详情与备份路径见页面说明"));
                    }
                }
                this.storage.db.reclaim = Some(result);
                if let Some(usage) = usage {
                    this.storage.db.usage = Some(usage);
                } else {
                    this.refresh_db_usage(cx);
                }
                this.refresh_storage(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn db_maintenance_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let busy = self.storage.db.loading || self.storage.db.checking || self.storage.db.reclaiming;
        let mut view = card(cx).child(
            h_flex()
                .gap_3()
                .justify_between()
                .items_center()
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(div().text_sm().font_semibold().child(::djg_l10n::t!("工作台数据库维护")))
                        .child(note(
                            ::djg_l10n::t!("查看运行记录与账本数据库占用，执行完整性检查或安全回收空间。"),
                            cx,
                        )),
                )
                .child(
                    Button::new("storage-db-usage-refresh")
                        .small()
                        .outline()
                        .label(if self.storage.db.loading {
                            ::djg_l10n::t!("正在读取…")
                        } else {
                            ::djg_l10n::t!("刷新明细")
                        })
                        .disabled(busy)
                        .on_click(move |_, _, cx| this.update(cx, |this, cx| this.refresh_db_usage(cx))),
                ),
        );

        if let Some(usage) = &self.storage.db.usage {
            view = view
                .child(setting_row(
                    ::djg_l10n::t!("数据库文件与 WAL"),
                    ::djg_l10n::t!("WAL 日志 {wal} · SHM {shm}"; wal: kit::file_size(usage.wal_bytes), shm: kit::file_size(usage.shm_bytes)),
                    div().text_sm().child(kit::file_size(usage.db_file_bytes)),
                    cx,
                ))
                .child(setting_row(
                    ::djg_l10n::t!("空闲页可回收估算"),
                    ::djg_l10n::t!("{pages} 个空闲页，页大小 {size}"; pages: usage.freelist_count.max(0), size: kit::file_size(usage.page_size)),
                    div().text_sm().child(kit::file_size(usage.free_pages_bytes)),
                    cx,
                ))
                .child(setting_row(
                    ::djg_l10n::t!("表数据与索引"),
                    ::djg_l10n::t!("表 {tables} · 索引 {indexes}"; tables: kit::file_size(usage.tables_bytes), indexes: kit::file_size(usage.indexes_bytes)),
                    div().text_xs().child(if usage.dbstat_available {
                        ::djg_l10n::t!("明细可用").to_string()
                    } else {
                        ::djg_l10n::t!("当前构建不支持分项统计").to_string()
                    }),
                    cx,
                ));
            let top = logic::top_table_usage(&usage.tables, 8);
            if !top.is_empty() {
                let mut list = v_flex().gap_0p5().child(note(::djg_l10n::t!("占用最大的表与索引（前 8 项）"), cx));
                for (name, kind, bytes) in top {
                    let kind_tag = if kind == "table" {
                        tag(Tone::Info, ::djg_l10n::t!("表"), cx)
                    } else {
                        tag(Tone::Quiet, ::djg_l10n::t!("索引"), cx)
                    };
                    list = list.child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .bg(cx.theme().muted.opacity(0.35))
                            .child(kind_tag)
                            .child(div().flex_1().min_w_0().truncate().text_xs().child(name))
                            .child(note(kit::file_size(bytes), cx)),
                    );
                }
                view = view.child(list);
            }
        } else if self.storage.db.loading {
            view = view.child(hint(::djg_l10n::t!("正在读取数据库占用明细…"), cx));
        } else if let Some(err) = &self.storage.db.usage_error {
            view = view.child(note(::djg_l10n::t!("读取数据库占用明细失败：{e}"; e: err), cx));
        }

        let check_this = cx.entity();
        let reclaim_this = cx.entity();
        view = view.child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .child(
                    Button::new("storage-db-integrity")
                        .small()
                        .outline()
                        .label(if self.storage.db.checking {
                            ::djg_l10n::t!("正在检查…")
                        } else {
                            ::djg_l10n::t!("完整性检查")
                        })
                        .disabled(busy)
                        .on_click(move |_, _, cx| check_this.update(cx, |this, cx| this.run_db_integrity_check(cx))),
                )
                .child(
                    Button::new("storage-db-reclaim")
                        .small()
                        .outline()
                        .label(if self.storage.db.reclaiming {
                            ::djg_l10n::t!("正在回收空间…")
                        } else {
                            ::djg_l10n::t!("安全回收空间…")
                        })
                        .disabled(busy)
                        .on_click(move |_, window, cx| {
                            reclaim_this.update(cx, |this, cx| this.confirm_db_reclaim(window, cx))
                        }),
                ),
        );

        if let Some(integrity) = &self.storage.db.integrity {
            view = view.child(self.db_integrity_block(&Some(integrity.clone()), cx));
        }

        if let Some(reclaim) = &self.storage.db.reclaim {
            let box_view = v_flex().gap_1().p_3().rounded(px(8.)).bg(cx.theme().muted.opacity(0.4));
            view = view.child(match reclaim {
                Ok(report) => box_view
                    .child(h_flex().gap_2().items_center().child(tag(Tone::Good, ::djg_l10n::t!("回收完成"), cx)).child(
                        div().text_xs().child(
                            ::djg_l10n::t!("释放 {size} · 主库 {before} → {after} · WAL {wbefore} → {wafter}"; size: kit::file_size(report.freed_bytes), before: kit::file_size(report.db_size_before), after: kit::file_size(report.db_size_after), wbefore: kit::file_size(report.wal_size_before), wafter: kit::file_size(report.wal_size_after)),
                        ),
                    ))
                    .child(note(
                        ::djg_l10n::t!("checkpoint 页数 {pages} · 回收后完整性 {state}"; pages: report.checkpointed_pages, state: if report.integrity_ok { ::djg_l10n::t!("正常") } else { ::djg_l10n::t!("异常") }),
                        cx,
                    )),
                Err(err) => box_view
                    .child(tag(Tone::Bad, ::djg_l10n::t!("回收失败"), cx))
                    .child(note(err.clone(), cx)),
            });
        }

        view
    }
}
