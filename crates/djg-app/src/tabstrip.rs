//! 右侧栏顶上的标签栏。
//!
//! 点击切换、悬停出现关闭按钮、中键关闭、双击把预览标签固定下来、拖动排序、右键菜单、「+」打开新标签；
//! 标签多了横向滚动，切换时自动滚到看得见的地方。

use gpui_kit::component::ActiveTheme;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;

use crate::kit;
use crate::model::Model;
use crate::prelude::*;
use crate::rightpanel::Entry;
use crate::tabs::{TabId, TabKind};
use crate::terminaldock::TerminalDock;
use crate::workbench;

pub const HEIGHT: f32 = 36.;

pub struct TabStrip {
    model: Entity<Model>,
    dock: Entity<TerminalDock>,
    scroll: ScrollHandle,
    /// 上次渲染时的前台标签，换了就把它滚到看得见的地方。
    shown: Option<TabId>,
    _subs: Vec<Subscription>,
}

/// 拖动中的标签。
#[derive(Clone)]
struct DraggedTab {
    id: TabId,
    title: SharedString,
}

/// 拖动时跟着鼠标的小标签。
struct TabGhost {
    title: SharedString,
}

impl Render for TabGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .px_3()
            .py_1p5()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .shadow_md()
            .text_sm()
            .child(self.title.clone())
    }
}

/// 渲染一个标签需要的数据，先从状态里取齐。
struct Row {
    id: TabId,
    kind: TabKind,
    title: SharedString,
    /// 同名文件时，用上一级目录名区分。
    hint: Option<SharedString>,
    preview: bool,
    pinned: bool,
    dirty: bool,
    /// 终端里有命令在跑。
    busy: bool,
    /// 终端里的 shell 已经退出。
    exited: bool,
}

impl TabStrip {
    pub fn new(model: Entity<Model>, dock: Entity<TerminalDock>, cx: &mut Context<Self>) -> Self {
        // 终端的名字、有没有命令在跑，变了也要重画
        let subs = vec![cx.observe(&model, |_, _, cx| cx.notify()), cx.observe(&dock, |_, _, cx| cx.notify())];
        Self { model, dock, scroll: ScrollHandle::new(), shown: None, _subs: subs }
    }

    fn rows(&self, cx: &App) -> (Vec<Row>, Option<TabId>, bool) {
        let m = self.model.read(cx);
        let dock = self.dock.read(cx);
        let list = m.tabs.list();
        let rows = list
            .iter()
            .map(|tab| {
                let mut title = m.tab_title(tab);
                if let TabKind::Browser(n) = tab.kind
                    && let Some(view) = crate::workbench::browser_entity(tab.id, cx)
                {
                    let page = view.read(cx).page_title();
                    if !page.is_empty() {
                        title = format!("#{n} {}", page.chars().take(50).collect::<String>()).into();
                    }
                }
                // 两个文件同名（比如各个目录下的 mod.rs）时，补上一级目录名
                let hint = match &tab.kind {
                    TabKind::File(path) => {
                        let twin = list.iter().any(|other| {
                            other.id != tab.id
                                && matches!(&other.kind, TabKind::File(p) if p.file_name() == path.file_name())
                        });
                        twin.then(|| path.parent().map(kit::dir_name).unwrap_or_default().into())
                    }
                    _ => None,
                };
                let (busy, exited) = match &tab.kind {
                    TabKind::Terminal(n) => {
                        if let Some(label) = dock.label(*n, cx) {
                            title = label.into();
                        }
                        (dock.busy(*n, cx), dock.exited(*n, cx))
                    }
                    _ => (false, false),
                };
                Row {
                    id: tab.id,
                    kind: tab.kind.clone(),
                    title,
                    hint,
                    preview: tab.preview,
                    pinned: tab.pinned,
                    dirty: tab.dirty,
                    busy,
                    exited,
                }
            })
            .collect();
        (rows, m.tabs.active_id(), m.tabs.can_reopen())
    }

    fn tab(&self, row: Row, ix: usize, active: bool, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let (model, id) = (self.model.clone(), row.id);
        let group: SharedString = format!("tab-{id}").into();
        let status = if row.dirty {
            Some(kit::dot(theme.foreground.opacity(0.7)).into_any_element())
        } else if row.pinned {
            Some(Icon::new(IconName::Pin).size_3().text_color(theme.muted_foreground).into_any_element())
        } else {
            None
        };
        let has_status = status.is_some();

        // 右端 18 像素的位置：平时显示状态（没保存、固定），悬停时换成关闭按钮；
        // 前台标签没有状态时一直显示关闭按钮。
        let close = {
            let model = model.clone();
            div()
                .id(("tab-close", id))
                .size(px(18.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.))
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .hover(|style| style.bg(theme.foreground.opacity(0.1)).text_color(theme.foreground))
                .tooltip(|window, cx| {
                    gpui_kit::component::tooltip::Tooltip::new(::djg_l10n::t!("关闭（⌘W）")).build(window, cx)
                })
                // 点关闭按钮只关闭，不要同时切到这个标签
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    workbench::close_tabs(&model, vec![id], window, cx);
                })
                .child(Icon::new(IconName::X).size_3p5())
        };
        let trailing = div()
            .relative()
            .size(px(18.))
            .flex_shrink_0()
            .when_some(status, |this, status| {
                this.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .group_hover(group.clone(), |style| style.opacity(0.))
                        .child(status),
                )
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .when(!active || has_status, |this| {
                        this.opacity(0.).group_hover(group.clone(), |style| style.opacity(1.))
                    })
                    .child(close),
            );

        let primary = theme.primary;
        // 终端里有命令在跑，图标换成转圈；shell 已经退出的标成红色
        let lead = if row.busy {
            Spinner::new().xsmall().color(theme.primary).into_any_element()
        } else {
            let color = if row.exited {
                theme.danger
            } else if active {
                primary
            } else {
                theme.muted_foreground
            };
            Icon::new(kit::tab_icon(&row.kind)).size_4().text_color(color).into_any_element()
        };
        let drag = DraggedTab { id, title: row.title.clone() };
        let context = {
            let (model, dock) = (self.model.clone(), self.dock.clone());
            let (kind, pinned) = (row.kind.clone(), row.pinned);
            move |menu: PopupMenu, window: &mut Window, cx: &mut Context<PopupMenu>| {
                tab_menu(menu, &model, &dock, id, &kind, pinned, window, cx)
            }
        };

        div()
            .id(("tab", id))
            .group(group)
            .relative()
            .h_full()
            .flex_shrink_0()
            .min_w(px(96.))
            .max_w(px(200.))
            .flex()
            .items_center()
            .gap_1p5()
            .pl_3()
            .pr_1p5()
            .border_r_1()
            .border_color(theme.border)
            .cursor_pointer()
            .text_sm()
            .when(active, |this| this.bg(theme.background).text_color(theme.foreground))
            .when(!active, |this| {
                this.text_color(theme.muted_foreground)
                    .hover(|style| style.bg(theme.background.opacity(0.6)).text_color(theme.foreground))
            })
            // 前台标签顶上一道强调色
            .when(active, |this| this.child(div().absolute().top_0().left_0().right_0().h(px(2.)).bg(theme.primary)))
            .on_mouse_down(MouseButton::Left, {
                let model = model.clone();
                move |_, _, cx| model.update(cx, |m, cx| m.activate_tab(id, cx))
            })
            .on_click({
                let model = model.clone();
                move |event, _, cx| {
                    if event.standard_click() && event.click_count() >= 2 {
                        // 双击：预览标签变成正式标签
                        model.update(cx, |m, cx| m.keep_tab(id, cx));
                    }
                }
            })
            // 鼠标中键关闭（`on_click` 只收左键，其他键走 `on_aux_click`）
            .on_aux_click({
                let model = model.clone();
                move |event, window, cx| {
                    if event.is_middle_click() {
                        workbench::close_tabs(&model, vec![id], window, cx);
                    }
                }
            })
            .on_drag(drag, |dragged, _, _, cx| {
                let title = dragged.title.clone();
                cx.new(|_| TabGhost { title })
            })
            .drag_over::<DraggedTab>(move |style, _, _, _| style.border_l_2().border_color(primary))
            .on_drop({
                let model = model.clone();
                move |dragged: &DraggedTab, _, cx| {
                    let from = dragged.id;
                    model.update(cx, |m, cx| m.move_tab(from, ix, cx));
                }
            })
            .child(div().flex_shrink_0().child(lead))
            .child(div().min_w_0().flex_1().truncate().when(row.preview, |this| this.italic()).child(row.title.clone()))
            .when_some(row.hint, |this, hint| this.child(div().flex_shrink_0().text_xs().opacity(0.6).child(hint)))
            .child(trailing)
            .context_menu(context)
            .into_any_element()
    }
}

#[allow(clippy::too_many_arguments)]
fn tab_menu(
    menu: PopupMenu,
    model: &Entity<Model>,
    dock: &Entity<TerminalDock>,
    id: TabId,
    kind: &TabKind,
    pinned: bool,
    _: &mut Window,
    cx: &mut App,
) -> PopupMenu {
    let (others, right, closable) = {
        let m = model.read(cx);
        (m.tabs.others(id), m.tabs.right_of(id), m.tabs.closable())
    };
    let can_reopen = model.read(cx).tabs.can_reopen();
    let close = |label: &'static str, ids: Vec<TabId>| {
        let model = model.clone();
        let empty = ids.is_empty();
        PopupMenuItem::new(label).disabled(empty).on_click(move |_, window, cx| {
            workbench::close_tabs(&model, ids.clone(), window, cx);
        })
    };
    let mut menu = menu
        .min_w(px(200.))
        .item(close(::djg_l10n::t!("关闭"), vec![id]))
        .item(close(::djg_l10n::t!("关闭其他"), others))
        .item(close(::djg_l10n::t!("关闭右侧"), right))
        .item(close(::djg_l10n::t!("全部关闭"), closable))
        .item(PopupMenuItem::new(::djg_l10n::t!("重新打开已关闭的标签")).disabled(!can_reopen).on_click({
            let model = model.clone();
            move |_, _, cx| model.update(cx, |m, cx| m.reopen_tab(cx))
        }))
        .item(PopupMenuItem::separator());

    let toggle = {
        let model = model.clone();
        let (label, icon) = if pinned {
            (::djg_l10n::t!("取消固定"), IconName::PinOff)
        } else {
            (::djg_l10n::t!("固定"), IconName::Pin)
        };
        PopupMenuItem::new(label)
            .icon(icon)
            .on_click(move |_, _, cx| model.update(cx, |m, cx| m.pin_tab(id, !pinned, cx)))
    };
    menu = menu.item(toggle);

    match kind {
        TabKind::File(path) => {
            let (p1, p2, p3) = (path.clone(), path.clone(), path.clone());
            let root = model.read(cx).workspace.clone();
            menu = menu
                .item(PopupMenuItem::separator())
                .item(PopupMenuItem::new(::djg_l10n::t!("复制路径")).icon(IconName::Copy).on_click(
                    move |_, window, cx| {
                        kit::copy(window, cx, &p1.display().to_string(), ::djg_l10n::t!("路径"));
                    },
                ))
                .item(PopupMenuItem::new(::djg_l10n::t!("复制相对路径")).icon(IconName::Copy).on_click(
                    move |_, window, cx| {
                        let rel = p2.strip_prefix(&root).unwrap_or(&p2).display().to_string();
                        kit::copy(window, cx, &rel, ::djg_l10n::t!("相对路径"));
                    },
                ))
                .item(
                    PopupMenuItem::new(kit::reveal_label())
                        .icon(IconName::FolderOpen)
                        .on_click(move |_, _, cx| cx.reveal_path(&p3)),
                );
        }
        TabKind::Terminal(number) => {
            if let Some(cwd) = dock.read(cx).cwd(*number, cx) {
                let (model, reveal, dir) = (model.clone(), cwd.clone(), cwd);
                menu = menu
                    .item(PopupMenuItem::separator())
                    .item(PopupMenuItem::new(::djg_l10n::t!("在这个目录新建终端")).icon(IconName::Plus).on_click(
                        move |_, _, cx| {
                            let dir = dir.clone();
                            model.update(cx, |m, cx| m.open_terminal_at(dir, cx));
                        },
                    ))
                    .item(
                        PopupMenuItem::new(kit::reveal_label())
                            .icon(IconName::FolderOpen)
                            .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                    );
            }
        }
        _ => {}
    }
    menu
}

impl Render for TabStrip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (rows, active, can_reopen) = self.rows(cx);
        let count = rows.len();
        if self.shown != active {
            self.shown = active;
            if let Some(ix) = rows.iter().position(|r| Some(r.id) == active) {
                self.scroll.scroll_to_item(ix);
            }
        }
        let model = self.model.clone();
        let primary = theme.primary;

        let tabs = rows.into_iter().enumerate().map(|(ix, row)| {
            let on = Some(row.id) == active;
            self.tab(row, ix, on, cx)
        });

        // 最后一个标签右边的空白：拖到这里放到最后
        let filler = div()
            .id("tab-filler")
            .flex_1()
            .min_w(px(8.))
            .h_full()
            .drag_over::<DraggedTab>(move |style, _, _, _| style.border_l_2().border_color(primary))
            .on_drop({
                let model = model.clone();
                move |dragged: &DraggedTab, _, cx| {
                    let from = dragged.id;
                    model.update(cx, |m, cx| m.move_tab(from, count.saturating_sub(1), cx));
                }
            });

        // 「+」：打开新标签（办公模式只展示文档/浏览器/旁白等轻量入口）
        let new_tab = {
            let model = model.clone();
            Button::new("tab-new").ghost().small().icon(IconName::Plus).tooltip(::djg_l10n::t!("新标签")).dropdown_menu(
                move |menu, _, cx| {
                    let is_work = model.read(cx).is_work_mode();
                    let mut menu = menu.min_w(px(200.));
                    for &entry in Entry::for_mode(is_work) {
                        let model = model.clone();
                        menu = menu.item(
                            PopupMenuItem::new(entry.label_for_mode(is_work))
                                .icon(entry.icon())
                                .on_click(move |_, _, cx| entry.run(&model, cx)),
                        );
                    }
                    menu
                },
            )
        };

        let all = {
            let model = model.clone();
            Button::new("tab-list")
                .ghost()
                .small()
                .icon(IconName::ChevronDown)
                .tooltip(::djg_l10n::t!("所有标签"))
                .disabled(count == 0)
                .dropdown_menu(move |menu, _, cx| {
                    let m = model.read(cx);
                    let mut menu = menu.min_w(px(240.)).max_h(px(420.));
                    for tab in m.tabs.list() {
                        let (model, id) = (model.clone(), tab.id);
                        menu = menu.item(
                            PopupMenuItem::new(m.tab_title(tab))
                                .icon(kit::tab_icon(&tab.kind))
                                .checked(Some(tab.id) == m.tabs.active_id())
                                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.activate_tab(id, cx))),
                        );
                    }
                    let (closable, model) = (m.tabs.closable(), model.clone());
                    menu.item(PopupMenuItem::separator())
                        .item(PopupMenuItem::new(::djg_l10n::t!("全部关闭")).disabled(closable.is_empty()).on_click({
                            let model = model.clone();
                            move |_, window, cx| workbench::close_tabs(&model, closable.clone(), window, cx)
                        }))
                        .item(
                            PopupMenuItem::new(::djg_l10n::t!("重新打开已关闭的标签"))
                                .disabled(!can_reopen)
                                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.reopen_tab(cx))),
                        )
                })
        };

        h_flex()
            .h(px(HEIGHT))
            .w_full()
            .flex_shrink_0()
            .items_stretch()
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .id("tabs")
                    .h_full()
                    .min_w_0()
                    .items_stretch()
                    .overflow_x_scroll()
                    .track_scroll(&self.scroll)
                    .children(tabs),
            )
            .child(filler)
            .child(h_flex().flex_shrink_0().px_2().gap_0p5().items_center().child(new_tab).child(all))
    }
}
