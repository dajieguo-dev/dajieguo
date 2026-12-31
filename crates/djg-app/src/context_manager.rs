//! 上下文：下一次请求会带上什么、各占多少，以及用户对它的控制——固定文件、排除规则、压缩。
//!
//! 「各项占多少」和实际发给模型的是同一批来源、同一套选择规则（`Harness::context_report`），
//! 所以在这里排除了的，下一次请求里就真的没有；数字是估算（按字数粗略折算），服务商的实际计数会略有出入。
//! 固定项和排除规则存在本机的工作台状态库里（只有路径、行范围、摘要和规则本身，没有文件正文）。
//! 排除的意思是「不让模型看到」，不是命令沙箱：模型运行的命令仍然可能读到这些文件。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{Local, TimeZone};
use djg_core::compaction::estimate_text_tokens;
use djg_core::{
    ContextBudget, ContextGroup, ContextReport, ContextRules, ContextTarget, Exclusion, ExclusionKind, MAX_PIN_TOKENS,
    MAX_PINS, ModelRef, PartIssue, PinRead, PinnedFile, pin_parts,
};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;

use crate::kit::{self, Pick, card, dropdown, hint, mono, note, section, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::{Tone, tone_solid};

/// 从哪里打开：有对话就能估算各项占多少；只有项目文件夹时只能管理固定项和排除规则。
pub fn open(model: Entity<Model>, workspace: PathBuf, session: Option<String>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ContextManager::new(model, workspace, session, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("上下文")))
            .w(px(700.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

/// 用量卡片里一行上的按钮要做的事。
enum Control {
    /// 不让模型看到（指令文件、技能、全局指令）。
    Exclude(ExclusionKind, String),
    /// 停用一条项目记忆。
    DisableMemory(String),
}

/// 固定项的有效期。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expiry {
    Never,
    Hour,
    Day,
    Week,
}

impl Expiry {
    const ALL: [Expiry; 4] = [Expiry::Never, Expiry::Hour, Expiry::Day, Expiry::Week];

    fn label(self) -> &'static str {
        match self {
            Expiry::Never => ::djg_l10n::t!("一直有效"),
            Expiry::Hour => ::djg_l10n::t!("1 小时"),
            Expiry::Day => ::djg_l10n::t!("1 天"),
            Expiry::Week => ::djg_l10n::t!("7 天"),
        }
    }

    /// 从 `now`（毫秒）起算的到期时间。
    fn at(self, now: i64) -> Option<i64> {
        let hours = match self {
            Expiry::Never => return None,
            Expiry::Hour => 1,
            Expiry::Day => 24,
            Expiry::Week => 24 * 7,
        };
        Some(now + hours * 3_600_000)
    }
}

/// 行号输入：留空是没填，填了要是不小于 1 的整数。
fn parse_line(text: &str) -> Result<Option<u32>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u32>() {
        Ok(n) if n >= 1 => Ok(Some(n)),
        _ => Err(::djg_l10n::t!("行号要填不小于 1 的整数。").into()),
    }
}

/// 固定项现在的状况：占多少、有没有问题。
struct PinRow {
    pin: PinnedFile,
    tokens: u64,
    issue: Option<PartIssue>,
}

/// 从状态库和引擎读出来的、界面上要画的东西。
struct View {
    rules: Arc<ContextRules>,
    pins: Vec<PinRow>,
    /// 当前会话的工具模式（用于直观展示工具定义 token 开销来源）。
    tool_mode: djg_core::ToolMode,
    /// 有对话才有；读不出来（比如还没有可用的模型）时是原因。
    report: Option<Result<ContextReport, String>>,
}

pub(crate) struct ContextManager {
    model: Entity<Model>,
    workspace: PathBuf,
    session: Option<String>,
    /// 项目在状态库里的身份；库不可用时是原因。
    project: Result<String, String>,
    /// 规则读不出来时是原因：这时引擎也不会让模型继续读文件，面板只说明原因。
    view: Result<View, String>,
    /// 上次读的时候对话的样子，对话、模型或工具模式有变化才重新估算。
    stamp: (usize, Option<ModelRef>, djg_core::ToolMode),
    path: Entity<InputState>,
    from: Entity<InputState>,
    to: Entity<InputState>,
    expiry: Expiry,
    rule: Entity<InputState>,
    pin_error: Option<String>,
    rule_error: Option<String>,
}

impl ContextManager {
    fn new(
        model: Entity<Model>,
        workspace: PathBuf,
        session: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("src/main.rs")));
        let from = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("起始行")));
        let to = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("结束行")));
        let rule =
            cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("secrets/、/docs/private、*.pem")));
        cx.subscribe_in(&path, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.add_pin(window, cx);
            }
        })
        .detach();
        cx.subscribe_in(&rule, window, |this, _, event: &InputEvent, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.add_rule(window, cx);
            }
        })
        .detach();
        // 对话里有新内容、换了模型，就重新估算；流式输出时的每一次刷新不算
        cx.observe(&model, |this, _, cx| {
            if this.session.is_some() && this.current_stamp(cx) != this.stamp {
                this.reload(cx);
            }
        })
        .detach();
        let mut this = Self {
            model,
            workspace,
            session,
            project: Err(String::new()),
            view: Err(String::new()),
            stamp: (0, None, djg_core::ToolMode::Full),
            path,
            from,
            to,
            expiry: Expiry::Never,
            rule,
            pin_error: None,
            rule_error: None,
        };
        this.reload(cx);
        this
    }

    fn current_stamp(&self, cx: &App) -> (usize, Option<ModelRef>, djg_core::ToolMode) {
        let harness = self.model.read(cx).core.harness.clone();
        match self.session.as_deref().and_then(|id| harness.session(id).ok()) {
            Some(session) => {
                let meta = session.meta();
                (session.event_count(), meta.model, meta.tool_mode)
            }
            None => (0, None, djg_core::ToolMode::Full),
        }
    }

    /// 从库里和引擎重新读一遍。任何改动之后、对话有变化时、点「重新估算」时都走这里。
    fn reload(&mut self, cx: &mut Context<Self>) {
        let (harness, workbench) = {
            let m = self.model.read(cx);
            (m.core.harness.clone(), m.core.workbench.clone())
        };
        self.project = workbench.project_for(&self.workspace);
        self.stamp = self.current_stamp(cx);
        let session = self.session.as_deref().and_then(|id| harness.session(id).ok());
        let tool_mode = session.as_ref().map(|s| s.meta().tool_mode).unwrap_or(djg_core::ToolMode::Full);
        self.view = harness.context_rules(&self.workspace).map(|rules| {
            let report = session.as_ref().map(|session| harness.context_report(session));
            // 有报告就用报告里的那份规则，两边看到的一致
            let rules = match &report {
                Some(Ok(report)) => report.rules.clone(),
                _ => rules,
            };
            let pins = rules
                .pins()
                .iter()
                .cloned()
                .zip(pin_parts(&rules))
                .map(|(pin, part)| PinRow {
                    tokens: if part.text.is_empty() { 0 } else { estimate_text_tokens(&part.text) },
                    issue: part.issue,
                    pin,
                })
                .collect();
            View { rules, pins, tool_mode, report }
        });
        cx.notify();
    }

    // ---- 动作 ----

    fn project_id(&self) -> Result<String, String> {
        self.project.clone()
    }

    fn workbench(&self, cx: &App) -> Arc<djg_plugins::workbench::Workbench> {
        self.model.read(cx).core.workbench.clone()
    }

    fn current_rules(&self) -> Result<Arc<ContextRules>, String> {
        match &self.view {
            Ok(view) => Ok(view.rules.clone()),
            Err(e) => Err(e.clone()),
        }
    }

    fn add_pin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let result = (|| -> Result<(), String> {
            let rules = self.current_rules()?;
            let project = self.project_id()?;
            let (path, from, to) = (
                self.path.read(cx).value().to_string(),
                self.from.read(cx).value().to_string(),
                self.to.read(cx).value().to_string(),
            );
            // 只填一个行号不行：起止行要么都填，要么都不填（核对在 `PinnedFile::create`）
            let (start, end) = (parse_line(&from)?, parse_line(&to)?);
            let expires = self.expiry.at(chrono::Utc::now().timestamp_millis());
            let pin = rules.new_pin(&path, start, end, expires)?;
            self.workbench(cx).add_context_pin(&project, &pin)
        })();
        match result {
            Ok(()) => {
                self.pin_error = None;
                for input in [&self.path, &self.from, &self.to] {
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                }
                self.reload(cx);
            }
            Err(e) => {
                self.pin_error = Some(e);
                cx.notify();
            }
        }
    }

    fn remove_pin(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.project_id().and_then(|project| self.workbench(cx).remove_context_pin(&project, id));
        self.finish(result.map(|_| ()), window, cx);
    }

    /// 重新读取：文件现在的样子成为新的基准，「文件已改动」的提示消失；读不到就说明原因。
    fn refresh_pin(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let result = (|| -> Result<(), String> {
            let rules = self.current_rules()?;
            let project = self.project_id()?;
            let pin =
                rules.pins().iter().find(|pin| pin.id == id).ok_or_else(|| ::djg_l10n::t!("这一项已经不在了。"))?;
            match pin.read(rules.root()) {
                PinRead::Ready { digest, .. } => {
                    self.workbench(cx).refresh_context_pin(&project, id, &digest).map(|_| ())
                }
                PinRead::Missing => Err(::djg_l10n::t!("找不到这个文件：{path}"; path: pin.path.as_str())),
                PinRead::Unreadable(reason) => Err(reason),
            }
        })();
        self.finish(result, window, cx);
    }

    fn add_rule(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.rule.read(cx).value().to_string();
        match self.exclude(ExclusionKind::Path, &text, cx) {
            Ok(()) => {
                self.rule_error = None;
                self.rule.update(cx, |input, cx| input.set_value("", window, cx));
                self.reload(cx);
            }
            Err(e) => {
                self.rule_error = Some(e);
                cx.notify();
            }
        }
    }

    fn exclude(&mut self, kind: ExclusionKind, pattern: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let rules = self.current_rules()?;
        let project = self.project_id()?;
        self.workbench(cx).add_context_exclusion(&project, rules.roots(), kind, pattern).map(|_| ())
    }

    /// 一键排除一项（指令文件、技能、全局指令）；失败给提示。
    fn exclude_item(&mut self, kind: ExclusionKind, pattern: String, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.exclude(kind, &pattern, cx);
        self.finish(result, window, cx);
    }

    fn restore(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.project_id().and_then(|project| self.workbench(cx).remove_context_exclusion(&project, id));
        self.finish(result.map(|_| ()), window, cx);
    }

    /// 停用一条项目记忆：它不再发给模型，但还留在项目记忆里，可以随时启用。
    fn disable_memory(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let result = self.project_id().and_then(|project| self.workbench(cx).set_memory_enabled(&project, id, false));
        self.finish(result.map(|_| ()), window, cx);
    }

    /// 打开完整的项目记忆面板（改写、历史、删除、确认模型的建议）；这个面板先关掉。
    fn manage_memory(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (model, workspace) = (self.model.clone(), self.workspace.clone());
        window.close_dialog(cx);
        crate::memory_manager::open_for_session(model, workspace, self.session.clone(), window, cx);
    }

    fn set_global_excluded(&mut self, excluded: bool, window: &mut Window, cx: &mut Context<Self>) {
        let result = if excluded {
            self.exclude(ExclusionKind::GlobalInstructions, "", cx)
        } else {
            let id = self.view.as_ref().ok().and_then(|view| {
                view.rules
                    .exclusions()
                    .iter()
                    .find(|e| e.kind == ExclusionKind::GlobalInstructions)
                    .map(|e| e.id.clone())
            });
            match (id, self.project_id()) {
                (Some(id), Ok(project)) => self.workbench(cx).remove_context_exclusion(&project, &id).map(|_| ()),
                (_, Err(e)) => Err(e),
                (None, _) => Ok(()),
            }
        };
        self.finish(result, window, cx);
    }

    fn finish(&mut self, result: Result<(), String>, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = result {
            kit::warn(window, cx, e);
        }
        self.reload(cx);
    }

    fn set_expiry(&mut self, expiry: Expiry, cx: &mut Context<Self>) {
        self.expiry = expiry;
        cx.notify();
    }

    fn compact(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.session.clone() else { return };
        match self.model.update(cx, |m, cx| m.compact(&id, cx)) {
            Ok(()) => kit::info(window, cx, ::djg_l10n::t!("开始压缩，完成后这里的数字会更新。")),
            Err(e) => kit::warn(window, cx, e),
        }
    }

    /// 在这个项目文件夹里开一个新的对话：旧对话保留，新对话里没有旧对话的历史。
    fn new_clean_session(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let workspace = self.workspace.clone();
        let result = self.model.update(cx, |m, cx| {
            m.set_workspace(workspace, cx);
            m.new_chat(cx);
            m.set_chat_memory(Some(djg_core::memory::MemoryMode::Off), cx)
        });
        if let Err(e) = result {
            kit::warn(window, cx, e);
        }
        window.close_dialog(cx);
    }

    fn pick_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(::djg_l10n::t!("选择要固定的文件").into()),
        });
        let root = self.workspace.clone();
        cx.spawn_in(window, async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(file) = paths.into_iter().next()
            {
                let _ = this.update_in(cx, |this, window, cx| {
                    // 项目里的文件写成相对路径，别的原样填进去（保存时会说明只能固定项目里的文件）
                    let shown = file.strip_prefix(&root).map_or_else(|_| file.clone(), Path::to_path_buf);
                    this.path.update(cx, |input, cx| input.set_value(shown.display().to_string(), window, cx));
                    this.pin_error = None;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // ---- 渲染 ----

    fn model_label(&self, model: &ModelRef, cx: &App) -> String {
        let m = self.model.read(cx);
        match m.provider(&model.provider) {
            Some(provider) => format!(
                "{} · {}",
                provider.name,
                provider.model(&model.model).map_or(model.model.as_str(), |info| info.display_name())
            ),
            None => model.label(),
        }
    }

    fn banner(&self, tone: Tone, text: impl Into<SharedString>, action: Option<AnyElement>, cx: &App) -> Div {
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
            .children(action)
    }

    fn issue_tag(&self, issue: &PartIssue, cx: &App) -> AnyElement {
        let (tone, text) = match issue {
            PartIssue::Changed => (Tone::Warn, ::djg_l10n::t!("文件已改动").to_string()),
            PartIssue::Truncated => (Tone::Warn, ::djg_l10n::t!("过长，已截断").to_string()),
            PartIssue::Missing => (Tone::Bad, ::djg_l10n::t!("文件不存在").to_string()),
            PartIssue::Expired => (Tone::Quiet, ::djg_l10n::t!("已过期，不再发送").to_string()),
            PartIssue::Excluded => (Tone::Warn, ::djg_l10n::t!("在排除规则里，不发送").to_string()),
            PartIssue::OverLimit => (Tone::Warn, ::djg_l10n::t!("超出上限，不发送").to_string()),
            PartIssue::Unreadable(reason) => (Tone::Bad, ::djg_l10n::t!("读不了：{reason}"; reason: reason.as_str())),
        };
        tag(tone, text, cx).into_any_element()
    }

    /// 用量卡片里的一行：名字、token 数、可选的标签和动作。
    fn line(
        &self,
        label: impl Into<SharedString>,
        tokens: Option<u64>,
        extra: Option<AnyElement>,
        actions: Option<AnyElement>,
        cx: &App,
    ) -> Div {
        h_flex()
            .gap_2()
            .items_center()
            .min_h(px(28.))
            .child(div().flex_1().min_w_0().truncate().text_sm().child(label.into()))
            .children(extra)
            .child(
                div()
                    .flex_shrink_0()
                    .w(px(72.))
                    .text_right()
                    .child(note(tokens.map_or_else(String::new, kit::tokens), cx)),
            )
            .child(div().flex_shrink_0().min_w(px(64.)).flex().justify_end().children(actions))
    }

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

    fn meter(&self, used: u64, budget: &ContextBudget, tone: Tone, cx: &App) -> Div {
        let theme = cx.theme();
        let window = budget.window.max(1) as f32;
        let ratio = (used as f32 / window).clamp(0., 1.);
        let line = (budget.budget as f32 / window).clamp(0., 1.);
        div()
            .relative()
            .w_full()
            .h(px(8.))
            .rounded_full()
            .overflow_hidden()
            .bg(theme.muted)
            .child(div().h_full().w(relative(ratio.max(0.01))).rounded_full().bg(tone_solid(tone, theme.is_dark())))
            .child(
                div().absolute().top_0().bottom_0().left(relative(line)).w(px(2.)).bg(theme.foreground.opacity(0.55)),
            )
    }

    fn usage_card(&self, view: &View, cx: &Context<Self>) -> AnyElement {
        let Some(report) = &view.report else {
            return card(cx)
                .child(section(
                    ::djg_l10n::t!("下一次请求带上什么"),
                    ::djg_l10n::t!(
                        "开始对话之后，这里会列出每一项占多少上下文。下面的固定文件和排除规则现在就可以设置。"
                    ),
                    div(),
                    cx,
                ))
                .into_any_element();
        };
        let report = match report {
            Ok(report) => report,
            Err(e) => {
                return card(cx)
                    .child(section(::djg_l10n::t!("下一次请求带上什么"), e.clone(), div(), cx))
                    .into_any_element();
            }
        };
        let used = report.estimated_total();
        let budget = &report.budget;
        let tone = if report.fixed_overflow() {
            Tone::Bad
        } else if used >= budget.budget {
            Tone::Warn
        } else {
            Tone::Info
        };
        let reload = {
            let view = cx.entity();
            kit::icon_button("context-reload", IconName::RefreshCw, ::djg_l10n::t!("重新估算"), move |_, _, cx| {
                view.update(cx, |this, cx| this.reload(cx))
            })
        };
        let measured =
            report.measured.map(|n| note(::djg_l10n::t!("服务商上一次请求报告的规模：{n}"; n: kit::tokens(n)), cx));
        let entries = |group: ContextGroup| report.entries.iter().filter(move |e| e.group == group);
        let subtotal = |group: ContextGroup| entries(group).map(|e| e.tokens).sum::<u64>();

        let mut rows: Vec<AnyElement> = Vec::new();
        let base: u64 = entries(ContextGroup::Base).map(|e| e.tokens).sum();
        rows.push(self.line(::djg_l10n::t!("基础系统提示"), Some(base), None, None, cx).into_any_element());

        // 指令文件、项目记忆和技能：每一项单独列出，可以一键排除（记忆是停用）
        for (group, title) in [
            (ContextGroup::GlobalInstructions, ::djg_l10n::t!("全局指令")),
            (ContextGroup::ProjectInstructions, ::djg_l10n::t!("项目指令")),
            (ContextGroup::Memory, ::djg_l10n::t!("项目记忆")),
            (ContextGroup::Skills, ::djg_l10n::t!("技能")),
        ] {
            if entries(group).next().is_none() && group != ContextGroup::Memory {
                continue;
            }
            let manage = (group == ContextGroup::Memory).then(|| {
                self.small_button(
                    "context-memory-manage",
                    ::djg_l10n::t!("管理记忆…"),
                    |this, window, cx| this.manage_memory(window, cx),
                    cx,
                )
                .into_any_element()
            });
            rows.push(self.line(title, Some(subtotal(group)), None, manage, cx).font_semibold().into_any_element());
            let button_id = match group {
                ContextGroup::GlobalInstructions => "context-exclude-global",
                ContextGroup::ProjectInstructions => "context-exclude-project",
                ContextGroup::Memory => "context-disable-memory",
                _ => "context-exclude-skill",
            };
            for (ix, entry) in entries(group).enumerate() {
                let action = match &entry.target {
                    Some(ContextTarget::GlobalInstructions) => {
                        Some(Control::Exclude(ExclusionKind::GlobalInstructions, String::new()))
                    }
                    Some(ContextTarget::Path(file)) => {
                        Some(Control::Exclude(ExclusionKind::Path, format!("/{}", view.rules.relative_display(file))))
                    }
                    Some(ContextTarget::Skill(name)) => Some(Control::Exclude(ExclusionKind::Skill, name.clone())),
                    Some(ContextTarget::Memory(id)) => Some(Control::DisableMemory(id.clone())),
                    _ => None,
                };
                let button = action.map(|action| {
                    let label = match action {
                        Control::Exclude(..) => ::djg_l10n::t!("排除"),
                        Control::DisableMemory(_) => ::djg_l10n::t!("停用"),
                    };
                    self.small_button(
                        (button_id, ix),
                        label,
                        move |this, window, cx| match &action {
                            Control::Exclude(kind, pattern) => this.exclude_item(*kind, pattern.clone(), window, cx),
                            Control::DisableMemory(id) => this.disable_memory(id, window, cx),
                        },
                        cx,
                    )
                    .into_any_element()
                });
                let issue = entry.issue.as_ref().map(|issue| self.issue_tag(issue, cx));
                rows.push(
                    self.line(entry.label.clone(), Some(entry.tokens), issue, button, cx).pl_4().into_any_element(),
                );
            }
        }

        if !view.pins.is_empty() {
            let total: u64 = view.pins.iter().map(|p| p.tokens).sum();
            rows.push(
                self.line(::djg_l10n::t!("固定的文件（{n} 段）"; n: view.pins.len()), Some(total), None, None, cx)
                    .into_any_element(),
            );
        }
        rows.push(
            self.line(
                ::djg_l10n::t!("工具定义（{mode}）"; mode: view.tool_mode.label()),
                Some(report.tools_tokens),
                None,
                None,
                cx,
            )
            .into_any_element(),
        );

        let history = {
            let masked = (report.masked_results > 0).then(|| {
                tag(Tone::Quiet, ::djg_l10n::t!("{n} 条工具结果已换成说明"; n: report.masked_results), cx)
                    .into_any_element()
            });
            let busy = {
                let id = self.session.clone().unwrap_or_default();
                self.model.read(cx).is_busy(&id)
            };
            let compact = self
                .small_button(
                    "context-compact",
                    ::djg_l10n::t!("压缩上下文"),
                    |this, window, cx| this.compact(window, cx),
                    cx,
                )
                .disabled(busy)
                .tooltip(::djg_l10n::t!("把较早的对话浓缩成摘要，腾出上下文"))
                .into_any_element();
            self.line(
                ::djg_l10n::t!("对话历史（{n} 条消息）"; n: report.history_messages),
                Some(report.history_tokens),
                masked,
                Some(compact),
                cx,
            )
        };
        rows.push(history.into_any_element());

        let reserve = self.line(::djg_l10n::t!("预留给输出"), Some(budget.reserve), None, None, cx);

        card(cx)
            .child(section(
                ::djg_l10n::t!("下一次请求带上什么"),
                ::djg_l10n::t!("估算值，按字数粗略折算成 token，服务商的实际计数会略有出入。"),
                reload,
                cx,
            ))
            .child(
                v_flex()
                    .gap_1()
                    .child(self.meter(used, budget, tone, cx))
                    .child(div().text_sm().child(if report.auto_compact {
                        ::djg_l10n::t!(
                            "约 {used}（模型窗口 {window}，从 {budget} 开始评估是否压缩）";
                            used: kit::tokens(used), window: kit::tokens(budget.window), budget: kit::tokens(budget.budget)
                        )
                    } else {
                        ::djg_l10n::t!(
                            "约 {used}（模型窗口 {window}，自动压缩已关闭）";
                            used: kit::tokens(used), window: kit::tokens(budget.window)
                        )
                    }))
                    .children(measured),
            )
            .child(v_flex().children(rows).child(reserve)
                .child(self.line(::djg_l10n::t!("估算误差余量"), Some(budget.safety_margin), None, None, cx))
                .children((report.auto_compact && report.growth > 0).then(|| {
                    self.line(::djg_l10n::t!("预计下一步新增"), Some(report.growth), None, None, cx)
                })))
            .children(report.has_compaction.then(|| {
                self.small_button(
                    "fork-before-compact",
                    ::djg_l10n::t!("从压缩前新建分支"),
                    |this, window, cx| {
                        let Some(id) = this.session.clone() else { return };
                        let result = this.model.update(cx, |model, cx| model.fork_before_compaction(&id, cx));
                        match result {
                            Ok(()) => window.close_dialog(cx),
                            Err(error) => kit::warn(window, cx, error),
                        }
                    },
                    cx,
                )
            }))
            .into_any_element()
    }

    fn pins_card(&self, view: &View, cx: &Context<Self>) -> AnyElement {
        let rows: Vec<AnyElement> = view
            .pins
            .iter()
            .enumerate()
            .map(|(ix, row)| {
                let (remove_id, refresh_id) = (row.pin.id.clone(), row.pin.id.clone());
                let tags = h_flex()
                    .gap_1()
                    .children(row.issue.as_ref().map(|issue| self.issue_tag(issue, cx)))
                    .children(row.pin.expires_at.filter(|_| row.issue != Some(PartIssue::Expired)).and_then(|at| {
                        Local.timestamp_millis_opt(at).single().map(|time| {
                            note(::djg_l10n::t!("到期 {time}"; time: time.format("%m-%d %H:%M").to_string()), cx)
                                .into_any_element()
                        })
                    }))
                    .into_any_element();
                let actions = h_flex()
                    .gap_0p5()
                    .child(
                        self.small_button(
                            ("context-pin-refresh", ix),
                            ::djg_l10n::t!("重新读取"),
                            move |this, window, cx| this.refresh_pin(&refresh_id, window, cx),
                            cx,
                        )
                        .tooltip(::djg_l10n::t!("读取文件现在的内容，并把它当作新的基准")),
                    )
                    .child(self.small_button(
                        ("context-pin-remove", ix),
                        ::djg_l10n::t!("取消固定"),
                        move |this, window, cx| this.remove_pin(&remove_id, window, cx),
                        cx,
                    ))
                    .into_any_element();
                self.line(row.pin.label(), Some(row.tokens), Some(tags), Some(actions), cx).into_any_element()
            })
            .collect();

        let view_entity = cx.entity();
        let expiry = {
            let this = cx.entity();
            let items: Vec<(String, bool, Pick)> = Expiry::ALL
                .into_iter()
                .map(|expiry| {
                    let this = this.clone();
                    let pick: Pick =
                        std::rc::Rc::new(move |_, cx| this.update(cx, |this, cx| this.set_expiry(expiry, cx)));
                    (expiry.label().to_string(), self.expiry == expiry, pick)
                })
                .collect();
            dropdown("context-pin-expiry", self.expiry.label(), items)
        };
        let pick = {
            let view = view_entity.clone();
            Button::new("context-pin-pick")
                .small()
                .outline()
                .icon(IconName::FolderOpen)
                .label(::djg_l10n::t!("选择文件…"))
                .on_click(move |_, window, cx| view.update(cx, |this, cx| this.pick_file(window, cx)))
        };
        let add = {
            let view = view_entity;
            Button::new("context-pin-add")
                .small()
                .primary()
                .label(::djg_l10n::t!("固定"))
                .on_click(move |_, window, cx| view.update(cx, |this, cx| this.add_pin(window, cx)))
        };
        let full = view.pins.len() >= MAX_PINS;
        card(cx)
            .child(section(
                ::djg_l10n::t!("固定的文件"),
                ::djg_l10n::t!(
                    "固定的文件每次请求都会带上，读的永远是文件现在的内容。适合一直要看着的接口定义和约定。最多 {max} 段，每段不超过 {tokens} token。";
                    max: MAX_PINS,
                    tokens: MAX_PIN_TOKENS
                ),
                div(),
                cx,
            ))
            .child(if rows.is_empty() {
                hint(::djg_l10n::t!("还没有固定的文件。"), cx).into_any_element()
            } else {
                v_flex().children(rows).into_any_element()
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&self.path)))
                            .child(pick),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(note(::djg_l10n::t!("行范围（可不填）"), cx))
                            .child(div().w(px(80.)).child(Input::new(&self.from)))
                            .child(note("–", cx))
                            .child(div().w(px(80.)).child(Input::new(&self.to)))
                            .child(div().flex_1())
                            .child(note(::djg_l10n::t!("有效期"), cx))
                            .child(expiry)
                            .child(add.disabled(full)),
                    )
                    .children(self.pin_error.clone().map(|e| div().text_sm().text_color(cx.theme().danger).child(e))),
            )
            .into_any_element()
    }

    fn rule_row(&self, ix: usize, rule: &Exclusion, cx: &Context<Self>) -> AnyElement {
        let (kind, text) = match rule.kind {
            ExclusionKind::Path => (::djg_l10n::t!("路径"), rule.pattern.clone()),
            ExclusionKind::GlobalInstructions => {
                (::djg_l10n::t!("全局指令"), ::djg_l10n::t!("不带上我自己的全局指令文件").to_string())
            }
            ExclusionKind::Skill => (::djg_l10n::t!("技能"), rule.pattern.clone()),
        };
        let id = rule.id.clone();
        h_flex()
            .gap_2()
            .items_center()
            .min_h(px(28.))
            .child(tag(Tone::Quiet, kind, cx))
            .child(div().flex_1().min_w_0().truncate().child(mono(text, cx)))
            .child(self.small_button(
                ("context-rule-restore", ix),
                ::djg_l10n::t!("恢复"),
                move |this, window, cx| this.restore(&id, window, cx),
                cx,
            ))
            .into_any_element()
    }

    fn rules_card(&self, view: &View, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let rows: Vec<AnyElement> =
            view.rules.exclusions().iter().enumerate().map(|(ix, rule)| self.rule_row(ix, rule, cx)).collect();

        // 项目里还没有被排除的技能，可以直接选一个排除
        let harness = self.model.read(cx).core.harness.clone();
        let skills: Vec<String> = harness
            .skills()
            .map(|catalog| catalog.list(&self.workspace))
            .unwrap_or_default()
            .into_iter()
            .filter(|skill| !view.rules.skill_excluded(&skill.name))
            .map(|skill| skill.name)
            .collect();
        let skill_menu = (!skills.is_empty()).then(|| {
            let items: Vec<(String, bool, Pick)> = skills
                .into_iter()
                .map(|name| {
                    let this = this.clone();
                    let pattern = name.clone();
                    let pick: Pick = std::rc::Rc::new(move |window, cx| {
                        this.update(cx, |this, cx| this.exclude_item(ExclusionKind::Skill, pattern.clone(), window, cx))
                    });
                    (name, false, pick)
                })
                .collect();
            dropdown("context-skill-exclude", ::djg_l10n::t!("排除一个技能"), items)
        });

        let global_file = self.model.read(cx).core.paths.global_instructions();
        let global_excluded = view.rules.global_instructions_excluded();
        let global = (global_file.is_file() || global_excluded).then(|| {
            let this = this.clone();
            Checkbox::new("context-global-excluded")
                .label(::djg_l10n::t!("不带上我自己的全局指令文件（{path}）"; path: kit::tilde(&global_file)))
                .checked(global_excluded)
                .on_change(move |on, window, cx| {
                    let on = *on;
                    this.update(cx, |this, cx| this.set_global_excluded(on, window, cx))
                })
        });

        let add = {
            let this = this.clone();
            Button::new("context-rule-add")
                .small()
                .primary()
                .label(::djg_l10n::t!("排除"))
                .on_click(move |_, window, cx| this.update(cx, |this, cx| this.add_rule(window, cx)))
        };
        card(cx)
            .child(section(
                ::djg_l10n::t!("排除规则"),
                ::djg_l10n::t!(
                    "被排除的路径，模型读不到、搜不到、列不出，也不会被固定或自动带入；已经读进对话的内容，发给模型时换成一句说明。"
                ),
                div(),
                cx,
            ))
            .child(if rows.is_empty() {
                hint(::djg_l10n::t!("还没有排除规则。"), cx).into_any_element()
            } else {
                v_flex().children(rows).into_any_element()
            })
            .child(
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&self.rule)))
                            .child(add),
                    )
                    .children(self.rule_error.clone().map(|e| div().text_sm().text_color(cx.theme().danger).child(e)))
                    .child(note(
                        ::djg_l10n::t!(
                            "不含 / 的写法（secrets、*.pem）在任何一层目录里都算，和 .gitignore 一样；含 / 的写法（/docs/private）从项目文件夹算起。"
                        ),
                        cx,
                    )),
            )
            .children(global)
            .children(skill_menu.map(|menu| h_flex().child(menu)))
            .child(note(
                ::djg_l10n::t!(
                    "排除只管模型看到什么，不是命令沙箱：模型运行的命令仍然可能读到这些文件，要限制命令请用权限和沙箱。"
                ),
                cx,
            ))
            .into_any_element()
    }
}

impl Render for ContextManager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let name = kit::dir_name(&self.workspace);

        let mut banners: Vec<AnyElement> = Vec::new();
        if let Err(e) = &self.project
            && !e.is_empty()
        {
            banners.push(self.banner(Tone::Bad, e.clone(), None, cx).into_any_element());
        }
        let body: AnyElement = match &self.view {
            Err(e) => self
                .banner(
                    Tone::Bad,
                    ::djg_l10n::t!(
                        "读不出这个项目的上下文规则：{e}。为了不让模型读到可能被排除的内容，在读出来之前它不能读取、搜索文件。";
                        e: e.as_str()
                    ),
                    None,
                    cx,
                )
                .into_any_element(),
            Ok(view) => {
                if let Some(Ok(report)) = &view.report {
                    if report.fixed_overflow() {
                        banners.push(
                            self.banner(
                                Tone::Bad,
                                ::djg_l10n::t!(
                                    "系统提示、工具定义加上预留的输出，已经超过了模型的窗口，压缩对话也腾不出地方。请先排除一些指令或技能、取消一些固定的文件，或者换一个窗口更大的模型。"
                                ),
                                None,
                                cx,
                            )
                            .into_any_element(),
                        );
                    }
                    if report.needs_clean_session() {
                        let text = match (report.masked_results > 0, report.summary_exposed) {
                            (true, true) => ::djg_l10n::t!(
                                "这个对话里有 {n} 条工具结果碰过现在被排除的路径，发给模型时已经换成一句说明；更早的内容压缩成了摘要，摘要里可能还留着它们，去不掉。要彻底去掉，请新建一个干净的对话。";
                                n: report.masked_results
                            ),
                            (true, false) => ::djg_l10n::t!(
                                "这个对话里有 {n} 条工具结果碰过现在被排除的路径，发给模型时已经换成一句说明。模型之前的回复里可能还引用过它们；要彻底去掉，请新建一个干净的对话。";
                                n: report.masked_results
                            ),
                            _ => ::djg_l10n::t!(
                                "更早的对话已经压缩成摘要，摘要里可能还留着现在被排除的内容，去不掉。要彻底去掉，请新建一个干净的对话。"
                            )
                            .to_string(),
                        };
                        let view_entity = cx.entity();
                        let button = Button::new("context-clean-session")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("新建干净对话"))
                            .on_click(move |_, window, cx| {
                                view_entity.update(cx, |this, cx| this.new_clean_session(window, cx))
                            })
                            .into_any_element();
                        banners.push(self.banner(Tone::Warn, text, Some(button), cx).into_any_element());
                    }
                    // 项目记忆读不出来时请求照常发出、只是不带记忆：这里说明，免得以为带上了
                    let unreadable = report.entries.iter().find_map(|entry| match (&entry.group, &entry.issue) {
                        (ContextGroup::Memory, Some(PartIssue::Unreadable(reason))) => Some(reason.as_str()),
                        _ => None,
                    });
                    if let Some(reason) = unreadable {
                        banners.push(
                            self.banner(
                                Tone::Warn,
                                ::djg_l10n::t!(
                                    "项目记忆现在读不出来：{reason}。请求照常发出，只是没有带上记忆。";
                                    reason: reason
                                ),
                                None,
                                cx,
                            )
                            .into_any_element(),
                        );
                    }
                }
                v_flex()
                    .gap_4()
                    .child(self.usage_card(view, cx))
                    .child(self.pins_card(view, cx))
                    .child(self.rules_card(view, cx))
                    .into_any_element()
            }
        };

        let model_line = self
            .view
            .as_ref()
            .ok()
            .and_then(|view| view.report.as_ref())
            .and_then(|report| report.as_ref().ok().map(|report| self.model_label(&report.model, cx)));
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
                    .child(div().min_w_0().truncate().text_xs().text_color(muted).child(kit::tilde(&self.workspace)))
                    .children(model_line.map(|label| div().flex_shrink_0().text_xs().text_color(muted).child(label))),
            )
            .child(
                div()
                    .id("context-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(v_flex().gap_4().pr_2().children(banners).child(body)),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("context-close")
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
    use std::path::{Path, PathBuf};

    use djg_core::{ContextGroup, ExclusionKind, PartIssue};
    use djg_plugins::App as Core;
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`，
    // `#[gpui_kit::test]` 展开出来的 `#[test]` 就会无限递归下去
    use super::{ContextManager, Expiry, parse_line};
    use crate::model::Model;
    use crate::testkit::{Rig, boot, draw, open};

    fn write(dir: &Path, name: &str, text: &str) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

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
        write(&dir, "AGENTS.md", "PROJECT RULE: say please\n");
        write(&dir, "src/a.rs", "one\ntwo\nthree\nfour\n");
        write(&dir, "secrets/key.txt", "THE-KEY\n");
        write(
            &dir,
            ".claude/skills/p10-ui-skill/SKILL.md",
            "---\nname: p10-ui-skill\ndescription: A skill\n---\nbody\n",
        );
        let (rig, core) = boot(&[]);
        core.config
            .update(|c| {
                let preset =
                    djg_plugins::config::presets().into_iter().find(|p| p.id == "deepseek").expect("deepseek preset");
                let mut entry = djg_plugins::config::preset_entry(&preset);
                entry.models = vec![djg_plugins::config::guess_model_info("deepseek-v4-flash")];
                c.providers.insert("deepseek".into(), entry);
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
        /// 打开面板；`with_session` 为真时先在这个项目里开一个对话。
        fn dialog(&self, cx: &mut TestAppContext, with_session: bool) -> (AnyWindowHandle, Entity<ContextManager>) {
            let session = with_session.then(|| self.core.harness.new_session(self.dir.clone()).unwrap().id.clone());
            let (model, dir) = (self.model.clone(), self.dir.clone());
            let (window, view) =
                open(cx, move |window, cx| cx.new(|cx| ContextManager::new(model, dir, session, window, cx)));
            cx.run_until_parked();
            draw(cx, window);
            (window, view)
        }

        fn project_id(&self) -> String {
            self.core.workbench.project_for(&self.dir).unwrap()
        }

        fn stored_pins(&self) -> usize {
            self.core.workbench.context_pins(&self.project_id()).unwrap().len()
        }

        fn stored_rules(&self) -> usize {
            self.core.workbench.context_exclusions(&self.project_id()).unwrap().len()
        }

        fn excluded(&self, relative: &str) -> bool {
            self.core.harness.context_rules(&self.dir).unwrap().path_excluded(&self.dir.join(relative))
        }
    }

    fn fill(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<ContextManager>,
        input: fn(&ContextManager) -> &Entity<gpui_kit::component::input::InputState>,
        text: &str,
    ) {
        let text = text.to_string();
        cx.update_window(window, |_, window, cx| {
            let state = input(view.read(cx)).clone();
            state.update(cx, |input, cx| input.set_value(text, window, cx));
        })
        .unwrap();
    }

    fn act(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<ContextManager>,
        f: impl FnOnce(&mut ContextManager, &mut gpui_kit::Window, &mut gpui_kit::Context<ContextManager>),
    ) {
        cx.update_window(window, |_, window, cx| view.update(cx, |this, cx| f(this, window, cx))).unwrap();
        cx.run_until_parked();
        draw(cx, window);
    }

    #[test]
    fn 行号和有效期的写法() {
        assert_eq!(parse_line(""), Ok(None));
        assert_eq!(parse_line("  "), Ok(None));
        assert_eq!(parse_line(" 12 "), Ok(Some(12)));
        for bad in ["0", "-1", "1.5", "abc", "99999999999"] {
            assert!(parse_line(bad).is_err(), "{bad:?}");
        }
        assert_eq!(Expiry::Never.at(1_000), None);
        assert_eq!(Expiry::Hour.at(1_000), Some(1_000 + 3_600_000));
        assert_eq!(Expiry::Week.at(0), Some(7 * 24 * 3_600_000));
    }

    #[gpui_kit::test]
    fn 有对话时估出各项占多少而且各块加起来就是整个系统提示(cx: &mut TestAppContext) {
        let w = world(cx);
        let (_, view) = w.dialog(cx, true);
        view.read_with(cx, |v, _| {
            let view = v.view.as_ref().expect("rules load");
            let report = view.report.as_ref().expect("a session gives a report").as_ref().expect("report is ready");
            let sum: u64 = report.entries.iter().map(|e| e.tokens).sum();
            assert_eq!(sum, report.system_tokens, "the rows add up to the whole system prompt");
            assert!(
                report.entries.iter().any(|e| e.group == ContextGroup::ProjectInstructions && e.label == "AGENTS.md")
            );
            assert!(
                report.entries.iter().any(|e| e.group == ContextGroup::Skills && e.label == "p10-ui-skill"),
                "the project skill is listed"
            );
            assert!(report.tools_tokens > 0 && report.estimated_total() > 0);
            assert!(!report.fixed_overflow() && !report.needs_clean_session());
        });
    }

    #[gpui_kit::test]
    fn 没有对话时也能管理规则只是不估算(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, false);
        view.read_with(cx, |v, _| {
            let view = v.view.as_ref().ok().unwrap();
            assert!(view.report.is_none(), "no session, nothing to estimate");
        });
        fill(cx, window, &view, |v| &v.rule, "secrets/");
        act(cx, window, &view, |this, window, cx| this.add_rule(window, cx));
        assert_eq!(w.stored_rules(), 1);
        assert!(w.excluded("secrets/key.txt"), "effective for the project at once");
        fill(cx, window, &view, |v| &v.path, "src/a.rs");
        act(cx, window, &view, |this, window, cx| this.add_pin(window, cx));
        assert_eq!(w.stored_pins(), 1);
        view.read_with(cx, |v, _| {
            let pins = &v.view.as_ref().ok().unwrap().pins;
            assert_eq!(pins.len(), 1);
            assert!(pins[0].tokens > 0, "the cost of a pin shows even without a session");
        });
    }

    #[gpui_kit::test]
    fn 固定文件_写得不对的保存失败且库里不变(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, true);
        let add = |cx: &mut TestAppContext| act(cx, window, &view, |this, window, cx| this.add_pin(window, cx));
        let error = |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.pin_error.clone());

        add(cx);
        assert!(error(cx).is_some(), "nothing typed");
        fill(cx, window, &view, |v| &v.path, "no/such/file.rs");
        add(cx);
        assert!(error(cx).is_some(), "the file is not there");
        fill(cx, window, &view, |v| &v.path, "src/a.rs");
        fill(cx, window, &view, |v| &v.from, "3");
        add(cx);
        assert!(error(cx).is_some(), "a range needs both ends");
        fill(cx, window, &view, |v| &v.to, "2");
        add(cx);
        assert!(error(cx).is_some(), "start must not be after the end");
        fill(cx, window, &view, |v| &v.from, "abc");
        add(cx);
        assert!(error(cx).is_some());
        fill(cx, window, &view, |v| &v.from, "");
        fill(cx, window, &view, |v| &v.to, "");
        fill(cx, window, &view, |v| &v.path, "../outside.txt");
        add(cx);
        assert!(error(cx).is_some(), "only files inside the project");
        assert_eq!(w.stored_pins(), 0, "every refusal left the store alone");

        // 写对了就固定上，输入框清空，错误消失
        fill(cx, window, &view, |v| &v.path, "src/a.rs");
        fill(cx, window, &view, |v| &v.from, "2");
        fill(cx, window, &view, |v| &v.to, "3");
        add(cx);
        assert_eq!(error(cx), None);
        assert_eq!(w.stored_pins(), 1);
        let stored = w.core.workbench.context_pins(&w.project_id()).unwrap();
        assert_eq!((stored[0].path.as_str(), stored[0].start_line, stored[0].end_line), ("src/a.rs", Some(2), Some(3)));
        view.read_with(cx, |v, cx| {
            assert_eq!(v.path.read(cx).value().to_string(), "", "the form is cleared");
            let report = v.view.as_ref().ok().unwrap().report.as_ref().unwrap().as_ref().unwrap();
            assert!(report.entries.iter().any(|e| e.group == ContextGroup::Pinned), "the pin is part of the request");
        });

        // 同一段不能固定两次
        fill(cx, window, &view, |v| &v.path, "src/a.rs");
        fill(cx, window, &view, |v| &v.from, "2");
        fill(cx, window, &view, |v| &v.to, "3");
        add(cx);
        assert!(error(cx).is_some());
        assert_eq!(w.stored_pins(), 1);
    }

    #[gpui_kit::test]
    fn 被排除的文件不能固定_有效期写进库里(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, true);
        fill(cx, window, &view, |v| &v.rule, "secrets/");
        act(cx, window, &view, |this, window, cx| this.add_rule(window, cx));
        fill(cx, window, &view, |v| &v.path, "secrets/key.txt");
        act(cx, window, &view, |this, window, cx| this.add_pin(window, cx));
        assert!(view.read_with(cx, |v, _| v.pin_error.clone()).is_some(), "an excluded file cannot be pinned");
        assert_eq!(w.stored_pins(), 0);

        act(cx, window, &view, |this, _, cx| this.set_expiry(Expiry::Day, cx));
        fill(cx, window, &view, |v| &v.path, "src/a.rs");
        act(cx, window, &view, |this, window, cx| this.add_pin(window, cx));
        let stored = w.core.workbench.context_pins(&w.project_id()).unwrap();
        let expires = stored[0].expires_at.expect("an expiry was chosen");
        let in_a_day = chrono::Utc::now().timestamp_millis() + 24 * 3_600_000;
        assert!((in_a_day - expires).abs() < 60_000, "about a day from now");
    }

    #[gpui_kit::test]
    fn 重新读取清掉文件已改动的提示_取消固定后不再带上(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, true);
        fill(cx, window, &view, |v| &v.path, "src/a.rs");
        act(cx, window, &view, |this, window, cx| this.add_pin(window, cx));
        let issue =
            |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.view.as_ref().ok().unwrap().pins[0].issue.clone());
        assert_eq!(issue(cx), None);

        write(&w.dir, "src/a.rs", "one\ntwo changed\nthree\nfour\n");
        act(cx, window, &view, |this, _, cx| this.reload(cx));
        assert_eq!(issue(cx), Some(PartIssue::Changed), "the file changed after pinning");

        let id = w.core.workbench.context_pins(&w.project_id()).unwrap()[0].id.clone();
        act(cx, window, &view, |this, window, cx| this.refresh_pin(&id, window, cx));
        assert_eq!(issue(cx), None, "re-reading makes the current content the baseline");
        assert_eq!(w.stored_pins(), 1, "re-reading keeps the pin");

        act(cx, window, &view, |this, window, cx| this.remove_pin(&id, window, cx));
        assert_eq!(w.stored_pins(), 0);
        view.read_with(cx, |v, _| assert!(v.view.as_ref().ok().unwrap().pins.is_empty()));
    }

    #[gpui_kit::test]
    fn 文件没了的固定项能看到原因也能取消(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, true);
        fill(cx, window, &view, |v| &v.path, "src/a.rs");
        act(cx, window, &view, |this, window, cx| this.add_pin(window, cx));
        fs::remove_file(w.dir.join("src/a.rs")).unwrap();
        act(cx, window, &view, |this, _, cx| this.reload(cx));
        view.read_with(cx, |v, _| {
            let row = &v.view.as_ref().ok().unwrap().pins[0];
            assert_eq!((row.issue.clone(), row.tokens), (Some(PartIssue::Missing), 0));
        });
        let id = w.core.workbench.context_pins(&w.project_id()).unwrap()[0].id.clone();
        act(cx, window, &view, |this, window, cx| this.refresh_pin(&id, window, cx));
        assert_eq!(w.stored_pins(), 1, "re-reading a missing file does not drop the pin");
        act(cx, window, &view, |this, window, cx| this.remove_pin(&id, window, cx));
        assert_eq!(w.stored_pins(), 0);
    }

    #[gpui_kit::test]
    fn 排除规则加上恢复_引擎里立刻生效_写不对的不存(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, true);
        assert!(!w.excluded("secrets/key.txt"));

        for bad in ["", "../x", "**", "[unclosed"] {
            fill(cx, window, &view, |v| &v.rule, bad);
            act(cx, window, &view, |this, window, cx| this.add_rule(window, cx));
            assert!(view.read_with(cx, |v, _| v.rule_error.clone()).is_some(), "{bad:?}");
        }
        assert_eq!(w.stored_rules(), 0);

        fill(cx, window, &view, |v| &v.rule, "secrets/");
        act(cx, window, &view, |this, window, cx| this.add_rule(window, cx));
        assert_eq!(view.read_with(cx, |v, _| v.rule_error.clone()), None);
        assert!(w.excluded("secrets/key.txt"), "the engine reads the same rules");
        view.read_with(cx, |v, cx| {
            assert_eq!(v.rule.read(cx).value().to_string(), "", "the input is cleared after adding");
            assert_eq!(v.view.as_ref().ok().unwrap().rules.exclusions().len(), 1);
        });

        let id = w.core.workbench.context_exclusions(&w.project_id()).unwrap()[0].id.clone();
        act(cx, window, &view, |this, window, cx| this.restore(&id, window, cx));
        assert!(!w.excluded("secrets/key.txt"), "restored");
        assert_eq!(w.stored_rules(), 0);
    }

    #[gpui_kit::test]
    fn 项目里的绝对路径换成相对写法_项目之外的不收(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, false);
        let absolute = w.dir.join("secrets").display().to_string();
        fill(cx, window, &view, |v| &v.rule, &absolute);
        act(cx, window, &view, |this, window, cx| this.add_rule(window, cx));
        assert_eq!(view.read_with(cx, |v, _| v.rule_error.clone()), None);
        let stored = w.core.workbench.context_exclusions(&w.project_id()).unwrap();
        assert_eq!(stored.iter().map(|e| e.pattern.as_str()).collect::<Vec<_>>(), ["/secrets"]);
        assert!(w.excluded("secrets/key.txt"), "the same folder, written another way");

        // 项目之外、磁盘上存在的绝对路径：说明原因，不存一条永远不生效的规则
        let outside = w.dir.parent().unwrap().display().to_string();
        fill(cx, window, &view, |v| &v.rule, &outside);
        act(cx, window, &view, |this, window, cx| this.add_rule(window, cx));
        assert!(view.read_with(cx, |v, _| v.rule_error.clone()).is_some());
        assert_eq!(w.stored_rules(), 1);
    }

    #[gpui_kit::test]
    fn 一键排除指令文件技能和全局指令_报告里随即消失(cx: &mut TestAppContext) {
        let w = world(cx);
        write(&w.core.paths.home, "AGENTS.md", "GLOBAL RULE\n");
        let (window, view) = w.dialog(cx, true);
        let groups = |cx: &mut TestAppContext| -> Vec<ContextGroup> {
            view.read_with(cx, |v, _| {
                let report = v.view.as_ref().ok().unwrap().report.as_ref().unwrap().as_ref().unwrap();
                report.entries.iter().map(|e| e.group).collect()
            })
        };
        assert!(groups(cx).contains(&ContextGroup::ProjectInstructions));
        assert!(groups(cx).contains(&ContextGroup::GlobalInstructions));

        act(cx, window, &view, |this, window, cx| {
            this.exclude_item(ExclusionKind::Path, "/AGENTS.md".into(), window, cx)
        });
        assert!(!groups(cx).contains(&ContextGroup::ProjectInstructions));
        assert!(groups(cx).contains(&ContextGroup::GlobalInstructions), "the global file is a separate rule");

        act(cx, window, &view, |this, window, cx| this.set_global_excluded(true, window, cx));
        assert!(!groups(cx).contains(&ContextGroup::GlobalInstructions));
        act(cx, window, &view, |this, window, cx| this.set_global_excluded(false, window, cx));
        assert!(groups(cx).contains(&ContextGroup::GlobalInstructions), "unticking brings it back");

        act(cx, window, &view, |this, window, cx| {
            this.exclude_item(ExclusionKind::Skill, "p10-ui-skill".into(), window, cx)
        });
        view.read_with(cx, |v, _| {
            let report = v.view.as_ref().ok().unwrap().report.as_ref().unwrap().as_ref().unwrap();
            assert!(!report.entries.iter().any(|e| e.label == "p10-ui-skill"));
        });
        assert_eq!(w.stored_rules(), 2, "the path rule and the skill rule are left");
    }

    #[gpui_kit::test]
    fn 对话里有新内容就重新估算(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, true);
        let history = |cx: &mut TestAppContext| -> u64 {
            view.read_with(cx, |v, _| {
                v.view.as_ref().ok().unwrap().report.as_ref().unwrap().as_ref().unwrap().history_tokens
            })
        };
        let before = history(cx);
        let id = view.read_with(cx, |v, _| v.session.clone().unwrap());
        let session = w.core.harness.session(&id).unwrap();
        session.append(djg_core::EventKind::UserMessage {
            parts: vec![djg_core::Part::text("a fairly long question ".repeat(40))],
            injected: false,
            queued_id: None,
            model: None,
        });
        w.model.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        draw(cx, window);
        assert!(history(cx) > before, "the panel follows the conversation without being reopened");
    }

    #[gpui_kit::test]
    fn 规则读不出来时说明原因_不当作没有规则(cx: &mut TestAppContext) {
        let w = world(cx);
        let project = w.project_id();
        w.core
            .workbench
            .write(|tx| {
                tx.execute(
                    "INSERT INTO context_exclusions (exclusion_id, project_id, kind, pattern, created_at) \
                     VALUES ('bad', ?1, 'path', '[unclosed', 1)",
                    [&project],
                )
                .map_err(djg_plugins::workbench::db)?;
                Ok(())
            })
            .unwrap();
        let (_, view) = w.dialog(cx, true);
        view.read_with(cx, |v, _| {
            assert!(v.view.is_err(), "the rules cannot be read, and the panel does not pretend there are none");
        });
        assert!(w.core.harness.context_rules(&w.dir).is_err());
    }

    fn memory_entries(cx: &mut TestAppContext, view: &Entity<ContextManager>) -> Vec<djg_core::ContextEntry> {
        view.read_with(cx, |v, _| {
            let report = v.view.as_ref().ok().unwrap().report.as_ref().unwrap().as_ref().unwrap();
            report.entries.iter().filter(|e| e.group == ContextGroup::Memory).cloned().collect()
        })
    }

    #[gpui_kit::test]
    fn 项目记忆列在用量里_在这里停用之后下一次请求不再带上(cx: &mut TestAppContext) {
        let w = world(cx);
        let project = w.project_id();
        let kept = w.core.workbench.add_memory(&project, djg_core::MemoryKind::Convention, "Use pnpm", None).unwrap();
        w.core.workbench.add_memory(&project, djg_core::MemoryKind::Fact, "Staging is on port 8081", None).unwrap();
        let (window, view) = w.dialog(cx, true);

        let entries = memory_entries(cx, &view);
        assert_eq!(entries.len(), 2, "one row per note");
        assert!(entries.iter().all(|e| e.tokens > 0 && e.issue.is_none()));
        view.read_with(cx, |v, _| {
            let report = v.view.as_ref().ok().unwrap().report.as_ref().unwrap().as_ref().unwrap();
            let sum: u64 = report.entries.iter().map(|e| e.tokens).sum();
            assert_eq!(sum, report.system_tokens, "the rows still add up to the whole system prompt");
        });

        act(cx, window, &view, |this, window, cx| this.disable_memory(&kept.id, window, cx));
        assert_eq!(memory_entries(cx, &view).len(), 1, "the disabled note leaves the request");
        let stored = w.core.workbench.memories(&project).unwrap();
        assert_eq!(stored.len(), 2, "disabling keeps the note");
        assert!(!stored.iter().find(|m| m.id == kept.id).unwrap().enabled);
        let preview = w.core.harness.memory_preview(&w.dir).unwrap().unwrap();
        assert_eq!(preview.sent.len(), 1, "the engine agrees with the panel");
    }

    #[gpui_kit::test]
    fn 超出上限没发送的记忆在用量里有标记_算作零(cx: &mut TestAppContext) {
        let w = world(cx);
        let project = w.project_id();
        for i in 0..32 {
            let text = format!("{i:02} {}", "note about the build and release process. ".repeat(6));
            w.core.workbench.add_memory(&project, djg_core::MemoryKind::Fact, &text, None).unwrap();
        }
        let (_, view) = w.dialog(cx, true);
        let entries = memory_entries(cx, &view);
        let over: Vec<_> = entries.iter().filter(|e| e.issue == Some(PartIssue::OverLimit)).collect();
        let preview = w.core.harness.memory_preview(&w.dir).unwrap().unwrap();
        assert!(!over.is_empty());
        assert_eq!(over.len(), preview.over_limit);
        assert!(over.iter().all(|e| e.tokens == 0), "what is not sent costs nothing");
        assert_eq!(entries.len() - over.len(), preview.sent.len());
    }

    #[gpui_kit::test]
    fn 项目记忆读不出来时请求照常发_用量里说明原因(cx: &mut TestAppContext) {
        let w = world(cx);
        let project = w.project_id();
        w.core
            .workbench
            .write(|tx| {
                tx.execute(
                    "INSERT INTO project_memories (project_id, memory_id, kind, text, revision, enabled, created_at, \
                     updated_at) VALUES (?1, 'odd', 'mystery', 'x', 1, 1, 1, 1)",
                    [&project],
                )
                .map_err(djg_plugins::workbench::db)?;
                Ok(())
            })
            .unwrap();
        let (_, view) = w.dialog(cx, true);
        let entries = memory_entries(cx, &view);
        assert_eq!(entries.len(), 1);
        assert!(matches!(entries[0].issue, Some(PartIssue::Unreadable(_))), "{:?}", entries[0].issue);
        assert_eq!(entries[0].tokens, 0);
        let id = view.read_with(cx, |v, _| v.session.clone().unwrap());
        let session = w.core.harness.session(&id).unwrap();
        assert!(
            w.core
                .harness
                .build_system_prompt(&session.meta(), &djg_core::ModelRef::new("deepseek", "deepseek-v4-flash"))
                .len()
                > 100,
            "the request is still built"
        );
    }

    #[gpui_kit::test]
    fn 新建干净对话回到这个文件夹的新对话(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx, true);
        let id = view.read_with(cx, |v, _| v.session.clone().unwrap());
        w.model.update(cx, |m, cx| {
            m.set_workspace(w.dir.clone(), cx);
            m.select(Some(id.clone()), cx);
        });
        assert_eq!(w.model.read_with(cx, |m, _| m.selected().map(str::to_owned)), Some(id));
        act(cx, window, &view, |this, window, cx| this.new_clean_session(window, cx));
        assert_eq!(
            w.model.read_with(cx, |m, _| m.selected().map(str::to_owned)),
            None,
            "a fresh draft in the same project; the old conversation is untouched"
        );
        assert_eq!(w.core.harness.list_sessions().len(), 1, "no conversation was deleted");
    }
}
