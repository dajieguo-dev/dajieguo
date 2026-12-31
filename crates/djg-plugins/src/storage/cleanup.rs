//! 本机保留规则、清理预览与执行记录。界面在后台线程调用这里的磁盘操作。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::capacity::{DiskSpaceWarning, check_disk_space};
use super::keep;
use super::{Kind, SessionUsage, classify, mtime_ns, scan_sessions_uncached};
use crate::paths::AppPaths;
use crate::store_jsonl::valid_session_id;

const DAY: u64 = 24 * 60 * 60;
pub const MAX_DAYS: u32 = 3650;
const ROTATED_LOG: &str = "dajieguo.log.1";
/// 清理历史最多保留的条数。
pub const CLEANUP_HISTORY_LIMIT: usize = 20;
/// 清理预览默认有效期（秒），过期后执行会返回 stale 错误要求重新扫描。
pub const PLAN_TTL_SECS: u64 = 15 * 60;
/// 未完成自动清理记录的短租约时长（秒）。持锁恢复时不等待租约到期，仅作可观测字段。
pub const CLAIM_LEASE_SECS: i64 = 120;
/// 候选失效触发「预览失效需重扫」的最少候选文件数与失效比例（>= 80%）。
const STALE_MIN_FILES: usize = 10;
const STALE_RATIO_NUM: usize = 4;
const STALE_RATIO_DEN: usize = 5;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupSettings {
    pub automatic: bool,
    pub interval_days: u32,
    pub archived_days: u32,
    pub scheduled_only: bool,
    pub screenshot_days: u32,
    pub output_days: u32,
    pub checkpoint_days: u32,
    pub log_days: u32,
    /// 全部会话附件总量上限（字节），0 表示不限。
    pub max_total_attachment_bytes: u64,
    /// 单会话附件总量上限（字节），0 表示不限。
    pub max_session_attachment_bytes: u64,
    /// 磁盘剩余空间提醒阈值（字节），0 表示关闭提醒。
    pub min_free_disk_bytes: u64,
}

impl Default for CleanupSettings {
    fn default() -> Self {
        Self {
            automatic: false,
            interval_days: 7,
            archived_days: 0,
            scheduled_only: false,
            screenshot_days: 0,
            output_days: 0,
            checkpoint_days: 30,
            log_days: 0,
            max_total_attachment_bytes: 0,
            max_session_attachment_bytes: 0,
            min_free_disk_bytes: 0,
        }
    }
}

impl CleanupSettings {
    pub fn has_rules(&self) -> bool {
        let days = [self.archived_days, self.screenshot_days, self.output_days, self.checkpoint_days, self.log_days]
            .into_iter()
            .any(|days| (1..=MAX_DAYS).contains(&days));
        days || self.max_total_attachment_bytes > 0 || self.max_session_attachment_bytes > 0
    }

    pub fn interval(&self) -> chrono::TimeDelta {
        chrono::TimeDelta::days(self.interval_days.clamp(1, MAX_DAYS).into())
    }
}

/// 删除会话时如何处置 `recovered-*` 用户恢复文件。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveredPolicy {
    /// 默认安全选项：把恢复文件搬到 `<数据目录>/recovered/<会话 id>/` 下保留，不随会话删除。
    #[default]
    Keep,
    /// 用户明确确认连同恢复文件一起删除。
    Delete,
}

/// 结构化的跳过原因，供 UI 直接映射多语言文案；`detail` 为中文明细兜底。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum CleanupSkipReason {
    RecoveredFiles { count: usize, bytes: u64, detail: String },
    NeverAutoClean { detail: String },
    ProtectedSession { detail: String },
    BusyOrActive { detail: String },
    SessionChanged { detail: String },
    Other { detail: String },
}

impl Default for CleanupSkipReason {
    fn default() -> Self {
        Self::Other { detail: String::new() }
    }
}

impl CleanupSkipReason {
    pub fn code(&self) -> &'static str {
        match self {
            Self::RecoveredFiles { .. } => "recovered_files",
            Self::NeverAutoClean { .. } => "never_auto_clean",
            Self::ProtectedSession { .. } => "protected_session",
            Self::BusyOrActive { .. } => "busy_or_active",
            Self::SessionChanged { .. } => "session_changed",
            Self::Other { .. } => "other",
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::RecoveredFiles { detail, .. }
            | Self::NeverAutoClean { detail }
            | Self::ProtectedSession { detail }
            | Self::BusyOrActive { detail }
            | Self::SessionChanged { detail }
            | Self::Other { detail } => detail,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionSkip {
    pub session_id: String,
    pub reason: CleanupSkipReason,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupSkipCount {
    pub code: String,
    pub count: usize,
    pub detail: String,
}

/// 一条持久化的清理历史记录（最近 20 次，新的排在最前）。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupHistoryEntry {
    pub finished_at: Option<DateTime<Utc>>,
    pub automatic: bool,
    /// 涉及的类别：`archived_sessions` / `screenshots` / `outputs` / `checkpoints` / `logs`。
    pub categories: Vec<String>,
    pub freed_bytes: u64,
    pub deleted_sessions: usize,
    pub deleted_files: usize,
    pub skipped: usize,
    pub failed: usize,
    pub recovered_kept_files: usize,
    pub skip_reasons: Vec<CleanupSkipCount>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupStatus {
    pub last_automatic: Option<DateTime<Utc>>,
    pub last_run: Option<CleanupResult>,
    pub history: Vec<CleanupHistoryEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupResult {
    pub finished_at: Option<DateTime<Utc>>,
    pub automatic: bool,
    pub deleted: usize,
    pub freed: u64,
    pub skipped: usize,
    pub failed: usize,
    /// 供当次调用者刷新界面。落盘结果只留计数。
    #[serde(skip)]
    pub deleted_ids: Vec<String>,
    #[serde(default)]
    pub deleted_files: usize,
    #[serde(default)]
    pub skipped_files: usize,
    #[serde(default)]
    pub failed_files: usize,
    #[serde(default)]
    pub skips: Vec<SessionSkip>,
    #[serde(default)]
    pub kept_recovered_files: usize,
    #[serde(default)]
    pub deleted_recovered_files: usize,
    #[serde(default)]
    pub preserved_recovered: Vec<PathBuf>,
    #[serde(default)]
    pub disk_warning: Option<DiskSpaceWarning>,
    #[serde(default)]
    pub resumed_claim: bool,
    /// 执行阶段全量统计会话的数量（仅日志/附件清理跳过时为 0），不落盘。
    #[serde(skip)]
    pub full_scan_sessions: usize,
    /// 未因设置关闭等原因中途提前中止。不落盘。
    #[serde(skip)]
    pub completed_all: bool,
}

impl CleanupStatus {
    pub fn next_run(&self, settings: &CleanupSettings) -> Option<DateTime<Utc>> {
        self.last_automatic?.checked_add_signed(settings.interval())
    }
}

fn state_path(paths: &AppPaths) -> PathBuf {
    paths.home.join("storage-cleanup.json")
}

fn claim_path(paths: &AppPaths) -> PathBuf {
    paths.home.join("storage-cleanup-claim.json")
}

pub fn read_status(paths: &AppPaths) -> io::Result<CleanupStatus> {
    match fs::read(state_path(paths)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(CleanupStatus::default()),
        Err(e) => Err(e),
    }
}

/// 读取最近若干次清理历史（新的在前，最多 `CLEANUP_HISTORY_LIMIT` 条）。
pub fn read_history(paths: &AppPaths) -> io::Result<Vec<CleanupHistoryEntry>> {
    Ok(read_status(paths)?.history)
}

fn save_status(paths: &AppPaths, status: &CleanupStatus) -> io::Result<()> {
    crate::atomic::write_private_atomic(&state_path(paths), &serde_json::to_vec(status).map_err(io::Error::other)?)
}

fn push_history(status: &mut CleanupStatus, entry: CleanupHistoryEntry) {
    status.history.insert(0, entry);
    status.history.truncate(CLEANUP_HISTORY_LIMIT);
}

/// 自动清理认领与执行状态记录，落盘在 `<数据目录>/storage-cleanup-claim.json`。
/// 正常全部完成且无失败时删除该文件；崩溃、中断或有失败时保留，下次 `run_due` 立即重试剩余项。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupClaim {
    pub id: String,
    pub automatic: bool,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub lease_until: DateTime<Utc>,
    pub state: CleanupRunState,
    pub attempt: u32,
    pub plan: CleanupPlan,
    pub settings: CleanupSettings,
    /// 已成功完成（删除或清理）的顶层会话 id；重试时跳过这些项，其余项幂等重试。
    pub done_session_ids: Vec<String>,
    pub processed_count: usize,
    pub freed_bytes: u64,
    pub deleted_sessions: usize,
    pub last_error: Option<String>,
}

/// 未执行 / 部分完成 / 执行失败（正在进行的中间态统一落盘为前两者之一）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupRunState {
    #[default]
    Unexecuted,
    Partial,
    Failed,
}

fn save_claim(paths: &AppPaths, claim: &CleanupClaim) -> io::Result<()> {
    #[cfg(test)]
    if test_faults::fail_claim_write() {
        return Err(io::Error::new(io::ErrorKind::StorageFull, "injected disk full writing cleanup claim"));
    }
    crate::atomic::write_private_atomic(
        claim_path(paths).as_path(),
        &serde_json::to_vec(claim).map_err(io::Error::other)?,
    )
}

fn remove_claim(paths: &AppPaths) {
    match fs::remove_file(claim_path(paths)) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => log::warn!("删除已完成清理认领文件失败：{e}"),
    }
}

/// 查询当前未完成的自动清理认领记录（供界面展示「上次清理未完成，将在下次运行时继续」）。
pub fn read_pending_claim(paths: &AppPaths) -> io::Result<Option<CleanupClaim>> {
    match fs::read(claim_path(paths)) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map(Some).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// 清除待重试的清理认领记录（用户在界面上选择放弃重试时调用）；返回是否原本存在。
pub fn clear_pending_claim(paths: &AppPaths) -> io::Result<bool> {
    match fs::remove_file(claim_path(paths)) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn load_resumable_claim(paths: &AppPaths) -> Option<CleanupClaim> {
    match read_pending_claim(paths) {
        Ok(claim) => claim,
        Err(e) => {
            log::warn!("清理认领记录损坏，已忽略并重新扫描：{e}");
            let bad = claim_path(paths).with_extension(format!("json.corrupt-{}", Utc::now().format("%Y%m%d%H%M%S")));
            let _ = fs::rename(claim_path(paths), bad);
            None
        }
    }
}

fn cleanup_lock(paths: &AppPaths) -> io::Result<Option<File>> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(paths.home.join("storage-cleanup.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(super) enum Age {
    All,
    Before(SystemTime),
}

type Cutoffs = [Option<Age>; 3];

/// 计划中的一个具体候选文件。执行时逐项核对大小、mtime、inode 和内容采样指纹后才删除。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCandidate {
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ns: u64,
    #[serde(default)]
    pub fingerprint: String,
    #[serde(default)]
    pub ino: u64,
}

fn inode_of(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        0
    }
}

fn system_time_ns(t: SystemTime) -> u64 {
    t.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64).unwrap_or(0)
}

/// 采样首尾各 8 KiB 计算内容摘要；符号链接只哈希链接目标路径，绝不顺着链接读取外部文件。
fn fingerprint_of(path: &Path, meta: &fs::Metadata) -> String {
    if meta.file_type().is_symlink() {
        return fs::read_link(path)
            .map(|target| djg_core::tool::content_digest(target.as_os_str().as_encoded_bytes()))
            .unwrap_or_default();
    }
    if !meta.is_file() {
        return String::new();
    }
    let Ok(mut file) = File::open(path) else { return String::new() };
    let len = meta.len();
    let mut buf = Vec::with_capacity(16384);
    let head = len.min(8192) as usize;
    let mut chunk = vec![0u8; head];
    if head > 0 {
        if file.read_exact(&mut chunk).is_err() {
            return String::new();
        }
        buf.extend_from_slice(&chunk);
    }
    if len > 8192 {
        if file.seek(SeekFrom::End(-(len.min(8192) as i64))).is_err() {
            return String::new();
        }
        let tail = (len.min(8192)) as usize;
        let mut tchunk = vec![0u8; tail];
        if file.read_exact(&mut tchunk).is_err() {
            return String::new();
        }
        buf.extend_from_slice(&tchunk);
    }
    djg_core::tool::content_digest(&buf)
}

fn candidate_from_meta(path: &Path, meta: &fs::Metadata) -> FileCandidate {
    FileCandidate {
        path: path.to_path_buf(),
        size: meta.len(),
        mtime_ns: mtime_ns(meta),
        fingerprint: fingerprint_of(path, meta),
        ino: inode_of(meta),
    }
}

/// 现场复核候选文件是否与计划时一致（存在、是普通文件或链接、大小/mtime/inode/采样指纹未变）。
pub fn candidate_matches(cand: &FileCandidate) -> bool {
    let Ok(meta) = fs::symlink_metadata(&cand.path) else { return false };
    if !meta.is_file() && !meta.file_type().is_symlink() {
        return false;
    }
    if meta.len() != cand.size || mtime_ns(&meta) != cand.mtime_ns {
        return false;
    }
    if cand.ino != 0 && inode_of(&meta) != cand.ino {
        return false;
    }
    if !cand.fingerprint.is_empty() && fingerprint_of(&cand.path, &meta) != cand.fingerprint {
        return false;
    }
    true
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Delete {
        archived_only: bool,
        #[serde(default)]
        recovered_policy: RecoveredPolicy,
    },
    Attachments {
        cutoffs: Cutoffs,
        files: Option<Vec<FileCandidate>>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionCleanup {
    usage: SessionUsage,
    action: Action,
}

/// 预览失效的结构化错误；执行返回 `io::Error` 时可通过 [`stale_plan_error`] 取出。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StalePlanError {
    /// `expired` / `root_replaced` / `mass_invalidated`。
    pub code: String,
    pub detail: String,
}

impl std::fmt::Display for StalePlanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", ::djg_l10n::t!("清理预览已失效（{}）：{}", self.code, self.detail))
    }
}

impl std::error::Error for StalePlanError {}

/// 从执行返回的 `io::Error` 中提取预览失效原因；非预览失效返回 `None`。
pub fn stale_plan_error(err: &io::Error) -> Option<&StalePlanError> {
    err.get_ref()?.downcast_ref::<StalePlanError>()
}

fn stale_io_error(code: &str, detail: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, StalePlanError { code: code.to_owned(), detail })
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupPlan {
    sessions: Vec<SessionCleanup>,
    log: Option<SystemTime>,
    pub archived: usize,
    pub archive_bytes: u64,
    pub attachment_bytes: [u64; 3],
    pub log_bytes: u64,
    pub skipped: usize,
    pub failed: usize,
    /// 删除会话计划涉及/保留的恢复文件数与字节数（供手动删除确认提示）。
    pub recovered_files: usize,
    pub recovered_bytes: u64,
    pub skip_reasons: Vec<SessionSkip>,
    /// 手动删除计划中仍带「永不自动清理」标记的会话 id 列表（仅作提示，不阻止手动删除）。
    pub never_auto_clean_manual: Vec<String>,
    pub created_at: Option<SystemTime>,
    pub expires_at: Option<SystemTime>,
    pub sessions_dir: PathBuf,
    pub root_identity: Option<String>,
}

impl CleanupPlan {
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty() && self.log.is_none()
    }

    pub fn archived_sessions(&self) -> impl Iterator<Item = &SessionUsage> {
        self.sessions
            .iter()
            .filter(|item| matches!(item.action, Action::Delete { archived_only: true, .. }))
            .map(|item| &item.usage)
    }

    /// 计划中记录的全部附件候选文件（用于界面核对预览范围）。
    pub fn candidate_files(&self) -> impl Iterator<Item = &FileCandidate> {
        self.sessions.iter().flat_map(|item| match &item.action {
            Action::Attachments { files: Some(files), .. } => files.as_slice(),
            _ => &[][..],
        })
    }

    pub fn recovered_summary(&self) -> (usize, u64) {
        (self.recovered_files, self.recovered_bytes)
    }

    pub fn planned_session_count(&self) -> usize {
        self.sessions.len()
    }

    /// 检查预览是否过期或目录代际已变化；通过后再做候选文件抽样/全量核对。
    pub fn check_fresh(&self, now: SystemTime) -> Result<(), StalePlanError> {
        if self.expires_at.is_some_and(|expires| now > expires) {
            return Err(StalePlanError {
                code: "expired".into(),
                detail: ::djg_l10n::t!("预览已超过有效期，请重新扫描后再执行清理").into(),
            });
        }
        if let (Some(expected), Some(current)) = (&self.root_identity, root_identity(&self.sessions_dir))
            && expected != &current
        {
            return Err(StalePlanError {
                code: "root_replaced".into(),
                detail: ::djg_l10n::t!("会话目录已被替换（代际变化），请重新扫描").into(),
            });
        }
        Ok(())
    }
}

fn root_identity(dir: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(dir).ok()?;
        Some(format!("{}:{}", meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let canonical = fs::canonicalize(dir).ok()?;
        let meta = fs::metadata(dir).ok()?;
        let created = meta
            .created()
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        Some(format!("{}:{created}", canonical.to_string_lossy()))
    }
}

fn make_plan(dir: &Path, now: SystemTime) -> CleanupPlan {
    CleanupPlan {
        sessions_dir: dir.to_path_buf(),
        root_identity: root_identity(dir),
        created_at: Some(now),
        expires_at: now.checked_add(Duration::from_secs(PLAN_TTL_SECS)),
        ..Default::default()
    }
}

fn cutoff(now: SystemTime, days: u32) -> Option<SystemTime> {
    (1..=MAX_DAYS).contains(&days).then(|| now.checked_sub(Duration::from_secs(u64::from(days) * DAY))).flatten()
}

fn old_archive(usage: &SessionUsage, before: SystemTime, scheduled_only: bool) -> bool {
    (!scheduled_only || usage.scheduled)
        && usage.archived_at.is_some_and(|at| SystemTime::from(at) < before)
        && usage.updated_at.is_some_and(|at| SystemTime::from(at) < before)
}

fn family_recovered_stats(dir: &Path, family: &[String]) -> (usize, u64) {
    let mut count = 0;
    let mut bytes = 0;
    for cid in family {
        if !valid_session_id(cid) {
            continue;
        }
        let artifacts = dir.join(format!("{cid}.artifacts"));
        if real_dir(&artifacts).unwrap_or(false)
            && let Ok((c, b)) = crate::checkpoint::recovered_stats(&artifacts)
        {
            count += c;
            bytes += b;
        }
    }
    (count, bytes)
}

fn session_keep_marked(keep_set: &HashSet<String>, usage: &SessionUsage) -> bool {
    keep_set.contains(&usage.id) || usage.family.iter().any(|id| keep_set.contains(id))
}

fn sum_item_sizes(items: &[(FileCandidate, usize)]) -> [u64; 3] {
    let mut sizes = [0u64; 3];
    for (cand, ix) in items {
        sizes[*ix] += cand.size;
    }
    sizes
}

fn list_candidates_for_cutoffs(
    dir: &Path,
    family: &[String],
    cutoffs: Cutoffs,
) -> io::Result<Vec<(FileCandidate, usize)>> {
    let mut items = Vec::new();
    for artifacts in artifact_dirs(dir, family)? {
        let artifacts_ok = real_dir(&artifacts)?;
        if cutoffs[..2].iter().any(Option::is_some) && artifacts_ok {
            visit_files(&artifacts, true, |path, name, meta| {
                if let Some(ix) = attachment_index(name)
                    && old_file(meta, cutoffs[ix])
                {
                    items.push((candidate_from_meta(&path, meta), ix));
                }
                Ok(())
            })?;
        }
        if let Some(age) = cutoffs[2]
            && artifacts_ok
            && real_dir(&artifacts.join("checkpoints"))?
        {
            let before = match age {
                Age::All => None,
                Age::Before(before) => Some(before),
            };
            // 与执行共用同一套基准引用分析：仍被保留版本引用的基准不计入可释放列表。
            let planned = crate::checkpoint::plan_prune(&artifacts, before)?;
            for file in planned.files {
                if let Ok(meta) = fs::symlink_metadata(&file.path) {
                    let mut cand = candidate_from_meta(&file.path, &meta);
                    cand.size = file.size;
                    cand.mtime_ns = system_time_ns(file.modified);
                    items.push((cand, 2));
                }
            }
        }
    }
    items.sort_by(|a, b| a.0.path.cmp(&b.0.path));
    items.dedup_by(|a, b| a.0.path == b.0.path);
    Ok(items)
}

pub fn preview(
    paths: &AppPaths,
    settings: &CleanupSettings,
    protected: &HashSet<String>,
    now: SystemTime,
) -> io::Result<CleanupPlan> {
    let dir = paths.sessions_dir();
    if !real_dir(&dir)? {
        return Err(io::Error::new(io::ErrorKind::NotFound, "missing sessions directory"));
    }
    let mut plan = make_plan(&dir, now);
    let archives = cutoff(now, settings.archived_days);
    let attachments = [settings.screenshot_days, settings.output_days, settings.checkpoint_days]
        .map(|days| cutoff(now, days).map(Age::Before));
    let has_day_rules = archives.is_some() || attachments.iter().any(Option::is_some);
    let has_caps = settings.max_total_attachment_bytes > 0 || settings.max_session_attachment_bytes > 0;
    let keep_set = keep::load_keep_set(paths)?;

    if has_day_rules || has_caps {
        let scanned = scan_sessions_uncached(&dir)?;
        for usage in &scanned {
            if session_keep_marked(&keep_set, usage) {
                plan.skipped += 1;
                plan.skip_reasons.push(SessionSkip {
                    session_id: usage.id.clone(),
                    reason: CleanupSkipReason::NeverAutoClean {
                        detail: ::djg_l10n::t!("会话标记了「永不自动清理」，自动规则已跳过").into(),
                    },
                });
                continue;
            }
            let archive = archives.is_some_and(|before| old_archive(usage, before, settings.scheduled_only));
            if archive && !usage.pinned && !usage.pending {
                let (rc, rb) = family_recovered_stats(&dir, &usage.family);
                if rc > 0 {
                    plan.skipped += 1;
                    plan.skip_reasons.push(SessionSkip {
                        session_id: usage.id.clone(),
                        reason: CleanupSkipReason::RecoveredFiles {
                            count: rc,
                            bytes: rb,
                            detail: ::djg_l10n::t!("会话含 {rc} 项用户恢复文件（共 {rb} 字节），自动清理已跳过"; rc: rc, rb: rb),
                        },
                    });
                } else if protected.contains(&usage.id) {
                    plan.skipped += 1;
                    plan.skip_reasons.push(SessionSkip {
                        session_id: usage.id.clone(),
                        reason: CleanupSkipReason::ProtectedSession {
                            detail: ::djg_l10n::t!("会话正在使用或受保护").into(),
                        },
                    });
                } else {
                    plan.archived += 1;
                    plan.archive_bytes += usage.total();
                    plan.sessions.push(SessionCleanup {
                        usage: usage.clone(),
                        action: Action::Delete { archived_only: true, recovered_policy: RecoveredPolicy::Keep },
                    });
                }
                continue;
            }
            if !has_day_rules || usage.updated_at.is_none() || usage.pending || usage.reclaimable() == 0 {
                continue;
            }
            match list_candidates_for_cutoffs(&dir, &usage.family, attachments) {
                Ok(items) => {
                    let sizes = sum_item_sizes(&items);
                    if sizes.iter().any(|size| *size > 0) {
                        if protected.contains(&usage.id) {
                            plan.skipped += 1;
                            plan.skip_reasons.push(SessionSkip {
                                session_id: usage.id.clone(),
                                reason: CleanupSkipReason::ProtectedSession {
                                    detail: ::djg_l10n::t!("会话正在使用或受保护，附件清理已跳过").into(),
                                },
                            });
                            continue;
                        }
                        for (total, size) in plan.attachment_bytes.iter_mut().zip(sizes) {
                            *total += size;
                        }
                        let files = items.into_iter().map(|(c, _)| c).collect();
                        plan.sessions.push(SessionCleanup {
                            usage: usage.clone(),
                            action: Action::Attachments { cutoffs: attachments, files: Some(files) },
                        });
                    }
                }
                Err(e) => {
                    log::warn!("无法预览会话 {} 的附件清理：{e}", usage.id);
                    plan.failed += 1;
                }
            }
        }
        if has_caps {
            apply_capacity_limits(&dir, settings, &scanned, &keep_set, protected, &mut plan)?;
        }
    }
    if let Some(before) = cutoff(now, settings.log_days)
        && let Some(meta) = old_log(paths, before)?
    {
        plan.log = Some(before);
        plan.log_bytes = meta.len();
    }
    Ok(plan)
}

/// S05 容量上限：超出单会话或总量上限时，按修改时间从旧到新挑选额外的普通附件加入清理计划。
/// 不挑选受保护、挂起、`pinned`（自动清理仍尊重置顶）或标记「永不自动清理」的会话，也不碰 `recovered-*`。
fn apply_capacity_limits(
    dir: &Path,
    settings: &CleanupSettings,
    scanned: &[SessionUsage],
    keep_set: &HashSet<String>,
    protected: &HashSet<String>,
    plan: &mut CleanupPlan,
) -> io::Result<()> {
    let mut selected: HashSet<PathBuf> = plan.candidate_files().map(|c| c.path.clone()).collect();
    let total_limit = settings.max_total_attachment_bytes;

    let eligible_session = |u: &SessionUsage| {
        !protected.contains(&u.id)
            && !session_keep_marked(keep_set, u)
            && !u.pinned
            && !u.pending
            && u.updated_at.is_some()
            && u.reclaimable() > 0
    };

    // 先把现有预览中已选文件计入各会话已释放量，避免重复加文件。
    let mut session_existing_bytes: HashMap<String, u64> = HashMap::new();
    for item in &plan.sessions {
        if let Action::Attachments { files: Some(files), .. } = &item.action {
            session_existing_bytes.insert(item.usage.id.clone(), files.iter().map(|f| f.size).sum());
        }
    }

    for usage in scanned.iter().filter(|u| eligible_session(u)) {
        let limit = settings.max_session_attachment_bytes;
        if limit == 0 || usage.reclaimable() <= limit {
            continue;
        }
        let mut items = list_candidates_for_cutoffs(dir, &usage.family, [Some(Age::All); 3])?;
        items.retain(|(c, _)| !selected.contains(&c.path));
        items.sort_by_key(|(c, _)| c.mtime_ns);
        let mut remaining =
            usage.reclaimable().saturating_sub(session_existing_bytes.get(&usage.id).copied().unwrap_or(0));
        let mut extra = Vec::new();
        for (cand, ix) in items {
            if remaining <= limit {
                break;
            }
            remaining = remaining.saturating_sub(cand.size);
            selected.insert(cand.path.clone());
            extra.push((cand, ix));
        }
        add_extra_attachment_candidates(plan, usage, extra);
    }

    if total_limit > 0 {
        let total_attachments: u64 = scanned.iter().map(SessionUsage::reclaimable).sum();
        let current_selected: u64 = plan.candidate_files().map(|c| c.size).sum();
        let mut over = total_attachments.saturating_sub(total_limit).saturating_sub(current_selected);
        if over > 0 {
            let mut pool = Vec::new();
            for usage in scanned.iter().filter(|u| eligible_session(u)) {
                for (cand, ix) in list_candidates_for_cutoffs(dir, &usage.family, [Some(Age::All); 3])? {
                    if !selected.contains(&cand.path) {
                        pool.push((cand, ix, usage.clone()));
                    }
                }
            }
            pool.sort_by_key(|(c, _, _)| c.mtime_ns);
            let mut extra = Vec::new();
            for (cand, ix, usage) in pool {
                if over == 0 {
                    break;
                }
                over = over.saturating_sub(cand.size);
                selected.insert(cand.path.clone());
                extra.push((cand, ix, usage));
            }
            // 按会话归并，保持计划结构按会话执行。
            let mut grouped: Vec<(SessionUsage, Vec<(FileCandidate, usize)>)> = Vec::new();
            for (cand, ix, usage) in extra {
                if let Some(entry) = grouped.iter_mut().find(|(u, _)| u.id == usage.id) {
                    entry.1.push((cand, ix));
                } else {
                    grouped.push((usage, vec![(cand, ix)]));
                }
            }
            for (usage, items) in grouped {
                add_extra_attachment_candidates(plan, &usage, items);
            }
        }
    }
    Ok(())
}

fn add_extra_attachment_candidates(plan: &mut CleanupPlan, usage: &SessionUsage, items: Vec<(FileCandidate, usize)>) {
    if items.is_empty() {
        return;
    }
    for (total, size) in plan.attachment_bytes.iter_mut().zip(sum_item_sizes(&items)) {
        *total += size;
    }
    if let Some(entry) = plan.sessions.iter_mut().find(|s| s.usage.id == usage.id) {
        if let Action::Attachments { files, .. } = &mut entry.action {
            let vec = files.get_or_insert_with(Vec::new);
            vec.extend(items.into_iter().map(|(c, _)| c));
        }
        return;
    }
    plan.sessions.push(SessionCleanup {
        usage: usage.clone(),
        action: Action::Attachments {
            cutoffs: [None, None, None],
            files: Some(items.into_iter().map(|(c, _)| c).collect()),
        },
    });
}

/// 为手动清理会话附件构造计划。会立即记录具体候选文件，执行时只删除与预览一致的那些文件。
pub fn session_attachments(usage: SessionUsage, kinds: &[Kind]) -> CleanupPlan {
    let cutoffs =
        [Kind::Screenshots, Kind::Outputs, Kind::Checkpoints].map(|kind| kinds.contains(&kind).then_some(Age::All));
    let now = SystemTime::now();
    let mut plan = make_plan(&usage.sessions_dir, now);
    let files = if usage.sessions_dir.as_os_str().is_empty() {
        None
    } else {
        match list_candidates_for_cutoffs(&usage.sessions_dir, &usage.family, cutoffs) {
            Ok(items) => {
                plan.attachment_bytes = sum_item_sizes(&items);
                Some(items.into_iter().map(|(c, _)| c).collect())
            }
            Err(e) => {
                log::warn!("无法列出会话 {} 的候选附件：{e}", usage.id);
                plan.failed = 1;
                Some(Vec::new())
            }
        }
    };
    plan.sessions.push(SessionCleanup { usage, action: Action::Attachments { cutoffs, files } });
    plan
}

/// 手动删除会话计划：默认保留 `recovered-*`（删除时搬到数据目录 `recovered/` 下）。
pub fn session_deletion(usage: SessionUsage) -> CleanupPlan {
    session_deletion_with(usage, RecoveredPolicy::Keep)
}

/// 手动删除会话计划，可显式指定 `RecoveredPolicy::Delete` 连同恢复文件一起删除。
pub fn session_deletion_with(usage: SessionUsage, policy: RecoveredPolicy) -> CleanupPlan {
    let now = SystemTime::now();
    let mut plan = make_plan(&usage.sessions_dir, now);
    let (rc, rb) = if usage.sessions_dir.as_os_str().is_empty() {
        (usage.recovered_count, usage.recovered)
    } else {
        family_recovered_stats(&usage.sessions_dir, &usage.family)
    };
    plan.archive_bytes = usage.total();
    plan.recovered_files = rc;
    plan.recovered_bytes = rb;
    if usage.never_auto_clean {
        plan.never_auto_clean_manual.push(usage.id.clone());
    }
    plan.sessions
        .push(SessionCleanup { usage, action: Action::Delete { archived_only: false, recovered_policy: policy } });
    plan
}

pub fn run_manual(core: &crate::App, plan: CleanupPlan, protected: &HashSet<String>) -> io::Result<CleanupStatus> {
    let Some(_lock) = cleanup_lock(&core.paths)? else {
        return Err(io::ErrorKind::WouldBlock.into());
    };
    let mut status = read_status(&core.paths)?;
    let categories = plan_categories(&plan);
    let result = execute(core, plan, protected, false, || true, None)?;
    push_history(&mut status, history_entry(&result, &categories));
    status.last_run = Some(result);
    save_status(&core.paths, &status)?;
    Ok(status)
}

fn history_entry(result: &CleanupResult, categories: &[String]) -> CleanupHistoryEntry {
    let mut counts: BTreeMap<&'static str, (usize, String)> = BTreeMap::new();
    for skip in &result.skips {
        let entry = counts.entry(skip.reason.code()).or_insert((0, skip.reason.detail().to_owned()));
        entry.0 += 1;
    }
    CleanupHistoryEntry {
        finished_at: result.finished_at,
        automatic: result.automatic,
        categories: categories.to_vec(),
        freed_bytes: result.freed,
        deleted_sessions: result.deleted,
        deleted_files: result.deleted_files,
        skipped: result.skipped,
        failed: result.failed + result.failed_files,
        recovered_kept_files: result.kept_recovered_files,
        skip_reasons: counts
            .into_iter()
            .map(|(code, (count, detail))| CleanupSkipCount { code: code.into(), count, detail })
            .collect(),
    }
}

fn plan_categories(plan: &CleanupPlan) -> Vec<String> {
    let mut out = Vec::new();
    if plan.sessions.iter().any(|s| matches!(s.action, Action::Delete { .. })) {
        out.push("archived_sessions".to_owned());
    }
    if plan.attachment_bytes[0] > 0 || plan.candidate_files().any(|c| attachment_index_for_path(&c.path) == Some(0)) {
        out.push("screenshots".to_owned());
    }
    if plan.attachment_bytes[1] > 0 || plan.candidate_files().any(|c| attachment_index_for_path(&c.path) == Some(1)) {
        out.push("outputs".to_owned());
    }
    if plan.attachment_bytes[2] > 0 || plan.candidate_files().any(|c| c.path.extension().is_some_and(|e| e == "json")) {
        out.push("checkpoints".to_owned());
    }
    if plan.log.is_some() {
        out.push("logs".to_owned());
    }
    out
}

fn attachment_index_for_path(path: &Path) -> Option<usize> {
    path.file_name().and_then(|n| n.to_str()).and_then(attachment_index)
}

/// 程序恢复运行后补做一次。同一数据目录只由一个桌面进程认领当次自动清理。
/// 若存在上次崩溃/中断/失败留下的认领记录，本轮拿到锁后立即重试剩余项，不等完整清理周期。
pub fn run_due(
    core: &crate::App,
    protected: &HashSet<String>,
    now: DateTime<Utc>,
) -> io::Result<Option<CleanupStatus>> {
    let settings = core.config.get().storage.clone();
    if !settings.automatic || core.config.last_error().is_some() {
        return Ok(None);
    }
    let Some(_lock) = cleanup_lock(&core.paths)? else { return Ok(None) };
    let mut status = read_status(&core.paths)?;
    if let Some(mut claim) = load_resumable_claim(&core.paths) {
        return run_claim(core, protected, now, &settings, &mut status, &mut claim, true).map(Some);
    }
    if !settings.has_rules() || status.next_run(&settings).is_some_and(|next| next > now) {
        return Ok(None);
    }
    let plan = preview(&core.paths, &settings, protected, now.into())?;
    let still_enabled = || core.config.get().storage == settings && core.config.last_error().is_none();
    if !still_enabled() {
        return Ok(None);
    }
    let mut claim = CleanupClaim {
        id: djg_core::new_id(),
        automatic: true,
        started_at: now,
        updated_at: now,
        lease_until: now + chrono::TimeDelta::seconds(CLAIM_LEASE_SECS),
        state: CleanupRunState::Unexecuted,
        attempt: 1,
        plan,
        settings: settings.clone(),
        done_session_ids: Vec::new(),
        processed_count: 0,
        freed_bytes: 0,
        deleted_sessions: 0,
        last_error: None,
    };
    // 先落盘认领记录再记周期认领时间并删除：认领文件写失败（如磁盘写满）时不改周期时间，下一轮立即可重跑。
    save_claim(&core.paths, &claim)?;
    status.last_automatic = Some(now);
    save_status(&core.paths, &status)?;
    run_claim(core, protected, now, &settings, &mut status, &mut claim, false).map(Some)
}

fn run_claim(
    core: &crate::App,
    protected: &HashSet<String>,
    now: DateTime<Utc>,
    settings: &CleanupSettings,
    status: &mut CleanupStatus,
    claim: &mut CleanupClaim,
    resumed: bool,
) -> io::Result<CleanupStatus> {
    claim.state =
        if claim.done_session_ids.is_empty() { CleanupRunState::Unexecuted } else { CleanupRunState::Partial };
    claim.updated_at = now;
    claim.lease_until = now + chrono::TimeDelta::seconds(CLAIM_LEASE_SECS);
    if resumed {
        claim.attempt = claim.attempt.saturating_add(1);
    }
    let _ = save_claim(&core.paths, claim);
    let categories = plan_categories(&claim.plan);
    // 恢复重试时只要求「自动清理仍开启且配置无读取错误」，不要求配置与认领时逐字节相等，
    // 否则用户改了无关的存储参数会导致未完成认领永远无法推进。
    let still_allowed = || core.config.get().storage.automatic && core.config.last_error().is_none();
    let plan = claim.plan.clone();
    let exec_result = execute(core, plan, protected, true, still_allowed, Some(claim));
    let mut result = match exec_result {
        Ok(mut r) => {
            r.resumed_claim = resumed;
            r
        }
        Err(e) => {
            // Interrupted 视为崩溃式中断：保留已落盘的 Unexecuted/Partial 状态，不覆盖成业务失败。
            if e.kind() != io::ErrorKind::Interrupted {
                claim.state =
                    if claim.done_session_ids.is_empty() { CleanupRunState::Failed } else { CleanupRunState::Partial };
                claim.last_error = Some(e.to_string());
            }
            claim.updated_at = Utc::now();
            let _ = save_claim(&core.paths, claim);
            return Err(e);
        }
    };
    let had_failures = result.failed > 0 || result.failed_files > 0;
    if result.completed_all && !had_failures {
        remove_claim(&core.paths);
    } else {
        claim.state = if had_failures {
            CleanupRunState::Failed
        } else if claim.done_session_ids.is_empty() {
            CleanupRunState::Unexecuted
        } else {
            CleanupRunState::Partial
        };
        if claim.last_error.is_none() && had_failures {
            claim.last_error = Some(::djg_l10n::t!(
                "清理中有失败项：会话失败 {} 个，文件失败 {} 个",
                result.failed,
                result.failed_files
            ));
        }
        claim.updated_at = Utc::now();
        let _ = save_claim(&core.paths, claim);
    }
    result.disk_warning = check_disk_space(&core.paths, settings.min_free_disk_bytes);
    push_history(status, history_entry(&result, &categories));
    status.last_run = Some(result);
    save_status(&core.paths, status)?;
    Ok(status.clone())
}

fn execute(
    core: &crate::App,
    plan: CleanupPlan,
    protected: &HashSet<String>,
    automatic: bool,
    still_allowed: impl Fn() -> bool,
    mut claim: Option<&mut CleanupClaim>,
) -> io::Result<CleanupResult> {
    let dir = core.paths.sessions_dir();
    if !real_dir(&dir)? {
        return Err(io::Error::new(io::ErrorKind::NotFound, "missing sessions directory"));
    }
    // 预览失效检查：过期、目录代际变化，或候选文件大面积失效时要求重新扫描，绝不删除剩余部分。
    plan.check_fresh(SystemTime::now()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    if !automatic {
        let mut total_cands = 0usize;
        let mut invalid = 0usize;
        for item in &plan.sessions {
            if let Action::Attachments { files: Some(files), .. } = &item.action {
                for cand in files {
                    total_cands += 1;
                    if !candidate_matches(cand) {
                        invalid += 1;
                    }
                }
            }
        }
        if total_cands >= STALE_MIN_FILES && invalid * STALE_RATIO_DEN >= total_cands * STALE_RATIO_NUM {
            return Err(stale_io_error(
                "mass_invalidated",
                ::djg_l10n::t!("计划中的 {total_cands} 个候选文件已有 {invalid} 个变化或消失（>=80%），请重新扫描"; total_cands: total_cands, invalid: invalid),
            ));
        }
    }

    let mut result = CleanupResult {
        automatic,
        skipped: plan.skipped,
        failed: plan.failed,
        skips: plan.skip_reasons.clone(),
        completed_all: true,
        disk_warning: check_disk_space(&core.paths, core.config.get().storage.min_free_disk_bytes),
        ..Default::default()
    };
    let keep_set = keep::load_keep_set(&core.paths).unwrap_or_default();
    core.harness.release_idle_sessions();

    // 只有涉及整会话删除时才全量统计会话族；纯日志或纯附件清理不做完整会话复扫。
    let need_full_scan = plan.sessions.iter().any(|s| matches!(s.action, Action::Delete { .. }));
    let current: HashMap<String, SessionUsage> = if need_full_scan {
        let scanned = scan_sessions_uncached(&dir)?;
        result.full_scan_sessions = scanned.len();
        scanned.into_iter().map(|u| (u.id.clone(), u)).collect()
    } else {
        HashMap::new()
    };

    for SessionCleanup { mut usage, action } in plan.sessions {
        usage.family.sort_unstable();
        let id = &usage.id;
        if claim.as_ref().is_some_and(|c| c.done_session_ids.contains(id)) {
            continue;
        }
        if !still_allowed() {
            result.completed_all = false;
            break;
        }
        if protected.contains(id) {
            result.skipped += 1;
            result.skips.push(SessionSkip {
                session_id: id.clone(),
                reason: CleanupSkipReason::ProtectedSession {
                    detail: ::djg_l10n::t!("会话受保护或正在界面中使用").into(),
                },
            });
            continue;
        }
        if automatic && (usage.never_auto_clean || session_keep_marked(&keep_set, &usage)) {
            result.skipped += 1;
            result.skips.push(SessionSkip {
                session_id: id.clone(),
                reason: CleanupSkipReason::NeverAutoClean {
                    detail: ::djg_l10n::t!("会话标记了「永不自动清理」").into(),
                },
            });
            continue;
        }

        let family_ok = if need_full_scan {
            current.get(id).is_some_and(|now| {
                let mut fam = now.family.clone();
                fam.sort_unstable();
                fam == usage.family
            })
        } else {
            family_root_matches(&dir, &usage)
        };
        if !family_ok {
            result.skipped += 1;
            result.skips.push(SessionSkip {
                session_id: id.clone(),
                reason: CleanupSkipReason::SessionChanged {
                    detail: ::djg_l10n::t!("会话家族或元数据在预览后发生变化").into(),
                },
            });
            continue;
        }

        let children: Vec<_> = usage.family.iter().filter(|cid| *cid != id).cloned().collect();
        let archived_only = match action {
            Action::Delete { archived_only, .. } => Some(archived_only),
            Action::Attachments { .. } => None,
        };
        let delete = archived_only.is_some();
        let recovered_policy = match action {
            Action::Delete { recovered_policy, .. } => recovered_policy,
            Action::Attachments { .. } => RecoveredPolicy::Keep,
        };
        let cutoff_mode = match &action {
            Action::Attachments { cutoffs, files: None } => Some(*cutoffs),
            _ => None,
        };
        let explicit_files: Option<Vec<FileCandidate>> = match &action {
            Action::Attachments { files: Some(files), .. } => Some(files.clone()),
            _ => None,
        };

        // 自动删除归档前复核恢复文件：有恢复文件一律跳过并给出结构化原因。
        if archived_only == Some(true) {
            let (rc, rb) = family_recovered_stats(&dir, &usage.family);
            if rc > 0 {
                result.skipped += 1;
                result.skips.push(SessionSkip {
                    session_id: id.clone(),
                    reason: CleanupSkipReason::RecoveredFiles {
                        count: rc,
                        bytes: rb,
                        detail: ::djg_l10n::t!("会话含 {rc} 项用户恢复文件，自动删除已跳过"; rc: rc),
                    },
                });
                continue;
            }
        }

        // 手动删除默认保留恢复文件：先把 recovered-* 搬到数据目录 recovered/<会话>/ 下（掉电安全，删失败会搬回）。
        let mut recovered_hold = None;
        let mut moved_bytes = 0u64;
        let mut moved_dests = Vec::new();
        if archived_only == Some(false) {
            let (rc, _rb) = family_recovered_stats(&dir, &usage.family);
            match recovered_policy {
                RecoveredPolicy::Keep => {
                    if rc > 0 {
                        match RecoveredHold::move_out(&core.paths, id, &usage.family) {
                            Ok(hold) => {
                                moved_bytes = hold.moved_bytes;
                                moved_dests = hold.destinations();
                                recovered_hold = Some(hold);
                            }
                            Err(e) => {
                                result.skipped += 1;
                                result.failed_files += 1;
                                result.skips.push(SessionSkip {
                                    session_id: id.clone(),
                                    reason: CleanupSkipReason::Other {
                                        detail: ::djg_l10n::t!("暂存恢复文件失败，已跳过删除：{e}"; e: e),
                                    },
                                });
                                continue;
                            }
                        }
                    }
                }
                RecoveredPolicy::Delete => {
                    result.deleted_recovered_files += rc;
                }
            }
        }

        let mut session_completed = false;
        let mut freed = 0u64;
        let mut deleted_files = 0usize;
        let mut skipped_files = 0usize;
        let mut failed_files = 0usize;
        let eligible = |meta: &djg_core::SessionMeta| {
            still_allowed()
                && !meta.storage_needs_repair
                && meta.pending_inputs.is_empty()
                && match archived_only {
                    Some(true) => {
                        !meta.pinned
                            && !session_keep_marked(&keep_set, &usage)
                            && meta.archived_at == usage.archived_at
                            && meta.is_scheduled() == usage.scheduled
                            && Some(meta.updated_at) == usage.updated_at
                    }
                    Some(false) => Some(meta.updated_at) == usage.updated_at,
                    None => true,
                }
        };
        let attach_dir = dir.clone();
        let family = usage.family.clone();
        let maintain = core.harness.maintain_idle_session(id, &children, eligible, delete, || {
            if delete {
                return Ok(());
            }
            if let Some(cutoffs) = cutoff_mode {
                freed += clean_attachments_immediate(&attach_dir, &family, cutoffs)?;
            } else if let Some(files) = &explicit_files {
                // 基准文件（.base）放在同批检查点之后删，避免先复核引用时旧引用还没删导致误跳过。
                for cand in files
                    .iter()
                    .filter(|c| c.path.extension().is_none_or(|e| e != "base"))
                    .chain(files.iter().filter(|c| c.path.extension().is_some_and(|e| e == "base")))
                {
                    if !candidate_matches(cand) {
                        skipped_files += 1;
                        continue;
                    }
                    if !checkpoint_base_safe_to_delete(&cand.path) {
                        skipped_files += 1;
                        continue;
                    }
                    match remove_candidate_file(&cand.path) {
                        Ok(true) => {
                            freed += cand.size;
                            deleted_files += 1;
                        }
                        Ok(false) => skipped_files += 1,
                        Err(e) => {
                            log::warn!("删除候选文件 {} 失败：{e}", cand.path.display());
                            failed_files += 1;
                        }
                    }
                }
            }
            Ok(())
        });
        // 删失败或未执行时 guard drop 自动把恢复文件搬回原处；只有确认删完才提交保留位置。
        match maintain {
            Ok(true) => {
                session_completed = true;
                if let Some(mut hold) = recovered_hold.take() {
                    hold.commit();
                    result.kept_recovered_files += hold.moved.len();
                    result.preserved_recovered.extend(moved_dests);
                }
                if delete {
                    result.deleted += 1;
                    result.deleted_ids.push(id.clone());
                    let total_now = current.get(id).map_or(usage.total(), SessionUsage::total);
                    freed = total_now.saturating_sub(moved_bytes);
                    if let Err(e) = core.workbench.purge_notifications_of_session(id) {
                        log::warn!("清理会话 {id} 的提醒失败：{e}");
                    }
                    result.freed += freed;
                } else {
                    result.freed += freed;
                }
                result.deleted_files += deleted_files;
                result.skipped_files += skipped_files;
                result.failed_files += failed_files;
            }
            Ok(false) => {
                // guard 在这里 drop，未 commit 会把恢复文件搬回原位
                drop(recovered_hold.take());
                result.skipped += 1;
                result.skips.push(SessionSkip {
                    session_id: id.clone(),
                    reason: CleanupSkipReason::BusyOrActive {
                        detail: ::djg_l10n::t!("会话正在运行、被占用或元数据已变化").into(),
                    },
                });
            }
            Err(e) => {
                drop(recovered_hold.take());
                result.failed += 1;
                result.skips.push(SessionSkip {
                    session_id: id.clone(),
                    reason: CleanupSkipReason::Other { detail: ::djg_l10n::t!("清理失败：{e}"; e: e) },
                });
                log::warn!("清理会话 {id} 失败：{e}");
            }
        }

        if let Some(c) = claim.as_deref_mut() {
            c.updated_at = Utc::now();
            c.lease_until = c.updated_at + chrono::TimeDelta::seconds(CLAIM_LEASE_SECS);
            c.processed_count += 1;
            c.freed_bytes += freed;
            if session_completed && failed_files == 0 {
                c.done_session_ids.push(id.clone());
                if delete {
                    c.deleted_sessions += 1;
                }
            }
            c.state =
                if c.done_session_ids.is_empty() { CleanupRunState::Unexecuted } else { CleanupRunState::Partial };
            let _ = save_claim(&core.paths, c);
            #[cfg(test)]
            if let Some(err) = test_faults::after_session_tick() {
                return Err(err);
            }
        }
    }

    if plan.log.is_some() {
        if !still_allowed() {
            result.skipped += 1;
            result.completed_all = false;
        } else if let Some(before) = plan.log {
            match old_log(&core.paths, before).and_then(|meta| {
                meta.map_or(Ok(0), |meta| remove_file(&core.paths.logs_dir().join(ROTATED_LOG), meta.len()))
            }) {
                Ok(bytes) => result.freed += bytes,
                Err(e) => {
                    result.failed += 1;
                    log::warn!("清理轮换日志失败：{e}");
                }
            }
        }
    }
    result.finished_at = Some(Utc::now());
    Ok(result)
}

fn checkpoint_base_safe_to_delete(path: &Path) -> bool {
    if path.extension().is_none_or(|ext| ext != "base") {
        return true;
    }
    let Some(checkpoints_dir) = path.parent() else { return false };
    let Ok((referenced, unreadable)) = crate::checkpoint::base_references(checkpoints_dir) else { return false };
    // 若基准新增了引用或目录里有读不懂的版本，一律不删基准。
    !unreadable && !referenced.contains(path)
}

/// 非整会话删除场景下，只读候选会话族自身的元数据确认归属未变，不扫描无关会话。
fn family_root_matches(sessions_dir: &Path, usage: &SessionUsage) -> bool {
    for cid in &usage.family {
        let meta_path = sessions_dir.join(format!("{cid}.meta.json"));
        match fs::read(&meta_path) {
            Ok(bytes) => {
                if let Ok(meta) = serde_json::from_slice::<djg_core::session::SessionMeta>(&bytes)
                    && meta.root_id() != usage.id
                {
                    return false;
                }
            }
            Err(_) => {
                // 子会话文件可能已被清理；根会话元数据必须在
                if cid == &usage.id {
                    return false;
                }
            }
        }
    }
    true
}

fn real_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::new(io::ErrorKind::InvalidData, "expected a real directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn old_log(paths: &AppPaths, before: SystemTime) -> io::Result<Option<fs::Metadata>> {
    let dir = paths.logs_dir();
    if !real_dir(&dir)? {
        return Ok(None);
    }
    match fs::symlink_metadata(dir.join(ROTATED_LOG)) {
        Ok(meta) if meta.is_file() && meta.modified().is_ok_and(|at| at < before) => Ok(Some(meta)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn remove_file(path: &Path, size: u64) -> io::Result<u64> {
    match fs::remove_file(path) {
        Ok(()) => Ok(size),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e),
    }
}

fn remove_candidate_file(path: &Path) -> io::Result<bool> {
    #[cfg(test)]
    if test_faults::should_fail_remove(path) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "injected remove failure"));
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn visit_files(
    dir: &Path,
    include_links: bool,
    mut visit: impl FnMut(PathBuf, &str, &fs::Metadata) -> io::Result<()>,
) -> io::Result<()> {
    if !real_dir(dir)? {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name) = name.to_str() {
            match entry.metadata() {
                Ok(meta) if meta.is_file() || (include_links && meta.file_type().is_symlink()) => {
                    visit(entry.path(), name, &meta)?
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

fn artifact_dirs(dir: &Path, family: &[String]) -> io::Result<Vec<PathBuf>> {
    if family.iter().any(|id| !valid_session_id(id)) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid session id"));
    }
    if !real_dir(dir)? {
        return Ok(Vec::new());
    }
    Ok(family.iter().map(|id| dir.join(format!("{id}.artifacts"))).collect())
}

fn old_file(meta: &fs::Metadata, cutoff: Option<Age>) -> bool {
    match cutoff {
        Some(Age::All) => true,
        Some(Age::Before(before)) => meta.modified().is_ok_and(|at| at < before),
        None => false,
    }
}

fn attachment_index(name: &str) -> Option<usize> {
    match classify(name, false) {
        Some(Kind::Screenshots) => Some(0),
        Some(Kind::Outputs) => Some(1),
        _ => None,
    }
}

pub(super) fn clean_attachments_immediate(dir: &Path, family: &[String], cutoffs: Cutoffs) -> io::Result<u64> {
    let mut freed = 0;
    for artifacts in artifact_dirs(dir, family)? {
        if cutoffs[..2].iter().any(Option::is_some) {
            visit_files(&artifacts, true, |path, name, meta| {
                if let Some(ix) = attachment_index(name)
                    && old_file(meta, cutoffs[ix])
                {
                    freed += remove_file(&path, meta.len())?;
                }
                Ok(())
            })?;
        }
        if let Some(age) = cutoffs[2]
            && real_dir(&artifacts)?
            && real_dir(&artifacts.join("checkpoints"))?
        {
            let before = match age {
                Age::All => None,
                Age::Before(before) => Some(before),
            };
            freed += crate::checkpoint::prune(&artifacts, before)?;
        }
    }
    Ok(freed)
}

/// 把 `recovered-*` 搬到 `<数据目录>/recovered/<会话>/` 的临时持有器；未 commit 就 drop 时原样搬回。
struct RecoveredHold {
    moved: Vec<(PathBuf, PathBuf)>,
    moved_bytes: u64,
    committed: bool,
}

impl RecoveredHold {
    fn move_out(paths: &AppPaths, session_id: &str, family: &[String]) -> io::Result<Self> {
        let dest_root = paths.preserved_recovered_dir().join(session_id);
        let mut hold = Self { moved: Vec::new(), moved_bytes: 0, committed: false };
        for cid in family {
            let artifacts = paths.sessions_dir().join(format!("{cid}.artifacts"));
            if !real_dir(&artifacts)? {
                continue;
            }
            for src in crate::checkpoint::recovered_paths(&artifacts)? {
                let Some(name) = src.file_name() else { continue };
                fs::create_dir_all(&dest_root)?;
                let mut dst = dest_root.join(name);
                let mut n = 1usize;
                while dst.exists() {
                    dst = dest_root.join(format!("{}.{}", name.to_string_lossy(), n));
                    n += 1;
                }
                let bytes = recovered_item_bytes(&src);
                move_path(&src, &dst)?;
                hold.moved_bytes += bytes;
                hold.moved.push((src, dst));
            }
        }
        Ok(hold)
    }

    fn destinations(&self) -> Vec<PathBuf> {
        self.moved.iter().map(|(_, dst)| dst.clone()).collect()
    }

    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for RecoveredHold {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (src, dst) in self.moved.iter().rev() {
            if !dst.exists() {
                continue;
            }
            if let Some(parent) = src.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if let Err(e) = move_path(dst, src) {
                log::error!("恢复文件 {} 搬回原位失败：{e}", dst.display());
            }
        }
    }
}

fn recovered_item_bytes(path: &Path) -> u64 {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::read_dir(path)
            .map(|entries| entries.filter_map(Result::ok).map(|e| recovered_item_bytes(&e.path())).sum())
            .unwrap_or(0),
        Ok(meta) => meta.len(),
        Err(_) => 0,
    }
}

fn move_path(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices || e.kind() == io::ErrorKind::PermissionDenied => {
            copy_item(src, dst)?;
            remove_item(src)
        }
        Err(e) => Err(e),
    }
}

fn copy_item(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_item(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

fn remove_item(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) }
}

#[cfg(test)]
pub(crate) mod test_faults {
    use super::PathBuf;
    use std::cell::RefCell;
    use std::path::Path;

    #[derive(Default, Clone)]
    pub(crate) struct FaultConfig {
        pub fail_claim_write: bool,
        pub fail_remove_paths: Vec<PathBuf>,
        pub interrupt_after_sessions: Option<usize>,
        pub completed_ticks: usize,
    }

    thread_local! {
        static FAULTS: RefCell<FaultConfig> = RefCell::new(FaultConfig::default());
    }

    pub(crate) struct FaultGuard;

    impl FaultGuard {
        pub(crate) fn set(config: FaultConfig) -> Self {
            FAULTS.with(|f| *f.borrow_mut() = config);
            Self
        }
    }

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS.with(|f| *f.borrow_mut() = FaultConfig::default());
        }
    }

    pub(crate) fn fail_claim_write() -> bool {
        FAULTS.with(|f| f.borrow().fail_claim_write)
    }

    pub(crate) fn should_fail_remove(path: &Path) -> bool {
        FAULTS.with(|f| f.borrow().fail_remove_paths.iter().any(|p| p.as_path() == path))
    }

    pub(crate) fn after_session_tick() -> Option<std::io::Error> {
        FAULTS.with(|f| {
            let mut cfg = f.borrow_mut();
            cfg.completed_ticks += 1;
            if cfg.interrupt_after_sessions.is_some_and(|limit| cfg.completed_ticks >= limit) {
                Some(std::io::Error::new(std::io::ErrorKind::Interrupted, "simulated process interruption"))
            } else {
                None
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_jsonl::JsonlStore;
    use djg_core::store::SessionStore;

    pub(crate) struct Fixture {
        pub core: crate::App,
        _runtime: tokio::runtime::Runtime,
    }

    impl Fixture {
        pub fn new() -> Self {
            let paths = AppPaths::at(std::env::temp_dir().join(djg_core::new_id()));
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            Self { core: crate::boot_at(paths, rt.handle().clone()), _runtime: rt }
        }

        pub fn store(&self) -> JsonlStore {
            JsonlStore::new(self.core.paths.sessions_dir()).unwrap()
        }

        pub fn archived(&self, id: &str, parent: Option<&str>) -> djg_core::SessionMeta {
            let archived = Utc::now() - chrono::TimeDelta::days(40);
            let mut data = serde_json::json!({
                "id": id, "title": id, "workspace": self.core.paths.home, "created_at": archived,
                "updated_at": archived, "archived_at": archived,
            });
            if let Some(parent) = parent {
                data["parent"] = serde_json::json!({
                    "session_id": parent, "root_session_id": parent, "call_id": "c", "depth": 1
                });
                data["archived_at"] = serde_json::Value::Null;
            }
            let meta = serde_json::from_value(data).unwrap();
            self.store().create(&meta).unwrap();
            meta
        }

        pub fn file(&self, relative: &str, days_old: u32) -> PathBuf {
            let path = self.core.paths.home.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let mut file = File::create(&path).unwrap();
            std::io::Write::write_all(&mut file, b"test contents").unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(u64::from(days_old) * DAY)).unwrap();
            path
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.core.harness.shutdown();
            fs::remove_dir_all(&self.core.paths.home).ok();
        }
    }

    #[test]
    fn 自动清理仅认领到期的一轮且只删除符合规则的归档会话族() {
        let rig = Fixture::new();
        let store = rig.store();
        let mut root = rig.archived("old-scheduled", None);
        root.schedule_task_id = Some("daily".into());
        store.save_meta(&root).unwrap();
        rig.archived("child", Some("old-scheduled"));
        let child_file = rig.file("sessions/child.artifacts/out.txt", 40);
        let backup = rig.file("sessions/old-scheduled.jsonl.bak.v1", 40);
        let project = rig.file("workspace/file.txt", 100);
        let mut pinned = rig.archived("pinned", None);
        pinned.schedule_task_id = Some("daily".into());
        pinned.pinned = true;
        store.save_meta(&pinned).unwrap();
        let mut active = rig.archived("active", None);
        active.archived_at = None;
        active.schedule_task_id = Some("daily".into());
        store.save_meta(&active).unwrap();
        let mut recent = rig.archived("recent", None);
        recent.archived_at = Some(Utc::now());
        recent.schedule_task_id = Some("daily".into());
        store.save_meta(&recent).unwrap();
        rig.archived("ordinary", None);
        let now = Utc::now();
        let none = HashSet::new();
        assert!(run_due(&rig.core, &none, now).unwrap().is_none());
        rig.core
            .config
            .update(|c| {
                c.storage.automatic = true;
                c.storage.archived_days = 30;
                c.storage.scheduled_only = true;
                c.storage.interval_days = 3;
            })
            .unwrap();
        let status = run_due(&rig.core, &none, now).unwrap().unwrap();
        assert_eq!(status.last_run.unwrap().deleted, 1);
        assert!(!child_file.exists() && !backup.exists());
        assert!(project.exists());
        for id in ["pinned", "active", "ordinary", "recent"] {
            assert!(store.meta(id).unwrap().is_some(), "{id}");
        }
        assert!(store.meta("old-scheduled").unwrap().is_none());
        assert!(store.meta("child").unwrap().is_none());
        assert_eq!(read_status(&rig.core.paths).unwrap().last_automatic, Some(now));
        assert!(run_due(&rig.core, &none, now + chrono::TimeDelta::days(2)).unwrap().is_none());
        assert!(run_due(&rig.core, &none, now + chrono::TimeDelta::days(3)).unwrap().is_some());
    }

    #[test]
    fn 执行时复核归档时间和跨进程写锁并跳过损坏的日志() {
        let rig = Fixture::new();
        let store = rig.store();
        for id in ["restored", "locked", "draft", "damaged", "old", "viewed"] {
            rig.archived(id, None);
        }
        let dir = rig.core.paths.sessions_dir();
        fs::write(dir.join("damaged.jsonl"), "malformed\n").unwrap();
        let mut protected = HashSet::from(["draft".into()]);
        let settings = CleanupSettings { archived_days: 30, checkpoint_days: 0, ..Default::default() };
        let plan = preview(&rig.core.paths, &settings, &protected, SystemTime::now()).unwrap();
        assert_eq!((plan.archived, plan.skipped), (5, 1));
        rig.core.harness.archive_session("restored", false).unwrap();
        rig.core.harness.archive_session("restored", true).unwrap();
        let other_writer = store.claim("locked").unwrap();
        let view = rig.core.harness.retain_session_view("viewed");
        let _cleanup_lock = cleanup_lock(&rig.core.paths).unwrap().unwrap();
        assert_eq!(run_manual(&rig.core, plan.clone(), &protected).unwrap_err().kind(), io::ErrorKind::WouldBlock,);
        drop(_cleanup_lock);
        protected.insert("old".into());
        let result = run_manual(&rig.core, plan, &protected).unwrap().last_run.unwrap();
        assert_eq!((result.deleted, result.skipped, result.failed), (0, 6, 0));
        assert!(store.meta("viewed").unwrap().is_some());
        drop(view);
        drop(other_writer);
        let plan = preview(&rig.core.paths, &settings, &protected, SystemTime::now()).unwrap();
        let result = run_manual(&rig.core, plan, &protected).unwrap().last_run.unwrap();
        assert_eq!((result.deleted, result.skipped, result.failed), (2, 3, 0));
        assert!(store.meta("locked").unwrap().is_none());
        assert!(store.meta("damaged").unwrap().is_some());
        assert!(store.meta("restored").unwrap().is_some());
    }

    #[test]
    fn 按类别和时间清理附件及轮换日志并保留工作文件() {
        let rig = Fixture::new();
        rig.archived("root", None);
        rig.archived("kid", Some("root"));
        let base = "sessions/root.artifacts";
        let old_shot = rig.file(&format!("{base}/old.png"), 31);
        let new_shot = rig.file(&format!("{base}/new.png"), 2);
        let old_output = rig.file("sessions/kid.artifacts/old.txt", 31);
        let checkpoint = rig.file(&format!("{base}/checkpoints/old.json"), 35);
        let recent_checkpoint = rig.file(&format!("{base}/checkpoints/new.json"), 2);
        let recovered = rig.file(&format!("{base}/recovered-id/file.txt"), 90);
        let rotated_log = rig.file("logs/dajieguo.log.1", 90);
        let live_log = rig.file("logs/dajieguo.log", 90);
        let audit = rig.file("audit/events.jsonl", 90);
        let settings = CleanupSettings { screenshot_days: 30, log_days: 30, ..Default::default() };
        let none = HashSet::new();
        let plan = preview(&rig.core.paths, &settings, &none, SystemTime::now()).unwrap();
        assert_eq!(plan.archived, 0);
        assert_eq!(plan.attachment_bytes, [13, 0, 13]);
        assert_eq!(plan.log_bytes, 13);
        let result = run_manual(&rig.core, plan, &none).unwrap().last_run.unwrap();
        assert_eq!((result.deleted, result.freed, result.failed), (0, 39, 0));
        for gone in [old_shot, checkpoint, rotated_log] {
            assert!(!gone.exists(), "{gone:?}");
        }
        for kept in [new_shot, old_output, recent_checkpoint, recovered, live_log, audit] {
            assert!(kept.exists(), "{kept:?}");
        }
        assert!(rig.store().meta("root").unwrap().is_some());
        assert!(rig.store().meta("kid").unwrap().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn 清理附件目录链接不会跨到工作区() {
        let rig = Fixture::new();
        rig.archived("root", None);
        let file = rig.file("workspace/example.txt", 100);
        let dir = rig.core.paths.sessions_dir();
        std::os::unix::fs::symlink(file.parent().unwrap(), dir.join("root.artifacts")).unwrap();
        assert!(super::super::clean(&dir, &["root".into()], &[Kind::Outputs]).is_err());
        assert!(file.exists());
    }

    #[test]
    fn 磁盘写满时认领落盘失败且不删除任何会话() {
        let rig = Fixture::new();
        rig.archived("victim", None);
        rig.core
            .config
            .update(|c| {
                c.storage.automatic = true;
                c.storage.archived_days = 30;
                c.storage.checkpoint_days = 0;
            })
            .unwrap();
        let _guard =
            test_faults::FaultGuard::set(test_faults::FaultConfig { fail_claim_write: true, ..Default::default() });
        let none = HashSet::new();
        let err = run_due(&rig.core, &none, Utc::now()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        drop(_guard);
        assert!(rig.store().meta("victim").unwrap().is_some());
        assert!(read_pending_claim(&rig.core.paths).unwrap().is_none());
        // 故障恢复后立刻可跑，不会被周期限制卡住
        assert!(run_due(&rig.core, &none, Utc::now()).unwrap().is_some());
        assert!(rig.store().meta("victim").unwrap().is_none());
    }

    #[test]
    fn 清理中途模拟进程中断后下一轮立即重试剩余项() {
        let rig = Fixture::new();
        for id in ["s1", "s2", "s3"] {
            rig.archived(id, None);
        }
        rig.core
            .config
            .update(|c| {
                c.storage.automatic = true;
                c.storage.archived_days = 30;
                c.storage.checkpoint_days = 0;
            })
            .unwrap();
        let now = Utc::now();
        let none = HashSet::new();
        {
            let _guard = test_faults::FaultGuard::set(test_faults::FaultConfig {
                interrupt_after_sessions: Some(1),
                ..Default::default()
            });
            let err = run_due(&rig.core, &none, now).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        }
        let remaining = ["s1", "s2", "s3"].into_iter().filter(|id| rig.store().meta(id).unwrap().is_some()).count();
        assert_eq!(remaining, 2, "one session cleaned before interruption");
        let claim = read_pending_claim(&rig.core.paths).unwrap().expect("partial claim persisted");
        assert_eq!(claim.state, CleanupRunState::Partial);
        assert_eq!(claim.done_session_ids.len(), 1);

        // 周期 far 未到，但因为有未完成认领立即重试并收尾
        let status = run_due(&rig.core, &none, now + chrono::TimeDelta::hours(1)).unwrap().unwrap();
        let last = status.last_run.unwrap();
        assert!(last.resumed_claim);
        assert_eq!(last.deleted, 2);
        for id in ["s1", "s2", "s3"] {
            assert!(rig.store().meta(id).unwrap().is_none(), "{id}");
        }
        assert!(read_pending_claim(&rig.core.paths).unwrap().is_none());
    }

    #[test]
    fn 删除失败记录为可重试并在恢复后自动补删() {
        let rig = Fixture::new();
        rig.archived("shots", None);
        let f1 = rig.file("sessions/shots.artifacts/a.png", 5);
        let f2 = rig.file("sessions/shots.artifacts/b.png", 5);
        let bad = f2.clone();
        {
            let _guard = test_faults::FaultGuard::set(test_faults::FaultConfig {
                fail_remove_paths: vec![bad],
                ..Default::default()
            });
            rig.core
                .config
                .update(|c| {
                    c.storage.automatic = true;
                    c.storage.archived_days = 0;
                    c.storage.screenshot_days = 1;
                    c.storage.checkpoint_days = 0;
                })
                .unwrap();
            let status = run_due(&rig.core, &HashSet::new(), Utc::now()).unwrap().unwrap();
            let run = status.last_run.unwrap();
            assert_eq!((run.deleted_files, run.failed_files), (1, 1));
            assert!(!f1.exists() && f2.exists());
        }
        let claim = read_pending_claim(&rig.core.paths).unwrap().expect("failed claim kept");
        assert_eq!(claim.state, CleanupRunState::Failed);
        assert!(claim.last_error.is_some() || !claim.done_session_ids.is_empty());
        // 下一轮（远未到周期）立即重试，补删之前失败的那个文件
        let status = run_due(&rig.core, &HashSet::new(), Utc::now() + chrono::TimeDelta::minutes(10)).unwrap().unwrap();
        assert!(status.last_run.unwrap().resumed_claim);
        assert!(!f2.exists());
        assert!(read_pending_claim(&rig.core.paths).unwrap().is_none());
    }
}

impl CleanupPlan {
    /// 从计划中排除指定会话（匹配顶层 id 或其家族成员 id 的计划项整体移除，
    /// 连同这些会话的整会话删除项与附件候选文件一起移除），返回移除的计划项数。
    /// 移除后重算归档、附件和恢复文件汇总字段；轮换日志清理不受会话排除影响。
    pub fn exclude_sessions(&mut self, excluded: &HashSet<String>) -> usize {
        if excluded.is_empty() {
            return 0;
        }
        let before = self.sessions.len();
        self.sessions.retain(|item| {
            !excluded.contains(&item.usage.id) && !item.usage.family.iter().any(|id| excluded.contains(id))
        });
        let removed = before - self.sessions.len();
        if removed == 0 {
            return 0;
        }
        self.archived = 0;
        self.archive_bytes = 0;
        self.attachment_bytes = [0; 3];
        self.recovered_files = 0;
        self.recovered_bytes = 0;
        for item in &self.sessions {
            match &item.action {
                Action::Delete { archived_only: true, .. } => {
                    self.archived += 1;
                    self.archive_bytes += item.usage.total();
                }
                Action::Delete { archived_only: false, .. } => {
                    self.archive_bytes += item.usage.total();
                }
                Action::Attachments { files: Some(files), .. } => {
                    for cand in files {
                        let ix = attachment_index_for_path(&cand.path).unwrap_or(2);
                        self.attachment_bytes[ix] += cand.size;
                    }
                }
                Action::Attachments { files: None, .. } => {}
            }
            if matches!(item.action, Action::Delete { .. }) {
                if item.usage.sessions_dir.as_os_str().is_empty() {
                    self.recovered_files += item.usage.recovered_count;
                    self.recovered_bytes += item.usage.recovered;
                } else {
                    let (count, bytes) = family_recovered_stats(&self.sessions_dir, &item.usage.family);
                    self.recovered_files += count;
                    self.recovered_bytes += bytes;
                }
            }
        }
        let present: HashSet<&str> = self.sessions.iter().map(|item| item.usage.id.as_str()).collect();
        self.never_auto_clean_manual.retain(|id| present.contains(id.as_str()));
        removed
    }
}
