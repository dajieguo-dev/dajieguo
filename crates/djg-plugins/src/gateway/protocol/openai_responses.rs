//! OpenAI Responses 线协议：入站解析、流式 SSE 编码、非流式聚合与透传用量嗅探。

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
    let max_tokens =
        v.get("max_output_tokens").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok()).filter(|n| *n > 0);
    let temperature = v.get("temperature").and_then(Value::as_f64).filter(|f| f.is_finite()).map(|f| f as f32);
    let cache_key = v.get("prompt_cache_key").and_then(Value::as_str).map(str::to_string).filter(|s| !s.is_empty());
    let reasoning_effort = v
        .pointer("/reasoning/effort")
        .and_then(Value::as_str)
        .and_then(ReasoningEffort::from_api_str)
        .unwrap_or(ReasoningEffort::High);

    let mut system = String::new();
    if let Some(inst) = v.get("instructions").and_then(Value::as_str) {
        push_system_line(&mut system, inst);
    }

    let mut messages = Vec::new();
    let mut saw_non_system = false;
    match v.get("input") {
        Some(Value::String(s)) => {
            messages.push(Message::user(s.clone()));
        }
        Some(Value::Array(items)) => {
            for item in items {
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("message");
                match item_type {
                    "message" => {
                        let role = item.get("role").and_then(Value::as_str).unwrap_or("user");
                        match role {
                            "system" | "developer" => {
                                let text = extract_text(item.get("content"));
                                if !saw_non_system {
                                    push_system_line(&mut system, &text);
                                } else if !text.is_empty() {
                                    messages.push(Message::user(text));
                                }
                            }
                            "assistant" => {
                                saw_non_system = true;
                                let parts = extract_parts(item.get("content"));
                                messages.push(Message {
                                    role: Role::Assistant,
                                    parts,
                                    reasoning: None,
                                    tool_calls: Vec::new(),
                                    tool_call_id: None,
                                    provider_data: None,
                                });
                            }
                            _ => {
                                saw_non_system = true;
                                let parts = extract_parts(item.get("content"));
                                messages.push(Message::user_parts(if parts.is_empty() {
                                    vec![Part::text("")]
                                } else {
                                    parts
                                }));
                            }
                        }
                    }
                    "reasoning" => {
                        saw_non_system = true;
                        let summary = item
                            .get("summary")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.get("text").and_then(Value::as_str))
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();
                        if !summary.is_empty() {
                            if let Some(last) = messages.last_mut().filter(|m| m.role == Role::Assistant) {
                                let prev = last.reasoning.take().unwrap_or_default();
                                last.reasoning =
                                    Some(if prev.is_empty() { summary } else { format!("{prev}\n{summary}") });
                            } else {
                                messages.push(Message {
                                    role: Role::Assistant,
                                    parts: Vec::new(),
                                    reasoning: Some(summary),
                                    tool_calls: Vec::new(),
                                    tool_call_id: None,
                                    provider_data: None,
                                });
                            }
                        }
                    }
                    "function_call" => {
                        saw_non_system = true;
                        let call_id = item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        let arguments = match item.get("arguments") {
                            Some(Value::String(s)) => parse_args_object(s),
                            Some(val) => val.clone(),
                            None => json!({}),
                        };
                        if !name.is_empty() {
                            let tc = ToolCall {
                                id: if call_id.is_empty() { new_resp_id("call") } else { call_id },
                                name,
                                arguments,
                            };
                            if let Some(last) = messages.last_mut().filter(|m| m.role == Role::Assistant) {
                                last.tool_calls.push(tc);
                            } else {
                                messages.push(Message {
                                    role: Role::Assistant,
                                    parts: Vec::new(),
                                    reasoning: None,
                                    tool_calls: vec![tc],
                                    tool_call_id: None,
                                    provider_data: None,
                                });
                            }
                        }
                    }
                    "function_call_output" => {
                        saw_non_system = true;
                        let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or("").to_string();
                        let output = match item.get("output") {
                            Some(Value::String(s)) => s.clone(),
                            Some(other) => serde_json::to_string(other).unwrap_or_default(),
                            None => String::new(),
                        };
                        messages.push(Message::tool_result(call_id, output));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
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

    Ok(GatewayRequest {
        model: model.clone(),
        stream,
        include_usage: true,
        client_session_hint: cache_key.clone(),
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

fn extract_text(content: Option<&Value>) -> String {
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
                let ty = p.get("type").and_then(Value::as_str).unwrap_or("input_text");
                match ty {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = p.get("text").and_then(Value::as_str) {
                            out.push(Part::text(t.to_string()));
                        }
                    }
                    "input_image" | "image_url" => {
                        let url = p
                            .get("image_url")
                            .and_then(|u| u.as_str().or_else(|| u.get("url").and_then(Value::as_str)));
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

fn usage_json(usage: &Usage) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "total_tokens": usage.input_tokens.saturating_add(usage.output_tokens),
        "input_tokens_details": { "cached_tokens": usage.cache_read_tokens },
        "output_tokens_details": { "reasoning_tokens": usage.reasoning_tokens },
    })
}

pub fn encode_sse(model: String, stream: ChunkStream) -> GatewayBody {
    let resp_id = new_resp_id("resp");
    let msg_id = new_resp_id("msg");
    let created = Utc::now().timestamp();
    let out = async_stream::stream! {
        let mut s = stream;
        yield Ok(sse_frame(Some("response.created"), &json!({
            "type": "response.created",
            "response": { "id": resp_id, "object": "response", "created_at": created, "status": "in_progress", "model": model, "output": [] }
        })));
        yield Ok(sse_frame(Some("response.in_progress"), &json!({
            "type": "response.in_progress",
            "response": { "id": resp_id, "object": "response", "created_at": created, "status": "in_progress", "model": model, "output": [] }
        })));

        let mut next_output_index: usize = 0;
        let mut reasoning_output_index: Option<usize> = None;
        let mut reasoning_text = String::new();
        let mut text_output_index: Option<usize> = None;
        let mut full_text = String::new();
        let mut calls: Vec<(usize, String, ToolCallAccum)> = Vec::new();
        let mut finish = FinishReason::Stop;
        let mut usage = Usage::default();
        let mut output_items: Vec<(usize, Value)> = Vec::new();

        while let Some(item) = s.next().await {
            match item {
                Ok(StreamChunk::Reasoning(delta)) => {
                    if delta.is_empty() { continue; }
                    let idx = match reasoning_output_index {
                        Some(i) => i,
                        None => {
                            let i = next_output_index;
                            next_output_index += 1;
                            reasoning_output_index = Some(i);
                            yield Ok(sse_frame(Some("response.output_item.added"), &json!({
                                "type": "response.output_item.added",
                                "output_index": i,
                                "item": { "id": new_resp_id("rs"), "type": "reasoning", "status": "in_progress", "summary": [] }
                            })));
                            i
                        }
                    };
                    reasoning_text.push_str(&delta);
                    yield Ok(sse_frame(Some("response.reasoning_summary_text.delta"), &json!({
                        "type": "response.reasoning_summary_text.delta",
                        "output_index": idx,
                        "summary_index": 0,
                        "delta": delta,
                    })));
                }
                Ok(StreamChunk::Text(delta)) => {
                    if delta.is_empty() { continue; }
                    let idx = match text_output_index {
                        Some(i) => i,
                        None => {
                            let i = next_output_index;
                            next_output_index += 1;
                            text_output_index = Some(i);
                            yield Ok(sse_frame(Some("response.output_item.added"), &json!({
                                "type": "response.output_item.added",
                                "output_index": i,
                                "item": { "id": msg_id, "type": "message", "role": "assistant", "status": "in_progress", "content": [] }
                            })));
                            yield Ok(sse_frame(Some("response.content_part.added"), &json!({
                                "type": "response.content_part.added",
                                "item_id": msg_id, "output_index": i, "content_index": 0,
                                "part": { "type": "output_text", "text": "", "annotations": [] }
                            })));
                            i
                        }
                    };
                    full_text.push_str(&delta);
                    yield Ok(sse_frame(Some("response.output_text.delta"), &json!({
                        "type": "response.output_text.delta",
                        "item_id": msg_id, "output_index": idx, "content_index": 0,
                        "delta": delta,
                    })));
                }
                Ok(StreamChunk::ToolCallDelta { index, id, name, arguments }) => {
                    while calls.len() <= index {
                        let oi = next_output_index;
                        next_output_index += 1;
                        let item_id = new_resp_id("fc");
                        let cid = id.clone().unwrap_or_else(|| new_resp_id("call"));
                        let nm = name.clone().unwrap_or_default();
                        calls.push((oi, item_id.clone(), ToolCallAccum { id: cid.clone(), name: nm.clone(), arguments: String::new() }));
                        yield Ok(sse_frame(Some("response.output_item.added"), &json!({
                            "type": "response.output_item.added",
                            "output_index": oi,
                            "item": { "id": item_id, "type": "function_call", "call_id": cid, "name": nm, "arguments": "", "status": "in_progress" }
                        })));
                    }
                    let (oi, item_id, acc) = &mut calls[index];
                    if let Some(cid) = id && !cid.is_empty() { acc.id = cid; }
                    if let Some(nm) = name && !nm.is_empty() { acc.name = nm; }
                    if !arguments.is_empty() {
                        acc.arguments.push_str(&arguments);
                        yield Ok(sse_frame(Some("response.function_call_arguments.delta"), &json!({
                            "type": "response.function_call_arguments.delta",
                            "item_id": item_id, "output_index": *oi, "delta": arguments,
                        })));
                    }
                }
                Ok(StreamChunk::Usage(u)) => usage = u,
                Ok(StreamChunk::Finish(r)) => finish = r,
                Ok(StreamChunk::ProviderData(_)) => {}
                Err(e) => {
                    yield Ok(sse_frame(Some("response.failed"), &json!({
                        "type": "response.failed",
                        "response": { "id": resp_id, "object": "response", "status": "failed", "model": model, "error": { "message": e.to_string() } }
                    })));
                    return;
                }
            }
        }

        if let Some(idx) = reasoning_output_index {
            let item = json!({ "id": new_resp_id("rs"), "type": "reasoning", "status": "completed", "summary": [{ "type": "summary_text", "text": reasoning_text }] });
            yield Ok(sse_frame(Some("response.output_item.done"), &json!({ "type": "response.output_item.done", "output_index": idx, "item": item })));
            output_items.push((idx, item));
        }
        if let Some(idx) = text_output_index {
            let part = json!({ "type": "output_text", "text": full_text, "annotations": [] });
            yield Ok(sse_frame(Some("response.output_text.done"), &json!({ "type": "response.output_text.done", "item_id": msg_id, "output_index": idx, "content_index": 0, "text": full_text })));
            yield Ok(sse_frame(Some("response.content_part.done"), &json!({ "type": "response.content_part.done", "item_id": msg_id, "output_index": idx, "content_index": 0, "part": part })));
            let item = json!({ "id": msg_id, "type": "message", "role": "assistant", "status": "completed", "content": [part] });
            yield Ok(sse_frame(Some("response.output_item.done"), &json!({ "type": "response.output_item.done", "output_index": idx, "item": item })));
            output_items.push((idx, item));
        }
        for (oi, item_id, acc) in calls {
            let args = if acc.arguments.is_empty() { "{}".to_string() } else { acc.arguments };
            yield Ok(sse_frame(Some("response.function_call_arguments.done"), &json!({ "type": "response.function_call_arguments.done", "item_id": item_id, "output_index": oi, "arguments": args })));
            let item = json!({ "id": item_id, "type": "function_call", "call_id": acc.id, "name": acc.name, "arguments": args, "status": "completed" });
            yield Ok(sse_frame(Some("response.output_item.done"), &json!({ "type": "response.output_item.done", "output_index": oi, "item": item })));
            output_items.push((oi, item));
        }
        output_items.sort_by_key(|(i, _)| *i);
        let ordered: Vec<Value> = output_items.into_iter().map(|(_, v)| v).collect();
        let status = match finish {
            FinishReason::Length => "incomplete",
            _ => "completed",
        };
        yield Ok(sse_frame(Some("response.completed"), &json!({
            "type": "response.completed",
            "response": {
                "id": resp_id, "object": "response", "created_at": created, "status": status, "model": model,
                "output": ordered, "usage": usage_json(&usage)
            }
        })));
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

    let mut output = Vec::new();
    if !reasoning.is_empty() {
        output.push(json!({
            "id": new_resp_id("rs"), "type": "reasoning", "status": "completed",
            "summary": [{ "type": "summary_text", "text": reasoning }]
        }));
    }
    if !text.is_empty() || calls.is_empty() {
        output.push(json!({
            "id": new_resp_id("msg"), "type": "message", "role": "assistant", "status": "completed",
            "content": [{ "type": "output_text", "text": text, "annotations": [] }]
        }));
    }
    for c in calls {
        output.push(json!({
            "id": new_resp_id("fc"), "type": "function_call",
            "call_id": if c.id.is_empty() { new_resp_id("call") } else { c.id },
            "name": c.name,
            "arguments": if c.arguments.is_empty() { "{}".to_string() } else { c.arguments },
            "status": "completed",
        }));
    }
    let status = if matches!(finish, FinishReason::Length) { "incomplete" } else { "completed" };
    let value = json!({
        "id": new_resp_id("resp"),
        "object": "response",
        "created_at": Utc::now().timestamp(),
        "status": status,
        "model": model,
        "output": output,
        "usage": usage_json(&usage),
    });
    Ok((value, usage))
}

pub fn sniff_usage(v: &Value, usage: &mut Usage) {
    let u = v.get("usage").or_else(|| v.pointer("/response/usage"));
    let Some(u) = u else { return };
    if let Some(n) = u.get("input_tokens").and_then(Value::as_u64) {
        usage.input_tokens = n;
    }
    if let Some(n) = u.get("output_tokens").and_then(Value::as_u64) {
        usage.output_tokens = n;
    }
    if let Some(n) = u.pointer("/input_tokens_details/cached_tokens").and_then(Value::as_u64) {
        usage.cache_read_tokens = n;
        usage.cache_read_reported = Some(true);
    }
    if let Some(n) = u.pointer("/output_tokens_details/reasoning_tokens").and_then(Value::as_u64) {
        usage.reasoning_tokens = n;
    }
}
