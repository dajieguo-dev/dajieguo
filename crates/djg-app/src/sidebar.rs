//! 左侧栏：顶部轻量入口（新对话、定时任务）、可排序的项目目录与单行会话列表、已归档。

use std::path::{Path, PathBuf};
use std::time::Duration;

use djg_core::SessionMeta;
use djg_plugins::workbench::WorktreeState;
use djg_plugins::workbench::workspace::WorkspaceEntry;
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;

use crate::batch_sessions::{self, BatchSelection};
use crate::kit::{self, note};
use crate::model::{Model, SidebarSort};
use crate::prelude::*;
use crate::settings::SettingsTab;
use crate::theme::Tone;

/// 拖拽项目时的载荷。
#[derive(Clone)]
struct DraggedProject {
    workspace: PathBuf,
    pinned: bool,
    label: SharedString,
    index: usize,
}

/// 拖拽会话时的载荷。
#[derive(Clone)]
struct DraggedSession {
    id: String,
    workspace: PathBuf,
    pinned: bool,
    title: SharedString,
    index: usize,
}

/// 拖拽时跟随鼠标的轻量胶囊提示。
struct DragGhost {
    icon: IconName,
    title: SharedString,
}

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .gap_1p5()
            .items_center()
            .max_w(px(220.))
            .px_2p5()
            .py_1()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .shadow_md()
            .text_xs()
            .text_color(theme.foreground)
            .child(Icon::new(self.icon).size_3p5().flex_shrink_0().text_color(theme.muted_foreground))
            .child(div().truncate().child(self.title.clone()))
    }
}

/// 项目、独立工作区和会话共用一个滚动区域。只保存行号，控件在滚进可见范围时创建。
#[derive(Debug, PartialEq, Eq)]
enum SidebarRow {
    WorkspacesHeader,
    Workspace(usize),
    WorkspaceEmpty,
    WorkspaceSession { group: usize, index: usize },
    ProjectsHeader,
    Project(usize),
    ProjectEmpty,
    Session { group: usize, index: usize },
    EmptyHint,
    Archive,
    Archived(usize),
}

pub struct Sidebar {
    scroll: UniformListScrollHandle,
    workspace_groups: Vec<(WorkspaceEntry, Vec<usize>)>,
    groups: Vec<(PathBuf, Vec<usize>)>,
    archived: Vec<usize>,
    rows: Vec<SidebarRow>,
    model: Entity<Model>,
    workspaces_open: bool,
    projects_open: bool,
    batch_active: bool,
    batch_selection: BatchSelection,
    _observe: Subscription,
}

impl Sidebar {
    pub fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        // 每分钟刷新一次，让右侧的相对完成时间保持最新
        cx.spawn_in(window, async move |view, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(60)).await;
                if view.update_in(cx, |_, _, cx| cx.notify()).is_err() {
                    break;
                }
            }
        })
        .detach();
        Self {
            model,
            workspaces_open: true,
            projects_open: true,
            batch_active: false,
            batch_selection: BatchSelection::default(),
            _observe: observe,
            scroll: UniformListScrollHandle::new(),
            workspace_groups: Vec::new(),
            groups: Vec::new(),
            archived: Vec::new(),
            rows: Vec::new(),
        }
    }

    fn session_row(
        &self,
        view: &Entity<Sidebar>,
        meta: &SessionMeta,
        index: usize,
        selected: bool,
        cx: &App,
    ) -> AnyElement {
        let theme = cx.theme();
        let batch_active = self.batch_active;
        let batch_checked = self.batch_selection.contains(&meta.id);
        let m = self.model.read(cx);
        let archived = meta.is_archived();
        let waiting = m.waiting_user(&meta.id);
        let sleeping = m.status(&meta.id) == djg_core::AgentStatus::Sleeping;
        let busy = m.is_busy(&meta.id);
        let model = self.model.clone();
        let id = meta.id.clone();
        let group: SharedString = format!("row-{id}").into();
        let scheduled = meta.is_scheduled();

        let status: AnyElement = if waiting {
            kit::tone_dot(Tone::Warn, cx).into_any_element()
        } else if sleeping {
            Icon::new(IconName::Timer).size_3().text_color(theme.primary).into_any_element()
        } else if busy {
            Spinner::new().xsmall().color(theme.primary).into_any_element()
        } else if meta.unread {
            kit::dot(theme.primary).into_any_element()
        } else if meta.pinned && !archived {
            Icon::new(IconName::Pin).size_3().text_color(theme.muted_foreground).into_any_element()
        } else if scheduled {
            // 定时任务到点开出来的会话：没在忙的时候，状态位上是一个小钟
            Icon::new(IconName::Clock).size_3().text_color(theme.muted_foreground).into_any_element()
        } else {
            div().into_any_element()
        };
        let status_tip = if waiting {
            Some(::djg_l10n::t!("等你确认"))
        } else if sleeping {
            Some(::djg_l10n::t!("正在等待倒计时"))
        } else if busy {
            Some(::djg_l10n::t!("正在工作"))
        } else if meta.unread {
            Some(::djg_l10n::t!("未读"))
        } else if meta.pinned && !archived {
            Some(::djg_l10n::t!("已置顶"))
        } else if scheduled {
            Some(::djg_l10n::t!("定时任务自动运行的会话"))
        } else {
            None
        };

        let completed_at = meta.last_completed_at.unwrap_or(meta.updated_at);
        let time_text = if busy { String::new() } else { kit::short_rel_time(completed_at) };

        // 归档/取消归档：悬停时右侧出现的快捷按钮，光标为小手
        let quick = {
            let (model, id) = (self.model.clone(), meta.id.clone());
            let (name, icon, tip) = if archived {
                ("restore", IconName::ArchiveRestore, ::djg_l10n::t!("取消归档"))
            } else {
                ("archive", IconName::Archive, ::djg_l10n::t!("归档"))
            };
            Button::new(SharedString::from(format!("{name}-{id}")))
                .ghost()
                .xsmall()
                .icon(icon)
                .cursor_pointer()
                .tooltip(tip)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    let id = id.clone();
                    let result = model.update(cx, |m, cx| {
                        if archived { m.unarchive_session(&id, cx) } else { m.archive_session(&id, cx) }
                    });
                    if let Err(e) = result {
                        kit::fail(window, cx, e);
                    }
                })
        };

        // 独立工作目录里的会话归在创建它的项目下；它自己的目录只用来打开、复制（办公模式隐藏分支标记）
        let home = m.group_of(meta);
        let worktree_badge = (!m.is_work_mode()).then(|| m.worktree_of(&meta.id)).flatten().map(|record| {
            let tip = match record.state {
                WorktreeState::Active => ::djg_l10n::t!("独立工作目录 · 分支 {branch}"; branch: record.branch.as_str()),
                WorktreeState::Merged => {
                    ::djg_l10n::t!("独立工作目录 · 分支 {branch}（已合入）"; branch: record.branch.as_str())
                }
                WorktreeState::Removed => {
                    ::djg_l10n::t!("独立工作目录已清理 · 分支 {branch} 还在"; branch: record.branch.as_str())
                }
            };
            div()
                .id(SharedString::from(format!("worktree-{}", meta.id)))
                .flex_shrink_0()
                .child(Icon::new(IconName::GitBranch).size_3().text_color(theme.muted_foreground))
                .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
        });

        let menu_info = MenuSession {
            id: meta.id.clone(),
            title: meta.title.clone(),
            workspace: meta.workspace.clone(),
            home: home.clone(),
            archived,
            pinned: meta.pinned,
            unread: meta.unread,
        };
        let menu = {
            let (model, info) = (self.model.clone(), menu_info.clone());
            Button::new(SharedString::from(format!("menu-{}", meta.id)))
                .ghost()
                .xsmall()
                .icon(IconName::Ellipsis)
                .cursor_pointer()
                .tooltip(::djg_l10n::t!("更多"))
                .dropdown_menu(move |menu, window, cx| build_session_menu(menu, &model, &info, window, cx))
        };

        // 计算完全不透明的实色行背景，防止悬停操作栏透出下方的文字和时间
        let base = Hsla { a: 1.0, ..theme.sidebar };
        let blended = if selected { base.blend(theme.sidebar_accent) } else { base.blend(theme.muted.opacity(0.7)) };
        let solid_bg = Hsla { a: 1.0, ..blended };

        let actions = h_flex()
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .items_center()
            .opacity(0.)
            .group_hover(group.clone(), |style| style.opacity(1.))
            .child(div().w(px(28.)).h_full().bg(linear_gradient(
                90.,
                linear_color_stop(solid_bg.opacity(0.), 0.),
                linear_color_stop(solid_bg, 1.0),
            )))
            .child(
                h_flex()
                    .h_full()
                    .pr_2()
                    .gap_0p5()
                    .items_center()
                    .rounded_r(px(8.))
                    .bg(solid_bg)
                    .child(quick)
                    .child(menu),
            );

        let primary = theme.primary;
        let row_ws = home.clone();
        let row_id = meta.id.clone();
        let row_pinned = meta.pinned;
        let view_for_click = view.clone();

        let mut row = h_flex()
            .id(SharedString::from(format!("session-{}", meta.id)))
            .group(group)
            .relative()
            .w_full()
            .h(px(30.))
            .gap_2()
            .px_2()
            .items_center()
            .rounded(px(8.))
            .cursor_pointer()
            .when(selected && !batch_active, |this| {
                this.bg(theme.sidebar_accent).text_color(theme.sidebar_accent_foreground)
            })
            .when(batch_checked, |this| this.bg(theme.muted.opacity(0.85)))
            .when(!selected && !batch_checked, |this| this.hover(|style| style.bg(theme.muted.opacity(0.7))))
            .on_click(move |_, _, cx| {
                if batch_active {
                    let id = id.clone();
                    view_for_click.update(cx, |this, cx| {
                        this.batch_selection.toggle(&id);
                        cx.notify();
                    });
                } else {
                    let id = id.clone();
                    model.update(cx, |m, cx| m.select(Some(id), cx))
                }
            })
            .when(batch_active, |r| {
                r.child(
                    div().w(px(16.)).flex_shrink_0().flex().justify_center().child(
                        Icon::new(if batch_checked { IconName::CircleCheck } else { IconName::Circle })
                            .size_4()
                            .text_color(if batch_checked { theme.primary } else { theme.muted_foreground }),
                    ),
                )
            })
            .child(
                div()
                    .id(SharedString::from(format!("status-{}", meta.id)))
                    .w(px(16.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .when_some(status_tip, |this, tip| {
                        this.tooltip(move |window, cx| {
                            gpui_kit::component::tooltip::Tooltip::new(tip).build(window, cx)
                        })
                    })
                    .child(status),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .when(meta.unread && !archived, |this| this.font_semibold())
                    .when(!meta.unread || archived, |this| {
                        this.when(selected, |this| this.font_medium()).when(!selected, |this| this.font_normal())
                    })
                    .when(archived && !selected, |this| this.text_color(theme.muted_foreground))
                    .child(meta.title.clone()),
            )
            .children(worktree_badge)
            .when(!time_text.is_empty() && !batch_active, |this| {
                this.child(div().flex_shrink_0().text_xs().text_color(theme.muted_foreground).child(time_text))
            })
            .when(!batch_active, |this| this.child(actions));

        if !archived && !batch_active {
            let drag = DraggedSession {
                id: meta.id.clone(),
                workspace: home,
                pinned: meta.pinned,
                title: meta.title.clone().into(),
                index,
            };
            let drop_model = self.model.clone();
            let drop_ws = row_ws.clone();
            let drop_id = row_id.clone();
            row = row
                .on_drag(drag, |dragged, _, _, cx| {
                    let title = dragged.title.clone();
                    cx.new(|_| DragGhost { icon: IconName::MessageSquare, title })
                })
                .drag_over::<DraggedSession>(move |style, dragged, _, _| {
                    if dragged.workspace == row_ws && dragged.pinned == row_pinned && dragged.id != row_id {
                        if dragged.index > index {
                            style.border_t_2().border_color(primary)
                        } else {
                            style.border_b_2().border_color(primary)
                        }
                    } else {
                        style
                    }
                })
                .on_drop(move |dragged: &DraggedSession, _, cx| {
                    if dragged.workspace == drop_ws && dragged.pinned == row_pinned && dragged.id != drop_id {
                        drop_model.update(cx, |m, cx| m.reorder_session(&drop_ws, &dragged.id, &drop_id, cx));
                    }
                });
        }

        if batch_active {
            return row.into_any_element();
        }
        let (ctx_model, info) = (self.model.clone(), menu_info);
        row.context_menu(move |menu, window, cx| build_session_menu(menu, &ctx_model, &info, window, cx))
            .into_any_element()
    }

    /// 可以点开/收起的小节标题行（项目名、「已归档」与 Git 面板共用）；点击和右侧的内容由调用方接上。
    pub(crate) fn fold_header(
        id: ElementId,
        icon: IconName,
        label: SharedString,
        collapsed: bool,
        cx: &App,
    ) -> Stateful<Div> {
        let theme = cx.theme();
        h_flex()
            .id(id)
            .w_full()
            .h(px(30.))
            .gap_1p5()
            .px_2()
            .items_center()
            .rounded(px(8.))
            .text_xs()
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(|style| style.bg(theme.muted.opacity(0.5)))
            .child(
                Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown })
                    .size_3()
                    .flex_shrink_0(),
            )
            .child(Icon::new(icon).size_3p5().flex_shrink_0())
            .child(div().flex_1().min_w_0().truncate().font_medium().child(label))
    }

    /// 收起时看不到里面的会话，所以在标题行上提示：有没有在等你、有没有在工作、一共几个。
    fn fold_summary(count: usize, waiting: bool, busy: bool, cx: &App) -> AnyElement {
        let theme = cx.theme();
        h_flex()
            .flex_shrink_0()
            .gap_1p5()
            .items_center()
            .when(waiting, |this| this.child(kit::tone_dot(Tone::Warn, cx)))
            .when(busy && !waiting, |this| this.child(Spinner::new().xsmall().color(theme.primary)))
            .child(note(count.to_string(), cx))
            .into_any_element()
    }

    fn nav_section(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let model = self.model.clone();
        let is_work = model.read(cx).is_work_mode();
        let active_schedules = model.read(cx).core.schedules.enabled_count();
        let unread_notes = model.read(cx).unread_notes;
        let notes_model = model.clone();

        v_flex()
            .gap_0p5()
            .px_2()
            .pb_2()
            .child(
                h_flex()
                    .id("nav-task-center")
                    .w_full()
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_sm()
                    .when(model.read(cx).task_center_open, |row| row.bg(theme.muted))
                    .hover(|style| style.bg(theme.muted.opacity(0.7)))
                    .on_click({
                        let model = model.clone();
                        move |_, _, cx| model.update(cx, |m, cx| m.toggle_task_center(cx))
                    })
                    .child(Icon::new(IconName::FolderOpen).size_4().flex_shrink_0().text_color(theme.primary))
                    .child(div().flex_1().min_w_0().truncate().child(if is_work {
                        ::djg_l10n::t!("任务")
                    } else {
                        ::djg_l10n::t!("我的工作台")
                    })),
            )
            .child(
                h_flex()
                    .id("nav-new-chat")
                    .w_full()
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_sm()
                    .hover(|style| style.bg(theme.muted.opacity(0.7)))
                    .on_click({
                        let model = model.clone();
                        move |_, _, cx| model.update(cx, |m, cx| m.new_chat(cx))
                    })
                    .child(Icon::new(IconName::SquarePen).size_4().flex_shrink_0().text_color(theme.primary))
                    .child(div().flex_1().min_w_0().truncate().font_medium().child(::djg_l10n::t!("新对话")))
                    .child(div().text_xs().text_color(theme.muted_foreground).child(djg_l10n::shortcut("⌘N"))),
            )
            .child(
                h_flex()
                    .id("nav-schedules")
                    .w_full()
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_sm()
                    .hover(|style| style.bg(theme.muted.opacity(0.7)))
                    .on_click(move |_, _, cx| model.update(cx, |m, cx| m.show_settings_tab(SettingsTab::Schedules, cx)))
                    .child(Icon::new(IconName::Clock).size_4().flex_shrink_0().text_color(theme.muted_foreground))
                    .child(div().flex_1().min_w_0().truncate().child(::djg_l10n::t!("定时任务")))
                    .when(active_schedules > 0, |this| {
                        this.child(
                            div().text_xs().text_color(theme.muted_foreground).child(active_schedules.to_string()),
                        )
                    }),
            )
            .child(
                h_flex()
                    .id("nav-notices")
                    .w_full()
                    .h(px(30.))
                    .px_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.))
                    .cursor_pointer()
                    .text_sm()
                    .hover(|style| style.bg(theme.muted.opacity(0.7)))
                    .on_click(move |_, window, cx| crate::notice_center::open(notes_model.clone(), window, cx))
                    .child(Icon::new(IconName::Bell).size_4().flex_shrink_0().text_color(theme.muted_foreground))
                    .child(div().flex_1().min_w_0().truncate().child(::djg_l10n::t!("通知")))
                    // 有没看的提醒：一个小红点式的数字，比灰色计数更醒目
                    .when(unread_notes > 0, |this| {
                        this.child(
                            div()
                                .flex_shrink_0()
                                .px_1p5()
                                .rounded_full()
                                .text_xs()
                                .bg(theme.primary)
                                .text_color(theme.primary_foreground)
                                .child(if unread_notes > 99 { "99+".to_owned() } else { unread_notes.to_string() }),
                        )
                    }),
            )
            .into_any_element()
    }

    fn workspaces_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let model = self.model.clone();
        let enabled_count = model.read(cx).workspace_entries().iter().filter(|entry| entry.enabled).count();
        let switcher = {
            let model = model.clone();
            Button::new("sidebar-workspaces")
                .ghost()
                .xsmall()
                .icon(IconName::Layers)
                .cursor_pointer()
                .tooltip(::djg_l10n::t!("切换工作区"))
                .dropdown_menu(move |menu, _, cx| {
                    let state = model.read(cx);
                    let rows =
                        state.workspace_entries().iter().filter(|entry| entry.enabled).cloned().collect::<Vec<_>>();
                    let current = state.workspace.clone();
                    let mut menu = menu.min_w(px(230.));
                    if rows.is_empty() {
                        menu = menu.item(
                            PopupMenuItem::new(::djg_l10n::t!("新建工作区")).icon(IconName::Plus).on_click({
                                let model = model.clone();
                                move |_, window, cx| crate::workspace_dialog::create(model.clone(), window, cx)
                            }),
                        );
                    } else {
                        for entry in rows {
                            let model = model.clone();
                            let label = if entry.folders.is_empty() {
                                entry.name.clone()
                            } else {
                                format!("{} ({})", entry.name, entry.folders.len())
                            };
                            menu = menu.item(PopupMenuItem::new(label).checked(current == entry.path).on_click(
                                move |_, window, cx| {
                                    crate::workspace_dialog::activate(&model, &entry.id, window, cx);
                                },
                            ));
                        }
                        menu = menu.item(PopupMenuItem::separator()).item(
                            PopupMenuItem::new(::djg_l10n::t!("新建工作区")).icon(IconName::Plus).on_click({
                                let model = model.clone();
                                move |_, window, cx| crate::workspace_dialog::create(model.clone(), window, cx)
                            }),
                        );
                    }
                    let model = model.clone();
                    menu.item(
                        PopupMenuItem::new(::djg_l10n::t!("管理工作区")).icon(IconName::SlidersHorizontal).on_click(
                            move |_, window, cx| {
                                model.update(cx, |m, cx| m.reload_workspaces(cx));
                                crate::workspace_dialog::manage(model.clone(), window, cx);
                            },
                        ),
                    )
                })
        };
        let manage_btn = {
            let model = model.clone();
            Button::new("sidebar-manage-workspaces")
                .xsmall()
                .ghost()
                .icon(IconName::SlidersHorizontal)
                .cursor_pointer()
                .tooltip(::djg_l10n::t!("管理工作区"))
                .on_click(move |_, window, cx| {
                    model.update(cx, |m, cx| m.reload_workspaces(cx));
                    crate::workspace_dialog::manage(model.clone(), window, cx);
                })
        };
        let add_btn = Button::new("sidebar-new-workspace")
            .xsmall()
            .ghost()
            .icon(IconName::Plus)
            .cursor_pointer()
            .tooltip(::djg_l10n::t!("新建工作区"))
            .on_click(move |_, window, cx| crate::workspace_dialog::create(model.clone(), window, cx));

        h_flex()
            .w_full()
            .h(px(30.))
            .px_2()
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .id("workspaces-section-toggle")
                    .gap_1()
                    .items_center()
                    .cursor_pointer()
                    .text_xs()
                    .font_medium()
                    .text_color(theme.muted_foreground)
                    .hover(|style| style.text_color(theme.foreground))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.workspaces_open = !this.workspaces_open;
                        cx.notify();
                    }))
                    .child(::djg_l10n::t!("工作区"))
                    .when(enabled_count > 0, |this| this.child(note(enabled_count.to_string(), cx)))
                    .child(
                        Icon::new(if self.workspaces_open { IconName::ChevronDown } else { IconName::ChevronRight })
                            .size_3(),
                    ),
            )
            .child(h_flex().gap_0p5().items_center().child(switcher).child(manage_btn).child(add_btn))
            .into_any_element()
    }

    fn workspace_empty_row(&self, cx: &App) -> AnyElement {
        let model = self.model.clone();
        let theme = cx.theme();
        h_flex()
            .id("workspace-empty-create")
            .w_full()
            .h(px(30.))
            .px_2()
            .gap_2()
            .items_center()
            .rounded(px(8.))
            .cursor_pointer()
            .text_xs()
            .text_color(theme.muted_foreground)
            .hover(|style| style.bg(theme.muted.opacity(0.6)).text_color(theme.foreground))
            .on_click(move |_, window, cx| crate::workspace_dialog::create(model.clone(), window, cx))
            .child(
                div()
                    .w(px(16.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .child(Icon::new(IconName::Plus).size_3p5().flex_shrink_0()),
            )
            .child(div().flex_1().min_w_0().truncate().child(::djg_l10n::t!("新建独立工作区")))
            .into_any_element()
    }

    fn project_empty_row(&self, cx: &App) -> AnyElement {
        let model = self.model.clone();
        let is_work = model.read(cx).is_work_mode();
        let theme = cx.theme();
        h_flex()
            .id("project-empty-create")
            .w_full()
            .h(px(30.))
            .px_2()
            .gap_2()
            .items_center()
            .rounded(px(8.))
            .cursor_pointer()
            .text_xs()
            .text_color(theme.muted_foreground)
            .hover(|style| style.bg(theme.muted.opacity(0.6)).text_color(theme.foreground))
            .on_click(move |_, _, cx| pick_project_folder(model.clone(), cx))
            .child(
                div()
                    .w(px(16.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .child(Icon::new(IconName::Plus).size_3p5().flex_shrink_0()),
            )
            .child(div().flex_1().min_w_0().truncate().child(if is_work {
                ::djg_l10n::t!("添加文件夹")
            } else {
                ::djg_l10n::t!("新建项目")
            }))
            .into_any_element()
    }

    fn workspace_header(&self, wi: usize, cx: &App) -> AnyElement {
        let model = self.model.clone();
        let (entry, list) = &self.workspace_groups[wi];
        let theme = cx.theme();
        let m = model.read(cx);
        let active = m.workspace == entry.path;
        let collapsed = m.is_project_collapsed(&entry.path);
        let waiting = list.iter().any(|&i| m.waiting_user(&m.sessions()[i].id));
        let busy = list.iter().any(|&i| m.is_busy(&m.sessions()[i].id));
        let archived = !entry.enabled;
        let folder_count = entry.folders.len();
        let tip = m.workspace_summary(&entry.path).unwrap_or_else(|| entry.name.clone());
        let badge = if archived {
            ::djg_l10n::t!("已归档").to_string()
        } else if folder_count == 0 {
            ::djg_l10n::t!("空").to_string()
        } else {
            ::djg_l10n::t!("{} 目录", folder_count)
        };
        let ws_id = entry.id.clone();
        let ws_path = entry.path.clone();
        let ws_name = entry.name.clone();
        let ws_folders = entry.folders.clone();
        let new_chat = {
            let (model, path) = (model.clone(), entry.path.clone());
            Button::new(("ws-new", wi))
                .ghost()
                .xsmall()
                .icon(IconName::Plus)
                .cursor_pointer()
                .tooltip(::djg_l10n::t!("在此工作区新建对话"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let path = path.clone();
                    model.update(cx, |m, cx| m.set_workspace(path, cx));
                })
        };
        let on_click = {
            let (model, id, path) = (model.clone(), entry.id.clone(), entry.path.clone());
            move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                if active {
                    model.update(cx, |m, cx| m.toggle_project(&path, cx));
                } else if !archived {
                    if crate::workspace_dialog::activate(&model, &id, window, cx)
                        && model.read(cx).is_project_collapsed(&path)
                    {
                        model.update(cx, |m, cx| m.toggle_project(&path, cx));
                    }
                } else {
                    model.update(cx, |m, cx| m.toggle_project(&path, cx));
                }
            }
        };
        h_flex()
            .id(("ws-group", wi))
            .w_full()
            .h(px(30.))
            .px_2()
            .gap_1p5()
            .items_center()
            .rounded(px(8.))
            .cursor_pointer()
            .when(active, |row| row.bg(theme.sidebar_accent.opacity(0.65)))
            .hover(|style| style.bg(theme.muted.opacity(0.6)))
            .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx))
            .on_click(on_click)
            .child(
                Icon::new(if collapsed { IconName::ChevronRight } else { IconName::ChevronDown })
                    .size_3()
                    .flex_shrink_0()
                    .text_color(theme.muted_foreground),
            )
            .child(Icon::new(IconName::Layers).size_3p5().flex_shrink_0().text_color(if active {
                theme.primary
            } else {
                theme.muted_foreground
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .font_medium()
                    .text_color(if active { theme.foreground } else { theme.sidebar_foreground })
                    .child(entry.name.clone()),
            )
            .when(collapsed && !list.is_empty(), |this| this.child(Self::fold_summary(list.len(), waiting, busy, cx)))
            .when(!collapsed || list.is_empty(), |this| {
                this.child(
                    div()
                        .flex_shrink_0()
                        .px_1()
                        .rounded(px(4.))
                        .bg(theme.muted.opacity(0.8))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(badge),
                )
            })
            .when(!archived, |header| header.child(new_chat))
            .context_menu(move |menu, window, cx| {
                let (m_new, m_edit, m_notes, m_mem, m_ctx, m_set, m_exp, m_arch, m_del) = (
                    model.clone(),
                    model.clone(),
                    model.clone(),
                    model.clone(),
                    model.clone(),
                    model.clone(),
                    model.clone(),
                    model.clone(),
                    model.clone(),
                );
                let p_new = ws_path.clone();
                let id_edit = ws_id.clone();
                let id_notes = ws_id.clone();
                let p_mem = ws_path.clone();
                let p_ctx = ws_path.clone();
                let p_set = ws_path.clone();
                let p_exp = ws_path.clone();
                let id_arch = ws_id.clone();
                let id_del = ws_id.clone();
                let name_del = ws_name.clone();
                let term_folders = ws_folders.clone();
                let reveal_folders = ws_folders.clone();
                let m_term = model.clone();
                let mut menu = menu
                    .min_w(px(210.))
                    .when(!archived, |menu| {
                        menu.item(
                            PopupMenuItem::new(::djg_l10n::t!("在此工作区新建对话"))
                                .icon(IconName::SquarePen)
                                .on_click(move |_, _, cx| m_new.update(cx, |m, cx| m.set_workspace(p_new.clone(), cx))),
                        )
                    })
                    .item(PopupMenuItem::new(::djg_l10n::t!("工作区设置…")).icon(IconName::Layers).on_click(
                        move |_, window, cx| crate::workspace_dialog::open_by_id(m_edit.clone(), &id_edit, window, cx),
                    ))
                    .item(PopupMenuItem::new(::djg_l10n::t!("编辑 workspace.md…")).icon(IconName::FileText).on_click(
                        move |_, window, cx| {
                            crate::workspace_dialog::open_notes(m_notes.clone(), id_notes.clone(), window, cx)
                        },
                    ))
                    .item(PopupMenuItem::separator())
                    .item(PopupMenuItem::new(::djg_l10n::t!("项目记忆…")).icon(IconName::Bookmark).on_click(
                        move |_, window, cx| crate::memory_manager::open(m_mem.clone(), p_mem.clone(), window, cx),
                    ))
                    .item(PopupMenuItem::new(::djg_l10n::t!("项目上下文…")).icon(IconName::Layers).on_click(
                        move |_, window, cx| {
                            crate::context_manager::open(m_ctx.clone(), p_ctx.clone(), None, window, cx)
                        },
                    ))
                    .item(PopupMenuItem::new(::djg_l10n::t!("项目设置…")).icon(IconName::SlidersHorizontal).on_click(
                        move |_, window, cx| crate::project_settings::open(m_set.clone(), p_set.clone(), window, cx),
                    ));
                if !term_folders.is_empty() {
                    menu = menu
                        .submenu_with_icon(
                            Some(Icon::new(IconName::SquareTerminal)),
                            ::djg_l10n::t!("在关联目录打开终端"),
                            window,
                            cx,
                            move |mut sub, _, _| {
                                for folder in &term_folders {
                                    let m = m_term.clone();
                                    let dir = folder.clone();
                                    sub = sub.item(
                                        PopupMenuItem::new(kit::dir_name(folder)).icon(IconName::Folder).on_click(
                                            move |_, _, cx| m.update(cx, |m, cx| m.open_terminal_at(dir.clone(), cx)),
                                        ),
                                    );
                                }
                                sub
                            },
                        )
                        .submenu_with_icon(
                            Some(Icon::new(IconName::FolderOpen)),
                            kit::reveal_label(),
                            window,
                            cx,
                            move |mut sub, _, _| {
                                for folder in &reveal_folders {
                                    let dir = folder.clone();
                                    sub = sub.item(
                                        PopupMenuItem::new(kit::dir_name(folder))
                                            .icon(IconName::Folder)
                                            .on_click(move |_, _, cx| cx.reveal_path(&dir)),
                                    );
                                }
                                sub
                            },
                        );
                }
                menu.item(PopupMenuItem::new(::djg_l10n::t!("导出此工作区的对话…")).icon(IconName::FileText).on_click(
                    move |_, window, cx| {
                        crate::export_dialog::open(
                            m_exp.clone(),
                            crate::export_dialog::Start::Project(p_exp.clone()),
                            window,
                            cx,
                        )
                    },
                ))
                .item(PopupMenuItem::separator())
                .item(
                    PopupMenuItem::new(if archived {
                        ::djg_l10n::t!("恢复工作区")
                    } else {
                        ::djg_l10n::t!("归档工作区")
                    })
                    .icon(if archived { IconName::ArchiveRestore } else { IconName::Archive })
                    .on_click(move |_, window, cx| {
                        let wb = m_arch.read(cx).core.workbench.clone();
                        let res = wb.workspace_by_id(&id_arch).and_then(|mut ws| {
                            ws.enabled = archived;
                            wb.save_workspace(&ws, None)?;
                            Ok(ws.primary)
                        });
                        match res {
                            Ok(path) => m_arch.update(cx, |m, cx| {
                                m.reload_workspaces(cx);
                                if !archived && m.workspace == path {
                                    let _ = m.start_global_chat(cx);
                                }
                            }),
                            Err(e) => kit::warn(window, cx, e),
                        }
                    }),
                )
                .item(
                    PopupMenuItem::new(::djg_l10n::t!("删除工作区…")).icon(IconName::Trash).on_click(
                        move |_, window, cx| {
                            crate::workspace_dialog::delete_confirm(
                                m_del.clone(),
                                id_del.clone(),
                                name_del.clone(),
                                window,
                                cx,
                            )
                        },
                    ),
                )
            })
            .into_any_element()
    }

    fn projects_header(&self, workspaces: Vec<PathBuf>, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let model = self.model.clone();
        let (sort, unread_only) = {
            let m = self.model.read(cx);
            (m.sidebar_sort, m.unread_only)
        };
        let all_collapsed = !workspaces.is_empty() && {
            let m = self.model.read(cx);
            workspaces.iter().all(|w| m.is_project_collapsed(w))
        };

        let filter_btn = {
            let model = model.clone();
            Button::new("projects-filter")
                .ghost()
                .xsmall()
                .icon(IconName::SlidersHorizontal)
                .cursor_pointer()
                .tooltip(::djg_l10n::t!("排序与筛选"))
                .dropdown_menu(move |menu, _, _| {
                    let (m1, m2, m3, m4) = (model.clone(), model.clone(), model.clone(), model.clone());
                    let ws = workspaces.clone();
                    menu.min_w(px(190.))
                        .item(
                            PopupMenuItem::new(::djg_l10n::t!("自定义排序（拖拽）"))
                                .checked(sort == SidebarSort::Custom)
                                .on_click(move |_, _, cx| {
                                    m1.update(cx, |m, cx| m.set_sidebar_sort(SidebarSort::Custom, cx))
                                }),
                        )
                        .item(
                            PopupMenuItem::new(::djg_l10n::t!("按最近完成排序"))
                                .checked(sort == SidebarSort::Recent)
                                .on_click(move |_, _, cx| {
                                    m2.update(cx, |m, cx| m.set_sidebar_sort(SidebarSort::Recent, cx))
                                }),
                        )
                        .item(PopupMenuItem::separator())
                        .item(
                            PopupMenuItem::new(::djg_l10n::t!("只看未读"))
                                .checked(unread_only)
                                .on_click(move |_, _, cx| m3.update(cx, |m, cx| m.toggle_unread_only(cx))),
                        )
                        .when(!ws.is_empty(), |menu| {
                            let collapse_label = if all_collapsed {
                                ::djg_l10n::t!("全部展开")
                            } else {
                                ::djg_l10n::t!("全部收起")
                            };
                            menu.item(PopupMenuItem::separator()).item(PopupMenuItem::new(collapse_label).on_click(
                                move |_, _, cx| {
                                    m4.update(cx, |m, cx| m.set_all_projects_collapsed(&ws, !all_collapsed, cx))
                                },
                            ))
                        })
                })
        };

        let batch_btn = {
            let view = cx.entity();
            Button::new("projects-batch")
                .ghost()
                .xsmall()
                .icon(IconName::SquareCheck)
                .cursor_pointer()
                .tooltip(::djg_l10n::t!("批量管理会话"))
                .when(self.batch_active, |b| b.bg(theme.muted))
                .on_click(move |_, _, cx| {
                    view.update(cx, |this, cx| {
                        this.batch_active = !this.batch_active;
                        if !this.batch_active {
                            this.batch_selection.clear();
                        }
                        cx.notify();
                    });
                })
        };

        let is_work = self.model.read(cx).is_work_mode();
        let add_btn = Button::new("projects-add")
            .ghost()
            .xsmall()
            .icon(IconName::Plus)
            .cursor_pointer()
            .tooltip(if is_work {
                ::djg_l10n::t!("添加文件夹（⌘O）")
            } else {
                ::djg_l10n::t!("添加项目目录（⌘O）")
            })
            .on_click(move |_, _, cx| pick_project_folder(model.clone(), cx));

        h_flex()
            .w_full()
            .h(px(30.))
            .px_2()
            .items_center()
            .justify_between()
            .child(
                h_flex()
                    .id("projects-section-toggle")
                    .gap_1()
                    .items_center()
                    .cursor_pointer()
                    .text_xs()
                    .font_medium()
                    .text_color(theme.muted_foreground)
                    .hover(|style| style.text_color(theme.foreground))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.projects_open = !this.projects_open;
                        cx.notify();
                    }))
                    .child(if is_work { ::djg_l10n::t!("文件夹") } else { ::djg_l10n::t!("项目") })
                    .child(
                        Icon::new(if self.projects_open { IconName::ChevronDown } else { IconName::ChevronRight })
                            .size_3(),
                    )
                    .when(unread_only, |this| {
                        this.child(
                            div()
                                .ml_1()
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .bg(theme.sidebar_accent)
                                .text_color(theme.primary)
                                .text_xs()
                                .child(::djg_l10n::t!("未读")),
                        )
                    }),
            )
            .child(h_flex().gap_0p5().items_center().child(batch_btn).child(filter_btn).child(add_btn))
            .into_any_element()
    }

    fn batch_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let view = cx.entity();
        let model = self.model.clone();
        let count = self.batch_selection.len();

        let clear_btn = Button::new("batch-clear-sel").xsmall().ghost().label(::djg_l10n::t!("清空")).on_click({
            let view = view.clone();
            move |_, _, cx| {
                view.update(cx, |this, cx| {
                    this.batch_selection.clear();
                    cx.notify();
                })
            }
        });

        let batch_action = |id: &'static str, label: &'static str, kind: BatchKind| {
            let model = model.clone();
            let view = view.clone();
            Button::new(id).xsmall().outline().label(label).disabled(count == 0).on_click(move |_, window, cx| {
                run_batch_kind(&model, &view, kind, window, cx);
            })
        };

        v_flex()
            .flex_shrink_0()
            .gap_1p5()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(div().flex_1().text_xs().font_medium().child(::djg_l10n::t!("已选 {n} 个会话"; n: count)))
                    .child(Button::new("batch-select-all").xsmall().ghost().label(::djg_l10n::t!("全选")).on_click({
                        let view = view.clone();
                        let model = model.clone();
                        move |_, _, cx| {
                            let ids: Vec<String> = model.read(cx).sessions().iter().map(|s| s.id.clone()).collect();
                            view.update(cx, |this, cx| {
                                this.batch_selection.clear();
                                this.batch_selection.select_all(ids.iter().map(String::as_str));
                                cx.notify();
                            });
                        }
                    }))
                    .child(clear_btn)
                    .child(Button::new("batch-done").xsmall().primary().label(::djg_l10n::t!("完成")).on_click({
                        let view = view.clone();
                        move |_, _, cx| {
                            view.update(cx, |this, cx| {
                                this.batch_active = false;
                                this.batch_selection.clear();
                                cx.notify();
                            })
                        }
                    })),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .flex_wrap()
                    .child(batch_action("batch-archive", ::djg_l10n::t!("归档"), BatchKind::Archive))
                    .child(batch_action("batch-unarchive", ::djg_l10n::t!("取消归档"), BatchKind::Unarchive))
                    .child(batch_action("batch-export", ::djg_l10n::t!("导出…"), BatchKind::Export)),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .flex_wrap()
                    .child(batch_action("batch-clean", ::djg_l10n::t!("清理附件…"), BatchKind::CleanAttachments))
                    .child({
                        let make_pick = |enabled: bool| -> crate::kit::Pick {
                            let model = model.clone();
                            let view = view.clone();
                            std::rc::Rc::new(move |window, cx| run_batch_keep(&model, &view, enabled, window, cx))
                        };
                        let keep_items = vec![
                            (::djg_l10n::t!("开启永不自动清理").to_string(), false, make_pick(true)),
                            (::djg_l10n::t!("关闭永不自动清理").to_string(), false, make_pick(false)),
                        ];
                        crate::kit::dropdown("batch-keep", ::djg_l10n::t!("保留策略"), keep_items)
                    }),
            )
            .into_any_element()
    }

    fn project_header(&self, gi: usize, cx: &App) -> AnyElement {
        let model = self.model.clone();
        let (workspace, list) = &self.groups[gi];
        let (collapsed, waiting, busy, global, label, pinned) = {
            let m = self.model.read(cx);
            (
                m.is_project_collapsed(workspace),
                list.iter().any(|&i| m.waiting_user(&m.sessions()[i].id)),
                list.iter().any(|&i| m.is_busy(&m.sessions()[i].id)),
                m.is_global(workspace),
                m.project_label(workspace),
                m.is_project_pinned(workspace),
            )
        };
        let workspace_entry = self.model.read(cx).workspace_entry(workspace);
        let multi = !global && self.model.read(cx).workspace_label(workspace).is_some();
        let linked_count = if multi { workspace_entry.map(|entry| entry.folders.len()).unwrap_or(0) } else { 0 };
        let independent = workspace_entry.is_some_and(|entry| entry.independent);
        let archived = workspace_entry.is_some_and(|entry| entry.independent && !entry.enabled);
        let ws_id_for_notes = workspace_entry.map(|entry| entry.id.clone());
        let new_chat = {
            let (model, path) = (model.clone(), workspace.clone());
            Button::new(("group-new", gi))
                .ghost()
                .xsmall()
                .icon(IconName::Plus)
                .cursor_pointer()
                .tooltip(if global {
                    ::djg_l10n::t!("新建全局任务")
                } else {
                    ::djg_l10n::t!("在这个文件夹里新建对话")
                })
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let path = path.clone();
                    model.update(cx, |m, cx| m.set_workspace(path, cx))
                })
        };
        let toggle = {
            let (model, path) = (model.clone(), workspace.clone());
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| model.update(cx, |m, cx| m.toggle_project(&path, cx))
        };
        let full_path = if global {
            format!("{label} · {}", kit::tilde(workspace))
        } else if multi {
            self.model.read(cx).workspace_summary(workspace).unwrap_or_else(|| workspace.display().to_string())
        } else {
            workspace.display().to_string()
        };
        let drag_proj = DraggedProject { workspace: workspace.clone(), pinned, label: label.clone().into(), index: gi };

        let session_count = list.len();
        let ctx_label = label.clone();
        // 项目里建过独立工作目录才有管理入口
        let has_worktrees = self.model.read(cx).worktrees().iter().any(|record| record.origin_dir == *workspace);
        let ctx_model = model.clone();
        let ctx_ws = workspace.clone();

        let header = Self::fold_header(
            ("group", gi).into(),
            if global {
                IconName::Globe
            } else if multi {
                IconName::Layers
            } else {
                IconName::Folder
            },
            label.clone().into(),
            collapsed,
            cx,
        )
        .tooltip(move |window, cx| gpui_kit::component::tooltip::Tooltip::new(full_path.clone()).build(window, cx))
        .on_click(toggle)
        .on_drag(drag_proj, move |dragged, _, _, cx| {
            let icon = if global {
                IconName::Globe
            } else if multi {
                IconName::Layers
            } else {
                IconName::Folder
            };
            cx.new(|_| DragGhost { icon, title: dragged.label.clone() })
        })
        .when(pinned, |this| {
            this.child(Icon::new(IconName::Pin).size_3().flex_shrink_0().text_color(cx.theme().muted_foreground))
        })
        .when(linked_count > 0 && !collapsed, |this| {
            this.child(
                div()
                    .flex_shrink_0()
                    .px_1()
                    .rounded(px(4.))
                    .bg(cx.theme().muted.opacity(0.8))
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("+{linked_count}")),
            )
        })
        .when(collapsed && !list.is_empty(), |this| this.child(Self::fold_summary(list.len(), waiting, busy, cx)))
        .when(!archived, |header| header.child(new_chat))
        .context_menu(move |menu, _, _| {
            let (m1, m2, m3, m5, m6) =
                (ctx_model.clone(), ctx_model.clone(), ctx_model.clone(), ctx_model.clone(), ctx_model.clone());
            let (w1, w2, w3, w4, w5, w7, w8) = (
                ctx_ws.clone(),
                ctx_ws.clone(),
                ctx_ws.clone(),
                ctx_ws.clone(),
                ctx_ws.clone(),
                ctx_ws.clone(),
                ctx_ws.clone(),
            );
            let (pin_label, pin_icon) = if pinned {
                (::djg_l10n::t!("取消置顶项目"), IconName::PinOff)
            } else {
                (::djg_l10n::t!("置顶此项目"), IconName::Pin)
            };
            menu.min_w(px(190.))
                .when(!archived, |menu| {
                    menu.item(
                        PopupMenuItem::new(::djg_l10n::t!("在这个文件夹里新建对话"))
                            .icon(IconName::SquarePen)
                            .on_click(move |_, _, cx| m1.update(cx, |m, cx| m.set_workspace(w1.clone(), cx))),
                    )
                })
                .item(
                    PopupMenuItem::new(pin_label)
                        .icon(pin_icon)
                        .on_click(move |_, _, cx| m2.update(cx, |m, cx| m.toggle_pin_project(&w2, cx))),
                )
                .item(PopupMenuItem::separator())
                .item(
                    PopupMenuItem::new(kit::reveal_label())
                        .icon(IconName::FolderOpen)
                        .on_click(move |_, _, cx| cx.reveal_path(&w3)),
                )
                .item(
                    PopupMenuItem::new(::djg_l10n::t!("在此文件夹打开终端"))
                        .icon(IconName::SquareTerminal)
                        .on_click(move |_, _, cx| m3.update(cx, |m, cx| m.open_terminal_at(w4.clone(), cx))),
                )
                .item(PopupMenuItem::new(::djg_l10n::t!("复制文件夹路径")).icon(IconName::Copy).on_click(
                    move |_, window, cx| {
                        kit::copy(window, cx, &w5.display().to_string(), ::djg_l10n::t!("路径"));
                    },
                ))
                .when(!global, |menu| {
                    let (context_model, context_workspace) = (ctx_model.clone(), ctx_ws.clone());
                    let (memory_model, memory_workspace) = (ctx_model.clone(), ctx_ws.clone());
                    let (ws_model, ws_path) = (ctx_model.clone(), ctx_ws.clone());
                    let title = if independent {
                        ::djg_l10n::t!("工作区设置")
                    } else {
                        ::djg_l10n::t!("工作区模式…")
                    };
                    let notes_id = ws_id_for_notes.clone();
                    let notes_model = ctx_model.clone();
                    menu.item(PopupMenuItem::new(title).icon(IconName::Layers).on_click(move |_, window, cx| {
                        crate::workspace_dialog::open(ws_model.clone(), ws_path.clone(), window, cx)
                    }))
                    .when_some(notes_id.filter(|_| multi), |menu, id| {
                        menu.item(
                            PopupMenuItem::new(::djg_l10n::t!("编辑 workspace.md…")).icon(IconName::FileText).on_click(
                                move |_, window, cx| {
                                    crate::workspace_dialog::open_notes(notes_model.clone(), id.clone(), window, cx)
                                },
                            ),
                        )
                    })
                    .item(PopupMenuItem::new(::djg_l10n::t!("项目设置…")).icon(IconName::SlidersHorizontal).on_click(
                        move |_, window, cx| crate::project_settings::open(m6.clone(), w8.clone(), window, cx),
                    ))
                    .item(PopupMenuItem::new(::djg_l10n::t!("项目上下文…")).icon(IconName::Layers).on_click(
                        move |_, window, cx| {
                            crate::context_manager::open(
                                context_model.clone(),
                                context_workspace.clone(),
                                None,
                                window,
                                cx,
                            )
                        },
                    ))
                    .item(PopupMenuItem::new(::djg_l10n::t!("项目记忆…")).icon(IconName::Bookmark).on_click(
                        move |_, window, cx| {
                            crate::memory_manager::open(memory_model.clone(), memory_workspace.clone(), window, cx)
                        },
                    ))
                    .when(has_worktrees, |menu| {
                        let (worktree_model, worktree_workspace) = (ctx_model.clone(), ctx_ws.clone());
                        menu.item(
                            PopupMenuItem::new(::djg_l10n::t!("独立工作目录…")).icon(IconName::GitBranch).on_click(
                                move |_, window, cx| {
                                    crate::worktree_dialog::open(
                                        worktree_model.clone(),
                                        worktree_workspace.clone(),
                                        None,
                                        window,
                                        cx,
                                    )
                                },
                            ),
                        )
                    })
                })
                .item(PopupMenuItem::new(::djg_l10n::t!("导出此项目的对话…")).icon(IconName::FileText).on_click(
                    move |_, window, cx| {
                        crate::export_dialog::open(
                            m5.clone(),
                            crate::export_dialog::Start::Project(w7.clone()),
                            window,
                            cx,
                        )
                    },
                ))
                .when(!global && !independent, |menu| {
                    let remove_model = ctx_model.clone();
                    let remove_ws = ctx_ws.clone();
                    let remove_label = ctx_label.clone();
                    menu.item(PopupMenuItem::separator()).item(
                        PopupMenuItem::new(::djg_l10n::t!("从侧边栏移除")).icon(IconName::FolderMinus).on_click(
                            move |_, window, cx| {
                                if session_count == 0 {
                                    remove_model.update(cx, |m, cx| m.remove_sidebar_project(&remove_ws, cx));
                                } else {
                                    remove_project_confirm(
                                        remove_model.clone(),
                                        remove_ws.clone(),
                                        remove_label.clone(),
                                        session_count,
                                        window,
                                        cx,
                                    );
                                }
                            },
                        ),
                    )
                })
        });

        header.into_any_element()
    }

    fn archive_header(&self, cx: &App) -> AnyElement {
        let model = self.model.clone();
        let archived = &self.archived;
        let archived_open = model.read(cx).archived_open;
        let (waiting, busy) = {
            let m = self.model.read(cx);
            (
                archived.iter().any(|&i| m.waiting_user(&m.sessions()[i].id)),
                archived.iter().any(|&i| m.is_busy(&m.sessions()[i].id)),
            )
        };
        let toggle = {
            let model = model.clone();
            move |_: &ClickEvent, _: &mut Window, cx: &mut App| model.update(cx, |m, cx| m.toggle_archived(cx))
        };
        Self::fold_header("archived".into(), IconName::Archive, ::djg_l10n::t!("已归档").into(), !archived_open, cx)
            .on_click(toggle)
            .when(!archived_open, |this| this.child(Self::fold_summary(archived.len(), waiting, busy, cx)))
            .into_any_element()
    }

    fn row(&mut self, row: usize, cx: &mut Context<Self>) -> Div {
        let frame = h_flex().w_full().h(px(34.)).items_center();
        match self.rows[row] {
            SidebarRow::WorkspacesHeader => return frame.child(self.workspaces_header(cx)),
            SidebarRow::ProjectsHeader => {
                let workspaces = self.groups.iter().map(|(w, _)| w.clone()).collect();
                return frame.child(self.projects_header(workspaces, cx));
            }
            _ => {}
        }
        let m = self.model.read(cx);
        let view = cx.entity();
        let session = |ix: usize, index| {
            let meta = &m.sessions()[ix];
            self.session_row(&view, meta, index, m.selected() == Some(meta.id.as_str()), cx)
        };
        let (gi, content) = match self.rows[row] {
            SidebarRow::WorkspacesHeader | SidebarRow::ProjectsHeader => unreachable!("handled above"),
            SidebarRow::Workspace(wi) => return frame.child(self.workspace_header(wi, cx)),
            SidebarRow::WorkspaceEmpty => return frame.child(self.workspace_empty_row(cx)),
            SidebarRow::WorkspaceSession { group, index } => {
                return frame.child(session(self.workspace_groups[group].1[index], index));
            }
            SidebarRow::Project(gi) => (gi, self.project_header(gi, cx)),
            SidebarRow::ProjectEmpty => return frame.child(self.project_empty_row(cx)),
            SidebarRow::Session { group, index } => (group, session(self.groups[group].1[index], index)),
            SidebarRow::EmptyHint => {
                return frame.child(div().w_full().px_2().child(note(::djg_l10n::t!("没有未读对话。"), cx)));
            }
            SidebarRow::Archive => return frame.child(self.archive_header(cx)),
            SidebarRow::Archived(index) => return frame.child(session(self.archived[index], index)),
        };
        // 拖项目时，落在项目里的任意会话上也能重排。
        let workspace = &self.groups[gi].0;
        let pinned = m.is_project_pinned(workspace);
        let primary = cx.theme().primary;
        let drop_ws = workspace.clone();
        let over_ws = workspace.clone();
        let drop_model = self.model.clone();
        frame.child(
            div()
                .id(("project-row", row))
                .w_full()
                .rounded(px(8.))
                .drag_over::<DraggedProject>(move |style, dragged, _, _| {
                    if dragged.pinned == pinned && dragged.workspace != over_ws {
                        if dragged.index > gi {
                            style.border_t_2().border_color(primary)
                        } else {
                            style.border_b_2().border_color(primary)
                        }
                    } else {
                        style
                    }
                })
                .on_drop(move |dragged: &DraggedProject, _, cx| {
                    if dragged.pinned == pinned && dragged.workspace != drop_ws {
                        drop_model.update(cx, |m, cx| m.reorder_project(&dragged.workspace, &drop_ws, cx));
                    }
                })
                .child(content),
        )
    }

    fn sessions_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let m = self.model.read(cx);
        self.workspace_groups = m.sidebar_workspace_groups();
        self.groups = m.sidebar_groups();
        self.archived = m.sessions().iter().enumerate().filter_map(|(i, s)| s.is_archived().then_some(i)).collect();
        let unread_only = m.unread_only;
        self.rows.clear();
        self.rows.push(SidebarRow::WorkspacesHeader);
        if self.workspaces_open {
            if self.workspace_groups.is_empty() {
                if !unread_only {
                    self.rows.push(SidebarRow::WorkspaceEmpty);
                }
            } else {
                for (group, (entry, list)) in self.workspace_groups.iter().enumerate() {
                    self.rows.push(SidebarRow::Workspace(group));
                    if !m.is_project_collapsed(&entry.path) {
                        self.rows.extend((0..list.len()).map(|index| SidebarRow::WorkspaceSession { group, index }));
                    }
                }
            }
        }
        self.rows.push(SidebarRow::ProjectsHeader);
        if self.projects_open {
            if self.groups.is_empty() {
                if !unread_only {
                    self.rows.push(SidebarRow::ProjectEmpty);
                }
            } else {
                for (group, (workspace, list)) in self.groups.iter().enumerate() {
                    self.rows.push(SidebarRow::Project(group));
                    if !m.is_project_collapsed(workspace) {
                        self.rows.extend((0..list.len()).map(|index| SidebarRow::Session { group, index }));
                    }
                }
            }
        }
        if unread_only && self.groups.is_empty() && self.workspace_groups.is_empty() {
            self.rows.push(SidebarRow::EmptyHint);
        }
        if !self.archived.is_empty() {
            self.rows.push(SidebarRow::Archive);
            if m.archived_open {
                self.rows.extend((0..self.archived.len()).map(SidebarRow::Archived));
            }
        }
        let show_empty_hint = !unread_only
            && self.projects_open
            && self.groups.is_empty()
            && self.workspace_groups.is_empty()
            && self.archived.is_empty();

        let list = uniform_list(
            "session-list",
            self.rows.len(),
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                let end = range.end.min(this.rows.len());
                (range.start..end).map(|ix| this.row(ix, cx)).collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.scroll)
        .size_full()
        .px_2()
        .pb_3();
        let mut body = v_flex().flex_1().min_h_0().child(self.nav_section(cx));
        if show_empty_hint {
            let list_height = (self.rows.len() as f32) * 34. + 12.;
            body = body
                .child(div().relative().w_full().h(px(list_height)).child(list).vertical_scrollbar(&self.scroll))
                .child(div().px_4().pt_2().child(note(::djg_l10n::t!("还没有对话。点上面的「新对话」开始。"), cx)))
                .child(div().flex_1());
        } else {
            body = body.child(div().relative().flex_1().min_h_0().child(list).vertical_scrollbar(&self.scroll));
        }
        body.when(self.batch_active, |col| col.child(self.batch_bar(cx))).into_any_element()
    }
}

impl Render for Sidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        // 宽度由外面（窗口布局）定，这里只管填满
        v_flex()
            .size_full()
            .pt_2()
            .bg(theme.sidebar)
            .text_color(theme.sidebar_foreground)
            .border_r_1()
            .border_color(theme.sidebar_border)
            .child(self.sessions_body(cx))
    }
}

#[derive(Clone)]
struct MenuSession {
    id: String,
    title: String,
    /// 会话自己的工作文件夹（独立工作目录里的会话就是那个目录）。
    workspace: PathBuf,
    /// 侧栏里它归哪个项目。
    home: PathBuf,
    archived: bool,
    pinned: bool,
    unread: bool,
}

fn never_clean_menu_item(model: &Entity<Model>, id: &str, cx: &App) -> PopupMenuItem {
    let paths = model.read(cx).core.paths.clone();
    let id = id.to_owned();
    let current = djg_plugins::storage::get_session_never_auto_clean(&paths, &id).unwrap_or(false);
    PopupMenuItem::new(if current {
        ::djg_l10n::t!("取消永不自动清理")
    } else {
        ::djg_l10n::t!("永不自动清理")
    })
    .icon(IconName::Lock)
    .checked(current)
    .on_click(move |_, window, cx| {
        let p = paths.clone();
        let sid = id.clone();
        let handle = window.window_handle();
        cx.spawn(async move |cx| {
            let res = cx
                .background_executor()
                .spawn(async move { djg_plugins::storage::set_session_never_auto_clean(&p, &sid, !current) })
                .await;
            let _ = handle.update(cx, |_, window, cx| match res {
                Ok(()) => kit::ok(
                    window,
                    cx,
                    if !current {
                        ::djg_l10n::t!("已设为「永不自动清理」")
                    } else {
                        ::djg_l10n::t!("已取消「永不自动清理」")
                    },
                ),
                Err(e) => kit::fail(window, cx, e.to_string()),
            });
        })
        .detach();
    })
}

#[derive(Clone, Copy)]
enum BatchKind {
    Archive,
    Unarchive,
    Export,
    CleanAttachments,
}

fn run_batch_kind(model: &Entity<Model>, view: &Entity<Sidebar>, kind: BatchKind, window: &mut Window, cx: &mut App) {
    let ids = view.read(cx).batch_selection.to_vec();
    if ids.is_empty() {
        return;
    }
    match kind {
        BatchKind::Export => {
            crate::export_dialog::open(model.clone(), crate::export_dialog::Start::Sessions(ids), window, cx);
        }
        BatchKind::Archive | BatchKind::Unarchive => {
            let is_archive = matches!(kind, BatchKind::Archive);
            let (title, msg, ok_label) = if is_archive {
                (
                    ::djg_l10n::t!("批量归档会话？"),
                    ::djg_l10n::t!("把选中的 {n} 个会话移入已归档，记录仍保留在磁盘上。"; n: ids.len()),
                    ::djg_l10n::t!("归档"),
                )
            } else {
                (
                    ::djg_l10n::t!("批量取消归档？"),
                    ::djg_l10n::t!("把选中的 {n} 个已归档会话恢复到会话列表。"; n: ids.len()),
                    ::djg_l10n::t!("取消归档"),
                )
            };
            let model = model.clone();
            let view = view.clone();
            kit::confirm(window, cx, title, msg, ok_label, false, move |window, cx| {
                let results: Vec<Result<(), String>> = model.update(cx, |m, cx| {
                    ids.iter()
                        .map(|id| if is_archive { m.archive_session(id, cx) } else { m.unarchive_session(id, cx) })
                        .collect()
                });
                let outcome = batch_sessions::summarize_results(results);
                view.update(cx, |this, _| this.batch_selection.clear());
                if outcome.failed > 0 {
                    kit::warn(
                        window,
                        cx,
                        ::djg_l10n::t!("已完成 {ok} 个，失败 {fail} 个"; ok: outcome.ok, fail: outcome.failed),
                    );
                } else {
                    kit::ok(window, cx, ::djg_l10n::t!("已完成 {n} 个会话操作"; n: outcome.ok));
                }
            });
        }
        BatchKind::CleanAttachments => {
            let core = model.read(cx).core.clone();
            let protected = model.read(cx).storage_protected();
            let view = view.clone();
            let model = model.clone();
            let handle = window.window_handle();
            kit::info(window, cx, ::djg_l10n::t!("正在生成附件清理预览…"));
            cx.spawn(async move |cx| {
                let (plans, summary) = cx
                    .background_executor()
                    .spawn({
                        let core = core.clone();
                        async move {
                            let overview = djg_plugins::storage::scan(&core.paths);
                            let map: std::collections::HashMap<String, djg_plugins::storage::SessionUsage> =
                                overview.sessions.into_iter().map(|u| (u.id.clone(), u)).collect();
                            let usages: Vec<djg_plugins::storage::SessionUsage> =
                                ids.iter().filter_map(|id| map.get(id).cloned()).collect();
                            let plans = batch_sessions::attachment_plans_for(&usages);
                            let summary = batch_sessions::summarize_attachment_cleanup(&usages, &plans);
                            (plans, summary)
                        }
                    })
                    .await;
                let _ = handle.update(cx, move |_, window, cx| {
                    if summary.session_count == 0 {
                        kit::info(window, cx, ::djg_l10n::t!("选中的会话没有可统计的附件。"));
                        return;
                    }
                    let msg = ::djg_l10n::t!("涉及 {sessions} 个会话，候选附件 {files} 个，预计可释放 {bytes}。另有受保护的恢复文件 {rec} 个会保留。执行时会再次精确复核候选文件，正在使用或受保护的会话自动跳过。"; sessions: summary.session_count,
                        files: summary.candidate_files,
                        bytes: kit::file_size(summary.reclaimable_bytes),
                        rec: summary.protected_recovered_files
                    );
                    kit::confirm(
                        window,
                        cx,
                        ::djg_l10n::t!("批量清理选中会话的附件？"),
                        msg,
                        ::djg_l10n::t!("清理附件"),
                        true,
                        move |window, cx| {
                            let plans = plans.clone();
                            let protected = protected.clone();
                            let handle = window.window_handle();
                            let model = model.clone();
                            let view = view.clone();
                            let core = core.clone();
                            cx.spawn(async move |cx| {
                                let totals = cx
                                    .background_executor()
                                    .spawn(async move { batch_sessions::execute_attachment_plans(&core, plans, &protected)})
                                    .await;
                                let _ = handle.update(cx, |_, window, cx| {
                                    view.update(cx, |this, _| this.batch_selection.clear());
                                    model.update(cx, |m, cx| {
                                        m.storage_cleanup_rev += 1;
                                        cx.notify();
                                    });
                                    if totals.failed_plans > 0 || totals.failed_files > 0 {
                                        kit::warn(
                                            window,
                                            cx,
                                            ::djg_l10n::t!(
                                                "已清理 {files} 个文件、释放 {size}；部分失败（{fail} 项）"
                                                ; files: totals.deleted_files, size: kit::file_size(totals.freed_bytes), fail: totals.failed_plans + totals.failed_files
                                            ),
                                        );
                                    } else {
                                        kit::ok(
                                            window,
                                            cx,
                                            ::djg_l10n::t!(
                                                "已清理 {files} 个附件，释放 {size}，保留恢复文件 {rec} 个"
                                                ; files: totals.deleted_files, size: kit::file_size(totals.freed_bytes), rec: totals.kept_recovered_files
                                            ),
                                        );
                                    }
                                });
                            })
                            .detach();
                        },
                    );
                });
            })
            .detach();
        }
    }
}

fn run_batch_keep(model: &Entity<Model>, view: &Entity<Sidebar>, enabled: bool, window: &mut Window, cx: &mut App) {
    let ids = view.read(cx).batch_selection.to_vec();
    if ids.is_empty() {
        return;
    }
    let paths = model.read(cx).core.paths.clone();
    let view = view.clone();
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let outcome = cx
            .background_executor()
            .spawn(async move {
                let results = ids
                    .into_iter()
                    .map(|id| {
                        djg_plugins::storage::set_session_never_auto_clean(&paths, &id, enabled)
                            .map_err(|e| e.to_string())
                    })
                    .collect();
                batch_sessions::summarize_results(results)
            })
            .await;
        let _ = handle.update(cx, |_, window, cx| {
            view.update(cx, |this, _| this.batch_selection.clear());
            if outcome.failed > 0 {
                kit::warn(
                    window,
                    cx,
                    ::djg_l10n::t!("保留策略已更新 {ok} 个，失败 {fail} 个"; ok: outcome.ok, fail: outcome.failed),
                );
            } else {
                kit::ok(window, cx, ::djg_l10n::t!("已更新 {n} 个会话的保留策略"; n: outcome.ok));
            }
        });
    })
    .detach();
}

fn build_session_menu(
    menu: PopupMenu,
    model: &Entity<Model>,
    info: &MenuSession,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    let project_pinned = model.read(cx).is_project_pinned(&info.home);
    let menu = menu.min_w(px(200.));
    let worktree = worktree_item(model, &info.id, cx);

    if info.archived {
        let (m_restore, m_del, id_restore, id_del, title_del) =
            (model.clone(), model.clone(), info.id.clone(), info.id.clone(), info.title.clone());
        let (m_copy, id_copy, ws_copy) = (model.clone(), info.id.clone(), info.workspace.clone());
        let (m_open, ws_open) = (model.clone(), info.workspace.clone());
        let (m_health, id_health) = (model.clone(), info.id.clone());
        return menu
            .item(PopupMenuItem::new(::djg_l10n::t!("健康检查与详情…")).icon(IconName::HeartPulse).on_click(
                move |_, window, cx| {
                    crate::session_health::open(
                        m_health.clone(),
                        id_health.clone(),
                        crate::session_health::HealthTab::Health,
                        window,
                        cx,
                    );
                },
            ))
            .item(never_clean_menu_item(model, &info.id, cx))
            .item(PopupMenuItem::separator())
            .item(PopupMenuItem::new(::djg_l10n::t!("取消归档")).icon(IconName::ArchiveRestore).on_click(
                move |_, window, cx| {
                    if let Err(e) = m_restore.update(cx, |m, cx| m.unarchive_session(&id_restore, cx)) {
                        kit::fail(window, cx, e);
                    }
                },
            ))
            .submenu_with_icon(
                Some(Icon::new(IconName::Copy)),
                ::djg_l10n::t!("复制"),
                window,
                cx,
                move |sub, _, _| build_copy_submenu(sub, &m_copy, &id_copy, &ws_copy),
            )
            .submenu_with_icon(
                Some(Icon::new(IconName::Columns2)),
                ::djg_l10n::t!("打开方式"),
                window,
                cx,
                move |sub, _, cx| build_open_submenu(sub, &m_open, &ws_open, cx),
            )
            .when_some(worktree, |menu, item| menu.item(item))
            .item(PopupMenuItem::separator())
            .item(PopupMenuItem::new(::djg_l10n::t!("删除")).icon(IconName::Trash).on_click(move |_, window, cx| {
                delete_confirm(m_del.clone(), id_del.clone(), title_del.clone(), window, cx)
            }));
    }

    let (m_rename, id_rename, title_rename) = (model.clone(), info.id.clone(), info.title.clone());
    let (m_pin, id_pin, pinned) = (model.clone(), info.id.clone(), info.pinned);
    let (m_pin_proj, ws_pin_proj) = (model.clone(), info.home.clone());
    let (m_unread, id_unread, unread) = (model.clone(), info.id.clone(), info.unread);
    let (m_copy, id_copy, ws_copy) = (model.clone(), info.id.clone(), info.workspace.clone());
    let (m_fork, id_fork, ws_fork) = (model.clone(), info.id.clone(), info.workspace.clone());
    let (m_open, ws_open) = (model.clone(), info.workspace.clone());
    let (m_arch, id_arch) = (model.clone(), info.id.clone());
    let (m_del, id_del, title_del) = (model.clone(), info.id.clone(), info.title.clone());

    let (pin_label, pin_icon) = if pinned {
        (::djg_l10n::t!("取消置顶"), IconName::PinOff)
    } else {
        (::djg_l10n::t!("置顶此对话"), IconName::Pin)
    };
    let (proj_pin_label, proj_pin_icon) = if project_pinned {
        (::djg_l10n::t!("取消置顶项目"), IconName::PinOff)
    } else {
        (::djg_l10n::t!("置顶整个项目"), IconName::Pin)
    };
    let unread_label = if unread { ::djg_l10n::t!("标为已读") } else { ::djg_l10n::t!("标为未读") };

    menu.item(PopupMenuItem::new(::djg_l10n::t!("重命名")).icon(IconName::Pencil).on_click(move |_, window, cx| {
        rename_dialog(m_rename.clone(), id_rename.clone(), title_rename.clone(), window, cx)
    }))
    .item(PopupMenuItem::new(pin_label).icon(pin_icon).on_click(move |_, window, cx| {
        if let Err(e) = m_pin.update(cx, |m, cx| m.pin_session(&id_pin, !pinned, cx)) {
            kit::fail(window, cx, e);
        }
    }))
    .item(
        PopupMenuItem::new(proj_pin_label)
            .icon(proj_pin_icon)
            .on_click(move |_, _, cx| m_pin_proj.update(cx, |m, cx| m.toggle_pin_project(&ws_pin_proj, cx))),
    )
    .item(PopupMenuItem::new(unread_label).icon(IconName::MessageSquareDot).on_click(move |_, window, cx| {
        if let Err(e) = m_unread.update(cx, |m, cx| m.set_session_unread(&id_unread, !unread, cx)) {
            kit::fail(window, cx, e);
        }
    }))
    .item(PopupMenuItem::separator())
    .submenu_with_icon(Some(Icon::new(IconName::Copy)), ::djg_l10n::t!("复制"), window, cx, move |sub, _, _| {
        build_copy_submenu(sub, &m_copy, &id_copy, &ws_copy)
    })
    .submenu_with_icon(Some(Icon::new(IconName::GitFork)), ::djg_l10n::t!("分支"), window, cx, move |sub, _, _| {
        build_fork_submenu(sub, &m_fork, &id_fork, &ws_fork)
    })
    .submenu_with_icon(
        Some(Icon::new(IconName::Columns2)),
        ::djg_l10n::t!("打开方式"),
        window,
        cx,
        move |sub, _, cx| build_open_submenu(sub, &m_open, &ws_open, cx),
    )
    .when_some(worktree, |menu, item| menu.item(item))
    .item(PopupMenuItem::separator())
    .item(PopupMenuItem::new(::djg_l10n::t!("健康检查与详情…")).icon(IconName::HeartPulse).on_click({
        let model = model.clone();
        let id = info.id.clone();
        move |_, window, cx| {
            crate::session_health::open(
                model.clone(),
                id.clone(),
                crate::session_health::HealthTab::Health,
                window,
                cx,
            );
        }
    }))
    .item(never_clean_menu_item(model, &info.id, cx))
    .item(PopupMenuItem::separator())
    .item(PopupMenuItem::new(::djg_l10n::t!("归档")).icon(IconName::Archive).on_click(move |_, window, cx| {
        if let Err(e) = m_arch.update(cx, |m, cx| m.archive_session(&id_arch, cx)) {
            kit::fail(window, cx, e);
        }
    }))
    .item(
        PopupMenuItem::new(::djg_l10n::t!("删除")).icon(IconName::Trash).on_click(move |_, window, cx| {
            delete_confirm(m_del.clone(), id_del.clone(), title_del.clone(), window, cx)
        }),
    )
}

/// 在独立工作目录里做的会话：菜单里多一项，打开这个项目的管理窗口并突出这一个。
fn worktree_item(model: &Entity<Model>, id: &str, cx: &App) -> Option<PopupMenuItem> {
    if model.read(cx).is_work_mode() {
        return None;
    }
    let record = model.read(cx).worktree_of(id)?.clone();
    let model = model.clone();
    Some(PopupMenuItem::new(::djg_l10n::t!("独立工作目录…")).icon(IconName::GitBranch).on_click(
        move |_, window, cx| {
            crate::worktree_dialog::open(model.clone(), record.origin_dir.clone(), Some(record.id.clone()), window, cx)
        },
    ))
}

fn build_copy_submenu(menu: PopupMenu, model: &Entity<Model>, id: &str, workspace: &Path) -> PopupMenu {
    let (m1, m2, m3, m4) = (model.clone(), model.clone(), model.clone(), model.clone());
    let (id1, id2, id3, id4, id5) = (id.to_string(), id.to_string(), id.to_string(), id.to_string(), id.to_string());
    let ws1 = workspace.to_path_buf();

    menu.min_w(px(210.))
        .item(PopupMenuItem::new(::djg_l10n::t!("复制对话内容（Markdown）")).on_click(move |_, window, cx| {
            match extract_session_text(&m1.read(cx).core.harness, &id1) {
                Ok((markdown, _, _)) => kit::copy(window, cx, &markdown, ::djg_l10n::t!("对话内容")),
                Err(e) => kit::fail(window, cx, e),
            }
        }))
        .item(PopupMenuItem::new(::djg_l10n::t!("复制最后一条回复")).on_click(move |_, window, cx| {
            match extract_session_text(&m2.read(cx).core.harness, &id2) {
                Ok((_, Some(reply), _)) => kit::copy(window, cx, &reply, ::djg_l10n::t!("回复内容")),
                Ok((_, None, _)) => kit::info(window, cx, ::djg_l10n::t!("这个对话还没有助手回复")),
                Err(e) => kit::fail(window, cx, e),
            }
        }))
        .item(PopupMenuItem::new(::djg_l10n::t!("复制工作文件夹路径")).on_click(move |_, window, cx| {
            kit::copy(window, cx, &ws1.display().to_string(), ::djg_l10n::t!("路径"));
        }))
        .item(PopupMenuItem::new(::djg_l10n::t!("复制会话 ID")).on_click(move |_, window, cx| {
            kit::copy(window, cx, &id4, ::djg_l10n::t!("会话 ID"));
        }))
        .item(PopupMenuItem::separator())
        .item(PopupMenuItem::new(::djg_l10n::t!("导出对话文本…")).on_click(move |_, window, cx| {
            let (text, _, workspace) = match extract_session_text(&m3.read(cx).core.harness, &id3) {
                Ok(res) => res,
                Err(e) => {
                    kit::fail(window, cx, e);
                    return;
                }
            };
            kit::confirm(
                window,
                cx,
                ::djg_l10n::t!("导出对话文本？"),
                ::djg_l10n::t!("仅导出消息正文。正文可能包含私人信息，请在分享前检查。"),
                ::djg_l10n::t!("导出"),
                false,
                move |window, cx| {
                    kit::save_text(&workspace, "dajieguo-session.md", text.clone(), window, cx);
                },
            );
        }))
        .item(PopupMenuItem::new(::djg_l10n::t!("批量导出…")).on_click(move |_, window, cx| {
            crate::export_dialog::open(m4.clone(), crate::export_dialog::Start::Session(id5.clone()), window, cx)
        }))
}

fn build_fork_submenu(menu: PopupMenu, model: &Entity<Model>, id: &str, workspace: &Path) -> PopupMenu {
    let (m1, m2) = (model.clone(), model.clone());
    let id1 = id.to_string();
    let ws2 = workspace.to_path_buf();

    menu.min_w(px(210.))
        .item(PopupMenuItem::new(::djg_l10n::t!("分支对话（保留上下文）")).icon(IconName::GitFork).on_click(
            move |_, window, cx| match m1.update(cx, |m, cx| m.fork_session(&id1, cx)) {
                Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("已创建分支对话")),
                Err(e) => kit::fail(window, cx, e),
            },
        ))
        .item(
            PopupMenuItem::new(::djg_l10n::t!("同目录新建空白对话"))
                .icon(IconName::SquarePen)
                .on_click(move |_, _, cx| m2.update(cx, |m, cx| m.set_workspace(ws2.clone(), cx))),
        )
}

fn build_open_submenu(menu: PopupMenu, model: &Entity<Model>, workspace: &Path, cx: &App) -> PopupMenu {
    let m1 = model.clone();
    let is_work = model.read(cx).is_work_mode();
    let (ws1, ws2) = (workspace.to_path_buf(), workspace.to_path_buf());

    menu.min_w(px(200.))
        .item(
            PopupMenuItem::new(kit::reveal_folder_label())
                .icon(IconName::FolderOpen)
                .on_click(move |_, _, cx| cx.reveal_path(&ws1)),
        )
        .when(!is_work, |menu| {
            menu.item(
                PopupMenuItem::new(::djg_l10n::t!("在此文件夹打开终端"))
                    .icon(IconName::SquareTerminal)
                    .on_click(move |_, _, cx| m1.update(cx, |m, cx| m.open_terminal_at(ws2.clone(), cx))),
            )
        })
}

fn extract_session_text(harness: &djg_core::Harness, id: &str) -> Result<(String, Option<String>, PathBuf), String> {
    let mut text = String::new();
    let mut last_reply = None;
    let meta = harness
        .read_session(id, |event| match &event.kind {
            djg_core::EventKind::UserMessage { parts, injected: false, .. } => {
                for part in parts {
                    if let djg_core::Part::Text { text: body } = part {
                        text.push_str(&format!("## {}\n\n{body}\n\n", ::djg_l10n::t!("用户")));
                    }
                }
            }
            djg_core::EventKind::AssistantMessage { text: body, .. } if !body.trim().is_empty() => {
                text.push_str(&format!("## Agent\n\n{body}\n\n"));
                last_reply = Some(body.clone());
            }
            _ => {}
        })
        .map_err(|e| e.to_string())?;
    Ok((text, last_reply, meta.workspace))
}

fn remove_project_confirm(
    model: Entity<Model>,
    workspace: PathBuf,
    label: String,
    count: usize,
    window: &mut Window,
    cx: &mut App,
) {
    kit::confirm(
        window,
        cx,
        ::djg_l10n::t!("从侧边栏移除这个项目？"),
        ::djg_l10n::t!(
            "「{name}」下的 {count} 个对话会移到「已归档」，随时可以恢复。磁盘上的项目文件不会被删除。";
            name: label,
            count: count
        ),
        ::djg_l10n::t!("移除"),
        false,
        move |window, cx| {
            if let Err(e) = model.update(cx, |m, cx| m.remove_project(&workspace, cx)) {
                kit::fail(window, cx, e);
            }
        },
    );
}

fn delete_confirm(model: Entity<Model>, id: String, title: String, window: &mut Window, cx: &mut App) {
    let fallback_title = title.clone();
    kit::confirm(
        window,
        cx,
        ::djg_l10n::t!("删除这个会话？"),
        ::djg_l10n::t!("「{title}」的全部记录会被删除，无法恢复。"; title: title),
        ::djg_l10n::t!("删除"),
        true,
        move |window, cx| {
            let id = id.clone();
            if let Err(e) = model.update(cx, |m, cx| m.delete_session(&id, cx)) {
                let force_model = model.clone();
                let force_id = id.clone();
                let title = fallback_title.clone();
                kit::confirm(
                    window,
                    cx,
                    ::djg_l10n::t!("强制删除这个会话？"),
                    ::djg_l10n::t!(
                        "普通删除失败：{error}\n\n是否强制删除「{title}」？";
                        error: e,
                        title: title
                    ),
                    ::djg_l10n::t!("强制删除"),
                    true,
                    move |window, cx| {
                        let id = force_id.clone();
                        if let Err(err) = force_model.update(cx, |m, cx| m.force_delete_session(&id, cx)) {
                            kit::fail(window, cx, err);
                        }
                    },
                );
            }
        },
    );
}

/// 弹出系统的选文件夹对话框：选中后把目录加入侧边栏项目列表，并切换到该目录的新对话。
pub fn pick_project_folder(model: Entity<Model>, cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(::djg_l10n::t!("选择项目文件夹").into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(paths))) = picked.await
            && let Some(path) = paths.into_iter().next()
        {
            model.update(cx, |m, cx| m.add_project(path, cx));
        }
    })
    .detach();
}

/// 弹出系统的选文件夹对话框：`new_chat` 为真就用选中的文件夹开始一个新对话，否则只是把它设为当前项目。
pub fn pick_folder(model: Entity<Model>, new_chat: bool, cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: false,
        directories: true,
        multiple: false,
        prompt: Some(::djg_l10n::t!("选择工作文件夹").into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(paths))) = picked.await
            && let Some(path) = paths.into_iter().next()
        {
            model.update(cx, |m, cx| if new_chat { m.set_workspace(path, cx) } else { m.browse_project(path, cx) });
        }
    })
    .detach();
}

/// 重命名会话的小对话框。
pub fn rename_dialog(model: Entity<Model>, id: String, current: String, window: &mut Window, cx: &mut App) {
    kit::prompt(
        window,
        cx,
        ::djg_l10n::t!("重命名会话"),
        ::djg_l10n::t!("会话名称"),
        current,
        ::djg_l10n::t!("保存"),
        move |title, _, cx| model.update(cx, |m, cx| m.rename_session(&id, &title, cx)),
    );
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{Sidebar, SidebarRow, worktree_item};
    use crate::routing_bar::fixture::world;
    use crate::testkit::{Repo, draw, open};

    #[gpui_kit::test]
    fn 空状态显示新建工作区和新建项目并响应筛选与添加(cx: &mut TestAppContext) {
        let w = world(cx);
        let model = w.model.clone();
        let (window, view) = open(cx, move |window, cx| cx.new(|cx| Sidebar::new(model, window, cx)));
        cx.run_until_parked();
        draw(cx, window);

        view.read_with(cx, |v, _| {
            assert_eq!(
                v.rows,
                [
                    SidebarRow::WorkspacesHeader,
                    SidebarRow::WorkspaceEmpty,
                    SidebarRow::ProjectsHeader,
                    SidebarRow::ProjectEmpty,
                ]
            );
        });

        // 开启「只看未读」时隐藏空操作行并展示空提示
        w.model.update(cx, |m, cx| m.toggle_unread_only(cx));
        cx.run_until_parked();
        draw(cx, window);
        view.read_with(cx, |v, _| {
            assert_eq!(v.rows, [SidebarRow::WorkspacesHeader, SidebarRow::ProjectsHeader, SidebarRow::EmptyHint]);
        });

        // 关闭「只看未读」并添加项目后，ProjectEmpty 被项目行替换
        w.model.update(cx, |m, cx| m.toggle_unread_only(cx));
        let empty_dir = std::env::temp_dir().join(format!("djg-sidebar-empty-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&empty_dir).unwrap();
        w.model.update(cx, |m, cx| m.add_project(empty_dir.clone(), cx));
        cx.run_until_parked();
        draw(cx, window);
        view.read_with(cx, |v, _| {
            assert_eq!(
                v.rows,
                [
                    SidebarRow::WorkspacesHeader,
                    SidebarRow::WorkspaceEmpty,
                    SidebarRow::ProjectsHeader,
                    SidebarRow::Project(0),
                ]
            );
        });
        let _ = std::fs::remove_dir_all(&empty_dir);
    }

    #[gpui_kit::test]
    fn 独立目录里的会话归在原项目下_菜单里多一项管理入口(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        w.model.update(cx, |m, cx| m.set_workspace(repo.dir.clone(), cx));
        w.model.update(cx, |m, cx| m.probe_worktree(cx));
        cx.run_until_parked();
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        w.model.update(cx, |m, cx| m.send("hello".into(), false, cx)).unwrap();
        cx.run_until_parked();
        let id = w.selected(cx).expect("the session started in a worktree");
        w.wait_idle(&id);
        // 同一个项目里再开一个普通对话
        w.model.update(cx, |m, cx| m.new_chat(cx));
        w.model.update(cx, |m, cx| m.send("plain".into(), false, cx)).unwrap();
        let plain = w.selected(cx).expect("a plain session");
        w.wait_idle(&plain);

        let model = w.model.clone();
        let (window, view) = open(cx, move |window, cx| cx.new(|cx| Sidebar::new(model, window, cx)));
        cx.run_until_parked();
        draw(cx, window);

        // 两个会话在同一个项目下，没有为独立目录另开一个项目；画出来（含分支标记）不出错
        let (groups, workspaces) = view.read_with(cx, |v, cx| {
            let m = w.model.read(cx);
            (
                v.groups.iter().map(|(dir, list)| (dir.clone(), list.len())).collect::<Vec<_>>(),
                m.sessions().iter().map(|meta| (meta.id.clone(), meta.workspace.clone())).collect::<Vec<_>>(),
            )
        });
        assert_eq!(groups, [(repo.dir.clone(), 2)], "{groups:?}");
        let worktree_dir = workspaces.iter().find(|(session, _)| *session == id).unwrap().1.clone();
        assert_ne!(worktree_dir, repo.dir, "the session itself works elsewhere");

        // 只有独立目录里的会话有「独立工作目录…」这一项
        let has_item = |cx: &mut TestAppContext, session: &str| {
            let model = w.model.clone();
            cx.update(|cx| worktree_item(&model, session, cx).is_some())
        };
        assert!(has_item(cx, &id));
        assert!(!has_item(cx, &plain));
        assert!(!has_item(cx, "no-such-session"));
    }

    #[gpui_kit::test]
    fn 移除带会话的项目会归档会话并从侧边栏隐藏(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let empty_dir = std::env::temp_dir().join(format!("djg-sidebar-remove-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&empty_dir).unwrap();

        // 空项目：直接移除后不再出现在侧边栏分组里
        w.model.update(cx, |m, cx| m.add_project(empty_dir.clone(), cx));
        assert!(w.model.read_with(cx, |m, _| m.sidebar_groups().iter().any(|(d, _)| d == &empty_dir)));
        w.model.update(cx, |m, cx| m.remove_sidebar_project(&empty_dir, cx));
        assert!(!w.model.read_with(cx, |m, _| m.sidebar_groups().iter().any(|(d, _)| d == &empty_dir)));
        let _ = std::fs::remove_dir_all(&empty_dir);

        // 有会话的项目：remove_project 会归档其未归档会话并从侧边栏移除，磁盘目录仍在
        w.model.update(cx, |m, cx| m.add_project(repo.dir.clone(), cx));
        w.model.update(cx, |m, cx| m.send("hello".into(), false, cx)).unwrap();
        let id = w.selected(cx).expect("session created");
        w.wait_idle(&id);
        assert!(w.model.read_with(cx, |m, _| m.sidebar_groups().iter().any(|(d, _)| d == &repo.dir)));

        let archived = w.model.update(cx, |m, cx| m.remove_project(&repo.dir, cx)).unwrap();
        assert_eq!(archived, 1);
        assert!(!w.model.read_with(cx, |m, _| m.sidebar_groups().iter().any(|(d, _)| d == &repo.dir)));
        assert!(w.model.read_with(cx, |m, _| m.sessions().iter().find(|s| s.id == id).unwrap().is_archived()));
        assert!(repo.dir.is_dir(), "project directory on disk must remain untouched");
    }
}
