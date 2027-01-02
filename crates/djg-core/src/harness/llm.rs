//! 引擎的 LLM 调用、预算预留、测试连通与旁白提问流式通道。

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::StreamExt as _;
use tokio_util::sync::CancellationToken;

use super::{Harness, UsageReceipt, model_recipient, track_usage};
use crate::billing::{LedgerError, ModelRequestRecord, RequestPlan, RequestPurpose};
use crate::llm::{
    ChunkStream, LlmError, LlmRequest, ModelRef, OutputLimit, ProviderConfig, ReasoningEffort, StreamChunk,
};
use crate::message::Message;
use crate::{EventKind, Part, Session, SessionMeta, new_id};

/// 旁白提问流式输出块：正文增量或推理增量。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SideQuestionChunk {
    Text(String),
    Reasoning(String),
}

type RequestValidator<'a> = &'a (dyn Fn(&ProviderConfig, &LlmRequest) -> Result<(), LlmError> + Sync);

impl Harness {
    pub fn run_request_counts(&self, run_id: uuid::Uuid) -> Option<crate::billing::RunRequestCounts> {
        self.0.ledger.as_ref()?.run_request_counts(&run_id.to_string())
    }

    // ---- LLM ----

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn llm_stream(
        &self,
        session: &Session,
        model: &ModelRef,
        purpose: RequestPurpose,
        attempt: u32,
        req: LlmRequest,
        native: bool,
        validate: RequestValidator<'_>,
    ) -> std::result::Result<ChunkStream, LlmError> {
        self.llm_stream_with_candidates(session, model, None, purpose, attempt, req, native, validate).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn llm_stream_with_candidates(
        &self,
        session: &Session,
        requested_model: &ModelRef,
        pre_resolved_candidates: Option<&[(ModelRef, Option<ReasoningEffort>)]>,
        purpose: RequestPurpose,
        attempt: u32,
        mut req: LlmRequest,
        native: bool,
        validate: RequestValidator<'_>,
    ) -> std::result::Result<ChunkStream, LlmError> {
        let permit = self.0.requests.acquire().await;
        let is_group = crate::routing_group::is_group_ref(requested_model);
        let group_id = is_group.then(|| requested_model.model.clone());
        let candidates: Vec<(ModelRef, Option<ReasoningEffort>)> = if let Some(pre) = pre_resolved_candidates {
            pre.to_vec()
        } else {
            let est_input_for_group = if is_group { estimate_input(&req).unwrap_or(0) } else { 0 };
            self.group_candidates_for_input(Some(&session.id), requested_model, est_input_for_group)
        };
        let (primary_model, primary_effort) =
            candidates.first().cloned().unwrap_or_else(|| (requested_model.clone(), None));
        if let Some(effort) = primary_effort
            && matches!(req.reasoning_effort, ReasoningEffort::High)
        {
            req.reasoning_effort = effort;
        }
        req.model = primary_model.model.clone();
        if req.cache_key.is_none() && req.cache_hint != crate::llm::CacheHint::Disabled {
            let digest = crate::tool::content_digest(session.id.as_bytes());
            req.cache_key = Some(format!("djg-{}", &digest[..digest.len().min(24)]));
        }

        let base_provider = self
            .provider(&primary_model.provider)
            .ok_or_else(|| LlmError::Config(::djg_l10n::t!("找不到 Provider「{}」", primary_model.provider)))?;
        let key_candidates = self.ordered_provider_keys(Some(&session.id), &base_provider);

        let first = Duration::from_secs(self.settings().first_response_timeout_secs.clamp(1, 86400));
        let req_started = std::time::Instant::now();
        let req_template = req.clone();
        let mut active_health_key = primary_model.label();
        let mut active_key_health_id: Option<String> = None;
        let mut active_redact = false;
        let mut last_err: Option<LlmError> = None;
        let mut succeeded: Option<(StreamChunk, ChunkStream)> = None;

        // 1) 首选模型：依次尝试其主/备用 API Key 账号（首个账号走完整 validate，备用账号同属一个 Provider）
        for (key_idx, (picked_key, key_hkey)) in key_candidates.into_iter().enumerate() {
            let mut provider = base_provider.clone();
            if picked_key.is_some() {
                provider.api_key = picked_key;
            }
            let attempt_req = if key_idx == 0 { req.clone() } else { req_template.clone() };
            let attempt_num = attempt.saturating_add(key_idx as u32);
            match self
                .dispatch_single_attempt(
                    session,
                    &primary_model,
                    &provider,
                    purpose,
                    attempt_num,
                    attempt_req,
                    native,
                    first,
                    key_hkey.as_deref(),
                    (key_idx == 0).then_some(validate),
                )
                .await
            {
                Ok((head, stream, redact_active)) => {
                    if key_idx > 0
                        && let Some(ref kh) = key_hkey
                    {
                        log::info!("多账号自动故障转移：{} -> {}", primary_model.provider, kh);
                        self.0.health.stick(&format!("{}|key/{}", session.id, primary_model.provider), kh);
                    }
                    active_health_key = primary_model.label();
                    active_key_health_id = key_hkey;
                    active_redact = redact_active;
                    succeeded = Some((head, stream));
                    break;
                }
                Err(e) => {
                    let retry_key = matches!(
                        e,
                        LlmError::Auth(_)
                            | LlmError::RateLimit { .. }
                            | LlmError::Server { .. }
                            | LlmError::Network(_)
                            | LlmError::IdleTimeout
                    );
                    last_err = Some(e);
                    if !retry_key {
                        break;
                    }
                }
            }
        }

        // 2) 若首选模型全部账号失败且属于路由组，按规则故障转移到后续成员（同样走完整的计费、预算与脱敏管线）
        if succeeded.is_none()
            && is_group
            && !native
            && let Some(ref first_err) = last_err
            && matches!(
                first_err,
                LlmError::Auth(_)
                    | LlmError::RateLimit { .. }
                    | LlmError::Server { .. }
                    | LlmError::Network(_)
                    | LlmError::IdleTimeout
            )
        {
            let mut failover_attempt = attempt.saturating_add(1);
            'group_failover: for (alt_model, alt_effort) in candidates.iter().skip(1).take(3) {
                let Some(alt_base_provider) = self.provider(&alt_model.provider) else { continue };
                // 路由组故障转移仍遵守数据接收方边界：已有历史时绝不静默切换到不同服务商
                if self.needs_model_recipient_confirmation(&session.id, alt_model) && !session.messages().is_empty() {
                    continue;
                }
                let alt_keys = self.ordered_provider_keys(Some(&session.id), &alt_base_provider);
                for (alt_key, alt_kh) in alt_keys {
                    let mut alt_provider = alt_base_provider.clone();
                    if alt_key.is_some() {
                        alt_provider.api_key = alt_key;
                    }
                    let mut alt_req = req_template.clone();
                    alt_req.model = alt_model.model.clone();
                    if let Some(e) = alt_effort {
                        alt_req.reasoning_effort = *e;
                    }
                    let alt_hkey = alt_model.label();
                    failover_attempt = failover_attempt.saturating_add(1);
                    match self
                        .dispatch_single_attempt(
                            session,
                            alt_model,
                            &alt_provider,
                            purpose,
                            failover_attempt,
                            alt_req,
                            false,
                            first,
                            alt_kh.as_deref(),
                            None,
                        )
                        .await
                    {
                        Ok((head, stream, redact_active)) => {
                            log::info!("路由组自动故障转移：{} -> {}", active_health_key, alt_hkey);
                            if let Some(ref gid) = group_id {
                                self.0.health.stick(&format!("{}|group/{gid}", session.id), &alt_hkey);
                            }
                            if let Some(ref kh) = alt_kh {
                                self.0.health.stick(&format!("{}|key/{}", session.id, alt_model.provider), kh);
                            }
                            active_health_key = alt_hkey;
                            active_key_health_id = alt_kh;
                            active_redact = redact_active;
                            succeeded = Some((head, stream));
                            break 'group_failover;
                        }
                        Err(e) => {
                            let retry_next = matches!(
                                e,
                                LlmError::Auth(_)
                                    | LlmError::RateLimit { .. }
                                    | LlmError::Server { .. }
                                    | LlmError::Network(_)
                                    | LlmError::IdleTimeout
                            );
                            last_err = Some(e);
                            if !retry_next {
                                break;
                            }
                        }
                    }
                }
            }
        }

        let (head, stream) = match succeeded {
            Some(pair) => pair,
            None => return Err(last_err.unwrap_or_else(|| LlmError::Config(::djg_l10n::t!("没有可用的模型").into()))),
        };
        let health_key = active_health_key;
        let key_health_id = active_key_health_id;
        let redact_active = active_redact;
        self.0.health.mark_success(&health_key);
        if let Some(kh) = &key_health_id {
            self.0.health.mark_success(kh);
        }
        let unredactor = redact_active.then(|| self.0.redactor.owned_streaming_unredactor());
        let health = self.0.health.clone();
        let raw_stream = futures::stream::iter([Ok(head)]).chain(stream);
        let state = (
            raw_stream,
            unredactor,
            Some(permit),
            false,
            0u64,
            None::<(f64, std::time::Instant)>,
            std::collections::VecDeque::new(),
        );
        let mapped = futures::stream::unfold(
            state,
            move |(mut raw, mut unredactor, permit, done, mut out_tokens, mut first_content, mut pending)| {
                let health = health.clone();
                let health_key = health_key.clone();
                async move {
                    if let Some(item) = pending.pop_front() {
                        return Some((item, (raw, unredactor, permit, done, out_tokens, first_content, pending)));
                    }
                    if done {
                        return None;
                    }
                    while let Some(item) = raw.next().await {
                        match item {
                            Ok(chunk) => {
                                let is_real_content = match &chunk {
                                    StreamChunk::Text(t) => !t.is_empty(),
                                    StreamChunk::Reasoning(r) => !r.is_empty(),
                                    StreamChunk::ToolCallDelta { .. } | StreamChunk::ProviderData(_) => true,
                                    StreamChunk::Usage(_) | StreamChunk::Finish(_) => false,
                                };
                                if is_real_content && first_content.is_none() {
                                    let now = std::time::Instant::now();
                                    let ttft_ms = now.saturating_duration_since(req_started).as_secs_f64() * 1000.0;
                                    first_content = Some((ttft_ms, now));
                                }
                                if let StreamChunk::Usage(ref u) = chunk {
                                    out_tokens = u.output_tokens.max(out_tokens);
                                }
                                if let Some(u) = unredactor.as_mut() {
                                    let restored = u.push(chunk);
                                    if !restored.is_empty() {
                                        for r in restored {
                                            pending.push_back(Ok(r));
                                        }
                                        if let Some(first) = pending.pop_front() {
                                            return Some((
                                                first,
                                                (raw, unredactor, permit, false, out_tokens, first_content, pending),
                                            ));
                                        }
                                    }
                                } else {
                                    return Some((
                                        Ok(chunk),
                                        (raw, unredactor, permit, false, out_tokens, first_content, pending),
                                    ));
                                }
                            }
                            Err(e) => {
                                if matches!(
                                    e,
                                    LlmError::RateLimit { .. }
                                        | LlmError::Server { .. }
                                        | LlmError::Network(_)
                                        | LlmError::IdleTimeout
                                ) {
                                    health.mark_failed(&health_key, e.to_string());
                                }
                                return Some((
                                    Err(e),
                                    (raw, unredactor, permit, true, out_tokens, first_content, pending),
                                ));
                            }
                        }
                    }
                    if let Some(u) = unredactor.as_mut() {
                        for r in u.flush() {
                            pending.push_back(Ok(r));
                        }
                    }
                    if let Some((ttft_ms, content_started)) = first_content {
                        let secs = content_started.elapsed().as_secs_f64();
                        if out_tokens > 0 && secs > 0.05 {
                            health.record_speed(&health_key, ttft_ms, out_tokens as f64 / secs);
                        }
                    }
                    pending
                        .pop_front()
                        .map(|first| (first, (raw, unredactor, permit, true, out_tokens, first_content, pending)))
                }
            },
        );
        Ok(Box::pin(mapped))
    }

    /// 把请求里的输出上限定下来。调用方没定的（对话）按模型算，来源记在请求里；定了的（起标题、写摘要）用调用方的。
    /// 无论哪种，最多只要 `window` 里还放得下的：小窗口的本地模型带着一个放不下的上限发出去，会被服务端直接拒掉。
    /// 输入只是估算，按请求计划留出误差余量。
    /// 单次实际模型请求派发：统一执行配置校验、接收方检查、隐私脱敏、窗口与输出上限裁剪、
    /// 费用与 Token 预算预留、首响应超时控制与健康冷却标记，供主尝试、多账号故障转移和路由组故障转移复用。
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_single_attempt(
        &self,
        session: &Session,
        model: &ModelRef,
        provider: &ProviderConfig,
        purpose: RequestPurpose,
        attempt: u32,
        mut req: LlmRequest,
        native: bool,
        first_timeout: Duration,
        key_health_id: Option<&str>,
        validate: Option<RequestValidator<'_>>,
    ) -> std::result::Result<(StreamChunk, ChunkStream, bool), LlmError> {
        if let Some(check) = validate {
            check(provider, &req)?;
        }
        session.set_model_recipient(&model_recipient(provider), false).map_err(|e| LlmError::Config(e.to_string()))?;
        // 隐私脱敏：默认关闭；开启后在请求发给模型前把敏感值替换成确定性占位符，拦截模式下拒绝发送。
        let privacy = self.settings().privacy;
        let redact_active = privacy.enabled && !(privacy.skip_local && provider.local);
        if redact_active {
            let sys_out = self.0.redactor.redact_text(&privacy, &req.system, provider.local);
            if !sys_out.hits.is_empty() {
                req.system = sys_out.text;
            }
            let msgs_blocked = self.0.redactor.redact_messages(&privacy, &mut req.messages, provider.local);
            if sys_out.blocked || msgs_blocked {
                return Err(LlmError::Config(
                    ::djg_l10n::t!(
                        "隐私脱敏已拦截此请求：检测到需要拦截的敏感信息，请在「设置 → 模型服务 → 隐私脱敏」中查看记录。"
                    )
                    .into(),
                ));
            }
        }
        let meta = session.meta();
        // 这次请求要从哪些会话的用量额度里扣：自己（设了的话），再往上每一层设了额度的父任务，直到根。
        // 子任务的角色可以给自己定一个比整个任务更小的额度；它的每次请求同时算在上面每一层里。
        let ancestors = self.ancestors_with_budget(&meta)?;
        let budgeted = meta.token_budget.is_some() || !ancestors.is_empty();
        let input = estimate_input(&req)?;
        let (context, _) = self.session_context_budget(session, model);
        if input >= context.window.saturating_sub(context.safety_margin) {
            return Err(LlmError::ContextOverflow(
                ::djg_l10n::t!("当前输入无法放入上下文，请保留原稿并分段发送，或换用窗口更大的模型。").into(),
            ));
        }
        if !native {
            self.fit_output_limit(model, &mut req, input, context.window, context.safety_margin);
        }
        let adapter = self
            .adapter(&provider.protocol)
            .ok_or_else(|| LlmError::Config(::djg_l10n::t!("不支持的协议「{}」", provider.protocol)))?;
        // 先预留金额、再预留 Token：Token 预留失败时把没发出的金额预留还回去。
        let planned_output = req.max_tokens;
        let mut receipt =
            self.begin_model_request(provider, model, purpose, attempt, &mut req, Some(session), Some(input))?;
        if native && (budgeted || req.max_tokens != planned_output) {
            if let Some(receipt) = receipt.as_mut() {
                receipt.release("native_compaction_budget");
            }
            return Err(LlmError::Budget(::djg_l10n::t!("原生压缩无法遵守当前输出预算，已回退。").into()));
        }
        if budgeted {
            let estimated = req.limit_source.is_some_and(|limit| limit.is_estimated());
            let listed = matches!(req.limit_source, Some(OutputLimit::Listed(_)));
            let ledger_cap = req.max_tokens;
            let reserved = (|| {
                let mut max_output = if estimated || listed { None } else { ledger_cap };
                if meta.token_budget.is_some() {
                    max_output = session.reserve_tokens(input, max_output)?;
                }
                for holder in &ancestors {
                    max_output = holder.reserve_tokens(input, max_output)?;
                }
                Ok::<_, LlmError>(max_output)
            })();
            match reserved {
                Ok(max_tokens) => {
                    req.max_tokens = max_tokens.map(|granted| ledger_cap.map_or(granted, |cap| cap.min(granted)));
                }
                Err(e) => {
                    if let Some(receipt) = receipt.as_mut() {
                        receipt.release("token_budget");
                    }
                    return Err(e);
                }
            }
        }
        if budgeted || req.max_tokens != planned_output {
            // 强制额度不能由适配器在兼容回退时移除。
            req.limit_source = None;
        }
        if let Some(receipt) = &receipt {
            receipt.handle.dispatched().map_err(|e| LlmError::Config(::djg_l10n::t!("本地记账异常：{e}"; e: e)))?;
        }
        let health_key = model.label();
        let started_pair = tokio::time::timeout(first_timeout, async {
            let started = if native {
                adapter.native_compaction_stream(provider, req).await
            } else {
                adapter.stream(provider, req).await
            };
            let stream = match started {
                Ok(stream) => stream,
                Err(e) => {
                    // 服务商明确拒绝（认证、限流、参数错误）不产生费用；网络与服务端错误无法确定，保留预留。
                    if let Some(receipt) = receipt.as_mut() {
                        receipt.rejected_by(&e);
                    }
                    if matches!(
                        e,
                        LlmError::Auth(_)
                            | LlmError::RateLimit { .. }
                            | LlmError::Server { .. }
                            | LlmError::Network(_)
                            | LlmError::IdleTimeout
                    ) {
                        if let Some(kh) = key_health_id {
                            self.0.health.mark_failed(kh, e.to_string());
                        }
                        if !matches!(e, LlmError::Auth(_)) || key_health_id.is_none() {
                            self.0.health.mark_failed(&health_key, e.to_string());
                        }
                    }
                    return Err(e);
                }
            };
            let mut stream = track_usage(stream, receipt);
            let head = stream
                .next()
                .await
                .ok_or_else(|| LlmError::Protocol(::djg_l10n::t!("模型没有返回任何内容。").into()))??;
            Ok::<_, LlmError>((head, stream))
        })
        .await
        .map_err(|_| {
            self.0.health.mark_failed(&health_key, ::djg_l10n::t!("等待首字响应超时"));
            if let Some(kh) = key_health_id {
                self.0.health.mark_failed(kh, ::djg_l10n::t!("等待首字响应超时"));
            }
            LlmError::IdleTimeout
        })
        .and_then(|res| res)?;
        Ok((started_pair.0, started_pair.1, redact_active))
    }

    fn fit_output_limit(&self, model: &ModelRef, req: &mut LlmRequest, input: u64, window: u64, margin: u64) {
        if req.max_tokens.is_none() {
            let limit = self.output_limit(model);
            req.max_tokens = Some(limit.tokens());
            req.limit_source = Some(limit);
        }
        let room = window.saturating_sub(input.saturating_add(margin)).max(1);
        req.max_tokens = req.max_tokens.map(|limit| u64::from(limit).min(room) as u32);
    }

    /// 往上各层父任务里设了用量额度的（由近到远，最后是根）。
    fn ancestors_with_budget(&self, meta: &SessionMeta) -> std::result::Result<Vec<Arc<Session>>, LlmError> {
        let mut holders = Vec::new();
        let mut link = meta.parent.clone();
        while let Some(parent) = link {
            let session = self.session(&parent.session_id).map_err(|e| LlmError::Config(e.to_string()))?;
            let parent_meta = session.meta();
            if parent_meta.token_budget.is_some() {
                holders.push(session);
            }
            link = parent_meta.parent;
        }
        Ok(holders)
    }

    /// 在账本里登记一次即将发出的请求。账本可能收紧输出上限，会直接写回 `req.max_tokens`。
    #[allow(clippy::too_many_arguments)]
    fn begin_model_request(
        &self,
        provider: &ProviderConfig,
        model: &ModelRef,
        purpose: RequestPurpose,
        attempt: u32,
        req: &mut LlmRequest,
        session: Option<&Session>,
        input: Option<u64>,
    ) -> std::result::Result<Option<UsageReceipt>, LlmError> {
        let Some(ledger) = &self.0.ledger else { return Ok(None) };
        let plan = self.request_plan(
            provider,
            model,
            purpose,
            attempt,
            session,
            input.unwrap_or_else(|| crate::compaction::estimate_tokens(&req.messages)),
            req.max_tokens,
            req.messages.iter().any(|m| m.parts.iter().any(|p| matches!(p, Part::Image { .. }))),
        );
        let grant = ledger.begin(plan).map_err(|e| match e {
            LedgerError::Refused(m) => LlmError::Budget(m),
            LedgerError::Unavailable(m) => LlmError::Config(m),
        })?;
        if let Some(max) = grant.max_output {
            req.max_tokens = Some(max);
        }
        if let Some(session) = session {
            for text in grant.notices {
                session.append(EventKind::Notice { level: crate::NoticeLevel::Warn, text });
            }
        }
        Ok(Some(UsageReceipt::new(grant.receipt)))
    }

    /// 交给账本的请求计划。真正发请求（`begin`）和事先估价（`quote`）用的是同一份，两边不会对不上。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_plan(
        &self,
        provider: &ProviderConfig,
        model: &ModelRef,
        purpose: RequestPurpose,
        attempt: u32,
        session: Option<&Session>,
        estimated_input: u64,
        output_limit: Option<u32>,
        has_images: bool,
    ) -> RequestPlan {
        let meta = session.map(Session::meta);
        let run_id = meta.as_ref().and_then(|meta| match &meta.parent {
            Some(parent) => parent.root_run_id,
            None => self.active_run(&meta.id).map(|(id, _)| id),
        });
        RequestPlan {
            record: ModelRequestRecord {
                id: new_id(),
                model: model.clone(),
                recipient: model_recipient(provider),
                purpose,
                attempt,
                started_at: Utc::now(),
                session_id: meta.as_ref().map(|m| m.id.clone()),
                root_session_id: meta.as_ref().map(SessionMeta::root_id),
                run_id,
                task_id: meta.as_ref().and_then(|m| m.schedule_task_id.clone()),
                group_id: meta.as_ref().and_then(|m| m.schedule_group_id.clone()),
                comparison_id: None,
                workspace: meta.as_ref().map(|m| m.workspace.clone()),
            },
            estimated_input,
            output_limit,
            has_images,
        }
    }

    pub(crate) fn estimate_model_cost(
        &self,
        model: &ModelRef,
        usage: &crate::Usage,
        has_images: bool,
    ) -> Option<crate::billing::Money> {
        self.0.ledger.as_ref()?.estimate_cost(model, usage, has_images)
    }

    /// 一次对话请求在账本眼里大概要花多少、让不让发：只估价和核对预算，什么都不登记。没有账本就是什么都不知道、不拦。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn quote_request(
        &self,
        provider: &ProviderConfig,
        model: &ModelRef,
        purpose: RequestPurpose,
        session: Option<&Session>,
        estimated_input: u64,
        output_limit: Option<u32>,
        has_images: bool,
    ) -> crate::billing::Quote {
        let Some(ledger) = &self.0.ledger else { return crate::billing::Quote::default() };
        let plan = self.request_plan(provider, model, purpose, 1, session, estimated_input, output_limit, has_images);
        ledger.quote(&plan)
    }

    /// 用固定的短句验证指定模型，不读取会话或工作区。
    pub async fn test_model(&self, model: &ModelRef) -> std::result::Result<(), LlmError> {
        let provider = self
            .provider(&model.provider)
            .ok_or_else(|| LlmError::Config(::djg_l10n::t!("找不到模型服务。").into()))?;
        let adapter = self
            .adapter(&provider.protocol)
            .ok_or_else(|| LlmError::Config(::djg_l10n::t!("不支持的协议「{}」", provider.protocol)))?;
        let result = tokio::time::timeout(Duration::from_secs(20), async {
            let _permit = self.0.requests.acquire().await;
            let req = LlmRequest {
                model: model.model.clone(),
                system: String::new(),
                messages: vec![Message::user("Reply OK")],
                tools: Vec::new(),
                max_tokens: Some(96),
                limit_source: None,
                cache_hint: crate::llm::CacheHint::Default,
                cache_key: None,
                temperature: None,
                reasoning_effort: ReasoningEffort::Off,
            };
            let mut req = req;
            let mut receipt =
                self.begin_model_request(&provider, model, RequestPurpose::Test, 1, &mut req, None, None)?;
            if let Some(receipt) = &receipt {
                receipt.handle.dispatched().map_err(|e| LlmError::Config(::djg_l10n::t!("本地记账异常：{e}"; e: e)))?;
            }
            let started = adapter.stream(&provider, req).await;
            let started = match started {
                Ok(stream) => stream,
                Err(e) => {
                    if let Some(receipt) = receipt.as_mut() {
                        receipt.rejected_by(&e);
                    }
                    return Err(e);
                }
            };
            let mut stream = track_usage(started, receipt);
            let mut received_text = false;
            while let Some(chunk) = stream.next().await {
                if let StreamChunk::Text(text) = chunk?
                    && !text.trim().is_empty()
                {
                    received_text = true;
                }
            }
            if received_text {
                Ok(())
            } else {
                Err(LlmError::Config(::djg_l10n::t!("模型没有返回文本。").into()))
            }
        })
        .await;
        result.unwrap_or(Err(LlmError::IdleTimeout))
    }

    /// 无会话、无工具的一次性补全（例如使用名称含 free 的模型协助匹配价格）。
    pub async fn ask_model(
        &self,
        model: &ModelRef,
        purpose: RequestPurpose,
        system: String,
        prompt: String,
        max_tokens: Option<u32>,
        timeout: Duration,
    ) -> std::result::Result<String, LlmError> {
        let provider = self
            .provider(&model.provider)
            .ok_or_else(|| LlmError::Config(::djg_l10n::t!("找不到模型服务。").into()))?;
        let adapter = self
            .adapter(&provider.protocol)
            .ok_or_else(|| LlmError::Config(::djg_l10n::t!("不支持的协议「{}」", provider.protocol)))?;
        let result = tokio::time::timeout(timeout, async {
            let _permit = self.0.requests.acquire().await;
            let mut req = LlmRequest {
                model: model.model.clone(),
                system,
                messages: vec![Message::user(prompt)],
                tools: Vec::new(),
                max_tokens,
                limit_source: None,
                cache_hint: crate::llm::CacheHint::Disabled,
                cache_key: None,
                temperature: None,
                reasoning_effort: ReasoningEffort::Off,
            };
            let mut receipt = self.begin_model_request(&provider, model, purpose, 1, &mut req, None, None)?;
            if let Some(receipt) = &receipt {
                receipt.handle.dispatched().map_err(|e| LlmError::Config(::djg_l10n::t!("本地记账异常：{e}"; e: e)))?;
            }
            let started = adapter.stream(&provider, req).await;
            let started = match started {
                Ok(stream) => stream,
                Err(e) => {
                    if let Some(receipt) = receipt.as_mut() {
                        receipt.rejected_by(&e);
                    }
                    return Err(e);
                }
            };
            let mut stream = track_usage(started, receipt);
            let mut text = String::new();
            while let Some(chunk) = stream.next().await {
                if let StreamChunk::Text(t) = chunk? {
                    text.push_str(&t);
                }
            }
            Ok(text)
        })
        .await;
        result.unwrap_or(Err(LlmError::IdleTimeout))
    }

    /// 右侧边栏「旁白提问」：不打断主对话、不写会话日志，后台流式请求模型并推送增量文本与推理内容。
    /// `session_id` 用于路由组选择、多 Key 轮换与稳定缓存键；没有关联主会话时传 `None`。
    /// 返回 `(接收端, 取消发送端)`；发送或丢弃取消端即可中止本次请求。
    #[allow(clippy::too_many_arguments)]
    pub fn start_side_question(
        &self,
        model: ModelRef,
        system: String,
        messages: Vec<Message>,
        reasoning_effort: ReasoningEffort,
        session_id: Option<String>,
        cache_key: Option<String>,
        allow_recipient_transfer: bool,
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<std::result::Result<SideQuestionChunk, String>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (cancel_tx, mut cancel_rx) = tokio::sync::oneshot::channel();
        let this = self.clone();
        self.spawn(async move {
            if matches!(cancel_rx.try_recv(), Ok(())) {
                return;
            }
            let started = tokio::select! {
                biased;
                _ = &mut cancel_rx => return,
                res = this.stream_side_question(
                    &model,
                    system,
                    messages,
                    reasoning_effort,
                    session_id.as_deref(),
                    cache_key,
                    allow_recipient_transfer,
                ) => res,
            };
            let mut stream = match started {
                Ok(s) => s,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            loop {
                let next = tokio::select! {
                    biased;
                    _ = &mut cancel_rx => break,
                    item = stream.next() => item,
                };
                match next {
                    Some(Ok(StreamChunk::Text(delta))) if !delta.is_empty() => {
                        if tx.send(Ok(SideQuestionChunk::Text(delta))).is_err() {
                            break;
                        }
                    }
                    Some(Ok(StreamChunk::Reasoning(delta))) if !delta.is_empty() => {
                        if tx.send(Ok(SideQuestionChunk::Reasoning(delta))).is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        let _ = tx.send(Err(e.to_string()));
                        break;
                    }
                    None => break,
                }
            }
        });
        (rx, cancel_tx)
    }

    #[allow(clippy::too_many_arguments)]
    async fn stream_side_question(
        &self,
        model: &ModelRef,
        system: String,
        messages: Vec<Message>,
        reasoning_effort: ReasoningEffort,
        session_id: Option<&str>,
        cache_key: Option<String>,
        allow_recipient_transfer: bool,
    ) -> std::result::Result<ChunkStream, LlmError> {
        let is_group = crate::routing_group::is_group_ref(model);
        let est_input_for_group = if is_group {
            crate::compaction::estimate_tokens(&messages)
                .saturating_add(crate::compaction::estimate_text_tokens(&system))
        } else {
            0
        };
        let candidates = self.group_candidates_for_input(session_id, model, est_input_for_group);
        let (resolved_model, group_effort) = candidates.first().cloned().unwrap_or_else(|| (model.clone(), None));
        let model = &resolved_model;
        let reasoning_effort = match (group_effort, reasoning_effort) {
            (Some(effort), ReasoningEffort::High) => effort,
            (_, effort) => effort,
        };
        let mut provider = self
            .provider(&model.provider)
            .ok_or_else(|| LlmError::Config(::djg_l10n::t!("找不到模型服务。").into()))?;
        // 复用主会话的数据接收方确认边界：若携带了某会话上下文而目标服务商/地址与该会话不一致，
        // 未经调用方明确授权前拒绝静默外发。
        if let Some(sid) = session_id
            && !allow_recipient_transfer
            && self.needs_model_recipient_confirmation(sid, model)
        {
            return Err(LlmError::Config(
                ::djg_l10n::t!("模型服务地址或服务商已变更。请确认带历史继续，或新建空白会话。").into(),
            ));
        }
        let (picked_key, key_health_id) = self.select_provider_key(session_id, &provider);
        if picked_key.is_some() {
            provider.api_key = picked_key;
        }
        let adapter = self
            .adapter(&provider.protocol)
            .ok_or_else(|| LlmError::Config(::djg_l10n::t!("不支持的协议「{}」", provider.protocol)))?;
        let permit = self.0.requests.acquire().await;
        let cache_key = cache_key.or_else(|| {
            session_id.map(|id| {
                let digest = crate::tool::content_digest(format!("sq-{id}").as_bytes());
                format!("djg-sq-{}", &digest[..digest.len().min(20)])
            })
        });
        let mut req = LlmRequest {
            model: model.model.clone(),
            system,
            messages,
            tools: Vec::new(),
            max_tokens: None,
            limit_source: None,
            cache_hint: crate::llm::CacheHint::Default,
            cache_key,
            temperature: None,
            reasoning_effort,
        };
        // 隐私脱敏：与主对话保持一致，开启后发请求前脱敏，拦截模式下拒发。
        let privacy = self.settings().privacy;
        let redact_active = privacy.enabled && !(privacy.skip_local && provider.local);
        if redact_active {
            let sys_out = self.0.redactor.redact_text(&privacy, &req.system, provider.local);
            if !sys_out.hits.is_empty() {
                req.system = sys_out.text;
            }
            let msgs_blocked = self.0.redactor.redact_messages(&privacy, &mut req.messages, provider.local);
            if sys_out.blocked || msgs_blocked {
                return Err(LlmError::Config(
                    ::djg_l10n::t!(
                        "隐私脱敏已拦截此请求：检测到需要拦截的敏感信息，请在「设置 → 模型服务 → 隐私脱敏」中查看记录。"
                    )
                    .into(),
                ));
            }
        }
        // 旁白提问不带会话预算，按模型自己的窗口算，并在发出前做超限检查。
        let input = estimate_input(&req)?;
        let window = self.nominal_window(model);
        let safety_margin = window.saturating_mul(3) / 100;
        if input >= window.saturating_sub(safety_margin) {
            return Err(LlmError::ContextOverflow(
                ::djg_l10n::t!("当前输入无法放入上下文，请保留原稿并分段发送，或换用窗口更大的模型。").into(),
            ));
        }
        self.fit_output_limit(model, &mut req, input, window, safety_margin);
        let mut receipt =
            self.begin_model_request(&provider, model, RequestPurpose::Chat, 1, &mut req, None, Some(input))?;
        if let Some(receipt) = &receipt {
            receipt.handle.dispatched().map_err(|e| LlmError::Config(::djg_l10n::t!("本地记账异常：{e}"; e: e)))?;
        }
        let health_key = model.label();
        let started = match adapter.stream(&provider, req).await {
            Ok(stream) => stream,
            Err(e) => {
                if let Some(receipt) = receipt.as_mut() {
                    receipt.rejected_by(&e);
                }
                if matches!(
                    e,
                    LlmError::RateLimit { .. } | LlmError::Server { .. } | LlmError::Network(_) | LlmError::IdleTimeout
                ) {
                    self.0.health.mark_failed(&health_key, e.to_string());
                    if let Some(kh) = &key_health_id {
                        self.0.health.mark_failed(kh, e.to_string());
                    }
                }
                return Err(e);
            }
        };
        let tracked = track_usage(started, receipt);
        // 将并发名额绑定到整个流生命周期，避免收到响应头就提前释放名额。
        let guarded = futures::stream::unfold((tracked, permit), |(mut stream, permit)| async move {
            stream.next().await.map(|item| (item, (stream, permit)))
        });
        Ok(Box::pin(guarded))
    }

    /// 无工具的一次性补全，保留结束原因供调用方决定是否重试（如压缩摘要遇到长度截断或空回复）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn complete_text_detailed(
        &self,
        session: &Session,
        model: &ModelRef,
        purpose: RequestPurpose,
        attempt: u32,
        system: String,
        messages: Vec<Message>,
        max_tokens: Option<u32>,
        effort: ReasoningEffort,
        cancel: &CancellationToken,
        validate: &(dyn Fn(&ProviderConfig, &LlmRequest) -> Result<(), LlmError> + Sync),
    ) -> std::result::Result<TextCompletion, LlmError> {
        let req = LlmRequest {
            model: model.model.clone(),
            system,
            messages,
            tools: Vec::new(),
            max_tokens,
            limit_source: None,
            cache_hint: crate::llm::CacheHint::Disabled,
            cache_key: None,
            temperature: None,
            reasoning_effort: effort,
        };
        self.complete_request(session, model, purpose, attempt, req, cancel, validate).await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn complete_request(
        &self,
        session: &Session,
        model: &ModelRef,
        purpose: RequestPurpose,
        attempt: u32,
        req: LlmRequest,
        cancel: &CancellationToken,
        validate: &(dyn Fn(&ProviderConfig, &LlmRequest) -> Result<(), LlmError> + Sync),
    ) -> std::result::Result<TextCompletion, LlmError> {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let idle = Duration::from_secs(self.settings().idle_timeout_secs.max(10));
        let mut stream = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(LlmError::Cancelled),
            s = self.llm_stream(session, model, purpose, attempt, req, false, validate) => s?,
        };
        let mut text = String::new();
        let mut finish = None;
        let mut tools = false;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(LlmError::Cancelled),
                n = tokio::time::timeout(idle, stream.next()) => n,
            };
            match next {
                Err(_) => return Err(LlmError::IdleTimeout),
                Ok(None) => break,
                Ok(Some(Err(e))) => return Err(e),
                Ok(Some(Ok(StreamChunk::Text(t)))) => text.push_str(&t),
                Ok(Some(Ok(StreamChunk::Finish(reason)))) => finish = Some(reason),
                Ok(Some(Ok(StreamChunk::ToolCallDelta { .. }))) => tools = true,
                Ok(Some(Ok(_))) => {}
            }
        }
        Ok(TextCompletion { text, finish: if tools { Some(crate::FinishReason::ToolCalls) } else { finish } })
    }

    /// 无工具的一次性补全（标题等内部用途）。
    #[allow(clippy::too_many_arguments)]
    pub async fn complete_text(
        &self,
        session: &Session,
        model: &ModelRef,
        purpose: RequestPurpose,
        system: String,
        messages: Vec<Message>,
        max_tokens: Option<u32>,
        effort: ReasoningEffort,
        cancel: &CancellationToken,
    ) -> std::result::Result<String, LlmError> {
        let done = self
            .complete_text_detailed(
                session,
                model,
                purpose,
                1,
                system,
                messages,
                max_tokens,
                effort,
                cancel,
                &|_, _| Ok(()),
            )
            .await?;
        match done.finish {
            Some(crate::FinishReason::Stop) => Ok(done.text),
            Some(crate::FinishReason::Length) => {
                log::warn!(
                    "一次性补全被长度上限截断：purpose={purpose:?} model={} max_tokens={max_tokens:?} len={}",
                    model.label(),
                    done.text.len()
                );
                Err(LlmError::Protocol(::djg_l10n::t!("模型输出被长度上限截断。").into()))
            }
            Some(crate::FinishReason::ContentFilter) => {
                log::warn!("一次性补全被内容审核拦截：purpose={purpose:?} model={}", model.label());
                Err(LlmError::Protocol(::djg_l10n::t!("模型输出被内容审核拦截。").into()))
            }
            Some(crate::FinishReason::ToolCalls) => {
                log::warn!("一次性补全收到意外的工具调用：purpose={purpose:?} model={}", model.label());
                Err(LlmError::Protocol(::djg_l10n::t!("模型尝试调用工具，未能完成回复。").into()))
            }
            other => {
                log::warn!(
                    "一次性补全未正常结束：purpose={purpose:?} model={} finish={other:?} len={}",
                    model.label(),
                    done.text.len()
                );
                Err(LlmError::Protocol(::djg_l10n::t!("模型未能完成回复。").into()))
            }
        }
    }
}

/// 一次性文本补全的原始结果（含结束原因）。
pub(crate) struct TextCompletion {
    pub text: String,
    pub finish: Option<crate::FinishReason>,
}

/// 一次请求的输入大概多少 token：消息、系统提示和工具定义。
fn estimate_input(req: &LlmRequest) -> std::result::Result<u64, LlmError> {
    let schema = serde_json::to_string(&req.tools).map_err(|e| LlmError::Config(e.to_string()))?;
    Ok(crate::compaction::estimate_tokens(&req.messages)
        .saturating_add(crate::compaction::estimate_text_tokens(&req.system))
        .saturating_add(crate::compaction::estimate_text_tokens(&schema)))
}
