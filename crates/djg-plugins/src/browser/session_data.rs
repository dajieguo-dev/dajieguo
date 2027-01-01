//! 会话删除后清理该会话的自动化数据。删除标记协调在途日志写入和浏览器退出。
use std::io;
use std::path::{Path, PathBuf};

use crate::AppPaths;

pub(super) fn valid_session(id: &str) -> bool {
    !id.is_empty() && id.len() <= 160 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(crate) fn retired_marker(browser: &Path, session: &str) -> PathBuf {
    browser.join("automation").join(format!("{session}.retired"))
}

pub(crate) fn retire(paths: &AppPaths, session: &str) -> io::Result<()> {
    // 导入的旧会话可能使用更宽的编号格式；自动化从未给这些会话建数据目录。
    if !valid_session(session) {
        return Ok(());
    }
    let browser = paths.browser_dir();
    let timeline = browser.join("automation").join(format!("{session}.json"));
    let legacy = [
        browser.join("recovery").join(format!("{session}-builtin.json")),
        browser.join("recovery").join(format!("{session}-chrome.json")),
        browser.join("recovery").join(format!("{session}-edge.json")),
        paths.computer_dir().join("recovery").join(format!("{session}-computer.json")),
    ];
    let identities = browser.join("identities");
    let has_browser = ["chrome", "edge"].iter().any(|backend| {
        let base = identities.join(format!("{session}-{backend}"));
        base.exists() || base.with_extension("lock").exists()
    });
    let marker = retired_marker(&browser, session);
    if !timeline.exists() && !has_browser && !legacy.iter().any(|p| p.exists()) && !marker.exists() {
        return Ok(());
    }
    // 文件锁与 Journal 共用。先记下删除意图，已排队的工具不能再创建断点。
    crate::tools::retire_timeline(&timeline, &marker)?;
    for path in legacy {
        match std::fs::remove_file(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            result => result?,
        }
    }
    #[cfg(unix)]
    clean_identities(&browser, session);
    Ok(())
}

/// 用相同编号导回一个已删除的会话时，先完成旧身份的清理，再允许新操作。
pub(crate) fn reactivate(paths: &AppPaths, session: &str) -> io::Result<()> {
    if !valid_session(session) {
        return Ok(());
    }
    let browser = paths.browser_dir();
    let marker = retired_marker(&browser, session);
    if !marker.try_exists()? {
        return Ok(());
    }
    #[cfg(unix)]
    let _leases = ["chrome", "edge"]
        .into_iter()
        .map(|backend| {
            let (profile, lease) = super::identity::lock(&browser, session, backend)
                .map_err(|message| io::Error::new(io::ErrorKind::WouldBlock, message))?;
            if super::identity::enabled(&browser, session, backend).map_err(io::Error::other)? {
                std::fs::remove_dir_all(profile)?;
            }
            Ok::<_, io::Error>(lease)
        })
        .collect::<io::Result<Vec<_>>>()?;
    crate::tools::reactivate_timeline(&marker.with_extension("json"), &marker)
}

#[cfg(unix)]
fn clean_identities(browser: &Path, session: &str) {
    for backend in ["chrome", "edge"] {
        // 占用中的浏览器会看到删除标记，退出时在持锁状态下清理。
        let _ = super::identity::clean_retired(browser, session, backend);
    }
}

#[cfg(unix)]
pub(crate) fn finish_retirements(paths: &AppPaths) {
    let browser = paths.browser_dir();
    let Ok(entries) = std::fs::read_dir(browser.join("automation")) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".retired")).filter(|id| valid_session(id)) {
            clean_identities(&browser, id);
        }
    }
}
