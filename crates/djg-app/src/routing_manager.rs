//! 任务路由的规则：设置页里「任务路由」那张卡片打开的对话框。
//!
//! 每种任务（规划、代码修改、审查、总结）一条规则：最多三个候选模型，按顺序试，第一个过得了所有关的就用它，
//! 还可以指定选中后用的思考强度。总开关默认关。规则存在 `config/models.toml` 的 `[routing]` 里（旧版 `config.toml`），每改一次规则版本号加一，
//! 路由留下的记录里写着它。能不能路由、挑谁都在引擎里（`djg_core::routing`），这里只管编辑和保存。

use std::rc::Rc;

use djg_core::{
    AffinityMode, MAX_CANDIDATES, ModelProfile, ModelRef, PlanModeConfig, ReasoningEffort, RedactAction, RedactConfig,
    RouteRule, RouteStrategy, RoutingGroup, TaskKind,
};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;

use crate::kit::{self, Pick, card, dropdown, hint, note, setting_row, tag};
use crate::model::{Model, is_local};
use crate::modelpicker::ModelPicker;
use crate::prelude::*;
use crate::theme::Tone;

pub fn open(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| RoutingManager::new(model, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("任务路由")))
            .w(px(720.))
            .p_0()
            .content(move |content, _, _| content.child(view.clone()))
    });
}

/// 设置页里那张卡片上的一句话：开没开、配了几种任务的规则、规则是第几版。
pub fn summary(model: &Model) -> String {
    let config = model.core.config.get();
    let routing = &config.routing;
    let configured = routing.rules.len();
    let problems = routing.check().len();
    let mut parts = Vec::new();
    let state = match (routing.enabled, configured) {
        (false, 0) => ::djg_l10n::t!("现在没开，也还没配规则。").to_string(),
        (false, n) => {
            ::djg_l10n::t!("现在没开，配了 {n} 种任务的规则（第 {revision} 版）。"; n: n, revision: routing.revision)
        }
        (true, 0) => ::djg_l10n::t!("已开启，但还没配规则。").to_string(),
        (true, n) => {
            ::djg_l10n::t!("已开启，配了 {n} 种任务的规则（第 {revision} 版）。"; n: n, revision: routing.revision)
        }
    };
    parts.push(state);
    if config.plan.planner_model.is_some() || config.plan.executor_model.is_some() {
        parts.push(::djg_l10n::t!("已配规划双模型").to_string());
    }
    if !config.routing_groups.is_empty() {
        parts.push(::djg_l10n::t!("{n} 个路由组"; n: config.routing_groups.len()));
    }
    if config.privacy.enabled {
        parts.push(::djg_l10n::t!("已开隐私脱敏").to_string());
    }
    let joined = parts.join(" · ");
    match problems {
        0 => joined,
        n => format!("{joined}{}", ::djg_l10n::t!("另有 {n} 处写得不对。"; n: n)),
    }
}

/// 一种任务在对话框里正编辑的规则。
#[derive(Clone, Default, PartialEq, Eq)]
struct Slot {
    /// `None` 是沿用会话现在的思考强度。
    effort: Option<ReasoningEffort>,
    models: Vec<ModelRef>,
}

fn index_of(kind: TaskKind) -> usize {
    TaskKind::ALL.iter().position(|k| *k == kind).unwrap_or(0)
}

pub(crate) struct RoutingManager {
    model: Entity<Model>,
    enabled: bool,
    /// 按 `TaskKind::ALL` 的顺序，每种任务一份。
    slots: [Slot; 4],
    /// 规划模式双模型编排配置。
    plan: PlanModeConfig,
    /// 隐私脱敏配置。
    privacy: RedactConfig,
    /// 路由组列表。
    groups: Vec<RoutingGroup>,
    /// 模型方案预设。
    profiles: Vec<ModelProfile>,
    /// 打开时配置里就有的问题（手改的配置可能写得不对）：保存时会按对话框里显示的内容整理。
    problems: Vec<String>,
}

impl RoutingManager {
    pub(crate) fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let cfg = model.read(cx).core.config.get();
        let routing = &cfg.routing;
        let mut slots: [Slot; 4] = Default::default();
        // 同一种任务有几条规则时，只取第一条（引擎也是这样查的）；候选去重、截到上限
        for kind in TaskKind::ALL {
            if let Some(rule) = routing.rule(kind) {
                let mut models: Vec<ModelRef> = Vec::new();
                for candidate in &rule.models {
                    if !models.contains(candidate) && models.len() < MAX_CANDIDATES {
                        models.push(candidate.clone());
                    }
                }
                slots[index_of(kind)] = Slot { effort: rule.reasoning_effort, models };
            }
        }
        let problems = routing.check().iter().map(ToString::to_string).collect();
        Self {
            model,
            enabled: routing.enabled,
            slots,
            plan: cfg.plan.clone(),
            privacy: cfg.privacy.clone(),
            groups: cfg.routing_groups.clone(),
            profiles: cfg.profiles.clone(),
            problems,
        }
    }

    fn slot(&self, kind: TaskKind) -> &Slot {
        &self.slots[index_of(kind)]
    }

    fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.enabled = enabled;
        cx.notify();
    }

    fn set_effort(&mut self, kind: TaskKind, effort: Option<ReasoningEffort>, cx: &mut Context<Self>) {
        self.slots[index_of(kind)].effort = effort;
        cx.notify();
    }

    /// 加一个候选。已经在里面、已经满了就拒绝，说明原因。
    fn add(&mut self, kind: TaskKind, candidate: ModelRef, cx: &mut Context<Self>) -> Result<(), String> {
        let slot = &mut self.slots[index_of(kind)];
        if slot.models.contains(&candidate) {
            return Err(::djg_l10n::t!("这个模型已经在候选里了。").to_string());
        }
        if slot.models.len() >= MAX_CANDIDATES {
            return Err(::djg_l10n::t!("候选最多 {max} 个。"; max: MAX_CANDIDATES));
        }
        slot.models.push(candidate);
        cx.notify();
        Ok(())
    }

    fn remove(&mut self, kind: TaskKind, index: usize, cx: &mut Context<Self>) {
        let slot = &mut self.slots[index_of(kind)];
        if index < slot.models.len() {
            slot.models.remove(index);
        }
        cx.notify();
    }

    /// 把第 `index` 个候选和前一个换位置（优先级更高）。
    fn move_up(&mut self, kind: TaskKind, index: usize, cx: &mut Context<Self>) {
        let slot = &mut self.slots[index_of(kind)];
        if index > 0 && index < slot.models.len() {
            slot.models.swap(index - 1, index);
        }
        cx.notify();
    }

    /// 现在对话框里写的规则：有候选的任务才有规则，按固定的任务顺序。
    fn rules(&self) -> Vec<RouteRule> {
        TaskKind::ALL
            .into_iter()
            .filter_map(|kind| {
                let slot = self.slot(kind);
                (!slot.models.is_empty()).then(|| RouteRule {
                    kind,
                    reasoning_effort: slot.effort,
                    models: slot.models.clone(),
                })
            })
            .collect()
    }

    /// 存进配置：规则有变化版本号加一，只切开关不加。存好之后输入框上的任务类型按钮立刻跟着变。
    pub(crate) fn commit(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let (enabled, rules) = (self.enabled, self.rules());
        let candidate = self.model.read(cx).core.config.get().routing.updated(enabled, rules.clone());
        if let Some(problem) = candidate.check().first() {
            return Err(problem.to_string());
        }
        let group_errors = djg_core::validate_groups(&self.groups);
        if let Some(err) = group_errors.first() {
            return Err(err.clone());
        }
        let privacy_errors = self.privacy.validate();
        if let Some(err) = privacy_errors.first() {
            return Err(err.clone());
        }
        let plan = self.plan.clone();
        let privacy = self.privacy.clone();
        let groups = self.groups.clone();
        let profiles = self.profiles.clone();
        let saved = self.model.read(cx).core.config.update(move |c| {
            c.routing = c.routing.updated(enabled, rules);
            c.plan = plan;
            c.privacy = privacy;
            c.routing_groups = groups;
            c.profiles = profiles;
        });
        saved.map_err(|e| ::djg_l10n::t!("保存设置失败：{e}"; e: e))?;
        self.model.update(cx, |m, cx| m.config_changed(cx));
        Ok(())
    }

    fn plan_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let planner_label = self
            .plan
            .planner_model
            .as_ref()
            .map(|m| self.model_text(m, cx))
            .unwrap_or_else(|| ::djg_l10n::t!("未指定（沿用规划规则或当前模型）").to_string());
        let executor_label = self
            .plan
            .executor_model
            .as_ref()
            .map(|m| self.model_text(m, cx))
            .unwrap_or_else(|| ::djg_l10n::t!("未指定（恢复进入规划前的模型）").to_string());

        let planner_picker = {
            let this = this.clone();
            let trigger = Button::new("plan-planner-pick").small().outline().label(planner_label).dropdown_caret(true);
            ModelPicker::new(
                "plan-planner-menu",
                &self.model,
                trigger,
                self.plan.planner_model.clone(),
                move |choice, _, cx| {
                    this.update(cx, |this, cx| {
                        this.plan.planner_model = choice;
                        cx.notify();
                    });
                },
            )
            .with_auto()
            .anchor(Anchor::TopLeft)
        };
        let executor_picker = {
            let this = this.clone();
            let trigger =
                Button::new("plan-executor-pick").small().outline().label(executor_label).dropdown_caret(true);
            ModelPicker::new(
                "plan-executor-menu",
                &self.model,
                trigger,
                self.plan.executor_model.clone(),
                move |choice, _, cx| {
                    this.update(cx, |this, cx| {
                        this.plan.executor_model = choice;
                        cx.notify();
                    });
                },
            )
            .with_auto()
            .anchor(Anchor::TopLeft)
        };
        let effort_dropdown = |id: &'static str, current: Option<ReasoningEffort>, is_planner: bool| -> AnyElement {
            let this = this.clone();
            let choose = |val: Option<ReasoningEffort>| -> Pick {
                let this = this.clone();
                Rc::new(move |_: &mut Window, cx: &mut App| {
                    this.update(cx, |this, cx| {
                        if is_planner {
                            this.plan.planner_effort = val;
                        } else {
                            this.plan.executor_effort = val;
                        }
                        cx.notify();
                    });
                })
            };
            let label = |v: Option<ReasoningEffort>| match v {
                None => ::djg_l10n::t!("思考：沿用").to_string(),
                Some(e) => e.label().to_string(),
            };
            let mut items = vec![(label(None), current.is_none(), choose(None))];
            for e in ReasoningEffort::ALL {
                items.push((label(Some(e)), current == Some(e), choose(Some(e))));
            }
            dropdown(id, label(current), items).into_any_element()
        };

        card(cx)
            .child(
                v_flex()
                    .gap_3()
                    .child(setting_row(
                        ::djg_l10n::t!("规划模式双模型"),
                        ::djg_l10n::t!("进入规划模式自动切到强模型设计方案，批准后自动切回普通模型执行。"),
                        Switch::new("plan-auto-switch").checked(self.plan.auto_switch).on_change({
                            let this = this.clone();
                            move |checked, _, cx| {
                                let checked = *checked;
                                this.update(cx, |this, cx| {
                                    this.plan.auto_switch = checked;
                                    cx.notify();
                                });
                            }
                        }),
                        cx,
                    ))
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(::djg_l10n::t!("规划模型（强）")),
                            )
                            .child(h_flex().gap_2().items_center().child(planner_picker).child(effort_dropdown(
                                "plan-planner-effort",
                                self.plan.planner_effort,
                                true,
                            ))),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(::djg_l10n::t!("执行模型（普）")),
                            )
                            .child(h_flex().gap_2().items_center().child(executor_picker).child(effort_dropdown(
                                "plan-executor-effort",
                                self.plan.executor_effort,
                                false,
                            ))),
                    ),
            )
            .into_any_element()
    }

    fn groups_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let rows: Vec<AnyElement> = self
            .groups
            .iter()
            .enumerate()
            .map(|(gi, group)| {
                let this_strat = this.clone();
                let this_aff = this.clone();
                let strat_items: Vec<_> = RouteStrategy::ALL
                    .into_iter()
                    .map(|s| {
                        let this = this_strat.clone();
                        (
                            s.label().to_string(),
                            group.strategy == s,
                            Rc::new(move |_: &mut Window, cx: &mut App| {
                                this.update(cx, |this, cx| {
                                    if let Some(g) = this.groups.get_mut(gi) {
                                        g.strategy = s;
                                    }
                                    cx.notify();
                                });
                            }) as Pick,
                        )
                    })
                    .collect();
                let aff_items: Vec<_> = AffinityMode::ALL
                    .into_iter()
                    .map(|a| {
                        let this = this_aff.clone();
                        (
                            a.label().to_string(),
                            group.affinity == a,
                            Rc::new(move |_: &mut Window, cx: &mut App| {
                                this.update(cx, |this, cx| {
                                    if let Some(g) = this.groups.get_mut(gi) {
                                        g.affinity = a;
                                    }
                                    cx.notify();
                                });
                            }) as Pick,
                        )
                    })
                    .collect();
                let this_toggle = this.clone();
                let this_del = this.clone();
                let this_add = this.clone();
                let health = self.model.read(cx).core.harness.health().clone();
                let is_weighted = group.strategy == RouteStrategy::Weighted;
                let member_chips: Vec<AnyElement> = group
                    .members
                    .iter()
                    .enumerate()
                    .map(|(mi, member)| {
                        let this_rm = this.clone();
                        let this_w = this.clone();
                        let mut label = member.model.clone();
                        let tone = if let Some((secs, _)) = health.rest_info(&member.model) {
                            label = format!("{label} · {}", ::djg_l10n::units::duration_secs(secs));
                            Tone::Warn
                        } else if let Some(sp) = health.speed(&member.model) {
                            label =
                                format!("{label} · {}/{:.0}tps", kit::duration_ms(sp.ttft_ms.max(0.) as u64), sp.tps);
                            Tone::Good
                        } else {
                            Tone::Quiet
                        };
                        let weight_btn = is_weighted.then(|| {
                            Button::new(SharedString::from(format!("group-{gi}-w-{mi}")))
                                .ghost()
                                .xsmall()
                                .label(format!("x{}", member.weight.max(1)))
                                .tooltip(::djg_l10n::t!("点击切换权重（1 → 2 → 3 → 5）"))
                                .on_click(move |_, _, cx| {
                                    this_w.update(cx, |this, cx| {
                                        if let Some(m) = this.groups.get_mut(gi).and_then(|g| g.members.get_mut(mi)) {
                                            m.weight = match m.weight {
                                                1 => 2,
                                                2 => 3,
                                                3 => 5,
                                                _ => 1,
                                            };
                                        }
                                        cx.notify();
                                    });
                                })
                        });
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(tag(tone, label, cx))
                            .children(weight_btn)
                            .child(
                                Button::new(SharedString::from(format!("group-{gi}-rm-{mi}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::X)
                                    .tooltip(::djg_l10n::t!("移除成员"))
                                    .on_click(move |_, _, cx| {
                                        this_rm.update(cx, |this, cx| {
                                            if let Some(g) = this.groups.get_mut(gi)
                                                && mi < g.members.len()
                                            {
                                                g.members.remove(mi);
                                            }
                                            cx.notify();
                                        });
                                    }),
                            )
                            .into_any_element()
                    })
                    .collect();
                v_flex()
                    .gap_1p5()
                    .py_1p5()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                h_flex()
                                    .flex_wrap()
                                    .gap_2()
                                    .items_center()
                                    .child(
                                        Switch::new(SharedString::from(format!("group-en-{gi}")))
                                            .checked(group.enabled)
                                            .on_change(move |on, _, cx| {
                                                let on = *on;
                                                this_toggle.update(cx, |this, cx| {
                                                    if let Some(g) = this.groups.get_mut(gi) {
                                                        g.enabled = on;
                                                    }
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .child(div().text_sm().font_weight(FontWeight::MEDIUM).child(format!(
                                        "{} (group/{})",
                                        if group.name.is_empty() { &group.id } else { &group.name },
                                        group.id
                                    )))
                                    .child(dropdown(
                                        SharedString::from(format!("group-strat-{gi}")),
                                        group.strategy.label(),
                                        strat_items,
                                    ))
                                    .child(dropdown(
                                        SharedString::from(format!("group-aff-{gi}")),
                                        group.affinity.label(),
                                        aff_items,
                                    )),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .child(
                                        ModelPicker::new(
                                            SharedString::from(format!("group-add-member-{gi}")),
                                            &self.model,
                                            Button::new(SharedString::from(format!("group-add-btn-{gi}")))
                                                .ghost()
                                                .xsmall()
                                                .icon(IconName::Plus)
                                                .tooltip(::djg_l10n::t!("添加成员")),
                                            None,
                                            move |choice, _, cx| {
                                                let Some(choice) = choice else { return };
                                                this_add.update(cx, |this, cx| {
                                                    if let Some(g) = this.groups.get_mut(gi) {
                                                        let label = choice.label();
                                                        if !g.members.iter().any(|m| m.model == label) {
                                                            g.members.push(djg_core::GroupMember::new(label));
                                                        }
                                                    }
                                                    cx.notify();
                                                });
                                            },
                                        )
                                        .anchor(Anchor::TopLeft),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("group-del-{gi}")))
                                            .ghost()
                                            .xsmall()
                                            .icon(IconName::Trash)
                                            .tooltip(::djg_l10n::t!("删除路由组"))
                                            .on_click(move |_, _, cx| {
                                                this_del.update(cx, |this, cx| {
                                                    if gi < this.groups.len() {
                                                        this.groups.remove(gi);
                                                    }
                                                    cx.notify();
                                                });
                                            }),
                                    ),
                            ),
                    )
                    .child(if member_chips.is_empty() {
                        note(::djg_l10n::t!("还没有成员"), cx).into_any_element()
                    } else {
                        h_flex().flex_wrap().gap_1p5().children(member_chips).into_any_element()
                    })
                    .into_any_element()
            })
            .collect();

        let active_rests = self.model.read(cx).core.harness.health().active_rests();
        let clear_rests_btn = (!active_rests.is_empty()).then(|| {
            let this = this.clone();
            Button::new("group-clear-rests")
                .small()
                .ghost()
                .label(::djg_l10n::t!("解除冷却 ({n})"; n: active_rests.len()))
                .on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.model.read(cx).core.harness.health().clear_all_rests();
                        cx.notify();
                    });
                })
        });
        card(cx)
            .child(
                v_flex()
                    .gap_2()
                    .child(setting_row(
                        ::djg_l10n::t!("路由组"),
                        ::djg_l10n::t!(
                            "把多个模型聚合成一个虚拟模型（group/…），支持智能、轮询、加权、最快、最便宜等策略。"
                        ),
                        h_flex().gap_2().items_center().children(clear_rests_btn).child(
                            Button::new("group-new")
                                .small()
                                .outline()
                                .icon(IconName::Plus)
                                .label(::djg_l10n::t!("新建组"))
                                .on_click({
                                    let this = this.clone();
                                    move |_, _, cx| {
                                        this.update(cx, |this, cx| {
                                            let idx = this.groups.len() + 1;
                                            this.groups.push(RoutingGroup {
                                                id: format!("pool-{idx}"),
                                                name: ::djg_l10n::t!("路由组 {n}"; n: idx),
                                                ..Default::default()
                                            });
                                            cx.notify();
                                        });
                                    }
                                }),
                        ),
                        cx,
                    ))
                    .children(rows),
            )
            .into_any_element()
    }

    fn privacy_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let hits = self.model.read(cx).core.harness.redactor().recent_hits();
        let hit_note = if hits.is_empty() {
            ::djg_l10n::t!("当前进程还没有命中敏感信息。").to_string()
        } else {
            let preview = hits
                .iter()
                .take(4)
                .map(|h| format!("{}({})", h.kind, h.hint))
                .collect::<Vec<_>>()
                .join(::djg_l10n::t!("、"));
            ::djg_l10n::t!("已脱敏 {n} 次：{preview}"; n: hits.len(), preview: preview)
        };
        card(cx)
            .child(
                v_flex()
                    .gap_2()
                    .child(setting_row(
                        ::djg_l10n::t!("隐私脱敏"),
                        ::djg_l10n::t!("发送给云端前在本地将 API Key、私钥、Token 替换为确定性占位符，回复时再换回原值（原值永不落盘）。"),
                        Switch::new("privacy-enabled").checked(self.privacy.enabled).on_change({
                            let this = this.clone();
                            move |checked, _, cx| {
                                let checked = *checked;
                                this.update(cx, |this, cx| {
                                    this.privacy.enabled = checked;
                                    cx.notify();
                                });
                            }
                        }),
                        cx,
                    ))
                    .when(self.privacy.enabled, |col| {
                        let action_items: Vec<_> = RedactAction::ALL
                            .into_iter()
                            .map(|act| {
                                let this = this.clone();
                                (
                                    act.label().to_string(),
                                    self.privacy.default_action == act,
                                    Rc::new(move |_: &mut Window, cx: &mut App| {
                                        this.update(cx, |this, cx| {
                                            this.privacy.default_action = act;
                                            cx.notify();
                                        });
                                    }) as Pick,
                                )
                            })
                            .collect();
                        let clear_hits = (!hits.is_empty()).then(|| {
                            let this = this.clone();
                            Button::new("privacy-clear-hits")
                                .ghost()
                                .xsmall()
                                .label(::djg_l10n::t!("清空记录"))
                                .on_click(move |_, _, cx| {
                                    this.update(cx, |this, cx| {
                                        this.model.read(cx).core.harness.redactor().clear_hits();
                                        cx.notify();
                                    });
                                })
                        });
                        col.child(
                            h_flex()
                                .flex_wrap()
                                .gap_4()
                                .items_center()
                                .child(dropdown(
                                    "privacy-default-action",
                                    ::djg_l10n::t!("默认：{action}"; action: self.privacy.default_action.label()),
                                    action_items,
                                ))
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(Switch::new("privacy-secrets").checked(self.privacy.secrets).on_change(
                                            {
                                                let this = this.clone();
                                                move |checked, _, cx| {
                                                    let checked = *checked;
                                                    this.update(cx, |this, cx| {
                                                        this.privacy.secrets = checked;
                                                        cx.notify();
                                                    });
                                                }
                                            },
                                        ))
                                        .child(note(::djg_l10n::t!("密钥与 Token"), cx)),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(Switch::new("privacy-pii").checked(self.privacy.pii).on_change({
                                            let this = this.clone();
                                            move |checked, _, cx| {
                                                let checked = *checked;
                                                this.update(cx, |this, cx| {
                                                    this.privacy.pii = checked;
                                                    cx.notify();
                                                });
                                            }
                                        }))
                                        .child(note(::djg_l10n::t!("邮箱等个人信息"), cx)),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .child(
                                            Switch::new("privacy-skip-local")
                                                .checked(self.privacy.skip_local)
                                                .on_change({
                                                    let this = this.clone();
                                                    move |checked, _, cx| {
                                                        let checked = *checked;
                                                        this.update(cx, |this, cx| {
                                                            this.privacy.skip_local = checked;
                                                            cx.notify();
                                                        });
                                                    }
                                                }),
                                        )
                                        .child(note(::djg_l10n::t!("跳过本机服务"), cx)),
                                ),
                        )
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .justify_between()
                                .child(note(hit_note, cx))
                                .children(clear_hits),
                        )
                        .children(hits.iter().take(5).map(|h| {
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(tag(
                                    match h.action {
                                        RedactAction::Mask => Tone::Good,
                                        RedactAction::Warn => Tone::Warn,
                                        RedactAction::Block => Tone::Bad,
                                    },
                                    h.action.label(),
                                    cx,
                                ))
                                .child(note(
                                    ::djg_l10n::t!(
                                        "{kind} · {hint} · {len} 字符";
                                        kind: h.kind,
                                        hint: h.hint,
                                        len: h.len
                                    ),
                                    cx,
                                ))
                        }))
                    }),
            )
            .into_any_element()
    }

    fn multi_keys_card(&self, cx: &App) -> Option<AnyElement> {
        let model = self.model.read(cx);
        let health = model.core.harness.health();
        let multi: Vec<_> = model.providers().iter().filter(|p| !p.keys.is_empty()).collect();
        if multi.is_empty() {
            return None;
        }
        let rows: Vec<AnyElement> = multi
            .into_iter()
            .map(|p| {
                let chips: Vec<AnyElement> = p
                    .keys
                    .iter()
                    .map(|k| {
                        let hkey = format!("{}#{}", p.id, k.id);
                        let (tone, text) = if k.off {
                            (Tone::Quiet, ::djg_l10n::t!("{name}（已禁用）"; name: k.display_name()))
                        } else if let Some((secs, _)) = health.rest_info(&hkey) {
                            (Tone::Warn, ::djg_l10n::t!("{name} · 冷却 {duration}"; name: k.display_name(), duration: ::djg_l10n::units::duration_secs(secs)))
                        } else {
                            (Tone::Good, format!("{} x{}", k.display_name(), k.weight.max(1)))
                        };
                        tag(tone, text, cx).into_any_element()
                    })
                    .collect();
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(div().text_sm().child(p.name.clone()))
                    .child(h_flex().flex_wrap().gap_1p5().children(chips))
                    .into_any_element()
            })
            .collect();
        Some(
            card(cx)
                .child(v_flex().gap_2().child(hint(::djg_l10n::t!("多密钥池"), cx)).children(rows))
                .into_any_element(),
        )
    }

    fn profiles_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let rows: Vec<AnyElement> = self
            .profiles
            .iter()
            .enumerate()
            .map(|(pi, profile)| {
                let this_apply = this.clone();
                let this_del = this.clone();
                let apply_plan = profile.plan.clone();
                let apply_routing = profile.routing_enabled;
                let apply_privacy = profile.privacy_enabled;
                let apply_default_model = profile.default_model.clone();
                let apply_effort = profile.reasoning_effort;
                h_flex()
                    .gap_2()
                    .py_1()
                    .items_center()
                    .justify_between()
                    .child(
                        h_flex()
                            .flex_wrap()
                            .gap_2()
                            .items_center()
                            .child(div().text_sm().child(profile.name.clone()))
                            .children(
                                profile
                                    .default_model
                                    .as_ref()
                                    .map(|m| tag(Tone::Good, m.label(), cx).into_any_element()),
                            )
                            .children(
                                profile
                                    .plan
                                    .as_ref()
                                    .and_then(|p| p.planner_model.as_ref())
                                    .map(|m| tag(Tone::Quiet, m.label(), cx).into_any_element()),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new(SharedString::from(format!("profile-apply-{pi}")))
                                    .small()
                                    .outline()
                                    .label(::djg_l10n::t!("应用"))
                                    .on_click(move |_, _, cx| {
                                        this_apply.update(cx, |this, cx| {
                                            if let Some(plan) = apply_plan.clone() {
                                                this.plan = plan;
                                            }
                                            if let Some(r) = apply_routing {
                                                this.enabled = r;
                                            }
                                            if let Some(p) = apply_privacy {
                                                this.privacy.enabled = p;
                                            }
                                            if apply_default_model.is_some() || apply_effort.is_some() {
                                                let dm = apply_default_model.clone();
                                                let ef = apply_effort;
                                                let _ = this.model.read(cx).core.config.update(move |c| {
                                                    if let Some(m) = dm {
                                                        c.defaults.provider = Some(m.provider);
                                                        c.defaults.model = Some(m.model);
                                                    }
                                                    if let Some(e) = ef {
                                                        c.defaults.reasoning_effort = e;
                                                    }
                                                });
                                                this.model.update(cx, |m, cx| m.config_changed(cx));
                                            }
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new(SharedString::from(format!("profile-del-{pi}")))
                                    .ghost()
                                    .xsmall()
                                    .icon(IconName::X)
                                    .on_click(move |_, _, cx| {
                                        this_del.update(cx, |this, cx| {
                                            if pi < this.profiles.len() {
                                                this.profiles.remove(pi);
                                            }
                                            cx.notify();
                                        });
                                    }),
                            ),
                    )
                    .into_any_element()
            })
            .collect();
        card(cx)
            .child(
                v_flex()
                    .gap_2()
                    .child(setting_row(
                        ::djg_l10n::t!("模型方案"),
                        ::djg_l10n::t!("把当前的规划/执行模型配对、任务路由和脱敏开关保存为方案，随时一键切换。"),
                        Button::new("profile-save")
                            .small()
                            .outline()
                            .icon(IconName::Plus)
                            .label(::djg_l10n::t!("存为方案"))
                            .on_click({
                                let this = this.clone();
                                move |_, _, cx| {
                                    this.update(cx, |this, cx| {
                                        let cfg = this.model.read(cx).core.config.get();
                                        let default_model = match (&cfg.defaults.provider, &cfg.defaults.model) {
                                            (Some(p), Some(m)) if !p.is_empty() && !m.is_empty() => {
                                                Some(ModelRef::new(p.clone(), m.clone()))
                                            }
                                            _ => None,
                                        };
                                        let idx = this.profiles.len() + 1;
                                        this.profiles.push(ModelProfile {
                                            id: format!("profile-{idx}"),
                                            name: ::djg_l10n::t!("方案 {n}"; n: idx),
                                            default_model,
                                            reasoning_effort: Some(cfg.defaults.reasoning_effort),
                                            plan: Some(this.plan.clone()),
                                            routing_enabled: Some(this.enabled),
                                            privacy_enabled: Some(this.privacy.enabled),
                                            updated_at: Some(chrono::Utc::now()),
                                            ..Default::default()
                                        });
                                        cx.notify();
                                    });
                                }
                            }),
                        cx,
                    ))
                    .children(rows),
            )
            .into_any_element()
    }

    // ---- 画 ----------------------------------------------------------------------------------

    fn model_text(&self, candidate: &ModelRef, cx: &App) -> String {
        let model = self.model.read(cx);
        match model.provider(&candidate.provider) {
            Some(provider) => match provider.model(&candidate.model) {
                Some(info) => format!("{} · {}", info.display_name(), provider.name),
                None => candidate.label(),
            },
            None => candidate.label(),
        }
    }

    /// 候选旁边的标签：在本机、已经不在设置里、还没填密钥。
    fn badges(&self, candidate: &ModelRef, cx: &App) -> Vec<AnyElement> {
        let model = self.model.read(cx);
        let Some(provider) = model.provider(&candidate.provider) else {
            return vec![tag(Tone::Bad, ::djg_l10n::t!("服务商已不在设置里"), cx).into_any_element()];
        };
        let mut badges = Vec::new();
        if provider.model(&candidate.model).is_none() {
            badges.push(tag(Tone::Bad, ::djg_l10n::t!("模型已不在设置里"), cx).into_any_element());
        }
        if is_local(provider) {
            badges.push(tag(Tone::Good, ::djg_l10n::t!("本机"), cx).into_any_element());
        } else if provider.api_key.is_none() {
            badges.push(tag(Tone::Warn, ::djg_l10n::t!("还没填 API Key"), cx).into_any_element());
        }
        badges
    }

    fn candidate_row(&self, kind: TaskKind, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let candidate = self.slot(kind).models[index].clone();
        let count = self.slot(kind).models.len();
        let id = |what: &str| SharedString::from(format!("route-{}-{what}-{index}", kind.code()));
        let text = self.model_text(&candidate, cx);
        let tip = SharedString::from(text.clone());
        h_flex()
            .gap_2()
            .items_center()
            .py_1()
            .child(
                div()
                    .w(px(18.))
                    .flex_shrink_0()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child((index + 1).to_string()),
            )
            .child(
                div()
                    .id(id("label"))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .child(text),
            )
            .children(self.badges(&candidate, cx))
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_0p5()
                    .child({
                        let this = this.clone();
                        Button::new(id("up"))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ArrowUp)
                            .disabled(index == 0)
                            .tooltip(::djg_l10n::t!("提前：先试它"))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.move_up(kind, index, cx)))
                    })
                    .child({
                        let this = this.clone();
                        Button::new(id("down"))
                            .ghost()
                            .xsmall()
                            .icon(IconName::ArrowDown)
                            .disabled(index + 1 >= count)
                            .tooltip(::djg_l10n::t!("靠后：后试它"))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.move_up(kind, index + 1, cx)))
                    })
                    .child(
                        Button::new(id("remove"))
                            .ghost()
                            .xsmall()
                            .icon(IconName::X)
                            .tooltip(::djg_l10n::t!("从候选里去掉"))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.remove(kind, index, cx))),
                    ),
            )
            .into_any_element()
    }

    fn effort_pick(&self, kind: TaskKind, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let current = self.slot(kind).effort;
        let choose = |value: Option<ReasoningEffort>| -> Pick {
            let this = this.clone();
            Rc::new(move |_: &mut Window, cx: &mut App| this.update(cx, |this, cx| this.set_effort(kind, value, cx)))
        };
        let label = |value: Option<ReasoningEffort>| match value {
            None => ::djg_l10n::t!("思考强度：沿用会话的").to_string(),
            Some(effort) => effort.label().to_string(),
        };
        let mut items = vec![(label(None), current.is_none(), choose(None))];
        for effort in ReasoningEffort::ALL {
            items.push((label(Some(effort)), current == Some(effort), choose(Some(effort))));
        }
        dropdown(SharedString::from(format!("route-{}-effort", kind.code())), label(current), items).into_any_element()
    }

    fn rule_card(&self, kind: TaskKind, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let slot = self.slot(kind);
        let full = slot.models.len() >= MAX_CANDIDATES;
        let rows: Vec<AnyElement> = (0..slot.models.len()).map(|index| self.candidate_row(kind, index, cx)).collect();
        let picker = (!full).then(|| {
            let trigger = Button::new(SharedString::from(format!("route-{}-add", kind.code())))
                .small()
                .outline()
                .icon(IconName::Plus)
                .label(::djg_l10n::t!("添加候选"))
                .dropdown_caret(true);
            ModelPicker::new(
                SharedString::from(format!("route-{}-picker", kind.code())),
                &self.model,
                trigger,
                None,
                move |choice, window, cx| {
                    let Some(choice) = choice else { return };
                    let added = this.update(cx, |this, cx| this.add(kind, choice, cx));
                    if let Err(e) = added {
                        kit::warn(window, cx, e);
                    }
                },
            )
            .anchor(Anchor::TopLeft)
        });
        card(cx)
            .gap_2()
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .justify_between()
                    .child(
                        v_flex()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().font_semibold().child(kind.label()))
                            .child(note(kind.description(), cx)),
                    )
                    .child(div().flex_shrink_0().child(self.effort_pick(kind, cx))),
            )
            .children(rows)
            .when(slot.models.is_empty(), |card| {
                card.child(note(::djg_l10n::t!("还没有候选：这种任务不路由，用会话自己选的模型。"), cx))
            })
            .children(picker)
            .into_any_element()
    }
}

impl Render for RoutingManager {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let revision = self.model.read(cx).core.config.get().routing.revision;
        let cards: Vec<AnyElement> = TaskKind::ALL.into_iter().map(|kind| self.rule_card(kind, cx)).collect();
        let plan_card = self.plan_card(cx);
        let groups_card = self.groups_card(cx);
        let multi_keys_card = self.multi_keys_card(cx);
        let privacy_card = self.privacy_card(cx);
        let profiles_card = self.profiles_card(cx);
        let body = v_flex()
            .gap_4()
            .pr_2()
            .child(plan_card)
            .child(groups_card)
            .children(multi_keys_card)
            .child(privacy_card)
            .child(profiles_card)
            .child(card(cx).child(setting_row(
                ::djg_l10n::t!("启用任务路由"),
                ::djg_l10n::t!("关着的时候，所有对话都按各自选的模型走。"),
                Switch::new("routing-enabled").checked(self.enabled).on_change({
                    let this = this.clone();
                    move |on, _, cx| {
                        let on = *on;
                        this.update(cx, |this, cx| this.set_enabled(on, cx))
                    }
                }),
                cx,
            )))
            .child(
                v_flex()
                    .gap_1()
                    .child(hint(
                        ::djg_l10n::t!("输入框上标了任务类型的那一条消息，按下面的规则选模型：候选按顺序试，第一个过得了所有关的就用它。"),
                        cx,
                    ))
                    .child(note(
                        ::djg_l10n::t!("· 要过的关：服务商协议、API Key、是否支持工具和图片、上下文放不放得下、预算，以及数据接收方的限制。"),
                        cx,
                    ))
                    .child(note(
                        ::djg_l10n::t!("· 项目或会话限定在本机的，绝不会路由到云端；换了服务商的会话，发送前要你确认。"),
                        cx,
                    ))
                    .child(note(
                        ::djg_l10n::t!("· 只在两轮之间换模型；每次都在对话里留一条记录，写明规则的版本和跳过了谁。当前规则第 {revision} 版。"; revision: revision),
                        cx,
                    )),
            )
            .children((!self.problems.is_empty()).then(|| {
                let text = ::djg_l10n::t!(
                    "配置文件里的规则有问题：{list}。保存时会按下面显示的内容整理。";
                    list: self.problems.join(::djg_l10n::t!("；"))
                );
                div().text_sm().text_color(cx.theme().warning).child(text)
            }))
            .children(cards);
        v_flex()
            .p_4()
            .gap_3()
            .h(px(640.))
            .child(div().id("routing-scroll").flex_1().min_h_0().overflow_y_scrollbar().child(body))
            .child(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("routing-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("routing-save").primary().label(::djg_l10n::t!("保存")).on_click(
                        move |_, window, cx| {
                            let saved = this.update(cx, |this, cx| this.commit(cx));
                            match saved {
                                Ok(()) => {
                                    kit::ok(window, cx, ::djg_l10n::t!("已保存"));
                                    window.close_dialog(cx);
                                }
                                Err(e) => kit::fail(window, cx, e),
                            }
                        },
                    )),
            )
    }
}

#[cfg(test)]
mod tests {
    use djg_core::{MAX_CANDIDATES, ModelRef, Outcome, RoutingConfig, TaskKind};
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{RoutingManager, index_of, summary};
    use crate::routing_bar::fixture::{World, flash, llama, llama2, pro, rule, world};
    use crate::testkit::{draw, open};

    /// 从没配过任务路由的现场。
    fn blank(cx: &mut TestAppContext) -> World {
        let w = world(cx);
        w.configure(cx, |c| c.routing = RoutingConfig::default());
        w
    }

    fn dialog(cx: &mut TestAppContext, w: &World) -> (AnyWindowHandle, Entity<RoutingManager>) {
        let model = w.model.clone();
        let (window, view) = open(cx, move |_, cx| cx.new(|cx| RoutingManager::new(model, cx)));
        cx.run_until_parked();
        draw(cx, window);
        (window, view)
    }

    fn commit(cx: &mut TestAppContext, view: &Entity<RoutingManager>) -> Result<(), String> {
        view.update(cx, |v, cx| v.commit(cx))
    }

    fn saved(w: &World) -> RoutingConfig {
        w.core.config.get().routing.clone()
    }

    /// 输入框上的预览现在选中的模型。
    fn chosen_model(w: &World, cx: &mut TestAppContext) -> ModelRef {
        match w.model.read_with(cx, |m, _| m.route_preview()).expect("a task kind is marked").outcome {
            Ok(Outcome::Chosen(choice)) => choice.model,
            other => panic!("expected a choice, got {other:?}"),
        }
    }

    fn summary_of(w: &World, cx: &mut TestAppContext) -> String {
        w.model.read_with(cx, |m, _| summary(m))
    }

    #[gpui_kit::test]
    fn 规则存进配置每改一次版本加一只切开关不加版本(cx: &mut TestAppContext) {
        let w = blank(cx);
        let (window, view) = dialog(cx, &w);
        view.update(cx, |v, cx| {
            v.add(TaskKind::Plan, pro(), cx).unwrap();
            v.add(TaskKind::Plan, llama(), cx).unwrap();
            v.set_effort(TaskKind::Plan, Some(djg_core::ReasoningEffort::Max), cx);
            v.set_enabled(true, cx);
        });
        draw(cx, window);
        commit(cx, &view).unwrap();
        let first = saved(&w);
        assert_eq!((first.enabled, first.revision), (true, 1));
        assert_eq!(first.rules, [rule(TaskKind::Plan, Some(djg_core::ReasoningEffort::Max), &[pro(), llama()])]);
        // 输入框上的任务类型按钮跟着出现
        assert_eq!(w.model.read_with(cx, |m, _| m.routable_kinds()), [TaskKind::Plan]);

        // 重新打开：看到的就是存下的
        let (_, again) = dialog(cx, &w);
        again.read_with(cx, |v, _| {
            assert!(v.enabled && v.problems.is_empty());
            assert_eq!(v.slots[index_of(TaskKind::Plan)].models, [pro(), llama()]);
        });
        // 只切开关：规则没变，版本不变；关掉之后任务类型按钮没有了
        again.update(cx, |v, cx| v.set_enabled(false, cx));
        commit(cx, &again).unwrap();
        assert_eq!((saved(&w).enabled, saved(&w).revision), (false, 1));
        assert!(w.model.read_with(cx, |m, _| m.routable_kinds()).is_empty());
        // 调换候选的先后：规则变了，版本加一
        again.update(cx, |v, cx| {
            v.set_enabled(true, cx);
            v.move_up(TaskKind::Plan, 1, cx);
        });
        commit(cx, &again).unwrap();
        let second = saved(&w);
        assert_eq!((second.enabled, second.revision), (true, 2));
        assert_eq!(second.rules[0].models, [llama(), pro()]);
        // 什么都没改再存一次：版本不动
        commit(cx, &again).unwrap();
        assert_eq!(saved(&w), second);
    }

    #[gpui_kit::test]
    fn 同一个模型不能加两次候选最多三个(cx: &mut TestAppContext) {
        let w = blank(cx);
        let (window, view) = dialog(cx, &w);
        view.update(cx, |v, cx| {
            v.add(TaskKind::Edit, pro(), cx).unwrap();
            assert!(v.add(TaskKind::Edit, pro(), cx).is_err(), "twice is refused");
            v.add(TaskKind::Edit, llama(), cx).unwrap();
            v.add(TaskKind::Edit, llama2(), cx).unwrap();
            assert!(v.add(TaskKind::Edit, flash(), cx).is_err(), "a fourth is refused");
            // 另一种任务不受影响，同一个模型可以出现在不同任务里
            v.add(TaskKind::Review, pro(), cx).unwrap();
        });
        draw(cx, window);
        commit(cx, &view).unwrap();
        let routing = saved(&w);
        assert_eq!(routing.rule(TaskKind::Edit).unwrap().models.len(), MAX_CANDIDATES);
        assert_eq!(routing.rule(TaskKind::Review).unwrap().models, [pro()]);
        assert!(routing.check().is_empty());
    }

    #[gpui_kit::test]
    fn 去掉中间的候选其余的顺序不变(cx: &mut TestAppContext) {
        let w = blank(cx);
        w.configure(cx, |c| {
            c.routing = c.routing.updated(true, vec![rule(TaskKind::Plan, None, &[pro(), llama(), llama2()])])
        });
        let (_, view) = dialog(cx, &w);
        view.update(cx, |v, cx| {
            // 序号越界什么都不做，排在最前面的没有「再往前」
            v.remove(TaskKind::Plan, 7, cx);
            v.move_up(TaskKind::Plan, 0, cx);
            v.move_up(TaskKind::Plan, 7, cx);
            assert_eq!(v.slots[index_of(TaskKind::Plan)].models, [pro(), llama(), llama2()]);
            v.remove(TaskKind::Plan, 1, cx);
        });
        commit(cx, &view).unwrap();
        assert_eq!(saved(&w).rules, [rule(TaskKind::Plan, None, &[pro(), llama2()])]);
    }

    #[gpui_kit::test]
    fn 保存规则后输入框上的预览立刻跟着变(cx: &mut TestAppContext) {
        let w = world(cx);
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        assert_eq!(chosen_model(&w, cx), pro());
        // 在对话框里把排第一的候选去掉再保存：输入框上的预览不用等别的动静，马上换成新的第一个
        let (_, view) = dialog(cx, &w);
        view.update(cx, |v, cx| v.remove(TaskKind::Plan, 0, cx));
        commit(cx, &view).unwrap();
        assert_eq!(chosen_model(&w, cx), llama());
    }

    #[gpui_kit::test]
    fn 去掉最后一个候选这种任务就没有规则了(cx: &mut TestAppContext) {
        let w = blank(cx);
        w.configure(cx, |c| {
            c.routing = c
                .routing
                .updated(true, vec![rule(TaskKind::Plan, None, &[pro()]), rule(TaskKind::Summarize, None, &[llama()])])
        });
        let (_, view) = dialog(cx, &w);
        view.update(cx, |v, cx| v.remove(TaskKind::Plan, 0, cx));
        commit(cx, &view).unwrap();
        let routing = saved(&w);
        assert_eq!(routing.rules, [rule(TaskKind::Summarize, None, &[llama()])]);
        assert_eq!(routing.revision, 2);
        assert!(routing.rule(TaskKind::Plan).is_none(), "no half-empty rule is left behind");
        assert_eq!(w.model.read_with(cx, |m, _| m.routable_kinds()), [TaskKind::Summarize]);
    }

    #[gpui_kit::test]
    fn 配置文件里手写得不对的规则打开时列出保存时整理(cx: &mut TestAppContext) {
        let w = blank(cx);
        w.configure(cx, |c| {
            c.routing = RoutingConfig {
                enabled: true,
                revision: 4,
                rules: vec![
                    // 五个候选（有重复）、重复的任务、没有候选的任务
                    rule(TaskKind::Plan, None, &[pro(), pro(), llama(), llama2(), flash()]),
                    rule(TaskKind::Plan, None, &[llama()]),
                    rule(TaskKind::Edit, None, &[]),
                ],
            }
        });
        assert!(saved(&w).check().len() >= 3);
        let (window, view) = dialog(cx, &w);
        view.read_with(cx, |v, _| {
            assert!(v.problems.len() >= 3, "{:?}", v.problems);
            // 对话框里先显示整理好的样子：同一任务取第一条、候选去重并截到上限
            assert_eq!(v.slots[index_of(TaskKind::Plan)].models, [pro(), llama(), llama2()]);
            assert!(v.slots[index_of(TaskKind::Edit)].models.is_empty());
        });
        draw(cx, window);
        assert!(summary_of(&w, cx).len() > 10);
        commit(cx, &view).unwrap();
        let routing = saved(&w);
        assert!(routing.check().is_empty(), "{:?}", routing.check());
        assert_eq!(routing.rules, [rule(TaskKind::Plan, None, &[pro(), llama(), llama2()])]);
        assert_eq!(routing.revision, 5);
    }

    #[gpui_kit::test]
    fn 写得不对的规则保存失败配置原样不动(cx: &mut TestAppContext) {
        let w = blank(cx);
        let (_, view) = dialog(cx, &w);
        // 界面上加不出重复的候选，直接把状态写成重复的，保存要把关
        view.update(cx, |v, cx| {
            v.slots[index_of(TaskKind::Plan)].models = vec![pro(), pro()];
            cx.notify();
        });
        let before = saved(&w);
        assert!(commit(cx, &view).is_err());
        assert_eq!(saved(&w), before);
    }

    #[gpui_kit::test]
    fn 摘要随开关和规则变化候选的状态画得出来(cx: &mut TestAppContext) {
        let w = blank(cx);
        let off_empty = summary_of(&w, cx);
        w.configure(cx, |c| c.routing = c.routing.updated(true, Vec::new()));
        let on_empty = summary_of(&w, cx);
        w.configure(cx, |c| c.routing = c.routing.updated(true, vec![rule(TaskKind::Plan, None, &[pro()])]));
        let on_one = summary_of(&w, cx);
        w.configure(cx, |c| c.routing = c.routing.updated(false, c.routing.rules.clone()));
        let off_one = summary_of(&w, cx);
        let all = [&off_empty, &on_empty, &on_one, &off_one];
        for (i, a) in all.iter().enumerate() {
            assert!(!a.is_empty());
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
        assert!(on_one.contains('1'), "the number of configured kinds shows: {on_one}");

        // 候选里有已经不在设置里的服务商、模型，没填密钥的云端服务商、本机服务商：各有各的标签，都画得出来
        w.configure(cx, |c| {
            c.routing = c.routing.updated(
                true,
                vec![rule(TaskKind::Plan, None, &[pro(), llama(), djg_core::ModelRef::new("gone", "x")])],
            )
        });
        w.core.config.credentials().remove("deepseek").unwrap();
        w.configure(cx, |_| {});
        let (window, view) = dialog(cx, &w);
        let badges = view.read_with(cx, |v, cx| {
            [pro(), llama(), djg_core::ModelRef::new("gone", "x"), djg_core::ModelRef::new("ollama", "nope")]
                .map(|candidate| v.badges(&candidate, cx).len())
        });
        assert_eq!(badges, [1, 1, 1, 2], "key missing / local / provider gone / model gone and local");
        draw(cx, window);
    }
}
