//! 本地请求账本：每笔真正发往模型服务的请求一行，状态为
//! `reserved → dispatched → settled / uncertain`，或 `reserved → released`。
//! 金额按请求发生时的单价版本结算，之后改价不重算历史；
//! 账本只存用量与归属，不存正文、令牌、认证头和完整地址。

mod ledger;
#[cfg(test)]
mod ledger_tests;
mod money;
mod report;

use chrono::{DateTime, Datelike as _, Local, NaiveDate, TimeZone as _, Utc};
use serde::{Deserialize, Serialize};

pub use ledger::{BillingLedger, BudgetStatus};
pub use money::{
    ModelRate, UNITS, Unpriced, decimals, format_exact, format_units, micros_text, parse_micros, valid_currency,
};
pub use report::{
    Breakdown, Efficiency, Filter, Group, ModelTelemetry, Page, RequestRow, Telemetry, Totals, TrendBucket, TrendPoint,
    anomaly_label, export_csv, request_state_label,
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BillingSettings {
    pub prices: Vec<ModelRate>,
    /// 手动关联到价格库参考条目的模型（`source` 形如 `openai/gpt-5.4`）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mappings: Vec<PriceMapping>,
    /// 项目、自动化和全局的日/月预算。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub budgets: Vec<Budget>,
    /// 每次运行的金额上限（对所有运行生效）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_limit: Option<Limit>,
    /// 每个会话的金额上限（含子任务，对所有会话生效）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_limit: Option<Limit>,
    /// 早期开发版写下的每日金额预算，读到后当作一条「全局日预算（停止）」。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daily_limit: Option<DailyLimit>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceMapping {
    pub provider_id: String,
    pub model_id: String,
    /// 价格库条目，形如 `<provider>/<model_id>`；价格库更新时跟着取最新单价。
    pub source: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DailyLimit {
    pub currency: String,
    pub amount_micros: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetScope {
    #[default]
    Global,
    Project,
    Automation,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetPeriod {
    #[default]
    Day,
    Month,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetMode {
    /// 跨过 80% 和 100% 时提醒，请求照常发出。
    #[default]
    Warn,
    /// 容纳不下下一次请求的保守预估就不发。
    Stop,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Budget {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub scope: BudgetScope,
    /// 项目预算填项目目录，自动化预算填定时任务（或检查组）的编号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default)]
    pub period: BudgetPeriod,
    pub currency: String,
    pub amount_micros: u64,
    #[serde(default)]
    pub mode: BudgetMode,
    /// 按 UTC 日历结算；不勾选就用本机时区。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub utc: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Limit {
    pub currency: String,
    pub amount_micros: u64,
    #[serde(default = "stop")]
    pub mode: BudgetMode,
}

fn stop() -> BudgetMode {
    BudgetMode::Stop
}

impl BillingSettings {
    /// 价目表里这个模型当前的单价（后加的覆盖先加的）。
    pub fn rate_for(&self, provider: &str, model: &str) -> Option<&ModelRate> {
        self.prices
            .iter()
            .rev()
            .find(|p| p.provider_id == provider && p.model_id == model && valid_currency(&p.currency))
    }

    pub fn mapping_for(&self, provider: &str, model: &str) -> Option<&PriceMapping> {
        self.mappings.iter().rev().find(|m| m.provider_id == provider && m.model_id == model)
    }

    /// 全部日/月预算，含旧版本的每日预算。
    pub fn all_budgets(&self) -> Vec<Budget> {
        let mut budgets = self.budgets.clone();
        if let Some(old) = &self.daily_limit
            && !budgets.iter().any(|b| b.id == LEGACY_DAILY)
        {
            budgets.push(Budget {
                id: LEGACY_DAILY.into(),
                name: ::djg_l10n::t!("每日金额预算").into(),
                scope: BudgetScope::Global,
                target: None,
                period: BudgetPeriod::Day,
                currency: old.currency.clone(),
                amount_micros: old.amount_micros,
                mode: BudgetMode::Stop,
                utc: false,
            });
        }
        budgets
    }
}

pub const LEGACY_DAILY: &str = "legacy-daily";

/// 预算周期里包含 `at` 的那一段：起止毫秒（左闭右开）和去重用的周期标识。
pub fn window_of(period: BudgetPeriod, at_ms: i64, utc: bool) -> (i64, i64, String) {
    let at = Utc.timestamp_millis_opt(at_ms).single().unwrap_or_else(Utc::now);
    let date = if utc { at.date_naive() } else { at.with_timezone(&Local).date_naive() };
    let (first, next, key) = match period {
        BudgetPeriod::Day => (date, date.succ_opt().unwrap_or(date), date.format("%Y-%m-%d").to_string()),
        BudgetPeriod::Month => {
            let first = NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap_or(date);
            let next = if date.month() == 12 {
                NaiveDate::from_ymd_opt(date.year() + 1, 1, 1)
            } else {
                NaiveDate::from_ymd_opt(date.year(), date.month() + 1, 1)
            }
            .unwrap_or(first);
            (first, next, date.format("%Y-%m").to_string())
        }
    };
    (midnight_ms(first, utc), midnight_ms(next, utc), key)
}

/// 某天零点对应的 UTC 毫秒。本机时区在夏令时切换那天可能没有零点，往后顺延一小时。
pub fn midnight_ms(date: NaiveDate, utc: bool) -> i64 {
    let naive = date.and_hms_opt(0, 0, 0).unwrap_or_default();
    if utc {
        return naive.and_utc().timestamp_millis();
    }
    Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| Local.from_local_datetime(&(naive + chrono::TimeDelta::hours(1))).earliest())
        .map_or_else(|| naive.and_utc().timestamp_millis(), |t: DateTime<Local>| t.timestamp_millis())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 日和月的窗口按所选日历切分() {
        // 2026-12-15 12:00 UTC
        let at = Utc.with_ymd_and_hms(2026, 12, 15, 12, 0, 0).unwrap().timestamp_millis();
        let (start, end, key) = window_of(BudgetPeriod::Day, at, true);
        assert_eq!(key, "2026-12-15");
        assert_eq!(end - start, 24 * 3600 * 1000);
        let (start, end, key) = window_of(BudgetPeriod::Month, at, true);
        assert_eq!(key, "2026-12");
        assert_eq!(end - start, 31 * 24 * 3600 * 1000);
        // 跨年：十二月的下一个月是明年一月
        assert_eq!(Utc.timestamp_millis_opt(end).unwrap().year(), 2027);
        // 同一天内任意时刻落在同一个窗口
        let early = Utc.with_ymd_and_hms(2026, 12, 15, 0, 0, 1).unwrap().timestamp_millis();
        assert_eq!(window_of(BudgetPeriod::Day, early, true).0, window_of(BudgetPeriod::Day, at, true).0);
    }

    #[test]
    fn 旧版每日预算折成全局日预算() {
        let mut settings = BillingSettings::default();
        assert!(settings.all_budgets().is_empty());
        settings.daily_limit = Some(DailyLimit { currency: "CNY".into(), amount_micros: 20_000_000 });
        let all = settings.all_budgets();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].mode, BudgetMode::Stop);
        assert_eq!(all[0].period, BudgetPeriod::Day);
    }

    #[test]
    fn 设置能从旧配置读回并保持字段稳定() {
        let parsed: BillingSettings = toml_edit::de::from_str(
            "[[prices]]\nprovider_id='p'\nmodel_id='m'\ncurrency='CNY'\ninput=1\ncache_read=1\ncache_write=1\noutput=1\n",
        )
        .unwrap();
        assert_eq!(parsed.prices.len(), 1);
        assert!(!parsed.prices[0].images_as_input);
        assert!(parsed.budgets.is_empty());
        assert!(parsed.mappings.is_empty());
    }

    #[test]
    fn 手动价格匹配后写后盖前且兼容旧配置() {
        let parsed: BillingSettings = toml_edit::de::from_str(
            "[[mappings]]\nprovider_id='p'\nmodel_id='m'\nsource='openai/old'\n\n[[mappings]]\nprovider_id='p'\nmodel_id='m'\nsource='anthropic/new'\n",
        )
        .unwrap();
        assert_eq!(parsed.mapping_for("p", "m").map(|m| m.source.as_str()), Some("anthropic/new"));
    }
}
