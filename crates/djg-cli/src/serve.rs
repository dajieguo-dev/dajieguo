//! `djg serve --stdio`：按行传输的 JSON-RPC 2.0 服务（T12）。
//!
//! - 标准输出只写协议帧（每行一条 JSON）；诊断日志写标准错误。
//! - 默认不开任何网络端口。
//! - 限制单行长度上限，拒绝畸形 JSON、重复初始化、不兼容版本和未知方法，错误不泄漏请求正文。

use djg_core::{ControlResult, EventKind, Harness, HarnessEvent, Part, RunAction, RunTarget};
use djg_protocol::{ClientNotification, ClientRequest, ClientResponse, ClientRunTarget, SessionSummary, WireRevision};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Args;
use djg_protocol::{CLIENT_VERSION, ClientErrorCode};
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
    shutdown: bool,
}

impl Default for ServerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerState {
    pub fn new() -> Self {
        Self { initialized: false, shutdown: false }
    }

    #[cfg(test)]
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// 处理一行输入，返回要写回标准输出的单行 JSON 响应（通知无响应时返回 `None`）。
    #[cfg(test)]
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        self.handle_line_with(line, None)
    }

    /// 处理一行输入，可选注入 [`ServeBackend`] 以执行会话与运行生命周期操作。
    pub fn handle_line_with(&mut self, line: &str, backend: Option<&mut dyn ServeBackend>) -> Option<String> {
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
        if !id.is_null() && !id.is_string() && !id.is_number() {
            return Some(rpc_error(Value::Null, -32600, ClientErrorCode::InvalidRequest, "invalid id"));
        }
        if self.shutdown || is_notification {
            // 初始化、启动和停止都需要应答，避免未确认的副作用。
            return None;
        }
        if method == "shutdown" {
            self.shutdown = true;
            return Some(rpc_ok(id, json!({"type":"ok","ok":true})));
        }
        if method == "ping" {
            return Some(rpc_ok(id, json!(ClientResponse::Pong { pong: true })));
        }
        if method == "initialize" {
            return Some(self.handle_initialize(id, obj.get("params"), backend.is_some()));
        }
        if !self.initialized {
            return Some(rpc_error(id, -32002, ClientErrorCode::InvalidRequest, "server not initialized"));
        }
        let Some(b) = backend else {
            return Some(rpc_error(id, -32601, ClientErrorCode::NotSupported, "method not found"));
        };
        let mut request = json!({"method":method});
        if let Some(params) = obj.get("params")
            && !(method == "session/list" && params == &json!({}))
        {
            request["params"] = params.clone();
        }
        let parsed = serde_json::from_value::<ClientRequest>(request);
        let session_result = |s: SessionSummary| ClientResponse::Session {
            session_id: s.session_id,
            title: Some(s.title),
            last_seq: Some(s.last_seq),
        };
        let result = match parsed {
            Ok(ClientRequest::SessionCreate { workspace }) => b.session_create(&workspace).map(session_result),
            Ok(ClientRequest::SessionList) => b.session_list().map(|sessions| ClientResponse::Sessions { sessions }),
            Ok(ClientRequest::SessionResume { session_id }) => b.session_resume(&session_id).map(session_result),
            Ok(ClientRequest::RunStart { session_id, text }) => b.run_start(&session_id, &text).map(|target| {
                ClientResponse::RunAccepted { session_id, run_id: Some(target.run_id.clone()), target: Some(target) }
            }),
            Ok(ClientRequest::RunCancel { target }) => b.run_cancel(&target).map(|result| ClientResponse::Control {
                result: json!(result).as_str().expect("control result is a string").into(),
            }),
            Err(_) if METHODS.contains(&method) => {
                return Some(rpc_error(id, -32602, ClientErrorCode::InvalidRequest, "invalid params"));
            }
            _ => return Some(rpc_error(id, -32601, ClientErrorCode::NotSupported, "method not found")),
        };
        Some(match result {
            Ok(result) => rpc_ok(id, json!(result)),
            Err((code, message)) => rpc_error(id, -32010, code, &message),
        })
    }

    fn handle_initialize(&mut self, id: Value, params: Option<&Value>, has_backend: bool) -> String {
        if self.initialized {
            return rpc_error(id, -32600, ClientErrorCode::InvalidRequest, "already initialized");
        }
        let mut params = params.cloned().unwrap_or_else(|| json!({}));
        if let Some(obj) = params.as_object_mut() {
            obj.entry("protocol_version").or_insert(json!(CLIENT_VERSION));
        }
        let Ok(ClientRequest::Initialize { protocol_version, .. }) =
            serde_json::from_value(json!({"method":"initialize","params":params}))
        else {
            return rpc_error(id, -32602, ClientErrorCode::InvalidRequest, "invalid initialize params");
        };
        if !CLIENT_VERSION.supports(protocol_version) {
            return rpc_error(id, -32001, ClientErrorCode::UnsupportedVersion, "unsupported protocol version");
        }
        self.initialized = true;
        initialized_response(id, has_backend)
    }
}

fn initialized_response(id: Value, has_backend: bool) -> String {
    let mut capabilities = vec!["initialize".into(), "ping".into(), "shutdown".into()];
    if has_backend {
        capabilities.extend(METHODS.iter().map(|s| s.to_string()));
    }
    rpc_ok(id, json!(ClientResponse::Initialized { protocol_version: CLIENT_VERSION, capabilities }))
}

const METHODS: &[&str] = &["session/create", "session/list", "session/resume", "run/start", "run/cancel"];

/// 可替换的 stdio 会话与运行生命周期后端（T13）。
pub trait ServeBackend {
    fn session_create(
        &mut self,
        workspace: &str,
    ) -> std::result::Result<djg_protocol::SessionSummary, (ClientErrorCode, String)>;
    fn session_list(&mut self) -> std::result::Result<Vec<djg_protocol::SessionSummary>, (ClientErrorCode, String)>;
    fn session_resume(
        &mut self,
        session_id: &str,
    ) -> std::result::Result<djg_protocol::SessionSummary, (ClientErrorCode, String)>;
    fn run_start(
        &mut self,
        session_id: &str,
        text: &str,
    ) -> std::result::Result<ClientRunTarget, (ClientErrorCode, String)>;
    fn run_cancel(
        &mut self,
        target: &djg_protocol::ClientRunTarget,
    ) -> std::result::Result<djg_core::ControlResult, (ClientErrorCode, String)>;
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

type BackendResult<T> = std::result::Result<T, (ClientErrorCode, String)>;

struct LocalBackend {
    root: PathBuf,
    harness: Harness,
}

impl LocalBackend {
    fn summary(session: &djg_core::Session) -> SessionSummary {
        SessionSummary {
            session_id: session.id.clone(),
            title: session.meta().title,
            last_seq: WireRevision(session.with_events(|events| events.last().map_or(0, |e| e.seq))),
        }
    }

    fn session(&self, id: &str) -> BackendResult<std::sync::Arc<djg_core::Session>> {
        self.harness.session(id).map_err(|_| (ClientErrorCode::NotFound, "session not found".into()))
    }
}

impl ServeBackend for LocalBackend {
    fn session_create(&mut self, workspace: &str) -> BackendResult<SessionSummary> {
        let denied = || (ClientErrorCode::Unauthorized, "workspace unavailable".into());
        let path = self.root.join(Path::new(workspace)).canonicalize().map_err(|_| denied())?;
        if workspace.trim().is_empty() || !path.is_dir() || !path.starts_with(&self.root) {
            return Err(denied());
        }
        let session =
            self.harness.new_session(path).map_err(|_| (ClientErrorCode::Internal, "cannot create session".into()))?;
        Ok(Self::summary(&session))
    }

    fn session_list(&mut self) -> BackendResult<Vec<SessionSummary>> {
        self.harness.list_sessions().into_iter().map(|meta| self.session_resume(&meta.id)).collect()
    }

    fn session_resume(&mut self, id: &str) -> BackendResult<SessionSummary> {
        let session = self.session(id)?;
        Ok(Self::summary(&session))
    }

    fn run_start(&mut self, id: &str, text: &str) -> BackendResult<ClientRunTarget> {
        let session = self.session(id)?;
        if text.trim().is_empty() {
            return Err((ClientErrorCode::InvalidRequest, "empty text".into()));
        }
        if let Some(model) = self.harness.resolve_model(&session.meta())
            && self.harness.needs_model_recipient_confirmation(id, &model)
        {
            return Err((ClientErrorCode::Unauthorized, "model recipient changed".into()));
        }
        let t = self
            .harness
            .agent(&session)
            .try_start_user(vec![Part::Text { text: text.into() }])
            .map_err(|_| (ClientErrorCode::ReadOnly, "session unavailable".into()))?
            .ok_or((ClientErrorCode::InvalidRequest, "session busy".into()))?;
        Ok(ClientRunTarget {
            root_session_id: t.root_session_id,
            run_id: t.run_id.to_string(),
            expected_revision: WireRevision(t.expected_revision),
        })
    }

    fn run_cancel(&mut self, target: &ClientRunTarget) -> BackendResult<ControlResult> {
        self.session(&target.root_session_id)?;
        let t = RunTarget {
            root_session_id: target.root_session_id.clone(),
            run_id: target.run_id.parse().map_err(|_| (ClientErrorCode::InvalidRequest, "invalid run id".into()))?,
            expected_revision: target.expected_revision.0,
        };
        Ok(self.harness.control(&t, RunAction::Stop).0)
    }
}

// 先限制读取量，再丢弃超长帧的剩余部分。无换行输入也不会撑大缓冲。
fn read_frame(reader: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let n = reader.take(MAX_LINE_BYTES as u64 + 2).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    } else if n > MAX_LINE_BYTES {
        reader.skip_until(b'\n')?;
    }
    Ok(Some(buf))
}

fn finish_event(h: &Harness, ev: HarnessEvent) -> Option<Value> {
    let HarnessEvent::Session { session_id, event } = ev else { return None };
    let EventKind::TurnFinished { status, .. } = &event.kind else { return None };
    let (finish_reason, text) = h.session(&session_id).ok()?.with_events(|events| {
        events
            .iter()
            .rev()
            .filter(|e| e.run_id == event.run_id && e.seq < event.seq)
            .find_map(|e| match &e.kind {
                EventKind::AssistantMessage { text, finish, .. } => Some((Some(*finish), Some(text.clone()))),
                _ => None,
            })
            .unwrap_or_default()
    });
    let payload = ClientNotification::RunFinished {
        session_id,
        run_id: event.run_id.map(|r| r.to_string()),
        status: json!(status).as_str()?.into(),
        finish_reason,
        text,
    };
    Some(json!({"jsonrpc":"2.0","method":"run/finished","params":payload}))
}

/// 单一写端保证先回启动应答，再推送终态。阻塞读放到独立线程，关闭时无需等待下一行。
pub fn run_stdio(_args: ServeArgs) -> Result<()> {
    let root = std::env::current_dir()?.canonicalize()?;
    let (tx, mut lines) = tokio::sync::mpsc::channel(8);
    std::thread::spawn(move || {
        let mut reader = std::io::stdin().lock();
        loop {
            match read_frame(&mut reader) {
                Ok(Some(buf)) => {
                    if tx.blocking_send(Ok(buf)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    break;
                }
            }
        }
    });
    let rt = tokio::runtime::Runtime::new()?;
    let mut writer = std::io::stdout().lock();
    let mut state = ServerState::new();
    let mut backend: Option<LocalBackend> = None;
    let mut events: Option<djg_core::BusReceiver> = None;
    let outcome: Result<()> = rt.block_on(async {
        while !state.shutdown {
            let frame = tokio::select! {
                biased;
                Ok(ev)=async {events.as_ref().expect("subscribed").recv().await}, if events.is_some()=> {
                    if let Some(notification)=finish_event(&backend.as_ref().expect("initialized").harness,ev) {
                        writeln!(writer,"{notification}")?;
                        writer.flush()?;
                    }
                    continue;
                },
                next=lines.recv()=>match next {Some(result)=>result?,None=>break},
            };
            let response = if frame.len() > MAX_LINE_BYTES {
                Some(rpc_error(
                    Value::Null,
                    -32600,
                    ClientErrorCode::InvalidRequest,
                    "message exceeds maximum line size",
                ))
            } else if let Ok(line) = std::str::from_utf8(&frame) {
                let mut response = state.handle_line_with(line, backend.as_mut().map(|b| b as &mut dyn ServeBackend));
                if state.initialized && backend.is_none() {
                    let id = serde_json::from_str::<Value>(line)?["id"].clone();
                    match djg_plugins::boot::headless(djg_plugins::AppPaths::discover(), rt.handle().clone()) {
                        Ok(harness) => {
                            events = Some(harness.bus().subscribe_low_freq());
                            backend = Some(LocalBackend { root: root.clone(), harness });
                            response = Some(initialized_response(id, true));
                        }
                        Err(_) => {
                            state.initialized = false;
                            response = Some(rpc_error(id, -32010, ClientErrorCode::Internal, "cannot initialize host"));
                        }
                    }
                }
                response
            } else {
                Some(rpc_error(Value::Null, -32700, ClientErrorCode::InvalidRequest, "invalid utf-8"))
            };
            if let Some(resp) = response {
                writeln!(writer, "{resp}")?;
                writer.flush()?;
            }
        }
        Ok(())
    });
    if let Some(host) = backend {
        host.harness.shutdown();
        rt.block_on(async {
            for meta in host.harness.list_sessions() {
                if let Ok(session) = host.harness.session(&meta.id) {
                    host.harness.agent(&session).wait_idle().await;
                }
            }
        });
    }
    outcome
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

    #[derive(Default)]
    struct MockBackend {
        sessions: Vec<(String, String, u64)>,
        active: Option<(String, String, u64)>,
    }

    impl ServeBackend for MockBackend {
        fn session_create(
            &mut self,
            workspace: &str,
        ) -> std::result::Result<djg_protocol::SessionSummary, (ClientErrorCode, String)> {
            let id = format!("s-{}", self.sessions.len() + 1);
            self.sessions.push((id.clone(), workspace.to_owned(), 0));
            Ok(djg_protocol::SessionSummary {
                session_id: id,
                title: workspace.to_owned(),
                last_seq: djg_protocol::WireRevision(0),
            })
        }

        fn session_list(
            &mut self,
        ) -> std::result::Result<Vec<djg_protocol::SessionSummary>, (ClientErrorCode, String)> {
            Ok(self
                .sessions
                .iter()
                .map(|(id, title, seq)| djg_protocol::SessionSummary {
                    session_id: id.clone(),
                    title: title.clone(),
                    last_seq: djg_protocol::WireRevision(*seq),
                })
                .collect())
        }

        fn session_resume(
            &mut self,
            session_id: &str,
        ) -> std::result::Result<djg_protocol::SessionSummary, (ClientErrorCode, String)> {
            self.sessions
                .iter()
                .find(|(id, _, _)| id == session_id)
                .map(|(id, title, seq)| djg_protocol::SessionSummary {
                    session_id: id.clone(),
                    title: title.clone(),
                    last_seq: djg_protocol::WireRevision(*seq),
                })
                .ok_or((ClientErrorCode::NotFound, "session not found".into()))
        }

        fn run_start(
            &mut self,
            session_id: &str,
            _text: &str,
        ) -> std::result::Result<ClientRunTarget, (ClientErrorCode, String)> {
            if !self.sessions.iter().any(|(id, _, _)| id == session_id) {
                return Err((ClientErrorCode::NotFound, "session not found".into()));
            }
            let rid = "run-1".to_owned();
            self.active = Some((session_id.to_owned(), rid.clone(), 42));
            Ok(ClientRunTarget { root_session_id: session_id.into(), run_id: rid, expected_revision: WireRevision(42) })
        }

        fn run_cancel(
            &mut self,
            target: &djg_protocol::ClientRunTarget,
        ) -> std::result::Result<djg_core::ControlResult, (ClientErrorCode, String)> {
            let Some((sid, rid, _rev)) = &self.active else {
                return Ok(djg_core::ControlResult::AlreadyDone);
            };
            if sid != &target.root_session_id || rid != &target.run_id {
                return Ok(djg_core::ControlResult::AlreadyDone);
            }
            // 与内核一致：停止只绑定运行身份，不因版本过期拒绝。
            self.active = None;
            Ok(djg_core::ControlResult::Accepted)
        }
    }

    #[test]
    fn stop_accepts_old_revision_for_same_run_only() {
        let mut s = ServerState::new();
        let mut b = MockBackend::default();
        let _ = s.handle_line_with(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#, Some(&mut b));

        let create: Value = serde_json::from_str(
            &s.handle_line_with(
                r#"{"jsonrpc":"2.0","id":2,"method":"session/create","params":{"workspace":"/tmp/ws"}}"#,
                Some(&mut b),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(create["result"]["session_id"], "s-1");

        let list: Value = serde_json::from_str(
            &s.handle_line_with(r#"{"jsonrpc":"2.0","id":3,"method":"session/list"}"#, Some(&mut b)).unwrap(),
        )
        .unwrap();
        assert_eq!(list["result"]["sessions"].as_array().unwrap().len(), 1);

        let resume: Value = serde_json::from_str(
            &s.handle_line_with(
                r#"{"jsonrpc":"2.0","id":4,"method":"session/resume","params":{"session_id":"s-1"}}"#,
                Some(&mut b),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(resume["result"]["session_id"], "s-1");

        let start: Value = serde_json::from_str(
            &s.handle_line_with(
                r#"{"jsonrpc":"2.0","id":5,"method":"run/start","params":{"session_id":"s-1","text":"hi"}}"#,
                Some(&mut b),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(start["result"]["run_id"], "run-1");

        let stale: Value = serde_json::from_str(
            &s.handle_line_with(
                r#"{"jsonrpc":"2.0","id":6,"method":"run/cancel","params":{"target":{"root_session_id":"s-1","run_id":"run-1","expected_revision":"1"}}}"#,
                Some(&mut b),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(stale["result"]["result"], "accepted");

        let ok: Value = serde_json::from_str(
            &s.handle_line_with(
                r#"{"jsonrpc":"2.0","id":7,"method":"run/cancel","params":{"target":{"root_session_id":"s-1","run_id":"run-1","expected_revision":"42"}}}"#,
                Some(&mut b),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(ok["result"]["result"], "already_done");

        let dup: Value = serde_json::from_str(
            &s.handle_line_with(
                r#"{"jsonrpc":"2.0","id":8,"method":"run/cancel","params":{"target":{"root_session_id":"s-1","run_id":"run-1","expected_revision":"42"}}}"#,
                Some(&mut b),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(dup["result"]["result"], "already_done");
    }
}
