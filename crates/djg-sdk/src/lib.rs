//! 轻量 Rust SDK 入口（T04/T05）：
//!
//! 最小默认依赖不包含 `gpui`、`office_oxide`、`djg-computer` 或 `djg-plugins`，
//! 不读取用户配置、不启动 MCP、不发起网络请求。

use std::path::PathBuf;
use std::sync::Arc;

pub mod shipping;
pub mod task;
pub mod task_eval;
pub mod unattended;

pub use djg_core::VerificationGrade;
pub use djg_core::billing::{Money, RequestLedger};
pub use djg_core::evidence::{
    CostSummary, RunDeliveryTotals, RunEvidence, SubtaskEvidence, SubtaskEvidenceSummary, compute_verification_grade,
};
pub use djg_core::evidence::{EvidenceKind, Requirement, RequirementResult, VerifierIdentity};
pub use djg_core::recovery::{RecoveryAction, ToolRecoveryOutcome};
pub use djg_core::restriction::{LimitationKind, RestrictionDetail, RestrictionReason};
pub use djg_core::sandbox::Sandbox;
pub use djg_core::schedule::RunStatus;
pub use djg_core::store::{MemoryStore, SessionStore};
pub use djg_core::task_spec::{
    BudgetSpec, CheckItemFn, CheckItemSpec, CommandCheckSpec, ExpectedFileSpec, ScopeSpec, TaskRunSpec, TaskRunSummary,
    VerificationSpec, evaluate_verification, pure_verification_grade, recommended_verify_timeout,
};
pub use djg_core::tool::ToolFilter;
pub use djg_core::workspace_guard::{WorkspaceConflictPolicy, WorkspaceConflictRecord};
pub use djg_core::{
    AgentDriver, AgentStatus, BusReceiver, ChunkStream, ControlResult, DiagnosticEvent, DiagnosticTracker, Error,
    EventKind, FailureKind, FinishReason, Harness, HarnessBuilder, HarnessEvent, HarnessProfile, Hook, LiveEvent,
    LlmAdapter, LlmError, LlmRequest, Message, ModelInfo, ModelRef, Part, PendingInteraction, PendingToolCall,
    PermissionMode, PolicySource, ProviderConfig, ProviderDirectory, Result, Role, RunAction, RunControl,
    RunDiagnosticSnapshot, RunOwner, RunSnapshot, RunTarget, RuntimeSettings, SandboxMode, SendMode, Session,
    SessionEvent, SessionMeta, SessionPatch, StreamChunk, Tool, ToolCall, ToolCapabilities, ToolContext,
    ToolDescriptor, ToolDisplay, ToolEffect, ToolGate, ToolIdentity, ToolIntent, ToolKind, ToolOutput, ToolSchema,
    Usage,
};
pub use djg_protocol::{ProtocolVersion, VERSION as PROTOCOL_VERSION};
pub use task::RunTaskOptions;
pub use unattended::{
    AcceptanceSpec, DEFAULT_VERIFIER_TIMEOUT, EvidenceIssue, EvidenceRef, SessionRunOptions, ToolReceipt,
    UnattendedReport, VerificationCase, VerificationReport, VerificationStatus, VerifierContext, VerifierOptions,
    recheck_evidence, report_verification_grade,
};

/// 构造最小内存实例（使用 `MemoryStore`，不触碰磁盘配置、MCP 或网络）。
pub fn minimal_builder(rt: tokio::runtime::Handle) -> HarnessBuilder {
    Harness::builder(rt)
}

/// 一次运行结束时的结果摘要（区分正常完成、失败、中断及复读中止）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOutcome {
    pub session_id: String,
    pub run_id: Option<uuid::Uuid>,
    pub status: RunStatus,
    pub message: String,
    pub failure: Option<FailureKind>,
    pub loop_aborted: bool,
}
#[derive(Clone)]
pub struct Client {
    harness: Harness,
}

impl Client {
    pub fn from_harness(harness: Harness) -> Self {
        Self { harness }
    }

    pub fn harness(&self) -> &Harness {
        &self.harness
    }

    pub fn subscribe(&self) -> BusReceiver {
        self.harness.subscribe()
    }

    pub fn new_session(&self, workspace: PathBuf) -> Result<Arc<Session>> {
        self.harness.new_session(workspace)
    }

    pub fn send_text(&self, session_id: &str, text: impl Into<String>, mode: SendMode) -> Result<()> {
        self.harness.send_message(session_id, vec![Part::Text { text: text.into() }], mode)
    }

    pub fn send_message(&self, session_id: &str, parts: Vec<Part>, mode: SendMode) -> Result<()> {
        self.harness.send_message(session_id, parts, mode)
    }

    pub fn run_snapshot(&self, session_id: &str) -> Option<RunSnapshot> {
        self.harness.run_snapshot(session_id)
    }

    pub fn run_diagnostics(&self, root_session_id: &str) -> RunDiagnosticSnapshot {
        self.harness.run_diagnostics(root_session_id)
    }

    pub fn control(&self, target: &RunTarget, action: RunAction) -> ControlResult {
        self.harness.control(target, action).0
    }

    pub fn cancel_run(&self, session_id: &str, run_id: uuid::Uuid) -> ControlResult {
        let revision = self.run_snapshot(session_id).map_or(0, |s| s.revision);
        self.control(
            &RunTarget { root_session_id: session_id.to_owned(), run_id, expected_revision: revision },
            RunAction::Stop,
        )
    }

    /// 复用运行跟踪机制按出队后分配的运行号订阅（`Bus::subscribe_run`），不再订阅全量事件自行过滤；
    /// 同会话排队与跨会话并发运行互不串扰，溢出缺口时回读会话已提交事件兜底终态。
    pub async fn run_text(&self, session_id: &str, text: impl Into<String>) -> Result<RunOutcome> {
        use djg_core::{BusStreamItem, RunEvidence};

        let text = text.into();
        let session = self.harness.session(session_id)?;
        let djg_core::agent::TrackedRun { target, events, finished: _finished } = self
            .harness
            .agent(&session)
            .submit_tracked_user(vec![Part::Text { text: text.clone() }], false)?
            .await
            .map_err(|_| Error::msg("queued message cancelled before start"))?;

        let mut loop_aborted = false;
        let mut edited_files: Vec<String> = Vec::new();
        let mut checkpoints: Vec<String> = Vec::new();
        let mut restrictions: Vec<String> = Vec::new();
        let mut tool_calls = 0u64;
        let mut write_calls = 0u64;
        let mut request_count = 0u64;
        let mut usage = djg_core::Usage::default();
        let mut cost: Option<CostSummary> = None;
        let model_fallback = session.meta().model;
        let mut last_seq = 0u64;
        let mut seen = std::collections::HashSet::new();
        let started_at_ms =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;

        loop {
            let item = match events.next_item().await {
                Ok(item) => item,
                Err(_) => {
                    if let Some(done) = find_finished_in_session(&session, target.run_id, loop_aborted) {
                        return Ok(done);
                    }
                    return Err(Error::msg("event bus closed before run finished"));
                }
            };
            let batch: Vec<djg_core::SessionEvent> = match item {
                BusStreamItem::Gap(_) => session
                    .events()
                    .into_iter()
                    .filter(|e| e.run_id == Some(target.run_id) && !seen.contains(&e.seq))
                    .collect(),
                BusStreamItem::Event(HarnessEvent::Session { session_id: sid, event })
                    if sid == session_id && event.run_id == Some(target.run_id) =>
                {
                    vec![(*event).clone()]
                }
                _ => continue,
            };
            for ev in batch {
                if !seen.insert(ev.seq) {
                    continue;
                }
                last_seq = last_seq.max(ev.seq);
                match &ev.kind {
                    EventKind::AssistantMessage { finish, usage: u, model, .. } => {
                        request_count += 1;
                        if *finish == FinishReason::LoopAborted {
                            loop_aborted = true;
                        }
                        if let Some(u) = u {
                            usage.add(u);
                            if let Some(m) = model.as_ref().or(model_fallback.as_ref())
                                && let Some(money) = self.harness.estimate_usage_cost(m, u)
                            {
                                djg_core::evidence::accumulate_cost(&mut cost, money);
                            }
                        }
                    }
                    EventKind::ToolCall { .. } => tool_calls += 1,
                    EventKind::ToolResult { name, content, is_error, display, .. } => {
                        if *is_error {
                            restrictions.push(format!("{name}: {content}"));
                        } else if let Some(ToolDisplay::Diff { path, checkpoint, .. }) = display {
                            write_calls += 1;
                            edited_files.retain(|p| p != path);
                            edited_files.push(path.clone());
                            if let Some(cp) = checkpoint {
                                checkpoints.retain(|c| c != cp);
                                checkpoints.push(cp.clone());
                            }
                        } else if matches!(name.as_str(), "edit" | "write") {
                            write_calls += 1;
                        }
                    }
                    EventKind::TurnFinished { status, message, failure } => {
                        let done = RunOutcome {
                            session_id: session_id.to_owned(),
                            run_id: ev.run_id,
                            status: *status,
                            message: message.clone(),
                            failure: *failure,
                            loop_aborted,
                        };
                        drop(events);
                        let (prompt_sha256, prompt_chars, prompt_excerpt) = RunEvidence::prompt_fingerprint(&text);
                        let workspace_conflicts =
                            djg_core::WorkspaceWriteTracker::global().conflicts_for_run(session_id, target.run_id);
                        let needs_review = workspace_conflicts.iter().any(|c| !c.blocked);
                        let subtasks = self.harness.collect_subtask_evidence(session_id, target.run_id);
                        let totals_with_subtasks = djg_core::RunDeliveryTotals::compute(
                            &edited_files,
                            &checkpoints,
                            &usage,
                            cost.as_ref(),
                            tool_calls,
                            write_calls,
                            request_count,
                            &subtasks,
                        );
                        let evidence = RunEvidence {
                            session_id: session_id.to_owned(),
                            run_id: target.run_id,
                            workspace: session.meta().workspace.clone(),
                            prompt_sha256,
                            prompt_chars,
                            prompt_excerpt,
                            status: *status,
                            failure: *failure,
                            termination_reason: message.clone(),
                            loop_aborted,
                            edited_files,
                            checkpoints,
                            usage,
                            cost,
                            request_count,
                            tool_calls,
                            write_calls,
                            restrictions,
                            subtasks,
                            totals_with_subtasks,
                            workspace_conflicts,
                            needs_review,
                            started_at_ms,
                            finished_at_ms: ev.ts.timestamp_millis(),
                            last_event_seq: last_seq,
                            ..RunEvidence::default()
                        };
                        let _ = self.harness.save_run_evidence(&evidence);
                        return Ok(done);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn find_finished_in_session(
    session: &djg_core::Session,
    run_id: uuid::Uuid,
    mut loop_aborted: bool,
) -> Option<RunOutcome> {
    for ev in session.events() {
        if ev.run_id != Some(run_id) {
            continue;
        }
        match &ev.kind {
            EventKind::AssistantMessage { finish: FinishReason::LoopAborted, .. } => loop_aborted = true,
            EventKind::TurnFinished { status, message, failure } => {
                return Some(RunOutcome {
                    session_id: session.id.clone(),
                    run_id: ev.run_id,
                    status: *status,
                    message: message.clone(),
                    failure: *failure,
                    loop_aborted,
                });
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::store::MemoryStore;

    #[derive(Clone)]
    struct ScriptedAdapter;

    #[async_trait::async_trait]
    impl LlmAdapter for ScriptedAdapter {
        fn protocol(&self) -> &str {
            "scripted"
        }

        async fn list_models(&self, _: &ProviderConfig) -> std::result::Result<Vec<ModelInfo>, LlmError> {
            Ok(vec![ModelInfo {
                id: "mock".into(),
                name: Some("Mock".into()),
                context_window: Some(32_768),
                max_output_tokens: Some(1024),
                listed_max_output_tokens: None,
                reasoning: false,
                images: false,
                tools: true,
                reasoning_efforts: Vec::new(),
                input_price_per_m: None,
                output_price_per_m: None,
            }])
        }

        async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            let hold = request.messages.last().is_some_and(|m| m.text() == "hold");
            let s = async_stream::stream! {
                if hold {
                    yield Ok(StreamChunk::Text("waiting".into()));
                    std::future::pending::<()>().await;
                }
                yield Ok(StreamChunk::Text("ok from scripted model".into()));
                yield Ok(StreamChunk::Finish(FinishReason::Stop));
            };
            Ok(Box::pin(s))
        }
    }

    #[tokio::test]
    async fn minimal_sdk_opens_idle_session_offline() {
        let rt = tokio::runtime::Handle::current();
        let mut b = minimal_builder(rt).store(Arc::new(MemoryStore::default()));
        b.adapter(Arc::new(ScriptedAdapter));
        let harness = b.build();
        let client = Client::from_harness(harness);
        let rx = client.subscribe();
        let session = client.new_session(std::env::temp_dir()).expect("new session");
        let sid = session.meta().id;
        assert!(client.run_snapshot(&sid).is_none());
        let snap = client.run_diagnostics(&sid);
        assert_eq!(snap.root_session_id, sid);
        assert_eq!(snap.phase, djg_core::MonitorPhase::Idle);
        drop(rx);
    }

    struct EchoProviders;

    impl ProviderDirectory for EchoProviders {
        fn providers(&self) -> Vec<ProviderConfig> {
            vec![ProviderConfig {
                id: "mock".into(),
                name: "Mock".into(),
                protocol: "scripted".into(),
                base_url: "http://127.0.0.1".into(),
                api_key: None,
                api_key_env: None,
                headers: Default::default(),
                model_headers: Default::default(),
                keys: Vec::new(),
                models: vec![ModelInfo {
                    id: "m".into(),
                    name: Some("M".into()),
                    context_window: Some(32_768),
                    max_output_tokens: Some(1024),
                    listed_max_output_tokens: None,
                    reasoning: false,
                    images: false,
                    tools: false,
                    reasoning_efforts: Vec::new(),
                    input_price_per_m: None,
                    output_price_per_m: None,
                }],
                local: true,
                quirks: Default::default(),
            }]
        }
    }

    fn scripted_client() -> Client {
        let rt = tokio::runtime::Handle::current();
        let mut b = minimal_builder(rt).store(Arc::new(MemoryStore::default())).providers(Arc::new(EchoProviders));
        b.adapter(Arc::new(ScriptedAdapter));
        Client::from_harness(b.build())
    }

    #[tokio::test]
    async fn same_session_queue_binds_each_outcome_to_its_own_turn() {
        let client = scripted_client();
        let session = client.new_session(std::env::temp_dir()).unwrap();
        client
            .harness()
            .update_session(
                &session.id,
                djg_core::SessionPatch { model: Some(ModelRef::new("mock", "m")), ..Default::default() },
            )
            .unwrap();
        let (first, second) = tokio::join!(client.run_text(&session.id, "one"), client.run_text(&session.id, "two"));
        let ids = [first.unwrap().run_id.unwrap(), second.unwrap().run_id.unwrap()];
        assert_ne!(ids[0], ids[1]);
        let finished: Vec<_> = session
            .events()
            .iter()
            .filter(|e| matches!(e.kind, EventKind::TurnFinished { .. }))
            .map(|e| e.run_id.unwrap())
            .collect();
        assert_eq!(finished, ids);
        let h = client.harness();
        let current = client.run_diagnostics(&session.id);
        assert_eq!(current.run_id, Some(ids[1]));
        assert_eq!(current.step_index, 1);
        let third = h.agent(&session).try_start_user(vec![Part::Text { text: "three".into() }]).unwrap().unwrap();
        let old = h.diagnostics_for_run(&session.id, Some(ids[0]), None);
        let old_again = h.diagnostics_for_run(&session.id, Some(ids[0]), None);
        assert_eq!(old.source, djg_core::DataSource::HistoryOnly);
        assert_eq!(old.phase, djg_core::MonitorPhase::Done);
        assert_eq!(old.control, None);
        assert!(old.waiting.is_empty());
        assert_eq!(old.last_progress_at_ms, old_again.last_progress_at_ms);
        assert_eq!(
            old.last_progress_at_ms,
            session
                .events()
                .iter()
                .find(|e| e.run_id == Some(ids[0]) && matches!(e.kind, EventKind::TurnFinished { .. }))
                .map(|e| e.ts.timestamp_millis())
        );
        assert_eq!(old.activities.len(), 1);
        assert_eq!(old.activities[0].run_id, Some(ids[0]));
        assert_eq!(old.redacted_summary().activities.len(), 1);
        assert_eq!(h.run_diagnostics(&session.id).run_id, Some(third.run_id));
        h.agent(&session).wait_idle().await;
    }

    #[tokio::test]
    async fn cancelled_queue_item_does_not_receive_the_active_turn() {
        let client = scripted_client();
        let session = client.new_session(std::env::temp_dir()).unwrap();
        let agent = client.harness().agent(&session);
        let first = agent.try_start_user(vec![Part::Text { text: "one".into() }]).unwrap().unwrap();
        let queued = agent.submit_user(vec![Part::Text { text: "two".into() }]).unwrap();
        let id = agent.queued_messages()[0].id;
        agent.cancel_queued(id).unwrap();
        assert!(queued.await.is_err());
        assert_eq!(client.cancel_run(&session.id, first.run_id), ControlResult::Accepted);
        agent.wait_idle().await;
        let next = client.run_text(&session.id, "next").await.unwrap();
        assert_ne!(next.run_id, Some(first.run_id));
    }

    #[tokio::test]
    async fn cancellation_during_stream_does_not_affect_next_turn() {
        let client = scripted_client();
        let session = client.new_session(std::env::temp_dir()).unwrap();
        let rx = client.subscribe();
        let cancel = async {
            while let Ok(ev) = rx.recv().await {
                if matches!(ev, HarnessEvent::Live { event: LiveEvent::TextDelta(_), .. }) {
                    let target = client.run_snapshot(&session.id).unwrap();
                    assert_eq!(client.cancel_run(&session.id, target.run_id), ControlResult::Accepted);
                    return target.run_id;
                }
            }
            panic!("missing model stream")
        };
        let (out, id) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(client.run_text(&session.id, "hold"), cancel)
        })
        .await
        .unwrap();
        let out = out.unwrap();
        assert_eq!(out.run_id, Some(id));
        assert_eq!(out.status, RunStatus::Interrupted);
        assert_eq!(client.run_text(&session.id, "next").await.unwrap().status, RunStatus::Done);
    }

    #[tokio::test]
    async fn queue_reorder_keeps_each_start_receiver() {
        let client = scripted_client();
        let session = client.new_session(std::env::temp_dir()).unwrap();
        let agent = client.harness().agent(&session);
        agent.try_start_user(vec![Part::text("first")]).unwrap().unwrap();
        let a = agent.submit_user(vec![Part::text("a")]).unwrap();
        let b = agent.submit_user(vec![Part::text("b")]).unwrap();
        let queue = agent.queued_messages();
        agent.reorder_queued(queue[1].id, queue[0].id).unwrap();
        agent.wait_idle().await;
        let actual: Vec<_> = session
            .events()
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::UserMessage { queued_id: Some(id), .. } => Some((*id, e.run_id.unwrap())),
                _ => None,
            })
            .collect();
        assert_eq!(actual, [(queue[1].id, b.await.unwrap().run_id), (queue[0].id, a.await.unwrap().run_id)]);
    }

    #[tokio::test]
    async fn concurrent_sessions_receive_isolated_outcomes() {
        let client = scripted_client();
        let s1 = client.new_session(std::env::temp_dir()).expect("s1").meta().id;
        let s2 = client.new_session(std::env::temp_dir()).expect("s2").meta().id;
        client
            .harness()
            .update_session(
                &s1,
                djg_core::SessionPatch { model: Some(ModelRef::new("mock", "m")), ..Default::default() },
            )
            .expect("m1");
        client
            .harness()
            .update_session(
                &s2,
                djg_core::SessionPatch { model: Some(ModelRef::new("mock", "m")), ..Default::default() },
            )
            .expect("m2");

        let (r1, r2) = tokio::join!(client.run_text(&s1, "one"), client.run_text(&s2, "two"));
        let r1 = r1.expect("r1 ok");
        let r2 = r2.expect("r2 ok");
        assert_eq!(r1.session_id, s1);
        assert_eq!(r2.session_id, s2);
        assert_eq!(r1.status, RunStatus::Done);
        assert_eq!(r2.status, RunStatus::Done);
        assert!(!r1.loop_aborted && !r2.loop_aborted);
    }

    struct MiniRead;
    struct MiniEdit;

    #[async_trait::async_trait]
    impl Tool for MiniRead {
        fn name(&self) -> &str {
            "read"
        }
        fn description(&self) -> String {
            "read file".into()
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]})
        }
        fn kind(&self) -> ToolKind {
            ToolKind::Read
        }
        async fn execute(&self, args: serde_json::Value, cx: ToolContext) -> ToolOutput {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or_default();
            match std::fs::read_to_string(cx.workspace.join(rel)) {
                Ok(text) => ToolOutput::ok(text),
                Err(e) => ToolOutput::err(e.to_string()),
            }
        }
    }

    #[async_trait::async_trait]
    impl Tool for MiniEdit {
        fn name(&self) -> &str {
            "edit"
        }
        fn description(&self) -> String {
            "edit file".into()
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_string": {"type": "string"},
                    "new_string": {"type": "string"}
                },
                "required": ["path", "old_string", "new_string"]
            })
        }
        fn kind(&self) -> ToolKind {
            ToolKind::Edit
        }
        async fn execute(&self, args: serde_json::Value, cx: ToolContext) -> ToolOutput {
            let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or_default();
            let old = args.get("old_string").and_then(|v| v.as_str()).unwrap_or_default();
            let new = args.get("new_string").and_then(|v| v.as_str()).unwrap_or_default();
            let path = cx.workspace.join(rel);
            let Ok(content) = std::fs::read_to_string(&path) else {
                return ToolOutput::err("cannot read");
            };
            if !content.contains(old) {
                return ToolOutput::err("old_string not found");
            }
            let updated = content.replacen(old, new, 1);
            if let Err(e) = std::fs::write(&path, &updated) {
                return ToolOutput::err(e.to_string());
            }
            ToolOutput::ok("edited").display(ToolDisplay::Diff {
                path: rel.into(),
                diff: format!("-{old}\n+{new}"),
                added: 1,
                removed: 1,
                checkpoint: Some("mem-cp-1".into()),
                unprotected: None,
            })
        }
    }

    fn shipping_client(model: Arc<shipping::ScriptedModel>) -> Client {
        let rt = tokio::runtime::Handle::current();
        let mut b =
            minimal_builder(rt).store(Arc::new(MemoryStore::default())).providers(model.clone()).settings(|| {
                RuntimeSettings {
                    default_model: Some(ModelRef::new(shipping::PROVIDER_ID, shipping::MODEL_ID)),
                    auto_title: false,
                    max_retries: 0,
                    ..Default::default()
                }
            });
        b.adapter(model);
        b.tool(Arc::new(MiniRead)).tool(Arc::new(MiniEdit));
        Client::from_harness(b.build())
    }

    #[tokio::test]
    async fn repetition_loop_aborts_with_protocol_failure() {
        let model = shipping::ScriptedModel::new(shipping::ScriptBehavior::RepeatLoop);
        let client = shipping_client(model);
        let session = client.new_session(std::env::temp_dir()).unwrap();
        let outcome = client.run_text(&session.id, "repeat").await.unwrap();
        assert!(outcome.loop_aborted);
        assert_eq!(outcome.status, RunStatus::Failed);
        assert_eq!(outcome.failure, Some(FailureKind::Protocol));
        assert_eq!(client.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn subscriptions_are_released_after_runs_and_drops() {
        let model = shipping::ScriptedModel::new(shipping::ScriptBehavior::FixShipping);
        let client = shipping_client(model);
        assert_eq!(client.subscriber_count(), 0);
        for _ in 0..5 {
            let rx = client.subscribe();
            assert_eq!(client.subscriber_count(), 1);
            drop(rx);
            assert_eq!(client.subscriber_count(), 0);
        }
        let proj = shipping::ShippingProject::new().unwrap();
        let session = client.new_session(proj.workspace().to_path_buf()).unwrap();
        let report = client.run_unattended(&session.id, "fix shipping").await.unwrap();
        assert_eq!(report.outcome.status, RunStatus::Done);
        assert_eq!(client.subscriber_count(), 0);

        let hold_gate = shipping::WaitGate::new();
        let hold_model = shipping::ScriptedModel::new(shipping::ScriptBehavior::HoldOnly).with_gate(hold_gate.clone());
        let hold_client = shipping_client(hold_model);
        let hs = hold_client.new_session(std::env::temp_dir()).unwrap();
        let cancel = async {
            hold_gate.wait_entered().await;
            let snap = hold_client.run_snapshot(&hs.id).unwrap();
            assert_eq!(hold_client.cancel_run(&hs.id, snap.run_id), ControlResult::Accepted);
        };
        let (res, _) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(hold_client.run_unattended(&hs.id, "hold"), cancel)
        })
        .await
        .unwrap();
        assert_eq!(res.unwrap().outcome.status, RunStatus::Interrupted);
        assert_eq!(hold_client.subscriber_count(), 0);
    }

    #[tokio::test]
    async fn stale_run_cannot_interrupt_active_run() {
        let gate = shipping::WaitGate::new();
        struct TwoTurnAdapter {
            calls: std::sync::atomic::AtomicUsize,
            g2: shipping::WaitGate,
        }
        #[async_trait::async_trait]
        impl LlmAdapter for TwoTurnAdapter {
            fn protocol(&self) -> &str {
                shipping::PROTOCOL
            }
            async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    Ok(Box::pin(futures::stream::iter([
                        Ok(StreamChunk::Text("first done".into())),
                        Ok(StreamChunk::Finish(FinishReason::Stop)),
                    ])))
                } else {
                    let g2 = self.g2.clone();
                    let s = futures::stream::once(async move {
                        g2.enter_and_wait().await;
                        futures::stream::iter([
                            Ok(StreamChunk::Text("second done".into())),
                            Ok(StreamChunk::Finish(FinishReason::Stop)),
                        ])
                    });
                    Ok(Box::pin(futures::StreamExt::flatten(s)))
                }
            }
        }
        let provider_dir = shipping::ScriptedModel::new(shipping::ScriptBehavior::HoldOnly);
        let mut b = minimal_builder(tokio::runtime::Handle::current())
            .store(Arc::new(MemoryStore::default()))
            .providers(provider_dir)
            .settings(|| RuntimeSettings {
                default_model: Some(ModelRef::new(shipping::PROVIDER_ID, shipping::MODEL_ID)),
                auto_title: false,
                max_retries: 0,
                ..Default::default()
            });
        b.adapter(Arc::new(TwoTurnAdapter { calls: std::sync::atomic::AtomicUsize::new(0), g2: gate.clone() }));
        let client = Client::from_harness(b.build());
        let session = client.new_session(std::env::temp_dir()).unwrap();
        let first = client.run_text(&session.id, "first").await.unwrap();
        let old_run_id = first.run_id.unwrap();
        assert_eq!(first.status, RunStatus::Done);

        let try_stale_cancel = async {
            gate.wait_entered().await;
            let active = client.run_snapshot(&session.id).unwrap();
            assert_ne!(active.run_id, old_run_id);
            let res = client.cancel_run(&session.id, old_run_id);
            // 宿主以 run_id 不匹配返回 AlreadyDone，旧运行号无法取消当前活跃运行。
            assert_eq!(res, ControlResult::AlreadyDone);
            gate.release();
            active.run_id
        };
        let (second, active_id) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(client.run_text(&session.id, "second"), try_stale_cancel)
        })
        .await
        .unwrap();
        let second = second.unwrap();
        assert_eq!(second.run_id, Some(active_id));
        assert_eq!(second.status, RunStatus::Done);
    }

    #[tokio::test]
    async fn shipping_fixture_runs_three_times_and_catches_false_claim() {
        let mut digests = Vec::new();
        for _ in 0..3 {
            let proj = shipping::ShippingProject::new().unwrap();
            let model = shipping::ScriptedModel::new(shipping::ScriptBehavior::FixShipping);
            let client = shipping_client(model);
            let session = client.new_session(proj.workspace().to_path_buf()).unwrap();
            let report = client
                .run_unattended_and_verify(&session.id, "Fix free shipping at 50", |_| proj.verify_host())
                .await
                .unwrap();
            assert_eq!(report.approval_events, 0);
            assert_eq!(report.question_events, 0);
            assert_eq!(report.outcome.status, RunStatus::Done);
            assert_eq!(report.write_calls, 1);
            assert_eq!(report.verification.status, VerificationStatus::Passed);
            digests.push(proj.file_digest(&proj.shipping_path()).unwrap());
            assert_eq!(proj.file_digest(&proj.verifier_path()).unwrap(), proj.verifier_digest());
        }
        assert!(digests.windows(2).all(|w| w[0] == w[1]));

        let proj = shipping::ShippingProject::new().unwrap();
        let model = shipping::ScriptedModel::new(shipping::ScriptBehavior::FalseClaimNoEdit);
        let client = shipping_client(model);
        let session = client.new_session(proj.workspace().to_path_buf()).unwrap();
        let report = client
            .run_unattended_and_verify(&session.id, "Fix free shipping at 50", |_| proj.verify_host())
            .await
            .unwrap();
        assert_eq!(report.outcome.status, RunStatus::Done);
        assert_eq!(report.write_calls, 0);
        assert_eq!(report.verification.status, VerificationStatus::Failed);
        assert!(report.verification.cases.iter().any(|c| c.name == "total_50" && !c.passed));
    }
}
