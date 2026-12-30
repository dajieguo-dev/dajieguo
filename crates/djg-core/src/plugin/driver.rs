// 回合驱动 ABI v2。两个仓库共用，不依赖 std。已有编号不可重排。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Signal {
    History = 0,
    Pressure,
    Overflow,
    TruncatedCalls,
    TruncatedText,
    ParallelIdle,
    ParallelBusy,
    Saturated,
    Barrier,
    Exclusive,
    Flush,
    ToolsDone,
    ToolsFailed,
    Stop,
    Mail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Command {
    Inherit = 0,
    RetainUsers,
    Summarize,
    PruneRetry,
    FailCalls,
    ContinueText,
    Finish,
    Spawn,
    Prepare,
    Serial,
    WaitAny,
    WaitHead,
    Drain,
    Sample,
    Checkpoint,
    TakeMail,
    InstallReady,
}

pub const SIGNALS: [Signal; 15] = {
    use Signal::*;
    [
        History,
        Pressure,
        Overflow,
        TruncatedCalls,
        TruncatedText,
        ParallelIdle,
        ParallelBusy,
        Saturated,
        Barrier,
        Exclusive,
        Flush,
        ToolsDone,
        ToolsFailed,
        Stop,
        Mail,
    ]
};

impl Signal {
    /// 仅能选择在当前位置安全且能够推进执行的原语。
    pub fn commands(self) -> &'static [Command] {
        use Command::*;
        match self {
            Self::History => &[Inherit, RetainUsers],
            Self::Pressure => &[Inherit, Summarize],
            Self::Overflow => &[Summarize, PruneRetry],
            Self::TruncatedCalls => &[Inherit, FailCalls],
            Self::TruncatedText => &[ContinueText, Finish],
            Self::ParallelIdle => &[Spawn, Prepare, Serial],
            Self::ParallelBusy => &[Spawn, Prepare, WaitAny, WaitHead, Drain],
            Self::Saturated | Self::Barrier | Self::Flush => &[WaitAny, WaitHead, Drain],
            Self::Exclusive => &[Serial],
            Self::ToolsDone | Self::ToolsFailed => &[Sample, Checkpoint],
            Self::Stop => &[Finish, InstallReady],
            Self::Mail => &[TakeMail, Finish],
        }
    }
}
