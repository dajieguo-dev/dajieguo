//! 通用原子写与带宽限期文件锁工具，供配置、定时任务、模板等持久化模块复用。

use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// 遇到 `Interrupted`（系统调用被信号打断）时自动重试。
pub(crate) fn retry_interrupted<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut attempts = 0;
    loop {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted && attempts < 3 => attempts += 1,
            other => return other,
        }
    }
}

/// 用同目录唯一临时文件原子写入 `path`：写完 `sync_all` 并显式关闭句柄后再 `rename`（兼容 Windows），
/// 任何一步失败都会清理临时文件，避免残留或与异常同名文件/目录冲突。
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with_mode(path, bytes, false)
}

pub(crate) fn write_private_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_atomic_with_mode(path, bytes, true)
}

fn write_atomic_with_mode(path: &Path, bytes: &[u8], private: bool) -> io::Result<()> {
    let parent =
        path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing parent directory"))?;
    if !parent.is_dir() {
        std::fs::create_dir_all(parent)?;
    }
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("data");
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(".{name}.{}.{seq}.tmp", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    let write = (|| -> io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        retry_interrupted(|| file.write_all(bytes))?;
        retry_interrupted(|| file.sync_all())?;
        drop(file);
        if private {
            restrict_windows_acl(&tmp);
        }
        rename_with_retry(&tmp, path)
    })();
    if let Err(e) = write {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Windows 下杀毒软件/索引服务可能瞬时占用目标文件，对 `PermissionDenied` 做短退避重试。
fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempts = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if cfg!(windows) && e.kind() == io::ErrorKind::PermissionDenied && attempts < 3 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(15 * attempts));
            }
            other => return other,
        }
    }
}

/// 在 Windows 上收紧私密文件 ACL，仅允许当前用户完全控制（不弹窗、优先使用系统绝对路径）。
#[cfg(windows)]
pub(crate) fn restrict_windows_acl(path: &Path) {
    use std::os::windows::process::CommandExt;
    let name = std::env::var("USERNAME").unwrap_or_default();
    if name.trim().is_empty() {
        log::warn!("取不到 USERNAME，没有收紧私密文件的访问权限");
        return;
    }
    let user = match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.trim().is_empty() => format!("{domain}\\{name}"),
        _ => name,
    };
    let grant = format!("{user}:F");
    let icacls = std::env::var_os("SystemRoot")
        .map(|r| std::path::PathBuf::from(r).join("System32").join("icacls.exe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| std::path::PathBuf::from("icacls"));
    match std::process::Command::new(icacls)
        .arg(path)
        .args(["/inheritance:r", "/grant:r", &grant])
        .creation_flags(crate::shell_env::CREATE_NO_WINDOW)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => log::warn!("icacls 收紧私密文件权限失败：{status}"),
        Err(e) => log::warn!("无法运行 icacls：{e}"),
    }
}

#[cfg(not(windows))]
pub(crate) fn restrict_windows_acl(_path: &Path) {}

/// 尝试获取排他文件锁；被占着时在 `grace` 宽限期内短退避重试，避免瞬态占锁或 `fork` 窗口误报。
pub(crate) fn lock_with_grace(file: &File, grace: Duration) -> Result<(), TryLockError> {
    let deadline = Instant::now() + grace;
    loop {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 原子写不受同名临时目录干扰且不留残留文件() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("data.json");
        // 即使旧式的固定 .tmp 被异常目录占用，唯一临时文件名依然能正常原子写入
        std::fs::create_dir(dir.join("data.json.tmp")).unwrap();
        write_atomic(&target, br#"{"ok":true}"#).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), br#"{"ok":true}"#);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp") && e.path().is_file())
            .collect();
        assert!(leftovers.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
