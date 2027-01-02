//! A10 验证分级徽标（后台异步计算并缓存）与任务完成通知分级（纯逻辑）。

use std::collections::HashMap;

use djg_core::Harness;
use djg_core::evidence::{RunEvidence, VerificationGrade};
use djg_core::schedule::{RunRecord, RunStatus};

use crate::kit;
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

/// 纯验证等级：直接映射宿主验证报告本身（无报告为 `Unverified`），与执行终态分开。
/// 供结果卡/任务列表合并后统一替换旧的 `compute_verification_grade` 显示口径。
pub fn pure_verification_grade(report: &djg_core::VerificationReport) -> VerificationGrade {
    djg_core::task_spec::pure_verification_grade(report)
}

pub fn grade_label(grade: VerificationGrade) -> &'static str {
    match grade {
        VerificationGrade::Passed => ::djg_l10n::t!("已通过"),
        VerificationGrade::Failed => ::djg_l10n::t!("未通过"),
        VerificationGrade::Unverified => ::djg_l10n::t!("未验证"),
        VerificationGrade::NeedsReview => ::djg_l10n::t!("需人工检查"),
    }
}

pub fn grade_tone(grade: VerificationGrade) -> Tone {
    match grade {
        VerificationGrade::Passed => Tone::Good,
        VerificationGrade::Failed => Tone::Bad,
        VerificationGrade::Unverified => Tone::Quiet,
        VerificationGrade::NeedsReview => Tone::Warn,
    }
}

pub fn grade_tag(grade: VerificationGrade, cx: &App) -> gpui_kit::component::tag::Tag {
    kit::tag(grade_tone(grade), grade_label(grade), cx)
}

pub fn cost_text(cost: &djg_core::evidence::CostSummary) -> String {
    crate::routing_bar::money_text(&djg_core::billing::Money { units: cost.units, currency: cost.currency.clone() })
}

#[derive(Clone, Debug)]
pub enum GradeQuery {
    Evidence { session_id: String, run_id: Option<uuid::Uuid> },
    TaskRun(Box<RunRecord>),
}

impl GradeQuery {
    pub fn cache_key(&self) -> String {
        match self {
            Self::Evidence { session_id, run_id } => {
                format!("ev:{session_id}:{}", run_id.map(|id| id.to_string()).unwrap_or_else(|| "latest".into()))
            }
            Self::TaskRun(run) => {
                format!("tr:{}:{:?}:{}:{}", run.session_id, run.id, run.at, run.finished_at.unwrap_or(0))
            }
        }
    }

    pub fn is_live(&self, harness: &Harness) -> bool {
        match self {
            Self::TaskRun(run) => run.status == RunStatus::Running,
            Self::Evidence { session_id, .. } => harness.agent_status(session_id).is_busy(),
        }
    }

    pub fn compute(&self, harness: &Harness) -> VerificationGrade {
        match self {
            Self::TaskRun(run) => harness.task_run_verification_grade(run).unwrap_or(VerificationGrade::Unverified),
            Self::Evidence { session_id, run_id } => {
                // 指定运行号只认该 run_id 的证据；未指定运行号时也只锚定 meta.latest_run 的运行号，不回退「最近一份证据」
                let target = match run_id {
                    Some(id) => Some(*id),
                    None => harness.cached_meta(session_id).and_then(|meta| meta.latest_run.map(|r| r.id)),
                };
                match target {
                    Some(id) => harness
                        .run_evidence(session_id, id)
                        .ok()
                        .flatten()
                        .map(|ev| {
                            ev.verification
                                .as_ref()
                                .map(pure_verification_grade)
                                .unwrap_or(VerificationGrade::Unverified)
                        })
                        .unwrap_or(VerificationGrade::Unverified),
                    None => VerificationGrade::Unverified,
                }
            }
        }
    }
}

static GRADE_CACHE: std::sync::OnceLock<parking_lot::Mutex<HashMap<String, VerificationGrade>>> =
    std::sync::OnceLock::new();
static GRADE_PENDING: std::sync::OnceLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
    std::sync::OnceLock::new();

fn grade_cache() -> &'static parking_lot::Mutex<HashMap<String, VerificationGrade>> {
    GRADE_CACHE.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

fn grade_pending() -> &'static parking_lot::Mutex<std::collections::HashSet<String>> {
    GRADE_PENDING.get_or_init(|| parking_lot::Mutex::new(std::collections::HashSet::new()))
}

/// 分级徽标：命中缓存直接画；未命中先在后台线程计算并缓存，完成后刷新窗口显示，不在主线程读盘。
pub fn grade_element(query: GradeQuery, model: &Entity<Model>, cx: &App) -> AnyElement {
    let key = query.cache_key();
    if let Some(grade) = grade_cache().lock().get(&key).copied() {
        return grade_tag(grade, cx).into_any_element();
    }
    let need_load = grade_pending().lock().insert(key.clone());
    if need_load {
        let harness = model.read(cx).core.harness.clone();
        cx.spawn(async move |cx| {
            let grade = cx
                .background_executor()
                .spawn({
                    let harness = harness.clone();
                    let query = query.clone();
                    async move { query.compute(&harness) }
                })
                .await;
            if !query.is_live(&harness) {
                grade_cache().lock().insert(key.clone(), grade);
            }
            grade_pending().lock().remove(&key);
            cx.update(|app| app.refresh_windows());
        })
        .detach();
    }
    div().into_any_element()
}

// ---- 任务完成通知分级（纯逻辑） ---------------------------------------------------------------

/// 运行结束时系统通知的四类细分。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompletionNoticeKind {
    VerifiedPassed,
    VerificationFailed,
    NeedsIntervention,
    ExecutionDone,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NoticeFlags {
    pub verification_timed_out: bool,
    pub unresolved_conflicts: bool,
    pub needs_review_flag: bool,
    pub approval_pending: bool,
}

/// 按运行终态、A10 分级与证据里的待介入信号选择唯一通知类别，不重复弹多条。
pub fn completion_notice_kind(status: RunStatus, grade: VerificationGrade, flags: NoticeFlags) -> CompletionNoticeKind {
    if flags.approval_pending
        || flags.verification_timed_out
        || flags.unresolved_conflicts
        || flags.needs_review_flag
        || grade == VerificationGrade::NeedsReview
        || status == RunStatus::Interrupted
        || status == RunStatus::Running
    {
        return CompletionNoticeKind::NeedsIntervention;
    }
    match (status, grade) {
        (RunStatus::Done, VerificationGrade::Passed) => CompletionNoticeKind::VerifiedPassed,
        (RunStatus::Done, VerificationGrade::Failed) => {
            // 验证报告未通过归为「验证失败」；未配置验证器但终态失败（grade 由 Failed 终态推出）归为需要介入
            CompletionNoticeKind::VerificationFailed
        }
        (RunStatus::Failed, _) => CompletionNoticeKind::NeedsIntervention,
        (RunStatus::Done, VerificationGrade::Unverified) | (_, VerificationGrade::Unverified) => {
            CompletionNoticeKind::ExecutionDone
        }
        (_, VerificationGrade::Passed | VerificationGrade::Failed | VerificationGrade::NeedsReview) => {
            CompletionNoticeKind::NeedsIntervention
        }
    }
}

/// 通知正文用的客观事实（全部由证据或运行记录得来，可空表示无证据）。
#[derive(Clone, Debug, Default)]
pub struct CompletionNoticeFacts {
    pub task_name: String,
    pub duration_ms: Option<u64>,
    pub verification_summary: String,
    pub passed_cases: usize,
    pub total_cases: usize,
    pub failure_reason: String,
    pub termination_reason: String,
}

pub fn completion_notice_title(kind: CompletionNoticeKind) -> &'static str {
    match kind {
        CompletionNoticeKind::VerifiedPassed => ::djg_l10n::t!("验证通过"),
        CompletionNoticeKind::VerificationFailed => ::djg_l10n::t!("验证失败"),
        CompletionNoticeKind::NeedsIntervention => ::djg_l10n::t!("需要介入"),
        CompletionNoticeKind::ExecutionDone => ::djg_l10n::t!("执行完成"),
    }
}

pub fn completion_notice_body(kind: CompletionNoticeKind, facts: &CompletionNoticeFacts) -> String {
    let mut parts = Vec::new();
    if !facts.task_name.trim().is_empty() {
        parts.push(::djg_l10n::t!("任务：{name}"; name: facts.task_name));
    }
    match kind {
        CompletionNoticeKind::VerifiedPassed => {
            if facts.total_cases > 0 {
                parts.push(
                    ::djg_l10n::t!("通过用例 {passed}/{total}"; passed: facts.passed_cases, total: facts.total_cases),
                );
            }
        }
        CompletionNoticeKind::VerificationFailed | CompletionNoticeKind::NeedsIntervention => {
            if !facts.verification_summary.is_empty() {
                parts.push(facts.verification_summary.clone());
            } else if !facts.failure_reason.is_empty() {
                parts.push(facts.failure_reason.clone());
            } else if !facts.termination_reason.is_empty() {
                parts.push(facts.termination_reason.clone());
            }
        }
        CompletionNoticeKind::ExecutionDone => {}
    }
    if let Some(ms) = facts.duration_ms {
        parts.push(::djg_l10n::t!("耗时 {duration}"; duration: kit::duration_ms(ms)));
    }
    if parts.is_empty() { completion_notice_title(kind).to_owned() } else { parts.join(" · ") }
}

pub fn notice_facts_from_evidence(
    task_name: &str,
    ev: Option<&RunEvidence>,
    fallback_duration: Option<u64>,
) -> CompletionNoticeFacts {
    let mut facts =
        CompletionNoticeFacts { task_name: task_name.to_owned(), duration_ms: fallback_duration, ..Default::default() };
    if let Some(ev) = ev {
        if ev.finished_at_ms > ev.started_at_ms && ev.started_at_ms > 0 {
            facts.duration_ms = Some((ev.finished_at_ms - ev.started_at_ms) as u64);
        }
        facts.termination_reason = ev.termination_reason.clone();
        facts.failure_reason = ev.failure.map(|f| f.label().to_owned()).unwrap_or_default();
        if let Some(v) = &ev.verification {
            facts.verification_summary = v.summary.clone();
            facts.total_cases = v.cases.len();
            facts.passed_cases = v.cases.iter().filter(|c| c.passed).count();
        }
    }
    facts
}

pub fn notice_flags_from_evidence(ev: Option<&RunEvidence>, approval_pending: bool) -> NoticeFlags {
    NoticeFlags {
        verification_timed_out: ev.is_some_and(|e| e.verification_timed_out),
        unresolved_conflicts: ev.is_some_and(|e| e.workspace_conflicts.iter().any(|c| !c.blocked)),
        needs_review_flag: ev.is_some_and(|e| e.needs_review),
        approval_pending,
    }
}

/// 从本轮匹配到的证据取分级；本轮无证据时返回 `Unverified`（执行终态由 `status` 单独表达，绝不借用别轮 Passed）。
pub fn grade_from_evidence_or_status(_status: RunStatus, ev: Option<&RunEvidence>) -> VerificationGrade {
    ev.map(RunEvidence::grade).unwrap_or(VerificationGrade::Unverified)
}

/// 在后台线程为一次定时任务运行匹配严格属于本轮的证据：显式 run_id 精确匹配，旧记录仅唯一可确认时采用。
pub fn evidence_for_run(harness: &Harness, run: &RunRecord) -> Option<RunEvidence> {
    harness.task_run_evidence(run).ok().flatten()
}

/// 定时任务完成时系统通知正文（四类之一，标题 + 耗时/验证摘要/失败原因），在后台线程调用。
pub fn schedule_completion_body(harness: &Harness, task_name: &str, run: &RunRecord, approval_pending: bool) -> String {
    let ev = evidence_for_run(harness, run);
    let grade = grade_from_evidence_or_status(run.status, ev.as_ref());
    let kind = completion_notice_kind(run.status, grade, notice_flags_from_evidence(ev.as_ref(), approval_pending));
    let title = completion_notice_title(kind);
    let fallback_duration = run.finished_at.filter(|f| *f >= run.at).map(|f| (f - run.at) as u64);
    let mut facts = notice_facts_from_evidence(task_name, ev.as_ref(), fallback_duration);
    if facts.failure_reason.is_empty() && run.status == RunStatus::Failed && !run.message.is_empty() {
        facts.failure_reason = run.message.chars().take(160).collect();
    }
    let detail = completion_notice_body(kind, &facts);
    ::djg_l10n::t!("{title}：{detail}"; title: title, detail: detail)
}

#[cfg(test)]
mod tests {
    use super::{
        CompletionNoticeFacts, CompletionNoticeKind, NoticeFlags, completion_notice_body, completion_notice_kind,
        grade_label, grade_tone,
    };
    use crate::kit;
    use crate::theme::Tone;
    use djg_core::VerificationGrade;
    use djg_core::schedule::RunStatus;

    #[test]
    fn 四级标签与颜色分支映射() {
        ::djg_l10n::with_locale("zh-CN", || {
            assert_eq!(grade_label(VerificationGrade::Passed), "已通过");
            assert_eq!(grade_label(VerificationGrade::Failed), "未通过");
            assert_eq!(grade_label(VerificationGrade::Unverified), "未验证");
            assert_eq!(grade_label(VerificationGrade::NeedsReview), "需人工检查");
            assert_eq!(grade_tone(VerificationGrade::Passed), Tone::Good);
            assert_eq!(grade_tone(VerificationGrade::Failed), Tone::Bad);
            assert_eq!(grade_tone(VerificationGrade::Unverified), Tone::Quiet);
            assert_eq!(grade_tone(VerificationGrade::NeedsReview), Tone::Warn);
        });
    }

    #[test]
    fn 完成通知四类分支互斥且准确() {
        assert_eq!(
            completion_notice_kind(RunStatus::Done, VerificationGrade::Passed, NoticeFlags::default()),
            CompletionNoticeKind::VerifiedPassed
        );
        assert_eq!(
            completion_notice_kind(RunStatus::Done, VerificationGrade::Failed, NoticeFlags::default()),
            CompletionNoticeKind::VerificationFailed
        );
        assert_eq!(
            completion_notice_kind(RunStatus::Done, VerificationGrade::Unverified, NoticeFlags::default()),
            CompletionNoticeKind::ExecutionDone
        );
        assert_eq!(
            completion_notice_kind(RunStatus::Done, VerificationGrade::NeedsReview, NoticeFlags::default()),
            CompletionNoticeKind::NeedsIntervention
        );
        // 验证器超时但分级未标 NeedsReview 时仍需要介入
        assert_eq!(
            completion_notice_kind(
                RunStatus::Done,
                VerificationGrade::Passed,
                NoticeFlags { verification_timed_out: true, ..Default::default() }
            ),
            CompletionNoticeKind::NeedsIntervention
        );
        // 跨会话未解决冲突
        assert_eq!(
            completion_notice_kind(
                RunStatus::Done,
                VerificationGrade::Passed,
                NoticeFlags { unresolved_conflicts: true, ..Default::default() }
            ),
            CompletionNoticeKind::NeedsIntervention
        );
        // 等待审批介入
        assert_eq!(
            completion_notice_kind(
                RunStatus::Done,
                VerificationGrade::Unverified,
                NoticeFlags { approval_pending: true, ..Default::default() }
            ),
            CompletionNoticeKind::NeedsIntervention
        );
        // 执行失败、被中断、非终态 Passed 覆盖
        assert_eq!(
            completion_notice_kind(RunStatus::Failed, VerificationGrade::Failed, NoticeFlags::default()),
            CompletionNoticeKind::NeedsIntervention
        );
        assert_eq!(
            completion_notice_kind(RunStatus::Interrupted, VerificationGrade::Unverified, NoticeFlags::default()),
            CompletionNoticeKind::NeedsIntervention
        );
        assert_eq!(
            completion_notice_kind(RunStatus::Failed, VerificationGrade::Passed, NoticeFlags::default()),
            CompletionNoticeKind::NeedsIntervention
        );
    }

    #[test]
    fn 定时完成通知不借用同会话上一轮证据() {
        use djg_core::evidence::{RunEvidence, VerificationReport};
        use djg_core::schedule::{RunRecord, RunStatus};
        use serde_json::json;

        let (_rig, core) = crate::testkit::boot(&[]);
        let harness = &core.harness;
        let sid = format!("sess-{}", djg_core::new_id());
        let r1 = uuid::Uuid::now_v7();
        let r2 = uuid::Uuid::now_v7();
        let now = chrono::Local::now().timestamp_millis();
        harness
            .save_run_evidence(&RunEvidence {
                session_id: sid.clone(),
                run_id: r1,
                status: RunStatus::Done,
                verification: Some(VerificationReport::passed("ROUND1_ONLY_SUMMARY", Vec::new())),
                started_at_ms: now - 86_400_000,
                finished_at_ms: now - 86_390_000,
                ..Default::default()
            })
            .unwrap();
        let rec2: RunRecord = serde_json::from_value(json!({
            "id": r2.simple().to_string(),
            "session_id": sid,
            "status": "failed",
            "at": now - 10_000,
            "finished_at": now - 1_000,
            "message": "second round failed"
        }))
        .unwrap();
        assert!(crate::verification::evidence_for_run(harness, &rec2).is_none());
        let body = crate::verification::schedule_completion_body(harness, "job", &rec2, false);
        assert!(!body.contains("ROUND1_ONLY_SUMMARY"), "通知不得包含上一轮验证摘要：{body}");
        assert_eq!(
            crate::verification::grade_from_evidence_or_status(RunStatus::Failed, None),
            djg_core::VerificationGrade::Unverified
        );
        harness.shutdown();
    }

    #[test]
    fn 通知正文附耗时验证摘要或失败原因() {
        ::djg_l10n::with_locale("zh-CN", || {
            let facts = CompletionNoticeFacts {
                task_name: "日报".into(),
                duration_ms: Some(2500),
                verification_summary: "测试未全通过".into(),
                passed_cases: 3,
                total_cases: 4,
                failure_reason: "命令退出码非零".into(),
                ..Default::default()
            };
            let passed = completion_notice_body(CompletionNoticeKind::VerifiedPassed, &facts);
            assert!(passed.contains("3/4") && passed.contains("日报"));
            let failed = completion_notice_body(CompletionNoticeKind::VerificationFailed, &facts);
            assert!(failed.contains("测试未全通过") && failed.contains(&kit::duration_ms(2500)));
            let intervene = completion_notice_body(
                CompletionNoticeKind::NeedsIntervention,
                &CompletionNoticeFacts { verification_summary: String::new(), ..facts },
            );
            assert!(intervene.contains("命令退出码非零"));
        });
    }
}
