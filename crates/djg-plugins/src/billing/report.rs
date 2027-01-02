//! 账本的读取一侧：汇总、分组、分页明细、模型效率和对账导出。
//! 所有查询都只读本地数据库，不调用任何模型。

use std::collections::BTreeMap;

use chrono::{Local, TimeZone as _, Utc};
use djg_core::Usage;
use djg_core::billing::RequestPurpose;
use rusqlite::types::Value;

use super::money::{ModelRate, format_exact, format_units};
use crate::workbench::Workbench;

/// 查询条件；每一项都可以不填。时间是请求发起的 UTC 毫秒，左闭右开。
#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub from_ms: Option<i64>,
    pub to_ms: Option<i64>,
    pub project_id: Option<String>,
    pub provider_id: Option<String>,
    pub model_id: Option<String>,
    pub purpose: Option<RequestPurpose>,
    /// `manual` 或 `scheduled`。
    pub origin: Option<String>,
    pub task_id: Option<String>,
    pub run_id: Option<String>,
    pub root_session_id: Option<String>,
    /// 只要还没结算、而且占着预算的请求（已预留、进行中、待核对；没有单价的不算）。
    pub open_only: bool,
}

const WHERE: &str = "(?1 IS NULL OR r.started_at >= ?1) AND (?2 IS NULL OR r.started_at < ?2) \
    AND (?3 IS NULL OR r.project_id = ?3) AND (?4 IS NULL OR r.provider_id = ?4) AND (?5 IS NULL OR r.model_id = ?5) \
    AND (?6 IS NULL OR r.purpose = ?6) AND (?7 IS NULL OR r.origin = ?7) AND (?8 IS NULL OR r.task_id = ?8) \
    AND (?9 IS NULL OR r.run_id = ?9) AND (?10 IS NULL OR r.root_session_id = ?10)";

/// 完整的筛选条件。「只看未结算」直接写成字面量，这样查询能用上只覆盖这几种状态的部分索引。
fn where_sql(f: &Filter) -> String {
    if f.open_only {
        format!("{WHERE} AND r.state IN ('reserved', 'dispatched', 'uncertain') AND r.currency IS NOT NULL")
    } else {
        WHERE.to_owned()
    }
}

fn bind(f: &Filter) -> Vec<Value> {
    fn text(v: &Option<String>) -> Value {
        v.clone().map_or(Value::Null, Value::Text)
    }
    vec![
        f.from_ms.map_or(Value::Null, Value::Integer),
        f.to_ms.map_or(Value::Null, Value::Integer),
        text(&f.project_id),
        text(&f.provider_id),
        text(&f.model_id),
        f.purpose.map_or(Value::Null, |p| Value::Text(p.as_str().into())),
        text(&f.origin),
        text(&f.task_id),
        text(&f.run_id),
        text(&f.root_session_id),
    ]
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    /// 各币种已结算的金额分子。
    pub amounts: BTreeMap<String, i128>,
    /// 各币种仍占着预留的金额（进行中、待核对）。
    pub held: BTreeMap<String, i128>,
    /// 各币种缓存带来的净节省。
    pub saved: BTreeMap<String, i128>,
    pub requests: u32,
    pub settled: u32,
    pub uncertain: u32,
    pub in_flight: u32,
    pub released: u32,
    /// 没有单价、带图片未覆盖、服务商没报用量等原因算不出金额的请求数。
    pub unpriced: u32,
    /// 缓存命中情况缺失而按普通输入价估算的请求数。
    pub estimated: u32,
    pub input_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
}

impl Totals {
    pub fn merge(&mut self, other: &Totals) {
        for (map, from) in
            [(&mut self.amounts, &other.amounts), (&mut self.held, &other.held), (&mut self.saved, &other.saved)]
        {
            for (currency, units) in from {
                *map.entry(currency.clone()).or_default() += units;
            }
        }
        self.requests += other.requests;
        self.settled += other.settled;
        self.uncertain += other.uncertain;
        self.in_flight += other.in_flight;
        self.released += other.released;
        self.unpriced += other.unpriced;
        self.estimated += other.estimated;
        self.input_tokens += other.input_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.output_tokens += other.output_tokens;
    }

    /// 「已计 ¥8.68，另 3 次未计价」这样的文字；没有任何金额时只说明请求数。
    pub fn summary(&self) -> String {
        let amounts = self
            .amounts
            .iter()
            .map(|(currency, units)| format!("{currency} {}", format_units(*units, currency)))
            .collect::<Vec<_>>()
            .join(" · ");
        let mut text = if amounts.is_empty() { ::djg_l10n::t!("暂无金额").to_owned() } else { amounts };
        if self.unpriced > 0 {
            text.push_str(&::djg_l10n::t!("；另 {n} 次未计价"; n: self.unpriced));
        }
        if self.uncertain > 0 {
            text.push_str(&::djg_l10n::t!("；{n} 次待核对"; n: self.uncertain));
        }
        if self.in_flight > 0 {
            text.push_str(&::djg_l10n::t!("；{n} 次进行中"; n: self.in_flight));
        }
        if self.estimated > 0 {
            text.push_str(&::djg_l10n::t!("；{n} 次含估算"; n: self.estimated));
        }
        text
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Breakdown {
    Project,
    Model,
    Provider,
    Purpose,
    Day,
    Task,
    Run,
    Origin,
}

impl Breakdown {
    fn expr(self) -> &'static str {
        match self {
            Self::Project => "COALESCE(r.project_id, '')",
            Self::Model => "r.provider_id || char(31) || r.model_id",
            Self::Provider => "r.provider_id",
            Self::Purpose => "r.purpose",
            Self::Day => "strftime('%Y-%m-%d', r.started_at / 1000, 'unixepoch', 'localtime')",
            Self::Task => "COALESCE(r.task_id, '')",
            Self::Run => "COALESCE(r.run_id, '')",
            Self::Origin => "r.origin",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub key: String,
    pub totals: Totals,
}

fn fold(totals: &mut Totals, row: &AggRow) {
    totals.requests += row.count;
    totals.input_tokens += row.input;
    totals.cache_read_tokens += row.cache_read;
    totals.cache_write_tokens += row.cache_write;
    totals.output_tokens += row.output;
    match row.state.as_str() {
        "settled" => {
            totals.settled += row.count;
            if row.currency.is_empty() || row.priced_without_amount > 0 || row.unpriced > 0 {
                totals.unpriced += row.priced_without_amount + row.unpriced;
            }
            if !row.currency.is_empty() {
                *totals.amounts.entry(row.currency.clone()).or_default() += row.amount;
                *totals.saved.entry(row.currency.clone()).or_default() += row.saving;
            }
            totals.estimated += row.estimated;
        }
        "released" => totals.released += row.count,
        "uncertain" => {
            if row.currency.is_empty() {
                // 没有单价的请求不占任何预算，没有什么可核对的，只算作未计价。
                totals.unpriced += row.count;
            } else {
                totals.uncertain += row.count;
                *totals.held.entry(row.currency.clone()).or_default() += row.reserved;
            }
        }
        _ => {
            totals.in_flight += row.count;
            if !row.currency.is_empty() {
                *totals.held.entry(row.currency.clone()).or_default() += row.reserved;
            }
        }
    }
}

struct AggRow {
    key: String,
    state: String,
    currency: String,
    count: u32,
    amount: i128,
    reserved: i128,
    saving: i128,
    /// 已定价（有价目版本）但结算时算不出金额的请求数。
    priced_without_amount: u32,
    /// 根本没有价目版本的请求数。
    unpriced: u32,
    estimated: u32,
    input: u64,
    cache_read: u64,
    cache_write: u64,
    output: u64,
}

impl Workbench {
    /// 旧版账本不能区分未发出的请求和发出后被拒的请求，因此省略整轮精确统计。
    pub fn run_request_counts(&self, run_id: &str) -> Result<Option<djg_core::billing::RunRequestCounts>, String> {
        self.read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FILTER (WHERE dispatch_state IS NULL), \
                 COUNT(*) FILTER (WHERE dispatch_state IN ('sent', 'failed')), \
                 COUNT(*) FILTER (WHERE dispatch_state IN ('sent', 'failed') AND attempt > 1), \
                 COUNT(*) FILTER (WHERE dispatch_state = 'failed') FROM model_requests WHERE run_id = ?1",
                [run_id],
                |row| {
                    let unknown = row.get::<_, i64>(0)?;
                    let counts = djg_core::billing::RunRequestCounts {
                        dispatched: row.get::<_, i64>(1)? as u64,
                        retried: row.get::<_, i64>(2)? as u64,
                        failed: row.get::<_, i64>(3)? as u64,
                    };
                    Ok((unknown == 0).then_some(counts))
                },
            )
        })
    }

    fn aggregate(&self, f: &Filter, key: &str) -> Result<Vec<AggRow>, String> {
        let sql = format!(
            "SELECT {key}, r.state, COALESCE(r.currency, ''), COUNT(*), \
                    COALESCE(SUM(r.amount), 0), COALESCE(SUM(r.reserved), 0), \
                    COALESCE(SUM(CASE WHEN r.amount IS NOT NULL THEN \
                        COALESCE(r.cache_read_tokens, 0) * (p.input - p.cache_read) \
                        + COALESCE(r.cache_write_tokens, 0) * (p.input - p.cache_write) ELSE 0 END), 0), \
                    SUM(CASE WHEN r.price_id IS NOT NULL AND r.amount IS NULL AND r.state = 'settled' THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN r.price_id IS NULL THEN 1 ELSE 0 END), \
                    SUM(CASE WHEN r.anomaly = 'cache_unreported' THEN 1 ELSE 0 END), \
                    COALESCE(SUM(r.input_tokens), 0), COALESCE(SUM(r.cache_read_tokens), 0), \
                    COALESCE(SUM(r.cache_write_tokens), 0), COALESCE(SUM(r.output_tokens), 0) \
             FROM model_requests r LEFT JOIN price_versions p ON p.price_id = r.price_id \
             WHERE {cond} GROUP BY 1, 2, 3",
            cond = where_sql(f)
        );
        self.read(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(rusqlite::params_from_iter(bind(f)), |row| {
                Ok(AggRow {
                    key: row.get(0)?,
                    state: row.get(1)?,
                    currency: row.get(2)?,
                    count: row.get(3)?,
                    amount: i128::from(row.get::<_, i64>(4)?),
                    reserved: i128::from(row.get::<_, i64>(5)?),
                    saving: i128::from(row.get::<_, i64>(6)?),
                    priced_without_amount: row.get(7)?,
                    unpriced: row.get(8)?,
                    estimated: row.get(9)?,
                    input: row.get::<_, i64>(10)? as u64,
                    cache_read: row.get::<_, i64>(11)? as u64,
                    cache_write: row.get::<_, i64>(12)? as u64,
                    output: row.get::<_, i64>(13)? as u64,
                })
            })?
            .collect()
        })
    }

    pub fn totals(&self, f: &Filter) -> Result<Totals, String> {
        let mut totals = Totals::default();
        for row in self.aggregate(f, "''")? {
            fold(&mut totals, &row);
        }
        Ok(totals)
    }

    /// 按某个维度分组，金额最大的在前（多币种时按分子相加，只用于排序）。
    pub fn breakdown(&self, f: &Filter, by: Breakdown) -> Result<Vec<Group>, String> {
        let mut groups: BTreeMap<String, Totals> = BTreeMap::new();
        for row in self.aggregate(f, by.expr())? {
            fold(groups.entry(row.key.clone()).or_default(), &row);
        }
        let mut list: Vec<Group> = groups.into_iter().map(|(key, totals)| Group { key, totals }).collect();
        if by == Breakdown::Day {
            list.sort_by(|a, b| b.key.cmp(&a.key));
        } else {
            list.sort_by_key(|g| std::cmp::Reverse(g.totals.amounts.values().sum::<i128>()));
        }
        Ok(list)
    }
}

/// 明细里的一行。
#[derive(Clone, Debug, PartialEq)]
pub struct RequestRow {
    pub request_id: String,
    pub started_at: i64,
    pub state: String,
    pub purpose: String,
    pub attempt: u32,
    pub provider_id: String,
    pub model_id: String,
    pub project_id: Option<String>,
    pub project_name: Option<String>,
    pub session_id: Option<String>,
    pub root_session_id: Option<String>,
    pub run_id: Option<String>,
    pub task_id: Option<String>,
    pub currency: Option<String>,
    pub amount: Option<i128>,
    pub reserved: Option<i128>,
    pub usage: Usage,
    pub has_usage: bool,
    pub price_version: Option<i64>,
    pub price: Option<ModelRate>,
    pub anomaly: Option<String>,
}

pub fn request_state_label(state: &str) -> &'static str {
    match state {
        "reserved" => ::djg_l10n::t!("已预留"),
        "dispatched" => ::djg_l10n::t!("进行中"),
        "settled" => ::djg_l10n::t!("已结算"),
        "uncertain" => ::djg_l10n::t!("待核对"),
        "released" => ::djg_l10n::t!("未产生费用"),
        _ => ::djg_l10n::t!("未知"),
    }
}

/// 误差原因的说明。
pub fn anomaly_label(code: &str) -> &'static str {
    match code {
        "incomplete" => ::djg_l10n::t!("响应不完整，金额是已收到部分的下限"),
        "no_usage" => ::djg_l10n::t!("响应中断且没有用量，保留预留待核对"),
        "usage_missing" => ::djg_l10n::t!("服务商没有返回用量"),
        "cache_unreported" => ::djg_l10n::t!("缓存命中未报告，全部输入按普通价估算"),
        "cache_exceeds_input" => ::djg_l10n::t!("缓存读写超过总输入，用量自相矛盾"),
        "uncovered_images" => ::djg_l10n::t!("带图片的请求没有声明计价方式"),
        "overflow" => ::djg_l10n::t!("数字过大，无法计算"),
        "owner_exited" => ::djg_l10n::t!("发出请求的进程已退出，结果未知"),
        "never_dispatched" => ::djg_l10n::t!("进程退出时尚未发出"),
        "reconciled" => ::djg_l10n::t!("已由用户核对"),
        "token_budget" => ::djg_l10n::t!("Token 预算不足，未发出"),
        "auth" | "rate_limit" | "context_overflow" | "bad_request" | "config" | "budget" => {
            ::djg_l10n::t!("服务商拒绝或未能发出，没有产生费用")
        }
        _ => ::djg_l10n::t!("其他"),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    pub rows: Vec<RequestRow>,
    /// 下一页的起点；`None` 表示到头了。
    pub next: Option<(i64, String)>,
}

const ROW_SELECT: &str = "SELECT r.request_id, r.started_at, r.state, r.purpose, r.attempt, r.provider_id, r.model_id, \
        r.project_id, pr.name, r.session_id, r.root_session_id, r.run_id, r.task_id, r.currency, r.amount, r.reserved, \
        r.input_tokens, r.cache_read_tokens, r.cache_write_tokens, r.output_tokens, r.reasoning_tokens, r.cache_reported, \
        r.price_id, p.provider_id, p.model_id, p.currency, p.input, p.cache_read, p.cache_write, p.output, \
        p.images_as_input, p.confirmed_on, r.anomaly \
    FROM model_requests r LEFT JOIN price_versions p ON p.price_id = r.price_id \
    LEFT JOIN projects pr ON pr.project_id = r.project_id";

fn read_request(row: &rusqlite::Row<'_>) -> rusqlite::Result<RequestRow> {
    let input: Option<i64> = row.get(16)?;
    let price = match row.get::<_, Option<String>>(23)? {
        Some(provider_id) => Some(ModelRate {
            provider_id,
            model_id: row.get(24)?,
            currency: row.get(25)?,
            input: row.get::<_, i64>(26)? as u64,
            cache_read: row.get::<_, i64>(27)? as u64,
            cache_write: row.get::<_, i64>(28)? as u64,
            output: row.get::<_, i64>(29)? as u64,
            images_as_input: row.get(30)?,
            confirmed_on: row.get(31)?,
        }),
        None => None,
    };
    Ok(RequestRow {
        request_id: row.get(0)?,
        started_at: row.get(1)?,
        state: row.get(2)?,
        purpose: row.get(3)?,
        attempt: row.get(4)?,
        provider_id: row.get(5)?,
        model_id: row.get(6)?,
        project_id: row.get(7)?,
        project_name: row.get(8)?,
        session_id: row.get(9)?,
        root_session_id: row.get(10)?,
        run_id: row.get(11)?,
        task_id: row.get(12)?,
        currency: row.get(13)?,
        amount: row.get::<_, Option<i64>>(14)?.map(i128::from),
        reserved: row.get::<_, Option<i64>>(15)?.map(i128::from),
        has_usage: input.is_some(),
        usage: Usage {
            input_tokens: input.unwrap_or(0) as u64,
            cache_read_tokens: row.get::<_, Option<i64>>(17)?.unwrap_or(0) as u64,
            cache_write_tokens: row.get::<_, Option<i64>>(18)?.unwrap_or(0) as u64,
            output_tokens: row.get::<_, Option<i64>>(19)?.unwrap_or(0) as u64,
            reasoning_tokens: row.get::<_, Option<i64>>(20)?.unwrap_or(0) as u64,
            cache_read_reported: row.get(21)?,
        },
        price_version: row.get(22)?,
        price,
        anomaly: row.get(32)?,
    })
}

impl Workbench {
    /// 按时间倒序分页读明细。`after` 是上一页最后一行的 `(started_at, request_id)`。
    pub fn requests(&self, f: &Filter, after: Option<(i64, String)>, limit: usize) -> Result<Page, String> {
        let sql = format!(
            "{ROW_SELECT} WHERE {cond} AND (?11 IS NULL OR (r.started_at, r.request_id) < (?11, ?12)) \
             ORDER BY r.started_at DESC, r.request_id DESC LIMIT ?13",
            cond = where_sql(f)
        );
        let mut params = bind(f);
        params.push(after.as_ref().map_or(Value::Null, |a| Value::Integer(a.0)));
        params.push(after.as_ref().map_or(Value::Null, |a| Value::Text(a.1.clone())));
        params.push(Value::Integer(limit as i64 + 1));
        let mut rows = self.read(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(rusqlite::params_from_iter(params), read_request)?.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        let next = (rows.len() > limit).then(|| {
            rows.truncate(limit);
            rows.last().map(|r| (r.started_at, r.request_id.clone()))
        });
        Ok(Page { rows, next: next.flatten() })
    }

    /// 一次多模型比较发出的全部请求（每个候选一行），按发起时间正序。
    pub fn comparison_requests(&self, comparison_id: &str) -> Result<Vec<RequestRow>, String> {
        self.read(|conn| {
            let mut stmt =
                conn.prepare(&format!("{ROW_SELECT} WHERE r.comparison_id = ?1 ORDER BY r.started_at, r.request_id"))?;
            stmt.query_map([comparison_id], read_request)?.collect()
        })
    }

    /// 一次运行的全部请求（含子任务、重试、标题与压缩），按发起时间正序。
    pub fn run_requests(&self, run_id: &str) -> Result<Vec<RequestRow>, String> {
        self.read(|conn| {
            let mut stmt =
                conn.prepare(&format!("{ROW_SELECT} WHERE r.run_id = ?1 ORDER BY r.started_at, r.request_id"))?;
            stmt.query_map([run_id], read_request)?.collect()
        })
    }
}

fn cell(value: &str) -> String {
    let dangerous = value.trim_start().starts_with(['=', '+', '-', '@']) || value.starts_with(['\t', '\r', '\n']);
    let prefix = if dangerous { "'" } else { "" };
    format!("\"{prefix}{}\"", value.replace('"', "\"\""))
}

/// 对账用的 CSV：每个请求一行，最后按币种给合计行。引号和换行正确转义，开头是公式符号的单元格加前缀，
/// 默认只含项目别名，不含路径。
pub fn export_csv(rows: &[RequestRow]) -> String {
    let mut out = String::from(
        "local_date,utc_time,request_id,provider,model,purpose,state,input_tokens,cache_read_tokens,cache_write_tokens,\
         output_tokens,reasoning_tokens,currency,amount,amount_units,price_version,anomaly,project,run_id,attempt\r\n",
    );
    let mut totals: BTreeMap<String, i128> = BTreeMap::new();
    for row in rows {
        let at = Utc.timestamp_millis_opt(row.started_at).single().unwrap_or_default();
        let local = at.with_timezone(&Local);
        let (amount, units) = match (row.amount, row.currency.as_deref()) {
            (Some(units), Some(currency)) if row.state == "settled" => {
                *totals.entry(currency.to_owned()).or_default() += units;
                (format_exact(units), units.to_string())
            }
            _ => (String::new(), String::new()),
        };
        let usage = row.has_usage.then_some(row.usage);
        let tokens = |f: fn(&Usage) -> u64| usage.as_ref().map(|u| f(u).to_string()).unwrap_or_default();
        let fields = [
            local.format("%Y-%m-%d").to_string(),
            at.to_rfc3339(),
            cell(&row.request_id),
            cell(&row.provider_id),
            cell(&row.model_id),
            cell(&row.purpose),
            cell(&row.state),
            tokens(|u| u.input_tokens),
            tokens(|u| u.cache_read_tokens),
            tokens(|u| u.cache_write_tokens),
            tokens(|u| u.output_tokens),
            tokens(|u| u.reasoning_tokens),
            row.currency.as_deref().map(cell).unwrap_or_default(),
            amount,
            units,
            row.price_version.map(|v| v.to_string()).unwrap_or_default(),
            row.anomaly.as_deref().map(cell).unwrap_or_default(),
            row.project_name.as_deref().map(cell).unwrap_or_default(),
            row.run_id.as_deref().map(cell).unwrap_or_default(),
            row.attempt.to_string(),
        ];
        out.push_str(&fields.join(","));
        out.push_str("\r\n");
    }
    for (currency, units) in totals {
        let mut fields = vec![String::new(); 20];
        fields[2] = cell("TOTAL");
        fields[12] = cell(&currency);
        fields[13] = format_units(units, &currency);
        fields[14] = units.to_string();
        out.push_str(&fields.join(","));
        out.push_str("\r\n");
    }
    out
}

/// 同一个任务模板、同一个项目里，不同模型的完成情况与单次成功的成本。
#[derive(Clone, Debug, PartialEq)]
pub struct Efficiency {
    pub task_id: String,
    pub project_id: Option<String>,
    /// 单一模型；一次运行里用了多个模型就归入「混用」，这里为 `None`。
    pub model: Option<(String, String)>,
    pub runs: u32,
    pub successes: u32,
    pub median_ms: Option<i64>,
    pub cost: BTreeMap<String, i128>,
    /// 其中有金额可算的运行数；覆盖率低就不排名。
    pub priced_runs: u32,
}

impl Efficiency {
    pub const MIN_SAMPLES: u32 = 3;

    pub fn success_rate(&self) -> f32 {
        if self.runs == 0 { 0.0 } else { self.successes as f32 / self.runs as f32 }
    }

    /// 样本够多、覆盖率够高才排名；零成功没有「每次成功的成本」。
    pub fn rankable(&self) -> bool {
        self.model.is_some()
            && self.runs >= Self::MIN_SAMPLES
            && self.successes > 0
            && self.priced_runs * 10 >= self.runs * 8
    }

    /// 全部尝试的费用除以最终成功的次数。
    pub fn cost_per_success(&self, currency: &str) -> Option<i128> {
        let cost = *self.cost.get(currency)?;
        (self.successes > 0).then(|| cost / i128::from(self.successes))
    }
}

impl Workbench {
    pub fn efficiency(&self, f: &Filter) -> Result<Vec<Efficiency>, String> {
        #[derive(Default)]
        struct RunAgg {
            task: String,
            project: Option<String>,
            done: bool,
            duration: Option<i64>,
            models: std::collections::BTreeSet<(String, String)>,
            cost: BTreeMap<String, i128>,
            requests: u32,
            priced: u32,
        }
        /// 一次运行里的一笔请求。
        struct Row {
            run_id: String,
            task: String,
            project: Option<String>,
            status: String,
            duration: Option<i64>,
            provider: String,
            model: String,
            currency: Option<String>,
            amount: Option<i64>,
            priced: bool,
        }
        let from = f.from_ms;
        let to = f.to_ms;
        let rows: Vec<Row> =
            self.read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT r.run_id, r.task_id, r.project_id, r.status, \
                            CASE WHEN r.finished_at IS NOT NULL THEN r.finished_at - r.started_at END, \
                            q.provider_id, q.model_id, q.currency, q.amount, q.price_id IS NOT NULL AND q.amount IS NOT NULL \
                     FROM runs r JOIN model_requests q ON q.run_id = r.run_id \
                     WHERE r.task_id IS NOT NULL AND r.status IN ('done', 'failed') \
                       AND (?1 IS NULL OR r.started_at >= ?1) AND (?2 IS NULL OR r.started_at < ?2) \
                       AND q.state <> 'released'",
                )?;
                stmt.query_map(rusqlite::params![from, to], |row| {
                    Ok(Row {
                        run_id: row.get(0)?,
                        task: row.get(1)?,
                        project: row.get(2)?,
                        status: row.get(3)?,
                        duration: row.get(4)?,
                        provider: row.get(5)?,
                        model: row.get(6)?,
                        currency: row.get(7)?,
                        amount: row.get(8)?,
                        priced: row.get(9)?,
                    })
                })?
                .collect()
            })?;
        let mut runs: BTreeMap<String, RunAgg> = BTreeMap::new();
        for Row { run_id, task, project, status, duration, provider, model, currency, amount, priced } in rows {
            let agg = runs.entry(run_id).or_default();
            agg.task = task;
            agg.project = project;
            agg.done = status == "done";
            agg.duration = duration;
            agg.models.insert((provider, model));
            agg.requests += 1;
            if priced {
                agg.priced += 1;
            }
            if let (Some(currency), Some(amount)) = (currency, amount) {
                *agg.cost.entry(currency).or_default() += i128::from(amount);
            }
        }
        // (任务, 项目, 模型) → 汇总
        type Key = (String, Option<String>, Option<(String, String)>);
        let mut table: BTreeMap<Key, (Efficiency, Vec<i64>)> = BTreeMap::new();
        for agg in runs.into_values() {
            let model = (agg.models.len() == 1).then(|| agg.models.iter().next().cloned()).flatten();
            let entry = table.entry((agg.task.clone(), agg.project.clone(), model.clone())).or_insert_with(|| {
                (
                    Efficiency {
                        task_id: agg.task.clone(),
                        project_id: agg.project.clone(),
                        model,
                        runs: 0,
                        successes: 0,
                        median_ms: None,
                        cost: BTreeMap::new(),
                        priced_runs: 0,
                    },
                    Vec::new(),
                )
            });
            entry.0.runs += 1;
            entry.0.successes += u32::from(agg.done);
            if agg.requests > 0 && agg.priced == agg.requests {
                entry.0.priced_runs += 1;
            }
            for (currency, units) in agg.cost {
                *entry.0.cost.entry(currency).or_default() += units;
            }
            entry.1.extend(agg.duration);
        }
        Ok(table
            .into_values()
            .map(|(mut eff, mut durations)| {
                durations.sort_unstable();
                eff.median_ms = (!durations.is_empty()).then(|| durations[durations.len() / 2]);
                eff
            })
            .collect())
    }

    /// 统计概览：LLM 调用次数、Token 用量、总耗时/平均耗时、P95 延迟、首 Token 耗时（TTFT）与平均生成速度。
    pub fn telemetry(&self, f: &Filter) -> Result<Telemetry, String> {
        let sql = format!(
            "SELECT r.state, \
                    COALESCE(r.input_tokens, 0), COALESCE(r.output_tokens, 0), \
                    COALESCE(r.cache_read_tokens, 0), COALESCE(r.cache_write_tokens, 0), \
                    COALESCE(r.reasoning_tokens, 0), \
                    COALESCE(r.duration_ms, CASE WHEN r.settled_at IS NOT NULL AND r.settled_at >= r.started_at \
                        THEN r.settled_at - r.started_at END), \
                    r.ttft_ms, r.gen_ms \
             FROM model_requests r \
             WHERE {cond}",
            cond = where_sql(f)
        );
        struct TelemetryRow {
            state: String,
            input: u64,
            output: u64,
            cache_read: u64,
            cache_write: u64,
            reasoning: u64,
            dur: Option<u64>,
            ttft: Option<u64>,
            gen_ms: Option<u64>,
        }
        let rows: Vec<TelemetryRow> = self.read(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(rusqlite::params_from_iter(bind(f)), |row| {
                Ok(TelemetryRow {
                    state: row.get(0)?,
                    input: row.get::<_, i64>(1)?.max(0) as u64,
                    output: row.get::<_, i64>(2)?.max(0) as u64,
                    cache_read: row.get::<_, i64>(3)?.max(0) as u64,
                    cache_write: row.get::<_, i64>(4)?.max(0) as u64,
                    reasoning: row.get::<_, i64>(5)?.max(0) as u64,
                    dur: row.get::<_, Option<i64>>(6)?.filter(|v| *v >= 0).map(|v| v as u64),
                    ttft: row.get::<_, Option<i64>>(7)?.filter(|v| *v >= 0).map(|v| v as u64),
                    gen_ms: row.get::<_, Option<i64>>(8)?.filter(|v| *v >= 0).map(|v| v as u64),
                })
            })?
            .collect()
        })?;

        let mut out = Telemetry::default();
        let mut durations: Vec<u64> = Vec::new();
        let mut ttfts: Vec<u64> = Vec::new();
        let mut gen_ms_sum: u64 = 0;
        let mut gen_tokens_sum: u64 = 0;

        for TelemetryRow { state, input, output, cache_read, cache_write, reasoning, dur, ttft, gen_ms } in rows {
            if state == "released" {
                out.released += 1;
                continue;
            }
            out.requests += 1;
            if state == "settled" {
                out.settled += 1;
            }
            out.input_tokens += input;
            out.output_tokens += output;
            out.cache_read_tokens += cache_read;
            out.cache_write_tokens += cache_write;
            out.reasoning_tokens += reasoning;
            if let Some(d) = dur {
                out.total_duration_ms += d;
                out.duration_samples += 1;
                durations.push(d);
            }
            if let Some(t) = ttft {
                out.ttft_sum_ms += t;
                out.ttft_samples += 1;
                ttfts.push(t);
            }
            if let Some(g) = gen_ms
                && g > 0
                && output > 0
            {
                gen_ms_sum += g;
                gen_tokens_sum += output;
            }
        }
        out.p95_duration_ms = percentile(&mut durations, 95);
        out.p95_ttft_ms = percentile(&mut ttfts, 95);
        out.gen_ms_sum = gen_ms_sum;
        out.gen_output_tokens = gen_tokens_sum;
        Ok(out)
    }

    /// 统计筛选范围内提示词缓存命中下降的各归因次数（按次数降序）。
    pub fn cache_miss_breakdown(&self, f: &Filter) -> Result<Vec<(String, u32)>, String> {
        let sql = format!(
            "SELECT r.cache_miss_reason FROM model_requests r \
             WHERE {cond} AND r.cache_miss_reason IS NOT NULL AND r.cache_miss_reason != ''",
            cond = where_sql(f)
        );
        let rows: Vec<String> = self.read(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(rusqlite::params_from_iter(bind(f)), |row| row.get::<_, String>(0))?.collect()
        })?;
        let mut counts: BTreeMap<String, u32> = BTreeMap::new();
        for joined in rows {
            for reason in joined.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                *counts.entry(reason.to_owned()).or_insert(0) += 1;
            }
        }
        let mut list: Vec<(String, u32)> = counts.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        Ok(list)
    }

    /// 按小时或按天聚合趋势数据（只统计真正发出的请求，不含 `released`）。
    pub fn telemetry_trend(&self, f: &Filter, bucket: TrendBucket) -> Result<Vec<TrendPoint>, String> {
        let fmt = match bucket {
            TrendBucket::Hour => "strftime('%Y-%m-%d %H', r.started_at / 1000, 'unixepoch', 'localtime')",
            TrendBucket::Day => "strftime('%Y-%m-%d', r.started_at / 1000, 'unixepoch', 'localtime')",
        };
        let dur_expr = "COALESCE(r.duration_ms, CASE WHEN r.settled_at IS NOT NULL AND r.settled_at >= r.started_at \
                        THEN r.settled_at - r.started_at END)";
        let sql = format!(
            "SELECT {fmt}, COUNT(*), \
                    COALESCE(SUM(r.input_tokens), 0), COALESCE(SUM(r.output_tokens), 0), \
                    COALESCE(SUM({dur_expr}), 0), COUNT({dur_expr}), \
                    COALESCE(SUM(r.ttft_ms), 0), COUNT(r.ttft_ms) \
             FROM model_requests r \
             WHERE {cond} AND r.state != 'released' \
             GROUP BY 1 ORDER BY 1 ASC",
            cond = where_sql(f)
        );
        self.read(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(rusqlite::params_from_iter(bind(f)), |row| {
                Ok(TrendPoint {
                    bucket: row.get(0)?,
                    requests: row.get(1)?,
                    input_tokens: row.get::<_, i64>(2)?.max(0) as u64,
                    output_tokens: row.get::<_, i64>(3)?.max(0) as u64,
                    total_duration_ms: row.get::<_, i64>(4)?.max(0) as u64,
                    duration_samples: row.get(5)?,
                    ttft_sum_ms: row.get::<_, i64>(6)?.max(0) as u64,
                    ttft_samples: row.get(7)?,
                })
            })?
            .collect()
        })
    }

    /// 按模型分组的统计排行（按总 Token 降序，取前 `limit` 个）。
    pub fn telemetry_by_model(&self, f: &Filter, limit: usize) -> Result<Vec<ModelTelemetry>, String> {
        let dur_expr = "COALESCE(r.duration_ms, CASE WHEN r.settled_at IS NOT NULL AND r.settled_at >= r.started_at \
                        THEN r.settled_at - r.started_at END)";
        let sql = format!(
            "SELECT r.provider_id, r.model_id, COUNT(*), \
                    COALESCE(SUM(r.input_tokens), 0), COALESCE(SUM(r.output_tokens), 0), \
                    COALESCE(SUM({dur_expr}), 0), COUNT({dur_expr}), \
                    COALESCE(SUM(r.ttft_ms), 0), COUNT(r.ttft_ms), \
                    COALESCE(SUM(CASE WHEN r.gen_ms > 0 AND r.output_tokens > 0 THEN r.gen_ms ELSE 0 END), 0), \
                    COALESCE(SUM(CASE WHEN r.gen_ms > 0 AND r.output_tokens > 0 THEN r.output_tokens ELSE 0 END), 0) \
             FROM model_requests r \
             WHERE {cond} AND r.state != 'released' \
             GROUP BY 1, 2 \
             ORDER BY (COALESCE(SUM(r.input_tokens), 0) + COALESCE(SUM(r.output_tokens), 0)) DESC, COUNT(*) DESC \
             LIMIT ?11",
            cond = where_sql(f)
        );
        let mut params = bind(f);
        params.push(Value::Integer(limit as i64));
        self.read(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            stmt.query_map(rusqlite::params_from_iter(params), |row| {
                Ok(ModelTelemetry {
                    provider_id: row.get(0)?,
                    model_id: row.get(1)?,
                    requests: row.get(2)?,
                    input_tokens: row.get::<_, i64>(3)?.max(0) as u64,
                    output_tokens: row.get::<_, i64>(4)?.max(0) as u64,
                    total_duration_ms: row.get::<_, i64>(5)?.max(0) as u64,
                    duration_samples: row.get(6)?,
                    ttft_sum_ms: row.get::<_, i64>(7)?.max(0) as u64,
                    ttft_samples: row.get(8)?,
                    gen_ms_sum: row.get::<_, i64>(9)?.max(0) as u64,
                    gen_output_tokens: row.get::<_, i64>(10)?.max(0) as u64,
                })
            })?
            .collect()
        })
    }
}

/// 百分位数（如 P95）；空样本返回 `None`。
fn percentile(values: &mut [u64], pct: usize) -> Option<u64> {
    if values.is_empty() {
        return None;
    }
    values.sort_unstable();
    let idx = ((values.len() - 1) * pct).div_ceil(100);
    values.get(idx).copied()
}

/// 工作台统计概览。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Telemetry {
    /// 有效 LLM 调用次数（不含未发出的 `released`）。
    pub requests: u32,
    pub settled: u32,
    pub released: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_duration_ms: u64,
    pub duration_samples: u32,
    pub p95_duration_ms: Option<u64>,
    pub ttft_sum_ms: u64,
    pub ttft_samples: u32,
    pub p95_ttft_ms: Option<u64>,
    pub gen_ms_sum: u64,
    pub gen_output_tokens: u64,
}

impl Telemetry {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn avg_duration_ms(&self) -> Option<u64> {
        (self.duration_samples > 0).then(|| self.total_duration_ms / u64::from(self.duration_samples))
    }

    pub fn avg_ttft_ms(&self) -> Option<u64> {
        (self.ttft_samples > 0).then(|| self.ttft_sum_ms / u64::from(self.ttft_samples))
    }

    pub fn avg_tps(&self) -> Option<f32> {
        (self.gen_ms_sum > 0 && self.gen_output_tokens > 0)
            .then_some(self.gen_output_tokens as f32 * 1000. / self.gen_ms_sum as f32)
    }

    pub fn cache_hit_ratio(&self) -> Option<f32> {
        (self.input_tokens > 0 && self.cache_read_tokens > 0)
            .then(|| (self.cache_read_tokens as f32 / self.input_tokens as f32).min(1.))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrendBucket {
    Hour,
    Day,
}

/// 趋势图里的单个时间桶。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrendPoint {
    /// 本地时间键：`YYYY-MM-DD HH`（按小时）或 `YYYY-MM-DD`（按天）。
    pub bucket: String,
    pub requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_duration_ms: u64,
    pub duration_samples: u32,
    pub ttft_sum_ms: u64,
    pub ttft_samples: u32,
}

impl TrendPoint {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn avg_duration_ms(&self) -> Option<u64> {
        (self.duration_samples > 0).then(|| self.total_duration_ms / u64::from(self.duration_samples))
    }

    pub fn avg_ttft_ms(&self) -> Option<u64> {
        (self.ttft_samples > 0).then(|| self.ttft_sum_ms / u64::from(self.ttft_samples))
    }
}

/// 按模型维度的统计排行条目。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelTelemetry {
    pub provider_id: String,
    pub model_id: String,
    pub requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_duration_ms: u64,
    pub duration_samples: u32,
    pub ttft_sum_ms: u64,
    pub ttft_samples: u32,
    pub gen_ms_sum: u64,
    pub gen_output_tokens: u64,
}

impl ModelTelemetry {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn avg_duration_ms(&self) -> Option<u64> {
        (self.duration_samples > 0).then(|| self.total_duration_ms / u64::from(self.duration_samples))
    }

    pub fn avg_ttft_ms(&self) -> Option<u64> {
        (self.ttft_samples > 0).then(|| self.ttft_sum_ms / u64::from(self.ttft_samples))
    }

    pub fn avg_tps(&self) -> Option<f32> {
        (self.gen_ms_sum > 0 && self.gen_output_tokens > 0)
            .then_some(self.gen_output_tokens as f32 * 1000. / self.gen_ms_sum as f32)
    }
}
