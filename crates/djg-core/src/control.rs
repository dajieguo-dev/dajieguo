//! 对一次运行下指令的契约：操作哪一次运行、做什么、结果怎样。
//!
//! 界面（任务中心）与引擎之间只传这些带明确目标的值，不靠「当前选中的会话」之类的隐含状态：
//! 用户点击时看到的是哪一次运行的哪个版本，引擎就只对那一个版本生效，别的会话、别的运行纹丝不动。

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::event::AgentStatus;

/// 一次运行此刻的控制状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunControl {
    Running,
    /// 已请求暂停，等当前这一步（已发出的请求、正在执行的工具）结束后在下一次派发前停住。
    PauseRequested,
    Paused,
    Stopping,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunAction {
    /// 协作式暂停当前运行：不冻结外部进程，下一次派发前停住。
    Pause,
    Resume,
    /// 停止本次：阻止新派发、取消本次运行的交互、令牌和后台作业；排着的消息保留并暂停队列。
    Stop,
    /// 停止并清空排队的消息（由用户确认后才调用）。
    StopAndClear,
    /// 只暂停队列：当前运行照常做完，下一条不自动开始。
    PauseQueue,
    ResumeQueue,
}

/// 操作的结果。界面据此决定是提示、刷新还是什么都不做。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlResult {
    /// 已受理。
    Accepted,
    /// 这次运行已经结束，或指令的效果已经达成。
    AlreadyDone,
    /// 用户看到的版本已过期（运行换了一轮、权限变了……），刷新后再决定。
    Stale,
    /// 这个任务不归本进程管（别的窗口、命令行或已归档），只能看。
    ReadOnly,
    /// 这一类任务不支持这个操作（比如定时任务的「暂停当前运行」）。
    NotSupported,
}

/// 指令的目标。`expected_revision` 是用户点击时看到的运行控制版本。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunTarget {
    pub root_session_id: String,
    pub run_id: Uuid,
    pub expected_revision: u64,
}

/// 一次运行此刻的样子，给任务中心画行用。
#[derive(Clone, Debug)]
pub struct RunSnapshot {
    pub run_id: Uuid,
    pub control: RunControl,
    /// 运行控制版本：只在新运行开始、暂停/继续/停止、队列暂停切换、权限变化时递增。
    pub revision: u64,
    /// 当前阶段。
    pub status: AgentStatus,
    /// 排着的用户消息数。
    pub queued: usize,
    /// 队列暂停（含只暂停了队列）。
    pub queue_paused: bool,
}

/// 这个会话的写入权在谁手里。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunOwner {
    /// 本进程（可以控制）。
    ThisProcess,
    /// 别的进程正持有写锁：只能看。
    OtherProcess,
    /// 没人持有。
    Nobody,
}

/// 把若干段文字折成一个版本号（FNV-1a）。同一输入永远同一结果，各段之间用分隔符隔开，不会串位。
pub fn revision_hash<'a>(parts: impl IntoIterator<Item = &'a str>) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for part in parts {
        for byte in part.bytes().chain(std::iter::once(0x1f)) {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    hash
}

/// 权限版本的外部来源：权限插件里的规则、「本会话允许」、联网与沙箱设置，变化时返回不同的值。
pub trait PolicySource: Send + Sync {
    fn revision(&self, root_session_id: &str) -> u64;
}

/// 用户点击审批时看到的那一条交互的身份。引擎核对一致才放行。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InteractionGuard {
    pub interaction_id: String,
    pub call_id: String,
    pub root_session_id: String,
    pub tool: String,
    /// 工具参数的摘要（审批绑定发生时的参数，不转给下一次重试）。
    pub args_digest: String,
    pub policy_revision: u64,
}
