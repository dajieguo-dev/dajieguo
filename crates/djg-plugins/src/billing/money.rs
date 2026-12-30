//! 金额精度：单价以「每百万 Token 多少百万分之一货币单位」的整数存储，
//! 乘以 Token 数得到的整数就是 `1e-12` 货币单位（下称「分子」）。乘法和聚合用带溢出检查的 `i128`，
//! 汇总后才按币种精度舍入，预算比较直接用未舍入的分子。

use djg_core::Usage;
use serde::{Deserialize, Serialize};

/// 一个货币单位等于多少分子。
pub const UNITS: i128 = 1_000_000_000_000;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelRate {
    pub provider_id: String,
    pub model_id: String,
    pub currency: String,
    /// 单位为每百万 Token 的价格，用货币的百万分之一存储。
    pub input: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub output: u64,
    /// 用户确认这份单价的日期（`YYYY-MM-DD`），留作对账依据。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmed_on: Option<String>,
    /// 带图片的请求也按普通输入计价（多数服务商的图片就按输入 Token 计）。
    /// 不勾选时带图片的请求标为「未覆盖」，不套用普通公式。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub images_as_input: bool,
}

/// 为什么算不出金额。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unpriced {
    /// 缓存读写合计超过了总输入，服务商的数字自相矛盾。
    CacheExceedsInput,
    /// 请求带图片，而单价没有声明图片的计价方式。
    Images,
    /// 数字大到超出范围。
    Overflow,
}

impl Unpriced {
    pub fn code(self) -> &'static str {
        match self {
            Self::CacheExceedsInput => "cache_exceeds_input",
            Self::Images => "uncovered_images",
            Self::Overflow => "overflow",
        }
    }
}

impl ModelRate {
    /// 一次请求实际用量的金额分子，以及用量里是否有缺失而只能估算。
    /// 缓存命中情况服务商没报告时，全部输入按普通输入价算（上界），并标为估算。
    pub fn amount(&self, usage: &Usage, has_images: bool) -> Result<(i128, bool), Unpriced> {
        if has_images && !self.images_as_input {
            return Err(Unpriced::Images);
        }
        let estimated = usage.input_tokens > 0 && !usage.knows_cache_hit() && self.input != self.cache_read;
        let (read, write) = if estimated { (0, 0) } else { (usage.cache_read_tokens, usage.cache_write_tokens) };
        let normal = usage
            .input_tokens
            .checked_sub(read)
            .and_then(|n| n.checked_sub(write))
            .ok_or(Unpriced::CacheExceedsInput)?;
        let items = [
            (normal, self.input),
            (read, self.cache_read),
            (write, self.cache_write),
            (usage.output_tokens, self.output),
        ];
        let mut sum = 0i128;
        for (tokens, rate) in items {
            sum = i128::from(tokens)
                .checked_mul(i128::from(rate))
                .and_then(|n| sum.checked_add(n))
                .ok_or(Unpriced::Overflow)?;
        }
        Ok((sum, estimated))
    }

    /// 发请求前的保守预留：全部输入按三种输入价里最贵的算，加上输出上限。
    /// 输出上限未知而输出单价不为零时无法给出上界，返回 `None`。
    pub fn reserve(&self, input_tokens: u64, output_limit: Option<u32>) -> Option<i128> {
        let output = output_limit.map(u64::from).or((self.output == 0).then_some(0))?;
        i128::from(input_tokens)
            .checked_mul(i128::from(self.input.max(self.cache_read).max(self.cache_write)))?
            .checked_add(i128::from(output).checked_mul(i128::from(self.output))?)
    }

    /// 输入部分的保守预留（不含输出）。
    pub fn reserve_input(&self, input_tokens: u64) -> Option<i128> {
        i128::from(input_tokens).checked_mul(i128::from(self.input.max(self.cache_read).max(self.cache_write)))
    }

    /// 缓存净节省：命中和写入相对按普通输入价算少花（或多花）了多少。
    pub fn cache_saving(&self, usage: &Usage) -> i128 {
        let normal = i128::from(self.input);
        i128::from(usage.cache_read_tokens) * (normal - i128::from(self.cache_read))
            + i128::from(usage.cache_write_tokens) * (normal - i128::from(self.cache_write))
    }
}

pub fn valid_currency(s: &str) -> bool {
    s.len() == 3 && s.bytes().all(|b| b.is_ascii_uppercase())
}

/// 各币种显示几位小数。
pub fn decimals(currency: &str) -> u32 {
    match currency {
        "JPY" | "KRW" | "VND" | "CLP" | "ISK" | "HUF" => 0,
        "KWD" | "BHD" | "OMR" | "JOD" | "TND" => 3,
        _ => 2,
    }
}

/// 按币种精度四舍五入后的文字，不带币种符号。只在汇总之后调用。
pub fn format_units(units: i128, currency: &str) -> String {
    let places = decimals(currency);
    let scale = 10u128.pow(places);
    let step = (UNITS as u128) / scale;
    let negative = units < 0;
    let scaled = units.unsigned_abs().saturating_add(step / 2) / step;
    let whole = scaled / scale;
    let fraction = scaled % scale;
    let sign = if negative && scaled != 0 { "-" } else { "" };
    if places == 0 {
        format!("{sign}{whole}")
    } else {
        format!("{sign}{whole}.{fraction:0width$}", width = places as usize)
    }
}

/// 无损的十进制文字（最多 12 位小数，去掉多余的末尾零，至少保留两位），用于对账导出。
pub fn format_exact(units: i128) -> String {
    let negative = units < 0;
    let n = units.unsigned_abs();
    let whole = n / (UNITS as u128);
    let fraction = n % (UNITS as u128);
    let mut text = format!("{fraction:012}");
    while text.len() > 2 && text.ends_with('0') {
        text.pop();
    }
    format!("{}{whole}.{text}", if negative { "-" } else { "" })
}

/// `12.5` → 12_500_000（百万分之一货币单位）。
pub fn parse_micros(value: &str) -> Option<u64> {
    let value = value.trim();
    let (whole, fraction) = value.split_once('.').unwrap_or((value, ""));
    if whole.is_empty() || fraction.len() > 6 || !whole.bytes().chain(fraction.bytes()).all(|b| b.is_ascii_digit()) {
        return None;
    }
    let part =
        if fraction.is_empty() { 0 } else { fraction.parse::<u64>().ok()? * 10u64.pow(6 - fraction.len() as u32) };
    whole.parse::<u64>().ok()?.checked_mul(1_000_000)?.checked_add(part)
}

pub fn micros_text(amount: u64) -> String {
    let text = format!("{}.{:06}", amount / 1_000_000, amount % 1_000_000);
    let trimmed = text.trim_end_matches('0');
    trimmed.strip_suffix('.').map_or_else(|| trimmed.to_owned(), |whole| format!("{whole}.0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn vector_rate() -> ModelRate {
        ModelRate {
            provider_id: "p".into(),
            model_id: "m".into(),
            currency: "CNY".into(),
            input: 2_000_000,
            cache_read: 500_000,
            cache_write: 3_000_000,
            output: 8_000_000,
            confirmed_on: None,
            images_as_input: false,
        }
    }

    pub(crate) fn vector_usage() -> Usage {
        Usage {
            input_tokens: 100_000,
            cache_read_tokens: 40_000,
            cache_read_reported: Some(true),
            cache_write_tokens: 10_000,
            output_tokens: 5_000,
            reasoning_tokens: 1_000,
        }
    }

    #[test]
    fn 固定测试向量是零点一九元且推理不重复计费() {
        let (units, estimated) = vector_rate().amount(&vector_usage(), false).unwrap();
        assert_eq!(units, 190_000_000_000, "plain input 0.10 + cache read 0.02 + cache write 0.03 + output 0.04");
        assert!(!estimated);
        assert_eq!(format_units(units, "CNY"), "0.19");
        assert_eq!(format_exact(units), "0.19");
        // 推理部分已含在输出里：去掉它不改变金额
        let mut no_reasoning = vector_usage();
        no_reasoning.reasoning_tokens = 0;
        assert_eq!(vector_rate().amount(&no_reasoning, false).unwrap().0, units);
        // 缓存净节省 0.05
        assert_eq!(format_units(vector_rate().cache_saving(&vector_usage()), "CNY"), "0.05");
        // 子任务 0.02，父项合计 0.21
        assert_eq!(format_units(units + 20_000_000_000, "CNY"), "0.21");
    }

    #[test]
    fn 缓存合计超过输入时算不出() {
        let mut usage = vector_usage();
        usage.cache_read_tokens = 99_000;
        assert_eq!(vector_rate().amount(&usage, false), Err(Unpriced::CacheExceedsInput));
    }

    #[test]
    fn 没有报告缓存命中时全部按普通输入价估算() {
        let mut usage = vector_usage();
        usage.cache_read_tokens = 0;
        usage.cache_write_tokens = 0;
        usage.cache_read_reported = Some(false);
        let (units, estimated) = vector_rate().amount(&usage, false).unwrap();
        assert!(estimated);
        // 100,000 × 2 + 5,000 × 8 = 0.20 + 0.04
        assert_eq!(format_units(units, "CNY"), "0.24");
        // 缓存价和普通价相同时没有歧义，不算估算
        let mut flat = vector_rate();
        flat.cache_read = flat.input;
        assert!(!flat.amount(&usage, false).unwrap().1);
    }

    #[test]
    fn 图片请求没有声明计价方式就是未覆盖() {
        assert_eq!(vector_rate().amount(&vector_usage(), true), Err(Unpriced::Images));
        let mut rate = vector_rate();
        rate.images_as_input = true;
        assert!(rate.amount(&vector_usage(), true).is_ok());
    }

    #[test]
    fn 预留是保守上界() {
        let rate = vector_rate();
        // 全部输入按最贵的 3 元算：100,000 × 3 + 4,096 × 8
        assert_eq!(rate.reserve(100_000, Some(4_096)), Some(100_000 * 3_000_000 + 4_096 * 8_000_000));
        assert_eq!(rate.reserve(100, None), None, "a non-zero output price without an output limit has no upper bound");
        let mut free = rate.clone();
        free.output = 0;
        assert_eq!(free.reserve(100, None), Some(100 * 3_000_000));
    }

    #[test]
    fn 极大的数字报告溢出而不是算出错误金额() {
        let mut rate = vector_rate();
        rate.input = u64::MAX;
        let usage = Usage { input_tokens: u64::MAX, cache_read_reported: Some(true), ..Usage::default() };
        assert_eq!(rate.amount(&usage, false), Err(Unpriced::Overflow));
        // 一百亿 Token、每百万一百万元：仍在范围内，结果精确
        rate.input = 1_000_000_000_000;
        let usage = Usage { input_tokens: 10_000_000_000, cache_read_reported: Some(true), ..Usage::default() };
        assert_eq!(rate.amount(&usage, false).unwrap().0, 10_000_000_000i128 * 1_000_000_000_000);
    }

    #[test]
    fn 金额文字的进位与币种精度() {
        assert_eq!(format_units(UNITS / 200, "CNY"), "0.01", "half a cent rounds up");
        assert_eq!(format_units(UNITS / 400, "CNY"), "0.00");
        assert_eq!(format_units(1_500 * UNITS, "JPY"), "1500");
        assert_eq!(format_units(-UNITS / 4, "USD"), "-0.25");
        assert_eq!(format_exact(190_000_000_001), "0.190000000001");
        assert_eq!(parse_micros("12.5"), Some(12_500_000));
        assert_eq!(parse_micros("0.000001"), Some(1));
        assert_eq!(parse_micros("0.0000001"), None);
        assert_eq!(parse_micros("-1"), None);
        assert_eq!(micros_text(12_500_000), "12.5");
        assert_eq!(micros_text(3_000_000), "3.0");
    }
}
