//! `djg serve --stdio`：按行传输的 JSON-RPC 2.0 服务（T12）。
//!
//! - 标准输出只写协议帧（每行一条 JSON）；诊断日志写标准错误。
//! - 默认不开任何网络端口。
//! - 限制单行长度上限，拒绝畸形 JSON、重复初始化、不兼容版本和未知方法，错误不泄漏请求正文。
//! - 扩展能力：`run/status`/`run/result` 权威结果查询、`idempotency_key` 幂等启动、`session/list` 分页、
//!   `event/subscribe`/`event/unsubscribe` 流式事件订阅与终态用量/费用字段。

mod local;
mod stdio_io;

pub use stdio_io::run_stdio;

use djg_protocol::{
    ClientApprovalDecision, ClientErrorCode, ClientRequest, ClientResponse, ClientRunTarget, SessionSummary,
    StdioQueueLimits, WireRevision,
};
use serde_json::{Value, json};

pub const MAX_LINE_BYTES: usize = 1024 * 1024;

/// `event/subscribe` 应答摘要及需要跟在响应后发送的回放帧。
pub struct SubscribeAck {
    pub session_id: String,
    pub watermark_seq: WireRevision,
    pub subscription_id: String,
    pub window: Option<djg_protocol::client::ReplayWindow>,
    pub replay: Vec<String>,
}

#[derive(clap::Args)]
pub struct ServeArgs {
    #[arg(long, default_value_t = true, help = ::djg_l10n::t!("通过标准输入/输出传输 JSON-RPC 2.0 帧"))]
    pub stdio: bool,
    // 服务端保留的运行终态记录条数上限（超出后最旧终态淘汰为 result_expired）。
    #[arg(long, default_value_t = 4096)]
    pub result_capacity: usize,
    // 事件发送车道排队字节上限（默认 4 MiB），不影响控制响应车道。
    #[arg(long, default_value_t = djg_protocol::client::DEFAULT_EVENT_QUEUE_MAX_BYTES)]
    pub event_queue_max_bytes: usize,
    // 事件发送车道排队条数上限（默认 1024）。
    #[arg(long, default_value_t = djg_protocol::client::DEFAULT_EVENT_QUEUE_MAX_ITEMS)]
    pub event_queue_max_items: usize,
}

/// 单进程内的 stdio 服务状态机（纯逻辑，便于无子进程单元测试）。
pub struct ServerState {
    initialized: bool,
    shutdown: bool,
    queue_limits: StdioQueueLimits,
}

impl Default for ServerState {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerState {
    pub fn new() -> Self {
        Self { initialized: false, shutdown: false, queue_limits: StdioQueueLimits::default() }
    }

    pub fn set_queue_limits(&mut self, limits: StdioQueueLimits) {
        self.queue_limits = limits;
    }

    #[cfg(test)]
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// 处理一行输入，返回要写回标准输出的单行 JSON 响应（通知无响应时返回 `None`）。
    #[cfg(test)]
    pub fn handle_line(&mut self, line: &str) -> Option<String> {
        self.handle_line_full(line, None).0
    }

    /// 处理一行输入，可选注入 [`ServeBackend`] 以执行会话与运行生命周期操作。
    #[cfg(test)]
    pub fn handle_line_with(&mut self, line: &str, backend: Option<&mut dyn ServeBackend>) -> Option<String> {
        self.handle_line_full(line, backend).0
    }

    /// 同 [`handle_line_full`]，额外返回在响应之后按顺序推送的通知帧（如订阅历史回放）。
    pub fn handle_line_full(
        &mut self,
        line: &str,
        backend: Option<&mut dyn ServeBackend>,
    ) -> (Option<String>, Vec<String>) {
        if line.len() > MAX_LINE_BYTES {
            return (
                Some(rpc_error(
                    Value::Null,
                    -32600,
                    ClientErrorCode::InvalidRequest,
                    "message exceeds maximum line size",
                )),
                Vec::new(),
            );
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return (None, Vec::new());
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                return (
                    Some(rpc_error(Value::Null, -32700, ClientErrorCode::InvalidRequest, "malformed json")),
                    Vec::new(),
                );
            }
        };
        let Some(obj) = value.as_object() else {
            return (
                Some(rpc_error(Value::Null, -32600, ClientErrorCode::InvalidRequest, "request must be a json object")),
                Vec::new(),
            );
        };
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let is_notification = !obj.contains_key("id");
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return (
                (!is_notification)
                    .then(|| rpc_error(id, -32600, ClientErrorCode::InvalidRequest, "jsonrpc must be \"2.0\"")),
                Vec::new(),
            );
        }
        let Some(method) = obj.get("method").and_then(Value::as_str) else {
            return (
                (!is_notification).then(|| rpc_error(id, -32600, ClientErrorCode::InvalidRequest, "missing method")),
                Vec::new(),
            );
        };
        if !id.is_null() && !id.is_string() && !id.is_number() {
            return (Some(rpc_error(Value::Null, -32600, ClientErrorCode::InvalidRequest, "invalid id")), Vec::new());
        }
        if self.shutdown || is_notification {
            // 初始化、启动和停止都需要应答，避免未确认的副作用。
            return (None, Vec::new());
        }
        if method == "shutdown" {
            self.shutdown = true;
            return (Some(rpc_ok(id, json!({"type":"ok","ok":true}))), Vec::new());
        }
        if method == "ping" {
            return (Some(rpc_ok(id, json!(ClientResponse::Pong { pong: true }))), Vec::new());
        }
        if method == "initialize" {
            return (Some(self.handle_initialize(id, obj.get("params"), backend.is_some())), Vec::new());
        }
        if !self.initialized {
            return (
                Some(rpc_error(id, -32002, ClientErrorCode::InvalidRequest, "server not initialized")),
                Vec::new(),
            );
        }
        let Some(b) = backend else {
            return (Some(rpc_error(id, -32601, ClientErrorCode::NotSupported, "method not found")), Vec::new());
        };

        let mut extra = Vec::new();
        let outcome: std::result::Result<Value, (i32, ClientErrorCode, String)> = if method == "session/list" {
            match parse_session_list_params(obj.get("params")) {
                Ok((limit, cursor)) => b
                    .session_list(limit, cursor.as_deref())
                    .map(|(sessions, next_cursor)| json!(ClientResponse::Sessions { sessions, next_cursor }))
                    .map_err(ServeError::into_tuple),
                Err(_) => Err((-32602, ClientErrorCode::InvalidRequest, "invalid params".into())),
            }
        } else {
            let mut request = json!({"method": method});
            if let Some(params) = obj.get("params") {
                request["params"] = params.clone();
            }
            match serde_json::from_value::<ClientRequest>(request) {
                Ok(parsed) => dispatch_client_request(b, parsed, &mut extra).map_err(ServeError::into_tuple),
                Err(_) if METHODS.contains(&method) => {
                    Err((-32602, ClientErrorCode::InvalidRequest, "invalid params".into()))
                }
                Err(_) => Err((-32601, ClientErrorCode::NotSupported, "method not found".into())),
            }
        };
        let response = match outcome {
            Ok(result) => rpc_ok(id, result),
            Err((rpc_code, code, message)) => rpc_error(id, rpc_code, code, &message),
        };
        (Some(response), extra)
    }

    fn handle_initialize(&mut self, id: Value, params: Option<&Value>, has_backend: bool) -> String {
        if self.initialized {
            return rpc_error(id, -32600, ClientErrorCode::InvalidRequest, "already initialized");
        }
        let mut params = params.cloned().unwrap_or_else(|| json!({}));
        if let Some(obj) = params.as_object_mut() {
            obj.entry("protocol_version").or_insert(json!(djg_protocol::CLIENT_VERSION));
        }
        let Ok(ClientRequest::Initialize { protocol_version, .. }) =
            serde_json::from_value(json!({"method":"initialize","params":params}))
        else {
            return rpc_error(id, -32602, ClientErrorCode::InvalidRequest, "invalid initialize params");
        };
        if !djg_protocol::CLIENT_VERSION.supports(protocol_version) {
            return rpc_error(id, -32001, ClientErrorCode::UnsupportedVersion, "unsupported protocol version");
        }
        self.initialized = true;
        initialized_response_with_limits(id, has_backend, self.queue_limits)
    }
}

fn parse_session_list_params(params: Option<&Value>) -> Result<(Option<u32>, Option<String>), ()> {
    let Some(value) = params else { return Ok((None, None)) };
    if value.is_null() {
        return Ok((None, None));
    }
    let obj = value.as_object().ok_or(())?;
    if obj.keys().any(|k| k != "limit" && k != "cursor") {
        return Err(());
    }
    let limit = match obj.get("limit") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v.as_u64().ok_or(())?;
            if !(1..=500).contains(&n) {
                return Err(());
            }
            Some(u32::try_from(n).map_err(|_| ())?)
        }
    };
    let cursor = match obj.get("cursor") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let s = v.as_str().ok_or(())?;
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(());
            }
            s.parse::<usize>().map_err(|_| ())?;
            Some(s.to_owned())
        }
    };
    Ok((limit, cursor))
}

fn dispatch_client_request(
    b: &mut dyn ServeBackend,
    parsed: ClientRequest,
    extra: &mut Vec<String>,
) -> BackendResult<Value> {
    let session_result = |s: SessionSummary| {
        json!(ClientResponse::Session { session_id: s.session_id, title: Some(s.title), last_seq: Some(s.last_seq) })
    };
    match parsed {
        ClientRequest::SessionCreate { workspace } => b.session_create(&workspace).map(session_result),
        ClientRequest::SessionResume { session_id } => b.session_resume(&session_id).map(session_result),
        ClientRequest::RunStart { session_id, text, idempotency_key } => {
            b.run_start(&session_id, &text, idempotency_key.as_deref()).map(|target| {
                json!(ClientResponse::RunAccepted {
                    session_id,
                    run_id: Some(target.run_id.clone()),
                    target: Some(target),
                })
            })
        }
        ClientRequest::RunStatus { run_id, session_id } | ClientRequest::RunResult { run_id, session_id } => {
            b.run_status(&run_id, session_id.as_deref())
        }
        ClientRequest::RunCancel { target } => b.run_cancel(&target).map(|result| {
            json!(ClientResponse::Control { result: json!(result).as_str().unwrap_or("unknown").into() })
        }),
        ClientRequest::EventSubscribe {
            session_id,
            after_seq,
            replay_until_seq,
            replay_limit,
            run_id,
            subscription_id,
        } => b
            .event_subscribe(&session_id, run_id.as_deref(), after_seq, replay_until_seq, replay_limit, subscription_id)
            .map(|ack| {
                extra.extend(ack.replay);
                json!(ClientResponse::Subscribed {
                    session_id: ack.session_id,
                    watermark_seq: ack.watermark_seq,
                    subscription_id: Some(ack.subscription_id),
                    replay: ack.window,
                })
            }),
        ClientRequest::EventUnsubscribe { subscription_id, session_id } => {
            b.event_unsubscribe(subscription_id.as_deref(), session_id.as_deref()).map(|()| json!(ClientResponse::Ok))
        }
        ClientRequest::ApprovalResolve { interaction_id, call_id, root_session_id, policy_revision, decision } => {
            b.approval_resolve(&interaction_id, &call_id, &root_session_id, policy_revision, decision).map(|result| {
                json!(ClientResponse::Control { result: json!(result).as_str().unwrap_or("unknown").into() })
            })
        }
        ClientRequest::QuestionResolve { interaction_id, call_id, root_session_id, answers } => {
            b.question_resolve(&interaction_id, &call_id, &root_session_id, answers).map(|result| {
                json!(ClientResponse::Control { result: json!(result).as_str().unwrap_or("unknown").into() })
            })
        }
        _ => Err(ServeError {
            rpc_code: -32601,
            code: ClientErrorCode::NotSupported,
            message: "method not found".into(),
        }),
    }
}

pub(crate) fn initialized_response_with_limits(id: Value, has_backend: bool, limits: StdioQueueLimits) -> String {
    let mut capabilities = vec!["initialize".into(), "ping".into(), "shutdown".into()];
    if has_backend {
        capabilities.extend(METHODS.iter().map(|s| s.to_string()));
    }
    rpc_ok(
        id,
        json!({
            "type": "initialized",
            "protocol_version": djg_protocol::CLIENT_VERSION,
            "capabilities": capabilities,
            "queue_limits": limits,
        }),
    )
}

const METHODS: &[&str] = &[
    "session/create",
    "session/list",
    "session/resume",
    "run/start",
    "run/status",
    "run/result",
    "run/cancel",
    "event/subscribe",
    "event/unsubscribe",
    "approval/resolve",
    "question/resolve",
];

#[derive(Debug)]
pub struct ServeError {
    pub rpc_code: i32,
    pub code: ClientErrorCode,
    pub message: String,
}

impl ServeError {
    pub fn backend(code: ClientErrorCode, message: impl Into<String>) -> Self {
        Self { rpc_code: -32010, code, message: message.into() }
    }

    pub fn invalid_params(message: impl Into<String>) -> Self {
        Self { rpc_code: -32602, code: ClientErrorCode::InvalidRequest, message: message.into() }
    }

    fn into_tuple(self) -> (i32, ClientErrorCode, String) {
        (self.rpc_code, self.code, self.message)
    }
}

pub type BackendResult<T> = std::result::Result<T, ServeError>;

/// 可替换的 stdio 会话与运行生命周期后端（T13）。
pub trait ServeBackend {
    fn session_create(&mut self, workspace: &str) -> BackendResult<SessionSummary>;
    fn session_list(
        &mut self,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> BackendResult<(Vec<SessionSummary>, Option<String>)>;
    fn session_resume(&mut self, session_id: &str) -> BackendResult<SessionSummary>;
    fn run_start(
        &mut self,
        session_id: &str,
        text: &str,
        idempotency_key: Option<&str>,
    ) -> BackendResult<ClientRunTarget>;
    fn run_status(&mut self, run_id: &str, session_id: Option<&str>) -> BackendResult<Value>;
    fn run_cancel(&mut self, target: &djg_protocol::ClientRunTarget) -> BackendResult<djg_core::ControlResult>;
    fn event_subscribe(
        &mut self,
        session_id: &str,
        run_id: Option<&str>,
        after_seq: Option<WireRevision>,
        replay_until_seq: Option<WireRevision>,
        replay_limit: Option<usize>,
        subscription_id: Option<String>,
    ) -> BackendResult<SubscribeAck>;
    fn event_unsubscribe(&mut self, subscription_id: Option<&str>, session_id: Option<&str>) -> BackendResult<()>;
    fn approval_resolve(
        &mut self,
        _interaction_id: &str,
        _call_id: &str,
        _root_session_id: &str,
        _policy_revision: WireRevision,
        _decision: ClientApprovalDecision,
    ) -> BackendResult<djg_core::ControlResult> {
        Err(ServeError { rpc_code: -32601, code: ClientErrorCode::NotSupported, message: "method not found".into() })
    }
    fn question_resolve(
        &mut self,
        _interaction_id: &str,
        _call_id: &str,
        _root_session_id: &str,
        _answers: Option<Vec<Vec<String>>>,
    ) -> BackendResult<djg_core::ControlResult> {
        Err(ServeError { rpc_code: -32601, code: ClientErrorCode::NotSupported, message: "method not found".into() })
    }
}

pub(crate) fn rpc_ok(id: Value, result: Value) -> String {
    serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    }))
    .unwrap_or_default()
}

pub(crate) fn rpc_error(id: Value, rpc_code: i32, code: ClientErrorCode, message: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockBackend {
        sessions: Vec<(String, String, u64)>,
        active: Option<(String, String, u64)>,
        next_run: u64,
        start_calls: usize,
        runs: std::collections::HashMap<String, Value>,
    }

    impl ServeBackend for MockBackend {
        fn session_create(&mut self, workspace: &str) -> BackendResult<SessionSummary> {
            let id = format!("s-{}", self.sessions.len() + 1);
            self.sessions.push((id.clone(), workspace.to_owned(), 0));
            Ok(SessionSummary { session_id: id, title: workspace.to_owned(), last_seq: WireRevision(0) })
        }

        fn session_list(
            &mut self,
            limit: Option<u32>,
            cursor: Option<&str>,
        ) -> BackendResult<(Vec<SessionSummary>, Option<String>)> {
            let all: Vec<_> = self
                .sessions
                .iter()
                .map(|(id, title, seq)| SessionSummary {
                    session_id: id.clone(),
                    title: title.clone(),
                    last_seq: WireRevision(*seq),
                })
                .collect();
            if limit.is_none() && cursor.is_none() {
                return Ok((all, None));
            }
            let offset = match cursor {
                Some(c) => c.parse::<usize>().map_err(|_| ServeError::invalid_params("bad cursor"))?,
                None => 0,
            };
            let n = limit.unwrap_or(all.len() as u32).max(1) as usize;
            let end = (offset + n).min(all.len());
            let page = if offset <= all.len() { all[offset..end].to_vec() } else { Vec::new() };
            Ok((page, (end < all.len()).then(|| end.to_string())))
        }

        fn session_resume(&mut self, session_id: &str) -> BackendResult<SessionSummary> {
            self.sessions
                .iter()
                .find(|(id, _, _)| id == session_id)
                .map(|(id, title, seq)| SessionSummary {
                    session_id: id.clone(),
                    title: title.clone(),
                    last_seq: WireRevision(*seq),
                })
                .ok_or_else(|| ServeError::backend(ClientErrorCode::NotFound, "session not found"))
        }

        fn run_start(&mut self, session_id: &str, _text: &str, _key: Option<&str>) -> BackendResult<ClientRunTarget> {
            if !self.sessions.iter().any(|(id, _, _)| id == session_id) {
                return Err(ServeError::backend(ClientErrorCode::NotFound, "session not found"));
            }
            self.start_calls += 1;
            let rid = format!("run-{}", self.next_run + 1);
            self.next_run += 1;
            self.active = Some((session_id.to_owned(), rid.clone(), 42));
            Ok(ClientRunTarget { root_session_id: session_id.into(), run_id: rid, expected_revision: WireRevision(42) })
        }

        fn run_status(&mut self, run_id: &str, _session_id: Option<&str>) -> BackendResult<Value> {
            if run_id == "expired" {
                return Err(ServeError::backend(ClientErrorCode::ResultExpired, "run result expired"));
            }
            self.runs
                .get(run_id)
                .cloned()
                .ok_or_else(|| ServeError::backend(ClientErrorCode::RunNotFound, "run not found"))
        }

        fn run_cancel(&mut self, target: &ClientRunTarget) -> BackendResult<djg_core::ControlResult> {
            let Some((sid, rid, _rev)) = &self.active else {
                return Ok(djg_core::ControlResult::AlreadyDone);
            };
            if sid != &target.root_session_id || rid != &target.run_id {
                return Ok(djg_core::ControlResult::AlreadyDone);
            }
            self.active = None;
            Ok(djg_core::ControlResult::Accepted)
        }

        fn event_subscribe(
            &mut self,
            session_id: &str,
            _run_id: Option<&str>,
            _after_seq: Option<WireRevision>,
            _replay_until_seq: Option<WireRevision>,
            _replay_limit: Option<usize>,
            subscription_id: Option<String>,
        ) -> BackendResult<SubscribeAck> {
            Ok(SubscribeAck {
                session_id: session_id.to_owned(),
                watermark_seq: WireRevision(3),
                subscription_id: subscription_id.unwrap_or_else(|| "sub-x".into()),
                window: None,
                replay: vec![json!({"jsonrpc":"2.0","method":"session/event","params":{"event":"live_text_delta","session_id":session_id,"delta":"hi"}}).to_string()],
            })
        }

        fn event_unsubscribe(
            &mut self,
            _subscription_id: Option<&str>,
            _session_id: Option<&str>,
        ) -> BackendResult<()> {
            Ok(())
        }
    }

    #[test]
    fn initialize_handshake_and_duplicate_rejection() {
        let mut s = ServerState::new();
        let r = serde_json::from_str::<Value>(
            &s.handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"session/list"}"#).unwrap(),
        )
        .unwrap();
        assert_eq!(r["error"]["code"], -32002);

        let r = serde_json::from_str::<Value>(&s.handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocol_version":{"major":99,"minor":0}}}"#).unwrap()).unwrap();
        assert_eq!(r["error"]["code"], -32001);
        assert!(!s.is_initialized());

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

    #[test]
    fn pagination_and_status_error_codes_and_subscribe_replay() {
        let mut s = ServerState::new();
        let mut b = MockBackend::default();
        let _ = s.handle_line_with(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#, Some(&mut b));
        for i in 0..5 {
            let req =
                json!({"jsonrpc":"2.0","id":i+10,"method":"session/create","params":{"workspace":format!("ws{i}")}});
            let _ = s.handle_line_with(&req.to_string(), Some(&mut b));
        }
        let p1: Value = serde_json::from_str(
            &s.handle_line_with(
                r#"{"jsonrpc":"2.0","id":20,"method":"session/list","params":{"limit":2}}"#,
                Some(&mut b),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(p1["result"]["sessions"].as_array().unwrap().len(), 2);
        assert_eq!(p1["result"]["next_cursor"], json!("2"));
        let p3: Value = serde_json::from_str(
            &s.handle_line_with(
                r#"{"jsonrpc":"2.0","id":21,"method":"session/list","params":{"limit":2,"cursor":"4"}}"#,
                Some(&mut b),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(p3["result"]["sessions"].as_array().unwrap().len(), 1);
        assert!(p3["result"].get("next_cursor").is_none());
        // 老调用方不带参数时结构完全不变
        let legacy: Value = serde_json::from_str(
            &s.handle_line_with(r#"{"jsonrpc":"2.0","id":22,"method":"session/list"}"#, Some(&mut b)).unwrap(),
        )
        .unwrap();
        assert_eq!(legacy["result"].get("next_cursor"), None);
        assert_eq!(legacy["result"]["sessions"].as_array().unwrap().len(), 5);

        for (run_id, expected_client_code) in [("expired", "result_expired"), ("nope", "run_not_found")] {
            let req = json!({"jsonrpc":"2.0","id":30,"method":"run/status","params":{"run_id":run_id}});
            let r: Value = serde_json::from_str(&s.handle_line_with(&req.to_string(), Some(&mut b)).unwrap()).unwrap();
            assert_eq!(r["error"]["data"]["client_code"], expected_client_code);
        }

        let (sub_resp, extra) = s.handle_line_full(
            r#"{"jsonrpc":"2.0","id":40,"method":"event/subscribe","params":{"session_id":"s-1","run_id":"r1","subscription_id":"sub-a"}}"#,
            Some(&mut b),
        );
        let sub_resp: Value = serde_json::from_str(&sub_resp.unwrap()).unwrap();
        assert_eq!(sub_resp["result"]["subscription_id"], json!("sub-a"));
        assert_eq!(extra.len(), 1);
        assert_eq!(serde_json::from_str::<Value>(&extra[0]).unwrap()["method"], json!("session/event"));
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
    }

    #[test]
    fn writer_never_blocks_caller_or_drops_critical() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        struct GateWriter {
            open: std::sync::Arc<AtomicBool>,
            lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
            partial: Vec<u8>,
        }
        impl std::io::Write for GateWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                while !self.open.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                for b in buf {
                    if *b == b'\n' {
                        self.lines.lock().unwrap().push(String::from_utf8(self.partial.clone()).unwrap());
                        self.partial.clear();
                    } else {
                        self.partial.push(*b);
                    }
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let open = std::sync::Arc::new(AtomicBool::new(false));
        let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let writer = stdio_io::StdoutWriter::spawn_with(GateWriter {
            open: open.clone(),
            lines: lines.clone(),
            partial: Vec::new(),
        });
        let sender = writer.sender();
        let t0 = Instant::now();
        for i in 0..20_000 {
            sender.send_transient(format!("delta-{i}"));
        }
        for i in 0..200 {
            sender.send_critical(format!("critical-{i}"));
        }
        assert!(t0.elapsed() < Duration::from_secs(1), "enqueue must not block on slow stdout");
        open.store(true, Ordering::SeqCst);
        writer.close_and_join();
        let out = lines.lock().unwrap();
        let critical: Vec<_> = out.iter().filter(|l| l.starts_with("critical-")).collect();
        assert_eq!(critical.len(), 200);
        assert_eq!(critical[0], "critical-0");
        assert_eq!(critical[199], "critical-199");
        let transient_count = out.iter().filter(|l| l.starts_with("delta-")).count();
        // 队列上限 512，外加 writer 已取出正在阻塞写入的一批（最多 128 条）。
        assert!(transient_count <= stdio_io::MAX_TRANSIENT_QUEUED + 128);
    }
}
