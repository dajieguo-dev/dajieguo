use std::path::{Path, PathBuf};

use crate::harness::Harness;
use crate::session::SessionMeta;

pub struct PromptContext<'a> {
    pub harness: &'a Harness,
    pub meta: &'a SessionMeta,
    pub workspace: &'a Path,
    /// 当前对模型可见的工具名。
    pub tools: &'a [String],
    pub model: &'a crate::ModelRef,
    pub model_label: String,
}

/// 系统提示由若干有序 section 拼成。顺序和内容越稳定，前缀缓存命中越高。
pub trait PromptSection: Send + Sync {
    fn id(&self) -> &str;
    fn order(&self) -> i32;
    fn render(&self, cx: &PromptContext<'_>) -> Option<String>;

    /// 同 [`render`](Self::render)，同时把这个 section 拆成用户可以单独管理的几块（指令文件、技能、
    /// 固定的文件……），供「上下文」面板估算和排除。引擎只调用这一个，文字和拆分出自同一次渲染，
    /// 面板上的数字才和实际发出去的一致。默认不拆；会拆的 section 覆盖它，并让 `render` 直接取它的文字。
    fn render_with_parts(&self, cx: &PromptContext<'_>) -> Option<(String, Vec<PromptPart>)> {
        self.render(cx).map(|text| (text, Vec::new()))
    }
}

/// 用户可以对系统提示里的某一块做什么：排除它，或者取消固定它。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextTarget {
    /// 用户自己的全局指令文件。
    GlobalInstructions,
    /// 项目里的一个文件（绝对路径）。
    Path(PathBuf),
    /// 一个技能（名字）。
    Skill(String),
    /// 一个固定的文件区段（固定项的 id）。
    Pin(String),
    /// 一条项目记忆（记忆的 id）。
    Memory(String),
}

/// 一块内容这次没有照常发送、或者值得提醒用户的原因。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PartIssue {
    /// 固定的文件自固定以来改过了（发送的是现在的内容）。
    Changed,
    /// 内容太长，只发送了开头一部分。
    Truncated,
    /// 文件找不到了。
    Missing,
    /// 固定已经过期。
    Expired,
    /// 路径被排除规则挡住了。
    Excluded,
    /// 项目记忆加起来超过了上限，这一条这次没有发送。
    OverLimit,
    /// 读不出来（原因给用户看）。
    Unreadable(String),
}

/// 系统提示里可以单独管理的一块。
#[derive(Clone, Debug)]
pub struct PromptPart {
    /// 给人看的名字（路径、技能名）。
    pub label: String,
    /// 它在系统提示里占的文字。为空表示这一块这次没有发送（见 `issue`）。
    pub text: String,
    pub target: Option<ContextTarget>,
    pub issue: Option<PartIssue>,
}

/// 一个 section 渲染出来的文字，以及它拆出的块。
#[derive(Clone, Debug)]
pub struct SectionText {
    pub id: String,
    pub text: String,
    pub parts: Vec<PromptPart>,
}

/// 系统提示的构成。`text` 就是发给模型的那一份，`sections` 是它的来源。
#[derive(Clone, Debug, Default)]
pub struct PromptBreakdown {
    pub text: String,
    pub sections: Vec<SectionText>,
}

impl PromptBreakdown {
    pub(crate) fn cache_hint(&self) -> crate::llm::CacheHint {
        let mut bytes = 0;
        for section in self.sections.iter().filter(|section| !section.text.is_empty()) {
            if matches!(section.id.as_str(), "mode" | "workspace" | "memory" | "environment" | "date" | "pins") {
                return if bytes == 0 {
                    crate::llm::CacheHint::Default
                } else {
                    crate::llm::CacheHint::SystemPrefix(bytes)
                };
            }
            bytes += usize::from(bytes != 0) * 2 + section.text.len();
        }
        crate::llm::CacheHint::Default
    }

    pub fn section(&self, id: &str) -> Option<&SectionText> {
        self.sections.iter().find(|s| s.id == id)
    }
}
