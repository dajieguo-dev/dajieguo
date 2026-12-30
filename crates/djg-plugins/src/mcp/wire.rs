//! MCP 协议的线上格式：消息、版本、错误码，工具定义的解析与摘要，调用结果的解析。
//!
//! 协议有新旧两种连接流程：
//! - 新版（`2026-07-28` 起）没有握手，每个请求自己带版本和能力（`_meta`），用 `server/discover` 探测；
//! - 旧版（`2025-11-25` 及更早）先 `initialize` 再 `notifications/initialized`，服务还可以反过来给客户端发请求。
//!
//! 这里只放和传输无关的部分；怎么发、怎么收在 `stdio.rs` 和 `http.rs`，两种流程怎么选在 `client.rs`。

use std::fmt;
use std::time::Duration;

use serde_json::{Map, Value, json};

/// 新版协议。
pub const MODERN: &str = "2026-07-28";
/// 旧版里认得的协议版本，新的在前。握手时报第一个，服务回哪个就用哪个（必须在这个表里）。
pub const LEGACY: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

pub const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
pub const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

pub const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub const ERR_HEADER_MISMATCH: i64 = -32020;
pub const ERR_MISSING_CAPABILITY: i64 = -32021;
pub const ERR_UNSUPPORTED_VERSION: i64 = -32022;

/// 单条消息（stdio 的一行，HTTP 的一个响应体）的大小上限。
pub const MAX_MESSAGE_BYTES: usize = 16 << 20;
/// 工具说明里 `description` 给模型看的最长字数（服务写得再长也只取前面这些）。
pub const MAX_DESCRIPTION_CHARS: usize = 4000;
/// 一个工具的参数说明（JSON Schema）最大的序列化长度。
pub const MAX_SCHEMA_BYTES: usize = 64 << 10;
/// 一个服务最多接入多少个工具。
pub const MAX_TOOLS: usize = 500;

#[derive(Clone, Debug)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

/// 一次请求失败的原因。`Display` 的文字直接给用户看，也给模型看。
#[derive(Debug)]
pub enum McpError {
    /// 服务回了 JSON-RPC 错误。
    Rpc(RpcError),
    Transport(String),
    Http {
        status: u16,
        body: String,
    },
    /// 连接已经断了（进程退出、流被关掉）。
    Closed(String),
    Timeout(Duration),
    Cancelled,
    /// 回应的内容不符合协议。
    Protocol(String),
    TooLarge,
    /// 服务要的东西大结果没有实现（补充输入、旧的传输方式……）。
    Unsupported(String),
}

impl fmt::Display for McpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Rpc(e) => {
                f.write_str(&::djg_l10n::t!("服务返回错误（{code}）：{message}"; code: e.code, message: e.message))
            }
            Self::Transport(e) => f.write_str(&::djg_l10n::t!("连接出错：{e}"; e: e)),
            Self::Http { status: 401, .. } => {
                f.write_str(::djg_l10n::t!("服务拒绝了认证（HTTP 401），请检查认证令牌。"))
            }
            Self::Http { status: 403, .. } => f.write_str(::djg_l10n::t!("服务拒绝访问（HTTP 403）。")),
            Self::Http { status, body } if body.trim().is_empty() => {
                f.write_str(&::djg_l10n::t!("服务返回了 HTTP {status}。"; status: status))
            }
            Self::Http { status, body } => {
                let body: String = body.trim().chars().take(300).collect();
                f.write_str(&::djg_l10n::t!("服务返回了 HTTP {status}：{body}"; status: status, body: body))
            }
            Self::Closed(reason) => f.write_str(&::djg_l10n::t!("连接已断开：{reason}"; reason: reason)),
            Self::Timeout(after) => f.write_str(&::djg_l10n::t!(
                "等了 {duration}，服务还没有回应。";
                duration: ::djg_l10n::units::duration_ms(after.as_millis().min(u128::from(u64::MAX)) as u64)
            )),
            Self::Cancelled => f.write_str(::djg_l10n::t!("已取消。")),
            Self::Protocol(e) => f.write_str(&::djg_l10n::t!("服务的回应不符合 MCP 协议：{e}"; e: e)),
            Self::TooLarge => {
                f.write_str(&::djg_l10n::t!("服务的回应超过了 {mb} MiB 的上限，已丢弃。"; mb: MAX_MESSAGE_BYTES >> 20))
            }
            Self::Unsupported(e) => f.write_str(e),
        }
    }
}

impl std::error::Error for McpError {}

impl From<RpcError> for McpError {
    fn from(e: RpcError) -> Self {
        Self::Rpc(e)
    }
}

/// 服务发来的通知（工具清单变了之类）。
#[derive(Clone, Debug)]
pub struct Note {
    pub method: String,
    pub params: Value,
}

/// 从服务收到的一条消息。
#[derive(Debug)]
pub enum Incoming {
    Response {
        id: Value,
        outcome: Result<Value, RpcError>,
    },
    /// 服务发给客户端的请求（只有旧版有）。
    Request {
        id: Value,
        method: String,
    },
    Notification {
        method: String,
        params: Value,
    },
}

pub fn parse_incoming(text: &str) -> Result<Incoming, String> {
    let value: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let Value::Object(mut map) = value else {
        return Err("not a JSON object".to_string());
    };
    if map.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err("missing jsonrpc 2.0".to_string());
    }
    let id = map.remove("id").filter(|id| !id.is_null());
    let method = map.remove("method").and_then(|m| m.as_str().map(str::to_owned));
    match (method, id) {
        (Some(method), Some(id)) => Ok(Incoming::Request { id, method }),
        (Some(method), None) => {
            Ok(Incoming::Notification { method, params: map.remove("params").unwrap_or(Value::Null) })
        }
        (None, Some(id)) => {
            if let Some(error) = map.remove("error") {
                let code = error.get("code").and_then(Value::as_i64).unwrap_or(-32603);
                let message = error.get("message").and_then(Value::as_str).unwrap_or("").to_string();
                return Ok(Incoming::Response {
                    id,
                    outcome: Err(RpcError { code, message, data: error.get("data").cloned() }),
                });
            }
            match map.remove("result") {
                Some(result) => Ok(Incoming::Response { id, outcome: Ok(result) }),
                None => Err("response has neither result nor error".to_string()),
            }
        }
        (None, None) => Err("neither a request, a notification nor a response".to_string()),
    }
}

/// 请求的 id 转成我们自己发出去的数字 id（服务应该原样回；回成字符串形式的数字也认）。
pub fn id_number(id: &Value) -> Option<u64> {
    id.as_u64().or_else(|| id.as_str().and_then(|s| s.parse().ok()))
}

pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

pub fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

pub fn client_info() -> Value {
    json!({ "name": "dajieguo", "title": "Dajieguo", "version": env!("CARGO_PKG_VERSION") })
}

/// 新版每个请求都要带的元数据。大结果不提供采样、征询、根目录，所以能力是空的。
pub fn modern_meta() -> Value {
    json!({ META_VERSION: MODERN, META_CLIENT_INFO: client_info(), META_CAPABILITIES: {} })
}

/// 给新版请求的参数加上 `_meta`。
pub fn with_modern_meta(params: Value) -> Value {
    let mut map = match params {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    map.insert("_meta".to_string(), modern_meta());
    Value::Object(map)
}

/// 结果里的 `resultType`：没有就是 `complete`（旧版服务不带）。
pub fn result_type(result: &Value) -> &str {
    result.get("resultType").and_then(Value::as_str).unwrap_or("complete")
}

/// 检查一个结果是不是「完成」了；服务要求补充输入（采样、征询、根目录）时给出明确的失败。
pub fn ensure_complete(result: &Value) -> Result<(), McpError> {
    match result_type(result) {
        "complete" => Ok(()),
        "input_required" => {
            let mut methods: Vec<String> = result
                .get("inputRequests")
                .and_then(Value::as_object)
                .map(|requests| {
                    requests
                        .values()
                        .filter_map(|r| r.get("method").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            methods.sort();
            methods.dedup();
            let methods = if methods.is_empty() { "?".to_string() } else { methods.join(", ") };
            Err(McpError::Unsupported(::djg_l10n::t!(
                "服务要求补充输入（{methods}），大结果没有提供采样、征询和根目录这类能力，这次请求没有完成。"; methods: methods
            )))
        }
        other => Err(McpError::Unsupported(::djg_l10n::t!(
            "服务返回了大结果不支持的结果类型「{other}」（比如异步任务），这次请求没有完成。"; other: other
        ))),
    }
}

// ---------------------------------------------------------------- 握手结果

/// 握手（探测或初始化）得到的服务信息。
#[derive(Clone, Debug, Default)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub instructions: Option<String>,
    pub capabilities: Value,
}

fn implementation(value: Option<&Value>) -> (String, String) {
    let text = |key: &str| value.and_then(|v| v.get(key)).and_then(Value::as_str).unwrap_or("").to_string();
    (text("name"), text("version"))
}

/// `server/discover` 的结果。返回（服务信息，服务支持的版本）。
pub fn parse_discover(result: &Value) -> Result<(ServerInfo, Vec<String>), McpError> {
    let versions: Vec<String> = result
        .get("supportedVersions")
        .and_then(Value::as_array)
        .ok_or_else(|| McpError::Protocol("discover result has no supportedVersions".into()))?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let (name, version) = implementation(result.get("_meta").and_then(|meta| meta.get(META_SERVER_INFO)));
    let info = ServerInfo {
        name,
        version,
        instructions: result.get("instructions").and_then(Value::as_str).map(str::to_owned),
        capabilities: result.get("capabilities").cloned().unwrap_or(Value::Null),
    };
    Ok((info, versions))
}

/// 旧版 `initialize` 的结果。返回（服务信息，服务选定的协议版本）。
pub fn parse_initialize(result: &Value) -> Result<(ServerInfo, String), McpError> {
    let version = result
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or_else(|| McpError::Protocol("initialize result has no protocolVersion".into()))?
        .to_string();
    let (name, version_of_server) = implementation(result.get("serverInfo"));
    let info = ServerInfo {
        name,
        version: version_of_server,
        instructions: result.get("instructions").and_then(Value::as_str).map(str::to_owned),
        capabilities: result.get("capabilities").cloned().unwrap_or(Value::Null),
    };
    Ok((info, version))
}

/// `-32022` 的错误里服务列出的它支持的版本。
pub fn supported_versions(error: &RpcError) -> Vec<String> {
    error
        .data
        .as_ref()
        .and_then(|d| d.get("supported"))
        .and_then(Value::as_array)
        .map(|list| list.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
        .unwrap_or_default()
}

/// 这个错误是不是新版服务特有的（用来判断服务是新版）。
pub fn is_modern_error(error: &RpcError) -> bool {
    matches!(error.code, ERR_HEADER_MISMATCH | ERR_MISSING_CAPABILITY | ERR_UNSUPPORTED_VERSION)
}

// ---------------------------------------------------------------- 工具定义

/// 要镜像进 HTTP 头的参数（`x-mcp-header`）。
#[derive(Clone, Debug, PartialEq)]
pub struct HeaderParam {
    /// 参数在 `arguments` 里的位置。
    pub path: Vec<String>,
    /// 头名里 `Mcp-Param-` 后面的部分。
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct ToolDef {
    pub name: String,
    pub title: Option<String>,
    /// 给模型看的说明（已按字数截短）。
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
    pub annotations: Option<Value>,
    /// 名字、说明、参数、输出和标注的摘要：这些一变，工具就算变了。
    pub digest: String,
    pub header_params: Vec<HeaderParam>,
}

/// 把 JSON 里所有对象的键排好序，同样的内容得到同样的文字。
pub fn canonical(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|k| (k.clone(), canonical(&map[k]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

pub fn digest_of(value: &Value) -> String {
    djg_core::tool::content_digest(canonical(value).to_string().as_bytes())
}

/// 摘要的前几位，给界面和审批卡片用。
pub fn short_digest(digest: &str) -> &str {
    let mut end = digest.len().min(8);
    while !digest.is_char_boundary(end) {
        end -= 1;
    }
    &digest[..end]
}

/// 工具名是不是在规范建议的范围里：1 到 128 个字符，只含字母、数字、`_`、`-`、`.`。
pub fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
}

fn tchar(c: char) -> bool {
    c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c)
}

fn collect_header_params(schema: &Value, path: &mut Vec<String>, out: &mut Vec<HeaderParam>) -> Result<(), String> {
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(());
    };
    for (key, property) in properties {
        path.push(key.clone());
        if let Some(annotation) = property.get("x-mcp-header") {
            let name = annotation.as_str().ok_or("x-mcp-header must be a string")?;
            if name.is_empty() || !name.chars().all(tchar) {
                return Err(format!("x-mcp-header {name:?} is not a valid header name"));
            }
            if !matches!(property.get("type").and_then(Value::as_str), Some("string" | "integer" | "boolean")) {
                return Err(format!("x-mcp-header {name:?} is on a parameter that is not string, integer or boolean"));
            }
            if out.iter().any(|existing| existing.name.eq_ignore_ascii_case(name)) {
                return Err(format!("x-mcp-header {name:?} is used twice"));
            }
            out.push(HeaderParam { path: path.clone(), name: name.to_string() });
        }
        collect_header_params(property, path, out)?;
        path.pop();
    }
    Ok(())
}

fn count_header_annotations(value: &Value) -> usize {
    match value {
        Value::Object(map) => {
            usize::from(map.contains_key("x-mcp-header")) + map.values().map(count_header_annotations).sum::<usize>()
        }
        Value::Array(items) => items.iter().map(count_header_annotations).sum(),
        _ => 0,
    }
}

/// `x-mcp-header`：必须在能顺着 `properties` 一路走到的位置，不然整个工具定义无效。
pub fn header_params(schema: &Value) -> Result<Vec<HeaderParam>, String> {
    let mut found = Vec::new();
    collect_header_params(schema, &mut Vec::new(), &mut found)?;
    if count_header_annotations(schema) != found.len() {
        return Err("x-mcp-header is only allowed on properties reachable through `properties`".to_string());
    }
    Ok(found)
}

fn parse_tool(raw: &Value) -> Result<ToolDef, String> {
    let name = raw.get("name").and_then(Value::as_str).ok_or("tool has no name")?;
    if !valid_tool_name(name) {
        return Err(format!("tool name {name:?} is not 1-128 of letters, digits, _ - ."));
    }
    let schema = raw.get("inputSchema").filter(|s| s.is_object()).ok_or("tool has no inputSchema object")?;
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err("inputSchema is not of type object".to_string());
    }
    if schema.to_string().len() > MAX_SCHEMA_BYTES {
        return Err(format!("inputSchema is larger than {} KiB", MAX_SCHEMA_BYTES >> 10));
    }
    let description = raw.get("description").and_then(Value::as_str).unwrap_or("");
    let output_schema = raw.get("outputSchema").filter(|s| s.is_object()).cloned();
    let annotations = raw.get("annotations").filter(|a| a.is_object()).cloned();
    let digest = digest_of(&json!({
        "name": name,
        "description": description,
        "inputSchema": schema,
        "outputSchema": output_schema,
        "annotations": annotations,
    }));
    Ok(ToolDef {
        name: name.to_string(),
        title: raw.get("title").and_then(Value::as_str).map(str::to_owned).filter(|t| !t.trim().is_empty()),
        description: description.chars().take(MAX_DESCRIPTION_CHARS).collect(),
        input_schema: schema.clone(),
        output_schema,
        annotations,
        digest,
        header_params: header_params(schema)?,
    })
}

/// 一页 `tools/list` 的解析结果。
#[derive(Debug, Default)]
pub struct ToolPage {
    pub tools: Vec<ToolDef>,
    pub next_cursor: Option<String>,
    /// 服务说这份清单能缓存多久。
    pub ttl: Option<Duration>,
    /// 因为定义不合规而被丢掉的工具及原因。
    pub skipped: Vec<String>,
}

/// 解析一页工具清单。不合规的工具丢掉并记下原因，不影响其余的。
/// `mirror_headers` 为真（新版的 HTTP）时，`x-mcp-header` 不合规的工具也要丢；其他传输方式忽略这个注解。
pub fn parse_tool_page(result: &Value, mirror_headers: bool) -> Result<ToolPage, McpError> {
    ensure_complete(result)?;
    let raw = result
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| McpError::Protocol("tools/list result has no tools array".into()))?;
    let mut page = ToolPage {
        next_cursor: result.get("nextCursor").and_then(Value::as_str).filter(|c| !c.is_empty()).map(str::to_owned),
        ttl: result.get("ttlMs").and_then(Value::as_u64).map(Duration::from_millis),
        ..Default::default()
    };
    for item in raw {
        match parse_tool(item) {
            Ok(mut tool) => {
                if !mirror_headers {
                    tool.header_params.clear();
                }
                page.tools.push(tool);
            }
            Err(reason) => {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("?");
                // 只在启用镜像时 x-mcp-header 的问题才算数：别的传输方式忽略这个注解
                if !mirror_headers
                    && reason.starts_with("x-mcp-header")
                    && let Some(tool) = parse_tool_ignoring_headers(item)
                {
                    page.tools.push(tool);
                    continue;
                }
                page.skipped.push(format!("{name}: {reason}"));
            }
        }
    }
    Ok(page)
}

fn parse_tool_ignoring_headers(raw: &Value) -> Option<ToolDef> {
    let mut stripped = raw.clone();
    fn strip(value: &mut Value) {
        match value {
            Value::Object(map) => {
                map.remove("x-mcp-header");
                map.values_mut().for_each(strip);
            }
            Value::Array(items) => items.iter_mut().for_each(strip),
            _ => {}
        }
    }
    strip(&mut stripped);
    let mut tool = parse_tool(&stripped).ok()?;
    // 摘要要按服务给的原样算：注解被忽略，不代表工具没有变
    tool.digest = digest_of(&json!({
        "name": tool.name,
        "description": raw.get("description").and_then(Value::as_str).unwrap_or(""),
        "inputSchema": raw.get("inputSchema"),
        "outputSchema": tool.output_schema,
        "annotations": tool.annotations,
    }));
    Some(tool)
}

// ---------------------------------------------------------------- HTTP 头的编码

/// 头的值能不能原样放：可见的 ASCII、空格和制表符，首尾没有空白，也不像 Base64 的标记。
fn header_safe(value: &str) -> bool {
    !value.is_empty()
        && value == value.trim()
        && value.chars().all(|c| c == '\t' || (' '..='~').contains(&c))
        && !(value.starts_with("=?base64?") && value.ends_with("?="))
}

/// `Mcp-Name` 和 `Mcp-Param-*` 的取值：不能安全放进头里的用 `=?base64?...?=` 包起来。
pub fn encode_header_value(value: &str) -> String {
    use base64::Engine;
    if header_safe(value) {
        value.to_string()
    } else {
        format!("=?base64?{}?=", base64::engine::general_purpose::STANDARD.encode(value.as_bytes()))
    }
}

/// 调用参数里 `x-mcp-header` 指定的那些值，转成（头名，头值）。没有值或是 null 的不带。
pub fn mirrored_headers(params: &[HeaderParam], arguments: &Value) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for param in params {
        let mut value = Some(arguments);
        for key in &param.path {
            value = value.and_then(|v| v.get(key));
        }
        let text = match value {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Bool(b)) => b.to_string(),
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
            _ => continue,
        };
        out.push((format!("Mcp-Param-{}", param.name), encode_header_value(&text)));
    }
    out
}

// ---------------------------------------------------------------- 调用结果

#[derive(Debug, Default)]
pub struct CallResult {
    pub content: Vec<Value>,
    pub structured: Option<Value>,
    pub is_error: bool,
}

pub fn parse_call_result(result: &Value) -> Result<CallResult, McpError> {
    ensure_complete(result)?;
    let content = match result.get("content") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return Err(McpError::Protocol("tools/call content is not an array".into())),
    };
    Ok(CallResult {
        content,
        structured: result.get("structuredContent").filter(|v| !v.is_null()).cloned(),
        is_error: result.get("isError").and_then(Value::as_bool).unwrap_or(false),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> Value {
        json!({ "name": name, "description": "d", "inputSchema": { "type": "object", "properties": { "q": { "type": "string" } } } })
    }

    #[test]
    fn 解析四种消息_数字和字符串的_id_都认() {
        assert!(matches!(
            parse_incoming(r#"{"jsonrpc":"2.0","id":3,"result":{"a":1}}"#).unwrap(),
            Incoming::Response { outcome: Ok(_), .. }
        ));
        let Incoming::Response { id, outcome: Err(e) } =
            parse_incoming(r#"{"jsonrpc":"2.0","id":"7","error":{"code":-32602,"message":"bad","data":{"x":1}}}"#)
                .unwrap()
        else {
            panic!("expected an error response");
        };
        assert_eq!((e.code, e.message.as_str(), id_number(&id)), (-32602, "bad", Some(7)));
        assert!(matches!(
            parse_incoming(r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#).unwrap(),
            Incoming::Notification { .. }
        ));
        assert!(matches!(
            parse_incoming(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#).unwrap(),
            Incoming::Request { .. }
        ));
        for bad in ["not json", "[]", r#"{"id":1,"result":{}}"#, r#"{"jsonrpc":"2.0","id":1}"#, r#"{"jsonrpc":"2.0"}"#]
        {
            assert!(parse_incoming(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn 新版请求带上元数据_已有的参数不丢() {
        let params = with_modern_meta(json!({ "name": "t", "arguments": { "a": 1 } }));
        assert_eq!(params["name"], "t");
        assert_eq!(params["arguments"]["a"], 1);
        assert_eq!(params["_meta"][META_VERSION], MODERN);
        assert_eq!(params["_meta"][META_CAPABILITIES], json!({}), "no sampling, elicitation or roots");
        assert_eq!(params["_meta"][META_CLIENT_INFO]["name"], "dajieguo");
        assert_eq!(with_modern_meta(Value::Null)["_meta"][META_VERSION], MODERN);
    }

    #[test]
    fn 结果类型_没有就算完成_要补充输入就明确失败_不认识的无效() {
        assert!(ensure_complete(&json!({})).is_ok());
        assert!(ensure_complete(&json!({ "resultType": "complete" })).is_ok());
        let err = ensure_complete(&json!({
            "resultType": "input_required",
            "inputRequests": { "a": { "method": "elicitation/create" }, "b": { "method": "sampling/createMessage" } }
        }))
        .unwrap_err();
        let text = err.to_string();
        assert!(matches!(err, McpError::Unsupported(_)));
        assert!(text.contains("elicitation/create") && text.contains("sampling/createMessage"), "{text}");
        let task = ensure_complete(&json!({ "resultType": "task" })).unwrap_err();
        assert!(matches!(task, McpError::Unsupported(_)), "{task}");
        assert!(task.to_string().contains("task"), "{task}");
    }

    #[test]
    fn 探测和初始化的结果都能读出服务信息() {
        let (info, versions) = parse_discover(&json!({
            "resultType": "complete",
            "supportedVersions": ["2026-07-28", "2025-11-25"],
            "capabilities": { "tools": { "listChanged": true } },
            "instructions": "hi",
            "_meta": { META_SERVER_INFO: { "name": "demo", "version": "1.2" } }
        }))
        .unwrap();
        assert_eq!((info.name.as_str(), info.version.as_str()), ("demo", "1.2"));
        assert_eq!(versions, ["2026-07-28", "2025-11-25"]);
        assert_eq!(info.instructions.as_deref(), Some("hi"));
        assert!(parse_discover(&json!({})).is_err());

        let (info, version) = parse_initialize(&json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "old", "version": "0.1" }
        }))
        .unwrap();
        assert_eq!((info.name.as_str(), version.as_str()), ("old", "2025-06-18"));
        assert!(parse_initialize(&json!({ "capabilities": {} })).is_err());
    }

    #[test]
    fn 版本不支持的错误带着服务支持的版本() {
        let e = RpcError {
            code: ERR_UNSUPPORTED_VERSION,
            message: "no".into(),
            data: Some(json!({ "supported": ["2026-07-28", "2025-11-25"], "requested": "1900-01-01" })),
        };
        assert_eq!(supported_versions(&e), ["2026-07-28", "2025-11-25"]);
        assert!(is_modern_error(&e));
        assert!(!is_modern_error(&RpcError { code: ERR_METHOD_NOT_FOUND, message: String::new(), data: None }));
        assert!(supported_versions(&RpcError { code: 1, message: String::new(), data: None }).is_empty());
    }

    #[test]
    fn 摘要只看工具说了什么_不看键的顺序和标题() {
        let a = parse_tool(&json!({ "name": "t", "title": "A", "description": "d",
            "inputSchema": { "type": "object", "properties": { "x": { "type": "string" }, "y": { "type": "integer" } } } }))
        .unwrap();
        let b = parse_tool(&json!({ "name": "t", "title": "B", "description": "d",
            "inputSchema": { "properties": { "y": { "type": "integer" }, "x": { "type": "string" } }, "type": "object" } }))
        .unwrap();
        assert_eq!(a.digest, b.digest, "key order and title are not part of the definition");
        for changed in [
            json!({ "name": "t2", "description": "d", "inputSchema": { "type": "object" } }),
            json!({ "name": "t", "description": "d2", "inputSchema": { "type": "object" } }),
            json!({ "name": "t", "description": "d", "inputSchema": { "type": "object", "required": ["x"] } }),
            json!({ "name": "t", "description": "d", "inputSchema": { "type": "object" }, "annotations": { "readOnlyHint": true } }),
            json!({ "name": "t", "description": "d", "inputSchema": { "type": "object" }, "outputSchema": { "type": "object" } }),
        ] {
            assert_ne!(parse_tool(&changed).unwrap().digest, a.digest, "{changed}");
        }
        // 上面的例子同时还改了参数，看不出是哪个字段起的作用：这里每个字段单独变一下
        let base = json!({ "name": "t", "description": "d", "inputSchema": { "type": "object" },
            "outputSchema": { "type": "object" }, "annotations": { "readOnlyHint": true } });
        let digest = |tool: &Value| parse_tool(tool).unwrap().digest;
        let mut seen = std::collections::HashSet::from([digest(&base)]);
        for (field, value) in [
            ("name", json!("t2")),
            ("description", json!("d2")),
            ("inputSchema", json!({ "type": "object", "required": ["x"] })),
            ("outputSchema", json!({ "type": "object", "required": ["y"] })),
            ("annotations", json!({ "readOnlyHint": false })),
        ] {
            let mut changed = base.clone();
            changed[field] = value;
            assert!(seen.insert(digest(&changed)), "changing only {field} must change the digest");
        }
        assert_eq!(a.digest.len(), 64);
        assert_eq!(short_digest(&a.digest).len(), 8);
    }

    #[test]
    fn 工具页_分页游标和缓存时间_不合规的工具丢掉并记下原因() {
        let page = parse_tool_page(
            &json!({
                "resultType": "complete",
                "tools": [
                    tool("ok"),
                    tool("bad name"),
                    { "name": "no_schema" },
                    { "name": "wrong_type", "inputSchema": { "type": "array" } },
                    { "name": "x".repeat(129), "inputSchema": { "type": "object" } },
                    tool("ok2")
                ],
                "nextCursor": "page2",
                "ttlMs": 5000
            }),
            false,
        )
        .unwrap();
        let names: Vec<_> = page.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["ok", "ok2"]);
        assert_eq!(page.skipped.len(), 4, "{:?}", page.skipped);
        assert_eq!(page.next_cursor.as_deref(), Some("page2"));
        assert_eq!(page.ttl, Some(Duration::from_secs(5)));
        assert!(parse_tool_page(&json!({ "resultType": "complete" }), false).is_err(), "no tools array");
        assert!(parse_tool_page(&json!({ "resultType": "input_required", "tools": [] }), false).is_err());
        let last = parse_tool_page(&json!({ "tools": [], "nextCursor": "" }), false).unwrap();
        assert!(last.next_cursor.is_none(), "an empty cursor means the last page");
    }

    #[test]
    fn 说明太长只取前面一段_参数太大的工具丢掉() {
        let long = "字".repeat(MAX_DESCRIPTION_CHARS + 500);
        let tool =
            parse_tool(&json!({ "name": "t", "description": long, "inputSchema": { "type": "object" } })).unwrap();
        assert_eq!(tool.description.chars().count(), MAX_DESCRIPTION_CHARS);
        let huge =
            json!({ "name": "t", "inputSchema": { "type": "object", "description": "x".repeat(MAX_SCHEMA_BYTES) } });
        assert!(parse_tool(&huge).is_err());
    }

    #[test]
    fn x_mcp_header_必须能顺着_properties_走到_类型要简单_头名要合法() {
        let schema = json!({ "type": "object", "properties": {
            "region": { "type": "string", "x-mcp-header": "Region" },
            "nested": { "type": "object", "properties": { "n": { "type": "integer", "x-mcp-header": "N" } } },
            "plain": { "type": "string" }
        } });
        let params = header_params(&schema).unwrap();
        assert_eq!(params.len(), 2);
        assert!(params.contains(&HeaderParam { path: vec!["nested".into(), "n".into()], name: "N".into() }));
        for (what, bad) in [
            (
                "number type",
                json!({ "type": "object", "properties": { "a": { "type": "number", "x-mcp-header": "A" } } }),
            ),
            (
                "object type",
                json!({ "type": "object", "properties": { "a": { "type": "object", "x-mcp-header": "A" } } }),
            ),
            (
                "empty name",
                json!({ "type": "object", "properties": { "a": { "type": "string", "x-mcp-header": "" } } }),
            ),
            (
                "bad char",
                json!({ "type": "object", "properties": { "a": { "type": "string", "x-mcp-header": "A B" } } }),
            ),
            (
                "not a string",
                json!({ "type": "object", "properties": { "a": { "type": "string", "x-mcp-header": 3 } } }),
            ),
            (
                "duplicate",
                json!({ "type": "object", "properties": {
                "a": { "type": "string", "x-mcp-header": "Same" }, "b": { "type": "string", "x-mcp-header": "same" } } }),
            ),
            (
                "inside items",
                json!({ "type": "object", "properties": {
                "a": { "type": "array", "items": { "type": "string", "x-mcp-header": "A" } } } }),
            ),
            (
                "inside oneOf",
                json!({ "type": "object", "properties": {
                "a": { "oneOf": [{ "type": "string", "x-mcp-header": "A" }] } } }),
            ),
            ("on the root", json!({ "type": "object", "x-mcp-header": "A" })),
        ] {
            assert!(header_params(&bad).is_err(), "{what} must be rejected");
        }
    }

    #[test]
    fn 只有新版的_http_才因为_x_mcp_header_丢工具_别的传输方式忽略它() {
        let bad = json!({ "name": "t", "description": "d", "inputSchema": { "type": "object", "properties": {
            "a": { "type": "number", "x-mcp-header": "A" } } } });
        let good = tool("ok");
        let strict = parse_tool_page(&json!({ "tools": [bad.clone(), good.clone()] }), true).unwrap();
        assert_eq!(strict.tools.len(), 1);
        assert_eq!(strict.skipped.len(), 1, "{:?}", strict.skipped);
        assert!(strict.skipped[0].starts_with("t: "), "{:?}", strict.skipped);
        let lenient = parse_tool_page(&json!({ "tools": [bad, good] }), false).unwrap();
        assert_eq!(lenient.tools.len(), 2, "stdio ignores the annotation");
        assert!(lenient.skipped.is_empty());
        assert!(lenient.tools[0].header_params.is_empty());
    }

    #[test]
    fn 头的编码_不安全的值用_base64_包起来() {
        assert_eq!(encode_header_value("us-west1"), "us-west1");
        assert_eq!(encode_header_value("Hello, 世界"), "=?base64?SGVsbG8sIOS4lueVjA==?=");
        assert_eq!(encode_header_value(" padded "), "=?base64?IHBhZGRlZCA=?=");
        assert_eq!(encode_header_value("line1\nline2"), "=?base64?bGluZTEKbGluZTI=?=");
        assert_eq!(encode_header_value("=?base64?literal?="), "=?base64?PT9iYXNlNjQ/bGl0ZXJhbD89?=");
        assert_eq!(encode_header_value(""), "=?base64??=", "an empty value is carried encoded");
    }

    #[test]
    fn 镜像的头_只带有值的_null_和缺的不带_数字只认整数() {
        let params = vec![
            HeaderParam { path: vec!["region".into()], name: "Region".into() },
            HeaderParam { path: vec!["n".into()], name: "N".into() },
            HeaderParam { path: vec!["flag".into()], name: "Flag".into() },
            HeaderParam { path: vec!["nested".into(), "deep".into()], name: "Deep".into() },
            HeaderParam { path: vec!["missing".into()], name: "Missing".into() },
            HeaderParam { path: vec!["nothing".into()], name: "Nothing".into() },
            HeaderParam { path: vec!["float".into()], name: "Float".into() },
        ];
        let args = json!({ "region": "us west", "n": 42, "flag": true, "nested": { "deep": "x" }, "nothing": null, "float": 1.5 });
        let headers = mirrored_headers(&params, &args);
        assert_eq!(
            headers,
            [
                ("Mcp-Param-Region".to_string(), "us west".to_string()),
                ("Mcp-Param-N".to_string(), "42".to_string()),
                ("Mcp-Param-Flag".to_string(), "true".to_string()),
                ("Mcp-Param-Deep".to_string(), "x".to_string()),
            ]
        );
    }

    #[test]
    fn 调用结果_内容_结构化内容_出错标记() {
        let ok =
            parse_call_result(&json!({ "content": [{ "type": "text", "text": "hi" }], "isError": false })).unwrap();
        assert_eq!(ok.content.len(), 1);
        assert!(!ok.is_error && ok.structured.is_none());
        let failed = parse_call_result(
            &json!({ "resultType": "complete", "content": [], "isError": true, "structuredContent": { "a": 1 } }),
        )
        .unwrap();
        assert!(failed.is_error);
        assert_eq!(failed.structured, Some(json!({ "a": 1 })));
        assert!(parse_call_result(&json!({ "content": "text" })).is_err());
        assert!(parse_call_result(&json!({ "resultType": "input_required" })).is_err());
        assert!(parse_call_result(&json!({})).unwrap().content.is_empty());
    }

    #[test]
    fn 错误的文字_认证失败和普通_http_错误分开说() {
        let auth = McpError::Http { status: 401, body: String::new() }.to_string();
        assert!(auth.contains("401"), "{auth}");
        assert_ne!(auth, McpError::Http { status: 403, body: String::new() }.to_string());
        let other = McpError::Http { status: 500, body: "boom".into() }.to_string();
        assert!(other.contains("500") && other.contains("boom"), "{other}");
        let long = McpError::Http { status: 502, body: "x".repeat(2000) }.to_string();
        assert!(long.len() < 500, "the body is cut: {}", long.len());
        assert!(McpError::Timeout(Duration::from_secs(9)).to_string().contains('9'));
    }
}
