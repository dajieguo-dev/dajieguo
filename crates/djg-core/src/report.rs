//! 每日汇总：把定时任务的运行记录按本地日期列成一份只读的报告。
//!
//! 只读已经落盘的记录，不创建调度，不调用模型。「已完成」只表示 Agent 回复了；
//! 检查是否真的通过，要看每一行里实际执行的命令与退出码（由界面从会话事件折出来，见 `runstate`）。

use std::collections::HashSet;

use chrono::{Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};

use crate::schedule::{RunRecord, RunStatus, SkipKind, Task, WorkflowMember};
use crate::template::{OutputField, TemplateRef};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// 这个系统没有命令沙箱，需要运行命令的检查没法做。
    Unsupported,
    Failed,
    WaitingApproval,
    Interrupted,
    Missed,
    Skipped,
    Running,
    Done,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unsupported => ::djg_l10n::t!("平台不支持"),
            Self::Failed => ::djg_l10n::t!("失败"),
            Self::WaitingApproval => ::djg_l10n::t!("等待审批"),
            Self::Interrupted => ::djg_l10n::t!("已中断"),
            Self::Missed => ::djg_l10n::t!("已错过"),
            Self::Skipped => ::djg_l10n::t!("已跳过"),
            Self::Running => ::djg_l10n::t!("运行中"),
            Self::Done => ::djg_l10n::t!("已完成"),
        }
    }

    /// 报告里的排序：要处理的在前。
    pub fn rank(self) -> u8 {
        match self {
            Self::Failed => 0,
            Self::WaitingApproval => 1,
            Self::Unsupported => 2,
            Self::Interrupted => 3,
            Self::Missed => 4,
            Self::Skipped => 5,
            Self::Running => 6,
            Self::Done => 7,
        }
    }

    /// 还没有结局。
    pub fn is_open(self) -> bool {
        matches!(self, Self::Running | Self::WaitingApproval)
    }

    pub fn needs_attention(self) -> bool {
        !matches!(self, Self::Done | Self::Running)
    }
}

/// 界面从引擎里取来的、记录里没有的实时事实。
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionFacts {
    /// 有审批或提问在等人。
    pub waiting: bool,
    /// 会话此刻还在跑。
    pub alive: bool,
    /// 命令被「没有沙箱」挡下过。
    pub platform_blocked: bool,
    /// 会话里实际执行过几条命令；会话已经找不到就是 `None`（不知道，不能说成「没有执行命令」）。
    pub commands: Option<CommandCount>,
}

/// 一次运行实际执行了几条命令、几条没成功。记在运行记录里（`RunRecord::commands`），报告直接读。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCount {
    pub total: u32,
    pub failed: u32,
}

/// 检查组「人工确认」这一步：要人确认的话，和这一批已经确认过没有。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Confirm {
    pub message: String,
    pub done: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub task_id: String,
    pub task_name: String,
    /// 所属检查组的 `(id, 名称)`。
    pub group: Option<(String, String)>,
    pub workspace: Option<String>,
    /// 计划时刻；手动运行没有。
    pub scheduled_for: Option<i64>,
    pub at: i64,
    pub finished_at: Option<i64>,
    pub outcome: Outcome,
    pub reason: String,
    pub session_id: String,
    pub run_id: Option<String>,
    pub retry_of: Option<String>,
    /// 这次运行用的模板和版本：运行开始时记在运行记录里的；没有记录（错过、跳过）就取检查组现在的。
    pub template: Option<TemplateRef>,
    /// 检查组的人工确认；只有按计划触发、属于某一批的行才有。
    pub confirm: Option<Confirm>,
    /// 报告里这一行多显示哪些内容。
    pub fields: Vec<OutputField>,
    /// 这次运行实际执行的命令；`None` 是不知道（会话找不到了）。
    pub commands: Option<CommandCount>,
}

fn local_date(ms: i64) -> Option<NaiveDate> {
    Local.timestamp_millis_opt(ms).single().map(|t| t.date_naive())
}

/// 当天（本机时区）的每一次运行、错过与跳过。运行记录以计划时刻归属日期，手动运行以开始时刻。
/// `facts` 给出每一次运行此刻的事实（还在跑吗、执行过几条命令）：记录里记下的那几项可以直接从传进去的 `run` 读。
pub fn day_lines(tasks: &[Task], date: NaiveDate, facts: impl Fn(&RunRecord) -> SessionFacts) -> Vec<Line> {
    let mut lines = Vec::new();
    for task in tasks {
        let group = task.workflow.as_ref().map(|g| (g.id.clone(), g.name.clone()));
        let mut seen = HashSet::new();
        for run in task.recent_runs.iter().chain(task.last_run.iter()) {
            let key = run.id.clone().unwrap_or_else(|| format!("{}:{}", run.at, run.session_id));
            if !seen.insert(key) || local_date(run.scheduled_for.unwrap_or(run.at)) != Some(date) {
                continue;
            }
            lines.push(run_line(task, group.clone(), run, facts(run)));
        }
        for skip in task.recent_skips.iter().filter(|s| local_date(s.at) == Some(date)) {
            lines.push(Line {
                task_id: task.id.clone(),
                task_name: task.name.clone(),
                group: group.clone(),
                workspace: task.workspace.clone(),
                scheduled_for: Some(skip.at),
                at: skip.at,
                finished_at: Some(skip.at),
                outcome: if skip.kind == Some(SkipKind::Missed) { Outcome::Missed } else { Outcome::Skipped },
                reason: skip.reason.clone(),
                session_id: String::new(),
                run_id: None,
                retry_of: None,
                template: task.workflow.as_ref().and_then(|member| member.template.clone()),
                confirm: confirm_of(task.workflow.as_ref(), Some(skip.at)),
                fields: task.workflow.as_ref().map(|member| member.fields.clone()).unwrap_or_default(),
                commands: None,
            });
        }
    }
    lines.sort_by(|a, b| (a.workspace.as_deref(), a.at, &a.task_id).cmp(&(b.workspace.as_deref(), b.at, &b.task_id)));
    lines
}

fn run_line(task: &Task, group: Option<(String, String)>, run: &RunRecord, facts: SessionFacts) -> Line {
    let outcome = match run.status {
        RunStatus::Running if facts.waiting => Outcome::WaitingApproval,
        RunStatus::Running if facts.alive => Outcome::Running,
        // 记录说还在跑、会话却已经没有在跑：软件退出时被打断
        RunStatus::Running => Outcome::Interrupted,
        RunStatus::Done if facts.platform_blocked => Outcome::Unsupported,
        RunStatus::Done => Outcome::Done,
        RunStatus::Failed if facts.platform_blocked => Outcome::Unsupported,
        RunStatus::Failed => Outcome::Failed,
        RunStatus::Interrupted => Outcome::Interrupted,
    };
    Line {
        task_id: task.id.clone(),
        task_name: task.name.clone(),
        group,
        workspace: task.workspace.clone(),
        scheduled_for: run.scheduled_for,
        at: run.at,
        finished_at: run.finished_at,
        outcome,
        reason: run.message.clone(),
        session_id: run.session_id.clone(),
        run_id: run.id.clone(),
        retry_of: run.retry_of.clone(),
        template: run.template.clone().or_else(|| task.workflow.as_ref().and_then(|member| member.template.clone())),
        confirm: confirm_of(task.workflow.as_ref(), run.scheduled_for),
        fields: task.workflow.as_ref().map(|member| member.fields.clone()).unwrap_or_default(),
        commands: facts.commands,
    }
}

/// 这一批要不要人确认、确认过没有。手动运行（没有计划时刻）不属于任何一批，没有确认这回事。
fn confirm_of(group: Option<&WorkflowMember>, scheduled_for: Option<i64>) -> Option<Confirm> {
    let (group, at) = (group?, scheduled_for?);
    Some(Confirm { message: group.confirm.clone()?, done: group.confirmed.contains(&at) })
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub done: u32,
    pub failed: u32,
    pub unsupported: u32,
    pub waiting: u32,
    pub running: u32,
    pub interrupted: u32,
    pub missed: u32,
    pub skipped: u32,
}

impl Totals {
    pub fn of<'a>(lines: impl IntoIterator<Item = &'a Line>) -> Self {
        let mut t = Self::default();
        for line in lines {
            match line.outcome {
                Outcome::Done => t.done += 1,
                Outcome::Failed => t.failed += 1,
                Outcome::Unsupported => t.unsupported += 1,
                Outcome::WaitingApproval => t.waiting += 1,
                Outcome::Running => t.running += 1,
                Outcome::Interrupted => t.interrupted += 1,
                Outcome::Missed => t.missed += 1,
                Outcome::Skipped => t.skipped += 1,
            }
        }
        t
    }

    pub fn total(&self) -> u32 {
        self.done
            + self.failed
            + self.unsupported
            + self.waiting
            + self.running
            + self.interrupted
            + self.missed
            + self.skipped
    }

    /// 需要人看一眼的有几项。
    pub fn attention(&self) -> u32 {
        self.failed + self.unsupported + self.waiting + self.interrupted + self.missed + self.skipped
    }
}

/// 同一个检查组在同一个计划时刻触发的那一批。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    pub group_id: String,
    pub group_name: String,
    pub scheduled_for: i64,
    pub totals: Totals,
    pub template: Option<TemplateRef>,
    pub confirm: Option<Confirm>,
}

impl Batch {
    /// 这一批都有了结局（没有还在跑或等人的）。
    pub fn finished(&self) -> bool {
        self.totals.running == 0 && self.totals.waiting == 0
    }

    /// 报告已经出来、等人点「确认」。
    pub fn awaiting_confirmation(&self) -> bool {
        self.finished() && self.confirm.as_ref().is_some_and(|confirm| !confirm.done)
    }
}

/// 把检查组的行按计划时刻分批。手动运行（没有计划时刻）不属于任何一批。
pub fn batches(lines: &[Line]) -> Vec<Batch> {
    let mut keys: Vec<(String, String, i64)> = Vec::new();
    for line in lines {
        if let (Some((id, name)), Some(at)) = (&line.group, line.scheduled_for)
            && !keys.iter().any(|(i, _, a)| i == id && *a == at)
        {
            keys.push((id.clone(), name.clone(), at));
        }
    }
    keys.sort_by(|a, b| (a.2, &a.0).cmp(&(b.2, &b.0)));
    keys.into_iter()
        .map(|(group_id, group_name, scheduled_for)| {
            let members: Vec<&Line> = lines.iter().filter(|l| in_batch(l, &group_id, scheduled_for)).collect();
            Batch {
                totals: Totals::of(members.iter().copied()),
                template: members.iter().find_map(|line| line.template.clone()),
                confirm: members.iter().find_map(|line| line.confirm.clone()),
                group_id,
                group_name,
                scheduled_for,
            }
        })
        .collect()
}

fn in_batch(line: &Line, group_id: &str, at: i64) -> bool {
    line.scheduled_for == Some(at) && line.group.as_ref().is_some_and(|(id, _)| id == group_id)
}

/// 一句话的摘要，用在汇总提醒里：「3 个项目：1 完成 · 1 失败 · 1 平台不支持」。
pub fn summary_line(totals: &Totals) -> String {
    let mut parts: Vec<String> = Vec::new();
    for (n, label) in [
        (totals.done, Outcome::Done.label()),
        (totals.failed, Outcome::Failed.label()),
        (totals.unsupported, Outcome::Unsupported.label()),
        (totals.waiting, Outcome::WaitingApproval.label()),
        (totals.running, Outcome::Running.label()),
        (totals.interrupted, Outcome::Interrupted.label()),
        (totals.missed, Outcome::Missed.label()),
        (totals.skipped, Outcome::Skipped.label()),
    ] {
        if n > 0 {
            parts.push(format!("{n} {label}"));
        }
    }
    ::djg_l10n::t!("共 {total} 项：{detail}"; total: totals.total(), detail: parts.join(" · "))
}

#[cfg(test)]
mod tests {
    use chrono::{NaiveTime, TimeZone};

    use super::*;
    use crate::schedule::{Schedule, SkippedRun, WorkflowMember};

    fn at(date: NaiveDate, h: u32) -> i64 {
        let naive = date.and_time(NaiveTime::from_hms_opt(h, 0, 0).unwrap());
        Local.from_local_datetime(&naive).earliest().unwrap().timestamp_millis()
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 15).unwrap()
    }

    fn task(id: &str, dir: &str) -> Task {
        let mut t = Task::new(id, "check", Schedule::Daily { hour: 9, minute: 0 }, 0);
        t.id = id.into();
        t.workspace = Some(dir.into());
        t.workflow = Some(WorkflowMember::new("g1", "morning"));
        t
    }

    fn run(id: &str, status: RunStatus, scheduled: i64, message: &str) -> RunRecord {
        RunRecord {
            id: Some(id.into()),
            scheduled_for: Some(scheduled),
            retry_of: None,
            at: scheduled + 1_000,
            reserved_daily: 0,
            budget_day: None,
            session_id: format!("s-{id}"),
            agent_run_id: None,
            status,
            finished_at: (status != RunStatus::Running).then_some(scheduled + 60_000),
            message: message.into(),
            template: None,
            platform_blocked: false,
            commands: None,
        }
    }

    fn template(revision: u32) -> TemplateRef {
        TemplateRef { id: "daily".into(), name: "每日检查".into(), revision }
    }

    #[test]
    fn three_projects_at_nine_make_one_batch_with_each_outcome_listed() {
        let nine = at(day(), 9);
        let mut web = task("web", "/p/web");
        web.last_run = Some(run("r1", RunStatus::Done, nine, "ok"));
        let mut api = task("api", "/p/api");
        api.last_run = Some(run("r2", RunStatus::Failed, nine, "401"));
        let mut docs = task("docs", "/p/docs");
        docs.last_run = Some(run("r3", RunStatus::Done, nine, "blocked"));
        let tasks = vec![web, api, docs];

        let lines = day_lines(&tasks, day(), |run| SessionFacts {
            platform_blocked: run.session_id == "s-r3",
            ..Default::default()
        });
        assert_eq!(lines.len(), 3);
        let by_task = |id: &str| lines.iter().find(|l| l.task_id == id).unwrap().outcome;
        assert_eq!(by_task("web"), Outcome::Done);
        assert_eq!(by_task("api"), Outcome::Failed);
        assert_eq!(by_task("docs"), Outcome::Unsupported);

        let batches = batches(&lines);
        assert_eq!(batches.len(), 1, "one batch for the shared 09:00 trigger");
        assert!(batches[0].finished());
        assert_eq!(batches[0].totals.total(), 3);
        assert_eq!(batches[0].totals.attention(), 2);
    }

    #[test]
    fn runs_belong_to_the_day_they_were_scheduled_for_and_are_not_listed_twice() {
        let mut t = task("a", "/p/a");
        let yesterday = at(day().pred_opt().unwrap(), 23);
        let today = at(day(), 9);
        // 昨晚计划、今天凌晨才跑完的一次，仍然算昨天
        let mut late = run("late", RunStatus::Done, yesterday, "");
        late.at = today - 3_600_000;
        t.recent_runs = vec![late, run("today", RunStatus::Done, today, "")];
        t.last_run = Some(run("today", RunStatus::Done, today, ""));
        let lines = day_lines(&[t], day(), |_| SessionFacts::default());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].run_id.as_deref(), Some("today"));
    }

    #[test]
    fn a_run_still_marked_running_with_a_dead_session_is_interrupted() {
        let nine = at(day(), 9);
        let mut t = task("a", "/p/a");
        t.last_run = Some(run("r", RunStatus::Running, nine, ""));
        let dead = day_lines(&[t.clone()], day(), |_| SessionFacts::default());
        assert_eq!(dead[0].outcome, Outcome::Interrupted);
        let alive = day_lines(&[t.clone()], day(), |_| SessionFacts { alive: true, ..Default::default() });
        assert_eq!(alive[0].outcome, Outcome::Running);
        let waiting = day_lines(&[t], day(), |_| SessionFacts { alive: true, waiting: true, ..Default::default() });
        assert_eq!(waiting[0].outcome, Outcome::WaitingApproval);
        assert!(waiting[0].outcome.is_open());
    }

    #[test]
    fn missed_and_skipped_are_listed_separately_without_a_session() {
        let nine = at(day(), 9);
        let mut t = task("a", "/p/a");
        t.recent_skips = vec![
            SkippedRun { at: nine, reason: "late".into(), kind: Some(SkipKind::Missed) },
            SkippedRun { at: nine + 60_000, reason: "busy".into(), kind: Some(SkipKind::Overlap) },
            SkippedRun { at: nine + 120_000, reason: "old record".into(), kind: None },
        ];
        let lines = day_lines(&[t], day(), |_| SessionFacts::default());
        let outcomes: Vec<Outcome> = lines.iter().map(|l| l.outcome).collect();
        assert_eq!(outcomes, [Outcome::Missed, Outcome::Skipped, Outcome::Skipped]);
        assert!(lines.iter().all(|l| l.session_id.is_empty()));
        let totals = Totals::of(&lines);
        assert_eq!((totals.missed, totals.skipped, totals.attention()), (1, 2, 3));
    }

    #[test]
    fn a_batch_is_unfinished_while_any_member_runs() {
        let nine = at(day(), 9);
        let mut a = task("a", "/p/a");
        a.last_run = Some(run("r1", RunStatus::Done, nine, ""));
        let mut b = task("b", "/p/b");
        b.last_run = Some(run("r2", RunStatus::Running, nine, ""));
        let lines = day_lines(&[a, b], day(), |_| SessionFacts { alive: true, ..Default::default() });
        let batches = batches(&lines);
        assert_eq!(batches.len(), 1);
        assert!(!batches[0].finished());
    }

    #[test]
    fn manual_runs_do_not_form_a_batch() {
        let mut a = task("a", "/p/a");
        let mut manual = run("m", RunStatus::Done, at(day(), 14), "");
        manual.scheduled_for = None;
        a.last_run = Some(manual);
        let lines = day_lines(&[a], day(), |_| SessionFacts::default());
        assert_eq!(lines.len(), 1);
        assert!(batches(&lines).is_empty());
    }

    #[test]
    fn each_run_keeps_the_template_version_it_started_with() {
        let nine = at(day(), 9);
        let mut t = task("a", "/p/a");
        // 任务现在属于第 3 版；这天早上那次运行开始时用的是第 2 版
        t.workflow.as_mut().unwrap().template = Some(template(3));
        let mut old = run("old", RunStatus::Done, nine, "");
        old.template = Some(template(2));
        t.last_run = Some(old);
        t.recent_skips = vec![SkippedRun { at: nine + 60_000, reason: "busy".into(), kind: Some(SkipKind::Overlap) }];
        let lines = day_lines(&[t], day(), |_| SessionFacts::default());
        let revision =
            |outcome: Outcome| lines.iter().find(|l| l.outcome == outcome).unwrap().template.as_ref().unwrap().revision;
        assert_eq!(revision(Outcome::Done), 2, "the report traces back to the version that actually ran");
        assert_eq!(revision(Outcome::Skipped), 3, "no run happened, so it names the group's current version");
        // 没有模板的检查组、老版本的运行记录：没有模板信息，照常出报告
        let mut plain = task("b", "/p/b");
        plain.last_run = Some(run("r", RunStatus::Done, nine, ""));
        assert!(day_lines(&[plain], day(), |_| SessionFacts::default())[0].template.is_none());
    }

    #[test]
    fn a_batch_names_its_template_and_waits_for_confirmation_only_when_finished() {
        let nine = at(day(), 9);
        let build = |confirm: Option<&str>, confirmed: &[i64], running: bool| {
            let mut tasks = Vec::new();
            for (id, status) in
                [("a", RunStatus::Done), ("b", if running { RunStatus::Running } else { RunStatus::Failed })]
            {
                let mut t = task(id, &format!("/p/{id}"));
                let member = t.workflow.as_mut().unwrap();
                member.template = Some(template(2));
                member.confirm = confirm.map(str::to_owned);
                member.confirmed = confirmed.to_vec();
                t.last_run = Some(run(id, status, nine, ""));
                tasks.push(t);
            }
            batches(&day_lines(&tasks, day(), |_| SessionFacts { alive: true, ..Default::default() }))
        };
        // 报告出来了、没确认过：等人确认
        let waiting = &build(Some("看过了吗"), &[], false)[0];
        assert_eq!(waiting.template, Some(template(2)));
        assert_eq!(waiting.confirm, Some(Confirm { message: "看过了吗".into(), done: false }));
        assert!(waiting.awaiting_confirmation());
        // 确认过（记的是这一批的计划时刻）
        let done = &build(Some("看过了吗"), &[nine], false)[0];
        assert!(done.confirm.as_ref().unwrap().done && !done.awaiting_confirmation());
        // 确认的是别的批次：这一批仍然在等
        assert!(build(Some("看过了吗"), &[nine - 86_400_000], false)[0].awaiting_confirmation());
        // 还有检查在跑：先别要人确认
        let running = &build(Some("看过了吗"), &[], true)[0];
        assert!(!running.finished() && !running.awaiting_confirmation());
        // 模板里没有人工确认这一步
        assert!(build(None, &[], false)[0].confirm.is_none());
        assert!(!build(None, &[], false)[0].awaiting_confirmation());
    }

    #[test]
    fn manual_runs_and_old_groups_have_no_confirmation_and_commands_are_counted() {
        let nine = at(day(), 9);
        let mut t = task("a", "/p/a");
        let member = t.workflow.as_mut().unwrap();
        member.confirm = Some("确认".into());
        member.fields = vec![OutputField::Commands];
        let mut manual = run("m", RunStatus::Done, nine, "");
        manual.scheduled_for = None;
        t.last_run = Some(manual);
        let counted = |commands| SessionFacts { commands, ..Default::default() };
        let lines = day_lines(&[t.clone()], day(), |_| counted(Some(CommandCount { total: 3, failed: 1 })));
        assert!(lines[0].confirm.is_none(), "a manual run is not part of any batch");
        assert_eq!(lines[0].commands, Some(CommandCount { total: 3, failed: 1 }));
        assert_eq!(lines[0].fields, vec![OutputField::Commands]);
        // 执行过零条命令是「0 条」；会话找不到了才是「不知道」，两者不能混
        let zero = day_lines(&[t.clone()], day(), |_| counted(Some(CommandCount { total: 0, failed: 0 })));
        assert_eq!(zero[0].commands, Some(CommandCount { total: 0, failed: 0 }));
        let unknown = day_lines(&[t], day(), |_| counted(None));
        assert_eq!(unknown[0].commands, None);
    }
}
