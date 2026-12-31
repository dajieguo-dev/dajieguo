use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use djg_core::interaction::{ApprovalRequest, QuestionRequest, Risk};
use djg_sdk::shipping::{MODEL_ID, PROVIDER_ID, ScriptBehavior, ScriptedModel, ShippingProject};
use djg_sdk::{
    Client, EventKind, HarnessEvent, LiveEvent, PermissionMode, RunStatus, RuntimeSettings, Session, SessionPatch,
    Tool, ToolContext, ToolKind, ToolOutput, minimal_builder,
};
use serde_json::{Value, json};

struct MiniRead;

#[async_trait::async_trait]
impl Tool for MiniRead {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> String {
        "read file".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let path = args.get("path").and_then(Value::as_str).unwrap_or_default();
        match std::fs::read_to_string(cx.workspace.join(path)) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

struct MiniEdit;

#[async_trait::async_trait]
impl Tool for MiniEdit {
    fn name(&self) -> &str {
        "edit"
    }
    fn description(&self) -> String {
        "edit file".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let rel = args.get("path").and_then(Value::as_str).unwrap_or_default();
        let old = args.get("old_string").and_then(Value::as_str).unwrap_or_default();
        let new = args.get("new_string").and_then(Value::as_str).unwrap_or_default();
        let path = cx.workspace.join(rel);
        let Ok(content) = std::fs::read_to_string(&path) else {
            return ToolOutput::err("cannot read");
        };
        if !content.contains(old) {
            return ToolOutput::err("old_string not found");
        }
        if let Err(e) = std::fs::write(&path, content.replacen(old, new, 1)) {
            return ToolOutput::err(e.to_string());
        }
        ToolOutput::ok("edited").display(djg_sdk::ToolDisplay::Diff {
            path: rel.to_string(),
            diff: format!("-{old}\n+{new}"),
            added: 1,
            removed: 1,
            checkpoint: Some("cp-edge-1".into()),
            unprotected: None,
        })
    }
}

struct FixedTool {
    name: &'static str,
    kind: ToolKind,
    text: &'static str,
    is_error: bool,
}

#[async_trait::async_trait]
impl Tool for FixedTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> String {
        "fixed result tool".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        self.kind
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        if self.is_error { ToolOutput::err(self.text) } else { ToolOutput::ok(self.text) }
    }
}

struct RealQuestionTool;

#[async_trait::async_trait]
impl Tool for RealQuestionTool {
    fn name(&self) -> &str {
        "ask_user_question"
    }
    fn description(&self) -> String {
        "asks a question through harness interactions".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Other
    }
    async fn execute(&self, _: Value, cx: ToolContext) -> ToolOutput {
        let root = cx.session.id.clone();
        cx.harness
            .interactions()
            .ask_if_for_run(
                QuestionRequest {
                    id: format!("question-{}", cx.call_id),
                    session_id: root.clone(),
                    root_session_id: root,
                    call_id: cx.call_id.clone(),
                    items: Vec::new(),
                    preview: Some("preview".into()),
                },
                &cx.cancel,
                || true,
                cx.root_run_id,
            )
            .await;
        ToolOutput::ok("question resolved")
    }
}

fn approval_request(session_id: &str, root_session_id: &str, summary: &str) -> ApprovalRequest {
    ApprovalRequest {
        id: format!("approval-{summary}"),
        session_id: session_id.to_string(),
        root_session_id: root_session_id.to_string(),
        call_id: "call-approval-edge".into(),
        tool: "edit".into(),
        tool_kind: ToolKind::Edit,
        summary: summary.to_string(),
        detail: None,
        paths: Vec::new(),
        reason: "test".into(),
        risk: Risk::Normal,
        scope_label: None,
        policy_revision: 0,
        args_digest: "digest".into(),
        restore: None,
    }
}

struct EmitForeignEventsTool;

#[async_trait::async_trait]
impl Tool for EmitForeignEventsTool {
    fn name(&self) -> &str {
        "bash"
    }
    fn description(&self) -> String {
        "emit foreign events".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Execute
    }
    async fn execute(&self, _: Value, cx: ToolContext) -> ToolOutput {
        cx.harness.bus().emit(HarnessEvent::Live {
            session_id: "foreign-child".into(),
            event: LiveEvent::ApprovalRequested(approval_request("foreign-child", "foreign-root", "foreign approval")),
        });
        cx.harness.bus().emit(HarnessEvent::Live {
            session_id: "foreign-child".into(),
            event: LiveEvent::QuestionRequested(QuestionRequest {
                id: "foreign-q".into(),
                session_id: "foreign-child".into(),
                root_session_id: "foreign-root".into(),
                call_id: "foreign-q-call".into(),
                items: Vec::new(),
                preview: None,
            }),
        });
        ToolOutput::ok("foreign events emitted")
    }
}

struct EmitChildApprovalTool;

#[async_trait::async_trait]
impl Tool for EmitChildApprovalTool {
    fn name(&self) -> &str {
        "edit"
    }
    fn description(&self) -> String {
        "emit child approval for root session".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    async fn execute(&self, _: Value, cx: ToolContext) -> ToolOutput {
        let root = cx.session.id.clone();
        cx.harness.bus().emit(HarnessEvent::Live {
            session_id: "child-agent-session".into(),
            event: LiveEvent::ApprovalRequested(approval_request(
                "child-agent-session",
                &root,
                "child approval summary",
            )),
        });
        ToolOutput::ok("emitted")
    }
}

fn client_for(model: Arc<ScriptedModel>, tools: Vec<Arc<dyn Tool>>) -> Client {
    let mut builder = minimal_builder(tokio::runtime::Handle::current())
        .store(Arc::new(djg_sdk::MemoryStore::default()))
        .providers(model.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(djg_sdk::ModelRef::new(PROVIDER_ID, MODEL_ID)),
            default_permission_mode: PermissionMode::Auto,
            auto_title: false,
            max_retries: 0,
            ..Default::default()
        });
    builder.adapter(model);
    for tool in tools {
        builder.tool(tool);
    }
    Client::from_harness(builder.build())
}

fn session_with_model(client: &Client, workspace: &Path) -> Arc<Session> {
    let session = client.new_session(workspace.to_path_buf()).unwrap();
    client
        .harness()
        .update_session(
            &session.id,
            SessionPatch {
                model: Some(djg_sdk::ModelRef::new(PROVIDER_ID, MODEL_ID)),
                permission_mode: Some(PermissionMode::Auto),
                ..Default::default()
            },
        )
        .unwrap();
    session
}

#[tokio::test]
async fn 无人值守修复夹具聚合diff检查点与usage并只验证一次() {
    let model = ScriptedModel::new(ScriptBehavior::FixShipping);
    let client = client_for(model, vec![Arc::new(MiniRead), Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_with_model(&client, proj.workspace());
    let verify_calls = Arc::new(AtomicUsize::new(0));
    let calls_in_closure = verify_calls.clone();
    let expected_workspace = proj.workspace().to_path_buf();
    let verifier_digest = proj.verifier_digest().to_string();
    let digest_for_verify = verifier_digest.clone();
    let shipping_path = proj.shipping_path();

    let report = tokio::time::timeout(
        Duration::from_secs(10),
        client.run_unattended_and_verify(&session.id, "fix shipping", move |workspace| {
            assert_eq!(workspace, expected_workspace);
            calls_in_closure.fetch_add(1, Ordering::SeqCst);
            djg_sdk::shipping::verify_shipping_workspace(workspace, Some(&digest_for_verify))
        }),
    )
    .await
    .expect("run should finish")
    .expect("unattended run succeeds");

    assert_eq!(verify_calls.load(Ordering::SeqCst), 1);
    assert_eq!(report.outcome.status, RunStatus::Done);
    assert_eq!(report.outcome.session_id, session.id);
    assert!(report.outcome.run_id.is_some());
    assert!(!report.outcome.loop_aborted && report.outcome.failure.is_none());
    assert_eq!(report.approval_events, 0);
    assert_eq!(report.question_events, 0);
    assert_eq!(report.tool_calls, 2);
    assert_eq!(report.write_calls, 1);
    assert_eq!(report.edited_files, vec!["shipping.py"]);
    assert_eq!(report.checkpoints, vec!["cp-edge-1"]);
    assert!(report.restrictions.is_empty());
    assert_eq!(report.total_usage.input_tokens, 360);
    assert_eq!(report.total_usage.output_tokens, 120);
    assert_eq!(report.verification.status, djg_sdk::VerificationStatus::Passed);
    assert_eq!(std::fs::read_to_string(&shipping_path).unwrap(), djg_sdk::shipping::FIXED_SHIPPING);
    assert_eq!(std::fs::read_to_string(proj.verifier_path()).unwrap(), VERIFIER_TEXT);
    assert_eq!(djg_core::tool::content_digest(&std::fs::read(proj.verifier_path()).unwrap()), verifier_digest);
    assert_eq!(client.subscriber_count(), 0);
    let events = session.events();
    assert_eq!(events.iter().filter(|e| matches!(e.kind, EventKind::TurnFinished { .. })).count(), 1);
}

const VERIFIER_TEXT: &str = djg_sdk::shipping::VERIFIER_CONTENT;

#[tokio::test]
async fn 模型自述成功与验证失败分离且无验证器时记unverified() {
    let model = ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit);
    let client = client_for(model, vec![Arc::new(MiniRead)]);
    let proj = ShippingProject::new().unwrap();

    let first_session = session_with_model(&client, proj.workspace());
    let unverified = tokio::time::timeout(Duration::from_secs(10), client.run_unattended(&first_session.id, "fix"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unverified.outcome.status, RunStatus::Done);
    assert_eq!(unverified.verification.status, djg_sdk::VerificationStatus::Unverified);
    assert_eq!(unverified.verification.summary, "no verifier attached");
    assert_eq!(unverified.tool_calls, 1);
    assert_eq!(unverified.write_calls, 0);
    assert!(unverified.edited_files.is_empty());

    let second_session = session_with_model(&client, proj.workspace());
    let verifier_path = proj.verifier_path();
    let verified = tokio::time::timeout(
        Duration::from_secs(10),
        client.run_unattended_and_verify(&second_session.id, "fix", |_| {
            djg_sdk::shipping::verify_shipping_workspace(verifier_path.parent().unwrap(), None)
        }),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(verified.outcome.status, RunStatus::Done);
    assert_eq!(verified.verification.status, djg_sdk::VerificationStatus::Failed);
    assert!(verified.verification.cases.iter().any(|c| c.name == "total_50" && !c.passed));
    assert_eq!(client.subscriber_count(), 0);
}

#[tokio::test]
async fn 工具失败进入restrictions且无diff的写入按名称计数() {
    let bash_model = ScriptedModel::new(ScriptBehavior::RunBash("echo hi".into()));
    let bash_client = client_for(
        bash_model,
        vec![Arc::new(FixedTool { name: "bash", kind: ToolKind::Execute, text: "sandbox denied", is_error: true })],
    );
    let tmp = std::env::temp_dir().join(format!("djg-sdk-unattended-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp).unwrap();
    let session = session_with_model(&bash_client, &tmp);
    let report = tokio::time::timeout(Duration::from_secs(10), bash_client.run_unattended(&session.id, "run"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.outcome.status, RunStatus::Done);
    assert_eq!(report.tool_calls, 1);
    assert_eq!(report.write_calls, 0);
    assert_eq!(report.restrictions, vec!["bash: sandbox denied"]);

    let write_model =
        ScriptedModel::new(ScriptBehavior::ParallelTools { tool: "write".into(), count: 3, args: json!({}) });
    let write_client = client_for(
        write_model,
        vec![Arc::new(FixedTool { name: "write", kind: ToolKind::Edit, text: "written", is_error: false })],
    );
    let write_session = session_with_model(&write_client, &tmp);
    let write_report =
        tokio::time::timeout(Duration::from_secs(10), write_client.run_unattended(&write_session.id, "write"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(write_report.outcome.status, RunStatus::Done);
    assert_eq!(write_report.tool_calls, 3);
    assert_eq!(write_report.write_calls, 3);
    assert!(write_report.edited_files.is_empty() && write_report.checkpoints.is_empty());
    assert!(write_report.restrictions.is_empty());

    std::fs::remove_dir_all(&tmp).unwrap();
}

#[tokio::test]
async fn 提问请求立即中止运行不调用验证器且释放订阅与挂起交互() {
    let model = ScriptedModel::new(ScriptBehavior::AskQuestion);
    let client = client_for(model, vec![Arc::new(RealQuestionTool)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_with_model(&client, proj.workspace());
    let verified = Arc::new(AtomicBool::new(false));
    let flag = verified.clone();

    let err = tokio::time::timeout(
        Duration::from_secs(10),
        client.run_unattended_and_verify(&session.id, "ask", move |_| {
            flag.store(true, Ordering::SeqCst);
            djg_sdk::VerificationReport::unverified()
        }),
    )
    .await
    .expect("question should not block unattended runner")
    .expect_err("question must fail unattended run");

    let text = err.to_string();
    assert!(text.contains("unexpected question request in unattended run"), "{text}");
    assert!(text.contains("call_id="), "{text}");
    assert!(!verified.load(Ordering::SeqCst));
    assert_eq!(client.subscriber_count(), 0);
    assert!(client.harness().pending_interactions(&session.id).is_empty());
    client.harness().agent(&session).wait_idle().await;
}

#[tokio::test]
async fn 其他根会话的审批提问被忽略而子会话归属当前根会话的审批触发中止() {
    let foreign_client =
        client_for(ScriptedModel::new(ScriptBehavior::RunBash("noop".into())), vec![Arc::new(EmitForeignEventsTool)]);
    let proj = ShippingProject::new().unwrap();
    let foreign_session = session_with_model(&foreign_client, proj.workspace());
    let report =
        tokio::time::timeout(Duration::from_secs(10), foreign_client.run_unattended(&foreign_session.id, "run"))
            .await
            .unwrap()
            .unwrap();
    assert_eq!(report.outcome.status, RunStatus::Done);
    assert_eq!(report.approval_events, 0);
    assert_eq!(report.question_events, 0);

    let child_client = client_for(
        ScriptedModel::new(ScriptBehavior::ParallelTools { tool: "edit".into(), count: 1, args: json!({}) }),
        vec![Arc::new(EmitChildApprovalTool)],
    );
    let child_root_session = session_with_model(&child_client, proj.workspace());
    let err =
        tokio::time::timeout(Duration::from_secs(10), child_client.run_unattended(&child_root_session.id, "delegate"))
            .await
            .unwrap()
            .expect_err("child approval belongs to root session");
    assert!(err.to_string().contains("unexpected approval request in unattended run"), "{err}");
    assert!(err.to_string().contains("tool=edit"), "{err}");
    assert!(err.to_string().contains("child approval summary"), "{err}");
    assert_eq!(child_client.subscriber_count(), 0);
}

#[tokio::test]
async fn 不存在的会话直接报错且不残留订阅() {
    let client = client_for(ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit), vec![]);
    assert_eq!(client.subscriber_count(), 0);
    let err = client.run_unattended("missing-session", "x").await.unwrap_err();
    assert!(!err.to_string().is_empty());
    assert_eq!(client.subscriber_count(), 0);
    assert!(client.run_unattended_and_verify("missing-session", "x", |_| panic!("不应调用验证器")).await.is_err());
    assert_eq!(client.subscriber_count(), 0);
}

struct QueuedShippingTool {
    workspace: std::path::PathBuf,
    first: djg_sdk::shipping::WaitGate,
    second: djg_sdk::shipping::WaitGate,
    calls: AtomicUsize,
    reverse: bool,
}

#[async_trait::async_trait]
impl Tool for QueuedShippingTool {
    fn name(&self) -> &str {
        "shipping_fixture"
    }

    fn description(&self) -> String {
        "edits the test fixture".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }

    async fn execute(&self, _: Value, cx: ToolContext) -> ToolOutput {
        use djg_sdk::shipping::{BROKEN_SHIPPING, FIXED_SHIPPING, SHIPPING_FILE};

        if cx.workspace != self.workspace {
            return ToolOutput::ok("other workspace");
        }

        let content = match (self.calls.fetch_add(1, Ordering::SeqCst), self.reverse) {
            (0, reverse) => {
                self.first.enter_and_wait().await;
                if !reverse {
                    return ToolOutput::ok("first run made no edits");
                }
                FIXED_SHIPPING
            }
            (1, reverse) => {
                self.second.enter_and_wait().await;
                if reverse { BROKEN_SHIPPING } else { FIXED_SHIPPING }
            }
            _ => return ToolOutput::err("unexpected tool call"),
        };
        std::fs::write(cx.workspace.join(SHIPPING_FILE), content).unwrap();
        ToolOutput::ok("edited").display(djg_sdk::ToolDisplay::Diff {
            path: SHIPPING_FILE.into(),
            diff: String::new(),
            added: 1,
            removed: 1,
            checkpoint: None,
            unprotected: None,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn 每轮验证读到本轮文件_下一轮在取证后启动_其他会话不阻塞() {
    use djg_sdk::shipping::{WaitGate, verify_shipping_workspace};
    use djg_sdk::{ControlResult, Part, VerificationStatus};

    for reverse in [false, true] {
        tokio::time::timeout(Duration::from_secs(10), async {
            let first = WaitGate::new();
            let second = WaitGate::new();
            let project = ShippingProject::new().unwrap();
            let tool = Arc::new(QueuedShippingTool {
                workspace: project.workspace().canonicalize().unwrap(),
                first: first.clone(),
                second: second.clone(),
                calls: AtomicUsize::new(0),
                reverse,
            });
            let client = client_for(
                ScriptedModel::new(ScriptBehavior::ParallelTools {
                    tool: "shipping_fixture".into(),
                    count: 1,
                    args: json!({}),
                }),
                vec![tool.clone()],
            );
            let session = client.new_session(project.workspace().canonicalize().unwrap()).unwrap();
            let agent = client.harness().agent(&session);
            let (entered, verify_entered) = tokio::sync::oneshot::channel();
            let (release_verification, release) = std::sync::mpsc::channel();
            let first_client = client.clone();
            let id = session.id.clone();
            let a = tokio::spawn(async move {
                first_client
                    .run_unattended_and_verify(&id, "A", move |path| {
                        entered.send(()).unwrap();
                        release.recv_timeout(Duration::from_secs(5)).unwrap();
                        verify_shipping_workspace(path, None)
                    })
                    .await
                    .unwrap()
            });
            first.wait_entered().await;
            let a_id = client.run_snapshot(&session.id).unwrap().run_id;
            let b = client.run_unattended_and_verify(&session.id, "B", |path| verify_shipping_workspace(path, None));
            tokio::pin!(b);
            assert!(futures::poll!(&mut b).is_pending());
            assert_eq!(agent.queued_messages().len(), 1);
            first.release();
            verify_entered.await.unwrap();
            assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
            assert_eq!(client.cancel_run(&session.id, a_id), ControlResult::AlreadyDone);
            assert!(agent.try_start_user(vec![Part::text("C")]).unwrap().is_none());

            let withdrawn = agent.submit_tracked_user(vec![Part::text("C")], true).unwrap();
            let queued = agent.queued_messages();
            agent.reorder_queued(queued[1].id, queued[0].id).unwrap();
            assert_eq!(agent.queued_messages()[0].id, queued[1].id);
            assert!(agent.cancel_queued(queued[1].id).unwrap().is_some());
            assert!(withdrawn.await.is_err());

            // 另一会话在自己的工作区独立完成。
            let other_project = ShippingProject::new().unwrap();
            let other = client.new_session(other_project.workspace().into()).unwrap();
            assert_eq!(client.run_text(&other.id, "other").await.unwrap().status, RunStatus::Done);
            if reverse {
                agent.pause();
                assert!(agent.queue_paused());
            }
            release_verification.send(()).unwrap();
            if reverse {
                agent.wait_idle().await;
                assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
                assert_eq!(agent.queued_messages().len(), 1);
                agent.start_queued(None).unwrap();
            }

            tokio::select! {
                _ = second.wait_entered() => {}
                _ = &mut b => panic!("B finished before its tool was released"),
            }
            let a = a.await.unwrap();
            assert_eq!(a.outcome.run_id, Some(a_id));
            assert_eq!(a.write_calls, usize::from(reverse));
            assert_eq!(
                a.verification.status,
                if reverse { VerificationStatus::Passed } else { VerificationStatus::Failed }
            );

            second.release();
            let b = b.await.unwrap();
            assert_ne!(b.outcome.run_id, a.outcome.run_id);
            assert_eq!(b.write_calls, 1);
            assert_eq!(
                b.verification.status,
                if reverse { VerificationStatus::Failed } else { VerificationStatus::Passed }
            );
            agent.wait_idle().await;
            assert!(agent.queued_messages().is_empty());
            assert!(client.harness().pending_interactions(&session.id).is_empty());
            assert_eq!(client.subscriber_count(), 0);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn 验证器异常释放取证守卫及订阅() {
    let client = client_for(ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit), vec![]);
    let project = ShippingProject::new().unwrap();
    let id = client.new_session(project.workspace().into()).unwrap().id.clone();
    let clone = client.clone();
    let session_id = id.clone();
    let run = tokio::spawn(async move {
        clone.run_unattended_and_verify(&session_id, "first", |_| panic!("test verifier panic")).await
    });
    assert!(run.await.unwrap_err().is_panic());
    let other =
        tokio::time::timeout(Duration::from_secs(5), client.run_unattended(&id, "next")).await.unwrap().unwrap();
    assert_eq!(other.outcome.status, RunStatus::Done);
    assert_eq!(client.subscriber_count(), 0);
}

struct PreviousApprovalTool {
    calls: AtomicUsize,
    previous: std::sync::Mutex<Option<uuid::Uuid>>,
    first: djg_sdk::shipping::WaitGate,
}

#[async_trait::async_trait]
impl Tool for PreviousApprovalTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> String {
        "test approval routing".into()
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }

    async fn execute(&self, _: Value, cx: ToolContext) -> ToolOutput {
        use djg_core::interaction::ApprovalDecision;

        let root = &cx.session.id;
        let interactions = cx.harness.interactions();
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => {
                *self.previous.lock().unwrap() = cx.root_run_id;
                self.first.enter_and_wait().await;
                let req = approval_request(root, root, "previous");
                interactions.request_approval_for_run(req, &cx.cancel, || true, cx.root_run_id).await;
            }
            1 => {
                // 迟到的子任务审批仍带着旧根运行号。
                let previous = *self.previous.lock().unwrap();
                let req = approval_request("old-child", root, "late");
                let id = req.id.clone();
                let approval = interactions.request_approval_for_run(req, &cx.cancel, || true, previous);
                tokio::pin!(approval);
                assert!(futures::poll!(&mut approval).is_pending());
                assert!(interactions.resolve_approval(&id, ApprovalDecision::Deny { feedback: None }));
                approval.await;
            }
            _ => {
                let req = approval_request("current-child", root, "current");
                interactions.request_approval_for_run(req, &cx.cancel, || true, cx.root_run_id).await;
            }
        }
        ToolOutput::ok("approval finished")
    }
}

#[tokio::test]
async fn 排队期间与迟到的审批不会误停下一轮_本轮审批立即结束() {
    use djg_core::interaction::ApprovalDecision;
    use djg_sdk::Part;
    use djg_sdk::shipping::WaitGate;

    tokio::time::timeout(Duration::from_secs(10), async {
        let gate = WaitGate::new();
        let client = client_for(
            ScriptedModel::new(ScriptBehavior::ParallelTools { tool: "edit".into(), count: 1, args: json!({}) }),
            vec![Arc::new(PreviousApprovalTool {
                calls: AtomicUsize::new(0),
                previous: Default::default(),
                first: gate.clone(),
            })],
        );
        let proj = ShippingProject::new().unwrap();
        let session = client.new_session(proj.workspace().into()).unwrap();
        let agent = client.harness().agent(&session);
        let rx = client.subscribe();
        agent.try_start_user(vec![Part::text("interactive")]).unwrap().unwrap();
        gate.wait_entered().await;

        let second = client.run_unattended(&session.id, "queued");
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(agent.queued_messages().len(), 1);
        gate.release();
        let answer_previous = async {
            while let Ok(event) = rx.recv().await {
                if let HarnessEvent::Live { event: LiveEvent::ApprovalRequested(req), .. } = event {
                    assert_eq!(req.summary, "previous");
                    assert!(
                        client
                            .harness()
                            .interactions()
                            .resolve_approval(&req.id, ApprovalDecision::Deny { feedback: None })
                    );
                    return;
                }
            }
            panic!("missing approval");
        };
        let (result, ()) = tokio::join!(second, answer_previous);
        assert_eq!(result.unwrap().outcome.status, RunStatus::Done);
        drop(rx);

        let error = client
            .run_unattended_and_verify(&session.id, "current", |_| panic!("unexpected verification"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("current"));
        assert!(agent.queued_messages().is_empty());
        assert!(client.harness().pending_interactions(&session.id).is_empty());
        assert_eq!(client.subscriber_count(), 0);
    })
    .await
    .unwrap();
}
