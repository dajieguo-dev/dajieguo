//! 主程序一侧的错误类型：macOS 上的真实客户端和其他系统上的「不支持」占位共用。

use std::fmt;

use crate::proto::{HELPER_APP_NAME, code};

#[derive(Clone, Debug)]
pub enum HostError {
    /// 系统不支持，或本机没法使用（原因已写好）。
    Unsupported(String),
    /// 找不到辅助程序。
    HelperMissing,
    Launch(String),
    /// 辅助进程没在运行。
    NotRunning,
    Timeout(&'static str),
    /// 辅助进程自己报告的错误。
    Remote {
        code: String,
        message: String,
    },
    Protocol(String),
}

impl HostError {
    /// 辅助进程报告的错误码。
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Remote { code, .. } => Some(code),
            _ => None,
        }
    }

    /// 给模型看的说明：要让它明白是权限问题、该怎么向用户交代，而不是一遍遍重试。
    pub fn model_text(&self) -> String {
        match self {
            Self::Remote { code: c, message } if c == code::NEED_SCREEN_RECORDING => {
                ::djg_l10n::t!("电脑操作失败：辅助程序还没有「屏幕录制」权限。请告诉用户到大结果的「设置 → 电脑操作」里授权（授权后需要重启辅助程序），授权完成前不要再重试。（{message}）"
            ; message: message)
            }
            Self::Remote { code: c, message } if c == code::NEED_ACCESSIBILITY => {
                ::djg_l10n::t!("电脑操作失败：辅助程序还没有「辅助功能」权限。请告诉用户到大结果的「设置 → 电脑操作」里授权，授权完成前不要再重试。（{message}）"; message: message)
            }
            Self::Remote { code: c, message } if c == code::BLOCKED => {
                ::djg_l10n::t!("这个操作出于安全考虑被拒绝了：{message}。不要绕过；如确有需要，请让用户亲自操作。"; message: message)
            }
            Self::Remote { message, .. } => ::djg_l10n::t!("电脑操作失败：{message}"; message: message),
            other => {
                ::djg_l10n::t!("电脑操作不可用：{other}。请告诉用户到大结果的「设置 → 电脑操作」里检查，不要反复重试。"; other: other)
            }
        }
    }
}

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(s) => write!(f, "{s}"),
            Self::HelperMissing => write!(
                f,
                "{}",
                ::djg_l10n::t!("没有找到电脑操作辅助程序（{HELPER_APP_NAME}）"; HELPER_APP_NAME: HELPER_APP_NAME)
            ),
            Self::Launch(s) => write!(f, "{}", ::djg_l10n::t!("无法启动辅助程序：{s}"; s: s)),
            Self::NotRunning => write!(f, "{}", ::djg_l10n::t!("辅助程序没有运行")),
            Self::Timeout(what) => write!(f, "{}", ::djg_l10n::t!("{what}超时"; what: what)),
            Self::Remote { message, .. } => write!(f, "{message}"),
            Self::Protocol(s) => write!(f, "{}", ::djg_l10n::t!("与辅助程序通信出错：{s}"; s: s)),
        }
    }
}

impl std::error::Error for HostError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 错误码只对远端错误可见() {
        let remote = HostError::Remote { code: code::BLOCKED.into(), message: "锁屏".into() };
        assert_eq!(remote.code(), Some("blocked"));
        assert_eq!(remote.to_string(), "锁屏");

        for err in [
            HostError::Unsupported("仅支持 macOS".into()),
            HostError::HelperMissing,
            HostError::Launch("open failed".into()),
            HostError::NotRunning,
            HostError::Timeout("连接"),
            HostError::Protocol("bad json".into()),
        ] {
            assert_eq!(err.code(), None, "{err:?}");
        }
    }

    #[test]
    fn display_文案覆盖所有分支并保留插入文本() {
        let app_name = HELPER_APP_NAME;
        let cases = [
            (HostError::Unsupported("原因 {x}".into()), "原因 {x}".to_string()),
            (
                HostError::HelperMissing,
                ::djg_l10n::t!("没有找到电脑操作辅助程序（{HELPER_APP_NAME}）"; HELPER_APP_NAME: app_name),
            ),
            (HostError::Launch("拒绝 {s}".into()), ::djg_l10n::t!("无法启动辅助程序：{s}"; s: "拒绝 {s}")),
            (HostError::NotRunning, ::djg_l10n::t!("辅助程序没有运行").to_string()),
            (HostError::Timeout("等待启动"), ::djg_l10n::t!("{what}超时"; what: "等待启动")),
            (HostError::Protocol("断开 {s}".into()), ::djg_l10n::t!("与辅助程序通信出错：{s}"; s: "断开 {s}")),
        ];
        for (err, expected) in cases {
            assert_eq!(err.to_string(), expected);
            let text = err.model_text();
            assert!(text.contains(&expected), "model_text = {text}, expected part = {expected}");
            assert!(text.contains("不要反复重试"));
        }
    }

    #[test]
    fn model_text_区分屏幕权限辅助权限安全拒绝与普通失败() {
        let screen = HostError::Remote { code: code::NEED_SCREEN_RECORDING.into(), message: "无权限".into() };
        assert_eq!(
            screen.model_text(),
            ::djg_l10n::t!("电脑操作失败：辅助程序还没有「屏幕录制」权限。请告诉用户到大结果的「设置 → 电脑操作」里授权（授权后需要重启辅助程序），授权完成前不要再重试。（{message}）"; message: "无权限")
        );

        let access = HostError::Remote { code: code::NEED_ACCESSIBILITY.into(), message: "无控制权限".into() };
        assert_eq!(
            access.model_text(),
            ::djg_l10n::t!("电脑操作失败：辅助程序还没有「辅助功能」权限。请告诉用户到大结果的「设置 → 电脑操作」里授权，授权完成前不要再重试。（{message}）"; message: "无控制权限")
        );

        let blocked = HostError::Remote { code: code::BLOCKED.into(), message: "安全输入框".into() };
        assert_eq!(
            blocked.model_text(),
            ::djg_l10n::t!("这个操作出于安全考虑被拒绝了：{message}。不要绕过；如确有需要，请让用户亲自操作。"; message: "安全输入框")
        );

        for custom_code in [code::UNAUTHORIZED, code::BAD_REQUEST, code::FAILED, "custom_future_code"] {
            let err = HostError::Remote { code: custom_code.into(), message: "细节 {message}".into() };
            assert_eq!(err.model_text(), ::djg_l10n::t!("电脑操作失败：{message}"; message: "细节 {message}"));
            assert_eq!(err.to_string(), "细节 {message}");
        }
    }
}
