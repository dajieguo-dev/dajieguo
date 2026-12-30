use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Timelike, Utc};
use djg_core::sleep::{
    MAX_SLEEP_SECS, SleepOutcome, SleepSpec, format_countdown, format_target_time, parse_sleep, sleep_suggestions,
};

fn fixed_now() -> DateTime<Local> {
    let naive = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap().and_hms_opt(10, 0, 0).unwrap();
    Local.from_local_datetime(&naive).single().unwrap()
}

fn local_at(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Local> {
    Local
        .from_local_datetime(&NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, min, s).unwrap())
        .single()
        .unwrap()
}

#[test]
fn sleep_spec_resolve_labels_and_serde_roundtrip() {
    let now = Utc.with_ymd_and_hms(2026, 6, 15, 4, 0, 0).unwrap();
    let dur = SleepSpec::Duration { secs: 90 };
    assert_eq!(dur.resolve(now), (now + chrono::Duration::seconds(90), 90));
    let dur_json = serde_json::to_string(&dur).unwrap();
    assert_eq!(serde_json::from_str::<SleepSpec>(&dur_json).unwrap(), dur);
    assert!(dur_json.contains("\"kind\":\"duration\""));

    let future_wake = now + chrono::Duration::seconds(45);
    let until = SleepSpec::Until { wake_at: future_wake };
    assert_eq!(until.resolve(now), (future_wake, 45));
    let past_wake = now - chrono::Duration::seconds(30);
    let past_until = SleepSpec::Until { wake_at: past_wake };
    assert_eq!(past_until.resolve(now), (past_wake, 0), "已过期的 Until 剩余秒数压到 0 但保留 wake_at");

    let now_local = now.with_timezone(&Local);
    assert!(!dur.short_label(now_local).is_empty());
    assert_eq!(until.short_label(now_local), format_target_time(future_wake, now_local));

    for (outcome, s) in [
        (SleepOutcome::Completed, "completed"),
        (SleepOutcome::Skipped, "skipped"),
        (SleepOutcome::Cancelled, "cancelled"),
    ] {
        assert_eq!(serde_json::to_string(&outcome).unwrap(), format!("\"{s}\""));
        assert_eq!(serde_json::from_str::<SleepOutcome>(&format!("\"{s}\"")).unwrap(), outcome);
    }
}

#[test]
fn countdown_and_target_time_formatting_boundaries() {
    assert_eq!(format_countdown(59), "00:59");
    assert_eq!(format_countdown(60), "01:00");
    assert_eq!(format_countdown(3_599), "59:59");
    assert_eq!(format_countdown(3_600), "01:00:00");
    assert_eq!(format_countdown(86_399), "23:59:59");
    assert!(format_countdown(86_400).starts_with("1 ") && format_countdown(86_400).ends_with("00:00:00"));

    let now_local = local_at(2026, 6, 15, 12, 0, 0);
    let cases = [
        (local_at(2026, 6, 15, 15, 30, 0), "今天 15:30"),
        (local_at(2026, 6, 15, 15, 30, 5), "今天 15:30:05"),
        (local_at(2026, 6, 16, 9, 0, 0), "明天 09:00"),
        (local_at(2026, 6, 17, 9, 0, 0), "后天 09:00"),
        (local_at(2026, 6, 20, 8, 5, 0), "06-20 08:05"),
        (local_at(2026, 6, 14, 8, 5, 0), "06-14 08:05"),
        (local_at(2027, 1, 5, 9, 0, 0), "2027-01-05 09:00"),
    ];
    for (wake_local, expected) in cases {
        assert_eq!(format_target_time(wake_local.with_timezone(&Utc), now_local), expected, "wake={wake_local}");
    }
}

#[test]
fn relative_duration_more_units_rounding_and_limits() {
    let now = fixed_now();
    let ok_cases = [
        ("半分钟", 30),
        ("半分", 30),
        ("一刻钟", 900),
        ("一个小时", 3_600),
        ("一个半小时", 5_400),
        ("一小时半", 5_400),
        ("半天", 43_200),
        ("一日", 86_400),
        ("3个半分钟", 210),
        ("2个半时", 9_000),
        ("10秒 后", 10),
        ("  +5m  ", 300),
        (".5h", 1_800),
        ("0.5s", 1),
        ("365d", MAX_SLEEP_SECS),
        ("365天", MAX_SLEEP_SECS),
    ];
    for (input, secs) in ok_cases {
        let p = parse_sleep(input, now).unwrap_or_else(|e| panic!("{input} 应解析成功: {e}"));
        assert_eq!(p.spec, SleepSpec::Duration { secs }, "{input}");
        assert_eq!(p.duration_secs, secs, "{input}");
        assert_eq!(p.wake_at, now.with_timezone(&Utc) + chrono::Duration::seconds(secs as i64), "{input}");
    }
    assert_eq!(parse_sleep("  +5m  ", now).unwrap().raw, "+5m", "raw 保存去掉首尾空白后的原文");

    for bad in ["0.4s", "0.49s", "365d1s", "366d", "1.2.3s", "1e3s", "10mabc", "999999999999999999999999d"] {
        assert!(parse_sleep(bad, now).is_err(), "{bad} 应报错");
    }
    assert_eq!(MAX_SLEEP_SECS, 365 * 24 * 3600);
}

#[test]
fn absolute_time_fullwidth_colon_seconds_am_pm_period_and_lenient_hours() {
    let now = fixed_now(); // 2026-12-25 10:00:00 本地

    let p = parse_sleep("14：30", now).unwrap();
    assert_eq!(p.duration_secs, 4 * 3600 + 30 * 60);
    assert!(matches!(p.spec, SleepSpec::Until { .. }));

    let p = parse_sleep("14:30:45", now).unwrap();
    assert_eq!(p.duration_secs, (14 - 10) * 3600 + 30 * 60 + 45);

    assert_eq!(parse_sleep("9点整", now).unwrap().duration_secs, 23 * 3600);
    assert_eq!(parse_sleep("9点30分15秒", now).unwrap().duration_secs, 24 * 3600 - (29 * 60 + 45));
    assert_eq!(parse_sleep("下午12点", now).unwrap().duration_secs, 2 * 3600);
    assert_eq!(parse_sleep("上午12点", now).unwrap().duration_secs, 14 * 3600); // 00:00 顺延明天，差 14h
    assert_eq!(parse_sleep("12am", now).unwrap().duration_secs, 14 * 3600);
    assert_eq!(parse_sleep("9am", now).unwrap().duration_secs, 23 * 3600);
    assert_eq!(parse_sleep("3pm", now).unwrap().duration_secs, 5 * 3600);
    assert_eq!(parse_sleep("11am", now).unwrap().duration_secs, 3600, "11am 不被相对时长吞掉，按上午 11 点解析");
    assert_eq!(parse_sleep("13pm", now).unwrap().duration_secs, 3 * 3600, "13pm 按源码宽容分支解析为 13:00");

    assert_eq!(parse_sleep("今晚8点", now).unwrap().duration_secs, 10 * 3600);
    assert_eq!(parse_sleep("明早6点", now).unwrap().duration_secs, 20 * 3600);
    assert_eq!(parse_sleep("明晚8点", now).unwrap().duration_secs, 34 * 3600);
    assert_eq!(parse_sleep("晚上20点", now).unwrap().duration_secs, 10 * 3600);
    assert_eq!(parse_sleep("下午13点", now).unwrap().duration_secs, 3 * 3600);

    for bad in ["上午13点", "下午0点", "下午25点", "0pm", "25点", "9点61分", "9点60分15秒", "24:00", "12:60:00"]
    {
        assert!(parse_sleep(bad, now).is_err(), "{bad} 应报时刻错误");
    }
}

#[test]
fn absolute_explicit_dates_formats_rollover_and_errors() {
    let now = fixed_now(); // 2026-12-25 10:00:00 本地

    assert_eq!(parse_sleep("2026/12/26 09:00", now).unwrap().duration_secs, 23 * 3600);
    assert_eq!(parse_sleep("2026-12-26T09:00", now).unwrap().duration_secs, 23 * 3600);
    assert_eq!(parse_sleep("12-26 09:00", now).unwrap().duration_secs, 23 * 3600);
    assert_eq!(parse_sleep("12月26日9点", now).unwrap().duration_secs, 23 * 3600);
    assert_eq!(parse_sleep("12月26号 9:00", now).unwrap().duration_secs, 23 * 3600);
    assert_eq!(parse_sleep("tomorrow 9:30:15", now).unwrap().duration_secs, 23 * 3600 + 30 * 60 + 15);

    // 只写月-日且日期已过：落到明年（2027-06-01）
    let p = parse_sleep("6月1日 09:00", now).unwrap();
    let wake_local = p.wake_at.with_timezone(&Local);
    assert_eq!((wake_local.year(), wake_local.month(), wake_local.day(), wake_local.hour()), (2027, 6, 1, 9));
    assert!(p.duration_secs <= MAX_SLEEP_SECS);

    // 月-日恰好是今天但时刻已过：按今年今天算导致 diff<=0 报错（不顺延明年或明天）
    assert!(parse_sleep("12-25 09:00", now).is_err());
    assert!(parse_sleep("12月25日 09:00", now).is_err());

    for bad in ["2027-02-29 09:00", "2026-13-01 09:00", "2026-12-26", "2026-12-26 24:00", "2026-12-26abc"] {
        assert!(parse_sleep(bad, now).is_err(), "{bad} 应报错");
    }

    // 超过 365 天的绝对日期也拒绝（2026-12-25 10:00 到 2027-12-26 10:00 为 366 天）
    assert!(parse_sleep("2027-12-26 10:00", now).is_err());
}

#[test]
fn pure_digits_error_mentions_units() {
    let now = fixed_now();
    let err = parse_sleep("120", now).unwrap_err();
    assert!(err.contains("120s") && err.contains("120m") && err.contains("120h"), "纯数字提示给出带单位例子: {err}");
}

#[test]
fn suggestions_all_branches_and_invariants() {
    let now = fixed_now();

    assert!(sleep_suggestions("0", now).is_empty());
    assert!(sleep_suggestions("999999999999999999999999", now).is_empty());

    let s24 = sleep_suggestions("24", now);
    let d24: Vec<&str> = s24.iter().map(|s| s.display.as_str()).collect();
    assert_eq!(d24, vec!["24s", "24m", "24h", "24d"], "24 不补整点但补天数");

    let s31 = sleep_suggestions("31", now);
    assert_eq!(s31.len(), 3, "超过 30 天不补 d、超过 23 不补整点");

    let dec = sleep_suggestions("1.5", now);
    let d_dec: Vec<&str> = dec.iter().map(|s| s.display.as_str()).collect();
    assert_eq!(d_dec, vec!["1.5h", "1.5m"]);
    assert!(sleep_suggestions("1.", now).is_empty());

    let colon = sleep_suggestions("9:", now);
    let d_colon: Vec<&str> = colon.iter().map(|s| s.display.as_str()).collect();
    assert_eq!(d_colon, vec!["9:00", "9:15", "9:30", "9:45"]);
    let zh_colon = sleep_suggestions("明天 09：", now);
    assert_eq!(zh_colon.len(), 4);

    let tom = sleep_suggestions("tom", now);
    assert_eq!(tom.len(), 6);
    assert!(tom.iter().all(|s| s.command.starts_with("/sleep tomorrow ")));

    let today = sleep_suggestions("今天", now);
    assert_eq!(today.len(), 3, "10:00 之前的预设今天已过时不出现在今天候选里");

    let comp_d = sleep_suggestions("2d12", now);
    let d_cd: Vec<&str> = comp_d.iter().map(|s| s.display.as_str()).collect();
    assert_eq!(d_cd, vec!["2d12h", "2d12m"]);

    let comp_zh = sleep_suggestions("1小时30", now);
    let d_cz: Vec<&str> = comp_zh.iter().map(|s| s.display.as_str()).collect();
    assert_eq!(d_cz, vec!["1小时30分钟", "1小时30秒"]);

    let h_extra = sleep_suggestions("2h", now);
    let d_h: Vec<&str> = h_extra.iter().map(|s| s.display.as_str()).collect();
    assert_eq!(d_h, vec!["2h15m", "2h30m", "2h45m"]);

    let m_extra = sleep_suggestions("5m", now);
    let d_m: Vec<&str> = m_extra.iter().map(|s| s.display.as_str()).collect();
    assert_eq!(d_m, vec!["5m30s"]);

    // 汇总不变量：每个候选的 command 都是 "/sleep <display>"，detail 非空，display 能重新解析成功
    for input in ["", "15", "2.5", "9：", "tmr", "2h", "1h45", "1天12"] {
        for s in sleep_suggestions(input, now) {
            assert_eq!(s.command, format!("/sleep {}", s.display), "input={input}");
            assert!(!s.detail.is_empty());
            assert!(parse_sleep(&s.display, now).is_ok(), "候选必须可解析: {} (input={input})", s.display);
        }
    }
}
