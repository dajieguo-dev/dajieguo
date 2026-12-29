//! 能力摘要：把「权限模式 + 沙箱 + 平台 + 规则」解释成用户看得懂的几句话。
//!
//! 摘要只用来说明，不是通行证：每次工具调用仍逐次走权限管线。生成它的代码（`djg-plugins` 的
//! `permission`）用和实际决策完全相同的函数判断，所以摘要说「需确认」的操作，真去做时也是「需确认」。

use serde::{Deserialize, Serialize};

/// 某一类操作的结论。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// 自动执行，不打扰。
    Allow,
    /// 每次都要用户确认。
    Ask,
    /// 一律拒绝。
    Deny,
    /// 看具体目标：有的直接允许、有的要确认、有的拒绝。
    Depends,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::Allow => ::djg_l10n::t!("允许"),
            Self::Ask => ::djg_l10n::t!("需确认"),
            Self::Deny => ::djg_l10n::t!("禁止"),
            Self::Depends => ::djg_l10n::t!("视目标决定"),
        }
    }

    /// 把一组具体目标的结论合成一个：全一样就是它，否则「视目标决定」。
    pub fn merge(all: impl IntoIterator<Item = Verdict>) -> Verdict {
        let mut iter = all.into_iter();
        let Some(first) = iter.next() else { return Verdict::Deny };
        if iter.all(|v| v == first) { first } else { Verdict::Depends }
    }
}

/// 一类操作的结论和原因。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub verdict: Verdict,
    pub reason: String,
}

impl Capability {
    pub fn new(verdict: Verdict, reason: impl Into<String>) -> Self {
        Self { verdict, reason: reason.into() }
    }
}

/// 模型请求的接收方（脱敏：只有主机名，没有路径、查询参数和认证信息）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecipientSummary {
    /// 服务商显示名。
    pub label: String,
    /// 主机名；本地服务就是 localhost 之类。
    pub host: String,
    /// 请求只发给本机，不出这台电脑。
    pub local: bool,
}

/// 一个会话（或新对话草稿、定时任务）当前生效的权限边界。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitySummary {
    /// 读取文件工具。
    pub read_scope: Capability,
    /// 修改文件工具。
    pub write_scope: Capability,
    /// 命令是否在沙箱里、没有沙箱时怎样。
    pub command_isolation: Capability,
    /// 沙箱里的命令能不能联网。
    pub command_network: Capability,
    /// 网页抓取工具。
    pub web_fetch: Capability,
    /// 操作电脑（截屏、点击、键盘）。
    pub computer: Capability,
    pub recipient: RecipientSummary,
    /// 权限版本：规则、模式、沙箱、联网设置变化时跟着变。审批绑定它，变了就要重新判断。
    pub policy_revision: u64,
}

impl CapabilitySummary {
    /// 按固定顺序列出各项（标题、结论），界面逐行画。
    pub fn rows(&self) -> [(&'static str, &Capability); 6] {
        [
            (::djg_l10n::t!("读取文件"), &self.read_scope),
            (::djg_l10n::t!("修改文件"), &self.write_scope),
            (::djg_l10n::t!("运行命令"), &self.command_isolation),
            (::djg_l10n::t!("命令联网"), &self.command_network),
            (::djg_l10n::t!("网页访问"), &self.web_fetch),
            (::djg_l10n::t!("操作电脑"), &self.computer),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 合并结论_一致就保留_不一致视目标决定() {
        assert_eq!(Verdict::merge([Verdict::Allow, Verdict::Allow]), Verdict::Allow);
        assert_eq!(Verdict::merge([Verdict::Allow, Verdict::Ask]), Verdict::Depends);
        assert_eq!(Verdict::merge([]), Verdict::Deny);
    }
}
