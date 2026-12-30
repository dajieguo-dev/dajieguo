//! OpenAI Chat Completions 协议适配器（SSE 流式）。
//!
//! 覆盖 DeepSeek（`thinking`/`reasoning_effort`、`reasoning_content` 回传、缓存命中统计）
//! 以及各类 OpenAI 兼容服务。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use djg_core::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, Message, ModelInfo, Part, ProviderConfig,
    ReasoningEffort, Role, StreamChunk, ToolCall, Usage,
};
use serde_json::{Value, json};

use crate::config::{ConfigStore, PROTOCOL_OPENAI_CHAT, guess_model_info};
use crate::llm_http::{
    Http, SseDecoder, data_url, error_from_response_logged, explained, looks_like_context_overflow, sse_stream_logged,
    with_headers,
};

pub struct OpenAiChat {
    http: Http,
}

impl OpenAiChat {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self { http: Http::new(config) }
    }
}

#[async_trait]
impl LlmAdapter for OpenAiChat {
    fn protocol(&self) -> &str {
        PROTOCOL_OPENAI_CHAT
    }

    async fn stream(&self, provider: &ProviderConfig, req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let (client, base) = self.http.prepare(provider)?;
        let limit = self.http.limit_for(provider, &req);
        let field = provider.quirks.max_tokens_field.as_str();
        let (resp, pending) = self
            .http
            .send_with_limit(
                provider,
                &req,
                limit,
                build_body(provider, &req, limit.sent),
                |body| {
                    let mut rb = client
                        .post(format!("{base}/chat/completions"))
                        .header("Accept", "text/event-stream")
                        .json(body);
                    if let Some(k) = &provider.api_key {
                        rb = rb.bearer_auth(k);
                    }
                    crate::llm_http::with_model_headers(rb, provider, Some(&req.model))
                },
                // 退让就是不带这个字段，让服务端用自己的默认值
                |body| {
                    if let Some(object) = body.as_object_mut() {
                        object.remove(field);
                    }
                },
            )
            .await?;
        if !resp.status().is_success() {
            return Err(explained(
                error_from_response_logged(resp, pending).await,
                limit.sent.filter(|_| !limit.estimated),
            ));
        }
        Ok(sse_stream_logged(resp, Translator::default(), pending))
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
        // 兼容接口背后什么模型都可能有，上下文与输出上限只信服务端自己报的：
        // 凭名字猜的话，o 系列、gpt-5 不认 `max_tokens`，代理转发的模型窗口也可能比名字暗示的小
        Ok(parse_model_list(&v, false))
    }
}

/// OpenAI 风格的 `/models` 应答 → 模型清单。OpenAI Responses 协议用的是同一个接口，所以公开给它用。
/// `guess_limits` 为真时，服务端没报的上下文窗口与单次输出上限，凭模型名补上。
pub fn parse_model_list(v: &Value, guess_limits: bool) -> Vec<ModelInfo> {
    let arr = v.get("data").and_then(Value::as_array).or_else(|| v.as_array()).cloned().unwrap_or_default();
    let mut models: Vec<ModelInfo> = arr
        .iter()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?.to_string();
            let ctx = ["context_length", "context_window", "max_model_len"]
                .iter()
                .find_map(|k| m.get(*k).and_then(Value::as_u64));
            let mut info = guess_model_info(&id);
            info.name = m.get("name").and_then(Value::as_str).map(str::to_string);
            if ctx.is_some() || !guess_limits {
                info.context_window = ctx;
            }
            if !guess_limits {
                info.max_output_tokens = None;
            }
            // 服务端自己报了输出上限的（Groq 在最外层，OpenRouter 在 `top_provider` 里）记下来，用的时候以它为准
            info.listed_max_output_tokens = listed_output_tokens(m);
            // OpenRouter 这类服务会直接写明输入模态；没写的凭名字猜
            if let Some(modalities) = m.pointer("/architecture/input_modalities").and_then(Value::as_array) {
                info.images = modalities.iter().any(|x| x.as_str() == Some("image"));
            }
            // 服务商若直接报了支持的思考档位，记录下来（兼容 OpenAI / OpenRouter / models.dev 风格）
            info.reasoning_efforts = parse_reasoning_efforts(m);
            Some(info)
        })
        .collect();
    models.sort_by(|a, b| a.id.cmp(&b.id));
    models
}

/// 从 `/models` 的单条记录里提取支持的思考档位（顺序按强弱排好并去重）。
fn parse_reasoning_efforts(model: &Value) -> Vec<ReasoningEffort> {
    let raw = model
        .get("reasoning_efforts")
        .or_else(|| model.get("supported_reasoning_efforts"))
        .or_else(|| model.get("thinking_levels"))
        .or_else(|| model.pointer("/capabilities/reasoning/effort"))
        .or_else(|| model.pointer("/capabilities/effort"))
        .and_then(Value::as_array);
    let Some(arr) = raw else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for v in arr {
        if let Some(s) = v.as_str()
            && let Some(e) = ReasoningEffort::from_api_str(s)
            && !out.contains(&e)
        {
            out.push(e);
        }
    }
    out.sort_by_key(ReasoningEffort::rank);
    out
}

/// OpenAI 风格的模型条目里，服务端报的单次输出上限。各家字段名不一样，这两个名字最常见。
fn listed_output_tokens(model: &Value) -> Option<u32> {
    const FIELDS: [&str; 2] = ["max_completion_tokens", "max_output_tokens"];
    FIELDS
        .iter()
        .find_map(|key| model.get(*key).and_then(Value::as_u64))
        .or_else(|| {
            FIELDS.iter().find_map(|key| model.pointer(&format!("/top_provider/{key}")).and_then(Value::as_u64))
        })
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0)
}

// ---- 请求构造 ----

/// `max_tokens` 是请求体里带的输出上限，`None` 就不带。
fn build_body(provider: &ProviderConfig, req: &LlmRequest, max_tokens: Option<u32>) -> Value {
    let q = &provider.quirks;
    let mut messages: Vec<Value> = Vec::with_capacity(req.messages.len() + 1);
    if !req.system.is_empty() {
        messages.push(json!({ "role": "system", "content": req.system }));
    }
    // 聊天补全协议里工具消息只能带文字：工具返回的图片，等这一批工具消息发完，再用一条用户消息补上。
    let mut pending_images: Vec<Value> = Vec::new();
    for m in &req.messages {
        if m.role != Role::Tool {
            flush_tool_images(&mut messages, &mut pending_images);
        }
        messages.push(convert_message(m, q.send_reasoning));
        if m.role == Role::Tool {
            collect_tool_images(m, &mut pending_images);
        }
    }
    flush_tool_images(&mut messages, &mut pending_images);
    let mut body = json!({
        "model": req.model,
        "messages": messages,
        "stream": true,
    });
    if q.stream_usage {
        body["stream_options"] = json!({ "include_usage": true });
    }
    if !req.tools.is_empty() {
        body["tools"] = Value::Array(
            req.tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect(),
        );
    }
    if let Some(mt) = max_tokens {
        body[q.max_tokens_field.as_str()] = json!(mt);
    }
    if let Some(t) = req.temperature {
        body["temperature"] = json!(t);
    }
    if q.thinking_param {
        let info = crate::llm_http::model_info(provider, &req.model);
        let mut effort = req.reasoning_effort.clamp_to(&info.reasoning_efforts);
        // DeepSeek 官方目前只支持 none / low / high / max
        if req.model.to_lowercase().contains("deepseek") {
            effort = match effort {
                ReasoningEffort::Medium => ReasoningEffort::High,
                ReasoningEffort::XHigh => ReasoningEffort::Max,
                other => other,
            };
        }
        match effort {
            ReasoningEffort::Off => {
                body["thinking"] = json!({ "type": "disabled" });
            }
            effort => {
                body["thinking"] = json!({ "type": "enabled" });
                body["reasoning_effort"] = json!(effort.as_str());
            }
        }
    }
    if req.cache_hint != djg_core::llm::CacheHint::Disabled
        && let Some(key) = req.cache_key.as_deref().filter(|k| !k.is_empty())
        && (q.prompt_cache_key || crate::llm_http::host_of(&provider.base_url) == "api.openai.com")
    {
        body["prompt_cache_key"] = json!(key);
    }
    if req.cache_hint != djg_core::llm::CacheHint::Disabled
        && let Some(retention) = q.prompt_cache_retention.as_deref().filter(|r| !r.is_empty())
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

fn image_url_part(media_type: &str, data: &str) -> Value {
    json!({ "type": "image_url", "image_url": { "url": data_url(media_type, data) } })
}

/// 一条工具消息里的图片（连同它属于哪个调用的说明）追加到 `out`。
fn collect_tool_images(m: &Message, out: &mut Vec<Value>) {
    let mut first = true;
    for p in &m.parts {
        if let Part::Image { media_type, data, .. } = p {
            if first {
                let id = m.tool_call_id.as_deref().unwrap_or_default();
                out.push(json!({ "type": "text", "text": format!("Image(s) returned by tool call {id}:") }));
                first = false;
            }
            out.push(image_url_part(media_type, data));
        }
    }
}

fn flush_tool_images(messages: &mut Vec<Value>, pending: &mut Vec<Value>) {
    if !pending.is_empty() {
        messages.push(json!({ "role": "user", "content": std::mem::take(pending) }));
    }
}

fn convert_message(m: &Message, send_reasoning: bool) -> Value {
    match m.role {
        Role::System => json!({ "role": "system", "content": m.text() }),
        Role::User => {
            let has_image = m.parts.iter().any(|p| matches!(p, Part::Image { .. }));
            if has_image {
                let parts: Vec<Value> = m
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text { text } => Some(json!({ "type": "text", "text": text })),
                        Part::Image { media_type, data, .. } => Some(image_url_part(media_type, data)),
                        // 引用只会出现在工具结果里
                        Part::ImageRef { .. } => None,
                    })
                    .collect();
                json!({ "role": "user", "content": parts })
            } else {
                json!({ "role": "user", "content": m.text() })
            }
        }
        Role::Assistant => {
            let mut v = json!({ "role": "assistant", "content": m.text() });
            if send_reasoning && let Some(r) = &m.reasoning {
                v["reasoning_content"] = json!(r);
            }
            if !m.tool_calls.is_empty() {
                v["tool_calls"] = Value::Array(
                    m.tool_calls
                        .iter()
                        .map(|c| {
                            json!({
                                "id": c.id,
                                "type": "function",
                                "function": { "name": c.name, "arguments": tool_args_string(c) }
                            })
                        })
                        .collect(),
                );
            }
            v
        }
        Role::Tool => {
            let text = m.text();
            json!({
                "role": "tool",
                "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
                "content": if text.is_empty() { ::djg_l10n::t!("(无输出)").to_string() } else { text },
            })
        }
    }
}

// ---- 流式解析 ----

#[derive(Default)]
struct Translator {
    done: bool,
    finish: Option<FinishReason>,
    usage: Option<Usage>,
    last_index: usize,
    next_index: usize,
    seen_tool_ids: Vec<String>,
    tool_id_indices: std::collections::HashMap<String, usize>,
}

fn parse_usage(u: &Value) -> Usage {
    let get = |k: &str| u.get(k).and_then(Value::as_u64);
    let cache_read = get("prompt_cache_hit_tokens")
        .or_else(|| u.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64));
    Usage {
        input_tokens: get("prompt_tokens").or_else(|| get("input_tokens")).unwrap_or(0),
        output_tokens: get("completion_tokens").or_else(|| get("output_tokens")).unwrap_or(0),
        cache_read_tokens: cache_read.unwrap_or_default(),
        cache_read_reported: Some(cache_read.is_some()),
        cache_write_tokens: 0,
        reasoning_tokens: u.pointer("/completion_tokens_details/reasoning_tokens").and_then(Value::as_u64).unwrap_or(0),
    }
}

fn map_finish(reason: &str) -> Result<FinishReason, LlmError> {
    Ok(match reason {
        "stop" | "end_turn" => FinishReason::Stop,
        "tool_calls" | "function_call" | "tool_use" => FinishReason::ToolCalls,
        "length" | "max_tokens" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        other => {
            return Err(LlmError::Server {
                status: 503,
                message: ::djg_l10n::t!("模型因「{other}」提前终止"; other: other),
            });
        }
    })
}

impl Translator {
    fn translate(&mut self, v: &Value) -> Result<Vec<StreamChunk>, LlmError> {
        if let Some(err) = v.get("error").filter(|e| !e.is_null()) {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .or_else(|| err.as_str())
                .unwrap_or(::djg_l10n::t!("服务端返回了错误"))
                .to_string();
            return Err(if looks_like_context_overflow(&message) {
                LlmError::ContextOverflow(message)
            } else {
                LlmError::Server { status: 500, message }
            });
        }
        let mut out = Vec::new();
        if let Some(u) = v.get("usage").filter(|u| u.is_object()) {
            self.usage = Some(parse_usage(u));
        }
        let Some(choices) = v.get("choices").and_then(Value::as_array) else {
            return Ok(out);
        };
        for choice in choices {
            let delta = choice.get("delta").unwrap_or(&Value::Null);
            let reasoning = delta
                .get("reasoning_content")
                .and_then(Value::as_str)
                .or_else(|| delta.get("reasoning").and_then(Value::as_str));
            if let Some(r) = reasoning.filter(|r| !r.is_empty()) {
                out.push(StreamChunk::Reasoning(r.to_string()));
            }
            if let Some(t) = delta.get("content").and_then(Value::as_str).filter(|t| !t.is_empty()) {
                out.push(StreamChunk::Text(t.to_string()));
            }
            if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in calls {
                    let id = tc.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
                    let index = match tc.get("index").and_then(Value::as_u64) {
                        Some(i) => i as usize,
                        None => match &id {
                            // 没有 index 的服务：记住每个 id 对应的下标，交错续片才能归回原工具。
                            Some(id) => match self.tool_id_indices.get(id) {
                                Some(&i) => i,
                                None => {
                                    let i = self.next_index;
                                    self.tool_id_indices.insert(id.clone(), i);
                                    i
                                }
                            },
                            None => self.last_index,
                        },
                    };
                    if let Some(id) = &id
                        && !self.seen_tool_ids.contains(id)
                    {
                        self.seen_tool_ids.push(id.clone());
                        self.tool_id_indices.entry(id.clone()).or_insert(index);
                        self.next_index = self.next_index.max(index + 1);
                    }
                    self.last_index = index;
                    let name = tc
                        .pointer("/function/name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    let arguments = tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("").to_string();
                    out.push(StreamChunk::ToolCallDelta { index, id, name, arguments });
                }
            }
            if let Some(fr) = choice.get("finish_reason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.finish = Some(map_finish(fr)?);
            }
        }
        Ok(out)
    }
}

impl SseDecoder for Translator {
    fn event(&mut self, data: &str) -> Result<Vec<StreamChunk>, LlmError> {
        if data == "[DONE]" {
            self.done = true;
            return Ok(Vec::new());
        }
        let value: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Protocol(::djg_l10n::t!("无法解析流数据：{e}"; e: e)))?;
        self.translate(&value)
    }

    fn done(&self) -> bool {
        self.done
    }

    /// 有些服务不发 `[DONE]`，只要给过结束原因就算完整。
    fn finished(&self) -> bool {
        self.done || self.finish.is_some()
    }

    /// 流结束时：先 usage，后 finish。
    fn finish(&mut self) -> Vec<StreamChunk> {
        let mut out = Vec::new();
        if let Some(u) = self.usage.take() {
            out.push(StreamChunk::Usage(u));
        }
        out.push(StreamChunk::Finish(self.finish.take().unwrap_or(FinishReason::Stop)));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 模型列表里服务端报的输出上限记下来_没报的不编() {
        let listed = parse_model_list(
            &json!({"data": [
                {"id": "openai/gpt-4o", "context_length": 128000, "top_provider": {"max_completion_tokens": 16384}},
                {"id": "llama-3.3-70b", "context_window": 131072, "max_completion_tokens": 32768},
                {"id": "gpt-4o", "max_output_tokens": null},
                {"id": "weird", "max_output_tokens": -1}
            ]}),
            false,
        );
        let limit = |id: &str| listed.iter().find(|m| m.id == id).and_then(|m| m.listed_max_output_tokens);
        assert_eq!(limit("openai/gpt-4o"), Some(16_384));
        assert_eq!(limit("llama-3.3-70b"), Some(32_768));
        assert_eq!(limit("gpt-4o"), None);
        assert_eq!(limit("weird"), None);
        // 兼容接口仍然是：不凭名字把输出上限填进配置，用的时候再估
        assert!(listed.iter().all(|m| m.max_output_tokens.is_none()));
    }
}
