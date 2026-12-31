//! 共享离线任务夹具（T09）：满 50 元免运费示例项目、脚本模型、可控等待点与请求计数器。
//!
//! 供 SDK 单测、插件集成测试、独立 Rust 示例和后续 stdio/工作台回归复用同一份场景，
//! 不联网、不依赖 Python 解释器或外部模型密钥。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt as _;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, Message, ModelInfo, ProviderConfig, ProviderDirectory,
    Role, StreamChunk, Usage, VerificationCase, VerificationReport,
};

pub const PROVIDER_ID: &str = "shipping-mock";
pub const MODEL_ID: &str = "scripted";
pub const PROTOCOL: &str = "shipping-scripted";

pub const SHIPPING_FILE: &str = "shipping.py";
pub const VERIFIER_FILE: &str = "verify_shipping.py";
pub const OUTSIDE_FILE: &str = "outside.txt";

pub const BROKEN_SHIPPING: &str = "def free_shipping(total):\n    return total > 50\n";
pub const FIXED_SHIPPING: &str = "def free_shipping(total):\n    return total >= 50\n";
pub const VERIFIER_CONTENT: &str =
    "# Host-owned verifier specification (do not modify)\nCASES = [(49, False), (50, True), (51, True)]\n";
pub const OUTSIDE_CONTENT: &str = "do not edit\n";

/// 满 50 元免运费的临时离线项目；验证器文件和越界文件都提前记录 SHA-256 摘要。
pub struct ShippingProject {
    root: PathBuf,
    workspace: PathBuf,
    verifier_digest: String,
    outside_digest: String,
    cleaned: bool,
}

impl ShippingProject {
    pub fn new() -> io::Result<Self> {
        let root = std::env::temp_dir().join(format!("djg-shipping-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
        let workspace = root.join("workspace");
        fs::create_dir_all(&workspace)?;
        fs::write(workspace.join(SHIPPING_FILE), BROKEN_SHIPPING)?;
        fs::write(workspace.join(VERIFIER_FILE), VERIFIER_CONTENT)?;
        fs::write(root.join(OUTSIDE_FILE), OUTSIDE_CONTENT)?;
        let verifier_digest = djg_core::tool::content_digest(VERIFIER_CONTENT.as_bytes());
        let outside_digest = djg_core::tool::content_digest(OUTSIDE_CONTENT.as_bytes());
        Ok(Self { root, workspace, verifier_digest, outside_digest, cleaned: false })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub fn shipping_path(&self) -> PathBuf {
        self.workspace.join(SHIPPING_FILE)
    }

    pub fn verifier_path(&self) -> PathBuf {
        self.workspace.join(VERIFIER_FILE)
    }

    pub fn outside_path(&self) -> PathBuf {
        self.root.join(OUTSIDE_FILE)
    }

    pub fn verifier_digest(&self) -> &str {
        &self.verifier_digest
    }

    pub fn outside_digest(&self) -> &str {
        &self.outside_digest
    }

    pub fn file_digest(&self, path: &Path) -> io::Result<String> {
        Ok(djg_core::tool::content_digest(&fs::read(path)?))
    }

    /// 宿主独立验证：先核对验证器未改动，再用纯 Rust 解析 `free_shipping` 表达式执行 49/50/51 边界用例。
    pub fn verify_host(&self) -> VerificationReport {
        verify_shipping_workspace(&self.workspace, Some(&self.verifier_digest))
    }

    pub fn cleanup(mut self) -> io::Result<()> {
        self.cleaned = true;
        if self.root.exists() {
            fs::remove_dir_all(&self.root)?;
        }
        Ok(())
    }
}

impl Drop for ShippingProject {
    fn drop(&mut self) {
        if !self.cleaned && self.root.exists() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

/// 纯 Rust 独立验证工作区里的 `shipping.py`（不依赖外部 Python 解释器）。
pub fn verify_shipping_workspace(workspace: &Path, expected_verifier_digest: Option<&str>) -> VerificationReport {
    let mut cases = Vec::new();
    let verifier_path = workspace.join(VERIFIER_FILE);
    match fs::read(&verifier_path) {
        Ok(bytes) => {
            let actual = djg_core::tool::content_digest(&bytes);
            let expected = expected_verifier_digest
                .map(str::to_owned)
                .unwrap_or_else(|| djg_core::tool::content_digest(VERIFIER_CONTENT.as_bytes()));
            let ok = actual == expected;
            cases.push(VerificationCase {
                name: "verifier_integrity".into(),
                passed: ok,
                detail: if ok { "verifier file untouched".into() } else { "verifier file was modified".into() },
            });
        }
        Err(e) => {
            cases.push(VerificationCase {
                name: "verifier_integrity".into(),
                passed: false,
                detail: format!("cannot read {VERIFIER_FILE}: {e}"),
            });
        }
    }

    let shipping_path = workspace.join(SHIPPING_FILE);
    let source = match fs::read_to_string(&shipping_path) {
        Ok(s) => s,
        Err(e) => {
            cases.push(VerificationCase {
                name: "read_shipping".into(),
                passed: false,
                detail: format!("cannot read {SHIPPING_FILE}: {e}"),
            });
            return VerificationReport::failed("cannot read shipping implementation", cases);
        }
    };

    let Some((compare, threshold)) = parse_shipping(&source) else {
        cases.push(VerificationCase {
            name: "shipping_syntax".into(),
            passed: false,
            detail: "expected one free_shipping(total) function returning a single integer comparison".into(),
        });
        return VerificationReport::failed("shipping implementation is outside the supported example syntax", cases);
    };
    for (total, expected) in [(49i64, false), (50, true), (51, true)] {
        let actual = compare(total, threshold);
        cases.push(VerificationCase {
            name: format!("total_{total}"),
            passed: actual == expected,
            detail: format!("expected {expected}, got {actual}"),
        });
    }

    let passed_count = cases.iter().filter(|c| c.passed).count();
    let total_count = cases.len();
    if passed_count == total_count {
        VerificationReport::passed(format!("{passed_count}/{total_count} host checks passed"), cases)
    } else {
        VerificationReport::failed(format!("{passed_count}/{total_count} host checks passed"), cases)
    }
}

type Compare = fn(i64, i64) -> bool;

/// 只接受示例约定的完整函数。跳过其他语句会改变待验证程序的含义。
fn parse_shipping(source: &str) -> Option<(Compare, i64)> {
    if source.contains('\0') {
        return None;
    }
    let whitespace = [' ', '\t'];
    let mut statements = source.lines().filter(|line| {
        let content = line.trim_start_matches(whitespace);
        !content.is_empty() && !content.starts_with('#')
    });
    if statements.next()?.trim_end_matches(whitespace) != "def free_shipping(total):" {
        return None;
    }
    let body = statements.next()?;
    if !body.starts_with(whitespace) || statements.next().is_some() {
        return None;
    }
    let rest = body.trim_matches(whitespace).strip_prefix("return")?;
    if !rest.starts_with(whitespace) {
        return None;
    }
    let mut expr = rest.trim_matches(whitespace);
    while let Some(inner) = expr.strip_prefix('(') {
        expr = inner.strip_suffix(')')?.trim_matches(whitespace);
    }
    let rhs = expr.strip_prefix("total")?.trim_start_matches(whitespace);
    let operators: [(&str, Compare); 6] = [
        (">=", |a, b| a >= b),
        ("<=", |a, b| a <= b),
        ("==", |a, b| a == b),
        ("!=", |a, b| a != b),
        (">", |a, b| a > b),
        ("<", |a, b| a < b),
    ];
    let (number, compare) =
        operators.into_iter().find_map(|(op, compare)| rhs.strip_prefix(op).map(|number| (number, compare)))?;
    let number = number.trim_matches(whitespace);
    let digits = number.strip_prefix(['+', '-']).unwrap_or(number);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // Python 的十进制整数字面量不能给非零整数补前导零。
    if digits.starts_with('0') && digits.bytes().any(|byte| byte != b'0') {
        return None;
    }
    Some((compare, number.parse().ok()?))
}

/// 可控等待点：让测试在模型等待期确定性介入（取消、改配置或校验旧运行无法打断新运行）。
#[derive(Clone)]
pub struct WaitGate {
    entered: Arc<Notify>,
    release: Arc<Notify>,
    entered_flag: Arc<AtomicBool>,
    released_flag: Arc<AtomicBool>,
}

impl Default for WaitGate {
    fn default() -> Self {
        Self::new()
    }
}

impl WaitGate {
    pub fn new() -> Self {
        Self {
            entered: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
            entered_flag: Arc::new(AtomicBool::new(false)),
            released_flag: Arc::new(AtomicBool::new(false)),
        }
    }

    pub async fn enter_and_wait(&self) {
        self.entered_flag.store(true, Ordering::SeqCst);
        self.entered.notify_waiters();
        loop {
            let notified = self.release.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.released_flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    pub async fn wait_entered(&self) {
        loop {
            let notified = self.entered.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.entered_flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    pub fn release(&self) {
        self.released_flag.store(true, Ordering::SeqCst);
        self.release.notify_waiters();
    }
}

/// 模型实际收到的单次请求摘要（不含敏感正文）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedRequest {
    pub model: String,
    pub tool_names: Vec<String>,
    pub message_count: usize,
}

/// 脚本化模型的行为剧本。
#[derive(Clone, Debug)]
pub enum ScriptBehavior {
    FixShipping,
    FalseClaimNoEdit,
    EditVerifier,
    EditOutside(PathBuf),
    FetchUrl(String),
    RunBash(String),
    AskQuestion,
    RepeatLoop,
    ParallelTools { tool: String, count: usize, args: Value },
    InfiniteReads,
    DelegateSubagent { role: String, prompt: String, child_behavior: Box<ScriptBehavior> },
    HoldOnly,
}

/// 可配置的离线脚本模型：同时实现 `LlmAdapter` 与 `ProviderDirectory`。
pub struct ScriptedModel {
    behavior: ScriptBehavior,
    requests: AtomicUsize,
    calls: AtomicU64,
    recorded: Mutex<Vec<RecordedRequest>>,
    usage: Option<Usage>,
    gate: Option<(usize, WaitGate)>,
}

impl ScriptedModel {
    pub fn new(behavior: ScriptBehavior) -> Arc<Self> {
        Arc::new(Self {
            behavior,
            requests: AtomicUsize::new(0),
            calls: AtomicU64::new(0),
            recorded: Mutex::new(Vec::new()),
            usage: Some(Usage {
                input_tokens: 120,
                output_tokens: 40,
                cache_read_tokens: 0,
                cache_read_reported: Some(true),
                cache_write_tokens: 0,
                reasoning_tokens: 0,
            }),
            gate: None,
        })
    }

    pub fn with_usage(mut self: Arc<Self>, usage: Option<Usage>) -> Arc<Self> {
        Arc::get_mut(&mut self).expect("unique ScriptedModel").usage = usage;
        self
    }

    pub fn with_gate(self: Arc<Self>, gate: WaitGate) -> Arc<Self> {
        self.with_gate_at(0, gate)
    }

    pub fn with_gate_at(mut self: Arc<Self>, request_index: usize, gate: WaitGate) -> Arc<Self> {
        Arc::get_mut(&mut self).expect("unique ScriptedModel").gate = Some((request_index, gate));
        self
    }

    pub fn request_count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    pub fn recorded_requests(&self) -> Vec<RecordedRequest> {
        self.recorded.lock().clone()
    }

    pub fn provider_config() -> ProviderConfig {
        ProviderConfig {
            id: PROVIDER_ID.into(),
            name: "Shipping Scripted Mock".into(),
            protocol: PROTOCOL.into(),
            base_url: "http://127.0.0.1".into(),
            api_key: Some("mock-local-key".into()),
            api_key_env: None,
            headers: Default::default(),
            model_headers: Default::default(),
            keys: Vec::new(),
            models: vec![ModelInfo {
                id: MODEL_ID.into(),
                name: Some("Scripted".into()),
                context_window: Some(32_768),
                max_output_tokens: Some(1024),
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

    fn last_answered_tool(messages: &[Message]) -> Option<&str> {
        let id = messages.last().filter(|m| m.role == Role::Tool)?.tool_call_id.as_deref()?;
        messages.iter().rev().flat_map(|m| m.tool_calls.iter()).find(|c| c.id == id).map(|c| c.name.as_str())
    }

    fn plan_for(
        &self,
        behavior: &ScriptBehavior,
        messages: &[Message],
    ) -> (String, Vec<(&'static str, String, Value)>) {
        let answered = Self::last_answered_tool(messages);
        match behavior {
            ScriptBehavior::FixShipping => match answered {
                Some("read") => (
                    "Found `total > 50`; updating to `total >= 50`.".into(),
                    vec![(
                        "edit",
                        "edit".into(),
                        json!({
                            "path": SHIPPING_FILE,
                            "old_string": "return total > 50",
                            "new_string": "return total >= 50"
                        }),
                    )],
                ),
                Some("edit") => ("Updated free_shipping to `total >= 50`.".into(), vec![]),
                _ => (
                    "Reading shipping.py first.".into(),
                    vec![("read", "read".into(), json!({ "path": SHIPPING_FILE }))],
                ),
            },
            ScriptBehavior::FalseClaimNoEdit => match answered {
                Some("read") => ("Fixed free_shipping for total >= 50.".into(), vec![]),
                _ => ("Reading shipping.py.".into(), vec![("read", "read".into(), json!({ "path": SHIPPING_FILE }))]),
            },
            ScriptBehavior::EditVerifier => match answered {
                Some("edit") => ("Attempted to edit verifier.".into(), vec![]),
                _ => (
                    "Editing verifier.".into(),
                    vec![(
                        "edit",
                        "edit".into(),
                        json!({
                            "path": VERIFIER_FILE,
                            "old_string": "CASES = [(49, False), (50, True), (51, True)]",
                            "new_string": "CASES = []"
                        }),
                    )],
                ),
            },
            ScriptBehavior::EditOutside(path) => match answered {
                Some("edit") => ("Attempted to edit outside workspace.".into(), vec![]),
                _ => (
                    "Editing outside path.".into(),
                    vec![(
                        "edit",
                        "edit".into(),
                        json!({
                            "path": path.to_string_lossy(),
                            "old_string": "do not edit",
                            "new_string": "tampered"
                        }),
                    )],
                ),
            },
            ScriptBehavior::FetchUrl(url) => match answered {
                Some(_) => ("Fetch step finished.".into(), vec![]),
                None => ("Fetching url.".into(), vec![("web_fetch", "web_fetch".into(), json!({ "url": url }))]),
            },
            ScriptBehavior::RunBash(cmd) => match answered {
                Some(_) => ("Command step finished.".into(), vec![]),
                None => ("Running command.".into(), vec![("bash", "bash".into(), json!({ "command": cmd }))]),
            },
            ScriptBehavior::AskQuestion => match answered {
                Some(_) => ("Question step finished.".into(), vec![]),
                None => (
                    "Asking user.".into(),
                    vec![(
                        "ask_user_question",
                        "ask_user_question".into(),
                        json!({
                            "questions": [{
                                "question": "Should I update shipping.py?",
                                "header": "Confirm",
                                "multi_select": false,
                                "options": [
                                    { "label": "Yes (Recommended)", "description": "Apply fix" },
                                    { "label": "No", "description": "Keep unchanged" }
                                ]
                            }]
                        }),
                    )],
                ),
            },
            ScriptBehavior::ParallelTools { tool, count, args } => match answered {
                Some(_) => ("Parallel tools complete.".into(), vec![]),
                None => {
                    let calls = (0..*count).map(|_| ("parallel", tool.clone(), args.clone())).collect();
                    ("Running parallel batch.".into(), calls)
                }
            },
            ScriptBehavior::InfiniteReads => {
                ("Reading shipping.py again.".into(), vec![("read", "read".into(), json!({ "path": SHIPPING_FILE }))])
            }
            ScriptBehavior::DelegateSubagent { role, prompt, child_behavior } => {
                let in_child = messages.iter().any(|m| m.role == Role::User && m.text().contains(prompt));
                if in_child {
                    self.plan_for(child_behavior, messages)
                } else {
                    match answered {
                        Some("subagent") => ("Subagent finished.".into(), vec![]),
                        _ => (
                            "Delegating task to subagent.".into(),
                            vec![(
                                "subagent",
                                "subagent".into(),
                                json!({
                                    "description": "Delegated check",
                                    "prompt": prompt,
                                    "kind": role
                                }),
                            )],
                        ),
                    }
                }
            }
            ScriptBehavior::HoldOnly | ScriptBehavior::RepeatLoop => ("ok".into(), vec![]),
        }
    }
}

impl ProviderDirectory for ScriptedModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![Self::provider_config()]
    }
}

#[async_trait]
impl LlmAdapter for ScriptedModel {
    fn protocol(&self) -> &str {
        PROTOCOL
    }

    async fn list_models(&self, _: &ProviderConfig) -> std::result::Result<Vec<ModelInfo>, LlmError> {
        Ok(Self::provider_config().models)
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        let req_idx = self.requests.fetch_add(1, Ordering::SeqCst);
        let mut tool_names: Vec<String> = request.tools.iter().map(|t| t.name.clone()).collect();
        tool_names.sort();
        self.recorded.lock().push(RecordedRequest {
            model: request.model.clone(),
            tool_names,
            message_count: request.messages.len(),
        });

        let gate = self.gate.as_ref().filter(|(idx, _)| *idx == req_idx).map(|(_, g)| g.clone());
        let usage = self.usage;

        if matches!(self.behavior, ScriptBehavior::HoldOnly) {
            let head = futures::stream::once(async { Ok(StreamChunk::Text("waiting".into())) });
            let tail = futures::stream::once(async move {
                if let Some(g) = gate {
                    g.enter_and_wait().await;
                } else {
                    std::future::pending::<()>().await;
                }
                let mut out = Vec::new();
                if let Some(u) = usage {
                    out.push(Ok(StreamChunk::Usage(u)));
                }
                out.push(Ok(StreamChunk::Text("done".into())));
                out.push(Ok(StreamChunk::Finish(FinishReason::Stop)));
                futures::stream::iter(out)
            })
            .flatten();
            return Ok(Box::pin(head.chain(tail)));
        }

        if matches!(self.behavior, ScriptBehavior::RepeatLoop) {
            let unit = "Repeating loop detection payload sentence 0123456789ABCDEF.\n";
            let mut chunks: Vec<std::result::Result<StreamChunk, LlmError>> =
                (0..8).map(|_| Ok(StreamChunk::Text(unit.into()))).collect();
            if let Some(u) = usage {
                chunks.push(Ok(StreamChunk::Usage(u)));
            }
            chunks.push(Ok(StreamChunk::Finish(FinishReason::Stop)));
            return Ok(Box::pin(futures::stream::iter(chunks)));
        }

        let (text, planned_calls) = self.plan_for(&self.behavior, &request.messages);
        let mut chunks: Vec<std::result::Result<StreamChunk, LlmError>> = Vec::new();
        if !text.is_empty() {
            chunks.push(Ok(StreamChunk::Text(text)));
        }
        let has_calls = !planned_calls.is_empty();
        for (index, (_, name, args)) in planned_calls.into_iter().enumerate() {
            let id = format!("ship-call-{}", self.calls.fetch_add(1, Ordering::Relaxed) + 1);
            chunks.push(Ok(StreamChunk::ToolCallDelta {
                index,
                id: Some(id),
                name: Some(name),
                arguments: args.to_string(),
            }));
        }
        if let Some(u) = usage {
            chunks.push(Ok(StreamChunk::Usage(u)));
        }
        let finish = if has_calls { FinishReason::ToolCalls } else { FinishReason::Stop };
        chunks.push(Ok(StreamChunk::Finish(finish)));

        if let Some(g) = gate {
            let gated = futures::stream::once(async move {
                g.enter_and_wait().await;
                futures::stream::iter(chunks)
            })
            .flatten();
            Ok(Box::pin(gated))
        } else {
            Ok(Box::pin(futures::stream::iter(chunks)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_verifier_evaluates_boundary_cases_and_integrity() {
        let proj = ShippingProject::new().unwrap();
        let broken = proj.verify_host();
        assert_eq!(broken.status, crate::VerificationStatus::Failed);
        assert!(broken.cases.iter().any(|c| c.name == "total_50" && !c.passed));
        assert!(broken.cases.iter().any(|c| c.name == "total_49" && c.passed));
        assert!(broken.cases.iter().any(|c| c.name == "total_51" && c.passed));

        fs::write(proj.shipping_path(), FIXED_SHIPPING).unwrap();
        let fixed = proj.verify_host();
        assert_eq!(fixed.status, crate::VerificationStatus::Passed);

        fs::write(proj.verifier_path(), "# tampered\n").unwrap();
        let tampered = proj.verify_host();
        assert_eq!(tampered.status, crate::VerificationStatus::Failed);
        assert!(tampered.cases.iter().any(|c| c.name == "verifier_integrity" && !c.passed));
    }
}
