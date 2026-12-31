//! 两项系统授权：屏幕录制（截屏）与辅助功能（点击、键入、读取界面结构）。
//! 授权是按进程记的——这个进程就是用户在系统设置里看到、勾选的那个 App。

use core_foundation::base::{CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use djg_computer::proto::Permission;

use crate::sys;

pub fn screen_recording() -> bool {
    // SAFETY: 无参数的系统查询。
    unsafe { sys::CGPreflightScreenCaptureAccess() }
}

pub fn accessibility() -> bool {
    // SAFETY: 无参数的系统查询。
    unsafe { sys::AXIsProcessTrusted() }
}

/// 向系统申请授权：弹出系统自带的授权框（每个权限只弹一次，之后要用户去系统设置里手动开）。
pub fn request(permission: Permission) {
    match permission {
        Permission::ScreenRecording => {
            // SAFETY: 无参数的系统调用；返回值只是当前是否已授权，授权状态以 preflight 为准。
            unsafe {
                sys::CGRequestScreenCaptureAccess();
            }
        }
        Permission::Accessibility => {
            let key = CFString::from_static_string("AXTrustedCheckOptionPrompt");
            let options = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), CFBoolean::true_value().as_CFType())]);
            // SAFETY: options 是有效的字典，调用期间一直存活。
            unsafe {
                sys::AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef());
            }
        }
    }
}

/// 打开「系统设置 → 隐私与安全性」里对应的页面。
pub fn open_settings(permission: Permission) {
    let anchor = match permission {
        Permission::ScreenRecording => "Privacy_ScreenCapture",
        Permission::Accessibility => "Privacy_Accessibility",
    };
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{anchor}");
    let _ = std::process::Command::new("/usr/bin/open").arg(url).status();
}

/// 屏幕现在是不是锁着（锁屏、登录窗口）：这时候注入事件没有意义，还可能碰到密码框。
pub fn screen_locked() -> bool {
    // SAFETY: 返回 +1 的字典引用（可能为空）。
    let raw = unsafe { sys::CGSessionCopyCurrentDictionary() };
    if raw.is_null() {
        // 无法确认用户会话时不向登录窗口注入事件。
        return true;
    }
    // SAFETY: 参数都是有效对象，返回值按系统接口约定的引用规则处理。
    let dict: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_create_rule(raw) };
    let key = CFString::from_static_string("CGSSessionScreenIsLocked");
    dict.find(&key).and_then(|v| v.downcast::<CFBoolean>()).is_some_and(bool::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 只测只读查询（preflight / 会话字典），绝不调用会弹框或写授权记录的 request / open_settings。
    #[test]
    fn 只读权限查询可重复调用且不弹窗() {
        let sr1 = screen_recording();
        let sr2 = screen_recording();
        assert_eq!(sr1, sr2);
        let ax1 = accessibility();
        let ax2 = accessibility();
        assert_eq!(ax1, ax2);
    }

    #[test]
    fn 锁屏状态查询返回布尔值() {
        let _ = screen_locked();
    }
}
