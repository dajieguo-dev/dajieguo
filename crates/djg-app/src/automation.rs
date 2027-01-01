//! 对话内的浏览器身份和操作进度。复核操作从现有输入框提交，沿用会话的权限和模型确认流程。
use djg_core::{RunAction, RunControl, RunTarget};
#[cfg(unix)]
use djg_plugins::browser::{ExternalControl, ExternalTab};
use djg_plugins::tools::{AutomationRecord, acknowledge_checkpoint, automation_checkpoints};

use crate::composer::Composer;
use crate::kit::{self, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

pub struct AutomationPanel {
    model: Entity<Model>,
    composer: Entity<Composer>,
    session: Option<String>,
    expanded: bool,
    records: Vec<AutomationRecord>,
    error: Option<String>,
    #[cfg(unix)]
    profiles: [Option<bool>; 2],
    #[cfg(unix)]
    external_tabs: [Option<ExternalTab>; 2],
    #[cfg(unix)]
    external_pending: [bool; 2],
    _poll: Task<()>,
}

impl AutomationPanel {
    pub fn new(model: Entity<Model>, composer: Entity<Composer>, cx: &mut Context<Self>) -> Self {
        let polling_model = model.clone();
        let poll = cx.spawn(async move |this, cx| {
            let mut last_run = None;
            while let Ok((session, refresh)) = this.update(cx, |panel, cx| {
                let model = polling_model.read(cx);
                let session = model.selected().map(str::to_owned);
                let busy = model.current_busy();
                let latest_run =
                    model.current().and_then(|view| view.meta.latest_run.as_ref()).map(|run| (run.id, run.finished_at));
                let run_changed = latest_run != last_run;
                last_run = latest_run;
                let changed = panel.session != session;
                if changed {
                    panel.session.clone_from(&session);
                    panel.expanded = false;
                    panel.records.clear();
                    panel.error = None;
                    #[cfg(unix)]
                    {
                        panel.profiles = [None; 2];
                        panel.external_tabs = [None; 2];
                        panel.external_pending = [false; 2];
                    }
                    cx.notify();
                }
                (session, changed || run_changed || panel.expanded || busy)
            }) {
                if let Some(session) = session.filter(|_| refresh) {
                    let paths = cx.update(|cx| polling_model.read(cx).core.paths.clone());
                    let selection = session.clone();
                    let loaded = cx
                        .background_executor()
                        .spawn(async move {
                            let records = automation_checkpoints(&paths, &selection);
                            #[cfg(unix)]
                            let profiles = ["chrome", "edge"].map(|name| {
                                djg_plugins::browser::identity::enabled(&paths.browser_dir(), &selection, name).ok()
                            });
                            (
                                records,
                                #[cfg(unix)]
                                profiles,
                            )
                        })
                        .await;
                    let _ = this.update(cx, |panel, cx| {
                        if polling_model.read(cx).selected() != Some(session.as_str()) {
                            return;
                        }
                        match loaded.0 {
                            Ok(records) if panel.records != records || panel.error.is_some() => {
                                panel.records = records;
                                panel.error = None;
                                cx.notify();
                            }
                            Err(error) if panel.error.as_ref() != Some(&error) => {
                                panel.error = Some(error);
                                cx.notify();
                            }
                            _ => {}
                        }
                        #[cfg(unix)]
                        {
                            if panel.profiles != loaded.1 {
                                panel.profiles = loaded.1;
                                cx.notify();
                            }
                            let browser = polling_model.read(cx).core.browser.clone();
                            for (index, name) in ["chrome", "edge"].into_iter().enumerate() {
                                if let Some(tab) = browser.external_tab(&session, name)
                                    && panel.external_tabs[index] != tab
                                {
                                    panel.external_tabs[index] = tab;
                                    cx.notify();
                                }
                            }
                        }
                    });
                }
                cx.background_executor().timer(std::time::Duration::from_millis(450)).await;
            }
        });
        Self {
            model,
            composer,
            session: None,
            expanded: false,
            records: Vec::new(),
            error: None,
            #[cfg(unix)]
            profiles: [None; 2],
            #[cfg(unix)]
            external_tabs: [None; 2],
            #[cfg(unix)]
            external_pending: [false; 2],
            _poll: poll,
        }
    }

    #[cfg(unix)]
    fn change_profile(
        &self,
        index: usize,
        backend: &'static str,
        enabled: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model = self.model.clone();
        let panel = cx.entity();
        let Some(session) = self.session.clone() else {
            return;
        };
        let change = move |window: &mut Window, cx: &mut App| {
            let selected = model.read(cx);
            if selected.selected() != Some(session.as_str()) || selected.current_busy() {
                return;
            }
            let dir = selected.core.paths.browser_dir();
            if !panel.update(cx, |panel, cx| {
                if panel.external_pending[index] || panel.external_tabs[index].is_some() {
                    return false;
                }
                panel.external_pending[index] = true;
                cx.notify();
                true
            }) {
                return;
            }
            let session = session.clone();
            let selected = session.clone();
            let panel = panel.clone();
            let task = cx
                .background_executor()
                .spawn(async move { djg_plugins::browser::identity::set_persistent(&dir, &session, backend, enabled) });
            window
                .spawn(cx, async move |cx| {
                    let result = task.await;
                    let _ = cx.update(|window, cx| {
                        panel.update(cx, |panel, cx| {
                            if panel.session.as_deref() != Some(selected.as_str()) {
                                return;
                            }
                            panel.external_pending[index] = false;
                            match result {
                                Ok(()) => panel.profiles[index] = Some(enabled),
                                Err(error) => kit::fail(window, cx, error),
                            }
                            cx.notify();
                        })
                    });
                })
                .detach();
        };
        if enabled {
            change(window, cx);
        } else {
            kit::confirm(
                window,
                cx,
                ::djg_l10n::t!("清除浏览器身份"),
                ::djg_l10n::t!("将删除本对话在此独立浏览器中保存的登录状态、网站数据和历史记录。"),
                ::djg_l10n::t!("清除"),
                true,
                change,
            );
        }
    }

    #[cfg(unix)]
    fn control_external(
        &mut self,
        index: usize,
        backend: &'static str,
        control: ExternalControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.session.clone().filter(|id| self.model.read(cx).selected() == Some(id.as_str()))
        else {
            return;
        };
        if self.external_pending[index] {
            return;
        }
        let model = self.model.read(cx);
        let harness = model.core.harness.clone();
        let browser = model.core.browser.clone();
        if matches!(control, ExternalControl::Handoff(_) | ExternalControl::End(_))
            && let Some(run) = harness.run_snapshot(&session)
            && self.records.last().is_some_and(|row| {
                row.backend == backend
                    && row.run_id == Some(run.run_id)
                    && matches!(row.state.as_str(), "in_flight" | "between_steps")
            })
        {
            harness.control_run(&session, run.run_id, RunAction::Stop);
        }
        self.external_pending[index] = true;
        cx.notify();
        let task = harness.runtime().spawn({
            let session = session.clone();
            async move { browser.control_external(session, backend, control).await }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.session.as_deref() != Some(session.as_str()) {
                    return;
                }
                this.external_pending[index] = false;
                match result {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => kit::fail(window, cx, error),
                    Err(error) => kit::fail(window, cx, error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(unix)]
    fn external_row(
        &self,
        index: usize,
        backend: &'static str,
        name: &'static str,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let saved = self.profiles[index];
        let tab = self.external_tabs[index];
        let pending = self.external_pending[index];
        let mode = match saved {
            Some(true) => ::djg_l10n::t!("保留登录"),
            Some(false) => ::djg_l10n::t!("临时使用"),
            None => ::djg_l10n::t!("未知"),
        };
        let label = if saved == Some(true) {
            ::djg_l10n::t!("清除 {} 身份", name)
        } else {
            ::djg_l10n::t!("保留 {} 登录", name)
        };
        h_flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(div().text_sm().child(format!("{name} · {mode}")))
            .when_some(tab, |row, tab| {
                let (control, label) = if tab.manual {
                    (ExternalControl::Resume(tab.id), ::djg_l10n::t!("交给当前对话"))
                } else {
                    (ExternalControl::Handoff(tab.id), ::djg_l10n::t!("我来接管"))
                };
                row.child(div().text_xs().child(format!("#{}", tab.id)))
                    .child(
                        Button::new(("external-control", index))
                            .small()
                            .outline()
                            .label(label)
                            .disabled(pending || (tab.manual && busy))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.control_external(index, backend, control, window, cx)
                            })),
                    )
                    .child(
                        Button::new(("external-end", index))
                            .small()
                            .ghost()
                            .label(::djg_l10n::t!("结束浏览器实例"))
                            .disabled(pending)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.control_external(index, backend, ExternalControl::End(tab.id), window, cx)
                            })),
                    )
            })
            .when(tab.is_none(), |row| {
                row.child(
                    Button::new(("external-profile", index))
                        .small()
                        .ghost()
                        .label(label)
                        .disabled(pending || busy || saved.is_none())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.change_profile(index, backend, saved != Some(true), window, cx)
                        })),
                )
                .child(
                    Button::new(("external-open", index))
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("打开 {}", name))
                        .disabled(pending || busy || saved.is_none())
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.control_external(index, backend, ExternalControl::Open, window, cx)
                        })),
                )
            })
    }

    fn acknowledge(&mut self, expected: AutomationRecord, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model.read(cx);
        let Some(session) = self.session.clone().filter(|id| model.selected() == Some(id.as_str())) else {
            return;
        };
        if model.current_busy() {
            return;
        }
        let paths = model.core.paths.clone();
        let work = cx.background_executor().spawn(async move { acknowledge_checkpoint(&paths, &session, &expected) });
        cx.spawn_in(window, async move |_, cx| {
            if let Err(error) = work.await {
                let _ = cx.update(|window, cx| kit::fail(window, cx, error));
            }
        })
        .detach();
    }

    fn record_row(&self, row: &AutomationRecord, active: bool, busy: bool, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let (tone, status) = match row.state.as_str() {
            _ if row.reviewed_at.is_some() => (Tone::Quiet, ::djg_l10n::t!("已核对")),
            "completed" => (Tone::Good, ::djg_l10n::t!("已完成")),
            "dispatched" => (Tone::Warn, ::djg_l10n::t!("已执行，结果待核对")),
            "in_flight" | "between_steps" if active => (Tone::Info, ::djg_l10n::t!("进行中")),
            _ => (Tone::Warn, ::djg_l10n::t!("待核对")),
        };
        let label = match row.backend.as_str() {
            "chrome" => "Chrome",
            "edge" => "Edge",
            "computer" => ::djg_l10n::t!("电脑操作"),
            _ => ::djg_l10n::t!("内置浏览器"),
        };
        let id = row.id.clone();
        let backend = row.backend.clone();
        let prompt = if backend == "computer" {
            ::djg_l10n::t!(
                "请使用 computer 的 recover 复核断点 {}，再读取当前目标窗口。只核对进度和实际结果，等我确认后再继续操作。",
                id
            )
        } else {
            ::djg_l10n::t!(
                "请使用 browser 的 recover 复核 {} 浏览器断点 {}。只核对进度和实际结果，等我确认后再继续操作。",
                backend,
                id
            )
        };
        let composer = self.composer.clone();
        let model = self.model.clone();
        let session = self.session.clone();
        let clock = chrono::DateTime::from_timestamp(row.updated_at, 0)
            .map(|t| t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let target = row.origin.clone().unwrap_or_default();
        let progress = row.completed.min(row.actions.len());
        let fraction = progress as f32 / row.actions.len().max(1) as f32;
        v_flex()
            .min_w_0()
            .gap_1()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().text_sm().child(label))
                    .child(tag(tone, status, cx))
                    .child(div().text_xs().child(format!("{progress}/{}", row.actions.len())))
                    .when(row.needs_review() && !id.is_empty(), |this| {
                        let record = row.clone();
                        this.child(
                            Button::new(SharedString::from(format!("review-{}", id)))
                                .ghost()
                                .xsmall()
                                .label(::djg_l10n::t!("复核断点"))
                                .disabled(busy)
                                .on_click(move |_, window, cx| {
                                    if model.read(cx).selected() == session.as_deref() && !model.read(cx).current_busy()
                                    {
                                        composer
                                            .update(cx, |composer, cx| composer.restore(prompt.clone(), window, cx));
                                    }
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("acknowledge-{}", id)))
                                .ghost()
                                .xsmall()
                                .label(::djg_l10n::t!("标为已核对"))
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.acknowledge(record.clone(), window, cx);
                                })),
                        )
                    }),
            )
            .child(
                div().text_xs().text_color(theme.muted_foreground).child(
                    [target, row.tab_id.map(|id| format!("#{id}")).unwrap_or_default(), clock]
                        .into_iter()
                        .filter(|value| !value.is_empty())
                        .collect::<Vec<_>>()
                        .join(" · "),
                ),
            )
            .child(
                div()
                    .h(px(3.))
                    .rounded_full()
                    .bg(theme.border)
                    .child(div().h_full().rounded_full().w(relative(fraction)).bg(theme.primary)),
            )
            .child(
                div().text_xs().text_color(theme.muted_foreground).child(
                    row.actions
                        .iter()
                        .enumerate()
                        .map(|(index, name)| {
                            let mark = if index < progress {
                                "✓ "
                            } else if row.review_step() == Some(index + 1) {
                                "• "
                            } else {
                                ""
                            };
                            format!("{mark}{name}")
                        })
                        .collect::<Vec<_>>()
                        .join(" → "),
                ),
            )
            .into_any_element()
    }
}

impl Render for AutomationPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.read(cx);
        let theme = cx.theme().clone();
        let selected = model.selected();
        if selected.is_none() || selected != self.session.as_deref() {
            return div().into_any_element();
        }
        let busy = model.current_busy();
        let active = model.current().and_then(|view| view.meta.latest_run.as_ref()).map(|run| run.id);
        let in_progress = self.records.last().filter(|row| {
            busy && row.run_id.is_some()
                && row.run_id == active
                && matches!(row.state.as_str(), "in_flight" | "between_steps")
        });
        let review = self
            .records
            .iter()
            .filter(|row| row.needs_review() && in_progress.is_none_or(|running| running.id != row.id))
            .count();
        let label = if review > 0 {
            ::djg_l10n::t!("操作进度 · {} 项待核对", review)
        } else {
            ::djg_l10n::t!("操作进度").to_string()
        };
        let progress = in_progress.map(|row| {
            let action = row.actions.get(row.completed).map(String::as_str).unwrap_or_default();
            format!("{} · {}/{}", action, (row.completed + 1).min(row.actions.len()), row.actions.len())
        });
        let controls = selected.and_then(|id| model.core.harness.run_snapshot(id).map(|run| (id.to_owned(), run)));
        let harness = model.core.harness.clone();
        v_flex()
            .w_full()
            .max_w(px(872.))
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .px_3()
            .py_1()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Button::new("automation-progress").ghost().small().label(label).on_click(cx.listener(
                        |this, _, _, cx| {
                            this.expanded = !this.expanded;
                            cx.notify();
                        },
                    )))
                    .when_some(progress, |this, progress| {
                        this.child(div().text_xs().text_color(theme.muted_foreground).child(progress))
                    })
                    .when_some(
                        controls
                            .filter(|(_, run)| busy && (in_progress.is_some() || run.control != RunControl::Running)),
                        |row, (id, run)| {
                            let target =
                                RunTarget { root_session_id: id, run_id: run.run_id, expected_revision: run.revision };
                            let stop_target = target.clone();
                            let stop_harness = harness.clone();
                            let paused = matches!(run.control, RunControl::PauseRequested | RunControl::Paused);
                            row.child(
                                Button::new("automation-pause")
                                    .ghost()
                                    .small()
                                    .disabled(run.control == RunControl::Stopping)
                                    .label(if paused { ::djg_l10n::t!("继续") } else { ::djg_l10n::t!("暂停") })
                                    .on_click(move |_, _, _| {
                                        harness.control(
                                            &target,
                                            if paused { RunAction::Resume } else { RunAction::Pause },
                                        );
                                    }),
                            )
                            .child(
                                Button::new("automation-stop")
                                    .ghost()
                                    .small()
                                    .label(::djg_l10n::t!("停止"))
                                    .disabled(run.control == RunControl::Stopping)
                                    .on_click(move |_, _, _| {
                                        stop_harness.control(&stop_target, RunAction::Stop);
                                    }),
                            )
                        },
                    ),
            )
            .when(self.expanded, |this| {
                this.child(
                    v_flex()
                        .id("automation-history")
                        .max_h(px(260.))
                        .overflow_y_scroll()
                        .when_some(self.error.clone(), |view, error| view.child(div().text_xs().child(error)))
                        .when(self.records.is_empty() && self.error.is_none(), |view| {
                            view.child(
                                div()
                                    .py_2()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(::djg_l10n::t!("此对话还没有浏览器或电脑操作记录。")),
                            )
                        })
                        .children(self.records.iter().rev().map(|row| {
                            self.record_row(row, in_progress.is_some_and(|running| running.id == row.id), busy, cx)
                        })),
                )
            })
            .when(self.expanded && cfg!(unix), |view| {
                #[cfg(unix)]
                {
                    view.child(
                        v_flex()
                            .gap_2()
                            .pt_2()
                            .child(
                                div().text_xs().child(::djg_l10n::t!("请选择临时使用或保留登录，再打开独立浏览器。")),
                            )
                            .child(self.external_row(0, "chrome", "Chrome", busy, cx))
                            .child(self.external_row(1, "edge", "Edge", busy, cx)),
                    )
                }
                #[cfg(not(unix))]
                view
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::AutomationPanel;
    use crate::{
        composer::Composer,
        model::Model,
        testkit::{boot, draw, open},
    };
    use gpui_kit::{AppContext as _, TestAppContext};

    #[gpui_kit::test]
    fn renders_expanded_timeline_with_browser_and_desktop_checkpoints(cx: &mut TestAppContext) {
        let (rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let session = model.read_with(cx, |model, _| model.core.harness.new_session(rig.dir.clone()).unwrap());
        model.update(cx, |model, cx| model.select(Some(session.id.clone()), cx));
        let (window, panel) = open(cx, |window, cx| {
            let composer = cx.new(|cx| Composer::new(model.clone(), window, cx));
            cx.new(|cx| AutomationPanel::new(model.clone(), composer, cx))
        });
        panel.update(cx, |panel, cx| {
            panel.session = Some(session.id.clone());
            panel.expanded = true;
            panel.records = serde_json::from_value(serde_json::json!([
                {"backend":"chrome","id":"first","instance":"test","updated_at":1,
                    "actions":["type","click"],"completed":2,"state":"completed","tab_id":12},
                {"backend":"computer","id":"second","instance":"test","updated_at":2,
                    "actions":["open_app","left_click","key"],"completed":1,"state":"unconfirmed","tab_id":null}
            ]))
            .unwrap();
            cx.notify();
        });
        draw(cx, window);
    }
}
