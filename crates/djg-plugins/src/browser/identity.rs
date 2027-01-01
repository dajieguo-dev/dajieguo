//! 独立浏览器身份由用户在桌面对话中启用。每个对话和浏览器类型使用单独的目录。
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use super::session_data::{retired_marker, valid_session};

fn base(dir: &Path, session: &str, backend: &str) -> Result<PathBuf, String> {
    if !valid_session(session) || !matches!(backend, "chrome" | "edge") {
        return Err(unavailable());
    }
    Ok(dir.join("identities").join(format!("{session}-{backend}")))
}

fn unavailable() -> String {
    ::djg_l10n::t!("无法访问此对话的浏览器身份，请检查数据目录权限。").into()
}

#[cfg(unix)]
pub(super) fn private_dir(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    if !path.symlink_metadata()?.file_type().is_dir() {
        return Err(std::io::Error::other("invalid browser identity directory"));
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn lock(dir: &Path, session: &str, backend: &str) -> Result<(PathBuf, File), String> {
    use std::os::unix::fs::OpenOptionsExt;
    let base = base(dir, session, backend)?;
    private_dir(base.parent().ok_or_else(unavailable)?).map_err(|_| unavailable())?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(base.with_extension("lock"))
        .map_err(|_| unavailable())?;
    lock.try_lock().map_err(|_| ::djg_l10n::t!("请退出此对话的独立浏览器，再更改浏览器身份。").to_string())?;
    Ok((base, lock))
}

pub fn enabled(dir: &Path, session: &str, backend: &str) -> Result<bool, String> {
    let path = base(dir, session, backend)?;
    match path.symlink_metadata() {
        Ok(m) if m.file_type().is_dir() => Ok(true),
        Ok(_) => Err(unavailable()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(unavailable()),
    }
}

#[cfg(unix)]
pub fn set_persistent(dir: &Path, session: &str, backend: &str, save: bool) -> Result<(), String> {
    let (path, _lock) = lock(dir, session, backend)?;
    if save {
        if retired_marker(dir, session).exists() {
            return Err(unavailable());
        }
        return private_dir(&path).map_err(|_| unavailable());
    }
    if enabled(dir, session, backend)? {
        std::fs::remove_dir_all(path).map_err(|_| unavailable())?;
    }
    Ok(())
}

/// 启动补清和删除会话共用，持锁复查删除标记，避免误删重新导入后的新身份。
pub(super) fn clean_retired(dir: &Path, session: &str, backend: &str) -> Result<(), String> {
    if !enabled(dir, session, backend)? {
        return Ok(());
    }
    let (path, _lease) = lock(dir, session, backend)?;
    if retired_marker(dir, session).exists() && enabled(dir, session, backend)? {
        std::fs::remove_dir_all(path).map_err(|_| unavailable())?;
    }
    Ok(())
}
