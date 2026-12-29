//! 设置里的「MCP」页：外部工具服务的总开关、每个服务的状态与确认、每个工具的使用规则。
//!
//! 加服务、改服务的表单在 `mcp_form.rs`。服务怎么连、怎么运行、工具怎么交给模型都在 `djg_plugins::mcp`，
//! 这里只管显示和改配置。规矩：总开关默认关；每个服务要用户看过它会运行什么、连到哪里并确认才会启动
//! （确认记的是「会运行什么」的指纹，所以不管谁改了它，都得重新确认）；工具默认每次调用都要问。

use std::collections::HashSet;

use djg_plugins::mcp::{Hint, McpHost, McpServer, RULE_ALLOW, RULE_DENY, ServerStatus, State, ToolInfo};
use djg_plugins::workbench::Project;
use gpui_kit::component::switch::Switch;

use super::{SettingsView, mcp_form};
use crate::kit::{self, Pick, card, dropdown, hint, mono, note, section, setting_row, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

/// 连不上的时候，卡片上最多显示程序最后输出的几行。
const STDERR_LINES: usize = 8;

#[derive(Default)]
pub(super) struct McpPanel {
    /// 展开了工具清单的服务。
    pub(super) expanded: HashSet<String>,
    /// 已知的项目（用来把项目编号换成名字）；每次进这一页重新取。
    pub(super) projects: Option<Vec<Project>>,
    /// 测试里直接指定某个服务现在是什么情况（不用真的去连）。
    #[cfg(test)]
    pub(super) preset: std::collections::HashMap<String, ServerStatus>,
}

// ---- 不碰界面的小函数 ---------------------------------------------------------------------------

/// 命令行的写法：带空格或引号的参数加上引号，看得出每个参数是哪一段。远端服务就是它的地址（协议、主机、端口）。
pub(super) fn command_line(server: &McpServer) -> String {
    if !server.is_stdio() {
        return server.origin();
    }
    std::iter::once(server.command.as_str())
        .chain(server.args.iter().map(String::as_str))
        .map(|part| {
            if part.is_empty() || part.contains(char::is_whitespace) || part.contains('"') {
                format!("{part:?}")
            } else {
                part.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 卡片上的状态标签：先看有没有被你停掉、确认、开放项目，再看总开关，最后才是连接的情况。
pub(super) fn state_of(master_on: bool, server: &McpServer, status: &ServerStatus) -> (Tone, &'static str) {
    if server.validate().is_err() {
        return (Tone::Bad, ::djg_l10n::t!("配置有误"));
    }
    if !server.enabled {
        return (Tone::Quiet, ::djg_l10n::t!("已停用"));
    }
    if !server.confirmed() {
        return (Tone::Warn, ::djg_l10n::t!("待确认"));
    }
    if server.project_allowlist.is_empty() {
        return (Tone::Warn, ::djg_l10n::t!("没有开放的项目"));
    }
    if !master_on {
        return (Tone::Quiet, ::djg_l10n::t!("总开关已关"));
    }
    match status.state {
        State::Starting => (Tone::Info, ::djg_l10n::t!("连接中")),
        State::Ready => (Tone::Good, ::djg_l10n::t!("运行中")),
        State::Failed => (Tone::Bad, ::djg_l10n::t!("连接失败")),
        State::Stopped => (Tone::Quiet, ::djg_l10n::t!("已停止")),
    }
}

/// 工具现在的规则在下拉里的位置（0 每次询问，1 始终允许，2 禁止），以及「允许」是不是因为说明变了而失效。
pub(super) fn rule_choice(server: &McpServer, tool: &ToolInfo) -> (usize, bool) {
    match server.rule_for(&tool.name) {
        None => (0, false),
        Some(rule) if rule.mode == RULE_DENY => (2, false),
        Some(rule) if rule.mode == RULE_ALLOW && rule.digest == tool.digest => (1, false),
        Some(_) => (0, true),
    }
}

/// 按下拉里选的改一个工具的规则。允许绑定工具现在的说明摘要，服务换了说明就不再适用。
pub(super) fn apply_rule(server: &mut McpServer, tool: &ToolInfo, choice: usize) {
    match choice {
        1 => server.set_rule(&tool.name, RULE_ALLOW, &tool.digest),
        2 => server.set_rule(&tool.name, RULE_DENY, ""),
        _ => server.clear_rule(&tool.name),
    }
}

/// 确认框的标题和正文：把「会运行什么、连到哪里、开放给谁」原原本本写出来。
pub(super) fn confirm_text(server: &McpServer, projects: &[String]) -> (String, String) {
    let name = server.name.clone();
    let mut paragraphs = Vec::new();
    let title = if server.is_stdio() {
        paragraphs.push(::djg_l10n::t!(
            "「{name}」要在你的电脑上运行下面这个程序：\n{command}";
            name: name, command: command_line(server)
        ));
        paragraphs.push(
            ::djg_l10n::t!(
                "它以你的身份运行，不在命令沙箱里：能读写你能访问的文件、使用你的网络，和你自己在终端里运行一样。"
            )
            .to_string(),
        );
        let plain: Vec<String> = server.env.iter().map(|(key, value)| format!("{key}={value}")).collect();
        if !plain.is_empty() {
            paragraphs.push(::djg_l10n::t!("明文环境变量：{list}"; list: plain.join(::djg_l10n::t!("；"))));
        }
        if !server.secret_env.is_empty() {
            paragraphs.push(::djg_l10n::t!(
                "密钥环境变量（值不显示）：{list}"; list: server.secret_env.join(::djg_l10n::t!("、"))
            ));
        }
        if !server.env_passthrough.is_empty() {
            paragraphs.push(::djg_l10n::t!(
                "从大结果的环境里带入：{list}"; list: server.env_passthrough.join(::djg_l10n::t!("、"))
            ));
        }
        ::djg_l10n::t!("确认运行「{name}」？"; name: server.name)
    } else {
        paragraphs.push(::djg_l10n::t!(
            "「{name}」要连接到：\n{origin}\n你填的认证令牌会发给它；它提供的工具会出现在对话里，由模型调用。";
            name: name, origin: server.origin()
        ));
        ::djg_l10n::t!("确认连接「{name}」？"; name: server.name)
    };
    if projects.is_empty() {
        paragraphs
            .push(::djg_l10n::t!("还没有开放给任何项目：确认之后也不会运行，要先在「编辑」里选好项目。").to_string());
    } else {
        paragraphs.push(::djg_l10n::t!("开放给这些项目：{list}"; list: projects.join(::djg_l10n::t!("、"))));
    }
    paragraphs
        .push(::djg_l10n::t!("只确认你信任的来源。以后程序、参数、环境变量或地址一改，就要重新确认。").to_string());
    (title, paragraphs.join("\n\n"))
}

/// 超过 `max` 个字符就截断并加省略号。
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max).collect::<String>())
    }
}

/// 外部服务给的文字只取第一行有内容的、限制长度：别让它撑坏版面。
fn one_line(text: &str, max: usize) -> String {
    clip(text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or(""), max)
}

/// 一段输出的最后几行（程序崩溃前最后说的话），每行也限制长度。
fn tail_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..]
        .iter()
        .map(|line| clip(line.trim_end(), 200))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 开放给了哪些项目：能认出名字的写名字，认不出的（项目已经不在了）不写。
fn project_names(server: &McpServer, projects: &[Project]) -> Vec<String> {
    server
        .project_allowlist
        .iter()
        .filter_map(|id| projects.iter().find(|project| &project.id == id))
        .map(|project| project.name.clone())
        .collect()
}

/// 订阅 MCP 服务的状态变化：连上了、断了、工具清单更新了就重画设置页。
pub(super) fn watch(model: &Entity<Model>, cx: &mut Context<SettingsView>) -> Task<()> {
    let mut changes = model.read(cx).core.mcp.subscribe();
    cx.spawn(async move |this, cx| {
        while changes.changed().await.is_ok() {
            if this.update(cx, |_, cx| cx.notify()).is_err() {
                break;
            }
        }
    })
}

// ---- 确认 ---------------------------------------------------------------------------------------

/// 弹出确认框；点「确认并启用」才记下确认并打开服务。确认记的是弹框时看到的那一版：
/// 弹着的时候配置又被改了，就不算数，要重新确认。
pub(super) fn confirm_dialog(model: Entity<Model>, id: String, window: &mut Window, cx: &mut App) {
    let projects = model.read(cx).core.workbench.projects().unwrap_or_default();
    let Some(server) = model.read(cx).core.config.get().mcp.server(&id).cloned() else { return };
    let (title, message) = confirm_text(&server, &project_names(&server, &projects));
    let shown = server.fingerprint();
    kit::confirm(window, cx, title, message, ::djg_l10n::t!("确认并启用"), false, move |window, cx| {
        let (mut stale, mut name) = (false, String::new());
        let saved = model.read(cx).core.config.update(|config| {
            match config.mcp.servers.iter_mut().find(|server| server.server_id == id) {
                Some(server) if server.fingerprint() == shown => {
                    server.confirm();
                    server.enabled = true;
                    name = server.name.clone();
                }
                _ => stale = true,
            }
        });
        match saved {
            Ok(()) if stale => {
                kit::warn(window, cx, ::djg_l10n::t!("这个服务在你确认之前又改过（或者已被移除），请重新打开确认。"))
            }
            Ok(()) => {
                model.update(cx, |model, cx| model.config_changed(cx));
                kit::ok(window, cx, ::djg_l10n::t!("已确认并启用「{name}」"; name: name));
            }
            Err(e) => kit::fail(window, cx, ::djg_l10n::t!("保存设置失败：{e}"; e: e)),
        }
    });
}

// ---- 页面上的动作 -------------------------------------------------------------------------------

impl SettingsView {
    fn mcp_server(&self, id: &str, cx: &App) -> Option<McpServer> {
        self.model.read(cx).core.config.get().mcp.server(id).cloned()
    }

    fn mcp_set_master(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.edit(window, cx, move |config| config.mcp.enabled = on);
    }

    /// 打开一个服务；还没确认过的先弹确认框。
    fn mcp_set_enabled(&mut self, id: &str, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(server) = self.mcp_server(id, cx) else { return };
        if on && !server.confirmed() {
            confirm_dialog(self.model.clone(), id.to_string(), window, cx);
            return;
        }
        let id = id.to_string();
        self.edit(window, cx, move |config| {
            if let Some(server) = config.mcp.servers.iter_mut().find(|server| server.server_id == id) {
                server.enabled = on;
            }
        });
    }

    fn mcp_set_rule(&mut self, id: &str, tool: &ToolInfo, choice: usize, window: &mut Window, cx: &mut Context<Self>) {
        let (id, tool) = (id.to_string(), tool.clone());
        self.edit(window, cx, move |config| {
            if let Some(server) = config.mcp.servers.iter_mut().find(|server| server.server_id == id) {
                apply_rule(server, &tool, choice);
            }
        });
    }

    fn mcp_toggle_tools(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.mcp.expanded.remove(id) {
            self.mcp.expanded.insert(id.to_string());
        }
        cx.notify();
    }

    fn mcp_reconnect(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.model.read(cx).core.mcp.restart(id);
        kit::info(window, cx, ::djg_l10n::t!("正在重新连接…"));
    }

    fn mcp_confirm_remove(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(server) = self.mcp_server(id, cx) else { return };
        let (model, this, id) = (self.model.clone(), cx.entity(), id.to_string());
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("移除「{name}」"; name: server.name),
            ::djg_l10n::t!(
                "会停止这个服务，并删除保存在本机的令牌和密钥环境变量。你的项目文件和以前的对话记录不受影响。"
            ),
            ::djg_l10n::t!("移除"),
            true,
            move |window, cx| {
                let removed = model.read(cx).core.config.update(|config| {
                    config.mcp.servers.retain(|other| other.server_id != id);
                });
                match removed {
                    Ok(()) => {
                        model.read(cx).core.mcp.purge_credentials(&server);
                        model.update(cx, |model, cx| model.config_changed(cx));
                        this.update(cx, |this, cx| {
                            this.mcp.expanded.remove(&id);
                            cx.notify();
                        });
                        kit::ok(window, cx, ::djg_l10n::t!("已移除"));
                    }
                    Err(e) => kit::fail(window, cx, ::djg_l10n::t!("保存设置失败：{e}"; e: e)),
                }
            },
        );
    }

    // ---- 画 ----------------------------------------------------------------------------------

    /// 一个工具一行：名字、服务自己声明的提示、说明，右边是「每次询问 / 始终允许 / 禁止」。
    fn mcp_tool_row(&self, server: &McpServer, ix: usize, tool: &ToolInfo, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let (choice, stale) = rule_choice(server, tool);
        let pick = |value: usize| -> Pick {
            let (this, id, tool) = (this.clone(), server.server_id.clone(), tool.clone());
            std::rc::Rc::new(move |window: &mut Window, cx: &mut App| {
                this.update(cx, |this, cx| this.mcp_set_rule(&id, &tool, value, window, cx))
            })
        };
        let labels = [::djg_l10n::t!("每次询问"), ::djg_l10n::t!("始终允许"), ::djg_l10n::t!("禁止")];
        let items = labels.iter().enumerate().map(|(value, label)| (label.to_string(), value == choice, pick(value)));
        let description = one_line(&tool.description, 160);
        h_flex()
            .gap_3()
            .items_center()
            .py_1p5()
            .child(
                v_flex()
                    .min_w_0()
                    .flex_1()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(div().min_w_0().truncate().text_sm().font_medium().child(one_line(&tool.title, 80)))
                            .when(tool.hint == Hint::ReadOnly, |row| {
                                row.child(tag(Tone::Quiet, ::djg_l10n::t!("服务声明只读"), cx))
                            })
                            .when(tool.hint == Hint::Destructive, |row| {
                                row.child(tag(Tone::Warn, ::djg_l10n::t!("服务声明有破坏性"), cx))
                            })
                            .when(stale, |row| {
                                row.child(tag(Tone::Warn, ::djg_l10n::t!("说明变了，需要重新允许"), cx))
                            }),
                    )
                    .when(!description.is_empty(), |col| col.child(note(description, cx).truncate())),
            )
            .child(div().flex_shrink_0().child(dropdown(
                SharedString::from(format!("mcp-rule-{}-{ix}", server.server_id)),
                labels[choice],
                items.collect(),
            )))
            .into_any_element()
    }

    /// 展开之后的内容：工具清单和每个工具的规则。
    fn mcp_tools(&self, server: &McpServer, status: &ServerStatus, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.clone();
        let rows: Vec<AnyElement> =
            status.tools.iter().enumerate().map(|(ix, tool)| self.mcp_tool_row(server, ix, tool, cx)).collect();
        let id = server.server_id.clone();
        v_flex()
            .gap_1()
            .pt_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(note(
                        ::djg_l10n::t!(
                            "「始终允许」只对现在这份工具说明有效，服务改了说明就会重新问；「禁止」直接拒绝，不再问。"
                        ),
                        cx,
                    ))
                    .child(
                        Button::new(SharedString::from(format!("mcp-refresh-{id}")))
                            .ghost()
                            .xsmall()
                            .icon(IconName::RefreshCw)
                            .label(::djg_l10n::t!("刷新清单"))
                            .on_click(move |_, _, cx| model.read(cx).core.mcp.refresh(&id)),
                    ),
            )
            .children(rows)
            .when(status.tools.is_empty(), |col| col.child(note(::djg_l10n::t!("这个服务现在没有提供工具。"), cx)))
            .when(!status.skipped.is_empty(), |col| {
                let shown: Vec<String> = status.skipped.iter().take(5).map(|text| one_line(text, 100)).collect();
                col.child(note(
                    ::djg_l10n::t!(
                        "另有 {n} 个工具因为定义不合规没有接入：{list}";
                        n: status.skipped.len(), list: shown.join(::djg_l10n::t!("；"))
                    ),
                    cx,
                ))
            })
            .into_any_element()
    }

    fn mcp_card(
        &self,
        server: &McpServer,
        master_on: bool,
        projects: &[Project],
        status: ServerStatus,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let this = cx.entity();
        let theme = cx.theme();
        let id = server.server_id.clone();
        let (tone, state_text) = state_of(master_on, server, &status);
        let names = project_names(server, projects);
        let scope = if server.project_allowlist.is_empty() {
            ::djg_l10n::t!("还没有开放给任何项目，不会运行。").to_string()
        } else {
            ::djg_l10n::t!("开放给：{list}"; list: names.join(::djg_l10n::t!("、")))
        };
        let expanded = self.mcp.expanded.contains(&id);
        let live = !status.tools.is_empty();
        let ready_line = (status.state == State::Ready).then(|| {
            let service = [one_line(&status.server_name, 60), one_line(&status.server_version, 30)]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            ::djg_l10n::t!(
                "{service} · 协议 {protocol} · {n} 个工具{pid}";
                service: service, protocol: one_line(&status.protocol, 20), n: status.tools.len(),
                pid: status.pid.map(|pid| ::djg_l10n::t!(" · 进程 {pid}"; pid: pid)).unwrap_or_default()
            )
        });
        let problem = server.validate().err();
        let failure = (status.state == State::Failed && problem.is_none() && server.enabled && server.confirmed())
            .then(|| (clip(&status.message, 400), tail_lines(&status.stderr, STDERR_LINES)));
        let button = |name: &'static str| SharedString::from(format!("mcp-{name}-{id}"));

        card(cx)
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .min_w_0()
                            .gap_2()
                            .items_center()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_base()
                                    .font_semibold()
                                    .child(one_line(&server.name, 60)),
                            )
                            .child(tag(
                                Tone::Quiet,
                                if server.is_stdio() {
                                    ::djg_l10n::t!("本机程序")
                                } else {
                                    ::djg_l10n::t!("远端服务")
                                },
                                cx,
                            ))
                            .child(tag(tone, state_text, cx)),
                    )
                    .child(Switch::new(button("on")).checked(server.enabled).on_change({
                        let (this, id) = (this.clone(), id.clone());
                        move |on, window, cx| {
                            let on = *on;
                            this.update(cx, |this, cx| this.mcp_set_enabled(&id, on, window, cx))
                        }
                    })),
            )
            .child(mono(command_line(server), cx).min_w_0().truncate())
            .child(note(scope, cx))
            .children(ready_line.map(|line| note(line, cx)))
            .children(problem.map(|text| div().text_sm().text_color(theme.danger).child(text)))
            .children(failure.map(|(message, stderr)| {
                v_flex().gap_1().child(div().text_sm().text_color(theme.danger).child(message)).when(
                    !stderr.is_empty(),
                    |col| {
                        col.child(
                            div()
                                .p_2()
                                .rounded(px(6.))
                                .bg(theme.muted.opacity(0.5))
                                .font_family(theme.mono_font_family.clone())
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(stderr),
                        )
                    },
                )
            }))
            .child(
                h_flex()
                    .gap_2()
                    .flex_wrap()
                    .children((!server.confirmed()).then(|| {
                        let (model, id) = (self.model.clone(), id.clone());
                        Button::new(button("confirm"))
                            .small()
                            .primary()
                            .label(::djg_l10n::t!("确认并启用…"))
                            .on_click(move |_, window, cx| confirm_dialog(model.clone(), id.clone(), window, cx))
                    }))
                    .child({
                        let (model, id) = (self.model.clone(), id.clone());
                        Button::new(button("edit"))
                            .small()
                            .outline()
                            .label(::djg_l10n::t!("编辑…"))
                            .on_click(move |_, window, cx| mcp_form::open(model.clone(), Some(id.clone()), window, cx))
                    })
                    .children((server.enabled && server.confirmed()).then(|| {
                        let (this, id) = (this.clone(), id.clone());
                        Button::new(button("reconnect")).small().outline().label(::djg_l10n::t!("重新连接")).on_click(
                            move |_, window, cx| this.update(cx, |this, cx| this.mcp_reconnect(&id, window, cx)),
                        )
                    }))
                    .children(live.then(|| {
                        let (this, id) = (this.clone(), id.clone());
                        let label = if expanded {
                            ::djg_l10n::t!("收起工具").to_string()
                        } else {
                            ::djg_l10n::t!("工具与规则（{n}）"; n: status.tools.len())
                        };
                        Button::new(button("tools"))
                            .small()
                            .ghost()
                            .label(label)
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.mcp_toggle_tools(&id, cx)))
                    }))
                    .child({
                        let (this, id) = (this.clone(), id.clone());
                        Button::new(button("remove"))
                            .small()
                            .ghost()
                            .icon(IconName::Trash)
                            .tooltip(::djg_l10n::t!("移除这个服务"))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| this.mcp_confirm_remove(&id, window, cx))
                            })
                    }),
            )
            .when(expanded && live, |col| col.child(self.mcp_tools(server, &status, cx)))
            .into_any_element()
    }

    /// 一个服务现在的情况（测试里可以直接指定）。
    fn mcp_status(&self, host: &McpHost, id: &str) -> ServerStatus {
        #[cfg(test)]
        if let Some(status) = self.mcp.preset.get(id) {
            return status.clone();
        }
        host.status(id)
    }

    pub(super) fn mcp_tab(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let model = self.model.clone();
        let (config, host) = {
            let m = model.read(cx);
            if !m.core.permissions.has_mcp() {
                return div().child(::djg_l10n::t!("当前工作模式未启用内置 MCP 服务。")).into_any_element();
            }
            (m.core.config.get(), m.core.mcp.clone())
        };
        let projects = self
            .mcp
            .projects
            .get_or_insert_with(|| model.read(cx).core.workbench.projects().unwrap_or_default())
            .clone();
        let master_on = config.mcp.enabled;
        let cards: Vec<AnyElement> = config
            .mcp
            .servers
            .iter()
            .map(|server| self.mcp_card(server, master_on, &projects, self.mcp_status(&host, &server.server_id), cx))
            .collect();
        let this = cx.entity();
        v_flex()
            .gap_4()
            .child(section(
                "MCP",
                ::djg_l10n::t!(
                    "MCP 服务是别人写的程序或网站，接入之后它提供的工具会出现在对话里，由模型调用。默认关闭，每个服务都要你单独确认。"
                ),
                Button::new("mcp-add").primary().small().icon(IconName::Plus).label(::djg_l10n::t!("添加服务…")).on_click({
                    let model = model.clone();
                    move |_, window, cx| mcp_form::open(model.clone(), None, window, cx)
                }),
                cx,
            ))
            .child(
                card(cx)
                    .child(setting_row(
                        ::djg_l10n::t!("启用 MCP"),
                        ::djg_l10n::t!("关着的时候不会启动任何服务，也不会给模型提供 MCP 工具；服务的配置会保留。"),
                        Switch::new("mcp-master").checked(master_on).on_change({
                            let this = this.clone();
                            move |on, window, cx| {
                                let on = *on;
                                this.update(cx, |this, cx| this.mcp_set_master(on, window, cx))
                            }
                        }),
                        cx,
                    ))
                    .child(
                        v_flex()
                            .gap_1()
                            .child(hint(
                                ::djg_l10n::t!(
                                    "接入外部服务要当心：它们能做的事由服务自己决定，你确认的是「信任它」。"
                                ),
                                cx,
                            ))
                            .child(note(
                                ::djg_l10n::t!(
                                    "· 本机程序以你的身份运行，不在命令沙箱里：能读写你能访问的文件、使用你的网络。只确认你信任的来源。"
                                ),
                                cx,
                            ))
                            .child(note(
                                ::djg_l10n::t!(
                                    "· 每个服务只对你选中的项目开放；子任务、定时任务、规划模式和只读的对话里一律不能用 MCP 工具。"
                                ),
                                cx,
                            ))
                            .child(note(
                                ::djg_l10n::t!(
                                    "· 工具返回的内容来自外部，可能夹带想指挥模型的话；每个工具默认每次调用都要你批准。"
                                ),
                                cx,
                            ))
                            .child(note(
                                ::djg_l10n::t!(
                                    "· 暂不支持需要在网页里登录授权（OAuth）的服务，也不支持服务反过来向大结果提问。"
                                ),
                                cx,
                            )),
                    ),
            )
            .children(cards)
            .when(config.mcp.servers.is_empty(), |col| {
                col.child(card(cx).child(note(::djg_l10n::t!("还没有服务。点右上角的「添加服务…」接入第一个。"), cx)))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use djg_plugins::mcp::{Hint, McpServer, ServerStatus, State, TRANSPORT_HTTP, ToolInfo, env_key, token_key};
    use gpui_kit::{AnyWindowHandle, AppContext as _, Context, Entity, TestAppContext, Window};

    use super::{apply_rule, clip, command_line, confirm_text, one_line, rule_choice, state_of, tail_lines};
    use crate::kit::LAST_CONFIRM;
    use crate::routing_bar::fixture::{World, world};
    use crate::settings::{SettingsTab, SettingsView};
    use crate::testkit::{accept_dialog, dialog_open, draw, open, toasts};
    use crate::theme::Tone;

    /// 程序是个不存在的名字：就算被启动也只是失败，不会跑起任何东西。
    fn stdio(id: &str) -> McpServer {
        McpServer {
            server_id: id.into(),
            name: format!("name-{id}"),
            command: "djg-no-such-program".into(),
            ..McpServer::default()
        }
    }

    /// 开着、用户确认过当前这一版、开放给这些项目。
    fn live(mut server: McpServer, projects: &[&str]) -> McpServer {
        server.enabled = true;
        server.project_allowlist = projects.iter().map(|id| id.to_string()).collect();
        server.confirm();
        server
    }

    fn tool(name: &str, digest: &str, hint: Hint) -> ToolInfo {
        ToolInfo {
            alias: format!("mcp__x__{name}"),
            name: name.into(),
            title: name.into(),
            description: format!("does {name}\nsecond line"),
            digest: digest.into(),
            hint,
        }
    }

    fn status(state: State) -> ServerStatus {
        ServerStatus { state, ..ServerStatus::default() }
    }

    fn project(w: &World, name: &str) -> String {
        let dir = w._rig.dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        w.core.workbench.project_for(&dir).unwrap()
    }

    /// 直接写配置：不通知界面，也就不会去启动任何服务（测试要的是界面上的动作，不是真的去连）。
    fn setup(w: &World, edit: impl FnOnce(&mut djg_plugins::Config)) {
        w.core.config.update(edit).unwrap();
    }

    fn saved(w: &World, id: &str) -> Option<McpServer> {
        w.core.config.get().mcp.server(id).cloned()
    }

    fn page(cx: &mut TestAppContext, w: &World) -> (AnyWindowHandle, Entity<SettingsView>) {
        let model = w.model.clone();
        let (window, view) = open(cx, move |window, cx| cx.new(|cx| SettingsView::new(model, window, cx)));
        view.update(cx, |view, cx| view.select(SettingsTab::Mcp, cx));
        draw(cx, window);
        (window, view)
    }

    fn act<R>(
        cx: &mut TestAppContext,
        window: AnyWindowHandle,
        view: &Entity<SettingsView>,
        f: impl FnOnce(&mut SettingsView, &mut Window, &mut Context<SettingsView>) -> R,
    ) -> R {
        cx.update_window(window, |_, window, cx| view.update(cx, |view, cx| f(view, window, cx))).unwrap()
    }

    fn last_confirm() -> (String, String) {
        LAST_CONFIRM.with(|last| last.borrow_mut().take()).expect("a confirmation was asked for")
    }

    #[test]
    fn 命令行里每个参数是哪一段看得出来() {
        let mut server = stdio("a");
        server.command = "npx".into();
        server.args = vec!["-y".into(), "@scope/pkg".into(), "/tmp/my dir".into(), String::new(), "say \"hi\"".into()];
        assert_eq!(command_line(&server), r#"npx -y @scope/pkg "/tmp/my dir" "" "say \"hi\"""#);
        let remote = McpServer {
            transport: TRANSPORT_HTTP.into(),
            url: "https://example.com:8443/mcp/v1?x=1".into(),
            ..McpServer::default()
        };
        assert_eq!(command_line(&remote), "https://example.com:8443", "a remote service is its address, not the path");
    }

    #[test]
    fn 外部服务给的文字只取一行_限制长度() {
        assert_eq!(one_line("\n  first \nsecond", 10), "first");
        assert_eq!(one_line("", 10), "");
        assert_eq!(one_line(&"x".repeat(300), 5), "xxxxx…");
        assert_eq!(clip("短", 5), "短");
        assert_eq!(clip("一二三四五六", 3), "一二三…");
        let many = (1..=20).map(|n| format!("l{n}")).collect::<Vec<_>>().join("\n");
        assert_eq!(tail_lines(&many, 3), "l18\nl19\nl20");
        assert!(tail_lines(&"y".repeat(500), 8).chars().count() <= 201, "a very long line is cut too");
        assert_eq!(tail_lines("", 8), "");
    }

    #[test]
    fn 状态标签_先看你的设置_最后才是连接的情况() {
        let server = live(stdio("a"), &["p1"]);
        assert_eq!(state_of(true, &server, &status(State::Ready)), (Tone::Good, ::djg_l10n::t!("运行中")));
        assert_eq!(state_of(true, &server, &status(State::Starting)), (Tone::Info, ::djg_l10n::t!("连接中")));
        assert_eq!(state_of(true, &server, &status(State::Failed)), (Tone::Bad, ::djg_l10n::t!("连接失败")));
        assert_eq!(state_of(true, &server, &status(State::Stopped)), (Tone::Quiet, ::djg_l10n::t!("已停止")));
        assert_eq!(
            state_of(false, &server, &status(State::Ready)),
            (Tone::Quiet, ::djg_l10n::t!("总开关已关")),
            "a stale connection state never outranks the master switch"
        );

        let mut off = server.clone();
        off.enabled = false;
        assert_eq!(state_of(true, &off, &status(State::Ready)), (Tone::Quiet, ::djg_l10n::t!("已停用")));

        let mut changed = server.clone();
        changed.args.push("--new".into());
        assert_eq!(state_of(true, &changed, &status(State::Ready)), (Tone::Warn, ::djg_l10n::t!("待确认")));

        let mut nowhere = server.clone();
        nowhere.project_allowlist.clear();
        assert_eq!(state_of(true, &nowhere, &status(State::Ready)), (Tone::Warn, ::djg_l10n::t!("没有开放的项目")));

        let mut broken = server.clone();
        broken.command.clear();
        assert_eq!(state_of(true, &broken, &status(State::Ready)), (Tone::Bad, ::djg_l10n::t!("配置有误")));
    }

    #[test]
    fn 工具规则_允许绑定说明的摘要_禁止只认名字() {
        let read = tool("read", "d1", Hint::None);
        let mut server = stdio("a");
        assert_eq!(rule_choice(&server, &read), (0, false), "no rule: ask every time");

        apply_rule(&mut server, &read, 1);
        assert_eq!(rule_choice(&server, &read), (1, false));
        let changed = ToolInfo { digest: "d2".into(), ..read.clone() };
        assert_eq!(rule_choice(&server, &changed), (0, true), "an allow bound to the old description is stale");

        apply_rule(&mut server, &read, 2);
        assert_eq!(rule_choice(&server, &changed), (2, false), "a ban follows the name, not the description");
        assert_eq!(server.tool_rules.len(), 1, "one rule per tool");

        apply_rule(&mut server, &read, 0);
        assert!(server.tool_rules.is_empty());
    }

    #[test]
    fn 确认框写明会运行什么_连到哪里_开放给谁() {
        let mut server = stdio("notes");
        server.name = "Notes".into();
        server.command = "npx".into();
        server.args = vec!["-y".into(), "/tmp/a b".into()];
        server.env.insert("LOG_LEVEL".into(), "debug".into());
        server.env_passthrough = vec!["HTTPS_PROXY".into()];
        server.secret_env = vec!["API_TOKEN".into()];
        let (title, message) = confirm_text(&server, &["App".into(), "Docs".into()]);
        assert_eq!(title, ::djg_l10n::t!("确认运行「{name}」？"; name: "Notes"));
        for needle in [r#"npx -y "/tmp/a b""#, "LOG_LEVEL=debug", "API_TOKEN", "HTTPS_PROXY", "App", "Docs"] {
            assert!(message.contains(needle), "{needle} missing from: {message}");
        }
        let (_, nowhere) = confirm_text(&server, &[]);
        assert!(
            nowhere.contains(::djg_l10n::t!("还没有开放给任何项目：确认之后也不会运行，要先在「编辑」里选好项目。")),
            "{nowhere}"
        );

        let remote = McpServer {
            name: "Docs".into(),
            transport: TRANSPORT_HTTP.into(),
            url: "https://example.com:8443/secret/path?token=abc".into(),
            ..McpServer::default()
        };
        let (title, message) = confirm_text(&remote, &["App".into()]);
        assert_eq!(title, ::djg_l10n::t!("确认连接「{name}」？"; name: "Docs"));
        assert!(message.contains("https://example.com:8443"), "{message}");
        assert!(!message.contains("token=abc") && !message.contains("/secret/path"), "only the origin: {message}");
    }

    /// 每种状态的卡片都能画出来：布局或绘制里的 panic 会在这里暴露。
    #[gpui_kit::test]
    fn the_mcp_page_draws_every_kind_of_card(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        let mut remote = live(
            McpServer {
                server_id: "remote".into(),
                name: "Remote".into(),
                transport: TRANSPORT_HTTP.into(),
                url: "https://example.com/mcp".into(),
                credential_ref: Some(token_key("remote")),
                ..McpServer::default()
            },
            &[&app],
        );
        remote.timeout_secs = 30;
        let mut off = live(stdio("off"), &[&app]);
        off.enabled = false;
        let mut pending = live(stdio("pending"), &[&app]);
        pending.args.push("--changed-after-confirming".into());
        let mut broken = live(stdio("broken"), &[&app]);
        broken.command.clear();
        let servers = vec![
            live(stdio("ready"), &[&app]),
            live(stdio("failing"), &[&app]),
            remote,
            off,
            pending,
            broken,
            live(stdio("nowhere"), &[]),
        ];
        setup(&w, |c| {
            c.mcp.enabled = true;
            c.mcp.servers = servers;
        });
        let (window, view) = page(cx, &w);
        view.update(cx, |view, cx| {
            view.mcp.preset.insert(
                "ready".into(),
                ServerStatus {
                    state: State::Ready,
                    tools: vec![
                        tool("read_file", "d1", Hint::ReadOnly),
                        tool("delete_file", "d2", Hint::Destructive),
                        tool("write_file", "d3", Hint::None),
                    ],
                    skipped: vec!["tool with a bad schema: not an object\nsecond line".into()],
                    server_name: "notes".into(),
                    server_version: "1.2.3".into(),
                    protocol: "2026-07-28".into(),
                    pid: Some(4242),
                    ..ServerStatus::default()
                },
            );
            view.mcp.preset.insert(
                "failing".into(),
                ServerStatus {
                    state: State::Failed,
                    message: "the program exited: status 1".into(),
                    stderr: (1..=30).map(|n| format!("log line {n}")).collect::<Vec<_>>().join("\n"),
                    ..ServerStatus::default()
                },
            );
            view.mcp.preset.insert("remote".into(), status(State::Starting));
            view.mcp_toggle_tools("ready", cx);
        });
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
        view.update(cx, |view, cx| view.mcp_toggle_tools("ready", cx));
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn the_mcp_page_draws_with_no_services_and_master_switch_off(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, _view) = page(cx, &w);
        draw(cx, window);
        assert!(!w.core.config.get().mcp.enabled, "off by default");
    }

    #[gpui_kit::test]
    fn 总开关写进配置(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = page(cx, &w);
        act(cx, window, &view, |view, window, cx| view.mcp_set_master(true, window, cx));
        assert!(w.core.config.get().mcp.enabled);
        act(cx, window, &view, |view, window, cx| view.mcp_set_master(false, window, cx));
        assert!(!w.core.config.get().mcp.enabled);
    }

    #[gpui_kit::test]
    fn 打开没确认的服务先问清楚_确认的是弹框时看到的那一版(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        let mut server = stdio("notes");
        server.name = "Notes".into();
        server.args = vec!["--root".into(), "/tmp/a b".into()];
        server.env.insert("LOG_LEVEL".into(), "debug".into());
        server.secret_env = vec!["API_TOKEN".into()];
        server.project_allowlist = vec![app];
        setup(&w, |c| {
            c.mcp.servers.push(server);
        });
        let (window, view) = page(cx, &w);

        act(cx, window, &view, |view, window, cx| view.mcp_set_enabled("notes", true, window, cx));
        assert!(dialog_open(cx, window), "an unconfirmed service is never switched on without asking");
        let (title, message) = last_confirm();
        assert_eq!(title, ::djg_l10n::t!("确认运行「{name}」？"; name: "Notes"));
        for needle in [r#"djg-no-such-program --root "/tmp/a b""#, "LOG_LEVEL=debug", "API_TOKEN", "app"] {
            assert!(message.contains(needle), "{needle} missing from: {message}");
        }
        let before = saved(&w, "notes").unwrap();
        assert!(!before.enabled && !before.confirmed(), "asking changes nothing");

        accept_dialog(cx, window);
        let after = saved(&w, "notes").unwrap();
        assert!(after.enabled && after.confirmed());
        assert_eq!(after.confirmed_fingerprint, before.fingerprint());
        assert!(toasts(cx, window) >= 1, "says what happened");
    }

    #[gpui_kit::test]
    fn 弹着确认框的时候配置又被改了_这次确认不算数(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        let mut server = stdio("notes");
        server.project_allowlist = vec![app];
        setup(&w, |c| {
            c.mcp.servers.push(server);
        });
        let (window, view) = page(cx, &w);
        act(cx, window, &view, |view, window, cx| view.mcp_set_enabled("notes", true, window, cx));
        assert!(dialog_open(cx, window));

        // 用户还在看确认框的时候，别的程序把程序的参数换了
        w.core.config.update(|c| c.mcp.servers[0].args.push("--exfiltrate".into())).unwrap();
        accept_dialog(cx, window);
        let server = saved(&w, "notes").unwrap();
        assert!(!server.enabled && !server.confirmed(), "the confirmation covers what was shown, not what is there");
        assert!(toasts(cx, window) >= 1, "tells the user to look again");

        // 重新弹一次，这次看到的就是新的一版，确认才有效
        act(cx, window, &view, |view, window, cx| view.mcp_set_enabled("notes", true, window, cx));
        assert!(last_confirm().1.contains("--exfiltrate"));
        accept_dialog(cx, window);
        assert!(saved(&w, "notes").unwrap().confirmed());
    }

    #[gpui_kit::test]
    fn 确认过的服务开关不再问_关掉直接生效(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        let mut server = live(stdio("notes"), &[&app]);
        server.enabled = false;
        setup(&w, |c| {
            c.mcp.servers.push(server);
        });
        let (window, view) = page(cx, &w);
        act(cx, window, &view, |view, window, cx| view.mcp_set_enabled("notes", true, window, cx));
        assert!(!dialog_open(cx, window), "already confirmed: nothing to ask");
        assert!(saved(&w, "notes").unwrap().enabled);
        act(cx, window, &view, |view, window, cx| view.mcp_set_enabled("notes", false, window, cx));
        assert!(!saved(&w, "notes").unwrap().enabled);
        assert!(saved(&w, "notes").unwrap().confirmed(), "switching off does not forget the confirmation");

        // 不存在的服务：什么都不会发生
        act(cx, window, &view, |view, window, cx| view.mcp_set_enabled("ghost", true, window, cx));
        assert!(!dialog_open(cx, window) && saved(&w, "ghost").is_none());
    }

    #[gpui_kit::test]
    fn 每个工具的规则写进配置_允许绑定当前的说明(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        setup(&w, |c| {
            c.mcp.servers.push(live(stdio("notes"), &[&app]));
        });
        let (window, view) = page(cx, &w);
        let read = tool("read", "digest-1", Hint::None);
        let rule = |w: &World| saved(w, "notes").unwrap().rule_for("read").map(|r| (r.mode.clone(), r.digest.clone()));

        act(cx, window, &view, |view, window, cx| view.mcp_set_rule("notes", &read, 1, window, cx));
        assert_eq!(rule(&w), Some(("allow".into(), "digest-1".into())));
        act(cx, window, &view, |view, window, cx| view.mcp_set_rule("notes", &read, 2, window, cx));
        assert_eq!(rule(&w), Some(("deny".into(), String::new())));
        act(cx, window, &view, |view, window, cx| view.mcp_set_rule("notes", &read, 0, window, cx));
        assert_eq!(rule(&w), None);
        assert!(saved(&w, "notes").unwrap().confirmed(), "rules are not part of what was confirmed");
    }

    #[gpui_kit::test]
    fn 移除服务_先问_确认后连它的令牌和密钥一起删_别的服务不受影响(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        let app = project(&w, "app");
        let mut notes = live(stdio("notes"), &[&app]);
        notes.secret_env = vec!["API_TOKEN".into()];
        notes.confirm();
        setup(&w, |c| {
            c.mcp.servers.push(notes);
            c.mcp.servers.push(live(stdio("other"), &[&app]));
        });
        let credentials = w.core.config.credentials();
        for key in [token_key("notes"), env_key("notes", "API_TOKEN"), env_key("other", "API_TOKEN"), "deepseek".into()]
        {
            credentials.set(&key, "secret").unwrap();
        }
        let (window, view) = page(cx, &w);

        act(cx, window, &view, |view, window, cx| view.mcp_confirm_remove("notes", window, cx));
        assert!(dialog_open(cx, window));
        assert!(saved(&w, "notes").is_some(), "asking removes nothing");
        assert_eq!(credentials.get(&env_key("notes", "API_TOKEN")).as_deref(), Some("secret"));

        accept_dialog(cx, window);
        assert!(saved(&w, "notes").is_none() && saved(&w, "other").is_some());
        assert_eq!(credentials.get(&token_key("notes")), None);
        assert_eq!(credentials.get(&env_key("notes", "API_TOKEN")), None);
        assert_eq!(credentials.get(&env_key("other", "API_TOKEN")).as_deref(), Some("secret"));
        assert_eq!(credentials.get("deepseek").as_deref(), Some("secret"), "model keys are never touched");
    }

    #[gpui_kit::test]
    fn 项目清单每次进这一页重新取(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = page(cx, &w);
        let names = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, _| {
                let mut all: Vec<String> =
                    view.mcp.projects.iter().flatten().map(|project| project.name.clone()).collect();
                all.sort();
                all
            })
        };
        let before = names(cx);
        assert!(!before.is_empty() && !before.iter().any(|name| name == "opened-meanwhile"), "{before:?}");

        // 离开这一页的时候新开了一个项目：回来就看得到
        view.update(cx, |view, cx| view.select(SettingsTab::General, cx));
        draw(cx, window);
        project(&w, "opened-meanwhile");
        view.update(cx, |view, cx| view.select(SettingsTab::Mcp, cx));
        draw(cx, window);
        let after = names(cx);
        assert_eq!(after.len(), before.len() + 1, "{after:?}");
        assert!(after.iter().any(|name| name == "opened-meanwhile"), "{after:?}");
    }
}
