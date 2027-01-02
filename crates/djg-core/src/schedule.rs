//! 定时任务：任务长什么样，以及「下一次什么时候跑」的计算。
//!
//! 这里只放纯逻辑，不碰文件、线程与界面；任务的存储与到点执行在 `djg-plugins` 的 `scheduler` 里。
//! 时间一律是毫秒时间戳，「每天 9 点」这类按日历的规则用本机时区算。

use chrono::{DateTime, Datelike, Days, Duration, Local, LocalResult, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};

use crate::event::{EventKind, FinishReason, NoticeLevel, SessionEvent};
use crate::harness::new_id;
use crate::llm::{ModelRef, ReasoningEffort};
use crate::report::CommandCount;
use crate::settings::{PermissionMode, SandboxMode};
use crate::template::{OutputField, TemplateRef};

/// 往后找这么多天还没有符合的日子，就当作不会再运行（比如 2 月 30 号）。
const SEARCH_DAYS: u32 = 366 * 8;

/// 周一到周日的叫法。
/// 周一到周日的叫法。
fn weekdays() -> [&'static str; 7] {
    [
        ::djg_l10n::t!("一"),
        ::djg_l10n::t!("二"),
        ::djg_l10n::t!("三"),
        ::djg_l10n::t!("四"),
        ::djg_l10n::t!("五"),
        ::djg_l10n::t!("六"),
        ::djg_l10n::t!("日"),
    ]
}

const MONTH_NAMES: [&str; 12] = ["jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec"];
const WEEKDAY_NAMES: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];

const ALL_DAYS: u32 = 0xFFFF_FFFE;
const ALL_MONTHS: u16 = 0x1FFE;
const ALL_WEEKDAYS: u8 = 0x7F;

/// 重复规则。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Schedule {
    /// 每隔一段时间（分钟）。
    Every { minutes: u32 },
    /// 每天固定时刻。
    Daily { hour: u8, minute: u8 },
    /// 每周的某几天（1 = 周一 … 7 = 周日）的固定时刻。
    Weekly { days: Vec<u8>, hour: u8, minute: u8 },
    /// 每月的某一天的固定时刻；这个月没有这一天（比如 31 号）就取当月最后一天。
    Monthly { day: u8, hour: u8, minute: u8 },
    /// 5 段 cron 表达式：分 时 日 月 周。
    Cron { expr: String },
    /// 只跑一次（毫秒时间戳）。
    Once { at: i64 },
}

/// 日历类的规则（每天、每周、每月、cron）化成的同一种匹配表。
struct Calendar {
    /// 第几分，位 0..=59。
    minutes: u64,
    /// 几点，位 0..=23。
    hours: u32,
    /// 几号，位 1..=31。
    days: u32,
    /// 几月，位 1..=12。
    months: u16,
    /// 周几，位 0..=6，0 是周日。
    weekdays: u8,
    /// 日和周都限制了，满足其一就算（cron 的老规矩）；否则要同时满足。
    either_day: bool,
    /// 这个月没有「几号」那一天，就取当月最后一天。
    clamp_day: bool,
}

fn bits(mask: u64) -> impl Iterator<Item = u32> {
    (0..64u32).filter(move |b| mask & (1u64 << b) != 0)
}

fn days_in_month(date: NaiveDate) -> u32 {
    let (year, month) = if date.month() == 12 { (date.year() + 1, 1) } else { (date.year(), date.month() + 1) };
    NaiveDate::from_ymd_opt(year, month, 1).and_then(|d| d.pred_opt()).map_or(31, |d| d.day())
}

/// 本地时间可能不存在（夏令时跳过的那一小时）或出现两次（回拨）：
/// 出现两次取较早的那一次，不存在就顺延一小时，保证一天里每个时刻只会触发一回。
fn resolve<Tz: TimeZone>(tz: &Tz, naive: chrono::NaiveDateTime) -> Option<DateTime<Tz>> {
    // 不能信 `Ambiguous` 里两个值的先后顺序（chrono 的本地时区在这里是反的），自己比
    let pick = |r: LocalResult<DateTime<Tz>>| match r {
        LocalResult::Single(t) => Some(t),
        LocalResult::Ambiguous(a, b) => Some(a.min(b)),
        LocalResult::None => None,
    };
    pick(tz.from_local_datetime(&naive)).or_else(|| pick(tz.from_local_datetime(&(naive + Duration::hours(1)))))
}

/// 本地钟点换成毫秒时间戳：夏令时造成重复的钟点取较早的一次，缺失的钟点顺延一小时。
pub fn local_ms(naive: chrono::NaiveDateTime) -> Option<i64> {
    resolve(&Local, naive).map(|t| t.timestamp_millis())
}

impl Calendar {
    fn day_ok(&self, date: NaiveDate) -> bool {
        if self.months & (1 << date.month()) == 0 {
            return false;
        }
        let day = date.day();
        let mut in_month = self.days & (1 << day) != 0;
        if !in_month && self.clamp_day && day == days_in_month(date) {
            // 要的是 31 号，这个月只有 30 天：当月最后一天就是了
            in_month = self.days >> day != 0;
        }
        let in_week = self.weekdays & (1 << date.weekday().num_days_from_sunday()) != 0;
        if self.either_day { in_month || in_week } else { in_month && in_week }
    }

    /// 严格晚于 `after` 的下一个符合的时刻。
    fn next<Tz: TimeZone>(&self, after: &DateTime<Tz>) -> Option<DateTime<Tz>> {
        let tz = after.timezone();
        let local = after.naive_local();
        let mut date = local.date();
        let last = date.checked_add_days(Days::new(u64::from(SEARCH_DAYS - 1)))?;
        let mut today = true;
        while date <= last {
            if self.months & (1 << date.month()) == 0 {
                // 这个月里一天都不会符合：整月跳过去，不必一天天试（`0 9 30 2 *` 一年只有一个月要看，逐天数要空转近三千天）
                date = self.next_month(date)?;
                today = false;
                continue;
            }
            if self.day_ok(date) {
                for hour in bits(u64::from(self.hours)) {
                    for minute in bits(self.minutes) {
                        let naive = date.and_hms_opt(hour, minute, 0)?;
                        // 当天只看比现在晚的时刻；按本地钟点比较，回拨出现的第二个同样钟点也不会再触发一次
                        if today && naive <= local {
                            continue;
                        }
                        if let Some(t) = resolve(&tz, naive)
                            && t > *after
                        {
                            return Some(t);
                        }
                    }
                }
            }
            today = false;
            date = date.succ_opt()?;
        }
        None
    }

    /// `date` 之后第一个落在 `months` 里的月的一号；往后一年都没有就是不会再有。
    fn next_month(&self, date: NaiveDate) -> Option<NaiveDate> {
        let (mut year, mut month) = (date.year(), date.month() % 12 + 1);
        if month == 1 {
            year += 1;
        }
        for _ in 0..12 {
            if self.months & (1 << month) != 0 {
                return NaiveDate::from_ymd_opt(year, month, 1);
            }
            (year, month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
        }
        None
    }
}

/// 解析 cron 的一段：`*`、`5`、`1-5`、`*/10`、`10-50/10`、`1,15`，月和周还可以写英文缩写。
fn parse_field(text: &str, label: &str, min: u32, max: u32, names: &[&str]) -> Result<u64, String> {
    let bad = || ::djg_l10n::t!("Cron 表达式里「{label}」这一段写得不对：{text}"; label: label, text: text);
    let value = |s: &str| -> Option<u32> {
        s.parse::<u32>().ok().or_else(|| names.iter().position(|n| n.eq_ignore_ascii_case(s)).map(|i| i as u32 + min))
    };
    let mut mask = 0u64;
    for item in text.split(',') {
        let (range, step) = match item.split_once('/') {
            Some((range, step)) => (range, step.parse::<u32>().ok().filter(|s| *s > 0 && *s <= max).ok_or_else(bad)?),
            None => (item, 1),
        };
        let (lo, hi) = if range == "*" || range == "?" {
            (min, max)
        } else if let Some((lo, hi)) = range.split_once('-') {
            (value(lo).ok_or_else(bad)?, value(hi).ok_or_else(bad)?)
        } else {
            let v = value(range).ok_or_else(bad)?;
            // `5/15`：从 5 起每 15 个，一直到上限
            if item.contains('/') { (v, max) } else { (v, v) }
        };
        if lo < min || hi > max || lo > hi {
            return Err(bad());
        }
        let mut v = lo;
        while v <= hi {
            mask |= 1u64 << v;
            v = match v.checked_add(step) {
                Some(n) => n,
                None => break,
            };
        }
    }
    Ok(mask)
}

fn parse_cron(expr: &str) -> Result<Calendar, String> {
    let fields: Vec<&str> = expr.split_whitespace().collect();
    let [minute, hour, day, month, weekday] = fields.as_slice() else {
        return Err(::djg_l10n::t!("Cron 表达式要写 5 段：分 时 日 月 周，例如 0 9 * * 1-5").to_string());
    };
    let mut weekdays = parse_field(weekday, ::djg_l10n::t!("周"), 0, 7, &WEEKDAY_NAMES)?;
    // 周日可以写 0，也可以写 7
    if weekdays & (1 << 7) != 0 {
        weekdays = (weekdays | 1) & !(1 << 7);
    }
    // `?` 与 `*` 一样表示该段不限制，不能把 `?` 当成受限字段触发「日或周」二选一逻辑
    let wildcard = |s: &str| s.starts_with('*') || s == "?";
    Ok(Calendar {
        minutes: parse_field(minute, ::djg_l10n::t!("分"), 0, 59, &[])?,
        hours: parse_field(hour, ::djg_l10n::t!("时"), 0, 23, &[])? as u32,
        days: parse_field(day, ::djg_l10n::t!("日"), 1, 31, &[])? as u32,
        months: parse_field(month, ::djg_l10n::t!("月"), 1, 12, &MONTH_NAMES)? as u16,
        weekdays: weekdays as u8,
        either_day: !wildcard(day) && !wildcard(weekday),
        clamp_day: false,
    })
}

fn clock(hour: u8, minute: u8) -> Result<(u64, u32), String> {
    if hour > 23 || minute > 59 {
        return Err(::djg_l10n::t!("时间要在 00:00 到 23:59 之间").to_string());
    }
    Ok((1u64 << minute, 1u32 << hour))
}

// ---- 把 cron 规则讲成人话 ----------------------------------------------------------------------
//
// 文字按解析后的取值生成，不是照抄表达式：说出来的就是实际会跑的时间，包括 cron 里容易写错的两处——
// 「日」和「周」都写了的时候满足其一就跑；「日」写成了全范围等于没限制。

/// 一天里的时刻不超过这么多时，直接一个个列出来。
const LISTED_TIMES: usize = 6;

/// 连着的值并成一段：`[1, 2, 3, 5]` → `[(1, 3), (5, 5)]`。
fn runs(values: &[u32]) -> Vec<(u32, u32)> {
    let mut spans: Vec<(u32, u32)> = Vec::new();
    for &v in values {
        match spans.last_mut() {
            Some((_, last)) if *last + 1 == v => *last = v,
            _ => spans.push((v, v)),
        }
    }
    spans
}

/// 一串取值写成人看的列表：单个值写名字，连着的并成一段，由 `range`（首、尾）来写。
fn listed(values: &[u32], name: impl Fn(u32) -> String, range: impl Fn(u32, u32) -> String) -> String {
    runs(values)
        .into_iter()
        .map(|(lo, hi)| if lo == hi { name(lo) } else { range(lo, hi) })
        .collect::<Vec<_>>()
        .join(::djg_l10n::t!("、"))
}

/// 几个数写成人看的列表，连着的写成「1 到 5」。
fn numbers(values: &[u32]) -> String {
    listed(values, |value| value.to_string(), |lo, hi| ::djg_l10n::t!("{from} 到 {to}"; from: lo, to: hi))
}

/// 这些取值是不是「从 `lo` 起、每隔 n 个一个」，而且到了上限正好接得上（`*/15` 是；`*/7` 不是：56 分之后隔 4 分钟
/// 又从 0 分开始）。是就给出 n。
fn stride(values: &[u32], lo: u32, size: u32) -> Option<u32> {
    let step = *values.get(1)? - values[0];
    (values[0] == lo && size.is_multiple_of(step) && values.windows(2).all(|w| w[1] - w[0] == step)).then_some(step)
}

/// 等差的几个值（间隔大于 1）：第一个、最后一个、间隔。
fn stepped(values: &[u32]) -> Option<(u32, u32, u32)> {
    let step = *values.get(1)? - values[0];
    (step > 1 && values.windows(2).all(|w| w[1] - w[0] == step)).then(|| (values[0], values[values.len() - 1], step))
}

/// 月份的名字。
fn month_name(month: u32) -> &'static str {
    match month {
        1 => ::djg_l10n::t!("1 月"),
        2 => ::djg_l10n::t!("2 月"),
        3 => ::djg_l10n::t!("3 月"),
        4 => ::djg_l10n::t!("4 月"),
        5 => ::djg_l10n::t!("5 月"),
        6 => ::djg_l10n::t!("6 月"),
        7 => ::djg_l10n::t!("7 月"),
        8 => ::djg_l10n::t!("8 月"),
        9 => ::djg_l10n::t!("9 月"),
        10 => ::djg_l10n::t!("10 月"),
        11 => ::djg_l10n::t!("11 月"),
        12 => ::djg_l10n::t!("12 月"),
        _ => unreachable!("month is between 1 and 12"),
    }
}

/// 每月的几号。
fn days_text(days: &[u32]) -> String {
    match days {
        [day] => ::djg_l10n::t!("{day} 号"; day: day),
        _ => ::djg_l10n::t!("{days} 号"; days: numbers(days)),
    }
}

/// 「周几」这一段，一律带「每」：周一、周一到周五；零散的几天就一天天列出来。
fn weekdays_text(mask: u8) -> String {
    let name = |day: u32| weekdays()[usize::try_from(day - 1).expect("weekday is between 1 and 7")].to_string();
    // 周日排在最后、当作第 7 天，这样「周六到周日」也是连着的一段
    let days: Vec<u32> = (1..=7).filter(|day| mask & (1 << (day % 7)) != 0).collect();
    if let [day] = days[..] {
        ::djg_l10n::t!("每周{day}"; day: name(day))
    } else if let [(from, to)] = runs(&days)[..] {
        ::djg_l10n::t!("每周{from}到周{to}"; from: name(from), to: name(to))
    } else {
        let days = days.iter().map(|day| name(*day)).collect::<Vec<_>>();
        ::djg_l10n::t!("每周{days}"; days: days.join(::djg_l10n::t!("、")))
    }
}

/// 「几点」这一段；每个小时都跑的时候不会用到。
fn hours_text(hours: &[u32]) -> String {
    if let Some((first, last, step)) = stepped(hours) {
        // 到了 0 点正好接得上（*/2）就是「每几小时」；接不上（*/5 只到 20 点）要说清从几点到几点
        return if stride(hours, 0, 24).is_some() {
            ::djg_l10n::t!("每 {step} 小时"; step: step)
        } else {
            ::djg_l10n::t!("{first} 点到 {last} 点每 {step} 小时"; first: first, last: last, step: step)
        };
    }
    listed(
        hours,
        |hour| ::djg_l10n::t!("{hour} 点"; hour: hour),
        |lo, hi| ::djg_l10n::t!("{lo} 点到 {hi} 点"; lo: lo, hi: hi),
    )
}

/// 一天里的哪些时刻。就那么几个时直接列出来；不然说清楚「几点」和「几分」。
fn time_of_day(minutes: &[u32], hours: &[u32]) -> String {
    // 每个小时都跑的时候时刻数不过来，只有限定了「几点」才值得列
    if hours.len() < 24 && minutes.len() * hours.len() <= LISTED_TIMES {
        let times = hours.iter().flat_map(|hour| minutes.iter().map(move |minute| format!("{hour:02}:{minute:02}")));
        return times.collect::<Vec<_>>().join(::djg_l10n::t!("、"));
    }
    // 「分」从 0 分起等间隔、到整点又接得上（*/15、0,30）：每隔多久跑一回。纯粹「每隔多久」的规则在 `Calendar::describe`
    // 里已经按那种说法回去了，走到这里说明还限定了几点；每一分钟都要的（步长是 1）不算，留给下面按「几点」说
    if let Some(step) = stride(minutes, 0, 60).filter(|step| *step > 1) {
        return ::djg_l10n::t!("{hours}，每隔 {step} 分钟"; hours: hours_text(hours), step: step);
    }
    match (hours.len(), minutes.len()) {
        (24, 60) => ::djg_l10n::t!("每隔 1 分钟").to_string(),
        (24, _) => ::djg_l10n::t!("每小时的第 {minutes} 分"; minutes: numbers(minutes)),
        (_, 60) => ::djg_l10n::t!("{hours}的每分钟"; hours: hours_text(hours)),
        // `0 9-17 * * *`：整点跑
        (_, 1) if minutes[0] == 0 => ::djg_l10n::t!("{hours}的整点"; hours: hours_text(hours)),
        _ => ::djg_l10n::t!("{hours}的第 {minutes} 分"; hours: hours_text(hours), minutes: numbers(minutes)),
    }
}

impl Calendar {
    /// 一句话讲清楚这条规则（只用于 cron：别的规则各有各的说法）。
    fn describe(&self) -> String {
        let minutes = bits(self.minutes).collect::<Vec<_>>();
        let hours = bits(u64::from(self.hours)).collect::<Vec<_>>();
        let days = bits(u64::from(self.days)).collect::<Vec<_>>();
        let months = bits(u64::from(self.months)).collect::<Vec<_>>();

        // 其实就是「每隔多久」的（`*/15 * * * *`、`0 */2 * * *`），按那种规则的说法来
        if self.days == ALL_DAYS && self.months == ALL_MONTHS && self.weekdays == ALL_WEEKDAYS {
            let every = match minutes.as_slice() {
                [0] => stride(&hours, 0, 24).map(|step| step * 60),
                _ if hours.len() == 24 => stride(&minutes, 0, 60),
                _ => None,
            };
            if let Some(minutes) = every {
                return Schedule::Every { minutes }.describe();
            }
        }
        let time = time_of_day(&minutes, &hours);

        let all_year = self.months == ALL_MONTHS;
        let month = || {
            listed(
                &months,
                |month| month_name(month).to_string(),
                |lo, hi| ::djg_l10n::t!("{from}到 {to}"; from: month_name(lo), to: month_name(hi)),
            )
        };
        let weekdays = weekdays_text(self.weekdays);
        let day = days_text(&days);
        // 「日」「周」只限制了一个的，听那一个的
        let day_all = self.days == ALL_DAYS;
        let week_all = self.weekdays == ALL_WEEKDAYS;
        if day_all || week_all {
            return match (day_all, week_all, all_year) {
                (true, true, true) => ::djg_l10n::t!("每天 {at}"; at: time),
                (true, true, false) => ::djg_l10n::t!("{month}的每天 {time}"; month: month(), time: time),
                (true, false, true) => ::djg_l10n::t!("{weekdays} {time}"; weekdays: weekdays, time: time),
                (true, false, false) => {
                    ::djg_l10n::t!("{month}的{weekdays} {time}"; month: month(), weekdays: weekdays, time: time)
                }
                (_, _, true) => ::djg_l10n::t!("每月 {day} {time}"; day: day, time: time),
                (_, _, false) => ::djg_l10n::t!("{month} {day} {time}"; month: month(), day: day, time: time),
            };
        }
        match (self.either_day, all_year) {
            // `0 9 1 * 1`：是周一、或者是 1 号，都跑
            (true, true) => {
                ::djg_l10n::t!("{weekdays}，以及每月 {day}，{time}"; weekdays: weekdays, day: day, time: time)
            }
            (true, false) => ::djg_l10n::t!("{month}的{weekdays}，以及 {month} {day}，{time}";
                month: month(),
                weekdays: weekdays,
                day: day,
                time: time
            ),
            // `0 9 */2 * 1`：「日」那一栏没写星号，得既是奇数号又是周一
            (false, true) => ::djg_l10n::t!("每月 {day}的{weekdays} {time}"; day: day, weekdays: weekdays, time: time),
            (false, false) => {
                ::djg_l10n::t!("{month} {day}的{weekdays} {time}"; month: month(), day: day, weekdays: weekdays, time: time)
            }
        }
    }
}

impl Schedule {
    /// 日历类规则的匹配表；「每隔多久」和「只跑一次」不走日历。
    fn calendar(&self) -> Result<Option<Calendar>, String> {
        Ok(Some(match self {
            Schedule::Every { .. } | Schedule::Once { .. } => return Ok(None),
            Schedule::Daily { hour, minute } => {
                let (minutes, hours) = clock(*hour, *minute)?;
                Calendar {
                    minutes,
                    hours,
                    days: ALL_DAYS,
                    months: ALL_MONTHS,
                    weekdays: ALL_WEEKDAYS,
                    either_day: false,
                    clamp_day: false,
                }
            }
            Schedule::Weekly { days, hour, minute } => {
                let (minutes, hours) = clock(*hour, *minute)?;
                if days.is_empty() || days.iter().any(|d| !(1..=7).contains(d)) {
                    return Err(::djg_l10n::t!("每周要至少选一天").to_string());
                }
                // 1..=6 是周一到周六，7 是周日（位 0）
                let weekdays = days.iter().fold(0u8, |acc, d| acc | (1 << (d % 7)));
                Calendar {
                    minutes,
                    hours,
                    days: ALL_DAYS,
                    months: ALL_MONTHS,
                    weekdays,
                    either_day: false,
                    clamp_day: false,
                }
            }
            Schedule::Monthly { day, hour, minute } => {
                let (minutes, hours) = clock(*hour, *minute)?;
                if !(1..=31).contains(day) {
                    return Err(::djg_l10n::t!("每月的日期要在 1 到 31 之间").to_string());
                }
                Calendar {
                    minutes,
                    hours,
                    days: 1 << day,
                    months: ALL_MONTHS,
                    weekdays: ALL_WEEKDAYS,
                    either_day: false,
                    clamp_day: true,
                }
            }
            Schedule::Cron { expr } => parse_cron(expr)?,
        }))
    }

    /// 规则本身合不合理（填错了在这里报，不要等到点了才发现）。
    pub fn validate(&self) -> Result<(), String> {
        if let Schedule::Every { minutes } = self
            && *minutes == 0
        {
            return Err(::djg_l10n::t!("间隔至少 1 分钟").to_string());
        }
        self.calendar().map(|_| ())
    }

    /// 严格晚于 `after_ms` 的下一次运行时刻（本机时区）；一次性任务的时间已经过了、没有下一次时是 `None`。
    pub fn next_after(&self, after_ms: i64) -> Option<i64> {
        self.next_in(&Local, after_ms)
    }

    /// 同 [`Schedule::next_after`]，时区由调用方给。
    pub fn next_in<Tz: TimeZone>(&self, tz: &Tz, after_ms: i64) -> Option<i64> {
        match self {
            Schedule::Every { minutes } => {
                Some(after_ms.saturating_add(i64::from((*minutes).max(1)).saturating_mul(60_000)))
            }
            Schedule::Once { at } => (*at > after_ms).then_some(*at),
            _ => {
                let calendar = self.calendar().ok()??;
                let after = tz.timestamp_millis_opt(after_ms).single()?;
                calendar.next(&after).map(|t| t.timestamp_millis())
            }
        }
    }

    /// 一句话讲清楚：每天 09:00、每周一、三 09:00……cron 按解析出来的取值讲，见 [`Calendar::describe`]。
    pub fn describe(&self) -> String {
        match self {
            Schedule::Every { minutes } if *minutes == 1 => ::djg_l10n::t!("每分钟").to_string(),
            Schedule::Every { minutes } if *minutes == 60 => ::djg_l10n::t!("每小时").to_string(),
            Schedule::Every { minutes } if minutes.is_multiple_of(60) => ::djg_l10n::t!("每 {} 小时", minutes / 60),
            Schedule::Every { minutes } => ::djg_l10n::t!("每 {minutes} 分钟"; minutes: minutes),
            Schedule::Daily { hour, minute } => {
                ::djg_l10n::t!("每天 {hour}:{minute}"; hour: format!("{hour:02}"), minute: format!("{minute:02}"))
            }
            Schedule::Weekly { days, hour, minute } => {
                let mut days = days.clone();
                days.sort_unstable();
                days.dedup();
                let at = format!("{hour:02}:{minute:02}");
                if days.len() == 7 {
                    ::djg_l10n::t!("每天 {at}"; at: at)
                } else if days == [1, 2, 3, 4, 5] {
                    ::djg_l10n::t!("每个工作日 {at}"; at: at)
                } else {
                    let names: Vec<&str> =
                        days.iter().filter_map(|d| weekdays().get(usize::from(*d).wrapping_sub(1)).copied()).collect();
                    ::djg_l10n::t!("每周{} {at}", names.join(::djg_l10n::t!("、")); at: at)
                }
            }
            Schedule::Monthly { day, hour, minute } => {
                ::djg_l10n::t!("每月 {day} 号 {hour}:{minute}"; day: day, hour: format!("{hour:02}"), minute: format!("{minute:02}"))
            }
            Schedule::Cron { expr } => match parse_cron(expr) {
                Ok(calendar) => calendar.describe(),
                // 写得不对的照原样显示（比如对话框里还没写完），错在哪里由校验来报
                Err(_) => ::djg_l10n::t!("Cron：{}", expr.split_whitespace().collect::<Vec<_>>().join(" ")),
            },
            Schedule::Once { at } => match Local.timestamp_millis_opt(*at).single() {
                Some(t) => ::djg_l10n::t!("{} 一次", t.format("%Y-%m-%d %H:%M")),
                None => ::djg_l10n::t!("一次").to_string(),
            },
        }
    }
}

/// 一次运行的状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    /// 还在做（等你确认的也算）。
    Running,
    Done,
    Failed,
    /// 被人停掉了，或软件退出时它还没做完。
    Interrupted,
}

impl RunStatus {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Running => ::djg_l10n::t!("运行中"),
            Self::Done => ::djg_l10n::t!("已完成"),
            Self::Failed => ::djg_l10n::t!("失败"),
            Self::Interrupted => ::djg_l10n::t!("已中断"),
        }
    }
}

/// 任务最近一次运行的记录；每次运行的完整过程在它开出来的那个会话里。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_for: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of: Option<String>,
    /// 开始时间（毫秒）。
    pub at: i64,
    #[serde(default)]
    pub reserved_daily: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_day: Option<String>,
    /// 这次运行的会话；还没来得及开出会话就失败了（文件夹没了…）时为空。
    #[serde(default)]
    pub session_id: String,
    /// 这次运行对应的 Agent 运行号（`SessionEvent.run_id`）；旧记录或未开成会话的运行可能没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_run_id: Option<uuid::Uuid>,
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// 失败的原因，或做完以后最后一段回复的开头。
    #[serde(default)]
    pub message: String,
    /// 开始这次运行时，检查组用的是哪个模板的哪个版本。报告靠它追溯，不会因为模板后来改了而变。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<TemplateRef>,
    /// 这次运行里命令有没有被「没有沙箱」挡下过：结束时从会话里读出来记在这里，之后汇报、画报告都直接读它，
    /// 不必再回扫会话日志。旧版本的记录没记过这一项，可信与否看 `commands`。
    #[serde(default, skip_serializing_if = "is_false")]
    pub platform_blocked: bool,
    /// 这次运行实际执行了几条命令、几条没成功。还没结束、没开出会话、或旧版本记下的运行是 `None`（没统计过）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commands: Option<CommandCount>,
}

fn is_false(flag: &bool) -> bool {
    !*flag
}

/// 这一次为什么没有运行。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipKind {
    /// 软件没开、电脑睡着，错过了时间，又不补跑。
    Missed,
    /// 上一次还没结束。
    Overlap,
    /// 预算、权限、目录等条件不允许，要先处理。
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedRun {
    pub at: i64,
    pub reason: String,
    /// 旧版本留下的记录没有这一项，当作 `Blocked`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<SkipKind>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowMember {
    pub id: String,
    pub name: String,
    /// 用哪个模板的哪个版本建出来的（手工编的检查组没有）。建的时候就固定下来：模板之后改了、删了，它都不变。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template: Option<TemplateRef>,
    /// 汇总之后要人确认的话；模板里有「人工确认」步骤才有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm: Option<String>,
    /// 已经确认过的批次（计划时刻，毫秒）。每个成员各存一份，一起改。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub confirmed: Vec<i64>,
    /// 报告里每个项目那一行多显示哪些内容。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<OutputField>,
}

impl WorkflowMember {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            template: None,
            confirm: None,
            confirmed: Vec::new(),
            fields: Vec::new(),
        }
    }
}

fn yes() -> bool {
    true
}

/// 旧版本存下来的任务没有 `permission_mode` 字段，当时的默认就是全自动；它们升级后先停用，
/// 等用户检查并保存（`reviewed_policy`）才恢复。新建的任务默认是只读规划（见 `Task::new`）。
fn unattended() -> PermissionMode {
    PermissionMode::Auto
}

/// 一个定时任务：到点开一个新会话，把 `prompt` 交给 Agent 去做。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub name: String,
    /// 到点交给 Agent 的话。
    pub prompt: String,
    /// 在哪个文件夹里跑；没有就是全局任务（默认工作文件夹）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// 用哪个模型；没有就用默认模型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default = "unattended")]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    pub schedule: Schedule,
    #[serde(default = "yes")]
    pub enabled: bool,
    /// 错过的时间点（软件没开、电脑睡着了）在回来以后补跑一次。
    #[serde(default = "yes")]
    pub catch_up: bool,
    #[serde(default)]
    pub reviewed_policy: bool,
    /// 用户上次保存任务时，模型请求的接收方（服务商、协议、地址的指纹）。之后接收方变了，任务要等用户重新确认才运行。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_recipient: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    /// 统一的任务范围、预算与宿主验证条件；旧任务缺省为 `None` 时保持原行为。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_spec: Option<crate::task_spec::TaskRunSpec>,
    #[serde(default)]
    pub allow_network: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_project_memory: Option<bool>,
    #[serde(default)]
    pub created_at: i64,
    /// 下一次要跑的时刻（毫秒）；没有就是不会再跑了（停用了，或一次性任务已经跑过）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<RunRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_skip: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_runs: Vec<RunRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_skips: Vec<SkippedRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<WorkflowMember>,
}

impl Task {
    pub fn new(name: impl Into<String>, prompt: impl Into<String>, schedule: Schedule, now_ms: i64) -> Self {
        Self {
            id: new_id(),
            name: name.into(),
            prompt: prompt.into(),
            workspace: None,
            model: None,
            reasoning_effort: None,
            permission_mode: PermissionMode::Plan,
            sandbox_mode: SandboxMode::ReadOnly,
            schedule,
            enabled: true,
            catch_up: true,
            reviewed_policy: false,
            reviewed_recipient: None,
            token_budget: None,
            task_spec: None,
            allow_network: false,
            read_project_memory: Some(false),
            created_at: now_ms,
            next_run: None,
            last_run: None,
            last_skip: None,
            recent_runs: Vec::new(),
            recent_skips: Vec::new(),
            workflow: None,
        }
    }

    /// 上一次运行还没结束。
    pub fn is_running(&self) -> bool {
        self.last_run.as_ref().is_some_and(|r| r.status == RunStatus::Running)
    }
}

/// 一段回复的开头，留作运行记录里的摘要。
fn digest(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    const LIMIT: usize = 200;
    if line.chars().count() <= LIMIT {
        return line;
    }
    let mut cut: String = line.chars().take(LIMIT).collect();
    cut.push('…');
    cut
}

/// 从一次运行留下的会话事件里读出结果：做完了（附最后一段回复）、出错了（附原因）还是被中断了。
pub fn run_outcome(events: &[SessionEvent]) -> (RunStatus, String) {
    for e in events.iter().rev() {
        match &e.kind {
            EventKind::TurnFinished { status, message, .. } => return (*status, message.clone()),
            EventKind::Notice { level: NoticeLevel::Error, text } => return (RunStatus::Failed, digest(text)),
            EventKind::AssistantMessage { finish: FinishReason::Interrupted, .. } => {
                return (RunStatus::Interrupted, ::djg_l10n::t!("这次运行被中断了").to_string());
            }
            EventKind::AssistantMessage { finish: FinishReason::Error, text, .. } => {
                return (
                    RunStatus::Failed,
                    if text.trim().is_empty() {
                        ::djg_l10n::t!("模型服务出错").to_string()
                    } else {
                        digest(text)
                    },
                );
            }
            EventKind::AssistantMessage { finish: FinishReason::Length | FinishReason::ContentFilter, .. } => {
                return (RunStatus::Failed, ::djg_l10n::t!("模型未能完成回复。").into());
            }
            EventKind::AssistantMessage { finish: FinishReason::LoopAborted, .. } => {
                return (RunStatus::Failed, ::djg_l10n::t!("模型输出出现持续重复循环，已中止").to_string());
            }
            EventKind::AssistantMessage { text, finish: FinishReason::Stop, .. } if !text.trim().is_empty() => {
                return (RunStatus::Done, digest(text));
            }
            // 回溯到发出去的那句话还没见到结果：什么都没做出来
            EventKind::UserMessage { injected: false, .. } => break,
            _ => {}
        }
    }
    (RunStatus::Failed, ::djg_l10n::t!("没有产出任何回复").to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(expr: &str) -> String {
        Schedule::Cron { expr: expr.to_string() }.describe()
    }

    #[test]
    fn cron步长超过上限被拒绝() {
        assert!(parse_cron("*/4294967295 * * * *").is_err());
        assert!(parse_cron("*/61 * * * *").is_err());
        assert!(parse_cron("*/15 * * * *").is_ok());
    }

    #[test]
    fn cron表达式讲成人话() {
        for (expr, want) in [
            // 时间
            ("0 9 * * *", "每天 09:00"),
            ("30 8 * * *", "每天 08:30"),
            ("0,30 9 * * *", "每天 09:00、09:30"),
            ("0 9,12,18 * * *", "每天 09:00、12:00、18:00"),
            ("*/15 * * * *", "每 15 分钟"),
            ("* * * * *", "每分钟"),
            ("0 * * * *", "每小时"),
            ("0 */2 * * *", "每 2 小时"),
            ("*/15 9-17 * * *", "每天 9 点到 17 点，每隔 15 分钟"),
            ("* 9-17 * * *", "每天 9 点到 17 点的每分钟"),
            ("0 9-17 * * *", "每天 9 点到 17 点的整点"),
            ("30 */2 * * *", "每天 每 2 小时的第 30 分"),
            ("30 0-20/5 * * *", "每天 00:30、05:30、10:30、15:30、20:30"),
            ("15,45 0-20/5 * * *", "每天 0 点到 20 点每 5 小时的第 15、45 分"),
            ("0 */5 * * *", "每天 00:00、05:00、10:00、15:00、20:00"),
            ("*/15 */2 * * *", "每天 每 2 小时，每隔 15 分钟"),
            ("15,45 9-17 * * *", "每天 9 点到 17 点的第 15、45 分"),
            ("0-10 9 * * *", "每天 9 点的第 0 到 10 分"),
            ("0 9-12,14-17 * * *", "每天 9 点到 12 点、14 点到 17 点的整点"),
            // `*/7` 到整点接不上：把每小时的哪几分列出来，不说成「每隔 7 分钟」
            ("*/7 * * * *", "每天 每小时的第 0、7、14、21、28、35、42、49、56 分"),
            // 日子
            ("0 9 * * 1-5", "每周一到周五 09:00"),
            ("0 9 * * 1,3,5", "每周一、三、五 09:00"),
            ("0 9 * * 1-5,0", "每周一、二、三、四、五、日 09:00"),
            ("0 9 * * 6-7", "每周六到周日 09:00"),
            ("0 9 * * sun", "每周日 09:00"),
            ("0 9 1 * *", "每月 1 号 09:00"),
            ("0 9 1,15 * *", "每月 1、15 号 09:00"),
            ("0 9 1-7 * *", "每月 1 到 7 号 09:00"),
            ("0 9 * 3 *", "3 月的每天 09:00"),
            ("0 9 * jan-mar,12 *", "1 月到 3 月、12 月的每天 09:00"),
            ("0 9 1 1 *", "1 月 1 号 09:00"),
            ("0 9 * 3 1", "3 月的每周一 09:00"),
            // 「日」「周」都写了：满足其一就跑
            ("0 9 1 * 1", "每周一，以及每月 1 号，09:00"),
            ("0 9 1 3 1", "3 月的每周一，以及 3 月 1 号，09:00"),
        ] {
            assert_eq!(text(expr), want, "{expr}");
        }
    }

    #[test]
    fn 意思相同的写法说法也相同() {
        for same in [
            &["0 9 * * *", "00 09 * * *", "0 9 ? * *", " 0  9 * * * "][..],
            &["0 9 * * 1-5", "0 9 * * mon-fri", "00 9 * * 1,2,3,4,5"][..],
            &["*/15 * * * *", "0,15,30,45 * * * *", "0-59/15 * * * *"][..],
            &["0 */2 * * *", "0 0-22/2 * * *", "0 0,2,4,6,8,10,12,14,16,18,20,22 * * *"][..],
        ] {
            for expr in &same[1..] {
                assert_eq!(text(expr), text(same[0]), "{expr}");
            }
        }
    }

    #[test]
    fn 按实际会跑的日子说而不是照抄表达式() {
        // 「日」写成全范围就等于没限制，不会说成「周一，以及每天」
        assert_eq!(text("0 9 1-31 * 1"), "每周一 09:00");
        // 「周」写全了同理
        assert_eq!(text("0 9 1 * 0-6"), "每月 1 号 09:00");
        // 「日」带步长、那一栏没写星号：两个都得满足
        assert_eq!(
            text("0 9 */2 * 1"),
            "每月 1、3、5、7、9、11、13、15、17、19、21、23、25、27、29、31 号的每周一 09:00"
        );
        // 写得不对的照原样显示
        assert_eq!(text("0 9 * *"), "Cron：0 9 * *");
        assert_eq!(text("0 9 * * 8"), "Cron：0 9 * * 8");
        assert_eq!(Schedule::Every { minutes: 1 }.describe(), "每分钟");
    }

    #[test]
    fn 日和周都写了时说的和跑的一致() {
        let tz = chrono::FixedOffset::east_opt(0).unwrap();
        let at = |year, month, day| tz.with_ymd_and_hms(year, month, day, 0, 0, 0).unwrap().timestamp_millis();
        let schedule = Schedule::Cron { expr: "0 9 1 * 1".into() };
        assert_eq!(schedule.describe(), "每周一，以及每月 1 号，09:00");
        // 2026-01-01 是周四：不是周一，但是 1 号，跑
        assert_eq!(schedule.next_in(&tz, at(2025, 12, 31)), Some(at(2026, 1, 1) + 9 * 3_600_000));
        // 2026-01-05 是周一：不是 1 号，也跑
        assert_eq!(schedule.next_in(&tz, at(2026, 1, 2)), Some(at(2026, 1, 5) + 9 * 3_600_000));
    }

    #[test]
    fn 不符合的月份整月跳过() {
        let tz = chrono::FixedOffset::east_opt(0).unwrap();
        let at = |year, month, day, hour| tz.with_ymd_and_hms(year, month, day, hour, 0, 0).unwrap().timestamp_millis();
        let next = |expr: &str, after: i64| Schedule::Cron { expr: expr.into() }.next_in(&tz, after);
        // 一年只在三月十五号：从十二月往前找，跨年也对
        assert_eq!(next("0 9 15 3 *", at(2026, 12, 20, 12)), Some(at(2027, 3, 15, 9)));
        // 跳到的那个月里，「周几」照常挑日子（2027-03-01 是周一）
        assert_eq!(next("0 9 15 3 1", at(2027, 2, 20, 12)), Some(at(2027, 3, 1, 9)));
        // 就在本月：只看今天比现在晚的时刻，以及之后的几天
        assert_eq!(next("0 9 * 12 *", at(2026, 12, 5, 10)), Some(at(2026, 12, 6, 9)));
        assert_eq!(next("0 9 * 12 *", at(2026, 12, 5, 8)), Some(at(2026, 12, 5, 9)));
        // 二月三十号不存在：不会因为跳月把「找不到」漏成别的日子
        assert_eq!(next("0 9 30 2 *", at(2026, 12, 20, 12)), None);
    }
}
