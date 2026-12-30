//! Diff 标签：一个文件在工作区里或暂存区里的更改，或一次提交的全部更改。
//!
//! 补丁由 `git` 生成，交给组件库的 `Diff` 显示（语法高亮、并排/统一、折叠没改动的部分、选中复制都是现成的）。
//! 太大的补丁只显示前面一段；文件被改动、暂存状态变了，会自动重新读。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::component::ActiveTheme;
use gpui_kit::component::diff::{Diff, DiffFile, DiffMode, DiffParseOptions, DiffState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;

use crate::git::{self, Change, CommitInfo};
use crate::kit::{self, Segmented, icon_button, mono, note, tag};
use crate::model::{Model, file_name};
use crate::prelude::*;
use crate::project::{Project, ProjectEvent};
use crate::tabs::{DiffTarget, DiffWhat};
use crate::theme::{Tone, tone_colors};

/// 补丁超过这个大小就只显示前面一段（一个巨大的 Diff 光解析、排版就会卡住界面）。
const PATCH_LIMIT: usize = 2 * 1024 * 1024;

/// 上一次选的是不是并排：新开的 Diff 标签沿用它。
static SPLIT: AtomicBool = AtomicBool::new(false);

/// 现在偏好的是不是并排；整轮审查里的差异也沿用它，在哪里切换，另一处下次打开就跟着变。
pub(crate) fn prefers_split() -> bool {
    SPLIT.load(Ordering::Relaxed)
}

pub(crate) fn remember_split(split: bool) {
    SPLIT.store(split, Ordering::Relaxed);
}

enum Body {
    Loading,
    Ready,
    /// 没有更改。
    Empty,
    Failed(String),
}

struct Loaded {
    files: Vec<DiffFile>,
    truncated: bool,
    info: Option<CommitInfo>,
}

pub struct DiffView {
    model: Entity<Model>,
    project: Entity<Project>,
    target: DiffTarget,
    /// 要对比的文件在磁盘上的完整路径（提交没有）。
    abs: Option<PathBuf>,
    state: Entity<DiffState>,
    body: Body,
    files: usize,
    additions: usize,
    deletions: usize,
    truncated: bool,
    info: Option<CommitInfo>,
    split: bool,
    wrap: bool,
    /// 读取的世代：有新的读取发起后，旧的结果作废。
    ticket: u64,
    /// 正在执行暂存/取消暂存，防止连点并发竞争 `.git/index.lock`。
    staging: bool,
    /// 上一次读取时这个文件在 Git 状态里的样子；暂存、取消暂存后它会变，就得重新读。
    seen: Option<Change>,
    _subs: Vec<Subscription>,
}

impl DiffView {
    pub fn new(model: Entity<Model>, project: Entity<Project>, target: DiffTarget, cx: &mut Context<Self>) -> Self {
        let split = prefers_split();
        let mode = if split { DiffMode::Split } else { DiffMode::Unified };
        let state = cx.new(|cx| DiffState::new(Vec::new(), cx).with_mode(mode));
        let abs = match &target.what {
            DiffWhat::Changes(rel) | DiffWhat::Staged(rel) => Some(target.repo.join(rel)),
            DiffWhat::Commit(_) | DiffWhat::Baseline(_) => None,
        };
        let subs = vec![
            // 文件在磁盘上被改了（自己、Agent、别的程序）：工作区里的 Diff 跟着变
            cx.subscribe(&project, |this, _, event: &ProjectEvent, cx| {
                let ProjectEvent::Changed(paths) = event;
                if this.abs.as_ref().is_some_and(|abs| paths.contains(abs)) {
                    this.reload(cx);
                }
            }),
            // 暂存、取消暂存、提交之后，同一个文件的 Diff 就不一样了
            cx.observe(&project, |this, project, cx| {
                if this.abs.is_none() {
                    return;
                }
                let now = this.change_now(project.read(cx));
                if now != this.seen {
                    this.seen = now;
                    this.reload(cx);
                }
            }),
        ];
        let mut this = Self {
            seen: None,
            model,
            project,
            target,
            abs,
            state,
            body: Body::Loading,
            files: 0,
            additions: 0,
            deletions: 0,
            truncated: false,
            info: None,
            split,
            wrap: true,
            ticket: 0,
            staging: false,
            _subs: subs,
        };
        this.seen = this.change_now(this.project.read(cx));
        this.reload(cx);
        this
    }

    /// 这个文件现在在 Git 状态里的样子；状态属于别的仓库（切过项目）时不比较。
    fn change_now(&self, project: &Project) -> Option<Change> {
        let rel = match &self.target.what {
            DiffWhat::Changes(rel) | DiffWhat::Staged(rel) => rel,
            DiffWhat::Commit(_) | DiffWhat::Baseline(_) => return None,
        };
        let status = project.status()?;
        if status.toplevel != self.target.repo {
            return None;
        }
        status.change(rel).cloned()
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.ticket += 1;
        let ticket = self.ticket;
        let target = self.target.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx.background_executor().spawn(async move { load(&target) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.ticket == ticket {
                    this.apply(loaded, cx);
                }
            });
        })
        .detach();
    }

    fn apply(&mut self, loaded: Result<Loaded, String>, cx: &mut Context<Self>) {
        match loaded {
            Ok(loaded) => {
                self.files = loaded.files.len();
                self.additions = loaded.files.iter().map(DiffFile::additions).sum();
                self.deletions = loaded.files.iter().map(DiffFile::deletions).sum();
                self.truncated = loaded.truncated;
                self.info = loaded.info;
                self.body = if loaded.files.is_empty() { Body::Empty } else { Body::Ready };
                self.state.update(cx, |state, cx| state.set_files(loaded.files, cx));
            }
            Err(e) => {
                self.files = 0;
                self.body = Body::Failed(e);
            }
        }
        cx.notify();
    }

    fn set_mode(&mut self, split: bool, cx: &mut Context<Self>) {
        self.split = split;
        remember_split(split);
        self.state.update(cx, |state, cx| state.set_mode(if split { DiffMode::Split } else { DiffMode::Unified }, cx));
        cx.notify();
    }

    /// 暂存或取消暂存这个文件。
    fn toggle_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.staging {
            return;
        }
        let (rel, stage) = match &self.target.what {
            DiffWhat::Changes(rel) => (rel.clone(), true),
            DiffWhat::Staged(rel) => (rel.clone(), false),
            DiffWhat::Commit(_) | DiffWhat::Baseline(_) => return,
        };
        self.staging = true;
        let project = self.project.clone();
        let repo = self.target.repo.clone();
        let refresh_repo = repo.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if stage {
                        git::stage(&repo, &[rel])
                    } else {
                        let has_commits = git::has_commits(&repo);
                        git::unstage(&repo, &[rel], has_commits)
                    }
                })
                .await;
            // 即使 Diff 标签在后台 git 执行期间关闭，仍刷新全局 Project 的 Git 状态。
            project.update(cx, |p, cx| {
                if p.status().is_some_and(|s| s.toplevel == refresh_repo) {
                    p.refresh_git(cx);
                }
            });
            let _ = this.update_in(cx, |this, window, cx| {
                this.staging = false;
                if let Err(e) = result {
                    kit::fail(window, cx, e);
                }
            });
        })
        .detach();
    }

    // ---- 渲染 --------------------------------------------------------------------------------

    fn title(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        match &self.target.what {
            DiffWhat::Changes(rel) | DiffWhat::Staged(rel) => {
                let staged = matches!(self.target.what, DiffWhat::Staged(_));
                let path = Path::new(rel);
                let parent = path.parent().map(|p| p.display().to_string()).filter(|p| !p.is_empty());
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(Icon::new(kit::file_icon(path)).size_4().text_color(theme.muted_foreground))
                    .child(div().font_medium().truncate().child(file_name(path)))
                    .children(parent.map(|p| div().truncate().child(note(p, cx))))
                    .child(tag(
                        if staged { Tone::Good } else { Tone::Warn },
                        if staged { ::djg_l10n::t!("已暂存") } else { ::djg_l10n::t!("工作区") },
                        cx,
                    ))
                    .into_any_element()
            }
            DiffWhat::Commit(hash) => {
                let subject = self
                    .info
                    .as_ref()
                    .and_then(|i| i.message.lines().next())
                    .map(str::to_string)
                    .unwrap_or_else(|| ::djg_l10n::t!("提交").to_string());
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(Icon::new(IconName::GitCommitHorizontal).size_4().text_color(theme.muted_foreground))
                    .child(div().font_medium().truncate().child(subject))
                    .child(
                        mono(hash.chars().take(7).collect::<String>(), cx).text_xs().text_color(theme.muted_foreground),
                    )
                    .into_any_element()
            }
            DiffWhat::Baseline(base) => h_flex()
                .gap_2()
                .items_center()
                .min_w_0()
                .child(Icon::new(IconName::GitCompare).size_4().text_color(theme.muted_foreground))
                .child(div().font_medium().truncate().child(::djg_l10n::t!("相对基线的全部改动")))
                .child(mono(base.chars().take(7).collect::<String>(), cx).text_xs().text_color(theme.muted_foreground))
                .into_any_element(),
        }
    }

    fn toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let model = self.model.clone();
        let ready = matches!(self.body, Body::Ready);
        let view = cx.entity();

        let stats = ready.then(|| {
            h_flex()
                .gap_1p5()
                .text_xs()
                .items_center()
                .child(div().text_color(tone_colors(Tone::Good, dark).1).child(format!("+{}", self.additions)))
                .child(div().text_color(tone_colors(Tone::Bad, dark).1).child(format!("−{}", self.deletions)))
                .when(self.files > 1, |this| this.child(note(::djg_l10n::t!("{} 个文件", self.files), cx)))
        });

        let jump = (ready && self.files > 1).then(|| {
            let state = self.state.clone();
            let names: Vec<String> =
                self.state.read(cx).files().iter().take(200).map(|f| f.path().to_string()).collect();
            Button::new("diff-jump")
                .ghost()
                .small()
                .icon(IconName::FileDiff)
                .label(::djg_l10n::t!("跳到文件"))
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.min_w(px(260.)).max_h(px(380.)).scrollable(true);
                    for name in &names {
                        let (state, path) = (state.clone(), name.clone());
                        menu = menu.item(
                            PopupMenuItem::new(name.clone())
                                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.scroll_to_file(&path, cx))),
                        );
                    }
                    menu
                })
        });

        let stage_button = match &self.target.what {
            DiffWhat::Changes(_) | DiffWhat::Staged(_) => {
                let staged = matches!(self.target.what, DiffWhat::Staged(_));
                Some(
                    Button::new("diff-stage")
                        .ghost()
                        .small()
                        .icon(if staged { IconName::Minus } else { IconName::Plus })
                        .label(if staged { ::djg_l10n::t!("取消暂存") } else { ::djg_l10n::t!("暂存") })
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_stage(window, cx))),
                )
            }
            DiffWhat::Commit(_) | DiffWhat::Baseline(_) => None,
        };

        let open_file = self.abs.clone().filter(|abs| abs.is_file()).map(|abs| {
            icon_button(
                "diff-open-file",
                IconName::FilePen,
                ::djg_l10n::t!("在编辑器里打开这个文件"),
                move |_, _, cx| {
                    let abs = abs.clone();
                    model.update(cx, |m, cx| m.open_file(abs, false, cx))
                },
            )
        });

        h_flex()
            .w_full()
            .h(px(40.))
            .flex_shrink_0()
            .px_3()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(div().min_w_0().child(self.title(cx)))
            .children(stats)
            .child(div().flex_1())
            .children(jump)
            .child(
                Segmented::new("diff-mode", [::djg_l10n::t!("统一"), ::djg_l10n::t!("并排")], usize::from(self.split))
                    .compact()
                    .on_select(move |ix, _, cx| view.update(cx, |this, cx| this.set_mode(*ix == 1, cx))),
            )
            .child(
                Button::new("diff-wrap")
                    .ghost()
                    .small()
                    .icon(IconName::TextWrap)
                    .tooltip(::djg_l10n::t!("自动换行"))
                    .selected(self.wrap)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.wrap = !this.wrap;
                        cx.notify();
                    })),
            )
            .children(stage_button)
            .when_some(self.abs.clone(), |row, abs| {
                let model = self.model.clone();
                row.child(icon_button(
                    "diff-send-to-chat",
                    IconName::MessageSquare,
                    ::djg_l10n::t!("发送到对话"),
                    move |_, _, cx| {
                        let abs = abs.clone();
                        model.update(cx, |m, cx| {
                            let shown = abs.strip_prefix(&m.workspace).unwrap_or(&abs).display();
                            m.insert_into_chat(format!("{shown} "), cx);
                        });
                    },
                ))
            })
            .children(open_file)
    }

    /// 提交的说明：一句话标题之外的正文、作者、时间、提交号。
    fn commit_card(&self, info: &CommitInfo, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let mut lines = info.message.lines();
        let _subject = lines.next();
        let body = lines.collect::<Vec<_>>().join("\n").trim().to_string();
        let when = chrono::DateTime::parse_from_rfc3339(&info.date)
            .map(|d| d.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|_| info.date.clone());
        let hash = info.hash.clone();
        v_flex()
            .px_4()
            .py_2p5()
            .gap_1p5()
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.35))
            .when(!body.is_empty(), |this| this.child(div().text_sm().max_h(px(160.)).overflow_hidden().child(body)))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(note(format!("{} · {when}", info.author), cx))
                    .child(
                        mono(info.hash.chars().take(12).collect::<String>(), cx)
                            .text_xs()
                            .text_color(theme.muted_foreground),
                    )
                    .child(icon_button(
                        "diff-copy-hash",
                        IconName::Copy,
                        ::djg_l10n::t!("复制提交号"),
                        move |_, window, cx| kit::copy(window, cx, &hash, ::djg_l10n::t!("提交号")),
                    )),
            )
    }

    fn message(&self, text: impl Into<SharedString>, cx: &Context<Self>) -> AnyElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .px_8()
            .text_center()
            .child(note(text, cx))
            .into_any_element()
    }
}

impl Render for DiffView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let body = match &self.body {
            Body::Loading => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().color(theme.primary))
                .into_any_element(),
            Body::Failed(e) => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .px_8()
                .text_sm()
                .text_color(tone_colors(Tone::Bad, dark).1)
                .child(e.clone())
                .into_any_element(),
            Body::Empty => self.message(
                match self.target.what {
                    DiffWhat::Changes(_) => {
                        ::djg_l10n::t!("没有未暂存的更改：这个文件和暂存区里的一样（可能已经暂存或还原了）。")
                    }
                    DiffWhat::Staged(_) => ::djg_l10n::t!("没有已暂存的更改。"),
                    DiffWhat::Commit(_) => ::djg_l10n::t!("这次提交没有文件改动（比如合并提交或空提交）。"),
                    DiffWhat::Baseline(_) => ::djg_l10n::t!("相对基线没有任何改动：这个目录和建出来时一模一样。"),
                },
                cx,
            ),
            Body::Ready => v_flex()
                .size_full()
                .when(self.truncated, |this| {
                    this.child(
                        div()
                            .px_4()
                            .py_1p5()
                            .flex_shrink_0()
                            .text_xs()
                            .bg(tone_colors(Tone::Warn, dark).0)
                            .text_color(tone_colors(Tone::Warn, dark).1)
                            .child(::djg_l10n::t!(
                                "更改太多，这里只显示了前面一部分；完整内容请在终端里用 git diff 查看。"
                            )),
                    )
                })
                .child(
                    div().flex_1().min_h_0().child(
                        Diff::new(&self.state)
                            .size_full()
                            // 单个文件的 Diff，上面的工具栏已经写了是哪个文件；提交的 Diff 要有文件名
                            .header_visible(self.files > 1 || matches!(self.target.what, DiffWhat::Commit(_)))
                            .soft_wrap(self.wrap),
                    ),
                )
                .into_any_element(),
        };
        v_flex()
            .id("diff-view")
            .size_full()
            .min_w_0()
            .bg(theme.background)
            .child(self.toolbar(cx))
            .children(self.info.as_ref().map(|info| self.commit_card(info, cx)))
            .child(div().flex_1().min_h_0().child(body))
    }
}

/// 在后台线程里：向 git 要补丁并解析。
fn load(target: &DiffTarget) -> Result<Loaded, String> {
    let dir = &target.repo;
    let (patch, info) = match &target.what {
        DiffWhat::Changes(rel) => (git::diff_changes(dir, rel)?, None),
        DiffWhat::Staged(rel) => (git::diff_staged(dir, rel)?, None),
        DiffWhat::Baseline(base) => (git::diff_since(dir, base)?, None),
        DiffWhat::Commit(hash) => {
            let (info, patch) = git::show(dir, hash)?;
            (patch, Some(info))
        }
    };
    let (patch, truncated) = clip(patch);
    let options = DiffParseOptions::new().truncated_hunks(truncated);
    let files = DiffFile::parse_with(&patch, options).map_err(|e| ::djg_l10n::t!("读不懂这份差异：{e}"; e: e))?;
    Ok(Loaded { files, truncated, info })
}

/// 补丁太大时在行边界上截断；截在某个文件开头的几行里的话，把那个只有开头的文件整个去掉，
/// 免得解析时遇到半截的文件头。
pub(crate) fn clip(patch: String) -> (String, bool) {
    if patch.len() <= PATCH_LIMIT {
        return (patch, false);
    }
    let end = patch.floor_char_boundary(PATCH_LIMIT);
    let mut text = &patch[..end];
    if let Some(ix) = text.rfind('\n') {
        text = &text[..ix + 1];
    }
    let last_file = text.rfind("\ndiff --git ").map(|i| i + 1).or_else(|| text.starts_with("diff --git ").then_some(0));
    if let Some(start) = last_file {
        let tail = &text[start..];
        if !tail.contains("\n@@ ") && !tail.contains("\nBinary files ") && !tail.contains("\nGIT binary patch") {
            text = &text[..start];
        }
    }
    (text.to_string(), true)
}

#[cfg(test)]
mod diffview_extra_tests {
    use super::{PATCH_LIMIT, clip};
    use gpui_kit::component::diff::{DiffFile, DiffParseOptions};

    fn header(name: &str) -> String {
        format!("diff --git a/{name} b/{name}\n--- a/{name}\n+++ b/{name}\n")
    }

    #[test]
    fn small_and_boundary_patches_are_not_clipped() {
        for size in [0, 1, PATCH_LIMIT] {
            let patch = "x".repeat(size);
            let (out, truncated) = clip(patch.clone());
            assert!(!truncated);
            assert_eq!(out, patch);
        }
    }

    #[test]
    fn multibyte_boundary_and_line_boundary_are_respected() {
        let mut patch = header("a.txt");
        patch.push_str("@@ -1 +1 @@\n");
        let head_len = patch.len();
        let filler = "汉".repeat((PATCH_LIMIT - head_len) / 3 + 5);
        patch.push_str(&filler);
        assert!(patch.len() > PATCH_LIMIT);
        let (out, truncated) = clip(patch);
        assert!(truncated);
        assert!(out.is_char_boundary(out.len()));
        assert!(out.ends_with('\n'));
        assert!(!out.contains('\u{FFFD}'));
        assert!(DiffFile::parse_with(&out, DiffParseOptions::new().truncated_hunks(truncated)).is_ok());
    }

    #[test]
    fn incomplete_second_file_header_is_dropped_but_first_file_survives() {
        let mut patch = header("first.txt");
        patch.push_str("@@ -1 +1 @@\n-old\n+new\n");
        let first_part = patch.clone();
        patch.push_str(&header("second.txt"));
        patch.push_str(&format!("index {}\n", "1234567".repeat(PATCH_LIMIT / 7 + 2)));
        let (out, truncated) = clip(patch);
        assert!(truncated);
        assert!(out.contains("diff --git a/first.txt b/first.txt"));
        assert!(!out.contains("second.txt"));
        assert_eq!(out.trim_end_matches('\n'), first_part.trim_end_matches('\n'));
        assert!(DiffFile::parse_with(&out, DiffParseOptions::new().truncated_hunks(true)).is_ok());
    }

    #[test]
    fn incomplete_first_file_header_is_dropped_entirely() {
        let mut patch = header("huge-name.txt");
        patch.push_str(&"index 1234567\n".repeat(PATCH_LIMIT / 13 + 2));
        assert!(patch.len() > PATCH_LIMIT);
        let (out, truncated) = clip(patch);
        assert!(truncated);
        assert!(out.is_empty(), "只有半截文件头时应当清空，实际剩下 {} 字节", out.len());
    }

    #[test]
    fn binary_and_git_binary_tails_are_kept() {
        for marker in ["Binary files a/x and b/x differ\n", "GIT binary patch\nliteral 0\n"] {
            let mut patch = header("bin.dat");
            patch.push_str(marker);
            patch.push_str(&"z".repeat(PATCH_LIMIT));
            let (out, truncated) = clip(patch);
            assert!(truncated);
            assert!(out.contains("bin.dat"), "{out:?}");
            assert!(out.contains(marker.trim()));
        }
    }
}
