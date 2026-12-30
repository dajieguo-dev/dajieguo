//! 右侧栏「运行监控」面板（Harness Monitor · H03/H06）。
//!
//! 回答三个问题：**Agent 正在做什么？为什么还没继续？我能做什么？**
//! 支持「跟随当前会话」和「固定本轮」、「暂停跟随」（只冻结视图不停止采集）、
//! 活动筛选（全部/未完成/异常）、模型尝试与退避、工具执行与等待提交耗时拆分。

use chrono::Utc;
use djg_core::control::{ControlResult, RunAction, RunControl, RunTarget};
use djg_core::diagnostics::{
    ActivityKind, ActivityState, DataSource, MonitorActivity, MonitorPhase, RunDiagnosticSnapshot, WaitTarget,
};
use djg_core::runstate::Overlay;
use djg_plugins::billing::{RequestRow, format_units, request_state_label};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::scroll::ScrollableElement as _;
use uuid::Uuid;

use crate::kit::{self, hint, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::tabs::TabKind;
use crate::theme::Tone;

/// 固定监控的目标：任务中心或用户点「固定本轮」后锁定，不随切换会话跳转。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorPin {
    pub root_session_id: String,
    pub run_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
enum ActivityFilter {
    #[default]
    All,
    Open,
    Issues,
}

impl ActivityFilter {
    const ALL: [Self; 3] = [Self::All, Self::Open, Self::Issues];

    fn label(self) -> &'static str {
        match self {
            Self::All => ::djg_l10n::t!("全部"),
            Self::Open => ::djg_l10n::t!("未完成"),
            Self::Issues => ::djg_l10n::t!("异常"),
        }
    }

    fn matches(self, act: &MonitorActivity) -> bool {
        match self {
            Self::All => true,
            Self::Open => {
                matches!(act.state, ActivityState::Running | ActivityState::Waiting | ActivityState::Retrying)
            }
            Self::Issues => {
                matches!(act.state, ActivityState::Failed | ActivityState::Retrying) || act.failure.is_some()
            }
        }
    }
}

/// 暂停跟随时保存的视图快照：只冻结界面，引擎与 `Model::diagnostics` 继续采集。
#[derive(Clone, Debug)]
struct FrozenView {
    snap: RunDiagnosticSnapshot,
    activities: Vec<MonitorActivity>,
    dropped: u64,
    captured_total: usize,
}

/// 监控面板视图。
pub struct HarnessMonitor {
    model: Entity<Model>,
    filter: ActivityFilter,
    /// 办公模式下默认折叠技术详情，可手动展开。
    show_technical: bool,
    /// 暂停跟随：有值时界面显示冻结快照，并提示新增条数。
    frozen: Option<FrozenView>,
    /// 诊断摘要预览文本（确认后才复制到剪贴板，取消不改剪贴板）。
    summary_preview: Option<String>,
    /// 最近一次控制操作或复制的结果提示。
    notice: Option<String>,
    /// 账本请求对照缓存（按需后台读取 `run_requests`）。
    ledger_run_id: Option<String>,
    ledger_gen: u64,
    ledger_loading: bool,
    ledger_rows: Option<Vec<RequestRow>>,
    ledger_error: Option<String>,
    _observe: Vec<Subscription>,
}

impl HarnessMonitor {
    pub fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let pulse = model.read(cx).stream_pulse.clone();
        let observe = vec![cx.observe(&model, |_, _, cx| cx.notify()), cx.observe(&pulse, |_, _, cx| cx.notify())];
        Self {
            model,
            filter: ActivityFilter::All,
            show_technical: false,
            frozen: None,
            summary_preview: None,
            notice: None,
            ledger_run_id: None,
            ledger_gen: 0,
            ledger_loading: false,
            ledger_rows: None,
            ledger_error: None,
            _observe: observe,
        }
    }

    /// 后台读取指定运行的请求账本（含重试、子任务与压缩），用代次号丢弃过期结果。
    fn load_ledger(&mut self, run_id: String, cx: &mut Context<Self>) {
        let wb = self.model.read(cx).core.workbench.clone();
        self.ledger_gen += 1;
        let req_gen = self.ledger_gen;
        self.ledger_run_id = Some(run_id.clone());
        self.ledger_loading = true;
        self.ledger_error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { wb.run_requests(&run_id) }).await;
            let _ = this.update(cx, |v, cx| {
                if v.ledger_gen != req_gen {
                    return;
                }
                v.ledger_loading = false;
                match result {
                    Ok(rows) => v.ledger_rows = Some(rows),
                    Err(err) => v.ledger_error = Some(err),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// 计算当前应该展示哪一个根会话（固定优先，否则跟随当前会话）。
    fn target(&self, m: &Model) -> (Option<String>, Option<Uuid>, bool) {
        if let Some(pin) = &m.harness_monitor_pin {
            (Some(pin.root_session_id.clone()), pin.run_id, true)
        } else {
            (m.selected().map(str::to_owned), None, false)
        }
    }

    /// 读取当前目标的实时诊断快照与已采集活动列表。
    fn live_state(&self, m: &Model) -> Option<(RunDiagnosticSnapshot, Vec<MonitorActivity>, u64, bool)> {
        let (Some(root_id), pinned_run, _) = self.target(m) else {
            return None;
        };
        let mut snap = m.core.harness.run_diagnostics(&root_id);
        // 固定到某次历史运行时，如果当前活跃运行不是那一次，标明「仅历史 / 只读」。
        if let Some(target_run) = pinned_run
            && snap.run_id != Some(target_run)
        {
            snap.run_id = Some(target_run);
            if snap.source.is_live() {
                snap.source = DataSource::HistoryOnly;
            }
        }
        let (activities, dropped, needs_resnap) = m.diagnostics.get(&root_id).map_or_else(
            || (Vec::new(), 0, false),
            |t| {
                let items: Vec<MonitorActivity> = t
                    .activities()
                    .rev()
                    .filter(|a| match (pinned_run, a.run_id) {
                        (Some(target), Some(ev)) => target == ev,
                        _ => true,
                    })
                    .take(200)
                    .cloned()
                    .collect();
                (items, t.dropped_activities(), t.needs_resnapshot())
            },
        );
        Some((snap, activities, dropped, needs_resnap))
    }
}

fn phase_tone(phase: MonitorPhase) -> Tone {
    match phase {
        MonitorPhase::WaitingApproval | MonitorPhase::WaitingAnswer => Tone::Warn,
        MonitorPhase::Failed | MonitorPhase::Interrupted => Tone::Bad,
        MonitorPhase::Done => Tone::Good,
        MonitorPhase::Thinking
        | MonitorPhase::RunningTools
        | MonitorPhase::Compacting
        | MonitorPhase::Sleeping
        | MonitorPhase::PauseRequested
        | MonitorPhase::Stopping => Tone::Info,
        MonitorPhase::Paused | MonitorPhase::QueuePaused | MonitorPhase::Queued | MonitorPhase::Unverified => {
            Tone::Warn
        }
        MonitorPhase::Idle | MonitorPhase::Skipped => Tone::Quiet,
    }
}

fn phase_icon(phase: MonitorPhase) -> IconName {
    match phase {
        MonitorPhase::WaitingApproval | MonitorPhase::WaitingAnswer => IconName::CircleAlert,
        MonitorPhase::Failed | MonitorPhase::Interrupted => IconName::CircleX,
        MonitorPhase::Done => IconName::CircleCheck,
        MonitorPhase::Thinking => IconName::Sparkles,
        MonitorPhase::RunningTools => IconName::Play,
        MonitorPhase::Compacting => IconName::Layers,
        MonitorPhase::Sleeping => IconName::Clock,
        MonitorPhase::PauseRequested | MonitorPhase::Paused | MonitorPhase::QueuePaused => IconName::Pause,
        MonitorPhase::Stopping => IconName::Square,
        MonitorPhase::Queued => IconName::ListTodo,
        MonitorPhase::Unverified => IconName::Info,
        MonitorPhase::Idle | MonitorPhase::Skipped => IconName::Gauge,
    }
}

fn source_tone(source: DataSource) -> Tone {
    match source {
        DataSource::Live => Tone::Good,
        DataSource::HistoryOnly | DataSource::NotCaptured => Tone::Quiet,
        DataSource::ReadOnlyOtherProcess | DataSource::Gap { .. } => Tone::Warn,
    }
}

fn activity_tone(state: ActivityState) -> Tone {
    match state {
        ActivityState::Done => Tone::Good,
        ActivityState::Failed => Tone::Bad,
        ActivityState::Retrying | ActivityState::Waiting => Tone::Warn,
        ActivityState::Running => Tone::Info,
        ActivityState::Cancelled | ActivityState::Unknown => Tone::Quiet,
    }
}

fn activity_icon(kind: ActivityKind) -> IconName {
    match kind {
        ActivityKind::DriverStep => IconName::Layers,
        ActivityKind::ModelAttempt => IconName::Sparkles,
        ActivityKind::Backoff => IconName::RotateCcw,
        ActivityKind::ToolCall => IconName::Wrench,
        ActivityKind::Subtask => IconName::GitBranch,
        ActivityKind::Compaction => IconName::Archive,
        ActivityKind::Sleep => IconName::Clock,
        ActivityKind::BackgroundJob => IconName::SquareTerminal,
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(6).collect()
}

fn short_run_id(run_id: Option<Uuid>) -> String {
    match run_id {
        Some(id) => id.simple().to_string().chars().take(4).collect(),
        None => "—".into(),
    }
}

fn age_text(ts_ms: Option<i64>) -> String {
    let Some(ts) = ts_ms else {
        return ::djg_l10n::t!("未知").to_owned();
    };
    let delta = Utc::now().timestamp_millis().saturating_sub(ts).max(0) as u64;
    if delta < 1000 { ::djg_l10n::t!("刚刚").to_owned() } else { ::djg_l10n::t!("{} 前", kit::duration_ms(delta)) }
}

impl Render for HarnessMonitor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let m = self.model.read(cx);
        let is_work = m.is_work_mode();
        let (_, _, pinned) = self.target(m);
        let live = self.live_state(m);
        let live_total = live.as_ref().map_or(0, |(_, items, dropped, _)| items.len() + (*dropped as usize));
        let Some((snap, activities, dropped, needs_resnap)) = (match &self.frozen {
            Some(f) => Some((f.snap.clone(), f.activities.clone(), f.dropped, false)),
            None => live.clone(),
        }) else {
            return v_flex()
                .size_full()
                .p_4()
                .gap_2()
                .child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(Icon::new(IconName::Activity).size_4().text_color(theme.muted_foreground))
                        .child(div().text_sm().font_semibold().child(::djg_l10n::t!("运行监控"))),
                )
                .child(hint(::djg_l10n::t!("打开一个对话或从任务中心进入，即可查看运行状态与等待原因。"), cx))
                .into_any_element();
        };
        let frozen_new_count = self.frozen.as_ref().map(|f| live_total.saturating_sub(f.captured_total)).unwrap_or(0);

        let header_title = match &snap.project {
            Some(project) if !snap.session_title.is_empty() => format!("{project} / {}", snap.session_title),
            _ if !snap.session_title.is_empty() => snap.session_title.clone(),
            _ => snap.root_session_id.clone(),
        };

        let pin_button = {
            let model = self.model.clone();
            let root = snap.root_session_id.clone();
            let run_id = snap.run_id;
            Button::new("hm-toggle-pin")
                .xsmall()
                .outline()
                .icon(if pinned { IconName::PinOff } else { IconName::Pin })
                .label(if pinned { ::djg_l10n::t!("恢复跟随") } else { ::djg_l10n::t!("固定本轮") })
                .on_click(move |_, _, cx| {
                    model.update(cx, |m, cx| {
                        if m.harness_monitor_pin.is_some() {
                            m.harness_monitor_pin = None;
                        } else {
                            m.harness_monitor_pin = Some(MonitorPin { root_session_id: root.clone(), run_id });
                        }
                        cx.notify();
                    });
                })
        };

        let freeze_button = {
            let this = cx.entity();
            let is_frozen = self.frozen.is_some();
            let freeze_payload =
                live.map(|(s, a, d, _)| FrozenView { snap: s, activities: a, dropped: d, captured_total: live_total });
            Button::new("hm-toggle-freeze")
                .xsmall()
                .ghost()
                .icon(if is_frozen { IconName::Play } else { IconName::Pause })
                .label(if is_frozen { ::djg_l10n::t!("继续跟随") } else { ::djg_l10n::t!("暂停跟随") })
                .on_click(move |_, _, cx| {
                    let payload = freeze_payload.clone();
                    this.update(cx, |v, cx| {
                        if v.frozen.is_some() {
                            v.frozen = None;
                        } else {
                            v.frozen = payload;
                        }
                        cx.notify();
                    });
                })
        };

        let header = h_flex()
            .w_full()
            .px_3()
            .py_2()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(Icon::new(IconName::Activity).size_4().text_color(theme.muted_foreground))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .child(div().text_sm().font_semibold().truncate().child(header_title))
                    .child(note(
                        ::djg_l10n::t!(
                            "运行 {id} · 更新于 {age}";
                            id: short_run_id(snap.run_id),
                            age: age_text(Some(snap.updated_at_ms))
                        ),
                        cx,
                    )),
            )
            .child(tag(source_tone(snap.source), snap.source.label(), cx))
            .child(freeze_button)
            .child(pin_button);

        // ---- 首屏状态摘要 ----
        let status_card = v_flex()
            .w_full()
            .p_3()
            .gap_2()
            .rounded(px(10.))
            .bg(theme.muted.opacity(0.45))
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .w_full()
                    .gap_2()
                    .items_center()
                    .child(Icon::new(phase_icon(snap.phase)).size_4().text_color(theme.foreground))
                    .child(tag(phase_tone(snap.phase), snap.phase.label(), cx))
                    .when(snap.queue_paused, |el| el.child(tag(Tone::Warn, ::djg_l10n::t!("队列暂停"), cx)))
                    .when(snap.queued > 0, |el| el.child(note(::djg_l10n::t!("排队 {} 条", snap.queued), cx)))
                    .child(div().flex_1())
                    .child(note(::djg_l10n::t!("最近进展 {}", age_text(snap.last_progress_at_ms)), cx)),
            )
            .when(self.frozen.is_some(), |el| {
                el.child(hint(
                    if frozen_new_count > 0 {
                        ::djg_l10n::t!("已暂停跟随视图（新增 {} 条，采集仍在继续）。", frozen_new_count)
                    } else {
                        ::djg_l10n::t!("已暂停跟随视图，采集仍在继续。").to_owned()
                    },
                    cx,
                ))
            })
            .when(snap.overlay == Overlay::ReadOnly, |el| {
                el.child(hint(::djg_l10n::t!("这次运行由其他进程持有，当前只读展示。"), cx))
            })
            .when(snap.overlay == Overlay::Unsaved, |el| {
                el.child(hint(::djg_l10n::t!("会话存盘异常，请先核对保存状态。"), cx))
            })
            .when(matches!(snap.source, DataSource::HistoryOnly), |el| {
                el.child(hint(::djg_l10n::t!("当前为已结束或历史视图，不显示实时瞬态信号。"), cx))
            })
            .when(matches!(snap.source, DataSource::NotCaptured), |el| {
                el.child(hint(::djg_l10n::t!("当前运行尚无诊断记录。"), cx))
            })
            .when(matches!(snap.source, DataSource::Gap { .. }) || needs_resnap, |el| {
                el.child(hint(::djg_l10n::t!("部分增量信号已超出缓冲上限，请核对快照。"), cx))
            });

        let control_target = (self.frozen.is_none() && snap.overlay == Overlay::None && snap.source.is_live())
            .then(|| {
                snap.run_id.map(|run_id| RunTarget {
                    root_session_id: snap.root_session_id.clone(),
                    run_id,
                    expected_revision: snap.revision,
                })
            })
            .flatten();

        let control_bar = {
            let this = cx.entity();
            let model = self.model.clone();
            let send_action = |label: &'static str, id: &'static str, icon: IconName, action: RunAction| {
                let target = control_target.clone();
                let model = model.clone();
                let this = this.clone();
                Button::new(id).xsmall().outline().icon(icon).label(label).disabled(target.is_none()).on_click(
                    move |_, _, cx| {
                        let Some(target) = target.clone() else { return };
                        let res = model.update(cx, |m, cx| {
                            let (r, _) = m.core.harness.control(&target, action);
                            cx.notify();
                            r
                        });
                        let msg = match res {
                            ControlResult::Accepted => ::djg_l10n::t!("操作已发送。"),
                            ControlResult::AlreadyDone => ::djg_l10n::t!("这次运行已结束或已处于目标状态。"),
                            ControlResult::Stale => ::djg_l10n::t!("状态已变更，请核对最新视图后再操作。"),
                            ControlResult::ReadOnly => ::djg_l10n::t!("这次运行为只读，无法控制。"),
                            ControlResult::NotSupported => ::djg_l10n::t!("当前运行不支持此操作。"),
                        };
                        this.update(cx, |v, cx| {
                            v.notice = Some(msg.to_owned());
                            cx.notify();
                        });
                    },
                )
            };
            let is_paused = matches!(snap.control, Some(RunControl::Paused));
            let pause_or_resume = if is_paused {
                send_action(::djg_l10n::t!("继续"), "hm-ctrl-resume", IconName::Play, RunAction::Resume)
            } else {
                send_action(::djg_l10n::t!("暂停"), "hm-ctrl-pause", IconName::Pause, RunAction::Pause)
            };
            let stop_btn = send_action(::djg_l10n::t!("停止"), "hm-ctrl-stop", IconName::Square, RunAction::Stop);

            let ledger_btn = snap.run_id.map(|run_id| {
                let this = cx.entity();
                let rid = run_id.to_string();
                Button::new("hm-load-ledger")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Coins)
                    .label(::djg_l10n::t!("对照账本"))
                    .on_click(move |_, _, cx| {
                        let rid = rid.clone();
                        this.update(cx, |v, cx| v.load_ledger(rid, cx));
                    })
            });

            let open_cost = {
                let model = self.model.clone();
                Button::new("hm-open-cost")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Coins)
                    .label(::djg_l10n::t!("成本中心"))
                    .on_click(move |_, _, cx| {
                        model.update(cx, |m, cx| m.open_page(TabKind::CostCenter, cx));
                    })
            };
            let open_context = {
                let model = self.model.clone();
                let root = snap.root_session_id.clone();
                Button::new("hm-open-context")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Gauge)
                    .label(::djg_l10n::t!("上下文管理"))
                    .on_click(move |_, window, cx| {
                        let ws = model.read(cx).workspace.clone();
                        crate::context_manager::open(model.clone(), ws, Some(root.clone()), window, cx);
                    })
            };
            let open_net = {
                let model = self.model.clone();
                Button::new("hm-open-network")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Server)
                    .label(::djg_l10n::t!("透明监控"))
                    .on_click(move |_, _, cx| {
                        model.update(cx, |m, cx| m.open_page(TabKind::NetworkMonitor, cx));
                    })
            };
            let preview_btn = {
                let this = cx.entity();
                let model = self.model.clone();
                let root = snap.root_session_id.clone();
                let snap_for_summary = snap.clone();
                Button::new("hm-summary-preview")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Copy)
                    .label(::djg_l10n::t!("复制诊断摘要"))
                    .on_click(move |_, _, cx| {
                        let m = model.read(cx);
                        let text = match m.diagnostics.get(&root) {
                            Some(t) => t.build_redacted_summary(Some(&snap_for_summary)).to_json_pretty(),
                            None => djg_core::DiagnosticTracker::new(&root, snap_for_summary.run_id, 1)
                                .build_redacted_summary(Some(&snap_for_summary))
                                .to_json_pretty(),
                        };
                        this.update(cx, |v, cx| {
                            v.summary_preview = Some(text);
                            cx.notify();
                        });
                    })
            };

            h_flex()
                .w_full()
                .gap_1p5()
                .items_center()
                .flex_wrap()
                .child(pause_or_resume)
                .child(stop_btn)
                .child(div().flex_1())
                .children(ledger_btn)
                .child(open_cost)
                .child(open_context)
                .child(open_net)
                .child(preview_btn)
        };

        let preview_panel = self.summary_preview.clone().map(|text| {
            let this_copy = cx.entity();
            let this_cancel = cx.entity();
            let copy_text = text.clone();
            let export_text = text.clone();
            let export_dir = self.model.read(cx).workspace.clone();
            let export_name = format!("dajieguo-diagnostic-{}.json", short_run_id(snap.run_id));
            v_flex()
                .w_full()
                .p_3()
                .gap_2()
                .rounded(px(8.))
                .bg(theme.background)
                .border_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.muted_foreground)
                                .child(::djg_l10n::t!("脱敏诊断摘要预览（仅含允许字段与别名编号）")),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("hm-summary-cancel").xsmall().ghost().label(::djg_l10n::t!("取消")).on_click(
                                move |_, _, cx| {
                                    this_cancel.update(cx, |v, cx| {
                                        v.summary_preview = None;
                                        cx.notify();
                                    });
                                },
                            ),
                        )
                        .child(
                            Button::new("hm-summary-export")
                                .xsmall()
                                .outline()
                                .icon(IconName::Download)
                                .label(::djg_l10n::t!("导出 JSON"))
                                .on_click(move |_, window, cx| {
                                    kit::save_text(&export_dir, &export_name, export_text.clone(), window, cx);
                                }),
                        )
                        .child(
                            Button::new("hm-summary-copy-confirm")
                                .xsmall()
                                .primary()
                                .label(::djg_l10n::t!("确认复制"))
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy_text.clone()));
                                    this_copy.update(cx, |v, cx| {
                                        v.summary_preview = None;
                                        v.notice = Some(::djg_l10n::t!("已复制脱敏诊断摘要。").to_owned());
                                        cx.notify();
                                    });
                                }),
                        ),
                )
                .child(
                    div()
                        .w_full()
                        .max_h(px(180.))
                        .overflow_y_scrollbar()
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .child(text),
                )
        });

        let notice_bar = self.notice.clone().map(|msg| hint(msg, cx));

        // ---- 账本与当前上下文估算（H08：预留与结算分列、未知与零值区分） ----
        let ctx_line = m.view(&snap.root_session_id).map(|v| {
            let window_size = m.context_window(&v.meta);
            let used = v.transcript.context_tokens;
            match used {
                Some(u) => ::djg_l10n::t!(
                    "当前上下文估算：{used} / {window} tokens（非历史请求快照）";
                    used: kit::tokens(u),
                    window: kit::tokens(window_size)
                ),
                None => ::djg_l10n::t!("当前上下文估算：未采集（窗口 {}）", kit::tokens(window_size)),
            }
        });
        let current_rid = snap.run_id.map(|r| r.to_string());
        let ledger_matches = self.ledger_run_id == current_rid && current_rid.is_some();
        let ledger_section = ledger_matches.then(|| {
            let content = if self.ledger_loading {
                note(::djg_l10n::t!("正在读取请求账本…"), cx).into_any_element()
            } else if let Some(err) = &self.ledger_error {
                hint(err.clone(), cx).into_any_element()
            } else if let Some(rows) = &self.ledger_rows {
                if rows.is_empty() {
                    hint(::djg_l10n::t!("账本中暂无这次运行的请求记录。"), cx).into_any_element()
                } else {
                    let mut settled: std::collections::BTreeMap<String, i128> = std::collections::BTreeMap::new();
                    let mut reserved: std::collections::BTreeMap<String, i128> = std::collections::BTreeMap::new();
                    for r in rows {
                        if let Some(cur) = &r.currency {
                            if r.state == "settled"
                                && let Some(amt) = r.amount
                            {
                                *settled.entry(cur.clone()).or_default() += amt;
                            } else if matches!(r.state.as_str(), "reserved" | "dispatched" | "uncertain")
                                && let Some(amt) = r.reserved
                            {
                                *reserved.entry(cur.clone()).or_default() += amt;
                            }
                        }
                    }
                    let settled_str = if settled.is_empty() {
                        ::djg_l10n::t!("未知").to_owned()
                    } else {
                        settled.iter().map(|(c, a)| format_units(*a, c)).collect::<Vec<_>>().join(" / ")
                    };
                    let reserved_str = if reserved.is_empty() {
                        "—".to_owned()
                    } else {
                        reserved.iter().map(|(c, a)| format_units(*a, c)).collect::<Vec<_>>().join(" / ")
                    };
                    let req_rows = rows.iter().take(40).map(|r| {
                        let tok = if r.has_usage {
                            format!("{} / {}", kit::tokens(r.usage.input_tokens), kit::tokens(r.usage.output_tokens))
                        } else {
                            ::djg_l10n::t!("未知").to_owned()
                        };
                        let amt = match (r.currency.as_deref(), r.state.as_str(), r.amount, r.reserved) {
                            (Some(c), "settled", Some(a), _) => format_units(a, c),
                            (Some(c), "reserved" | "dispatched" | "uncertain", _, Some(res)) => {
                                ::djg_l10n::t!("预留 {}", format_units(res, c))
                            }
                            _ => ::djg_l10n::t!("未知").to_owned(),
                        };
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(note(format!("#{}", short_id(&r.request_id)), cx))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .truncate()
                                    .child(format!("{} · {} · #{}", r.purpose, r.model_id, r.attempt)),
                            )
                            .child(note(tok, cx))
                            .child(note(amt, cx))
                            .child(tag(Tone::Quiet, request_state_label(&r.state), cx))
                    });
                    v_flex()
                        .w_full()
                        .gap_1p5()
                        .child(note(
                            ::djg_l10n::t!(
                                "共 {n} 条请求 · 已结算 {settled} · 预留 {reserved}";
                                n: rows.len(),
                                settled: settled_str,
                                reserved: reserved_str
                            ),
                            cx,
                        ))
                        .children(req_rows)
                        .into_any_element()
                }
            } else {
                note("", cx).into_any_element()
            };
            v_flex()
                .w_full()
                .p_3()
                .gap_2()
                .rounded(px(8.))
                .bg(theme.background)
                .border_1()
                .border_color(theme.border)
                .child(
                    div()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(::djg_l10n::t!("请求账本对照（预留与结算分列）")),
                )
                .when_some(ctx_line.clone(), |el, line| el.child(note(line, cx)))
                .child(content)
        });

        // ---- 等待对象列表 ----
        let waiting_section = if snap.waiting.is_empty() {
            None
        } else {
            let rows = snap.waiting.iter().enumerate().map(|(ix, item)| {
                let (label, detail, action_label, go_session) = match item {
                    WaitTarget::Approval { session_id, tool, .. } => (
                        ::djg_l10n::t!("等待审批：{}", tool),
                        session_id.clone(),
                        ::djg_l10n::t!("定位审批"),
                        Some(snap.root_session_id.clone()),
                    ),
                    WaitTarget::Question { session_id, .. } => (
                        ::djg_l10n::t!("等待回答问题").to_owned(),
                        session_id.clone(),
                        ::djg_l10n::t!("定位提问"),
                        Some(snap.root_session_id.clone()),
                    ),
                    WaitTarget::ModelRetry { attempt, delay_ms } => (
                        ::djg_l10n::t!(
                            "模型第 {attempt} 次重试退避（{}）",
                            kit::duration_ms(*delay_ms);
                            attempt: attempt
                        ),
                        String::new(),
                        "",
                        None,
                    ),
                    WaitTarget::Tool { tool, call_id, .. } => {
                        (::djg_l10n::t!("等待工具：{}", tool), call_id.clone(), "", None)
                    }
                    WaitTarget::BackgroundJob { label, job_id, .. } => {
                        (::djg_l10n::t!("后台任务：{}", label), job_id.clone(), "", None)
                    }
                    WaitTarget::Sleep { sleep_id, .. } => {
                        (::djg_l10n::t!("定时睡眠中").to_owned(), sleep_id.clone(), "", None)
                    }
                };
                let model = self.model.clone();
                h_flex()
                    .w_full()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .items_center()
                    .rounded(px(8.))
                    .bg(theme.background)
                    .border_1()
                    .border_color(theme.border)
                    .child(Icon::new(IconName::Clock).size_4().text_color(theme.muted_foreground))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(div().text_sm().truncate().child(label))
                            .when(!detail.is_empty(), |el| el.child(note(detail, cx))),
                    )
                    .when_some(go_session, |el, root_id| {
                        el.child(
                            Button::new(SharedString::from(format!("hm-jump-{ix}")))
                                .xsmall()
                                .outline()
                                .label(action_label)
                                .on_click(move |_, _, cx| {
                                    model.update(cx, |m, cx| m.select(Some(root_id.clone()), cx));
                                }),
                        )
                    })
            });
            Some(
                v_flex()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(theme.muted_foreground)
                            .child(::djg_l10n::t!("当前等待 ({})", snap.waiting.len())),
                    )
                    .children(rows),
            )
        };

        // ---- 技术详情（办公模式默认折叠） ----
        let show_tech = !is_work || self.show_technical;
        let tech_toggle = is_work.then(|| {
            let this = cx.entity();
            Button::new("hm-toggle-tech")
                .xsmall()
                .ghost()
                .icon(if show_tech { IconName::ChevronDown } else { IconName::ChevronRight })
                .label(if show_tech {
                    ::djg_l10n::t!("收起技术详情")
                } else {
                    ::djg_l10n::t!("展开技术详情")
                })
                .on_click(move |_, _, cx| {
                    this.update(cx, |v, cx| {
                        v.show_technical = !v.show_technical;
                        cx.notify();
                    });
                })
        });

        let filtered: Vec<&MonitorActivity> = activities.iter().filter(|a| self.filter.matches(a)).collect();
        let filter_buttons = ActivityFilter::ALL.iter().copied().map(|f| {
            let this = cx.entity();
            let active = self.filter == f;
            Button::new(SharedString::from(format!("hm-filter-{f:?}")))
                .xsmall()
                .ghost()
                .selected(active)
                .label(f.label())
                .on_click(move |_, _, cx| {
                    this.update(cx, |v, cx| {
                        v.filter = f;
                        cx.notify();
                    });
                })
        });

        let tech_section = show_tech.then(|| {
            let rows = filtered.iter().take(80).map(|act| {
                let mut detail_parts = Vec::new();
                if let Some(req_id) = &act.request_id {
                    detail_parts.push(format!("#{}", short_id(req_id)));
                } else if let Some(call_id) = &act.call_id {
                    detail_parts.push(format!("#{}", short_id(call_id)));
                }
                if let Some(ttft) = act.ttft_ms {
                    detail_parts.push(::djg_l10n::t!("首块 {}", kit::duration_ms(ttft)));
                }
                if let Some(exec_ms) = act.exec_ms {
                    detail_parts.push(::djg_l10n::t!("执行 {}", kit::duration_ms(exec_ms)));
                }
                if let Some(wait_ms) = act.wait_commit_ms
                    && wait_ms > 0
                {
                    detail_parts.push(::djg_l10n::t!("待提交 {}", kit::duration_ms(wait_ms)));
                }
                if let Some(reason) = &act.wait_reason {
                    detail_parts.push(reason.label());
                }
                let dur = act.duration_ms.map(kit::duration_ms).unwrap_or_else(|| "—".into());
                let detail = detail_parts.join(" · ");
                v_flex()
                    .w_full()
                    .px_2p5()
                    .py_1p5()
                    .gap_0p5()
                    .rounded(px(6.))
                    .hover(|s| s.bg(theme.accent))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .items_center()
                            .child(Icon::new(activity_icon(act.kind)).size_3p5().text_color(theme.muted_foreground))
                            .child(div().flex_1().min_w_0().text_xs().truncate().child(format!(
                                "{} · {}",
                                act.kind.label(),
                                act.label
                            )))
                            .child(note(dur, cx))
                            .child(tag(activity_tone(act.state), act.state.label(), cx)),
                    )
                    .when(!detail.is_empty(), |el| el.child(div().pl_5().child(note(detail, cx))))
            });
            v_flex()
                .w_full()
                .gap_1p5()
                .child(
                    h_flex()
                        .w_full()
                        .gap_1()
                        .items_center()
                        .child(
                            div()
                                .text_xs()
                                .font_semibold()
                                .text_color(theme.muted_foreground)
                                .child(::djg_l10n::t!("活动时间线")),
                        )
                        .child(h_flex().gap_0p5().children(filter_buttons))
                        .child(div().flex_1())
                        .when(dropped > 0, |el| el.child(note(::djg_l10n::t!("已裁剪 {} 条", dropped), cx))),
                )
                .child(if filtered.is_empty() {
                    hint(::djg_l10n::t!("暂无符合条件的活动记录。运行中会持续显示步骤、重试和工具耗时。"), cx)
                        .into_any_element()
                } else {
                    v_flex().w_full().gap_1().children(rows).into_any_element()
                })
        });

        v_flex()
            .size_full()
            .min_h_0()
            .child(header)
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .p_3()
                    .gap_3()
                    .child(status_card)
                    .child(control_bar)
                    .children(notice_bar)
                    .children(preview_panel)
                    .children(ledger_section)
                    .children(waiting_section)
                    .children(tech_toggle)
                    .children(tech_section),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};

    use crate::model::Model;
    use crate::{testkit, workbench};

    #[gpui_kit::test]
    fn toggle_monitor_20_times_reuses_singleton_view(cx: &mut TestAppContext) {
        let (_rig, core) = testkit::boot(&[]);
        cx.update(|cx| {
            gpui_kit::init(cx);
            workbench::init(cx);
        });
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, monitor_first) = testkit::open(cx, |_, cx| workbench::harness_monitor_view(&model, cx));
        testkit::draw(cx, window);

        let first_id = monitor_first.entity_id();
        for _ in 0..20 {
            let tab_id = model.update(cx, |m, cx| {
                m.open_harness_monitor(None, cx);
                m.tabs.active_id().expect("monitor tab active")
            });
            let current = cx.update(|cx| workbench::harness_monitor_view(&model, cx));
            assert_eq!(current.entity_id(), first_id, "monitor view must stay singleton across repeated opens");
            testkit::draw(cx, window);
            model.update(cx, |m, cx| {
                m.tabs.close(tab_id);
                cx.notify();
            });
        }
        assert!(model.read_with(cx, |m, _| m.tabs.is_empty()));
    }
}
