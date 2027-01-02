//! Ollama 对话线协议（参考 magpie `internal/gateway/ollama_chat.go`）：
//! 支持 `POST /api/chat` 与 `POST /api/generate` 的 NDJSON 流式输出、非流式 JSON、
//! 思考字段（`thinking`）、工具调用（对象格式 `arguments`）、图片输入与空消息预热（`done_reason: "load"`）。

use std::collections::VecDeque;
use std::time::Instant;

use bytes::Bytes;
use chrono::{SecondsFormat, Utc};
use djg_core::{
    CacheHint, ChunkStream, FinishReason, LlmError, LlmRequest, Message, Part, ReasoningEffort, Role, StreamChunk,
    ToolCall, ToolSchema, Usage,
};
use futures::StreamExt as _;
use http::{Response, StatusCode, header};
use serde_json::{Value, json};

use super::{
    GatewayBody, GatewayRequest, ToolCallAccum, apply_tool_call_delta, full_body, new_resp_id, parse_args_object,
    parse_data_url_image, push_system_line, stream_body,
};

/// Ollama 入站解析结果：要么是空请求预热（验证模型存在后返回 `load`），要么是正式对话请求。
#[derive(Clone, Debug)]
pub enum OllamaParsed {
    Warmup { model: String, stream: bool },
    Chat(GatewayRequest),
}

fn ollama_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn detect_image_mime(b64: &str) -> &'static str {
    use base64::Engine as _;
    let prefix_len = b64.len().min(32);
    let trimmed = &b64[..(prefix_len / 4) * 4];
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(trimmed) else {
        return "image/png";
    };
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF8") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else {
        "image/png"
    }
}

fn parse_images_into(images: Option<&Value>, out: &mut Vec<Part>) {
    let Some(arr) = images.and_then(Value::as_array) else { return };
    for item in arr {
        let Some(raw) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else { continue };
        if raw.starts_with("data:") {
            if let Some(p) = parse_data_url_image(raw) {
                out.push(p);
            }
        } else {
            out.push(Part::Image { media_type: detect_image_mime(raw).to_string(), data: raw.to_string(), name: None });
        }
    }
}

fn parse_think(v: Option<&Value>) -> Result<(ReasoningEffort, bool), String> {
    match v {
        None | Some(Value::Null) => Ok((ReasoningEffort::High, true)),
        Some(Value::Bool(true)) => Ok((ReasoningEffort::High, true)),
        Some(Value::Bool(false)) => Ok((ReasoningEffort::Off, false)),
        Some(Value::String(s)) => {
            if s.trim().is_empty() {
                Ok((ReasoningEffort::High, true))
            } else {
                Ok((ReasoningEffort::from_api_str(s).unwrap_or(ReasoningEffort::High), true))
            }
        }
        Some(other) => Err(::djg_l10n::t!("请求 JSON 无效：{e}"; e: format!("invalid think value: {other}"))),
    }
}

/// 解析 `POST /api/chat` 或 `POST /api/generate` 请求体。
pub fn parse_request(body: &[u8], generate: bool) -> Result<OllamaParsed, String> {
    let v: Value = serde_json::from_slice(body).map_err(|e| ::djg_l10n::t!("请求 JSON 无效：{e}"; e: e))?;
    if !v.is_object() {
        return Err(::djg_l10n::t!("请求体必须是 JSON 对象。").to_string());
    }
    let model = v.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string();
    let stream = v.get("stream").and_then(Value::as_bool).unwrap_or(true);
    let (reasoning_effort, include_thoughts) = parse_think(v.get("think"))?;

    let opts = v.get("options").and_then(Value::as_object);
    let temperature =
        opts.and_then(|o| o.get("temperature")).and_then(Value::as_f64).filter(|f| f.is_finite()).map(|f| f as f32);
    let max_tokens = opts
        .and_then(|o| o.get("num_predict"))
        .and_then(Value::as_i64)
        .filter(|n| *n > 0)
        .and_then(|n| u32::try_from(n).ok());

    let mut system = String::new();
    let mut messages = Vec::new();
    let mut tools = Vec::new();

    if generate {
        let prompt = v.get("prompt").and_then(Value::as_str).unwrap_or("");
        let has_images = v.get("images").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        if prompt.is_empty() && !has_images {
            return Ok(OllamaParsed::Warmup { model, stream });
        }
        if let Some(sys) = v.get("system").and_then(Value::as_str) {
            push_system_line(&mut system, sys);
        }
        let mut parts = Vec::new();
        if !prompt.is_empty() {
            parts.push(Part::text(prompt.to_string()));
        }
        parse_images_into(v.get("images"), &mut parts);
        messages.push(Message::user_parts(if parts.is_empty() { vec![Part::text("")] } else { parts }));
    } else {
        let raw_msgs = v.get("messages").and_then(Value::as_array);
        let Some(arr) = raw_msgs.filter(|a| !a.is_empty()) else {
            return Ok(OllamaParsed::Warmup { model, stream });
        };

        let mut saw_non_system = false;
        // 兼容旧版 Ollama：tool 消息可能不带 tool_call_id，按 id -> tool_name -> FIFO 匹配。
        let mut open_calls: VecDeque<(String, String)> = VecDeque::new();

        for (i, item) in arr.iter().enumerate() {
            let role = item.get("role").and_then(Value::as_str).unwrap_or("user").to_ascii_lowercase();
            let content = item.get("content").and_then(Value::as_str).unwrap_or("");
            match role.as_str() {
                "system" | "developer" => {
                    if !saw_non_system {
                        push_system_line(&mut system, content);
                    } else if !content.is_empty() {
                        messages.push(Message::user(content.to_string()));
                    }
                }
                "user" => {
                    saw_non_system = true;
                    let mut parts = Vec::new();
                    if !content.is_empty() {
                        parts.push(Part::text(content.to_string()));
                    }
                    parse_images_into(item.get("images"), &mut parts);
                    messages.push(Message::user_parts(if parts.is_empty() { vec![Part::text("")] } else { parts }));
                }
                "assistant" => {
                    saw_non_system = true;
                    let mut parts = Vec::new();
                    if !content.is_empty() {
                        parts.push(Part::text(content.to_string()));
                    }
                    let reasoning =
                        item.get("thinking").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_string);
                    let mut tool_calls = Vec::new();
                    if let Some(tcs) = item.get("tool_calls").and_then(Value::as_array) {
                        open_calls.clear();
                        for (j, tc) in tcs.iter().enumerate() {
                            let fn_obj = tc.get("function").unwrap_or(tc);
                            let name = fn_obj.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                            if name.is_empty() {
                                continue;
                            }
                            let id = tc
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .unwrap_or_else(|| format!("call_{i}_{j}"));
                            let arguments = match fn_obj.get("arguments") {
                                Some(Value::String(s)) => parse_args_object(s),
                                Some(Value::Object(m)) => Value::Object(m.clone()),
                                _ => json!({}),
                            };
                            open_calls.push_back((id.clone(), name.clone()));
                            tool_calls.push(ToolCall { id, name, arguments });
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
                    let explicit_id = item.get("tool_call_id").and_then(Value::as_str).filter(|s| !s.is_empty());
                    let tool_name = item.get("tool_name").and_then(Value::as_str).filter(|s| !s.is_empty());
                    let call_id = if let Some(id) = explicit_id {
                        if let Some(pos) = open_calls.iter().position(|(cid, _)| cid == id) {
                            open_calls.remove(pos);
                        }
                        id.to_string()
                    } else if let Some(name) = tool_name
                        && let Some(pos) = open_calls.iter().position(|(_, nm)| nm == name)
                    {
                        open_calls.remove(pos).map(|(cid, _)| cid).unwrap_or_else(|| new_resp_id("call"))
                    } else {
                        open_calls.pop_front().map(|(cid, _)| cid).unwrap_or_else(|| new_resp_id("call"))
                    };
                    messages.push(Message::tool_result(call_id, content.to_string()));
                    let mut extra_imgs = Vec::new();
                    parse_images_into(item.get("images"), &mut extra_imgs);
                    if !extra_imgs.is_empty() {
                        messages.push(Message::user_parts(extra_imgs));
                    }
                }
                _ => {
                    saw_non_system = true;
                    messages.push(Message::user(content.to_string()));
                }
            }
        }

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
    }

    Ok(OllamaParsed::Chat(GatewayRequest {
        model: model.clone(),
        stream,
        include_usage: true,
        client_session_hint: None,
        include_thoughts,
        ollama_generate: generate,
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
    }))
}

fn done_reason_str(finish: FinishReason) -> &'static str {
    if matches!(finish, FinishReason::Length) { "length" } else { "stop" }
}

fn build_tool_calls_json(calls: Vec<ToolCallAccum>) -> Vec<Value> {
    calls
        .into_iter()
        .enumerate()
        .filter(|(_, c)| !c.name.is_empty())
        .map(|(index, c)| {
            json!({
                "id": if c.id.is_empty() { format!("call_{index}") } else { c.id },
                "function": {
                    "index": index,
                    "name": c.name,
                    "arguments": parse_args_object(&c.arguments),
                }
            })
        })
        .collect()
}

struct OllamaFrame<'a> {
    model: &'a str,
    generate: bool,
    text: &'a str,
    thinking: &'a str,
    tool_calls: &'a [Value],
    done: bool,
    finish: FinishReason,
    usage: &'a Usage,
    started: Instant,
    first_token: Option<Instant>,
}

fn part_json(f: OllamaFrame<'_>) -> Value {
    let mut obj = json!({
        "model": f.model,
        "created_at": ollama_now(),
        "done": f.done,
    });
    if f.generate {
        obj["response"] = json!(f.text);
        if !f.thinking.is_empty() {
            obj["thinking"] = json!(f.thinking);
        }
    } else {
        let mut msg = json!({ "role": "assistant", "content": f.text });
        if !f.thinking.is_empty() {
            msg["thinking"] = json!(f.thinking);
        }
        if !f.tool_calls.is_empty() {
            msg["tool_calls"] = json!(f.tool_calls);
        }
        obj["message"] = msg;
    }
    if f.done {
        let end = Instant::now();
        let first = f.first_token.unwrap_or(end);
        obj["done_reason"] = json!(done_reason_str(f.finish));
        obj["total_duration"] = json!(end.saturating_duration_since(f.started).as_nanos() as u64);
        obj["load_duration"] = json!(0u64);
        obj["prompt_eval_count"] = json!(f.usage.input_tokens);
        obj["prompt_eval_duration"] = json!(first.saturating_duration_since(f.started).as_nanos() as u64);
        obj["eval_count"] = json!(f.usage.output_tokens);
        obj["eval_duration"] = json!(end.saturating_duration_since(first).as_nanos() as u64);
    }
    obj
}

fn ndjson_line(v: &Value) -> Bytes {
    let mut bytes = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    bytes.push(b'\n');
    Bytes::from(bytes)
}

/// 构造空消息预热响应（`done_reason: "load"`）。
pub fn warmup_response(model: &str, generate: bool, stream: bool) -> Response<GatewayBody> {
    let mut obj = json!({
        "model": model,
        "created_at": ollama_now(),
        "done": true,
        "done_reason": "load",
    });
    if generate {
        obj["response"] = json!("");
    } else {
        obj["message"] = json!({ "role": "assistant", "content": "" });
    }
    let content_type = if stream { "application/x-ndjson; charset=utf-8" } else { "application/json; charset=utf-8" };
    let body = if stream { ndjson_line(&obj) } else { Bytes::from(serde_json::to_vec(&obj).unwrap_or_default()) };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .body(full_body(body))
        .expect("valid ollama warmup response")
}

/// 将统一 `ChunkStream` 编码为 Ollama NDJSON 流。
pub fn encode_ndjson(
    model: String,
    generate: bool,
    include_thoughts: bool,
    started: Instant,
    stream: ChunkStream,
) -> GatewayBody {
    let out = async_stream::stream! {
        let mut s = stream;
        let mut calls: Vec<ToolCallAccum> = Vec::new();
        let mut finish = FinishReason::Stop;
        let mut usage = Usage::default();
        let mut first_token: Option<Instant> = None;

        while let Some(item) = s.next().await {
            match item {
                Ok(StreamChunk::Text(text)) => {
                    if text.is_empty() { continue; }
                    if first_token.is_none() { first_token = Some(Instant::now()); }
                    yield Ok(ndjson_line(&part_json(OllamaFrame {
                        model: &model,
                        generate,
                        text: &text,
                        thinking: "",
                        tool_calls: &[],
                        done: false,
                        finish,
                        usage: &usage,
                        started,
                        first_token,
                    })));
                }
                Ok(StreamChunk::Reasoning(think)) => {
                    if think.is_empty() || !include_thoughts { continue; }
                    if first_token.is_none() { first_token = Some(Instant::now()); }
                    yield Ok(ndjson_line(&part_json(OllamaFrame {
                        model: &model,
                        generate,
                        text: "",
                        thinking: &think,
                        tool_calls: &[],
                        done: false,
                        finish,
                        usage: &usage,
                        started,
                        first_token,
                    })));
                }
                Ok(StreamChunk::ToolCallDelta { index, id, name, arguments }) => {
                    if first_token.is_none() { first_token = Some(Instant::now()); }
                    apply_tool_call_delta(&mut calls, index, id, name, arguments);
                }
                Ok(StreamChunk::Usage(u)) => usage = u,
                Ok(StreamChunk::Finish(r)) => finish = r,
                Ok(StreamChunk::ProviderData(_)) => {}
                Err(e) => {
                    yield Ok(ndjson_line(&json!({ "error": e.to_string() })));
                    return;
                }
            }
        }

        if !generate && !calls.is_empty() {
            let tc_json = build_tool_calls_json(calls);
            if !tc_json.is_empty() {
                yield Ok(ndjson_line(&part_json(OllamaFrame {
                    model: &model,
                    generate: false,
                    text: "",
                    thinking: "",
                    tool_calls: &tc_json,
                    done: false,
                    finish,
                    usage: &usage,
                    started,
                    first_token,
                })));
            }
        }
        yield Ok(ndjson_line(&part_json(OllamaFrame {
            model: &model,
            generate,
            text: "",
            thinking: "",
            tool_calls: &[],
            done: true,
            finish,
            usage: &usage,
            started,
            first_token,
        })));
    };
    stream_body(out)
}

/// 将统一 `ChunkStream` 聚合为 Ollama 非流式 JSON 响应。
pub async fn collect_json(
    model: String,
    generate: bool,
    include_thoughts: bool,
    started: Instant,
    mut stream: ChunkStream,
) -> Result<(Value, Usage), LlmError> {
    let mut text = String::new();
    let mut thinking = String::new();
    let mut calls: Vec<ToolCallAccum> = Vec::new();
    let mut finish = FinishReason::Stop;
    let mut usage = Usage::default();
    let mut first_token: Option<Instant> = None;

    while let Some(item) = stream.next().await {
        match item? {
            StreamChunk::Text(t) => {
                if !t.is_empty() && first_token.is_none() {
                    first_token = Some(Instant::now());
                }
                text.push_str(&t);
            }
            StreamChunk::Reasoning(r) => {
                if !r.is_empty() && first_token.is_none() {
                    first_token = Some(Instant::now());
                }
                if include_thoughts {
                    thinking.push_str(&r);
                }
            }
            StreamChunk::ToolCallDelta { index, id, name, arguments } => {
                if first_token.is_none() {
                    first_token = Some(Instant::now());
                }
                apply_tool_call_delta(&mut calls, index, id, name, arguments);
            }
            StreamChunk::Usage(u) => usage = u,
            StreamChunk::Finish(r) => finish = r,
            StreamChunk::ProviderData(_) => {}
        }
    }

    let tc_json = if generate { Vec::new() } else { build_tool_calls_json(calls) };
    let value = part_json(OllamaFrame {
        model: &model,
        generate,
        text: &text,
        thinking: &thinking,
        tool_calls: &tc_json,
        done: true,
        finish,
        usage: &usage,
        started,
        first_token,
    });
    Ok((value, usage))
}
