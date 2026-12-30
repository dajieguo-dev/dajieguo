//! `djg serve --stdio`：按行传输的 JSON-RPC 2.0 服务（T12）。
//!
//! - 标准输出只写协议帧（每行一条 JSON）；诊断日志写标准错误。
//! - 默认不开任何网络端口。
//! - 限制单行长度上限，拒绝畸形 JSON、重复初始化、不兼容版本和未知方法，错误不泄漏请求正文。

use std::io::{BufRead, Write};

use anyhow::Result;
use clap::Args;
use djg_protocol::{CLIENT_VERSION, ClientErrorCode, ProtocolVersion};
use serde_json::{Value, json};

/// 单行消息最大字节数（1 MiB）。
pub const MAX_LINE_BYTES: usize = 1024 * 1024;

#[derive(Args)]
pub struct ServeArgs {
    #[arg(long, default_value_t = true, help = ::djg_l10n::t!("通过标准输入/输出传输 JSON-RPC 2.0 帧"))]
    pub stdio: bool,
}

/// 单进程内的 stdio 服务状态机（纯逻辑，便于无子进程单元测试）。
pub struct ServerState {
    initialized: bool,
}

impl Default for ServerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerState {
    pub fn new() -> Self {
        Self { initialized: false }
    }

    #[cfg(test)]
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// 处理一行输入，返回要写回标准输出的单行 JSON 响应（通知无响应时返回 `None`）。
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        if line.len() > MAX_LINE_BYTES {
            return Some(rpc_error(
                Value::Null,
                -32600,
                ClientErrorCode::InvalidRequest,
                "message exceeds maximum line size",
            ));
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                return Some(rpc_error(Value::Null, -32700, ClientErrorCode::InvalidRequest, "malformed json"));
            }
        };
        let Some(obj) = value.as_object() else {
            return Some(rpc_error(
                Value::Null,
                -32600,
                ClientErrorCode::InvalidRequest,
                "request must be a json object",
            ));
        };
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let is_notification = !obj.contains_key("id");
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return (!is_notification)
                .then(|| rpc_error(id, -32600, ClientErrorCode::InvalidRequest, "jsonrpc must be \"2.0\""));
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return (!is_notification)
                .then(|| rpc_error(id, -32600, ClientErrorCode::InvalidRequest, "missing method"));
        };
        let params = obj.get("params").unwrap_or(&Value::Null);

        let resp = match method {
            "initialize" => self.handle_initialize(id, params),
            "shutdown" => rpc_ok(id, json!({ "ok": true })),
            "ping" => rpc_ok(id, json!({ "pong": true })),
            _ if !self.initialized => rpc_error(id, -32002, ClientErrorCode::InvalidRequest, "server not initialized"),
            _ => rpc_error(id, -32601, ClientErrorCode::NotSupported, "method not found"),
        };
        (!is_notification).then_some(resp)
    }

    fn handle_initialize(&mut self, id: Value, params: &Value) -> String {
        if self.initialized {
            return rpc_error(id, -32600, ClientErrorCode::InvalidRequest, "already initialized");
        }
        let required = params
            .get("protocol_version")
            .and_then(|v| serde_json::from_value::<ProtocolVersion>(v.clone()).ok())
            .unwrap_or(CLIENT_VERSION);
        if !CLIENT_VERSION.supports(required) {
            return rpc_error(id, -32001, ClientErrorCode::UnsupportedVersion, "unsupported protocol version");
        }
        self.initialized = true;
        rpc_ok(
            id,
            json!({
                "protocol_version": CLIENT_VERSION,
                "capabilities": ["initialize", "ping", "shutdown"],
            }),
        )
    }
}

fn rpc_ok(id: Value, result: Value) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
    .unwrap_or_default()
}

fn rpc_error(id: Value, rpc_code: i32, code: ClientErrorCode, message: &str) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": rpc_code,
            "message": message,
            "data": { "client_code": code },
        },
    }))
    .unwrap_or_default()
}

/// 运行 stdio 循环直到 EOF。
pub fn run_stdio(_args: ServeArgs) -> Result<()> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    let mut state = ServerState::new();
    let mut buf = Vec::with_capacity(1024);

    loop {
        buf.clear();
        let n = reader.read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if buf.len() > MAX_LINE_BYTES {
            let err =
                rpc_error(Value::Null, -32600, ClientErrorCode::InvalidRequest, "message exceeds maximum line size");
            writeln!(writer, "{err}")?;
            writer.flush()?;
            continue;
        }
        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s,
            Err(_) => {
                let err = rpc_error(Value::Null, -32700, ClientErrorCode::InvalidRequest, "invalid utf-8");
                writeln!(writer, "{err}")?;
                writer.flush()?;
                continue;
            }
        };
        if let Some(resp) = state.handle_line(line) {
            writeln!(writer, "{resp}")?;
            writer.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_handshake_and_duplicate_rejection() {
        let mut s = ServerState::new();
        // 未初始化时拒绝业务方法
        let r = serde_json::from_str::<Value>(
            &s.handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"session/list"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(r["error"]["code"], -32002);

        // 版本不兼容被拒绝
        let r = serde_json::from_str::<Value>(&s.handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocol_version":{"major":99,"minor":0}}}"#).unwrap()).unwrap();
        assert_eq!(r["error"]["code"], -32001);
        assert!(!s.is_initialized());

        // 合法初始化
        let r = serde_json::from_str::<Value>(
            &s.handle_line(
                r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocol_version":{"major":1,"minor":0}}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(r["id"], 3);
        assert!(r["result"]["capabilities"].is_array());
        assert!(s.is_initialized());

        // 重复初始化被拒绝
        let r =
            serde_json::from_str::<Value>(&s.handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"initialize"}"#).unwrap())
                .unwrap();
        assert_eq!(r["error"]["code"], -32600);
    }

    #[test]
    fn malformed_json_oversized_and_unknown_method_do_not_leak_payload() {
        let mut s = ServerState::new();
        let secret = "SUPER_SECRET_BODY";
        let resp = s.handle_line(&format!("{{invalid {secret}")).unwrap();
        assert!(!resp.contains(secret));
        let v: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(v["error"]["code"], -32700);

        let huge = "x".repeat(MAX_LINE_BYTES + 16);
        let v: Value = serde_json::from_str(&s.handle_line(&huge).unwrap()).unwrap();
        assert_eq!(v["error"]["code"], -32600);

        let _ = s.handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#);
        let v: Value =
            serde_json::from_str(&s.handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"no_such_method"}"#).unwrap())
                .unwrap();
        assert_eq!(v["error"]["code"], -32601);
    }
}
