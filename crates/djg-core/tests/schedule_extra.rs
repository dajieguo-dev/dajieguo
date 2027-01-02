use chrono::{
    DateTime, Duration, Local, LocalResult, NaiveDate, NaiveDateTime, TimeZone, Timelike, Utc, offset::FixedOffset,
};
use djg_core::event::{NoticeLevel, SessionEvent};
use djg_core::report::CommandCount;
use djg_core::schedule::{RunRecord, RunStatus, Schedule, SkipKind, SkippedRun, Task, WorkflowMember, run_outcome};
use djg_core::settings::{PermissionMode, SandboxMode};
use djg_core::template::TemplateRef;
use djg_core::{EventKind, FinishReason, Part};
use serde_json::json;

fn utc_ms(y: i32, m: u32, d: u32, h: u32, min: u32) -> i64 {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap().timestamp_millis()
}

fn event(kind: EventKind) -> SessionEvent {
    SessionEvent { seq: 1, ts: Utc::now(), run_id: None, kind }
}

fn assistant(text: &str, finish: FinishReason) -> SessionEvent {
    event(EventKind::AssistantMessage {
        text: text.to_string(),
        reasoning: None,
        tool_calls: Vec::new(),
        usage: None,
        finish,
        model: None,
        provider_data: None,
        timing: None,
    })
}

fn user_msg(injected: bool) -> SessionEvent {
    event(EventKind::UserMessage { parts: vec![Part::text("继续")], injected, queued_id: None, model: None })
}

// 模拟美东 2026 年夏令时规则：03-08 02:00 跳到 03:00，11-01 02:00 回拨到 01:00（重复 01:00-02:00）。
#[derive(Clone)]
struct DstTz;

impl DstTz {
    fn std_offset() -> FixedOffset {
        FixedOffset::west_opt(5 * 3600).unwrap()
    }
    fn dst_offset() -> FixedOffset {
        FixedOffset::west_opt(4 * 3600).unwrap()
    }
    fn dst_naive_date(y: i32, m: u32, d: u32, h: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, 0, 0).unwrap()
    }
}

impl TimeZone for DstTz {
    type Offset = FixedOffset;

    fn from_offset(offset: &Self::Offset) -> Self {
        assert!(offset.local_minus_utc() == -5 * 3600 || offset.local_minus_utc() == -4 * 3600);
        DstTz
    }

    fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<Self::Offset> {
        self.offset_from_local_datetime(&local.and_hms_opt(12, 0, 0).unwrap())
    }

    fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<Self::Offset> {
        let start = Self::dst_naive_date(2026, 3, 8, 2);
        let end = Self::dst_naive_date(2026, 11, 1, 2);
        if *local >= start && *local < start + Duration::hours(1) {
            return LocalResult::None;
        }
        let repeat_end = end;
        let repeat_start = Self::dst_naive_date(2026, 11, 1, 1);
        if *local >= repeat_start && *local < repeat_end {
            // 故意把较晚的 UTC 对应偏移放在第一个，验证 resolve 自己比较大小选较早的一次
            return LocalResult::Ambiguous(Self::std_offset(), Self::dst_offset());
        }
        if *local >= start && *local < end {
            return LocalResult::Single(Self::dst_offset());
        }
        LocalResult::Single(Self::std_offset())
    }

    fn offset_from_utc_date(&self, utc: &NaiveDate) -> Self::Offset {
        self.offset_from_utc_datetime(&utc.and_hms_opt(12, 0, 0).unwrap())
    }

    fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
        // 本地 2026-03-08 02:00（跳变前 UTC-5）对应 UTC 07:00；回拨完成后进入冬令时的分界为 UTC 06:00
        let dst_start_utc = NaiveDate::from_ymd_opt(2026, 3, 8).unwrap().and_hms_opt(7, 0, 0).unwrap();
        let dst_end_utc = NaiveDate::from_ymd_opt(2026, 11, 1).unwrap().and_hms_opt(6, 0, 0).unwrap();
        if *utc >= dst_start_utc && *utc < dst_end_utc { Self::dst_offset() } else { Self::std_offset() }
    }
}

#[test]
fn schedule_validate_covers_all_variants() {
    assert!(Schedule::Every { minutes: 1 }.validate().is_ok());
    assert!(Schedule::Every { minutes: 60 }.validate().is_ok());
    assert!(Schedule::Every { minutes: 0 }.validate().is_err());
    assert!(Schedule::Once { at: 0 }.validate().is_ok());
    assert!(Schedule::Once { at: -1 }.validate().is_ok());

    assert!(Schedule::Daily { hour: 0, minute: 0 }.validate().is_ok());
    assert!(Schedule::Daily { hour: 23, minute: 59 }.validate().is_ok());
    assert!(Schedule::Daily { hour: 24, minute: 0 }.validate().is_err());
    assert!(Schedule::Daily { hour: 0, minute: 60 }.validate().is_err());

    assert!(Schedule::Weekly { days: vec![1, 7], hour: 9, minute: 0 }.validate().is_ok());
    assert!(Schedule::Weekly { days: vec![1, 1], hour: 9, minute: 0 }.validate().is_ok());
    assert!(Schedule::Weekly { days: vec![], hour: 9, minute: 0 }.validate().is_err());
    assert!(Schedule::Weekly { days: vec![0], hour: 9, minute: 0 }.validate().is_err());
    assert!(Schedule::Weekly { days: vec![8], hour: 9, minute: 0 }.validate().is_err());
    assert!(Schedule::Weekly { days: vec![1], hour: 24, minute: 0 }.validate().is_err());

    assert!(Schedule::Monthly { day: 1, hour: 9, minute: 0 }.validate().is_ok());
    assert!(Schedule::Monthly { day: 31, hour: 9, minute: 0 }.validate().is_ok());
    assert!(Schedule::Monthly { day: 0, hour: 9, minute: 0 }.validate().is_err());
    assert!(Schedule::Monthly { day: 32, hour: 9, minute: 0 }.validate().is_err());
    assert!(Schedule::Monthly { day: 15, hour: 0, minute: 60 }.validate().is_err());

    assert!(Schedule::Cron { expr: "*/15 9-17 * JAN-MAR MON-FRI".to_string() }.validate().is_ok());
    for bad in [
        "",
        "0 9 * *",
        "0 9 * * * *",
        "60 * * * *",
        "* 24 * * *",
        "* * 0 * *",
        "* * 32 * *",
        "* * * 13 *",
        "* * * * 8",
        "*/0 * * * *",
    ] {
        assert!(Schedule::Cron { expr: bad.to_string() }.validate().is_err(), "{bad} 应该报错");
    }
}

#[test]
fn schedule_next_after_every_and_once_and_invalid() {
    let every = Schedule::Every { minutes: 5 };
    assert_eq!(every.next_after(1_000), Some(1_000 + 300_000));
    // 未通过 validate 的 0 分钟规则 next_in 退化为 1 分钟
    assert_eq!(Schedule::Every { minutes: 0 }.next_in(&FixedOffset::east_opt(0).unwrap(), 0), Some(60_000));

    let once = Schedule::Once { at: 10_000 };
    assert_eq!(once.next_after(9_999), Some(10_000));
    assert_eq!(once.next_after(10_000), None, "严格晚于 after 才触发");
    assert_eq!(once.next_after(20_000), None);

    let invalid = Schedule::Daily { hour: 25, minute: 0 };
    assert_eq!(invalid.next_in(&FixedOffset::east_opt(0).unwrap(), 0), None);
}

#[test]
fn schedule_daily_weekly_monthly_cross_timezone_fixed_offsets() {
    // 固定偏移 +08:00 和 -05:00 下，同一个 UTC after 对应的下一次本地 09:00 不同
    let east8 = FixedOffset::east_opt(8 * 3600).unwrap();
    let west5 = FixedOffset::west_opt(5 * 3600).unwrap();
    let daily = Schedule::Daily { hour: 9, minute: 0 };
    let after = utc_ms(2026, 1, 15, 1, 0); // east8 本地 09:00 整，west5 本地前一天 20:00
    let next_east = daily.next_in(&east8, after).unwrap();
    assert_eq!(DateTime::from_timestamp_millis(next_east).unwrap().with_timezone(&east8).hour(), 9);
    // east8 本地 09:00 已等于 after，严格晚于所以顺延到明天 09:00（UTC 01:00）
    assert_eq!(next_east, utc_ms(2026, 1, 16, 1, 0));
    assert_eq!(daily.next_in(&west5, after), Some(utc_ms(2026, 1, 15, 14, 0))); // west5 今天 09:00 = UTC 14:00

    // Weekly 多选、乱序、重复与 7=周日
    let weekly = Schedule::Weekly { days: vec![7, 1, 1], hour: 8, minute: 30 };
    // 2026-01-15 是周四
    assert_eq!(
        weekly.next_in(&east8, after),
        Some(east8.with_ymd_and_hms(2026, 1, 18, 8, 30, 0).unwrap().timestamp_millis())
    ); // 周日
    assert_eq!(
        weekly.next_in(&east8, weekly.next_in(&east8, after).unwrap()),
        Some(east8.with_ymd_and_hms(2026, 1, 19, 8, 30, 0).unwrap().timestamp_millis())
    ); // 下一个周一

    // Monthly 小月钳制：31 号在 2 月取最后一天（平年 2-28，闰年 2-29）
    let m31 = Schedule::Monthly { day: 31, hour: 6, minute: 0 };
    assert_eq!(
        m31.next_in(&east8, east8.with_ymd_and_hms(2026, 1, 31, 7, 0, 0).unwrap().timestamp_millis()),
        Some(east8.with_ymd_and_hms(2026, 2, 28, 6, 0, 0).unwrap().timestamp_millis())
    );
    assert_eq!(
        m31.next_in(&east8, east8.with_ymd_and_hms(2028, 1, 31, 7, 0, 0).unwrap().timestamp_millis()),
        Some(east8.with_ymd_and_hms(2028, 2, 29, 6, 0, 0).unwrap().timestamp_millis())
    );
    let m30 = Schedule::Monthly { day: 30, hour: 6, minute: 0 };
    assert_eq!(
        m30.next_in(&east8, east8.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap().timestamp_millis()),
        Some(east8.with_ymd_and_hms(2026, 2, 28, 6, 0, 0).unwrap().timestamp_millis())
    );

    // next_after 走本机 Local 时区，与 next_in(&Local) 一致
    assert_eq!(daily.next_after(after), daily.next_in(&Local, after));
}

#[test]
fn schedule_dst_spring_forward_nonexistent_time_shifts_one_hour() {
    let tz = DstTz;
    // 2026-03-08 本地 02:30 不存在，应顺延到 03:30 EDT（UTC-4 = UTC 07:30）
    let after = Utc.with_ymd_and_hms(2026, 3, 8, 6, 0, 0).unwrap().timestamp_millis(); // 本地 01:00 EST
    let next = Schedule::Daily { hour: 2, minute: 30 }.next_in(&tz, after).unwrap();
    assert_eq!(next, utc_ms(2026, 3, 8, 7, 30));

    // 03-08 02:00 不存在顺延到 03:00（07:00 UTC）；下一次 03-09 02:00 EDT = 06:00 UTC，间隔 23 小时
    let d2 = Schedule::Daily { hour: 2, minute: 0 };
    let first = d2.next_in(&tz, after).unwrap();
    assert_eq!(first, utc_ms(2026, 3, 8, 7, 0));
    let second = d2.next_in(&tz, first).unwrap();
    assert_eq!(second, utc_ms(2026, 3, 9, 6, 0));
    assert_eq!(second - first, 23 * 3_600_000);

    // 02:59 顺延到 03:59；在顺延后的 03:30（UTC 07:30）之后查询，当天不会再触发一次 02:59
    let d259 = Schedule::Daily { hour: 2, minute: 59 };
    assert_eq!(d259.next_in(&tz, after), Some(utc_ms(2026, 3, 8, 7, 59)));
    assert_eq!(d259.next_in(&tz, utc_ms(2026, 3, 8, 7, 30)), Some(utc_ms(2026, 3, 9, 6, 59)));
}

#[test]
fn schedule_dst_fall_back_ambiguous_time_fires_once_earlier_instant() {
    let tz = DstTz;
    // 2026-11-01 本地 01:30 出现两次：UTC 05:30（EDT）与 UTC 06:30（EST），取较早的 05:30
    let before = utc_ms(2026, 11, 1, 4, 0); // 本地 00:00 EDT
    let d130 = Schedule::Daily { hour: 1, minute: 30 };
    assert_eq!(d130.next_in(&tz, before), Some(utc_ms(2026, 11, 1, 5, 30)));

    // 已经过了较早的 01:30（如 UTC 05:45，本地回拨后 01:45 EDT）：今天不再补第二次，下一次是明天 01:30 EST（06:30 UTC）
    assert_eq!(d130.next_in(&tz, utc_ms(2026, 11, 1, 5, 45)), Some(utc_ms(2026, 11, 2, 6, 30)));
    // 回拨后的第二遍 01:10（UTC 06:10，本地钟点 01:10）：本地比较 naive 01:30 > 01:10，但 resolve 出的 05:30 不大于 after，跳过
    assert_eq!(d130.next_in(&tz, utc_ms(2026, 11, 1, 6, 10)), Some(utc_ms(2026, 11, 2, 6, 30)));
}

#[test]
fn cron_cjk_not_used_names_steps_and_or_semantics() {
    let tz = FixedOffset::east_opt(0).unwrap();
    // 月份英文缩写与周缩写、单值带步长 5/15、问号通配
    let s = Schedule::Cron { expr: "5/20 9-10 ? JAN,MAR MON-FRI".to_string() };
    assert!(s.validate().is_ok());
    // 日写 ? 与 * 在「分 时 日 月 周」等价语义下的展开由 next_in 校验（此处用纯 * 对照常规星期规则）
    let weekdays = Schedule::Cron { expr: "5/20 9-10 * JAN,MAR MON-FRI".to_string() };
    let after = tz.with_ymd_and_hms(2026, 1, 2, 9, 10, 0).unwrap().timestamp_millis(); // 周五 09:10
    let first = weekdays.next_in(&tz, after).unwrap();
    // 9 点的第 25 分（5/20 为 5,25,45）在 09:10 之后是 09:25
    assert_eq!(first, tz.with_ymd_and_hms(2026, 1, 2, 9, 25, 0).unwrap().timestamp_millis());

    // 日和周同时非 * 时满足其一；日带 */2 时两个都得满足
    let either = Schedule::Cron { expr: "0 9 1 * 1".to_string() };
    let d = either.next_in(&tz, tz.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap().timestamp_millis()).unwrap();
    assert_eq!(d, tz.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap().timestamp_millis()); // 1-5 周一

    let both = Schedule::Cron { expr: "0 9 */2 * 1".to_string() };
    // */2 从 1 起 -> 奇数日；找既是奇数日又是周一的日期（2026-01-05 是周一，5 是奇数，满足！）
    let b = both.next_in(&tz, tz.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap().timestamp_millis()).unwrap();
    assert_eq!(b, tz.with_ymd_and_hms(2026, 1, 5, 9, 0, 0).unwrap().timestamp_millis());
    // 下一个：2026-01-19 周一（19 奇数），因为 1-12 的奇数周一在 1-5 之后：1-5 已是奇数，下个周一 1-12 偶数不行，1-19 奇数
    let b2 = both.next_in(&tz, b).unwrap();
    assert_eq!(b2, tz.with_ymd_and_hms(2026, 1, 19, 9, 0, 0).unwrap().timestamp_millis());

    // 闰日每 4 年命中：2-29 在 2026 之后命中 2028-02-29
    let leap = Schedule::Cron { expr: "0 9 29 2 *".to_string() };
    assert_eq!(
        leap.next_in(&tz, tz.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap().timestamp_millis()),
        Some(tz.with_ymd_and_hms(2028, 2, 29, 9, 0, 0).unwrap().timestamp_millis())
    );

    // 周日 7 与 0 等价，英文 sun 与 0 等价
    for expr in ["0 9 * * 7", "0 9 * * sun", "0 9 * * SUN"] {
        let sc = Schedule::Cron { expr: expr.to_string() };
        // 2026-01-02 周五 -> 下个周日 2026-01-04
        assert_eq!(
            sc.next_in(&tz, tz.with_ymd_and_hms(2026, 1, 2, 10, 0, 0).unwrap().timestamp_millis()),
            Some(tz.with_ymd_and_hms(2026, 1, 4, 9, 0, 0).unwrap().timestamp_millis()),
            "{expr}"
        );
    }
}

#[test]
fn schedule_describe_extra_variants_and_serde_roundtrip() {
    assert_eq!(Schedule::Every { minutes: 1 }.describe(), "每分钟");
    assert_eq!(Schedule::Every { minutes: 60 }.describe(), "每小时");
    assert_eq!(Schedule::Every { minutes: 120 }.describe(), "每 2 小时");
    assert_eq!(Schedule::Every { minutes: 90 }.describe(), "每 90 分钟");
    assert_eq!(Schedule::Daily { hour: 7, minute: 5 }.describe(), "每天 07:05");
    assert_eq!(Schedule::Weekly { days: vec![1, 2, 3, 4, 5, 6, 7], hour: 8, minute: 0 }.describe(), "每天 08:00");
    assert_eq!(Schedule::Weekly { days: vec![5, 1, 3, 2, 4, 1], hour: 8, minute: 0 }.describe(), "每个工作日 08:00");
    assert_eq!(Schedule::Weekly { days: vec![7, 6], hour: 8, minute: 0 }.describe(), "每周六、日 08:00");
    assert_eq!(Schedule::Monthly { day: 31, hour: 9, minute: 30 }.describe(), "每月 31 号 09:30");
    assert!(Schedule::Once { at: 1_700_000_000_000 }.describe().ends_with(" 一次"));
    assert_eq!(Schedule::Cron { expr: "0 9 * *".into() }.describe(), "Cron：0 9 * *");

    for s in [
        Schedule::Every { minutes: 15 },
        Schedule::Daily { hour: 6, minute: 45 },
        Schedule::Weekly { days: vec![1, 4], hour: 12, minute: 30 },
        Schedule::Monthly { day: 15, hour: 0, minute: 0 },
        Schedule::Cron { expr: "0 8 * * 1-5".into() },
        Schedule::Once { at: 1_800_000_000_000 },
    ] {
        let text = serde_json::to_string(&s).unwrap();
        let back: Schedule = serde_json::from_str(&text).unwrap();
        assert_eq!(s, back);
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(value.get("kind").is_some(), "tagged serde 必须带 kind 字段: {text}");
    }
}

#[test]
fn task_defaults_new_vs_legacy_json_deserialization() {
    let now = 1_700_000_000_000;
    let t = Task::new("日报", "汇总昨天的提交", Schedule::Daily { hour: 9, minute: 0 }, now);
    assert_eq!(t.name, "日报");
    assert_eq!(t.prompt, "汇总昨天的提交");
    assert_eq!(t.created_at, now);
    assert_eq!(t.permission_mode, PermissionMode::Plan, "新建任务默认只读规划");
    assert_eq!(t.sandbox_mode, SandboxMode::ReadOnly, "新建任务默认只读沙箱");
    assert!(t.enabled && t.catch_up && !t.reviewed_policy);
    assert_eq!(t.read_project_memory, Some(false));
    assert!(!t.is_running());
    assert_eq!(t.id.len(), 32, "new_id 生成无连字符 UUID hex 字符串");
    let t2 = Task::new("a", "b", Schedule::Once { at: 1 }, now);
    assert_ne!(t.id, t2.id);

    // 旧版本落盘 JSON 缺少新字段：permission_mode 默认 Auto、sandbox_mode 默认 WorkspaceWrite、enabled/catch_up 默认 true
    let legacy = json!({
        "id": "legacy-1",
        "name": "旧任务",
        "prompt": "跑一下",
        "schedule": {"kind": "every", "minutes": 30}
    });
    let back: Task = serde_json::from_value(legacy).unwrap();
    assert_eq!(back.permission_mode, PermissionMode::Auto);
    assert_eq!(back.sandbox_mode, SandboxMode::WorkspaceWrite);
    assert!(back.enabled && back.catch_up && !back.reviewed_policy);
    assert_eq!(back.read_project_memory, None);
    assert_eq!(back.recent_runs, Vec::new());
    assert!(back.next_run.is_none() && back.workflow.is_none());

    let round = serde_json::to_string(&t).unwrap();
    let t_back: Task = serde_json::from_str(&round).unwrap();
    assert_eq!(t, t_back);
}

#[test]
fn run_record_skip_and_workflow_serde_and_status() {
    for (status, s) in [
        (RunStatus::Running, "running"),
        (RunStatus::Done, "done"),
        (RunStatus::Failed, "failed"),
        (RunStatus::Interrupted, "interrupted"),
    ] {
        assert_eq!(serde_json::to_string(&status).unwrap(), format!("\"{s}\""));
        assert!(!status.label().is_empty());
    }
    for (kind, s) in [(SkipKind::Missed, "missed"), (SkipKind::Overlap, "overlap"), (SkipKind::Blocked, "blocked")] {
        assert_eq!(serde_json::to_string(&kind).unwrap(), format!("\"{s}\""));
    }

    let mut rec = RunRecord {
        id: None,
        scheduled_for: None,
        retry_of: None,
        at: 123,
        reserved_daily: 0,
        budget_day: None,
        session_id: String::new(),
        agent_run_id: None,
        status: RunStatus::Running,
        finished_at: None,
        message: String::new(),
        template: None,
        platform_blocked: false,
        commands: None,
    };
    let mut task = Task::new("t", "p", Schedule::Once { at: 999 }, 0);
    task.last_run = Some(rec.clone());
    assert!(task.is_running());
    rec.status = RunStatus::Done;
    task.last_run = Some(rec.clone());
    assert!(!task.is_running());
    task.last_run.as_mut().unwrap().status = RunStatus::Running;
    task.last_run.as_mut().unwrap().session_id = "sess".into();
    assert!(task.is_running());

    // 默认值字段与 skip_serializing_if：false/None/空 Vec 不序列化
    let json_text = serde_json::to_string(&rec).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json_text).unwrap();
    assert!(value.get("platform_blocked").is_none());
    assert!(value.get("commands").is_none());
    assert!(value.get("id").is_none());

    rec.id = Some("r1".into());
    rec.platform_blocked = true;
    rec.commands = Some(CommandCount { total: 3, failed: 1 });
    rec.template = Some(TemplateRef { id: "tpl".into(), name: "模板".into(), revision: 2 });
    let rt: RunRecord = serde_json::from_str(&serde_json::to_string(&rec).unwrap()).unwrap();
    assert_eq!(rt, rec);

    let skip: SkippedRun = serde_json::from_value(json!({"at": 50, "reason": "上一次还没结束"})).unwrap();
    assert_eq!(skip.kind, None, "旧跳过记录没有 kind 字段时反序列化为 None");
    assert_eq!(skip.at, 50);

    let member = WorkflowMember::new("w1", "前端组");
    assert_eq!(member.id, "w1");
    assert_eq!(member.name, "前端组");
    assert!(
        member.confirmed.is_empty()
            && member.fields.is_empty()
            && member.template.is_none()
            && member.confirm.is_none()
    );
}

#[test]
fn run_outcome_terminal_and_error_paths() {
    // TurnFinished 直接返回状态与原始 message（不做 200 字截断）
    let long_msg = "结".repeat(300);
    let events = vec![
        assistant("旧回复", FinishReason::Stop),
        event(EventKind::TurnFinished { status: RunStatus::Interrupted, message: long_msg.clone(), failure: None }),
    ];
    assert_eq!(run_outcome(&events), (RunStatus::Interrupted, long_msg));

    // Error 级别 Notice：digest 折叠空白并截断到 200 字 + 省略号
    let notice_text = format!("  出错了\n\t{}", "x".repeat(300));
    let events = vec![event(EventKind::Notice { level: NoticeLevel::Error, text: notice_text })];
    let (status, msg) = run_outcome(&events);
    assert_eq!(status, RunStatus::Failed);
    assert!(msg.starts_with("出错了 xxxx"));
    assert_eq!(msg.chars().count(), 201);
    assert!(msg.ends_with('…'));

    // 非 Error Notice 忽略，继续往前找
    let events = vec![
        assistant("已完成工作", FinishReason::Stop),
        event(EventKind::Notice { level: NoticeLevel::Warn, text: "只是提醒".into() }),
    ];
    assert_eq!(run_outcome(&events).0, RunStatus::Done);

    assert_eq!(run_outcome(&[assistant("中断前", FinishReason::Interrupted)]).0, RunStatus::Interrupted);
    let (s, m) = run_outcome(&[assistant("   ", FinishReason::Error)]);
    assert_eq!(s, RunStatus::Failed);
    assert!(!m.is_empty());
    assert_eq!(run_outcome(&[assistant("具体报错原因", FinishReason::Error)]).1, "具体报错原因");
    for f in [FinishReason::Length, FinishReason::ContentFilter, FinishReason::LoopAborted] {
        assert_eq!(run_outcome(&[assistant("半截话", f)]).0, RunStatus::Failed);
    }
    assert_ne!(
        run_outcome(&[assistant("", FinishReason::Length)]).1,
        run_outcome(&[assistant("", FinishReason::LoopAborted)]).1
    );
}

#[test]
fn run_outcome_scans_backwards_and_stops_at_real_user_message() {
    // 空白 Stop 回复不算产出，继续向前找到更早的有效回复
    let events = vec![assistant("真正的结果", FinishReason::Stop), assistant("   ", FinishReason::Stop)];
    assert_eq!(run_outcome(&events), (RunStatus::Done, "真正的结果".to_string()));

    // 遇到非注入的用户消息后停止回溯，不采用上一个回合的回复
    let events =
        vec![assistant("上一轮的结果", FinishReason::Stop), user_msg(false), assistant("", FinishReason::ToolCalls)];
    assert_eq!(run_outcome(&events).0, RunStatus::Failed);

    // 注入的系统用户消息（injected: true）不打断回溯
    let events =
        vec![assistant("上一轮的结果", FinishReason::Stop), user_msg(true), assistant("   ", FinishReason::Stop)];
    assert_eq!(run_outcome(&events), (RunStatus::Done, "上一轮的结果".to_string()));

    assert_eq!(run_outcome(&[]).0, RunStatus::Failed);
    assert_eq!(run_outcome(&[user_msg(false)]).0, RunStatus::Failed);
}

#[test]
fn cron_question_mark_wildcard_matches_like_star() {
    let tz = FixedOffset::east_opt(0).unwrap();
    let after = tz.with_ymd_and_hms(2026, 1, 6, 0, 0, 0).unwrap().timestamp_millis(); // 2026-01-06 周二 00:00 UTC
    // 预期与 * 等价：0 9 ? * 1 只跑周一（2026-01-12 09:00 UTC = 1768208400000）
    let q_day = Schedule::Cron { expr: "0 9 ? * 1".into() };
    assert_eq!(q_day.next_in(&tz, after), Some(1_768_208_400_000));

    // 预期 0 9 1 * ? 只跑每月 1 号（2026-02-01 09:00 UTC = 1769936400000）
    let q_wd = Schedule::Cron { expr: "0 9 1 * ?".into() };
    assert_eq!(q_wd.next_in(&tz, after), Some(1_769_936_400_000));
}
