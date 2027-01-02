//! 账本的行为测试：固定测试向量、预算竞争、改价、跨月、多币种、崩溃恢复和对账导出。

use std::path::PathBuf;
use std::sync::{Arc, Barrier};

use chrono::{TimeZone as _, Utc};
use djg_core::billing::{LedgerError, ModelRequestRecord, RequestLedger, RequestPlan, RequestPurpose};
use djg_core::event::HarnessEvent;
use djg_core::{ModelRef, Usage};

use super::*;
use crate::config::ConfigStore;
use crate::paths::AppPaths;
use crate::workbench::Workbench;

struct Env {
    dir: PathBuf,
    paths: AppPaths,
    config: Arc<ConfigStore>,
}

impl Env {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-bill-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = AppPaths::at(dir.clone());
        let config = ConfigStore::open(paths.clone());
        Self { dir, paths, config }
    }

    /// 像另一个进程那样再开一个连接。
    fn ledger(&self) -> BillingLedger {
        BillingLedger::new(self.config.clone(), Workbench::open(&self.paths))
    }

    fn set(&self, f: impl FnOnce(&mut BillingSettings)) {
        self.config.update(|c| f(&mut c.billing)).unwrap();
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn rate(currency: &str) -> ModelRate {
    ModelRate {
        provider_id: "p".into(),
        model_id: "m".into(),
        currency: currency.into(),
        input: 2_000_000,
        cache_read: 500_000,
        cache_write: 3_000_000,
        output: 8_000_000,
        confirmed_on: None,
        images_as_input: false,
    }
}

fn usage() -> Usage {
    Usage {
        input_tokens: 100_000,
        cache_read_tokens: 40_000,
        cache_read_reported: Some(true),
        cache_write_tokens: 10_000,
        output_tokens: 5_000,
        reasoning_tokens: 1_000,
    }
}

fn plan_at(id: &str, at_ms: i64, purpose: RequestPurpose) -> RequestPlan {
    RequestPlan {
        record: ModelRequestRecord {
            id: id.into(),
            model: ModelRef::new("p", "m"),
            recipient: "api.example.com".into(),
            purpose,
            attempt: 1,
            started_at: Utc.timestamp_millis_opt(at_ms).unwrap(),
            session_id: Some("s1".into()),
            root_session_id: Some("s1".into()),
            run_id: None,
            task_id: None,
            group_id: None,
            comparison_id: None,
            workspace: None,
        },
        estimated_input: 1_000,
        output_limit: Some(1_000),
        has_images: false,
    }
}

fn plan(id: &str) -> RequestPlan {
    plan_at(id, Utc::now().timestamp_millis(), RequestPurpose::Chat)
}

fn stop_budget(id: &str, micros: u64, currency: &str) -> Budget {
    Budget {
        id: id.into(),
        name: id.into(),
        scope: BudgetScope::Global,
        target: None,
        period: BudgetPeriod::Day,
        currency: currency.into(),
        amount_micros: micros,
        mode: BudgetMode::Stop,
        utc: false,
    }
}

fn settle(ledger: &BillingLedger, plan: RequestPlan, usage: Usage) {
    let grant = ledger.begin(plan).unwrap();
    grant.receipt.dispatched().unwrap();
    grant.receipt.finish(Some(usage), true);
}

fn total(ledger: &BillingLedger) -> Totals {
    ledger.workbench().totals(&Filter::default()).unwrap()
}

#[test]
fn 手动价格匹配取参考模型单价且低于手动单价() {
    use djg_core::billing::RequestLedger as _;

    let env = Env::new("price-mapping");
    let catalog = crate::pricing::PriceCatalog::bundled();
    let reference = catalog.rate_by_source("openai/gpt-5.4-nano", "p", "m").unwrap();
    env.set(|b| {
        b.mappings.push(crate::billing::PriceMapping {
            provider_id: "p".into(),
            model_id: "m".into(),
            source: "openai/gpt-5.4-nano".into(),
        });
    });
    let ledger = env.ledger().with_price_catalog(catalog);
    let model = ModelRef::new("p", "m");
    let money = ledger.estimate_cost(&model, &usage(), false).unwrap();
    assert_eq!(money.currency, "USD");
    assert_eq!(money.units, reference.amount(&usage(), false).unwrap().0);
    assert_eq!(ledger.rate_for("p", "m").unwrap().input, reference.input);

    let mut manual = rate("CNY");
    manual.input = 7_000_000;
    env.set(|b| b.prices.push(manual.clone()));
    assert_eq!(ledger.rate_for("p", "m"), Some(manual));
}

#[test]
fn 固定向量经过账本仍是零点一九元且重复上报不变() {
    let env = Env::new("vector");
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    let grant = ledger.begin(plan("r1")).unwrap();
    grant.receipt.dispatched().unwrap();
    grant.receipt.finish(Some(usage()), true);
    let t = total(&ledger);
    assert_eq!(format_units(t.amounts["CNY"], "CNY"), "0.19");
    assert_eq!(format_units(t.saved["CNY"], "CNY"), "0.05");
    assert_eq!((t.requests, t.settled, t.unpriced), (1, 1, 0));
    // 同一用量重复上报、刷新界面，金额不变
    grant.receipt.finish(Some(usage()), true);
    assert_eq!(total(&ledger).amounts["CNY"], t.amounts["CNY"]);
    // 迟到的更完整用量只补差额（替换，不叠加）
    let mut later = usage();
    later.output_tokens = 6_000;
    grant.receipt.finish(Some(later), true);
    assert_eq!(format_units(total(&ledger).amounts["CNY"], "CNY"), "0.20");
    // 更小的重复上报不能把金额改回去
    grant.receipt.finish(Some(usage()), true);
    assert_eq!(format_units(total(&ledger).amounts["CNY"], "CNY"), "0.20");
}

#[test]
fn 父子请求合计和子项小计() {
    let env = Env::new("child");
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    settle(&ledger, plan("parent"), usage());
    let mut child = plan("child");
    child.record.purpose = RequestPurpose::Child;
    let small =
        Usage { input_tokens: 10_000, output_tokens: 1_250, cache_read_reported: Some(true), ..Usage::default() };
    // 10,000 × 2 + 1,250 × 8 = 0.02 + 0.01 = 0.03；换成刚好 0.02 的用量：
    let small = Usage { input_tokens: 5_000, output_tokens: 1_250, ..small };
    settle(&ledger, child, small);
    let t = total(&ledger);
    assert_eq!(format_units(t.amounts["CNY"], "CNY"), "0.21");
    let by_purpose = ledger.workbench().breakdown(&Filter::default(), Breakdown::Purpose).unwrap();
    assert_eq!(by_purpose.len(), 2);
}

#[test]
fn 多个进程同时争最后一笔预算只能成功一次() {
    let env = Env::new("race");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        // 一次预留约 0.011 元，预算 0.015 元只够一次
        b.budgets.push(stop_budget("day", 15_000, "CNY"));
    });
    let barrier = Arc::new(Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|i| {
            let barrier = barrier.clone();
            let paths = env.paths.clone();
            let config = env.config.clone();
            std::thread::spawn(move || {
                let ledger = BillingLedger::new(config, Workbench::open(&paths));
                barrier.wait();
                ledger.begin(plan(&format!("race-{i}"))).map(|_| ())
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1, "{results:?}");
    assert!(results.iter().filter_map(|r| r.as_ref().err()).all(|e| matches!(e, LedgerError::Refused(_))));
}

#[test]
fn 预算不够时先收紧输出上限再拒绝() {
    let env = Env::new("shrink");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.budgets.push(stop_budget("day", 6_000, "CNY"));
    });
    let ledger = env.ledger();
    // 完整预留约 0.011 元，预算 0.006 元：输入部分 0.003，剩下的够生成约 375 个 Token
    let grant = ledger.begin(plan("shrunk")).unwrap();
    let capped = grant.max_output.expect("the ledger should shrink the output cap");
    assert!((256..1_000).contains(&capped), "{capped}");
    // 再来一次：只剩不到最小输出量，直接拒绝
    let again = ledger.begin(plan("refused"));
    assert!(matches!(again, Err(LedgerError::Refused(_))));
}

#[test]
fn 没有单价或币种不同时强制预算拒绝提醒预算放行并只提醒一次() {
    let env = Env::new("unpriced");
    env.set(|b| b.budgets.push(stop_budget("day", 1_000_000, "CNY")));
    let ledger = env.ledger();
    assert!(matches!(ledger.begin(plan("a")), Err(LedgerError::Refused(_))), "no price configured");
    // 连接测试不受金额限制，但照样记账
    let grant = ledger.begin(plan_at("t", Utc::now().timestamp_millis(), RequestPurpose::Test)).unwrap();
    grant.receipt.finish(None, true);
    assert_eq!(total(&ledger).requests, 1);

    env.set(|b| {
        b.prices.push(rate("USD"));
        b.budgets[0].mode = BudgetMode::Warn;
    });
    let first = ledger.begin(plan("b")).unwrap();
    assert_eq!(
        first.notices.len(),
        1,
        "different currency: a warn budget continues and says the accounting is incomplete"
    );
    let second = ledger.begin(plan("c")).unwrap();
    assert!(second.notices.is_empty(), "only one alert per window");
    env.set(|b| b.budgets[0].mode = BudgetMode::Stop);
    assert!(
        matches!(ledger.begin(plan("d")), Err(LedgerError::Refused(_))),
        "a stop budget in another currency refuses"
    );
}

#[test]
fn 跨月请求按发起时的周期结算() {
    let env = Env::new("month");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        let mut month = stop_budget("month", 250_000, "CNY");
        month.period = BudgetPeriod::Month;
        month.utc = true;
        b.budgets.push(month);
    });
    let ledger = env.ledger();
    let january = Utc.with_ymd_and_hms(2026, 1, 31, 23, 0, 0).unwrap().timestamp_millis();
    let february = Utc.with_ymd_and_hms(2026, 2, 1, 1, 0, 0).unwrap().timestamp_millis();
    settle(&ledger, plan_at("jan", january, RequestPurpose::Chat), usage());
    // 一月已经花了 0.19，再预留 0.011 仍在 0.25 以内
    settle(&ledger, plan_at("jan2", january + 60_000, RequestPurpose::Chat), usage());
    // 一月共 0.38 元，再来一笔已超预算
    assert!(ledger.begin(plan_at("jan3", january + 120_000, RequestPurpose::Chat)).is_err());
    // 二月是新的周期，不受一月影响
    assert!(ledger.begin(plan_at("feb", february, RequestPurpose::Chat)).is_ok());
}

#[test]
fn 改价只影响之后的请求历史金额不重算() {
    let env = Env::new("reprice");
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    settle(&ledger, plan("old"), usage());
    env.set(|b| {
        let mut doubled = rate("CNY");
        doubled.input *= 2;
        doubled.cache_read *= 2;
        doubled.cache_write *= 2;
        doubled.output *= 2;
        b.prices.push(doubled);
    });
    settle(&ledger, plan("new"), usage());
    let rows = ledger.workbench().requests(&Filter::default(), None, 10).unwrap().rows;
    let amount = |id: &str| rows.iter().find(|r| r.request_id == id).unwrap().amount.unwrap();
    assert_eq!(format_units(amount("old"), "CNY"), "0.19", "history is not repriced");
    assert_eq!(format_units(amount("new"), "CNY"), "0.38");
    let versions: std::collections::HashSet<_> = rows.iter().filter_map(|r| r.price_version).collect();
    assert_eq!(versions.len(), 2);
}

#[test]
fn 两种货币分别汇总互不折算() {
    let env = Env::new("currency");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        let mut usd = rate("USD");
        usd.model_id = "n".into();
        b.prices.push(usd);
    });
    let ledger = env.ledger();
    settle(&ledger, plan("cny"), usage());
    let mut other = plan("usd");
    other.record.model = ModelRef::new("p", "n");
    settle(&ledger, other, usage());
    let t = total(&ledger);
    assert_eq!(t.amounts.len(), 2);
    assert_eq!(t.amounts["CNY"], t.amounts["USD"]);
}

#[test]
fn 响应中断保留待核对金额并能人工核对() {
    let env = Env::new("uncertain");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.budgets.push(stop_budget("day", 13_000, "CNY"));
    });
    let ledger = env.ledger();
    let grant = ledger.begin(plan("lost")).unwrap();
    grant.receipt.dispatched().unwrap();
    grant.receipt.finish(None, false);
    let t = total(&ledger);
    assert_eq!((t.uncertain, t.settled), (1, 0));
    assert!(t.held["CNY"] > 0, "an uncertain reservation must not count as free");
    // 预留仍占着预算：只剩 0.002 元，连输入部分的 0.003 元都放不下
    assert!(ledger.begin(plan("next")).is_err());
    ledger.reconcile("lost", Some(0)).unwrap();
    assert_eq!(total(&ledger).uncertain, 0);
    assert!(ledger.begin(plan("after")).is_ok());
    assert!(ledger.reconcile("lost", Some(0)).is_err(), "an already reconciled request cannot be reconciled again");
}

#[test]
fn 多模型比较的请求按比较编号归在一起_取消的请求保留预留() {
    let env = Env::new("comparison");
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    let now = Utc::now().timestamp_millis();
    let comparison = |id: &str, offset: i64, of: Option<&str>| {
        let mut plan = plan_at(id, now + offset, RequestPurpose::Comparison);
        plan.record.comparison_id = of.map(str::to_owned);
        plan
    };
    // 同一次比较的三路：一路正常结算，一路发出后被取消，一路预留后根本没发出
    let done = ledger.begin(comparison("done", 0, Some("cmp-1"))).unwrap();
    let cut = ledger.begin(comparison("cut", 1, Some("cmp-1"))).unwrap();
    let held = ledger.begin(comparison("held", 2, Some("cmp-1"))).unwrap();
    done.receipt.dispatched().unwrap();
    done.receipt.finish(Some(usage()), true);
    cut.receipt.dispatched().unwrap();
    cut.receipt.finish(None, false);
    held.receipt.release("comparison_not_started");
    // 另一次比较、和一次普通对话
    settle(&ledger, comparison("other", 3, Some("cmp-2")), usage());
    settle(&ledger, plan_at("chat", now + 4, RequestPurpose::Chat), usage());

    let rows = ledger.workbench().comparison_requests("cmp-1").unwrap();
    assert_eq!(rows.iter().map(|r| r.request_id.as_str()).collect::<Vec<_>>(), ["done", "cut", "held"], "oldest first");
    assert!(rows.iter().all(|r| r.purpose == RequestPurpose::Comparison.as_str()));
    let state = |id: &str| rows.iter().find(|r| r.request_id == id).unwrap();
    assert_eq!(state("done").state, "settled");
    assert!(state("done").amount.is_some_and(|amount| amount > 0));
    assert_eq!(state("cut").state, "uncertain", "a cancelled request that was sent is never treated as free");
    assert!(state("cut").reserved.is_some_and(|reserved| reserved > 0));
    assert_eq!(state("held").state, "released");

    assert_eq!(ledger.workbench().comparison_requests("cmp-2").unwrap().len(), 1);
    assert!(ledger.workbench().comparison_requests("nothing").unwrap().is_empty());
    assert_eq!(total(&ledger).uncertain, 1);
    // 汇总里比较的用途单独成一项
    let by_purpose = ledger.workbench().breakdown(&Filter::default(), Breakdown::Purpose).unwrap();
    assert!(by_purpose.iter().any(|group| group.key == RequestPurpose::Comparison.as_str()));
}

#[test]
fn 没有单价的中断请求只算未计价且不进待核对筛选() {
    let env = Env::new("unpriced-uncertain");
    // 一笔有单价的中断请求和一笔没单价的（换一个模型名）
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    let priced = ledger.begin(plan("priced")).unwrap();
    priced.receipt.dispatched().unwrap();
    priced.receipt.finish(None, false);
    let mut other = plan("unpriced");
    other.record.model = ModelRef::new("p", "no-price");
    let grant = ledger.begin(other).unwrap();
    grant.receipt.dispatched().unwrap();
    grant.receipt.finish(None, false);
    let t = total(&ledger);
    assert_eq!((t.uncertain, t.unpriced), (1, 1), "only priced requests need reconciling");
    assert!(t.summary().contains('1'));
    let open = Filter { open_only: true, ..Filter::default() };
    let page = ledger.workbench().requests(&open, None, 10).unwrap();
    assert_eq!(page.rows.len(), 1);
    assert_eq!(page.rows[0].request_id, "priced");
    assert_eq!(ledger.workbench().totals(&open).unwrap().uncertain, 1);
}

#[test]
fn 服务商拒绝或未发出时释放预留() {
    let env = Env::new("release");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.budgets.push(stop_budget("day", 15_000, "CNY"));
    });
    let ledger = env.ledger();
    let grant = ledger.begin(plan("rejected")).unwrap();
    grant.receipt.release("auth");
    let t = total(&ledger);
    assert_eq!((t.released, t.requests), (1, 1));
    assert!(t.amounts.is_empty());
    assert!(ledger.begin(plan("again")).is_ok(), "the budget is available again after the release");
}

#[test]
fn 服务商没返回用量时按预留占预算并标为未计价() {
    let env = Env::new("missing");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.budgets.push(stop_budget("day", 15_000, "CNY"));
    });
    let ledger = env.ledger();
    let grant = ledger.begin(plan("silent")).unwrap();
    grant.receipt.dispatched().unwrap();
    grant.receipt.finish(None, true);
    let t = total(&ledger);
    assert_eq!((t.settled, t.unpriced), (1, 1));
    assert!(ledger.begin(plan("next")).is_err(), "a request without usage still holds its reservation");
}

#[test]
fn 缓存自相矛盾的用量标为异常而不是乱算() {
    let env = Env::new("conflict");
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    let mut bad = usage();
    bad.cache_read_tokens = 99_000;
    settle(&ledger, plan("bad"), bad);
    let t = total(&ledger);
    assert_eq!((t.settled, t.unpriced), (1, 1));
    let rows = ledger.workbench().requests(&Filter::default(), None, 10).unwrap().rows;
    assert_eq!(rows[0].anomaly.as_deref(), Some("cache_exceeds_input"));
}

#[test]
fn 超过百分之八十只提醒一次() {
    let env = Env::new("alert");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        let mut warn = stop_budget("day", 20_000, "CNY");
        warn.mode = BudgetMode::Warn;
        b.budgets.push(warn);
    });
    let ledger = env.ledger();
    // 每次预留约 0.011 元，预算 0.02 元：第一次 55%，第二次 110%（同时跨过 80% 和 100%），第三次不再提醒
    assert!(ledger.begin(plan("a")).unwrap().notices.is_empty());
    let second = ledger.begin(plan("b")).unwrap();
    assert_eq!(second.notices.len(), 2, "{:?}", second.notices);
    assert!(ledger.begin(plan("c")).unwrap().notices.is_empty());
}

#[test]
fn 预算跨过阈值时记进站内提醒并通知界面且静音的种类算已读() {
    let env = Env::new("budget-notes");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        let mut warn = stop_budget("day", 20_000, "CNY");
        warn.mode = BudgetMode::Warn;
        b.budgets.push(warn);
    });
    let bus = djg_core::event::Bus::default();
    let events = bus.subscribe();
    let ledger = env.ledger().with_bus(bus);
    let mut first = plan("a");
    first.record.root_session_id = Some("session-1".into());
    ledger.begin(first).unwrap();
    assert!(events.try_recv().is_err(), "55% crosses nothing, so nothing is announced");

    let mut second = plan("b");
    second.record.root_session_id = Some("session-1".into());
    ledger.begin(second).unwrap();
    let notes = ledger.workbench().notifications(Some("budget"), false, 10).unwrap();
    assert_eq!(notes.len(), 2, "both the 80% and the 100% crossing are kept: {notes:?}");
    assert!(notes.iter().all(|n| n.unread() && n.session_id.as_deref() == Some("session-1")));
    let mut codes: Vec<_> = notes.iter().filter_map(|n| n.reason_code.clone()).collect();
    codes.sort();
    assert_eq!(codes, ["100", "80"]);
    assert!(notes.iter().all(|n| n.dedupe_key.starts_with("budget:day:")), "{notes:?}");
    assert!(matches!(events.try_recv(), Ok(HarnessEvent::NotesChanged)), "the UI is told once per request");

    // 同一周期不再重复；静音以后新跨过的阈值也记，但一开始就是已读
    ledger.begin(plan("c")).unwrap();
    assert_eq!(ledger.workbench().notifications(Some("budget"), false, 10).unwrap().len(), 2);
    assert!(events.try_recv().is_err());
    env.config.update(|c| c.notifications.muted = vec!["budget".into()]).unwrap();
    env.set(|b| {
        let mut month = stop_budget("other", 10_000, "CNY");
        month.mode = BudgetMode::Warn;
        b.budgets.push(month);
    });
    ledger.begin(plan("d")).unwrap();
    let all = ledger.workbench().notifications(Some("budget"), false, 10).unwrap();
    let silenced: Vec<_> = all.iter().filter(|n| n.dedupe_key.starts_with("budget:other:")).collect();
    assert!(!silenced.is_empty() && silenced.iter().all(|n| !n.unread()), "{all:?}");
}

#[test]
fn 会话和单次运行的金额上限只统计各自的请求() {
    let env = Env::new("scopes");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.session_limit = Some(Limit { currency: "CNY".into(), amount_micros: 15_000, mode: BudgetMode::Stop });
    });
    let ledger = env.ledger();
    let mut a = plan("a");
    a.record.root_session_id = Some("session-a".into());
    ledger.begin(a).unwrap();
    // 另一个会话不受影响
    let mut b = plan("b");
    b.record.root_session_id = Some("session-b".into());
    assert!(ledger.begin(b).is_ok());
    // 同一个会话（含子任务）再来一笔就超了
    let mut a2 = plan("a2");
    a2.record.root_session_id = Some("session-a".into());
    a2.record.session_id = Some("child".into());
    assert!(ledger.begin(a2).is_err());
}

#[test]
fn 退出进程留下的请求被恢复() {
    let env = Env::new("crash");
    env.set(|b| b.prices.push(rate("CNY")));
    {
        let dead = env.ledger();
        let sent = dead.begin(plan("sent")).unwrap();
        sent.receipt.dispatched().unwrap();
        dead.begin(plan("never")).unwrap();
        // dead 在这里被丢弃，相当于进程退出
    }
    let alive = env.ledger();
    let rows = alive.workbench().requests(&Filter::default(), None, 10).unwrap().rows;
    let state = |id: &str| rows.iter().find(|r| r.request_id == id).unwrap().state.clone();
    assert_eq!(state("sent"), "uncertain", "dispatched with unknown outcome: stays uncertain");
    assert_eq!(state("never"), "released", "never dispatched: released");
}

#[test]
fn 图片请求没有声明计价方式时未覆盖且强制预算拒绝() {
    let env = Env::new("images");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.budgets.push(stop_budget("day", 1_000_000, "CNY"));
    });
    let ledger = env.ledger();
    let mut with_image = plan("img");
    with_image.has_images = true;
    assert!(matches!(ledger.begin(with_image.clone()), Err(LedgerError::Refused(_))));
    env.set(|b| b.prices[0].images_as_input = true);
    settle(&ledger, with_image, usage());
    assert_eq!(total(&ledger).unpriced, 0);
}

#[test]
fn 缺少最大输出长度时强制预算要求先填写() {
    let env = Env::new("nolimit");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.budgets.push(stop_budget("day", 1_000_000, "CNY"));
    });
    let ledger = env.ledger();
    let mut open_ended = plan("open");
    open_ended.output_limit = None;
    assert!(matches!(ledger.begin(open_ended), Err(LedgerError::Refused(_))));
}

#[test]
fn 导出的表格转义引号换行和公式并带分币种合计() {
    let env = Env::new("csv");
    let mut tricky = rate("CNY");
    tricky.model_id = "=cmd|' /C calc'!A0".into();
    env.set(|b| {
        b.prices.push(tricky.clone());
        b.prices.push(rate("CNY"));
    });
    let ledger = env.ledger();
    let mut odd = plan("odd,\"id\"\nline");
    odd.record.model = ModelRef::new("p", &tricky.model_id);
    settle(&ledger, odd, usage());
    settle(&ledger, plan("plain"), usage());
    let rows = ledger.workbench().requests(&Filter::default(), None, 100).unwrap().rows;
    let csv = export_csv(&rows);
    assert!(csv.contains("\"'=cmd|"), "formula-leading cells need a prefix: {csv}");
    assert!(csv.contains("\"odd,\"\"id\"\"\nline\""), "quotes are doubled and newlines stay inside the quotes");
    let totals_line = csv.lines().find(|l| l.contains("\"TOTAL\"")).expect("total row");
    assert!(totals_line.contains("0.38"), "{totals_line}");
    // 合计行与界面同一口径
    assert_eq!(format_units(total(&ledger).amounts["CNY"], "CNY"), "0.38");
}

#[test]
fn 明细分页首尾衔接没有重复和遗漏() {
    let env = Env::new("page");
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    let base = Utc::now().timestamp_millis();
    for i in 0..25 {
        settle(&ledger, plan_at(&format!("r{i:02}"), base + i64::from(i) / 5, RequestPurpose::Chat), usage());
    }
    let mut seen = Vec::new();
    let mut after = None;
    loop {
        let page = ledger.workbench().requests(&Filter::default(), after.clone(), 7).unwrap();
        seen.extend(page.rows.iter().map(|r| r.request_id.clone()));
        match page.next {
            Some(next) => after = Some(next),
            None => break,
        }
    }
    assert_eq!(seen.len(), 25);
    let unique: std::collections::HashSet<_> = seen.iter().collect();
    assert_eq!(unique.len(), 25);
}

#[test]
fn 账本不可用时受限请求被拦下无限制请求照常发出() {
    let env = Env::new("unavailable");
    std::fs::create_dir_all(env.paths.workbench_dir()).unwrap();
    std::fs::write(env.paths.workbench_db(), b"not a database, definitely not sqlite at all").unwrap();
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    // 没有金额限制：放行并提醒一次
    let first = ledger.begin(plan("a")).unwrap();
    assert_eq!(first.notices.len(), 1);
    assert!(ledger.begin(plan("b")).unwrap().notices.is_empty());
    // 有强制预算：拒绝
    env.set(|b| b.budgets.push(stop_budget("day", 1_000_000, "CNY")));
    assert!(matches!(ledger.begin(plan("c")), Err(LedgerError::Unavailable(_))));
}

/// 估价说的拒绝理由，就是真正 `begin` 时的拒绝理由。
fn refusal_of(ledger: &BillingLedger, plan: RequestPlan) -> String {
    match ledger.begin(plan) {
        Err(LedgerError::Refused(reason)) => reason,
        Err(LedgerError::Unavailable(reason)) => panic!("unexpected: {reason}"),
        Ok(_) => panic!("the request should have been refused"),
    }
}

#[test]
fn 估价和实际预留一致且估价本身不占预算() {
    let env = Env::new("quote-agrees");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.budgets.push(stop_budget("day", 6_000, "CNY"));
    });
    let ledger = env.ledger();
    let rate = rate("CNY");
    // 没有预算压着：输入部分按最贵的输入价、连输出一起按输出上限算
    let free = Env::new("quote-free");
    free.set(|b| b.prices.push(self::rate("CNY")));
    let quote = free.ledger().quote(&plan("free"));
    assert_eq!(
        quote.input.as_ref().map(|m| (m.units, m.currency.as_str())),
        Some((rate.reserve_input(1_000).unwrap(), "CNY"))
    );
    assert_eq!(quote.at_most.as_ref().map(|m| m.units), rate.reserve(1_000, Some(1_000)));
    assert_eq!(quote.refused, None);

    // 预算不够放下整笔：估价说的是收紧输出上限之后真正会预留的那一笔，反复估价不会把预算用掉
    let mut shrunk = None;
    for _ in 0..30 {
        let quote = ledger.quote(&plan("probe"));
        assert_eq!(quote.refused, None);
        shrunk = quote.at_most;
    }
    let grant = ledger.begin(plan("real")).unwrap();
    let capped = grant.max_output.expect("the ledger should shrink the output cap");
    assert_eq!(shrunk.map(|m| m.units), rate.reserve(1_000, Some(capped)), "the quote is what begin reserves");
    assert_eq!(total(&ledger).requests, 1, "quoting registered nothing");

    // 预算被真正的预留占满之后，估价和 begin 给出同一个拒绝理由
    let quote = ledger.quote(&plan("after"));
    let reason = quote.refused.expect("the budget is used up");
    assert_eq!(reason, refusal_of(&ledger, plan("after-real")));
    assert_eq!(total(&ledger).requests, 1, "a refused request is not registered either");
}

#[test]
fn 估价对没有单价图片和缺最大输出长度的拒绝理由和实际一致() {
    let env = Env::new("quote-refusals");
    env.set(|b| b.budgets.push(stop_budget("day", 1_000_000, "CNY")));
    let ledger = env.ledger();
    // 没设单价：算不出金额，强制预算也没法核算
    let quote = ledger.quote(&plan("a"));
    assert_eq!((quote.input.clone(), quote.at_most.clone()), (None, None));
    assert_eq!(quote.refused, Some(refusal_of(&ledger, plan("a"))));

    env.set(|b| b.prices.push(rate("CNY")));
    assert_eq!(ledger.quote(&plan("b")).refused, None);
    // 带图片而单价没声明图片怎么计价
    let mut with_image = plan("img");
    with_image.has_images = true;
    let quote = ledger.quote(&with_image);
    assert_eq!(quote.at_most, None, "an uncovered request has no price");
    assert_eq!(quote.refused, Some(refusal_of(&ledger, with_image.clone())));
    env.set(|b| b.prices[0].images_as_input = true);
    assert_eq!(ledger.quote(&with_image).refused, None);
    assert!(ledger.quote(&with_image).at_most.is_some());
    // 不知道最大输出长度：没法保守预留
    let mut open_ended = plan("open");
    open_ended.output_limit = None;
    let quote = ledger.quote(&open_ended);
    assert_eq!(quote.at_most, None);
    assert_eq!(quote.refused, Some(refusal_of(&ledger, open_ended)));
    // 币种对不上
    env.set(|b| b.prices[0].currency = "USD".into());
    assert_eq!(ledger.quote(&plan("usd")).refused, Some(refusal_of(&ledger, plan("usd"))));
    // 连接测试不受金额限制
    let testing = plan_at("t", Utc::now().timestamp_millis(), RequestPurpose::Test);
    assert_eq!(ledger.quote(&testing).refused, None);
}

#[test]
fn 估价不写预算提醒也不吃掉第一次跨线的提示() {
    let env = Env::new("quote-quiet");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        // 每次预留约 0.011 元：预算 0.012 元，第一次真正发出就占到 92%，跨过 80%
        let mut warn = stop_budget("day", 12_000, "CNY");
        warn.mode = BudgetMode::Warn;
        b.budgets.push(warn);
    });
    let ledger = env.ledger();
    for _ in 0..5 {
        assert_eq!(ledger.quote(&plan("probe")).refused, None);
    }
    // 估价没有把「这次跨过了 80%」记成已提醒：真正发的这一次还是会提醒
    let grant = ledger.begin(plan("real")).unwrap();
    assert!(!grant.notices.is_empty(), "the first real request still raises the alert");
}

#[test]
fn 账本不可用时估价只拦受金额限制的请求() {
    let env = Env::new("quote-unavailable");
    std::fs::create_dir_all(env.paths.workbench_dir()).unwrap();
    std::fs::write(env.paths.workbench_db(), b"not a database, definitely not sqlite at all").unwrap();
    env.set(|b| b.prices.push(rate("CNY")));
    let ledger = env.ledger();
    let quote = ledger.quote(&plan("a"));
    assert_eq!(quote.refused, None, "nothing limits this request");
    assert!(quote.input.is_some() && quote.at_most.is_some(), "the price comes from the rate alone: {quote:?}");
    env.set(|b| b.budgets.push(stop_budget("day", 1_000_000, "CNY")));
    assert!(ledger.quote(&plan("b")).refused.is_some());
    assert_eq!(ledger.quote(&plan("c")), ledger.quote(&plan("c")), "same input, same answer");
}

#[test]
fn 账本打得开却读不出用量时估价同样只拦受金额限制的请求() {
    let env = Env::new("quote-unreadable");
    env.set(|b| {
        b.prices.push(rate("CNY"));
        b.budgets.push(stop_budget("day", 1_000_000, "CNY"));
    });
    let ledger = env.ledger();
    assert_eq!(ledger.quote(&plan("a")).refused, None, "the ledger reads fine at first");
    // 库还能打开，但记账的表被人从旁边弄丢了：查已用的金额会报错
    let side = rusqlite::Connection::open(env.paths.workbench_db()).unwrap();
    side.execute("DROP TABLE model_requests", []).unwrap();
    drop(side);
    let held_back = ledger.quote(&plan("b"));
    assert!(held_back.refused.is_some(), "a request limited by money can't be priced without usage: {held_back:?}");
    // 没有金额限制的请求照常放行，估的价也还在
    env.set(|b| b.budgets.clear());
    let free = ledger.quote(&plan("c"));
    assert_eq!(free.refused, None);
    assert!(free.at_most.is_some());
}

#[test]
fn 统计汇总正确计算调用次数耗时延迟与趋势() {
    let env = Env::new("telemetry");
    let ledger = env.ledger();

    let g1 = ledger.begin(plan("r1")).unwrap();
    g1.receipt.dispatched().unwrap();
    g1.receipt.record_timing(djg_core::billing::RequestTiming {
        ttft_ms: Some(400),
        gen_ms: Some(1000),
        duration_ms: 1400,
    });
    g1.receipt.finish(
        Some(Usage {
            input_tokens: 1000,
            output_tokens: 200,
            cache_read_tokens: 500,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cache_read_reported: Some(true),
        }),
        true,
    );

    let g2 = ledger.begin(plan("r2")).unwrap();
    g2.receipt.dispatched().unwrap();
    g2.receipt.record_timing(djg_core::billing::RequestTiming {
        ttft_ms: Some(800),
        gen_ms: Some(2000),
        duration_ms: 2800,
    });
    g2.receipt.finish(
        Some(Usage {
            input_tokens: 2000,
            output_tokens: 400,
            cache_read_tokens: 1000,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            cache_read_reported: Some(true),
        }),
        true,
    );

    // 被释放的请求不计入有效调用次数
    let g3 = ledger.begin(plan("r3")).unwrap();
    g3.receipt.release("rate_limit");

    let wb = Workbench::open(&env.paths);
    let tel = wb.telemetry(&Filter::default()).unwrap();
    assert_eq!(tel.requests, 2);
    assert_eq!(tel.settled, 2);
    assert_eq!(tel.released, 1);
    assert_eq!(tel.input_tokens, 3000);
    assert_eq!(tel.output_tokens, 600);
    assert_eq!(tel.total_tokens(), 3600);
    assert_eq!(tel.total_duration_ms, 4200);
    assert_eq!(tel.avg_duration_ms(), Some(2100));
    assert_eq!(tel.avg_ttft_ms(), Some(600));
    assert_eq!(tel.p95_duration_ms, Some(2800));
    assert_eq!(tel.p95_ttft_ms, Some(800));
    assert_eq!(tel.avg_tps(), Some(200.0));
    assert_eq!(tel.cache_hit_ratio(), Some(0.5));

    let day_trend = wb.telemetry_trend(&Filter::default(), super::TrendBucket::Day).unwrap();
    assert_eq!(day_trend.len(), 1);
    assert_eq!(day_trend[0].requests, 2);
    assert_eq!(day_trend[0].total_tokens(), 3600);
    assert_eq!(day_trend[0].avg_ttft_ms(), Some(600));

    let by_model = wb.telemetry_by_model(&Filter::default(), 4).unwrap();
    assert_eq!(by_model.len(), 1);
    assert_eq!(by_model[0].requests, 2);
    assert_eq!(by_model[0].total_tokens(), 3600);

    // 验证缓存命中下降归因写入与统计
    ledger.record_cache_miss("s1", "idle_ttl_expired,tools_changed");
    let misses = wb.cache_miss_breakdown(&Filter::default()).unwrap();
    assert_eq!(misses, vec![("idle_ttl_expired".to_string(), 1), ("tools_changed".to_string(), 1)]);
}

#[test]
fn 任务级金额上限在账本事务内原子拦截且按根会话隔离() {
    let env = Env::new("task-run-cost-limit");
    env.set(|b| b.prices.push(rate("USD")));
    let run_a = uuid::Uuid::new_v4();
    let root_a = format!("root-cost-a-{}", uuid::Uuid::new_v4());
    let root_b = format!("root-cost-b-{}", uuid::Uuid::new_v4());
    // 单价：输入 2 USD / 1M，输出 8 USD / 1M。500 输入 + 200 输出预留 = 0.0026 USD = 2_600 micros。
    // 预留按最贵输入价（cache_write 3M）+ 输出计算：500*3 + 200*8 = 3_100 micros。
    // 上限设 3_500 micros：第一笔 3_100 micros 放得下，第二笔连同子任务共用额度时必被拒。
    let guard = djg_core::task_spec::register_run_cost_limit(&root_a, 3_500).unwrap();
    let ledger = BillingLedger::new(env.config.clone(), Workbench::open(&env.paths));

    let mut p_first = plan("cost-1");
    p_first.record.root_session_id = Some(root_a.clone());
    p_first.record.run_id = Some(run_a);
    p_first.estimated_input = 500;
    p_first.output_limit = Some(200);
    let grant = ledger.begin(p_first).expect("first small reservation should pass");
    grant.receipt.dispatched().unwrap();

    // 子任务请求（purpose = Child）归到同一个根 run_id，共享同一金额预算。
    let mut p_child = plan("cost-child");
    p_child.record.root_session_id = Some(root_a.clone());
    p_child.record.session_id = Some("child-session".into());
    p_child.record.run_id = Some(run_a);
    p_child.record.purpose = RequestPurpose::Child;
    p_child.estimated_input = 500;
    p_child.output_limit = Some(200);
    assert!(
        matches!(ledger.begin(p_child), Err(LedgerError::Refused(_))),
        "combined subtask budget overrun must be rejected"
    );

    // 另一根会话不受限；Drop 守卫后注册清理。
    let mut p_other = plan("cost-other");
    p_other.record.root_session_id = Some(root_b);
    p_other.record.run_id = Some(uuid::Uuid::new_v4());
    p_other.estimated_input = 500;
    p_other.output_limit = Some(200);
    assert!(ledger.begin(p_other).is_ok(), "cost limits of other root sessions must not interfere");
    drop(guard);
    assert!(djg_core::task_spec::run_cost_limit_micros(Some(&root_a)).is_none());
}
