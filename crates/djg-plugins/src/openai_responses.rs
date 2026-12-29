//! OpenAI Responses 协议适配器（SSE 流式，无状态）。
//!
//! 每次请求都带上完整历史（`store: false`），不依赖服务端保存的会话。思考模型的推理项是加密的，
//! 必须原样回传，所以每一步的输出项存进消息的 `provider_data`，下一步按原顺序放回输入里。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use djg_core::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, Message, ModelInfo, Part, ProviderConfig,
    ReasoningEffort, Role, StreamChunk, ToolCall, Usage,
};
use parking_lot::RwLock;
use serde_json::{Value, json};

use crate::config::{ConfigStore, PROTOCOL_OPENAI_RESPONSES};
use crate::llm_http::{
    Http, SseDecoder, classify, data_url, error_from_response_logged, explained, looks_like_context_overflow,
    model_info, own_data, sse_stream_logged, with_headers,
};
use crate::openai_chat::parse_model_list;

pub struct OpenAiResponses {
    http: Http,
    config: Arc<ConfigStore>,
    /// 不能要思考摘要的服务商（账号没通过组织验证）。
    no_summary: RwLock<HashSet<String>>,
}

impl OpenAiResponses {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self { http: Http::new(config.clone()), config, no_summary: RwLock::new(HashSet::new()) }
    }
}

#[async_trait]
impl LlmAdapter for OpenAiResponses {
    fn protocol(&self) -> &str {
        PROTOCOL_OPENAI_RESPONSES
    }

    async fn stream(&self, provider: &ProviderConfig, req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let (client, base) = self.http.prepare(provider)?;
        let url = format!("{base}/responses");
        let mut summary = !self.no_summary.read().contains(&provider.id);
        loop {
            // 每一轮都重新取：上一轮服务端拒了估出来的上限的话，这一轮就不带了
            let limit = self.http.limit_for(provider, &req);
            let hint = limit.sent.filter(|_| !limit.estimated);
            let (resp, pending) = match self
                .http
                .send_with_limit(
                    provider,
                    &req,
                    limit,
                    build_body(provider, &req, summary, limit.sent),
                    |body| {
                        let mut rb = client.post(url.as_str()).header("Accept", "text/event-stream").json(body);
                        if let Some(k) = &provider.api_key {
                            rb = rb.bearer_auth(k);
                        }
                        crate::llm_http::with_model_headers(rb, provider, Some(&req.model))
                    },
                    |body| {
                        if let Some(object) = body.as_object_mut() {
                            object.remove("max_output_tokens");
                        }
                    },
                )
                .await
            {
                Ok(resp) => resp,
                Err(err) => {
                    if summary && summary_rejected(&err) {
                        self.no_summary.write().insert(provider.id.clone());
                        summary = false;
                        continue;
                    }
                    return Err(explained(err, hint));
                }
            };
            if resp.status().is_success() {
                return Ok(sse_stream_logged(resp, Decoder::new(req.model.clone()), pending));
            }
            let err = error_from_response_logged(resp, pending).await;
            // 没通过组织验证的账号不能要思考摘要：去掉这一项再试一次，并记住
            if summary && summary_rejected(&err) {
                self.no_summary.write().insert(provider.id.clone());
                summary = false;
                continue;
            }
            return Err(explained(err, hint));
        }
    }

    fn supports_native_compaction(&self, provider: &ProviderConfig, model: &str) -> bool {
        self.config
            .get()
            .native_compaction_models
            .iter()
            .any(|entry| entry.provider == provider.id && entry.model == model)
            && reqwest::Url::parse(&provider.base_url).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.host_str() == Some("api.openai.com")
                    && url.port().is_none()
                    && url.path().trim_end_matches('/') == "/v1"
                    && url.query().is_none()
                    && url.fragment().is_none()
            })
    }

    async fn native_compaction_stream(
        &self,
        provider: &ProviderConfig,
        req: LlmRequest,
    ) -> Result<ChunkStream, LlmError> {
        if !self.supports_native_compaction(provider, &req.model) {
            return Err(LlmError::Config(::djg_l10n::t!("模型服务未启用原生压缩。").into()));
        }
        let (client, base) = self.http.prepare(provider)?;
        let mut body = build_body(provider, &req, false, None);
        if let Some(object) = body.as_object_mut() {
            for key in ["stream", "store", "max_output_tokens", "include", "reasoning"] {
                object.remove(key);
            }
        }
        let mut request = client.post(format!("{base}/responses/compact")).json(&body);
        if let Some(key) = &provider.api_key {
            request = request.bearer_auth(key);
        }
        let (response, pending) = self
            .http
            .send_monitored(
                with_headers(request, provider),
                provider,
                format!("{} / {} (compact)", provider.name, req.model),
            )
            .await?;
        if !response.status().is_success() {
            return Err(error_from_response_logged(response, pending).await);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| LlmError::Protocol(::djg_l10n::t!("原生压缩返回了无法读取的结果。").into()))?;
        if let Some(p) = pending {
            p.finish_with_body(&bytes);
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| LlmError::Protocol(::djg_l10n::t!("原生压缩返回了无法读取的结果。").into()))?;
        let mut chunks = Vec::new();
        if let Some(usage) = value.get("usage") {
            let mut decoder = Decoder::new(req.model.clone());
            decoder.read_usage(usage);
            chunks.extend(decoder.usage.map(StreamChunk::Usage).map(Ok));
        }
        let output = value.get("output").filter(|output| {
            output.as_array().is_some_and(|items| {
                items.iter().any(|item| item.get("type").and_then(Value::as_str) == Some("compaction"))
            })
        });
        if let Some(output) = output {
            chunks.push(Ok(StreamChunk::ProviderData(output.clone())));
            chunks.push(Ok(StreamChunk::Finish(FinishReason::Stop)));
        } else {
            chunks.push(Err(LlmError::Protocol(::djg_l10n::t!("原生压缩返回了无法读取的结果。").into())));
        }
        Ok(Box::pin(futures::stream::iter(chunks)))
    }

    async fn list_models(&self, provider: &ProviderConfig) -> Result<Vec<ModelInfo>, LlmError> {
        let (client, base) = self.http.prepare(provider)?;
        let mut rb = client.get(format!("{base}/models")).timeout(Duration::from_secs(20));
        if let Some(k) = &provider.api_key {
            rb = rb.bearer_auth(k);
        }
        let (resp, pending) = self
            .http
            .send_monitored(with_headers(rb, provider), provider, format!("{} /models", provider.name))
            .await?;
        if !resp.status().is_success() {
            return Err(error_from_response_logged(resp, pending).await);
        }
        let bytes =
            resp.bytes().await.map_err(|e| LlmError::Protocol(::djg_l10n::t!("模型列表解析失败：{e}"; e: e)))?;
        if let Some(p) = pending {
            p.finish_with_body(&bytes);
        }
        let v: Value = serde_json::from_slice(&bytes)
            .map_err(|e| LlmError::Protocol(::djg_l10n::t!("模型列表解析失败：{e}"; e: e)))?;
        let mut models = parse_model_list(&v, true);
        models.retain(|m| is_text_model(&m.id));
        Ok(models)
    }
}

/// 接口返回的列表里混着向量、语音、绘图模型，这里只留能对话的。
fn is_text_model(id: &str) -> bool {
    const SKIP: [&str; 11] = [
        "embedding",
        "whisper",
        "tts",
        "dall-e",
        "moderation",
        "image",
        "transcribe",
        "realtime",
        "audio",
        "sora",
        "davinci",
    ];
    let id = id.to_lowercase();
    !SKIP.iter().any(|s| id.contains(s))
}

fn summary_rejected(err: &LlmError) -> bool {
    matches!(err, LlmError::BadRequest { message, .. } if message.to_lowercase().contains("summar"))
}

// ---- 请求构造 ----

/// 思考强度参数。`None` 表示不带这个参数（交给模型默认），用在没法关闭思考的模型上。
fn effort_param(model: &str, effort: ReasoningEffort) -> Option<&'static str> {
    let id = model.to_lowercase();
    let base = id.rsplit('/').next().unwrap_or(&id);
    // 较早的推理模型最高只支持到 high
    let legacy_high_cap = base.starts_with("o1")
        || base.starts_with("o3")
        || base.starts_with("o4")
        || base == "gpt-5"
        || base.starts_with("gpt-5-")
        || base.contains("codex");
    match effort {
        ReasoningEffort::Low => Some("low"),
        ReasoningEffort::Medium => Some("medium"),
        ReasoningEffort::High => Some("high"),
        ReasoningEffort::XHigh => Some(if legacy_high_cap { "high" } else { "xhigh" }),
        ReasoningEffort::Max => Some(if legacy_high_cap { "high" } else { "max" }),
        ReasoningEffort::Off => {
            if base.contains("codex") {
                None
            } else if base.starts_with("gpt-5.") {
                // 5.1 起可以完全不思考
                Some("none")
            } else if base == "gpt-5" || base.starts_with("gpt-5-") {
                Some("minimal")
            } else {
                None
            }
        }
    }
}

/// `max_tokens` 是请求里带的输出上限，`None` 就不带。
fn build_body(provider: &ProviderConfig, req: &LlmRequest, summary: bool, max_tokens: Option<u32>) -> Value {
    let info = model_info(provider, &req.model);
    let mut body = json!({
        "model": req.model,
        "input": convert_input(req),
        "stream": true,
        "store": false,
    });
    if !req.system.trim().is_empty() {
        body["instructions"] = json!(req.system);
    }
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters,
                        "strict": false,
                    })
                })
                .collect(),
        );
    }
    if let Some(mt) = max_tokens {
        body["max_output_tokens"] = json!(mt);
    }
    if info.reasoning {
        let effort = req.reasoning_effort.clamp_to(&info.reasoning_efforts);
        if let Some(effort) = effort_param(&req.model, effort) {
            let mut r = json!({ "effort": effort });
            if summary && effort != "none" && effort != "minimal" {
                r["summary"] = json!("auto");
            }
            body["reasoning"] = r;
        }
        // 无状态地用思考模型，要靠加密的推理内容把上一步的思考带回去
        body["include"] = json!(["reasoning.encrypted_content"]);
    } else if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if req.cache_hint != djg_core::llm::CacheHint::Disabled
        && let Some(key) = req.cache_key.as_deref().filter(|k| !k.is_empty())
        && (provider.quirks.prompt_cache_key || crate::llm_http::host_of(&provider.base_url) == "api.openai.com")
    {
        body["prompt_cache_key"] = json!(key);
    }
    if req.cache_hint != djg_core::llm::CacheHint::Disabled
        && let Some(retention) = provider.quirks.prompt_cache_retention.as_deref().filter(|r| !r.is_empty())
    {
        body["prompt_cache_retention"] = json!(retention);
    }
    body
}

fn tool_args_string(call: &ToolCall) -> String {
    match &call.arguments {
        Value::String(raw) => raw.clone(),
        other => other.to_string(),
    }
}

fn input_image(media_type: &str, data: &str) -> Value {
    json!({ "type": "input_image", "image_url": data_url(media_type, data) })
}

fn convert_input(req: &LlmRequest) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(req.messages.len() + 4);
    // 工具结果只能带文字：它带的图片等这一批工具结果发完，再用一条用户消息补上
    let mut pending_images: Vec<Value> = Vec::new();
    for m in &req.messages {
        if out.is_empty()
            && let Some(items) =
                m.provider_data.as_ref().and_then(|data| data.get("native_compaction")).and_then(Value::as_array)
        {
            out.extend(items.iter().cloned());
            continue;
        }

        if m.role != Role::Tool && !pending_images.is_empty() {
            out.push(json!({ "role": "user", "content": std::mem::take(&mut pending_images) }));
        }
        match m.role {
            Role::System => out.push(json!({ "role": "system", "content": m.text() })),
            Role::User => {
                let parts: Vec<Value> = m
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text { text } if !text.is_empty() => Some(json!({ "type": "input_text", "text": text })),
                        Part::Image { media_type, data, .. } => Some(input_image(media_type, data)),
                        _ => None,
                    })
                    .collect();
                if !parts.is_empty() {
                    out.push(json!({ "role": "user", "content": parts }));
                }
            }
            Role::Assistant => push_assistant(m, &req.model, &mut out),
            Role::Tool => {
                let text = m.text();
                let call_id = m.tool_call_id.clone().unwrap_or_default();
                out.push(json!({
                    "type": "function_call_output",
                    "call_id": call_id,
                    "output": if text.is_empty() { ::djg_l10n::t!("(无输出)").to_string() } else { text },
                }));
                let mut first = true;
                for p in &m.parts {
                    if let Part::Image { media_type, data, .. } = p {
                        if first {
                            pending_images
                                .push(json!({ "type": "input_text", "text": format!("Image(s) returned by tool call {call_id}:") }));
                            first = false;
                        }
                        pending_images.push(input_image(media_type, data));
                    }
                }
            }
        }
    }
    if !pending_images.is_empty() {
        out.push(json!({ "role": "user", "content": pending_images }));
    }
    out
}

fn push_assistant(m: &Message, model: &str, out: &mut Vec<Value>) {
    // 同一个模型产生的，按原来的输出项（含加密的推理项）原样放回
    if let Some(items) =
        own_data(m, PROTOCOL_OPENAI_RESPONSES, model).and_then(|d| d.get("items")).and_then(Value::as_array)
    {
        out.extend(items.iter().cloned());
        return;
    }
    let text = m.text();
    if !text.trim().is_empty() {
        out.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text }],
        }));
    }
    for c in &m.tool_calls {
        out.push(json!({
            "type": "function_call",
            "call_id": c.id,
            "name": c.name,
            "arguments": tool_args_string(c),
        }));
    }
}

// ---- 流式解析 ----

struct Tool {
    seq: usize,
    has_input: bool,
}

struct Decoder {
    model: String,
    done: bool,
    finish: Option<FinishReason>,
    usage: Option<Usage>,
    /// 输出项（去掉了服务端 id），按完成顺序；回传时原样放回。
    items: Vec<Value>,
    has_reasoning_item: bool,
    tools: HashMap<u64, Tool>,
    tool_count: usize,
    summary_parts: HashMap<u64, u64>,
}

impl Decoder {
    fn new(model: String) -> Self {
        Self {
            model,
            done: false,
            finish: None,
            usage: None,
            items: Vec::new(),
            has_reasoning_item: false,
            tools: HashMap::new(),
            tool_count: 0,
            summary_parts: HashMap::new(),
        }
    }

    fn read_usage(&mut self, u: &Value) {
        let get = |p: &str| u.pointer(p).and_then(Value::as_u64).unwrap_or(0);
        self.usage = Some(Usage {
            input_tokens: get("/input_tokens"),
            output_tokens: get("/output_tokens"),
            cache_read_tokens: get("/input_tokens_details/cached_tokens"),
            cache_read_reported: Some(
                u.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64).is_some(),
            ),
            cache_write_tokens: 0,
            reasoning_tokens: get("/output_tokens_details/reasoning_tokens"),
        });
    }

    /// 一个工具调用项开始了：登记并发出调用的 id 与名字。
    fn tool_started(&mut self, index: u64, item: &Value, out: &mut Vec<StreamChunk>) -> &mut Tool {
        let seq = self.tool_count;
        self.tool_count += 1;
        out.push(StreamChunk::ToolCallDelta {
            index: seq,
            id: item.get("call_id").and_then(Value::as_str).map(str::to_string),
            name: item.get("name").and_then(Value::as_str).map(str::to_string),
            arguments: String::new(),
        });
        self.tools.entry(index).or_insert(Tool { seq, has_input: false })
    }

    fn item_added(&mut self, index: u64, item: &Value, out: &mut Vec<StreamChunk>) {
        if item.get("type").and_then(Value::as_str) == Some("function_call") {
            self.tool_started(index, item, out);
        }
    }

    fn item_done(&mut self, index: u64, item: &Value, out: &mut Vec<StreamChunk>) {
        match item.get("type").and_then(Value::as_str) {
            Some("reasoning") => {
                // 没有加密内容就没法无状态地回传，这一项不存
                if let Some(enc) = item.get("encrypted_content").and_then(Value::as_str).filter(|e| !e.is_empty()) {
                    self.has_reasoning_item = true;
                    self.items.push(json!({
                        "type": "reasoning",
                        "summary": item.get("summary").cloned().unwrap_or_else(|| json!([])),
                        "encrypted_content": enc,
                    }));
                }
            }
            Some("message") => {
                let text: String = item
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter(|p| p.get("type").and_then(Value::as_str) == Some("output_text"))
                            .filter_map(|p| p.get("text").and_then(Value::as_str))
                            .collect()
                    })
                    .unwrap_or_default();
                if !text.trim().is_empty() {
                    self.items.push(json!({
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    }));
                }
            }
            Some("function_call") => {
                let args = item.get("arguments").and_then(Value::as_str).unwrap_or_default();
                // 没有 `added` 事件、或参数没有走过增量事件的（个别兼容服务），在这里一次补齐
                let known = self.tools.contains_key(&index);
                if !known {
                    self.tool_started(index, item, out);
                }
                if let Some(t) = self.tools.get_mut(&index)
                    && !t.has_input
                {
                    t.has_input = true;
                    out.push(StreamChunk::ToolCallDelta {
                        index: t.seq,
                        id: None,
                        name: None,
                        arguments: if args.is_empty() { "{}".to_string() } else { args.to_string() },
                    });
                }
                self.items.push(json!({
                    "type": "function_call",
                    "call_id": item.get("call_id").cloned().unwrap_or(Value::Null),
                    "name": item.get("name").cloned().unwrap_or(Value::Null),
                    "arguments": args,
                }));
            }
            _ => {}
        }
    }

    /// 收尾事件：记下用量，判断结束原因。
    fn complete(&mut self, resp: &Value, incomplete: bool) {
        if let Some(u) = resp.get("usage").filter(|u| u.is_object()) {
            self.read_usage(u);
        }
        let reason = resp.pointer("/incomplete_details/reason").and_then(Value::as_str);
        self.finish = Some(match (incomplete, reason) {
            (true, Some("content_filter")) => FinishReason::ContentFilter,
            (true, _) => FinishReason::Length,
            (false, _) if self.tool_count > 0 => FinishReason::ToolCalls,
            _ => FinishReason::Stop,
        });
        self.done = true;
    }
}

/// 失败事件与 `error` 事件里的 `code` / `message` → 错误类型。
fn failure(code: &str, message: String) -> LlmError {
    match code {
        "context_length_exceeded" => LlmError::ContextOverflow(message),
        "rate_limit_exceeded" => LlmError::RateLimit { message, retry_after: None },
        "insufficient_quota" => LlmError::BadRequest { status: 429, message },
        "invalid_api_key" | "invalid_organization" => LlmError::Auth(message),
        "server_error" | "service_unavailable" | "overloaded" => LlmError::Server { status: 503, message },
        "invalid_prompt" | "invalid_request_error" | "invalid_value" => classify(400, message, None),
        _ if looks_like_context_overflow(&message) => LlmError::ContextOverflow(message),
        _ => LlmError::Server { status: 500, message },
    }
}

impl SseDecoder for Decoder {
    fn event(&mut self, data: &str) -> Result<Vec<StreamChunk>, LlmError> {
        if data == "[DONE]" {
            self.done = true;
            return Ok(Vec::new());
        }
        let v: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Protocol(::djg_l10n::t!("无法解析流数据：{e}"; e: e)))?;
        let mut out = Vec::new();
        let index = v.get("output_index").and_then(Value::as_u64).unwrap_or(0);
        let delta = || v.get("delta").and_then(Value::as_str).filter(|d| !d.is_empty()).map(str::to_string);
        match v.get("type").and_then(Value::as_str).unwrap_or_default() {
            "response.output_item.added" => {
                if let Some(item) = v.get("item") {
                    self.item_added(index, item, &mut out);
                }
            }
            "response.output_item.done" => {
                if let Some(item) = v.get("item") {
                    self.item_done(index, item, &mut out);
                }
            }
            "response.output_text.delta" | "response.refusal.delta" => {
                if let Some(d) = delta() {
                    out.push(StreamChunk::Text(d));
                }
            }
            "response.reasoning_summary_part.added" => {
                // 第二段摘要起，与前一段隔开
                let part = v.get("summary_index").and_then(Value::as_u64).unwrap_or(0);
                let seen = self.summary_parts.entry(index).or_insert(part);
                if part > *seen {
                    *seen = part;
                    out.push(StreamChunk::Reasoning("\n\n".to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(d) = delta() {
                    out.push(StreamChunk::Reasoning(d));
                }
            }
            "response.function_call_arguments.delta" => {
                if let (Some(d), Some(t)) = (delta(), self.tools.get_mut(&index)) {
                    t.has_input = true;
                    out.push(StreamChunk::ToolCallDelta { index: t.seq, id: None, name: None, arguments: d });
                }
            }
            "response.completed" => {
                if let Some(r) = v.get("response") {
                    self.complete(r, false);
                }
            }
            "response.incomplete" => {
                if let Some(r) = v.get("response") {
                    self.complete(r, true);
                }
            }
            "response.failed" => {
                let err = v.pointer("/response/error").unwrap_or(&Value::Null);
                return Err(failure(
                    err.get("code").and_then(Value::as_str).unwrap_or_default(),
                    err.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or(::djg_l10n::t!("服务端返回了错误"))
                        .to_string(),
                ));
            }
            "error" => {
                // 顶层 error 事件：字段直接在事件上，也有包在 `error` 里的
                let err = v.get("error").filter(|e| e.is_object()).unwrap_or(&v);
                return Err(failure(
                    err.get("code").and_then(Value::as_str).unwrap_or_default(),
                    err.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or(::djg_l10n::t!("服务端返回了错误"))
                        .to_string(),
                ));
            }
            _ => {}
        }
        Ok(out)
    }

    fn done(&self) -> bool {
        self.done
    }

    fn finish(&mut self) -> Vec<StreamChunk> {
        let mut out = Vec::new();
        if self.has_reasoning_item {
            out.push(StreamChunk::ProviderData(json!({
                "protocol": PROTOCOL_OPENAI_RESPONSES,
                "model": self.model,
                "items": std::mem::take(&mut self.items),
            })));
        }
        if let Some(u) = self.usage.take() {
            out.push(StreamChunk::Usage(u));
        }
        out.push(StreamChunk::Finish(self.finish.take().unwrap_or(FinishReason::Stop)));
        out
    }
}

#[cfg(test)]
mod compact_tests {
    use super::*;
    use djg_core::ReasoningEffort;

    #[test]
    fn 原生压缩窗口完整回放并追加原消息() {
        let checkpoint = json!([
            {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "retained"}]},
            {"type": "compaction", "encrypted_content": "test"}
        ]);
        let mut summary = Message::user("local summary");
        summary.provider_data = Some(json!({"native_compaction":checkpoint}));
        let request = LlmRequest {
            model: "test".into(),
            system: "system".into(),
            messages: vec![summary, Message::user("next")],
            tools: vec![],
            max_tokens: None,
            limit_source: None,
            cache_hint: djg_core::llm::CacheHint::Default,
            cache_key: None,
            temperature: None,
            reasoning_effort: ReasoningEffort::Off,
        };
        let input = convert_input(&request);
        assert_eq!(&input[..2], checkpoint.as_array().unwrap().as_slice());
        assert_eq!(input[2]["content"][0]["text"], "next");
        assert!(!format!("{input:?}").contains("local summary"));
    }
}
