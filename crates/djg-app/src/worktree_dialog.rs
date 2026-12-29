//! 独立工作目录（Git Worktree）：输入框上的开关与提示条，以及项目里的管理窗口。
//!
//! 一个任务一个目录、一个分支，几个任务改同一个文件互不覆盖。管理窗口列出这个项目所有的独立目录：
//! 可以对比基线、把分支合回原分支、清理目录。合入和清理都要用户确认；有冲突就停下，
//! 有没提交的改动、没跟踪的新文件、被忽略的文件、还在用的终端、所有权对不上的，一律不替用户删。
//! 分支永远保留，不会自动推送。它们只隔离文件位置：和原工作目录共用同一个 Git 仓库的对象和配置。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{Local, TimeZone};
use djg_plugins::workbench::{WorktreeRecord, WorktreeState};
use djg_plugins::worktree::{self, FileDelta, Report};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;

use crate::kit::{self, card, hint, mono, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::tabs::{DiffTarget, DiffWhat};
use crate::terminaldock::DockHandle;
use crate::theme::{Tone, tone_colors, tone_solid};

// ---- 输入框上的开关与提示条 -------------------------------------------------------------------

/// 输入框下面一排里的开关：这个新对话要不要放进独立工作目录。
pub fn chip(model: &Entity<Model>, on: bool, compact: bool) -> impl IntoElement {
    let model = model.clone();
    let button = Button::new("pick-worktree").ghost().small().icon(IconName::GitBranch).selected(on);
    let button = if on && !compact { button.label(::djg_l10n::t!("独立目录")) } else { button };
    button
        .tooltip(if on {
            ::djg_l10n::t!("这个新对话会在独立工作目录里做（点一下关掉）")
        } else {
            ::djg_l10n::t!("在独立工作目录里做：从当前提交拉出专用分支和目录，不影响你正在用的这份代码")
        })
        .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_worktree_draft(!on, cx)))
}

/// 输入框上方的一条：新对话打开了开关时说明会发生什么，会话在独立目录里时给出分支和管理入口。
/// 两种都不是就没有。
pub fn strip(model: &Entity<Model>, cx: &App) -> Option<AnyElement> {
    let m = model.read(cx);
    let (muted, border, warning) = {
        let theme = cx.theme();
        (theme.muted_foreground, theme.border, theme.warning)
    };
    let frame = || h_flex().w_full().px_3().py_1p5().gap_2().items_start().border_b_1().border_color(border);
    let icon = |name: IconName| div().pt_0p5().text_color(muted).child(Icon::new(name).small());

    if let Some(id) = m.selected() {
        let record = m.worktree_of(id)?.clone();
        let manage = {
            let (model, project, focus) = (model.clone(), record.origin_dir.clone(), record.id.clone());
            Button::new("worktree-manage")
                .ghost()
                .xsmall()
                .label(::djg_l10n::t!("管理…"))
                .tooltip(::djg_l10n::t!("对比基线、合入原分支、清理这个独立目录"))
                .on_click(move |_, window, cx| open(model.clone(), project.clone(), Some(focus.clone()), window, cx))
        };
        let compare = (record.state != WorktreeState::Removed).then(|| {
            let (model, record) = (model.clone(), record.clone());
            Button::new("worktree-compare")
                .ghost()
                .xsmall()
                .icon(IconName::GitCompare)
                .label(::djg_l10n::t!("对比基线"))
                .tooltip(::djg_l10n::t!("看这个任务相对建出来时的提交改了什么"))
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.open_diff(baseline(&record), false, cx)))
        });
        let text = match record.state {
            WorktreeState::Active => {
                ::djg_l10n::t!("在独立工作目录里做 · 分支 {branch}"; branch: record.branch.as_str())
            }
            WorktreeState::Merged => {
                ::djg_l10n::t!("独立工作目录 · 分支 {branch} 已合入原分支"; branch: record.branch.as_str())
            }
            WorktreeState::Removed => {
                ::djg_l10n::t!("独立工作目录已清理 · 分支 {branch} 还在"; branch: record.branch.as_str())
            }
        };
        return Some(
            frame()
                .child(icon(IconName::GitBranch))
                .child(div().flex_1().min_w_0().pt_0p5().text_xs().text_color(muted).child(text))
                .child(h_flex().flex_shrink_0().gap_0p5().children(compare).child(manage))
                .into_any_element(),
        );
    }

    let sandboxed = m.core.harness.sandbox().available();
    if m.worktree_preparing() {
        return Some(
            frame()
                .items_center()
                .child(Spinner::new().xsmall().color(cx.theme().primary))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_xs()
                        .text_color(muted)
                        .child(::djg_l10n::t!("正在创建独立工作目录……建好之后这条消息会自动发出。")),
                )
                .into_any_element(),
        );
    }
    let error = m.worktree_error();
    if !m.draft.worktree && error.is_none() {
        return None;
    }
    let mut lines = Vec::new();
    if m.draft.worktree {
        let branch = m.worktree_offer().flatten();
        lines.push(match branch {
            Some(branch) => ::djg_l10n::t!(
                "在独立工作目录里做：从 {branch} 的当前提交拉出专用分支和目录，不影响你正在用的这份代码。";
                branch: branch
            ),
            None => ::djg_l10n::t!("在独立工作目录里做：从当前提交拉出专用分支和目录，不影响你正在用的这份代码。")
                .to_string(),
        });
        if let Some((modified, untracked)) = m.worktree_pending().filter(|(m, u)| m + u > 0) {
            lines.push(::djg_l10n::t!(
                "原工作目录有 {modified} 处没提交的修改、{untracked} 个新文件，不会带过去。";
                modified: modified,
                untracked: untracked
            ));
        }
        if !sandboxed {
            lines.push(
                ::djg_l10n::t!("这个系统上命令没有沙箱：独立目录只隔离文件位置，命令仍然能访问整台电脑。").to_string(),
            );
        }
    }
    let close = m.draft.worktree.then(|| {
        let model = model.clone();
        Button::new("worktree-off")
            .ghost()
            .xsmall()
            .icon(IconName::X)
            .tooltip(::djg_l10n::t!("不用独立工作目录"))
            .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_worktree_draft(false, cx)))
    });
    Some(
        frame()
            .child(icon(IconName::GitBranch))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .pt_0p5()
                    .children(lines.into_iter().map(|line| div().text_xs().text_color(muted).child(line)))
                    .children(error.map(|error| {
                        div().text_xs().text_color(warning).child(::djg_l10n::t!("上一次没建成：{error}"; error: error))
                    })),
            )
            .children(close)
            .into_any_element(),
    )
}

/// 「对比基线」要开的 Diff。
fn baseline(record: &WorktreeRecord) -> DiffTarget {
    DiffTarget { repo: record.path.clone(), what: DiffWhat::Baseline(record.base_oid.clone()) }
}

// ---- 管理窗口 ---------------------------------------------------------------------------------

/// 打开这个项目的独立工作目录管理窗口；`focus` 是要突出显示的那一个。
pub fn open(model: Entity<Model>, project: PathBuf, focus: Option<String>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| WorktreeManager::new(model, project, focus, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("独立工作目录")))
            .w(px(720.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

/// 后台读出来的、一个目录现在的样子。
struct Live {
    report: Report,
    changes: Result<(Vec<FileDelta>, bool), String>,
}

/// 正在后台做的事。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Merging,
    Removing,
}

pub(crate) struct WorktreeManager {
    model: Entity<Model>,
    project: PathBuf,
    /// 项目在状态库里的身份：同一个仓库从不同路径打开的项目也算一个。
    project_id: Option<String>,
    focus: Option<String>,
    live: HashMap<String, Live>,
    /// 状态读完过一次了。
    loaded: bool,
    working: HashMap<String, Work>,
    /// 最近一次动作的结果，留在窗口里，直到做下一件事。
    result: Option<(Tone, String)>,
    /// 读状态的世代：有新的读取发起后，旧的结果作废。
    ticket: u64,
    /// 展开了文件清单的目录。
    opened: HashSet<String>,
    _observe: Subscription,
}

impl WorktreeManager {
    fn new(model: Entity<Model>, project: PathBuf, focus: Option<String>, cx: &mut Context<Self>) -> Self {
        let project_id = model.read(cx).core.workbench.project_for(&project).ok();
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        let mut this = Self {
            model,
            project,
            project_id,
            focus,
            live: HashMap::new(),
            loaded: false,
            working: HashMap::new(),
            result: None,
            ticket: 0,
            opened: HashSet::new(),
            _observe: observe,
        };
        this.refresh(cx);
        this
    }

    /// 这个项目的独立目录，新的在前；从某个会话的「管理」进来的那个排在最前。
    fn records(&self, cx: &App) -> Vec<WorktreeRecord> {
        let mut list: Vec<WorktreeRecord> = self
            .model
            .read(cx)
            .worktrees()
            .iter()
            .filter(|record| {
                record.origin_dir == self.project || self.project_id.as_deref() == Some(record.project_id.as_str())
            })
            .cloned()
            .collect();
        if let Some(focus) = &self.focus {
            list.sort_by_key(|record| &record.id != focus);
        }
        list
    }

    /// 重新读每个目录现在的样子（要跑好几条 git，放在后台）。
    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.ticket += 1;
        let ticket = self.ticket;
        let records: Vec<WorktreeRecord> =
            self.records(cx).into_iter().filter(|record| record.state != WorktreeState::Removed).collect();
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    records
                        .into_iter()
                        .map(|record| {
                            let report = worktree::report(&record);
                            let changes =
                                if report.exists { worktree::changes(&record) } else { Ok((Vec::new(), false)) };
                            (record.id, Live { report, changes })
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.ticket == ticket {
                    this.live = read.into_iter().collect();
                    this.loaded = true;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn record(&self, id: &str, cx: &App) -> Option<WorktreeRecord> {
        self.model.read(cx).worktrees().iter().find(|record| record.id == id).cloned()
    }

    /// 谁还在用这个目录：停在里面的终端、正在里面工作的会话。
    fn in_use(&self, record: &WorktreeRecord, cx: &App) -> Vec<String> {
        let mut list = Vec::new();
        if let Some(dock) = cx.try_global::<DockHandle>() {
            for (cwd, busy) in dock.0.read(cx).cwds(cx) {
                if cwd.starts_with(&record.path) {
                    list.push(if busy {
                        ::djg_l10n::t!("有终端在这个目录里运行命令：{dir}"; dir: cwd.display())
                    } else {
                        ::djg_l10n::t!("有终端停在这个目录里：{dir}"; dir: cwd.display())
                    });
                }
            }
        }
        let m = self.model.read(cx);
        for meta in m.sessions() {
            if record.contains(&meta.workspace) && m.is_busy(&meta.id) {
                list.push(::djg_l10n::t!("会话「{title}」正在这个目录里工作。"; title: meta.title.as_str()));
            }
        }
        list
    }

    // ---- 动作 ----

    fn compare(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.record(id, cx) else { return };
        window.close_dialog(cx);
        self.model.update(cx, |m, cx| m.open_diff(baseline(&record), false, cx));
    }

    fn open_session(&mut self, session: String, window: &mut Window, cx: &mut Context<Self>) {
        window.close_dialog(cx);
        self.model.update(cx, |m, cx| m.select(Some(session), cx));
    }

    /// 合入之前先问一遍：说清楚会在哪里做什么、不会做什么。
    fn ask_merge(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.record(id, cx) else { return };
        let Some(live) = self.live.get(id) else { return };
        let blockers = worktree::merge_blockers(&record, &live.report);
        if !blockers.is_empty() {
            return kit::warn(window, cx, blockers.join("\n"));
        }
        let base = record.base_branch.clone().unwrap_or_default();
        let message = ::djg_l10n::t!(
            "把分支 {branch} 合入 {base}。\n\n· 在原工作目录 {dir} 里执行 git merge --no-ff，会在 {base} 上新增一个合并提交。\n· 只合入已经提交的内容。有冲突就停下，原工作目录和分支保持原样。\n· 不会推送，也不会删除分支或目录。";
            branch: record.branch.as_str(),
            base: base.as_str(),
            dir: kit::tilde(&record.repo_root)
        );
        let (this, id) = (cx.entity(), id.to_string());
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("合入 {base}？"; base: base.as_str()),
            message,
            ::djg_l10n::t!("合入"),
            false,
            move |window, cx| this.update(cx, |this, cx| this.merge(&id, window, cx)),
        );
    }

    fn merge(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.working.contains_key(id) {
            return;
        }
        self.working.insert(id.to_string(), Work::Merging);
        self.result = None;
        cx.notify();
        let (model, workbench, id) = (self.model.clone(), self.model.read(cx).core.workbench.clone(), id.to_string());
        cx.spawn_in(window, async move |this, cx| {
            let target = id.clone();
            let done = cx.background_executor().spawn(async move { worktree::merge(&workbench, &target) }).await;
            // 即使弹窗在后台合入期间已被关闭，仍先刷新全局 Model 的 worktrees 状态。
            model.update(cx, |m, cx| m.reload_worktrees(cx));
            let _ = this.update_in(cx, |this, window, cx| {
                this.working.remove(&id);
                match done {
                    Ok(oid) => {
                        let short: String = oid.chars().take(7).collect();
                        let text = ::djg_l10n::t!("已合入，合并提交 {oid}。分支和目录还在，确认没问题后可以清理目录。"; oid: short);
                        kit::ok(window, cx, text.clone());
                        this.result = Some((Tone::Good, text));
                    }
                    Err(e) => this.result = Some((Tone::Bad, e)),
                }
                this.refresh(cx);
            });
        })
        .detach();
    }

    /// 清理之前先问一遍：只删目录，分支留着。
    fn ask_remove(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(record) = self.record(id, cx) else { return };
        let Some(live) = self.live.get(id) else { return };
        let in_use = self.in_use(&record, cx);
        let blockers = worktree::removal_blockers(&record, &live.report, &in_use);
        if !blockers.is_empty() {
            return kit::warn(window, cx, blockers.join("\n"));
        }
        let message = ::djg_l10n::t!(
            "删除目录 {dir}。\n\n· 分支 {branch} 保留，里面的提交都在；以后想找回，在原仓库里 git switch {branch} 就行。\n· 目录里没有没提交的改动和没跟踪的文件，也没有终端或对话在用它。";
            dir: kit::tilde(&record.path),
            branch: record.branch.as_str()
        );
        let (this, id) = (cx.entity(), id.to_string());
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("清理这个独立目录？"),
            message,
            ::djg_l10n::t!("清理目录"),
            true,
            move |window, cx| this.update(cx, |this, cx| this.remove(&id, window, cx)),
        );
    }

    fn remove(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.working.contains_key(id) {
            return;
        }
        let Some(record) = self.record(id, cx) else { return };
        // 此刻再查一遍谁在用：确认框开着的时候终端可能又切了进去
        let in_use = self.in_use(&record, cx);
        self.working.insert(id.to_string(), Work::Removing);
        self.result = None;
        cx.notify();
        let model = self.model.clone();
        let (workbench, paths) = {
            let m = self.model.read(cx);
            (m.core.workbench.clone(), m.core.paths.clone())
        };
        let id = id.to_string();
        cx.spawn_in(window, async move |this, cx| {
            let target = id.clone();
            let done = cx
                .background_executor()
                .spawn(async move { worktree::remove(&workbench, &paths, &target, &in_use) })
                .await;
            // 即使弹窗在后台清理期间已被关闭，仍先刷新全局 Model 的 worktrees 状态。
            model.update(cx, |m, cx| m.reload_worktrees(cx));
            let _ = this.update_in(cx, |this, window, cx| {
                this.working.remove(&id);
                match done {
                    Ok(_) => {
                        let text = ::djg_l10n::t!("已清理目录，分支还在。");
                        kit::ok(window, cx, text);
                        this.result = Some((Tone::Good, text.to_string()));
                    }
                    Err(e) => this.result = Some((Tone::Bad, e)),
                }
                this.refresh(cx);
            });
        })
        .detach();
    }

    fn toggle_files(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.opened.remove(id) {
            self.opened.insert(id.to_string());
        }
        cx.notify();
    }

    // ---- 渲染 ----

    fn small_button(
        &self,
        id: impl Into<ElementId>,
        label: &'static str,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> Button {
        let view = cx.entity();
        Button::new(id)
            .xsmall()
            .ghost()
            .label(label)
            .cursor_pointer()
            .on_click(move |_, window, cx| view.update(cx, |this, cx| on_click(this, window, cx)))
    }

    fn banner(&self, tone: Tone, text: impl Into<SharedString>, cx: &App) -> Div {
        let color = tone_solid(tone, cx.theme().is_dark());
        h_flex()
            .gap_2()
            .items_start()
            .p_3()
            .rounded(px(8.))
            .bg(color.opacity(0.12))
            .child(Icon::new(IconName::TriangleAlert).size_4().flex_shrink_0().text_color(color))
            .child(div().min_w_0().flex_1().text_sm().child(text.into()))
    }

    /// 一个目录现在的样子，一句话。
    fn facts(&self, record: &WorktreeRecord, live: &Live) -> Vec<String> {
        let report = &live.report;
        let mut facts = Vec::new();
        if !report.exists {
            facts.push(::djg_l10n::t!("目录已经不在了。").to_string());
            return facts;
        }
        facts.push(::djg_l10n::t!("领先基线 {n} 个提交"; n: report.ahead));
        if report.modified > 0 {
            facts.push(::djg_l10n::t!("{n} 处没提交的修改"; n: report.modified));
        }
        if report.untracked > 0 {
            facts.push(::djg_l10n::t!("{n} 个没跟踪的新文件"; n: report.untracked));
        }
        if report.conflicted > 0 || report.busy {
            facts.push(::djg_l10n::t!("有没解决的冲突或没做完的合并").to_string());
        }
        if !report.registered {
            facts.push(::djg_l10n::t!("git 不再认它是工作树").to_string());
        }
        if !report.owner_ok {
            facts.push(::djg_l10n::t!("所有权标记对不上").to_string());
        }
        if let Some(head) = report.head_branch.as_ref().filter(|head| **head != record.branch) {
            facts.push(
                ::djg_l10n::t!("里面现在在 {head}，不是 {branch}"; head: head.as_str(), branch: record.branch.as_str()),
            );
        }
        facts
    }

    fn files(&self, record: &WorktreeRecord, live: &Live, cx: &Context<Self>) -> AnyElement {
        let (deltas, truncated) = match &live.changes {
            Ok(found) => found.clone(),
            Err(e) => return note(::djg_l10n::t!("读不出改动清单：{e}"; e: e.as_str()), cx).into_any_element(),
        };
        if deltas.is_empty() {
            return note(::djg_l10n::t!("相对基线没有任何改动。"), cx).into_any_element();
        }
        let dark = cx.theme().is_dark();
        let rows = deltas.iter().enumerate().map(|(ix, delta)| {
            let (tone, label) = match delta.status {
                'A' => (Tone::Good, ::djg_l10n::t!("新增")),
                'D' => (Tone::Bad, ::djg_l10n::t!("删除")),
                '?' => (Tone::Info, ::djg_l10n::t!("没跟踪")),
                _ => (Tone::Warn, ::djg_l10n::t!("修改")),
            };
            h_flex()
                .id(SharedString::from(format!("delta-{}-{ix}", record.id)))
                .gap_2()
                .items_center()
                .child(div().w(px(56.)).flex_shrink_0().child(tag(tone, label, cx)))
                .child(div().min_w_0().flex_1().truncate().child(mono(delta.path.clone(), cx).text_xs()))
                .children(
                    delta
                        .added
                        .map(|n| div().text_xs().text_color(tone_colors(Tone::Good, dark).1).child(format!("+{n}"))),
                )
                .children(
                    delta
                        .removed
                        .map(|n| div().text_xs().text_color(tone_colors(Tone::Bad, dark).1).child(format!("−{n}"))),
                )
        });
        v_flex()
            .gap_1()
            .max_h(px(220.))
            .overflow_y_scrollbar()
            .children(rows)
            .children(truncated.then(|| note(::djg_l10n::t!("改动太多，只列出了前面一部分。"), cx)))
            .into_any_element()
    }

    fn record_card(&self, record: &WorktreeRecord, cx: &Context<Self>) -> AnyElement {
        let id = record.id.clone();
        let theme = cx.theme();
        let focused = self.focus.as_deref() == Some(record.id.as_str());
        let working = self.working.get(&record.id).copied();
        let live = self.live.get(&record.id);

        let (state_tone, state_text) = match record.state {
            WorktreeState::Merged => (Tone::Good, ::djg_l10n::t!("已合入")),
            _ => (Tone::Info, ::djg_l10n::t!("进行中")),
        };
        let oid: String = record.base_oid.chars().take(7).collect();
        let base = match &record.base_branch {
            Some(branch) => ::djg_l10n::t!("基于 {branch}（{oid}）"; branch: branch.as_str(), oid: oid.as_str()),
            None => ::djg_l10n::t!("基于游离 HEAD（{oid}）"; oid: oid.as_str()),
        };
        let session = record.session_id.as_deref().map(|session| {
            let title =
                self.model.read(cx).sessions().iter().find(|meta| meta.id == session).map(|meta| meta.title.clone());
            (session.to_string(), title)
        });
        let created = Local
            .timestamp_millis_opt(record.created_at)
            .single()
            .map_or_else(String::new, |time| time.format("%m-%d %H:%M").to_string());

        let mut header = h_flex()
            .gap_2()
            .items_center()
            .child(Icon::new(IconName::GitBranch).size_4().flex_shrink_0().text_color(theme.muted_foreground))
            .child(div().min_w_0().flex_1().truncate().child(mono(record.branch.clone(), cx).font_semibold()))
            .child(tag(state_tone, state_text, cx));
        if let Some(work) = working {
            header = header.child(Spinner::new().xsmall().color(theme.primary)).child(note(
                match work {
                    Work::Merging => ::djg_l10n::t!("正在合入……"),
                    Work::Removing => ::djg_l10n::t!("正在清理……"),
                },
                cx,
            ));
        }

        let mut facts = vec![base, ::djg_l10n::t!("建于 {time}"; time: created)];
        if let Some((_, title)) = &session {
            facts.push(match title {
                Some(title) => ::djg_l10n::t!("任务「{title}」"; title: title.as_str()),
                None => ::djg_l10n::t!("它的会话已经删除了").to_string(),
            });
        }
        let path_row = {
            let path = record.path.clone();
            h_flex()
                .gap_2()
                .items_center()
                .child(div().min_w_0().flex_1().truncate().child(mono(kit::tilde(&record.path), cx).text_xs()))
                .child(
                    Button::new(SharedString::from(format!("worktree-reveal-{id}")))
                        .ghost()
                        .xsmall()
                        .icon(IconName::FolderOpen)
                        .tooltip(kit::reveal_folder_label())
                        .on_click(move |_, _, cx| cx.reveal_path(&path)),
                )
        };

        let body: AnyElement = match live {
            None => h_flex()
                .gap_2()
                .items_center()
                .child(Spinner::new().xsmall().color(theme.primary))
                .child(note(::djg_l10n::t!("正在读取状态……"), cx))
                .into_any_element(),
            Some(live) => {
                let in_use = self.in_use(record, cx);
                // 已经合入的不再提供合入，也就没有「现在不能合入」可说
                let merged = record.state == WorktreeState::Merged;
                let merge_why = if merged { Vec::new() } else { worktree::merge_blockers(record, &live.report) };
                let remove_why = worktree::removal_blockers(record, &live.report, &in_use);
                let idle = working.is_none() && self.working.is_empty();
                let exists = live.report.exists;
                let can_merge = idle && merge_why.is_empty();
                let can_remove = idle && record.state != WorktreeState::Removed && (remove_why.is_empty() || !exists);
                let opened = self.opened.contains(&record.id);
                let blocked = |title: &'static str, reasons: &[String]| {
                    (!reasons.is_empty()).then(|| {
                        v_flex()
                            .gap_0p5()
                            .child(div().text_xs().font_medium().child(title))
                            .children(reasons.iter().map(|reason| note(format!("· {reason}"), cx)))
                    })
                };
                v_flex()
                    .gap_2()
                    .child(note(self.facts(record, live).join(" · "), cx))
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(self.small_button(
                                SharedString::from(format!("worktree-files-{id}")),
                                if opened {
                                    ::djg_l10n::t!("收起改动清单")
                                } else {
                                    ::djg_l10n::t!("改动清单")
                                },
                                {
                                    let id = id.clone();
                                    move |this, _, cx| this.toggle_files(&id, cx)
                                },
                                cx,
                            ))
                            .child(div().flex_1())
                            .child({
                                let id = id.clone();
                                self.small_button(
                                    SharedString::from(format!("worktree-compare-{id}")),
                                    ::djg_l10n::t!("对比基线"),
                                    move |this, window, cx| this.compare(&id, window, cx),
                                    cx,
                                )
                                .disabled(!exists)
                            })
                            .children((!merged).then(|| {
                                let id = id.clone();
                                self.small_button(
                                    SharedString::from(format!("worktree-merge-{id}")),
                                    ::djg_l10n::t!("合入原分支…"),
                                    move |this, window, cx| this.ask_merge(&id, window, cx),
                                    cx,
                                )
                                .disabled(!can_merge)
                            }))
                            .child({
                                let id = id.clone();
                                self.small_button(
                                    SharedString::from(format!("worktree-remove-{id}")),
                                    ::djg_l10n::t!("清理目录…"),
                                    move |this, window, cx| this.ask_remove(&id, window, cx),
                                    cx,
                                )
                                .disabled(!can_remove)
                            }),
                    )
                    .children(opened.then(|| self.files(record, live, cx)))
                    .children(blocked(::djg_l10n::t!("现在不能合入："), &merge_why))
                    .children(blocked(::djg_l10n::t!("现在不能清理："), &remove_why))
                    .into_any_element()
            }
        };

        card(cx)
            .gap_2()
            .when(focused, |card| card.border_color(theme.primary))
            .child(header)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().min_w_0().flex_1().child(note(facts.join(" · "), cx)))
                    .children(session.and_then(|(session, title)| {
                        let id = id.clone();
                        // 会话已经删除了就没有可以打开的
                        title.map(|_| {
                            self.small_button(
                                SharedString::from(format!("worktree-session-{id}")),
                                ::djg_l10n::t!("打开任务"),
                                move |this, window, cx| this.open_session(session.clone(), window, cx),
                                cx,
                            )
                        })
                    })),
            )
            .child(path_row)
            .child(body)
            .into_any_element()
    }

    fn removed_row(&self, record: &WorktreeRecord, cx: &Context<Self>) -> AnyElement {
        let branch = record.branch.clone();
        let copy = {
            let branch = branch.clone();
            Button::new(SharedString::from(format!("worktree-copy-{}", record.id)))
                .ghost()
                .xsmall()
                .icon(IconName::Copy)
                .tooltip(::djg_l10n::t!("复制分支名"))
                .on_click(move |_, window, cx| kit::copy(window, cx, &branch, ::djg_l10n::t!("分支名")))
        };
        h_flex()
            .gap_2()
            .items_center()
            .child(div().min_w_0().truncate().child(mono(branch, cx).text_xs()))
            .child(note(
                match &record.merged_oid {
                    Some(_) => ::djg_l10n::t!("已合入，目录已清理，分支保留"),
                    None => ::djg_l10n::t!("目录已清理，分支保留"),
                },
                cx,
            ))
            .child(div().flex_1())
            .child(copy)
            .into_any_element()
    }
}

impl Render for WorktreeManager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let records = self.records(cx);
        let (current, gone): (Vec<&WorktreeRecord>, Vec<&WorktreeRecord>) =
            records.iter().partition(|record| record.state != WorktreeState::Removed);
        let sandboxed = self.model.read(cx).core.harness.sandbox().available();

        let cards: Vec<AnyElement> = current.iter().map(|record| self.record_card(record, cx)).collect();
        let body = v_flex()
            .gap_4()
            .child(hint(
                ::djg_l10n::t!(
                    "每个任务在自己的目录和分支里改文件，互不覆盖。基线是建出来那一刻原工作目录的提交，没提交的修改不会带进来。它们和原工作目录共用同一个 Git 仓库的对象和配置，隔离的只是文件位置。"
                ),
                cx,
            ))
            .children((!sandboxed).then(|| {
                self.banner(
                    Tone::Warn,
                    ::djg_l10n::t!("这个系统上命令没有沙箱：独立目录只隔离文件位置，命令仍然能访问整台电脑。"),
                    cx,
                )
            }))
            .children(self.result.clone().map(|(tone, text)| self.banner(tone, text, cx)))
            .child(if cards.is_empty() && self.loaded {
                hint(
                    ::djg_l10n::t!(
                        "这个项目还没有独立工作目录。新对话里点输入框下方的「独立目录」，就会为那个任务建一个。"
                    ),
                    cx,
                )
                .into_any_element()
            } else {
                v_flex().gap_3().children(cards).into_any_element()
            })
            .children((!gone.is_empty()).then(|| {
                card(cx)
                    .gap_2()
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("已清理的目录（{n}）"; n: gone.len())))
                    .child(note(
                        ::djg_l10n::t!("目录没了，分支还在：在原仓库里用 git 就能找回它的提交。"),
                        cx,
                    ))
                    .children(gone.iter().map(|record| self.removed_row(record, cx)))
            }));

        v_flex()
            .p_4()
            .gap_3()
            .h(px(640.))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::Folder).size_4().text_color(muted))
                    .child(div().font_semibold().child(self.model.read(cx).project_label(&self.project)))
                    .child(div().min_w_0().truncate().text_xs().text_color(muted).child(kit::tilde(&self.project))),
            )
            .child(
                div()
                    .id("worktree-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(v_flex().gap_4().pr_2().child(body)),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("worktree-close")
                        .primary()
                        .label(::djg_l10n::t!("关闭"))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::rc::Rc;

    use djg_core::EventKind;
    use djg_plugins::workbench::WorktreeState;
    use djg_plugins::worktree;
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{WorktreeManager, baseline};
    use crate::kit::LAST_CONFIRM;
    use crate::model::{Model, ModelEvent};
    use crate::routing_bar::fixture::{World, world};
    use crate::tabs::{DiffWhat, TabKind};
    use crate::testkit::{Repo, accept_dialog, commit_all, dialog_open, draw, git, open, toasts, write};

    fn canonical(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap()
    }

    /// 记下界面模型发出的事件。
    fn watch(cx: &mut TestAppContext, model: &Entity<Model>) -> Rc<RefCell<Vec<ModelEvent>>> {
        let events = Rc::new(RefCell::new(Vec::new()));
        let sink = events.clone();
        cx.update(|cx| {
            cx.subscribe(model, move |_, event: &ModelEvent, _| sink.borrow_mut().push(event.clone())).detach()
        });
        events
    }

    fn offer(cx: &mut TestAppContext, w: &World) -> Option<Option<String>> {
        w.model.read_with(cx, |m, _| m.worktree_offer().map(|branch| branch.map(str::to_owned)))
    }

    /// 在这个文件夹里开新对话，并等后台探测完。
    fn browse(cx: &mut TestAppContext, w: &World, dir: &Path) {
        w.model.update(cx, |m, cx| m.set_workspace(dir.to_path_buf(), cx));
        w.model.update(cx, |m, cx| m.probe_worktree(cx));
        cx.run_until_parked();
    }

    fn selected_id(cx: &mut TestAppContext, w: &World) -> Option<String> {
        w.selected(cx)
    }

    #[gpui_kit::test]
    fn 新对话只在有提交的仓库里提供独立目录_总开关关了就不提供(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };

        // 探测在后台做，没做完之前什么都不提供
        w.model.update(cx, |m, cx| m.set_workspace(repo.dir.clone(), cx));
        assert_eq!(offer(cx, &w), None, "nothing is offered before the probe has finished");
        w.model.update(cx, |m, cx| m.probe_worktree(cx));
        cx.run_until_parked();
        assert_eq!(offer(cx, &w), Some(Some("main".to_string())), "a repository with commits: the branch is shown");

        // 打开开关：数出原工作目录里没提交的东西，提前说它们带不过去
        write(&repo.dir.join("a.txt"), "dirty\n");
        write(&repo.dir.join("scratch.txt"), "x");
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        cx.run_until_parked();
        w.model.read_with(cx, |m, _| {
            assert!(m.draft.worktree);
            assert_eq!(m.worktree_pending(), Some((1, 1)));
        });
        w.model.update(cx, |m, cx| m.set_worktree_draft(false, cx));
        w.model.read_with(cx, |m, _| assert!(!m.draft.worktree && m.worktree_pending().is_none()));

        // 游离 HEAD：能用，只是没有可以合回去的分支名
        let detached = Repo::new().unwrap();
        git(&detached.dir, &["checkout", "-q", "--detach"]);
        browse(cx, &w, &detached.dir);
        assert_eq!(offer(cx, &w), Some(None));

        // 不是仓库、还没有提交：不提供，开关也打不开
        let plain = repo.parent.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let unborn = repo.parent.join("unborn");
        std::fs::create_dir_all(&unborn).unwrap();
        git(&unborn, &["init", "-q", "-b", "main"]);
        for dir in [&plain, &unborn] {
            browse(cx, &w, dir);
            assert_eq!(offer(cx, &w), None, "{}", dir.display());
            w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
            w.model.read_with(cx, |m, _| assert!(!m.draft.worktree, "the switch cannot be turned on here"));
        }

        // 探测的结果只对探测的那个文件夹有效：换了文件夹、还没来得及重新探测，不能拿旧的充数
        browse(cx, &w, &repo.dir);
        assert_eq!(offer(cx, &w), Some(Some("main".to_string())));
        w.model.update(cx, |m, cx| m.set_workspace(plain.clone(), cx));
        assert_eq!(offer(cx, &w), None, "the earlier probe was for another folder");

        // 全局任务的文件夹不算项目（哪怕它碰巧是个有提交的仓库）
        let global = w.dir.clone();
        git(&global, &["init", "-q", "-b", "main"]);
        for (key, value) in [("user.name", "tester"), ("user.email", "tester@example.com"), ("commit.gpgsign", "false")]
        {
            git(&global, &["config", key, value]);
        }
        write(&global.join("a.txt"), "one\n");
        commit_all(&global, "init");
        w.model.update(cx, |m, cx| m.set_workspace(global.clone(), cx));
        w.model.update(cx, |m, cx| m.probe_worktree(cx));
        cx.run_until_parked();
        assert_eq!(offer(cx, &w), None, "a global task has no project to branch from");

        // 设置里的总开关
        browse(cx, &w, &repo.dir);
        assert_eq!(offer(cx, &w), Some(Some("main".to_string())));
        w.configure(cx, |c| c.worktree.enabled = false);
        assert_eq!(offer(cx, &w), None, "switched off in settings");
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        w.model.read_with(cx, |m, _| assert!(!m.draft.worktree));
        w.configure(cx, |c| c.worktree.enabled = true);
        assert_eq!(offer(cx, &w), Some(Some("main".to_string())));

        // 只有新对话能放进独立目录：打开一个已有的对话时不提供，回到新对话又有了
        let existing = w.core.harness.new_session(repo.dir.clone()).unwrap();
        w.model.update(cx, |m, cx| m.select(Some(existing.id.clone()), cx));
        assert_eq!(offer(cx, &w), None, "an existing conversation cannot move into a worktree");
        w.model.update(cx, |m, cx| m.new_chat(cx));
        assert_eq!(offer(cx, &w), Some(Some("main".to_string())), "a new conversation in the same folder can");
    }

    #[gpui_kit::test]
    fn 新对话放进独立目录_建好才开会话_会话在目录里干活_侧栏仍归原项目(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let events = watch(cx, &w.model);
        browse(cx, &w, &repo.dir);
        // 原工作目录里留着没提交的修改和没跟踪的新文件：它们不会带进独立目录
        write(&repo.dir.join("a.txt"), "dirty\n");
        write(&repo.dir.join("scratch.txt"), "x");
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        cx.run_until_parked();

        w.model.update(cx, |m, cx| m.send("fix the bug".into(), false, cx)).unwrap();
        // 目录还在后台建：没有会话，再发一条要被拦下
        w.model.read_with(cx, |m, _| assert!(m.worktree_preparing() && m.selected().is_none()));
        let again = w.model.update(cx, |m, cx| m.send("second".into(), false, cx));
        assert!(again.is_err(), "no second message while the directory is being prepared");
        cx.run_until_parked();

        let id = selected_id(cx, &w).expect("the session starts once the directory exists");
        w.wait_idle(&id);
        let (record, group, groups) = w.model.read_with(cx, |m, _| {
            assert!(!m.worktree_preparing() && m.worktree_error().is_none());
            assert!(!m.draft.worktree, "the switch is for this conversation only");
            let meta = m.sessions().iter().find(|meta| meta.id == id).unwrap();
            let record = m.worktree_of(&id).expect("the session is recorded as living in a worktree").clone();
            assert_eq!(meta.workspace, record.workspace(), "the session works inside the worktree");
            assert_eq!(
                m.workspace,
                record.workspace(),
                "the file tree, the Git panel and new terminals follow the conversation into the worktree"
            );
            (record, m.group_of(meta), m.sidebar_groups().into_iter().map(|(dir, _)| dir).collect::<Vec<_>>())
        });
        // 目录名是时间戳，没有信息量：界面上写成「项目 · 分支」
        w.model.read_with(cx, |m, _| {
            let expected = ::djg_l10n::t!(
                "{project} · {branch}";
                project: crate::kit::dir_name(&repo.dir),
                branch: record.branch.as_str()
            );
            assert_eq!(m.project_label(&record.path), expected);
        });
        assert_eq!(record.state, WorktreeState::Active);
        assert_eq!(record.session_id.as_deref(), Some(id.as_str()));
        assert_eq!(record.origin_dir, repo.dir);
        // 会话的第一次运行记在这个目录名下
        let stored = w.core.workbench.worktree(&record.id).unwrap().unwrap();
        assert!(stored.run_id.is_some(), "the first run is recorded against the worktree");
        assert!(
            canonical(&record.path).starts_with(canonical(&w.core.paths.worktrees_dir())),
            "{} is under the data directory",
            record.path.display()
        );
        assert_eq!(std::fs::read_to_string(record.path.join("a.txt")).unwrap(), "one\n", "it starts from the commit");
        assert!(!record.path.join("scratch.txt").exists(), "uncommitted work stays where it was");
        assert_eq!(std::fs::read_to_string(repo.dir.join("a.txt")).unwrap(), "dirty\n", "the original is untouched");

        // 侧栏：仍归原项目，没有为独立目录另开一个项目
        assert_eq!(group, repo.dir);
        assert!(groups.contains(&repo.dir) && !groups.contains(&record.path), "{groups:?}");

        // 消息发出去了；提示里说了没带过去的东西；没有任何「没建成」的反应
        let session = w.core.harness.session(&id).unwrap();
        let sent = session.events().iter().filter(|e| matches!(e.kind, EventKind::UserMessage { .. })).count();
        assert_eq!(sent, 1);
        let seen = events.borrow();
        assert_eq!(seen.iter().filter(|e| matches!(e, ModelEvent::Notice(_))).count(), 1);
        assert!(!seen.iter().any(|e| matches!(e, ModelEvent::Restore(_))));
        drop(seen);

        // 在独立目录里开新对话：回到原项目，不接着用那个目录
        w.model.update(cx, |m, cx| m.new_chat(cx));
        w.model.read_with(cx, |m, _| {
            assert!(m.selected().is_none());
            assert_eq!(m.workspace, repo.dir);
        });

        // 目录清理之后，留在里面的旧会话仍归在原项目下
        worktree::remove(&w.core.workbench, &w.core.paths, &record.id, &[]).unwrap();
        w.model.update(cx, |m, cx| m.reload_worktrees(cx));
        w.model.read_with(cx, |m, _| {
            let meta = m.sessions().iter().find(|meta| meta.id == id).unwrap();
            assert_eq!(m.worktree_of(&id).map(|rec| rec.state), Some(WorktreeState::Removed));
            assert_eq!(m.group_of(meta), repo.dir, "the old conversation still belongs to its project");
        });
    }

    #[gpui_kit::test]
    fn 没建成_文字还回输入框_原因留着_不留下会话和目录(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let events = watch(cx, &w.model);
        browse(cx, &w, &repo.dir);
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));

        // 放独立目录的地方被一个文件占了
        let blocked = w.core.paths.worktrees_dir();
        std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
        std::fs::write(&blocked, "in the way").unwrap();
        w.model.update(cx, |m, cx| m.send("hello".into(), false, cx)).unwrap();
        cx.run_until_parked();

        w.model.read_with(cx, |m, _| {
            assert!(m.selected().is_none(), "no session without a directory");
            assert!(m.sessions().is_empty());
            assert!(m.worktrees().is_empty());
            assert!(m.worktree_error().is_some());
            assert!(!m.worktree_preparing());
            assert!(m.draft.worktree, "still on: retry, or turn it off");
        });
        let seen = events.borrow().clone();
        let restored: Vec<&String> =
            seen.iter().filter_map(|e| if let ModelEvent::Restore(t) = e { Some(t) } else { None }).collect();
        assert_eq!(restored, ["hello"], "the text goes back to the input box");
        assert_eq!(git(&repo.dir, &["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1);
        assert!(git(&repo.dir, &["branch", "--list"]).lines().count() == 1, "no stray branch is left behind");

        // 挪开障碍再发：成功，旧的错误清掉
        std::fs::remove_file(&blocked).unwrap();
        w.model.update(cx, |m, cx| m.send("hello".into(), false, cx)).unwrap();
        cx.run_until_parked();
        let id = selected_id(cx, &w).expect("the retry works");
        w.wait_idle(&id);
        w.model.read_with(cx, |m, _| {
            assert!(m.worktree_error().is_none());
            assert!(m.worktree_of(&id).is_some());
        });
    }

    #[gpui_kit::test]
    fn 打开开关之后总开关被关掉_发出去的是普通对话_不建独立目录(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        browse(cx, &w, &repo.dir);
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        w.model.read_with(cx, |m, _| assert!(m.draft.worktree));

        // 开关开着的时候，设置里把独立目录整个关了
        w.configure(cx, |c| c.worktree.enabled = false);
        w.model.update(cx, |m, cx| m.send("hello".into(), false, cx)).unwrap();
        let id = selected_id(cx, &w).expect("a plain conversation starts right away");
        w.model.read_with(cx, |m, _| {
            assert!(!m.worktree_preparing());
            assert!(m.worktree_of(&id).is_none() && m.worktrees().is_empty());
            assert_eq!(m.sessions().iter().find(|meta| meta.id == id).unwrap().workspace, repo.dir);
        });
        cx.run_until_parked();
        w.wait_idle(&id);
        assert_eq!(git(&repo.dir, &["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1);
    }

    #[gpui_kit::test]
    fn 项目选定的模型用不了时_发送被拒绝_不白建一个独立目录(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        // 这个项目的偏好是一个已经不在设置里的服务商
        let project = w.core.workbench.project_for(&repo.dir).unwrap();
        w.core
            .workbench
            .set_project_model(&djg_plugins::workbench::models::ProjectModel {
                project_id: project,
                provider_id: "gone".into(),
                model_id: "gone-model".into(),
                reasoning_effort: None,
                context_limit: None,
                recipient: "gone".into(),
                updated_at: 0,
            })
            .unwrap();
        browse(cx, &w, &repo.dir);
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        w.model.read_with(cx, |m, _| assert!(m.draft.worktree && m.draft_problem().is_some()));

        let refused = w.model.update(cx, |m, cx| m.send("hello".into(), false, cx));
        assert!(refused.is_err(), "the conversation cannot start, so nothing is sent");
        cx.run_until_parked();
        w.model.read_with(cx, |m, _| {
            assert!(!m.worktree_preparing() && m.selected().is_none());
            assert!(m.sessions().is_empty() && m.worktrees().is_empty());
        });
        assert_eq!(git(&repo.dir, &["worktree", "list", "--porcelain"]).matches("worktree ").count(), 1);
        assert_eq!(git(&repo.dir, &["branch", "--list"]).lines().count(), 1, "no stray branch is left behind");
    }

    #[gpui_kit::test]
    fn 换了项目_上一个项目里打开的开关和留下的提示不带过来(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let other = Repo::new().unwrap();
        browse(cx, &w, &repo.dir);
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        cx.run_until_parked();
        w.model.read_with(cx, |m, _| assert!(m.draft.worktree && m.worktree_pending() == Some((0, 0))));

        // 放独立目录的地方被占了：发一次，留下没建成的原因
        let blocked = w.core.paths.worktrees_dir();
        std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
        std::fs::write(&blocked, "in the way").unwrap();
        w.model.update(cx, |m, cx| m.send("hello".into(), false, cx)).unwrap();
        cx.run_until_parked();
        w.model.read_with(cx, |m, _| assert!(m.worktree_error().is_some() && m.draft.worktree));

        // 去另一个项目开新对话：开关、没提交的数、没建成的原因都是上一个项目的，不带过去；回来也不会复活
        for dir in [&other.dir, &repo.dir] {
            browse(cx, &w, dir);
            w.model.read_with(cx, |m, _| {
                assert!(!m.draft.worktree, "{}", dir.display());
                assert!(m.worktree_pending().is_none() && m.worktree_error().is_none(), "{}", dir.display());
            });
        }
    }

    // ---- 管理窗口 ----

    fn manager(cx: &mut TestAppContext, w: &World, repo: &Repo) -> (AnyWindowHandle, Entity<WorktreeManager>) {
        let (model, project) = (w.model.clone(), repo.dir.clone());
        let (window, view) = open(cx, move |_, cx| cx.new(|cx| WorktreeManager::new(model, project, None, cx)));
        cx.run_until_parked();
        draw(cx, window);
        (window, view)
    }

    fn act(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<WorktreeManager>,
        f: impl FnOnce(&mut WorktreeManager, &mut gpui_kit::Window, &mut gpui_kit::Context<WorktreeManager>),
    ) {
        cx.update_window(window, |_, window, cx| view.update(cx, |this, cx| f(this, window, cx))).unwrap();
        cx.run_until_parked();
        draw(cx, window);
    }

    /// 在仓库里建一个独立目录（不经过界面），并在里面提交一个新文件。
    fn made(cx: &mut TestAppContext, w: &World, repo: &Repo) -> djg_plugins::workbench::WorktreeRecord {
        let created = worktree::create(&w.core.workbench, &w.core.paths, &repo.dir).unwrap();
        w.model.update(cx, |m, cx| m.reload_worktrees(cx));
        let record = created.record;
        write(&record.path.join("feature.txt"), "feature\n");
        commit_all(&record.path, "add feature");
        record
    }

    #[gpui_kit::test]
    fn 管理窗口_读出状态_合入要确认_有拦着的原因就不合(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let record = made(cx, &w, &repo);
        let (window, view) = manager(cx, &w, &repo);

        // 状态是后台读出来的：领先基线一个提交，改动清单里有那个新文件
        view.read_with(cx, |v, _| {
            let live = &v.live[&record.id];
            assert_eq!((live.report.ahead, live.report.modified, live.report.untracked), (1, 0, 0));
            let (deltas, truncated) = live.changes.as_ref().unwrap();
            assert!(!truncated);
            assert_eq!(deltas.iter().map(|d| (d.path.as_str(), d.status)).collect::<Vec<_>>(), [("feature.txt", 'A')]);
        });

        // 原工作目录里有没提交的改动：合入被拦下，只弹一条提示，不问确认、不动仓库
        write(&repo.dir.join("a.txt"), "dirty\n");
        act(cx, window, &view, |this, _, cx| this.refresh(cx));
        act(cx, window, &view, |this, window, cx| this.ask_merge(&record.id, window, cx));
        assert!(!dialog_open(cx, window), "nothing to confirm: it cannot be done");
        assert_eq!(toasts(cx, window), 1);
        assert!(!repo.dir.join("feature.txt").exists());

        // 清掉改动再合：先弹确认，确认了才动手
        git(&repo.dir, &["checkout", "-q", "--", "a.txt"]);
        act(cx, window, &view, |this, _, cx| this.refresh(cx));
        LAST_CONFIRM.with(|last| *last.borrow_mut() = None);
        act(cx, window, &view, |this, window, cx| this.ask_merge(&record.id, window, cx));
        assert!(dialog_open(cx, window));
        let (_, message) = LAST_CONFIRM.with(|last| last.borrow().clone()).expect("a confirmation was asked for");
        assert!(message.contains(&record.branch), "{message}");
        assert!(!repo.dir.join("feature.txt").exists(), "asking changes nothing");
        accept_dialog(cx, window);
        cx.run_until_parked();

        assert!(repo.dir.join("feature.txt").exists(), "merged into the original working directory");
        assert_eq!(git(&repo.dir, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
        assert_eq!(git(&repo.dir, &["log", "--format=%p", "-1"]).split(' ').count(), 2, "a real merge commit");
        let stored = w.core.workbench.worktree(&record.id).unwrap().unwrap();
        assert_eq!(stored.state, WorktreeState::Merged);
        assert!(stored.merged_oid.is_some());
        view.read_with(cx, |v, _| {
            assert!(v.working.is_empty());
            assert!(matches!(v.result, Some((crate::theme::Tone::Good, _))));
        });
        // 界面模型里的登记也跟着更新：侧栏和输入框上的提示条读的是它
        w.model.read_with(cx, |m, _| {
            let listed = m.worktrees().iter().find(|rec| rec.id == record.id).expect("still listed");
            assert_eq!(listed.state, WorktreeState::Merged);
        });
        assert!(!git(&repo.dir, &["branch", "--list", &record.branch]).is_empty(), "the branch is kept");
        assert!(record.path.exists(), "merging does not delete the directory");
    }

    #[gpui_kit::test]
    fn 管理窗口_清理要确认_没提交的东西拦着不删_分支永远保留(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let record = made(cx, &w, &repo);
        let (window, view) = manager(cx, &w, &repo);

        // 一个没跟踪的文件：不替用户删
        write(&record.path.join("notes.txt"), "mine");
        act(cx, window, &view, |this, _, cx| this.refresh(cx));
        act(cx, window, &view, |this, window, cx| this.ask_remove(&record.id, window, cx));
        assert!(!dialog_open(cx, window));
        assert_eq!(toasts(cx, window), 1);
        assert!(record.path.join("notes.txt").exists());

        // 没有东西拦着了：先问，确认了才删，分支留着
        std::fs::remove_file(record.path.join("notes.txt")).unwrap();
        act(cx, window, &view, |this, _, cx| this.refresh(cx));
        act(cx, window, &view, |this, window, cx| this.ask_remove(&record.id, window, cx));
        assert!(dialog_open(cx, window));
        assert!(record.path.exists(), "asking deletes nothing");
        accept_dialog(cx, window);
        cx.run_until_parked();

        assert!(!record.path.exists());
        assert_eq!(w.core.workbench.worktree(&record.id).unwrap().unwrap().state, WorktreeState::Removed);
        assert!(!git(&repo.dir, &["branch", "--list", &record.branch]).is_empty(), "the branch is kept");
        assert_eq!(git(&repo.dir, &["log", "--format=%s", &record.branch, "-1"]), "add feature", "its commits too");
        w.model.read_with(cx, |m, _| {
            assert_eq!(m.worktrees().iter().filter(|r| r.state == WorktreeState::Removed).count(), 1);
        });
    }

    #[gpui_kit::test]
    fn 管理窗口_有会话正在目录里工作时不让清理_别的目录不受影响(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        // 一个有会话的独立目录（走真实的流程），一个没有会话的
        browse(cx, &w, &repo.dir);
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        w.model.update(cx, |m, cx| m.send("go".into(), false, cx)).unwrap();
        cx.run_until_parked();
        let id = selected_id(cx, &w).expect("the session starts in a worktree");
        w.wait_idle(&id);
        let busy = w.model.read_with(cx, |m, _| m.worktree_of(&id).cloned().unwrap());
        let idle = made(cx, &w, &repo);
        let (window, view) = manager(cx, &w, &repo);

        // 助手正在那个目录里工作：不让清理，只弹一条提示
        w.model.update(cx, |m, _| m.pretend_busy(&id));
        act(cx, window, &view, |this, window, cx| this.ask_remove(&busy.id, window, cx));
        assert!(!dialog_open(cx, window), "somebody is working there");
        assert_eq!(toasts(cx, window), 1);
        assert!(busy.path.exists());

        // 另一个目录里没人：照常先问
        act(cx, window, &view, |this, window, cx| this.ask_remove(&idle.id, window, cx));
        assert!(dialog_open(cx, window));
        assert!(idle.path.exists(), "asking deletes nothing");
    }

    #[gpui_kit::test]
    fn 管理窗口_确认框开着时会话又开始干活了_真正清理前再查一遍_不删(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        browse(cx, &w, &repo.dir);
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        w.model.update(cx, |m, cx| m.send("go".into(), false, cx)).unwrap();
        cx.run_until_parked();
        let id = selected_id(cx, &w).expect("the session starts in a worktree");
        w.wait_idle(&id);
        let record = w.model.read_with(cx, |m, _| m.worktree_of(&id).cloned().unwrap());
        let (window, view) = manager(cx, &w, &repo);

        // 问的时候没人在用：弹出确认
        act(cx, window, &view, |this, window, cx| this.ask_remove(&record.id, window, cx));
        assert!(dialog_open(cx, window));
        // 确认框开着的时候，助手又在里面干活了：点「清理目录」也不删，原因留在窗口里
        w.model.update(cx, |m, _| m.pretend_busy(&id));
        accept_dialog(cx, window);
        cx.run_until_parked();
        assert!(record.path.exists(), "it is checked again right before the removal");
        assert_eq!(w.core.workbench.worktree(&record.id).unwrap().unwrap().state, WorktreeState::Active);
        view.read_with(cx, |v, _| assert!(matches!(&v.result, Some((crate::theme::Tone::Bad, _)))));
    }

    #[gpui_kit::test]
    fn 管理窗口_目录被手动删掉了也读得出来_不去读不存在的目录里的改动(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let record = made(cx, &w, &repo);
        std::fs::remove_dir_all(&record.path).unwrap();
        let (_window, view) = manager(cx, &w, &repo);
        view.read_with(cx, |v, _| {
            let live = &v.live[&record.id];
            assert!(!live.report.exists);
            assert!(matches!(&live.changes, Ok((deltas, false)) if deltas.is_empty()), "{:?}", live.changes);
        });
    }

    #[gpui_kit::test]
    fn 管理窗口_登记在别的项目身份名下的目录_原项目路径对得上也列出来(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let record = made(cx, &w, &repo);
        // 同一个文件夹在状态库里留下过另一个项目身份（文件夹挪过位置，重启后旧路径又被登记了一次）：
        // 有的目录登记在旧身份名下，只认项目身份就看不到它了
        let mut elsewhere = record.clone();
        elsewhere.id = djg_core::new_id();
        elsewhere.project_id = djg_core::new_id();
        elsewhere.path = repo.parent.join("elsewhere");
        elsewhere.session_id = None;
        elsewhere.run_id = None;
        w.core.workbench.worktree_insert(&elsewhere).unwrap();
        w.model.update(cx, |m, cx| m.reload_worktrees(cx));
        let (_window, view) = manager(cx, &w, &repo);
        let mut listed = view.read_with(cx, |v, cx| v.records(cx).into_iter().map(|r| r.id).collect::<Vec<_>>());
        listed.sort();
        let mut expected = vec![record.id, elsewhere.id];
        expected.sort();
        assert_eq!(listed, expected, "the same folder: both are listed");
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn 管理窗口_从别的路径打开同一个仓库也认得出它的目录(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let record = made(cx, &w, &repo);
        let link = repo.parent.join("link-to-repo");
        std::os::unix::fs::symlink(&repo.dir, &link).unwrap();
        let (model, project) = (w.model.clone(), link);
        let (_window, view) = open(cx, move |_, cx| cx.new(|cx| WorktreeManager::new(model, project, None, cx)));
        cx.run_until_parked();
        let listed = view.read_with(cx, |v, cx| v.records(cx).into_iter().map(|r| r.id).collect::<Vec<_>>());
        assert_eq!(listed, [record.id], "same repository, same project");
    }

    #[gpui_kit::test]
    fn 管理窗口_对比基线打开的是相对基线提交的_diff(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let record = made(cx, &w, &repo);
        let (window, view) = manager(cx, &w, &repo);
        act(cx, window, &view, |this, window, cx| this.compare(&record.id, window, cx));

        w.model.read_with(cx, |m, _| {
            let Some(TabKind::Diff(target)) = m.tabs.active().map(|tab| tab.kind.clone()) else {
                panic!("a diff tab is open");
            };
            assert_eq!(target.repo, record.path);
            assert_eq!(target.what, DiffWhat::Baseline(record.base_oid.clone()));
            assert_eq!(target, baseline(&record));
        });
    }
}
