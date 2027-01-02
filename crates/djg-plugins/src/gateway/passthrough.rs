//! 同协议无损透传：当入站协议与目标服务商协议一致且未开启隐私脱敏时，
//! 直接转发原始 JSON 请求体并流式回传上游响应（同时被动嗅探用量、记账、计速、
//! 审计记录、空闲超时保护与客户端断开结算）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use chrono::Utc;
use djg_core::billing::{LedgerError, ModelRequestRecord, RequestLedger, RequestPlan, RequestPurpose};
use djg_core::harness::RequestPermit;
use djg_core::{Harness, LlmError, ModelRef, ProviderConfig, Usage};
use futures::StreamExt as _;
use http::{HeaderMap, Response, StatusCode, header};
use serde_json::Value;

use crate::llm_http::{Http, classify, error_message, retry_after, with_model_headers};
use crate::netlog::{NetworkSource, PendingRequest};

use super::audit::{GatewayAuditEvent, GatewayAuditStore};
use super::protocol::{GatewayBody, UsageSniffer, WireProtocol, full_body, stream_body};
use super::{ActiveRequestGuard, StreamFinalizeGuard};

const ANTHROPIC_API_VERSION: &str = "2023-06-01";

/// 透传失败结果：携带回并发许可与活跃守卫，便于上层无间隙故障转移。
pub(crate) struct PassthroughError {
    pub err: LlmError,
    pub retryable: bool,
    pub permit: RequestPermit,
    pub active: ActiveRequestGuard,
}

/// 透传成功结果。
pub struct PassthroughOk {
    pub response: Response<GatewayBody>,
    pub model: ModelRef,
}

fn pct_encode_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn upstream_url(proto: WireProtocol, base: &str, model: &str, stream: bool, gemini_method: Option<&str>) -> String {
    let b = base.trim().trim_end_matches('/');
    match proto {
        WireProtocol::OpenAiChat => format!("{b}/chat/completions"),
        WireProtocol::OpenAiResponses => format!("{b}/responses"),
        WireProtocol::Anthropic => {
            if b.ends_with("/v1") {
                format!("{b}/messages")
            } else {
                format!("{b}/v1/messages")
            }
        }
        WireProtocol::Gemini => {
            let bare = model.strip_prefix("models/").unwrap_or(model);
            let method = gemini_method.unwrap_or(if stream { "streamGenerateContent" } else { "generateContent" });
            let query = if method == "streamGenerateContent" { "?alt=sse" } else { "" };
            format!("{b}/models/{}:{method}{query}", pct_encode_segment(bare))
        }
        WireProtocol::Ollama => unreachable!("ollama always routes through translate"),
    }
}

/// 将 JSON 请求体里的 `model` 字段替换为上游真实模型名（保留其他全部未知字段）。
fn rewrite_model_field(proto: WireProtocol, raw_body: &[u8], upstream_model: &str) -> Vec<u8> {
    if matches!(proto, WireProtocol::Gemini) {
        return raw_body.to_vec();
    }
    let Ok(mut v) = serde_json::from_slice::<Value>(raw_body) else {
        return raw_body.to_vec();
    };
    if let Some(obj) = v.as_object_mut() {
        let bare = upstream_model.strip_prefix("models/").unwrap_or(upstream_model);
        obj.insert("model".to_string(), Value::String(bare.to_string()));
        if let Ok(encoded) = serde_json::to_vec(&v) {
            return encoded;
        }
    }
    raw_body.to_vec()
}

/// 过滤调用方的 `anthropic-beta` 请求头：去掉 `oauth-*`（属于客户端自有登录态），避免污染上游密钥请求。
fn safe_anthropic_betas(headers: &HeaderMap) -> Option<String> {
    let vals: Vec<&str> = headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .map(str::trim)
        .filter(|tok| !tok.is_empty() && !tok.to_ascii_lowercase().starts_with("oauth-"))
        .collect();
    if vals.is_empty() { None } else { Some(vals.join(",")) }
}

fn attach_upstream_auth(
    mut rb: reqwest::RequestBuilder,
    proto: WireProtocol,
    provider: &ProviderConfig,
    model_id: &str,
    caller_headers: &HeaderMap,
) -> reqwest::RequestBuilder {
    match proto {
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses => {
            if let Some(key) = &provider.api_key {
                rb = rb.bearer_auth(key);
            }
        }
        WireProtocol::Anthropic => {
            let ver = caller_headers
                .get("anthropic-version")
                .and_then(|v| v.to_str().ok())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(ANTHROPIC_API_VERSION);
            rb = rb.header("anthropic-version", ver);
            if let Some(betas) = safe_anthropic_betas(caller_headers) {
                rb = rb.header("anthropic-beta", betas);
            }
            if let Some(key) = &provider.api_key {
                rb = rb.header("x-api-key", key.as_str());
                // 部分兼容入口（如某些国内中继）仅读取 Bearer
                if !crate::llm_http::host_of(&provider.base_url).ends_with("anthropic.com") {
                    rb = rb.bearer_auth(key);
                }
            }
        }
        WireProtocol::Gemini => {
            if let Some(key) = &provider.api_key {
                rb = rb.header("x-goog-api-key", key.as_str());
            }
        }
        WireProtocol::Ollama => {}
    }
    with_model_headers(rb, provider, Some(model_id))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_passthrough(
    http: &Http,
    harness: &Harness,
    ledger: &dyn RequestLedger,
    proto: WireProtocol,
    provider: &ProviderConfig,
    model_ref: &ModelRef,
    raw_body: &[u8],
    caller_headers: &HeaderMap,
    stream: bool,
    gemini_method: Option<&str>,
    estimated_input: u64,
    has_images: bool,
    attempt: u32,
    key_health_id: Option<&str>,
    audit: Arc<GatewayAuditStore>,
    mut event: GatewayAuditEvent,
    started: Instant,
    permit: RequestPermit,
    active: ActiveRequestGuard,
) -> Result<PassthroughOk, PassthroughError> {
    let (_, base) = match http.prepare(provider) {
        Ok(pair) => pair,
        Err(err) => return Err(PassthroughError { err, retryable: false, permit, active }),
    };
    let url = upstream_url(proto, &base, &model_ref.model, stream, gemini_method);
    let body = rewrite_model_field(proto, raw_body, &model_ref.model);

    event.routed_model = model_ref.label();
    event.provider = provider.id.clone();
    event.passthrough = true;
    event.stream = stream;
    event.attempts = attempt;

    let plan = RequestPlan {
        record: ModelRequestRecord {
            id: djg_core::new_id(),
            model: model_ref.clone(),
            recipient: djg_core::model_recipient_for(provider),
            purpose: RequestPurpose::Gateway,
            attempt,
            started_at: Utc::now(),
            session_id: None,
            root_session_id: None,
            run_id: None,
            task_id: None,
            group_id: event.group_id.clone(),
            comparison_id: None,
            workspace: None,
        },
        estimated_input,
        output_limit: None,
        has_images,
    };
    let grant = match ledger.begin(plan) {
        Ok(g) => g,
        Err(e) => {
            let err = match e {
                LedgerError::Refused(m) => LlmError::Budget(m),
                LedgerError::Unavailable(m) => LlmError::Config(m),
            };
            return Err(PassthroughError { err, retryable: false, permit, active });
        }
    };
    let receipt = grant.receipt;
    if let Err(e) = receipt.dispatched() {
        return Err(PassthroughError {
            err: LlmError::Config(::djg_l10n::t!("本地记账异常：{e}"; e: e)),
            retryable: false,
            permit,
            active,
        });
    }

    let client = match http.client() {
        Ok(c) => c,
        Err(err) => {
            receipt.release(&err.to_string());
            return Err(PassthroughError { err, retryable: false, permit, active });
        }
    };
    let mut rb = client.post(&url).header(header::CONTENT_TYPE, "application/json").body(body);
    if stream {
        rb = rb.header(header::ACCEPT, "text/event-stream");
    }
    rb = attach_upstream_auth(rb, proto, provider, &model_ref.model, caller_headers);

    let request = match rb.build() {
        Ok(r) => r,
        Err(e) => {
            let err = crate::llm_http::map_send_error(e, provider);
            receipt.release(&err.to_string());
            return Err(PassthroughError { err, retryable: false, permit, active });
        }
    };
    let mut pending: Option<PendingRequest> = crate::netlog::begin_reqwest(
        NetworkSource::Gateway,
        format!("{} / {}", provider.name, model_ref.model),
        &request,
    );

    let first_timeout = Duration::from_secs(harness.settings().first_response_timeout_secs.clamp(5, 86400));
    let resp = match tokio::time::timeout(first_timeout, client.execute(request)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            let err = crate::llm_http::map_send_error(e, provider);
            if let Some(p) = pending.take() {
                p.finish_error(err.to_string());
            }
            receipt.record_failure();
            receipt.finish(None, false);
            mark_health_failed(harness, model_ref, key_health_id, err.to_string());
            return Err(PassthroughError { err, retryable: true, permit, active });
        }
        Err(_) => {
            let err = LlmError::IdleTimeout;
            if let Some(p) = pending.take() {
                p.finish_error(err.to_string());
            }
            receipt.record_failure();
            receipt.finish(None, false);
            mark_health_failed(harness, model_ref, key_health_id, err.to_string());
            return Err(PassthroughError { err, retryable: true, permit, active });
        }
    };

    let status = resp.status();
    if let Some(p) = pending.as_mut() {
        p.set_response_meta(status.as_u16(), resp.headers());
    }

    if !status.is_success() {
        let delay = retry_after(&resp);
        let bytes = tokio::time::timeout(Duration::from_secs(30), resp.bytes())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        if let Some(p) = pending.take() {
            p.finish_error_with_body(format!("HTTP {}", status.as_u16()), &bytes);
        }
        let msg = error_message(&String::from_utf8_lossy(&bytes));
        let err = classify(status.as_u16(), msg, delay);
        receipt.record_failure();
        if matches!(
            err,
            LlmError::Auth(_) | LlmError::RateLimit { .. } | LlmError::BadRequest { .. } | LlmError::ContextOverflow(_)
        ) {
            receipt.release(&err.to_string());
        } else {
            receipt.finish(None, false);
        }
        let retryable = matches!(
            err,
            LlmError::Auth(_) | LlmError::RateLimit { .. } | LlmError::Server { .. } | LlmError::Network(_)
        );
        if retryable {
            mark_health_failed(harness, model_ref, key_health_id, err.to_string());
        }
        return Err(PassthroughError { err, retryable, permit, active });
    }

    harness.health().mark_success(&model_ref.label());
    if let Some(kh) = key_health_id {
        harness.health().mark_success(kh);
    }

    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or(if stream { "text/event-stream; charset=utf-8" } else { "application/json; charset=utf-8" })
        .to_string();
    let is_sse = stream || content_type.contains("text/event-stream");

    if !is_sse {
        let read_timeout = first_timeout.max(Duration::from_secs(120));
        let bytes = match tokio::time::timeout(read_timeout, resp.bytes()).await {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => {
                let err = LlmError::Network(e.to_string());
                if let Some(p) = pending.take() {
                    p.finish_error(err.to_string());
                }
                receipt.record_failure();
                receipt.finish(None, false);
                return Err(PassthroughError { err, retryable: false, permit, active });
            }
            Err(_) => {
                let err = LlmError::IdleTimeout;
                if let Some(p) = pending.take() {
                    p.finish_error(err.to_string());
                }
                receipt.record_failure();
                receipt.finish(None, false);
                return Err(PassthroughError { err, retryable: false, permit, active });
            }
        };
        let mut sniffer = UsageSniffer::new(proto);
        sniffer.feed_json(&bytes);
        let usage = sniffer.usage;
        let guard = StreamFinalizeGuard {
            _permit: Some(permit),
            _active: Some(active),
            receipt: Some(receipt),
            pending,
            audit,
            event,
            usage,
            ttft_ms: None,
            started,
            netlog_buf: bytes[..bytes.len().min(128 * 1024)].to_vec(),
            finalized: false,
        };
        guard.finish(status.as_u16(), None, None, true);
        let response = Response::builder()
            .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK))
            .header(header::CONTENT_TYPE, content_type)
            .body(full_body(bytes))
            .expect("valid passthrough json response");
        return Ok(PassthroughOk { response, model: model_ref.clone() });
    }

    let idle_timeout = Duration::from_secs(harness.settings().first_response_timeout_secs.clamp(30, 86400));
    let mut raw_stream = resp.bytes_stream();
    let health = harness.health().clone();
    let hkey = model_ref.label();
    let status_u16 = status.as_u16();
    let mut guard = StreamFinalizeGuard {
        _permit: Some(permit),
        _active: Some(active),
        receipt: Some(receipt),
        pending,
        audit,
        event,
        usage: Usage::default(),
        ttft_ms: None,
        started,
        netlog_buf: Vec::new(),
        finalized: false,
    };

    let sse_stream = async_stream::stream! {
        let mut sniffer = UsageSniffer::new(proto);
        let mut first_byte: Option<Instant> = None;
        let mut saw_error: Option<(&'static str, String)> = None;
        loop {
            match tokio::time::timeout(idle_timeout, raw_stream.next()).await {
                Ok(Some(Ok(bytes))) => {
                    if first_byte.is_none() && !bytes.is_empty() {
                        let now = Instant::now();
                        first_byte = Some(now);
                        guard.ttft_ms = Some(now.saturating_duration_since(started).as_millis() as u64);
                    }
                    sniffer.feed_sse(&bytes);
                    if guard.pending.is_some() && guard.netlog_buf.len() < 128 * 1024 {
                        let room = 128 * 1024 - guard.netlog_buf.len();
                        guard.netlog_buf.extend_from_slice(&bytes[..bytes.len().min(room)]);
                    }
                    yield Ok::<Bytes, std::io::Error>(bytes);
                }
                Ok(Some(Err(e))) => {
                    saw_error = Some(("stream_error", e.to_string()));
                    yield Err(std::io::Error::other(e.to_string()));
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    let msg = ::djg_l10n::t!("上游流式响应超时。").to_string();
                    saw_error = Some(("stream_idle_timeout", msg.clone()));
                    yield Err(std::io::Error::new(std::io::ErrorKind::TimedOut, msg));
                    break;
                }
            }
        }
        sniffer.finish_sse();
        guard.usage = sniffer.usage;
        let complete = saw_error.is_none();
        if complete && let Some(fb) = first_byte {
            let ttft_ms = fb.saturating_duration_since(started).as_secs_f64() * 1000.0;
            let gen_secs = Instant::now().saturating_duration_since(fb).as_secs_f64();
            if guard.usage.output_tokens > 0 && gen_secs >= 0.3 {
                health.record_speed(&hkey, ttft_ms, guard.usage.output_tokens as f64 / gen_secs);
            }
        }
        match saw_error {
            Some(("stream_idle_timeout", msg)) => guard.finish(504, Some("stream_idle_timeout"), Some(msg), false),
            Some((code, msg)) => guard.finish(502, Some(code), Some(msg), false),
            None => guard.finish(status_u16, None, None, true),
        }
    };

    let response = Response::builder()
        .status(StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK))
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(stream_body(sse_stream))
        .expect("valid passthrough sse response");
    Ok(PassthroughOk { response, model: model_ref.clone() })
}

fn mark_health_failed(harness: &Harness, model: &ModelRef, key_health_id: Option<&str>, reason: String) {
    if let Some(kh) = key_health_id {
        harness.health().mark_failed(kh, reason.clone());
    }
    harness.health().mark_failed(&model.label(), reason);
}
