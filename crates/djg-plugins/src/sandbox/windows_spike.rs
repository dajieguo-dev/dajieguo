//! Windows 命令沙箱预研探针（阶段 2，未接入执行路径）。
//!
//! 结论先行：现有 [`djg_core::sandbox::Sandbox::wrap`] 只能改写 argv（`sandbox-exec`、
//! `bwrap --` 都是这个模型），而 Windows 的 AppContainer / 受限令牌都必须在进程创建
//! 时通过安全属性注入，argv 模型表达不了。真正接入需要：① 扩展沙箱 trait 增加
//! 「以受限身份启动进程」的入口；② `bash` 工具在 Windows 走专用启动路径；③ 大量
//! Windows runner 上的实测工作。这是独立里程碑，不在本轮规划期落地。
//!
//! 本探针只验证一件事：AppContainer 配置文件 API 在目标机器上可用（能建、能删），
//! 为决策记录提供事实。它不启动任何进程、不修改任何 ACL。

#![cfg_attr(not(test), allow(dead_code))]

use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, HLOCAL, LocalFree};
use windows::Win32::Security::Isolation::{CreateAppContainerProfile, DeleteAppContainerProfile};
use windows::Win32::Security::PSID;
use windows::core::{Error, PCWSTR};

/// 预研用的隔离容器名（借用后由 [`probe_appcontainer`] 删除，不留残留）。
const SPIKE_CONTAINER_NAME: &str = "DajieguoSandboxSpike";

/// 探针结果：新建后已删除，或此前已存在（上次探针中断残留）的处理结果。
#[derive(Debug, PartialEq, Eq)]
pub enum ProbeOutcome {
    CreatedAndRemoved,
    AlreadyExistedAndRemoved,
}

fn wide_name() -> Vec<u16> {
    SPIKE_CONTAINER_NAME.encode_utf16().chain(std::iter::once(0)).collect()
}

fn free_sid(sid: PSID) {
    // AppContainer 系列 API 返回的 SID 由 LocalFree 回收（微软文档约定）。
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sid.0)));
    }
}

fn delete_profile(name: PCWSTR) -> Result<(), Error> {
    unsafe { DeleteAppContainerProfile(name) }
}

/// 创建一个无能力的 AppContainer 配置文件、随后删除，验证整条 API 链可用。
pub fn probe_appcontainer() -> Result<ProbeOutcome, Error> {
    let wide = wide_name();
    let name = PCWSTR(wide.as_ptr());
    match unsafe { CreateAppContainerProfile(name, name, name, None) } {
        Ok(sid) => {
            free_sid(sid);
            delete_profile(name)?;
            Ok(ProbeOutcome::CreatedAndRemoved)
        }
        Err(e) if e.code() == ERROR_ALREADY_EXISTS.into() => {
            // 上次探针被中断留下的配置文件：清掉再报告，探针保持幂等。
            delete_profile(name)?;
            Ok(ProbeOutcome::AlreadyExistedAndRemoved)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 在 Windows 机器/CI runner 上真跑一遍 AppContainer 配置 API。
    /// 非 Windows 平台该模块整体不编译。
    #[test]
    fn appcontainer_probe_creates_and_removes_profile() {
        let outcome = probe_appcontainer().expect("AppContainer probe should succeed on Windows");
        assert!(
            matches!(outcome, ProbeOutcome::CreatedAndRemoved | ProbeOutcome::AlreadyExistedAndRemoved),
            "unexpected probe outcome: {outcome:?}"
        );
        // 探针结束不留残留：同名配置应可再次新建并删除。
        let again = probe_appcontainer().expect("probe should be idempotent");
        assert_eq!(again, ProbeOutcome::CreatedAndRemoved);
    }
}
