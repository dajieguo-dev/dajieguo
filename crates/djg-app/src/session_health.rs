//! 会话健康检查（异常退出、日志损坏、附件缺失、待处理消息）与会话详情汇总。

use std::collections::{BTreeSet, HashSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use chrono::{Local, TimeZone as _};
use djg_core::evidence::{CostSummary, RunEvidence, list_run_evidence};
use djg_core::schedule::RunStatus;
use djg_core::{EventKind, Harness, SessionMeta, ToolDisplay};
use djg_plugins::billing::Filter;
use djg_plugins::storage::{self, SessionUsage};
use djg_plugins::workbench::runs::RunFilter;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;

use crate::kit::{self, Segmented, card, hint, note, section, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthLevel {
    Ok,
    Warn,
    Error,
}

impl HealthLevel {
    pub fn tone(self) -> Tone {
        match self {
            Self::Ok => Tone::Good,
            Self::Warn => Tone::Warn,
            Self::Error => Tone::Bad,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => ::djg_l10n::t!("正常"),
            Self::Warn => ::djg_l10n::t!("需注意"),
            Self::Error => ::djg_l10n::t!("异常"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthKind {
    AbnormalExit,
    LogCorruption,
    MissingAttachments,
    PendingMessages,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HealthItem {
    pub kind: HealthKind,
    pub level: HealthLevel,
    pub title: &'static str,
    pub detail: String,
}

/// 健康评估的原始输入（采集层在后台线程填好，评估本身不碰磁盘）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HealthRaw {
    pub busy: bool,
    pub last_run_status: Option<RunStatus>,
    pub last_run_finished: bool,
    pub last_run_failure: Option<String>,
    pub storage_needs_repair: bool,
    pub jsonl_exists: bool,
    pub jsonl_bad_lines: usize,
    pub jsonl_first_bad_line: Option<usize>,
    pub jsonl_total_lines: usize,
    pub expected_attachment_bytes: u64,
    pub artifact_dir_exists: bool,
    pub referenced_checkpoints: usize,
    pub missing_checkpoints: usize,
    pub queued_count: usize,
    pub queue_paused: bool,
    pub waiting_approvals: usize,
}

pub fn evaluate_health(raw: &HealthRaw) -> Vec<HealthItem> {
    // 1. 异常退出：没在跑的会话记录里最近一轮是失败/中断，或记录仍写「运行中」但进程内已无运行（软件退出留下），或存储标记待修复。
    let abnormal_exit = if raw.busy {
        HealthItem {
            kind: HealthKind::AbnormalExit,
            level: HealthLevel::Ok,
            title: ::djg_l10n::t!("异常退出"),
            detail: ::djg_l10n::t!("会话正在运行中").to_string(),
        }
    } else if raw.storage_needs_repair
        || matches!(raw.last_run_status, Some(RunStatus::Failed | RunStatus::Interrupted))
        || (raw.last_run_status == Some(RunStatus::Running) && !raw.last_run_finished)
    {
        let status_text = raw
            .last_run_status
            .map(|s| {
                if s == RunStatus::Running && !raw.last_run_finished {
                    RunStatus::Interrupted.label()
                } else {
                    s.label()
                }
            })
            .unwrap_or("—");
        let detail = match &raw.last_run_failure {
            Some(f) if !f.is_empty() => {
                ::djg_l10n::t!("最近一次运行状态：{status}（{reason}）"; status: status_text, reason: f.as_str())
            }
            _ => ::djg_l10n::t!("最近一次运行状态：{status}"; status: status_text),
        };
        HealthItem {
            kind: HealthKind::AbnormalExit,
            level: HealthLevel::Error,
            title: ::djg_l10n::t!("异常退出"),
            detail,
        }
    } else {
        let detail = match raw.last_run_status {
            None => ::djg_l10n::t!("还没有运行记录，无异常退出迹象").to_string(),
            Some(s) => ::djg_l10n::t!("最近一次运行状态：{status}"; status: s.label()),
        };
        HealthItem {
            kind: HealthKind::AbnormalExit, level: HealthLevel::Ok, title: ::djg_l10n::t!("异常退出"), detail
        }
    };

    // 2. 日志损坏：逐行解析 .jsonl，统计 JSON 解析失败行数与首个坏行行号；文件不存在按空会话处理。
    let log_item = if !raw.jsonl_exists {
        HealthItem {
            kind: HealthKind::LogCorruption,
            level: HealthLevel::Ok,
            title: ::djg_l10n::t!("日志损坏"),
            detail: ::djg_l10n::t!("日志文件尚未创建，按空会话处理").to_string(),
        }
    } else if raw.jsonl_bad_lines > 0 {
        let first = raw.jsonl_first_bad_line.unwrap_or(0);
        HealthItem {
            kind: HealthKind::LogCorruption,
            level: HealthLevel::Error,
            title: ::djg_l10n::t!("日志损坏"),
            detail: ::djg_l10n::t!(
                "共 {total} 行中有 {bad} 行无法解析为 JSON，首个坏行在第 {first} 行"
                ; total: raw.jsonl_total_lines, bad: raw.jsonl_bad_lines, first: first
            ),
        }
    } else if raw.storage_needs_repair {
        HealthItem {
            kind: HealthKind::LogCorruption,
            level: HealthLevel::Warn,
            title: ::djg_l10n::t!("日志损坏"),
            detail: ::djg_l10n::t!("存储层标记该会话需要修复（可能存在截断或快照冲突）").to_string(),
        }
    } else {
        HealthItem {
            kind: HealthKind::LogCorruption,
            level: HealthLevel::Ok,
            title: ::djg_l10n::t!("日志损坏"),
            detail: ::djg_l10n::t!("{total} 行日志全部可解析"; total: raw.jsonl_total_lines),
        }
    };

    // 3. 附件缺失：存储统计记录附件字节非零但附件目录不存在（Error），或事件引用的恢复点文件不在磁盘上（Warn）。
    let missing_dir = raw.expected_attachment_bytes > 0 && !raw.artifact_dir_exists;
    let attachment_item = if missing_dir || raw.missing_checkpoints > 0 {
        let mut reasons = Vec::new();
        if missing_dir {
            reasons.push(::djg_l10n::t!(
                "元数据记录附件 {size}，但附件目录不存在"
                ; size: kit::file_size(raw.expected_attachment_bytes)
            ));
        }
        if raw.missing_checkpoints > 0 {
            reasons.push(
                ::djg_l10n::t!("引用的 {missing} 个恢复点文件不存在（共引用 {total} 个）"; missing: raw.missing_checkpoints, total: raw.referenced_checkpoints),
            );
        }
        HealthItem {
            kind: HealthKind::MissingAttachments,
            level: if missing_dir { HealthLevel::Error } else { HealthLevel::Warn },
            title: ::djg_l10n::t!("附件缺失"),
            detail: reasons.join(::djg_l10n::t!("；")),
        }
    } else {
        HealthItem {
            kind: HealthKind::MissingAttachments,
            level: HealthLevel::Ok,
            title: ::djg_l10n::t!("附件缺失"),
            detail: if raw.artifact_dir_exists {
                ::djg_l10n::t!("附件目录存在，{total} 个引用恢复点均在位"; total: raw.referenced_checkpoints)
            } else {
                ::djg_l10n::t!("无附件字节记录，也没有缺失的引用附件").to_string()
            },
        }
    };

    // 4. 待处理消息：排队/暂停队列中未消费的用户消息，加上未处理的审批/提问。
    let pending_total = raw.queued_count + raw.waiting_approvals;
    let pending_item = if pending_total > 0 {
        let mut parts = Vec::new();
        if raw.queued_count > 0 {
            parts.push(if raw.queue_paused {
                ::djg_l10n::t!("{n} 条排队用户消息未消费（队列已暂停）"; n: raw.queued_count)
            } else {
                ::djg_l10n::t!("{n} 条排队用户消息未消费"; n: raw.queued_count)
            });
        }
        if raw.waiting_approvals > 0 {
            parts.push(::djg_l10n::t!("{n} 项审批或提问等待处理"; n: raw.waiting_approvals));
        }
        HealthItem {
            kind: HealthKind::PendingMessages,
            level: HealthLevel::Warn,
            title: ::djg_l10n::t!("待处理消息"),
            detail: parts.join(::djg_l10n::t!("；")),
        }
    } else {
        HealthItem {
            kind: HealthKind::PendingMessages,
            level: HealthLevel::Ok,
            title: ::djg_l10n::t!("待处理消息"),
            detail: ::djg_l10n::t!("没有排队未消费的用户消息或待处理审批").to_string(),
        }
    };

    vec![abnormal_exit, log_item, attachment_item, pending_item]
}

/// 统计原始 `.jsonl` 文件中无法解析的行（空行跳过，文件不存在返回 0 坏行）。
pub fn count_bad_jsonl_lines(path: &Path) -> (bool, usize, Option<usize>, usize) {
    let Ok(file) = std::fs::File::open(path) else { return (false, 0, None, 0) };
    let reader = std::io::BufReader::new(file);
    let mut total = 0usize;
    let mut bad = 0usize;
    let mut first_bad = None;
    for line in reader.lines() {
        let Ok(line) = line else {
            bad += 1;
            total += 1;
            if first_bad.is_none() {
                first_bad = Some(total);
            }
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        total += 1;
        if serde_json::from_str::<serde_json::Value>(&line).is_err() {
            bad += 1;
            if first_bad.is_none() {
                first_bad = Some(total);
            }
        }
    }
    (true, bad, first_bad, total)
}

// ---- 会话详情汇总 -------------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct SessionDetails {
    pub title: String,
    pub model: Option<String>,
    pub permission: String,
    pub sandbox: String,
    pub workspace: PathBuf,
    pub run_count: usize,
    pub cost_text: String,
    pub cost_note: String,
    pub edited_files: Vec<String>,
    pub attachment_total: u64,
    pub attachment_breakdown: String,
    pub last_activity_text: String,
}

#[derive(Clone, Debug, Default)]
pub struct SessionReport {
    pub health: Vec<HealthItem>,
    pub details: SessionDetails,
}

pub fn format_local_ms(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "—".into())
}

fn sum_costs(costs: impl Iterator<Item = CostSummary>) -> std::collections::BTreeMap<String, i128> {
    let mut map = std::collections::BTreeMap::new();
    for cost in costs {
        *map.entry(cost.currency).or_insert(0) += cost.units;
    }
    map
}

pub fn collect_session_report(core: &djg_plugins::App, session_id: &str) -> SessionReport {
    let harness = &core.harness;
    let meta: Option<SessionMeta> =
        harness.read_session(session_id, |_| {}).ok().or_else(|| harness.cached_meta(session_id));
    let busy = harness.agent_status(session_id).is_busy();
    let queued_count = {
        let live = harness.queued_messages(session_id).len();
        let saved = meta.as_ref().map(|m| m.pending_inputs.len()).unwrap_or(0);
        live.max(saved)
    };
    let queue_paused = harness.queue_paused(session_id);
    let waiting_approvals = harness.pending_interactions(session_id).len();

    let jsonl_path = core.paths.sessions_dir().join(format!("{session_id}.jsonl"));
    let (jsonl_exists, jsonl_bad_lines, jsonl_first_bad_line, jsonl_total_lines) = count_bad_jsonl_lines(&jsonl_path);

    let overview = storage::scan(&core.paths);
    let usage: Option<SessionUsage> = overview.sessions.into_iter().find(|u| u.id == session_id);

    let artifact_dir = harness.artifact_dir(session_id);
    let mut referenced_cps: HashSet<String> = HashSet::new();
    let mut edited_files: BTreeSet<String> = BTreeSet::new();
    let mut run_ids: HashSet<uuid::Uuid> = HashSet::new();
    let mut last_event_ms = None;

    let _ = harness.read_session(session_id, |ev| {
        last_event_ms = Some(last_event_ms.map_or(ev.ts.timestamp_millis(), |m: i64| m.max(ev.ts.timestamp_millis())));
        if let Some(id) = ev.run_id {
            run_ids.insert(id);
        }
        if let EventKind::ToolResult { is_error, display: Some(ToolDisplay::Diff { path, checkpoint, .. }), .. } =
            &ev.kind
            && !is_error
        {
            edited_files.insert(path.clone());
            if let Some(cp) = checkpoint {
                referenced_cps.insert(cp.clone());
            }
        }
    });

    let mut missing_cps = 0usize;
    let cp_dir = artifact_dir.join("checkpoints");
    for id in &referenced_cps {
        let base = cp_dir.join(format!("{}.json", djg_core::tool::content_digest(id.as_bytes())));
        let delta = base.with_extension("delta.json");
        if !base.is_file() && !delta.is_file() {
            missing_cps += 1;
        }
    }

    // 运行证据补充修改文件与运行次数、累计费用
    let evidences: Vec<RunEvidence> = list_run_evidence(&artifact_dir, Some(session_id)).unwrap_or_default();
    for ev in &evidences {
        run_ids.insert(ev.run_id);
        for f in &ev.edited_files {
            edited_files.insert(f.clone());
        }
        for f in &ev.totals_with_subtasks.edited_files {
            edited_files.insert(f.clone());
        }
    }

    // 账本运行数（含未产生证据的旧运行）补充
    if let Ok(rows) = core.workbench.runs(&RunFilter::default(), 2000) {
        for row in rows.into_iter().filter(|r| r.root_session_id == session_id || r.session_id == session_id) {
            if let Ok(u) = uuid::Uuid::parse_str(&row.run_id) {
                run_ids.insert(u);
            }
        }
    }

    // 附件分项字节：优先用 storage 扫描统计；扫描未收录但有附件目录时按扫描口径的已知项为 0
    let (attachment_total, attachment_breakdown) = match &usage {
        Some(u) => (
            u.reclaimable() + u.other,
            ::djg_l10n::t!(
                "截图 {s} · 输出 {o} · 恢复点 {c} · 其他 {other} · 对话记录 {t}"
                ; s: kit::file_size(u.screenshots), o: kit::file_size(u.outputs), c: kit::file_size(u.checkpoints),
                  other: kit::file_size(u.other), t: kit::file_size(u.transcript)
            ),
        ),
        None => (0, ::djg_l10n::t!("存储扫描未收录该会话附件").to_string()),
    };

    let raw = HealthRaw {
        busy,
        last_run_status: meta.as_ref().and_then(|m| m.latest_run.as_ref()).and_then(|r| r.status),
        last_run_finished: meta.as_ref().and_then(|m| m.latest_run.as_ref()).is_some_and(|r| r.finished_at.is_some()),
        last_run_failure: meta
            .as_ref()
            .and_then(|m| m.latest_run.as_ref())
            .and_then(|r| r.failure)
            .map(|f| f.label().to_owned()),
        storage_needs_repair: meta.as_ref().is_some_and(|m| m.storage_needs_repair),
        jsonl_exists,
        jsonl_bad_lines,
        jsonl_first_bad_line,
        jsonl_total_lines,
        expected_attachment_bytes: usage.as_ref().map(|u| u.screenshots + u.outputs + u.checkpoints).unwrap_or(0),
        artifact_dir_exists: artifact_dir.is_dir(),
        referenced_checkpoints: referenced_cps.len(),
        missing_checkpoints: missing_cps,
        queued_count,
        queue_paused,
        waiting_approvals,
    };

    // 累计费用：账本已结算 → 证据 cost 汇总 → 单价估算 → 未计价提示
    let (cost_text, cost_note) = {
        let totals =
            core.workbench.totals(&Filter { root_session_id: Some(session_id.to_owned()), ..Filter::default() });
        match totals {
            Ok(t) if !t.amounts.is_empty() => {
                let note = if t.unpriced > 0 {
                    ::djg_l10n::t!("账本已结算金额（另有 {n} 次请求未计价）"; n: t.unpriced)
                } else {
                    ::djg_l10n::t!("来自本机账本已结算金额").to_string()
                };
                (kit::amounts_text(&t.amounts), note)
            }
            _ if !evidences.is_empty() => {
                let amounts = sum_costs(
                    evidences.iter().filter_map(|e| e.totals_with_subtasks.cost.clone().or_else(|| e.cost.clone())),
                );
                if amounts.is_empty() {
                    estimate_fallback(harness, &meta, &usage)
                } else {
                    (kit::amounts_text(&amounts), ::djg_l10n::t!("按运行证据中的费用汇总估算").to_string())
                }
            }
            _ => estimate_fallback(harness, &meta, &usage),
        }
    };

    let last_activity_ms = {
        let mut candidates = Vec::new();
        if let Some(m) = &meta {
            candidates.push(m.updated_at.timestamp_millis());
            if let Some(c) = m.last_completed_at {
                candidates.push(c.timestamp_millis());
            }
        }
        if let Some(ms) = last_event_ms {
            candidates.push(ms);
        }
        for ev in &evidences {
            candidates.push(ev.finished_at_ms.max(ev.started_at_ms));
        }
        candidates.into_iter().max().filter(|ms| *ms > 0)
    };
    let last_activity_text = last_activity_ms.map(format_local_ms).unwrap_or_else(|| "—".to_owned());

    let (title, model, permission, sandbox, workspace) = match &meta {
        Some(m) => (
            djg_core::session::display_title(&m.title).to_owned(),
            m.model.as_ref().map(|mr| format!("{}/{}", mr.provider, mr.model)),
            m.permission_mode.label().to_owned(),
            m.sandbox_mode.label().to_owned(),
            m.workspace.clone(),
        ),
        None => (
            session_id.to_owned(),
            None,
            ::djg_l10n::t!("未知").to_string(),
            ::djg_l10n::t!("未知").to_string(),
            artifact_dir.clone(),
        ),
    };

    SessionReport {
        health: evaluate_health(&raw),
        details: SessionDetails {
            title,
            model,
            permission,
            sandbox,
            workspace,
            run_count: run_ids.len(),
            cost_text,
            cost_note,
            edited_files: edited_files.into_iter().collect(),
            attachment_total,
            attachment_breakdown,
            last_activity_text,
        },
    }
}

fn estimate_fallback(harness: &Harness, meta: &Option<SessionMeta>, usage: &Option<SessionUsage>) -> (String, String) {
    if let Some(m) = meta
        && let Some(mr) = &m.model
        && let Some(money) = harness.estimate_usage_cost(mr, &m.usage)
    {
        let text = kit::money_units_text(money.units, &money.currency);
        return (text, ::djg_l10n::t!("账本暂无结算金额，按当前模型单价与会话 Token 估算").to_string());
    }
    let _ = usage;
    ("—".to_owned(), ::djg_l10n::t!("没有费用记录或未配置模型单价").to_string())
}

// ---- 对话框 UI ----------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HealthTab {
    Health,
    Details,
}

pub fn open(model: Entity<Model>, session_id: String, tab: HealthTab, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| SessionHealthDialog::new(model, session_id, tab, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("会话健康与详情")))
            .w(px(780.))
            .h(px(660.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

struct SessionHealthDialog {
    model: Entity<Model>,
    session_id: String,
    tab: HealthTab,
    report: Option<SessionReport>,
    loading: bool,
    generation: u64,
}

impl SessionHealthDialog {
    fn new(model: Entity<Model>, session_id: String, tab: HealthTab, cx: &mut Context<Self>) -> Self {
        let mut this = Self { model, session_id, tab, report: None, loading: false, generation: 0 };
        this.recheck(cx);
        this
    }

    fn recheck(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.generation += 1;
        let generation = self.generation;
        let core = self.model.read(cx).core.clone();
        let session_id = self.session_id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    // 会话完全不存在时也返回一份报告（空会话口径）
                    collect_session_report(&core, &session_id)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.report = Some(result);
                    this.loading = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for SessionHealthDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let session_id = self.session_id.clone();
        let model = self.model.clone();

        let segmented = Segmented::new(
            "health-tabs",
            [::djg_l10n::t!("健康检查"), ::djg_l10n::t!("会话详情")],
            if self.tab == HealthTab::Health { 0 } else { 1 },
        )
        .compact()
        .on_select({
            let this = this.clone();
            move |ix, _, cx| {
                let ix = *ix;
                this.update(cx, |this, cx| {
                    this.tab = if ix == 0 { HealthTab::Health } else { HealthTab::Details };
                    cx.notify();
                })
            }
        });

        let header = h_flex()
            .px_4()
            .pt_4()
            .pb_3()
            .gap_2()
            .items_center()
            .flex_wrap()
            .child(segmented)
            .child(div().flex_1())
            .child(
                Button::new("health-recheck")
                    .small()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(::djg_l10n::t!("重新检查"))
                    .disabled(self.loading)
                    .on_click({
                        let this = this.clone();
                        move |_, _, cx| this.update(cx, |this, cx| this.recheck(cx))
                    }),
            )
            .child(
                Button::new("health-diagnostics")
                    .small()
                    .outline()
                    .icon(IconName::FileDown)
                    .label(::djg_l10n::t!("导出诊断包"))
                    .on_click(move |_, window, cx| crate::diagnostics::open_export(model.clone(), window, cx)),
            );

        let body: AnyElement = if let Some(report) = &self.report {
            match self.tab {
                HealthTab::Health => self.render_health(report, cx),
                HealthTab::Details => self.render_details(report, &session_id, cx),
            }
        } else {
            v_flex()
                .p_8()
                .gap_3()
                .items_center()
                .child(Spinner::new().small())
                .child(hint(::djg_l10n::t!("正在后台检查会话…"), cx))
                .into_any_element()
        };

        v_flex()
            .size_full()
            .child(header)
            .child(div().flex_1().min_h_0().overflow_y_scrollbar().px_4().pb_4().child(body))
    }
}

impl SessionHealthDialog {
    fn render_health(&self, report: &SessionReport, cx: &App) -> AnyElement {
        let ok_count = report.health.iter().filter(|i| i.level == HealthLevel::Ok).count();
        let warn_count = report.health.iter().filter(|i| i.level == HealthLevel::Warn).count();
        let err_count = report.health.iter().filter(|i| i.level == HealthLevel::Error).count();
        let overall_tone = if err_count > 0 {
            Tone::Bad
        } else if warn_count > 0 {
            Tone::Warn
        } else {
            Tone::Good
        };
        let overall_text = if err_count > 0 {
            ::djg_l10n::t!("{n} 项异常"; n: err_count)
        } else if warn_count > 0 {
            ::djg_l10n::t!("{n} 项需注意"; n: warn_count)
        } else {
            ::djg_l10n::t!("会话状态正常").to_string()
        };

        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(tag(overall_tone, overall_text, cx))
                    .child(note(
                        ::djg_l10n::t!("正常 {ok} 项 · 需注意 {warn} 项 · 异常 {err} 项"; ok: ok_count, warn: warn_count, err: err_count),
                        cx,
                    )),
            )
            .children(report.health.iter().map(|item| {
                card(cx)
                    .gap_1p5()
                    .child(h_flex().items_center().justify_between().child(div().text_sm().font_semibold().child(item.title)).child(tag(item.level.tone(), item.level.label(), cx)))
                    .child(div().text_sm().text_color(cx.theme().muted_foreground).child(item.detail.clone()))
                    .into_any_element()
            }))
            .child(note(
                ::djg_l10n::t!("判据：最近一轮状态异常或存储待修复记为异常退出；逐行解析 .jsonl 统计坏行；附件字节非零但附件目录不存在记为附件缺失，引用恢复点不在磁盘记为需注意；排队未消费或待审批消息记为待处理。"),
                cx,
            ))
            .into_any_element()
    }

    fn render_details(&self, report: &SessionReport, session_id: &str, cx: &App) -> AnyElement {
        let d = &report.details;
        let kv = |name: &'static str, value: String| {
            h_flex()
                .gap_3()
                .py_1()
                .items_start()
                .justify_between()
                .child(div().flex_shrink_0().text_sm().text_color(cx.theme().muted_foreground).child(name))
                .child(div().min_w_0().text_sm().text_right().child(value))
        };
        let files_card = v_flex()
            .gap_1()
            .child(section(
                ::djg_l10n::t!("修改文件"),
                ::djg_l10n::t!("共 {n} 个（去重）"; n: d.edited_files.len()),
                div(),
                cx,
            ))
            .when(d.edited_files.is_empty(), |col| col.child(hint(::djg_l10n::t!("没有记录到修改的文件"), cx)))
            .children(d.edited_files.iter().take(100).enumerate().map(|(i, path)| {
                let full = {
                    let p = Path::new(path);
                    if p.is_absolute() { p.to_path_buf() } else { d.workspace.join(p) }
                };
                let shown = path.clone();
                div()
                    .id(("health-file", i))
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .truncate()
                    .cursor_pointer()
                    .text_color(cx.theme().link)
                    .hover(|s| s.underline())
                    .on_click(move |_, _, cx| cx.open_with_system(&full))
                    .child(shown)
            }))
            .into_any_element();

        v_flex()
            .gap_3()
            .child(
                card(cx)
                    .gap_1()
                    .child(div().text_base().font_semibold().child(d.title.clone()))
                    .child(kv(::djg_l10n::t!("会话 ID"), session_id.to_owned()))
                    .child(kv(::djg_l10n::t!("工作区"), d.workspace.display().to_string()))
                    .child(kv(
                        ::djg_l10n::t!("模型"),
                        d.model.clone().unwrap_or_else(|| ::djg_l10n::t!("未选择").to_string()),
                    ))
                    .child(kv(::djg_l10n::t!("权限与沙箱"), format!("{} · {}", d.permission, d.sandbox)))
                    .child(kv(::djg_l10n::t!("最近活动"), d.last_activity_text.clone())),
            )
            .child(
                card(cx)
                    .gap_1()
                    .child(section(::djg_l10n::t!("运行与费用"), "", div(), cx))
                    .child(kv(::djg_l10n::t!("运行次数"), d.run_count.to_string()))
                    .child(kv(::djg_l10n::t!("累计费用"), d.cost_text.clone()))
                    .child(note(d.cost_note.clone(), cx)),
            )
            .child(
                card(cx)
                    .gap_1()
                    .child(section(::djg_l10n::t!("附件大小"), "", div(), cx))
                    .child(kv(::djg_l10n::t!("附件总大小"), kit::file_size(d.attachment_total)))
                    .child(note(d.attachment_breakdown.clone(), cx)),
            )
            .child(card(cx).child(files_card))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{HealthKind, HealthLevel, HealthRaw, count_bad_jsonl_lines, evaluate_health};
    use djg_core::schedule::RunStatus;

    fn healthy_raw() -> HealthRaw {
        HealthRaw {
            busy: false,
            last_run_status: Some(RunStatus::Done),
            last_run_finished: true,
            last_run_failure: None,
            storage_needs_repair: false,
            jsonl_exists: true,
            jsonl_bad_lines: 0,
            jsonl_first_bad_line: None,
            jsonl_total_lines: 12,
            expected_attachment_bytes: 1024,
            artifact_dir_exists: true,
            referenced_checkpoints: 3,
            missing_checkpoints: 0,
            queued_count: 0,
            queue_paused: false,
            waiting_approvals: 0,
        }
    }

    #[test]
    fn 全部正常时四项均为正常() {
        let items = evaluate_health(&healthy_raw());
        assert_eq!(items.len(), 4);
        assert!(items.iter().all(|i| i.level == HealthLevel::Ok));
    }

    #[test]
    fn 四种异常各自触发对应分级() {
        let mut raw = healthy_raw();
        raw.last_run_status = Some(RunStatus::Interrupted);
        assert_eq!(evaluate_health(&raw)[0].level, HealthLevel::Error);

        let mut raw = healthy_raw();
        raw.last_run_status = Some(RunStatus::Running);
        raw.last_run_finished = false;
        assert_eq!(evaluate_health(&raw)[0].level, HealthLevel::Error, "记录仍在运行但进程已不在跑");

        let mut raw = healthy_raw();
        raw.jsonl_bad_lines = 2;
        raw.jsonl_first_bad_line = Some(5);
        let items = ::djg_l10n::with_locale("zh-CN", || evaluate_health(&raw));
        assert_eq!(items[1].level, HealthLevel::Error);
        assert!(items[1].detail.contains("第 5 行"));

        let mut raw = healthy_raw();
        raw.expected_attachment_bytes = 500;
        raw.artifact_dir_exists = false;
        assert_eq!(evaluate_health(&raw)[2].level, HealthLevel::Error);

        let mut raw = healthy_raw();
        raw.missing_checkpoints = 2;
        assert_eq!(evaluate_health(&raw)[2].level, HealthLevel::Warn);

        let mut raw = healthy_raw();
        raw.queued_count = 3;
        raw.queue_paused = true;
        assert_eq!(evaluate_health(&raw)[3].level, HealthLevel::Warn);
    }

    #[test]
    fn 四种异常同时出现互不覆盖() {
        let raw = HealthRaw {
            busy: false,
            last_run_status: Some(RunStatus::Failed),
            last_run_finished: true,
            last_run_failure: Some("工具执行失败".into()),
            storage_needs_repair: true,
            jsonl_exists: true,
            jsonl_bad_lines: 4,
            jsonl_first_bad_line: Some(1),
            jsonl_total_lines: 10,
            expected_attachment_bytes: 999,
            artifact_dir_exists: false,
            referenced_checkpoints: 5,
            missing_checkpoints: 5,
            queued_count: 2,
            queue_paused: true,
            waiting_approvals: 1,
        };
        let items = ::djg_l10n::with_locale("zh-CN", || evaluate_health(&raw));
        assert_eq!(items[0].kind, HealthKind::AbnormalExit);
        assert_eq!(items[1].kind, HealthKind::LogCorruption);
        assert_eq!(items[2].kind, HealthKind::MissingAttachments);
        assert_eq!(items[3].kind, HealthKind::PendingMessages);
        assert_eq!(items[0].level, HealthLevel::Error);
        assert_eq!(items[1].level, HealthLevel::Error);
        assert_eq!(items[2].level, HealthLevel::Error);
        assert_eq!(items[3].level, HealthLevel::Warn);
        assert!(items[3].detail.contains("暂停"));
    }

    #[test]
    fn 日志坏行统计忽略空行且文件不存在按空会话() {
        let dir = std::env::temp_dir().join(format!("djg-health-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing.jsonl");
        assert_eq!(count_bad_jsonl_lines(&missing), (false, 0, None, 0));

        let file = dir.join("s.jsonl");
        std::fs::write(&file, "{\"seq\":1}\n\nnot json\n{\"seq\":2}\n{broken\n").unwrap();
        assert_eq!(count_bad_jsonl_lines(&file), (true, 2, Some(2), 4));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod ui_smoke_tests {
    use crate::model::Model;
    use crate::testkit::{boot, dialog_open, draw, open, run, task};
    use gpui_kit::component::WindowExt as _;
    use gpui_kit::{AppContext as _, Context, IntoElement, Render, TestAppContext, Window, div};

    struct Blank;

    impl Render for Blank {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div()
        }
    }

    #[gpui_kit::test]
    fn 新对话框全部能在窗口里后台加载并绘制(cx: &mut TestAppContext) {
        let ws = std::env::temp_dir().join(format!("djg-ui-smoke-ws-{}", djg_core::new_id()));
        std::fs::create_dir_all(&ws).unwrap();
        let mut t = task("smoke-task", &ws, None);
        t.last_run = Some(run("run-1", djg_core::schedule::RunStatus::Failed, "", "模拟失败"));
        let task_id = t.id.clone();
        let (_rig, core) = boot(std::slice::from_ref(&t));
        core.schedules.upsert(t.clone()).unwrap();
        cx.update(gpui_kit::init);
        cx.update(crate::workbench::init);
        let model = cx.new(|cx| Model::new(core, cx));
        let (window, _) = open(cx, |_, cx| cx.new(|_| Blank));
        draw(cx, window);

        let open_and_draw = |cx: &mut TestAppContext| {
            for _ in 0..3 {
                cx.run_until_parked();
                draw(cx, window);
            }
        };

        // 健康检查两个 Tab
        for tab in [crate::session_health::HealthTab::Health, crate::session_health::HealthTab::Details] {
            cx.update_window(window, |_, window, cx| {
                crate::session_health::open(model.clone(), "missing-session".into(), tab, window, cx);
            })
            .unwrap();
            assert!(dialog_open(cx, window));
            open_and_draw(cx);
        }

        // 结果卡片（无证据降级路径 + 失败可重试按钮）
        cx.update_window(window, |_, window, cx| {
            crate::result_card::open(
                model.clone(),
                crate::result_card::ResultCardSeed {
                    session_id: String::new(),
                    run_id: None,
                    task_id: Some(task_id.clone()),
                    at_ms: 0,
                    status: djg_core::schedule::RunStatus::Failed,
                    title: "smoke-task".into(),
                },
                window,
                cx,
            );
        })
        .unwrap();
        open_and_draw(cx);

        // 失败重试副作用确认弹窗（不点确认，只核对文案与弹窗存在）
        let handle = window;
        ::djg_l10n::with_locale("zh-CN", || {
            cx.update_window(handle, |_, window, cx| {
                crate::result_card::request_retry(
                    model.clone(),
                    String::new(),
                    None,
                    Some(task_id.clone()),
                    0,
                    window,
                    cx,
                );
            })
            .unwrap();
            open_and_draw(cx);
            assert!(dialog_open(cx, window));
            let last = crate::kit::LAST_CONFIRM.with(|c| c.borrow().clone()).unwrap_or_default();
            assert!(last.1.contains("再次写入或叠加"), "retry confirm text should warn about side effects: {last:?}");
            assert!(last.1.contains("check") || !last.1.contains("无提示词摘要"), "prompt excerpt included: {last:?}");
        });
        cx.update_window(window, |_, window, cx| window.close_all_dialogs(cx)).unwrap();

        // 运行对比与定时任务生命周期与诊断包
        cx.update_window(window, |_, window, cx| crate::run_compare::open(model.clone(), window, cx)).unwrap();
        open_and_draw(cx);

        cx.update_window(window, |_, window, cx| {
            crate::schedule_history::open(model.clone(), task_id.clone(), window, cx);
        })
        .unwrap();
        open_and_draw(cx);

        cx.update_window(window, |_, window, cx| crate::diagnostics::open_export(model.clone(), window, cx)).unwrap();
        open_and_draw(cx);

        let _ = std::fs::remove_dir_all(&ws);
    }
}
