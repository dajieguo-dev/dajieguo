//! Streamable HTTP 传输：每条消息一个 POST，回应是一个 JSON 或者一条只属于这个请求的 SSE 流。
//!
//! 新版没有会话：每个请求自己带版本头、`Mcp-Method` 和（`tools/call` 的）`Mcp-Name`，取消就是丢掉回应流。
//! 旧版握手之后用 `Mcp-Session-Id` 认会话；会话过期（404）由上一层重新握手。
//! 不跟随重定向：令牌只发给用户填的那个地址。

use std::sync::atomic::{AtomicU64, Ordering};

use futures::StreamExt;
use parking_lot::Mutex;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use super::wire::{self, Incoming, McpError, Note, RpcError};
use crate::llm_http::SseParser;

/// 一个请求额外要带的头。
#[derive(Default)]
pub(super) struct Extra {
    /// `Mcp-Name`：`tools/call` 的工具名。
    pub name: Option<String>,
    /// 镜像出来的 `Mcp-Param-*`（值已经编码好）。
    pub headers: Vec<(String, String)>,
}

#[derive(Default)]
struct State {
    /// 每个请求都带新版的头。
    modern: bool,
    /// `MCP-Protocol-Version` 头的值。
    version: Option<String>,
    /// 旧版的会话号。
    session: Option<String>,
}

pub(super) struct HttpLink {
    client: reqwest::Client,
    url: reqwest::Url,
    /// 日志和错误里用的地址：只有协议、主机和端口。
    origin: String,
    token: Option<String>,
    state: Mutex<State>,
    next_id: AtomicU64,
    notes: broadcast::Sender<Note>,
}

fn transport_error(e: reqwest::Error, origin: &str) -> McpError {
    // reqwest 的报错默认带完整请求地址（含查询参数），先去掉
    let e = e.without_url();
    if e.is_timeout() {
        McpError::Transport(::djg_l10n::t!("连接超时。").to_string())
    } else if e.is_connect() {
        McpError::Transport(::djg_l10n::t!("无法连接到 {origin}：{e}"; origin: origin, e: e))
    } else {
        McpError::Transport(e.to_string())
    }
}

/// 读完整个响应体，超过 `cap` 就报错。
async fn read_body(resp: reqwest::Response, cap: usize, origin: &str) -> Result<Vec<u8>, McpError> {
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| transport_error(e, origin))?;
        if body.len() + chunk.len() > cap {
            return Err(McpError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// 出错时的响应体只取开头一小段，读不了就算了。
async fn read_error_body(resp: reqwest::Response) -> String {
    let mut stream = resp.bytes_stream();
    let mut body = Vec::new();
    while let Some(Ok(chunk)) = stream.next().await {
        body.extend_from_slice(&chunk);
        if body.len() >= 8192 {
            break;
        }
    }
    String::from_utf8_lossy(&body).into_owned()
}

/// 错误响应体里的 JSON-RPC 错误（不管 id 是不是 null）。
fn rpc_error_in(text: &str) -> Option<RpcError> {
    let value: Value = serde_json::from_str(text.trim()).ok()?;
    let error = value.get("error")?;
    Some(RpcError {
        code: error.get("code")?.as_i64()?,
        message: error.get("message").and_then(Value::as_str).unwrap_or("").to_string(),
        data: error.get("data").cloned(),
    })
}

impl HttpLink {
    pub fn new(client: reqwest::Client, url: &str, token: Option<String>) -> Result<Self, McpError> {
        let url = reqwest::Url::parse(url.trim())
            .map_err(|_| McpError::Transport(::djg_l10n::t!("服务地址不是有效的网址。").to_string()))?;
        let origin = crate::redacted_origin(url.as_str());
        let (notes, _) = broadcast::channel(32);
        Ok(Self {
            client,
            url,
            origin,
            token: token.filter(|t| !t.trim().is_empty()),
            state: Mutex::new(State::default()),
            next_id: AtomicU64::new(1),
            notes,
        })
    }

    pub fn notes(&self) -> broadcast::Receiver<Note> {
        self.notes.subscribe()
    }

    /// 之后的每个请求都带新版的头。
    pub fn set_modern(&self, modern: bool) {
        let mut state = self.state.lock();
        state.modern = modern;
        state.version = modern.then(|| wire::MODERN.to_string());
        state.session = None;
    }

    /// 旧版握手之后：带上协商好的版本。
    pub fn set_legacy_version(&self, version: &str) {
        let mut state = self.state.lock();
        state.modern = false;
        state.version = Some(version.to_string());
    }

    pub fn has_session(&self) -> bool {
        self.state.lock().session.is_some()
    }

    fn builder(&self, body: &Value, method: Option<&str>, extra: &Extra) -> Result<reqwest::RequestBuilder, McpError> {
        let bytes =
            serde_json::to_vec(body).map_err(|e| McpError::Protocol(format!("cannot encode the request: {e}")))?;
        let mut request = self
            .client
            .post(self.url.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(bytes);
        if let Some(token) = &self.token {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| McpError::Protocol(::djg_l10n::t!("认证令牌里有不能放进 HTTP 头的字符。").to_string()))?;
            // 敏感：调试输出里不会出现它
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        let state = self.state.lock();
        if let Some(version) = &state.version {
            request = request.header("MCP-Protocol-Version", version.as_str());
        }
        if let Some(session) = &state.session {
            request = request.header("Mcp-Session-Id", session.as_str());
        }
        if state.modern {
            if let Some(method) = method {
                request = request.header("Mcp-Method", method);
            }
            if let Some(name) = &extra.name {
                request = request.header("Mcp-Name", wire::encode_header_value(name));
            }
            for (key, value) in &extra.headers {
                let (Ok(key), Ok(value)) = (HeaderName::from_bytes(key.as_bytes()), HeaderValue::from_str(value))
                else {
                    return Err(McpError::Protocol(::djg_l10n::t!("有一个参数的值放不进 HTTP 头。").to_string()));
                };
                request = request.header(key, value);
            }
        }
        Ok(request)
    }

    /// 发一个请求，等回应。丢掉这个 future 就是取消：新版靠断开回应流，旧版另外补一个取消通知。
    pub async fn request(&self, method: &str, params: Value, extra: &Extra) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = wire::request(id, method, params);
        let request =
            self.builder(&body, Some(method), extra)?.build().map_err(|e| transport_error(e, &self.origin))?;
        let mut pending = crate::netlog::begin_reqwest(crate::netlog::NetworkSource::Mcp, method, &request);
        let mut guard = CancelGuard { link: self, id, done: false };
        let outcome = async {
            let response = match self.client.execute(request).await {
                Ok(r) => r,
                Err(e) => {
                    let err = transport_error(e, &self.origin);
                    if let Some(p) = pending.take() {
                        p.finish_error(err.to_string());
                    }
                    return Err(err);
                }
            };
            if let Some(p) = pending.as_mut() {
                p.set_response_meta(response.status().as_u16(), response.headers());
            }
            self.finish(response, id, pending).await
        }
        .await;
        guard.done = true;
        outcome
    }

    /// 发一条通知（旧版的握手完成、取消）。
    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let body = wire::notification(method, params);
        let request = self
            .builder(&body, Some(method), &Extra::default())?
            .build()
            .map_err(|e| transport_error(e, &self.origin))?;
        let mut pending = crate::netlog::begin_reqwest(crate::netlog::NetworkSource::Mcp, method, &request);
        let response = match self.client.execute(request).await {
            Ok(r) => r,
            Err(e) => {
                let err = transport_error(e, &self.origin);
                if let Some(p) = pending.take() {
                    p.finish_error(err.to_string());
                }
                return Err(err);
            }
        };
        let status = response.status();
        if let Some(p) = pending.as_mut() {
            p.set_response_meta(status.as_u16(), response.headers());
        }
        if status.is_success() {
            if let Some(p) = pending.take() {
                p.finish_with_body(&[]);
            }
            return Ok(());
        }
        let www_auth = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .and_then(super::oauth::parse_www_authenticate_metadata);
        let text = read_error_body(response).await;
        if let Some(p) = pending.take() {
            p.finish_error_with_body(format!("HTTP {}", status.as_u16()), text.as_bytes());
        }
        if status.as_u16() == 401
            && let Some(meta_url) = www_auth
        {
            let hint = ::djg_l10n::t!("服务要求 OAuth 认证（元数据：{meta_url}）"; meta_url: meta_url);
            let body = if text.trim().is_empty() { hint } else { format!("{hint}\n{text}") };
            return Err(McpError::Http { status: 401, body });
        }
        Err(rpc_error_in(&text).map(McpError::Rpc).unwrap_or(McpError::Http { status: status.as_u16(), body: text }))
    }

    /// 旧版的结束：告诉服务这个会话不用了。尽力而为。
    pub async fn close_session(&self) {
        let session = self.state.lock().session.clone();
        let Some(session) = session else { return };
        let mut request = self.client.delete(self.url.clone()).header("Mcp-Session-Id", session);
        if let Some(token) = &self.token
            && let Ok(mut value) = HeaderValue::from_str(&format!("Bearer {token}"))
        {
            value.set_sensitive(true);
            request = request.header(AUTHORIZATION, value);
        }
        if let Ok(req) = request.build() {
            let mut pending = crate::netlog::begin_reqwest(crate::netlog::NetworkSource::Mcp, "close_session", &req);
            match tokio::time::timeout(std::time::Duration::from_secs(2), self.client.execute(req)).await {
                Ok(Ok(resp)) => {
                    if let Some(p) = pending.as_mut() {
                        p.set_response_meta(resp.status().as_u16(), resp.headers());
                    }
                    if let Some(p) = pending.take() {
                        p.finish_with_body(&[]);
                    }
                }
                Ok(Err(e)) => {
                    if let Some(p) = pending.take() {
                        p.finish_error(e.to_string());
                    }
                }
                Err(_) => {
                    if let Some(p) = pending.take() {
                        p.finish_error("timeout");
                    }
                }
            }
        }
    }

    async fn finish(
        &self,
        response: reqwest::Response,
        id: u64,
        mut pending: Option<crate::netlog::PendingRequest>,
    ) -> Result<Value, McpError> {
        let status = response.status();
        if !self.state.lock().modern
            && let Some(session) = response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok())
        {
            self.state.lock().session = Some(session.to_string());
        }
        if status.is_success() {
            let content_type =
                response.headers().get(CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_lowercase();
            if content_type.contains("text/event-stream") {
                return self.read_events(response, id, pending).await;
            }
            let body = match read_body(response, wire::MAX_MESSAGE_BYTES, &self.origin).await {
                Ok(b) => b,
                Err(e) => {
                    if let Some(p) = pending.take() {
                        p.finish_error(e.to_string());
                    }
                    return Err(e);
                }
            };
            if let Some(p) = pending.take() {
                p.finish_with_body(&body);
            }
            return self.pick(&String::from_utf8_lossy(&body), id);
        }
        if status.is_redirection() {
            let err = McpError::Transport(
                ::djg_l10n::t!("服务地址发生了重定向（HTTP {status}）。大结果不会跟着跳转，请直接填写最终的地址。"; status: status.as_u16()),
            );
            if let Some(p) = pending.take() {
                p.finish_error(err.to_string());
            }
            return Err(err);
        }
        let www_auth = response
            .headers()
            .get(reqwest::header::WWW_AUTHENTICATE)
            .and_then(|v| v.to_str().ok())
            .and_then(super::oauth::parse_www_authenticate_metadata);
        let text = read_error_body(response).await;
        if let Some(p) = pending.take() {
            p.finish_error_with_body(format!("HTTP {}", status.as_u16()), text.as_bytes());
        }
        if status.as_u16() == 401
            && let Some(meta_url) = www_auth
        {
            let hint = ::djg_l10n::t!("服务要求 OAuth 认证（元数据：{meta_url}）"; meta_url: meta_url);
            let body = if text.trim().is_empty() { hint } else { format!("{hint}\n{text}") };
            return Err(McpError::Http { status: 401, body });
        }
        // 认证失败按认证失败说；其余带着 JSON-RPC 错误的（新版的版本、头不匹配）原样交给上一层判断
        if !matches!(status.as_u16(), 401 | 403)
            && let Some(error) = rpc_error_in(&text)
        {
            return Err(McpError::Rpc(error));
        }
        Err(McpError::Http { status: status.as_u16(), body: text })
    }

    /// 从 JSON 回应里挑出我们那个请求的结果（旧版允许回一个数组）。
    fn pick(&self, text: &str, id: u64) -> Result<Value, McpError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(McpError::Protocol("the response has no body".to_string()));
        }
        let items: Vec<String> = if text.starts_with('[') {
            match serde_json::from_str::<Value>(text) {
                Ok(Value::Array(values)) => values.iter().map(Value::to_string).collect(),
                _ => return Err(McpError::Protocol("the response is not valid JSON".to_string())),
            }
        } else {
            vec![text.to_string()]
        };
        let mut found = None;
        for item in items {
            match wire::parse_incoming(&item) {
                Ok(Incoming::Response { id: rid, outcome }) if wire::id_number(&rid) == Some(id) => {
                    found = Some(outcome.map_err(McpError::Rpc));
                }
                Ok(Incoming::Notification { method, params }) => {
                    let _ = self.notes.send(Note { method, params });
                }
                Ok(_) => {}
                Err(reason) => {
                    // 错误回应的 id 可能是 null
                    if let Some(error) = rpc_error_in(&item) {
                        return Err(McpError::Rpc(error));
                    }
                    return Err(McpError::Protocol(reason));
                }
            }
        }
        found.unwrap_or_else(|| Err(McpError::Protocol("the response does not answer this request".to_string())))
    }

    async fn read_events(
        &self,
        response: reqwest::Response,
        id: u64,
        mut pending: Option<crate::netlog::PendingRequest>,
    ) -> Result<Value, McpError> {
        let mut parser = SseParser::default();
        let mut capture = pending.as_ref().map(|p| p.create_body_capture());
        let mut stream = response.bytes_stream();
        let mut total = 0usize;
        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(c) => c,
                Err(e) => {
                    let err = transport_error(e, &self.origin);
                    if let Some(p) = pending.take() {
                        if let Some(cap) = capture.as_ref() {
                            p.finish_error_with_body(err.to_string(), &cap.buf);
                        } else {
                            p.finish_error(err.to_string());
                        }
                    }
                    return Err(err);
                }
            };
            total += chunk.len();
            if let Some(cap) = capture.as_mut() {
                cap.push(&chunk);
            }
            if total > wire::MAX_MESSAGE_BYTES {
                let err = McpError::TooLarge;
                if let Some(p) = pending.take() {
                    if let Some(cap) = capture.as_ref() {
                        p.finish_error_with_body(err.to_string(), &cap.buf);
                    } else {
                        p.finish_error(err.to_string());
                    }
                }
                return Err(err);
            }
            for data in parser.push(&chunk) {
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                match wire::parse_incoming(data) {
                    Ok(Incoming::Response { id: rid, outcome }) if wire::id_number(&rid) == Some(id) => {
                        if let Some(p) = pending.take() {
                            let cap = capture.unwrap_or_else(|| p.create_body_capture());
                            p.finish_ok(&cap);
                        }
                        return outcome.map_err(McpError::Rpc);
                    }
                    Ok(Incoming::Notification { method, params }) => {
                        let _ = self.notes.send(Note { method, params });
                    }
                    Ok(Incoming::Request { id: rid, method }) => self.answer_request(rid, &method),
                    Ok(Incoming::Response { .. }) | Err(_) => {}
                }
            }
        }
        let err = McpError::Closed(::djg_l10n::t!("服务在给出结果之前就结束了这条响应流。").to_string());
        if let Some(p) = pending.take() {
            if let Some(cap) = capture.as_ref() {
                p.finish_error_with_body(err.to_string(), &cap.buf);
            } else {
                p.finish_error(err.to_string());
            }
        }
        Err(err)
    }

    /// 旧版的服务会在流里给客户端发请求：只回 ping，别的说不支持。尽力而为。
    fn answer_request(&self, id: Value, method: &str) {
        let reply = if method == "ping" {
            json!({ "jsonrpc": "2.0", "id": id, "result": {} })
        } else {
            wire::error_response(&id, wire::ERR_METHOD_NOT_FOUND, "method not supported by the client")
        };
        let Ok(request) = self.builder(&reply, None, &Extra::default()) else { return };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), request.send()).await;
            });
        }
    }
}

/// 请求的 future 被丢掉（超时、取消）时，旧版要补一个取消通知；新版丢掉回应流本身就是取消。
struct CancelGuard<'a> {
    link: &'a HttpLink,
    id: u64,
    done: bool,
}

impl Drop for CancelGuard<'_> {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let link = self.link;
        if link.state.lock().modern {
            return;
        }
        let body = wire::notification(
            "notifications/cancelled",
            json!({ "requestId": self.id, "reason": "the client stopped waiting" }),
        );
        let Ok(request) = link.builder(&body, None, &Extra::default()) else { return };
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), request.send()).await;
            });
        }
    }
}
