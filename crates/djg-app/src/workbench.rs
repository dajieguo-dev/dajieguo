//! 右侧栏里跨标签的事：各标签的视图、保存，以及关闭标签前先问一声。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::browserview::BrowserView;
use crate::cost_center::CostCenter;
use crate::deliverables::DeliverablesPanel;
use crate::diffview::DiffView;
use crate::editor::{AttachmentView, FileView};
use crate::harness_monitor::HarnessMonitor;
use crate::kit;
use crate::model::{Model, file_name};
use crate::network_monitor::NetworkMonitor;
use crate::prelude::*;
use crate::project::Project;
use crate::side_question::SideQuestionView;
use crate::tabs::{AttachmentTarget, DiffTarget, TabId, TabKind};
use crate::terminaldock::DockHandle;

/// 每个标签对应的内容视图。标签关了才丢，所以切走再切回来编辑状态都还在。
#[derive(Default)]
pub struct Views {
    files: HashMap<TabId, Entity<FileView>>,
    attachments: HashMap<TabId, Entity<AttachmentView>>,
    diffs: HashMap<TabId, Entity<DiffView>>,
    side_questions: HashMap<TabId, Entity<SideQuestionView>>,
    browsers: HashMap<TabId, Entity<BrowserView>>,
    cost_center: Option<Entity<CostCenter>>,
    network_monitor: Option<Entity<NetworkMonitor>>,
    harness_monitor: Option<Entity<HarnessMonitor>>,
    deliverables: Option<Entity<DeliverablesPanel>>,
}

impl Global for Views {}

pub fn init(cx: &mut App) {
    cx.set_global(Views::default());
}

/// 这个文件标签的视图；还没有就建一个。
pub fn file_view(
    model: &Entity<Model>,
    project: &Entity<Project>,
    id: TabId,
    path: &Path,
    window: &mut Window,
    cx: &mut App,
) -> Entity<FileView> {
    if let Some(view) = cx.global::<Views>().files.get(&id) {
        return view.clone();
    }
    let (model, project, path) = (model.clone(), project.clone(), path.to_path_buf());
    let view = cx.new(|cx| FileView::new(model, project, path, window, cx));
    cx.global_mut::<Views>().files.insert(id, view.clone());
    view
}

/// 这个消息附件标签的视图；还没有就建一个。
pub fn attachment_view(
    model: &Entity<Model>,
    id: TabId,
    target: &AttachmentTarget,
    window: &mut Window,
    cx: &mut App,
) -> Entity<AttachmentView> {
    if let Some(view) = cx.global::<Views>().attachments.get(&id) {
        return view.clone();
    }
    let content = model.update(cx, |m, _| m.pending_attachments.remove(target));
    let name = target.name.clone();
    let view = cx.new(|cx| AttachmentView::new(name, content, window, cx));
    cx.global_mut::<Views>().attachments.insert(id, view.clone());
    view
}

/// 这个 Diff 标签的视图；还没有就建一个。
pub fn diff_view(
    model: &Entity<Model>,
    project: &Entity<Project>,
    id: TabId,
    target: &DiffTarget,
    cx: &mut App,
) -> Entity<DiffView> {
    if let Some(view) = cx.global::<Views>().diffs.get(&id) {
        return view.clone();
    }
    let (model, project, target) = (model.clone(), project.clone(), target.clone());
    let view = cx.new(|cx| DiffView::new(model, project, target, cx));
    cx.global_mut::<Views>().diffs.insert(id, view.clone());
    view
}

/// 只读查询已创建的旁白提问视图，不触发新建。
pub fn existing_side_question_view(id: TabId, cx: &App) -> Option<Entity<SideQuestionView>> {
    cx.global::<Views>().side_questions.get(&id).cloned()
}

/// 这个旁白提问标签的视图；还没有就建一个。
pub fn side_question_view(
    model: &Entity<Model>,
    id: TabId,
    window: &mut Window,
    cx: &mut App,
) -> Entity<SideQuestionView> {
    if let Some(view) = cx.global::<Views>().side_questions.get(&id) {
        return view.clone();
    }
    let model = model.clone();
    let view = cx.new(|cx| SideQuestionView::new(model, window, cx));
    cx.global_mut::<Views>().side_questions.insert(id, view.clone());
    view
}

/// 这个内置浏览器标签的视图；还没有就建一个。
pub fn browser_view(
    model: &Entity<Model>,
    id: TabId,
    number: u64,
    window: &mut Window,
    cx: &mut App,
) -> Entity<BrowserView> {
    if let Some(view) = cx.global::<Views>().browsers.get(&id) {
        return view.clone();
    }
    let initial_url = model.update(cx, |m, _| m.pending_browser_urls.remove(&number));
    let model = model.clone();
    let view = cx.new(|cx| BrowserView::new(model, id, number, initial_url, window, cx));
    cx.global_mut::<Views>().browsers.insert(id, view.clone());
    view
}

/// 已创建的浏览器标签视图（不存在时不新建）。
pub fn browser_entity(id: TabId, cx: &App) -> Option<Entity<BrowserView>> {
    cx.try_global::<Views>()?.browsers.get(&id).cloned()
}

/// 所有已创建的浏览器标签视图。
pub fn all_browsers(cx: &App) -> Vec<(TabId, Entity<BrowserView>)> {
    cx.try_global::<Views>()
        .map(|views| views.browsers.iter().map(|(&id, v)| (id, v.clone())).collect())
        .unwrap_or_default()
}

/// 清理已关闭的浏览器标签视图（即使右侧栏收起，也要立刻释放原生 WebView）。
pub fn prune_browsers(live: &HashSet<TabId>, cx: &mut App) {
    if !cx.has_global::<Views>() {
        return;
    }
    let views = cx.global_mut::<Views>();
    if views.browsers.keys().any(|id| !live.contains(id)) {
        views.browsers.retain(|id, _| live.contains(id));
    }
}

/// 窗口关闭时释放所有浏览器视图持有的原生 WebView（窗口重开时会按当前 URL 重新挂到新窗口）。
pub fn detach_browsers(cx: &mut App) {
    for (_, view) in all_browsers(cx) {
        view.update(cx, |v, _| v.detach_webview());
    }
}

/// 成本与效率中心标签页视图。
pub fn cost_center_view(model: &Entity<Model>, cx: &mut App) -> Entity<CostCenter> {
    if let Some(view) = cx.global::<Views>().cost_center.as_ref() {
        return view.clone();
    }
    let model = model.clone();
    let view = cx.new(|cx| CostCenter::new(model, cx));
    cx.global_mut::<Views>().cost_center = Some(view.clone());
    view
}

/// 网络访问监控标签页视图。
pub fn network_monitor_view(model: &Entity<Model>, window: &mut Window, cx: &mut App) -> Entity<NetworkMonitor> {
    if let Some(view) = cx.global::<Views>().network_monitor.as_ref() {
        return view.clone();
    }
    let model = model.clone();
    let view = cx.new(|cx| NetworkMonitor::new(model, window, cx));
    cx.global_mut::<Views>().network_monitor = Some(view.clone());
    view
}

/// 运行监控标签页视图（单例复用，重复打开不产生重复订阅）。
pub fn harness_monitor_view(model: &Entity<Model>, cx: &mut App) -> Entity<HarnessMonitor> {
    if let Some(view) = cx.global::<Views>().harness_monitor.as_ref() {
        return view.clone();
    }
    let model = model.clone();
    let view = cx.new(|cx| HarnessMonitor::new(model, cx));
    cx.global_mut::<Views>().harness_monitor = Some(view.clone());
    view
}

/// 本次文件（交付物）标签页视图。
pub fn deliverables_view(model: &Entity<Model>, cx: &mut App) -> Entity<DeliverablesPanel> {
    if let Some(view) = cx.global::<Views>().deliverables.as_ref() {
        return view.clone();
    }
    let model = model.clone();
    let view = cx.new(|cx| DeliverablesPanel::new(model, cx));
    cx.global_mut::<Views>().deliverables = Some(view.clone());
    view
}

/// 丢掉已经关掉的标签的视图。
pub fn prune(live: &HashSet<TabId>, cx: &mut App) {
    let views = cx.global_mut::<Views>();
    if views.files.keys().any(|id| !live.contains(id)) {
        views.files.retain(|id, _| live.contains(id));
    }
    if views.attachments.keys().any(|id| !live.contains(id)) {
        views.attachments.retain(|id, _| live.contains(id));
    }
    if views.diffs.keys().any(|id| !live.contains(id)) {
        views.diffs.retain(|id, _| live.contains(id));
    }
    if views.side_questions.keys().any(|id| !live.contains(id)) {
        views.side_questions.retain(|id, _| live.contains(id));
    }
    if views.browsers.keys().any(|id| !live.contains(id)) {
        views.browsers.retain(|id, _| live.contains(id));
    }
}

/// 前台标签是文件的话，它的视图。
fn active_file(model: &Entity<Model>, cx: &App) -> Option<Entity<FileView>> {
    let id = model.read(cx).tabs.active_id()?;
    cx.global::<Views>().files.get(&id).cloned()
}

// ---- 保存 --------------------------------------------------------------------------------------

/// 保存前台的文件。
pub fn save_active(model: &Entity<Model>, window: &mut Window, cx: &mut App) {
    if let Some(view) = active_file(model, cx)
        && let Err(e) = view.update(cx, |v, cx| v.save(cx))
    {
        kit::fail(window, cx, e);
    }
}

/// 保存这些标签里没存的文件。出错就停下并提示，返回是不是全存好了。
fn save_tabs(model: &Entity<Model>, ids: &[TabId], window: &mut Window, cx: &mut App) -> bool {
    let dirty: Vec<TabId> =
        model.read(cx).dirty_files().into_iter().map(|(id, _)| id).filter(|id| ids.contains(id)).collect();
    for id in dirty {
        let Some(view) = cx.global::<Views>().files.get(&id).cloned() else { continue };
        if let Err(e) = view.update(cx, |v, cx| v.save(cx)) {
            kit::fail(window, cx, e);
            return false;
        }
    }
    true
}

pub fn save_all(model: &Entity<Model>, window: &mut Window, cx: &mut App) {
    let ids: Vec<TabId> = model.read(cx).dirty_files().into_iter().map(|(id, _)| id).collect();
    if save_tabs(model, &ids, window, cx) && !ids.is_empty() {
        kit::ok(window, cx, ::djg_l10n::t!("已保存全部文件"));
    }
}

/// 所有没保存的文件名（退出前提醒用）。
pub fn unsaved_names(model: &Entity<Model>, cx: &App) -> Vec<String> {
    model.read(cx).dirty_files().iter().map(|(_, path)| file_name(path)).collect()
}

/// 保存所有没保存的文件（退出前「保存」用）；出错返回 false。
pub fn save_everything(model: &Entity<Model>, window: &mut Window, cx: &mut App) -> bool {
    let ids: Vec<TabId> = model.read(cx).dirty_files().into_iter().map(|(id, _)| id).collect();
    save_tabs(model, &ids, window, cx)
}

// ---- 关闭 --------------------------------------------------------------------------------------

/// 关闭一批标签；里面有没保存的文件就先问一声：保存、不保存还是取消。
/// 终端标签随后交给终端面板结束，里面的命令还在跑会再确认一次。
pub fn close_tabs(model: &Entity<Model>, ids: Vec<TabId>, window: &mut Window, cx: &mut App) {
    let dirty: Vec<String> = model
        .read(cx)
        .dirty_files()
        .into_iter()
        .filter(|(id, _)| ids.contains(id))
        .map(|(_, path)| file_name(&path))
        .collect();
    if dirty.is_empty() {
        close_confirmed(model, ids, window, cx);
        return;
    }
    let title = match dirty.as_slice() {
        [one] => ::djg_l10n::t!("要保存对「{one}」的修改吗？"; one: one),
        many => ::djg_l10n::t!("有 {} 个文件的修改还没保存", many.len()),
    };
    let message = match dirty.as_slice() {
        [_] => ::djg_l10n::t!("不保存的话，这些修改会丢失。").to_string(),
        many => ::djg_l10n::t!("{}。不保存的话，这些修改会丢失。", many.join(::djg_l10n::t!("、"))),
    };
    let (m, ids_save) = (model.clone(), ids.clone());
    let (m2, ids_discard) = (model.clone(), ids);
    ask_unsaved(
        window,
        cx,
        title,
        message,
        move |window, cx| {
            if save_tabs(&m, &ids_save, window, cx) {
                close_confirmed(&m, ids_save.clone(), window, cx);
            }
        },
        move |window, cx| close_confirmed(&m2, ids_discard.clone(), window, cx),
    );
}

/// 文件的事问完了：终端标签交给终端面板（命令还在跑就再确认一次，确认后连里面的 shell 一起结束），其余直接关。
fn close_confirmed(model: &Entity<Model>, ids: Vec<TabId>, window: &mut Window, cx: &mut App) {
    let mut others = Vec::new();
    let mut terminals = Vec::new();
    {
        let m = model.read(cx);
        for id in ids {
            match m.tabs.get(id).map(|t| &t.kind) {
                Some(TabKind::Terminal(number)) => terminals.push((id, *number)),
                _ => others.push(id),
            }
        }
    }
    if !others.is_empty() {
        model.update(cx, |m, cx| m.close_tabs(others, cx));
    }
    if terminals.is_empty() {
        return;
    }
    match cx.try_global::<DockHandle>().map(|dock| dock.0.clone()) {
        Some(dock) => {
            let numbers = terminals.into_iter().map(|(_, number)| number).collect();
            dock.update(cx, |dock, cx| dock.close(numbers, window, cx));
        }
        None => {
            let tabs = terminals.into_iter().map(|(id, _)| id).collect();
            model.update(cx, |m, cx| m.close_tabs(tabs, cx));
        }
    }
}

/// 保存 / 不保存 / 取消 三个选择的对话框。
pub fn ask_unsaved(
    window: &mut Window,
    cx: &mut App,
    title: String,
    message: String,
    on_save: impl Fn(&mut Window, &mut App) + 'static,
    on_discard: impl Fn(&mut Window, &mut App) + 'static,
) {
    let (on_save, on_discard) = (Rc::new(on_save), Rc::new(on_discard));
    window.open_dialog(cx, move |dialog, _, _| {
        let (save, discard) = (on_save.clone(), on_discard.clone());
        dialog.title(title.clone()).w(px(440.)).child(div().text_sm().child(message.clone())).footer(
            h_flex()
                .gap_2()
                .justify_end()
                .child(
                    Button::new("unsaved-cancel")
                        .label(::djg_l10n::t!("取消"))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                )
                .child(Button::new("unsaved-discard").label(::djg_l10n::t!("不保存")).on_click(move |_, window, cx| {
                    window.close_dialog(cx);
                    discard(window, cx);
                }))
                .child(Button::new("unsaved-save").primary().label(::djg_l10n::t!("保存")).on_click(
                    move |_, window, cx| {
                        window.close_dialog(cx);
                        save(window, cx);
                    },
                )),
        )
    });
}

// ---- 文件被改名、被删 --------------------------------------------------------------------------

/// 文件或文件夹改了名：里面已经打开的标签跟着换路径。
pub fn renamed(model: &Entity<Model>, from: &Path, to: &Path, cx: &mut App) {
    let moved: Vec<(TabId, PathBuf)> = model.update(cx, |m, cx| m.files_renamed(from, to, cx));
    for (id, path) in moved {
        if let Some(view) = cx.global::<Views>().files.get(&id).cloned() {
            view.update(cx, |v, cx| v.set_path(path, cx));
        }
    }
}

/// 文件或文件夹被移走了：里面打开着的标签一起关掉。
pub fn removed(model: &Entity<Model>, path: &Path, cx: &mut App) {
    model.update(cx, |m, cx| m.close_files_under(path, cx));
}

/// 这个路径之下有没有没保存的文件。
pub fn dirty_under(model: &Entity<Model>, path: &Path, cx: &App) -> bool {
    model.read(cx).dirty_files().iter().any(|(_, p)| p.starts_with(path))
}
