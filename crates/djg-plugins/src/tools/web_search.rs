//! 办公模式原生网页搜索工具（无需 API Key）。

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use djg_core::{Tool, ToolContext, ToolIntent, ToolKind, ToolOutput};
use futures::StreamExt;
use regex::{Captures, Regex};
use serde_json::{Value, json};

use crate::config::ConfigStore;
use crate::tools::{opt_str, opt_u64, req_str};

// 当前网络下 DuckDuckGo html/lite 均返回 202 反爬验证页，Bing 网页搜索实测返回 200 与完整结果列表。
// 权限模块据此常量推导域名审批规则，模型不能通过参数改指其他地址。
pub(crate) const SEARCH_ENDPOINT: &str = "https://www.bing.com/search";

const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub(crate) struct WebSearchTool {
    config: Arc<ConfigStore>,
}

impl WebSearchTool {
    pub(crate) fn new(config: Arc<ConfigStore>) -> Self {
        Self { config }
    }

    fn client(&self) -> Result<reqwest::Client, String> {
        // 端点固定为公网地址，重定向同样不允许跳到本机或内网（如 169.254.169.254）。
        let redirect = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error(::djg_l10n::t!("搜索请求重定向次数过多").to_string());
            }
            let to_private =
                attempt.url().host_str().is_some_and(|h| crate::permission::private_host(&h.to_lowercase()));
            if to_private {
                return attempt.error(::djg_l10n::t!("搜索请求被重定向到本机或内网地址，已拒绝访问").to_string());
            }
            attempt.follow()
        });
        crate::llm_http::ensure_tls_provider();
        let mut builder =
            reqwest::Client::builder().timeout(Duration::from_secs(20)).user_agent(USER_AGENT).redirect(redirect);
        let proxy =
            self.config.get().network.proxy.as_deref().map(str::trim).filter(|p| !p.is_empty()).map(str::to_string);
        if let Some(proxy) = proxy.as_deref() {
            let p = reqwest::Proxy::all(proxy).map_err(|e| ::djg_l10n::t!("代理配置无效：{e}"; e: e.without_url()))?;
            builder = builder.proxy(p);
        } else {
            builder = builder.dns_resolver(Arc::new(crate::tools::misc::SafeDnsResolver { allow_private: false }));
        }
        builder.build().map_err(|e| ::djg_l10n::t!("创建 HTTP 客户端失败：{e}"; e: e.without_url()))
    }
}

fn clip(s: &str, n: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(n).collect();
    if chars.next().is_some() { format!("{head}…") } else { head }
}

fn decode_entities(s: &str) -> String {
    static NUM: OnceLock<Regex> = OnceLock::new();
    let num = NUM.get_or_init(|| Regex::new(r"&#(x[0-9a-fA-F]+|[0-9]+);").unwrap());
    let s = num.replace_all(s, |c: &Captures| {
        let raw = &c[1];
        let code = if let Some(hex) = raw.strip_prefix('x').or_else(|| raw.strip_prefix('X')) {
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
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&apos;", "'")
        .replace("&ldquo;", "“")
        .replace("&rdquo;", "”")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–")
        .replace("&hellip;", "…")
        .replace("&amp;", "&")
}

fn clean_html_text(html: &str) -> String {
    static TAG: OnceLock<Regex> = OnceLock::new();
    let tag = TAG.get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap());
    let plain = decode_entities(&tag.replace_all(html, " "));
    plain.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn valid_http_url(raw: &str) -> Option<String> {
    let u = reqwest::Url::parse(raw.trim()).ok()?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return None;
    }
    u.host_str()?;
    Some(u.to_string())
}

/// 从搜索结果的跳转链接还原真实 http(s) 地址（支持 Bing `/ck/a` 的 `u=a1<base64url>` 与 DuckDuckGo 的 `uddg=`）。
fn unwrap_target_url(raw_href: &str) -> Option<String> {
    let href = decode_entities(raw_href);
    let href = href.trim();
    if href.is_empty() || href.contains("/y.js") {
        return None;
    }
    let base = reqwest::Url::parse("https://www.bing.com/").ok()?;
    let u = base.join(href).ok()?;
    if let Some((_, target)) = u.query_pairs().find(|(k, _)| k == "uddg") {
        return valid_http_url(&target);
    }
    if u.path().starts_with("/ck/") {
        let encoded = u.query_pairs().find(|(k, _)| k == "u").map(|(_, v)| v.into_owned())?;
        let b64 = encoded.strip_prefix("a1")?;
        let bytes = URL_SAFE_NO_PAD.decode(b64).ok()?;
        let target = String::from_utf8(bytes).ok()?;
        return valid_http_url(&target);
    }
    valid_http_url(u.as_str())
}

struct SearchItem {
    title: String,
    url: String,
    snippet: String,
}

fn is_ad_block(open_tag: &str, inner: &str) -> bool {
    let tag_l = open_tag.to_ascii_lowercase();
    let inner_l = inner.to_ascii_lowercase();
    tag_l.contains("b_ad") || tag_l.contains("b_ads") || inner_l.contains("ad_domain") || inner_l.contains("/aclick?")
}

fn parse_results(html: &str, max_results: usize) -> Vec<SearchItem> {
    static BLOCK: OnceLock<Regex> = OnceLock::new();
    static H2_A: OnceLock<Regex> = OnceLock::new();
    static SNIPPET_P: OnceLock<Regex> = OnceLock::new();
    let block_re = BLOCK.get_or_init(|| {
        Regex::new(r#"(?is)(<li\b[^>]*\bclass\s*=\s*["'][^"']*\bb_algo\b[^"']*["'][^>]*>)(.*?)</li\s*>"#).unwrap()
    });
    let link_re = H2_A.get_or_init(|| {
        Regex::new(r#"(?is)<h2\b[^>]*>.*?<a\b[^>]*\bhref\s*=\s*["']([^"']+)["'][^>]*>(.*?)</a\s*>"#).unwrap()
    });
    let snippet_re = SNIPPET_P.get_or_init(|| Regex::new(r"(?is)<p\b[^>]*>(.*?)</p\s*>").unwrap());

    let mut out: Vec<SearchItem> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for caps in block_re.captures_iter(html) {
        if out.len() >= max_results {
            break;
        }
        let (open_tag, inner) = (&caps[1], &caps[2]);
        if is_ad_block(open_tag, inner) {
            continue;
        }
        let Some(link) = link_re.captures(inner) else { continue };
        let Some(url) = unwrap_target_url(&link[1]) else { continue };
        if url.contains("/y.js") || !seen.insert(url.clone()) {
            continue;
        }
        let title = clean_html_text(&link[2]);
        if title.is_empty() {
            continue;
        }
        let snippet = snippet_re.captures(inner).map(|c| clean_html_text(&c[1])).unwrap_or_default();
        out.push(SearchItem { title, url, snippet });
    }
    out
}

fn looks_like_challenge_body(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    [
        "anomaly-modal",
        "id=\"anomaly",
        "b_challenge",
        "captcha",
        "unusual traffic",
        "verify you are human",
        "challenges.cloudflare.com",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

fn output_for_page(query: &str, status: u16, body: &str, max_results: usize) -> ToolOutput {
    let blocked_status = matches!(status, 202 | 403 | 429);
    let results = if blocked_status { Vec::new() } else { parse_results(body, max_results) };
    if results.is_empty() {
        if blocked_status || !(200..300).contains(&status) || looks_like_challenge_body(body) {
            return ToolOutput::err(::djg_l10n::t!(
                "搜索源暂时限流、返回错误（HTTP {}）或要求人机验证，未能获取搜索结果。请稍后重试，或改用内置浏览器打开搜索页面查询「{}」。",
                status,
                query
            ));
        }
        return ToolOutput::ok(format!(
            "{}\n\n{}",
            ::djg_l10n::t!("搜索结果（查询：{}）", query),
            ::djg_l10n::t!("未找到匹配的公开网页结果。可以换一组更简短的关键词或换用英文再试。")
        ));
    }
    let mut out = ::djg_l10n::t!("搜索结果（查询：{}）", query);
    for (i, item) in results.iter().enumerate() {
        out.push_str("\n\n");
        out.push_str(&::djg_l10n::t!(
            "{idx}. {title}\n链接：{url}\n摘要：{snippet}";
            idx: i + 1, title: item.title, url: item.url, snippet: item.snippet
        ));
    }
    out.push_str("\n\n");
    out.push_str(::djg_l10n::t!("提示：以上来自公开搜索结果摘要，重要结论请再用 web_fetch 打开来源核对。"));
    ToolOutput::ok(out)
}

fn build_search_url(query: &str) -> Result<reqwest::Url, String> {
    let mut url = reqwest::Url::parse(SEARCH_ENDPOINT).map_err(|e| ::djg_l10n::t!("搜索端点配置无效：{}", e))?;
    url.query_pairs_mut().append_pair("q", query);
    Ok(url)
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "web_search"
    }

    fn description(&self) -> String {
        format!(
            "Search the public web and return titles, real URLs and snippets (no API key required). Send the query \
             only to {endpoint} ({host} host); the model cannot pass a custom url. Use `web_fetch` on result URLs to \
             read full pages. Available in Work mode only.",
            endpoint = SEARCH_ENDPOINT,
            host = crate::permission::host_of(SEARCH_ENDPOINT).unwrap_or_else(|| "www.bing.com".to_string()),
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string", "minLength": 1, "description": "Non-empty search query keywords." },
                "max_results": { "type": "integer", "minimum": 1, "maximum": 10, "default": 5, "description": "Maximum number of results to return (1-10, default 5)." }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Fetch
    }

    fn available(&self) -> bool {
        self.config.get().ui.app_mode.is_some_and(|m| m.is_work())
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        let query = opt_str(args, "query").unwrap_or("");
        ToolIntent::new(::djg_l10n::t!("搜索网页：{}", clip(query, 60))).detail(query.to_string())
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let query = match req_str(&args, "query") {
            Ok(q) => q.trim().to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        if query.is_empty() {
            return ToolOutput::err(::djg_l10n::t!("搜索关键词 query 不能为空。"));
        }
        let max_results = opt_u64(&args, "max_results").unwrap_or(5).clamp(1, 10) as usize;
        let url = match build_search_url(&query) {
            Ok(u) => u,
            Err(e) => return ToolOutput::err(e),
        };
        let client = match self.client() {
            Ok(c) => c,
            Err(e) => return ToolOutput::err(e),
        };
        let fetch = async {
            let req = client
                .get(url)
                .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8")
                .header("Accept-Language", "zh-CN,zh;q=0.9,en;q=0.8")
                .build()
                .map_err(|e| ::djg_l10n::t!("搜索请求构建失败：{}", e.without_url()))?;
            let resp = client.execute(req).await.map_err(|e| ::djg_l10n::t!("搜索请求失败：{}", e.without_url()))?;
            let status = resp.status().as_u16();
            let mut body: Vec<u8> = Vec::new();
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| ::djg_l10n::t!("读取搜索结果失败：{}", e.without_url()))?;
                let room = (MAX_BODY_BYTES + 1).saturating_sub(body.len());
                if chunk.len() >= room {
                    body.extend_from_slice(&chunk[..room]);
                    break;
                }
                body.extend_from_slice(&chunk);
            }
            Ok::<_, String>((status, String::from_utf8_lossy(&body).into_owned()))
        };
        let result = tokio::select! {
            r = fetch => r,
            _ = cx.cancel.cancelled() => return ToolOutput::err(::djg_l10n::t!("[已中断] 搜索请求被取消")),
        };
        match result {
            Ok((status, body)) => output_for_page(&query, status, &body, max_results),
            Err(e) => ToolOutput::err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use djg_core::ModelRef;

    use super::*;
    use crate::config::AppMode;
    use crate::paths::AppPaths;

    fn bing_ck_url(target: &str, tracking: &str) -> String {
        let encoded = URL_SAFE_NO_PAD.encode(target.as_bytes());
        format!("https://www.bing.com/ck/a?p={tracking}&amp;u=a1{encoded}&amp;ntb=1")
    }

    fn bing_block(open_class: &str, href: &str, title_html: &str, snippet_html: &str) -> String {
        format!(
            "<li class=\"{open_class}\" data-id><div class=\"b_tpcn\"></div><h2><a target=\"_blank\" href=\"{href}\">{title_html}</a></h2><div class=\"b_caption\"><p class=\"b_lineclamp2\">{snippet_html}</p></div></li>"
        )
    }

    #[test]
    fn parses_bing_blocks_decodes_urls_filters_ads_and_dedupes() {
        let r1_url = bing_ck_url("https://rust-lang.org/learn/?a=1&b=2", "aaa");
        let r1_dup = bing_ck_url("https://rust-lang.org/learn/?a=1&b=2", "zzz");
        let ad = bing_block("b_algo b_ad", "https://www.bing.com/aclick?ad=1", "广告标题", "广告摘要");
        let r1 = bing_block(
            "b_algo",
            &r1_url,
            "<strong>Rust</strong> 入门 &amp; Cargo &lt;指南&gt;",
            "学习 <strong>Rust</strong> &quot;所有权&quot; 与 &#39;安全&#39;&nbsp;并发&#x27;s",
        );
        let r1_repeat = bing_block("b_algo", &r1_dup, "重复结果", "重复的链接应被去重");
        let r2 =
            bing_block("b_algo", "https://example.com/direct?x=1&amp;y=2", "Direct &amp; Example", "Direct snippet");
        let r3 = bing_block(
            "b_algo",
            "//www.bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLm9yZy9oaQ",
            "Example Org",
            "Example org snippet",
        );
        let html = format!("<html><body><ol id=\"b_results\">{r1}{ad}{r1_repeat}{r2}{r3}</ol></body></html>");

        let all = parse_results(&html, 10);
        assert_eq!(
            all.len(),
            3,
            "应过滤广告并去重，剩 3 条：{}",
            all.iter().map(|i| i.url.as_str()).collect::<Vec<_>>().join(", ")
        );
        assert_eq!(all[0].url, "https://rust-lang.org/learn/?a=1&b=2");
        assert_eq!(all[0].title, "Rust 入门 & Cargo <指南>");
        assert_eq!(all[0].snippet, "学习 Rust \"所有权\" 与 '安全' 并发's");
        assert_eq!(all[1].url, "https://example.com/direct?x=1&y=2");
        assert_eq!(all[2].url, "https://example.org/hi");

        let limited = parse_results(&html, 2);
        assert_eq!(limited.len(), 2, "max_results=2 应截断为 2 条");

        assert_eq!(
            unwrap_target_url("//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fdoc%3Fa%3D1%26b%3D2").as_deref(),
            Some("https://example.com/doc?a=1&b=2")
        );
        assert_eq!(unwrap_target_url("javascript:alert(1)"), None);
    }

    #[test]
    fn empty_challenge_and_rate_limit_pages_are_distinguished() {
        let blocked = output_for_page("rust", 202, "<html><div class=\"modal\">anomaly challenge</div></html>", 5);
        assert!(blocked.is_error);
        assert!(
            blocked.text.contains("限流")
                || blocked.text.contains("验证")
                || blocked.text.contains("rate-limiting")
                || blocked.text.contains("verification"),
            "{}",
            blocked.text
        );

        let captcha_200 =
            output_for_page("rust", 200, "<html>Please complete the captcha to verify you are human</html>", 5);
        assert!(captcha_200.is_error, "验证页且无结果应返回错误");

        let too_many = output_for_page("rust", 429, "", 5);
        assert!(too_many.is_error);

        let empty_ok = output_for_page("zzzznotfound", 200, "<html><body><ol id=\"b_results\"></ol></body></html>", 5);
        assert!(!empty_ok.is_error, "正常无结果页应返回 ok：{}", empty_ok.text);
        let empty_lower = empty_ok.text.to_lowercase();
        assert!(
            empty_ok.text.contains("未找到") || empty_lower.contains("no ") || empty_lower.contains("not found"),
            "{}",
            empty_ok.text
        );
    }

    #[test]
    fn query_url_encoding_and_validation() {
        let q = "Rust & Cargo = 语言? #标题";
        let url = build_search_url(q).unwrap();
        assert_eq!(url.host_str(), crate::permission::host_of(SEARCH_ENDPOINT).as_deref());
        let got_q = url.query_pairs().find(|(k, _)| k == "q").map(|(_, v)| v.into_owned());
        assert_eq!(got_q.as_deref(), Some(q));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_empty_query_without_network() {
        let root = std::env::temp_dir().join(format!("djg-websearch-{}", djg_core::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let paths = AppPaths::at(root.join("home"));
        paths.ensure().unwrap();
        let runtime = tokio::runtime::Handle::current();
        let app = crate::boot_at(paths, runtime);
        app.config.update(|c| c.ui.app_mode = Some(AppMode::Work)).unwrap();
        let tool = WebSearchTool::new(app.config.clone());
        let session = app.harness.new_session(root.join("ws")).unwrap();
        let cx = ToolContext {
            harness: app.harness.clone(),
            session,
            call_id: djg_core::new_id(),
            cancel: tokio_util::sync::CancellationToken::new(),
            workspace: root.clone(),
            observer: Default::default(),
            depth: 0,
            root_run_id: None,
        };
        let out = tool.execute(json!({"query": "   "}), cx).await;
        assert!(out.is_error);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn available_and_visible_only_in_work_mode() {
        let root = std::env::temp_dir().join(format!("djg-websearch-mode-{}", djg_core::new_id()));
        let workspace = root.join("docs");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));
        paths.ensure().unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let app = crate::boot_at(paths, runtime.handle().clone());
        let tool = WebSearchTool::new(app.config.clone());
        let session = app.harness.new_session(workspace).unwrap();

        let names_for = |meta: &djg_core::SessionMeta| -> Vec<String> {
            app.harness.visible_tools(meta).into_iter().map(|t| t.name().to_string()).collect()
        };
        assert!(!tool.available(), "未选模式（None）不应启用 web_search");
        assert!(!names_for(&session.meta()).iter().any(|n| n == "web_search"));

        app.config.update(|c| c.ui.app_mode = Some(AppMode::Coding)).unwrap();
        assert!(!tool.available());
        assert!(!names_for(&session.meta()).iter().any(|n| n == "web_search"));

        app.config.update(|c| c.ui.app_mode = Some(AppMode::Work)).unwrap();
        assert!(tool.available());
        assert!(names_for(&session.meta()).iter().any(|n| n == "web_search"), "办公模式应看到 web_search");

        let model = ModelRef::new("deepseek", "deepseek-v4-flash");
        let work_meta = session.meta();
        let schemas = app.harness.tool_schemas_for(&work_meta, &model);
        assert!(schemas.iter().any(|s| s.name == "web_search"));

        let mut plan_meta = work_meta.clone();
        plan_meta.permission_mode = djg_core::PermissionMode::Plan;
        assert!(names_for(&plan_meta).iter().any(|n| n == "web_search"), "Plan 模式是只读工具可见");

        app.config.update(|c| c.ui.app_mode = Some(AppMode::Coding)).unwrap();
        let coding_schemas = app.harness.tool_schemas_for(&work_meta, &model);
        assert!(!coding_schemas.iter().any(|s| s.name == "web_search"), "编程模式 schema 不应含 web_search");

        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "需要外网"]
    async fn live_web_search_smoke() {
        let root = std::env::temp_dir().join(format!("djg-websearch-live-{}", djg_core::new_id()));
        let workspace = root.join("docs");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(root.join("home"));
        paths.ensure().unwrap();
        let app = crate::boot_at(paths, tokio::runtime::Handle::current());
        app.config.update(|c| c.ui.app_mode = Some(AppMode::Work)).unwrap();
        let session = app.harness.new_session(workspace.clone()).unwrap();
        let tool = WebSearchTool::new(app.config.clone());
        let cx = ToolContext {
            harness: app.harness.clone(),
            session,
            call_id: djg_core::new_id(),
            cancel: tokio_util::sync::CancellationToken::new(),
            workspace,
            observer: std::sync::Arc::new(djg_core::tool::FileObserver::default()),
            depth: 0,
            root_run_id: None,
        };

        let out = tool.execute(json!({"query": "Rust programming language official", "max_results": 5}), cx).await;
        assert!(!out.is_error, "真实联网搜索失败：{}", out.text);
        assert!(
            out.text.contains("链接：http"),
            "未解析到真实链接：\n{}",
            out.text.chars().take(1000).collect::<String>()
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
