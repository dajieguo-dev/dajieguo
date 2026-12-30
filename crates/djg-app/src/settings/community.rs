//! 插件中心。显示与操作绑定同一次快照，下载和安装均在后台执行。
use std::sync::Arc;

use djg_plugins::community::{Action, Kind, Package, REPOSITORY, Snapshot};

use super::SettingsView;
use crate::kit::{self, card, hint, note, section, tag};
use crate::prelude::*;
use crate::theme::Tone;

#[derive(Default)]
pub(super) struct Panel {
    busy: bool,
    pub(super) expanded: Option<String>,
    error: Option<String>,
}

enum Job {
    Refresh,
    Recover,
    Sync(Arc<Snapshot>, String, String),
    Change(Arc<Snapshot>, Action, String),
}

impl SettingsView {
    fn plugin_job(&mut self, job: Job, window: &mut Window, cx: &mut Context<Self>) {
        if self.community.busy {
            return;
        }
        let core = &self.model.read(cx).core;
        let Some(center) = core.community.clone() else { return };
        let config = core.config.clone();
        let runtime = core.harness.runtime().clone();
        self.community.busy = true;
        self.community.error = None;
        cx.notify();
        let refresh = matches!(job, Job::Refresh);
        let task = runtime.spawn(async move {
            match job {
                Job::Refresh => center.refresh(config).await,
                Job::Sync(snapshot, id, tag) => center.sync_release(snapshot, config, &id, &tag).await,
                Job::Recover => tokio::task::spawn_blocking(move || center.recover())
                    .await
                    .unwrap_or_else(|_| Err(::djg_l10n::t!("插件操作失败。").into())),
                Job::Change(shown, action, id) => {
                    tokio::task::spawn_blocking(move || center.apply(&shown, action, &id))
                        .await
                        .unwrap_or_else(|_| Err(::djg_l10n::t!("插件操作失败。").into()))
                }
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await.unwrap_or_else(|_| Err(::djg_l10n::t!("插件操作失败。").into()));
            let _ = this.update_in(cx, |this, window, cx| {
                this.community.busy = false;
                match result {
                    Ok(()) => {
                        this.model.update(cx, |model, cx| model.config_changed(cx));
                        kit::ok(
                            window,
                            cx,
                            if refresh {
                                ::djg_l10n::t!("插件清单已刷新。")
                            } else {
                                ::djg_l10n::t!("已保存，从下一轮开始生效。")
                            },
                        );
                    }
                    Err(error) => this.community.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn community_card(&self, state: &Arc<Snapshot>, candidate: &Package, cx: &Context<Self>) -> Div {
        let local = state.local(&candidate.id);
        let current = local.map_or(candidate, |i| &i.package);
        let enabled = local.is_some_and(|i| i.enabled);
        let update = state.update_for(&candidate.id);
        let expanded = self.community.expanded.as_ref() == Some(&candidate.id);
        let key = |suffix: &str| SharedString::from(format!("plugin-{}-{suffix}", candidate.id));
        let action = |name: &str, label: String, action: Action| {
            let this = cx.entity();
            let state = state.clone();
            let id = candidate.id.clone();
            Button::new(key(name)).small().disabled(self.community.busy).label(label).on_click(move |_, window, cx| {
                this.update(cx, |view, cx| view.plugin_job(Job::Change(state.clone(), action, id.clone()), window, cx))
            })
        };
        let toggle = if enabled {
            action("off", ::djg_l10n::t!("停用").into(), Action::Disable).outline()
        } else if local.is_some() {
            action("on", ::djg_l10n::t!("启用").into(), Action::Enable).primary()
        } else {
            action("install", ::djg_l10n::t!("安装并启用").into(), Action::Enable).outline()
        };
        let mut controls = h_flex().gap_2().flex_wrap().child(toggle);
        if let Some(update) = update {
            controls = controls
                .child(action("update", ::djg_l10n::t!("更新至 {}", update.release_text()), Action::Update).primary());
        }
        let id = candidate.id.clone();
        let this = cx.entity();
        let mut block = card(cx)
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(div().font_semibold().child(current.name.clone()))
                            .child(note(format!("v{}", current.release_text()), cx))
                            .when(enabled, |row| row.child(tag(Tone::Good, ::djg_l10n::t!("已启用"), cx)))
                            .when(!enabled && local.is_some(), |row| {
                                row.child(tag(Tone::Quiet, ::djg_l10n::t!("已停用"), cx))
                            }),
                    )
                    .child(controls),
            )
            .child(hint(current.description().to_owned(), cx))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new(key("details"))
                            .small()
                            .ghost()
                            .label(if expanded {
                                ::djg_l10n::t!("收起")
                            } else {
                                ::djg_l10n::t!("查看提示与版本")
                            })
                            .on_click(move |_, _, cx| {
                                this.update(cx, |view, cx| {
                                    view.community.expanded = (!expanded).then(|| id.clone());
                                    cx.notify();
                                })
                            }),
                    )
                    .when_some(local.and_then(|i| i.previous.as_ref()), |row, previous| {
                        row.child(
                            action("rollback", ::djg_l10n::t!("回退至 {}", previous.release_text()), Action::Rollback)
                                .ghost(),
                        )
                    })
                    .when(local.is_some() && !enabled, |row| {
                        row.child(action("remove", ::djg_l10n::t!("移除").into(), Action::Remove).ghost())
                    }),
            );
        if expanded {
            if state.releases(&candidate.id).next().is_some() {
                block = block.child(hint(
                    ::djg_l10n::t!("选择上游版本。切换前会联网核对 GitHub 标签与提交，使用本地 Rust 适配包。"),
                    cx,
                ));
            }
            for variant in state.releases(&candidate.id) {
                let Some(source) = &variant.upstream else { continue };
                let view = cx.entity();
                let shown = state.clone();
                let tag = source.tag.clone();
                let id = variant.id.clone();
                let url = format!("https://github.com/{}/commit/{}", source.repo, source.commit);
                block = block.child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(
                            Button::new(key(&format!("source-{tag}")))
                                .small()
                                .ghost()
                                .label(format!("{} · {} · {}", source.repo, tag, &source.commit[..10]))
                                .on_click(move |_, _, cx| cx.open_url(&url)),
                        )
                        .child(
                            Button::new(key(&format!("sync-{tag}")))
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("同步并切换"))
                                .disabled(self.community.busy)
                                .on_click(move |_, window, cx| {
                                    view.update(cx, |v, cx| {
                                        v.plugin_job(Job::Sync(shown.clone(), id.clone(), tag.clone()), window, cx)
                                    })
                                }),
                        ),
                );
                if variant.prompts != current.prompts {
                    for prompt in &variant.prompts {
                        block = block.child(hint(prompt.clone(), cx));
                    }
                }
            }
            for p in std::iter::once(current).chain(update) {
                block =
                    block.child(note(format!("{} · v{} · SHA-256 {}…", p.id, p.version_text(), &p.sha256[..12]), cx));
                if p.version != current.version {
                    block = block.child(hint(p.description().to_owned(), cx));
                }
                for prompt in &p.prompts {
                    block = block.child(hint(prompt.clone(), cx));
                }
            }
        }
        block
    }

    pub(super) fn community_tab(&self, cx: &Context<Self>) -> AnyElement {
        let Some(center) = self.model.read(cx).core.community.clone() else {
            return div().child(::djg_l10n::t!("当前内核未加载插件中心。")).into_any_element();
        };
        let state = center.snapshot();
        let this = cx.entity();
        let reset = cx.entity();
        let shown = state.clone();
        let mut body = v_flex()
            .gap_3()
            .child(section(
                ::djg_l10n::t!("插件中心"),
                ::djg_l10n::t!("适用于本机所有会话。切换从下一轮生效，正在运行的任务沿用原版本。"),
                Button::new("plugin-refresh")
                    .small()
                    .outline()
                    .disabled(self.community.busy)
                    .icon(IconName::RefreshCw)
                    .label(if self.community.busy {
                        ::djg_l10n::t!("处理中…")
                    } else {
                        ::djg_l10n::t!("刷新清单")
                    })
                    .on_click(move |_, window, cx| {
                        this.update(cx, |view, cx| view.plugin_job(Job::Refresh, window, cx))
                    }),
                cx,
            ))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(
                        Button::new("plugin-repo")
                            .small()
                            .ghost()
                            .label("dajieguo-dev/dajieguo-plugins")
                            .on_click(|_, _, cx| cx.open_url(REPOSITORY)),
                    )
                    .child(note(
                        if state.refreshed {
                            ::djg_l10n::t!("仓库快照")
                        } else {
                            ::djg_l10n::t!("随应用提供的清单")
                        },
                        cx,
                    )),
            )
            .child(hint(
                ::djg_l10n::t!("社区插件可以控制工具调度、上下文恢复和回合结束方式。请先审阅提示，只启用信任的版本。"),
                cx,
            ))
            .when_some(self.community.error.clone().or_else(|| center.problem()), |body, message| {
                body.child(tag(Tone::Bad, message, cx))
            })
            .child(
                h_flex()
                    .justify_between()
                    .gap_2()
                    .flex_wrap()
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!(
                        "当前工作流：{}",
                        state.active().map_or(::djg_l10n::t!("主版本"), |p| p.name.as_str())
                    )))
                    .child(
                        Button::new("plugin-default")
                            .small()
                            .outline()
                            .disabled(self.community.busy || !state.installed.iter().any(|i| i.enabled))
                            .label(::djg_l10n::t!("停用全部社区插件"))
                            .on_click(move |_, window, cx| {
                                reset.update(cx, |view, cx| {
                                    view.plugin_job(
                                        Job::Change(shown.clone(), Action::Default, String::new()),
                                        window,
                                        cx,
                                    )
                                })
                            }),
                    ),
            );
        if center.problem().is_some() {
            let view = cx.entity();
            body = body.child(
                Button::new("plugin-recover")
                    .small()
                    .outline()
                    .disabled(self.community.busy)
                    .label(::djg_l10n::t!("备份并重置插件"))
                    .on_click(move |_, window, cx| {
                        let view = view.clone();
                        kit::confirm(
                            window,
                            cx,
                            ::djg_l10n::t!("备份并重置插件"),
                            ::djg_l10n::t!("保留损坏文件并恢复主版本。所有社区插件和附加限制将停用。"),
                            ::djg_l10n::t!("重置"),
                            true,
                            move |window, cx| view.update(cx, |v, cx| v.plugin_job(Job::Recover, window, cx)),
                        );
                    }),
            );
        }
        for (kind, label) in [
            (Kind::Harness, ::djg_l10n::t!("工作流 · 同时启用一个")),
            (Kind::Addon, ::djg_l10n::t!("附加插件 · 可以组合使用")),
        ] {
            let mut items = state.packages().filter(|p| p.kind == kind).peekable();
            if items.peek().is_some() {
                body = body.child(div().pt_2().text_sm().font_semibold().child(label));
                body = body.children(items.map(|p| self.community_card(&state, p, cx)));
            }
        }
        body.into_any_element()
    }
}
