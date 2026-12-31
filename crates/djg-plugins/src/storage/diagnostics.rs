//! 异常数据诊断（S06）：扫描元数据损坏、孤立附件、残留临时文件和无法读取的目录。
//! `diagnose` 只读不写；`clean_safe_diagnostics` 也只清理明确标记 `safe_to_clean` 且现场复核通过的项目，
//! 任何情况下都不删除 `recovered-*` 用户恢复文件。

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

const TEMP_SETTLE_SECS: u64 = 3600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCategory {
    CorruptedMetadata,
    OrphanAttachments,
    TempLeftovers,
    UnreadableDirectory,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiagnosticItem {
    pub category: DiagnosticCategory,
    pub path: PathBuf,
    pub reason: String,
    pub bytes: u64,
    pub safe_to_clean: bool,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticSummary {
    pub corrupted_metadata: usize,
    pub orphan_attachments: usize,
    pub temp_leftovers: usize,
    pub unreadable_directories: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageDiagnostics {
    pub scanned_at: DateTime<Utc>,
    pub items: Vec<DiagnosticItem>,
    pub counts: DiagnosticSummary,
    pub safe_to_clean_count: usize,
    pub safe_to_clean_bytes: u64,
}

impl Default for StorageDiagnostics {
    fn default() -> Self {
        Self {
            scanned_at: Utc::now(),
            items: Vec::new(),
            counts: Default::default(),
            safe_to_clean_count: 0,
            safe_to_clean_bytes: 0,
        }
    }
}

impl StorageDiagnostics {
    pub fn by_category(&self, category: DiagnosticCategory) -> impl Iterator<Item = &DiagnosticItem> {
        self.items.iter().filter(move |item| item.category == category)
    }

    fn push(&mut self, item: DiagnosticItem) {
        match item.category {
            DiagnosticCategory::CorruptedMetadata => self.counts.corrupted_metadata += 1,
            DiagnosticCategory::OrphanAttachments => self.counts.orphan_attachments += 1,
            DiagnosticCategory::TempLeftovers => self.counts.temp_leftovers += 1,
            DiagnosticCategory::UnreadableDirectory => self.counts.unreadable_directories += 1,
        }
        if item.safe_to_clean {
            self.safe_to_clean_count += 1;
            self.safe_to_clean_bytes += item.bytes;
        }
        self.items.push(item);
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DiagnosticCleanResult {
    pub removed: usize,
    pub freed_bytes: u64,
    pub failed: usize,
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn dir_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else { return 0 };
    entries
        .filter_map(Result::ok)
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        })
        .sum()
}

fn temp_age_ok(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| SystemTime::now().duration_since(t).ok())
        .is_some_and(|age| age >= Duration::from_secs(TEMP_SETTLE_SECS))
}

fn inspect_temp_file(report: &mut StorageDiagnostics, path: &Path, name: &str, session_id: Option<String>) {
    let Ok(meta) = fs::symlink_metadata(path) else { return };
    if !meta.is_file() || !name.ends_with(".tmp") {
        return;
    }
    let settled = temp_age_ok(path);
    let reason = if settled {
        ::djg_l10n::t!("残留的临时文件 {name}，已超过 1 小时未被更新，可安全清理"; name: name)
    } else {
        ::djg_l10n::t!("发现临时文件 {name}，写入时间较近，暂不标记为可清理"; name: name)
    };
    report.push(DiagnosticItem {
        category: DiagnosticCategory::TempLeftovers,
        path: path.to_path_buf(),
        reason,
        bytes: meta.len(),
        safe_to_clean: settled,
        session_id,
    });
}

fn inspect_artifact_children(report: &mut StorageDiagnostics, dir: &Path, session_id: &str) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            match fs::read_dir(&path) {
                Ok(_) => {
                    if name == "checkpoints" {
                        inspect_checkpoint_dir(report, &path, session_id);
                    }
                }
                Err(e) => report.push(DiagnosticItem {
                    category: DiagnosticCategory::UnreadableDirectory,
                    path: path.clone(),
                    reason: ::djg_l10n::t!("无法读取附件子目录：{e}"; e: e),
                    bytes: 0,
                    safe_to_clean: false,
                    session_id: Some(session_id.to_owned()),
                }),
            }
        } else if kind.is_file() {
            inspect_temp_file(report, &path, &name, Some(session_id.to_owned()));
        }
    }
}

fn inspect_checkpoint_dir(report: &mut StorageDiagnostics, dir: &Path, session_id: &str) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            inspect_temp_file(report, &path, &name, Some(session_id.to_owned()));
        }
    }
}

pub fn diagnose(paths: &AppPaths) -> StorageDiagnostics {
    let mut report = StorageDiagnostics::default();
    let dir = paths.sessions_dir();
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => {
            report.push(DiagnosticItem {
                category: DiagnosticCategory::UnreadableDirectory,
                path: dir,
                reason: ::djg_l10n::t!("无法读取会话目录：{e}"; e: e),
                bytes: 0,
                safe_to_clean: false,
                session_id: None,
            });
            return report;
        }
    };

    let mut entries_vec = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => entries_vec.push(e),
            Err(e) => report.push(DiagnosticItem {
                category: DiagnosticCategory::UnreadableDirectory,
                path: dir.clone(),
                reason: ::djg_l10n::t!("读取会话目录条目失败：{e}"; e: e),
                bytes: 0,
                safe_to_clean: false,
                session_id: None,
            }),
        }
    }

    let mut owner_ids = HashSet::new();
    for entry in &entries_vec {
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_file = entry.file_type().is_ok_and(|t| t.is_file());
        if is_file
            && let Some(id) = name
                .strip_suffix(".meta.json")
                .or_else(|| name.strip_suffix(".jsonl"))
                .filter(|id| crate::store_jsonl::valid_session_id(id))
        {
            owner_ids.insert(id.to_owned());
        }
    }

    for entry in &entries_vec {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_symlink() {
            continue;
        }
        if name.ends_with(".meta.json") {
            let id = name.strip_suffix(".meta.json").unwrap_or(&name).to_owned();
            if !kind.is_file() {
                report.push(DiagnosticItem {
                    category: DiagnosticCategory::CorruptedMetadata,
                    path: path.clone(),
                    reason: ::djg_l10n::t!("元数据路径不是普通文件").into(),
                    bytes: 0,
                    safe_to_clean: false,
                    session_id: Some(id),
                });
                continue;
            }
            let parsed = fs::read(&path)
                .map_err(|e| e.to_string())
                .and_then(|bytes| {
                    serde_json::from_slice::<djg_core::session::SessionMeta>(&bytes).map_err(|e| e.to_string())
                })
                .and_then(|meta: djg_core::session::SessionMeta| {
                    if meta.id == id {
                        Ok(())
                    } else {
                        Err(::djg_l10n::t!("元数据 id `{}` 与文件名不一致", meta.id))
                    }
                });
            if let Err(reason) = parsed {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                report.push(DiagnosticItem {
                    category: DiagnosticCategory::CorruptedMetadata,
                    path: path.clone(),
                    reason: ::djg_l10n::t!("会话元数据损坏：{reason}"; reason: reason),
                    bytes: size,
                    safe_to_clean: false,
                    session_id: Some(id),
                });
            }
            continue;
        }
        if kind.is_file() {
            inspect_temp_file(&mut report, &path, &name, None);
            continue;
        }
        if kind.is_dir()
            && let Some(id) = name.strip_suffix(".artifacts")
            && crate::store_jsonl::valid_session_id(id)
        {
            match fs::read_dir(&path) {
                Err(e) => report.push(DiagnosticItem {
                    category: DiagnosticCategory::UnreadableDirectory,
                    path: path.clone(),
                    reason: ::djg_l10n::t!("无法读取附件目录：{e}"; e: e),
                    bytes: 0,
                    safe_to_clean: false,
                    session_id: Some(id.to_owned()),
                }),
                Ok(_) => {
                    let has_owner = owner_ids.contains(id);
                    if !has_owner {
                        let has_recovered =
                            crate::checkpoint::recovered_paths(&path).map(|v| !v.is_empty()).unwrap_or(true);
                        let reason = if has_recovered {
                            ::djg_l10n::t!("会话日志与元数据均已不存在，附件目录无属主；内含 recovered-* 用户恢复文件，需人工处理，不可自动清理").to_owned()
                        } else {
                            ::djg_l10n::t!("会话日志与元数据均已不存在，附件目录无属主").to_owned()
                        };
                        report.push(DiagnosticItem {
                            category: DiagnosticCategory::OrphanAttachments,
                            path: path.clone(),
                            reason,
                            bytes: dir_size(&path),
                            safe_to_clean: !has_recovered,
                            session_id: Some(id.to_owned()),
                        });
                    }
                    inspect_artifact_children(&mut report, &path, id);
                }
            }
        }
    }
    report
}

/// 清理诊断报告中标记为 `safe_to_clean` 的项目。清理前逐项现场复核，不复核通过就跳过。
pub fn clean_safe_diagnostics(paths: &AppPaths, report: &StorageDiagnostics) -> DiagnosticCleanResult {
    let mut result = DiagnosticCleanResult::default();
    let sessions_dir = paths.sessions_dir();
    for item in &report.items {
        if !item.safe_to_clean {
            continue;
        }
        let path = &item.path;
        if !path.starts_with(&sessions_dir) {
            result.failed += 1;
            continue;
        }
        let cleaned = match item.category {
            DiagnosticCategory::TempLeftovers => {
                let name_ok = path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.ends_with(".tmp"));
                if name_ok && fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) && temp_age_ok(path) {
                    let size = item.bytes;
                    match fs::remove_file(path) {
                        Ok(()) => Some(size),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(0),
                        Err(e) => {
                            log::warn!("清理临时文件 {} 失败：{e}", path.display());
                            None
                        }
                    }
                } else {
                    Some(0) // 状态已变化，视为无需再删
                }
            }
            DiagnosticCategory::OrphanAttachments => {
                let Some(id) = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".artifacts"))
                else {
                    result.failed += 1;
                    continue;
                };
                let owner_gone = !sessions_dir.join(format!("{id}.meta.json")).exists()
                    && !sessions_dir.join(format!("{id}.jsonl")).exists();
                let recovered_empty = crate::checkpoint::recovered_paths(path).map(|v| v.is_empty()).unwrap_or(false);
                if owner_gone && recovered_empty && is_real_dir(path) {
                    let size = dir_size(path);
                    match fs::remove_dir_all(path) {
                        Ok(()) => Some(size),
                        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(0),
                        Err(e) => {
                            log::warn!("清理孤立附件目录 {} 失败：{e}", path.display());
                            None
                        }
                    }
                } else {
                    Some(0)
                }
            }
            // 元数据损坏和不可读目录即使调用方改了标记，也绝不自动删除。
            DiagnosticCategory::CorruptedMetadata | DiagnosticCategory::UnreadableDirectory => None,
        };
        match cleaned {
            Some(0) => {}
            Some(bytes) => {
                result.removed += 1;
                result.freed_bytes += bytes;
            }
            None => result.failed += 1,
        }
    }
    result
}
