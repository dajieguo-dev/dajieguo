//! 无人值守执行与独立验证报告类型。
//!
//! 任何审批或提问事件都会立即取消当前运行并返回错误；
//! 运行终态（`RunOutcome`）与宿主独立验证结论（`VerificationReport`）分开记录，
//! 模型自述成功不能替代验证器结论。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use djg_core::agent::VerificationOffer;
use djg_core::evidence::{
    CostSummary, EvidenceKind, Requirement, RequirementResult, RunDeliveryTotals, RunEvidence, SubtaskEvidenceSummary,
    VerifierIdentity, accumulate_cost, compute_verification_grade,
};
pub use djg_core::evidence::{EvidenceIssue, EvidenceRef, VerificationCase, VerificationReport, VerificationStatus};
use djg_core::schedule::{RunRecord, Task};
use djg_core::workspace_guard::WorkspaceWriteTracker;
use djg_core::{
    BusStreamItem, LimitationKind, PersistedPage, RestrictionDetail, RunTarget, SessionEvent, WorkspaceConflictPolicy,
};

use crate::{Client, Error, EventKind, FinishReason, LiveEvent, Part, Result, RunAction, RunOutcome};

/// 验证器回调本身的最大执行时长默认值（区别于领取验证权的 5 秒窗口）。
pub const DEFAULT_VERIFIER_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifierOptions {
    pub timeout: Duration,
}

impl Default for VerifierOptions {
    fn default() -> Self {
        Self { timeout: DEFAULT_VERIFIER_TIMEOUT }
    }
}

/// 本次运行里一条已落盘的工具回执摘要，供验证器引用为证据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolReceipt {
    pub call_id: String,
    pub tool: String,
    pub is_error: bool,
    /// 成功写入时为改动文件（相对工作区）。
    pub edited: Option<String>,
}

/// 验证器可用的本次运行上下文：工作区、运行号与本轮工具回执。
/// 验证器只能据此引用本轮证据；引用其他运行或其他会话的记录会在落盘前被判为不可归属。
#[derive(Clone, Debug)]
pub struct VerifierContext {
    pub workspace: PathBuf,
    pub run_id: uuid::Uuid,
    pub session_id: String,
    pub tool_receipts: Vec<ToolReceipt>,
    /// 本轮最后一条非空助手消息（只读审查这类任务的交付物）。
    pub final_message: String,
}

impl VerifierContext {
    /// 本轮指定工具的成功回执，按发生顺序。
    pub fn receipts_for(&self, tool: &str) -> Vec<&ToolReceipt> {
        self.tool_receipts.iter().filter(|r| r.tool == tool && !r.is_error).collect()
    }
}

/// 宿主为一次无人值守任务预设的交付要求与验证器身份。
/// 每条要求都要有至少一个用例覆盖，否则运行不能判通过。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptanceSpec {
    pub requirements: Vec<Requirement>,
    pub verifier: VerifierIdentity,
}

impl AcceptanceSpec {
    pub fn new(verifier_name: impl Into<String>, version: impl Into<String>, requirements: Vec<Requirement>) -> Self {
        Self { requirements, verifier: VerifierIdentity { name: verifier_name.into(), version: version.into() } }
    }
}

/// 会话级运行可靠性开关（A07 工作区冲突策略等）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionRunOptions {
    pub workspace_conflict_policy: WorkspaceConflictPolicy,
}

impl Default for SessionRunOptions {
    fn default() -> Self {
        Self { workspace_conflict_policy: WorkspaceConflictPolicy::Warn }
    }
}

/// 一次无人值守运行的完整结果与核对摘要。
#[derive(Clone, Debug)]
pub struct UnattendedReport {
    pub outcome: RunOutcome,
    pub verification: VerificationReport,
    pub approval_events: usize,
    pub question_events: usize,
    pub edited_files: Vec<String>,
    pub checkpoints: Vec<String>,
    pub restrictions: Vec<String>,
    pub restriction_details: Vec<RestrictionDetail>,
    pub tool_calls: usize,
    pub write_calls: usize,
    pub request_count: u64,
    pub total_usage: djg_core::Usage,
    pub cost: Option<CostSummary>,
    pub subtasks: SubtaskEvidenceSummary,
    pub totals_with_subtasks: RunDeliveryTotals,
    pub evidence_path: Option<PathBuf>,
    /// 每条预设交付要求的独立判定（未预设要求时为空）。
    pub requirements: Vec<RequirementResult>,
    /// 本轮按发生顺序的工具回执摘要（宿主据此检测重复写入等副作用）。
    pub tool_receipts: Vec<ToolReceipt>,
}

pub(crate) struct CollectedRun {
    pub(crate) session: Arc<djg_core::Session>,
    pub(crate) run_id: uuid::Uuid,
    pub(crate) outcome: RunOutcome,
    approval_events: usize,
    question_events: usize,
    edited_files: Vec<String>,
    checkpoints: Vec<String>,
    restrictions: Vec<String>,
    restriction_details: Vec<RestrictionDetail>,
    tool_calls: usize,
    write_calls: usize,
    pub(crate) request_count: u64,
    total_usage: djg_core::Usage,
    cost: Option<CostSummary>,
    started_at_ms: i64,
    finished_at_ms: i64,
    last_event_seq: u64,
    seen_seqs: HashSet<u64>,
    tool_receipts: Vec<ToolReceipt>,
    final_message: String,
}

impl CollectedRun {
    fn apply_event(
        &mut self,
        client: &Client,
        event: &SessionEvent,
        model_fallback: Option<&djg_core::ModelRef>,
    ) -> Option<RunOutcome> {
        if event.run_id != Some(self.run_id) || !self.seen_seqs.insert(event.seq) {
            return None;
        }
        self.last_event_seq = self.last_event_seq.max(event.seq);
        match &event.kind {
            EventKind::AssistantMessage { finish, usage, model, text, .. } => {
                self.request_count += 1;
                if !text.trim().is_empty() {
                    self.final_message = text.clone();
                }
                if *finish == FinishReason::LoopAborted {
                    self.outcome.loop_aborted = true;
                }
                if let Some(u) = usage {
                    self.total_usage.add(u);
                    if let Some(m) = model.as_ref().or(model_fallback)
                        && let Some(money) = client.harness.estimate_usage_cost(m, u)
                    {
                        accumulate_cost(&mut self.cost, money);
                    }
                }
            }
            EventKind::ToolCall { .. } => {
                self.tool_calls += 1;
            }
            EventKind::ToolResult { name, content, is_error, display, status, call_id, .. } => {
                let edited = match display {
                    Some(djg_core::ToolDisplay::Diff { path, .. }) if !*is_error => Some(path.clone()),
                    _ => None,
                };
                self.tool_receipts.push(ToolReceipt {
                    call_id: call_id.clone(),
                    tool: name.clone(),
                    is_error: *is_error,
                    edited,
                });
                if *is_error {
                    self.restrictions.push(format!("{name}: {content}"));
                    self.restriction_details.push(djg_core::restriction::restriction_from_tool_result(
                        call_id,
                        name,
                        content,
                        *status,
                        event.run_id,
                    ));
                } else if let Some(djg_core::ToolDisplay::Diff { path, checkpoint, .. }) = display {
                    self.write_calls += 1;
                    push_last(&mut self.edited_files, path.clone());
                    if let Some(cp) = checkpoint {
                        push_last(&mut self.checkpoints, cp.clone());
                    }
                } else if matches!(name.as_str(), "edit" | "write") {
                    self.write_calls += 1;
                }
            }
            EventKind::TurnFinished { status, message, failure } => {
                self.finished_at_ms = event.ts.timestamp_millis();
                let outcome = RunOutcome {
                    session_id: self.session.id.clone(),
                    run_id: event.run_id,
                    status: *status,
                    message: message.clone(),
                    failure: *failure,
                    loop_aborted: self.outcome.loop_aborted,
                };
                return Some(outcome);
            }
            _ => {}
        }
        None
    }

    fn replay_missed(&mut self, client: &Client) -> Option<RunOutcome> {
        let events = self.session.events();
        let fallback = self.session.meta().model;
        let mut outcome = None;
        for event in &events {
            if event.run_id == Some(self.run_id) && !self.seen_seqs.contains(&event.seq) {
                if self.started_at_ms == 0 {
                    self.started_at_ms = event.ts.timestamp_millis();
                }
                if let Some(done) = self.apply_event(client, event, fallback.as_ref()) {
                    outcome = Some(done);
                }
            }
        }
        outcome
    }
}

fn push_last(list: &mut Vec<String>, value: String) {
    list.retain(|v| v != &value);
    list.push(value);
}

impl Client {
    /// 当前事件总线上仍存活的订阅者数量。
    pub fn subscriber_count(&self) -> usize {
        self.harness.bus().subscriber_count()
    }

    /// 配置会话（及其根会话家族）的工作区冲突策略。
    pub fn set_workspace_conflict_policy(&self, session_id: &str, policy: WorkspaceConflictPolicy) {
        WorkspaceWriteTracker::global().set_policy(session_id, policy);
        if let Ok(session) = self.harness.session(session_id) {
            WorkspaceWriteTracker::global().set_policy(&session.meta().root_id(), policy);
        }
    }

    /// A06：扫描并安全恢复会话中「已发起写工具但无完成回执」的遗留意图（校验权限版本与磁盘摘要）。
    pub fn recover_interrupted_tools(
        &self,
        session_id: &str,
        run_id: Option<uuid::Uuid>,
    ) -> Result<Vec<djg_core::ToolRecoveryOutcome>> {
        self.harness.recover_interrupted_tools(session_id, run_id)
    }

    pub fn configure_session_run(&self, session_id: &str, options: SessionRunOptions) {
        self.set_workspace_conflict_policy(session_id, options.workspace_conflict_policy);
    }

    pub fn workspace_conflict_policy(&self, session_id: &str) -> WorkspaceConflictPolicy {
        WorkspaceWriteTracker::global().policy_for(session_id)
    }

    /// 读取某次运行已落盘的执行证据（旧会话无文件时返回 `Ok(None)`）。
    pub fn run_evidence(&self, session_id: &str, run_id: uuid::Uuid) -> Result<Option<RunEvidence>> {
        Ok(self.harness.run_evidence(session_id, run_id)?)
    }

    pub fn latest_run_evidence(&self, session_id: &str) -> Result<Option<RunEvidence>> {
        Ok(self.harness.latest_run_evidence(session_id)?)
    }

    /// 按会话 `seq` 补读已提交事件并给出历史/实时切换点。
    pub fn replay_events(&self, session_id: &str, from_seq: u64, to_seq: u64) -> Result<PersistedPage> {
        Ok(self.harness.replay_session_events(session_id, from_seq, to_seq)?)
    }

    /// A10：按会话 + 运行号查询验证分级（无持久化证据时返回 `Ok(None)`）。
    pub fn verification_grade_for_run(
        &self,
        session_id: &str,
        run_id: uuid::Uuid,
    ) -> Result<Option<djg_core::VerificationGrade>> {
        Ok(self.harness.verification_grade_for_run(session_id, run_id)?)
    }

    /// A10：按会话最近一次有证据的运行查询验证分级。
    pub fn latest_verification_grade(&self, session_id: &str) -> Result<Option<djg_core::VerificationGrade>> {
        Ok(self.harness.latest_verification_grade(session_id)?)
    }

    /// A10：从定时任务运行记录 `RunRecord` 直接计算分级（供桌面任务列表调用）。
    pub fn task_run_verification_grade(&self, run: &RunRecord) -> Result<djg_core::VerificationGrade> {
        Ok(self.harness.task_run_verification_grade(run)?)
    }

    pub fn task_verification_grade(&self, task: &Task) -> Result<djg_core::VerificationGrade> {
        Ok(self.harness.task_verification_grade(task)?)
    }

    /// 无人值守执行一轮任务（不附带验证器，验证结论记为 `unverified`）。
    /// 一旦检测到属于该根会话（含子任务）的审批或提问请求，立即取消运行并返回错误。
    pub async fn run_unattended(&self, session_id: &str, text: impl Into<String>) -> Result<UnattendedReport> {
        let text = text.into();
        let (mut collected, offer, target) = self.collect_unattended(session_id, text.clone(), false).await?;
        drop(offer);
        let verification = VerificationReport::unverified();
        Ok(self.finish_unattended(&text, &mut collected, target.run_id, verification, None).await)
    }

    /// 在同一会话的下一轮开始前调用宿主验证器。错过取证时机时返回 `NeedsReview`。
    ///
    /// 该入口保留非 `'static` 闭包兼容（直接在调用任务里执行验证器）；
    /// 需要验证器回调本身超时的宿主请用 [`Self::run_unattended_and_verify_with_timeout`]
    /// 或 [`Self::run_unattended_and_verify_with_options`]（默认 30 秒超时由 `VerifierOptions::default` 提供）。
    pub async fn run_unattended_and_verify<F>(
        &self,
        session_id: &str,
        text: impl Into<String>,
        verify: F,
    ) -> Result<UnattendedReport>
    where
        F: FnOnce(&Path) -> VerificationReport,
    {
        let text = text.into();
        let (mut collected, offer, target) = self.collect_unattended(session_id, text.clone(), true).await?;
        let verification = match offer.and_then(VerificationOffer::claim) {
            Some(guard) => verify(guard.workspace()),
            None => VerificationReport::needs_review("run evidence is unavailable", Vec::new()),
        };
        Ok(self.finish_unattended(&text, &mut collected, target.run_id, verification, None).await)
    }

    /// 带验证器回调超时的独立验证入口（超时时长可配置）。
    pub async fn run_unattended_and_verify_with_timeout<F>(
        &self,
        session_id: &str,
        text: impl Into<String>,
        timeout: Duration,
        verify: F,
    ) -> Result<UnattendedReport>
    where
        F: FnOnce(&Path) -> VerificationReport + Send + 'static,
    {
        self.run_unattended_and_verify_with_options(session_id, text, VerifierOptions { timeout }, verify).await
    }

    /// 带 `VerifierOptions`（默认 30 秒超时）的独立验证入口。
    ///
    /// 超时通过 `spawn_blocking` + `tokio::time::timeout` 放弃等待阻塞回调并立即释放 `VerificationGuard`，
    /// 后续排队运行随即放行。回调闭包只接收拥有所有权的 `PathBuf` 工作区副本与 `'static` 数据；
    /// 超时后迟到的 `VerificationReport` 随被分离的任务结果一起丢弃，不会写回本轮或下一轮证据。
    pub async fn run_unattended_and_verify_with_options<F>(
        &self,
        session_id: &str,
        text: impl Into<String>,
        options: VerifierOptions,
        verify: F,
    ) -> Result<UnattendedReport>
    where
        F: FnOnce(&Path) -> VerificationReport + Send + 'static,
    {
        let text = text.into();
        let (mut collected, offer, target) = self.collect_unattended(session_id, text.clone(), true).await?;
        let verification = match offer.and_then(VerificationOffer::claim) {
            Some(guard) => {
                let workspace: PathBuf = guard.workspace().to_path_buf();
                let guard_run_id = guard.run_id();
                let guard_gen = guard.generation();
                // 注意 guard 留在当前异步任务中，闭包只捕获 workspace 与 verify。
                let handle = tokio::task::spawn_blocking(move || verify(&workspace));
                match tokio::time::timeout(options.timeout, handle).await {
                    Ok(Ok(report)) => {
                        drop(guard);
                        report
                    }
                    Ok(Err(join_err)) => {
                        drop(guard);
                        if join_err.is_panic() {
                            std::panic::resume_unwind(join_err.into_panic());
                        }
                        VerificationReport::needs_review(format!("verifier failed: {join_err}"), Vec::new())
                    }
                    Err(_) => {
                        drop(guard);
                        VerificationReport::needs_review(
                            format!(
                                "verifier timed out after {} ms (run_id={guard_run_id}, generation={guard_gen})",
                                options.timeout.as_millis()
                            ),
                            vec![VerificationCase {
                                name: "verifier_timeout".into(),
                                passed: false,
                                detail: format!("run_id={guard_run_id} generation={guard_gen}"),
                                ..Default::default()
                            }],
                        )
                    }
                }
            }
            None => VerificationReport::needs_review("run evidence is unavailable", Vec::new()),
        };
        Ok(self.finish_unattended(&text, &mut collected, target.run_id, verification, None).await)
    }

    /// 带预设交付要求的独立验证：验证器拿到本次运行上下文（工作区、运行号、本轮工具回执），
    /// 每条用例归到一条要求下并可引用本轮证据。落盘前核对证据归属——引用本轮之外的工具回执、
    /// 失败的工具结果，或预设要求没有用例覆盖，都不能判通过，按需人工核对处理。
    pub async fn run_unattended_with_acceptance<F>(
        &self,
        session_id: &str,
        text: impl Into<String>,
        spec: AcceptanceSpec,
        verify: F,
    ) -> Result<UnattendedReport>
    where
        F: FnOnce(&VerifierContext) -> VerificationReport,
    {
        let text = text.into();
        let (mut collected, offer, target) = self.collect_unattended(session_id, text.clone(), true).await?;
        let verification = match offer.and_then(VerificationOffer::claim) {
            Some(guard) => verify(&self.verifier_context(&collected, guard.workspace())),
            None => VerificationReport::needs_review("run evidence is unavailable", Vec::new()),
        };
        Ok(self.finish_unattended(&text, &mut collected, target.run_id, verification, Some(spec)).await)
    }

    /// 同 [`Self::run_unattended_with_acceptance`]，验证器回调带超时（默认 30 秒由 `VerifierOptions::default` 提供）。
    pub async fn run_unattended_with_acceptance_and_options<F>(
        &self,
        session_id: &str,
        text: impl Into<String>,
        spec: AcceptanceSpec,
        options: VerifierOptions,
        verify: F,
    ) -> Result<UnattendedReport>
    where
        F: FnOnce(&VerifierContext) -> VerificationReport + Send + 'static,
    {
        let text = text.into();
        let (mut collected, offer, target) = self.collect_unattended(session_id, text.clone(), true).await?;
        let verification = match offer.and_then(VerificationOffer::claim) {
            Some(guard) => {
                let context = self.verifier_context(&collected, guard.workspace());
                let guard_run_id = guard.run_id();
                let guard_gen = guard.generation();
                // 注意 guard 留在当前异步任务中，闭包只捕获 context 与 verify。
                let handle = tokio::task::spawn_blocking(move || verify(&context));
                match tokio::time::timeout(options.timeout, handle).await {
                    Ok(Ok(report)) => {
                        drop(guard);
                        report
                    }
                    Ok(Err(join_err)) => {
                        drop(guard);
                        if join_err.is_panic() {
                            std::panic::resume_unwind(join_err.into_panic());
                        }
                        VerificationReport::needs_review(format!("verifier failed: {join_err}"), Vec::new())
                    }
                    Err(_) => {
                        drop(guard);
                        VerificationReport::needs_review(
                            format!(
                                "verifier timed out after {} ms (run_id={guard_run_id}, generation={guard_gen})",
                                options.timeout.as_millis()
                            ),
                            vec![VerificationCase {
                                name: "verifier_timeout".into(),
                                passed: false,
                                detail: format!("run_id={guard_run_id} generation={guard_gen}"),
                                ..Default::default()
                            }],
                        )
                    }
                }
            }
            None => VerificationReport::needs_review("run evidence is unavailable", Vec::new()),
        };
        Ok(self.finish_unattended(&text, &mut collected, target.run_id, verification, Some(spec)).await)
    }

    fn verifier_context(&self, collected: &CollectedRun, workspace: &Path) -> VerifierContext {
        VerifierContext {
            workspace: workspace.to_path_buf(),
            run_id: collected.run_id,
            session_id: collected.session.id.clone(),
            tool_receipts: collected.tool_receipts.clone(),
            final_message: collected.final_message.clone(),
        }
    }

    pub(crate) async fn collect_unattended(
        &self,
        session_id: &str,
        text: String,
        verify: bool,
    ) -> Result<(CollectedRun, Option<VerificationOffer>, RunTarget)> {
        let session = self.harness.session(session_id)?;
        let djg_core::agent::TrackedRun { target, events, mut finished } = self
            .harness
            .agent(&session)
            .submit_tracked_user(vec![Part::Text { text }], verify)?
            .await
            .map_err(|_| Error::msg("queued message cancelled before start"))?;

        let model_fallback = session.meta().model;
        let mut collected = CollectedRun {
            session: session.clone(),
            run_id: target.run_id,
            outcome: RunOutcome {
                session_id: session_id.to_owned(),
                run_id: Some(target.run_id),
                status: crate::RunStatus::Running,
                message: String::new(),
                failure: None,
                loop_aborted: false,
            },
            approval_events: 0,
            question_events: 0,
            edited_files: Vec::new(),
            checkpoints: Vec::new(),
            restrictions: Vec::new(),
            restriction_details: Vec::new(),
            tool_calls: 0,
            write_calls: 0,
            request_count: 0,
            total_usage: djg_core::Usage::default(),
            cost: None,
            started_at_ms: 0,
            finished_at_ms: 0,
            last_event_seq: 0,
            seen_seqs: HashSet::new(),
            tool_receipts: Vec::new(),
            final_message: String::new(),
        };
        let mut interaction_error: Option<String> = None;
        let mut handoff: Option<Option<VerificationOffer>> = None;
        let mut finished_open = true;

        let outcome = loop {
            tokio::select! {
                biased;
                item = events.next_item() => {
                    match item.map_err(|_| Error::msg("run subscription closed"))? {
                        BusStreamItem::Gap(_) => {
                            if let Some(done) = collected.replay_missed(self) {
                                break done;
                            }
                        }
                        BusStreamItem::Event(event) => {
                            match &event {
                                crate::HarnessEvent::Live { event: LiveEvent::ApprovalRequested(req), .. }
                                    if interaction_error.is_none() && req.root_session_id == session_id =>
                                {
                                    collected.approval_events += 1;
                                    self.control(&target, RunAction::Stop);
                                    interaction_error = Some(format!(
                                        "unexpected approval request in unattended run: tool={} summary={}",
                                        req.tool, req.summary
                                    ));
                                }
                                crate::HarnessEvent::Live { event: LiveEvent::QuestionRequested(req), .. }
                                    if interaction_error.is_none() && req.root_session_id == session_id =>
                                {
                                    collected.question_events += 1;
                                    self.control(&target, RunAction::Stop);
                                    interaction_error = Some(format!(
                                        "unexpected question request in unattended run: call_id={}",
                                        req.call_id
                                    ));
                                }
                                crate::HarnessEvent::Session { session_id: sid, event: sev }
                                    if *sid == session_id && sev.run_id == Some(target.run_id) =>
                                {
                                    if collected.started_at_ms == 0 {
                                        collected.started_at_ms = sev.ts.timestamp_millis();
                                    }
                                    if let Some(done) =
                                        collected.apply_event(self, sev, model_fallback.as_ref())
                                    {
                                        break done;
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                res = &mut finished, if finished_open => {
                    finished_open = false;
                    match res {
                        Ok(offer) => handoff = Some(offer),
                        Err(_) => return Err(Error::msg("run exited before verification handoff")),
                    }
                }
            }
        };

        collected.outcome = outcome;
        drop(events);
        let offer = match handoff {
            Some(offer) => offer,
            None => finished.await.map_err(|_| Error::msg("run exited before verification handoff"))?,
        };

        if let Some(msg) = interaction_error {
            return Err(Error::msg(msg));
        }

        // 合并工具管线各边界显式登记的分类（覆盖通用文本回退分类），并补预算边界原因。
        let registered = djg_core::restriction::restrictions_for_run(session_id, target.run_id);
        for detail in registered {
            if let Some(call_id) = detail.call_id.as_deref()
                && let Some(existing) =
                    collected.restriction_details.iter_mut().find(|d| d.call_id.as_deref() == Some(call_id))
            {
                *existing = detail;
                continue;
            }
            if !collected.restriction_details.contains(&detail) {
                collected.restriction_details.push(detail);
            }
        }
        if collected.outcome.failure == Some(djg_core::FailureKind::Budget)
            && !collected.restriction_details.iter().any(|d| d.kind == LimitationKind::BudgetExceeded)
        {
            collected.restriction_details.push(RestrictionDetail {
                tool: "model".into(),
                call_id: None,
                kind: LimitationKind::BudgetExceeded,
                message: collected.outcome.message.clone(),
                run_id: Some(target.run_id),
            });
        }

        Ok((collected, offer, target))
    }

    pub(crate) async fn finish_unattended(
        &self,
        text: &str,
        collected: &mut CollectedRun,
        run_id: uuid::Uuid,
        mut verification: VerificationReport,
        acceptance: Option<AcceptanceSpec>,
    ) -> UnattendedReport {
        // 落盘前核对证据归属：预设要求与证据引用都必须能回到本轮记录。
        let requirements = acceptance
            .map(|spec| {
                if verification.verifier.is_none() {
                    verification.verifier = Some(spec.verifier);
                }
                bind_evidence(&mut verification, &collected.tool_receipts, &spec.requirements);
                spec.requirements
            })
            .unwrap_or_default();
        let subtasks = self.harness.collect_subtask_evidence(&collected.session.id, run_id);
        let workspace_conflicts = WorkspaceWriteTracker::global().conflicts_for_run(&collected.session.id, run_id);
        let needs_review = workspace_conflicts.iter().any(|c| !c.blocked);
        let verification_timed_out =
            verification.cases.iter().any(|c| c.name == "verifier_timeout" || c.name.starts_with("command_timeout:"));
        let (prompt_sha256, prompt_chars, prompt_excerpt) = RunEvidence::prompt_fingerprint(text);
        let finished_at_ms = if collected.finished_at_ms > 0 { collected.finished_at_ms } else { now_ms() };
        let totals_with_subtasks = RunDeliveryTotals::compute(
            &collected.edited_files,
            &collected.checkpoints,
            &collected.total_usage,
            collected.cost.as_ref(),
            collected.tool_calls as u64,
            collected.write_calls as u64,
            collected.request_count,
            &subtasks,
        );
        let evidence = RunEvidence {
            schema_version: 1,
            session_id: collected.session.id.clone(),
            run_id,
            workspace: collected.session.meta().workspace,
            prompt_sha256,
            prompt_chars,
            prompt_excerpt,
            status: collected.outcome.status,
            failure: collected.outcome.failure,
            termination_reason: collected.outcome.message.clone(),
            loop_aborted: collected.outcome.loop_aborted,
            edited_files: collected.edited_files.clone(),
            checkpoints: collected.checkpoints.clone(),
            verification: Some(verification.clone()),
            verification_timed_out,
            usage: collected.total_usage,
            request_count: collected.request_count,
            cost: collected.cost.clone(),
            tool_calls: collected.tool_calls as u64,
            write_calls: collected.write_calls as u64,
            restrictions: collected.restrictions.clone(),
            restriction_details: collected.restriction_details.clone(),
            subtasks: subtasks.clone(),
            totals_with_subtasks: totals_with_subtasks.clone(),
            workspace_conflicts,
            needs_review,
            started_at_ms: collected.started_at_ms,
            finished_at_ms,
            last_event_seq: collected.last_event_seq,
            requirements: requirements.clone(),
        };
        let requirement_results = evidence.requirement_results();
        let evidence_path = self.harness.save_run_evidence(&evidence).ok();
        UnattendedReport {
            outcome: collected.outcome.clone(),
            verification,
            approval_events: collected.approval_events,
            question_events: collected.question_events,
            edited_files: collected.edited_files.clone(),
            checkpoints: collected.checkpoints.clone(),
            restrictions: collected.restrictions.clone(),
            restriction_details: collected.restriction_details.clone(),
            tool_calls: collected.tool_calls,
            write_calls: collected.write_calls,
            request_count: collected.request_count,
            total_usage: collected.total_usage,
            cost: collected.cost.clone(),
            subtasks,
            totals_with_subtasks,
            evidence_path,
            requirements: requirement_results,
            tool_receipts: collected.tool_receipts.clone(),
        }
    }
}

/// 核对验证报告里的证据能否回到本轮记录，并检查预设要求是否都有用例覆盖。
///
/// - 引用的工具回执必须是**本轮**的（拿同会话下一轮或其他会话的产物交差会被识别）；
/// - 被引用为「通过」依据的工具结果不能是失败结果；同轮成功但什么都没改的回执（读取、搜索、
///   命令输出）只能作补充，一个通过的用例若只靠它们支撑，同样不算有可归属的证据；
/// - 用例归到未声明的要求 ID，或预设要求没有任何用例，都是归属问题。
///
/// 被判为证据不可归属的用例 `passed` 置 false 并记录原因；验证器给出 `Passed` 而存在归属问题时，
/// 整份报告降为 `NeedsReview`——缺少可归属的证据不能算通过，也不武断算失败。
fn bind_evidence(verification: &mut VerificationReport, receipts: &[ToolReceipt], requirements: &[Requirement]) {
    let declared: HashSet<&str> = requirements.iter().map(|r| r.id.as_str()).collect();
    let mut report_issues = Vec::new();
    // 验证器超时：没有做完任何断言，每条预设要求都要人工核对，而不是落成「未验证」。
    if verification.cases.iter().any(|c| c.name == "verifier_timeout") {
        for requirement in requirements {
            verification.cases.push(
                VerificationCase::new(
                    format!("verifier_timeout/{requirement}", requirement = requirement.id),
                    false,
                    "verifier timed out before asserting this requirement",
                )
                .for_requirement(requirement.id.clone())
                .with_evidence_issues(["verifier timed out".into()]),
            );
        }
    }
    for case in &mut verification.cases {
        if let Some(id) = case.requirement.as_deref()
            && !declared.contains(id)
        {
            let issue = format!("requirement `{id}` was not declared for this task");
            report_issues.push(format!("{}: {issue}", case.name));
            case.evidence_issues.push(issue);
        }
        for reference in &case.evidence {
            let problem = match reference.kind {
                EvidenceKind::ToolCall => match receipts.iter().find(|r| r.call_id == reference.target) {
                    None => Some(format!("tool receipt `{}` is not part of this run", reference.target)),
                    Some(r) if r.is_error => {
                        Some(format!("tool receipt `{}` ({}) is an error result", reference.target, r.tool))
                    }
                    Some(_) => None,
                },
                // 宿主产物在回读时按路径与摘要核对；此刻只要求引用非空。
                EvidenceKind::HostArtifact if reference.target.trim().is_empty() => {
                    Some("artifact path is empty".into())
                }
                EvidenceKind::HostArtifact => None,
            };
            if let Some(problem) = problem {
                case.evidence_issues.push(problem);
            }
        }
        // 同轮成功但什么都没改的回执（读取、搜索、命令输出）只是观测，不是交付证据：
        // 可以挂在有用例支撑的通过上作补充，但一个通过的用例若只靠它们，就没有可归属的证据。
        if case.passed && case.evidence_issues.is_empty() && !case.evidence.is_empty() {
            let supported = case.evidence.iter().any(|r| match r.kind {
                EvidenceKind::HostArtifact => true,
                EvidenceKind::ToolCall => {
                    receipts.iter().find(|x| x.call_id == r.target).is_some_and(|x| x.edited.is_some())
                }
            });
            if !supported {
                let observed: Vec<String> = case
                    .evidence
                    .iter()
                    .filter(|r| r.kind == EvidenceKind::ToolCall)
                    .filter_map(|r| receipts.iter().find(|x| x.call_id == r.target))
                    .map(|x| format!("{} {}", x.tool, x.call_id))
                    .collect();
                let issue = format!(
                    "case passes only on tool receipts that changed nothing ({observed:?}); host evidence or a write receipt is required"
                );
                report_issues.push(format!("{}: {issue}", case.name));
                case.evidence_issues.push(issue);
            }
        }
        if !case.evidence_issues.is_empty() && case.passed {
            case.passed = false;
        }
    }
    let covered: HashSet<&str> = verification.cases.iter().filter_map(|c| c.requirement.as_deref()).collect();
    for requirement in requirements {
        if !covered.contains(requirement.id.as_str()) {
            report_issues.push(format!("requirement `{}` has no verification case", requirement.id));
        }
    }
    let case_issues = verification.cases.iter().any(|c| !c.evidence_issues.is_empty());
    if !report_issues.is_empty() || case_issues {
        if verification.status == VerificationStatus::Passed {
            verification.status = VerificationStatus::NeedsReview;
        }
        if !verification.summary.is_empty() && !verification.summary.ends_with(']') {
            verification
                .summary
                .push_str(&format!(" [{} evidence issue(s)]", report_issues.len() + usize::from(case_issues)));
        }
    }
    verification.evidence_issues = report_issues;
}

/// 回读某次运行的证据引用并逐条核对（记录被清理、文件被改动、引用的是失败结果）。
pub fn recheck_evidence(
    harness: &djg_core::Harness,
    session_id: &str,
    run_id: uuid::Uuid,
) -> Result<Vec<EvidenceIssue>> {
    Ok(harness.recheck_evidence(session_id, run_id)?)
}

pub fn report_verification_grade(report: &UnattendedReport) -> djg_core::VerificationGrade {
    compute_verification_grade(report.outcome.status, Some(&report.verification), None)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64
}
