//! 数据目录体检（S06）与配置/环境真实检查：后台执行扫描与清理，不阻塞界面主线程。

use std::rc::Rc;

use djg_plugins::storage::{self, DiagnosticCategory, Overview, StorageDiagnostics};
use djg_plugins::workbench::DatabaseIntegrity;

use super::{SettingsView, local_time, logic};
use crate::kit::{self, card, hint, note, setting_row, tag};
use crate::prelude::*;
use crate::theme::Tone;

const MAX_GROUP_ITEMS: usize = 20;

#[derive(Default)]
pub(super) struct DiagState {
    pub(super) report: Option<Rc<StorageDiagnostics>>,
    pub(super) running: bool,
    pub(super) cleaning: bool,
    pub(super) db_integrity: Option<Result<DatabaseIntegrity, String>>,
    pub(super) config_health: Vec<(logic::HealthLevel, String, Option<String>)>,
    pub(super) clean_summary: Option<(usize, u64, usize)>,
}

fn probe_home_writable(home: &std::path::Path) -> Option<String> {
    let probe = home.join(format!(
        ".djg-diag-probe-{}-{}.tmp",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(home)?;
        std::fs::write(&probe, b"probe")?;
        let read_back = std::fs::read(&probe)?;
        std::fs::remove_file(&probe)?;
        if read_back == b"probe" { Ok(()) } else { Err(std::io::Error::other("probe mismatch")) }
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&probe);
    }
    result.err().map(|e| e.to_string())
}

fn config_health_for(
    config: &djg_plugins::ConfigStore,
    model_count: usize,
    home: &std::path::Path,
) -> Vec<(logic::HealthLevel, String, Option<String>)> {
    let config_error = config.last_error();
    let write_error = probe_home_writable(home);
    logic::config_health_items(config_error.as_deref(), model_count, write_error.as_deref())
}

impl SettingsView {
    pub(super) fn run_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage.diag.running || self.storage.diag.cleaning {
            return;
        }
        let model = self.model.read(cx);
        let paths = model.core.paths.clone();
        let workbench = model.core.workbench.clone();
        let config = model.core.config.clone();
        let model_count: usize = model.providers().iter().map(|p| p.models.len()).sum();
        self.storage.diag.running = true;
        self.storage.diag.clean_summary = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let (report, integrity, health) = cx
                .background_executor()
                .spawn(async move {
                    let report = storage::diagnose(&paths);
                    for item in &report.items {
                        log::debug!("存储体检异常项 {:?} {}：{}", item.category, item.path.display(), item.reason);
                    }
                    let integrity = workbench.integrity_check();
                    let health = config_health_for(&config, model_count, &paths.home);
                    (report, integrity, health)
                })
                .await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.storage.diag.running = false;
                this.storage.diag.report = Some(Rc::new(report));
                this.storage.diag.db_integrity = Some(integrity);
                this.storage.diag.config_health = health;
                cx.notify();
            });
        })
        .detach();
    }

    fn start_clean_safe_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage.diag.cleaning || self.storage.diag.running {
            return;
        }
        let Some(report) = self.storage.diag.report.clone() else { return };
        if report.safe_to_clean_count == 0 {
            return;
        }
        let model = self.model.read(cx);
        let paths = model.core.paths.clone();
        let workbench = model.core.workbench.clone();
        let config = model.core.config.clone();
        let model_count: usize = model.providers().iter().map(|p| p.models.len()).sum();
        self.storage.diag.cleaning = true;
        cx.notify();
        let report_snapshot = (*report).clone();
        cx.spawn_in(window, async move |this, cx| {
            let (cleaned, report, integrity, health) = cx
                .background_executor()
                .spawn(async move {
                    let cleaned = storage::clean_safe_diagnostics(&paths, &report_snapshot);
                    let report = storage::diagnose(&paths);
                    let integrity = workbench.integrity_check();
                    let health = config_health_for(&config, model_count, &paths.home);
                    (cleaned, report, integrity, health)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.storage.diag.cleaning = false;
                this.storage.diag.clean_summary = Some((cleaned.removed, cleaned.freed_bytes, cleaned.failed));
                this.storage.diag.report = Some(Rc::new(report));
                this.storage.diag.db_integrity = Some(integrity);
                this.storage.diag.config_health = health;
                if cleaned.failed > 0 {
                    kit::warn(
                        window,
                        cx,
                        ::djg_l10n::t!(
                            "已清理 {removed} 项、释放 {size}，另有 {failed} 项清理失败";
                            removed: cleaned.removed, size: kit::file_size(cleaned.freed_bytes), failed: cleaned.failed
                        ),
                    );
                } else {
                    kit::ok(
                        window,
                        cx,
                        ::djg_l10n::t!(
                            "已清理 {removed} 项异常数据，释放 {size}";
                            removed: cleaned.removed, size: kit::file_size(cleaned.freed_bytes)
                        ),
                    );
                }
                this.refresh_storage(window, cx);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn confirm_clean_safe_diagnostics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.storage.diag.report.clone() else { return };
        if report.safe_to_clean_count == 0 || self.storage.diag.cleaning || self.storage.diag.running {
            return;
        }
        let this = cx.entity();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("清理可安全清理项"),
            ::djg_l10n::t!(
                "将清理体检确认可安全清理的 {count} 项（约 {size}）。只清理超过 1 小时的残留临时文件和无属主孤立附件；损坏元数据、无法读取的目录与 recovered-* 恢复文件都不会删除，清理后会自动重新体检。";
                count: report.safe_to_clean_count, size: kit::file_size(report.safe_to_clean_bytes)
            ),
            ::djg_l10n::t!("清理"),
            false,
            move |window, cx| {
                this.update(cx, |this, cx| this.start_clean_safe_diagnostics(window, cx));
            },
        );
    }

    pub(super) fn diagnostics_card(&self, overview: Option<&Overview>, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let busy = self.storage.diag.running || self.storage.diag.cleaning;
        let action_label = if self.storage.diag.cleaning {
            ::djg_l10n::t!("正在清理并复检…")
        } else if self.storage.diag.running {
            ::djg_l10n::t!("正在体检…")
        } else if self.storage.diag.report.is_some() {
            ::djg_l10n::t!("重新体检")
        } else {
            ::djg_l10n::t!("开始体检")
        };
        let mut view = card(cx).child(
            h_flex()
                .gap_3()
                .justify_between()
                .items_center()
                .child(
                    v_flex()
                        .gap_0p5()
                        .child(div().text_sm().font_semibold().child(::djg_l10n::t!("数据目录体检与异常诊断")))
                        .child(note(
                            ::djg_l10n::t!("只读扫描异常项，需确认后才清理安全项；完整路径可点复制按钮获取。"),
                            cx,
                        )),
                )
                .child(
                    Button::new("storage-run-diagnostics")
                        .small()
                        .outline()
                        .label(action_label)
                        .disabled(busy)
                        .on_click(move |_, window, cx| this.update(cx, |this, cx| this.run_diagnostics(window, cx))),
                ),
        );

        if let Some(overview) = overview {
            let items = [
                (::djg_l10n::t!("会话与附件").to_string(), overview.sum(|s| s.total())),
                (::djg_l10n::t!("截图").to_string(), overview.sum(|s| s.screenshots)),
                (::djg_l10n::t!("完整工具输出").to_string(), overview.sum(|s| s.outputs)),
                (::djg_l10n::t!("恢复版本").to_string(), overview.sum(|s| s.checkpoints)),
                (::djg_l10n::t!("其他附件").to_string(), overview.sum(|s| s.other)),
                (::djg_l10n::t!("日志").to_string(), overview.logs),
                (::djg_l10n::t!("网络与审计记录").to_string(), overview.network_logs + overview.audit_logs),
                (::djg_l10n::t!("工作台数据库").to_string(), overview.workbench),
            ];
            let mut grid = v_flex().gap_1().child(note(::djg_l10n::t!("空间占用概览"), cx));
            for pair in items.chunks(2) {
                let mut row = h_flex().gap_3();
                for (label, bytes) in pair {
                    row = row.child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .justify_between()
                            .px_2()
                            .py_1()
                            .rounded(px(6.))
                            .bg(cx.theme().muted.opacity(0.4))
                            .child(note(label.clone(), cx))
                            .child(div().text_xs().font_medium().child(kit::file_size(*bytes))),
                    );
                }
                grid = grid.child(row);
            }
            view = view.child(grid);
        }

        if self.storage.diag.running && self.storage.diag.report.is_none() {
            view = view.child(hint(::djg_l10n::t!("正在后台扫描会话目录、数据库和配置状态…"), cx));
        } else if self.storage.diag.report.is_none() {
            view = view.child(note(
                ::djg_l10n::t!("尚未体检。点击「开始体检」检查元数据损坏、孤立附件、残留临时文件和不可读目录。"),
                cx,
            ));
        }

        if let Some(report) = &self.storage.diag.report {
            view = view.child(note(
                ::djg_l10n::t!(
                    "上次体检：{time} · 可安全清理合计 {count} 项（{size}）";
                    time: local_time(report.scanned_at), count: report.safe_to_clean_count, size: kit::file_size(report.safe_to_clean_bytes)
                ),
                cx,
            ));
            let groups = [
                (DiagnosticCategory::CorruptedMetadata, ::djg_l10n::t!("元数据损坏")),
                (DiagnosticCategory::OrphanAttachments, ::djg_l10n::t!("孤立附件")),
                (DiagnosticCategory::TempLeftovers, ::djg_l10n::t!("残留临时文件")),
                (DiagnosticCategory::UnreadableDirectory, ::djg_l10n::t!("无法读取的目录")),
            ];
            for (group_ix, (category, title)) in groups.into_iter().enumerate() {
                let (total, safe_count, safe_bytes) = logic::diagnostic_group_stats(report, category);
                let mut group_box = v_flex().gap_1().p_2p5().rounded(px(8.)).bg(cx.theme().muted.opacity(0.35)).child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .child(div().text_xs().font_semibold().child(title))
                        .child(note(::djg_l10n::t!("共 {count} 项"; count: total), cx)),
                );
                if safe_count > 0 {
                    group_box = group_box.child(note(
                        ::djg_l10n::t!("其中可安全清理 {count} 项（{size}）"; count: safe_count, size: kit::file_size(safe_bytes)),
                        cx,
                    ));
                }
                let items: Vec<_> = report.by_category(category).collect();
                for (ix, item) in items.iter().take(MAX_GROUP_ITEMS).enumerate() {
                    let full_path = item.path.to_string_lossy().to_string();
                    let is_recovered = full_path.contains("recovered-");
                    let status_tag = if item.safe_to_clean {
                        tag(Tone::Good, ::djg_l10n::t!("可安全清理"), cx).into_any_element()
                    } else {
                        tag(Tone::Quiet, ::djg_l10n::t!("需人工处理"), cx).into_any_element()
                    };
                    let line = h_flex()
                        .gap_2()
                        .items_center()
                        .child(status_tag)
                        .when(is_recovered, |row| {
                            row.child(tag(Tone::Warn, ::djg_l10n::t!("含恢复文件，需人工处理"), cx))
                        })
                        .child(div().flex_1().min_w_0().truncate().text_xs().child(logic::short_path_label(&item.path)))
                        .when(item.bytes > 0, |row| row.child(note(kit::file_size(item.bytes), cx)))
                        .child(
                            Button::new(("diag-copy", group_ix * 1000 + ix))
                                .ghost()
                                .xsmall()
                                .icon(IconName::Copy)
                                .tooltip(::djg_l10n::t!("复制完整路径"))
                                .on_click(move |_, window, cx| {
                                    kit::copy(window, cx, &full_path, ::djg_l10n::t!("路径"));
                                }),
                        );
                    let mut entry = v_flex().gap_0p5().child(line).child(note(kit::tilde(&item.path), cx));
                    if !item.reason.trim().is_empty() {
                        entry = entry.child(note(item.reason.clone(), cx));
                    }
                    group_box = group_box.child(entry);
                }
                if items.len() > MAX_GROUP_ITEMS {
                    group_box = group_box.child(note(
                        ::djg_l10n::t!("另有 {count} 项未展开，完整路径已记录到日志"; count: items.len() - MAX_GROUP_ITEMS),
                        cx,
                    ));
                    for item in items.iter().skip(MAX_GROUP_ITEMS) {
                        log::info!("存储体检其余异常项 {:?} {}", category, item.path.display());
                    }
                }
                view = view.child(group_box);
            }

            let clean_count = report.safe_to_clean_count;
            let clean_size = kit::file_size(report.safe_to_clean_bytes);
            let clean_this = cx.entity();
            view = view.child(
                setting_row(
                    ::djg_l10n::t!("清理可安全清理项"),
                    ::djg_l10n::t!("共 {count} 项（{size}）可安全清理；损坏元数据、不可读目录和恢复文件始终保留。"; count: clean_count, size: clean_size),
                    Button::new("storage-clean-diagnostics")
                        .small()
                        .outline()
                        .label(if self.storage.diag.cleaning {
                            ::djg_l10n::t!("正在清理…")
                        } else {
                            ::djg_l10n::t!("清理可安全清理项")
                        })
                        .disabled(clean_count == 0 || busy)
                        .on_click(move |_, window, cx| {
                            clean_this.update(cx, |this, cx| this.confirm_clean_safe_diagnostics(window, cx))
                        }),
                    cx,
                ),
            );
        }

        if let Some((removed, bytes, failed)) = self.storage.diag.clean_summary {
            view = view.child(note(
                ::djg_l10n::t!(
                    "最近一次清理诊断项：清理 {removed} 项、释放 {size}、失败 {failed} 项";
                    removed: removed, size: kit::file_size(bytes), failed: failed
                ),
                cx,
            ));
        }

        view = view.child(self.db_integrity_block(&self.storage.diag.db_integrity, cx));

        let mut config_box = v_flex()
            .gap_1p5()
            .p_2p5()
            .rounded(px(8.))
            .bg(cx.theme().muted.opacity(0.35))
            .child(div().text_xs().font_semibold().child(::djg_l10n::t!("配置与目录检查")));
        if self.storage.diag.config_health.is_empty() {
            config_box =
                config_box.child(note(::djg_l10n::t!("开始体检时一并检查配置解析、模型列表与目录写入权限。"), cx));
        } else {
            for (level, label, detail) in &self.storage.diag.config_health {
                let (tone, word) = match level {
                    logic::HealthLevel::Ok => (Tone::Good, ::djg_l10n::t!("正常")),
                    logic::HealthLevel::Warn => (Tone::Warn, ::djg_l10n::t!("注意")),
                    logic::HealthLevel::Bad => (Tone::Bad, ::djg_l10n::t!("异常")),
                };
                let mut col = v_flex().gap_0p5().child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(tag(tone, word, cx))
                        .child(div().text_xs().child(label.clone())),
                );
                if let Some(detail) = detail {
                    col = col.child(note(detail.clone(), cx));
                }
                config_box = config_box.child(col);
            }
        }
        view.child(config_box)
    }

    pub(super) fn db_integrity_block(
        &self,
        integrity: &Option<Result<DatabaseIntegrity, String>>,
        cx: &Context<Self>,
    ) -> Div {
        let mut col = v_flex()
            .gap_1()
            .p_2p5()
            .rounded(px(8.))
            .bg(cx.theme().muted.opacity(0.35))
            .child(div().text_xs().font_semibold().child(::djg_l10n::t!("工作台数据库完整性")));
        match integrity {
            None => {
                col = col.child(note(::djg_l10n::t!("开始体检或数据库维护时运行完整性检查。"), cx));
            }
            Some(Ok(result)) => {
                let good = result.ok && result.foreign_key_violations == 0;
                col = col.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(if good {
                            tag(Tone::Good, ::djg_l10n::t!("正常"), cx)
                        } else {
                            tag(Tone::Bad, ::djg_l10n::t!("异常"), cx)
                        })
                        .child(note(
                            ::djg_l10n::t!(
                                "integrity_check 消息 {messages} 条 · 外键违例 {fk} 处";
                                messages: result.messages.len(), fk: result.foreign_key_violations
                            ),
                            cx,
                        )),
                );
                if !good {
                    for msg in result.messages.iter().take(5) {
                        col = col.child(note(msg.clone(), cx));
                    }
                }
            }
            Some(Err(e)) => {
                col = col.child(tag(Tone::Bad, ::djg_l10n::t!("检查失败"), cx)).child(note(e.clone(), cx));
            }
        }
        col
    }
}
