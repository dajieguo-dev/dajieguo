//! 设置里的「存储」页：看空间花在哪，清理截图、完整工具输出和恢复版本。
//! 对话文字只有删除会话才会清掉；归档不释放空间。

use std::rc::Rc;
use std::time::{Duration, SystemTime};

use djg_plugins::storage::{self, Kind, Overview, SessionUsage};

use super::SettingsView;
use crate::kit::{self, card, hint, note, section, setting_row, tag};
use crate::prelude::*;
use crate::theme::Tone;

/// 列表里最多显示这么多个会话（按占用从大到小）。
const SHOWN: usize = 20;
/// 批量清理恢复版本时，保留最近多少天的。
const KEEP_DAYS: u64 = 30;

#[derive(Default)]
pub(super) struct StoragePanel {
    /// 最近一次统计的结果；`None` 是还没统计过。
    overview: Option<Rc<Overview>>,
    /// 统计或清理正在后台进行。
    working: bool,
    /// 扫描/清理代次：丢弃过期扫描结果，防止并发覆写。
    generation: u64,
}

impl SettingsView {
    /// 切到存储页时统计一次；之后靠「重新统计」和每次清理后的自动统计更新。
    pub(super) fn open_storage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.storage.overview.is_none() && !self.storage.working {
            self.refresh_storage(window, cx);
        }
    }

    fn refresh_storage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = self.model.read(cx).core.paths.clone();
        self.storage.generation += 1;
        let ticket = self.storage.generation;
        self.storage.working = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let overview = cx.background_executor().spawn(async move { storage::scan(&paths) }).await;
            let _ = this.update_in(cx, |this, _, cx| {
                if this.storage.generation != ticket {
                    return;
                }
                this.storage.overview = Some(Rc::new(overview));
                this.storage.working = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// 后台做一项清理，做完提示释放了多少并重新统计。
    fn run_cleanup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        job: impl FnOnce(&std::path::Path) -> std::io::Result<u64> + Send + 'static,
    ) {
        if self.storage.working {
            return;
        }
        let dir = self.model.read(cx).core.paths.sessions_dir();
        self.storage.generation += 1;
        self.storage.working = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { job(&dir) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(freed) => kit::ok(window, cx, ::djg_l10n::t!("已释放 {size}"; size: kit::file_size(freed))),
                    Err(e) => kit::fail(window, cx, ::djg_l10n::t!("清理失败：{e}"; e: e)),
                }
                this.refresh_storage(window, cx);
            });
        })
        .detach();
    }

    fn confirm_clean_session(&mut self, usage: &SessionUsage, window: &mut Window, cx: &mut Context<Self>) {
        if self.model.read(cx).is_busy(&usage.id) {
            kit::warn(window, cx, ::djg_l10n::t!("这个会话正在运行，请先停止再清理。"));
            return;
        }
        let message = ::djg_l10n::t!(
            "将释放 {total}：截图 {screenshots}、完整工具输出 {outputs}、恢复版本 {checkpoints}。\n对话文字保留。清理之后，截图只剩一句说明，模型读不到被截断部分的原文，被清理的改动也不能再恢复。";
            total: kit::file_size(usage.reclaimable()),
            screenshots: kit::file_size(usage.screenshots),
            outputs: kit::file_size(usage.outputs),
            checkpoints: kit::file_size(usage.checkpoints)
        );
        let (this, model, id, family) = (cx.entity(), self.model.clone(), usage.id.clone(), usage.family.clone());
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("清理「{title}」的附件"; title: display_title(usage)),
            message,
            ::djg_l10n::t!("清理"),
            true,
            move |window, cx| {
                if model.read(cx).is_busy(&id) {
                    kit::warn(window, cx, ::djg_l10n::t!("这个会话正在运行，请先停止再清理。"));
                    return;
                }
                let family = family.clone();
                this.update(cx, |this, cx| {
                    this.run_cleanup(window, cx, move |dir| {
                        storage::clean(dir, &family, &[Kind::Screenshots, Kind::Outputs, Kind::Checkpoints])
                    })
                });
            },
        );
    }

    fn confirm_delete_session(&mut self, usage: &SessionUsage, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model.clone();
        if model.read(cx).is_busy(&usage.id) {
            kit::warn(window, cx, ::djg_l10n::t!("这个会话正在运行，请先停止再删除。"));
            return;
        }
        let (this, id) = (cx.entity(), usage.id.clone());
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("删除「{title}」"; title: display_title(usage)),
            ::djg_l10n::t!(
                "对话和它的全部附件（共 {size}）都会删除，无法找回。你的项目文件不受影响。"; size: kit::file_size(usage.total())
            ),
            ::djg_l10n::t!("删除"),
            true,
            move |window, cx| {
                if model.read(cx).is_busy(&id) {
                    kit::warn(window, cx, ::djg_l10n::t!("这个会话正在运行，请先停止再删除。"));
                    return;
                }
                let result = model.update(cx, |m, cx| m.delete_session(&id, cx));
                match result {
                    Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("已删除")),
                    Err(e) => kit::fail(window, cx, ::djg_l10n::t!("删除失败：{e}"; e: e)),
                }
                this.update(cx, |this, cx| this.refresh_storage(window, cx));
            },
        );
    }

    fn confirm_clean_old_checkpoints(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("清理 {days} 天前的恢复版本"; days: KEEP_DAYS),
            ::djg_l10n::t!(
                "所有会话里 {days} 天前保存的恢复版本都会删除，更近的保留。对话文字不变，被清理的改动也无法再恢复。"; days: KEEP_DAYS
            ),
            ::djg_l10n::t!("清理"),
            true,
            move |window, cx| {
                this.update(cx, |this, cx| {
                    let before = SystemTime::now() - Duration::from_secs(KEEP_DAYS * 24 * 3600);
                    this.run_cleanup(window, cx, move |dir| storage::clean_old_checkpoints(dir, before))
                });
            },
        );
    }

    pub(super) fn storage_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let working = self.storage.working;
        let refresh = Button::new("storage-refresh")
            .small()
            .outline()
            .label(::djg_l10n::t!("重新统计"))
            .disabled(working)
            .on_click({
                let this = this.clone();
                move |_, window, cx| this.update(cx, |this, cx| this.refresh_storage(window, cx))
            });
        let head = section(
            ::djg_l10n::t!("存储"),
            ::djg_l10n::t!("看看本机的数据占了多少空间。清理只动截图、完整工具输出和恢复版本，对话文字不会变。"),
            refresh,
            cx,
        );
        let Some(overview) = self.storage.overview.clone() else {
            return v_flex()
                .gap_4()
                .child(head)
                .child(card(cx).child(note(::djg_l10n::t!("正在统计…"), cx)))
                .into_any_element();
        };

        let row = |title: &'static str, description: &'static str, bytes: u64| {
            setting_row(title, description, div().text_sm().child(kit::file_size(bytes)), cx)
        };
        let totals = card(cx)
            .child(row(
                ::djg_l10n::t!("对话记录"),
                ::djg_l10n::t!("对话文字和会话信息，删除会话才会清掉"),
                overview.sum(|s| s.transcript),
            ))
            .child(row(
                ::djg_l10n::t!("截图"),
                ::djg_l10n::t!("工具带回的屏幕截图和图片"),
                overview.sum(|s| s.screenshots),
            ))
            .child(row(
                ::djg_l10n::t!("完整工具输出"),
                ::djg_l10n::t!("输出太长时只给模型看首尾，完整内容存在这里"),
                overview.sum(|s| s.outputs),
            ))
            .child(row(
                ::djg_l10n::t!("恢复版本"),
                ::djg_l10n::t!("Agent 修改文件前后的版本，用来撤销修改"),
                overview.sum(|s| s.checkpoints),
            ))
            .child(row(
                ::djg_l10n::t!("其他附件"),
                ::djg_l10n::t!("例如撤销时移出来的新建文件，不会被清理"),
                overview.sum(|s| s.other),
            ))
            .child(row(::djg_l10n::t!("日志"), ::djg_l10n::t!("排查问题用，不含对话内容"), overview.logs))
            .child(row(
                ::djg_l10n::t!("工作台数据库"),
                ::djg_l10n::t!("运行记录、费用账本和提醒。费用账本是原始账务记录，不能清理"),
                overview.workbench,
            ))
            .child(setting_row(
                ::djg_l10n::t!("合计"),
                "",
                div().text_sm().font_semibold().child(kit::file_size(overview.total())),
                cx,
            ));

        let saved = overview.sum(|s| s.checkpoints);
        let bulk = card(cx).child(setting_row(
            ::djg_l10n::t!("清理旧的恢复版本"),
            ::djg_l10n::t!("删除所有会话里 {days} 天前保存的恢复版本，更近的保留"; days: KEEP_DAYS),
            Button::new("storage-old-checkpoints")
                .small()
                .outline()
                .label(::djg_l10n::t!("清理…"))
                .disabled(working || saved == 0)
                .on_click({
                    let this = this.clone();
                    move |_, window, cx| this.update(cx, |this, cx| this.confirm_clean_old_checkpoints(window, cx))
                }),
            cx,
        ));

        let export = card(cx).child(setting_row(
            ::djg_l10n::t!("导出对话"),
            ::djg_l10n::t!("把对话导出成 Markdown 文件夹，供阅读和存档。不含恢复点、设置和密钥，不能代替备份"),
            Button::new("storage-export").small().outline().label(::djg_l10n::t!("导出…")).on_click({
                let model = self.model.clone();
                move |_, window, cx| {
                    crate::export_dialog::open(model.clone(), crate::export_dialog::Start::Blank, window, cx)
                }
            }),
            cx,
        ));

        let theme = cx.theme();
        let shown = overview.sessions.iter().take(SHOWN).cloned().collect::<Vec<_>>();
        let hidden = overview.sessions.len().saturating_sub(SHOWN);
        let sessions = card(cx)
            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("按会话")))
            .child(hint(
                ::djg_l10n::t!(
                    "按占用从大到小。归档只是把会话从主列表收起，记录和附件原样保留，不会释放空间；删除会话才会连同全部附件一起清掉。"
                ),
                cx,
            ))
            .children(shown.into_iter().enumerate().map(|(ix, usage)| {
                let breakdown = ::djg_l10n::t!(
                    "对话 {transcript} · 截图 {screenshots} · 完整输出 {outputs} · 恢复版本 {checkpoints}";
                    transcript: kit::file_size(usage.transcript),
                    screenshots: kit::file_size(usage.screenshots),
                    outputs: kit::file_size(usage.outputs),
                    checkpoints: kit::file_size(usage.checkpoints)
                );
                let (clean_this, delete_this) = (this.clone(), this.clone());
                let (clean_usage, delete_usage) = (usage.clone(), usage.clone());
                h_flex()
                    .gap_3()
                    .items_center()
                    .px_2p5()
                    .py_2()
                    .rounded(px(8.))
                    .bg(theme.muted.opacity(0.5))
                    .child(
                        v_flex()
                            .min_w_0()
                            .flex_1()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().min_w_0().truncate().text_sm().font_medium().child(display_title(&usage)))
                                    .when(usage.archived, |this| this.child(tag(Tone::Quiet, ::djg_l10n::t!("已归档"), cx))),
                            )
                            .child(note(breakdown, cx)),
                    )
                    .child(div().flex_shrink_0().text_sm().child(kit::file_size(usage.total())))
                    .child(
                        Button::new(("storage-clean", ix))
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("清理附件…"))
                            .disabled(working || usage.reclaimable() == 0)
                            .on_click(move |_, window, cx| {
                                let usage = clean_usage.clone();
                                clean_this.update(cx, |this, cx| this.confirm_clean_session(&usage, window, cx))
                            }),
                    )
                    .child(
                        Button::new(("storage-delete", ix))
                            .small()
                            .ghost()
                            .icon(IconName::Trash)
                            .tooltip(::djg_l10n::t!("删除会话"))
                            .disabled(working)
                            .on_click(move |_, window, cx| {
                                let usage = delete_usage.clone();
                                delete_this.update(cx, |this, cx| this.confirm_delete_session(&usage, window, cx))
                            }),
                    )
            }))
            .when(overview.sessions.is_empty(), |this| this.child(note(::djg_l10n::t!("还没有会话"), cx)))
            .when(hidden > 0, |this| this.child(note(::djg_l10n::t!("还有 {n} 个更小的会话没有列出"; n: hidden), cx)));

        v_flex()
            .gap_4()
            .child(head)
            .child(totals)
            .child(bulk)
            .child(export)
            .child(sessions)
            .child(note(::djg_l10n::t!("全局任务的工作文件夹和你的项目文件夹不在这里统计，也不会被清理。"), cx))
            .into_any_element()
    }
}

/// 会话标题；没有标题时用编号的前几位。
fn display_title(usage: &SessionUsage) -> String {
    if usage.title.trim().is_empty() { usage.id.chars().take(8).collect() } else { usage.title.clone() }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use djg_plugins::storage::{self, Kind};
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::super::{SettingsTab, SettingsView};
    use crate::model::Model;
    use crate::testkit::{boot, draw, open};

    fn put(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    #[gpui_kit::test]
    fn the_storage_page_counts_sessions_and_cleans_only_what_was_asked(cx: &mut TestAppContext) {
        let (rig, core) = boot(&[]);
        let sessions = core.paths.sessions_dir();
        put(&sessions.join("s1.jsonl"), 100);
        put(&sessions.join("s1.artifacts/shot.png"), 4000);
        put(&sessions.join("s1.artifacts/out.txt"), 600);
        put(&sessions.join("s1.artifacts/checkpoints/a.json"), 50);
        put(&rig.dir.join("logs/dajieguo.log"), 70);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |view, cx| view.select(SettingsTab::Storage, cx));

        // 第一次画出来时开始统计，统计在后台做完后再画一次
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
        let overview = view.read_with(cx, |view, _| view.storage.overview.clone()).expect("the scan finished");
        assert_eq!(overview.sessions.len(), 1);
        assert_eq!(overview.sum(|usage| usage.screenshots), 4000);
        assert_eq!(overview.sum(|usage| usage.outputs), 600);
        assert_eq!(overview.sum(|usage| usage.checkpoints), 50);
        assert_eq!(overview.logs, 70);

        // 只清截图和完整输出：恢复版本和对话还在，清完自动重新统计
        let family = vec!["s1".to_owned()];
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.run_cleanup(window, cx, move |dir| {
                    storage::clean(dir, &family, &[Kind::Screenshots, Kind::Outputs])
                })
            })
        })
        .unwrap();
        cx.run_until_parked();
        draw(cx, window);
        assert!(!sessions.join("s1.artifacts/shot.png").exists());
        assert!(sessions.join("s1.artifacts/checkpoints/a.json").exists());
        assert!(sessions.join("s1.jsonl").exists());
        let overview = view.read_with(cx, |view, _| view.storage.overview.clone()).expect("rescanned");
        assert_eq!((overview.sum(|usage| usage.screenshots), overview.sum(|usage| usage.outputs)), (0, 0));
        assert_eq!(overview.sum(|usage| usage.checkpoints), 50);
        assert!(!view.read_with(cx, |view, _| view.storage.working));
    }
}
