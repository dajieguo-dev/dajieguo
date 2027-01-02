//! Anthropic Messages 线协议：入站解析、流式 SSE 编码、非流式聚合与透传用量嗅探。

use djg_core::{
    CacheHint, ChunkStream, FinishReason, LlmError, LlmRequest, Message, Part, ReasoningEffort, Role, StreamChunk,
    ToolCall, ToolSchema, Usage,
};
use futures::StreamExt as _;
use serde_json::{Value, json};

use super::openai_chat::effort_from_budget;
use super::{
    GatewayBody, GatewayRequest, ToolCallAccum, apply_tool_call_delta, new_resp_id, parse_args_object,
    push_system_line, sse_frame, stream_body,
};

pub fn parse(body: &[u8]) -> Result<GatewayRequest, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| ::djg_l10n::t!("请求 JSON 无效：{e}"; e: e))?;
    if !v.is_object() {
        return Err(::djg_l10n::t!("请求体必须是 JSON 对象。").to_string());
    }
    let model = v.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let max_tokens = v.get("max_tokens").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0);
    let temperature = v.get("temperature").and_then(Value::as_f64).filter(|f| f.is_finite()).map(|f| f as f32);

    let reasoning_effort = if let Some(s) = v.pointer("/output_config/effort").and_then(Value::as_str)
        && let Some(e) = ReasoningEffort::from_api_str(s)
    {
        e
    } else if let Some(th) = v.get("thinking") {
        match th.get("type").and_then(Value::as_str) {
            Some("disabled") => ReasoningEffort::Off,
            Some("enabled") => effort_from_budget(th.get("budget_tokens").and_then(Value::as_u64).unwrap_or(4096)),
            _ => ReasoningEffort::High,
        }
    } else {
        ReasoningEffort::High
    };

    let mut system = String::new();
    match v.get("system") {
        Some(Value::String(s)) => push_system_line(&mut system, s),
        Some(Value::Array(arr)) => {
            for b in arr {
                if let Some(t) = b.get("text").and_then(Value::as_str) {
                    push_system_line(&mut system, t);
                }
            }
        }
        _ => {}
    }

    let mut messages = Vec::new();
    if let Some(arr) = v.get("messages").and_then(Value::as_array) {
        for item in arr {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            match item.get("content") {
                Some(Value::String(s)) => {
                    if role == "assistant" {
                        messages.push(Message::assistant(s.clone()));
                    } else {
                        messages.push(Message::user(s.clone()));
                    }
                }
                Some(Value::Array(blocks)) => {
                    let mut parts = Vec::new();
                    let mut reasoning = String::new();
                    let mut tool_calls = Vec::new();
                    let mut tool_results = Vec::new();

                    for b in blocks {
                        let ty = b.get("type").and_then(Value::as_str).unwrap_or("text");
                        match ty {
                            "text" => {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    parts.push(Part::text(t.to_string()));
                                }
                            }
                            "image" => {
                                let src = b.get("source");
                                if let (Some("base64"), Some(mt), Some(data)) = (
                                    src.and_then(|s| s.get("type")).and_then(Value::as_str),
                                    src.and_then(|s| s.get("media_type")).and_then(Value::as_str),
                                    src.and_then(|s| s.get("data")).and_then(Value::as_str),
                                ) {
                                    parts.push(Part::Image {
                                        media_type: mt.to_string(),
                                        data: data.to_string(),
                                        name: None,
                                    });
                                }
                            }
                            "thinking" => {
                                if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                                    if !reasoning.is_empty() {
                                        reasoning.push('\n');
                                    }
                                    reasoning.push_str(t);
                                }
                            }
                            "tool_use" => {
                                let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                                let name = b.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                                let input = b.get("input").cloned().unwrap_or_else(|| json!({}));
                                if !name.is_empty() {
                                    tool_calls.push(ToolCall {
                                        id: if id.is_empty() { new_resp_id("toolu") } else { id },
                                        name,
                                        arguments: input,
                                    });
                                }
                            }
                            "tool_result" => {
                                let call_id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("").to_string();
                                let text = extract_tool_result_text(b.get("content"));
                                tool_results.push(Message::tool_result(call_id, text));
                            }
                            _ => {}
                        }
                    }

                    if role == "assistant" {
                        messages.push(Message {
                            role: Role::Assistant,
                            parts,
                            reasoning: (!reasoning.is_empty()).then_some(reasoning),
                            tool_calls,
                            tool_call_id: None,
                            provider_data: None,
                        });
                    } else {
                        messages.extend(tool_results);
                        if !parts.is_empty() {
                            messages.push(Message::user_parts(parts));
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut tools = Vec::new();
    if let Some(arr) = v.get("tools").and_then(Value::as_array) {
        for t in arr {
            let Some(name) = t.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let description = t.get("description").and_then(Value::as_str).unwrap_or("").to_string();
            let parameters = t.get("input_schema").cloned().unwrap_or_else(|| json!({"type": "object"}));
            tools.push(ToolSchema { name: name.to_string(), description, parameters });
        }
    }

    let client_session_hint =
        v.pointer("/metadata/user_id").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);

    Ok(GatewayRequest {
        model: model.clone(),
        stream,
        include_usage: true,
        client_session_hint,
        include_thoughts: true,
        ollama_generate: false,
        llm: LlmRequest {
            model,
            system,
            messages,
            tools,
            max_tokens,
            limit_source: None,
            cache_hint: CacheHint::Default,
            cache_key: None,
            temperature,
            reasoning_effort,
        },
    })
}

fn extract_tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            arr.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        }
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
        None => String::new(),
    }
}

fn stop_reason_str(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Length => "max_tokens",
        FinishReason::ToolCalls => "tool_use",
        FinishReason::Stop
        | FinishReason::ContentFilter
        | FinishReason::Interrupted
        | FinishReason::Error
        | FinishReason::LoopAborted => "end_turn",
    }
}

fn usage_json(usage: &Usage) -> Value {
    let mut u = json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
    });
    if usage.cache_read_tokens > 0 {
        u["cache_read_input_tokens"] = json!(usage.cache_read_tokens);
    }
    if usage.cache_write_tokens > 0 {
        u["cache_creation_input_tokens"] = json!(usage.cache_write_tokens);
    }
    u
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveBlock {
    Thinking,
    Text,
    Tool(usize),
}

pub fn encode_sse(model: String, stream: ChunkStream) -> GatewayBody {
    let msg_id = new_resp_id("msg");
    let out = async_stream::stream! {
        let mut s = stream;
        yield Ok(sse_frame(Some("message_start"), &json!({
            "type": "message_start",
            "message": {
                "id": msg_id, "type": "message", "role": "assistant", "model": model,
                "content": [], "stop_reason": Value::Null, "stop_sequence": Value::Null,
                "usage": { "input_tokens": 0, "output_tokens": 0 }
            }
        })));

        let mut next_index: usize = 0;
        let mut active: Option<(usize, ActiveBlock)> = None;
        let mut tool_seen: std::collections::HashMap<usize, usize> = std::collections::HashMap::new();
        let mut finish = FinishReason::Stop;
        let mut usage = Usage::default();

        while let Some(item) = s.next().await {
            match item {
                Ok(StreamChunk::Reasoning(delta)) => {
                    if delta.is_empty() { continue; }
                    let block_idx = match active {
                        Some((bi, ActiveBlock::Thinking)) => bi,
                        prev => {
                            if let Some((pi, _)) = prev {
                                yield Ok(sse_frame(Some("content_block_stop"), &json!({ "type": "content_block_stop", "index": pi })));
                            }
                            let bi = next_index;
                            next_index += 1;
                            active = Some((bi, ActiveBlock::Thinking));
                            yield Ok(sse_frame(Some("content_block_start"), &json!({
                                "type": "content_block_start", "index": bi,
                                "content_block": { "type": "thinking", "thinking": "" }
                            })));
                            bi
                        }
                    };
                    yield Ok(sse_frame(Some("content_block_delta"), &json!({
                        "type": "content_block_delta", "index": block_idx,
                        "delta": { "type": "thinking_delta", "thinking": delta }
                    })));
                }
                Ok(StreamChunk::Text(delta)) => {
                    if delta.is_empty() { continue; }
                    let block_idx = match active {
                        Some((bi, ActiveBlock::Text)) => bi,
                        prev => {
                            if let Some((pi, _)) = prev {
                                yield Ok(sse_frame(Some("content_block_stop"), &json!({ "type": "content_block_stop", "index": pi })));
                            }
                            let bi = next_index;
                            next_index += 1;
                            active = Some((bi, ActiveBlock::Text));
                            yield Ok(sse_frame(Some("content_block_start"), &json!({
                                "type": "content_block_start", "index": bi,
                                "content_block": { "type": "text", "text": "" }
                            })));
                            bi
                        }
                    };
                    yield Ok(sse_frame(Some("content_block_delta"), &json!({
                        "type": "content_block_delta", "index": block_idx,
                        "delta": { "type": "text_delta", "text": delta }
                    })));
                }
                Ok(StreamChunk::ToolCallDelta { index, id, name, arguments }) => {
                    let block_idx = if let Some(&bi) = tool_seen.get(&index) {
                        if let Some((pi, kind)) = active && kind != ActiveBlock::Tool(index) {
                            yield Ok(sse_frame(Some("content_block_stop"), &json!({ "type": "content_block_stop", "index": pi })));
                            active = Some((bi, ActiveBlock::Tool(index)));
                        }
                        bi
                    } else {
                        if let Some((pi, _)) = active {
                            yield Ok(sse_frame(Some("content_block_stop"), &json!({ "type": "content_block_stop", "index": pi })));
                        }
                        let bi = next_index;
                        next_index += 1;
                        tool_seen.insert(index, bi);
                        active = Some((bi, ActiveBlock::Tool(index)));
                        yield Ok(sse_frame(Some("content_block_start"), &json!({
                            "type": "content_block_start", "index": bi,
                            "content_block": {
                                "type": "tool_use",
                                "id": id.unwrap_or_else(|| new_resp_id("toolu")),
                                "name": name.unwrap_or_default(),
                                "input": {}
                            }
                        })));
                        bi
                    };
                    if !arguments.is_empty() {
                        yield Ok(sse_frame(Some("content_block_delta"), &json!({
                            "type": "content_block_delta", "index": block_idx,
                            "delta": { "type": "input_json_delta", "partial_json": arguments }
                        })));
                    }
                }
                Ok(StreamChunk::Usage(u)) => usage = u,
                Ok(StreamChunk::Finish(r)) => finish = r,
                Ok(StreamChunk::ProviderData(_)) => {}
                Err(e) => {
                    if let Some((pi, _)) = active {
                        yield Ok(sse_frame(Some("content_block_stop"), &json!({ "type": "content_block_stop", "index": pi })));
                    }
                    yield Ok(sse_frame(Some("error"), &json!({
                        "type": "error", "error": { "type": "api_error", "message": e.to_string() }
                    })));
                    return;
                }
            }
        }

        if let Some((pi, _)) = active {
            yield Ok(sse_frame(Some("content_block_stop"), &json!({ "type": "content_block_stop", "index": pi })));
        }
        yield Ok(sse_frame(Some("message_delta"), &json!({
            "type": "message_delta",
            "delta": { "stop_reason": stop_reason_str(finish), "stop_sequence": Value::Null },
            "usage": usage_json(&usage)
        })));
        yield Ok(sse_frame(Some("message_stop"), &json!({ "type": "message_stop" })));
    };
    stream_body(out)
}

pub async fn collect_json(model: String, mut stream: ChunkStream) -> Result<(Value, Usage), LlmError> {
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut calls: Vec<ToolCallAccum> = Vec::new();
    let mut finish = FinishReason::Stop;
    let mut usage = Usage::default();

    while let Some(item) = stream.next().await {
        match item? {
            StreamChunk::Text(t) => text.push_str(&t),
            StreamChunk::Reasoning(r) => reasoning.push_str(&r),
            StreamChunk::ToolCallDelta { index, id, name, arguments } => {
                apply_tool_call_delta(&mut calls, index, id, name, arguments);
            }
            StreamChunk::Usage(u) => usage = u,
            StreamChunk::Finish(r) => finish = r,
            StreamChunk::ProviderData(_) => {}
        }
    }

    let mut content = Vec::new();
    if !reasoning.is_empty() {
        content.push(json!({ "type": "thinking", "thinking": reasoning }));
    }
    if !text.is_empty() || calls.is_empty() {
        content.push(json!({ "type": "text", "text": text }));
    }
    for c in calls {
        content.push(json!({
            "type": "tool_use",
            "id": if c.id.is_empty() { new_resp_id("toolu") } else { c.id },
            "name": c.name,
            "input": parse_args_object(&c.arguments),
        }));
    }

    let value = json!({
        "id": new_resp_id("msg"),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason_str(finish),
        "stop_sequence": Value::Null,
        "usage": usage_json(&usage),
    });
    Ok((value, usage))
}

pub fn sniff_usage(v: &Value, usage: &mut Usage) {
    if let Some(u) = v.pointer("/message/usage") {
        apply_anthropic_usage(u, usage);
    }
    if let Some(u) = v.get("usage") {
        apply_anthropic_usage(u, usage);
    }
}

fn apply_anthropic_usage(u: &Value, usage: &mut Usage) {
    if let Some(n) = u.get("input_tokens").and_then(Value::as_u64) {
        let cr = u.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
        let cw = u.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
        // Anthropic 的 input_tokens 不包含缓存命中与创建；内部口径是总输入
        let total = n.saturating_add(cr).saturating_add(cw);
        if total > 0 || usage.input_tokens == 0 {
            usage.input_tokens = total;
        }
    }
    if let Some(n) = u.get("output_tokens").and_then(Value::as_u64)
        && n >= usage.output_tokens
    {
        usage.output_tokens = n;
    }
    if let Some(n) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
        usage.cache_read_tokens = n;
        usage.cache_read_reported = Some(true);
    }
    if let Some(n) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
        usage.cache_write_tokens = n;
    }
}
