//! 本机存储占用：按会话和类别统计，并清理能安全清理的附件。
//!
//! 会话记录（对话文字）只能通过删除会话清除；这里清理的是截图、完整工具输出和恢复版本，
//! 对话本身不变，只是之后看不到这些附件、恢复版本也用不了。用户自己恢复出来的新建文件
//! （`recovered-*`）、全局任务的工作目录和用户的项目都不在普通附件清理范围内。

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use djg_core::session::SessionMeta;
use serde::{Deserialize, Serialize};

use crate::paths::AppPaths;

pub mod bench;
mod capacity;
mod cleanup;
mod diagnostics;
mod keep;
pub use capacity::{DiskSpaceWarning, StorageCapacityStatus, capacity_status, check_disk_space, disk_free_bytes};
pub use cleanup::*;
pub use diagnostics::{
    DiagnosticCategory, DiagnosticCleanResult, DiagnosticItem, DiagnosticSummary, StorageDiagnostics,
    clean_safe_diagnostics, diagnose,
};
pub use keep::{
    clear_session_never_auto_clean, get_session_never_auto_clean, list_session_never_auto_clean,
    set_session_never_auto_clean,
};

/// 能清理的附件类别。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// 工具带回的截图和图片。
    Screenshots,
    /// 被截断的工具输出的完整内容（模型靠 `read_output` 分段读取）。
    Outputs,
    /// 文件修改的恢复版本。
    Checkpoints,
}

/// 一个顶层会话的空间占用，名下子 Agent 会话的部分已经算在里面。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionUsage {
    pub id: String,
    pub title: String,
    pub archived: bool,
    pub archived_at: Option<DateTime<Utc>>,
    pub pinned: bool,
    pub scheduled: bool,
    pub pending: bool,
    pub updated_at: Option<DateTime<Utc>>,
    /// 这个会话和它名下的子 Agent 会话的编号（清理时逐个处理）。
    pub family: Vec<String>,
    /// 对话记录和元数据。
    pub transcript: u64,
    pub screenshots: u64,
    pub outputs: u64,
    pub checkpoints: u64,
    /// 其他附件（含 `recovered-*` 用户恢复文件的字节）。不会被普通附件清理删除。
    pub other: u64,
    /// 用户恢复出来的 `recovered-*` 项总字节数（`other` 的子集，单列出来供界面提醒，不重复计入 `total`）。
    pub recovered: u64,
    /// 附件目录里 `recovered-*` 顶层项的个数。
    pub recovered_count: usize,
    /// 会话级「永不自动清理」标记（旁路存储，自动清理跳过；手动删除仍可显式执行）。
    pub never_auto_clean: bool,
    /// 所属会话目录，供基于 `SessionUsage` 构造清理计划时定位候选文件。
    pub sessions_dir: PathBuf,
}

impl SessionUsage {
    pub fn total(&self) -> u64 {
        self.transcript + self.screenshots + self.outputs + self.checkpoints + self.other
    }

    /// 可以清理而不改动对话文字的部分。
    pub fn reclaimable(&self) -> u64 {
        self.screenshots + self.outputs + self.checkpoints
    }

    pub fn size_of(&self, kind: Kind) -> u64 {
        match kind {
            Kind::Screenshots => self.screenshots,
            Kind::Outputs => self.outputs,
            Kind::Checkpoints => self.checkpoints,
        }
    }
}

/// 整个数据目录的占用。
#[derive(Clone, Debug, Default)]
pub struct Overview {
    /// 按占用从大到小。
    pub sessions: Vec<SessionUsage>,
    pub logs: u64,
    pub network_logs: u64,
    pub audit_logs: u64,
    /// 工作台数据库（运行记录、请求账本、提醒），账务记录不能随意清理，所以只显示。
    pub workbench: u64,
}

impl Overview {
    pub fn sum(&self, field: impl Fn(&SessionUsage) -> u64) -> u64 {
        self.sessions.iter().map(field).sum()
    }

    pub fn total(&self) -> u64 {
        self.sum(SessionUsage::total) + self.logs + self.network_logs + self.audit_logs + self.workbench
    }
}

/// 扫描缓存命中情况。`scanned_sessions` 为本次真正做完整附件统计的会话数，`cache_hits` 为直接复用统计的会话数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScanCacheStats {
    pub scanned_sessions: usize,
    pub cache_hits: usize,
}

#[derive(Clone, Serialize, Deserialize)]
struct RawSession {
    usage: SessionUsage,
    root_id: String,
    meta: Option<SessionMeta>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedSession {
    signature: String,
    raw: RawSession,
}

#[derive(Default, Serialize, Deserialize)]
struct ScanCacheFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    sessions: HashMap<String, CachedSession>,
}

pub(crate) fn mtime_ns(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// 顶层附件条目与 checkpoints 目录的轻量签名：普通文件看名字、大小和 mtime，目录只记名字与类型（不读文件内容、不递归进子目录）。
/// 目录自身的 len/mtime 在部分文件系统上会延迟刷新，且其下已覆盖的 checkpoints 文件另有签名，不计入以免误判。
fn artifacts_signature(artifacts: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let Ok(entries) = fs::read_dir(artifacts) else { return lines };
    for entry in entries.flatten() {
        let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = if meta.is_dir() {
            'd'
        } else if meta.is_file() {
            'f'
        } else if meta.file_type().is_symlink() {
            'l'
        } else {
            'o'
        };
        if kind == 'd' {
            lines.push(format!("{kind}:{name}"));
            if name == "checkpoints" {
                if let Ok(cps) = fs::read_dir(entry.path()) {
                    let mut cp_lines: Vec<String> = cps
                        .flatten()
                        .filter_map(|e| {
                            fs::symlink_metadata(e.path())
                                .ok()
                                .map(|m| (e.file_name().to_string_lossy().into_owned(), m))
                        })
                        .map(|(n, m)| format!("{n}:{}:{}", m.len(), mtime_ns(&m)))
                        .collect();
                    cp_lines.sort();
                    lines.extend(cp_lines);
                }
            }
        } else {
            lines.push(format!("{kind}:{name}:{}:{}", meta.len(), mtime_ns(&meta)));
        }
    }
    lines.sort();
    lines
}

fn session_signature(files: &[(String, u64, u64)], artifacts: Option<&Path>) -> String {
    let mut files: Vec<_> = files.iter().collect();
    files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    let mut text = String::new();
    for (name, len, mtime) in files {
        text.push_str(&format!("f:{name}:{len}:{mtime}\n"));
    }
    if let Some(artifacts) = artifacts {
        for line in artifacts_signature(artifacts) {
            text.push_str(&line);
            text.push('\n');
        }
    }
    djg_core::tool::content_digest(text.as_bytes())
}

fn read_meta_file(dir: &Path, id: &str, name: &str) -> Option<SessionMeta> {
    if !name.ends_with(".meta.json") {
        return None;
    }
    fs::read(dir.join(name))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SessionMeta>(&bytes).ok())
        .filter(|meta| meta.id == id)
}

fn build_raw(dir: &Path, id: &str, files: &[(String, u64, u64)], artifacts: Option<&Path>) -> RawSession {
    let mut usage = SessionUsage { id: id.to_owned(), sessions_dir: dir.to_path_buf(), ..Default::default() };
    let mut meta = None;
    for (name, len, _) in files {
        usage.transcript += *len;
        if name.ends_with(".meta.json")
            && let Some(m) = read_meta_file(dir, id, name)
        {
            usage.title = m.title.clone();
            usage.archived = m.is_archived();
            usage.archived_at = m.archived_at;
            usage.pinned = m.pinned;
            usage.scheduled = m.is_scheduled();
            usage.pending = !m.pending_inputs.is_empty() || m.storage_needs_repair;
            usage.updated_at = Some(m.updated_at);
            meta = Some(m);
        }
    }
    if let Some(artifacts) = artifacts {
        add_artifacts(&mut usage, artifacts);
    }
    let root_id = meta.as_ref().map_or_else(|| id.to_owned(), SessionMeta::root_id);
    RawSession { usage, root_id, meta }
}

fn aggregate_roots(raws: HashMap<String, RawSession>, dir: &Path) -> Vec<SessionUsage> {
    let keep_set = keep::load_keep_set_for_sessions_dir(dir);
    let mut roots = HashMap::<String, SessionUsage>::new();
    for (id, raw) in &raws {
        let root = raw.root_id.clone();
        let target = roots.entry(root.clone()).or_default();
        if target.id.is_empty() {
            target.id = root.clone();
            target.family.push(root.clone());
            target.sessions_dir = dir.to_path_buf();
            if let Some(meta) = raws.get(&root).and_then(|r| r.meta.as_ref()) {
                target.title = meta.title.clone();
                target.archived = meta.is_archived();
                target.archived_at = meta.archived_at;
                target.pinned = meta.pinned;
                target.scheduled = meta.is_scheduled();
                target.pending = !meta.pending_inputs.is_empty() || meta.storage_needs_repair;
                target.updated_at = Some(meta.updated_at);
            }
        }
        if id != &root {
            target.family.push(id.clone());
        }
        target.transcript += raw.usage.transcript;
        target.screenshots += raw.usage.screenshots;
        target.outputs += raw.usage.outputs;
        target.checkpoints += raw.usage.checkpoints;
        target.other += raw.usage.other;
        target.recovered += raw.usage.recovered;
        target.recovered_count += raw.usage.recovered_count;
    }
    let mut list: Vec<_> = roots
        .into_values()
        .filter(|usage| usage.total() > 0)
        .map(|mut usage| {
            usage.family.sort_unstable();
            usage.never_auto_clean =
                keep_set.contains(&usage.id) || usage.family.iter().any(|id| keep_set.contains(id));
            usage
        })
        .collect();
    list.sort_by(|a, b| b.total().cmp(&a.total()).then_with(|| a.id.cmp(&b.id)));
    list
}

struct PendingSession {
    files: Vec<(String, u64, u64)>,
    artifacts: Option<PathBuf>,
}

fn collect_pending(dir: &Path) -> io::Result<HashMap<String, PendingSession>> {
    let entries = fs::read_dir(dir)?;
    let mut pending = HashMap::<String, PendingSession>::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(kind) = entry.file_type() else { continue };
        if let Some(id) = name.strip_suffix(".artifacts") {
            if kind.is_dir() {
                let item = pending
                    .entry(id.to_owned())
                    .or_insert_with(|| PendingSession { files: Vec::new(), artifacts: None });
                item.artifacts = Some(entry.path());
            }
        } else if kind.is_file()
            && let Some(id) = name.strip_suffix(".meta.json").or_else(|| name.strip_suffix(".jsonl")).or_else(|| {
                let (id, suffix) = name.split_once(".jsonl.bak")?;
                (suffix.is_empty() || suffix.starts_with('.')).then_some(id)
            })
        {
            let item =
                pending.entry(id.to_owned()).or_insert_with(|| PendingSession { files: Vec::new(), artifacts: None });
            let meta = fs::symlink_metadata(entry.path()).map_or((0, 0), |m| (m.len(), mtime_ns(&m)));
            item.files.push((name.to_owned(), meta.0, meta.1));
        }
    }
    Ok(pending)
}

pub(crate) fn scan_sessions_uncached(dir: &Path) -> io::Result<Vec<SessionUsage>> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a real sessions directory"));
    }
    let pending = collect_pending(dir)?;
    let mut raws = HashMap::new();
    for (id, p) in pending {
        raws.insert(id.clone(), build_raw(dir, &id, &p.files, p.artifacts.as_deref()));
    }
    Ok(aggregate_roots(raws, dir))
}

/// 带缓存的会话统计：签名未变的会话直接复用上次结果，不重新递归遍历附件目录或解析元数据。
/// 缓存持久化在 `cache_file`；缓存损坏或格式不符会自动忽略并重建。
pub fn scan_sessions_cached(dir: &Path, cache_file: &Path) -> io::Result<(Vec<SessionUsage>, ScanCacheStats)> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a real sessions directory"));
    }
    let old_cache = fs::read(cache_file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ScanCacheFile>(&bytes).ok())
        .map(|f| f.sessions)
        .unwrap_or_default();
    let pending = collect_pending(dir)?;
    let mut next_cache = HashMap::with_capacity(pending.len());
    let mut raws = HashMap::with_capacity(pending.len());
    let mut stats = ScanCacheStats::default();
    for (id, p) in pending {
        let sig = session_signature(&p.files, p.artifacts.as_deref());
        if let Some(hit) = old_cache.get(&id).filter(|c| c.signature == sig) {
            stats.cache_hits += 1;
            raws.insert(id.clone(), hit.raw.clone());
            next_cache.insert(id, hit.clone());
        } else {
            stats.scanned_sessions += 1;
            let raw = build_raw(dir, &id, &p.files, p.artifacts.as_deref());
            raws.insert(id.clone(), raw.clone());
            next_cache.insert(id, CachedSession { signature: sig, raw });
        }
    }
    let cache_data = ScanCacheFile { version: 1, sessions: next_cache };
    if let Ok(bytes) = serde_json::to_vec(&cache_data)
        && let Err(e) = crate::atomic::write_private_atomic(cache_file, &bytes)
    {
        log::debug!("写入存储统计缓存失败（不影响统计结果）：{e}");
    }
    Ok((aggregate_roots(raws, dir), stats))
}

/// 统计整个数据目录。未变化会话的统计走 `<数据目录>/cache/storage-scan.json` 缓存，放到后台线程里调用。
pub fn scan(paths: &AppPaths) -> Overview {
    scan_with_stats(paths).0
}

/// 同 [`scan`]，并返回会话统计缓存命中计数（供性能核对与测试断言）。
pub fn scan_with_stats(paths: &AppPaths) -> (Overview, ScanCacheStats) {
    let (sessions, stats) = scan_sessions_cached(&paths.sessions_dir(), &paths.cache_dir().join("storage-scan.json"))
        .unwrap_or_else(|_| (Vec::new(), ScanCacheStats::default()));
    (
        Overview {
            sessions,
            logs: dir_size(&paths.logs_dir()),
            network_logs: dir_size(&paths.network_dir()),
            audit_logs: dir_size(&paths.audit_dir()),
            workbench: dir_size(&paths.workbench_dir()),
        },
        stats,
    )
}

fn add_artifacts(usage: &mut SessionUsage, dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else { continue };
        if !kind.is_file() && !kind.is_dir() && !kind.is_symlink() {
            continue;
        }
        let size = if kind.is_dir() { dir_size(&entry.path()) } else { entry.metadata().map_or(0, |meta| meta.len()) };
        if crate::checkpoint::is_recovered_name(&name) {
            usage.recovered += size;
            usage.recovered_count += 1;
        }
        match classify(&name, kind.is_dir()) {
            Some(Kind::Screenshots) => usage.screenshots += size,
            Some(Kind::Outputs) => usage.outputs += size,
            Some(Kind::Checkpoints) => usage.checkpoints += size,
            None => usage.other += size,
        }
    }
}

/// 会话附件目录里的一项属于哪一类；认不出的不归任何一类，也就不会被普通附件清理删除。
pub(crate) fn classify(name: &str, is_dir: bool) -> Option<Kind> {
    if is_dir {
        return (name == "checkpoints").then_some(Kind::Checkpoints);
    }
    match name.rsplit_once('.')?.1 {
        "png" | "jpg" | "webp" | "img" => Some(Kind::Screenshots),
        "txt" => Some(Kind::Outputs),
        _ => None,
    }
}

fn dir_size(dir: &Path) -> u64 {
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return 0;
    }
    let Ok(entries) = fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .map(|entry| match entry.file_type() {
            Ok(kind) if kind.is_dir() => dir_size(&entry.path()),
            Ok(kind) if kind.is_file() => entry.metadata().map_or(0, |meta| meta.len()),
            _ => 0,
        })
        .sum()
}

/// 清理一组会话（一个顶层会话和它名下的子会话）的附件，返回释放的字节数。
/// 已经不在的文件算清理成功。某一项失败就停下并报错，已经删掉的不会恢复。绝不删除 `recovered-*`。
pub fn clean(sessions_dir: &Path, family: &[String], kinds: &[Kind]) -> io::Result<u64> {
    cleanup::clean_attachments_immediate(
        sessions_dir,
        family,
        [Kind::Screenshots, Kind::Outputs, Kind::Checkpoints]
            .map(|kind| kinds.contains(&kind).then_some(cleanup::Age::All)),
    )
}

/// 清理指定目录中早于 `before` 的恢复版本。调用方负责隔离正在写入的会话。
pub fn clean_old_checkpoints(sessions_dir: &Path, before: std::time::SystemTime) -> io::Result<u64> {
    if !fs::symlink_metadata(sessions_dir)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a real sessions directory"));
    }
    let mut ids = Vec::new();
    for entry in fs::read_dir(sessions_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(id) = entry.file_name().to_str().and_then(|name| name.strip_suffix(".artifacts"))
            && crate::store_jsonl::valid_session_id(id)
        {
            ids.push(id.to_owned());
        }
    }
    cleanup::clean_attachments_immediate(sessions_dir, &ids, [None, None, Some(cleanup::Age::Before(before))])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: usize) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    fn meta(id: &str, parent: Option<&str>, archived: bool) -> String {
        let parent = parent.map_or(String::new(), |root| {
            format!(r#","parent":{{"session_id":"{root}","root_session_id":"{root}","call_id":"c","depth":1}}"#)
        });
        let archived = if archived { r#","archived_at":"2026-01-02T00:00:00Z""# } else { "" };
        format!(
            r#"{{"id":"{id}","title":"title {id}","workspace":"/tmp","created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"{parent}{archived}}}"#
        )
    }

    /// 一个根会话 `root` 带一个子会话 `kid`，再加一个读不出元数据的 `lost`。
    fn sessions_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("root.meta.json"), meta("root", None, true)).unwrap();
        fs::write(dir.join("kid.meta.json"), meta("kid", Some("root"), false)).unwrap();
        write(&dir.join("root.jsonl"), 100);
        write(&dir.join("kid.jsonl"), 10);
        write(&dir.join("root.artifacts/a.png"), 1000);
        write(&dir.join("root.artifacts/a.1.jpg"), 500);
        write(&dir.join("root.artifacts/out.txt"), 300);
        write(&dir.join("root.artifacts/recovered-1"), 70);
        write(&dir.join("root.artifacts/checkpoints/x.json"), 40);
        write(&dir.join("kid.artifacts/out.txt"), 200);
        write(&dir.join("lost.jsonl"), 5);
        write(&dir.join("lost.meta.json"), 5);
        dir
    }

    #[test]
    fn 统计按类别归类并把子会话并进根会话() {
        let dir = sessions_dir();
        let list = scan_sessions_uncached(&dir).unwrap();
        assert_eq!(list.len(), 2, "{list:?}");
        let root = list.iter().find(|usage| usage.id == "root").unwrap();
        assert_eq!(root.title, "title root");
        assert!(root.archived);
        assert_eq!(root.family.len(), 2);
        assert!(root.family.contains(&"kid".to_owned()));
        assert_eq!(root.screenshots, 1500);
        assert_eq!(root.outputs, 500, "the child's full outputs are counted under the root");
        assert_eq!(root.checkpoints, 40);
        assert_eq!(root.other, 70);
        assert_eq!(root.recovered, 70);
        assert_eq!(root.recovered_count, 1);
        assert_eq!(root.transcript, 100 + 10 + root_meta_len(&dir));
        assert_eq!(root.total(), root.transcript + 1500 + 500 + 40 + 70);
        assert_eq!(root.reclaimable(), 2040);
        // 元数据读不出来的会话单独列出，占用不丢
        let lost = list.iter().find(|usage| usage.id == "lost").unwrap();
        assert_eq!(lost.transcript, 10);
        assert!(lost.title.is_empty());
        // 按占用从大到小
        assert_eq!(list[0].id, "root");
        fs::remove_dir_all(dir).unwrap();
    }

    fn root_meta_len(dir: &Path) -> u64 {
        let size = |name: &str| fs::metadata(dir.join(name)).unwrap().len();
        size("root.meta.json") + size("kid.meta.json")
    }

    #[test]
    fn 清理只动选中的类别并保留对话和用户恢复出来的文件() {
        let dir = sessions_dir();
        let family = vec!["root".to_owned(), "kid".to_owned()];
        let freed = clean(&dir, &family, &[Kind::Screenshots, Kind::Outputs]).unwrap();
        assert_eq!(freed, 1000 + 500 + 300 + 200);
        assert!(dir.join("root.jsonl").exists());
        assert!(dir.join("root.meta.json").exists());
        assert!(dir.join("root.artifacts/recovered-1").exists(), "user's recovered files are never cleaned");
        assert!(dir.join("root.artifacts/checkpoints/x.json").exists(), "checkpoints were not selected");
        assert!(!dir.join("root.artifacts/a.png").exists());
        // 再清一次什么都不剩，也不报错
        assert_eq!(clean(&dir, &family, &[Kind::Screenshots, Kind::Outputs]).unwrap(), 0);
        let usage = scan_sessions_uncached(&dir).unwrap().into_iter().find(|usage| usage.id == "root").unwrap();
        assert_eq!((usage.screenshots, usage.outputs, usage.checkpoints, usage.other), (0, 0, 40, 70));
        // 清不存在的会话是空操作
        assert_eq!(clean(&dir, &["nothing".to_owned()], &[Kind::Checkpoints]).unwrap(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 整体统计包含日志和工作台数据库() {
        let home = std::env::temp_dir().join(djg_core::new_id());
        let paths = AppPaths::at(home.clone());
        write(&paths.logs_dir().join("dajieguo.log"), 123);
        write(&paths.workbench_dir().join("state.sqlite3"), 1000);
        write(&paths.workbench_dir().join("state.sqlite3-wal"), 24);
        fs::create_dir_all(paths.sessions_dir()).unwrap();
        write(&paths.sessions_dir().join("s.jsonl"), 7);
        let overview = scan(&paths);
        assert_eq!((overview.logs, overview.workbench), (123, 1024));
        assert_eq!(overview.sum(|usage| usage.transcript), 7);
        assert_eq!(overview.total(), 123 + 1024 + 7);
        fs::remove_dir_all(home).unwrap();
    }
}
