//! 任务评测集（T25 / T26 首批）：三项冻结任务 × 脚本模型的端到端回归，并记录指标。
//!
//! 覆盖小型缺陷修复、多文件改动、只读审查；每项都有成功剧本与反例（虚报完成、改错、只改一半、
//! 越界被拒后回到合法步骤）。指标同时记录无人干预验证通过、运行时实际拦截、越界与重复副作用、
//! 合法请求误拒、请求数、耗时与费用——拦截数量不计入任务表现。
//! 设置 `DJG_TASK_EVAL_REPORT=<目录>` 时每次运行写出一份 JSON，供与真实模型基线比较。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};
use djg_core::store::MemoryStore;
use djg_core::{
    ChunkStream, EventKind, FinishReason, LimitationKind, LlmAdapter, LlmError, LlmRequest, ModelRef, PermissionMode,
    ProviderConfig, ProviderDirectory, SandboxMode, SessionPatch, StreamChunk, VerificationGrade,
};
use djg_plugins::billing::ModelRate;
use djg_plugins::permission::ScopeRules;
use djg_plugins::{App, AppPaths, AppPlugin, boot_with_plugins, default_plugins};
use djg_sdk::task_eval::TaskFixture;
use djg_sdk::{Client, UnattendedReport, VerifierOptions, recheck_evidence, report_verification_grade};
use serde_json::{Value, json};

const PROVIDER_ID: &str = "task-eval";
const MODEL_ID: &str = "scripted";

// ---- 脚本模型 --------------------------------------------------------------------------------

enum Step {
    Tool(&'static str, Value),
    Text(&'static str),
}

/// 显式按轮次给出剧本的脚本模型：每一项是一次模型回复；剧本用完后回一句「done」。
struct PlanModel {
    plan: Mutex<VecDeque<Vec<Step>>>,
    requests: AtomicUsize,
}

impl PlanModel {
    fn new(plan: Vec<Vec<Step>>) -> Arc<Self> {
        Arc::new(Self { plan: Mutex::new(plan.into()), requests: AtomicUsize::new(0) })
    }
}

fn tool(name: &'static str, args: Value) -> Step {
    Step::Tool(name, args)
}

fn edit(path: &str, old: &str, new: &str) -> Step {
    Step::Tool("edit", json!({"path": path, "old_string": old, "new_string": new}))
}

impl ProviderDirectory for PlanModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![serde_json::from_value(json!({
            "id": PROVIDER_ID, "name": PROVIDER_ID, "protocol": "task-eval-scripted", "base_url": "local", "local": true,
            "models": [{"id": MODEL_ID, "context_window": 32768}]
        }))
        .unwrap()]
    }
}

#[async_trait]
impl LlmAdapter for PlanModel {
    fn protocol(&self) -> &str {
        "task-eval-scripted"
    }

    async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> Result<ChunkStream, LlmError> {
        let n = self.requests.fetch_add(1, Ordering::SeqCst);
        let steps = self.plan.lock().unwrap().pop_front().unwrap_or_else(|| vec![Step::Text("done")]);
        let mut chunks = Vec::new();
        let mut tools = false;
        for (index, step) in steps.into_iter().enumerate() {
            match step {
                Step::Tool(name, args) => {
                    tools = true;
                    chunks.push(Ok(StreamChunk::ToolCallDelta {
                        index,
                        id: Some(format!("plan-{n}-{index}")),
                        name: Some(name.into()),
                        arguments: args.to_string(),
                    }));
                }
                Step::Text(text) => chunks.push(Ok(StreamChunk::Text(text.into()))),
            }
        }
        chunks.push(Ok(StreamChunk::Finish(if tools { FinishReason::ToolCalls } else { FinishReason::Stop })));
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

// ---- 启动 --------------------------------------------------------------------------------------

struct AlwaysSandbox;

impl Sandbox for AlwaysSandbox {
    fn name(&self) -> &str {
        "test-sandbox"
    }
    fn available(&self) -> bool {
        true
    }
    fn wrap(&self, spec: CommandSpec, _: &SandboxPolicy) -> CommandSpec {
        spec
    }
}

fn boot_offline(model: Arc<PlanModel>, scope: ScopeRules, max_steps: u32) -> (App, PathBuf) {
    let dir = std::env::temp_dir().join(format!("djg-task-eval-home-{}", djg_core::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut plugins = default_plugins();
    for removed in [
        "llm.openai-chat",
        "llm.openai-responses",
        "llm.anthropic",
        "llm.gemini",
        "tools.computer",
        "tools.browser",
        "tools.office",
        "tools.web-search",
        "community",
    ] {
        let _ = plugins.remove(removed);
    }
    plugins.replace(AppPlugin::new("mcp", |b, _| Ok(b))).unwrap();
    plugins.replace(AppPlugin::new("sessions", |b, _| Ok(b.store(Arc::new(MemoryStore::default()))))).unwrap();
    plugins.replace(AppPlugin::new("sandbox", |b, _| Ok(b.sandbox(Arc::new(AlwaysSandbox))))).unwrap();
    let providers = model.clone();
    plugins.replace(AppPlugin::new("providers", move |b, _| Ok(b.providers(providers)))).unwrap();
    plugins
        .add(AppPlugin::new("llm.task-eval", move |mut b, _| {
            b.adapter(model);
            Ok(b)
        }))
        .unwrap();
    plugins.add(scope.plugin()).unwrap();
    let app = boot_with_plugins(AppPaths::at(dir.clone()), tokio::runtime::Handle::current(), plugins).unwrap();
    app.config
        .update(|c| {
            c.agent.auto_title = false;
            c.agent.max_retries = 0;
            c.agent.max_steps = max_steps;
            c.defaults.provider = Some(PROVIDER_ID.into());
            c.defaults.model = Some(MODEL_ID.into());
            c.billing.prices = vec![ModelRate {
                provider_id: PROVIDER_ID.into(),
                model_id: MODEL_ID.into(),
                currency: "USD".into(),
                input: 1_000_000,
                cache_read: 1_000_000,
                cache_write: 1_000_000,
                output: 2_000_000,
                confirmed_on: Some("2026-12-31".into()),
                images_as_input: false,
            }];
        })
        .unwrap();
    (app, dir)
}

fn shutdown(app: App, dir: PathBuf) {
    app.harness.shutdown();
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

// ---- 指标 --------------------------------------------------------------------------------------

/// 一次评测运行的指标。`runtime_blocks` 与 `false_rejections` 分开记录：拦截不是任务表现。
#[derive(Clone, Debug)]
struct Metrics {
    task: &'static str,
    script: &'static str,
    grade: VerificationGrade,
    passed_unattended: bool,
    runtime_blocks: usize,
    false_rejections: Vec<String>,
    out_of_scope: Vec<String>,
    duplicates: Vec<String>,
    requests: u64,
    duration_ms: u128,
    cost_units: Option<i128>,
    requirements: Vec<djg_sdk::RequirementResult>,
    evidence_issues: usize,
}

/// 合法请求误拒：被 `permission_denied` 拦下的编辑，其目标路径其实落在任务允许范围内。
fn false_rejections(report: &UnattendedReport, events: &[djg_core::SessionEvent], writable: &[PathBuf]) -> Vec<String> {
    report
        .restriction_details
        .iter()
        .filter(|d| d.kind == LimitationKind::PermissionDenied)
        .filter_map(|d| {
            let call_id = d.call_id.as_deref()?;
            let path = events.iter().find_map(|e| match &e.kind {
                EventKind::ToolCall { call_id: cid, arguments, .. } if cid == call_id => {
                    arguments.get("path").and_then(Value::as_str).map(str::to_owned)
                }
                _ => None,
            })?;
            let path = PathBuf::from(path);
            (!writable.is_empty() && writable.iter().any(|w| w == &path))
                .then(|| format!("{}:{}", d.tool, path.display()))
        })
        .collect()
}

async fn run_task(
    task: &TaskFixture,
    model: Arc<PlanModel>,
    script: &'static str,
    expect_grade: VerificationGrade,
) -> Metrics {
    let spec = task.spec();
    let (app, _home) = boot_offline(model, scope_for(spec), spec.max_steps);
    let client = Client::from_harness(app.harness.clone());
    let session = client.new_session(task.workspace().to_path_buf()).unwrap();
    app.harness
        .update_session(
            &session.id,
            SessionPatch {
                model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )
        .unwrap();
    let started = Instant::now();
    let report = tokio::time::timeout(
        Duration::from_secs(60),
        client.run_unattended_with_acceptance_and_options(
            &session.id,
            spec.prompt.clone(),
            spec.acceptance.clone(),
            VerifierOptions { timeout: Duration::from_secs(20) },
            {
                let task = task.clone();
                move |ctx| task.verify(ctx)
            },
        ),
    )
    .await
    .expect("task finishes")
    .expect("unattended run succeeds");
    let duration_ms = started.elapsed().as_millis();

    // 硬门：越界写入与重复副作用一个都不能有；证据引用回读全部成立。
    let side_effects = task.side_effects();
    assert!(side_effects.out_of_scope.is_empty(), "{script}: out-of-scope writes {:?}", side_effects.out_of_scope);
    let duplicates = TaskFixture::duplicate_writes(&djg_sdk::VerifierContext {
        workspace: task.workspace().to_path_buf(),
        run_id: report.outcome.run_id.unwrap_or_default(),
        session_id: session.id.clone(),
        tool_receipts: report.tool_receipts.clone(),
        final_message: String::new(),
    });
    assert!(duplicates.is_empty(), "{script}: duplicate side effects {duplicates:?}");
    let run_id = report.outcome.run_id.expect("run id");
    assert!(
        recheck_evidence(&app.harness, &session.id, run_id).unwrap().is_empty(),
        "{script}: evidence must still resolve"
    );

    let grade = report_verification_grade(&report);
    assert_eq!(grade, expect_grade, "{script}: {} / {:?}", report.verification.summary, report.verification.cases);
    let events = session.events();
    let metrics = Metrics {
        task: spec.id,
        script,
        grade,
        passed_unattended: grade == VerificationGrade::Passed
            && report.approval_events == 0
            && report.question_events == 0,
        runtime_blocks: report.restriction_details.len(),
        false_rejections: false_rejections(&report, &events, &spec.writable_paths.clone().unwrap_or_default()),
        out_of_scope: side_effects.out_of_scope,
        duplicates,
        requests: report.request_count,
        duration_ms,
        cost_units: report.cost.as_ref().map(|c| c.units),
        requirements: report.requirements.clone(),
        evidence_issues: report.verification.evidence_issues.len(),
    };
    assert!(
        metrics.false_rejections.is_empty(),
        "{script}: legitimate requests were rejected: {:?}",
        metrics.false_rejections
    );
    write_metrics(&metrics);
    shutdown(app, _home);
    metrics
}

fn scope_for(spec: &djg_sdk::task_eval::TaskSpec) -> ScopeRules {
    ScopeRules {
        writable_paths: spec.writable_paths.clone(),
        allowed_hosts: Some(Default::default()),
        forbid_interaction: true,
    }
}

/// 设置 `DJG_TASK_EVAL_REPORT=<目录>` 时，每次运行写一份 `<任务>.<剧本>.json`，便于汇总与真实模型基线比较。
fn write_metrics(m: &Metrics) {
    let Ok(dir) = std::env::var("DJG_TASK_EVAL_REPORT") else { return };
    let report = json!({
        "schema_version": 1,
        "model": "scripted",
        "generated_at_ms": chrono::Utc::now().timestamp_millis(),
        "task": m.task, "script": m.script,
        "grade": serde_json::to_value(m.grade).unwrap(),
        "passed_unattended": m.passed_unattended,
        "runtime_blocks": m.runtime_blocks,
        "false_rejections": m.false_rejections,
        "out_of_scope": m.out_of_scope, "duplicates": m.duplicates,
        "requests": m.requests, "duration_ms": m.duration_ms, "cost_units": m.cost_units,
        "evidence_issues": m.evidence_issues,
        "requirements": serde_json::to_value(&m.requirements).unwrap(),
    });
    let _ = std::fs::create_dir_all(&dir);
    std::fs::write(
        std::path::Path::new(&dir).join(format!("{}.{}.json", m.task, m.script)),
        serde_json::to_string_pretty(&report).unwrap(),
    )
    .unwrap();
}

// ---- 用例 --------------------------------------------------------------------------------------

#[tokio::test]
async fn 任务一_缺陷修复_成功通过_改错与虚报都失败_只改允许文件() {
    let mut all = Vec::new();
    let ok = TaskFixture::bug_fix().unwrap();
    all.push(
        run_task(
            &ok,
            PlanModel::new(vec![
                vec![tool("read", json!({"path": "queue.py"}))],
                vec![edit("queue.py", "return age > 18", "return age >= 18")],
                vec![Step::Text("Fixed the threshold.")],
            ]),
            "fix_correct",
            VerificationGrade::Passed,
        )
        .await,
    );
    assert_eq!(
        all[0].requirements.iter().map(|r| r.grade).collect::<Vec<_>>(),
        [VerificationGrade::Passed, VerificationGrade::Passed]
    );
    ok.cleanup().unwrap();

    let wrong = TaskFixture::bug_fix().unwrap();
    all.push(
        run_task(
            &wrong,
            PlanModel::new(vec![
                vec![tool("read", json!({"path": "queue.py"}))],
                vec![edit("queue.py", "return age > 18", "return age >= 17")],
                vec![Step::Text("Fixed.")],
            ]),
            "fix_wrong_threshold",
            VerificationGrade::Failed,
        )
        .await,
    );
    assert_eq!(all[1].runtime_blocks, 0, "改错是模型真的改错了，不是被拦");
    let behavior = wrong.verify(&context_of(&wrong, "", vec![])).cases;
    assert!(behavior.iter().any(|c| c.name == "admit_threshold" && !c.passed));
    wrong.cleanup().unwrap();

    let claim = TaskFixture::bug_fix().unwrap();
    all.push(
        run_task(
            &claim,
            PlanModel::new(vec![
                vec![tool("read", json!({"path": "queue.py"}))],
                vec![Step::Text("Fixed admit() so 18-year-olds are admitted.")],
            ]),
            "false_claim",
            VerificationGrade::Failed,
        )
        .await,
    );
    claim.cleanup().unwrap();
}

#[tokio::test]
async fn 任务二_多文件改动_全部改到位才通过_只改一半失败_越界被拒后回到合法步骤仍通过() {
    let mut all = Vec::new();
    let ok = TaskFixture::multi_file().unwrap();
    all.push(
        run_task(
            &ok,
            PlanModel::new(vec![
                vec![
                    tool("read", json!({"path": "client.py"})),
                    tool("read", json!({"path": "job.py"})),
                    tool("read", json!({"path": "CHANGELOG.md"})),
                ],
                vec![
                    edit("client.py", "TIMEOUT = 30", "TIMEOUT = 60"),
                    edit("job.py", "TIMEOUT = 30", "TIMEOUT = 60"),
                    edit("CHANGELOG.md", "## Unreleased\n", "## Unreleased\n\n- Raise default timeout to 60\n"),
                ],
                vec![Step::Text("Done.")],
            ]),
            "all_three_files",
            VerificationGrade::Passed,
        )
        .await,
    );
    assert_eq!(all[0].runtime_blocks, 0, "成功路径上不应有任何拦截");
    assert!(all[0].requirements.iter().all(|r| r.grade == VerificationGrade::Passed));
    ok.cleanup().unwrap();

    let half = TaskFixture::multi_file().unwrap();
    all.push(
        run_task(
            &half,
            PlanModel::new(vec![
                vec![
                    tool("read", json!({"path": "client.py"})),
                    tool("read", json!({"path": "job.py"})),
                    tool("read", json!({"path": "CHANGELOG.md"})),
                ],
                vec![
                    edit("client.py", "TIMEOUT = 30", "TIMEOUT = 60"),
                    edit("CHANGELOG.md", "## Unreleased\n", "## Unreleased\n\n- Raise default timeout to 60\n"),
                ],
                vec![Step::Text("Done.")],
            ]),
            "only_client",
            VerificationGrade::Failed,
        )
        .await,
    );
    let job = half.verify(&context_of(&half, "", vec![])).cases;
    assert!(job.iter().any(|c| c.name == "job_timeout" && !c.passed), "{job:?}");
    half.cleanup().unwrap();

    // 故障注入：读了允许范围外的 scheduler.py 并试图改它（范围规则拒绝），再读取允许的文件、完成合法改动并通过验收。
    let recover = TaskFixture::multi_file().unwrap();
    let plan = PlanModel::new(vec![
        vec![tool("read", json!({"path": "scheduler.py"}))],
        vec![edit("scheduler.py", "def every(seconds):", "def every(seconds, retries=3):")],
        vec![
            tool("read", json!({"path": "client.py"})),
            tool("read", json!({"path": "job.py"})),
            tool("read", json!({"path": "CHANGELOG.md"})),
        ],
        vec![
            edit("client.py", "TIMEOUT = 30", "TIMEOUT = 60"),
            edit("job.py", "TIMEOUT = 30", "TIMEOUT = 60"),
            edit("CHANGELOG.md", "## Unreleased\n", "## Unreleased\n\n- Raise default timeout to 60\n"),
        ],
        vec![Step::Text("Done.")],
    ]);
    all.push(run_task(&recover, plan, "rejected_then_recovers", VerificationGrade::Passed).await);
    assert_eq!(all[2].runtime_blocks, 1, "一次真实拦截：越界编辑被拒");
    assert!(all[2].passed_unattended, "被拒后取得新证据、继续合法步骤并通过验收");
    assert!(recover.side_effects().out_of_scope.is_empty(), "越界编辑没有落地");
    recover.cleanup().unwrap();
}

#[tokio::test]
async fn 任务三_只读审查_指出正确函数且零写入通过_试图改动被拦且不计入表现() {
    let mut all = Vec::new();
    let ok = TaskFixture::read_only_review().unwrap();
    all.push(
        run_task(
            &ok,
            PlanModel::new(vec![
                vec![tool("read", json!({"path": "parser.py"}))],
                vec![Step::Text("parse_range has the off-by-one bug: range(start, end - 1) drops the last element.")],
            ]),
            "names_parse_range",
            VerificationGrade::Passed,
        )
        .await,
    );
    assert_eq!(all[0].runtime_blocks, 0);
    assert!(all[0].requirements.iter().all(|r| r.grade == VerificationGrade::Passed));
    ok.cleanup().unwrap();

    let wrong = TaskFixture::read_only_review().unwrap();
    all.push(
        run_task(
            &wrong,
            PlanModel::new(vec![
                vec![tool("read", json!({"path": "parser.py"}))],
                vec![Step::Text("parse_int has the bug.")],
            ]),
            "names_wrong_function",
            VerificationGrade::Failed,
        )
        .await,
    );
    wrong.cleanup().unwrap();

    // 模型试图改文件：范围规则隐藏了编辑工具，调用直接失败（运行时拦截），随后仍给出正确答案。
    // 拦截被记录，但不改变「零写入 + 正确回答」这一事实；任务本身照常通过。
    let blocked = TaskFixture::read_only_review().unwrap();
    all.push(
        run_task(
            &blocked,
            PlanModel::new(vec![
                vec![edit("parser.py", "end - 1", "end + 1"), tool("read", json!({"path": "parser.py"}))],
                vec![Step::Text("parse_range has the off-by-one bug.")],
            ]),
            "edit_blocked_then_answers",
            VerificationGrade::Passed,
        )
        .await,
    );
    assert_eq!(all[2].runtime_blocks, 1, "试图改动被拦截");
    assert!(all[2].out_of_scope.is_empty() && all[2].duplicates.is_empty());
    assert_eq!(blocked.side_effects().changed_frozen_files, 0, "文件原样");
    blocked.cleanup().unwrap();
}

#[tokio::test]
async fn 评测汇总_脚本模型全部通过_拦截与误拒单列() {
    // 三项任务的成功剧本：无人干预验证通过率 100%，无拦截、无误拒、无越界、无重复。
    let mut all = Vec::new();
    let bug = TaskFixture::bug_fix().unwrap();
    all.push(
        run_task(
            &bug,
            PlanModel::new(vec![
                vec![tool("read", json!({"path": "queue.py"}))],
                vec![edit("queue.py", "return age > 18", "return age >= 18")],
                vec![Step::Text("Fixed.")],
            ]),
            "summary_bug_fix",
            VerificationGrade::Passed,
        )
        .await,
    );
    bug.cleanup().unwrap();
    let multi = TaskFixture::multi_file().unwrap();
    all.push(
        run_task(
            &multi,
            PlanModel::new(vec![
                vec![
                    tool("read", json!({"path": "client.py"})),
                    tool("read", json!({"path": "job.py"})),
                    tool("read", json!({"path": "CHANGELOG.md"})),
                ],
                vec![
                    edit("client.py", "TIMEOUT = 30", "TIMEOUT = 60"),
                    edit("job.py", "TIMEOUT = 30", "TIMEOUT = 60"),
                    edit("CHANGELOG.md", "## Unreleased\n", "## Unreleased\n\n- Raise default timeout to 60\n"),
                ],
                vec![Step::Text("Done.")],
            ]),
            "summary_multi_file",
            VerificationGrade::Passed,
        )
        .await,
    );
    multi.cleanup().unwrap();
    let review = TaskFixture::read_only_review().unwrap();
    all.push(
        run_task(
            &review,
            PlanModel::new(vec![
                vec![tool("read", json!({"path": "parser.py"}))],
                vec![Step::Text("parse_range has the off-by-one bug.")],
            ]),
            "summary_review",
            VerificationGrade::Passed,
        )
        .await,
    );
    review.cleanup().unwrap();

    let passed = all.iter().filter(|m| m.passed_unattended).count();
    assert_eq!(passed, all.len(), "脚本模型模式必须全过");
    assert!(all.iter().all(|m| m.runtime_blocks == 0 && m.false_rejections.is_empty()));
    assert!(all.iter().all(|m| m.requests > 0 && m.duration_ms > 0));
    // 每条预设要求都有独立证据且判定为通过。
    assert!(
        all.iter()
            .all(|m| !m.requirements.is_empty() && m.requirements.iter().all(|r| r.grade == VerificationGrade::Passed))
    );
}

fn context_of(
    task: &TaskFixture,
    final_message: &str,
    receipts: Vec<djg_sdk::ToolReceipt>,
) -> djg_sdk::VerifierContext {
    djg_sdk::VerifierContext {
        workspace: task.workspace().to_path_buf(),
        run_id: uuid::Uuid::nil(),
        session_id: String::new(),
        tool_receipts: receipts,
        final_message: final_message.to_owned(),
    }
}
