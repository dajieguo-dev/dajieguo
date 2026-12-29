//! 系统电源与活动状态声明：防止系统自动休眠或对后台任务限速（App Nap）。
//!
//! - `PreventSleep`：阻止电脑进入空闲休眠（屏幕仍可正常息屏），同时防止 macOS App Nap 限速。
//!   开启「防止电脑休眠」设置（默认开启）或存在进行中的 `/sleep` 倒计时时生效。
//! - `KeepResponsive`：仅防止 macOS App Nap 限速，允许系统空闲休眠（当用户关闭了防休眠开关但仍有任务在跑时）。
//! - `Off`：收回所有电源与活动声明。

#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2::runtime::{NSObjectProtocol, ProtocolObject};
#[cfg(target_os = "macos")]
use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};

/// 期望的电源与活动保持级别。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ActivityMode {
    #[default]
    Off,
    /// 仅防后台限速（允许系统休眠）。
    KeepResponsive,
    /// 阻止系统空闲休眠（屏幕仍可息屏）并防后台限速。
    PreventSleep,
}

/// 持有期间向操作系统声明对应的活动/防休眠状态，释放时自动收回。
#[derive(Default)]
pub struct Activity {
    mode: ActivityMode,
    #[cfg(target_os = "macos")]
    token: Option<Retained<ProtocolObject<dyn NSObjectProtocol>>>,
    #[cfg(target_os = "linux")]
    inhibitor: Option<std::process::Child>,
}

impl Activity {
    /// 切换到目标模式；模式未变化时什么也不做，可在每次状态刷新时安全调用。
    pub fn set(&mut self, next: ActivityMode) {
        if self.mode == next {
            return;
        }
        self.release();
        self.mode = next;
        match next {
            ActivityMode::Off => {}
            ActivityMode::KeepResponsive => self.acquire(false),
            ActivityMode::PreventSleep => self.acquire(true),
        }
    }

    fn acquire(&mut self, prevent_sleep: bool) {
        #[cfg(target_os = "macos")]
        {
            let info = NSProcessInfo::processInfo();
            let (options, reason_text) = if prevent_sleep {
                (NSActivityOptions::UserInitiated, ::djg_l10n::t!("大结果正在保持电脑不休眠以执行任务或等待指令"))
            } else {
                (NSActivityOptions::UserInitiatedAllowingIdleSystemSleep, ::djg_l10n::t!("大结果的 Agent 正在运行任务"))
            };
            let reason = NSString::from_str(reason_text);
            self.token = Some(info.beginActivityWithOptions_reason(options, &reason));
        }
        #[cfg(target_os = "windows")]
        {
            const ES_CONTINUOUS: u32 = 0x80000000;
            const ES_SYSTEM_REQUIRED: u32 = 0x00000001;
            // SAFETY: 声明 Win32 kernel32 的标准函数 `SetThreadExecutionState`，调用约定与签名均与 Windows SDK 一致。
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            let flags = if prevent_sleep { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS };
            // SAFETY: Win32 kernel32 标准函数，传入位掩码无指针或内存所有权问题。
            unsafe {
                SetThreadExecutionState(flags);
            }
        }
        #[cfg(target_os = "linux")]
        {
            if prevent_sleep {
                use std::process::{Command, Stdio};
                if let Ok(child) = Command::new("systemd-inhibit")
                    .args([
                        "--what=idle",
                        "--who=Dajieguo",
                        "--why=Keep computer awake while Dajieguo is active",
                        "sleep",
                        "infinity",
                    ])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    self.inhibitor = Some(child);
                }
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
        let _ = prevent_sleep;
    }

    fn release(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if let Some(token) = self.token.take() {
                let info = NSProcessInfo::processInfo();
                // SAFETY: token 来自同一个 NSProcessInfo 的 beginActivityWithOptions，且这里取走后只结束一次。
                unsafe { info.endActivity(&token) }
            }
        }
        #[cfg(target_os = "windows")]
        {
            const ES_CONTINUOUS: u32 = 0x80000000;
            // SAFETY: 声明 Win32 kernel32 的标准函数 `SetThreadExecutionState`，调用约定与签名均与 Windows SDK 一致。
            unsafe extern "system" {
                fn SetThreadExecutionState(es_flags: u32) -> u32;
            }
            // SAFETY: Win32 kernel32 标准函数，重置连续执行状态以允许系统恢复休眠。
            unsafe {
                SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(mut child) = self.inhibitor.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.set(ActivityMode::Off);
    }
}

#[cfg(test)]
mod tests {
    use super::{Activity, ActivityMode};

    #[test]
    fn 电源活动模式切换与默认防休眠配置() {
        assert!(djg_plugins::config::UiSettings::default().prevent_sleep);
        let mut act = Activity::default();
        assert_eq!(act.mode, ActivityMode::Off);
        act.set(ActivityMode::KeepResponsive);
        assert_eq!(act.mode, ActivityMode::KeepResponsive);
        act.set(ActivityMode::PreventSleep);
        assert_eq!(act.mode, ActivityMode::PreventSleep);
        act.set(ActivityMode::PreventSleep);
        assert_eq!(act.mode, ActivityMode::PreventSleep);
        act.set(ActivityMode::Off);
        assert_eq!(act.mode, ActivityMode::Off);
    }
}
