//! 附件容量上限与磁盘剩余空间提醒（S05）。

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{CleanupSettings, Overview};
use crate::paths::AppPaths;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSpaceWarning {
    pub free_bytes: u64,
    pub threshold_bytes: u64,
    pub detail: String,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDiskFreeSpaceExW(
        dir: *const u16,
        free_available: *mut u64,
        total_bytes: *mut u64,
        total_free_bytes: *mut u64,
    ) -> i32;
}

/// 数据目录所在磁盘的可用字节数（Unix 按非特权用户可用块，Windows 用 GetDiskFreeSpaceExW）。不支持或读取失败时返回 `None`。
pub fn disk_free_bytes(path: &Path) -> io::Result<Option<u64>> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;

        let mut probe = path.to_path_buf();
        loop {
            if probe.exists() {
                break;
            }
            if !probe.pop() {
                return Ok(None);
            }
        }
        let c_path = CString::new(probe.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        // SAFETY: c_path 是以 NUL 结尾的有效 C 字符串，且在本调用期间一直存活；vfs 指向已分配的栈内存。
        let mut vfs: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut vfs) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        let block = if vfs.f_frsize > 0 { vfs.f_frsize } else { vfs.f_bsize };
        Ok(Some((vfs.f_bavail as u64).saturating_mul(block as u64)))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        let mut probe = path.to_path_buf();
        loop {
            if probe.exists() {
                break;
            }
            if !probe.pop() {
                return Ok(None);
            }
        }
        let mut wide: Vec<u16> = probe.as_os_str().encode_wide().collect();
        if !wide.ends_with(&[b'\\' as u16]) {
            wide.push(b'\\' as u16);
        }
        wide.push(0);
        let mut free_available = 0u64;
        // SAFETY: wide 是以 NUL 结尾的有效宽字符串，free_available 指向可写栈内存；只读查询当前磁盘配额。
        let ok = unsafe {
            GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_available, std::ptr::null_mut(), std::ptr::null_mut())
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(free_available))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(None)
    }
}

pub fn check_disk_space(paths: &AppPaths, min_free_bytes: u64) -> Option<DiskSpaceWarning> {
    if min_free_bytes == 0 {
        return None;
    }
    let free = disk_free_bytes(&paths.home).ok().flatten()?;
    (free < min_free_bytes).then(|| DiskSpaceWarning {
        free_bytes: free,
        threshold_bytes: min_free_bytes,
        detail: ::djg_l10n::t!("磁盘剩余空间 {free} 字节，低于提醒阈值 {min_free_bytes} 字节"; free: free, min_free_bytes: min_free_bytes),
    })
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageCapacityStatus {
    /// 全部会话的可清理附件（截图 + 完整输出 + 恢复版本）总字节数，不含对话和 recovered-* 文件。
    pub attachment_bytes: u64,
    pub total_limit_bytes: u64,
    pub session_limit_bytes: u64,
    pub over_total_limit: bool,
    pub over_session_limit_sessions: usize,
    pub free_disk_bytes: Option<u64>,
    pub min_free_disk_bytes: u64,
    pub disk_low: bool,
    pub disk_warning: Option<DiskSpaceWarning>,
}

/// 汇总容量上限与磁盘空间状态，供设置页展示。`overview` 传 `None` 时现场统计一次。
pub fn capacity_status(
    paths: &AppPaths,
    settings: &CleanupSettings,
    overview: Option<&Overview>,
) -> StorageCapacityStatus {
    let scanned;
    let overview = match overview {
        Some(o) => o,
        None => {
            scanned = super::scan(paths);
            &scanned
        }
    };
    let attachment_bytes = overview.sum(super::SessionUsage::reclaimable);
    let over_total_limit =
        settings.max_total_attachment_bytes > 0 && attachment_bytes > settings.max_total_attachment_bytes;
    let over_session_limit_sessions = if settings.max_session_attachment_bytes > 0 {
        overview.sessions.iter().filter(|s| s.reclaimable() > settings.max_session_attachment_bytes).count()
    } else {
        0
    };
    let free_disk_bytes = disk_free_bytes(&paths.home).unwrap_or(None);
    let disk_warning = check_disk_space(paths, settings.min_free_disk_bytes);
    StorageCapacityStatus {
        attachment_bytes,
        total_limit_bytes: settings.max_total_attachment_bytes,
        session_limit_bytes: settings.max_session_attachment_bytes,
        over_total_limit,
        over_session_limit_sessions,
        free_disk_bytes,
        min_free_disk_bytes: settings.min_free_disk_bytes,
        disk_low: disk_warning.is_some(),
        disk_warning,
    }
}
