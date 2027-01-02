//! HTTP 服务路由与请求调度（基于 `hyper 1` + `hyper-util`）。
//! 支持单监听器按 `enabled_protocols` 动态热裁剪对外暴露的协议集合、
//! `X-Request-Id` 透传、请求体长度预检与超时、405 方法校验、CORS 预检与完整审计落盘。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, Instant};

use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use parking_lot::RwLock;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::billing::BillingLedger;
use crate::config::ConfigStore;
use crate::llm_http::Http;

use super::ActiveRequestGuard;
use super::audit::{GatewayAuditEvent, GatewayAuditEventKind, GatewayAuditStore};
use super::auth::{self, CallerAuth, has_proxy_forwarding_headers, is_loopback_origin};
use super::passthrough;
use super::protocol::ollama::{self, OllamaParsed};
use super::protocol::{
    self, GatewayBody, GatewayRequest, WireProtocol, catalog, error_response, estimate_request_input, full_body,
    json_response, map_llm_error, message_has_images,
};
use super::resolve;
use super::settings::GatewayProtocol;
use super::translate;

/// 单个入站 HTTP 请求体上限（32 MiB，兼容带多张截图的长对话）。
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
/// 入站请求体读取超时（防慢速连接占满资源）。
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
/// HTTP/1 请求头读取超时。
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(15);

/// 共享的网关请求处理上下文（协议集合支持运行期热更新）。
#[derive(Clone)]
pub struct RouterState {
    pub harness: djg_core::Harness,
    pub config: Arc<ConfigStore>,
    pub billing: Arc<BillingLedger>,
    pub http: Arc<Http>,
    pub audit: Arc<GatewayAuditStore>,
    pub active_requests: Arc<AtomicU64>,
    pub tx: watch::Sender<u64>,
    pub require_auth_override: Option<bool>,
    pub enabled_protocols: Arc<RwLock<Vec<GatewayProtocol>>>,
}

impl RouterState {
    pub fn snapshot_protocols(&self) -> Vec<GatewayProtocol> {
        self.enabled_protocols.read().clone()
    }

    pub fn allows_protocol(&self, proto: GatewayProtocol) -> bool {
        self.enabled_protocols.read().contains(&proto)
    }

    pub fn allows_any_v1_catalog(&self) -> bool {
        let protos = self.enabled_protocols.read();
        protos.contains(&GatewayProtocol::OpenAiChat)
            || protos.contains(&GatewayProtocol::OpenAiResponses)
            || protos.contains(&GatewayProtocol::Anthropic)
    }

    fn active_endpoints(&self) -> Vec<&'static str> {
        let protos = self.enabled_protocols.read();
        let mut eps = Vec::new();
        if protos.contains(&GatewayProtocol::OpenAiChat)
            || protos.contains(&GatewayProtocol::OpenAiResponses)
            || protos.contains(&GatewayProtocol::Anthropic)
        {
            eps.push("/v1/models");
        }
        if protos.contains(&GatewayProtocol::OpenAiChat) {
            eps.push("/v1/chat/completions");
        }
        if protos.contains(&GatewayProtocol::OpenAiResponses) {
            eps.push("/v1/responses");
        }
        if protos.contains(&GatewayProtocol::Anthropic) {
            eps.push("/v1/messages");
            eps.push("/v1/messages/count_tokens");
        }
        if protos.contains(&GatewayProtocol::Gemini) {
            eps.push("/v1beta/models");
        }
        if protos.contains(&GatewayProtocol::Ollama) {
            eps.push("/api/tags");
            eps.push("/api/show");
            eps.push("/api/version");
            eps.push("/api/chat");
            eps.push("/api/generate");
        }
        eps.push("/health");
        eps
    }
}

/// 绑定监听器并运行 HTTP 服务直至 `cancel` 被触发。
pub async fn serve_with_listener(listener: TcpListener, state: RouterState, cancel: CancellationToken) {
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                log::info!("模型 API 网关监听器已停止");
                break;
            }
            accepted = listener.accept() => {
                let (stream, remote_addr) = match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        log::warn!("模型 API 网关接收连接失败：{e}");
                        continue;
                    }
                };
                let state = state.clone();
                let conn_cancel = cancel.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        handle_request(req, remote_addr, state.clone())
                    });
                    let mut builder = auto::Builder::new(TokioExecutor::new());
                    builder.http1().timer(TokioTimer::new()).header_read_timeout(HEADER_READ_TIMEOUT);
                    let conn = builder.serve_connection(io, svc);
                    tokio::select! {
                        biased;
                        _ = conn_cancel.cancelled() => {}
                        res = conn => {
                            if let Err(e) = res {
                                log::debug!("网关连接关闭：{e}");
                            }
                        }
                    }
                });
            }
        }
    }
}

fn extract_or_new_request_id(headers: &HeaderMap) -> String {
    if let Some(val) = headers.get("x-request-id").and_then(|v| v.to_str().ok()) {
        let trimmed = val.trim();
        if !trimmed.is_empty()
            && trimmed.len() <= 64
            && trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return trimmed.to_string();
        }
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("req_{}", &id[..12])
}

fn normalize_path(raw: &str) -> &str {
    if raw.len() > 1 { raw.trim_end_matches('/') } else { raw }
}

async fn handle_request(
    req: Request<Incoming>,
    remote_addr: SocketAddr,
    state: RouterState,
) -> Result<Response<GatewayBody>, std::convert::Infallible> {
    let started = Instant::now();
    let method = req.method().clone();
    let raw_path = req.uri().path().to_string();
    let path = normalize_path(&raw_path).to_string();
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()).map(str::to_string);
    let request_id = extract_or_new_request_id(&headers);
    let remote_ip = remote_addr.ip().to_canonical();
    let via_proxy = has_proxy_forwarding_headers(&headers);
    let proto = guess_error_protocol(&path);

    let finish_headers = |mut resp: Response<GatewayBody>, authed_by_key: bool| {
        apply_cors(&mut resp, origin.as_deref(), authed_by_key);
        if let Ok(hv) = HeaderValue::from_str(&request_id) {
            resp.headers_mut().entry("x-request-id").or_insert(hv);
        }
        resp
    };

    if method == Method::OPTIONS {
        let gw = state.config.get().gateway.clone();
        let allow_preflight = gw.allow_lan || gw.require_auth_on_loopback;
        let resp = cors_preflight(origin.as_deref(), &headers, allow_preflight);
        return Ok(finish_headers(resp, false));
    }

    // 健康检查无需鉴权，方便监控与外部软件探测存活（支持 GET / HEAD）
    if path == "/health" && matches!(method, Method::GET | Method::HEAD) {
        let protos: Vec<&'static str> = state.snapshot_protocols().into_iter().map(|p| p.as_str()).collect();
        let resp = if method == Method::HEAD {
            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
                .body(full_body(Vec::new()))
                .expect("valid HEAD health response")
        } else {
            json_response(
                StatusCode::OK,
                &json!({
                    "status": "ok",
                    "name": "dajieguo",
                    "version": env!("CARGO_PKG_VERSION"),
                    "protocols": protos,
                }),
            )
        };
        state.audit.record(GatewayAuditEvent {
            id: request_id.clone(),
            kind: GatewayAuditEventKind::Catalog,
            method: method.as_str().to_string(),
            path,
            protocol: "health".to_string(),
            remote_ip: remote_ip.to_string(),
            via_proxy,
            status: 200,
            latency_ms: started.elapsed().as_millis() as u64,
            ..Default::default()
        });
        return Ok(finish_headers(resp, false));
    }

    let caller =
        match auth::authenticate(remote_ip, &headers, query.as_deref(), &state.config, state.require_auth_override) {
            Ok(c) => c,
            Err(e) => {
                let kind = if e.status == StatusCode::FORBIDDEN {
                    GatewayAuditEventKind::AccessDenied
                } else {
                    GatewayAuditEventKind::AuthDenied
                };
                state.audit.record(GatewayAuditEvent {
                    id: request_id.clone(),
                    kind,
                    method: method.as_str().to_string(),
                    path,
                    protocol: proto.short_label().to_string(),
                    remote_ip: remote_ip.to_string(),
                    via_proxy: e.via_proxy,
                    caller: e.caller_hint,
                    key_id: e.key_id,
                    status: e.status.as_u16(),
                    error_code: Some(e.code.to_string()),
                    error: Some(e.message.clone()),
                    latency_ms: started.elapsed().as_millis() as u64,
                    ..Default::default()
                });
                let resp = error_response(proto, e.status, e.code, &e.message);
                return Ok(finish_headers(resp, false));
            }
        };
    let authed_by_key = matches!(caller, CallerAuth::Key(_));

    let ctx = ReqMeta {
        request_id: request_id.clone(),
        method: method.as_str().to_string(),
        path: path.clone(),
        remote_ip: remote_ip.to_string(),
        via_proxy,
        started,
    };

    let resp = dispatch(method, &path, query.as_deref(), headers, req.into_body(), caller, state, proto, ctx).await;
    Ok(finish_headers(resp, authed_by_key))
}

struct ReqMeta {
    request_id: String,
    method: String,
    path: String,
    remote_ip: String,
    via_proxy: bool,
    started: Instant,
}

impl ReqMeta {
    fn base_event(&self, kind: GatewayAuditEventKind, proto: &str, caller: &CallerAuth) -> GatewayAuditEvent {
        GatewayAuditEvent {
            id: self.request_id.clone(),
            kind,
            method: self.method.clone(),
            path: self.path.clone(),
            protocol: proto.to_string(),
            remote_ip: self.remote_ip.clone(),
            via_proxy: self.via_proxy,
            auth_mode: caller.auth_mode().to_string(),
            caller: caller.label(),
            key_id: caller.key_id().map(str::to_string),
            ..Default::default()
        }
    }
}

fn guess_error_protocol(path: &str) -> WireProtocol {
    if path.starts_with("/v1/messages") || path.starts_with("/messages") {
        WireProtocol::Anthropic
    } else if path.starts_with("/v1/responses") || path.starts_with("/responses") {
        WireProtocol::OpenAiResponses
    } else if path.starts_with("/v1beta/") {
        WireProtocol::Gemini
    } else if path.starts_with("/api/") {
        WireProtocol::Ollama
    } else {
        WireProtocol::OpenAiChat
    }
}

fn cors_preflight(origin: Option<&str>, headers: &HeaderMap, allow_auth_cross_origin: bool) -> Response<GatewayBody> {
    let mut resp = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header("access-control-allow-methods", "GET, POST, HEAD, OPTIONS")
        .header(
            "access-control-allow-headers",
            "authorization, content-type, x-api-key, x-goog-api-key, api-key, anthropic-version, anthropic-beta, x-session-id, x-request-id",
        )
        .header("access-control-expose-headers", "x-request-id")
        .header("access-control-max-age", "86400")
        .body(full_body(Vec::new()))
        .expect("valid preflight response");
    let req_headers_has_auth =
        headers.get("access-control-request-headers").and_then(|v| v.to_str().ok()).is_some_and(|v| {
            let low = v.to_ascii_lowercase();
            low.contains("authorization")
                || low.contains("x-api-key")
                || low.contains("x-goog-api-key")
                || low.contains("api-key")
        });
    apply_cors(&mut resp, origin, allow_auth_cross_origin && req_headers_has_auth);
    resp
}

fn apply_cors(resp: &mut Response<GatewayBody>, origin: Option<&str>, authed_by_key: bool) {
    resp.headers_mut().entry("access-control-expose-headers").or_insert(HeaderValue::from_static("x-request-id"));
    let Some(origin) = origin.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    // 未持托管密钥的请求仅放行本机回环 Origin，防止任意外部网页滥用本机免密网关。
    if !(is_loopback_origin(origin) || authed_by_key) {
        return;
    }
    if let Ok(val) = HeaderValue::from_str(origin) {
        resp.headers_mut().entry(header::ACCESS_CONTROL_ALLOW_ORIGIN).or_insert(val);
        resp.headers_mut().entry(header::VARY).or_insert(HeaderValue::from_static("Origin"));
    }
}

fn protocol_disabled_response(
    state: &RouterState,
    ctx: &ReqMeta,
    caller: &CallerAuth,
    err_proto: WireProtocol,
    proto: GatewayProtocol,
) -> Response<GatewayBody> {
    let msg = ::djg_l10n::t!("当前端口未启用「{name}」协议接口。"; name: proto.label());
    let mut ev = ctx.base_event(GatewayAuditEventKind::ProtocolError, err_proto.short_label(), caller);
    ev.status = StatusCode::NOT_FOUND.as_u16();
    ev.error_code = Some("protocol_disabled".to_string());
    ev.error = Some(msg.clone());
    ev.latency_ms = ctx.started.elapsed().as_millis() as u64;
    state.audit.record(ev);
    error_response(err_proto, StatusCode::NOT_FOUND, "protocol_disabled", &msg)
}

fn method_not_allowed(
    state: &RouterState,
    ctx: &ReqMeta,
    caller: &CallerAuth,
    err_proto: WireProtocol,
    allow: &'static str,
) -> Response<GatewayBody> {
    let msg = ::djg_l10n::t!("该接口不支持 {method} 方法。"; method: ctx.method);
    let mut ev = ctx.base_event(GatewayAuditEventKind::ProtocolError, err_proto.short_label(), caller);
    ev.status = StatusCode::METHOD_NOT_ALLOWED.as_u16();
    ev.error_code = Some("method_not_allowed".to_string());
    ev.error = Some(msg.clone());
    ev.latency_ms = ctx.started.elapsed().as_millis() as u64;
    state.audit.record(ev);
    let mut resp = error_response(err_proto, StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", &msg);
    resp.headers_mut().insert(header::ALLOW, HeaderValue::from_static(allow));
    resp
}

fn record_protocol_error(
    state: &RouterState,
    ctx: &ReqMeta,
    caller: &CallerAuth,
    proto: WireProtocol,
    status: StatusCode,
    code: &'static str,
    msg: &str,
) -> Response<GatewayBody> {
    let kind = if status == StatusCode::FORBIDDEN {
        GatewayAuditEventKind::AccessDenied
    } else {
        GatewayAuditEventKind::ProtocolError
    };
    let mut ev = ctx.base_event(kind, proto.short_label(), caller);
    ev.status = status.as_u16();
    ev.error_code = Some(code.to_string());
    ev.error = Some(msg.to_string());
    ev.latency_ms = ctx.started.elapsed().as_millis() as u64;
    state.audit.record(ev);
    error_response(proto, status, code, msg)
}

fn record_catalog(state: &RouterState, ctx: &ReqMeta, caller: &CallerAuth, proto: &str, status: StatusCode) {
    let mut ev = ctx.base_event(GatewayAuditEventKind::Catalog, proto, caller);
    ev.status = status.as_u16();
    ev.latency_ms = ctx.started.elapsed().as_millis() as u64;
    state.audit.record(ev);
}

async fn read_body_limited(headers: &HeaderMap, body: Incoming) -> Result<Vec<u8>, (StatusCode, &'static str, String)> {
    // 提前拒绝超大 Content-Length，避免白白消耗内存与带宽
    if let Some(cl) = headers.get(header::CONTENT_LENGTH).and_then(|v| v.to_str().ok())
        && let Ok(len) = cl.trim().parse::<u64>()
        && len > MAX_BODY_BYTES as u64
    {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            ::djg_l10n::t!("请求体过大，超过 32 MiB 上限。").to_string(),
        ));
    }
    match tokio::time::timeout(BODY_READ_TIMEOUT, Limited::new(body, MAX_BODY_BYTES).collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes().to_vec()),
        Ok(Err(_)) => Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            ::djg_l10n::t!("请求体过大，超过 32 MiB 上限。").to_string(),
        )),
        Err(_) => Err((StatusCode::REQUEST_TIMEOUT, "request_timeout", ::djg_l10n::t!("读取请求体超时。").to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
async fn dispatch(
    method: Method,
    path: &str,
    query: Option<&str>,
    headers: HeaderMap,
    body: Incoming,
    caller: CallerAuth,
    state: RouterState,
    err_proto: WireProtocol,
    ctx: ReqMeta,
) -> Response<GatewayBody> {
    // 1) 服务信息（仅列出当前端口实际启用的协议和端点）
    if matches!(path, "/" | "/v1") {
        if method != Method::GET {
            return method_not_allowed(&state, &ctx, &caller, err_proto, "GET, OPTIONS");
        }
        record_catalog(&state, &ctx, &caller, "gateway", StatusCode::OK);
        let protos: Vec<&'static str> = state.snapshot_protocols().into_iter().map(|p| p.as_str()).collect();
        return json_response(
            StatusCode::OK,
            &json!({
                "name": "dajieguo-gateway",
                "version": env!("CARGO_PKG_VERSION"),
                "protocols": protos,
                "endpoints": state.active_endpoints(),
            }),
        );
    }

    // 2) OpenAI / Anthropic 模型目录
    if matches!(path, "/v1/models" | "/models") {
        if method != Method::GET {
            return method_not_allowed(&state, &ctx, &caller, WireProtocol::OpenAiChat, "GET, OPTIONS");
        }
        if !state.allows_any_v1_catalog() {
            return protocol_disabled_response(
                &state,
                &ctx,
                &caller,
                WireProtocol::OpenAiChat,
                GatewayProtocol::OpenAiChat,
            );
        }
        let models = catalog::build_catalog(&state.harness, &state.config, &caller);
        record_catalog(&state, &ctx, &caller, "openai", StatusCode::OK);
        return json_response(StatusCode::OK, &catalog::openai_models_list(&models));
    }
    if let Some(id) = path.strip_prefix("/v1/models/").filter(|s| !s.is_empty()) {
        if method != Method::GET {
            return method_not_allowed(&state, &ctx, &caller, WireProtocol::OpenAiChat, "GET, OPTIONS");
        }
        if !state.allows_any_v1_catalog() {
            return protocol_disabled_response(
                &state,
                &ctx,
                &caller,
                WireProtocol::OpenAiChat,
                GatewayProtocol::OpenAiChat,
            );
        }
        let decoded = pct_decode_path(id);
        let models = catalog::build_catalog(&state.harness, &state.config, &caller);
        return match models.iter().find(|m| m.id == decoded) {
            Some(m) => {
                record_catalog(&state, &ctx, &caller, "openai", StatusCode::OK);
                json_response(StatusCode::OK, &catalog::openai_model_json(m))
            }
            None => record_protocol_error(
                &state,
                &ctx,
                &caller,
                WireProtocol::OpenAiChat,
                StatusCode::NOT_FOUND,
                "model_not_found",
                &::djg_l10n::t!("找不到模型「{id}」。"; id: decoded),
            ),
        };
    }

    // 3) Gemini 模型目录
    if path == "/v1beta/models" {
        if method != Method::GET {
            return method_not_allowed(&state, &ctx, &caller, WireProtocol::Gemini, "GET, OPTIONS");
        }
        if !state.allows_protocol(GatewayProtocol::Gemini) {
            return protocol_disabled_response(&state, &ctx, &caller, WireProtocol::Gemini, GatewayProtocol::Gemini);
        }
        let models = catalog::build_catalog(&state.harness, &state.config, &caller);
        record_catalog(&state, &ctx, &caller, "gemini", StatusCode::OK);
        return json_response(StatusCode::OK, &catalog::gemini_models_list(&models));
    }

    // 4) Ollama 协议（目录 + 完整对话 `/api/chat` 与 `/api/generate`）
    if path.starts_with("/api/") {
        if !state.allows_protocol(GatewayProtocol::Ollama) {
            return protocol_disabled_response(&state, &ctx, &caller, WireProtocol::Ollama, GatewayProtocol::Ollama);
        }
        if path == "/api/version" {
            if method != Method::GET {
                return method_not_allowed(&state, &ctx, &caller, WireProtocol::Ollama, "GET, OPTIONS");
            }
            record_catalog(&state, &ctx, &caller, "ollama", StatusCode::OK);
            return json_response(StatusCode::OK, &catalog::ollama_version());
        }
        if path == "/api/tags" {
            if method != Method::GET {
                return method_not_allowed(&state, &ctx, &caller, WireProtocol::Ollama, "GET, OPTIONS");
            }
            let models = catalog::build_catalog(&state.harness, &state.config, &caller);
            record_catalog(&state, &ctx, &caller, "ollama", StatusCode::OK);
            return json_response(StatusCode::OK, &catalog::ollama_tags(&models));
        }
        if path == "/api/show" {
            if method != Method::POST {
                return method_not_allowed(&state, &ctx, &caller, WireProtocol::Ollama, "POST, OPTIONS");
            }
            let raw = match read_body_limited(&headers, body).await {
                Ok(b) => b,
                Err((st, code, m)) => {
                    return record_protocol_error(&state, &ctx, &caller, WireProtocol::Ollama, st, code, &m);
                }
            };
            let name = serde_json::from_slice::<Value>(&raw)
                .ok()
                .and_then(|v| v.get("name").or_else(|| v.get("model")).and_then(Value::as_str).map(str::to_string))
                .unwrap_or_default();
            let models = catalog::build_catalog(&state.harness, &state.config, &caller);
            return match models.iter().find(|m| m.id == name) {
                Some(m) => {
                    record_catalog(&state, &ctx, &caller, "ollama", StatusCode::OK);
                    json_response(StatusCode::OK, &catalog::ollama_show(m))
                }
                None => record_protocol_error(
                    &state,
                    &ctx,
                    &caller,
                    WireProtocol::Ollama,
                    StatusCode::NOT_FOUND,
                    "model_not_found",
                    &::djg_l10n::t!("找不到模型「{name}」。"; name: name),
                ),
            };
        }
        if matches!(path, "/api/chat" | "/api/generate") {
            if method != Method::POST {
                return method_not_allowed(&state, &ctx, &caller, WireProtocol::Ollama, "POST, OPTIONS");
            }
            let generate = path == "/api/generate";
            return handle_ollama(generate, body, headers, caller, state, ctx).await;
        }
    }

    // 5) Anthropic Token 计数与对话
    if matches!(path, "/v1/messages/count_tokens" | "/messages/count_tokens") {
        if method != Method::POST {
            return method_not_allowed(&state, &ctx, &caller, WireProtocol::Anthropic, "POST, OPTIONS");
        }
        if !state.allows_protocol(GatewayProtocol::Anthropic) {
            return protocol_disabled_response(
                &state,
                &ctx,
                &caller,
                WireProtocol::Anthropic,
                GatewayProtocol::Anthropic,
            );
        }
        let raw = match read_body_limited(&headers, body).await {
            Ok(b) => b,
            Err((st, code, m)) => {
                return record_protocol_error(&state, &ctx, &caller, WireProtocol::Anthropic, st, code, &m);
            }
        };
        let req = match protocol::parse_request(WireProtocol::Anthropic, &raw) {
            Ok(r) => r,
            Err(m) => {
                return record_protocol_error(
                    &state,
                    &ctx,
                    &caller,
                    WireProtocol::Anthropic,
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    &m,
                );
            }
        };
        let tokens = estimate_request_input(&req.llm);
        record_catalog(&state, &ctx, &caller, "anthropic", StatusCode::OK);
        return json_response(StatusCode::OK, &json!({ "input_tokens": tokens }));
    }
    if matches!(path, "/v1/messages" | "/messages") {
        if method != Method::POST {
            return method_not_allowed(&state, &ctx, &caller, WireProtocol::Anthropic, "POST, OPTIONS");
        }
        if !state.allows_protocol(GatewayProtocol::Anthropic) {
            return protocol_disabled_response(
                &state,
                &ctx,
                &caller,
                WireProtocol::Anthropic,
                GatewayProtocol::Anthropic,
            );
        }
        return handle_inference(WireProtocol::Anthropic, body, headers, caller, state, None, ctx).await;
    }

    // 6) OpenAI Chat / Responses 对话推理
    if matches!(path, "/v1/chat/completions" | "/chat/completions") {
        if method != Method::POST {
            return method_not_allowed(&state, &ctx, &caller, WireProtocol::OpenAiChat, "POST, OPTIONS");
        }
        if !state.allows_protocol(GatewayProtocol::OpenAiChat) {
            return protocol_disabled_response(
                &state,
                &ctx,
                &caller,
                WireProtocol::OpenAiChat,
                GatewayProtocol::OpenAiChat,
            );
        }
        return handle_inference(WireProtocol::OpenAiChat, body, headers, caller, state, None, ctx).await;
    }
    if matches!(path, "/v1/responses" | "/responses") {
        if method != Method::POST {
            return method_not_allowed(&state, &ctx, &caller, WireProtocol::OpenAiResponses, "POST, OPTIONS");
        }
        if !state.allows_protocol(GatewayProtocol::OpenAiResponses) {
            return protocol_disabled_response(
                &state,
                &ctx,
                &caller,
                WireProtocol::OpenAiResponses,
                GatewayProtocol::OpenAiResponses,
            );
        }
        return handle_inference(WireProtocol::OpenAiResponses, body, headers, caller, state, None, ctx).await;
    }

    // 7) Google Gemini: /v1beta/models/{model}:{method}
    if let Some(call) = path.strip_prefix("/v1beta/models/")
        && let Some((raw_model, gm)) = call.rsplit_once(':')
    {
        if method != Method::POST {
            return method_not_allowed(&state, &ctx, &caller, WireProtocol::Gemini, "POST, OPTIONS");
        }
        if !state.allows_protocol(GatewayProtocol::Gemini) {
            return protocol_disabled_response(&state, &ctx, &caller, WireProtocol::Gemini, GatewayProtocol::Gemini);
        }
        let model_name = pct_decode_path(raw_model);
        if gm == "countTokens" {
            let raw = match read_body_limited(&headers, body).await {
                Ok(b) => b,
                Err((st, code, m)) => {
                    return record_protocol_error(&state, &ctx, &caller, WireProtocol::Gemini, st, code, &m);
                }
            };
            let req = match protocol::gemini::parse_with_model(&raw, &model_name, false) {
                Ok(r) => r,
                Err(m) => {
                    return record_protocol_error(
                        &state,
                        &ctx,
                        &caller,
                        WireProtocol::Gemini,
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        &m,
                    );
                }
            };
            let tokens = estimate_request_input(&req.llm);
            record_catalog(&state, &ctx, &caller, "gemini", StatusCode::OK);
            return json_response(StatusCode::OK, &json!({ "totalTokens": tokens }));
        }
        if matches!(gm, "generateContent" | "streamGenerateContent") {
            let is_stream =
                gm == "streamGenerateContent" || query.is_some_and(|q| q.split('&').any(|p| p == "alt=sse"));
            return handle_inference(
                WireProtocol::Gemini,
                body,
                headers,
                caller,
                state,
                Some((model_name, gm.to_string(), is_stream)),
                ctx,
            )
            .await;
        }
    }

    record_protocol_error(
        &state,
        &ctx,
        &caller,
        err_proto,
        StatusCode::NOT_FOUND,
        "not_found",
        &::djg_l10n::t!("不支持的接口路径：{path}"; path: path),
    )
}

async fn handle_ollama(
    generate: bool,
    body: Incoming,
    headers: HeaderMap,
    caller: CallerAuth,
    state: RouterState,
    ctx: ReqMeta,
) -> Response<GatewayBody> {
    let raw_body = match read_body_limited(&headers, body).await {
        Ok(b) => b,
        Err((st, code, m)) => return record_protocol_error(&state, &ctx, &caller, WireProtocol::Ollama, st, code, &m),
    };
    let parsed = match ollama::parse_request(&raw_body, generate) {
        Ok(p) => p,
        Err(m) => {
            return record_protocol_error(
                &state,
                &ctx,
                &caller,
                WireProtocol::Ollama,
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &m,
            );
        }
    };
    match parsed {
        OllamaParsed::Warmup { model, stream } => {
            match resolve::resolve_candidates(&model, &caller, 0, None, &state.harness, &state.config) {
                Ok(resolved) => {
                    let mut ev = ctx.base_event(GatewayAuditEventKind::Request, "ollama", &caller);
                    ev.requested_model = model.clone();
                    ev.routed_model = resolved.canonical;
                    ev.stream = stream;
                    ev.status = 200;
                    ev.latency_ms = ctx.started.elapsed().as_millis() as u64;
                    state.audit.record(ev);
                    ollama::warmup_response(&model, generate, stream)
                }
                Err(e) => {
                    record_protocol_error(&state, &ctx, &caller, WireProtocol::Ollama, e.status, e.code, &e.message)
                }
            }
        }
        OllamaParsed::Chat(req) => {
            run_inference(WireProtocol::Ollama, raw_body, req, headers, caller, state, None, ctx).await
        }
    }
}

async fn handle_inference(
    proto: WireProtocol,
    body: Incoming,
    headers: HeaderMap,
    caller: CallerAuth,
    state: RouterState,
    gemini_info: Option<(String, String, bool)>,
    ctx: ReqMeta,
) -> Response<GatewayBody> {
    let raw_body = match read_body_limited(&headers, body).await {
        Ok(b) => b,
        Err((st, code, m)) => return record_protocol_error(&state, &ctx, &caller, proto, st, code, &m),
    };

    let parsed = match (&gemini_info, proto) {
        (Some((model_name, _, is_stream)), WireProtocol::Gemini) => {
            protocol::gemini::parse_with_model(&raw_body, model_name, *is_stream)
        }
        _ => protocol::parse_request(proto, &raw_body),
    };
    let req = match parsed {
        Ok(r) => r,
        Err(m) => {
            return record_protocol_error(&state, &ctx, &caller, proto, StatusCode::BAD_REQUEST, "invalid_request", &m);
        }
    };
    if req.llm.messages.is_empty() && req.llm.system.trim().is_empty() {
        return record_protocol_error(
            &state,
            &ctx,
            &caller,
            proto,
            StatusCode::BAD_REQUEST,
            "invalid_request",
            ::djg_l10n::t!("请求消息列表不能为空。"),
        );
    }

    run_inference(proto, raw_body, req, headers, caller, state, gemini_info, ctx).await
}

#[allow(clippy::too_many_arguments)]
async fn run_inference(
    proto: WireProtocol,
    raw_body: Vec<u8>,
    req: GatewayRequest,
    headers: HeaderMap,
    caller: CallerAuth,
    state: RouterState,
    gemini_info: Option<(String, String, bool)>,
    ctx: ReqMeta,
) -> Response<GatewayBody> {
    let session_hint = headers
        .get("x-session-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .or_else(|| req.client_session_hint.clone())
        .map(|s| format!("gw:{}:{s}", caller.key_id().unwrap_or("local")));

    let estimated_input = estimate_request_input(&req.llm);
    let has_images = message_has_images(&req.llm.messages);

    let resolved = match resolve::resolve_candidates(
        &req.model,
        &caller,
        estimated_input,
        session_hint.as_deref(),
        &state.harness,
        &state.config,
    ) {
        Ok(r) => r,
        Err(e) => {
            let mut ev = ctx.base_event(
                if e.status == StatusCode::FORBIDDEN {
                    GatewayAuditEventKind::AccessDenied
                } else {
                    GatewayAuditEventKind::ProtocolError
                },
                proto.short_label(),
                &caller,
            );
            ev.requested_model = req.model.clone();
            ev.stream = req.stream;
            ev.status = e.status.as_u16();
            ev.error_code = Some(e.code.to_string());
            ev.error = Some(e.message.clone());
            ev.latency_ms = ctx.started.elapsed().as_millis() as u64;
            state.audit.record(ev);
            return error_response(proto, e.status, e.code, &e.message);
        }
    };

    let mut permit = Some(state.harness.acquire_request_permit().await);
    let mut active = Some(ActiveRequestGuard::acquire(state.active_requests.clone(), state.tx.clone()));

    let privacy = state.harness.settings().privacy;
    let mut last_err: Option<djg_core::LlmError> = None;
    let mut attempt: u32 = 0;

    let mut base_event = ctx.base_event(GatewayAuditEventKind::Request, proto.short_label(), &caller);
    base_event.requested_model = req.model.clone();
    base_event.routed_model = resolved.canonical.clone();
    base_event.group_id = resolved.group_id.clone();
    base_event.stream = req.stream;

    for (model_ref, effort_override) in &resolved.candidates {
        let Some(base_provider) = state.harness.provider(&model_ref.provider) else {
            continue;
        };
        let keys = state.harness.ordered_provider_keys(session_hint.as_deref(), &base_provider);
        let redact_active = privacy.enabled && !(privacy.skip_local && base_provider.local);
        let can_passthrough =
            proto != WireProtocol::Ollama && proto.as_str() == base_provider.protocol && !redact_active;

        for (picked_key, key_hkey) in keys {
            attempt = attempt.saturating_add(1);
            let mut provider = base_provider.clone();
            if picked_key.is_some() {
                provider.api_key = picked_key;
            }
            let p = permit.take().expect("permit held across retries");
            let a = active.take().expect("active guard held across retries");

            if can_passthrough {
                let gm = gemini_info.as_ref().map(|(_, m, _)| m.as_str());
                match passthrough::send_passthrough(
                    &state.http,
                    &state.harness,
                    state.billing.as_ref(),
                    proto,
                    &provider,
                    model_ref,
                    &raw_body,
                    &headers,
                    req.stream,
                    gm,
                    estimated_input,
                    has_images,
                    attempt,
                    key_hkey.as_deref(),
                    state.audit.clone(),
                    base_event.clone(),
                    ctx.started,
                    p,
                    a,
                )
                .await
                {
                    Ok(ok) => {
                        stick_success(
                            &state.harness,
                            session_hint.as_deref(),
                            resolved.group_id.as_deref(),
                            &provider.id,
                            model_ref,
                            key_hkey.as_deref(),
                        );
                        return ok.response;
                    }
                    Err(pe) => {
                        permit = Some(pe.permit);
                        active = Some(pe.active);
                        last_err = Some(pe.err);
                        if !pe.retryable {
                            let err = last_err.unwrap();
                            let (st, code, msg) = map_llm_error(&err);
                            let mut ev = base_event;
                            ev.routed_model = model_ref.label();
                            ev.provider = provider.id;
                            ev.passthrough = true;
                            ev.attempts = attempt;
                            ev.status = st.as_u16();
                            ev.error_code = Some(code.to_string());
                            ev.error = Some(msg.clone());
                            ev.latency_ms = ctx.started.elapsed().as_millis() as u64;
                            state.audit.record(ev);
                            return error_response(proto, st, code, &msg);
                        }
                    }
                }
            } else {
                match translate::send_translated(
                    &state.harness,
                    state.billing.as_ref(),
                    proto,
                    &provider,
                    model_ref,
                    *effort_override,
                    &req,
                    attempt,
                    key_hkey.as_deref(),
                    state.audit.clone(),
                    base_event.clone(),
                    ctx.started,
                    p,
                    a,
                )
                .await
                {
                    Ok(resp) => {
                        stick_success(
                            &state.harness,
                            session_hint.as_deref(),
                            resolved.group_id.as_deref(),
                            &provider.id,
                            model_ref,
                            key_hkey.as_deref(),
                        );
                        return resp;
                    }
                    Err(te) => {
                        permit = Some(te.permit);
                        active = Some(te.active);
                        last_err = Some(te.err);
                        if !te.retryable {
                            let err = last_err.unwrap();
                            let (st, code, msg) = map_llm_error(&err);
                            let mut ev = base_event;
                            ev.kind = if st == StatusCode::FORBIDDEN {
                                GatewayAuditEventKind::AccessDenied
                            } else {
                                GatewayAuditEventKind::Request
                            };
                            ev.routed_model = model_ref.label();
                            ev.provider = provider.id;
                            ev.passthrough = false;
                            ev.attempts = attempt;
                            ev.status = st.as_u16();
                            ev.error_code = Some(code.to_string());
                            ev.error = Some(msg.clone());
                            ev.latency_ms = ctx.started.elapsed().as_millis() as u64;
                            state.audit.record(ev);
                            return error_response(proto, st, code, &msg);
                        }
                    }
                }
            }
        }
    }

    let err = last_err
        .unwrap_or_else(|| djg_core::LlmError::Config(::djg_l10n::t!("没有可用的上游模型或密钥。").to_string()));
    let (st, code, msg) = map_llm_error(&err);
    base_event.attempts = attempt;
    base_event.status = st.as_u16();
    base_event.error_code = Some(code.to_string());
    base_event.error = Some(msg.clone());
    base_event.latency_ms = ctx.started.elapsed().as_millis() as u64;
    state.audit.record(base_event);
    error_response(proto, st, code, &msg)
}

fn stick_success(
    harness: &djg_core::Harness,
    session_hint: Option<&str>,
    group_id: Option<&str>,
    provider_id: &str,
    model_ref: &djg_core::ModelRef,
    key_health_id: Option<&str>,
) {
    let Some(sid) = session_hint else { return };
    if let Some(gid) = group_id {
        harness.health().stick(&format!("{sid}|group/{gid}"), &model_ref.label());
    }
    if let Some(kh) = key_health_id {
        harness.health().stick(&format!("{sid}|key/{provider_id}"), kh);
    }
}

fn pct_decode_path(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
