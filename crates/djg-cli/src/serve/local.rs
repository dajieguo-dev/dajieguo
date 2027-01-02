//! stdio 服务端本地后端：会话生命周期、运行权威记录缓存、幂等启动、事件订阅投影与成本统计。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use djg_core::{
    AllowScope, ApprovalDecision, ControlResult, EventKind, Harness, HarnessEvent, LiveEvent, Part, RunAction,
    RunTarget,
};
use djg_plugins::ConfigStore;
use djg_plugins::billing::{ModelRate, UNITS};
use djg_plugins::pricing::PriceCatalog;
use djg_protocol::{
    ClientApprovalDecision, ClientErrorCode, ClientNotification, ClientRunTarget, FinishReason, SessionSummary,
    WireRevision,
};
use serde_json::{Value, json};

use super::{BackendResult, ServeBackend, ServeError, SubscribeAck};

const IDEM_CAP: usize = 65_536;
const REPLAY_LIMIT: usize = 1_000;

#[derive(Clone, Debug)]
pub struct Subscription {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub live_after_seq: u64,
}

struct StoredRun {
    session_id: String,
    finished: Option<Value>,
}

struct IdemRecord {
    session_id: String,
    text: String,
    target: ClientRunTarget,
}

/// 服务端权威运行记录表（跨客户端缓存淘汰保留；终态记录有界且远大于客户端默认 128 条）。
pub struct RunStore {
    capacity: usize,
    entries: HashMap<String, StoredRun>,
    order: VecDeque<String>,
    expired: HashSet<String>,
    expired_order: VecDeque<String>,
    idem: HashMap<String, IdemRecord>,
    idem_order: VecDeque<String>,
    active_by_session: HashMap<String, String>,
}

impl RunStore {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            entries: HashMap::new(),
            order: VecDeque::new(),
            expired: HashSet::new(),
            expired_order: VecDeque::new(),
            idem: HashMap::new(),
            idem_order: VecDeque::new(),
            active_by_session: HashMap::new(),
        }
    }

    fn expired_ring_cap(&self) -> usize {
        (self.capacity.saturating_mul(2)).max(16_384)
    }

    fn mark_expired(&mut self, run_id: &str) {
        if self.expired.insert(run_id.to_owned()) {
            self.expired_order.push_back(run_id.to_owned());
        }
        while self.expired_order.len() > self.expired_ring_cap() {
            if let Some(oldest) = self.expired_order.pop_front() {
                self.expired.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// 只淘汰已终态的最旧记录；运行中的记录不淘汰，避免把活跃运行挤掉。
    fn evict_if_needed(&mut self) {
        let mut scanned = 0;
        let initial_len = self.order.len();
        while self.entries.len() > self.capacity && scanned < initial_len {
            scanned += 1;
            let Some(key) = self.order.pop_front() else { break };
            let finished = self.entries.get(&key).is_some_and(|e| e.finished.is_some());
            if finished {
                self.entries.remove(&key);
                self.mark_expired(&key);
            } else {
                self.order.push_back(key);
            }
        }
    }

    fn put_finished(&mut self, run_id: &str, session_id: &str, value: Value) {
        if !self.entries.contains_key(run_id) {
            self.order.push_back(run_id.to_owned());
        }
        self.entries.insert(run_id.to_owned(), StoredRun { session_id: session_id.to_owned(), finished: Some(value) });
        if self.active_by_session.get(session_id).is_some_and(|active| active == run_id) {
            self.active_by_session.remove(session_id);
        }
        self.evict_if_needed();
    }

    fn active_run_for(&self, session_id: &str) -> Option<String> {
        self.active_by_session.get(session_id).cloned()
    }
}

pub struct LocalBackend {
    pub root: PathBuf,
    pub harness: Harness,
    pub store: Arc<Mutex<RunStore>>,
    pub subscriptions: Arc<Mutex<Vec<Subscription>>>,
    pub config: Arc<ConfigStore>,
    pub catalog: Arc<PriceCatalog>,
}

impl LocalBackend {
    pub fn new(root: PathBuf, harness: Harness, result_capacity: usize) -> Self {
        let paths = djg_plugins::AppPaths::discover();
        let config = ConfigStore::open(paths);
        Self {
            root,
            harness,
            store: Arc::new(Mutex::new(RunStore::new(result_capacity))),
            subscriptions: Arc::new(Mutex::new(Vec::new())),
            config,
            catalog: PriceCatalog::bundled(),
        }
    }

    pub fn summary(session: &djg_core::Session) -> SessionSummary {
        SessionSummary {
            session_id: session.id.clone(),
            title: session.meta().title,
            last_seq: WireRevision(session.with_events(|events| events.last().map_or(0, |e| e.seq))),
        }
    }

    fn session(&self, id: &str) -> BackendResult<Arc<djg_core::Session>> {
        self.harness.session(id).map_err(|_| ServeError::backend(ClientErrorCode::NotFound, "session not found"))
    }

    fn record_finished(&self, run_id: &str, session_id: &str, value: Value) {
        let mut store = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        store.put_finished(run_id, session_id, value);
    }

    fn run_status_value(&self, run_id: &str, session_id: Option<&str>) -> BackendResult<Value> {
        enum Lookup {
            Cached(Value),
            Known { session_id: String },
            Expired,
            Missing,
        }
        let lookup = {
            let store = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = store.entries.get(run_id) {
                if session_id.is_some_and(|sid| sid != entry.session_id) {
                    Lookup::Missing
                } else if let Some(value) = &entry.finished {
                    Lookup::Cached(value.clone())
                } else {
                    Lookup::Known { session_id: entry.session_id.clone() }
                }
            } else if store.expired.contains(run_id) {
                Lookup::Expired
            } else {
                Lookup::Missing
            }
        };
        match lookup {
            Lookup::Cached(value) => Ok(value),
            Lookup::Expired => Err(ServeError::backend(ClientErrorCode::ResultExpired, "run result expired")),
            Lookup::Known { session_id } => {
                let value = build_run_payload(&self.harness, &self.config, &self.catalog, &session_id, run_id)
                    .ok_or_else(|| ServeError::backend(ClientErrorCode::RunNotFound, "run not found"))?;
                let terminal = value.get("status").and_then(Value::as_str).is_some_and(|s| s != "running");
                if terminal {
                    self.record_finished(run_id, &session_id, value.clone());
                }
                Ok(value)
            }
            Lookup::Missing => {
                // 重启后内存记录为空：按会话事件日志从磁盘恢复运行；省略 session_id 时扫描本地会话日志定位。
                let found_sid = match session_id {
                    Some(sid) => {
                        let session = self
                            .session(sid)
                            .map_err(|_| ServeError::backend(ClientErrorCode::RunNotFound, "run not found"))?;
                        let exists = session.with_events(|events| {
                            events.iter().any(|e| e.run_id.map(|id| id.to_string()).as_deref() == Some(run_id))
                        });
                        if exists
                            || self
                                .store
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .active_run_for(sid)
                                .as_deref()
                                == Some(run_id)
                        {
                            Some(sid.to_owned())
                        } else {
                            None
                        }
                    }
                    None => {
                        let mut found = None;
                        for meta in self.harness.list_sessions() {
                            let mut hit = false;
                            let _ = self.harness.read_session(&meta.id, |ev| {
                                if ev.run_id.is_some_and(|id| id.to_string() == run_id) {
                                    hit = true;
                                }
                            });
                            if hit {
                                found = Some(meta.id);
                                break;
                            }
                        }
                        found
                    }
                };
                let sid =
                    found_sid.ok_or_else(|| ServeError::backend(ClientErrorCode::RunNotFound, "run not found"))?;
                let value = build_run_payload(&self.harness, &self.config, &self.catalog, &sid, run_id)
                    .ok_or_else(|| ServeError::backend(ClientErrorCode::RunNotFound, "run not found"))?;
                if value.get("status").and_then(Value::as_str).is_some_and(|s| s != "running") {
                    self.record_finished(run_id, &sid, value.clone());
                }
                Ok(value)
            }
        }
    }
}

fn status_wire(status: djg_core::schedule::RunStatus) -> &'static str {
    match status {
        djg_core::schedule::RunStatus::Running => "running",
        djg_core::schedule::RunStatus::Done => "done",
        djg_core::schedule::RunStatus::Failed => "failed",
        djg_core::schedule::RunStatus::Interrupted => "interrupted",
    }
}

fn failure_wire(failure: djg_core::FailureKind) -> Option<String> {
    serde_json::to_value(failure).ok()?.as_str().map(str::to_owned)
}

fn resolve_rate(config: &ConfigStore, catalog: &PriceCatalog, provider: &str, model: &str) -> Option<ModelRate> {
    let cfg = config.get();
    let billing = &cfg.billing;
    if let Some(rate) = billing.rate_for(provider, model) {
        return Some(rate.clone());
    }
    if let Some(mapping) = billing.mapping_for(provider, model)
        && let Some(rate) = catalog.rate_by_source(&mapping.source, provider, model)
    {
        return Some(rate);
    }
    let base_url = config.provider_base_url(provider);
    catalog.rate_for(provider, &base_url, model)
}

/// 按运行聚合终态/进行中状态、文本、Token、请求数、费用与限制原因。
pub fn build_run_payload(
    harness: &Harness,
    config: &ConfigStore,
    catalog: &PriceCatalog,
    session_id: &str,
    run_id: &str,
) -> Option<Value> {
    let session = harness.session(session_id).ok()?;
    let events = session.with_events(|evs| evs.to_vec());
    let run_uuid = run_id.parse().ok()?;
    let digest = djg_core::runstate::digest(run_uuid, &events);
    let request_counts = harness.run_request_counts(run_uuid);
    let status = digest.status.map_or("running", status_wire).to_owned();

    let meta_model = session.meta().model;
    let mut current_run = None;
    let mut last_text: Option<String> = None;
    let mut finish_reason: Option<FinishReason> = None;
    let mut total_units: i128 = 0;
    let mut currency: Option<String> = None;
    let mut priced = false;
    for ev in &events {
        if let EventKind::UserMessage { injected: false, .. } = &ev.kind
            && let Some(id) = ev.run_id
        {
            current_run = Some(id);
        }
        let owner = ev.run_id.or(current_run);
        if owner.map(|id| id.to_string()).as_deref() == Some(run_id)
            && let EventKind::AssistantMessage { text, finish, model, usage, .. } = &ev.kind
        {
            if !text.is_empty() {
                last_text = Some(text.clone());
            }
            finish_reason = Some(*finish);
            if let Some(u) = usage
                && let Some(m) = model.clone().or_else(|| meta_model.clone())
                && let Some(rate) = resolve_rate(config, catalog, &m.provider, &m.model)
                && let Ok((units, _)) = rate.amount(u, false)
            {
                total_units = total_units.saturating_add(units);
                if currency.is_none() {
                    currency = Some(rate.currency.clone());
                }
                priced = true;
            }
        }
        if matches!(ev.kind, EventKind::TurnFinished { .. }) {
            current_run = None;
        }
    }
    let mut status_str = status;
    let mut failure = digest.failure.and_then(failure_wire);
    let mut extra_restrictions: Vec<String> = Vec::new();
    let live_here = harness.run_snapshot(session_id).is_some_and(|snap| snap.run_id.to_string() == run_id);
    if digest.status.is_none() && !live_here {
        // 重启或另一进程遗留的 Running 轮次：没有本进程活跃运行，也没有 TurnFinished，按中断终态返回。
        status_str = "interrupted".into();
        if failure.is_none() {
            failure = Some("process_interrupted".into());
        }
        extra_restrictions.push("process_interrupted".into());
    }
    let mut restrictions: Vec<String> = extra_restrictions;
    if let Some(f) = &failure {
        restrictions.push(f.clone());
    }
    let limit_reason = match finish_reason {
        Some(FinishReason::Length) => Some("length"),
        Some(FinishReason::ContentFilter) => Some("content_filter"),
        Some(FinishReason::LoopAborted) => Some("loop_aborted"),
        _ => None,
    };
    if let Some(reason) = limit_reason
        && !restrictions.iter().any(|r| r == reason)
    {
        restrictions.push(reason.to_owned());
    }
    let input_tokens = digest.usage.input_tokens;
    let output_tokens = digest.usage.output_tokens;
    let payload = ClientNotification::RunFinished {
        session_id: session_id.to_owned(),
        run_id: Some(run_id.to_owned()),
        status: status_str,
        finish_reason,
        text: last_text,
        request_count: Some(u64::from(digest.steps)),
        model_reply_count: Some(u64::from(digest.steps)),
        model_request_count: request_counts.map(|counts| counts.dispatched),
        retry_count: request_counts.map(|counts| counts.retried),
        failed_request_count: request_counts.map(|counts| counts.failed),
        input_tokens: Some(input_tokens),
        output_tokens: Some(output_tokens),
        total_tokens: Some(input_tokens.saturating_add(output_tokens)),
        cost: priced.then_some(total_units as f64 / UNITS as f64),
        currency: if priced { currency } else { None },
        restrictions,
        failure,
    };
    serde_json::to_value(payload).ok()
}

fn matches_sub(sub: &Subscription, session_id: &str, run_id: Option<&str>) -> bool {
    (sub.session_id == session_id || sub.session_id == "*") && (sub.run_id.is_none() || sub.run_id.as_deref() == run_id)
}

fn with_sub(mut value: Value, sub: &Subscription, category: &str, kind: &str) -> Value {
    if let Some(obj) = value.as_object_mut() {
        obj.insert("category".into(), json!(category));
        obj.insert("kind".into(), json!(kind));
        obj.insert("subscription_id".into(), json!(sub.id));
    }
    value
}

fn matches_committed(sub: &Subscription, session_id: &str, run_id: Option<&str>, seq: u64) -> bool {
    seq > sub.live_after_seq && matches_sub(sub, session_id, run_id)
}

fn terminal_event(mut payload: Value, sub: &Subscription, seq: u64) -> Value {
    payload["seq"] = json!(WireRevision(seq));
    with_sub(payload, sub, "result", "run_finished")
}

fn session_event_notification(
    session_id: &str,
    event: &djg_core::SessionEvent,
    active_run: Option<&str>,
    cost_info: Option<(f64, String)>,
) -> Option<(Value, String, String)> {
    let seq = WireRevision(event.seq);
    let rid = event.run_id.map(|u| u.to_string()).or_else(|| active_run.map(str::to_owned));
    match &event.kind {
        EventKind::UserMessage { injected: false, .. } => Some((
            json!({
                "event": "committed_event", "session_id": session_id, "seq": seq, "run_id": rid,
                "status": "running"
            }),
            "status".into(),
            "run_started".into(),
        )),
        EventKind::AssistantMessage { usage: Some(u), text, .. } => {
            let mut v = json!({
                "event": "committed_event", "session_id": session_id, "seq": seq, "run_id": rid,
                "input_tokens": u.input_tokens, "output_tokens": u.output_tokens,
                "total_tokens": u.input_tokens.saturating_add(u.output_tokens),
                "payload": {"usage": u, "text": text},
            });
            if let Some((cost, currency)) = cost_info
                && let Some(obj) = v.as_object_mut()
            {
                obj.insert("cost".into(), json!(cost));
                obj.insert("currency".into(), json!(currency));
            }
            Some((v, "usage".into(), "usage".into()))
        }
        EventKind::ToolCall { call_id, name, arguments, summary, .. } => Some((
            json!({
                "event": "committed_event", "session_id": session_id, "seq": seq, "run_id": rid,
                "call_id": call_id, "tool": name, "summary": summary,
                "payload": {"call_id": call_id, "name": name, "arguments": arguments}
            }),
            "tool".into(),
            "tool_start".into(),
        )),
        EventKind::ToolResult { call_id, name, is_error, content, .. } => Some((
            json!({
                "event": "committed_event", "session_id": session_id, "seq": seq, "run_id": rid,
                "call_id": call_id, "tool": name, "is_error": is_error,
                "payload": {"call_id": call_id, "name": name, "content": content, "is_error": is_error}
            }),
            "tool".into(),
            "tool_end".into(),
        )),
        _ => None,
    }
}

/// 把内核总线事件投影为 stdio 通知帧：返回 `(控制车道帧, 持久事件帧, 瞬态帧)`。
/// 控制车道包含 RPC 外广播的 `run/finished`、终态 result 帧与审批/提问请求，不占用事件队列预算。
/// `run/finished` 始终对所有连接广播（保持旧客户端行为），流式增量只发给订阅匹配的客户端。
pub fn dispatch_bus_event(
    harness: &Harness,
    store: &Arc<Mutex<RunStore>>,
    subscriptions: &Arc<Mutex<Vec<Subscription>>>,
    config: &ConfigStore,
    catalog: &PriceCatalog,
    ev: HarnessEvent,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut control = Vec::new();
    let mut committed = Vec::new();
    let mut transient = Vec::new();
    match ev {
        HarnessEvent::Session { session_id, event } => {
            let active_run = event.run_id.map(|u| u.to_string()).or_else(|| {
                store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_run_for(&session_id)
            });
            if let EventKind::TurnFinished { .. } = &event.kind
                && let Some(rid) = event.run_id.map(|u| u.to_string())
            {
                let payload = build_run_payload(harness, config, catalog, &session_id, &rid).unwrap_or_else(|| {
                    let status = match &event.kind {
                        EventKind::TurnFinished { status, .. } => status_wire(*status).to_owned(),
                        _ => "failed".into(),
                    };
                    json!({
                        "event": "run_finished", "session_id": session_id, "run_id": rid,
                        "status": status
                    })
                });
                store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).put_finished(
                    &rid,
                    &session_id,
                    payload.clone(),
                );
                control.push(json!({"jsonrpc":"2.0","method":"run/finished","params":payload.clone()}).to_string());
                let subs = subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                for sub in subs.iter().filter(|s| matches_committed(s, &session_id, Some(&rid), event.seq)) {
                    let params = terminal_event(payload.clone(), sub, event.seq);
                    control.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                }
                return (control, committed, transient);
            }
            if let EventKind::UserMessage { injected: false, .. } = &event.kind
                && let Some(rid) = event.run_id.map(|u| u.to_string())
            {
                store
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .active_by_session
                    .insert(session_id.clone(), rid.clone());
            }
            if let EventKind::AssistantMessage { usage: Some(u), model, .. } = &event.kind {
                let meta_model = harness.session(&session_id).ok().and_then(|s| s.meta().model);
                let mut cost_info = None;
                if let Some(m) = model.clone().or(meta_model)
                    && let Some(rate) = resolve_rate(config, catalog, &m.provider, &m.model)
                    && let Ok((units, _)) = rate.amount(u, false)
                {
                    cost_info = Some((units as f64 / UNITS as f64, rate.currency));
                }
                let subs = subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some((base, category, kind)) =
                    session_event_notification(&session_id, &event, active_run.as_deref(), cost_info)
                {
                    for sub in
                        subs.iter().filter(|s| matches_committed(s, &session_id, active_run.as_deref(), event.seq))
                    {
                        let params = with_sub(base.clone(), sub, &category, &kind);
                        committed.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                    }
                }
                return (control, committed, transient);
            }
            let subs = subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let has_match = subs.iter().any(|s| matches_committed(s, &session_id, active_run.as_deref(), event.seq));
            if has_match
                && let Some((base, category, kind)) =
                    session_event_notification(&session_id, &event, active_run.as_deref(), None)
            {
                for sub in subs.iter().filter(|s| matches_committed(s, &session_id, active_run.as_deref(), event.seq)) {
                    let params = with_sub(base.clone(), sub, &category, &kind);
                    committed.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                }
            }
        }
        HarnessEvent::Live { session_id, event } => {
            let active_run =
                store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_run_for(&session_id);
            let subs = subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match event {
                LiveEvent::ApprovalRequested(req) => {
                    for sub in subs.iter().filter(|s| {
                        matches_sub(s, &session_id, active_run.as_deref())
                            || (s.session_id == req.root_session_id || s.session_id == "*")
                    }) {
                        let params = with_sub(
                            json!({
                                "event": "approval_requested", "kind": "approval_requested",
                                "session_id": req.root_session_id, "root_session_id": req.root_session_id,
                                "child_session_id": req.session_id,
                                "interaction_id": req.id, "call_id": req.call_id, "tool": req.tool,
                                "policy_revision": WireRevision(req.policy_revision),
                                "run_id": active_run,
                            }),
                            sub,
                            "status",
                            "approval_requested",
                        );
                        control.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                    }
                }
                LiveEvent::QuestionRequested(req) => {
                    for sub in subs.iter().filter(|s| {
                        matches_sub(s, &session_id, active_run.as_deref())
                            || (s.session_id == req.root_session_id || s.session_id == "*")
                    }) {
                        let params = with_sub(
                            json!({
                                "event": "question_requested", "kind": "question_requested",
                                "session_id": req.root_session_id, "root_session_id": req.root_session_id,
                                "child_session_id": req.session_id,
                                "interaction_id": req.id, "call_id": req.call_id,
                                "run_id": active_run,
                            }),
                            sub,
                            "status",
                            "question_requested",
                        );
                        control.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                    }
                }
                LiveEvent::TextDelta(delta) => {
                    for sub in subs.iter().filter(|s| matches_sub(s, &session_id, active_run.as_deref())) {
                        let params = with_sub(
                            json!({
                                "event": "live_text_delta", "session_id": session_id, "delta": delta,
                                "run_id": active_run
                            }),
                            sub,
                            "delta",
                            "text_delta",
                        );
                        transient.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                    }
                }
                LiveEvent::ToolProgress { call_id, chunk } => {
                    for sub in subs.iter().filter(|s| matches_sub(s, &session_id, active_run.as_deref())) {
                        let params = with_sub(
                            json!({
                                "event": "live_tool_progress", "session_id": session_id,
                                "run_id": active_run, "call_id": call_id, "chunk": chunk, "delta": chunk
                            }),
                            sub,
                            "tool",
                            "tool_progress",
                        );
                        transient.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
    (control, committed, transient)
}

impl ServeBackend for LocalBackend {
    fn session_create(&mut self, workspace: &str) -> BackendResult<SessionSummary> {
        let denied = || ServeError::backend(ClientErrorCode::Unauthorized, "workspace unavailable");
        let path = self.root.join(Path::new(workspace)).canonicalize().map_err(|_| denied())?;
        if workspace.trim().is_empty() || !path.is_dir() || !path.starts_with(&self.root) {
            return Err(denied());
        }
        let session = self
            .harness
            .new_session(path)
            .map_err(|_| ServeError::backend(ClientErrorCode::Internal, "cannot create session"))?;
        Ok(Self::summary(&session))
    }

    fn session_list(
        &mut self,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> BackendResult<(Vec<SessionSummary>, Option<String>)> {
        let metas = self.harness.list_sessions();
        let offset = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw) => raw.parse::<usize>().map_err(|_| ServeError::invalid_params("invalid pagination cursor"))?,
            None => 0,
        };
        let total = metas.len();
        if limit.is_none() && offset == 0 {
            let all = metas.iter().map(|m| self.session_resume(&m.id)).collect::<BackendResult<Vec<_>>>()?;
            return Ok((all, None));
        }
        let start = offset.min(total);
        let take = limit.map_or(total - start, |n| (n as usize).clamp(1, 500));
        let end = start.saturating_add(take).min(total);
        let page = metas[start..end].iter().map(|m| self.session_resume(&m.id)).collect::<BackendResult<Vec<_>>>()?;
        let next_cursor = (end < total).then(|| end.to_string());
        Ok((page, next_cursor))
    }

    fn session_resume(&mut self, id: &str) -> BackendResult<SessionSummary> {
        let session = self.session(id)?;
        Ok(Self::summary(&session))
    }

    fn run_start(&mut self, id: &str, text: &str, idempotency_key: Option<&str>) -> BackendResult<ClientRunTarget> {
        if let Some(key) = idempotency_key {
            let store = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(rec) = store.idem.get(key) {
                if rec.session_id != id || rec.text != text {
                    return Err(ServeError::invalid_params("idempotency key reused with different parameters"));
                }
                return Ok(rec.target.clone());
            }
        }
        let session = self.session(id)?;
        if text.trim().is_empty() {
            return Err(ServeError::backend(ClientErrorCode::InvalidRequest, "empty text"));
        }
        if let Some(model) = self.harness.resolve_model(&session.meta())
            && self.harness.needs_model_recipient_confirmation(id, &model)
        {
            return Err(ServeError::backend(ClientErrorCode::Unauthorized, "model recipient changed"));
        }
        // 上一轮 TurnFinished 已落盘但 drive 任务尚未释放 writer 的收尾窗口：只对已终态轮次延长等待，
        // 真正在跑（无 TurnFinished）或队列非空的会话立即返回 session busy，不拖慢真忙拒绝。
        let mut started = None;
        for attempt in 0..400 {
            started = self
                .harness
                .agent(&session)
                .try_start_user(vec![Part::Text { text: text.to_owned() }])
                .map_err(|_| ServeError::backend(ClientErrorCode::ReadOnly, "session unavailable"))?;
            if started.is_some() {
                break;
            }
            let active_run = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_run_for(id);
            let finishing_turn = active_run.is_none_or(|rid| {
                session.with_events(|events| {
                    events.iter().any(|ev| {
                        matches!(ev.kind, EventKind::TurnFinished { .. })
                            && ev.run_id.is_some_and(|u| u.to_string() == rid)
                    })
                })
            });
            if !finishing_turn || !session.meta().pending_inputs.is_empty() || attempt == 399 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let t = started.ok_or_else(|| ServeError::backend(ClientErrorCode::InvalidRequest, "session busy"))?;
        let target = ClientRunTarget {
            root_session_id: t.root_session_id.clone(),
            run_id: t.run_id.to_string(),
            expected_revision: WireRevision(t.expected_revision),
        };
        {
            let mut store = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            store.order.push_back(target.run_id.clone());
            store.entries.insert(target.run_id.clone(), StoredRun { session_id: id.to_owned(), finished: None });
            store.active_by_session.insert(id.to_owned(), target.run_id.clone());
            if let Some(key) = idempotency_key {
                store.idem.insert(
                    key.to_owned(),
                    IdemRecord { session_id: id.to_owned(), text: text.to_owned(), target: target.clone() },
                );
                store.idem_order.push_back(key.to_owned());
                while store.idem_order.len() > IDEM_CAP {
                    if let Some(oldest) = store.idem_order.pop_front() {
                        store.idem.remove(&oldest);
                    } else {
                        break;
                    }
                }
            }
            store.evict_if_needed();
        }
        Ok(target)
    }

    fn run_status(&mut self, run_id: &str, session_id: Option<&str>) -> BackendResult<Value> {
        self.run_status_value(run_id, session_id)
    }

    fn run_cancel(&mut self, target: &ClientRunTarget) -> BackendResult<djg_core::ControlResult> {
        self.session(&target.root_session_id)?;
        let already_finished =
            {
                let store = self.store.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                store.entries.get(&target.run_id).and_then(|e| e.finished.as_ref()).is_some()
            } || build_run_payload(&self.harness, &self.config, &self.catalog, &target.root_session_id, &target.run_id)
                .and_then(|v| v.get("status").and_then(Value::as_str).map(str::to_owned))
                .is_some_and(|status| status != "running");
        if already_finished {
            return Ok(djg_core::ControlResult::AlreadyDone);
        }
        let t = RunTarget {
            root_session_id: target.root_session_id.clone(),
            run_id: target
                .run_id
                .parse()
                .map_err(|_| ServeError::backend(ClientErrorCode::InvalidRequest, "invalid run id"))?,
            expected_revision: target.expected_revision.0,
        };
        Ok(self.harness.control(&t, RunAction::Stop).0)
    }

    fn event_subscribe(
        &mut self,
        session_id: &str,
        run_id: Option<&str>,
        after_seq: Option<WireRevision>,
        replay_until_seq: Option<WireRevision>,
        replay_limit: Option<usize>,
        subscription_id: Option<String>,
    ) -> BackendResult<SubscribeAck> {
        if session_id.trim().is_empty() {
            return Err(ServeError::invalid_params("session_id required"));
        }
        if session_id == "*" && (after_seq.is_some() || replay_until_seq.is_some()) {
            return Err(ServeError::invalid_params("replay requires a specific session"));
        }
        let limit = replay_limit.unwrap_or(REPLAY_LIMIT).clamp(1, REPLAY_LIMIT);
        let sub_id = subscription_id.filter(|s| !s.is_empty()).unwrap_or_else(djg_core::new_id);
        let mut sub = Subscription {
            id: sub_id.clone(),
            session_id: session_id.to_owned(),
            run_id: run_id.map(str::to_owned),
            live_after_seq: 0,
        };
        let mut watermark = WireRevision(0);
        let mut window = None;
        let mut replay = Vec::new();
        if session_id != "*" {
            let session = self.session(session_id)?;
            let after = after_seq.map_or(0, |seq| seq.0);
            let wants_replay = after_seq.is_some() || replay_until_seq.is_some();
            // 回放使用同一份快照的序号上界。释放读锁后再构建终态，避免重入会话锁。
            let (last_seq, mut page) = session.with_events(|events| {
                let last_seq = events.last().map_or(0, |e| e.seq);
                if !wants_replay {
                    return (last_seq, Vec::new());
                }
                let until = replay_until_seq.map_or(last_seq, |seq| seq.0.min(last_seq));
                let start = events.partition_point(|event| event.seq <= after);
                let end = events.partition_point(|event| event.seq <= until).max(start);
                // 工具调用/回复等事件常不带 run_id：按所属轮次归属后再做 run_id 过滤，避免漏项。
                let mut owners = Vec::with_capacity(events.len());
                let mut cur_run = None;
                for ev in events.iter() {
                    if let EventKind::UserMessage { injected: false, .. } = &ev.kind
                        && let Some(id) = ev.run_id
                    {
                        cur_run = Some(id);
                    }
                    owners.push(ev.run_id.or(cur_run));
                    if matches!(ev.kind, EventKind::TurnFinished { .. }) {
                        cur_run = None;
                    }
                }
                let matching: Vec<_> = (start..end)
                    .filter(|&i| {
                        let ev = &events[i];
                        run_id.is_none_or(|id| owners[i].is_some_and(|owner| owner.to_string() == id))
                            && match &ev.kind {
                                EventKind::TurnFinished { .. } => ev.run_id.is_some(),
                                EventKind::UserMessage { injected: false, .. }
                                | EventKind::AssistantMessage { usage: Some(_), .. }
                                | EventKind::ToolCall { .. }
                                | EventKind::ToolResult { .. } => true,
                                _ => false,
                            }
                    })
                    .map(|i| (events[i].clone(), owners[i].map(|id| id.to_string())))
                    .collect();
                let page: Vec<_> = if replay_until_seq.is_some() {
                    matching.into_iter().take(limit + 1).collect()
                } else {
                    matching.into_iter().rev().take(limit + 1).collect()
                };
                (last_seq, page)
            });
            watermark = WireRevision(last_seq);
            // 实时订阅从快照水位之后开始，避免客户端传入偏大的 after_seq 时吞掉后续新事件。
            sub.live_after_seq = last_seq;

            let has_more = page.len() > limit;
            page.truncate(limit);
            if replay_until_seq.is_none() {
                page.reverse();
            }
            if wants_replay {
                window = Some(djg_protocol::client::ReplayWindow {
                    count: page.len(),
                    truncated: has_more && replay_until_seq.is_none(),
                    first_seq: page.first().map(|(event, _)| WireRevision(event.seq)),
                    next_after_seq: if has_more && replay_until_seq.is_some() {
                        page.last().map(|(event, _)| WireRevision(event.seq))
                    } else {
                        None
                    },
                });
            }
            for (event, owner_run) in &page {
                let run = event.run_id.map(|id| id.to_string());
                let params = if let EventKind::TurnFinished { status, .. } = &event.kind
                    && let Some(run_id) = run.as_deref()
                {
                    let cached = self
                        .store
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .entries
                        .get(run_id)
                        .and_then(|entry| entry.finished.clone());
                    let payload = cached
                        .or_else(|| build_run_payload(&self.harness, &self.config, &self.catalog, session_id, run_id))
                        .unwrap_or_else(|| {
                            json!({
                                "event": "run_finished", "session_id": session_id, "run_id": run_id,
                                "status": status_wire(*status),
                            })
                        });
                    terminal_event(payload, &sub, event.seq)
                } else if let Some((base, category, kind)) =
                    session_event_notification(session_id, event, owner_run.as_deref(), None)
                {
                    with_sub(base, &sub, &category, &kind)
                } else {
                    continue;
                };
                replay.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
            }
        }
        if replay_until_seq.is_none() {
            let mut subs = self.subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            subs.retain(|s| s.id != sub_id);
            subs.push(sub);
        }
        Ok(SubscribeAck {
            session_id: session_id.to_owned(),
            watermark_seq: watermark,
            subscription_id: sub_id,
            window,
            replay,
        })
    }

    fn event_unsubscribe(&mut self, subscription_id: Option<&str>, session_id: Option<&str>) -> BackendResult<()> {
        let mut subs = self.subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        subs.retain(|s| {
            if let Some(id) = subscription_id {
                s.id != id
            } else if let Some(sid) = session_id {
                s.session_id != sid
            } else {
                false
            }
        });
        Ok(())
    }

    fn approval_resolve(
        &mut self,
        interaction_id: &str,
        call_id: &str,
        root_session_id: &str,
        policy_revision: WireRevision,
        decision: ClientApprovalDecision,
    ) -> BackendResult<ControlResult> {
        self.session(root_session_id)?;
        let pending = self.harness.interactions().pending_all();
        let Some(item) = pending.iter().find(|p| p.id() == interaction_id) else {
            return Ok(ControlResult::AlreadyDone);
        };
        let guard = item.guard();
        let is_allow = matches!(decision, ClientApprovalDecision::AllowOnce);
        if guard.call_id != call_id
            || guard.root_session_id != root_session_id
            || (is_allow && guard.policy_revision != policy_revision.0)
        {
            return Ok(ControlResult::Stale);
        }
        let core_decision = match decision {
            ClientApprovalDecision::AllowOnce => ApprovalDecision::Allow(AllowScope::Once),
            ClientApprovalDecision::Deny { feedback } => ApprovalDecision::Deny { feedback },
        };
        Ok(self.harness.resolve_approval_checked(&guard, core_decision))
    }

    fn question_resolve(
        &mut self,
        interaction_id: &str,
        call_id: &str,
        root_session_id: &str,
        answers: Option<Vec<Vec<String>>>,
    ) -> BackendResult<ControlResult> {
        self.session(root_session_id)?;
        let pending = self.harness.interactions().pending_all();
        let Some(item) = pending.iter().find(|p| p.id() == interaction_id) else {
            return Ok(ControlResult::AlreadyDone);
        };
        let guard = item.guard();
        if guard.call_id != call_id || guard.root_session_id != root_session_id {
            return Ok(ControlResult::Stale);
        }
        Ok(self.harness.resolve_question_checked(&guard, answers))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::store::MemoryStore;
    use djg_core::{ApprovalDecision, ApprovalRequest, ModelRef, Risk, SessionPatch, ToolKind};
    use djg_plugins::permission::PermissionHook;
    use tokio_util::sync::CancellationToken;

    fn approval_req(id: &str, sid: &str, root_sid: &str, call_id: &str, rev: u64) -> ApprovalRequest {
        ApprovalRequest {
            id: id.into(),
            session_id: sid.into(),
            root_session_id: root_sid.into(),
            call_id: call_id.into(),
            tool: "bash".into(),
            tool_kind: ToolKind::Execute,
            summary: "审批归属测试".into(),
            detail: Some("echo test".into()),
            paths: Vec::new(),
            reason: "测试".into(),
            risk: Risk::High,
            scope_label: None,
            policy_revision: rev,
            args_digest: format!("digest-{id}"),
            restore: None,
        }
    }

    fn test_backend(harness: Harness, root: &Path) -> LocalBackend {
        let paths = djg_plugins::AppPaths::at(root.join("home"));
        paths.ensure().unwrap();
        LocalBackend {
            root: root.to_path_buf(),
            harness,
            store: Arc::new(Mutex::new(RunStore::new(64))),
            subscriptions: Arc::new(Mutex::new(Vec::new())),
            config: ConfigStore::open(paths),
            catalog: PriceCatalog::bundled(),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_and_question_replies_belong_to_matching_session_call_and_revision() {
        let base = std::env::temp_dir().join(format!("djg-local-approval-{}", djg_core::new_id()));
        std::fs::create_dir_all(&base).unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let harness = Harness::builder(tokio::runtime::Handle::current())
            .store(Arc::new(MemoryStore::default()))
            .policy(Arc::new(PermissionHook::new(ConfigStore::open(djg_plugins::AppPaths::at(base.join("home"))))))
            .build();
        let s1 = harness.new_session(ws.clone()).unwrap().id.clone();
        let s2 = harness.new_session(ws.clone()).unwrap().id.clone();
        let mut backend = test_backend(harness.clone(), &base);
        let rev = harness.policy_revision(&s1);
        let cancel1 = CancellationToken::new();
        let fut1 =
            harness.interactions().request_approval(approval_req("ap-1", &s1, &s1, "call-1", rev), &cancel1, || true);
        tokio::pin!(fut1);
        // biased 先轮询被测 future 使其同步登记 pending，再进入 yield 分支。
        tokio::select! {
            biased;
            _ = &mut fut1 => panic!("approval resolved immediately"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(harness.interactions().pending_all().len(), 1);

        // 1. 错误 session_id（用另一个真实存在的会话）不能审批 s1 的卡片。
        assert_eq!(
            backend
                .approval_resolve("ap-1", "call-1", &s2, WireRevision(rev), ClientApprovalDecision::AllowOnce)
                .unwrap(),
            ControlResult::Stale
        );
        // 2. 错误 call_id 同样拒绝。
        assert_eq!(
            backend
                .approval_resolve("ap-1", "call-other", &s1, WireRevision(rev), ClientApprovalDecision::AllowOnce)
                .unwrap(),
            ControlResult::Stale
        );
        // 3. AllowOnce 权限版本不匹配拒绝，卡片仍然保留。
        assert_eq!(
            backend
                .approval_resolve(
                    "ap-1",
                    "call-1",
                    &s1,
                    WireRevision(rev.wrapping_sub(1)),
                    ClientApprovalDecision::AllowOnce,
                )
                .unwrap(),
            ControlResult::Stale
        );
        assert_eq!(harness.interactions().pending_all().len(), 1);

        // 4. 正确归属与版本批准一次。
        assert_eq!(
            backend
                .approval_resolve("ap-1", "call-1", &s1, WireRevision(rev), ClientApprovalDecision::AllowOnce)
                .unwrap(),
            ControlResult::Accepted
        );
        let decision1 = tokio::time::timeout(std::time::Duration::from_secs(2), &mut fut1).await.unwrap();
        assert!(matches!(decision1, ApprovalDecision::Allow(AllowScope::Once)));

        // 再验证 Deny 归属到 s2 的卡片不影响已结束的 s1，Deny 本身不要求权限版本一致。
        let cancel2 = CancellationToken::new();
        let fut2 =
            harness.interactions().request_approval(approval_req("ap-2", &s2, &s2, "call-2", rev), &cancel2, || true);
        tokio::pin!(fut2);
        tokio::select! {
            biased;
            _ = &mut fut2 => panic!("second approval resolved immediately"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(
            backend
                .approval_resolve(
                    "ap-2",
                    "call-2",
                    &s2,
                    WireRevision(0),
                    ClientApprovalDecision::Deny { feedback: Some("no".into()) },
                )
                .unwrap(),
            ControlResult::Accepted
        );
        let decision2 = tokio::time::timeout(std::time::Duration::from_secs(2), &mut fut2).await.unwrap();
        assert!(matches!(decision2, ApprovalDecision::Deny { .. }));

        harness.shutdown();
        let _ = std::fs::remove_dir_all(base);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_start_enforces_model_recipient_confirmation_boundary() {
        let base = std::env::temp_dir().join(format!("djg-recipient-{}", djg_core::new_id()));
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let ws = base.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(
            home.join("config.toml"),
            r#"
[defaults]
provider = "p1"
model = "m1"
[providers.p1]
protocol = "openai-chat"
base_url = "http://127.0.0.1:1/v1"
[[providers.p1.models]]
id = "m1"
[providers.p2]
protocol = "openai-chat"
base_url = "http://127.0.0.1:2/v1"
[[providers.p2.models]]
id = "m2"
"#,
        )
        .unwrap();
        let paths = djg_plugins::AppPaths::at(home);
        let config = ConfigStore::open(paths);
        let harness = Harness::builder(tokio::runtime::Handle::current())
            .store(Arc::new(MemoryStore::default()))
            .providers(config.clone())
            .build();
        let session = harness.new_session(ws).unwrap();
        let sid = session.id.clone();
        let m1 = ModelRef { provider: "p1".into(), model: "m1".into() };
        let m2 = ModelRef { provider: "p2".into(), model: "m2".into() };
        harness.update_session(&sid, SessionPatch { model: Some(m1.clone()), ..Default::default() }).unwrap();
        harness.confirm_model_recipient(&sid, &m1).unwrap();

        // 接收方未变：run_start 通过接收方检查返回运行 target。
        let t = backend_run_start_ok(&base, &harness, &config, &sid);
        assert!(!t.run_id.is_empty());

        // 切换接收方不同的模型（未确认新接收方）：明确拒绝 Unauthorized + "model recipient changed"。
        harness.update_session(&sid, SessionPatch { model: Some(m2), ..Default::default() }).unwrap();
        let mut backend = test_backend(harness.clone(), &base);
        backend.config = config;
        let err = backend.run_start(&sid, "second turn", None).unwrap_err();
        assert_eq!(err.code, ClientErrorCode::Unauthorized);
        assert_eq!(err.message, "model recipient changed");

        harness.shutdown();
        let _ = std::fs::remove_dir_all(base);
    }

    fn backend_run_start_ok(base: &Path, harness: &Harness, config: &Arc<ConfigStore>, sid: &str) -> ClientRunTarget {
        let mut b = test_backend(harness.clone(), base);
        b.config = Arc::clone(config);
        b.run_start(sid, "first turn", Some("k1")).unwrap()
    }
}
