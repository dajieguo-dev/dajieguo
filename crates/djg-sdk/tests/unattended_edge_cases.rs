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
            .ask(
                QuestionRequest {
                    id: format!("question-{}", cx.call_id),
                    session_id: root.clone(),
                    root_session_id: root,
                    call_id: cx.call_id.clone(),
                    items: Vec::new(),
                    preview: Some("preview".into()),
                },
                &cx.cancel,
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
