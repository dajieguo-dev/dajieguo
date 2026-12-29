//! Anthropic Messages 协议适配器（SSE 流式）。
//!
//! 除了 Anthropic 官方，也覆盖各家提供的 Anthropic 兼容入口（DeepSeek、Moonshot、智谱等的 `/anthropic`）。
//!
//! 要点：
//! - 必须给 `max_tokens`；开思考时 `budget_tokens` 要小于它，且至少 1024。
//! - 思考块带签名，工具循环里必须原样回传，所以每步的思考块存进消息的 `provider_data`。
//! - 缓存靠 `cache_control` 断点：系统提示词、工具清单、最后一条消息各打一个。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use djg_core::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, Message, ModelInfo, Part, ProviderConfig,
    ReasoningEffort, Role, StreamChunk, Usage,
};
use serde_json::{Value, json};

use crate::config::{ConfigStore, PROTOCOL_ANTHROPIC, guess_model_info};
use crate::llm_http::{
    Http, SseDecoder, classify, error_from_response_logged, explained, host_of, looks_like_context_overflow,
    model_info, own_data, safe_call_id, sse_stream_logged, tool_args_object, with_headers,
};

const API_VERSION: &str = "2023-06-01";
/// 这个协议必须带 `max_tokens`。估出来的上限被服务端拒了就换成它：几乎所有兼容服务都接受。
const SAFE_MAX_TOKENS: u32 = 8192;
/// 思考预算的下限（接口的要求）。
const MIN_THINKING_BUDGET: u32 = 1024;

pub struct Anthropic {
    http: Http,
}

impl Anthropic {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self { http: Http::new(config) }
    }
}

#[async_trait]
impl LlmAdapter for Anthropic {
    fn protocol(&self) -> &str {
        PROTOCOL_ANTHROPIC
    }

    async fn stream(&self, provider: &ProviderConfig, req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let (client, base) = self.http.prepare(provider)?;
        let limit = self.http.limit_for(provider, &req);
        let (body, thinking) = build_body(provider, &req, limit.sent.unwrap_or(SAFE_MAX_TOKENS));
        // 重试后用的是保守上限重拼的请求体，思考开关以最终成功的那个请求为准
        let thinking = std::sync::atomic::AtomicBool::new(thinking);
        let (resp, pending) = self
            .http
            .send_with_limit(
                provider,
                &req,
                limit,
                body,
                |body| {
                    let rb = client.post(endpoint(&base, "messages")).header("Accept", "text/event-stream").json(body);
                    crate::llm_http::with_model_headers(with_auth(rb, provider), provider, Some(&req.model))
                },
                // 思考预算必须小于 `max_tokens`，所以整个请求体按保守的上限重新拼，不能只改这一个字段
                |body| {
                    let (b, t) = build_body(provider, &req, SAFE_MAX_TOKENS);
                    *body = b;
                    thinking.store(t, std::sync::atomic::Ordering::SeqCst);
                },
            )
            .await?;
        if !resp.status().is_success() {
            return Err(explained(
                error_from_response_logged(resp, pending).await,
                limit.sent.filter(|_| !limit.estimated),
            ));
        }
        Ok(sse_stream_logged(
            resp,
            Decoder::new(req.model, thinking.load(std::sync::atomic::Ordering::SeqCst)),
            pending,
        ))
    }

    async fn list_models(&self, provider: &ProviderConfig) -> Result<Vec<ModelInfo>, LlmError> {
        let (client, base) = self.http.prepare(provider)?;
        let rb = client.get(format!("{}?limit=1000", endpoint(&base, "models"))).timeout(Duration::from_secs(20));
        let (resp, pending) = self
            .http
            .send_monitored(
                with_headers(with_auth(rb, provider), provider),
                provider,
                format!("{} /models", provider.name),
            )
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
        Ok(parse_model_list(&v))
    }
}

/// `{base}/v1/messages`；服务地址里已经带了 `/v1` 的就不再补。
fn endpoint(base: &str, path: &str) -> String {
    if base.ends_with("/v1") { format!("{base}/{path}") } else { format!("{base}/v1/{path}") }
}

/// 官方只认 `x-api-key`；各家兼容入口里有只认 `Authorization: Bearer` 的，两个都带上。
fn with_auth(rb: reqwest::RequestBuilder, provider: &ProviderConfig) -> reqwest::RequestBuilder {
    let mut rb = rb.header("anthropic-version", API_VERSION);
    if let Some(key) = &provider.api_key {
        rb = rb.header("x-api-key", key.as_str());
        if host_of(&provider.base_url) != "api.anthropic.com" {
            rb = rb.bearer_auth(key);
        }
    }
    rb
}

fn parse_model_list(v: &Value) -> Vec<ModelInfo> {
    let arr = v.get("data").and_then(Value::as_array).or_else(|| v.as_array()).cloned().unwrap_or_default();
    arr.iter()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?.to_string();
            let mut info = guess_model_info(&id);
            info.name = m.get("display_name").and_then(Value::as_str).map(str::to_string);
            // 较新的接口会直接给出上限与能力，给了就以它为准
            if let Some(n) = m.get("max_input_tokens").and_then(Value::as_u64) {
                info.context_window = Some(n);
            }
            if let Some(n) = m.get("max_tokens").and_then(Value::as_u64) {
                info.listed_max_output_tokens = u32::try_from(n).ok().filter(|n| *n > 0);
            }
            if let Some(b) = m.pointer("/capabilities/image_input/supported").and_then(Value::as_bool) {
                info.images = b;
            }
            if let Some(b) = m.pointer("/capabilities/thinking/supported").and_then(Value::as_bool) {
                info.reasoning = b;
            }
            if let Some(effort_obj) = m.pointer("/capabilities/effort").and_then(Value::as_object) {
                let mut efforts = Vec::new();
                for e in ReasoningEffort::ALL {
                    if effort_obj.get(e.as_str()).and_then(|v| v.get("supported").or(Some(v))).and_then(Value::as_bool)
                        == Some(true)
                    {
                        efforts.push(e);
                    }
                }
                if !efforts.is_empty() {
                    if info.reasoning && !efforts.contains(&ReasoningEffort::Off) {
                        efforts.insert(0, ReasoningEffort::Off);
                    }
                    info.reasoning_efforts = efforts;
                }
            }
            Some(info)
        })
        .collect()
}

// ---- 请求构造 ----

fn is_adaptive_thinking_model(model: &str) -> bool {
    let id = model.to_lowercase();
    const MARKERS: [&str; 6] = [
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "claude-opus-4-7",
        "claude-sonnet-4-7",
        "claude-opus-5",
        "claude-sonnet-5",
    ];
    MARKERS.iter().any(|m| id.contains(m))
}

fn thinking_budget(effort: ReasoningEffort) -> u32 {
    match effort {
        ReasoningEffort::Off => 0,
        ReasoningEffort::Low => 2_048,
        ReasoningEffort::Medium => 5_000,
        ReasoningEffort::High => 10_000,
        ReasoningEffort::XHigh => 20_000,
        ReasoningEffort::Max => 32_000,
    }
}

/// 返回（请求体，这次请求有没有开思考）。`max_tokens` 是请求体里带的输出上限，这个协议必须带。
fn build_body(provider: &ProviderConfig, req: &LlmRequest, max_tokens: u32) -> (Value, bool) {
    let info = model_info(provider, &req.model);
    let effort = req.reasoning_effort.clamp_to(&info.reasoning_efforts);
    let adaptive = is_adaptive_thinking_model(&req.model);
    let budget = thinking_budget(effort).min(max_tokens.saturating_sub(MIN_THINKING_BUDGET));
    let thinking = info.reasoning
        && effort != ReasoningEffort::Off
        && (adaptive || budget >= MIN_THINKING_BUDGET)
        && can_think(&req.messages, &req.model);

    let ttl_1h = provider.quirks.anthropic_cache_ttl_1h;
    let (mut system, mut messages) = convert_messages(req, thinking, ttl_1h);
    let cache = req.cache_hint != djg_core::llm::CacheHint::Disabled;
    if cache {
        mark_cache_point(&mut messages);
        let blocks = messages.last().and_then(|m| m["content"].as_array()).map_or(0, Vec::len);
        // 大批次会让前一个断点落在回看范围外，留一个断点给上一次用户输入。
        if blocks >= 20 {
            let prior = messages.iter_mut().rev().skip(1).find(|m| m["role"] == "user");
            if let Some(prior) = prior {
                mark_cache_point(std::slice::from_mut(prior));
                if system.len() > 1
                    && let Some(last) = system.last_mut().and_then(Value::as_object_mut)
                {
                    last.remove("cache_control");
                }
            }
        }
    }

    let mut body = json!({
        "model": req.model,
        "max_tokens": max_tokens,
        "stream": true,
        "messages": messages,
    });
    if !system.is_empty() {
        body["system"] = Value::Array(system);
    }
    if !req.tools.is_empty() {
        let mut tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({ "name": t.name, "description": t.description, "input_schema": t.parameters }))
            .collect();
        if cache && let Some(last) = tools.last_mut() {
            last["cache_control"] = cache_control(ttl_1h);
        }
        body["tools"] = Value::Array(tools);
    }
    if thinking {
        if adaptive {
            body["thinking"] = json!({ "type": "adaptive" });
            body["output_config"] = json!({ "effort": effort.as_str() });
        } else {
            body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        }
    } else if let Some(t) = req.temperature {
        // 开思考时不能指定温度
        body["temperature"] = json!(t);
    }
    (body, thinking)
}

/// 当前这一轮（最后一条用户消息之后）里每个带工具调用的助手消息，都得带着原来的思考块回去，
/// 接口才肯在开思考时接受；缺了（换过模型、思考是之后才打开的……）就这一次不开思考。
fn can_think(messages: &[Message], model: &str) -> bool {
    for m in messages.iter().rev() {
        match m.role {
            Role::Tool => {}
            Role::Assistant => {
                if !m.tool_calls.is_empty() && stored_thinking(m, model).is_none() {
                    return false;
                }
            }
            _ => break,
        }
    }
    true
}

fn stored_thinking<'a>(m: &'a Message, model: &str) -> Option<&'a Vec<Value>> {
    own_data(m, PROTOCOL_ANTHROPIC, model)?.get("thinking")?.as_array().filter(|a| !a.is_empty())
}

fn text_block(text: &str) -> Value {
    json!({ "type": "text", "text": text })
}

fn image_block(media_type: &str, data: &str) -> Value {
    json!({ "type": "image", "source": { "type": "base64", "media_type": media_type, "data": data } })
}

fn cache_control(ttl_1h: bool) -> Value {
    if ttl_1h { json!({ "type": "ephemeral", "ttl": "1h" }) } else { json!({ "type": "ephemeral" }) }
}

/// 返回（系统提示词块，对话消息）。
fn convert_messages(req: &LlmRequest, thinking: bool, ttl_1h: bool) -> (Vec<Value>, Vec<Value>) {
    let mut system: Vec<Value> = Vec::new();
    let mut split_system = false;
    if !req.system.trim().is_empty() {
        if let djg_core::llm::CacheHint::SystemPrefix(at) = req.cache_hint
            && at < req.system.len()
            && req.system.is_char_boundary(at)
        {
            let (stable, dynamic) = req.system.split_at(at);
            let mut block = text_block(stable);
            block["cache_control"] = cache_control(ttl_1h);
            system.push(block);
            system.push(text_block(dynamic));
            split_system = true;
        } else {
            system.push(text_block(&req.system));
        }
    }
    let mut out: Vec<Value> = Vec::with_capacity(req.messages.len());
    for m in &req.messages {
        let (role, blocks) = match m.role {
            Role::System => {
                let t = m.text();
                if !t.trim().is_empty() {
                    system.push(text_block(&t));
                }
                continue;
            }
            Role::User => ("user", user_blocks(m)),
            Role::Tool => ("user", vec![tool_result_block(m)]),
            Role::Assistant => ("assistant", assistant_blocks(m, &req.model, thinking)),
        };
        if blocks.is_empty() {
            continue;
        }
        // 连续同角色的消息并成一条：同一批工具结果必须在同一条用户消息里
        match out.last_mut() {
            Some(prev) if prev["role"] == role => {
                if let Some(arr) = prev["content"].as_array_mut() {
                    arr.extend(blocks);
                }
            }
            _ => out.push(json!({ "role": role, "content": blocks })),
        }
    }
    // 工具结果必须排在同一条用户消息的最前面
    for m in &mut out {
        if m["role"] == "user"
            && let Some(arr) = m["content"].as_array_mut()
        {
            arr.sort_by_key(|b| b["type"] != "tool_result");
        }
    }
    if req.cache_hint != djg_core::llm::CacheHint::Disabled
        && let Some(last) = system.last_mut()
    {
        // 若 system 已拆分为「稳定前缀 + 动态尾部」，动态尾部固定用 5m（符合 Anthropic 1h 断点必须在 5m 之前的约束）。
        last["cache_control"] = cache_control(ttl_1h && !split_system);
    }
    (system, out)
}

fn user_blocks(m: &Message) -> Vec<Value> {
    let mut blocks: Vec<Value> = m
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Text { text } if !text.trim().is_empty() => Some(text_block(text)),
            Part::Image { media_type, data, .. } => Some(image_block(media_type, data)),
            _ => None,
        })
        .collect();
    if blocks.is_empty() {
        blocks.push(text_block(::djg_l10n::t!("(空消息)")));
    }
    blocks
}

fn tool_result_block(m: &Message) -> Value {
    let text = m.text();
    let text = if text.trim().is_empty() { ::djg_l10n::t!("(无输出)").to_string() } else { text };
    let images: Vec<Value> = m
        .parts
        .iter()
        .filter_map(|p| match p {
            Part::Image { media_type, data, .. } => Some(image_block(media_type, data)),
            _ => None,
        })
        .collect();
    // 没有图片时用纯文本：兼容入口大多只认这一种写法
    let content = if images.is_empty() {
        Value::String(text)
    } else {
        let mut parts = vec![text_block(&text)];
        parts.extend(images);
        Value::Array(parts)
    };
    json!({
        "type": "tool_result",
        "tool_use_id": safe_call_id(m.tool_call_id.as_deref().unwrap_or_default()),
        "content": content,
    })
}

fn assistant_blocks(m: &Message, model: &str, thinking: bool) -> Vec<Value> {
    let mut blocks: Vec<Value> = Vec::new();
    if thinking && let Some(stored) = stored_thinking(m, model) {
        blocks.extend(stored.iter().cloned());
    }
    let text = m.text();
    if !text.trim().is_empty() {
        blocks.push(text_block(&text));
    }
    for c in &m.tool_calls {
        blocks.push(json!({
            "type": "tool_use",
            "id": safe_call_id(&c.id),
            "name": c.name,
            "input": tool_args_object(&c.arguments),
        }));
    }
    blocks
}

/// 在最后一条消息的最后一块上打缓存断点：下一步请求的前缀就能命中这一步写下的缓存。
fn mark_cache_point(messages: &mut [Value]) {
    if let Some(last) = messages.last_mut()
        && let Some(block) = last["content"].as_array_mut().and_then(|a| a.last_mut())
    {
        block["cache_control"] = json!({ "type": "ephemeral" });
    }
}

// ---- 流式解析 ----

enum Block {
    Text,
    Thinking {
        text: String,
        signature: String,
    },
    Tool {
        seq: usize,
        has_input: bool,
    },
    /// 不认识的块（服务端工具之类），内容直接忽略
    Other,
}

struct Decoder {
    model: String,
    thinking: bool,
    done: bool,
    finish: Option<FinishReason>,
    usage: Usage,
    /// 服务端给过用量。没给过就不发用量，记账时算「用量未知」，而不是「零 token」。
    usage_seen: bool,
    input: u64,
    cache_read: u64,
    cache_write: u64,
    blocks: HashMap<u64, Block>,
    /// 这一步产生的思考块（含加密的 `redacted_thinking`），按出现顺序。
    thinking_blocks: Vec<Value>,
    tools: usize,
}

impl Decoder {
    fn new(model: String, thinking: bool) -> Self {
        Self {
            model,
            thinking,
            done: false,
            finish: None,
            usage: Usage::default(),
            usage_seen: false,
            input: 0,
            cache_read: 0,
            cache_write: 0,
            blocks: HashMap::new(),
            thinking_blocks: Vec::new(),
            tools: 0,
        }
    }

    fn read_usage(&mut self, u: &Value) {
        let get = |k: &str| u.get(k).and_then(Value::as_u64);
        self.usage_seen = true;
        if let Some(n) = get("input_tokens") {
            self.input = n;
        }
        if let Some(n) = get("cache_read_input_tokens") {
            self.cache_read = n;
            self.usage.cache_read_reported = Some(true);
        }
        if let Some(n) = get("cache_creation_input_tokens") {
            self.cache_write = n;
        }
        if let Some(n) = get("output_tokens") {
            self.usage.output_tokens = n;
        }
    }

    fn block_start(&mut self, index: u64, cb: &Value, out: &mut Vec<StreamChunk>) {
        let block = match cb.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(t) = cb.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    out.push(StreamChunk::Text(t.to_string()));
                }
                Block::Text
            }
            Some("thinking") => {
                let text = cb.get("thinking").and_then(Value::as_str).unwrap_or_default().to_string();
                if !text.is_empty() {
                    out.push(StreamChunk::Reasoning(text.clone()));
                }
                let signature = cb.get("signature").and_then(Value::as_str).unwrap_or_default().to_string();
                Block::Thinking { text, signature }
            }
            Some("redacted_thinking") => {
                self.thinking_blocks.push(json!({
                    "type": "redacted_thinking",
                    "data": cb.get("data").and_then(Value::as_str).unwrap_or_default(),
                }));
                Block::Other
            }
            Some("tool_use") => {
                let seq = self.tools;
                self.tools += 1;
                // 标准做法是 `input` 先给空对象、参数靠后面的增量；个别兼容服务会一次给全
                let whole =
                    cb.get("input").filter(|i| i.as_object().is_some_and(|o| !o.is_empty())).map(Value::to_string);
                out.push(StreamChunk::ToolCallDelta {
                    index: seq,
                    id: cb.get("id").and_then(Value::as_str).map(str::to_string),
                    name: cb.get("name").and_then(Value::as_str).map(str::to_string),
                    arguments: whole.clone().unwrap_or_default(),
                });
                Block::Tool { seq, has_input: whole.is_some() }
            }
            _ => Block::Other,
        };
        self.blocks.insert(index, block);
    }

    fn block_delta(&mut self, index: u64, delta: &Value, out: &mut Vec<StreamChunk>) {
        match (delta.get("type").and_then(Value::as_str), self.blocks.get_mut(&index)) {
            (Some("text_delta"), _) => {
                if let Some(t) = delta.get("text").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    out.push(StreamChunk::Text(t.to_string()));
                }
            }
            (Some("thinking_delta"), Some(Block::Thinking { text, .. })) => {
                if let Some(t) = delta.get("thinking").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                    text.push_str(t);
                    out.push(StreamChunk::Reasoning(t.to_string()));
                }
            }
            (Some("signature_delta"), Some(Block::Thinking { signature, .. })) => {
                if let Some(s) = delta.get("signature").and_then(Value::as_str) {
                    signature.push_str(s);
                }
            }
            (Some("input_json_delta"), Some(Block::Tool { seq, has_input })) => {
                let partial = delta.get("partial_json").and_then(Value::as_str).unwrap_or_default();
                if !partial.is_empty() {
                    *has_input = true;
                    out.push(StreamChunk::ToolCallDelta {
                        index: *seq,
                        id: None,
                        name: None,
                        arguments: partial.to_string(),
                    });
                }
            }
            _ => {}
        }
    }

    fn block_stop(&mut self, index: u64, out: &mut Vec<StreamChunk>) {
        match self.blocks.remove(&index) {
            Some(Block::Thinking { text, signature }) => {
                // 没有签名的思考块回传时会被拒绝，不如不存
                if !signature.is_empty() {
                    self.thinking_blocks.push(json!({ "type": "thinking", "thinking": text, "signature": signature }));
                }
            }
            Some(Block::Tool { seq, has_input: false }) => {
                // 没有参数的工具调用，接口一个增量也不发
                out.push(StreamChunk::ToolCallDelta { index: seq, id: None, name: None, arguments: "{}".to_string() });
            }
            _ => {}
        }
    }
}

fn stop_reason(reason: &str) -> Result<FinishReason, LlmError> {
    Ok(match reason {
        "end_turn" | "stop_sequence" | "pause_turn" => FinishReason::Stop,
        "tool_use" => FinishReason::ToolCalls,
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        "refusal" => FinishReason::ContentFilter,
        other => {
            return Err(LlmError::Server {
                status: 503,
                message: ::djg_l10n::t!("模型因「{other}」提前终止"; other: other),
            });
        }
    })
}

/// 流里的 `error` 事件 → 错误类型。
fn stream_error(err: &Value) -> LlmError {
    let message = err.get("message").and_then(Value::as_str).unwrap_or(::djg_l10n::t!("服务端返回了错误")).to_string();
    match err.get("type").and_then(Value::as_str).unwrap_or_default() {
        "overloaded_error" => LlmError::Server { status: 529, message },
        "rate_limit_error" => LlmError::RateLimit { message, retry_after: None },
        "authentication_error" | "permission_error" => LlmError::Auth(message),
        "invalid_request_error" if looks_like_context_overflow(&message) => LlmError::ContextOverflow(message),
        "invalid_request_error" | "not_found_error" | "request_too_large" => classify(400, message, None),
        _ => LlmError::Server { status: 500, message },
    }
}

impl SseDecoder for Decoder {
    fn event(&mut self, data: &str) -> Result<Vec<StreamChunk>, LlmError> {
        let v: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Protocol(::djg_l10n::t!("无法解析流数据：{e}"; e: e)))?;
        let mut out = Vec::new();
        let index = v.get("index").and_then(Value::as_u64).unwrap_or(0);
        match v.get("type").and_then(Value::as_str).unwrap_or_default() {
            "message_start" => {
                if let Some(u) = v.pointer("/message/usage") {
                    self.read_usage(u);
                }
            }
            "content_block_start" => {
                if let Some(cb) = v.get("content_block") {
                    self.block_start(index, cb, &mut out);
                }
            }
            "content_block_delta" => {
                if let Some(d) = v.get("delta") {
                    self.block_delta(index, d, &mut out);
                }
            }
            "content_block_stop" => self.block_stop(index, &mut out),
            "message_delta" => {
                if let Some(r) = v.pointer("/delta/stop_reason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    self.finish = Some(stop_reason(r)?);
                }
                if let Some(u) = v.get("usage") {
                    self.read_usage(u);
                }
            }
            "message_stop" => self.done = true,
            "error" => return Err(stream_error(v.get("error").unwrap_or(&Value::Null))),
            _ => {}
        }
        Ok(out)
    }

    fn done(&self) -> bool {
        self.done
    }

    /// 个别兼容服务不发 `message_stop`，给过结束原因就算完整。
    fn finished(&self) -> bool {
        self.done || self.finish.is_some()
    }

    fn finish(&mut self) -> Vec<StreamChunk> {
        let mut out = Vec::new();
        if self.thinking && !self.thinking_blocks.is_empty() {
            out.push(StreamChunk::ProviderData(json!({
                "protocol": PROTOCOL_ANTHROPIC,
                "model": self.model,
                "thinking": std::mem::take(&mut self.thinking_blocks),
            })));
        }
        if self.usage_seen {
            // 接口里的 input_tokens 不含缓存部分；统一成「全部输入」
            self.usage.input_tokens = self.input + self.cache_read + self.cache_write;
            self.usage.cache_read_tokens = self.cache_read;
            self.usage.cache_write_tokens = self.cache_write;
            out.push(StreamChunk::Usage(self.usage));
        }
        out.push(StreamChunk::Finish(self.finish.take().unwrap_or(FinishReason::Stop)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 模型列表里的输出上限算服务端报的() {
        let listed = parse_model_list(&json!({"data": [
            {"id": "claude-sonnet-4-5", "max_input_tokens": 200000, "max_tokens": 64000},
            {"id": "some-model"}
        ]}));
        let limit = |id: &str| listed.iter().find(|m| m.id == id).and_then(|m| m.listed_max_output_tokens);
        assert_eq!(limit("claude-sonnet-4-5"), Some(64_000));
        assert_eq!(limit("some-model"), None);
    }
}
