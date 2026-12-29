//! 审查本轮：一轮对话里 Agent 用 `edit` / `write` 改过哪些文件、各改了什么、谁改的，
//! 并能把选中的文件整批恢复到这一轮开始前的样子。
//!
//! 怎么串、能不能恢复、怎么写回，规则都在 `djg_plugins::review`（只认 `edit` / `write` 留下的恢复版本，
//! 前后接不上、之后被改过、编辑器里有草稿就不让恢复）；这里管选轮次、选文件、看差异、确认和结果。
//! 命令改了哪些文件没有记录，界面上如实写明，不去猜；Git 只用来补两句旁证（本轮开始前就带着的未提交改动，
//! 以及不是 `edit` / `write` 改的其他未提交改动），不参与恢复，也不提交、不推送。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use chrono::Local;
use djg_plugins::checkpoint::BatchReport;
use djg_plugins::review::{self, Change, FileReview, FileState, Review, Turn, TurnInfo};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::diff::{Diff, DiffFile, DiffMode, DiffParseOptions, DiffState};
use gpui_kit::component::spinner::Spinner;

use crate::diffview;
use crate::git;
use crate::kit::{self, Pick, Segmented, card, dropdown, hint, icon_button, mono, note, tag};
use crate::model::{Model, file_name};
use crate::prelude::*;
use crate::theme::{Tone, tone_colors};

/// 下拉里最多列这么多轮。
const TURNS_SHOWN: usize = 40;
/// 「其他未提交的改动」最多列这么多个文件名。
const OTHERS_SHOWN: usize = 60;

/// 向 Git 问到的、帮着分清「谁改的」的两样东西。拿不到（不是仓库、没装 git）就空着，不影响审查本身。
#[derive(Default)]
struct GitNotes {
    /// 现在有未提交的改动、却不在这一轮 `edit` / `write` 改过的文件里：来源不明（路径相对仓库根目录）。
    others: Vec<String>,
    /// 本轮开始前就已经和 Git 里最近一次提交不一样的文件。
    dirty_before: HashSet<PathBuf>,
    /// 向 Git 问的时候出了错。
    failed: Option<String>,
}

struct Loaded {
    /// 这个对话的各轮，最近的在前。
    turns: Vec<TurnInfo>,
    review: Review,
}

enum Load {
    Loading,
    Ready(Box<Loaded>),
    Failed(String),
}

enum Run {
    Idle,
    /// 点了「恢复」，等用户确认。
    Confirm,
    Working {
        done: usize,
        total: usize,
        file: String,
    },
    Finished {
        ok: bool,
        text: String,
    },
}

enum Msg {
    Progress(usize, usize, PathBuf),
    Done(Result<BatchReport, String>),
}

/// 点开「审查本轮」。
pub fn open(model: Entity<Model>, session_id: String, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ReviewDialog::new(model, session_id, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("审查本轮的文件修改")))
            .w(px(1060.))
            .h(px(680.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

pub(crate) struct ReviewDialog {
    model: Entity<Model>,
    session_id: String,
    /// 审查的是哪一轮（`TurnInfo::first_seq`）；`None` 是最近一轮。
    turn: Option<u64>,
    load: Load,
    git: GitNotes,
    /// 取数的世代：换了一轮、重新检查之后，先前那次的结果作废。
    generation: u64,
    /// 正在重新读（界面上保留旧内容，角上转圈）。
    refreshing: bool,
    /// 下一次读回来时，把所有能恢复的文件重新勾上（换了一轮、恢复完之后）；否则保留用户已有的勾选。
    reset_checks: bool,
    selected: Option<PathBuf>,
    checked: HashSet<PathBuf>,
    state: Entity<DiffState>,
    split: bool,
    /// 选中的文件的差异解析失败时的原因；这时只显示原文。
    patch_error: Option<String>,
    run: Run,
}

impl ReviewDialog {
    fn new(model: Entity<Model>, session_id: String, cx: &mut Context<Self>) -> Self {
        let split = diffview::prefers_split();
        let mode = if split { DiffMode::Split } else { DiffMode::Unified };
        let state = cx.new(|cx| DiffState::new(Vec::new(), cx).with_mode(mode));
        let mut this = Self {
            model,
            session_id,
            turn: None,
            load: Load::Loading,
            git: GitNotes::default(),
            generation: 0,
            refreshing: false,
            reset_checks: true,
            selected: None,
            checked: HashSet::new(),
            state,
            split,
            patch_error: None,
            run: Run::Idle,
        };
        this.reload(cx);
        this
    }

    // ---- 取数 ----

    /// 编辑器里有没保存修改的文件。
    fn drafts(&self, cx: &App) -> HashSet<PathBuf> {
        self.model.read(cx).dirty_files().into_iter().map(|(_, path)| path).collect()
    }

    /// 重新读这一轮（含重新核对磁盘）。读恢复版本、算差异不是瞬间的事，放在后台。
    fn reload(&mut self, cx: &mut Context<Self>) {
        self.generation += 1;
        self.refreshing = true;
        let generation = self.generation;
        let (harness, id, want) = (self.model.read(cx).core.harness.clone(), self.session_id.clone(), self.turn);
        let drafts = self.drafts(cx);
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { fetch(&harness, &id, want, &drafts) }).await;
            let _ = this.update(cx, |this, cx| this.ready(generation, result, cx));
        })
        .detach();
        cx.notify();
    }

    /// 后台读好了：是现在还要的那一次才收下。
    fn ready(&mut self, generation: u64, result: Result<Loaded, String>, cx: &mut Context<Self>) {
        if generation != self.generation || self.working() {
            return;
        }
        self.refreshing = false;
        match result {
            Ok(loaded) => {
                let restorable: HashSet<PathBuf> = loaded
                    .review
                    .files
                    .iter()
                    .filter(|f| f.state() == FileState::Restorable)
                    .map(|f| f.path.clone())
                    .collect();
                self.checked = if self.reset_checks {
                    restorable
                } else {
                    self.checked.intersection(&restorable).cloned().collect()
                };
                self.reset_checks = false;
                self.turn = Some(loaded.review.turn.first_seq);
                let keep = self.selected.as_ref().filter(|p| loaded.review.files.iter().any(|f| &f.path == *p));
                self.selected = keep.cloned().or_else(|| loaded.review.files.first().map(|f| f.path.clone()));
                let touched: Vec<(PathBuf, Option<String>)> =
                    loaded.review.files.iter().map(|f| (f.path.clone(), f.before_text().map(str::to_owned))).collect();
                let workspace = loaded.review.workspace.clone();
                self.load = Load::Ready(Box::new(loaded));
                self.git = GitNotes::default();
                self.show_selected(cx);
                self.ask_git(generation, workspace, touched, cx);
            }
            Err(e) => self.load = Load::Failed(e),
        }
        cx.notify();
    }

    /// 向 Git 问旁证。问得慢（大仓库）也不挡着先把审查结果显示出来。
    fn ask_git(
        &mut self,
        generation: u64,
        workspace: PathBuf,
        touched: Vec<(PathBuf, Option<String>)>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let notes = cx.background_executor().spawn(async move { git_notes(&workspace, &touched) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.git = notes;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 正在写回：这段时间里勾选、换轮次、重新检查都不动，免得界面和实际在写的东西对不上。
    fn working(&self) -> bool {
        matches!(self.run, Run::Working { .. })
    }

    fn loaded(&self) -> Option<&Loaded> {
        match &self.load {
            Load::Ready(loaded) => Some(loaded),
            _ => None,
        }
    }

    fn file(&self, path: &Path) -> Option<&FileReview> {
        self.loaded()?.review.files.iter().find(|f| f.path == path)
    }

    // ---- 动作 ----

    fn choose_turn(&mut self, first_seq: u64, cx: &mut Context<Self>) {
        if self.working() || (self.turn == Some(first_seq) && !matches!(self.load, Load::Failed(_))) {
            return;
        }
        self.turn = Some(first_seq);
        self.selected = None;
        self.reset_checks = true;
        self.run = Run::Idle;
        self.reload(cx);
    }

    fn select_file(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.selected = Some(path);
        self.show_selected(cx);
        cx.notify();
    }

    /// 把选中的文件的差异交给差异组件。
    fn show_selected(&mut self, cx: &mut Context<Self>) {
        self.patch_error = None;
        let parsed = self.selected.as_deref().and_then(|path| self.file(path)).map(|file| {
            let (patch, clipped) = diffview::clip(file.patch.clone());
            let options = DiffParseOptions::new().truncated_hunks(clipped || file.truncated);
            DiffFile::parse_with(&patch, options).map_err(|e| ::djg_l10n::t!("读不懂这份差异：{e}"; e: e))
        });
        let files = match parsed {
            Some(Ok(files)) => files,
            Some(Err(e)) => {
                self.patch_error = Some(e);
                Vec::new()
            }
            None => Vec::new(),
        };
        self.state.update(cx, |state, cx| state.set_files(files, cx));
    }

    fn set_split(&mut self, split: bool, cx: &mut Context<Self>) {
        self.split = split;
        diffview::remember_split(split);
        self.state.update(cx, |state, cx| state.set_mode(if split { DiffMode::Split } else { DiffMode::Unified }, cx));
        cx.notify();
    }

    fn toggle(&mut self, path: &Path, on: bool, cx: &mut Context<Self>) {
        if self.working() {
            return;
        }
        let restorable = self.file(path).is_some_and(|f| f.state() == FileState::Restorable);
        if on && restorable {
            self.checked.insert(path.to_owned());
        } else {
            self.checked.remove(path);
        }
        self.run = Run::Idle;
        cx.notify();
    }

    fn check_all(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.working() {
            return;
        }
        self.checked = match (on, self.loaded()) {
            (true, Some(loaded)) => loaded
                .review
                .files
                .iter()
                .filter(|f| f.state() == FileState::Restorable)
                .map(|f| f.path.clone())
                .collect(),
            _ => HashSet::new(),
        };
        self.run = Run::Idle;
        cx.notify();
    }

    /// 勾选的文件，按路径排序（和恢复的顺序一致）。
    fn chosen(&self) -> Vec<PathBuf> {
        let Some(loaded) = self.loaded() else { return Vec::new() };
        loaded.review.files.iter().filter(|f| self.checked.contains(&f.path)).map(|f| f.path.clone()).collect()
    }

    fn ask(&mut self, cx: &mut Context<Self>) {
        if !self.chosen().is_empty() && !self.working() {
            self.run = Run::Confirm;
            cx.notify();
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        if matches!(self.run, Run::Confirm | Run::Finished { .. }) {
            self.run = Run::Idle;
            cx.notify();
        }
    }

    /// 确认之后开始恢复。写回在后台逐个做，进度一条条报回来。
    fn restore(&mut self, cx: &mut Context<Self>) {
        let paths = self.chosen();
        let Some(loaded) = self.loaded() else { return };
        if paths.is_empty() || self.working() {
            return;
        }
        let review = loaded.review.clone();
        let workspace = review.workspace.clone();
        let harness = self.model.read(cx).core.harness.clone();
        let drafts = self.drafts(cx);
        // 恢复开始时递增 generation，让之前未返回的 reload 结果作废，避免恢复中途被旧刷新覆盖进度。
        self.generation += 1;
        self.refreshing = false;
        self.run = Run::Working { done: 0, total: paths.len(), file: String::new() };

        let (tx, rx) = async_channel::unbounded::<Msg>();
        cx.background_executor()
            .spawn(async move {
                let progress = tx.clone();
                let result = review::restore(&harness, &review, &paths, &drafts, move |done, total, path| {
                    let _ = progress.try_send(Msg::Progress(done, total, path.to_owned()));
                });
                let _ = tx.send(Msg::Done(result)).await;
            })
            .detach();
        cx.spawn(async move |this, cx| {
            while let Ok(msg) = rx.recv().await {
                let alive = this.update(cx, |this, cx| {
                    match msg {
                        Msg::Progress(done, total, path) => {
                            let file = path.strip_prefix(&workspace).unwrap_or(&path).display().to_string();
                            this.run = Run::Working { done, total, file };
                        }
                        Msg::Done(result) => this.finish(&workspace, result, cx),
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

    fn finish(&mut self, workspace: &Path, result: Result<BatchReport, String>, cx: &mut Context<Self>) {
        self.run = match result {
            Err(reason) => Run::Finished { ok: false, text: reason },
            Ok(report) => match report.error(workspace) {
                Some(text) => Run::Finished { ok: false, text },
                None if report.restored.is_empty() => {
                    Run::Finished { ok: true, text: ::djg_l10n::t!("没有需要恢复的文件。").to_owned() }
                }
                None => Run::Finished {
                    ok: true,
                    text: ::djg_l10n::t!("已把 {n} 个文件恢复到本轮开始前的样子。"; n: report.restored.len()),
                },
            },
        };
        // 不管成没成功，磁盘都可能变了：重新核对，结果卡片留着
        self.reset_checks = true;
        self.reload(cx);
    }

    // ---- 画 ----

    fn turn_picker(&self, loaded: &Loaded, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let current = loaded.review.turn.first_seq;
        let label = |turn: &TurnInfo| {
            let when = turn.started_at.with_timezone(&Local).format("%m-%d %H:%M");
            let prompt = if turn.prompt.is_empty() {
                ::djg_l10n::t!("（没有文字）").to_owned()
            } else {
                turn.prompt.clone()
            };
            ::djg_l10n::t!("{when} · {prompt}（{n} 次修改）"; when: when, prompt: prompt, n: turn.edits)
        };
        let items: Vec<(String, bool, Pick)> = shown_turns(&loaded.turns, current)
            .into_iter()
            .map(|turn| {
                let (view, first_seq) = (view.clone(), turn.first_seq);
                let pick: Pick = Rc::new(move |_: &mut Window, cx: &mut App| {
                    view.update(cx, |this, cx| this.choose_turn(first_seq, cx))
                });
                (label(turn), turn.first_seq == current, pick)
            })
            .collect();
        let shown = loaded.turns.iter().find(|t| t.first_seq == current).map(label).unwrap_or_default();
        div().max_w(px(560.)).min_w_0().child(dropdown("review-turn", shown, items)).into_any_element()
    }

    fn header(&self, loaded: &Loaded, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let review = &loaded.review;
        let (added, removed) = review.totals();
        let dark = cx.theme().is_dark();
        let summary = if review.files.is_empty() {
            ::djg_l10n::t!("这一轮没有用 edit / write 改过文件").to_owned()
        } else {
            ::djg_l10n::t!("改了 {n} 个文件"; n: review.files.len())
        };
        h_flex()
            .gap_3()
            .px_4()
            .py_3()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(self.turn_picker(loaded, cx))
            .child(div().text_sm().font_semibold().child(summary))
            .when(!review.files.is_empty(), |row| {
                row.child(div().text_sm().text_color(tone_colors(Tone::Good, dark).1).child(format!("+{added}")))
                    .child(div().text_sm().text_color(tone_colors(Tone::Bad, dark).1).child(format!("−{removed}")))
            })
            .when(!review.subtasks.is_empty(), |row| {
                row.child(note(::djg_l10n::t!("含 {n} 个子任务"; n: review.subtasks.len()), cx))
            })
            .child(div().flex_1())
            .when(self.refreshing, |row| row.child(Spinner::new().color(cx.theme().primary)))
            .child(
                Button::new("review-refresh")
                    .small()
                    .outline()
                    .label(::djg_l10n::t!("重新检查"))
                    .tooltip(::djg_l10n::t!("重新读一遍磁盘上的文件和编辑器里的草稿，看现在哪些还能恢复"))
                    .disabled(matches!(self.run, Run::Working { .. }))
                    .on_click(move |_, _, cx| view.update(cx, |this, cx| this.reload(cx))),
            )
            .into_any_element()
    }

    fn chip(&self, file: &FileReview, cx: &App) -> impl IntoElement {
        match file.state() {
            FileState::Blocked(block) => tag(Tone::Warn, block.short(), cx),
            FileState::AlreadyBefore => tag(Tone::Quiet, ::djg_l10n::t!("已是本轮前的样子"), cx),
            FileState::Restorable => match file.change {
                Change::Created => tag(Tone::Good, ::djg_l10n::t!("新建"), cx),
                _ => tag(Tone::Info, ::djg_l10n::t!("已修改"), cx),
            },
        }
    }

    fn list(&self, loaded: &Loaded, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let theme = cx.theme();
        let dark = theme.is_dark();
        let rows = loaded.review.files.iter().enumerate().map(|(ix, file)| {
            let path = file.path.clone();
            let restorable = file.state() == FileState::Restorable;
            let on = self.checked.contains(&path);
            let selected = self.selected.as_ref() == Some(&path);
            let rel = Path::new(&file.shown);
            let dir = rel.parent().map(|p| p.display().to_string()).filter(|p| !p.is_empty());
            h_flex()
                .gap_2()
                .items_center()
                .px_2()
                .py_1p5()
                .rounded(px(6.))
                .when(selected, |row| row.bg(theme.muted.opacity(0.6)))
                .child(Checkbox::new(("review-check", ix)).checked(on).disabled(!restorable).on_change({
                    let (view, path) = (view.clone(), path.clone());
                    move |on, _, cx| {
                        let on = *on;
                        view.update(cx, |this, cx| this.toggle(&path, on, cx))
                    }
                }))
                .child(
                    v_flex()
                        .id(("review-file", ix))
                        .flex_1()
                        .min_w_0()
                        .cursor_pointer()
                        .on_click({
                            let (view, path) = (view.clone(), path.clone());
                            move |_, _, cx| view.update(cx, |this, cx| this.select_file(path.clone(), cx))
                        })
                        .child(div().truncate().text_sm().child(file_name(rel)))
                        .children(dir.map(|dir| div().truncate().child(note(dir, cx))))
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .text_xs()
                                .child(
                                    div().text_color(tone_colors(Tone::Good, dark).1).child(format!("+{}", file.added)),
                                )
                                .child(
                                    div()
                                        .text_color(tone_colors(Tone::Bad, dark).1)
                                        .child(format!("−{}", file.removed)),
                                )
                                .child(self.chip(file, cx)),
                        ),
                )
        });
        let (all, none) = (view.clone(), view.clone());
        let restorable = loaded.review.files.iter().filter(|f| f.state() == FileState::Restorable).count();
        v_flex()
            .w(px(340.))
            .flex_shrink_0()
            .min_h_0()
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .items_center()
                    .child(note(
                        ::djg_l10n::t!("已选 {chosen} / 可恢复 {n}"; chosen: self.chosen().len(), n: restorable),
                        cx,
                    ))
                    .child(div().flex_1())
                    .child(
                        Button::new("review-all")
                            .xsmall()
                            .outline()
                            .label(::djg_l10n::t!("全选"))
                            .disabled(restorable == 0)
                            .on_click(move |_, _, cx| all.update(cx, |this, cx| this.check_all(true, cx))),
                    )
                    .child(
                        Button::new("review-none")
                            .xsmall()
                            .ghost()
                            .label(::djg_l10n::t!("全不选"))
                            .disabled(self.checked.is_empty())
                            .on_click(move |_, _, cx| none.update(cx, |this, cx| this.check_all(false, cx))),
                    ),
            )
            .child(
                v_flex()
                    .id("review-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap_0p5()
                    .px_2()
                    .pb_2()
                    .children(rows),
            )
            .into_any_element()
    }

    fn edits(&self, file: &FileReview, cx: &Context<Self>) -> AnyElement {
        let rows = file.edits.iter().enumerate().map(|(ix, edit)| {
            let when = edit.at.with_timezone(&Local).format("%H:%M:%S").to_string();
            let from = edit.subtask.as_ref().map(|title| ::djg_l10n::t!("子任务「{title}」"; title: title));
            h_flex()
                .gap_2()
                .items_center()
                .text_xs()
                .child(div().w(px(18.)).flex_shrink_0().child(note(format!("{}.", ix + 1), cx)))
                .child(mono(edit.tool.clone(), cx).text_xs())
                .child(note(when, cx))
                .child(note(format!("+{} −{}", edit.added, edit.removed), cx))
                .children(from.map(|from| tag(Tone::Quiet, from, cx)))
                .children(edit.unprotected.as_ref().map(|block| tag(Tone::Warn, block.short(), cx)))
        });
        v_flex().gap_0p5().children(rows).into_any_element()
    }

    fn detail(&self, loaded: &Loaded, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let Some(file) = self.selected.as_deref().and_then(|path| loaded.review.files.iter().find(|f| f.path == path))
        else {
            return div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .px_8()
                .child(hint(
                    ::djg_l10n::t!(
                        "这里只列出 edit / write 工具改过的文件。命令（比如构建、格式化脚本）改了什么没有记录，不会出现在这里。"
                    ),
                    cx,
                ))
                .into_any_element();
        };
        let view = cx.entity();
        let model = self.model.clone();
        let path = file.path.clone();
        let dirty_before = self.git.dirty_before.contains(&file.path);
        let note_line = match file.state() {
            FileState::Blocked(block) => Some((Tone::Warn, ::djg_l10n::t!("不能恢复：{why}"; why: block.reason()))),
            FileState::AlreadyBefore => Some((
                Tone::Quiet,
                ::djg_l10n::t!(
                    "这个文件已经是本轮开始前的样子（改回去了、恢复过，或者新建的文件已经不在了），不需要恢复。"
                )
                .to_owned(),
            )),
            FileState::Restorable => None,
        };
        let body: AnyElement = if let Some(e) = &self.patch_error {
            v_flex()
                .gap_2()
                .p_3()
                .child(div().text_sm().text_color(tone_colors(Tone::Bad, dark).1).child(e.clone()))
                .child(mono(file.patch.clone(), cx).text_xs())
                .into_any_element()
        } else if file.patch.is_empty() {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px_8()
                .child(hint(
                    match file.change {
                        Change::Created => ::djg_l10n::t!("新建了一个空文件，没有可显示的行。"),
                        _ => ::djg_l10n::t!("前后内容一样，没有行级的差异。"),
                    },
                    cx,
                ))
                .into_any_element()
        } else {
            Diff::new(&self.state)
                .size_full()
                .header_visible(file.edits.len() > 1 && !file.net)
                .soft_wrap(false)
                .into_any_element()
        };
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(
                h_flex()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(Icon::new(kit::file_icon(&file.path)).size_4().text_color(theme.muted_foreground))
                    .child(div().min_w_0().truncate().font_medium().child(file.shown.clone()))
                    .child(self.chip(file, cx))
                    .when(dirty_before, |row| {
                        row.child(
                            div()
                                .id("review-dirty-before")
                                .tooltip(|window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new(::djg_l10n::t!(
                                        "本轮开始前，这个文件就已经和 Git 里最近一次提交不一样。下面的差异只算本轮 Agent 的修改。"
                                    ))
                                    .build(window, cx)
                                })
                                .child(tag(Tone::Quiet, ::djg_l10n::t!("本轮前已有未提交的改动"), cx)),
                        )
                    })
                    .child(div().flex_1())
                    .child(icon_button(
                        "review-open-file",
                        IconName::FilePen,
                        ::djg_l10n::t!("在编辑器里打开这个文件"),
                        move |_, _, cx| {
                            let path = path.clone();
                            model.update(cx, |m, cx| m.open_file(path, false, cx))
                        },
                    ))
                    .child(
                        Segmented::new(
                            "review-mode",
                            [::djg_l10n::t!("统一"), ::djg_l10n::t!("并排")],
                            usize::from(self.split),
                        )
                        .compact()
                        .on_select(move |ix, _, cx| {
                            let split = *ix == 1;
                            view.update(cx, |this, cx| this.set_split(split, cx))
                        }),
                    ),
            )
            .child(div().px_4().py_2().child(self.edits(file, cx)))
            .children(note_line.map(|(tone, text)| {
                let (wash, ink, _) = tone_colors(tone, dark);
                div().mx_4().mb_2().px_3().py_2().rounded(px(8.)).bg(wash).text_xs().text_color(ink).child(text)
            }))
            .when(!file.net, |col| {
                col.child(
                    div().mx_4().mb_2().child(note(
                        ::djg_l10n::t!("这个文件没有能首尾接上的恢复版本，下面是各次修改的差异，不是整轮的净差异。"),
                        cx,
                    )),
                )
            })
            .child(div().flex_1().min_h_0().border_t_1().border_color(theme.border).child(body))
            .into_any_element()
    }

    /// 底部的说明：这份审查看得到什么、看不到什么，以及 Git 的旁证。
    fn notes(&self, loaded: &Loaded, cx: &Context<Self>) -> AnyElement {
        let review = &loaded.review;
        let dark = cx.theme().is_dark();
        let others = &self.git.others;
        v_flex()
            .gap_1()
            .px_4()
            .py_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(note(
                if review.commands > 0 {
                    ::djg_l10n::t!(
                        "本轮还运行了 {n} 条命令。命令改了哪些文件没有记录，所以不在上面的列表里；列表里只有 edit / write 改过的文件。恢复也只处理这些文件。";
                        n: review.commands
                    )
                } else {
                    ::djg_l10n::t!("列表里只有 edit / write 工具改过的文件；命令改了哪些文件没有记录。").to_owned()
                },
                cx,
            ))
            .children(review.warnings.iter().map(|warning| {
                div().text_xs().text_color(tone_colors(Tone::Warn, dark).1).child(warning.clone())
            }))
            .children(self.git.failed.as_ref().map(|e| note(::djg_l10n::t!("没能向 Git 核对：{e}"; e: e), cx)))
            .when(!others.is_empty(), |col| {
                let shown = others.iter().take(OTHERS_SHOWN).cloned().collect::<Vec<_>>().join("   ");
                col.child(note(
                    ::djg_l10n::t!(
                        "工作区里还有 {n} 个文件有未提交的改动，不是这一轮 edit / write 改的（可能是你改的、命令改的，或者本轮之前就有）。它们不会被恢复，也不算 Agent 的改动："; n: others.len()
                    ),
                    cx,
                ))
                .child(div().id("review-others").max_h(px(48.)).overflow_y_scroll().child(mono(shown, cx).text_xs()))
            })
            .into_any_element()
    }

    fn actions(&self, loaded: &Loaded, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let dark = cx.theme().is_dark();
        let chosen = self.chosen();
        let busy = self.model.read(cx).is_busy(&self.session_id);
        let result = match &self.run {
            Run::Finished { ok, text } => {
                let tone = if *ok { Tone::Good } else { Tone::Bad };
                let (wash, ink, _) = tone_colors(tone, dark);
                let again = view.clone();
                Some(
                    h_flex()
                        .gap_3()
                        .items_start()
                        .px_3()
                        .py_2()
                        .rounded(px(8.))
                        .bg(wash)
                        .text_sm()
                        .text_color(ink)
                        .child(div().flex_1().min_w_0().child(text.clone()))
                        .child(
                            Button::new("review-result-ok")
                                .xsmall()
                                .ghost()
                                .label(::djg_l10n::t!("知道了"))
                                .on_click(move |_, _, cx| again.update(cx, |this, cx| this.dismiss(cx))),
                        ),
                )
            }
            _ => None,
        };
        let bar: AnyElement = match &self.run {
            Run::Working { done, total, file } => {
                let ratio = if *total == 0 { 0. } else { *done as f32 / *total as f32 };
                v_flex()
                    .gap_1()
                    .child(div().text_sm().child(::djg_l10n::t!(
                        "正在恢复（第 {n} / {total} 个）：{file}"; n: (*done + 1).min(*total), total: total, file: file
                    )))
                    .child(
                        div()
                            .h(px(6.))
                            .w_full()
                            .rounded_full()
                            .bg(cx.theme().muted)
                            .child(div().h_full().w(relative(ratio)).rounded_full().bg(cx.theme().primary)),
                    )
                    .child(note(
                        ::djg_l10n::t!(
                            "多个文件是一个一个写回的，不是一次性完成；中途出错会停下，并列出已恢复和没处理的文件。"
                        ),
                        cx,
                    ))
                    .into_any_element()
            }
            Run::Confirm => {
                let names = chosen
                    .iter()
                    .take(8)
                    .map(|p| p.strip_prefix(&loaded.review.workspace).unwrap_or(p).display().to_string());
                let more = chosen.len().saturating_sub(8);
                let (go, cancel) = (view.clone(), view.clone());
                v_flex()
                    .gap_2()
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!(
                        "把这 {n} 个文件恢复到本轮开始前的样子？"; n: chosen.len()
                    )))
                    .child(div().text_xs().child(mono(names.collect::<Vec<_>>().join("\n"), cx).text_xs()))
                    .when(more > 0, |col| col.child(note(::djg_l10n::t!("还有 {n} 个"; n: more), cx)))
                    .child(note(
                        ::djg_l10n::t!(
                            "本轮新建的文件会移到这个对话的附件文件夹里，不会直接删掉。只改工作区里的文件，不会提交，也不会推送。恢复前会再核对一遍磁盘，只要有一个文件在这之后被改过，就一个都不动。"
                        ),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new("review-confirm")
                                    .danger()
                                    .label(::djg_l10n::t!("恢复"))
                                    .on_click(move |_, _, cx| go.update(cx, |this, cx| this.restore(cx))),
                            )
                            .child(
                                Button::new("review-cancel")
                                    .outline()
                                    .label(::djg_l10n::t!("取消"))
                                    .on_click(move |_, _, cx| cancel.update(cx, |this, cx| this.dismiss(cx))),
                            ),
                    )
                    .into_any_element()
            }
            _ => {
                let n = chosen.len();
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(div().flex_1().child(note(
                        if busy {
                            ::djg_l10n::t!("对话还在进行，等它结束后才能恢复。")
                        } else {
                            ::djg_l10n::t!("恢复只改工作区里的文件，不会提交，也不会推送。")
                        },
                        cx,
                    )))
                    .child(
                        Button::new("review-restore")
                            .primary()
                            .label(if n > 0 {
                                ::djg_l10n::t!("恢复选中的 {n} 个文件…"; n: n)
                            } else {
                                ::djg_l10n::t!("恢复选中的文件…").to_owned()
                            })
                            .disabled(n == 0 || busy)
                            .on_click(move |_, _, cx| view.update(cx, |this, cx| this.ask(cx))),
                    )
                    .into_any_element()
            }
        };
        v_flex()
            .gap_2()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .children(result)
            .child(bar)
            .into_any_element()
    }
}

impl Render for ReviewDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        match &self.load {
            Load::Loading => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().color(theme.primary))
                .into_any_element(),
            Load::Failed(e) => v_flex()
                .size_full()
                .gap_3()
                .items_center()
                .justify_center()
                .px_8()
                .child(div().text_sm().text_color(tone_colors(Tone::Bad, theme.is_dark()).1).child(e.clone()))
                .child({
                    let view = cx.entity();
                    Button::new("review-retry")
                        .outline()
                        .label(::djg_l10n::t!("重试"))
                        .on_click(move |_, _, cx| view.update(cx, |this, cx| this.reload(cx)))
                })
                .into_any_element(),
            Load::Ready(loaded) => v_flex()
                .size_full()
                .min_h_0()
                .child(self.header(loaded, cx))
                .child(if loaded.review.files.is_empty() {
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .px_8()
                        .child(card(cx).child(hint(
                            ::djg_l10n::t!(
                                "这一轮没有用 edit / write 工具改过文件。可以在上面选别的轮次；命令改了什么没有记录，这里看不到。"
                            ),
                            cx,
                        )))
                        .into_any_element()
                } else {
                    h_flex()
                        .flex_1()
                        .min_h_0()
                        .child(self.list(loaded, cx))
                        .child(self.detail(loaded, cx))
                        .into_any_element()
                })
                .child(self.notes(loaded, cx))
                .child(self.actions(loaded, cx))
                .into_any_element(),
        }
    }
}

/// 下拉里列出的轮次：最近一轮一定在，其余只列改过文件（含子任务改的）的；正在看的那一轮也一定在。
fn shown_turns(turns: &[TurnInfo], current: u64) -> Vec<&TurnInfo> {
    let mut shown: Vec<&TurnInfo> = turns
        .iter()
        .enumerate()
        .filter(|(ix, turn)| *ix == 0 || turn.edits > 0 || turn.subtasks > 0)
        .map(|(_, turn)| turn)
        .take(TURNS_SHOWN)
        .collect();
    if !shown.iter().any(|turn| turn.first_seq == current)
        && let Some(turn) = turns.iter().find(|turn| turn.first_seq == current)
    {
        shown.push(turn);
    }
    shown
}

// ---- 后台 ----

/// 读审查结果：先列各轮，再审查要看的那一轮（没指定就是最近一轮），最后核对磁盘与草稿。
fn fetch(
    harness: &djg_core::Harness,
    id: &str,
    want: Option<u64>,
    drafts: &HashSet<PathBuf>,
) -> Result<Loaded, String> {
    let turns = review::turns(harness, id)?;
    let info = want
        .and_then(|first| turns.iter().find(|t| t.first_seq == first))
        .or(turns.first())
        .ok_or_else(|| ::djg_l10n::t!("这个对话里还没有任何一轮。").to_owned())?;
    let mut review = review::build(harness, id, &Turn::Seq { from: info.first_seq, to: info.last_seq })?;
    review.refresh(drafts);
    Ok(Loaded { turns, review })
}

/// 统一换行再比：Git 可能按设置把换行规整过，不能因此把没改的文件说成改过。
fn same_text(a: &str, b: &str) -> bool {
    a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}

/// 向 Git 问两件事：现在还有哪些文件有未提交的改动却不是这一轮 `edit` / `write` 改的；
/// 这一轮改过的文件，开始前是不是就已经和最近一次提交不一样。不在仓库里就什么都不说。
fn git_notes(workspace: &Path, touched: &[(PathBuf, Option<String>)]) -> GitNotes {
    let mut notes = GitNotes::default();
    let status = match git::status(workspace) {
        Ok(Some(status)) => status,
        Ok(None) => return notes,
        Err(e) => {
            notes.failed = Some(e);
            return notes;
        }
    };
    let paths: HashSet<&PathBuf> = touched.iter().map(|(path, _)| path).collect();
    notes.others = status
        .changes
        .iter()
        .filter(|c| !paths.contains(&status.toplevel.join(&c.path)))
        .map(|c| c.path.clone())
        .collect();
    for (path, before) in touched {
        let (Some(before), Ok(rel)) = (before, path.strip_prefix(&status.toplevel)) else { continue };
        if let Ok(Some(head)) = git::head_file(&status.toplevel, rel)
            && !same_text(&head, before)
        {
            notes.dirty_before.insert(path.clone());
        }
    }
    notes
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    use djg_core::tool::{ToolContext, ToolKind};
    use djg_core::{EventKind, Harness, Part, Session};
    use djg_plugins::review::{Block, FileState};
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, Window, div,
    };
    use serde_json::{Value, json};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`，
    // `#[gpui_kit::test]` 展开出来的 `#[test]` 就会无限递归下去
    use super::{GitNotes, Load, ReviewDialog, Run, TURNS_SHOWN, TurnInfo, git_notes, same_text, shown_turns};
    use crate::model::Model;
    use crate::testkit::{Rig, boot, draw, open};

    /// 一个临时工作区加一个对话。工具是引擎里注册的真 `write` / `edit`，调用和结果像引擎那样记进会话日志，
    /// 所以审查读到的事件和恢复版本跟正式使用时一样。
    struct World {
        /// 留着它，临时数据目录才不会在测试中途被清掉。
        _rig: Rig,
        model: Entity<Model>,
        harness: Harness,
        workspace: PathBuf,
        session: Arc<Session>,
    }

    impl World {
        fn path(&self, rel: &str) -> PathBuf {
            self.workspace.join(rel)
        }

        fn read(&self, rel: &str) -> String {
            fs::read_to_string(self.path(rel)).unwrap()
        }

        /// 用户发了一条消息，开始新的一轮。
        fn say(&self, text: &str) {
            self.session.append(EventKind::UserMessage {
                parts: vec![Part::text(text)],
                injected: false,
                queued_id: None,
                model: None,
            });
        }

        fn tool(&self, name: &str, kind: ToolKind, args: Value) {
            let tool = self.harness.tools().get(name).expect("the tool is registered");
            let call_id = djg_core::new_id();
            self.session.append(EventKind::ToolCall {
                call_id: call_id.clone(),
                name: name.into(),
                arguments: args.clone(),
                tool_kind: kind,
                summary: String::new(),
            });
            let cx = ToolContext {
                harness: self.harness.clone(),
                session: self.session.clone(),
                call_id: call_id.clone(),
                cancel: Default::default(),
                workspace: self.workspace.clone(),
                observer: Arc::default(),
                depth: 0,
                root_run_id: None,
            };
            // 改已有的文件之前，工具要求这个文件读过：照实记下磁盘上现在的内容
            if let Some(raw) = args["path"].as_str() {
                let path = cx.resolve_path(raw);
                if let Ok(bytes) = fs::read(&path) {
                    cx.observer.record_content(&path, &bytes);
                }
            }
            let out = self.harness.runtime().block_on(tool.execute(args, cx));
            assert!(!out.is_error, "{}", out.text);
            self.session.append(EventKind::ToolResult {
                call_id,
                name: name.into(),
                content: out.text.clone(),
                is_error: out.is_error,
                status: None,
                display: out.display.clone(),
                duration_ms: 0,
                images: Vec::new(),
            });
        }

        fn write(&self, rel: &str, content: &str) {
            self.tool("write", ToolKind::Edit, json!({"path": rel, "content": content}));
        }

        fn edit(&self, rel: &str, old: &str, new: &str) {
            self.tool("edit", ToolKind::Edit, json!({"path": rel, "old_string": old, "new_string": new}));
        }

        /// 跑了一条命令（只记调用，命令改了什么没有记录）。
        fn command(&self) {
            self.session.append(EventKind::ToolCall {
                call_id: djg_core::new_id(),
                name: "bash".into(),
                arguments: json!({"command": "make"}),
                tool_kind: ToolKind::Execute,
                summary: String::new(),
            });
        }
    }

    /// 两轮：第一轮写了 a.txt 和 keep.txt；第二轮（最近一轮）改了 a.txt、新建了 b.txt。
    fn world(cx: &mut TestAppContext) -> World {
        let (rig, core) = boot(&[]);
        let workspace = rig.dir.join("work");
        fs::create_dir_all(&workspace).unwrap();
        let harness = core.harness.clone();
        let session = harness.new_session(workspace.clone()).unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        // 窗口打开时才读会话列表
        model.update(cx, |m, _| m.show_active());
        let w = World { _rig: rig, model, harness, workspace, session };
        w.say("第一轮：写两个文件");
        w.write("a.txt", "a1\n");
        w.write("keep.txt", "k1\n");
        w.say("第二轮：改 a，新建 b");
        w.edit("a.txt", "a1", "a2");
        w.write("b.txt", "b\n");
        w
    }

    fn dialog(cx: &mut TestAppContext, w: &World) -> (AnyWindowHandle, Entity<ReviewDialog>) {
        let (model, id) = (w.model.clone(), w.session.id.clone());
        let (window, view) = open(cx, move |_, cx| cx.new(|cx| ReviewDialog::new(model, id, cx)));
        cx.run_until_parked();
        draw(cx, window);
        (window, view)
    }

    /// 审查里的各文件（相对路径、状态），顺序和界面一致。
    fn files(cx: &mut TestAppContext, view: &Entity<ReviewDialog>) -> Vec<(String, FileState)> {
        view.read_with(cx, |v, _| match &v.load {
            Load::Ready(loaded) => loaded.review.files.iter().map(|f| (f.shown.clone(), f.state())).collect(),
            Load::Loading => panic!("still loading"),
            Load::Failed(e) => panic!("failed: {e}"),
        })
    }

    fn checked(cx: &mut TestAppContext, view: &Entity<ReviewDialog>) -> Vec<String> {
        let (workspace, mut paths) = view.read_with(cx, |v, _| {
            let workspace = match &v.load {
                Load::Ready(loaded) => loaded.review.workspace.clone(),
                _ => PathBuf::new(),
            };
            (workspace, v.chosen())
        });
        paths.sort();
        paths.iter().map(|p| p.strip_prefix(&workspace).unwrap().display().to_string()).collect()
    }

    fn state_of(cx: &mut TestAppContext, view: &Entity<ReviewDialog>, rel: &str) -> FileState {
        files(cx, view).into_iter().find(|(name, _)| name == rel).unwrap_or_else(|| panic!("{rel} is not listed")).1
    }

    fn finished(cx: &mut TestAppContext, view: &Entity<ReviewDialog>) -> (bool, String) {
        view.read_with(cx, |v, _| match &v.run {
            Run::Finished { ok, text } => (*ok, text.clone()),
            Run::Idle => panic!("nothing happened"),
            Run::Confirm => panic!("still waiting for the confirmation"),
            Run::Working { .. } => panic!("still restoring"),
        })
    }

    fn pick(cx: &mut TestAppContext, view: &Entity<ReviewDialog>, rel: &str, on: bool) {
        let path = view.read_with(cx, |v, _| match &v.load {
            Load::Ready(loaded) => loaded.review.files.iter().find(|f| f.shown == rel).unwrap().path.clone(),
            _ => panic!("not loaded"),
        });
        view.update(cx, |v, cx| v.toggle(&path, on, cx));
    }

    #[gpui_kit::test]
    fn it_lists_the_latest_turns_files_and_selects_the_restorable_ones(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        assert_eq!(
            files(cx, &view),
            vec![("a.txt".into(), FileState::Restorable), ("b.txt".into(), FileState::Restorable)],
            "only what the latest turn changed, not keep.txt from the first one"
        );
        assert_eq!(checked(cx, &view), ["a.txt", "b.txt"]);
        let selected = view.read_with(cx, |v, _| v.selected.clone());
        assert_eq!(selected, Some(w.path("a.txt")), "the first file is shown");
        // 差异组件拿到了选中文件的差异
        let shown = view.read_with(cx, |v, cx| v.state.read(cx).files().len());
        assert_eq!(shown, 1);

        // 切到并排再画
        view.update(cx, |v, cx| v.set_split(true, cx));
        draw(cx, window);
        view.update(cx, |v, cx| v.set_split(false, cx));
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn choosing_another_turn_loads_it(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        let first = view.read_with(cx, |v, _| match &v.load {
            Load::Ready(loaded) => loaded.turns.last().unwrap().first_seq,
            _ => panic!("not loaded"),
        });
        // 选已经在看的这一轮不用重新读
        let (turn, generation) = view.read_with(cx, |v, _| (v.turn.unwrap(), v.generation));
        view.update(cx, |v, cx| v.choose_turn(turn, cx));
        assert_eq!(view.read_with(cx, |v, _| v.generation), generation);

        view.update(cx, |v, cx| v.choose_turn(first, cx));
        cx.run_until_parked();
        draw(cx, window);
        let listed = files(cx, &view);
        assert_eq!(listed.len(), 2, "the first turn wrote a.txt and keep.txt: {listed:?}");
        assert_eq!(listed[0].0, "a.txt");
        assert!(
            matches!(listed[0].1, FileState::Blocked(Block::Changed(_))),
            "the second turn changed a.txt again, so the first turn's version is no longer what is on disk: {listed:?}"
        );
        assert_eq!(listed[1], ("keep.txt".into(), FileState::Restorable));
        assert_eq!(view.read_with(cx, |v, _| v.turn), Some(first));
        assert_eq!(checked(cx, &view), ["keep.txt"], "a new turn starts with everything restorable checked");
    }

    #[gpui_kit::test]
    fn only_the_checked_files_are_restored(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        pick(cx, &view, "a.txt", false);
        assert_eq!(checked(cx, &view), ["b.txt"]);

        view.update(cx, |v, cx| v.ask(cx));
        assert!(view.read_with(cx, |v, _| matches!(v.run, Run::Confirm)));
        draw(cx, window);
        assert_eq!(w.read("a.txt"), "a2\n", "asking does not write anything");
        assert!(w.path("b.txt").exists());

        view.update(cx, |v, cx| v.restore(cx));
        cx.run_until_parked();
        draw(cx, window);
        let (ok, text) = finished(cx, &view);
        assert!(ok, "{text}");
        assert!(!w.path("b.txt").exists(), "the new file is gone");
        assert_eq!(w.read("a.txt"), "a2\n", "the unchecked file is left alone");
        // 重新核对之后：b 已经是本轮前的样子（不存在），a 仍然可以恢复；勾选清空前重新给出默认
        assert_eq!(state_of(cx, &view, "b.txt"), FileState::AlreadyBefore);
        assert_eq!(state_of(cx, &view, "a.txt"), FileState::Restorable);
        assert_eq!(checked(cx, &view), ["a.txt"]);
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn restoring_everything_goes_back_to_before_the_turn(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        view.update(cx, |v, cx| {
            v.ask(cx);
            v.restore(cx);
        });
        cx.run_until_parked();
        draw(cx, window);
        let (ok, text) = finished(cx, &view);
        assert!(ok, "{text}");
        assert_eq!(w.read("a.txt"), "a1\n");
        assert!(!w.path("b.txt").exists());
        assert_eq!(w.read("keep.txt"), "k1\n", "files from earlier turns are not touched");
        assert!(files(cx, &view).iter().all(|(_, state)| *state == FileState::AlreadyBefore));
        assert!(checked(cx, &view).is_empty());

        // 点「知道了」
        view.update(cx, |v, cx| v.dismiss(cx));
        assert!(view.read_with(cx, |v, _| matches!(v.run, Run::Idle)));
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn a_file_changed_after_the_turn_cannot_be_checked(cx: &mut TestAppContext) {
        let w = world(cx);
        fs::write(w.path("a.txt"), "someone else\n").unwrap();
        let (window, view) = dialog(cx, &w);
        assert!(matches!(state_of(cx, &view, "a.txt"), FileState::Blocked(Block::Changed(_))));
        assert_eq!(state_of(cx, &view, "b.txt"), FileState::Restorable);
        assert_eq!(checked(cx, &view), ["b.txt"], "a blocked file starts unchecked");

        pick(cx, &view, "a.txt", true);
        assert_eq!(checked(cx, &view), ["b.txt"], "and cannot be checked");
        view.update(cx, |v, cx| v.check_all(true, cx));
        assert_eq!(checked(cx, &view), ["b.txt"], "not even by select all");
        draw(cx, window);

        // 点中被拦下的文件也画得出来
        let path = w.path("a.txt");
        view.update(cx, |v, cx| v.select_file(path, cx));
        draw(cx, window);
        assert_eq!(w.read("a.txt"), "someone else\n");
    }

    #[gpui_kit::test]
    fn a_change_after_the_dialog_loaded_stops_the_whole_batch(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        assert_eq!(checked(cx, &view), ["a.txt", "b.txt"]);
        // 窗口开着的时候，a.txt 被别处改了
        fs::write(w.path("a.txt"), "changed meanwhile\n").unwrap();

        view.update(cx, |v, cx| {
            v.ask(cx);
            v.restore(cx);
        });
        cx.run_until_parked();
        draw(cx, window);
        let (ok, text) = finished(cx, &view);
        assert!(!ok, "{text}");
        assert!(text.contains("a.txt"), "the report names the file: {text}");
        assert!(w.path("b.txt").exists(), "nothing was restored, not even the file that was fine");
        assert_eq!(w.read("a.txt"), "changed meanwhile\n");
        // 失败之后重新核对：a 被拦下，b 仍然可以恢复
        assert!(matches!(state_of(cx, &view, "a.txt"), FileState::Blocked(Block::Changed(_))));
        assert_eq!(state_of(cx, &view, "b.txt"), FileState::Restorable);
    }

    #[gpui_kit::test]
    fn an_unsaved_draft_in_the_editor_blocks_that_file(cx: &mut TestAppContext) {
        let w = world(cx);
        let a = w.path("a.txt");
        w.model.update(cx, |m, cx| {
            m.open_file(a.clone(), false, cx);
            m.set_file_dirty(&a, true, cx);
        });
        let (window, view) = dialog(cx, &w);
        assert_eq!(state_of(cx, &view, "a.txt"), FileState::Blocked(Block::Draft));
        assert_eq!(checked(cx, &view), ["b.txt"]);
        draw(cx, window);

        // 草稿保存或丢掉之后，重新检查就放行了
        w.model.update(cx, |m, cx| m.set_file_dirty(&a, false, cx));
        view.update(cx, |v, cx| v.reload(cx));
        cx.run_until_parked();
        assert_eq!(state_of(cx, &view, "a.txt"), FileState::Restorable);
        // 重新检查不重置用户的勾选
        assert_eq!(checked(cx, &view), ["b.txt"]);
    }

    #[gpui_kit::test]
    fn a_draft_opened_after_loading_stops_the_whole_batch(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        assert_eq!(checked(cx, &view), ["a.txt", "b.txt"]);
        // 窗口开着的时候，用户在编辑器里打开 a.txt 并改了没保存
        let a = w.path("a.txt");
        w.model.update(cx, |m, cx| {
            m.open_file(a.clone(), false, cx);
            m.set_file_dirty(&a, true, cx);
        });
        view.update(cx, |v, cx| {
            v.ask(cx);
            v.restore(cx);
        });
        cx.run_until_parked();
        draw(cx, window);
        let (ok, text) = finished(cx, &view);
        assert!(!ok, "{text}");
        assert!(w.path("b.txt").exists(), "nothing was restored");
        assert_eq!(w.read("a.txt"), "a2\n");
        assert_eq!(state_of(cx, &view, "a.txt"), FileState::Blocked(Block::Draft), "and the list now shows why");
    }

    #[gpui_kit::test]
    fn asking_needs_something_checked_and_is_ignored_while_restoring(cx: &mut TestAppContext) {
        let w = world(cx);
        let (_window, view) = dialog(cx, &w);
        view.update(cx, |v, cx| {
            v.check_all(false, cx);
            v.ask(cx);
        });
        assert!(view.read_with(cx, |v, _| matches!(v.run, Run::Idle)), "nothing is checked");

        // 正在写回的时候：再开始一次、改勾选、换轮次、点「知道了」都不理，进度不被打断
        view.update(cx, |v, cx| {
            v.check_all(true, cx);
            v.run = Run::Working { done: 0, total: 2, file: String::new() };
            v.ask(cx);
            v.restore(cx);
            v.check_all(false, cx);
            let a = v.selected.clone().unwrap();
            v.toggle(&a, false, cx);
            v.choose_turn(1, cx);
            v.dismiss(cx);
        });
        assert!(
            view.read_with(cx, |v, _| matches!(v.run, Run::Working { done: 0, total: 2, .. })),
            "nothing disturbs a running restore"
        );
        assert_eq!(checked(cx, &view), ["a.txt", "b.txt"]);
        cx.run_until_parked();
        assert_eq!(w.read("a.txt"), "a2\n", "and nothing was written");
    }

    #[gpui_kit::test]
    fn a_refresh_unchecks_files_that_can_no_longer_be_restored(cx: &mut TestAppContext) {
        let w = world(cx);
        let (_window, view) = dialog(cx, &w);
        assert_eq!(checked(cx, &view), ["a.txt", "b.txt"]);
        fs::write(w.path("a.txt"), "changed meanwhile\n").unwrap();
        view.update(cx, |v, cx| v.reload(cx));
        cx.run_until_parked();
        assert_eq!(checked(cx, &view), ["b.txt"]);
    }

    /// 写回到一半失败：界面把已恢复、失败、没处理的文件都说清楚，并且重新核对磁盘。
    #[gpui_kit::test]
    fn a_failed_write_is_reported_in_full(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        let report = djg_plugins::checkpoint::BatchReport {
            refused: None,
            restored: vec![w.path("a.txt")],
            failed: Some((w.path("b.txt"), "磁盘满了".into())),
            waiting: vec![w.path("keep.txt")],
        };
        let workspace = w.workspace.clone();
        view.update(cx, |v, cx| v.finish(&workspace, Ok(report), cx));
        cx.run_until_parked();
        draw(cx, window);
        let (ok, text) = finished(cx, &view);
        assert!(!ok);
        for needle in ["b.txt", "磁盘满了", "a.txt", "keep.txt"] {
            assert!(text.contains(needle), "{needle} is missing from: {text}");
        }
        // 没有可恢复的文件、和整批被拒绝
        let nothing = djg_plugins::checkpoint::BatchReport::default();
        view.update(cx, |v, cx| v.finish(&workspace, Ok(nothing), cx));
        assert_eq!(finished(cx, &view), (true, ::djg_l10n::t!("没有需要恢复的文件。").into()));
        let refused = djg_plugins::checkpoint::BatchReport {
            refused: Some((w.path("a.txt"), "文件被改过".into())),
            ..Default::default()
        };
        view.update(cx, |v, cx| v.finish(&workspace, Ok(refused), cx));
        let (ok, text) = finished(cx, &view);
        assert!(!ok, "{text}");
        // 说明用界面语言写的：和系统语言无关，拿同一句译文来比
        assert_eq!(text, ::djg_l10n::t!("{file}：{e}。没有恢复任何文件。"; file: "a.txt", e: "文件被改过"));
        view.update(cx, |v, cx| v.finish(&workspace, Err("请等待当前任务结束。".into()), cx));
        assert_eq!(finished(cx, &view), (false, "请等待当前任务结束。".into()));
    }

    #[test]
    fn the_turn_list_keeps_the_latest_and_the_ones_that_changed_files() {
        let turn = |first_seq: u64, edits: usize, subtasks: usize| TurnInfo {
            first_seq,
            last_seq: first_seq + 9,
            run_id: None,
            prompt: format!("第 {first_seq} 轮"),
            started_at: chrono::Utc::now(),
            edits,
            subtasks,
        };
        let seqs = |shown: Vec<&TurnInfo>| shown.iter().map(|t| t.first_seq).collect::<Vec<_>>();
        // 最近的在前：50 没改文件但是最近一轮；40 改了；30 只聊天；20 只有子任务改了；10 什么都没有
        let turns = vec![turn(50, 0, 0), turn(40, 3, 0), turn(30, 0, 0), turn(20, 0, 1), turn(10, 0, 0)];
        assert_eq!(seqs(shown_turns(&turns, 50)), [50, 40, 20]);
        // 正在看的那一轮即使没改文件也留着，不然下拉里找不到自己
        assert_eq!(seqs(shown_turns(&turns, 10)), [50, 40, 20, 10]);
        // 太多时只列前 TURNS_SHOWN 个，但正在看的那一轮仍然在
        let many: Vec<TurnInfo> = (0..100).rev().map(|n| turn(n * 10 + 1, 1, 0)).collect();
        let shown = shown_turns(&many, 11);
        assert_eq!(shown.len(), TURNS_SHOWN + 1);
        assert_eq!(shown.last().unwrap().first_seq, 11);
        assert_eq!(shown_turns(&many, 991).len(), TURNS_SHOWN);
    }

    #[gpui_kit::test]
    fn the_check_marks_and_the_shown_file_survive_a_refresh(cx: &mut TestAppContext) {
        let w = world(cx);
        let (_window, view) = dialog(cx, &w);
        pick(cx, &view, "b.txt", false);
        let b = w.path("b.txt");
        view.update(cx, |v, cx| v.select_file(b.clone(), cx));
        view.update(cx, |v, cx| v.reload(cx));
        cx.run_until_parked();
        assert_eq!(checked(cx, &view), ["a.txt"]);
        assert_eq!(view.read_with(cx, |v, _| v.selected.clone()), Some(b), "the file being looked at stays");
        // 差异里也还是它的：新建文件，只有加的行
        let (added, removed) = view.read_with(cx, |v, cx| {
            let files = v.state.read(cx).files();
            assert_eq!(files.len(), 1);
            (files[0].additions(), files[0].deletions())
        });
        assert_eq!((added, removed), (1, 0));
    }

    #[gpui_kit::test]
    fn a_late_answer_from_an_old_check_is_ignored(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        let before = files(cx, &view);
        let generation = view.read_with(cx, |v, _| v.generation);
        view.update(cx, |v, cx| v.ready(generation - 1, Err("来得太晚的结果".into()), cx));
        assert_eq!(files(cx, &view), before, "the old answer did not replace the list");
        view.update(cx, |v, cx| v.ready(generation, Err("现在要的结果".into()), cx));
        assert!(view.read_with(cx, |v, _| matches!(&v.load, Load::Failed(e) if e == "现在要的结果")));
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn a_turn_without_edits_says_so_and_counts_the_commands(cx: &mut TestAppContext) {
        let w = world(cx);
        w.say("第三轮：只跑了命令");
        w.command();
        let (window, view) = dialog(cx, &w);
        assert!(files(cx, &view).is_empty());
        let commands = view.read_with(cx, |v, _| match &v.load {
            Load::Ready(loaded) => loaded.review.commands,
            _ => panic!("not loaded"),
        });
        assert_eq!(commands, 1);
        draw(cx, window);
        // 上面的轮次仍然可以选
        let turns = view.read_with(cx, |v, _| match &v.load {
            Load::Ready(loaded) => loaded.turns.len(),
            _ => 0,
        });
        assert_eq!(turns, 3);
    }

    #[gpui_kit::test]
    fn a_conversation_without_turns_fails_politely_and_can_retry(cx: &mut TestAppContext) {
        let w = world(cx);
        let empty = w.harness.new_session(w.workspace.clone()).unwrap();
        let (model, id) = (w.model.clone(), empty.id.clone());
        let (window, view) = open(cx, move |_, cx| cx.new(|cx| ReviewDialog::new(model, id, cx)));
        cx.run_until_parked();
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| matches!(&v.load, Load::Failed(_))));
        view.update(cx, |v, cx| v.reload(cx));
        cx.run_until_parked();
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| matches!(&v.load, Load::Failed(_))));
    }

    #[gpui_kit::test]
    fn every_state_draws(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = dialog(cx, &w);
        let states = [
            Run::Confirm,
            Run::Working { done: 0, total: 2, file: "a.txt".into() },
            Run::Working { done: 2, total: 2, file: String::new() },
            Run::Finished { ok: true, text: "已恢复".into() },
            Run::Finished { ok: false, text: "失败了\n第二行".into() },
            Run::Idle,
        ];
        for state in states {
            view.update(cx, |v, cx| {
                v.run = state;
                cx.notify();
            });
            draw(cx, window);
        }
        // Git 的旁证：很多未提交的文件、问 Git 出错、本轮前就有改动
        let a = w.path("a.txt");
        view.update(cx, |v, cx| {
            v.git = GitNotes {
                others: (0..200).map(|n| format!("src/other-{n}.rs")).collect(),
                dirty_before: [a].into_iter().collect(),
                failed: Some("git 没响应".into()),
            };
            cx.notify();
        });
        draw(cx, window);
        // 差异读不懂时只显示原文
        view.update(cx, |v, cx| {
            v.patch_error = Some("读不懂这份差异：坏的".into());
            cx.notify();
        });
        draw(cx, window);
        // 正在加载
        view.update(cx, |v, cx| {
            v.load = Load::Loading;
            cx.notify();
        });
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn the_dialog_opens_from_a_window(cx: &mut TestAppContext) {
        struct Blank;
        impl Render for Blank {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }
        let w = world(cx);
        let (window, _) = open(cx, |_, cx| cx.new(|_| Blank));
        let (model, id) = (w.model.clone(), w.session.id.clone());
        cx.update_window(window, |_, window, cx| super::open(model, id, window, cx)).unwrap();
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
    }

    // ---- Git 旁证 ----

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=测试", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git is installed");
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn newline_style_does_not_count_as_a_difference() {
        assert!(same_text("a\r\nb\r\n", "a\nb\n"));
        assert!(!same_text("a\nb\n", "a\nc\n"));
    }

    #[test]
    fn outside_a_repository_git_has_nothing_to_say() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        fs::create_dir_all(&dir).unwrap();
        let notes = git_notes(&dir, &[(dir.join("a.txt"), Some("x".into()))]);
        fs::remove_dir_all(&dir).ok();
        assert!(notes.others.is_empty() && notes.dirty_before.is_empty() && notes.failed.is_none());
    }

    #[test]
    fn git_tells_edits_from_everything_else() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        fs::create_dir_all(dir.join("src")).unwrap();
        git(&dir, &["init", "-q"]);
        // Windows 上的 Git 默认会改换行：这里要的是「写什么就是什么」
        git(&dir, &["config", "core.autocrlf", "false"]);
        for (name, text) in [
            ("src/clean.rs", "clean\n"),
            ("src/was_dirty.rs", "committed\n"),
            ("src/crlf.rs", "one\ntwo\n"),
            ("src/other.rs", "other\n"),
        ] {
            fs::write(dir.join(name), text).unwrap();
        }
        git(&dir, &["add", "."]);
        git(&dir, &["commit", "-q", "-m", "init"]);

        // 本轮开始前：was_dirty 已经改过没提交；crlf 只是换行风格不同
        fs::write(dir.join("src/was_dirty.rs"), "edited before the turn\n").unwrap();
        fs::write(dir.join("src/crlf.rs"), "one\r\ntwo\r\n").unwrap();
        let touched = vec![
            (dir.join("src/clean.rs"), Some("clean\n".to_owned())),
            (dir.join("src/was_dirty.rs"), Some("edited before the turn\n".to_owned())),
            (dir.join("src/crlf.rs"), Some("one\r\ntwo\r\n".to_owned())),
            // 本轮新建的文件：HEAD 里没有，也没有「改动前」
            (dir.join("src/new.rs"), None),
        ];
        // 本轮之后：Agent 改了前三个、新建了 new.rs；另外 other.rs 被别的什么改了、还有一个未跟踪的文件
        fs::write(dir.join("src/clean.rs"), "clean, changed by the agent\n").unwrap();
        fs::write(dir.join("src/was_dirty.rs"), "edited again by the agent\n").unwrap();
        fs::write(dir.join("src/crlf.rs"), "one\r\ntwo\r\nthree\r\n").unwrap();
        fs::write(dir.join("src/new.rs"), "new\n").unwrap();
        fs::write(dir.join("src/other.rs"), "someone else\n").unwrap();
        fs::write(dir.join("notes.md"), "untracked\n").unwrap();

        let notes = git_notes(&dir, &touched);
        let mut others = notes.others.clone();
        others.sort();
        let dirty: Vec<PathBuf> = notes.dirty_before.iter().cloned().collect();
        fs::remove_dir_all(&dir).ok();

        assert!(notes.failed.is_none(), "{:?}", notes.failed);
        assert_eq!(others, ["notes.md", "src/other.rs"], "the agent's own files are not 'other changes'");
        assert_eq!(dirty.len(), 1, "{dirty:?}");
        assert!(dirty[0].ends_with("src/was_dirty.rs"), "only the file that was already modified: {dirty:?}");
    }
}
