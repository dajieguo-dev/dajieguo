//! 检查组与日报。
//!
//! 检查组：把几个项目里「断网只读」的定时任务编成一组，到点各自在自己的项目里开一个会话，同组最多同时跑两项，
//! 全部有了结局只发一条汇总提醒。日报：按天列出每个项目的结果，失败的可以一键重试，并附上站内提醒。
//!
//! 这里只管长什么样、怎么点；运行规则在 `djg_plugins::scheduler`，归集规则在 `djg_core::report`。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use chrono::{Local, NaiveDate, NaiveTime, TimeDelta};
use djg_core::report::{self, Batch, Line, Outcome};
use djg_core::schedule::{RunRecord, Task, WorkflowMember};
use djg_core::template::{OutputField, TemplateRef};
use djg_plugins::scheduler::report_is_read_only;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};

use crate::kit::{self, card, field, hint, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::schedules::{parse_time, when};
use crate::theme::Tone;

// ---- 日报 -------------------------------------------------------------------------------------

pub fn open_report(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    open_report_on(model, Local::now().date_naive(), window, cx);
}

/// 打开某一天的日报（通知中心里的「检查组结果已拿到」点进来就是那一天）。
pub fn open_report_on(model: Entity<Model>, date: NaiveDate, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ReportView::new(model, date, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("检查日报")))
            .w(px(820.))
            .h(px(620.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

/// 这一行能不能一键重试。
enum Retry {
    /// 不是当前失败的那一次：不显示按钮。
    Hidden,
    Ready(Box<RunRecord>),
    /// 失败了但不能自动重试，原因放在按钮的提示里。
    Blocked(String),
}

struct Entry {
    line: Line,
    retry: Retry,
}

pub(crate) struct ReportView {
    model: Entity<Model>,
    date: NaiveDate,
    /// 上次取数时的调度器版本与日期；变了才重新取，不在每一帧里折会话。
    loaded: Option<(u64, NaiveDate)>,
    entries: Vec<Entry>,
    batches: Vec<Batch>,
    /// 失败的那次运行 → 重试按钮的操作编号：同一次渲染出来的按钮连点，指向同一次重试。
    retry_ids: HashMap<String, String>,
    _watch: Subscription,
}

impl ReportView {
    fn new(model: Entity<Model>, date: NaiveDate, cx: &mut Context<Self>) -> Self {
        // 运行有了结果，窗口开着也要跟着变
        let watch = cx.observe(&model, |_, _, cx| cx.notify());
        Self {
            _watch: watch,
            model,
            date: date.min(Local::now().date_naive()),
            loaded: None,
            entries: Vec::new(),
            batches: Vec::new(),
            retry_ids: HashMap::new(),
        }
    }

    fn reload(&mut self, cx: &App) {
        let m = self.model.read(cx);
        let tasks = m.core.schedules.list();
        let lines = report::day_lines(&tasks, self.date, |run| {
            // 命令数、被平台挡下：读运行记录里记下的；只有还在跑的和旧版本的记录才去看会话
            let mut facts = m.core.schedules.run_facts(run);
            facts.waiting = !run.session_id.is_empty() && m.waiting_user(&run.session_id);
            facts
        });
        self.batches = report::batches(&lines);
        let mut entries: Vec<Entry> = lines
            .into_iter()
            .map(|line| {
                let retry = retry_of(m, &tasks, &line);
                Entry { line, retry }
            })
            .collect();
        entries.sort_by(|a, b| {
            (a.line.outcome.rank(), &a.line.workspace, a.line.at).cmp(&(
                b.line.outcome.rank(),
                &b.line.workspace,
                b.line.at,
            ))
        });
        self.entries = entries;
        self.loaded = Some((m.schedules_rev, self.date));
    }

    fn shift_day(&mut self, days: i64, cx: &mut Context<Self>) {
        self.date = (self.date + TimeDelta::days(days)).min(Local::now().date_naive());
        self.loaded = None;
        cx.notify();
    }

    fn go_to(&mut self, date: NaiveDate, cx: &mut Context<Self>) {
        self.date = date;
        self.loaded = None;
        cx.notify();
    }

    fn retry(&mut self, line: &Line, previous: &RunRecord, window: &mut Window, cx: &mut Context<Self>) {
        let key = line.run_id.clone().unwrap_or_default();
        let action = self.retry_ids.entry(key).or_insert_with(djg_core::new_id).clone();
        match self.model.read(cx).core.schedules.retry_read_only(&line.task_id, previous, &action) {
            Ok(_) => kit::ok(window, cx, ::djg_l10n::t!("已开始重试，只重新运行了这一项")),
            Err(e) => kit::fail(window, cx, e),
        }
        self.loaded = None;
        cx.notify();
    }

    /// 在报告里点「确认」：这一批看过了。只是一条记录，不会触发任何后续动作。
    fn confirm(&mut self, group_id: &str, scheduled_for: i64, window: &mut Window, cx: &mut Context<Self>) {
        match self.model.read(cx).core.schedules.confirm_batch(group_id, scheduled_for) {
            Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("已确认")),
            Err(e) => kit::fail(window, cx, e),
        }
        self.loaded = None;
        cx.notify();
    }

    fn open_session(&self, session_id: &str, window: &mut Window, cx: &mut App) {
        window.close_all_dialogs(cx);
        let session_id = session_id.to_owned();
        self.model.update(cx, |m, cx| m.select(Some(session_id), cx));
    }

    // ---- 画 ----

    fn header(&self, cx: &Context<Self>) -> AnyElement {
        let this = cx.entity();
        let today = Local::now().date_naive();
        h_flex()
            .gap_1()
            .items_center()
            .flex_wrap()
            .child(Button::new("report-prev").small().ghost().icon(IconName::ChevronLeft).on_click({
                let this = this.clone();
                move |_, _, cx| this.update(cx, |view, cx| view.shift_day(-1, cx))
            }))
            .child(div().min_w(px(120.)).text_sm().font_semibold().text_center().child(day_title(self.date)))
            .child(
                Button::new("report-next")
                    .small()
                    .ghost()
                    .icon(IconName::ChevronRight)
                    .disabled(self.date >= today)
                    .on_click({
                        let this = this.clone();
                        move |_, _, cx| this.update(cx, |view, cx| view.shift_day(1, cx))
                    }),
            )
            .when(self.date != today, |row| {
                row.child(Button::new("report-today").small().outline().label(::djg_l10n::t!("回到今天")).on_click({
                    let this = this.clone();
                    move |_, _, cx| this.update(cx, |view, cx| view.go_to(today, cx))
                }))
            })
            .into_any_element()
    }

    fn report_body(&self, cx: &Context<Self>) -> Div {
        if self.entries.is_empty() {
            return v_flex().gap_2().child(card(cx).child(hint(::djg_l10n::t!("这一天没有运行记录。"), cx)).child(
                note(
                    ::djg_l10n::t!("检查组到点会按项目分头运行；也可以在「设置 → 定时任务」里点「立即运行整组」。"),
                    cx,
                ),
            ));
        }
        let in_batch = |entry: &Entry, batch: &Batch| {
            entry.line.scheduled_for == Some(batch.scheduled_for)
                && entry.line.group.as_ref().is_some_and(|(id, _)| *id == batch.group_id)
        };
        let mut shown: HashSet<usize> = HashSet::new();
        let mut body = v_flex().gap_3();
        for (bix, batch) in self.batches.iter().enumerate() {
            let rows: Vec<AnyElement> = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| in_batch(entry, batch))
                .map(|(ix, entry)| {
                    shown.insert(ix);
                    self.entry_row(ix, entry, batch.template.as_ref(), cx)
                })
                .collect();
            let title = ::djg_l10n::t!("检查组「{name}」· {time}"; name: batch.group_name.clone(), time: when(batch.scheduled_for));
            let state = if batch.finished() {
                tag(if batch.totals.attention() == 0 { Tone::Good } else { Tone::Warn }, ::djg_l10n::t!("已完成"), cx)
            } else {
                tag(Tone::Info, ::djg_l10n::t!("进行中"), cx)
            };
            body = body.child(
                card(cx)
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .flex_wrap()
                            .child(div().font_semibold().child(title))
                            .child(state)
                            .children(batch.template.as_ref().map(|template| tag(Tone::Quiet, template.label(), cx))),
                    )
                    .child(note(report::summary_line(&batch.totals), cx))
                    .children(self.confirm_row(bix, batch, cx))
                    .children(rows),
            );
        }
        let others: Vec<AnyElement> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(ix, _)| !shown.contains(ix))
            .map(|(ix, entry)| self.entry_row(ix, entry, None, cx))
            .collect();
        if !others.is_empty() {
            body = body.child(
                card(cx)
                    .gap_1()
                    .child(div().font_semibold().child(::djg_l10n::t!("其他运行")))
                    .child(note(::djg_l10n::t!("单独的定时任务、手动运行和重试，不计入检查组的汇总。"), cx))
                    .children(others),
            );
        }
        body
    }

    /// 检查组的「人工确认」：报告出来之后等人点一次；没跑完先不要确认。
    fn confirm_row(&self, ix: usize, batch: &Batch, cx: &Context<Self>) -> Option<Div> {
        let confirm = batch.confirm.as_ref()?;
        let row = h_flex().gap_2().items_center().flex_wrap().py_1();
        Some(if confirm.done {
            row.child(tag(Tone::Good, ::djg_l10n::t!("已确认"), cx)).child(note(confirm.message.clone(), cx))
        } else if batch.finished() {
            let this = cx.entity();
            let (group_id, at) = (batch.group_id.clone(), batch.scheduled_for);
            row.child(tag(Tone::Warn, ::djg_l10n::t!("待确认"), cx))
                .child(div().text_sm().child(confirm.message.clone()))
                .child(
                    Button::new(("report-confirm", ix))
                        .small()
                        .primary()
                        .label(::djg_l10n::t!("确认"))
                        .tooltip(::djg_l10n::t!("只是记一笔：这一批你看过了。不会触发任何后续动作。"))
                        .on_click(move |_, window, cx| {
                            this.update(cx, |view, cx| view.confirm(&group_id, at, window, cx));
                        }),
                )
        } else {
            row.child(tag(Tone::Quiet, ::djg_l10n::t!("待确认"), cx))
                .child(note(::djg_l10n::t!("这一批都跑完以后才能确认。"), cx))
        })
    }

    fn entry_row(
        &self,
        ix: usize,
        entry: &Entry,
        batch_template: Option<&TemplateRef>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let line = &entry.line;
        let project = match line.workspace.as_deref() {
            Some(dir) => kit::dir_name(Path::new(dir)),
            None => crate::model::global_label().to_string(),
        };
        let reason = match line.outcome {
            // 模板选了「回复摘要」，完成的检查也把最后一段回复的开头列出来
            Outcome::Done if line.fields.contains(&OutputField::Summary) => line.reason.clone(),
            Outcome::Done | Outcome::Running => String::new(),
            Outcome::Unsupported => ::djg_l10n::t!("这个系统没有命令沙箱，需要运行命令的检查没法做。").to_owned(),
            Outcome::Interrupted => ::djg_l10n::t!("运行被打断了（软件退出或电脑睡眠）。").to_owned(),
            _ => line.reason.clone(),
        };
        let mut facts = vec![when(line.at)];
        if line.fields.contains(&OutputField::Duration)
            && let Some(done) = line.finished_at
        {
            facts.push(
                ::djg_l10n::t!("用时 {time}"; time: kit::duration_ms(done.saturating_sub(line.at).max(0) as u64)),
            );
        }
        if line.fields.contains(&OutputField::Commands)
            && let Some(commands) = line.commands
        {
            facts.push(match (commands.total, commands.failed) {
                (0, _) => ::djg_l10n::t!("没有执行命令").to_owned(),
                (n, 0) => ::djg_l10n::t!("执行了 {n} 条命令"; n: n),
                (n, failed) => ::djg_l10n::t!("执行了 {n} 条命令，其中 {failed} 条没成功"; n: n, failed: failed),
            });
        }
        // 这一行用的模板版本和整批不一样（或者不属于任何一批）时单独写出来，追溯得到
        if let Some(template) = line.template.as_ref().filter(|template| batch_template != Some(*template)) {
            facts.push(template.label());
        }
        let clock = facts.join(" · ");
        let this = cx.entity();
        let sid = line.session_id.clone();
        let open = Button::new(("report-open", ix))
            .small()
            .outline()
            .icon(IconName::MessageSquare)
            .label(::djg_l10n::t!("查看会话"))
            .disabled(sid.is_empty())
            .on_click({
                let this = this.clone();
                move |_, window, cx| this.update(cx, |view, cx| view.open_session(&sid, window, cx))
            });
        let retry = match &entry.retry {
            Retry::Hidden => None,
            Retry::Blocked(why) => Some(
                Button::new(("report-retry", ix))
                    .small()
                    .outline()
                    .icon(IconName::RotateCw)
                    .label(::djg_l10n::t!("重试检查"))
                    .disabled(true)
                    .tooltip(why.clone()),
            ),
            Retry::Ready(previous) => {
                let (line, previous) = (line.clone(), previous.clone());
                Some(
                    Button::new(("report-retry", ix))
                        .small()
                        .outline()
                        .icon(IconName::RotateCw)
                        .label(::djg_l10n::t!("重试检查"))
                        .tooltip(::djg_l10n::t!("只重新运行这一项，已完成的项目不会再动"))
                        .on_click(move |_, window, cx| {
                            this.update(cx, |view, cx| view.retry(&line, &previous, window, cx));
                        }),
                )
            }
        };
        h_flex()
            .gap_3()
            .items_start()
            .py_2()
            .border_t_1()
            .border_color(theme.border)
            .child(div().w(px(84.)).flex_shrink_0().child(outcome_tag(line.outcome, cx)))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().min_w_0().truncate().text_sm().font_semibold().child(project))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(line.task_name.clone()),
                            )
                            .when(line.retry_of.is_some(), |row| {
                                row.child(tag(Tone::Quiet, ::djg_l10n::t!("重试"), cx))
                            }),
                    )
                    .child(note(clock, cx))
                    .when(!reason.is_empty(), |col| {
                        col.child(div().text_xs().text_color(theme.muted_foreground).line_clamp(2).child(reason))
                    }),
            )
            .child(h_flex().gap_1().flex_shrink_0().children(retry).child(open))
            .into_any_element()
    }
}

impl Render for ReportView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rev = self.model.read(cx).schedules_rev;
        if self.loaded != Some((rev, self.date)) {
            self.reload(cx);
        }
        let body = self.report_body(cx);
        v_flex()
            .size_full()
            .min_h_0()
            .gap_3()
            .p_4()
            .child(hint(
                ::djg_l10n::t!("「已完成」只表示 Agent 回复了；检查有没有真的通过，要打开会话看它实际跑了什么。"),
                cx,
            ))
            .child(self.header(cx))
            .child(v_flex().id("report-body").flex_1().min_h_0().overflow_y_scroll().gap_3().child(body))
    }
}

/// 失败的运行要不要给「重试检查」：只有这个任务当前失败的那一次才给，不能重试的说明原因。
fn retry_of(m: &Model, tasks: &[Task], line: &Line) -> Retry {
    if line.outcome != Outcome::Failed {
        return Retry::Hidden;
    }
    let Some(task) = tasks.iter().find(|task| task.id == line.task_id) else { return Retry::Hidden };
    let Some(run) = task.last_run.as_ref().filter(|run| run.id.is_some() && run.id == line.run_id) else {
        return Retry::Hidden;
    };
    match m.core.schedules.retry_blocker(task, run) {
        Some(why) => Retry::Blocked(why),
        None => Retry::Ready(Box::new(run.clone())),
    }
}

fn day_title(date: NaiveDate) -> String {
    let days = (date - Local::now().date_naive()).num_days();
    let short = date.format("%m-%d");
    match days {
        0 => ::djg_l10n::t!("今天（{day}）"; day: short),
        -1 => ::djg_l10n::t!("昨天（{day}）"; day: short),
        _ => date.format("%Y-%m-%d").to_string(),
    }
}

fn outcome_tag(outcome: Outcome, cx: &App) -> impl IntoElement {
    let tone = match outcome {
        Outcome::Done => Tone::Good,
        Outcome::Failed => Tone::Bad,
        Outcome::Running => Tone::Info,
        Outcome::Unsupported | Outcome::WaitingApproval | Outcome::Interrupted | Outcome::Missed => Tone::Warn,
        Outcome::Skipped => Tone::Quiet,
    };
    tag(tone, outcome.label(), cx)
}

// ---- 编为检查组 --------------------------------------------------------------------------------

pub fn open_group_dialog(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let form = cx.new(|cx| GroupForm::new(model, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let form = form.clone();
        dialog.title(::djg_l10n::t!("编为检查组")).w(px(640.)).child(form)
    });
}

struct GroupForm {
    model: Entity<Model>,
    name: Entity<InputState>,
    time: Entity<InputState>,
    picked: HashSet<String>,
    _subs: Vec<Subscription>,
}

impl GroupForm {
    fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(::djg_l10n::t!("例如：每日检查"))
                .default_value(::djg_l10n::t!("每日检查"))
        });
        let time = cx.new(|cx| InputState::new(window, cx).placeholder("09:00").default_value("09:00"));
        // 名称、时间一改，下面的预览和按钮可用与否跟着变
        let subs = [&name, &time]
            .into_iter()
            .map(|state| {
                cx.subscribe(state, |_, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                })
            })
            .collect();
        Self { model, name, time, picked: HashSet::new(), _subs: subs }
    }

    /// 选中的任务能不能编成一组：全部合格、项目目录各不相同、名称和时间填对了。
    fn problem(&self, tasks: &[Task], cx: &App) -> Option<String> {
        let picked: Vec<&Task> = tasks.iter().filter(|task| self.picked.contains(&task.id)).collect();
        if picked.len() < 2 {
            return Some(::djg_l10n::t!("至少选两个项目的任务。").into());
        }
        let mut dirs = HashSet::new();
        for task in &picked {
            let dir = task.workspace.as_deref().and_then(|p| std::fs::canonicalize(p).ok());
            if dir.is_none_or(|dir| !dirs.insert(dir)) {
                return Some(::djg_l10n::t!("每个项目只能选一个任务，请去掉同一个项目目录里多选的那些。").into());
            }
        }
        if self.name.read(cx).value().trim().is_empty() {
            return Some(::djg_l10n::t!("给检查组起个名字。").into());
        }
        parse_time(&self.time.read(cx).value()).err()
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let tasks = self.model.read(cx).core.schedules.list();
        if let Some(why) = self.problem(&tasks, cx) {
            kit::fail(window, cx, why);
            return;
        }
        let time = match parse_time(&self.time.read(cx).value()) {
            Ok(time) => time,
            Err(e) => return kit::fail(window, cx, e),
        };
        let name = self.name.read(cx).value().trim().to_owned();
        let ids: Vec<String> =
            tasks.iter().filter(|task| self.picked.contains(&task.id)).map(|task| task.id.clone()).collect();
        match self.model.read(cx).core.schedules.group_daily(name, time, &ids) {
            Ok(()) => {
                kit::ok(window, cx, ::djg_l10n::t!("检查组已创建"));
                window.close_dialog(cx);
            }
            Err(e) => kit::fail(window, cx, e),
        }
    }
}

/// 这个任务现在不能编进检查组的原因。
fn why_not(task: &Task) -> Option<String> {
    if let Some(group) = &task.workflow {
        return Some(::djg_l10n::t!("已在检查组「{name}」里"; name: group.name.clone()));
    }
    if task.is_running() {
        return Some(::djg_l10n::t!("正在运行").into());
    }
    if !report_is_read_only(task) {
        return Some(::djg_l10n::t!("要先改成断网只读：计划模式、只读沙箱、不联网").into());
    }
    match task.workspace.as_deref() {
        None => Some(::djg_l10n::t!("没有指定项目文件夹").into()),
        Some(dir) if !Path::new(dir).is_dir() => Some(::djg_l10n::t!("项目文件夹不存在").into()),
        Some(_) => None,
    }
}

impl Render for GroupForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let tasks = self.model.read(cx).core.schedules.list();
        let theme = cx.theme();
        let rows = tasks.iter().enumerate().map(|(ix, task)| {
            let blocked = why_not(task);
            let on = self.picked.contains(&task.id);
            let id = task.id.clone();
            let project = match task.workspace.as_deref() {
                Some(dir) => kit::dir_name(Path::new(dir)),
                None => crate::model::global_label().to_string(),
            };
            h_flex()
                .gap_3()
                .items_center()
                .py_1p5()
                .child(Checkbox::new(("group-pick", ix)).checked(on).disabled(blocked.is_some()).on_change({
                    let this = this.clone();
                    move |checked, _, cx| {
                        let (checked, id) = (*checked, id.clone());
                        this.update(cx, |form, cx| {
                            if checked {
                                form.picked.insert(id);
                            } else {
                                form.picked.remove(&id);
                            }
                            cx.notify();
                        })
                    }
                }))
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .child(div().min_w_0().truncate().text_sm().child(task.name.clone()))
                        .child(note(format!("{project} · {}", task.schedule.describe()), cx)),
                )
                .children(blocked.map(|why| note(why, cx)))
        });
        let list = if tasks.is_empty() {
            v_flex()
                .child(hint(
                    ::djg_l10n::t!("还没有定时任务。先在「设置 → 定时任务」里为每个项目新建一个只读检查。"),
                    cx,
                ))
                .into_any_element()
        } else {
            v_flex().id("group-tasks").max_h(px(260.)).overflow_y_scroll().children(rows).into_any_element()
        };

        let problem = self.problem(&tasks, cx);
        let preview = match &problem {
            None => {
                let time = parse_time(&self.time.read(cx).value()).unwrap_or(NaiveTime::MIN);
                let names: Vec<&str> =
                    tasks.iter().filter(|task| self.picked.contains(&task.id)).map(|task| task.name.as_str()).collect();
                note(
                    ::djg_l10n::t!(
                        "每天 {time} 运行 {n} 个项目的检查：{names}。同一时间最多跑两项，其余排队；全部有了结局只发一条汇总提醒。";
                        time: time.format("%H:%M"), n: names.len(), names: names.join(::djg_l10n::t!("、"))
                    ),
                    cx,
                )
            }
            Some(why) => note(why.clone(), cx).text_color(theme.warning),
        };

        v_flex()
            .gap_3()
            .child(hint(
                ::djg_l10n::t!(
                    "把几个项目里的只读检查编成一组：到点各自在自己的项目里开一个会话。编入后时间和权限由检查组统一管理，随时可以解散。"
                ),
                cx,
            ))
            .child(field(::djg_l10n::t!("名称"), Input::new(&self.name)))
            .child(field(::djg_l10n::t!("每天几点运行"), div().w(px(120.)).child(Input::new(&self.time))))
            .child(field(::djg_l10n::t!("选择要编入的任务（断网只读、项目目录各不相同）"), list))
            .child(preview)
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("group-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("group-create")
                            .primary()
                            .label(::djg_l10n::t!("创建检查组"))
                            .disabled(problem.is_some())
                            .on_click(move |_, window, cx| this.update(cx, |form, cx| form.submit(window, cx))),
                    ),
            )
    }
}

// ---- 设置页里的检查组 ----------------------------------------------------------------------------

/// 一个检查组在「定时任务」页里的样子：组的信息和操作，下面跟着各成员的任务卡片。
pub fn group_block(
    model: &Entity<Model>,
    gix: usize,
    group: &WorkflowMember,
    members: &[&Task],
    cards: Vec<Div>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    let next = members.iter().filter(|task| task.enabled).filter_map(|task| task.next_run).min();
    let projects: Vec<String> = members
        .iter()
        .map(|task| match task.workspace.as_deref() {
            Some(dir) => kit::dir_name(Path::new(dir)),
            None => crate::model::global_label().to_string(),
        })
        .collect();
    let schedule = members.first().map(|task| task.schedule.describe()).unwrap_or_default();
    let running = members.iter().filter(|task| task.is_running()).count();
    let any_on = members.iter().any(|task| task.enabled);
    let id = group.id.clone();
    // 模板之后出了新版本：只提醒一句。这个组仍按建它的那一版运行，不会自己变
    let newer = group.template.as_ref().and_then(|template| {
        let latest = model.read(cx).core.templates.get(&template.id)?.template.revision;
        (latest > template.revision).then_some((template.name.clone(), template.revision, latest))
    });
    let actions = h_flex()
        .gap_2()
        .flex_wrap()
        .child({
            let (model, id) = (model.clone(), id.clone());
            let button = Button::new(("group-enable", gix)).small().icon(if any_on { IconName::Pause } else { IconName::Play });
            if any_on {
                button.outline().label(::djg_l10n::t!("停用整组"))
            } else {
                button.primary().label(::djg_l10n::t!("启用整组"))
            }
            .tooltip(::djg_l10n::t!("整组一起启用或停用：启用要求每个成员都还是断网只读"))
            .on_click(move |_, window, cx| match model.read(cx).core.schedules.set_group_enabled(&id, !any_on) {
                Ok(n) if any_on => kit::ok(window, cx, ::djg_l10n::t!("已停用 {n} 个检查"; n: n)),
                Ok(n) => kit::ok(window, cx, ::djg_l10n::t!("已启用 {n} 个检查，到点会自动运行"; n: n)),
                Err(e) => kit::fail(window, cx, e),
            })
        })
        .child({
            let (model, id) = (model.clone(), id.clone());
            Button::new(("group-run", gix))
                .small()
                .outline()
                .icon(IconName::Play)
                .label(::djg_l10n::t!("立即运行整组"))
                .tooltip(::djg_l10n::t!("同一时间最多跑两项，其余排队；不影响原定的下一次"))
                .on_click(move |_, window, cx| match model.read(cx).core.schedules.run_group_now(&id) {
                    Ok(n) => kit::ok(window, cx, ::djg_l10n::t!("已排队 {n} 项，同一时间最多跑两项"; n: n)),
                    Err(e) => kit::fail(window, cx, e),
                })
        })
        .child({
            let model = model.clone();
            Button::new(("group-report", gix))
                .small()
                .outline()
                .icon(IconName::ListChecks)
                .label(::djg_l10n::t!("检查日报"))
                .on_click(move |_, window, cx| open_report(model.clone(), window, cx))
        })
        .child({
            let (model, id, name) = (model.clone(), id.clone(), group.name.clone());
            Button::new(("group-dissolve", gix)).small().ghost().label(::djg_l10n::t!("解散检查组")).on_click(
                move |_, window, cx| {
                    let (model, id) = (model.clone(), id.clone());
                    kit::confirm(
                        window,
                        cx,
                        ::djg_l10n::t!("解散这个检查组？"),
                        ::djg_l10n::t!("「{name}」解散后，里面的任务变回各自独立的定时任务，时间和运行记录都保留。"; name: name.clone()),
                        ::djg_l10n::t!("解散"),
                        false,
                        move |window, cx| {
                            if let Err(e) = model.read(cx).core.schedules.dissolve_group(&id) {
                                kit::fail(window, cx, e);
                            }
                        },
                    );
                },
            )
        });
    v_flex()
        .gap_2()
        .child(
            card(cx)
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .text_sm()
                                .font_semibold()
                                .child(::djg_l10n::t!("检查组「{name}」"; name: group.name.clone())),
                        )
                        .child(tag(Tone::Info, ::djg_l10n::t!("{n} 个项目"; n: members.len()), cx))
                        .children(group.template.as_ref().map(|template| tag(Tone::Quiet, template.label(), cx)))
                        .when(!any_on, |row| row.child(tag(Tone::Warn, ::djg_l10n::t!("还没有启用"), cx)))
                        .when(running > 0, |row| {
                            row.child(tag(Tone::Info, ::djg_l10n::t!("{n} 项运行中"; n: running), cx))
                        }),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(schedule)
                        .child("·")
                        .child(projects.join(::djg_l10n::t!("、")))
                        .when_some(next, |row, at| row.child("·").child(::djg_l10n::t!("下次运行：{}", when(at)))),
                )
                .when(group.confirm.is_some(), |col| {
                    col.child(note(::djg_l10n::t!("每批报告出来后，需要你在「检查日报」里点一次确认。"), cx))
                })
                .children(newer.map(|(name, used, latest)| {
                    note(
                        ::djg_l10n::t!(
                            "模板「{name}」已经更新到第 {latest} 版；这个检查组仍按建它时的第 {used} 版运行，不会自动改。要用新版本，请用模板另建一个检查组。";
                            name: name, latest: latest, used: used
                        ),
                        cx,
                    )
                }))
                .child(actions),
        )
        .child(v_flex().gap_2().pl_4().children(cards))
}

/// 成员任务卡片上的「移出检查组」。
pub fn detach_button(model: &Entity<Model>, ix: usize, task: &Task) -> Button {
    let (model, id, name) = (model.clone(), task.id.clone(), task.name.clone());
    Button::new(("task-detach", ix))
        .small()
        .ghost()
        .label(::djg_l10n::t!("移出检查组"))
        .tooltip(::djg_l10n::t!("移出后可以单独改时间和权限；其余成员照常运行"))
        .on_click(move |_, window, cx| {
            if let Err(e) = model.read(cx).core.schedules.detach_from_group(&id) {
                kit::fail(window, cx, e);
            } else {
                kit::ok(window, cx, ::djg_l10n::t!("「{name}」已移出检查组"; name: name.clone()));
            }
        })
}

#[cfg(test)]
mod tests {
    use djg_core::HarnessEvent;
    use djg_core::schedule::{RunStatus, Task};
    use djg_core::template::TemplateRef;
    use djg_plugins::workbench::notify::Notification;
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{GroupForm, ReportView, Retry};
    use crate::model::Model;
    use crate::testkit::{boot, draw, open, run, task, today_at};

    fn project(rig_dir: &std::path::Path, name: &str) -> std::path::PathBuf {
        let dir = rig_dir.join(name);
        std::fs::create_dir_all(&dir).expect("create the project directory");
        dir
    }

    /// 三个项目的一批：一个完成、一个失败（可重试）、一个失败但会话已经找不到（不能重试）。
    fn morning() -> (Vec<djg_core::schedule::Task>, std::path::PathBuf) {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let mut web = task("web", &project(&base, "web"), Some("morning"));
        web.last_run = Some(run("r-web", RunStatus::Done, "s-web", "checked"));
        let mut api = task("api", &project(&base, "api"), Some("morning"));
        api.last_run = Some(run("r-api", RunStatus::Failed, "", "auth failed: bad key"));
        let mut docs = task("docs", &project(&base, "docs"), Some("morning"));
        docs.last_run = Some(run("r-docs", RunStatus::Failed, "gone", "network error"));
        (vec![web, api, docs], base)
    }

    #[gpui_kit::test]
    fn the_report_offers_retry_only_where_it_is_safe(cx: &mut TestAppContext) {
        let (tasks, base) = morning();
        let (_rig, core) = boot(&tasks);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) =
            open(cx, |_, cx| cx.new(|cx| ReportView::new(model.clone(), chrono::Local::now().date_naive(), cx)));
        draw(cx, window);

        view.read_with(cx, |view, _| {
            assert_eq!(view.entries.len(), 3, "one line per project");
            assert_eq!(view.batches.len(), 1);
            assert!(view.batches[0].finished());
            let retry = |name: &str| &view.entries.iter().find(|e| e.line.task_name == name).unwrap().retry;
            assert!(matches!(retry("web"), Retry::Hidden), "a finished project has nothing to retry");
            assert!(matches!(retry("api"), Retry::Ready(_)));
            assert!(
                matches!(retry("docs"), Retry::Blocked(why) if !why.is_empty()),
                "a failure whose session cannot be inspected is explained, not retried"
            );
            // 要处理的排在前面
            assert!(view.entries[0].line.outcome.needs_attention());
            assert!(!view.entries[2].line.outcome.needs_attention());
        });
        std::fs::remove_dir_all(base).ok();
    }

    #[gpui_kit::test]
    fn retrying_from_the_report_only_touches_the_failed_project(cx: &mut TestAppContext) {
        let (tasks, base) = morning();
        let (_rig, core) = boot(&tasks);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) =
            open(cx, |_, cx| cx.new(|cx| ReportView::new(model.clone(), chrono::Local::now().date_naive(), cx)));
        draw(cx, window);

        let (line, previous) = view.read_with(cx, |view, _| {
            let entry = view.entries.iter().find(|e| e.line.task_name == "api").unwrap();
            let Retry::Ready(previous) = &entry.retry else { panic!("api should be retryable") };
            (entry.line.clone(), (**previous).clone())
        });
        cx.update_window(window, |_, window, cx| view.update(cx, |view, cx| view.retry(&line, &previous, window, cx)))
            .unwrap();
        draw(cx, window);

        model.read_with(cx, |m, _| {
            let api = m.core.schedules.get("task-api").unwrap();
            assert_eq!(api.last_run.as_ref().unwrap().retry_of.as_deref(), Some("r-api"), "a new attempt was made");
            assert!(api.recent_runs.iter().any(|r| r.id.as_deref() == Some("r-api")), "the old result is kept");
            for other in ["task-web", "task-docs"] {
                let run = m.core.schedules.get(other).unwrap().last_run.unwrap();
                assert!(run.retry_of.is_none() && run.id.as_deref() != Some("r-api"), "{other} was not touched");
            }
        });
        std::fs::remove_dir_all(base).ok();
    }

    #[gpui_kit::test]
    fn the_group_form_only_accepts_distinct_read_only_projects(cx: &mut TestAppContext) {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let (a, b) = (project(&base, "a"), project(&base, "b"));
        let first = task("first", &a, None);
        let second = task("second", &b, None);
        let same_project = task("same-project", &a, None);
        let mut online = task("online", &project(&base, "c"), None);
        online.allow_network = true;
        let grouped = task("grouped", &project(&base, "d"), Some("other"));
        let (_rig, core) = boot(&[first, second, same_project, online, grouped]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, form) = open(cx, |window, cx| cx.new(|cx| GroupForm::new(model.clone(), window, cx)));
        draw(cx, window);

        let tasks = model.read_with(cx, |m, _| m.core.schedules.list());
        let problem = |cx: &mut TestAppContext| form.read_with(cx, |form, cx| form.problem(&tasks, cx));
        assert!(problem(cx).is_some(), "nothing picked yet");

        form.update(cx, |form, _| form.picked.extend(["task-first".to_owned(), "task-same-project".to_owned()]));
        assert!(problem(cx).is_some(), "two tasks in one project are refused");

        form.update(cx, |form, _| {
            form.picked.remove("task-same-project");
            form.picked.insert("task-second".to_owned());
        });
        assert_eq!(problem(cx), None);
        draw(cx, window);

        cx.update_window(window, |_, window, cx| form.update(cx, |form, cx| form.submit(window, cx))).unwrap();
        model.read_with(cx, |m, _| {
            let grouped_now = |id: &str| m.core.schedules.get(id).unwrap().workflow;
            let (one, two) = (grouped_now("task-first"), grouped_now("task-second"));
            assert!(one.is_some() && one == two, "both joined the same group");
            assert!(grouped_now("task-same-project").is_none() && grouped_now("task-online").is_none());
        });
        std::fs::remove_dir_all(base).ok();
    }

    #[gpui_kit::test]
    fn an_empty_day_says_so_and_the_day_can_be_changed(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) =
            open(cx, |_, cx| cx.new(|cx| ReportView::new(model.clone(), chrono::Local::now().date_naive(), cx)));
        draw(cx, window);
        assert!(view.read_with(cx, |view, _| view.entries.is_empty() && view.batches.is_empty()));

        let today = chrono::Local::now().date_naive();
        view.update(cx, |view, cx| view.shift_day(-1, cx));
        draw(cx, window);
        assert_eq!(view.read_with(cx, |view, _| view.date), today - chrono::TimeDelta::days(1));
        // 不能翻到未来
        view.update(cx, |view, cx| {
            view.shift_day(1, cx);
            view.shift_day(1, cx);
        });
        assert_eq!(view.read_with(cx, |view, _| view.date), today);
    }

    /// 用模板建出来的那种组：成员都带着模板的版本和一句人工确认。
    fn templated() -> (Vec<Task>, std::path::PathBuf) {
        let (mut tasks, base) = morning();
        for task in &mut tasks {
            let member = task.workflow.as_mut().unwrap();
            member.template = Some(TemplateRef { id: "morning-check".into(), name: "Morning".into(), revision: 2 });
            member.confirm = Some("Did you look at all three?".into());
        }
        (tasks, base)
    }

    /// 每个成员现在的「已确认」记录。
    fn confirmed(cx: &mut TestAppContext, model: &gpui_kit::Entity<Model>) -> Vec<Vec<i64>> {
        model.read_with(cx, |m, _| {
            m.core.schedules.list().iter().map(|task| task.workflow.clone().unwrap().confirmed).collect()
        })
    }

    #[gpui_kit::test]
    fn confirming_a_finished_batch_marks_every_member_and_the_report_shows_it(cx: &mut TestAppContext) {
        let (tasks, base) = templated();
        let (_rig, core) = boot(&tasks);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) =
            open(cx, |_, cx| cx.new(|cx| ReportView::new(model.clone(), chrono::Local::now().date_naive(), cx)));
        draw(cx, window);

        let (group, at) = view.read_with(cx, |view, _| {
            let batch = &view.batches[0];
            assert_eq!(
                batch.template.as_ref().map(|template| template.revision),
                Some(2),
                "the batch names its template"
            );
            assert!(batch.confirm.as_ref().is_some_and(|confirm| !confirm.done));
            assert!(batch.awaiting_confirmation());
            (batch.group_id.clone(), batch.scheduled_for)
        });
        for _ in 0..2 {
            cx.update_window(window, |_, window, cx| view.update(cx, |view, cx| view.confirm(&group, at, window, cx)))
                .unwrap();
            draw(cx, window);
            assert!(
                confirmed(cx, &model).iter().all(|list| list == &[at]),
                "recorded once for every member, also when clicked twice"
            );
        }
        view.read_with(cx, |view, _| {
            assert!(view.batches[0].confirm.as_ref().is_some_and(|confirm| confirm.done));
            assert!(!view.batches[0].awaiting_confirmation());
        });
        std::fs::remove_dir_all(base).ok();
    }

    #[gpui_kit::test]
    fn a_batch_that_is_still_queued_cannot_be_confirmed_yet(cx: &mut TestAppContext) {
        // 明天 9 点的一批：web 和 api 已经出了结果，docs 还排在同一个时间点的队里
        let (mut tasks, base) = templated();
        let at = today_at(9) + chrono::TimeDelta::days(1).num_milliseconds();
        for task in &mut tasks[..2] {
            let last = task.last_run.as_mut().unwrap();
            (last.scheduled_for, last.at, last.finished_at) = (Some(at), at + 1_000, Some(at + 60_000));
        }
        (tasks[2].last_run, tasks[2].enabled, tasks[2].next_run) = (None, true, Some(at));
        let (_rig, core) = boot(&tasks);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) =
            open(cx, |_, cx| cx.new(|cx| ReportView::new(model.clone(), chrono::Local::now().date_naive(), cx)));
        draw(cx, window);
        let group = "group-morning".to_owned();
        let click = |cx: &mut TestAppContext| {
            cx.update_window(window, |_, window, cx| view.update(cx, |view, cx| view.confirm(&group, at, window, cx)))
                .unwrap();
            draw(cx, window);
        };

        click(cx);
        assert!(confirmed(cx, &model).iter().all(Vec::is_empty), "refused while a project is still queued");

        // 整组停掉：没有人再等着跑，这一批算跑完了
        model.read_with(cx, |m, _| m.core.schedules.set_group_enabled(&group, false).unwrap());
        click(cx);
        assert!(confirmed(cx, &model).iter().all(|list| list == &[at]));
        std::fs::remove_dir_all(base).ok();
    }

    #[gpui_kit::test]
    fn each_line_names_the_template_version_it_ran_with(cx: &mut TestAppContext) {
        let (mut tasks, base) = templated();
        // 这一次运行用的是第 1 版；之后模板改过，成员现在挂的是第 2 版
        tasks[0].last_run.as_mut().unwrap().template =
            Some(TemplateRef { id: "morning-check".into(), name: "Morning".into(), revision: 1 });
        let (_rig, core) = boot(&tasks);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) =
            open(cx, |_, cx| cx.new(|cx| ReportView::new(model.clone(), chrono::Local::now().date_naive(), cx)));
        draw(cx, window);
        view.read_with(cx, |view, _| {
            let revision = |name: &str| {
                view.entries
                    .iter()
                    .find(|entry| entry.line.task_name == name)
                    .unwrap()
                    .line
                    .template
                    .as_ref()
                    .unwrap()
                    .revision
            };
            assert_eq!((revision("web"), revision("api"), revision("docs")), (1, 2, 2));
        });
        std::fs::remove_dir_all(base).ok();
    }

    #[gpui_kit::test]
    fn a_new_summary_reaches_the_unread_count_once(cx: &mut TestAppContext) {
        let (tasks, base) = morning();
        let (_rig, core) = boot(&tasks);
        let workbench = core.workbench.clone();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        assert_eq!(model.read_with(cx, |m, _| (m.unread_notes, m.schedules_rev)), (0, 0));

        workbench.notify(&Notification::new("summary:g:1", "summary", "group morning done")).unwrap();
        for _ in 0..2 {
            model.update(cx, |m, cx| m.apply(vec![HarnessEvent::SchedulesChanged], cx));
        }
        assert_eq!(model.read_with(cx, |m, _| (m.unread_notes, m.schedules_rev)), (1, 2));
        std::fs::remove_dir_all(base).ok();
    }
}

#[cfg(test)]
mod checks_extra_tests {
    use std::path::{Path, PathBuf};

    use chrono::{Local, NaiveDate, NaiveTime};
    use djg_core::schedule::{RunStatus, Schedule, Task, WorkflowMember};
    use djg_core::{PermissionMode, SandboxMode};

    use super::{day_title, parse_time, report_is_read_only, why_not};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("djg-checks-extra-{}", djg_core::new_id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn read_only_task(dir: &Path) -> Task {
        let mut task = Task::new("检查", "只读检查", Schedule::Daily { hour: 9, minute: 0 }, 0);
        task.workspace = Some(dir.to_string_lossy().to_string());
        task.reviewed_policy = true;
        task.permission_mode = PermissionMode::Plan;
        task.sandbox_mode = SandboxMode::ReadOnly;
        task.allow_network = false;
        task
    }

    #[test]
    fn report_read_only_requires_policy_confirmation_and_all_sandbox_flags() {
        let tmp = TempDir::new();
        let task = read_only_task(&tmp.0);
        assert!(report_is_read_only(&task));
        assert_eq!(why_not(&task), None);

        let mut candidates = Vec::new();
        let mut t = task.clone();
        t.reviewed_policy = false;
        candidates.push(t);
        let mut t = task.clone();
        t.permission_mode = PermissionMode::Auto;
        candidates.push(t);
        let mut t = task.clone();
        t.sandbox_mode = SandboxMode::WorkspaceWrite;
        candidates.push(t);
        let mut t = task.clone();
        t.allow_network = true;
        candidates.push(t);
        for candidate in candidates {
            assert!(!report_is_read_only(&candidate));
            assert!(why_not(&candidate).is_some());
        }
    }

    #[test]
    fn why_not_explains_group_running_and_workspace_problems_in_priority_order() {
        ::djg_l10n::with_locale("zh-CN", || {
            let tmp = TempDir::new();
            let mut grouped = read_only_task(&tmp.0);
            grouped.workflow = Some(WorkflowMember::new("g1", "早检"));
            grouped.last_run = Some(crate::testkit::run("r1", RunStatus::Running, "s1", ""));
            assert_eq!(why_not(&grouped).as_deref(), Some("已在检查组「早检」里"));

            let mut running = read_only_task(&tmp.0);
            running.last_run = Some(crate::testkit::run("r2", RunStatus::Running, "s2", ""));
            assert_eq!(why_not(&running).as_deref(), Some("正在运行"));
            running.last_run = Some(crate::testkit::run("r3", RunStatus::Done, "s2", "ok"));
            assert_eq!(why_not(&running), None);

            let mut no_dir = read_only_task(&tmp.0);
            no_dir.workspace = None;
            assert_eq!(why_not(&no_dir).as_deref(), Some("没有指定项目文件夹"));
            let missing = tmp.0.join("missing");
            let mut bad_dir = read_only_task(&missing);
            assert_eq!(why_not(&bad_dir).as_deref(), Some("项目文件夹不存在"));
            let file = tmp.0.join("plain-file");
            std::fs::write(&file, b"x").unwrap();
            bad_dir.workspace = Some(file.to_string_lossy().to_string());
            assert_eq!(why_not(&bad_dir).as_deref(), Some("项目文件夹不存在"));
        });
    }

    #[test]
    fn parse_time_accepts_fullwidth_colon_and_rejects_invalid_clock_times() {
        let expected = NaiveTime::from_hms_opt(9, 5, 0).unwrap();
        for text in ["9:05", "09:05", "9：05", " 9 : 5 "] {
            assert_eq!(parse_time(text).ok(), Some(expected), "{text}");
        }
        for bad in ["", "9", "24:00", "09:60", "-1:00", "09:05:01", "ab:cd"] {
            assert!(parse_time(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn day_title_formats_today_yesterday_and_other_dates() {
        ::djg_l10n::with_locale("zh-CN", || {
            let today = Local::now().date_naive();
            assert_eq!(day_title(today), format!("今天（{}）", today.format("%m-%d")));
            let yesterday = today - chrono::TimeDelta::days(1);
            assert_eq!(day_title(yesterday), format!("昨天（{}）", yesterday.format("%m-%d")));
            let old = NaiveDate::from_ymd_opt(2001, 2, 3).unwrap();
            assert_eq!(day_title(old), "2001-02-03");
        });
    }
}
