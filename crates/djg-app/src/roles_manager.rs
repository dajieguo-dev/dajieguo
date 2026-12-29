//! 子任务角色：主任务把一件事交给子任务时可以选的「身份」。
//!
//! 内置四个（通用、只读探索、只读审查、测试分析），不能改，可以复制成自己的再改；自己建的存在
//! `config/agent.toml` 的 `[[agent.roles]]` 里（旧版 `config.toml`）。角色只能收紧、不能放宽：它决定子任务拿到什么说明、能用哪些工具、
//! 是不是只读，以及步数、用量、层数的上限，决定不了任何权限。子任务启动时把角色固定成一份快照，
//! 之后改、删角色都不影响它；删掉之后再选这个角色会被拒绝，不会悄悄换成通用角色。
//! 能不能生效的判断（标识、个数、写得对不对）和引擎用的是同一个函数（`check_custom_roles`）。

use std::collections::BTreeSet;

use djg_core::subagent::{
    MAX_ROLE_DEPTH, MAX_ROLE_DESCRIPTION_CHARS, MAX_ROLE_ID_CHARS, MAX_ROLE_INSTRUCTION_CHARS, MAX_ROLE_NAME_CHARS,
    MAX_ROLE_STEPS, MIN_ROLE_BUDGET, check_custom_roles,
};
use djg_core::{
    AgentRole, EXPLORE_ROLE, GENERAL_ROLE, MAX_CUSTOM_ROLES, ModelRef, REVIEW_ROLE, TEST_ANALYSIS_ROLE, ToolKind,
    VERIFIER_ROLE,
};
use djg_plugins::permission::recipient_of;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;

use crate::kit::{self, Pick, Segmented, card, dropdown, hint, mono, note, section, setting_row, tag};
use crate::model::Model;
use crate::modelpicker::ModelPicker;
use crate::prelude::*;
use crate::theme::Tone;

pub fn open(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| RolesManager::new(model, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("子任务角色")))
            .w(px(760.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

/// 设置页里那张卡片上的一句话：内置几个、自己建了几个，有几个没有生效。
pub fn summary(model: &Model) -> String {
    let catalog = model.core.harness.role_catalog();
    let custom = catalog.roles.iter().filter(|role| !role.builtin).count();
    let builtin = catalog.roles.len() - custom;
    match catalog.problems.len() {
        0 => ::djg_l10n::t!("内置 {builtin} 个，自己建的 {custom} 个。"; builtin: builtin, custom: custom),
        n => ::djg_l10n::t!(
            "内置 {builtin} 个，自己建的 {custom} 个，另有 {n} 个写得不对、没有生效。";
            builtin: builtin,
            custom: custom,
            n: n
        ),
    }
}

/// 内置角色在界面上的说明（给用户看的；写给模型的英文说明在引擎里）。
fn builtin_blurb(id: &str) -> &'static str {
    match id {
        GENERAL_ROLE => ::djg_l10n::t!("和主任务有同样的权限：可以读文件、改文件、运行命令。"),
        EXPLORE_ROLE => ::djg_l10n::t!("只读：搜索、读文件、运行只读命令，适合调研一个问题。"),
        REVIEW_ROLE => ::djg_l10n::t!("只读：审查改动，按严重程度报告问题，给出文件和行号。"),
        TEST_ANALYSIS_ROLE => {
            ::djg_l10n::t!("只读：分析测试代码和失败输出，找出缺失、脆弱或写错的测试；它不能运行测试。")
        }
        VERIFIER_ROLE => {
            ::djg_l10n::t!(
                "独立验证：不修改源码，只读取文件并运行构建、测试或检查命令，返回带退出码与输出证据的通过/失败结论。"
            )
        }
        _ => "",
    }
}

const STEP_CHOICES: [u32; 5] = [10, 20, 50, 100, 200];
const BUDGET_CHOICES: [u64; 6] = [20_000, 50_000, 100_000, 200_000, 500_000, 1_000_000];
const DEPTH_CHOICES: [u32; 4] = [0, 1, 2, 3];

/// 下拉里的选项：常用的几档，再加上角色里已经写着的那个值（手改配置文件时可能不在常用档里）。
fn choices<T: Copy + Ord>(presets: &[T], current: Option<T>) -> Vec<T> {
    let mut all: BTreeSet<T> = presets.iter().copied().collect();
    all.extend(current);
    all.into_iter().collect()
}

fn steps_label(steps: Option<u32>) -> String {
    steps.map_or_else(|| ::djg_l10n::t!("跟随全局的步数上限").to_string(), |n| ::djg_l10n::t!("{n} 步"; n: n))
}

fn budget_label(budget: Option<u64>) -> String {
    budget.map_or_else(
        || ::djg_l10n::t!("不另外限制").to_string(),
        |n| ::djg_l10n::t!("{tokens} Token"; tokens: kit::tokens(n)),
    )
}

fn depth_label(depth: Option<u32>) -> String {
    match depth {
        None => ::djg_l10n::t!("跟随全局的层数上限").to_string(),
        Some(0) => ::djg_l10n::t!("不能再派生").to_string(),
        Some(n) => ::djg_l10n::t!("{n} 层"; n: n),
    }
}

/// 把表单里写好的角色放进配置里的列表。`editing` 是改哪一个（位置和标识）；没有就是新增。
/// 返回列表有没有变：什么都没改就不加版本、也不必写盘。列表随时可能被手改过，所以位置对不上时按标识再找一遍。
fn apply_edit(
    roles: &mut Vec<AgentRole>,
    editing: Option<&(usize, String)>,
    mut role: AgentRole,
) -> Result<bool, String> {
    let at = match editing {
        Some((index, id)) => {
            let at = if roles.get(*index).is_some_and(|saved| &saved.id == id) {
                Some(*index)
            } else {
                roles.iter().position(|saved| &saved.id == id)
            };
            let at = at.ok_or_else(|| {
                ::djg_l10n::t!("这个角色已经不在配置里了（可能被改过），请关掉这个窗口重新打开。").to_string()
            })?;
            if roles[at].same_content(&role) {
                return Ok(false);
            }
            role.revision = roles[at].revision + 1;
            roles[at] = role;
            at
        }
        None => {
            roles.push(role);
            roles.len() - 1
        }
    };
    match check_custom_roles(roles).into_iter().nth(at).flatten() {
        Some(reason) => Err(reason),
        None => Ok(true),
    }
}

/// 从配置里的列表删掉一个角色：按位置找，位置对不上就按标识找。
fn apply_delete(roles: &mut Vec<AgentRole>, index: usize, id: &str) -> Result<(), String> {
    let at = if roles.get(index).is_some_and(|saved| saved.id == id) {
        Some(index)
    } else {
        roles.iter().position(|saved| saved.id == id)
    };
    match at {
        Some(at) => {
            roles.remove(at);
            Ok(())
        }
        None => Err(::djg_l10n::t!("这个角色已经不在配置里了。").to_string()),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FormKind {
    New,
    /// 从内置角色或已有的角色复制出一个新的。
    Copy,
    Edit,
}

/// 表单里文字以外的部分。
struct Form {
    kind: FormKind,
    /// 改的是配置里的哪一个（位置和标识）。
    editing: Option<(usize, String)>,
    revision: u32,
    read_only: bool,
    /// `None` 不限制；`Some` 只用这些。
    tools: Option<BTreeSet<String>>,
    /// 是不是指定了偏好的模型；指定了就必须选定一个。
    specify_model: bool,
    preferred: Option<ModelRef>,
    max_steps: Option<u32>,
    budget: Option<u64>,
    max_depth: Option<u32>,
}

impl Form {
    fn from_role(kind: FormKind, editing: Option<(usize, String)>, role: &AgentRole) -> Self {
        Self {
            kind,
            editing,
            revision: role.revision,
            read_only: role.read_only,
            tools: role.tools.as_ref().map(|tools| tools.iter().cloned().collect()),
            specify_model: role.model_preference.is_some(),
            preferred: role.model_preference.clone(),
            max_steps: role.max_steps,
            budget: role.budget,
            max_depth: role.max_depth,
        }
    }
}

pub(crate) struct RolesManager {
    model: Entity<Model>,
    /// 正在写的角色；没有就是在看列表。
    form: Option<Form>,
    id: Entity<InputState>,
    name: Entity<InputState>,
    description: Entity<InputState>,
    instructions: Entity<TextareaState>,
    error: Option<String>,
}

impl RolesManager {
    fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = |cx: &mut Context<Self>, window: &mut Window, placeholder: &'static str| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let id = input(cx, window, ::djg_l10n::t!("例如：security-review"));
        let name = input(cx, window, ::djg_l10n::t!("例如：安全审查"));
        let description = input(cx, window, ::djg_l10n::t!("例如：专门检查改动里的安全问题"));
        let instructions = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(6)
                .placeholder(::djg_l10n::t!("写给子任务的说明，例如：只看认证和权限相关的代码，按严重程度列出问题。"))
        });
        // 输入时刷新字数
        for state in [&id, &name, &description] {
            cx.subscribe(state, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
        }
        cx.subscribe(&instructions, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        Self { model, form: None, id, name, description, instructions, error: None }
    }

    /// 配置里自己建的角色（原样，包括写得不对的）。
    fn custom_roles(&self, cx: &App) -> Vec<AgentRole> {
        self.model.read(cx).core.config.get().agent.roles.clone()
    }

    // ---- 表单 ----

    fn fill(&mut self, role: &AgentRole, id: &str, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.id.update(cx, |input, cx| input.set_value(id.to_string(), window, cx));
        self.name.update(cx, |input, cx| input.set_value(name.to_string(), window, cx));
        self.description.update(cx, |input, cx| input.set_value(role.description.clone(), window, cx));
        self.instructions.update(cx, |input, cx| input.set_value(role.instructions.clone(), window, cx));
        self.error = None;
        cx.notify();
    }

    fn new_role(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let blank = AgentRole::default();
        self.form = Some(Form::from_role(FormKind::New, None, &blank));
        self.fill(&blank, "", "", window, cx);
    }

    /// 复制一个角色（内置的或自己建的）：内容照搬，标识和名字换成新的，从第 1 版开始。
    fn copy_role(&mut self, role: &AgentRole, window: &mut Window, cx: &mut Context<Self>) {
        let taken: BTreeSet<String> =
            self.custom_roles(cx).into_iter().chain(AgentRole::builtins()).map(|r| r.id).collect();
        // 留出 "-copy99" 的位置，标识不会超长
        let stem: String = role.id.chars().take(MAX_ROLE_ID_CHARS - 7).collect();
        let id = (1..)
            .map(|n| if n == 1 { format!("{stem}-copy") } else { format!("{stem}-copy{n}") })
            .find(|id| !taken.contains(id))
            .unwrap_or_default();
        let name: String = ::djg_l10n::t!("{name} 的副本"; name: role.name).chars().take(MAX_ROLE_NAME_CHARS).collect();
        let mut form = Form::from_role(FormKind::Copy, None, role);
        form.revision = 1;
        self.form = Some(form);
        self.fill(role, &id, &name, window, cx);
    }

    fn edit_role(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(role) = self.custom_roles(cx).get(index).cloned() else { return };
        self.form = Some(Form::from_role(FormKind::Edit, Some((index, role.id.clone())), &role));
        self.fill(&role, &role.id, &role.name, window, cx);
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        self.form = None;
        self.error = None;
        cx.notify();
    }

    fn with_form(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Form)) {
        if let Some(form) = &mut self.form {
            change(form);
            self.error = None;
            cx.notify();
        }
    }

    /// 会修改文件的工具的名字：只读角色本来就碰不到它们。
    fn editing_tools(&self, cx: &App) -> BTreeSet<String> {
        let harness = self.model.read(cx).core.harness.clone();
        let tools = harness.child_tools();
        tools.iter().filter(|tool| tool.kind() == ToolKind::Edit).map(|tool| tool.name().to_string()).collect()
    }

    /// 打开只读时，名单里会修改文件的工具一并去掉（名单里留着只会让人误会）。
    fn set_read_only(&mut self, on: bool, cx: &mut Context<Self>) {
        let editing = self.editing_tools(cx);
        self.with_form(cx, |form| {
            form.read_only = on;
            if on && let Some(tools) = &mut form.tools {
                tools.retain(|name| !editing.contains(name));
            }
        });
    }

    /// 切到「只用选中的」时先全选（只读的话不含会修改文件的工具），用户去掉不要的；切回「不限制」就清掉名单。
    fn set_restricted(&mut self, restricted: bool, cx: &mut Context<Self>) {
        let editing = self.editing_tools(cx);
        let all: BTreeSet<String> =
            self.model.read(cx).core.harness.child_tools().iter().map(|tool| tool.name().to_string()).collect();
        self.with_form(cx, |form| {
            form.tools = match (restricted, form.tools.take()) {
                (true, Some(kept)) => Some(kept),
                (true, None) if form.read_only => Some(all.difference(&editing).cloned().collect()),
                (true, None) => Some(all),
                (false, _) => None,
            }
        });
    }

    fn toggle_tool(&mut self, name: &str, on: bool, cx: &mut Context<Self>) {
        self.with_form(cx, |form| {
            if let Some(tools) = &mut form.tools {
                if on {
                    tools.insert(name.to_string());
                } else {
                    tools.remove(name);
                }
            }
        });
    }

    /// 切到「指定模型」时先填上当前对话用的模型，用户再换；切回「沿用」只是不用它，选过的留着。
    fn set_specify_model(&mut self, on: bool, cx: &mut Context<Self>) {
        let current = self.model.read(cx).current_model();
        self.with_form(cx, |form| {
            form.specify_model = on;
            if on && form.preferred.is_none() {
                form.preferred = current;
            }
        });
    }

    fn set_preferred(&mut self, model: ModelRef, cx: &mut Context<Self>) {
        self.with_form(cx, |form| form.preferred = Some(model));
    }

    /// 表单里写的东西做成一个角色，并按存盘的规则检查。
    fn build(&self, cx: &App) -> Result<AgentRole, String> {
        let form = self.form.as_ref().ok_or_else(|| String::from("no form"))?;
        let harness = self.model.read(cx).core.harness.clone();
        // 工具名单按注册顺序存，改选的顺序不同也不算改了内容；已经没有的工具名原样留着
        let known: Vec<String> = harness.child_tools().iter().map(|tool| tool.name().to_string()).collect();
        let editing = if form.read_only { self.editing_tools(cx) } else { BTreeSet::new() };
        let tools = form.tools.as_ref().map(|chosen| {
            let chosen: Vec<&String> = chosen.iter().filter(|name| !editing.contains(*name)).collect();
            let mut ordered: Vec<String> = known.iter().filter(|name| chosen.contains(name)).cloned().collect();
            ordered.extend(chosen.into_iter().filter(|name| !known.contains(*name)).cloned());
            ordered
        });
        let model_preference = match (form.specify_model, &form.preferred) {
            (true, Some(model)) => Some(model.clone()),
            (true, None) => return Err(::djg_l10n::t!("请先选一个模型，或者改成「沿用主任务的模型」。").to_string()),
            (false, _) => None,
        };
        let role = AgentRole {
            id: match &form.editing {
                Some((_, id)) => id.clone(),
                None => self.id.read(cx).value().trim().to_string(),
            },
            name: self.name.read(cx).value().trim().to_string(),
            revision: form.revision,
            description: self.description.read(cx).value().trim().to_string(),
            instructions: self.instructions.read(cx).value().trim_end().to_string(),
            read_only: form.read_only,
            tools,
            max_steps: form.max_steps,
            budget: form.budget,
            max_depth: form.max_depth,
            builtin: false,
            model_preference,
        };
        role.validate()?;
        Ok(role)
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.commit(cx) {
            Ok(changed) => {
                self.form = None;
                self.error = None;
                if changed {
                    kit::ok(window, cx, ::djg_l10n::t!("已保存"));
                    self.model.update(cx, |m, cx| m.config_changed(cx));
                }
                cx.notify();
            }
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
        }
    }

    /// 存进配置文件。返回有没有真的改动。先在现有的列表上试一遍，不行就不碰配置文件；
    /// 真正写的时候再对最新的列表做一遍（配置文件随时可能被手改）。
    fn commit(&self, cx: &App) -> Result<bool, String> {
        let role = self.build(cx)?;
        let editing = self.form.as_ref().and_then(|form| form.editing.clone());
        let mut trial = self.custom_roles(cx);
        if !apply_edit(&mut trial, editing.as_ref(), role.clone())? {
            return Ok(false);
        }
        let config = self.model.read(cx).core.config.clone();
        config
            .update(|c| {
                let mut roles = c.agent.roles.clone();
                let changed = apply_edit(&mut roles, editing.as_ref(), role)?;
                c.agent.roles = roles;
                Ok::<bool, String>(changed)
            })
            .map_err(|e| ::djg_l10n::t!("保存设置失败：{e}"; e: e))?
    }

    fn confirm_delete(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(role) = self.custom_roles(cx).get(index).cloned() else { return };
        let view = cx.entity();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("删除角色「{name}」？"; name: role.name),
            ::djg_l10n::t!(
                "已经在运行的子任务不受影响，历史记录也照常保留。之后再选这个角色会被拒绝，不会悄悄换成通用角色。"
            ),
            ::djg_l10n::t!("删除"),
            true,
            move |window, cx| {
                let (view, id) = (view.clone(), role.id.clone());
                view.update(cx, |this, cx| this.delete(index, &id, window, cx));
            },
        );
    }

    fn delete(&mut self, index: usize, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.remove(index, id, cx) {
            Ok(()) => self.model.update(cx, |m, cx| m.config_changed(cx)),
            Err(e) => kit::fail(window, cx, e),
        }
        cx.notify();
    }

    /// 从配置文件里删掉。和保存一样，先在现有的列表上试一遍，不行就不碰配置文件。
    fn remove(&self, index: usize, id: &str, cx: &App) -> Result<(), String> {
        apply_delete(&mut self.custom_roles(cx), index, id)?;
        let config = self.model.read(cx).core.config.clone();
        config
            .update(|c| {
                let mut roles = c.agent.roles.clone();
                apply_delete(&mut roles, index, id)?;
                c.agent.roles = roles;
                Ok::<(), String>(())
            })
            .map_err(|e| ::djg_l10n::t!("保存设置失败：{e}"; e: e))?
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

    fn intro_card(&self, cx: &Context<Self>) -> AnyElement {
        card(cx)
            .child(section(
                ::djg_l10n::t!("子任务角色"),
                ::djg_l10n::t!(
                    "主任务把一件事交给子任务时，可以选一个角色：它决定子任务拿到什么说明、能用哪些工具、是不是只读，以及步数、用量和层数的上限。"
                ),
                div(),
                cx,
            ))
            .child(note(
                ::djg_l10n::t!(
                    "角色只能收紧、不能放宽：权限模式、沙箱、命令规则和电脑操作都不由角色决定，子任务的权限永远不超过主任务。"
                ),
                cx,
            ))
            .child(note(
                ::djg_l10n::t!(
                    "子任务启动时角色就固定了：之后改了或删了这个角色，已经在跑的子任务不受影响；删掉之后再选它会被拒绝，不会悄悄换成通用角色。"
                ),
                cx,
            ))
            .into_any_element()
    }

    fn builtin_card(&self, cx: &Context<Self>) -> AnyElement {
        let rows: Vec<AnyElement> = AgentRole::builtins()
            .into_iter()
            .enumerate()
            .map(|(ix, role)| {
                let (tone, access) = if role.read_only {
                    (Tone::Info, ::djg_l10n::t!("只读"))
                } else {
                    (Tone::Quiet, ::djg_l10n::t!("可修改"))
                };
                let copy = role.clone();
                v_flex()
                    .gap_1()
                    .py_2()
                    .when(ix > 0, |row| row.border_t_1().border_color(cx.theme().border))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_sm().font_semibold().child(role.name.clone()))
                            .child(mono(role.id.clone(), cx).text_xs().text_color(cx.theme().muted_foreground))
                            .child(tag(tone, access, cx))
                            .child(div().flex_1())
                            .child(self.small_button(
                                ("role-copy-builtin", ix),
                                ::djg_l10n::t!("复制为自己的角色"),
                                move |this, window, cx| this.copy_role(&copy, window, cx),
                                cx,
                            )),
                    )
                    .child(note(builtin_blurb(&role.id), cx))
                    .into_any_element()
            })
            .collect();
        card(cx)
            .child(section(
                ::djg_l10n::t!("内置角色"),
                ::djg_l10n::t!("不能改，也不能删。想要不一样的，复制一份再改。"),
                div(),
                cx,
            ))
            .child(v_flex().children(rows))
            .into_any_element()
    }

    fn custom_row(&self, ix: usize, role: &AgentRole, problem: Option<&String>, cx: &Context<Self>) -> AnyElement {
        let (tone, access) = if role.read_only {
            (Tone::Info, ::djg_l10n::t!("只读"))
        } else {
            (Tone::Quiet, ::djg_l10n::t!("可修改"))
        };
        let mut facts = vec![::djg_l10n::t!("第 {n} 版"; n: role.revision)];
        facts.push(match &role.tools {
            Some(tools) => ::djg_l10n::t!("只用 {n} 个工具"; n: tools.len()),
            None => ::djg_l10n::t!("工具不限制").to_string(),
        });
        if let Some(steps) = role.max_steps {
            facts.push(::djg_l10n::t!("最多 {n} 步"; n: steps));
        }
        if let Some(budget) = role.budget {
            facts.push(::djg_l10n::t!("用量上限 {tokens} Token"; tokens: kit::tokens(budget)));
        }
        match role.max_depth {
            Some(0) => facts.push(::djg_l10n::t!("不能再派生").to_string()),
            Some(depth) => facts.push(::djg_l10n::t!("最多再派生 {n} 层"; n: depth)),
            None => {}
        }
        if let Some(model) = &role.model_preference {
            facts.push(::djg_l10n::t!("偏好 {model}"; model: self.model_label(model, cx)));
        }
        let copy = role.clone();
        let danger = cx.theme().danger;
        v_flex()
            .gap_1()
            .py_2()
            .when(ix > 0, |row| row.border_t_1().border_color(cx.theme().border))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_sm().font_semibold().child(role.name.clone()))
                    .child(mono(role.id.clone(), cx).text_xs().text_color(cx.theme().muted_foreground))
                    .child(tag(tone, access, cx))
                    .children(problem.map(|_| tag(Tone::Bad, ::djg_l10n::t!("没有生效"), cx)))
                    .child(div().flex_1())
                    .child(self.small_button(
                        ("role-copy", ix),
                        ::djg_l10n::t!("复制"),
                        move |this, window, cx| this.copy_role(&copy, window, cx),
                        cx,
                    ))
                    .child(self.small_button(
                        ("role-edit", ix),
                        ::djg_l10n::t!("编辑"),
                        move |this, window, cx| this.edit_role(ix, window, cx),
                        cx,
                    ))
                    .child(self.small_button(
                        ("role-delete", ix),
                        ::djg_l10n::t!("删除"),
                        move |this, window, cx| this.confirm_delete(ix, window, cx),
                        cx,
                    )),
            )
            .when(!role.description.is_empty(), |row| row.child(div().text_sm().child(role.description.clone())))
            .child(note(facts.join(" · "), cx))
            .children(problem.map(|reason| div().text_xs().text_color(danger).child(reason.clone())))
            .into_any_element()
    }

    fn custom_card(&self, cx: &Context<Self>) -> AnyElement {
        let roles = self.custom_roles(cx);
        let checks = check_custom_roles(&roles);
        let rows: Vec<AnyElement> = roles
            .iter()
            .zip(checks.iter())
            .enumerate()
            .map(|(ix, (role, problem))| self.custom_row(ix, role, problem.as_ref(), cx))
            .collect();
        let view = cx.entity();
        let create = Button::new("role-new")
            .small()
            .primary()
            .label(::djg_l10n::t!("新建角色"))
            .on_click(move |_, window, cx| view.update(cx, |this, cx| this.new_role(window, cx)));
        card(cx)
            .child(section(
                ::djg_l10n::t!("自己建的角色（{n}/{max}）"; n: roles.len(), max: MAX_CUSTOM_ROLES),
                ::djg_l10n::t!("存在设置文件的 [[agent.roles]] 里。改动之后，新启动的子任务马上按新的来。"),
                create,
                cx,
            ))
            .child(if rows.is_empty() {
                hint(::djg_l10n::t!("还没有自己建的角色。可以新建一个，也可以复制一个内置角色再改。"), cx)
                    .into_any_element()
            } else {
                v_flex().children(rows).into_any_element()
            })
            .into_any_element()
    }

    /// 这个角色会用到的工具清单：子任务可能用到的，加上角色里已经写着、但现在没有了的。
    fn tool_rows(&self, form: &Form, cx: &Context<Self>) -> AnyElement {
        let Some(chosen) = &form.tools else { return div().into_any_element() };
        let harness = self.model.read(cx).core.harness.clone();
        let mut all: Vec<(String, ToolKind, bool)> =
            harness.child_tools().iter().map(|tool| (tool.name().to_string(), tool.kind(), true)).collect();
        let gone: Vec<String> =
            chosen.iter().filter(|name| !all.iter().any(|(known, ..)| known == *name)).cloned().collect();
        all.extend(gone.into_iter().map(|name| (name, ToolKind::Other, false)));
        let this = cx.entity();
        let boxes: Vec<AnyElement> = all
            .into_iter()
            .enumerate()
            .map(|(ix, (name, kind, exists))| {
                let this = this.clone();
                let target = name.clone();
                let locked = form.read_only && kind == ToolKind::Edit;
                let label = if exists {
                    name.clone()
                } else {
                    ::djg_l10n::t!("{name}（现在没有这个工具）"; name: name)
                };
                div()
                    .w(px(220.))
                    .child(
                        Checkbox::new(("role-tool", ix))
                            .label(label)
                            .checked(chosen.contains(&target) && !locked)
                            .disabled(locked)
                            .on_change(move |on, _, cx| {
                                let (this, target, on) = (this.clone(), target.clone(), *on);
                                this.update(cx, |this, cx| this.toggle_tool(&target, on, cx))
                            }),
                    )
                    .into_any_element()
            })
            .collect();
        v_flex()
            .gap_2()
            .child(h_flex().flex_wrap().gap_x_4().gap_y_1().children(boxes))
            .when(chosen.is_empty(), |list| {
                list.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().warning)
                        .child(::djg_l10n::t!("一个工具都没选：子任务只能凭已有的信息回答，什么也做不了。")),
                )
            })
            .child(note(
                ::djg_l10n::t!(
                    "子任务只能用选中的工具，而且它们还要同时是主任务能用的。电脑操作、向用户提问这类子任务本来就用不了的，不在这里。只读角色用不了会修改文件的工具。"
                ),
                cx,
            ))
            .into_any_element()
    }

    fn limit_pick<T: Copy + Ord + 'static>(
        &self,
        id: &'static str,
        presets: &[T],
        current: Option<T>,
        label: fn(Option<T>) -> String,
        set: fn(&mut Form, Option<T>),
        cx: &Context<Self>,
    ) -> impl IntoElement + use<T> {
        let this = cx.entity();
        let choose = |value: Option<T>| -> Pick {
            let this = this.clone();
            std::rc::Rc::new(move |_, cx| this.update(cx, |this, cx| this.with_form(cx, |form| set(form, value))))
        };
        let mut items = vec![(label(None), current.is_none(), choose(None))];
        for value in choices(presets, current) {
            items.push((label(Some(value)), current == Some(value), choose(Some(value))));
        }
        dropdown(id, label(current), items)
    }

    fn model_pick(&self, form: &Form, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let follow = Segmented::new(
            "role-model-mode",
            [::djg_l10n::t!("沿用主任务的模型"), ::djg_l10n::t!("指定模型")],
            usize::from(form.specify_model),
        )
        .on_select({
            let this = this.clone();
            move |ix, _, cx| {
                let specify = *ix == 1;
                this.update(cx, |this, cx| this.set_specify_model(specify, cx))
            }
        });
        let picker = form.specify_model.then(|| {
            let label = form
                .preferred
                .as_ref()
                .map_or_else(|| ::djg_l10n::t!("选择模型").to_string(), |picked| self.model_label(picked, cx));
            let trigger =
                Button::new("role-model").small().outline().label(label.clone()).tooltip(label).dropdown_caret(true);
            ModelPicker::new("role-model-picker", &self.model, trigger, form.preferred.clone(), move |choice, _, cx| {
                if let Some(choice) = choice {
                    this.update(cx, |this, cx| this.set_preferred(choice, cx));
                }
            })
            .ready_only()
            .anchor(Anchor::TopRight)
        });
        h_flex().gap_2().items_center().child(follow).children(picker).into_any_element()
    }

    /// 偏好的模型会把对话发给谁，选了之后当场说清楚。
    fn model_note(&self, form: &Form, cx: &Context<Self>) -> Option<AnyElement> {
        let preferred = form.preferred.as_ref().filter(|_| form.specify_model)?;
        let m = self.model.read(cx);
        let provider = m.provider(&preferred.provider)?.clone();
        let summary = recipient_of(&provider);
        let allow_cross = m.core.config.get().agent.subagent_allow_cross_provider;
        let text = if allow_cross {
            ::djg_l10n::t!(
                "已开启跨服务商使用：即使主任务用别的服务商，这个角色也会把子任务发往 {name}（{host}）。";
                name: summary.label,
                host: summary.host
            )
        } else {
            ::djg_l10n::t!(
                "只有主任务用的也是 {name}（{host}）这个服务时才会用它；如需跨服务商使用，请在「设置 → 智能体」里开启「允许子任务跨服务商使用模型」，否则会沿用主任务的模型。";
                name: summary.label,
                host: summary.host
            )
        };
        Some(note(text, cx).into_any_element())
    }

    fn form_view(&self, form: &Form, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let title = match form.kind {
            FormKind::New => ::djg_l10n::t!("新建角色"),
            FormKind::Copy => ::djg_l10n::t!("复制为自己的角色"),
            FormKind::Edit => ::djg_l10n::t!("编辑角色"),
        };
        let counter = |used: usize, max: usize| {
            let counter = note(format!("{used}/{max}"), cx);
            if used > max { counter.text_color(cx.theme().danger) } else { counter }
        };
        let id_field = match &form.editing {
            Some((_, id)) => v_flex()
                .gap_1()
                .child(mono(id.clone(), cx))
                .child(note(::djg_l10n::t!("标识创建之后不能改；想换一个，就复制出一个新的。"), cx)),
            None => v_flex().gap_1().child(Input::new(&self.id)).child(note(
                ::djg_l10n::t!(
                    "模型用它来指定角色：小写字母、数字、- 和 _，以字母开头，最长 {n} 个字符。创建之后不能改。";
                    n: MAX_ROLE_ID_CHARS
                ),
                cx,
            )),
        };
        let restricted = Segmented::new(
            "role-tools-mode",
            [::djg_l10n::t!("不限制"), ::djg_l10n::t!("只用选中的")],
            usize::from(form.tools.is_some()),
        )
        .on_select({
            let this = this.clone();
            move |ix, _, cx| {
                let restricted = *ix == 1;
                this.update(cx, |this, cx| this.set_restricted(restricted, cx))
            }
        });
        let submit = {
            let this = this.clone();
            Button::new("role-save")
                .small()
                .primary()
                .label(::djg_l10n::t!("保存"))
                .on_click(move |_, window, cx| this.update(cx, |this, cx| this.save(window, cx)))
        };
        let back = {
            let this = this.clone();
            Button::new("role-cancel")
                .small()
                .ghost()
                .label(::djg_l10n::t!("取消"))
                .on_click(move |_, _, cx| this.update(cx, |this, cx| this.cancel(cx)))
        };
        let description_chars = self.description.read(cx).value().chars().count();
        let instruction_chars = self.instructions.read(cx).value().chars().count();
        let name_chars = self.name.read(cx).value().chars().count();
        v_flex()
            .gap_4()
            .child(card(cx).child(section(
                title,
                match form.kind {
                    FormKind::Edit => ::djg_l10n::t!(
                        "保存之后，新启动的子任务用新的版本；已经在跑的不受影响。内容没改就不会加版本。"
                    ),
                    _ => ::djg_l10n::t!("保存之后，下一次主任务派生子任务时就能选它。"),
                },
                div(),
                cx,
            )))
            .child(
                card(cx)
                    .child(kit::field(::djg_l10n::t!("标识"), id_field))
                    .child(kit::field(
                        ::djg_l10n::t!("名字"),
                        v_flex()
                            .gap_1()
                            .child(Input::new(&self.name))
                            .child(h_flex().justify_end().child(counter(name_chars, MAX_ROLE_NAME_CHARS))),
                    ))
                    .child(kit::field(
                        ::djg_l10n::t!("什么时候该选它"),
                        v_flex()
                            .gap_1()
                            .child(Input::new(&self.description))
                            .child(note(
                                ::djg_l10n::t!("写给主任务的模型看的一句话，它靠这句话决定要不要选这个角色。"),
                                cx,
                            ))
                            .child(h_flex().justify_end().child(counter(
                                description_chars,
                                MAX_ROLE_DESCRIPTION_CHARS,
                            ))),
                    ))
                    .child(kit::field(
                        ::djg_l10n::t!("角色指令"),
                        v_flex()
                            .gap_1()
                            .child(Textarea::new(&self.instructions))
                            .child(note(
                                ::djg_l10n::t!(
                                    "追加到子任务的系统提示里，每次请求都会带上。它只能收紧，不能让子任务多一点权限。请不要写密钥。"
                                ),
                                cx,
                            ))
                            .child(h_flex().justify_end().child(counter(
                                instruction_chars,
                                MAX_ROLE_INSTRUCTION_CHARS,
                            ))),
                    )),
            )
            .child(
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("只读"),
                        ::djg_l10n::t!(
                            "子任务只能看、不能改：规划模式加只读沙箱，它再派生的子任务也一样。"
                        ),
                        Switch::new("role-read-only").checked(form.read_only).on_change({
                            let this = this.clone();
                            move |on, _, cx| {
                                let on = *on;
                                this.update(cx, |this, cx| this.set_read_only(on, cx))
                            }
                        }),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("能用的工具"),
                        ::djg_l10n::t!("不限制就是主任务能用的，子任务都能用。"),
                        restricted,
                        cx,
                    ))
                    .child(self.tool_rows(form, cx))
                    .child(setting_row(
                        ::djg_l10n::t!("偏好的模型"),
                        ::djg_l10n::t!("子任务优先用它。"),
                        self.model_pick(form, cx),
                        cx,
                    ))
                    .children(self.model_note(form, cx))
                    .child(setting_row(
                        ::djg_l10n::t!("单轮最多步数"),
                        ::djg_l10n::t!("不会超过设置里的全局上限（1 到 {n} 步）。"; n: MAX_ROLE_STEPS),
                        self.limit_pick(
                            "role-steps",
                            &STEP_CHOICES,
                            form.max_steps,
                            steps_label,
                            |form, value| form.max_steps = value,
                            cx,
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("用量上限"),
                        ::djg_l10n::t!(
                            "这个子任务（含它再派生的）预计最多用多少 Token；不会超过主任务剩下的额度，最少 {n} Token。";
                            n: kit::tokens(MIN_ROLE_BUDGET)
                        ),
                        self.limit_pick(
                            "role-budget",
                            &BUDGET_CHOICES,
                            form.budget,
                            budget_label,
                            |form, value| form.budget = value,
                            cx,
                        ),
                        cx,
                    ))
                    .child(setting_row(
                        ::djg_l10n::t!("还能往下派生几层"),
                        ::djg_l10n::t!("不会超过设置里的全局层数上限，最多 {n} 层。"; n: MAX_ROLE_DEPTH),
                        self.limit_pick(
                            "role-depth",
                            &DEPTH_CHOICES,
                            form.max_depth,
                            depth_label,
                            |form, value| form.max_depth = value,
                            cx,
                        ),
                        cx,
                    )),
            )
            .children(self.error.clone().map(|e| div().text_sm().text_color(cx.theme().danger).child(e)))
            .child(h_flex().gap_2().justify_end().child(back).child(submit))
            .into_any_element()
    }

    /// 配置里写得不对的角色在列表上标着，这里再汇总一句，免得它们悄悄不生效。
    fn problems_note(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let n = check_custom_roles(&self.custom_roles(cx)).iter().flatten().count();
        (n > 0).then(|| {
            div()
                .text_sm()
                .text_color(cx.theme().danger)
                .child(::djg_l10n::t!("有 {n} 个角色写得不对，没有生效：主任务选它们会被拒绝。"; n: n))
                .into_any_element()
        })
    }
}

impl Render for RolesManager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement = match &self.form {
            Some(form) => self.form_view(form, cx),
            None => v_flex()
                .gap_4()
                .child(self.intro_card(cx))
                .children(self.problems_note(cx))
                .child(self.builtin_card(cx))
                .child(self.custom_card(cx))
                .into_any_element(),
        };
        v_flex()
            .p_4()
            .gap_3()
            .h(px(680.))
            .child(
                div()
                    .id("roles-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(v_flex().gap_4().pr_2().child(body)),
            )
            .child(
                h_flex().justify_end().child(
                    Button::new("roles-close")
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

    use djg_core::subagent::{
        MAX_ROLE_DESCRIPTION_CHARS, MAX_ROLE_ID_CHARS, MAX_ROLE_INSTRUCTION_CHARS, MAX_ROLE_NAME_CHARS,
    };
    use djg_core::{AgentRole, EXPLORE_ROLE, MAX_CUSTOM_ROLES, ModelRef, REVIEW_ROLE};
    use djg_plugins::App as Core;
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{FormKind, RolesManager, apply_delete, apply_edit, summary};
    use crate::model::Model;
    use crate::testkit::{Rig, boot, draw, open};

    fn role(id: &str, name: &str) -> AgentRole {
        AgentRole { id: id.into(), name: name.into(), ..AgentRole::default() }
    }

    fn ids(roles: &[AgentRole]) -> Vec<&str> {
        roles.iter().map(|role| role.id.as_str()).collect()
    }

    struct World {
        _rig: Rig,
        core: Core,
        model: Entity<Model>,
    }

    fn world(cx: &mut TestAppContext) -> World {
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
        World { _rig: rig, core, model }
    }

    impl World {
        fn dialog(&self, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<RolesManager>) {
            let model = self.model.clone();
            let (window, view) = open(cx, move |window, cx| cx.new(|cx| RolesManager::new(model, window, cx)));
            cx.run_until_parked();
            draw(cx, window);
            (window, view)
        }

        /// 配置文件里现在存着的自建角色。
        fn saved(&self) -> Vec<AgentRole> {
            self.core.config.get().agent.roles.clone()
        }

        /// 直接把角色写进配置文件（像用户手改过一样）。
        fn preset(&self, roles: Vec<AgentRole>) {
            self.core.config.update(|c| c.agent.roles = roles).unwrap();
        }

        fn file(&self) -> Vec<u8> {
            fs::read(self.core.paths.config_shard_file("agent.toml")).unwrap_or_default()
        }

        /// 在配置文件末尾加一行手写的注释，返回现在的全部内容。程序重写文件时这行会被冲掉，
        /// 所以「文件原样不动」不只是内容没变，而是真的没有写过。
        fn mark(&self) -> Vec<u8> {
            let path = self.core.paths.config_shard_file("agent.toml");
            let mut text = fs::read(&path).unwrap_or_default();
            text.extend_from_slice(b"\n# a note written by hand\n");
            fs::write(&path, &text).unwrap();
            text
        }

        /// 设置页那张卡片上的那句话。
        fn summary(&self, cx: &mut TestAppContext) -> String {
            self.model.read_with(cx, |m, _| summary(m))
        }

        /// 子任务可能用到的工具。
        fn tool_names(&self) -> Vec<String> {
            self.core.harness.child_tools().iter().map(|tool| tool.name().to_string()).collect()
        }
    }

    fn act(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<RolesManager>,
        f: impl FnOnce(&mut RolesManager, &mut gpui_kit::Window, &mut gpui_kit::Context<RolesManager>),
    ) {
        cx.update_window(window, |_, window, cx| view.update(cx, |this, cx| f(this, window, cx))).unwrap();
        cx.run_until_parked();
        draw(cx, window);
    }

    /// 在表单里填四个文字框：标识、名字、说明、指令。
    fn write(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<RolesManager>,
        (id, name, description, instructions): (&str, &str, &str, &str),
    ) {
        let (id, name, description, instructions) =
            (id.to_string(), name.to_string(), description.to_string(), instructions.to_string());
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |this, cx| {
                this.id.update(cx, |input, cx| input.set_value(id, window, cx));
                this.name.update(cx, |input, cx| input.set_value(name, window, cx));
                this.description.update(cx, |input, cx| input.set_value(description, window, cx));
                this.instructions.update(cx, |input, cx| input.set_value(instructions, window, cx));
            })
        })
        .unwrap();
    }

    fn save(cx: &mut TestAppContext, window: AnyWindowHandle, view: &Entity<RolesManager>) {
        act(cx, window, view, |this, window, cx| this.save(window, cx));
    }

    fn error(cx: &mut TestAppContext, view: &Entity<RolesManager>) -> Option<String> {
        view.read_with(cx, |v, _| v.error.clone())
    }

    fn form_open(cx: &mut TestAppContext, view: &Entity<RolesManager>) -> bool {
        view.read_with(cx, |v, _| v.form.is_some())
    }

    fn texts(cx: &mut TestAppContext, view: &Entity<RolesManager>) -> [String; 4] {
        view.read_with(cx, |v, cx| {
            [
                v.id.read(cx).value().to_string(),
                v.name.read(cx).value().to_string(),
                v.description.read(cx).value().to_string(),
                v.instructions.read(cx).value().to_string(),
            ]
        })
    }

    /// 表单里选中的工具；没有限制就是 `None`。
    fn chosen(cx: &mut TestAppContext, view: &Entity<RolesManager>) -> Option<Vec<String>> {
        view.read_with(cx, |v, _| {
            v.form.as_ref().and_then(|form| form.tools.as_ref().map(|tools| tools.iter().cloned().collect()))
        })
    }

    #[test]
    fn 新增_编辑_改了内容才加版本() {
        let mut roles = Vec::new();
        assert_eq!(apply_edit(&mut roles, None, role("a", "Alpha")), Ok(true));
        assert_eq!(apply_edit(&mut roles, None, role("b", "Beta")), Ok(true));
        assert_eq!(ids(&roles), ["a", "b"]);
        assert_eq!(roles.iter().map(|role| role.revision).collect::<Vec<_>>(), [1, 1]);

        assert_eq!(apply_edit(&mut roles, Some(&(0, "a".into())), role("a", "Alpha 2")), Ok(true));
        assert_eq!((roles[0].name.as_str(), roles[0].revision), ("Alpha 2", 2));
        assert_eq!(roles[1].revision, 1, "the other role is untouched");

        assert_eq!(apply_edit(&mut roles, Some(&(0, "a".into())), role("a", "Alpha 2")), Ok(false), "same content");
        assert_eq!(roles[0].revision, 2, "no new version when nothing changed");

        // 配置文件被手改过、位置对不上：按标识找
        assert_eq!(apply_edit(&mut roles, Some(&(7, "b".into())), role("b", "Beta 2")), Ok(true));
        assert_eq!((roles[1].name.as_str(), roles[1].revision), ("Beta 2", 2));
        assert!(apply_edit(&mut roles, Some(&(0, "gone".into())), role("gone", "Gone")).is_err());
        assert_eq!(ids(&roles), ["a", "b"], "nothing was added for a role that is no longer there");
    }

    #[test]
    fn 存不进去的几种情况() {
        let one = vec![role("a", "Alpha")];
        let fails = |roles: &Vec<AgentRole>, editing: Option<(usize, String)>, new: AgentRole| {
            apply_edit(&mut roles.clone(), editing.as_ref(), new).is_err()
        };
        for builtin in AgentRole::BUILTIN_IDS {
            assert!(fails(&one, None, role(builtin, "Clash")), "{builtin} belongs to a built-in role");
        }
        assert!(fails(&one, None, role("a", "Again")), "taken by a role you made");
        for bad in ["", "Bad", "1st", "-dash", "has space", "é"] {
            assert!(fails(&one, None, role(bad, "Name")), "{bad:?} is not a good id");
        }
        assert!(fails(&one, None, role(&"a".repeat(MAX_ROLE_ID_CHARS + 1), "Name")), "id too long");
        assert!(fails(&one, None, role("fine", "  ")), "no name");
        assert!(fails(&one, Some((0, "a".into())), role("a", "")), "an edit that breaks it");

        let full: Vec<AgentRole> = (0..MAX_CUSTOM_ROLES).map(|n| role(&format!("r{n}"), "R")).collect();
        assert!(fails(&full, None, role("one-more", "More")), "the limit on roles you make");
        assert_eq!(
            apply_edit(&mut full.clone(), Some(&(0, "r0".into())), role("r0", "R2")),
            Ok(true),
            "edits are fine"
        );
    }

    #[test]
    fn 删除按位置找_位置对不上就按标识找() {
        let mut roles = vec![role("a", "A"), role("b", "B"), role("c", "C")];
        assert_eq!(apply_delete(&mut roles, 1, "b"), Ok(()));
        assert_eq!(ids(&roles), ["a", "c"]);
        assert_eq!(apply_delete(&mut roles, 0, "c"), Ok(()), "the position is stale, the id is not");
        assert_eq!(ids(&roles), ["a"]);
        assert!(apply_delete(&mut roles, 0, "gone").is_err());
        assert_eq!(ids(&roles), ["a"], "a role that is not there deletes nothing");
    }

    #[gpui_kit::test]
    fn 新建角色_存进配置文件_引擎马上能选(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        let before = w.summary(cx);
        assert!(w.saved().is_empty() && w.core.harness.role("sec-review").is_none());

        act(cx, window, &view, |this, window, cx| this.new_role(window, cx));
        assert_eq!(view.read_with(cx, |v, _| v.form.as_ref().map(|form| form.kind)), Some(FormKind::New));
        write(
            cx,
            window,
            &view,
            (
                "  sec-review ",
                " Security review ",
                " Checks the security side of a change ",
                "Only look at auth code.\n\n",
            ),
        );
        act(cx, window, &view, |this, _, cx| this.set_read_only(true, cx));
        act(cx, window, &view, |this, _, cx| this.set_restricted(true, cx));
        act(cx, window, &view, |this, _, cx| this.toggle_tool("web_fetch", false, cx));
        save(cx, window, &view);

        assert_eq!(error(cx, &view), None);
        assert!(!form_open(cx, &view), "back to the list");
        let saved = w.saved();
        assert_eq!(saved.len(), 1);
        let role = &saved[0];
        assert_eq!(
            (role.id.as_str(), role.name.as_str(), role.revision, role.read_only, role.builtin),
            ("sec-review", "Security review", 1, true, false)
        );
        assert_eq!(role.description, "Checks the security side of a change", "spaces around are dropped");
        assert_eq!(role.instructions, "Only look at auth code.", "trailing blank lines are dropped");
        let tools = role.tools.clone().expect("only the chosen tools");
        assert!(tools.contains(&"read".to_string()) && tools.contains(&"grep".to_string()));
        assert!(!tools.contains(&"web_fetch".to_string()), "unticked");
        assert!(!tools.contains(&"edit".to_string()), "a read-only role keeps no editing tools in its list");
        assert_eq!(role.model_preference, None);

        // 引擎里马上就有；落盘的是 [[agent.roles]]
        let seen = w.core.harness.role("sec-review").expect("the engine lists it");
        assert_eq!((seen.revision, seen.builtin, seen.read_only), (1, false, true));
        let text = String::from_utf8(w.file()).unwrap();
        assert!(text.contains("[[agent.roles]]") && text.contains("sec-review"), "{text}");
        assert_ne!(w.summary(cx), before, "the settings card counts it");
    }

    #[gpui_kit::test]
    fn 写不对的存不进去_原因写在表单里_配置文件原样不动(cx: &mut TestAppContext) {
        let w = world(cx);
        w.preset(vec![role("keep", "Keep")]);
        let before = w.mark();
        let (window, view) = w.dialog(cx);
        act(cx, window, &view, |this, window, cx| this.new_role(window, cx));

        let cases: Vec<(&str, [String; 4])> = vec![
            ("no id", ["", "Name", "", ""].map(String::from)),
            ("capital letters", ["Bad", "Name", "", ""].map(String::from)),
            ("starts with a digit", ["1st", "Name", "", ""].map(String::from)),
            ("starts with a dash", ["-x", "Name", "", ""].map(String::from)),
            ("a space inside", ["has space", "Name", "", ""].map(String::from)),
            ("not ascii", ["é", "Name", "", ""].map(String::from)),
            ("id too long", ["a".repeat(MAX_ROLE_ID_CHARS + 1), "Name".into(), String::new(), String::new()]),
            ("general is built in", ["general", "Name", "", ""].map(String::from)),
            ("explore is built in", [EXPLORE_ROLE, "Name", "", ""].map(String::from)),
            ("taken by a role you made", ["keep", "Name", "", ""].map(String::from)),
            ("no name", ["fine", "   ", "", ""].map(String::from)),
            ("name too long", ["fine".into(), "x".repeat(MAX_ROLE_NAME_CHARS + 1), String::new(), String::new()]),
            (
                "description too long",
                ["fine".into(), "Name".into(), "d".repeat(MAX_ROLE_DESCRIPTION_CHARS + 1), String::new()],
            ),
            (
                "instructions too long",
                ["fine".into(), "Name".into(), String::new(), "i".repeat(MAX_ROLE_INSTRUCTION_CHARS + 1)],
            ),
        ];
        for (why, [id, name, description, instructions]) in cases {
            write(cx, window, &view, (&id, &name, &description, &instructions));
            save(cx, window, &view);
            assert!(error(cx, &view).is_some_and(|e| !e.is_empty()), "{why}: the reason is written in the form");
            assert!(form_open(cx, &view), "{why}: the form stays open");
            assert_eq!(w.file(), before, "{why}: agent.toml is not touched");
            assert_eq!(ids(&w.saved()), ["keep"], "{why}");
            assert_eq!(texts(cx, &view), [id, name, description, instructions], "{why}: what was typed stays");
        }

        write(cx, window, &view, ("fine", "Fine", "", ""));
        save(cx, window, &view);
        assert_eq!((error(cx, &view), form_open(cx, &view)), (None, false), "a good role clears the error");
        assert_eq!(ids(&w.saved()), ["keep", "fine"]);
    }

    #[gpui_kit::test]
    fn 自建角色最多二十个(cx: &mut TestAppContext) {
        let w = world(cx);
        w.preset((0..MAX_CUSTOM_ROLES).map(|n| role(&format!("r{n}"), "R")).collect());
        let before = w.mark();
        let (window, view) = w.dialog(cx);
        act(cx, window, &view, |this, window, cx| this.new_role(window, cx));
        write(cx, window, &view, ("one-more", "More", "", ""));
        save(cx, window, &view);
        assert!(error(cx, &view).is_some(), "the 21st is refused");
        assert_eq!((w.saved().len(), w.file()), (MAX_CUSTOM_ROLES, before));

        act(cx, window, &view, |this, window, cx| this.delete(0, "r0", window, cx));
        save(cx, window, &view);
        assert_eq!(error(cx, &view), None, "there is room again");
        let saved = w.saved();
        assert_eq!((saved.len(), saved.last().map(|r| r.id.as_str())), (MAX_CUSTOM_ROLES, Some("one-more")));
    }

    #[gpui_kit::test]
    fn 改了内容才加版本_没改不加_标识改不了(cx: &mut TestAppContext) {
        let w = world(cx);
        w.preset(vec![role("a", "Alpha"), role("b", "Beta")]);
        let (window, view) = w.dialog(cx);

        // 什么都不改就保存：不加版本，配置文件也不重写
        act(cx, window, &view, |this, window, cx| this.edit_role(1, window, cx));
        view.read_with(cx, |v, _| {
            let form = v.form.as_ref().unwrap();
            assert_eq!((form.kind, form.editing.clone(), form.revision), (FormKind::Edit, Some((1, "b".into())), 1));
        });
        assert_eq!(texts(cx, &view), ["b", "Beta", "", ""].map(String::from), "the form starts from the saved role");
        let before = w.mark();
        save(cx, window, &view);
        assert_eq!((error(cx, &view), form_open(cx, &view)), (None, false));
        assert_eq!(w.file(), before, "nothing changed, so nothing is written");

        // 改了名字：版本加一；输入框里的标识不起作用
        act(cx, window, &view, |this, window, cx| this.edit_role(1, window, cx));
        write(cx, window, &view, ("zzz", "Beta 2", "", ""));
        save(cx, window, &view);
        let saved = w.saved();
        assert_eq!(ids(&saved), ["a", "b"], "the id cannot be changed");
        assert_eq!((saved[1].name.as_str(), saved[1].revision, saved[0].revision), ("Beta 2", 2, 1));
        assert_eq!(w.core.harness.role("b").map(|r| r.revision), Some(2), "the engine uses the new version");
        assert!(w.core.harness.role("zzz").is_none());

        // 再改一次
        act(cx, window, &view, |this, window, cx| this.edit_role(1, window, cx));
        write(cx, window, &view, ("b", "Beta 2", "now with a blurb", ""));
        save(cx, window, &view);
        assert_eq!(w.saved()[1].revision, 3);

        // 工具名单只是换了排的先后，不算改
        w.preset(vec![AgentRole { tools: Some(vec!["read".into(), "grep".into()]), ..role("c", "Gamma") }]);
        act(cx, window, &view, |this, window, cx| this.edit_role(0, window, cx));
        let before = w.mark();
        save(cx, window, &view);
        assert_eq!(w.file(), before, "opening and saving an unchanged role writes nothing");
        assert_eq!(w.saved()[0].revision, 1);
    }

    #[gpui_kit::test]
    fn 复制内置角色_内容照搬_标识不重复_名字不超长(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        let review = AgentRole::builtin(REVIEW_ROLE).unwrap();
        let copy_id = format!("{REVIEW_ROLE}-copy");

        act(cx, window, &view, |this, window, cx| this.copy_role(&review, window, cx));
        view.read_with(cx, |v, _| {
            let form = v.form.as_ref().unwrap();
            assert_eq!(
                (form.kind, form.editing.clone(), form.revision, form.read_only),
                (FormKind::Copy, None, 1, true)
            );
        });
        let [id, name, description, instructions] = texts(cx, &view);
        assert_eq!((id.as_str(), description.as_str()), (copy_id.as_str(), review.description.as_str()));
        assert_eq!(instructions, review.instructions);
        assert!(!name.is_empty() && name.chars().count() <= MAX_ROLE_NAME_CHARS);
        save(cx, window, &view);
        let saved = w.saved();
        assert_eq!(saved.len(), 1);
        assert_eq!(
            (saved[0].id.as_str(), saved[0].read_only, saved[0].revision, saved[0].builtin),
            (copy_id.as_str(), true, 1, false)
        );
        assert_eq!((&saved[0].description, &saved[0].instructions), (&review.description, &review.instructions));

        // 再复制：标识避开已有的；复制自己建的也一样
        act(cx, window, &view, |this, window, cx| this.copy_role(&review, window, cx));
        assert_eq!(texts(cx, &view)[0], format!("{copy_id}2"));
        let mine = saved[0].clone();
        act(cx, window, &view, |this, window, cx| this.copy_role(&mine, window, cx));
        assert_eq!(texts(cx, &view)[0], format!("{copy_id}-copy"));
        assert_eq!(w.core.harness.role(REVIEW_ROLE), Some(review), "the built-in role is untouched");

        // 标识和名字都写满了也复制得出来
        let (long_id, long_name) = ("a".repeat(MAX_ROLE_ID_CHARS), "n".repeat(MAX_ROLE_NAME_CHARS));
        w.preset(vec![role(&long_id, &long_name)]);
        for _ in 0..12 {
            let source = w.saved()[0].clone();
            act(cx, window, &view, |this, window, cx| this.copy_role(&source, window, cx));
            save(cx, window, &view);
            assert_eq!(error(cx, &view), None, "{}", w.saved().len());
        }
        let saved = w.saved();
        assert_eq!(saved.len(), 13);
        let mut all: Vec<_> = ids(&saved);
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 13, "every copy has its own id");
    }

    #[gpui_kit::test]
    fn 删除角色_按位置或标识找_引擎里就没有了(cx: &mut TestAppContext) {
        let w = world(cx);
        w.preset(vec![role("a", "A"), role("b", "B"), role("c", "C")]);
        let (window, view) = w.dialog(cx);

        // 点删除先要确认，确认之前什么都不会少
        act(cx, window, &view, |this, window, cx| this.confirm_delete(1, window, cx));
        assert_eq!(ids(&w.saved()), ["a", "b", "c"]);

        act(cx, window, &view, |this, window, cx| this.delete(1, "b", window, cx));
        assert_eq!(ids(&w.saved()), ["a", "c"]);
        assert!(w.core.harness.role("b").is_none() && w.core.harness.role("a").is_some());
        act(cx, window, &view, |this, window, cx| this.delete(0, "c", window, cx));
        assert_eq!(ids(&w.saved()), ["a"], "the position was stale, the id found it");

        let before = w.mark();
        act(cx, window, &view, |this, window, cx| this.delete(0, "gone", window, cx));
        assert_eq!((ids(&w.saved()), w.file()), (vec!["a"], before), "a role that is not there deletes nothing");
    }

    #[gpui_kit::test]
    fn 工具名单_只列子任务能碰到的_只读时去掉会修改文件的(cx: &mut TestAppContext) {
        let w = world(cx);
        let names = w.tool_names();
        for never in ["computer", "ask_user_question", "exit_plan_mode", "propose_memory"] {
            assert!(!names.iter().any(|name| name == never), "a sub-task can never use {never}");
        }
        for always in ["read", "grep", "edit", "write", "bash"] {
            assert!(names.iter().any(|name| name == always), "{always}");
        }
        let mut all = names.clone();
        all.sort();

        let (window, view) = w.dialog(cx);
        act(cx, window, &view, |this, window, cx| this.new_role(window, cx));
        assert_eq!(chosen(cx, &view), None, "no restriction by default");
        act(cx, window, &view, |this, _, cx| this.set_restricted(true, cx));
        assert_eq!(chosen(cx, &view), Some(all.clone()), "starts from everything");
        act(cx, window, &view, |this, _, cx| this.toggle_tool("bash", false, cx));
        let without_bash = chosen(cx, &view).unwrap();
        assert!(!without_bash.iter().any(|name| name == "bash") && without_bash.len() == all.len() - 1);

        act(cx, window, &view, |this, _, cx| this.set_read_only(true, cx));
        let read_only = chosen(cx, &view).unwrap();
        assert!(!read_only.iter().any(|name| name == "edit" || name == "write"), "editing tools are dropped");
        assert!(read_only.iter().any(|name| name == "read") && !read_only.iter().any(|name| name == "bash"));
        act(cx, window, &view, |this, _, cx| this.set_read_only(false, cx));
        assert_eq!(chosen(cx, &view), Some(read_only), "turning read-only off does not tick them again");
        act(cx, window, &view, |this, _, cx| this.toggle_tool("edit", true, cx));
        assert!(chosen(cx, &view).unwrap().iter().any(|name| name == "edit"));

        act(cx, window, &view, |this, _, cx| this.set_restricted(false, cx));
        assert_eq!(chosen(cx, &view), None, "back to no restriction");
        act(cx, window, &view, |this, _, cx| this.set_restricted(true, cx));
        assert_eq!(chosen(cx, &view), Some(all), "and restricting again starts from everything");

        // 先选只读、再限制工具：一开始的名单里就没有会修改文件的工具
        act(cx, window, &view, |this, _, cx| this.set_restricted(false, cx));
        act(cx, window, &view, |this, _, cx| this.set_read_only(true, cx));
        act(cx, window, &view, |this, _, cx| this.set_restricted(true, cx));
        let read_only = chosen(cx, &view).unwrap();
        assert!(
            !read_only.iter().any(|name| name == "edit" || name == "write")
                && read_only.iter().any(|name| name == "bash")
        );

        // 手改配置文件时在只读角色的名单里写了会修改文件的工具：它们本来就用不了，保存时整理掉
        w.preset(vec![AgentRole {
            read_only: true,
            tools: Some(vec!["read".into(), "edit".into()]),
            ..role("ro", "Ro")
        }]);
        act(cx, window, &view, |this, window, cx| this.edit_role(0, window, cx));
        save(cx, window, &view);
        let saved = w.saved();
        assert_eq!((saved[0].tools.clone(), saved[0].revision), (Some(vec!["read".to_string()]), 2));
    }

    #[gpui_kit::test]
    fn 偏好的模型_指定了就必须选定_可以改回沿用(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        act(cx, window, &view, |this, window, cx| this.new_role(window, cx));
        write(cx, window, &view, ("modeled", "Modeled", "", ""));

        act(cx, window, &view, |this, _, cx| {
            this.set_specify_model(true, cx);
            this.with_form(cx, |form| form.preferred = None);
        });
        save(cx, window, &view);
        assert!(error(cx, &view).is_some(), "naming a model means picking one");
        assert!(w.saved().is_empty());

        let pick = ModelRef::new("deepseek", "deepseek-v4-flash");
        let chosen_model = pick.clone();
        act(cx, window, &view, |this, _, cx| this.set_preferred(chosen_model, cx));
        assert_eq!(error(cx, &view), None, "picking clears the complaint");
        save(cx, window, &view);
        assert_eq!(w.saved()[0].model_preference, Some(pick.clone()));
        assert_eq!(w.core.harness.role("modeled").and_then(|r| r.model_preference), Some(pick.clone()));

        // 改回沿用：版本加一，偏好清掉；再打开时选过的模型还在表单里，只是没用上
        act(cx, window, &view, |this, window, cx| this.edit_role(0, window, cx));
        view.read_with(cx, |v, _| {
            let form = v.form.as_ref().unwrap();
            assert_eq!((form.specify_model, form.preferred.clone()), (true, Some(pick.clone())));
        });
        act(cx, window, &view, |this, _, cx| this.set_specify_model(false, cx));
        save(cx, window, &view);
        let saved = w.saved();
        assert_eq!((saved[0].model_preference.clone(), saved[0].revision), (None, 2));
    }

    #[gpui_kit::test]
    fn 手改成不对的角色_列表里标出来_引擎不收它_可以删掉(cx: &mut TestAppContext) {
        let w = world(cx);
        w.preset(vec![role("good", "Good"), role("Bad Id", "Broken"), role(EXPLORE_ROLE, "Clash")]);
        let catalog = w.core.harness.role_catalog();
        assert_eq!(catalog.problems.len(), 2);
        assert!(w.core.harness.role("good").is_some());
        assert!(w.core.harness.role(EXPLORE_ROLE).is_some_and(|r| r.builtin), "a clash never replaces a built-in role");
        let with_problems = w.summary(cx);

        let (window, view) = w.dialog(cx);
        // 编辑写错的那个：标识改不了，所以存不进去，原因写在表单里
        let before = w.mark();
        act(cx, window, &view, |this, window, cx| this.edit_role(1, window, cx));
        save(cx, window, &view);
        assert!(error(cx, &view).is_some() && form_open(cx, &view));
        assert_eq!(w.file(), before);
        act(cx, window, &view, |this, _, cx| this.cancel(cx));
        assert_eq!((error(cx, &view), form_open(cx, &view)), (None, false), "cancel closes the form");

        act(cx, window, &view, |this, window, cx| this.delete(2, EXPLORE_ROLE, window, cx));
        act(cx, window, &view, |this, window, cx| this.delete(1, "Bad Id", window, cx));
        assert_eq!(ids(&w.saved()), ["good"]);
        assert!(w.core.harness.role_catalog().problems.is_empty());
        assert_ne!(w.summary(cx), with_problems, "the settings card no longer reports problems");
    }

    #[gpui_kit::test]
    fn 列表和表单都能画出来_不寻常的取值照常显示(cx: &mut TestAppContext) {
        let w = world(cx);
        let odd = AgentRole {
            description: "Something".into(),
            instructions: "Do the thing.".into(),
            read_only: true,
            tools: Some(vec!["read".into(), "gone_tool".into()]),
            max_steps: Some(33),
            budget: Some(77_000),
            max_depth: Some(0),
            model_preference: Some(ModelRef::new("deepseek", "deepseek-v4-flash")),
            ..role("odd", "Odd one")
        };
        w.preset(vec![odd.clone(), role("Bad", "Broken")]);
        let (window, view) = w.dialog(cx);

        act(cx, window, &view, |this, window, cx| this.edit_role(0, window, cx));
        assert_eq!(
            chosen(cx, &view),
            Some(vec!["gone_tool".to_string(), "read".to_string()]),
            "a tool that no longer exists stays in the list until the user unticks it"
        );
        let before = w.mark();
        save(cx, window, &view);
        assert_eq!((error(cx, &view), w.file()), (None, before), "saving without changes keeps every value as it was");
        assert_eq!(w.saved()[0], odd);

        act(cx, window, &view, |this, window, cx| this.new_role(window, cx));
        act(cx, window, &view, |this, _, cx| this.set_restricted(true, cx));
        act(cx, window, &view, |this, _, cx| this.toggle_tool("read", false, cx));
        act(cx, window, &view, |this, _, cx| this.set_specify_model(true, cx));
        let explore = AgentRole::builtin(EXPLORE_ROLE).unwrap();
        act(cx, window, &view, |this, window, cx| this.copy_role(&explore, window, cx));
        act(cx, window, &view, |this, _, cx| this.cancel(cx));
        assert!(!form_open(cx, &view));
    }
}
