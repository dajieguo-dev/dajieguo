//! 「从其他工具导入 API」对话框与入口：设置页和首次选完模式后的提示共用同一套界面。

use djg_plugins::config::protocol_short;
use djg_plugins::tool_import::{self, ImportCandidate};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;

use crate::kit::{self, hint, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::settings::merge_models;
use crate::theme::Tone;

/// 手动点「检测并导入…」：先弹对话框显示检测中，后台扫描完成后填入结果。
pub fn open_scan_dialog(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    open_dialog_with(model, Vec::new(), true, false, window, cx);
}

/// 首次选完「办公 / 编程」模式后：后台检测到有可导入配置才弹窗，没有则静默返回。
pub fn prompt_startup_import(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    prompt_startup_with(model, window, cx, tool_import::scan_default);
}

fn prompt_startup_with(
    model: Entity<Model>,
    window: &mut Window,
    cx: &mut App,
    scan: impl FnOnce() -> Vec<ImportCandidate> + Send + 'static,
) {
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let items = cx.background_executor().spawn(async move { scan() }).await;
        let _ = handle.update(cx, |_, window, cx| {
            if items.is_empty() || window.has_active_dialog(cx) {
                return;
            }
            // 地址和密钥都已经存在的服务不再提示
            let fresh: Vec<ImportCandidate> =
                items.into_iter().filter(|item| !already_saved_key(&model, item, cx)).collect();
            if fresh.is_empty() {
                return;
            }
            open_dialog_with(model, fresh, false, true, window, cx);
        });
    })
    .detach();
}

/// 手动「选择配置文件…」：选好文件后在弹窗里展示解析出的候选。
pub fn pick_file_dialog(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(::djg_l10n::t!("选择配置文件").into()),
    });
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = picked.await else { return };
        let Some(path) = paths.into_iter().next() else { return };
        let parsed = cx.background_executor().spawn(async move { tool_import::parse_file(&path) }).await;
        let _ = handle.update(cx, |_, window, cx| match parsed {
            Ok(items) if !items.is_empty() => open_dialog_with(model, items, false, false, window, cx),
            Ok(_) => kit::warn(window, cx, ::djg_l10n::t!("在文件里没有找到可导入的模型 API 配置。")),
            Err(e) => kit::fail(window, cx, e),
        });
    })
    .detach();
}

fn open_dialog_with(
    model: Entity<Model>,
    items: Vec<ImportCandidate>,
    loading: bool,
    startup: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let form = cx.new(|cx| ImportDialog::new(model.clone(), items.clone(), loading, startup, cx));
    if loading {
        let scan_form = form.clone();
        cx.spawn(async move |cx| {
            let found = cx.background_executor().spawn(async move { tool_import::scan_default() }).await;
            scan_form.update(cx, |this, cx| this.set_items(found, cx));
        })
        .detach();
    }
    window.open_dialog(cx, move |dialog, _, cx| {
        let submit = form.clone();
        let footer = form.read(cx).footer(&form, cx);
        dialog
            .title(::djg_l10n::t!("从其他工具导入 API"))
            .w(px(600.))
            .on_ok(move |_, window, cx| {
                submit.update(cx, |this, cx| this.submit(window, cx));
                false
            })
            .child(form.clone())
            .footer(footer)
    });
}

/// 从弹窗底部再选配置文件：追加到当前列表，不新开弹窗。
fn append_from_file(form: &Entity<ImportDialog>, window: &mut Window, cx: &mut App) {
    let form = form.clone();
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some(::djg_l10n::t!("选择配置文件").into()),
    });
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let Ok(Ok(Some(paths))) = picked.await else { return };
        let Some(path) = paths.into_iter().next() else { return };
        let parsed = cx.background_executor().spawn(async move { tool_import::parse_file(&path) }).await;
        let _ = handle.update(cx, |_, window, cx| match parsed {
            Ok(items) if !items.is_empty() => {
                form.update(cx, |this, cx| this.append_items(items, cx));
            }
            Ok(_) => kit::warn(window, cx, ::djg_l10n::t!("在文件里没有找到可导入的模型 API 配置。")),
            Err(e) => kit::fail(window, cx, e),
        });
    })
    .detach();
}

fn already_saved_key(model: &Entity<Model>, item: &ImportCandidate, cx: &App) -> bool {
    model.read(cx).providers().iter().any(|p| {
        p.base_url.trim_end_matches('/') == item.base_url.trim_end_matches('/')
            && p.api_key.as_deref().is_some_and(|k| !k.is_empty())
    })
}

struct ImportDialog {
    model: Entity<Model>,
    items: Vec<ImportCandidate>,
    checked: Vec<bool>,
    loading: bool,
    importing: bool,
    startup: bool,
}

impl ImportDialog {
    fn new(
        model: Entity<Model>,
        items: Vec<ImportCandidate>,
        loading: bool,
        startup: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut dialog = Self { model, items: Vec::new(), checked: Vec::new(), loading, importing: false, startup };
        dialog.set_items(items, cx);
        dialog
    }

    fn set_items(&mut self, items: Vec<ImportCandidate>, cx: &mut Context<Self>) {
        self.checked = items.iter().map(|item| item.recommended && !already_saved_key(&self.model, item, cx)).collect();
        self.items = items;
        self.loading = false;
        cx.notify();
    }

    fn append_items(&mut self, more: Vec<ImportCandidate>, cx: &mut Context<Self>) {
        for item in more {
            let dup = self.items.iter().any(|old| {
                old.base_url == item.base_url && old.protocol == item.protocol && old.masked_key() == item.masked_key()
            });
            if !dup {
                self.checked.push(item.recommended && !already_saved_key(&self.model, &item, cx));
                self.items.push(item);
            }
        }
        cx.notify();
    }

    fn selected_count(&self) -> usize {
        self.checked.iter().filter(|on| **on).count()
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.loading || self.importing {
            return;
        }
        let chosen: Vec<ImportCandidate> =
            self.items.iter().zip(self.checked.iter()).filter(|(_, on)| **on).map(|(item, _)| item.clone()).collect();
        if chosen.is_empty() {
            return;
        }
        self.importing = true;
        cx.notify();
        let store = self.model.read(cx).core.config.clone();
        let future = cx.background_executor().spawn(async move { tool_import::apply_to_store(&store, &chosen) });
        cx.spawn_in(window, async move |this, cx| {
            let result = future.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.importing = false;
                match result {
                    Ok(applied) => {
                        this.model.update(cx, |m, cx| m.config_changed(cx));
                        if applied.key_failures.is_empty() {
                            kit::ok(window, cx, ::djg_l10n::t!("已导入 {n} 个模型服务。"; n: applied.added.len()));
                        } else {
                            kit::warn(
                                window,
                                cx,
                                ::djg_l10n::t!(
                                    "已添加模型服务，但有 {n} 个密钥保存失败，请在列表里重新填写密钥。";
                                    n: applied.key_failures.len()
                                ),
                            );
                        }
                        let failed_keys: std::collections::HashSet<String> =
                            applied.key_failures.iter().cloned().collect();
                        let added: Vec<(String, _)> =
                            applied.added.into_iter().filter(|(id, _)| !failed_keys.contains(id)).collect();
                        let model_ent = this.model.clone();
                        let window_handle = window.window_handle();
                        // 拉模型列表的任务挂在常驻的 Model 上，弹窗关掉后照常跑完
                        this.model.update(cx, |_, mcx| {
                            mcx.spawn(async move |_, cx| {
                                for (id, _) in added {
                                    let handle = cx.update(|app_cx| {
                                        let m = model_ent.read(app_cx);
                                        let provider = m.provider(&id)?.clone();
                                        let adapter = m.core.harness.adapter(&provider.protocol)?;
                                        Some(m.core.harness.runtime().spawn(async move {
                                            adapter.list_models(&provider).await.map_err(|e| e.to_string())
                                        }))
                                    });
                                    if let Some(handle) = handle
                                        && let Ok(Ok(models)) = handle.await
                                        && !models.is_empty()
                                    {
                                        let _ = window_handle.update(cx, |_, window, cx| {
                                            merge_models(&model_ent, &id, models, window, cx);
                                        });
                                    }
                                }
                            })
                            .detach();
                        });
                        window.close_dialog(cx);
                    }
                    Err(e) => {
                        kit::fail(window, cx, ::djg_l10n::t!("导入失败：{e}"; e: e));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn footer(&self, form: &Entity<Self>, _cx: &App) -> AnyElement {
        let n = self.selected_count();
        let busy = self.loading || self.importing;
        let later_label = if self.startup { ::djg_l10n::t!("稍后再说") } else { ::djg_l10n::t!("取消") };

        let pick_btn = {
            let form = form.clone();
            Button::new("import-pick-file")
                .outline()
                .small()
                .label(::djg_l10n::t!("选择配置文件…"))
                .disabled(self.importing)
                .on_click(move |_, window, cx| append_from_file(&form, window, cx))
        };
        let cancel_btn = Button::new("import-cancel")
            .outline()
            .small()
            .label(later_label)
            .on_click(|_, window, cx| window.close_dialog(cx));
        let ok_btn = Button::new("import-ok")
            .primary()
            .small()
            .label(if n == 0 {
                ::djg_l10n::t!("导入").to_string()
            } else {
                ::djg_l10n::t!("导入选中（{n}）"; n: n)
            })
            .disabled(busy || n == 0)
            .on_click({
                let form = form.clone();
                move |_, window, cx| form.update(cx, |this, cx| this.submit(window, cx))
            });

        h_flex()
            .w_full()
            .justify_between()
            .gap_2()
            .child(div().child(pick_btn))
            .child(h_flex().gap_2().child(cancel_btn).child(ok_btn))
            .into_any_element()
    }
}

impl Render for ImportDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        if self.loading {
            return v_flex()
                .gap_3()
                .py_4()
                .items_center()
                .child(
                    h_flex()
                        .gap_2()
                        .child(Spinner::new().xsmall().color(theme.primary))
                        .child(::djg_l10n::t!("正在检测本机其他工具的配置…")),
                )
                .child(note(
                    ::djg_l10n::t!("支持 Codex、Claude Code、OpenCode、Gemini CLI 的配置文件与相关环境变量。"),
                    cx,
                ))
                .into_any_element();
        }
        if self.items.is_empty() {
            return v_flex()
                .gap_2()
                .py_2()
                .child(hint(::djg_l10n::t!("没有自动检测到可导入的配置。"), cx))
                .child(note(
                    ::djg_l10n::t!(
                        "已查找 Codex（~/.codex）、Claude Code（~/.claude）、OpenCode、Gemini CLI 的配置文件及登录 shell 环境变量；也可以点下方「选择配置文件…」手动导入。"
                    ),
                    cx,
                ))
                .into_any_element();
        }

        let providers = self.model.read(cx).providers();
        let this = cx.entity();
        let rows: Vec<AnyElement> = self
            .items
            .iter()
            .enumerate()
            .map(|(ix, item)| {
                let on = self.checked.get(ix).copied().unwrap_or(false);
                let in_list = providers
                    .iter()
                    .any(|p| p.base_url.trim_end_matches('/') == item.base_url && p.protocol == item.protocol);
                let key_text = item
                    .masked_key()
                    .map(|k| ::djg_l10n::t!("密钥 {key}"; key: k))
                    .unwrap_or_else(|| ::djg_l10n::t!("本机服务（无需密钥）").to_string());
                let detail = format!("{} · {}", item.base_url, key_text);
                let models_text = if item.models.is_empty() {
                    ::djg_l10n::t!("模型列表将在导入后自动获取（也可手动添加）").to_string()
                } else {
                    let names: Vec<&str> = item.models.iter().take(3).map(|m| m.id.as_str()).collect();
                    let more = if item.models.len() > 3 { " …" } else { "" };
                    ::djg_l10n::t!("模型：{list}{more}"; list: names.join(", "), more: more)
                };

                let toggle = move |form: &mut ImportDialog, on: bool, cx: &mut Context<ImportDialog>| {
                    if let Some(slot) = form.checked.get_mut(ix) {
                        *slot = on;
                    }
                    cx.notify();
                };
                let mut head = h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().font_medium().child(item.name.clone()))
                    .child(tag(Tone::Quiet, item.tool.label(), cx))
                    .child(tag(Tone::Info, protocol_short(&item.protocol).to_string(), cx));
                if in_list {
                    head = head.child(tag(Tone::Quiet, ::djg_l10n::t!("已在列表中"), cx));
                }

                h_flex()
                    .items_start()
                    .gap_3()
                    .p_3()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme.border)
                    .when(on, |row| row.bg(theme.muted.opacity(0.35)))
                    .child(Checkbox::new(("import-item", ix)).checked(on).on_change({
                        let this = this.clone();
                        move |on, _, cx| this.update(cx, |form, cx| toggle(form, *on, cx))
                    }))
                    .child(
                        v_flex()
                            .id(("import-item-body", ix))
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .cursor_pointer()
                            .on_click({
                                let this = this.clone();
                                move |_, _, cx| {
                                    this.update(cx, |form, cx| {
                                        let next = !form.checked.get(ix).copied().unwrap_or(false);
                                        toggle(form, next, cx);
                                    })
                                }
                            })
                            .child(head)
                            .child(note(detail, cx))
                            .child(note(models_text, cx))
                            .child(note(item.origin.clone(), cx)),
                    )
                    .into_any_element()
            })
            .collect();

        let count_hint = if self.startup {
            ::djg_l10n::t!(
                "检测到以下可用的 API 配置。默认勾选正在使用的配置，不会覆盖已有服务；稍后也可在「设置 → 模型服务」里导入。"
            )
        } else {
            ::djg_l10n::t!("勾选要导入的服务，密钥会存入本机凭据文件（已有服务不会被覆盖）。")
        };

        v_flex()
            .gap_3()
            .child(hint(count_hint, cx))
            .child(
                div()
                    .id("import-dialog-list")
                    .max_h(px(380.))
                    .overflow_y_scrollbar()
                    .child(v_flex().gap_2().pr_1().children(rows)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{ImportDialog, prompt_startup_with};
    use crate::model::Model;
    use crate::testkit::{boot, dialog_open, draw, open};
    use djg_plugins::tool_import;
    use gpui_kit::{AppContext as _, TestAppContext};

    #[gpui_kit::test]
    fn import_dialog_draws_loading_empty_and_list_states(cx: &mut TestAppContext) {
        check_dialog_states(cx);
    }

    #[gpui_kit::test]
    fn startup_prompt_opens_only_when_new_candidates_found(cx: &mut TestAppContext) {
        check_startup_prompt(cx);
    }

    fn check_startup_prompt(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, _) = open(cx, |_, cx| cx.new(|cx| ImportDialog::new(model.clone(), Vec::new(), true, false, cx)));

        cx.update_window(window, |_, window, cx| prompt_startup_with(model.clone(), window, cx, Vec::new)).unwrap();
        cx.run_until_parked();
        assert!(!dialog_open(cx, window));

        let tmp = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(tmp.join(".claude")).unwrap();
        std::fs::write(
            tmp.join(".claude/settings.json"),
            "{\"env\":{\"ANTHROPIC_BASE_URL\":\"https://startup-relay.example.com\",\"ANTHROPIC_AUTH_TOKEN\":\"sk-startup-123456\"}}",
        )
        .unwrap();
        let paths = tool_import::ScanPaths {
            codex_home: tmp.join("no-codex"),
            claude_dir: tmp.join(".claude"),
            opencode_config_dir: tmp.join("no-oc"),
            opencode_data_dir: tmp.join("no-oc-data"),
            gemini_dir: tmp.join("no-gem"),
        };
        let found = tool_import::scan(&paths, &|_| None);
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(found.len(), 1);

        cx.update_window(window, |_, window, cx| prompt_startup_with(model.clone(), window, cx, move || found))
            .unwrap();
        cx.run_until_parked();
        assert!(dialog_open(cx, window));
        draw(cx, window);

        // 叠开「空结果」弹窗也能完整画出来（带底部按钮）
        cx.update_window(window, |_, window, cx| {
            super::open_dialog_with(model.clone(), Vec::new(), false, false, window, cx)
        })
        .unwrap();
        draw(cx, window);
    }

    fn check_dialog_states(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, dialog) =
            open(cx, |_, cx| cx.new(|cx| ImportDialog::new(model.clone(), Vec::new(), true, true, cx)));
        draw(cx, window);

        dialog.update(cx, |dialog, cx| {
            dialog.set_items(Vec::new(), cx);
        });
        draw(cx, window);

        let tmp = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(tmp.join(".claude")).unwrap();
        std::fs::write(
            tmp.join(".claude/settings.json"),
            "{\"env\":{\"ANTHROPIC_BASE_URL\":\"https://relay.example.com\",\"ANTHROPIC_AUTH_TOKEN\":\"sk-test-123456789\"}}",
        )
        .unwrap();
        let paths = tool_import::ScanPaths {
            codex_home: tmp.join("no-codex"),
            claude_dir: tmp.join(".claude"),
            opencode_config_dir: tmp.join("no-oc"),
            opencode_data_dir: tmp.join("no-oc-data"),
            gemini_dir: tmp.join("no-gem"),
        };
        let found = tool_import::scan(&paths, &|_| None);
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(found.len(), 1);
        dialog.update(cx, |dialog, cx| {
            dialog.set_items(found, cx);
        });
        assert_eq!(dialog.read_with(cx, |d, _| d.checked.clone()), vec![true]);
        draw(cx, window);

        // 空勾选时提交不报错也不弹错
        dialog.update(cx, |dialog, cx| {
            dialog.checked = vec![false];
            cx.notify();
        });
        draw(cx, window);
        assert_eq!(dialog.read_with(cx, |d, _| d.selected_count()), 0);
    }
}
