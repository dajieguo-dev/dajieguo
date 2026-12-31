//! 其他内置工具：todo_write、ask_user_question、web_fetch、skill。

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use djg_core::interaction::{QuestionItem, QuestionRequest};
use djg_core::tool::limit_text;
use djg_core::{TodoItem, TodoStatus, Tool, ToolContext, ToolDisplay, ToolIntent, ToolKind, ToolOutput, new_id};
use futures::StreamExt;
use regex::{Captures, Regex};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{opt_str, opt_u64, req_str};
use crate::config::ConfigStore;
use crate::skills::rank_skills;

// ---------------------------------------------------------------- todo_write

pub struct TodoWriteTool;

#[derive(Deserialize)]
struct RawTodo {
    content: String,
    status: TodoStatus,
    #[serde(default)]
    active_form: Option<String>,
}

#[async_trait]
impl Tool for TodoWriteTool {
    fn name(&self) -> &str {
        "todo_write"
    }

    fn description(&self) -> String {
        "Create and update a structured task list for the current session. Use it for tasks with three or more \
distinct steps or when the user gives several tasks; skip it for trivial one-step requests. Each call replaces the \
whole list. Keep exactly one task `in_progress` at a time, mark a task `completed` as soon as it is finished \
(do not batch), and only mark it completed when the work is really done. `content` is the imperative form \
(\"Run the tests\"); `active_form` is the present-continuous form shown while it runs (\"Running the tests\")."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "todos": {
                    "type": "array",
                    "description": "The complete, updated task list.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "content": { "type": "string", "description": "What needs to be done (imperative form)." },
                            "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] },
                            "active_form": { "type": "string", "description": "Present-continuous form shown while in progress." }
                        },
                        "required": ["content", "status"]
                    }
                }
            },
            "required": ["todos"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Think
    }

    fn intent(&self, _args: &Value, _cx: &ToolContext) -> ToolIntent {
        ToolIntent::new(::djg_l10n::t!("更新待办清单"))
    }

    async fn execute(&self, args: Value, _cx: ToolContext) -> ToolOutput {
        let raw: Vec<RawTodo> = match args.get("todos").cloned().map(serde_json::from_value) {
            Some(Ok(v)) => v,
            Some(Err(e)) => return ToolOutput::err(::djg_l10n::t!("`todos` 格式不正确：{e}"; e: e)),
            None => return ToolOutput::err(::djg_l10n::t!("缺少必填参数 `todos`（数组）")),
        };
        let items: Vec<TodoItem> = raw
            .into_iter()
            .filter(|t| !t.content.trim().is_empty())
            .map(|t| TodoItem {
                content: t.content.trim().to_string(),
                status: t.status,
                active_form: t.active_form.filter(|s| !s.trim().is_empty()),
            })
            .collect();
        let in_progress = items.iter().filter(|t| t.status == TodoStatus::InProgress).count();
        let done = items.iter().filter(|t| t.status == TodoStatus::Completed).count();
        let mut text =
            format!("Todo list updated ({done}/{} completed). Keep using it to track progress.", items.len());
        if in_progress > 1 {
            text.push_str(" Note: more than one task is in_progress; keep exactly one in progress at a time.");
        }
        ToolOutput::ok(text).display(ToolDisplay::Todos { items })
    }
}

// ---------------------------------------------------------------- ask_user_question

pub struct AskUserQuestionTool;

#[async_trait]
impl Tool for AskUserQuestionTool {
    fn name(&self) -> &str {
        "ask_user_question"
    }

    fn description(&self) -> String {
        "Ask the user one to four multiple-choice questions when you need a decision you cannot resolve yourself \
(ambiguous requirements, a choice between approaches, a preference). Give 2-4 concrete options per question; the user \
can always type a custom answer. Do not use it for things you can find out from the code or for trivial confirmations. \
Put the option you recommend first and append \"(Recommended)\" to its label."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "questions": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "properties": {
                            "question": { "type": "string", "description": "The complete question, ending with a question mark." },
                            "header": { "type": "string", "description": "A very short label (max 12 characters) shown as a chip." },
                            "multi_select": { "type": "boolean", "description": "Allow selecting several options." },
                            "options": {
                                "type": "array",
                                "minItems": 2,
                                "maxItems": 4,
                                "items": {
                                    "type": "object",
                                    "properties": {
                                        "label": { "type": "string", "description": "Short choice text (1-5 words)." },
                                        "description": { "type": "string", "description": "What choosing it means." }
                                    },
                                    "required": ["label"]
                                }
                            }
                        },
                        "required": ["question", "options"]
                    }
                }
            },
            "required": ["questions"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Think
    }

    fn intent(&self, _args: &Value, _cx: &ToolContext) -> ToolIntent {
        ToolIntent::new(::djg_l10n::t!("向你提问"))
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let items: Vec<QuestionItem> = match args.get("questions").cloned().map(serde_json::from_value) {
            Some(Ok(v)) => v,
            Some(Err(e)) => return ToolOutput::err(::djg_l10n::t!("`questions` 格式不正确：{e}"; e: e)),
            None => return ToolOutput::err(::djg_l10n::t!("缺少必填参数 `questions`（数组）")),
        };
        if items.is_empty() {
            return ToolOutput::err(::djg_l10n::t!("至少需要一个问题"));
        }
        let req = QuestionRequest {
            id: new_id(),
            session_id: cx.session.id.clone(),
            root_session_id: cx.session.meta().root_id(),
            call_id: cx.call_id.clone(),
            items: items.clone(),
            preview: None,
        };
        let Some(answers) = cx.harness.interactions().ask_if_for_run(req, &cx.cancel, || true, cx.root_run_id).await
        else {
            if cx.cancel.is_cancelled() {
                return ToolOutput::err(::djg_l10n::t!("[已中断] 用户中断了任务，没有回答。"));
            }
            return ToolOutput::err(::djg_l10n::t!(
                "用户没有回答这些问题。请基于合理假设继续，或换一种方式说明你需要什么。"
            ));
        };
        let mut text = String::from("User answers:\n");
        let mut md = String::new();
        for (i, item) in items.iter().enumerate() {
            let a = answers.get(i).map(|v| v.join(::djg_l10n::t!("、"))).unwrap_or_default();
            let a = if a.is_empty() { ::djg_l10n::t!("（未选择）").to_string() } else { a };
            text.push_str(&format!("{}. {}\n   -> {}\n", i + 1, item.question, a));
            md.push_str(&format!("**{}**  \n{}\n\n", item.question, a));
        }
        ToolOutput::ok(text).display(ToolDisplay::Markdown { text: md })
    }
}

// ---------------------------------------------------------------- web_fetch

type CachedClientKey = (Option<String>, bool, Vec<String>);

/// DNS 解析校验：阻止公网域名通过 DNS Rebinding / 泛解析指向本机或内网地址。
pub(crate) struct SafeDnsResolver {
    pub(crate) allow_private: bool,
}

impl reqwest::dns::Resolve for SafeDnsResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        let allow_private = self.allow_private;
        Box::pin(async move {
            let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    ::djg_l10n::t!("无法解析域名：{host}"; host: host),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            if !allow_private && addrs.iter().any(|a| crate::permission::private_ip(a.ip())) {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    ::djg_l10n::t!("域名解析到本机或内网地址，已拒绝访问"),
                )) as Box<dyn std::error::Error + Send + Sync>);
            }
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub struct WebFetchTool {
    config: Arc<ConfigStore>,
    clients: parking_lot::Mutex<std::collections::HashMap<CachedClientKey, reqwest::Client>>,
}

impl WebFetchTool {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self { config, clients: parking_lot::Mutex::new(std::collections::HashMap::new()) }
    }

    fn client_for(
        &self,
        proxy: Option<String>,
        start_private: bool,
        deny_fetch: Vec<String>,
    ) -> Result<reqwest::Client, String> {
        let key = (proxy.clone(), start_private, deny_fetch.clone());
        if let Some(client) = self.clients.lock().get(&key).cloned() {
            return Ok(client);
        }
        // 审批与权限只看过最初的网址：公网地址不能把请求转到本机或内网去，也不能转到被 deny 规则拒绝的域名
        let redirect = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 8 {
                return attempt.error(::djg_l10n::t!("重定向次数过多"));
            }
            if let Some(h) = attempt.url().host_str() {
                let host = h.to_lowercase();
                if crate::permission::private_host(&host) && !start_private {
                    return attempt.error(::djg_l10n::t!("被重定向到本机或内网地址，已拒绝访问"));
                }
                let bare = host.trim_end_matches('.');
                if crate::permission::fetch_rule_matches(&deny_fetch, bare) {
                    return attempt.error(::djg_l10n::t!("被重定向到禁止访问的域名 {host}，已拒绝访问"; host: bare));
                }
            }
            attempt.follow()
        });
        crate::llm_http::ensure_tls_provider();
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent(concat!(
                "Mozilla/5.0 (compatible; Dajieguo/",
                env!("CARGO_PKG_VERSION"),
                "; +https://dajieguo.dev)"
            ))
            .redirect(redirect);
        // 走代理时由代理侧解析目标域名，避免本地 DNS 误判；直连时强制校验解析出的 IP。
        if proxy.is_none() {
            builder = builder.dns_resolver(Arc::new(SafeDnsResolver { allow_private: start_private }));
        }
        if let Some(p) = proxy.as_deref() {
            let p = reqwest::Proxy::all(p).map_err(|e| ::djg_l10n::t!("代理配置无效：{e}"; e: e))?;
            builder = builder.proxy(p);
        }
        let client = builder.build().map_err(|e| ::djg_l10n::t!("创建 HTTP 客户端失败：{e}"; e: e))?;
        {
            let mut clients = self.clients.lock();
            // 组合只有（代理 × 是否内网）几种，兜底限制一下数量，避免代理配置反复变化时无限增长
            if clients.len() >= 8 {
                clients.clear();
            }
            clients.insert(key, client.clone());
        }
        Ok(client)
    }
}

const MAX_BODY_BYTES: usize = 5 * 1024 * 1024;
const MAX_TEXT_CHARS: usize = 300_000;

fn decode_entities(s: &str) -> String {
    static NUM: OnceLock<Regex> = OnceLock::new();
    let num = NUM.get_or_init(|| Regex::new(r"&#(x[0-9a-fA-F]+|[0-9]+);").unwrap());
    let s = num.replace_all(s, |c: &Captures| {
        let raw = &c[1];
        let code = if let Some(hex) = raw.strip_prefix('x') {
            u32::from_str_radix(hex, 16).ok()
        } else {
            raw.parse::<u32>().ok()
        };
        code.and_then(char::from_u32).map(|ch| ch.to_string()).unwrap_or_default()
    });
    s.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "…")
        .replace("&amp;", "&")
}

fn html_to_text(html: &str) -> String {
    struct Rules {
        drop: Vec<Regex>,
        title: Regex,
        heading: Regex,
        link: Regex,
        br: Regex,
        block_end: Regex,
        li: Regex,
        tag: Regex,
        blank: Regex,
    }
    static RULES: OnceLock<Rules> = OnceLock::new();
    let r = RULES.get_or_init(|| {
        let mut drop = vec![Regex::new(r"(?is)<!--.*?-->").unwrap()];
        for t in ["script", "style", "noscript", "svg", "template", "iframe", "head"] {
            drop.push(Regex::new(&format!(r"(?is)<{t}\b.*?</{t}\s*>")).unwrap());
        }
        Rules {
            drop,
            title: Regex::new(r"(?is)<title[^>]*>(.*?)</title\s*>").unwrap(),
            heading: Regex::new(r"(?is)<h([1-6])\b[^>]*>(.*?)</h[1-6]\s*>").unwrap(),
            link: Regex::new(r#"(?is)<a\b[^>]*?href\s*=\s*["']([^"']+)["'][^>]*>(.*?)</a\s*>"#).unwrap(),
            br: Regex::new(r"(?i)<br\s*/?>").unwrap(),
            block_end: Regex::new(
                r"(?i)</(p|div|section|article|header|footer|tr|table|ul|ol|pre|blockquote|dd|dt|figure)\s*>",
            )
            .unwrap(),
            li: Regex::new(r"(?i)<li\b[^>]*>").unwrap(),
            tag: Regex::new(r"(?s)<[^>]+>").unwrap(),
            blank: Regex::new(r"\n{3,}").unwrap(),
        }
    });

    let title = r.title.captures(html).map(|c| decode_entities(r.tag.replace_all(&c[1], "").trim()));
    let mut s = html.to_string();
    for d in &r.drop {
        s = d.replace_all(&s, "").into_owned();
    }
    s = r
        .heading
        .replace_all(&s, |c: &Captures| {
            let level: usize = c[1].parse().unwrap_or(1);
            format!("\n\n{} {}\n\n", "#".repeat(level), c[2].trim())
        })
        .into_owned();
    s = r
        .link
        .replace_all(&s, |c: &Captures| {
            let text = r.tag.replace_all(&c[2], "");
            let text = text.trim();
            if text.is_empty() { String::new() } else { format!("[{text}]({})", &c[1]) }
        })
        .into_owned();
    s = r.br.replace_all(&s, "\n").into_owned();
    s = r.block_end.replace_all(&s, "\n").into_owned();
    s = r.li.replace_all(&s, "\n- ").into_owned();
    s = r.tag.replace_all(&s, "").into_owned();
    s = decode_entities(&s);
    let lines: Vec<String> = s.lines().map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
    let mut text = r.blank.replace_all(&lines.join("\n"), "\n\n").trim().to_string();
    if let Some(t) = title.filter(|t| !t.is_empty()) {
        text = format!("Title: {t}\n\n{text}");
    }
    text
}

#[async_trait]
impl Tool for WebFetchTool {
    fn name(&self) -> &str {
        "web_fetch"
    }

    fn description(&self) -> String {
        "Fetch a web page or API endpoint over HTTP(S) and return its content as text (HTML is converted to \
readable text with links kept as markdown). Use it to read documentation or other public pages. It cannot execute \
JavaScript, log in, or fetch local network addresses unless the user approves."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "The http:// or https:// URL to fetch." }
            },
            "required": ["url"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Fetch
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        let url = opt_str(args, "url").unwrap_or("");
        ToolIntent::new(::djg_l10n::t!("获取 {url}"; url: url)).detail(url)
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let url = match req_str(&args, "url") {
            Ok(u) => u.trim().to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return ToolOutput::err(::djg_l10n::t!("url 必须以 http:// 或 https:// 开头"));
        }
        let start_private = crate::permission::host_of(&url).is_some_and(|h| crate::permission::private_host(&h));
        let cfg = self.config.get();
        let proxy = cfg.network.proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
        let deny_fetch: Vec<String> =
            cfg.permissions.deny.iter().filter(|r| r.starts_with("fetch:")).cloned().collect();
        let client = match self.client_for(proxy, start_private, deny_fetch) {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(e),
        };

        let fetch = async {
            let req = client
                .get(&url)
                .header("Accept", "text/html,application/xhtml+xml,application/json,text/plain,*/*;q=0.8")
                .build()
                .map_err(|e| ::djg_l10n::t!("请求失败：{e}"; e: e.without_url()))?;
            let mut pending = crate::netlog::begin_reqwest(crate::netlog::NetworkSource::WebFetch, "web_fetch", &req);
            let resp = match client.execute(req).await {
                Ok(resp) => resp,
                Err(e) => {
                    let msg = ::djg_l10n::t!("请求失败：{e}"; e: e.without_url());
                    if let Some(p) = pending.take() {
                        p.finish_error(msg.clone());
                    }
                    return Err(msg);
                }
            };
            let status = resp.status();
            if let Some(p) = pending.as_mut() {
                p.set_response_meta(status.as_u16(), resp.headers());
            }
            let final_url = resp.url().to_string();
            let ctype = resp
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_lowercase();
            let mut body: Vec<u8> = Vec::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(e) => {
                        let msg = ::djg_l10n::t!("读取响应失败：{e}"; e: e.without_url());
                        if let Some(p) = pending.take() {
                            p.finish_error_with_body(msg.clone(), &body);
                        }
                        return Err(msg);
                    }
                };
                // 先判断再追加，单个大块不会把内存撑过上限太多
                let room = (MAX_BODY_BYTES + 1).saturating_sub(body.len());
                if chunk.len() >= room {
                    body.extend_from_slice(&chunk[..room]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            if let Some(p) = pending.take() {
                p.finish_with_body(&body);
            }
            Ok::<_, String>((status, final_url, ctype, body))
        };
        let result = tokio::select! {
            r = fetch => r,
            _ = cx.cancel.cancelled() => return ToolOutput::err(::djg_l10n::t!("[已中断] 请求被取消")),
        };
        let (status, final_url, ctype, body) = match result {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(e),
        };
        let textual = ctype.is_empty()
            || ["text/", "json", "xml", "javascript", "yaml", "markdown", "x-www-form"]
                .iter()
                .any(|k| ctype.contains(k));
        if !textual {
            return ToolOutput::err(::djg_l10n::t!("HTTP {}：内容类型 `{ctype}` 不是文本（{} 字节），无法读取。",
                status.as_u16(),
                body.len()
            ; ctype: ctype));
        }
        let raw = String::from_utf8_lossy(&body).into_owned();
        let mut text = if ctype.contains("html") || (ctype.is_empty() && raw.trim_start().starts_with('<')) {
            match tokio::task::spawn_blocking(move || html_to_text(&raw)).await {
                Ok(t) => t,
                Err(e) => return ToolOutput::err(::djg_l10n::t!("解析网页内容失败：{e}"; e: e)),
            }
        } else {
            raw
        };
        let (clipped, cut) = limit_text(&text, MAX_TEXT_CHARS);
        if cut {
            text = clipped;
        }
        let mut out = format!("URL: {final_url}\nHTTP {}\n\n{text}", status.as_u16());
        if body.len() > MAX_BODY_BYTES {
            out.push_str(::djg_l10n::t!("\n\n[响应体过大，只读取了前 5 MB]"));
        }
        if status.is_success() { ToolOutput::ok(out) } else { ToolOutput::err(out) }
    }
}

// ---------------------------------------------------------------- skill

pub struct SkillTool;

#[async_trait]
impl Tool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }

    fn description(&self) -> String {
        "Load the full instructions of a skill by name. Available skills (name and when to use them) are listed in the \
system prompt or found via `skill_search`. Call this when the task matches a skill's description, then follow the \
loaded instructions."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "description": "The skill name, exactly as listed." },
                "force": {
                    "type": "boolean",
                    "description": "Set true only when full instructions must be re-injected even though unchanged instructions were already loaded."
                }
            },
            "required": ["name"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        ToolIntent::new(::djg_l10n::t!("加载技能 {}", opt_str(args, "name").unwrap_or("")))
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let name = match req_str(&args, "name") {
            Ok(n) => n.trim().trim_start_matches('/').to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let Some(catalog) = cx.harness.skills() else {
            return ToolOutput::err(::djg_l10n::t!("当前没有可用的技能。"));
        };
        let rules = match cx.context_rules() {
            Ok(rules) => rules,
            Err(reason) => return ToolOutput::err(reason),
        };
        match catalog.load(&cx.workspace, &name) {
            Some(content)
                if if content.info.builtin {
                    rules.skill_excluded(&name)
                } else {
                    rules.skill_blocked(&name, &content.info.path)
                } =>
            {
                ToolOutput::err(::djg_l10n::t!("技能「{name}」被用户从这个项目里排除了，不能使用。"; name: name))
            }
            Some(content) => {
                let dir = content.info.path.parent().map(|p| p.display().to_string()).unwrap_or_default();
                let base_dir = if content.info.builtin || dir.is_empty() { None } else { Some(dir.as_str()) };
                let digest = djg_core::skill::skill_body_digest(base_dir, &content.body);
                let text = djg_core::skill::format_skill_loaded_output(&content.info.name, base_dir, &content.body);
                let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
                if !force && cx.session.loaded_skills().iter().any(|(n, d)| n == &content.info.name && d == &digest) {
                    let notice = format!(
                        "Skill `{}` is already loaded in the current context and unchanged. Follow its earlier \
                         instructions in this conversation; do not reload it again.",
                        content.info.name
                    );
                    return ToolOutput::ok(notice)
                        .display(ToolDisplay::Text { text: ::djg_l10n::t!("技能 {}", content.info.name) });
                }
                ToolOutput::ok(text).display(ToolDisplay::Text { text: ::djg_l10n::t!("技能 {}", content.info.name) })
            }
            None => {
                let available: Vec<_> = catalog
                    .list(&cx.workspace)
                    .into_iter()
                    .filter(|skill| !rules.skill_blocked(&skill.name, &skill.path))
                    .collect();
                let near: Vec<String> =
                    rank_skills(&available, &name, 8).into_iter().map(|sk| sk.name.clone()).collect();
                if near.is_empty() {
                    ToolOutput::err(
                        ::djg_l10n::t!("找不到技能「{name}」。可调用 skill_search 搜索或浏览技能。"; name: name),
                    )
                } else {
                    ToolOutput::err(::djg_l10n::t!(
                        "找不到技能「{name}」。相近技能：{near}；也可用 skill_search 进一步搜索。";
                        name: name,
                        near: near.join(", ")
                    ))
                }
            }
        }
    }
}

pub struct SkillSearchTool;

#[async_trait]
impl Tool for SkillSearchTool {
    fn name(&self) -> &str {
        "skill_search"
    }

    fn description(&self) -> String {
        "Search installed skills by task keywords, capability, regex, or skill name when not all skills are listed in \
the system prompt. Returns matching skill names and descriptions; load a chosen skill with the `skill` tool. \
Pass `query: \"*\"` to browse available skills."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Task keywords (English or Chinese), capability description, regex, or \"*\" to browse."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of skills to return (default 8, max 20)."
                }
            },
            "required": ["query"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Search
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        let q = args.get("query").and_then(Value::as_str).unwrap_or("*");
        ToolIntent::new(::djg_l10n::t!("搜索技能：{q}"; q: q))
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("*").trim();
        let limit = opt_u64(&args, "limit").map_or(8, |n| (n as usize).clamp(1, 20));
        let Some(catalog) = cx.harness.skills() else {
            return ToolOutput::err(::djg_l10n::t!("当前没有可用的技能。"));
        };
        let rules = match cx.context_rules() {
            Ok(rules) => rules,
            Err(reason) => return ToolOutput::err(reason),
        };
        let skills: Vec<_> =
            catalog.list(&cx.workspace).into_iter().filter(|sk| !rules.skill_blocked(&sk.name, &sk.path)).collect();
        if skills.is_empty() {
            return ToolOutput::ok(::djg_l10n::t!("当前没有可用的技能。"));
        }
        let matches = rank_skills(&skills, query, limit);
        let mut out = if query.is_empty() || query == "*" {
            format!("Available skills ({} of {} shown):\n\n", matches.len(), skills.len())
        } else if matches.is_empty() {
            return ToolOutput::ok(format!(
                "No skills matched `{query}` out of {} available. Try broader keywords (English or Chinese), a \
                 capability description, or `query: \"*\"` to browse.",
                skills.len()
            ));
        } else {
            format!(
                "Matched {} of {} available skill(s). Load a skill with the `skill` tool using its exact `name`:\n\n",
                matches.len(),
                skills.len()
            )
        };
        for sk in matches {
            let desc: String = sk.description.chars().take(500).collect();
            let more = if sk.description.chars().count() > 500 { "…" } else { "" };
            if desc.is_empty() {
                out.push_str(&format!("- `{}`\n", sk.name));
            } else {
                out.push_str(&format!("- `{}`: {desc}{more}\n", sk.name));
            }
        }
        ToolOutput::ok(out)
    }
}
