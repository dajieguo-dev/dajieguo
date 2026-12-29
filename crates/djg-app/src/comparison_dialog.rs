//! 多模型比较：选一条自己发的消息，把当时的上下文原样发给 2 到 3 个模型，并排看各家的回答。
//!
//! 开始之前先核对：发什么、发给谁、最多花多少、哪些模型现在发不了；全部核对通过、预算全部预留成功之后才一起开始。
//! 候选没有工具，不会动任何文件；选中的方案只会变成输入框里的草稿，真正的改动照常走工具审批。
//! 发什么、能不能发、怎么算钱都在引擎里（`djg_core::comparison`），这里只负责显示和收集用户的选择。

use std::collections::HashMap;

use chrono::DateTime;
use djg_core::ModelRef;
use djg_core::billing::Money;
use djg_core::comparison::{
    ComparisonError, ComparisonState, Draft, MAX_TARGETS, MIN_TARGETS, Plan, Scope, TargetPlan, TargetState,
    TargetStatus,
};
use djg_plugins::billing::RequestRow;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{InputEvent, Textarea, TextareaState};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::text::TextView;

use crate::cost_center::{money, state_label};
use crate::kit::{self, Segmented, card, hint, note, tag};
use crate::model::Model;
use crate::modelpicker::ModelPicker;
use crate::prelude::*;
use crate::routing_bar::{cost_text, money_text};
use crate::theme::{Tone, tone_solid};

/// 发送范围的三档，顺序和下拉里的一致。
const SCOPES: [Scope; 3] = [Scope::Full, Scope::Recent, Scope::Question];

/// 在会话 `session` 里，对 `seq` 号用户消息打开多模型比较。
pub fn open(model: Entity<Model>, session: String, seq: u64, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| ComparisonDialog::new(model, session, seq, window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("多模型比较")))
            .w(px(980.))
            .h(px(700.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

enum Stage {
    /// 选范围、任务标准和模型，核对之后开始。
    Setup,
    /// 看某一次比较（编号）。
    Run(String),
}

struct ComparisonDialog {
    model: Entity<Model>,
    session: String,
    seq: u64,
    stage: Stage,

    scope: Scope,
    images: bool,
    criteria: Entity<TextareaState>,
    targets: Vec<ModelRef>,
    /// 用户已经逐个确认过「内容要发给新的接收方」的模型。
    confirmed: Vec<ModelRef>,
    /// 按现在的设置核对的结果；出错时是错误本身，界面照常显示，只是不能开始。
    plan: Result<Plan, ComparisonError>,
    /// 点「开始比较」被引擎拒绝的原因（核对之后设置或预算又变了）。
    refused: Option<String>,
    /// 这条消息以前比较过的记录，新的在前。
    earlier: Vec<ComparisonState>,

    /// 正在看的那次比较。
    state: Option<ComparisonState>,
    /// 各路请求在账本里的记录（按请求编号），用来显示费用。
    costs: HashMap<String, RequestRow>,
    /// 取账本记录时各路的状态：没变就不必再查库。
    statuses: Vec<TargetStatus>,
    /// 已经处理到 `Model::comparisons_rev` 的哪一次。
    seen: u64,
}

impl ComparisonDialog {
    fn new(model: Entity<Model>, session: String, seq: u64, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let criteria = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(3)
                .placeholder(::djg_l10n::t!("例如：只改一个文件、先说明风险、不超过 20 行"))
        });
        cx.subscribe(&criteria, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.changed(cx);
            }
        })
        .detach();
        cx.observe(&model, |this, _, cx| this.on_model(cx)).detach();
        let (targets, seen) = {
            let m = model.read(cx);
            (default_targets(m, &session), m.comparisons_rev)
        };
        let mut this = Self {
            model,
            session,
            seq,
            stage: Stage::Setup,
            scope: Scope::default(),
            // 图片会发给每个候选的服务商：默认不发，要发由用户勾选
            images: false,
            criteria,
            targets,
            confirmed: Vec::new(),
            plan: Err(ComparisonError::Targets),
            refused: None,
            earlier: Vec::new(),
            state: None,
            costs: HashMap::new(),
            statuses: Vec::new(),
            seen,
        };
        this.reload_earlier(cx);
        this.replan(cx);
        this
    }

    // ---- 设置 ----

    fn harness(&self, cx: &App) -> djg_core::Harness {
        self.model.read(cx).core.harness.clone()
    }

    fn draft(&self, cx: &App) -> Draft {
        Draft {
            session: self.session.clone(),
            question_seq: self.seq,
            scope: self.scope,
            images: self.images,
            criteria: self.criteria.read(cx).value().to_string(),
            targets: self.targets.clone(),
        }
    }

    /// 按现在的设置重新核对一遍。
    fn replan(&mut self, cx: &mut Context<Self>) {
        let draft = self.draft(cx);
        self.plan = self.harness(cx).plan_comparison(&draft);
        cx.notify();
    }

    /// 用户改了设置：上一次被拒绝的原因作废，重新核对。
    fn changed(&mut self, cx: &mut Context<Self>) {
        self.refused = None;
        self.replan(cx);
    }

    fn reload_earlier(&mut self, cx: &App) {
        let mut earlier: Vec<_> = self
            .harness(cx)
            .comparisons_for(&self.session)
            .into_iter()
            .filter(|s| s.question_seq == self.seq)
            .collect();
        earlier.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        self.earlier = earlier;
    }

    fn set_targets(&mut self, targets: Vec<ModelRef>, cx: &mut Context<Self>) {
        self.confirmed.retain(|m| targets.contains(m));
        self.targets = targets;
        self.changed(cx);
    }

    fn add(&mut self, model: ModelRef, window: &mut Window, cx: &mut Context<Self>) {
        if self.targets.contains(&model) {
            kit::warn(window, cx, ::djg_l10n::t!("已经选了这个模型。"));
            return;
        }
        if self.targets.len() >= MAX_TARGETS {
            return;
        }
        let mut targets = self.targets.clone();
        targets.push(model);
        self.set_targets(targets, cx);
    }

    fn remove(&mut self, ix: usize, cx: &mut Context<Self>) {
        if ix >= self.targets.len() {
            return;
        }
        let mut targets = self.targets.clone();
        targets.remove(ix);
        self.set_targets(targets, cx);
    }

    fn confirm(&mut self, model: &ModelRef, on: bool, cx: &mut Context<Self>) {
        self.confirmed.retain(|m| m != model);
        if on {
            self.confirmed.push(model.clone());
        }
        cx.notify();
    }

    /// 现在为什么还不能开始；`None` 就是可以。
    fn why_not(&self) -> Option<String> {
        let Ok(plan) = &self.plan else { return Some(::djg_l10n::t!("先解决上面的问题。").to_owned()) };
        if self.targets.len() < MIN_TARGETS {
            return Some(::djg_l10n::t!("至少要选 {min} 个模型。"; min: MIN_TARGETS));
        }
        if plan.targets.iter().any(|t| !t.ready()) {
            return Some(::djg_l10n::t!("有模型现在不能用，先移除它或换一个。").to_owned());
        }
        if plan.targets.iter().any(|t| t.needs_confirmation && !self.confirmed.contains(&t.model)) {
            return Some(::djg_l10n::t!("还要逐个确认新的接收方。").to_owned());
        }
        None
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        let draft = self.draft(cx);
        match self.harness(cx).start_comparison(&draft, &self.confirmed) {
            Ok(id) => {
                self.refused = None;
                self.reload_earlier(cx);
                self.open_run(id, cx);
            }
            Err(e) => {
                self.refused = Some(e.to_string());
                self.replan(cx);
            }
        }
    }

    // ---- 结果 ----

    fn open_run(&mut self, id: String, cx: &mut Context<Self>) {
        self.stage = Stage::Run(id);
        self.statuses.clear();
        self.costs.clear();
        self.refresh(cx);
    }

    fn on_model(&mut self, cx: &mut Context<Self>) {
        let rev = self.model.read(cx).comparisons_rev;
        if rev == self.seen {
            return;
        }
        self.seen = rev;
        if matches!(self.stage, Stage::Run(_)) {
            self.refresh(cx);
        }
    }

    /// 重新向引擎要这次比较的进展；某一路的状态变了（结束、取消）才去账本取费用。
    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Stage::Run(id) = &self.stage else { return };
        let (harness, workbench) = {
            let m = self.model.read(cx);
            (m.core.harness.clone(), m.core.workbench.clone())
        };
        let state = harness.comparison(id);
        let statuses: Vec<TargetStatus> = state.iter().flat_map(|s| s.targets.iter().map(|t| t.status)).collect();
        let unknown = state.iter().any(|s| s.targets.iter().any(|t| !self.costs.contains_key(&t.request_id)));
        if statuses != self.statuses || unknown {
            self.costs = workbench
                .comparison_requests(id)
                .unwrap_or_default()
                .into_iter()
                .map(|row| (row.request_id.clone(), row))
                .collect();
            self.statuses = statuses;
        }
        self.state = state;
        cx.notify();
    }

    fn stop(&self, target: Option<usize>, cx: &App) {
        if let Stage::Run(id) = &self.stage {
            self.harness(cx).cancel_comparison(id, target);
        }
    }

    /// 回到设置，沿用刚才看的那次比较的范围、任务标准和模型；新的接收方要重新确认。
    fn again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(state) = self.state.clone() {
            self.scope = state.scope;
            self.images = state.images;
            self.targets = state.targets.iter().map(|t| t.model.clone()).collect();
            self.criteria.update(cx, |input, cx| input.set_value(state.criteria.clone(), window, cx));
        }
        self.confirmed.clear();
        self.refused = None;
        self.stage = Stage::Setup;
        self.reload_earlier(cx);
        self.replan(cx);
    }

    /// 选用某一路的回答：只放进输入框当草稿，什么都不自动发。
    fn choose(&self, text: String, window: &mut Window, cx: &mut App) {
        let session = self.session.clone();
        self.model.update(cx, |m, cx| m.restore_draft(&session, text, cx));
        kit::ok(window, cx, ::djg_l10n::t!("已放进输入框，确认后再发送；真正的改动仍会照常走工具审批。"));
        window.close_dialog(cx);
    }
}

// ---- 取数与文字 -------------------------------------------------------------------------------

/// 默认比较的两个模型：会话现在用的，加上同一个服务商的另一个模型（没有就换一个能用的服务商）。
fn default_targets(m: &Model, session: &str) -> Vec<ModelRef> {
    let mut out: Vec<ModelRef> = Vec::new();
    if let Ok(session) = m.core.harness.session(session) {
        out.extend(m.core.harness.resolve_model(&session.meta()));
    }
    let usable = |p: &&djg_core::ProviderConfig| p.api_key.is_some() || crate::model::is_local(p);
    let same = out.first().map(|current| current.provider.clone());
    let providers = m.providers();
    let ordered = providers
        .iter()
        .filter(|p| Some(&p.id) == same.as_ref())
        .chain(providers.iter().filter(|p| Some(&p.id) != same.as_ref()))
        .filter(usable);
    for provider in ordered {
        if out.len() >= MIN_TARGETS {
            break;
        }
        if let Some(info) =
            provider.models.iter().find(|info| !out.iter().any(|m| m.provider == provider.id && m.model == info.id))
        {
            out.push(ModelRef::new(&provider.id, &info.id));
        }
    }
    out
}

/// 「模型名 · 服务商名」。
fn model_name(m: &Model, target: &ModelRef) -> String {
    let Some(provider) = m.provider(&target.provider) else { return target.label() };
    let name = provider
        .models
        .iter()
        .find(|info| info.id == target.model)
        .map(|info| info.display_name().to_owned())
        .unwrap_or_else(|| target.model.clone());
    format!("{name} · {}", provider.name)
}

/// 内容会发到的地址（只有协议和域名，路径、查询参数、凭据都不带）。
fn host_of(m: &Model, target: &ModelRef) -> String {
    m.provider(&target.provider).map(|p| djg_plugins::redacted_origin(&p.base_url)).unwrap_or_default()
}

/// 各路最多要花的钱，同一币种加在一起；有的路没有估价就不计入。
fn total_cost(targets: &[TargetPlan]) -> Option<String> {
    let mut sums: Vec<Money> = Vec::new();
    for most in targets.iter().filter_map(|t| t.quote.at_most.as_ref()) {
        match sums.iter_mut().find(|sum| sum.currency == most.currency) {
            Some(sum) => sum.units += most.units,
            None => sums.push(most.clone()),
        }
    }
    (!sums.is_empty()).then(|| sums.iter().map(money_text).collect::<Vec<_>>().join(" + "))
}

/// 输入摘要只显示开头十二位：够用来核对两次比较发的是不是同样的内容。
fn short(digest: &str) -> String {
    digest.chars().take(12).collect()
}

fn status_tone(status: TargetStatus) -> Tone {
    match status {
        TargetStatus::Queued => Tone::Quiet,
        TargetStatus::Running => Tone::Info,
        TargetStatus::Done => Tone::Good,
        TargetStatus::Failed => Tone::Bad,
        TargetStatus::Cancelled => Tone::Warn,
    }
}

fn where_tag(local: bool, cx: &App) -> impl IntoElement {
    if local { tag(Tone::Good, ::djg_l10n::t!("本机"), cx) } else { tag(Tone::Quiet, ::djg_l10n::t!("云端"), cx) }
}

// ---- 画 ---------------------------------------------------------------------------------------

impl ComparisonDialog {
    fn setup(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let view = cx.entity();
        let plan = self.plan.as_ref().ok();
        let why_not = self.why_not();
        let blocked = why_not.is_some();

        let body = v_flex()
            .gap_4()
            .p_4()
            .child(hint(
                ::djg_l10n::t!(
                    "把这条消息连同当时的上下文原样发给 2 到 3 个模型，并排比较各家的回答。候选没有工具，不会动你的任何文件；选中的方案只会放进输入框当草稿。"
                ),
                cx,
            ))
            .when_some(self.plan.as_ref().err(), |col, e| col.child(banner(e.to_string(), Tone::Bad, cx)))
            .when_some(self.refused.clone(), |col, why| col.child(banner(why, Tone::Bad, cx)))
            .child(self.message_card(plan, cx))
            .child(self.content_card(plan, cx))
            .child(self.models_card(plan, cx))
            .when(!self.earlier.is_empty(), |col| col.child(self.earlier_card(cx)));

        let go = view.clone();
        let footer = h_flex()
            .gap_3()
            .items_center()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().child(note(why_not.unwrap_or_default(), cx)))
            .child(
                Button::new("cmp-cancel")
                    .outline()
                    .label(::djg_l10n::t!("取消"))
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .child(
                Button::new("cmp-start")
                    .primary()
                    .icon(IconName::Columns2)
                    .label(::djg_l10n::t!("开始比较"))
                    .disabled(blocked)
                    .on_click(move |_, _, cx| go.update(cx, |this, cx| this.start(cx))),
            );

        v_flex()
            .size_full()
            .min_h_0()
            .child(v_flex().id("cmp-setup-scroll").flex_1().min_h_0().overflow_y_scroll().child(body))
            .child(footer)
            .into_any_element()
    }

    /// 要比较的是哪条消息。
    fn message_card(&self, plan: Option<&Plan>, cx: &App) -> AnyElement {
        let question = plan.map(|p| p.question.clone()).unwrap_or_default();
        card(cx)
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(section_title(::djg_l10n::t!("要比较的消息")))
                    .when(plan.is_some_and(|p| p.local_only), |row| {
                        row.child(tag(Tone::Warn, ::djg_l10n::t!("只能发给本机的模型"), cx))
                    }),
            )
            .child(
                div().id("cmp-question").max_h(px(96.)).overflow_y_scroll().text_sm().child(if question.is_empty() {
                    "…".to_owned()
                } else {
                    question
                }),
            )
            .into_any_element()
    }

    /// 发给每个模型的内容：范围、图片、任务标准。
    fn content_card(&self, plan: Option<&Plan>, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let scope = SCOPES.iter().position(|s| *s == self.scope).unwrap_or(0);
        let picker = {
            let view = view.clone();
            Segmented::new("cmp-scope", SCOPES.map(Scope::label), scope).on_select(move |ix, _, cx| {
                let scope = SCOPES.get(*ix).copied().unwrap_or_default();
                view.update(cx, |this, cx| {
                    this.scope = scope;
                    this.changed(cx);
                })
            })
        };
        let images = plan.map_or(0, |p| p.omitted_images + usize::from(!p.attachments.is_empty()));
        let attachments = plan.map(|p| p.attachments.clone()).unwrap_or_default();
        let omitted = plan.map_or(0, |p| p.omitted_images);
        card(cx)
            .gap_2()
            .child(section_title(::djg_l10n::t!("发给每个模型的内容")))
            .child(h_flex().child(picker))
            .child(note(self.scope.description(), cx))
            .when(images > 0, |col| {
                let view = view.clone();
                col.child(
                    Checkbox::new("cmp-images")
                        .label(::djg_l10n::t!("同时发送图片"))
                        .checked(self.images)
                        .on_change(move |on, _, cx| {
                            let on = *on;
                            view.update(cx, |this, cx| {
                                this.images = on;
                                this.changed(cx);
                            })
                        }),
                )
                .child(div().pl_6().child(note(
                    if self.images {
                        ::djg_l10n::t!("图片会发给下面的每个模型，请确认它们都可以看到这些图片。").to_owned()
                    } else {
                        ::djg_l10n::t!("这条消息和前文里有 {n} 张图片；不勾选时一张也不发，原位只留一句说明。"; n: omitted)
                    },
                    cx,
                )))
            })
            .when(!attachments.is_empty(), |col| {
                let list = attachments
                    .iter()
                    .map(|a| ::djg_l10n::t!("{name}（{size}）"; name: a.name.clone(), size: kit::file_size(a.bytes)))
                    .collect::<Vec<_>>()
                    .join(::djg_l10n::t!("、"));
                col.child(note(::djg_l10n::t!("附件清单：{list}"; list: list), cx))
            })
            .when_some(plan, |col, plan| {
                col.child(note(
                    ::djg_l10n::t!(
                        "每个模型收到 {messages} 条消息，约 {tokens} token；输入摘要 {digest}（内容不变，摘要就不变）";
                        messages: plan.messages,
                        tokens: kit::tokens(plan.tokens),
                        digest: short(&plan.digest)
                    ),
                    cx,
                ))
            })
            .child(div().text_sm().font_medium().child(::djg_l10n::t!("任务标准（可选）")))
            .child(Textarea::new(&self.criteria))
            .child(note(::djg_l10n::t!("会和这条消息一起发给每个模型，也记在比较结果里。系统不会替你打分，哪个更好由你判断。"), cx))
            .into_any_element()
    }

    /// 要比较的模型，各自的接收方、预估费用、不能发的原因和新接收方的确认。
    fn models_card(&self, plan: Option<&Plan>, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let full = self.targets.len() >= MAX_TARGETS;
        let add = {
            let view = view.clone();
            ModelPicker::new(
                "cmp-add-model",
                &self.model,
                Button::new("cmp-add")
                    .small()
                    .outline()
                    .icon(IconName::Plus)
                    .label(::djg_l10n::t!("添加模型"))
                    .disabled(full),
                None,
                move |picked, window, cx| {
                    if let Some(picked) = picked {
                        view.update(cx, |this, cx| this.add(picked, window, cx));
                    }
                },
            )
            .ready_only()
        };
        let rows: Vec<AnyElement> = self
            .targets
            .iter()
            .enumerate()
            .map(|(ix, target)| {
                let target_plan = plan.and_then(|p| p.targets.iter().find(|t| &t.model == target));
                self.target_row(ix, target, target_plan, cx)
            })
            .collect();
        let total = plan.and_then(|p| total_cost(&p.targets));
        card(cx)
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(section_title(::djg_l10n::t!("比较的模型")))
                    .child(note(::djg_l10n::t!("已选 {n} / {max} 个"; n: self.targets.len(), max: MAX_TARGETS), cx))
                    .child(div().flex_1())
                    .child(add),
            )
            .children(rows)
            .when(self.targets.is_empty(), |col| col.child(note(::djg_l10n::t!("还没有选模型。"), cx)))
            .when_some(total, |col, total| {
                col.child(note(
                    ::djg_l10n::t!("全部合计最多约 {amount}（只是按输出上限估的，实际以账本为准）"; amount: total),
                    cx,
                ))
            })
            .into_any_element()
    }

    fn target_row(&self, ix: usize, target: &ModelRef, plan: Option<&TargetPlan>, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let view = cx.entity();
        let (name, host) = {
            let m = self.model.read(cx);
            (model_name(m, target), host_of(m, target))
        };
        let remove = {
            let view = view.clone();
            kit::icon_button(("cmp-remove", ix), IconName::X, ::djg_l10n::t!("移除"), move |_, _, cx| {
                view.update(cx, |this, cx| this.remove(ix, cx))
            })
        };
        let confirm = plan.filter(|p| p.ready() && p.needs_confirmation).map(|_| {
            let (view, target) = (view.clone(), target.clone());
            let checked = self.confirmed.contains(&target);
            v_flex()
                .gap_0p5()
                .child(
                    Checkbox::new(("cmp-confirm", ix))
                        .label(::djg_l10n::t!("确认把上面的内容发给 {host}"; host: host.clone()))
                        .checked(checked)
                        .on_change(move |on, _, cx| {
                            let on = *on;
                            let target = target.clone();
                            view.update(cx, |this, cx| this.confirm(&target, on, cx))
                        }),
                )
                .child(div().pl_6().child(note(
                    ::djg_l10n::t!(
                        "这个会话的内容以前没发给过这个接收方。只发上面这些，不带工具、项目记忆和项目说明。"
                    ),
                    cx,
                )))
        });
        v_flex()
            .gap_1p5()
            .p_3()
            .rounded(px(10.))
            .border_1()
            .border_color(theme.border)
            .child({
                let name_tip = SharedString::from(if name == target.model {
                    name.clone()
                } else {
                    format!("{name} ({})", target.model)
                });
                let host_tip = SharedString::from(host.clone());
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .id(("cmp-target-name", ix))
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .font_medium()
                            .tooltip(move |window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new(name_tip.clone()).build(window, cx)
                            })
                            .child(name),
                    )
                    .when_some(plan.filter(|p| !p.recipient.is_empty()), |row, p| row.child(where_tag(p.local, cx)))
                    .when(!host.is_empty(), |row| {
                        row.child(
                            div()
                                .id(("cmp-target-host", ix))
                                .min_w_0()
                                .truncate()
                                .tooltip(move |window, cx| {
                                    gpui_kit::component::tooltip::Tooltip::new(host_tip.clone()).build(window, cx)
                                })
                                .child(note(host.clone(), cx)),
                        )
                    })
                    .child(div().flex_1())
                    .child(remove)
            })
            .when_some(plan, |col, p| {
                col.when(p.ready(), |col| {
                    col.child(note(
                        ::djg_l10n::t!(
                            "收到约 {tokens} token，{cost}";
                            tokens: kit::tokens(p.input_tokens),
                            cost: cost_text(&p.quote)
                        ),
                        cx,
                    ))
                })
                .when(!p.ready(), |col| {
                    col.child(
                        h_flex()
                            .gap_1()
                            .flex_wrap()
                            .children(p.missing.iter().map(|missing| tag(Tone::Bad, missing.text(), cx))),
                    )
                })
            })
            .when_some(confirm, |col, confirm| col.child(confirm))
            .into_any_element()
    }

    /// 这条消息以前比较过的记录。
    fn earlier_card(&self, cx: &Context<Self>) -> AnyElement {
        let view = cx.entity();
        let rows = self.earlier.iter().enumerate().map(|(ix, state)| {
            let (id, view) = (state.id.clone(), view.clone());
            let models = {
                let m = self.model.read(cx);
                state.targets.iter().map(|t| model_name(m, &t.model)).collect::<Vec<_>>().join(::djg_l10n::t!("、"))
            };
            let when = DateTime::from_timestamp_millis(state.created_at).map(kit::rel_time).unwrap_or_default();
            h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_shrink_0().w(px(70.)).child(note(when, cx)))
                .child(div().flex_1().min_w_0().truncate().text_sm().child(models))
                .child(note(if state.finished() { ::djg_l10n::t!("已结束") } else { ::djg_l10n::t!("进行中") }, cx))
                .child(
                    Button::new(("cmp-earlier", ix))
                        .small()
                        .outline()
                        .label(::djg_l10n::t!("查看"))
                        .on_click(move |_, _, cx| view.update(cx, |this, cx| this.open_run(id.clone(), cx))),
                )
        });
        card(cx).gap_2().child(section_title(::djg_l10n::t!("这条消息以前的比较"))).children(rows).into_any_element()
    }

    // ---- 结果页 ----

    fn run(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let view = cx.entity();
        let Some(state) = self.state.clone() else {
            let back = view.clone();
            return v_flex()
                .size_full()
                .gap_3()
                .p_4()
                .child(hint(::djg_l10n::t!("找不到这次比较的记录。"), cx))
                .child(
                    h_flex().child(
                        Button::new("cmp-back")
                            .outline()
                            .label(::djg_l10n::t!("返回设置"))
                            .on_click(move |_, window, cx| back.update(cx, |this, cx| this.again(window, cx))),
                    ),
                )
                .into_any_element();
        };
        let finished = state.finished();
        let when = DateTime::from_timestamp_millis(state.created_at)
            .map(|t| t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_default();
        let columns: Vec<AnyElement> = (0..state.targets.len()).map(|ix| self.column(&state, ix, cx)).collect();

        let (stop_all, again) = (view.clone(), view.clone());
        let header = v_flex()
            .gap_1p5()
            .px_4()
            .pt_3()
            .pb_2()
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(tag(Tone::Info, state.scope.label(), cx))
                    .when(state.local_only, |row| row.child(tag(Tone::Warn, ::djg_l10n::t!("只能发给本机的模型"), cx)))
                    .child(note(
                        ::djg_l10n::t!(
                            "输入在 {when} 固定下来：{messages} 条消息，约 {tokens} token，摘要 {digest}";
                            when: when,
                            messages: state.messages,
                            tokens: kit::tokens(state.tokens),
                            digest: short(&state.digest)
                        ),
                        cx,
                    )),
            )
            .child(
                div().id("cmp-run-question").max_h(px(44.)).overflow_y_scroll().text_sm().child(state.question.clone()),
            )
            .when(!state.criteria.trim().is_empty(), |col| {
                col.child(note(::djg_l10n::t!("任务标准：{criteria}"; criteria: state.criteria.trim().to_owned()), cx))
            })
            .when(!state.attachments.is_empty(), |col| {
                col.child(note(::djg_l10n::t!("发送了 {n} 张图片"; n: state.attachments.len()), cx))
            })
            .when(state.omitted_images > 0, |col| {
                col.child(note(::djg_l10n::t!("有 {n} 张图片没有发送"; n: state.omitted_images), cx))
            })
            .children(state.notices.iter().map(|text| banner(text.clone(), Tone::Warn, cx)));

        let footer = h_flex()
            .gap_3()
            .items_center()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().child(note(
                ::djg_l10n::t!("各路互不影响；停止一路不会影响其他路。已经发出的请求仍可能产生费用，以账本为准。"),
                cx,
            )))
            .when(!finished, |row| {
                row.child(
                    Button::new("cmp-stop-all")
                        .outline()
                        .icon(IconName::OctagonX)
                        .label(::djg_l10n::t!("全部停止"))
                        .on_click(move |_, _, cx| stop_all.update(cx, |this, cx| this.stop(None, cx))),
                )
            })
            .child(
                Button::new("cmp-again")
                    .outline()
                    .label(::djg_l10n::t!("再比较一次"))
                    .on_click(move |_, window, cx| again.update(cx, |this, cx| this.again(window, cx))),
            )
            .child(
                Button::new("cmp-close")
                    .primary()
                    .label(::djg_l10n::t!("关闭"))
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            );

        v_flex()
            .size_full()
            .min_h_0()
            .child(header)
            .child(h_flex().flex_1().min_h_0().gap_3().px_4().pb_3().children(columns))
            .child(footer)
            .into_any_element()
    }

    /// 一路候选：名字、状态、指标、回答、本地检查和操作。
    fn column(&self, state: &ComparisonState, ix: usize, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let view = cx.entity();
        let target = &state.targets[ix];
        let (name, host) = {
            let m = self.model.read(cx);
            (model_name(m, &target.model), host_of(m, &target.model))
        };
        let finished = target.status.finished();
        let metrics = self.metrics(target);
        let checks = target.checks();
        let text = target.text.clone();
        let waiting = text.trim().is_empty();

        let body: AnyElement = if waiting {
            match target.status {
                TargetStatus::Queued | TargetStatus::Running => h_flex()
                    .gap_2()
                    .items_center()
                    .child(Spinner::new().xsmall().color(theme.primary))
                    .child(note(::djg_l10n::t!("等待回答…"), cx))
                    .into_any_element(),
                TargetStatus::Done | TargetStatus::Failed | TargetStatus::Cancelled => {
                    note(::djg_l10n::t!("没有回答内容。"), cx).into_any_element()
                }
            }
        } else {
            let id: SharedString = format!("cmp-{}-{ix}", state.id).into();
            div().text_sm().child(TextView::markdown(id, text.clone()).selectable(true)).into_any_element()
        };

        let (copy_text, pick_text) = (text.clone(), text.clone());
        let stop = view.clone();
        let pick = view.clone();
        let can_pick = target.status == TargetStatus::Done && !waiting;
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .gap_2()
            .p_3()
            .rounded(px(12.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().truncate().text_sm().font_semibold().child(name))
                    .child(tag(status_tone(target.status), target.status.label(), cx)),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(where_tag(target.local, cx))
                    .when(!host.is_empty(), |row| row.child(div().min_w_0().truncate().child(note(host, cx)))),
            )
            .when(!metrics.is_empty(), |col| {
                col.child(h_flex().gap_x_2().flex_wrap().children(metrics.into_iter().map(|text| note(text, cx))))
            })
            .child(
                v_flex()
                    .id(("cmp-text", ix))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_2()
                    .rounded(px(8.))
                    .bg(theme.muted.opacity(0.4))
                    .child(body),
            )
            .when_some(target.failure.clone().filter(|_| target.status != TargetStatus::Done), |col, why| {
                col.child(
                    h_flex()
                        .gap_1p5()
                        .items_start()
                        .child(
                            Icon::new(IconName::TriangleAlert)
                                .size_3p5()
                                .flex_shrink_0()
                                .text_color(tone_solid(Tone::Bad, dark)),
                        )
                        .child(div().min_w_0().text_xs().text_color(tone_solid(Tone::Bad, dark)).child(why)),
                )
            })
            .when(finished && !checks.is_empty(), |col| {
                col.child(v_flex().gap_0p5().children(checks.iter().map(|check| {
                    let (icon, tone) = if check.ok() {
                        (IconName::CircleCheck, Tone::Good)
                    } else {
                        (IconName::TriangleAlert, Tone::Warn)
                    };
                    h_flex()
                        .gap_1p5()
                        .items_center()
                        .child(Icon::new(icon).size_3p5().flex_shrink_0().text_color(tone_solid(tone, dark)))
                        .child(note(check.text(), cx))
                })))
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .when(!finished, |row| {
                        row.child(
                            Button::new(("cmp-stop", ix))
                                .small()
                                .outline()
                                .label(::djg_l10n::t!("停止"))
                                .on_click(move |_, _, cx| stop.update(cx, |this, cx| this.stop(Some(ix), cx))),
                        )
                    })
                    .when(!waiting, |row| {
                        row.child(
                            Button::new(("cmp-copy", ix))
                                .small()
                                .ghost()
                                .icon(IconName::Copy)
                                .label(::djg_l10n::t!("复制回答"))
                                .on_click(move |_, window, cx| {
                                    kit::copy(window, cx, &copy_text, ::djg_l10n::t!("回答"))
                                }),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new(("cmp-pick", ix))
                            .small()
                            .primary()
                            .label(::djg_l10n::t!("选用这个方案"))
                            .tooltip(::djg_l10n::t!("只放进输入框当草稿，不会自动发送；真正的改动仍走工具审批。"))
                            .disabled(!can_pick)
                            .on_click(move |_, window, cx| {
                                let text = pick_text.clone();
                                pick.update(cx, |this, cx| this.choose(text, window, cx))
                            }),
                    ),
            )
            .into_any_element()
    }

    /// 首字时间、用时、速度、用量和费用。
    fn metrics(&self, target: &TargetState) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(ms) = target.first_ms {
            out.push(::djg_l10n::t!("首字 {t}"; t: kit::duration_ms(u64::from(ms))));
        }
        if let Some(ms) = target.elapsed_ms.filter(|_| target.status.finished()) {
            out.push(::djg_l10n::t!("用时 {t}"; t: kit::duration_ms(u64::from(ms))));
        }
        if let Some(tps) = target.tokens_per_second() {
            out.push(format!("{} t/s", if tps >= 100. { format!("{tps:.0}") } else { format!("{tps:.1}") }));
        }
        if let Some(usage) = &target.usage {
            out.push(format!("↑{} ↓{}", kit::tokens(usage.input_tokens), kit::tokens(usage.output_tokens)));
        }
        if let Some(row) = self.costs.get(&target.request_id) {
            out.push(::djg_l10n::t!("费用 {cost}（{state}）"; cost: money(row), state: state_label(row)));
        }
        out
    }
}

fn section_title(text: &'static str) -> Div {
    div().text_sm().font_semibold().child(text)
}

/// 一条整行的提示：出错用红色，提醒用黄色。
fn banner(text: String, tone: Tone, cx: &App) -> Div {
    let dark = cx.theme().is_dark();
    let icon = match tone {
        Tone::Bad | Tone::Warn => IconName::TriangleAlert,
        _ => IconName::Info,
    };
    h_flex()
        .gap_2()
        .items_start()
        .child(Icon::new(icon).size_4().flex_shrink_0().text_color(tone_solid(tone, dark)))
        .child(div().min_w_0().text_sm().text_color(tone_solid(tone, dark)).child(text))
}

impl Render for ComparisonDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.stage {
            Stage::Setup => self.setup(cx),
            Stage::Run(_) => self.run(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use djg_core::billing::{Money, Quote};
    use djg_core::comparison::{Scope, TargetPlan, TargetStatus};
    use djg_core::{EventKind, FinishReason, Missing, ModelInfo, ModelRef, Part, Session};
    use djg_plugins::ProviderEntry;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Context, Entity, IntoElement, Render, TestAppContext, Window, div,
    };
    use serde_json::{Value, json};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::{ComparisonDialog, Stage, host_of, total_cost};
    use crate::routing_bar::fixture::{World, flash, pro, world};
    use crate::testkit::{dialog_open, draw, open};
    use gpui_kit::component::input::InputEvent;

    // ---- 假的模型服务 ----

    /// 本机的 OpenAI 兼容服务，按请求里的模型名回答：
    /// `bad` 回 401；`slow`、`slow2` 说一半就停着，直到放行或客户端断开；其他的说完一句话、给用量、正常结束。
    struct Fake {
        url: String,
        release: Arc<AtomicBool>,
        /// 收到的每个请求体。
        seen: Arc<Mutex<Vec<Value>>>,
    }

    fn fake() -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a local port");
        let url = format!("http://{}/v1", listener.local_addr().expect("local address"));
        let release = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (flag, log) = (release.clone(), seen.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                let (flag, log) = (flag.clone(), log.clone());
                std::thread::spawn(move || answer(stream, &flag, &log));
            }
        });
        Fake { url, release, seen }
    }

    fn read_body(stream: &mut TcpStream) -> String {
        let mut data = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).expect("read the request");
            assert!(n > 0, "the client closed before sending a request");
            data.extend_from_slice(&buf[..n]);
            let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
            let head = String::from_utf8_lossy(&data[..end]).to_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
            while data.len() < end + 4 + length {
                let n = stream.read(&mut buf).expect("read the body");
                assert!(n > 0, "the client closed in the middle of the body");
                data.extend_from_slice(&buf[..n]);
            }
            return String::from_utf8_lossy(&data[end + 4..end + 4 + length]).into_owned();
        }
    }

    fn event(value: Value) -> String {
        format!("data: {value}\n\n")
    }

    fn answer(mut stream: TcpStream, release: &AtomicBool, seen: &Mutex<Vec<Value>>) {
        let request: Value = serde_json::from_str(&read_body(&mut stream)).expect("the request body is JSON");
        let model = request["model"].as_str().unwrap_or_default().to_owned();
        seen.lock().unwrap().push(request);
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        if model == "bad" {
            let body = json!({"error": {"message": "invalid key", "type": "auth"}}).to_string();
            let _ = write!(
                stream,
                "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\
                 connection: close\r\n\r\n{body}",
                body.len()
            );
            return;
        }
        let _ = stream.write_all(head.as_bytes());
        let holds = model.starts_with("slow");
        let first = if holds { "Partial answer".to_owned() } else { "Hello from ".to_owned() };
        let _ = stream
            .write_all(event(json!({"choices":[{"index":0,"delta":{"role":"assistant","content":first}}]})).as_bytes());
        let _ = stream.flush();
        if holds {
            stream.set_read_timeout(Some(Duration::from_millis(30))).ok();
            let mut probe = [0u8; 16];
            while !release.load(Ordering::SeqCst) {
                match stream.read(&mut probe) {
                    Ok(0) => return,
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(_) => return,
                }
            }
        }
        for chunk in [
            json!({"choices":[{"index":0,"delta":{"content":model}}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7}}),
        ] {
            let _ = stream.write_all(event(chunk).as_bytes());
        }
        let _ = stream.write_all(b"data: [DONE]\n\n");
        let _ = stream.flush();
    }

    // ---- 场景 ----

    struct Rigged {
        w: World,
        fake: Fake,
        session: String,
        question: u64,
    }

    fn say(session: &Session, text: &str) -> u64 {
        session
            .append(EventKind::UserMessage {
                parts: vec![Part::text(text)],
                injected: false,
                queued_id: None,
                model: None,
            })
            .seq
    }

    fn reply(session: &Session, text: &str) {
        session.append(EventKind::AssistantMessage {
            text: text.into(),
            reasoning: None,
            tool_calls: vec![],
            usage: None,
            finish: FinishReason::Stop,
            model: None,
            provider_data: None,
            timing: None,
        });
    }

    fn provider(name: &str, url: &str, models: &[&str]) -> ProviderEntry {
        ProviderEntry {
            name: Some(name.into()),
            protocol: Some("openai-chat".into()),
            base_url: Some(url.into()),
            models: models.iter().map(|m| ModelInfo::new(*m)).collect(),
            ..Default::default()
        }
    }

    /// 一个有两轮对话的会话，加上：`fake`（本机的假服务，四个模型）、`nokey`（云端，没有密钥）。
    fn rigged(cx: &mut TestAppContext) -> Rigged {
        let w = world(cx);
        let fake = fake();
        let url = fake.url.clone();
        w.configure(cx, move |c| {
            c.providers.insert("fake".into(), provider("Fake", &url, &["ok", "slow", "slow2", "bad"]));
            let mut nokey = provider("No key", "https://nokey.invalid/v1", &["m"]);
            nokey.api_key_env = Some("DJG_P08_TEST_NO_SUCH_VARIABLE".into());
            c.providers.insert("nokey".into(), nokey);
        });
        let session = w.core.harness.new_session(w.dir.clone()).unwrap();
        say(&session, "先看看这个函数");
        reply(&session, "好的，它在每次调用时都会分配一个新的缓冲区。");
        let question = say(&session, "把它改成不分配内存");
        Rigged { session: session.id.clone(), w, fake, question }
    }

    fn dialog(cx: &mut TestAppContext, r: &Rigged) -> (AnyWindowHandle, Entity<ComparisonDialog>) {
        let (model, session, seq) = (r.w.model.clone(), r.session.clone(), r.question);
        let (window, view) =
            open(cx, move |window, cx| cx.new(|cx| ComparisonDialog::new(model, session, seq, window, cx)));
        cx.run_until_parked();
        draw(cx, window);
        (window, view)
    }

    fn fake_model(name: &str) -> ModelRef {
        ModelRef::new("fake", name)
    }

    fn targets(cx: &mut TestAppContext, view: &Entity<ComparisonDialog>, list: &[ModelRef]) {
        let list = list.to_vec();
        view.update(cx, |v, cx| v.set_targets(list, cx));
    }

    fn confirm_all(cx: &mut TestAppContext, view: &Entity<ComparisonDialog>) {
        view.update(cx, |v, cx| {
            for target in v.targets.clone() {
                v.confirm(&target, true, cx);
            }
        });
    }

    /// 等到条件成立；引擎在别的线程上跑，事件要隔一会儿才到界面。超时就把各路现在的样子写进报错。
    fn wait(
        cx: &mut TestAppContext,
        view: &Entity<ComparisonDialog>,
        what: &str,
        mut done: impl FnMut(&mut TestAppContext) -> bool,
    ) {
        for _ in 0..600 {
            // 界面把一帧之内到的事件攒成一批，那一帧的计时在测试里要手动拨表才会走
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let now = view.read_with(cx, |v, _| {
            v.state
                .as_ref()
                .map(|s| s.targets.iter().map(|t| (t.status, t.text.clone(), t.failure.clone())).collect::<Vec<_>>())
        });
        let engine = view.read_with(cx, |v, cx| match &v.stage {
            Stage::Run(id) => v
                .harness(cx)
                .comparison(id)
                .map(|s| s.targets.iter().map(|t| (t.status, t.text.clone(), t.failure.clone())).collect::<Vec<_>>()),
            Stage::Setup => None,
        });
        let rev = view.read_with(cx, |v, cx| (v.seen, v.model.read(cx).comparisons_rev));
        panic!("timed out waiting for: {what}; dialog: {now:?}; engine: {engine:?}; revs: {rev:?}");
    }

    fn statuses(cx: &mut TestAppContext, view: &Entity<ComparisonDialog>) -> Vec<TargetStatus> {
        view.read_with(cx, |v, _| v.state.iter().flat_map(|s| s.targets.iter().map(|t| t.status)).collect())
    }

    fn plan_targets(cx: &mut TestAppContext, view: &Entity<ComparisonDialog>) -> Vec<TargetPlan> {
        view.read_with(cx, |v, _| v.plan.as_ref().expect("the plan is fine").targets.clone())
    }

    // ---- 设置页 ----

    #[gpui_kit::test]
    fn 默认比较会话现在的模型和同一个服务商的另一个(cx: &mut TestAppContext) {
        let r = rigged(cx);
        let (_, view) = dialog(cx, &r);
        assert_eq!(view.read_with(cx, |v, _| v.targets.clone()), vec![flash(), pro()]);
        let plan = plan_targets(cx, &view);
        assert!(plan.iter().all(|t| t.ready() && !t.local), "both are ready cloud models: {plan:?}");
        // 会话本来就在往这个服务商发内容：同一个服务商的模型不用再确认
        assert!(plan.iter().all(|t| !t.needs_confirmation));
        assert_eq!(view.read_with(cx, |v, _| v.why_not()), None);
        // 换成别的接收方就要先确认，只确认换进来的那一个
        targets(cx, &view, &[flash(), fake_model("ok")]);
        let plan = plan_targets(cx, &view);
        assert_eq!(plan.iter().map(|t| t.needs_confirmation).collect::<Vec<_>>(), [false, true]);
        assert!(plan[1].local, "the fake provider is on this machine");
        assert!(view.read_with(cx, |v, _| v.why_not()).is_some(), "cannot start before confirming");
        view.update(cx, |v, cx| v.confirm(&fake_model("ok"), true, cx));
        assert_eq!(view.read_with(cx, |v, _| v.why_not()), None);
    }

    #[gpui_kit::test]
    fn 少于两个模型不能开始(cx: &mut TestAppContext) {
        let r = rigged(cx);
        let (window, view) = dialog(cx, &r);
        targets(cx, &view, &[flash()]);
        confirm_all(cx, &view);
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| v.why_not()).is_some());
        view.update(cx, |v, cx| v.start(cx));
        assert!(view.read_with(cx, |v, _| v.refused.is_some() && matches!(v.stage, Stage::Setup)));
        assert!(r.w.core.harness.comparisons_for(&r.session).is_empty(), "nothing started");
        assert!(r.fake.seen.lock().unwrap().is_empty(), "no request left the machine");
    }

    #[gpui_kit::test]
    fn 不能发的模型说明原因_整次比较不开始(cx: &mut TestAppContext) {
        let r = rigged(cx);
        let (window, view) = dialog(cx, &r);
        targets(cx, &view, &[fake_model("ok"), ModelRef::new("nokey", "m")]);
        confirm_all(cx, &view);
        draw(cx, window);
        let plan = plan_targets(cx, &view);
        assert!(plan[0].ready());
        assert_eq!(plan[1].missing, vec![Missing::Key]);
        assert!(view.read_with(cx, |v, _| v.why_not()).is_some());
        // 绕过按钮直接开始：引擎照样拒绝，一个请求也没有发出
        view.update(cx, |v, cx| v.start(cx));
        draw(cx, window);
        let refused = view.read_with(cx, |v, _| v.refused.clone()).expect("the start is refused");
        assert!(refused.contains("nokey/m"), "names the model that cannot be used: {refused}");
        assert!(view.read_with(cx, |v, _| matches!(v.stage, Stage::Setup)));
        assert!(r.w.core.harness.comparisons_for(&r.session).is_empty());
        assert!(r.fake.seen.lock().unwrap().is_empty(), "the model that could be used got nothing either");
    }

    #[gpui_kit::test]
    fn 没确认新的接收方就不开始(cx: &mut TestAppContext) {
        let r = rigged(cx);
        let (window, view) = dialog(cx, &r);
        targets(cx, &view, &[fake_model("ok"), fake_model("slow")]);
        view.update(cx, |v, cx| v.confirm(&fake_model("ok"), true, cx));
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| v.why_not()).is_some(), "the second one is still unconfirmed");
        view.update(cx, |v, cx| v.start(cx));
        assert!(view.read_with(cx, |v, _| v.refused.is_some() && matches!(v.stage, Stage::Setup)));
        assert!(r.w.core.harness.comparisons_for(&r.session).is_empty());
        assert!(r.fake.seen.lock().unwrap().is_empty());
        // 换掉没确认的那个，确认就跟着它走；改了设置，上一次被拒绝的说法作废
        targets(cx, &view, &[fake_model("ok"), fake_model("bad")]);
        assert!(view.read_with(cx, |v, _| v.refused.is_none()));
        assert_eq!(view.read_with(cx, |v, _| v.confirmed.clone()), vec![fake_model("ok")]);
        // 确认只对当时选中的那个模型有效：确认了再换掉，换回来要重新确认
        view.update(cx, |v, cx| v.confirm(&fake_model("bad"), true, cx));
        targets(cx, &view, &[fake_model("ok"), fake_model("slow")]);
        assert_eq!(
            view.read_with(cx, |v, _| v.confirmed.clone()),
            vec![fake_model("ok")],
            "the consent for the model that was swapped out is gone"
        );
        targets(cx, &view, &[fake_model("ok"), fake_model("bad")]);
        assert!(view.read_with(cx, |v, _| v.why_not()).is_some(), "swapped back in, it needs consent again");
    }

    #[gpui_kit::test]
    fn 改范围和任务标准会重新核对(cx: &mut TestAppContext) {
        let r = rigged(cx);
        let (window, view) = dialog(cx, &r);
        let snapshot = |cx: &mut TestAppContext| {
            view.read_with(cx, |v, _| {
                let plan = v.plan.as_ref().expect("the plan is fine");
                (plan.messages, plan.digest.clone())
            })
        };
        let (full, full_digest) = snapshot(cx);
        assert_eq!(full, 3, "the whole conversation up to the question");
        view.update(cx, |v, cx| {
            v.scope = Scope::Question;
            v.changed(cx);
        });
        let (alone, alone_digest) = snapshot(cx);
        assert_eq!(alone, 1, "only the question");
        assert_ne!(alone_digest, full_digest);
        // 用户在输入框里改任务标准：不用点任何按钮，核对结果自己更新
        let typed = |cx: &mut TestAppContext, text: String| {
            cx.update_window(window, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.criteria.update(cx, |input, cx| {
                        input.set_value(text, window, cx);
                        // `set_value` 不发这个事件，用户真的打字时才发
                        cx.emit(InputEvent::Change);
                    })
                })
            })
            .unwrap();
            cx.run_until_parked();
            draw(cx, window);
        };
        typed(cx, "只改一个文件".into());
        assert_ne!(snapshot(cx).1, alone_digest);
        // 太长的任务标准不会被悄悄截断
        typed(cx, "很长".repeat(3000));
        assert!(view.read_with(cx, |v, _| v.plan.is_err() && v.why_not().is_some()));
    }

    #[gpui_kit::test]
    fn 图片默认不发_勾选之后才进清单(cx: &mut TestAppContext) {
        let r = rigged(cx);
        let session = r.w.core.harness.session(&r.session).unwrap();
        let asked = session
            .append(EventKind::UserMessage {
                parts: vec![
                    Part::text("看这张图"),
                    Part::Image { media_type: "image/png".into(), data: "AAAA".into(), name: Some("shot.png".into()) },
                ],
                injected: false,
                queued_id: None,
                model: None,
            })
            .seq;
        let (model, id) = (r.w.model.clone(), r.session.clone());
        let (window, view) =
            open(cx, move |window, cx| cx.new(|cx| ComparisonDialog::new(model, id, asked, window, cx)));
        cx.run_until_parked();
        draw(cx, window);
        let (images, omitted, attachments) = view.read_with(cx, |v, _| {
            let plan = v.plan.as_ref().expect("the plan is fine");
            (v.images, plan.omitted_images, plan.attachments.len())
        });
        assert!(!images, "images are not sent unless asked for");
        assert_eq!((omitted, attachments), (1, 0));
        view.update(cx, |v, cx| {
            v.images = true;
            v.changed(cx);
        });
        draw(cx, window);
        let (omitted, names) = view.read_with(cx, |v, _| {
            let plan = v.plan.as_ref().expect("the plan is fine");
            (plan.omitted_images, plan.attachments.iter().map(|a| a.name.clone()).collect::<Vec<_>>())
        });
        assert_eq!((omitted, names), (0, vec!["shot.png".to_owned()]));
    }

    #[gpui_kit::test]
    fn 地址里的凭据不会显示出来(cx: &mut TestAppContext) {
        let r = rigged(cx);
        r.w.configure(cx, |c| {
            c.providers.insert(
                "secretive".into(),
                provider("Secretive", "https://user:hunter2@api.example.com/v1?api_key=abc123", &["m"]),
            );
        });
        let shown = r.w.model.read_with(cx, |m, _| host_of(m, &ModelRef::new("secretive", "m")));
        assert!(shown.contains("api.example.com"), "the host is shown: {shown}");
        for secret in ["hunter2", "abc123", "api_key", "user"] {
            assert!(!shown.contains(secret), "{secret} must not be shown: {shown}");
        }
        assert_eq!(r.w.model.read_with(cx, |m, _| host_of(m, &ModelRef::new("gone", "m"))), "");
    }

    #[test]
    fn 合计按币种相加_没有估价的不计入() {
        fn target(most: Option<Money>) -> TargetPlan {
            TargetPlan {
                model: ModelRef::new("p", "m"),
                recipient: "r".into(),
                local: false,
                needs_confirmation: false,
                input_tokens: 10,
                quote: Quote { at_most: most, ..Quote::default() },
                missing: vec![],
            }
        }
        let unit = djg_plugins::billing::UNITS;
        let money = |n: i128, currency: &str| Some(Money { units: unit * n, currency: currency.into() });
        assert_eq!(total_cost(&[target(None), target(None)]), None);
        let one = total_cost(&[target(money(2, "CNY")), target(None)]).unwrap();
        assert_eq!(one, "CNY 2.00");
        let mixed = total_cost(&[target(money(2, "CNY")), target(money(3, "USD")), target(money(5, "CNY"))]).unwrap();
        assert_eq!(mixed, "CNY 7.00 + USD 3.00");
    }

    // ---- 结果页 ----

    #[gpui_kit::test]
    fn 三路各自出结果_互不影响_选用只放进草稿(cx: &mut TestAppContext) {
        // 引擎在别的线程上跑，事件从那边送到界面：测试平台要先同意这样的跨线程唤醒
        cx.executor().allow_parking();
        let r = rigged(cx);
        let (window, view) = dialog(cx, &r);
        targets(cx, &view, &[fake_model("ok"), fake_model("slow"), fake_model("bad")]);
        confirm_all(cx, &view);
        draw(cx, window);
        view.update(cx, |v, cx| v.start(cx));
        let id = view.read_with(cx, |v, _| match &v.stage {
            Stage::Run(id) => id.clone(),
            Stage::Setup => panic!("the comparison did not start: {:?}", v.refused),
        });
        draw(cx, window);

        // 好的一路说完了，慢的一路停在半路，坏的一路失败：界面只靠引擎的事件刷新，这里没有手动取数
        wait(cx, &view, "one done, one streaming, one failed", |cx| {
            let status = statuses(cx, &view);
            status == [TargetStatus::Done, TargetStatus::Running, TargetStatus::Failed]
                && view.read_with(cx, |v, _| !v.state.as_ref().unwrap().targets[1].text.is_empty())
        });
        draw(cx, window);
        let (done, slow, bad, costs) = view.read_with(cx, |v, _| {
            let state = v.state.clone().unwrap();
            (state.targets[0].clone(), state.targets[1].clone(), state.targets[2].clone(), v.costs.len())
        });
        assert_eq!(done.text, "Hello from ok");
        assert_eq!(slow.text, "Partial answer", "what has arrived so far is shown while it streams");
        assert!(bad.failure.is_some() && bad.text.is_empty());
        assert_eq!(costs, 3, "every request has a ledger row, including the ones still running");
        let metrics = view.read_with(cx, |v, _| v.metrics(&done));
        assert!(metrics.iter().any(|m| m.contains("↑11 ↓7")), "usage is shown: {metrics:?}");

        // 三路收到的输入一样，也没有带工具
        let seen = r.fake.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 3);
        let strip = |mut body: Value| {
            body.as_object_mut().unwrap().remove("model");
            body
        };
        assert!(seen.iter().all(|b| b.get("tools").is_none_or(|t| t.as_array().is_some_and(Vec::is_empty))));
        assert_eq!(strip(seen[0].clone()), strip(seen[1].clone()));
        assert_eq!(strip(seen[0].clone()), strip(seen[2].clone()));

        // 只停慢的一路：它的费用留着待核对，不当作免费；其他两路不受影响
        view.update(cx, |v, cx| v.stop(Some(1), cx));
        wait(cx, &view, "the slow one is cancelled", |cx| statuses(cx, &view)[1] == TargetStatus::Cancelled);
        draw(cx, window);
        let (status, row) = view.read_with(cx, |v, _| {
            let state = v.state.clone().unwrap();
            (state.targets.iter().map(|t| t.status).collect::<Vec<_>>(), v.costs[&state.targets[1].request_id].clone())
        });
        assert_eq!(status, [TargetStatus::Done, TargetStatus::Cancelled, TargetStatus::Failed]);
        assert_eq!(row.state, "uncertain", "a cancelled request that went out is never treated as released");
        assert!(view.read_with(cx, |v, _| v.state.as_ref().unwrap().finished()));

        // 选用：只放进输入框的草稿，什么都不发
        let before = r.w.core.harness.session(&r.session).unwrap().events().len();
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |v, cx| v.choose(done.text.clone(), window, cx));
        })
        .unwrap();
        let draft = r.w.model.read_with(cx, |m, _| m.draft_text(&crate::model::DraftKey::Session(r.session.clone())));
        assert_eq!(draft, "Hello from ok");
        assert_eq!(r.w.core.harness.session(&r.session).unwrap().events().len(), before, "the session did not change");
        assert!(!r.w.core.harness.agent_status(&r.session).is_busy(), "nothing was sent");

        // 再比较一次：回到设置，沿用刚才的模型；新的接收方要重新确认
        cx.update_window(window, |_, window, cx| view.update(cx, |v, cx| v.again(window, cx))).unwrap();
        cx.run_until_parked();
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| {
            matches!(v.stage, Stage::Setup)
                && v.targets == [fake_model("ok"), fake_model("slow"), fake_model("bad")]
                && v.confirmed.is_empty()
                && v.earlier.len() == 1
        }));

        // 关掉再打开：以前的比较还在，可以看
        let (window2, again) = dialog(cx, &r);
        assert_eq!(
            again.read_with(cx, |v, _| v.earlier.iter().map(|s| s.id.clone()).collect::<Vec<_>>()),
            vec![id.clone()]
        );
        again.update(cx, |v, cx| v.open_run(id, cx));
        draw(cx, window2);
        assert_eq!(statuses(cx, &again), [TargetStatus::Done, TargetStatus::Cancelled, TargetStatus::Failed]);
        r.fake.release.store(true, Ordering::SeqCst);
    }

    #[gpui_kit::test]
    fn 全部停止_一路也不会留下运行中(cx: &mut TestAppContext) {
        // 引擎在别的线程上跑，事件从那边送到界面：测试平台要先同意这样的跨线程唤醒
        cx.executor().allow_parking();
        let r = rigged(cx);
        let (window, view) = dialog(cx, &r);
        targets(cx, &view, &[fake_model("slow"), fake_model("ok")]);
        confirm_all(cx, &view);
        view.update(cx, |v, cx| v.start(cx));
        wait(cx, &view, "ok is done and slow is streaming", |cx| {
            statuses(cx, &view) == [TargetStatus::Running, TargetStatus::Done]
                && view.read_with(cx, |v, _| !v.state.as_ref().unwrap().targets[0].text.is_empty())
        });
        view.update(cx, |v, cx| v.stop(None, cx));
        wait(cx, &view, "slow is cancelled", |cx| statuses(cx, &view) == [TargetStatus::Cancelled, TargetStatus::Done]);
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| v.state.as_ref().unwrap().finished()));
        r.fake.release.store(true, Ordering::SeqCst);
    }

    #[gpui_kit::test]
    fn 只停其中一路_另一路还在继续(cx: &mut TestAppContext) {
        // 引擎在别的线程上跑，事件从那边送到界面：测试平台要先同意这样的跨线程唤醒
        cx.executor().allow_parking();
        let r = rigged(cx);
        let (window, view) = dialog(cx, &r);
        targets(cx, &view, &[fake_model("slow"), fake_model("slow2")]);
        confirm_all(cx, &view);
        view.update(cx, |v, cx| v.start(cx));
        wait(cx, &view, "both are streaming", |cx| {
            statuses(cx, &view) == [TargetStatus::Running, TargetStatus::Running]
                && view.read_with(cx, |v, _| v.state.as_ref().unwrap().targets.iter().all(|t| !t.text.is_empty()))
        });
        view.update(cx, |v, cx| v.stop(Some(0), cx));
        wait(cx, &view, "the first one is cancelled", |cx| statuses(cx, &view)[0] == TargetStatus::Cancelled);
        // 再给别的通知一点时间送到：另一路不该被一起停掉
        for _ in 0..10 {
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
        draw(cx, window);
        assert_eq!(statuses(cx, &view), [TargetStatus::Cancelled, TargetStatus::Running]);
        assert!(view.read_with(cx, |v, _| !v.state.as_ref().unwrap().finished()));

        r.fake.release.store(true, Ordering::SeqCst);
        wait(cx, &view, "the other one finishes", |cx| {
            statuses(cx, &view) == [TargetStatus::Cancelled, TargetStatus::Done]
        });
    }

    #[gpui_kit::test]
    fn 比较记录不见了也能画出来(cx: &mut TestAppContext) {
        let r = rigged(cx);
        let (window, view) = dialog(cx, &r);
        view.update(cx, |v, cx| v.open_run("no-such-comparison".into(), cx));
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| v.state.is_none()));
        cx.update_window(window, |_, window, cx| view.update(cx, |v, cx| v.again(window, cx))).unwrap();
        draw(cx, window);
        assert!(view.read_with(cx, |v, _| matches!(v.stage, Stage::Setup)));
    }

    #[gpui_kit::test]
    fn 对话框从窗口里打开(cx: &mut TestAppContext) {
        struct Blank;
        impl Render for Blank {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div()
            }
        }
        let r = rigged(cx);
        let (window, _) = open(cx, |_, cx| cx.new(|_| Blank));
        let (model, id, seq) = (r.w.model.clone(), r.session.clone(), r.question);
        cx.update_window(window, |_, window, cx| super::open(model, id, seq, window, cx)).unwrap();
        cx.run_until_parked();
        draw(cx, window);
        assert!(dialog_open(cx, window));
    }
}
