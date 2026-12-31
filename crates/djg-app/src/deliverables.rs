//! 右侧栏「本次文件」页：汇总当前对话里 AI 新建或修改的文件（交付物），方便一键预览或在系统文件管理器中定位。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use djg_core::ToolDisplay;
use djg_core::transcript::{Item, ToolState};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::scroll::ScrollableElement as _;

use crate::kit::{self, hint, note, tag};
use crate::model::{Model, file_name};
use crate::prelude::*;
use crate::theme::Tone;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeliverableAction {
    Created,
    Modified,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deliverable {
    pub path: PathBuf,
    pub display_path: String,
    pub action: DeliverableAction,
    pub touches: usize,
    pub exists: bool,
    /// 文件当前大小（字节），仅在文件存在且能读到元数据时有值。
    pub size: Option<u64>,
}

/// 判定一次写入对应的「新建 / 已修改」：
/// - 普通 `write` 保持原规则（`removed == 0` 视为新建），普通/办公 `edit` 都视为已修改；
/// - `office_write` 新建时旧预览为空（`removed == 0`）；覆盖若只是纯插入 `removed` 也可能为 0，
///   因此额外看工具输出里当前语言的「已覆盖」前缀来识别纯插入覆盖；
/// - `office_convert` 总是产出目标文件，目标无删除行（`removed == 0`）时视为新生成的文件，否则为覆盖已有文件。
fn deliverable_action(name: &str, removed: u32, output: Option<&str>) -> DeliverableAction {
    match name {
        "write" | "office_write" => {
            // l10n:ignore 兼容跨语言历史会话：同时识别当前语言、简体中文（「已覆盖」）及英文摘要前缀
            let overwritten_hint = name == "office_write"
                && output.is_some_and(|o| {
                    o.starts_with(::djg_l10n::t!("已覆盖")) || o.starts_with("已覆盖") || o.starts_with("Overwrote")
                });
            if removed == 0 && !overwritten_hint { DeliverableAction::Created } else { DeliverableAction::Modified }
        }
        "office_convert" => {
            if removed == 0 {
                DeliverableAction::Created
            } else {
                DeliverableAction::Modified
            }
        }
        _ => DeliverableAction::Modified,
    }
}

/// 从会话转录中提取本次对话新建或修改的文件，最近触达的排在最前。
pub fn collect_deliverables(workspace: &Path, items: &[Item]) -> Vec<Deliverable> {
    let mut by_path: HashMap<PathBuf, (DeliverableAction, usize, usize)> = HashMap::new();
    for (order, item) in items.iter().enumerate() {
        let Item::Tool(t) = item else { continue };
        if t.state != ToolState::Done {
            continue;
        }
        let Some(ToolDisplay::Diff { path, removed, .. }) = &t.display else { continue };
        let resolved = djg_core::tool::resolve_path(workspace, path);
        let action = deliverable_action(&t.name, *removed, t.output.as_deref());
        by_path
            .entry(resolved)
            .and_modify(|(prev_action, touches, last_order)| {
                if *prev_action != DeliverableAction::Created && action == DeliverableAction::Created {
                    *prev_action = DeliverableAction::Created;
                }
                *touches += 1;
                *last_order = order;
            })
            .or_insert((action, 1, order));
    }

    let mut out: Vec<(usize, Deliverable)> = by_path
        .into_iter()
        .map(|(path, (action, touches, last_order))| {
            let display_path = path
                .strip_prefix(workspace)
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|_| kit::tilde(&path));
            let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file());
            let exists = meta.is_some();
            let size = meta.map(|m| m.len());
            (last_order, Deliverable { path, display_path, action, touches, exists, size })
        })
        .collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.0));
    out.into_iter().map(|(_, d)| d).collect()
}

pub struct DeliverablesPanel {
    model: Entity<Model>,
    packing: bool,
    _observe: Subscription,
}

impl DeliverablesPanel {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        Self { model, packing: false, _observe: observe }
    }

    fn pack_zip(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.packing {
            return;
        }
        let files: Vec<(PathBuf, String)> = self
            .model
            .read(cx)
            .current()
            .map(|view| collect_deliverables(&view.meta.workspace, &view.transcript.items))
            .unwrap_or_default()
            .into_iter()
            .filter(|item| item.exists)
            .map(|item| (item.path, item.display_path))
            .collect();
        if files.is_empty() {
            kit::info(window, cx, ::djg_l10n::t!("没有可打包的文件"));
            return;
        }

        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(::djg_l10n::t!("选择 ZIP 保存位置").into()),
        });
        self.packing = true;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let dir = match picked.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let result = match dir {
                Some(dir) => Some(
                    cx.background_executor()
                        .spawn(async move { djg_plugins::export::zip_deliverables(&files, &dir) })
                        .await,
                ),
                None => None,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.packing = false;
                cx.notify();
                if let Some(result) = result {
                    match result {
                        Ok(zip_path) => {
                            kit::ok(window, cx, ::djg_l10n::t!("已打包：{path}"; path: zip_path.display()));
                            cx.reveal_path(&zip_path);
                        }
                        Err(e) => kit::fail(window, cx, e),
                    }
                }
            });
        })
        .detach();
    }
}

impl Render for DeliverablesPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let m = self.model.read(cx);
        let header = h_flex()
            .w_full()
            .px_4()
            .py_3()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::FileCheck).size_4().text_color(theme.primary))
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("本次文件"))),
            );

        let Some(view) = m.current() else {
            return v_flex()
                .size_full()
                .child(header)
                .child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .px_6()
                        .child(Icon::new(IconName::FileCheck).size_8().text_color(theme.muted_foreground.opacity(0.5)))
                        .child(div().text_sm().font_medium().child(::djg_l10n::t!("还没有开始对话")))
                        .child(hint(
                            ::djg_l10n::t!("开始对话后，AI 创建或修改的文档、表格与网页会集中显示在这里。"),
                            cx,
                        )),
                )
                .into_any_element();
        };

        let list = collect_deliverables(&view.meta.workspace, &view.transcript.items);
        let count = list.len();
        let existing_count = list.iter().filter(|item| item.exists).count();
        let packing = self.packing;
        let panel = cx.entity();
        let header = header.child(
            h_flex()
                .gap_2()
                .items_center()
                .flex_shrink_0()
                .when(count > 0, |row| {
                    row.child(
                        div().text_xs().text_color(theme.muted_foreground).child(::djg_l10n::t!("{} 个文件", count)),
                    )
                })
                .child(
                    Button::new("pack-deliverables-zip")
                        .outline()
                        .small()
                        .icon(IconName::Download)
                        .label(::djg_l10n::t!("打包 ZIP"))
                        .flex_shrink_0()
                        .disabled(packing || existing_count == 0)
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            panel.update(cx, |this, cx| this.pack_zip(window, cx));
                        }),
                ),
        );

        if list.is_empty() {
            return v_flex()
                .size_full()
                .child(header)
                .child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .px_6()
                        .child(Icon::new(IconName::FileCheck).size_8().text_color(theme.muted_foreground.opacity(0.5)))
                        .child(div().text_sm().font_medium().child(::djg_l10n::t!("本次对话还没有生成或修改文件")))
                        .child(hint(
                            ::djg_l10n::t!("AI 在工作文件夹中创建或编辑文档、表格、网页后，会在这里集中列出。"),
                            cx,
                        )),
                )
                .into_any_element();
        }

        let model = self.model.clone();
        let rows = list.into_iter().enumerate().map(|(ix, item)| {
            let name = file_name(&item.path);
            let status_tag = match item.action {
                DeliverableAction::Created => tag(Tone::Good, ::djg_l10n::t!("新建"), cx),
                DeliverableAction::Modified => tag(Tone::Info, ::djg_l10n::t!("已修改"), cx),
            };
            let open_model = model.clone();
            let open_path = item.path.clone();
            let reveal_path = item.path.clone();
            let system_open_path = item.path.clone();
            let exists = item.exists;
            let subtitle = if exists {
                let extra = item.size.map(kit::file_size).unwrap_or_else(|| file_type_label(&item.path));
                format!("{} · {}", item.display_path, extra)
            } else {
                ::djg_l10n::t!("{}（文件已移走）", item.display_path.clone())
            };

            h_flex()
                .id(("deliverable-row", ix))
                .w_full()
                .gap_2p5()
                .px_3()
                .py_2p5()
                .items_center()
                .rounded(px(10.))
                .border_1()
                .border_color(theme.border)
                .when(exists, |row| {
                    row.cursor_pointer().hover(|style| style.bg(theme.muted.opacity(0.55))).on_click(move |_, _, cx| {
                        let path = open_path.clone();
                        open_model.update(cx, |m, cx| m.open_file(path, false, cx));
                    })
                })
                .child(
                    Icon::new(kit::file_icon(&item.path)).size_4().flex_shrink_0().text_color(theme.muted_foreground),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_0p5()
                        .child(
                            h_flex()
                                .gap_1p5()
                                .items_center()
                                .child(div().min_w_0().truncate().text_sm().font_medium().child(name))
                                .child(status_tag),
                        )
                        .child(div().min_w_0().truncate().text_xs().text_color(theme.muted_foreground).child(subtitle)),
                )
                .when(exists, |row| {
                    row.child(
                        Button::new(("deliverable-open-system", ix))
                            .ghost()
                            .xsmall()
                            .flex_shrink_0()
                            .icon(IconName::ExternalLink)
                            .label(::djg_l10n::t!("用默认应用打开"))
                            .tooltip(::djg_l10n::t!("在系统默认应用中打开"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                cx.open_with_system(&system_open_path);
                            }),
                    )
                    .child(
                        Button::new(("deliverable-reveal", ix))
                            .ghost()
                            .xsmall()
                            .flex_shrink_0()
                            .icon(IconName::FolderOpen)
                            .tooltip(kit::reveal_label())
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                cx.reveal_path(&reveal_path);
                            }),
                    )
                })
                .when(!exists, |row| row.child(note(::djg_l10n::t!("不可用"), cx)))
        });

        v_flex()
            .size_full()
            .child(header)
            .child(
                div()
                    .id("deliverables-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(v_flex().p_3().gap_2().children(rows)),
            )
            .into_any_element()
    }
}

fn file_type_label(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_uppercase())
        .unwrap_or_else(|| ::djg_l10n::t!("文件").to_string())
}

// ---------------------------------------------------------------- 跨项目交付物库（工作台汇总视图）

#[derive(Clone, Debug)]
struct LibraryFile {
    session_id: String,
    session_title: String,
    project_name: String,
    updated_at: chrono::DateTime<chrono::Utc>,
    path: PathBuf,
    display_path: String,
    action: DeliverableAction,
    exists: bool,
}

#[derive(Clone, Default)]
struct LibrarySnapshot {
    worktrees: Vec<djg_plugins::workbench::WorktreeRecord>,
    files: Vec<LibraryFile>,
    projects: HashMap<String, String>,
}

/// 从工作台顶部打开「交付物库」只读弹层：汇总独立工作目录分支与近期各会话产出的文件交付物。
pub fn open_library(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| DeliverablesLibrary::new(model, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("交付物库")))
            .w(px(780.))
            .h(px(580.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

struct DeliverablesLibrary {
    model: Entity<Model>,
    loading: bool,
    error: Option<String>,
    data: LibrarySnapshot,
}

impl DeliverablesLibrary {
    fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let mut this = Self { model, loading: true, error: None, data: LibrarySnapshot::default() };
        this.reload(cx);
        this
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        self.loading = true;
        self.error = None;
        cx.notify();

        let (harness, workbench) = {
            let core = &self.model.read(cx).core;
            (core.harness.clone(), core.workbench.clone())
        };
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let projects: HashMap<String, String> =
                        workbench.projects().unwrap_or_default().into_iter().map(|p| (p.id, p.name)).collect();
                    let worktrees = workbench.worktrees_all().unwrap_or_default();

                    // 扫描最近 30 个非子任务、未归档会话的写入/修改交付物（只读扫描，零模型调用）
                    let mut sessions = harness.list_sessions();
                    sessions.retain(|m| !m.is_child() && !m.is_archived());
                    sessions.sort_by_key(|m| std::cmp::Reverse(m.updated_at));
                    sessions.truncate(30);

                    let mut files: Vec<LibraryFile> = Vec::new();
                    for meta in sessions {
                        let mut events = Vec::new();
                        // 只保留工具调用与含 Diff 的结果事件，避免深拷贝长对话文本、推理与海量普通命令输出。
                        let ok = harness.read_session(&meta.id, |ev| match &ev.kind {
                            djg_core::EventKind::ToolCall { .. }
                            | djg_core::EventKind::ToolResult {
                                display: Some(djg_core::ToolDisplay::Diff { .. }),
                                ..
                            } => events.push(ev.clone()),
                            _ => {}
                        });
                        if ok.is_err() || events.is_empty() {
                            continue;
                        }
                        let transcript = djg_core::transcript::Transcript::from_events(&events);
                        let project_name = file_name(&meta.workspace);
                        for item in collect_deliverables(&meta.workspace, &transcript.items).into_iter().take(12) {
                            files.push(LibraryFile {
                                session_id: meta.id.clone(),
                                session_title: meta.title.clone(),
                                project_name: project_name.clone(),
                                updated_at: meta.updated_at,
                                path: item.path,
                                display_path: item.display_path,
                                action: item.action,
                                exists: item.exists,
                            });
                        }
                        if files.len() >= 80 {
                            break;
                        }
                    }
                    Ok::<_, String>(LibrarySnapshot { worktrees, files, projects })
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.loading = false;
                match loaded {
                    Ok(snap) => this.data = snap,
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for DeliverablesLibrary {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let model = self.model.clone();
        let active_worktrees: Vec<_> = self
            .data
            .worktrees
            .iter()
            .filter(|w| !matches!(w.state, djg_plugins::workbench::WorktreeState::Removed))
            .cloned()
            .collect();

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .items_center()
                    .justify_between()
                    .child(note(
                        ::djg_l10n::t!("只读汇总跨项目的独立分支与近期会话产出的文件，方便集中查看与跳转。"),
                        cx,
                    ))
                    .child(
                        Button::new("lib-refresh")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("刷新"))
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    ),
            )
            .child(
                div().id("deliverables-library-body").flex_1().min_h_0().overflow_y_scrollbar().p_4().child(
                    v_flex()
                        .gap_4()
                        .when(self.loading, |col| col.child(hint(::djg_l10n::t!("正在汇总交付物…"), cx)))
                        .when_some(self.error.clone(), |col, err| {
                            col.child(div().text_xs().text_color(theme.danger).child(err))
                        })
                        .when(!self.loading, |col| {
                            col.child(
                                div()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.muted_foreground)
                                    .child(::djg_l10n::t!("独立工作目录分支（{n}）"; n: active_worktrees.len())),
                            )
                            .when(active_worktrees.is_empty(), |c| {
                                c.child(hint(::djg_l10n::t!("当前没有活跃或已合入的独立工作目录分支。"), cx))
                            })
                            .children(active_worktrees.into_iter().enumerate().map(|(ix, wt)| {
                                let proj = self
                                    .data
                                    .projects
                                    .get(&wt.project_id)
                                    .cloned()
                                    .unwrap_or_else(|| file_name(&wt.repo_root));
                                let (state_tone, state_label) = match wt.state {
                                    djg_plugins::workbench::WorktreeState::Active => {
                                        (Tone::Info, ::djg_l10n::t!("进行中"))
                                    }
                                    djg_plugins::workbench::WorktreeState::Merged => {
                                        (Tone::Good, ::djg_l10n::t!("已合入"))
                                    }
                                    djg_plugins::workbench::WorktreeState::Removed => {
                                        (Tone::Quiet, ::djg_l10n::t!("已清理"))
                                    }
                                };
                                let open_dir = wt.path.clone();
                                let sid = wt.session_id.clone();
                                let model = model.clone();
                                h_flex()
                                    .id(("lib-wt", ix))
                                    .p_2()
                                    .rounded(px(8.))
                                    .border_1()
                                    .border_color(theme.border)
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        v_flex()
                                            .flex_1()
                                            .min_w_0()
                                            .gap_1()
                                            .child(
                                                h_flex()
                                                    .gap_2()
                                                    .items_center()
                                                    .child(
                                                        div()
                                                            .text_sm()
                                                            .font_medium()
                                                            .truncate()
                                                            .child(wt.branch.clone()),
                                                    )
                                                    .child(tag(state_tone, state_label, cx))
                                                    .child(note(proj, cx)),
                                            )
                                            .child(note(kit::tilde(&wt.path), cx)),
                                    )
                                    .when_some(sid, |row, session_id| {
                                        let m = model.clone();
                                        row.child(
                                            Button::new(("lib-wt-open", ix))
                                                .xsmall()
                                                .outline()
                                                .label(::djg_l10n::t!("打开会话"))
                                                .on_click(move |_, window, cx| {
                                                    window.close_dialog(cx);
                                                    m.update(cx, |m, cx| {
                                                        m.select(Some(session_id.clone()), cx);
                                                        if m.task_center_open {
                                                            m.toggle_task_center(cx);
                                                        }
                                                    });
                                                }),
                                        )
                                    })
                                    .child(
                                        Button::new(("lib-wt-dir", ix))
                                            .xsmall()
                                            .ghost()
                                            .label(::djg_l10n::t!("打开目录"))
                                            .on_click(move |_, _, cx| cx.open_with_system(&open_dir)),
                                    )
                            }))
                            .child(
                                div()
                                    .pt_2()
                                    .text_xs()
                                    .font_semibold()
                                    .text_color(theme.muted_foreground)
                                    .child(::djg_l10n::t!("近期产出文件（{n}）"; n: self.data.files.len())),
                            )
                            .when(self.data.files.is_empty(), |c| {
                                c.child(hint(::djg_l10n::t!("近期会话还没有记录到新建或修改的文件交付物。"), cx))
                            })
                            .children(self.data.files.iter().enumerate().map(
                                |(ix, item)| {
                                    let badge_tone = match item.action {
                                        DeliverableAction::Created => Tone::Good,
                                        DeliverableAction::Modified => Tone::Info,
                                    };
                                    let badge_label = match item.action {
                                        DeliverableAction::Created => ::djg_l10n::t!("新建"),
                                        DeliverableAction::Modified => ::djg_l10n::t!("修改"),
                                    };
                                    let time_text =
                                        item.updated_at.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string();
                                    let sid = item.session_id.clone();
                                    let open_path = item.path.clone();
                                    let exists = item.exists;
                                    let m = model.clone();
                                    h_flex()
                                        .id(("lib-file", ix))
                                        .p_2()
                                        .rounded(px(8.))
                                        .border_1()
                                        .border_color(theme.border)
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            v_flex()
                                                .flex_1()
                                                .min_w_0()
                                                .gap_1()
                                                .child(
                                                    h_flex()
                                                        .gap_2()
                                                        .items_center()
                                                        .child(
                                                            div()
                                                                .text_sm()
                                                                .font_medium()
                                                                .truncate()
                                                                .child(item.display_path.clone()),
                                                        )
                                                        .child(tag(badge_tone, badge_label, cx))
                                                        .when(!exists, |r| {
                                                            r.child(tag(Tone::Quiet, ::djg_l10n::t!("已移走"), cx))
                                                        }),
                                                )
                                                .child(note(
                                                    format!(
                                                        "{} · {} · {}",
                                                        item.project_name, item.session_title, time_text
                                                    ),
                                                    cx,
                                                )),
                                        )
                                        .child(
                                            Button::new(("lib-file-session", ix))
                                                .xsmall()
                                                .outline()
                                                .label(::djg_l10n::t!("打开会话"))
                                                .on_click(move |_, window, cx| {
                                                    window.close_dialog(cx);
                                                    m.update(cx, |m, cx| {
                                                        m.select(Some(sid.clone()), cx);
                                                        if m.task_center_open {
                                                            m.toggle_task_center(cx);
                                                        }
                                                    });
                                                }),
                                        )
                                        .when(exists, |row| {
                                            row.child(
                                                Button::new(("lib-file-open", ix))
                                                    .xsmall()
                                                    .ghost()
                                                    .label(::djg_l10n::t!("打开文件"))
                                                    .on_click(move |_, _, cx| cx.open_with_system(&open_path)),
                                            )
                                        })
                                },
                            ))
                        }),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use djg_core::transcript::Transcript;
    use djg_core::{EventKind, SessionEvent, ToolDisplay, ToolKind};

    use super::{DeliverableAction, collect_deliverables, deliverable_action};

    #[test]
    fn collects_and_deduplicates_created_and_modified_files() {
        let dir = std::env::temp_dir().join(format!("djg-deliverables-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let report = dir.join("report.md");
        std::fs::write(&report, "# hi").unwrap();

        let mut seq = 1u64;
        let mut events = Vec::new();
        let mut push = |id: &str, name: &str, path: &str, added: u32, removed: u32, is_error: bool| {
            events.push(SessionEvent {
                seq,
                ts: chrono::Utc::now(),
                run_id: None,
                kind: EventKind::ToolCall {
                    call_id: id.into(),
                    name: name.into(),
                    arguments: serde_json::Value::Null,
                    tool_kind: ToolKind::Edit,
                    summary: path.into(),
                },
            });
            seq += 1;
            events.push(SessionEvent {
                seq,
                ts: chrono::Utc::now(),
                run_id: None,
                kind: EventKind::ToolResult {
                    call_id: id.into(),
                    name: name.into(),
                    content: String::new(),
                    is_error,
                    status: None,
                    display: Some(ToolDisplay::Diff {
                        path: path.into(),
                        diff: String::new(),
                        added,
                        removed,
                        checkpoint: None,
                        unprotected: None,
                    }),
                    duration_ms: 10,
                    images: Vec::new(),
                },
            });
            seq += 1;
        };

        push("c1", "write", "report.md", 10, 0, false);
        push("c2", "edit", "report.md", 2, 1, false);
        push("c3", "write", "failed.md", 5, 0, true);
        push("c4", "edit", "notes.txt", 3, 2, false);

        let transcript = Transcript::from_events(&events);
        let list = collect_deliverables(&dir, &transcript.items);
        assert_eq!(list.len(), 2);
        // 最近触达的 notes.txt 在前，report.md 在后且保留 Created 标记
        assert_eq!(list[0].display_path, "notes.txt");
        assert_eq!(list[0].action, DeliverableAction::Modified);
        assert!(!list[0].exists);
        assert_eq!(list[1].display_path, "report.md");
        assert_eq!(list[1].action, DeliverableAction::Created);
        assert_eq!(list[1].touches, 2);
        assert!(list[1].exists);
        assert_eq!(list[1].size, Some(4));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn office_deliverable_action_rules() {
        use DeliverableAction::{Created, Modified};
        // 普通 write 保持原规则：不看 output，只看 removed
        assert_eq!(deliverable_action("write", 0, None), Created);
        assert_eq!(deliverable_action("write", 1, Some("已覆盖 x")), Modified);
        assert_eq!(deliverable_action("edit", 0, None), Modified);
        // office_write 新建：removed == 0 且无覆盖提示
        assert_eq!(deliverable_action("office_write", 0, None), Created);
        assert_eq!(deliverable_action("office_write", 0, Some("已创建 report.docx（100 字节）")), Created);
        // office_write 覆盖：removed > 0，或纯插入 removed == 0 但摘要为已覆盖
        assert_eq!(deliverable_action("office_write", 3, None), Modified);
        assert_eq!(deliverable_action("office_write", 0, Some("已覆盖 report.docx（200 字节）")), Modified);
        // office_edit 总是修改已有文档
        assert_eq!(deliverable_action("office_edit", 0, None), Modified);
        assert_eq!(deliverable_action("office_edit", 2, None), Modified);
        // office_convert 生成目标文件：无删除行视为新建，覆盖旧目标（有删除行）视为已修改
        assert_eq!(deliverable_action("office_convert", 0, None), Created);
        assert_eq!(deliverable_action("office_convert", 0, Some("已生成转换文件 a.docx")), Created);
        assert_eq!(deliverable_action("office_convert", 4, None), Modified);
    }

    #[test]
    fn collects_office_tools_into_deliverables() {
        let dir = std::env::temp_dir().join(format!("djg-deliverables-office-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("out.docx"), b"docx-bytes").unwrap();

        let mut seq = 1u64;
        let mut events = Vec::new();
        let mut push = |id: &str, name: &str, path: &str, added: u32, removed: u32, output: &str| {
            events.push(SessionEvent {
                seq,
                ts: chrono::Utc::now(),
                run_id: None,
                kind: EventKind::ToolCall {
                    call_id: id.into(),
                    name: name.into(),
                    arguments: serde_json::Value::Null,
                    tool_kind: ToolKind::Edit,
                    summary: path.into(),
                },
            });
            seq += 1;
            events.push(SessionEvent {
                seq,
                ts: chrono::Utc::now(),
                run_id: None,
                kind: EventKind::ToolResult {
                    call_id: id.into(),
                    name: name.into(),
                    content: output.into(),
                    is_error: false,
                    status: None,
                    display: Some(ToolDisplay::Diff {
                        path: path.into(),
                        diff: String::new(),
                        added,
                        removed,
                        checkpoint: None,
                        unprotected: None,
                    }),
                    duration_ms: 10,
                    images: Vec::new(),
                },
            });
            seq += 1;
        };

        push("o1", "office_write", "out.docx", 5, 0, "已创建 out.docx");
        push("o2", "office_write", "overwrite.docx", 5, 0, "已覆盖 overwrite.docx");
        push("o3", "office_edit", "out.docx", 1, 1, "已完成 1 处替换");
        push("o4", "office_convert", "converted.pptx", 8, 0, "已生成转换文件");

        let transcript = Transcript::from_events(&events);
        let list = collect_deliverables(&dir, &transcript.items);
        assert_eq!(list.len(), 3);
        let find = |name: &str| list.iter().find(|d| d.display_path == name).unwrap();
        assert_eq!(find("converted.pptx").action, DeliverableAction::Created);
        // out.docx 先由 office_write 新建，再经 office_edit 修改后保留「新建」标记并累计触达次数
        assert_eq!(find("out.docx").action, DeliverableAction::Created);
        assert_eq!(find("out.docx").touches, 2);
        assert!(find("out.docx").exists);
        assert_eq!(find("out.docx").size, Some(10));
        assert_eq!(find("overwrite.docx").action, DeliverableAction::Modified);

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod deliverables_extra_tests {
    use std::path::{Path, PathBuf};

    use djg_core::transcript::Transcript;
    use djg_core::{EventKind, SessionEvent, ToolDisplay, ToolKind};

    use super::{DeliverableAction, collect_deliverables, deliverable_action, file_type_label};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("djg-deliver-extra-{}", djg_core::new_id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn push_write(events: &mut Vec<SessionEvent>, id: &str, name: &str, path: &str, removed: u32, is_error: bool) {
        let seq = events.len() as u64 + 1;
        events.push(SessionEvent {
            seq,
            ts: chrono::Utc::now(),
            run_id: None,
            kind: EventKind::ToolCall {
                call_id: id.into(),
                name: name.into(),
                arguments: serde_json::Value::Null,
                tool_kind: ToolKind::Edit,
                summary: path.into(),
            },
        });
        events.push(SessionEvent {
            seq: seq + 1,
            ts: chrono::Utc::now(),
            run_id: None,
            kind: EventKind::ToolResult {
                call_id: id.into(),
                name: name.into(),
                content: String::new(),
                is_error,
                status: None,
                display: Some(ToolDisplay::Diff {
                    path: path.into(),
                    diff: String::new(),
                    added: 1,
                    removed,
                    checkpoint: None,
                    unprotected: None,
                }),
                duration_ms: 1,
                images: Vec::new(),
            },
        });
    }

    #[test]
    fn file_type_labels_uppercase_extensions_and_fallback_for_missing_ones() {
        assert_eq!(file_type_label(Path::new("report.md")), "MD");
        assert_eq!(file_type_label(Path::new("archive.tar.gz")), "GZ");
        for name in [".gitignore", "no_extension", "trailing.dot."] {
            let label = file_type_label(Path::new(name));
            assert!(label == "文件" || label == "File", "name={name} label={label}");
        }
    }

    #[test]
    fn deliverable_action_recognizes_english_overwrite_prefix_and_other_tools() {
        assert_eq!(deliverable_action("office_write", 0, Some("Overwrote report.docx")), DeliverableAction::Modified);
        assert_eq!(deliverable_action("office_write", 0, Some("Overwritten copy")), DeliverableAction::Created);
        assert_eq!(deliverable_action("unknown_tool", 0, None), DeliverableAction::Modified);
    }

    #[test]
    fn collect_deliverables_handles_outside_paths_directories_and_lexical_aliases() {
        let tmp = TempDir::new();
        let ws = tmp.0.join("ws");
        std::fs::create_dir_all(ws.join("adir")).unwrap();
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        let outside = tmp.0.join("outside.txt");
        std::fs::write(&outside, b"12345").unwrap();

        let mut events = Vec::new();
        push_write(&mut events, "c1", "write", outside.to_str().unwrap(), 0, false);
        push_write(&mut events, "c2", "write", "adir", 0, false);
        push_write(&mut events, "c3", "edit", "sub/../norm.txt", 2, false);
        push_write(&mut events, "c4", "write", "failed.txt", 0, true);
        push_write(&mut events, "c5", "edit", "./norm.txt", 1, false);

        let transcript = Transcript::from_events(&events);
        let list = collect_deliverables(&ws, &transcript.items);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].path, ws.join("norm.txt"));
        assert_eq!(list[0].display_path, "norm.txt");
        assert_eq!(list[0].touches, 2);
        assert!(!list[0].exists);

        let dir_item = list.iter().find(|d| d.path == ws.join("adir")).unwrap();
        assert!(!dir_item.exists);
        assert_eq!(dir_item.size, None);

        let out_item = list.iter().find(|d| d.path == outside).unwrap();
        assert_eq!(out_item.display_path, outside.display().to_string());
        assert_eq!(out_item.size, Some(5));
        assert!(out_item.exists);
    }
}
