//! 一次运行的持久化执行证据、子任务证据合并与验证结果分级（A03 / A05 / A10）。

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::restriction::RestrictionDetail;
use crate::schedule::{RunRecord, RunStatus, Task};
use crate::session::SessionMeta;
use crate::workspace_guard::WorkspaceConflictRecord;
use crate::{EventKind, FailureKind, Harness, ModelRef, ToolDisplay, Usage};

/// 旧记录时间窗口匹配的容差（毫秒）：只吸收落盘与事件时间戳的毫秒舍入，不跨轮借用证据。
const LEGACY_WINDOW_TOLERANCE_MS: i64 = 5_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Passed,
    Failed,
    #[default]
    Unverified,
    NeedsReview,
}

/// 验证器身份（宿主自报）：追溯「是谁、哪个版本」做出的判定。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifierIdentity {
    pub name: String,
    pub version: String,
}

/// 证据引用所定位的记录类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    /// 本次运行里的工具回执，`target` 为 `call_id`。
    ToolCall,
    /// 宿主验证器读取或生成的文件，`target` 为绝对路径或相对运行工作区的路径。
    HostArtifact,
}

/// 证据引用：定位到一次运行内的具体记录，让判定能回到原始记录核对。
/// `digest` 只用于核对证据完整性（文件事后被改、被清理），断言本身负责判断结果是否符合要求。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRef {
    pub kind: EvidenceKind,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
}

impl EvidenceRef {
    pub fn tool_call(call_id: impl Into<String>) -> Self {
        Self { kind: EvidenceKind::ToolCall, target: call_id.into(), digest: None }
    }

    pub fn host_artifact(path: impl Into<String>) -> Self {
        Self { kind: EvidenceKind::HostArtifact, target: path.into(), digest: None }
    }

    pub fn with_digest(mut self, digest: impl Into<String>) -> Self {
        self.digest = Some(digest.into());
        self
    }
}

/// 宿主为一次任务预设的交付要求（稳定 ID，运行前声明）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Requirement {
    pub id: String,
    pub description: String,
}

impl Requirement {
    pub fn new(id: impl Into<String>, description: impl Into<String>) -> Self {
        Self { id: id.into(), description: description.into() }
    }
}

/// 一条用例检查。`requirement` 与 `evidence` 为后增字段，旧记录读取时为空。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationCase {
    pub name: String,
    pub passed: bool,
    pub detail: String,
    /// 本用例判定的交付要求 ID。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement: Option<String>,
    /// 支撑判定的证据引用。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence: Vec<EvidenceRef>,
    /// 证据归属问题（引用了本轮之外的工具回执、失败的工具结果等）。非空时该用例不能作为通过依据，按需人工核对处理。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_issues: Vec<String>,
}

impl VerificationCase {
    pub fn new(name: impl Into<String>, passed: bool, detail: impl Into<String>) -> Self {
        Self { name: name.into(), passed, detail: detail.into(), ..Default::default() }
    }

    /// 把用例归到某条交付要求下。
    pub fn for_requirement(mut self, id: impl Into<String>) -> Self {
        self.requirement = Some(id.into());
        self
    }

    pub fn with_evidence(mut self, evidence: Vec<EvidenceRef>) -> Self {
        self.evidence = evidence;
        self
    }

    /// 记录证据归属问题；带问题的用例按需人工核对处理，不算通过也不算断言失败。
    pub fn with_evidence_issues(mut self, issues: impl IntoIterator<Item = String>) -> Self {
        self.evidence_issues = issues.into_iter().collect();
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationReport {
    pub status: VerificationStatus,
    pub summary: String,
    pub cases: Vec<VerificationCase>,
    /// 做出判定的验证器。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier: Option<VerifierIdentity>,
    /// 运行级证据归属问题（例如预设的交付要求没有任何用例覆盖）。非空时不能判通过。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub evidence_issues: Vec<String>,
}

impl VerificationReport {
    pub fn unverified() -> Self {
        Self { status: VerificationStatus::Unverified, summary: "no verifier attached".into(), ..Default::default() }
    }

    pub fn passed(summary: impl Into<String>, cases: Vec<VerificationCase>) -> Self {
        Self { status: VerificationStatus::Passed, summary: summary.into(), cases, ..Default::default() }
    }

    pub fn failed(summary: impl Into<String>, cases: Vec<VerificationCase>) -> Self {
        Self { status: VerificationStatus::Failed, summary: summary.into(), cases, ..Default::default() }
    }

    pub fn needs_review(summary: impl Into<String>, cases: Vec<VerificationCase>) -> Self {
        Self { status: VerificationStatus::NeedsReview, summary: summary.into(), cases, ..Default::default() }
    }

    pub fn by(mut self, verifier: VerifierIdentity) -> Self {
        self.verifier = Some(verifier);
        self
    }
}

/// 一条交付要求的独立判定，由其名下用例归纳：无用例 → 未验证；有真实断言失败 → 失败；
/// 有用例但证据不可归属 → 需人工核对；全部通过 → 通过。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequirementResult {
    pub id: String,
    pub description: String,
    pub grade: VerificationGrade,
    /// 支撑判定的用例名。
    pub cases: Vec<String>,
}

/// 回读证据时发现的问题：引用的记录已不存在、被改动，或本身不是成功的结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceIssue {
    pub case: String,
    pub reference: EvidenceRef,
    pub problem: String,
}

fn requirement_grade(cases: &[&VerificationCase]) -> VerificationGrade {
    if cases.is_empty() {
        return VerificationGrade::Unverified;
    }
    if cases.iter().any(|c| !c.passed && c.evidence_issues.is_empty()) {
        return VerificationGrade::Failed;
    }
    if cases.iter().any(|c| !c.evidence_issues.is_empty()) {
        return VerificationGrade::NeedsReview;
    }
    VerificationGrade::Passed
}

/// 核对一条证据引用此刻是否仍然成立。`events` 为本次运行的事件，`workspace` 为运行工作区。
pub fn recheck_reference(
    reference: &EvidenceRef,
    events: &[crate::SessionEvent],
    workspace: &Path,
) -> Result<(), String> {
    match reference.kind {
        EvidenceKind::ToolCall => {
            let Some(event) = events
                .iter()
                .find(|e| matches!(&e.kind, EventKind::ToolResult { call_id, .. } if call_id == &reference.target))
            else {
                return Err("tool receipt is not part of this run".into());
            };
            let EventKind::ToolResult { content, is_error, .. } = &event.kind else { return Ok(()) };
            if *is_error {
                return Err("tool receipt is an error result".into());
            }
            if let Some(expected) = &reference.digest
                && crate::sha256_hex(content.as_bytes()) != *expected
            {
                return Err("tool receipt content digest mismatch".into());
            }
            Ok(())
        }
        EvidenceKind::HostArtifact => {
            let path = Path::new(&reference.target);
            let path = if path.is_absolute() { path.to_path_buf() } else { workspace.join(path) };
            let bytes = std::fs::read(&path).map_err(|e| format!("artifact unavailable: {e}"))?;
            if let Some(expected) = &reference.digest
                && crate::sha256_hex(&bytes) != *expected
            {
                return Err("artifact digest mismatch".into());
            }
            Ok(())
        }
    }
}

/// 序列化的金额：`units` 与 `billing::Money` 相同（1e-12 货币单位），`currency` 为三位币种代码。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostSummary {
    pub currency: String,
    pub units: i128,
}

pub fn accumulate_cost(total: &mut Option<CostSummary>, money: crate::billing::Money) {
    match total {
        Some(sum) if sum.currency == money.currency => sum.units += money.units,
        Some(_) => {}
        None => *total = Some(CostSummary { currency: money.currency, units: money.units }),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubtaskEvidence {
    pub session_id: String,
    #[serde(default)]
    pub parent_session_id: String,
    #[serde(default)]
    pub root_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_run_id: Option<Uuid>,
    #[serde(default)]
    pub call_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub edited_files: Vec<String>,
    #[serde(default)]
    pub checkpoints: Vec<String>,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub write_calls: u64,
    #[serde(default)]
    pub tool_breakdown: BTreeMap<String, u64>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub request_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostSummary>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubtaskEvidenceSummary {
    /// 每个子任务单独的摘要（含 child session_id 与父会话 / 根运行关联）。
    #[serde(default)]
    pub children: Vec<SubtaskEvidence>,
    /// 跨子任务合并去重后的写入文件（保留最后写入顺序）与恢复点。
    #[serde(default)]
    pub edited_files: Vec<String>,
    #[serde(default)]
    pub checkpoints: Vec<String>,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub write_calls: u64,
    #[serde(default)]
    pub tool_breakdown: BTreeMap<String, u64>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub request_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostSummary>,
}

/// 根运行与子任务合并后的总交付统计（父子分别统计之外的合计视图）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RunDeliveryTotals {
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostSummary>,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub write_calls: u64,
    #[serde(default)]
    pub request_count: u64,
    #[serde(default)]
    pub edited_files: Vec<String>,
    #[serde(default)]
    pub checkpoints: Vec<String>,
}

impl RunDeliveryTotals {
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        root_files: &[String],
        root_cps: &[String],
        root_usage: &Usage,
        root_cost: Option<&CostSummary>,
        root_tools: u64,
        root_writes: u64,
        root_requests: u64,
        sub: &SubtaskEvidenceSummary,
    ) -> Self {
        let mut usage = *root_usage;
        usage.add(&sub.usage);
        let mut cost = root_cost.cloned();
        if let Some(c) = &sub.cost {
            accumulate_cost(&mut cost, crate::billing::Money { units: c.units, currency: c.currency.clone() });
        }
        let mut edited_files = root_files.to_vec();
        let mut checkpoints = root_cps.to_vec();
        for f in &sub.edited_files {
            push_last(&mut edited_files, f.clone());
        }
        for cp in &sub.checkpoints {
            push_last(&mut checkpoints, cp.clone());
        }
        Self {
            usage,
            cost,
            tool_calls: root_tools + sub.tool_calls,
            write_calls: root_writes + sub.write_calls,
            request_count: root_requests + sub.request_count,
            edited_files,
            checkpoints,
        }
    }
}

fn default_evidence_version() -> u32 {
    1
}

fn default_run_status() -> RunStatus {
    RunStatus::Interrupted
}

/// 一次运行的持久化证据文件内容。所有后增字段均为 `snake_case` 且带 `#[serde(default)]`。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunEvidence {
    #[serde(default = "default_evidence_version")]
    pub schema_version: u32,
    pub session_id: String,
    pub run_id: Uuid,
    #[serde(default)]
    pub workspace: PathBuf,
    #[serde(default)]
    pub prompt_sha256: String,
    #[serde(default)]
    pub prompt_chars: u64,
    /// 截断后的短摘要（最多 160 字符），超长输入只存哈希和长度也能追溯规模。
    #[serde(default)]
    pub prompt_excerpt: String,
    #[serde(default = "default_run_status")]
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureKind>,
    #[serde(default)]
    pub termination_reason: String,
    #[serde(default)]
    pub loop_aborted: bool,
    /// 实际修改的文件列表（去重并保留最后写入顺序）。
    #[serde(default)]
    pub edited_files: Vec<String>,
    #[serde(default)]
    pub checkpoints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationReport>,
    #[serde(default)]
    pub verification_timed_out: bool,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub request_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostSummary>,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub write_calls: u64,
    #[serde(default)]
    pub restrictions: Vec<String>,
    #[serde(default)]
    pub restriction_details: Vec<RestrictionDetail>,
    #[serde(default)]
    pub subtasks: SubtaskEvidenceSummary,
    #[serde(default)]
    pub workspace_conflicts: Vec<WorkspaceConflictRecord>,
    /// 有未阻断的跨会话冲突、越界待确认或其他需要人工核对的事实时置 true。
    #[serde(default)]
    pub needs_review: bool,
    #[serde(default)]
    pub started_at_ms: i64,
    #[serde(default)]
    pub finished_at_ms: i64,
    #[serde(default)]
    pub last_event_seq: u64,
    /// 根运行与子任务合并后的合计统计。
    #[serde(default)]
    pub totals_with_subtasks: RunDeliveryTotals,
    /// 本次运行预设的交付要求（宿主启动时声明）。旧记录无此字段。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub requirements: Vec<Requirement>,
}

impl Default for RunEvidence {
    fn default() -> Self {
        Self {
            schema_version: 1,
            session_id: String::new(),
            run_id: Uuid::nil(),
            workspace: PathBuf::new(),
            prompt_sha256: String::new(),
            prompt_chars: 0,
            prompt_excerpt: String::new(),
            status: RunStatus::Interrupted,
            failure: None,
            termination_reason: String::new(),
            loop_aborted: false,
            edited_files: Vec::new(),
            checkpoints: Vec::new(),
            verification: None,
            verification_timed_out: false,
            usage: Usage::default(),
            request_count: 0,
            cost: None,
            tool_calls: 0,
            write_calls: 0,
            restrictions: Vec::new(),
            restriction_details: Vec::new(),
            subtasks: SubtaskEvidenceSummary::default(),
            workspace_conflicts: Vec::new(),
            needs_review: false,
            started_at_ms: 0,
            finished_at_ms: 0,
            last_event_seq: 0,
            totals_with_subtasks: RunDeliveryTotals::default(),
            requirements: Vec::new(),
        }
    }
}

impl RunEvidence {
    pub fn prompt_fingerprint(text: &str) -> (String, u64, String) {
        let excerpt: String = text.chars().take(160).collect();
        (crate::sha256_hex(text.as_bytes()), text.chars().count() as u64, excerpt)
    }

    pub fn grade(&self) -> VerificationGrade {
        compute_verification_grade(self.status, self.verification.as_ref(), Some(self))
    }

    /// 每条预设交付要求的独立判定（按声明顺序）。未声明要求时为空。
    pub fn requirement_results(&self) -> Vec<RequirementResult> {
        let cases = self.verification.as_ref().map(|v| v.cases.as_slice()).unwrap_or(&[]);
        self.requirements
            .iter()
            .map(|requirement| {
                let owned: Vec<&VerificationCase> =
                    cases.iter().filter(|c| c.requirement.as_deref() == Some(requirement.id.as_str())).collect();
                RequirementResult {
                    id: requirement.id.clone(),
                    description: requirement.description.clone(),
                    grade: requirement_grade(&owned),
                    cases: owned.into_iter().map(|c| c.name.clone()).collect(),
                }
            })
            .collect()
    }

    /// 预设了却没有任何用例覆盖的交付要求：没有可归属的证据，不能当作已验证。
    pub fn uncovered_requirements(&self) -> Vec<&Requirement> {
        let cases = self.verification.as_ref().map(|v| v.cases.as_slice()).unwrap_or(&[]);
        self.requirements
            .iter()
            .filter(|requirement| !cases.iter().any(|c| c.requirement.as_deref() == Some(requirement.id.as_str())))
            .collect()
    }

    /// 回读时逐条核对证据引用：记录被清理、文件被改动或引用本身不是成功结果时报告问题。
    pub fn recheck_evidence(&self, events: &[crate::SessionEvent]) -> Vec<EvidenceIssue> {
        let Some(verification) = &self.verification else { return Vec::new() };
        verification
            .cases
            .iter()
            .flat_map(|case| {
                case.evidence.iter().filter_map(|reference| {
                    recheck_reference(reference, events, &self.workspace).err().map(|problem| EvidenceIssue {
                        case: case.name.clone(),
                        reference: reference.clone(),
                        problem,
                    })
                })
            })
            .collect()
    }
}

/// A10 独立验证结果分级。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationGrade {
    Passed,
    Failed,
    #[default]
    Unverified,
    NeedsReview,
}

/// 从运行终态、独立验证报告与（可选的）持久化证据计算分级。
///
/// 优先级：未决跨会话冲突 / `needs_review` 标记 / 验证器 `NeedsReview` → `NeedsReview`；
/// 验证报告 `Failed` 或运行终态 `Failed`（未通过）→ `Failed`；
/// 运行 `Done` 且验证 `Passed` → `Passed`；运行 `Done` 但未附验证器 → `Unverified`；
/// 运行已完成但验证器声称通过却被中断/失败终态覆盖 → `NeedsReview`。
pub fn compute_verification_grade(
    status: RunStatus,
    verification: Option<&VerificationReport>,
    evidence: Option<&RunEvidence>,
) -> VerificationGrade {
    if evidence.is_some_and(|e| e.needs_review || e.workspace_conflicts.iter().any(|c| !c.blocked)) {
        return VerificationGrade::NeedsReview;
    }
    match verification.map(|v| v.status) {
        Some(VerificationStatus::NeedsReview) => VerificationGrade::NeedsReview,
        Some(VerificationStatus::Failed) => VerificationGrade::Failed,
        Some(VerificationStatus::Passed) => {
            if status == RunStatus::Done {
                VerificationGrade::Passed
            } else {
                VerificationGrade::NeedsReview
            }
        }
        Some(VerificationStatus::Unverified) | None => {
            if status == RunStatus::Failed {
                VerificationGrade::Failed
            } else {
                VerificationGrade::Unverified
            }
        }
    }
}

pub fn run_evidence_dir(artifact_dir: &Path) -> PathBuf {
    artifact_dir.join("run-evidence")
}

/// 路径规则：`<store.artifact_dir(session_id)>/run-evidence/<run_id>.json`。
/// 对 JSONL 存储即 `<sessions_dir>/<session_id>.artifacts/run-evidence/<run_id>.json`。
pub fn run_evidence_path(artifact_dir: &Path, run_id: Uuid) -> PathBuf {
    run_evidence_dir(artifact_dir).join(format!("{run_id}.json"))
}

pub fn save_run_evidence(artifact_dir: &Path, evidence: &RunEvidence) -> io::Result<PathBuf> {
    let path = run_evidence_path(artifact_dir, evidence.run_id);
    write_json_atomic(&path, evidence)?;
    Ok(path)
}

pub fn load_run_evidence(artifact_dir: &Path, run_id: Uuid) -> io::Result<Option<RunEvidence>> {
    let path = run_evidence_path(artifact_dir, run_id);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn list_run_evidence(artifact_dir: &Path, session_id: Option<&str>) -> io::Result<Vec<RunEvidence>> {
    let dir = run_evidence_dir(artifact_dir);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Ok(item) = serde_json::from_slice::<RunEvidence>(&bytes) else { continue };
        if session_id.is_none_or(|sid| item.session_id == sid) {
            out.push(item);
        }
    }
    out.sort_by_key(|e| (e.finished_at_ms, e.last_event_seq, e.started_at_ms));
    Ok(out)
}

pub(crate) fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let parent = path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "evidence".into());
    let tmp = parent.join(format!(".{name}.{}.tmp", crate::new_id()));
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let result = (|| -> io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(windows)]
        if path.exists() {
            std::fs::remove_file(path)?;
        }
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

impl Harness {
    pub fn save_run_evidence(&self, evidence: &RunEvidence) -> io::Result<PathBuf> {
        save_run_evidence(&self.artifact_dir(&evidence.session_id), evidence)
    }

    pub fn run_evidence(&self, session_id: &str, run_id: Uuid) -> io::Result<Option<RunEvidence>> {
        let item = load_run_evidence(&self.artifact_dir(session_id), run_id)?;
        Ok(item.filter(|e| e.session_id == session_id && e.run_id == run_id))
    }

    /// 回读某次运行的证据引用并逐条核对（记录被清理、文件被改动、引用的是失败结果）。
    /// 直接读存储、不把会话加载进内存；无证据文件时返回空列表。
    pub fn recheck_evidence(&self, session_id: &str, run_id: Uuid) -> io::Result<Vec<EvidenceIssue>> {
        let Some(evidence) = self.run_evidence(session_id, run_id)? else { return Ok(Vec::new()) };
        let events = self.store_handle().load(session_id)?.map(|(_, events)| events).unwrap_or_default();
        Ok(evidence.recheck_evidence(&events))
    }

    pub fn latest_run_evidence(&self, session_id: &str) -> io::Result<Option<RunEvidence>> {
        Ok(list_run_evidence(&self.artifact_dir(session_id), Some(session_id))?.into_iter().last())
    }

    pub fn estimate_usage_cost(&self, model: &ModelRef, usage: &Usage) -> Option<crate::billing::Money> {
        self.ledger().and_then(|l| l.estimate_cost(model, usage, false))
    }

    /// 汇总属于 `run_id` 根运行派生出的全部子会话（含多级子任务）的证据，保留每个子会话的归属。
    pub fn collect_subtask_evidence(&self, root_session_id: &str, run_id: Uuid) -> SubtaskEvidenceSummary {
        let mut root_call_ids = BTreeSet::new();
        let mut root_parent_ids = BTreeSet::new();
        if let Ok(meta) = self.read_session(root_session_id, |ev| {
            if ev.run_id == Some(run_id)
                && let EventKind::ToolCall { call_id, .. } = &ev.kind
            {
                root_call_ids.insert(call_id.clone());
            }
        }) {
            root_parent_ids.insert(meta.id);
        }

        let mut metas: Vec<SessionMeta> = self
            .child_sessions(root_session_id)
            .into_iter()
            .filter(|m| {
                m.parent.as_ref().is_some_and(|p| {
                    p.root_run_id == Some(run_id)
                        || (p.root_session_id == root_session_id && root_call_ids.contains(&p.call_id))
                })
            })
            .collect();
        metas.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));

        let mut summary = SubtaskEvidenceSummary::default();
        let mut merged_files: Vec<String> = Vec::new();
        let mut merged_cps: Vec<String> = Vec::new();
        for meta in metas {
            let mut item = SubtaskEvidence {
                session_id: meta.id.clone(),
                parent_session_id: meta.parent.as_ref().map(|p| p.session_id.clone()).unwrap_or_default(),
                root_session_id: meta.root_id(),
                root_run_id: meta.parent.as_ref().and_then(|p| p.root_run_id).or(Some(run_id)),
                call_id: meta.parent.as_ref().map(|p| p.call_id.clone()).unwrap_or_default(),
                title: meta.title.clone(),
                ..Default::default()
            };
            let mut child_files: Vec<String> = Vec::new();
            let mut child_cps: Vec<String> = Vec::new();
            let mut cost: Option<CostSummary> = None;
            let mut last_text = String::new();
            if self
                .read_session(&meta.id, |ev| match &ev.kind {
                    EventKind::AssistantMessage { text, usage, model, .. } => {
                        if !text.trim().is_empty() {
                            last_text = text.clone();
                        }
                        if let Some(u) = usage {
                            item.usage.add(u);
                            item.request_count += 1;
                            if let Some(m) = model.as_ref().or(meta.model.as_ref())
                                && let Some(money) = self.estimate_usage_cost(m, u)
                            {
                                accumulate_cost(&mut cost, money);
                            }
                        }
                    }
                    EventKind::ToolCall { name, .. } => {
                        item.tool_calls += 1;
                        *item.tool_breakdown.entry(name.clone()).or_insert(0) += 1;
                    }
                    EventKind::ToolResult { name, is_error, display, .. } if !*is_error => {
                        if let Some(ToolDisplay::Diff { path, checkpoint, .. }) = display {
                            item.write_calls += 1;
                            push_last(&mut child_files, path.clone());
                            push_last(&mut merged_files, path.clone());
                            if let Some(cp) = checkpoint {
                                push_last(&mut child_cps, cp.clone());
                                push_last(&mut merged_cps, cp.clone());
                            }
                        } else if matches!(name.as_str(), "edit" | "write") {
                            item.write_calls += 1;
                        }
                    }
                    _ => {}
                })
                .is_ok()
            {
                item.summary = last_text.chars().take(300).collect();
            }
            item.edited_files = child_files;
            item.checkpoints = child_cps;
            summary.tool_calls += item.tool_calls;
            summary.write_calls += item.write_calls;
            for (name, count) in &item.tool_breakdown {
                *summary.tool_breakdown.entry(name.clone()).or_insert(0) += count;
            }
            summary.usage.add(&item.usage);
            summary.request_count += item.request_count;
            if let Some(c) = &item.cost {
                accumulate_cost(
                    &mut summary.cost,
                    crate::billing::Money { units: c.units, currency: c.currency.clone() },
                );
            }
            summary.children.push(item);
        }
        summary.edited_files = merged_files;
        summary.checkpoints = merged_cps;
        summary
    }

    /// 按运行号读取持久化证据并计算分级；旧会话没有证据文件时返回 `Ok(None)`。
    pub fn verification_grade_for_run(&self, session_id: &str, run_id: Uuid) -> io::Result<Option<VerificationGrade>> {
        Ok(self.run_evidence(session_id, run_id)?.map(|e| e.grade()))
    }

    /// 按会话最近一次有持久化证据的运行计算分级；旧会话无证据时返回 `Ok(None)`。
    pub fn latest_verification_grade(&self, session_id: &str) -> io::Result<Option<VerificationGrade>> {
        Ok(self.latest_run_evidence(session_id)?.map(|e| e.grade()))
    }

    /// 给桌面任务列表：从定时任务运行记录 `RunRecord` 读取严格属于本轮的证据。
    /// 有明确 Agent 运行号（`agent_run_id` 或可解析为 UUID 的 `id`）时只按 `run_id` 精确匹配；
    /// 都没有时按 [`bound_evidence_index`] 的旧记录严格判据尝试唯一确认，绝不按时间最近回退。
    pub fn task_run_evidence(&self, run: &RunRecord) -> io::Result<Option<RunEvidence>> {
        if run.session_id.is_empty() {
            return Ok(None);
        }
        let candidates = list_run_evidence(&self.artifact_dir(&run.session_id), Some(&run.session_id))?;
        let target = run_record_agent_run_id(run);
        Ok(bound_evidence_index(&candidates, &run.session_id, target, run.status, run.at, run.finished_at)
            .map(|ix| candidates[ix].clone()))
    }

    /// 给桌面任务列表：只采用本轮明确对应的证据分级；本轮无证据时返回 `Unverified`，执行终态由 `run.status` 保留。
    pub fn task_run_verification_grade(&self, run: &RunRecord) -> io::Result<VerificationGrade> {
        Ok(self
            .task_run_evidence(run)?
            .and_then(|e| e.verification.as_ref().map(crate::task_spec::pure_verification_grade))
            .unwrap_or(VerificationGrade::Unverified))
    }

    /// 给桌面任务列表：直接取任务 `last_run`（或最近一次运行记录）计算分级。
    pub fn task_verification_grade(&self, task: &Task) -> io::Result<VerificationGrade> {
        match task.last_run.as_ref().or_else(|| task.recent_runs.last()) {
            Some(run) => self.task_run_verification_grade(run),
            None => Ok(VerificationGrade::Unverified),
        }
    }
}

/// `RunRecord` 对应的 Agent 运行号：优先取显式落盘的 `agent_run_id`，旧记录退到 UUID 形式的记录 `id`。
/// 注意 `id` 常由 `new_id()` 生成（32 位无连字符 hex），需用 `Uuid::parse_str` 解析而非字符串直接相等。
pub fn run_record_agent_run_id(run: &RunRecord) -> Option<Uuid> {
    run.agent_run_id.or_else(|| run.id.as_deref().and_then(|id| Uuid::parse_str(id).ok()))
}

/// 在证据列表中查找严格属于目标运行的证据下标。
///
/// - 给定 `run_id`：只接受同会话且 `e.run_id == run_id` 的证据，缺证据返回 `None`，绝不按时间回退到别的轮次。
/// - `run_id` 为 `None`（无显式运行号的旧记录）：按严格判据尝试唯一确认，须同时满足：
///   1. `session_id` 非空且一致，记录处于终态（非 `Running`）且开始时间 `at_ms > 0`；
///   2. 证据时间区间与记录区间 `[at_ms, finished_ms.unwrap_or(at_ms)]` 相交（两端各容差 5 秒，仅吸收毫秒舍入）；
///   3. 该记录时间窗口内相交的同会话非运行中证据总数**恰好为 1**（哪怕另一条终态不同也视为有歧义）；
///   4. 唯一候选证据的执行终态与记录终态完全一致。
///
///   任一条件不满足一律返回 `None`。
pub fn bound_evidence_index(
    evidences: &[RunEvidence],
    session_id: &str,
    run_id: Option<Uuid>,
    status: RunStatus,
    at_ms: i64,
    finished_ms: Option<i64>,
) -> Option<usize> {
    if session_id.is_empty() {
        return None;
    }
    if let Some(rid) = run_id {
        return evidences.iter().position(|e| e.session_id == session_id && e.run_id == rid);
    }
    if status == RunStatus::Running || at_ms <= 0 {
        return None;
    }
    let lo = at_ms.saturating_sub(LEGACY_WINDOW_TOLERANCE_MS);
    let hi = finished_ms.unwrap_or(at_ms).max(at_ms).saturating_add(LEGACY_WINDOW_TOLERANCE_MS);
    let mut matches = evidences.iter().enumerate().filter(|(_, e)| {
        if e.session_id != session_id || e.status == RunStatus::Running {
            return false;
        }
        let elo = if e.started_at_ms > 0 { e.started_at_ms } else { e.finished_at_ms };
        let ehi = e.finished_at_ms.max(elo);
        elo > 0 && elo <= hi && ehi >= lo
    });
    let (ix, candidate) = matches.next()?;
    if matches.next().is_some() || candidate.status != status {
        return None;
    }
    Some(ix)
}

fn push_last(list: &mut Vec<String>, value: String) {
    list.retain(|v| v != &value);
    list.push(value);
}
