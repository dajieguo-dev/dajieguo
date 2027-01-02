//! 保留 Agent 内置文件编辑的前后版本，恢复时重新核对当前文件内容。

use std::io;
use std::path::{Path, PathBuf};

use djg_core::Session;
use djg_core::tool::{RestoreForecast, content_digest, save_file};
use serde::{Deserialize, Serialize};

pub const MAX_CHECKPOINT_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_SESSION_CHECKPOINTS: u64 = 64 * 1024 * 1024;
/// 恢复「新建文件」的前一状态时，文件被移到会话附件目录并以此前缀命名。
/// 这些文件属于用户数据，独立于普通附件和恢复版本的生命周期，自动清理绝不删除。
pub const RECOVERED_PREFIX: &str = "recovered-";

pub fn is_recovered_name(name: &str) -> bool {
    name.starts_with(RECOVERED_PREFIX)
}

/// 列出附件目录下所有 `recovered-*` 顶层项（文件或目录），按路径排序。
pub fn recovered_paths(artifact_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    match std::fs::read_dir(artifact_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_name().to_str().is_some_and(is_recovered_name) {
                    out.push(entry.path());
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e),
    }
    out.sort();
    Ok(out)
}

/// 统计附件目录下恢复文件的个数与总字节数（目录递归计算大小）。目录不存在时返回 `(0, 0)`。
pub fn recovered_stats(artifact_dir: &Path) -> io::Result<(usize, u64)> {
    let mut count = 0;
    let mut bytes = 0;
    for path in recovered_paths(artifact_dir)? {
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            count += 1;
            bytes += path_size(&path, &meta);
        }
    }
    Ok((count, bytes))
}

fn path_size(path: &Path, meta: &std::fs::Metadata) -> u64 {
    if meta.is_file() || meta.file_type().is_symlink() {
        meta.len()
    } else if meta.is_dir() {
        dir_bytes(path)
    } else {
        0
    }
}

fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .filter_map(|e| {
                    let m = e.metadata().ok()?;
                    Some(if m.is_dir() { dir_bytes(&e.path()) } else { m.len() })
                })
                .sum()
        })
        .unwrap_or(0)
}

#[derive(Serialize, Deserialize)]
pub struct FileCheckpoint {
    pub path: PathBuf,
    pub before: Option<String>,
    pub after: String,
}

// 每个大文件在同一会话中共享一份只写一次的基准。每个版本独立保存相对基准的变化，
// 无需依次回放之前的改动。恢复时校验重建后的全文，基准损坏也不能覆盖工作区。
#[derive(Serialize, Deserialize)]
struct Delta {
    prefix: usize,
    suffix: usize,
    middle: String,
    digest: String,
}

impl Delta {
    fn between(base: &str, text: &str) -> Self {
        let same = base.bytes().zip(text.bytes()).take_while(|(a, b)| a == b).count();
        let prefix = text.floor_char_boundary(same);
        let same_end =
            base[prefix..].bytes().rev().zip(text[prefix..].bytes().rev()).take_while(|(a, b)| a == b).count();
        let end = text.ceil_char_boundary(text.len() - same_end);
        Self {
            prefix,
            suffix: text.len() - end,
            middle: text[prefix..end].to_owned(),
            digest: content_digest(text.as_bytes()),
        }
    }

    fn expand(self, base: &str) -> io::Result<String> {
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let end = base.len().checked_sub(self.suffix).ok_or_else(invalid)?;
        if self.prefix > end || self.prefix + self.suffix + self.middle.len() > MAX_CHECKPOINT_FILE_BYTES {
            return Err(invalid());
        }
        let text =
            [base.get(..self.prefix).ok_or_else(invalid)?, &self.middle, base.get(end..).ok_or_else(invalid)?].concat();
        if content_digest(text.as_bytes()) != self.digest {
            return Err(invalid());
        }
        Ok(text)
    }
}

#[derive(Serialize, Deserialize)]
struct DeltaCheckpoint {
    path: PathBuf,
    before_delta: Option<Delta>,
    after_delta: Delta,
}

fn base_path(dir: &Path, path: &Path) -> PathBuf {
    let key = content_digest(path.as_os_str().as_encoded_bytes());
    dir.join(format!("{key}.base"))
}

fn read_base(file: &Path) -> io::Result<String> {
    let meta = file.symlink_metadata()?;
    if !meta.is_file() || meta.len() > MAX_CHECKPOINT_FILE_BYTES as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    std::fs::read_to_string(file)
}

fn checkpoint_path(dir: &Path, call_id: &str) -> PathBuf {
    let key = djg_core::tool::content_digest(call_id.as_bytes());
    dir.join("checkpoints").join(format!("{key}.json"))
}

/// 文件所在的目录是不是在工作区里（符号链接按真实位置算）。整轮审查也用它判断文件有没有被移出工作区。
pub(crate) fn within(workspace: &Path, path: &Path) -> bool {
    let Some(parent) = path.parent() else { return false };
    workspace
        .canonicalize()
        .is_ok_and(|workspace| parent.canonicalize().is_ok_and(|parent| parent.starts_with(workspace)))
}

/// 文件所在的目录是不是在任意一个允许的工作区根目录里（包含关联目录）。
pub(crate) fn within_any(roots: &[PathBuf], path: &Path) -> bool {
    roots.iter().any(|root| within(root, path))
}

/// 保存恢复版本的结果：存下了，或者因为某个原因没存（调用方决定是照写不误还是拒绝）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Capture {
    Saved,
    Skipped(RestoreForecast),
}

impl Capture {
    pub(crate) fn saved(self) -> bool {
        self == Self::Saved
    }

    /// 没存下来的原因。
    pub(crate) fn reason(self) -> Option<RestoreForecast> {
        match self {
            Self::Saved => None,
            Self::Skipped(why) => Some(why),
        }
    }
}

/// 这个会话已经占用的恢复版本空间（含共享的基准文件）。
fn used_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries.filter_map(Result::ok).filter_map(|entry| entry.metadata().ok()).map(|meta| meta.len()).sum::<u64>()
        })
        .unwrap_or(0)
}

/// 写入前的预估：给审批卡片和「没有恢复点就不写」用。`before` / `after` 是前后两个版本的字节数。
/// 目标目录可能还没建出来，所以按最近的已有上级目录判断是否在工作区里，路径里有 `..` 一律按工作区之外。
pub fn forecast(session: &Session, path: &Path, before: usize, after: usize) -> RestoreForecast {
    forecast_in(session, &[session.workspace()], path, before, after)
}

/// 同 [`forecast`]，但支持把关联目录一并视为工作区之内。
pub fn forecast_in(session: &Session, roots: &[PathBuf], path: &Path, before: usize, after: usize) -> RestoreForecast {
    if path.symlink_metadata().is_ok_and(|meta| !meta.is_file()) {
        return RestoreForecast::Unsupported;
    }
    let inside = !path.components().any(|part| matches!(part, std::path::Component::ParentDir))
        && path.ancestors().skip(1).find_map(|dir| dir.canonicalize().ok()).is_some_and(|dir| {
            roots.iter().any(|root| root.canonicalize().is_ok_and(|workspace| dir.starts_with(workspace)))
        });
    if !inside {
        return RestoreForecast::Outside;
    }
    if before + after > MAX_CHECKPOINT_FILE_BYTES {
        return RestoreForecast::TooLarge;
    }
    // 偏保守：按没有压缩的大小估算占用
    let used = used_bytes(&session.artifact_dir().join("checkpoints"));
    if used.saturating_add((before + after) as u64) > MAX_SESSION_CHECKPOINTS {
        return RestoreForecast::Quota;
    }
    RestoreForecast::Eligible
}

#[cfg(test)]
fn capture(
    session: &Session,
    call_id: &str,
    path: &Path,
    before: Option<&str>,
    after: &str,
) -> Result<Capture, String> {
    capture_in(session, &[session.workspace()], call_id, path, before, after)
}

pub(crate) fn capture_in(
    session: &Session,
    roots: &[PathBuf],
    call_id: &str,
    path: &Path,
    before: Option<&str>,
    after: &str,
) -> Result<Capture, String> {
    if !within_any(roots, path) {
        return Ok(Capture::Skipped(RestoreForecast::Outside));
    }
    if before.map_or(0, str::len) + after.len() > MAX_CHECKPOINT_FILE_BYTES {
        return Ok(Capture::Skipped(RestoreForecast::TooLarge));
    }
    let artifact = checkpoint_path(&session.artifact_dir(), call_id);
    let dir = artifact.parent().expect("checkpoint parent");
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let size = before.map_or(0, str::len) + after.len();
    let mut new_base = None;
    let mut delta = None;
    // 小文件或改动范围过大时继续写原格式，不额外占用磁盘。
    if size >= 32 * 1024 {
        let file = base_path(dir, path);
        let existing = read_base(&file);
        let base = match &existing {
            Ok(s) => Some(s.as_str()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let text = before.filter(|s| !s.is_empty()).unwrap_or(after);
                new_base = Some((file, text));
                Some(text)
            }
            Err(_) => None,
        };
        if let Some(base) = base {
            let data = serde_json::to_vec(&DeltaCheckpoint {
                path: path.to_owned(),
                before_delta: before.map(|text| Delta::between(base, text)),
                after_delta: Delta::between(base, after),
            })
            .map_err(|e| e.to_string())?;
            if data.len() + new_base.as_ref().map_or(0, |(_, text)| text.len()) < size {
                delta = Some(data);
            }
        }
    }
    let (target, payload) = if let Some(data) = delta {
        (artifact.with_extension("delta.json"), data)
    } else {
        new_base = None;
        let data = serde_json::to_vec(&FileCheckpoint {
            path: path.to_owned(),
            before: before.map(str::to_owned),
            after: after.to_owned(),
        })
        .map_err(|e| e.to_string())?;
        (artifact.clone(), data)
    };
    let needed = (payload.len() + new_base.as_ref().map_or(0, |(_, text)| text.len())) as u64;
    if used_bytes(dir).saturating_add(needed) > MAX_SESSION_CHECKPOINTS {
        return Ok(Capture::Skipped(RestoreForecast::Quota));
    }
    let mut created_base: Option<PathBuf> = None;
    if let Some((file, text)) = &new_base {
        // 并行工具调用同时编辑同一大文件时，若另一线程刚先写出同名 .base 则忽略 AlreadyExists。
        #[cfg(test)]
        if test_faults::fail_base_write() {
            return Err("injected capture base write failure".to_string());
        }
        match save_file(file, None, text.as_bytes()) {
            Ok(()) => created_base = Some(file.clone()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    #[cfg(test)]
    if test_faults::fail_target_write() {
        cleanup_orphan_base(dir, created_base);
        return Err("injected capture target write failure".to_string());
    }
    if let Err(e) = save_file(&target, None, &payload) {
        cleanup_orphan_base(dir, created_base);
        return Err(e.to_string());
    }
    Ok(Capture::Saved)
}

/// 本次刚写出的 `.base` 若因目标 `.delta.json` 失败成为孤儿，在没有其它版本引用时立即清理。
fn cleanup_orphan_base(dir: &Path, created_base: Option<PathBuf>) {
    let Some(base) = created_base else { return };
    let referenced = base_references(dir).map(|(set, unreadable)| unreadable || set.contains(&base)).unwrap_or(true);
    if !referenced {
        let _ = std::fs::remove_file(base);
    }
}

#[cfg(test)]
pub(crate) mod test_faults {
    use std::cell::RefCell;

    #[derive(Default, Clone, Copy, Debug)]
    pub(crate) struct FaultConfig {
        pub fail_base_write: bool,
        pub fail_target_write: bool,
        pub fail_restore_at: Option<usize>,
    }

    thread_local! {
        static FAULTS: RefCell<FaultConfig> = RefCell::new(FaultConfig::default());
        static RESTORE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    pub(crate) struct FaultGuard;

    impl FaultGuard {
        pub(crate) fn set(config: FaultConfig) -> Self {
            FAULTS.with(|f| *f.borrow_mut() = config);
            RESTORE_ATTEMPTS.with(|n| n.set(0));
            Self
        }
    }

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS.with(|f| *f.borrow_mut() = FaultConfig::default());
            RESTORE_ATTEMPTS.with(|n| n.set(0));
        }
    }

    pub(crate) fn fail_base_write() -> bool {
        FAULTS.with(|f| f.borrow().fail_base_write)
    }

    pub(crate) fn fail_target_write() -> bool {
        FAULTS.with(|f| f.borrow().fail_target_write)
    }

    pub(crate) fn fail_next_restore_if_due() -> bool {
        let limit = FAULTS.with(|f| f.borrow().fail_restore_at);
        RESTORE_ATTEMPTS.with(|n| {
            let current = n.get();
            n.set(current + 1);
            limit == Some(current + 1)
        })
    }
}

/// 一个待清理的恢复版本或基准文件，附带分析时的大小与修改时间。
#[derive(Clone, Debug)]
pub struct PruneFile {
    pub path: PathBuf,
    pub size: u64,
    pub modified: std::time::SystemTime,
    pub is_base: bool,
}

/// 恢复版本清理计划：预览与执行共用这份基准引用分析。
#[derive(Clone, Debug, Default)]
pub struct PrunePlan {
    pub files: Vec<PruneFile>,
    pub bytes: u64,
}

/// 读 `checkpoints` 目录里仍然保留的 `.delta.json` 引用了哪些基准；`unreadable` 为真表示有读不懂的版本。
/// 返回 `(引用的基准路径集合, 是否有读不懂的版本)`。
pub(crate) fn base_references(checkpoints_dir: &Path) -> io::Result<(std::collections::HashSet<PathBuf>, bool)> {
    let mut referenced = std::collections::HashSet::new();
    let mut unreadable = false;
    let entries = match std::fs::read_dir(checkpoints_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok((referenced, false)),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".delta.json") || !entry.metadata()?.is_file() {
            continue;
        }
        match std::fs::read(entry.path()).ok().and_then(|bytes| serde_json::from_slice::<DeltaCheckpoint>(&bytes).ok())
        {
            Some(saved) => {
                referenced.insert(base_path(checkpoints_dir, &saved.path));
            }
            None => unreadable = true,
        }
    }
    Ok((referenced, unreadable))
}

/// 分析 `artifact_dir` 下可清理的恢复版本：`before` 之前的检查点全部删除（`None` 为全部）。
/// 基准文件只在没有剩余检查点引用、没有读不懂的版本且写入已超过 60 秒时才列入。
/// 预览释放空间和实际执行都必须走这一份分析，避免把仍被引用的基准算进可释放空间。
pub fn plan_prune(artifact_dir: &Path, before: Option<std::time::SystemTime>) -> io::Result<PrunePlan> {
    plan_prune_at(artifact_dir, before, std::time::SystemTime::now())
}

fn plan_prune_at(
    artifact_dir: &Path,
    before: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
) -> io::Result<PrunePlan> {
    let dir = artifact_dir.join("checkpoints");
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(PrunePlan::default()),
        Err(e) => return Err(e),
    };
    let mut targets = Vec::new();
    let mut bases = Vec::new();
    let mut referenced = std::collections::HashSet::new();
    let mut unreadable = false;
    for entry in entries {
        let entry = entry?;
        let meta = entry.metadata()?;
        let (path, name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or_else(|_| std::time::SystemTime::now());
        if name.ends_with(".base") {
            bases.push((path, meta.len(), modified));
        } else if name.ends_with(".json") {
            if before.is_none_or(|cutoff| modified < cutoff) {
                targets.push(PruneFile { path, size: meta.len(), modified, is_base: false });
            } else if name.ends_with(".delta.json") {
                match std::fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<DeltaCheckpoint>(&bytes).ok())
                {
                    Some(saved) => {
                        referenced.insert(base_path(&dir, &saved.path));
                    }
                    None => unreadable = true,
                }
            }
        }
    }
    if !unreadable {
        // 刚写下的基准，它的检查点可能还在写，先不动
        let settled = now - std::time::Duration::from_secs(60);
        for (path, size, modified) in bases {
            if !referenced.contains(&path) && modified < settled {
                targets.push(PruneFile { path, size, modified, is_base: true });
            }
        }
    }
    targets.sort_by(|a, b| a.path.cmp(&b.path));
    let bytes = targets.iter().map(|f| f.size).sum();
    Ok(PrunePlan { files: targets, bytes })
}

/// 清理一个会话的恢复版本：`before` 之前写下的检查点全部删除（`None` 就是全部）。
/// 大文件共用的基准文件只在没有任何检查点还引用它时才删；读不懂的检查点说不清它要哪个基准，那就一个基准都不动。
/// 返回释放的字节数。
pub fn prune(artifact_dir: &Path, before: Option<std::time::SystemTime>) -> io::Result<u64> {
    let plan = plan_prune_at(artifact_dir, before, std::time::SystemTime::now())?;
    let mut freed = 0;
    for item in plan.files {
        match std::fs::remove_file(&item.path) {
            Ok(()) => freed += item.size,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    // 空了就把目录也收掉；还有内容时这一步会失败，忽略即可
    let _ = std::fs::remove_dir(artifact_dir.join("checkpoints"));
    Ok(freed)
}

pub fn available_in(dir: &Path, call_id: &str) -> bool {
    let path = checkpoint_path(dir, call_id);
    path.is_file() || path.with_extension("delta.json").is_file()
}

pub fn available(session: &Session, call_id: &str) -> bool {
    available_in(&session.artifact_dir(), call_id)
}

/// 读不出一个恢复版本的原因：被清理掉了，或者文件在但读不懂、对不上。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    Gone,
    Damaged(String),
}

impl ReadError {
    pub fn message(&self) -> String {
        match self {
            Self::Gone => ::djg_l10n::t!("这个恢复版本已经被清理了。").to_string(),
            Self::Damaged(e) => e.clone(),
        }
    }
}

/// 从一个会话的附件目录里读出一次修改的前后版本。
pub fn read(artifact_dir: &Path, id: &str) -> Result<FileCheckpoint, ReadError> {
    let damaged = |e: &dyn std::fmt::Display| ReadError::Damaged(e.to_string());
    let artifact = checkpoint_path(artifact_dir, id);
    match std::fs::read(&artifact) {
        Ok(data) => return serde_json::from_slice(&data).map_err(|e| damaged(&e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(damaged(&e)),
    }
    let dir = artifact.parent().expect("checkpoint parent");
    let bytes = std::fs::read(artifact.with_extension("delta.json")).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => ReadError::Gone,
        _ => damaged(&e),
    })?;
    let saved: DeltaCheckpoint = serde_json::from_slice(&bytes).map_err(|e| damaged(&e))?;
    let base = read_base(&base_path(dir, &saved.path)).map_err(|e| damaged(&e))?;
    Ok(FileCheckpoint {
        path: saved.path,
        before: saved.before_delta.map(|d| d.expand(&base)).transpose().map_err(|e| damaged(&e))?,
        after: saved.after_delta.expand(&base).map_err(|e| damaged(&e))?,
    })
}

fn load(session: &Session, id: &str) -> Result<FileCheckpoint, String> {
    read(&session.artifact_dir(), id).map_err(|e| e.message())
}

pub fn restore(session: &Session, id: &str) -> Result<(), String> {
    restore_file(session, &load(session, id)?)
}

/// 整批恢复的结果。
#[derive(Debug, Default)]
pub struct BatchReport {
    /// 预检没通过的文件和原因。有它就说明一个文件都没有写。
    pub refused: Option<(PathBuf, String)>,
    /// 已经写回的文件，按顺序。
    pub restored: Vec<PathBuf>,
    /// 写回时失败的文件和原因；它后面的文件没有处理。
    pub failed: Option<(PathBuf, String)>,
    /// 没轮到处理的文件。
    pub waiting: Vec<PathBuf>,
}

impl BatchReport {
    pub fn is_ok(&self) -> bool {
        self.refused.is_none() && self.failed.is_none()
    }

    /// 给人看的说明：成功返回 `None`；预检没过、写回失败时说清是哪个文件、已恢复了哪些、还有哪些没处理。
    pub fn error(&self, workspace: &Path) -> Option<String> {
        let shown = |path: &Path| path.strip_prefix(workspace).unwrap_or(path).display().to_string();
        if let Some((path, e)) = &self.refused {
            return Some(::djg_l10n::t!("{file}：{e}。没有恢复任何文件。"; file: shown(path), e: e));
        }
        let (path, e) = self.failed.as_ref()?;
        let list = |files: &[PathBuf]| files.iter().map(|f| shown(f)).collect::<Vec<_>>().join(::djg_l10n::t!("、"));
        let mut report = ::djg_l10n::t!("恢复 {file} 时失败：{e}"; file: shown(path), e: e);
        if !self.restored.is_empty() {
            report.push('\n');
            report
                .push_str(&::djg_l10n::t!("已恢复 {n} 个：{list}"; n: self.restored.len(), list: list(&self.restored)));
        }
        if !self.waiting.is_empty() {
            report.push('\n');
            report
                .push_str(&::djg_l10n::t!("还没处理 {n} 个：{list}"; n: self.waiting.len(), list: list(&self.waiting)));
        }
        Some(report)
    }
}

/// 整批恢复：全部预检通过才开始写；写回时某个文件失败就停下，并如实记下已恢复、失败和没处理的文件。
/// 多个文件的写入不是原子的，所以不会有「已回滚」这种说法。`progress(已处理个数, 总数, 接下来要处理的文件)`
/// 在每个文件写之前调用一次。
pub fn restore_batch(
    session: &Session,
    files: &[FileCheckpoint],
    progress: impl FnMut(usize, usize, &Path),
) -> BatchReport {
    restore_batch_in(session, &[session.workspace()], files, progress)
}

/// 同 [`restore_batch`]，允许恢复位于工作区主目录或当前关联目录中的文件。
pub fn restore_batch_in(
    session: &Session,
    roots: &[PathBuf],
    files: &[FileCheckpoint],
    mut progress: impl FnMut(usize, usize, &Path),
) -> BatchReport {
    let mut report = BatchReport::default();
    for checkpoint in files {
        if let Err(e) = verify_restore_in(roots, checkpoint) {
            report.refused = Some((checkpoint.path.clone(), e));
            return report;
        }
    }
    for (index, checkpoint) in files.iter().enumerate() {
        progress(index, files.len(), &checkpoint.path);
        match restore_file_in(session, roots, checkpoint) {
            Ok(()) => report.restored.push(checkpoint.path.clone()),
            Err(e) => {
                report.failed = Some((checkpoint.path.clone(), e));
                report.waiting = files[index + 1..].iter().map(|f| f.path.clone()).collect();
                return report;
            }
        }
    }
    report
}

/// 整轮恢复（给只要一句话结果的调用方）：见 [`restore_batch`]。
pub fn restore_turn(session: &Session, files: &[FileCheckpoint]) -> Result<(), String> {
    match restore_batch(session, files, |_, _, _| {}).error(&session.workspace()) {
        None => Ok(()),
        Some(e) => Err(e),
    }
}

fn verify_restore_in(roots: &[PathBuf], checkpoint: &FileCheckpoint) -> Result<(), String> {
    if !within_any(roots, &checkpoint.path) {
        return Err(::djg_l10n::t!("文件已移出工作区，无法恢复。").into());
    }
    let current = std::fs::symlink_metadata(&checkpoint.path).map_err(|e| e.to_string())?;
    if !current.is_file()
        || current.len() != checkpoint.after.len() as u64
        || std::fs::read(&checkpoint.path).map_err(|e| e.to_string())? != checkpoint.after.as_bytes()
    {
        return Err(::djg_l10n::t!("磁盘上的文件已变化，请重新检查后保存。").into());
    }
    Ok(())
}

fn restore_file(session: &Session, checkpoint: &FileCheckpoint) -> Result<(), String> {
    restore_file_in(session, &[session.workspace()], checkpoint)
}

fn restore_file_in(session: &Session, roots: &[PathBuf], checkpoint: &FileCheckpoint) -> Result<(), String> {
    verify_restore_in(roots, checkpoint)?;
    if let Some(before) = &checkpoint.before {
        #[cfg(test)]
        if test_faults::fail_next_restore_if_due() {
            return Err("injected restore write failure".to_string());
        }
        return djg_core::tool::save_file(&checkpoint.path, Some(checkpoint.after.as_bytes()), before.as_bytes())
            .map_err(|e| e.to_string());
    }
    // 新建文件移到会话附件目录，便于手动找回。目录可能已被清理掉，移动前先确保存在。
    let recovery = session.artifact_dir().join(format!("{RECOVERED_PREFIX}{}", djg_core::new_id()));
    if let Some(parent) = recovery.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    match std::fs::rename(&checkpoint.path, &recovery) {
        // 工作区在另一块磁盘上（外接盘、网络盘）时不能直接改名：先复制到会话目录，确认写好了再删原文件。
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => std::fs::copy(&checkpoint.path, &recovery)
            .and_then(|_| std::fs::remove_file(&checkpoint.path))
            .map_err(|e| e.to_string()),
        other => other.map_err(|e| e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn 大文件恢复点共享内容并拒绝损坏的基准() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let harness = djg_core::Harness::builder(tokio::runtime::Handle::current()).build();
        let session = harness.new_session(dir.clone()).unwrap();
        let path = dir.join("text");
        let before = "€".repeat(16384);
        let after = before.replacen('€', "℃🌿", 1);
        assert!(capture(&session, "create", &path, None, &before).unwrap().saved());
        assert!(capture(&session, "change", &path, Some(&before), &after).unwrap().saved());
        assert!(available(&session, "create"));
        assert!(load(&session, "create").unwrap().before.is_none());
        std::fs::write(&path, &after).unwrap();
        restore(&session, "change").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        let next = after.replacen("℃", "℉", 1);
        assert!(capture(&session, "third", &path, Some(&after), &next).unwrap().saved());
        let checkpoints = session.artifact_dir().join("checkpoints");
        assert_eq!(std::fs::read_dir(&checkpoints).unwrap().count(), 4);
        std::fs::write(base_path(&checkpoints, &path), "◆".repeat(16384)).unwrap();
        assert!(restore(&session, "change").is_err());
        assert!(load(&session, "third").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        std::fs::remove_dir_all(session.artifact_dir()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 恢复文件时保护后续改动() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        let harness = djg_core::Harness::builder(tokio::runtime::Handle::current()).build();
        let session = harness.new_session(dir.clone()).unwrap();
        let path = dir.join("message.txt");
        std::fs::write(&path, "after").unwrap();
        assert!(capture(&session, "change", &path, Some("before"), "after").unwrap().saved());
        std::fs::write(&path, "later edit").unwrap();
        assert!(restore(&session, "change").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "later edit");
        std::fs::write(&path, "after").unwrap();
        restore(&session, "change").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
        std::fs::remove_dir_all(session.artifact_dir()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn session_in(dir: &Path) -> std::sync::Arc<Session> {
        std::fs::create_dir_all(dir).unwrap();
        djg_core::Harness::builder(tokio::runtime::Handle::current()).build().new_session(dir.to_owned()).unwrap()
    }

    #[tokio::test]
    async fn 预估在大小阈值前后一字节各自给出结论() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let file = workspace.join("a.txt");
        let max = MAX_CHECKPOINT_FILE_BYTES;
        assert_eq!(forecast(&session, &file, 0, max), RestoreForecast::Eligible);
        assert_eq!(forecast(&session, &file, max, 0), RestoreForecast::Eligible);
        assert_eq!(forecast(&session, &file, 0, max + 1), RestoreForecast::TooLarge);
        assert_eq!(forecast(&session, &file, max / 2, max / 2 + 1), RestoreForecast::TooLarge);
        // 真正保存时的结论和预估一致
        let big = "x".repeat(max / 2 + 1);
        assert_eq!(
            capture(&session, "big", &file, Some(&big), &big).unwrap(),
            Capture::Skipped(RestoreForecast::TooLarge)
        );
        assert!(!available(&session, "big"));
        std::fs::remove_dir_all(session.artifact_dir()).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 预估区分工作区之外与不支持的目标() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        std::fs::create_dir_all(workspace.join("dir")).unwrap();
        // 目录还没建出来也算在工作区里；带 `..` 的、真正在外面的不算
        assert_eq!(forecast(&session, &workspace.join("new/deep/a.txt"), 0, 1), RestoreForecast::Eligible);
        assert_eq!(forecast(&session, &workspace.join("new/../../escape.txt"), 0, 1), RestoreForecast::Outside);
        assert_eq!(forecast(&session, &base.join("elsewhere.txt"), 0, 1), RestoreForecast::Outside);
        assert_eq!(forecast(&session, &workspace.join("dir"), 1, 1), RestoreForecast::Unsupported);
        #[cfg(unix)]
        {
            let target = workspace.join("real.txt");
            std::fs::write(&target, "x").unwrap();
            std::os::unix::fs::symlink(&target, workspace.join("link.txt")).unwrap();
            assert_eq!(forecast(&session, &workspace.join("link.txt"), 1, 1), RestoreForecast::Unsupported);
        }
        std::fs::remove_dir_all(session.artifact_dir()).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 会话的恢复空间用完后预估与保存都说空间已满() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let file = workspace.join("a.txt");
        let dir = session.artifact_dir().join("checkpoints");
        std::fs::create_dir_all(&dir).unwrap();
        let room = 100usize;
        std::fs::write(dir.join("filler"), vec![0u8; MAX_SESSION_CHECKPOINTS as usize - room]).unwrap();
        assert_eq!(forecast(&session, &file, 0, room), RestoreForecast::Eligible);
        assert_eq!(forecast(&session, &file, 0, room + 1), RestoreForecast::Quota);
        // 保存要连 JSON 的外壳一起算，比预估更紧：放不下就如实说空间已满，原文件不受影响
        let text = "y".repeat(room);
        assert_eq!(capture(&session, "full", &file, None, &text).unwrap(), Capture::Skipped(RestoreForecast::Quota));
        std::fs::remove_dir_all(session.artifact_dir()).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 整轮恢复中途失败时列清已恢复失败和没处理的文件() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let locked = workspace.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let files = [
            (workspace.join("a.txt"), "a0", "a1"),
            (locked.join("b.txt"), "b0", "b1"),
            (workspace.join("c.txt"), "c0", "c1"),
        ];
        let turn: Vec<FileCheckpoint> = files
            .iter()
            .map(|(path, before, after)| {
                std::fs::write(path, after).unwrap();
                FileCheckpoint { path: path.clone(), before: Some((*before).into()), after: (*after).into() }
            })
            .collect();
        // 第二个文件所在目录不让写：预检（只读）能过，写回时失败
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
        let probe = locked.join("probe");
        let can_write = std::fs::write(&probe, "x").is_ok();
        if can_write {
            // 以管理员身份跑测试时目录权限拦不住，这个场景无法构造
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::remove_dir_all(&base).unwrap();
            return;
        }
        let error = restore_turn(&session, &turn).unwrap_err();
        assert!(error.contains("locked/b.txt"), "{error}");
        assert!(error.contains("a.txt"), "the restored file is listed: {error}");
        assert!(error.contains("c.txt"), "the untouched file is listed: {error}");
        assert_eq!(std::fs::read_to_string(workspace.join("a.txt")).unwrap(), "a0");
        assert_eq!(std::fs::read_to_string(locked.join("b.txt")).unwrap(), "b1");
        assert_eq!(std::fs::read_to_string(workspace.join("c.txt")).unwrap(), "c1");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(session.artifact_dir()).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 整轮恢复预检不过时一个文件都不动并说出是哪个() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let (a, b) = (workspace.join("a.txt"), workspace.join("b.txt"));
        std::fs::write(&a, "a1").unwrap();
        std::fs::write(&b, "edited by someone else").unwrap();
        let turn = vec![
            FileCheckpoint { path: a.clone(), before: Some("a0".into()), after: "a1".into() },
            FileCheckpoint { path: b.clone(), before: Some("b0".into()), after: "b1".into() },
        ];
        let error = restore_turn(&session, &turn).unwrap_err();
        assert!(error.contains("b.txt"), "{error}");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "a1", "nothing was restored");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "edited by someone else");
        std::fs::remove_dir_all(session.artifact_dir()).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    /// 把文件的修改时间拨到 `secs` 秒之前。
    fn age(path: &Path, secs: u64) {
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
    }

    fn big_versions() -> [String; 3] {
        let v0 = "€".repeat(16384);
        let v1 = v0.replacen('€', "℃🌿", 1);
        let v2 = v1.replacen("℃", "℉", 1);
        [v0, v1, v2]
    }

    #[tokio::test]
    async fn 清理恢复版本时共用的基准在最后一个引用消失后才回收() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let path = workspace.join("big.txt");
        let [v0, v1, v2] = big_versions();
        assert!(capture(&session, "one", &path, None, &v0).unwrap().saved());
        assert!(capture(&session, "two", &path, Some(&v0), &v1).unwrap().saved());
        assert!(capture(&session, "three", &path, Some(&v1), &v2).unwrap().saved());
        let artifacts = session.artifact_dir();
        let dir = artifacts.join("checkpoints");
        let shared = base_path(&dir, &path);
        // 第一个版本很小，原样存成 .json；后面两个共用基准，存成 .delta.json
        let file = |id: &str| {
            let plain = checkpoint_path(&artifacts, id);
            if plain.exists() { plain } else { plain.with_extension("delta.json") }
        };
        assert!(shared.exists() && file("one").exists() && file("three").extension().unwrap() == "json");
        age(&file("one"), 7200);
        age(&file("two"), 7200);

        // 只清理一小时前的：第三个版本还在引用基准，基准必须留下，留下的版本照样能恢复
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let freed = prune(&artifacts, Some(cutoff)).unwrap();
        assert!(freed > 0);
        assert!(!file("one").exists() && !file("two").exists());
        assert!(shared.exists(), "the base is still referenced by the newest version");
        std::fs::write(&path, &v2).unwrap();
        restore(&session, "three").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), v1);
        assert!(!available(&session, "one"));
        assert!(load(&session, "one").err().unwrap().contains(&*::djg_l10n::t!("这个恢复版本已经被清理了。")));

        // 全部清理：最后一个引用没了，基准跟着回收，目录也收掉
        assert!(prune(&artifacts, None).unwrap() > 0);
        assert!(!file("three").exists());
        assert!(shared.exists(), "a base written less than a minute ago is left alone");
        age(&shared, 3600);
        assert!(prune(&artifacts, None).unwrap() > 0);
        assert!(!dir.exists());
        assert_eq!(prune(&artifacts, None).unwrap(), 0, "nothing left is not an error");
        std::fs::remove_dir_all(artifacts).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 有读不懂的恢复版本时一个基准都不删() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let path = workspace.join("big.txt");
        let [v0, v1, _] = big_versions();
        assert!(capture(&session, "one", &path, Some(&v0), &v1).unwrap().saved());
        let artifacts = session.artifact_dir();
        let dir = artifacts.join("checkpoints");
        let shared = base_path(&dir, &path);
        let delta = checkpoint_path(&artifacts, "one").with_extension("delta.json");
        assert!(shared.exists() && delta.exists());
        // 一个新写下、内容读不懂的版本：说不清它要哪个基准
        std::fs::write(dir.join("garbled.delta.json"), "{not json").unwrap();
        age(&shared, 3600);
        age(&delta, 7200);
        let cutoff = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        prune(&artifacts, Some(cutoff)).unwrap();
        assert!(!delta.exists());
        assert!(shared.exists(), "an unreadable version may still need the base");
        assert!(dir.join("garbled.delta.json").exists());
        std::fs::remove_dir_all(artifacts).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    fn list_checkpoint_files(artifacts: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(artifacts.join("checkpoints"))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[tokio::test]
    async fn 写基准失败不写目标且不留孤儿基准() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let file = workspace.join("big.txt");
        let v0 = "甲".repeat(20_000);
        let v1 = v0.replacen('甲', "乙", 1);
        std::fs::write(&file, &v1).unwrap();
        {
            let _guard =
                test_faults::FaultGuard::set(test_faults::FaultConfig { fail_base_write: true, ..Default::default() });
            assert!(
                capture_in(&session, std::slice::from_ref(&workspace), "base-fail", &file, Some(&v0), &v1).is_err()
            );
        }
        assert!(list_checkpoint_files(&session.artifact_dir()).is_empty(), "基准写失败不能留下任何文件");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), v1);
        std::fs::remove_dir_all(session.artifact_dir()).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 写版本目标失败清理新建孤儿基准但保留被引用共享基准() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let file = workspace.join("big.txt");
        let v0 = "€".repeat(20_000);
        let v1 = v0.replacen('€', "℃🌿", 1);
        let v2 = v1.replacen('🌿', "☘", 1);

        // 目标 .delta.json 写失败：刚写出的孤儿 .base 应立即清理。
        {
            let _guard = test_faults::FaultGuard::set(test_faults::FaultConfig {
                fail_target_write: true,
                ..Default::default()
            });
            assert!(
                capture_in(&session, std::slice::from_ref(&workspace), "delta-orphan", &file, Some(&v0), &v1).is_err()
            );
        }
        assert!(list_checkpoint_files(&session.artifact_dir()).is_empty(), "孤儿 .base 不应残留");
        let artifacts = session.artifact_dir();
        let ckpt_dir = artifacts.join("checkpoints");
        assert!(!base_path(&ckpt_dir, &file).exists());

        // 成功写出一个版本后，已有共享基准被引用时，后续目标写失败不得误删共享基准。
        assert!(
            capture_in(&session, std::slice::from_ref(&workspace), "delta-ok", &file, Some(&v0), &v1).unwrap().saved()
        );
        let shared = base_path(&ckpt_dir, &file);
        assert!(shared.exists());
        {
            let _guard = test_faults::FaultGuard::set(test_faults::FaultConfig {
                fail_target_write: true,
                ..Default::default()
            });
            assert!(
                capture_in(&session, std::slice::from_ref(&workspace), "delta-fail-2", &file, Some(&v1), &v2).is_err()
            );
        }
        assert!(shared.exists(), "仍被 delta-ok 引用的共享基准必须保留");
        assert!(available(&session, "delta-ok") && !available(&session, "delta-fail-2"));
        let loaded = read(&session.artifact_dir(), "delta-ok").unwrap();
        assert_eq!(loaded.before.as_deref(), Some(v0.as_str()));
        assert_eq!(loaded.after, v1);
        std::fs::remove_dir_all(artifacts).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 注入第二个文件写回失败报告计数准确且剩余可重试() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let paths = [workspace.join("a.txt"), workspace.join("b.txt"), workspace.join("c.txt")];
        let turn: Vec<FileCheckpoint> = paths
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let after = format!("{i}-after");
                std::fs::write(path, &after).unwrap();
                FileCheckpoint { path: path.clone(), before: Some(format!("{i}-before")), after }
            })
            .collect();

        let report = {
            let _guard = test_faults::FaultGuard::set(test_faults::FaultConfig {
                fail_restore_at: Some(2),
                ..Default::default()
            });
            restore_batch(&session, &turn, |_, _, _| {})
        };
        assert!(report.refused.is_none(), "预检阶段全部通过");
        assert_eq!(report.restored, vec![paths[0].clone()]);
        assert_eq!(report.failed.as_ref().map(|(p, _)| p.clone()), Some(paths[1].clone()));
        assert_eq!(report.waiting, vec![paths[2].clone()]);
        assert!(!report.is_ok());
        assert_eq!(std::fs::read_to_string(&paths[0]).unwrap(), "0-before");
        assert_eq!(std::fs::read_to_string(&paths[1]).unwrap(), "1-after", "失败项本身未被改写");
        assert_eq!(std::fs::read_to_string(&paths[2]).unwrap(), "2-after", "失败即停止，后续项未处理");
        let err = report.error(&workspace).unwrap();
        assert!(err.contains("a.txt") && err.contains("b.txt") && err.contains("c.txt"));

        // 已恢复的 a.txt 当前磁盘内容已是 before，盲重试整批会被预检拒绝且不改任何文件；只重试剩余 [b, c] 成功。
        let full_retry = restore_batch(&session, &turn, |_, _, _| {});
        assert!(full_retry.refused.is_some());
        assert!(full_retry.restored.is_empty());
        assert_eq!(std::fs::read_to_string(&paths[1]).unwrap(), "1-after");

        let remaining = &turn[1..];
        let retry = restore_batch(&session, remaining, |_, _, _| {});
        assert!(retry.is_ok(), "故障解除后剩余项可完整重试：{:?}", retry.error(&workspace));
        assert_eq!(retry.restored, vec![paths[1].clone(), paths[2].clone()]);
        assert_eq!(std::fs::read_to_string(&paths[1]).unwrap(), "1-before");
        assert_eq!(std::fs::read_to_string(&paths[2]).unwrap(), "2-before");
        std::fs::remove_dir_all(session.artifact_dir()).ok();
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn 预检后目标被替换成目录导致写回失败且未恢复项清晰() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let workspace = base.join("workspace");
        let session = session_in(&workspace);
        let paths = [workspace.join("a.txt"), workspace.join("b.txt"), workspace.join("c.txt")];
        let turn: Vec<FileCheckpoint> = paths
            .iter()
            .enumerate()
            .map(|(i, path)| {
                let after = format!("dir-{i}-after");
                std::fs::write(path, &after).unwrap();
                FileCheckpoint { path: path.clone(), before: Some(format!("dir-{i}-before")), after }
            })
            .collect();

        let mut swapped = false;
        let report = restore_batch(&session, &turn, |index, _, path| {
            if index == 1 && !swapped {
                assert_eq!(path, paths[1]);
                std::fs::remove_file(path).unwrap();
                std::fs::create_dir(path).unwrap();
                swapped = true;
            }
        });
        assert!(swapped && report.refused.is_none());
        assert_eq!(report.restored, vec![paths[0].clone()]);
        assert_eq!(report.failed.as_ref().map(|(p, _)| p.clone()), Some(paths[1].clone()));
        assert_eq!(report.waiting, vec![paths[2].clone()]);
        assert!(paths[1].is_dir(), "替换成的目录不被误删");
        assert_eq!(std::fs::read_to_string(&paths[2]).unwrap(), "dir-2-after");

        // 恢复为符合 after 的普通文件后重试剩余两项成功。
        std::fs::remove_dir(&paths[1]).unwrap();
        std::fs::write(&paths[1], &turn[1].after).unwrap();
        let retry = restore_batch(&session, &turn[1..], |_, _, _| {});
        assert!(retry.is_ok(), "{:?}", retry.error(&workspace));
        assert_eq!(std::fs::read_to_string(&paths[1]).unwrap(), "dir-1-before");
        std::fs::remove_dir_all(session.artifact_dir()).ok();
        std::fs::remove_dir_all(base).unwrap();
    }
}
