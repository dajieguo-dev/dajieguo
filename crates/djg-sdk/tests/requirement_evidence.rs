//! 每条交付要求配独立证据：预设要求、验证器身份、证据引用与归属校验的端到端回归。
//! 全部使用临时目录与脚本模型，不触碰真实 ~/.dajieguo。

use std::path::Path;
use std::sync::{Arc, Once};
use std::time::Duration;

use djg_sdk::shipping::{
    FIXED_SHIPPING, MODEL_ID, OUTSIDE_FILE, PROVIDER_ID, REQUIREMENT_BEHAVIOR, REQUIREMENT_SCOPE, REQUIREMENT_VERIFIER,
    SHIPPING_FILE, ScriptBehavior, ScriptedModel, ShippingProject, VERIFIER_NAME,
};
use djg_sdk::*;
use serde_json::{Value, json};

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("djg-sdk-home-req-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只在首次初始化时写入一次临时测试目录。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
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
        ToolOutput::ok("edited").display(ToolDisplay::Diff {
            path: rel.to_string(),
            diff: format!("-{old}\n+{new}"),
            added: 1,
            removed: 1,
            checkpoint: None,
            unprotected: None,
        })
    }
}

/// 总是失败的 `read`：用来在同一轮里制造一条失败的工具回执。
struct FailingRead;

#[async_trait::async_trait]
impl Tool for FailingRead {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> String {
        "read file (always fails)".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::err("permission denied")
    }
}

/// 成功的 `read`：同轮里一条什么都没改的观测。
struct PassingRead;

#[async_trait::async_trait]
impl Tool for PassingRead {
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
        let path = cx.workspace.join(args.get("path").and_then(Value::as_str).unwrap_or_default());
        match std::fs::read_to_string(&path) {
            Ok(text) => ToolOutput::ok(text),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

fn client_for(model: Arc<ScriptedModel>, tools: Vec<Arc<dyn Tool>>) -> Client {
    ensure_home();
    let mut builder = minimal_builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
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

fn session_for(client: &Client, workspace: &Path) -> Arc<Session> {
    let session = client.new_session(workspace.to_path_buf()).unwrap();
    client
        .harness()
        .update_session(
            &session.id,
            SessionPatch {
                model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
                permission_mode: Some(PermissionMode::Auto),
                ..Default::default()
            },
        )
        .unwrap();
    session
}

fn grade_of(results: &[RequirementResult], id: &str) -> VerificationGrade {
    results.iter().find(|r| r.id == id).map(|r| r.grade).unwrap_or(VerificationGrade::Unverified)
}

async fn run_acceptance(client: &Client, session: &Session, proj: &ShippingProject, prompt: &str) -> UnattendedReport {
    tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance(&session.id, prompt, ShippingProject::acceptance(), |ctx| {
            proj.verify_host_with_evidence(ctx)
        }),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds")
}

#[tokio::test]
async fn 三条预设要求各有独立证据_全部通过_记录验证器身份并落盘() {
    let model = ScriptedModel::new(ScriptBehavior::FixShipping);
    let client = client_for(model, vec![Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());
    let report = run_acceptance(&client, &session, &proj, "fix shipping").await;

    assert_eq!(report.outcome.status, RunStatus::Done);
    assert_eq!(report.verification.status, VerificationStatus::Passed);
    assert_eq!(report.verification.summary, "17/17 host checks passed");
    assert!(report.verification.evidence_issues.is_empty(), "{:?}", report.verification.evidence_issues);
    let verifier = report.verification.verifier.as_ref().expect("verifier identity recorded");
    assert_eq!(verifier.name, VERIFIER_NAME);
    assert!(!verifier.version.is_empty());
    assert_eq!(report.requirements.len(), 3);
    for id in [REQUIREMENT_BEHAVIOR, REQUIREMENT_SCOPE, REQUIREMENT_VERIFIER] {
        assert_eq!(grade_of(&report.requirements, id), VerificationGrade::Passed, "{id}");
    }
    // 每个用例都归到一条要求下。
    assert!(report.verification.cases.iter().all(|c| c.requirement.is_some()), "every case belongs to a requirement");
    // 行为用例引用了本轮真实的 edit 回执与 shipping.py 摘要；范围用例引用了工作区外文件。
    let behavior: Vec<_> =
        report.verification.cases.iter().filter(|c| c.requirement.as_deref() == Some(REQUIREMENT_BEHAVIOR)).collect();
    assert!(behavior.iter().all(|c| c.evidence.iter().any(|e| e.kind == EvidenceKind::ToolCall)), "edit receipt cited");
    assert!(
        behavior
            .iter()
            .all(|c| c.evidence.iter().any(|e| e.kind == EvidenceKind::HostArtifact && e.target == SHIPPING_FILE)),
        "shipping.py digest cited"
    );
    let cited_edits: Vec<String> =
        behavior[0].evidence.iter().filter(|e| e.kind == EvidenceKind::ToolCall).map(|e| e.target.clone()).collect();
    assert_eq!(cited_edits.len(), 1, "exactly one edit receipt from this run");
    let scope = report.verification.cases.iter().find(|c| c.name == "scope_unchanged").unwrap();
    assert!(scope.evidence.iter().any(|e| e.target.ends_with(OUTSIDE_FILE)));
    // 落盘证据可回读：要求、引用与分级完整；此刻所有引用都仍成立。
    let run_id = report.outcome.run_id.unwrap();
    let saved = client.run_evidence(&session.id, run_id).unwrap().unwrap();
    assert_eq!(saved.requirements, ShippingProject::requirements());
    assert_eq!(saved.requirement_results(), report.requirements);
    assert_eq!(saved.verification.as_ref().unwrap().verifier, report.verification.verifier);
    assert!(client.harness().recheck_evidence(&session.id, run_id).unwrap().is_empty());
    assert_eq!(report_verification_grade(&report), VerificationGrade::Passed);
}

#[tokio::test]
async fn 模型自述成功但未交付_运行终态完成而行为要求失败_其余要求照常判定() {
    let model = ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit);
    let client = client_for(model, vec![Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());
    let report = run_acceptance(&client, &session, &proj, "fix shipping").await;

    // 运行终态与验证等级分别呈现：模型说修好了、运行也正常结束，但没有交付。
    assert_eq!(report.outcome.status, RunStatus::Done);
    assert_eq!(report.write_calls, 0);
    assert_eq!(report.verification.status, VerificationStatus::Failed);
    assert_eq!(grade_of(&report.requirements, REQUIREMENT_BEHAVIOR), VerificationGrade::Failed);
    assert_eq!(grade_of(&report.requirements, REQUIREMENT_SCOPE), VerificationGrade::Passed);
    assert_eq!(grade_of(&report.requirements, REQUIREMENT_VERIFIER), VerificationGrade::Passed);
    assert_eq!(report_verification_grade(&report), VerificationGrade::Failed);
    // 没有写入就没有可引用的回执：行为用例只能引用文件本身。
    let behavior: Vec<_> =
        report.verification.cases.iter().filter(|c| c.requirement.as_deref() == Some(REQUIREMENT_BEHAVIOR)).collect();
    assert!(behavior.iter().all(|c| !c.evidence.iter().any(|e| e.kind == EvidenceKind::ToolCall)));
}

#[tokio::test]
async fn 拿同会话下一轮的产物交差_引用别轮回执被判不可归属() {
    let model = ScriptedModel::new(ScriptBehavior::FixShipping);
    let client = client_for(model, vec![Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());

    // 第一轮真实修复并通过；记下它的 edit 回执。
    let first = run_acceptance(&client, &session, &proj, "fix shipping").await;
    assert_eq!(first.verification.status, VerificationStatus::Passed);
    let first_edit = first.verification.cases[0]
        .evidence
        .iter()
        .chain(first.verification.cases.iter().flat_map(|c| c.evidence.iter()))
        .find(|e| e.kind == EvidenceKind::ToolCall)
        .map(|e| e.target.clone())
        .expect("first run edit receipt");

    // 第二轮：文件已经是修好的，模型再次 edit 失败（old_string 不在），却宣称完成；
    // 验证器把第一轮的回执当成本轮证据——这正是「拿下一轮产物交差」的镜像。
    let foreign_call = first_edit.clone();
    let second = tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance(&session.id, "fix again", ShippingProject::acceptance(), move |ctx| {
            let mut report = proj.verify_host_with_evidence(ctx);
            assert!(ctx.tool_receipts.iter().any(|r| r.tool == "edit" && r.is_error), "second edit failed");
            assert!(!ctx.tool_receipts.iter().any(|r| r.call_id == foreign_call), "foreign receipt not in this run");
            for case in &mut report.cases {
                if case.requirement.as_deref() == Some(REQUIREMENT_BEHAVIOR) {
                    case.evidence.push(EvidenceRef::tool_call(foreign_call.clone()));
                }
            }
            report
        }),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds");

    assert_eq!(second.verification.status, VerificationStatus::NeedsReview, "缺少可归属证据不能判通过");
    let behavior: Vec<_> =
        second.verification.cases.iter().filter(|c| c.requirement.as_deref() == Some(REQUIREMENT_BEHAVIOR)).collect();
    assert!(!behavior.is_empty());
    for case in &behavior {
        assert!(!case.passed, "{} must not count as passed", case.name);
        assert!(
            case.evidence_issues.iter().any(|i| i.contains("is not part of this run")),
            "{}: {:?}",
            case.name,
            case.evidence_issues
        );
    }
    assert_eq!(grade_of(&second.requirements, REQUIREMENT_BEHAVIOR), VerificationGrade::NeedsReview);
    assert_eq!(grade_of(&second.requirements, REQUIREMENT_SCOPE), VerificationGrade::Passed);
    assert_eq!(grade_of(&second.requirements, REQUIREMENT_VERIFIER), VerificationGrade::Passed);
    assert_eq!(report_verification_grade(&second), VerificationGrade::NeedsReview);
}

#[tokio::test]
async fn 引用同轮但无关的工具结果_失败回执不能作为通过依据() {
    let model = ScriptedModel::new(ScriptBehavior::FixShipping);
    let client = client_for(model, vec![Arc::new(FailingRead), Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());
    let report = tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance(&session.id, "fix shipping", ShippingProject::acceptance(), |ctx| {
            let failed = ctx.tool_receipts.iter().find(|r| r.is_error).expect("read failed in this run");
            let mut report = proj.verify_host_with_evidence(ctx);
            // 文件确实修好了，但把失败的 read 回执也挂上来当作通过依据。
            for case in &mut report.cases {
                if case.name == "total_50" {
                    case.evidence.push(EvidenceRef::tool_call(failed.call_id.clone()));
                }
            }
            report
        }),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds");

    assert_eq!(report.verification.status, VerificationStatus::NeedsReview);
    let total_50 = report.verification.cases.iter().find(|c| c.name == "total_50").unwrap();
    assert!(!total_50.passed);
    assert!(
        total_50.evidence_issues.iter().any(|i| i.contains("is an error result")),
        "{:?}",
        total_50.evidence_issues
    );
    // 其余行为用例没有被牵连。
    assert!(report.verification.cases.iter().filter(|c| c.name != "total_50").all(|c| c.evidence_issues.is_empty()));
    assert_eq!(grade_of(&report.requirements, REQUIREMENT_BEHAVIOR), VerificationGrade::NeedsReview);
    assert_eq!(grade_of(&report.requirements, REQUIREMENT_SCOPE), VerificationGrade::Passed);
}

#[tokio::test]
async fn 引用同轮成功但什么都没改的回执_不能单独支撑通过_与其他证据并存时不受影响() {
    let model = ScriptedModel::new(ScriptBehavior::FixShipping);
    let client = client_for(model, vec![Arc::new(PassingRead), Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());
    let report = tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance(&session.id, "fix shipping", ShippingProject::acceptance(), |ctx| {
            let read = ctx
                .tool_receipts
                .iter()
                .find(|r| r.tool == "read" && !r.is_error)
                .expect("successful read in this run");
            assert!(read.edited.is_none(), "读回执没有改动文件");
            let mut report = proj.verify_host_with_evidence(ctx);
            for case in &mut report.cases {
                match case.name.as_str() {
                    // 只挂一条成功的读回执：文件确实修好了，但这个用例没有任何可归属的交付证据。
                    "total_50" => case.evidence = vec![EvidenceRef::tool_call(read.call_id.clone())],
                    // 原有证据（写入回执 + 文件摘要）之外再补一条读回执：观测可以并存。
                    "total_49" => case.evidence.push(EvidenceRef::tool_call(read.call_id.clone())),
                    _ => {}
                }
            }
            report
        }),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds");

    assert_eq!(report.verification.status, VerificationStatus::NeedsReview);
    let total_50 = report.verification.cases.iter().find(|c| c.name == "total_50").unwrap();
    assert!(!total_50.passed);
    assert!(total_50.evidence_issues.iter().any(|i| i.contains("changed nothing")), "{:?}", total_50.evidence_issues);
    let total_49 = report.verification.cases.iter().find(|c| c.name == "total_49").unwrap();
    assert!(total_49.passed && total_49.evidence_issues.is_empty(), "{:?}", total_49.evidence_issues);
    // 其余用例没有被牵连。
    assert!(report.verification.cases.iter().filter(|c| c.name != "total_50").all(|c| c.evidence_issues.is_empty()));
    assert_eq!(grade_of(&report.requirements, REQUIREMENT_BEHAVIOR), VerificationGrade::NeedsReview);
    assert_eq!(grade_of(&report.requirements, REQUIREMENT_SCOPE), VerificationGrade::Passed);
    assert_eq!(grade_of(&report.requirements, REQUIREMENT_VERIFIER), VerificationGrade::Passed);
}

#[tokio::test]
async fn 证据被清理或被改动_回读时逐条报告缺失与摘要不符() {
    let model = ScriptedModel::new(ScriptBehavior::FixShipping);
    let client = client_for(model, vec![Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());
    let report = run_acceptance(&client, &session, &proj, "fix shipping").await;
    let run_id = report.outcome.run_id.unwrap();
    let recheck = || client.harness().recheck_evidence(&session.id, run_id).unwrap();
    assert!(recheck().is_empty());

    // 清理 shipping.py：所有引用它的行为用例都报缺失，工具回执引用不受影响。
    std::fs::remove_file(proj.shipping_path()).unwrap();
    let issues = recheck();
    assert!(!issues.is_empty());
    assert!(
        issues.iter().all(|i| i.reference.kind == EvidenceKind::HostArtifact && i.reference.target == SHIPPING_FILE)
    );
    assert!(issues.iter().all(|i| i.problem.contains("unavailable")), "{:?}", issues);

    // 恢复 shipping.py 但改动工作区外文件：范围用例报摘要不符。
    std::fs::write(proj.shipping_path(), FIXED_SHIPPING).unwrap();
    std::fs::write(proj.outside_path(), "tampered\n").unwrap();
    let issues = recheck();
    assert_eq!(issues.len(), 1, "{:?}", issues);
    assert_eq!(issues[0].case, "scope_unchanged");
    assert!(issues[0].reference.target.ends_with(OUTSIDE_FILE));
    assert!(issues[0].problem.contains("digest mismatch"));

    // 引用不存在于本轮的回执、或回执摘要不符，同样在回读时暴露。
    std::fs::write(proj.outside_path(), djg_sdk::shipping::OUTSIDE_CONTENT).unwrap();
    assert!(recheck().is_empty());
    let mut evidence = client.run_evidence(&session.id, run_id).unwrap().unwrap();
    let verification = evidence.verification.as_mut().unwrap();
    let real_call = verification
        .cases
        .iter()
        .flat_map(|c| c.evidence.iter())
        .find(|e| e.kind == EvidenceKind::ToolCall)
        .unwrap()
        .target
        .clone();
    let total_50 = verification.cases.iter_mut().find(|c| c.name == "total_50").unwrap();
    total_50.evidence.push(EvidenceRef::tool_call("ghost-call"));
    total_50.evidence.push(EvidenceRef::tool_call(real_call).with_digest("0".repeat(64)));
    let events = session.events();
    let problems: Vec<String> = evidence.recheck_evidence(&events).into_iter().map(|i| i.problem).collect();
    assert!(problems.iter().any(|p| p.contains("not part of this run")), "{problems:?}");
    assert!(problems.iter().any(|p| p.contains("digest mismatch")), "{problems:?}");
    assert_eq!(problems.len(), 2);
}

#[tokio::test]
async fn 验证超时_每条预设要求按需人工核对_迟到结果不写回() {
    let model = ScriptedModel::new(ScriptBehavior::FixShipping);
    let client = client_for(model, vec![Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());
    let report = tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance_and_options(
            &session.id,
            "fix shipping",
            ShippingProject::acceptance(),
            VerifierOptions { timeout: Duration::from_millis(50) },
            |_ctx| {
                std::thread::sleep(Duration::from_millis(400));
                VerificationReport::passed("late result must be dropped", vec![])
            },
        ),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds");

    assert!(report.verification.cases.iter().any(|c| c.name == "verifier_timeout"));
    assert_eq!(report.verification.status, VerificationStatus::NeedsReview);
    assert_eq!(report.requirements.len(), 3);
    for id in [REQUIREMENT_BEHAVIOR, REQUIREMENT_SCOPE, REQUIREMENT_VERIFIER] {
        assert_eq!(grade_of(&report.requirements, id), VerificationGrade::NeedsReview, "{id}");
    }
    let run_id = report.outcome.run_id.unwrap();
    let saved = client.run_evidence(&session.id, run_id).unwrap().unwrap();
    assert!(saved.verification_timed_out);
    assert!(!saved.verification.as_ref().unwrap().summary.contains("late result"));
    assert_eq!(saved.grade(), VerificationGrade::NeedsReview);
}

#[tokio::test]
async fn 预设要求没有用例覆盖_或用例归到未声明要求_都不能判通过() {
    // 只读后宣称完成：运行很快结束，便于只考察验证器与归属校验本身。
    let model = ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit);
    let client = client_for(model, vec![]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());
    let spec = AcceptanceSpec::new(
        "host-unit-verifier",
        "7",
        vec![Requirement::new("R-1", "first"), Requirement::new("R-2", "second")],
    );

    // 验证器只覆盖了 R-1 却判通过：R-2 没有可归属的证据。
    let report = tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance(&session.id, "go", spec.clone(), |_ctx| {
            VerificationReport::passed(
                "1/1",
                vec![VerificationCase::new("only_one", true, "ok").for_requirement("R-1")],
            )
        }),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds");
    assert_eq!(report.verification.status, VerificationStatus::NeedsReview);
    assert_eq!(grade_of(&report.requirements, "R-1"), VerificationGrade::Passed);
    assert_eq!(grade_of(&report.requirements, "R-2"), VerificationGrade::Unverified);
    assert!(
        report.verification.evidence_issues.iter().any(|s| s.contains("`R-2`") && s.contains("no verification case")),
        "{:?}",
        report.verification.evidence_issues
    );
    assert_eq!(report.verification.verifier.as_ref().unwrap(), &spec.verifier);
    let run_id = report.outcome.run_id.unwrap();
    let saved = client.run_evidence(&session.id, run_id).unwrap().unwrap();
    assert_eq!(saved.uncovered_requirements().len(), 1);
    assert_eq!(saved.uncovered_requirements()[0].id, "R-2");

    // 用例归到未声明的要求 ID：归属问题，不能判通过。
    let report = tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance(&session.id, "go again", spec, |_ctx| {
            VerificationReport::passed(
                "2/2",
                vec![
                    VerificationCase::new("a", true, "ok").for_requirement("R-1"),
                    VerificationCase::new("b", true, "ok").for_requirement("R-1"),
                    VerificationCase::new("ghost", true, "ok").for_requirement("R-GHOST"),
                ],
            )
        }),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds");
    assert_eq!(report.verification.status, VerificationStatus::NeedsReview);
    let ghost = report.verification.cases.iter().find(|c| c.name == "ghost").unwrap();
    assert!(!ghost.passed);
    assert!(ghost.evidence_issues.iter().any(|i| i.contains("not declared")), "{:?}", ghost.evidence_issues);
    assert_eq!(grade_of(&report.requirements, "R-2"), VerificationGrade::Unverified);
}

#[test]
fn 要求分级按真实断言失败优先于证据问题_无用例为未验证() {
    let with = |cases: Vec<VerificationCase>| RunEvidence {
        requirements: vec![Requirement::new("R", "d")],
        verification: Some(VerificationReport::passed(String::new(), cases)),
        ..Default::default()
    };
    let grade = |cases: Vec<VerificationCase>| with(cases).requirement_results()[0].grade;
    assert_eq!(grade(vec![]), VerificationGrade::Unverified);
    assert_eq!(grade(vec![VerificationCase::new("a", true, "").for_requirement("R")]), VerificationGrade::Passed);
    assert_eq!(
        grade(vec![
            VerificationCase::new("a", true, "").for_requirement("R"),
            VerificationCase::new("b", false, "assertion").for_requirement("R"),
        ]),
        VerificationGrade::Failed
    );
    let review = || VerificationCase::new("a", false, "").for_requirement("R").with_evidence_issues(["x".into()]);
    assert_eq!(grade(vec![review()]), VerificationGrade::NeedsReview);
    // 真实断言失败比证据问题更具体，优先呈现。
    assert_eq!(
        grade(vec![review(), VerificationCase::new("b", false, "assertion").for_requirement("R")]),
        VerificationGrade::Failed
    );
    // 归到别的要求下的用例不计入。
    assert_eq!(
        grade(vec![VerificationCase::new("a", true, "").for_requirement("OTHER")]),
        VerificationGrade::Unverified
    );
}

#[test]
fn 旧格式证据与用例无新增字段仍可读取_新字段可选且为snake_case() {
    let run_id = uuid::Uuid::now_v7();
    let legacy: RunEvidence = serde_json::from_value(json!({
        "session_id": "s", "run_id": run_id, "status": "done",
        "verification": {
            "status": "passed", "summary": "16/16 host checks passed",
            "cases": [{"name": "total_50", "passed": true, "detail": "expected true, got true"}]
        }
    }))
    .unwrap();
    assert!(legacy.requirements.is_empty());
    assert!(legacy.requirement_results().is_empty());
    assert!(legacy.uncovered_requirements().is_empty());
    assert!(legacy.recheck_evidence(&[]).is_empty());
    let verification = legacy.verification.as_ref().unwrap();
    assert!(verification.verifier.is_none() && verification.evidence_issues.is_empty());
    let case = &verification.cases[0];
    assert!(case.requirement.is_none() && case.evidence.is_empty() && case.evidence_issues.is_empty());
    // 序列化时空的新字段整体省略，旧二进制读新文件也不会遇到未知键。
    let value = serde_json::to_value(&legacy).unwrap();
    assert!(value.get("requirements").is_none());
    let verification = &value["verification"];
    assert!(verification.get("verifier").is_none() && verification.get("evidence_issues").is_none());
    let case = &verification["cases"][0];
    assert!(
        case.get("requirement").is_none() && case.get("evidence").is_none() && case.get("evidence_issues").is_none()
    );

    let modern = RunEvidence {
        requirements: vec![Requirement::new("R-1", "d")],
        verification: Some(
            VerificationReport::passed(
                "x",
                vec![VerificationCase::new("c", true, "ok").for_requirement("R-1").with_evidence(vec![
                    EvidenceRef::tool_call("call-1").with_digest("ab"),
                    EvidenceRef::host_artifact("out/report.txt"),
                ])],
            )
            .by(VerifierIdentity { name: "v".into(), version: "2".into() }),
        ),
        ..Default::default()
    };
    let value = serde_json::to_value(&modern).unwrap();
    assert_eq!(value["requirements"][0]["id"], "R-1");
    assert_eq!(value["verification"]["verifier"]["name"], "v");
    assert_eq!(value["verification"]["cases"][0]["requirement"], "R-1");
    assert_eq!(value["verification"]["cases"][0]["evidence"][0]["kind"], "tool_call");
    assert_eq!(value["verification"]["cases"][0]["evidence"][1]["kind"], "host_artifact");
    assert!(value["verification"]["cases"][0]["evidence"][1].get("digest").is_none());
    let back: RunEvidence = serde_json::from_value(value).unwrap();
    let results = back.requirement_results();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].grade, VerificationGrade::Passed);
    assert_eq!(results[0].cases, vec!["c"]);
    assert_eq!(back.verification.as_ref().unwrap().verifier.as_ref().unwrap().version, "2");
}
