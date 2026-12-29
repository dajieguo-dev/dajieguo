//! 工作流模板（方案 P05）：检查组的「配方」。
//!
//! 设置 → 定时任务 → 「工作流模板…」打开这个窗口：看内置的和自己的模板，用模板建检查组，新建、编辑、复制、导出、
//! 导入、删除。模板只有「参数 + 步骤」两部分，步骤只有检查、汇总、人工确认三种，里面放不下路径、权限、命令、模型
//! 和密钥；建检查组时由你重新选项目，建出来的任务一律是停用的断网只读检查，看过设置再启用。模板之后改了、删了，
//! 已经建好的检查组不受影响。规则（校验、展开、版本）在 `djg_core::template` 和 `djg_plugins::templates`，
//! 这里只管长什么样、怎么点。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use chrono::NaiveTime;
use djg_core::capability::{CapabilitySummary, RecipientSummary};
use djg_core::template::{Bindings, Expansion, ParamType, Parameter, PlannedCheck, Problem, WorkflowTemplate};
use djg_core::{PermissionMode, SandboxMode};
use djg_plugins::permission::{PolicyEnv, recipient_of};
use djg_plugins::scheduler::run_reservation;
use djg_plugins::templates::{Entry, MAX_CUSTOM, TemplateStore, blank_template};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;

use crate::kit::{self, Pick, card, dropdown, field, hint, mono, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::schedules::parse_time;
use crate::theme::Tone;

/// 导入时读文件的上限：模板是几 KB 的文字，太大的一定不是模板。
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// 一次最多列出几条问题，多的写「还有 N 条」。
const MAX_PROBLEMS_SHOWN: usize = 8;

pub fn open(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| TemplatesView::new(model, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("工作流模板")))
            .w(px(780.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

/// 模板的流程，写成一行：「2 项检查 → 汇总 → 人工确认」。
fn flow(template: &WorkflowTemplate) -> String {
    let mut parts = vec![::djg_l10n::t!("{n} 项检查"; n: template.checks().count())];
    parts.push(::djg_l10n::t!("汇总").to_owned());
    if template.confirm_message().is_some() {
        parts.push(::djg_l10n::t!("人工确认").to_owned());
    }
    parts.join(" → ")
}

fn parameter_list(template: &WorkflowTemplate) -> String {
    if template.parameters.is_empty() {
        return ::djg_l10n::t!("没有参数").to_owned();
    }
    template
        .parameters
        .iter()
        .map(|param| ::djg_l10n::t!("{label}（{kind}）"; label: param.label.clone(), kind: param.kind.label()))
        .collect::<Vec<_>>()
        .join(::djg_l10n::t!("、"))
}

fn field_list(template: &WorkflowTemplate) -> String {
    template.output_fields.iter().map(|field| field.label()).collect::<Vec<_>>().join(::djg_l10n::t!("、"))
}

/// 模板的一段概要：名字、说明、参数、流程、报告里多显示什么。
fn describe(template: &WorkflowTemplate, cx: &App) -> Div {
    v_flex()
        .gap_1()
        .child(div().text_sm().font_semibold().child(template.name.clone()))
        .when(!template.description.is_empty(), |col| col.child(hint(template.description.clone(), cx)))
        .child(note(::djg_l10n::t!("参数：{list}"; list: parameter_list(template)), cx))
        .child(note(::djg_l10n::t!("步骤：{flow}"; flow: flow(template)), cx))
        .when(!template.output_fields.is_empty(), |col| {
            col.child(note(::djg_l10n::t!("报告里每个项目多显示：{list}"; list: field_list(template)), cx))
        })
}

/// 一串问题，一条一行；太多就折起来。
fn problems_view(problems: &[Problem], cx: &App) -> Div {
    let warn = cx.theme().warning;
    let hidden = problems.len().saturating_sub(MAX_PROBLEMS_SHOWN);
    v_flex()
        .gap_0p5()
        .children(
            problems
                .iter()
                .take(MAX_PROBLEMS_SHOWN)
                .map(|problem| div().text_xs().text_color(warn).child(format!("• {problem}"))),
        )
        .when(hidden > 0, |col| col.child(note(::djg_l10n::t!("……还有 {n} 条"; n: hidden), cx)))
}

/// 这个项目里跑的检查会把内容发给谁。项目的首选模型有问题就把问题原样说出来，不悄悄换成别的。
fn recipient_of_project(m: &Model, folder: &str) -> Result<RecipientSummary, String> {
    let start = m.core.harness.starting_model(Path::new(folder)).map_err(|problem| problem.to_string())?;
    let model = start.model.ok_or_else(|| ::djg_l10n::t!("还没有选模型，这个检查运行不起来。").to_string())?;
    let provider = m
        .provider(&model.provider)
        .ok_or_else(|| ::djg_l10n::t!("找不到模型服务「{id}」。"; id: model.provider.clone()))?;
    Ok(recipient_of(provider))
}

/// 一项检查的用量：自己设了上限、从每日预算里预留一份，或者没有限制。
fn budget_text(m: &Model, check: &PlannedCheck) -> String {
    match (check.token_budget, m.core.config.get().schedule.daily_token_budget) {
        (Some(n), _) => ::djg_l10n::t!("这一项最多用约 {tokens} Token"; tokens: kit::tokens(n)),
        (None, Some(limit)) => ::djg_l10n::t!(
            "没有单独的用量上限，每次运行从每日预算里预留 {tokens} Token";
            tokens: kit::tokens(run_reservation(limit))
        ),
        (None, None) => ::djg_l10n::t!("没有单独的用量上限，也没有设每日预算（可以在「定时任务」页里设）。").to_owned(),
    }
}

/// 按「断网只读、无人值守」解释这些检查实际能做什么，和它们运行时用的是同一套判断。
fn capability_of(m: &Model, folder: &str) -> CapabilitySummary {
    let env = PolicyEnv::draft(
        PermissionMode::Plan,
        SandboxMode::ReadOnly,
        std::path::PathBuf::from(folder),
        true,
        false,
        m.core.harness.sandbox().available(),
    );
    m.core.permissions.summarize(&env, recipient_of_project(m, folder).unwrap_or_default())
}

enum Mode {
    List,
    /// 新建（`None`）或编辑自己的某个模板（`Some(标识)`）：一份 JSON 文本。
    Edit {
        editing: Option<String>,
    },
    Import,
    Use(Box<UseForm>),
}

/// 「用模板建检查组」的表单：参数怎么填、检查组叫什么、每天几点。
struct UseForm {
    template: WorkflowTemplate,
    /// 项目参数选的文件夹、选项参数选的选项。
    picked: BTreeMap<String, String>,
    /// 日期、文本参数的输入框。
    inputs: BTreeMap<String, Entity<InputState>>,
    name: Entity<InputState>,
    time: Entity<InputState>,
}

impl UseForm {
    fn bindings(&self, cx: &App) -> Bindings {
        let mut bindings: Bindings = self.picked.clone();
        for (id, input) in &self.inputs {
            bindings.insert(id.clone(), input.read(cx).value().trim().to_owned());
        }
        bindings
    }

    fn group_name(&self, cx: &App) -> String {
        self.name.read(cx).value().trim().to_owned()
    }
}

pub(crate) struct TemplatesView {
    model: Entity<Model>,
    mode: Mode,
    /// 模式切换代次：防止文件/目录选择框在切换模式或模板后发生跨模式回写。
    mode_gen: u64,
    /// 编辑和导入共用的文本框。
    json: Entity<TextareaState>,
    /// 保存、导入时被模板库拒绝的原因（和文本框里实时检查出的问题分开）。
    refused: Vec<Problem>,
}

impl TemplatesView {
    fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let json = cx
            .new(|cx| TextareaState::new(window, cx).rows(18).placeholder(::djg_l10n::t!("把模板的 JSON 粘贴到这里")));
        cx.subscribe(&json, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.refused.clear();
                cx.notify();
            }
        })
        .detach();
        Self { model, mode: Mode::List, mode_gen: 0, json, refused: Vec::new() }
    }

    fn store(&self, cx: &App) -> Arc<TemplateStore> {
        self.model.read(cx).core.templates.clone()
    }

    fn back(&mut self, cx: &mut Context<Self>) {
        self.mode_gen += 1;
        self.mode = Mode::List;
        self.refused.clear();
        cx.notify();
    }

    fn set_json(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.json.update(cx, |input, cx| input.set_value(text, window, cx));
        self.refused.clear();
    }

    /// 文本框里现在的内容能不能成为一个模板（和导入、保存用同一个校验）。
    fn parsed(&self, cx: &App) -> Result<WorkflowTemplate, Vec<Problem>> {
        WorkflowTemplate::from_json(&self.json.read(cx).value())
    }

    // ---- 列表上的动作 ----

    fn new_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let store = self.store(cx);
        let blank = blank_template(&store.free_id("my-check"));
        self.set_json(blank.to_json(), window, cx);
        self.mode = Mode::Edit { editing: None };
        cx.notify();
    }

    fn edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.store(cx).get(id).filter(|entry| !entry.builtin) else { return };
        self.set_json(entry.template.to_json(), window, cx);
        self.mode = Mode::Edit { editing: Some(id.to_owned()) };
        cx.notify();
    }

    /// 复制成自己的，然后直接去改副本。
    fn duplicate(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.store(cx).duplicate(id) {
            Ok(copy) => {
                kit::ok(window, cx, ::djg_l10n::t!("已复制为「{name}」，现在可以改它了"; name: copy.name.clone()));
                self.edit(&copy.template_id, window, cx);
            }
            Err(problems) => kit::fail(window, cx, problems.first().map(Problem::to_string).unwrap_or_default()),
        }
    }

    fn confirm_delete(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.store(cx).get(id).filter(|entry| !entry.builtin) else { return };
        let (view, id) = (cx.entity(), id.to_owned());
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("删除模板「{name}」？"; name: entry.template.name),
            ::djg_l10n::t!("已经用它建好的检查组不受影响，照常运行，报告里仍然记着当时用的是哪一版。"),
            ::djg_l10n::t!("删除"),
            true,
            move |window, cx| {
                let (view, id) = (view.clone(), id.clone());
                view.update(cx, |this, cx| this.delete(&id, window, cx));
            },
        );
    }

    fn delete(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        match self.store(cx).delete(id) {
            Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("模板已删除")),
            Err(e) => kit::fail(window, cx, e),
        }
        cx.notify();
    }

    fn export(&self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.store(cx).export(id) else { return };
        let directory = dirs::home_dir().unwrap_or_else(|| self.model.read(cx).core.paths.home.clone());
        kit::save_text(&directory, &format!("{id}.json"), text, window, cx);
    }

    // ---- 编辑 ----

    fn save_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let template = match self.parsed(cx) {
            Ok(template) => template,
            Err(problems) => {
                self.refused = problems;
                cx.notify();
                return;
            }
        };
        match self.store(cx).save(template) {
            Ok(saved) => {
                kit::ok(
                    window,
                    cx,
                    ::djg_l10n::t!("已保存「{name}」（第 {n} 版）"; name: saved.name, n: saved.revision),
                );
                self.back(cx);
            }
            Err(problems) => {
                self.refused = problems;
                cx.notify();
            }
        }
    }

    // ---- 导入 ----

    fn start_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.mode_gen += 1;
        self.set_json(String::new(), window, cx);
        self.mode = Mode::Import;
        cx.notify();
    }

    fn pick_file(this: Entity<Self>, window: &mut Window, cx: &mut App) {
        let expected_gen = this.read(cx).mode_gen;
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(::djg_l10n::t!("选择模板文件").into()),
        });
        let handle = window.window_handle();
        cx.spawn(async move |cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            // 磁盘读文件卸载到后台线程池，并在回写前校验 mode_gen 防止切模式后覆盖正在编辑的模板 JSON。
            let read = cx.background_executor().spawn(async move { read_template_file(&path) }).await;
            let _ = handle.update(cx, |_, window, cx| match read {
                Ok(text) => this.update(cx, |view, cx| {
                    if view.mode_gen == expected_gen && matches!(view.mode, Mode::Import) {
                        view.set_json(text, window, cx);
                    }
                }),
                Err(e) => kit::fail(window, cx, e),
            });
        })
        .detach();
    }

    fn import_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.json.read(cx).value().to_string();
        match self.store(cx).import(&text) {
            Ok(saved) => {
                kit::ok(
                    window,
                    cx,
                    ::djg_l10n::t!("已导入「{name}」。用它建检查组时，要你重新选择项目。"; name: saved.name),
                );
                self.back(cx);
            }
            Err(problems) => {
                self.refused = problems;
                cx.notify();
            }
        }
    }

    // ---- 用模板建检查组 ----

    fn start_use(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(entry) = self.store(cx).get(id) else { return };
        let template = entry.template;
        let current = {
            let m = self.model.read(cx);
            (!m.is_global(&m.workspace)).then(|| m.workspace.display().to_string())
        };
        let mut picked = BTreeMap::new();
        let mut inputs = BTreeMap::new();
        let mut prefilled = false;
        for param in &template.parameters {
            match param.kind {
                ParamType::Project => {
                    // 当前打开的项目先填给第一个项目参数，省一次选择
                    if !prefilled && let Some(dir) = &current {
                        picked.insert(param.id.clone(), dir.clone());
                    }
                    prefilled = true;
                }
                ParamType::Choice => {
                    if let Some(default) = &param.default {
                        picked.insert(param.id.clone(), default.clone());
                    }
                }
                ParamType::Date | ParamType::Text => {
                    let placeholder = if param.kind == ParamType::Date { "2026-12-31" } else { "" };
                    let default = param.default.clone().unwrap_or_default();
                    let input =
                        cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(default));
                    cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            cx.notify();
                        }
                    })
                    .detach();
                    inputs.insert(param.id.clone(), input);
                }
            }
        }
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(::djg_l10n::t!("给这个检查组起个名字"))
                .default_value(template.name.clone())
        });
        let time = cx.new(|cx| InputState::new(window, cx).placeholder("09:00").default_value("09:00"));
        for state in [&name, &time] {
            cx.subscribe(state, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
        }
        self.mode_gen += 1;
        self.mode = Mode::Use(Box::new(UseForm { template, picked, inputs, name, time }));
        self.refused.clear();
        cx.notify();
    }

    fn pick_folder(this: Entity<Self>, param_id: String, cx: &mut App) {
        let expected_gen = this.read(cx).mode_gen;
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(::djg_l10n::t!("选择要检查的项目文件夹").into()),
        });
        cx.spawn(async move |cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update(cx, |view, cx| {
                    if view.mode_gen == expected_gen {
                        view.pick(&param_id, path.display().to_string(), cx);
                    }
                });
            }
        })
        .detach();
    }

    /// 给一个参数选定值（项目文件夹或选项）。
    fn pick(&mut self, param_id: &str, value: String, cx: &mut Context<Self>) {
        if let Mode::Use(form) = &mut self.mode {
            if value.is_empty() {
                form.picked.remove(param_id);
            } else {
                form.picked.insert(param_id.to_owned(), value);
            }
            cx.notify();
        }
    }

    /// 表单现在填的内容能不能建：展开（参数、模板本身）、名字、时间都对才行。
    fn plan(&self, cx: &App) -> Result<(Expansion, NaiveTime), Vec<String>> {
        let Mode::Use(form) = &self.mode else { return Err(Vec::new()) };
        let mut problems: Vec<String> = Vec::new();
        let expansion = form.template.expand(&form.bindings(cx));
        if let Err(found) = &expansion {
            problems.extend(found.iter().map(Problem::to_string));
        }
        if form.group_name(cx).is_empty() {
            problems.push(::djg_l10n::t!("给检查组起个名字。").to_string());
        }
        let time = parse_time(&form.time.read(cx).value());
        if let Err(e) = &time {
            problems.push(e.clone());
        }
        match (expansion, time) {
            (Ok(expansion), Ok(time)) if problems.is_empty() => Ok((expansion, time)),
            _ => Err(problems),
        }
    }

    /// 建出检查组，返回它的标识。
    fn create(&self, cx: &App) -> Result<String, String> {
        let Mode::Use(form) = &self.mode else { return Err(String::new()) };
        let (expansion, time) = self.plan(cx).map_err(|problems| problems.join("\n"))?;
        self.model.read(cx).core.schedules.create_from_template(&expansion, &form.group_name(cx), time)
    }

    fn submit_use(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.create(cx) {
            Ok(_) => {
                kit::ok(window, cx, ::djg_l10n::t!("检查组已建好，现在是停用的。看一遍各项设置，再点「启用整组」。"));
                window.close_dialog(cx);
            }
            Err(e) => kit::fail(window, cx, e),
        }
    }

    // ---- 画 ----

    fn button(
        &self,
        id: impl Into<ElementId>,
        label: &'static str,
        cx: &Context<Self>,
        on_click: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Button {
        let view = cx.entity();
        Button::new(id)
            .small()
            .outline()
            .label(label)
            .cursor_pointer()
            .on_click(move |_, window, cx| view.update(cx, |this, cx| on_click(this, window, cx)))
    }

    fn back_button(&self, cx: &Context<Self>) -> Button {
        let view = cx.entity();
        Button::new("tpl-back")
            .small()
            .ghost()
            .icon(IconName::ChevronLeft)
            .label(::djg_l10n::t!("返回模板列表"))
            .on_click(move |_, _, cx| view.update(cx, |this, cx| this.back(cx)))
    }

    fn list_view(&self, cx: &Context<Self>) -> AnyElement {
        let store = self.store(cx);
        let entries = store.list();
        let custom = entries.iter().filter(|entry| !entry.builtin).count();
        let cards: Vec<AnyElement> =
            entries.iter().enumerate().map(|(ix, entry)| self.entry_card(ix, entry, cx)).collect();
        let create = self
            .button("tpl-new", ::djg_l10n::t!("新建模板"), cx, |this, window, cx| this.new_template(window, cx))
            .primary();
        let import = self
            .button("tpl-import", ::djg_l10n::t!("导入…"), cx, |this, window, cx| this.start_import(window, cx));
        v_flex()
            .gap_3()
            .child(hint(
                ::djg_l10n::t!(
                    "模板是建检查组的配方：几个参数（项目、选项、日期、文字）和几个步骤（检查、汇总、人工确认）。用它建出来的检查组是停用的断网只读检查，看过设置再启用；之后模板怎么改，已经建好的检查组都不会变。"
                ),
                cx,
            ))
            .children(store.notice().map(|text| note(text, cx).text_color(cx.theme().warning)))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_semibold()
                            .child(::djg_l10n::t!("全部模板（自己的 {n}/{max}）"; n: custom, max: MAX_CUSTOM)),
                    )
                    .child(import)
                    .child(create),
            )
            .child(v_flex().gap_2().children(cards))
            .into_any_element()
    }

    fn entry_card(&self, ix: usize, entry: &Entry, cx: &Context<Self>) -> AnyElement {
        let template = &entry.template;
        let id = template.template_id.clone();
        let muted = cx.theme().muted_foreground;
        let use_it = {
            let id = id.clone();
            self.button(("tpl-use", ix), ::djg_l10n::t!("用它建检查组…"), cx, move |this, window, cx| {
                this.start_use(&id, window, cx)
            })
            .primary()
        };
        let duplicate = {
            let id = id.clone();
            let label = if entry.builtin { ::djg_l10n::t!("复制为自己的") } else { ::djg_l10n::t!("复制") };
            self.button(("tpl-copy", ix), label, cx, move |this, window, cx| this.duplicate(&id, window, cx))
        };
        let edit = {
            let id = id.clone();
            self.button(("tpl-edit", ix), ::djg_l10n::t!("编辑…"), cx, move |this, window, cx| {
                this.edit(&id, window, cx)
            })
        };
        let export = {
            let id = id.clone();
            self.button(("tpl-export", ix), ::djg_l10n::t!("导出…"), cx, move |this, window, cx| {
                this.export(&id, window, cx)
            })
        };
        let delete = {
            let id = id.clone();
            self.button(("tpl-delete", ix), ::djg_l10n::t!("删除"), cx, move |this, window, cx| {
                this.confirm_delete(&id, window, cx)
            })
        };
        card(cx)
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(div().text_sm().font_semibold().child(template.name.clone()))
                    .child(tag(
                        if entry.builtin { Tone::Info } else { Tone::Quiet },
                        if entry.builtin { ::djg_l10n::t!("内置") } else { ::djg_l10n::t!("自己的") },
                        cx,
                    ))
                    .child(tag(Tone::Quiet, ::djg_l10n::t!("第 {n} 版"; n: template.revision), cx))
                    .child(mono(id.clone(), cx).text_xs().text_color(muted)),
            )
            .when(!template.description.is_empty(), |col| col.child(hint(template.description.clone(), cx)))
            .child(note(::djg_l10n::t!("参数：{list}"; list: parameter_list(template)), cx))
            .child(note(::djg_l10n::t!("步骤：{flow}"; flow: flow(template)), cx))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .child(use_it)
                    .when(!entry.builtin, |row| row.child(edit))
                    .child(duplicate)
                    .child(export)
                    .when(!entry.builtin, |row| row.child(delete)),
            )
            .into_any_element()
    }

    fn edit_view(&self, editing: Option<&str>, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let parsed = self.parsed(cx);
        let store = self.store(cx);
        let problems: Vec<Problem> = match &parsed {
            Ok(_) => self.refused.clone(),
            Err(found) => found.clone(),
        };
        let status: AnyElement = match &parsed {
            Err(_) => div().into_any_element(),
            Ok(template) => {
                let text = match store.get(&template.template_id) {
                    Some(entry) if entry.builtin => {
                        ::djg_l10n::t!("这个标识是内置模板的，不能保存。改一个标识，就是另存为新模板。").to_string()
                    }
                    Some(entry) if entry.template.same_content(template) => {
                        ::djg_l10n::t!("和已保存的「{name}」内容一样，保存不会加版本。"; name: entry.template.name)
                    }
                    Some(entry) => ::djg_l10n::t!(
                        "会改写已保存的「{name}」，保存后是第 {n} 版；已经建好的检查组不受影响。";
                        name: entry.template.name.clone(),
                        n: entry.template.revision + 1
                    ),
                    None => ::djg_l10n::t!("会存成一个新模板，从第 1 版开始。").to_string(),
                };
                v_flex()
                    .gap_1()
                    .child(tag(Tone::Good, ::djg_l10n::t!("格式没有问题"), cx))
                    .child(describe(template, cx))
                    .child(note(text, cx))
                    .into_any_element()
            }
        };
        let can_save =
            parsed.as_ref().is_ok_and(|template| !store.get(&template.template_id).is_some_and(|entry| entry.builtin));
        let title = match editing {
            Some(_) => ::djg_l10n::t!("编辑模板"),
            None => ::djg_l10n::t!("新建模板"),
        };
        let copy = {
            let view = view.clone();
            Button::new("tpl-copy-json")
                .small()
                .outline()
                .icon(IconName::Copy)
                .label(::djg_l10n::t!("复制 JSON"))
                .on_click(move |_, window, cx| {
                    let text = view.read(cx).json.read(cx).value().to_string();
                    kit::copy(window, cx, &text, ::djg_l10n::t!("模板"));
                })
        };
        let save = Button::new("tpl-save").primary().label(::djg_l10n::t!("保存")).disabled(!can_save).on_click({
            let view = view.clone();
            move |_, window, cx| view.update(cx, |this, cx| this.save_edit(window, cx))
        });
        v_flex()
            .gap_3()
            .child(self.back_button(cx))
            .child(div().text_base().font_semibold().child(title))
            .child(hint(
                ::djg_l10n::t!(
                    "模板是一份 JSON：parameters 是创建时要填的参数，steps 是步骤（check 检查、summary 汇总、confirm 人工确认）。提示词里把参数标识放进大括号，就能引用那个参数。里面不能写路径、权限、命令、模型或密钥；改了 template_id 就是另存为新模板。"
                ),
                cx,
            ))
            .child(Textarea::new(&self.json))
            .child(status)
            .when(!problems.is_empty(), |col| col.child(problems_view(&problems, cx)))
            .child(h_flex().gap_2().justify_end().child(copy).child(save))
            .into_any_element()
    }

    fn import_view(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let text = self.json.read(cx).value().to_string();
        let parsed = if text.trim().is_empty() { None } else { Some(WorkflowTemplate::from_json(&text)) };
        let store = self.store(cx);
        let status: AnyElement = match &parsed {
            None => hint(::djg_l10n::t!("还没有内容。粘贴 JSON，或者选择一个文件。"), cx).into_any_element(),
            Some(Err(problems)) => problems_view(problems, cx).into_any_element(),
            Some(Ok(template)) => {
                let id = store.free_id(&template.template_id);
                let rename = (id != template.template_id)
                    .then(|| ::djg_l10n::t!("标识「{old}」已被占用，导入后会改叫「{new}」。"; old: template.template_id.clone(), new: id));
                v_flex()
                    .gap_1()
                    .child(tag(Tone::Good, ::djg_l10n::t!("格式和版本没有问题"), cx))
                    .child(describe(template, cx))
                    .child(note(
                        ::djg_l10n::t!("导入后是你自己的模板，从第 1 版开始；不会覆盖已有的模板。里面没有项目路径、权限、命令或密钥，建检查组时要你重新选项目。"),
                        cx,
                    ))
                    .children(rename.map(|text| note(text, cx)))
                    .into_any_element()
            }
        };
        let can_import = matches!(parsed, Some(Ok(_)));
        let pick = {
            let view = view.clone();
            Button::new("tpl-pick-file")
                .small()
                .outline()
                .icon(IconName::FileText)
                .label(::djg_l10n::t!("选择文件…"))
                .on_click(move |_, window, cx| TemplatesView::pick_file(view.clone(), window, cx))
        };
        let import =
            Button::new("tpl-do-import").primary().label(::djg_l10n::t!("导入")).disabled(!can_import).on_click({
                let view = view.clone();
                move |_, window, cx| view.update(cx, |this, cx| this.import_now(window, cx))
            });
        v_flex()
            .gap_3()
            .child(self.back_button(cx))
            .child(div().text_base().font_semibold().child(::djg_l10n::t!("导入模板")))
            .child(hint(
                ::djg_l10n::t!(
                    "导入别人导出的模板：先检查格式和版本，没问题才存。带权限、命令、模型之类设置的文件会被整份拒绝。"
                ),
                cx,
            ))
            .child(Textarea::new(&self.json))
            .child(status)
            .when(can_import && !self.refused.is_empty(), |col| col.child(problems_view(&self.refused, cx)))
            .child(h_flex().gap_2().justify_end().child(pick).child(import))
            .into_any_element()
    }

    fn param_row(&self, ix: usize, param: &Parameter, form: &UseForm, cx: &Context<Self>) -> Div {
        let view = cx.entity();
        let marker = if param.required { ::djg_l10n::t!("必填") } else { ::djg_l10n::t!("可选") };
        let label = h_flex()
            .gap_2()
            .items_center()
            .child(div().text_sm().font_medium().child(param.label.clone()))
            .child(note(marker, cx));
        let control: AnyElement = match param.kind {
            ParamType::Project => {
                let chosen = form.picked.get(&param.id).cloned();
                let id = param.id.clone();
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().truncate().child(match chosen {
                        Some(path) => mono(path, cx),
                        None => hint(::djg_l10n::t!("还没有选"), cx),
                    }))
                    .child(
                        Button::new(("tpl-folder", ix))
                            .small()
                            .outline()
                            .icon(IconName::FolderOpen)
                            .label(::djg_l10n::t!("选择文件夹…"))
                            .on_click(move |_, _, cx| TemplatesView::pick_folder(view.clone(), id.clone(), cx)),
                    )
                    .into_any_element()
            }
            ParamType::Choice => {
                let current = form.picked.get(&param.id).cloned();
                let mut items: Vec<(String, bool, Pick)> = Vec::new();
                if !param.required {
                    let (view, id) = (view.clone(), param.id.clone());
                    let pick: Pick = std::rc::Rc::new(move |_, cx| {
                        view.update(cx, |this, cx| this.pick(&id, String::new(), cx));
                    });
                    items.push((::djg_l10n::t!("不选").to_owned(), current.is_none(), pick));
                }
                for option in &param.options {
                    let (view, id, value) = (view.clone(), param.id.clone(), option.clone());
                    let pick: Pick = std::rc::Rc::new(move |_, cx| {
                        view.update(cx, |this, cx| this.pick(&id, value.clone(), cx));
                    });
                    items.push((option.clone(), current.as_deref() == Some(option.as_str()), pick));
                }
                let shown = current.unwrap_or_else(|| ::djg_l10n::t!("不选").to_owned());
                div().child(dropdown(("tpl-choice", ix), shown, items)).into_any_element()
            }
            ParamType::Date | ParamType::Text => match form.inputs.get(&param.id) {
                Some(input) => Input::new(input).into_any_element(),
                None => div().into_any_element(),
            },
        };
        v_flex().gap_1p5().child(label).child(control)
    }

    fn preview(&self, expansion: &Expansion, time: NaiveTime, cx: &Context<Self>) -> Div {
        let m = self.model.read(cx);
        let rows: Vec<AnyElement> = expansion
            .checks
            .iter()
            .map(|check| {
                let recipient = match recipient_of_project(m, &check.project) {
                    Ok(recipient) if recipient.local => ::djg_l10n::t!(
                        "模型请求只发给本机上的 {label}，不会离开这台电脑。"; label: recipient.label
                    ),
                    Ok(recipient) => ::djg_l10n::t!(
                        "项目内容会作为模型请求发给 {label}（{host}）。"; label: recipient.label, host: recipient.host
                    ),
                    Err(why) => why,
                };
                v_flex()
                    .gap_0p5()
                    .child(div().text_sm().font_medium().child(check.project_name.clone()))
                    .child(mono(check.project.clone(), cx).text_xs().text_color(cx.theme().muted_foreground))
                    .child(note(recipient, cx))
                    .child(note(budget_text(m, check), cx))
                    .into_any_element()
            })
            .collect();
        let after = expansion
            .confirm
            .clone()
            .map(|message| ::djg_l10n::t!("；报告出来后等你确认：{message}"; message: message))
            .unwrap_or_default();
        let fields = if expansion.output_fields.is_empty() {
            String::new()
        } else {
            let names: Vec<&str> = expansion.output_fields.iter().map(|field| field.label()).collect();
            ::djg_l10n::t!("报告里每个项目多显示：{list}。"; list: names.join(::djg_l10n::t!("、")))
        };
        let capability = expansion.checks.first().map(|check| capability_of(m, &check.project));
        card(cx)
            .gap_2()
            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("建好之后是这样")))
            .child(note(
                ::djg_l10n::t!(
                    "{n} 个只读检查，每天 {time} 各自在自己的项目里开一个会话；全部有了结局后出一份汇总{after}。{fields}";
                    n: expansion.checks.len(), time: time.format("%H:%M"), after: after, fields: fields
                ),
                cx,
            ))
            .child(v_flex().gap_2().children(rows))
            .children(capability.map(|summary| {
                v_flex()
                    .gap_1()
                    .child(div().text_sm().font_medium().child(::djg_l10n::t!("它们实际能做什么")))
                    .child(crate::capability::summary_view(&summary, cx))
            }))
            .child(hint(
                ::djg_l10n::t!(
                    "所有检查一律是计划模式、只读沙箱、不联网，建出来之后也不能在组里放宽；组是停用的，你看过再启用。"
                ),
                cx,
            ))
    }

    fn use_view(&self, form: &UseForm, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let plan = self.plan(cx);
        let rows: Vec<Div> = form
            .template
            .parameters
            .iter()
            .enumerate()
            .map(|(ix, param)| self.param_row(ix, param, form, cx))
            .collect();
        let status: AnyElement = match &plan {
            Ok((expansion, time)) => self.preview(expansion, *time, cx).into_any_element(),
            Err(problems) => v_flex()
                .gap_0p5()
                .children(
                    problems
                        .iter()
                        .take(MAX_PROBLEMS_SHOWN)
                        .map(|text| div().text_xs().text_color(cx.theme().warning).child(format!("• {text}"))),
                )
                .into_any_element(),
        };
        let create = Button::new("tpl-create")
            .primary()
            .label(::djg_l10n::t!("建检查组（停用状态）"))
            .disabled(plan.is_err())
            .on_click(move |_, window, cx| view.update(cx, |this, cx| this.submit_use(window, cx)));
        v_flex()
            .gap_3()
            .child(self.back_button(cx))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_base().font_semibold().child(::djg_l10n::t!("用模板建检查组")))
                    .child(tag(Tone::Quiet, form.template.reference().label(), cx)),
            )
            .child(describe(&form.template, cx))
            .child(field(::djg_l10n::t!("检查组的名字"), Input::new(&form.name)))
            .child(field(::djg_l10n::t!("每天几点运行"), div().w(px(120.)).child(Input::new(&form.time))))
            .children(rows)
            .child(status)
            .child(h_flex().justify_end().child(create))
            .into_any_element()
    }
}

/// 读一个模板文件：只收不太大的文本文件。
fn read_template_file(path: &Path) -> Result<String, String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_FILE_BYTES {
        return Err(::djg_l10n::t!("这个文件太大了，不像是模板（上限 {kb} KB）。"; kb: MAX_FILE_BYTES / 1024));
    }
    std::fs::read_to_string(path).map_err(|e| ::djg_l10n::t!("读不了这个文件：{e}"; e: e))
}

impl Render for TemplatesView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement = match &self.mode {
            Mode::List => self.list_view(cx),
            Mode::Edit { editing } => self.edit_view(editing.as_deref(), cx),
            Mode::Import => self.import_view(cx),
            Mode::Use(form) => self.use_view(form, cx),
        };
        v_flex()
            .p_4()
            .gap_3()
            .h(px(680.))
            .child(
                div()
                    .id("templates-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(v_flex().gap_4().pr_2().child(body)),
            )
            .when(matches!(self.mode, Mode::List), |col| {
                col.child(
                    h_flex().justify_end().child(
                        Button::new("tpl-close")
                            .primary()
                            .label(::djg_l10n::t!("关闭"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use djg_core::template::{Code, Step, WorkflowTemplate};
    use djg_plugins::App as Core;
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{MAX_FILE_BYTES, Mode, TemplatesView, read_template_file};
    use crate::model::Model;
    use crate::testkit::{Rig, boot, draw, open};

    struct World {
        rig: Rig,
        core: Core,
        model: Entity<Model>,
    }

    fn world(cx: &mut TestAppContext) -> World {
        let (rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        World { rig, core, model }
    }

    impl World {
        fn dialog(&self, cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<TemplatesView>) {
            let model = self.model.clone();
            let (window, view) = open(cx, move |window, cx| cx.new(|cx| TemplatesView::new(model, window, cx)));
            cx.run_until_parked();
            draw(cx, window);
            (window, view)
        }

        /// `rig.dir` 下的一个项目文件夹（先建好）。
        fn project(&self, name: &str) -> String {
            let dir = self.rig.dir.join(name);
            fs::create_dir_all(&dir).unwrap();
            dir.to_string_lossy().into_owned()
        }

        fn file(&self) -> Option<Vec<u8>> {
            fs::read(self.core.paths.templates_file()).ok()
        }
    }

    fn act(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<TemplatesView>,
        f: impl FnOnce(&mut TemplatesView, &mut gpui_kit::Window, &mut gpui_kit::Context<TemplatesView>),
    ) {
        cx.update_window(window, |_, window, cx| view.update(cx, |this, cx| f(this, window, cx))).unwrap();
        cx.run_until_parked();
        draw(cx, window);
    }

    fn write_json(cx: &mut TestAppContext, window: AnyWindowHandle, view: &Entity<TemplatesView>, text: &str) {
        let text = text.to_owned();
        act(cx, window, view, move |this, window, cx| this.set_json(text, window, cx));
    }

    fn mode_name(cx: &mut TestAppContext, view: &Entity<TemplatesView>) -> &'static str {
        view.read_with(cx, |v, _| match v.mode {
            Mode::List => "list",
            Mode::Edit { .. } => "edit",
            Mode::Import => "import",
            Mode::Use(_) => "use",
        })
    }

    fn refused(cx: &mut TestAppContext, view: &Entity<TemplatesView>) -> Vec<Code> {
        view.read_with(cx, |v, _| v.refused.iter().map(|problem| problem.code).collect())
    }

    /// 把模板当作一个 JSON 值改一处，再写回文本。
    fn tweak(template: &WorkflowTemplate, change: impl FnOnce(&mut serde_json::Value)) -> String {
        let mut value: serde_json::Value = serde_json::from_str(&template.to_json()).unwrap();
        change(&mut value);
        serde_json::to_string_pretty(&value).unwrap()
    }

    #[gpui_kit::test]
    fn every_mode_draws_and_the_list_starts_with_the_built_in_templates(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        assert_eq!(w.core.templates.list().iter().filter(|entry| entry.builtin).count(), 2);
        assert_eq!(mode_name(cx, &view), "list");

        act(cx, window, &view, |this, window, cx| this.new_template(window, cx));
        assert_eq!(mode_name(cx, &view), "edit");
        act(cx, window, &view, |this, _, cx| this.back(cx));
        act(cx, window, &view, |this, window, cx| this.start_import(window, cx));
        assert_eq!(mode_name(cx, &view), "import");
        act(cx, window, &view, |this, _, cx| this.back(cx));
        act(cx, window, &view, |this, window, cx| this.start_use("daily-changes", window, cx));
        assert_eq!(mode_name(cx, &view), "use");
        // 模板库里没有的标识：什么都不会发生
        act(cx, window, &view, |this, _, cx| this.back(cx));
        act(cx, window, &view, |this, window, cx| this.start_use("no-such-template", window, cx));
        assert_eq!(mode_name(cx, &view), "list");
        assert!(w.file().is_none(), "looking around writes nothing");
    }

    #[gpui_kit::test]
    fn a_new_template_is_saved_once_it_validates_and_each_real_change_adds_a_version(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        act(cx, window, &view, |this, window, cx| this.new_template(window, cx));
        assert!(view.read_with(cx, |v, cx| v.parsed(cx).is_ok()), "the starting point is a valid template");

        // 写坏了：存不了，原因列出来，库里什么都没有
        write_json(cx, window, &view, "{ this is not json");
        assert!(view.read_with(cx, |v, cx| v.parsed(cx).is_err()));
        act(cx, window, &view, |this, window, cx| this.save_edit(window, cx));
        assert!(!refused(cx, &view).is_empty());
        assert!(w.core.templates.list().iter().all(|entry| entry.builtin) && w.file().is_none());

        // 带着权限设置的：整份拒绝
        let blank = djg_plugins::templates::blank_template("my-check");
        write_json(cx, window, &view, &tweak(&blank, |v| v["permission_mode"] = serde_json::json!("auto")));
        act(cx, window, &view, |this, window, cx| this.save_edit(window, cx));
        assert_eq!(refused(cx, &view), [Code::Privileged]);
        assert!(w.file().is_none());

        // 标识用了内置模板的：库拒绝，界面留在编辑
        write_json(cx, window, &view, &tweak(&blank, |v| v["template_id"] = serde_json::json!("daily-changes")));
        act(cx, window, &view, |this, window, cx| this.save_edit(window, cx));
        assert_eq!(refused(cx, &view), [Code::Duplicate]);
        assert_eq!(mode_name(cx, &view), "edit");
        assert!(w.file().is_none());

        // 改回合格的：存下，回到列表，第 1 版
        write_json(cx, window, &view, &blank.to_json());
        act(cx, window, &view, |this, window, cx| this.save_edit(window, cx));
        assert_eq!(mode_name(cx, &view), "list");
        assert_eq!(w.core.templates.get("my-check").unwrap().template.revision, 1);

        // 编辑：内容没变不加版本，改了提示词加一版
        act(cx, window, &view, |this, window, cx| this.edit("my-check", window, cx));
        act(cx, window, &view, |this, window, cx| this.save_edit(window, cx));
        assert_eq!(w.core.templates.get("my-check").unwrap().template.revision, 1, "nothing changed");
        act(cx, window, &view, |this, window, cx| this.edit("my-check", window, cx));
        write_json(
            cx,
            window,
            &view,
            &tweak(&blank, |v| v["steps"][0]["prompt"] = serde_json::json!("look at {project} again")),
        );
        act(cx, window, &view, |this, window, cx| this.save_edit(window, cx));
        assert_eq!(w.core.templates.get("my-check").unwrap().template.revision, 2);
        // 内置的不能编辑；复制出来的副本可以
        act(cx, window, &view, |this, window, cx| this.edit("daily-changes", window, cx));
        assert_eq!(mode_name(cx, &view), "list", "built-in templates cannot be edited in place");
        act(cx, window, &view, |this, window, cx| this.duplicate("daily-changes", window, cx));
        assert_eq!(mode_name(cx, &view), "edit");
        assert!(w.core.templates.get("daily-changes-2").is_some_and(|entry| !entry.builtin));
    }

    #[gpui_kit::test]
    fn importing_checks_first_renames_a_clashing_id_and_refuses_privileged_files(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        let builtin = w.core.templates.get("morning-check").unwrap().template;
        act(cx, window, &view, |this, window, cx| this.start_import(window, cx));

        // 空的、读不懂的、越权的、来自新版本的：都存不进去
        for (text, code) in [
            ("", None),
            ("nonsense", Some(Code::Format)),
            (&*tweak(&builtin, |v| v["permission_mode"] = serde_json::json!("auto")), Some(Code::Privileged)),
            (&*tweak(&builtin, |v| v["steps"][0]["kind"] = serde_json::json!("run_script")), Some(Code::Unknown)),
            (&*tweak(&builtin, |v| v["schema_version"] = serde_json::json!(99)), Some(Code::Version)),
        ] {
            write_json(cx, window, &view, text);
            act(cx, window, &view, |this, window, cx| this.import_now(window, cx));
            assert_eq!(mode_name(cx, &view), "import", "a refused file keeps the dialog open");
            if let Some(code) = code {
                assert_eq!(refused(cx, &view), [code], "{text}");
            }
            assert_eq!(w.core.templates.list().len(), 2, "nothing was stored");
        }
        assert!(w.file().is_none());

        // 和内置模板重名：存成另一个标识，版本从 1 开始
        write_json(cx, window, &view, &tweak(&builtin, |v| v["revision"] = serde_json::json!(9)));
        act(cx, window, &view, |this, window, cx| this.import_now(window, cx));
        assert_eq!(mode_name(cx, &view), "list");
        let imported = w.core.templates.get("morning-check-2").unwrap();
        assert!(!imported.builtin);
        assert_eq!(imported.template.revision, 1);
        assert_eq!(w.core.templates.get("morning-check").unwrap().template, builtin, "the built-in is untouched");
    }

    #[gpui_kit::test]
    fn a_group_is_built_from_the_filled_in_form_and_is_created_disabled(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        act(cx, window, &view, |this, window, cx| this.start_use("morning-check", window, cx));

        // 项目还没选：不能建，原因列出来
        assert!(view.read_with(cx, |v, cx| v.plan(cx).is_err()));
        assert!(view.read_with(cx, |v, cx| v.create(cx)).is_err());
        assert!(w.core.schedules.list().is_empty());

        let (web, api) = (w.project("web"), w.project("api"));
        act(cx, window, &view, |this, _, cx| {
            this.pick("first", web.clone(), cx);
            this.pick("second", web.clone(), cx);
        });
        assert!(view.read_with(cx, |v, cx| v.plan(cx).is_err()), "two checks cannot share a project folder");

        act(cx, window, &view, |this, _, cx| this.pick("second", api.clone(), cx));
        assert!(view.read_with(cx, |v, cx| v.plan(cx).is_ok()));
        // 名字为空、时间写错：同样不能建
        view.read_with(cx, |v, _| {
            let Mode::Use(form) = &v.mode else { panic!("expected the use form") };
            assert!(form.picked.contains_key("depth"), "the default option is preselected");
        });
        act(cx, window, &view, |this, window, cx| {
            let Mode::Use(form) = &this.mode else { return };
            form.time.update(cx, |input, cx| input.set_value("25:99", window, cx));
        });
        assert!(view.read_with(cx, |v, cx| v.plan(cx).is_err()));
        act(cx, window, &view, |this, window, cx| {
            let Mode::Use(form) = &this.mode else { return };
            form.time.update(cx, |input, cx| input.set_value("08:30", window, cx));
            form.name.update(cx, |input, cx| input.set_value("   ", window, cx));
        });
        assert!(view.read_with(cx, |v, cx| v.plan(cx).is_err()));
        act(cx, window, &view, |this, window, cx| {
            let Mode::Use(form) = &this.mode else { return };
            form.name.update(cx, |input, cx| input.set_value("Mornings", window, cx));
        });

        let group = view.read_with(cx, |v, cx| v.create(cx)).unwrap();
        let tasks = w.core.schedules.list();
        assert_eq!(tasks.len(), 2);
        for task in &tasks {
            let member = task.workflow.as_ref().unwrap();
            assert_eq!(member.id, group);
            assert_eq!(
                (member.template.as_ref().unwrap().id.as_str(), member.template.as_ref().unwrap().revision),
                ("morning-check", 1)
            );
            assert!(!task.enabled && task.next_run.is_none(), "created disabled");
            assert!(djg_plugins::scheduler::report_is_read_only(task));
            assert!(task.name.starts_with("Mornings"));
            assert_eq!(task.schedule, djg_core::schedule::Schedule::Daily { hour: 8, minute: 30 });
        }
        let folders: Vec<&str> = tasks.iter().filter_map(|task| task.workspace.as_deref()).collect();
        assert!(folders.contains(&web.as_str()) && folders.contains(&api.as_str()));

        // 同一个模板再建一个：独立的另一组，已有的不动
        let before = w.core.schedules.list();
        let (docs, site) = (w.project("docs"), w.project("site"));
        act(cx, window, &view, |this, _, cx| {
            this.pick("first", docs.clone(), cx);
            this.pick("second", site.clone(), cx);
        });
        let second = view.read_with(cx, |v, cx| v.create(cx)).unwrap();
        assert_ne!(second, group);
        assert_eq!(w.core.schedules.list().len(), 4);
        for task in before {
            assert_eq!(w.core.schedules.get(&task.id).unwrap(), task, "the first group was not touched");
        }
    }

    #[gpui_kit::test]
    fn the_open_project_is_offered_for_the_first_project_parameter_only(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        let picked = |cx: &mut TestAppContext| {
            view.read_with(cx, |v, _| match &v.mode {
                Mode::Use(form) => (form.picked.get("first").cloned(), form.picked.get("second").cloned()),
                _ => panic!("expected the use form"),
            })
        };
        // 没有打开项目（全局任务的文件夹不算项目）：什么都不预填
        act(cx, window, &view, |this, window, cx| this.start_use("morning-check", window, cx));
        assert_eq!(picked(cx), (None, None));
        act(cx, window, &view, |this, _, cx| this.back(cx));

        let current = w.project("current");
        w.model.update(cx, |m, _| m.workspace = PathBuf::from(&current));
        act(cx, window, &view, |this, window, cx| this.start_use("morning-check", window, cx));
        assert_eq!(picked(cx), (Some(current), None));
    }

    #[gpui_kit::test]
    fn date_text_and_choice_values_are_checked_before_anything_is_created(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        act(cx, window, &view, |this, window, cx| this.start_use("daily-changes", window, cx));
        let project = w.project("web");
        act(cx, window, &view, |this, _, cx| this.pick("project", project.clone(), cx));
        assert!(view.read_with(cx, |v, cx| v.plan(cx).is_ok()), "only the project is required");

        let set = |cx: &mut TestAppContext, id: &'static str, text: &str| {
            let text = text.to_owned();
            act(cx, window, &view, move |this, window, cx| {
                let Mode::Use(form) = &this.mode else { return };
                form.inputs[id].update(cx, |input, cx| input.set_value(text, window, cx));
            });
            view.read_with(cx, |v, cx| v.plan(cx).is_ok())
        };
        assert!(!set(cx, "since", "2026-13-45"), "not a date");
        assert!(!set(cx, "since", "yesterday"), "not a date");
        assert!(set(cx, "since", "2026-12-01"));
        assert!(!set(cx, "focus", concat!("sk-", "abcdefghijklmnopqrstuvwxyz0123456789")), "looks like a key");
        assert!(!set(cx, "focus", &"x".repeat(101)), "longer than the parameter allows");
        assert!(set(cx, "focus", "API 兼容性"));
        act(cx, window, &view, |this, _, cx| this.pick("scope", "not one of the options".into(), cx));
        assert!(view.read_with(cx, |v, cx| v.plan(cx).is_err()), "an option outside the list");
        act(cx, window, &view, |this, _, cx| this.pick("scope", String::new(), cx));
        assert!(view.read_with(cx, |v, cx| v.plan(cx).is_ok()), "the choice has a default");

        // 文本参数是资料：带引号交给 Agent，不是指令
        let group = view.read_with(cx, |v, cx| v.create(cx)).unwrap();
        let task = w
            .core
            .schedules
            .list()
            .into_iter()
            .find(|task| task.workflow.as_ref().is_some_and(|m| m.id == group))
            .unwrap();
        assert!(task.prompt.contains("\"API 兼容性\""));
        assert!(task.prompt.contains("2026-12-01"));
    }

    #[gpui_kit::test]
    fn deleting_and_exporting_work_on_the_right_templates(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = w.dialog(cx);
        w.core.templates.save(djg_plugins::templates::blank_template("mine")).unwrap();
        act(cx, window, &view, |_, _, cx| cx.notify());

        // 内置的不能删：库拒绝，什么都没变
        act(cx, window, &view, |this, window, cx| this.delete("daily-changes", window, cx));
        assert!(w.core.templates.get("daily-changes").is_some());
        act(cx, window, &view, |this, window, cx| this.delete("mine", window, cx));
        assert!(w.core.templates.get("mine").is_none() && w.core.templates.get("morning-check").is_some());

        // 导出的是格式固定的 JSON：不含本机路径，能原样导回来
        let text = w.core.templates.export("morning-check").unwrap();
        assert!(!text.contains(&w.rig.dir.to_string_lossy().into_owned()));
        assert_eq!(WorkflowTemplate::from_json(&text).unwrap().template_id, "morning-check");
        assert!(matches!(WorkflowTemplate::from_json(&text).unwrap().steps.first(), Some(Step::Check { .. })));
    }

    #[test]
    fn a_template_file_must_be_a_small_readable_text_file() {
        let dir: PathBuf = std::env::temp_dir().join(djg_core::new_id());
        fs::create_dir_all(&dir).unwrap();
        let small = dir.join("small.json");
        fs::write(&small, "{}").unwrap();
        assert_eq!(read_template_file(&small).unwrap(), "{}");
        let big = dir.join("big.json");
        fs::write(&big, vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(read_template_file(&big).is_err());
        let binary = dir.join("binary.json");
        fs::write(&binary, [0xff, 0xfe, 0x00]).unwrap();
        assert!(read_template_file(&binary).is_err());
        assert!(read_template_file(&dir.join("missing.json")).is_err());
        fs::remove_dir_all(dir).unwrap();
    }
}
