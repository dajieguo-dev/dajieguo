//! OpenAI Chat Completions 线协议：入站解析、流式 SSE 编码、非流式聚合与透传用量嗅探。

use bytes::Bytes;
use chrono::Utc;
use djg_core::{
    CacheHint, ChunkStream, FinishReason, LlmError, LlmRequest, Message, Part, ReasoningEffort, Role, StreamChunk,
    ToolCall, ToolSchema, Usage,
};
use futures::StreamExt as _;
use serde_json::{Value, json};

use super::{
    GatewayBody, GatewayRequest, ToolCallAccum, apply_tool_call_delta, new_resp_id, parse_args_object,
    parse_data_url_image, push_system_line, sse_frame, stream_body,
};

pub fn parse(body: &[u8]) -> Result<GatewayRequest, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| ::djg_l10n::t!("请求 JSON 无效：{e}"; e: e))?;
    if !v.is_object() {
        return Err(::djg_l10n::t!("请求体必须是 JSON 对象。").to_string());
    }
    let model = v.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let include_usage = v.pointer("/stream_options/include_usage").and_then(Value::as_bool).unwrap_or(true);
    let max_tokens = v
        .get("max_completion_tokens")
        .or_else(|| v.get("max_tokens"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0);
    let temperature = v.get("temperature").and_then(Value::as_f64).filter(|f| f.is_finite()).map(|f| f as f32);
    let cache_key = v
        .get("prompt_cache_key")
        .or_else(|| v.get("promptCacheKey"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty());

    let reasoning_effort = parse_reasoning_effort(&v);

    let mut system = String::new();
    let mut messages = Vec::new();
    let mut saw_non_system = false;

    if let Some(arr) = v.get("messages").and_then(Value::as_array) {
        for item in arr {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
            match role {
                "system" | "developer" => {
                    let text = extract_text_only(item.get("content"));
                    if !saw_non_system {
                        push_system_line(&mut system, &text);
                    } else if !text.is_empty() {
                        messages.push(Message::user(text));
                    }
                }
                "user" => {
                    saw_non_system = true;
                    let parts = extract_parts(item.get("content"));
                    messages.push(Message::user_parts(if parts.is_empty() { vec![Part::text("")] } else { parts }));
                }
                "assistant" => {
                    saw_non_system = true;
                    let parts = extract_parts(item.get("content"));
                    let reasoning = item
                        .get("reasoning_content")
                        .or_else(|| item.get("reasoning"))
                        .or_else(|| item.get("reasoning_text"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .filter(|s| !s.is_empty());
                    let mut tool_calls = Vec::new();
                    if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
                        for tc in tcs {
                            let id = tc.get("id").and_then(Value::as_str).unwrap_or("").to_string();
                            let name = tc.pointer("/function/name").and_then(Value::as_str).unwrap_or("").to_string();
                            let arguments = match tc.pointer("/function/arguments") {
                                Some(Value::String(s)) => parse_args_object(s),
                                Some(Value::Object(m)) => Value::Object(m.clone()),
                                _ => json!({}),
                            };
                            if !name.is_empty() {
                                tool_calls.push(ToolCall {
                                    id: if id.is_empty() { new_resp_id("call") } else { id },
                                    name,
                                    arguments,
                                });
                            }
                        }
                    }
                    messages.push(Message {
                        role: Role::Assistant,
                        parts,
                        reasoning,
                        tool_calls,
                        tool_call_id: None,
                        provider_data: None,
                    });
                }
                "tool" => {
                    saw_non_system = true;
                    let call_id = item.get("tool_call_id").and_then(Value::as_str).unwrap_or("").to_string();
                    let text = extract_text_only(item.get("content"));
                    messages.push(Message::tool_result(call_id, text));
                }
                _ => {}
            }
        }
    }

    let mut tools = Vec::new();
    if let Some(arr) = v.get("tools").and_then(Value::as_array) {
        for t in arr {
            let fn_obj = t.get("function").unwrap_or(t);
            let Some(name) = fn_obj.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                continue;
            };
            let description = fn_obj.get("description").and_then(Value::as_str).unwrap_or("").to_string();
            let parameters = fn_obj.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object"}));
            tools.push(ToolSchema { name: name.to_string(), description, parameters });
        }
    }

    let client_session_hint = cache_key
        .clone()
        .or_else(|| v.get("user").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string));

    Ok(GatewayRequest {
        model: model.clone(),
        stream,
        include_usage,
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
            cache_key,
            temperature,
            reasoning_effort,
        },
    })
}

fn parse_reasoning_effort(v: &Value) -> ReasoningEffort {
    if let Some(s) = v.get("reasoning_effort").and_then(Value::as_str)
        && let Some(e) = ReasoningEffort::from_api_str(s)
    {
        return e;
    }
    if let Some(s) = v.pointer("/reasoning/effort").and_then(Value::as_str)
        && let Some(e) = ReasoningEffort::from_api_str(s)
    {
        return e;
    }
    if let Some(s) = v.pointer("/output_config/effort").and_then(Value::as_str)
        && let Some(e) = ReasoningEffort::from_api_str(s)
    {
        return e;
    }
    if let Some(th) = v.get("thinking")
        && th.get("type").and_then(Value::as_str) == Some("enabled")
    {
        let budget = th.get("budget_tokens").and_then(Value::as_u64).unwrap_or(4096);
        return effort_from_budget(budget);
    }
    ReasoningEffort::High
}

pub(crate) fn effort_from_budget(budget: u64) -> ReasoningEffort {
    if budget == 0 {
        ReasoningEffort::Off
    } else if budget <= 2048 {
        ReasoningEffort::Low
    } else if budget <= 8192 {
        ReasoningEffort::Medium
    } else if budget <= 24576 {
        ReasoningEffort::High
    } else {
        ReasoningEffort::Max
    }
}

fn extract_text_only(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            arr.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

fn extract_parts(content: Option<&Value>) -> Vec<Part> {
    match content {
        Some(Value::String(s)) => vec![Part::text(s.clone())],
        Some(Value::Array(arr)) => {
            let mut out = Vec::new();
            for p in arr {
                let ty = p.get("type").and_then(Value::as_str).unwrap_or("text");
                match ty {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = p.get("text").and_then(Value::as_str) {
                            out.push(Part::text(t.to_string()));
                        }
                    }
                    "image_url" => {
                        let url = p.pointer("/image_url/url").or_else(|| p.get("image_url")).and_then(Value::as_str);
                        if let Some(url) = url
                            && let Some(img) = parse_data_url_image(url)
                        {
                            out.push(img);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn finish_reason_str(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Length => "length",
        FinishReason::ToolCalls => "tool_calls",
        FinishReason::ContentFilter => "content_filter",
        FinishReason::Stop | FinishReason::Interrupted | FinishReason::Error | FinishReason::LoopAborted => "stop",
    }
}

fn usage_json(usage: &Usage) -> Value {
    let mut prompt_details = json!({});
    if usage.cache_read_tokens > 0 {
        prompt_details["cached_tokens"] = json!(usage.cache_read_tokens);
    }
    let mut completion_details = json!({});
    if usage.reasoning_tokens > 0 {
        completion_details["reasoning_tokens"] = json!(usage.reasoning_tokens);
    }
    json!({
        "prompt_tokens": usage.input_tokens,
        "completion_tokens": usage.output_tokens,
        "total_tokens": usage.input_tokens.saturating_add(usage.output_tokens),
        "prompt_tokens_details": prompt_details,
        "completion_tokens_details": completion_details,
    })
}

pub fn encode_sse(model: String, include_usage: bool, stream: ChunkStream) -> GatewayBody {
    let id = new_resp_id("chatcmpl");
    let created = Utc::now().timestamp();
    let out = async_stream::stream! {
        let mut s = stream;
        let mut sent_role = false;
        let mut finish: Option<FinishReason> = None;
        let mut usage: Option<Usage> = None;

        while let Some(item) = s.next().await {
            match item {
                Ok(StreamChunk::Text(text)) => {
                    if text.is_empty() { continue; }
                    let mut delta = json!({ "content": text });
                    if !sent_role {
                        delta["role"] = json!("assistant");
                        sent_role = true;
                    }
                    yield Ok(sse_frame(None, &json!({
                        "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                        "choices": [{ "index": 0, "delta": delta, "finish_reason": Value::Null }]
                    })));
                }
                Ok(StreamChunk::Reasoning(text)) => {
                    if text.is_empty() { continue; }
                    let mut delta = json!({ "reasoning_content": text });
                    if !sent_role {
                        delta["role"] = json!("assistant");
                        sent_role = true;
                    }
                    yield Ok(sse_frame(None, &json!({
                        "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                        "choices": [{ "index": 0, "delta": delta, "finish_reason": Value::Null }]
                    })));
                }
                Ok(StreamChunk::ToolCallDelta { index, id: call_id, name, arguments }) => {
                    let mut tc = json!({ "index": index, "function": {} });
                    if let Some(cid) = call_id {
                        tc["id"] = json!(cid);
                        tc["type"] = json!("function");
                    }
                    if let Some(n) = name {
                        tc["function"]["name"] = json!(n);
                    }
                    if !arguments.is_empty() {
                        tc["function"]["arguments"] = json!(arguments);
                    }
                    let mut delta = json!({ "tool_calls": [tc] });
                    if !sent_role {
                        delta["role"] = json!("assistant");
                        sent_role = true;
                    }
                    yield Ok(sse_frame(None, &json!({
                        "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                        "choices": [{ "index": 0, "delta": delta, "finish_reason": Value::Null }]
                    })));
                }
                Ok(StreamChunk::Usage(u)) => usage = Some(u),
                Ok(StreamChunk::Finish(r)) => finish = Some(r),
                Ok(StreamChunk::ProviderData(_)) => {}
                Err(e) => {
                    yield Ok(sse_frame(None, &json!({
                        "error": { "message": e.to_string(), "type": "server_error", "code": "stream_error" }
                    })));
                    yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
                    return;
                }
            }
        }

        let fr = finish_reason_str(finish.unwrap_or(FinishReason::Stop));
        yield Ok(sse_frame(None, &json!({
            "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
            "choices": [{ "index": 0, "delta": {}, "finish_reason": fr }]
        })));
        if include_usage && let Some(u) = usage {
            yield Ok(sse_frame(None, &json!({
                "id": id, "object": "chat.completion.chunk", "created": created, "model": model,
                "choices": [], "usage": usage_json(&u)
            })));
        }
        yield Ok(Bytes::from_static(b"data: [DONE]\n\n"));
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

    let mut message = json!({
        "role": "assistant",
        "content": if text.is_empty() && !calls.is_empty() { Value::Null } else { json!(text) },
    });
    if !reasoning.is_empty() {
        message["reasoning_content"] = json!(reasoning);
    }
    if !calls.is_empty() {
        let tc_json: Vec<Value> = calls
            .into_iter()
            .map(|c| {
                json!({
                    "id": if c.id.is_empty() { new_resp_id("call") } else { c.id },
                    "type": "function",
                    "function": {
                        "name": c.name,
                        "arguments": if c.arguments.is_empty() { "{}".to_string() } else { c.arguments },
                    }
                })
            })
            .collect();
        message["tool_calls"] = json!(tc_json);
    }
    if calls_present(&message) && matches!(finish, FinishReason::Stop) {
        finish = FinishReason::ToolCalls;
    }

    let value = json!({
        "id": new_resp_id("chatcmpl"),
        "object": "chat.completion",
        "created": Utc::now().timestamp(),
        "model": model,
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason_str(finish),
        }],
        "usage": usage_json(&usage),
    });
    Ok((value, usage))
}

fn calls_present(message: &Value) -> bool {
    message.get("tool_calls").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
}

pub fn sniff_usage(v: &Value, usage: &mut Usage) {
    let Some(u) = v.get("usage") else { return };
    if let Some(n) = u.get("prompt_tokens").and_then(Value::as_u64) {
        usage.input_tokens = n;
    }
    if let Some(n) = u.get("completion_tokens").and_then(Value::as_u64) {
        usage.output_tokens = n;
    }
    if let Some(n) = u.pointer("/prompt_tokens_details/cached_tokens").and_then(Value::as_u64) {
        usage.cache_read_tokens = n;
        usage.cache_read_reported = Some(true);
    }
    if let Some(n) = u.pointer("/completion_tokens_details/reasoning_tokens").and_then(Value::as_u64) {
        usage.reasoning_tokens = n;
    }
}
