//! 定时任务生命周期：按任务查看历史运行会话、累计成本、失败记录与存储占用。

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{Local, TimeZone as _};
use djg_core::VerificationGrade;
use djg_core::evidence::{CostSummary, RunEvidence, bound_evidence_index, list_run_evidence, run_record_agent_run_id};
use djg_core::schedule::{RunRecord, RunStatus};
use djg_plugins::billing::Filter;
use djg_plugins::storage;
use djg_plugins::workbench::runs::RunFilter;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;

use crate::kit::{self, card, hint, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::result_card::{ResultCardSeed, status_tone};
use crate::verification::grade_tag;

#[derive(Clone, Debug)]
pub struct LifecycleRun {
    pub key: String,
    pub run_id: Option<uuid::Uuid>,
    pub record: Option<RunRecord>,
    pub session_id: String,
    pub at_ms: i64,
    pub status: RunStatus,
    pub reason: String,
    pub grade: VerificationGrade,
}

#[derive(Clone, Debug)]
pub struct LifecycleData {
    pub task_name: String,
    pub runs: Vec<LifecycleRun>,
    pub failures: Vec<usize>,
    pub cost_text: String,
    pub cost_note: String,
    pub storage_bytes: u64,
    pub storage_sessions: usize,
}

/// 纯聚合：由运行列表、账本/证据成本与存储 map 得出生命周期汇总指标。
pub fn sum_storage_for_sessions(usage_map: &BTreeMap<String, u64>, session_ids: &BTreeSet<String>) -> (u64, usize) {
    let mut bytes = 0u64;
    let mut matched = 0usize;
    for id in session_ids {
        if let Some(b) = usage_map.get(id) {
            bytes += *b;
            matched += 1;
        }
    }
    (bytes, matched)
}

/// 纯匹配：从已缓存的证据列表里匹配严格属于本轮的证据（显式 run_id 精确相等；旧记录仅唯一可确认时采用）。
pub fn match_evidence_for_run(
    evidences: &[RunEvidence],
    session_id: &str,
    run_id: Option<uuid::Uuid>,
    status: RunStatus,
    at_ms: i64,
    finished_ms: Option<i64>,
) -> Option<usize> {
    bound_evidence_index(evidences, session_id, run_id, status, at_ms, finished_ms)
}

fn canonical_run_key(raw: &str) -> String {
    uuid::Uuid::parse_str(raw).map(|id| id.to_string()).unwrap_or_else(|_| raw.to_owned())
}

fn parse_status_str(s: Option<&str>) -> Option<RunStatus> {
    match s? {
        "done" => Some(RunStatus::Done),
        "failed" => Some(RunStatus::Failed),
        "interrupted" => Some(RunStatus::Interrupted),
        "running" => Some(RunStatus::Running),
        _ => None,
    }
}

fn sum_evidence_costs<'a>(costs: impl Iterator<Item = &'a CostSummary>) -> BTreeMap<String, i128> {
    let mut map = BTreeMap::new();
    for c in costs {
        *map.entry(c.currency.clone()).or_insert(0) += c.units;
    }
    map
}

fn format_ms(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string()).unwrap_or_default()
}

pub fn load_lifecycle(core: &djg_plugins::App, task_id: &str) -> LifecycleData {
    let Some(task) = core.schedules.get(task_id) else {
        return LifecycleData {
            task_name: task_id.to_owned(),
            runs: Vec::new(),
            failures: Vec::new(),
            cost_text: "—".into(),
            cost_note: ::djg_l10n::t!("任务已删除或不存在").to_string(),
            storage_bytes: 0,
            storage_sessions: 0,
        };
    };

    let mut runs: Vec<LifecycleRun> = Vec::new();
    let mut key_index: HashMap<String, usize> = HashMap::new();
    let mut push_run = |r: LifecycleRun| {
        if let Some(&ix) = key_index.get(&r.key) {
            if runs[ix].record.is_none() && r.record.is_some() {
                runs[ix].record = r.record;
            }
            return;
        }
        key_index.insert(r.key.clone(), runs.len());
        runs.push(r);
    };

    for r in task.recent_runs.iter().chain(&task.last_run) {
        let key = run_record_agent_run_id(r)
            .map(|id| id.to_string())
            .or_else(|| r.id.clone())
            .unwrap_or_else(|| format!("{}:{}", r.session_id, r.at));
        push_run(LifecycleRun {
            key,
            run_id: run_record_agent_run_id(r),
            record: Some(r.clone()),
            session_id: r.session_id.clone(),
            at_ms: r.at,
            status: r.status,
            reason: r.message.clone(),
            grade: VerificationGrade::Unverified,
        });
    }
    if let Ok(rows) = core.workbench.runs(&RunFilter { task_id: Some(task_id.to_owned()), ..RunFilter::default() }, 500)
    {
        for row in rows {
            // skipped 没有产生真实执行轮次，不能按 finished_at 显示成 Done
            if row.status.as_deref() == Some("skipped") {
                continue;
            }
            let status = parse_status_str(row.status.as_deref()).unwrap_or(if row.finished_at.is_some() {
                RunStatus::Done
            } else {
                RunStatus::Running
            });
            let reason = row.failure.clone().or(row.summary.clone()).unwrap_or_default();
            push_run(LifecycleRun {
                key: canonical_run_key(&row.run_id),
                run_id: uuid::Uuid::parse_str(&row.run_id).ok(),
                record: None,
                session_id: row.session_id.clone(),
                at_ms: row.started_at,
                status,
                reason,
                grade: VerificationGrade::Unverified,
            });
        }
    }
    runs.sort_by_key(|r| std::cmp::Reverse(r.at_ms));
    runs.truncate(300);

    // 按会话缓存证据文件列表，避免每个 run 都重扫目录
    let mut by_session: BTreeMap<String, Vec<RunEvidence>> = BTreeMap::new();
    let sids: BTreeSet<String> = runs.iter().map(|r| r.session_id.clone()).filter(|s| !s.is_empty()).collect();
    for sid in &sids {
        let list = list_run_evidence(&core.harness.artifact_dir(sid), Some(sid)).unwrap_or_default();
        by_session.insert(sid.clone(), list);
    }

    let mut matched_costs: Vec<CostSummary> = Vec::new();
    let mut seen_matched_ev: BTreeSet<uuid::Uuid> = BTreeSet::new();
    for run in &mut runs {
        let matched = by_session.get(&run.session_id).and_then(|list| {
            let target = run.record.as_ref().map(run_record_agent_run_id).unwrap_or(run.run_id);
            let (status, at_ms, finished_ms) =
                run.record.as_ref().map(|r| (r.status, r.at, r.finished_at)).unwrap_or((run.status, run.at_ms, None));
            match_evidence_for_run(list, &run.session_id, target, status, at_ms, finished_ms).map(|ix| &list[ix])
        });
        run.grade = matched
            .and_then(|e| e.verification.as_ref())
            .map(crate::verification::pure_verification_grade)
            .unwrap_or(VerificationGrade::Unverified);
        if let Some(ev) = matched {
            if run.reason.is_empty() {
                run.reason = ev
                    .failure
                    .map(|f| f.label().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| ev.termination_reason.clone());
            }
            if seen_matched_ev.insert(ev.run_id)
                && let Some(c) = ev.totals_with_subtasks.cost.as_ref().or(ev.cost.as_ref())
            {
                matched_costs.push(c.clone());
            }
        }
    }

    let failures: Vec<usize> = runs
        .iter()
        .enumerate()
        .filter_map(|(i, r)| matches!(r.status, RunStatus::Failed | RunStatus::Interrupted).then_some(i))
        .collect();

    let (cost_text, cost_note) = {
        match core.workbench.totals(&Filter { task_id: Some(task_id.to_owned()), ..Filter::default() }) {
            Ok(t) if !t.amounts.is_empty() => {
                let note = if t.unpriced > 0 {
                    ::djg_l10n::t!("账本累计成本（另有 {n} 次请求未计价）"; n: t.unpriced)
                } else {
                    ::djg_l10n::t!("账本已结算累计成本，按原币种汇总").to_string()
                };
                (kit::amounts_text(&t.amounts), note)
            }
            _ if !matched_costs.is_empty() => (
                kit::amounts_text(&sum_evidence_costs(matched_costs.iter())),
                ::djg_l10n::t!("按运行证据 cost 汇总估算").to_string(),
            ),
            _ => ("—".to_owned(), ::djg_l10n::t!("账本和证据中暂无费用记录").to_string()),
        }
    };

    let overview = storage::scan(&core.paths);
    let usage_map: BTreeMap<String, u64> = overview
        .sessions
        .into_iter()
        .map(|u| {
            let total = u.total();
            (u.id, total)
        })
        .collect();
    let (storage_bytes, storage_sessions) = sum_storage_for_sessions(&usage_map, &sids);

    LifecycleData { task_name: task.name, runs, failures, cost_text, cost_note, storage_bytes, storage_sessions }
}

pub fn open(model: Entity<Model>, task_id: String, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ScheduleHistoryDialog::new(model, task_id, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("历史与占用")))
            .w(px(880.))
            .h(px(700.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

struct ScheduleHistoryDialog {
    model: Entity<Model>,
    task_id: String,
    data: Option<LifecycleData>,
    loading: bool,
    generation: u64,
}

impl ScheduleHistoryDialog {
    fn new(model: Entity<Model>, task_id: String, cx: &mut Context<Self>) -> Self {
        let mut this = Self { model, task_id, data: None, loading: false, generation: 0 };
        this.reload(cx);
        this
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.generation += 1;
        let generation = self.generation;
        let core = self.model.read(cx).core.clone();
        let task_id = self.task_id.clone();
        cx.spawn(async move |this, cx| {
            let data = cx.background_executor().spawn(async move { load_lifecycle(&core, &task_id) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.data = Some(data);
                    this.loading = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn run_row(&self, ix: usize, run: &LifecycleRun, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let model = self.model.clone();
        let sid = run.session_id.clone();
        let seed = ResultCardSeed {
            session_id: run.session_id.clone(),
            run_id: run.run_id,
            task_id: Some(self.task_id.clone()),
            at_ms: run.at_ms,
            status: run.status,
            title: run.reason.chars().take(30).collect(),
        };
        v_flex()
            .gap_1()
            .p_2p5()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().text_xs().text_color(theme.muted_foreground).child(format_ms(run.at_ms)))
                    .child(tag(status_tone(run.status), run.status.label(), cx))
                    .child(grade_tag(run.grade, cx))
                    .child(div().flex_1())
                    .child(
                        Button::new(("lh-result", ix)).xsmall().outline().label(::djg_l10n::t!("结果卡片")).on_click(
                            move |_, window, cx| crate::result_card::open(model.clone(), seed.clone(), window, cx),
                        ),
                    )
                    .child(
                        Button::new(("lh-open", ix))
                            .xsmall()
                            .ghost()
                            .label(::djg_l10n::t!("打开会话"))
                            .disabled(sid.is_empty())
                            .on_click({
                                let model = self.model.clone();
                                move |_, window, cx| {
                                    if !sid.is_empty() {
                                        window.close_all_dialogs(cx);
                                        let s = sid.clone();
                                        model.update(cx, |m, cx| m.select(Some(s), cx));
                                    }
                                }
                            }),
                    ),
            )
            .when(!run.reason.is_empty(), |col| {
                col.child(div().text_xs().text_color(theme.muted_foreground).line_clamp(2).child(run.reason.clone()))
            })
            .into_any_element()
    }
}

impl Render for ScheduleHistoryDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let this = cx.entity();
        let body: AnyElement = match &self.data {
            None => v_flex()
                .p_8()
                .gap_3()
                .items_center()
                .child(Spinner::new().small())
                .child(hint(::djg_l10n::t!("正在后台统计历史运行、成本与存储占用…"), cx))
                .into_any_element(),
            Some(d) => {
                let kv = |name: &'static str, val: String| {
                    h_flex()
                        .gap_3()
                        .items_center()
                        .justify_between()
                        .child(div().text_sm().text_color(theme.muted_foreground).child(name))
                        .child(div().text_sm().child(val))
                };
                let summary = card(cx)
                    .gap_1()
                    .child(div().text_base().font_semibold().pb_1().child(d.task_name.clone()))
                    .child(kv(::djg_l10n::t!("运行次数"), d.runs.len().to_string()))
                    .child(kv(::djg_l10n::t!("累计成本"), d.cost_text.clone()))
                    .child(note(d.cost_note.clone(), cx))
                    .child(kv(::djg_l10n::t!("存储占用"), kit::file_size(d.storage_bytes)))
                    .child(note(
                        ::djg_l10n::t!("匹配到 {n} 个历史会话（含其子会话的 jsonl 与附件字节）"; n: d.storage_sessions),
                        cx,
                    ))
                    .into_any_element();

                let history = v_flex()
                    .gap_2()
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("历史运行（{n}）"; n: d.runs.len())))
                    .when(d.runs.is_empty(), |col| col.child(hint(::djg_l10n::t!("这个任务还没有运行记录"), cx)))
                    .children(d.runs.iter().enumerate().map(|(i, r)| self.run_row(i, r, cx)));

                let failures = v_flex()
                    .gap_2()
                    .pt_2()
                    .child(
                        div()
                            .text_sm()
                            .font_semibold()
                            .child(::djg_l10n::t!("失败与中断记录（{n}）"; n: d.failures.len())),
                    )
                    .when(d.failures.is_empty(), |col| col.child(hint(::djg_l10n::t!("没有失败或中断记录"), cx)))
                    .children(d.failures.iter().take(80).enumerate().map(|(ix, &ri)| {
                        let r = &d.runs[ri];
                        let sid = r.session_id.clone();
                        let model = self.model.clone();
                        h_flex()
                            .gap_2()
                            .items_center()
                            .p_2()
                            .rounded(px(8.))
                            .bg(theme.danger.opacity(0.06))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format_ms(r.at_ms)),
                            )
                            .child(tag(status_tone(r.status), r.status.label(), cx))
                            .child(div().flex_1().min_w_0().text_xs().truncate().child(if r.reason.is_empty() {
                                ::djg_l10n::t!("未记录具体原因").to_owned()
                            } else {
                                r.reason.clone()
                            }))
                            .when(!sid.is_empty(), |row| {
                                row.child(
                                    Button::new(("lh-fail-open", ix))
                                        .xsmall()
                                        .ghost()
                                        .label(::djg_l10n::t!("查看会话"))
                                        .on_click(move |_, window, cx| {
                                            window.close_all_dialogs(cx);
                                            model.update(cx, |m, cx| m.select(Some(sid.clone()), cx));
                                        }),
                                )
                            })
                            .into_any_element()
                    }));

                v_flex().gap_4().child(summary).child(history).child(failures).into_any_element()
            }
        };

        v_flex()
            .size_full()
            .child(
                h_flex()
                    .px_4()
                    .pt_4()
                    .pb_2()
                    .justify_between()
                    .items_center()
                    .child(note(::djg_l10n::t!("历史会话与运行记录按任务归集；打开会话可查看完整对话过程。"), cx))
                    .child(
                        Button::new("lh-refresh")
                            .small()
                            .outline()
                            .icon(IconName::RefreshCw)
                            .label(::djg_l10n::t!("刷新"))
                            .disabled(self.loading)
                            .on_click({
                                let this = this.clone();
                                move |_, _, cx| this.update(cx, |this, cx| this.reload(cx))
                            }),
                    ),
            )
            .child(div().flex_1().min_h_0().overflow_y_scrollbar().px_4().pb_4().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::{canonical_run_key, match_evidence_for_run, sum_storage_for_sessions};
    use djg_core::evidence::RunEvidence;
    use djg_core::schedule::RunStatus;
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn 历史去重键统一_uuid_格式() {
        let id = uuid::Uuid::now_v7();
        assert_eq!(canonical_run_key(&id.simple().to_string()), canonical_run_key(&id.to_string()));
    }

    #[test]
    fn 存储占用按会话map匹配求和无文件为零() {
        let mut map = BTreeMap::new();
        map.insert("s1".to_owned(), 100u64);
        map.insert("s2".to_owned(), 250u64);
        let mut ids = BTreeSet::new();
        ids.insert("s1".to_owned());
        ids.insert("s2".to_owned());
        ids.insert("missing".to_owned());
        assert_eq!(sum_storage_for_sessions(&map, &ids), (350, 2));
    }

    #[test]
    fn 证据匹配按运行号精确匹配且不回退时间最近() {
        let r1 = uuid::Uuid::new_v4();
        let r2 = uuid::Uuid::new_v4();
        let r3 = uuid::Uuid::new_v4();
        let e1 = RunEvidence {
            run_id: r1,
            session_id: "s".into(),
            started_at_ms: 100_000,
            finished_at_ms: 105_000,
            status: RunStatus::Done,
            ..Default::default()
        };
        let e2 = RunEvidence {
            run_id: r2,
            session_id: "s".into(),
            started_at_ms: 500_000,
            finished_at_ms: 505_000,
            status: RunStatus::Done,
            ..Default::default()
        };
        let list = vec![e1, e2];
        assert_eq!(match_evidence_for_run(&list, "s", Some(r2), RunStatus::Done, 0, None), Some(1));
        // 指定 r3（例如相隔一天的失败轮）无自身证据时绝不退回 r1/r2 的证据
        assert_eq!(match_evidence_for_run(&list, "s", Some(r3), RunStatus::Failed, 490_000, Some(590_000)), None);
        assert_eq!(
            match_evidence_for_run(&list, "other-session", Some(r1), RunStatus::Done, 100_000, Some(105_000)),
            None
        );
        // 旧记录：窗口内唯一且终态一致才采用；有歧义或终态不一致不用
        assert_eq!(match_evidence_for_run(&list, "s", None, RunStatus::Done, 100_000, Some(105_000)), Some(0));
        assert_eq!(match_evidence_for_run(&list, "s", None, RunStatus::Failed, 100_000, Some(105_000)), None);
        assert_eq!(match_evidence_for_run(&list, "s", None, RunStatus::Done, 100_000, Some(505_000)), None);
        assert_eq!(match_evidence_for_run(&[], "s", None, RunStatus::Done, 0, None), None);
    }
}
