//! 四种入站协议的统一中间表示（参考 magpie `internal/gateway/ir.go`）：
//! 负责入站解析、流式 SSE 编码、非流式 JSON 聚合、错误格式转换与透传用量嗅探。

pub mod anthropic;
pub mod catalog;
pub mod gemini;
pub mod ollama;
pub mod openai_chat;
pub mod openai_responses;

use bytes::Bytes;
use djg_core::{ChunkStream, LlmError, LlmRequest, Message, Part, Usage};
use http::{Response, StatusCode, header};
use http_body_util::Full;
use http_body_util::combinators::UnsyncBoxBody;
use serde_json::{Value, json};

use crate::config::{PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES};

/// 网关对外 HTTP 响应体（既可以是内存全量字节，也可以是 SSE 流）。
pub type GatewayBody = UnsyncBoxBody<Bytes, std::io::Error>;

pub fn full_body(bytes: impl Into<Bytes>) -> GatewayBody {
    use http_body_util::BodyExt as _;
    Full::new(bytes.into()).map_err(|never| match never {}).boxed_unsync()
}

pub fn json_response(status: StatusCode, value: &Value) -> Response<GatewayBody> {
    let bytes = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(full_body(bytes))
        .expect("valid json response")
}

/// 网关支持的五种线协议。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireProtocol {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
    Gemini,
    Ollama,
}

impl WireProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => PROTOCOL_OPENAI_CHAT,
            Self::OpenAiResponses => PROTOCOL_OPENAI_RESPONSES,
            Self::Anthropic => PROTOCOL_ANTHROPIC,
            Self::Gemini => PROTOCOL_GEMINI,
            Self::Ollama => "ollama",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::OpenAiChat => "OpenAI Chat",
            Self::OpenAiResponses => "Responses",
            Self::Anthropic => "Anthropic",
            Self::Gemini => "Gemini",
            Self::Ollama => "Ollama",
        }
    }
}

/// 解析后的统一网关请求。
#[derive(Clone, Debug)]
pub struct GatewayRequest {
    pub model: String,
    pub stream: bool,
    pub llm: LlmRequest,
    /// OpenAI Chat: `stream_options.include_usage`
    pub include_usage: bool,
    /// 客户端传递的会话标识（用于提示词缓存亲和与路由粘性）。
    pub client_session_hint: Option<String>,
    /// Gemini / Ollama: 是否在回复中包含思考文本。
    pub include_thoughts: bool,
    /// Ollama: 区分 `/api/generate`（true）与 `/api/chat`（false）。
    pub ollama_generate: bool,
}

/// 按对应协议的原生格式构造错误响应。
pub fn error_response(proto: WireProtocol, status: StatusCode, code: &str, message: &str) -> Response<GatewayBody> {
    let body = match proto {
        WireProtocol::OpenAiChat | WireProtocol::OpenAiResponses => {
            let err_type = match status.as_u16() {
                401 => "authentication_error",
                403 => "permission_error",
                404 => "not_found_error",
                429 => "rate_limit_error",
                500..=599 => "server_error",
                _ => "invalid_request_error",
            };
            json!({
                "error": {
                    "message": message,
                    "type": err_type,
                    "code": code,
                }
            })
        }
        WireProtocol::Anthropic => {
            let err_type = match status.as_u16() {
                401 => "authentication_error",
                403 => "permission_error",
                404 => "not_found_error",
                429 => "rate_limit_error",
                529 => "overloaded_error",
                500..=599 => "api_error",
                _ => "invalid_request_error",
            };
            json!({
                "type": "error",
                "error": {
                    "type": err_type,
                    "message": message,
                }
            })
        }
        WireProtocol::Gemini => {
            let grpc = match status.as_u16() {
                400 => "INVALID_ARGUMENT",
                401 => "UNAUTHENTICATED",
                403 => "PERMISSION_DENIED",
                404 => "NOT_FOUND",
                429 => "RESOURCE_EXHAUSTED",
                504 => "DEADLINE_EXCEEDED",
                500..=599 => "INTERNAL",
                _ => "INVALID_ARGUMENT",
            };
            json!({
                "error": {
                    "code": status.as_u16(),
                    "message": message,
                    "status": grpc,
                }
            })
        }
        WireProtocol::Ollama => {
            json!({ "error": message })
        }
    };
    json_response(status, &body)
}

/// 将引擎 `LlmError` 映射为 `(HTTP 状态码, 错误码, 错误文案)`。
pub fn map_llm_error(err: &LlmError) -> (StatusCode, &'static str, String) {
    match err {
        LlmError::Auth(m) => (StatusCode::UNAUTHORIZED, "invalid_api_key", m.clone()),
        LlmError::RateLimit { message, .. } => (StatusCode::TOO_MANY_REQUESTS, "rate_limit_exceeded", message.clone()),
        LlmError::ContextOverflow(m) => (StatusCode::BAD_REQUEST, "context_length_exceeded", m.clone()),
        LlmError::BadRequest { status, message } => {
            (StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_REQUEST), "invalid_request", message.clone())
        }
        LlmError::Budget(m) => (StatusCode::PAYMENT_REQUIRED, "budget_exceeded", m.clone()),
        LlmError::Server { status, message } => {
            let code = StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY);
            let mapped = if code.is_server_error() { code } else { StatusCode::BAD_GATEWAY };
            (mapped, "upstream_error", message.clone())
        }
        LlmError::IdleTimeout => (StatusCode::GATEWAY_TIMEOUT, "timeout", err.to_string()),
        LlmError::Network(m) => (StatusCode::BAD_GATEWAY, "upstream_network_error", m.clone()),
        LlmError::Protocol(m) => (StatusCode::BAD_GATEWAY, "upstream_protocol_error", m.clone()),
        LlmError::Config(m) => (StatusCode::INTERNAL_SERVER_ERROR, "configuration_error", m.clone()),
        LlmError::Cancelled => {
            (StatusCode::from_u16(499).unwrap_or(StatusCode::BAD_GATEWAY), "cancelled", err.to_string())
        }
    }
}

/// 解析入站请求体。
pub fn parse_request(proto: WireProtocol, body: &[u8]) -> Result<GatewayRequest, String> {
    match proto {
        WireProtocol::OpenAiChat => openai_chat::parse(body),
        WireProtocol::OpenAiResponses => openai_responses::parse(body),
        WireProtocol::Anthropic => anthropic::parse(body),
        WireProtocol::Gemini => gemini::parse(body),
        WireProtocol::Ollama => match ollama::parse_request(body, false)? {
            ollama::OllamaParsed::Chat(req) => Ok(req),
            ollama::OllamaParsed::Warmup { .. } => {
                Err(::djg_l10n::t!("请求 JSON 无效：{e}"; e: "empty messages").to_string())
            }
        },
    }
}

/// 将统一 `ChunkStream` 编码为目标协议的流式响应（SSE 或 Ollama NDJSON）。
pub fn encode_stream_response(
    proto: WireProtocol,
    model: String,
    include_usage: bool,
    include_thoughts: bool,
    ollama_generate: bool,
    started: std::time::Instant,
    stream: ChunkStream,
) -> Response<GatewayBody> {
    let (content_type, body) = match proto {
        WireProtocol::OpenAiChat => {
            ("text/event-stream; charset=utf-8", openai_chat::encode_sse(model, include_usage, stream))
        }
        WireProtocol::OpenAiResponses => {
            ("text/event-stream; charset=utf-8", openai_responses::encode_sse(model, stream))
        }
        WireProtocol::Anthropic => ("text/event-stream; charset=utf-8", anthropic::encode_sse(model, stream)),
        WireProtocol::Gemini => {
            ("text/event-stream; charset=utf-8", gemini::encode_sse(model, include_thoughts, stream))
        }
        WireProtocol::Ollama => (
            "application/x-ndjson; charset=utf-8",
            ollama::encode_ndjson(model, ollama_generate, include_thoughts, started, stream),
        ),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .expect("valid stream response")
}

/// 将统一 `ChunkStream` 聚合为目标协议的非流式 JSON 响应。
pub async fn encode_json_response(
    proto: WireProtocol,
    model: String,
    include_thoughts: bool,
    ollama_generate: bool,
    started: std::time::Instant,
    stream: ChunkStream,
) -> Result<(Response<GatewayBody>, Usage), LlmError> {
    let (value, usage) = match proto {
        WireProtocol::OpenAiChat => openai_chat::collect_json(model, stream).await?,
        WireProtocol::OpenAiResponses => openai_responses::collect_json(model, stream).await?,
        WireProtocol::Anthropic => anthropic::collect_json(model, stream).await?,
        WireProtocol::Gemini => gemini::collect_json(model, include_thoughts, stream).await?,
        WireProtocol::Ollama => ollama::collect_json(model, ollama_generate, include_thoughts, started, stream).await?,
    };
    Ok((json_response(StatusCode::OK, &value), usage))
}

/// 解析 data URL（`data:image/png;base64,xxxx`）为 `Part::Image`。
pub(crate) fn parse_data_url_image(url: &str) -> Option<Part> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let media_type = meta.split(';').next()?.trim();
    if !meta.contains(";base64") || media_type.is_empty() || data.trim().is_empty() {
        return None;
    }
    Some(Part::Image { media_type: media_type.to_string(), data: data.trim().to_string(), name: None })
}

/// 估算 `LlmRequest` 的保守输入 token 数。
pub fn estimate_request_input(req: &LlmRequest) -> u64 {
    let schema = serde_json::to_string(&req.tools).unwrap_or_default();
    djg_core::compaction::estimate_tokens(&req.messages)
        .saturating_add(djg_core::compaction::estimate_text_tokens(&req.system))
        .saturating_add(djg_core::compaction::estimate_text_tokens(&schema))
}

/// 从 JSON Schema / 消息文本中合并多条系统提示。
pub(crate) fn push_system_line(system: &mut String, text: &str) {
    let t = text.trim();
    if t.is_empty() {
        return;
    }
    if !system.is_empty() {
        system.push_str("\n\n");
    }
    system.push_str(t);
}

/// 保证消息列表里 tool_result 都有对应的角色与文本。
pub(crate) fn message_has_images(messages: &[Message]) -> bool {
    messages.iter().any(|m| m.parts.iter().any(|p| matches!(p, Part::Image { .. })))
}

/// 合并流式工具调用分片。
#[derive(Default)]
pub(crate) struct ToolCallAccum {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

pub(crate) fn apply_tool_call_delta(
    calls: &mut Vec<ToolCallAccum>,
    index: usize,
    id: Option<String>,
    name: Option<String>,
    arguments: String,
) {
    while calls.len() <= index {
        calls.push(ToolCallAccum::default());
    }
    let entry = &mut calls[index];
    if let Some(id) = id
        && !id.is_empty()
    {
        entry.id = id;
    }
    if let Some(name) = name
        && !name.is_empty()
    {
        entry.name = name;
    }
    entry.arguments.push_str(&arguments);
}

/// 把累积的 JSON 参数字符串安全解析成对象。
pub(crate) fn parse_args_object(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return json!({});
    }
    serde_json::from_str::<Value>(trimmed).unwrap_or_else(|_| json!({}))
}

/// 生成符合 OpenAI 习惯的随机响应 ID。
pub(crate) fn new_resp_id(prefix: &str) -> String {
    format!("{prefix}_{}", uuid::Uuid::new_v4().simple())
}

/// 构造一条 SSE 事件帧（带可选 `event:` 行）。
pub(crate) fn sse_frame(event: Option<&str>, data: &Value) -> Bytes {
    let payload = serde_json::to_string(data).unwrap_or_else(|_| "{}".to_string());
    if let Some(ev) = event {
        Bytes::from(format!("event: {ev}\ndata: {payload}\n\n"))
    } else {
        Bytes::from(format!("data: {payload}\n\n"))
    }
}

/// 构造一个流式 `GatewayBody`。
pub(crate) fn stream_body<S>(stream: S) -> GatewayBody
where
    S: futures::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    use http_body_util::BodyExt as _;
    use http_body_util::StreamBody;
    use hyper::body::Frame;
    let mapped = futures::StreamExt::map(stream, |res| res.map(Frame::data));
    StreamBody::new(mapped).boxed_unsync()
}

/// 被动嗅探透传响应中的用量字段（SSE / JSON），绝不修改上游字节。
pub struct UsageSniffer {
    proto: WireProtocol,
    buf: String,
    pub usage: Usage,
}

impl UsageSniffer {
    pub fn new(proto: WireProtocol) -> Self {
        Self { proto, buf: String::new(), usage: Usage::default() }
    }

    /// 喂入一段 SSE 字节流；按行提取 `data: {...}`。
    pub fn feed_sse(&mut self, chunk: &[u8]) {
        if self.buf.len() > 256 * 1024 {
            // 保护内存：避免异常超长行无限增长
            self.buf.clear();
        }
        self.buf.push_str(&String::from_utf8_lossy(chunk));
        while let Some(nl) = self.buf.find('\n') {
            let line = self.buf[..nl].trim_end_matches('\r').to_string();
            self.buf.drain(..=nl);
            if let Some(data) = line.strip_prefix("data:") {
                let payload = data.trim();
                if payload.is_empty() || payload == "[DONE]" {
                    continue;
                }
                if let Ok(v) = serde_json::from_str::<Value>(payload) {
                    self.extract_from_value(&v);
                }
            }
        }
    }

    /// 结束 SSE 嗅探，处理末尾无换行的残留行。
    pub fn finish_sse(&mut self) {
        if !self.buf.trim().is_empty() {
            let line = self.buf.trim().to_string();
            self.buf.clear();
            if let Some(data) = line.strip_prefix("data:") {
                let payload = data.trim();
                if !payload.is_empty()
                    && payload != "[DONE]"
                    && let Ok(v) = serde_json::from_str::<Value>(payload)
                {
                    self.extract_from_value(&v);
                }
            }
        }
    }

    /// 从完整 JSON 响应体提取用量。
    pub fn feed_json(&mut self, bytes: &[u8]) {
        if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
            self.extract_from_value(&v);
        }
    }

    fn extract_from_value(&mut self, v: &Value) {
        match self.proto {
            WireProtocol::OpenAiChat => openai_chat::sniff_usage(v, &mut self.usage),
            WireProtocol::OpenAiResponses => openai_responses::sniff_usage(v, &mut self.usage),
            WireProtocol::Anthropic => anthropic::sniff_usage(v, &mut self.usage),
            WireProtocol::Gemini => gemini::sniff_usage(v, &mut self.usage),
            WireProtocol::Ollama => {}
        }
    }
}
