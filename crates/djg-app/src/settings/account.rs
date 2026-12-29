//! 设置里的「账号与同步」页：可选登录，用于在多台设备间同步白名单内的配置；密钥同步单独开关且端到端加密。

use djg_plugins::sync::{AccountDevice, PairChoice, SyncCategories, SyncRunState, SyncStatus};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::switch::Switch;

use super::SettingsView;
use crate::kit::{self, card, hint, note, section, setting_row};
use crate::prelude::*;

type AfterAction = fn(&mut SettingsView, &mut Window, &mut Context<SettingsView>);

pub(super) struct AccountPanel {
    pub code_input: Entity<InputState>,
    pub passphrase: Entity<InputState>,
    pub server_url_input: Entity<InputState>,
    pub devices: Option<Vec<AccountDevice>>,
    pub devices_loading: bool,
    pub devices_seq: u64,
    pub busy: bool,
    pub error: Option<String>,
    pub notice: String,
}

impl AccountPanel {
    pub(super) fn new(initial_server_url: Option<&str>, window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let initial = initial_server_url.unwrap_or("").to_string();
        Self {
            code_input: cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("输入网页上的 8 位授权码"))),
            passphrase: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder(::djg_l10n::t!("设置同步口令（至少 8 个字符，服务端无法看到）"))
            }),
            server_url_input: cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder(djg_plugins::sync::DEFAULT_ACCOUNT_URL);
                if !initial.is_empty() {
                    input.set_value(initial, window, cx);
                }
                input
            }),
            devices: None,
            devices_loading: false,
            devices_seq: 0,
            busy: false,
            error: None,
            notice: String::new(),
        }
    }
}

pub(super) fn watch(model: &Entity<crate::model::Model>, cx: &mut Context<SettingsView>) -> Task<()> {
    let mut changes = model.read(cx).core.sync.subscribe();
    cx.spawn(async move |this, cx| {
        while changes.changed().await.is_ok() {
            let status = changes.borrow().clone();
            if this
                .update(cx, |this, cx| {
                    if status.run_state != SyncRunState::Error {
                        this.account.error = None;
                    }
                    cx.notify();
                })
                .is_err()
            {
                break;
            }
        }
    })
}

fn after_login_code(this: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    this.account.code_input.update(cx, |i, cx| i.set_value("", window, cx));
    this.account.devices = None;
    this.start_account_devices_refresh(window, cx);
}

fn after_enable_secrets(this: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    this.account.passphrase.update(cx, |i, cx| i.set_value("", window, cx));
}

fn after_devices_changed(this: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    this.start_account_devices_refresh(window, cx);
}

fn after_logout(this: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    this.account.devices = None;
    this.account.devices_loading = false;
    this.account.devices_seq = this.account.devices_seq.wrapping_add(1);
    this.account.passphrase.update(cx, |i, cx| i.set_value("", window, cx));
}

impl SettingsView {
    fn account_service(&self, cx: &App) -> std::sync::Arc<djg_plugins::sync::SyncService> {
        self.model.read(cx).core.sync.clone()
    }

    fn spawn_action(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        label_success: bool,
        after_ok: Option<AfterAction>,
        future: impl std::future::Future<Output = Result<String, String>> + Send + 'static,
    ) {
        self.account.busy = true;
        self.account.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let res = future.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.account.busy = false;
                match res {
                    Ok(msg) => {
                        this.account.notice = msg.clone();
                        if let Some(f) = after_ok {
                            f(this, window, cx);
                        }
                        if label_success {
                            kit::ok(window, cx, msg);
                        }
                    }
                    Err(e) => {
                        this.account.error = Some(e.clone());
                        kit::fail(window, cx, &e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn start_account_devices_refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.model.read(cx).core.sync.status().logged_in {
            self.account.devices = None;
            self.account.devices_loading = false;
            self.account.devices_seq = self.account.devices_seq.wrapping_add(1);
            cx.notify();
            return;
        }
        self.account.devices_loading = true;
        self.account.error = None;
        self.account.devices_seq = self.account.devices_seq.wrapping_add(1);
        let req_seq = self.account.devices_seq;
        cx.notify();
        let service = self.account_service(cx);
        let handle = service.list_devices();
        cx.spawn_in(window, async move |this, cx| {
            let res = handle.await.map_err(|e| e.to_string()).and_then(|r| r);
            let _ = this.update_in(cx, |this, _, cx| {
                if this.account.devices_seq != req_seq {
                    return;
                }
                this.account.devices_loading = false;
                match res {
                    Ok(list) => this.account.devices = Some(list),
                    Err(e) => {
                        this.account.devices = Some(Vec::new());
                        this.account.error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_browser_login(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.account_service(cx);
        self.account.busy = true;
        self.account.error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let prepared = service.prepare_browser_login().await;
            let (url, inner) = match prepared {
                Ok(Ok(pair)) => pair,
                Ok(Err(e)) => {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.account.busy = false;
                        this.account.error = Some(e.clone());
                        kit::fail(window, cx, &e);
                        cx.notify();
                    });
                    return;
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.account.busy = false;
                        this.account.error = Some(msg.clone());
                        kit::fail(window, cx, &msg);
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update_in(cx, |_, _, cx| {
                cx.open_url(&url);
            });
            let res = inner.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.account.busy = false;
                match res {
                    Ok(Ok(profile)) => {
                        this.account.error = None;
                        this.account.notice = ::djg_l10n::t!("已登录账号：{}", profile.label);
                        this.account.devices = None;
                        this.start_account_devices_refresh(window, cx);
                        kit::ok(window, cx, ::djg_l10n::t!("登录成功"));
                    }
                    Ok(Err(e)) => {
                        this.account.error = Some(e.clone());
                        kit::fail(window, cx, &e);
                    }
                    Err(e) => {
                        let msg = e.to_string();
                        this.account.error = Some(msg.clone());
                        kit::fail(window, cx, &msg);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_login_with_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let code = self.account.code_input.read(cx).value().trim().to_string();
        if code.is_empty() {
            kit::fail(window, cx, ::djg_l10n::t!("请先输入授权码"));
            return;
        }
        let service = self.account_service(cx);
        let handle = service.login_with_code(code);
        self.spawn_action(window, cx, true, Some(after_login_code), async move {
            let profile = handle.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
            Ok(::djg_l10n::t!("已登录账号：{}", profile.label))
        });
    }

    fn start_pair(&mut self, window: &mut Window, cx: &mut Context<Self>, choice: PairChoice) {
        let service = self.account_service(cx);
        let handle = service.pair(choice);
        self.spawn_action(window, cx, true, None, async move {
            handle.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
        });
    }

    fn start_sync_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.account_service(cx);
        let handle = service.sync_now();
        self.spawn_action(window, cx, false, None, async move {
            handle.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())
        });
    }

    fn start_enable_secrets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pass = self.account.passphrase.read(cx).value().to_string();
        if pass.chars().count() < 8 {
            kit::fail(window, cx, ::djg_l10n::t!("同步口令至少需要 8 个字符"));
            return;
        }
        let service = self.account_service(cx);
        self.spawn_action(window, cx, true, Some(after_enable_secrets), async move {
            let handle = service.enable_secret_sync(pass);
            handle.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
            if service.state_snapshot().paired {
                let sync = service.sync_now();
                sync.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                if let Some(err) = service.state_snapshot().last_error {
                    return Err(err);
                }
            }
            Ok(::djg_l10n::t!("端到端密钥同步已开启").to_string())
        });
    }

    fn save_server_url(&mut self, raw: String, window: &mut Window, cx: &mut Context<Self>) {
        let service = self.account_service(cx);
        match service.set_server_url(&raw) {
            Ok(effective) => {
                let shown = service.custom_server_url().unwrap_or_default();
                self.account.server_url_input.update(cx, |i, cx| i.set_value(shown, window, cx));
                self.account.error = None;
                let msg = if raw.trim().is_empty() {
                    ::djg_l10n::t!("已恢复默认同步服务地址：{url}"; url: effective)
                } else {
                    ::djg_l10n::t!("同步服务地址已保存：{url}"; url: effective)
                };
                self.account.notice = msg.clone();
                kit::ok(window, cx, msg);
                cx.notify();
            }
            Err(e) => {
                self.account.error = Some(e.clone());
                kit::fail(window, cx, &e);
                cx.notify();
            }
        }
    }

    pub(super) fn account_tab(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.clone();
        let status: SyncStatus = model.read(cx).core.sync.status();
        let cats = status.categories.clone();
        let view = cx.entity();
        let buttons_disabled = self.account.busy || status.run_state == SyncRunState::Syncing;

        let muted_fg = cx.theme().muted_foreground;
        let accent_fg = cx.theme().foreground;
        let border_color = cx.theme().border;
        let mut root = v_flex().gap_4().p_1();
        root = root.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_lg().font_semibold().child(::djg_l10n::t!("账号与同步"))),
        );

        if !status.logged_in {
            let v_login = view.clone();
            let v_save_url = view.clone();
            let v_reset_url = view.clone();
            let url_from_env = model.read(cx).core.sync.server_url_from_env();
            let active_server_url = model.read(cx).core.sync.server_url();
            let mut server_card = card(cx)
                .child(div().text_sm().font_semibold().child(::djg_l10n::t!("同步服务地址（可选自托管）")))
                .child(hint(
                    ::djg_l10n::t!("留空则使用官方默认服务（https://account.dajieguo.dev）。自托管用户可填入自己的 HTTPS Worker 地址（仅本机回环调试允许 HTTP）。"),
                    cx,
                ))
                .child(
                    h_flex()
                        .mt_2()
                        .gap_2()
                        .items_center()
                        .flex_wrap()
                        .child(div().flex_1().min_w(px(240.)).child(Input::new(&self.account.server_url_input)))
                        .child(
                            Button::new("account-server-save")
                                .label(::djg_l10n::t!("保存"))
                                .disabled(self.account.busy || url_from_env)
                                .on_click(move |_, window, cx| {
                                    v_save_url.update(cx, |this, cx| {
                                        let raw = this.account.server_url_input.read(cx).value().to_string();
                                        this.save_server_url(raw, window, cx);
                                    });
                                }),
                        )
                        .child(
                            Button::new("account-server-reset")
                                .label(::djg_l10n::t!("恢复默认"))
                                .disabled(self.account.busy || url_from_env)
                                .on_click(move |_, window, cx| {
                                    v_reset_url.update(cx, |this, cx| this.save_server_url(String::new(), window, cx));
                                }),
                        ),
                );
            if url_from_env {
                server_card = server_card.child(note(
                    ::djg_l10n::t!("当前由环境变量 DAJIEGUO_ACCOUNT_URL 覆盖：{url}"; url: active_server_url),
                    cx,
                ));
            }
            root = root
                .child(
                    card(cx)
                        .child(div().text_sm().font_semibold().child(::djg_l10n::t!("登录后可跨设备同步配置")))
                        .child(hint(
                            ::djg_l10n::t!("大结果不登录也能完整使用。登录只用于在你自己的多台设备间同步勾选的配置，默认不会上传 API Key。"),
                            cx,
                        ))
                        .child(
                            div().mt_3().child(
                                Button::new("account-login-browser")
                                    .primary()
                                    .label(if self.account.busy { ::djg_l10n::t!("等待授权中…") } else { ::djg_l10n::t!("在浏览器登录 / 注册…") })
                                    .disabled(self.account.busy)
                                    .on_click(move |_, window, cx| {
                                        v_login.update(cx, |this, cx| this.start_browser_login(window, cx));
                                    }),
                            ),
                        )
                        .child(
                            div().mt_4().child(setting_row(
                                ::djg_l10n::t!("用授权码登录"),
                                ::djg_l10n::t!("当浏览器与桌面端不在同一台机器时，在登录网页复制 8 位授权码粘贴到这里。"),
                                Input::new(&self.account.code_input).w(px(240.)),
                                cx,
                            )),
                        )
                        .child(
                            h_flex().mt_2().gap_2().child(
                                Button::new("account-login-code")
                                    .label(::djg_l10n::t!("使用授权码登录"))
                                    .disabled(self.account.busy)
                                    .on_click(move |_, window, cx| {
                                        view.update(cx, |this, cx| this.start_login_with_code(window, cx));
                                    }),
                            ),
                        ),
                )
                .child(server_card)
                .child(
                    card(cx).child(div().text_sm().font_semibold().child(::djg_l10n::t!("同步范围与边界"))).child(note(
                        ::djg_l10n::t!("同步：模型服务商非密参数、默认模型与路由/方案、Agent 参数与自定义指令、自建角色、全局指令与工作流模板、自建技能。不同步：权限放行规则、沙箱模式、MCP 命令与确认、电脑操作授权、本机路径与窗口状态、会话记录与定时任务。API Key 只有你单独开启并设置同步口令后，才会端到端加密同步。"),
                        cx,
                    )),
                );
        } else {
            let (state_label, state_color) = match status.run_state {
                SyncRunState::Idle => (::djg_l10n::t!("已就绪"), muted_fg),
                SyncRunState::Syncing => (::djg_l10n::t!("正在同步…"), accent_fg),
                SyncRunState::Paused => (::djg_l10n::t!("已暂停自动同步（开启了禁止后台自动联网）"), muted_fg),
                SyncRunState::NeedsPairing => (::djg_l10n::t!("待确认首次同步方式"), accent_fg),
                SyncRunState::SignedOut => (::djg_l10n::t!("登录已失效，请重新登录"), muted_fg),
                SyncRunState::Error => (::djg_l10n::t!("同步出错，可手动重试"), muted_fg),
            };
            let last_sync = if status.last_sync_ms > 0 {
                chrono::DateTime::from_timestamp_millis(status.last_sync_ms)
                    .map(|dt| dt.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
                    .unwrap_or_default()
            } else {
                ::djg_l10n::t!("还没有同步过").to_string()
            };

            let mut account_card = card(cx)
                .child(
                    h_flex()
                        .justify_between()
                        .child(div().text_sm().font_semibold().child(status.account_label.clone()))
                        .child(div().text_xs().text_color(state_color).child(state_label)),
                )
                .child(note(format!("{} · {}", model.read(cx).core.sync.auth().base_url(), last_sync), cx));

            if !status.paired {
                account_card = account_card.child(
                    div()
                        .mt_3()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(border_color)
                        .child(div().text_sm().font_semibold().child(::djg_l10n::t!("首次同步：请选择合并方式")))
                        .child(hint(
                            ::djg_l10n::t!("无论你选哪种方式，都不会改动这台电脑的权限规则、沙箱、MCP、本机路径或窗口布局，也不会删除本机独有的自定义项。"),
                            cx,
                        ))
                        .child(
                            h_flex()
                                .mt_2()
                                .gap_2()
                                .flex_wrap()
                                .child(
                                    Button::new("pair-local")
                                        .primary()
                                        .label(::djg_l10n::t!("合并，本机自定义优先"))
                                        .disabled(buttons_disabled)
                                        .on_click({
                                            let v = view.clone();
                                            move |_, window, cx| {
                                                v.update(cx, |this, cx| this.start_pair(window, cx, PairChoice::MergeLocalWins))
                                            }
                                        }),
                                )
                                .child(
                                    Button::new("pair-cloud")
                                        .label(::djg_l10n::t!("合并，同名采用云端"))
                                        .disabled(buttons_disabled)
                                        .on_click({
                                            let v = view.clone();
                                            move |_, window, cx| {
                                                v.update(cx, |this, cx| this.start_pair(window, cx, PairChoice::MergeCloudWins))
                                            }
                                        }),
                                )
                                .child(
                                    Button::new("pair-push")
                                        .label(::djg_l10n::t!("本机自定义项覆盖云端同名"))
                                        .disabled(buttons_disabled)
                                        .on_click({
                                            let v = view.clone();
                                            move |_, window, cx| {
                                                v.update(cx, |this, cx| this.start_pair(window, cx, PairChoice::PushLocalCustomized))
                                            }
                                        }),
                                ),
                        ),
                );
            }

            let sync_btn_row = h_flex()
                .mt_3()
                .gap_2()
                .child(
                    Button::new("account-sync-now")
                        .primary()
                        .label(if status.run_state == SyncRunState::Syncing {
                            ::djg_l10n::t!("同步中…")
                        } else {
                            ::djg_l10n::t!("立即同步")
                        })
                        .disabled(buttons_disabled)
                        .on_click({
                            let v = view.clone();
                            move |_, window, cx| v.update(cx, |this, cx| this.start_sync_now(window, cx))
                        }),
                )
                .child(
                    Button::new("account-refresh-devices")
                        .label(::djg_l10n::t!("刷新设备列表"))
                        .disabled(self.account.busy || self.account.devices_loading)
                        .on_click({
                            let v = view.clone();
                            move |_, window, cx| v.update(cx, |this, cx| this.start_account_devices_refresh(window, cx))
                        }),
                );
            account_card = account_card.child(sync_btn_row);

            let error_line = self.account.error.clone().or_else(|| status.last_error.clone());
            let mut status_children = div();
            if let Some(err) = error_line {
                status_children = status_children.child(div().mt_2().text_xs().text_color(muted_fg).child(err));
            } else if !self.account.notice.is_empty() {
                status_children = status_children.child(note(self.account.notice.clone(), cx));
            } else if let Some(note_text) = status.last_note.clone() {
                status_children = status_children.child(note(note_text, cx));
            }
            account_card = account_card.child(status_children);
            root = root.child(account_card);

            let mut cat_card = card(cx).child(div().text_sm().font_semibold().child(::djg_l10n::t!("同步哪些内容")));
            cat_card = cat_card
                .child(category_switch_row(
                    ::djg_l10n::t!("模型与路由"),
                    ::djg_l10n::t!("服务商非密配置、默认模型、任务路由、路由组与方案预设（不含 API Key）"),
                    "cat-models",
                    cats.models,
                    "models",
                    view.clone(),
                    cx,
                ))
                .child(category_switch_row(
                    ::djg_l10n::t!("Agent、角色与全局偏好"),
                    ::djg_l10n::t!("自定义指令、运行与压缩参数、自建角色、隐私脱敏、技能启停名单与全局偏好"),
                    "cat-agent",
                    cats.agent,
                    "agent",
                    view.clone(),
                    cx,
                ))
                .child(category_switch_row(
                    ::djg_l10n::t!("全局指令、模板与技能文件"),
                    ::djg_l10n::t!(
                        "全局 AGENTS.md、自建工作流模板和统一技能目录中的自建技能（覆盖或删除前自动备份本机旧文件）"
                    ),
                    "cat-files",
                    cats.files,
                    "files",
                    view.clone(),
                    cx,
                ));
            root = root.child(cat_card);

            let mut sec_card = card(cx).child(
                setting_row(
                    ::djg_l10n::t!("同步 API Key 与令牌（端到端加密）"),
                    ::djg_l10n::t!("默认关闭。开启后用你的同步口令在本机加密密钥，服务端只保存密文，无法读取明文。口令遗忘将无法在新设备解密，请牢记口令。"),
                    Switch::new("cat-secrets").checked(cats.secrets).on_click({
                        let v = view.clone();
                        move |on, window, cx| {
                            let mut c = v.read(cx).account_categories_from_status(cx);
                            if *on {
                                v.update(cx, |this, cx| this.start_enable_secrets(window, cx));
                            } else {
                                c.secrets = false;
                                let svc = v.read(cx).model.read(cx).core.sync.clone();
                                v.update(cx, |this, cx| {
                                    let handle = svc.set_categories(c);
                                    this.spawn_action(window, cx, false, None, async move {
                                        handle.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                                        Ok(::djg_l10n::t!("同步类别已更新").to_string())
                                    });
                                });
                            }
                        }
                    }),
                    cx,
                ),
            );
            if !cats.secrets || !status.e2ee_unlocked {
                sec_card = sec_card
                    .child(
                        h_flex()
                            .mt_2()
                            .gap_2()
                            .items_center()
                            .child(div().flex_1().child(Input::new(&self.account.passphrase)))
                            .child(
                                Button::new("enable-secrets")
                                    .primary()
                                    .label(if cats.secrets {
                                        ::djg_l10n::t!("解锁密钥同步")
                                    } else {
                                        ::djg_l10n::t!("设置口令并开启")
                                    })
                                    .disabled(self.account.busy)
                                    .on_click({
                                        let v = view.clone();
                                        move |_, window, cx| {
                                            v.update(cx, |this, cx| this.start_enable_secrets(window, cx))
                                        }
                                    }),
                            ),
                    )
                    .child(hint(
                        ::djg_l10n::t!("新设备第一次开启时输入在另一台设备上设过的同一口令即可解开并合并密钥。"),
                        cx,
                    ));
            }
            root = root.child(sec_card);

            let mut dev_card = section(
                ::djg_l10n::t!("登录设备"),
                ::djg_l10n::t!("可把不再使用的设备下线，下线后该设备必须重新登录才能同步。"),
                div(),
                cx,
            );
            if let Some(devices) = &self.account.devices {
                for (ix, d) in devices.iter().enumerate() {
                    let did = d.id.clone();
                    let is_current = d.current;
                    let meta =
                        if d.platform.is_empty() { d.name.clone() } else { format!("{} · {}", d.name, d.platform) };
                    let label = if is_current {
                        format!("{} {}", meta, ::djg_l10n::t!("（本机当前会话）"))
                    } else {
                        meta
                    };
                    dev_card = dev_card.child(
                        div().py_1().child(setting_row(
                            label,
                            if is_current {
                                ::djg_l10n::t!("正在使用中的设备")
                            } else {
                                ::djg_l10n::t!("点击下线后此设备下次同步会被拒绝")
                            },
                            Button::new(("revoke-dev", ix))
                                .small()
                                .label(if is_current {
                                    ::djg_l10n::t!("下线本机")
                                } else {
                                    ::djg_l10n::t!("下线")
                                })
                                .disabled(self.account.busy)
                                .on_click({
                                    let v = view.clone();
                                    move |_, window, cx| {
                                        let svc = v.read(cx).account_service(cx);
                                        if is_current {
                                            let handle = svc.logout();
                                            v.update(cx, |this, cx| {
                                                this.spawn_action(window, cx, true, Some(after_logout), async move {
                                                    handle.await.map_err(|e| e.to_string())?;
                                                    Ok(::djg_l10n::t!("已退出登录，本机配置与 API Key 保持不变。")
                                                        .to_string())
                                                });
                                            });
                                        } else {
                                            let handle = svc.revoke_device(did.clone());
                                            v.update(cx, |this, cx| {
                                                this.spawn_action(
                                                    window,
                                                    cx,
                                                    true,
                                                    Some(after_devices_changed),
                                                    async move {
                                                        handle
                                                            .await
                                                            .map_err(|e| e.to_string())?
                                                            .map_err(|e| e.to_string())?;
                                                        Ok(::djg_l10n::t!("已下线该设备").to_string())
                                                    },
                                                );
                                            });
                                        }
                                    }
                                }),
                            cx,
                        )),
                    );
                }
            } else {
                dev_card = dev_card.child(hint(::djg_l10n::t!("正在读取设备列表…"), cx));
            }
            root = root.child(card(cx).child(dev_card));

            let v_logout = view.clone();
            let v_del = view.clone();
            root = root.child(
                h_flex()
                    .justify_between()
                    .pt_2()
                    .child(
                        Button::new("account-logout")
                            .label(::djg_l10n::t!("退出登录"))
                            .disabled(self.account.busy)
                            .on_click(move |_, window, cx| {
                                let v2 = v_logout.clone();
                                kit::confirm(
                                    window,
                                    cx,
                                    ::djg_l10n::t!("退出当前账号？"),
                                    ::djg_l10n::t!("退出后停止这台电脑的后台自动同步；本机的所有配置和已保存的 API Key 都会保留，不会被删除。"),
                                    ::djg_l10n::t!("退出登录"),
                                    false,
                                    move |window, cx| {
                                        let svc = v2.read(cx).account_service(cx);
                                        let handle = svc.logout();
                                        v2.update(cx, |this, cx| {
                                            this.spawn_action(window, cx, true, Some(after_logout), async move {
                                                handle.await.map_err(|e| e.to_string())?;
                                                Ok(::djg_l10n::t!("已退出登录，本机配置与 API Key 保持不变。").to_string())
                                            });
                                        });
                                    },
                                );
                            }),
                    )
                    .child(
                        Button::new("account-delete-cloud")
                            .label(::djg_l10n::t!("删除云端同步数据…"))
                            .disabled(self.account.busy)
                            .on_click(move |_, window, cx| {
                                let v2 = v_del.clone();
                                kit::confirm(
                                    window,
                                    cx,
                                    ::djg_l10n::t!("删除云端的同步数据？"),
                                    ::djg_l10n::t!("这会清空这台账号在服务器上保存的同步条目（包括已加密的密钥副本）。本机所有配置与文件保持不变，之后可重新选择首次同步上传。"),
                                    ::djg_l10n::t!("删除云端数据"),
                                    true,
                                    move |window, cx| {
                                        let svc = v2.read(cx).account_service(cx);
                                        let handle = svc.delete_cloud_data();
                                        v2.update(cx, |this, cx| {
                                            this.spawn_action(window, cx, true, Some(after_logout), async move {
                                                handle.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                                                Ok(::djg_l10n::t!("云端同步数据已删除，本机配置已保留").to_string())
                                            });
                                        });
                                    },
                                );
                            }),
                    ),
            );
        }

        root.into_any_element()
    }

    fn account_categories_from_status(&self, cx: &App) -> SyncCategories {
        self.account_service(cx).status().categories
    }
}

fn category_switch_row(
    title: &'static str,
    desc: &'static str,
    id: &'static str,
    checked: bool,
    which: &'static str,
    view: Entity<SettingsView>,
    cx: &App,
) -> Div {
    setting_row(
        title,
        desc,
        Switch::new(id).checked(checked).on_click(move |on, window, cx| {
            let val = *on;
            let mut cats = view.read(cx).account_categories_from_status(cx);
            match which {
                "models" => cats.models = val,
                "agent" => cats.agent = val,
                "files" => cats.files = val,
                _ => {}
            }
            let svc = view.read(cx).model.read(cx).core.sync.clone();
            view.update(cx, |this, cx| {
                let handle = svc.set_categories(cats);
                this.spawn_action(window, cx, false, None, async move {
                    handle.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                    Ok(::djg_l10n::t!("同步类别已更新").to_string())
                });
            });
        }),
        cx,
    )
}
