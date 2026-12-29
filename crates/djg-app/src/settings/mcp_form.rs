//! 「添加 / 编辑 MCP 服务」的表单。
//!
//! 令牌和密钥环境变量只写进凭据库、不进配置文件，保存之后也不再显示（只留名字）。保存只写配置，不替用户确认：
//! 新服务、或者改了「会运行什么、连到哪里」的服务，要回到列表里点「确认并启用」。

use std::cell::Cell;
use std::collections::HashSet;

use djg_plugins::mcp::{McpServer, TRANSPORT_HTTP, TRANSPORT_STDIO, env_key, token_key};
use djg_plugins::workbench::Project;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::ScrollableElement as _;

use crate::kit::{self, Segmented, field, note};
use crate::model::Model;
use crate::prelude::*;

/// 每行一个：去掉两头的空白，空行不要。
fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::trim).filter(|line| !line.is_empty()).map(str::to_string).collect()
}

/// 用空白、逗号或顿号隔开的一串名字；重复的只留第一个。
fn words(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for word in text.split(|c: char| c.is_whitespace() || matches!(c, ',' | '，' | '、' | ';' | '；')) {
        if !word.is_empty() && !out.iter().any(|seen| seen == word) {
            out.push(word.to_string());
        }
    }
    out
}

/// 每行一个 `NAME=值`：值里可以再有 `=`，名字合不合法交给配置自己检查。同一个名字写了两次是错的。
fn pairs(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    for line in lines(text) {
        let Some((name, value)) = line.split_once('=') else {
            return Err(::djg_l10n::t!("环境变量要写成 NAME=值，每行一个：{line}"; line: line));
        };
        let name = name.trim().to_string();
        if out.iter().any(|(seen, _)| *seen == name) {
            return Err(::djg_l10n::t!("环境变量 {name} 写了不止一次。"; name: name));
        }
        out.push((name, value.trim().to_string()));
    }
    Ok(out)
}

/// 表单填完之后要落下的东西：先写凭据，再写配置，最后清掉不要的凭据。
struct Draft {
    server: McpServer,
    /// 要写进凭据库的（键，值）。
    store: Vec<(String, String)>,
    /// 配置保存成功之后要从凭据库里删掉的键。
    remove: Vec<String>,
}

/// 保存之后的情况，用来给用户一句合适的提示。
#[derive(Debug, PartialEq, Eq)]
struct Saved {
    id: String,
    name: String,
    added: bool,
    /// 保存之后这个服务还是「已确认」的（只改了名字、开放的项目这类不影响确认的内容）。
    confirmed: bool,
}

struct McpForm {
    model: Entity<Model>,
    /// 编辑已有服务时的原样；添加是 `None`。
    original: Option<McpServer>,
    name: Entity<InputState>,
    stdio: bool,
    command: Entity<InputState>,
    args: Entity<TextareaState>,
    env: Entity<TextareaState>,
    passthrough: Entity<InputState>,
    secrets: Entity<TextareaState>,
    /// 已经存在凭据库里、保存后继续保留的密钥环境变量名。
    kept_secrets: Vec<String>,
    url: Entity<InputState>,
    token: Entity<InputState>,
    /// 凭据库里已经有这个服务的令牌；留空就是保持不变。
    has_token: bool,
    clear_token: bool,
    timeout: Entity<InputState>,
    budget: Entity<InputState>,
    projects: Vec<Project>,
    picked: HashSet<String>,
}

fn input(
    window: &mut Window,
    cx: &mut Context<McpForm>,
    value: String,
    placeholder: &'static str,
) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(value))
}

fn area(
    window: &mut Window,
    cx: &mut Context<McpForm>,
    value: String,
    placeholder: &'static str,
) -> Entity<TextareaState> {
    cx.new(|cx| TextareaState::new(window, cx).rows(3).placeholder(placeholder).default_value(value))
}

impl McpForm {
    fn new(model: Entity<Model>, original: Option<McpServer>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let server = original.clone().unwrap_or_default();
        let (projects, has_token) = {
            let m = model.read(cx);
            let has_token =
                server.credential_ref.as_deref().is_some_and(|key| m.core.config.credentials().get(key).is_some());
            (m.core.workbench.projects().unwrap_or_default(), has_token)
        };
        let token_placeholder = if has_token {
            ::djg_l10n::t!("已保存。留空表示不改，粘贴新的就换掉")
        } else {
            ::djg_l10n::t!("服务要求认证时，粘贴令牌（不需要就留空）")
        };
        let token = cx.new(|cx| InputState::new(window, cx).masked(true).placeholder(token_placeholder));
        Self {
            name: input(window, cx, server.name.clone(), ::djg_l10n::t!("例如 文件系统")),
            stdio: server.is_stdio(),
            command: input(window, cx, server.command.clone(), ::djg_l10n::t!("例如 npx、uvx，或程序的完整路径")),
            args: area(window, cx, server.args.join("\n"), ::djg_l10n::t!("每行一个参数")),
            env: area(
                window,
                cx,
                server.env.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("\n"),
                ::djg_l10n::t!("每行 NAME=值，例如 LOG_LEVEL=debug"),
            ),
            passthrough: input(
                window,
                cx,
                server.env_passthrough.join(" "),
                ::djg_l10n::t!("例如 HTTPS_PROXY NODE_EXTRA_CA_CERTS"),
            ),
            secrets: area(window, cx, String::new(), ::djg_l10n::t!("每行 NAME=值，例如 API_TOKEN=sk-…")),
            kept_secrets: server.secret_env.clone(),
            url: input(window, cx, server.url.clone(), "https://example.com/mcp"),
            token,
            has_token,
            clear_token: false,
            timeout: input(window, cx, server.timeout_secs.to_string(), ""),
            budget: input(window, cx, server.call_budget.to_string(), ""),
            picked: server.project_allowlist.iter().cloned().collect(),
            projects,
            original,
            model,
        }
    }

    /// 把表单读成一份配置，并算出要写进凭据库和要从凭据库里删掉的东西。哪里不对就返回写给用户看的原因，什么都不动。
    fn build(&self, cx: &App) -> Result<Draft, String> {
        let text = |state: &Entity<InputState>| state.read(cx).value().trim().to_string();
        let block = |state: &Entity<TextareaState>| state.read(cx).value().to_string();
        let mut server = self.original.clone().unwrap_or_default();
        server.name = text(&self.name);
        if self.original.is_none() {
            server.server_id = self.model.read(cx).core.config.get().mcp.fresh_id(&server.name);
        }
        server.timeout_secs =
            text(&self.timeout).parse().map_err(|_| ::djg_l10n::t!("调用超时要填整数秒。").to_string())?;
        server.call_budget = text(&self.budget)
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .ok_or_else(|| ::djg_l10n::t!("每个会话的调用次数上限要填大于 0 的整数。").to_string())?;
        // 先按项目清单的顺序，再接上清单里已经找不到的（项目被删了、清单没读到：留着不丢）
        let mut allow: Vec<String> =
            self.projects.iter().filter(|project| self.picked.contains(&project.id)).map(|p| p.id.clone()).collect();
        let mut unknown: Vec<&String> =
            self.picked.iter().filter(|id| !self.projects.iter().any(|project| &project.id == *id)).collect();
        unknown.sort();
        allow.extend(unknown.into_iter().cloned());
        server.project_allowlist = allow;

        let id = server.server_id.clone();
        let old = self.original.clone().unwrap_or_default();
        let (mut store, mut remove) = (Vec::new(), Vec::new());
        if self.stdio {
            server.transport = TRANSPORT_STDIO.to_string();
            server.command = text(&self.command);
            server.args = lines(&block(&self.args));
            server.env = pairs(&block(&self.env))?.into_iter().collect();
            server.env_passthrough = words(&text(&self.passthrough));
            let mut names = self.kept_secrets.clone();
            for (name, value) in pairs(&block(&self.secrets))? {
                if value.is_empty() {
                    return Err(::djg_l10n::t!("密钥环境变量 {name} 没有填值。"; name: name));
                }
                store.push((env_key(&id, &name), value));
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            server.secret_env = names;
            server.url.clear();
            server.credential_ref = None;
            if old.credential_ref.is_some() {
                remove.push(token_key(&id));
            }
        } else {
            server.transport = TRANSPORT_HTTP.to_string();
            server.url = text(&self.url);
            let token = text(&self.token);
            if !token.is_empty() {
                store.push((token_key(&id), token));
            } else if self.has_token && self.clear_token {
                remove.push(token_key(&id));
            }
            let keep = !store.is_empty() || (self.has_token && !self.clear_token);
            server.credential_ref = keep.then(|| token_key(&id));
            server.command.clear();
            server.args.clear();
            server.env.clear();
            server.env_passthrough.clear();
            server.secret_env.clear();
        }
        // 不再用的密钥环境变量（删了、或者换成了远端服务）：连凭据库里的值一起删
        remove.extend(
            old.secret_env.iter().filter(|name| !server.secret_env.contains(name)).map(|name| env_key(&id, name)),
        );
        server.validate()?;
        Ok(Draft { server, store, remove })
    }

    /// 保存：先写凭据，再写配置（失败了凭据只是多出几条没人用的，不会让服务缺东西），最后清掉不要的凭据。
    fn save(&self, cx: &mut Context<Self>) -> Result<Saved, String> {
        let Draft { server, store, remove } = self.build(cx)?;
        let (id, name, added) = (server.server_id.clone(), server.name.clone(), self.original.is_none());
        let (config, host) = {
            let m = self.model.read(cx);
            (m.core.config.clone(), m.core.mcp.clone())
        };
        let credentials = config.credentials();
        for (key, value) in &store {
            credentials.set(key, value).map_err(|e| ::djg_l10n::t!("保存密钥失败：{e}"; e: e))?;
        }
        config
            .update(move |config| match config.mcp.servers.iter_mut().find(|slot| slot.server_id == server.server_id) {
                Some(slot) => {
                    // 表单只管表单上有的；开关、确认、工具规则以现在配置里的为准（表单开着的时候别处可能改过）
                    let (enabled, tool_rules) = (slot.enabled, std::mem::take(&mut slot.tool_rules));
                    let confirmed_fingerprint = std::mem::take(&mut slot.confirmed_fingerprint);
                    *slot = McpServer { enabled, tool_rules, confirmed_fingerprint, ..server };
                }
                None => config.mcp.servers.push(server),
            })
            .map_err(|e| ::djg_l10n::t!("保存设置失败：{e}"; e: e))?;
        for key in &remove {
            if let Err(e) = credentials.remove(key) {
                log::warn!("删除 MCP 服务 {id} 的凭据 {key} 失败：{e}");
            }
        }
        self.model.update(cx, |model, cx| model.config_changed(cx));
        if !store.is_empty() {
            // 换了令牌或密钥的值：正在运行的服务要重新启动才用得上
            host.restart(&id);
        }
        let confirmed = config.get().mcp.server(&id).is_some_and(McpServer::confirmed);
        Ok(Saved { id, name, added, confirmed })
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.save(cx) {
            Ok(saved) => {
                let text = if saved.added {
                    ::djg_l10n::t!("已添加「{name}」。回到列表里点「确认并启用」，它才会运行。"; name: saved.name)
                } else if !saved.confirmed {
                    ::djg_l10n::t!("已保存「{name}」。要运行的内容变了，需要重新确认。"; name: saved.name)
                } else {
                    ::djg_l10n::t!("已保存「{name}」"; name: saved.name)
                };
                kit::ok(window, cx, text);
                window.close_dialog(cx);
            }
            Err(e) => kit::fail(window, cx, e),
        }
    }

    fn set_stdio(&mut self, stdio: bool, cx: &mut Context<Self>) {
        if self.stdio != stdio {
            self.stdio = stdio;
            cx.notify();
        }
    }

    fn pick(&mut self, id: &str, on: bool, cx: &mut Context<Self>) {
        if on {
            self.picked.insert(id.to_string());
        } else {
            self.picked.remove(id);
        }
        cx.notify();
    }

    fn forget_secret(&mut self, name: &str, cx: &mut Context<Self>) {
        self.kept_secrets.retain(|kept| kept != name);
        cx.notify();
    }
}

/// 弹出表单：`id` 是要改的服务，`None` 是添加新的。
pub(super) fn open(model: Entity<Model>, id: Option<String>, window: &mut Window, cx: &mut App) {
    let original = id.as_deref().and_then(|id| model.read(cx).core.config.get().mcp.server(id).cloned());
    if id.is_some() && original.is_none() {
        // 点的时候它已经被移除了
        return;
    }
    let title =
        if original.is_some() { ::djg_l10n::t!("编辑 MCP 服务") } else { ::djg_l10n::t!("添加 MCP 服务") };
    let form = cx.new(|cx| McpForm::new(model, original, window, cx));
    let first_open = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first_open.replace(false) {
            form.update(cx, |form, cx| form.name.update(cx, |input, cx| input.focus(window, cx)));
        }
        let submit = form.clone();
        dialog
            .title(title)
            .w(px(640.))
            .on_ok(move |_, window, cx| {
                submit.update(cx, |form, cx| form.submit(window, cx));
                false
            })
            .child(form.clone())
    });
}

impl Render for McpForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        // 对话框不能比窗口还高：表单区随窗口高度收放，放不下的滚动
        let form_height = (f32::from(window.viewport_size().height) - 250.).clamp(240., 760.);
        let theme = cx.theme();
        let kinds = Segmented::new(
            "mcp-transport",
            [::djg_l10n::t!("本机程序"), ::djg_l10n::t!("远端服务")],
            usize::from(!self.stdio),
        )
        .compact()
        .on_select({
            let this = this.clone();
            move |ix, _, cx| {
                let stdio = *ix == 0;
                this.update(cx, |form, cx| form.set_stdio(stdio, cx))
            }
        });

        let local = v_flex()
            .gap_3()
            .child(field(::djg_l10n::t!("要运行的程序"), Input::new(&self.command)))
            .child(field(::djg_l10n::t!("参数"), Textarea::new(&self.args)))
            .child(
                v_flex()
                    .gap_1()
                    .child(field(::djg_l10n::t!("环境变量（明文）"), Textarea::new(&self.env)))
                    .child(note(::djg_l10n::t!("不要把密钥写在这里：这里的内容会明文保存在配置文件里。"), cx)),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(field(::djg_l10n::t!("从大结果的环境里带入"), Input::new(&self.passthrough)))
                    .child(note(
                        ::djg_l10n::t!(
                            "只写变量名，用空格或逗号隔开。程序默认只拿到最基本的环境，其余要在这里点名，才会带进去。"
                        ),
                        cx,
                    )),
            )
            .child(
                v_flex()
                    .gap_1()
                    .child(field(::djg_l10n::t!("密钥环境变量"), Textarea::new(&self.secrets)))
                    .child(note(
                        ::djg_l10n::t!("值只保存在本机的凭据库里，保存之后不再显示；已经保存过的不用重填。"),
                        cx,
                    ))
                    .when(!self.kept_secrets.is_empty(), |col| {
                        col.child(
                            h_flex()
                                .gap_1p5()
                                .flex_wrap()
                                .items_center()
                                .child(note(::djg_l10n::t!("已保存的："), cx))
                                .children(self.kept_secrets.iter().enumerate().map(|(ix, name)| {
                                    let (this, name) = (this.clone(), name.clone());
                                    Button::new(("mcp-secret", ix))
                                        .ghost()
                                        .xsmall()
                                        .label(name.clone())
                                        .icon(IconName::Close)
                                        .tooltip(::djg_l10n::t!("不再保存这个密钥"))
                                        .on_click(move |_, _, cx| {
                                            this.update(cx, |form, cx| form.forget_secret(&name, cx))
                                        })
                                })),
                        )
                    }),
            );

        let remote = v_flex().gap_3().child(field(::djg_l10n::t!("服务地址"), Input::new(&self.url))).child(
            v_flex()
                .gap_1()
                .child(field(::djg_l10n::t!("认证令牌"), Input::new(&self.token)))
                .child(note(::djg_l10n::t!("令牌只保存在本机的凭据库里，会作为 Bearer 令牌发给上面的地址。"), cx))
                .when(self.has_token, |col| {
                    let this = this.clone();
                    col.child(
                        Checkbox::new("mcp-clear-token")
                            .label(::djg_l10n::t!("清除已保存的令牌"))
                            .checked(self.clear_token)
                            .on_change(move |on, _, cx| {
                                let on = *on;
                                this.update(cx, |form, cx| {
                                    form.clear_token = on;
                                    cx.notify();
                                })
                            }),
                    )
                }),
        );

        let projects = if self.projects.is_empty() {
            v_flex()
                .child(note(::djg_l10n::t!("还没有项目。先在侧边栏里打开一个文件夹，再回来选。"), cx))
                .into_any_element()
        } else {
            v_flex()
                .gap_1p5()
                .children(self.projects.iter().enumerate().map(|(ix, project)| {
                    let (this, id) = (this.clone(), project.id.clone());
                    let mut path = kit::tilde(&project.path);
                    if !project.present {
                        path = format!("{path}{}", ::djg_l10n::t!("（目录已不在）"));
                    }
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Checkbox::new(("mcp-project", ix)).checked(self.picked.contains(&project.id)).on_change(
                            move |on, _, cx| {
                                let (on, id) = (*on, id.clone());
                                this.update(cx, |form, cx| form.pick(&id, on, cx))
                            },
                        ))
                        .child(
                            v_flex()
                                .min_w_0()
                                .child(div().text_sm().truncate().child(project.name.clone()))
                                .child(note(path, cx).truncate()),
                        )
                }))
                .into_any_element()
        };

        let body = v_flex()
            .gap_4()
            .pr_2()
            .child(field(::djg_l10n::t!("名称"), Input::new(&self.name)))
            .child(field(::djg_l10n::t!("连接方式"), kinds))
            .child(if self.stdio { local } else { remote })
            .child(
                v_flex()
                    .gap_1p5()
                    .child(div().text_sm().font_medium().child(::djg_l10n::t!("开放给这些项目")))
                    .child(note(
                        ::djg_l10n::t!("只有在选中的项目里工作时，模型才看得到这个服务的工具。一个都不选，服务就不会运行。"),
                        cx,
                    ))
                    .child(
                        div()
                            .p_3()
                            .rounded(px(8.))
                            .border_1()
                            .border_color(theme.border)
                            .max_h(px(180.))
                            .id("mcp-form-projects")
                            .overflow_y_scrollbar()
                            .child(projects),
                    ),
            )
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        div().flex_1().child(field(::djg_l10n::t!("单次调用的超时（秒）"), Input::new(&self.timeout))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .child(field(::djg_l10n::t!("每个对话最多调用的次数"), Input::new(&self.budget))),
                    ),
            )
            .child(note(
                ::djg_l10n::t!(
                    "保存之后，服务还要在列表里「确认并启用」才会运行；以后改了程序、参数、环境变量或地址，也要重新确认。"
                ),
                cx,
            ));

        v_flex()
            .gap_3()
            .child(div().id("mcp-form-scroll").max_h(px(form_height)).overflow_y_scrollbar().child(body))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("mcp-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("mcp-save")
                            .primary()
                            .label(::djg_l10n::t!("保存"))
                            .on_click(move |_, window, cx| this.update(cx, |form, cx| form.submit(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use djg_plugins::mcp::{McpServer, RULE_ALLOW, RULE_DENY, TRANSPORT_HTTP, TRANSPORT_STDIO, env_key, token_key};
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::component::input::{InputState, TextareaState};
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, Window, div,
    };

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{McpForm, Saved, lines, open, pairs, words};
    use crate::routing_bar::fixture::{World, world};
    use crate::testkit::{dialog_open, draw, open as open_window, toasts};

    fn project(w: &World, name: &str) -> String {
        let dir = w._rig.dir.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        w.core.workbench.project_for(&dir).unwrap()
    }

    fn saved(w: &World, id: &str) -> Option<McpServer> {
        w.core.config.get().mcp.server(id).cloned()
    }

    /// 直接写配置：不通知界面，也就不会去启动任何服务。
    fn setup(w: &World, server: McpServer) {
        w.core.config.update(|c| c.mcp.servers.push(server)).unwrap();
    }

    /// 程序是个不存在的名字：就算被启动也只是失败，不会跑起任何东西。
    fn stdio(id: &str, projects: &[&str]) -> McpServer {
        let mut server = McpServer {
            server_id: id.into(),
            name: format!("name-{id}"),
            command: "djg-no-such-program".into(),
            enabled: true,
            project_allowlist: projects.iter().map(|project| project.to_string()).collect(),
            ..McpServer::default()
        };
        server.confirm();
        server
    }

    fn remote(id: &str, projects: &[&str]) -> McpServer {
        let mut server = McpServer {
            server_id: id.into(),
            name: format!("name-{id}"),
            transport: TRANSPORT_HTTP.into(),
            url: "https://example.com/mcp".into(),
            credential_ref: Some(token_key(id)),
            enabled: true,
            project_allowlist: projects.iter().map(|project| project.to_string()).collect(),
            ..McpServer::default()
        };
        server.confirm();
        server
    }

    fn config_text(w: &World) -> String {
        w.core.config.config_paths().iter().map(|p| std::fs::read_to_string(p).unwrap_or_default()).collect()
    }

    /// 开一个窗口放表单（不弹对话框）：`id` 是要改的服务，`None` 是添加。
    fn form_in(cx: &mut TestAppContext, w: &World, id: Option<&str>) -> (AnyWindowHandle, Entity<McpForm>) {
        let (model, original) = (w.model.clone(), id.and_then(|id| saved(w, id)));
        open_window(cx, move |window, cx| cx.new(|cx| McpForm::new(model, original, window, cx)))
    }

    type Line = fn(&McpForm) -> &Entity<InputState>;
    type Block = fn(&McpForm) -> &Entity<TextareaState>;

    fn type_line(cx: &mut TestAppContext, window: AnyWindowHandle, form: &Entity<McpForm>, field: Line, text: &str) {
        let input = form.read_with(cx, |form, _| field(form).clone());
        cx.update_window(window, |_, window, cx| {
            input.update(cx, |input, cx| input.set_value(text.to_string(), window, cx))
        })
        .unwrap();
    }

    fn type_block(cx: &mut TestAppContext, window: AnyWindowHandle, form: &Entity<McpForm>, field: Block, text: &str) {
        let input = form.read_with(cx, |form, _| field(form).clone());
        cx.update_window(window, |_, window, cx| {
            input.update(cx, |input, cx| input.set_value(text.to_string(), window, cx))
        })
        .unwrap();
    }

    fn save(cx: &mut TestAppContext, form: &Entity<McpForm>) -> Result<Saved, String> {
        form.update(cx, |form, cx| form.save(cx))
    }

    #[test]
    fn 表单里的文字这样拆开() {
        assert_eq!(lines(" a \r\n\n b\n  \n"), ["a", "b"]);
        assert_eq!(words("A, B  C，D、A;E"), ["A", "B", "C", "D", "E"]);
        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
        assert_eq!(pairs("A=1\n B = x=y \n\n").unwrap(), [pair("A", "1"), pair("B", "x=y")]);
        assert_eq!(pairs("EMPTY=").unwrap(), [pair("EMPTY", "")]);
        assert!(pairs("NOEQUALS").is_err());
        assert!(pairs("A=1\nA=2").is_err(), "the same name twice is a mistake");
    }

    #[gpui_kit::test]
    fn 添加本机程序_密钥只进凭据库_新服务不自动确认也不启用(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        let (window, form) = form_in(cx, &w, None);
        type_line(cx, window, &form, |f| &f.name, "Notes App");
        type_line(cx, window, &form, |f| &f.command, "npx");
        type_block(cx, window, &form, |f| &f.args, "-y\n@scope/server\n/tmp/a b\n");
        type_block(cx, window, &form, |f| &f.env, "LOG_LEVEL=debug");
        type_line(cx, window, &form, |f| &f.passthrough, "HTTPS_PROXY, NO_PROXY");
        type_block(cx, window, &form, |f| &f.secrets, "API_TOKEN=s3cret=value");
        form.update(cx, |form, cx| form.pick(&app, true, cx));

        let outcome = save(cx, &form);
        assert_eq!(
            outcome,
            Ok(Saved { id: "notes-app".into(), name: "Notes App".into(), added: true, confirmed: false })
        );
        let server = saved(&w, "notes-app").unwrap();
        assert_eq!(server.transport, TRANSPORT_STDIO);
        assert_eq!(server.command, "npx");
        assert_eq!(server.args, ["-y", "@scope/server", "/tmp/a b"]);
        assert_eq!(server.env.get("LOG_LEVEL").map(String::as_str), Some("debug"));
        assert_eq!(server.env_passthrough, ["HTTPS_PROXY", "NO_PROXY"]);
        assert_eq!(server.secret_env, ["API_TOKEN"]);
        assert_eq!(server.project_allowlist, [app]);
        assert!(!server.enabled && !server.confirmed(), "the user still has to look at it and say yes");
        assert_eq!(
            w.core.config.credentials().get(&env_key("notes-app", "API_TOKEN")).as_deref(),
            Some("s3cret=value")
        );
        assert!(!config_text(&w).contains("s3cret"), "the secret never reaches the config file");

        // 重名的再加一个：编号往后排
        let (window, form) = form_in(cx, &w, None);
        type_line(cx, window, &form, |f| &f.name, "Notes App");
        type_line(cx, window, &form, |f| &f.command, "npx");
        assert_eq!(save(cx, &form).unwrap().id, "notes-app-2");
    }

    #[gpui_kit::test]
    fn 添加远端服务_令牌只进凭据库(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        let (window, form) = form_in(cx, &w, None);
        type_line(cx, window, &form, |f| &f.name, "Docs");
        form.update(cx, |form, cx| form.set_stdio(false, cx));
        type_line(cx, window, &form, |f| &f.url, "https://example.com/mcp");
        type_line(cx, window, &form, |f| &f.token, "tok-abc-123");
        form.update(cx, |form, cx| form.pick(&app, true, cx));
        assert_eq!(save(cx, &form).map(|saved| saved.id), Ok("docs".to_string()));

        let server = saved(&w, "docs").unwrap();
        assert_eq!(server.transport, TRANSPORT_HTTP);
        assert_eq!(server.url, "https://example.com/mcp");
        assert_eq!(server.credential_ref, Some(token_key("docs")));
        assert!(server.command.is_empty() && server.args.is_empty() && server.secret_env.is_empty());
        assert_eq!(w.core.config.credentials().get(&token_key("docs")).as_deref(), Some("tok-abc-123"));
        assert!(!config_text(&w).contains("tok-abc-123"), "the token never reaches the config file");
    }

    #[gpui_kit::test]
    fn 填得不对_说明原因_什么都不写(cx: &mut TestAppContext) {
        let w = world(cx);
        let credentials = w.core.config.credentials();
        let (window, form) = form_in(cx, &w, None);
        type_line(cx, window, &form, |f| &f.name, "Notes");
        type_line(cx, window, &form, |f| &f.command, "npx");
        let attempt = |cx: &mut TestAppContext, what: &str| {
            let outcome = form.update(cx, |form, cx| form.save(cx));
            assert!(outcome.is_err(), "{what}: {outcome:?}");
            assert!(w.core.config.get().mcp.servers.is_empty(), "{what}: nothing is saved");
            assert_eq!(credentials.get(&env_key("notes", "API_TOKEN")), None, "{what}: no stray secret");
        };

        type_line(cx, window, &form, |f| &f.name, "  ");
        attempt(cx, "no name");
        type_line(cx, window, &form, |f| &f.name, "Notes");

        type_line(cx, window, &form, |f| &f.command, " ");
        attempt(cx, "no program");
        type_line(cx, window, &form, |f| &f.command, "npx");

        for (text, what) in [("NOEQUALS", "no ="), ("A=1\nA=2", "the same name twice"), ("1BAD=x", "a bad name")] {
            type_block(cx, window, &form, |f| &f.env, text);
            attempt(cx, what);
        }
        type_block(cx, window, &form, |f| &f.env, "");

        type_block(cx, window, &form, |f| &f.secrets, "API_TOKEN=");
        attempt(cx, "a secret without a value");
        type_block(cx, window, &form, |f| &f.secrets, "API_TOKEN");
        attempt(cx, "a secret without =");
        type_block(cx, window, &form, |f| &f.env, "API_TOKEN=plain");
        type_block(cx, window, &form, |f| &f.secrets, "API_TOKEN=secret");
        attempt(cx, "one name both plain and secret");
        type_block(cx, window, &form, |f| &f.env, "");
        type_block(cx, window, &form, |f| &f.secrets, "");

        for (text, what) in [("abc", "not a number"), ("1", "too short"), ("99999", "too long"), ("", "empty")] {
            type_line(cx, window, &form, |f| &f.timeout, text);
            attempt(cx, what);
        }
        type_line(cx, window, &form, |f| &f.timeout, "60");
        for (text, what) in [("0", "no calls at all"), ("-1", "negative"), ("x", "not a number")] {
            type_line(cx, window, &form, |f| &f.budget, text);
            attempt(cx, what);
        }
        type_line(cx, window, &form, |f| &f.budget, "10");

        form.update(cx, |form, cx| form.set_stdio(false, cx));
        for (text, what) in [
            ("http://example.com/mcp", "plain http to a remote host"),
            ("not a url", "not a url"),
            ("https://user:pw@example.com/mcp", "credentials in the address"),
            ("", "no address"),
        ] {
            type_line(cx, window, &form, |f| &f.url, text);
            attempt(cx, what);
        }

        // 都改对了才存得进去
        type_line(cx, window, &form, |f| &f.url, "http://localhost:8080/mcp");
        assert!(save(cx, &form).is_ok());
        assert_eq!(w.core.config.get().mcp.servers.len(), 1);
    }

    #[gpui_kit::test]
    fn 改名字和超时不用重新确认_改了会运行什么就要_开关和规则以现在配置里的为准(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        let app = project(&w, "app");
        let mut server = stdio("notes", &[&app]);
        server.name = "Notes".into();
        server.secret_env = vec!["API_TOKEN".into()];
        server.set_rule("read", RULE_ALLOW, "d1");
        server.confirm();
        setup(&w, server);
        w.core.config.credentials().set(&env_key("notes", "API_TOKEN"), "old").unwrap();
        let (window, form) = form_in(cx, &w, Some("notes"));

        // 表单开着的时候，别处关掉了开关、又加了一条规则
        w.core
            .config
            .update(|c| {
                let server = &mut c.mcp.servers[0];
                server.enabled = false;
                server.set_rule("write", RULE_DENY, "");
            })
            .unwrap();
        type_line(cx, window, &form, |f| &f.name, "Renamed");
        type_line(cx, window, &form, |f| &f.timeout, "30");
        type_line(cx, window, &form, |f| &f.budget, "5");
        assert_eq!(
            save(cx, &form),
            Ok(Saved { id: "notes".into(), name: "Renamed".into(), added: false, confirmed: true })
        );
        let server = saved(&w, "notes").unwrap();
        assert_eq!((server.name.as_str(), server.timeout_secs, server.call_budget), ("Renamed", 30, 5));
        assert!(server.confirmed(), "only the name and the limits changed");
        assert!(!server.enabled, "the switch is what it is now, not what it was when the form opened");
        assert!(server.rule_for("read").is_some() && server.rule_for("write").is_some(), "no rule is lost");
        assert_eq!(
            w.core.config.credentials().get(&env_key("notes", "API_TOKEN")).as_deref(),
            Some("old"),
            "a blank secret box leaves the saved secret alone"
        );

        // 参数一改，就是另一个程序了：原来的确认作废
        type_block(cx, window, &form, |f| &f.args, "--new");
        assert_eq!(save(cx, &form).map(|saved| saved.confirmed), Ok(false));
        let server = saved(&w, "notes").unwrap();
        assert_eq!(server.args, ["--new"]);
        assert!(!server.confirmed() && server.rule_for("read").is_some());
    }

    #[gpui_kit::test]
    fn 表单开着的时候别处确认了_保存不会把这次确认丢掉(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        let mut server = stdio("notes", &[&app]);
        server.confirmed_fingerprint.clear();
        setup(&w, server);
        let (window, form) = form_in(cx, &w, Some("notes"));

        // 表单开着的时候，在列表里确认了这个服务
        w.core.config.update(|c| c.mcp.servers[0].confirm()).unwrap();
        type_line(cx, window, &form, |f| &f.name, "Renamed");
        assert_eq!(save(cx, &form).map(|saved| saved.confirmed), Ok(true));
        assert!(saved(&w, "notes").unwrap().confirmed(), "the confirmation made meanwhile is kept");
    }

    #[gpui_kit::test]
    fn 编辑密钥环境变量_留着的不动_删掉的连值一起删_换成远端就全清掉(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        let app = project(&w, "app");
        let mut server = stdio("notes", &[&app]);
        server.secret_env = vec!["A".into(), "B".into()];
        server.confirm();
        setup(&w, server);
        let credentials = w.core.config.credentials();
        for (name, value) in [("A", "a1"), ("B", "b1")] {
            credentials.set(&env_key("notes", name), value).unwrap();
        }
        credentials.set(&env_key("other", "A"), "someone else's").unwrap();

        let (window, form) = form_in(cx, &w, Some("notes"));
        form.update(cx, |form, cx| form.forget_secret("B", cx));
        type_block(cx, window, &form, |f| &f.secrets, "C=c1\nA=a2");
        assert!(save(cx, &form).is_ok());
        assert_eq!(saved(&w, "notes").unwrap().secret_env, ["A", "C"]);
        assert_eq!(credentials.get(&env_key("notes", "A")).as_deref(), Some("a2"), "typed again: replaced");
        assert_eq!(credentials.get(&env_key("notes", "B")), None, "forgotten: its value is deleted too");
        assert_eq!(credentials.get(&env_key("notes", "C")).as_deref(), Some("c1"));
        assert_eq!(credentials.get(&env_key("other", "A")).as_deref(), Some("someone else's"));

        // 换成远端服务：本机程序的东西全清掉，包括密钥
        let (window, form) = form_in(cx, &w, Some("notes"));
        form.update(cx, |form, cx| form.set_stdio(false, cx));
        type_line(cx, window, &form, |f| &f.url, "https://example.com/mcp");
        assert!(save(cx, &form).is_ok());
        let server = saved(&w, "notes").unwrap();
        assert_eq!((server.transport.as_str(), server.command.as_str()), (TRANSPORT_HTTP, ""));
        assert!(server.secret_env.is_empty() && server.env.is_empty() && server.args.is_empty());
        assert!(!server.confirmed(), "it is a different thing now");
        assert_eq!(credentials.get(&env_key("notes", "A")), None);
        assert_eq!(credentials.get(&env_key("notes", "C")), None);
        assert_eq!(credentials.get(&env_key("other", "A")).as_deref(), Some("someone else's"));
    }

    #[gpui_kit::test]
    fn 编辑令牌_留空不变_填了替换_勾了清除_换成本机程序就删掉(cx: &mut TestAppContext) {
        let w = world(cx);
        let app = project(&w, "app");
        setup(&w, remote("docs", &[&app]));
        let credentials = w.core.config.credentials();
        credentials.set(&token_key("docs"), "old-token").unwrap();
        credentials.set("deepseek", "model-key").unwrap();
        let token = || credentials.get(&token_key("docs"));

        // 什么都不填：令牌和引用原样，不用重新确认
        let (_, form) = form_in(cx, &w, Some("docs"));
        assert!(form.read_with(cx, |form, _| form.has_token));
        assert_eq!(save(cx, &form).map(|saved| saved.confirmed), Ok(true));
        assert_eq!(token().as_deref(), Some("old-token"));
        assert_eq!(saved(&w, "docs").unwrap().credential_ref, Some(token_key("docs")));

        // 填了新的：换掉；键没变，还是确认过的那一版
        let (window, form) = form_in(cx, &w, Some("docs"));
        type_line(cx, window, &form, |f| &f.token, "new-token");
        assert_eq!(save(cx, &form).map(|saved| saved.confirmed), Ok(true));
        assert_eq!(token().as_deref(), Some("new-token"));

        // 填了新的又勾了清除：以新的为准
        let (window, form) = form_in(cx, &w, Some("docs"));
        form.update(cx, |form, _| form.clear_token = true);
        type_line(cx, window, &form, |f| &f.token, "newer-token");
        assert!(save(cx, &form).is_ok());
        assert_eq!(token().as_deref(), Some("newer-token"));
        assert_eq!(saved(&w, "docs").unwrap().credential_ref, Some(token_key("docs")));

        // 只勾了清除：令牌没了，引用也没了，要重新确认
        let (_, form) = form_in(cx, &w, Some("docs"));
        form.update(cx, |form, _| form.clear_token = true);
        assert_eq!(save(cx, &form).map(|saved| saved.confirmed), Ok(false));
        assert_eq!(token(), None);
        assert_eq!(saved(&w, "docs").unwrap().credential_ref, None);

        // 换成本机程序：没有令牌可言，凭据库里别的东西不动
        credentials.set(&token_key("docs"), "leftover").unwrap();
        w.core.config.update(|c| c.mcp.servers[0].credential_ref = Some(token_key("docs"))).unwrap();
        let (window, form) = form_in(cx, &w, Some("docs"));
        form.update(cx, |form, cx| form.set_stdio(true, cx));
        type_line(cx, window, &form, |f| &f.command, "npx");
        assert!(save(cx, &form).is_ok());
        assert_eq!(token(), None, "a program has no token to keep");
        assert_eq!(credentials.get("deepseek").as_deref(), Some("model-key"));
        assert_eq!(saved(&w, "docs").unwrap().credential_ref, None);
    }

    #[gpui_kit::test]
    fn 项目没选或者清单里已经没有的_选中的原样保留(cx: &mut TestAppContext) {
        let w = world(cx);
        let (app, docs) = (project(&w, "app"), project(&w, "docs"));
        let mut server = stdio("notes", &[&docs, "a-project-that-is-gone"]);
        server.confirm();
        setup(&w, server);
        let (_, form) = form_in(cx, &w, Some("notes"));
        form.update(cx, |form, cx| form.pick(&app, true, cx));
        form.update(cx, |form, cx| form.pick(&docs, false, cx));
        assert!(save(cx, &form).is_ok());
        let kept = saved(&w, "notes").unwrap().project_allowlist;
        assert_eq!(kept.len(), 2);
        assert!(kept.contains(&app) && !kept.contains(&docs), "{kept:?}");
        assert!(kept.iter().any(|id| id == "a-project-that-is-gone"), "an id we cannot see is not silently dropped");
    }

    #[gpui_kit::test]
    fn 点保存_提示一声_配置里有了(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, form) = form_in(cx, &w, None);
        type_line(cx, window, &form, |f| &f.name, "Notes");
        // 缺程序：提示错误，不写
        cx.update_window(window, |_, window, cx| form.update(cx, |form, cx| form.submit(window, cx))).unwrap();
        assert_eq!(toasts(cx, window), 1);
        assert!(w.core.config.get().mcp.servers.is_empty());
        type_line(cx, window, &form, |f| &f.command, "npx");
        cx.update_window(window, |_, window, cx| form.update(cx, |form, cx| form.submit(window, cx))).unwrap();
        assert!(toasts(cx, window) >= 2);
        assert_eq!(w.core.config.get().mcp.servers.len(), 1);
    }

    #[gpui_kit::test]
    fn 对话框添加和编辑都弹得出来_画得出来_找不到的服务不弹(cx: &mut TestAppContext) {
        struct Blank;
        impl Render for Blank {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }
        let w = world(cx);
        let gone = project(&w, "gone");
        let app = project(&w, "app");
        std::fs::remove_dir_all(w._rig.dir.join("gone")).unwrap();
        let mut local = stdio("notes", &[&app, &gone]);
        local.secret_env = vec!["API_TOKEN".into()];
        local.args = vec!["--root".into(), "/tmp/a b".into()];
        local.env.insert("LOG_LEVEL".into(), "debug".into());
        setup(&w, local);
        setup(&w, remote("docs", &[&app]));
        w.core.config.credentials().set(&token_key("docs"), "tok").unwrap();

        let (window, _) = open_window(cx, |_, cx| cx.new(|_| Blank));
        let model = w.model.clone();
        cx.update_window(window, |_, window, cx| open(model.clone(), Some("ghost".into()), window, cx)).unwrap();
        assert!(!dialog_open(cx, window), "the service was removed after the page was drawn");

        for id in [None, Some("notes"), Some("docs")] {
            let (model, id) = (model.clone(), id.map(str::to_string));
            cx.update_window(window, |_, window, cx| open(model, id, window, cx)).unwrap();
            cx.run_until_parked();
            draw(cx, window);
            assert!(dialog_open(cx, window));
            cx.update_window(window, |_, window, cx| window.close_all_dialogs(cx)).unwrap();
            draw(cx, window);
        }
    }
}
