//! stdio 服务端本地后端：会话生命周期、运行权威记录缓存、幂等启动、事件订阅投影与成本统计。

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use djg_core::{EventKind, Harness, HarnessEvent, LiveEvent, Part, RunAction, RunTarget};
use djg_plugins::ConfigStore;
use djg_plugins::billing::{ModelRate, UNITS};
use djg_plugins::pricing::PriceCatalog;
use djg_protocol::{ClientErrorCode, ClientNotification, ClientRunTarget, FinishReason, SessionSummary, WireRevision};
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
                // 对非本服务启动、但会话事件里可查到的运行，按会话事件回放一次。
                let Some(sid) = session_id else {
                    return Err(ServeError::backend(ClientErrorCode::RunNotFound, "run not found"));
                };
                let session = self
                    .session(sid)
                    .map_err(|_| ServeError::backend(ClientErrorCode::RunNotFound, "run not found"))?;
                let exists = session.with_events(|events| {
                    events.iter().any(|e| e.run_id.map(|id| id.to_string()).as_deref() == Some(run_id))
                });
                if !exists {
                    return Err(ServeError::backend(ClientErrorCode::RunNotFound, "run not found"));
                }
                let value = build_run_payload(&self.harness, &self.config, &self.catalog, sid, run_id)
                    .ok_or_else(|| ServeError::backend(ClientErrorCode::RunNotFound, "run not found"))?;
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
    let failure = digest.failure.and_then(failure_wire);
    let mut restrictions: Vec<String> = Vec::new();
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
        status,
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

/// 把内核总线事件投影为 stdio 通知帧：返回 `(不可丢弃帧, 可丢弃瞬态帧)`。
/// `run/finished` 始终对所有连接广播（保持旧客户端行为），流式增量只发给订阅匹配的客户端。
pub fn dispatch_bus_event(
    harness: &Harness,
    store: &Arc<Mutex<RunStore>>,
    subscriptions: &Arc<Mutex<Vec<Subscription>>>,
    config: &ConfigStore,
    catalog: &PriceCatalog,
    ev: HarnessEvent,
) -> (Vec<String>, Vec<String>) {
    let mut critical = Vec::new();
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
                critical.push(json!({"jsonrpc":"2.0","method":"run/finished","params":payload.clone()}).to_string());
                let subs = subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                for sub in subs.iter().filter(|s| matches_committed(s, &session_id, Some(&rid), event.seq)) {
                    let params = terminal_event(payload.clone(), sub, event.seq);
                    critical.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                }
                return (critical, transient);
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
                        critical.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                    }
                }
                return (critical, transient);
            }
            let subs = subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let has_match = subs.iter().any(|s| matches_committed(s, &session_id, active_run.as_deref(), event.seq));
            if has_match
                && let Some((base, category, kind)) =
                    session_event_notification(&session_id, &event, active_run.as_deref(), None)
            {
                for sub in subs.iter().filter(|s| matches_committed(s, &session_id, active_run.as_deref(), event.seq)) {
                    let params = with_sub(base.clone(), sub, &category, &kind);
                    critical.push(json!({"jsonrpc":"2.0","method":"session/event","params":params}).to_string());
                }
            }
        }
        HarnessEvent::Live { session_id, event } => {
            let active_run =
                store.lock().unwrap_or_else(std::sync::PoisonError::into_inner).active_run_for(&session_id);
            let subs = subscriptions.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            match event {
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
    (critical, transient)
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
        let t = self
            .harness
            .agent(&session)
            .try_start_user(vec![Part::Text { text: text.into() }])
            .map_err(|_| ServeError::backend(ClientErrorCode::ReadOnly, "session unavailable"))?
            .ok_or_else(|| ServeError::backend(ClientErrorCode::InvalidRequest, "session busy"))?;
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
        subscription_id: Option<String>,
    ) -> BackendResult<SubscribeAck> {
        if session_id.trim().is_empty() {
            return Err(ServeError::invalid_params("session_id required"));
        }
        if session_id == "*" && (after_seq.is_some() || replay_until_seq.is_some()) {
            return Err(ServeError::invalid_params("replay requires a specific session"));
        }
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
                let matching = events[start..end].iter().filter(|event| {
                    run_id.is_none_or(|id| event.run_id.is_some_and(|run| run.to_string() == id))
                        && match &event.kind {
                            EventKind::TurnFinished { .. } => event.run_id.is_some(),
                            EventKind::UserMessage { injected: false, .. }
                            | EventKind::AssistantMessage { usage: Some(_), .. }
                            | EventKind::ToolCall { .. }
                            | EventKind::ToolResult { .. } => true,
                            _ => false,
                        }
                });
                let page = if replay_until_seq.is_some() {
                    matching.take(REPLAY_LIMIT + 1).cloned().collect::<Vec<_>>()
                } else {
                    matching.rev().take(REPLAY_LIMIT + 1).cloned().collect::<Vec<_>>()
                };
                (last_seq, page)
            });
            watermark = WireRevision(last_seq);
            sub.live_after_seq = last_seq.max(after);

            let has_more = page.len() > REPLAY_LIMIT;
            page.truncate(REPLAY_LIMIT);
            if replay_until_seq.is_none() {
                page.reverse();
            }
            if wants_replay {
                window = Some(djg_protocol::client::ReplayWindow {
                    count: page.len(),
                    truncated: has_more && replay_until_seq.is_none(),
                    first_seq: page.first().map(|event| WireRevision(event.seq)),
                    next_after_seq: if has_more && replay_until_seq.is_some() {
                        page.last().map(|event| WireRevision(event.seq))
                    } else {
                        None
                    },
                });
            }
            for event in &page {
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
                    session_event_notification(session_id, event, run.as_deref(), None)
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
}
