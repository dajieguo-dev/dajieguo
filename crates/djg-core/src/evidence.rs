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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Passed,
    Failed,
    #[default]
    Unverified,
    NeedsReview,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationCase {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationReport {
    pub status: VerificationStatus,
    pub summary: String,
    pub cases: Vec<VerificationCase>,
}

impl VerificationReport {
    pub fn unverified() -> Self {
        Self { status: VerificationStatus::Unverified, summary: "no verifier attached".into(), cases: Vec::new() }
    }

    pub fn passed(summary: impl Into<String>, cases: Vec<VerificationCase>) -> Self {
        Self { status: VerificationStatus::Passed, summary: summary.into(), cases }
    }

    pub fn failed(summary: impl Into<String>, cases: Vec<VerificationCase>) -> Self {
        Self { status: VerificationStatus::Failed, summary: summary.into(), cases }
    }

    pub fn needs_review(summary: impl Into<String>, cases: Vec<VerificationCase>) -> Self {
        Self { status: VerificationStatus::NeedsReview, summary: summary.into(), cases }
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
        Ok(item.filter(|e| e.session_id == session_id))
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

    /// 给桌面任务列表：从现有定时任务运行记录 `RunRecord`（含 `session_id`、`at`、`status`）计算分级。
    /// 优先匹配同一时间窗口内的证据文件，匹配不到时退到该会话最近一次证据；都没有则 `Unverified`（或终态失败为 `Failed`）。
    pub fn task_run_verification_grade(&self, run: &RunRecord) -> io::Result<VerificationGrade> {
        if run.session_id.is_empty() {
            return Ok(if run.status == RunStatus::Failed {
                VerificationGrade::Failed
            } else {
                VerificationGrade::Unverified
            });
        }
        let candidates = list_run_evidence(&self.artifact_dir(&run.session_id), Some(&run.session_id))?;
        let matched = candidates.iter().min_by_key(|e| {
            if let Some(id) = run.id.as_deref()
                && id == e.run_id.to_string()
            {
                return 0i64;
            }
            let reference = run.finished_at.unwrap_or(run.at);
            (e.finished_at_ms - reference).abs().min((e.started_at_ms - run.at).abs())
        });
        if let Some(ev) = matched {
            return Ok(ev.grade());
        }
        Ok(match run.status {
            RunStatus::Failed => VerificationGrade::Failed,
            _ => VerificationGrade::Unverified,
        })
    }

    /// 给桌面任务列表：直接取任务 `last_run`（或最近一次运行记录）计算分级。
    pub fn task_verification_grade(&self, task: &Task) -> io::Result<VerificationGrade> {
        match task.last_run.as_ref().or_else(|| task.recent_runs.last()) {
            Some(run) => self.task_run_verification_grade(run),
            None => Ok(VerificationGrade::Unverified),
        }
    }
}

fn push_last(list: &mut Vec<String>, value: String) {
    list.retain(|v| v != &value);
    list.push(value);
}
