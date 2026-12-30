//! 校验连上来的是不是我们自己的主程序：对端进程必须由和辅助进程同一个开发者团队签名。
//! 令牌文件同一用户下的任何进程都读得到，光靠令牌挡不住别的程序借用这个进程的屏幕录制和辅助功能授权；
//! 签名校验才是真正的门。辅助进程自己没有团队签名（本地开发构建）时不做这项校验。

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

use core_foundation::base::{CFType, TCFType};
use core_foundation::data::CFData;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;

use crate::sys;

/// 本进程代码签名里的团队 ID（Developer ID 或开发证书签名才有）。
pub fn own_team_id() -> Option<String> {
    let mut code: sys::SecCodeRef = std::ptr::null();
    // SAFETY: 输出参数有效；成功时 code 是 +1 引用。
    if unsafe { sys::SecCodeCopySelf(0, &mut code) } != 0 || code.is_null() {
        return None;
    }
    // SAFETY: 上面成功返回，code 是 +1 引用，交给 wrap 接管。
    let code = unsafe { CFType::wrap_under_create_rule(code) };
    let mut info = std::ptr::null();
    // SAFETY: code 有效；成功时 info 是 +1 的字典引用。
    if unsafe { sys::SecCodeCopySigningInformation(code.as_CFTypeRef(), sys::SEC_CS_SIGNING_INFORMATION, &mut info) }
        != 0
        || info.is_null()
    {
        return None;
    }
    // SAFETY: 上面成功返回，info 是 +1 引用。
    let dict: CFDictionary<CFString, CFType> = unsafe { CFDictionary::wrap_under_create_rule(info) };
    let key = CFString::from_static_string("teamid");
    let team = dict.find(&key)?.downcast::<CFString>()?.to_string();
    // 要拼进签名要求里，只接受字母数字
    (!team.is_empty() && team.chars().all(|c| c.is_ascii_alphanumeric())).then_some(team)
}

/// 对端进程是不是由 `team` 这个团队签名的（并且签名完整有效）。
pub fn peer_allowed(stream: &UnixStream, team: &str) -> bool {
    // 用审计令牌而不是 PID 认人：PID 可能被复用，令牌带着进程的世代号。
    let mut token = [0u8; 32]; // audit_token_t：8 个 u32
    let mut len = token.len() as libc::socklen_t;
    // SAFETY: token/len 指向有效内存；SOL_LOCAL=0、LOCAL_PEERTOKEN=6。
    let rc = unsafe { libc::getsockopt(stream.as_raw_fd(), 0, 6, token.as_mut_ptr().cast::<libc::c_void>(), &mut len) };
    if rc != 0 || len as usize != token.len() {
        return false;
    }
    let key = CFString::from_static_string("audit"); // kSecGuestAttributeAudit
    let attributes = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), CFData::from_buffer(&token).as_CFType())]);
    let mut guest: sys::SecCodeRef = std::ptr::null();
    // SAFETY: attributes 有效；成功时 guest 是 +1 引用。
    if unsafe { sys::SecCodeCopyGuestWithAttributes(std::ptr::null(), attributes.as_concrete_TypeRef(), 0, &mut guest) }
        != 0
        || guest.is_null()
    {
        return false;
    }
    // SAFETY: 上面成功返回，guest 是 +1 引用。
    let guest = unsafe { CFType::wrap_under_create_rule(guest) };
    let text = CFString::new(&format!("anchor apple generic and certificate leaf[subject.OU] = \"{team}\""));
    let mut requirement: sys::SecRequirementRef = std::ptr::null();
    // SAFETY: 参数有效；成功时 requirement 是 +1 引用。
    if unsafe { sys::SecRequirementCreateWithString(text.as_concrete_TypeRef(), 0, &mut requirement) } != 0
        || requirement.is_null()
    {
        return false;
    }
    // SAFETY: 上面成功返回，requirement 是 +1 引用。
    let requirement = unsafe { CFType::wrap_under_create_rule(requirement) };
    // SAFETY: guest 与 requirement 都是有效对象。
    unsafe { sys::SecCodeCheckValidity(guest.as_CFTypeRef(), 0, requirement.as_CFTypeRef()) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 自身团队_id_格式合法或为空() {
        if let Some(team) = own_team_id() {
            assert!(!team.is_empty());
            assert!(team.chars().all(|c| c.is_ascii_alphanumeric()));
        }
    }

    #[test]
    fn 对端签名校验拒绝不匹配的签名() {
        // UnixStream::pair 的对端是本测试进程（ad-hoc 签名，无指定团队证书）；
        // 只做只读签名检查，不会修改系统授权。
        let (a, _b) = UnixStream::pair().unwrap();
        assert!(!peer_allowed(&a, "AAAAAAAAAA"));
        // 引号破坏 requirement 字符串语法时也必须安全返回 false
        assert!(!peer_allowed(&a, "BAD\"TEAM"));
        assert!(!peer_allowed(&a, ""));
    }
}
