//! Google Gemini 线协议：入站解析（含 snake_case → camelCase 归一化）、流式 SSE 编码、
//! 非流式 JSON 聚合与透传用量嗅探。

use std::collections::HashMap;

use djg_core::{
    CacheHint, ChunkStream, FinishReason, LlmError, LlmRequest, Message, Part, ReasoningEffort, Role, StreamChunk,
    ToolCall, ToolSchema, Usage,
};
use futures::StreamExt as _;
use serde_json::{Map, Value, json};

use super::openai_chat::effort_from_budget;
use super::{
    GatewayBody, GatewayRequest, ToolCallAccum, apply_tool_call_delta, new_resp_id, push_system_line, sse_frame,
    stream_body,
};

/// 保留原样键名的用户数据字段，不做 camelCase 转换。
fn is_own_field(key: &str) -> bool {
    matches!(key, "args" | "response" | "parameters" | "parametersJsonSchema" | "responseSchema" | "responseJsonSchema")
}

fn snake_to_camel(s: &str) -> String {
    let mut parts = s.split('_');
    let Some(first) = parts.next() else { return String::new() };
    let mut out = first.to_string();
    for p in parts {
        if let Some(ch) = p.chars().next() {
            out.extend(ch.to_uppercase());
            out.push_str(&p[ch.len_utf8()..]);
        }
    }
    out
}

fn normalize_camel(v: Value) -> Value {
    match v {
        Value::Array(arr) => Value::Array(arr.into_iter().map(normalize_camel).collect()),
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, val) in map {
                let nk = if k.contains('_') { snake_to_camel(&k) } else { k };
                let nval = if is_own_field(&nk) { val } else { normalize_camel(val) };
                out.entry(nk).or_insert(nval);
            }
            Value::Object(out)
        }
        other => other,
    }
}

pub fn parse(body: &[u8]) -> Result<GatewayRequest, String> {
    parse_with_model(body, "", false)
}

pub fn parse_with_model(body: &[u8], path_model: &str, stream: bool) -> Result<GatewayRequest, String> {
    let raw: Value = serde_json::from_slice(body).map_err(|e| ::djg_l10n::t!("请求 JSON 无效：{e}"; e: e))?;
    if !raw.is_object() {
        return Err(::djg_l10n::t!("请求体必须是 JSON 对象。").to_string());
    }
    let v = normalize_camel(raw);
    let model = if !path_model.trim().is_empty() {
        path_model.trim().to_string()
    } else {
        v.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string()
    };

    let gen_cfg = v.get("generationConfig");
    let max_tokens = gen_cfg
        .and_then(|g| g.get("maxOutputTokens"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n > 0);
    let temperature =
        gen_cfg.and_then(|g| g.get("temperature")).and_then(Value::as_f64).filter(|f| f.is_finite()).map(|f| f as f32);
    let tc = gen_cfg.and_then(|g| g.get("thinkingConfig"));
    let include_thoughts = tc.and_then(|t| t.get("includeThoughts")).and_then(Value::as_bool).unwrap_or(false);
    let reasoning_effort = if let Some(t) = tc {
        if let Some(level) = t.get("thinkingLevel").and_then(Value::as_str) {
            ReasoningEffort::from_api_str(level).unwrap_or(ReasoningEffort::High)
        } else if let Some(budget) = t.get("thinkingBudget").and_then(Value::as_i64) {
            if budget < 0 { ReasoningEffort::Medium } else { effort_from_budget(budget as u64) }
        } else {
            ReasoningEffort::High
        }
    } else {
        ReasoningEffort::High
    };

    let mut system = String::new();
    if let Some(parts) = v.pointer("/systemInstruction/parts").and_then(Value::as_array) {
        for p in parts {
            if let Some(t) = p.get("text").and_then(Value::as_str) {
                push_system_line(&mut system, t);
            }
        }
    }

    let mut messages = Vec::new();
    let mut name_to_call_id: HashMap<String, String> = HashMap::new();
    if let Some(contents) = v.get("contents").and_then(Value::as_array) {
        for c in contents {
            let role = c.get("role").and_then(Value::as_str).unwrap_or("user");
            let mut parts = Vec::new();
            let mut reasoning = String::new();
            let mut tool_calls = Vec::new();
            let mut tool_results = Vec::new();

            if let Some(ps) = c.get("parts").and_then(Value::as_array) {
                for p in ps {
                    if p.get("thought").and_then(Value::as_bool) == Some(true)
                        && let Some(t) = p.get("text").and_then(Value::as_str)
                    {
                        if !reasoning.is_empty() {
                            reasoning.push('\n');
                        }
                        reasoning.push_str(t);
                    } else if let Some(t) = p.get("text").and_then(Value::as_str) {
                        parts.push(Part::text(t.to_string()));
                    } else if let Some(inline) = p.get("inlineData") {
                        if let (Some(mt), Some(data)) =
                            (inline.get("mimeType").and_then(Value::as_str), inline.get("data").and_then(Value::as_str))
                        {
                            parts.push(Part::Image { media_type: mt.to_string(), data: data.to_string(), name: None });
                        }
                    } else if let Some(fc) = p.get("functionCall") {
                        let name = fc.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        if !name.is_empty() {
                            let id = fc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| new_resp_id("gcall"));
                            name_to_call_id.insert(name.clone(), id.clone());
                            let args = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                            tool_calls.push(ToolCall { id, name, arguments: args });
                        }
                    } else if let Some(fr) = p.get("functionResponse") {
                        let name = fr.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                        let id = fr
                            .get("id")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .or_else(|| name_to_call_id.get(&name).cloned())
                            .unwrap_or_else(|| new_resp_id("gcall"));
                        let text = fr
                            .get("response")
                            .map(|r| {
                                r.get("result")
                                    .or_else(|| r.get("content"))
                                    .or_else(|| r.get("output"))
                                    .and_then(Value::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| serde_json::to_string(r).unwrap_or_default())
                            })
                            .unwrap_or_default();
                        tool_results.push(Message::tool_result(id, text));
                    }
                }
            }

            if role == "model" || role == "assistant" {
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
    }

    let mut tools = Vec::new();
    if let Some(arr) = v.get("tools").and_then(Value::as_array) {
        for t in arr {
            if let Some(decls) = t.get("functionDeclarations").and_then(Value::as_array) {
                for d in decls {
                    let Some(name) = d.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                        continue;
                    };
                    let description = d.get("description").and_then(Value::as_str).unwrap_or("").to_string();
                    let parameters = d
                        .get("parametersJsonSchema")
                        .or_else(|| d.get("parameters"))
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object"}));
                    tools.push(ToolSchema { name: name.to_string(), description, parameters });
                }
            }
        }
    }

    Ok(GatewayRequest {
        model: model.clone(),
        stream,
        include_usage: true,
        client_session_hint: None,
        include_thoughts,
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

fn finish_reason_str(reason: FinishReason) -> &'static str {
    match reason {
        FinishReason::Length => "MAX_TOKENS",
        FinishReason::ContentFilter => "SAFETY",
        FinishReason::Stop
        | FinishReason::ToolCalls
        | FinishReason::Interrupted
        | FinishReason::Error
        | FinishReason::LoopAborted => "STOP",
    }
}

fn usage_json(usage: &Usage) -> Value {
    let mut u = json!({
        "promptTokenCount": usage.input_tokens,
        "candidatesTokenCount": usage.output_tokens,
        "totalTokenCount": usage.input_tokens.saturating_add(usage.output_tokens),
    });
    if usage.cache_read_tokens > 0 {
        u["cachedContentTokenCount"] = json!(usage.cache_read_tokens);
    }
    if usage.reasoning_tokens > 0 {
        u["thoughtsTokenCount"] = json!(usage.reasoning_tokens);
    }
    u
}

pub fn encode_sse(model: String, include_thoughts: bool, stream: ChunkStream) -> GatewayBody {
    let out = async_stream::stream! {
        let mut s = stream;
        let mut calls: Vec<ToolCallAccum> = Vec::new();
        let mut finish = FinishReason::Stop;
        let mut usage = Usage::default();

        while let Some(item) = s.next().await {
            match item {
                Ok(StreamChunk::Text(text)) => {
                    if text.is_empty() { continue; }
                    yield Ok(sse_frame(None, &json!({
                        "modelVersion": model,
                        "candidates": [{ "index": 0, "content": { "role": "model", "parts": [{ "text": text }] } }]
                    })));
                }
                Ok(StreamChunk::Reasoning(text)) => {
                    if text.is_empty() || !include_thoughts { continue; }
                    yield Ok(sse_frame(None, &json!({
                        "modelVersion": model,
                        "candidates": [{ "index": 0, "content": { "role": "model", "parts": [{ "text": text, "thought": true }] } }]
                    })));
                }
                Ok(StreamChunk::ToolCallDelta { index, id, name, arguments }) => {
                    apply_tool_call_delta(&mut calls, index, id, name, arguments);
                }
                Ok(StreamChunk::Usage(u)) => usage = u,
                Ok(StreamChunk::Finish(r)) => finish = r,
                Ok(StreamChunk::ProviderData(_)) => {}
                Err(e) => {
                    yield Ok(sse_frame(None, &json!({
                        "error": { "code": 500, "message": e.to_string(), "status": "INTERNAL" }
                    })));
                    return;
                }
            }
        }

        let mut final_parts = Vec::new();
        for c in calls {
            final_parts.push(json!({
                "functionCall": {
                    "id": if c.id.is_empty() { new_resp_id("gcall") } else { c.id },
                    "name": c.name,
                    "args": super::parse_args_object(&c.arguments),
                }
            }));
        }
        let mut candidate = json!({ "index": 0, "finishReason": finish_reason_str(finish) });
        if !final_parts.is_empty() {
            candidate["content"] = json!({ "role": "model", "parts": final_parts });
        }
        yield Ok(sse_frame(None, &json!({
            "modelVersion": model,
            "candidates": [candidate],
            "usageMetadata": usage_json(&usage),
        })));
    };
    stream_body(out)
}

pub async fn collect_json(
    model: String,
    include_thoughts: bool,
    mut stream: ChunkStream,
) -> Result<(Value, Usage), LlmError> {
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

    let mut parts = Vec::new();
    if include_thoughts && !reasoning.is_empty() {
        parts.push(json!({ "text": reasoning, "thought": true }));
    }
    if !text.is_empty() || calls.is_empty() {
        parts.push(json!({ "text": text }));
    }
    for c in calls {
        parts.push(json!({
            "functionCall": {
                "id": if c.id.is_empty() { new_resp_id("gcall") } else { c.id },
                "name": c.name,
                "args": super::parse_args_object(&c.arguments),
            }
        }));
    }

    let value = json!({
        "modelVersion": model,
        "candidates": [{
            "index": 0,
            "content": { "role": "model", "parts": parts },
            "finishReason": finish_reason_str(finish),
        }],
        "usageMetadata": usage_json(&usage),
    });
    Ok((value, usage))
}

pub fn sniff_usage(v: &Value, usage: &mut Usage) {
    let Some(u) = v.get("usageMetadata") else { return };
    if let Some(n) = u.get("promptTokenCount").and_then(Value::as_u64) {
        usage.input_tokens = n;
    }
    if let Some(n) = u.get("candidatesTokenCount").and_then(Value::as_u64) {
        usage.output_tokens = n;
    }
    if let Some(n) = u.get("cachedContentTokenCount").and_then(Value::as_u64) {
        usage.cache_read_tokens = n;
        usage.cache_read_reported = Some(true);
    }
    if let Some(n) = u.get("thoughtsTokenCount").and_then(Value::as_u64) {
        usage.reasoning_tokens = n;
    }
}
