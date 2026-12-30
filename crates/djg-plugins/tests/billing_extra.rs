use std::collections::BTreeMap;

use chrono::{NaiveDate, TimeZone, Utc};
use djg_core::Usage;
use djg_plugins::billing::{BillingSettings, LEGACY_DAILY};
use djg_plugins::billing::{
    Budget, BudgetMode, BudgetPeriod, BudgetScope, DailyLimit, Efficiency, ModelRate, ModelTelemetry, Telemetry,
    Totals, TrendPoint, UNITS, Unpriced, anomaly_label, decimals, format_exact, format_units, micros_text,
    parse_micros, request_state_label, valid_currency, window_of,
};

fn rate(input: u64, cache_read: u64, cache_write: u64, output: u64) -> ModelRate {
    ModelRate {
        provider_id: "p".into(),
        model_id: "m".into(),
        currency: "CNY".into(),
        input,
        cache_read,
        cache_write,
        output,
        confirmed_on: None,
        images_as_input: false,
    }
}

#[test]
fn money_错误码缓存负节省输入预留溢出与零输入输出计费() {
    assert_eq!(Unpriced::CacheExceedsInput.code(), "cache_exceeds_input");
    assert_eq!(Unpriced::Images.code(), "uncovered_images");
    assert_eq!(Unpriced::Overflow.code(), "overflow");

    let r = rate(2_000_000, 1_000_000, 5_000_000, 8_000_000);
    let usage = Usage {
        input_tokens: 200,
        cache_read_tokens: 100,
        cache_write_tokens: 100,
        cache_read_reported: Some(true),
        output_tokens: 0,
        reasoning_tokens: 0,
    };
    assert_eq!(r.cache_saving(&usage), -200_000_000, "缓存写入比原价贵时应算出负的净节省");

    let out_only = Usage { input_tokens: 0, cache_read_reported: None, output_tokens: 100, ..Usage::default() };
    assert_eq!(r.amount(&out_only, false), Ok((800_000_000, false)), "无输入只有输出时缓存价与原价比较不触发估算");

    let huge = rate(u64::MAX, u64::MAX, u64::MAX, u64::MAX);
    assert_eq!(huge.reserve(u64::MAX, Some(u32::MAX)), None);
    assert_eq!(huge.reserve_input(u64::MAX), None);
    assert_eq!(rate(1, 1, 1, 1).reserve_input(u64::MAX), Some(i128::from(u64::MAX)));
}

#[test]
fn money_格式化精度负数舍入为零与_micros_解析边界往返() {
    for (cur, ok) in
        [("USD", true), ("CNY", true), ("usd", false), ("US", false), ("USDT", false), ("€", false), ("", false)]
    {
        assert_eq!(valid_currency(cur), ok, "{cur}");
    }
    assert_eq!(decimals("JPY"), 0);
    assert_eq!(decimals("KRW"), 0);
    assert_eq!(decimals("KWD"), 3);
    assert_eq!(decimals("OMR"), 3);
    assert_eq!(decimals("USD"), 2);
    assert_eq!(decimals("XYZ"), 2);

    assert_eq!(format_units(UNITS / 2000, "KWD"), "0.001");
    assert_eq!(format_units(-UNITS / 2000, "KWD"), "-0.001");
    assert_eq!(format_units(-1, "USD"), "0.00", "极小额负数舍入为零后不应出现 -0.00");
    assert_eq!(format_units(-5 * UNITS, "JPY"), "-5");
    assert_eq!(format_units(-UNITS / 200, "USD"), "-0.01");

    assert_eq!(format_exact(0), "0.00");
    assert_eq!(format_exact(-1), "-0.000000000001");
    assert_eq!(format_exact(5 * UNITS), "5.00");
    assert_eq!(format_exact(-190_000_000_000), "-0.19");

    assert_eq!(parse_micros(" 12.5 "), Some(12_500_000));
    assert_eq!(parse_micros("1."), Some(1_000_000));
    for bad in [".5", "", ".", "+1", "1e2", "1.2.3", "-0", "0.0000000"] {
        assert_eq!(parse_micros(bad), None, "{bad} 不应解析成功");
    }
    assert_eq!(parse_micros(&u64::MAX.to_string()), None, "整币部分乘一百万溢出时返回 None");
    assert_eq!(micros_text(0), "0.0");
    assert_eq!(micros_text(1), "0.000001");
    assert_eq!(parse_micros(&micros_text(u64::MAX)), Some(u64::MAX));
}

#[test]
fn settings_rate_for_跳过非法币种与_all_budgets_去重且不修改自身() {
    let r_old = rate(100, 100, 100, 100);
    let mut r_bad_currency = rate(200, 200, 200, 200);
    r_bad_currency.currency = "cny".into();
    let r_new = rate(300, 300, 300, 300);
    let mut only_bad = rate(500, 500, 500, 500);
    only_bad.model_id = "only-bad".into();
    only_bad.currency = "USD1".into();

    let s = BillingSettings {
        prices: vec![r_old.clone(), r_bad_currency.clone(), r_new.clone()],
        ..BillingSettings::default()
    };
    assert_eq!(s.rate_for("p", "m").map(|r| r.input), Some(300), "末尾有效价优先");
    assert!(s.rate_for("other", "m").is_none());

    let fallback = BillingSettings { prices: vec![r_old, r_bad_currency], ..BillingSettings::default() };
    assert_eq!(fallback.rate_for("p", "m").map(|r| r.input), Some(100), "最新条目币种非法时回退到前一个有效条目");

    let no_valid = BillingSettings { prices: vec![only_bad], ..BillingSettings::default() };
    assert!(no_valid.rate_for("p", "only-bad").is_none());

    let mut s2 = BillingSettings {
        daily_limit: Some(DailyLimit { currency: "USD".into(), amount_micros: 5_000_000 }),
        budgets: vec![Budget {
            id: LEGACY_DAILY.into(),
            name: "explicit".into(),
            scope: BudgetScope::Project,
            target: Some("/tmp/proj".into()),
            period: BudgetPeriod::Month,
            currency: "CNY".into(),
            amount_micros: 9_000_000,
            mode: BudgetMode::Warn,
            utc: true,
        }],
        ..BillingSettings::default()
    };
    let merged = s2.all_budgets();
    assert_eq!(merged.len(), 1, "已有同 id 预算时不重复追加旧版日预算");
    assert_eq!((merged[0].currency.as_str(), merged[0].amount_micros), ("CNY", 9_000_000));

    s2.budgets[0].id = "other-id".into();
    let merged2 = s2.all_budgets();
    assert_eq!(merged2.len(), 2);
    assert_eq!(merged2[1].id, LEGACY_DAILY);
    assert_eq!(merged2[1].mode, BudgetMode::Stop);
    assert_eq!((merged2[1].currency.as_str(), merged2[1].amount_micros), ("USD", 5_000_000));
    assert_eq!(s2.budgets[0].id, "other-id", "all_budgets 不应改动 settings.budgets");
    assert_eq!(s2.budgets.len(), 1);
}

#[test]
fn window_of_闰年二月跨月负时间戳与左闭右开边界() {
    let feb10 = Utc.with_ymd_and_hms(2024, 2, 10, 12, 0, 0).unwrap().timestamp_millis();
    let (start, end, key) = window_of(BudgetPeriod::Month, feb10, true);
    assert_eq!(key, "2024-02");
    assert_eq!(end - start, 29 * 24 * 3600 * 1000, "2024 闰年二月有 29 天");
    assert_eq!(start, djg_plugins::billing::midnight_ms(NaiveDate::from_ymd_opt(2024, 2, 1).unwrap(), true));

    let (s_day, e_day, k_day) = window_of(BudgetPeriod::Day, -1, true);
    assert_eq!((s_day, e_day, k_day.as_str()), (-86_400_000, 0, "1969-12-31"));
    let (s_mon, e_mon, k_mon) = window_of(BudgetPeriod::Month, -1, true);
    assert_eq!((s_mon, e_mon, k_mon.as_str()), (-31 * 24 * 3600 * 1000, 0, "1969-12"));

    let (_, next_start, _) = window_of(BudgetPeriod::Day, 0, true);
    let before = window_of(BudgetPeriod::Day, next_start - 1, true);
    let at = window_of(BudgetPeriod::Day, next_start, true);
    assert_eq!(before.1, next_start);
    assert_eq!(at.0, next_start);
    assert_ne!(before.2, at.2, "边界前一毫秒属于前一天，边界整点属于后一天");
}

#[test]
fn totals_合并汇总与状态标签及_efficiency_排名门槛() {
    let mut a = Totals {
        amounts: BTreeMap::from([("CNY".to_string(), UNITS * 10)]),
        held: BTreeMap::from([("USD".to_string(), UNITS)]),
        requests: 2,
        settled: 1,
        unpriced: 1,
        input_tokens: 100,
        ..Totals::default()
    };
    let b = Totals {
        amounts: BTreeMap::from([("CNY".to_string(), UNITS * 2), ("USD".to_string(), UNITS / 2)]),
        saved: BTreeMap::from([("CNY".to_string(), 123)]),
        requests: 3,
        uncertain: 2,
        in_flight: 1,
        estimated: 1,
        input_tokens: 50,
        ..Totals::default()
    };
    a.merge(&b);
    assert_eq!(a.requests, 5);
    assert_eq!(a.settled, 1);
    assert_eq!(a.uncertain, 2);
    assert_eq!(a.input_tokens, 150);
    assert_eq!(a.amounts.get("CNY"), Some(&(UNITS * 12)));
    assert_eq!(a.amounts.get("USD"), Some(&(UNITS / 2)));
    assert_eq!(a.held.get("USD"), Some(&UNITS));
    assert_eq!(a.saved.get("CNY"), Some(&123));

    let summary = a.summary();
    assert!(summary.contains("CNY 12.00") && summary.contains("USD 0.50"), "{summary}");
    assert!(!Totals::default().summary().is_empty());

    assert_eq!(request_state_label("unknown-x"), request_state_label("unknown-y"));
    assert_ne!(request_state_label("reserved"), request_state_label("settled"));
    assert_eq!(anomaly_label("auth"), anomaly_label("rate_limit"));
    assert_eq!(anomaly_label("mystery"), anomaly_label("other-code"));
    assert_ne!(anomaly_label("overflow"), anomaly_label("mystery"));

    let mk_eff = |model: bool, runs: u32, successes: u32, priced_runs: u32| Efficiency {
        task_id: "t".into(),
        project_id: None,
        model: if model { Some(("p".into(), "m".into())) } else { None },
        runs,
        successes,
        median_ms: None,
        cost: BTreeMap::from([("CNY".to_string(), 10)]),
        priced_runs,
    };
    assert_eq!(mk_eff(true, 0, 0, 0).success_rate(), 0.0);
    assert_eq!(mk_eff(true, 4, 1, 4).success_rate(), 0.25);
    assert!(mk_eff(true, 5, 1, 4).rankable(), "恰好 80% 覆盖率应可排名");
    assert!(!mk_eff(true, 5, 1, 3).rankable(), "低于 80% 覆盖率不可排名");
    assert!(!mk_eff(false, 5, 1, 5).rankable(), "混用模型不参与单模型排名");
    assert!(!mk_eff(true, 2, 2, 2).rankable(), "样本数不足 MIN_SAMPLES");
    assert!(!mk_eff(true, 5, 0, 5).rankable(), "零成功不可排名");

    assert_eq!(mk_eff(true, 5, 3, 5).cost_per_success("CNY"), Some(3));
    assert_eq!(mk_eff(true, 5, 3, 5).cost_per_success("USD"), None);
    assert_eq!(mk_eff(true, 5, 0, 5).cost_per_success("CNY"), None);
}

#[test]
fn telemetry_趋势与模型统计的均值_tps_缓存命中率封顶和饱和加法() {
    let empty = Telemetry::default();
    assert_eq!(empty.total_tokens(), 0);
    assert_eq!(empty.avg_duration_ms(), None);
    assert_eq!(empty.avg_ttft_ms(), None);
    assert_eq!(empty.avg_tps(), None);
    assert_eq!(empty.cache_hit_ratio(), None);

    let t = Telemetry {
        input_tokens: 100,
        output_tokens: 10,
        cache_read_tokens: 150,
        total_duration_ms: 1000,
        duration_samples: 3,
        ttft_sum_ms: 300,
        ttft_samples: 2,
        gen_ms_sum: 2000,
        gen_output_tokens: 1000,
        ..Telemetry::default()
    };
    assert_eq!(t.avg_duration_ms(), Some(333));
    assert_eq!(t.avg_ttft_ms(), Some(150));
    assert_eq!(t.avg_tps(), Some(500.0));
    assert_eq!(t.cache_hit_ratio(), Some(1.0), "缓存命中高于总输入时展示比例封顶为 1");

    let half = Telemetry { cache_read_tokens: 50, ..t.clone() };
    assert_eq!(half.cache_hit_ratio(), Some(0.5));
    let sat = Telemetry { input_tokens: u64::MAX, output_tokens: 10, ..Telemetry::default() };
    assert_eq!(sat.total_tokens(), u64::MAX);
    assert_eq!(
        Telemetry { total_duration_ms: 500, duration_samples: 0, ..Telemetry::default() }.avg_duration_ms(),
        None
    );

    let tp = TrendPoint {
        input_tokens: u64::MAX,
        output_tokens: 1,
        total_duration_ms: 90,
        duration_samples: 4,
        ..TrendPoint::default()
    };
    assert_eq!(tp.total_tokens(), u64::MAX);
    assert_eq!(tp.avg_duration_ms(), Some(22));
    assert_eq!(tp.avg_ttft_ms(), None);

    let mt = ModelTelemetry {
        input_tokens: u64::MAX,
        output_tokens: 5,
        ttft_sum_ms: 100,
        ttft_samples: 3,
        gen_ms_sum: 0,
        gen_output_tokens: 100,
        ..ModelTelemetry::default()
    };
    assert_eq!(mt.total_tokens(), u64::MAX);
    assert_eq!(mt.avg_ttft_ms(), Some(33));
    assert_eq!(mt.avg_tps(), None);
}

#[test]
fn money_formatters_i128_extremes_never_wrap_sign_or_fraction() {
    assert_eq!(format_units(i128::MIN, "USD"), "-170141183460469231731687303.72");
    assert_eq!(format_units(i128::MIN, "JPY"), "-170141183460469231731687304");
    assert_eq!(format_exact(i128::MIN), "-170141183460469231731687303.715884105728");
    for units in [i128::MIN, i128::MAX] {
        for cur in ["USD", "JPY", "KWD"] {
            let s = format_units(units, cur);
            assert!(!s.contains("--") && !s.contains(".-"), "{cur}: {s}");
        }
        let e = format_exact(units);
        assert!(!e.contains("--") && !e.contains(".-"), "{e}");
    }
}
