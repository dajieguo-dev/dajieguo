//! 侧栏的「Git」页：分支、抓取/拉取/推送、暂存与提交、历史。
//!
//! 一切都通过系统的 `git` 命令完成（见 `git.rs`），耗时的操作放在后台，结束后统一刷新。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;

use crate::git::{self, Branches, Change, Commit, DiffStats, LineStat, Status};
use crate::kit::{self, icon_button, mono, note};
use crate::model::{Model, file_name};
use crate::prelude::*;
use crate::project::{Project, Repo};
use crate::sidebar::Sidebar;
use crate::tabs::{DiffTarget, DiffWhat};
use crate::theme::{Tone, tone_colors};

/// 一次最多列出这么多个改动的文件，再多的折叠起来（几千个文件的改动列表只会拖慢界面）。
const LIST_LIMIT: usize = 300;
/// 历史一次多读几条。
const LOG_PAGE: usize = 30;

const STAGED: &str = "staged";
const CHANGES: &str = "changes";
const CONFLICTS: &str = "conflicts";
const HISTORY: &str = "history";

#[derive(Clone, Copy, PartialEq, Eq)]
enum CommitMode {
    /// 提交已暂存的。
    Staged,
    /// 没暂存任何东西：先全部暂存再提交。
    All,
    /// 提交后接着推送。
    Push,
    /// 修改上一次提交。
    Amend,
}

pub struct GitPanel {
    model: Entity<Model>,
    project: Entity<Project>,
    message: Entity<TextareaState>,
    branches: Branches,
    log: Vec<Commit>,
    log_limit: usize,
    /// 历史还可能有更多。
    log_more: bool,
    /// 上一次读历史与分支时仓库的样子（根、头提交、分支）；变了才重读。
    seen: Option<(PathBuf, String, Option<String>)>,
    /// 提交说明输入框当前的提示是不是「合并中」那一种。
    merging_hint: bool,
    /// 正在跑的耗时操作（抓取、拉取、推送、提交…）。
    busy: Option<&'static str>,
    aux_ticket: u64,
    /// 各文件的增减行数（暂存区与工作区）。
    stats: DiffStats,
    /// 上一次统计增减行数时对应的 `Status` 快照。
    stats_status: Option<Arc<Status>>,
    stats_ticket: u64,
    collapsed: HashSet<&'static str>,
    _subs: Vec<Subscription>,
}

impl GitPanel {
    pub fn new(model: Entity<Model>, project: Entity<Project>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let message = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(2, 7).placeholder(::djg_l10n::t!("提交说明（⌘Enter 提交）"))
        });
        let subs = vec![
            cx.observe_in(&project, window, |this, _, window, cx| {
                this.sync(window, cx);
                cx.notify();
            }),
            // 输入时「提交」按钮的可用状态要跟着变
            cx.observe(&message, |_, _, cx| cx.notify()),
            cx.subscribe_in(&message, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { secondary: true, .. } = event {
                    this.commit(CommitMode::Staged, window, cx);
                }
            }),
        ];
        let mut this = Self {
            model,
            project,
            message,
            branches: Branches::default(),
            log: Vec::new(),
            log_limit: LOG_PAGE,
            log_more: false,
            seen: None,
            merging_hint: false,
            busy: None,
            aux_ticket: 0,
            stats: DiffStats::default(),
            stats_status: None,
            stats_ticket: 0,
            collapsed: HashSet::new(),
            _subs: subs,
        };
        this.sync(window, cx);
        this
    }

    /// 仓库换了、切了分支、有了新提交：重新读历史与分支。
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // 合并中：说明可以不写（沿用 git 拟好的）
        let merging = self.project.read(cx).status().is_some_and(|s| s.merging());
        if merging != self.merging_hint {
            self.merging_hint = merging;
            let hint = if merging {
                ::djg_l10n::t!("提交说明（不写就用默认的合并说明）")
            } else {
                ::djg_l10n::t!("提交说明（⌘Enter 提交）")
            };
            self.message.update(cx, |m, cx| m.set_placeholder(hint, window, cx));
        }
        let current_status = self.project.read(cx).status().cloned();
        let status_changed = match (&self.stats_status, &current_status) {
            (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
            (None, None) => false,
            _ => true,
        };
        if status_changed {
            self.stats_status = current_status.clone();
            match current_status {
                Some(status) => self.reload_stats(&status, cx),
                None => {
                    self.stats_ticket += 1;
                    self.stats = DiffStats::default();
                }
            }
        }
        let key = self.project.read(cx).status().map(|s| (s.toplevel.clone(), s.head.clone(), s.branch.clone()));
        if key == self.seen {
            return;
        }
        if self.seen.as_ref().map(|k| &k.0) != key.as_ref().map(|k| &k.0) {
            self.log_limit = LOG_PAGE;
            self.stats = DiffStats::default();
        }
        self.seen = key;
        if self.seen.is_some() {
            self.reload_aux(cx);
        } else {
            self.log.clear();
            self.branches = Branches::default();
        }
    }

    fn reload_stats(&mut self, status: &Status, cx: &mut Context<Self>) {
        if status.changes.is_empty() {
            self.stats_ticket += 1;
            self.stats = DiffStats::default();
            return;
        }
        let dir = status.toplevel.clone();
        let expected_dir = dir.clone();
        let untracked: Vec<String> = status.unstaged().filter(|c| c.untracked()).map(|c| c.path.clone()).collect();
        self.stats_ticket += 1;
        let ticket = self.stats_ticket;
        cx.spawn(async move |this, cx| {
            let stats = cx.background_executor().spawn(async move { git::diff_stats(&dir, &untracked) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.stats_ticket != ticket || this.dir(cx).as_ref() != Some(&expected_dir) {
                    return;
                }
                this.stats = stats;
                cx.notify();
            });
        })
        .detach();
    }

    fn dir(&self, cx: &App) -> Option<PathBuf> {
        self.project.read(cx).status().map(|s| s.toplevel.clone())
    }

    fn reload_aux(&mut self, cx: &mut Context<Self>) {
        let Some(dir) = self.dir(cx) else { return };
        let limit = self.log_limit;
        self.aux_ticket += 1;
        let ticket = self.aux_ticket;
        let expected_dir = dir.clone();
        cx.spawn(async move |this, cx| {
            let (log, branches) =
                cx.background_executor().spawn(async move { (git::log(&dir, limit), git::branches(&dir)) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.aux_ticket != ticket || this.dir(cx).as_ref() != Some(&expected_dir) {
                    return;
                }
                match log {
                    Ok(log) => {
                        this.log_more = log.len() >= this.log_limit;
                        this.log = log;
                    }
                    Err(e) => log::warn!("读取提交历史失败：{e}"),
                }
                if let Ok(branches) = branches {
                    this.branches = branches;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 在后台跑一个 git 操作；结束后提示结果（失败一定提示，成功只在 `show_ok` 时），并刷新状态。
    /// `busy` 不为空时面板上显示「正在……」并暂时不接受别的耗时操作。
    fn op(
        &mut self,
        busy: Option<&'static str>,
        show_ok: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        job: impl FnOnce(&Path) -> Result<String, String> + Send + 'static,
    ) {
        let Some(dir) = self.dir(cx) else { return };
        let owns_busy = busy.is_some();
        if owns_busy {
            if self.busy.is_some() {
                return;
            }
            self.busy = busy;
        }
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { job(&dir) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                // 只有本次调用占用了 busy 时才清零，避免 stage/unstage 提前释放 commit/push 的互斥锁。
                if owns_busy {
                    this.busy = None;
                }
                match result {
                    Ok(text) if show_ok => {
                        let text = text.trim();
                        kit::ok(
                            window,
                            cx,
                            if text.is_empty() { ::djg_l10n::t!("完成").to_string() } else { last_line(text) },
                        );
                    }
                    Ok(_) => {}
                    Err(e) => kit::fail(window, cx, e),
                }
                this.project.update(cx, |p, cx| p.refresh_git(cx));
                this.reload_aux(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // ---- 暂存、放弃 --------------------------------------------------------------------------

    fn stage(&mut self, paths: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.op(None, false, window, cx, move |dir| git::stage(dir, &paths).map(|_| String::new()));
    }

    fn unstage(&mut self, paths: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let has_commits = self.project.read(cx).status().is_some_and(|s| s.has_commits());
        self.op(None, false, window, cx, move |dir| git::unstage(dir, &paths, has_commits).map(|_| String::new()));
    }

    /// 放弃这些文件在工作区里的改动：已跟踪的还原，没被跟踪的新文件移到废纸篓。要先确认。
    fn discard(&mut self, changes: Vec<Change>, window: &mut Window, cx: &mut Context<Self>) {
        if changes.is_empty() {
            return;
        }
        let Some(top) = self.dir(cx) else { return };
        let title = match changes.as_slice() {
            [one] => ::djg_l10n::t!("放弃对「{}」的更改？", file_name(Path::new(&one.path))),
            many => ::djg_l10n::t!("放弃这 {} 个文件的更改？", many.len()),
        };
        let has_new = changes.iter().any(Change::untracked);
        let message = if has_new {
            kit::discard_note()
        } else {
            ::djg_l10n::t!("这些文件会还原成上次暂存或提交时的样子，修改无法恢复。")
        };
        let panel = cx.entity();
        kit::confirm(window, cx, title, message, ::djg_l10n::t!("放弃更改"), true, move |window, cx| {
            let (tracked, fresh): (Vec<&Change>, Vec<&Change>) = changes.iter().partition(|c| !c.untracked());
            for change in &fresh {
                let abs = top.join(&change.path);
                let project = panel.read(cx).project.clone();
                if let Err(e) = project.update(cx, |p, cx| p.trash(&abs, cx)) {
                    kit::fail(window, cx, ::djg_l10n::t!("无法移走「{}」：{e}", change.path; e: e));
                }
            }
            if !tracked.is_empty() {
                let paths: Vec<String> = tracked.iter().map(|c| c.path.clone()).collect();
                panel.update(cx, |this, cx| {
                    this.op(None, false, window, cx, move |dir| git::restore(dir, &paths).map(|_| String::new()))
                });
            } else {
                panel.update(cx, |this, cx| {
                    this.project.update(cx, |p, cx| p.refresh_git(cx));
                });
            }
        });
    }

    // ---- 提交 --------------------------------------------------------------------------------

    fn commit(&mut self, mode: CommitMode, window: &mut Window, cx: &mut Context<Self>) {
        let Some(status) = self.project.read(cx).status().cloned() else { return };
        let message = self.message.read(cx).value().trim().to_string();
        let has_staged = status.staged().next().is_some();
        let amend = mode == CommitMode::Amend;
        let merging = status.merging();
        let conflicts = status.conflicts().count();
        if conflicts > 0 {
            kit::warn(window, cx, ::djg_l10n::t!("还有 {conflicts} 个文件有冲突没解决"; conflicts: conflicts));
            return;
        }
        if message.is_empty() && !amend && !merging {
            kit::warn(window, cx, ::djg_l10n::t!("先写一句提交说明"));
            return;
        }
        if mode != CommitMode::All && !amend && !has_staged {
            kit::warn(window, cx, ::djg_l10n::t!("没有已暂存的更改：先暂存要提交的文件"));
            return;
        }
        if self.busy.is_some() {
            return;
        }
        self.busy = Some(if mode == CommitMode::Push {
            ::djg_l10n::t!("正在提交并推送…")
        } else {
            ::djg_l10n::t!("正在提交…")
        });
        let (dir, has_upstream, branch) = (status.toplevel.clone(), status.upstream.is_some(), status.branch.clone());
        let expected_dir = dir.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if mode == CommitMode::All {
                        git::stage(&dir, &[".".to_string()])?;
                    }
                    let out = git::commit(&dir, (!message.is_empty()).then_some(message.as_str()), amend)?;
                    if mode == CommitMode::Push {
                        git::push(&dir, branch.as_deref(), has_upstream)?;
                    }
                    Ok::<String, String>(out)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = None;
                match result {
                    Ok(out) => {
                        if this.dir(cx).as_ref() == Some(&expected_dir) {
                            this.message.update(cx, |m, cx| m.set_value("", window, cx));
                        }
                        kit::ok(window, cx, commit_summary(&out, mode == CommitMode::Push));
                    }
                    Err(e) => kit::fail(window, cx, e),
                }
                this.project.update(cx, |p, cx| p.refresh_git(cx));
                this.reload_aux(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    // ---- 分支与同步 --------------------------------------------------------------------------

    fn switch_branch(&mut self, name: String, remote: bool, window: &mut Window, cx: &mut Context<Self>) {
        // 远程分支 `origin/feature` 切过来时，git 会建一个跟踪它的本地分支
        self.op(Some(::djg_l10n::t!("正在切换分支…")), false, window, cx, move |dir| {
            git::switch(dir, &name, remote).map(|_| String::new())
        });
    }

    fn new_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let panel = cx.entity();
        kit::prompt(
            window,
            cx,
            ::djg_l10n::t!("新建分支"),
            ::djg_l10n::t!("分支名，比如 feature/login"),
            "",
            ::djg_l10n::t!("创建并切换"),
            move |name, window, cx| {
                if name.contains(char::is_whitespace) {
                    return Err(::djg_l10n::t!("分支名里不能有空格").to_string());
                }
                panel.update(cx, |this, cx| {
                    this.op(None, true, window, cx, move |dir| {
                        git::create_branch(dir, &name).map(|_| ::djg_l10n::t!("已创建并切换到 {name}"; name: name))
                    })
                });
                Ok(())
            },
        );
    }

    fn init_repo(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let root = self.project.read(cx).root().to_path_buf();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { git::init(&root) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Err(e) = result {
                    kit::fail(window, cx, e);
                }
                this.project.update(cx, |p, cx| p.refresh_git(cx));
            });
        })
        .detach();
    }

    // ---- 渲染：几块 --------------------------------------------------------------------------

    fn header(&self, status: &Status, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let branch_label = match (&status.branch, status.head.is_empty()) {
            (Some(b), _) => b.clone(),
            (None, true) => ::djg_l10n::t!("（还没有提交）").to_string(),
            (None, false) => ::djg_l10n::t!("游离 HEAD · {}", status.head),
        };
        let panel = cx.entity();
        let branches = self.branches.clone();
        let current = status.branch.clone();
        let switcher = Button::new("branch-switcher")
            .ghost()
            .small()
            .icon(IconName::GitBranch)
            .label(branch_label)
            .dropdown_caret(true)
            .dropdown_menu({
                let panel = panel.clone();
                move |menu, _, _| {
                    let mut menu = menu.min_w(px(240.)).max_h(px(380.)).scrollable(true);
                    for name in branches.local.iter() {
                        let (panel, target) = (panel.clone(), name.clone());
                        let is_current = current.as_deref() == Some(name.as_str());
                        menu = menu.item(PopupMenuItem::new(name.clone()).checked(is_current).on_click(
                            move |_, window, cx| {
                                if !is_current {
                                    let target = target.clone();
                                    panel.update(cx, |this, cx| this.switch_branch(target, false, window, cx))
                                }
                            },
                        ));
                    }
                    // 已经有同名本地分支的远程分支不重复列
                    let remote: Vec<&String> = branches
                        .remote
                        .iter()
                        .filter(|r| !branches.local.iter().any(|l| r.split_once('/').is_some_and(|(_, b)| b == l)))
                        .collect();
                    if !remote.is_empty() {
                        menu = menu
                            .item(PopupMenuItem::separator())
                            .item(PopupMenuItem::label(::djg_l10n::t!("远程分支")));
                        for name in remote.into_iter().take(30) {
                            let (panel, target) = (panel.clone(), name.clone());
                            menu = menu.item(PopupMenuItem::new(name.clone()).icon(IconName::CloudDownload).on_click(
                                move |_, window, cx| {
                                    let target = target.clone();
                                    panel.update(cx, |this, cx| this.switch_branch(target, true, window, cx))
                                },
                            ));
                        }
                    }
                    let panel = panel.clone();
                    menu.item(PopupMenuItem::separator()).item(
                        PopupMenuItem::new(::djg_l10n::t!("新建分支…"))
                            .icon(IconName::Plus)
                            .on_click(move |_, window, cx| panel.update(cx, |this, cx| this.new_branch(window, cx))),
                    )
                }
            });

        let busy = self.busy.is_some();
        let pull = {
            let tip: SharedString = if status.upstream.is_none() {
                ::djg_l10n::t!("拉取（当前分支还没有上游）").into()
            } else if status.behind > 0 {
                ::djg_l10n::t!("拉取（落后 {} 个提交）", status.behind).into()
            } else {
                ::djg_l10n::t!("拉取").into()
            };
            Button::new("git-pull")
                .ghost()
                .small()
                .icon(IconName::ArrowDown)
                .when(status.behind > 0, |b| b.label(status.behind.to_string()))
                .tooltip(tip)
                .disabled(busy || status.upstream.is_none())
                .on_click(cx.listener(|this, _, window, cx| {
                    this.op(Some(::djg_l10n::t!("正在拉取…")), true, window, cx, git::pull)
                }))
        };
        let push = {
            let tip: SharedString = if status.upstream.is_none() {
                ::djg_l10n::t!("推送并建立上游分支").into()
            } else if status.ahead > 0 {
                ::djg_l10n::t!("推送（领先 {} 个提交）", status.ahead).into()
            } else {
                ::djg_l10n::t!("推送").into()
            };
            let (branch, has_upstream) = (status.branch.clone(), status.upstream.is_some());
            Button::new("git-push")
                .ghost()
                .small()
                .icon(IconName::ArrowUp)
                .when(status.ahead > 0, |b| b.label(status.ahead.to_string()))
                .tooltip(tip)
                .disabled(busy || (status.head.is_empty()))
                .on_click(cx.listener(move |this, _, window, cx| {
                    let branch = branch.clone();
                    this.op(Some(::djg_l10n::t!("正在推送…")), true, window, cx, move |dir| {
                        git::push(dir, branch.as_deref(), has_upstream)
                    })
                }))
        };
        let fetch = Button::new("git-fetch")
            .ghost()
            .small()
            .icon(IconName::CloudDownload)
            .tooltip(::djg_l10n::t!("抓取远程的更新"))
            .disabled(busy)
            .on_click(cx.listener(|this, _, window, cx| {
                this.op(Some(::djg_l10n::t!("正在抓取…")), true, window, cx, git::fetch)
            }));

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
                    .child(fetch)
                    .child(pull)
                    .child(push),
            )
            .child(div().px_2().truncate().child(note(
                match (&status.upstream, status.ahead, status.behind) {
                    (Some(up), 0, 0) => ::djg_l10n::t!("跟踪 {up} · 已同步"; up: up),
                    (Some(up), a, b) => ::djg_l10n::t!("跟踪 {up} · 领先 {a} · 落后 {b}"; up: up, a: a, b: b),
                    (None, ..) if status.head.is_empty() => ::djg_l10n::t!("还没有任何提交").to_string(),
                    (None, ..) => ::djg_l10n::t!("还没有上游分支").to_string(),
                },
                cx,
            )))
            .when_some(self.busy, |this, label| {
                this.child(
                    h_flex()
                        .px_2()
                        .pt_1()
                        .gap_1p5()
                        .items_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(Spinner::new().xsmall().color(theme.primary))
                        .child(label),
                )
            })
            .border_b_1()
            .border_color(theme.sidebar_border)
    }

    fn commit_box(&self, status: &Status, cx: &Context<Self>) -> impl IntoElement {
        let staged = status.staged().count();
        let unstaged = status.unstaged().count();
        let conflicts = status.conflicts().count();
        let merging = status.merging();
        let has_message = !self.message.read(cx).value().trim().is_empty();
        let (mode, label) = if conflicts > 0 {
            (CommitMode::Staged, ::djg_l10n::t!("还有 {conflicts} 个冲突没解决"; conflicts: conflicts))
        } else if merging {
            (CommitMode::Staged, ::djg_l10n::t!("提交合并").to_string())
        } else if staged > 0 {
            (CommitMode::Staged, ::djg_l10n::t!("提交（{staged} 个已暂存）"; staged: staged))
        } else if unstaged > 0 {
            (CommitMode::All, ::djg_l10n::t!("暂存全部并提交（{unstaged}）"; unstaged: unstaged))
        } else {
            (CommitMode::Staged, ::djg_l10n::t!("提交").to_string())
        };
        let enabled = conflicts == 0
            && (has_message || merging)
            && (staged > 0 || unstaged > 0 || merging)
            && self.busy.is_none();
        let panel = cx.entity();
        let has_commits = status.has_commits();
        v_flex()
            .px_4()
            .py_2()
            .gap_1p5()
            .child(Textarea::new(&self.message))
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        Button::new("git-commit")
                            .primary()
                            .small()
                            .flex_1()
                            .label(label)
                            .disabled(!enabled)
                            .on_click(cx.listener(move |this, _, window, cx| this.commit(mode, window, cx))),
                    )
                    .child(
                        Button::new("git-commit-more")
                            .outline()
                            .small()
                            .icon(IconName::ChevronDown)
                            .tooltip(::djg_l10n::t!("更多提交方式"))
                            .dropdown_menu(move |menu, _, _| {
                                let (p1, p2) = (panel.clone(), panel.clone());
                                menu.min_w(px(200.))
                                    .item(
                                        PopupMenuItem::new(::djg_l10n::t!("提交并推送"))
                                            .icon(IconName::ArrowUp)
                                            .disabled(!enabled)
                                            .on_click(move |_, window, cx| {
                                                p1.update(cx, |this, cx| this.commit(CommitMode::Push, window, cx))
                                            }),
                                    )
                                    .item(
                                        PopupMenuItem::new(::djg_l10n::t!("修改上一次提交"))
                                            .icon(IconName::Pencil)
                                            .disabled(!has_commits)
                                            .on_click(move |_, window, cx| {
                                                p2.update(cx, |this, cx| this.commit(CommitMode::Amend, window, cx))
                                            }),
                                    )
                            }),
                    ),
            )
            .border_b_1()
            .border_color(cx.theme().sidebar_border)
    }

    /// 一组改动：标题行 + 一行一个文件。`kind` 是 `STAGED`、`CHANGES` 或 `CONFLICTS`。
    fn group(&self, kind: &'static str, status: &Status, cx: &Context<Self>) -> Option<AnyElement> {
        let items: Vec<&Change> = match kind {
            STAGED => status.staged().collect(),
            CONFLICTS => status.conflicts().collect(),
            _ => status.unstaged().collect(),
        };
        if items.is_empty() {
            return None;
        }
        let (label, icon) = match kind {
            STAGED => (::djg_l10n::t!("已暂存的更改"), IconName::CircleCheck),
            CONFLICTS => (::djg_l10n::t!("合并冲突"), IconName::TriangleAlert),
            _ => (::djg_l10n::t!("更改"), IconName::FilePen),
        };
        let collapsed = self.collapsed.contains(kind);
        let owned: Vec<Change> = items.iter().map(|c| (*c).clone()).collect();

        // 标题行右边的整组操作
        let bulk = {
            let panel = cx.entity();
            let paths: Vec<String> = owned.iter().map(|c| c.path.clone()).collect();
            let changes = owned.clone();
            match kind {
                STAGED => icon_button(
                    "bulk-unstage",
                    IconName::Minus,
                    ::djg_l10n::t!("取消暂存全部"),
                    move |_, window, cx| {
                        cx.stop_propagation();
                        let paths = paths.clone();
                        panel.update(cx, |this, cx| this.unstage(paths, window, cx))
                    },
                )
                .into_any_element(),
                CONFLICTS => icon_button(
                    "bulk-resolve",
                    IconName::Plus,
                    ::djg_l10n::t!("标记全部为已解决（暂存）"),
                    move |_, window, cx| {
                        cx.stop_propagation();
                        let paths = paths.clone();
                        panel.update(cx, |this, cx| this.stage(paths, window, cx))
                    },
                )
                .into_any_element(),
                _ => h_flex()
                    .child(icon_button("bulk-discard", IconName::Undo2, ::djg_l10n::t!("放弃全部更改"), {
                        let panel = panel.clone();
                        move |_, window, cx| {
                            cx.stop_propagation();
                            let changes = changes.clone();
                            panel.update(cx, |this, cx| this.discard(changes, window, cx))
                        }
                    }))
                    .child(icon_button(
                        "bulk-stage",
                        IconName::Plus,
                        ::djg_l10n::t!("暂存全部"),
                        move |_, window, cx| {
                            cx.stop_propagation();
                            let paths = paths.clone();
                            panel.update(cx, |this, cx| this.stage(paths, window, cx))
                        },
                    ))
                    .into_any_element(),
            }
        };

        let group_stat = match kind {
            STAGED | CHANGES => {
                let mut total = LineStat::default();
                for change in &owned {
                    if let Some(s) = self.line_stat(kind, &change.path) {
                        total.add(s);
                    }
                }
                (!total.is_empty()).then_some(total)
            }
            _ => None,
        };
        let dark = cx.theme().is_dark();
        let header = Sidebar::fold_header(
            SharedString::from(format!("git-group-{kind}")).into(),
            icon,
            label.into(),
            collapsed,
            cx,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if !this.collapsed.remove(kind) {
                this.collapsed.insert(kind);
            }
            cx.notify();
        }))
        .child(note(owned.len().to_string(), cx))
        .when_some(group_stat, |this, s| this.child(line_stat_badge(s, dark)))
        .child(bulk);

        let shown = owned.len().min(LIST_LIMIT);
        let rows = (!collapsed).then(|| {
            v_flex()
                .children(owned.iter().take(shown).enumerate().map(|(ix, c)| self.change_row(kind, ix, c, status, cx)))
                .when(owned.len() > shown, |this| {
                    this.child(
                        div()
                            .pl_5()
                            .pr_2()
                            .py_1()
                            .child(note(::djg_l10n::t!("还有 {} 个没有列出", owned.len() - shown), cx)),
                    )
                })
        });
        Some(v_flex().gap_0p5().child(header).children(rows).into_any_element())
    }

    fn change_row(
        &self,
        kind: &'static str,
        ix: usize,
        change: &Change,
        status: &Status,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let panel = cx.entity();
        let model = self.model.clone();
        let abs = status.toplevel.join(&change.path);
        let name = file_name(Path::new(&change.path));
        let parent = Path::new(&change.path)
            .parent()
            .map(|p| p.display().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_default();
        let letter = match kind {
            STAGED => change.index,
            CONFLICTS => '!',
            _ => {
                if change.untracked() {
                    'U'
                } else {
                    change.worktree
                }
            }
        };
        let tone = match letter {
            'A' | 'U' => Tone::Good,
            'D' | '!' => Tone::Bad,
            _ => Tone::Warn,
        };
        let ink = tone_colors(tone, dark).1;
        let group: SharedString = format!("change-{kind}-{ix}").into();
        let id = SharedString::from(format!("change-{kind}-{}", change.path));

        // 悬停时出现的快捷按钮
        let actions = {
            let row_bg = theme.sidebar.blend(theme.muted.opacity(0.7));
            let (p1, p2, p3) = (panel.clone(), panel.clone(), panel.clone());
            let open = {
                let (model, abs) = (model.clone(), abs.clone());
                icon_button(format!("open-{id}"), IconName::File, ::djg_l10n::t!("打开文件"), move |_, _, cx| {
                    cx.stop_propagation();
                    let abs = abs.clone();
                    model.update(cx, |m, cx| m.open_file(abs, false, cx))
                })
            };
            let path = change.path.clone();
            let c = change.clone();
            let row_actions = match kind {
                STAGED => vec![
                    icon_button(
                        format!("unstage-{id}"),
                        IconName::Minus,
                        ::djg_l10n::t!("取消暂存"),
                        move |_, window, cx| {
                            cx.stop_propagation();
                            let paths = vec![path.clone()];
                            p1.update(cx, |this, cx| this.unstage(paths, window, cx))
                        },
                    )
                    .into_any_element(),
                ],
                CONFLICTS => vec![
                    icon_button(
                        format!("resolve-{id}"),
                        IconName::Plus,
                        ::djg_l10n::t!("标记为已解决"),
                        move |_, window, cx| {
                            cx.stop_propagation();
                            let paths = vec![path.clone()];
                            p2.update(cx, |this, cx| this.stage(paths, window, cx))
                        },
                    )
                    .into_any_element(),
                ],
                _ => vec![
                    icon_button(
                        format!("discard-{id}"),
                        IconName::Undo2,
                        ::djg_l10n::t!("放弃更改"),
                        move |_, window, cx| {
                            cx.stop_propagation();
                            let changes = vec![c.clone()];
                            p3.update(cx, |this, cx| this.discard(changes, window, cx))
                        },
                    )
                    .into_any_element(),
                    icon_button(format!("stage-{id}"), IconName::Plus, ::djg_l10n::t!("暂存"), {
                        let path = path.clone();
                        move |_, window, cx| {
                            cx.stop_propagation();
                            let paths = vec![path.clone()];
                            p2.update(cx, |this, cx| this.stage(paths, window, cx))
                        }
                    })
                    .into_any_element(),
                ],
            };
            h_flex()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .pl_6()
                .pr_2()
                .gap_0p5()
                .items_center()
                .rounded_r(px(8.))
                .bg(linear_gradient(90., linear_color_stop(row_bg.opacity(0.), 0.), linear_color_stop(row_bg, 0.4)))
                .opacity(0.)
                .group_hover(group.clone(), |style| style.opacity(1.))
                .child(open)
                .children(row_actions)
        };

        let menu = {
            let (panel, model, change, abs, status_top) =
                (panel.clone(), model.clone(), change.clone(), abs.clone(), status.toplevel.clone());
            move |menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
                let mut menu = menu.min_w(px(200.));
                let diff_target = match kind {
                    STAGED => Some(DiffWhat::Staged(change.path.clone())),
                    CONFLICTS => None,
                    _ => Some(DiffWhat::Changes(change.path.clone())),
                };
                if let Some(what) = diff_target {
                    let (model, repo) = (model.clone(), status_top.clone());
                    menu =
                        menu.item(PopupMenuItem::new(::djg_l10n::t!("查看更改")).icon(IconName::GitCompare).on_click(
                            move |_, _, cx| {
                                let target = DiffTarget { repo: repo.clone(), what: what.clone() };
                                model.update(cx, |m, cx| m.open_diff(target, false, cx))
                            },
                        ));
                }
                let (m, a) = (model.clone(), abs.clone());
                menu = menu.item(PopupMenuItem::new(::djg_l10n::t!("打开文件")).icon(IconName::File).on_click(
                    move |_, _, cx| {
                        let a = a.clone();
                        m.update(cx, |m, cx| m.open_file(a, false, cx))
                    },
                ));
                let (p, path) = (panel.clone(), change.path.clone());
                match kind {
                    STAGED => {
                        menu = menu.item(PopupMenuItem::new(::djg_l10n::t!("取消暂存")).icon(IconName::Minus).on_click(
                            move |_, window, cx| {
                                let paths = vec![path.clone()];
                                p.update(cx, |this, cx| this.unstage(paths, window, cx))
                            },
                        ))
                    }
                    _ => {
                        menu = menu.item(
                            PopupMenuItem::new(if kind == CONFLICTS {
                                ::djg_l10n::t!("标记为已解决")
                            } else {
                                ::djg_l10n::t!("暂存")
                            })
                            .icon(IconName::Plus)
                            .on_click(move |_, window, cx| {
                                let paths = vec![path.clone()];
                                p.update(cx, |this, cx| this.stage(paths, window, cx))
                            }),
                        );
                        if kind == CHANGES {
                            let (p, c) = (panel.clone(), change.clone());
                            menu = menu.item(
                                PopupMenuItem::new(::djg_l10n::t!("放弃更改…")).icon(IconName::Undo2).on_click(
                                    move |_, window, cx| {
                                        let changes = vec![c.clone()];
                                        p.update(cx, |this, cx| this.discard(changes, window, cx))
                                    },
                                ),
                            );
                        }
                    }
                }
                let rel = change.path.clone();
                let m = model.clone();
                let a = abs.clone();
                menu.item(PopupMenuItem::separator())
                    .item(PopupMenuItem::new(::djg_l10n::t!("加入对话")).icon(IconName::AtSign).on_click(
                        move |_, _, cx| {
                            let text = format!("@{rel} ");
                            m.update(cx, |m, cx| m.insert_into_chat(text, cx))
                        },
                    ))
                    .item(
                        PopupMenuItem::new(kit::reveal_label())
                            .icon(IconName::ExternalLink)
                            .on_click(move |_, _, cx| cx.reveal_path(&a)),
                    )
            }
        };

        let target = match kind {
            STAGED => Some(DiffWhat::Staged(change.path.clone())),
            CONFLICTS => None,
            _ => Some(DiffWhat::Changes(change.path.clone())),
        };
        let repo = status.toplevel.clone();
        let stat = self.line_stat(kind, &change.path).filter(|s| !s.is_empty());
        h_flex()
            .id(id)
            .group(group)
            .relative()
            .w_full()
            .h(px(26.))
            .pl_5()
            .pr_2()
            .gap_1p5()
            .items_center()
            .rounded(px(6.))
            .text_sm()
            .cursor_pointer()
            .hover(|style| style.bg(theme.muted.opacity(0.6)))
            .on_click(move |event: &ClickEvent, _, cx| {
                if !event.standard_click() {
                    return;
                }
                let pin = event.click_count() >= 2;
                match &target {
                    Some(what) => {
                        let target = DiffTarget { repo: repo.clone(), what: what.clone() };
                        model.update(cx, |m, cx| m.open_diff(target, !pin, cx))
                    }
                    None => {
                        let abs = abs.clone();
                        model.update(cx, |m, cx| m.open_file(abs, !pin, cx))
                    }
                }
            })
            .child(div().w(px(14.)).flex_shrink_0().text_xs().font_semibold().text_color(ink).child(letter.to_string()))
            .child(div().min_w_0().truncate().child(match &change.from {
                Some(from) => format!("{} → {name}", file_name(Path::new(from))),
                None => name,
            }))
            .child(div().flex_1().min_w_0().truncate().child(note(parent, cx)))
            .when_some(stat, |this, s| this.child(line_stat_badge(s, dark)))
            .child(actions)
            .context_menu(menu)
            .into_any_element()
    }

    fn history(&self, status: &Status, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let collapsed = self.collapsed.contains(HISTORY);
        let header =
            Sidebar::fold_header("git-history".into(), IconName::Clock, ::djg_l10n::t!("历史").into(), collapsed, cx)
                .on_click(cx.listener(|this, _, _, cx| {
                    if !this.collapsed.remove(HISTORY) {
                        this.collapsed.insert(HISTORY);
                    }
                    cx.notify();
                }));
        let repo = status.toplevel.clone();
        let rows = (!collapsed).then(|| {
            v_flex()
                .children(self.log.iter().map(|commit| self.commit_row(&repo, commit, cx)))
                .when(self.log.is_empty(), |this| {
                    this.child(div().pl_5().pr_2().py_1().child(note(::djg_l10n::t!("还没有提交"), cx)))
                })
                .when(self.log_more, |this| {
                    this.child(
                        div().px_2().py_1().child(
                            Button::new("git-more-log")
                                .ghost()
                                .small()
                                .w_full()
                                .label(::djg_l10n::t!("加载更多"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.log_limit += LOG_PAGE;
                                    this.reload_aux(cx);
                                })),
                        ),
                    )
                })
        });
        let _ = theme;
        v_flex().gap_0p5().child(header).children(rows).into_any_element()
    }

    fn commit_row(&self, repo: &Path, commit: &Commit, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let model = self.model.clone();
        let when = chrono::DateTime::from_timestamp(commit.time, 0).map(kit::rel_time).unwrap_or_default();
        let refs: Vec<(String, bool)> = commit
            .refs
            .split(", ")
            .filter(|r| !r.is_empty())
            .map(|r| match r.strip_prefix("HEAD -> ") {
                Some(branch) => (branch.to_string(), true),
                None => (r.to_string(), false),
            })
            .take(4)
            .collect();
        let target = DiffTarget { repo: repo.to_path_buf(), what: DiffWhat::Commit(commit.hash.clone()) };
        let menu = {
            let (hash, subject, short) = (commit.hash.clone(), commit.subject.clone(), commit.short.clone());
            let (model, target) = (model.clone(), target.clone());
            move |menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
                let (m, t) = (model.clone(), target.clone());
                let (h, s) = (hash.clone(), subject.clone());
                menu.min_w(px(180.))
                    .item(PopupMenuItem::new(::djg_l10n::t!("查看这次提交")).icon(IconName::GitCompare).on_click(
                        move |_, _, cx| {
                            let t = t.clone();
                            m.update(cx, |m, cx| m.open_diff(t, false, cx))
                        },
                    ))
                    .item(PopupMenuItem::separator())
                    .item(PopupMenuItem::new(::djg_l10n::t!("复制提交号")).icon(IconName::Copy).on_click({
                        let short = short.clone();
                        move |_, window, cx| kit::copy(window, cx, &h, &::djg_l10n::t!("提交号 {short}"; short: short))
                    }))
                    .item(
                        PopupMenuItem::new(::djg_l10n::t!("复制提交说明"))
                            .icon(IconName::Copy)
                            .on_click(move |_, window, cx| kit::copy(window, cx, &s, ::djg_l10n::t!("提交说明"))),
                    )
            }
        };
        let dark = theme.is_dark();
        h_flex()
            .id(SharedString::from(format!("commit-{}", commit.hash)))
            .w_full()
            .pl_5()
            .pr_2()
            .py_1()
            .gap_2()
            .items_start()
            .rounded(px(6.))
            .cursor_pointer()
            .hover(|style| style.bg(theme.muted.opacity(0.6)))
            .on_click(move |event: &ClickEvent, _, cx| {
                if event.standard_click() {
                    let target = target.clone();
                    let pin = event.click_count() >= 2;
                    model.update(cx, |m, cx| m.open_diff(target, !pin, cx))
                }
            })
            .child(div().mt(px(6.)).child(kit::dot(theme.muted_foreground.opacity(0.7)).size(px(6.))))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().min_w_0().truncate().text_sm().child(commit.subject.clone()))
                            .child(
                                mono(commit.short.clone(), cx)
                                    .text_xs()
                                    .flex_shrink_0()
                                    .text_color(theme.muted_foreground),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(div().flex_shrink_0().child(note(format!("{} · {when}", commit.author), cx)))
                            .child(h_flex().min_w_0().gap_1().overflow_hidden().children(refs.into_iter().map(
                                |(name, head)| {
                                    let (wash, ink) = if head {
                                        (theme.primary.opacity(0.14), theme.primary)
                                    } else if name.starts_with("tag: ") {
                                        let (w, i, _) = tone_colors(Tone::Warn, dark);
                                        (w, i)
                                    } else {
                                        (theme.muted, theme.muted_foreground)
                                    };
                                    div()
                                        .flex_shrink_0()
                                        .px_1()
                                        .rounded(px(4.))
                                        .bg(wash)
                                        .text_color(ink)
                                        .text_xs()
                                        .child(name)
                                },
                            ))),
                    ),
            )
            .context_menu(menu)
            .into_any_element()
    }

    fn line_stat(&self, kind: &'static str, path: &str) -> Option<LineStat> {
        match kind {
            STAGED => self.stats.staged.get(path).copied(),
            CHANGES => self.stats.unstaged.get(path).copied(),
            _ => None,
        }
    }

    fn repo_switcher(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let project = self.project.read(cx);
        let candidates = project.git_candidates();
        let independent = project.independent();
        if candidates.len() <= 1 && !(independent && !candidates.is_empty()) {
            return None;
        }
        let active = project.active_git_root().to_path_buf();
        let project_entity = self.project.clone();
        let theme = cx.theme();
        let label = kit::dir_name(&active);
        let tip = kit::tilde(&active);
        Some(
            h_flex()
                .px_4()
                .py_1p5()
                .gap_1p5()
                .items_center()
                .border_b_1()
                .border_color(theme.sidebar_border)
                .child(Icon::new(IconName::Layers).size_3p5().flex_shrink_0().text_color(theme.muted_foreground))
                .child(div().text_xs().text_color(theme.muted_foreground).flex_shrink_0().child(::djg_l10n::t!("仓库")))
                .child(
                    Button::new("git-repo-switcher")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Folder)
                        .label(label)
                        .tooltip(tip)
                        .dropdown_caret(true)
                        .dropdown_menu(move |mut menu, _, _| {
                            menu = menu.min_w(px(230.));
                            for dir in &candidates {
                                let p = project_entity.clone();
                                let target = dir.clone();
                                let is_cur = *dir == active;
                                menu = menu.item(
                                    PopupMenuItem::new(format!("{} · {}", kit::dir_name(dir), kit::tilde(dir)))
                                        .checked(is_cur)
                                        .on_click(move |_, _, cx| {
                                            p.update(cx, |proj, cx| proj.set_git_root(target.clone(), cx))
                                        }),
                                );
                            }
                            menu
                        }),
                )
                .into_any_element(),
        )
    }

    fn empty(&self, title: &str, hint: &str, action: Option<AnyElement>, cx: &Context<Self>) -> AnyElement {
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_2()
            .px_6()
            .child(Icon::new(IconName::GitBranch).size_8().text_color(cx.theme().muted_foreground))
            .child(div().text_sm().font_medium().child(title.to_string()))
            .child(div().text_center().child(note(hint.to_string(), cx)))
            .children(action)
            .into_any_element()
    }
}

impl Render for GitPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (repo, status, empty_independent, root): (Repo, Option<Arc<Status>>, bool, PathBuf) = {
            let p = self.project.read(cx);
            (p.repo(), p.status().cloned(), p.independent() && p.linked().is_empty(), p.root().to_path_buf())
        };
        let repo_bar = self.repo_switcher(cx);
        let error = self.project.read(cx).git_error().map(str::to_string);
        let body = if empty_independent {
            let model = self.model.clone();
            self.empty(
                ::djg_l10n::t!("当前工作区暂未关联目录"),
                ::djg_l10n::t!("关联一个或多个项目目录后，即可在这里切换并管理各仓库的 Git 状态。"),
                Some(
                    Button::new("git-link-folder")
                        .primary()
                        .small()
                        .icon(IconName::FolderPlus)
                        .label(::djg_l10n::t!("关联目录"))
                        .on_click(move |_, window, cx| {
                            crate::workspace_dialog::open(model.clone(), root.clone(), window, cx)
                        })
                        .into_any_element(),
                ),
                cx,
            )
        } else {
            match (repo, status) {
                (Repo::Git, Some(status)) => {
                    let groups = [CONFLICTS, STAGED, CHANGES].into_iter().filter_map(|k| self.group(k, &status, cx));
                    let clean = status.changes.is_empty();
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .child(self.header(&status, cx))
                        .child(self.commit_box(&status, cx))
                        .child(
                            div().id("git-scroll").flex_1().min_h_0().overflow_y_scrollbar().child(
                                v_flex()
                                    .gap_1p5()
                                    .px_2()
                                    .py_2()
                                    .children(error.map(|e| {
                                        div()
                                            .px_2()
                                            .text_xs()
                                            .text_color(tone_colors(Tone::Bad, cx.theme().is_dark()).1)
                                            .child(e)
                                    }))
                                    .children(groups)
                                    .when(clean, |this| {
                                        this.child(
                                            div().px_2().py_1().child(note(::djg_l10n::t!("没有未提交的更改"), cx)),
                                        )
                                    })
                                    .child(self.history(&status, cx)),
                            ),
                        )
                        .into_any_element()
                }
                (Repo::None, _) => {
                    let panel = cx.entity();
                    self.empty(
                        ::djg_l10n::t!("这个文件夹还不是 Git 仓库"),
                        ::djg_l10n::t!("初始化之后就可以在这里暂存、提交、看历史了。"),
                        Some(
                            Button::new("git-init")
                                .primary()
                                .small()
                                .label(::djg_l10n::t!("初始化仓库"))
                                .on_click(move |_, window, cx| panel.update(cx, |this, cx| this.init_repo(window, cx)))
                                .into_any_element(),
                        ),
                        cx,
                    )
                }
                (Repo::NoGit, _) => self.empty(::djg_l10n::t!("没有找到 git"), git::missing_hint(), None, cx),
                _ => self.empty(::djg_l10n::t!("正在读取仓库状态…"), "", None, cx),
            }
        };
        v_flex().id("git-panel").flex_1().min_h_0().bg(cx.theme().sidebar).children(repo_bar).child(body)
    }
}

/// 提交成功后的一句话：取 git 输出的第一行（`[main abc1234] 说明`）。
fn commit_summary(output: &str, pushed: bool) -> String {
    let first = output.lines().next().unwrap_or("").trim();
    let base = if first.is_empty() {
        ::djg_l10n::t!("已提交").to_string()
    } else {
        ::djg_l10n::t!("已提交 {first}"; first: first)
    };
    if pushed { ::djg_l10n::t!("{base}，并已推送"; base: base) } else { base }
}

/// 一段命令输出里最后一行有内容的（拉取、推送的结尾通常是结论）。
fn last_line(text: &str) -> String {
    text.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or(::djg_l10n::t!("完成")).to_string()
}

/// 增减行数角标（与 `diffview.rs` 保持一致的配色与减号 `−`）。
fn line_stat_badge(stat: LineStat, dark: bool) -> impl IntoElement {
    h_flex()
        .flex_shrink_0()
        .gap_1()
        .text_xs()
        .items_center()
        .when(stat.added > 0, |this| {
            this.child(div().text_color(tone_colors(Tone::Good, dark).1).child(format!("+{}", stat.added)))
        })
        .when(stat.deleted > 0, |this| {
            this.child(div().text_color(tone_colors(Tone::Bad, dark).1).child(format!("−{}", stat.deleted)))
        })
}
