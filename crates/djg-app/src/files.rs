//! 侧栏的「文件」页：项目文件树。
//!
//! 只读展开了的目录（懒加载），文件名按 Git 状态着色并带角标，被忽略的灰着；
//! 单击打开预览标签，双击固定；方向键、回车、右键菜单都能用。

use std::path::{Path, PathBuf};

use gpui_kit::component::ActiveTheme;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;

use crate::kit::{self, icon_button, note};
use crate::model::{Model, file_name};
use crate::prelude::*;
use crate::project::{Project, Row, RowKind};
use crate::sidebar::pick_folder;
use crate::tabs::TabKind;
use crate::theme::{Tone, tone_colors};
use crate::workbench;

const ROW_HEIGHT: f32 = 26.;
const INDENT: f32 = 14.;

actions!(file_tree, [SelectPrev, SelectNext, Expand, Collapse, OpenSelected, TrashSelected]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", SelectPrev, Some("FileTree")),
        KeyBinding::new("down", SelectNext, Some("FileTree")),
        KeyBinding::new("right", Expand, Some("FileTree")),
        KeyBinding::new("left", Collapse, Some("FileTree")),
        KeyBinding::new("enter", OpenSelected, Some("FileTree")),
        // macOS 用 ⌘⌫，别的系统的文件管理器都是 Delete 键
        if cfg!(target_os = "macos") {
            KeyBinding::new("cmd-backspace", TrashSelected, Some("FileTree"))
        } else {
            KeyBinding::new("delete", TrashSelected, Some("FileTree"))
        },
    ]);
}

pub struct FilesPanel {
    model: Entity<Model>,
    project: Entity<Project>,
    rows: Vec<Row>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    /// 前台文件已经在树里露出过了（换了才再露一次，免得和用户自己的点选打架）。
    revealed: Option<PathBuf>,
    /// 等目录读出来后要滚到的那一行。
    scroll_to: Option<PathBuf>,
    _subs: Vec<Subscription>,
}

impl FilesPanel {
    pub fn new(model: Entity<Model>, project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe(&project, |this, _, cx| {
                this.sync(cx);
                cx.notify();
            }),
            cx.observe(&model, |this, _, cx| {
                this.follow_active(cx);
                cx.notify();
            }),
        ];
        let mut this = Self {
            model,
            project,
            rows: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            revealed: None,
            scroll_to: None,
            _subs: subs,
        };
        this.sync(cx);
        this.follow_active(cx);
        this
    }

    /// 树变了：重新摊平，并处理等着滚动的那一行。
    fn sync(&mut self, cx: &mut Context<Self>) {
        self.rows = self.project.read(cx).rows();
        if let Some(target) = &self.scroll_to
            && let Some(ix) = self.rows.iter().position(|r| &r.path == target && !matches!(r.kind, RowKind::Loading))
        {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Center);
            self.scroll_to = None;
        }
    }

    /// 前台是文件标签时，在树里把它选中、露出来。
    fn follow_active(&mut self, cx: &mut Context<Self>) {
        let path = match self.model.read(cx).tabs.active().map(|t| &t.kind) {
            Some(TabKind::File(path)) => Some(path.clone()),
            _ => None,
        };
        if path == self.revealed {
            return;
        }
        self.revealed = path.clone();
        if let Some(path) = path {
            self.scroll_to = Some(path.clone());
            self.project.update(cx, |p, cx| p.reveal(&path, cx));
        }
    }

    fn selected_ix(&self, cx: &App) -> Option<usize> {
        let selected = self.project.read(cx).selected.as_ref()?;
        self.rows.iter().position(|r| &r.path == selected && is_real(r))
    }

    fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(row) = self.rows.get(ix) {
            let path = row.path.clone();
            self.project.update(cx, |p, cx| {
                p.selected = Some(path);
                cx.notify();
            });
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
    }

    /// 在可选中的行里往上（-1）或往下（1）挪一行。
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let real: Vec<usize> = (0..self.rows.len()).filter(|&i| is_real(&self.rows[i])).collect();
        if real.is_empty() {
            return;
        }
        let next = match self.selected_ix(cx).and_then(|ix| real.iter().position(|&r| r == ix)) {
            Some(pos) => (pos as isize + delta).clamp(0, real.len() as isize - 1) as usize,
            None if delta > 0 => 0,
            None => real.len() - 1,
        };
        self.select(real[next], cx);
    }

    /// 点中一行：目录展开/收起，文件打开（`pin` 为真是固定标签，否则是预览标签）。
    fn activate(&mut self, ix: usize, pin: bool, cx: &mut Context<Self>) {
        let Some(row) = self.rows.get(ix).cloned() else { return };
        self.select(ix, cx);
        match row.kind {
            RowKind::Dir { .. } => self.project.update(cx, |p, cx| p.toggle(&row.path, cx)),
            RowKind::File => {
                self.revealed = Some(row.path.clone());
                self.model.update(cx, |m, cx| m.open_file(row.path.clone(), !pin, cx));
            }
            _ => {}
        }
    }

    fn row(&self, ix: usize, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let row = self.rows[ix].clone();
        let selected = self.project.read(cx).selected.as_deref() == Some(row.path.as_path()) && is_real(&row);

        let base = h_flex()
            .id(("file-row", ix))
            .w_full()
            .h(px(ROW_HEIGHT))
            .pl(px(8. + row.depth as f32 * INDENT))
            .pr_2()
            .gap_1p5()
            .items_center()
            .rounded(px(6.))
            .text_sm();

        match &row.kind {
            RowKind::Loading | RowKind::Empty | RowKind::More(_) => {
                return base
                    .pl(px(8. + row.depth as f32 * INDENT + 20.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(row.name.clone())
                    .into_any_element();
            }
            RowKind::Error(message) => {
                return base
                    .pl(px(8. + row.depth as f32 * INDENT + 20.))
                    .text_xs()
                    .text_color(tone_colors(Tone::Bad, dark).1)
                    .child(::djg_l10n::t!("{}：{message}", row.name; message: message))
                    .into_any_element();
            }
            _ => {}
        }

        let (is_dir, expanded) = match row.kind {
            RowKind::Dir { expanded } => (true, expanded),
            _ => (false, false),
        };
        let tone = row.badge.map(badge_tone);
        let ink = if row.ignored {
            theme.muted_foreground.opacity(0.65)
        } else if let Some(tone) = tone {
            tone_colors(tone, dark).1
        } else if selected {
            theme.sidebar_accent_foreground
        } else {
            theme.sidebar_foreground
        };
        let icon = if is_dir {
            if expanded { IconName::FolderOpen } else { IconName::Folder }
        } else {
            kit::file_icon(&row.path)
        };

        let path = row.path.clone();
        let menu = {
            let (model, project, path, is_dir) = (self.model.clone(), self.project.clone(), path.clone(), is_dir);
            move |menu: PopupMenu, _: &mut Window, cx: &mut Context<PopupMenu>| {
                row_menu(menu, &model, &project, &path, is_dir, cx)
            }
        };

        base.when(selected, |this| this.bg(theme.sidebar_accent))
            .when(!selected, |this| this.hover(|style| style.bg(theme.muted.opacity(0.6))))
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                if !event.standard_click() {
                    return;
                }
                window.focus(&this.focus, cx);
                this.activate(ix, event.click_count() >= 2, cx);
            }))
            .child(div().w(px(14.)).flex_shrink_0().flex().justify_center().text_color(theme.muted_foreground).when(
                is_dir,
                |this| {
                    this.child(
                        Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }).size_3(),
                    )
                },
            ))
            .child(Icon::new(icon).size_4().flex_shrink_0().text_color(if is_dir && !row.ignored && tone.is_none() {
                theme.muted_foreground
            } else {
                ink
            }))
            .child(div().flex_1().min_w_0().truncate().text_color(ink).child(row.name.clone()))
            .when_some(row.badge, |this, badge| {
                this.child(div().flex_shrink_0().text_xs().font_semibold().text_color(ink).child(badge.to_string()))
            })
            .when(row.dir_changed && is_dir && !expanded, |this| {
                this.child(kit::dot(tone_colors(Tone::Warn, dark).1).size(px(6.)))
            })
            .context_menu(menu)
            .into_any_element()
    }

    /// 顶部：项目名（点开可以换项目）与几个常用按钮。
    fn header(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let root = self.project.read(cx).root().to_path_buf();
        let linked_count = self.project.read(cx).linked().len();
        let independent = self.project.read(cx).independent();
        let (model, project) = (self.model.clone(), self.project.clone());
        let recents = model.read(cx).recent_project_paths();
        let active_ws = model.read(cx).workspace_entry(&root).filter(|e| e.enabled).cloned();
        let all_ws: Vec<_> = model.read(cx).workspace_entries().iter().filter(|e| e.enabled).cloned().collect();
        let tip = if active_ws.is_some() {
            model.read(cx).workspace_summary(&root).unwrap_or_else(|| kit::tilde(&root))
        } else {
            kit::tilde(&root)
        };
        let subtitle = if independent {
            if linked_count == 0 {
                ::djg_l10n::t!("独立工作区 · 暂未关联目录").to_string()
            } else {
                ::djg_l10n::t!("已关联 {} 个目录", linked_count)
            }
        } else if active_ws.is_some() && linked_count > 0 {
            ::djg_l10n::t!("{} · 已关联 {} 个目录", kit::tilde(&root), linked_count)
        } else {
            kit::tilde(&root)
        };

        let switcher = {
            let (model, root, recents, all_ws) = (model.clone(), root.clone(), recents, all_ws);
            let global = model.read(cx).is_global(&root);
            let current_ws_id = active_ws.as_ref().map(|e| e.id.clone());
            Button::new("project-switcher")
                .ghost()
                .small()
                .icon(if active_ws.is_some() { IconName::Layers } else { IconName::FolderOpen })
                .label(model.read(cx).project_label(&root))
                .dropdown_caret(true)
                .tooltip(tip)
                .dropdown_menu(move |menu, _, cx| {
                    let mut menu = menu.min_w(px(260.));
                    if !global {
                        let (m, dir) = (model.clone(), root.clone());
                        menu = menu.item(
                            PopupMenuItem::new(if independent {
                                ::djg_l10n::t!("工作区设置")
                            } else {
                                ::djg_l10n::t!("工作区模式…")
                            })
                            .icon(IconName::Layers)
                            .on_click(move |_, window, cx| {
                                crate::workspace_dialog::open(m.clone(), dir.clone(), window, cx)
                            }),
                        );
                        if let Some(id) = current_ws_id.clone() {
                            let m_notes = model.clone();
                            menu = menu.item(
                                PopupMenuItem::new(::djg_l10n::t!("编辑 workspace.md…"))
                                    .icon(IconName::FileText)
                                    .on_click(move |_, window, cx| {
                                        crate::workspace_dialog::open_notes(m_notes.clone(), id.clone(), window, cx)
                                    }),
                            );
                        }
                    }
                    if !all_ws.is_empty() {
                        menu = menu.item(PopupMenuItem::separator());
                        for entry in &all_ws {
                            let (m, id) = (model.clone(), entry.id.clone());
                            let label = if entry.folders.is_empty() {
                                entry.name.clone()
                            } else {
                                format!("{} ({})", entry.name, entry.folders.len())
                            };
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .icon(IconName::Layers)
                                    .checked(current_ws_id.as_deref() == Some(entry.id.as_str()))
                                    .on_click(move |_, window, cx| {
                                        crate::workspace_dialog::activate(&m, &id, window, cx);
                                    }),
                            );
                        }
                    }
                    let recent_items: Vec<_> = recents.iter().filter(|p| **p != root).take(8).cloned().collect();
                    if !recent_items.is_empty() {
                        menu = menu.item(PopupMenuItem::separator());
                        for path in recent_items {
                            let (model, path) = (model.clone(), path.clone());
                            menu = menu.item(
                                PopupMenuItem::new(model.read(cx).project_label(&path))
                                    .icon(IconName::Folder)
                                    .on_click(move |_, _, cx| {
                                        let path = path.clone();
                                        model.update(cx, |m, cx| m.browse_project(path, cx))
                                    }),
                            );
                        }
                    }
                    let model = model.clone();
                    let reveal = root.clone();
                    menu.item(PopupMenuItem::separator())
                        .item(
                            PopupMenuItem::new(::djg_l10n::t!("打开其他文件夹…"))
                                .icon(IconName::FolderOpen)
                                .on_click(move |_, _, cx| pick_folder(model.clone(), false, cx)),
                        )
                        .when(!independent, |menu| {
                            menu.item(
                                PopupMenuItem::new(kit::reveal_label())
                                    .icon(IconName::ExternalLink)
                                    .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                            )
                        })
                })
        };

        let ws_notes_btn = active_ws.as_ref().map(|entry| {
            let (m, id) = (model.clone(), entry.id.clone());
            icon_button(
                "tree-ws-notes",
                IconName::FileText,
                ::djg_l10n::t!("编辑 workspace.md"),
                move |_, window, cx| crate::workspace_dialog::open_notes(m.clone(), id.clone(), window, cx),
            )
        });
        let ws_links_btn = active_ws.as_ref().map(|entry| {
            let (m, dir) = (model.clone(), entry.path.clone());
            icon_button(
                "tree-ws-links",
                IconName::FolderPlus,
                ::djg_l10n::t!("管理关联目录"),
                move |_, window, cx| crate::workspace_dialog::open(m.clone(), dir.clone(), window, cx),
            )
        });

        let new_file = {
            let (model, project, root) = (model.clone(), project.clone(), root.clone());
            icon_button("tree-new-file", IconName::FilePlus, ::djg_l10n::t!("新建文件"), move |_, window, cx| {
                new_dialog(&model, &project, root.clone(), false, window, cx)
            })
        };
        let new_dir = {
            let (model, project, root) = (model.clone(), project.clone(), root.clone());
            icon_button(
                "tree-new-dir",
                IconName::FolderPlus,
                ::djg_l10n::t!("新建文件夹"),
                move |_, window, cx| new_dialog(&model, &project, root.clone(), true, window, cx),
            )
        };
        let refresh = {
            let project = project.clone();
            let model = model.clone();
            icon_button("tree-refresh", IconName::RefreshCw, ::djg_l10n::t!("刷新"), move |_, _, cx| {
                model.update(cx, |m, cx| m.reload_workspaces(cx));
                project.update(cx, |p, cx| p.refresh(cx))
            })
        };
        let collapse = {
            let project = project.clone();
            icon_button("tree-collapse", IconName::ChevronsDownUp, ::djg_l10n::t!("全部折叠"), move |_, _, cx| {
                project.update(cx, |p, cx| p.collapse_all(cx))
            })
        };

        v_flex()
            .px_2()
            .pt_2()
            .pb_1p5()
            .gap_0p5()
            .child(
                h_flex()
                    .gap_0p5()
                    .items_center()
                    .child(h_flex().flex_1().min_w_0().child(switcher))
                    .children(ws_notes_btn)
                    .children(ws_links_btn)
                    .child(new_file)
                    .child(new_dir)
                    .child(refresh)
                    .child(collapse),
            )
            .child(div().px_2().truncate().child(note(subtitle, cx)))
            .border_b_1()
            .border_color(theme.sidebar_border)
    }
}

/// 能被选中、点开的行（不含「正在读取」「空文件夹」之类的提示行）。
fn is_real(row: &Row) -> bool {
    matches!(row.kind, RowKind::Dir { .. } | RowKind::File)
}

fn badge_tone(badge: char) -> Tone {
    match badge {
        'A' | 'U' => Tone::Good,
        'D' | '!' => Tone::Bad,
        _ => Tone::Warn,
    }
}

// ---- 右键菜单与对话框 --------------------------------------------------------------------------

/// `path` 所在的文件夹：它本身是目录就是它，否则是它的上一级。
fn dir_of(path: &Path, is_dir: bool) -> PathBuf {
    if is_dir { path.to_path_buf() } else { path.parent().map(Path::to_path_buf).unwrap_or_else(|| path.to_path_buf()) }
}

fn row_menu(
    menu: PopupMenu,
    model: &Entity<Model>,
    project: &Entity<Project>,
    path: &Path,
    is_dir: bool,
    cx: &mut App,
) -> PopupMenu {
    let root = project.read(cx).root().to_path_buf();
    let rel = path.strip_prefix(&root).unwrap_or(path).display().to_string();
    let dir = dir_of(path, is_dir);
    type Action = Box<dyn Fn(&mut Window, &mut App)>;
    let item = |label: &'static str, icon: IconName, f: Action| {
        PopupMenuItem::new(label).icon(icon).on_click(move |_, window, cx| f(window, cx))
    };

    let (m, p, d) = (model.clone(), project.clone(), dir.clone());
    let new_file = item(
        ::djg_l10n::t!("新建文件…"),
        IconName::FilePlus,
        Box::new(move |window, cx| new_dialog(&m, &p, d.clone(), false, window, cx)),
    );
    let (m, p, d) = (model.clone(), project.clone(), dir.clone());
    let new_dir = item(
        ::djg_l10n::t!("新建文件夹…"),
        IconName::FolderPlus,
        Box::new(move |window, cx| new_dialog(&m, &p, d.clone(), true, window, cx)),
    );
    let (m, p, target) = (model.clone(), project.clone(), path.to_path_buf());
    let rename = item(
        ::djg_l10n::t!("重命名…"),
        IconName::Pencil,
        Box::new(move |window, cx| rename_dialog(&m, &p, target.clone(), window, cx)),
    );
    let (m, p, target) = (model.clone(), project.clone(), path.to_path_buf());
    let trash = item(
        kit::trash_label(),
        IconName::Trash,
        Box::new(move |window, cx| trash_dialog(&m, &p, target.clone(), window, cx)),
    );
    let target = path.to_path_buf();
    let reveal = item(kit::reveal_label(), IconName::ExternalLink, Box::new(move |_, cx| cx.reveal_path(&target)));
    let (m, d) = (model.clone(), dir.clone());
    let terminal = item(
        ::djg_l10n::t!("在终端中打开"),
        IconName::SquareTerminal,
        Box::new(move |_, cx| {
            let d = d.clone();
            m.update(cx, |m, cx| m.open_terminal_at(d, cx))
        }),
    );
    let target = path.to_path_buf();
    let copy_path = item(
        ::djg_l10n::t!("复制路径"),
        IconName::Copy,
        Box::new(move |window, cx| kit::copy(window, cx, &target.display().to_string(), ::djg_l10n::t!("路径"))),
    );
    let shown = rel.clone();
    let copy_rel = item(
        ::djg_l10n::t!("复制相对路径"),
        IconName::Copy,
        Box::new(move |window, cx| kit::copy(window, cx, &shown, ::djg_l10n::t!("相对路径"))),
    );
    let m = model.clone();
    let mention = item(
        ::djg_l10n::t!("加入对话"),
        IconName::AtSign,
        Box::new(move |_, cx| {
            let text = format!("@{rel} ");
            m.update(cx, |m, cx| m.insert_into_chat(text, cx))
        }),
    );

    let mut menu = menu.min_w(px(200.));
    if !is_dir {
        let (m, target) = (model.clone(), path.to_path_buf());
        menu = menu.item(item(
            ::djg_l10n::t!("打开"),
            IconName::File,
            Box::new(move |_, cx| {
                let target = target.clone();
                m.update(cx, |m, cx| m.open_file(target, false, cx))
            }),
        ));
    }
    menu.item(new_file)
        .item(new_dir)
        .when(!project.read(cx).is_root(path), |menu| menu.item(PopupMenuItem::separator()).item(rename).item(trash))
        .item(PopupMenuItem::separator())
        .item(mention)
        .item(terminal)
        .item(reveal)
        .item(copy_path)
        .item(copy_rel)
}

/// 在 `dir` 里新建文件或文件夹，名字可以带子目录。
fn new_dialog(
    model: &Entity<Model>,
    project: &Entity<Project>,
    dir: PathBuf,
    folder: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let (model, project) = (model.clone(), project.clone());
    let (title, ok) = if folder {
        (::djg_l10n::t!("新建文件夹"), ::djg_l10n::t!("创建"))
    } else {
        (::djg_l10n::t!("新建文件"), ::djg_l10n::t!("创建"))
    };
    let shown = kit::tilde(&dir);
    kit::prompt(
        window,
        cx,
        ::djg_l10n::t!("{title}（在 {shown}）"; title: title, shown: shown),
        if folder {
            ::djg_l10n::t!("文件夹名")
        } else {
            ::djg_l10n::t!("文件名，可以带子目录，比如 src/lib.rs")
        },
        "",
        ok,
        move |name, _, cx| {
            let target = checked_join(&dir, &name)?;
            project.update(cx, |p, cx| if folder { p.create_dir(&target, cx) } else { p.create_file(&target, cx) })?;
            project.update(cx, |p, cx| p.reveal(&target, cx));
            if !folder {
                model.update(cx, |m, cx| m.open_file(target.clone(), false, cx));
            }
            Ok(())
        },
    );
}

/// 名字拼到目录后面，不允许跳出这个目录。
fn checked_join(dir: &Path, name: &str) -> Result<PathBuf, String> {
    let rel = Path::new(name.trim_matches(std::path::is_separator));
    let escapes = rel.components().any(|c| !matches!(c, std::path::Component::Normal(_)));
    if escapes || rel.as_os_str().is_empty() {
        return Err(::djg_l10n::t!("名字里不能有 .. 或以 / 开头").to_string());
    }
    Ok(dir.join(rel))
}

fn rename_dialog(model: &Entity<Model>, project: &Entity<Project>, path: PathBuf, window: &mut Window, cx: &mut App) {
    let (model, project) = (model.clone(), project.clone());
    let current = file_name(&path);
    kit::prompt(
        window,
        cx,
        ::djg_l10n::t!("重命名「{current}」"; current: current),
        ::djg_l10n::t!("新名字"),
        current.clone(),
        ::djg_l10n::t!("重命名"),
        move |name, _, cx| {
            if name.contains(std::path::is_separator) {
                return Err(::djg_l10n::t!("名字里不能有 /").to_string());
            }
            if name.is_empty() || name == "." || name == ".." {
                return Err(::djg_l10n::t!("名字里不能有 .. 或以 / 开头").to_string());
            }
            if name == current {
                return Ok(());
            }
            let target = path.with_file_name(&name);
            project.update(cx, |p, cx| p.rename(&path, &target, cx))?;
            workbench::renamed(&model, &path, &target, cx);
            Ok(())
        },
    );
}

fn trash_dialog(model: &Entity<Model>, project: &Entity<Project>, path: PathBuf, window: &mut Window, cx: &mut App) {
    let (model, project) = (model.clone(), project.clone());
    let name = file_name(&path);
    let dirty = workbench::dirty_under(&model, &path, cx);
    let note = if dirty {
        ::djg_l10n::t!("里面有还没保存的修改，移走后这些修改会丢失。")
    } else {
        kit::trash_note()
    };
    kit::confirm(window, cx, kit::trash_title(&name), note, kit::trash_button(), true, move |window, cx| match project
        .update(cx, |p, cx| p.trash(&path, cx))
    {
        Ok(()) => workbench::removed(&model, &path, cx),
        Err(e) => kit::fail(window, cx, e),
    });
}

// ---- 渲染 --------------------------------------------------------------------------------------

impl Render for FilesPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let count = self.rows.len();
        let empty_independent = {
            let p = self.project.read(cx);
            p.independent() && p.linked().is_empty() && self.rows.iter().all(|r| matches!(r.kind, RowKind::Empty))
        };
        let root_for_cta = self.project.read(cx).root().to_path_buf();
        let model_for_cta = self.model.clone();
        let list = if empty_independent {
            v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .gap_2()
                .px_6()
                .child(Icon::new(IconName::Layers).size_8().text_color(theme.muted_foreground))
                .child(div().text_sm().font_medium().child(::djg_l10n::t!("还没有关联目录")))
                .child(
                    div()
                        .text_center()
                        .child(note(::djg_l10n::t!("关联一个或多个本地目录后，即可在这里跨目录浏览文件。"), cx)),
                )
                .child(
                    Button::new("files-link-folder")
                        .primary()
                        .small()
                        .icon(IconName::FolderPlus)
                        .label(::djg_l10n::t!("关联目录"))
                        .on_click(move |_, window, cx| {
                            crate::workspace_dialog::open(model_for_cta.clone(), root_for_cta.clone(), window, cx)
                        }),
                )
                .into_any_element()
        } else {
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    uniform_list(
                        "file-tree",
                        count,
                        cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                            range.filter(|ix| *ix < this.rows.len()).map(|ix| this.row(ix, cx)).collect::<Vec<_>>()
                        }),
                    )
                    .track_scroll(&self.scroll)
                    .size_full()
                    .px_2()
                    .py_1(),
                )
                .vertical_scrollbar(&self.scroll)
                .into_any_element()
        };

        v_flex()
            .id("file-panel")
            .key_context("FileTree")
            .track_focus(&self.focus)
            .flex_1()
            .min_h_0()
            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &Expand, _, cx| {
                let Some(ix) = this.selected_ix(cx) else { return };
                match this.rows[ix].kind {
                    RowKind::Dir { expanded: false } => this.activate(ix, false, cx),
                    // 已经展开了：走到第一个子项
                    RowKind::Dir { expanded: true }
                        if this.rows.get(ix + 1).is_some_and(|r| r.depth > this.rows[ix].depth && is_real(r)) =>
                    {
                        this.select(ix + 1, cx)
                    }
                    _ => {}
                }
            }))
            .on_action(cx.listener(|this, _: &Collapse, _, cx| {
                let Some(ix) = this.selected_ix(cx) else { return };
                let row = this.rows[ix].clone();
                if matches!(row.kind, RowKind::Dir { expanded: true }) {
                    this.project.update(cx, |p, cx| p.toggle(&row.path, cx));
                } else if let Some(parent) =
                    (0..ix).rev().find(|&i| this.rows[i].depth < row.depth && is_real(&this.rows[i]))
                {
                    // 回到上一级目录
                    this.select(parent, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSelected, _, cx| {
                if let Some(ix) = this.selected_ix(cx) {
                    this.activate(ix, true, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &TrashSelected, window, cx| {
                if let Some(ix) = this.selected_ix(cx) {
                    let path = this.rows[ix].path.clone();
                    if !this.project.read(cx).is_root(&path) {
                        trash_dialog(&this.model, &this.project, path, window, cx);
                    }
                }
            }))
            .child(self.header(cx))
            .child(list)
            .bg(theme.sidebar)
    }
}
