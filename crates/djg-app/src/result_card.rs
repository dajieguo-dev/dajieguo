//! 任务结果卡片与失败任务重试：集中展示执行状态、独立验证、交付文件、耗时、费用与 Token，
//! 重试前确认可能重复的副作用，并按原任务边界与执行配置重新发起。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use djg_core::evidence::{
    RunEvidence, VerificationGrade, bound_evidence_index, list_run_evidence, run_record_agent_run_id,
};
use djg_core::schedule::{RunRecord, RunStatus, Task};
use djg_core::{FailureKind, Harness, ModelRef, Part, PermissionMode, SandboxMode, SendMode, SessionMeta};
use djg_plugins::billing::Filter;

use crate::kit::{self, card, hint, note, section, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;
use crate::verification::{cost_text, grade_tag};
use gpui_kit::component::scroll::ScrollableElement as _;

const MAX_CONFIRM_FILES: usize = 12;

pub fn status_tone(status: RunStatus) -> Tone {
    match status {
        RunStatus::Done => Tone::Good,
        RunStatus::Failed => Tone::Bad,
        RunStatus::Running => Tone::Info,
        RunStatus::Interrupted => Tone::Quiet,
    }
}

pub fn merged_files(ev: &RunEvidence) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for f in ev.edited_files.iter().chain(&ev.totals_with_subtasks.edited_files) {
        if !out.contains(f) {
            out.push(f.clone());
        }
    }
    out
}

/// 「工具与写入」统计（工具/写入合并子任务口径与旧逻辑一致）。
pub fn tool_write_summary(ev: &RunEvidence) -> String {
    ::djg_l10n::t!(
        "工具 {t} 次 · 写入 {w} 次";
        t: ev.totals_with_subtasks.tool_calls.max(ev.tool_calls),
        w: ev.totals_with_subtasks.write_calls.max(ev.write_calls)
    )
}

/// 回复与真实模型请求统计：`request_count` 落盘字段是根会话助手回复步数，不能标成「请求」；
/// 模型请求派发数只取 `Harness::run_request_counts` 账本值，账本未知时明确显示未知而不拿回复数冒充。
pub fn reply_request_summary(ev: &RunEvidence, counts: Option<djg_core::billing::RunRequestCounts>) -> String {
    let replies = ev.request_count;
    match counts {
        Some(c) => ::djg_l10n::t!(
            "回复 {r} 次 · 模型请求 {q} 次（重试 {rt} · 失败 {f}）";
            r: replies,
            q: c.dispatched,
            rt: c.retried,
            f: c.failed
        ),
        None => ::djg_l10n::t!("回复 {r} 次 · 模型请求次数未知"; r: replies),
    }
}

// ---- 重试纯逻辑 -------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideEffectSummary {
    pub edited_files: Vec<String>,
    pub write_calls: u64,
    pub tool_calls: u64,
    pub exec_breakdown: Vec<(String, u64)>,
    pub prompt_excerpt: String,
}

/// 副作用摘要：上次修改的文件（根运行与子任务合并去重）、写入/执行类工具统计、提示词摘要。
pub fn retry_side_effect_summary(ev: Option<&RunEvidence>, fallback_prompt: &str) -> SideEffectSummary {
    let mut edited_files = Vec::new();
    let mut write_calls = 0u64;
    let mut tool_calls = 0u64;
    let mut breakdown: BTreeMap<String, u64> = BTreeMap::new();
    let prompt_excerpt = match ev {
        Some(ev) => {
            for f in &ev.edited_files {
                if !edited_files.contains(f) {
                    edited_files.push(f.clone());
                }
            }
            for f in &ev.totals_with_subtasks.edited_files {
                if !edited_files.contains(f) {
                    edited_files.push(f.clone());
                }
            }
            write_calls = ev.totals_with_subtasks.write_calls.max(ev.write_calls);
            tool_calls = ev.totals_with_subtasks.tool_calls.max(ev.tool_calls);
            for (name, count) in &ev.subtasks.tool_breakdown {
                *breakdown.entry(name.clone()).or_insert(0) += count;
            }
            if !ev.prompt_excerpt.is_empty() {
                ev.prompt_excerpt.clone()
            } else {
                fallback_prompt.chars().take(160).collect()
            }
        }
        None => fallback_prompt.chars().take(160).collect(),
    };
    const WRITE_EXEC_TOOLS: [&str; 11] = [
        "bash",
        "shell",
        "exec",
        "write",
        "edit",
        "apply_patch",
        "office_write",
        "office_edit",
        "notebook_edit",
        "move_file",
        "delete_file",
    ];
    let exec_breakdown: Vec<(String, u64)> =
        breakdown.into_iter().filter(|(name, _)| WRITE_EXEC_TOOLS.contains(&name.as_str())).collect();
    SideEffectSummary { edited_files, write_calls, tool_calls, exec_breakdown, prompt_excerpt }
}

pub fn retry_side_effect_message(s: &SideEffectSummary) -> String {
    let file_block = if s.edited_files.is_empty() {
        ::djg_l10n::t!("无记录到的文件改动").to_string()
    } else {
        let mut lines: Vec<String> = s.edited_files.iter().take(MAX_CONFIRM_FILES).map(|f| format!("• {f}")).collect();
        if s.edited_files.len() > MAX_CONFIRM_FILES {
            lines.push(::djg_l10n::t!("…另有 {n} 个文件未展开"; n: s.edited_files.len() - MAX_CONFIRM_FILES));
        }
        lines.join("\n")
    };
    let breakdown = if s.exec_breakdown.is_empty() {
        String::new()
    } else {
        ::djg_l10n::t!(
            "（其中 {detail}）";
            detail: s.exec_breakdown.iter().map(|(n, c)| format!("{n}: {c}")).collect::<Vec<_>>().join(", ")
        )
    };
    let prompt_excerpt = if s.prompt_excerpt.trim().is_empty() {
        ::djg_l10n::t!("（无提示词摘要）").to_string()
    } else {
        s.prompt_excerpt.clone()
    };
    ::djg_l10n::t!("上次实际修改文件（{count} 个）：\n{files}\n\n写入/修改类工具调用 {writes} 次，工具总调用 {tools} 次{breakdown}\n\n原始提示词摘要：\n{prompt}\n\n重试会在原工作区再次执行，上述文件/副作用可能再次写入或叠加。"; count: s.edited_files.len(),
        files: file_block,
        writes: s.write_calls,
        tools: s.tool_calls,
        breakdown: breakdown,
        prompt: prompt_excerpt
    )
}

/// 重试参数：完整保留原任务/会话的边界与执行配置。
#[derive(Clone, Debug, PartialEq)]
pub struct RetryPlan {
    pub task_id: Option<String>,
    pub session_id: String,
    pub prompt: String,
    pub workspace: PathBuf,
    pub permission_mode: PermissionMode,
    pub sandbox_mode: SandboxMode,
    pub model: Option<ModelRef>,
    pub reasoning_effort: djg_core::ReasoningEffort,
}

pub fn build_retry_plan(
    task: Option<&Task>,
    meta: Option<&SessionMeta>,
    session_id: &str,
    prompt: &str,
    workspace_hint: &Path,
) -> RetryPlan {
    if let Some(task) = task {
        let workspace = task
            .workspace
            .as_deref()
            .map(PathBuf::from)
            .or_else(|| meta.map(|m| m.workspace.clone()))
            .unwrap_or_else(|| workspace_hint.to_path_buf());
        return RetryPlan {
            task_id: Some(task.id.clone()),
            session_id: session_id.to_owned(),
            prompt: task.prompt.clone(),
            workspace,
            permission_mode: task.permission_mode,
            sandbox_mode: task.sandbox_mode,
            model: task.model.clone(),
            reasoning_effort: task.reasoning_effort.unwrap_or(meta.map(|m| m.reasoning_effort).unwrap_or_default()),
        };
    }
    match meta {
        Some(m) => RetryPlan {
            task_id: None,
            session_id: m.id.clone(),
            prompt: prompt.to_owned(),
            workspace: m.workspace.clone(),
            permission_mode: m.permission_mode,
            sandbox_mode: m.sandbox_mode,
            model: m.model.clone(),
            reasoning_effort: m.reasoning_effort,
        },
        None => RetryPlan {
            task_id: None,
            session_id: session_id.to_owned(),
            prompt: prompt.to_owned(),
            workspace: workspace_hint.to_path_buf(),
            permission_mode: PermissionMode::default(),
            sandbox_mode: SandboxMode::default(),
            model: None,
            reasoning_effort: Default::default(),
        },
    }
}

/// 点击重试 → 后台读原证据与会话提示词 → 弹副作用确认框 → 确认后按原任务边界重跑。
pub fn request_retry(
    model: Entity<Model>,
    session_id: String,
    run_id: Option<uuid::Uuid>,
    task_id: Option<String>,
    at_ms: i64,
    window: &mut Window,
    cx: &mut App,
) {
    kit::info(window, cx, ::djg_l10n::t!("正在整理上次运行的副作用摘要…"));
    let core = model.read(cx).core.clone();
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        let prepared = cx
            .background_executor()
            .spawn(async move { prepare_retry(&core, &session_id, run_id, task_id.as_deref(), at_ms) })
            .await;
        let _ = handle.update(cx, |_, window, cx| match prepared {
            Ok((plan, side)) => {
                let message = retry_side_effect_message(&side);
                kit::confirm(
                    window,
                    cx,
                    ::djg_l10n::t!("重试这次任务？"),
                    message,
                    ::djg_l10n::t!("重试"),
                    false,
                    move |window, cx| execute_retry(&model, &plan, window, cx),
                );
            }
            Err(e) => kit::fail(window, cx, e),
        });
    })
    .detach();
}

fn session_prompt_text(harness: &Harness, session_id: &str, run_id: Option<uuid::Uuid>) -> String {
    let mut run_prompt = String::new();
    let mut any_prompt = String::new();
    let _ = harness.read_session(session_id, |ev| {
        if let djg_core::EventKind::UserMessage { parts, injected, .. } = &ev.kind
            && !injected
        {
            let text = parts
                .iter()
                .filter_map(|p| match p {
                    Part::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            if any_prompt.is_empty() {
                any_prompt = text.clone();
            }
            if run_id.is_some() && ev.run_id == run_id && run_prompt.is_empty() {
                run_prompt = text;
            }
        }
    });
    if !run_prompt.is_empty() { run_prompt } else { any_prompt }
}

fn prepare_retry(
    core: &djg_plugins::App,
    session_id: &str,
    run_id: Option<uuid::Uuid>,
    task_id: Option<&str>,
    at_ms: i64,
) -> Result<(RetryPlan, SideEffectSummary), String> {
    let harness = &core.harness;
    let task = task_id.and_then(|id| core.schedules.get(id)).or_else(|| {
        // 从会话元数据反查它所属的定时任务
        harness.cached_meta(session_id).and_then(|m| m.schedule_task_id).and_then(|tid| core.schedules.get(&tid))
    });
    let meta = harness.read_session(session_id, |_| {}).ok().or_else(|| harness.cached_meta(session_id));
    let sid = if !session_id.is_empty() {
        session_id.to_owned()
    } else {
        task.as_ref().and_then(|t| t.last_run.as_ref()).map(|r| r.session_id.clone()).unwrap_or_default()
    };

    let ev: Option<RunEvidence> = match (sid.as_str(), run_id) {
        (s, Some(rid)) if !s.is_empty() => harness.run_evidence(s, rid).ok().flatten(),
        _ => {
            let candidate_record: Option<&RunRecord> = task.as_ref().and_then(|t| {
                let records: Vec<&RunRecord> = t.recent_runs.iter().chain(&t.last_run).collect();
                if at_ms > 0 { records.into_iter().min_by_key(|r| (r.at - at_ms).abs()) } else { t.last_run.as_ref() }
            });
            candidate_record.and_then(|r| harness.task_run_evidence(r).ok().flatten())
        }
    };

    let prompt = task.as_ref().map(|t| t.prompt.clone()).filter(|p| !p.trim().is_empty()).unwrap_or_else(|| {
        let found = session_prompt_text(harness, &sid, ev.as_ref().map(|e| e.run_id).or(run_id));
        if !found.is_empty() { found } else { ev.as_ref().map(|e| e.prompt_excerpt.clone()).unwrap_or_default() }
    });

    let meta_for_plan = meta.clone();
    let ws_hint = task
        .as_ref()
        .and_then(|t| t.workspace.as_deref())
        .map(PathBuf::from)
        .unwrap_or_else(|| meta_for_plan.as_ref().map(|m| m.workspace.clone()).unwrap_or_default());
    let plan = build_retry_plan(task.as_ref(), meta_for_plan.as_ref(), &sid, &prompt, &ws_hint);
    if plan.task_id.is_none() && (plan.session_id.is_empty() || plan.prompt.trim().is_empty()) {
        return Err(::djg_l10n::t!("找不到这次运行的原始任务或提示词，无法按原边界重试。").to_string());
    }
    if plan.task_id.is_some() {
        // 运行中任务不允许重复触发（由调度器 claim 再核对一次）
        if task.as_ref().is_some_and(|t| t.is_running()) {
            return Err(::djg_l10n::t!("任务正在运行中，请等它结束后再重试。").to_string());
        }
    } else if harness.agent_status(&plan.session_id).is_busy() {
        return Err(::djg_l10n::t!("会话正在运行中，请等它结束后再重试。").to_string());
    }
    let side = retry_side_effect_summary(ev.as_ref(), &plan.prompt);
    Ok((plan, side))
}

fn execute_retry(model: &Entity<Model>, plan: &RetryPlan, window: &mut Window, cx: &mut App) {
    if let Some(task_id) = &plan.task_id {
        // 直接复用调度器 run_now：沿用原任务工作区、权限模式、沙箱、模型、token 预算与接收方核对
        match model.read(cx).core.schedules.run_now(task_id) {
            Ok(new_session_id) => {
                kit::ok(window, cx, ::djg_l10n::t!("已按原任务配置重新开始运行"));
                window.close_all_dialogs(cx);
                if !new_session_id.is_empty() {
                    model.update(cx, |m, cx| m.select(Some(new_session_id), cx));
                }
            }
            Err(e) => kit::fail(window, cx, e),
        }
        return;
    }
    if plan.session_id.is_empty() || plan.prompt.trim().is_empty() {
        kit::fail(window, cx, ::djg_l10n::t!("缺少原会话或提示词，无法重试。"));
        return;
    }
    // 普通会话重试：发回原会话（会话保留原工作区、权限、沙箱与模型），走引擎统一 send_message 管线
    let result = model.read(cx).core.harness.send_message(
        &plan.session_id,
        vec![Part::text(plan.prompt.clone())],
        SendMode::Queue,
    );
    match result {
        Ok(()) => {
            window.close_all_dialogs(cx);
            model.update(cx, |m, cx| m.select(Some(plan.session_id.clone()), cx));
        }
        Err(e) => kit::fail(window, cx, e.to_string()),
    }
}

// ---- 结果卡片数据 ------------------------------------------------------------------------------

#[derive(Clone)]
pub struct ResultCardSeed {
    pub session_id: String,
    pub run_id: Option<uuid::Uuid>,
    pub task_id: Option<String>,
    pub at_ms: i64,
    pub status: RunStatus,
    pub title: String,
}

#[derive(Clone)]
pub struct ResultCardData {
    pub seed: ResultCardSeed,
    pub evidence: Option<RunEvidence>,
    pub status: RunStatus,
    pub grade: VerificationGrade,
    pub workspace: PathBuf,
    pub model_label: Option<String>,
    pub strategy_label: String,
    pub cost_fallback: Option<String>,
    pub prompt_excerpt: String,
}

pub fn load_result_card(core: &djg_plugins::App, seed: &ResultCardSeed) -> ResultCardData {
    let harness = &core.harness;
    let task = seed.task_id.as_deref().and_then(|id| core.schedules.get(id)).or_else(|| {
        if seed.session_id.is_empty() {
            None
        } else {
            harness
                .cached_meta(&seed.session_id)
                .and_then(|m| m.schedule_task_id)
                .and_then(|id| core.schedules.get(&id))
        }
    });

    let mut sid = seed.session_id.clone();
    let mut run_record: Option<RunRecord> = None;
    if let Some(task) = &task {
        let candidates: Vec<&RunRecord> = task.recent_runs.iter().chain(&task.last_run).collect();
        if let Some(rid) = seed.run_id {
            // 指定了 Agent 运行号：只认显式绑定的运行记录，不按时间或 last_run 借用别轮记录
            run_record = candidates.iter().find(|r| run_record_agent_run_id(r) == Some(rid)).copied().cloned();
        } else {
            if seed.at_ms > 0 {
                run_record = candidates.iter().min_by_key(|r| (r.at - seed.at_ms).abs()).copied().cloned();
            }
            if run_record.is_none() {
                run_record = task.last_run.clone().filter(|r| r.session_id == sid || sid.is_empty());
            }
            if sid.is_empty()
                && let Some(r) = &run_record
            {
                sid = r.session_id.clone();
            }
        }
    }

    let ev: Option<RunEvidence> = if sid.is_empty() {
        None
    } else if let Some(rid) = seed.run_id {
        // 指定了 run_id 就只读该 run_id 的证据，缺失时不回退到会话里最近一份证据
        harness.run_evidence(&sid, rid).ok().flatten()
    } else if let Some(r) = run_record.as_ref() {
        harness.task_run_evidence(r).ok().flatten()
    } else if seed.at_ms > 0 {
        let list = list_run_evidence(&harness.artifact_dir(&sid), Some(&sid)).unwrap_or_default();
        bound_evidence_index(&list, &sid, None, seed.status, seed.at_ms, None).map(|ix| list[ix].clone())
    } else {
        None
    };

    // 本轮有匹配证据才取证据状态；否则保留运行记录/调用方给出的真实执行终态（Failed 不被上一轮 Done 覆盖）
    let status = ev.as_ref().map(|e| e.status).or_else(|| run_record.as_ref().map(|r| r.status)).unwrap_or(seed.status);
    let grade = ev
        .as_ref()
        .and_then(|e| e.verification.as_ref())
        .map(crate::verification::pure_verification_grade)
        .unwrap_or(VerificationGrade::Unverified);

    let meta: Option<SessionMeta> = if sid.is_empty() {
        None
    } else {
        harness.read_session(&sid, |_| {}).ok().or_else(|| harness.cached_meta(&sid))
    };
    let workspace = ev
        .as_ref()
        .map(|e| e.workspace.clone())
        .filter(|p| !p.as_os_str().is_empty())
        .or_else(|| meta.as_ref().map(|m| m.workspace.clone()))
        .or_else(|| task.as_ref().and_then(|t| t.workspace.as_deref()).map(PathBuf::from))
        .unwrap_or_default();

    let model_ref: Option<ModelRef> =
        meta.as_ref().and_then(|m| m.model.clone()).or_else(|| task.as_ref().and_then(|t| t.model.clone()));
    let model_label = model_ref.as_ref().map(|m| format!("{}/{}", m.provider, m.model));
    let strategy_label = match (&task, &meta) {
        (Some(t), _) => {
            ::djg_l10n::t!("{mode} · 沙箱 {sandbox} · 思考 {effort}"; mode: t.permission_mode.label(), sandbox: t.sandbox_mode.label(), effort: t.reasoning_effort.unwrap_or(djg_core::ReasoningEffort::default()).short_label())
        }
        (None, Some(m)) => {
            ::djg_l10n::t!("{mode} · 沙箱 {sandbox} · 思考 {effort}"; mode: m.permission_mode.label(), sandbox: m.sandbox_mode.label(), effort: m.reasoning_effort.short_label())
        }
        _ => "—".to_owned(),
    };

    let cost_fallback = {
        let mut filter = Filter::default();
        if let Some(rid) = seed.run_id {
            filter.run_id = Some(rid.to_string());
        } else if !sid.is_empty() {
            filter.root_session_id = Some(sid.clone());
        }
        core.workbench.totals(&filter).ok().and_then(|t| (!t.amounts.is_empty()).then(|| kit::amounts_text(&t.amounts)))
    };

    let prompt_excerpt = ev
        .as_ref()
        .map(|e| e.prompt_excerpt.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| task.as_ref().map(|t| t.prompt.chars().take(160).collect()).unwrap_or_default());

    let title = if !seed.title.is_empty() {
        seed.title.clone()
    } else {
        task.as_ref()
            .map(|t| t.name.clone())
            .or_else(|| meta.as_ref().map(|m| djg_core::session::display_title(&m.title).to_owned()))
            .unwrap_or_else(|| ::djg_l10n::t!("运行结果").to_string())
    };

    ResultCardData {
        seed: ResultCardSeed {
            session_id: sid,
            run_id: ev
                .as_ref()
                .map(|e| e.run_id)
                .or(seed.run_id)
                .or_else(|| run_record.as_ref().and_then(run_record_agent_run_id)),
            title,
            ..seed.clone()
        },
        evidence: ev,
        status,
        grade,
        workspace,
        model_label,
        strategy_label,
        cost_fallback,
        prompt_excerpt,
    }
}

pub fn open(model: Entity<Model>, seed: ResultCardSeed, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ResultCardDialog::new(model, seed, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("任务结果卡片")))
            .w(px(780.))
            .h(px(680.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

struct ResultCardDialog {
    model: Entity<Model>,
    seed: ResultCardSeed,
    data: Option<ResultCardData>,
    loading: bool,
    generation: u64,
    expanded_subs: HashSet<usize>,
}

impl ResultCardDialog {
    fn new(model: Entity<Model>, seed: ResultCardSeed, cx: &mut Context<Self>) -> Self {
        let mut this = Self { model, seed, data: None, loading: false, generation: 0, expanded_subs: HashSet::new() };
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
        let seed = self.seed.clone();
        cx.spawn(async move |this, cx| {
            let data = cx.background_executor().spawn(async move { load_result_card(&core, &seed) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    this.seed = data.seed.clone();
                    this.data = Some(data);
                    this.loading = false;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for ResultCardDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let this = cx.entity();
        let model = self.model.clone();

        let body: AnyElement = match &self.data {
            None => v_flex()
                .p_8()
                .items_center()
                .gap_3()
                .child(hint(::djg_l10n::t!("正在读取运行证据…"), cx))
                .into_any_element(),
            Some(d) => self.render_card(d, cx.entity(), cx),
        };

        let footer = h_flex()
            .p_4()
            .pt_2()
            .border_t_1()
            .border_color(theme.border)
            .gap_2()
            .items_center()
            .justify_end()
            .child(
                Button::new("result-card-refresh")
                    .small()
                    .outline()
                    .icon(IconName::RefreshCw)
                    .label(::djg_l10n::t!("刷新"))
                    .disabled(self.loading)
                    .on_click({
                        let this = this.clone();
                        move |_, _, cx| this.update(cx, |this, cx| this.reload(cx))
                    }),
            )
            .child(
                Button::new("result-card-compare")
                    .small()
                    .outline()
                    .icon(IconName::GitCompare)
                    .label(::djg_l10n::t!("运行对比"))
                    .on_click({
                        let model = model.clone();
                        let seed = self.seed.clone();
                        move |_, window, cx| {
                            crate::run_compare::open_with_seed(model.clone(), Some(seed.clone()), window, cx);
                        }
                    }),
            )
            .when_some(self.data.as_ref(), |row, d| {
                let can_retry = (matches!(d.status, RunStatus::Failed | RunStatus::Interrupted)
                    || d.grade == VerificationGrade::Failed
                    || d.grade == VerificationGrade::NeedsReview)
                    && !matches!(d.status, RunStatus::Running);
                row.child(
                    Button::new("result-card-retry")
                        .small()
                        .primary()
                        .icon(IconName::RotateCcw)
                        .label(::djg_l10n::t!("重试"))
                        .disabled(!can_retry)
                        .tooltip(if can_retry {
                            ::djg_l10n::t!("按原任务边界与执行配置重跑，重试前先确认副作用")
                        } else {
                            ::djg_l10n::t!("仅失败、中断或未通过验证的运行需要重试")
                        })
                        .on_click({
                            let model = model.clone();
                            let seed = d.seed.clone();
                            move |_, window, cx| {
                                request_retry(
                                    model.clone(),
                                    seed.session_id.clone(),
                                    seed.run_id,
                                    seed.task_id.clone(),
                                    seed.at_ms,
                                    window,
                                    cx,
                                )
                            }
                        }),
                )
            });

        v_flex().size_full().child(div().flex_1().min_h_0().overflow_y_scrollbar().p_4().child(body)).child(footer)
    }
}

impl ResultCardDialog {
    fn render_card(&self, d: &ResultCardData, this: Entity<Self>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let kv = |name: &'static str, value: String| {
            h_flex()
                .gap_3()
                .py_1()
                .items_start()
                .justify_between()
                .child(div().flex_shrink_0().text_sm().text_color(theme.muted_foreground).child(name))
                .child(div().min_w_0().text_sm().text_right().child(value))
        };

        let ev = d.evidence.as_ref();
        let usage = ev.map(|e| if e.subtasks.children.is_empty() { e.usage } else { e.totals_with_subtasks.usage });

        // 执行状态与验证
        let verify_block = v_flex()
            .gap_1p5()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(tag(status_tone(d.status), d.status.label(), cx))
                    .child(grade_tag(d.grade, cx))
                    .child(note(
                        if ev.is_some() {
                            ::djg_l10n::t!("含执行证据").to_owned()
                        } else {
                            ::djg_l10n::t!("无执行证据，按记录降级展示").to_owned()
                        },
                        cx,
                    )),
            )
            .child(div().text_base().font_semibold().child(d.seed.title.clone()))
            .when_some(d.model_label.as_ref(), |col, m| col.child(note(::djg_l10n::t!("模型：{m}"; m: m.as_str()), cx)))
            .when(!d.strategy_label.is_empty() && d.strategy_label != "—", |col| {
                col.child(note(::djg_l10n::t!("策略：{s}"; s: d.strategy_label.as_str()), cx))
            });

        let verify_detail: AnyElement = match &ev.and_then(|e| e.verification.as_ref()) {
            Some(v) => {
                let passed = v.cases.iter().filter(|c| c.passed).count();
                v_flex()
                    .gap_1()
                    .child(section(
                        ::djg_l10n::t!("独立验证"),
                        ::djg_l10n::t!("通过用例 {passed}/{total}"; passed: passed, total: v.cases.len()),
                        div(),
                        cx,
                    ))
                    .when(!v.summary.is_empty(), |col| col.child(div().text_sm().child(v.summary.clone())))
                    .when(ev.is_some_and(|e| e.verification_timed_out), |col| {
                        col.child(tag(Tone::Warn, ::djg_l10n::t!("验证器超时"), cx))
                    })
                    .children(v.cases.iter().take(20).map(|c| {
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(if c.passed { IconName::CircleCheck } else { IconName::CircleX })
                                    .size_3p5()
                                    .text_color(if c.passed { theme.success } else { theme.danger }),
                            )
                            .child(div().min_w_0().flex_1().text_xs().truncate().child(if c.detail.is_empty() {
                                c.name.clone()
                            } else {
                                format!("{} — {}", c.name, c.detail)
                            }))
                    }))
                    .into_any_element()
            }
            None => card(cx)
                .child(hint(::djg_l10n::t!("这次运行没有独立验证报告（普通任务未开启独立验证时属于正常情况）。"), cx))
                .into_any_element(),
        };

        // 耗时、费用与 Token
        let duration_text = ev
            .filter(|e| e.finished_at_ms > e.started_at_ms && e.started_at_ms > 0)
            .map(|e| kit::duration_ms((e.finished_at_ms - e.started_at_ms) as u64))
            .or_else(|| (d.seed.at_ms > 0).then(|| "—".to_owned()))
            .unwrap_or_else(|| "—".to_owned());
        let cost_value = ev
            .and_then(|e| e.totals_with_subtasks.cost.as_ref().or(e.cost.as_ref()))
            .map(cost_text)
            .or_else(|| d.cost_fallback.clone())
            .unwrap_or_else(|| ::djg_l10n::t!("未计价/无记录").to_string());
        let cost_note = if ev.and_then(|e| e.totals_with_subtasks.cost.as_ref().or(e.cost.as_ref())).is_some() {
            ::djg_l10n::t!("含子任务合计估算，币种见前缀").to_string()
        } else {
            ::djg_l10n::t!("来自本机账本或运行记录").to_string()
        };
        let token_text = match usage {
            Some(u) if u.input_tokens + u.output_tokens > 0 => ::djg_l10n::t!(
                "输入 {i} · 输出 {o}（缓存命中 {c}）"
                ; i: kit::tokens(u.input_tokens), o: kit::tokens(u.output_tokens), c: kit::tokens(u.cache_read_tokens)
            ),
            _ => "—".to_owned(),
        };

        let metrics_card = card(cx)
            .gap_1()
            .child(section(::djg_l10n::t!("耗时、费用与 Token"), "", div(), cx))
            .child(kv(::djg_l10n::t!("耗时"), duration_text))
            .child(kv(::djg_l10n::t!("费用"), cost_value))
            .child(note(cost_note, cx))
            .child(kv(::djg_l10n::t!("Token"), token_text))
            .when_some(ev, |col, e| {
                let counts = self.model.read(cx).core.harness.run_request_counts(e.run_id);
                col.child(kv(::djg_l10n::t!("工具与写入"), tool_write_summary(e)))
                    .child(kv(::djg_l10n::t!("模型请求"), reply_request_summary(e, counts)))
                    .when(!e.termination_reason.is_empty(), |c| {
                        c.child(note(::djg_l10n::t!("终止说明：{r}"; r: e.termination_reason.as_str()), cx))
                    })
                    .when_some(e.failure, |c, f: FailureKind| {
                        c.child(note(::djg_l10n::t!("失败类别：{f}"; f: f.label()), cx))
                    })
            });

        // 交付文件（合并子任务去重，点击系统打开）
        let files = ev.map(merged_files).unwrap_or_default();
        let files_card = v_flex().gap_1p5().child(
            card(cx)
                .gap_1()
                .child(section(
                    ::djg_l10n::t!("实际交付与修改文件"),
                    ::djg_l10n::t!("共 {n} 个（去重，点击用系统打开）"; n: files.len()),
                    div(),
                    cx,
                ))
                .when(files.is_empty(), |col| col.child(hint(::djg_l10n::t!("没有记录到修改文件"), cx)))
                .children(files.iter().take(200).enumerate().map(|(i, f)| {
                    let p = Path::new(f);
                    let full = if p.is_absolute() { p.to_path_buf() } else { d.workspace.join(p) };
                    let tip_full = full.clone();
                    let label = f.clone();
                    let exists = full.exists();
                    h_flex().gap_2().items_center().child(
                        div()
                            .id(("result-file", i))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_family(theme.mono_font_family.clone())
                            .text_color(if exists { theme.link } else { theme.muted_foreground })
                            .cursor_pointer()
                            .hover(|s| s.underline())
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(tip_full.display().to_string())
                                    .build(window, cx)
                            })
                            .on_click(move |_, _, cx| cx.open_with_system(&full))
                            .child(label),
                    )
                })),
        );

        // 子任务证据（A03 归属摘要，可展开）
        let sub_block = ev.filter(|e| !e.subtasks.children.is_empty()).map(|e| {
            let children = &e.subtasks.children;
            v_flex()
                .gap_1p5()
                .child(section(::djg_l10n::t!("子任务归属与交付"), ::djg_l10n::t!("{} 个子任务", children.len()), div(), cx))
                .children(children.iter().enumerate().map(|(i, sub)| {
                    let expanded = self.expanded_subs.contains(&i);
                    let head = {
                        let this = this.clone();
                        h_flex()
                            .gap_2()
                            .items_center()
                            .cursor_pointer()
                            .child(Icon::new(if expanded { IconName::ChevronDown } else { IconName::ChevronRight }).size_3p5().text_color(theme.muted_foreground))
                            .child(div().flex_1().min_w_0().truncate().text_sm().font_medium().child(if sub.title.is_empty() { sub.session_id.clone() } else { sub.title.clone() }))
                            .child(note(::djg_l10n::t!("改 {n} 文件 · 调用 {t}"; n: sub.edited_files.len(), t: sub.tool_calls), cx))
                            .id(("sub-head", i))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| {
                                if !this.expanded_subs.remove(&i) { this.expanded_subs.insert(i); }
                                cx.notify();
                            }))
                    };
                    v_flex()
                        .gap_1()
                        .p_2p5()
                        .rounded(px(8.))
                        .border_1()
                        .border_color(theme.border)
                        .child(head)
                        .child(note(
                            ::djg_l10n::t!("子会话 {sid} · 归属父会话 {pid} · 根会话 {root}"; sid: short_id(&sub.session_id), pid: short_id(&sub.parent_session_id), root: short_id(&sub.root_session_id)),
                            cx,
                        ))
                        .when(expanded, |col| {
                            col.child(note(::djg_l10n::t!("摘要：{s}"; s: if sub.summary.is_empty() { "—".to_owned() } else { sub.summary.clone() }), cx))
                                .child(note(
                                    ::djg_l10n::t!("Token 输入 {i} / 输出 {o} · 费用 {c}"; i: kit::tokens(sub.usage.input_tokens), o: kit::tokens(sub.usage.output_tokens), c: sub.cost.as_ref().map(cost_text).unwrap_or_else(|| "—".to_owned())),
                                    cx,
                                ))
                                .children(sub.edited_files.iter().take(20).map(|f| div().text_xs().font_family(theme.mono_font_family.clone()).text_color(theme.muted_foreground).child(f.clone()).into_any_element()))
                        })
                        .into_any_element()
                }))
                .into_any_element()
        });

        let prompt_card = (!d.prompt_excerpt.is_empty()).then(|| {
            card(cx)
                .gap_1()
                .child(section(::djg_l10n::t!("提示词摘要"), "", div(), cx))
                .child(div().text_sm().child(d.prompt_excerpt.clone()))
                .into_any_element()
        });

        v_flex()
            .gap_3()
            .child(card(cx).child(verify_block))
            .child(verify_detail)
            .child(metrics_card)
            .child(files_card)
            .children(sub_block)
            .children(prompt_card)
            .when(ev.is_none(), |col| {
                col.child(note(
                    ::djg_l10n::t!(
                        "旧版本或尚未结束的任务可能没有执行证据；这里只展示运行记录与会话里能确认的信息，不补造数据。"
                    ),
                    cx,
                ))
            })
            .into_any_element()
    }
}

fn short_id(id: &str) -> String {
    if id.is_empty() { "—".to_owned() } else { id.chars().take(8).collect() }
}

#[cfg(test)]
mod tests {
    use super::{
        ResultCardSeed, build_retry_plan, load_result_card, merged_files, reply_request_summary,
        retry_side_effect_message, retry_side_effect_summary, tool_write_summary,
    };
    use djg_core::evidence::{CostSummary, RunEvidence, VerificationReport};
    use djg_core::schedule::{RunStatus, Task};
    use djg_core::{ModelRef, PermissionMode, SandboxMode, SessionMeta};
    use std::path::{Path, PathBuf};

    fn sample_evidence() -> RunEvidence {
        let mut ev = RunEvidence {
            session_id: "s1".into(),
            run_id: uuid::Uuid::new_v4(),
            prompt_excerpt: "生成报表".into(),
            status: RunStatus::Done,
            edited_files: vec!["a.rs".into(), "b.rs".into()],
            write_calls: 3,
            tool_calls: 10,
            verification: Some(VerificationReport::failed(
                "1 个用例失败",
                vec![
                    djg_core::VerificationCase {
                        name: "t1".into(),
                        passed: false,
                        detail: "assert!(t".into(),
                        ..Default::default()
                    },
                    djg_core::VerificationCase {
                        name: "t2".into(),
                        passed: true,
                        detail: String::new(),
                        ..Default::default()
                    },
                ],
            )),
            ..Default::default()
        };
        ev.totals_with_subtasks.edited_files = vec!["b.rs".into(), "sub/c.rs".into()];
        ev.totals_with_subtasks.write_calls = 5;
        ev.totals_with_subtasks.tool_calls = 18;
        ev.subtasks.tool_breakdown.insert("bash".into(), 4);
        ev.subtasks.tool_breakdown.insert("read".into(), 9);
        ev.cost = Some(CostSummary { currency: "USD".into(), units: 1_000_000_000_000 });
        ev
    }

    #[test]
    fn 副作用摘要合并文件并统计写入工具与提示词() {
        let ev = sample_evidence();
        let side = retry_side_effect_summary(Some(&ev), "fallback");
        assert_eq!(side.edited_files, vec!["a.rs", "b.rs", "sub/c.rs"]);
        assert_eq!(side.write_calls, 5);
        assert_eq!(side.tool_calls, 18);
        assert_eq!(side.exec_breakdown, vec![("bash".to_owned(), 4)]);
        assert_eq!(side.prompt_excerpt, "生成报表");

        let msg = ::djg_l10n::with_locale("zh-CN", || retry_side_effect_message(&side));
        assert!(msg.contains("a.rs") && msg.contains("sub/c.rs"));
        assert!(msg.contains("5") && msg.contains("bash: 4"));
        assert!(msg.contains("再次写入或叠加"));
        assert!(msg.contains("生成报表"));
    }

    #[test]
    fn 无证据时降级摘要使用回退提示词不编造文件() {
        let side = retry_side_effect_summary(None, "重新跑一遍部署脚本");
        assert!(side.edited_files.is_empty());
        assert_eq!(side.prompt_excerpt, "重新跑一遍部署脚本");
        let msg = ::djg_l10n::with_locale("zh-CN", || retry_side_effect_message(&side));
        assert!(msg.contains("无记录到的文件改动"));
    }

    #[test]
    fn 重试参数保持原任务边界与输入() {
        let mut task = Task::new(
            " nightly ",
            "按原提示词检查工作区",
            djg_core::schedule::Schedule::Daily { hour: 1, minute: 0 },
            100,
        );
        task.workspace = Some("/work/project".into());
        task.model = Some(ModelRef { provider: "p1".into(), model: "m1".into() });
        task.permission_mode = PermissionMode::Auto;
        task.sandbox_mode = SandboxMode::WorkspaceWrite;
        task.reasoning_effort = Some(djg_core::ReasoningEffort::High);

        let meta = SessionMeta {
            id: "sess-1".into(),
            title: "t".into(),
            title_locked: false,
            workspace: PathBuf::from("/other/ws"),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            model: None,
            model_recipient: None,
            global_workspace: None,
            memory_project: None,
            memory_mode: None,
            token_budget: None,
            run_budget: None,
            reserved_tokens: 0,
            storage_needs_repair: false,
            pending_inputs: Vec::new(),
            scheduled_network: false,
            reasoning_effort: djg_core::ReasoningEffort::Low,
            permission_mode: PermissionMode::Plan,
            sandbox_mode: SandboxMode::ReadOnly,
            tool_mode: Default::default(),
            parent: None,
            profile: None,
            role: None,
            usage: Default::default(),
            archived_at: None,
            schedule_task_id: Some(task.id.clone()),
            schedule_group_id: None,
            schedule_run_id: None,
            pinned: false,
            unread: false,
            last_completed_at: None,
            latest_run: None,
            forked_from_session_id: None,
            forked_through_seq: None,
            pre_plan_model: None,
            pre_plan_effort: None,
        };

        // 定时任务：边界与输入来自 Task，而不是点击时的临时状态
        let plan = build_retry_plan(Some(&task), Some(&meta), "sess-1", "界面临时改的文本", Path::new("/fallback"));
        assert_eq!(plan.task_id.as_deref(), Some(task.id.as_str()));
        assert_eq!(plan.prompt, "按原提示词检查工作区");
        assert_eq!(plan.workspace, PathBuf::from("/work/project"));
        assert_eq!(plan.permission_mode, PermissionMode::Auto);
        assert_eq!(plan.sandbox_mode, SandboxMode::WorkspaceWrite);
        assert_eq!(plan.model.as_ref().map(|m| m.model.as_str()), Some("m1"));

        // 普通会话运行：边界来自会话元数据，提示词用上次运行输入
        let plan2 = build_retry_plan(None, Some(&meta), "sess-1", "上次运行的原始问题", Path::new("/fallback"));
        assert_eq!(plan2.task_id, None);
        assert_eq!(plan2.prompt, "上次运行的原始问题");
        assert_eq!(plan2.workspace, PathBuf::from("/other/ws"));
        assert_eq!(plan2.permission_mode, PermissionMode::Plan);
        assert_eq!(plan2.sandbox_mode, SandboxMode::ReadOnly);
    }

    #[test]
    fn 结果卡片与生命周期与任务记录跨轮查询不串证据() {
        use djg_core::VerificationGrade;
        use djg_core::evidence::VerificationCase;
        use djg_core::schedule::RunRecord;
        use serde_json::json;

        let day_ms = 86_400_000i64;
        let now = chrono::Local::now().timestamp_millis();
        let base = now - day_ms - 60_000;
        let r1 = uuid::Uuid::now_v7();
        let r2 = uuid::Uuid::now_v7();
        let sid = format!("sess-{}", djg_core::new_id());

        let rec1: RunRecord = serde_json::from_value(json!({
            "id": r1.simple().to_string(),
            "agent_run_id": r1,
            "session_id": sid,
            "status": "done",
            "at": base,
            "finished_at": base + 5_000,
            "message": "round 1 ok"
        }))
        .unwrap();
        let rec2: RunRecord = serde_json::from_value(json!({
            "id": r2.simple().to_string(),
            "agent_run_id": r2,
            "session_id": sid,
            "status": "failed",
            "at": base + day_ms,
            "finished_at": base + day_ms + 5_000,
            "message": "round 2 failed"
        }))
        .unwrap();

        let mut task = crate::testkit::task("p0-bind", Path::new("/tmp"), None);
        task.reviewed_policy = true;
        task.recent_runs = vec![rec1.clone()];
        task.last_run = Some(rec2.clone());
        let task_id = task.id.clone();

        let (_rig, core) = crate::testkit::boot(std::slice::from_ref(&task));
        let harness = &core.harness;
        harness
            .save_run_evidence(&RunEvidence {
                session_id: sid.clone(),
                run_id: r1,
                status: RunStatus::Done,
                verification: Some(VerificationReport::passed("round1 verified", Vec::new())),
                started_at_ms: base + 100,
                finished_at_ms: base + 4_900,
                ..Default::default()
            })
            .unwrap();

        let seed1 = ResultCardSeed {
            session_id: sid.clone(),
            run_id: Some(r1),
            task_id: Some(task_id.clone()),
            at_ms: base,
            status: RunStatus::Done,
            title: "round1".into(),
        };
        let seed2 = ResultCardSeed {
            session_id: sid.clone(),
            run_id: Some(r2),
            task_id: Some(task_id.clone()),
            at_ms: base + day_ms,
            status: RunStatus::Failed,
            title: "round2".into(),
        };

        // 第一轮有自身通过证据 → Passed / Done
        let d1 = load_result_card(&core, &seed1);
        assert_eq!(d1.grade, VerificationGrade::Passed);
        assert_eq!(d1.status, RunStatus::Done);
        assert_eq!(d1.evidence.as_ref().map(|e| e.run_id), Some(r1));

        // 第二轮相隔一天、Failed 无自身证据 → 保留 Failed 执行终态，验证结论 Unverified，绝不 Passed
        let d2 = load_result_card(&core, &seed2);
        assert_eq!(d2.status, RunStatus::Failed);
        assert_eq!(d2.grade, VerificationGrade::Unverified);
        assert!(d2.evidence.is_none());

        // 即使调用方没传 seed.run_id，也不能按时间最近回退到第一轮的证据
        let seed2_no_rid = ResultCardSeed { run_id: None, ..seed2.clone() };
        let d2b = load_result_card(&core, &seed2_no_rid);
        assert_eq!(d2b.status, RunStatus::Failed);
        assert_ne!(d2b.grade, VerificationGrade::Passed);

        // 任务记录直接查分级（SDK 同名 API 也走这里）
        assert_eq!(harness.task_run_verification_grade(&rec2).unwrap(), VerificationGrade::Unverified);
        assert_eq!(harness.task_run_verification_grade(&rec1).unwrap(), VerificationGrade::Passed);

        // 生命周期数据层
        let life = crate::schedule_history::load_lifecycle(&core, &task_id);
        let l1 = life.runs.iter().find(|r| r.run_id == Some(r1)).expect("round 1 row");
        let l2 = life.runs.iter().find(|r| r.run_id == Some(r2)).expect("round 2 row");
        assert_eq!(l1.grade, VerificationGrade::Passed);
        assert_eq!(l2.grade, VerificationGrade::Unverified);
        assert_eq!(l2.status, RunStatus::Failed);

        // 第二轮自身补上验证失败证据 → 返回 Failed 验证结论（不借第一轮 Passed），第一轮仍 Passed
        harness
            .save_run_evidence(&RunEvidence {
                session_id: sid.clone(),
                run_id: r2,
                status: RunStatus::Done,
                verification: Some(VerificationReport::failed(
                    "round2 verifier failed",
                    vec![VerificationCase {
                        name: "t".into(),
                        passed: false,
                        detail: String::new(),
                        ..Default::default()
                    }],
                )),
                started_at_ms: base + day_ms + 100,
                finished_at_ms: base + day_ms + 4_900,
                ..Default::default()
            })
            .unwrap();
        let d2_after = load_result_card(&core, &seed2);
        assert_eq!(d2_after.grade, VerificationGrade::Failed);
        assert_eq!(load_result_card(&core, &seed1).grade, VerificationGrade::Passed);
        assert_eq!(harness.task_run_verification_grade(&rec2).unwrap(), VerificationGrade::Failed);

        // 无显式 run_id 的旧路径：load_result_card 在无匹配任务记录时仅窗口唯一且终态一致才采用证据
        let core_no_task = &core;
        let legacy_unique = ResultCardSeed {
            session_id: sid.clone(),
            run_id: None,
            task_id: None,
            at_ms: base,
            status: RunStatus::Done,
            title: String::new(),
        };
        // sid 由 meta.schedule_task_id 反查不到 task 时走 bound_evidence_index：种子 task_id 为空且缓存 meta 无 schedule_task_id
        let card_legacy = load_result_card(core_no_task, &legacy_unique);
        assert_eq!(card_legacy.grade, VerificationGrade::Passed);

        core.harness.shutdown();
    }

    #[test]
    fn 合并交付文件去重保序() {
        let ev = sample_evidence();
        assert_eq!(merged_files(&ev), vec!["a.rs", "b.rs", "sub/c.rs"]);
    }

    #[test]
    fn 请求统计只取账本且不把回复步数标成请求() {
        let mut ev = sample_evidence();
        ev.request_count = 3;
        ev.totals_with_subtasks.request_count = 9;
        let text = reply_request_summary(
            &ev,
            Some(djg_core::billing::RunRequestCounts { dispatched: 7, retried: 2, failed: 1 }),
        );
        let expected = ::djg_l10n::t!(
            "回复 {r} 次 · 模型请求 {q} 次（重试 {rt} · 失败 {f}）";
            r: 3,
            q: 7,
            rt: 2,
            f: 1
        );
        assert_eq!(text, expected);
        let unknown = reply_request_summary(&ev, None);
        let expected_unknown = ::djg_l10n::t!("回复 {r} 次 · 模型请求次数未知"; r: 3);
        let wrong_count = ::djg_l10n::t!(
            "回复 {r} 次 · 模型请求 {q} 次（重试 {rt} · 失败 {f}）";
            r: 3,
            q: 9,
            rt: 0,
            f: 0
        );
        assert_eq!(unknown, expected_unknown);
        assert_ne!(unknown, wrong_count);
        assert!(!tool_write_summary(&ev).is_empty());
    }
}
