//! 还没有会话时的主区：说明、工作文件夹、第一次使用的密钥设置与几个起手的话。

use djg_core::ModelRef;
use djg_plugins::config::{AppMode, DEEPSEEK_ID, ProviderPreset, preset_entry};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;

use crate::kit::{self, card, hint, note};
use crate::model::{Model, ModelEvent};
use crate::prelude::*;
use crate::settings::{SettingsTab, update_config};
use crate::sidebar::pick_folder;

/// 选了项目时的起手话：点一下就把这段话填进输入框。
fn suggestions() -> [(&'static str, &'static str, &'static str); 3] {
    [
        (
            ::djg_l10n::t!("梳理项目结构"),
            ::djg_l10n::t!("读一遍代码，讲清楚模块怎么分工"),
            ::djg_l10n::t!("请先浏览这个项目，说明它的整体结构、主要模块以及它们是怎么协作的。"),
        ),
        (
            ::djg_l10n::t!("定位并修复问题"),
            ::djg_l10n::t!("先找原因，再做最小的改动"),
            ::djg_l10n::t!(
                "项目里有个问题：（请在这里描述现象）。请先定位原因，再给出最小的修复，并运行相关测试确认。"
            ),
        ),
        (
            ::djg_l10n::t!("补充单元测试"),
            ::djg_l10n::t!("覆盖主要分支与边界情况"),
            ::djg_l10n::t!("请为（模块或函数名）补充单元测试，覆盖主要分支和边界情况，并运行确认通过。"),
        ),
    ]
}

/// 没选项目（全局任务）时的起手话：不限于写代码。
fn global_suggestions() -> [(&'static str, &'static str, &'static str); 3] {
    [
        (
            ::djg_l10n::t!("整理一个文件夹"),
            ::djg_l10n::t!("先看清有什么，给出方案再动手"),
            ::djg_l10n::t!("请帮我整理（文件夹路径）里的文件：先看看里面有什么，给出归类方案，我确认之后再动手。"),
        ),
        (
            ::djg_l10n::t!("查资料并总结"),
            ::djg_l10n::t!("上网查，整理成几条要点"),
            ::djg_l10n::t!("请帮我查一下（主题），对比主要的做法或方案，整理成一份简短的要点，并附上来源。"),
        ),
        (
            ::djg_l10n::t!("写个小脚本"),
            ::djg_l10n::t!("说清需求，它来写并跑通"),
            ::djg_l10n::t!("请写一个脚本：（描述需求）。放在一个新建的子文件夹里，并运行确认它能用。"),
        ),
    ]
}

/// 办公模式下的起手话：聚焦文档、资料调研与文件整理。
fn work_suggestions() -> [(&'static str, &'static str, &'static str); 3] {
    [
        (
            ::djg_l10n::t!("整理文档与文件夹"),
            ::djg_l10n::t!("先看清里面有什么，给出归类或汇总方案再动手"),
            ::djg_l10n::t!(
                "请帮我整理（文件夹路径）里的文件：先看看里面有什么，给出归类或汇总方案，我确认之后再动手。"
            ),
        ),
        (
            ::djg_l10n::t!("调研主题并出报告"),
            ::djg_l10n::t!("上网查资料，整理成结构化要点并附来源"),
            ::djg_l10n::t!("请帮我调研一下（主题），对比主要观点与方案，整理成一份清晰的文档并附上来源。"),
        ),
        (
            ::djg_l10n::t!("分析表格或文档"),
            ::djg_l10n::t!("拖入 PDF、Word、Excel 或 PPT，提炼结论或改写"),
            ::djg_l10n::t!("请先阅读我附上的文件，提炼核心结论和关键数据，并列出值得注意的问题。"),
        ),
    ]
}

/// 首次使用引导走到哪一步。只记在内存里：重启以后按有没有可用的模型重新判断，不会反复弹。
#[derive(Clone, PartialEq)]
enum Stage {
    /// 选一种方式：添加模型服务、使用检测到的密钥、离线演示。
    Choose,
    /// 密钥存好了，还没测过连接。
    Saved,
    Testing,
    /// 测试通过，里面是回复的模型名。
    Connected(String),
    /// 测试没通过，里面是原因。
    Failed(String),
    /// 引导走完了（或者点了「稍后再说」）。
    Done,
}

/// 网址里的域名：`https://api.deepseek.com/v1` → `api.deepseek.com`。
fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    rest.split(['/', ':', '?']).next().unwrap_or(rest)
}

pub struct Welcome {
    model: Entity<Model>,
    provider_id: String,
    detected_keys: Vec<ProviderPreset>,
    key: Entity<InputState>,
    stage: Stage,
    test_gen: u64,
    _subs: Vec<Subscription>,
}

impl Welcome {
    pub fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let provider_id = model.read(cx).providers().first().map(|p| p.id.clone()).unwrap_or_default();
        let key = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(::djg_l10n::t!("粘贴你的 API Key")));
        let subs = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            cx.subscribe_in(&key, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.save_key(window, cx);
                }
            }),
        ];
        let mut welcome =
            Self { model, provider_id, detected_keys: Vec::new(), key, stage: Stage::Choose, test_gen: 0, _subs: subs };
        welcome.refresh_detected_keys(cx);
        welcome
    }

    fn refresh_detected_keys(&mut self, cx: &mut Context<Self>) {
        let config = self.model.read(cx).core.config.clone();
        cx.spawn(async move |this, cx| {
            let found = cx.background_executor().spawn(async move { config.detected_preset_keys() }).await;
            let _ = this.update(cx, |this, cx| {
                this.detected_keys = found;
                cx.notify();
            });
        })
        .detach();
    }

    fn add_detected_preset(&mut self, preset: ProviderPreset, window: &mut Window, cx: &mut Context<Self>) {
        let entry = preset_entry(&preset);
        let id = preset.id.to_string();
        let name = preset.name;
        let saved_id = id.clone();
        update_config(&self.model, window, cx, move |c| {
            c.providers.entry(saved_id).or_insert(entry);
        });
        self.provider_id = id;
        self.detected_keys.retain(|p| p.id != preset.id);
        kit::ok(window, cx, ::djg_l10n::t!("已添加 {name}"; name: name));
        cx.notify();
    }

    fn active_provider_id(&self, m: &Model) -> String {
        if m.provider(&self.provider_id).is_some() {
            self.provider_id.clone()
        } else {
            m.providers()
                .iter()
                .find(|p| !p.models.is_empty())
                .or_else(|| m.providers().first())
                .map(|p| p.id.clone())
                .unwrap_or_default()
        }
    }

    fn save_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.key.read(cx).value().trim().to_string();
        if key.is_empty() {
            kit::warn(window, cx, ::djg_l10n::t!("先粘贴密钥"));
            return;
        }
        let pid = self.active_provider_id(self.model.read(cx));
        if pid.is_empty() {
            kit::warn(window, cx, ::djg_l10n::t!("请先添加一个模型服务"));
            return;
        }
        self.provider_id = pid.clone();
        let saved = self.model.read(cx).core.config.credentials().set(&pid, &key);
        match saved {
            Ok(()) => {
                self.key.update(cx, |input, cx| input.set_value("", window, cx));
                self.model.update(cx, |m, cx| m.config_changed(cx));
                self.test_gen += 1;
                self.stage = Stage::Saved;
                cx.notify();
                kit::ok(window, cx, ::djg_l10n::t!("密钥已保存。"));
            }
            Err(e) => kit::fail(window, cx, ::djg_l10n::t!("保存密钥失败：{e}"; e: e)),
        }
    }

    /// 向选中的服务商发一条很短的消息，看密钥和网络通不通。只在用户点了「测试连接」之后才发。
    fn test_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (pid, harness, target) = {
            let m = self.model.read(cx);
            let pid = self.active_provider_id(m);
            let first = m.provider(&pid).and_then(|p| p.models.first().map(|model| model.id.clone()));
            (pid.clone(), m.core.harness.clone(), first.map(|id| ModelRef::new(pid, id)))
        };
        self.provider_id = pid;
        let Some(target) = target else {
            self.stage = Stage::Failed(::djg_l10n::t!("找不到可测试的模型。").to_string());
            return cx.notify();
        };
        self.test_gen += 1;
        let ticket = self.test_gen;
        self.stage = Stage::Testing;
        cx.notify();
        let label = target.model.clone();
        let (send, result) = tokio::sync::oneshot::channel();
        let request_harness = harness.clone();
        harness.spawn(async move {
            let _ = send.send(request_harness.test_model(&target).await);
        });
        cx.spawn_in(window, async move |this, cx| {
            let stage = match result.await {
                Ok(Ok(())) => Stage::Connected(label),
                Ok(Err(e)) => Stage::Failed(e.to_string()),
                Err(e) => Stage::Failed(e.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                if this.test_gen != ticket {
                    return;
                }
                this.stage = stage;
                cx.notify();
            });
        })
        .detach();
    }

    /// 点「稍后再说」：欢迎页不再放引导卡片；设置的「关于」里还能打开离线演示。
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.test_gen += 1;
        self.stage = Stage::Done;
        update_config(&self.model, window, cx, |c| c.ui.onboarding_dismissed = true);
        cx.notify();
    }

    /// 首次使用的引导卡片：选一种方式 → 保存密钥 → 测试连接。该不该显示由调用方判断。
    fn onboarding_card(&self, cx: &mut Context<Self>) -> Div {
        let this = cx.entity();
        let model = self.model.clone();
        let (active_id, provider_name, host, model_name, needs_key, providers, has_any_provider, detected) = {
            let m = self.model.read(cx);
            let has_any_provider = !m.providers().is_empty();
            let list: Vec<(String, String)> =
                m.providers().iter().filter(|p| !p.models.is_empty()).map(|p| (p.id.clone(), p.name.clone())).collect();
            let active_id = self.active_provider_id(m);
            let provider = m.provider(&active_id);
            let detected: Vec<ProviderPreset> =
                self.detected_keys.iter().filter(|preset| m.provider(preset.id).is_none()).cloned().collect();
            (
                active_id.clone(),
                provider.map(|p| p.name.clone()).unwrap_or(active_id),
                provider.map(|p| host_of(&p.base_url).to_string()).unwrap_or_default(),
                provider
                    .and_then(|p| p.models.first())
                    .map(|model| model.display_name().to_string())
                    .unwrap_or_default(),
                provider.is_none_or(|p| !p.local),
                list,
                has_any_provider,
                detected,
            )
        };
        let has_providers = !providers.is_empty();
        let provider_pills =
            h_flex().gap_1p5().flex_wrap().children(providers.into_iter().enumerate().map(|(ix, (id, name))| {
                let selected = id == active_id;
                let this = this.clone();
                let btn = Button::new(("welcome-provider", ix)).xsmall().label(name);
                if selected { btn.primary() } else { btn.outline() }.on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.provider_id = id.clone();
                        cx.notify();
                    });
                })
            }));
        let detected_prompts = detected.into_iter().enumerate().map(|(ix, preset)| {
            let this = this.clone();
            let env = preset.api_key_env;
            let name = preset.name;
            h_flex()
                .gap_2()
                .items_center()
                .justify_between()
                .p_2p5()
                .rounded(px(8.))
                .border_1()
                .border_color(cx.theme().border)
                .child(div().flex_1().min_w_0().child(hint(
                    ::djg_l10n::t!(
                        "检测到环境变量 {env}（不会自动读取或启用）。如需使用 {name}，请点击添加。";
                        env: env,
                        name: name
                    ),
                    cx,
                )))
                .child(
                    Button::new(("welcome-use-detected", ix))
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("添加 {name}"; name: name))
                        .on_click(move |_, window, cx| {
                            let preset = preset.clone();
                            this.update(cx, |this, cx| this.add_detected_preset(preset, window, cx));
                        }),
                )
        });
        let later = {
            let this = this.clone();
            Button::new("welcome-later")
                .link()
                .small()
                .label(::djg_l10n::t!("稍后再说"))
                .on_click(move |_, window, cx| this.update(cx, |this, cx| this.dismiss(window, cx)))
        };
        let add_provider = {
            let model = model.clone();
            Button::new("welcome-add-provider")
                .primary()
                .label(::djg_l10n::t!("添加模型服务…"))
                .on_click(move |_, window, cx| crate::settings::add_provider_dialog(model.clone(), window, cx))
        };
        let settings = {
            let model = model.clone();
            Button::new("welcome-check-settings")
                .link()
                .small()
                .label(::djg_l10n::t!("其他服务商与本地模型…"))
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.show_settings_tab(SettingsTab::Models, cx)))
        };
        let import_tools = {
            let model = model.clone();
            Button::new("welcome-import-tools")
                .link()
                .small()
                .label(::djg_l10n::t!("从其他工具导入…"))
                .on_click(move |_, window, cx| crate::import_tools::open_scan_dialog(model.clone(), window, cx))
        };
        let demo = {
            let model = model.clone();
            Button::new("welcome-demo")
                .link()
                .small()
                .label(::djg_l10n::t!("离线演示（不需要密钥）"))
                .on_click(move |_, window, cx| crate::demo::open(model.clone(), window, cx))
        };
        let card = card(cx).w_full().max_w(px(520.));
        match &self.stage {
            Stage::Choose | Stage::Done if !has_any_provider => card
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("先连接一个模型")))
                .child(hint(
                    ::djg_l10n::t!("还没有配置模型服务。你可以添加云端 API 或本地模型，也可以先体验离线演示。"),
                    cx,
                ))
                .children(detected_prompts)
                .child(h_flex().gap_3().items_center().flex_wrap().child(add_provider).child(demo).child(later)),
            Stage::Choose | Stage::Done if !has_providers => card
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("先连接一个模型")))
                .child(hint(
                    ::djg_l10n::t!(
                        "已添加 {provider}，还没有可用模型。请前往设置获取或添加模型。";
                        provider: provider_name
                    ),
                    cx,
                ))
                .children(detected_prompts)
                .child(
                    h_flex()
                        .gap_3()
                        .items_center()
                        .flex_wrap()
                        .child({
                            let model = model.clone();
                            Button::new("welcome-open-models")
                                .primary()
                                .label(::djg_l10n::t!("前往设置…"))
                                .on_click(move |_, _, cx| {
                                    model.update(cx, |m, cx| m.show_settings_tab(SettingsTab::Models, cx))
                                })
                        })
                        .child(demo)
                        .child(later),
                ),
            Stage::Choose | Stage::Done => card
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("先连接一个模型")))
                .child(provider_pills)
                .children(detected_prompts)
                .child(hint(
                    ::djg_l10n::t!(
                        "使用 {provider}（{model} · {host}）。密钥只保存在本机；使用时，你的对话和被读取的文件内容会发送给 {host}。";
                        provider: provider_name,
                        model: model_name,
                        host: host
                    ),
                    cx,
                ))
                .when(needs_key, |card| {
                    card.child(h_flex().gap_2().child(div().flex_1().child(Input::new(&self.key))).child({
                        let this = this.clone();
                        Button::new("welcome-save-key")
                            .primary()
                            .label(::djg_l10n::t!("保存"))
                            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.save_key(window, cx)))
                    }))
                })
                .when(!needs_key, |card| {
                    card.child(h_flex().gap_2().items_center().child(Self::test_button(&this, false)))
                })
                .child(
                    h_flex()
                        .gap_3()
                        .flex_wrap()
                        .when(active_id == DEEPSEEK_ID, |row| {
                            row.child(
                                Button::new("welcome-get-key")
                                    .link()
                                    .small()
                                    .label(::djg_l10n::t!("获取 API Key"))
                                    .on_click(|_, _, cx| cx.open_url("https://platform.deepseek.com/api_keys")),
                            )
                        })
                        .child(import_tools)
                        .child(settings)
                        .child(demo)
                        .child(later),
                ),
            Stage::Saved => card
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("密钥已保存")))
                .child(hint(
                    ::djg_l10n::t!(
                        "测试会向 {host} 发送一条很短的消息（模型 {model}），可能产生极少量费用。";
                        host: host,
                        model: model_name
                    ),
                    cx,
                ))
                .child(
                    h_flex().gap_3().items_center().child(Self::test_button(&this, false)).child(later),
                ),
            Stage::Testing => card.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Spinner::new().xsmall().color(cx.theme().primary))
                    .child(hint(::djg_l10n::t!("正在测试连接…"), cx)),
            ),
            Stage::Connected(label) => card
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("连接成功")))
                .child(hint(::djg_l10n::t!("模型 {label} 已成功回复。可以开始用了。"; label: label.clone()), cx))
                .child(h_flex().gap_3().child({
                    let this = this.clone();
                    Button::new("welcome-start")
                        .primary()
                        .label(::djg_l10n::t!("开始使用"))
                        .on_click(move |_, _, cx| {
                            this.update(cx, |this, cx| {
                                this.stage = Stage::Done;
                                cx.notify();
                            })
                        })
                })),
            Stage::Failed(why) => card
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("没有连通")))
                .child(div().text_xs().text_color(cx.theme().danger).child(why.clone()))
                .child(h_flex().gap_3().items_center().child(Self::test_button(&this, true)).child(import_tools).child(settings).child(later)),
        }
    }

    fn test_button(this: &Entity<Self>, retry: bool) -> Button {
        let this = this.clone();
        Button::new("welcome-test")
            .primary()
            .label(if retry { ::djg_l10n::t!("重试") } else { ::djg_l10n::t!("测试连接") })
            .on_click(move |_, window, cx| this.update(cx, |this, cx| this.test_connection(window, cx)))
    }

    /// 首次打开软件时的「办公 / 编程」模式选择页。
    fn mode_selection_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let model = self.model.clone();
        let make_card = |id: &'static str,
                         mode: AppMode,
                         icon: IconName,
                         title: &'static str,
                         subtitle: &'static str,
                         bullets: [&'static str; 3],
                         cta: &'static str| {
            let model_card = model.clone();
            let model_btn = model.clone();
            v_flex()
                .id(id)
                .flex_1()
                .min_w_0()
                .gap_3()
                .p_5()
                .rounded(px(14.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .cursor_pointer()
                .hover(|style| style.bg(theme.muted.opacity(0.45)).border_color(theme.primary.opacity(0.6)))
                .on_click(move |_, window, cx| match model_card.update(cx, |m, cx| m.set_app_mode(mode, true, cx)) {
                    Ok(()) => crate::import_tools::prompt_startup_import(model_card.clone(), window, cx),
                    Err(e) => kit::fail(window, cx, e),
                })
                .child(
                    h_flex()
                        .gap_2p5()
                        .items_center()
                        .child(
                            div()
                                .size(px(36.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(10.))
                                .bg(theme.primary.opacity(0.12))
                                .child(Icon::new(icon).size_5().text_color(theme.primary)),
                        )
                        .child(
                            v_flex()
                                .gap_0p5()
                                .child(div().text_base().font_semibold().child(title))
                                .child(note(subtitle, cx)),
                        ),
                )
                .child(v_flex().gap_1p5().flex_1().children(bullets.into_iter().map(|line| {
                    h_flex()
                        .gap_2()
                        .items_start()
                        .child(div().mt(px(2.)).child(Icon::new(IconName::Check).size_3p5().text_color(theme.primary)))
                        .child(div().flex_1().text_xs().text_color(theme.muted_foreground).child(line))
                })))
                .child(Button::new(SharedString::from(format!("{id}-btn"))).primary().label(cta).on_click(
                    move |_, window, cx| {
                        cx.stop_propagation();
                        match model_btn.update(cx, |m, cx| m.set_app_mode(mode, true, cx)) {
                            Ok(()) => crate::import_tools::prompt_startup_import(model_btn.clone(), window, cx),
                            Err(e) => kit::fail(window, cx, e),
                        }
                    },
                ))
        };

        let work_card = make_card(
            "onboarding-mode-work",
            AppMode::Work,
            IconName::FileText,
            ::djg_l10n::t!("办公模式"),
            ::djg_l10n::t!("写文档、查资料、整理文件、定时办杂事"),
            [
                ::djg_l10n::t!("界面简洁，隐藏 Git、终端与代码指标等开发工具"),
                ::djg_l10n::t!("默认在通用工作文件夹开始，支持 PDF 与 Office 文档"),
                ::djg_l10n::t!("保留联网调研、内置浏览器、定时任务与本次文件视图"),
            ],
            ::djg_l10n::t!("使用办公模式"),
        );

        let coding_card = make_card(
            "onboarding-mode-coding",
            AppMode::Coding,
            IconName::SquareTerminal,
            ::djg_l10n::t!("编程模式"),
            ::djg_l10n::t!("读代码、改 Bug、做项目、跑测试与 Git"),
            [
                ::djg_l10n::t!("完整开发工作台，保留文件树、Git 与内置终端"),
                ::djg_l10n::t!("支持 Diff 审查、独立工作目录（Worktree）与命令沙箱"),
                ::djg_l10n::t!("提供多项目工作台、任务路由与实时用量指标"),
            ],
            ::djg_l10n::t!("使用编程模式"),
        );

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_6()
            .px_8()
            .pb_10()
            .child(img("brand/icon.png").size(px(72.)))
            .child(
                v_flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().text_size(px(26.)).font_semibold().child(::djg_l10n::t!("选择你的使用模式")))
                    .child(hint(::djg_l10n::t!("两种模式共用同一套 AI 引擎，只是界面和侧重点不同。"), cx)),
            )
            .child(h_flex().w_full().max_w(px(720.)).gap_4().items_stretch().child(work_card).child(coding_card))
            .child(note(::djg_l10n::t!("对话、文件与配置完全互通，随时可在「设置 → 通用」中切换。"), cx))
            .into_any_element()
    }
}

impl Render for Welcome {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.clone();
        let (workspace, global, needs_setup, dismissed, recent, demo, is_work, needs_mode, active_ws, all_ws) = {
            let m = self.model.read(cx);
            let config = m.core.config.get();
            (
                m.workspace.clone(),
                m.is_global(&m.workspace),
                m.needs_setup(),
                config.ui.onboarding_dismissed,
                m.recent_project_paths(),
                m.demo,
                m.is_work_mode(),
                m.needs_mode_selection(),
                m.workspace_entry(&m.workspace).filter(|e| e.enabled).cloned(),
                m.workspace_entries().iter().filter(|e| e.enabled).cloned().collect::<Vec<_>>(),
            )
        };
        // 离线演示窗口里的欢迎页只留一句话：上面的引导已经说了下一步该做什么
        if demo {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .px_8()
                .child(img("brand/icon.png").size(px(56.)))
                .child(hint(::djg_l10n::t!("按上面的提示开始。这里的一切都是演示，不会碰你的文件。"), cx))
                .into_any_element();
        }
        if needs_mode {
            return self.mode_selection_view(cx);
        }

        let folder_label = if let Some(entry) = &active_ws {
            if entry.folders.is_empty() {
                ::djg_l10n::t!("{}（工作区）", entry.name)
            } else {
                ::djg_l10n::t!("{} · {} 个目录", entry.name, entry.folders.len())
            }
        } else if global {
            ::djg_l10n::t!("{}（不选择项目）", crate::model::global_label())
        } else {
            kit::tilde(&workspace)
        };
        let folder_tip = if let Some(entry) = &active_ws {
            self.model.read(cx).workspace_summary(&entry.path).unwrap_or_else(|| entry.name.clone())
        } else if global {
            ::djg_l10n::t!("全局任务使用默认工作文件夹，可在设置里更改。").to_string()
        } else {
            ::djg_l10n::t!("新对话的工作文件夹。实际访问范围取决于权限模式和沙箱设置。").to_string()
        };
        let folder_icon = if active_ws.is_some() {
            IconName::Layers
        } else if global {
            IconName::Globe
        } else {
            IconName::FolderOpen
        };
        let folder_menu = {
            let model = model.clone();
            let current_ws_id = active_ws.as_ref().map(|e| e.id.clone());
            Button::new("welcome-folder")
                .small()
                .outline()
                .icon(folder_icon)
                .label(folder_label)
                .tooltip(folder_tip)
                .dropdown_caret(true)
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.min_w(px(280.));
                    for entry in &all_ws {
                        let model = model.clone();
                        let id = entry.id.clone();
                        let label = if entry.folders.is_empty() {
                            entry.name.clone()
                        } else {
                            format!("{} ({})", entry.name, entry.folders.len())
                        };
                        menu = menu.item(
                            PopupMenuItem::new(label)
                                .icon(IconName::Layers)
                                .checked(current_ws_id.as_deref() == Some(entry.id.as_str()))
                                .on_click(move |_, window, cx| {
                                    crate::workspace_dialog::activate(&model, &id, window, cx);
                                }),
                        );
                    }
                    {
                        let model = model.clone();
                        menu =
                            menu.item(PopupMenuItem::new(::djg_l10n::t!("新建工作区…")).icon(IconName::Plus).on_click(
                                move |_, window, cx| crate::workspace_dialog::create(model.clone(), window, cx),
                            ));
                    }
                    menu = menu.item(PopupMenuItem::separator());
                    {
                        let model = model.clone();
                        menu = menu.item(
                            PopupMenuItem::new(::djg_l10n::t!("不选择项目（全局任务）"))
                                .icon(IconName::Globe)
                                .checked(global)
                                .on_click(move |_, window, cx| {
                                    if let Err(e) = model.update(cx, |m, cx| m.start_global_chat(cx)) {
                                        kit::fail(window, cx, e);
                                    }
                                }),
                        );
                    }
                    {
                        let model = model.clone();
                        menu = menu.item(
                            PopupMenuItem::new(::djg_l10n::t!("选择其他文件夹…"))
                                .icon(IconName::FolderPlus)
                                .on_click(move |_, _, cx| pick_folder(model.clone(), true, cx)),
                        );
                    }
                    for picked in recent.iter().take(8) {
                        let model = model.clone();
                        let picked = picked.clone();
                        menu = menu.item(PopupMenuItem::new(kit::tilde(&picked)).on_click(move |_, _, cx| {
                            let picked = picked.clone();
                            model.update(cx, |m, cx| m.set_workspace(picked, cx))
                        }));
                    }
                    menu
                })
        };
        let folder_bar = h_flex().gap_2().items_center().flex_wrap().justify_center().child(folder_menu).when_some(
            active_ws.clone(),
            |bar, entry| {
                let (m_links, p_links) = (model.clone(), entry.path.clone());
                let (m_notes, id_notes) = (model.clone(), entry.id.clone());
                bar.child(
                    Button::new("welcome-ws-links")
                        .small()
                        .ghost()
                        .icon(IconName::FolderPlus)
                        .label(::djg_l10n::t!("关联目录"))
                        .on_click(move |_, window, cx| {
                            crate::workspace_dialog::open(m_links.clone(), p_links.clone(), window, cx)
                        }),
                )
                .child(
                    Button::new("welcome-ws-notes")
                        .small()
                        .ghost()
                        .icon(IconName::FileText)
                        .label("workspace.md")
                        .on_click(move |_, window, cx| {
                            crate::workspace_dialog::open_notes(m_notes.clone(), id_notes.clone(), window, cx)
                        }),
                )
            },
        );

        // 还没有可用的模型（且没点过「稍后再说」）时放引导卡片；引导走到一半（刚存了密钥、测试中）也继续放着
        let show_card = match self.stage {
            Stage::Choose => needs_setup && !dismissed,
            Stage::Done => false,
            _ => true,
        };
        let setup_card = show_card.then(|| self.onboarding_card(cx));
        let theme = cx.theme();

        let starters: &[(&str, &str, &str)] = if is_work {
            &work_suggestions()
        } else if global {
            &global_suggestions()
        } else {
            &suggestions()
        };
        let suggestions = h_flex().w_full().max_w(px(780.)).gap_3().items_stretch().children(
            starters.iter().enumerate().map(|(ix, (title, sub, text))| {
                let model = model.clone();
                let text = text.to_string();
                v_flex()
                    .id(("suggestion", ix))
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .p_3p5()
                    .rounded(px(12.))
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .hover(|style| style.bg(theme.muted.opacity(0.6)).border_color(theme.primary.opacity(0.5)))
                    .on_click(move |_, _, cx| {
                        let text = text.clone();
                        model.update(cx, |_, cx| cx.emit(ModelEvent::Fill(text)))
                    })
                    .child(div().text_sm().font_medium().child(*title))
                    .child(note(*sub, cx))
            }),
        );

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_5()
            .px_8()
            .pb_10()
            .child(img("brand/icon.png").size(px(80.)))
            .child(
                v_flex()
                    .items_center()
                    .gap_1p5()
                    .child(div().text_size(px(26.)).font_semibold().child(::djg_l10n::t!("今天想拿个什么大结果？")))
                    .child(hint(
                        if is_work {
                            ::djg_l10n::t!(
                                "写文档、查资料、整理文件、定时汇总。文件保存在本机；发给模型的对话和附件内容会交给所选模型服务处理，关键操作先问你。"
                            )
                        } else {
                            ::djg_l10n::t!(
                                "提个小要求就行。按项目管对话、看 diff 核对改动，关键操作先问你，重复的活交给定时任务。"
                            )
                        },
                        cx,
                    )),
            )
            .child(folder_bar)
            .children(setup_card)
            .child(suggestions)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{Stage, Welcome};
    use crate::model::Model;
    use crate::testkit::{boot, draw, open};

    #[gpui_kit::test]
    fn every_onboarding_stage_draws(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, welcome) = open(cx, |window, cx| cx.new(|cx| Welcome::new(model.clone(), window, cx)));
        for stage in [
            Stage::Choose,
            Stage::Saved,
            Stage::Testing,
            Stage::Connected("deepseek-v4-flash".into()),
            Stage::Failed("401 Unauthorized".into()),
            Stage::Done,
        ] {
            welcome.update(cx, |welcome, cx| {
                welcome.stage = stage;
                cx.notify();
            });
            draw(cx, window);
        }
        // 离线演示窗口里的欢迎页也要能画
        model.update(cx, |model, _| model.demo = true);
        welcome.update(cx, |_, cx| cx.notify());
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn first_launch_shows_mode_selection_and_switches_modes(cx: &mut TestAppContext) {
        use djg_plugins::config::AppMode;

        let (rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        // 办公默认目录指到测试临时目录，避免在真实文稿目录建「大结果」文件夹（rig 析构时清理）。
        let work_dir = rig.dir.join("办公默认目录");
        model.update(cx, |m, _| {
            m.core.config.update(|c| c.workspace.default_dir = Some(work_dir.to_string_lossy().into_owned())).unwrap()
        });
        let (window, welcome) = open(cx, |window, cx| cx.new(|cx| Welcome::new(model.clone(), window, cx)));

        // 全新首次打开需要选模式，默认回退为编程模式
        assert!(model.read_with(cx, |m, _| m.needs_mode_selection()));
        assert_eq!(model.read_with(cx, |m, _| m.app_mode()), AppMode::Coding);
        draw(cx, window);

        // 选择办公模式后不再弹首次选择，且工作区切到全局任务文件夹
        model.update(cx, |m, cx| m.set_app_mode(AppMode::Work, true, cx)).unwrap();
        assert!(!model.read_with(cx, |m, _| m.needs_mode_selection()));
        assert!(model.read_with(cx, |m, _| m.is_work_mode()));
        assert!(model.read_with(cx, |m, _| m.is_global(&m.workspace)));
        assert!(model.read_with(cx, |m, _| m.workspace.starts_with(&work_dir)));
        assert_eq!(model.read_with(cx, |m, _| m.workspace.clone()), work_dir);
        welcome.update(cx, |_, cx| cx.notify());
        draw(cx, window);

        // 切回编程模式同样立即生效
        model.update(cx, |m, cx| m.set_app_mode(AppMode::Coding, false, cx)).unwrap();
        assert!(!model.read_with(cx, |m, _| m.is_work_mode()));
        welcome.update(cx, |_, cx| cx.notify());
        draw(cx, window);
    }

    #[test]
    fn the_host_is_the_part_between_scheme_and_path() {
        assert_eq!(super::host_of("https://api.deepseek.com"), "api.deepseek.com");
        assert_eq!(super::host_of("https://api.deepseek.com/v1/"), "api.deepseek.com");
        assert_eq!(super::host_of("http://localhost:11434/v1"), "localhost");
        assert_eq!(super::host_of("api.example.com"), "api.example.com");
        assert_eq!(super::host_of(""), "");
    }
}
