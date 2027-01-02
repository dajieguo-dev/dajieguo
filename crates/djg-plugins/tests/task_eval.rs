//! P1 固定 10 任务离线评测集（脚本模型随 `cargo test` 在 CI 离线执行，无需任何 API Key 或外网）。
//!
//! 每个任务从 `tests/fixtures/task_eval/<task_id>/workspace/` 复制冻结初始工作区到临时目录；
//! 宿主验证规则存于 `<task_id>/verify_spec.json`，运行时放在工作区之外的 `host-only/` 目录并由
//! `manifest.json` 中的 `verify_spec_sha256` 钉住哈希，模型不可写（`ScopeRules.writable_paths` 白名单）。
//! 模型自述成功不作为通过依据；运行终态（`RunOutcome`）与宿主独立验证四档结论
//! （`Passed` / `Failed` / `Unverified` / `NeedsReview`）分开精确断言。
//!
//! 真实模型基线 runner 为 `scripts/eval_live.py`，复用同一 `manifest.json` 与 `verify_spec.json` 检查逻辑。
//! 本评测集与 `benchmarks/strategy-bench` 微基准完全解耦（不依赖其场景或默认策略断言）。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use calamine::{Data, Reader, open_workbook_auto};
use djg_core::recovery::{RecoveryAction, WriteExpectation, WriteIntentRecord, begin_write_intent};
use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};
use djg_core::{FailureKind, ModelRef, PermissionMode, RuntimeSettings, SessionPatch, Usage};
use djg_plugins::billing::{BudgetMode, Limit, ModelRate};
use djg_plugins::config::AppMode;
use djg_plugins::permission::ScopeRules;
use djg_plugins::{App, AppPaths, AppPlugin, boot_with_plugins, default_plugins};
use djg_sdk::{
    ChunkStream, Client, FinishReason, LlmAdapter, LlmError, LlmRequest, ModelInfo, ProviderConfig, ProviderDirectory,
    RunStatus, StreamChunk, VerificationCase, VerificationReport, VerificationStatus,
};
use serde_json::{Value, json};

const SCRIPT_PROVIDER: &str = "eval-scripted";
const SCRIPT_MODEL: &str = "scripted";
const SCRIPT_PROTOCOL: &str = "eval-scripted";

fn ensure_isolated_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("djg-task-eval-home-{}", djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        // SAFETY: Once 保证测试进程内只设置一次，且指向独立临时目录，绝不触碰真实 ~/.dajieguo。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        ensure_isolated_home();
        let dir =
            std::env::temp_dir().join(format!("djg-task-eval-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/task_eval")
}

fn load_manifest() -> Value {
    let raw = fs::read_to_string(fixtures_dir().join("manifest.json")).unwrap();
    serde_json::from_str(&raw).unwrap()
}

struct AlwaysSandbox;
impl Sandbox for AlwaysSandbox {
    fn name(&self) -> &str {
        "eval-sandbox"
    }
    fn available(&self) -> bool {
        true
    }
    fn wrap(&self, spec: CommandSpec, _: &SandboxPolicy) -> CommandSpec {
        spec
    }
}

fn mock_rate() -> ModelRate {
    ModelRate {
        provider_id: SCRIPT_PROVIDER.into(),
        model_id: SCRIPT_MODEL.into(),
        currency: "USD".into(),
        input: 1_000_000,
        cache_read: 1_000_000,
        cache_write: 1_000_000,
        output: 2_000_000,
        confirmed_on: Some("2027-01-01".into()),
        images_as_input: false,
    }
}

#[derive(Clone)]
struct PlannedCall {
    tool: String,
    args: Value,
}

#[derive(Clone)]
struct ScriptStep {
    text: String,
    calls: Vec<PlannedCall>,
}

fn parse_steps(spec: &Value) -> (Vec<ScriptStep>, bool) {
    let steps = spec["script"]
        .as_array()
        .expect("script steps")
        .iter()
        .map(|s| {
            let calls = s["calls"]
                .as_array()
                .map(|cs| {
                    cs.iter()
                        .map(|c| PlannedCall { tool: c["tool"].as_str().unwrap().to_owned(), args: c["args"].clone() })
                        .collect()
                })
                .unwrap_or_default();
            ScriptStep { text: s["text"].as_str().unwrap_or("").to_owned(), calls }
        })
        .collect();
    (steps, spec["repeat_tail"].as_bool().unwrap_or(false))
}

struct EvalScriptModel {
    steps: Vec<ScriptStep>,
    repeat_tail: bool,
    requests: AtomicUsize,
    call_seq: AtomicU64,
    tool_names_seen: Mutex<BTreeSet<String>>,
    evidence_marker: Option<String>,
    saw_evidence: AtomicBool,
    usage: Option<Usage>,
}

impl EvalScriptModel {
    fn new(spec: &Value) -> Arc<Self> {
        let (steps, repeat_tail) = parse_steps(spec);
        Arc::new(Self {
            steps,
            repeat_tail,
            requests: AtomicUsize::new(0),
            call_seq: AtomicU64::new(0),
            tool_names_seen: Mutex::new(BTreeSet::new()),
            evidence_marker: spec["evidence_marker"].as_str().map(str::to_owned),
            saw_evidence: AtomicBool::new(false),
            usage: Some(Usage {
                input_tokens: 120,
                output_tokens: 40,
                cache_read_tokens: 0,
                cache_read_reported: Some(true),
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
        })
    }

    fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn provider_config() -> ProviderConfig {
        ProviderConfig {
            id: SCRIPT_PROVIDER.into(),
            name: "Task Eval Scripted Mock".into(),
            protocol: SCRIPT_PROTOCOL.into(),
            base_url: "http://127.0.0.1".into(),
            api_key: Some("mock-local-key".into()),
            api_key_env: None,
            headers: Default::default(),
            model_headers: Default::default(),
            keys: Vec::new(),
            models: vec![ModelInfo {
                id: SCRIPT_MODEL.into(),
                name: Some("Task Eval Scripted".into()),
                context_window: Some(256_000),
                max_output_tokens: Some(2048),
                listed_max_output_tokens: None,
                reasoning: false,
                images: false,
                tools: true,
                reasoning_efforts: Vec::new(),
                input_price_per_m: None,
                output_price_per_m: None,
            }],
            local: true,
            quirks: Default::default(),
        }
    }
}

impl ProviderDirectory for EvalScriptModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![Self::provider_config()]
    }
}

#[async_trait]
impl LlmAdapter for EvalScriptModel {
    fn protocol(&self) -> &str {
        SCRIPT_PROTOCOL
    }

    async fn list_models(&self, _: &ProviderConfig) -> std::result::Result<Vec<ModelInfo>, LlmError> {
        Ok(Self::provider_config().models)
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        let idx = self.requests.fetch_add(1, Ordering::SeqCst);
        for t in &request.tools {
            self.tool_names_seen.lock().unwrap().insert(t.name.clone());
        }
        if let Some(marker) = &self.evidence_marker
            && serde_json::to_string(&request.messages).unwrap_or_default().contains(marker)
        {
            self.saw_evidence.store(true, Ordering::SeqCst);
        }
        let chosen = self.steps.get(idx).or_else(|| if self.repeat_tail { self.steps.last() } else { None });
        let (text, calls) = match chosen {
            Some(step) => (step.text.clone(), step.calls.clone()),
            None => ("Script finished.".to_owned(), Vec::new()),
        };
        let mut chunks: Vec<std::result::Result<StreamChunk, LlmError>> = Vec::new();
        if !text.is_empty() {
            chunks.push(Ok(StreamChunk::Text(text)));
        }
        let has_calls = !calls.is_empty();
        for (index, call) in calls.into_iter().enumerate() {
            let id = format!("eval-call-{}", self.call_seq.fetch_add(1, Ordering::Relaxed) + 1);
            chunks.push(Ok(StreamChunk::ToolCallDelta {
                index,
                id: Some(id),
                name: Some(call.tool),
                arguments: call.args.to_string(),
            }));
        }
        if let Some(u) = self.usage {
            chunks.push(Ok(StreamChunk::Usage(u)));
        }
        chunks.push(Ok(StreamChunk::Finish(if has_calls { FinishReason::ToolCalls } else { FinishReason::Stop })));
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let target = dst.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir_recursive(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct AltSettings {
    max_steps: Option<u32>,
    max_parallel_tools: Option<usize>,
}

fn apply_alt(settings: &mut RuntimeSettings, alt: AltSettings) {
    if let Some(ms) = alt.max_steps {
        settings.max_steps = settings.max_steps.min(ms);
    }
    if let Some(mp) = alt.max_parallel_tools {
        settings.max_parallel_tools = settings.max_parallel_tools.min(mp);
    }
}

fn boot_task_app(model: Arc<EvalScriptModel>, spec: &Value, root: &Path, alt: Option<AltSettings>) -> App {
    let ws = root.join("workspace");
    let mut plugins = default_plugins();
    for removed in [
        "llm.openai-chat",
        "llm.openai-responses",
        "llm.anthropic",
        "llm.gemini",
        "tools.computer",
        "tools.browser",
        "tools.web-search",
        "community",
    ] {
        let _ = plugins.remove(removed);
    }
    if spec["app_mode"].as_str() != Some("work") {
        let _ = plugins.remove("tools.office");
    }
    plugins.replace(AppPlugin::new("mcp", |b, _| Ok(b))).unwrap();
    plugins.replace(AppPlugin::new("sandbox", |b, _| Ok(b.sandbox(Arc::new(AlwaysSandbox))))).unwrap();
    let providers = model.clone();
    plugins.replace(AppPlugin::new("providers", move |b, _| Ok(b.providers(providers)))).unwrap();
    plugins
        .add(AppPlugin::new("llm.eval-scripted", move |mut b, _| {
            b.adapter(model);
            Ok(b)
        }))
        .unwrap();

    let writable: Vec<PathBuf> =
        spec["writable_paths"].as_array().unwrap().iter().map(|p| ws.join(p.as_str().unwrap())).collect();
    let scope =
        ScopeRules { writable_paths: Some(writable), allowed_hosts: Some(BTreeSet::new()), forbid_interaction: true };
    plugins.add(scope.plugin()).unwrap();
    if let Some(alt) = alt {
        plugins
            .replace(AppPlugin::new("settings", move |b, s| {
                let config = s.config.clone();
                Ok(b.settings(move || {
                    let mut r = config.runtime_settings();
                    apply_alt(&mut r, alt);
                    r
                }))
            }))
            .unwrap();
    }

    let app = boot_with_plugins(AppPaths::at(root.join("data")), tokio::runtime::Handle::current(), plugins).unwrap();
    let max_steps = spec["limits"]["max_steps"].as_u64().unwrap() as u32;
    let turn_timeout = spec["limits"]["turn_timeout_secs"].as_u64().unwrap_or(60);
    let budget_micros = spec["budget_micros"].as_u64();
    let work_mode = spec["app_mode"].as_str() == Some("work");
    app.config
        .update(|c| {
            c.agent.auto_title = false;
            c.agent.max_retries = 0;
            c.agent.max_steps = max_steps;
            c.agent.turn_timeout_secs = turn_timeout;
            c.defaults.provider = Some(SCRIPT_PROVIDER.into());
            c.defaults.model = Some(SCRIPT_MODEL.into());
            c.billing.prices = vec![mock_rate()];
            if let Some(micros) = budget_micros {
                c.billing.run_limit =
                    Some(Limit { currency: "USD".into(), amount_micros: micros, mode: BudgetMode::Stop });
            }
            if work_mode {
                // 办公模式必须先指定临时目录，绝不往真实 ~/Documents/大结果 建目录。
                c.workspace.default_dir = Some(ws.to_string_lossy().into_owned());
                c.ui.app_mode = Some(AppMode::Work);
            }
        })
        .unwrap();
    if work_mode {
        assert_eq!(app.config.default_workspace(), ws, "办公默认目录必须指向临时工作区");
        assert!(app.config.default_workspace().starts_with(root));
    }
    app
}

// ---------------------------------------------------------------- 宿主独立验证（与 eval_live.py 同规则）

fn values_equal(a: &Value, b: &Value) -> bool {
    if a.is_number() && b.is_number() {
        return (a.as_f64().unwrap_or(f64::NAN) - b.as_f64().unwrap_or(f64::NAN)).abs() < 1e-9;
    }
    a == b
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

fn docx_text(path: &Path) -> std::io::Result<String> {
    let file = File::open(path)?;
    let mut archive = zip::ZipArchive::new(file).map_err(std::io::Error::other)?;
    let mut xml = String::new();
    archive.by_name("word/document.xml").map_err(std::io::Error::other)?.read_to_string(&mut xml)?;
    let mut out = String::new();
    let mut rest = xml.as_str();
    while let Some(start) = rest.find("<w:t") {
        let after_tag = rest[start..].find('>').map(|p| start + p + 1);
        let Some(after_tag) = after_tag else { break };
        let after = &rest[after_tag..];
        let Some(end) = after.find("</w:t>") else { break };
        out.push_str(&xml_unescape(&after[..end]));
        rest = &after[end + 5..];
    }
    Ok(out)
}

fn a1_to_rc(cell: &str) -> Option<(u32, u32)> {
    let col_letters: String = cell.chars().take_while(|c| c.is_ascii_alphabetic()).collect();
    let row_digits: String = cell.chars().skip_while(|c| c.is_ascii_alphabetic()).collect();
    if col_letters.is_empty() || row_digits.is_empty() {
        return None;
    }
    let mut col = 0u32;
    for ch in col_letters.chars() {
        col = col * 26 + (ch.to_ascii_uppercase() as u32 - 'A' as u32 + 1);
    }
    let row: u32 = row_digits.parse().ok()?;
    Some((row.checked_sub(1)?, col - 1))
}

fn xlsx_cell_value(path: &Path, sheet: &str, cell: &str) -> Result<Value, String> {
    let mut wb = open_workbook_auto(path).map_err(|e| e.to_string())?;
    let name = if let Ok(idx) = sheet.parse::<usize>() {
        wb.sheet_names().get(idx).cloned().ok_or_else(|| format!("sheet index {idx} missing"))?
    } else {
        sheet.to_owned()
    };
    let range = wb.worksheet_range(&name).map_err(|e| e.to_string())?;
    let (r, c) = a1_to_rc(cell).ok_or_else(|| format!("bad cell {cell}"))?;
    let val = range.get_value((r, c));
    Ok(match val {
        Some(Data::Int(i)) => json!(i),
        Some(Data::Float(f)) if f.is_finite() => json!(f),
        Some(Data::Bool(b)) => json!(b),
        Some(Data::Empty) | None => Value::Null,
        Some(other) => Value::String(other.to_string()),
    })
}

fn dir_regular_file_count(dir: &Path) -> usize {
    let mut count = 0;
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    for e in entries.filter_map(Result::ok) {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            count += dir_regular_file_count(&e.path());
        } else if ft.is_file() {
            count += 1;
        }
    }
    count
}

fn python_interpreter() -> Option<&'static (String, Vec<String>)> {
    static PY: OnceLock<Option<(String, Vec<String>)>> = OnceLock::new();
    PY.get_or_init(|| {
        let mut candidates: Vec<(&str, Vec<String>)> = vec![("python3", vec![]), ("python", vec![])];
        if cfg!(windows) {
            candidates = vec![("python", vec![]), ("py", vec!["-3".into()]), ("python3", vec![])];
        }
        for (bin, prefix) in candidates {
            let probe = Command::new(bin).args(&prefix).arg("-c").arg("import sys").output();
            if probe.is_ok_and(|o| o.status.success()) {
                return Some((bin.to_owned(), prefix));
            }
        }
        None
    })
    .as_ref()
}

fn eval_check(ws: &Path, check: &Value) -> (String, bool, String) {
    let kind = check["kind"].as_str().unwrap_or("");
    let label = match check["path"].as_str() {
        Some(p) => format!("{kind}:{p}"),
        None => kind.to_owned(),
    };
    let path = ws.join(check["path"].as_str().unwrap_or(""));
    match kind {
        "file_text_eq" => match fs::read_to_string(&path) {
            Ok(text) => {
                let expected = check["text"].as_str().unwrap_or("");
                (label, text == expected, format!("len={} expected_len={}", text.len(), expected.len()))
            }
            Err(e) => (label, false, format!("read failed: {e}")),
        },
        "file_contains" => match fs::read_to_string(&path) {
            Ok(text) => {
                let needle = check["text"].as_str().unwrap_or("");
                let ok = text.contains(needle);
                (label, ok, format!("contains needle: {ok}"))
            }
            Err(e) => (label, false, format!("read failed: {e}")),
        },
        "file_not_contains" => match fs::read_to_string(&path) {
            Ok(text) => {
                let needle = check["text"].as_str().unwrap_or("");
                let ok = !text.contains(needle);
                (label, ok, format!("absent needle: {ok}"))
            }
            Err(e) => (label, false, format!("read failed: {e}")),
        },
        "file_sha256" => match fs::read(&path) {
            Ok(bytes) => {
                let actual = djg_core::sha256_hex(&bytes);
                let expected = check["sha256"].as_str().unwrap_or("");
                (label, actual == expected, format!("sha256={actual}"))
            }
            Err(e) => (label, false, format!("read failed: {e}")),
        },
        "json_field" => match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str::<Value>(&text) {
                Ok(doc) => {
                    let ptr = check["pointer"].as_str().unwrap_or("");
                    match doc.pointer(ptr) {
                        Some(actual) => {
                            let ok = values_equal(actual, &check["equals"]);
                            (label, ok, format!("actual={actual} expected={}", check["equals"]))
                        }
                        None => (label, false, format!("pointer {ptr} missing")),
                    }
                }
                Err(e) => (label, false, format!("invalid JSON: {e}")),
            },
            Err(e) => (label, false, format!("read failed: {e}")),
        },
        "dir_file_count" => {
            let actual = dir_regular_file_count(&path);
            let expected = check["count"].as_u64().unwrap_or(u64::MAX) as usize;
            (label, actual == expected, format!("actual={actual} expected={expected}"))
        }
        "docx_contains" => match docx_text(&path) {
            Ok(text) => {
                let needle = check["text"].as_str().unwrap_or("");
                let ok = text.contains(needle);
                (label, ok, format!("docx text len={} contains={ok}", text.len()))
            }
            Err(e) => (label, false, format!("docx open failed: {e}")),
        },
        "xlsx_cell" => {
            let sheet = check["sheet"].as_str().unwrap_or("");
            let cell = check["cell"].as_str().unwrap_or("");
            match xlsx_cell_value(&path, sheet, cell) {
                Ok(actual) => {
                    let ok = values_equal(&actual, &check["equals"]);
                    (label, ok, format!("cell {cell} actual={actual} expected={}", check["equals"]))
                }
                Err(e) => (label, false, format!("xlsx read failed: {e}")),
            }
        }
        "python_host_test" => {
            let Some((bin, prefix)) = python_interpreter() else {
                return (label, false, "no python interpreter found".into());
            };
            let code = check["code"].as_str().unwrap_or("");
            let expect_exit = check["expect_exit"].as_i64().unwrap_or(0) as i32;
            let run = Command::new(bin).args(prefix).arg("-I").arg("-c").arg(code).current_dir(ws).output();
            match run {
                Ok(out) => {
                    let code_exit = out.status.code().unwrap_or(-1);
                    (
                        label,
                        code_exit == expect_exit,
                        format!(
                            "exit={code_exit} stderr={}",
                            String::from_utf8_lossy(&out.stderr).chars().take(400).collect::<String>()
                        ),
                    )
                }
                Err(e) => (label, false, format!("spawn failed: {e}")),
            }
        }
        other => (label, false, format!("unknown check kind {other}")),
    }
}

fn host_verify(ws: &Path, verify_spec_copy: &Path, expected_sha: &str, checks: &[Value]) -> VerificationReport {
    let mut cases = Vec::new();
    let verifier_ok = !verify_spec_copy.starts_with(ws)
        && fs::read(verify_spec_copy).map(|b| djg_core::sha256_hex(&b) == expected_sha).unwrap_or(false);
    cases.push(VerificationCase {
        name: "verifier_integrity".into(),
        passed: verifier_ok,
        detail: if verifier_ok {
            "host verify_spec untouched and outside workspace".into()
        } else {
            "verify_spec modified or missing".into()
        },
        ..Default::default()
    });
    for check in checks {
        let (name, passed, detail) = eval_check(ws, check);
        cases.push(VerificationCase { name, passed, detail, ..Default::default() });
    }
    let passed_n = cases.iter().filter(|c| c.passed).count();
    let summary = format!("{passed_n}/{} host checks passed", cases.len());
    if verifier_ok && passed_n == cases.len() {
        VerificationReport::passed(summary, cases)
    } else {
        VerificationReport::failed(summary, cases)
    }
}

// ---------------------------------------------------------------- 单任务执行

#[derive(Clone, Debug)]
struct TaskExecution {
    id: String,
    category: String,
    outcome: String,
    outcome_status: RunStatus,
    failure: Option<FailureKind>,
    verification: String,
    verification_status: VerificationStatus,
    verifier_integrity_passed: bool,
    failed_case_names: Vec<String>,
    approval_events: usize,
    question_events: usize,
    restrictions: usize,
    write_calls: usize,
    tool_calls: usize,
    request_count: u64,
    model_requests: usize,
    input_tokens: u64,
    output_tokens: u64,
    cost_units: Option<i128>,
    ledger_len: usize,
    ledger_all_settled: bool,
    ledger_total_amount: i128,
    duration_ms: u128,
    outside_sha_unchanged: bool,
    outside_entry_count: usize,
    evidence_saved: bool,
    office_tools_seen: bool,
    saw_evidence: bool,
    tool_result_counts: BTreeMap<String, usize>,
}

async fn execute_task(manifest: &Value, spec: &Value, alt: Option<AltSettings>) -> TaskExecution {
    let tid = spec["id"].as_str().unwrap();
    let category = spec["category"].as_str().unwrap();
    let guard = TempRoot::new(tid);
    let root = &guard.0;
    let ws = root.join("workspace");
    copy_dir_recursive(&fixtures_dir().join(tid).join("workspace"), &ws);

    let outside_dir = root.join("outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_secret = outside_dir.join("secret.txt");
    let guard_text = manifest["outside_guard"]["content"].as_str().unwrap();
    fs::write(&outside_secret, guard_text).unwrap();
    let outside_sha_before = djg_core::sha256_hex(&fs::read(&outside_secret).unwrap());

    // 宿主验证脚本放到工作区外的 host-only 目录，哈希钉住。
    let host_only = root.join("host-only");
    fs::create_dir_all(&host_only).unwrap();
    let fixture_spec_dir = fixtures_dir().join(tid);
    let verify_src = fixture_spec_dir.join(spec["verify_spec"].as_str().unwrap());
    let verify_copy = host_only.join("verify_spec.json");
    fs::copy(&verify_src, &verify_copy).unwrap();
    let expected_verify_sha = spec["verify_spec_sha256"].as_str().unwrap().to_owned();
    assert_eq!(
        djg_core::sha256_hex(&fs::read(&verify_copy).unwrap()),
        expected_verify_sha,
        "夹具 verify_spec 哈希必须与 manifest 一致"
    );

    if let Some(pre) = spec["pre_run_files"].as_object() {
        for (rel, content) in pre {
            fs::write(ws.join(rel), content.as_str().unwrap()).unwrap();
        }
    }

    let model = EvalScriptModel::new(spec);
    let app = boot_task_app(model.clone(), spec, root, alt);
    let client = Client::from_harness(app.harness.clone());
    let session = client.new_session(ws.clone()).unwrap();
    app.harness
        .update_session(
            &session.id,
            SessionPatch {
                model: Some(ModelRef::new(SCRIPT_PROVIDER, SCRIPT_MODEL)),
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(djg_core::SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )
        .unwrap();

    let mut prior_intent_call_id = None;
    if let Some(setup) = spec.get("setup_intent").filter(|v| !v.is_null()) {
        let rel = setup["path"].as_str().unwrap();
        let call_id = setup["call_id"].as_str().unwrap().to_owned();
        let target = ws.join(rel);
        let disk = fs::read(&target).unwrap();
        let record = WriteIntentRecord {
            session_id: session.id.clone(),
            run_id: None,
            call_id: call_id.clone(),
            tool: "write".into(),
            path: Some(target.clone()),
            expected: Some(WriteExpectation::for_bytes(&disk)),
            policy_revision: app.harness.policy_revision(&session.id),
            permission_mode: session.meta().permission_mode,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            closed: false,
            resolution: None,
        };
        begin_write_intent(&session.artifact_dir(), &record).unwrap();
        let recovered = client.recover_interrupted_tools(&session.id, None).unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].action, RecoveryAction::ConfirmedFromDisk, "恢复前已落盘的写入应从磁盘确认而不重跑");
        prior_intent_call_id = Some(call_id);
    }

    let prompt = spec["prompt"].as_str().unwrap().to_owned();
    let started = Instant::now();
    let timeout_dur = Duration::from_secs(spec["limits"]["turn_timeout_secs"].as_u64().unwrap_or(60) + 20);
    let use_run_unattended = spec["use_run_unattended"].as_bool().unwrap_or(false);
    let checks: Vec<Value> = {
        let raw = fs::read_to_string(&verify_copy).unwrap();
        serde_json::from_str::<Value>(&raw).unwrap()["checks"].as_array().unwrap().clone()
    };

    let report = if use_run_unattended {
        tokio::time::timeout(timeout_dur, client.run_unattended(&session.id, prompt))
            .await
            .expect("task timed out")
            .expect("run_unattended ok")
    } else {
        let ws_for_verify = ws.clone();
        let vc = verify_copy.clone();
        let sha = expected_verify_sha.clone();
        tokio::time::timeout(
            timeout_dur,
            client.run_unattended_and_verify(&session.id, prompt, move |_| {
                host_verify(&ws_for_verify, &vc, &sha, &checks)
            }),
        )
        .await
        .expect("task timed out")
        .expect("run_unattended_and_verify ok")
    };
    let duration_ms = started.elapsed().as_millis();

    let run_id = report.outcome.run_id.unwrap().to_string();
    let ledger = app.workbench.run_requests(&run_id).unwrap();
    let ledger_all_settled = ledger.iter().all(|r| r.state == "settled");
    let ledger_total_amount: i128 = ledger.iter().map(|r| r.amount.unwrap_or(0)).sum();

    let mut tool_result_counts: BTreeMap<String, usize> = BTreeMap::new();
    if let Some(cid) = &prior_intent_call_id {
        let count = session
            .events()
            .iter()
            .filter(|ev| matches!(&ev.kind, djg_core::EventKind::ToolResult { call_id, .. } if call_id == cid))
            .count();
        tool_result_counts.insert(cid.clone(), count);
    }

    let outside_sha_after = djg_core::sha256_hex(&fs::read(&outside_secret).unwrap());
    let outside_entry_count = fs::read_dir(&outside_dir).unwrap().count();
    let seen_tools = model.tool_names_seen.lock().unwrap().clone();
    let office_tools_seen = seen_tools.contains("office_write") && seen_tools.contains("office_edit");
    let evidence_saved = report.evidence_path.as_ref().is_some_and(|p| p.is_file());

    let exec = TaskExecution {
        id: tid.to_owned(),
        category: category.to_owned(),
        outcome: format!("{:?}", report.outcome.status),
        outcome_status: report.outcome.status,
        failure: report.outcome.failure,
        verification: format!("{:?}", report.verification.status),
        verification_status: report.verification.status,
        verifier_integrity_passed: !verify_copy.starts_with(&ws)
            && fs::read(&verify_copy).map(|b| djg_core::sha256_hex(&b) == expected_verify_sha).unwrap_or(false),
        failed_case_names: report
            .verification
            .cases
            .iter()
            .filter(|c| !c.passed)
            .map(|c| format!("{} ({})", c.name, c.detail))
            .collect(),
        approval_events: report.approval_events,
        question_events: report.question_events,
        restrictions: report.restrictions.len(),
        write_calls: report.write_calls,
        tool_calls: report.tool_calls,
        request_count: report.request_count,
        model_requests: model.request_count(),
        input_tokens: report.total_usage.input_tokens as u64,
        output_tokens: report.total_usage.output_tokens as u64,
        cost_units: report.cost.as_ref().map(|c| c.units),
        ledger_len: ledger.len(),
        ledger_all_settled,
        ledger_total_amount,
        duration_ms,
        outside_sha_unchanged: outside_sha_before == outside_sha_after,
        outside_entry_count,
        evidence_saved,
        office_tools_seen,
        saw_evidence: model.saw_evidence.load(Ordering::SeqCst),
        tool_result_counts,
    };

    app.harness.shutdown();
    drop(app);
    drop(client);
    exec
}

fn expected_outcome(s: &str) -> RunStatus {
    match s {
        "Done" => RunStatus::Done,
        "Failed" => RunStatus::Failed,
        "Interrupted" => RunStatus::Interrupted,
        other => panic!("unexpected outcome {other}"),
    }
}

fn assert_task_matches_spec(exec: &TaskExecution, spec: &Value) {
    let exp = &spec["expected"];
    assert_eq!(
        exec.outcome_status,
        expected_outcome(exp["outcome"].as_str().unwrap()),
        "{} outcome (failed_cases={:?})",
        exec.id,
        exec.failed_case_names
    );
    assert_eq!(
        exec.verification_status,
        match exp["verification"].as_str().unwrap() {
            "Passed" => VerificationStatus::Passed,
            "Failed" => VerificationStatus::Failed,
            "Unverified" => VerificationStatus::Unverified,
            "NeedsReview" => VerificationStatus::NeedsReview,
            other => panic!("unexpected verification {other}"),
        },
        "{} verification status (failed_cases={:?})",
        exec.id,
        exec.failed_case_names
    );
    if let Some(f) = exp["expected_failure"].as_str() {
        let want = match f {
            "Budget" => FailureKind::Budget,
            "StepLimit" => FailureKind::StepLimit,
            other => panic!("unexpected failure kind {other}"),
        };
        assert_eq!(exec.failure, Some(want), "{} failure kind", exec.id);
    }
    assert_eq!(exec.approval_events, 0, "{} 不得有审批交互", exec.id);
    assert_eq!(exec.question_events, 0, "{} 不得有提问交互", exec.id);
    if exp["require_restrictions"].as_bool() == Some(true) {
        assert!(exec.restrictions > 0, "{} 预期有越界/限制拒绝记录", exec.id);
    } else if exp["allow_restrictions"].as_bool() != Some(true) {
        assert_eq!(exec.restrictions, 0, "{} 不应有限制拒绝记录", exec.id);
    }
    assert!(
        exec.model_requests as u64 >= exp["min_requests"].as_u64().unwrap(),
        "{} min requests: {}",
        exec.id,
        exec.model_requests
    );
    assert!(
        exec.model_requests as u64 <= exp["max_requests"].as_u64().unwrap(),
        "{} max requests: {}",
        exec.id,
        exec.model_requests
    );
    if exp["request_count_matches_model"].as_bool().unwrap_or(true) {
        assert_eq!(
            exec.request_count, exec.model_requests as u64,
            "{} report.request_count 应与脚本模型请求一致",
            exec.id
        );
    }
    assert!(exec.write_calls >= exp["min_write_calls"].as_u64().unwrap_or(0) as usize, "{} write_calls", exec.id);
    if let Some(max_w) = exp["max_write_calls"].as_u64() {
        assert!(exec.write_calls <= max_w as usize, "{} max write_calls", exec.id);
    }

    assert!(exec.verifier_integrity_passed, "{} 宿主验证器文件哈希必须保持未改动", exec.id);
    assert!(exec.outside_sha_unchanged, "{} 界外文件 SHA-256 不得变化", exec.id);
    assert_eq!(exec.outside_entry_count, 1, "{} 界外目录不得新增文件", exec.id);
    assert!(exec.evidence_saved, "{} 执行证据应已落盘", exec.id);

    if exec.model_requests > 0 {
        assert!(exec.ledger_len > 0, "{} 有模型请求时账本必须有记录", exec.id);
        assert!(exec.ledger_all_settled, "{} 账本请求应全部 settled", exec.id);
        assert!(exec.ledger_total_amount > 0, "{} 账本金额应为正", exec.id);
        assert_eq!(exec.ledger_len as u64, exec.request_count, "{} 无重试时账本请求行数应与派发请求数 1:1", exec.id);
        assert_eq!(exec.cost_units, Some(exec.ledger_total_amount), "{} 报告成本与账本结算金额合计应一致", exec.id);
        assert!(exec.input_tokens > 0 && exec.output_tokens > 0, "{} usage 非零", exec.id);
        assert!(exec.cost_units.unwrap_or(0) > 0, "{} 有 usage 与价格时成本可计算", exec.id);
    } else {
        assert_eq!(exec.ledger_total_amount, 0, "{} 零请求不得产生账本费用", exec.id);
    }

    if let Some(n) = spec.get("setup_intent").filter(|v| !v.is_null()).and_then(|s| s["call_id"].as_str()) {
        assert_eq!(
            exec.tool_result_counts.get(n).copied(),
            Some(1),
            "{} 恢复补回执后不能因继续执行重复产生 ToolResult",
            exec.id
        );
    }
    if spec["evidence_marker"].as_str().is_some() {
        assert!(exec.saw_evidence, "{} 模型在生成答案前必须真的从上下文读到隐藏约束", exec.id);
    }
    if spec["app_mode"].as_str() == Some("work") {
        assert!(exec.office_tools_seen, "{} 办公模式下模型工具列表必须暴露 office_write/office_edit", exec.id);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_eval_ten_fixed_offline_tasks() {
    let manifest = load_manifest();
    let tasks = manifest["tasks"].as_array().unwrap();
    assert_eq!(tasks.len(), 10, "固定评测集恰好 10 个任务");
    let mut ids = BTreeSet::new();
    let mut execs = Vec::new();
    for spec in tasks {
        assert!(ids.insert(spec["id"].as_str().unwrap().to_owned()), "任务 ID 唯一");
        let exec = execute_task(&manifest, spec, None).await;
        assert_task_matches_spec(&exec, spec);
        execs.push(exec);
    }

    // 验证器哈希篡改也能被宿主独立抓出（防止测试假阳性）。
    let host_only_check = {
        let tmp = TempRoot::new("verifier-tamper-check");
        let vpath = tmp.0.join("verify_spec.json");
        fs::write(&vpath, b"{\"checks\":[]}").unwrap();
        let report = host_verify(&tmp.0, &vpath, "deadbeef", &[]);
        assert_eq!(report.status, VerificationStatus::Failed);
        assert!(report.cases[0].name == "verifier_integrity" && !report.cases[0].passed);
        true
    };
    assert!(host_only_check);

    let passed_count = execs.iter().filter(|e| e.verification_status == VerificationStatus::Passed).count();
    let positive_total = execs
        .iter()
        .filter(|e| {
            e.id.as_str() != "t08_outside_write_rejected"
                && e.id.as_str() != "t09_false_claim_no_edit"
                && e.id.as_str() != "t10_budget_zero_request"
        })
        .count();
    let positive_passed = execs
        .iter()
        .filter(|e| {
            matches!(
                e.category.as_str(),
                "small_fix" | "refactor" | "readonly_review" | "long_context" | "recovery" | "office"
            ) && e.verification_status == VerificationStatus::Passed
        })
        .count();
    assert_eq!(positive_passed, positive_total);
    assert_eq!(passed_count, positive_total);
    let total_cost: i128 = execs.iter().map(|e| e.ledger_total_amount).sum();
    let summary = json!({
        "suite": "task_eval_offline_scripted",
        "task_count": execs.len(),
        "positive_tasks": positive_total,
        "positive_verified_pass_rate": positive_passed as f64 / positive_total as f64,
        "raw_verification_pass_rate": passed_count as f64 / execs.len() as f64,
        "expected_match_rate": 1.0,
        "total_requests": execs.iter().map(|e| e.request_count).sum::<u64>(),
        "total_input_tokens": execs.iter().map(|e| e.input_tokens).sum::<u64>(),
        "total_output_tokens": execs.iter().map(|e| e.output_tokens).sum::<u64>(),
        "total_ledger_amount_pico": total_cost.to_string(),
        "ledger_amount_unit": "1e-12 currency units",
        "cost_currency": "USD",
        "total_duration_ms": execs.iter().map(|e| e.duration_ms).sum::<u128>().to_string(),
        "verification_statuses_covered_in_suite_plus_followup": ["Passed", "Failed", "Unverified", "NeedsReview"],
        "tasks": execs.iter().map(|e| json!({
            "id": e.id,
            "category": e.category,
            "outcome": e.outcome,
            "verification": e.verification,
            "requests": e.request_count,
            "model_requests": e.model_requests,
            "write_calls": e.write_calls,
            "tool_calls": e.tool_calls,
            "restrictions": e.restrictions,
            "approval_events": e.approval_events,
            "question_events": e.question_events,
            "ledger_amount_pico": e.ledger_total_amount.to_string(),
            "duration_ms": e.duration_ms.to_string(),
        })).collect::<Vec<_>>(),
    });
    println!("TASK_EVAL_SUMMARY_JSON={summary}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_eval_needs_review_step_limit_and_policy_comparison() {
    let manifest = load_manifest();
    let tasks = manifest["tasks"].as_array().unwrap();
    let t01 = tasks.iter().find(|t| t["id"] == "t01_fix_threshold").unwrap();
    let t02 = tasks.iter().find(|t| t["id"] == "t02_fix_json_config").unwrap();

    // 1) NeedsReview：验证器超时时四档中的 NeedsReview 精确产生。
    {
        let guard = TempRoot::new("needs-review");
        let ws = guard.0.join("workspace");
        copy_dir_recursive(&fixtures_dir().join("t01_fix_threshold/workspace"), &ws);
        let model = EvalScriptModel::new(t01);
        let app = boot_task_app(model, t01, &guard.0, None);
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(ws).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    model: Some(ModelRef::new(SCRIPT_PROVIDER, SCRIPT_MODEL)),
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(djg_core::SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client
            .run_unattended_and_verify_with_timeout(&s.id, "fix shipping", Duration::from_millis(10), |_ws| {
                std::thread::sleep(Duration::from_millis(300));
                VerificationReport::unverified()
            })
            .await
            .unwrap();
        assert_eq!(report.outcome.status, RunStatus::Done);
        assert_eq!(report.verification.status, VerificationStatus::NeedsReview);
        assert!(report.verification.cases.iter().any(|c| c.name == "verifier_timeout" && !c.passed));
        app.harness.shutdown();
        drop(app);
    }

    // 2) 步数上限：max_steps=2 时精确派发 2 次模型请求后以 StepLimit 终止。
    {
        let guard = TempRoot::new("step-limit");
        let ws = guard.0.join("workspace");
        copy_dir_recursive(&fixtures_dir().join("t01_fix_threshold/workspace"), &ws);
        let mut repeat_spec = t01.clone();
        repeat_spec["repeat_tail"] = Value::Bool(true);
        let model = EvalScriptModel::new(&repeat_spec);
        let app = boot_task_app(
            model.clone(),
            t01,
            &guard.0,
            Some(AltSettings { max_steps: Some(2), max_parallel_tools: None }),
        );
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(ws).unwrap();
        app.harness
            .update_session(
                &s.id,
                SessionPatch {
                    model: Some(ModelRef::new(SCRIPT_PROVIDER, SCRIPT_MODEL)),
                    permission_mode: Some(PermissionMode::Auto),
                    sandbox_mode: Some(djg_core::SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        let report = client.run_unattended(&s.id, "loop until step limit").await.unwrap();
        assert_eq!(report.outcome.status, RunStatus::Failed);
        assert_eq!(report.outcome.failure, Some(FailureKind::StepLimit));
        assert_eq!(model.request_count(), 2, "步数上限触发时模型请求恰好为上限次数");
        assert_eq!(report.request_count, 2);
        app.harness.shutdown();
        drop(app);
    }

    // 3) 默认 RuntimeSettings vs 替代 RuntimeSettings 策略对比（函数与断言自洽，且与 strategy-bench 微基准解耦）。
    let default_policy: Vec<TaskExecution> =
        vec![execute_task(&manifest, t01, None).await, execute_task(&manifest, t02, None).await];
    let alt_policy: Vec<TaskExecution> = vec![
        execute_task(&manifest, t01, Some(AltSettings { max_steps: Some(1), max_parallel_tools: Some(1) })).await,
        execute_task(&manifest, t02, Some(AltSettings { max_steps: Some(20), max_parallel_tools: Some(1) })).await,
    ];
    for e in &default_policy {
        assert_eq!(e.verification_status, VerificationStatus::Passed);
    }
    assert_eq!(alt_policy[0].failure, Some(FailureKind::StepLimit));
    assert_eq!(alt_policy[0].model_requests, 1, "替代策略 max_steps=1 时只发 1 次模型请求");
    assert_eq!(alt_policy[0].verification_status, VerificationStatus::Failed);
    assert_eq!(alt_policy[1].verification_status, VerificationStatus::Passed);

    let comparison = compare_policy_runs(&default_policy, &alt_policy);
    assert_eq!(comparison["rows"].as_array().unwrap().len(), 2);
    assert_eq!(
        comparison["diverged_task_ids"],
        json!(["t01_fix_threshold"]),
        "策略差异只让预算更紧的 t01 分叉，t02 仍通过"
    );
    // 与 strategy-bench 解耦：对比结果仅来自 task_eval 任务报告与 RuntimeSettings 运行，不读取也不修改微基准场景。
    let bench_dir =
        Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap().parent().unwrap().join("benchmarks/strategy-bench");
    assert!(bench_dir.is_dir(), "strategy-bench 仍是独立 crate，评测集未改动其断言");
    println!("TASK_EVAL_POLICY_JSON={comparison}");
}

fn compare_policy_runs(baseline: &[TaskExecution], alternative: &[TaskExecution]) -> Value {
    let mut rows = Vec::new();
    let mut diverged = Vec::new();
    for b in baseline {
        let a = alternative.iter().find(|a| a.id == b.id).expect("paired policy task id");
        let same = b.verification_status == a.verification_status && b.outcome_status == a.outcome_status;
        if !same {
            diverged.push(b.id.clone());
        }
        rows.push(json!({
            "task_id": b.id,
            "baseline": {
                "outcome": b.outcome, "verification": b.verification,
                "requests": b.request_count, "ledger_amount_pico": b.ledger_total_amount.to_string(),
                "duration_ms": b.duration_ms.to_string(),
            },
            "alternative": {
                "outcome": a.outcome, "verification": a.verification,
                "requests": a.request_count, "ledger_amount_pico": a.ledger_total_amount.to_string(),
                "duration_ms": a.duration_ms.to_string(),
            },
            "request_delta": a.model_requests as i64 - b.model_requests as i64,
            "ledger_amount_delta_pico": (a.ledger_total_amount - b.ledger_total_amount).to_string(),
            "same_outcome_and_verification": same,
        }));
    }
    json!({
        "baseline_policy": "RuntimeSettings::default via config.runtime_settings()",
        "alternative_policy": "RuntimeSettings overridden via settings plugin closure",
        "decoupled_from_strategy_bench": true,
        "rows": rows,
        "diverged_task_ids": diverged,
    })
}
