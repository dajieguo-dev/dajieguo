//! 跨协议转换与隐私脱敏转发：当入站协议与上游服务商协议不同，或开启了隐私脱敏时，
//! 经 `LlmAdapter::stream` 调用上游并按入站协议格式编码返回（含流式脱敏还原、计费、
//! 健康冷却、速度跟踪、审计记录、空闲超时保护与客户端断开结算）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use djg_core::billing::{LedgerError, ModelRequestRecord, RequestLedger, RequestPlan, RequestPurpose};
use djg_core::harness::RequestPermit;
use djg_core::{ChunkStream, Harness, LlmError, ModelRef, ProviderConfig, ReasoningEffort, StreamChunk, Usage};
use futures::StreamExt as _;
use http::Response;

use super::audit::{GatewayAuditEvent, GatewayAuditStore};
use super::protocol::{
    GatewayBody, GatewayRequest, WireProtocol, encode_json_response, encode_stream_response, estimate_request_input,
    message_has_images,
};
use super::{ActiveRequestGuard, StreamFinalizeGuard};

pub(crate) struct TranslateError {
    pub err: LlmError,
    pub retryable: bool,
    pub permit: RequestPermit,
    pub active: ActiveRequestGuard,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_translated(
    harness: &Harness,
    ledger: &dyn RequestLedger,
    proto: WireProtocol,
    provider: &ProviderConfig,
    model_ref: &ModelRef,
    effort_override: Option<ReasoningEffort>,
    req: &GatewayRequest,
    attempt: u32,
    key_health_id: Option<&str>,
    audit: Arc<GatewayAuditStore>,
    mut event: GatewayAuditEvent,
    started: Instant,
    permit: RequestPermit,
    active: ActiveRequestGuard,
) -> Result<Response<GatewayBody>, TranslateError> {
    let adapter = match harness.adapter(&provider.protocol) {
        Some(a) => a,
        None => {
            return Err(TranslateError {
                err: LlmError::Config(::djg_l10n::t!("不支持的协议「{}」", provider.protocol)),
                retryable: false,
                permit,
                active,
            });
        }
    };

    event.routed_model = model_ref.label();
    event.provider = provider.id.clone();
    event.passthrough = false;
    event.stream = req.stream;
    event.attempts = attempt;

    let mut llm_req = req.llm.clone();
    llm_req.model = model_ref.model.clone();
    if let Some(e) = effort_override {
        llm_req.reasoning_effort = e;
    }

    // 隐私脱敏（与 Harness 主对话保持同一开关与映射表）
    let privacy = harness.settings().privacy;
    let redact_active = privacy.enabled && !(privacy.skip_local && provider.local);
    if redact_active {
        let sys_out = harness.redactor().redact_text(&privacy, &llm_req.system, provider.local);
        if !sys_out.hits.is_empty() {
            llm_req.system = sys_out.text;
        }
        let msgs_blocked = harness.redactor().redact_messages(&privacy, &mut llm_req.messages, provider.local);
        if sys_out.blocked || msgs_blocked {
            return Err(TranslateError {
                err: LlmError::BadRequest {
                    status: 403,
                    message: ::djg_l10n::t!("隐私脱敏已拦截此请求：检测到需要拦截的敏感信息。").to_string(),
                },
                retryable: false,
                permit,
                active,
            });
        }
    }

    let estimated_input = estimate_request_input(&llm_req);
    let has_images = message_has_images(&llm_req.messages);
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
        output_limit: llm_req.max_tokens,
        has_images,
    };
    let grant = match ledger.begin(plan) {
        Ok(g) => g,
        Err(e) => {
            let err = match e {
                LedgerError::Refused(m) => LlmError::Budget(m),
                LedgerError::Unavailable(m) => LlmError::Config(m),
            };
            return Err(TranslateError { err, retryable: false, permit, active });
        }
    };
    let receipt = grant.receipt;
    if let Some(max) = grant.max_output {
        llm_req.max_tokens = Some(max);
    }
    if let Err(e) = receipt.dispatched() {
        return Err(TranslateError {
            err: LlmError::Config(::djg_l10n::t!("本地记账异常：{e}"; e: e)),
            retryable: false,
            permit,
            active,
        });
    }

    let first_timeout = Duration::from_secs(harness.settings().first_response_timeout_secs.clamp(5, 86400));
    let opened = tokio::time::timeout(first_timeout, async {
        let mut raw = adapter.stream(provider, llm_req).await?;
        let head = raw
            .next()
            .await
            .ok_or_else(|| LlmError::Protocol(::djg_l10n::t!("模型没有返回任何内容。").to_string()))??;
        Ok::<_, LlmError>((head, raw))
    })
    .await;

    let (head, tail) = match opened {
        Ok(Ok(pair)) => pair,
        Ok(Err(e)) => {
            let retryable = matches!(
                e,
                LlmError::Auth(_)
                    | LlmError::RateLimit { .. }
                    | LlmError::Server { .. }
                    | LlmError::Network(_)
                    | LlmError::IdleTimeout
            );
            receipt.record_failure();
            if matches!(
                e,
                LlmError::Auth(_)
                    | LlmError::RateLimit { .. }
                    | LlmError::BadRequest { .. }
                    | LlmError::ContextOverflow(_)
            ) {
                receipt.release(&e.to_string());
            } else {
                receipt.finish(None, false);
            }
            if retryable {
                mark_failed(harness, model_ref, key_health_id, e.to_string());
            }
            return Err(TranslateError { err: e, retryable, permit, active });
        }
        Err(_) => {
            let err = LlmError::IdleTimeout;
            receipt.record_failure();
            receipt.finish(None, false);
            mark_failed(harness, model_ref, key_health_id, err.to_string());
            return Err(TranslateError { err, retryable: true, permit, active });
        }
    };

    harness.health().mark_success(&model_ref.label());
    if let Some(kh) = key_health_id {
        harness.health().mark_success(kh);
    }

    let idle_timeout = Duration::from_secs(harness.settings().first_response_timeout_secs.clamp(30, 86400));
    let unredactor = redact_active.then(|| harness.redactor().owned_streaming_unredactor());
    let health = harness.health().clone();
    let hkey = model_ref.label();
    let is_stream = req.stream;
    let combined = futures::stream::iter([Ok(head)]).chain(tail);

    if is_stream {
        let mut guard = StreamFinalizeGuard {
            _permit: Some(permit),
            _active: Some(active),
            receipt: Some(receipt),
            pending: None,
            audit,
            event,
            usage: Usage::default(),
            ttft_ms: None,
            started,
            netlog_buf: Vec::new(),
            finalized: false,
        };
        let tracked_stream: ChunkStream = Box::pin(async_stream::stream! {
            let mut s = combined;
            let mut unredactor = unredactor;
            let mut first_content: Option<Instant> = None;
            let mut saw_err: Option<(&'static str, String)> = None;
            let mut completed = false;

            loop {
                match tokio::time::timeout(idle_timeout, s.next()).await {
                    Ok(Some(Ok(chunk))) => {
                        let is_content = matches!(&chunk, StreamChunk::Text(t) if !t.is_empty())
                            || matches!(&chunk, StreamChunk::Reasoning(r) if !r.is_empty())
                            || matches!(&chunk, StreamChunk::ToolCallDelta { .. });
                        if is_content && first_content.is_none() {
                            let now = Instant::now();
                            first_content = Some(now);
                            guard.ttft_ms = Some(now.saturating_duration_since(started).as_millis() as u64);
                        }
                        if let StreamChunk::Usage(ref u) = chunk {
                            guard.usage = *u;
                        }
                        if matches!(chunk, StreamChunk::Finish(_)) {
                            completed = true;
                        }
                        if let Some(u) = unredactor.as_mut() {
                            for restored in u.push(chunk) {
                                yield Ok(restored);
                            }
                        } else {
                            yield Ok(chunk);
                        }
                    }
                    Ok(Some(Err(e))) => {
                        saw_err = Some(("stream_error", e.to_string()));
                        yield Err(e);
                        break;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        let err = LlmError::IdleTimeout;
                        saw_err = Some(("stream_idle_timeout", err.to_string()));
                        yield Err(err);
                        break;
                    }
                }
            }
            if let Some(mut u) = unredactor.take() {
                for restored in u.flush() {
                    yield Ok(restored);
                }
            }
            if saw_err.is_none() && let Some(fc) = first_content {
                let ttft_ms = fc.saturating_duration_since(started).as_secs_f64() * 1000.0;
                let gen_secs = Instant::now().saturating_duration_since(fc).as_secs_f64();
                if guard.usage.output_tokens > 0 && gen_secs >= 0.3 {
                    health.record_speed(&hkey, ttft_ms, guard.usage.output_tokens as f64 / gen_secs);
                }
            }
            match saw_err {
                Some(("stream_idle_timeout", msg)) => {
                    guard.finish(504, Some("stream_idle_timeout"), Some(msg), false);
                }
                Some((code, msg)) => {
                    guard.finish(502, Some(code), Some(msg), false);
                }
                None => {
                    guard.finish(200, None, None, completed);
                }
            }
        });

        Ok(encode_stream_response(
            proto,
            req.model.clone(),
            req.include_usage,
            req.include_thoughts,
            req.ollama_generate,
            started,
            tracked_stream,
        ))
    } else {
        let mut s = combined;
        let mut unredactor = unredactor;
        let mut usage = Usage::default();
        let mut first_content: Option<Instant> = None;
        let mut completed = false;
        let mut collected_chunks = Vec::new();
        let mut read_err: Option<LlmError> = None;

        loop {
            match tokio::time::timeout(idle_timeout, s.next()).await {
                Ok(Some(Ok(chunk))) => {
                    let is_content = matches!(&chunk, StreamChunk::Text(t) if !t.is_empty())
                        || matches!(&chunk, StreamChunk::Reasoning(r) if !r.is_empty())
                        || matches!(&chunk, StreamChunk::ToolCallDelta { .. });
                    if is_content && first_content.is_none() {
                        first_content = Some(Instant::now());
                    }
                    if let StreamChunk::Usage(ref u) = chunk {
                        usage = *u;
                    }
                    if matches!(chunk, StreamChunk::Finish(_)) {
                        completed = true;
                    }
                    if let Some(u) = unredactor.as_mut() {
                        for restored in u.push(chunk) {
                            collected_chunks.push(Ok(restored));
                        }
                    } else {
                        collected_chunks.push(Ok(chunk));
                    }
                }
                Ok(Some(Err(e))) => {
                    read_err = Some(e);
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    read_err = Some(LlmError::IdleTimeout);
                    break;
                }
            }
        }
        if read_err.is_none()
            && let Some(mut u) = unredactor.take()
        {
            for restored in u.flush() {
                collected_chunks.push(Ok(restored));
            }
        }

        let ttft_ms = first_content.map(|fc| fc.saturating_duration_since(started).as_millis() as u64);
        if let Some(err) = read_err {
            receipt.record_failure();
            receipt.finish(if usage.is_empty() { None } else { Some(usage) }, false);
            return Err(TranslateError { err, retryable: false, permit, active });
        }
        if let Some(fc) = first_content {
            let ttft_f = fc.saturating_duration_since(started).as_secs_f64() * 1000.0;
            let gen_secs = Instant::now().saturating_duration_since(fc).as_secs_f64();
            if usage.output_tokens > 0 && gen_secs >= 0.3 {
                health.record_speed(&hkey, ttft_f, usage.output_tokens as f64 / gen_secs);
            }
        }

        let replay: ChunkStream = Box::pin(futures::stream::iter(collected_chunks));
        let (resp, encoded_usage) = match encode_json_response(
            proto,
            req.model.clone(),
            req.include_thoughts,
            req.ollama_generate,
            started,
            replay,
        )
        .await
        {
            Ok(pair) => pair,
            Err(err) => {
                receipt.record_failure();
                receipt.finish(if usage.is_empty() { None } else { Some(usage) }, false);
                return Err(TranslateError { err, retryable: false, permit, active });
            }
        };
        let final_usage = if encoded_usage.is_empty() { usage } else { encoded_usage };
        let status_u16 = resp.status().as_u16();
        let guard = StreamFinalizeGuard {
            _permit: Some(permit),
            _active: Some(active),
            receipt: Some(receipt),
            pending: None,
            audit,
            event,
            usage: final_usage,
            ttft_ms,
            started,
            netlog_buf: Vec::new(),
            finalized: false,
        };
        guard.finish(status_u16, None, None, completed);
        Ok(resp)
    }
}

fn mark_failed(harness: &Harness, model: &ModelRef, key_health_id: Option<&str>, reason: String) {
    if let Some(kh) = key_health_id {
        harness.health().mark_failed(kh, reason.clone());
    }
    harness.health().mark_failed(&model.label(), reason);
}
