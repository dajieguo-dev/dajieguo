//! 右侧栏：顶上一排标签，下面是前台标签的内容（文件树、Git、文件、Diff、终端）。
//! 一个标签都没有时，显示「打开新标签」的入口页。

use std::collections::HashSet;

use gpui_kit::component::ActiveTheme;

use crate::files::FilesPanel;
use crate::gitpanel::GitPanel;
use crate::model::Model;
use crate::prelude::*;
use crate::project::Project;
use crate::tabs::{TabId, TabKind};
use crate::tabstrip::TabStrip;
use crate::terminaldock::TerminalDock;
use crate::workbench;

/// 「新标签」里能打开的东西：「+」的菜单和空白入口页用同一份。
#[derive(Clone, Copy)]
pub enum Entry {
    SideQuestion,
    Browser,
    Files,
    Git,
    CostCenter,
    Terminal,
    OpenFile,
}

impl Entry {
    pub const ALL: [Entry; 7] = [
        Entry::SideQuestion,
        Entry::Browser,
        Entry::Files,
        Entry::Git,
        Entry::CostCenter,
        Entry::Terminal,
        Entry::OpenFile,
    ];

    pub const WORK: [Entry; 5] =
        [Entry::Files, Entry::Browser, Entry::CostCenter, Entry::SideQuestion, Entry::OpenFile];

    pub fn for_mode(is_work: bool) -> &'static [Entry] {
        if is_work { &Self::WORK } else { &Self::ALL }
    }

    pub fn label(self) -> &'static str {
        match self {
            Entry::SideQuestion => ::djg_l10n::t!("新建旁白提问"),
            Entry::Browser => ::djg_l10n::t!("浏览器"),
            Entry::Files => ::djg_l10n::t!("文件"),
            Entry::Git => "Git",
            Entry::CostCenter => ::djg_l10n::t!("成本与效率"),
            Entry::Terminal => ::djg_l10n::t!("终端"),
            Entry::OpenFile => ::djg_l10n::t!("打开文件…"),
        }
    }

    pub fn label_for_mode(self, is_work: bool) -> &'static str {
        if is_work && matches!(self, Entry::CostCenter) { ::djg_l10n::t!("费用与预算") } else { self.label() }
    }

    pub fn icon(self) -> IconName {
        match self {
            Entry::SideQuestion => IconName::MessageSquarePlus,
            Entry::Browser => IconName::Globe,
            Entry::Files => IconName::FolderTree,
            Entry::Git => IconName::GitBranch,
            Entry::CostCenter => IconName::Gauge,
            Entry::Terminal => IconName::SquareTerminal,
            Entry::OpenFile => IconName::FileText,
        }
    }

    /// 入口页上显示的快捷键提示。
    fn shortcut(self) -> &'static str {
        djg_l10n::shortcut(match self {
            Entry::SideQuestion => "",
            Entry::Browser => "",
            Entry::Files => "⌘⇧E",
            Entry::Git => "⌃⇧G",
            Entry::CostCenter => "",
            Entry::Terminal => "⌃`",
            Entry::OpenFile => "",
        })
    }

    pub fn run(self, model: &Entity<Model>, cx: &mut App) {
        match self {
            Entry::SideQuestion => model.update(cx, |m, cx| m.open_side_question(cx)),
            Entry::Browser => {
                model.update(cx, |m, cx| {
                    m.open_browser(None, cx);
                });
            }
            Entry::Files => model.update(cx, |m, cx| m.open_page(TabKind::Files, cx)),
            Entry::Git => model.update(cx, |m, cx| m.open_page(TabKind::Git, cx)),
            Entry::CostCenter => model.update(cx, |m, cx| m.open_page(TabKind::CostCenter, cx)),
            Entry::Terminal => model.update(cx, |m, cx| {
                let dir = m.workspace.clone();
                m.open_terminal_at(dir, cx)
            }),
            Entry::OpenFile => open_file_dialog(model.clone(), cx),
        }
    }
}

/// 弹出系统的选文件对话框，选中的文件在右侧栏里各开一个标签。
fn open_file_dialog(model: Entity<Model>, cx: &mut App) {
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: true,
        prompt: Some(::djg_l10n::t!("选择要打开的文件").into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(paths))) = picked.await {
            model.update(cx, |m, cx| {
                for path in paths {
                    m.open_file(path, false, cx);
                }
            });
        }
    })
    .detach();
}

pub struct RightPanel {
    model: Entity<Model>,
    project: Entity<Project>,
    files: Entity<FilesPanel>,
    git: Entity<GitPanel>,
    dock: Entity<TerminalDock>,
    strip: Entity<TabStrip>,
    _observe: Subscription,
}

impl RightPanel {
    pub fn new(
        model: Entity<Model>,
        project: Entity<Project>,
        dock: Entity<TerminalDock>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let files = cx.new(|cx| FilesPanel::new(model.clone(), project.clone(), cx));
        let git = cx.new(|cx| GitPanel::new(model.clone(), project.clone(), window, cx));
        let strip = cx.new(|cx| TabStrip::new(model.clone(), dock.clone(), cx));
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        Self { model, project, files, git, dock, strip, _observe: observe }
    }

    /// 一个标签都没有时的入口页。
    fn launcher(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let model = self.model.clone();
        let is_work = model.read(cx).is_work_mode();
        let rows = Entry::for_mode(is_work).iter().copied().enumerate().map(|(ix, entry)| {
            let model = model.clone();
            h_flex()
                .id(("launch", ix))
                .w_full()
                .h(px(32.))
                .px_3()
                .gap_2()
                .items_center()
                .rounded(px(8.))
                .cursor_pointer()
                .hover(|style| style.bg(theme.accent))
                .on_click(move |_, _, cx| entry.run(&model, cx))
                .child(Icon::new(entry.icon()).size_4().flex_shrink_0().text_color(theme.muted_foreground))
                .child(div().flex_1().min_w_0().truncate().text_sm().child(entry.label_for_mode(is_work)))
                .child(div().text_xs().text_color(theme.muted_foreground).child(entry.shortcut()))
        });
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(280.))
                    .p_4()
                    .gap_0p5()
                    .child(
                        div()
                            .px_3()
                            .pb_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(::djg_l10n::t!("打开一个新标签")),
                    )
                    .children(rows),
            )
            .into_any_element()
    }
}

impl Render for RightPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 关掉了的标签，它的内容视图也一并丢掉
        let live: HashSet<TabId> = self.model.read(cx).tabs.list().iter().map(|t| t.id).collect();
        workbench::prune(&live, cx);
        let front = self.model.read(cx).tabs.active().map(|t| (t.id, t.kind.clone()));
        let content = match front {
            None => self.launcher(cx),
            Some((_, TabKind::Files)) => self.files.clone().into_any_element(),
            Some((_, TabKind::Git)) => self.git.clone().into_any_element(),
            Some((id, TabKind::File(path))) => {
                workbench::file_view(&self.model, &self.project, id, &path, window, cx).into_any_element()
            }
            Some((id, TabKind::Attachment(target))) => {
                workbench::attachment_view(&self.model, id, &target, window, cx).into_any_element()
            }
            Some((id, TabKind::Diff(target))) => {
                workbench::diff_view(&self.model, &self.project, id, &target, cx).into_any_element()
            }
            Some((_, TabKind::Terminal(_))) => self.dock.clone().into_any_element(),
            Some((id, TabKind::Browser(number))) => {
                workbench::browser_view(&self.model, id, number, window, cx).into_any_element()
            }
            Some((id, TabKind::SideQuestion(_))) => {
                workbench::side_question_view(&self.model, id, window, cx).into_any_element()
            }
            Some((_, TabKind::CostCenter)) => workbench::cost_center_view(&self.model, cx).into_any_element(),
            Some((_, TabKind::NetworkMonitor)) => {
                workbench::network_monitor_view(&self.model, window, cx).into_any_element()
            }
            Some((_, TabKind::HarnessMonitor)) => workbench::harness_monitor_view(&self.model, cx).into_any_element(),
            Some((_, TabKind::Deliverables)) => workbench::deliverables_view(&self.model, cx).into_any_element(),
        };
        let theme = cx.theme();
        v_flex()
            .id("right-panel")
            .key_context("RightPanel")
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.strip.clone())
            // 内容页自己用 flex_1 撑满（文件树的虚拟列表要有确定的高度），所以这一层得是 flex 容器
            .child(v_flex().flex_1().min_h_0().w_full().min_w_0().child(content))
    }
}
