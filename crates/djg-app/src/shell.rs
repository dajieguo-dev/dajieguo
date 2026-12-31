//! 窗口最外面一层：顶栏、左侧栏（会话）、中间的对话、右侧栏（一排标签：文件、Git、会话详情、文件、Diff、终端），
//! 以及全局的动作、快捷键与菜单。

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{TitleBar, input as text};

use crate::activity::{Activity, ActivityMode};
use crate::chat::ChatView;
use crate::keymap::bind;
use crate::kit;
use crate::links;
use crate::model::{CHAT_MIN, Model, ModelEvent, PANEL_DEFAULT, PANEL_MIN, SIDEBAR_DEFAULT, SIDEBAR_MIN};
use crate::prelude::*;
use crate::project::Project;
use crate::rightpanel::RightPanel;
use crate::search;
use crate::settings::{SettingsTab, SettingsView};
use crate::sidebar::{self, Sidebar};
use crate::tabs::TabKind;
use crate::terminaldock::{DockHandle, TerminalDock};
use crate::terminalview;
use crate::theme::{self, Appearance};
use crate::updates;
use crate::workbench;

actions!(
    dajieguo,
    [
        Quit,
        NewChat,
        OpenFolder,
        OpenSettings,
        OpenAbout,
        CheckForUpdates,
        OpenWebsite,
        OpenPrivacy,
        OpenHelp,
        ExportDiagnostics,
        CloseWindow,
        MinimizeWindow,
        ZoomWindow,
        Hide,
        HideOthers,
        ShowAll,
        ToggleSidebar,
        TogglePanel,
        ToggleTerminal,
        NewTerminal,
        StopTask,
        GoBack,
        ChatBack,
        ChatForward,
        OpenSearch,
        FindInChat,
        OpenShortcuts,
        CloseTab,
        ReopenTab,
        NextTab,
        PrevTab,
        Tab1,
        Tab2,
        Tab3,
        Tab4,
        Tab5,
        Tab6,
        Tab7,
        Tab8,
        Tab9,
        ShowFiles,
        ShowGit,
        ShowSession,
        AppearanceSystem,
        AppearanceLight,
        AppearanceDark,
        SaveFile,
        SaveAll
    ]
);

/// 全局共用的界面状态。
struct ModelHandle(Entity<Model>);

impl Global for ModelHandle {}

/// 设置模态框开着期间由它的构建闭包拿着：模态框一没了（不管怎么关的），这个值被丢掉，标记跟着复位。
struct OpenMark(Rc<Cell<bool>>);

impl Drop for OpenMark {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

/// 设置模态框的上限大小（逻辑像素）；实际尺寸跟随主窗口，四周留出少量边距。
const SETTINGS_MAX_SIZE: (f32, f32) = (1440., 940.);
const SETTINGS_MARGIN: (f32, f32) = (40., 40.);

pub struct Shell {
    model: Entity<Model>,
    sidebar: Entity<Sidebar>,
    panel: Entity<RightPanel>,
    chat: Entity<ChatView>,
    task_center: Entity<crate::task_center::TaskCenter>,
    settings: Option<Entity<SettingsView>>,
    /// 设置模态框是不是正开着（含正在收起的那一小会儿）。
    settings_open: Rc<Cell<bool>>,
    focus: FocusHandle,
    /// 上一次设给系统窗口的标题。
    title: SharedString,
    /// 用户手动关掉的存储警告文案；换了一条新警告时会重新显示。
    dismissed_warning: Option<String>,
    _subs: Vec<Subscription>,
}

impl Shell {
    fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = cx.new(|cx| Project::new(model.clone(), cx));
        let sidebar = cx.new(|cx| Sidebar::new(model.clone(), window, cx));
        let dock = cx.new(|cx| TerminalDock::new(model.clone(), window, cx));
        cx.set_global(DockHandle(dock.clone()));
        let panel = cx.new(|cx| RightPanel::new(model.clone(), project, dock, window, cx));
        let chat = cx.new(|cx| ChatView::new(model.clone(), window, cx));
        let task_center = cx.new(|cx| crate::task_center::TaskCenter::new(model.clone(), cx));
        let subs = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            // 设置与会话搜索都不是页面，而是盖在整个窗口上的模态框：菜单、顶栏、快捷键与欢迎页都经由模型事件弹出它们
            cx.subscribe_in(&model, window, |this, _, event: &ModelEvent, window, cx| match event {
                ModelEvent::OpenSettings(tab) => this.open_settings(*tab, window, cx),
                ModelEvent::OpenSearch => search::open(this.model.clone(), window, cx),
                ModelEvent::FindInChat => {}
                ModelEvent::Notice(text) => kit::info(window, cx, text.clone()),
                ModelEvent::OversizedInstructions { files, threshold_kb } => {
                    open_oversized_instructions_dialog(this.model.clone(), files.clone(), *threshold_kb, window, cx);
                }
                _ => {}
            }),
            // 外观选「跟随系统」时，系统在深浅色之间切换，界面也跟着变
            cx.observe_window_appearance(window, |this, window, cx| {
                let choice = this.model.read(cx).core.config.get().ui.theme.clone();
                if Appearance::parse(&choice) == Appearance::System {
                    theme::apply(Appearance::System, Some(window), cx);
                }
            }),
        ];
        // 启动后直接可以打字
        model.update(cx, |_, cx| cx.emit(ModelEvent::FocusComposer));
        // 窗口装好之后检查当前项目和全局的 AGENTS.md 是否超过 40 KB
        let for_check = model.clone();
        window.defer(cx, move |_, cx| for_check.update(cx, |m, cx| m.check_instructions(cx)));
        Self {
            model,
            sidebar,
            panel,
            chat,
            task_center,
            settings: None,
            settings_open: Rc::new(Cell::new(false)),
            focus: cx.focus_handle(),
            title: SharedString::default(),
            dismissed_warning: None,
            _subs: subs,
        }
    }

    /// 顶栏：左边是左侧栏开关、后退前进、会话搜索和「项目 / 对话」的名字，右边是设置和右侧栏开关。
    fn title_bar(&self, cx: &App) -> TitleBar {
        let model = self.model.clone();
        let m = model.read(cx);
        let (sidebar_open, panel_open) = (m.sidebar_open, m.panel_open);
        let (can_back, can_forward) = (m.can_go_back(), m.can_go_forward());
        // 当前的工作文件夹：Agent 在哪里读写、跑命令，随时看得见
        let (workspace, folder, chat) = (m.workspace.clone(), m.project_label(&m.workspace), m.chat_title());
        let is_workspace = m.workspace_entry(&workspace).is_some_and(|e| e.enabled);
        let full_path = if m.is_global(&workspace) {
            ::djg_l10n::t!("全局任务：没有选项目，在默认文件夹里工作\n{}", kit::tilde(&workspace))
        } else if let Some(summary) = m.workspace_summary(&workspace) {
            summary
        } else {
            workspace.display().to_string()
        };
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        TitleBar::new()
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .items_center()
                    .child(kit::icon_button(
                        "toggle-sidebar",
                        if sidebar_open { IconName::PanelLeftClose } else { IconName::PanelLeftOpen },
                        if sidebar_open {
                            ::djg_l10n::t!("收起左侧栏（⌘B）")
                        } else {
                            ::djg_l10n::t!("展开左侧栏（⌘B）")
                        },
                        {
                            let model = model.clone();
                            move |_, _, cx| model.update(cx, |m, cx| m.toggle_sidebar(cx))
                        },
                    ))
                    .child(
                        kit::icon_button("nav-back", IconName::ArrowLeft, ::djg_l10n::t!("后退（⌘[）"), {
                            let model = model.clone();
                            move |_, _, cx| model.update(cx, |m, cx| m.go_back(cx))
                        })
                        .disabled(!can_back),
                    )
                    .child(
                        kit::icon_button("nav-forward", IconName::ArrowRight, ::djg_l10n::t!("前进（⌘]）"), {
                            let model = model.clone();
                            move |_, _, cx| model.update(cx, |m, cx| m.go_forward(cx))
                        })
                        .disabled(!can_forward),
                    )
                    .child(kit::icon_button(
                        "title-search",
                        IconName::Search,
                        ::djg_l10n::t!("搜索会话（⌘K）"),
                        {
                            let model = model.clone();
                            move |_, _, cx| model.update(cx, |m, cx| m.open_search(cx))
                        },
                    ))
                    .child(
                        h_flex()
                            .min_w_0()
                            .ml_2()
                            .gap_1p5()
                            .items_center()
                            .overflow_hidden()
                            .text_sm()
                            .child(
                                h_flex()
                                    .id("title-folder")
                                    .flex_shrink_0()
                                    .max_w(px(240.))
                                    .gap_1()
                                    .items_center()
                                    .text_color(muted)
                                    .when(is_workspace, |el| {
                                        let m_ws = model.clone();
                                        let p_ws = workspace.clone();
                                        el.cursor_pointer()
                                            .hover(|s| s.text_color(theme.foreground))
                                            .child(Icon::new(IconName::Layers).size_3p5().flex_shrink_0())
                                            .on_click(move |_, window, cx| {
                                                crate::workspace_dialog::open(m_ws.clone(), p_ws.clone(), window, cx)
                                            })
                                    })
                                    .child(div().min_w_0().truncate().child(folder))
                                    .tooltip(move |window, cx| {
                                        gpui_kit::component::tooltip::Tooltip::new(full_path.clone()).build(window, cx)
                                    }),
                            )
                            .child(div().flex_shrink_0().text_color(muted.opacity(0.6)).child("/"))
                            .child(div().min_w_0().truncate().font_semibold().child(chat)),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_1()
                    .pr_3()
                    .items_center()
                    .child(kit::icon_button("title-settings", IconName::Settings, ::djg_l10n::t!("设置（⌘,）"), {
                        let model = model.clone();
                        move |_, _, cx| model.update(cx, |m, cx| m.show_settings(cx))
                    }))
                    .child(kit::icon_button(
                        "toggle-panel",
                        if panel_open { IconName::PanelRightClose } else { IconName::PanelRightOpen },
                        if panel_open {
                            ::djg_l10n::t!("收起右侧栏（⌥⌘B）")
                        } else {
                            ::djg_l10n::t!("展开右侧栏（⌥⌘B）")
                        },
                        move |_, _, cx| model.update(cx, |m, cx| m.toggle_panel(cx)),
                    )),
            )
    }

    /// 弹出设置：一个全局前置的模态框，不占标签。已经开着就只翻到要看的那一页。
    fn open_settings(&mut self, tab: Option<SettingsTab>, window: &mut Window, cx: &mut Context<Self>) {
        let settings =
            self.settings.get_or_insert_with(|| cx.new(|cx| SettingsView::new(self.model.clone(), window, cx)));
        if let Some(tab) = tab {
            settings.update(cx, |settings, cx| settings.select(tab, cx));
        }
        if self.settings_open.replace(true) {
            return;
        }
        let mark = OpenMark(self.settings_open.clone());
        let settings = settings.clone();
        window.open_dialog(cx, move |dialog, window, _| {
            let _ = &mark;
            let settings = settings.clone();
            let viewport = window.viewport_size();
            let width = (f32::from(viewport.width) - SETTINGS_MARGIN.0).clamp(320., SETTINGS_MAX_SIZE.0);
            let height = (f32::from(viewport.height) - SETTINGS_MARGIN.1).clamp(240., SETTINGS_MAX_SIZE.1);
            // 用 content 而不是 child：child 会被套进一个整体滚动的容器，设置自己有左右两栏各自的滚动
            dialog
                .w(px(width))
                .h(px(height))
                .p_0()
                .centered()
                .close_button(false)
                .content(move |content, _, _| content.h_full().child(settings.clone()))
        });
    }
}

/// 指令文件体积的展示：小于 1 MB 时向上保留一位小数，避免刚超 40 KB 却显示成「40 KB」。
fn format_instruction_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        kit::file_size(bytes)
    } else {
        let kb = ((bytes as f64 / 1024.0) * 10.0).ceil() / 10.0;
        format!("{kb:.1} KB")
    }
}

/// 弹窗提醒用户：即将加载的 `AGENTS.md`（或 `CLAUDE.md`）体积超过设定阈值，建议精简优化。
fn open_oversized_instructions_dialog(
    model: Entity<Model>,
    files: Vec<djg_plugins::prompts::OversizedInstruction>,
    threshold_kb: u64,
    window: &mut Window,
    cx: &mut App,
) {
    let open_target = files.first().map(|item| item.path.clone());
    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme();
        let mut list = v_flex().gap_1p5();
        for item in &files {
            let label = if item.is_global {
                ::djg_l10n::t!("全局指令 · {}", kit::tilde(&item.path))
            } else {
                kit::tilde(&item.path)
            };
            list = list.child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_2p5()
                    .py_1p5()
                    .rounded_md()
                    .bg(theme.secondary)
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .child(label),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.warning)
                            .child(format_instruction_size(item.bytes)),
                    ),
            );
        }
        let mut footer = h_flex().gap_2().justify_end();
        if let Some(path) = open_target.clone() {
            let model = model.clone();
            footer = footer.child(Button::new("oversized-agents-open").label(::djg_l10n::t!("打开文件")).on_click(
                move |_, window, cx| {
                    model.update(cx, |m, cx| m.open_file(path.clone(), false, cx));
                    window.close_dialog(cx);
                },
            ));
        }
        footer = footer.child(
            Button::new("oversized-agents-ok")
                .primary()
                .label(::djg_l10n::t!("知道了"))
                .on_click(|_, window, cx| window.close_dialog(cx)),
        );
        dialog
            .title(
                h_flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::TriangleAlert).size_4().flex_shrink_0().text_color(theme.warning))
                    .child(kit::dialog_title(::djg_l10n::t!("AGENTS.md 文件过大"))),
            )
            .w(px(480.))
            .child(
                v_flex()
                    .gap_3()
                    .text_sm()
                    .child(div().text_color(theme.muted_foreground).child(::djg_l10n::t!(
                        "以下指令文件超过 {} KB，会占用大量上下文，且超出上限的部分会被截断。建议精简优化，只保留核心规则，把详细说明拆到单独文件里按需引用。",
                        threshold_kb
                    )))
                    .child(list),
            )
            .footer(footer)
    });
}

/// 窗口放不下两个侧栏加中间的对话时，先让右侧栏、再让左侧栏往里缩（只是这一帧的摆法，记下的宽度不变）。
/// 参数与返回值里，关着的那一侧都是 0。
fn fit_widths(total: f32, left: f32, right: f32) -> (f32, f32) {
    let over = left + right + CHAT_MIN - total;
    if over <= 0. {
        return (left, right);
    }
    let from_right = over.min((right - PANEL_MIN).max(0.));
    let from_left = (over - from_right).min((left - SIDEBAR_MIN).max(0.));
    (left - from_left, right - from_right)
}

/// 中间的对话区这一帧有多宽（逻辑像素）：窗口宽度减去开着的两个侧栏（放不下时它们会缩，见 `fit_widths`）。
pub fn chat_width(window: &Window, model: &Model) -> f32 {
    let total = f32::from(window.viewport_size().width);
    let (left, right) = fit_widths(
        total,
        if model.sidebar_open { model.sidebar_width } else { 0. },
        if model.panel_open { model.panel_width } else { 0. },
    );
    total - left - right
}

/// 拖动左侧栏边缘时挂在鼠标上的东西（不用显示什么）。
#[derive(Clone)]
struct ResizeSidebar;

/// 拖动右侧栏边缘时挂在鼠标上的东西。
#[derive(Clone)]
struct ResizePanel;

/// 拖动条用的空幽灵：拖的时候鼠标上不跟任何东西。
pub(crate) struct NoGhost;

impl Render for NoGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// 侧栏贴窗口一侧的反面那条边上的拖动条：悬停显示一道强调色，拖动时用 `set` 把鼠标横坐标换成宽度，
/// 双击用 `reset` 回到默认宽度。`left_edge` 为真是侧栏的左边缘（右侧栏），否则是右边缘（左侧栏）。
fn resize_handle<T: Clone + 'static>(
    id: &'static str,
    token: T,
    left_edge: bool,
    set: impl Fn(f32, f32, &mut App) + 'static,
    reset: impl Fn(&mut App) + 'static,
    cx: &App,
) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .id(id)
        .group(id)
        .absolute()
        .top_0()
        .bottom_0()
        .flex()
        .cursor_col_resize()
        // 右侧栏左边缘的拖动条跨过边框向左伸出 5px，避免被右侧栏内的原生 WebView 遮住命中区
        .when(left_edge, |this| this.left(px(-5.)).w(px(8.)).justify_center())
        .when(!left_edge, |this| this.right_0().w(px(6.)).justify_end())
        .on_drag(token, |_, _, _, cx| cx.new(|_| NoGhost))
        .on_drag_move::<T>(move |event, window, cx| {
            set(f32::from(event.event.position.x), f32::from(window.viewport_size().width), cx)
        })
        .on_click(move |event, _, cx| {
            if event.standard_click() && event.click_count() >= 2 {
                reset(cx);
            }
        })
        .child(div().h_full().w(px(2.)).group_hover(id, |style| style.bg(theme.primary.opacity(0.5))))
}

impl Shell {
    fn sidebar_handle(&self, cx: &App) -> impl IntoElement {
        let model = self.model.clone();
        resize_handle(
            "sidebar-resize",
            ResizeSidebar,
            false,
            {
                let model = model.clone();
                move |x, total, cx| {
                    // 左侧栏贴着窗口左边，宽度就是鼠标的横坐标；中间的对话和右侧栏的位置要留出来
                    model.update(cx, |m, cx| {
                        let other = if m.panel_open { m.panel_width } else { 0. };
                        m.set_sidebar_width(x.min(total - CHAT_MIN - other), cx)
                    })
                }
            },
            move |cx| model.update(cx, |m, cx| m.set_sidebar_width(SIDEBAR_DEFAULT, cx)),
            cx,
        )
    }

    fn panel_handle(&self, cx: &App) -> impl IntoElement {
        let model = self.model.clone();
        resize_handle(
            "panel-resize",
            ResizePanel,
            true,
            {
                let model = model.clone();
                move |x, total, cx| {
                    // 右侧栏贴着窗口右边，宽度是鼠标到窗口右边的距离；中间的对话至少留 CHAT_MIN
                    model.update(cx, |m, cx| {
                        let other = if m.sidebar_open { m.sidebar_width } else { 0. };
                        m.set_panel_width((total - x).min(total - CHAT_MIN - other), cx)
                    })
                }
            },
            move |cx| model.update(cx, |m, cx| m.set_panel_width(PANEL_DEFAULT, cx)),
            cx,
        )
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (sidebar_open, panel_open, title, sidebar_width, panel_width) = {
            let m = self.model.read(cx);
            let selecting = m.needs_mode_selection();
            (m.sidebar_open && !selecting, m.panel_open && !selecting, m.title(), m.sidebar_width, m.panel_width)
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
        let (left_w, right_w) = fit_widths(
            f32::from(window.viewport_size().width),
            if sidebar_open { sidebar_width } else { 0. },
            if panel_open { panel_width } else { 0. },
        );
        let theme = cx.theme();
        let (background, foreground, border) = (theme.background, theme.foreground, theme.sidebar_border);
        let harness = self.model.read(cx).core.harness.clone();
        let schedules = self.model.read(cx).core.schedules.clone();
        let session_warning = harness.storage_warning();
        let schedule_warning = schedules.storage_error();
        let show_schedule_retry = session_warning.is_none() && schedule_warning.is_some();
        let warning = session_warning.or(schedule_warning);
        if warning.is_none() || self.dismissed_warning.as_deref() != warning.as_deref() {
            self.dismissed_warning = None;
        }
        let shown_warning = warning.filter(|_| self.dismissed_warning.is_none());
        let problematic = harness.problematic_session();
        let this = cx.entity();
        v_flex()
            .size_full()
            .key_context("Shell")
            .track_focus(&self.focus)
            .bg(background)
            .text_color(foreground)
            .child(self.title_bar(cx))
            .when_some(shown_warning, |view, warning| {
                let to_dismiss = warning.clone();
                view.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .items_center()
                        .child(div().flex_1().min_w_0().text_sm().child(warning))
                        .when_some(problematic, |row, (bad_id, bad_title, needs_repair)| {
                            let display_title = djg_core::session::display_title(&bad_title).to_string();
                            let view_model = self.model.clone();
                            let view_id = bad_id.clone();
                            let fork_model = self.model.clone();
                            let fork_id = bad_id.clone();
                            let repair_model = self.model.clone();
                            let repair_id = bad_id.clone();
                            let delete_model = self.model.clone();
                            let delete_id = bad_id;
                            row.child(
                                Button::new("open-unsaved-session")
                                    .small()
                                    .ghost()
                                    .label(::djg_l10n::t!("查看会话"))
                                    .on_click(move |_, _, cx| {
                                        let id = view_id.clone();
                                        view_model.update(cx, |m, cx| m.select(Some(id), cx));
                                    }),
                            )
                            .when(!needs_repair, |row| {
                                row.child(
                                    Button::new("retry-save")
                                        .small()
                                        .label(::djg_l10n::t!("重试保存"))
                                        .on_click(move |_, _, _| harness.retry_session_saves()),
                                )
                            })
                            .child(
                                Button::new("fork-recovery-session")
                                    .small()
                                    .ghost()
                                    .label(::djg_l10n::t!("创建分支"))
                                    .on_click(move |_, window, cx| {
                                        let id = fork_id.clone();
                                        match fork_model.update(cx, |m, cx| m.fork_session(&id, cx)) {
                                            Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("已创建恢复分支。")),
                                            Err(e) => kit::fail(window, cx, e),
                                        }
                                    }),
                            )
                            .child(Button::new("repair-session").small().label(::djg_l10n::t!("自动修复")).on_click(
                                move |_, window, cx| {
                                    let id = repair_id.clone();
                                    match repair_model.update(cx, |m, cx| m.repair_session(&id, cx)) {
                                        Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("会话已修复。")),
                                        Err(e) => kit::fail(window, cx, e),
                                    }
                                },
                            ))
                            .child(
                                Button::new("force-delete-session")
                                    .small()
                                    .danger()
                                    .label(::djg_l10n::t!("强制删除"))
                                    .on_click(move |_, window, cx| {
                                        let id = delete_id.clone();
                                        let model = delete_model.clone();
                                        let title = display_title.clone();
                                        kit::confirm(
                                            window,
                                            cx,
                                            ::djg_l10n::t!("强制删除这个会话？"),
                                            ::djg_l10n::t!(
                                                "「{title}」的本地记录和异常文件会被直接清除，无法恢复。";
                                                title: title
                                            ),
                                            ::djg_l10n::t!("强制删除"),
                                            true,
                                            move |window, cx| {
                                                let id = id.clone();
                                                if let Err(e) =
                                                    model.update(cx, |m, cx| m.force_delete_session(&id, cx))
                                                {
                                                    kit::fail(window, cx, e);
                                                }
                                            },
                                        );
                                    }),
                            )
                        })
                        .when(show_schedule_retry, |row| {
                            let schedules = schedules.clone();
                            row.child(
                                Button::new("retry-schedule-save")
                                    .small()
                                    .label(::djg_l10n::t!("重试保存"))
                                    .on_click(move |_, _, _| schedules.retry_storage()),
                            )
                        })
                        .child(
                            Button::new("dismiss-storage-warning")
                                .icon(IconName::Close)
                                .ghost()
                                .small()
                                .tooltip(::djg_l10n::t!("关闭"))
                                .on_click(move |_, _, cx| {
                                    let dismissed = to_dismiss.clone();
                                    this.update(cx, |shell, cx| {
                                        shell.dismissed_warning = Some(dismissed);
                                        cx.notify();
                                    });
                                }),
                        ),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_stretch()
                    .when(sidebar_open, |this| {
                        this.child(
                            div()
                                .relative()
                                .h_full()
                                .flex_shrink_0()
                                .w(px(left_w))
                                .child(self.sidebar.clone())
                                .child(self.sidebar_handle(cx)),
                        )
                    })
                    .child(div().flex_1().min_w_0().h_full().child(if self.model.read(cx).task_center_open {
                        self.task_center.clone().into_any_element()
                    } else {
                        self.chat.clone().into_any_element()
                    }))
                    .when(panel_open, |this| {
                        this.child(
                            div()
                                .relative()
                                .h_full()
                                .flex_shrink_0()
                                .w(px(right_w))
                                .border_l_1()
                                .border_color(border)
                                .child(self.panel.clone())
                                .child(self.panel_handle(cx)),
                        )
                    }),
            )
    }
}

/// 怎样离开这个窗口。
#[derive(Clone, Copy)]
enum Leave {
    /// 退出应用。
    Quit,
    /// 只关窗口，应用留在后台继续跑定时任务（Dock 里点一下图标就能再打开）。
    Window,
}

/// 有启用的定时任务（且设置里没关）时，关窗口不等于退出。
fn leave_of(model: &Entity<Model>, cx: &App) -> Leave {
    if model.read(cx).stays_in_background() { Leave::Window } else { Leave::Quit }
}

/// 终端里还在跑的命令数。
fn running_commands(cx: &App) -> usize {
    cx.try_global::<DockHandle>().map_or(0, |dock| dock.0.read(cx).running(cx))
}

/// 有任务在运行或有文件没保存时，离开前确认一下；没有就直接离开。
fn confirm_leave(model: &Entity<Model>, leave: Leave, window: &mut Window, cx: &mut App) {
    let unsaved = workbench::unsaved_names(model, cx);
    if unsaved.is_empty() {
        finish_leave(model, leave, window, cx);
        return;
    }
    let title = match unsaved.as_slice() {
        [one] => ::djg_l10n::t!("要保存对「{one}」的修改吗？"; one: one),
        many => ::djg_l10n::t!("有 {} 个文件的修改还没保存", many.len()),
    };
    let message = match unsaved.as_slice() {
        [_] => ::djg_l10n::t!("不保存的话，这些修改会丢失。").to_string(),
        many => ::djg_l10n::t!("{}。不保存的话，这些修改会丢失。", many.join(::djg_l10n::t!("、"))),
    };
    let (save_model, discard_model) = (model.clone(), model.clone());
    workbench::ask_unsaved(
        window,
        cx,
        title,
        message,
        move |window, cx| {
            if workbench::save_everything(&save_model, window, cx) {
                finish_leave(&save_model, leave, window, cx);
            }
        },
        move |window, cx| finish_leave(&discard_model, leave, window, cx),
    );
}

/// 文件的事问完了：退出就再看有没有任务在跑，只关窗口就看终端里有没有命令在跑。
fn finish_leave(model: &Entity<Model>, leave: Leave, window: &mut Window, cx: &mut App) {
    match leave {
        Leave::Quit => confirm_busy(model, window, cx),
        Leave::Window => {
            let commands = running_commands(cx);
            if commands == 0 {
                hide_window(model, window, cx);
                return;
            }
            let model = model.clone();
            kit::confirm(
                window,
                cx,
                ::djg_l10n::t!("关闭窗口？"),
                ::djg_l10n::t!("有 {commands} 个终端里的命令还在运行，关闭窗口会终止它们。应用和定时任务会继续在后台运行。"; commands: commands),
                ::djg_l10n::t!("关闭窗口"),
                true,
                move |window, cx| hide_window(&model, window, cx),
            );
        }
    }
}

/// 只关掉窗口：先记下位置与界面状态；应用与定时任务继续在后台运行。
fn hide_window(model: &Entity<Model>, window: &mut Window, cx: &mut App) {
    remember_window(model, window, cx);
    model.read(cx).save_ui();
    // 编辑器随窗口一起没了：保存的已经落盘，选了「不保存」的修改也一并放弃，再打开时标签不该还标着「未保存」
    let dirty: Vec<PathBuf> = model.read(cx).dirty_files().into_iter().map(|(_, path)| path).collect();
    model.update(cx, |m, cx| {
        for path in &dirty {
            m.set_file_dirty(path, false, cx);
        }
    });
    window.remove_window();
}

/// 文件的事问完了，再看有没有任务在跑。
fn confirm_busy(model: &Entity<Model>, window: &mut Window, cx: &mut App) {
    let tasks = model.read(cx).busy_count();
    let commands = running_commands(cx);
    let message = match (tasks, commands) {
        (0, 0) => {
            cx.quit();
            return;
        }
        (tasks, 0) => {
            ::djg_l10n::t!("还有 {tasks} 个任务正在运行，退出会中断它们，运行中的命令也会被终止。"; tasks: tasks)
        }
        (0, commands) => ::djg_l10n::t!("有 {commands} 个终端里的命令还在运行，退出会终止它们。"; commands: commands),
        (tasks, commands) => {
            ::djg_l10n::t!("还有 {tasks} 个任务正在运行，另有 {commands} 个终端里的命令还在运行，退出会中断并终止它们。"; tasks: tasks, commands: commands)
        }
    };
    kit::confirm(
        window,
        cx,
        ::djg_l10n::t!("退出大结果？"),
        message,
        ::djg_l10n::t!("仍然退出"),
        true,
        |_, cx| cx.quit(),
    );
}

/// 在活动窗口里做点事。动作的处理函数本身就跑在这个窗口的更新里（窗口已经被借走了），
/// 直接再 `window.update` 会失败、什么都不发生，所以推迟到这次更新结束之后再做。
fn in_active_window(cx: &mut App, f: impl FnOnce(&mut Window, &mut App) + 'static) {
    if let Some(window) = cx.active_window() {
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| f(window, cx));
        });
    }
}

/// 菜单里切换外观：记进配置，并立刻换上。
fn set_appearance(next: Appearance, cx: &mut App) {
    let _ = model_of(cx).read(cx).core.config.update(|c| c.ui.theme = next.as_str().to_string());
    if cx.active_window().is_some() {
        in_active_window(cx, move |window, cx| theme::apply(next, Some(window), cx));
    } else {
        theme::apply(next, None, cx);
    }
}

pub(crate) fn model_of(cx: &App) -> Entity<Model> {
    cx.global::<ModelHandle>().0.clone()
}

/// 退出（⌘Q）：有任务在跑或文件没保存就先问一声。
fn quit_with_confirm(cx: &mut App) {
    leave_with_confirm(Leave::Quit, cx);
}

/// 关闭窗口（⌘⇧W、空对话上的 ⌘W）：只有一个窗口。没有定时任务要等时，关了它应用也就结束了；
/// 有的话只是把窗口收起来，应用留在后台。
fn close_window_with_confirm(cx: &mut App) {
    let leave = leave_of(&model_of(cx), cx);
    leave_with_confirm(leave, cx);
}

fn leave_with_confirm(leave: Leave, cx: &mut App) {
    let model = model_of(cx);
    match cx.windows().first().copied() {
        // 可能是从某个动作里调来的，窗口正被借着：推迟到这次更新结束之后再问
        Some(window) => cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, cx| confirm_leave(&model, leave, window, cx));
        }),
        None if matches!(leave, Leave::Quit) => cx.quit(),
        None => {}
    }
}

/// Dock 图标被点了而应用没有窗口（上次只关了窗口、应用留在后台）：把窗口再打开。
pub fn reopen(cx: &mut App) {
    if cx.windows().is_empty()
        && let Some(model) = cx.try_global::<ModelHandle>().map(|handle| handle.0.clone())
    {
        open(model, cx);
    }
}

/// 进程里只做一次的准备：快捷键、动作与菜单。
pub fn install(model: Entity<Model>, cx: &mut App) {
    cx.set_global(ModelHandle(model.clone()));
    workbench::init(cx);
    crate::browserview::install(model.clone(), cx);
    crate::files::bind_keys(cx);

    // 快捷键按 macOS 的习惯定：`secondary-` 在 macOS 是 ⌘，在 Windows、Linux 上是 Ctrl。
    // 终端里要留给 shell 的几个 Ctrl 组合键（Ctrl+K、Ctrl+W、Ctrl+B……）由 `terminalview::bind_keys` 让出来。
    let mut bindings = vec![
        bind("secondary-q", Quit, None, cx),
        bind("secondary-s", SaveFile, None, cx),
        bind("alt-secondary-s", SaveAll, None, cx),
        bind("secondary-w", CloseTab, None, cx),
        bind("secondary-shift-w", CloseWindow, None, cx),
        bind("secondary-shift-t", ReopenTab, None, cx),
        bind("secondary-shift-]", NextTab, None, cx),
        bind("secondary-shift-[", PrevTab, None, cx),
        bind("ctrl-tab", NextTab, None, cx),
        bind("ctrl-shift-tab", PrevTab, None, cx),
        bind("secondary-1", Tab1, None, cx),
        bind("secondary-2", Tab2, None, cx),
        bind("secondary-3", Tab3, None, cx),
        bind("secondary-4", Tab4, None, cx),
        bind("secondary-5", Tab5, None, cx),
        bind("secondary-6", Tab6, None, cx),
        bind("secondary-7", Tab7, None, cx),
        bind("secondary-8", Tab8, None, cx),
        bind("secondary-9", Tab9, None, cx),
        bind("secondary-shift-e", ShowFiles, None, cx),
        bind("ctrl-shift-g", ShowGit, None, cx),
        bind("secondary-shift-i", ShowSession, None, cx),
        bind("secondary-n", NewChat, None, cx),
        bind("secondary-o", OpenFolder, None, cx),
        bind("secondary-,", OpenSettings, None, cx),
        bind("secondary-b", ToggleSidebar, None, cx),
        bind("alt-secondary-b", TogglePanel, None, cx),
        bind("ctrl-`", ToggleTerminal, None, cx),
        bind("ctrl-shift-`", NewTerminal, None, cx),
        bind("secondary-.", StopTask, None, cx),
        bind("secondary-k", OpenSearch, None, cx),
        bind("secondary-f", FindInChat, Some("Shell && !Terminal && !RightPanel"), cx),
        bind("secondary-/", OpenShortcuts, None, cx),
        bind("secondary-[", ChatBack, None, cx),
        bind("secondary-]", ChatForward, None, cx),
        // 输入框自己把 ⌘[ ⌘] 当作缩进；对话的输入框里要留给后退、前进（文件编辑器里仍是缩进）
        bind("secondary-[", ChatBack, Some("Composer > Input"), cx),
        bind("secondary-]", ChatForward, Some("Composer > Input"), cx),
        // 编辑器把 ⌘. / Ctrl+. 绑成了代码操作（当前没接 LSP，会白白吃掉按键），留给停止任务
        bind("secondary-.", StopTask, Some("Input"), cx),
        // Esc 停掉对话里正在跑的任务；终端里的 Esc 归 shell 与全屏程序（vim 等），右侧栏里的 Esc 归编辑器与各个页面，
        // 都不能顺手把对话打断
        bind("escape", GoBack, Some("Shell && !Terminal && !RightPanel"), cx),
    ];
    // 隐藏、最小化是 macOS 应用菜单里的东西；别的系统上这几个键归系统（Ctrl+M、Ctrl+H 在终端里还是回车和退格），⌘J 也只留在 macOS
    if cfg!(target_os = "macos") {
        bindings.extend([
            bind("secondary-m", MinimizeWindow, None, cx),
            bind("secondary-h", Hide, None, cx),
            bind("alt-secondary-h", HideOthers, None, cx),
            bind("secondary-j", ToggleTerminal, None, cx),
        ]);
    }
    cx.bind_keys(bindings);
    terminalview::bind_keys(cx);

    cx.on_action(|_: &Quit, cx| quit_with_confirm(cx));
    cx.on_action(|_: &CloseWindow, cx| close_window_with_confirm(cx));
    // ⌘W：模态框（设置、确认框…）开着就关它；右侧栏开着且有标签就关前台的那个；否则是关窗口
    cx.on_action(|_: &CloseTab, cx| {
        let model = model_of(cx);
        in_active_window(cx, move |window, cx| {
            if window.has_active_dialog(cx) {
                window.close_dialog(cx);
                return;
            }
            let front = {
                let m = model.read(cx);
                if m.panel_open { m.tabs.active_id() } else { None }
            };
            match front {
                Some(id) => workbench::close_tabs(&model, vec![id], window, cx),
                None => close_window_with_confirm(cx),
            }
        });
    });
    cx.on_action(|_: &SaveFile, cx| {
        let model = model_of(cx);
        in_active_window(cx, move |window, cx| workbench::save_active(&model, window, cx));
    });
    cx.on_action(|_: &SaveAll, cx| {
        let model = model_of(cx);
        in_active_window(cx, move |window, cx| workbench::save_all(&model, window, cx));
    });
    cx.on_action(|_: &ReopenTab, cx| model_of(cx).update(cx, |m, cx| m.reopen_tab(cx)));
    cx.on_action(|_: &NextTab, cx| model_of(cx).update(cx, |m, cx| m.cycle_tab(1, cx)));
    cx.on_action(|_: &PrevTab, cx| model_of(cx).update(cx, |m, cx| m.cycle_tab(-1, cx)));
    cx.on_action(|_: &Tab1, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(0, cx)));
    cx.on_action(|_: &Tab2, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(1, cx)));
    cx.on_action(|_: &Tab3, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(2, cx)));
    cx.on_action(|_: &Tab4, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(3, cx)));
    cx.on_action(|_: &Tab5, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(4, cx)));
    cx.on_action(|_: &Tab6, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(5, cx)));
    cx.on_action(|_: &Tab7, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(6, cx)));
    cx.on_action(|_: &Tab8, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(7, cx)));
    // ⌘9 是最后一个标签
    cx.on_action(|_: &Tab9, cx| model_of(cx).update(cx, |m, cx| m.nth_tab(usize::MAX, cx)));
    cx.on_action(|_: &ShowFiles, cx| model_of(cx).update(cx, |m, cx| m.open_page(TabKind::Files, cx)));
    cx.on_action(|_: &ShowGit, cx| model_of(cx).update(cx, |m, cx| m.open_page(TabKind::Git, cx)));
    cx.on_action(|_: &ShowSession, cx| model_of(cx).update(cx, |m, cx| m.toggle_session_info(cx)));
    cx.on_action(|_: &ChatBack, cx| model_of(cx).update(cx, |m, cx| m.go_back(cx)));
    cx.on_action(|_: &ChatForward, cx| model_of(cx).update(cx, |m, cx| m.go_forward(cx)));
    cx.on_action(|_: &OpenSearch, cx| model_of(cx).update(cx, |m, cx| m.open_search(cx)));
    cx.on_action(|_: &FindInChat, cx| model_of(cx).update(cx, |m, cx| m.open_find_in_chat(cx)));
    cx.on_action(|_: &OpenShortcuts, cx| {
        in_active_window(cx, open_shortcuts_dialog);
    });
    cx.on_action(|_: &AppearanceSystem, cx| set_appearance(Appearance::System, cx));
    cx.on_action(|_: &AppearanceLight, cx| set_appearance(Appearance::Light, cx));
    cx.on_action(|_: &AppearanceDark, cx| set_appearance(Appearance::Dark, cx));
    cx.on_action(|_: &MinimizeWindow, cx| in_active_window(cx, |window, _| window.minimize_window()));
    cx.on_action(|_: &ZoomWindow, cx| in_active_window(cx, |window, _| window.zoom_window()));
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &OpenAbout, cx| {
        let model = model_of(cx);
        model.update(cx, |m, cx| m.show_about(cx));
    });
    cx.on_action(|_: &CheckForUpdates, cx| updates::check(cx));
    cx.on_action(|_: &OpenWebsite, cx| cx.open_url(links::SITE));
    cx.on_action(|_: &OpenHelp, cx| cx.open_url(links::HELP));
    cx.on_action(|_: &OpenPrivacy, cx| cx.open_url(links::PRIVACY));
    cx.on_action(|_: &ExportDiagnostics, cx| {
        let model = model_of(cx);
        in_active_window(cx, move |window, cx| crate::diagnostics::open_export(model.clone(), window, cx));
    });
    cx.on_action(|_: &NewChat, cx| {
        let model = model_of(cx);
        model.update(cx, |m, cx| m.new_chat(cx));
    });
    cx.on_action(|_: &OpenFolder, cx| {
        let model = model_of(cx);
        sidebar::pick_project_folder(model, cx);
    });
    cx.on_action(|_: &OpenSettings, cx| {
        let model = model_of(cx);
        model.update(cx, |m, cx| m.show_settings(cx));
    });
    cx.on_action(|_: &ToggleSidebar, cx| {
        let model = model_of(cx);
        model.update(cx, |m, cx| m.toggle_sidebar(cx));
    });
    cx.on_action(|_: &TogglePanel, cx| model_of(cx).update(cx, |m, cx| m.toggle_panel(cx)));
    cx.on_action(|_: &ToggleTerminal, cx| model_of(cx).update(cx, |m, cx| m.toggle_terminal(cx)));
    cx.on_action(|_: &NewTerminal, cx| {
        model_of(cx).update(cx, |m, cx| {
            let dir = m.workspace.clone();
            m.open_terminal_at(dir, cx)
        })
    });
    cx.on_action(|_: &StopTask, cx| {
        let model = model_of(cx);
        model.update(cx, |m, cx| m.interrupt(cx));
    });
    // Esc：对话里有任务在跑就停掉它（模态框开着时 Esc 归模态框，关的是它）
    cx.on_action(|_: &GoBack, cx| {
        let model = model_of(cx);
        model.update(cx, |m, cx| {
            if m.current_busy() {
                m.interrupt(cx);
            }
        });
    });

    install_menus(cx);

    // 真正退出前：记下窗口的位置与大小，中断还在跑的会话，终止它们的后台任务
    let quit_model = model.clone();
    cx.on_app_quit(move |cx| {
        if let Some(window) = cx.windows().first().copied() {
            let _ = window.update(cx, |_, window, cx| remember_window(&quit_model, window, cx));
        }
        quit_model.read(cx).save_ui();
        quit_model.read(cx).shutdown();
        async {}
    })
    .detach();
    // 最后一个窗口关了，应用也结束；有定时任务要等着到点时，窗口只是收起来，应用留在后台
    let closed_model = model.clone();
    cx.on_window_closed(move |cx, _| {
        if !cx.windows().is_empty() {
            return;
        }
        // 终端和原生 WebView 跟着窗口一起释放，不留在后台指向已销毁的窗口
        if cx.has_global::<DockHandle>() {
            cx.remove_global::<DockHandle>();
        }
        workbench::detach_browsers(cx);
        closed_model.update(cx, |m, _| m.trim_views(false));
        if !closed_model.read(cx).stays_in_background() {
            cx.quit();
        }
    })
    .detach();

    // 开启「防止电脑休眠」（默认开启）或存在进行中的 /sleep 倒计时时，阻止系统空闲休眠；
    // 否则在有任务或定时任务活跃时仍阻止 App Nap 限速。窗口关了以后任务照样要跑，所以守着它的不能是窗口里的东西。
    let activity = Rc::new(RefCell::new(Activity::default()));
    let refresh = |model: &Entity<Model>, activity: &RefCell<Activity>, cx: &App| {
        let m = model.read(cx);
        let prevent_sleep = m.core.config.get().ui.prevent_sleep;
        let active = m.has_activity() || m.core.schedules.has_active();
        let mode = if prevent_sleep || m.has_sleeping() {
            ActivityMode::PreventSleep
        } else if active {
            ActivityMode::KeepResponsive
        } else {
            ActivityMode::Off
        };
        activity.borrow_mut().set(mode);
    };
    refresh(&model, &activity, cx);
    cx.observe(&model, move |model, cx| refresh(&model, &activity, cx)).detach();

    // 应用靠定时任务留在后台、窗口都关了，而任务已经没有要等的了（一次性的跑完、被停用…）：别留一个看不见的空壳
    let watched = model.clone();
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(std::time::Duration::from_secs(30)).await;
            let idle = watched.update(cx, |m, cx| {
                m.core.harness.retry_session_saves();
                if m.core.schedules.storage_error().is_some() {
                    m.core.schedules.retry_storage();
                }
                m.core.harness.release_idle_sessions();
                cx.windows().is_empty() && !m.stays_in_background()
            });
            if idle {
                cx.update(|cx| cx.quit());
            }
        }
    })
    .detach();
}

fn open_shortcuts_dialog(window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    window.open_dialog(cx, move |dialog, _, _| {
        dialog.w(px(480.)).title(::djg_l10n::t!("快捷键一览")).content(move |content, _, cx| {
            let theme = cx.theme();
            let groups: [(&'static str, Vec<(&'static str, &'static str)>); 3] = [
                (
                    ::djg_l10n::t!("对话与导航"),
                    vec![
                        (::djg_l10n::shortcut("⌘N"), ::djg_l10n::t!("新建对话")),
                        (::djg_l10n::shortcut("⌘K"), ::djg_l10n::t!("搜索会话")),
                        (::djg_l10n::shortcut("⌘."), ::djg_l10n::t!("停止当前任务")),
                        (::djg_l10n::shortcut("⌘[ / ⌘]"), ::djg_l10n::t!("后退 / 前进对话")),
                        (::djg_l10n::shortcut("⌘B"), ::djg_l10n::t!("显示 / 隐藏侧边栏")),
                        (::djg_l10n::shortcut("⌥⌘B"), ::djg_l10n::t!("显示 / 隐藏右侧面板")),
                    ],
                ),
                (
                    ::djg_l10n::t!("文件、终端与标签"),
                    vec![
                        (::djg_l10n::shortcut("⌘O"), ::djg_l10n::t!("打开项目文件夹")),
                        (::djg_l10n::shortcut("⌘S"), ::djg_l10n::t!("保存当前文件")),
                        (::djg_l10n::shortcut("⌘⇧E"), ::djg_l10n::t!("文件树")),
                        ("Ctrl+Shift+G", ::djg_l10n::t!("Git 面板")),
                        (::djg_l10n::shortcut("⌘⇧I"), ::djg_l10n::t!("会话信息")),
                        (
                            if cfg!(target_os = "macos") { "⌘J / Ctrl+`" } else { "Ctrl+`" },
                            ::djg_l10n::t!("显示 / 隐藏终端"),
                        ),
                        (::djg_l10n::shortcut("⌘W"), ::djg_l10n::t!("关闭当前标签")),
                        (::djg_l10n::shortcut("⌘1–9"), ::djg_l10n::t!("切换到第 N 个标签")),
                    ],
                ),
                (
                    ::djg_l10n::t!("审批与设置"),
                    vec![
                        ("Y / Enter", ::djg_l10n::t!("允许一次")),
                        ("S", ::djg_l10n::t!("本会话允许")),
                        ("N / Esc", ::djg_l10n::t!("拒绝操作")),
                        (::djg_l10n::shortcut("⌘,"), ::djg_l10n::t!("打开设置")),
                        (::djg_l10n::shortcut("⌘/"), ::djg_l10n::t!("快捷键一览")),
                    ],
                ),
            ];
            let body = v_flex().max_h(px(520.)).overflow_y_scrollbar().gap_4().children(groups.iter().map(
                |(title, items)| {
                    v_flex()
                        .gap_1p5()
                        .child(div().text_xs().font_semibold().text_color(theme.muted_foreground).child(*title))
                        .children(items.iter().map(|(key, label)| {
                            h_flex()
                                .items_center()
                                .justify_between()
                                .py_1()
                                .border_b_1()
                                .border_color(theme.border.opacity(0.4))
                                .child(div().text_sm().child(*label))
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded(px(6.))
                                        .bg(theme.muted)
                                        .font_family(theme.mono_font_family.clone())
                                        .text_xs()
                                        .child(*key),
                                )
                        }))
                },
            ));
            content.child(body)
        })
    });
}

const DEFAULT_SIZE: (f32, f32) = (1280., 820.);
const MIN_SIZE: (f32, f32) = (900., 560.);

/// 上次退出时窗口的样子；没有记录，或者记下的位置在主屏上已经够不着了（换了分辨率、拔了显示器）时，
/// 退回居中的默认大小。窗口位置是相对所在屏幕的，而启动时窗口总是先出现在主屏，所以只对照主屏。
fn restored_bounds(model: &Entity<Model>, cx: &App) -> WindowBounds {
    let default = WindowBounds::centered(None, size(px(DEFAULT_SIZE.0), px(DEFAULT_SIZE.1)), cx);
    let Some(saved) = model.read(cx).core.config.get().ui.window else { return default };
    let bounds = Bounds {
        origin: point(px(saved.x as f32), px(saved.y as f32)),
        size: size(px((saved.width as f32).max(MIN_SIZE.0)), px((saved.height as f32).max(MIN_SIZE.1))),
    };
    // 标题栏左侧要落在主屏里，不然拖不动也点不到
    let reachable = cx.primary_display().is_some_and(|display| {
        display.bounds().contains(&point(bounds.origin.x + px(120.), bounds.origin.y + px(20.)))
    });
    if reachable { WindowBounds::Windowed(bounds) } else { default }
}

/// 把窗口的位置与大小记进配置，下次启动照样摆好。位置是相对所在屏幕记的，所以只记主屏上的窗口；
/// 和已记的一样就不写文件，免得每次退出都改写一遍配置。
fn remember_window(model: &Entity<Model>, window: &Window, cx: &App) {
    let on_primary = matches!(
        (window.display(cx), cx.primary_display()),
        (Some(here), Some(primary)) if here.id() == primary.id()
    );
    if !on_primary {
        return;
    }
    // 全屏时记下的是还原后的窗口，下次启动不必是全屏
    let (WindowBounds::Windowed(bounds) | WindowBounds::Maximized(bounds) | WindowBounds::Fullscreen(bounds)) =
        window.window_bounds();
    let state = djg_plugins::config::WindowState {
        x: f32::from(bounds.origin.x).round() as i32,
        y: f32::from(bounds.origin.y).round() as i32,
        width: f32::from(bounds.size.width).round() as u32,
        height: f32::from(bounds.size.height).round() as u32,
    };
    let config = &model.read(cx).core.config;
    if config.get().ui.window == Some(state) {
        return;
    }
    if let Err(e) = config.update(|c| c.ui.window = Some(state)) {
        log::warn!("保存窗口位置失败：{e}");
    }
}

/// 打开主窗口。
pub fn open(model: Entity<Model>, cx: &mut App) {
    let options = WindowOptions {
        window_bounds: Some(restored_bounds(&model, cx)),
        window_min_size: Some(size(px(MIN_SIZE.0), px(MIN_SIZE.1))),
        app_id: Some("dajieguo".into()),
        ..TitleBar::window_options()
    };
    let appearance = Appearance::parse(&model.read(cx).core.config.get().ui.theme);
    let for_shell = model.clone();
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        theme::apply(appearance, Some(window), cx);
        for_shell.update(cx, |model, _| model.show_active());
        // 点红色关闭按钮：有任务在跑就问一声
        window.on_window_should_close(cx, move |window, cx| {
            // 窗口一关应用就可能结束，到退出那一步窗口已经没了，所以关窗时就要记
            remember_window(&model, window, cx);
            model.read(cx).save_ui();
            let leave = leave_of(&model, cx);
            // 只关窗口时，任务继续在后台跑，用不着问；退出才要问有没有任务在跑
            let quiet = match leave {
                Leave::Quit => model.read(cx).busy_count() == 0 && running_commands(cx) == 0,
                Leave::Window => running_commands(cx) == 0,
            };
            if quiet && workbench::unsaved_names(&model, cx).is_empty() {
                return true;
            }
            confirm_leave(&model, leave, window, cx);
            false
        });
        cx.new(|cx| Shell::new(for_shell, window, cx))
    });
    cx.spawn(async move |cx| match opened.await {
        Ok(_) => {
            cx.update(|cx| cx.activate(true));
        }
        Err(e) => log::error!("打不开窗口：{e}"),
    })
    .detach();
}

/// 应用菜单（Dock 栏、「帮助」菜单）。换语言之后要重新设一遍，菜单上的字才会跟着换。
pub fn install_menus(cx: &mut App) {
    cx.set_menus(vec![
        Menu::new(djg_l10n::app_name()).items([
            MenuItem::action(::djg_l10n::t!("关于大结果"), OpenAbout),
            MenuItem::action(::djg_l10n::t!("检查更新…"), CheckForUpdates),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("设置…"), OpenSettings),
            MenuItem::separator(),
            MenuItem::os_submenu(::djg_l10n::t!("服务"), SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("隐藏大结果"), Hide),
            MenuItem::action(::djg_l10n::t!("隐藏其他"), HideOthers),
            MenuItem::action(::djg_l10n::t!("全部显示"), ShowAll),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("退出大结果"), Quit),
        ]),
        Menu::new(::djg_l10n::t!("文件")).items([
            MenuItem::action(::djg_l10n::t!("新对话"), NewChat),
            MenuItem::action(::djg_l10n::t!("打开文件夹…"), OpenFolder),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("保存"), SaveFile),
            MenuItem::action(::djg_l10n::t!("全部保存"), SaveAll),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("关闭标签"), CloseTab),
            MenuItem::action(::djg_l10n::t!("重新打开已关闭的标签"), ReopenTab),
            MenuItem::action(::djg_l10n::t!("关闭窗口"), CloseWindow),
        ]),
        Menu::new(::djg_l10n::t!("编辑")).items([
            MenuItem::os_action(::djg_l10n::t!("撤销"), text::Undo, OsAction::Undo),
            MenuItem::os_action(::djg_l10n::t!("重做"), text::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action(::djg_l10n::t!("剪切"), text::Cut, OsAction::Cut),
            MenuItem::os_action(::djg_l10n::t!("拷贝"), text::Copy, OsAction::Copy),
            MenuItem::os_action(::djg_l10n::t!("粘贴"), text::Paste, OsAction::Paste),
            MenuItem::os_action(::djg_l10n::t!("全选"), text::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new(::djg_l10n::t!("视图")).items([
            MenuItem::action(::djg_l10n::t!("显示或隐藏左侧栏"), ToggleSidebar),
            MenuItem::action(::djg_l10n::t!("显示或隐藏右侧栏"), TogglePanel),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("右侧栏：文件"), ShowFiles),
            MenuItem::action(::djg_l10n::t!("右侧栏：Git"), ShowGit),
            MenuItem::action(::djg_l10n::t!("会话信息"), ShowSession),
            MenuItem::action(::djg_l10n::t!("右侧栏：终端"), ToggleTerminal),
            MenuItem::action(::djg_l10n::t!("右侧栏：新建终端"), NewTerminal),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("下一个标签"), NextTab),
            MenuItem::action(::djg_l10n::t!("上一个标签"), PrevTab),
            MenuItem::separator(),
            MenuItem::submenu(Menu::new(::djg_l10n::t!("外观")).items([
                MenuItem::action(::djg_l10n::t!("跟随系统"), AppearanceSystem),
                MenuItem::action(::djg_l10n::t!("浅色"), AppearanceLight),
                MenuItem::action(::djg_l10n::t!("深色"), AppearanceDark),
            ])),
        ]),
        Menu::new(::djg_l10n::t!("会话")).items([
            MenuItem::action(::djg_l10n::t!("搜索会话…"), OpenSearch),
            MenuItem::action(::djg_l10n::t!("后退"), ChatBack),
            MenuItem::action(::djg_l10n::t!("前进"), ChatForward),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("停止当前任务"), StopTask),
        ]),
        Menu::new(::djg_l10n::t!("窗口")).items([
            MenuItem::action(::djg_l10n::t!("最小化"), MinimizeWindow),
            MenuItem::action(::djg_l10n::t!("缩放"), ZoomWindow),
        ]),
        Menu::new(::djg_l10n::t!("帮助")).items([
            MenuItem::action(::djg_l10n::t!("使用指南"), OpenHelp),
            MenuItem::action(::djg_l10n::t!("大结果官网"), OpenWebsite),
            MenuItem::action(::djg_l10n::t!("隐私说明"), OpenPrivacy),
            MenuItem::separator(),
            MenuItem::action(::djg_l10n::t!("导出诊断包…"), ExportDiagnostics),
        ]),
    ]);
}

#[cfg(test)]
mod tests {
    use std::fs;

    use djg_plugins::prompts::INSTRUCTION_WARN_BYTES;
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext};

    // 不能 `use super::*`：它会把 gpui 的 `test` 属性带进来，盖掉标准库的 `#[test]`
    use super::{Shell, fit_widths, format_instruction_size};
    use crate::model::{CHAT_MIN, Model, PANEL_MIN, SIDEBAR_MIN};
    use crate::testkit::{boot, dialog_open, draw, open as open_window};

    #[test]
    fn 放得下就按记下的宽度摆() {
        assert_eq!(fit_widths(1280., 272., 420.), (272., 420.));
        assert_eq!(fit_widths(1280., 0., 0.), (0., 0.));
        // 刚好放下
        assert_eq!(fit_widths(272. + 420. + CHAT_MIN, 272., 420.), (272., 420.));
    }

    #[test]
    fn 放不下先缩右侧栏再缩左侧栏() {
        // 超出 100：右侧栏有 140 可让，全由它出
        assert_eq!(fit_widths(272. + 420. + CHAT_MIN - 100., 272., 420.), (272., 320.));
        // 超出 212：右侧栏让出 140 到底（PANEL_MIN），剩下的 72 左侧栏只能让 52（到 SIDEBAR_MIN），再不够就不管了
        assert_eq!(fit_widths(900., 272., 420.), (SIDEBAR_MIN, PANEL_MIN));
        // 只开着一侧：缩到最小为止
        assert_eq!(fit_widths(600., 0., 420.), (0., PANEL_MIN));
        assert_eq!(fit_widths(600., 272., 0.), (SIDEBAR_MIN, 0.));
    }

    #[test]
    fn 指令文件大小向上保留一位小数() {
        assert_eq!(format_instruction_size(INSTRUCTION_WARN_BYTES + 1), "40.1 KB");
        assert_eq!(format_instruction_size(50 * 1024), "50.0 KB");
        assert_eq!(format_instruction_size(2 * 1024 * 1024), "2.0 MB");
    }

    #[gpui_kit::test]
    fn 超过40kb的agents_md弹窗提醒且不重复打扰(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        let root = std::env::temp_dir().join(format!("djg-shell-{}", djg_core::new_id()));
        let small_dir = root.join("small");
        let big_dir = root.join("big");
        fs::create_dir_all(&small_dir).unwrap();
        fs::create_dir_all(&big_dir).unwrap();
        fs::write(small_dir.join("AGENTS.md"), vec![b's'; INSTRUCTION_WARN_BYTES as usize]).unwrap();
        let big_file = big_dir.join("AGENTS.md");
        fs::write(&big_file, vec![b'b'; INSTRUCTION_WARN_BYTES as usize + 256]).unwrap();

        cx.update(gpui_kit::init);
        cx.update(crate::workbench::init);
        let model = cx.new(|cx| Model::new(core, cx));
        model.update(cx, |m, cx| m.browse_project(small_dir.clone(), cx));

        let m = model.clone();
        let (window, _) = open_window(cx, move |window, cx| cx.new(|cx| Shell::new(m, window, cx)));
        draw(cx, window);
        cx.run_until_parked();
        assert!(!dialog_open(cx, window), "40 KB 以内的 AGENTS.md 不应弹窗");

        // 切到超过 40 KB 的项目：弹窗提醒
        model.update(cx, |m, cx| m.browse_project(big_dir.clone(), cx));
        cx.run_until_parked();
        assert!(dialog_open(cx, window), "超过 40 KB 的 AGENTS.md 应该弹窗提醒");
        draw(cx, window);

        // 关闭弹窗后，切走再切回同一项目，不再重复弹窗
        cx.update_window(window, |_, window, cx| window.close_dialog(cx)).unwrap();
        cx.run_until_parked();
        assert!(!dialog_open(cx, window));
        model.update(cx, |m, cx| m.browse_project(small_dir.clone(), cx));
        model.update(cx, |m, cx| m.browse_project(big_dir.clone(), cx));
        cx.run_until_parked();
        assert!(!dialog_open(cx, window), "同一次运行里不应重复弹窗");

        // 优化回 40 KB 以内，之后再次超过 40 KB，会重新弹窗
        fs::write(&big_file, vec![b'b'; 1024]).unwrap();
        model.update(cx, |m, cx| m.check_instructions(cx));
        cx.run_until_parked();
        assert!(!dialog_open(cx, window));

        fs::write(&big_file, vec![b'b'; INSTRUCTION_WARN_BYTES as usize + 512]).unwrap();
        model.update(cx, |m, cx| m.check_instructions(cx));
        cx.run_until_parked();
        assert!(dialog_open(cx, window), "再次超过 40 KB 应该重新提醒");

        let _ = fs::remove_dir_all(&root);
    }
}
