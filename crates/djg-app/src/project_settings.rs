//! 项目设置：目前有「模型偏好」一节——这个项目新开的对话默认用哪个模型、思考强度、上下文上限。
//!
//! 偏好存在本机的工作台状态库里（只有服务商名、模型名和两个数字，没有密钥），规则在引擎的
//! `Harness::starting_model`：已经开始的对话保留自己的模型，对话里手动选的永远优先，偏好用不了
//! （服务商没了、模型没了、地址变了）时不会悄悄退回全局默认，要在这里重新选或者改回跟随全局。

use std::path::{Path, PathBuf};

use djg_core::{MIN_CONTEXT_LIMIT, ModelRef, PreferenceProblem, ReasoningEffort};
use djg_plugins::permission::recipient_of;
use djg_plugins::workbench::models::ProjectModel;
use gpui_kit::component::input::{Input, InputState};

use crate::kit::{self, Pick, Segmented, card, dropdown, hint, note, setting_row, tag};
use crate::model::Model;
use crate::modelpicker::ModelPicker;
use crate::prelude::*;
use crate::theme::Tone;

pub fn open(model: Entity<Model>, workspace: PathBuf, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ProjectSettings::new(model, workspace, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("项目设置")))
            .w(px(580.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

/// 「32000」「32,000」「32k」「1m」都认；留空是不限制，按模型自己的窗口。
fn parse_limit(text: &str) -> Result<Option<u64>, String> {
    let text: String = text.chars().filter(|c| !c.is_whitespace() && !matches!(c, ',' | '，')).collect();
    if text.is_empty() {
        return Ok(None);
    }
    let lower = text.to_lowercase();
    let (digits, unit) = if let Some(digits) = lower.strip_suffix('k') {
        (digits, 1_000)
    } else if let Some(digits) = lower.strip_suffix('m') {
        (digits, 1_000_000)
    } else {
        (lower.as_str(), 1)
    };
    let invalid = || ::djg_l10n::t!("上下文上限要填整数，例如 32000 或 32k；留空表示不限制。").to_string();
    let value = digits.parse::<u64>().ok().and_then(|n| n.checked_mul(unit)).ok_or_else(invalid)?;
    if value < MIN_CONTEXT_LIMIT {
        return Err(::djg_l10n::t!("上下文上限不能小于 {min} 个 token。"; min: MIN_CONTEXT_LIMIT));
    }
    Ok(Some(value))
}

/// 保存之后要告诉用户的事。
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Saved {
    /// 项目里没有单独选模型的定时任务，因为接收方变了要先重新确认才会运行。
    waiting_tasks: usize,
}

pub(crate) struct ProjectSettings {
    model: Entity<Model>,
    workspace: PathBuf,
    /// 项目在状态库里的身份；库不可用时是原因。
    project: Result<String, String>,
    /// 库里现在存着的偏好。
    saved: Option<ProjectModel>,
    /// 现在存着的偏好用不了的原因。
    problem: Option<PreferenceProblem>,
    /// 跟随全局设置（不指定）。
    follow: bool,
    picked: Option<ModelRef>,
    effort: Option<ReasoningEffort>,
    limit: Entity<InputState>,
    error: Option<String>,
}

impl ProjectSettings {
    fn new(model: Entity<Model>, workspace: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let limit = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("不限制，用模型自己的窗口")));
        let mut this = Self {
            model,
            workspace,
            project: Err(String::new()),
            saved: None,
            problem: None,
            follow: true,
            picked: None,
            effort: None,
            limit,
            error: None,
        };
        this.load(Some(window), cx);
        this
    }

    /// 从库里读出当前的偏好，界面上的选择回到它。保存之后也走这里，看到的就是库里实际存着的。
    fn load(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let (workbench, harness) = {
            let m = self.model.read(cx);
            (m.core.workbench.clone(), m.core.harness.clone())
        };
        self.project = workbench.project_for(&self.workspace);
        self.saved = match &self.project {
            Ok(id) => workbench.project_model(id).unwrap_or_else(|e| {
                log::warn!("读取项目的模型偏好失败：{e}");
                None
            }),
            Err(_) => None,
        };
        self.problem = harness.starting_model(&self.workspace).err();
        self.follow = self.saved.is_none();
        self.picked = match &self.saved {
            Some(saved) => Some(saved.model()),
            // 还没有偏好：从全局默认的那个模型起步，用户改起来方便
            None => harness.starting_model(&self.workspace).ok().and_then(|start| start.model),
        };
        self.effort = self.saved.as_ref().and_then(|saved| saved.reasoning_effort);
        let text = self.saved.as_ref().and_then(|saved| saved.context_limit).map(|n| n.to_string()).unwrap_or_default();
        if let Some(window) = window {
            self.limit.update(cx, |input, cx| input.set_value(text, window, cx));
        }
        self.error = None;
        cx.notify();
    }

    fn set_follow(&mut self, follow: bool, cx: &mut Context<Self>) {
        self.follow = follow;
        self.error = None;
        cx.notify();
    }

    fn pick(&mut self, model: ModelRef, cx: &mut Context<Self>) {
        self.picked = Some(model);
        self.error = None;
        cx.notify();
    }

    fn set_effort(&mut self, effort: Option<ReasoningEffort>, cx: &mut Context<Self>) {
        self.effort = effort;
        cx.notify();
    }

    /// 把界面上的选择存进库（跟随全局就是清掉偏好），再让新对话的草稿重新取。失败时库里原样不动。
    fn commit(&mut self, cx: &mut Context<Self>) -> Result<Saved, String> {
        let project_id = self.project.clone()?;
        let (workbench, harness) = {
            let m = self.model.read(cx);
            (m.core.workbench.clone(), m.core.harness.clone())
        };
        if self.follow {
            workbench.clear_project_model(&project_id)?;
        } else {
            let model = self.picked.clone().ok_or_else(|| ::djg_l10n::t!("请先选一个模型。").to_string())?;
            let limit = parse_limit(&self.limit.read(cx).value())?;
            let recipient = harness
                .recipient_for(Some(&model), None)
                .ok_or_else(|| ::djg_l10n::t!("找不到这个模型的服务商，请先到设置里添加。").to_string())?;
            workbench.set_project_model(&ProjectModel {
                project_id: project_id.clone(),
                provider_id: model.provider,
                model_id: model.model,
                reasoning_effort: self.effort,
                context_limit: limit,
                recipient,
                updated_at: 0,
            })?;
        }
        self.model.update(cx, |m, cx| m.project_model_changed(cx));
        // 没有单独选模型的定时任务本来跟着项目走，接收方变了就要先让用户重新确认
        let schedules = self.model.read(cx).core.schedules.clone();
        let waiting_tasks = schedules
            .list()
            .iter()
            .filter(|task| task.model.is_none())
            .filter(|task| {
                let dir = task.workspace.as_deref().map(str::trim).filter(|dir| !dir.is_empty());
                dir.is_some_and(|dir| workbench.project_for(Path::new(dir)).ok().as_deref() == Some(&project_id))
            })
            .filter(|task| schedules.recipient_changed(task))
            .count();
        self.load(None, cx);
        Ok(Saved { waiting_tasks })
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.commit(cx) {
            Ok(saved) => {
                if saved.waiting_tasks > 0 {
                    kit::warn(
                        window,
                        cx,
                        ::djg_l10n::t!(
                            "已保存。这个项目里有 {n} 个没有单独选模型的定时任务，接收方变了，需要打开任务重新确认后才会运行。";
                            n: saved.waiting_tasks
                        ),
                    );
                } else {
                    kit::ok(window, cx, ::djg_l10n::t!("已保存"));
                }
                window.close_dialog(cx);
            }
            Err(e) => {
                self.error = Some(e);
                cx.notify();
            }
        }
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

    /// 对话内容会发到哪里：选了模型之后马上说清楚，本机还是云端。
    fn recipient(&self, model: &ModelRef, cx: &App) -> Option<AnyElement> {
        let provider = self.model.read(cx).provider(&model.provider)?.clone();
        let summary = recipient_of(&provider);
        let (tone, kind) =
            if summary.local { (Tone::Good, ::djg_l10n::t!("本机")) } else { (Tone::Warn, ::djg_l10n::t!("云端")) };
        // 项目记忆也是随请求发给这个接收方的内容，一并说明
        let memory = crate::memory_manager::summary(&self.model.read(cx).core.harness, &self.workspace);
        Some(
            v_flex()
                .gap_1()
                .child(h_flex().gap_2().items_center().child(tag(tone, kind, cx)).child(note(
                    ::djg_l10n::t!(
                        "这个项目的对话内容会发送给：{name}（{host}）";
                        name: summary.label,
                        host: summary.host
                    ),
                    cx,
                )))
                .children(memory.map(|text| note(text, cx)))
                .into_any_element(),
        )
    }

    fn effort_pick(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let choose = |effort: Option<ReasoningEffort>| -> Pick {
            let this = this.clone();
            std::rc::Rc::new(move |_, cx| this.update(cx, |dialog, cx| dialog.set_effort(effort, cx)))
        };
        let mut items = vec![(::djg_l10n::t!("跟随全局").to_string(), self.effort.is_none(), choose(None))];
        for effort in ReasoningEffort::ALL {
            items.push((effort.label().to_string(), self.effort == Some(effort), choose(Some(effort))));
        }
        let label = self.effort.map_or(::djg_l10n::t!("跟随全局"), |effort| effort.label());
        dropdown("project-effort", label, items)
    }

    fn model_pick(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let this = cx.entity();
        let label = self
            .picked
            .as_ref()
            .map_or_else(|| ::djg_l10n::t!("选择模型").to_string(), |model| self.model_label(model, cx));
        let trigger =
            Button::new("project-model").small().outline().label(label.clone()).tooltip(label).dropdown_caret(true);
        ModelPicker::new("project-model-picker", &self.model, trigger, self.picked.clone(), move |choice, _, cx| {
            if let Some(choice) = choice {
                this.update(cx, |dialog, cx| dialog.pick(choice, cx));
            }
        })
        .ready_only()
        .anchor(Anchor::TopRight)
    }
}

impl Render for ProjectSettings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (warning, danger, muted) = {
            let theme = cx.theme();
            (theme.warning, theme.danger, theme.muted_foreground)
        };
        let this = cx.entity();
        let name = self
            .workspace
            .file_name()
            .map_or_else(|| self.workspace.display().to_string(), |name| name.to_string_lossy().into_owned());
        let mode = Segmented::new(
            "project-model-mode",
            [::djg_l10n::t!("跟随全局设置"), ::djg_l10n::t!("使用项目指定的模型")],
            usize::from(!self.follow),
        )
        .on_select({
            let this = this.clone();
            move |ix, _, cx| this.update(cx, |dialog, cx| dialog.set_follow(*ix == 0, cx))
        });

        let body = if self.follow {
            let global = self.model.read(cx).core.harness.settings().default_model;
            let text = match global.or_else(|| self.model.read(cx).core.harness.fallback_model()) {
                Some(model) => ::djg_l10n::t!(
                    "这个项目的新对话用全局默认的模型：{model}。到「设置 → 通用」里可以改全局默认。";
                    model: self.model_label(&model, cx)
                ),
                None => ::djg_l10n::t!("还没有可用的模型。先到设置里添加模型服务。").to_string(),
            };
            v_flex().child(hint(text, cx)).into_any_element()
        } else {
            let (model_pick, effort_pick) = (self.model_pick(cx), self.effort_pick(cx));
            v_flex()
                .child(setting_row(
                    ::djg_l10n::t!("模型"),
                    ::djg_l10n::t!("只列出已经配好密钥或在本机运行的模型"),
                    model_pick,
                    cx,
                ))
                .child(setting_row(
                    ::djg_l10n::t!("思考强度"),
                    ::djg_l10n::t!("新对话默认的思考强度；对话里可以再改"),
                    effort_pick,
                    cx,
                ))
                .child(setting_row(
                    ::djg_l10n::t!("上下文上限"),
                    ::djg_l10n::t!(
                        "比模型自己的窗口小时，自动压缩按它算，只对上面选的这个模型生效。可以写 32000 或 32k"
                    ),
                    div().w(px(170.)).child(Input::new(&self.limit)),
                    cx,
                ))
                .children(self.picked.as_ref().and_then(|model| self.recipient(model, cx)))
                .into_any_element()
        };

        let banner = self.problem.as_ref().map(|problem| {
            h_flex()
                .gap_2()
                .items_start()
                .p_3()
                .rounded(px(8.))
                .bg(warning.opacity(0.12))
                .child(Icon::new(IconName::TriangleAlert).size_4().flex_shrink_0().text_color(warning))
                .child(div().min_w_0().text_sm().child(problem.to_string()))
        });
        let error = self.error.clone().map(|e| div().text_sm().text_color(danger).child(e));

        v_flex()
            .p_4()
            .gap_4()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(IconName::Folder).size_4().text_color(muted))
                    .child(div().font_semibold().child(name))
                    .child(div().min_w_0().truncate().text_xs().text_color(muted).child(kit::tilde(&self.workspace))),
            )
            .children(banner)
            .child(
                card(cx)
                    .child(kit::section(
                        ::djg_l10n::t!("模型偏好"),
                        ::djg_l10n::t!("新对话默认用哪个模型。已经开始的对话不会变；在对话里手动选的模型永远优先。"),
                        div(),
                        cx,
                    ))
                    .child(mode)
                    .child(body),
            )
            .children(error)
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("project-settings-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("project-settings-save").primary().label(::djg_l10n::t!("保存")).on_click({
                        let this = this.clone();
                        move |_, window, cx| this.update(cx, |dialog, cx| dialog.submit(window, cx))
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use djg_core::{ModelInfo, ModelRef, PreferenceProblem, ReasoningEffort};
    use djg_plugins::{App as Core, ProviderEntry};
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`，
    // `#[gpui_kit::test]` 展开出来的 `#[test]` 就会无限递归下去
    use super::{ProjectSettings, Saved, parse_limit};
    use crate::model::Model;
    use crate::testkit::{Rig, draw, open, task};

    /// 本机服务商：一个不会有人监听的端口，测试里即使真发消息也不会碰到别的服务。
    fn local() -> ModelRef {
        ModelRef::new("p06local", "m1")
    }

    fn cloud() -> ModelRef {
        ModelRef::new("deepseek", "deepseek-v4-flash")
    }

    struct World {
        _rig: Rig,
        core: Core,
        model: Entity<Model>,
        a: PathBuf,
        b: PathBuf,
    }

    fn setup_providers(core: &Core) {
        core.config
            .update(|c| {
                c.providers.insert(
                    "p06local".into(),
                    ProviderEntry {
                        name: Some("P06 Local".into()),
                        protocol: Some("openai-chat".into()),
                        base_url: Some("http://127.0.0.1:9/v1".into()),
                        models: vec![ModelInfo::new("m1")],
                        ..Default::default()
                    },
                );
                let preset =
                    djg_plugins::config::presets().into_iter().find(|p| p.id == "deepseek").expect("deepseek preset");
                let mut entry = djg_plugins::config::preset_entry(&preset);
                entry.models = vec![djg_plugins::config::guess_model_info("deepseek-v4-flash")];
                c.providers.insert("deepseek".into(), entry);
                c.defaults.provider = Some("deepseek".into());
                c.defaults.model = Some("deepseek-v4-flash".into());
            })
            .unwrap();
    }

    fn world_with(
        cx: &mut TestAppContext,
        tasks: impl FnOnce(&std::path::Path, &std::path::Path) -> Vec<djg_core::schedule::Task>,
    ) -> World {
        // 先知道两个项目的位置，才能把定时任务放进去；数据目录是 boot 里建的，所以项目放在它旁边
        let parent = std::env::temp_dir().join(djg_core::new_id());
        let (a, b) = (parent.join("a"), parent.join("b"));
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();
        let (rig, core) = crate::testkit::boot_with_config(
            &tasks(&a, &b),
            Some(
                r#"[defaults]
provider = "deepseek"
model = "deepseek-v4-flash"

[providers.deepseek]
name = "DeepSeek"
protocol = "openai-chat"
base_url = "https://api.deepseek.com"
api_key_env = "DEEPSEEK_API_KEY"
send_reasoning = true
thinking_param = true
stream_usage = true
max_tokens_field = "max_tokens"

[[providers.deepseek.models]]
id = "deepseek-v4-flash"
name = "DeepSeek V4 Flash"
context_window = 1000000
max_output_tokens = 256000
reasoning = true
images = false
tools = true
"#,
            ),
        );
        setup_providers(&core);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        model.update(cx, |m, _| m.show_active());
        World { _rig: rig, core, model, a, b }
    }

    fn world(cx: &mut TestAppContext) -> World {
        world_with(cx, |_, _| Vec::new())
    }

    impl Drop for World {
        fn drop(&mut self) {
            if let Some(parent) = self.a.parent() {
                fs::remove_dir_all(parent).ok();
            }
        }
    }

    impl World {
        fn browse(&self, cx: &mut TestAppContext, dir: &Path) {
            let dir = dir.to_path_buf();
            self.model.update(cx, |m, cx| m.browse_project(dir, cx));
        }

        fn draft(&self, cx: &mut TestAppContext) -> (Option<ModelRef>, ReasoningEffort) {
            self.model.read_with(cx, |m, _| (m.draft.model.clone(), m.draft.effort))
        }

        fn saved(&self, dir: &Path) -> Option<djg_plugins::workbench::models::ProjectModel> {
            let id = self.core.workbench.project_for(dir).unwrap();
            self.core.workbench.project_model(&id).unwrap()
        }

        fn dialog(&self, cx: &mut TestAppContext, dir: &Path) -> (AnyWindowHandle, Entity<ProjectSettings>) {
            let (model, dir) = (self.model.clone(), dir.to_path_buf());
            let (window, view) = open(cx, move |window, cx| cx.new(|cx| ProjectSettings::new(model, dir, window, cx)));
            cx.run_until_parked();
            draw(cx, window);
            (window, view)
        }
    }

    fn set_limit(cx: &mut TestAppContext, window: AnyWindowHandle, view: &Entity<ProjectSettings>, text: &str) {
        let text = text.to_string();
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |v, cx| v.limit.update(cx, |input, cx| input.set_value(text, window, cx)));
        })
        .unwrap();
    }

    fn commit(cx: &mut TestAppContext, view: &Entity<ProjectSettings>) -> Result<Saved, String> {
        view.update(cx, |v, cx| v.commit(cx))
    }

    #[test]
    fn 上限的写法() {
        assert_eq!(parse_limit(""), Ok(None));
        assert_eq!(parse_limit("   "), Ok(None));
        assert_eq!(parse_limit("32000"), Ok(Some(32_000)));
        assert_eq!(parse_limit(" 32,000 "), Ok(Some(32_000)));
        assert_eq!(parse_limit("32k"), Ok(Some(32_000)));
        assert_eq!(parse_limit("32K"), Ok(Some(32_000)));
        assert_eq!(parse_limit("1m"), Ok(Some(1_000_000)));
        assert_eq!(parse_limit("8000"), Ok(Some(8_000)));
        assert!(parse_limit("7999").is_err(), "below the floor");
        assert!(parse_limit("0").is_err());
        assert!(parse_limit("-5").is_err());
        assert!(parse_limit("abc").is_err());
        assert!(parse_limit("1.5k").is_err(), "whole numbers only");
        assert!(parse_limit("k").is_err());
        assert!(parse_limit("99999999999999999999").is_err(), "overflow is an error, not a wrap");
        assert!(parse_limit("99999999999999999m").is_err());
    }

    #[gpui_kit::test]
    fn 没有偏好的项目打开时跟随全局并显示全局默认(cx: &mut TestAppContext) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (_, view) = w.dialog(cx, &w.a);
        view.read_with(cx, |v, _| {
            assert!(v.follow, "no preference yet, so it follows the global setting");
            assert!(v.saved.is_none() && v.problem.is_none());
            assert_eq!(v.picked, Some(cloud()), "the picker starts from the global default model");
        });
        assert_eq!(w.draft(cx).0, Some(cloud()));
    }

    #[gpui_kit::test]
    fn 指定模型保存后库里有偏好新对话的草稿跟着变换项目再回来也对(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        w.browse(cx, &w.a);
        assert_eq!(w.draft(cx).0, Some(cloud()));
        let (window, view) = w.dialog(cx, &w.a);
        let window_of = |cx: &mut TestAppContext, meta: &djg_core::SessionMeta| {
            w.model.read_with(cx, |m, _| m.context_window(meta))
        };
        // 保存前先读一次用量窗口：界面每帧都读，结果会被缓存，保存之后必须作废
        let before = w.core.harness.new_session(w.a.clone()).unwrap();
        assert_eq!(before.meta().model, Some(cloud()));
        assert_eq!(window_of(cx, &before.meta()), 1_000_000);

        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
            v.set_effort(Some(ReasoningEffort::Low), cx);
        });
        set_limit(cx, window, &view, "32k");
        draw(cx, window);
        assert_eq!(commit(cx, &view), Ok(Saved { waiting_tasks: 0 }));

        let saved = w.saved(&w.a).expect("the preference is stored");
        assert_eq!(
            (saved.model(), saved.reasoning_effort, saved.context_limit),
            (local(), Some(ReasoningEffort::Low), Some(32_000))
        );
        assert_eq!(
            Some(saved.recipient),
            w.core.harness.recipient_for(Some(&local()), None),
            "the confirmed recipient is stored"
        );
        assert_eq!(w.draft(cx), (Some(local()), ReasoningEffort::Low), "the new-chat draft follows at once");
        view.read_with(cx, |v, _| assert!(!v.follow && v.saved.is_some() && v.problem.is_none()));

        // 用量条的窗口也按上限算（这个本地模型没写窗口，默认 128k）
        let session = w.core.harness.new_session(w.a.clone()).unwrap();
        assert_eq!(session.meta().model, Some(local()));
        assert_eq!(window_of(cx, &session.meta()), 32_000, "the cached answer from before saving is gone");
        assert_eq!(window_of(cx, &before.meta()), 1_000_000, "the limit belongs to the preferred model only");
        let other = w.core.harness.new_session(w.b.clone()).unwrap();
        assert_eq!(
            window_of(cx, &other.meta()),
            1_000_000,
            "a project without a preference is untouched (and the cloud model's own window)"
        );

        // 换到没有偏好的项目：草稿回到全局默认；回来又是 A 的
        w.browse(cx, &w.b);
        assert_eq!(w.draft(cx).0, Some(cloud()));
        w.browse(cx, &w.a);
        assert_eq!(w.draft(cx), (Some(local()), ReasoningEffort::Low));
    }

    #[gpui_kit::test]
    fn 同一个项目里手动选的模型保留换项目才重新取(cx: &mut TestAppContext) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (_, view) = w.dialog(cx, &w.a);
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        commit(cx, &view).unwrap();
        assert_eq!(w.draft(cx).0, Some(local()));

        // 用户在新对话里手动换成云端模型
        w.model.update(cx, |m, cx| m.set_model(cloud(), cx));
        assert_eq!(w.draft(cx).0, Some(cloud()));
        // 点同一个项目的「新对话」：还是这个项目，手动选的保留
        w.model.update(cx, |m, cx| m.set_workspace(w.a.clone(), cx));
        assert_eq!(w.draft(cx).0, Some(cloud()), "same project, the explicit pick stays");
        // 去了别的项目再回来：手动选的作废，回到项目偏好
        w.browse(cx, &w.b);
        w.browse(cx, &w.a);
        assert_eq!(w.draft(cx).0, Some(local()));
    }

    #[gpui_kit::test]
    fn 恢复为跟随全局会清掉偏好草稿回到全局默认(cx: &mut TestAppContext) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (_, view) = w.dialog(cx, &w.a);
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        commit(cx, &view).unwrap();
        assert!(w.saved(&w.a).is_some());

        view.update(cx, |v, cx| v.set_follow(true, cx));
        assert_eq!(commit(cx, &view), Ok(Saved::default()));
        assert!(w.saved(&w.a).is_none(), "nothing is left behind");
        assert_eq!(w.draft(cx).0, Some(cloud()));
        view.read_with(cx, |v, _| assert!(v.follow && v.saved.is_none()));
        // 再保存一次「跟随全局」也没有问题
        assert!(commit(cx, &view).is_ok());
    }

    #[gpui_kit::test]
    fn 写得不对的上限保存失败且库里原样不动(cx: &mut TestAppContext) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (window, view) = w.dialog(cx, &w.a);
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        set_limit(cx, window, &view, "lots");
        assert!(commit(cx, &view).is_err());
        assert!(w.saved(&w.a).is_none());
        set_limit(cx, window, &view, "100");
        assert!(commit(cx, &view).unwrap_err().contains("8000"), "the floor is spelled out");
        assert!(w.saved(&w.a).is_none());
        assert_eq!(w.draft(cx).0, Some(cloud()), "the draft did not change either");

        // 改好就能存；再改坏，库里留着上一次存的
        set_limit(cx, window, &view, "16000");
        commit(cx, &view).unwrap();
        set_limit(cx, window, &view, "x");
        assert!(commit(cx, &view).is_err());
        assert_eq!(w.saved(&w.a).unwrap().context_limit, Some(16_000));

        // 表单上的错误显示在对话框里
        view.update(cx, |v, cx| {
            v.error = Some("bad".into());
            cx.notify();
        });
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn 偏好失效时对话框和输入框说明原因并且不能开新对话修好后恢复(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (window, view) = w.dialog(cx, &w.a);
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        commit(cx, &view).unwrap();
        assert_eq!(w.model.read_with(cx, |m, _| m.draft_problem().cloned()), None);

        // 本机服务商从设置里删掉了
        w.core.config.update(|c| c.providers.shift_remove("p06local").map(|_| ()).unwrap_or_default()).unwrap();
        w.model.update(cx, |m, cx| m.config_changed(cx));
        let problem = w.model.read_with(cx, |m, _| m.draft_problem().cloned());
        assert!(matches!(problem, Some(PreferenceProblem::ProviderGone(_))), "{problem:?}");
        assert_eq!(w.draft(cx).0, Some(cloud()), "the draft shows the global default meanwhile");

        // 输入框的模型按钮画出警告（只看画得出来，文字由 `draft_problem` 的测试保证）
        let (composer_window, _) = {
            let model = w.model.clone();
            open(cx, move |window, cx| cx.new(|cx| crate::composer::Composer::new(model, window, cx)))
        };
        draw(cx, composer_window);

        // 真发消息：被拒绝并说明原因，没有悄悄发去云端，也没有开出会话
        let before = w.core.harness.list_sessions().len();
        let error = w.model.update(cx, |m, cx| m.send("hello".into(), false, cx)).unwrap_err();
        assert_eq!(Some(error), w.model.read_with(cx, |m, _| m.draft_problem().map(ToString::to_string)));
        assert_eq!(w.core.harness.list_sessions().len(), before);
        assert!(w.model.read_with(cx, |m, _| m.selected().is_none()));

        // 对话框里看得到同一个原因，画得出来
        view.update(cx, |v, cx| v.load(None, cx));
        view.read_with(cx, |v, _| assert!(matches!(v.problem, Some(PreferenceProblem::ProviderGone(_)))));
        draw(cx, window);

        // 改回跟随全局：问题消失，草稿恢复，可以发消息了（不真发，只看能不能开出会话）
        view.update(cx, |v, cx| v.set_follow(true, cx));
        commit(cx, &view).unwrap();
        assert_eq!(w.model.read_with(cx, |m, _| m.draft_problem().cloned()), None);
        assert!(w.core.harness.new_session(w.a.clone()).is_ok());
    }

    #[gpui_kit::test]
    fn 服务商回来后偏好自己恢复(cx: &mut TestAppContext) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (_, view) = w.dialog(cx, &w.a);
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        commit(cx, &view).unwrap();
        let provider = w.core.config.get().providers.get("p06local").cloned().unwrap();
        w.core.config.update(|c| c.providers.shift_remove("p06local").map(|_| ()).unwrap_or_default()).unwrap();
        w.model.update(cx, |m, cx| m.config_changed(cx));
        assert!(w.model.read_with(cx, |m, _| m.draft_problem().is_some()));

        // 同样的服务商、同样的地址回来了：指纹没变，不需要重新确认
        w.core.config.update(|c| c.providers.insert("p06local".into(), provider)).unwrap();
        w.model.update(cx, |m, cx| m.config_changed(cx));
        assert!(w.model.read_with(cx, |m, _| m.draft_problem().is_none()));
        assert_eq!(w.draft(cx).0, Some(local()));
    }

    #[gpui_kit::test]
    fn 换了地址要重新确认重新保存才算数(cx: &mut TestAppContext) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (_, view) = w.dialog(cx, &w.a);
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        commit(cx, &view).unwrap();

        w.core
            .config
            .update(|c| {
                if let Some(entry) = c.providers.get_mut("p06local") {
                    entry.base_url = Some("https://elsewhere.example/v1".into());
                }
            })
            .unwrap();
        w.model.update(cx, |m, cx| m.config_changed(cx));
        let problem = w.model.read_with(cx, |m, _| m.draft_problem().cloned());
        assert!(matches!(problem, Some(PreferenceProblem::RecipientChanged(_))), "{problem:?}");

        // 用户在项目设置里看清新地址，重新保存，新的指纹才被认下
        view.update(cx, |v, cx| v.load(None, cx));
        view.update(cx, |v, cx| v.set_follow(false, cx));
        commit(cx, &view).unwrap();
        assert!(w.model.read_with(cx, |m, _| m.draft_problem().is_none()));
        assert_eq!(w.draft(cx).0, Some(local()));
    }

    #[gpui_kit::test]
    fn 没有单独选模型的定时任务在偏好换了接收方后要先确认(cx: &mut TestAppContext) {
        let w = world_with(cx, |a, b| vec![task("on-a", a, None), task("on-b", b, None)]);
        w.browse(cx, &w.a);
        let (_, view) = w.dialog(cx, &w.a);
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        // A 项目的任务原来发给云端，现在项目改成本机：要重新确认；B 项目不受影响
        assert_eq!(commit(cx, &view), Ok(Saved { waiting_tasks: 1 }));
        let on_a = w.core.schedules.get("task-on-a").unwrap();
        let on_b = w.core.schedules.get("task-on-b").unwrap();
        assert!(w.core.schedules.recipient_changed(&on_a));
        assert!(!w.core.schedules.recipient_changed(&on_b));
    }

    #[gpui_kit::test]
    fn 项目登记不上时保存失败并说明原因(cx: &mut TestAppContext) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (_, view) = w.dialog(cx, &w.a);
        view.update(cx, |v, _| v.project = Err("db is read-only".into()));
        // 跟随全局（什么都不用写）和指定模型两种都一样：库用不了就不假装保存成功
        assert_eq!(commit(cx, &view), Err("db is read-only".to_string()));
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        assert_eq!(commit(cx, &view), Err("db is read-only".to_string()));
        assert!(w.saved(&w.a).is_none());
    }

    #[gpui_kit::test]
    fn 偏好选的接收方和原来一样时定时任务不用重新确认(cx: &mut TestAppContext) {
        let w = world_with(cx, |a, _| vec![task("on-a", a, None)]);
        w.browse(cx, &w.a);
        let (_, view) = w.dialog(cx, &w.a);
        // 项目指定的就是全局默认的那个云端模型，只是多了一个上限：对话内容发给谁没有变
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(cloud(), cx);
        });
        assert_eq!(commit(cx, &view), Ok(Saved { waiting_tasks: 0 }));
        let on_a = w.core.schedules.get("task-on-a").unwrap();
        assert!(!w.core.schedules.recipient_changed(&on_a));
    }

    #[gpui_kit::test]
    fn 项目设置在三种状态下都画得出来(cx: &mut TestAppContext) {
        let w = world(cx);
        w.browse(cx, &w.a);
        let (window, view) = w.dialog(cx, &w.a);
        draw(cx, window);
        view.update(cx, |v, cx| {
            v.set_follow(false, cx);
            v.pick(local(), cx);
        });
        draw(cx, window);
        view.update(cx, |v, cx| {
            v.set_effort(Some(ReasoningEffort::Max), cx);
            v.error = Some("oops".into());
            cx.notify();
        });
        draw(cx, window);
    }
}
