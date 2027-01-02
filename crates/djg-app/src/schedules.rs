//! 设置里的「定时任务」页：运行方式、任务清单，以及新建/编辑任务的对话框。
//!
//! 任务本身的存储与到点执行在 `djg_plugins::scheduler`；这里只管长什么样、怎么填。

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDate, NaiveTime, TimeZone, Utc};
use djg_core::schedule::{RunStatus, Schedule, Task, local_ms};
use djg_core::{ModelRef, PermissionMode, ReasoningEffort, SandboxMode};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;

use crate::kit::{self, Segmented, card, field, hint, note, section, setting_row, tag};
use crate::loginitem;
use crate::model::{Model, ScheduleView};
use crate::modelpicker::ModelPicker;
use crate::prelude::*;
use crate::settings::update_config;
use crate::theme::Tone;

/// 周一到周日的叫法（按钮上只放一个字）。
fn weekdays() -> [&'static str; 7] {
    [
        ::djg_l10n::t!("一"),
        ::djg_l10n::t!("二"),
        ::djg_l10n::t!("三"),
        ::djg_l10n::t!("四"),
        ::djg_l10n::t!("五"),
        ::djg_l10n::t!("六"),
        ::djg_l10n::t!("日"),
    ]
}

/// 毫秒时间戳显示成「今天 09:00 / 明天 09:00 / 12-18 09:00」。
pub(crate) fn when(ms: i64) -> String {
    let Some(t) = Local.timestamp_millis_opt(ms).single() else { return String::new() };
    let days = (t.date_naive() - Local::now().date_naive()).num_days();
    let clock = t.format("%H:%M");
    match days {
        0 => ::djg_l10n::t!("今天 {clock}"; clock: clock),
        1 => ::djg_l10n::t!("明天 {clock}"; clock: clock),
        -1 => ::djg_l10n::t!("昨天 {clock}"; clock: clock),
        _ => format!("{} {clock}", t.format("%m-%d")),
    }
}

// ---- 页面 -------------------------------------------------------------------------------------

pub fn tab(model: &Entity<Model>, cx: &App) -> AnyElement {
    // 清单和「接收方变了」取的是 `Model` 缓存的快照：调度器的清单没换就不深拷贝、不逐个问项目偏好
    let (view, config) = {
        let m = model.read(cx);
        (m.schedule_view(), m.core.config.get())
    };
    let tasks: &[Task] = &view.tasks;
    let unread = model.read(cx).unread_summaries;
    let new_button = {
        let (model_for_report, model_for_group, model_for_templates, model) =
            (model.clone(), model.clone(), model.clone(), model.clone());
        h_flex()
            .gap_2()
            .child(
                Button::new("task-report")
                    .small()
                    .outline()
                    .icon(IconName::ListChecks)
                    .label(if unread > 0 {
                        ::djg_l10n::t!("检查日报（{n} 条新提醒）"; n: unread)
                    } else {
                        ::djg_l10n::t!("检查日报").to_owned()
                    })
                    .on_click(move |_, window, cx| crate::checks::open_report(model_for_report.clone(), window, cx)),
            )
            .child(
                Button::new("task-group")
                    .small()
                    .outline()
                    .icon(IconName::Layers)
                    .label(::djg_l10n::t!("编为检查组…"))
                    .on_click(move |_, window, cx| {
                        crate::checks::open_group_dialog(model_for_group.clone(), window, cx)
                    }),
            )
            .child(
                Button::new("task-templates")
                    .small()
                    .outline()
                    .icon(IconName::FileText)
                    .label(::djg_l10n::t!("工作流模板…"))
                    .on_click(move |_, window, cx| {
                        crate::templates_dialog::open(model_for_templates.clone(), window, cx)
                    }),
            )
            .child(
                Button::new("task-new")
                    .primary()
                    .small()
                    .icon(IconName::Plus)
                    .label(::djg_l10n::t!("新建"))
                    .on_click(move |_, window, cx| edit_dialog(model.clone(), None, window, cx)),
            )
    };

    let current_budget = config.schedule.daily_token_budget;
    let budget_label =
        |budget: Option<u64>| budget.map(|n| n.to_string()).unwrap_or_else(|| ::djg_l10n::t!("留空表示不限制").into());
    let daily_budget = dropdown(
        "daily-schedule-budget",
        budget_label(current_budget),
        [None, Some(50_000), Some(200_000), Some(1_000_000)]
            .into_iter()
            .map(|budget| {
                let model = model.clone();
                let change: Pick = Rc::new(move |window, cx| {
                    update_config(&model, window, cx, |cfg| cfg.schedule.daily_token_budget = budget)
                });
                (budget_label(budget), current_budget == budget, change)
            })
            .collect(),
    );
    let keep = config.schedule.keep_runs;
    let keep_label =
        |n: u32| if n == 0 { ::djg_l10n::t!("全部保留").to_owned() } else { ::djg_l10n::t!("最近 {} 次", n) };
    let retention = dropdown(
        "schedule-retention",
        keep_label(keep),
        [0, 10, 30, 100]
            .into_iter()
            .map(|n| {
                let model = model.clone();
                let change: Pick =
                    Rc::new(move |window, cx| update_config(&model, window, cx, |cfg| cfg.schedule.keep_runs = n));
                (keep_label(n), keep == n, change)
            })
            .collect(),
    );
    fn wait_label(minutes: u16) -> String {
        if minutes.is_multiple_of(60) {
            ::djg_l10n::t!("{n} 小时"; n: minutes / 60)
        } else {
            ::djg_l10n::t!("{n} 分钟"; n: minutes)
        }
    }
    let wait_minutes = config.schedule.approval_wait_minutes;
    let approval_wait = dropdown(
        "schedule-approval-timeout",
        wait_label(wait_minutes),
        [5_u16, 15, 30, 60]
            .into_iter()
            .map(|minutes| {
                let model = model.clone();
                let change: Pick = Rc::new(move |window, cx| {
                    update_config(&model, window, cx, |cfg| cfg.schedule.approval_wait_minutes = minutes);
                });
                (wait_label(minutes), minutes == wait_minutes, change)
            })
            .collect(),
    );
    let installed = loginitem::app_bundle().is_some();
    // 关窗口后留在后台、登录时启动、系统通知，都靠 macOS 的 Dock、启动项与通知中心；别的系统上没有这几项，
    // 关掉窗口就是退出，定时任务只在应用开着时执行
    let mac = cfg!(target_os = "macos");
    let sandbox_available = model.read(cx).core.harness.sandbox().available();
    let options = card(cx)
        .when(mac, |card| {
            card.child(setting_row(
                ::djg_l10n::t!("关闭窗口后继续运行"),
                ::djg_l10n::t!("有启用的任务时，关闭窗口只是收起应用，任务照常到点执行；⌘Q 才会真的退出"),
                Switch::new("schedule-keep-running").checked(config.schedule.keep_running).on_change({
                    let model = model.clone();
                    move |on, window, cx| {
                        let on = *on;
                        update_config(&model, window, cx, move |c| c.schedule.keep_running = on)
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("登录时自动启动"),
                if installed {
                    ::djg_l10n::t!("开机登录后在后台启动应用，任务不用先手动打开软件")
                } else {
                    ::djg_l10n::t!("只有从安装包启动的应用才能设置")
                },
                Switch::new("schedule-login-item").checked(loginitem::is_enabled()).disabled(!installed).on_change({
                    let model = model.clone();
                    move |on, window, cx| {
                        if let Err(e) = loginitem::set_enabled(*on) {
                            kit::fail(window, cx, e);
                        }
                        model.update(cx, |_, cx| cx.notify());
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("定时任务通知"),
                ::djg_l10n::t!("等待审批或运行结束时提醒，通知不含任务正文。"),
                Switch::new("schedule-notifications").checked(config.schedule.notify).disabled(!installed).on_change({
                    let model = model.clone();
                    move |on, window, cx| {
                        let on = *on;
                        update_config(&model, window, cx, move |c| c.schedule.notify = on);
                        if on && model.read(cx).core.config.get().schedule.notify {
                            crate::notifications::request_permission();
                        }
                    }
                }),
                cx,
            ))
        })
        .child(setting_row(
            ::djg_l10n::t!("等待审批的时限"),
            ::djg_l10n::t!("超时后拒绝这项操作并记录原因。"),
            approval_wait,
            cx,
        ))
        .child(setting_row(
            ::djg_l10n::t!("所有定时任务的每日预计 token 预算"),
            ::djg_l10n::t!("开始运行时预留用量。没有单独设置预算的任务每次最多预留四分之一（至少 5 万），用不完的在运行结束后退回。"),
            daily_budget,
            cx,
        ))
        .child(setting_row(
            ::djg_l10n::t!("每个任务保留的运行记录"),
            ::djg_l10n::t!("运行结束后自动归档较早的记录。置顶、手动改名或继续聊过的会话会保留。"),
            retention,
            cx,
        ));

    let list = if tasks.is_empty() {
        v_flex().gap_2().child(card(cx).child(hint(
            ::djg_l10n::t!("还没有定时任务。点右上角的「新建」，比如：每天早上 9 点，汇总昨天的提交写成日报。"),
            cx,
        )))
    } else {
        // 检查组的成员收在组的卡片下面，位置跟着第一个成员；其余任务照原来的顺序
        let members_of: HashMap<&str, Vec<(usize, &Task)>> = tasks
            .iter()
            .enumerate()
            .filter_map(|(ix, task)| Some((task.workflow.as_ref()?.id.as_str(), (ix, task))))
            .fold(HashMap::new(), |mut groups, (group, member)| {
                groups.entry(group).or_default().push(member);
                groups
            });
        let mut seen: HashSet<&str> = HashSet::new();
        let mut blocks: Vec<AnyElement> = Vec::new();
        for (ix, task) in tasks.iter().enumerate() {
            match task.workflow.as_ref() {
                None => blocks.push(task_card(model, ix, task, &view, cx).into_any_element()),
                Some(group) if seen.insert(group.id.as_str()) => {
                    let members = &members_of[group.id.as_str()];
                    let cards = members.iter().map(|(ix, task)| task_card(model, *ix, task, &view, cx)).collect();
                    let tasks_of_group: Vec<&Task> = members.iter().map(|(_, task)| *task).collect();
                    blocks.push(
                        crate::checks::group_block(model, blocks.len(), group, &tasks_of_group, cards, cx)
                            .into_any_element(),
                    );
                }
                Some(_) => {}
            }
        }
        v_flex().gap_3().children(blocks)
    };

    v_flex()
        .gap_4()
        .child(section(
            ::djg_l10n::t!("定时任务"),
            ::djg_l10n::t!("让 Agent 按时自己干活。每次到点会新开一个带小钟的会话，结果留在那里。"),
            new_button,
            cx,
        ))
        .child(options)
        .child(list)
        .child(note(
            ::djg_l10n::t!("只有应用在运行、电脑没有休眠时才会执行；错过的时间点按每个任务自己的设置补跑或跳过。"),
            cx,
        ))
        .when(!mac, |this| this.child(note(::djg_l10n::t!("关闭窗口就会退出应用，定时任务也会停止。"), cx)))
        .when(!sandbox_available, |this| {
            this.child(note(::djg_l10n::t!("这个系统没有命令沙箱，定时任务不能运行命令。"), cx))
        })
        .into_any_element()
}

fn task_card(model: &Entity<Model>, ix: usize, task: &Task, view: &ScheduleView, cx: &App) -> Div {
    let theme = cx.theme();
    let (running, waiting, workspace) = {
        let m = model.read(cx);
        let sid = task.last_run.as_ref().map(|r| r.session_id.as_str()).unwrap_or("");
        let running = task.is_running() && (sid.is_empty() || m.is_busy(sid) || m.status(sid).is_busy());
        let workspace = match task.workspace.as_deref() {
            Some(dir) => kit::dir_name(std::path::Path::new(dir)),
            None => crate::model::global_label().to_string(),
        };
        (running, !sid.is_empty() && m.waiting_user(sid), workspace)
    };

    let status = match (&task.last_run, running) {
        (_, true) if waiting => Some(tag(Tone::Warn, ::djg_l10n::t!("等你确认"), cx)),
        (_, true) => Some(tag(Tone::Info, ::djg_l10n::t!("运行中"), cx)),
        (Some(run), false) => {
            let tone = match run.status {
                RunStatus::Done => Tone::Good,
                RunStatus::Failed => Tone::Bad,
                RunStatus::Running | RunStatus::Interrupted => Tone::Quiet,
            };
            // 记录说「运行中」但会话其实已经不在跑了（界面还没收到结束的消息）：按已中断显示
            let label =
                if run.status == RunStatus::Running { RunStatus::Interrupted.label() } else { run.status.label() };
            Some(tag(tone, label, cx))
        }
        (None, false) => None,
    };

    let next = match (task.enabled, task.next_run) {
        (true, Some(at)) => ::djg_l10n::t!("下次运行：{}", when(at)),
        (true, None) => ::djg_l10n::t!("不会再运行").to_string(),
        (false, _) => ::djg_l10n::t!("已停用").to_string(),
    };
    let skipped = task.last_skip.as_deref();
    let last = task.last_run.as_ref().map(|run| {
        let mut text = ::djg_l10n::t!("上次：{}", when(run.at));
        if !run.message.is_empty() && !running {
            text.push_str(" · ");
            text.push_str(&run.message);
        }
        text
    });

    let grade_badge = task.last_run.as_ref().filter(|run| !running && run.status != RunStatus::Running).map(|run| {
        crate::verification::grade_element(crate::verification::GradeQuery::TaskRun(Box::new(run.clone())), model, cx)
    });

    let (id, sid) = (task.id.clone(), task.last_run.as_ref().map(|r| r.session_id.clone()).unwrap_or_default());
    let actions = h_flex()
        .gap_2()
        .child({
            let (model, id) = (model.clone(), id.clone());
            Button::new(("task-run", ix))
                .small()
                .outline()
                .icon(IconName::Play)
                .label(::djg_l10n::t!("立即运行"))
                .disabled(running)
                .on_click(move |_, window, cx| match model.read(cx).core.schedules.run_now(&id) {
                    Ok(_) => kit::ok(window, cx, ::djg_l10n::t!("已开始运行，可以在左侧会话列表里看到")),
                    Err(e) => kit::fail(window, cx, e),
                })
        })
        .child({
            let model = model.clone();
            Button::new(("task-open", ix))
                .small()
                .outline()
                .icon(IconName::MessageSquare)
                .label(::djg_l10n::t!("查看上次运行"))
                .disabled(sid.is_empty())
                .on_click(move |_, window, cx| {
                    // 设置是盖在最上面的模态框：先收起它，才看得到会话
                    window.close_dialog(cx);
                    let sid = sid.clone();
                    model.update(cx, |m, cx| m.select(Some(sid), cx));
                })
        })
        .child({
            let model = model.clone();
            let task_id = task.id.clone();
            Button::new(("task-history", ix))
                .small()
                .outline()
                .icon(IconName::Clock)
                .label(::djg_l10n::t!("历史与占用"))
                .on_click(move |_, window, cx| {
                    crate::schedule_history::open(model.clone(), task_id.clone(), window, cx)
                })
        })
        .child({
            let (model, id) = (model.clone(), task.id.clone());
            Button::new(("task-edit", ix))
                .small()
                .outline()
                .icon(IconName::Pencil)
                .label(::djg_l10n::t!("编辑"))
                .on_click(move |_, window, cx| {
                    // 点的时候才取任务的最新内容，不为这个按钮每一帧深拷贝一份任务（带着最近一百次运行）
                    if let Some(task) = model.read(cx).core.schedules.get(&id) {
                        edit_dialog(model.clone(), Some(task), window, cx);
                    }
                })
        })
        .when(task.workflow.is_some(), |row| row.child(crate::checks::detach_button(model, ix, task)))
        .child({
            let (model, id, name) = (model.clone(), id.clone(), task.name.clone());
            Button::new(("task-delete", ix))
                .small()
                .ghost()
                .icon(IconName::Trash)
                .tooltip(::djg_l10n::t!("删除"))
                .on_click(move |_, window, cx| {
                    let (model, id) = (model.clone(), id.clone());
                    kit::confirm(
                        window,
                        cx,
                        ::djg_l10n::t!("删除这个定时任务？"),
                        ::djg_l10n::t!("「{name}」会被删除，它以前运行留下的会话仍保留在列表里。"; name: name),
                        ::djg_l10n::t!("删除"),
                        true,
                        move |window, cx| {
                            if let Err(e) = model.read(cx).core.schedules.remove(&id) {
                                kit::fail(window, cx, e);
                            }
                        },
                    );
                })
        });

    card(cx)
        .gap_2()
        .child(
            h_flex()
                .gap_3()
                .items_center()
                .justify_between()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .child(div().min_w_0().truncate().text_sm().font_semibold().child(task.name.clone()))
                        .children(status)
                        .when_some(grade_badge, |row, badge| row.child(badge)),
                )
                .child(Switch::new(("task-enabled", ix)).checked(task.enabled).on_change({
                    let (model, id) = (model.clone(), id.clone());
                    move |on, window, cx| {
                        if let Err(e) = model.read(cx).core.schedules.set_enabled(&id, *on) {
                            kit::fail(window, cx, e);
                            // 没改成：让开关回到原来的样子
                            model.update(cx, |_, cx| cx.notify());
                        }
                    }
                })),
        )
        .child(
            h_flex()
                .gap_2()
                .flex_wrap()
                .items_center()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(task.schedule.describe())
                .child("·")
                .child(workspace)
                .child("·")
                .child(task.permission_mode.label())
                .child("·")
                .child(next),
        )
        .child(div().text_xs().text_color(theme.muted_foreground).line_clamp(2).children(last))
        .when_some(skipped, |view, reason| view.child(note(reason.to_string(), cx)))
        .when(view.recipient_changed(task), |view| {
            view.child(
                note(::djg_l10n::t!("模型服务的地址或服务商变了。打开任务确认接收方并保存之前，它不会再运行。"), cx)
                    .text_color(cx.theme().warning),
            )
        })
        .child(actions)
}

// ---- 新建 / 编辑 -------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Every,
    Daily,
    Weekly,
    Monthly,
    Once,
    Cron,
}

impl Kind {
    const ALL: [Kind; 6] = [Kind::Every, Kind::Daily, Kind::Weekly, Kind::Monthly, Kind::Once, Kind::Cron];

    fn label(self) -> &'static str {
        match self {
            Kind::Every => ::djg_l10n::t!("每隔"),
            Kind::Daily => ::djg_l10n::t!("每天"),
            Kind::Weekly => ::djg_l10n::t!("每周"),
            Kind::Monthly => ::djg_l10n::t!("每月"),
            Kind::Once => ::djg_l10n::t!("仅一次"),
            Kind::Cron => "Cron",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OfficePreset {
    DailyBriefing,
    WeeklySummary,
    WeeklyOrganizePlan,
}

/// 办公场景的现成任务草稿：只负责填表，是否保存和启用仍由用户确认。
pub(crate) fn office_preset_task(kind: OfficePreset, now_ms: i64, workspace: Option<String>) -> Task {
    let (name, prompt, schedule, mode, sandbox, allow_network) = match kind {
        OfficePreset::DailyBriefing => (
            ::djg_l10n::t!("每日行业简报"),
            ::djg_l10n::t!(
                "调研过去 24 小时 AI 与办公效率领域的重要动态（5–8 条），优先用 web_search 搜索、用 web_fetch 打开一手来源核实。只使用 web_search、web_fetch 与内置 office_* 工具，不要运行 bash 命令。按「标题 / 核心要点 / 为什么重要 / 来源链接与日期」整理，用 office_write 在办公文件夹保存当天日期的 Word 简报（如 简报-YYYY-MM-DD.docx，若同名文件已存在则换带序号的新文件名，不覆盖旧文件），最后回复保存路径。（用户可在下方提示词里改关注主题方向；到点执行时直接按这里写的主题完成，不要向用户提问。）"
            ),
            Schedule::Daily { hour: 9, minute: 0 },
            PermissionMode::Auto,
            SandboxMode::WorkspaceWrite,
            true,
        ),
        OfficePreset::WeeklySummary => (
            ::djg_l10n::t!("每周工作总结"),
            ::djg_l10n::t!(
                "查看工作文件夹最近一周新增或更新的文档和表格（用 ls、glob 查找，用 office_read 读取，不要用 bash），按「本周完成 / 关键数据与进展 / 问题与风险 / 下周计划」整理成周报草稿，用 office_write 另存为新的 Word 文档（文件名如 周报-YYYY-MM-DD.docx，不覆盖任何源文件），最后回复文件保存路径。只使用内置文件查找、office_read 与 office_write 工具，不运行命令，直接完成，不要向用户提问。"
            ),
            Schedule::Weekly { days: vec![5], hour: 17, minute: 0 },
            PermissionMode::Auto,
            SandboxMode::WorkspaceWrite,
            false,
        ),
        OfficePreset::WeeklyOrganizePlan => (
            ::djg_l10n::t!("每周整理建议"),
            ::djg_l10n::t!(
                "只读查看工作文件夹内的文件类型、命名与目录结构，给出分类归档、重名/临时文件处理与目录结构调整建议清单，按「建议移动」「建议重命名」「建议人工确认后清理」三类分别列出具体文件与理由。只输出建议，不修改、移动或删除任何文件，不运行命令，不联网，不调用写工具；直接给出完整清单，不要向用户提问。"
            ),
            Schedule::Weekly { days: vec![1], hour: 9, minute: 30 },
            PermissionMode::Plan,
            SandboxMode::ReadOnly,
            false,
        ),
    };
    let mut task = Task::new(name, prompt, schedule, now_ms);
    task.permission_mode = mode;
    task.sandbox_mode = sandbox;
    task.allow_network = allow_network;
    task.workspace = workspace;
    task
}

/// `Schedule::Weekly` 的 1=周一…7=周日 转成表单从周一排起的 7 个勾选位。
fn weekday_flags(days: &[u8]) -> [bool; 7] {
    let mut flags = [false; 7];
    for day in days {
        if let Some(slot) = flags.get_mut(usize::from(*day).wrapping_sub(1)) {
            *slot = true;
        }
    }
    flags
}

type Pick = Rc<dyn Fn(&mut Window, &mut App)>;

/// 一个下拉按钮：`items` 是（文字，是不是当前值，选中后做什么）。
fn dropdown(id: &'static str, label: impl Into<SharedString>, items: Vec<(String, bool, Pick)>) -> impl IntoElement {
    let items = Rc::new(items);
    Button::new(id).outline().w_full().label(label).dropdown_caret(true).dropdown_menu(move |menu, _, _| {
        let mut menu = menu.min_w(px(240.));
        for (ix, (text, checked, _)) in items.iter().enumerate() {
            let items = items.clone();
            menu = menu.item(
                PopupMenuItem::new(text.clone())
                    .checked(*checked)
                    .on_click(move |_, window, cx| (items[ix].2)(window, cx)),
            );
        }
        menu
    })
}

struct TaskForm {
    model: Entity<Model>,
    /// 编辑已有任务时的原样（保留 id、启用状态、运行记录）；新建是 `None`。
    original: Option<Task>,
    name: Entity<InputState>,
    prompt: Entity<TextareaState>,
    kind: Kind,
    every: Entity<InputState>,
    every_hours: bool,
    time: Entity<InputState>,
    days: [bool; 7],
    month_day: Entity<InputState>,
    date: Entity<InputState>,
    cron: Entity<InputState>,
    token_budget: Entity<InputState>,
    verify_commands: Entity<TextareaState>,
    expect_files: Entity<TextareaState>,
    task_timeout_secs: Entity<InputState>,
    task_max_steps: Entity<InputState>,
    task_budget_micros: Entity<InputState>,
    allow_network: bool,
    read_project_memory: bool,
    workspace: Option<String>,
    model_choice: Option<ModelRef>,
    effort: Option<ReasoningEffort>,
    mode: PermissionMode,
    sandbox: SandboxMode,
    catch_up: bool,
    /// 跟着内容变的那几段说明（见 [`Notes`]）。`None` 是内容改过了、还没重算。
    notes: Option<Notes>,
    _subs: Vec<Subscription>,
}

/// 表单里跟着内容变的几段说明。算一遍要解析规则、查沙箱策略、读项目记忆，而对话框开着的时候
/// 光标一闪就是一帧：所以只在改了内容之后重算（见 [`TaskForm::touch`]），平时重画直接用上一次的。
struct Notes {
    /// 「什么时候运行」下面那一句：规则的说法和下一次运行的时刻。`Ok(None)` 是不会再有下一次，`Err` 是哪里填错了。
    when: Result<Option<(String, i64)>, String>,
    /// 无人值守时这个任务能做什么。
    capability: djg_core::capability::CapabilitySummary,
    /// 项目记忆的说明；确实没有要发的记忆时是 `None`。
    memory: Option<String>,
    /// 算出来的时刻。「下一次运行」跟着时间走（一次性的任务过了点就是不会再有），放久了也要重算。
    at: Instant,
}

/// 说明最多隔这么久重算一次。
const NOTES_MAX_AGE: Duration = Duration::from_secs(30);

/// 「9:05」「09:05」「9：05」都认。
pub(crate) fn parse_time(text: &str) -> Result<NaiveTime, String> {
    let text = text.trim().replace('：', ":");
    let bad = || ::djg_l10n::t!("时间要写成 09:00 这样（24 小时制）").to_string();
    let (h, m) = text.split_once(':').ok_or_else(bad)?;
    let (h, m) = (h.trim().parse::<u32>().map_err(|_| bad())?, m.trim().parse::<u32>().map_err(|_| bad())?);
    NaiveTime::from_hms_opt(h, m, 0).ok_or_else(bad)
}

/// 任务规格在表单里的文本表示（与 GPUI 控件解耦，便于往返单测）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TaskSpecFormText {
    commands: String,
    files: String,
    timeout_secs: String,
    max_steps: String,
    budget_micros: String,
}

fn command_display_line(cmd: &djg_core::task_spec::CommandCheckSpec) -> String {
    let shell_body = if (cmd.program == "sh" || cmd.program == "cmd")
        && cmd.args.len() == 2
        && (cmd.args[0] == "-c" || cmd.args[0] == "/C")
    {
        Some(cmd.args[1].as_str())
    } else {
        None
    };
    let body = shell_body.map(str::to_owned).unwrap_or_else(|| {
        std::iter::once(cmd.program.as_str()).chain(cmd.args.iter().map(String::as_str)).collect::<Vec<_>>().join(" ")
    });
    let clean_name = !cmd.name.is_empty()
        && cmd.name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'));
    if clean_name && cmd.name != body { format!("{}={}", cmd.name, body) } else { body }
}

fn form_text_from_spec(spec: Option<&djg_core::task_spec::TaskRunSpec>) -> TaskSpecFormText {
    let Some(spec) = spec else { return TaskSpecFormText::default() };
    let empty_v = djg_core::task_spec::VerificationSpec::default();
    let v = spec.verification.as_ref().unwrap_or(&empty_v);
    let budget = spec.budget.as_ref();
    TaskSpecFormText {
        commands: v.commands.iter().map(command_display_line).collect::<Vec<_>>().join("\n"),
        files: v.expected_files.iter().map(|f| f.path.to_string_lossy().into_owned()).collect::<Vec<_>>().join("\n"),
        timeout_secs: budget.and_then(|b| b.timeout_secs).map(|n| n.to_string()).unwrap_or_default(),
        max_steps: budget.and_then(|b| b.max_steps).map(|n| n.to_string()).unwrap_or_default(),
        budget_micros: budget.and_then(|b| b.budget_micros).map(|n| n.to_string()).unwrap_or_default(),
    }
}

fn spec_from_form_text(
    base: Option<djg_core::task_spec::TaskRunSpec>,
    text: &TaskSpecFormText,
    workspace: &std::path::Path,
) -> Result<Option<djg_core::task_spec::TaskRunSpec>, String> {
    use djg_core::task_spec::{BudgetSpec, CommandCheckSpec, ExpectedFileSpec, VerificationSpec, split_named_command};
    let opt_u64 = |raw: &str, label: &str| -> Result<Option<u64>, String> {
        let t = raw.trim();
        if t.is_empty() {
            return Ok(None);
        }
        t.parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .map(Some)
            .ok_or_else(|| ::djg_l10n::t!("{label} 必须是大于 0 的整数。"; label: label))
    };
    let timeout_secs = opt_u64(&text.timeout_secs, ::djg_l10n::t!("单轮超时秒数"))?;
    let max_steps_u64 = opt_u64(&text.max_steps, ::djg_l10n::t!("最大步数"))?;
    let max_steps = match max_steps_u64 {
        Some(n) => Some(u32::try_from(n).map_err(|_| ::djg_l10n::t!("最大步数太大了").to_string())?),
        None => None,
    };
    let budget_micros = match text.budget_micros.trim() {
        "" => None,
        raw => Some(
            raw.parse::<i64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| ::djg_l10n::t!("单次金额上限必须是大于 0 的 micros 整数。").to_string())?,
        ),
    };
    let budget = BudgetSpec { token_budget: None, budget_micros, max_steps, timeout_secs, max_parallel_tools: None };
    // 表单不编辑 token_budget / max_parallel_tools，保留原有 JSON 配置里的这两项与 scope。
    let mut budget = budget;
    if let Some(base_budget) = base.as_ref().and_then(|b| b.budget.as_ref()) {
        budget.token_budget = base_budget.token_budget;
        budget.max_parallel_tools = base_budget.max_parallel_tools;
    }
    budget.validate().map_err(|e| e.0)?;

    let commands = text
        .commands
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, body) = split_named_command(line);
            CommandCheckSpec::from_shell_command(name, body)
        })
        .collect::<Vec<_>>();
    let expected_files = text
        .files
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| ExpectedFileSpec::must_be_nonempty(line.to_owned()))
        .collect::<Vec<_>>();
    let check_items =
        base.as_ref().and_then(|b| b.verification.as_ref()).map(|v| v.check_items.clone()).unwrap_or_default();
    let verification = if commands.is_empty() && expected_files.is_empty() && check_items.is_empty() {
        None
    } else {
        Some(VerificationSpec { commands, expected_files, check_items })
    };
    let spec = djg_core::task_spec::TaskRunSpec {
        scope: base.and_then(|b| b.scope),
        budget: (!budget.is_empty()).then_some(budget),
        verification,
    };
    if spec.is_empty() {
        return Ok(None);
    }
    spec.validate(workspace).map_err(|e| e.0)?;
    Ok(Some(spec))
}

impl TaskForm {
    fn new(model: Entity<Model>, original: Option<Task>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let defaults = {
            let m = model.read(cx);
            // 新任务默认在当前项目里做；当前没选项目就是全局任务
            (!m.is_global(&m.workspace)).then(|| m.workspace.display().to_string())
        };
        let task = original.clone().unwrap_or_else(|| {
            let mut t = Task::new("", "", Schedule::Daily { hour: 9, minute: 0 }, Utc::now().timestamp_millis());
            t.workspace = defaults;
            t
        });

        // 把规则拆回各个输入框
        let mut kind = Kind::Daily;
        let (mut every, mut every_hours) = ("30".to_string(), false);
        let mut time = "09:00".to_string();
        let mut days = [true, true, true, true, true, false, false];
        let mut month_day = "1".to_string();
        let mut date = (Local::now() + chrono::Duration::days(1)).format("%Y-%m-%d").to_string();
        let mut cron = "0 9 * * 1-5".to_string();
        match &task.schedule {
            Schedule::Every { minutes } => {
                kind = Kind::Every;
                if minutes.is_multiple_of(60) {
                    every = (minutes / 60).to_string();
                    every_hours = true;
                } else {
                    every = minutes.to_string();
                }
            }
            Schedule::Daily { hour, minute } => time = format!("{hour:02}:{minute:02}"),
            Schedule::Weekly { days: picked, hour, minute } => {
                kind = Kind::Weekly;
                days = [false; 7];
                for d in picked {
                    if let Some(slot) = days.get_mut(usize::from(*d).wrapping_sub(1)) {
                        *slot = true;
                    }
                }
                time = format!("{hour:02}:{minute:02}");
            }
            Schedule::Monthly { day, hour, minute } => {
                kind = Kind::Monthly;
                month_day = day.to_string();
                time = format!("{hour:02}:{minute:02}");
            }
            Schedule::Cron { expr } => {
                kind = Kind::Cron;
                cron = expr.clone();
            }
            Schedule::Once { at } => {
                kind = Kind::Once;
                if let Some(t) = Local.timestamp_millis_opt(*at).single() {
                    date = t.format("%Y-%m-%d").to_string();
                    time = t.format("%H:%M").to_string();
                }
            }
        }

        let input = |cx: &mut Context<Self>, window: &mut Window, text: String, placeholder: &'static str| {
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(text))
        };
        let name = input(cx, window, task.name.clone(), ::djg_l10n::t!("例如：每日提交汇总"));
        let prompt = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .placeholder(::djg_l10n::t!(
                    "到点时 Agent 会收到这段话，就像你亲手发给它一样。例如：汇总昨天的 git 提交，写成一份简短的日报。"
                ))
                .default_value(task.prompt.clone())
        });
        let every = input(cx, window, every, "30");
        let time = input(cx, window, time, "09:00");
        let month_day = input(cx, window, month_day, "1");
        let date = input(cx, window, date, "2026-12-31");
        let cron = input(cx, window, cron, "0 9 * * 1-5");
        let token_budget = input(
            cx,
            window,
            task.token_budget.map(|n| n.to_string()).unwrap_or_default(),
            ::djg_l10n::t!("留空表示不限制"),
        );
        let spec_text = form_text_from_spec(task.task_spec.as_ref());
        let verify_commands = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(3)
                .placeholder(::djg_l10n::t!("每行一条验收命令，可写 name=命令；留空不启用命令验证"))
                .default_value(spec_text.commands.clone())
        });
        let expect_files = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(3)
                .placeholder(::djg_l10n::t!("每行一个相对工作区的文件路径，要求存在且非空"))
                .default_value(spec_text.files.clone())
        });
        let task_timeout_secs = input(cx, window, spec_text.timeout_secs, ::djg_l10n::t!("留空表示不限制"));
        let task_max_steps = input(cx, window, spec_text.max_steps, ::djg_l10n::t!("留空表示不限制"));
        let task_budget_micros = input(cx, window, spec_text.budget_micros, ::djg_l10n::t!("留空表示不限制"));

        // 填的时候，「下一次运行」的预览跟着变
        let subs = [&every, &time, &month_day, &date, &cron]
            .into_iter()
            .map(|state| {
                cx.subscribe(state, |form, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        form.touch(cx);
                    }
                })
            })
            .collect();

        Self {
            model,
            original,
            name,
            prompt,
            kind,
            every,
            every_hours,
            time,
            days,
            month_day,
            date,
            cron,
            token_budget,
            verify_commands,
            expect_files,
            task_timeout_secs,
            task_max_steps,
            task_budget_micros,
            allow_network: task.allow_network,
            read_project_memory: task.read_project_memory.unwrap_or(true),
            workspace: task.workspace.clone(),
            model_choice: task.model.clone(),
            effort: task.reasoning_effort,
            mode: task.permission_mode,
            sandbox: task.sandbox_mode,
            catch_up: task.catch_up,
            notes: None,
            _subs: subs,
        }
    }

    /// 表单里的内容变了：那几段说明要重算，对话框重画。
    fn touch(&mut self, cx: &mut Context<Self>) {
        self.notes = None;
        cx.notify();
    }

    /// 把办公预设填进表单；保留已选工作文件夹，并同步权限、沙箱和联网开关让预览立即重算。
    fn apply_office_preset(&mut self, preset: OfficePreset, window: &mut Window, cx: &mut Context<Self>) {
        let task = office_preset_task(preset, Utc::now().timestamp_millis(), self.workspace.clone());
        self.name.update(cx, |input, cx| input.set_value(task.name.clone(), window, cx));
        self.prompt.update(cx, |input, cx| input.set_value(task.prompt.clone(), window, cx));
        match &task.schedule {
            Schedule::Daily { hour, minute } => {
                self.kind = Kind::Daily;
                let text = format!("{hour:02}:{minute:02}");
                self.time.update(cx, |input, cx| input.set_value(text.clone(), window, cx));
            }
            Schedule::Weekly { days, hour, minute } => {
                self.kind = Kind::Weekly;
                self.days = weekday_flags(days);
                let text = format!("{hour:02}:{minute:02}");
                self.time.update(cx, |input, cx| input.set_value(text.clone(), window, cx));
            }
            _ => {}
        }
        self.mode = task.permission_mode;
        self.sandbox = task.sandbox_mode;
        self.allow_network = task.allow_network;
        self.touch(cx);
    }

    /// 按现在填的内容算那几段说明。
    fn summarize(&self, cx: &App) -> Notes {
        let when = self
            .schedule(cx)
            .and_then(|schedule| schedule.validate().map(|()| schedule))
            .map(|schedule| schedule.next_after(Utc::now().timestamp_millis()).map(|at| (schedule.describe(), at)));
        Notes {
            when,
            capability: self.preview_summary(cx),
            memory: self.read_project_memory.then(|| self.memory_summary(cx)).flatten(),
            at: Instant::now(),
        }
    }

    /// 按当前填的内容拼出重复规则；填得不对就说哪里不对。
    fn schedule(&self, cx: &App) -> Result<Schedule, String> {
        let text = |state: &Entity<InputState>| state.read(cx).value().trim().to_string();
        let time = || parse_time(&text(&self.time));
        let clock = |t: NaiveTime| (chrono::Timelike::hour(&t) as u8, chrono::Timelike::minute(&t) as u8);
        Ok(match self.kind {
            Kind::Every => {
                let n = text(&self.every)
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > 0)
                    .ok_or_else(|| ::djg_l10n::t!("间隔要填大于 0 的整数").to_string())?;
                let minutes = if self.every_hours { n.checked_mul(60) } else { Some(n) };
                Schedule::Every { minutes: minutes.ok_or_else(|| ::djg_l10n::t!("间隔太大了").to_string())? }
            }
            Kind::Daily => {
                let (hour, minute) = clock(time()?);
                Schedule::Daily { hour, minute }
            }
            Kind::Weekly => {
                let days: Vec<u8> = (1..=7u8).filter(|d| self.days[usize::from(*d) - 1]).collect();
                let (hour, minute) = clock(time()?);
                Schedule::Weekly { days, hour, minute }
            }
            Kind::Monthly => {
                let day = text(&self.month_day)
                    .parse::<u8>()
                    .ok()
                    .filter(|d| (1..=31).contains(d))
                    .ok_or_else(|| ::djg_l10n::t!("每月的日期要填 1 到 31").to_string())?;
                let (hour, minute) = clock(time()?);
                Schedule::Monthly { day, hour, minute }
            }
            Kind::Once => {
                let date = NaiveDate::parse_from_str(&text(&self.date), "%Y-%m-%d")
                    .map_err(|_| ::djg_l10n::t!("日期要写成 2026-12-31 这样").to_string())?;
                let at =
                    local_ms(date.and_time(time()?)).ok_or_else(|| ::djg_l10n::t!("这个时间不存在").to_string())?;
                Schedule::Once { at }
            }
            Kind::Cron => Schedule::Cron { expr: text(&self.cron) },
        })
    }

    /// 按表单里现在选的内容，解释这个任务运行时的权限边界（和实际执行用同一套判断）。
    fn preview_summary(&self, cx: &App) -> djg_core::capability::CapabilitySummary {
        use djg_plugins::permission::{PolicyEnv, recipient_of};
        let m = self.model.read(cx);
        let workspace = self.workspace.as_deref().map_or_else(|| m.global_dir(), std::path::PathBuf::from);
        let env = PolicyEnv::draft(
            self.mode,
            self.sandbox,
            workspace,
            true,
            self.allow_network,
            m.core.harness.sandbox().available(),
        );
        let provider = self
            .model_choice
            .as_ref()
            .map(|choice| choice.provider.clone())
            .or_else(|| m.core.config.get().defaults.provider.clone());
        let recipient = provider.and_then(|id| m.provider(&id).map(recipient_of)).unwrap_or_default();
        m.core.permissions.summarize(&env, recipient)
    }

    /// 项目记忆会随这个任务的请求一起发给模型服务商：定时任务无人看着，在这里先说明。
    fn memory_summary(&self, cx: &App) -> Option<String> {
        let workspace = self.workspace.as_deref().map(str::trim).filter(|dir| !dir.is_empty())?;
        crate::memory_manager::summary(&self.model.read(cx).core.harness, std::path::Path::new(workspace))
    }

    fn build(&self, cx: &App) -> Result<Task, String> {
        let name = self.name.read(cx).value().trim().to_string();
        let prompt = self.prompt.read(cx).value().trim().to_string();
        let schedule = self.schedule(cx)?;
        let mut task = match &self.original {
            Some(t) => t.clone(),
            None => Task::new(name.clone(), prompt.clone(), schedule.clone(), Utc::now().timestamp_millis()),
        };
        task.name = name;
        task.prompt = prompt;
        task.schedule = schedule;
        task.workspace = self.workspace.clone();
        task.model = self.model_choice.clone();
        task.reasoning_effort = self.effort;
        task.permission_mode = self.mode;
        task.sandbox_mode = self.sandbox;
        task.catch_up = self.catch_up;
        task.allow_network = self.allow_network;
        task.read_project_memory = Some(self.read_project_memory);
        let budget = self.token_budget.read(cx).value();
        task.token_budget = if budget.trim().is_empty() {
            None
        } else {
            Some(
                budget
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|value| *value > 0)
                    .ok_or_else(|| ::djg_l10n::t!("请输入大于零的 token 预算。").to_string())?,
            )
        };
        let form_text = TaskSpecFormText {
            commands: self.verify_commands.read(cx).value().to_string(),
            files: self.expect_files.read(cx).value().to_string(),
            timeout_secs: self.task_timeout_secs.read(cx).value().to_string(),
            max_steps: self.task_max_steps.read(cx).value().to_string(),
            budget_micros: self.task_budget_micros.read(cx).value().to_string(),
        };
        let ws_dir =
            self.workspace.as_deref().map(std::path::PathBuf::from).unwrap_or_else(|| self.model.read(cx).global_dir());
        task.task_spec = spec_from_form_text(task.task_spec.clone(), &form_text, &ws_dir)?;
        Ok(task)
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = self.build(cx).and_then(|task| self.model.read(cx).core.schedules.upsert(task));
        match saved {
            Ok(()) => {
                kit::ok(window, cx, ::djg_l10n::t!("定时任务已保存"));
                window.close_dialog(cx);
            }
            Err(e) => kit::fail(window, cx, e),
        }
    }

    fn pick_folder(this: Entity<Self>, cx: &mut App) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(::djg_l10n::t!("选择任务的工作文件夹").into()),
        });
        cx.spawn(async move |cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(path) = paths.into_iter().next()
            {
                this.update(cx, |form, cx| {
                    form.workspace = Some(path.display().to_string());
                    form.touch(cx);
                });
            }
        })
        .detach();
    }
}

pub fn edit_dialog(model: Entity<Model>, task: Option<Task>, window: &mut Window, cx: &mut App) {
    let title =
        if task.is_some() { ::djg_l10n::t!("编辑定时任务") } else { ::djg_l10n::t!("新建定时任务") };
    let form = cx.new(|cx| TaskForm::new(model, task, window, cx));
    let first_open = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        if first_open.replace(false) {
            form.update(cx, |form, cx| form.name.update(cx, |i, cx| i.focus(window, cx)));
        }
        let submit = form.clone();
        dialog
            .title(title)
            .w(px(600.))
            .on_ok(move |_, window, cx| {
                submit.update(cx, |form, cx| form.submit(window, cx));
                false
            })
            .child(form.clone())
    });
}

impl Render for TaskForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        // 对话框不能比窗口还高：表单区随窗口高度收放，放不下的滚动
        let form_height = (f32::from(window.viewport_size().height) - 250.).clamp(200., 760.);
        let (providers, recent, global, is_work) = {
            let m = self.model.read(cx);
            (m.providers().to_vec(), m.core.config.get().ui.recent_workspaces.clone(), m.global_dir(), m.is_work_mode())
        };
        let preset_card = if is_work && self.original.is_none() {
            let preset_button = |id: &'static str, label: &'static str, preset: OfficePreset| {
                let this = this.clone();
                Button::new(id).small().outline().label(label).on_click(move |_, window, cx| {
                    this.update(cx, |form, cx| form.apply_office_preset(preset, window, cx))
                })
            };
            Some(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("办公预设")))
                    .child(hint(
                        ::djg_l10n::t!("点击填入下方表单，可自行修改；确认权限和联网设置后再保存，预设不会自动启用。"),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(preset_button(
                                "office-preset-briefing",
                                ::djg_l10n::t!("每日简报"),
                                OfficePreset::DailyBriefing,
                            ))
                            .child(preset_button(
                                "office-preset-summary",
                                ::djg_l10n::t!("每周总结"),
                                OfficePreset::WeeklySummary,
                            ))
                            .child(preset_button(
                                "office-preset-organize",
                                ::djg_l10n::t!("每周整理建议"),
                                OfficePreset::WeeklyOrganizePlan,
                            )),
                    ),
            )
        } else {
            None
        };

        // ---- 什么时候跑 ----
        let kinds =
            Segmented::new("task-kind", Kind::ALL.iter().map(|k| k.label()), self.kind as usize).compact().on_select({
                let this = this.clone();
                move |ix, _, cx| {
                    this.update(cx, |form, cx| {
                        form.kind = Kind::ALL[*ix];
                        form.touch(cx);
                    })
                }
            });
        let small = |state: &Entity<InputState>, width: f32| div().w(px(width)).child(Input::new(state));
        let when_row = match self.kind {
            Kind::Every => h_flex()
                .gap_2()
                .items_center()
                .child(::djg_l10n::t!("每隔"))
                .child(small(&self.every, 80.))
                .child(
                    Segmented::new(
                        "task-every-unit",
                        [::djg_l10n::t!("分钟"), ::djg_l10n::t!("小时")],
                        usize::from(self.every_hours),
                    )
                    .compact()
                    .on_select({
                        let this = this.clone();
                        move |ix, _, cx| {
                            this.update(cx, |form, cx| {
                                form.every_hours = *ix == 1;
                                form.touch(cx);
                            })
                        }
                    }),
                )
                .child(::djg_l10n::t!("运行一次")),
            Kind::Daily => h_flex().gap_2().items_center().child(::djg_l10n::t!("每天")).child(small(&self.time, 100.)),
            Kind::Weekly => h_flex()
                .gap_2()
                .items_center()
                .child(h_flex().gap_1().children(weekdays().iter().enumerate().map(|(ix, name)| {
                    let (this, on) = (this.clone(), self.days[ix]);
                    Button::new(("task-day", ix))
                        .small()
                        .label(*name)
                        .when(on, |b| b.primary())
                        .when(!on, |b| b.outline())
                        .on_click(move |_, _, cx| {
                            this.update(cx, |form, cx| {
                                form.days[ix] = !form.days[ix];
                                form.touch(cx);
                            })
                        })
                })))
                .child(small(&self.time, 100.)),
            Kind::Monthly => h_flex()
                .gap_2()
                .items_center()
                .child(::djg_l10n::t!("每月"))
                .child(small(&self.month_day, 64.))
                .child(::djg_l10n::t!("号"))
                .child(small(&self.time, 100.)),
            Kind::Once => h_flex().gap_2().items_center().child(small(&self.date, 130.)).child(small(&self.time, 100.)),
            Kind::Cron => h_flex().gap_2().items_center().child(div().flex_1().child(Input::new(&self.cron))),
        };
        // 说明只在改了内容之后、或者放久了（「下一次运行」跟着时间走）才重算，不在每一帧里解析规则、查策略、读记忆
        if self.notes.as_ref().is_none_or(|notes| notes.at.elapsed() >= NOTES_MAX_AGE) {
            self.notes = Some(self.summarize(cx));
        }
        let notes = self.notes.as_ref().expect("notes were just summed up");
        // 规则本身写得不对（cron 少了一段、每周一天都没选）也当场说清楚，不要等到保存才报
        let preview = match &notes.when {
            Ok(Some((text, at))) => note(::djg_l10n::t!("{}，下一次运行：{}", text, when(*at)), cx),
            Ok(None) => note(::djg_l10n::t!("按这个规则不会再有下一次运行"), cx),
            Err(e) => note(e.clone(), cx).text_color(cx.theme().danger),
        };

        // ---- 在哪里做 ----
        let global_label = ::djg_l10n::t!("{}（不选择项目）", crate::model::global_label());
        let workspace_label = match &self.workspace {
            None => global_label.clone(),
            Some(dir) => kit::tilde(std::path::Path::new(dir)),
        };
        let workspace_pick = {
            let mut items: Vec<(String, bool, Pick)> = Vec::new();
            let choose = |dir: Option<String>| -> Pick {
                let this = this.clone();
                Rc::new(move |_, cx| {
                    this.update(cx, |form, cx| {
                        form.workspace = dir.clone();
                        form.touch(cx);
                    })
                })
            };
            items.push((global_label.clone(), self.workspace.is_none(), choose(None)));
            for dir in recent.iter().take(8).filter(|d| std::path::Path::new(d.as_str()) != global.as_path()) {
                items.push((
                    kit::tilde(std::path::Path::new(dir)),
                    self.workspace.as_deref() == Some(dir.as_str()),
                    choose(Some(dir.clone())),
                ));
            }
            let other: Pick = {
                let this = this.clone();
                Rc::new(move |_, cx| TaskForm::pick_folder(this.clone(), cx))
            };
            items.push((::djg_l10n::t!("选择其他文件夹…").to_string(), false, other));
            dropdown("task-workspace", workspace_label, items)
        };

        // ---- 用什么做 ----
        let model_label = self
            .model_choice
            .as_ref()
            .map(|d| {
                providers
                    .iter()
                    .find(|p| p.id == d.provider)
                    .and_then(|p| p.model(&d.model))
                    .map(|i| i.display_name().to_string())
                    .unwrap_or_else(|| d.model.clone())
            })
            .unwrap_or_else(|| ::djg_l10n::t!("跟随默认模型").to_string());
        let model_pick = {
            let trigger = Button::new("task-model")
                .outline()
                .w_full()
                .label(model_label.clone())
                .tooltip(model_label)
                .dropdown_caret(true);
            let this = this.clone();
            ModelPicker::new(
                "task-model-picker",
                &self.model,
                trigger,
                self.model_choice.clone(),
                move |choice, _, cx| {
                    this.update(cx, |form, cx| {
                        form.model_choice = choice;
                        form.touch(cx);
                    })
                },
            )
            .with_auto()
        };
        let effort_pick = {
            let mut items: Vec<(String, bool, Pick)> = Vec::new();
            let choose = |effort: Option<ReasoningEffort>| -> Pick {
                let this = this.clone();
                Rc::new(move |_, cx| {
                    this.update(cx, |form, cx| {
                        form.effort = effort;
                        form.touch(cx);
                    })
                })
            };
            items.push((::djg_l10n::t!("跟随默认").to_string(), self.effort.is_none(), choose(None)));
            for effort in ReasoningEffort::ALL {
                items.push((effort.label().to_string(), self.effort == Some(effort), choose(Some(effort))));
            }
            dropdown("task-effort", self.effort.map_or(::djg_l10n::t!("跟随默认"), |e| e.short_label()), items)
        };
        let mode_pick = {
            let items = PermissionMode::ALL
                .iter()
                .map(|mode| {
                    let (this, mode) = (this.clone(), *mode);
                    let f: Pick = Rc::new(move |_, cx| {
                        this.update(cx, |form, cx| {
                            form.mode = mode;
                            form.touch(cx);
                        })
                    });
                    (mode.label().to_string(), mode == self.mode, f)
                })
                .collect();
            dropdown("task-mode", self.mode.label(), items)
        };
        let sandbox_pick = {
            let items = SandboxMode::ALL
                .iter()
                .filter(|&&mode| mode != SandboxMode::DangerFullAccess)
                .map(|mode| {
                    let (this, mode) = (this.clone(), *mode);
                    let f: Pick = Rc::new(move |_, cx| {
                        this.update(cx, |form, cx| {
                            form.sandbox = mode;
                            form.touch(cx);
                        })
                    });
                    (mode.label().to_string(), mode == self.sandbox, f)
                })
                .collect();
            dropdown("task-sandbox", self.sandbox.label(), items)
        };

        let body = v_flex()
            .gap_3()
            .children(preset_card)
            .child(field(::djg_l10n::t!("名称"), Input::new(&self.name)))
            .child(field(::djg_l10n::t!("要做的事"), Textarea::new(&self.prompt)))
            .child(field(
                ::djg_l10n::t!("什么时候运行"),
                v_flex().gap_2().child(h_flex().child(kinds)).child(when_row).child(preview),
            ))
            .child(field(::djg_l10n::t!("在哪里做"), workspace_pick))
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(div().flex_1().min_w_0().child(field(::djg_l10n::t!("模型"), model_pick)))
                    .child(div().flex_1().min_w_0().child(field(::djg_l10n::t!("思考强度"), effort_pick))),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(div().flex_1().min_w_0().child(field(::djg_l10n::t!("权限模式"), mode_pick)))
                    .child(div().flex_1().min_w_0().child(field(::djg_l10n::t!("命令沙箱"), sandbox_pick))),
            )
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("无人值守时这个任务能做什么")))
                    .child(crate::capability::summary_view(&notes.capability, cx))
                    .children(notes.memory.clone().map(|text| note(text, cx))),
            )
            .child(setting_row(
                ::djg_l10n::t!("读取项目记忆"),
                ::djg_l10n::t!("只读。记忆会随这个任务的请求发给选定模型。"),
                Switch::new("task-project-memory")
                    .checked(self.read_project_memory)
                    .disabled(self.workspace.is_none())
                    .on_change({
                        let this = this.clone();
                        move |on, _, cx| {
                            this.update(cx, |form, cx| {
                                form.read_project_memory = *on;
                                form.touch(cx);
                            })
                        }
                    }),
                cx,
            ))
            .child(field(::djg_l10n::t!("单次运行的预计 token 预算"), Input::new(&self.token_budget)))
            .child(
                card(cx)
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("独立验证与预算上限")))
                    .child(hint(
                        ::djg_l10n::t!("验收命令由宿主直接运行，不走模型审批。执行状态与验证等级分开记录；未配置任何验证条件时验证等级为未验证。"),
                        cx,
                    ))
                    .child(field(::djg_l10n::t!("验收命令（每行一条）"), Textarea::new(&self.verify_commands)))
                    .child(field(::djg_l10n::t!("预期文件（每行一个相对路径）"), Textarea::new(&self.expect_files)))
                    .child(
                        h_flex()
                            .gap_3()
                            .items_start()
                            .child(div().flex_1().min_w_0().child(field(::djg_l10n::t!("单轮超时秒数"), Input::new(&self.task_timeout_secs))))
                            .child(div().flex_1().min_w_0().child(field(::djg_l10n::t!("最大步数"), Input::new(&self.task_max_steps))))
                            .child(div().flex_1().min_w_0().child(field(::djg_l10n::t!("金额上限（micros）"), Input::new(&self.task_budget_micros)))),
                    ),
            )
            .child(setting_row(
                ::djg_l10n::t!("允许定时任务的工具联网"),
                ::djg_l10n::t!("模型请求仍会发送给选定的服务商。命令联网还需启用命令沙箱的联网设置。"),
                Switch::new("task-network").checked(self.allow_network).on_change({
                    let this = this.clone();
                    move |on, _, cx| {
                        this.update(cx, |form, cx| {
                            form.allow_network = *on;
                            form.touch(cx);
                        })
                    }
                }),
                cx,
            ))
            .child(setting_row(
                ::djg_l10n::t!("错过的时间点补跑一次"),
                ::djg_l10n::t!("软件没开、电脑睡着时错过了，回来以后补跑一次；关掉就直接等下一次"),
                Switch::new("task-catch-up").checked(self.catch_up).on_change({
                    let this = this.clone();
                    move |on, _, cx| {
                        let on = *on;
                        this.update(cx, |form, cx| {
                            form.catch_up = on;
                            form.touch(cx);
                        })
                    }
                }),
                cx,
            ));

        v_flex()
            .gap_3()
            .child(div().id("task-form-scroll").max_h(px(form_height)).overflow_y_scrollbar().child(body))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("task-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("task-save")
                            .primary()
                            .label(::djg_l10n::t!("保存"))
                            .on_click(move |_, window, cx| this.update(cx, |form, cx| form.submit(window, cx))),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{TaskSpecFormText, form_text_from_spec, spec_from_form_text};
    use chrono::{NaiveTime, Utc};
    use djg_core::schedule::{Schedule, Task};
    use djg_core::template::{Expansion, OutputField, PlannedCheck};
    use gpui_kit::{AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, Window};

    use crate::model::Model;
    use crate::testkit::{boot, draw, open, task};

    struct Page(Entity<Model>);

    impl Render for Page {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            super::tab(&self.0, cx)
        }
    }

    #[gpui_kit::test]
    fn the_task_page_draws_a_check_group_next_to_loose_tasks(cx: &mut TestAppContext) {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let dir = |name: &str| {
            let dir = base.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        };
        let tasks = [
            task("web", &dir("web"), Some("morning")),
            task("solo", &dir("solo"), None),
            task("api", &dir("api"), Some("morning")),
        ];
        let (_rig, core) = boot(&tasks);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, _) = open(cx, |_, cx| cx.new(|_| Page(model.clone())));
        draw(cx, window);

        // 成员在清单里被收到组下面，组的操作作用在整组上
        let group = model.read_with(cx, |m, _| m.core.schedules.get("task-web").unwrap().workflow.unwrap().id);
        let queued = model.read_with(cx, |m, _| m.core.schedules.run_group_now(&group));
        assert_eq!(queued, Ok(2), "the whole group is queued, the loose task is not");
        model.read_with(cx, |m, _| m.core.schedules.dissolve_group(&group).unwrap());
        draw(cx, window);
        std::fs::remove_dir_all(base).ok();
    }

    #[gpui_kit::test]
    fn the_task_page_draws_a_group_made_from_a_template_in_each_of_its_states(cx: &mut TestAppContext) {
        let (rig, core) = boot(&[]);
        let project = rig.dir.join("web");
        std::fs::create_dir_all(&project).unwrap();
        let mine = djg_plugins::templates::blank_template("mine");
        core.templates.save(mine.clone()).unwrap();
        let expansion = Expansion {
            template: mine.reference(),
            checks: vec![PlannedCheck {
                step_id: "check".into(),
                project: project.to_string_lossy().into_owned(),
                project_name: "web".into(),
                prompt: "look".into(),
                token_budget: None,
            }],
            confirm: Some("looked?".into()),
            output_fields: vec![OutputField::Summary],
        };
        let group = core
            .schedules
            .create_from_template(&expansion, "Mornings", NaiveTime::from_hms_opt(9, 0, 0).unwrap())
            .unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, _) = open(cx, |_, cx| cx.new(|_| Page(model.clone())));
        // 刚建好：停用着，等你自己打开
        draw(cx, window);
        assert!(model.read_with(cx, |m, _| m.core.schedules.list().iter().all(|task| !task.enabled)));

        model.read_with(cx, |m, _| m.core.schedules.set_group_enabled(&group, true).unwrap());
        draw(cx, window);
        assert!(
            model.read_with(cx, |m, _| m
                .core
                .schedules
                .list()
                .iter()
                .all(|task| task.enabled && task.next_run.is_some()))
        );

        // 模板之后有了新版本：已有的组不变，只是页面上多一句提示
        let mut newer = mine.clone();
        newer.name = "Mine, edited".into();
        let newer = model.read_with(cx, |m, _| m.core.templates.save(newer).unwrap());
        assert_eq!(newer.revision, 2);
        draw(cx, window);
        let task = model.read_with(cx, |m, _| m.core.schedules.list().remove(0));
        assert_eq!(
            task.workflow.unwrap().template.unwrap().revision,
            1,
            "the group keeps the version it was made with"
        );

        model.read_with(cx, |m, _| m.core.schedules.set_group_enabled(&group, false).unwrap());
        draw(cx, window);
        assert!(
            model.read_with(cx, |m, _| m
                .core
                .schedules
                .list()
                .iter()
                .all(|task| !task.enabled && task.next_run.is_none()))
        );
    }

    #[test]
    fn office_presets_fill_schedule_and_capability_policy() {
        use djg_core::capability::{RecipientSummary, Verdict};
        use djg_core::schedule::Schedule;
        use djg_core::{PermissionMode, SandboxMode};
        use djg_plugins::permission::{PermissionHook, PolicyEnv};

        use super::{OfficePreset, office_preset_task, weekday_flags};

        let now = 1_800_000_000_000_i64;
        let home = std::env::temp_dir().join(djg_core::new_id());
        let ws_dir = home.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let ws = ws_dir.to_string_lossy().into_owned();

        let briefing = office_preset_task(OfficePreset::DailyBriefing, now, Some(ws.clone()));
        assert_eq!(briefing.name, ::djg_l10n::t!("每日行业简报"));
        assert_eq!(briefing.schedule, Schedule::Daily { hour: 9, minute: 0 });
        assert_eq!(briefing.permission_mode, PermissionMode::Auto);
        assert_eq!(briefing.sandbox_mode, SandboxMode::WorkspaceWrite);
        assert!(briefing.allow_network);
        assert_eq!(briefing.workspace.as_deref(), Some(ws.as_str()));
        assert!(briefing.prompt.contains("web_search") && briefing.prompt.contains("office_write"));

        let weekly = office_preset_task(OfficePreset::WeeklySummary, now, None);
        // Weekly 的 days 是 1=周一…7=周日：5 是周五，数组下标 4
        assert_eq!(weekly.schedule, Schedule::Weekly { days: vec![5], hour: 17, minute: 0 });
        assert_eq!(weekly.permission_mode, PermissionMode::Auto);
        assert_eq!(weekly.sandbox_mode, SandboxMode::WorkspaceWrite);
        assert!(!weekly.allow_network);
        assert_eq!(weekly.workspace, None);
        assert_eq!(weekday_flags(&[5]), [false, false, false, false, true, false, false]);
        assert!(weekly.prompt.contains("office_read") && weekly.prompt.contains("office_write"));

        let organize = office_preset_task(OfficePreset::WeeklyOrganizePlan, now, Some(ws.clone()));
        assert_eq!(organize.schedule, Schedule::Weekly { days: vec![1], hour: 9, minute: 30 });
        assert_eq!(organize.permission_mode, PermissionMode::Plan);
        assert_eq!(organize.sandbox_mode, SandboxMode::ReadOnly);
        assert!(!organize.allow_network);
        assert_eq!(organize.workspace.as_deref(), Some(ws.as_str()));
        assert_eq!(weekday_flags(&[1]), [true, false, false, false, false, false, false]);

        let config = djg_plugins::ConfigStore::open(djg_plugins::AppPaths::at(home.clone()));
        let hook = PermissionHook::new(config);
        for task in [&briefing, &weekly, &organize] {
            assert!(!task.prompt.trim().is_empty());
            assert!(task.schedule.validate().is_ok());
            assert!(task.schedule.next_after(now).is_some());
            for blocking in ["向用户确认", "询问用户", "等待用户回复", "请用户确认后执行"] {
                assert!(!task.prompt.contains(blocking), "预设提示词可能触发交互等待：{blocking}");
            }
            let env = PolicyEnv::draft(
                task.permission_mode,
                task.sandbox_mode,
                ws_dir.clone(),
                true,
                task.allow_network,
                true,
            );
            let summary = hook.summarize(&env, RecipientSummary::default());
            match task.permission_mode {
                PermissionMode::Auto => assert_ne!(summary.write_scope.verdict, Verdict::Deny),
                PermissionMode::Plan => {
                    assert_eq!(summary.write_scope.verdict, Verdict::Deny);
                    assert_eq!(summary.web_fetch.verdict, Verdict::Deny);
                }
                _ => panic!("office preset should use Auto or Plan"),
            }
        }
        std::fs::remove_dir_all(home).ok();
    }

    #[gpui_kit::test]
    fn office_preset_fills_form_and_refreshes_permission_notes(cx: &mut TestAppContext) {
        use djg_core::capability::Verdict;
        use djg_core::{PermissionMode, SandboxMode};
        use djg_plugins::config::AppMode;

        use super::{Kind, OfficePreset, TaskForm};

        let (rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        // 先设临时默认目录再切办公模式，避免 set_app_mode 往真实 ~/Documents/大结果 建测试目录。
        let default_ws = rig.dir.join("default-office-ws");
        let keep_ws = {
            let dir = rig.dir.join("keep-ws");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::create_dir_all(&default_ws).unwrap();
            let d = default_ws.to_string_lossy().into_owned();
            model.update(cx, |m, _| m.core.config.update(|c| c.workspace.default_dir = Some(d)).unwrap());
            dir.to_string_lossy().into_owned()
        };
        model.update(cx, |m, cx| m.set_app_mode(AppMode::Work, false, cx).unwrap());

        let (window, form) = open(cx, {
            let model = model.clone();
            move |window, cx| cx.new(|cx| TaskForm::new(model, None, window, cx))
        });
        form.update(cx, |form, _| form.workspace = Some(keep_ws.clone()));
        draw(cx, window);

        cx.update_window(window, |_, window, cx| {
            form.update(cx, |form, cx| {
                form.apply_office_preset(OfficePreset::WeeklySummary, window, cx);
                assert!(form.kind == Kind::Weekly);
                assert_eq!(form.days, [false, false, false, false, true, false, false]);
                assert_eq!(form.time.read(cx).value().to_string(), "17:00");
                assert_eq!(form.mode, PermissionMode::Auto);
                assert_eq!(form.sandbox, SandboxMode::WorkspaceWrite);
                assert!(!form.allow_network);
                assert_eq!(form.workspace.as_deref(), Some(keep_ws.as_str()));
                assert!(form.notes.is_none(), "填入预设后旧的权限预览必须失效");
                assert_ne!(form.preview_summary(cx).write_scope.verdict, Verdict::Deny);

                form.apply_office_preset(OfficePreset::WeeklyOrganizePlan, window, cx);
                assert_eq!(form.days, [true, false, false, false, false, false, false]);
                assert_eq!(form.time.read(cx).value().to_string(), "09:30");
                assert_eq!(form.mode, PermissionMode::Plan);
                assert_eq!(form.sandbox, SandboxMode::ReadOnly);
                assert!(!form.allow_network);
                assert!(form.notes.is_none());
                assert_eq!(form.preview_summary(cx).write_scope.verdict, Verdict::Deny);
                assert_eq!(form.workspace.as_deref(), Some(keep_ws.as_str()));
            });
        })
        .unwrap();
        draw(cx, window);
    }

    #[test]
    fn task_spec_表单文本转换往返() {
        let ws = std::env::temp_dir().join(format!("djg-form-spec-{}", djg_core::new_id()));
        std::fs::create_dir_all(&ws).unwrap();
        let spec = djg_core::task_spec::TaskRunSpec {
            budget: Some(djg_core::task_spec::BudgetSpec {
                timeout_secs: Some(45),
                max_steps: Some(15),
                budget_micros: Some(50_000),
                ..Default::default()
            }),
            verification: Some(djg_core::task_spec::VerificationSpec {
                commands: vec![djg_core::task_spec::CommandCheckSpec::from_shell_command(
                    Some("check".into()),
                    "echo ok",
                )],
                expected_files: vec![djg_core::task_spec::ExpectedFileSpec::must_be_nonempty("out.txt")],
                check_items: vec![djg_core::task_spec::CheckItemSpec {
                    id: "json_valid".into(),
                    params: serde_json::json!({"path":"a.json"}),
                }],
            }),
            ..Default::default()
        };
        let text = form_text_from_spec(Some(&spec));
        let _roundtrip = spec_from_form_text(None, &text, &ws).unwrap().unwrap();
        // shell 命令往返保持等价命令；预算与文件一致；原有 check_items 由 base 保留。
        let roundtrip_preserved = spec_from_form_text(Some(spec.clone()), &text, &ws).unwrap().unwrap();
        assert_eq!(roundtrip_preserved.budget, spec.budget);
        assert_eq!(roundtrip_preserved.verification.as_ref().unwrap().commands.len(), 1);
        assert_eq!(
            roundtrip_preserved.verification.as_ref().unwrap().check_items,
            spec.verification.as_ref().unwrap().check_items
        );
        assert!(
            spec_from_form_text(None, &TaskSpecFormText { timeout_secs: "0".into(), ..Default::default() }, &ws)
                .is_err()
        );
        assert!(
            spec_from_form_text(None, &TaskSpecFormText { files: "../escape.txt".into(), ..Default::default() }, &ws)
                .is_err()
        );
        std::fs::remove_dir_all(&ws).ok();
    }

    #[gpui_kit::test]
    fn form_build_持久化并回填新规格字段(cx: &mut TestAppContext) {
        use super::TaskForm;
        let (rig, core) = boot(&[]);
        let ws_dir = rig.dir.join("ws");
        std::fs::create_dir_all(&ws_dir).unwrap();
        let ws_str = ws_dir.to_string_lossy().into_owned();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let mut original = Task::new(
            "带验证任务",
            "做事并交付",
            Schedule::Daily { hour: 8, minute: 0 },
            Utc::now().timestamp_millis(),
        );
        original.workspace = Some(ws_str.clone());
        original.task_spec = Some(djg_core::task_spec::TaskRunSpec {
            budget: Some(djg_core::task_spec::BudgetSpec {
                timeout_secs: Some(60),
                max_steps: Some(20),
                budget_micros: Some(100_000),
                ..Default::default()
            }),
            verification: Some(djg_core::task_spec::VerificationSpec {
                commands: vec![djg_core::task_spec::CommandCheckSpec::from_shell_command(Some("t".into()), "true")],
                expected_files: vec![djg_core::task_spec::ExpectedFileSpec::must_be_nonempty("result.md")],
                ..Default::default()
            }),
            ..Default::default()
        });
        let (window, form) = open(cx, {
            let model = model.clone();
            let original = original.clone();
            move |window, cx| cx.new(|cx| TaskForm::new(model, Some(original), window, cx))
        });
        let built = cx
            .update_window(window, |_, window, cx| {
                form.update(cx, |form, cx| {
                    // 编辑回填后修改超时秒数与预期文件，验证 build 持久化。
                    form.task_timeout_secs.update(cx, |input, cx| input.set_value("120".to_owned(), window, cx));
                    form.expect_files
                        .update(cx, |input, cx| input.set_value("result.md\nextra.txt".to_owned(), window, cx));
                    form.build(cx).unwrap()
                })
            })
            .unwrap();
        let spec = built.task_spec.clone().unwrap();
        assert_eq!(spec.budget.as_ref().unwrap().timeout_secs, Some(120));
        assert_eq!(spec.budget.as_ref().unwrap().max_steps, Some(20));
        assert_eq!(spec.verification.as_ref().unwrap().expected_files.len(), 2);

        // 用构建出的 Task 再开一个编辑表单，回填结果应保持完全一致。
        let (_w2, form2) = open(cx, {
            let model = model.clone();
            let built = built.clone();
            move |window, cx| cx.new(|cx| TaskForm::new(model, Some(built), window, cx))
        });
        let rebuilt =
            cx.update_window(_w2, |_, _window, cx| form2.update(cx, |form, cx| form.build(cx).unwrap())).unwrap();
        assert_eq!(rebuilt.task_spec, built.task_spec);
    }
}
