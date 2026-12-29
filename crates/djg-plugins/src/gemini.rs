//! Google Gemini（Generative Language API）协议适配器（SSE 流式）。
//!
//! 要点：
//! - 请求地址里带模型名：`{base}/models/{model}:streamGenerateContent?alt=sse`，密钥走 `x-goog-api-key`。
//! - 工具的参数结构只认 OpenAPI 的一个子集，要先把 JSON Schema 里不认的写法清理掉。
//! - Gemini 3 的函数调用带 `thoughtSignature`，必须原样回传，所以每步模型输出的 `parts` 存进消息的 `provider_data`。
//! - 流里没有结束事件：读到带 `finishReason` 的片段、连接正常关闭，才算完整。
//! - 函数调用没有 id，自己编一个，回传结果时再按 id 找回函数名。

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use djg_core::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, Message, ModelInfo, Part, ProviderConfig,
    ReasoningEffort, Role, StreamChunk, Usage,
};
use serde_json::{Map, Value, json};

use crate::config::{ConfigStore, PROTOCOL_GEMINI, guess_model_info};
use crate::llm_http::{
    Http, SseDecoder, classify, error_from_response_logged, error_message, explained, model_info, own_data,
    retry_after, sse_stream_logged, tool_args_object, with_headers,
};

/// 我们自己编的函数调用 id 的前缀：回传结果时不带给服务端。
const OWN_ID_PREFIX: &str = "gcall_";
/// 没有原始签名的函数调用（别的模型留下的历史）用它通过 Gemini 3 的校验。
const SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

pub struct Gemini {
    http: Http,
}

impl Gemini {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self { http: Http::new(config) }
    }
}

fn with_auth(rb: reqwest::RequestBuilder, provider: &ProviderConfig) -> reqwest::RequestBuilder {
    match &provider.api_key {
        Some(key) => rb.header("x-goog-api-key", key.as_str()),
        None => rb,
    }
}

/// `models/gemini-2.5-pro` 与 `gemini-2.5-pro` 都认。
/// 百分号编码（只保留 RFC 3986 的非保留字符），用于拼进 URL 路径段 / 查询参数。
fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn bare_model(model: &str) -> &str {
    model.strip_prefix("models/").unwrap_or(model)
}

/// 失败的 HTTP 应答 → 错误。Gemini 的 429（`RESOURCE_EXHAUSTED`）多半是每分钟限额，等一会儿就好，
/// 按限流处理；错误详情里的 `retryDelay`（如 `"34s"`）就是该等多久。
async fn response_error(resp: reqwest::Response, pending: Option<crate::netlog::PendingRequest>) -> LlmError {
    let status = resp.status().as_u16();
    let header_delay = retry_after(&resp);
    let text = resp.text().await.unwrap_or_default();
    let message = error_message(&text);
    let err = if status == 429 {
        let delay = header_delay.or_else(|| retry_delay(&text));
        LlmError::RateLimit { message, retry_after: delay }
    } else {
        classify(status, message, header_delay)
    };
    if let Some(p) = pending {
        p.finish_error_with_body(err.to_string(), text.as_bytes());
    }
    err
}

fn retry_delay(body: &str) -> Option<Duration> {
    let v: Value = serde_json::from_str(body).ok()?;
    let details = v.pointer("/error/details").or_else(|| v.pointer("/0/error/details"))?.as_array()?;
    let delay = details.iter().find_map(|d| d.get("retryDelay").and_then(Value::as_str))?;
    let secs: f64 = delay.trim_end_matches('s').parse().ok()?;
    (secs.is_finite() && secs >= 0.0).then(|| Duration::from_secs_f64(secs.min(120.0)))
}

#[async_trait]
impl LlmAdapter for Gemini {
    fn protocol(&self) -> &str {
        PROTOCOL_GEMINI
    }

    async fn stream(&self, provider: &ProviderConfig, req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let (client, base) = self.http.prepare(provider)?;
        let url = format!("{base}/models/{}:streamGenerateContent?alt=sse", pct_encode(bare_model(&req.model)));
        let limit = self.http.limit_for(provider, &req);
        let (resp, pending) = self
            .http
            .send_with_limit(
                provider,
                &req,
                limit,
                build_body(provider, &req, limit.sent),
                |body| {
                    let rb = client.post(url.as_str()).header("Accept", "text/event-stream").json(body);
                    crate::llm_http::with_model_headers(with_auth(rb, provider), provider, Some(&req.model))
                },
                |body| {
                    if let Some(config) = body.get_mut("generationConfig").and_then(Value::as_object_mut) {
                        config.remove("maxOutputTokens");
                    }
                },
            )
            .await?;
        if !resp.status().is_success() {
            return Err(explained(response_error(resp, pending).await, limit.sent.filter(|_| !limit.estimated)));
        }
        Ok(sse_stream_logged(resp, Decoder::new(req.model), pending))
    }

    async fn list_models(&self, provider: &ProviderConfig) -> Result<Vec<ModelInfo>, LlmError> {
        let (client, base) = self.http.prepare(provider)?;
        let mut models: Vec<ModelInfo> = Vec::new();
        let mut page: Option<String> = None;
        // 一页 1000 条绰绰有余；翻页只是兜底，最多翻几页
        for _ in 0..5 {
            let mut url = format!("{base}/models?pageSize=1000");
            if let Some(t) = &page {
                url.push_str(&format!("&pageToken={}", pct_encode(t)));
            }
            let rb = client.get(url).timeout(Duration::from_secs(20));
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
            models.extend(parse_model_list(&v));
            page = v.get("nextPageToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
            if page.is_none() {
                break;
            }
        }
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(models)
    }
}

fn parse_model_list(v: &Value) -> Vec<ModelInfo> {
    const SKIP: [&str; 8] = ["embedding", "imagen", "veo", "aqa", "-tts", "-image", "native-audio", "-live"];
    let arr = v.get("models").and_then(Value::as_array).cloned().unwrap_or_default();
    arr.iter()
        .filter_map(|m| {
            let id = bare_model(m.get("name")?.as_str()?).to_string();
            // 只留能对话生成的
            let methods = m.get("supportedGenerationMethods").and_then(Value::as_array);
            if let Some(methods) = methods
                && !methods.iter().any(|x| x.as_str() == Some("generateContent"))
            {
                return None;
            }
            if SKIP.iter().any(|s| id.contains(s)) {
                return None;
            }
            let mut info = guess_model_info(&id);
            info.name = m.get("displayName").and_then(Value::as_str).map(str::to_string);
            if let Some(n) = m.get("inputTokenLimit").and_then(Value::as_u64) {
                info.context_window = Some(n);
            }
            if let Some(n) = m.get("outputTokenLimit").and_then(Value::as_u64) {
                info.listed_max_output_tokens = u32::try_from(n).ok().filter(|n| *n > 0);
            }
            if let Some(b) = m.get("thinking").and_then(Value::as_bool) {
                info.reasoning = b;
            }
            if let Some(arr) =
                m.get("supportedThinkingLevels").or_else(|| m.get("thinkingLevels")).and_then(Value::as_array)
            {
                let mut efforts = Vec::new();
                for item in arr {
                    if let Some(s) = item.as_str()
                        && let Some(e) = ReasoningEffort::from_api_str(s)
                        && !efforts.contains(&e)
                    {
                        efforts.push(e);
                    }
                }
                efforts.sort_by_key(ReasoningEffort::rank);
                info.reasoning_efforts = efforts;
            }
            Some(info)
        })
        .collect()
}

// ---- 请求构造 ----

fn is_thinking_level_model(model: &str) -> bool {
    let id = model.to_lowercase();
    id.contains("gemini-3") || id.contains("gemini-4") || id.contains("gemini-5")
}

/// 思考配置。2.5 系列按 token 预算；3 及以上系列按 `thinkingLevel` 档位。
fn thinking_config(model: &str, effort: ReasoningEffort) -> Value {
    let id = model.to_lowercase();
    if is_thinking_level_model(&id) {
        let level = match effort {
            // 3+ 系列里 Pro 关不掉思考，最低一档是「低」；Flash 等可降到 minimal
            ReasoningEffort::Off if id.contains("pro") => "low",
            ReasoningEffort::Off => "minimal",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::XHigh | ReasoningEffort::Max => "xhigh",
        };
        return json!({ "includeThoughts": effort != ReasoningEffort::Off, "thinkingLevel": level });
    }
    let budget = match effort {
        // 2.5 Pro 关不掉思考，最少 128
        ReasoningEffort::Off if id.contains("pro") => 128,
        ReasoningEffort::Off => 0,
        ReasoningEffort::Low => 1_024,
        ReasoningEffort::Medium => 4_096,
        ReasoningEffort::High => 8_192,
        ReasoningEffort::XHigh => 16_384,
        ReasoningEffort::Max => 24_576,
    };
    json!({ "includeThoughts": effort != ReasoningEffort::Off, "thinkingBudget": budget })
}

/// `max_tokens` 是请求里带的输出上限，`None` 就不带。
fn build_body(provider: &ProviderConfig, req: &LlmRequest, max_tokens: Option<u32>) -> Value {
    let info = model_info(provider, &req.model);
    let (system, contents) = convert_contents(req);
    let mut body = json!({ "contents": contents });
    if !system.is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
    }
    if !req.tools.is_empty() {
        let decls: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let mut d = json!({ "name": t.name, "description": t.description });
                let schema = sanitize_schema(&t.parameters);
                // 没有参数的工具不能给空的 `properties`
                if schema.get("properties").and_then(Value::as_object).is_some_and(|p| !p.is_empty()) {
                    d["parameters"] = schema;
                }
                d
            })
            .collect();
        body["tools"] = json!([{ "functionDeclarations": decls }]);
    }
    let mut config = Map::new();
    if let Some(mt) = max_tokens {
        config.insert("maxOutputTokens".to_string(), json!(mt));
    }
    if let Some(t) = req.temperature {
        config.insert("temperature".to_string(), json!(t));
    }
    if info.reasoning {
        let effort = req.reasoning_effort.clamp_to(&info.reasoning_efforts);
        config.insert("thinkingConfig".to_string(), thinking_config(&req.model, effort));
    }
    if !config.is_empty() {
        body["generationConfig"] = Value::Object(config);
    }
    body
}

/// JSON Schema → Gemini 认的 OpenAPI 子集：去掉不认的字段，`["string","null"]` 这类写法改成 `nullable`。
fn sanitize_schema(v: &Value) -> Value {
    let Some(map) = v.as_object() else {
        return json!({ "type": "string" });
    };
    let mut out = Map::new();
    let mut nullable = map.get("nullable").and_then(Value::as_bool).unwrap_or(false);
    let mut ty = match map.get("type") {
        Some(Value::String(t)) => Some(t.to_lowercase()),
        Some(Value::Array(ts)) => {
            nullable |= ts.iter().any(|t| t.as_str() == Some("null"));
            ts.iter().filter_map(Value::as_str).find(|t| *t != "null").map(str::to_lowercase)
        }
        _ => None,
    };
    if ty.is_none() && map.contains_key("properties") {
        ty = Some("object".to_string());
    }
    if let Some(t) = &ty {
        out.insert("type".to_string(), json!(t));
    }
    if nullable {
        out.insert("nullable".to_string(), json!(true));
    }
    if let Some(d) = map.get("description").and_then(Value::as_str) {
        out.insert("description".to_string(), json!(d));
    }
    // `enum` 只有字符串类型能用，值也得是字符串
    let enum_values =
        map.get("enum").and_then(Value::as_array).cloned().or_else(|| map.get("const").map(|c| vec![c.clone()]));
    if let Some(values) = enum_values
        && ty.as_deref().is_none_or(|t| t == "string")
    {
        let strings: Vec<Value> = values
            .iter()
            .map(|x| match x {
                Value::String(s) => json!(s),
                other => json!(other.to_string()),
            })
            .collect();
        out.insert("enum".to_string(), Value::Array(strings));
        out.entry("type".to_string()).or_insert(json!("string"));
    }
    if let Some(f) = map.get("format").and_then(Value::as_str) {
        let ok = match ty.as_deref() {
            Some("string") => matches!(f, "enum" | "date-time"),
            Some("integer") => matches!(f, "int32" | "int64"),
            Some("number") => matches!(f, "float" | "double"),
            _ => false,
        };
        if ok {
            out.insert("format".to_string(), json!(f));
        }
    }
    let numeric = matches!(ty.as_deref(), Some("integer" | "number"));
    for key in ["minimum", "maximum"] {
        if numeric && let Some(n) = map.get(key).filter(|n| n.is_number()) {
            out.insert(key.to_string(), n.clone());
        }
    }
    if ty.as_deref() == Some("array") {
        for key in ["minItems", "maxItems"] {
            if let Some(n) = map.get(key).filter(|n| n.is_number()) {
                out.insert(key.to_string(), n.clone());
            }
        }
        // 数组必须写明元素类型
        let items = map.get("items").map(sanitize_schema).unwrap_or_else(|| json!({ "type": "string" }));
        out.insert("items".to_string(), items);
    }
    if let Some(props) = map.get("properties").and_then(Value::as_object) {
        let cleaned: Map<String, Value> = props.iter().map(|(k, p)| (k.clone(), sanitize_schema(p))).collect();
        if let Some(required) = map.get("required").and_then(Value::as_array) {
            let required: Vec<Value> =
                required.iter().filter(|r| r.as_str().is_some_and(|r| cleaned.contains_key(r))).cloned().collect();
            if !required.is_empty() {
                out.insert("required".to_string(), Value::Array(required));
            }
        }
        out.insert("properties".to_string(), Value::Object(cleaned));
    }
    if let Some(any) = map.get("anyOf").or_else(|| map.get("oneOf")).and_then(Value::as_array) {
        let variants: Vec<Value> = any.iter().map(sanitize_schema).collect();
        out.insert("anyOf".to_string(), Value::Array(variants));
        out.remove("type");
    }
    Value::Object(out)
}

fn inline_data(media_type: &str, data: &str) -> Value {
    json!({ "inlineData": { "mimeType": media_type, "data": data } })
}

/// 返回（系统提示词，对话内容）。
fn convert_contents(req: &LlmRequest) -> (String, Vec<Value>) {
    let mut system = req.system.trim().to_string();
    let mut contents: Vec<Value> = Vec::with_capacity(req.messages.len());
    // 调用 id → 函数名：回传工具结果时要写函数名
    let mut names: HashMap<String, String> = HashMap::new();
    let mut tool_parts: Vec<Value> = Vec::new();
    let mut pending_images: Vec<Value> = Vec::new();
    for m in &req.messages {
        if m.role != Role::Tool {
            flush_tool_results(&mut contents, &mut tool_parts, &mut pending_images);
        }
        match m.role {
            Role::System => {
                let t = m.text();
                if !t.trim().is_empty() {
                    if !system.is_empty() {
                        system.push_str("\n\n");
                    }
                    system.push_str(t.trim());
                }
            }
            Role::User => {
                let mut parts: Vec<Value> = m
                    .parts
                    .iter()
                    .filter_map(|p| match p {
                        Part::Text { text } if !text.trim().is_empty() => Some(json!({ "text": text })),
                        Part::Image { media_type, data, .. } => Some(inline_data(media_type, data)),
                        _ => None,
                    })
                    .collect();
                if parts.is_empty() {
                    parts.push(json!({ "text": ::djg_l10n::t!("(空消息)") }));
                }
                contents.push(json!({ "role": "user", "parts": parts }));
            }
            Role::Assistant => {
                for c in &m.tool_calls {
                    names.insert(c.id.clone(), c.name.clone());
                }
                let parts = model_parts(m, &req.model);
                if !parts.is_empty() {
                    contents.push(json!({ "role": "model", "parts": parts }));
                }
            }
            Role::Tool => {
                let id = m.tool_call_id.clone().unwrap_or_default();
                let name = names.get(&id).cloned().unwrap_or_else(|| "tool".to_string());
                let text = m.text();
                let mut response = json!({
                    "name": name,
                    "response": { "output": if text.is_empty() { ::djg_l10n::t!("(无输出)").to_string() } else { text } },
                });
                // 服务端自己给的 id 才回传；我们编的不带
                if !id.starts_with(OWN_ID_PREFIX) && !id.is_empty() {
                    response["id"] = json!(id);
                }
                tool_parts.push(json!({ "functionResponse": response }));
                let mut first = true;
                for p in &m.parts {
                    if let Part::Image { media_type, data, .. } = p {
                        if first {
                            pending_images.push(json!({ "text": format!("Image(s) returned by tool call {id}:") }));
                            first = false;
                        }
                        pending_images.push(inline_data(media_type, data));
                    }
                }
            }
        }
    }
    flush_tool_results(&mut contents, &mut tool_parts, &mut pending_images);
    (system, contents)
}

/// 同一批工具结果合成一条用户内容；它们带的图片另起一条紧跟其后。
fn flush_tool_results(contents: &mut Vec<Value>, tool_parts: &mut Vec<Value>, images: &mut Vec<Value>) {
    if !tool_parts.is_empty() {
        contents.push(json!({ "role": "user", "parts": std::mem::take(tool_parts) }));
    }
    if !images.is_empty() {
        contents.push(json!({ "role": "user", "parts": std::mem::take(images) }));
    }
}

/// 一条助手消息的 `parts`：同一个模型产生的原样放回（带着思考签名）；否则按文字与工具调用重新拼。
fn model_parts(m: &Message, model: &str) -> Vec<Value> {
    if let Some(parts) = own_data(m, PROTOCOL_GEMINI, model).and_then(|d| d.get("parts")).and_then(Value::as_array) {
        return parts.clone();
    }
    let mut parts: Vec<Value> = Vec::new();
    let text = m.text();
    if !text.trim().is_empty() {
        parts.push(json!({ "text": text }));
    }
    for (i, c) in m.tool_calls.iter().enumerate() {
        let mut call = json!({ "functionCall": { "name": c.name, "args": tool_args_object(&c.arguments) } });
        if !c.id.starts_with(OWN_ID_PREFIX) {
            call["functionCall"]["id"] = json!(c.id);
        }
        // Gemini 3 及以上要求每步的第一个函数调用带签名；这段历史不是它写的，就用占位值通过校验
        if i == 0 && is_thinking_level_model(model) {
            call["thoughtSignature"] = json!(SKIP_SIGNATURE);
        }
        parts.push(call);
    }
    parts
}

// ---- 流式解析 ----

static CALL_SEQ: AtomicU64 = AtomicU64::new(0);

fn new_call_id() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    format!("{OWN_ID_PREFIX}{nanos:x}{:x}", CALL_SEQ.fetch_add(1, Ordering::Relaxed))
}

struct Decoder {
    model: String,
    finish: Option<FinishReason>,
    usage: Option<Usage>,
    /// 模型这一步输出的 `parts`（不含思考摘要），回传时原样放回。
    parts: Vec<Value>,
    tools: usize,
    /// 带签名的内容：只有它们回传时是必须的
    has_signature: bool,
}

impl Decoder {
    fn new(model: String) -> Self {
        Self { model, finish: None, usage: None, parts: Vec::new(), tools: 0, has_signature: false }
    }

    fn read_usage(&mut self, u: &Value) {
        let get = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        let thoughts = get("thoughtsTokenCount");
        self.usage = Some(Usage {
            input_tokens: get("promptTokenCount"),
            // 思考的 token 不在 candidatesTokenCount 里，但同样按输出计费、占上下文
            output_tokens: get("candidatesTokenCount") + thoughts,
            cache_read_tokens: get("cachedContentTokenCount"),
            cache_read_reported: Some(u.get("cachedContentTokenCount").and_then(Value::as_u64).is_some()),
            cache_write_tokens: 0,
            reasoning_tokens: thoughts,
        });
    }

    fn part(&mut self, part: &Value, out: &mut Vec<StreamChunk>) {
        let signature = part.get("thoughtSignature").and_then(Value::as_str).filter(|s| !s.is_empty());
        let thought = part.get("thought").and_then(Value::as_bool).unwrap_or(false);
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            if thought {
                // 思考摘要只用来显示，不回传
                if !text.is_empty() {
                    out.push(StreamChunk::Reasoning(text.to_string()));
                }
                return;
            }
            if !text.is_empty() {
                out.push(StreamChunk::Text(text.to_string()));
            }
            // 相邻的文字合成一块；带签名的块不再并入后面的
            let merged = match self.parts.last_mut() {
                Some(last) if last.get("text").is_some() && last.get("thoughtSignature").is_none() => {
                    let joined = format!("{}{text}", last["text"].as_str().unwrap_or_default());
                    last["text"] = json!(joined);
                    if let Some(s) = signature {
                        last["thoughtSignature"] = json!(s);
                    }
                    true
                }
                _ => false,
            };
            if !merged && (!text.is_empty() || signature.is_some()) {
                let mut p = json!({ "text": text });
                if let Some(s) = signature {
                    p["thoughtSignature"] = json!(s);
                }
                self.parts.push(p);
            }
            self.has_signature |= signature.is_some();
        } else if let Some(call) = part.get("functionCall") {
            let name = call.get("name").and_then(Value::as_str).unwrap_or_default().to_string();
            let args = call.get("args").cloned().unwrap_or_else(|| json!({}));
            let id = call
                .get("id")
                .and_then(Value::as_str)
                .filter(|i| !i.is_empty())
                .map(str::to_string)
                .unwrap_or_else(new_call_id);
            out.push(StreamChunk::ToolCallDelta {
                index: self.tools,
                id: Some(id.clone()),
                name: Some(name.clone()),
                arguments: args.to_string(),
            });
            self.tools += 1;
            let mut p = json!({ "functionCall": { "name": name, "args": args } });
            // 服务端没给 id 的，回传时也不写，保持与它原来输出的一致
            if !id.starts_with(OWN_ID_PREFIX) {
                p["functionCall"]["id"] = json!(id);
            }
            if let Some(s) = signature {
                p["thoughtSignature"] = json!(s);
                self.has_signature = true;
            }
            self.parts.push(p);
        } else if let Some(s) = signature {
            // 只带签名的空片段：签名属于前面的内容，要保留
            self.parts.push(json!({ "text": "", "thoughtSignature": s }));
            self.has_signature = true;
        }
    }
}

fn finish_reason(reason: &str, has_calls: bool) -> Result<FinishReason, LlmError> {
    Ok(match reason {
        "STOP" if has_calls => FinishReason::ToolCalls,
        "STOP" | "FINISH_REASON_UNSPECIFIED" | "OTHER" | "LANGUAGE" => FinishReason::Stop,
        "MAX_TOKENS" => FinishReason::Length,
        "SAFETY"
        | "RECITATION"
        | "BLOCKLIST"
        | "PROHIBITED_CONTENT"
        | "SPII"
        | "IMAGE_SAFETY"
        | "IMAGE_PROHIBITED_CONTENT" => FinishReason::ContentFilter,
        other => {
            return Err(LlmError::Server {
                status: 503,
                message: ::djg_l10n::t!("模型因「{other}」提前终止"; other: other),
            });
        }
    })
}

impl SseDecoder for Decoder {
    fn event(&mut self, data: &str) -> Result<Vec<StreamChunk>, LlmError> {
        let v: Value =
            serde_json::from_str(data).map_err(|e| LlmError::Protocol(::djg_l10n::t!("无法解析流数据：{e}"; e: e)))?;
        // 出错时整个片段是 {"error": {...}}（个别情况外面还套一层数组）
        let err = v.get("error").or_else(|| v.pointer("/0/error"));
        if let Some(err) = err {
            let status = err.get("code").and_then(Value::as_u64).unwrap_or(500) as u16;
            let message =
                err.get("message").and_then(Value::as_str).unwrap_or(::djg_l10n::t!("服务端返回了错误")).to_string();
            return Err(if status == 429 {
                LlmError::RateLimit { message, retry_after: retry_delay(data) }
            } else {
                classify(status, message, None)
            });
        }
        if let Some(block) = v.pointer("/promptFeedback/blockReason").and_then(Value::as_str) {
            return Err(LlmError::BadRequest {
                status: 400,
                message: ::djg_l10n::t!("请求被 Gemini 的安全策略拦截（{block}）"; block: block),
            });
        }
        let mut out = Vec::new();
        if let Some(u) = v.get("usageMetadata").filter(|u| u.is_object()) {
            self.read_usage(u);
        }
        let Some(cands) = v.get("candidates").and_then(Value::as_array) else {
            return Ok(out);
        };
        // 只取第一个候选
        if let Some(cand) = cands.first() {
            if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
                for p in parts {
                    self.part(p, &mut out);
                }
            }
            if let Some(r) = cand.get("finishReason").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                self.finish = Some(finish_reason(r, self.tools > 0)?);
            }
        }
        Ok(out)
    }

    fn done(&self) -> bool {
        false
    }

    fn finished(&self) -> bool {
        self.finish.is_some()
    }

    fn finish(&mut self) -> Vec<StreamChunk> {
        let mut out = Vec::new();
        // 没有签名的话原样回传没有意义，下一步按文字与工具调用重新拼就行
        if self.has_signature && !self.parts.is_empty() {
            out.push(StreamChunk::ProviderData(json!({
                "protocol": PROTOCOL_GEMINI,
                "model": self.model,
                "parts": std::mem::take(&mut self.parts),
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
mod tests {
    use super::*;

    #[test]
    fn 模型列表里的输出上限算服务端报的() {
        let listed = parse_model_list(&json!({"models": [
            {"name": "models/gemini-2.5-pro", "inputTokenLimit": 1048576, "outputTokenLimit": 65536},
            {"name": "models/gemini-2.5-flash"}
        ]}));
        let limit = |id: &str| listed.iter().find(|m| m.id == id).and_then(|m| m.listed_max_output_tokens);
        assert_eq!(limit("gemini-2.5-pro"), Some(65_536));
        assert_eq!(limit("gemini-2.5-flash"), None);
    }
}
