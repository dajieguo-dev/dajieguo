//! 成本与效率中心：本机账本的日/月汇总、明细、模型效率、预算与单价。
//! 所有数字只来自本机数据库，查询零模型调用；费用按本机保存的单价估算，不等于服务商账单。

use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{Datelike as _, Local, NaiveDate, TimeDelta, Utc};
use djg_core::billing::RequestPurpose;
use djg_core::schedule::Task;
use djg_core::{FailureKind, ModelRef};
use djg_plugins::Config;
use djg_plugins::billing::{
    Breakdown, Budget, BudgetMode, BudgetPeriod, BudgetScope, BudgetStatus, Efficiency, Filter, Group, LEGACY_DAILY,
    Limit, ModelRate, RequestRow, Totals, anomaly_label, export_csv, format_units, micros_text, midnight_ms,
    parse_micros, request_state_label, valid_currency,
};
use djg_plugins::workbench::runs::{AutomationStats, RepeatedFailure, RunFilter};
use djg_plugins::workbench::{Project, Workbench};

use crate::kit::{self, Pick, Segmented, card, dropdown, hint, note, tag};
use crate::model::Model;
use crate::modelpicker::ModelPicker;
use crate::prelude::*;
use crate::settings::update_config;
use crate::theme::Tone;

pub fn open(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let is_work = model.read(cx).is_work_mode();
    let view = cx.new(|cx| CostCenter::new(model, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(if is_work {
                ::djg_l10n::t!("费用与预算")
            } else {
                ::djg_l10n::t!("成本与效率")
            }))
            .w(px(860.))
            .h(px(640.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Overview,
    Requests,
    Efficiency,
    Budgets,
}

/// 办公模式收起「模型效率」，标签下标与具体页签始终按这份映射表互转。
fn tabs_for_mode(is_work: bool) -> &'static [Tab] {
    if is_work {
        &[Tab::Overview, Tab::Requests, Tab::Budgets]
    } else {
        &[Tab::Overview, Tab::Requests, Tab::Efficiency, Tab::Budgets]
    }
}

const PAGE: usize = 40;

/// 一次加载出来的全部汇总。
struct Report {
    totals: Totals,
    by_project: Vec<Group>,
    by_model: Vec<Group>,
    by_purpose: Vec<Group>,
    by_day: Vec<Group>,
    projects: Vec<Project>,
    budgets: Vec<BudgetStatus>,
    stats: AutomationStats,
    repeated: Vec<RepeatedFailure>,
    efficiency: Vec<Efficiency>,
    cache_misses: Vec<(String, u32)>,
    /// 项目、定时任务、检查组的编号 → 显示名；同名项目带上目录以便区分。
    names: HashMap<String, String>,
}

pub(crate) struct CostCenter {
    model: Entity<Model>,
    tab: Tab,
    /// 0 今天 · 1 近七天 · 2 本月 · 3 自定义
    range: usize,
    custom: Option<(NaiveDate, NaiveDate)>,
    project: Option<String>,
    selected_model: Option<ModelRef>,
    purpose: Option<RequestPurpose>,
    origin: Option<&'static str>,
    /// 明细只看还占着预算的请求（进行中、待核对）。
    only_open: bool,
    report: Option<Report>,
    requests: Vec<RequestRow>,
    requests_loaded: bool,
    next: Option<(i64, String)>,
    paging: bool,
    expanded: Option<String>,
    run_detail: Option<(String, Vec<RequestRow>)>,
    error: Option<String>,
    loading: bool,
    report_gen: u64,
    requests_gen: u64,
    run_detail_gen: u64,
}

impl CostCenter {
    pub(crate) fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            model,
            tab: Tab::Overview,
            range: 0,
            custom: None,
            project: None,
            selected_model: None,
            purpose: None,
            origin: None,
            only_open: false,
            report: None,
            requests: Vec::new(),
            requests_loaded: false,
            next: None,
            paging: false,
            expanded: None,
            run_detail: None,
            error: None,
            loading: true,
            report_gen: 0,
            requests_gen: 0,
            run_detail_gen: 0,
        };
        this.refresh(cx);
        this
    }

    /// 当前时间范围：起点含、终点不含，都按本机时区的零点。
    fn bounds(&self) -> (i64, i64) {
        let today = Local::now().date_naive();
        let (first, last) = match self.range {
            0 => (today, today),
            1 => (today - TimeDelta::days(6), today),
            2 => (NaiveDate::from_ymd_opt(today.year(), today.month(), 1).unwrap_or(today), today),
            _ => self.custom.unwrap_or((today, today)),
        };
        (midnight_ms(first, false), midnight_ms(last + TimeDelta::days(1), false))
    }

    fn filter(&self) -> Filter {
        let (from, to) = self.bounds();
        Filter {
            from_ms: Some(from),
            to_ms: Some(to),
            project_id: self.project.clone(),
            provider_id: self.selected_model.as_ref().map(|m| m.provider.clone()),
            model_id: self.selected_model.as_ref().map(|m| m.model.clone()),
            purpose: self.purpose,
            origin: self.origin.map(str::to_owned),
            ..Filter::default()
        }
    }

    /// 条件变了或用户点了刷新：重新读汇总，明细回到第一页。
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let (wb, ledger) = {
            let core = &self.model.read(cx).core;
            (core.workbench.clone(), core.billing.clone())
        };
        let filter = self.filter();
        self.report_gen += 1;
        self.requests_gen += 1;
        self.run_detail_gen += 1;
        let report_gen = self.report_gen;
        self.loading = true;
        self.error = None;
        self.requests.clear();
        self.requests_loaded = false;
        self.next = None;
        self.paging = false;
        self.expanded = None;
        self.run_detail = None;
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    wb.status()?;
                    let runs = RunFilter {
                        since_ms: filter.from_ms,
                        until_ms: filter.to_ms,
                        project_id: filter.project_id.clone(),
                        ..RunFilter::default()
                    };
                    Ok::<_, String>(Report {
                        totals: wb.totals(&filter)?,
                        by_project: wb.breakdown(&filter, Breakdown::Project)?,
                        by_model: wb.breakdown(&filter, Breakdown::Model)?,
                        by_purpose: wb.breakdown(&filter, Breakdown::Purpose)?,
                        by_day: wb.breakdown(&filter, Breakdown::Day)?,
                        projects: wb.projects()?,
                        budgets: ledger.budget_status()?,
                        stats: wb.automation_stats(&runs)?,
                        repeated: wb.repeated_failures(3)?,
                        efficiency: wb.efficiency(&filter)?,
                        cache_misses: wb.cache_miss_breakdown(&filter)?,
                        names: HashMap::new(),
                    })
                })
                .await;
            let _ = view.update(cx, |this, cx| {
                if report_gen != this.report_gen {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(mut report) => {
                        report.names = label_map(&report.projects, &this.model.read(cx).core.schedules.list());
                        this.report = Some(report);
                    }
                    Err(e) => {
                        this.report = None;
                        this.error = Some(e);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        if self.tab == Tab::Requests {
            self.more(cx);
        }
        cx.notify();
    }

    /// 加载明细的下一页（第一次调用就是第一页）。
    fn more(&mut self, cx: &mut Context<Self>) {
        if self.paging {
            return;
        }
        self.paging = true;
        let wb = self.model.read(cx).core.workbench.clone();
        let mut filter = self.filter();
        filter.open_only = self.only_open;
        let after = self.next.clone();
        let requests_gen = self.requests_gen;
        cx.spawn(async move |view, cx| {
            let page = cx.background_executor().spawn(async move { wb.requests(&filter, after, PAGE) }).await;
            let _ = view.update(cx, |this, cx| {
                if requests_gen != this.requests_gen {
                    return;
                }
                this.paging = false;
                this.requests_loaded = true;
                match page {
                    Ok(page) => {
                        this.requests.extend(page.rows);
                        this.next = page.next;
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 明细的筛选（只看待核对）变了：重新从第一页读，不递增主报表代次避免主报表永久卡在 loading。
    fn reload_requests(&mut self, cx: &mut Context<Self>) {
        self.requests_gen += 1;
        self.run_detail_gen += 1;
        self.requests.clear();
        self.requests_loaded = false;
        self.next = None;
        self.paging = false;
        self.expanded = None;
        self.run_detail = None;
        self.more(cx);
        cx.notify();
    }

    fn set_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        self.tab = tab;
        if tab == Tab::Requests && !self.requests_loaded {
            self.more(cx);
        }
        cx.notify();
    }

    /// 读出一次运行的全部请求。
    fn show_run(&mut self, run_id: String, cx: &mut Context<Self>) {
        self.run_detail_gen += 1;
        let detail_gen = self.run_detail_gen;
        let wb = self.model.read(cx).core.workbench.clone();
        cx.spawn(async move |view, cx| {
            let id = run_id.clone();
            let rows = cx.background_executor().spawn(async move { wb.run_requests(&id) }).await;
            let _ = view.update(cx, |this, cx| {
                if detail_gen != this.run_detail_gen {
                    return;
                }
                match rows {
                    Ok(rows) => this.run_detail = Some((run_id, rows)),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(crate) fn label_map(projects: &[Project], tasks: &[Task]) -> HashMap<String, String> {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for p in projects {
        *counts.entry(p.name.as_str()).or_default() += 1;
    }
    let mut names = HashMap::new();
    for p in projects {
        let label =
            if counts[p.name.as_str()] > 1 { format!("{} · {}", p.name, kit::tilde(&p.path)) } else { p.name.clone() };
        names.insert(p.id.clone(), label);
    }
    for task in tasks {
        names.insert(task.id.clone(), task.name.clone());
        if let Some(group) = &task.workflow {
            names.entry(group.id.clone()).or_insert_with(|| group.name.clone());
        }
    }
    names
}

fn state_tone(row: &RequestRow) -> Tone {
    match row.state.as_str() {
        "settled" => Tone::Good,
        "uncertain" if row.currency.is_some() => Tone::Warn,
        "uncertain" => Tone::Quiet,
        "released" => Tone::Quiet,
        _ => Tone::Info,
    }
}

pub(crate) fn state_label(row: &RequestRow) -> &'static str {
    // 没有单价的中断请求不占任何预算，也就没有什么可核对的
    if row.state == "uncertain" && row.currency.is_none() {
        return ::djg_l10n::t!("未计价");
    }
    request_state_label(&row.state)
}

pub(crate) fn money(row: &RequestRow) -> String {
    match (row.state.as_str(), row.amount, row.currency.as_deref()) {
        ("settled", Some(units), Some(currency)) => format!("{currency} {}", format_units(units, currency)),
        ("reserved" | "dispatched" | "uncertain", _, Some(currency)) => match row.reserved {
            Some(units) => {
                ::djg_l10n::t!("预留 {currency} {amount}"; currency: currency, amount: format_units(units, currency))
            }
            None => ::djg_l10n::t!("未计价").to_owned(),
        },
        ("released", ..) => ::djg_l10n::t!("无费用").to_owned(),
        _ => ::djg_l10n::t!("未计价").to_owned(),
    }
}

pub(crate) fn clock(ms: i64) -> String {
    use chrono::TimeZone as _;
    Local.timestamp_millis_opt(ms).single().map(|t| t.format("%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

fn purpose_label(code: &str) -> String {
    RequestPurpose::parse(code).map_or_else(|| code.to_owned(), |p| p.label().to_owned())
}

fn cache_miss_label(code: &str) -> &'static str {
    match code {
        "idle_ttl_expired" => ::djg_l10n::t!("空闲超时"),
        "tools_changed" => ::djg_l10n::t!("工具列表变化"),
        "system_prefix_changed" => ::djg_l10n::t!("系统提示前缀变化"),
        "system_dynamic_changed" => ::djg_l10n::t!("动态提示变化"),
        "compacted" => ::djg_l10n::t!("上下文压缩"),
        "model_switched" => ::djg_l10n::t!("切换模型"),
        _ => ::djg_l10n::t!("上游或未知"),
    }
}

fn pick(view: &Entity<CostCenter>, apply: impl Fn(&mut CostCenter) + 'static) -> Pick {
    let view = view.clone();
    Rc::new(move |_: &mut Window, cx: &mut App| {
        view.update(cx, |this, cx| {
            apply(this);
            this.refresh(cx);
        })
    })
}

impl Render for CostCenter {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_work = self.model.read(cx).is_work_mode();
        if is_work && self.tab == Tab::Efficiency {
            self.tab = Tab::Overview;
        }
        let view = cx.entity();
        let empty = HashMap::new();
        let names = self.report.as_ref().map_or(&empty, |r| &r.names);
        let tab_values = tabs_for_mode(is_work);
        let labels: Vec<&'static str> = tab_values
            .iter()
            .map(|tab| match tab {
                Tab::Overview => ::djg_l10n::t!("概览"),
                Tab::Requests => ::djg_l10n::t!("明细"),
                Tab::Efficiency => ::djg_l10n::t!("模型效率"),
                Tab::Budgets => ::djg_l10n::t!("预算与单价"),
            })
            .collect();
        let selected = tab_values.iter().position(|tab| *tab == self.tab).unwrap_or(0);
        let tabs = Segmented::new("cost-tabs", labels, selected).compact().on_select({
            let view = view.clone();
            move |index, _, cx| {
                if let Some(&tab) = tabs_for_mode(is_work).get(*index) {
                    view.update(cx, |this, cx| this.set_tab(tab, cx));
                }
            }
        });
        let body = if self.report.is_some() {
            match self.tab {
                Tab::Overview => self.overview(names, &view, cx),
                Tab::Requests => self.detail(names, &view, cx),
                Tab::Efficiency => self.efficiency(names, cx),
                Tab::Budgets => self.budgets(names, &view, cx),
            }
        } else if let Some(error) = self.error.clone() {
            self.storage_problem(error, &view, cx)
        } else {
            v_flex().child(note(::djg_l10n::t!("正在读取账本…"), cx))
        };
        v_flex()
            .size_full()
            .min_h_0()
            .gap_3()
            .p_4()
            .child(hint(::djg_l10n::t!("费用按本机保存的单价估算，实际扣款以模型服务商账单为准。"), cx))
            .child(h_flex().gap_2().flex_wrap().items_center().child(tabs).child(self.filters(names, &view, cx)))
            .child(v_flex().id("cost-body").flex_1().min_h_0().overflow_y_scroll().gap_3().child(body))
    }
}

impl CostCenter {
    /// 账本打不开时：说明原因，并允许把损坏的文件保留下来、新建一个空账本。
    fn storage_problem(&self, error: String, view: &Entity<Self>, cx: &App) -> Div {
        let wb = self.model.read(cx).core.workbench.clone();
        let view = view.clone();
        card(cx)
            .child(div().font_semibold().child(::djg_l10n::t!("本地账本暂时不可用")))
            .child(hint(error, cx))
            .child(hint(
                ::djg_l10n::t!(
                    "受金额限制的请求会暂停，直到账本恢复。损坏的文件不会被删除，可以先把它挪到一边再新建一个空账本。"
                ),
                cx,
            ))
            .child(
                h_flex().gap_2().child(
                    Button::new("cost-quarantine")
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("保留原文件并新建账本"))
                        .on_click(move |_, window, cx| {
                            let (wb, view) = (wb.clone(), view.clone());
                            kit::confirm(
                                window,
                                cx,
                                ::djg_l10n::t!("新建账本？"),
                                ::djg_l10n::t!("旧账本文件会改名保留，之后的费用从新账本开始记录。"),
                                ::djg_l10n::t!("新建"),
                                false,
                                move |window, cx| match wb.quarantine_corrupt() {
                                    Ok(moved) => {
                                        kit::ok(
                                            window,
                                            cx,
                                            ::djg_l10n::t!("旧文件已保留为 {path}"; path: kit::tilde(&moved)),
                                        );
                                        view.update(cx, |this, cx| this.refresh(cx));
                                    }
                                    Err(e) => kit::fail(window, cx, e),
                                },
                            );
                        }),
                ),
            )
    }

    fn filters(&self, names: &HashMap<String, String>, view: &Entity<Self>, cx: &App) -> Div {
        let projects = self.report.as_ref().map(|r| r.projects.as_slice()).unwrap_or(&[]);
        let project_label = self
            .project
            .as_ref()
            .and_then(|id| names.get(id).cloned())
            .unwrap_or_else(|| ::djg_l10n::t!("全部项目").into());
        let mut project_items: Vec<(String, bool, Pick)> = vec![(
            ::djg_l10n::t!("全部项目").to_owned(),
            self.project.is_none(),
            pick(view, |this| this.project = None),
        )];
        for p in projects {
            let id = p.id.clone();
            let label = names.get(&p.id).cloned().unwrap_or_else(|| p.name.clone());
            let checked = self.project.as_deref() == Some(p.id.as_str());
            project_items.push((label, checked, pick(view, move |this| this.project = Some(id.clone()))));
        }
        let mut purpose_items: Vec<(String, bool, Pick)> = vec![(
            ::djg_l10n::t!("全部用途").to_owned(),
            self.purpose.is_none(),
            pick(view, |this| this.purpose = None),
        )];
        for purpose in RequestPurpose::ALL {
            purpose_items.push((
                purpose.label().to_owned(),
                self.purpose == Some(purpose),
                pick(view, move |this| this.purpose = Some(purpose)),
            ));
        }
        let origin_items: Vec<(String, bool, Pick)> = [
            (None, ::djg_l10n::t!("全部来源")),
            (Some("manual"), ::djg_l10n::t!("手动对话")),
            (Some("scheduled"), ::djg_l10n::t!("自动化任务")),
        ]
        .into_iter()
        .map(|(value, label)| (label.to_owned(), self.origin == value, pick(view, move |this| this.origin = value)))
        .collect();
        let origin_label = match self.origin {
            Some("manual") => ::djg_l10n::t!("手动对话"),
            Some(_) => ::djg_l10n::t!("自动化任务"),
            None => ::djg_l10n::t!("全部来源"),
        };
        let purpose_label = self.purpose.map_or(::djg_l10n::t!("全部用途"), RequestPurpose::label);
        let range = Segmented::new(
            "cost-range",
            [::djg_l10n::t!("今天"), ::djg_l10n::t!("近七天"), ::djg_l10n::t!("本月"), ::djg_l10n::t!("自定义")],
            self.range,
        )
        .compact()
        .on_select({
            let view = view.clone();
            move |index, window, cx| {
                if *index == 3 {
                    custom_range(view.clone(), window, cx);
                    return;
                }
                let index = *index;
                view.update(cx, |this, cx| {
                    this.range = index;
                    this.refresh(cx);
                });
            }
        });
        let model_label: SharedString =
            self.selected_model.as_ref().map_or_else(|| ::djg_l10n::t!("全部模型").into(), |m| m.model.clone().into());
        let model_trigger = Button::new("cost-model")
            .small()
            .outline()
            .dropdown_caret(true)
            .label(model_label.clone())
            .tooltip(model_label);
        h_flex()
            .gap_2()
            .flex_wrap()
            .items_center()
            .child(range)
            .child(dropdown("cost-project", project_label, project_items))
            .child(ModelPicker::new("cost-filter-model", &self.model, model_trigger, self.selected_model.clone(), {
                let view = view.clone();
                move |selected, _, cx| {
                    view.update(cx, |this, cx| {
                        this.selected_model = selected;
                        this.refresh(cx);
                    })
                }
            }))
            .when(self.selected_model.is_some(), |row| {
                let view = view.clone();
                row.child(kit::icon_button(
                    "cost-model-clear",
                    IconName::X,
                    ::djg_l10n::t!("清除模型筛选"),
                    move |_, _, cx| {
                        view.update(cx, |this, cx| {
                            this.selected_model = None;
                            this.refresh(cx);
                        })
                    },
                ))
            })
            .child(dropdown("cost-purpose", purpose_label, purpose_items))
            .child(dropdown("cost-origin", origin_label, origin_items))
            .child(Button::new("cost-refresh").small().ghost().label(::djg_l10n::t!("刷新")).on_click({
                let view = view.clone();
                move |_, _, cx| view.update(cx, |this, cx| this.refresh(cx))
            }))
            .when(self.loading && self.report.is_some(), |row| row.child(note(::djg_l10n::t!("正在读取账本…"), cx)))
    }
}

/// 让用户填自定义的起止日期。
fn custom_range(view: Entity<CostCenter>, window: &mut Window, cx: &mut App) {
    kit::prompt(
        window,
        cx,
        ::djg_l10n::t!("自定义日期"),
        ::djg_l10n::t!("例如 2026-12-01 ~ 2026-12-15"),
        "",
        ::djg_l10n::t!("查看"),
        move |value, _, cx| {
            let parse = |text: &str| NaiveDate::parse_from_str(text.trim(), "%Y-%m-%d").ok();
            let (a, b) = value
                .split_once(['~', '～'])
                .ok_or_else(|| ::djg_l10n::t!("请用「开始 ~ 结束」的格式填写。").to_owned())?;
            let (Some(first), Some(last)) = (parse(a), parse(b)) else {
                return Err(::djg_l10n::t!("日期格式应为 年-月-日。").into());
            };
            if last < first {
                return Err(::djg_l10n::t!("结束日期不能早于开始日期。").into());
            }
            view.update(cx, |this, cx| {
                this.range = 3;
                this.custom = Some((first, last));
                this.refresh(cx);
            });
            Ok(())
        },
    );
}

fn section_title(text: &'static str) -> Div {
    div().font_semibold().child(text)
}

fn group_card(label: String, totals: &Totals, cx: &App) -> Div {
    card(cx)
        .child(
            h_flex()
                .justify_between()
                .gap_2()
                .child(div().text_sm().min_w_0().child(label))
                .child(note(::djg_l10n::t!("{n} 次请求"; n: totals.requests), cx)),
        )
        .child(div().font_semibold().child(totals.summary()))
}

fn amounts_text(map: &std::collections::BTreeMap<String, i128>) -> String {
    map.iter()
        .filter(|(_, units)| **units != 0)
        .map(|(currency, units)| format!("{currency} {}", format_units(*units, currency)))
        .collect::<Vec<_>>()
        .join(" · ")
}

impl CostCenter {
    fn overview(&self, names: &HashMap<String, String>, view: &Entity<Self>, cx: &App) -> Div {
        let Some(report) = &self.report else { return v_flex() };
        let t = &report.totals;
        let saved = amounts_text(&t.saved);
        let held = amounts_text(&t.held);
        let model_label = |key: &str| {
            let (provider, model) = key.split_once('\u{1f}').unwrap_or(("", key));
            if provider.is_empty() { model.to_owned() } else { format!("{provider} / {model}") }
        };
        v_flex()
            .gap_3()
            .child(
                card(cx)
                    .child(div().text_lg().font_semibold().child(t.summary()))
                    .child(note(
                        ::djg_l10n::t!(
                            "{n} 次请求 · 输入 {input} · 缓存命中 {read} · 缓存写入 {write} · 输出 {output}";
                            n: t.requests,
                            input: kit::tokens(t.input_tokens),
                            read: kit::tokens(t.cache_read_tokens),
                            write: kit::tokens(t.cache_write_tokens),
                            output: kit::tokens(t.output_tokens)
                        ),
                        cx,
                    ))
                    .when(!saved.is_empty(), |c| {
                        c.child(note(::djg_l10n::t!("缓存净节省 {amount}"; amount: saved), cx))
                    })
                    .when(t.input_tokens > 0 && t.cache_read_tokens > 0, |c| {
                        let rate = (t.cache_read_tokens as f64 / t.input_tokens as f64 * 100.0).min(100.0);
                        c.child(note(::djg_l10n::t!("提示词缓存命中率 {rate:.1}%"; rate: rate), cx))
                    })
                    .when(!report.cache_misses.is_empty(), |c| {
                        let summary = report
                            .cache_misses
                            .iter()
                            .take(4)
                            .map(|(code, count)| {
                                ::djg_l10n::t!("{reason} {n} 次"; reason: cache_miss_label(code), n: count)
                            })
                            .collect::<Vec<_>>()
                            .join(" · ");
                        c.child(note(::djg_l10n::t!("缓存命中下降归因：{summary}"; summary: summary), cx))
                    })
                    .when(t.uncertain > 0, |c| {
                        let view = view.clone();
                        c.child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(tag(Tone::Warn, ::djg_l10n::t!("{n} 笔待核对"; n: t.uncertain), cx))
                                .when(!held.is_empty(), |row| {
                                    row.child(note(::djg_l10n::t!("暂按预留 {amount} 占用预算"; amount: held), cx))
                                })
                                .child(
                                    Button::new("cost-open-uncertain")
                                        .small()
                                        .outline()
                                        .label(::djg_l10n::t!("去核对"))
                                        .on_click(move |_, _, cx| {
                                            view.update(cx, |this, cx| {
                                                this.only_open = true;
                                                this.tab = Tab::Requests;
                                                this.reload_requests(cx);
                                            })
                                        }),
                                ),
                        )
                    })
                    .child(h_flex().child(self.export_button(cx))),
            )
            .child(section_title(::djg_l10n::t!("按项目")))
            .children(report.by_project.iter().map(|g| {
                let label = if g.key.is_empty() {
                    ::djg_l10n::t!("未关联项目").to_owned()
                } else {
                    names.get(&g.key).cloned().unwrap_or_else(|| g.key.clone())
                };
                group_card(label, &g.totals, cx)
            }))
            .child(section_title(::djg_l10n::t!("按模型")))
            .children(report.by_model.iter().map(|g| group_card(model_label(&g.key), &g.totals, cx)))
            .child(section_title(::djg_l10n::t!("按用途")))
            .children(report.by_purpose.iter().map(|g| group_card(purpose_label(&g.key), &g.totals, cx)))
            .child(section_title(::djg_l10n::t!("按日")))
            .children(report.by_day.iter().map(|g| group_card(g.key.clone(), &g.totals, cx)))
            .when(t.requests == 0, |body| body.child(hint(::djg_l10n::t!("这个范围内还没有模型请求。"), cx)))
    }

    fn export_button(&self, cx: &App) -> Button {
        let (wb, home) = {
            let core = &self.model.read(cx).core;
            (core.workbench.clone(), core.paths.home.clone())
        };
        let filter = self.filter();
        Button::new("cost-export").small().outline().label(::djg_l10n::t!("导出对账 CSV")).on_click(
            move |_, window, cx| {
                let (wb, filter, home) = (wb.clone(), filter.clone(), home.clone());
                let handle = window.window_handle();
                kit::info(window, cx, ::djg_l10n::t!("正在整理账目…"));
                cx.spawn(async move |cx| {
                    let csv = cx.background_executor().spawn(async move { collect_csv(&wb, &filter) }).await;
                    let _ = handle.update(cx, |_, window, cx| match csv {
                        Ok(Some(text)) => kit::save_text(&home, "dajieguo-costs.csv", text, window, cx),
                        Ok(None) => kit::info(window, cx, ::djg_l10n::t!("这个范围内没有可导出的请求。")),
                        Err(e) => kit::fail(window, cx, e),
                    });
                })
                .detach();
            },
        )
    }
}

/// 逐页读出符合条件的全部请求，写成对账用的 CSV；一个也没有就返回 `None`。
fn collect_csv(wb: &Workbench, filter: &Filter) -> Result<Option<String>, String> {
    const LIMIT: usize = 200_000;
    let mut rows = Vec::new();
    let mut after = None;
    loop {
        let page = wb.requests(filter, after.take(), 1000)?;
        rows.extend(page.rows);
        match page.next {
            Some(next) if rows.len() < LIMIT => after = Some(next),
            _ => break,
        }
    }
    Ok((!rows.is_empty()).then(|| export_csv(&rows)))
}

// ---- 明细 --------------------------------------------------------------------------------------

impl CostCenter {
    fn detail(&self, names: &HashMap<String, String>, view: &Entity<Self>, cx: &App) -> Div {
        let rows: Vec<Div> = self
            .requests
            .iter()
            .map(|row| {
                let id = row.request_id.clone();
                let open = self.expanded.as_deref() == Some(id.as_str());
                let project = row
                    .project_id
                    .as_ref()
                    .and_then(|p| names.get(p).cloned())
                    .unwrap_or_else(|| ::djg_l10n::t!("未关联项目").into());
                let title = format!("{} · {}", row.model_id, purpose_label(&row.purpose));
                let toggle = {
                    let (view, id) = (view.clone(), id.clone());
                    move |_: &ClickEvent, _: &mut Window, cx: &mut App| {
                        view.update(cx, |this, cx| {
                            this.expanded =
                                if this.expanded.as_deref() == Some(id.as_str()) { None } else { Some(id.clone()) };
                            cx.notify();
                        })
                    }
                };
                card(cx)
                    .child(
                        h_flex()
                            .id(SharedString::from(format!("req-{id}")))
                            .cursor_pointer()
                            .gap_2()
                            .justify_between()
                            .on_click(toggle)
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .child(div().text_sm().child(title))
                                    .child(note(format!("{} · {project}", clock(row.started_at)), cx)),
                            )
                            .child(
                                h_flex().gap_2().items_center().child(div().text_sm().child(money(row))).child(tag(
                                    state_tone(row),
                                    state_label(row),
                                    cx,
                                )),
                            ),
                    )
                    .when(open, |c| c.child(self.request_detail(row, view, cx)))
            })
            .collect();
        v_flex()
            .gap_2()
            .child(
                h_flex().gap_2().items_center().child(note(::djg_l10n::t!("按时间倒序，最新的在前"), cx)).child(
                    Button::new("cost-only-open")
                        .small()
                        .outline()
                        .selected(self.only_open)
                        .label(::djg_l10n::t!("只看待核对"))
                        .on_click({
                            let view = view.clone();
                            move |_, _, cx| {
                                view.update(cx, |this, cx| {
                                    this.only_open = !this.only_open;
                                    this.reload_requests(cx);
                                })
                            }
                        }),
                ),
            )
            .when_some(self.error.clone(), |body, error| body.child(hint(error, cx)))
            .children(rows)
            .when(self.requests_loaded && self.requests.is_empty(), |body| {
                body.child(hint(::djg_l10n::t!("这个范围内没有请求。"), cx))
            })
            .when(!self.requests_loaded, |body| body.child(note(::djg_l10n::t!("正在读取账本…"), cx)))
            .when(self.next.is_some(), |body| {
                let view = view.clone();
                body.child(
                    Button::new("cost-more")
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("查看更多"))
                        .on_click(move |_, _, cx| view.update(cx, |this, cx| this.more(cx))),
                )
            })
    }

    fn request_detail(&self, row: &RequestRow, view: &Entity<Self>, cx: &App) -> Div {
        let (wb, ledger) = {
            let core = &self.model.read(cx).core;
            (core.workbench.clone(), core.billing.clone())
        };
        let _: &Arc<Workbench> = &wb;
        let u = &row.usage;
        let mut lines: Vec<String> = Vec::new();
        lines.push(if row.has_usage {
            ::djg_l10n::t!(
                "输入 {input}（缓存命中 {read}，缓存写入 {write}）· 输出 {output}（含推理 {reasoning}）";
                input: kit::tokens(u.input_tokens), read: kit::tokens(u.cache_read_tokens), write: kit::tokens(u.cache_write_tokens),
                output: kit::tokens(u.output_tokens), reasoning: kit::tokens(u.reasoning_tokens)
            )
        } else {
            ::djg_l10n::t!("没有收到服务商的用量").to_owned()
        });
        lines.push(::djg_l10n::t!("第 {n} 次尝试 · 服务商 {provider}"; n: row.attempt, provider: row.provider_id));
        match &row.price {
            Some(price) => lines.push(::djg_l10n::t!(
                "单价版本 #{v}：每百万 Token {currency} 输入 {input} · 缓存读 {read} · 缓存写 {write} · 输出 {output}";
                v: row.price_version.unwrap_or_default(), currency: price.currency,
                input: micros_text(price.input), read: micros_text(price.cache_read),
                write: micros_text(price.cache_write), output: micros_text(price.output)
            )),
            None => lines.push(::djg_l10n::t!("当时没有为这个模型设置单价").to_owned()),
        }
        if let Some(code) = &row.anomaly {
            lines.push(::djg_l10n::t!("说明：{text}"; text: anomaly_label(code)));
        }
        let run = row.run_id.clone();
        let reconcilable = row.state == "uncertain" && row.currency.is_some();
        let id = row.request_id.clone();
        let reserved = row.reserved.zip(row.currency.clone()).map(|(units, c)| format_units(units, &c));
        v_flex()
            .gap_1()
            .children(lines.into_iter().map(|line| note(line, cx)))
            .child(
                h_flex()
                    .gap_2()
                    .when_some(run, |r, run| {
                        let view = view.clone();
                        r.child(
                            Button::new("cost-run")
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("看这次运行的全部请求"))
                                .on_click(move |_, _, cx| view.update(cx, |this, cx| this.show_run(run.clone(), cx))),
                        )
                    })
                    .when(reconcilable, |r| {
                        let view = view.clone();
                        r.child(
                            Button::new("cost-reconcile").small().outline().label(::djg_l10n::t!("核对金额")).on_click(
                                move |_, window, cx| {
                                    reconcile_prompt(
                                        ledger.clone(),
                                        view.clone(),
                                        id.clone(),
                                        reserved.clone().unwrap_or_default(),
                                        window,
                                        cx,
                                    )
                                },
                            ),
                        )
                    }),
            )
            .when_some(
                self.run_detail.as_ref().filter(|(id, _)| row.run_id.as_deref() == Some(id.as_str())),
                |c, (_, rows)| {
                    let currency = rows.iter().find_map(|r| r.currency.clone()).unwrap_or_default();
                    let total: i128 = rows
                        .iter()
                        .filter(|r| r.state == "settled" && r.currency.as_deref() == Some(&currency))
                        .filter_map(|r| r.amount)
                        .sum();
                    c.child(note(
                        ::djg_l10n::t!(
                            "这次运行共 {n} 次请求（含重试、标题、压缩和子任务），已结算 {currency} {amount}";
                            n: rows.len(), currency: currency, amount: format_units(total, &currency)
                        ),
                        cx,
                    ))
                    .children(rows.iter().map(|r| {
                        note(
                            format!(
                                "{} · {} · {} · #{} · {}",
                                clock(r.started_at),
                                r.model_id,
                                purpose_label(&r.purpose),
                                r.attempt,
                                money(r)
                            ),
                            cx,
                        )
                    }))
                },
            )
    }
}

/// 核对一笔待核对的请求：用户填入服务商账单上的实际金额，没扣费就填 0。
fn reconcile_prompt(
    ledger: Arc<djg_plugins::billing::BillingLedger>,
    view: Entity<CostCenter>,
    id: String,
    guess: String,
    window: &mut Window,
    cx: &mut App,
) {
    kit::prompt(
        window,
        cx,
        ::djg_l10n::t!("核对这笔请求"),
        ::djg_l10n::t!("填入服务商账单上的实际金额；确认没有扣费就填 0"),
        guess,
        ::djg_l10n::t!("确认"),
        move |value, _, cx| {
            let micros = parse_micros(&value).ok_or_else(|| ::djg_l10n::t!("请填写不小于 0 的金额。").to_owned())?;
            // 1 个货币单位 = 10^12 分子，金额按百万分之一货币单位填写
            ledger.reconcile(&id, Some(i128::from(micros) * 1_000_000))?;
            view.update(cx, |this, cx| this.refresh(cx));
            Ok(())
        },
    );
}

// ---- 模型效率 ----------------------------------------------------------------------------------

impl CostCenter {
    fn efficiency(&self, names: &HashMap<String, String>, cx: &App) -> Div {
        let Some(report) = &self.report else { return v_flex() };
        let stats = &report.stats;
        type Bucket<'a> = ((String, Option<String>), Vec<&'a Efficiency>);
        let mut groups: Vec<Bucket> = Vec::new();
        for e in &report.efficiency {
            let key = (e.task_id.clone(), e.project_id.clone());
            match groups.iter_mut().find(|(k, _)| *k == key) {
                Some((_, list)) => list.push(e),
                None => groups.push((key, vec![e])),
            }
        }
        v_flex()
            .gap_3()
            .child(
                card(cx)
                    .child(div().font_semibold().child(::djg_l10n::t!("自动化完成了多少工作")))
                    .child(note(
                        ::djg_l10n::t!(
                            "{runs} 次运行 · 涉及 {projects} 个项目 · 完成 {done} · 失败 {failed} · 跳过 {skipped} · 中断 {interrupted}";
                            runs: stats.runs, projects: stats.projects, done: stats.done, failed: stats.failed,
                            skipped: stats.skipped, interrupted: stats.interrupted
                        ),
                        cx,
                    ))
                    .child(note(
                        ::djg_l10n::t!(
                            "机器运行共 {duration}（不折算成人工节省）· 重试 {retries} 次，其中恢复 {recovered} 次";
                            duration: kit::duration_ms(stats.total_ms.max(0) as u64), retries: stats.retries, recovered: stats.retries_recovered
                        ),
                        cx,
                    ))
                    .child(note(
                        ::djg_l10n::t!("「完成」只表示 Agent 已回复；检查是否真正通过，请看每日汇总里的检查结果。"),
                        cx,
                    )),
            )
            .when(!report.repeated.is_empty(), |body| {
                body.child(section_title(::djg_l10n::t!("反复失败的任务"))).children(report.repeated.iter().map(|f| {
                    let name = names.get(&f.task_id).cloned().unwrap_or_else(|| f.task_id.clone());
                    let project = f.project_id.as_ref().and_then(|p| names.get(p).cloned()).unwrap_or_default();
                    let reason = f
                        .last_failure
                        .as_deref()
                        .and_then(FailureKind::parse)
                        .map_or(::djg_l10n::t!("未知原因"), FailureKind::label);
                    card(cx)
                        .child(div().text_sm().child(format!("{name} {project}")))
                        .child(note(::djg_l10n::t!("已连续失败 {n} 次 · 最近原因：{reason}"; n: f.consecutive, reason: reason), cx))
                }))
            })
            .child(section_title(::djg_l10n::t!("哪个模型更经济")))
            .child(hint(
                ::djg_l10n::t!(
                    "只在同一个任务、同一个项目里比较：全部尝试的费用 ÷ 最终成功的次数。样本不足 3 次或定价覆盖不到八成不排名。"
                ),
                cx,
            ))
            .children(groups.into_iter().map(|((task, project), mut list)| {
                let name = names.get(&task).cloned().unwrap_or(task);
                let project = project.as_ref().and_then(|p| names.get(p).cloned()).unwrap_or_default();
                list.sort_by_key(|e| {
                    let currency = e.cost.keys().next().cloned().unwrap_or_default();
                    (!e.rankable(), e.cost_per_success(&currency).unwrap_or(i128::MAX))
                });
                card(cx)
                    .child(div().text_sm().font_semibold().child(format!("{name} · {project}")))
                    .children(list.into_iter().map(|e| efficiency_row(e, cx)))
            }))
            .when(report.efficiency.is_empty(), |body| {
                body.child(hint(::djg_l10n::t!("这个范围内还没有可比较的自动化运行。"), cx))
            })
    }
}

fn efficiency_row(e: &Efficiency, cx: &App) -> Div {
    let model = e
        .model
        .as_ref()
        .map(|(provider, model)| format!("{provider} / {model}"))
        .unwrap_or_else(|| ::djg_l10n::t!("多个模型混用").to_owned());
    let currency = e.cost.keys().next().cloned();
    let per =
        currency.as_ref().and_then(|c| e.cost_per_success(c).map(|units| format!("{c} {}", format_units(units, c))));
    let median = e.median_ms.map(|ms| kit::duration_ms(ms.max(0) as u64));
    let verdict = if e.successes == 0 {
        ::djg_l10n::t!("暂无成功").to_owned()
    } else if !e.rankable() {
        ::djg_l10n::t!("样本不足，不排名").to_owned()
    } else {
        per.unwrap_or_default()
    };
    v_flex()
        .gap_0p5()
        .child(
            h_flex()
                .justify_between()
                .gap_2()
                .child(div().text_sm().min_w_0().child(model))
                .child(div().text_sm().font_semibold().child(verdict)),
        )
        .child(note(
            ::djg_l10n::t!(
                "样本 {runs} 次 · 成功率 {rate}% · 中位耗时 {median} · 定价覆盖 {covered}/{runs}";
                runs: e.runs, rate: (e.success_rate() * 100.0).round() as u32,
                median: median.unwrap_or_else(|| "-".into()), covered: e.priced_runs
            ),
            cx,
        ))
}

// ---- 预算与单价 --------------------------------------------------------------------------------

/// 用户在输入框里填的预算：`币种, 金额, stop|warn[, month][, UTC]`（只认这几个英文单词，各语言通用）。
struct BudgetText {
    currency: String,
    amount_micros: u64,
    mode: BudgetMode,
    period: BudgetPeriod,
    utc: bool,
}

fn budget_syntax_error() -> String {
    ::djg_l10n::t!("请按「币种, 金额, stop 或 warn」填写，例如 CNY, 20, stop；预算还可以加上 month（按月）和 UTC。")
        .to_owned()
}

/// `windowed` 为假时（单次运行、单个会话的上限）不接受周期和 UTC。
fn parse_budget(text: &str, windowed: bool) -> Result<BudgetText, String> {
    let parts: Vec<String> = text.split([',', '，']).map(|p| p.trim().to_lowercase()).collect();
    let [currency, amount, mode, extras @ ..] = parts.as_slice() else { return Err(budget_syntax_error()) };
    let currency = currency.to_uppercase();
    let mode = match mode.as_str() {
        "stop" => BudgetMode::Stop,
        "warn" => BudgetMode::Warn,
        _ => return Err(budget_syntax_error()),
    };
    let (mut period, mut utc) = (BudgetPeriod::Day, false);
    for extra in extras {
        match extra.as_str() {
            "month" if windowed => period = BudgetPeriod::Month,
            "day" if windowed => period = BudgetPeriod::Day,
            "utc" if windowed => utc = true,
            _ => return Err(budget_syntax_error()),
        }
    }
    if !valid_currency(&currency) {
        return Err(budget_syntax_error());
    }
    let amount_micros = parse_micros(amount).ok_or_else(budget_syntax_error)?;
    Ok(BudgetText { currency, amount_micros, mode, period, utc })
}

fn mode_word(mode: BudgetMode) -> &'static str {
    match mode {
        BudgetMode::Stop => "stop",
        BudgetMode::Warn => "warn",
    }
}

fn budget_text(currency: &str, amount_micros: u64, mode: BudgetMode, period: BudgetPeriod, utc: bool) -> String {
    let mut text = format!("{currency}, {}, {}", micros_text(amount_micros), mode_word(mode));
    if period == BudgetPeriod::Month {
        text.push_str(", month");
    }
    if utc {
        text.push_str(", UTC");
    }
    text
}

fn mode_label(mode: BudgetMode) -> &'static str {
    match mode {
        BudgetMode::Stop => ::djg_l10n::t!("超出就停止"),
        BudgetMode::Warn => ::djg_l10n::t!("只提醒"),
    }
}

impl CostCenter {
    fn budgets(&self, names: &HashMap<String, String>, view: &Entity<Self>, cx: &App) -> Div {
        let Some(report) = &self.report else { return v_flex() };
        let model = self.model.clone();
        let config = model.read(cx).core.config.get();
        let tasks = model.read(cx).core.schedules.list();

        // 新增预算先选范围，金额和周期在后面的输入框里填
        let mut targets: Vec<(String, BudgetScope, Option<String>)> =
            vec![(::djg_l10n::t!("全局").to_owned(), BudgetScope::Global, None)];
        for p in report.projects.iter().filter(|p| p.present).take(20) {
            let name = names.get(&p.id).cloned().unwrap_or_else(|| p.name.clone());
            targets.push((
                ::djg_l10n::t!("项目「{name}」"; name: name),
                BudgetScope::Project,
                Some(p.path.to_string_lossy().into_owned()),
            ));
        }
        let mut seen_groups = Vec::new();
        for task in &tasks {
            targets.push((
                ::djg_l10n::t!("自动化「{name}」"; name: task.name),
                BudgetScope::Automation,
                Some(task.id.clone()),
            ));
            if let Some(group) = &task.workflow
                && !seen_groups.contains(&group.id)
            {
                seen_groups.push(group.id.clone());
                targets.push((
                    ::djg_l10n::t!("检查组「{name}」"; name: group.name),
                    BudgetScope::Automation,
                    Some(group.id.clone()),
                ));
            }
        }
        let add_items: Vec<(String, bool, Pick)> = targets
            .into_iter()
            .map(|(label, scope, target)| {
                let model = model.clone();
                let title = label.clone();
                let action: Pick = Rc::new(move |window: &mut Window, cx: &mut App| {
                    new_budget(model.clone(), title.clone(), scope, target.clone(), window, cx);
                });
                (label, false, action)
            })
            .collect();

        let prices = effective_prices(&config);
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .justify_between()
                    .child(section_title(::djg_l10n::t!("金额预算")))
                    .child(dropdown("budget-add", ::djg_l10n::t!("新增预算"), add_items)),
            )
            .child(hint(
                ::djg_l10n::t!(
                    "stop（超出就停止）的预算容纳不下下一次请求的保守预估时，先收紧输出上限，仍然不够就不发；warn（只提醒）只在跨过 80% 和 100% 时通知。本机只能阻止新的请求，无法保证服务商最终扣款精确封顶。"
                ),
                cx,
            ))
            .children(report.budgets.iter().map(|status| budget_card(status, names, &model, cx)))
            .when(report.budgets.is_empty(), |body| body.child(hint(::djg_l10n::t!("还没有设置预算。"), cx)))
            .child(
                card(cx)
                    .child(limit_row(
                        "run-limit",
                        ::djg_l10n::t!("单次运行金额上限"),
                        config.billing.run_limit.clone(),
                        &model,
                        |cfg, limit| cfg.billing.run_limit = limit,
                        cx,
                    ))
                    .child(limit_row(
                        "session-limit",
                        ::djg_l10n::t!("单个会话金额上限"),
                        config.billing.session_limit.clone(),
                        &model,
                        |cfg, limit| cfg.billing.session_limit = limit,
                        cx,
                    )),
            )
            .child(
                h_flex()
                    .justify_between()
                    .child(section_title(::djg_l10n::t!("模型单价")))
                    .child(ModelPicker::new(
                        "bill-rate-model",
                        &model,
                        Button::new("bill-rate").small().outline().label(::djg_l10n::t!("设置模型单价")),
                        None,
                        {
                            let (model, view) = (model.clone(), view.clone());
                            move |selected, window, cx| {
                                if let Some(selected) = selected {
                                    edit_rate(model.clone(), view.clone(), selected, window, cx);
                                }
                            }
                        },
                    )),
            )
            .child(hint(
                ::djg_l10n::t!(
                    "单价自动来自 models.dev 价格库并按服务商与关键词匹配：高置信匹配直接计价，相近型号建议确认后采用；手动单价优先，没匹配到的模型显示「未计价」。本地模型可填 0。每次手动改价都会新增一个版本，历史请求不按新价重算。"
                ),
                cx,
            ))
            .children(prices.into_iter().map(|rate| price_card(rate, &model, view, cx)))
            .children(auto_price_rows(&config, &model, view, cx))
    }
}

/// 列出当前已配置模型里尚未手动设价的自动匹配结果：高置信已自动生效，猜测型号一键采用。
fn auto_price_rows(config: &Config, model: &Entity<Model>, view: &Entity<CostCenter>, cx: &App) -> Vec<AnyElement> {
    use djg_plugins::pricing::MatchKind;

    let catalog = model.read(cx).core.prices.clone();
    let mut exact_cards: Vec<AnyElement> = Vec::new();
    let mut guess_cards: Vec<AnyElement> = Vec::new();
    for p in model.read(cx).providers() {
        for info in &p.models {
            if config.billing.rate_for(&p.id, &info.id).is_some()
                || config.billing.mapping_for(&p.id, &info.id).is_some()
            {
                continue;
            }
            let Some(m) = catalog.lookup(&p.id, &p.base_url, &info.id) else { continue };
            let target = ModelRef::new(p.id.clone(), info.id.clone());
            let is_guess = m.kind == MatchKind::KeywordGuess;
            let label = if is_guess {
                ::djg_l10n::t!("建议参考 {src}"; src: m.source.as_str()).to_string()
            } else {
                ::djg_l10n::t!("自动计价中 · 参考 {src}"; src: m.source.as_str()).to_string()
            };
            let detail = ::djg_l10n::t!(
                "每百万 Token USD：输入 {input} · 缓存读 {read} · 缓存写 {write} · 输出 {output}"; input: micros_text(m.rate.input), read: micros_text(m.rate.cache_read),
                write: micros_text(m.rate.cache_write), output: micros_text(m.rate.output),
            );
            let (edit_m, edit_v, edit_t) = (model.clone(), view.clone(), target.clone());
            let mut row = h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border.opacity(0.5))
                .child(
                    v_flex()
                        .min_w_0()
                        .gap_0p5()
                        .child(div().text_xs().child(label).text_color(if is_guess {
                            cx.theme().muted_foreground
                        } else {
                            cx.theme().foreground
                        }))
                        .child(note(format!("{} — {detail}", target.label()), cx)),
                );
            if is_guess {
                let adopt_cfg_rate = m.rate.clone();
                row = row.child(
                    Button::new(SharedString::from(format!("rate-adopt-{}-{}", p.id, info.id)))
                        .xsmall()
                        .primary()
                        .label(::djg_l10n::t!("采用"))
                        .on_click({
                            let model = model.clone();
                            let view = view.clone();
                            let target = target.clone();
                            move |_, window, cx| {
                                let mut rate = adopt_cfg_rate.clone();
                                rate.provider_id = target.provider.clone();
                                rate.model_id = target.model.clone();
                                let t = target.clone();
                                update_config(&model, window, cx, move |cfg| {
                                    cfg.billing.prices.retain(|r| r.provider_id != t.provider || r.model_id != t.model);
                                    cfg.billing.prices.push(rate);
                                });
                                view.update(cx, |this, cx| this.refresh(cx));
                            }
                        }),
                );
            }
            row = row.child(
                Button::new(SharedString::from(format!("rate-auto-edit-{}-{}", p.id, info.id)))
                    .xsmall()
                    .ghost()
                    .label(::djg_l10n::t!("修改"))
                    .on_click(move |_, window, cx| {
                        edit_rate(edit_m.clone(), edit_v.clone(), edit_t.clone(), window, cx)
                    }),
            );
            let el = row.into_any_element();
            if is_guess {
                if guess_cards.len() < 20 {
                    guess_cards.push(el);
                }
            } else if exact_cards.len() < 40 {
                exact_cards.push(el);
            }
        }
    }
    let mut out = Vec::new();
    if !exact_cards.is_empty() || !guess_cards.is_empty() {
        out.push(
            card(cx)
                .child(note(::djg_l10n::t!("模型价格库自动匹配结果（USD，来自 models.dev）："), cx))
                .children(exact_cards)
                .children(guess_cards)
                .into_any_element(),
        );
    }
    out
}

/// 同一个模型只显示当前生效的那条（后加的覆盖先加的）。
fn effective_prices(config: &Config) -> Vec<ModelRate> {
    let mut seen: Vec<(&str, &str)> = Vec::new();
    let mut list = Vec::new();
    for rate in config.billing.prices.iter().rev() {
        if seen.contains(&(rate.provider_id.as_str(), rate.model_id.as_str())) {
            continue;
        }
        seen.push((rate.provider_id.as_str(), rate.model_id.as_str()));
        list.push(rate.clone());
    }
    list
}

fn price_card(rate: ModelRate, model: &Entity<Model>, view: &Entity<CostCenter>, cx: &App) -> Div {
    let selected = ModelRef::new(rate.provider_id.clone(), rate.model_id.clone());
    let key = format!("{}-{}", rate.provider_id, rate.model_id);
    let (edit_model, edit_view, edit_selected) = (model.clone(), view.clone(), selected.clone());
    let (delete_model, delete_view) = (model.clone(), view.clone());
    card(cx)
        .child(
            h_flex()
                .justify_between()
                .gap_2()
                .child(div().text_sm().min_w_0().child(format!("{} / {}", rate.provider_id, rate.model_id)))
                .child(
                    h_flex()
                        .gap_1()
                        .child(
                            Button::new(SharedString::from(format!("rate-edit-{key}")))
                                .small()
                                .ghost()
                                .label(::djg_l10n::t!("修改"))
                                .on_click(move |_, window, cx| {
                                    edit_rate(edit_model.clone(), edit_view.clone(), edit_selected.clone(), window, cx)
                                }),
                        )
                        .child(
                            Button::new(SharedString::from(format!("rate-del-{key}")))
                                .small()
                                .ghost()
                                .label(::djg_l10n::t!("删除"))
                                .on_click(move |_, window, cx| {
                                    let (model, view, selected) =
                                        (delete_model.clone(), delete_view.clone(), selected.clone());
                                    kit::confirm(
                                        window,
                                        cx,
                                        ::djg_l10n::t!("删除这个单价？"),
                                        ::djg_l10n::t!(
                                            "之后这个模型的请求显示「未计价」。已有的历史记录保留当时的单价。"
                                        ),
                                        ::djg_l10n::t!("删除"),
                                        true,
                                        move |window, cx| {
                                            let selected = selected.clone();
                                            update_config(&model, window, cx, move |cfg| {
                                                cfg.billing.prices.retain(|p| {
                                                    p.provider_id != selected.provider || p.model_id != selected.model
                                                });
                                            });
                                            view.update(cx, |this, cx| this.refresh(cx));
                                        },
                                    );
                                }),
                        ),
                ),
        )
        .child(note(
            ::djg_l10n::t!(
                "每百万 Token {currency}：输入 {input} · 缓存读 {read} · 缓存写 {write} · 输出 {output}{images}{date}";
                currency: rate.currency, input: micros_text(rate.input), read: micros_text(rate.cache_read),
                write: micros_text(rate.cache_write), output: micros_text(rate.output),
                images: if rate.images_as_input { ::djg_l10n::t!(" · 图片按输入计价") } else { "" },
                date: rate.confirmed_on.as_deref().map(|d| ::djg_l10n::t!(" · {d} 确认"; d: d)).unwrap_or_default()
            ),
            cx,
        ))
}

fn budget_card(status: &BudgetStatus, names: &HashMap<String, String>, model: &Entity<Model>, cx: &App) -> Div {
    let b = &status.budget;
    let target_name = |fallback: &str| {
        b.target
            .as_deref()
            .map(|t| names.get(t).cloned().unwrap_or_else(|| kit::dir_name(Path::new(t))))
            .unwrap_or_else(|| fallback.to_owned())
    };
    let scope = match b.scope {
        BudgetScope::Global => ::djg_l10n::t!("全局").to_owned(),
        BudgetScope::Project => ::djg_l10n::t!("项目 {name}"; name: target_name("")),
        BudgetScope::Automation => ::djg_l10n::t!("自动化 {name}"; name: target_name("")),
    };
    let period = match b.period {
        BudgetPeriod::Day => ::djg_l10n::t!("每日"),
        BudgetPeriod::Month => ::djg_l10n::t!("每月"),
    };
    let percent = status.percent();
    let tone = if percent >= 100 {
        Tone::Bad
    } else if percent >= 80 {
        Tone::Warn
    } else {
        Tone::Good
    };
    let (edit_model, delete_model) = (model.clone(), model.clone());
    let (edit, delete_id) = (b.clone(), b.id.clone());
    let key = b.id.clone();
    card(cx)
        .child(
            h_flex()
                .justify_between()
                .gap_2()
                .child(div().text_sm().font_semibold().child(format!("{scope} · {period}")))
                .child(tag(tone, format!("{percent}%"), cx)),
        )
        .child(note(
            ::djg_l10n::t!(
                "{window} 已占用 {used} / {limit} {currency} · {mode}{utc}";
                window: status.window, used: format_units(status.used, &b.currency),
                limit: format_units(status.limit(), &b.currency), currency: b.currency,
                mode: mode_label(b.mode), utc: if b.utc { " · UTC" } else { "" }
            ),
            cx,
        ))
        .child(
            h_flex()
                .gap_2()
                .child(
                    Button::new(SharedString::from(format!("budget-edit-{key}")))
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("修改"))
                        .on_click(move |_, window, cx| edit_budget(edit_model.clone(), edit.clone(), window, cx)),
                )
                .child(
                    Button::new(SharedString::from(format!("budget-del-{key}")))
                        .small()
                        .ghost()
                        .label(::djg_l10n::t!("删除"))
                        .on_click(move |_, window, cx| {
                            let (model, id) = (delete_model.clone(), delete_id.clone());
                            kit::confirm(
                                window,
                                cx,
                                ::djg_l10n::t!("删除这个预算？"),
                                ::djg_l10n::t!("已发生的费用记录不受影响。"),
                                ::djg_l10n::t!("删除"),
                                true,
                                move |window, cx| {
                                    let id = id.clone();
                                    update_config(&model, window, cx, move |cfg| remove_budget(cfg, &id));
                                },
                            );
                        }),
                ),
        )
}

/// 删掉一个预算；旧版的每日预算存在另一个字段里，一并清掉。
fn remove_budget(cfg: &mut Config, id: &str) {
    cfg.billing.budgets.retain(|b| b.id != id);
    if id == LEGACY_DAILY {
        cfg.billing.daily_limit = None;
    }
}

/// 单次运行、单个会话的金额上限：一行说明，设置与取消两个按钮。
fn limit_row(
    id: &'static str,
    title: &'static str,
    limit: Option<Limit>,
    model: &Entity<Model>,
    apply: fn(&mut Config, Option<Limit>),
    cx: &App,
) -> Div {
    let current = limit
        .as_ref()
        .map(|l| format!("{} {} · {}", l.currency, micros_text(l.amount_micros), mode_label(l.mode)))
        .unwrap_or_else(|| ::djg_l10n::t!("不限制").to_owned());
    let initial = limit
        .as_ref()
        .map(|l| budget_text(&l.currency, l.amount_micros, l.mode, BudgetPeriod::Day, false))
        .unwrap_or_default();
    let has_limit = limit.is_some();
    let (set_model, clear_model) = (model.clone(), model.clone());
    h_flex()
        .justify_between()
        .gap_2()
        .child(v_flex().child(div().text_sm().child(title)).child(note(current, cx)))
        .child(
            h_flex()
                .gap_1()
                .child(Button::new(id).small().outline().label(::djg_l10n::t!("设置")).on_click(
                    move |_, window, cx| {
                        let model = set_model.clone();
                        kit::prompt(
                            window,
                            cx,
                            title,
                            ::djg_l10n::t!("币种, 金额, stop 或 warn；例如 CNY, 5, stop"),
                            initial.clone(),
                            ::djg_l10n::t!("保存"),
                            move |value, window, cx| {
                                let parsed = parse_budget(&value, false)?;
                                let limit = Limit {
                                    currency: parsed.currency,
                                    amount_micros: parsed.amount_micros,
                                    mode: parsed.mode,
                                };
                                update_config(&model, window, cx, move |cfg| apply(cfg, Some(limit)));
                                Ok(())
                            },
                        );
                    },
                ))
                .when(has_limit, |row| {
                    row.child(
                        Button::new(SharedString::from(format!("{id}-clear")))
                            .small()
                            .ghost()
                            .label(::djg_l10n::t!("取消限制"))
                            .on_click(move |_, window, cx| {
                                update_config(&clear_model, window, cx, |cfg| apply(cfg, None))
                            }),
                    )
                }),
        )
}

/// 新增一个预算：范围已经选好，金额、模式、周期在输入框里填。
fn new_budget(
    model: Entity<Model>,
    title: String,
    scope: BudgetScope,
    target: Option<String>,
    window: &mut Window,
    cx: &mut App,
) {
    kit::prompt(
        window,
        cx,
        title.clone(),
        ::djg_l10n::t!("币种, 金额, stop 或 warn；可加 month（按月）、UTC。例如 CNY, 20, stop"),
        "CNY, ",
        ::djg_l10n::t!("保存"),
        move |value, window, cx| {
            let parsed = parse_budget(&value, true)?;
            let budget = Budget {
                id: djg_core::new_id(),
                name: title.clone(),
                scope,
                target: target.clone(),
                period: parsed.period,
                currency: parsed.currency,
                amount_micros: parsed.amount_micros,
                mode: parsed.mode,
                utc: parsed.utc,
            };
            update_config(&model, window, cx, move |cfg| cfg.billing.budgets.push(budget));
            Ok(())
        },
    );
}

fn edit_budget(model: Entity<Model>, existing: Budget, window: &mut Window, cx: &mut App) {
    let initial = budget_text(&existing.currency, existing.amount_micros, existing.mode, existing.period, existing.utc);
    kit::prompt(
        window,
        cx,
        existing.name.clone(),
        ::djg_l10n::t!("币种, 金额, stop 或 warn；可加 month（按月）、UTC。例如 CNY, 20, stop"),
        initial,
        ::djg_l10n::t!("保存"),
        move |value, window, cx| {
            let parsed = parse_budget(&value, true)?;
            let old = existing.clone();
            update_config(&model, window, cx, move |cfg| {
                let legacy = old.id == LEGACY_DAILY;
                // 旧版的每日预算改过一次就转成一条正式的预算
                remove_budget(cfg, &old.id);
                cfg.billing.budgets.push(Budget {
                    id: if legacy { djg_core::new_id() } else { old.id.clone() },
                    currency: parsed.currency,
                    amount_micros: parsed.amount_micros,
                    mode: parsed.mode,
                    period: parsed.period,
                    utc: parsed.utc,
                    ..old
                });
            });
            Ok(())
        },
    );
}

fn edit_rate(model: Entity<Model>, view: Entity<CostCenter>, selected: ModelRef, window: &mut Window, cx: &mut App) {
    let cfg = model.read(cx).core.config.get();
    let initial = cfg
        .billing
        .rate_for(&selected.provider, &selected.model)
        .cloned()
        .or_else(|| model.read(cx).core.billing.rate_for(&selected.provider, &selected.model))
        .or_else(|| {
            let base_url = model.read(cx).core.config.provider_base_url(&selected.provider);
            model.read(cx).core.prices.lookup(&selected.provider, &base_url, &selected.model).map(|m| m.rate)
        })
        .map(|p| {
            let mut text = format!(
                "{}, {}, {}, {}, {}",
                p.currency,
                micros_text(p.input),
                micros_text(p.cache_read),
                micros_text(p.cache_write),
                micros_text(p.output)
            );
            if p.images_as_input {
                text.push_str(", images");
            }
            text
        })
        .unwrap_or_default();
    kit::prompt(
        window,
        cx,
        ::djg_l10n::t!("每百万 Token 单价 · {}", selected.model),
        ::djg_l10n::t!("币种, 普通输入, 缓存读, 缓存写, 输出；图片也按输入计价就在末尾加「, images」。填 0 表示免费。"),
        initial,
        ::djg_l10n::t!("保存"),
        move |value, window, cx| {
            let bad = || ::djg_l10n::t!("请填写三字母币种和四个非负单价。").to_owned();
            let parts: Vec<&str> = value.split([',', '，']).map(str::trim).collect();
            let (currency, prices, images) = match parts.as_slice() {
                [c, a, b, d, e] => (c.to_uppercase(), [*a, *b, *d, *e], false),
                [c, a, b, d, e, flag] if flag.eq_ignore_ascii_case("images") => {
                    (c.to_uppercase(), [*a, *b, *d, *e], true)
                }
                _ => return Err(bad()),
            };
            if !valid_currency(&currency) {
                return Err(bad());
            }
            let parsed: Vec<u64> = prices.iter().filter_map(|p| parse_micros(p)).collect();
            let [input, cache_read, cache_write, output] = parsed.as_slice() else { return Err(bad()) };
            let rate = ModelRate {
                provider_id: selected.provider.clone(),
                model_id: selected.model.clone(),
                currency,
                input: *input,
                cache_read: *cache_read,
                cache_write: *cache_write,
                output: *output,
                confirmed_on: Some(Utc::now().with_timezone(&Local).format("%Y-%m-%d").to_string()),
                images_as_input: images,
            };
            let selected = selected.clone();
            update_config(&model, window, cx, move |cfg| {
                cfg.billing.mappings.retain(|m| m.provider_id != selected.provider || m.model_id != selected.model);
                cfg.billing.prices.retain(|p| p.provider_id != selected.provider || p.model_id != selected.model);
                cfg.billing.prices.push(rate);
            });
            view.update(cx, |this, cx| this.refresh(cx));
            Ok(())
        },
    );
}

#[cfg(test)]
mod tests {
    use super::{Tab, tabs_for_mode};

    #[test]
    fn 办公模式页签索引与预算页映射一致() {
        let work = tabs_for_mode(true);
        assert_eq!(work, [Tab::Overview, Tab::Requests, Tab::Budgets]);
        assert_eq!(work.iter().position(|tab| *tab == Tab::Budgets), Some(2));
        for &tab in work {
            let index = work.iter().position(|candidate| *candidate == tab).unwrap();
            assert_eq!(work.get(index), Some(&tab));
        }
        let code = tabs_for_mode(false);
        assert_eq!(code, [Tab::Overview, Tab::Requests, Tab::Efficiency, Tab::Budgets]);
        assert_eq!(code.iter().position(|tab| *tab == Tab::Budgets), Some(3));
        assert!(!work.contains(&Tab::Efficiency));
    }
}

#[cfg(test)]
mod cost_center_extra_tests {
    use std::collections::{BTreeMap, HashMap};

    use djg_core::schedule::{Schedule, Task, WorkflowMember};
    use djg_plugins::Config;
    use djg_plugins::billing::{
        Budget, BudgetMode, BudgetPeriod, BudgetScope, DailyLimit, LEGACY_DAILY, ModelRate, RequestRow,
    };
    use djg_plugins::workbench::Project;

    use super::{
        amounts_text, budget_text, cache_miss_label, clock, effective_prices, label_map, mode_label, mode_word, money,
        parse_budget, purpose_label, remove_budget, state_label, state_tone,
    };
    use crate::theme::Tone;

    fn row(state: &str, currency: Option<&str>, amount: Option<i128>, reserved: Option<i128>) -> RequestRow {
        RequestRow {
            request_id: "r1".into(),
            started_at: 0,
            state: state.into(),
            purpose: "chat".into(),
            attempt: 1,
            provider_id: "p".into(),
            model_id: "m".into(),
            project_id: None,
            project_name: None,
            session_id: None,
            root_session_id: None,
            run_id: None,
            task_id: None,
            currency: currency.map(str::to_string),
            amount,
            reserved,
            usage: Default::default(),
            has_usage: false,
            price_version: None,
            price: None,
            anomaly: None,
        }
    }

    fn rate(provider: &str, model: &str, input: u64) -> ModelRate {
        ModelRate {
            provider_id: provider.into(),
            model_id: model.into(),
            currency: "USD".into(),
            input,
            cache_read: input / 2,
            cache_write: input,
            output: input * 2,
            confirmed_on: None,
            images_as_input: false,
        }
    }

    #[test]
    fn budget_parser_accepts_fullwidth_commas_case_and_window_extras() {
        let parsed = parse_budget(" usd ， 12.345678 ， WARN ， month ， utc ", true).unwrap();
        assert_eq!(parsed.currency, "USD");
        assert_eq!(parsed.amount_micros, 12_345_678);
        assert_eq!(parsed.mode, BudgetMode::Warn);
        assert_eq!(parsed.period, BudgetPeriod::Month);
        assert!(parsed.utc);

        let text = budget_text(&parsed.currency, parsed.amount_micros, parsed.mode, parsed.period, parsed.utc);
        let roundtrip = parse_budget(&text, true).unwrap();
        assert_eq!(roundtrip.currency, parsed.currency);
        assert_eq!(roundtrip.amount_micros, parsed.amount_micros);
        assert_eq!(roundtrip.mode, parsed.mode);
        assert_eq!(roundtrip.period, parsed.period);
        assert_eq!(roundtrip.utc, parsed.utc);
    }

    #[test]
    fn budget_parser_rejects_invalid_syntax_and_disallowed_extras() {
        for bad in [
            "",
            "CNY, 10",
            "CNY, 10, maybe",
            "US, 10, stop",
            "US1, 10, stop",
            "CNY, -1, stop",
            "CNY, 1.1234567, stop",
            "CNY, abc, stop",
            "CNY, 10, stop, year",
        ] {
            assert!(parse_budget(bad, true).is_err(), "should reject {bad:?}");
        }
        for extra in ["month", "day", "utc"] {
            assert!(parse_budget(&format!("CNY, 10, stop, {extra}"), false).is_err());
        }
        assert!(parse_budget("CNY, 0, stop", false).is_ok());
        assert_eq!(mode_word(BudgetMode::Stop), "stop");
        assert_eq!(mode_word(BudgetMode::Warn), "warn");
        assert!(!mode_label(BudgetMode::Stop).is_empty());
    }

    #[test]
    fn amounts_text_skips_zero_entries_and_formats_sorted_currencies() {
        let mut map = BTreeMap::new();
        map.insert("USD".to_string(), 2_000_000_000_000i128);
        map.insert("JPY".to_string(), 0);
        map.insert("CNY".to_string(), 1_250_000_000_000i128);
        assert_eq!(amounts_text(&map), "CNY 1.25 · USD 2.00");
        assert_eq!(amounts_text(&BTreeMap::new()), "");
    }

    #[test]
    fn request_money_and_state_mappings_cover_priced_and_unpriced_rows() {
        let settled = row("settled", Some("CNY"), Some(1_230_000_000_000), None);
        assert_eq!(money(&settled), "CNY 1.23");
        assert_eq!(state_tone(&settled), Tone::Good);

        let reserved = row("reserved", Some("USD"), None, Some(2_500_000_000_000));
        assert!(money(&reserved).contains("USD 2.50"));
        assert_eq!(state_tone(&reserved), Tone::Info);

        let uncertain_priced = row("uncertain", Some("USD"), None, Some(1_000_000_000_000));
        assert_eq!(state_tone(&uncertain_priced), Tone::Warn);
        let uncertain_unpriced = row("uncertain", None, None, None);
        assert_eq!(state_tone(&uncertain_unpriced), Tone::Quiet);
        let uncertain_label = state_label(&uncertain_unpriced);
        assert!(uncertain_label == "未计价" || uncertain_label == "Unpriced", "label={uncertain_label}");

        let released_money = money(&row("released", Some("USD"), Some(1), Some(1)));
        assert!(released_money == "无费用" || released_money == "No charge", "money={released_money}");
        let settled_unpriced = money(&row("settled", Some("USD"), None, None));
        assert!(settled_unpriced == "未计价" || settled_unpriced == "Unpriced", "money={settled_unpriced}");
        assert!(!clock(0).is_empty());
    }

    #[test]
    fn label_map_disambiguates_duplicate_projects_and_keeps_first_group_name() {
        let projects = vec![
            Project { id: "p1".into(), path: "/tmp/alpha/same".into(), name: "same".into(), present: true },
            Project { id: "p2".into(), path: "/tmp/beta/same".into(), name: "same".into(), present: true },
            Project { id: "p3".into(), path: "/tmp/solo".into(), name: "solo".into(), present: true },
        ];
        let mut t1 = Task::new("任务一", "p", Schedule::Daily { hour: 9, minute: 0 }, 0);
        t1.id = "t1".into();
        t1.workflow = Some(WorkflowMember::new("g1", "检查组甲"));
        let mut t2 = Task::new("任务二", "p", Schedule::Daily { hour: 10, minute: 0 }, 0);
        t2.id = "t2".into();
        t2.workflow = Some(WorkflowMember::new("g1", "后出现的组名"));
        let names: HashMap<String, String> = label_map(&projects, &[t1, t2]);
        assert_ne!(names["p1"], names["p2"]);
        assert!(names["p1"].contains("alpha"));
        assert!(names["p2"].contains("beta"));
        assert_eq!(names["p3"], "solo");
        assert_eq!(names["t1"], "任务一");
        assert_eq!(names["g1"], "检查组甲");
    }

    #[test]
    fn effective_prices_and_budget_removal_keep_latest_and_clean_legacy() {
        let mut cfg = Config::default();
        cfg.billing.prices =
            vec![rate("p1", "m1", 10), rate("p1", "m2", 20), rate("p1", "m1", 99), rate("p2", "m1", 7)];
        let prices = effective_prices(&cfg);
        assert_eq!(prices.len(), 3);
        assert_eq!(prices.iter().find(|r| r.provider_id == "p1" && r.model_id == "m1").map(|r| r.input), Some(99));
        assert_eq!(cfg.billing.rate_for("p1", "m1").map(|r| r.input), Some(99));

        cfg.billing.daily_limit = Some(DailyLimit { currency: "CNY".into(), amount_micros: 1_000_000 });
        for id in ["b1", LEGACY_DAILY] {
            cfg.billing.budgets.push(Budget {
                id: id.into(),
                name: id.into(),
                scope: BudgetScope::Global,
                target: None,
                period: BudgetPeriod::Day,
                currency: "CNY".into(),
                amount_micros: 1_000_000,
                mode: BudgetMode::Stop,
                utc: false,
            });
        }
        remove_budget(&mut cfg, "b1");
        assert_eq!(cfg.billing.budgets.len(), 1);
        assert!(cfg.billing.daily_limit.is_some());
        remove_budget(&mut cfg, LEGACY_DAILY);
        assert!(cfg.billing.budgets.is_empty());
        assert!(cfg.billing.daily_limit.is_none());
    }

    #[test]
    fn labels_fall_back_or_return_localized_nonempty_text() {
        assert_eq!(purpose_label("custom_purpose"), "custom_purpose");
        assert!(!purpose_label("chat").is_empty());
        assert_eq!(cache_miss_label("some_future_reason"), cache_miss_label("other_unknown"));
        assert!(!cache_miss_label("compacted").is_empty());
    }
}
