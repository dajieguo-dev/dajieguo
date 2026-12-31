//! 无人值守执行与独立验证报告类型。
//!
//! 任何审批或提问事件都会立即取消当前运行并返回错误；
//! 运行终态（`RunOutcome`）与宿主独立验证结论（`VerificationReport`）分开记录，
//! 模型自述成功不能替代验证器结论。

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{Client, Error, EventKind, FinishReason, HarnessEvent, LiveEvent, Part, Result, RunAction, RunOutcome};

/// 独立验证状态：与运行状态（`RunStatus`）分开记录。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Passed,
    Failed,
    Unverified,
    NeedsReview,
}

/// 单项独立验证用例的结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationCase {
    pub name: String,
    pub passed: bool,
    pub detail: String,
}

/// 宿主独立验证结论。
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
    pub tool_calls: usize,
    pub write_calls: usize,
    pub total_usage: djg_core::Usage,
}

impl Client {
    /// 当前事件总线上仍存活的订阅者数量。
    pub fn subscriber_count(&self) -> usize {
        self.harness.bus().subscriber_count()
    }

    /// 无人值守执行一轮任务（不附带验证器，验证结论记为 `unverified`）。
    /// 一旦检测到属于该根会话（含子任务）的审批或提问请求，立即取消运行并返回错误。
    pub async fn run_unattended(&self, session_id: &str, text: impl Into<String>) -> Result<UnattendedReport> {
        self.run_unattended_inner::<fn(&Path) -> VerificationReport>(session_id, text.into(), None).await
    }

    /// 在同一会话的下一轮开始前调用宿主验证器。错过取证时机时返回 `NeedsReview`。
    /// 回调应短时完成并且只读取工作区。宿主需隔离其他会话和外部进程的写入。
    pub async fn run_unattended_and_verify<F>(
        &self,
        session_id: &str,
        text: impl Into<String>,
        verify: F,
    ) -> Result<UnattendedReport>
    where
        F: FnOnce(&Path) -> VerificationReport,
    {
        self.run_unattended_inner(session_id, text.into(), Some(verify)).await
    }

    async fn run_unattended_inner<F>(
        &self,
        session_id: &str,
        text: String,
        verify: Option<F>,
    ) -> Result<UnattendedReport>
    where
        F: FnOnce(&Path) -> VerificationReport,
    {
        let session = self.harness.session(session_id)?;
        let djg_core::agent::TrackedRun { target, events, mut finished } = self
            .harness
            .agent(&session)
            .submit_tracked_user(vec![Part::Text { text }], verify.is_some())?
            .await
            .map_err(|_| Error::msg("queued message cancelled before start"))?;

        let mut loop_aborted = false;
        let mut approval_events = 0usize;
        let mut question_events = 0usize;
        let mut edited_files = Vec::new();
        let mut checkpoints = Vec::new();
        let mut restrictions = Vec::new();
        let mut tool_calls = 0usize;
        let mut write_calls = 0usize;
        let mut total_usage = djg_core::Usage::default();
        let mut interaction_error: Option<String> = None;

        let outcome = loop {
            let event = tokio::select! {
                biased;
                event = events.recv() => event.map_err(|_| Error::msg("run subscription closed"))?,
                _ = &mut finished => return Err(Error::msg("run ended without a terminal event")),
            };
            match event {
                HarnessEvent::Live { event: LiveEvent::ApprovalRequested(req), .. }
                    if interaction_error.is_none() && req.root_session_id == session_id =>
                {
                    approval_events += 1;
                    self.control(&target, RunAction::Stop);
                    interaction_error = Some(format!(
                        "unexpected approval request in unattended run: tool={} summary={}",
                        req.tool, req.summary
                    ));
                }
                HarnessEvent::Live { event: LiveEvent::QuestionRequested(req), .. }
                    if interaction_error.is_none() && req.root_session_id == session_id =>
                {
                    question_events += 1;
                    self.control(&target, RunAction::Stop);
                    interaction_error =
                        Some(format!("unexpected question request in unattended run: call_id={}", req.call_id));
                }
                HarnessEvent::Session { session_id: sid, event }
                    if sid == session_id && event.run_id == Some(target.run_id) =>
                {
                    match &event.kind {
                        EventKind::AssistantMessage { finish, usage, .. } => {
                            if *finish == FinishReason::LoopAborted {
                                loop_aborted = true;
                            }
                            if let Some(u) = usage {
                                total_usage.add(u);
                            }
                        }
                        EventKind::ToolCall { .. } => {
                            tool_calls += 1;
                        }
                        EventKind::ToolResult { name, content, is_error, display, .. } => {
                            if *is_error {
                                restrictions.push(format!("{name}: {content}"));
                            } else if let Some(djg_core::ToolDisplay::Diff { path, checkpoint, .. }) = display {
                                write_calls += 1;
                                edited_files.push(path.clone());
                                if let Some(cp) = checkpoint {
                                    checkpoints.push(cp.clone());
                                }
                            } else if matches!(name.as_str(), "edit" | "write") {
                                write_calls += 1;
                            }
                        }
                        EventKind::TurnFinished { status, message, failure } => {
                            break RunOutcome {
                                session_id: sid,
                                run_id: event.run_id,
                                status: *status,
                                message: message.clone(),
                                failure: *failure,
                                loop_aborted,
                            };
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        };

        drop(events);
        let offer = finished.await.map_err(|_| Error::msg("run exited before verification handoff"))?;

        if let Some(msg) = interaction_error {
            return Err(Error::msg(msg));
        }

        let verification = match verify {
            None => VerificationReport::unverified(),
            Some(verify) => match offer.and_then(djg_core::agent::VerificationOffer::claim) {
                Some(guard) => verify(guard.workspace()),
                None => VerificationReport::needs_review("run evidence is unavailable", Vec::new()),
            },
        };
        Ok(UnattendedReport {
            outcome,
            verification,
            approval_events,
            question_events,
            edited_files,
            checkpoints,
            restrictions,
            tool_calls,
            write_calls,
            total_usage,
        })
    }
}
