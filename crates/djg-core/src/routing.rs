//! 按任务路由模型。
//!
//! 用户给一轮对话标上任务类型（规划、代码修改、审查、总结），引擎按设置里的规则挑模型：
//! `任务类型 + 是否要工具 + 是否带图 + 上下文大小 + 数据接收方限制 + 价格与预算 → 一个模型，或者缺了哪些条件`。
//!
//! 规则是确定性的：同样的规则、同样的输入、同样的服务商清单，永远挑出同一个模型；
//! 不调用模型去分类，没有随机，也没有「看起来差不多」。
//! 默认不路由；打开之后，也只在两轮之间的安全边界（会话空闲时）换模型，并且每一次换都在事件日志里
//! 留一条带规则版本的记录，事后能查到当时按哪一版规则、跳过了谁、为什么。
//!
//! 边界：
//! - 候选必须过得了协议、密钥、工具、图像、上下文、价格与数据接收方这几道关，缺哪条就写明缺哪条；
//! - 只能发给本机模型的会话（项目限定在本机，或者历史已经只发给了本机服务），绝不自动路由到云端；
//! - 接收方变了（换了服务商、协议或服务地址），已经有历史的会话要用户先确认，路由不替用户确认；
//! - 路由选出的模型只写进会话设置，之后的请求照常走权限与预算，不绕过任何一道检查。

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::billing::{Quote, RequestPurpose};
use crate::compaction::{estimate_text_tokens, estimate_tokens};
use crate::event::EventKind;
use crate::harness::model_recipient;
use crate::llm::{ModelRef, ReasoningEffort};
use crate::message::{Message, Part};
use crate::project::StartingModel;
use crate::schedule::RunStatus;
use crate::session::{Session, SessionMeta};
use crate::settings::SendMode;
use crate::{Error, FailureKind, Harness, Result};

/// 一条规则里最多几个候选。
pub const MAX_CANDIDATES: usize = 3;

/// 用户给一轮对话标的任务类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Plan,
    Edit,
    Review,
    Summarize,
}

impl TaskKind {
    /// 固定的顺序：设置页、规则的保存、预览都按它排。
    pub const ALL: [TaskKind; 4] = [Self::Plan, Self::Edit, Self::Review, Self::Summarize];

    pub fn code(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Edit => "edit",
            Self::Review => "review",
            Self::Summarize => "summarize",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Plan => ::djg_l10n::t!("规划"),
            Self::Edit => ::djg_l10n::t!("代码修改"),
            Self::Review => ::djg_l10n::t!("审查"),
            Self::Summarize => ::djg_l10n::t!("总结"),
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Plan => ::djg_l10n::t!("梳理思路、拆步骤、出方案。通常要推理最强的模型。"),
            Self::Edit => ::djg_l10n::t!("动手改代码、跑命令。要能稳定调用工具。"),
            Self::Review => ::djg_l10n::t!("审查已有的改动、找问题。读得多、改得少。"),
            Self::Summarize => ::djg_l10n::t!("总结、解释、整理说明。便宜、快的模型就够。"),
        }
    }

    /// 这类任务要不要工具：总结可以不碰工具，其余都要。
    pub fn needs_tools(self) -> bool {
        self != Self::Summarize
    }

    fn position(self) -> usize {
        Self::ALL.iter().position(|kind| *kind == self).unwrap_or(Self::ALL.len())
    }
}

/// 一种任务类型的规则：按顺序试这几个候选，第一个过得了所有关的就用它。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteRule {
    pub kind: TaskKind,
    /// 选中后用的思考强度；不写就沿用会话现在的。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// 候选模型，按优先级从高到低。放在最后：配置文件里表要排在普通字段后面。
    #[serde(default)]
    pub models: Vec<ModelRef>,
}

/// 规则里的问题；有问题的规则存不下来。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuleProblem {
    DuplicateKind(TaskKind),
    NoModels(TaskKind),
    TooManyModels(TaskKind),
    DuplicateModel(TaskKind, ModelRef),
}

impl std::fmt::Display for RuleProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateKind(kind) => {
                f.write_str(&::djg_l10n::t!("「{kind}」配了不止一条规则，每种任务只能有一条。"; kind: kind.label()))
            }
            Self::NoModels(kind) => {
                f.write_str(&::djg_l10n::t!("「{kind}」的规则里还没有选模型。"; kind: kind.label()))
            }
            Self::TooManyModels(kind) => f.write_str(&::djg_l10n::t!(
                "「{kind}」的候选最多 {max} 个。";
                kind: kind.label(),
                max: MAX_CANDIDATES
            )),
            Self::DuplicateModel(kind, model) => f.write_str(&::djg_l10n::t!(
                "「{kind}」的候选里 {model} 出现了两次。";
                kind: kind.label(),
                model: model.label()
            )),
        }
    }
}

/// 设置里的任务路由：总开关、规则和规则的版本。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingConfig {
    /// 总开关，默认关。关着就完全按会话自己选的模型走。
    pub enabled: bool,
    /// 规则的版本：规则每改一次加一。路由留下的记录里写着它，事后能对上当时用的是哪一版。
    pub revision: u32,
    /// 放在最后：配置文件里表要排在普通字段后面。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<RouteRule>,
}

impl RoutingConfig {
    pub fn rule(&self, kind: TaskKind) -> Option<&RouteRule> {
        self.rules.iter().find(|rule| rule.kind == kind)
    }

    /// 规则有没有问题；没有问题是空的。
    pub fn check(&self) -> Vec<RuleProblem> {
        let mut problems = Vec::new();
        let mut seen: Vec<TaskKind> = Vec::new();
        for rule in &self.rules {
            if seen.contains(&rule.kind) {
                problems.push(RuleProblem::DuplicateKind(rule.kind));
                continue;
            }
            seen.push(rule.kind);
            if rule.models.is_empty() {
                problems.push(RuleProblem::NoModels(rule.kind));
            }
            if rule.models.len() > MAX_CANDIDATES {
                problems.push(RuleProblem::TooManyModels(rule.kind));
            }
            for (index, model) in rule.models.iter().enumerate() {
                if rule.models[..index].contains(model) {
                    problems.push(RuleProblem::DuplicateModel(rule.kind, model.clone()));
                }
            }
        }
        problems
    }

    /// 换成新的开关与规则：规则有变化版本号才加一，只切开关不加；规则按固定的任务顺序排好，
    /// 同一套规则不管怎么排列，存下来都一样。
    pub fn updated(&self, enabled: bool, mut rules: Vec<RouteRule>) -> RoutingConfig {
        rules.sort_by_key(|rule| rule.kind.position());
        let revision = if self.rules == rules { self.revision } else { self.revision.saturating_add(1) };
        RoutingConfig { enabled, revision, rules }
    }
}

/// 一个候选模型此刻的情况，由调用方（引擎）查出来；纯规则只看这个，不碰设置、网络和文件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    /// 没有这个协议的适配器时，协议的名字。
    pub unsupported_protocol: Option<String>,
    /// 有可用的 API Key，或者服务就在本机（不需要）。
    pub has_key: bool,
    pub tools: bool,
    pub images: bool,
    /// 上下文预算（token）：窗口再扣掉预留的输出和压缩阈值之后，请求最多能带多少输入。
    pub context_budget: u64,
    /// 请求接收方的指纹（服务商 + 协议 + 地址），见 `Harness::model_recipient`。
    pub recipient: String,
    /// 服务就在本机。
    pub local: bool,
    /// 账本对这一次请求的估价与预算核对。
    pub quote: Quote,
}

/// 这一轮要什么。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Need {
    pub kind: TaskKind,
    /// 这一轮会不会用到工具。
    pub tools: bool,
    /// 请求里有没有图片（历史里的和这一轮新发的）。
    pub images: bool,
    /// 这一次请求的输入估算：系统提示、工具定义、历史和这一轮的输入加起来。
    pub context_tokens: u64,
    /// 只能发给本机的模型。
    pub local_only: bool,
    /// 会话到现在为止发给的接收方；还没发过东西的新对话是 `None`。
    pub recipient: Option<String>,
}

/// 候选缺的条件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Missing {
    /// 服务商或模型已经不在设置里。
    Gone,
    Protocol(String),
    Key,
    LocalOnly,
    Tools,
    Images,
    Context {
        need: u64,
        budget: u64,
    },
    /// 账本不让发：预算不够，或者要按金额管预算却没设单价。
    Price(String),
}

impl Missing {
    /// 记录里存的短代码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::Gone => "gone",
            Self::Protocol(_) => "protocol",
            Self::Key => "key",
            Self::LocalOnly => "local_only",
            Self::Tools => "tools",
            Self::Images => "images",
            Self::Context { .. } => "context",
            Self::Price(_) => "price",
        }
    }

    pub fn text(&self) -> String {
        match self {
            Self::Gone => ::djg_l10n::t!("服务商或模型已经不在设置里").into(),
            Self::Protocol(protocol) => ::djg_l10n::t!("不支持这个服务商的协议「{protocol}」"; protocol: protocol),
            Self::Key => ::djg_l10n::t!("还没填 API Key").into(),
            Self::LocalOnly => ::djg_l10n::t!("这个会话的内容只能发给本机的模型，它是云端服务").into(),
            Self::Tools => ::djg_l10n::t!("设置里把它标成了不支持工具调用").into(),
            Self::Images => ::djg_l10n::t!("这一轮带着图片，它没有标「支持图片」").into(),
            Self::Context { need, budget } => {
                ::djg_l10n::t!("上下文约 {need} token，超出它的预算 {budget}"; need: ::djg_l10n::units::tokens(*need), budget: ::djg_l10n::units::tokens(*budget))
            }
            Self::Price(reason) => reason.clone(),
        }
    }

    /// 记录里只存了短代码，事后显示用的泛称。
    pub fn code_label(code: &str) -> String {
        match code {
            "gone" => ::djg_l10n::t!("已不在设置里").into(),
            "protocol" => ::djg_l10n::t!("协议不支持").into(),
            "key" => ::djg_l10n::t!("没有 API Key").into(),
            "local_only" => ::djg_l10n::t!("不是本机模型").into(),
            "tools" => ::djg_l10n::t!("不支持工具").into(),
            "images" => ::djg_l10n::t!("不支持图片").into(),
            "context" => ::djg_l10n::t!("上下文放不下").into(),
            "price" => ::djg_l10n::t!("预算不允许").into(),
            other => other.to_string(),
        }
    }
}

/// 一个被跳过的候选和原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejected {
    pub model: ModelRef,
    pub missing: Vec<Missing>,
}

impl Rejected {
    pub fn text(&self) -> String {
        let reasons = self.missing.iter().map(Missing::text).collect::<Vec<_>>().join(::djg_l10n::t!("、"));
        ::djg_l10n::t!("{model}（{reasons}）"; model: self.model.label(), reasons: reasons)
    }
}

/// 选中的候选。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub kind: TaskKind,
    /// 规则的版本。
    pub revision: u32,
    /// 它在规则候选里排第几（从 0 起）。
    pub index: usize,
    pub model: ModelRef,
    /// 规则写了思考强度就是它，没写是 `None`（沿用会话的）。
    pub reasoning_effort: Option<ReasoningEffort>,
    /// 它的服务就在本机。
    pub local: bool,
    /// 它的接收方和会话到现在发给的不同：已经有历史的会话要用户先确认。
    pub recipient_changes: bool,
    /// 排在它前面、被跳过的候选。
    pub skipped: Vec<Rejected>,
    /// 账本对这一次请求的估价。
    pub quote: Quote,
}

/// 没有候选过得了关。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blocked {
    pub kind: TaskKind,
    pub revision: u32,
    pub rejected: Vec<Rejected>,
}

impl Blocked {
    pub fn text(&self) -> String {
        let list = self.rejected.iter().map(Rejected::text).collect::<Vec<_>>().join(::djg_l10n::t!("；"));
        ::djg_l10n::t!(
            "没有能用的候选（{kind}任务，规则第 {revision} 版）：{list}";
            kind: self.kind.label(),
            revision: self.revision,
            list: list
        )
    }
}

/// 没有路由的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unrouted {
    /// 总开关关着。
    Off,
    /// 这种任务没有配规则。
    NoRule,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Unrouted(Unrouted),
    Chosen(Box<Choice>),
    Blocked(Blocked),
}

/// 一个候选此刻能不能用：缺的条件都列出来，不只列第一条。
pub(crate) fn assess(need: &Need, facts: Option<Facts>) -> Result<Facts, Vec<Missing>> {
    let Some(facts) = facts else { return Err(vec![Missing::Gone]) };
    let mut missing = Vec::new();
    if let Some(protocol) = &facts.unsupported_protocol {
        missing.push(Missing::Protocol(protocol.clone()));
    }
    if !facts.has_key {
        missing.push(Missing::Key);
    }
    if need.local_only && !facts.local {
        missing.push(Missing::LocalOnly);
    }
    if need.tools && !facts.tools {
        missing.push(Missing::Tools);
    }
    if need.images && !facts.images {
        missing.push(Missing::Images);
    }
    if need.context_tokens > facts.context_budget {
        missing.push(Missing::Context { need: need.context_tokens, budget: facts.context_budget });
    }
    if let Some(reason) = &facts.quote.refused {
        missing.push(Missing::Price(reason.clone()));
    }
    if missing.is_empty() { Ok(facts) } else { Err(missing) }
}

fn choice(config: &RoutingConfig, rule: &RouteRule, need: &Need, index: usize, facts: Facts) -> Choice {
    Choice {
        kind: rule.kind,
        revision: config.revision,
        index,
        model: rule.models[index].clone(),
        reasoning_effort: rule.reasoning_effort,
        local: facts.local,
        recipient_changes: need.recipient.as_ref().is_some_and(|current| *current != facts.recipient),
        skipped: Vec::new(),
        quote: facts.quote,
    }
}

/// 按规则选模型：依次看这种任务的候选，第一个过得了所有关的就是它；都不行就给出每个候选缺什么。
/// `facts` 查一个候选此刻的情况，查不到（服务商或模型已经不在了）返回 `None`。
pub fn choose(config: &RoutingConfig, need: &Need, facts: &dyn Fn(&ModelRef) -> Option<Facts>) -> Outcome {
    choose_for_models(config, need, &|model| (need.context_tokens, facts(model)))
}

fn choose_for_models(
    config: &RoutingConfig,
    need: &Need,
    inspect: &dyn Fn(&ModelRef) -> (u64, Option<Facts>),
) -> Outcome {
    if !config.enabled {
        return Outcome::Unrouted(Unrouted::Off);
    }
    let Some(rule) = config.rule(need.kind) else { return Outcome::Unrouted(Unrouted::NoRule) };
    let mut rejected = Vec::new();
    for (index, model) in rule.models.iter().enumerate() {
        let (context_tokens, facts) = inspect(model);
        let candidate = Need { context_tokens, ..need.clone() };
        match assess(&candidate, facts) {
            Ok(found) => {
                let mut chosen = choice(config, rule, need, index, found);
                chosen.skipped = rejected;
                return Outcome::Chosen(Box::new(chosen));
            }
            Err(missing) => rejected.push(Rejected { model: model.clone(), missing }),
        }
    }
    Outcome::Blocked(Blocked { kind: need.kind, revision: config.revision, rejected })
}

/// 这种任务的候选里，除了 `avoid` 这家服务商的，哪些此刻过得了所有关：失败之后换一家重试时列给用户选。
pub fn alternatives(
    config: &RoutingConfig,
    need: &Need,
    avoid: &str,
    facts: &dyn Fn(&ModelRef) -> Option<Facts>,
) -> Vec<Choice> {
    let Some(rule) = config.rule(need.kind) else { return Vec::new() };
    rule.models
        .iter()
        .enumerate()
        .filter(|(_, model)| model.provider != avoid)
        .filter_map(|(index, model)| {
            assess(need, facts(model)).ok().map(|found| choice(config, rule, need, index, found))
        })
        .collect()
}

/// 一次路由留在事件日志里的记录：哪种任务、规则第几版、选了谁、跳过了谁。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteTrace {
    pub kind: TaskKind,
    pub revision: u32,
    /// 选中的候选在规则里排第几（从 0 起）。
    pub index: usize,
    pub model: ModelRef,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skipped: Vec<SkippedTrace>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedTrace {
    pub model: ModelRef,
    /// 缺的条件的短代码，见 [`Missing::code`]。
    #[serde(default)]
    pub missing: Vec<String>,
}

impl RouteTrace {
    pub fn of(choice: &Choice) -> Self {
        Self {
            kind: choice.kind,
            revision: choice.revision,
            index: choice.index,
            model: choice.model.clone(),
            skipped: choice
                .skipped
                .iter()
                .map(|skipped| SkippedTrace {
                    model: skipped.model.clone(),
                    missing: skipped.missing.iter().map(|m| m.code().to_string()).collect(),
                })
                .collect(),
        }
    }

    /// 给用户看的一句话。
    pub fn text(&self) -> String {
        let head = ::djg_l10n::t!(
            "任务路由：{kind}任务按规则（第 {revision} 版）选用 {model}。";
            kind: self.kind.label(),
            revision: self.revision,
            model: self.model.label()
        );
        if self.skipped.is_empty() {
            return head;
        }
        let list = self
            .skipped
            .iter()
            .map(|skipped| {
                let reasons = skipped.missing.iter().map(|code| Missing::code_label(code)).collect::<Vec<_>>();
                ::djg_l10n::t!(
                    "{model}（{reasons}）";
                    model: skipped.model.label(),
                    reasons: reasons.join(::djg_l10n::t!("、"))
                )
            })
            .collect::<Vec<_>>()
            .join(::djg_l10n::t!("；"));
        format!("{head}{}", ::djg_l10n::t!("跳过了：{list}。"; list: list))
    }
}

/// 路由要先知道的：哪种任务、在哪个工作区、哪个会话（新对话没有）、这一轮要发的内容。
pub struct RouteQuery<'a> {
    pub kind: TaskKind,
    pub workspace: &'a Path,
    pub session: Option<&'a str>,
    pub input: &'a [Part],
}

/// 这一轮没法路由的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RouteError {
    /// 助手还在忙：只在两轮之间换模型，忙着发的消息照旧排队，沿用现在的模型。
    Busy,
    /// 子任务有自己的模型偏好，不参与任务路由。
    Child,
    /// 其他原因（项目偏好用不了、上下文规则读不出来……），文案可以直接给用户看。
    Failed(String),
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy => f.write_str(::djg_l10n::t!("助手还在忙，请等这一轮做完再换模型。")),
            Self::Child => f.write_str(::djg_l10n::t!("子任务有自己的模型偏好，不参与任务路由。")),
            Self::Failed(reason) => f.write_str(reason),
        }
    }
}

/// 规划一次路由用到的现状：这一轮的需求，加上算价格和上下文时要用的会话信息。
/// 多模型比较也用它来核对每个目标。
pub(crate) struct RouteContext {
    pub(crate) need: Need,
    pub(crate) meta: SessionMeta,
    pub(crate) session: Option<Arc<Session>>,
    pub(crate) new_input: Option<Message>,
}

/// 一个会话的内容到现在发给了谁、还能不能离开本机。
pub(crate) struct Exposure {
    /// 会话到现在把内容发给的接收方；还没发过东西的新对话是 `None`。
    pub(crate) recipient: Option<String>,
    /// 只能发给本机的模型：会话已经发给了本机的服务，或者项目限定了本机的模型。
    pub(crate) local_only: bool,
}

/// 事后可以换一家服务商重试：最近一轮是路由选的模型、因服务商那边的问题失败了。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryHint {
    pub trace: RouteTrace,
    pub failure: FailureKind,
}

/// 换一家服务商也许能好的失败：认证、限流、服务端、网络、响应不完整、超时、上下文超出这家的限制。
/// 请求本身有问题、配置、预算、工具反复失败之类，换家也一样。
fn failure_is_provider_side(failure: FailureKind) -> bool {
    matches!(
        failure,
        FailureKind::Auth
            | FailureKind::RateLimit
            | FailureKind::Server
            | FailureKind::Network
            | FailureKind::Protocol
            | FailureKind::Timeout
            | FailureKind::ContextOverflow
    )
}

impl Harness {
    /// 这一轮按规则会用哪个模型，以及为什么：总开关、规则、每个候选的协议、密钥、工具、图像、上下文、价格与接收方
    /// 都核对一遍。只读：不改会话、不发请求、不登记任何用量。
    pub fn plan_route(&self, query: &RouteQuery<'_>) -> std::result::Result<Outcome, RouteError> {
        let routing = self.settings().routing;
        if !routing.enabled {
            return Ok(Outcome::Unrouted(Unrouted::Off));
        }
        if routing.rule(query.kind).is_none() {
            return Ok(Outcome::Unrouted(Unrouted::NoRule));
        }
        let cx = self.route_context(query, &routing)?;
        Ok(choose_for_models(&routing, &cx.need, &|model| {
            let input = self.route_input_size(&cx, model);
            let facts = input.and_then(|input| self.facts_for_input(model, &cx, RequestPurpose::Chat, None, input));
            (input.unwrap_or(u64::MAX), facts)
        }))
    }

    fn route_context(
        &self,
        query: &RouteQuery<'_>,
        routing: &RoutingConfig,
    ) -> std::result::Result<RouteContext, RouteError> {
        let failed = |reason: String| RouteError::Failed(reason);
        let session = match query.session {
            Some(id) => Some(self.session(id).map_err(|e| failed(e.to_string()))?),
            None => None,
        };
        if let Some(session) = &session {
            if session.meta().is_child() {
                return Err(RouteError::Child);
            }
            if self.agent_status(&session.id).is_busy() {
                return Err(RouteError::Busy);
            }
        }
        // 项目选定的模型用不了：不能当作没有偏好继续，否则限定在本机的项目可能被悄悄送去云端
        let start = self.starting_model(query.workspace).map_err(|problem| failed(problem.to_string()))?;
        let meta = match &session {
            Some(session) => session.meta(),
            None => self.fresh_meta(query.workspace.to_path_buf(), String::new(), false, None, start.clone()),
        };
        let probe = self
            .resolve_model(&meta)
            .or_else(|| routing.rule(query.kind).and_then(|rule| rule.models.first().cloned()))
            .ok_or_else(|| {
                failed(::djg_l10n::t!("还没有可用的模型。请先在「设置 → 模型服务」里添加服务商。").into())
            })?;
        let rules = self.context_rules(&meta.workspace).map_err(failed)?;
        let history = match &session {
            Some(session) => self.request_messages(session, &rules, &probe).0,
            None => Vec::new(),
        };
        let input = Message::user_parts(query.input.to_vec());
        let overhead = estimate_text_tokens(&self.prompt_breakdown(&meta, &probe).text).saturating_add(
            estimate_text_tokens(&serde_json::to_string(&self.tool_schemas(&meta)).unwrap_or_default()),
        );
        let context_tokens = estimate_tokens(&history)
            .saturating_add(estimate_tokens(std::slice::from_ref(&input)))
            .saturating_add(overhead);
        let images =
            history.iter().chain([&input]).any(|m| m.parts.iter().any(|part| matches!(part, Part::Image { .. })));

        // 有历史却查不出发给了谁，当作只能发本机，宁可少路由也不冒险
        let Exposure { recipient, local_only } = self.exposure(&meta, &start, !history.is_empty());
        let need =
            Need { kind: query.kind, tools: query.kind.needs_tools(), images, context_tokens, local_only, recipient };
        Ok(RouteContext { need, meta, session, new_input: Some(input) })
    }

    /// 会话到现在把内容发给了谁：记录过的接收方；没记录过但已经有内容，就按它现在的模型算。
    /// 有内容却查不出发给了谁，当作只能发本机。项目限定了本机的模型时，同样只能发本机。
    pub(crate) fn exposure(&self, meta: &SessionMeta, start: &StartingModel, has_history: bool) -> Exposure {
        let recipient = meta.model_recipient.clone().or_else(|| {
            let current = self.resolve_model(meta).filter(|_| has_history)?;
            self.provider(&current.provider).map(|provider| model_recipient(&provider))
        });
        let session_local = match &recipient {
            Some(recipient) => {
                self.providers().iter().find(|provider| model_recipient(provider) == *recipient).is_none_or(|p| p.local)
            }
            None => has_history,
        };
        let project_local = start.from_project
            && start.model.as_ref().and_then(|model| self.provider(&model.provider)).is_some_and(|p| p.local);
        Exposure { recipient, local_only: session_local || project_local }
    }

    fn route_input_size(&self, cx: &RouteContext, model: &ModelRef) -> Option<u64> {
        let Some(input) = &cx.new_input else { return Some(cx.need.context_tokens) };
        let rules = self.context_rules(&cx.meta.workspace).ok()?;
        let schemas = self.tool_schemas_for(&cx.meta, model);
        let system = self.prompt_with_tools(&cx.meta, model, &schemas).text;
        let (mut history, _) =
            cx.session.as_ref().map_or_else(Default::default, |s| self.request_messages(s, &rules, model));
        if let Some(session) = &cx.session {
            let vision =
                self.provider(&model.provider).and_then(|p| p.model(&model.model).map(|i| i.images)).unwrap_or(false);
            crate::compaction::apply_native_checkpoint(self, session, model, &rules, &system, &schemas, &mut history);
            crate::context::resolve_history_images(session, &mut history, vision);
        }
        history.push(input.clone());
        Some(
            estimate_tokens(&history)
                + estimate_text_tokens(&system)
                + estimate_text_tokens(&serde_json::to_string(&schemas).ok()?),
        )
    }

    /// 一个候选此刻的情况。`purpose` 是这次请求在账本里的用途，`output_cap` 在模型自己的输出上限之外再收一道。
    pub(crate) fn facts_with(
        &self,
        model: &ModelRef,
        cx: &RouteContext,
        purpose: RequestPurpose,
        output_cap: Option<u32>,
    ) -> Option<Facts> {
        self.facts_for_input(model, cx, purpose, output_cap, self.route_input_size(cx, model)?)
    }

    fn facts_for_input(
        &self,
        model: &ModelRef,
        cx: &RouteContext,
        purpose: RequestPurpose,
        output_cap: Option<u32>,
        input: u64,
    ) -> Option<Facts> {
        let provider = self.provider(&model.provider)?;
        let info = provider.model(&model.model)?;
        // 账本按输出上限保守预留费用，和真正发请求时带的是同一个数（估不出来就是默认的 256k），估价和实际不会对不上
        let budget = cx.session.as_ref().map_or_else(
            || self.context_budget(&cx.meta, model),
            |session| self.session_context_budget(session, model).0,
        );
        let room = budget.window.saturating_sub(budget.safety_margin).saturating_sub(input);
        let own = Some(u64::from(self.output_limit(model).tokens()).min(room) as u32);
        let output_limit = match (own, output_cap) {
            (Some(own), Some(cap)) => Some(own.min(cap)),
            (own, cap) => own.or(cap),
        };
        let quote =
            self.quote_request(&provider, model, purpose, cx.session.as_deref(), input, output_limit, cx.need.images);
        Some(Facts {
            unsupported_protocol: self.adapter(&provider.protocol).is_none().then(|| provider.protocol.clone()),
            has_key: provider.api_key.is_some() || provider.local,
            tools: info.tools,
            images: info.images,
            context_budget: budget.input_capacity(),
            recipient: model_recipient(&provider),
            local: provider.local,
            quote,
        })
    }

    /// 把路由选出的模型写进会话（和思考强度），并留一条带规则版本的记录。
    ///
    /// 只在助手空闲时做；接收方变了、会话又已经有历史，必须用户先确认过（`confirm_model_recipient`），
    /// 这里不替用户确认。选出的模型之后发请求照常走权限、预算和接收方检查。
    pub fn apply_route(&self, id: &str, choice: &Choice) -> Result<()> {
        let session = self.session(id)?;
        if session.meta().is_child() {
            return Err(Error::msg(RouteError::Child.to_string()));
        }
        if self.agent_status(id).is_busy() {
            return Err(Error::msg(RouteError::Busy.to_string()));
        }
        if self.provider(&choice.model.provider).is_none() {
            return Err(Error::msg(::djg_l10n::t!("找不到模型服务。")));
        }
        if self.needs_model_recipient_confirmation(id, &choice.model) && !session.messages().is_empty() {
            return Err(Error::msg(::djg_l10n::t!("这个会话的内容要发给新的接收方，请先确认。")));
        }
        let _writer = session.claim_writer()?;
        session.append(EventKind::SettingsChanged {
            model: Some(choice.model.clone()),
            reasoning_effort: choice.reasoning_effort,
            permission_mode: None,
            sandbox_mode: None,
            tool_mode: None,
            route: Some(RouteTrace::of(choice)),
        });
        Ok(())
    }

    /// 最近一轮是路由选的模型、而且因服务商那边的问题失败了：给界面一个「换一家重试」的入口。
    /// 只看会话自己的记录，很便宜；会话后来被手动换过模型就不再提示。
    pub fn retry_hint(&self, id: &str) -> Option<RetryHint> {
        let session = self.session(id).ok()?;
        let meta = session.meta();
        let run = meta.latest_run.as_ref().filter(|run| run.status == Some(RunStatus::Failed))?;
        let failure = run.failure.filter(|failure| failure_is_provider_side(*failure))?;
        let trace = session.with_events(|events| {
            events.iter().rev().find_map(|event| match &event.kind {
                EventKind::SettingsChanged { route: Some(trace), .. } => Some(trace.clone()),
                _ => None,
            })
        })?;
        (meta.model.as_ref() == Some(&trace.model)).then_some(RetryHint { trace, failure })
    }

    /// 换一家服务商重试时能选的候选：这种任务的规则里，别家的、此刻过得了所有关的。
    pub fn retry_options(&self, id: &str) -> std::result::Result<Vec<Choice>, RouteError> {
        let hint = self
            .retry_hint(id)
            .ok_or_else(|| RouteError::Failed(::djg_l10n::t!("这个会话现在不需要换一家重试。").into()))?;
        let routing = self.settings().routing;
        let session = self.session(id).map_err(|e| RouteError::Failed(e.to_string()))?;
        let workspace = session.meta().workspace;
        let notice = [Part::text(retry_text())];
        let query = RouteQuery { kind: hint.trace.kind, workspace: &workspace, session: Some(id), input: &notice };
        let cx = self.route_context(&query, &routing)?;
        Ok(alternatives(&routing, &cx.need, &hint.trace.model.provider, &|model| {
            self.facts_with(model, &cx, RequestPurpose::Chat, None)
        }))
    }

    /// 换一家服务商重试：失败的那次请求可能已经计费，换一家会再收一次费，历史也会发给新的接收方，
    /// 所以必须带着 `confirmed` 来，否则一律拒绝。成功后切到这个候选，再发一条「请继续」。
    pub fn retry_elsewhere(&self, id: &str, model: &ModelRef, confirmed: bool) -> Result<()> {
        if !confirmed {
            return Err(Error::msg(::djg_l10n::t!(
                "换一家服务商重试要先确认：失败的那次请求可能已经计费，换一家会再收一次费，这个会话的内容也会发给新的接收方。"
            )));
        }
        // 候选现算一遍：界面上的清单可能已经过期（服务商删了、密钥没了、预算用完了）
        let options = self.retry_options(id).map_err(|e| Error::msg(e.to_string()))?;
        let Some(choice) = options.iter().find(|choice| choice.model == *model) else {
            return Err(Error::msg(::djg_l10n::t!("这个候选现在不能用了，请重新选择。")));
        };
        if self.needs_model_recipient_confirmation(id, &choice.model) {
            self.confirm_model_recipient(id, &choice.model)?;
        }
        self.apply_route(id, choice)?;
        self.send_message(id, vec![Part::text(retry_text())], SendMode::Queue)
    }
}

/// 换一家重试时替用户发的那句话。
pub fn retry_text() -> &'static str {
    ::djg_l10n::t!("上一次请求失败了，请从中断的地方继续。")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::Money;

    fn model(provider: &str, id: &str) -> ModelRef {
        ModelRef::new(provider, id)
    }

    fn rule(kind: TaskKind, models: &[(&str, &str)]) -> RouteRule {
        RouteRule {
            kind,
            reasoning_effort: None,
            models: models.iter().map(|(provider, id)| model(provider, id)).collect(),
        }
    }

    fn config(rules: Vec<RouteRule>) -> RoutingConfig {
        RoutingConfig { enabled: true, revision: 3, rules }
    }

    fn need(kind: TaskKind) -> Need {
        Need {
            kind,
            tools: kind.needs_tools(),
            images: false,
            context_tokens: 10_000,
            local_only: false,
            recipient: None,
        }
    }

    fn healthy(provider: &str) -> Facts {
        Facts {
            unsupported_protocol: None,
            has_key: true,
            tools: true,
            images: true,
            context_budget: 100_000,
            recipient: format!("r-{provider}"),
            local: false,
            quote: Quote::default(),
        }
    }

    fn codes(outcome: &Outcome) -> Vec<Vec<&'static str>> {
        match outcome {
            Outcome::Blocked(blocked) => {
                blocked.rejected.iter().map(|r| r.missing.iter().map(Missing::code).collect()).collect()
            }
            other => panic!("应该没有候选可用：{other:?}"),
        }
    }

    #[test]
    fn 第一个过得了关的候选胜出且记下被跳过的() {
        let config = config(vec![rule(TaskKind::Plan, &[("a", "x"), ("b", "y"), ("c", "z")])]);
        let facts = |m: &ModelRef| match m.provider.as_str() {
            "a" => Some(Facts { has_key: false, ..healthy("a") }),
            "b" => Some(healthy("b")),
            _ => panic!("选中之后不该再去查后面的候选"),
        };
        let Outcome::Chosen(chosen) = choose(&config, &need(TaskKind::Plan), &facts) else {
            panic!("应该选出模型")
        };
        assert_eq!((chosen.model.clone(), chosen.index, chosen.revision), (model("b", "y"), 1, 3));
        assert_eq!(chosen.skipped, [Rejected { model: model("a", "x"), missing: vec![Missing::Key] }]);
    }

    #[test]
    fn 同样的输入永远选出同一个() {
        let config = config(vec![rule(TaskKind::Edit, &[("a", "x"), ("b", "y")])]);
        let facts = |m: &ModelRef| Some(healthy(&m.provider));
        let first = choose(&config, &need(TaskKind::Edit), &facts);
        for _ in 0..20 {
            assert_eq!(choose(&config, &need(TaskKind::Edit), &facts), first);
        }
    }

    #[test]
    fn 总开关关着或没有规则就不路由() {
        let rules = vec![rule(TaskKind::Plan, &[("a", "x")])];
        let facts = |m: &ModelRef| Some(healthy(&m.provider));
        let off = RoutingConfig { enabled: false, ..config(rules.clone()) };
        assert_eq!(choose(&off, &need(TaskKind::Plan), &facts), Outcome::Unrouted(Unrouted::Off));
        assert_eq!(choose(&config(rules), &need(TaskKind::Review), &facts), Outcome::Unrouted(Unrouted::NoRule));
    }

    #[test]
    fn 只能用本机模型的会话绝不选云端() {
        let config = config(vec![rule(TaskKind::Plan, &[("cloud", "big"), ("home", "small")])]);
        let facts = |m: &ModelRef| Some(Facts { local: m.provider == "home", ..healthy(&m.provider) });
        let mut local = need(TaskKind::Plan);
        local.local_only = true;
        let Outcome::Chosen(chosen) = choose(&config, &local, &facts) else { panic!("本机候选应该被选中") };
        assert_eq!(chosen.model, model("home", "small"));
        assert_eq!(chosen.skipped[0].missing, [Missing::LocalOnly]);

        // 规则里只有云端候选：宁可没有结果，也不能发出去
        let cloud_only = self::config(vec![rule(TaskKind::Plan, &[("cloud", "big")])]);
        assert_eq!(codes(&choose(&cloud_only, &local, &facts)), [["local_only"]]);
    }

    #[test]
    fn 没有候选时每个候选缺什么都说清楚() {
        let config = config(vec![rule(
            TaskKind::Edit,
            &[("gone", "x"), ("odd", "x"), ("nokey", "x"), ("notool", "x"), ("small", "x"), ("poor", "x")],
        )]);
        let facts = |m: &ModelRef| match m.provider.as_str() {
            "gone" => None,
            "odd" => Some(Facts { unsupported_protocol: Some("weird".into()), ..healthy("odd") }),
            "nokey" => Some(Facts { has_key: false, ..healthy("nokey") }),
            "notool" => Some(Facts { tools: false, ..healthy("notool") }),
            "small" => Some(Facts { context_budget: 5_000, ..healthy("small") }),
            "poor" => Some(Facts {
                quote: Quote { refused: Some("本月预算不够".into()), ..Quote::default() },
                ..healthy("poor")
            }),
            _ => unreachable!(),
        };
        let outcome = choose(&config, &need(TaskKind::Edit), &facts);
        assert_eq!(
            codes(&outcome),
            [vec!["gone"], vec!["protocol"], vec!["key"], vec!["tools"], vec!["context"], vec!["price"]]
        );
        let Outcome::Blocked(blocked) = &outcome else { unreachable!() };
        assert_eq!(blocked.rejected[4].missing, [Missing::Context { need: 10_000, budget: 5_000 }]);
        assert_eq!(blocked.rejected[1].missing, [Missing::Protocol("weird".into())]);
        assert!(!blocked.text().is_empty());
    }

    #[test]
    fn 一个候选缺好几样时全部列出来() {
        let config = config(vec![rule(TaskKind::Edit, &[("a", "x")])]);
        let facts = |_: &ModelRef| {
            Some(Facts { has_key: false, tools: false, images: false, context_budget: 1, ..healthy("a") })
        };
        let mut need = need(TaskKind::Edit);
        need.images = true;
        assert_eq!(codes(&choose(&config, &need, &facts)), [["key", "tools", "images", "context"]]);
    }

    #[test]
    fn 总结任务不要求支持工具而其余要求() {
        let facts = |_: &ModelRef| Some(Facts { tools: false, ..healthy("a") });
        for kind in TaskKind::ALL {
            let config = config(vec![rule(kind, &[("a", "x")])]);
            let outcome = choose(&config, &need(kind), &facts);
            assert_eq!(matches!(outcome, Outcome::Chosen(_)), kind == TaskKind::Summarize, "{kind:?}");
        }
    }

    #[test]
    fn 接收方变了要标出来() {
        let config = config(vec![rule(TaskKind::Plan, &[("b", "y")])]);
        let facts = |m: &ModelRef| Some(healthy(&m.provider));
        let mut need = need(TaskKind::Plan);
        // 新对话：什么都还没发过，不算变化
        let Outcome::Chosen(fresh) = choose(&config, &need, &facts) else { panic!() };
        assert!(!fresh.recipient_changes);
        need.recipient = Some("r-a".into());
        let Outcome::Chosen(changed) = choose(&config, &need, &facts) else { panic!() };
        assert!(changed.recipient_changes);
        need.recipient = Some("r-b".into());
        let Outcome::Chosen(same) = choose(&config, &need, &facts) else { panic!() };
        assert!(!same.recipient_changes);
    }

    #[test]
    fn 规则写了思考强度就用它没写就沿用() {
        let facts = |m: &ModelRef| Some(healthy(&m.provider));
        let mut with = rule(TaskKind::Plan, &[("a", "x")]);
        with.reasoning_effort = Some(ReasoningEffort::Max);
        let Outcome::Chosen(chosen) = choose(&config(vec![with]), &need(TaskKind::Plan), &facts) else { panic!() };
        assert_eq!(chosen.reasoning_effort, Some(ReasoningEffort::Max));
        let without = rule(TaskKind::Plan, &[("a", "x")]);
        let Outcome::Chosen(chosen) = choose(&config(vec![without]), &need(TaskKind::Plan), &facts) else { panic!() };
        assert_eq!(chosen.reasoning_effort, None);
    }

    #[test]
    fn 换一家重试只列别家过得了关的候选() {
        let config = config(vec![rule(TaskKind::Edit, &[("a", "x"), ("b", "y"), ("c", "z"), ("a", "w")])]);
        let facts = |m: &ModelRef| match m.provider.as_str() {
            "c" => Some(Facts { tools: false, ..healthy("c") }),
            other => Some(healthy(other)),
        };
        let found = alternatives(&config, &need(TaskKind::Edit), "a", &facts);
        assert_eq!(found.iter().map(|c| (c.model.label(), c.index)).collect::<Vec<_>>(), [("b/y".to_string(), 1)]);
        assert!(alternatives(&config, &need(TaskKind::Plan), "a", &facts).is_empty());
    }

    #[test]
    fn 规则的问题都查得出来() {
        let mut dup_kind = vec![rule(TaskKind::Plan, &[("a", "x")]), rule(TaskKind::Plan, &[("b", "y")])];
        assert_eq!(config(dup_kind.clone()).check(), [RuleProblem::DuplicateKind(TaskKind::Plan)]);
        dup_kind.truncate(1);
        assert!(config(dup_kind).check().is_empty());
        assert_eq!(config(vec![rule(TaskKind::Edit, &[])]).check(), [RuleProblem::NoModels(TaskKind::Edit)]);
        let many = rule(TaskKind::Edit, &[("a", "1"), ("a", "2"), ("a", "3"), ("a", "4")]);
        assert_eq!(config(vec![many]).check(), [RuleProblem::TooManyModels(TaskKind::Edit)]);
        let twice = rule(TaskKind::Review, &[("a", "1"), ("b", "2"), ("a", "1")]);
        assert_eq!(config(vec![twice]).check(), [RuleProblem::DuplicateModel(TaskKind::Review, model("a", "1"))]);
        // 刚好三个候选是允许的
        assert!(config(vec![rule(TaskKind::Edit, &[("a", "1"), ("a", "2"), ("a", "3")])]).check().is_empty());
    }

    #[test]
    fn 规则有变化版本才加一而且与排列顺序无关() {
        let base = RoutingConfig::default();
        let first =
            base.updated(true, vec![rule(TaskKind::Review, &[("a", "x")]), rule(TaskKind::Plan, &[("b", "y")])]);
        assert_eq!(first.revision, 1);
        assert_eq!(first.rules[0].kind, TaskKind::Plan, "按固定的任务顺序排");
        // 同一套规则换个排列、只切开关：版本不变
        let same =
            first.updated(false, vec![rule(TaskKind::Plan, &[("b", "y")]), rule(TaskKind::Review, &[("a", "x")])]);
        assert_eq!((same.revision, same.enabled, &same.rules), (1, false, &first.rules));
        // 候选顺序也是规则的一部分
        let reordered =
            first.updated(true, vec![rule(TaskKind::Plan, &[("b", "y")]), rule(TaskKind::Review, &[("z", "q")])]);
        assert_eq!(reordered.revision, 2);
    }

    #[test]
    fn 记录里写着规则版本选了谁和跳过了谁() {
        let config = config(vec![rule(TaskKind::Review, &[("a", "x"), ("b", "y")])]);
        let facts = |m: &ModelRef| match m.provider.as_str() {
            "a" => Some(Facts { has_key: false, tools: false, ..healthy("a") }),
            other => Some(healthy(other)),
        };
        let Outcome::Chosen(chosen) = choose(&config, &need(TaskKind::Review), &facts) else { panic!() };
        let trace = RouteTrace::of(&chosen);
        assert_eq!(
            (trace.kind, trace.revision, trace.index, trace.model.clone()),
            (TaskKind::Review, 3, 1, model("b", "y"))
        );
        assert_eq!(
            trace.skipped,
            [SkippedTrace { model: model("a", "x"), missing: vec!["key".into(), "tools".into()] }]
        );
        // 落盘再读回来是同一份
        let json = serde_json::to_string(&trace).unwrap();
        assert_eq!(serde_json::from_str::<RouteTrace>(&json).unwrap(), trace);
        assert!(trace.text().contains("a/x") && trace.text().contains("b/y"));
    }

    #[test]
    fn 只有服务商那边的问题才提示换一家重试() {
        let retryable: Vec<FailureKind> =
            FailureKind::ALL.into_iter().filter(|kind| failure_is_provider_side(*kind)).collect();
        assert_eq!(
            retryable,
            [
                FailureKind::Auth,
                FailureKind::RateLimit,
                FailureKind::ContextOverflow,
                FailureKind::Server,
                FailureKind::Network,
                FailureKind::Protocol,
                FailureKind::Timeout,
            ],
            "请求本身有问题、配置、预算、工具反复失败之类换一家也一样"
        );
    }

    #[test]
    fn 每种缺的条件都有短代码和泛称而且文字说得出来() {
        let all = [
            Missing::Gone,
            Missing::Protocol("x".into()),
            Missing::Key,
            Missing::LocalOnly,
            Missing::Tools,
            Missing::Images,
            Missing::Context { need: 10, budget: 5 },
            Missing::Price("没钱了".into()),
        ];
        let codes: Vec<&str> = all.iter().map(Missing::code).collect();
        let mut unique = codes.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), all.len(), "短代码不重复：{codes:?}");
        for missing in &all {
            let label = Missing::code_label(missing.code());
            assert_ne!(label, missing.code(), "{} 要有自己的泛称", missing.code());
            assert!(!missing.text().is_empty());
        }
        assert_eq!(Missing::code_label("something-new"), "something-new", "不认识的短代码原样显示");
    }

    #[test]
    fn 价格被账本拒绝也算缺条件() {
        let config = config(vec![rule(TaskKind::Plan, &[("a", "x")])]);
        let money = Money { units: 1_000_000, currency: "USD".into() };
        let quoted = Quote { input: Some(money.clone()), at_most: Some(money), refused: None };
        let ok = |_: &ModelRef| Some(Facts { quote: quoted.clone(), ..healthy("a") });
        let Outcome::Chosen(chosen) = choose(&config, &need(TaskKind::Plan), &ok) else { panic!() };
        assert_eq!(chosen.quote, quoted);
    }
}
