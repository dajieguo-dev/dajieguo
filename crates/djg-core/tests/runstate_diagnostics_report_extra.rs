//! RunState 分类与摘要、revision_hash、诊断追踪与脱敏、每日报告 day_lines/batches/Totals 的补充测试。
use std::path::PathBuf;
use std::sync::Once;

use chrono::{Local, NaiveDate, TimeZone, Utc};
use djg_core::control::{RunControl, RunOwner};
use djg_core::diagnostics::{DataSource, MonitorPhase};
use djg_core::event::{LiveEvent, NoticeLevel};
use djg_core::report::{CommandCount, Outcome as ReportOutcome, SessionFacts, Totals, batches, day_lines};
use djg_core::runstate::{LiveFacts, Overlay, RunFacts, RunState, SessionFold, classify, digest, digest_session};
use djg_core::schedule::{RunStatus, Schedule, SkipKind, SkippedRun, Task, WorkflowMember};
use djg_core::tool::{ToolDisplay, ToolKind};
use djg_core::*;
use serde_json::json;
use uuid::Uuid;

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = PathBuf::from("/tmp/djg-test-core-agent");
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只执行一次。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

fn base_facts() -> RunFacts {
    RunFacts {
        owner: RunOwner::ThisProcess,
        live: None,
        approvals: 0,
        questions: 0,
        background: false,
        queued: 0,
        idle_queue_paused: false,
        save_failed: false,
        latest: None,
    }
}

#[test]
fn runstate优先级补充与unverified中间态() {
    ensure_home();
    // 所有 14 个状态的标签与集合谓词自洽
    let all = [
        RunState::Stopping,
        RunState::Pausing,
        RunState::WaitingApproval,
        RunState::WaitingAnswer,
        RunState::Paused,
        RunState::QueuePaused,
        RunState::Running,
        RunState::Queued,
        RunState::Done,
        RunState::Failed,
        RunState::Interrupted,
        RunState::Skipped,
        RunState::Unverified,
        RunState::Idle,
    ];
    for s in all {
        assert!(!s.label().is_empty());
        if s.needs_you() {
            assert_eq!(s.rank(), 0);
            assert!(s.is_open() && !s.is_finished());
        }
        assert!(s.is_open() == (s.rank() <= 3));
    }
    assert!(!RunState::Unverified.is_open() && !RunState::Unverified.is_finished());
    assert!(RunState::Skipped.is_finished() && RunState::Skipped.rank() == 4);

    // 后台任务仍在跑 + 排队 + 暂停队列：busy 优先于 QueuePaused
    let mut f = base_facts();
    f.background = true;
    f.queued = 2;
    f.idle_queue_paused = true;
    let v = classify(&f);
    assert_eq!(v.state, RunState::Running);
    assert!(v.queue_paused);

    // OtherProcess 且无终态时，即使还有排队也先显示 Running（排在 f.queued > 0 分支之前）
    f = base_facts();
    f.owner = RunOwner::OtherProcess;
    f.latest = Some(None);
    f.queued = 3;
    let v = classify(&f);
    assert_eq!(v.state, RunState::Running);
    assert_eq!(v.overlay, Overlay::ReadOnly);

    // save_failed 与 OtherProcess 同时存在时 Unsaved 覆盖 ReadOnly
    f.save_failed = true;
    assert_eq!(classify(&f).overlay, Overlay::Unsaved);

    // Paused 优先于 QueuePaused，Stopping 优先于 WaitingApproval
    f = base_facts();
    f.live = Some(LiveFacts { control: RunControl::Paused, busy: false, queue_paused: true });
    assert_eq!(classify(&f).state, RunState::Paused);
    f.live = Some(LiveFacts { control: RunControl::Stopping, busy: false, queue_paused: true });
    f.approvals = 1;
    assert_eq!(classify(&f).state, RunState::Stopping);
}

#[test]
fn revision_hash确定性与分隔符防串位() {
    ensure_home();
    assert_eq!(revision_hash(std::iter::empty::<&str>()), 0xcbf2_9ce4_8422_2325);
    assert_eq!(revision_hash(["a", "b"]), revision_hash(["a", "b"]));
    assert_ne!(revision_hash(["ab", "c"]), revision_hash(["a", "bc"]));
    assert_ne!(revision_hash([""]), revision_hash(["", ""]));
    assert_ne!(revision_hash(["a"]), revision_hash(["a", ""]));
    assert_ne!(revision_hash(["a"]), revision_hash(["A"]));
}

fn ev(seq: u64, run_id: Option<Uuid>, kind: EventKind) -> SessionEvent {
    SessionEvent { seq, ts: Utc::now(), run_id, kind }
}

#[test]
fn run_digest命令失败与文件汇总和空会话() {
    ensure_home();
    let run = Uuid::new_v4();
    let other = Uuid::new_v4();
    let result = |seq: u64, id: &str, is_error: bool, status: Option<RunStatus>, display: Option<ToolDisplay>| {
        ev(
            seq,
            Some(run),
            EventKind::ToolResult {
                call_id: id.into(),
                name: "t".into(),
                content: String::new(),
                is_error,
                status,
                display,
                duration_ms: 5,
                images: vec![],
            },
        )
    };
    let call = |seq: u64, id: &str, kind: ToolKind| {
        ev(
            seq,
            Some(run),
            EventKind::ToolCall {
                call_id: id.into(),
                name: "t".into(),
                arguments: json!({}),
                tool_kind: kind,
                summary: "sum".into(),
            },
        )
    };
    let cmd = |c: &str, code: Option<i32>| ToolDisplay::Command {
        command: c.into(),
        output: String::new(),
        exit_code: code,
        truncated: false,
    };

    let events = vec![
        call(1, "c1", ToolKind::Execute),
        result(2, "c1", false, None, Some(cmd("false", Some(1)))), // is_error=false 但退出码 1 -> 失败
        call(3, "c2", ToolKind::Execute),
        result(4, "c2", false, Some(RunStatus::Interrupted), Some(cmd("sleep", None))), // status Interrupted -> 失败
        call(5, "c3", ToolKind::Browser),
        result(6, "c3", false, None, None),
        ev(7, Some(other), EventKind::Notice { level: NoticeLevel::Error, text: "别运行".into() }),
    ];
    let d = digest(run, &events);
    assert_eq!(d.command_calls, 2);
    assert_eq!(d.commands.len(), 2);
    assert_eq!(d.failed_commands(), 2);
    assert!(d.wrote, "Browser 也算副作用");
    assert!(!d.proven_read_only());
    assert_eq!(d.status, None);
    assert_eq!((d.first_seq, d.last_seq), (1, 6), "别的运行的 seq 不计入首尾");

    let empty = digest(Uuid::new_v4(), &events);
    assert_eq!((empty.first_seq, empty.last_seq), (0, 0));
    assert_eq!(empty.reply, "");

    // SessionFold 增量推送和整批结果一致
    let mut fold = SessionFold::new();
    for e in &events {
        fold.push(e);
    }
    let f = fold.finish();
    let whole = digest_session(&events);
    assert_eq!(f.commands, whole.commands);
    assert_eq!(f.wrote, whole.wrote);
}

#[test]
fn classify_phase映射覆盖所有agent_status与run_state() {
    ensure_home();
    let mut f = base_facts();
    f.live = Some(LiveFacts { control: RunControl::Running, busy: true, queue_paused: false });
    for (status, phase) in [
        (AgentStatus::Thinking, MonitorPhase::Thinking),
        (AgentStatus::RunningTools, MonitorPhase::RunningTools),
        (AgentStatus::WaitingUser, MonitorPhase::WaitingApproval),
        (AgentStatus::Compacting, MonitorPhase::Compacting),
        (AgentStatus::Sleeping, MonitorPhase::Sleeping),
        (AgentStatus::Idle, MonitorPhase::RunningTools),
    ] {
        assert_eq!(classify_phase(&f, status), phase);
    }
    f.live = Some(LiveFacts { control: RunControl::Paused, busy: false, queue_paused: false });
    assert_eq!(classify_phase(&f, AgentStatus::Thinking), MonitorPhase::Paused);
    f = base_facts();
    assert_eq!(classify_phase(&f, AgentStatus::Thinking), MonitorPhase::Idle);
    assert!(MonitorPhase::WaitingApproval.is_waiting_user() && MonitorPhase::WaitingAnswer.is_waiting_user());
    assert!(
        !MonitorPhase::Paused.is_active()
            && !MonitorPhase::QueuePaused.is_active()
            && !MonitorPhase::Queued.is_active()
    );
    assert!(MonitorPhase::Stopping.is_active() && MonitorPhase::Sleeping.is_active());
    assert!(
        DataSource::Live.is_live() && !DataSource::HistoryOnly.is_live() && !DataSource::Gap { missed: 1 }.is_live()
    );
}

#[test]
fn 诊断追踪器live过滤吞吐四舍五入waiting维护与容量裁剪() {
    ensure_home();
    let run = Uuid::new_v4();
    let other_run = Uuid::new_v4();
    let mut t = DiagnosticTracker::new("root", Some(run), 2);
    assert_eq!(t.root_session_id(), "root");
    assert_eq!(t.run_id(), Some(run));
    assert_eq!(t.source(), DataSource::NotCaptured);

    // 非根会话、错误 run_id 都被拒绝
    assert!(!t.apply_live_event("child", Some(run), &LiveEvent::Throughput { tps: 10.0, tokens: 5 }));
    assert!(!t.apply_live_event("root", Some(other_run), &LiveEvent::Throughput { tps: 10.0, tokens: 5 }));

    assert!(t.apply_live_event("root", Some(run), &LiveEvent::Throughput { tps: 12.6, tokens: 42 }));
    assert_eq!(t.throughput_tps(), Some(13));
    assert_eq!(t.step_tokens(), 42);
    t.apply_live_event("root", Some(run), &LiveEvent::Throughput { tps: -5.0, tokens: 3 });
    assert_eq!(t.throughput_tps(), Some(0));
    t.apply_live_event("root", Some(run), &LiveEvent::Reset);
    assert_eq!((t.throughput_tps(), t.step_tokens()), (None, 0));

    // Status(Idle) 保持原 phase 不变
    t.apply_live_event("root", None, &LiveEvent::Status(AgentStatus::Sleeping));
    assert_eq!(t.phase(), MonitorPhase::Sleeping);
    t.apply_live_event("root", None, &LiveEvent::Status(AgentStatus::Idle));
    assert_eq!(t.phase(), MonitorPhase::Sleeping);

    // 子会话审批事件按 root_session_id 收纳并按 interaction_id 去重
    let areq = ApprovalRequest {
        id: "ap1".into(),
        session_id: "child".into(),
        root_session_id: "root".into(),
        call_id: "c1".into(),
        tool: "bash".into(),
        tool_kind: ToolKind::Execute,
        summary: "s".into(),
        detail: None,
        paths: vec![],
        reason: "r".into(),
        risk: Risk::Normal,
        scope_label: None,
        policy_revision: 0,
        args_digest: String::new(),
        restore: None,
    };
    assert!(t.apply_live_event("child", None, &LiveEvent::ApprovalRequested(areq.clone())));
    assert!(t.apply_live_event("child", None, &LiveEvent::ApprovalRequested(areq)));
    assert_eq!(t.waiting().len(), 1);
    assert_eq!(t.phase(), MonitorPhase::WaitingApproval);
    t.apply_live_event("any-session", None, &LiveEvent::InteractionResolved { id: "ap1".into() });
    assert!(t.waiting().is_empty());

    // 容量为 2 的环形裁剪：Retrying 连续推入 4 次，保留最新 2 条且 dropped_activities 增加
    let base = t.activity_count();
    for attempt in 1..=4 {
        t.apply_live_event(
            "root",
            Some(run),
            &LiveEvent::Retrying { attempt, delay_ms: 10, message: "secret message".into() },
        );
    }
    assert_eq!(t.activity_count(), 2);
    assert!(t.dropped_activities() >= 2);
    let attempts: Vec<Option<u32>> = t.activities().map(|a| a.attempt).collect();
    assert_eq!(attempts, vec![Some(3), Some(4)], "保留最新的活动：起点 {base}");

    let summary = t.build_redacted_summary(None);
    let text = summary.to_json_pretty();
    assert!(!text.contains("root"), "真实会话 ID 被别名替换：{text}");
    assert!(text.contains("sess-1") && text.contains("run-1"));
    assert_eq!(summary.schema_version, 1);

    // mark_gap 标记需要重拉快照，attach_snapshot 对齐后清除标记
    t.mark_gap(5);
    assert!(t.needs_resnapshot() && matches!(t.source(), DataSource::Gap { .. }));
    let snap = sample_snapshot("root", Some(run));
    t.attach_snapshot(&snap);
    assert!(!t.needs_resnapshot() && t.phase() == snap.phase);
    assert_eq!(snap.run_short_id().unwrap().len(), 8);
    assert_eq!(snap.redacted_summary().schema_version, 1);
}

fn sample_snapshot(root: &str, run: Option<Uuid>) -> RunDiagnosticSnapshot {
    RunDiagnosticSnapshot {
        root_session_id: root.into(),
        session_title: "标题".into(),
        project: None,
        run_id: run,
        owner: RunOwner::ThisProcess,
        control: None,
        revision: 1,
        phase: MonitorPhase::Thinking,
        run_state: RunState::Running,
        overlay: Overlay::None,
        source: DataSource::Live,
        queue_paused: false,
        queued: 0,
        step_index: 1,
        max_steps: Some(100),
        last_seq: 10,
        started_at_ms: None,
        last_progress_at_ms: None,
        updated_at_ms: 0,
        waiting: Vec::new(),
        activities: Vec::new(),
        dropped_activities: 0,
        anomalies: 0,
        throughput_tps: None,
        step_tokens: 0,
    }
}

fn local_at(date: NaiveDate, hour: u32) -> i64 {
    Local.from_local_datetime(&date.and_hms_opt(hour, 0, 0).unwrap()).single().unwrap().timestamp_millis()
}

fn run_rec(id: &str, status: RunStatus, at: i64, scheduled: Option<i64>) -> djg_core::schedule::RunRecord {
    djg_core::schedule::RunRecord {
        id: if id.is_empty() { None } else { Some(id.into()) },
        scheduled_for: scheduled,
        retry_of: None,
        at,
        reserved_daily: 0,
        budget_day: None,
        session_id: format!("s-{id}"),
        agent_run_id: None,
        status,
        finished_at: None,
        message: String::new(),
        template: None,
        platform_blocked: false,
        commands: None,
    }
}

#[test]
fn report_day_lines状态映射去重日期归属跳过与排序() {
    ensure_home();
    let date = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
    let prev = NaiveDate::from_ymd_opt(2026, 12, 29).unwrap();

    let mut t1 = Task::new("任务A", "prompt", Schedule::Daily { hour: 9, minute: 0 }, 0);
    t1.id = "t1".into();
    t1.workspace = Some("b-dir".into());
    let mut wf = WorkflowMember::new("g1", "晨检");
    wf.confirm = Some("确认无误".into());
    t1.workflow = Some(wf);

    let r_running = run_rec("r1", RunStatus::Running, local_at(date, 9), Some(local_at(date, 9)));
    let r_done = run_rec("r2", RunStatus::Done, local_at(date, 10), None);
    let r_failed = run_rec("r3", RunStatus::Failed, local_at(date, 11), None);
    let r_interrupted = run_rec("r4", RunStatus::Interrupted, local_at(date, 12), None);
    let r_unsupported = run_rec("r5", RunStatus::Done, local_at(date, 13), None);
    let r_prev_day = run_rec("r6", RunStatus::Done, local_at(prev, 23), Some(local_at(prev, 23)));
    // last_run 与 recent_runs 重复 id 只算一次
    t1.last_run = Some(r_running.clone());
    t1.recent_runs = vec![r_running, r_done, r_failed, r_interrupted, r_unsupported, r_prev_day];

    // 跳过记录：Missed 与 None（默认 Blocked）都进当天，昨天跳过不进
    t1.recent_skips = vec![
        SkippedRun { at: local_at(date, 14), reason: "错过".into(), kind: Some(SkipKind::Missed) },
        SkippedRun { at: local_at(date, 15), reason: "冲突".into(), kind: None },
        SkippedRun { at: local_at(prev, 14), reason: "昨天".into(), kind: Some(SkipKind::Missed) },
    ];

    let lines = day_lines(&[t1], date, |r| match r.id.as_deref() {
        Some("r1") => SessionFacts {
            waiting: true,
            alive: true,
            platform_blocked: false,
            commands: Some(CommandCount { total: 1, failed: 0 }),
        },
        Some("r5") => SessionFacts { waiting: false, alive: false, platform_blocked: true, commands: None },
        _ => SessionFacts {
            waiting: false,
            alive: r.status == RunStatus::Running,
            platform_blocked: false,
            commands: None,
        },
    });

    // r1,r2,r3,r4,r5 五条运行 + 2 条跳过 = 7 行
    assert_eq!(lines.len(), 7, "{lines:#?}");
    // 全部在同一 workspace b-dir 下，按 at 排序：09(r1) -> 10(r2) -> ... -> 15(skip)
    assert_eq!(lines[0].outcome, ReportOutcome::WaitingApproval);
    assert_eq!(lines[1].outcome, ReportOutcome::Done);
    assert_eq!(lines[2].outcome, ReportOutcome::Failed);
    assert_eq!(lines[3].outcome, ReportOutcome::Interrupted);
    assert_eq!(lines[4].outcome, ReportOutcome::Unsupported);
    assert_eq!(lines[5].outcome, ReportOutcome::Missed);
    assert_eq!(lines[6].outcome, ReportOutcome::Skipped);
    assert_eq!(lines[0].commands, Some(CommandCount { total: 1, failed: 0 }));
    assert!(lines[5].confirm.is_some(), "计划时刻触发且有 confirm 的检查组成员有确认项");
    assert_eq!(lines[5].confirm.as_ref().unwrap().message, "确认无误");

    // 手动运行不属于检查组批次；无 workspace 的排在有 workspace 前面
    let mut manual = Task::new("手动", "p", Schedule::Daily { hour: 1, minute: 0 }, 0);
    manual.id = "t0".into();
    manual.recent_runs = vec![run_rec("m1", RunStatus::Done, local_at(date, 8), None)];
    let mut all_tasks = vec![t1_for_manual_check()];
    all_tasks.push(manual);
    let l2 = day_lines(&all_tasks, date, |_| SessionFacts::default());
    assert!(l2.iter().any(|l| l.task_id == "t0" && l.group.is_none()));
    assert_eq!(l2[0].task_id, "t0", "workspace None 排在最前");

    // batches 只按计划时刻与 group 聚合，手动运行不进批次
    let grouped = day_lines(&[t1_for_manual_check()], date, |r| SessionFacts {
        waiting: false,
        alive: r.status == RunStatus::Running,
        platform_blocked: false,
        commands: None,
    });
    let bs = batches(&grouped);
    assert_eq!(bs.len(), 1, "同一组同一计划时刻合成一批");
    assert_eq!(bs[0].group_id, "g1");
    assert!(!bs[0].finished() || bs[0].totals.running == 0);
}

fn t1_for_manual_check() -> Task {
    let date = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
    let at = local_at(date, 9);
    let mut t = Task::new("晨检1", "p", Schedule::Daily { hour: 9, minute: 0 }, 0);
    t.id = "w1".into();
    t.workflow = Some(WorkflowMember::new("g1", "晨检"));
    t.recent_runs =
        vec![run_rec("a", RunStatus::Done, at, Some(at)), run_rec("b", RunStatus::Done, at + 1000, Some(at))];
    t.recent_runs[1].scheduled_for = None; // 第二条是手动运行，不进批次
    t
}

#[test]
fn report_totals与outcome排序和summary_line() {
    ensure_home();
    let date = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
    let at = local_at(date, 10);
    let statuses = [RunStatus::Done, RunStatus::Failed, RunStatus::Running, RunStatus::Interrupted];
    let mut t = Task::new("t", "p", Schedule::Daily { hour: 10, minute: 0 }, 0);
    t.id = "tt".into();
    t.recent_runs =
        statuses.iter().enumerate().map(|(i, s)| run_rec(&format!("r{i}"), *s, at + i as i64, None)).collect();
    let lines = day_lines(&[t], date, |r| SessionFacts {
        waiting: false,
        alive: r.status == RunStatus::Running,
        platform_blocked: false,
        commands: None,
    });
    let totals = Totals::of(&lines);
    assert_eq!(totals.total(), 4);
    assert_eq!((totals.done, totals.failed, totals.running, totals.interrupted), (1, 1, 1, 1));
    assert_eq!(totals.attention(), 2, "失败与中断需要关注，运行中和已完成不算");

    assert!(ReportOutcome::Failed.rank() < ReportOutcome::WaitingApproval.rank());
    assert!(ReportOutcome::WaitingApproval.rank() < ReportOutcome::Unsupported.rank());
    assert!(ReportOutcome::Unsupported.rank() < ReportOutcome::Done.rank());
    assert!(ReportOutcome::Running.is_open() && ReportOutcome::WaitingApproval.is_open());
    assert!(!ReportOutcome::Interrupted.is_open());
    assert!(ReportOutcome::Skipped.needs_attention() && !ReportOutcome::Running.needs_attention());
    for o in [
        ReportOutcome::Unsupported,
        ReportOutcome::Failed,
        ReportOutcome::WaitingApproval,
        ReportOutcome::Interrupted,
        ReportOutcome::Missed,
        ReportOutcome::Skipped,
        ReportOutcome::Running,
        ReportOutcome::Done,
    ] {
        assert!(!o.label().is_empty());
    }
    let s = djg_core::report::summary_line(&totals);
    assert!(s.contains("4") && s.contains(totals.done.to_string().as_str()));
    let empty_s = djg_core::report::summary_line(&Totals::default());
    assert!(empty_s.contains("0"));
}
