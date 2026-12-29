//! 项目记忆：用户确认过的事实、约定和决定，随这个项目的每次请求带给模型。
//!
//! 记忆存在本机的工作台状态库里（不写项目仓库）。模型只能提出草稿，列在「待你确认的建议」里，
//! 采纳了才成为记忆；记忆可以修改（旧版本留在历史里）、停用和删除。列表上标出的「会带上 / 超出上限」
//! 和实际发给模型的是同一个函数的结果（`memory_states`）。删除只管之后的新请求，
//! 已经发给模型服务商的对话内容不会因此撤回，这里也这样写明。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Local, TimeZone, Utc};
use djg_core::{
    Harness, MAX_MEMORIES, MAX_MEMORY_CHARS, MEMORY_TOKEN_BUDGET, Memory, MemoryDraft, MemoryKind, MemoryRevision,
    MemoryState, memory_states,
};
use djg_plugins::permission::recipient_of;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;

use crate::kit::{self, Pick, Segmented, card, dropdown, hint, note, section, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::{Tone, tone_solid};

pub fn open(model: Entity<Model>, workspace: PathBuf, window: &mut Window, cx: &mut App) {
    open_for_session(model, workspace, None, window, cx);
}

pub fn open_for_session(
    model: Entity<Model>,
    workspace: PathBuf,
    session: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| {
        cx.spawn(async |view, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(10)).await;
                if view.update(cx, |view: &mut MemoryManager, cx| view.reload(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        let mut view = MemoryManager::new(model, workspace, window, cx);
        view.session = session;
        view
    });
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("项目记忆")))
            .w(px(700.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

/// 一句话：这个项目的记忆也会随请求发出。没有要发的记忆时是 `None`。
/// 切换模型服务商、选项目专用的模型、设定时任务之前给用户看。
pub fn summary(harness: &Harness, workspace: &Path) -> Option<String> {
    match harness.memory_preview(workspace) {
        Ok(Some(preview)) if !preview.sent.is_empty() => Some(::djg_l10n::t!(
            "这个项目的 {n} 条项目记忆（约 {tokens} token）也会随请求一起发出。";
            n: preview.sent.len(),
            tokens: kit::tokens(preview.tokens)
        )),
        Ok(_) => None,
        Err(e) => Some(::djg_l10n::t!("这个项目的记忆现在读不出来（{e}）；读出来之后，它们也会随请求一起发出。"; e: e)),
    }
}

/// 切换模型服务商之前：把将要一起发给新服务商的记忆列出来。没有记忆时是 `None`。
pub fn handover(harness: &Harness, workspace: &Path) -> Option<String> {
    let head = summary(harness, workspace);
    let Ok(Some(preview)) = harness.memory_preview(workspace) else { return head };
    const SHOWN: usize = 6;
    let mut lines: Vec<_> = head.into_iter().collect();
    if harness.has_workspace_notes(workspace) {
        lines.push("· workspace.md".to_string());
    }
    if lines.is_empty() {
        return None;
    }
    lines.extend(preview.sent.iter().take(SHOWN).map(|memory| format!("· {}", memory.label())));
    if preview.sent.len() > SHOWN {
        lines.push(::djg_l10n::t!("…… 还有 {n} 条"; n: preview.sent.len() - SHOWN));
    }
    Some(lines.join("\n"))
}

/// 从目标模型实际使用的提示段列出会发送的记忆。
pub(crate) fn handover_for(
    harness: &Harness,
    meta: &djg_core::SessionMeta,
    target: &djg_core::ModelRef,
) -> Option<String> {
    let prompt = harness.prompt_breakdown(meta, target);
    let parts: Vec<_> = prompt
        .section("workspace")
        .into_iter()
        .flat_map(|section| section.parts.iter().filter(|part| part.label == "workspace.md"))
        .chain(prompt.section("memory").into_iter().flat_map(|section| &section.parts))
        .filter(|part| !part.text.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let mut lines = vec![::djg_l10n::t!("此模型会接收以下记忆。").to_string()];
    lines.extend(parts.iter().take(6).map(|part| format!("· {}", part.label)));
    if parts.len() > 6 {
        lines.push(::djg_l10n::t!("…… 还有 {n} 条"; n: parts.len() - 6));
    }
    Some(lines.join("\n"))
}

/// 记忆的有效期。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expiry {
    /// 只在修改已有的记忆时有：到期时间不动。
    Keep,
    Never,
    Week,
    Month,
    Quarter,
}

impl Expiry {
    const NEW: [Expiry; 4] = [Expiry::Never, Expiry::Week, Expiry::Month, Expiry::Quarter];
    const EDIT: [Expiry; 5] = [Expiry::Keep, Expiry::Never, Expiry::Week, Expiry::Month, Expiry::Quarter];

    fn label(self) -> &'static str {
        match self {
            Expiry::Keep => ::djg_l10n::t!("保持不变"),
            Expiry::Never => ::djg_l10n::t!("一直有效"),
            Expiry::Week => ::djg_l10n::t!("7 天"),
            Expiry::Month => ::djg_l10n::t!("30 天"),
            Expiry::Quarter => ::djg_l10n::t!("90 天"),
        }
    }

    /// 从 `now`（毫秒）起算的到期时间；`Keep` 沿用 `current`。
    fn at(self, now: i64, current: Option<i64>) -> Option<i64> {
        let days = match self {
            Expiry::Keep => return current,
            Expiry::Never => return None,
            Expiry::Week => 7,
            Expiry::Month => 30,
            Expiry::Quarter => 90,
        };
        Some(now + days * 86_400_000)
    }
}

/// 表单现在在做什么。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Editing {
    /// 新写一条。
    New,
    /// 修改这条记忆（原地展开表单）。
    Memory(String),
    /// 修改后采纳这条建议。
    Draft(String),
}

struct Row {
    memory: Memory,
    state: MemoryState,
}

/// 从状态库读出来、界面上要画的东西。
struct View {
    rows: Vec<Row>,
    drafts: Vec<MemoryDraft>,
}

impl View {
    fn sent(&self) -> impl Iterator<Item = &Memory> {
        self.rows.iter().filter(|row| row.state == MemoryState::Sent).map(|row| &row.memory)
    }
}

fn time_text(ms: i64, format: &str) -> String {
    Local.timestamp_millis_opt(ms).single().map_or_else(String::new, |time| time.format(format).to_string())
}

pub(crate) struct MemoryManager {
    model: Entity<Model>,
    workspace: PathBuf,
    session: Option<String>,
    /// 项目在状态库里的身份；读不出来时是原因。
    project: Result<String, String>,
    /// 读不出来（或这个文件夹没有项目记忆）时是原因。
    view: Result<View, String>,
    editing: Editing,
    kind: MemoryKind,
    expiry: Expiry,
    text: Entity<TextareaState>,
    error: Option<String>,
    /// 展开了修改历史的记忆。
    history: HashMap<String, Vec<MemoryRevision>>,
}

impl MemoryManager {
    fn new(model: Entity<Model>, workspace: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let text = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(3)
                .placeholder(::djg_l10n::t!("用一两句话写下来，例如：提交前先跑 cargo test。"))
        });
        // 输入时刷新字数
        cx.subscribe_in(&text, window, |_, _, event: &InputEvent, _, cx| {
            if let InputEvent::Change = event {
                cx.notify();
            }
        })
        .detach();
        let mut this = Self {
            model,
            workspace,
            session: None,
            project: Err(String::new()),
            view: Err(String::new()),
            editing: Editing::New,
            kind: MemoryKind::Convention,
            expiry: Expiry::Never,
            text,
            error: None,
            history: HashMap::new(),
        };
        this.reload(cx);
        this
    }

    fn workbench(&self, cx: &App) -> Arc<djg_plugins::workbench::Workbench> {
        self.model.read(cx).core.workbench.clone()
    }

    /// 从状态库重新读一遍。任何改动之后都走这里。
    fn reload(&mut self, cx: &mut Context<Self>) {
        let (harness, workbench) = {
            let m = self.model.read(cx);
            (m.core.harness.clone(), m.core.workbench.clone())
        };
        let applies = harness.project_memory().is_some_and(|source| source.applies(&self.workspace));
        self.project = if applies {
            workbench.project_for(&self.workspace)
        } else {
            Err(::djg_l10n::t!("全局任务不属于任何项目，没有项目记忆。").into())
        };
        self.view = match &self.project {
            Ok(project) => (|| {
                let memories = workbench.memories(project)?;
                let states = memory_states(&memories, Utc::now().timestamp_millis());
                let rows = memories.into_iter().zip(states).map(|(memory, state)| Row { memory, state }).collect();
                Ok(View { rows, drafts: workbench.memory_drafts(project)? })
            })(),
            Err(e) => Err(e.clone()),
        };
        // 展开着的历史跟着最新的库走；记忆没了就收起
        let open: Vec<String> = self.history.keys().cloned().collect();
        self.history.clear();
        if let (Ok(project), Ok(view)) = (&self.project, &self.view) {
            for id in open.into_iter().filter(|id| view.rows.iter().any(|row| &row.memory.id == id)) {
                if let Ok(revisions) = workbench.memory_history(project, &id) {
                    self.history.insert(id, revisions);
                }
            }
        }
        // 正在改的那一条不在了：回到新写一条
        let gone = match (&self.editing, &self.view) {
            (Editing::Memory(id), Ok(view)) => !view.rows.iter().any(|row| &row.memory.id == id),
            (Editing::Draft(id), Ok(view)) => !view.drafts.iter().any(|draft| &draft.id == id),
            (Editing::New, _) => false,
            (_, Err(_)) => true,
        };
        if gone {
            self.editing = Editing::New;
            self.expiry = Expiry::Never;
        }
        cx.notify();
    }

    // ---- 动作 ----

    fn clear_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = Editing::New;
        self.expiry = Expiry::Never;
        self.error = None;
        self.text.update(cx, |text, cx| text.set_value("", window, cx));
    }

    /// 表单里写的存起来：新增、修改记忆或采纳草稿，走同一道文字检查（在 `clean_memory_text`）。
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let result = (|| -> Result<(), String> {
            let project = self.project.clone()?;
            let text = self.text.read(cx).value().to_string();
            let workbench = self.workbench(cx);
            let now = Utc::now().timestamp_millis();
            match &self.editing {
                Editing::New => {
                    workbench.add_memory(&project, self.kind, &text, self.expiry.at(now, None))?;
                }
                Editing::Memory(id) => {
                    let current = self
                        .view
                        .as_ref()
                        .ok()
                        .and_then(|view| view.rows.iter().find(|row| &row.memory.id == id))
                        .and_then(|row| row.memory.expires_at);
                    workbench.update_memory(&project, id, self.kind, &text, self.expiry.at(now, current))?;
                }
                Editing::Draft(id) => {
                    workbench.accept_memory_draft(&project, id, self.kind, &text, self.expiry.at(now, None))?;
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.clear_form(window, cx);
                self.reload(cx);
            }
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
        }
    }

    fn edit_memory(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.view.as_ref().ok().and_then(|view| view.rows.iter().find(|row| row.memory.id == id))
        else {
            return;
        };
        let (kind, text, has_expiry) = (row.memory.kind, row.memory.text.clone(), row.memory.expires_at.is_some());
        self.editing = Editing::Memory(id.to_string());
        self.kind = kind;
        self.expiry = if has_expiry { Expiry::Keep } else { Expiry::Never };
        self.error = None;
        self.text.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn edit_draft(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.view.as_ref().ok().and_then(|view| view.drafts.iter().find(|draft| draft.id == id))
        else {
            return;
        };
        let (kind, text) = (draft.kind, draft.text.clone());
        self.editing = Editing::Draft(id.to_string());
        self.kind = kind;
        self.expiry = Expiry::Never;
        self.error = None;
        self.text.update(cx, |input, cx| {
            input.set_value(text, window, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_form(window, cx);
        cx.notify();
    }

    /// 原样采纳一条建议（类型和文字都不改）。
    fn accept_draft(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let result = (|| -> Result<(), String> {
            let project = self.project.clone()?;
            let draft = self
                .view
                .as_ref()
                .map_err(Clone::clone)?
                .drafts
                .iter()
                .find(|draft| draft.id == id)
                .ok_or_else(|| ::djg_l10n::t!("这条建议已经不在了。").to_string())?;
            self.workbench(cx).accept_memory_draft(&project, id, draft.kind, &draft.text, None).map(|_| ())
        })();
        self.finish(result, window, cx);
    }

    fn discard_draft(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.project.clone().and_then(|project| self.workbench(cx).discard_memory_draft(&project, id));
        self.finish(result.map(|_| ()), window, cx);
    }

    fn set_enabled(&mut self, id: &str, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        let result =
            self.project.clone().and_then(|project| self.workbench(cx).set_memory_enabled(&project, id, enabled));
        self.finish(result.map(|_| ()), window, cx);
    }

    /// 删除前先问一句，并说明只管之后的新请求。
    fn confirm_delete(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("删除这条记忆？"),
            ::djg_l10n::t!(
                "删除后，新的请求不再带上它，它的修改历史也会一起删除。已经发给模型服务商的对话内容不会因此撤回。"
            ),
            ::djg_l10n::t!("删除"),
            true,
            move |window, cx| view.update(cx, |this, cx| this.delete(&id, window, cx)),
        );
    }

    fn delete(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.project.clone().and_then(|project| self.workbench(cx).delete_memory(&project, id));
        self.finish(result.map(|_| ()), window, cx);
    }

    fn toggle_history(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.history.remove(id).is_some() {
            cx.notify();
            return;
        }
        let result = self.project.clone().and_then(|project| self.workbench(cx).memory_history(&project, id));
        match result {
            Ok(revisions) => {
                self.history.insert(id.to_string(), revisions);
                cx.notify();
            }
            Err(e) => kit::warn(window, cx, e),
        }
    }

    fn finish(&mut self, result: Result<(), String>, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = result {
            kit::warn(window, cx, e);
        }
        self.reload(cx);
    }

    fn set_kind(&mut self, kind: MemoryKind, cx: &mut Context<Self>) {
        self.kind = kind;
        cx.notify();
    }

    fn set_expiry(&mut self, expiry: Expiry, cx: &mut Context<Self>) {
        self.expiry = expiry;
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
        let theme = cx.theme();
        let color = tone_solid(tone, theme.is_dark());
        h_flex()
            .gap_2()
            .items_start()
            .p_3()
            .rounded(px(8.))
            .bg(color.opacity(0.12))
            .child(Icon::new(IconName::TriangleAlert).size_4().flex_shrink_0().text_color(color))
            .child(div().min_w_0().flex_1().text_sm().child(text.into()))
    }

    fn recipient_line(&self, cx: &App) -> Option<AnyElement> {
        let harness = &self.model.read(cx).core.harness;
        let session = self.session.as_deref().and_then(|id| harness.session(id).ok());
        let model = match &session {
            Some(session) => harness.resolve_model(&session.meta())?,
            None => harness.starting_model(&self.workspace).ok()?.model?,
        };
        let provider = harness.provider(&model.provider)?;
        let summary = recipient_of(&provider);
        let (tone, kind) =
            if summary.local { (Tone::Good, ::djg_l10n::t!("本机")) } else { (Tone::Warn, ::djg_l10n::t!("云端")) };
        let text = if session.is_some() {
            ::djg_l10n::t!("当前对话接收方为 {name}（{host}）。"; name: summary.label, host: summary.host)
        } else {
            ::djg_l10n::t!("项目新对话默认使用 {name}（{host}）。手动选模型和定时任务可使用其他接收方。"; name: summary.label, host: summary.host)
        };
        Some(h_flex().gap_2().items_center().child(tag(tone, kind, cx)).child(note(text, cx)).into_any_element())
    }

    fn policy_card(&self, cx: &mut Context<Self>) -> Option<Div> {
        use djg_core::memory::MemoryMode;
        let id = self.project.as_ref().ok()?.clone();
        let cfg = self.model.read(cx).core.config.get();
        let settings = cfg.memory.projects.get(&id).cloned().unwrap_or_default();
        let options = [
            None,
            Some(MemoryMode::Off),
            Some(MemoryMode::ReadOnly),
            Some(MemoryMode::Suggest),
            Some(MemoryMode::Explicit),
            Some(MemoryMode::AutoSaveExplicit),
        ];
        let model = self.model.clone();
        let entries = options
            .into_iter()
            .map(|value| {
                let id = id.clone();
                let model = model.clone();
                let select: Pick = std::rc::Rc::new(move |window, cx| {
                    crate::settings::update_config(&model, window, cx, |c| {
                        c.memory.projects.entry(id.clone()).or_default().mode = value;
                    })
                });
                (
                    value.map_or(::djg_l10n::t!("继承默认设置"), MemoryMode::label).to_owned(),
                    value == settings.mode,
                    select,
                )
            })
            .collect();
        let target = self.model.clone();
        let local_id = id.clone();
        let global_model = self.model.clone();
        let global_id = id.clone();
        let project_strategy = cfg.project_compaction.get(&id).and_then(|c| c.strategy);
        let strategies = std::iter::once(None)
            .chain(djg_core::CompactionStrategy::ALL.into_iter().map(Some))
            .map(|strategy| {
                let model = self.model.clone();
                let id = id.clone();
                let choose: Pick = std::rc::Rc::new(move |window, cx| {
                    crate::settings::update_config(&model, window, cx, |c| {
                        c.project_compaction.entry(id.clone()).or_default().strategy = strategy;
                    })
                });
                (
                    strategy.map_or(::djg_l10n::t!("继承默认设置"), |strategy| strategy.label()).to_owned(),
                    strategy == project_strategy,
                    choose,
                )
            })
            .collect();
        Some(
            card(cx)
                .child(section(
                    ::djg_l10n::t!("项目记忆设置"),
                    ::djg_l10n::t!("会话可以用 /memory 进一步限制。"),
                    dropdown(
                        "project-memory-mode",
                        settings.mode.unwrap_or(cfg.memory.project_default).label(),
                        entries,
                    ),
                    cx,
                ))
                .child(section(
                    ::djg_l10n::t!("只向本机模型发送项目记忆"),
                    "",
                    Switch::new("project-memory-local").checked(settings.local_only).on_change(
                        move |on, window, cx| {
                            let on = *on;
                            crate::settings::update_config(&target, window, cx, |c| {
                                c.memory.projects.entry(local_id.clone()).or_default().local_only = on
                            });
                        },
                    ),
                    cx,
                ))
                .child(section(
                    ::djg_l10n::t!("此项目排除全局偏好"),
                    "",
                    Switch::new("project-memory-no-global").checked(settings.exclude_global).on_change(
                        move |on, window, cx| {
                            let on = *on;
                            crate::settings::update_config(&global_model, window, cx, |c| {
                                c.memory.projects.entry(global_id.clone()).or_default().exclude_global = on
                            });
                        },
                    ),
                    cx,
                ))
                .child(section(
                    ::djg_l10n::t!("上下文压缩策略"),
                    "",
                    dropdown(
                        "project-compaction",
                        project_strategy.map_or(::djg_l10n::t!("继承默认设置"), |strategy| strategy.label()),
                        strategies,
                    ),
                    cx,
                )),
        )
    }

    fn summary_card(&self, view: &View, cx: &Context<Self>) -> AnyElement {
        let h = &self.model.read(cx).core.harness;
        let mode = h.project_memory().map(|source| source.mode(&self.workspace));
        let live = self.session.as_deref().and_then(|id| h.session(id).ok());
        let resolved = live
            .as_ref()
            .and_then(|s| h.resolve_model(&s.meta()))
            .or_else(|| h.starting_model(&self.workspace).ok()?.model);
        let can_send = mode != Some(djg_core::memory::MemoryMode::Off)
            && live.as_ref().is_none_or(|s| h.project_memory_mode(&s.meta()) != djg_core::memory::MemoryMode::Off)
            && resolved.and_then(|m| h.provider(&m.provider)).is_some_and(|provider| {
                h.project_memory().is_some_and(|source| source.permits_recipient(&self.workspace, &provider))
            });
        let (sent, tokens, over) = if let Some(session) = &live {
            let meta = session.meta();
            h.resolve_model(&meta).map_or((0, 0, 0), |model| {
                let breakdown = h.prompt_breakdown(&meta, &model);
                let Some(memory) = breakdown.section("memory") else { return (0, 0, 0) };
                let mut sent = 0;
                let mut tokens = 0;
                let mut over = 0;
                for part in &memory.parts {
                    if !matches!(part.target, Some(djg_core::ContextTarget::Memory(_))) {
                        continue;
                    }
                    if !part.text.is_empty() {
                        sent += 1;
                        tokens += djg_core::compaction::estimate_text_tokens(&part.text);
                    } else if part.issue == Some(djg_core::PartIssue::OverLimit) {
                        over += 1;
                    }
                }
                (sent, tokens, over)
            })
        } else if can_send {
            (
                view.sent().count(),
                view.sent().map(Memory::tokens).sum::<u64>(),
                view.rows.iter().filter(|row| row.state == MemoryState::OverLimit).count(),
            )
        } else {
            (0, 0, 0)
        };
        let line = if sent == 0 {
            hint(::djg_l10n::t!("现在没有会带上的记忆。"), cx)
        } else {
            div().text_sm().child(::djg_l10n::t!(
                "下一次请求会带上 {n} 条记忆，约 {tokens} token（上限 {budget}）。";
                n: sent,
                tokens: kit::tokens(tokens),
                budget: kit::tokens(MEMORY_TOKEN_BUDGET)
            ))
        };
        card(cx)
            .child(section(
                ::djg_l10n::t!("项目记忆"),
                ::djg_l10n::t!(
                    "你确认过的事实、约定和决定，随这个项目的每次请求一起发给模型，免得它反复问同样的问题。"
                ),
                div(),
                cx,
            ))
            .child(line)
            .children((over > 0).then(|| {
                note(::djg_l10n::t!("有 {n} 条超出了上限，没有带上；停用或删除一些不用的就能腾出位置。"; n: over), cx)
                    .text_color(cx.theme().warning)
            }))
            .children(self.recipient_line(cx))
            .child(note(
                ::djg_l10n::t!(
                    "记忆只是背景信息，改不了任何权限：权限、沙箱和禁止规则永远优先。请不要把密钥、令牌写进记忆。"
                ),
                cx,
            ))
            .child(note(
                ::djg_l10n::t!("停用或删除之后，新的请求不再带上它；已经发给模型服务商的对话内容不会因此撤回。"),
                cx,
            ))
            .into_any_element()
    }

    fn kind_help(kind: MemoryKind) -> &'static str {
        match kind {
            MemoryKind::Fact => ::djg_l10n::t!("这个项目是什么样的：技术栈、目录结构、谁负责什么。"),
            MemoryKind::Convention => ::djg_l10n::t!("做事的规矩：怎么写、怎么命名、提交前跑什么。"),
            MemoryKind::Decision => ::djg_l10n::t!("已经定下来、不再讨论的事：为什么选这个、不选那个。"),
        }
    }

    /// 写一条 / 改一条 / 采纳一条用的表单。同一时间只出现一处：改哪条就在哪条的位置展开。
    fn form(&self, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let (title, submit) = match &self.editing {
            Editing::New => (::djg_l10n::t!("新增一条记忆"), ::djg_l10n::t!("添加")),
            Editing::Memory(_) => (::djg_l10n::t!("修改这条记忆"), ::djg_l10n::t!("保存修改")),
            Editing::Draft(_) => (::djg_l10n::t!("修改后采纳这条建议"), ::djg_l10n::t!("采纳")),
        };
        let kinds = Segmented::new(
            "memory-kind",
            MemoryKind::ALL.map(MemoryKind::label),
            MemoryKind::ALL.iter().position(|kind| *kind == self.kind).unwrap_or(0),
        )
        .on_select({
            let this = this.clone();
            move |ix, _, cx| {
                let kind = MemoryKind::ALL[*ix];
                this.update(cx, |this, cx| this.set_kind(kind, cx))
            }
        });
        let options: &[Expiry] = if matches!(self.editing, Editing::Memory(_)) { &Expiry::EDIT } else { &Expiry::NEW };
        let expiry = {
            let items: Vec<(String, bool, Pick)> = options
                .iter()
                .map(|expiry| {
                    let (this, expiry) = (this.clone(), *expiry);
                    let pick: Pick =
                        std::rc::Rc::new(move |_, cx| this.update(cx, |this, cx| this.set_expiry(expiry, cx)));
                    (expiry.label().to_string(), self.expiry == expiry, pick)
                })
                .collect();
            dropdown("memory-expiry", self.expiry.label(), items)
        };
        let chars = self.text.read(cx).value().chars().count();
        let counter = note(format!("{chars}/{MAX_MEMORY_CHARS}"), cx);
        let counter = if chars > MAX_MEMORY_CHARS { counter.text_color(cx.theme().danger) } else { counter };
        let save = {
            let this = this.clone();
            Button::new("memory-save")
                .small()
                .primary()
                .label(submit)
                .on_click(move |_, window, cx| this.update(cx, |this, cx| this.save(window, cx)))
        };
        let cancel = (self.editing != Editing::New).then(|| {
            let this = this.clone();
            Button::new("memory-cancel")
                .small()
                .ghost()
                .label(::djg_l10n::t!("取消"))
                .on_click(move |_, window, cx| this.update(cx, |this, cx| this.cancel_edit(window, cx)))
        });
        card(cx)
            .child(section(title, ::djg_l10n::t!("一两句话就够，最多 {max} 个字。"; max: MAX_MEMORY_CHARS), div(), cx))
            .child(h_flex().child(kinds))
            .child(note(Self::kind_help(self.kind), cx))
            .child(Textarea::new(&self.text))
            .children(self.error.clone().map(|e| div().text_sm().text_color(cx.theme().danger).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(counter)
                    .child(div().flex_1())
                    .child(note(::djg_l10n::t!("有效期"), cx))
                    .child(expiry)
                    .children(cancel)
                    .child(save),
            )
            .into_any_element()
    }

    fn draft_row(&self, ix: usize, draft: &MemoryDraft, cx: &Context<Self>) -> AnyElement {
        if self.editing == Editing::Draft(draft.id.clone()) {
            return self.form(cx);
        }
        let workspace_id = draft.id.clone();
        let has_workspace = self.model.read(cx).workspace_label(&self.workspace).is_some();
        let (accept_id, edit_id, discard_id) = (draft.id.clone(), draft.id.clone(), draft.id.clone());
        let origin = if draft.origin.is_some() {
            ::djg_l10n::t!("模型在对话里提出 · {time}"; time: time_text(draft.created_at, "%m-%d %H:%M"))
        } else {
            time_text(draft.created_at, "%m-%d %H:%M")
        };
        v_flex()
            .gap_1p5()
            .py_2()
            .when(ix > 0, |row| row.border_t_1().border_color(cx.theme().border))
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(tag(Tone::Info, draft.kind.label(), cx))
                    .child(div().min_w_0().flex_1().text_sm().child(draft.text.clone())),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(note(origin, cx))
                    .child(div().flex_1())
                    .child(self.small_button(
                        ("memory-draft-discard", ix),
                        ::djg_l10n::t!("丢弃"),
                        move |this, window, cx| this.discard_draft(&discard_id, window, cx),
                        cx,
                    ))
                    .flex_wrap()
                    .when(has_workspace, |row| {
                        row.child(self.small_button(
                            ("workspace-draft", ix),
                            ::djg_l10n::t!("追加到 workspace.md"),
                            move |this, window, cx| {
                                let result = this.project.clone().and_then(|project| {
                                    this.workbench(cx).accept_workspace_draft(&project, &workspace_id)
                                });
                                this.finish(result, window, cx);
                            },
                            cx,
                        ))
                    })
                    .child(self.small_button(
                        ("memory-draft-edit", ix),
                        ::djg_l10n::t!("修改后采纳"),
                        move |this, window, cx| this.edit_draft(&edit_id, window, cx),
                        cx,
                    ))
                    .child(
                        self.small_button(
                            ("memory-draft-accept", ix),
                            ::djg_l10n::t!("采纳"),
                            move |this, window, cx| this.accept_draft(&accept_id, window, cx),
                            cx,
                        )
                        .primary(),
                    ),
            )
            .into_any_element()
    }

    fn drafts_card(&self, view: &View, cx: &Context<Self>) -> Option<AnyElement> {
        if view.drafts.is_empty() {
            return None;
        }
        let rows: Vec<AnyElement> =
            view.drafts.iter().enumerate().map(|(ix, draft)| self.draft_row(ix, draft, cx)).collect();
        Some(
            card(cx)
                .child(section(
                    ::djg_l10n::t!("待你确认的建议（{n}）"; n: view.drafts.len()),
                    ::djg_l10n::t!("这是模型提出的草稿。你确认之前它不会生效，也不会发给任何人。"),
                    div(),
                    cx,
                ))
                .child(v_flex().children(rows))
                .into_any_element(),
        )
    }

    fn memory_row(&self, ix: usize, row: &Row, cx: &Context<Self>) -> AnyElement {
        let memory = &row.memory;
        if self.editing == Editing::Memory(memory.id.clone()) {
            return self.form(cx);
        }
        let muted = cx.theme().muted_foreground;
        let (tone, state) = match row.state {
            MemoryState::Sent => (Tone::Good, ::djg_l10n::t!("会带上")),
            MemoryState::Disabled => (Tone::Quiet, ::djg_l10n::t!("已停用")),
            MemoryState::Expired => (Tone::Quiet, ::djg_l10n::t!("已过期")),
            MemoryState::OverLimit => (Tone::Warn, ::djg_l10n::t!("超出上限，未发送")),
        };
        let mut facts = vec![::djg_l10n::t!(
            "第 {n} 版 · 更新于 {time}";
            n: memory.revision,
            time: time_text(memory.updated_at, "%m-%d %H:%M")
        )];
        if let Some(at) = memory.expires_at.filter(|_| row.state != MemoryState::Expired) {
            facts.push(::djg_l10n::t!("到期 {time}"; time: time_text(at, "%m-%d %H:%M")));
        }
        if memory.origin.is_some() {
            facts.push(::djg_l10n::t!("模型提出，你确认过").to_string());
        }
        let id = memory.id.clone();
        let (edit_id, toggle_id, history_id, delete_id) = (id.clone(), id.clone(), id.clone(), id.clone());
        let history_open = self.history.contains_key(&memory.id);
        let enabled = memory.enabled;
        let mut actions = h_flex()
            .gap_0p5()
            .child(self.small_button(
                ("memory-edit", ix),
                ::djg_l10n::t!("修改"),
                move |this, window, cx| this.edit_memory(&edit_id, window, cx),
                cx,
            ))
            .child(self.small_button(
                ("memory-toggle", ix),
                if enabled { ::djg_l10n::t!("停用") } else { ::djg_l10n::t!("启用") },
                move |this, window, cx| this.set_enabled(&toggle_id, !enabled, window, cx),
                cx,
            ));
        let preferred = memory.preferred;
        let preferred_id = id.clone();
        actions = actions.child(self.small_button(
            ("memory-preferred", ix),
            if preferred { ::djg_l10n::t!("取消优先") } else { ::djg_l10n::t!("优先发送") },
            move |this, window, cx| {
                let result = this
                    .project
                    .clone()
                    .and_then(|project| this.workbench(cx).set_memory_preferred(&project, &preferred_id, !preferred));
                match result {
                    Ok(_) => this.reload(cx),
                    Err(error) => kit::fail(window, cx, error),
                }
            },
            cx,
        ));
        if let Some(origin) = memory.origin.clone() {
            let target = self.model.clone();
            actions = actions.child(self.small_button(
                ("memory-source", ix),
                ::djg_l10n::t!("查看来源"),
                move |_, window, cx| {
                    window.close_dialog(cx);
                    target.update(cx, |m, cx| m.open_at(origin.session_id.clone(), origin.event_seq, cx));
                },
                cx,
            ));
        }
        if memory.revision > 1 {
            actions = actions.child(self.small_button(
                ("memory-history", ix),
                if history_open { ::djg_l10n::t!("收起历史") } else { ::djg_l10n::t!("历史") },
                move |this, window, cx| this.toggle_history(&history_id, window, cx),
                cx,
            ));
        }
        actions = actions.child(self.small_button(
            ("memory-delete", ix),
            ::djg_l10n::t!("删除"),
            move |this, window, cx| this.confirm_delete(delete_id.clone(), window, cx),
            cx,
        ));
        let history = self.history.get(&memory.id).map(|revisions| {
            v_flex().gap_0p5().pl_4().children(revisions.iter().map(|revision| {
                note(
                    ::djg_l10n::t!(
                        "第 {n} 版（{time} 改掉）：[{kind}] {text}";
                        n: revision.revision,
                        time: time_text(revision.replaced_at, "%m-%d %H:%M"),
                        kind: revision.kind.label(),
                        text: revision.text.as_str()
                    ),
                    cx,
                )
            }))
        });
        v_flex()
            .gap_1p5()
            .py_2()
            .when(ix > 0, |row| row.border_t_1().border_color(cx.theme().border))
            .child(
                h_flex()
                    .gap_2()
                    .items_start()
                    .child(tag(Tone::Info, memory.kind.label(), cx))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_sm()
                            .when(row.state != MemoryState::Sent, |text| text.text_color(muted))
                            .child(memory.text.clone()),
                    )
                    .child(tag(tone, state, cx)),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().min_w_0().flex_1().child(note(facts.join(" · "), cx)))
                    .child(actions),
            )
            .children(history)
            .into_any_element()
    }

    fn memories_card(&self, view: &View, cx: &Context<Self>) -> AnyElement {
        let rows: Vec<AnyElement> =
            view.rows.iter().enumerate().map(|(ix, row)| self.memory_row(ix, row, cx)).collect();
        card(cx)
            .child(section(
                ::djg_l10n::t!("已记住的内容（{n}/{max}）"; n: view.rows.len(), max: MAX_MEMORIES),
                ::djg_l10n::t!("每一条都可以修改、停用或删除；改动之后，新的请求立刻按新的内容发送。"),
                div(),
                cx,
            ))
            .child(if rows.is_empty() {
                hint(::djg_l10n::t!("还没有记忆。可以在下面写一条，也可以在对话里让模型建议一条。"), cx)
                    .into_any_element()
            } else {
                v_flex().children(rows).into_any_element()
            })
            .into_any_element()
    }
}

impl Render for MemoryManager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let name = kit::dir_name(&self.workspace);

        let policy = self.policy_card(cx);
        let body: AnyElement = match &self.view {
            Err(e) => self
                .banner(
                    Tone::Warn,
                    if self.project.is_err() && !e.is_empty() {
                        ::djg_l10n::t!(
                            "读不出这个项目的记忆：{e}。在读出来之前，请求照常发出，只是不带记忆。";
                            e: e.as_str()
                        )
                    } else {
                        e.clone()
                    },
                    cx,
                )
                .into_any_element(),
            Ok(view) => {
                // 新增表单放在列表后面；改某一条时它在那一条的位置展开，这里就不再出现
                let form_inline = self.editing != Editing::New;
                v_flex()
                    .gap_4()
                    .children(policy)
                    .child(self.summary_card(view, cx))
                    .children(self.drafts_card(view, cx))
                    .child(self.memories_card(view, cx))
                    .children((!form_inline).then(|| self.form(cx)))
                    .into_any_element()
            }
        };

        v_flex()
            .p_4()
            .gap_3()
            .h(px(680.))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::Folder).size_4().text_color(muted))
                    .child(div().font_semibold().child(name))
                    .child(div().min_w_0().truncate().text_xs().text_color(muted).child(kit::tilde(&self.workspace))),
            )
            .child(
                div()
                    .id("memory-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(v_flex().gap_4().pr_2().child(body)),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("memory-close")
                        .primary()
                        .label(::djg_l10n::t!("关闭"))
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use djg_core::{MAX_MEMORY_CHARS, Memory, MemoryKind, MemoryOrigin, MemoryState};
    use djg_plugins::App as Core;
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{Editing, Expiry, MemoryManager, handover, summary};
    use crate::model::Model;
    use crate::testkit::{Rig, boot, draw, open};

    struct World {
        _rig: Rig,
        core: Core,
        model: Entity<Model>,
        dir: PathBuf,
    }

    impl Drop for World {
        fn drop(&mut self) {
            if let Some(parent) = self.dir.parent() {
                fs::remove_dir_all(parent).ok();
            }
        }
    }

    fn world(cx: &mut TestAppContext) -> World {
        let parent = std::env::temp_dir().join(djg_core::new_id());
        let dir = parent.join("project");
        fs::create_dir_all(&dir).unwrap();
        let (rig, core) = boot(&[]);
        core.config
            .update(|c| {
                c.defaults.provider = Some("deepseek".into());
                c.defaults.model = Some("deepseek-v4-flash".into());
            })
            .unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        model.update(cx, |m, _| m.show_active());
        World { _rig: rig, core, model, dir }
    }

    impl World {
        fn dialog_at(&self, cx: &mut TestAppContext, dir: PathBuf) -> (AnyWindowHandle, Entity<MemoryManager>) {
            let model = self.model.clone();
            let (window, view) = open(cx, move |window, cx| cx.new(|cx| MemoryManager::new(model, dir, window, cx)));
            cx.run_until_parked();
            draw(cx, window);
            (window, view)
        }

        fn dialog(&self, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<MemoryManager>) {
            self.dialog_at(cx, self.dir.clone())
        }

        fn project_id(&self) -> String {
            self.core.workbench.project_for(&self.dir).unwrap()
        }

        fn memories(&self) -> Vec<Memory> {
            self.core.workbench.memories(&self.project_id()).unwrap()
        }

        /// 引擎下一次请求会带上的记忆文字。
        fn sent(&self) -> Vec<String> {
            let preview = self.core.harness.memory_preview(&self.dir).unwrap().expect("a project has memory");
            preview.sent.into_iter().map(|m| m.text).collect()
        }

        fn remember(&self, kind: MemoryKind, text: &str) -> Memory {
            self.core.workbench.add_memory(&self.project_id(), kind, text, None).unwrap()
        }
    }

    fn type_text(cx: &mut TestAppContext, window: AnyWindowHandle, view: &Entity<MemoryManager>, text: &str) {
        let text = text.to_string();
        cx.update_window(window, |_, window, cx| {
            let state = view.read(cx).text.clone();
            state.update(cx, |input, cx| input.set_value(text, window, cx));
        })
        .unwrap();
    }

    fn act(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<MemoryManager>,
        f: impl FnOnce(&mut MemoryManager, &mut gpui_kit::Window, &mut gpui_kit::Context<MemoryManager>),
    ) {
        cx.update_window(window, |_, window, cx| view.update(cx, |this, cx| f(this, window, cx))).unwrap();
        cx.run_until_parked();
        draw(cx, window);
    }

    fn form_text(cx: &mut TestAppContext, view: &Entity<MemoryManager>) -> String {
        view.read_with(cx, |v, cx| v.text.read(cx).value().to_string())
    }

    #[test]
    fn 有效期的算法() {
        assert_eq!(Expiry::Never.at(5, Some(9)), None);
        assert_eq!(Expiry::Keep.at(5, Some(9)), Some(9));
        assert_eq!(Expiry::Keep.at(5, None), None);
        assert_eq!(Expiry::Week.at(1_000, Some(9)), Some(1_000 + 7 * 86_400_000));
        assert_eq!(Expiry::Quarter.at(0, None), Some(90 * 86_400_000));
        assert!(!Expiry::NEW.contains(&Expiry::Keep), "a new note has no expiry to keep");
        assert!(Expiry::EDIT.contains(&Expiry::Keep));
    }

    #[gpui_kit::test]
    fn 写一条记忆_列表里有它_下一次请求就会带上(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        view.read_with(cx, |v, _| assert!(v.view.as_ref().ok().unwrap().rows.is_empty()));
        assert!(w.sent().is_empty());

        type_text(cx, window, &view, "  Run cargo test\n before committing.  ");
        act(cx, window, &view, |this, window, cx| this.save(window, cx));

        let stored = w.memories();
        assert_eq!(stored.len(), 1);
        assert_eq!(
            (stored[0].kind, stored[0].text.as_str(), stored[0].revision, stored[0].enabled, stored[0].expires_at),
            (MemoryKind::Convention, "Run cargo test before committing.", 1, true, None),
            "the text is tidied into one line"
        );
        assert_eq!(w.sent(), ["Run cargo test before committing."], "the next request carries it");
        view.read_with(cx, |v, cx| {
            let rows = &v.view.as_ref().ok().unwrap().rows;
            assert_eq!((rows.len(), rows[0].state), (1, MemoryState::Sent));
            assert_eq!(v.text.read(cx).value().to_string(), "", "the form is cleared");
            assert_eq!((v.error.clone(), v.editing.clone()), (None, Editing::New));
        });
    }

    #[gpui_kit::test]
    fn 写不对的存不进去_原因写在表单里_库里不变(cx: &mut TestAppContext) {
        let w = world(cx);
        w.remember(MemoryKind::Fact, "Already known");
        let (window, view) = w.dialog(cx);
        let error = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.error.clone());
        let save = |cx: &mut TestAppContext| act(cx, window, &view, |this, window, cx| this.save(window, cx));

        let too_long = "x ".repeat(MAX_MEMORY_CHARS);
        for (bad, why) in [
            ("", "nothing written"),
            ("   \n ", "only blanks"),
            (too_long.as_str(), "too long"),
            (concat!("the key is ", "sk-", "abcdefghijklmnopqrstuvwx"), "looks like a key"),
            ("password: hunter2hunter2", "looks like a password"),
            ("```sh\nrm -rf /\n```", "a code block"),
            ("already KNOWN", "the same text again"),
        ] {
            type_text(cx, window, &view, bad);
            save(cx);
            assert!(error(cx).is_some(), "{why}");
            assert_eq!(w.memories().len(), 1, "{why}: the store is untouched");
            assert_eq!(form_text(cx, &view), bad, "{why}: what was typed stays, so it can be fixed");
        }

        type_text(cx, window, &view, "A new and fine note");
        save(cx);
        assert_eq!(error(cx), None, "a good note clears the error");
        assert_eq!(w.memories().len(), 2);
    }

    #[gpui_kit::test]
    fn 模型的建议要采纳才生效_可以原样采纳或先改或丢弃(cx: &mut TestAppContext) {
        let w = world(cx);
        let project = w.project_id();
        let origin = Some(MemoryOrigin { session_id: "s-1".into(), event_seq: 7 });
        let drafts: Vec<_> = [
            (MemoryKind::Fact, "Staging runs on port 8081"),
            (MemoryKind::Decision, "We chose sqlite over postgres"),
            (MemoryKind::Convention, "Never commit generated files"),
        ]
        .into_iter()
        .map(|(kind, text)| w.core.workbench.add_memory_draft(&project, kind, text, origin.clone()).unwrap().unwrap())
        .collect();
        let (window, view) = w.dialog(cx);
        view.read_with(cx, |v, _| assert_eq!(v.view.as_ref().ok().unwrap().drafts.len(), 3));
        assert!(w.sent().is_empty(), "a draft takes no effect and is sent to no one");

        // 原样采纳
        let first = drafts[0].id.clone();
        act(cx, window, &view, |this, window, cx| this.accept_draft(&first, window, cx));
        assert_eq!(w.sent(), ["Staging runs on port 8081"]);
        assert_eq!(w.memories()[0].origin, origin, "where it came from is kept");

        // 先改再采纳：表单里是草稿的内容，保存时类型、文字和有效期都按表单来
        let second = drafts[1].id.clone();
        act(cx, window, &view, |this, window, cx| this.edit_draft(&second, window, cx));
        view.read_with(cx, |v, _| {
            assert_eq!((v.editing.clone(), v.kind), (Editing::Draft(second.clone()), MemoryKind::Decision))
        });
        assert_eq!(form_text(cx, &view), "We chose sqlite over postgres");
        type_text(cx, window, &view, "We chose sqlite over postgres for the local store");
        act(cx, window, &view, |this, _, cx| {
            this.set_kind(MemoryKind::Fact, cx);
            this.set_expiry(Expiry::Week, cx);
        });
        act(cx, window, &view, |this, window, cx| this.save(window, cx));
        let stored = w.memories();
        assert_eq!(stored.len(), 2);
        let edited = &stored[1];
        assert_eq!(
            (edited.kind, edited.text.as_str(), edited.origin.clone()),
            (MemoryKind::Fact, "We chose sqlite over postgres for the local store", origin.clone())
        );
        assert!(edited.expires_at.is_some_and(|at| at > chrono::Utc::now().timestamp_millis()));
        view.read_with(cx, |v, _| {
            assert_eq!(v.editing, Editing::New, "back to writing a new note");
            assert_eq!(v.view.as_ref().ok().unwrap().drafts.len(), 1, "the accepted draft is gone from the list");
        });

        // 丢弃
        let third = drafts[2].id.clone();
        act(cx, window, &view, |this, window, cx| this.discard_draft(&third, window, cx));
        assert!(w.core.workbench.memory_drafts(&project).unwrap().is_empty());
        assert_eq!(w.memories().len(), 2, "discarding adds nothing");
    }

    #[gpui_kit::test]
    fn 停用启用修改删除_引擎立刻跟着变(cx: &mut TestAppContext) {
        let w = world(cx);
        let note = w.remember(MemoryKind::Convention, "Use pnpm");
        let (window, view) = w.dialog(cx);
        assert_eq!(w.sent(), ["Use pnpm"]);

        act(cx, window, &view, |this, window, cx| this.set_enabled(&note.id, false, window, cx));
        assert!(w.sent().is_empty(), "disabled: the next request does not carry it");
        view.read_with(cx, |v, _| assert_eq!(v.view.as_ref().ok().unwrap().rows[0].state, MemoryState::Disabled));
        act(cx, window, &view, |this, window, cx| this.set_enabled(&note.id, true, window, cx));
        assert_eq!(w.sent(), ["Use pnpm"]);

        // 修改：表单在这一条的位置展开，保存后加一版、旧的进历史
        act(cx, window, &view, |this, window, cx| this.edit_memory(&note.id, window, cx));
        view.read_with(cx, |v, _| assert_eq!(v.editing, Editing::Memory(note.id.clone())));
        assert_eq!(form_text(cx, &view), "Use pnpm");
        type_text(cx, window, &view, "Use pnpm, never npm");
        act(cx, window, &view, |this, window, cx| this.save(window, cx));
        assert_eq!(w.sent(), ["Use pnpm, never npm"]);
        assert_eq!(w.memories()[0].revision, 2);
        act(cx, window, &view, |this, window, cx| this.toggle_history(&note.id, window, cx));
        view.read_with(cx, |v, _| {
            let history = &v.history[&note.id];
            assert_eq!((history.len(), history[0].revision, history[0].text.as_str()), (1, 1, "Use pnpm"));
        });
        act(cx, window, &view, |this, window, cx| this.toggle_history(&note.id, window, cx));
        view.read_with(cx, |v, _| assert!(v.history.is_empty(), "the history folds away"));

        // 只改有效期不加版；取消修改回到新增
        act(cx, window, &view, |this, window, cx| this.edit_memory(&note.id, window, cx));
        act(cx, window, &view, |this, _, cx| this.set_expiry(Expiry::Month, cx));
        act(cx, window, &view, |this, window, cx| this.save(window, cx));
        let stored = w.memories();
        assert_eq!((stored[0].revision, stored[0].expires_at.is_some()), (2, true));
        act(cx, window, &view, |this, window, cx| this.edit_memory(&note.id, window, cx));
        view.read_with(cx, |v, _| assert_eq!(v.expiry, Expiry::Keep, "a note with an expiry keeps it unless changed"));
        act(cx, window, &view, |this, window, cx| this.cancel_edit(window, cx));
        view.read_with(cx, |v, _| assert_eq!(v.editing, Editing::New));
        assert_eq!(form_text(cx, &view), "");

        // 删除：连历史一起没有，新的请求不再带上
        act(cx, window, &view, |this, window, cx| this.delete(&note.id, window, cx));
        assert!(w.memories().is_empty());
        assert!(w.sent().is_empty());
        assert!(w.core.workbench.memory_history(&w.project_id(), &note.id).unwrap().is_empty());
        view.read_with(cx, |v, _| assert!(v.view.as_ref().ok().unwrap().rows.is_empty()));
    }

    #[gpui_kit::test]
    fn 超出上限的记忆在列表里标出来_和引擎实际发的一致(cx: &mut TestAppContext) {
        let w = world(cx);
        for i in 0..32 {
            let text = format!("{i:02} {}", "note about the build and release process. ".repeat(6));
            w.remember(MemoryKind::Fact, &text);
        }
        let (_, view) = w.dialog(cx);
        let preview = w.core.harness.memory_preview(&w.dir).unwrap().unwrap();
        assert!(preview.over_limit > 0, "the budget is exceeded");
        view.read_with(cx, |v, _| {
            let rows = &v.view.as_ref().ok().unwrap().rows;
            let over: Vec<&str> = rows
                .iter()
                .filter(|row| row.state == MemoryState::OverLimit)
                .map(|row| row.memory.text.as_str())
                .collect();
            let sent: Vec<&str> = v.view.as_ref().ok().unwrap().sent().map(|m| m.text.as_str()).collect();
            assert_eq!(over.len(), preview.over_limit);
            assert_eq!(
                sent,
                preview.sent.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
                "the list shows what is sent"
            );
        });
    }

    #[gpui_kit::test]
    fn 全局任务的文件夹没有项目记忆(cx: &mut TestAppContext) {
        let w = world(cx);
        let global = w.core.config.default_workspace();
        fs::create_dir_all(&global).ok();
        let (_, view) = w.dialog_at(cx, global.clone());
        view.read_with(cx, |v, _| assert!(v.view.is_err(), "no project, no memory"));
        assert_eq!(summary(&w.core.harness, &global), None);
    }

    #[gpui_kit::test]
    fn 切换服务商之前列出会一起发出去的记忆(cx: &mut TestAppContext) {
        let w = world(cx);
        let _ = cx;
        assert_eq!(summary(&w.core.harness, &w.dir), None, "no memory, nothing to say");
        assert_eq!(handover(&w.core.harness, &w.dir), None);

        let notes: Vec<Memory> = (0..8).map(|i| w.remember(MemoryKind::Fact, &format!("fact number {i}"))).collect();
        w.core.workbench.set_memory_enabled(&w.project_id(), &notes[7].id, false).unwrap();
        let text = handover(&w.core.harness, &w.dir).expect("there are notes to send");
        let lines: Vec<&str> = text.lines().collect();
        // 一句总述 + 最多列 6 条 + 「还有几条」（7 条会带上，所以有这一行）
        assert_eq!(lines.len(), 1 + 6 + 1, "{text}");
        for (line, note) in lines[1..7].iter().zip(&notes) {
            assert!(line.ends_with(&note.label()), "{line}");
        }
        assert!(!text.contains("fact number 7"), "a disabled note is not sent, so it is not listed");
        assert!(summary(&w.core.harness, &w.dir).unwrap().lines().count() == 1);

        // 都停用了就没有要发的
        for note in &notes {
            w.core.workbench.set_memory_enabled(&w.project_id(), &note.id, false).unwrap();
        }
        assert_eq!(handover(&w.core.harness, &w.dir), None);
    }

    #[gpui_kit::test]
    fn 另一个项目的记忆不会出现在这里(cx: &mut TestAppContext) {
        let w = world(cx);
        w.remember(MemoryKind::Fact, "Only for this project");
        let other = w.dir.parent().unwrap().join("other");
        fs::create_dir_all(&other).unwrap();
        let other_project = w.core.workbench.project_for(&other).unwrap();
        w.core.workbench.add_memory(&other_project, MemoryKind::Fact, "Only for the other one", None).unwrap();
        let (_, view) = w.dialog_at(cx, other.clone());
        view.read_with(cx, |v, _| {
            let rows = &v.view.as_ref().ok().unwrap().rows;
            assert_eq!(rows.iter().map(|r| r.memory.text.as_str()).collect::<Vec<_>>(), ["Only for the other one"]);
        });
        let (_, mine) = w.dialog(cx);
        mine.read_with(cx, |v, _| {
            let rows = &v.view.as_ref().ok().unwrap().rows;
            assert_eq!(rows.iter().map(|r| r.memory.text.as_str()).collect::<Vec<_>>(), ["Only for this project"]);
        });
    }
}
