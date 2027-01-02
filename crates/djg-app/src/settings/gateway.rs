//! 设置里的「API 网关」页：启停本地模型 API 网关、管理主端口与各协议独立端口、局域网鉴权、
//! 创建/吊销网关密钥、配置模型别名、审计压缩与永久数值统计、复制客户端接入命令与查看最近请求摘要。

use std::collections::HashMap;

use djg_core::ModelRef;
use djg_plugins::gateway::{
    GatewayAuditEventKind, GatewayProtocol, GatewayRunState, GatewaySettings, create_key, delete_key, set_key_enabled,
};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::switch::Switch;

use super::SettingsView;
use crate::kit::{self, card, hint, mono, note, section, setting_row, tag};
use crate::prelude::*;
use crate::theme::Tone;

pub(super) struct GatewayPanel {
    pub port_input: Entity<InputState>,
    pub protocol_ports: HashMap<GatewayProtocol, Entity<InputState>>,
    pub key_name_input: Entity<InputState>,
    pub key_models_input: Entity<InputState>,
    pub alias_from_input: Entity<InputState>,
    pub alias_to_input: Entity<InputState>,
    pub cleanup_interval_input: Entity<InputState>,
    pub detail_days_input: Entity<InputState>,
    pub max_entries_input: Entity<InputState>,
    pub max_storage_mb_input: Entity<InputState>,
    pub rollup_days_input: Entity<InputState>,
    /// 刚刚创建好的明文密钥（仅显示一次，关闭后不再留存）。
    pub revealed_secret: Option<(String, String)>,
}

impl GatewayPanel {
    pub(super) fn new(settings: &GatewaySettings, window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let port_str = settings.port.to_string();
        let mut protocol_ports = HashMap::new();
        for proto in GatewayProtocol::ALL {
            let val = settings.protocols.get(proto).port.map(|p| p.to_string()).unwrap_or_default();
            let input =
                cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("主端口")).default_value(val));
            protocol_ports.insert(proto, input);
        }
        let a = &settings.audit;
        Self {
            port_input: cx.new(|cx| InputState::new(window, cx).placeholder("3426").default_value(port_str)),
            protocol_ports,
            key_name_input: cx
                .new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("密钥名称，例如 Claude Code"))),
            key_models_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder(::djg_l10n::t!("允许的模型（留空为全部，逗号分隔）"))
            }),
            alias_from_input: cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("别名，例如 fast"))),
            alias_to_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder(::djg_l10n::t!("目标模型，如 provider/model 或 group/id"))
            }),
            cleanup_interval_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("6").default_value(a.cleanup_interval_hours.to_string())
            }),
            detail_days_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("14").default_value(a.detail_retention_days.to_string())
            }),
            max_entries_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("20000").default_value(a.max_detail_entries.to_string())
            }),
            max_storage_mb_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("32").default_value(a.max_detail_storage_mb.to_string())
            }),
            rollup_days_input: cx.new(|cx| {
                InputState::new(window, cx).placeholder("365").default_value(a.rollup_retention_days.to_string())
            }),
            revealed_secret: None,
        }
    }
}

/// 订阅网关状态与请求计数变化，实时刷新设置页。
pub(super) fn watch(model: &Entity<crate::model::Model>, cx: &mut Context<SettingsView>) -> Task<()> {
    let mut changes = model.read(cx).core.gateway.subscribe();
    cx.spawn(async move |this, cx| {
        while changes.changed().await.is_ok() {
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        }
    })
}

fn copy_text(text: String, ok_msg: &'static str, window: &mut Window, cx: &mut App) {
    cx.write_to_clipboard(ClipboardItem::new_string(text));
    kit::ok(window, cx, ok_msg);
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn status_badge(state: &GatewayRunState) -> (Tone, &'static str) {
    match state {
        GatewayRunState::Running { .. } => (Tone::Good, ::djg_l10n::t!("运行中")),
        GatewayRunState::Starting => (Tone::Info, ::djg_l10n::t!("启动中")),
        GatewayRunState::Stopped => (Tone::Quiet, ::djg_l10n::t!("已停止")),
        GatewayRunState::Failed(_) => (Tone::Bad, ::djg_l10n::t!("启动失败")),
    }
}

fn format_listener_url(state: &GatewayRunState, fallback: String) -> String {
    match state {
        GatewayRunState::Running { addr } if !addr.ip().is_unspecified() => format!("http://{addr}"),
        GatewayRunState::Running { addr } => format!("http://127.0.0.1:{}", addr.port()),
        _ => fallback,
    }
}

impl SettingsView {
    pub(super) fn gateway_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let this = cx.entity();
        let model = self.model.clone();
        let cfg = model.read(cx).core.config.get();
        let gw = cfg.gateway.clone();
        let snap = model.read(cx).core.gateway.snapshot();
        let (tone, state_label) = status_badge(&snap.state);
        let main_url = format_listener_url(&snap.state, gw.local_url());
        let active_listeners =
            snap.listeners.iter().filter(|l| matches!(l.state, GatewayRunState::Running { .. })).count();

        let mut model_choices: Vec<(String, Option<ModelRef>)> =
            vec![(::djg_l10n::t!("跟随应用默认").to_string(), None)];
        for p in model.read(cx).core.harness.providers() {
            for m in &p.models {
                model_choices.push((format!("{}/{}", p.id, m.id), Some(ModelRef::new(&p.id, &m.id))));
            }
        }
        for g in cfg.routing_groups.iter().filter(|g| g.enabled) {
            let label = format!("group/{}", g.id);
            model_choices.push((label, Some(ModelRef::new(djg_core::routing_group::GROUP_PROVIDER, &g.id))));
        }
        let current_default_label =
            gw.default_model.as_ref().map(|m| m.label()).unwrap_or_else(|| ::djg_l10n::t!("跟随应用默认").to_string());

        let mut root = v_flex().gap_5().w_full();

        // 1) 状态与启停
        let mut status_card = card(cx)
            .gap_3()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_2()
                            .child(tag(tone, state_label, cx))
                            .child(mono(main_url.clone(), cx).text_sm().text_color(theme.foreground)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("gw-copy-url")
                                    .small()
                                    .outline()
                                    .label(::djg_l10n::t!("复制地址"))
                                    .on_click({
                                        let url = main_url.clone();
                                        move |_, window, cx| {
                                            copy_text(url.clone(), ::djg_l10n::t!("已复制网关地址"), window, cx);
                                        }
                                    }),
                            )
                            .child(
                                Button::new("gw-restart")
                                    .small()
                                    .outline()
                                    .label(::djg_l10n::t!("重启"))
                                    .disabled(!gw.enabled)
                                    .on_click({
                                        let model = model.clone();
                                        let this = this.clone();
                                        move |_, _, cx| {
                                            model.read(cx).core.gateway.restart();
                                            this.update(cx, |_, cx| cx.notify());
                                        }
                                    }),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_4()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(::djg_l10n::t!("监听端口 {n} 个"; n: active_listeners))
                    .child(::djg_l10n::t!("进行中 {n}"; n: snap.active_requests))
                    .child(::djg_l10n::t!("累计请求 {n}"; n: snap.total_requests))
                    .child(::djg_l10n::t!("失败 {n}"; n: snap.failed_requests)),
            );

        if let GatewayRunState::Failed(ref err) = snap.state {
            status_card = status_card.child(note(err.clone(), cx));
        }

        status_card = status_card.child(setting_row(
            ::djg_l10n::t!("启用本地模型 API 网关"),
            ::djg_l10n::t!(
                "开启后，其他软件可通过 OpenAI、Anthropic、Gemini 或 Ollama 协议调用本软件配置的模型与路由组。"
            ),
            Switch::new("gw-enabled").checked(gw.enabled).on_change({
                let this = this.clone();
                move |checked, window, cx| {
                    let checked = *checked;
                    this.update(cx, |this, cx| {
                        this.edit(window, cx, move |c| c.gateway.enabled = checked);
                    });
                }
            }),
            cx,
        ));

        root =
            root.child(v_flex().gap_2().child(section(::djg_l10n::t!("API 网关"), "", div(), cx)).child(status_card));

        // 2) 协议与独立端口
        let mut protos_card = card(cx)
            .gap_2()
            .child(hint(::djg_l10n::t!("端口留空时复用主端口；填写独立端口号后将并行启动该端口的专属监听。"), cx));
        for proto in GatewayProtocol::ALL {
            let ep = gw.protocols.get(proto);
            let live = snap.status_for(proto);
            let (p_tone, p_label) = if !ep.enabled {
                (Tone::Quiet, ::djg_l10n::t!("已停用"))
            } else if let Some(st) = live {
                status_badge(&st.state)
            } else {
                (Tone::Quiet, ::djg_l10n::t!("已停止"))
            };
            let proto_url = live
                .map(|st| format_listener_url(&st.state, gw.protocol_local_url(proto)))
                .unwrap_or_else(|| gw.protocol_local_url(proto));
            let err_note = live.and_then(|st| match &st.state {
                GatewayRunState::Failed(msg) => Some(msg.clone()),
                _ => None,
            });
            let id_key = proto.as_str();
            let port_input = self.gateway.protocol_ports.get(&proto).cloned();

            let mut row = v_flex().gap_1().py_2().border_t_1().border_color(theme.border).child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        v_flex()
                            .gap_0p5()
                            .min_w_0()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .child(div().text_sm().font_medium().child(proto.label()))
                                    .child(tag(p_tone, p_label, cx))
                                    .child(mono(proto_url.clone(), cx).text_xs().text_color(theme.muted_foreground)),
                            )
                            .child(hint(proto.path_hint(), cx)),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new(SharedString::from(format!("gw-proto-copy-{id_key}")))
                                    .small()
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .tooltip(::djg_l10n::t!("复制地址"))
                                    .on_click({
                                        let proto_url = proto_url.clone();
                                        move |_, window, cx| {
                                            copy_text(proto_url.clone(), ::djg_l10n::t!("已复制网关地址"), window, cx);
                                        }
                                    }),
                            )
                            .when_some(port_input, |r, input| {
                                let this = this.clone();
                                r.child(div().w(px(90.)).child(Input::new(&input))).child(
                                    Button::new(SharedString::from(format!("gw-proto-save-{id_key}")))
                                        .small()
                                        .outline()
                                        .label(::djg_l10n::t!("保存"))
                                        .on_click(move |_, window, cx| {
                                            this.update(cx, |this, cx| {
                                                this.save_protocol_port(proto, window, cx);
                                            });
                                        }),
                                )
                            })
                            .child(
                                Switch::new(SharedString::from(format!("gw-proto-on-{id_key}")))
                                    .checked(ep.enabled)
                                    .on_change({
                                        let this = this.clone();
                                        move |checked, window, cx| {
                                            let checked = *checked;
                                            this.update(cx, |this, cx| {
                                                this.edit(window, cx, move |c| {
                                                    c.gateway.protocols.get_mut(proto).enabled = checked;
                                                });
                                            });
                                        }
                                    }),
                            ),
                    ),
            );
            if let Some(msg) = err_note {
                row = row.child(note(msg, cx));
            }
            protos_card = protos_card.child(row);
        }

        root = root
            .child(v_flex().gap_2().child(section(::djg_l10n::t!("协议与独立端口"), "", div(), cx)).child(protos_card));

        // 3) 监听与安全选项
        let listen_card = card(cx)
            .gap_1()
            .child(setting_row(
                ::djg_l10n::t!("监听端口"),
                ::djg_l10n::t!("默认 3426；修改保存后立即重启网关。"),
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().w(px(100.)).child(Input::new(&self.gateway.port_input)))
                    .child(Button::new("gw-save-port").small().outline().label(::djg_l10n::t!("保存")).on_click({
                        let this = this.clone();
                        move |_, window, cx| {
                            this.update(cx, |this, cx| this.save_gateway_port(window, cx));
                        }
                    })),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("允许局域网访问"),
                ::djg_l10n::t!("绑定到 0.0.0.0。非本机或经反向代理转发的请求必须携带有效的网关密钥。"),
                Switch::new("gw-allow-lan").checked(gw.allow_lan).on_change({
                    let this = this.clone();
                    move |checked, window, cx| {
                        let checked = *checked;
                        this.update(cx, |this, cx| {
                            this.edit(window, cx, move |c| c.gateway.allow_lan = checked);
                        });
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("本机请求也要求网关密钥"),
                ::djg_l10n::t!("关闭时本机回环免密可用，并自动拦截 DNS 重绑定与跨站网页请求。"),
                Switch::new("gw-require-auth").checked(gw.require_auth_on_loopback).on_change({
                    let this = this.clone();
                    move |checked, window, cx| {
                        let checked = *checked;
                        this.update(cx, |this, cx| {
                            this.edit(window, cx, move |c| c.gateway.require_auth_on_loopback = checked);
                        });
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("模型列表包含裸模型名"),
                ::djg_l10n::t!("除了 provider/model 外，同时在 /v1/models 中列出不带服务商前缀的模型 ID。"),
                Switch::new("gw-bare-models").checked(gw.expose_bare_models).on_change({
                    let this = this.clone();
                    move |checked, window, cx| {
                        let checked = *checked;
                        this.update(cx, |this, cx| {
                            this.edit(window, cx, move |c| c.gateway.expose_bare_models = checked);
                        });
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("默认模型"),
                ::djg_l10n::t!("当客户端未指定模型或传入 auto/default 时使用。"),
                Button::new("gw-default-model").small().outline().label(current_default_label).dropdown_menu({
                    let this = this.clone();
                    let current = gw.default_model.clone();
                    move |mut menu, _, _| {
                        for (label, mref) in &model_choices {
                            let checked = *mref == current;
                            let this = this.clone();
                            let mref = mref.clone();
                            menu = menu.item(PopupMenuItem::new(label.clone()).checked(checked).on_click(
                                move |_, window, cx| {
                                    let mref = mref.clone();
                                    this.update(cx, |this, cx| {
                                        this.edit(window, cx, move |c| c.gateway.default_model = mref);
                                    });
                                },
                            ));
                        }
                        menu
                    }
                }),
                cx,
            ));

        root =
            root.child(v_flex().gap_2().child(section(::djg_l10n::t!("监听与安全"), "", div(), cx)).child(listen_card));

        // 4) 快速接入
        let key_hint = if gw.require_auth_on_loopback || gw.allow_lan { "<YOUR_SK_DJG_KEY>" } else { "dajieguo" };
        let url_of = |proto: GatewayProtocol| -> Option<String> {
            if !gw.protocols.is_enabled(proto) {
                return None;
            }
            Some(
                snap.status_for(proto)
                    .map(|st| format_listener_url(&st.state, gw.protocol_local_url(proto)))
                    .unwrap_or_else(|| gw.protocol_local_url(proto)),
            )
        };
        let mut lines = Vec::new();
        if let Some(u) = url_of(GatewayProtocol::OpenAiChat).or_else(|| url_of(GatewayProtocol::OpenAiResponses)) {
            lines.push(format!("export OPENAI_BASE_URL={u}/v1"));
            lines.push(format!("export OPENAI_API_KEY={key_hint}"));
        }
        if let Some(u) = url_of(GatewayProtocol::Anthropic) {
            lines.push(format!("export ANTHROPIC_BASE_URL={u}"));
            lines.push(format!("export ANTHROPIC_API_KEY={key_hint}"));
        }
        if let Some(u) = url_of(GatewayProtocol::Gemini) {
            lines.push(format!("export GOOGLE_GEMINI_BASE_URL={u}"));
            lines.push(format!("export GEMINI_API_KEY={key_hint}"));
        }
        if let Some(u) = url_of(GatewayProtocol::Ollama) {
            lines.push(format!("export OLLAMA_HOST={u}"));
        }
        let snippet = if lines.is_empty() {
            ::djg_l10n::t!("请至少启用一个协议接口。").to_string()
        } else {
            lines.join("\n")
        };

        let connect_card = card(cx)
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(hint(
                        ::djg_l10n::t!(
                            "支持 OpenAI Chat、OpenAI Responses、Anthropic Messages、Google Gemini 及 Ollama 完整对话协议。"
                        ),
                        cx,
                    ))
                    .child(
                        Button::new("gw-copy-env")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("复制环境变量"))
                            .disabled(lines.is_empty())
                            .on_click({
                                let snippet = snippet.clone();
                                move |_, window, cx| {
                                    copy_text(snippet.clone(), ::djg_l10n::t!("已复制接入环境变量"), window, cx);
                                }
                            }),
                    ),
            )
            .child(
                div().p_3().rounded(px(6.)).bg(theme.muted).child(mono(snippet, cx).text_xs().text_color(theme.foreground)),
            );
        root =
            root.child(v_flex().gap_2().child(section(::djg_l10n::t!("快速接入"), "", div(), cx)).child(connect_card));

        // 5) 网关密钥
        let mut keys_card = card(cx).gap_3();
        if let Some((name, secret)) = &self.gateway.revealed_secret {
            keys_card = keys_card.child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .rounded(px(6.))
                    .bg(theme.muted)
                    .child(
                        h_flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(div().text_xs().font_weight(gpui_kit::FontWeight::SEMIBOLD).child(
                                ::djg_l10n::t!("已创建密钥「{name}」（仅显示这一次，请立即保存）："; name: name),
                            ))
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Button::new("gw-copy-secret")
                                            .small()
                                            .primary()
                                            .label(::djg_l10n::t!("复制密钥"))
                                            .on_click({
                                                let secret = secret.clone();
                                                move |_, window, cx| {
                                                    copy_text(
                                                        secret.clone(),
                                                        ::djg_l10n::t!("已复制网关密钥"),
                                                        window,
                                                        cx,
                                                    );
                                                }
                                            }),
                                    )
                                    .child(
                                        Button::new("gw-dismiss-secret")
                                            .small()
                                            .ghost()
                                            .label(::djg_l10n::t!("关闭"))
                                            .on_click({
                                                let this = this.clone();
                                                move |_, _, cx| {
                                                    this.update(cx, |this, cx| {
                                                        this.gateway.revealed_secret = None;
                                                        cx.notify();
                                                    });
                                                }
                                            }),
                                    ),
                            ),
                    )
                    .child(mono(secret.clone(), cx).text_xs().text_color(theme.foreground)),
            );
        }

        keys_card = keys_card.child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().w(px(180.)).child(Input::new(&self.gateway.key_name_input)))
                .child(div().flex_1().child(Input::new(&self.gateway.key_models_input)))
                .child(Button::new("gw-add-key").small().primary().label(::djg_l10n::t!("创建密钥")).on_click({
                    let this = this.clone();
                    move |_, window, cx| {
                        this.update(cx, |this, cx| this.create_gateway_key(window, cx));
                    }
                })),
        );

        if gw.keys.is_empty() {
            keys_card = keys_card.child(hint(
                ::djg_l10n::t!("尚未创建任何网关密钥。密钥明文仅保存在本机凭据库中，不会参与账号同步。"),
                cx,
            ));
        } else {
            for k in &gw.keys {
                let id = k.id.clone();
                let name = k.name.clone();
                let scope_text = if k.allowed_models.is_empty() {
                    ::djg_l10n::t!("全部模型").to_string()
                } else {
                    k.allowed_models.join(", ")
                };
                keys_card = keys_card.child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .py_1()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(
                            v_flex()
                                .gap_0p5()
                                .min_w_0()
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(div().text_sm().child(k.name.clone()))
                                        .child(
                                            mono(k.key_prefix.clone(), cx).text_xs().text_color(theme.muted_foreground),
                                        )
                                        .when(!k.enabled, |row| {
                                            row.child(tag(Tone::Quiet, ::djg_l10n::t!("已停用"), cx))
                                        }),
                                )
                                .child(hint(::djg_l10n::t!("模型范围：{scope}"; scope: scope_text), cx)),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    Switch::new(SharedString::from(format!("gw-key-on-{id}")))
                                        .checked(k.enabled)
                                        .on_change({
                                            let model = model.clone();
                                            let id = id.clone();
                                            let name = name.clone();
                                            move |checked, window, cx| {
                                                let checked = *checked;
                                                let res = set_key_enabled(&model.read(cx).core.config, &id, checked);
                                                if let Err(e) = res {
                                                    kit::fail(window, cx, e);
                                                } else {
                                                    model.read(cx).core.gateway.audit().record_key_lifecycle(
                                                        if checked { "enabled" } else { "disabled" },
                                                        &id,
                                                        &name,
                                                    );
                                                    model.update(cx, |m, cx| m.config_changed(cx));
                                                }
                                            }
                                        }),
                                )
                                .child(
                                    Button::new(SharedString::from(format!("gw-key-del-{id}")))
                                        .small()
                                        .ghost()
                                        .icon(IconName::Trash)
                                        .tooltip(::djg_l10n::t!("吊销并删除密钥"))
                                        .on_click({
                                            let model = model.clone();
                                            let id = id.clone();
                                            let name = name.clone();
                                            move |_, window, cx| {
                                                let model = model.clone();
                                                let id = id.clone();
                                                let name_cb = name.clone();
                                                kit::confirm(
                                                    window,
                                                    cx,
                                                    ::djg_l10n::t!("吊销网关密钥？"),
                                                    ::djg_l10n::t!(
                                                        "「{name}」将立即失效，使用它的外部软件将无法继续访问网关。";
                                                        name: name
                                                    ),
                                                    ::djg_l10n::t!("吊销"),
                                                    true,
                                                    move |window, cx| match delete_key(&model.read(cx).core.config, &id)
                                                    {
                                                        Ok(_) => {
                                                            model
                                                                .read(cx)
                                                                .core
                                                                .gateway
                                                                .audit()
                                                                .record_key_lifecycle("revoked", &id, &name_cb);
                                                            model.update(cx, |m, cx| m.config_changed(cx));
                                                            kit::ok(window, cx, ::djg_l10n::t!("已吊销密钥"));
                                                        }
                                                        Err(e) => kit::fail(window, cx, e),
                                                    },
                                                );
                                            }
                                        }),
                                ),
                        ),
                );
            }
        }
        root = root.child(v_flex().gap_2().child(section(::djg_l10n::t!("网关密钥"), "", div(), cx)).child(keys_card));

        // 6) 全局模型别名
        let mut alias_card = card(cx).gap_3().child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().w(px(160.)).child(Input::new(&self.gateway.alias_from_input)))
                .child(div().flex_1().child(Input::new(&self.gateway.alias_to_input)))
                .child(Button::new("gw-add-alias").small().outline().label(::djg_l10n::t!("添加别名")).on_click({
                    let this = this.clone();
                    move |_, window, cx| {
                        this.update(cx, |this, cx| this.add_gateway_alias(window, cx));
                    }
                })),
        );
        if gw.aliases.is_empty() {
            alias_card = alias_card.child(hint(
                ::djg_l10n::t!("尚未配置模型别名。可把简短名称（如 fast）映射到任意 provider/model 或 group/<id>。"),
                cx,
            ));
        } else {
            for (from, to) in &gw.aliases {
                let from_key = from.clone();
                alias_card = alias_card.child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .py_1()
                        .border_t_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(mono(from.clone(), cx).text_xs())
                                .child(div().text_xs().text_color(theme.muted_foreground).child("→"))
                                .child(mono(to.clone(), cx).text_xs().text_color(theme.muted_foreground)),
                        )
                        .child(
                            Button::new(SharedString::from(format!("gw-alias-del-{from_key}")))
                                .small()
                                .ghost()
                                .icon(IconName::Trash)
                                .on_click({
                                    let this = this.clone();
                                    move |_, window, cx| {
                                        let from_key = from_key.clone();
                                        this.update(cx, |this, cx| {
                                            this.edit(window, cx, move |c| {
                                                c.gateway.aliases.shift_remove(&from_key);
                                            });
                                        });
                                    }
                                }),
                        ),
                );
            }
        }
        root = root.child(v_flex().gap_2().child(section(::djg_l10n::t!("模型别名"), "", div(), cx)).child(alias_card));

        // 7) 日志审计、定期清理与永久数值统计
        let lt = snap.lifetime_usage;
        let st = snap.audit_stats;
        let audit_cfg = gw.audit.clone();
        let audit_card = card(cx)
            .gap_2()
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_4()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(::djg_l10n::t!(
                        "累计调用 {req} 次 · Token {tok}"; req: lt.requests, tok: kit::tokens(lt.total_tokens())
                    ))
                    .child(::djg_l10n::t!(
                        "鉴权拒绝 {auth} · 访问拒绝 {access}"; auth: lt.auth_denied, access: lt.access_denied
                    ))
                    .child(::djg_l10n::t!(
                        "明细 {entries} 条（{bytes}）"; entries: st.detail_entries, bytes: format_bytes(st.detail_bytes)
                    ))
                    .child(::djg_l10n::t!(
                        "统计桶 {buckets} 个（{bytes}，已压缩 {compacted} 条）"; buckets: st.rollup_buckets, bytes: format_bytes(st.rollup_bytes), compacted: st.compacted_events_total
                    )),
            )
            .child(setting_row(
                ::djg_l10n::t!("落盘脱敏审计日志"),
                ::djg_l10n::t!("将请求元数据、鉴权/访问拒绝与监听事件写入 gateway/audit.jsonl，不记录正文或密钥。"),
                Switch::new("gw-audit-enabled").checked(audit_cfg.enabled).on_change({
                    let this = this.clone();
                    move |checked, window, cx| {
                        let checked = *checked;
                        this.update(cx, |this, cx| {
                            this.edit(window, cx, move |c| c.gateway.audit.enabled = checked);
                        });
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("记录目录查询日志"),
                ::djg_l10n::t!("同时记录 /v1/models、/api/tags、/health 等查询（默认关闭以减少无用日志）。"),
                Switch::new("gw-audit-catalog").checked(audit_cfg.log_catalog_requests).on_change({
                    let this = this.clone();
                    move |checked, window, cx| {
                        let checked = *checked;
                        this.update(cx, |this, cx| {
                            this.edit(window, cx, move |c| c.gateway.audit.log_catalog_requests = checked);
                        });
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("永久留存数值统计"),
                ::djg_l10n::t!("压缩过期明细时保留每日请求数、Token、延迟与拒绝次数，方便长期查看用量。"),
                Switch::new("gw-keep-rollups").checked(audit_cfg.keep_rollups_forever).on_change({
                    let this = this.clone();
                    move |checked, window, cx| {
                        let checked = *checked;
                        this.update(cx, |this, cx| {
                            this.edit(window, cx, move |c| c.gateway.audit.keep_rollups_forever = checked);
                        });
                    }
                }),
                cx,
            ))
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_3()
                    .items_center()
                    .py_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        v_flex()
                            .gap_1()
                            .child(hint(::djg_l10n::t!("清理周期（小时）"), cx))
                            .child(div().w(px(88.)).child(Input::new(&self.gateway.cleanup_interval_input))),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(hint(::djg_l10n::t!("明细保留天数"), cx))
                            .child(div().w(px(88.)).child(Input::new(&self.gateway.detail_days_input))),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(hint(::djg_l10n::t!("明细条数上限"), cx))
                            .child(div().w(px(96.)).child(Input::new(&self.gateway.max_entries_input))),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(hint(::djg_l10n::t!("明细上限（MiB）"), cx))
                            .child(div().w(px(96.)).child(Input::new(&self.gateway.max_storage_mb_input))),
                    )
                    .when(!audit_cfg.keep_rollups_forever, |row| {
                        row.child(
                            v_flex()
                                .gap_1()
                                .child(hint(::djg_l10n::t!("统计保留天数"), cx))
                                .child(div().w(px(96.)).child(Input::new(&self.gateway.rollup_days_input))),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        Button::new("gw-audit-save")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("保存清理策略"))
                            .on_click({
                                let this = this.clone();
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.save_gateway_audit_policy(window, cx));
                                }
                            }),
                    )
                    .child(
                        Button::new("gw-audit-compact")
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("立即清理压缩"))
                            .on_click({
                                let this = this.clone();
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.run_gateway_compact(false, window, cx));
                                }
                            }),
                    )
                    .child(
                        Button::new("gw-audit-compact-all")
                            .small()
                            .ghost()
                            .label(::djg_l10n::t!("压缩全部明细"))
                            .on_click({
                                let this = this.clone();
                                move |_, window, cx| {
                                    this.update(cx, |this, cx| this.run_gateway_compact(true, window, cx));
                                }
                            }),
                    ),
            );
        root = root.child(
            v_flex().gap_2().child(section(::djg_l10n::t!("日志审计与数据压缩"), "", div(), cx)).child(audit_card),
        );

        // 8) 最近审计事件
        let mut recent_card = card(cx).gap_2();
        if snap.recent.is_empty() {
            recent_card = recent_card
                .child(hint(::djg_l10n::t!("暂无网关请求记录。这里只展示脱敏元数据，不记录提示词正文或密钥。"), cx));
        } else {
            for entry in snap.recent.iter().take(20) {
                let tone = if entry.cancelled {
                    Tone::Warn
                } else if entry.status >= 400 || entry.error.is_some() {
                    Tone::Bad
                } else {
                    Tone::Good
                };
                let mode_tag = match entry.kind {
                    GatewayAuditEventKind::Request if entry.cancelled => ::djg_l10n::t!("已取消"),
                    GatewayAuditEventKind::Request if entry.passthrough => ::djg_l10n::t!("透传"),
                    GatewayAuditEventKind::Request => ::djg_l10n::t!("转换"),
                    other => other.label(),
                };
                let route_text = if entry.routed_model.is_empty() {
                    if !entry.requested_model.is_empty() { entry.requested_model.clone() } else { entry.path.clone() }
                } else if entry.requested_model.is_empty() || entry.requested_model == entry.routed_model {
                    entry.routed_model.clone()
                } else {
                    format!("{} → {}", entry.requested_model, entry.routed_model)
                };
                let mut row = v_flex().gap_0p5().py_1().border_t_1().border_color(theme.border).child(
                    h_flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .text_xs()
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .min_w_0()
                                .child(tag(tone, entry.status.to_string(), cx))
                                .when(!entry.protocol.is_empty(), |r| {
                                    r.child(tag(Tone::Quiet, entry.protocol.clone(), cx))
                                })
                                .child(tag(Tone::Quiet, mode_tag, cx))
                                .when(!entry.caller.is_empty(), |r| {
                                    r.child(div().text_color(theme.muted_foreground).child(entry.caller.clone()))
                                })
                                .child(mono(route_text, cx).text_xs()),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .text_color(theme.muted_foreground)
                                .when(entry.total_tokens() > 0, |r| r.child(kit::tokens(entry.total_tokens())))
                                .child(kit::duration_ms(entry.latency_ms)),
                        ),
                );
                if let Some(err) = &entry.error {
                    row = row.child(hint(err.clone(), cx));
                }
                recent_card = recent_card.child(row);
            }
        }
        root = root
            .child(v_flex().gap_2().child(section(::djg_l10n::t!("最近审计事件"), "", div(), cx)).child(recent_card));

        root.into_any_element()
    }

    fn save_gateway_port(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.gateway.port_input.read(cx).value().trim().to_string();
        let Ok(port) = raw.parse::<u16>() else {
            kit::warn(window, cx, ::djg_l10n::t!("端口必须在 1 到 65535 之间。"));
            return;
        };
        if let Err(msg) = GatewaySettings::validate_port(port) {
            kit::warn(window, cx, msg);
            return;
        }
        self.edit(window, cx, move |c| c.gateway.port = port);
        kit::ok(window, cx, ::djg_l10n::t!("已保存端口"));
    }

    fn save_protocol_port(&mut self, proto: GatewayProtocol, window: &mut Window, cx: &mut Context<Self>) {
        let Some(input) = self.gateway.protocol_ports.get(&proto) else { return };
        let raw = input.read(cx).value().trim().to_string();
        let port = match GatewaySettings::parse_optional_port(&raw) {
            Ok(p) => p,
            Err(msg) => {
                kit::warn(window, cx, msg);
                return;
            }
        };
        self.edit(window, cx, move |c| c.gateway.protocols.get_mut(proto).port = port);
        kit::ok(
            window,
            cx,
            if port.is_some() {
                ::djg_l10n::t!("已保存独立端口")
            } else {
                ::djg_l10n::t!("已恢复复用主端口")
            },
        );
    }

    fn save_gateway_audit_policy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parse = |ent: &Entity<InputState>| -> Option<u32> { ent.read(cx).value().trim().parse::<u32>().ok() };
        let (Some(interval), Some(days), Some(entries), Some(mb), Some(rollup_days)) = (
            parse(&self.gateway.cleanup_interval_input),
            parse(&self.gateway.detail_days_input),
            parse(&self.gateway.max_entries_input),
            parse(&self.gateway.max_storage_mb_input),
            parse(&self.gateway.rollup_days_input),
        ) else {
            kit::warn(window, cx, ::djg_l10n::t!("清理策略数值必须是非负整数。"));
            return;
        };
        self.edit(window, cx, move |c| {
            c.gateway.audit.cleanup_interval_hours = interval;
            c.gateway.audit.detail_retention_days = days;
            c.gateway.audit.max_detail_entries = entries;
            c.gateway.audit.max_detail_storage_mb = mb;
            c.gateway.audit.rollup_retention_days = rollup_days;
        });
        kit::ok(window, cx, ::djg_l10n::t!("已保存清理策略"));
    }

    fn run_gateway_compact(&mut self, all: bool, window: &mut Window, cx: &mut Context<Self>) {
        let audit = self.model.read(cx).core.gateway.audit().clone();
        match audit.maintain(all) {
            Ok(report) => {
                kit::ok(
                    window,
                    cx,
                    ::djg_l10n::t!(
                        "已压缩 {compacted} 条记录，清理噪声 {noise} 条。"; compacted: report.compacted_events, noise: report.dropped_noise
                    ),
                );
                cx.notify();
            }
            Err(e) => kit::fail(window, cx, e.to_string()),
        }
    }

    fn create_gateway_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.gateway.key_name_input.read(cx).value().trim().to_string();
        let raw_models = self.gateway.key_models_input.read(cx).value().to_string();
        let allowed_models: Vec<String> =
            raw_models.split([',', '，', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
        let config = self.model.read(cx).core.config.clone();
        match create_key(&config, name, allowed_models, Default::default()) {
            Ok((entry, secret)) => {
                self.model.read(cx).core.gateway.audit().record_key_lifecycle("created", &entry.id, &entry.name);
                self.gateway.revealed_secret = Some((entry.name, secret));
                self.gateway.key_name_input.update(cx, |i, cx| i.set_value("", window, cx));
                self.gateway.key_models_input.update(cx, |i, cx| i.set_value("", window, cx));
                self.model.update(cx, |m, cx| m.config_changed(cx));
                cx.notify();
            }
            Err(e) => kit::warn(window, cx, e),
        }
    }

    fn add_gateway_alias(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let from = self.gateway.alias_from_input.read(cx).value().trim().to_string();
        let to = self.gateway.alias_to_input.read(cx).value().trim().to_string();
        if let Err(msg) = GatewaySettings::validate_alias(&from, &to) {
            kit::warn(window, cx, msg);
            return;
        }
        self.edit(window, cx, move |c| {
            c.gateway.aliases.insert(from, to);
        });
        self.gateway.alias_from_input.update(cx, |i, cx| i.set_value("", window, cx));
        self.gateway.alias_to_input.update(cx, |i, cx| i.set_value("", window, cx));
        kit::ok(window, cx, ::djg_l10n::t!("已添加别名"));
    }
}

#[cfg(test)]
mod tests {
    use djg_plugins::gateway::{GatewayProtocol, create_key, delete_key};
    use gpui_kit::{AppContext as _, TestAppContext};

    use crate::routing_bar::fixture::world;
    use crate::settings::{SettingsTab, SettingsView};
    use crate::testkit::{draw, open};

    #[gpui_kit::test]
    fn gateway_settings_page_draws_and_updates_config(cx: &mut TestAppContext) {
        let w = world(cx);
        let model = w.model.clone();
        let (window, view) = open(cx, move |window, cx| cx.new(|cx| SettingsView::new(model, window, cx)));
        view.update(cx, |v, cx| v.select(SettingsTab::Gateway, cx));
        draw(cx, window);
        assert!(!w.core.config.get().gateway.enabled, "gateway defaults to disabled");

        let (entry, _secret) = create_key(&w.core.config, "Demo", vec!["oa/*".into()], Default::default()).unwrap();
        w.core
            .config
            .update(|c| {
                c.gateway.port = 4321;
                c.gateway.protocols.anthropic.port = Some(4322);
                c.gateway.protocols.gemini.enabled = false;
                c.gateway.audit.cleanup_interval_hours = 12;
                c.gateway.audit.detail_retention_days = 7;
                c.gateway.audit.keep_rollups_forever = false;
                c.gateway.aliases.insert("fast".into(), "oa/m1".into());
            })
            .unwrap();
        w.model.update(cx, |m, cx| m.config_changed(cx));
        draw(cx, window);
        let gw = w.core.config.get().gateway.clone();
        assert_eq!(gw.port, 4321);
        assert_eq!(gw.protocols.get(GatewayProtocol::Anthropic).port, Some(4322));
        assert!(!gw.protocols.is_enabled(GatewayProtocol::Gemini));
        assert_eq!(gw.audit.cleanup_interval_hours, 12);
        assert_eq!(gw.audit.detail_retention_days, 7);
        assert!(!gw.audit.keep_rollups_forever);
        assert_eq!(gw.planned_listeners().len(), 2);
        assert!(delete_key(&w.core.config, &entry.id).unwrap());
    }
}
