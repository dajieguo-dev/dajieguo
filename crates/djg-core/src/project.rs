//! 项目级模型偏好（方案 P06）。
//!
//! 一个项目可以有自己默认用的模型、思考强度和上下文上限。引擎只认这里的接口，偏好存在哪里、
//! 怎么改由插件和界面负责。选哪个模型的优先级是：调用方显式给的（`SessionPatch`、定时任务自己选的模型）
//! → 项目偏好 → 全局默认。已经存在的会话保留创建时的快照，之后改偏好不会让它们换模型。
//!
//! 偏好里只有服务商和模型的名字，没有密钥：密钥始终在设置的服务商里。偏好指向的东西失效了
//! （服务商删了、模型没了、服务商换了地址）就是 [`PreferenceProblem`]：开新对话时直接报错，
//! 不退回全局默认，免得本来限定在本机的项目悄悄把内容发去云端。

use std::path::Path;

use crate::llm::{ModelRef, ReasoningEffort};

/// 上下文上限的下限（token）。系统提示词和工具说明本身就要几千，再小的窗口什么也做不了。
pub const MIN_CONTEXT_LIMIT: u64 = 8_000;

/// 模型自己的窗口再受项目上限约束：上限比窗口大就以窗口为准，也不会低于 [`MIN_CONTEXT_LIMIT`]。
/// 引擎压缩上下文和界面画用量条用的是同一个算法。
pub fn limited_window(nominal: u64, limit: Option<u64>) -> u64 {
    limit.map_or(nominal, |limit| nominal.min(limit.max(MIN_CONTEXT_LIMIT)))
}

/// 项目选定的模型。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPreference {
    pub model: ModelRef,
    /// 思考强度；没选就跟随全局默认。
    pub reasoning_effort: Option<ReasoningEffort>,
    /// 上下文上限（token）：比模型自己的窗口小时，自动压缩按这个算。只对偏好里的这个模型生效。
    pub context_limit: Option<u64>,
    /// 用户保存偏好时确认过的接收方指纹（和 [`crate::Harness::recipient_for`] 同一种）。
    /// 之后服务商的协议或地址变了，就要用户重新确认。
    pub recipient: String,
}

/// 偏好存在哪里由实现者决定。
pub trait ProjectModels: Send + Sync {
    /// 工作区所在项目的偏好：没有偏好是 `Ok(None)`，读不出来是 `Err`（原因给用户看）。
    fn preference(&self, workspace: &Path) -> Result<Option<ModelPreference>, String>;
}

/// 一个新会话在某个工作区里用什么起步。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartingModel {
    /// 没有任何可用的模型时是 `None`。
    pub model: Option<ModelRef>,
    pub reasoning_effort: ReasoningEffort,
    /// 来自项目偏好（否则是全局默认）。
    pub from_project: bool,
}

/// 项目偏好现在用不了，要用户修好之后才能在这个项目里开新对话。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreferenceProblem {
    /// 偏好里的服务商已经不在设置里了。
    ProviderGone(ModelRef),
    /// 服务商还在，但它的模型清单里没有这个模型了。
    ModelGone(ModelRef),
    /// 服务商的协议或地址和用户确认时不一样了。
    RecipientChanged(ModelRef),
    /// 偏好读不出来，不能当作「没有偏好」：那样可能悄悄换到别的服务商。
    Unreadable(String),
}

impl std::fmt::Display for PreferenceProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProviderGone(model) => f.write_str(&::djg_l10n::t!(
                "这个项目选定的模型服务「{provider}」已经不在设置里了。请在「项目设置」里重新选择模型，或改回跟随全局设置。";
                provider: &model.provider
            )),
            Self::ModelGone(model) => f.write_str(&::djg_l10n::t!(
                "这个项目选定的模型「{model}」在服务商「{provider}」里找不到了。请在「项目设置」里重新选择模型，或改回跟随全局设置。";
                model: &model.model,
                provider: &model.provider
            )),
            Self::RecipientChanged(model) => f.write_str(&::djg_l10n::t!(
                "服务商「{provider}」的地址或协议自上次为这个项目确认后变了。为避免把项目内容发到没确认过的地方，请在「项目设置」里重新确认模型，或改回跟随全局设置。";
                provider: &model.provider
            )),
            Self::Unreadable(reason) => f.write_str(&::djg_l10n::t!(
                "读取这个项目的模型偏好失败，为避免用错模型，暂时不能开始新对话：{reason}";
                reason: reason
            )),
        }
    }
}

impl std::error::Error for PreferenceProblem {}
