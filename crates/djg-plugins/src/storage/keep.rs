//! 会话级「永不自动清理」标记：使用旁路 JSON 文件，不改动会话 `.meta.json` 格式。
//! 标记只限制自动清理（归档自动删除与自动附件规则），手动删除仍然显式执行。

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct KeepFile {
    version: u32,
    sessions: BTreeMap<String, DateTime<Utc>>,
}

fn read_file(path: &Path) -> io::Result<KeepFile> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(KeepFile { version: 1, ..Default::default() }),
        Err(e) => Err(e),
    }
}

fn write_file(path: &Path, file: &KeepFile) -> io::Result<()> {
    crate::atomic::write_private_atomic(path, &serde_json::to_vec_pretty(file).map_err(io::Error::other)?)
}

fn valid_id(session_id: &str) -> io::Result<()> {
    if crate::store_jsonl::valid_session_id(session_id) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid session id"))
    }
}

pub(crate) fn load_keep_set(paths: &AppPaths) -> io::Result<HashSet<String>> {
    Ok(read_file(&paths.storage_keep_file())?.sessions.into_keys().collect())
}

pub(crate) fn load_keep_set_for_sessions_dir(sessions_dir: &Path) -> HashSet<String> {
    sessions_dir
        .parent()
        .map(|home| load_keep_set(&AppPaths::at(home.to_path_buf())).unwrap_or_default())
        .unwrap_or_default()
}

/// 设置或取消某个会话的「永不自动清理」。自动清理会跳过该会话（含其家族），手动删除不受影响。
pub fn set_session_never_auto_clean(paths: &AppPaths, session_id: &str, enabled: bool) -> io::Result<()> {
    valid_id(session_id)?;
    let path = paths.storage_keep_file();
    let mut file = read_file(&path)?;
    if enabled {
        file.sessions.entry(session_id.to_owned()).or_insert_with(Utc::now);
    } else {
        file.sessions.remove(session_id);
    }
    file.version = 1;
    write_file(&path, &file)
}

/// 查询某个会话是否标记了「永不自动清理」。
pub fn get_session_never_auto_clean(paths: &AppPaths, session_id: &str) -> io::Result<bool> {
    valid_id(session_id)?;
    Ok(read_file(&paths.storage_keep_file())?.sessions.contains_key(session_id))
}

/// 清除「永不自动清理」标记；返回之前是否存在标记。
pub fn clear_session_never_auto_clean(paths: &AppPaths, session_id: &str) -> io::Result<bool> {
    valid_id(session_id)?;
    let path = paths.storage_keep_file();
    let mut file = read_file(&path)?;
    let removed = file.sessions.remove(session_id).is_some();
    if removed {
        write_file(&path, &file)?;
    }
    Ok(removed)
}

/// 列出所有标记了「永不自动清理」的会话 id（按字典序）。
pub fn list_session_never_auto_clean(paths: &AppPaths) -> io::Result<Vec<String>> {
    Ok(read_file(&paths.storage_keep_file())?.sessions.into_keys().collect())
}
