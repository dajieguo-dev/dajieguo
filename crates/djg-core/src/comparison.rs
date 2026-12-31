//! 多模型结果比较。
//!
//! 用户在对话里选中一条自己发的消息，把它连同当时的上下文原样发给最多 3 个模型，并排看各家怎么答。
//!
//! 边界：
//! - 快照在开始比较那一刻固定：选中那条消息之前的对话（工具调用和结果拍平成文字）、图片、任务标准。
//!   每个候选收到的内容一字不差，之后会话里再发生什么都不影响它；
//! - 候选没有工具，也不带项目记忆和项目说明，只靠快照回答，不会动用户的任何文件；
//! - 每个目标先单独核对：协议、密钥、图片、上下文、价格与预算、会话只能发给本机的限制、新的接收方要用户确认。
//!   有一个过不了关，整次比较就不开始，不会悄悄少发或多发；
//! - 先在账本里把所有目标的预算全部预留成功，才开始发请求；任何一个预留失败，已经预留的全部释放，一个请求也不发；
//! - 每个候选是一个独立的任务：一路断流、失败、被取消，都不影响别的候选。取消只释放确定没发出的预留，
//!   已经发出的请求保留预留、等用量核对，绝不当作免费；
//! - 比较的结果只留在比较记录里，不写进原会话，也不进入主上下文。用户选用某个方案时，
//!   界面只把它放进原会话输入框当草稿，真正的改动照常走工具与审批。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use futures::StreamExt as _;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::Harness;
use crate::billing::{Quote, RequestPurpose};
use crate::compaction::{estimate_text_tokens, estimate_tokens};
use crate::context::ContextFilter;
use crate::event::{FinishReason, HarnessEvent};
use crate::failure::FailureKind;
use crate::harness::{UsageReceipt, new_id, track_usage};
use crate::llm::{
    LlmAdapter, LlmError, LlmRequest, ModelRef, OutputLimit, ProviderConfig, ReasoningEffort, StreamChunk,
};
use crate::message::{Message, Part, Role, StepTiming, Usage};
use crate::routing::{Missing, Need, RouteContext, TaskKind, assess};
use crate::session::{PrefixError, Session, SessionMeta};

/// 最多同时比较几个模型。
pub const MAX_TARGETS: usize = 3;
/// 至少要有几个模型才叫比较。
pub const MIN_TARGETS: usize = 2;
/// 「最近几条」发送范围保留的消息条数（含被比较的这条）。
pub const RECENT_MESSAGES: usize = 6;
/// 每个候选最多生成多少 token。
pub const MAX_OUTPUT_TOKENS: u32 = 16_384;
/// 每个候选的回答最多保留多少字符，再长的截掉、并在结果上标明。
pub const MAX_OUTPUT_CHARS: usize = 200_000;
/// 任务标准最多多少字符。
pub const MAX_CRITERIA_CHARS: usize = 4_000;
/// 工具结果拍平成文字后，每条最多保留多少字符。
const TOOL_RESULT_CHARS: usize = 4_000;
/// 拍平后的工具调用参数最多保留多少字符。
const TOOL_ARGUMENT_CHARS: usize = 400;
/// 记在比较记录里的问题原文最多多少字符。
const QUESTION_CHARS: usize = 2_000;
/// 内存里最多留几次已经结束、却没能存进存储的比较。
const KEPT_IN_MEMORY: usize = 20;
/// 一个会话最多读回几次比较记录。
const LISTED: usize = 30;
/// 界面刷新的最小间隔：流式文字攒一攒再通知。
const FLUSH_EVERY: Duration = Duration::from_millis(150);

/// 发给每个候选的系统提示：说清楚这是一次并排比较，没有工具。
// l10n:ignore
const SYSTEM_PROMPT: &str = "You are one of several models answering the same message so that a person can compare the answers side by side.\n\
Earlier tool calls in this conversation were turned into plain text and no tools are available now: answer from the conversation alone.\n\
Do not claim to have run commands or changed files. If the answer needs something you cannot see, say what is missing instead of guessing.\n\
Reply in the language of the user's last message.";

/// 任务标准在问题后面的小标题。
// l10n:ignore
const CRITERIA_HEADING: &str = "Standard for a good answer (set by the user):";

/// 带多少上下文。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// 这条消息之前的整段对话。
    #[default]
    Full,
    /// 最近几条。
    Recent,
    /// 只发这条消息本身。
    Question,
}

impl Scope {
    pub const ALL: [Self; 3] = [Self::Full, Self::Recent, Self::Question];

    pub fn label(self) -> String {
        match self {
            Self::Full => ::djg_l10n::t!("整段上下文").into(),
            Self::Recent => ::djg_l10n::t!("最近 {n} 条"; n: RECENT_MESSAGES),
            Self::Question => ::djg_l10n::t!("只发这个问题").into(),
        }
    }

    pub fn description(self) -> String {
        match self {
            Self::Full => {
                ::djg_l10n::t!("这条消息之前的全部对话。工具调用和结果会拍平成文字，每条结果最多留一部分。").into()
            }
            Self::Recent => {
                ::djg_l10n::t!("只带这条消息和它前面的几条，一共最多 {n} 条，省钱也更容易放进小窗口。"; n: RECENT_MESSAGES)
            }
            Self::Question => ::djg_l10n::t!("不带任何历史，只把这条消息（和任务标准）发给每个模型。").into(),
        }
    }
}

/// 用户在对话框里定下的比较：比哪条消息、发多少上下文、比哪几个模型。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Draft {
    pub session: String,
    /// 选中的那条用户消息的事件序号。
    pub question_seq: u64,
    pub scope: Scope,
    /// 带不带图片（这条消息里的和前文里的）。
    pub images: bool,
    /// 任务标准：什么样的回答算好。和问题一起发给每个候选，也记在比较里；可以不写。
    pub criteria: String,
    pub targets: Vec<ModelRef>,
}

/// 附件清单里的一项：发给每个候选的一张图片。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    pub media_type: String,
    pub bytes: u64,
}

/// 固定下来的输入。每个候选收到的就是它，一字不差。
struct Snapshot {
    question: String,
    messages: Vec<Message>,
    attachments: Vec<Attachment>,
    /// 因为没勾「带图片」而没有发出的图片数。
    omitted_images: usize,
    digest: String,
    /// `messages` 的 token 估算（不含系统提示）。
    tokens: u64,
}

/// 一个目标的核对结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetPlan {
    pub model: ModelRef,
    /// 接收方指纹；模型已经不在设置里时是空的。
    pub recipient: String,
    /// 服务就在本机。
    pub local: bool,
    /// 这个会话的内容从没发给过这个接收方：开始前要用户确认。
    pub needs_confirmation: bool,
    /// 这个目标要收到的输入估算（含系统提示）。
    pub input_tokens: u64,
    /// 账本对这一路请求的估价与预算核对。
    pub quote: Quote,
    /// 缺的条件。空就是可以发。
    pub missing: Vec<Missing>,
}

impl TargetPlan {
    pub fn ready(&self) -> bool {
        self.missing.is_empty()
    }
}

/// 比较开始之前给用户看的全部：发什么、发给谁、花多少、哪些发不了。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub session: String,
    pub question_seq: u64,
    /// 被比较的那条消息的文字（太长的截掉）。
    pub question: String,
    pub scope: Scope,
    /// 要发出的消息条数（含被比较的这条）。
    pub messages: usize,
    /// 这些消息的 token 估算（不含系统提示）。
    pub tokens: u64,
    pub attachments: Vec<Attachment>,
    /// 因为没勾「带图片」而没有发出的图片数。
    pub omitted_images: usize,
    /// 输入摘要：系统提示、消息和任务标准的 SHA-256。同样的输入摘要一定相同。
    pub digest: String,
    /// 这个会话的内容只能发给本机的模型。
    pub local_only: bool,
    pub targets: Vec<TargetPlan>,
}

/// 开始比较失败或比较的目标不能用的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComparisonError {
    /// 找不到会话，或者读不出来。
    Session(String),
    /// 子任务里的消息不做比较。
    Child,
    /// 没有这条消息，或者它不是用户自己发的。
    NoQuestion,
    /// 这条消息之前的对话后来被压缩成了摘要，当时的上下文找不回来。
    Compacted,
    /// 目标数量不对。
    Targets,
    /// 同一个模型选了两次。
    Duplicate(ModelRef),
    /// 任务标准太长。
    Criteria,
    /// 有目标现在不能发：每个目标缺什么。
    Blocked(Vec<(ModelRef, Vec<Missing>)>),
    /// 有目标要先确认新的接收方。
    Unconfirmed(Vec<ModelRef>),
    /// 账本不让预留某个目标的预算，整次比较没有开始。
    Refused { model: ModelRef, reason: String },
    /// 其他原因（项目上下文规则读不出来、项目偏好用不了……），文案可以直接给用户看。
    Failed(String),
}

impl std::fmt::Display for ComparisonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Session(reason) | Self::Failed(reason) => f.write_str(reason),
            Self::Child => f.write_str(::djg_l10n::t!("子任务里的消息不做多模型比较。")),
            Self::NoQuestion => f.write_str(::djg_l10n::t!("找不到这条消息，或者它不是你自己发的。")),
            Self::Compacted => f.write_str(::djg_l10n::t!(
                "这条消息之前的对话后来被压缩成了摘要，当时的上下文找不回来，没法原样比较。"
            )),
            Self::Targets => f.write_str(&::djg_l10n::t!(
                "要比较 {min} 到 {max} 个模型。";
                min: MIN_TARGETS,
                max: MAX_TARGETS
            )),
            Self::Duplicate(model) => f.write_str(&::djg_l10n::t!("{model} 选了两次。"; model: model.label())),
            Self::Criteria => f.write_str(&::djg_l10n::t!("任务标准最多 {max} 个字。"; max: MAX_CRITERIA_CHARS)),
            Self::Blocked(list) => {
                let list = list
                    .iter()
                    .map(|(model, missing)| {
                        let reasons = missing.iter().map(Missing::text).collect::<Vec<_>>().join(::djg_l10n::t!("、"));
                        ::djg_l10n::t!("{model}（{reasons}）"; model: model.label(), reasons: reasons)
                    })
                    .collect::<Vec<_>>()
                    .join(::djg_l10n::t!("；"));
                f.write_str(&::djg_l10n::t!("有模型现在不能用，比较没有开始：{list}"; list: list))
            }
            Self::Unconfirmed(models) => {
                let list = models.iter().map(ModelRef::label).collect::<Vec<_>>().join(::djg_l10n::t!("、"));
                f.write_str(&::djg_l10n::t!(
                    "这个会话的内容要发给新的接收方，请先逐个确认：{list}";
                    list: list
                ))
            }
            Self::Refused { model, reason } => f.write_str(&::djg_l10n::t!(
                "{model} 的预算预留没有通过，比较没有开始，一个请求也没有发出：{reason}";
                model: model.label(),
                reason: reason
            )),
        }
    }
}

impl std::error::Error for ComparisonError {}

/// 一路候选的进度。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetStatus {
    /// 预算已经预留，等并发名额。
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl TargetStatus {
    pub fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => ::djg_l10n::t!("排队中"),
            Self::Running => ::djg_l10n::t!("生成中"),
            Self::Done => ::djg_l10n::t!("已完成"),
            Self::Failed => ::djg_l10n::t!("失败"),
            Self::Cancelled => ::djg_l10n::t!("已取消"),
        }
    }
}

/// 一路候选：发给谁、答了什么、花了多久、用了多少。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TargetState {
    pub model: ModelRef,
    pub recipient: String,
    pub local: bool,
    /// 账本里这一路请求的编号；没有账本就是一个随机编号。
    pub request_id: String,
    pub status: TargetStatus,
    /// 目前收到的回答。取消、失败时保留已经收到的部分。
    #[serde(default)]
    pub text: String,
    /// 回答太长，后面的部分没有保留。
    #[serde(default)]
    pub truncated: bool,
    /// 失败或取消的原因，文案可以直接给用户看。
    #[serde(default)]
    pub failure: Option<String>,
    #[serde(default)]
    pub failure_kind: Option<FailureKind>,
    #[serde(default)]
    pub finish: Option<FinishReason>,
    #[serde(default)]
    pub usage: Option<Usage>,
    /// 开始发请求的时刻（UTC 毫秒）。
    #[serde(default)]
    pub started_at: Option<i64>,
    /// 从发出请求到收到第一块内容的毫秒数。
    #[serde(default)]
    pub first_ms: Option<u32>,
    /// 从发出请求到结束的毫秒数。
    #[serde(default)]
    pub elapsed_ms: Option<u32>,
}

impl TargetState {
    /// 每秒生成的 token 数；流太短（误差大过数字本身）、用量不明时不给。
    pub fn tokens_per_second(&self) -> Option<f32> {
        let (first, elapsed) = (self.first_ms?, self.elapsed_ms?);
        let tokens = self.usage?.output_tokens.min(u64::from(u32::MAX)) as u32;
        StepTiming { ttft_ms: first, gen_ms: elapsed.saturating_sub(first), tokens }.tps()
    }

    /// 在本地对已经收到的回答做的检查：只数事实（有没有正常结束、多长、代码块是否闭合），
    /// 不调用任何模型，也不把模型自己的说法当作检查结果。
    pub fn checks(&self) -> Vec<Check> {
        if !self.status.finished() {
            return Vec::new();
        }
        let text = self.text.trim();
        if text.is_empty() {
            return if self.status == TargetStatus::Done { vec![Check::Empty] } else { Vec::new() };
        }
        let complete = self.status == TargetStatus::Done && self.finish == Some(FinishReason::Stop) && !self.truncated;
        let mut checks = vec![if complete {
            Check::Complete
        } else {
            Check::Incomplete {
                reason: self.finish.filter(|_| self.status == TargetStatus::Done),
                truncated: self.truncated,
            }
        }];
        checks.push(Check::Size { chars: text.chars().count(), lines: text.lines().count() });
        let fences = text.lines().filter(|line| line.trim_start().starts_with("```")).count();
        if fences > 0 {
            checks.push(Check::Code { blocks: fences.div_ceil(2), unclosed: fences % 2 == 1 });
        }
        checks
    }
}

/// 一项本地检查的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Check {
    /// 模型自己说答完了。
    Complete,
    /// 没有完整结束。
    Incomplete {
        reason: Option<FinishReason>,
        truncated: bool,
    },
    /// 一个字也没有。
    Empty,
    Size {
        chars: usize,
        lines: usize,
    },
    Code {
        blocks: usize,
        unclosed: bool,
    },
}

impl Check {
    /// 这一项是不是「没问题」。
    pub fn ok(&self) -> bool {
        match self {
            Self::Complete | Self::Size { .. } => true,
            Self::Incomplete { .. } | Self::Empty => false,
            Self::Code { unclosed, .. } => !unclosed,
        }
    }

    pub fn text(&self) -> String {
        match self {
            Self::Complete => ::djg_l10n::t!("正常结束").into(),
            Self::Incomplete { truncated: true, .. } => ::djg_l10n::t!("回答太长，后面的部分没有保留").into(),
            Self::Incomplete { reason: Some(FinishReason::Length), .. } => {
                ::djg_l10n::t!("达到输出上限，回答被截断").into()
            }
            Self::Incomplete { reason: Some(FinishReason::ContentFilter), .. } => {
                ::djg_l10n::t!("被服务商的内容过滤拦下").into()
            }
            Self::Incomplete { reason: Some(FinishReason::ToolCalls), .. } => {
                ::djg_l10n::t!("想调用工具，这次不提供工具").into()
            }
            Self::Incomplete { reason: Some(FinishReason::LoopAborted), .. } => {
                ::djg_l10n::t!("输出陷入重复循环，已自动中止").into()
            }
            Self::Incomplete { .. } => ::djg_l10n::t!("没有完整结束").into(),
            Self::Empty => ::djg_l10n::t!("没有返回正文").into(),
            Self::Size { chars, lines } => ::djg_l10n::t!("{chars} 字，{lines} 行"; chars: chars, lines: lines),
            Self::Code { blocks, unclosed: false } => ::djg_l10n::t!("{blocks} 个代码块"; blocks: blocks),
            Self::Code { blocks, unclosed: true } => {
                ::djg_l10n::t!("{blocks} 个代码块，最后一个没有闭合"; blocks: blocks)
            }
        }
    }
}

/// 一次比较的全部：固定下来的输入、每一路候选的进度和结果。就是存下来的那份记录。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComparisonState {
    pub id: String,
    pub session: String,
    pub question_seq: u64,
    /// 被比较的那条消息的文字（太长的截掉）。
    pub question: String,
    pub scope: Scope,
    pub images: bool,
    #[serde(default)]
    pub criteria: String,
    /// 输入摘要，见 [`Plan::digest`]。
    pub digest: String,
    /// 发给每个候选的消息条数。
    pub messages: usize,
    /// 这些消息的 token 估算（不含系统提示）。
    pub tokens: u64,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub omitted_images: usize,
    #[serde(default)]
    pub local_only: bool,
    #[serde(default)]
    pub effort: ReasoningEffort,
    /// 开始的时刻（UTC 毫秒）。
    pub created_at: i64,
    #[serde(default)]
    pub finished_at: Option<i64>,
    /// 账本在预留时给的提示（预算用到多少了……），已经按当时的语言写好。
    #[serde(default)]
    pub notices: Vec<String>,
    pub targets: Vec<TargetState>,
}

impl ComparisonState {
    /// 每一路都已经有了结果（完成、失败或取消）。
    pub fn finished(&self) -> bool {
        self.targets.iter().all(|target| target.status.finished())
    }
}

/// 比较记录的存放处。比较开始、每一路结束时都会存一次；会话删除时连带删掉。
pub trait ComparisonStore: Send + Sync {
    fn save(&self, state: &ComparisonState) -> Result<(), String>;
    fn load(&self, id: &str) -> Result<Option<ComparisonState>, String>;
    /// 一个会话的比较，新的在前，最多 `limit` 次。
    fn list(&self, session: &str, limit: usize) -> Result<Vec<ComparisonState>, String>;
    fn delete_session(&self, session: &str) -> Result<(), String>;
}

/// 正在进行（或刚结束、还没存下来）的一次比较。
pub(crate) struct Live {
    id: String,
    session: String,
    state: Mutex<ComparisonState>,
    /// 取消整次比较。
    cancel: CancellationToken,
    /// 取消某一路（都是 `cancel` 的子令牌）。
    targets: Vec<CancellationToken>,
}

/// 引擎里的比较登记处。
pub(crate) struct Registry {
    live: Mutex<HashMap<String, Arc<Live>>>,
    store: Option<Arc<dyn ComparisonStore>>,
}

impl Registry {
    pub(crate) fn new(store: Option<Arc<dyn ComparisonStore>>) -> Self {
        Self { live: Mutex::new(HashMap::new()), store }
    }
}

/// 开始比较要一起准备好的东西。
struct Built {
    plan: Plan,
    snapshot: Snapshot,
    session: Arc<Session>,
    effort: ReasoningEffort,
}

/// 一路候选预留好的请求。
struct Reserved {
    request_id: String,
    provider: ProviderConfig,
    adapter: Arc<dyn LlmAdapter>,
    max_tokens: u32,
    receipt: Option<UsageReceipt>,
}

/// 一路候选是怎么结束的。
enum End {
    Done(FinishReason),
    Failed(LlmError),
    Cancelled,
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

fn message(role: Role, parts: Vec<Part>) -> Message {
    Message { role, parts, reasoning: None, tool_calls: Vec::new(), tool_call_id: None, provider_data: None }
}

// ---- 快照 ----------------------------------------------------------------------------------------

/// 工具调用的参数，压成一行、截短。
fn brief_arguments(arguments: &serde_json::Value) -> String {
    let text = match arguments {
        serde_json::Value::String(raw) => raw.clone(),
        other => other.to_string(),
    };
    clip(&text, TOOL_ARGUMENT_CHARS)
}

/// 把带工具的历史拍平成只有「用户 / 助手」两种角色的纯文字：候选没有工具，也认不得别家的工具调用格式。
/// 助手的思考内容和私有回传数据不带；工具调用写成一行说明，工具结果算作用户这一侧的文字；相邻的同角色消息合并。
fn flatten(history: Vec<Message>) -> Vec<Message> {
    let mut names: HashMap<String, String> = HashMap::new();
    let mut out: Vec<Message> = Vec::new();
    for item in history {
        let (role, parts) = match item.role {
            Role::System => continue,
            Role::User => {
                let parts = item
                    .parts
                    .into_iter()
                    .map(|part| match part {
                        // l10n:ignore
                        Part::ImageRef { .. } => Part::text("[image omitted]"),
                        other => other,
                    })
                    .collect();
                (Role::User, parts)
            }
            Role::Assistant => {
                let mut lines = Vec::new();
                let text = item.text();
                if !text.trim().is_empty() {
                    lines.push(text);
                }
                for call in &item.tool_calls {
                    names.insert(call.id.clone(), call.name.clone());
                    // l10n:ignore
                    lines.push(format!("[tool call: {} {}]", call.name, brief_arguments(&call.arguments)));
                }
                if lines.is_empty() {
                    continue;
                }
                (Role::Assistant, vec![Part::text(lines.join("\n"))])
            }
            Role::Tool => {
                let name = item.tool_call_id.as_ref().and_then(|id| names.get(id)).map_or("tool", String::as_str);
                let (text, _) = crate::tool::limit_text(&item.text(), TOOL_RESULT_CHARS);
                let images =
                    item.parts.iter().filter(|p| matches!(p, Part::ImageRef { .. } | Part::Image { .. })).count();
                // l10n:ignore
                let mut body = format!("[tool result: {name}]\n{text}");
                if images > 0 {
                    // l10n:ignore
                    body.push_str(&format!("\n[{images} image(s) omitted]"));
                }
                (Role::User, vec![Part::text(body)])
            }
        };
        match out.last_mut() {
            Some(last) if last.role == role => last.parts.extend(parts),
            _ => out.push(message(role, parts)),
        }
    }
    out
}

/// 去掉所有图片（消息只剩图片时留一句说明）；返回去掉了几张。
fn drop_images(messages: &mut [Message]) -> usize {
    let mut removed = 0;
    for item in messages {
        let before = item.parts.len();
        item.parts.retain(|part| !matches!(part, Part::Image { .. }));
        let gone = before - item.parts.len();
        removed += gone;
        if gone > 0 && item.parts.is_empty() {
            // l10n:ignore
            item.parts.push(Part::text("[image omitted]"));
        }
    }
    removed
}

fn manifest(messages: &[Message]) -> Vec<Attachment> {
    let mut attachments = Vec::new();
    for part in messages.iter().flat_map(|m| &m.parts) {
        if let Part::Image { media_type, data, name } = part {
            attachments.push(Attachment {
                name: name
                    .clone()
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| format!("image-{}", attachments.len() + 1)),
                media_type: media_type.clone(),
                // base64 每 4 个字符对应 3 个字节
                bytes: data.len() as u64 / 4 * 3,
            });
        }
    }
    attachments
}

fn digest_of(messages: &[Message]) -> String {
    let mut digest = Sha256::new();
    digest.update(SYSTEM_PROMPT.as_bytes());
    digest.update([0]);
    digest.update(serde_json::to_vec(messages).unwrap_or_default());
    crate::hex_lower(&digest.finalize())
}

impl Harness {
    fn comparison_snapshot(
        &self,
        session: &Session,
        meta: &SessionMeta,
        draft: &Draft,
    ) -> Result<Snapshot, ComparisonError> {
        let rules = self.context_rules(&meta.workspace).map_err(ComparisonError::Failed)?;
        let filter = rules.has_path_rules().then(|| ContextFilter::new(self.tools(), &rules, &meta.workspace));
        let mut history = session.history_through(draft.question_seq, filter.as_ref()).map_err(|e| match e {
            PrefixError::Missing => ComparisonError::NoQuestion,
            PrefixError::Compacted => ComparisonError::Compacted,
        })?;
        let question = history.pop().filter(|m| m.role == Role::User).ok_or(ComparisonError::NoQuestion)?;
        let question_text = clip(&question.text(), QUESTION_CHARS);

        let mut messages = flatten(history);
        match draft.scope {
            Scope::Full => {}
            Scope::Recent => {
                let keep = RECENT_MESSAGES - 1;
                messages.drain(..messages.len().saturating_sub(keep));
            }
            Scope::Question => messages.clear(),
        }
        // 范围切在中间时可能从助手的回答开始：模型协议要求从用户的话开始
        while messages.first().is_some_and(|m| m.role == Role::Assistant) {
            messages.remove(0);
        }

        let mut parts = question.parts;
        let criteria = draft.criteria.trim();
        if !criteria.is_empty() {
            parts.push(Part::text(format!("{CRITERIA_HEADING}\n{criteria}")));
        }
        match messages.last_mut() {
            Some(last) if last.role == Role::User => last.parts.extend(parts),
            _ => messages.push(message(Role::User, parts)),
        }
        let omitted_images = if draft.images { 0 } else { drop_images(&mut messages) };
        Ok(Snapshot {
            question: question_text,
            attachments: manifest(&messages),
            omitted_images,
            digest: digest_of(&messages),
            tokens: estimate_tokens(&messages),
            messages,
        })
    }

    /// 把一次比较要发的东西和每个目标此刻能不能发都核对一遍。只读：不改会话、不发请求、不预留任何预算。
    pub fn plan_comparison(&self, draft: &Draft) -> Result<Plan, ComparisonError> {
        Ok(self.build_comparison(draft)?.plan)
    }

    fn build_comparison(&self, draft: &Draft) -> Result<Built, ComparisonError> {
        if draft.targets.len() > MAX_TARGETS {
            return Err(ComparisonError::Targets);
        }
        for (index, model) in draft.targets.iter().enumerate() {
            if draft.targets[..index].contains(model) {
                return Err(ComparisonError::Duplicate(model.clone()));
            }
        }
        if draft.criteria.chars().count() > MAX_CRITERIA_CHARS {
            return Err(ComparisonError::Criteria);
        }
        let session = self.session(&draft.session).map_err(|e| ComparisonError::Session(e.to_string()))?;
        let meta = session.meta();
        if meta.is_child() {
            return Err(ComparisonError::Child);
        }
        // 项目选定的模型用不了：不能当作没有偏好继续，否则限定在本机的项目可能被悄悄送去云端
        let start =
            self.starting_model(&meta.workspace).map_err(|problem| ComparisonError::Failed(problem.to_string()))?;
        let snapshot = self.comparison_snapshot(&session, &meta, draft)?;
        let exposure = self.exposure(&meta, &start, true);
        let input_tokens = snapshot.tokens.saturating_add(estimate_text_tokens(SYSTEM_PROMPT));
        // 比较不用工具，和「总结」一样不要求工具能力；这里的任务类型只是借来填 `Need`，不参与任何规则
        let need = Need {
            kind: TaskKind::Summarize,
            tools: false,
            images: !snapshot.attachments.is_empty(),
            context_tokens: input_tokens,
            local_only: exposure.local_only,
            recipient: exposure.recipient.clone(),
        };
        let effort = meta.reasoning_effort;
        let cx = RouteContext { need, meta, session: Some(session.clone()), new_input: None };
        let targets = draft
            .targets
            .iter()
            .map(|model| {
                let facts = self.facts_with(model, &cx, RequestPurpose::Comparison, Some(MAX_OUTPUT_TOKENS));
                let missing = assess(&cx.need, facts.clone()).err().unwrap_or_default();
                let needs_confirmation = facts.as_ref().is_some_and(|facts| match &exposure.recipient {
                    Some(recipient) => *recipient != facts.recipient,
                    None => true,
                });
                TargetPlan {
                    model: model.clone(),
                    recipient: facts.as_ref().map(|f| f.recipient.clone()).unwrap_or_default(),
                    local: facts.as_ref().is_some_and(|f| f.local),
                    needs_confirmation,
                    input_tokens,
                    quote: facts.map(|f| f.quote).unwrap_or_default(),
                    missing,
                }
            })
            .collect();
        let plan = Plan {
            session: draft.session.clone(),
            question_seq: draft.question_seq,
            question: snapshot.question.clone(),
            scope: draft.scope,
            messages: snapshot.messages.len(),
            tokens: snapshot.tokens,
            attachments: snapshot.attachments.clone(),
            omitted_images: snapshot.omitted_images,
            digest: snapshot.digest.clone(),
            local_only: exposure.local_only,
            targets,
        };
        Ok(Built { plan, snapshot, session, effort })
    }

    // ---- 开始 ----

    /// 开始比较，返回比较的编号。`confirmed` 是用户已经逐个确认过「内容要发给新的接收方」的模型。
    ///
    /// 重新核对一遍（界面上的清单可能已经过期）；有目标不能发、有新的接收方没确认、预算预留不下来，都直接拒绝，
    /// 此时一个请求也不会发出，已经预留的预算全部释放。全部预留成功之后，每一路各自独立地发请求。
    /// 不改原会话：不写事件、不动它记着的接收方、不占它的 token 预算。
    pub fn start_comparison(&self, draft: &Draft, confirmed: &[ModelRef]) -> Result<String, ComparisonError> {
        if !(MIN_TARGETS..=MAX_TARGETS).contains(&draft.targets.len()) {
            return Err(ComparisonError::Targets);
        }
        let built = self.build_comparison(draft)?;
        let blocked: Vec<_> = built
            .plan
            .targets
            .iter()
            .filter(|target| !target.ready())
            .map(|target| (target.model.clone(), target.missing.clone()))
            .collect();
        if !blocked.is_empty() {
            return Err(ComparisonError::Blocked(blocked));
        }
        let unconfirmed: Vec<ModelRef> = built
            .plan
            .targets
            .iter()
            .filter(|target| target.needs_confirmation && !confirmed.contains(&target.model))
            .map(|target| target.model.clone())
            .collect();
        if !unconfirmed.is_empty() {
            return Err(ComparisonError::Unconfirmed(unconfirmed));
        }

        // 先全部预留，再开始发：任何一个预留不下来，已经预留的就地释放，一个请求也不发
        let id = new_id();
        let mut reserved: Vec<Reserved> = Vec::new();
        let mut notices: Vec<String> = Vec::new();
        for target in &built.plan.targets {
            match self.reserve_comparison_request(&id, &built, target) {
                Ok((request, more)) => {
                    reserved.push(request);
                    for note in more {
                        if !notices.contains(&note) {
                            notices.push(note);
                        }
                    }
                }
                Err(e) => {
                    for request in &mut reserved {
                        if let Some(receipt) = request.receipt.as_mut() {
                            receipt.release("comparison_not_started");
                        }
                    }
                    return Err(e);
                }
            }
        }

        let plan = &built.plan;
        let cancel = CancellationToken::new();
        let state = ComparisonState {
            id: id.clone(),
            session: draft.session.clone(),
            question_seq: draft.question_seq,
            question: plan.question.clone(),
            scope: draft.scope,
            images: draft.images,
            criteria: draft.criteria.trim().to_owned(),
            digest: plan.digest.clone(),
            messages: plan.messages,
            tokens: plan.tokens,
            attachments: plan.attachments.clone(),
            omitted_images: plan.omitted_images,
            local_only: plan.local_only,
            effort: built.effort,
            created_at: now_ms(),
            finished_at: None,
            notices,
            targets: plan
                .targets
                .iter()
                .zip(&reserved)
                .map(|(target, request)| TargetState {
                    model: target.model.clone(),
                    recipient: target.recipient.clone(),
                    local: target.local,
                    request_id: request.request_id.clone(),
                    status: TargetStatus::Queued,
                    text: String::new(),
                    truncated: false,
                    failure: None,
                    failure_kind: None,
                    finish: None,
                    usage: None,
                    started_at: None,
                    first_ms: None,
                    elapsed_ms: None,
                })
                .collect(),
        };
        let live = Arc::new(Live {
            id: id.clone(),
            session: draft.session.clone(),
            targets: reserved.iter().map(|_| cancel.child_token()).collect(),
            cancel,
            state: Mutex::new(state),
        });
        self.comparisons().live.lock().insert(id.clone(), live.clone());
        self.persist_comparison(&live);
        self.touch_comparison(&live);

        for (index, reserved) in reserved.into_iter().enumerate() {
            let job = Job {
                request: LlmRequest {
                    model: plan.targets[index].model.model.clone(),
                    system: SYSTEM_PROMPT.to_owned(),
                    messages: built.snapshot.messages.clone(),
                    tools: Vec::new(),
                    max_tokens: Some(reserved.max_tokens),
                    limit_source: None,
                    cache_hint: crate::llm::CacheHint::Default,
                    cache_key: None,
                    temperature: None,
                    reasoning_effort: built.effort,
                },
                provider: reserved.provider,
                adapter: reserved.adapter,
                receipt: reserved.receipt,
            };
            let (harness, live) = (self.clone(), live.clone());
            self.runtime().spawn(async move { harness.run_comparison_target(live, index, job).await });
        }
        Ok(id)
    }

    /// 在账本里为一路候选登记并预留。账本不让预留就是 `Refused`。
    fn reserve_comparison_request(
        &self,
        comparison_id: &str,
        built: &Built,
        target: &TargetPlan,
    ) -> Result<(Reserved, Vec<String>), ComparisonError> {
        let model = &target.model;
        let gone = || ComparisonError::Blocked(vec![(model.clone(), vec![Missing::Gone])]);
        let provider = self.provider(&model.provider).ok_or_else(gone)?;
        provider.model(&model.model).ok_or_else(gone)?;
        let adapter = self.adapter(&provider.protocol).ok_or_else(|| {
            ComparisonError::Blocked(vec![(model.clone(), vec![Missing::Protocol(provider.protocol.clone())])])
        })?;
        // 比较的回答不用很长：模型的输出上限再高，也只到这里。只能用默认值的按这个数算
        let cap = match self.output_limit(model) {
            OutputLimit::Default => MAX_OUTPUT_TOKENS,
            limit => limit.tokens().min(MAX_OUTPUT_TOKENS),
        };
        let mut plan = self.request_plan(
            &provider,
            model,
            RequestPurpose::Comparison,
            1,
            Some(built.session.as_ref()),
            target.input_tokens,
            Some(cap),
            !built.snapshot.attachments.is_empty(),
        );
        // 比较不属于会话正在跑的那一轮，也不是定时任务发的：不占那一轮的上限，不记到自动化的预算上
        plan.record.run_id = None;
        plan.record.task_id = None;
        plan.record.group_id = None;
        plan.record.comparison_id = Some(comparison_id.to_owned());
        let request_id = plan.record.id.clone();
        let (receipt, max_tokens, notices) = match self.ledger() {
            Some(ledger) => {
                let grant = ledger
                    .begin(plan)
                    .map_err(|e| ComparisonError::Refused { model: model.clone(), reason: e.to_string() })?;
                (
                    Some(UsageReceipt::new(grant.receipt)),
                    grant.max_output.map_or(cap, |tightened| tightened.min(cap)),
                    grant.notices,
                )
            }
            None => (None, cap, Vec::new()),
        };
        Ok((Reserved { request_id, provider, adapter, max_tokens, receipt }, notices))
    }

    // ---- 每一路候选 ----

    async fn run_comparison_target(&self, live: Arc<Live>, index: usize, job: Job) {
        struct TargetPanicGuard {
            harness: Harness,
            live: Arc<Live>,
            index: usize,
            settled: bool,
        }
        impl Drop for TargetPanicGuard {
            fn drop(&mut self) {
                if self.settled {
                    return;
                }
                let error = LlmError::Protocol("comparison target panicked".into());
                self.harness.settle_comparison_target(&self.live, self.index, End::Failed(error), Streamed::default());
            }
        }

        let mut guard = TargetPanicGuard { harness: self.clone(), live: live.clone(), index, settled: false };
        let cancel = live.targets[index].clone();
        let Job { provider, adapter, request, mut receipt } = job;
        let settings = self.settings();
        let first = Duration::from_secs(settings.first_response_timeout_secs.clamp(1, 86400));
        let idle = Duration::from_secs(settings.idle_timeout_secs.max(10));

        // 并发名额：排队的时候预留已经占着，取消就释放它
        let slots = self.request_slots();
        let permit = tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            permit = slots.acquire() => Some(permit),
        };
        let Some(_permit) = permit else {
            // 请求根本没发出，预留可以放心释放
            if let Some(receipt) = receipt.as_mut() {
                receipt.release("cancelled");
            }
            guard.settled = true;
            self.settle_comparison_target(&live, index, End::Cancelled, Streamed::default());
            return;
        };
        if cancel.is_cancelled() {
            if let Some(receipt) = receipt.as_mut() {
                receipt.release("cancelled");
            }
            guard.settled = true;
            self.settle_comparison_target(&live, index, End::Cancelled, Streamed::default());
            return;
        }
        if let Some(receipt) = receipt.as_mut()
            && let Err(e) = receipt.handle.dispatched()
        {
            // 写不进账本就不能发请求
            receipt.release("ledger_unavailable");
            let error = LlmError::Config(::djg_l10n::t!("本地记账异常：{e}"; e: e));
            guard.settled = true;
            self.settle_comparison_target(&live, index, End::Failed(error), Streamed::default());
            return;
        }
        {
            let mut state = live.state.lock();
            let target = &mut state.targets[index];
            target.status = TargetStatus::Running;
            target.started_at = Some(now_ms());
        }
        self.touch_comparison(&live);

        let started = Instant::now();
        let mut streamed = Streamed::default();
        let end = self
            .stream_comparison_target(
                &live,
                index,
                &cancel,
                (first, idle),
                (&provider, adapter, request),
                receipt,
                started,
                &mut streamed,
            )
            .await;
        streamed.elapsed_ms = started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        guard.settled = true;
        self.settle_comparison_target(&live, index, end, streamed);
    }

    /// 发出请求并读完整条流。返回时流已经丢掉，账本里的预留已经按实际用量结算（或保留待核对）。
    #[allow(clippy::too_many_arguments)]
    async fn stream_comparison_target(
        &self,
        live: &Live,
        index: usize,
        cancel: &CancellationToken,
        (first, idle): (Duration, Duration),
        (provider, adapter, request): (&ProviderConfig, Arc<dyn LlmAdapter>, LlmRequest),
        mut receipt: Option<UsageReceipt>,
        started: Instant,
        streamed: &mut Streamed,
    ) -> End {
        // 从发出请求到收到第一块内容共用一个期限
        let opened = tokio::select! {
            biased;
            _ = cancel.cancelled() => return End::Cancelled,
            opened = tokio::time::timeout(first, async {
                let stream = match adapter.stream(provider, request).await {
                    Ok(stream) => stream,
                    Err(e) => {
                        // 服务商明确拒绝（认证、限流、参数错误）不产生费用；网络与服务端错误无法确定，保留预留
                        if let Some(receipt) = receipt.as_mut() {
                            receipt.rejected_by(&e);
                        }
                        return Err(e);
                    }
                };
                let mut stream = track_usage(stream, receipt.take());
                let head = stream
                    .next()
                    .await
                    .ok_or_else(|| LlmError::Protocol(::djg_l10n::t!("模型没有返回任何内容。").into()))??;
                Ok::<_, LlmError>((head, stream))
            }) => opened,
        };
        let (head, mut stream) = match opened {
            Ok(Ok(opened)) => opened,
            Ok(Err(e)) => return End::Failed(e),
            Err(_) => return End::Failed(LlmError::IdleTimeout),
        };

        let mut pending = Some(head);
        let mut tick = tokio::time::interval(FLUSH_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_chunk = Instant::now();
        let mut dirty = false;
        let mut finish = None;
        let mut chars = 0usize;
        let end = loop {
            let next = match pending.take() {
                Some(head) => Some(Ok(head)),
                None => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break End::Cancelled,
                    _ = tick.tick() => {
                        if std::mem::take(&mut dirty) {
                            self.touch_comparison(live);
                        }
                        if last_chunk.elapsed() >= idle {
                            break End::Failed(LlmError::IdleTimeout);
                        }
                        continue;
                    }
                    next = stream.next() => next,
                },
            };
            let chunk = match next {
                None => {
                    break match finish {
                        Some(FinishReason::Interrupted | FinishReason::Error) => {
                            End::Failed(LlmError::Protocol(::djg_l10n::t!("服务商在回答中途报告了错误。").into()))
                        }
                        Some(reason) => End::Done(reason),
                        None => End::Failed(LlmError::Protocol(::djg_l10n::t!("模型没有说完，连接就断开了。").into())),
                    };
                }
                Some(Err(e)) => break End::Failed(e),
                Some(Ok(chunk)) => chunk,
            };
            last_chunk = Instant::now();
            if !matches!(chunk, StreamChunk::Usage(_) | StreamChunk::Finish(_)) && streamed.first_ms.is_none() {
                streamed.first_ms = Some(started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32);
            }
            match chunk {
                StreamChunk::Text(text) => {
                    let mut state = live.state.lock();
                    let target = &mut state.targets[index];
                    let room = MAX_OUTPUT_CHARS.saturating_sub(chars);
                    let count = text.chars().count();
                    if count > room {
                        target.text.extend(text.chars().take(room));
                        target.truncated = true;
                        chars = MAX_OUTPUT_CHARS;
                    } else {
                        target.text.push_str(&text);
                        chars += count;
                    }
                    dirty = true;
                }
                StreamChunk::Usage(usage) => streamed.usage = Some(usage),
                StreamChunk::Finish(reason) => finish = Some(reason),
                StreamChunk::Reasoning(_) | StreamChunk::ToolCallDelta { .. } | StreamChunk::ProviderData(_) => {}
            }
        };
        // 丢掉流，账本里的预留就在这里结算
        drop(stream);
        end
    }

    /// 一路候选有了结果：记进状态、存下来、通知界面。
    fn settle_comparison_target(&self, live: &Arc<Live>, index: usize, end: End, streamed: Streamed) {
        {
            let mut state = live.state.lock();
            let target = &mut state.targets[index];
            target.usage = streamed.usage;
            target.first_ms = streamed.first_ms;
            target.elapsed_ms = Some(streamed.elapsed_ms);
            match end {
                End::Done(reason) => {
                    target.status = TargetStatus::Done;
                    target.finish = Some(reason);
                }
                End::Failed(e) => {
                    target.status = TargetStatus::Failed;
                    target.failure = Some(e.to_string());
                    target.failure_kind = Some(FailureKind::from_llm(&e));
                }
                End::Cancelled => {
                    target.status = TargetStatus::Cancelled;
                    target.failure = Some(::djg_l10n::t!("已取消。已经发出的请求仍可能产生费用，见账本。").into());
                }
            }
            if state.finished() && state.finished_at.is_none() {
                state.finished_at = Some(now_ms());
            }
        }
        let saved = self.persist_comparison(live);
        if live.state.lock().finished() {
            self.retire_comparison(live, saved);
        }
        self.touch_comparison(live);
    }

    fn touch_comparison(&self, live: &Live) {
        self.bus().emit(HarnessEvent::ComparisonChanged { id: live.id.clone() });
    }

    /// 存一次。会话已经删掉（登记处里没有这次比较了）就不存，免得留下无主的记录。
    fn persist_comparison(&self, live: &Live) -> bool {
        let registry = self.comparisons();
        let Some(store) = &registry.store else { return false };
        let save_once = || -> Option<Result<(), String>> {
            // 持着登记处的锁存：删会话的一边先摘掉登记再删记录，两边不会交错出一条无主的记录
            let live_map = registry.live.lock();
            if !live_map.contains_key(&live.id) {
                return None;
            }
            let state = live.state.lock().clone();
            Some(store.save(&state))
        };
        let run = || {
            let Some(first) = save_once() else { return false };
            match first {
                Ok(()) => true,
                Err(first) => {
                    // 退避休眠放在锁外，避免阻塞其它比较查询和 UI 刷新。
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    match save_once() {
                        None => false,
                        Some(Ok(())) => true,
                        Some(Err(e)) => {
                            log::warn!("多模型比较 {} 的记录没能保存（首次：{first}；重试：{e}）", live.id);
                            false
                        }
                    }
                }
            }
        };
        if tokio::runtime::Handle::try_current()
            .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(run)
        } else {
            run()
        }
    }

    /// 比较全部结束：存下来了就不必再占内存；没存下来的（没有存储或写不进去）只留最近几次。
    fn retire_comparison(&self, live: &Live, mut saved: bool) {
        if !saved && self.comparisons().store.is_some() {
            saved = self.persist_comparison(live);
        }
        let mut live_map = self.comparisons().live.lock();
        if saved {
            live_map.remove(&live.id);
            return;
        }
        let mut finished: Vec<(i64, String)> = live_map
            .values()
            .filter_map(|other| {
                let state = other.state.lock();
                state.finished().then(|| (state.created_at, other.id.clone()))
            })
            .collect();
        if finished.len() > KEPT_IN_MEMORY {
            finished.sort();
            let extra = finished.len() - KEPT_IN_MEMORY;
            for (_, id) in finished.into_iter().take(extra) {
                live_map.remove(&id);
            }
        }
    }

    // ---- 查看与取消 ----

    /// 一次比较现在的样子：进行中的取内存里的，结束的从存储里读。
    pub fn comparison(&self, id: &str) -> Option<ComparisonState> {
        let registry = self.comparisons();
        let live = registry.live.lock().get(id).cloned();
        if let Some(live) = live {
            return Some(live.state.lock().clone());
        }
        match registry.store.as_ref()?.load(id) {
            Ok(state) => state.map(settle_orphans),
            Err(e) => {
                log::warn!("多模型比较的记录没能读出来：{e}");
                None
            }
        }
    }

    /// 一个会话做过的比较，新的在前；正在进行的也在里面。
    pub fn comparisons_for(&self, session: &str) -> Vec<ComparisonState> {
        let registry = self.comparisons();
        let mut found: Vec<ComparisonState> = registry
            .live
            .lock()
            .values()
            .filter(|live| live.session == session)
            .map(|live| live.state.lock().clone())
            .collect();
        if let Some(store) = &registry.store {
            match store.list(session, LISTED) {
                Ok(saved) => {
                    for state in saved {
                        if !found.iter().any(|other| other.id == state.id) {
                            found.push(settle_orphans(state));
                        }
                    }
                }
                Err(e) => log::warn!("多模型比较的记录没能读出来：{e}"),
            }
        }
        found.sort_by_key(|state| std::cmp::Reverse(state.created_at));
        found
    }

    /// 取消一次比较（`target` 为空）或其中的一路。已经结束的不受影响，已经发出的请求仍会按实际用量结算。
    /// 找不到这次比较（已经结束、或不是这个进程在跑的）返回 `false`。
    pub fn cancel_comparison(&self, id: &str, target: Option<usize>) -> bool {
        let Some(live) = self.comparisons().live.lock().get(id).cloned() else { return false };
        match target {
            Some(index) => match live.targets.get(index) {
                Some(token) => {
                    token.cancel();
                    true
                }
                None => false,
            },
            None => {
                live.cancel.cancel();
                true
            }
        }
    }

    /// 会话删除：停掉它还在进行的比较，删掉它所有的比较记录。
    pub(crate) fn forget_comparisons(&self, session: &str) {
        let registry = self.comparisons();
        let gone: Vec<Arc<Live>> = {
            let mut live_map = registry.live.lock();
            let ids: Vec<String> =
                live_map.values().filter(|live| live.session == session).map(|live| live.id.clone()).collect();
            ids.iter().filter_map(|id| live_map.remove(id)).collect()
        };
        for live in gone {
            live.cancel.cancel();
        }
        if let Some(store) = &registry.store
            && let Err(e) = store.delete_session(session)
        {
            log::warn!("多模型比较的记录没能删除：{e}");
        }
    }
}

/// 存下来时还没结束、而这个进程里又没有在跑它的比较：应用退出时被打断了，不能一直显示「生成中」。
fn settle_orphans(mut state: ComparisonState) -> ComparisonState {
    for target in &mut state.targets {
        if !target.status.finished() {
            target.status = TargetStatus::Cancelled;
            target.failure = Some(::djg_l10n::t!("没有等到这一路的结果：应用在比较进行中退出了。").into());
        }
    }
    state
}

/// 一路候选要发出去的东西。
struct Job {
    provider: ProviderConfig,
    adapter: Arc<dyn LlmAdapter>,
    request: LlmRequest,
    receipt: Option<UsageReceipt>,
}

/// 流读到的结果。
#[derive(Default)]
struct Streamed {
    usage: Option<Usage>,
    first_ms: Option<u32>,
    elapsed_ms: u32,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::message::ToolCall;
    use crate::tool::ToolImage;

    fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall { id: id.into(), name: name.into(), arguments }
    }

    /// 带思考内容和私有数据的助手消息：拍平时都不该留下。
    fn assistant_calling(text: &str, calls: Vec<ToolCall>) -> Message {
        Message {
            tool_calls: calls,
            reasoning: Some("private thoughts".into()),
            provider_data: Some(json!({"signature": "sig"})),
            ..Message::assistant(text)
        }
    }

    fn image(name: Option<&str>, data: &str) -> Part {
        Part::Image { media_type: "image/png".into(), data: data.into(), name: name.map(str::to_owned) }
    }

    #[test]
    fn 拍平后只剩用户和助手且相邻的同角色合并() {
        let flat = flatten(vec![
            Message::user("q1"),
            assistant_calling("", vec![call("c1", "read", json!({"path": "a"}))]),
            Message::tool_result("c1", "body"),
            Message::user("q2"),
            Message::system("never sent"),
        ]);
        let roles: Vec<Role> = flat.iter().map(|m| m.role).collect();
        assert_eq!(roles, [Role::User, Role::Assistant, Role::User]);
        // 没有文字只有工具调用的助手消息只剩那一行说明
        assert_eq!(flat[1].text(), "[tool call: read {\"path\":\"a\"}]");
        // 工具结果算用户这一侧，和紧跟着的用户消息合并成一条
        assert_eq!(flat[2].parts.len(), 2);
        assert_eq!(flat[2].text(), "[tool result: read]\nbody\nq2");
        assert!(flat.iter().all(|m| m.reasoning.is_none() && m.provider_data.is_none() && m.tool_calls.is_empty()));
    }

    #[test]
    fn 找不到名字的结果_过长的结果_带图片的结果都有交代() {
        let long = "y".repeat(TOOL_RESULT_CHARS * 3);
        let shot = ToolImage { file: "shot.png".into(), media_type: "image/png".into(), width: 1, height: 1 };
        let flat = flatten(vec![
            Message::user("q"),
            Message::assistant("a"),
            Message::tool_result("orphan", "late result"),
            Message::assistant("b"),
            Message::tool_result("orphan", long),
            Message::assistant("c"),
            Message::tool_result_with_images("orphan", "see picture", [shot.clone(), shot]),
        ]);
        let results: Vec<String> = flat.iter().filter(|m| m.role == Role::User).skip(1).map(Message::text).collect();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0], "[tool result: tool]\nlate result", "an unknown call id falls back to a generic name");
        assert!(results[1].chars().count() < TOOL_RESULT_CHARS + 200, "a long result is cut: {}", results[1].len());
        assert!(results[2].ends_with("[2 image(s) omitted]"), "{}", results[2]);
        assert!(flat.iter().flat_map(|m| &m.parts).all(|p| matches!(p, Part::Text { .. })), "no image part survives");
    }

    #[test]
    fn 助手发来的空消息不进快照() {
        let flat = flatten(vec![Message::user("q"), assistant_calling("  ", Vec::new()), Message::user("q2")]);
        assert_eq!(flat.len(), 1, "the empty assistant message vanishes and the two user messages merge");
        assert_eq!(flat[0].text(), "q\nq2");
    }

    #[test]
    fn 工具调用的参数压成一行且截短() {
        let long = json!({"text": "x".repeat(TOOL_ARGUMENT_CHARS * 2)});
        let line = brief_arguments(&long);
        assert_eq!(line.chars().count(), TOOL_ARGUMENT_CHARS + 1);
        assert!(line.ends_with('…') && !line.contains('\n'));
        // 模型给出非法 JSON 时参数是原始文字：原样，不再套一层引号
        assert_eq!(brief_arguments(&json!("{broken")), "{broken");
    }

    #[test]
    fn 去掉图片时只剩图片的消息留一句说明() {
        let mut messages = vec![
            Message::user_parts(vec![Part::text("look"), image(None, "AAAA")]),
            Message::assistant("seen"),
            Message::user_parts(vec![image(None, "BBBB"), image(None, "CCCC")]),
        ];
        assert_eq!(drop_images(&mut messages), 3);
        assert_eq!(messages[0].parts, vec![Part::text("look")], "the text stays");
        assert_eq!(
            messages[2].parts,
            vec![Part::text("[image omitted]")],
            "a message that held only images keeps a note"
        );
        assert_eq!(drop_images(&mut messages), 0, "nothing left to drop");
    }

    #[test]
    fn 附件清单按出现的顺序列出每张图片() {
        let messages = vec![
            Message::user_parts(vec![Part::text("a"), image(Some("shot.png"), "AAAAAAAA")]),
            Message::assistant("b"),
            Message::user_parts(vec![image(None, "AAAA"), image(Some("  "), "AAAAAAAAAAAA")]),
        ];
        let names: Vec<(String, u64)> = manifest(&messages).into_iter().map(|a| (a.name, a.bytes)).collect();
        assert_eq!(
            names,
            [("shot.png".to_owned(), 6), ("image-2".to_owned(), 3), ("image-3".to_owned(), 9)],
            "unnamed images get a number; base64 is 3 bytes per 4 characters"
        );
        assert!(manifest(&[Message::user("text only")]).is_empty());
    }

    #[test]
    fn 输入摘要随内容变化_同样的内容摘要相同() {
        let one = vec![Message::user("q")];
        assert_eq!(digest_of(&one), digest_of(&[Message::user("q")]));
        assert_eq!(digest_of(&one).len(), 64);
        assert_ne!(digest_of(&one), digest_of(&[Message::user("q2")]));
        assert_ne!(digest_of(&one), digest_of(&[Message::assistant("q")]), "the role counts");
        assert_ne!(digest_of(&one), digest_of(&[]), "the messages count");
    }

    #[test]
    fn 比较记录的字段只增不删_旧记录里缺的字段有默认值() {
        let target = json!({
            "model": {"provider": "p", "model": "m"}, "recipient": "r", "local": false, "request_id": "x",
            "status": "done"
        });
        let state: ComparisonState = serde_json::from_value(json!({
            "id": "c", "session": "s", "question_seq": 3, "question": "q", "scope": "recent", "images": true,
            "digest": "d", "messages": 2, "tokens": 10, "created_at": 1, "targets": [target]
        }))
        .unwrap();
        assert_eq!(state.scope, Scope::Recent);
        assert!(state.criteria.is_empty() && state.attachments.is_empty() && state.notices.is_empty());
        assert_eq!(state.effort, ReasoningEffort::default());
        assert!(state.finished_at.is_none() && !state.local_only);
        let one = &state.targets[0];
        assert_eq!(one.status, TargetStatus::Done);
        assert!(one.text.is_empty() && one.usage.is_none() && one.failure.is_none() && !one.truncated);
        // 写出去再读回来不变
        let again: ComparisonState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(again, state);
    }
}
