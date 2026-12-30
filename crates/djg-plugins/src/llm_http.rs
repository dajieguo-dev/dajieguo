//! 各协议适配器共用的网络小件：带代理的 HTTP 客户端、服务地址与密钥检查、SSE 切帧与流的搭建、错误分类、输出上限的回退。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use djg_core::{ChunkStream, LlmError, LlmRequest, Message, ModelInfo, OutputLimit, ProviderConfig, StreamChunk};
use futures::StreamExt;
use parking_lot::{Mutex, RwLock};
use serde_json::Value;

use crate::config::{ConfigStore, guess_model_info, output_limit};

/// 确保 rustls 全局加密提供程序已安装（reqwest 0.13 使用 rustls-no-provider 时必须先调用一次）。
/// 保留 ring 以避免在五平台构建中引入 aws-lc-sys 的 CMake 构建与额外许可。
#[allow(deprecated)]
pub fn ensure_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// 按代理设置缓存的 HTTP 客户端。每个适配器各持一份。
pub struct Http {
    config: Arc<ConfigStore>,
    clients: RwLock<HashMap<String, reqwest::Client>>,
    /// 拒过我们自己估的输出上限的（服务商、模型）。配置版本变化时清空重新探测。
    backed_off: Mutex<HashSet<(String, String)>>,
    backed_off_rev: AtomicU64,
}

impl Http {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        let rev = config.revision();
        Self {
            config,
            clients: RwLock::new(HashMap::new()),
            backed_off: Mutex::new(HashSet::new()),
            backed_off_rev: AtomicU64::new(rev),
        }
    }

    fn sync_backed_off_rev(&self) {
        let rev = self.config.revision();
        let prev = self.backed_off_rev.swap(rev, Ordering::Relaxed);
        if prev != rev {
            self.backed_off.lock().clear();
        }
    }

    pub fn client(&self) -> Result<reqwest::Client, LlmError> {
        ensure_tls_provider();
        let proxy = self.config.get().network.proxy.clone().filter(|p| !p.trim().is_empty());
        let key = proxy.clone().unwrap_or_default();
        if let Some(c) = self.clients.read().get(&key) {
            return Ok(c.clone());
        }
        let mut b = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(30))
            .user_agent(format!("dajieguo/{}", env!("CARGO_PKG_VERSION")));
        if let Some(p) = proxy {
            let proxy = reqwest::Proxy::all(p.trim())
                .map_err(|e| LlmError::Config(::djg_l10n::t!("代理地址无效：{e}"; e: e)))?;
            b = b.proxy(proxy);
        }
        let c = b.build().map_err(|e| LlmError::Config(e.to_string()))?;
        let mut clients = self.clients.write();
        if clients.len() >= 8 {
            clients.clear();
        }
        clients.insert(key, c.clone());
        Ok(c)
    }

    /// 检查服务地址与密钥，返回（客户端，去掉末尾斜杠的服务地址）。
    pub fn prepare(&self, provider: &ProviderConfig) -> Result<(reqwest::Client, String), LlmError> {
        let base = provider.base_url.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(LlmError::Config(::djg_l10n::t!("Provider「{}」没有配置服务地址", provider.name)));
        }
        if provider.api_key.is_none() && !is_local(base) {
            let env_hint = match provider.api_key_env.as_deref() {
                Some(var) => ::djg_l10n::t!("，或设置环境变量 {var}"; var: var),
                None => String::new(),
            };
            return Err(LlmError::Config(
                ::djg_l10n::t!("尚未配置「{}」的 API Key，请在「设置 → 模型服务」中填写{env_hint}。",
                provider.name
            ; env_hint: env_hint),
            ));
        }
        Ok((self.client()?, base.to_string()))
    }

    /// 这次请求体里该带的输出上限。调用方给了用调用方的，没给就按模型算；估出来的上限这个模型拒过就不再带（`sent` 为 `None`）。
    pub fn limit_for(&self, provider: &ProviderConfig, req: &LlmRequest) -> RequestLimit {
        let (limit, source) = request_limit(provider, req);
        let estimated = source.is_some_and(|limit| limit.is_estimated());
        self.sync_backed_off_rev();
        let refused = estimated && self.backed_off.lock().contains(&(provider.id.clone(), req.model.clone()));
        RequestLimit { sent: limit.filter(|_| !refused), estimated: estimated && !refused }
    }

    /// 经监控器发送一个 `RequestBuilder` 并返回响应和待完成记录器。
    pub async fn send_monitored(
        &self,
        rb: reqwest::RequestBuilder,
        provider: &ProviderConfig,
        label: impl Into<String>,
    ) -> Result<(reqwest::Response, Option<crate::netlog::PendingRequest>), LlmError> {
        let client = self.client()?;
        let request = rb.build().map_err(|e| map_send_error(e, provider))?;
        let mut pending = crate::netlog::begin_reqwest(crate::netlog::NetworkSource::Llm, label, &request);
        match client.execute(request).await {
            Ok(resp) => {
                if let Some(p) = pending.as_mut() {
                    p.set_response_meta(resp.status().as_u16(), resp.headers());
                }
                Ok((resp, pending))
            }
            Err(e) => {
                let err = map_send_error(e, provider);
                if let Some(p) = pending.take() {
                    p.finish_error(err.to_string());
                }
                Err(err)
            }
        }
    }

    /// 带输出上限发请求。上限只是我们自己估的（凭模型名、默认值）而服务端用 400 拒了的时候，按 `strip` 改掉上限再发一次：
    /// 各家对上限的校验松紧不一，估的值本来就不保证被接受；之后对这个模型也不再带估出来的上限。
    /// 服务端报的、用户填的上限被拒时不重发，照常把应答交回去。
    pub async fn send_with_limit(
        &self,
        provider: &ProviderConfig,
        req: &LlmRequest,
        limit: RequestLimit,
        body: Value,
        build: impl Fn(&Value) -> reqwest::RequestBuilder,
        strip: impl FnOnce(&mut Value),
    ) -> Result<(reqwest::Response, Option<crate::netlog::PendingRequest>), LlmError> {
        let label = format!("{} / {}", provider.name, req.model);
        let (resp, pending) = self.send_monitored(build(&body), provider, &label).await?;
        if !limit.estimated
            || limit.sent.is_none()
            || !matches!(resp.status(), reqwest::StatusCode::BAD_REQUEST | reqwest::StatusCode::UNPROCESSABLE_ENTITY)
        {
            return Ok((resp, pending));
        }
        let err = error_from_response_logged(resp, pending).await;
        if !matches!(&err, LlmError::BadRequest { message, .. } if complains_about_limit(message)) {
            return Err(err);
        }
        log::info!("服务端拒绝了估出来的输出上限，去掉上限重发：provider={} model={}", provider.id, req.model);
        self.backed_off.lock().insert((provider.id.clone(), req.model.clone()));
        let mut body = body;
        strip(&mut body);
        self.send_monitored(build(&body), provider, format!("{label} (retry)")).await
    }
}

/// 请求体里实际带的输出上限，和它是不是我们自己估的。
#[derive(Clone, Copy, Debug)]
pub struct RequestLimit {
    pub sent: Option<u32>,
    pub estimated: bool,
}

/// 这次请求带的输出上限和它的来源：调用方给了用调用方的，没给就按模型算。
pub fn request_limit(provider: &ProviderConfig, req: &LlmRequest) -> (Option<u32>, Option<OutputLimit>) {
    match req.max_tokens {
        Some(limit) => (Some(limit), req.limit_source),
        None => {
            let limit = output_limit(provider.model(&req.model), &req.model);
            (Some(limit.tokens()), Some(limit))
        }
    }
}

/// 服务端嫌我们带的输出上限（太大，或者根本不认这个字段）的，在错误后面附一句怎么改。
/// `limit` 是这次请求带的上限，没带就是 `None`。
pub fn explained(err: LlmError, limit: Option<u32>) -> LlmError {
    match err {
        LlmError::BadRequest { status, message } if limit.is_some() && complains_about_limit(&message) => {
            let hint = ::djg_l10n::t!(
                "服务端不接受这个输出上限：可以在「设置 → 模型服务」里点开这个模型，把最大输出留空或者改小"
            );
            LlmError::BadRequest {
                status,
                message: ::djg_l10n::t!("{message}（{hint}）"; message: message, hint: hint),
            }
        }
        err => err,
    }
}

/// 服务端的报错是不是在说输出上限。各家叫法不一样，只认这几样。
fn complains_about_limit(message: &str) -> bool {
    let lower = message.to_lowercase();
    ["max_tokens", "max_completion_tokens", "max_output_tokens", "maxoutputtokens", "max tokens", "output tokens"]
        .iter()
        .any(|name| lower.contains(name))
}

/// 本机上的服务（不需要密钥）。
pub fn is_local(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).ok().and_then(|url| url.host_str().map(str::to_owned)).is_some_and(|host| {
        matches!(host.as_str(), "localhost" | "0.0.0.0")
            || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
    })
}

/// 服务地址的主机名（小写），认不出就是空串。
pub fn host_of(base_url: &str) -> String {
    base_url
        .split("://")
        .nth(1)
        .unwrap_or(base_url)
        .split(['/', ':', '?'])
        .next()
        .unwrap_or("")
        .trim_start_matches("www.")
        .to_lowercase()
}

/// 对外标识本应用的名字、网址和 OpenRouter 分类（HTTP 请求头只放 ASCII）。
const APP_NAME: &str = "Dajieguo";
const APP_URL: &str = "https://dajieguo.dev";
const OPENROUTER_CATEGORIES: &str = "cli-agent,personal-agent";

fn is_openrouter(base_url: &str) -> bool {
    let host = host_of(base_url);
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

/// 加上应用标识请求头（OpenRouter 排行榜及各类网关常用），再叠加用户在 Provider 里配的自定义请求头；
/// 用户同名配置优先，不重复发送。
pub fn with_headers(rb: reqwest::RequestBuilder, provider: &ProviderConfig) -> reqwest::RequestBuilder {
    with_model_headers(rb, provider, None)
}

/// 在 [`with_headers`] 基础上，额外叠加按模型覆盖的自定义请求头（忽略大小写覆盖 Provider 级请求头）。
pub fn with_model_headers(
    mut rb: reqwest::RequestBuilder,
    provider: &ProviderConfig,
    model_id: Option<&str>,
) -> reqwest::RequestBuilder {
    let model_overrides = model_id.and_then(|id| {
        provider.model_headers.get(id).or_else(|| provider.model_headers.get(&format!("{}/{}", provider.id, id)))
    });
    let has = |name: &str| {
        provider.headers.keys().any(|k| k.eq_ignore_ascii_case(name))
            || model_overrides.is_some_and(|m| m.keys().any(|k| k.eq_ignore_ascii_case(name)))
    };
    if !has("HTTP-Referer") {
        rb = rb.header("HTTP-Referer", APP_URL);
    }
    if !has("X-Title") {
        rb = rb.header("X-Title", APP_NAME);
    }
    if is_openrouter(&provider.base_url) {
        if !has("X-OpenRouter-Title") {
            rb = rb.header("X-OpenRouter-Title", APP_NAME);
        }
        if !has("X-OpenRouter-Categories") {
            rb = rb.header("X-OpenRouter-Categories", OPENROUTER_CATEGORIES);
        }
    }
    for (k, v) in &provider.headers {
        if model_overrides.is_some_and(|m| m.keys().any(|mk| mk.eq_ignore_ascii_case(k))) {
            continue;
        }
        rb = rb.header(k.as_str(), v.as_str());
    }
    if let Some(overrides) = model_overrides {
        for (k, v) in overrides {
            rb = rb.header(k.as_str(), v.as_str());
        }
    }
    rb
}

// ---- 错误 ----

/// 能出现在错误、日志里的服务地址：只留协议、主机和端口。用户名密码、路径、查询参数和片段都去掉
/// （有人会把密钥写进地址的 `?api_key=` 里）。解析不了就只剩提示，不原样回显。
pub fn redacted_origin(base_url: &str) -> String {
    match reqwest::Url::parse(base_url.trim()) {
        Ok(url) => match (url.host_str(), url.port()) {
            (Some(host), Some(port)) => format!("{}://{host}:{port}", url.scheme()),
            (Some(host), None) => format!("{}://{host}", url.scheme()),
            _ => ::djg_l10n::t!("（地址无法识别）").to_string(),
        },
        Err(_) => ::djg_l10n::t!("（地址无法识别）").to_string(),
    }
}

pub fn map_send_error(e: reqwest::Error, provider: &ProviderConfig) -> LlmError {
    // reqwest 的报错默认带完整请求地址（含查询参数），先去掉
    let e = e.without_url();
    if e.is_timeout() {
        LlmError::Network(::djg_l10n::t!("连接超时").to_string())
    } else if e.is_connect() {
        LlmError::Network(::djg_l10n::t!("无法连接到 {}：{e}", redacted_origin(&provider.base_url); e: e))
    } else {
        LlmError::Network(e.to_string())
    }
}

pub fn looks_like_context_overflow(msg: &str) -> bool {
    let m = msg.to_lowercase();
    [
        "context length",
        "context_length",
        "maximum context",
        "context window",
        "context_window",
        "too many tokens",
        "token limit",
        "prompt is too long",
        "input is too long",
        "reduce the length",
        "exceeds the limit",
        "exceeds the maximum number of tokens",
        "input token count",
        // l10n:ignore —— 匹配服务端返回的中文错误原文，不随界面语言翻译
        "上下文长度",
        // l10n:ignore —— 匹配服务端返回的中文错误原文，不随界面语言翻译
        "超出最大",
    ]
    .iter()
    .any(|k| m.contains(k))
}

/// 从各家的错误体里取出人能读的那句话：OpenAI/Anthropic 是 `error.message`，Gemini 流式出错时可能包在数组里。
pub fn error_message(text: &str) -> String {
    if let Some(msg) = serde_json::from_str::<Value>(text).ok().and_then(|v| {
        ["/error/message", "/message", "/error", "/0/error/message", "/detail"]
            .iter()
            .find_map(|p| v.pointer(p).and_then(Value::as_str).map(str::to_string))
    }) {
        return msg;
    }
    let lower = text.to_ascii_lowercase();
    if lower.contains("<!doctype html") || lower.contains("<html") {
        if let (Some(start), Some(end)) = (lower.find("<title>"), lower.find("</title>"))
            && start + 7 < end
        {
            let title = text[start + 7..end].trim();
            if !title.is_empty() {
                return ::djg_l10n::t!("网关返回了 HTML 错误页（{title}）"; title: title);
            }
        }
        return ::djg_l10n::t!("网关返回了 HTML 错误页（请检查服务地址、代理或网关状态）").to_string();
    }
    text.chars().take(500).collect()
}

pub fn retry_after(resp: &reqwest::Response) -> Option<Duration> {
    resp.headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

pub async fn error_from_response_logged(
    resp: reqwest::Response,
    pending: Option<crate::netlog::PendingRequest>,
) -> LlmError {
    let status = resp.status().as_u16();
    let retry = retry_after(&resp);
    let text = resp.text().await.unwrap_or_default();
    let err = classify(status, error_message(&text), retry);
    if let Some(p) = pending {
        p.finish_error_with_body(err.to_string(), text.as_bytes());
    }
    err
}

pub fn classify(status: u16, message: String, retry_after: Option<Duration>) -> LlmError {
    let lower = message.to_lowercase();
    match status {
        401 | 403 => LlmError::Auth(message),
        402 => LlmError::BadRequest {
            status,
            message: ::djg_l10n::t!("账户余额不足或已欠费：{message}"; message: message),
        },
        // l10n:ignore —— 「余额」是在匹配服务端返回的原文，不是显示给用户的文案
        429 if lower.contains("quota") || lower.contains("balance") || message.contains("余额") => {
            LlmError::BadRequest { status, message }
        }
        429 => LlmError::RateLimit { message, retry_after },
        400 | 413 | 422 if looks_like_context_overflow(&message) => LlmError::ContextOverflow(message),
        s if s >= 500 => LlmError::Server { status, message },
        _ => LlmError::BadRequest { status, message },
    }
}

// ---- SSE ----

#[derive(Default)]
pub struct SseParser {
    buf: Vec<u8>,
    /// 缓冲里这个位置之前已经查过、没有事件分隔符：下一批字节来了接着往后查，不用每次从头扫一遍
    /// （否则一个很大的事件分成很多批到达，扫描的总量会随批数平方增长）。
    scanned: usize,
}

/// 单个 SSE 事件缓冲最大字节数（16 MiB），防止异常或恶意流持续不发分隔符导致 OOM。
pub const MAX_SSE_EVENT_BYTES: usize = 16 * 1024 * 1024;

impl SseParser {
    /// 喂入字节，返回已完整收到的事件的 data 载荷。
    pub fn push(&mut self, bytes: &[u8]) -> Vec<String> {
        self.push_bounded(bytes, usize::MAX).unwrap_or_default()
    }

    /// 带缓冲上限地喂入字节；超限返回 `LlmError::Network`。
    pub fn push_bounded(&mut self, bytes: &[u8], max_bytes: usize) -> Result<Vec<String>, LlmError> {
        if self.buf.len().saturating_add(bytes.len()) > max_bytes {
            return Err(LlmError::Network(::djg_l10n::t!("流式响应单个事件过大，已中止接收").to_string()));
        }
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        while let Some((end, sep_len)) = find_event_end(&self.buf, self.scanned) {
            let block: Vec<u8> = self.buf.drain(..end + sep_len).take(end).collect();
            self.scanned = 0;
            let block = String::from_utf8_lossy(&block);
            let mut data: Vec<&str> = Vec::new();
            for line in block.lines() {
                if let Some(rest) = line.strip_prefix("data:") {
                    data.push(rest.strip_prefix(' ').unwrap_or(rest));
                }
            }
            if !data.is_empty() {
                out.push(data.join("\n"));
            }
        }
        // 分隔符最长三个字节（`\n\r\n`），可能跨在两批之间：下一次从末尾往前两个字节接着查
        self.scanned = self.buf.len().saturating_sub(2);
        Ok(out)
    }
}

/// 从 `from` 开始找第一个事件分隔符：返回（事件内容的结尾，分隔符的长度）。
fn find_event_end(buf: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i < buf.len() {
        if buf[i] == b'\n' {
            if buf.get(i + 1) == Some(&b'\n') {
                return Some((i, 2));
            }
            if buf.get(i + 1) == Some(&b'\r') && buf.get(i + 2) == Some(&b'\n') {
                return Some((i, 3));
            }
        }
        i += 1;
    }
    None
}

/// 把一种协议的流式事件翻译成统一的 `StreamChunk`。
pub trait SseDecoder: Send + 'static {
    /// 处理一个事件的 data，返回要发出的片段。
    fn event(&mut self, data: &str) -> Result<Vec<StreamChunk>, LlmError>;
    /// 已经读到了明确的结束标志（`[DONE]`、`message_stop`……），不必再等连接关闭。
    fn done(&self) -> bool;
    /// 连接结束时，响应算不算完整（没读到结束标志，但已经有了结束原因也算）。
    fn finished(&self) -> bool {
        self.done()
    }
    /// 收尾：补上用量与结束原因。只在响应完整时调用。
    fn finish(&mut self) -> Vec<StreamChunk>;
}

/// 读响应体，按 SSE 切帧，交给 `decoder` 翻译。
///
/// 每收到一批字节就发一个空文本片段：它什么也不会显示，但让「模型长时间没有响应」的计时重新开始——
/// 服务端在思考时发的心跳（注释行、ping）说明连接还活着。
pub fn sse_stream_logged<D: SseDecoder>(
    resp: reqwest::Response,
    mut decoder: D,
    mut pending: Option<crate::netlog::PendingRequest>,
) -> ChunkStream {
    let stream = async_stream::try_stream! {
        let mut parser = SseParser::default();
        let mut capture = pending.as_ref().map(|p| p.create_body_capture());
        let mut bytes = resp.bytes_stream();
        'read: while let Some(item) = bytes.next().await {
            let chunk = match item {
                Ok(c) => c,
                Err(e) => {
                    let err = LlmError::Network(::djg_l10n::t!("读取响应失败：{e}"; e: e.without_url()));
                    if let Some(p) = pending.take() {
                        if let Some(cap) = capture.as_ref() {
                            p.finish_error_with_body(err.to_string(), &cap.buf);
                        } else {
                            p.finish_error(err.to_string());
                        }
                    }
                    Err(err)?;
                    unreachable!();
                }
            };
            if let Some(cap) = capture.as_mut() {
                cap.push(&chunk);
            }
            let mut emitted_event = false;
            let events = match parser.push_bounded(&chunk, MAX_SSE_EVENT_BYTES) {
                Ok(ev) => ev,
                Err(err) => {
                    if let Some(p) = pending.take() {
                        if let Some(cap) = capture.as_ref() {
                            p.finish_error_with_body(err.to_string(), &cap.buf);
                        } else {
                            p.finish_error(err.to_string());
                        }
                    }
                    Err(err)?;
                    unreachable!();
                }
            };
            for data in events {
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                let chunks = match decoder.event(data) {
                    Ok(chunks) => chunks,
                    Err(err) => {
                        if let Some(p) = pending.take() {
                            if let Some(cap) = capture.as_ref() {
                                p.finish_error_with_body(err.to_string(), &cap.buf);
                            } else {
                                p.finish_error(err.to_string());
                            }
                        }
                        Err(err)?;
                        unreachable!();
                    }
                };
                for c in chunks {
                    emitted_event = true;
                    yield c;
                }
                if decoder.done() {
                    break 'read;
                }
            }
            // 纯网络保活/注释分片没有产出有效模型事件时，仅发一个空分片用于重置空闲超时；
            // 统计层（UsageReceipt / 速度跟踪）会忽略空文本分片，不将其误计为首 Token。
            if !emitted_event {
                yield StreamChunk::Text(String::new());
            }
        }
        if !decoder.finished() {
            let err = LlmError::Network(::djg_l10n::t!("连接在响应完成之前被关闭").to_string());
            if let Some(p) = pending.take() {
                if let Some(cap) = capture.as_ref() {
                    p.finish_error_with_body(err.to_string(), &cap.buf);
                } else {
                    p.finish_error(err.to_string());
                }
            }
            Err(err)?;
        }
        if let Some(p) = pending.take() {
            let cap = capture.unwrap_or_else(|| p.create_body_capture());
            p.finish_ok(&cap);
        }
        for c in decoder.finish() {
            yield c;
        }
    };
    Box::pin(stream)
}

// ---- 小工具 ----

/// 图片的 `data:` URL。
pub fn data_url(media_type: &str, data: &str) -> String {
    format!("data:{media_type};base64,{data}")
}

/// 工具调用的 id 里只留 API 能接受的字符（Anthropic 要求 `[a-zA-Z0-9_-]`）。
pub fn safe_call_id(id: &str) -> String {
    let s: String =
        id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    if s.is_empty() { "call".to_string() } else { s }
}

/// 一次工具调用的参数，保证是 JSON 对象（Anthropic 与 Gemini 要求如此）。
/// 解析失败时存下来的是原始文本：能解析成对象就用，不能就给空对象。
pub fn tool_args_object(arguments: &Value) -> Value {
    let empty = || Value::Object(Default::default());
    match arguments {
        Value::Object(_) => arguments.clone(),
        Value::String(raw) => serde_json::from_str::<Value>(raw).ok().filter(Value::is_object).unwrap_or_else(empty),
        _ => empty(),
    }
}

/// 助手消息里属于当前协议与模型的私有回传数据。换过协议或模型，思考签名之类就不能再用了。
pub fn own_data<'a>(m: &'a Message, protocol: &str, model: &str) -> Option<&'a Value> {
    let d = m.provider_data.as_ref()?;
    (d.get("protocol")?.as_str()? == protocol && d.get("model")?.as_str()? == model).then_some(d)
}

/// 服务商配置里这个模型的信息；没配的凭名字猜。
pub fn model_info(provider: &ProviderConfig, model: &str) -> ModelInfo {
    provider.models.iter().find(|m| m.id == model).cloned().unwrap_or_else(|| guess_model_info(model))
}

#[cfg(test)]
mod tests {
    use super::{APP_NAME, APP_URL, OPENROUTER_CATEGORIES, SseParser, with_headers};
    use djg_core::{ProviderConfig, ProviderQuirks};
    use indexmap::IndexMap;

    fn test_provider(base_url: &str, headers: IndexMap<String, String>) -> ProviderConfig {
        ProviderConfig {
            id: "test".into(),
            name: "Test".into(),
            protocol: "openai-chat".into(),
            base_url: base_url.into(),
            api_key: None,
            api_key_env: None,
            headers,
            model_headers: IndexMap::new(),
            keys: Vec::new(),
            models: Vec::new(),
            quirks: ProviderQuirks::default(),
            local: false,
        }
    }

    #[test]
    fn 默认请求头带应用标识_openrouter_额外带专属头() {
        super::ensure_tls_provider();
        let client = reqwest::Client::new();

        let ordinary = test_provider("https://api.openai.com/v1", IndexMap::new());
        let req = with_headers(client.post("https://api.openai.com/v1/chat/completions"), &ordinary).build().unwrap();
        assert_eq!(req.headers().get("http-referer").and_then(|v| v.to_str().ok()), Some(APP_URL));
        assert_eq!(req.headers().get("x-title").and_then(|v| v.to_str().ok()), Some(APP_NAME));
        assert!(req.headers().get("x-openrouter-title").is_none());
        assert!(req.headers().get("x-openrouter-categories").is_none());

        let openrouter = test_provider("https://openrouter.ai/api/v1", IndexMap::new());
        let req =
            with_headers(client.post("https://openrouter.ai/api/v1/chat/completions"), &openrouter).build().unwrap();
        assert_eq!(req.headers().get("http-referer").and_then(|v| v.to_str().ok()), Some(APP_URL));
        assert_eq!(req.headers().get("x-title").and_then(|v| v.to_str().ok()), Some(APP_NAME));
        assert_eq!(req.headers().get("x-openrouter-title").and_then(|v| v.to_str().ok()), Some(APP_NAME));
        assert_eq!(
            req.headers().get("x-openrouter-categories").and_then(|v| v.to_str().ok()),
            Some(OPENROUTER_CATEGORIES)
        );
    }

    #[test]
    fn 用户自定义请求头可以覆盖默认应用标识() {
        super::ensure_tls_provider();
        let client = reqwest::Client::new();
        let mut custom = IndexMap::new();
        custom.insert("HTTP-Referer".into(), "https://custom.example".into());
        custom.insert("X-Title".into(), "Custom App".into());
        custom.insert("X-OpenRouter-Title".into(), "Custom OR".into());
        let provider = test_provider("https://openrouter.ai/api/v1", custom);
        let req =
            with_headers(client.post("https://openrouter.ai/api/v1/chat/completions"), &provider).build().unwrap();
        assert_eq!(req.headers().get("http-referer").and_then(|v| v.to_str().ok()), Some("https://custom.example"));
        assert_eq!(req.headers().get_all("http-referer").iter().count(), 1);
        assert_eq!(req.headers().get("x-title").and_then(|v| v.to_str().ok()), Some("Custom App"));
        assert_eq!(req.headers().get_all("x-title").iter().count(), 1);
        assert_eq!(req.headers().get("x-openrouter-title").and_then(|v| v.to_str().ok()), Some("Custom OR"));
        assert_eq!(req.headers().get_all("x-openrouter-title").iter().count(), 1);
        assert_eq!(
            req.headers().get("x-openrouter-categories").and_then(|v| v.to_str().ok()),
            Some(OPENROUTER_CATEGORIES)
        );
    }

    #[test]
    fn 字节怎么分批到达_切出来的事件都一样() {
        // 分隔符有 `\n\n` 和 `\n\r\n` 两种，每一种都可能正好跨在两批之间；只有注释的块不算事件
        let text = b"data: one\n\ndata: two\r\n\r\ndata: three\ndata: 3b\n\n: ping\n\ndata: [DONE]\n\n";
        let whole = SseParser::default().push(text);
        assert_eq!(whole.len(), 4, "{whole:?}");
        assert_eq!((whole[0].as_str(), whole[2].as_str(), whole[3].as_str()), ("one", "three\n3b", "[DONE]"));
        for size in 1..=text.len() {
            let mut parser = SseParser::default();
            let got: Vec<String> = text.chunks(size).flat_map(|piece| parser.push(piece)).collect();
            assert_eq!(got, whole, "{size} bytes per batch");
        }
    }

    #[test]
    fn 一个很大的事件分成很多批到达_不会越扫越慢() {
        let mut parser = SseParser::default();
        let started = std::time::Instant::now();
        parser.push(b"data: ");
        for _ in 0..3072 {
            assert!(parser.push(&[b'x'; 1024]).is_empty());
        }
        let events = parser.push(b"\n\n");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].len(), 3 << 20);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
    }

    #[test]
    fn 按模型覆盖请求头忽略大小写优先于服务商请求头() {
        super::ensure_tls_provider();
        let client = reqwest::Client::new();
        let mut headers = IndexMap::new();
        headers.insert("X-Custom".into(), "provider-val".into());
        let mut provider = test_provider("https://api.openai.com/v1", headers);
        let mut model_override = IndexMap::new();
        model_override.insert("x-custom".into(), "model-val".into());
        model_override.insert("X-Model-Only".into(), "yes".into());
        provider.model_headers.insert("gpt-4o".into(), model_override);

        let req = super::with_model_headers(
            client.post("https://api.openai.com/v1/chat/completions"),
            &provider,
            Some("gpt-4o"),
        )
        .build()
        .unwrap();
        assert_eq!(req.headers().get("x-custom").and_then(|v| v.to_str().ok()), Some("model-val"));
        assert_eq!(req.headers().get("x-model-only").and_then(|v| v.to_str().ok()), Some("yes"));
    }
}
