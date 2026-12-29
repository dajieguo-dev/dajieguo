//! `/sleep` 延迟等待指令的时间解析、格式化与自动补全。
//!
//! 支持两大类写法：
//! - 相对时长：`30s`、`15m`、`1h30m`、`1.5h`、`2天3小时`、`10分钟`、`半小时`、`30秒后` 等；
//! - 指定时刻：`09:00`、`9点半`、`下午3点`、`明天 09:00`、`tomorrow 9am`、`后天 08:30`、`2026-12-26 09:00` 等。

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};

/// 最长支持等待 365 天，避免误输入导致溢出或无意义的超长等待。
pub const MAX_SLEEP_SECS: u64 = 365 * 24 * 3600;

/// `/sleep` 的等待规格（落盘与队列使用）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SleepSpec {
    /// 相对时长：开始执行这条 `/sleep` 时起算。
    Duration { secs: u64 },
    /// 指定时刻（UTC）：到点继续执行；若排队轮到它时已过点，则立即通过。
    Until { wake_at: DateTime<Utc> },
}

impl SleepSpec {
    /// 以 `now` 为起点，算出唤醒时刻与本次总等待秒数。
    pub fn resolve(&self, now: DateTime<Utc>) -> (DateTime<Utc>, u64) {
        match *self {
            SleepSpec::Duration { secs } => (now + Duration::seconds(secs as i64), secs),
            SleepSpec::Until { wake_at } => {
                let rem = (wake_at - now).num_seconds().max(0) as u64;
                (wake_at, rem)
            }
        }
    }

    /// 简短摘要，用于排队列表与日志。
    pub fn short_label(&self, now_local: DateTime<Local>) -> String {
        match *self {
            SleepSpec::Duration { secs } => ::djg_l10n::units::duration_secs(secs),
            SleepSpec::Until { wake_at } => format_target_time(wake_at, now_local),
        }
    }
}

/// 一次等待的结束原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SleepOutcome {
    /// 倒计时自然结束。
    Completed,
    /// 用户主动跳过剩余等待，立即继续后续消息。
    Skipped,
    /// 被用户停止或取消。
    Cancelled,
}

/// 解析成功的 `/sleep` 参数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedSleep {
    pub spec: SleepSpec,
    pub wake_at: DateTime<Utc>,
    pub duration_secs: u64,
    pub raw: String,
}

/// `/sleep` 自动补全候选项。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SleepSuggestion {
    /// 选中后填入输入框的完整指令（如 `/sleep 15m`）。
    pub command: String,
    /// 左侧高亮展示的参数文本（如 `15m`、`明天 09:00`）。
    pub display: String,
    /// 右侧说明（如 `15 分钟后 · 今天 02:25`）。
    pub detail: String,
}

/// 把剩余秒数格式化为倒计时时钟：`MM:SS`、`HH:MM:SS` 或 `{d}天 HH:MM:SS`。
pub fn format_countdown(remaining_secs: u64) -> String {
    let days = remaining_secs / 86_400;
    let rem = remaining_secs % 86_400;
    let hours = rem / 3_600;
    let mins = (rem % 3_600) / 60;
    let secs = rem % 60;
    if days > 0 {
        let clock = format!("{hours:02}:{mins:02}:{secs:02}");
        ::djg_l10n::t!("{days} 天 {clock}"; days: days, clock: clock)
    } else if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

/// 把目标唤醒时刻格式化为贴近日常习惯的本地时间描述（如 `今天 09:00`、`明天 09:00`、`12-26 09:00`）。
pub fn format_target_time(wake_at: DateTime<Utc>, now_local: DateTime<Local>) -> String {
    let local = wake_at.with_timezone(&Local);
    let today = now_local.date_naive();
    let target_date = local.date_naive();
    let day_diff = (target_date - today).num_days();
    let time_str = if local.second() == 0 {
        format!("{:02}:{:02}", local.hour(), local.minute())
    } else {
        format!("{:02}:{:02}:{:02}", local.hour(), local.minute(), local.second())
    };
    match day_diff {
        0 => ::djg_l10n::t!("今天 {time}"; time: time_str),
        1 => ::djg_l10n::t!("明天 {time}"; time: time_str),
        2 => ::djg_l10n::t!("后天 {time}"; time: time_str),
        _ if target_date.year() == today.year() => {
            format!("{:02}-{:02} {time_str}", target_date.month(), target_date.day())
        }
        _ => format!("{:04}-{:02}-{:02} {time_str}", target_date.year(), target_date.month(), target_date.day()),
    }
}

/// 解析 `/sleep` 后面的时间表达式。
pub fn parse_sleep(input: &str, now_local: DateTime<Local>) -> Result<ParsedSleep, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err(
            ::djg_l10n::t!("请输入等待时长或目标时间，例如 /sleep 15m、/sleep 1h30m 或 /sleep 明天 09:00").to_string()
        );
    }
    let now_utc = now_local.with_timezone(&Utc);

    // 1. 优先尝试相对时长（含 30s / 15m / 1h30m / 1.5小时 / 半小时 / 2天3小时 等）
    if let Some(secs) = parse_relative_duration(raw)? {
        if secs == 0 {
            return Err(::djg_l10n::t!("等待时间至少需要 1 秒").to_string());
        }
        if secs > MAX_SLEEP_SECS {
            return Err(::djg_l10n::t!("等待时间不能超过 365 天").to_string());
        }
        let spec = SleepSpec::Duration { secs };
        let (wake_at, duration_secs) = spec.resolve(now_utc);
        return Ok(ParsedSleep { spec, wake_at, duration_secs, raw: raw.to_string() });
    }

    // 2. 再尝试绝对时刻（含 09:00 / 9点半 / 下午3点 / 明天 09:00 / 2026-12-26 09:00 等）
    if let Some(wake_local) = parse_absolute_time(raw, now_local)? {
        let wake_utc = wake_local.with_timezone(&Utc);
        let diff = (wake_utc - now_utc).num_seconds();
        if diff <= 0 {
            return Err(::djg_l10n::t!("目标时间已经过去了，请指定未来的时间").to_string());
        }
        let duration_secs = diff as u64;
        if duration_secs > MAX_SLEEP_SECS {
            return Err(::djg_l10n::t!("等待时间不能超过 365 天").to_string());
        }
        return Ok(ParsedSleep {
            spec: SleepSpec::Until { wake_at: wake_utc },
            wake_at: wake_utc,
            duration_secs,
            raw: raw.to_string(),
        });
    }

    // 3. 纯数字没有单位：给出明确提示，引导加上 s / m / h 或具体时刻
    if raw.chars().all(|c| c.is_ascii_digit()) {
        return Err(::djg_l10n::t!(
            "请加上时间单位，例如 {n}s（秒）、{n}m（分钟）、{n}h（小时）或 {n}:00";
            n: raw
        ));
    }

    Err(::djg_l10n::t!("无法识别时间「{raw}」，支持如 30s、15m、1h30m、09:00、明天 09:00"; raw: raw))
}

/// 尝试解析相对时长。不是相对时长格式返回 `Ok(None)`；格式像但数值非法返回 `Err`。
fn parse_relative_duration(raw: &str) -> Result<Option<u64>, String> {
    let s = raw.trim();
    let s = s.strip_prefix('+').unwrap_or(s).trim();
    // l10n:ignore 解析中文后缀关键字
    let s = s.strip_suffix("之后").or_else(|| s.strip_suffix('后')).unwrap_or(s).trim();
    if s.is_empty() {
        return Ok(None);
    }

    // l10n:ignore 常见中文口语时长关键字
    match s {
        "半分钟" | "半分" => return Ok(Some(30)),
        "一刻钟" => return Ok(Some(15 * 60)),
        "半小时" | "半个小时" => return Ok(Some(30 * 60)),
        "一小时" | "一个小时" => return Ok(Some(3600)),
        "一个半小时" | "一小时半" => return Ok(Some(5400)),
        "半天" => return Ok(Some(12 * 3600)),
        "一天" | "一日" => return Ok(Some(86_400)),
        _ => {}
    }

    // l10n:ignore 解析「X个半小时」「X个半分钟」
    if let Some(prefix) = s.strip_suffix("个半小时").or_else(|| s.strip_suffix("个半时"))
        && let Ok(n) = prefix.trim().parse::<u64>()
    {
        return Ok(Some(n.saturating_mul(3600).saturating_add(1800)));
    }
    if let Some(prefix) = s.strip_suffix("个半分钟")
        && let Ok(n) = prefix.trim().parse::<u64>()
    {
        return Ok(Some(n.saturating_mul(60).saturating_add(30)));
    }

    // 通用组合解析：<数字>[空格]<单位> 重复一次或多次
    let mut rest = s;
    let mut total: f64 = 0.0;
    let mut matched_any = false;

    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        // 读取数字部分（支持整数和小数）
        let num_end = rest
            .char_indices()
            .take_while(|&(_, c)| c.is_ascii_digit() || c == '.')
            .last()
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        if num_end == 0 {
            return Ok(None);
        }
        let num_str = &rest[..num_end];
        let Ok(val) = num_str.parse::<f64>() else {
            return Ok(None);
        };
        if !val.is_finite() || val < 0.0 {
            return Err(::djg_l10n::t!("等待时长无效").to_string());
        }
        rest = rest[num_end..].trim_start();
        if rest.is_empty() {
            // 有数字但缺少单位，不按相对时长解析
            return Ok(None);
        }

        // 读取紧跟的单位（按长前缀优先匹配）
        let Some((mult, unit_len)) = match_duration_unit(rest) else {
            return Ok(None);
        };
        total += val * mult;
        rest = &rest[unit_len..];
        matched_any = true;
    }

    if !matched_any {
        return Ok(None);
    }
    let rounded = total.round();
    if !rounded.is_finite() || rounded < 0.0 || rounded > (u64::MAX as f64) {
        return Err(::djg_l10n::t!("等待时间超出范围").to_string());
    }
    Ok(Some(rounded as u64))
}

fn match_duration_unit(s: &str) -> Option<(f64, usize)> {
    // l10n:ignore 中文时长单位解析词表
    const ZH_UNITS: &[(&str, f64)] = &[
        ("个小时", 3600.0),
        ("小时", 3600.0),
        ("分钟", 60.0),
        ("秒钟", 1.0),
        ("天", 86_400.0),
        ("日", 86_400.0),
        ("时", 3600.0),
        ("分", 60.0),
        ("秒", 1.0),
    ];
    for &(u, mult) in ZH_UNITS {
        if s.starts_with(u) {
            return Some((mult, u.len()));
        }
    }

    // ASCII 字母单位：取连续字母段，避免把 "10am" / "10pm" 误判
    let alpha_end = s.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
    if alpha_end == 0 {
        return None;
    }
    let token = s[..alpha_end].to_ascii_lowercase();
    let mult = match token.as_str() {
        "d" | "day" | "days" => 86_400.0,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
        "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
        "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
        _ => return None,
    };
    Some((mult, alpha_end))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DayOffset {
    Auto,
    Relative(i64),
    Explicit(NaiveDate),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Period {
    None,
    Am,
    Pm,
}

/// 尝试解析绝对目标时刻（本地时区）。
fn parse_absolute_time(raw: &str, now_local: DateTime<Local>) -> Result<Option<DateTime<Local>>, String> {
    // 统一全角冒号
    let normalized = raw.replace('：', ":");
    let mut rest = normalized.trim();
    if rest.is_empty() {
        return Ok(None);
    }

    let today = now_local.date_naive();
    let mut day = DayOffset::Auto;
    let mut period = Period::None;

    // 1. 解析日期前缀
    if let Some((parsed_day, after, implied_period)) = strip_date_prefix(rest, today) {
        day = parsed_day;
        rest = after.trim_start();
        if implied_period != Period::None {
            period = implied_period;
        }
    }

    // 2. 解析中文时段前缀（早上/上午/下午/晚上/凌晨/中午）
    if let Some((p, after)) = strip_period_prefix(rest) {
        period = p;
        rest = after.trim_start();
    }

    if rest.is_empty() {
        if day != DayOffset::Auto {
            return Err(::djg_l10n::t!("请补充具体时刻，例如「明天 09:00」或「明天 9点」").to_string());
        }
        return Ok(None);
    }

    // 3. 解析具体时刻（HH:MM[:SS] / 9am / 9:30pm / 9点半 / 9点30分）
    let Some(time) = parse_clock_time(rest, period)? else {
        return Ok(None);
    };

    // 4. 组合日期与时刻
    let target_date = match day {
        DayOffset::Explicit(d) => d,
        DayOffset::Relative(offset) => today + Duration::days(offset),
        DayOffset::Auto => {
            // 未指定日期：今天还没过就用今天，已经过了自动顺延到明天
            let candidate = local_datetime(today, time)?;
            if candidate > now_local { today } else { today + Duration::days(1) }
        }
    };

    let dt = local_datetime(target_date, time)?;
    Ok(Some(dt))
}

fn local_datetime(date: NaiveDate, time: NaiveTime) -> Result<DateTime<Local>, String> {
    let naive = NaiveDateTime::new(date, time);
    Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&naive).latest())
        .ok_or_else(|| ::djg_l10n::t!("目标时间在当前时区无效").to_string())
}

fn strip_date_prefix(s: &str, today: NaiveDate) -> Option<(DayOffset, &str, Period)> {
    // l10n:ignore 中文日期关键字解析词表
    const ZH_DAYS: &[(&str, i64, Period)] = &[
        ("今天", 0, Period::None),
        ("今晚", 0, Period::Pm),
        ("今早", 0, Period::Am),
        ("明天", 1, Period::None),
        ("明日", 1, Period::None),
        ("明早", 1, Period::Am),
        ("明晚", 1, Period::Pm),
        ("后天", 2, Period::None),
        ("大后天", 3, Period::None),
    ];
    for &(kw, off, period) in ZH_DAYS {
        if let Some(after) = s.strip_prefix(kw) {
            return Some((DayOffset::Relative(off), after, period));
        }
    }

    // 英文关键字（需后跟空白或结束）
    let lower = s.to_ascii_lowercase();
    for &(kw, off) in &[("tomorrow", 1), ("tmr", 1), ("today", 0)] {
        if lower.starts_with(kw) {
            let after = &s[kw.len()..];
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                return Some((DayOffset::Relative(off), after, Period::None));
            }
        }
    }

    // YYYY-MM-DD / YYYY/MM/DD
    if let Some((date, after)) = parse_ymd_prefix(s) {
        return Some((DayOffset::Explicit(date), after, Period::None));
    }

    // MM-DD / MM/DD（后跟空白与时刻）
    if let Some((date, after)) = parse_md_prefix(s, today) {
        return Some((DayOffset::Explicit(date), after, Period::None));
    }

    // M月D日 / M月D号
    if let Some((date, after)) = parse_zh_md_prefix(s, today) {
        return Some((DayOffset::Explicit(date), after, Period::None));
    }

    None
}

fn parse_ymd_prefix(s: &str) -> Option<(NaiveDate, &str)> {
    let bytes = s.as_bytes();
    if bytes.len() < 8 {
        return None;
    }
    let sep = if bytes.get(4) == Some(&b'-') {
        '-'
    } else if bytes.get(4) == Some(&b'/') {
        '/'
    } else {
        return None;
    };
    let year: i32 = s[..4].parse().ok()?;
    let rest = &s[5..];
    let sep2 = rest.find(sep)?;
    let month: u32 = rest[..sep2].parse().ok()?;
    let rest = &rest[sep2 + 1..];
    let day_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if day_end == 0 || day_end > 2 {
        return None;
    }
    let day: u32 = rest[..day_end].parse().ok()?;
    let after = &rest[day_end..];
    if !after.is_empty() && !after.starts_with(char::is_whitespace) && !after.starts_with('T') {
        return None;
    }
    let after = after.strip_prefix('T').unwrap_or(after);
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    Some((date, after))
}

fn parse_md_prefix(s: &str, today: NaiveDate) -> Option<(NaiveDate, &str)> {
    let m_end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if m_end == 0 || m_end > 2 {
        return None;
    }
    let sep = s.as_bytes().get(m_end).copied()?;
    if sep != b'-' && sep != b'/' {
        return None;
    }
    let month: u32 = s[..m_end].parse().ok()?;
    let rest = &s[m_end + 1..];
    let d_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if d_end == 0 || d_end > 2 {
        return None;
    }
    let day: u32 = rest[..d_end].parse().ok()?;
    let after = &rest[d_end..];
    // 必须后跟空白，避免误匹配其他表达式
    if !after.starts_with(char::is_whitespace) {
        return None;
    }
    let date = resolve_month_day(today, month, day)?;
    Some((date, after))
}

fn parse_zh_md_prefix(s: &str, today: NaiveDate) -> Option<(NaiveDate, &str)> {
    let m_end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if m_end == 0 || m_end > 2 {
        return None;
    }
    let rest = s[m_end..].strip_prefix('月')?;
    let d_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if d_end == 0 || d_end > 2 {
        return None;
    }
    let month: u32 = s[..m_end].parse().ok()?;
    let day: u32 = rest[..d_end].parse().ok()?;
    let after = &rest[d_end..];
    let after = after.strip_prefix('日').or_else(|| after.strip_prefix('号'))?;
    let date = resolve_month_day(today, month, day)?;
    Some((date, after))
}

fn resolve_month_day(today: NaiveDate, month: u32, day: u32) -> Option<NaiveDate> {
    let this_year = NaiveDate::from_ymd_opt(today.year(), month, day);
    if let Some(d) = this_year
        && d >= today
    {
        return Some(d);
    }
    NaiveDate::from_ymd_opt(today.year() + 1, month, day)
}

fn strip_period_prefix(s: &str) -> Option<(Period, &str)> {
    // l10n:ignore 中文时段关键字解析词表
    const PERIODS: &[(&str, Period)] = &[
        ("凌晨", Period::Am),
        ("早上", Period::Am),
        ("早晨", Period::Am),
        ("上午", Period::Am),
        ("中午", Period::None),
        ("下午", Period::Pm),
        ("傍晚", Period::Pm),
        ("晚上", Period::Pm),
    ];
    for &(kw, p) in PERIODS {
        if let Some(after) = s.strip_prefix(kw) {
            return Some((p, after));
        }
    }
    None
}

fn parse_clock_time(s: &str, mut period: Period) -> Result<Option<NaiveTime>, String> {
    let mut s = s.trim();

    // 末尾 am / pm
    let lower = s.to_ascii_lowercase();
    if lower.ends_with("am") {
        period = Period::Am;
        s = s[..s.len() - 2].trim_end();
    } else if lower.ends_with("pm") {
        period = Period::Pm;
        s = s[..s.len() - 2].trim_end();
    }

    // 1. 中文「9点」「9点半」「9点30」「9点30分」「9点30分15秒」
    if let Some(dot_pos) = s.find('点') {
        let h_str = s[..dot_pos].trim();
        let Ok(mut hour) = h_str.parse::<u32>() else {
            return Ok(None);
        };
        let tail = s[dot_pos + '点'.len_utf8()..].trim();
        // l10n:ignore 中文时刻尾缀关键字
        let (min, sec) = if tail.is_empty() || tail == "整" {
            (0, 0)
        } else if tail == "半" {
            (30, 0)
        } else {
            let Some((m, sec)) = parse_zh_min_sec(tail) else {
                return Ok(None);
            };
            (m, sec)
        };
        hour = apply_period(hour, period)?;
        return NaiveTime::from_hms_opt(hour, min, sec)
            .map(Some)
            .ok_or_else(|| ::djg_l10n::t!("时刻无效，小时应在 0–23，分钟与秒应在 0–59").to_string());
    }

    // 2. 冒号格式：HH:MM 或 HH:MM:SS
    if s.contains(':') {
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() != 2 && parts.len() != 3 {
            return Ok(None);
        }
        let Ok(mut hour) = parts[0].trim().parse::<u32>() else {
            return Ok(None);
        };
        let Ok(min) = parts[1].trim().parse::<u32>() else {
            return Ok(None);
        };
        let sec = if parts.len() == 3 {
            let Ok(v) = parts[2].trim().parse::<u32>() else {
                return Ok(None);
            };
            v
        } else {
            0
        };
        hour = apply_period(hour, period)?;
        return NaiveTime::from_hms_opt(hour, min, sec)
            .map(Some)
            .ok_or_else(|| ::djg_l10n::t!("时刻无效，小时应在 0–23，分钟与秒应在 0–59").to_string());
    }

    // 3. 带 am/pm 的纯小时（如 9am / 3pm）
    if period != Period::None
        && !s.is_empty()
        && s.chars().all(|c| c.is_ascii_digit())
        && let Ok(raw_h) = s.parse::<u32>()
    {
        let hour = apply_period(raw_h, period)?;
        return NaiveTime::from_hms_opt(hour, 0, 0)
            .map(Some)
            .ok_or_else(|| ::djg_l10n::t!("时刻无效，小时应在 0–23").to_string());
    }

    Ok(None)
}

fn parse_zh_min_sec(s: &str) -> Option<(u32, u32)> {
    let m_end = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if m_end == 0 || m_end > 2 {
        return None;
    }
    let min: u32 = s[..m_end].parse().ok()?;
    let rest = s[m_end..].trim();
    if rest.is_empty() {
        return Some((min, 0));
    }
    // l10n:ignore 中文分秒单位解析关键字
    let rest = rest.strip_prefix("分钟").or_else(|| rest.strip_prefix('分'))?.trim();
    if rest.is_empty() {
        return Some((min, 0));
    }
    let s_end = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if s_end == 0 || s_end > 2 {
        return None;
    }
    let sec: u32 = rest[..s_end].parse().ok()?;
    let tail = rest[s_end..].trim();
    // l10n:ignore 中文秒单位解析关键字
    if tail.is_empty() || tail == "秒" || tail == "秒钟" {
        return Some((min, sec));
    }
    None
}

fn apply_period(hour: u32, period: Period) -> Result<u32, String> {
    match period {
        Period::None => Ok(hour),
        Period::Am => {
            if hour == 12 {
                Ok(0)
            } else if hour <= 11 {
                Ok(hour)
            } else {
                Err(::djg_l10n::t!("上午/AM 的小时应在 1–12 之间").to_string())
            }
        }
        Period::Pm => {
            if hour == 12 {
                Ok(12)
            } else if (1..=11).contains(&hour) {
                Ok(hour + 12)
            } else if (13..=23).contains(&hour) {
                // 用户写了「晚上20点」也宽容接受
                Ok(hour)
            } else {
                Err(::djg_l10n::t!("下午/PM 的小时应在 1–12 之间").to_string())
            }
        }
    }
}

/// 根据用户输入在 `/sleep ` 后的参数前缀，生成灵活的自动补全候选。
pub fn sleep_suggestions(arg: &str, now_local: DateTime<Local>) -> Vec<SleepSuggestion> {
    let trimmed = arg.trim();
    let mut out = Vec::new();

    // 1. 空参数：给出最常用的快捷预设
    if trimmed.is_empty() {
        let tomorrow_preset = ::djg_l10n::t!("明天 09:00");
        let presets = ["30s", "5m", "15m", "30m", "1h", tomorrow_preset];
        for p in presets {
            if let Some(s) = build_suggestion(p, now_local) {
                out.push(s);
            }
        }
        return out;
    }

    // 2. 纯数字：自动补全 秒 / 分钟 / 小时 / 整点时刻 / 天
    if trimmed.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(n) = trimmed.parse::<u64>()
            && n > 0
        {
            for unit in ["s", "m", "h"] {
                if let Some(s) = build_suggestion(&format!("{n}{unit}"), now_local) {
                    out.push(s);
                }
            }
            if n <= 23
                && let Some(s) = build_suggestion(&format!("{n:02}:00"), now_local)
            {
                out.push(s);
            }
            if n <= 30
                && let Some(s) = build_suggestion(&format!("{n}d"), now_local)
            {
                out.push(s);
            }
        }
        return out;
    }

    // 3. 纯小数（如 "1.5"）：补全小时和分钟
    if is_plain_decimal(trimmed) {
        for unit in ["h", "m"] {
            if let Some(s) = build_suggestion(&format!("{trimmed}{unit}"), now_local) {
                out.push(s);
            }
        }
        return out;
    }

    // 4. 形如 "9:" 或 "09:" 或 "明天 09:" 的时刻前缀：补全 :00 / :15 / :30 / :45
    let norm = trimmed.replace('：', ":");
    if let Some(prefix) = norm.strip_suffix(':') {
        for min in ["00", "15", "30", "45"] {
            if let Some(s) = build_suggestion(&format!("{prefix}:{min}"), now_local) {
                out.push(s);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    // l10n:ignore 中英文日期关键字补全匹配
    let lower = trimmed.to_ascii_lowercase();
    let day_word = match lower.as_str() {
        "明" | "明天" | "明日" => Some("明天"),
        "tmr" | "tm" | "tom" | "tomorrow" => Some("tomorrow"),
        "后" | "后天" => Some("后天"),
        "今" | "今天" => Some("今天"),
        "tod" | "today" => Some("today"),
        _ => None,
    };
    if let Some(day) = day_word {
        for clock in ["08:00", "09:00", "10:00", "14:00", "18:00", "20:00"] {
            if let Some(s) = build_suggestion(&format!("{day} {clock}"), now_local) {
                out.push(s);
            }
        }
        return out;
    }

    // 6. 组合时长正在输入末尾数字（如 "1h30"、"2m15"、"1d12"）
    if let Some(units) = trailing_compound_units(trimmed) {
        for u in units {
            if let Some(s) = build_suggestion(&format!("{trimmed}{u}"), now_local) {
                out.push(s);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    // 7. 已经是合法时长且以 d / h 结尾（如 "1h"、"2d"）：补全常见细化组合
    if parse_sleep(trimmed, now_local).is_ok()
        && let Some(last) = trimmed.chars().last()
    {
        // l10n:ignore 中英文组合时长单位补全
        let extras: &[&str] = match last.to_ascii_lowercase() {
            'h' => &["15m", "30m", "45m"],
            'm' => &["30s"],
            'd' => &["6h", "12h"],
            '时' => &["30分"],
            '分' => &["30秒"],
            '天' => &["12小时"],
            _ => &[],
        };
        for extra in extras {
            if let Some(s) = build_suggestion(&format!("{trimmed}{extra}"), now_local) {
                out.push(s);
            }
        }
    }

    out
}

fn is_plain_decimal(s: &str) -> bool {
    let mut dots = 0;
    let mut digits = 0;
    for c in s.chars() {
        if c == '.' {
            dots += 1;
        } else if c.is_ascii_digit() {
            digits += 1;
        } else {
            return false;
        }
    }
    dots == 1 && digits > 0 && !s.ends_with('.')
}

/// 若字符串形如 `<合法时长前缀><末尾数字>`（例如 `1h30`、`1小时30`），返回下一个更小粒度的候选单位。
fn trailing_compound_units(s: &str) -> Option<&'static [&'static str]> {
    let digit_start = s.char_indices().rev().take_while(|&(_, c)| c.is_ascii_digit()).last().map(|(i, _)| i)?;
    if digit_start == 0 {
        return None;
    }
    let prefix = s[..digit_start].trim_end();
    if prefix.is_empty() || parse_relative_duration(prefix).ok().flatten().is_none() {
        return None;
    }
    let last_char = prefix.chars().last()?;
    // l10n:ignore 中英文组合时长单位补全
    match last_char.to_ascii_lowercase() {
        'd' => Some(&["h", "m"]),
        'h' => Some(&["m", "s"]),
        'm' => Some(&["s"]),
        '天' | '日' => Some(&["小时", "分钟"]),
        '时' => Some(&["分钟", "秒"]),
        '分' | '钟' => Some(&["秒"]),
        _ => Some(&["m", "s"]),
    }
}

fn build_suggestion(expr: &str, now_local: DateTime<Local>) -> Option<SleepSuggestion> {
    let parsed = parse_sleep(expr, now_local).ok()?;
    let target = format_target_time(parsed.wake_at, now_local);
    let dur = ::djg_l10n::units::duration_secs(parsed.duration_secs);
    let detail = match parsed.spec {
        SleepSpec::Duration { .. } => ::djg_l10n::t!("{dur} 后 · {target}"; dur: dur, target: target),
        SleepSpec::Until { .. } => ::djg_l10n::t!("{target} · {dur} 后"; target: target, dur: dur),
    };
    Some(SleepSuggestion { command: format!("/sleep {expr}"), display: expr.to_string(), detail })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_now() -> DateTime<Local> {
        let naive = NaiveDate::from_ymd_opt(2026, 12, 25).unwrap().and_hms_opt(10, 0, 0).unwrap();
        Local.from_local_datetime(&naive).earliest().unwrap()
    }

    #[test]
    fn 解析常见相对时长_中英文与组合() {
        let now = fixed_now();
        let cases = [
            ("30s", 30),
            ("5m", 300),
            ("2h", 7200),
            ("1d", 86400),
            ("1h30m", 5400),
            ("1h 30m 15s", 5415),
            ("1.5h", 5400),
            ("10秒", 10),
            ("15分钟", 900),
            ("2小时30分", 9000),
            ("1天2小时", 93600),
            ("半小时", 1800),
            ("2个半小时", 9000),
            ("10分钟后", 600),
            ("+5m", 300),
        ];
        for (input, expected_secs) in cases {
            let parsed = parse_sleep(input, now).unwrap_or_else(|e| panic!("failed on {input}: {e}"));
            assert_eq!(parsed.spec, SleepSpec::Duration { secs: expected_secs }, "input={input}");
            assert_eq!(parsed.duration_secs, expected_secs, "input={input}");
        }
    }

    #[test]
    fn 解析指定时刻与自动跨天() {
        let now = fixed_now(); // 2026-12-25 10:00:00

        // 当天未来时刻：14:30 -> 今天 14:30 (4h30m)
        let p = parse_sleep("14:30", now).unwrap();
        assert_eq!(p.duration_secs, 4 * 3600 + 30 * 60);

        // 当天已过时刻：09:00 -> 自动顺延到明天 09:00 (23h)
        let p = parse_sleep("09:00", now).unwrap();
        assert_eq!(p.duration_secs, 23 * 3600);

        // 明天 09:00 -> 23h
        let p = parse_sleep("明天 09:00", now).unwrap();
        assert_eq!(p.duration_secs, 23 * 3600);

        // 明天上午9点半 -> 23h30m
        let p = parse_sleep("明天上午9点半", now).unwrap();
        assert_eq!(p.duration_secs, 23 * 3600 + 30 * 60);

        // 下午3点 -> 今天 15:00 (5h)
        let p = parse_sleep("下午3点", now).unwrap();
        assert_eq!(p.duration_secs, 5 * 3600);

        // tomorrow 9am -> 23h
        let p = parse_sleep("tomorrow 9am", now).unwrap();
        assert_eq!(p.duration_secs, 23 * 3600);

        // 明确日期
        let p = parse_sleep("2026-12-26 10:00", now).unwrap();
        assert_eq!(p.duration_secs, 24 * 3600);

        // 今天已过时刻且明确写「今天」应报错
        assert!(parse_sleep("今天 09:00", now).is_err());
    }

    #[test]
    fn 非法与边界输入返回友好提示() {
        let now = fixed_now();
        assert!(parse_sleep("", now).is_err());
        assert!(parse_sleep("0s", now).is_err());
        assert!(parse_sleep("10", now).is_err());
        assert!(parse_sleep("明天", now).is_err());
        assert!(parse_sleep("400d", now).is_err());
        assert!(parse_sleep("abc", now).is_err());
    }

    #[test]
    fn 自动补全覆盖空参数_数字_组合时长与日期() {
        let now = fixed_now();
        // 空参数返回快捷预设
        let empty = sleep_suggestions("", now);
        assert!(empty.iter().any(|s| s.display == "15m"));
        assert!(empty.iter().any(|s| s.display == "明天 09:00"));

        // 纯数字 10 补全 s/m/h/10:00/d
        let num = sleep_suggestions("10", now);
        let displays: Vec<_> = num.iter().map(|s| s.display.as_str()).collect();
        assert!(displays.contains(&"10s"));
        assert!(displays.contains(&"10m"));
        assert!(displays.contains(&"10h"));
        assert!(displays.contains(&"10:00"));

        // 组合时长 1h30 补全 m/s
        let comp = sleep_suggestions("1h30", now);
        let displays: Vec<_> = comp.iter().map(|s| s.display.as_str()).collect();
        assert!(displays.contains(&"1h30m"));
        assert!(displays.contains(&"1h30s"));

        // 日期前缀「明天」补全常见时刻
        let tmr = sleep_suggestions("明天", now);
        assert!(tmr.iter().any(|s| s.display == "明天 09:00"));
    }

    #[test]
    fn 倒计时格式化() {
        assert_eq!(format_countdown(0), "00:00");
        assert_eq!(format_countdown(45), "00:45");
        assert_eq!(format_countdown(125), "02:05");
        assert_eq!(format_countdown(3661), "01:01:01");
        assert!(format_countdown(90061).contains("01:01:01"));
    }
}
