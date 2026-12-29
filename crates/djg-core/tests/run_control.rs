//! 对运行下指令的契约：只影响指定的那一次运行，版本过期、已结束、别的会话都不被误伤。
use async_trait::async_trait;
use djg_core::store::MemoryStore;
use djg_core::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// 每次请求都要等测试放行：测试能精确停在「请求已发出」「下一步还没开始」这些点上。
struct Gated {
    gate: Semaphore,
    started: AtomicUsize,
    /// 前几次请求回复工具调用，之后回复文本。
    tool_steps: usize,
}
impl ProviderDirectory for Gated {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(
                json!({"id":"test","name":"test","protocol":"local","base_url":"local","models":[{"id":"test"}]}),
            )
            .unwrap(),
        ]
    }
}
#[async_trait]
impl LlmAdapter for Gated {
    fn protocol(&self) -> &str {
        "local"
    }
    async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        let n = self.started.fetch_add(1, Ordering::SeqCst) + 1;
        self.gate.acquire().await.unwrap().forget();
        let chunks = if n <= self.tool_steps {
            vec![
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some(format!("call{n}")),
                    name: Some("sample".into()),
                    arguments: json!({"path":"sample"}).to_string(),
                },
                StreamChunk::Finish(FinishReason::ToolCalls),
            ]
        } else {
            vec![StreamChunk::Text(format!("output{n}")), StreamChunk::Finish(FinishReason::Stop)]
        };
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

struct Sample;
#[async_trait]
impl Tool for Sample {
    fn name(&self) -> &str {
        "sample"
    }
    fn description(&self) -> String {
        "sample".into()
    }
    fn parameters(&self) -> Value {
        json!({"required":["path"]})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("x")
    }
}

fn setup(tool_steps: usize) -> (Harness, Arc<Gated>) {
    let model = Arc::new(Gated { gate: Semaphore::new(0), started: AtomicUsize::new(0), tool_steps });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(|| RuntimeSettings { auto_title: false, max_retries: 0, ..Default::default() });
    builder.adapter(model.clone()).tool(Arc::new(Sample));
    (builder.build(), model)
}

fn send(h: &Harness, session: &Arc<Session>, text: &str) {
    h.send_message(&session.id, vec![Part::text(text)], SendMode::Queue).unwrap();
}

async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !ready() {
        assert!(tokio::time::Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn idle(h: &Harness, session: &Arc<Session>) {
    tokio::time::timeout(Duration::from_secs(5), h.agent(session).wait_idle()).await.unwrap();
}

fn target(h: &Harness, session: &Arc<Session>) -> RunTarget {
    let snapshot = h.run_snapshot(&session.id).expect("running");
    RunTarget { root_session_id: session.id.clone(), run_id: snapshot.run_id, expected_revision: snapshot.revision }
}

#[tokio::test]
async fn 暂停停在下一次请求之前且旧版本的继续被拒绝() {
    let (h, model) = setup(1);
    let session = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &session, "go");
    wait_until("first request sent", || model.started.load(Ordering::SeqCst) == 1).await;

    let first = target(&h, &session);
    assert_eq!(h.control(&first, RunAction::Pause).0, ControlResult::Accepted);
    // 已经发出的请求照常做完，暂停只拦下一次派发。
    model.gate.add_permits(1);
    wait_until("reached the pause point", || {
        h.run_snapshot(&session.id).is_some_and(|s| s.control == RunControl::Paused)
    })
    .await;
    assert_eq!(model.started.load(Ordering::SeqCst), 1, "no new request may start while paused");

    // 暂停之前看到的版本已经过期：旧页面上的「继续」不能生效。
    assert_eq!(h.control(&first, RunAction::Resume).0, ControlResult::Stale);
    assert_eq!(h.run_snapshot(&session.id).unwrap().control, RunControl::Paused);

    let fresh = target(&h, &session);
    assert_eq!(h.control(&fresh, RunAction::Resume).0, ControlResult::Accepted);
    model.gate.add_permits(1);
    idle(&h, &session).await;
    assert_eq!(model.started.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn 停止本次保留排队消息并暂停队列_清空时消息交还给界面() {
    for clear in [false, true] {
        let (h, model) = setup(0);
        let session = h.new_session(std::env::temp_dir()).unwrap();
        send(&h, &session, "first");
        wait_until("first request sent", || model.started.load(Ordering::SeqCst) == 1).await;
        send(&h, &session, "second");
        assert_eq!(h.queued_messages(&session.id).len(), 1);

        let t = target(&h, &session);
        let action = if clear { RunAction::StopAndClear } else { RunAction::Stop };
        let (result, dropped) = h.control(&t, action);
        assert_eq!(result, ControlResult::Accepted);
        // 连点第二次不再产生新效果。
        assert_eq!(h.control(&t, action).0, ControlResult::AlreadyDone);
        idle(&h, &session).await;

        assert_eq!(model.started.load(Ordering::SeqCst), 1, "queued messages must not start on their own after a stop");
        if clear {
            assert_eq!(dropped.len(), 1, "cleared messages must be handed back to be restored into the draft");
            assert!(h.queued_messages(&session.id).is_empty());
            assert!(!h.queue_paused(&session.id));
        } else {
            assert!(dropped.is_empty());
            assert_eq!(h.queued_messages(&session.id).len(), 1, "stopping only this run keeps the queued messages");
            assert!(h.queue_paused(&session.id), "kept messages must not start without the user confirming");
        }
    }
}

#[tokio::test]
async fn 停止永远有效而编号不符或已结束时报已完成() {
    let (h, model) = setup(1);
    let session = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &session, "go");
    wait_until("first request sent", || model.started.load(Ordering::SeqCst) == 1).await;
    let old = target(&h, &session);

    // 别的运行编号：不影响这一次。
    let wrong = RunTarget { run_id: uuid::Uuid::now_v7(), ..old.clone() };
    assert_eq!(h.control(&wrong, RunAction::Stop).0, ControlResult::AlreadyDone);
    assert_eq!(h.run_snapshot(&session.id).unwrap().control, RunControl::Running);

    // 版本过期的停止仍然有效：停止是安全方向，不应该让用户反复刷新才能停。
    h.control(&old, RunAction::Pause);
    let stale_stop = RunTarget { expected_revision: old.expected_revision, ..old.clone() };
    assert_eq!(h.control(&stale_stop, RunAction::Stop).0, ControlResult::Accepted);
    idle(&h, &session).await;

    // 已结束的运行：任何指令都是已完成，不会误伤之后的新运行。
    assert!(h.run_snapshot(&session.id).is_none() || h.agent_status(&session.id) == AgentStatus::Idle);
    assert_eq!(h.control(&old, RunAction::Stop).0, ControlResult::AlreadyDone);
}

#[tokio::test]
async fn 停止只影响目标会话() {
    let (h, model) = setup(0);
    let a = h.new_session(std::env::temp_dir()).unwrap();
    let b = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &a, "a");
    send(&h, &b, "b");
    wait_until("both requests sent", || model.started.load(Ordering::SeqCst) == 2).await;

    let ta = target(&h, &a);
    assert_eq!(h.control(&ta, RunAction::Stop).0, ControlResult::Accepted);
    idle(&h, &a).await;
    assert_eq!(
        h.run_snapshot(&b.id).unwrap().control,
        RunControl::Running,
        "the session that was not targeted keeps running"
    );

    model.gate.add_permits(1);
    idle(&h, &b).await;
    let finished = b.events().iter().any(|e| matches!(e.kind, EventKind::TurnFinished { .. }));
    assert!(finished);
}

#[tokio::test]
async fn 权限变化使旧的暂停指令过期() {
    let (h, model) = setup(0);
    let session = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &session, "go");
    wait_until("first request sent", || model.started.load(Ordering::SeqCst) == 1).await;
    let seen = target(&h, &session);

    h.update_session(&session.id, SessionPatch { permission_mode: Some(PermissionMode::Plan), ..Default::default() })
        .unwrap();
    assert_eq!(h.control(&seen, RunAction::Pause).0, ControlResult::Stale);
    assert_eq!(h.run_snapshot(&session.id).unwrap().control, RunControl::Running);

    let fresh = target(&h, &session);
    assert_ne!(fresh.expected_revision, seen.expected_revision);
    assert_eq!(h.control(&fresh, RunAction::Pause).0, ControlResult::Accepted);
    model.gate.add_permits(1);
    idle(&h, &session).await;
}

#[tokio::test]
async fn 队列暂停与恢复只动队列不动当前运行() {
    let (h, model) = setup(0);
    let session = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &session, "first");
    wait_until("first request sent", || model.started.load(Ordering::SeqCst) == 1).await;
    send(&h, &session, "second");

    let t = target(&h, &session);
    assert_eq!(h.control(&t, RunAction::PauseQueue).0, ControlResult::Accepted);
    assert_eq!(h.control(&t, RunAction::PauseQueue).0, ControlResult::AlreadyDone);
    assert!(h.queue_paused(&session.id));
    assert_eq!(h.run_snapshot(&session.id).unwrap().control, RunControl::Running);

    model.gate.add_permits(1);
    idle(&h, &session).await;
    assert_eq!(
        model.started.load(Ordering::SeqCst),
        1,
        "a paused queue must not continue after the first message finishes"
    );

    assert_eq!(h.control(&t, RunAction::ResumeQueue).0, ControlResult::Accepted);
    wait_until("second message started", || model.started.load(Ordering::SeqCst) == 2).await;
    model.gate.add_permits(1);
    idle(&h, &session).await;
}

fn approval(session: &Session, call_id: &str, revision: u64) -> ApprovalRequest {
    ApprovalRequest {
        id: format!("approval-{call_id}"),
        session_id: session.id.clone(),
        root_session_id: session.id.clone(),
        call_id: call_id.into(),
        tool: "bash".into(),
        tool_kind: ToolKind::Execute,
        summary: "run".into(),
        detail: None,
        paths: Vec::new(),
        reason: "test".into(),
        risk: Risk::Normal,
        scope_label: None,
        policy_revision: revision,
        args_digest: "digest".into(),
        restore: None,
    }
}

fn guard_of(req: &ApprovalRequest) -> InteractionGuard {
    InteractionGuard {
        interaction_id: req.id.clone(),
        call_id: req.call_id.clone(),
        root_session_id: req.root_session_id.clone(),
        tool: req.tool.clone(),
        args_digest: req.args_digest.clone(),
        policy_revision: req.policy_revision,
    }
}

#[tokio::test]
async fn 审批绑定身份与权限版本_允许前核对_拒绝永远可用() {
    let (h, _) = setup(0);
    let session = h.new_session(std::env::temp_dir()).unwrap();
    let revision = h.policy_revision(&session.id);
    let req = approval(&session, "call-1", revision);
    let guard = guard_of(&req);

    let cancel = CancellationToken::new();
    let pending = tokio::spawn({
        let (h, req) = (h.clone(), req.clone());
        async move { h.interactions().request_approval(req, &cancel, || true).await }
    });
    wait_until("approval registered", || !h.pending_interactions(&session.id).is_empty()).await;

    // 看到的不是引擎里这一条（调用编号不同、参数变了）：不放行，也不消耗这条审批。
    let other_call = InteractionGuard { call_id: "call-2".into(), ..guard.clone() };
    assert_eq!(
        h.resolve_approval_checked(&other_call, ApprovalDecision::Allow(AllowScope::Once)),
        ControlResult::Stale
    );
    let other_args = InteractionGuard { args_digest: "changed".into(), ..guard.clone() };
    assert_eq!(
        h.resolve_approval_checked(&other_args, ApprovalDecision::Allow(AllowScope::Once)),
        ControlResult::Stale
    );
    assert_eq!(h.pending_interactions(&session.id).len(), 1);

    // 权限变了（本例切到规划模式）：旧版本上的「允许」作废。
    h.update_session(&session.id, SessionPatch { permission_mode: Some(PermissionMode::Plan), ..Default::default() })
        .unwrap();
    // 切模式本身会结束待审批（按拒绝）；这里直接验证版本不一致时的结果。
    let result = h.resolve_approval_checked(&guard, ApprovalDecision::Allow(AllowScope::Once));
    assert!(matches!(result, ControlResult::Stale | ControlResult::AlreadyDone), "{result:?}");
    let decision = tokio::time::timeout(Duration::from_secs(2), pending).await.unwrap().unwrap();
    assert!(matches!(decision, ApprovalDecision::Deny { .. } | ApprovalDecision::Recheck), "{decision:?}");

    // 已经处理过的审批再点一次：已完成，没有任何效果。
    assert_eq!(
        h.resolve_approval_checked(&guard, ApprovalDecision::Deny { feedback: None }),
        ControlResult::AlreadyDone
    );
}

#[tokio::test]
async fn 停止本次会结束该会话待处理的审批() {
    let (h, model) = setup(0);
    let session = h.new_session(std::env::temp_dir()).unwrap();
    let other = h.new_session(std::env::temp_dir()).unwrap();
    send(&h, &session, "go");
    wait_until("request sent", || model.started.load(Ordering::SeqCst) == 1).await;

    let revision = h.policy_revision(&session.id);
    let mine = approval(&session, "mine", revision);
    let theirs = approval(&other, "theirs", h.policy_revision(&other.id));
    let cancel = CancellationToken::new();
    let waiting = |req: ApprovalRequest| {
        let (h, cancel) = (h.clone(), cancel.clone());
        tokio::spawn(async move { h.interactions().request_approval(req, &cancel, || true).await })
    };
    let mine_task = waiting(mine);
    let theirs_task = waiting(theirs);
    wait_until("both approvals registered", || {
        !h.pending_interactions(&session.id).is_empty() && !h.pending_interactions(&other.id).is_empty()
    })
    .await;

    assert_eq!(h.control(&target(&h, &session), RunAction::Stop).0, ControlResult::Accepted);
    let decision = tokio::time::timeout(Duration::from_secs(2), mine_task).await.unwrap().unwrap();
    assert!(matches!(decision, ApprovalDecision::Deny { .. }));
    assert_eq!(h.pending_interactions(&other.id).len(), 1, "approvals of other sessions are unaffected");
    cancel.cancel();
    let _ = theirs_task.await;
    idle(&h, &session).await;
}
