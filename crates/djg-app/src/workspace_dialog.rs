//! 独立工作区和项目工作区共用编辑器。关联、移除和记忆修改先留在草稿，保存时一起检查。
use std::path::PathBuf;

use djg_core::workspace::WorkspaceSource;
use djg_plugins::workbench::workspace::Workspace;
use gpui_kit::Subscription;
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;

use crate::kit::{self, Segmented, card, hint, note};
use crate::model::Model;
use crate::prelude::*;

const NOTES_LIMIT: usize = 16 * 1024;

fn notes_template() -> String {
    ::djg_l10n::t!("# 工作区说明\n\n## 目录分工\n- \n\n## 常用命令\n- \n\n## 约定与记忆\n- \n").to_string()
}

fn notes_size_label(bytes: usize) -> String {
    if bytes < 1024 { format!("{bytes} B / 16 KiB") } else { format!("{:.1} / 16.0 KiB", bytes as f64 / 1024.0) }
}

pub fn open(model: Entity<Model>, primary: PathBuf, window: &mut Window, cx: &mut App) {
    let draft = model.read(cx).core.workbench.workspace(&primary);
    open_editor(model, draft, false, window, cx);
}

pub fn open_by_id(model: Entity<Model>, id: &str, window: &mut Window, cx: &mut App) {
    let draft = model.read(cx).core.workbench.workspace_by_id(id);
    open_editor(model, draft, false, window, cx);
}

pub fn create(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let draft = model.read(cx).core.workbench.new_workspace();
    open_editor(model, draft, true, window, cx);
}

pub fn open_notes(model: Entity<Model>, id: String, window: &mut Window, cx: &mut App) {
    let wb = model.read(cx).core.workbench.clone();
    let ws = match wb.workspace_by_id(&id) {
        Ok(ws) => ws,
        Err(e) => {
            kit::warn(window, cx, e);
            return;
        }
    };
    let initial = wb.notes(&id);
    let file = wb.workspace_file(&id).ok();
    let notes = cx.new(|cx| {
        let mut input = TextareaState::new(window, cx)
            .rows(14)
            .placeholder(::djg_l10n::t!("写下各目录的关系、启动方式或团队约定。请勿填写密钥。"));
        if let Ok(body) = &initial {
            input.set_value(body.clone(), window, cx);
        }
        input
    });
    let ws_name = ws.name.clone();
    let view = cx.new(|cx| {
        let observe = cx.observe(&notes, |_, _, cx| cx.notify());
        WorkspaceNotesDialog { model, id, name: ws_name, notes, initial, file, error: None, _observe: observe }
    });
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("编辑 workspace.md")))
            .w(px(680.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

pub fn delete_confirm(model: Entity<Model>, id: String, name: String, window: &mut Window, cx: &mut App) {
    kit::confirm(
        window,
        cx,
        ::djg_l10n::t!("删除工作区？"),
        ::djg_l10n::t!(
            "将删除工作区「{name}」的配置、workspace.md 记忆与内部工作目录，并归档其会话。所有关联目录中的文件都会完整保留，不会被删除。";
            name: name
        ),
        ::djg_l10n::t!("删除"),
        true,
        move |window, cx| {
            if let Err(e) = model.update(cx, |m, cx| m.delete_workspace(&id, cx)) {
                kit::fail(window, cx, e);
            }
        },
    );
}

fn open_editor(
    model: Entity<Model>,
    draft: Result<Workspace, String>,
    creating: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let draft = match draft {
        Ok(ws) => ws,
        Err(e) => {
            kit::warn(window, cx, e);
            return;
        }
    };
    let wb = model.read(cx).core.workbench.clone();
    let name = cx.new(|cx| {
        InputState::new(window, cx).placeholder(::djg_l10n::t!("工作区名称")).default_value(draft.name.clone())
    });
    let initial = wb.notes(&draft.id);
    let notes = cx.new(|cx| {
        let mut input = TextareaState::new(window, cx)
            .rows(8)
            .placeholder(::djg_l10n::t!("写下各目录的关系、启动方式或团队约定。请勿填写密钥。"));
        if let Ok(body) = &initial {
            input.set_value(body.clone(), window, cx);
        }
        input
    });
    let file = wb.workspace_file(&draft.id).ok();
    let title = if creating { ::djg_l10n::t!("新建工作区") } else { ::djg_l10n::t!("工作区设置") };
    let view = cx.new(|cx| {
        let _observe_notes = cx.observe(&notes, |_, _, cx| cx.notify());
        WorkspaceDialog { model, draft, creating, name, notes, initial, file, error: None, _observe_notes }
    });
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(title))
            .w(px(680.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

struct WorkspaceDialog {
    model: Entity<Model>,
    draft: Workspace,
    creating: bool,
    name: Entity<InputState>,
    notes: Entity<TextareaState>,
    initial: Result<String, String>,
    file: Option<PathBuf>,
    error: Option<String>,
    _observe_notes: Subscription,
}

impl WorkspaceDialog {
    fn pick(&self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some(::djg_l10n::t!("关联目录").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                let _ = this.update_in(cx, |this, _, cx| {
                    let mut draft = this.draft.clone();
                    match paths.iter().try_for_each(|path| draft.add(path)) {
                        Ok(()) => {
                            draft.enabled = this.draft.enabled || !draft.independent;
                            this.draft = draft;
                            this.error = None;
                        }
                        Err(e) => this.error = Some(e),
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn reload_notes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wb = self.model.read(cx).core.workbench.clone();
        let next = wb.notes(&self.draft.id);
        if let Ok(body) = &next {
            self.notes.update(cx, |input, cx| input.set_value(body.clone(), window, cx));
        }
        self.initial = next;
        self.error = None;
        cx.notify();
    }

    fn insert_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tpl = notes_template();
        self.notes.update(cx, |input, cx| input.set_value(tpl, window, cx));
        self.error = None;
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.draft.name = self.name.read(cx).value().trim().to_string();
        let after = self.notes.read(cx).value().to_string();
        let change = self
            .initial
            .as_ref()
            .ok()
            .filter(|before| **before != after)
            .map(|before| (before.as_str(), after.as_str()));
        let wb = self.model.read(cx).core.workbench.clone();
        if let Err(e) = wb.save_workspace(&self.draft, change) {
            self.error = Some(e);
            cx.notify();
            return;
        }
        let path = self.draft.primary.clone();
        self.model.update(cx, |model, cx| {
            model.reload_workspaces(cx);
            if self.creating {
                model.set_workspace(path, cx);
            }
        });
        window.close_dialog(cx);
    }
}

impl Render for WorkspaceDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let view = cx.entity();
        let mode = Segmented::new(
            "workspace-mode",
            [::djg_l10n::t!("单目录"), ::djg_l10n::t!("多目录工作区")],
            usize::from(self.draft.enabled),
        )
        .on_select(move |ix, _, cx| {
            view.update(cx, |this, cx| {
                this.draft.enabled = *ix == 1;
                this.error = None;
                cx.notify();
            })
        });
        let folders = self
            .draft
            .folders
            .iter()
            .enumerate()
            .map(|(ix, folder)| {
                let path = folder.path.clone();
                let reveal_path = path.clone();
                h_flex()
                    .items_center()
                    .gap_2()
                    .px_2()
                    .py_1p5()
                    .rounded(px(6.))
                    .bg(cx.theme().muted.opacity(0.45))
                    .child(Icon::new(IconName::Folder).size_4().flex_shrink_0().text_color(muted))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().truncate().text_sm().font_medium().child(kit::dir_name(&path)))
                            .child(div().truncate().text_xs().text_color(muted).child(kit::tilde(&path))),
                    )
                    .when(!folder.available(), |row| {
                        row.child(div().text_xs().text_color(danger).child(::djg_l10n::t!("目录已失效")))
                    })
                    .when(folder.available(), |row| {
                        row.child(
                            Button::new(("reveal-folder", ix))
                                .small()
                                .ghost()
                                .icon(IconName::ExternalLink)
                                .tooltip(kit::reveal_label())
                                .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
                        )
                    })
                    .child(Button::new(("unlink", ix)).small().ghost().label(::djg_l10n::t!("移除")).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.draft.folders.remove(ix);
                            this.error = None;
                            cx.notify();
                        }),
                    ))
            })
            .collect::<Vec<_>>();
        let mut body = v_flex().gap_3().pr_2().when(!self.draft.independent, |body| {
            body.child(
                card(cx)
                    .child(hint(::djg_l10n::t!("主目录 · 相对路径、终端和 Git 的起点"), cx))
                    .child(div().text_sm().child(kit::tilde(&self.draft.primary))),
            )
        });
        if self.draft.independent || self.draft.enabled {
            let add = Button::new("workspace-add")
                .small()
                .outline()
                .icon(IconName::Plus)
                .label(::djg_l10n::t!("关联目录"))
                .on_click(cx.listener(|this, _, window, cx| this.pick(window, cx)));
            let description = if self.draft.independent {
                ::djg_l10n::t!(
                    "可以先创建空工作区。关联目录可用于交互式对话，目录路径会随请求发送。移除关联会保留源文件。"
                )
            } else {
                ::djg_l10n::t!(
                    "目录路径会随请求发送。关联目录沿用主目录的读写权限，定时任务除外。移除关联不会删除文件。"
                )
            };
            let list = card(cx)
                .child(hint(::djg_l10n::t!("工作区名称"), cx))
                .child(Input::new(&self.name))
                .child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .child(div().font_semibold().child(::djg_l10n::t!("关联目录（{}）", folders.len())))
                        .child(add),
                )
                .children(folders)
                .child(note(description, cx));
            let current_notes = self.notes.read(cx).value();
            let note_bytes = current_notes.len();
            let over_limit = note_bytes > NOTES_LIMIT;
            let notes_empty = current_notes.trim().is_empty();
            let header = h_flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    h_flex().items_center().gap_2().child(div().font_semibold().child("workspace.md")).child(
                        div()
                            .text_xs()
                            .text_color(if over_limit { danger } else { muted })
                            .child(notes_size_label(note_bytes)),
                    ),
                )
                .child(
                    h_flex()
                        .items_center()
                        .gap_1()
                        .when(notes_empty && self.initial.is_ok(), |row| {
                            row.child(
                                Button::new("workspace-insert-template")
                                    .ghost()
                                    .small()
                                    .label(::djg_l10n::t!("插入模板"))
                                    .on_click(cx.listener(|this, _, window, cx| this.insert_template(window, cx))),
                            )
                        })
                        .when(!self.creating, |row| {
                            row.child(
                                Button::new("workspace-reload-notes")
                                    .ghost()
                                    .small()
                                    .icon(IconName::RefreshCw)
                                    .tooltip(::djg_l10n::t!("重新读取"))
                                    .on_click(cx.listener(|this, _, window, cx| this.reload_notes(window, cx))),
                            )
                        })
                        .when_some(self.file.clone().filter(|p| p.is_file()), |row, path| {
                            row.child(
                                Button::new("workspace-show")
                                    .ghost()
                                    .small()
                                    .label(kit::reveal_label())
                                    .on_click(move |_, _, cx| cx.reveal_path(&path)),
                            )
                        }),
                );
            let privacy =
                ::djg_l10n::t!("记忆保存在本机，最多 16 KiB。启用项目记忆且接收方符合限制时，正文会发给模型。");
            let editor = card(cx)
                .child(header)
                .when_some(self.file.as_ref(), |col, path| col.child(hint(kit::tilde(path), cx)))
                .when(self.initial.is_ok(), |col| col.child(Textarea::new(&self.notes)))
                .when_some(self.initial.as_ref().err(), |col, e| col.child(div().text_color(danger).child(e.clone())))
                .child(note(privacy, cx));
            body = body.child(list).child(editor);
        } else {
            body = body.child(note(
                ::djg_l10n::t!(
                    "切换到多目录工作区即可关联其他项目。切回单目录后，保留关联列表和记忆，后续请求不再带上它们。"
                ),
                cx,
            ));
        }
        v_flex()
            .p_4()
            .gap_3()
            .max_h(px(630.))
            .when(!self.draft.independent, |body| body.child(mode))
            .child(div().id("workspace-scroll").min_h_0().overflow_y_scrollbar().child(body))
            .when_some(self.error.clone(), |col, e| col.child(div().text_sm().text_color(danger).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("workspace-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("workspace-save")
                            .primary()
                            .label(if self.creating { ::djg_l10n::t!("创建") } else { ::djg_l10n::t!("保存") })
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}

struct WorkspaceNotesDialog {
    model: Entity<Model>,
    id: String,
    name: String,
    notes: Entity<TextareaState>,
    initial: Result<String, String>,
    file: Option<PathBuf>,
    error: Option<String>,
    _observe: Subscription,
}

impl WorkspaceNotesDialog {
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let wb = self.model.read(cx).core.workbench.clone();
        let next = wb.notes(&self.id);
        if let Ok(body) = &next {
            self.notes.update(cx, |input, cx| input.set_value(body.clone(), window, cx));
        }
        self.initial = next;
        self.error = None;
        cx.notify();
    }

    fn insert_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tpl = notes_template();
        self.notes.update(cx, |input, cx| input.set_value(tpl, window, cx));
        self.error = None;
        cx.notify();
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Ok(before) = &self.initial else {
            self.error = self.initial.clone().err();
            cx.notify();
            return;
        };
        let after = self.notes.read(cx).value().to_string();
        if *before != after {
            let wb = self.model.read(cx).core.workbench.clone();
            if let Err(e) = wb.save_workspace_notes(&self.id, before, &after) {
                self.error = Some(e);
                cx.notify();
                return;
            }
            self.model.update(cx, |m, cx| m.reload_workspaces(cx));
        }
        window.close_dialog(cx);
    }
}

impl Render for WorkspaceNotesDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let danger = cx.theme().danger;
        let value = self.notes.read(cx).value();
        let bytes = value.len();
        let over_limit = bytes > NOTES_LIMIT;
        let empty = value.trim().is_empty();
        v_flex()
            .p_4()
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(div().font_semibold().truncate().child(self.name.clone()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(if over_limit { danger } else { muted })
                                            .child(notes_size_label(bytes)),
                                    ),
                            )
                            .when_some(self.file.as_ref(), |col, path| col.child(hint(kit::tilde(path), cx))),
                    )
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1()
                            .when(empty && self.initial.is_ok(), |row| {
                                row.child(
                                    Button::new("notes-insert-template")
                                        .ghost()
                                        .small()
                                        .label(::djg_l10n::t!("插入模板"))
                                        .on_click(cx.listener(|this, _, window, cx| this.insert_template(window, cx))),
                                )
                            })
                            .child(
                                Button::new("notes-reload")
                                    .ghost()
                                    .small()
                                    .icon(IconName::RefreshCw)
                                    .tooltip(::djg_l10n::t!("重新读取"))
                                    .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
                            )
                            .when_some(self.file.clone().filter(|p| p.is_file()), |row, path| {
                                row.child(
                                    Button::new("notes-reveal")
                                        .ghost()
                                        .small()
                                        .label(kit::reveal_label())
                                        .on_click(move |_, _, cx| cx.reveal_path(&path)),
                                )
                            }),
                    ),
            )
            .when(self.initial.is_ok(), |col| col.child(Textarea::new(&self.notes)))
            .when_some(self.initial.as_ref().err(), |col, e| col.child(div().text_color(danger).child(e.clone())))
            .child(note(
                ::djg_l10n::t!("记忆保存在本机，最多 16 KiB。启用项目记忆且接收方符合限制时，正文会发给模型。"),
                cx,
            ))
            .when_some(self.error.clone(), |col, e| col.child(div().text_sm().text_color(danger).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("notes-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("notes-save")
                            .primary()
                            .label(::djg_l10n::t!("保存"))
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}

pub fn manage(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| {
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        WorkspaceManager { model, _observe: observe }
    });
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("管理工作区")))
            .w(px(700.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

pub fn activate(model: &Entity<Model>, id: &str, window: &mut Window, cx: &mut App) -> bool {
    match model.update(cx, |m, cx| m.switch_workspace(id, cx)) {
        Ok(()) => true,
        Err(e) => {
            kit::warn(window, cx, e);
            false
        }
    }
}

struct WorkspaceManager {
    model: Entity<Model>,
    _observe: Subscription,
}

impl WorkspaceManager {
    fn toggle_archive(&self, id: &str, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        let wb = self.model.read(cx).core.workbench.clone();
        let result = wb.workspace_by_id(id).and_then(|mut ws| {
            ws.enabled = enabled;
            wb.save_workspace(&ws, None)?;
            Ok(ws.primary)
        });
        match result {
            Ok(path) => {
                self.model.update(cx, |m, cx| {
                    m.reload_workspaces(cx);
                    if !enabled && m.workspace == path {
                        let _ = m.start_global_chat(cx);
                    }
                });
                cx.notify();
            }
            Err(e) => kit::warn(window, cx, e),
        }
    }
}

impl Render for WorkspaceManager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let current = self.model.read(cx).workspace.clone();
        let entries = self.model.read(cx).workspace_entries().to_vec();
        let rows = entries
            .into_iter()
            .map(|entry| {
                let is_current = entry.path == current;
                let is_independent = entry.independent;
                let edit_id = entry.id.clone();
                let open_id = entry.id.clone();
                let notes_id = entry.id.clone();
                let archive_id = entry.id.clone();
                let delete_id = entry.id.clone();
                let delete_name = entry.name.clone();
                let reuse = entry.enabled && entry.path.is_dir();
                let location = if !entry.enabled {
                    ::djg_l10n::t!("已归档").to_string()
                } else if !entry.independent {
                    if entry.folders.is_empty() {
                        ::djg_l10n::t!("项目工作区 · {}", kit::tilde(&entry.path))
                    } else {
                        ::djg_l10n::t!("项目工作区 · 关联 {} 个目录", entry.folders.len())
                    }
                } else if entry.folders.is_empty() {
                    ::djg_l10n::t!("独立工作区 · 暂未关联目录").to_string()
                } else {
                    ::djg_l10n::t!("独立工作区 · {} 个关联目录", entry.folders.len())
                };
                let folder_preview = (!entry.folders.is_empty()).then(|| {
                    entry
                        .folders
                        .iter()
                        .take(3)
                        .map(|p| kit::dir_name(p))
                        .collect::<Vec<_>>()
                        .join(::djg_l10n::t!("、"))
                        + if entry.folders.len() > 3 { "…" } else { "" }
                });
                h_flex()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .rounded(px(8.))
                    .when(is_current, |row| row.bg(theme.muted.opacity(0.5)))
                    .child(Icon::new(IconName::Layers).size_4().flex_shrink_0().text_color(if is_current {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    }))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(div().truncate().font_medium().child(entry.name))
                                    .when(is_current, |row| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .px_1p5()
                                                .py_0p5()
                                                .rounded(px(4.))
                                                .bg(theme.primary.opacity(0.14))
                                                .text_color(theme.primary)
                                                .text_xs()
                                                .child(::djg_l10n::t!("当前")),
                                        )
                                    }),
                            )
                            .child(div().truncate().text_xs().text_color(theme.muted_foreground).child(location))
                            .when_some(folder_preview, |col, preview| {
                                col.child(div().truncate().text_xs().text_color(theme.muted_foreground).child(preview))
                            }),
                    )
                    .when(reuse, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("workspace-open-{open_id}")))
                                .small()
                                .label(::djg_l10n::t!("打开"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if activate(&this.model, &open_id, window, cx) {
                                        window.close_dialog(cx);
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("workspace-notes-{notes_id}")))
                            .small()
                            .ghost()
                            .label("workspace.md")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                open_notes(this.model.clone(), notes_id.clone(), window, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("workspace-edit-{edit_id}")))
                            .small()
                            .ghost()
                            .label(::djg_l10n::t!("编辑"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let draft = this.model.read(cx).core.workbench.workspace_by_id(&edit_id);
                                open_editor(this.model.clone(), draft, false, window, cx);
                            })),
                    )
                    .child(
                        Button::new(SharedString::from(format!("workspace-archive-{archive_id}")))
                            .small()
                            .ghost()
                            .label(if entry.enabled { ::djg_l10n::t!("归档") } else { ::djg_l10n::t!("恢复") })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_archive(&archive_id, !entry.enabled, window, cx)
                            })),
                    )
                    .when(is_independent, |row| {
                        row.child(
                            Button::new(SharedString::from(format!("workspace-delete-{delete_id}")))
                                .small()
                                .ghost()
                                .icon(IconName::Trash)
                                .tooltip(::djg_l10n::t!("删除工作区"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    delete_confirm(
                                        this.model.clone(),
                                        delete_id.clone(),
                                        delete_name.clone(),
                                        window,
                                        cx,
                                    );
                                })),
                        )
                    })
            })
            .collect::<Vec<_>>();
        v_flex()
            .p_4()
            .gap_3()
            .max_h(px(525.))
            .child(
                h_flex().justify_end().child(
                    Button::new("manager-create")
                        .small()
                        .primary()
                        .icon(IconName::Plus)
                        .label(::djg_l10n::t!("新建工作区"))
                        .on_click(cx.listener(|this, _, window, cx| create(this.model.clone(), window, cx))),
                ),
            )
            .when(rows.is_empty(), |body| body.child(note(::djg_l10n::t!("还没有工作区。"), cx)))
            .child(div().id("workspace-list").min_h_0().overflow_y_scrollbar().child(v_flex().children(rows)))
            .child(note(::djg_l10n::t!("归档会停用关联目录，保留工作区文件、记忆和历史对话。"), cx))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::{files::FilesPanel, model::Model, project::Project, testkit};
    use gpui_kit::{AppContext as _, TestAppContext};

    #[gpui_kit::test]
    fn 侧栏切换空工作区和已有会话并记住位置(cx: &mut TestAppContext) {
        let (_rig, core) = testkit::boot(&[]);
        let mut first = core.workbench.new_workspace().unwrap();
        let mut second = core.workbench.new_workspace().unwrap();
        first.name = "Design".into();
        second.name = "Engineering".into();
        for ws in [&first, &second] {
            core.workbench.save_workspace(ws, None).unwrap();
        }
        let session = core.harness.new_session(second.primary.clone()).unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        model.update(cx, |m, _| m.show_active());
        let (window, _) =
            testkit::open(cx, |window, cx| cx.new(|cx| crate::sidebar::Sidebar::new(model.clone(), window, cx)));
        model.update(cx, |m, cx| {
            m.switch_workspace(&first.id, cx).unwrap();
            assert_eq!(m.workspace, first.primary);
            assert!(m.selected().is_none());
            m.switch_workspace(&second.id, cx).unwrap();
            assert_eq!(m.workspace, second.primary);
            assert_eq!(m.selected(), Some(session.id.as_str()));
        });
        testkit::draw(cx, window);
        cx.update_window(window, |_, window, cx| super::manage(model.clone(), window, cx)).unwrap();
        testkit::draw(cx, window);
        assert!(testkit::dialog_open(cx, window));
        assert_eq!(core.config.get().ui.last_workspace.as_deref(), second.primary.to_str());
        let reopened = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        reopened.update(cx, |m, _| {
            m.show_active();
            assert_eq!(m.workspace, second.primary);
            assert_eq!(m.selected(), Some(session.id.as_str()));
        });
    }

    #[gpui_kit::test]
    fn 多目录文件树和工作区窗口可绘制且移除后刷新(cx: &mut TestAppContext) {
        let (_rig, core) = testkit::boot(&[]);
        let tmp = std::env::temp_dir().join(djg_core::new_id());
        let a = tmp.join("main");
        let b = tmp.join("linked");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let a = djg_plugins::workbench::canonical(&a);
        let b = djg_plugins::workbench::canonical(&b);
        fs::write(b.join("hello.txt"), "hi").unwrap();
        let mut ws = core.workbench.workspace(&a).unwrap();
        ws.name = "test-project".into();
        ws.add(&b).unwrap();
        core.workbench.save_workspace(&ws, Some(("", "test notes"))).unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        model.update(cx, |m, cx| m.set_workspace(a.clone(), cx));
        let project = cx.update(|cx| cx.new(|cx| Project::new(model.clone(), cx)));
        let (window, _) = testkit::open(cx, |_, cx| cx.new(|cx| FilesPanel::new(model.clone(), project.clone(), cx)));
        cx.run_until_parked();
        testkit::draw(cx, window);
        project.update(cx, |p, cx| {
            assert_eq!(p.rows().iter().filter(|r| r.depth == 0).count(), 2);
            assert!(p.rename(&b, &tmp.join("new"), cx).is_err());
            p.reveal(&b.join("hello.txt"), cx);
        });
        cx.run_until_parked();
        assert!(project.read_with(cx, |p, _| p.rows().iter().any(|r| r.path == b.join("hello.txt"))));
        cx.update_window(window, |_, window, cx| super::open(model.clone(), a.clone(), window, cx)).unwrap();
        cx.run_until_parked();
        testkit::draw(cx, window);
        assert!(testkit::dialog_open(cx, window));
        let mut draft = core.workbench.workspace(&a).unwrap();
        draft.enabled = false;
        core.workbench.save_workspace(&draft, None).unwrap();
        model.update(cx, |m, cx| m.reload_workspaces(cx));
        cx.run_until_parked();
        assert!(project.read_with(cx, |p, _| p.rows().iter().all(|r| !r.path.starts_with(&b))));
        fs::remove_dir_all(tmp).unwrap();
    }

    #[gpui_kit::test]
    fn 独立工作区专属分组_不污染最近项目_可编辑记忆并安全删除(cx: &mut TestAppContext) {
        let (_rig, core) = testkit::boot(&[]);
        let mut ws = core.workbench.new_workspace().unwrap();
        ws.name = "Standalone".into();
        core.workbench.save_workspace(&ws, Some(("", "initial note"))).unwrap();

        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        model.update(cx, |m, cx| {
            assert_eq!(m.sidebar_workspace_groups().len(), 1);
            assert!(m.sidebar_groups().iter().all(|(p, _)| p != &ws.primary));
            m.switch_workspace(&ws.id, cx).unwrap();
            assert!(m.recent_project_paths().is_empty());
            assert!(core.config.get().ui.recent_workspaces.is_empty());
            assert!(m.workspace_summary(&ws.primary).is_some());
        });

        let project = cx.update(|cx| cx.new(|cx| Project::new(model.clone(), cx)));
        let (window, _) =
            testkit::open(cx, |window, cx| cx.new(|cx| crate::sidebar::Sidebar::new(model.clone(), window, cx)));
        testkit::draw(cx, window);

        // 打开独立 workspace.md 编辑弹窗并绘制
        cx.update_window(window, |_, window, cx| super::open_notes(model.clone(), ws.id.clone(), window, cx)).unwrap();
        cx.run_until_parked();
        testkit::draw(cx, window);
        assert!(testkit::dialog_open(cx, window));

        // 欢迎页、文件树与 Git 面板在空独立工作区下均可正常绘制
        let (win2, _) =
            testkit::open(cx, |window, cx| cx.new(|cx| crate::welcome::Welcome::new(model.clone(), window, cx)));
        testkit::draw(cx, win2);
        let (win3, _) = testkit::open(cx, |_, cx| cx.new(|cx| FilesPanel::new(model.clone(), project.clone(), cx)));
        testkit::draw(cx, win3);
        let (win4, _) = testkit::open(cx, |window, cx| {
            cx.new(|cx| crate::gitpanel::GitPanel::new(model.clone(), project.clone(), window, cx))
        });
        testkit::draw(cx, win4);

        // 删除当前激活的独立工作区后安全回退到全局目录
        model.update(cx, |m, cx| {
            m.delete_workspace(&ws.id, cx).unwrap();
            assert!(m.sidebar_workspace_groups().is_empty());
            assert!(m.is_global(&m.workspace));
        });
        assert!(core.workbench.workspace_by_id(&ws.id).is_err());
    }
}
