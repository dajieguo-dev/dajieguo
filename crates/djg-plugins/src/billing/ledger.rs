//! 账本的写入一侧：预留、派发、结算、释放，以及预算检查。
//!
//! 全部预算范围（全局、项目、自动化、会话、运行）在同一个 `BEGIN IMMEDIATE` 事务里按固定顺序检查，
//! 主程序、后台进程和命令行同时争最后一笔预算时，只会有一个预留成功。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use djg_core::Usage;
use djg_core::billing::{
    Grant, LedgerError, ModelRequestRecord, Money, Quote, RequestLedger, RequestPlan, RequestPurpose, RequestReceipt,
};
use djg_core::event::{Bus, HarnessEvent};
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};

use super::money::{ModelRate, Unpriced, format_units};
use super::{BillingSettings, Budget, BudgetMode, BudgetScope, Limit, window_of};
use crate::config::ConfigStore;
use crate::workbench::notify::Notification;
use crate::workbench::{Workbench, db, now_ms};

/// 收紧输出上限时至少要留出这么多输出，再少就不如不发。
const MIN_OUTPUT: u32 = 256;

pub struct BillingLedger {
    config: Arc<ConfigStore>,
    workbench: Arc<Workbench>,
    warned_unavailable: AtomicBool,
    /// 预算跨过阈值记了站内提醒之后，用它通知界面刷新（没接上就只记不通知）。
    bus: Option<Bus>,
    /// 自动模型价格库（可选；接了以后没有手动单价的模型按 models.dev 匹配高置信价格计价）。
    price_catalog: Option<Arc<crate::pricing::PriceCatalog>>,
}

impl BillingLedger {
    pub fn new(config: Arc<ConfigStore>, workbench: Arc<Workbench>) -> Self {
        if let Err(e) = workbench.recover_dead_owners() {
            log::warn!("恢复未结算的请求失败：{e}");
        }
        Self { config, workbench, warned_unavailable: AtomicBool::new(false), bus: None, price_catalog: None }
    }

    /// 接上引擎的事件总线：预算提醒记下来时通知界面。
    pub fn with_bus(mut self, bus: Bus) -> Self {
        self.bus = Some(bus);
        self
    }

    pub fn with_price_catalog(mut self, catalog: Arc<crate::pricing::PriceCatalog>) -> Self {
        self.price_catalog = Some(catalog);
        self
    }

    /// 当前对某个模型生效的单价：手动单价 > 手动价格匹配 > 高置信自动匹配。
    pub fn rate_for(&self, provider: &str, model: &str) -> Option<ModelRate> {
        let cfg = self.config.get();
        self.resolve_rate(&cfg.billing, provider, model)
    }

    fn resolve_rate(&self, settings: &BillingSettings, provider: &str, model: &str) -> Option<ModelRate> {
        if let Some(r) = settings.rate_for(provider, model) {
            return Some(r.clone());
        }
        let catalog = self.price_catalog.as_ref()?;
        if let Some(mapping) = settings.mapping_for(provider, model)
            && let Some(rate) = catalog.rate_by_source(&mapping.source, provider, model)
        {
            return Some(rate);
        }
        let base_url = self.config.provider_base_url(provider);
        catalog.rate_for(provider, &base_url, model)
    }

    pub fn workbench(&self) -> &Arc<Workbench> {
        &self.workbench
    }

    /// 每个预算当前周期已经用掉的金额，供设置与成本中心显示进度。
    pub fn budget_status(&self) -> Result<Vec<BudgetStatus>, String> {
        let cfg = self.config.get();
        let now = now_ms();
        let mut list = Vec::new();
        for budget in cfg.billing.all_budgets() {
            let scope = match budget.scope {
                BudgetScope::Global => Scope::Global,
                BudgetScope::Project => match budget.target.as_deref() {
                    Some(path) => Scope::Project(self.workbench.project_for(std::path::Path::new(path))?),
                    None => continue,
                },
                BudgetScope::Automation => match budget.target.clone() {
                    Some(id) => Scope::Automation(id),
                    None => continue,
                },
            };
            let check = budget_check(&budget, scope, now);
            let used = self.workbench.read(|conn| Ok(used(conn, &check)))??;
            list.push(BudgetStatus { window: check.window.map(|w| w.2).unwrap_or_default(), budget, used });
        }
        Ok(list)
    }

    /// 用户核对一笔「待核对」的请求：填入实际金额（分子），或确认没有产生费用。
    pub fn reconcile(&self, request_id: &str, amount: Option<i128>) -> Result<(), String> {
        let stored =
            amount.map(|a| i64::try_from(a).map_err(|_| ::djg_l10n::t!("金额太大。").to_owned())).transpose()?;
        self.workbench.write(|tx| {
            let changed = tx
                .execute(
                    "UPDATE model_requests SET state = 'settled', amount = ?2, settled_at = ?3, anomaly = 'reconciled' \
                     WHERE request_id = ?1 AND state = 'uncertain'",
                    params![request_id, stored.unwrap_or(0), now_ms()],
                )
                .map_err(db)?;
            if changed == 0 {
                return Err(::djg_l10n::t!("这笔请求已经不是待核对状态。").into());
            }
            Ok(())
        })
    }
}

/// 一个预算当前周期的使用情况。
#[derive(Clone, Debug, PartialEq)]
pub struct BudgetStatus {
    pub budget: Budget,
    /// 已占用的金额分子（已结算按实际，未结算按预留）。
    pub used: i128,
    /// 周期标识：日预算是日期，月预算是年月。
    pub window: String,
}

impl BudgetStatus {
    pub fn limit(&self) -> i128 {
        i128::from(self.budget.amount_micros) * 1_000_000
    }

    /// 已用比例（百分数，可以超过 100）。
    pub fn percent(&self) -> u32 {
        let limit = self.limit();
        if limit == 0 { 0 } else { u32::try_from(self.used * 100 / limit).unwrap_or(u32::MAX) }
    }
}

/// 一个需要检查的预算范围。
struct Check {
    id: String,
    name: String,
    scope: Scope,
    /// 周期起止（毫秒）与周期标识；会话和运行的上限没有周期。
    window: Option<(i64, i64, String)>,
    currency: String,
    limit: i128,
    stop: bool,
}

enum Scope {
    Global,
    Project(String),
    Automation(String),
    Session(String),
    Run(String),
}

fn limit_check(id: &str, name: String, limit: &Limit, scope: Scope) -> Check {
    Check {
        id: id.into(),
        name,
        scope,
        window: None,
        currency: limit.currency.clone(),
        limit: i128::from(limit.amount_micros) * 1_000_000,
        stop: limit.mode == BudgetMode::Stop,
    }
}

fn applicable(
    settings: &BillingSettings,
    record: &ModelRequestRecord,
    project: Option<&str>,
    workbench: &Workbench,
) -> Vec<Check> {
    let at = record.started_at.timestamp_millis();
    let mut checks = Vec::new();
    for budget in settings.all_budgets() {
        let scope = match budget.scope {
            BudgetScope::Global => Scope::Global,
            BudgetScope::Project => {
                let Some(target) = budget.target.as_deref() else { continue };
                match (workbench.project_for(std::path::Path::new(target)), project) {
                    (Ok(id), Some(mine)) if id == mine => Scope::Project(id),
                    _ => continue,
                }
            }
            BudgetScope::Automation => {
                let Some(target) = budget.target.as_deref() else { continue };
                if record.task_id.as_deref() == Some(target) || record.group_id.as_deref() == Some(target) {
                    Scope::Automation(target.to_owned())
                } else {
                    continue;
                }
            }
        };
        checks.push(budget_check(&budget, scope, at));
    }
    if let (Some(limit), Some(root)) = (&settings.session_limit, &record.root_session_id) {
        checks.push(limit_check(
            "session-limit",
            ::djg_l10n::t!("会话金额上限").into(),
            limit,
            Scope::Session(root.clone()),
        ));
    }
    if let (Some(limit), Some(run)) = (&settings.run_limit, record.run_id) {
        checks.push(limit_check(
            "run-limit",
            ::djg_l10n::t!("单次运行金额上限").into(),
            limit,
            Scope::Run(run.to_string()),
        ));
    }
    // 宿主为本次运行注册的金额上限：同样放进 `BEGIN IMMEDIATE` 事务内的统一预算检查，
    // 子任务请求的 `record.run_id` 归到根 `run_id`，因此并发子任务共享同一额度、超支原子拦截。
    if let Some(micros) = djg_core::task_spec::run_cost_limit_micros(record.root_session_id.as_deref()) {
        let scope = match record.run_id {
            Some(run) => Scope::Run(run.to_string()),
            None => match &record.root_session_id {
                Some(root) => Scope::Session(root.clone()),
                None => return checks,
            },
        };
        let id = match &scope {
            Scope::Run(run) => format!("task-run-cost:{run}"),
            _ => format!("task-run-cost:session:{}", record.root_session_id.as_deref().unwrap_or_default()),
        };
        checks.push(Check {
            id,
            name: ::djg_l10n::t!("单次运行金额上限").into(),
            scope,
            window: None,
            currency: task_cost_limit_currency(settings),
            limit: i128::from(micros) * 1_000_000,
            stop: true,
        });
    }
    checks
}

/// 单次金额上限的币种：依次取运行上限、会话上限、首条周期预算或首条单价的币种，缺省 CNY。
fn task_cost_limit_currency(settings: &BillingSettings) -> String {
    settings
        .run_limit
        .as_ref()
        .map(|l| l.currency.clone())
        .or_else(|| settings.session_limit.as_ref().map(|l| l.currency.clone()))
        .or_else(|| settings.budgets.first().map(|b| b.currency.clone()))
        .or_else(|| settings.prices.first().map(|p| p.currency.clone()))
        .unwrap_or_else(|| "CNY".into())
}

fn budget_check(budget: &Budget, scope: Scope, at: i64) -> Check {
    Check {
        id: budget.id.clone(),
        name: if budget.name.trim().is_empty() { budget.id.clone() } else { budget.name.clone() },
        scope,
        window: Some(window_of(budget.period, at, budget.utc)),
        currency: budget.currency.clone(),
        limit: i128::from(budget.amount_micros) * 1_000_000,
        stop: budget.mode == BudgetMode::Stop,
    }
}

/// 某个预算范围在周期内已经占用的金额分子：已结算的按实际，未结算的按预留，释放的不算。
/// 结算金额未知（服务商没报用量）的按预留算，宁可多占也不放过。
fn used(tx: &Connection, check: &Check) -> Result<i128, String> {
    let (start, end) = check.window.as_ref().map_or((i64::MIN, i64::MAX), |w| (w.0, w.1));
    let (project, task, group, root, run) = match &check.scope {
        Scope::Global => (None, None, None, None, None),
        Scope::Project(id) => (Some(id.as_str()), None, None, None, None),
        Scope::Automation(id) => (None, Some(id.as_str()), Some(id.as_str()), None, None),
        Scope::Session(id) => (None, None, None, Some(id.as_str()), None),
        Scope::Run(id) => (None, None, None, None, Some(id.as_str())),
    };
    tx.query_row(
        "SELECT COALESCE(SUM(CASE state \
                  WHEN 'settled' THEN COALESCE(amount, reserved, 0) \
                  WHEN 'released' THEN 0 \
                  ELSE MAX(COALESCE(amount, 0), COALESCE(reserved, 0)) END), 0) \
         FROM model_requests \
         WHERE currency = ?1 AND started_at >= ?2 AND started_at < ?3 \
           AND (?4 IS NULL OR project_id = ?4) \
           AND ((?5 IS NULL AND ?6 IS NULL) OR task_id = ?5 OR group_id = ?6) \
           AND (?7 IS NULL OR root_session_id = ?7) \
           AND (?8 IS NULL OR run_id = ?8)",
        params![check.currency, start, end, project, task, group, root, run],
        |row| row.get::<_, i64>(0),
    )
    .map(i128::from)
    .map_err(db)
}

/// 在剩余额度里收紧输出上限。返回新的输出上限和相应的预留。
fn shrink(rate: &ModelRate, input_tokens: u64, output_limit: u32, remaining: i128) -> Option<(u32, i128)> {
    let input = rate.reserve_input(input_tokens)?;
    if rate.output == 0 || input >= remaining {
        return None;
    }
    let allowed = (remaining - input) / i128::from(rate.output);
    let capped = u32::try_from(allowed.min(i128::from(output_limit))).ok()?;
    (capped >= MIN_OUTPUT.min(output_limit)).then(|| (capped, input + i128::from(capped) * i128::from(rate.output)))
}

/// 金额预算管着，却没法按这次请求的价格核算：没设单价、图片没声明计价方式，或者币种不同。
fn unpriced_reason(check: &Check, model_label: &str, no_rate: bool, not_covered: bool) -> String {
    if no_rate {
        ::djg_l10n::t!(
            "没有为「{model}」设置单价，无法在「{name}」金额预算内发送请求。请到「成本与效率」里设置单价（本地模型填 0），或把预算改成仅提醒。";
            model: model_label, name: check.name
        )
    } else if not_covered {
        ::djg_l10n::t!(
            "这次请求带图片，而「{model}」的单价没有声明图片的计价方式，无法在「{name}」金额预算内发送。";
            model: model_label, name: check.name
        )
    } else {
        ::djg_l10n::t!(
            "「{name}」预算使用 {currency}，与「{model}」单价的币种不同，无法折算，未发送请求。";
            name: check.name, currency: check.currency, model: model_label
        )
    }
}

/// 「停止」模式的预算对这次请求的裁决：预留放得下就放行；放不下先收紧输出上限，再不行就拒绝。
/// `begin`（真正预留）和 `quote`（事先估价）共用这一段，所以估价和实际发请求时的拒绝理由不会对不上。
fn screen_stop(
    check: &Check,
    rate: &ModelRate,
    estimated_input: u64,
    model_label: &str,
    spent: i128,
    reserve: &mut Option<i128>,
    output_cap: &mut Option<u32>,
) -> Result<(), LedgerError> {
    let Some(current) = *reserve else {
        return Err(LedgerError::Refused(::djg_l10n::t!(
            "无法确定「{model}」的最大输出长度，不能在「{name}」金额预算内保守预留。请在模型设置里填写最大输出长度。";
            model: model_label, name: check.name
        )));
    };
    let remaining = (check.limit - spent).max(0);
    if current > remaining {
        let shrunk = (*output_cap).and_then(|cap| shrink(rate, estimated_input, cap, remaining));
        let Some((cap, next)) = shrunk else {
            return Err(LedgerError::Refused(::djg_l10n::t!(
                "预计费用超出「{name}」预算（已占用 {used}，本次预留 {need}，上限 {limit} {currency}），未发送请求。";
                name: check.name,
                used: format_units(spent, &check.currency),
                need: format_units(current, &check.currency),
                limit: format_units(check.limit, &check.currency),
                currency: check.currency
            )));
        };
        *output_cap = Some(cap);
        *reserve = Some(next);
    }
    Ok(())
}

fn upsert_price(tx: &Transaction<'_>, rate: &ModelRate, at: i64) -> Result<i64, String> {
    tx.execute(
        "INSERT OR IGNORE INTO price_versions \
         (provider_id, model_id, currency, input, cache_read, cache_write, output, images_as_input, effective_from, confirmed_on) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            rate.provider_id,
            rate.model_id,
            rate.currency,
            rate.input as i64,
            rate.cache_read as i64,
            rate.cache_write as i64,
            rate.output as i64,
            rate.images_as_input,
            at,
            rate.confirmed_on
        ],
    )
    .map_err(db)?;
    tx.query_row(
        "SELECT price_id FROM price_versions WHERE provider_id = ?1 AND model_id = ?2 AND currency = ?3 \
         AND input = ?4 AND cache_read = ?5 AND cache_write = ?6 AND output = ?7 AND images_as_input = ?8",
        params![
            rate.provider_id,
            rate.model_id,
            rate.currency,
            rate.input as i64,
            rate.cache_read as i64,
            rate.cache_write as i64,
            rate.output as i64,
            rate.images_as_input
        ],
        |row| row.get(0),
    )
    .map_err(db)
}

/// 周期内第一次跨过某个阈值才返回 true。
fn first_crossing(
    tx: &Transaction<'_>,
    budget_id: &str,
    window: &str,
    threshold: i64,
    at: i64,
) -> Result<bool, String> {
    let changed = tx
        .execute(
            "INSERT OR IGNORE INTO budget_alerts (budget_id, window, threshold, at) VALUES (?1, ?2, ?3, ?4)",
            params![budget_id, window, threshold, at],
        )
        .map_err(db)?;
    Ok(changed == 1)
}

/// 预算首次跨过阈值时的站内提醒：只写预算名和用量，点开后回到触发它的那个会话。
fn budget_note(
    check: &Check,
    key: &str,
    threshold: i64,
    projected: i128,
    record: &ModelRequestRecord,
    project: Option<&str>,
) -> Notification {
    let mut note = Notification::new(
        format!("budget:{}:{key}:{threshold}", check.id),
        "budget",
        ::djg_l10n::t!("「{name}」预算已用到 {percent}%"; name: check.name, percent: threshold),
    );
    note.body = ::djg_l10n::t!(
        "{used} / {limit} {currency}";
        used: format_units(projected, &check.currency),
        limit: format_units(check.limit, &check.currency),
        currency: check.currency
    );
    note.reason_code = Some(threshold.to_string());
    note.project_id = project.map(str::to_owned);
    note.session_id = record.root_session_id.clone();
    note
}

impl RequestLedger for BillingLedger {
    fn run_request_counts(&self, run_id: &str) -> Option<djg_core::billing::RunRequestCounts> {
        self.workbench.run_request_counts(run_id).ok().flatten()
    }

    fn estimate_cost(&self, model: &djg_core::ModelRef, usage: &djg_core::Usage, has_images: bool) -> Option<Money> {
        let config = self.config.get();
        let rate = self.resolve_rate(&config.billing, &model.provider, &model.model)?;
        let (units, _) = rate.amount(usage, has_images).ok()?;
        Some(Money { units, currency: rate.currency.clone() })
    }

    fn record_cache_miss(&self, session_id: &str, reasons: &str) {
        if reasons.trim().is_empty() {
            return;
        }
        let result = self.workbench.write(|tx| {
            tx.execute(
                "UPDATE model_requests SET cache_miss_reason = ?2 \
                 WHERE request_id = ( \
                     SELECT request_id FROM model_requests \
                     WHERE session_id = ?1 AND purpose IN ('chat', 'child') \
                     ORDER BY started_at DESC LIMIT 1 \
                 )",
                params![session_id, reasons],
            )
            .map_err(db)?;
            Ok(())
        });
        if let Err(e) = result {
            log::warn!("记录缓存命中下降归因失败：{e}");
        }
    }

    fn begin(&self, plan: RequestPlan) -> Result<Grant, LedgerError> {
        let cfg = self.config.get();
        let settings = &cfg.billing;
        let record = &plan.record;
        let enforce = record.purpose != RequestPurpose::Test;
        let model_label = record.model.label();

        if let Err(e) = self.workbench.status() {
            // 受金额限制的请求不能在账本坏掉时继续；没有限制的照常发出，只提醒一次。
            let limited = self.limited_by_money(settings, enforce, record);
            let message = ::djg_l10n::t!("本地账本不可用：{e}"; e: e);
            if limited {
                return Err(LedgerError::Unavailable(message));
            }
            let first = !self.warned_unavailable.swap(true, Ordering::SeqCst);
            return Ok(Grant {
                receipt: Box::new(NoReceipt),
                max_output: None,
                notices: first
                    .then(|| ::djg_l10n::t!("本地账本不可用，这次请求不会被记账：{e}"; e: e))
                    .into_iter()
                    .collect(),
            });
        }

        let project = record.workspace.as_deref().and_then(|p| self.workbench.project_for(p).ok());
        let rate = self.resolve_rate(settings, &record.model.provider, &record.model.model);
        let covered = rate.as_ref().filter(|r| !plan.has_images || r.images_as_input);
        let checks =
            if enforce { applicable(settings, record, project.as_deref(), &self.workbench) } else { Vec::new() };
        let started = record.started_at.timestamp_millis();

        let limited = checks.iter().any(|c| c.stop);
        let outcome = self.workbench.write_tx(|tx| {
            let mut notices = Vec::new();
            let mut crossings: Vec<Notification> = Vec::new();
            let mut output_cap = plan.output_limit;
            let mut reserve = covered.and_then(|r| r.reserve(plan.estimated_input, output_cap));
            for check in &checks {
                let comparable = covered.is_some_and(|r| r.currency == check.currency);
                if !comparable {
                    if check.stop {
                        return Err(LedgerError::Refused(unpriced_reason(
                            check,
                            &model_label,
                            rate.is_none(),
                            covered.is_none(),
                        )));
                    }
                    if let Some((_, _, window)) = &check.window
                        && first_crossing(tx, &check.id, window, 0, started)?
                    {
                        notices.push(::djg_l10n::t!(
                            "「{name}」预算无法完整核算这次请求（缺少单价或币种不同），金额只含已计价的部分。";
                            name: check.name
                        ));
                    }
                    continue;
                }
                let rate = covered.expect("comparable implies priced");
                let spent = used(tx, check)?;
                if check.stop {
                    screen_stop(check, rate, plan.estimated_input, &model_label, spent, &mut reserve, &mut output_cap)?;
                }
                let projected = spent + reserve.unwrap_or(0);
                let window = check.window.as_ref().map_or_else(|| "total".to_owned(), |w| w.2.clone());
                let key = match &check.scope {
                    Scope::Session(id) | Scope::Run(id) => format!("{window}:{id}"),
                    _ => window,
                };
                for threshold in [80, 100] {
                    if check.limit > 0
                        && projected * 100 >= check.limit * i128::from(threshold)
                        && first_crossing(tx, &check.id, &key, threshold, started)?
                    {
                        notices.push(::djg_l10n::t!(
                            "「{name}」预算已用到 {percent}%（{used} / {limit} {currency}）。";
                            name: check.name,
                            percent: threshold,
                            used: format_units(projected, &check.currency),
                            limit: format_units(check.limit, &check.currency),
                            currency: check.currency
                        ));
                        crossings.push(budget_note(check, &key, threshold, projected, record, project.as_deref()));
                    }
                }
            }
            let price_id = covered.map(|r| upsert_price(tx, r, started)).transpose()?;
            tx.execute(
                "INSERT INTO model_requests \
                 (request_id, owner, state, purpose, attempt, provider_id, model_id, recipient, project_id, session_id, \
                  root_session_id, run_id, task_id, group_id, origin, started_at, price_id, currency, has_images, reserved, \
                  comparison_id, dispatch_state) \
                 VALUES (?1, ?2, 'reserved', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, \
                         ?20, 'pending')",
                params![
                    record.id,
                    self.workbench.owner().nonce(),
                    record.purpose.as_str(),
                    record.attempt,
                    record.model.provider,
                    record.model.model,
                    record.recipient,
                    project,
                    record.session_id,
                    record.root_session_id,
                    record.run_id.map(|id| id.to_string()),
                    record.task_id,
                    record.group_id,
                    if record.task_id.is_some() { "scheduled" } else { "manual" },
                    started,
                    price_id,
                    covered.map(|r| r.currency.clone()),
                    plan.has_images,
                    reserve.and_then(|n| i64::try_from(n).ok()),
                    record.comparison_id,
                ],
            )
            .map_err(db)?;
            let shrunk = (output_cap != plan.output_limit).then_some(output_cap).flatten();
            // 在同一个写事务中原子写入预算跨阈站内提醒，避免 budget_alerts 已提交但提醒丢失。
            let muted = &cfg.notifications.muted;
            let mut added_notes = false;
            for note in crossings {
                added_notes |=
                    crate::workbench::insert_notification_tx(tx, &note.silenced_by(muted)).map_err(LedgerError::Unavailable)?;
            }
            Ok((notices, shrunk, added_notes))
        });
        match outcome {
            Err(LedgerError::Unavailable(e)) if !limited => {
                // 没有金额限制的请求不因为账本写不进去而被拦下，只提醒一次。
                let first = !self.warned_unavailable.swap(true, Ordering::SeqCst);
                Ok(Grant {
                    receipt: Box::new(NoReceipt),
                    max_output: None,
                    notices: first
                        .then(|| ::djg_l10n::t!("本地账本写入失败，这次请求不会被记账：{e}"; e: e))
                        .into_iter()
                        .collect(),
                })
            }
            Err(e) => Err(e),
            Ok((notices, max_output, added_notes)) => {
                if added_notes && let Some(bus) = &self.bus {
                    bus.emit(HarnessEvent::NotesChanged);
                }
                Ok(Grant {
                    receipt: Box::new(Receipt { workbench: self.workbench.clone(), id: record.id.clone() }),
                    max_output,
                    notices,
                })
            }
        }
    }

    /// 事先估价：同一份计划，`begin` 会预留多少、会不会拒绝。只读，不登记请求、不预留、不写提醒
    /// （认一下这个工作区的项目编号除外，发请求时本来也要认）。拒绝的判断和 `begin` 共用同一段代码。
    fn quote(&self, plan: &RequestPlan) -> Quote {
        let cfg = self.config.get();
        let settings = &cfg.billing;
        let record = &plan.record;
        let enforce = record.purpose != RequestPurpose::Test;
        let model_label = record.model.label();
        let rate = self.resolve_rate(settings, &record.model.provider, &record.model.model);
        let covered = rate.as_ref().filter(|r| !plan.has_images || r.images_as_input);
        let money = |units: i128, currency: &str| Money { units, currency: currency.to_owned() };
        let mut quote = Quote::default();
        if let Some(r) = covered {
            quote.input = r.reserve_input(plan.estimated_input).map(|units| money(units, &r.currency));
            quote.at_most = r.reserve(plan.estimated_input, plan.output_limit).map(|units| money(units, &r.currency));
        }

        let limited = self.limited_by_money(settings, enforce, record);
        if let Err(e) = self.workbench.status() {
            quote.refused = limited.then(|| ::djg_l10n::t!("本地账本不可用：{e}"; e: e));
            return quote;
        }
        let project = record.workspace.as_deref().and_then(|p| self.workbench.project_for(p).ok());
        let checks =
            if enforce { applicable(settings, record, project.as_deref(), &self.workbench) } else { Vec::new() };
        let screened = self.workbench.read(|conn| {
            let mut output_cap = plan.output_limit;
            let mut reserve = covered.and_then(|r| r.reserve(plan.estimated_input, output_cap));
            for check in &checks {
                let comparable = covered.is_some_and(|r| r.currency == check.currency);
                if !comparable {
                    if check.stop {
                        let reason = unpriced_reason(check, &model_label, rate.is_none(), covered.is_none());
                        return Ok(Err(LedgerError::Refused(reason)));
                    }
                    continue;
                }
                let rate = covered.expect("comparable implies priced");
                let spent = match used(conn, check) {
                    Ok(spent) => spent,
                    Err(e) => return Ok(Err(LedgerError::Unavailable(e))),
                };
                if check.stop
                    && let Err(e) = screen_stop(
                        check,
                        rate,
                        plan.estimated_input,
                        &model_label,
                        spent,
                        &mut reserve,
                        &mut output_cap,
                    )
                {
                    return Ok(Err(e));
                }
            }
            Ok(Ok(reserve))
        });
        match screened {
            // 预算可能把输出上限收紧过，真正会预留的是收紧之后的那一笔
            Ok(Ok(reserve)) => {
                if let (Some(r), Some(units)) = (covered, reserve) {
                    quote.at_most = Some(money(units, &r.currency));
                }
            }
            Ok(Err(LedgerError::Refused(reason))) => quote.refused = Some(reason),
            // 账本读不出来：和 `begin` 一样，只有受金额限制的请求才因此被拦
            Ok(Err(LedgerError::Unavailable(e))) | Err(e) => {
                quote.refused = limited.then(|| ::djg_l10n::t!("本地账本不可用：{e}"; e: e));
            }
        }
        quote
    }
}

impl BillingLedger {
    /// `begin` 里「账本坏了」的那一段：受金额限制（有「停止」模式的预算或上限）的请求不能继续，其余照常。
    fn limited_by_money(&self, settings: &BillingSettings, enforce: bool, record: &ModelRequestRecord) -> bool {
        enforce
            && (settings.all_budgets().iter().any(|b| b.mode == BudgetMode::Stop)
                || settings.run_limit.as_ref().is_some_and(|l| l.mode == BudgetMode::Stop)
                || settings.session_limit.as_ref().is_some_and(|l| l.mode == BudgetMode::Stop)
                || djg_core::task_spec::run_cost_limit_micros(record.root_session_id.as_deref()).is_some())
    }
}

struct NoReceipt;

impl RequestReceipt for NoReceipt {
    fn dispatched(&self) -> Result<(), String> {
        Ok(())
    }
    fn release(&self, _: &str) {}
    fn finish(&self, _: Option<Usage>, _: bool) {}
}

struct Receipt {
    workbench: Arc<Workbench>,
    id: String,
}

struct Stored {
    state: String,
    has_images: bool,
    input: Option<i64>,
    output: Option<i64>,
    rate: Option<ModelRate>,
}

impl RequestReceipt for Receipt {
    fn dispatched(&self) -> Result<(), String> {
        self.workbench.write(|tx| {
            tx.execute(
                "UPDATE model_requests SET state = 'dispatched', dispatch_state = 'sent' \
                 WHERE request_id = ?1 AND state = 'reserved'",
                [&self.id],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    fn release(&self, reason: &str) {
        let result = self.workbench.write(|tx| {
            tx.execute(
                "UPDATE model_requests SET state = 'released', settled_at = ?2, anomaly = ?3, amount = 0 \
                 WHERE request_id = ?1 AND state IN ('reserved', 'dispatched')",
                params![self.id, now_ms(), reason],
            )
            .map_err(db)?;
            Ok(())
        });
        if let Err(e) = result {
            log::warn!("请求预留未能释放，已保留待核对：{e}");
        }
    }

    fn record_failure(&self) {
        let result = self.workbench.write(|tx| {
            tx.execute(
                "UPDATE model_requests SET dispatch_state = 'failed' WHERE request_id = ?1 AND dispatch_state = 'sent'",
                [&self.id],
            )
            .map_err(db)?;
            Ok(())
        });
        if let Err(e) = result {
            log::warn!("模型请求失败状态未能写入账本：{e}");
        }
    }

    fn record_timing(&self, timing: djg_core::billing::RequestTiming) {
        let result = self.workbench.write(|tx| {
            tx.execute(
                "UPDATE model_requests SET ttft_ms = ?2, gen_ms = ?3, duration_ms = ?4 WHERE request_id = ?1",
                params![
                    self.id,
                    timing.ttft_ms.map(|v| v as i64),
                    timing.gen_ms.map(|v| v as i64),
                    timing.duration_ms as i64,
                ],
            )
            .map_err(db)?;
            Ok(())
        });
        if let Err(e) = result {
            log::warn!("记录请求耗时失败：{e}");
        }
    }

    fn finish(&self, usage: Option<Usage>, complete: bool) {
        let result = self.workbench.write(|tx| {
            let stored: Option<Stored> = tx
                .query_row(
                    "SELECT r.state, r.has_images, r.input_tokens, r.output_tokens, \
                            p.provider_id, p.model_id, p.currency, p.input, p.cache_read, p.cache_write, p.output, \
                            p.images_as_input, p.confirmed_on \
                     FROM model_requests r LEFT JOIN price_versions p ON p.price_id = r.price_id \
                     WHERE r.request_id = ?1",
                    [&self.id],
                    |row| {
                        let rate = match row.get::<_, Option<String>>(4)? {
                            Some(provider_id) => Some(ModelRate {
                                provider_id,
                                model_id: row.get(5)?,
                                currency: row.get(6)?,
                                input: row.get::<_, i64>(7)? as u64,
                                cache_read: row.get::<_, i64>(8)? as u64,
                                cache_write: row.get::<_, i64>(9)? as u64,
                                output: row.get::<_, i64>(10)? as u64,
                                images_as_input: row.get(11)?,
                                confirmed_on: row.get(12)?,
                            }),
                            None => None,
                        };
                        Ok(Stored {
                            state: row.get(0)?,
                            has_images: row.get(1)?,
                            input: row.get(2)?,
                            output: row.get(3)?,
                            rate,
                        })
                    },
                )
                .optional()
                .map_err(db)?;
            let Some(stored) = stored else { return Ok(()) };
            if stored.state == "released" {
                return Ok(());
            }
            // 已经结算过的请求：只有更完整（用量不减少）的结果才能覆盖，重复上报同一用量没有任何效果。
            if stored.state == "settled" {
                let newer = complete
                    && usage.is_some_and(|u| {
                        stored.input.is_none_or(|n| u.input_tokens as i64 >= n)
                            && stored.output.is_none_or(|n| u.output_tokens as i64 >= n)
                    });
                if !newer {
                    return Ok(());
                }
            }
            let (state, anomaly) = match (usage.is_some(), complete) {
                (true, true) => ("settled", None),
                (true, false) => ("uncertain", Some("incomplete")),
                (false, true) => ("settled", Some("usage_missing")),
                (false, false) => ("uncertain", Some("no_usage")),
            };
            let mut amount: Option<i64> = None;
            let mut anomaly = anomaly.map(str::to_owned);
            if let (Some(usage), Some(rate)) = (&usage, &stored.rate) {
                match rate.amount(usage, stored.has_images) {
                    Ok((units, estimated)) => {
                        amount = i64::try_from(units).ok();
                        if amount.is_none() {
                            anomaly = Some(Unpriced::Overflow.code().into());
                        } else if estimated && anomaly.is_none() {
                            anomaly = Some("cache_unreported".into());
                        }
                    }
                    Err(reason) => anomaly = Some(reason.code().into()),
                }
            }
            let usage = usage.unwrap_or_default();
            tx.execute(
                "UPDATE model_requests SET state = ?2, settled_at = ?3, amount = ?4, anomaly = ?5, complete = ?6, \
                 input_tokens = ?7, cache_read_tokens = ?8, cache_write_tokens = ?9, output_tokens = ?10, \
                 reasoning_tokens = ?11, cache_reported = ?12 \
                 WHERE request_id = ?1",
                params![
                    self.id,
                    state,
                    now_ms(),
                    amount,
                    anomaly,
                    complete,
                    usage.input_tokens as i64,
                    usage.cache_read_tokens as i64,
                    usage.cache_write_tokens as i64,
                    usage.output_tokens as i64,
                    usage.reasoning_tokens as i64,
                    usage.knows_cache_hit(),
                ],
            )
            .map_err(db)?;
            Ok(())
        });
        if let Err(e) = result {
            // 结算写不进去：保留原有的预留，下次启动或核对时再处理，不能凭空当作免费。
            log::warn!("请求费用未能结算，已保留原始预留：{e}");
        }
    }
}
