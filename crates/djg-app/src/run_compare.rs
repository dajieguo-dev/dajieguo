//! 运行对比：对比同一任务（或同一会话）下两次运行的模型/策略、费用、耗时、修改文件差集与验证分级。

use std::collections::{BTreeSet, HashMap};

use chrono::{Local, TimeZone as _};
use djg_core::ModelRef;
use djg_core::evidence::VerificationGrade;
use djg_core::schedule::RunRecord;
use djg_core::schedule::RunStatus;
use djg_plugins::billing::Filter;
use djg_plugins::workbench::runs::RunFilter;

use crate::kit::{self, Pick, card, dropdown, hint, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::result_card::{merged_files, status_tone};
use crate::theme::Tone;
use crate::verification::grade_tag;
use gpui_kit::component::scroll::ScrollableElement as _;

#[derive(Clone, Debug, PartialEq)]
pub struct RunCompareInput {
    pub key: String,
    pub label: String,
    pub model: String,
    pub strategy: String,
    pub status: RunStatus,
    pub cost_units: Option<i128>,
    pub currency: String,
    pub duration_ms: Option<u64>,
    pub edited_files: Vec<String>,
    pub grade: VerificationGrade,
    pub verification_summary: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunComparison {
    /// B 相对 A 的费用差（单位与 A/B 相同的币种）；币种不同或缺费用时为 None。
    pub cost_diff_units: Option<i128>,
    pub currency: String,
    /// B 相对 A 的耗时差（毫秒）。
    pub duration_diff_ms: Option<i64>,
    pub only_a: Vec<String>,
    pub only_b: Vec<String>,
    pub both: Vec<String>,
    pub files_a: usize,
    pub files_b: usize,
    pub grade_changed: bool,
    pub model_changed: bool,
    pub strategy_changed: bool,
}

pub fn compare_runs(a: &RunCompareInput, b: &RunCompareInput) -> RunComparison {
    let (cost_diff_units, currency) = match (a.cost_units, b.cost_units) {
        (Some(x), Some(y)) if a.currency == b.currency && !a.currency.is_empty() => (Some(y - x), a.currency.clone()),
        _ => (None, String::new()),
    };
    let duration_diff_ms = match (a.duration_ms, b.duration_ms) {
        (Some(x), Some(y)) => Some(y as i64 - x as i64),
        _ => None,
    };
    let set_a: BTreeSet<&str> = a.edited_files.iter().map(String::as_str).collect();
    let set_b: BTreeSet<&str> = b.edited_files.iter().map(String::as_str).collect();
    let only_a: Vec<String> = set_a.difference(&set_b).map(|s| (*s).to_owned()).collect();
    let only_b: Vec<String> = set_b.difference(&set_a).map(|s| (*s).to_owned()).collect();
    let both: Vec<String> = set_a.intersection(&set_b).map(|s| (*s).to_owned()).collect();
    let files_a = set_a.len();
    let files_b = set_b.len();
    RunComparison {
        cost_diff_units,
        currency,
        duration_diff_ms,
        only_a,
        only_b,
        both,
        files_a,
        files_b,
        grade_changed: a.grade != b.grade,
        model_changed: a.model != b.model,
        strategy_changed: a.strategy != b.strategy,
    }
}

fn signed_money(units: i128, currency: &str) -> String {
    let sign = if units >= 0 { "+" } else { "-" };
    format!("{sign}{}", kit::money_units_text(units.saturating_abs(), currency))
}

fn signed_duration(ms: i64) -> String {
    let sign = if ms >= 0 { "+" } else { "-" };
    format!("{sign}{}", kit::duration_ms(ms.unsigned_abs()))
}

// ---- 候选分组与运行列表 ------------------------------------------------------------------------

#[derive(Clone)]
struct RunGroup {
    label: String,
    task_id: Option<String>,
    session_id: Option<String>,
}

#[derive(Clone)]
struct RunChoice {
    key: String,
    task_id: Option<String>,
    session_id: String,
    run_id: Option<uuid::Uuid>,
    record: Option<RunRecord>,
    at_ms: i64,
    status: RunStatus,
    label: String,
}

fn format_ms(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|t| t.format("%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

fn build_groups(model: &Entity<Model>, cx: &App) -> Vec<RunGroup> {
    let m = model.read(cx);
    let mut out = Vec::new();
    for task in m.core.schedules.list() {
        let has_runs = task.last_run.is_some() || !task.recent_runs.is_empty();
        if has_runs {
            out.push(RunGroup {
                label: ::djg_l10n::t!("定时：{name}"; name: task.name),
                task_id: Some(task.id),
                session_id: None,
            });
        }
    }
    for meta in m.sessions().iter().filter(|s| !s.is_child() && s.latest_run.is_some()) {
        out.push(RunGroup {
            label: ::djg_l10n::t!("会话：{title}"; title: djg_core::session::display_title(&meta.title)),
            task_id: None,
            session_id: Some(meta.id.clone()),
        });
    }
    out
}

fn load_group_runs(core: &djg_plugins::App, group: &RunGroup) -> Vec<RunChoice> {
    let mut out: Vec<RunChoice> = Vec::new();
    let mut seen_keys: HashMap<String, usize> = HashMap::new();
    let push = |out: &mut Vec<RunChoice>, seen: &mut HashMap<String, usize>, choice: RunChoice| {
        if let Some(&ix) = seen.get(&choice.key) {
            if out[ix].record.is_none() && choice.record.is_some() {
                out[ix].record = choice.record;
            }
            return;
        }
        seen.insert(choice.key.clone(), out.len());
        out.push(choice);
    };

    if let Some(tid) = &group.task_id {
        if let Some(task) = core.schedules.get(tid) {
            for r in task.recent_runs.iter().chain(&task.last_run) {
                let key = r.id.clone().unwrap_or_else(|| format!("at:{}", r.at));
                let label = format!("{} · {}", format_ms(r.at), r.status.label());
                push(
                    &mut out,
                    &mut seen_keys,
                    RunChoice {
                        key,
                        task_id: Some(tid.clone()),
                        session_id: r.session_id.clone(),
                        run_id: r.id.as_deref().and_then(|s| uuid::Uuid::parse_str(s).ok()),
                        record: Some(r.clone()),
                        at_ms: r.at,
                        status: r.status,
                        label,
                    },
                );
            }
        }
        if let Ok(rows) = core.workbench.runs(&RunFilter { task_id: Some(tid.clone()), ..RunFilter::default() }, 300) {
            for row in rows {
                let status = parse_status(row.status.as_deref()).unwrap_or(RunStatus::Done);
                let label = format!("{} · {}", format_ms(row.started_at), status.label());
                push(
                    &mut out,
                    &mut seen_keys,
                    RunChoice {
                        key: row.run_id.clone(),
                        task_id: Some(tid.clone()),
                        session_id: row.session_id.clone(),
                        run_id: uuid::Uuid::parse_str(&row.run_id).ok(),
                        record: None,
                        at_ms: row.started_at,
                        status,
                        label,
                    },
                );
            }
        }
    } else if let Some(sid) = &group.session_id {
        let mut run_times: HashMap<uuid::Uuid, i64> = HashMap::new();
        if let Ok(meta) = core.harness.read_session(sid, |ev| {
            if let Some(rid) = ev.run_id {
                run_times
                    .entry(rid)
                    .and_modify(|t| *t = (*t).min(ev.ts.timestamp_millis()))
                    .or_insert(ev.ts.timestamp_millis());
            }
        }) && let Some(latest) = &meta.latest_run
        {
            run_times
                .entry(latest.id)
                .and_modify(|t| *t = (*t).min(latest.started_at.timestamp_millis()))
                .or_insert(latest.started_at.timestamp_millis());
        }
        if let Ok(rows) = core.workbench.runs(&RunFilter::default(), 3000) {
            for row in rows.into_iter().filter(|r| r.session_id == *sid || r.root_session_id == *sid) {
                if let Ok(rid) = uuid::Uuid::parse_str(&row.run_id) {
                    run_times.entry(rid).or_insert(row.started_at);
                }
            }
        }
        let mut entries: Vec<(uuid::Uuid, i64)> = run_times.into_iter().collect();
        entries.sort_by_key(|(_, ts)| std::cmp::Reverse(*ts));
        for (rid, at_ms) in entries.into_iter().take(100) {
            let label = format!("{} · {}", format_ms(at_ms), rid.to_string().chars().take(8).collect::<String>());
            out.push(RunChoice {
                key: rid.to_string(),
                task_id: meta_task_id(core, sid),
                session_id: sid.clone(),
                run_id: Some(rid),
                record: None,
                at_ms,
                status: RunStatus::Done,
                label,
            });
        }
        return out;
    }

    out.sort_by_key(|c| std::cmp::Reverse(c.at_ms));
    out.truncate(150);
    for c in &mut out {
        let short = c.run_id.map(|u| u.to_string().chars().take(8).collect::<String>()).unwrap_or_default();
        if !short.is_empty() && !c.label.contains(&short) {
            c.label = format!("{} · {short}", c.label);
        }
    }
    out
}

fn meta_task_id(core: &djg_plugins::App, sid: &str) -> Option<String> {
    core.harness.cached_meta(sid).and_then(|m| m.schedule_task_id)
}

fn parse_status(s: Option<&str>) -> Option<RunStatus> {
    match s? {
        "done" => Some(RunStatus::Done),
        "failed" => Some(RunStatus::Failed),
        "interrupted" => Some(RunStatus::Interrupted),
        _ => None,
    }
}

fn load_compare_input(core: &djg_plugins::App, choice: &RunChoice) -> RunCompareInput {
    let harness = &core.harness;
    let sid = if !choice.session_id.is_empty() {
        choice.session_id.clone()
    } else {
        choice.record.as_ref().map(|r| r.session_id.clone()).unwrap_or_default()
    };
    // 只采用本轮明确对应的证据：有 run_id 精确匹配，否则由关联 RunRecord 严格匹配；缺证据不回退到最近一份
    let ev = if sid.is_empty() {
        None
    } else if let Some(rid) = choice.run_id {
        harness.run_evidence(&sid, rid).ok().flatten()
    } else if let Some(r) = choice.record.as_ref() {
        harness.task_run_evidence(r).ok().flatten()
    } else {
        None
    };

    let meta = if sid.is_empty() {
        None
    } else {
        harness.read_session(&sid, |_| {}).ok().or_else(|| harness.cached_meta(&sid))
    };
    let task =
        choice.task_id.as_deref().and_then(|id| core.schedules.get(id)).or_else(|| {
            meta.as_ref().and_then(|m| m.schedule_task_id.as_deref()).and_then(|id| core.schedules.get(id))
        });

    let model_str = meta
        .as_ref()
        .and_then(|m| m.model.clone())
        .or_else(|| task.as_ref().and_then(|t| t.model.clone()))
        .map(|m: ModelRef| format!("{}/{}", m.provider, m.model))
        .unwrap_or_else(|| ::djg_l10n::t!("未知模型").to_string());

    let strategy = match (&task, &meta) {
        (Some(t), _) => {
            ::djg_l10n::t!("{p} / {s} / {e} · {sch}"; p: t.permission_mode.label(), s: t.sandbox_mode.label(), e: t.reasoning_effort.unwrap_or_default().short_label(), sch: t.schedule.describe())
        }
        (None, Some(m)) => {
            ::djg_l10n::t!("{p} / {s} / {e}"; p: m.permission_mode.label(), s: m.sandbox_mode.label(), e: m.reasoning_effort.short_label())
        }
        _ => "—".to_owned(),
    };

    let status = ev
        .as_ref()
        .map(|e| e.status)
        .or_else(|| choice.record.as_ref().map(|r| r.status))
        .or_else(|| {
            let rid = choice.run_id?;
            let mut found = None;
            let _ = harness.read_session(&sid, |ev| {
                if ev.run_id == Some(rid)
                    && let djg_core::EventKind::TurnFinished { status, .. } = &ev.kind
                {
                    found = Some(*status);
                }
            });
            found
        })
        .unwrap_or(choice.status);
    let grade = ev
        .as_ref()
        .and_then(|e| e.verification.as_ref())
        .map(crate::verification::pure_verification_grade)
        .unwrap_or(VerificationGrade::Unverified);
    let verification_summary =
        ev.as_ref().and_then(|e| e.verification.as_ref()).map(|v| v.summary.clone()).unwrap_or_default();

    let duration_ms = ev
        .as_ref()
        .filter(|e| e.finished_at_ms > e.started_at_ms && e.started_at_ms > 0)
        .map(|e| (e.finished_at_ms - e.started_at_ms) as u64)
        .or_else(|| choice.record.as_ref().and_then(|r| r.finished_at.map(|f| (f - r.at).max(0) as u64)));

    let mut currency = String::new();
    let mut cost_units = ev.as_ref().and_then(|e| e.totals_with_subtasks.cost.as_ref().or(e.cost.as_ref())).map(|c| {
        currency = c.currency.clone();
        c.units
    });
    if cost_units.is_none() {
        let mut f = Filter::default();
        if let Some(rid) = choice.run_id {
            f.run_id = Some(rid.to_string());
        } else if !sid.is_empty() {
            f.root_session_id = Some(sid.clone());
        }
        if let Ok(totals) = core.workbench.totals(&f)
            && totals.amounts.len() == 1
            && let Some((cur, units)) = totals.amounts.into_iter().next()
        {
            currency = cur;
            cost_units = Some(units);
        }
    }

    let mut edited_files = ev.as_ref().map(merged_files).unwrap_or_default();
    if edited_files.is_empty() && !sid.is_empty() {
        // 无证据旧运行降级：从会话事件里的 Diff 结果统计这次运行修改过的文件
        let mut from_events = Vec::new();
        let rid = choice.run_id.or(ev.as_ref().map(|e| e.run_id));
        let _ = harness.read_session(&sid, |ev| {
            if rid.is_some() && ev.run_id != rid {
                return;
            }
            if let djg_core::EventKind::ToolResult {
                is_error,
                display: Some(djg_core::ToolDisplay::Diff { path, .. }),
                ..
            } = &ev.kind
                && !is_error
                && !from_events.contains(path)
            {
                from_events.push(path.clone());
            }
        });
        edited_files = from_events;
    }

    let time_label = format_ms(choice.at_ms);
    RunCompareInput {
        key: choice.key.clone(),
        label: format!("{time_label} · {}", status.label()),
        model: model_str,
        strategy,
        status,
        cost_units,
        currency,
        duration_ms,
        edited_files,
        grade,
        verification_summary,
    }
}

// ---- 对话框 UI ----------------------------------------------------------------------------------

pub fn open(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    open_with_seed(model, None, window, cx);
}

pub fn open_with_seed(
    model: Entity<Model>,
    seed: Option<crate::result_card::ResultCardSeed>,
    window: &mut Window,
    cx: &mut App,
) {
    let view = cx.new(|cx| RunCompareDialog::new(model, seed, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("运行记录对比")))
            .w(px(960.))
            .h(px(700.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

struct RunCompareDialog {
    model: Entity<Model>,
    groups: Vec<RunGroup>,
    group_ix: usize,
    runs: Vec<RunChoice>,
    loading_runs: bool,
    runs_gen: u64,
    a_ix: usize,
    b_ix: usize,
    pair: Option<(RunCompareInput, RunCompareInput)>,
    loading_pair: bool,
    pair_gen: u64,
}

impl RunCompareDialog {
    fn new(model: Entity<Model>, seed: Option<crate::result_card::ResultCardSeed>, cx: &mut Context<Self>) -> Self {
        let groups = build_groups(&model, cx);
        let mut group_ix = 0usize;
        if let Some(seed) = &seed {
            if let Some(tid) = &seed.task_id
                && let Some(ix) = groups.iter().position(|g| g.task_id.as_deref() == Some(tid.as_str()))
            {
                group_ix = ix;
            } else if let Some(ix) =
                groups.iter().position(|g| g.session_id.as_deref() == Some(seed.session_id.as_str()))
            {
                group_ix = ix;
            }
        }
        let mut this = Self {
            model,
            groups,
            group_ix,
            runs: Vec::new(),
            loading_runs: false,
            runs_gen: 0,
            a_ix: 0,
            b_ix: 1,
            pair: None,
            loading_pair: false,
            pair_gen: 0,
        };
        this.load_runs(cx);
        this
    }

    fn load_runs(&mut self, cx: &mut Context<Self>) {
        let Some(group) = self.groups.get(self.group_ix).cloned() else { return };
        self.loading_runs = true;
        self.runs_gen += 1;
        let generation = self.runs_gen;
        let core = self.model.read(cx).core.clone();
        cx.spawn(async move |this, cx| {
            let runs = cx.background_executor().spawn(async move { load_group_runs(&core, &group) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.runs_gen != generation {
                    return;
                }
                this.runs = runs;
                this.a_ix = 0;
                this.b_ix = if this.runs.len() > 1 { 1 } else { 0 };
                this.loading_runs = false;
                this.load_pair(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn load_pair(&mut self, cx: &mut Context<Self>) {
        self.pair = None;
        if self.runs.is_empty() || self.a_ix >= self.runs.len() || self.b_ix >= self.runs.len() {
            cx.notify();
            return;
        }
        self.loading_pair = true;
        self.pair_gen += 1;
        let generation = self.pair_gen;
        let core = self.model.read(cx).core.clone();
        let a = self.runs[self.a_ix].clone();
        let b = self.runs[self.b_ix].clone();
        cx.spawn(async move |this, cx| {
            let pair = cx
                .background_executor()
                .spawn(async move { (load_compare_input(&core, &a), load_compare_input(&core, &b)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.pair_gen == generation {
                    this.pair = Some(pair);
                    this.loading_pair = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn run_dropdown(&self, id: &'static str, current: usize, is_a: bool, this: Entity<Self>) -> AnyElement {
        let items: Vec<(String, bool, Pick)> = self
            .runs
            .iter()
            .enumerate()
            .map(|(ix, r)| {
                let this = this.clone();
                let pick: Pick = std::rc::Rc::new(move |_, cx| {
                    this.update(cx, |this, cx| {
                        if is_a {
                            this.a_ix = ix;
                        } else {
                            this.b_ix = ix;
                        }
                        this.load_pair(cx);
                    });
                });
                (r.label.clone(), ix == current, pick)
            })
            .collect();
        let label = self
            .runs
            .get(current)
            .map(|r| r.label.clone())
            .unwrap_or_else(|| ::djg_l10n::t!("没有可对比的运行").to_string());
        dropdown(id, label, items).into_any_element()
    }
}

impl Render for RunCompareDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let this = cx.entity();
        let group_items: Vec<(String, bool, Pick)> = self
            .groups
            .iter()
            .enumerate()
            .map(|(ix, g)| {
                let this = this.clone();
                let pick: Pick = std::rc::Rc::new(move |_, cx| {
                    this.update(cx, |this, cx| {
                        this.group_ix = ix;
                        this.pair = None;
                        this.load_runs(cx);
                    });
                });
                (g.label.clone(), ix == self.group_ix, pick)
            })
            .collect();
        let group_label = self
            .groups
            .get(self.group_ix)
            .map(|g| g.label.clone())
            .unwrap_or_else(|| ::djg_l10n::t!("暂无可对比的任务或会话").to_string());

        let header = v_flex()
            .gap_2()
            .p_4()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .child(
                        div().w(px(80.)).text_sm().text_color(theme.muted_foreground).child(::djg_l10n::t!("对比范围")),
                    )
                    .child(dropdown("rc-group", group_label, group_items)),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_center()
                    .flex_wrap()
                    .child(div().text_sm().font_medium().child(::djg_l10n::t!("运行 A")))
                    .child(self.run_dropdown("rc-run-a", self.a_ix, true, this.clone()))
                    .child(div().text_sm().font_medium().ml_2().child(::djg_l10n::t!("运行 B")))
                    .child(self.run_dropdown("rc-run-b", self.b_ix, false, this.clone())),
            )
            .child(note(
                ::djg_l10n::t!(
                    "可选同一任务的不同历史运行（例如不同模型或策略跑出来的），并排比较费用、耗时、修改文件与验证结果。"
                ),
                cx,
            ));

        let body: AnyElement = if self.loading_runs {
            v_flex().p_8().child(hint(::djg_l10n::t!("正在加载运行列表…"), cx)).into_any_element()
        } else if self.runs.len() < 2 {
            v_flex()
                .p_8()
                .child(hint(::djg_l10n::t!("这个范围下不足两次运行，换一个有多次历史运行的任务或会话再对比。"), cx))
                .into_any_element()
        } else if let Some((a, b)) = &self.pair {
            self.render_pair(a, b, cx)
        } else {
            v_flex().p_8().child(hint(::djg_l10n::t!("正在读取两次运行的证据与账本…"), cx)).into_any_element()
        };

        v_flex().size_full().child(header).child(div().flex_1().min_h_0().overflow_y_scrollbar().p_4().child(body))
    }
}

impl RunCompareDialog {
    fn render_pair(&self, a: &RunCompareInput, b: &RunCompareInput, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let cmp = compare_runs(a, b);
        let label = |text: String| {
            div().w(px(120.)).flex_shrink_0().text_sm().font_medium().text_color(theme.muted_foreground).child(text)
        };
        let cell = |text: String| div().flex_1().min_w_0().text_sm().child(text);
        let row4 = |name: String, va: AnyElement, vb: AnyElement, vd: AnyElement| {
            h_flex()
                .gap_3()
                .py_2()
                .items_start()
                .border_b_1()
                .border_color(theme.border.opacity(0.5))
                .child(label(name))
                .child(va)
                .child(vb)
                .child(vd)
        };

        let money_of = |input: &RunCompareInput| {
            input
                .cost_units
                .map(|u| {
                    crate::routing_bar::money_text(&djg_core::billing::Money {
                        units: u,
                        currency: input.currency.clone(),
                    })
                })
                .unwrap_or_else(|| "—".to_owned())
        };
        let dur_of =
            |input: &RunCompareInput| input.duration_ms.map(kit::duration_ms).unwrap_or_else(|| "—".to_owned());

        let cost_diff = match cmp.cost_diff_units {
            Some(d) => signed_money(d, &cmp.currency),
            None => ::djg_l10n::t!("不可直接相减").to_string(),
        };
        let dur_diff = cmp.duration_diff_ms.map(signed_duration).unwrap_or_else(|| "—".to_owned());
        let file_count_diff = (cmp.files_b as i64) - (cmp.files_a as i64);
        let file_diff_text =
            if file_count_diff >= 0 { format!("+{file_count_diff}") } else { file_count_diff.to_string() };

        let table = card(cx)
            .gap_0()
            .p_3()
            .child(
                h_flex()
                    .gap_3()
                    .pb_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .w(px(120.))
                            .flex_shrink_0()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child(::djg_l10n::t!("对比项")),
                    )
                    .child(div().flex_1().text_sm().font_semibold().child(a.label.clone()))
                    .child(div().flex_1().text_sm().font_semibold().child(b.label.clone()))
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child(::djg_l10n::t!("差异（B 相对 A）")),
                    ),
            )
            .child(row4(
                ::djg_l10n::t!("模型").to_owned(),
                cell(a.model.clone()).into_any_element(),
                cell(b.model.clone()).into_any_element(),
                cell(if cmp.model_changed { ::djg_l10n::t!("不同模型") } else { ::djg_l10n::t!("相同") }.to_owned())
                    .into_any_element(),
            ))
            .child(row4(
                ::djg_l10n::t!("策略 / 配置").to_owned(),
                cell(a.strategy.clone()).into_any_element(),
                cell(b.strategy.clone()).into_any_element(),
                cell(if cmp.strategy_changed { ::djg_l10n::t!("配置不同") } else { ::djg_l10n::t!("相同") }.to_owned())
                    .into_any_element(),
            ))
            .child(row4(
                ::djg_l10n::t!("执行状态").to_owned(),
                div().flex_1().child(tag(status_tone(a.status), a.status.label(), cx)).into_any_element(),
                div().flex_1().child(tag(status_tone(b.status), b.status.label(), cx)).into_any_element(),
                div().flex_1().into_any_element(),
            ))
            .child(row4(
                ::djg_l10n::t!("验证分级").to_owned(),
                div().flex_1().child(grade_tag(a.grade, cx)).into_any_element(),
                div().flex_1().child(grade_tag(b.grade, cx)).into_any_element(),
                div()
                    .flex_1()
                    .child(tag(
                        if cmp.grade_changed { Tone::Warn } else { Tone::Quiet },
                        if cmp.grade_changed {
                            ::djg_l10n::t!("分级已变化")
                        } else {
                            ::djg_l10n::t!("分级未变")
                        },
                        cx,
                    ))
                    .into_any_element(),
            ))
            .child(row4(
                ::djg_l10n::t!("验证摘要").to_owned(),
                cell(if a.verification_summary.is_empty() { "—".into() } else { a.verification_summary.clone() })
                    .into_any_element(),
                cell(if b.verification_summary.is_empty() { "—".into() } else { b.verification_summary.clone() })
                    .into_any_element(),
                div().flex_1().into_any_element(),
            ))
            .child(row4(
                ::djg_l10n::t!("费用").to_owned(),
                cell(money_of(a)).into_any_element(),
                cell(money_of(b)).into_any_element(),
                cell(cost_diff).into_any_element(),
            ))
            .child(row4(
                ::djg_l10n::t!("耗时").to_owned(),
                cell(dur_of(a)).into_any_element(),
                cell(dur_of(b)).into_any_element(),
                cell(dur_diff).into_any_element(),
            ))
            .child(row4(
                ::djg_l10n::t!("修改文件数").to_owned(),
                cell(cmp.files_a.to_string()).into_any_element(),
                cell(cmp.files_b.to_string()).into_any_element(),
                cell(file_diff_text).into_any_element(),
            ));

        let file_col = |title: String, files: Vec<String>, col_id: usize| {
            let ws = self
                .groups
                .get(self.group_ix)
                .and_then(|g| g.session_id.as_deref())
                .and_then(|sid| self.model.read(cx).core.harness.cached_meta(sid))
                .map(|m| m.workspace.clone());
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_1()
                .p_3()
                .rounded(px(8.))
                .border_1()
                .border_color(theme.border)
                .child(div().text_sm().font_semibold().child(title))
                .when(files.is_empty(), |col| col.child(note(::djg_l10n::t!("（空）"), cx)))
                .children(files.into_iter().take(50).enumerate().map(move |(i, f)| {
                    let full = {
                        let p = std::path::Path::new(&f);
                        if p.is_absolute() { p.to_path_buf() } else { ws.clone().unwrap_or_default().join(p) }
                    };
                    div()
                        .id(("cmp-file", col_id * 1000 + i))
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .truncate()
                        .text_color(theme.link)
                        .cursor_pointer()
                        .hover(|s| s.underline())
                        .on_click(move |_, _, cx| cx.open_with_system(&full))
                        .child(f)
                }))
        };

        v_flex()
            .gap_4()
            .child(table)
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(file_col(::djg_l10n::t!("仅 A 修改（{n}）"; n: cmp.only_a.len()), cmp.only_a.clone(), 0))
                    .child(file_col(::djg_l10n::t!("仅 B 修改（{n}）"; n: cmp.only_b.len()), cmp.only_b.clone(), 1))
                    .child(file_col(::djg_l10n::t!("共同修改（{n}）"; n: cmp.both.len()), cmp.both.clone(), 2)),
            )
            .child(note(
                ::djg_l10n::t!("费用取运行证据成本（无证据时取账本同币种金额）；模型取自会话或任务当前记录模型。"),
                cx,
            ))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{RunChoice, RunCompareInput, compare_runs, load_compare_input};
    use djg_core::VerificationGrade;
    use djg_core::schedule::RunStatus;

    fn input(
        key: &str,
        files: &[&str],
        cost: Option<i128>,
        cur: &str,
        dur: Option<u64>,
        grade: VerificationGrade,
    ) -> RunCompareInput {
        RunCompareInput {
            key: key.into(),
            label: key.into(),
            model: "m".into(),
            strategy: "s".into(),
            status: RunStatus::Done,
            cost_units: cost,
            currency: cur.into(),
            duration_ms: dur,
            edited_files: files.iter().map(|s| (*s).to_owned()).collect(),
            grade,
            verification_summary: String::new(),
        }
    }

    #[test]
    fn 文件差集去重正确() {
        let a = input("a", &["x", "y", "y"], None, "", None, VerificationGrade::Unverified);
        let b = input("b", &["y", "z"], None, "", None, VerificationGrade::Unverified);
        let cmp = compare_runs(&a, &b);
        assert_eq!(cmp.only_a, vec!["x"]);
        assert_eq!(cmp.only_b, vec!["z"]);
        assert_eq!(cmp.both, vec!["y"]);
        assert_eq!((cmp.files_a, cmp.files_b), (2, 2));
        assert!(!cmp.grade_changed);
    }

    #[test]
    fn 费用差耗时差与币种边界() {
        let a = input("a", &[], Some(1_000), "USD", Some(2000), VerificationGrade::Passed);
        let b = input("b", &[], Some(3_500), "USD", Some(1500), VerificationGrade::Failed);
        let cmp = compare_runs(&a, &b);
        assert_eq!(cmp.cost_diff_units, Some(2_500));
        assert_eq!(cmp.currency, "USD");
        assert_eq!(cmp.duration_diff_ms, Some(-500));
        assert!(cmp.grade_changed);

        let c = input("c", &[], Some(10), "CNY", None, VerificationGrade::Unverified);
        let cmp2 = compare_runs(&a, &c);
        assert_eq!(cmp2.cost_diff_units, None);
        assert_eq!(cmp2.duration_diff_ms, None);
        assert!(cmp2.grade_changed);
    }

    #[test]
    fn 运行对比缺证据轮不按时间借用上一轮证据() {
        use djg_core::evidence::{RunEvidence, VerificationReport};

        let (_rig, core) = crate::testkit::boot(&[]);
        let sid = format!("sess-{}", djg_core::new_id());
        let r1 = uuid::Uuid::now_v7();
        let r2 = uuid::Uuid::now_v7();
        let base = chrono::Local::now().timestamp_millis() - 86_400_000;
        core.harness
            .save_run_evidence(&RunEvidence {
                session_id: sid.clone(),
                run_id: r1,
                status: RunStatus::Done,
                verification: Some(VerificationReport::passed("round1 ok", Vec::new())),
                started_at_ms: base,
                finished_at_ms: base + 2_000,
                edited_files: vec!["a.rs".into()],
                ..Default::default()
            })
            .unwrap();

        let c1 = RunChoice {
            key: "r1".into(),
            task_id: None,
            session_id: sid.clone(),
            run_id: Some(r1),
            record: None,
            at_ms: base,
            status: RunStatus::Done,
            label: "r1".into(),
        };
        let c2 = RunChoice {
            key: "r2".into(),
            task_id: None,
            session_id: sid.clone(),
            run_id: Some(r2),
            record: None,
            at_ms: base + 86_400_000,
            status: RunStatus::Failed,
            label: "r2".into(),
        };
        let a = load_compare_input(&core, &c1);
        let b = load_compare_input(&core, &c2);
        assert_eq!(a.grade, VerificationGrade::Passed);
        assert_eq!(a.edited_files, vec!["a.rs"]);
        assert_eq!(b.grade, VerificationGrade::Unverified);
        assert!(b.edited_files.is_empty());
        assert!(b.verification_summary.is_empty());
        core.harness.shutdown();
    }
}
