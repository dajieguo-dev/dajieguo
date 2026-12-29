//! 运行记录：每次「用户发起一轮」或「定时任务触发」一行，供任务中心、成本中心和每日汇总查询。
//! 会话本身（JSONL）仍是权威来源，这张表只是它的索引；丢了可以重建，所以写失败只记日志。

use std::sync::Arc;

use djg_core::event::{EventKind, HarnessEvent, LiveEvent};
use djg_core::schedule::RunStatus;
use djg_core::{FailureKind, Harness, RunOwner};
use rusqlite::{OptionalExtension, params};

use super::alerts::{self, Who};
use super::notify::Notification;
use super::{Workbench, db, now_ms};
use crate::config::ConfigStore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOrigin {
    Manual,
    Scheduled,
    /// 对一次失败的只读运行的受控重试。
    Retry,
}

impl RunOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Scheduled => "scheduled",
            Self::Retry => "retry",
        }
    }

    fn parse(text: &str) -> Self {
        match text {
            "scheduled" => Self::Scheduled,
            "retry" => Self::Retry,
            _ => Self::Manual,
        }
    }

    /// 合并两条信息时保留更具体的来源。
    fn rank(self) -> u8 {
        match self {
            Self::Manual => 0,
            Self::Scheduled => 1,
            Self::Retry => 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunRow {
    pub run_id: String,
    pub project_id: Option<String>,
    pub session_id: String,
    pub root_session_id: String,
    pub origin: RunOrigin,
    pub task_id: Option<String>,
    pub scheduled_for: Option<i64>,
    pub retry_of: Option<String>,
    pub started_at: i64,
    pub finished_at: Option<i64>,
    /// `done / failed / interrupted / skipped`；还在进行中就是 `None`。
    pub status: Option<String>,
    pub failure: Option<String>,
    pub summary: Option<String>,
}

impl RunRow {
    pub fn started(run_id: impl Into<String>, session_id: impl Into<String>, started_at: i64) -> Self {
        let session_id = session_id.into();
        Self {
            run_id: run_id.into(),
            project_id: None,
            root_session_id: session_id.clone(),
            session_id,
            origin: RunOrigin::Manual,
            task_id: None,
            scheduled_for: None,
            retry_of: None,
            started_at,
            finished_at: None,
            status: None,
            failure: None,
            summary: None,
        }
    }

    pub fn duration_ms(&self) -> Option<i64> {
        Some((self.finished_at? - self.started_at).max(0))
    }
}

const COLUMNS: &str = "run_id, project_id, session_id, root_session_id, origin, task_id, scheduled_for, retry_of, \
                       started_at, finished_at, status, failure, summary";

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        run_id: row.get(0)?,
        project_id: row.get(1)?,
        session_id: row.get(2)?,
        root_session_id: row.get(3)?,
        origin: RunOrigin::parse(&row.get::<_, String>(4)?),
        task_id: row.get(5)?,
        scheduled_for: row.get(6)?,
        retry_of: row.get(7)?,
        started_at: row.get(8)?,
        finished_at: row.get(9)?,
        status: row.get(10)?,
        failure: row.get(11)?,
        summary: row.get(12)?,
    })
}

#[derive(Clone, Debug, Default)]
pub struct RunFilter {
    pub since_ms: Option<i64>,
    pub until_ms: Option<i64>,
    pub project_id: Option<String>,
    pub task_id: Option<String>,
    pub origin: Option<RunOrigin>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AutomationStats {
    pub runs: u32,
    pub projects: u32,
    pub done: u32,
    pub failed: u32,
    pub skipped: u32,
    pub interrupted: u32,
    pub total_ms: i64,
    pub retries: u32,
    pub retries_recovered: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepeatedFailure {
    pub task_id: String,
    pub project_id: Option<String>,
    pub consecutive: u32,
    pub last_failure: Option<String>,
    pub last_at: i64,
}

impl Workbench {
    /// 登记或补全一次运行。可以被不同的来源（引擎事件、调度器）按任意顺序重复调用：
    /// 已有的字段不被空值覆盖，来源取更具体的那个。
    pub fn upsert_run(&self, row: &RunRow) -> Result<(), String> {
        self.write(|tx| {
            let existing: Option<String> = tx
                .query_row("SELECT origin FROM runs WHERE run_id = ?1", [&row.run_id], |r| r.get(0))
                .optional()
                .map_err(db)?;
            let origin = match existing {
                Some(old) if RunOrigin::parse(&old).rank() > row.origin.rank() => RunOrigin::parse(&old),
                _ => row.origin,
            };
            tx.execute(
                "INSERT INTO runs (run_id, project_id, session_id, root_session_id, origin, task_id, scheduled_for, \
                                   retry_of, started_at, finished_at, status, failure, summary) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
                 ON CONFLICT(run_id) DO UPDATE SET \
                   project_id = COALESCE(runs.project_id, excluded.project_id), \
                   origin = ?5, \
                   task_id = COALESCE(runs.task_id, excluded.task_id), \
                   scheduled_for = COALESCE(runs.scheduled_for, excluded.scheduled_for), \
                   retry_of = COALESCE(runs.retry_of, excluded.retry_of), \
                   started_at = MIN(runs.started_at, excluded.started_at), \
                   finished_at = COALESCE(runs.finished_at, excluded.finished_at), \
                   status = COALESCE(runs.status, excluded.status), \
                   failure = COALESCE(runs.failure, excluded.failure), \
                   summary = COALESCE(runs.summary, excluded.summary)",
                params![
                    row.run_id,
                    row.project_id,
                    row.session_id,
                    row.root_session_id,
                    origin.as_str(),
                    row.task_id,
                    row.scheduled_for,
                    row.retry_of,
                    row.started_at,
                    row.finished_at,
                    row.status,
                    row.failure,
                    row.summary,
                ],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    /// 调度器在运行结束时把计划时刻、重试关系补到引擎已经登记的那一行上（按会话找）。
    /// `retry_of_session` 是被重试的那次运行所在的会话。
    pub fn annotate_run(
        &self,
        session_id: &str,
        scheduled_for: Option<i64>,
        retry_of_session: Option<&str>,
    ) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "UPDATE runs SET scheduled_for = COALESCE(scheduled_for, ?2), \
                 retry_of = COALESCE(retry_of, \
                    (SELECT run_id FROM runs WHERE session_id = ?3 ORDER BY started_at DESC LIMIT 1)), \
                 origin = CASE WHEN ?3 IS NOT NULL THEN 'retry' ELSE origin END \
                 WHERE session_id = ?1 AND origin IN ('scheduled', 'retry')",
                params![session_id, scheduled_for, retry_of_session],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    pub fn finish_run(
        &self,
        run_id: &str,
        status: &str,
        failure: Option<&str>,
        summary: &str,
        finished_at: i64,
    ) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "UPDATE runs SET status = ?2, failure = ?3, summary = ?4, finished_at = ?5 WHERE run_id = ?1",
                params![run_id, status, failure, summary, finished_at],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    pub fn finish_run_if_open(
        &self,
        run_id: &str,
        status: &str,
        failure: Option<&str>,
        summary: &str,
        finished_at: i64,
    ) -> Result<bool, String> {
        self.write(|tx| {
            let changed = tx
                .execute(
                    "UPDATE runs SET status = ?2, failure = ?3, summary = ?4, finished_at = ?5 \
                     WHERE run_id = ?1 AND status IS NULL",
                    params![run_id, status, failure, summary, finished_at],
                )
                .map_err(db)?;
            Ok(changed > 0)
        })
    }

    pub fn run(&self, run_id: &str) -> Result<Option<RunRow>, String> {
        self.read(|conn| {
            conn.query_row(&format!("SELECT {COLUMNS} FROM runs WHERE run_id = ?1"), [run_id], read_row).optional()
        })
    }

    pub fn runs(&self, filter: &RunFilter, limit: usize) -> Result<Vec<RunRow>, String> {
        self.read(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM runs \
                 WHERE (?1 IS NULL OR started_at >= ?1) AND (?2 IS NULL OR started_at < ?2) \
                   AND (?3 IS NULL OR project_id = ?3) AND (?4 IS NULL OR task_id = ?4) \
                   AND (?5 IS NULL OR origin = ?5) \
                 ORDER BY started_at DESC, run_id DESC LIMIT ?6"
            ))?;
            stmt.query_map(
                params![
                    filter.since_ms,
                    filter.until_ms,
                    filter.project_id,
                    filter.task_id,
                    filter.origin.map(RunOrigin::as_str),
                    limit as i64
                ],
                read_row,
            )?
            .collect()
        })
    }

    /// 自动化完成了多少工作。「Agent 已回复」和「检查已通过」是两回事：这里只数运行的结局，
    /// 不把机器运行的时长换算成人工节省。
    pub fn automation_stats(&self, filter: &RunFilter) -> Result<AutomationStats, String> {
        let automated = RunFilter { origin: None, ..filter.clone() };
        let rows = self.runs(&automated, 100_000)?;
        let mut stats = AutomationStats::default();
        let mut projects = std::collections::HashSet::new();
        for run in rows.iter().rev().filter(|r| r.origin != RunOrigin::Manual) {
            stats.runs += 1;
            if let Some(project) = &run.project_id {
                projects.insert(project.clone());
            }
            stats.total_ms += run.duration_ms().unwrap_or(0);
            match run.status.as_deref() {
                Some("done") => stats.done += 1,
                Some("failed") => stats.failed += 1,
                Some("skipped") => stats.skipped += 1,
                Some("interrupted") => stats.interrupted += 1,
                _ => {}
            }
            if run.origin == RunOrigin::Retry {
                stats.retries += 1;
                if run.status.as_deref() == Some("done") {
                    stats.retries_recovered += 1;
                }
            }
        }
        stats.projects = projects.len() as u32;
        Ok(stats)
    }

    /// 同一个定时任务连续失败达到 `min` 次的清单。主动停止、预算跳过和平台限制既不算失败也不打断计数，
    /// 一次成功就重置。
    pub fn repeated_failures(&self, min: u32) -> Result<Vec<RepeatedFailure>, String> {
        let rows = self.runs(&RunFilter::default(), 5_000)?;
        let mut order: Vec<String> = Vec::new();
        let mut by_task: std::collections::HashMap<&str, Vec<&RunRow>> = std::collections::HashMap::new();
        for run in &rows {
            if let Some(task) = run.task_id.as_deref() {
                if !by_task.contains_key(task) {
                    order.push(task.to_owned());
                }
                by_task.entry(task).or_default().push(run);
            }
        }
        let mut result = Vec::new();
        for task in order {
            let runs = &by_task[task.as_str()];
            let mut consecutive = 0;
            let mut last: Option<&RunRow> = None;
            for run in runs.iter() {
                match run.status.as_deref() {
                    Some("done") => break,
                    Some("failed") if !is_neutral_failure(run.failure.as_deref()) => {
                        consecutive += 1;
                        last.get_or_insert(run);
                    }
                    _ => {}
                }
            }
            if consecutive >= min
                && let Some(last) = last
            {
                result.push(RepeatedFailure {
                    task_id: task.clone(),
                    project_id: last.project_id.clone(),
                    consecutive,
                    last_failure: last.failure.clone(),
                    last_at: last.finished_at.unwrap_or(last.started_at),
                });
            }
        }
        Ok(result)
    }

    /// 把没有结局、而且已经没有任何进程在写的运行标为中断。返回处理了几条。
    pub fn close_orphan_runs(&self, harness: &Harness) -> Result<usize, String> {
        let open: Vec<(String, String)> = self.read(|conn| {
            conn.prepare("SELECT run_id, session_id FROM runs WHERE status IS NULL")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })?;
        let mut closed = 0;
        let now = now_ms();
        for (run_id, session_id) in open {
            let live = harness.active_run(&session_id).is_some() || harness.run_owner(&session_id) != RunOwner::Nobody;
            if !live
                && self.finish_run_if_open(
                    &run_id,
                    "interrupted",
                    None,
                    ::djg_l10n::t!("软件退出时，这次运行还没做完"),
                    now,
                )?
            {
                closed += 1;
            }
        }
        Ok(closed)
    }
}

/// 不算「模型出错」的失败原因：用户主动停止、预算不够、平台不支持。
pub fn is_neutral_failure(failure: Option<&str>) -> bool {
    matches!(failure, Some("user_stopped" | "budget" | "platform"))
}

/// 提醒指向的会话是谁（名字、项目、是不是定时任务开的）。
fn who_of(harness: &Harness, workbench: &Workbench, config: &ConfigStore, session_id: &str) -> Who {
    let Ok(session) = harness.session(session_id) else { return Who::default() };
    let meta = session.meta();
    let global = meta.workspace == config.default_workspace();
    Who {
        title: meta.title.clone(),
        project: (!global)
            .then(|| meta.workspace.file_name().map(|name| name.to_string_lossy().into_owned()))
            .flatten(),
        project_id: workbench.project_for(&meta.workspace).ok(),
        scheduled: meta.is_scheduled(),
    }
}

/// 记一条提醒（静音的种类照记，只是一开始就算已读）；是新的就通知界面。
fn remind(harness: &Harness, workbench: &Workbench, config: &ConfigStore, note: Notification) {
    let note = note.silenced_by(&config.get().notifications.muted);
    match workbench.notify(&note) {
        Ok(true) => harness.bus().emit(HarnessEvent::NotesChanged),
        Ok(false) => {}
        Err(e) => log::warn!("记录提醒失败：{e}"),
    }
}

/// 审批和提问：弹出来时记一条提醒，被处理（批准、拒绝、回答、取消）时标为已读。
fn remind_interaction(harness: &Harness, workbench: &Workbench, config: &ConfigStore, event: &LiveEvent) {
    match event {
        LiveEvent::ApprovalRequested(req) => {
            let who = who_of(harness, workbench, config, &req.root_session_id);
            remind(harness, workbench, config, alerts::approval(req, &who));
        }
        LiveEvent::QuestionRequested(req) => {
            let who = who_of(harness, workbench, config, &req.root_session_id);
            remind(harness, workbench, config, alerts::question(req, &who));
        }
        LiveEvent::InteractionResolved { id } => {
            match workbench.mark_notification_read_by_key(&format!("approval:{id}")) {
                Ok(changed) if changed > 0 => harness.bus().emit(HarnessEvent::NotesChanged),
                Ok(_) => {}
                Err(e) => log::warn!("更新审批提醒失败：{e}"),
            }
        }
        _ => {}
    }
}

/// 会话存不进磁盘（空间满了、没权限）：每天提醒一次，横幅一直在，提醒只是留个记录、让通知中心也看得到。
fn remind_storage(harness: &Harness, workbench: &Workbench, config: &ConfigStore, today: &mut Option<String>) {
    let Some(detail) = harness.storage_warning() else {
        *today = None;
        return;
    };
    let day = chrono::Local::now().format("%Y-%m-%d").to_string();
    if today.as_deref() == Some(day.as_str()) {
        return;
    }
    remind(harness, workbench, config, alerts::storage(&day, &detail));
    *today = Some(day);
}

/// 订阅引擎事件：把每次运行的开始与结局记进状态库，并把「等你审批」「没做完」记成站内提醒。
pub fn spawn_recorder(harness: Harness, workbench: Arc<Workbench>, config: Arc<ConfigStore>) {
    let events = harness.bus().subscribe_low_freq();
    let spawned = std::thread::Builder::new().name("djg-run-recorder".into()).spawn(move || {
        if let Err(e) = workbench.close_orphan_runs(&harness) {
            log::warn!("整理未结束的运行记录失败：{e}");
        }
        super::search::backfill_session_index(&harness, &workbench);
        // 今天已经为会话保存失败提醒过了（恢复正常后清空，下次再坏仍然按天去重）
        let mut storage_day: Option<String> = None;
        while let Ok(event) = events.recv_blocking() {
            match &event {
                HarnessEvent::Live { event, .. } => {
                    remind_interaction(&harness, &workbench, &config, event);
                    continue;
                }
                HarnessEvent::SessionsChanged => {
                    remind_storage(&harness, &workbench, &config, &mut storage_day);
                    continue;
                }
                _ => {}
            }
            let HarnessEvent::Session { session_id, event } = event else { continue };
            if matches!(
                &event.kind,
                EventKind::UserMessage { injected: false, .. } | EventKind::AssistantMessage { .. }
            ) && !harness.cached_meta(&session_id).is_some_and(|m| m.is_child())
                && let Some(body) = super::search::indexable_text(&event)
                && let Err(e) = workbench.index_session_message(&session_id, event.seq, &body)
            {
                log::warn!("写入会话消息索引失败：{e}");
            }
            let Some(run_id) = event.run_id else { continue };
            match &event.kind {
                EventKind::UserMessage { injected: false, .. } => {
                    let Ok(session) = harness.session(&session_id) else { continue };
                    let meta = session.meta();
                    if meta.is_child() {
                        continue;
                    }
                    let mut row = RunRow::started(run_id.to_string(), &session_id, event.ts.timestamp_millis());
                    row.project_id = workbench.project_for(&meta.workspace).ok();
                    if let Some(task) = &meta.schedule_task_id {
                        row.origin = RunOrigin::Scheduled;
                        row.task_id = Some(task.clone());
                    }
                    if let Err(e) = workbench.upsert_run(&row) {
                        log::warn!("记录运行开始失败：{e}");
                    }
                    // 独立工作目录记下它的第一次运行，之后好从目录找到任务
                    if let Err(e) = workbench.worktree_note_run(&session_id, &run_id.to_string()) {
                        log::warn!("记录独立工作目录的运行失败：{e}");
                    }
                }
                EventKind::TurnFinished { status, message, failure } => {
                    let status_text = match status {
                        RunStatus::Done => "done",
                        RunStatus::Failed => "failed",
                        RunStatus::Interrupted => "interrupted",
                        RunStatus::Running => continue,
                    };
                    let code = failure.map(FailureKind::code);
                    if let Err(e) = workbench.finish_run(
                        &run_id.to_string(),
                        status_text,
                        code,
                        message,
                        event.ts.timestamp_millis(),
                    ) {
                        log::warn!("记录运行结局失败：{e}");
                    }
                    // 你自己发起的一轮没做完：留一条提醒（子任务的失败算在它的主任务头上）
                    if *status == RunStatus::Failed
                        && harness.session(&session_id).is_ok_and(|session| !session.meta().is_child())
                    {
                        let who = who_of(&harness, &workbench, &config, &session_id);
                        if let Some(note) = alerts::failure(&run_id.to_string(), &session_id, *failure, &who) {
                            remind(&harness, &workbench, &config, note);
                        }
                    }
                }
                _ => {}
            }
        }
    });
    if let Err(e) = spawned {
        log::warn!("无法启动运行记录线程：{e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, task: &str, status: &str, failure: Option<&str>, at: i64) -> RunRow {
        let mut row = RunRow::started(id, format!("s-{id}"), at);
        row.origin = RunOrigin::Scheduled;
        row.task_id = Some(task.into());
        row.finished_at = Some(at + 1000);
        row.status = Some(status.into());
        row.failure = failure.map(Into::into);
        row
    }

    #[test]
    fn 合并登记不丢字段且来源取更具体的() {
        let wb = Workbench::in_memory();
        let mut first = RunRow::started("r1", "s1", 100);
        first.project_id = Some("p".into());
        wb.upsert_run(&first).unwrap();
        let mut second = RunRow::started("r1", "s1", 200);
        second.origin = RunOrigin::Retry;
        second.retry_of = Some("r0".into());
        second.task_id = Some("t".into());
        wb.upsert_run(&second).unwrap();
        // 先登记的普通来源不能把已经确定的重试来源改回去
        wb.upsert_run(&first).unwrap();
        let got = wb.run("r1").unwrap().unwrap();
        assert_eq!(got.origin, RunOrigin::Retry);
        assert_eq!(got.project_id.as_deref(), Some("p"));
        assert_eq!(got.retry_of.as_deref(), Some("r0"));
        assert_eq!(got.task_id.as_deref(), Some("t"));
        assert_eq!(got.started_at, 100);
    }

    #[test]
    fn 连续失败计数跳过中立原因并在成功后重置() {
        let wb = Workbench::in_memory();
        // 从旧到新：失败、成功、失败、预算跳过、失败、被停止、失败
        let history = [
            ("a1", "failed", Some("network")),
            ("a2", "done", None),
            ("a3", "failed", Some("auth")),
            ("a4", "failed", Some("budget")),
            ("a5", "failed", Some("server")),
            ("a6", "interrupted", Some("user_stopped")),
            ("a7", "failed", Some("network")),
        ];
        for (i, (id, status, failure)) in history.into_iter().enumerate() {
            wb.upsert_run(&run(id, "t1", status, failure, (i as i64 + 1) * 10_000)).unwrap();
        }
        let hit = wb.repeated_failures(3).unwrap();
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].consecutive, 3);
        assert_eq!(wb.repeated_failures(4).unwrap().len(), 0);
        // 再成功一次就清零
        wb.upsert_run(&run("a8", "t1", "done", None, 90_000)).unwrap();
        assert!(wb.repeated_failures(1).unwrap().is_empty());
    }

    #[test]
    fn 自动化统计区分结局并统计重试恢复() {
        let wb = Workbench::in_memory();
        wb.upsert_run(&run("b1", "t", "done", None, 1_000)).unwrap();
        wb.upsert_run(&run("b2", "t", "failed", Some("server"), 2_000)).unwrap();
        let mut retry = run("b3", "t", "done", None, 3_000);
        retry.origin = RunOrigin::Retry;
        retry.retry_of = Some("b2".into());
        wb.upsert_run(&retry).unwrap();
        wb.upsert_run(&run("b4", "t", "skipped", Some("budget"), 4_000)).unwrap();
        wb.upsert_run(&RunRow::started("m1", "sm", 5_000)).unwrap();
        let stats = wb.automation_stats(&RunFilter::default()).unwrap();
        assert_eq!((stats.runs, stats.done, stats.failed, stats.skipped), (4, 2, 1, 1));
        assert_eq!((stats.retries, stats.retries_recovered), (1, 1));
        assert_eq!(stats.total_ms, 4_000);
    }
}
