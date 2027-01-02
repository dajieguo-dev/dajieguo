//! 中转站 / 模型服务余额查询：用推理 API Key 按常见协议依次探测，命中第一个能解析出额度数据的接口即返回。
//!
//! 只按协议字段匹配（不按站点域名特判），兼容：
//! - 通用 `/usage` 与 `/user/balance`（`balance` / `remaining` / `quota.remaining` / `data.*`，`unit` 或 `currency`）
//! - DeepSeek `balance_infos`、Moonshot `available_balance`、SiliconFlow `/user/info`
//! - OpenRouter `/api/v1/key`（`limit_remaining` / `limit` / `usage`）
//! - `dashboard/balance`（`availableUsd`）
//! - One API / New API 账单对：`subscription.hard_limit_usd`（美元总额度）与 `usage.total_usage`（美分）

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use djg_core::ProviderConfig;
use serde_json::Value;

use crate::config::ConfigStore;
use crate::llm_http::{Http, error_message, with_headers};

/// 单次请求超时；候选接口逐个回退，避免整体卡死。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
/// One API 系无限额 Key 常把 `hard_limit_usd` 设为 1e8 之类的占位值，不拿它算剩余余额。
const UNLIMITED_PLACEHOLDER_LIMIT: f64 = 1_000_000.0;

/// 一次余额/用量查询的结果。金额均已换算到 `unit` 对应的币种单位。
#[derive(Clone, Debug, PartialEq)]
pub struct RelayBalance {
    /// 剩余余额；协议只给累计用量时为空。
    pub remaining: Option<f64>,
    /// 总额度（若协议给出且非无限占位）。
    pub total: Option<f64>,
    /// 已用额度（若协议给出）。
    pub used: Option<f64>,
    /// 币种或单位代码，如 `USD`、`CNY`。
    pub unit: String,
    /// 今日实际扣费（协议提供时）。
    pub today_cost: Option<f64>,
    /// 套餐/钱包名称（协议提供时）。
    pub plan_name: Option<String>,
    /// 补充说明（如赠送/充值构成、无限额占位说明、密钥状态异常）。
    pub note: Option<String>,
    /// 命中接口的路径（不含域名与查询参数），用于界面标明数据来源。
    pub source_path: String,
    /// 本次命中的查询位置；后续刷新带上它只打已验证的接口，不再全量探测。
    pub source_hint: Option<BalanceHint>,
}

/// 已验证可用的余额查询位置（不透明句柄，调用方缓存后原样传回即可）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BalanceHint(HintKind);

#[derive(Clone, Debug, PartialEq, Eq)]
enum HintKind {
    Json { url: String, kind: JsonKind },
    Billing { sub_url: String, usage_url: String },
}

/// 余额查询/刷新错误：带限流标志与 Retry-After，供自适应刷新退避判断。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BalanceError {
    pub message: String,
    pub rate_limited: bool,
    pub retry_after_secs: Option<u64>,
}

impl BalanceError {
    fn plain(message: String) -> Self {
        Self { message, rate_limited: false, retry_after_secs: None }
    }
}

impl std::fmt::Display for BalanceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BalanceError {}

/// 空闲（近 1 小时无推理请求）时的刷新间隔：6 小时。
pub const IDLE_REFRESH_SECS: u64 = 6 * 3600;
/// 任何情况下自动刷新的最小间隔：10 分钟，避免高频推理时把余额接口刷爆。
pub const MIN_ACTIVE_REFRESH_SECS: u64 = 10 * 60;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequestActivity {
    pub last_10m: u32,
    pub last_1h: u32,
}

/// 按推理请求频率给出相邻两次余额刷新的间隔（秒）。
pub fn activity_interval_secs(a: RequestActivity) -> u64 {
    if a.last_10m >= 40 {
        10 * 60
    } else if a.last_10m >= 10 {
        20 * 60
    } else if a.last_10m >= 1 {
        30 * 60
    } else if a.last_1h >= 1 {
        2 * 3600
    } else {
        IDLE_REFRESH_SECS
    }
}

/// 连续限流（429）后的退避毫秒数：首次至少 30 分钟，逐级翻倍至封顶 6 小时，且不小于服务端 Retry-After。
pub fn rate_limit_backoff_ms(strikes: u32, retry_after_secs: Option<u64>) -> i64 {
    let base_secs: u64 = match strikes {
        0 => 15 * 60,
        1 => 30 * 60,
        2 => 60 * 60,
        3 => 2 * 3600,
        _ => 4 * 3600,
    };
    let cap = IDLE_REFRESH_SECS * 1000;
    let server = retry_after_secs.unwrap_or(0).saturating_mul(1000).min(IDLE_REFRESH_SECS * 1000);
    ((base_secs * 1000).max(server)).min(cap) as i64
}

/// 计算下一次刷新到期时间戳（毫秒）：上次完成时间 + 自适应间隔 + 稳定抖动，且不小于限流退避截止点。
pub fn next_refresh_due_ms(
    last_finished_ms: i64,
    activity: RequestActivity,
    consecutive_failures: u32,
    rate_limit_until_ms: Option<i64>,
    jitter_ms: i64,
) -> i64 {
    let mut interval_ms = (activity_interval_secs(activity) * 1000) as i64;
    if consecutive_failures > 0 {
        let shift = (consecutive_failures - 1).min(4);
        let fail_ms = (30i64 * 60 * 1000) << shift;
        let cap = (IDLE_REFRESH_SECS * 1000) as i64;
        interval_ms = interval_ms.max(fail_ms.min(cap));
    }
    let mut due = last_finished_ms.saturating_add(interval_ms).saturating_add(jitter_ms.clamp(0, 120_000));
    if let Some(rl) = rate_limit_until_ms {
        due = due.max(rl);
    }
    due
}

/// 按服务商 id 生成 0～60 秒稳定抖动，避免多个服务商同一秒齐发请求。
pub fn provider_jitter_ms(provider_id: &str) -> i64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in provider_id.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    (h % 60_001) as i64
}

/// 金额展示：常规保留 2～4 位小数，极小金额保留最多 6 位，去掉多余的尾零。
pub fn format_amount(value: f64, unit: &str) -> String {
    let abs = value.abs();
    let prec = if value != 0.0 && abs < 0.01 { 6 } else { 4 };
    let mut num = format!("{abs:.prec$}");
    while let Some((_, frac)) = num.split_once('.')
        && frac.len() > 2
        && num.ends_with('0')
    {
        num.pop();
    }
    let sign = if value < 0.0 { "-" } else { "" };
    match unit.trim() {
        "USD" | "$" | "" => format!("{sign}${num}"),
        "CNY" | "RMB" => format!("{sign}¥{num}"),
        other => format!("{sign}{num} {other}"),
    }
}

/// 查询服务商余额（自带按当前代理配置构建的 HTTP 客户端，会记入透明监控）。
pub async fn fetch_provider_balance(
    config: Arc<ConfigStore>,
    provider: &ProviderConfig,
) -> Result<RelayBalance, String> {
    fetch_provider_balance_with_hint(config, provider, None).await.map_err(|e| e.message)
}

/// 带已知命中位置与限流详情的查询：优先只打 `hint` 指向的已验证接口（通常仅 1 个请求）；
/// 若该接口失效（404 等）才回退全量探测；遇到 429 限流或命中接口 401 立即中止并返回退避信息。
pub async fn fetch_provider_balance_with_hint(
    config: Arc<ConfigStore>,
    provider: &ProviderConfig,
    hint: Option<&BalanceHint>,
) -> Result<RelayBalance, BalanceError> {
    let http = Http::new(config);
    fetch_with_hint(&http, provider, hint).await
}

pub(crate) async fn fetch_with_hint(
    http: &Http,
    provider: &ProviderConfig,
    hint: Option<&BalanceHint>,
) -> Result<RelayBalance, BalanceError> {
    let (client, _) = http.prepare(provider).map_err(|e| BalanceError::plain(e.to_string()))?;
    if let Some(hint) = hint {
        let fast_steps = [hint.to_step()];
        let mut fast_diag = Diag::default();
        if let Some(found) = run_steps(http, &client, provider, &fast_steps, &mut fast_diag, true).await? {
            return Ok(found);
        }
        // 命中接口对当前 Key 报鉴权失败时，直接报错，不再打一串候选接口。
        if let Some(e) = fast_diag.auth_stop_error() {
            return Err(e);
        }
    }

    let steps = candidate_steps(&provider.base_url).map_err(BalanceError::plain)?;
    let mut diag = Diag::default();
    if let Some(found) = run_steps(http, &client, provider, &steps, &mut diag, false).await? {
        return Ok(found);
    }
    Err(diag.into_error())
}

async fn run_steps(
    http: &Http,
    client: &reqwest::Client,
    provider: &ProviderConfig,
    steps: &[Step],
    diag: &mut Diag,
    stop_on_auth: bool,
) -> Result<Option<RelayBalance>, BalanceError> {
    for step in steps {
        match step {
            Step::Json { url, kind, path } => {
                let before_auth = diag.auth_error.is_some();
                let Some(v) = get_json(http, client, provider, url, path, diag).await? else {
                    if stop_on_auth && !before_auth && diag.auth_error.is_some() {
                        return Err(diag.clone().into_error());
                    }
                    continue;
                };
                if !code_ok(&v) {
                    continue;
                }
                if let Some(mut found) = parse_json_step(&v, *kind) {
                    if found.source_path.is_empty() {
                        found.source_path = path.clone();
                    }
                    found.source_hint = Some(step.to_hint());
                    return Ok(Some(found));
                }
            }
            Step::Billing { sub_url, usage_url, sub_path } => {
                let before_auth = diag.auth_error.is_some();
                let Some(sub) = get_json(http, client, provider, sub_url, sub_path, diag).await? else {
                    if stop_on_auth && !before_auth && diag.auth_error.is_some() {
                        return Err(diag.clone().into_error());
                    }
                    continue;
                };
                let Some(hard_limit) = sub.get("hard_limit_usd").and_then(as_num) else { continue };
                let placeholder = hard_limit >= UNLIMITED_PLACEHOLDER_LIMIT;
                let used_json = get_json(http, client, provider, usage_url, &usage_path(sub_path), diag).await?;
                let used_usd = used_json.as_ref().and_then(|u| {
                    u.get("total_usage_usd")
                        .and_then(as_num)
                        .or_else(|| u.get("total_usage").and_then(as_num).map(|n| n / 100.0))
                });
                let mut notes: Vec<String> = Vec::new();
                if placeholder {
                    notes.push(
                        ::djg_l10n::t!("额度上限为无限占位值，仅显示累计用量，剩余余额请到控制台查看").to_string(),
                    );
                } else if used_usd.is_none() {
                    notes.push(::djg_l10n::t!("未获取到账单用量，无法计算剩余额度").to_string());
                }
                return Ok(Some(RelayBalance {
                    remaining: if placeholder { None } else { used_usd.map(|u| hard_limit - u) },
                    total: if placeholder { None } else { Some(hard_limit) },
                    used: used_usd,
                    unit: "USD".to_string(),
                    today_cost: None,
                    plan_name: None,
                    note: join_notes(&notes),
                    source_path: sub_path.clone(),
                    source_hint: Some(step.to_hint()),
                }));
            }
        }
    }
    Ok(None)
}

fn usage_path(sub_path: &str) -> String {
    sub_path.strip_suffix("/subscription").map(|p| format!("{p}/usage")).unwrap_or_else(|| sub_path.to_string())
}

fn join_notes(notes: &[String]) -> Option<String> {
    if notes.is_empty() { None } else { Some(notes.join(" · ")) }
}

#[derive(Clone, Default)]
struct Diag {
    auth_error: Option<(u16, String)>,
    non_404_status: Option<u16>,
    rate_limited: bool,
    retry_after_secs: Option<u64>,
}

impl Diag {
    fn record_http_error(&mut self, status: u16, body: &[u8], retry_after_secs: Option<u64>) {
        if status == 429 {
            self.rate_limited = true;
            self.retry_after_secs = retry_after_secs;
        }
        if status != 404 && self.non_404_status.is_none() {
            self.non_404_status = Some(status);
        }
        if status == 401 || status == 403 {
            let msg = error_message(&String::from_utf8_lossy(body));
            let msg: String = msg.chars().take(120).collect();
            self.auth_error.get_or_insert((status, msg));
        }
    }

    fn into_error(self) -> BalanceError {
        BalanceError {
            message: self.clone().into_message(),
            rate_limited: self.rate_limited,
            retry_after_secs: self.retry_after_secs,
        }
    }

    fn auth_stop_error(self) -> Option<BalanceError> {
        if self.auth_error.is_some() { Some(self.into_error()) } else { None }
    }

    fn into_message(self) -> String {
        if self.rate_limited {
            ::djg_l10n::t!("服务商限流（HTTP 429），已停止连续查询并稍后自动退避重试").to_string()
        } else if let Some((code, msg)) = self.auth_error {
            if msg.is_empty() {
                ::djg_l10n::t!(
                    "服务商未开放推理 Key 查余额（HTTP {code}）。部分站点需在控制台生成 Access Token 才能查余额，或到官网控制台查看。";
                    code: code
                )
            } else {
                ::djg_l10n::t!(
                    "服务商拒绝了部分余额接口（HTTP {code}：{msg}）。部分站点需在控制台生成 Access Token 才能查余额，或到官网控制台查看。";
                    code: code, msg: msg
                )
            }
        } else if let Some(status) = self.non_404_status {
            ::djg_l10n::t!(
                "常见余额查询接口未返回可用数据（部分接口返回 HTTP {status}）。该站可能不支持用推理 Key 查余额，可到官网控制台查看。";
                status: status
            )
        } else {
            ::djg_l10n::t!(
                "未匹配到该服务商支持的余额查询协议（已尝试 /usage、/user/balance、/users/me/balance、/user/info、billing 等常见接口）。该站可能不支持用推理 Key 查余额，可到官网控制台查看。"
            )
            .to_string()
        }
    }
}

enum Step {
    Json { url: String, kind: JsonKind, path: String },
    Billing { sub_url: String, usage_url: String, sub_path: String },
}

impl Step {
    fn to_hint(&self) -> BalanceHint {
        match self {
            Step::Json { url, kind, .. } => BalanceHint(HintKind::Json { url: url.clone(), kind: *kind }),
            Step::Billing { sub_url, usage_url, .. } => {
                BalanceHint(HintKind::Billing { sub_url: sub_url.clone(), usage_url: usage_url.clone() })
            }
        }
    }
}

impl BalanceHint {
    fn to_step(&self) -> Step {
        match &self.0 {
            HintKind::Json { url, kind } => {
                let path = reqwest::Url::parse(url).map(|u| u.path().to_string()).unwrap_or_else(|_| url.clone());
                Step::Json { url: url.clone(), kind: *kind, path }
            }
            HintKind::Billing { sub_url, usage_url } => {
                let sub_path =
                    reqwest::Url::parse(sub_url).map(|u| u.path().to_string()).unwrap_or_else(|_| sub_url.clone());
                Step::Billing { sub_url: sub_url.clone(), usage_url: usage_url.clone(), sub_path }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JsonKind {
    GenericUsage,
    GenericBalance,
    Moonshot,
    SiliconFlow,
    OpenRouterKey,
    DashboardBalance,
}

fn candidate_steps(base_url: &str) -> Result<Vec<Step>, String> {
    let mut u =
        reqwest::Url::parse(base_url.trim()).map_err(|_| ::djg_l10n::t!("服务地址不是有效的 URL").to_string())?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return Err(::djg_l10n::t!("服务地址不是有效的 HTTP 地址").to_string());
    }
    u.set_query(None);
    u.set_fragment(None);
    let origin = u.origin().ascii_serialization();
    let path = u.path().trim_end_matches('/');
    let base = if path.is_empty() { origin.clone() } else { format!("{origin}{path}") };
    let no_v1_root = base.strip_suffix("/v1").unwrap_or(&base).to_string();
    let v1_root = if base.ends_with("/v1") { base.clone() } else { format!("{base}/v1") };

    let mut out: Vec<Step> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_json = |url: String, kind: JsonKind| {
        if seen.insert(url.clone()) {
            let path = reqwest::Url::parse(&url).map(|u| u.path().to_string()).unwrap_or_default();
            out.push(Step::Json { url, kind, path });
        }
    };

    push_json(format!("{v1_root}/usage"), JsonKind::GenericUsage);
    push_json(format!("{base}/usage"), JsonKind::GenericUsage);
    push_json(format!("{origin}/v1/usage"), JsonKind::GenericUsage);
    push_json(format!("{v1_root}/user/balance"), JsonKind::GenericBalance);
    push_json(format!("{no_v1_root}/user/balance"), JsonKind::GenericBalance);
    push_json(format!("{origin}/user/balance"), JsonKind::GenericBalance);
    push_json(format!("{v1_root}/users/me/balance"), JsonKind::Moonshot);
    push_json(format!("{v1_root}/user/info"), JsonKind::SiliconFlow);
    push_json(format!("{v1_root}/key"), JsonKind::OpenRouterKey);
    push_json(format!("{origin}/api/v1/key"), JsonKind::OpenRouterKey);
    push_json(format!("{v1_root}/dashboard/balance"), JsonKind::DashboardBalance);
    drop(push_json);

    let mut push_billing = |root: &str| {
        let sub_url = format!("{root}/dashboard/billing/subscription");
        if seen.insert(sub_url.clone()) {
            let sub_path = reqwest::Url::parse(&sub_url).map(|u| u.path().to_string()).unwrap_or_default();
            let usage_url = format!("{root}/dashboard/billing/usage");
            out.push(Step::Billing { sub_url, usage_url, sub_path });
        }
    };
    push_billing(&v1_root);
    push_billing(&no_v1_root);
    push_billing(&origin);
    drop(push_billing);
    Ok(out)
}

/// 返回 Ok(None) 表示该接口未命中（404 / 非 JSON / HTML 回退页）；429 限流与网络层失败返回 Err（立即终止回退，不再连打候选）。
async fn get_json(
    http: &Http,
    client: &reqwest::Client,
    provider: &ProviderConfig,
    url: &str,
    path: &str,
    diag: &mut Diag,
) -> Result<Option<Value>, BalanceError> {
    let mut rb = client.get(url).timeout(REQUEST_TIMEOUT);
    if !provider.headers.keys().any(|k| k.eq_ignore_ascii_case("authorization"))
        && let Some(key) = provider.api_key.as_deref().filter(|k| !k.trim().is_empty())
    {
        rb = rb.bearer_auth(key);
    }
    let rb = with_headers(rb, provider);
    let label = format!("{} {path}", provider.name);
    let (resp, pending) =
        http.send_monitored(rb, provider, label).await.map_err(|e| BalanceError::plain(e.to_string()))?;
    let status = resp.status().as_u16();
    let retry_after = crate::llm_http::retry_after(&resp).map(|d| d.as_secs());
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            let e = crate::llm_http::map_send_error(e, provider);
            if let Some(p) = pending {
                p.finish_error(e.to_string());
            }
            return Err(BalanceError::plain(e.to_string()));
        }
    };
    if !(200..300).contains(&status) {
        diag.record_http_error(status, &bytes, retry_after);
        if let Some(p) = pending {
            p.finish_error_with_body(format!("HTTP {status}"), &bytes);
        }
        if status == 429 {
            return Err(diag.clone().into_error());
        }
        return Ok(None);
    }
    if let Some(p) = pending {
        p.finish_with_body(&bytes);
    }
    let Ok(text) = std::str::from_utf8(&bytes) else { return Ok(None) };
    if !text.trim_start().starts_with('{') {
        return Ok(None);
    }
    Ok(serde_json::from_str::<Value>(text).ok().filter(|v| v.is_object()))
}

fn code_ok(v: &Value) -> bool {
    match v.get("code") {
        None | Some(Value::Null) => true,
        Some(c) => as_num(c).is_some_and(|n| n == 0.0 || n == 200.0),
    }
}

fn as_num(v: &Value) -> Option<f64> {
    let n = if let Some(n) = v.as_f64() { n } else { v.as_str()?.trim().parse::<f64>().ok()? };
    n.is_finite().then_some(n)
}

fn norm_unit(raw: Option<&str>, default: &str) -> String {
    let s = raw.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(default);
    match s.to_ascii_uppercase().as_str() {
        "$" | "USD" => "USD".to_string(),
        "¥" | "RMB" | "CNY" => "CNY".to_string(),
        _ => s.to_string(),
    }
}

fn unit_in(o: &Value) -> Option<&str> {
    ["unit", "currency"].iter().find_map(|k| o.get(*k).and_then(Value::as_str))
}

fn find_unit(v: &Value, default: &str) -> String {
    let raw = unit_in(v).or_else(|| v.get("data").filter(|d| d.is_object()).and_then(unit_in));
    norm_unit(raw, default)
}

fn short_string(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() { None } else { Some(t.chars().take(80).collect()) }
}

fn parse_json_step(v: &Value, kind: JsonKind) -> Option<RelayBalance> {
    match kind {
        JsonKind::GenericUsage => parse_generic(v, false),
        JsonKind::GenericBalance => parse_generic(v, true).or_else(|| parse_deepseek(v)),
        JsonKind::Moonshot => parse_moonshot(v),
        JsonKind::SiliconFlow => parse_siliconflow(v),
        JsonKind::OpenRouterKey => parse_openrouter_key(v),
        JsonKind::DashboardBalance => parse_dashboard_balance(v),
    }
}

fn parse_generic(v: &Value, allow_bare_remaining: bool) -> Option<RelayBalance> {
    let data = v.get("data").filter(|d| d.is_object());
    let has_balance_context = |o: &Value| {
        ["unit", "currency", "planName", "plan_name", "quota", "balance", "isValid", "is_valid"]
            .iter()
            .any(|k| o.get(*k).is_some())
            || o.get("usage").and_then(|u| u.get("today")).is_some()
    };
    let mut remaining = None;
    let mut picked = None;
    for o in [Some(v), data].into_iter().flatten() {
        if (allow_bare_remaining || has_balance_context(o))
            && let Some(n) = o.get("remaining").and_then(as_num)
        {
            remaining = Some(n);
            picked = Some(o);
            break;
        }
        if let Some(n) = o.get("balance").and_then(as_num) {
            remaining = Some(n);
            picked = Some(o);
            break;
        }
        if let Some(n) = o.get("quota").and_then(|q| q.get("remaining")).and_then(as_num) {
            remaining = Some(n);
            picked = Some(o);
            break;
        }
    }
    let remaining = remaining?;
    let picked = picked.unwrap_or(v);
    let total = picked
        .get("total")
        .and_then(as_num)
        .or_else(|| picked.get("quota").and_then(|q| q.get("total")).and_then(as_num));
    let used = picked
        .get("used")
        .and_then(as_num)
        .or_else(|| picked.get("quota").and_then(|q| q.get("used")).and_then(as_num));
    let today_cost = v
        .pointer("/usage/today/actual_cost")
        .and_then(as_num)
        .or_else(|| data.and_then(|d| d.pointer("/usage/today/actual_cost")).and_then(as_num));
    let plan_name = ["planName", "plan_name"]
        .iter()
        .find_map(|k| picked.get(*k).and_then(Value::as_str).or_else(|| v.get(*k).and_then(Value::as_str)))
        .and_then(short_string);
    let invalid = [v, picked].iter().any(|o| {
        o.get("isValid") == Some(&Value::Bool(false))
            || o.get("is_active") == Some(&Value::Bool(false))
            || o.get("is_valid") == Some(&Value::Bool(false))
    });
    Some(RelayBalance {
        remaining: Some(remaining),
        total: total.filter(|t| t.is_finite()),
        used: used.filter(|u| u.is_finite()),
        unit: find_unit(v, "USD"),
        today_cost,
        plan_name,
        note: if invalid {
            Some(::djg_l10n::t!("该密钥当前处于无效或停用状态").to_string())
        } else {
            None
        },
        source_path: String::new(),
        source_hint: None,
    })
}

fn parse_deepseek(v: &Value) -> Option<RelayBalance> {
    let infos = v.get("balance_infos").and_then(Value::as_array)?;
    let first = infos.iter().find(|b| b.get("total_balance").and_then(as_num).is_some())?;
    let total_balance = first.get("total_balance").and_then(as_num)?;
    let unit = norm_unit(first.get("currency").and_then(Value::as_str), "USD");
    let mut notes = Vec::new();
    if let Some(g) = first.get("granted_balance").and_then(as_num) {
        notes.push(::djg_l10n::t!("赠送 {amount}"; amount: format_amount(g, &unit)));
    }
    if let Some(t) = first.get("topped_up_balance").and_then(as_num) {
        notes.push(::djg_l10n::t!("充值 {amount}"; amount: format_amount(t, &unit)));
    }
    if infos.len() > 1 {
        for extra in &infos[1..] {
            if let Some(b) = extra.get("total_balance").and_then(as_num) {
                let u = norm_unit(extra.get("currency").and_then(Value::as_str), "USD");
                notes.push(::djg_l10n::t!("另有 {amount}"; amount: format_amount(b, &u)));
            }
        }
    }
    if v.get("is_available") == Some(&Value::Bool(false)) {
        notes.push(::djg_l10n::t!("当前余额不可用").to_string());
    }
    Some(RelayBalance {
        remaining: Some(total_balance),
        total: None,
        used: None,
        unit,
        today_cost: None,
        plan_name: None,
        note: join_notes(&notes),
        source_path: String::new(),
        source_hint: None,
    })
}

fn parse_moonshot(v: &Value) -> Option<RelayBalance> {
    if v.get("status") == Some(&Value::Bool(false)) {
        return None;
    }
    let data = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let available = data.get("available_balance").and_then(as_num)?;
    let unit = find_unit(v, "CNY");
    let mut notes = Vec::new();
    if let Some(val) = data.get("voucher_balance").and_then(as_num) {
        notes.push(::djg_l10n::t!("代金券 {amount}"; amount: format_amount(val, &unit)));
    }
    if let Some(val) = data.get("cash_balance").and_then(as_num) {
        notes.push(::djg_l10n::t!("现金 {amount}"; amount: format_amount(val, &unit)));
    }
    Some(RelayBalance {
        remaining: Some(available),
        total: None,
        used: None,
        unit,
        today_cost: None,
        plan_name: None,
        note: join_notes(&notes),
        source_path: String::new(),
        source_hint: None,
    })
}

fn parse_siliconflow(v: &Value) -> Option<RelayBalance> {
    v.get("code")?;
    let data = v.get("data")?;
    let balance = data.get("balance").and_then(as_num)?;
    let unit = norm_unit(data.get("currency").and_then(Value::as_str), "CNY");
    Some(RelayBalance {
        remaining: Some(balance),
        total: None,
        used: None,
        unit,
        today_cost: None,
        plan_name: None,
        note: None,
        source_path: String::new(),
        source_hint: None,
    })
}

fn parse_openrouter_key(v: &Value) -> Option<RelayBalance> {
    let data = v.get("data")?;
    if data.get("limit").is_none() && data.get("limit_remaining").is_none() {
        return None;
    }
    let limit = data.get("limit").and_then(as_num);
    let limit_remaining = data.get("limit_remaining").and_then(as_num);
    let usage = data.get("usage").and_then(as_num);
    let remaining = limit_remaining.or_else(|| limit.zip(usage).map(|(l, u)| l - u));
    let mut notes = Vec::new();
    if remaining.is_none() && usage.is_some() {
        notes.push(::djg_l10n::t!("该 Key 未设单独额度上限，剩余余额请查看账户总余额").to_string());
    }
    if data.get("is_free_tier") == Some(&Value::Bool(true)) {
        notes.push(::djg_l10n::t!("免费档密钥").to_string());
    }
    Some(RelayBalance {
        remaining,
        total: limit,
        used: usage,
        unit: find_unit(v, "USD"),
        today_cost: None,
        plan_name: None,
        note: join_notes(&notes),
        source_path: String::new(),
        source_hint: None,
    })
}

fn parse_dashboard_balance(v: &Value) -> Option<RelayBalance> {
    let o = v.get("data").filter(|d| d.is_object()).unwrap_or(v);
    let available = ["availableUsd", "available_usd"].iter().find_map(|k| o.get(*k).and_then(as_num))?;
    let reserved = ["reservedUsd", "reserved_usd"].iter().find_map(|k| o.get(*k).and_then(as_num));
    let note = reserved.filter(|r| *r > 0.0).map(|r| ::djg_l10n::t!("预留 {amount}"; amount: format_amount(r, "USD")));
    Some(RelayBalance {
        remaining: Some(available),
        total: None,
        used: None,
        unit: find_unit(v, "USD"),
        today_cost: None,
        plan_name: None,
        note,
        source_path: String::new(),
        source_hint: None,
    })
}
