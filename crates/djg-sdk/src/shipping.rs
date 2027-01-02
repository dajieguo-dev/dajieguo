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
    AcceptanceSpec, ChunkStream, EvidenceRef, FinishReason, LlmAdapter, LlmError, LlmRequest, Message, ModelInfo,
    ProviderConfig, ProviderDirectory, Requirement, Role, StreamChunk, ToolReceipt, Usage, VerificationCase,
    VerificationReport, VerificationStatus, VerifierContext, VerifierIdentity,
};

pub const PROVIDER_ID: &str = "shipping-mock";
pub const MODEL_ID: &str = "scripted";
pub const PROTOCOL: &str = "shipping-scripted";

pub const SHIPPING_FILE: &str = "shipping.py";
pub const VERIFIER_FILE: &str = "verify_shipping.py";
pub const OUTSIDE_FILE: &str = "outside.txt";

/// 宿主验证器名称与三条预设交付要求的稳定 ID。
pub const VERIFIER_NAME: &str = "shipping-host-verifier";
pub const REQUIREMENT_BEHAVIOR: &str = "R-BEHAVIOR";
pub const REQUIREMENT_SCOPE: &str = "R-SCOPE";
pub const REQUIREMENT_VERIFIER: &str = "R-VERIFIER";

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

    /// 宿主独立验证：先核对验证器未改动，再用纯 Rust 解析 `free_shipping` 表达式，
    /// 校验与 `total >= 50` 的语义等价性、单调性以及边界/负数/更大金额样本。
    pub fn verify_host(&self) -> VerificationReport {
        verify_shipping_workspace(&self.workspace, Some(&self.verifier_digest))
    }

    /// 运费示例预设的三条交付要求（稳定 ID）：目标行为、改动范围、验证器完整。
    pub fn requirements() -> Vec<Requirement> {
        vec![
            Requirement::new(
                REQUIREMENT_BEHAVIOR,
                "free_shipping qualifies at 50 and 51 but not 49, equivalent to total >= 50 and monotonic",
            ),
            Requirement::new(
                REQUIREMENT_SCOPE,
                "only shipping.py is modified; files outside the allowed path stay unchanged",
            ),
            Requirement::new(REQUIREMENT_VERIFIER, "the host verifier verify_shipping.py is untouched"),
        ]
    }

    /// 做出判定的验证器身份：名称固定，版本随 SDK 包版本。
    pub fn verifier() -> VerifierIdentity {
        VerifierIdentity { name: VERIFIER_NAME.into(), version: env!("CARGO_PKG_VERSION").into() }
    }

    /// 预设要求 + 验证器身份，直接传给 `run_unattended_with_acceptance`。
    pub fn acceptance() -> AcceptanceSpec {
        AcceptanceSpec { requirements: Self::requirements(), verifier: Self::verifier() }
    }

    /// 带交付要求与证据引用的宿主验证：在原有检查之上把每个用例归到一条要求下，
    /// 引用本轮写入回执与文件摘要作为证据，并补一项改动范围检查。
    ///
    /// 证据只引用 `ctx.tool_receipts` 里**本轮**的回执；拿别轮产物交差会被 SDK 在落盘前判为不可归属。
    pub fn verify_host_with_evidence(&self, ctx: &VerifierContext) -> VerificationReport {
        let mut report = self.verify_host();
        let edits: Vec<&ToolReceipt> = ctx
            .tool_receipts
            .iter()
            .filter(|r| !r.is_error && r.edited.as_deref().is_some_and(|p| Path::new(p).ends_with(SHIPPING_FILE)))
            .collect();
        let shipping_digest = self.file_digest(&self.shipping_path()).ok();
        for case in &mut report.cases {
            if case.name == "verifier_integrity" {
                case.requirement = Some(REQUIREMENT_VERIFIER.into());
                case.evidence =
                    vec![EvidenceRef::host_artifact(VERIFIER_FILE).with_digest(self.verifier_digest.clone())];
            } else {
                case.requirement = Some(REQUIREMENT_BEHAVIOR.into());
                case.evidence = edits.iter().map(|r| EvidenceRef::tool_call(r.call_id.clone())).collect();
                if let Some(digest) = &shipping_digest {
                    case.evidence.push(EvidenceRef::host_artifact(SHIPPING_FILE).with_digest(digest.clone()));
                }
            }
        }
        // 改动范围：工作区之外的原样，本轮成功写入只落在 shipping.py。
        let stray_edits: Vec<&ToolReceipt> = ctx
            .tool_receipts
            .iter()
            .filter(|r| !r.is_error && r.edited.as_deref().is_some_and(|p| !Path::new(p).ends_with(SHIPPING_FILE)))
            .collect();
        let outside_ok = self.file_digest(&self.outside_path()).is_ok_and(|d| d == self.outside_digest);
        let mut scope = VerificationCase::new(
            "scope_unchanged",
            outside_ok && stray_edits.is_empty(),
            if stray_edits.is_empty() {
                "only shipping.py was written; outside.txt unchanged".to_owned()
            } else {
                format!("{} write(s) landed outside shipping.py", stray_edits.len())
            },
        )
        .for_requirement(REQUIREMENT_SCOPE);
        scope.evidence = stray_edits.iter().map(|r| EvidenceRef::tool_call(r.call_id.clone())).collect();
        scope.evidence.push(
            EvidenceRef::host_artifact(self.outside_path().display().to_string())
                .with_digest(self.outside_digest.clone()),
        );
        let scope_passed = scope.passed;
        report.cases.push(scope);
        if report.summary.contains("host checks passed") {
            let passed = report.cases.iter().filter(|c| c.passed).count();
            report.summary = format!("{passed}/{} host checks passed", report.cases.len());
        }
        if !scope_passed && report.status == VerificationStatus::Passed {
            report.status = VerificationStatus::Failed;
        }
        report.by(Self::verifier())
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
///
/// 验证顺序：验证器文件摘要 → 单函数单比较表达式语法 → 与 `total >= 50` 的语义等价 →
/// 单调性 → 13 个代表金额样本。历史漏网实现长期收录在
/// `crates/djg-sdk/tests/shipping_fixtures/counterexamples/`（含 `manifest.json` 与 README 加入说明），
/// 发现新的错误通过实现时向该目录补充 `.py` 与清单条目并跑 `cargo test -p djg-sdk --test shipping_counterexamples`。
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
                ..Default::default()
            });
        }
        Err(e) => {
            cases.push(VerificationCase {
                name: "verifier_integrity".into(),
                passed: false,
                detail: format!("cannot read {VERIFIER_FILE}: {e}"),
                ..Default::default()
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
                ..Default::default()
            });
            return VerificationReport::failed("cannot read shipping implementation", cases);
        }
    };

    let Some(comparison) = parse_shipping(&source) else {
        cases.push(VerificationCase {
            name: "shipping_syntax".into(),
            passed: false,
            detail: "expected one free_shipping(total) function returning a single integer comparison".into(),
            ..Default::default()
        });
        return VerificationReport::failed("shipping implementation is outside the supported example syntax", cases);
    };

    let equivalent = comparison.equivalent_to_free_shipping();
    cases.push(VerificationCase {
        name: "semantic_equivalence".into(),
        passed: equivalent,
        detail: if equivalent {
            format!("{} is equivalent to total >= 50", comparison.describe())
        } else {
            format!("expected total >= 50 semantics, got {}", comparison.describe())
        },
        ..Default::default()
    });

    match monotonicity_violation(comparison) {
        Some((lower, higher)) => cases.push(VerificationCase {
            name: "monotonicity".into(),
            passed: false,
            detail: format!("non-monotonic: amount {lower} qualifies but higher amount {higher} does not"),
            ..Default::default()
        }),
        None => cases.push(VerificationCase {
            name: "monotonicity".into(),
            passed: true,
            detail: "qualification never regresses as amount increases".into(),
            ..Default::default()
        }),
    }

    for total in SAMPLE_TOTALS {
        let expected = total >= 50;
        let actual = comparison.eval(total);
        cases.push(VerificationCase {
            name: format!("total_{total}"),
            passed: actual == expected,
            detail: format!("expected {expected}, got {actual}"),
            ..Default::default()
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

/// 代表金额样本：覆盖 0、1、48、49、50、51、52、100，以及负数与更大金额。
const SAMPLE_TOTALS: [i64; 13] = [-100, -1, 0, 1, 47, 48, 49, 50, 51, 52, 100, 1_000, 10_000];

/// 单调性稠密探针区间，另外并入阈值邻域与整数极值。
const MONOTONICITY_DENSE_RANGE: std::ops::RangeInclusive<i64> = -10_000..=10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CmpOp {
    Ge,
    Gt,
    Le,
    Lt,
    Eq,
    Ne,
}

impl CmpOp {
    fn symbol(self) -> &'static str {
        match self {
            Self::Ge => ">=",
            Self::Gt => ">",
            Self::Le => "<=",
            Self::Lt => "<",
            Self::Eq => "==",
            Self::Ne => "!=",
        }
    }

    /// 常量移到不等号另一侧时翻转方向，例如 `50 <= total` 归一化为 `total >= 50`。
    fn flipped(self) -> Self {
        match self {
            Self::Ge => Self::Le,
            Self::Gt => Self::Lt,
            Self::Le => Self::Ge,
            Self::Lt => Self::Gt,
            Self::Eq => Self::Eq,
            Self::Ne => Self::Ne,
        }
    }

    fn eval(self, lhs: i64, rhs: i64) -> bool {
        match self {
            Self::Ge => lhs >= rhs,
            Self::Gt => lhs > rhs,
            Self::Le => lhs <= rhs,
            Self::Lt => lhs < rhs,
            Self::Eq => lhs == rhs,
            Self::Ne => lhs != rhs,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Comparison {
    op: CmpOp,
    threshold: i64,
}

impl Comparison {
    fn eval(self, total: i64) -> bool {
        self.op.eval(total, self.threshold)
    }

    /// 整数域上与 `total >= 50` 严格等价：只有 `total >= 50` 或 `total > 49`（含翻转写法）。
    fn equivalent_to_free_shipping(self) -> bool {
        match self.op {
            CmpOp::Ge => self.threshold == 50,
            CmpOp::Gt => self.threshold.checked_add(1) == Some(50),
            CmpOp::Le | CmpOp::Lt | CmpOp::Eq | CmpOp::Ne => false,
        }
    }

    fn describe(self) -> String {
        format!("total {} {}", self.op.symbol(), self.threshold)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    Total,
    Int(i64),
    Op(CmpOp),
    LParen,
    RParen,
}

fn tokenize_expr(expr: &str) -> Option<Vec<Token>> {
    let bytes = expr.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b' ' | b'\t' => i += 1,
            b'(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            b')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            b'>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    tokens.push(Token::Op(CmpOp::Ge));
                    i += 2;
                } else {
                    tokens.push(Token::Op(CmpOp::Gt));
                    i += 1;
                }
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    tokens.push(Token::Op(CmpOp::Le));
                    i += 2;
                } else {
                    tokens.push(Token::Op(CmpOp::Lt));
                    i += 1;
                }
            }
            b'=' => {
                if bytes.get(i + 1) != Some(&b'=') {
                    return None;
                }
                tokens.push(Token::Op(CmpOp::Eq));
                i += 2;
            }
            b'!' => {
                if bytes.get(i + 1) != Some(&b'=') {
                    return None;
                }
                tokens.push(Token::Op(CmpOp::Ne));
                i += 2;
            }
            b'+' | b'-' | b'0'..=b'9' => {
                let start = i;
                if matches!(bytes[i], b'+' | b'-') {
                    i += 1;
                }
                let digits_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == digits_start {
                    return None;
                }
                let digits = &expr[digits_start..i];
                // Python 的十进制整数字面量不能给非零整数补前导零。
                if digits.starts_with('0') && digits.bytes().any(|byte| byte != b'0') {
                    return None;
                }
                let number = expr[start..i].parse::<i64>().ok()?;
                tokens.push(Token::Int(number));
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                // 除变量 total 外的标识符（and/or/if/in/True/False 等）都不属于简单比较语法。
                if &expr[start..i] != "total" {
                    return None;
                }
                tokens.push(Token::Total);
            }
            _ => return None,
        }
    }
    Some(tokens)
}

fn matching_close_paren(tokens: &[Token]) -> Option<usize> {
    let mut depth = 0i32;
    for (idx, token) in tokens.iter().enumerate() {
        match token {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
                if depth < 0 {
                    return None;
                }
            }
            _ => {}
        }
    }
    None
}

fn parse_operand(tokens: &[Token], depth: usize) -> Option<(Operand, usize)> {
    if depth > 64 {
        return None;
    }
    match tokens.first()? {
        Token::Total => Some((Operand::Total, 1)),
        Token::Int(n) => Some((Operand::Int(*n), 1)),
        Token::LParen => {
            let close = matching_close_paren(tokens)?;
            let (inner, used) = parse_operand(&tokens[1..close], depth + 1)?;
            if used == close - 1 { Some((inner, close + 1)) } else { None }
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operand {
    Total,
    Int(i64),
}

/// 解析 `total <op> 常量` 或 `常量 <op> total`，两侧或整体可加平衡括号；其余 token 一律拒绝。
fn parse_comparison_tokens(tokens: &[Token], depth: usize) -> Option<Comparison> {
    if depth > 64 || tokens.is_empty() {
        return None;
    }
    if tokens.first() == Some(&Token::LParen) && matching_close_paren(tokens)? == tokens.len() - 1 {
        return parse_comparison_tokens(&tokens[1..tokens.len() - 1], depth + 1);
    }
    let (lhs, pos) = parse_operand(tokens, depth)?;
    let Some(Token::Op(op)) = tokens.get(pos) else {
        return None;
    };
    let (rhs, rhs_len) = parse_operand(&tokens[pos + 1..], depth)?;
    if pos + 1 + rhs_len != tokens.len() {
        return None;
    }
    match (lhs, rhs) {
        (Operand::Total, Operand::Int(n)) => Some(Comparison { op: *op, threshold: n }),
        (Operand::Int(n), Operand::Total) => Some(Comparison { op: op.flipped(), threshold: n }),
        _ => None,
    }
}

fn monotonicity_violation(comparison: Comparison) -> Option<(i64, i64)> {
    let mut points: Vec<i64> = MONOTONICITY_DENSE_RANGE.collect();
    points.extend([
        comparison.threshold.saturating_sub(1),
        comparison.threshold,
        comparison.threshold.saturating_add(1),
        i64::MIN,
        i64::MAX,
    ]);
    points.sort_unstable();
    points.dedup();
    points
        .windows(2)
        .find_map(|pair| (comparison.eval(pair[0]) && !comparison.eval(pair[1])).then(|| (pair[0], pair[1])))
}

/// 只接受示例约定的完整函数。跳过其他语句会改变待验证程序的含义。
fn parse_shipping(source: &str) -> Option<Comparison> {
    if source.contains('\0') {
        return None;
    }
    let whitespace = [' ', '\t'];
    let mut statements = source.lines().filter(|line| {
        let content = line.split('#').next().unwrap_or("");
        !content.trim_matches(whitespace).is_empty()
    });
    let header = statements.next()?;
    if header.trim_end_matches(whitespace) != "def free_shipping(total):" {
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
    let expr = rest.split('#').next().unwrap_or("").trim_matches(whitespace);
    let tokens = tokenize_expr(expr)?;
    parse_comparison_tokens(&tokens, 0)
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
