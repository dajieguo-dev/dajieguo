//! 批量导出对话：选会话（按项目、最后更新的日期、标记筛选，或逐个勾选），逐类选择带上哪些内容并预览，
//! 导出成一个文件夹的 Markdown 文件加一份索引。
//!
//! 怎么读会话、写什么、怎么清理临时文件，规则都在 `djg_plugins::export`（只读、先写临时文件夹、
//! 取消和写满都清干净）；这里只管选择、预览、进度和结果。导出是给人读的，不能代替完整备份。

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{Local, NaiveDate, TimeDelta};
use djg_core::SessionMeta;
use djg_plugins::export::{
    self, Context as ExportContext, Finish, Include, Outcome, Preview, Progress, Report, Request,
};
use gpui_kit::component::checkbox::Checkbox;

use crate::kit::{self, Pick, Segmented, card, dropdown, hint, mono, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

/// 预览里最多显示多少个字符。
const PREVIEW_CHARS: usize = 3000;
/// 列表里最多画多少行；更多的靠筛选缩小范围，「全选」仍然选中全部符合条件的。
const SHOWN: usize = 200;

/// 从哪里打开：决定一开始筛什么、选什么。
pub enum Start {
    /// 什么都不选。
    Blank,
    /// 筛到这个项目，并选中它的全部对话。
    Project(PathBuf),
    /// 只选中这一个对话（筛到它所在的项目，方便看到上下文）。
    Session(String),
    /// 批量管理中已勾选的多个对话（不限制项目，全部选中）。
    Sessions(Vec<String>),
}

pub fn open(model: Entity<Model>, start: Start, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ExportDialog::new(model, start, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("导出对话")))
            .w(px(780.))
            .h(px(680.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

/// 筛选用的标记。会话本身没有自定义标签，这里用它已有的几种状态。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mark {
    All,
    Pinned,
    Scheduled,
    Archived,
    Forked,
}

impl Mark {
    const ALL: [Mark; 5] = [Mark::All, Mark::Pinned, Mark::Scheduled, Mark::Archived, Mark::Forked];

    fn label(self) -> &'static str {
        match self {
            Mark::All => ::djg_l10n::t!("全部对话"),
            Mark::Pinned => ::djg_l10n::t!("置顶的"),
            Mark::Scheduled => ::djg_l10n::t!("定时任务开出来的"),
            Mark::Archived => ::djg_l10n::t!("已归档的"),
            Mark::Forked => ::djg_l10n::t!("分支对话"),
        }
    }

    fn matches(self, meta: &SessionMeta) -> bool {
        match self {
            Mark::All => true,
            Mark::Pinned => meta.pinned,
            Mark::Scheduled => meta.is_scheduled(),
            Mark::Archived => meta.is_archived(),
            Mark::Forked => meta.forked_from_session_id.is_some(),
        }
    }
}

enum Msg {
    Progress(Progress),
    Done(Report),
}

enum Run {
    Idle,
    Working { progress: Progress, cancel: Arc<AtomicBool> },
    Finished(Report),
}

#[derive(Default)]
struct PreviewState {
    /// 预览的是哪个会话、按什么选项；变了才重新取。
    key: Option<(String, Include)>,
    text: Option<Result<Preview, String>>,
    generation: u64,
}

pub(crate) struct ExportDialog {
    model: Entity<Model>,
    project: Option<PathBuf>,
    /// 0 全部时间 · 1 近 7 天 · 2 近 30 天 · 3 自定义
    range: usize,
    custom: Option<(NaiveDate, NaiveDate)>,
    mark: Mark,
    selected: HashSet<String>,
    include: Include,
    preview: PreviewState,
    run: Run,
}

impl Drop for ExportDialog {
    /// 对话框关掉时还在导出，就让它在下一个会话开始前停下并清掉临时文件夹。
    fn drop(&mut self) {
        if let Run::Working { cancel, .. } = &self.run {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl ExportDialog {
    fn new(model: Entity<Model>, start: Start, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            model,
            project: None,
            range: 0,
            custom: None,
            mark: Mark::All,
            selected: HashSet::new(),
            include: Include::default(),
            preview: PreviewState::default(),
            run: Run::Idle,
        };
        match start {
            Start::Blank => {}
            Start::Project(path) => {
                this.selected = this
                    .model
                    .read(cx)
                    .sessions()
                    .iter()
                    .filter(|m| m.workspace == path)
                    .map(|m| m.id.clone())
                    .collect();
                this.project = Some(path);
            }
            Start::Session(id) => {
                this.project = this.model.read(cx).sessions().iter().find(|m| m.id == id).map(|m| m.workspace.clone());
                this.selected.insert(id);
            }
            Start::Sessions(ids) => {
                this.project = None;
                this.selected.extend(ids);
            }
        }
        this.refresh_preview(cx);
        this
    }

    // ---- 取数 ----

    /// 符合当前筛选的会话，最近更新的在前。
    fn visible<'a>(&self, cx: &'a App) -> Vec<&'a SessionMeta> {
        let today = Local::now().date_naive();
        let day = |m: &SessionMeta| m.updated_at.with_timezone(&Local).date_naive();
        self.model
            .read(cx)
            .sessions()
            .iter()
            .filter(|m| self.project.as_ref().is_none_or(|p| &m.workspace == p))
            .filter(|m| self.mark.matches(m))
            .filter(|m| match self.range {
                1 => day(m) >= today - TimeDelta::days(6),
                2 => day(m) >= today - TimeDelta::days(29),
                3 => self.custom.is_none_or(|(from, to)| (from..=to).contains(&day(m))),
                _ => true,
            })
            .collect()
    }

    /// 要导出的：列表里并且勾了的。
    fn chosen(&self, cx: &App) -> Vec<String> {
        self.visible(cx).into_iter().filter(|m| self.selected.contains(&m.id)).map(|m| m.id.clone()).collect()
    }

    /// 导出和预览要用的、不属于会话本身的信息：项目显示名和主目录。
    fn context(&self, cx: &App) -> ExportContext {
        let model = self.model.read(cx);
        ExportContext {
            labels: model.sessions().iter().map(|m| (m.workspace.clone(), model.project_label(&m.workspace))).collect(),
            home: dirs::home_dir(),
        }
    }

    // ---- 动作 ----

    /// 筛选、勾选或内容选项变了：预览也跟着换。
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_preview(cx);
        cx.notify();
    }

    fn select_all(&mut self, on: bool, cx: &mut Context<Self>) {
        let ids: Vec<String> = self.visible(cx).into_iter().map(|m| m.id.clone()).collect();
        if on {
            self.selected.extend(ids);
        } else {
            for id in ids {
                self.selected.remove(&id);
            }
        }
        self.changed(cx);
    }

    fn toggle(&mut self, id: &str, on: bool, cx: &mut Context<Self>) {
        if on {
            self.selected.insert(id.to_owned());
        } else {
            self.selected.remove(id);
        }
        self.changed(cx);
    }

    fn set_include(&mut self, change: impl FnOnce(&mut Include), cx: &mut Context<Self>) {
        change(&mut self.include);
        self.changed(cx);
    }

    /// 取第一个选中的会话导出后的样子给预览看。读会话可能不快，放在后台做；
    /// 选项又变了的话，先前那次的结果作废。
    fn refresh_preview(&mut self, cx: &mut Context<Self>) {
        let key = self.chosen(cx).into_iter().next().map(|id| (id, self.include));
        if key == self.preview.key {
            return;
        }
        self.preview.key = key.clone();
        self.preview.text = None;
        self.preview.generation += 1;
        let Some((id, include)) = key else { return };
        let generation = self.preview.generation;
        let harness = self.model.read(cx).core.harness.clone();
        let context = self.context(cx);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { export::preview(&harness, &id, include, &context, PREVIEW_CHARS) })
                .await;
            let _ = this.update(cx, |this, cx| this.preview_ready(generation, result, cx));
        })
        .detach();
    }

    /// 后台读好的预览回来了：是现在还要的那一次才收下；选择、选项又变过的，先前那次的结果丢掉。
    fn preview_ready(&mut self, generation: u64, result: Result<Preview, String>, cx: &mut Context<Self>) {
        if self.preview.generation == generation {
            self.preview.text = Some(result);
            cx.notify();
        }
    }

    /// 问用户放到哪个文件夹，选好了就开始。
    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(::djg_l10n::t!("选择导出到哪个文件夹").into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(parent) = paths.into_iter().next()
            {
                let _ = this.update(cx, |this, cx| this.start(parent, cx));
            }
        })
        .detach();
    }

    fn start(&mut self, parent: PathBuf, cx: &mut Context<Self>) {
        if matches!(self.run, Run::Working { .. }) {
            return;
        }
        let sessions = self.chosen(cx);
        if sessions.is_empty() {
            return;
        }
        let request = Request { sessions, include: self.include, parent, context: self.context(cx) };
        let harness = self.model.read(cx).core.harness.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let total = request.sessions.len();
        self.run = Run::Working { progress: Progress { done: 0, total, title: String::new() }, cancel: cancel.clone() };

        let (tx, rx) = async_channel::unbounded::<Msg>();
        cx.background_executor()
            .spawn(async move {
                let progress = tx.clone();
                let report = export::run(&harness, &request, &cancel, move |p| {
                    let _ = progress.try_send(Msg::Progress(p));
                });
                let _ = tx.send(Msg::Done(report)).await;
            })
            .detach();
        cx.spawn(async move |this, cx| {
            while let Ok(msg) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    match msg {
                        Msg::Progress(progress) => {
                            if let Run::Working { progress: current, .. } = &mut this.run {
                                *current = progress;
                            }
                        }
                        Msg::Done(report) => this.run = Run::Finished(report),
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        if let Run::Working { cancel, .. } = &self.run {
            cancel.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }

    // ---- 画 ----

    fn filters(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let model = self.model.read(cx);

        // 项目：按会话出现的顺序去重；名字重了就带上路径区分
        let mut workspaces: Vec<PathBuf> = Vec::new();
        for meta in model.sessions() {
            if !workspaces.contains(&meta.workspace) {
                workspaces.push(meta.workspace.clone());
            }
        }
        let name = |path: &PathBuf| {
            let label = model.project_label(path);
            let twins = workspaces.iter().filter(|other| model.project_label(other) == label).count();
            if twins > 1 { format!("{label} · {}", kit::tilde(path)) } else { label }
        };
        let project_label = self.project.as_ref().map_or_else(|| ::djg_l10n::t!("全部项目").to_owned(), name);
        let mut projects: Vec<(String, bool, Pick)> = vec![(
            ::djg_l10n::t!("全部项目").to_owned(),
            self.project.is_none(),
            pick(&view, |this| this.project = None),
        )];
        for path in &workspaces {
            let target = path.clone();
            projects.push((
                name(path),
                self.project.as_ref() == Some(path),
                pick(&view, move |this| this.project = Some(target.clone())),
            ));
        }

        let marks: Vec<(String, bool, Pick)> = Mark::ALL
            .into_iter()
            .map(|mark| (mark.label().to_owned(), self.mark == mark, pick(&view, move |this| this.mark = mark)))
            .collect();

        let range = Segmented::new(
            "export-range",
            [
                ::djg_l10n::t!("全部时间"),
                ::djg_l10n::t!("近 7 天"),
                ::djg_l10n::t!("近 30 天"),
                ::djg_l10n::t!("自定义"),
            ],
            self.range,
        )
        .compact()
        .on_select({
            let view = view.clone();
            move |ix, window, cx| {
                if *ix == 3 {
                    custom_range(view.clone(), window, cx);
                    return;
                }
                let ix = *ix;
                view.update(cx, |this, cx| {
                    this.range = ix;
                    this.changed(cx);
                });
            }
        });

        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .items_center()
                    .child(range)
                    .child(dropdown("export-project", project_label, projects))
                    .child(dropdown("export-mark", self.mark.label(), marks)),
            )
            .child(note(::djg_l10n::t!("日期按对话最后更新的那天算。"), cx))
            .into_any_element()
    }

    fn list(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let visible = self.visible(cx);
        let total = visible.len();
        let chosen = visible.iter().filter(|m| self.selected.contains(&m.id)).count();
        let model = self.model.read(cx);
        let theme = cx.theme();

        let rows = visible.iter().take(SHOWN).enumerate().map(|(ix, meta)| {
            let id = meta.id.clone();
            let on = self.selected.contains(&id);
            let toggle = {
                let (view, id) = (view.clone(), id.clone());
                move |on: bool, cx: &mut App| view.update(cx, |this, cx| this.toggle(&id, on, cx))
            };
            let title = djg_core::session::display_title(&meta.title).to_owned();
            h_flex()
                .gap_2()
                .items_center()
                .px_2()
                .py_1()
                .rounded(px(6.))
                .when(on, |row| row.bg(theme.muted.opacity(0.5)))
                .child(Checkbox::new(("export-row", ix)).checked(on).on_change({
                    let toggle = toggle.clone();
                    move |on, _, cx| toggle(*on, cx)
                }))
                .child(
                    div()
                        .id(("export-title", ix))
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .cursor_pointer()
                        .on_click(move |_, _, cx| toggle(!on, cx))
                        .child(if title.trim().is_empty() {
                            ::djg_l10n::t!("未命名对话").to_owned()
                        } else {
                            title
                        }),
                )
                .when(meta.pinned, |row| row.child(tag(Tone::Quiet, ::djg_l10n::t!("置顶"), cx)))
                .when(meta.is_scheduled(), |row| row.child(tag(Tone::Quiet, ::djg_l10n::t!("定时"), cx)))
                .when(meta.is_archived(), |row| row.child(tag(Tone::Quiet, ::djg_l10n::t!("已归档"), cx)))
                .child(
                    div()
                        .flex_shrink_0()
                        .max_w(px(150.))
                        .truncate()
                        .child(note(model.project_label(&meta.workspace), cx)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(78.))
                        .child(note(meta.updated_at.with_timezone(&Local).format("%Y-%m-%d").to_string(), cx)),
                )
        });

        let (all, none) = (view.clone(), view.clone());
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("要导出的对话")))
                    .child(note(::djg_l10n::t!("已选 {chosen} / 当前列表 {total} 个"; chosen: chosen, total: total), cx))
                    .child(div().flex_1())
                    .child(Button::new("export-all").small().outline().label(::djg_l10n::t!("全选")).disabled(total == 0).on_click(
                        move |_, _, cx| all.update(cx, |this, cx| this.select_all(true, cx)),
                    ))
                    .child(Button::new("export-none").small().ghost().label(::djg_l10n::t!("全不选")).disabled(chosen == 0).on_click(
                        move |_, _, cx| none.update(cx, |this, cx| this.select_all(false, cx)),
                    )),
            )
            .child(if total == 0 {
                card(cx).child(hint(::djg_l10n::t!("没有符合条件的对话。"), cx)).into_any_element()
            } else {
                v_flex()
                    .id("export-list")
                    .max_h(px(210.))
                    .overflow_y_scroll()
                    .gap_0p5()
                    .p_1()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme.border)
                    .children(rows)
                    .into_any_element()
            })
            .when(total > SHOWN, |col| {
                col.child(note(
                    ::djg_l10n::t!("只列出前 {n} 个；「全选」会选中所有符合条件的 {total} 个。"; n: SHOWN, total: total),
                    cx,
                ))
            })
            .into_any_element()
    }

    fn options(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let option =
            |id: &'static str, label: &'static str, about: &'static str, on: bool, set: fn(&mut Include, bool)| {
                let view = view.clone();
                v_flex()
                    .gap_0p5()
                    .child(Checkbox::new(id).label(label).checked(on).on_change(move |on, _, cx| {
                        let on = *on;
                        view.update(cx, |this, cx| this.set_include(|include| set(include, on), cx))
                    }))
                    .child(div().pl_6().child(note(about, cx)))
            };
        v_flex()
            .gap_2()
            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("导出哪些内容")))
            .child(
                v_flex()
                    .gap_0p5()
                    .child(Checkbox::new("export-body").label(::djg_l10n::t!("对话正文")).checked(true).disabled(true))
                    .child(div().pl_6().child(note(
                        ::djg_l10n::t!("你和 Agent 说的话。推理过程、模型服务的私有数据和恢复点不会导出。"),
                        cx,
                    ))),
            )
            .child(option(
                "export-tools",
                ::djg_l10n::t!("工具调用与结果"),
                ::djg_l10n::t!("命令、读到的文件内容、搜索结果等的全文，可能含私人信息。"),
                self.include.tools,
                |include, on| include.tools = on,
            ))
            .child(option(
                "export-paths",
                ::djg_l10n::t!("路径"),
                ::djg_l10n::t!("不选时，项目文件夹和主目录的路径写成 <project> 和 ~。"),
                self.include.paths,
                |include, on| include.paths = on,
            ))
            .child(option(
                "export-images",
                ::djg_l10n::t!("图片"),
                ::djg_l10n::t!("你附上的图片；带上工具记录时也含截图。会另存成文件，放在 images 文件夹里。"),
                self.include.images,
                |include, on| include.images = on,
            ))
            .into_any_element()
    }

    fn preview_box(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let title = self.preview.key.as_ref().and_then(|(id, _)| {
            self.model
                .read(cx)
                .sessions()
                .iter()
                .find(|m| &m.id == id)
                .map(|m| djg_core::session::display_title(&m.title).to_owned())
        });
        let body: AnyElement = match (&self.preview.key, &self.preview.text) {
            (None, _) => note(::djg_l10n::t!("勾选对话之后，这里显示第一个对话导出后的样子。"), cx).into_any_element(),
            (Some(_), None) => note(::djg_l10n::t!("正在读取…"), cx).into_any_element(),
            (Some(_), Some(Err(e))) => note(::djg_l10n::t!("没法预览：{e}"; e: e), cx).into_any_element(),
            (Some(_), Some(Ok(preview))) => v_flex()
                .gap_1()
                .child(
                    div()
                        .id("export-preview-text")
                        .max_h(px(190.))
                        .overflow_y_scroll()
                        .p_2()
                        .rounded(px(8.))
                        .bg(theme.muted.opacity(0.5))
                        .text_xs()
                        .child(mono(preview.markdown.clone(), cx).text_xs()),
                )
                .when(preview.truncated, |col| col.child(note(::djg_l10n::t!("只显示开头，后面还有内容。"), cx)))
                .into_any_element(),
        };
        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("预览")))
                    .when_some(title, |row, title| row.child(div().min_w_0().truncate().child(note(title, cx)))),
            )
            .child(body)
            .into_any_element()
    }

    fn idle(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let n = self.chosen(cx).len();
        v_flex()
            .gap_4()
            .child(self.filters(cx))
            .child(self.list(cx))
            .child(self.options(cx))
            .child(self.preview_box(cx))
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().flex_1().child(note(
                        ::djg_l10n::t!(
                            "点「导出」后选一个文件夹，结果放在它里面新建的子文件夹里，不会覆盖已有的文件。正文可能含私人信息，分享前请先检查。"
                        ),
                        cx,
                    )))
                    .child(
                        Button::new("export-go")
                            .primary()
                            .label(if n > 0 {
                                ::djg_l10n::t!("导出 {n} 个对话…"; n: n)
                            } else {
                                ::djg_l10n::t!("导出…").to_owned()
                            })
                            .disabled(n == 0)
                            .on_click(move |_, _, cx| view.update(cx, |this, cx| this.pick_folder(cx))),
                    ),
            )
            .into_any_element()
    }

    fn working(&self, progress: &Progress, cancelling: bool, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let theme = cx.theme();
        let ratio = if progress.total == 0 { 0. } else { progress.done as f32 / progress.total as f32 };
        card(cx)
            .gap_3()
            .child(div().font_semibold().child(::djg_l10n::t!(
                "正在导出（{done} / {total}）"; done: progress.done, total: progress.total
            )))
            .child(
                div()
                    .h(px(6.))
                    .w_full()
                    .rounded_full()
                    .bg(theme.muted)
                    .child(div().h_full().w(relative(ratio)).rounded_full().bg(theme.primary)),
            )
            .when(!progress.title.is_empty(), |card| {
                card.child(div().min_w_0().truncate().child(note(progress.title.clone(), cx)))
            })
            .child(note(::djg_l10n::t!("先写进临时文件夹，全部写完才改成最终名字；取消会把它清掉。"), cx))
            .child(
                h_flex().child(
                    Button::new("export-cancel")
                        .outline()
                        .label(if cancelling {
                            ::djg_l10n::t!("正在取消…")
                        } else {
                            ::djg_l10n::t!("取消导出")
                        })
                        .disabled(cancelling)
                        .on_click(move |_, _, cx| view.update(cx, |this, cx| this.cancel(cx))),
                ),
            )
            .into_any_element()
    }

    fn finished(&self, report: &Report, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let exported = report.exported();
        let (tone, headline) = match &report.finish {
            Finish::Done => (Tone::Good, ::djg_l10n::t!("已导出 {n} 个对话"; n: exported)),
            Finish::Cancelled => (Tone::Quiet, ::djg_l10n::t!("已取消").to_owned()),
            Finish::Aborted(reason) => (Tone::Bad, ::djg_l10n::t!("导出中止：{reason}"; reason: reason.as_str())),
        };
        let kept = report.folder.is_some();
        let leftovers: Vec<_> =
            report.items.iter().filter(|item| !matches!(item.outcome, Outcome::Exported { .. })).collect();
        let done = report.finish == Finish::Done;
        let again = view.clone();
        card(cx)
            .gap_3()
            .child(h_flex().gap_2().items_center().child(tag(tone, headline, cx)))
            .when_some(report.folder.clone(), |card, folder| {
                let reveal = folder.clone();
                card.child(mono(kit::tilde(&folder), cx)).child(
                    h_flex().child(
                        Button::new("export-reveal")
                            .outline()
                            .icon(IconName::FolderOpen)
                            .label(kit::reveal_label())
                            .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                    ),
                )
            })
            // 取消、中止时临时文件夹整个清掉了：已经写好的也不留，要说清楚
            .when(!done && !kept, |card| {
                card.child(note(::djg_l10n::t!("临时文件夹已经清掉，没有留下任何文件。"), cx)).when(
                    exported > 0,
                    |card| {
                        card.child(note(
                            ::djg_l10n::t!("已经写好的 {n} 个对话也一起清掉了，需要的话请重新导出。"; n: exported),
                            cx,
                        ))
                    },
                )
            })
            .when(!leftovers.is_empty(), |card| {
                card.child(note(
                    if done {
                        ::djg_l10n::t!("下面这些没有导出，索引里也列着：")
                    } else {
                        ::djg_l10n::t!("没有处理完的：")
                    },
                    cx,
                ))
            })
            .children(leftovers.into_iter().take(30).map(|item| {
                let reason = match &item.outcome {
                    Outcome::Empty => ::djg_l10n::t!("没有对话内容").to_owned(),
                    Outcome::Failed(reason) => ::djg_l10n::t!("失败：{reason}"; reason: reason.as_str()),
                    Outcome::NotRun => ::djg_l10n::t!("还没轮到").to_owned(),
                    Outcome::Exported { .. } => String::new(),
                };
                h_flex()
                    .gap_2()
                    .child(div().min_w_0().max_w(px(260.)).truncate().text_sm().child(item.title.clone()))
                    .child(div().flex_1().min_w_0().child(note(reason, cx)))
            }))
            .child(h_flex().child(Button::new("export-again").outline().label(::djg_l10n::t!("再导出一次")).on_click(
                move |_, _, cx| {
                    again.update(cx, |this, cx| {
                        this.run = Run::Idle;
                        cx.notify();
                    })
                },
            )))
            .into_any_element()
    }
}

/// 下拉里的一项被选中：改一下状态，再刷新列表和预览。
fn pick(view: &Entity<ExportDialog>, apply: impl Fn(&mut ExportDialog) + 'static) -> Pick {
    let view = view.clone();
    Rc::new(move |_: &mut Window, cx: &mut App| {
        view.update(cx, |this, cx| {
            apply(this);
            this.changed(cx);
        })
    })
}

/// 解析「开始 ~ 结束」；只填一个日期就是那一天。
fn parse_range(value: &str) -> Result<(NaiveDate, NaiveDate), String> {
    let day = |text: &str| NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").ok();
    let (a, b) = value.split_once(['~', '～']).unwrap_or((value, value));
    let (Some(first), Some(last)) = (day(a), day(b)) else {
        return Err(::djg_l10n::t!("日期的格式是 年-月-日，例如 2026-12-15；起止两个日期之间用 ~ 隔开。").to_owned());
    };
    if last < first {
        return Err(::djg_l10n::t!("结束日期不能早于开始日期。").to_owned());
    }
    Ok((first, last))
}

/// 让用户填自定义的起止日期。
fn custom_range(view: Entity<ExportDialog>, window: &mut Window, cx: &mut App) {
    kit::prompt(
        window,
        cx,
        ::djg_l10n::t!("自定义日期"),
        ::djg_l10n::t!("例如 2026-12-01 ~ 2026-12-15"),
        "",
        ::djg_l10n::t!("确定"),
        move |value, _, cx| {
            let (first, last) = parse_range(&value)?;
            view.update(cx, |this, cx| {
                this.range = 3;
                this.custom = Some((first, last));
                this.changed(cx);
            });
            Ok(())
        },
    );
}

impl Render for ExportDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match &self.run {
            Run::Idle => self.idle(cx),
            Run::Working { progress, cancel } => self.working(progress, cancel.load(Ordering::Relaxed), cx),
            Run::Finished(report) => self.finished(report, cx),
        };
        v_flex()
            .size_full()
            .min_h_0()
            .gap_3()
            .p_4()
            .child(hint(
                ::djg_l10n::t!(
                    "把对话导出成一个文件夹：每个对话一个 Markdown 文件，外加一份索引。导出供阅读和存档，不能代替完整备份（不含恢复点、设置和密钥）。"
                ),
                cx,
            ))
            .child(v_flex().id("export-body-scroll").flex_1().min_h_0().overflow_y_scroll().child(body))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use chrono::{Local, NaiveDate};
    use djg_core::event::{EventKind, FinishReason};
    use djg_core::tool::ToolKind;
    use djg_core::{Part, Session};
    use djg_plugins::export::{Finish, Outcome, Preview, Progress, Report};
    use gpui_kit::{AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`，
    // `#[gpui_kit::test]` 展开出来的 `#[test]` 就会无限递归下去
    use super::{ExportDialog, Mark, Run, Start, parse_range};
    use crate::model::Model;
    use crate::testkit::{Rig, boot, draw, open};

    fn say(session: &Session, text: &str) {
        session.append(EventKind::UserMessage {
            parts: vec![Part::text(text)],
            injected: false,
            queued_id: None,
            model: None,
        });
    }

    fn reply(session: &Session, text: &str) {
        session.append(EventKind::AssistantMessage {
            text: text.into(),
            reasoning: None,
            tool_calls: vec![],
            usage: None,
            finish: FinishReason::Stop,
            model: None,
            provider_data: None,
            timing: None,
        });
    }

    /// 两个项目、三个有内容的会话：`ids[0]`、`ids[1]` 在项目 a，`ids[2]` 在项目 b。
    struct World {
        /// 留着它，临时数据目录才不会在测试中途被清掉。
        _rig: Rig,
        model: Entity<Model>,
        a: PathBuf,
        b: PathBuf,
        ids: [String; 3],
        /// 与 `ids` 同序的会话本身，测试里可以接着往里追加记录。
        sessions: [Arc<Session>; 3],
        out: PathBuf,
    }

    fn world(cx: &mut TestAppContext) -> World {
        let (rig, core) = boot(&[]);
        let (a, b, out) = (rig.dir.join("a"), rig.dir.join("b"), rig.dir.join("out"));
        for dir in [&a, &b, &out] {
            fs::create_dir_all(dir).unwrap();
        }
        let mut sessions = Vec::new();
        for (project, title, ask) in [
            (&a, "修复登录", format!("看看 {}/src/main.rs 为什么崩", a.display())),
            (&a, "写测试", "给登录补测试".to_owned()),
            (&b, "发布流程", "怎么发布".to_owned()),
        ] {
            let session = core.harness.new_session(project.clone()).unwrap();
            core.harness.rename_session(&session.id, title).unwrap();
            say(&session, &ask);
            reply(&session, &format!("好的：{title}"));
            sessions.push(session);
        }
        let ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        // 窗口打开时才读会话列表
        model.update(cx, |m, _| m.show_active());
        World {
            _rig: rig,
            model,
            a,
            b,
            ids: ids.try_into().unwrap(),
            sessions: sessions.try_into().unwrap_or_else(|_| unreachable!()),
            out,
        }
    }

    fn dialog(cx: &mut TestAppContext, w: &World, start: Start) -> Entity<ExportDialog> {
        cx.update(|cx| cx.new(|cx| ExportDialog::new(w.model.clone(), start, cx)))
    }

    fn visible(cx: &mut TestAppContext, view: &Entity<ExportDialog>) -> usize {
        view.read_with(cx, |v, cx| v.visible(cx).len())
    }

    fn chosen(cx: &mut TestAppContext, view: &Entity<ExportDialog>) -> Vec<String> {
        let mut ids = view.read_with(cx, |v, cx| v.chosen(cx));
        ids.sort();
        ids
    }

    fn sorted(ids: &[&String]) -> Vec<String> {
        let mut ids: Vec<String> = ids.iter().map(|id| (*id).clone()).collect();
        ids.sort();
        ids
    }

    fn preview_markdown(cx: &mut TestAppContext, view: &Entity<ExportDialog>) -> Option<String> {
        view.read_with(cx, |v, _| match &v.preview.text {
            Some(Ok(preview)) => Some(preview.markdown.clone()),
            _ => None,
        })
    }

    fn finished(cx: &mut TestAppContext, view: &Entity<ExportDialog>) -> Report {
        view.read_with(cx, |v, _| match &v.run {
            Run::Finished(report) => report.clone(),
            Run::Idle => panic!("the export never started"),
            Run::Working { .. } => panic!("the export is still running"),
        })
    }

    #[gpui_kit::test]
    fn the_list_follows_the_filters_and_only_listed_sessions_are_exported(cx: &mut TestAppContext) {
        let w = world(cx);
        let view = dialog(cx, &w, Start::Blank);
        assert_eq!(visible(cx, &view), 3);
        assert!(chosen(cx, &view).is_empty(), "nothing is chosen until the user chooses");

        view.update(cx, |v, cx| v.select_all(true, cx));
        assert_eq!(chosen(cx, &view).len(), 3);

        // 换到项目 a：被选中的 b 的会话藏起来了，不在导出范围里，但勾选还记着
        let a = w.a.clone();
        view.update(cx, |v, cx| {
            v.project = Some(a);
            v.changed(cx);
        });
        assert_eq!(visible(cx, &view), 2);
        assert_eq!(chosen(cx, &view), sorted(&[&w.ids[0], &w.ids[1]]));
        assert_eq!(view.read_with(cx, |v, _| v.selected.len()), 3);

        // 「全不选」只清当前列表里的
        view.update(cx, |v, cx| v.select_all(false, cx));
        assert!(chosen(cx, &view).is_empty());
        assert_eq!(view.read_with(cx, |v, _| v.selected.iter().cloned().collect::<Vec<_>>()), [w.ids[2].clone()]);
        view.update(cx, |v, cx| {
            v.project = None;
            v.changed(cx);
        });
        assert_eq!(chosen(cx, &view), [w.ids[2].clone()], "it comes back when the filter is lifted");

        // 单个勾选、取消
        view.update(cx, |v, cx| v.toggle(&w.ids[0], true, cx));
        assert_eq!(chosen(cx, &view), sorted(&[&w.ids[0], &w.ids[2]]));
        view.update(cx, |v, cx| v.toggle(&w.ids[0], false, cx));
        assert_eq!(chosen(cx, &view), [w.ids[2].clone()]);
    }

    #[gpui_kit::test]
    fn marks_and_dates_narrow_the_list(cx: &mut TestAppContext) {
        let w = world(cx);
        let view = dialog(cx, &w, Start::Blank);
        w.model.update(cx, |m, cx| {
            m.pin_session(&w.ids[0], true, cx).unwrap();
            m.archive_session(&w.ids[1], cx).unwrap();
        });
        assert_eq!(visible(cx, &view), 3, "archived sessions are exportable too");
        let only = |cx: &mut TestAppContext, mark: Mark| {
            view.update(cx, |v, cx| {
                v.mark = mark;
                v.changed(cx);
            });
            view.read_with(cx, |v, cx| v.visible(cx).iter().map(|m| m.id.clone()).collect::<Vec<_>>())
        };
        assert_eq!(only(cx, Mark::Pinned), [w.ids[0].clone()]);
        assert_eq!(only(cx, Mark::Archived), [w.ids[1].clone()]);
        assert!(only(cx, Mark::Scheduled).is_empty());
        assert!(only(cx, Mark::Forked).is_empty());
        assert_eq!(only(cx, Mark::All).len(), 3);

        // 日期按最后更新的那天算：刚建的会话在「近 7 天」「今天」里，不在二十年前
        let today = Local::now().date_naive();
        let range = |cx: &mut TestAppContext, range: usize, custom: Option<(NaiveDate, NaiveDate)>| {
            view.update(cx, |v, cx| {
                v.range = range;
                v.custom = custom;
                v.changed(cx);
            });
            visible(cx, &view)
        };
        assert_eq!(range(cx, 1, None), 3);
        assert_eq!(range(cx, 2, None), 3);
        assert_eq!(range(cx, 3, Some((today, today))), 3);
        let old = NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
        assert_eq!(range(cx, 3, Some((old, old))), 0);
        assert_eq!(range(cx, 0, None), 3);
    }

    #[test]
    fn a_custom_range_is_two_dates_or_one() {
        let day = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(parse_range("2026-12-01 ~ 2026-12-15"), Ok((day(2026, 12, 1), day(2026, 12, 15))));
        assert_eq!(parse_range(" 2026-12-01～2026-12-15 "), Ok((day(2026, 12, 1), day(2026, 12, 15))));
        assert_eq!(parse_range("2026-12-15"), Ok((day(2026, 12, 15), day(2026, 12, 15))), "one date is that day");
        assert!(parse_range("2026-12-15 ~ 2026-12-01").is_err(), "the end cannot come before the start");
        assert!(parse_range("昨天").is_err());
        assert!(parse_range("2026-12-01 ~").is_err());
        assert!(parse_range("2026-13-40 ~ 2026-14-01").is_err());
    }

    #[gpui_kit::test]
    fn it_opens_with_a_project_or_a_session_already_chosen(cx: &mut TestAppContext) {
        let w = world(cx);
        let by_project = dialog(cx, &w, Start::Project(w.a.clone()));
        assert_eq!(chosen(cx, &by_project), sorted(&[&w.ids[0], &w.ids[1]]));
        assert_eq!(by_project.read_with(cx, |v, _| v.project.clone()), Some(w.a.clone()));

        let by_session = dialog(cx, &w, Start::Session(w.ids[2].clone()));
        assert_eq!(chosen(cx, &by_session), [w.ids[2].clone()]);
        assert_eq!(by_session.read_with(cx, |v, _| v.project.clone()), Some(w.b.clone()), "shown in its project");
    }

    #[gpui_kit::test]
    fn the_preview_is_the_first_chosen_session_as_it_will_be_written(cx: &mut TestAppContext) {
        let w = world(cx);
        // 给第一个会话补上工具记录
        let session = &w.sessions[0];
        session.append(EventKind::ToolCall {
            call_id: "c1".into(),
            name: "read".into(),
            arguments: serde_json::json!({ "path": "src/main.rs" }),
            tool_kind: ToolKind::Read,
            summary: String::new(),
        });
        session.append(EventKind::ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            content: "FILE-BODY-MARKER".into(),
            is_error: false,
            status: None,
            display: None,
            duration_ms: 1,
            images: vec![],
        });

        let view = dialog(cx, &w, Start::Session(w.ids[0].clone()));
        assert_eq!(preview_markdown(cx, &view), None, "it is read in the background");
        cx.run_until_parked();
        let text = preview_markdown(cx, &view).expect("preview is ready");
        assert!(text.contains("修复登录"), "{text}");
        assert!(text.contains("<project>/src/main.rs"), "paths are written as <project> by default: {text}");
        assert!(!text.contains(&w.a.display().to_string()), "{text}");
        assert!(!text.contains("FILE-BODY-MARKER"), "tool records are left out by default: {text}");

        view.update(cx, |v, cx| v.set_include(|include| include.tools = true, cx));
        assert_eq!(preview_markdown(cx, &view), None, "the old one is dropped while the new one is read");
        cx.run_until_parked();
        assert!(preview_markdown(cx, &view).unwrap().contains("FILE-BODY-MARKER"));

        view.update(cx, |v, cx| v.set_include(|include| include.paths = true, cx));
        cx.run_until_parked();
        assert!(preview_markdown(cx, &view).unwrap().contains(&w.a.display().to_string()));
    }

    #[gpui_kit::test]
    fn a_late_preview_never_replaces_the_one_for_the_current_choice(cx: &mut TestAppContext) {
        let w = world(cx);
        let view = dialog(cx, &w, Start::Blank);
        // 第一个预览还没读完就改了选择
        view.update(cx, |v, cx| {
            v.toggle(&w.ids[0], true, cx);
            v.toggle(&w.ids[0], false, cx);
            v.toggle(&w.ids[2], true, cx);
        });
        cx.run_until_parked();
        let text = preview_markdown(cx, &view).expect("preview is ready");
        assert!(text.contains("发布流程") && !text.contains("修复登录"), "{text}");

        // 先前那次读得慢、这时才回来：不能盖掉现在的
        let stale = || Ok(Preview { markdown: "STALE".into(), truncated: false, messages: 0, tool_calls: 0 });
        let current = view.read_with(cx, |v, _| v.preview.generation);
        view.update(cx, |v, cx| v.preview_ready(current - 1, stale(), cx));
        let text = preview_markdown(cx, &view).expect("preview is still there");
        assert!(!text.contains("STALE"), "{text}");

        // 一个都没选了：没有预览，也不会被先前的结果填回来
        view.update(cx, |v, cx| v.toggle(&w.ids[2], false, cx));
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.preview.key.clone()), None);
        assert_eq!(preview_markdown(cx, &view), None);
        let current = view.read_with(cx, |v, _| v.preview.generation);
        view.update(cx, |v, cx| v.preview_ready(current - 1, stale(), cx));
        assert_eq!(preview_markdown(cx, &view), None, "a result for a choice that no longer exists is dropped");
    }

    #[gpui_kit::test]
    fn exporting_writes_the_chosen_sessions_and_reports_each_one(cx: &mut TestAppContext) {
        let w = world(cx);
        let view = dialog(cx, &w, Start::Project(w.a.clone()));
        view.update(cx, |v, cx| v.start(w.out.clone(), cx));
        assert!(view.read_with(cx, |v, _| matches!(v.run, Run::Working { .. })));
        cx.run_until_parked();

        let report = finished(cx, &view);
        assert_eq!(report.finish, Finish::Done);
        assert_eq!(report.exported(), 2);
        assert_eq!(report.items.iter().map(|i| i.project.as_str()).collect::<Vec<_>>(), ["a", "a"]);
        let folder = report.folder.expect("the result folder");
        assert_eq!(folder.parent(), Some(w.out.as_path()));
        let mut names: Vec<String> =
            fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert_eq!(names.len(), 3, "index plus two sessions: {names:?}");
        assert!(names.contains(&"index.md".to_owned()));
        draw_view(cx, &view);
    }

    #[gpui_kit::test]
    fn nothing_chosen_means_nothing_starts_and_a_second_start_is_ignored(cx: &mut TestAppContext) {
        let w = world(cx);
        let view = dialog(cx, &w, Start::Blank);
        view.update(cx, |v, cx| v.start(w.out.clone(), cx));
        assert!(view.read_with(cx, |v, _| matches!(v.run, Run::Idle)), "no session is chosen");

        view.update(cx, |v, cx| v.toggle(&w.ids[0], true, cx));
        view.update(cx, |v, cx| v.start(w.out.clone(), cx));
        let first = view.read_with(cx, |v, _| match &v.run {
            Run::Working { cancel, .. } => cancel.clone(),
            _ => panic!("it should be running"),
        });
        view.update(cx, |v, cx| {
            v.toggle(&w.ids[1], true, cx);
            v.start(w.out.clone(), cx);
        });
        let second = view.read_with(cx, |v, _| match &v.run {
            Run::Working { cancel, progress } => {
                assert_eq!(progress.total, 1, "the running export keeps its own list");
                cancel.clone()
            }
            _ => panic!("it should still be running"),
        });
        assert!(Arc::ptr_eq(&first, &second));
        cx.run_until_parked();
        assert_eq!(finished(cx, &view).exported(), 1);
    }

    #[gpui_kit::test]
    fn cancelling_leaves_no_file_behind(cx: &mut TestAppContext) {
        let w = world(cx);
        let view = dialog(cx, &w, Start::Blank);
        view.update(cx, |v, cx| {
            v.select_all(true, cx);
            v.start(w.out.clone(), cx);
            v.cancel(cx);
        });
        cx.run_until_parked();

        let report = finished(cx, &view);
        assert_eq!(report.finish, Finish::Cancelled);
        assert!(report.folder.is_none());
        assert!(report.items.iter().all(|item| item.outcome == Outcome::NotRun), "{:?}", report.items);
        assert_eq!(fs::read_dir(&w.out).unwrap().count(), 0, "the temporary folder was removed");
        draw_view(cx, &view);
    }

    #[gpui_kit::test]
    fn closing_the_dialog_stops_a_running_export(cx: &mut TestAppContext) {
        let w = world(cx);
        let view = dialog(cx, &w, Start::Blank);
        view.update(cx, |v, cx| {
            v.select_all(true, cx);
            v.start(w.out.clone(), cx);
        });
        let cancel = view.read_with(cx, |v, _| match &v.run {
            Run::Working { cancel, .. } => cancel.clone(),
            _ => panic!("it should be running"),
        });
        assert!(!cancel.load(Ordering::Relaxed));
        drop(view);
        cx.update(|_| ());
        assert!(cancel.load(Ordering::Relaxed), "dropping the dialog cancels the export");
        cx.run_until_parked();
        assert_eq!(fs::read_dir(&w.out).unwrap().count(), 0, "and the half-written folder is cleaned up");
    }

    /// 导出过程中、结束时会出现的各种界面状态（放在测试宏之外：嵌套太深会超出宏的递归上限）。
    fn sample_states(out: &Path) -> Vec<Run> {
        let item = |outcome| djg_plugins::export::Item {
            id: "x".into(),
            title: "某个对话".into(),
            project: "a".into(),
            created_at: None,
            updated_at: None,
            outcome,
        };
        let exported = Outcome::Exported {
            file: "a.md".into(),
            messages: 2,
            tool_calls: 0,
            images: 0,
            images_skipped: 0,
            through_seq: 3,
            damaged: false,
        };
        let working = |done, total, title: &str, cancelled| Run::Working {
            progress: Progress { done, total, title: title.into() },
            cancel: Arc::new(AtomicBool::new(cancelled)),
        };
        let report = |folder, items, finish| Run::Finished(Report { folder, items, finish });
        vec![
            working(3, 10, "正在处理的对话", false),
            working(0, 0, "", true),
            report(
                Some(out.join("done")),
                vec![item(Outcome::Empty), item(Outcome::Failed("读取失败".into()))],
                Finish::Done,
            ),
            report(None, vec![item(Outcome::NotRun)], Finish::Cancelled),
            report(None, vec![item(exported), item(Outcome::NotRun)], Finish::Aborted("磁盘空间不足".into())),
            Run::Idle,
        ]
    }

    #[gpui_kit::test]
    fn every_state_draws(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = {
            let (model, project) = (w.model.clone(), w.a.clone());
            open(cx, move |_, cx| cx.new(|cx| ExportDialog::new(model, Start::Project(project), cx)))
        };
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);

        for state in sample_states(&w.out) {
            view.update(cx, |v, cx| {
                v.run = state;
                cx.notify();
            });
            draw(cx, window);
        }
        // 没有符合条件的对话时也画得出来
        let old = NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
        view.update(cx, |v, cx| {
            v.range = 3;
            v.custom = Some((old, old));
            v.changed(cx);
        });
        draw(cx, window);
    }

    fn draw_view(cx: &mut TestAppContext, view: &Entity<ExportDialog>) {
        let (window, _kept) = {
            let view = view.clone();
            open(cx, move |_, _| view)
        };
        draw(cx, window);
    }
}

#[cfg(test)]
mod export_dialog_extra_tests {
    use chrono::NaiveDate;
    use djg_core::SessionMeta;

    use super::{Mark, parse_range};

    fn meta() -> SessionMeta {
        serde_json::from_value(serde_json::json!({
            "id": "s1",
            "title": "标题",
            "workspace": "/tmp/project",
            "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-01T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn mark_filters_match_each_independent_session_flag() {
        let plain = meta();
        for mark in Mark::ALL {
            assert_eq!(mark == Mark::All, mark.matches(&plain));
            assert!(!mark.label().is_empty());
        }

        let mut pinned = plain.clone();
        pinned.pinned = true;
        assert!(Mark::Pinned.matches(&pinned));
        assert!(
            !Mark::Scheduled.matches(&pinned) && !Mark::Archived.matches(&pinned) && !Mark::Forked.matches(&pinned)
        );

        let mut scheduled = plain.clone();
        scheduled.schedule_task_id = Some("task-1".into());
        assert!(Mark::Scheduled.matches(&scheduled));
        assert!(!Mark::Pinned.matches(&scheduled));

        let mut archived = plain.clone();
        archived.archived_at = Some(chrono::Utc::now());
        assert!(Mark::Archived.matches(&archived));
        assert!(!Mark::Scheduled.matches(&archived));

        let mut forked = plain;
        forked.forked_from_session_id = Some("parent".into());
        assert!(Mark::Forked.matches(&forked));
        assert!(!Mark::Archived.matches(&forked));
    }

    #[test]
    fn mark_all_is_complete_and_ordered_as_the_dropdown() {
        assert_eq!(Mark::ALL.len(), 5);
        assert!(Mark::ALL[0] == Mark::All);
        for (ix, mark) in Mark::ALL.iter().enumerate() {
            assert_eq!(Mark::ALL.iter().position(|m| m == mark), Some(ix));
        }
    }

    #[test]
    fn parse_range_validates_calendar_days_and_separator_structure() {
        let leap = NaiveDate::from_ymd_opt(2024, 2, 29).unwrap();
        assert_eq!(parse_range("2024-02-29~2024-02-29").unwrap(), (leap, leap));
        assert_eq!(parse_range(" 2024-02-28 ～ 2024-02-29 ").unwrap().1, leap);
        for bad in ["2023-02-29", "2024-02-29~2024-03-01~2024-03-02", "2024/02/29", "", "~", "2024-02-30"] {
            assert!(parse_range(bad).is_err(), "should reject {bad:?}");
        }
    }
}
