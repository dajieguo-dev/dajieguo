//! 界面与日志里通用的数量、耗时单位格式化。

/// Token 数：1234 → 1.2K，1_000_000 → 1M，1_500_000 → 1.5M，2_000_000_000 → 2B。
pub fn tokens(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    if n < 1_000_000 {
        let v = decimal(n as f64 / 1e3, 1);
        if v != "1000" {
            return format!("{v}K");
        }
    }
    if n < 1_000_000_000 {
        let v = decimal(n as f64 / 1e6, 2);
        if v != "1000" {
            return format!("{v}M");
        }
    }
    format!("{}B", decimal(n as f64 / 1e9, 2))
}

/// 毫秒耗时：320ms / 4.2s / 2m05s / 1h / 1h05m。
pub fn duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        return format!("{ms}ms");
    }
    if ms < 60_000 {
        let tenths = (ms + 50) / 100;
        if tenths < 600 {
            let whole = tenths / 10;
            return if tenths.is_multiple_of(10) { format!("{whole}s") } else { format!("{whole}.{}s", tenths % 10) };
        }
    }
    let secs = ms.saturating_add(500) / 1_000;
    let mins = secs / 60;
    if mins < 60 {
        let s = secs % 60;
        return if s == 0 { format!("{mins}m") } else { format!("{mins}m{s:02}s") };
    }
    let hours = mins / 60;
    let rem_m = mins % 60;
    if rem_m == 0 { format!("{hours}h") } else { format!("{hours}h{rem_m:02}m") }
}

/// 秒数耗时：按毫秒换算后走统一档位。
pub fn duration_secs(secs: u64) -> String {
    duration_ms(secs.saturating_mul(1_000))
}

fn decimal(v: f64, digits: usize) -> String {
    let s = format!("{v:.digits$}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() { "0".to_owned() } else { trimmed.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_units() {
        assert_eq!(tokens(0), "0");
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1_000), "1K");
        assert_eq!(tokens(1_234), "1.2K");
        assert_eq!(tokens(64_000), "64K");
        assert_eq!(tokens(999_949), "999.9K");
        assert_eq!(tokens(999_999), "1M");
        assert_eq!(tokens(1_000_000), "1M");
        assert_eq!(tokens(1_250_000), "1.25M");
        assert_eq!(tokens(1_500_000), "1.5M");
        assert_eq!(tokens(999_999_999), "1B");
        assert_eq!(tokens(2_000_000_000), "2B");
        assert_eq!(tokens(2_500_000_000), "2.5B");
    }

    #[test]
    fn duration_units() {
        assert_eq!(duration_ms(0), "0ms");
        assert_eq!(duration_ms(320), "320ms");
        assert_eq!(duration_ms(999), "999ms");
        assert_eq!(duration_ms(1_000), "1s");
        assert_eq!(duration_ms(1_250), "1.3s");
        assert_eq!(duration_ms(59_949), "59.9s");
        assert_eq!(duration_ms(59_950), "1m");
        assert_eq!(duration_ms(60_000), "1m");
        assert_eq!(duration_ms(125_000), "2m05s");
        assert_eq!(duration_ms(3_599_999), "1h");
        assert_eq!(duration_ms(3_600_000), "1h");
        assert_eq!(duration_ms(3_660_000), "1h01m");
        assert_eq!(duration_ms(5_400_000), "1h30m");
        assert_eq!(duration_secs(3_600), "1h");
    }
}

#[cfg(test)]
mod units_edge_tests {
    use super::*;

    #[test]
    fn token进位舍入边界与超大值() {
        let cases = [
            (999, "999"),
            (1_000, "1K"),
            (1_049, "1K"),
            (1_050, "1.1K"),
            (999_449, "999.4K"),
            (999_950, "1M"),
            (1_000_499, "1M"),
            (1_234_567, "1.23M"),
            (999_500_000, "999.5M"),
            (999_999_999, "1B"),
            (1_000_000_000, "1B"),
            (1_010_000_000, "1.01B"),
        ];
        for (n, expected) in cases {
            assert_eq!(tokens(n), expected, "tokens({n})");
        }
        let huge = tokens(u64::MAX);
        assert!(huge.ends_with('B') && huge.len() > 3, "{huge}");
        assert!(huge[..huge.len() - 1].chars().all(|c| c.is_ascii_digit() || c == '.'));
    }

    #[test]
    fn 毫秒舍入与档位切换精确边界() {
        let cases = [
            (999, "999ms"),
            (1_000, "1s"),
            (1_049, "1s"),
            (1_050, "1.1s"),
            (1_949, "1.9s"),
            (1_950, "2s"),
            (59_949, "59.9s"),
            (59_950, "1m"),
            (60_499, "1m"),
            (60_500, "1m01s"),
            (3_599_499, "59m59s"),
            (3_599_500, "1h"),
            (3_600_500, "1h"),
            (3_659_499, "1h"),
            (3_659_500, "1h01m"),
            (u64::MAX, "5124095576030h25m"),
        ];
        for (ms, expected) in cases {
            assert_eq!(duration_ms(ms), expected, "duration_ms({ms})");
        }
        assert_eq!(duration_secs(0), "0ms");
        assert_eq!(duration_secs(59), "59s");
        assert_eq!(duration_secs(60), "1m");
        assert_eq!(duration_secs(u64::MAX), duration_ms(u64::MAX));
    }

    #[test]
    fn decimal去除多余尾零与点() {
        assert_eq!(decimal(0.0, 2), "0");
        assert_eq!(decimal(1.2300, 4), "1.23");
        assert_eq!(decimal(10.0, 3), "10");
        assert_eq!(decimal(1.5, 0), "2");
    }
}
