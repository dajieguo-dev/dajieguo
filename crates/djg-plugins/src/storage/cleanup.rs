//! 本机保留规则、清理预览与执行记录。界面在后台线程调用这里的磁盘操作。

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::{Kind, SessionUsage, classify, scan_sessions};
use crate::paths::AppPaths;
use crate::store_jsonl::valid_session_id;

const DAY: u64 = 24 * 60 * 60;
pub const MAX_DAYS: u32 = 3650;
const ROTATED_LOG: &str = "dajieguo.log.1";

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
        }
    }
}

impl CleanupSettings {
    pub fn has_rules(&self) -> bool {
        [self.archived_days, self.screenshot_days, self.output_days, self.checkpoint_days, self.log_days]
            .into_iter()
            .any(|days| (1..=MAX_DAYS).contains(&days))
    }

    pub fn interval(&self) -> chrono::TimeDelta {
        chrono::TimeDelta::days(self.interval_days.clamp(1, MAX_DAYS).into())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanupStatus {
    pub last_automatic: Option<DateTime<Utc>>,
    pub last_run: Option<CleanupResult>,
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
}

impl CleanupStatus {
    pub fn next_run(&self, settings: &CleanupSettings) -> Option<DateTime<Utc>> {
        self.last_automatic?.checked_add_signed(settings.interval())
    }
}

fn state_path(paths: &AppPaths) -> PathBuf {
    paths.home.join("storage-cleanup.json")
}

pub fn read_status(paths: &AppPaths) -> io::Result<CleanupStatus> {
    match fs::read(state_path(paths)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(CleanupStatus::default()),
        Err(e) => Err(e),
    }
}

fn save_status(paths: &AppPaths, status: &CleanupStatus) -> io::Result<()> {
    crate::atomic::write_private_atomic(&state_path(paths), &serde_json::to_vec(status).map_err(io::Error::other)?)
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

#[derive(Clone, Copy)]
pub(super) enum Age {
    All,
    Before(SystemTime),
}

type Cutoffs = [Option<Age>; 3];

#[derive(Clone, Default)]
pub struct CleanupPlan {
    sessions: Vec<SessionCleanup>,
    log: Option<SystemTime>,
    pub archived: usize,
    pub archive_bytes: u64,
    pub attachment_bytes: [u64; 3],
    pub log_bytes: u64,
    pub skipped: usize,
    pub failed: usize,
}

impl CleanupPlan {
    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty() && self.log.is_none()
    }

    pub fn archived_sessions(&self) -> impl Iterator<Item = &SessionUsage> {
        self.sessions
            .iter()
            .filter(|item| matches!(item.action, Action::Delete { archived_only: true }))
            .map(|item| &item.usage)
    }
}

#[derive(Clone)]
struct SessionCleanup {
    usage: SessionUsage,
    action: Action,
}

#[derive(Clone, Copy)]
enum Action {
    Delete { archived_only: bool },
    Attachments(Cutoffs),
}

fn cutoff(now: SystemTime, days: u32) -> Option<SystemTime> {
    (1..=MAX_DAYS).contains(&days).then(|| now.checked_sub(Duration::from_secs(u64::from(days) * DAY))).flatten()
}

fn old_archive(usage: &SessionUsage, before: SystemTime, scheduled_only: bool) -> bool {
    (!scheduled_only || usage.scheduled)
        && usage.archived_at.is_some_and(|at| SystemTime::from(at) < before)
        && usage.updated_at.is_some_and(|at| SystemTime::from(at) < before)
}

pub fn preview(
    paths: &AppPaths,
    settings: &CleanupSettings,
    protected: &HashSet<String>,
    now: SystemTime,
) -> io::Result<CleanupPlan> {
    let mut plan = CleanupPlan::default();
    let dir = paths.sessions_dir();
    if !real_dir(&dir)? {
        return Err(io::Error::new(io::ErrorKind::NotFound, "missing sessions directory"));
    }
    let archives = cutoff(now, settings.archived_days);
    let attachments = [settings.screenshot_days, settings.output_days, settings.checkpoint_days]
        .map(|days| cutoff(now, days).map(Age::Before));
    if archives.is_some() || attachments.iter().any(Option::is_some) {
        for usage in scan_sessions(&dir)? {
            let archive = archives.is_some_and(|before| old_archive(&usage, before, settings.scheduled_only));
            if archive && !usage.pinned && !usage.pending {
                if protected.contains(&usage.id) {
                    plan.skipped += 1;
                } else {
                    plan.archived += 1;
                    plan.archive_bytes += usage.total();
                    plan.sessions.push(SessionCleanup { usage, action: Action::Delete { archived_only: true } });
                }
                continue;
            }
            if usage.updated_at.is_none() || usage.pending || usage.reclaimable() == 0 {
                continue;
            }
            match attachment_sizes(&dir, &usage.family, attachments) {
                Ok(sizes) if sizes.iter().any(|size| *size > 0) => {
                    if protected.contains(&usage.id) {
                        plan.skipped += 1;
                        continue;
                    }
                    for (total, size) in plan.attachment_bytes.iter_mut().zip(sizes) {
                        *total += size;
                    }
                    plan.sessions.push(SessionCleanup { usage, action: Action::Attachments(attachments) });
                }
                Ok(_) => {}
                Err(e) => {
                    log::warn!("无法预览会话 {} 的附件清理：{e}", usage.id);
                    plan.failed += 1;
                }
            }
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

pub fn session_attachments(usage: SessionUsage, kinds: &[Kind]) -> CleanupPlan {
    let cutoffs =
        [Kind::Screenshots, Kind::Outputs, Kind::Checkpoints].map(|kind| kinds.contains(&kind).then_some(Age::All));
    CleanupPlan {
        sessions: vec![SessionCleanup { usage, action: Action::Attachments(cutoffs) }],
        ..CleanupPlan::default()
    }
}

pub fn session_deletion(usage: SessionUsage) -> CleanupPlan {
    CleanupPlan {
        sessions: vec![SessionCleanup { usage, action: Action::Delete { archived_only: false } }],
        ..CleanupPlan::default()
    }
}

pub fn run_manual(core: &crate::App, plan: CleanupPlan, protected: &HashSet<String>) -> io::Result<CleanupStatus> {
    let Some(_lock) = cleanup_lock(&core.paths)? else {
        return Err(io::ErrorKind::WouldBlock.into());
    };
    let mut status = read_status(&core.paths)?;
    status.last_run = Some(execute(core, plan, protected, false, || true)?);
    save_status(&core.paths, &status)?;
    Ok(status)
}

/// 程序恢复运行后补做一次。同一数据目录只由一个桌面进程认领当次自动清理。
pub fn run_due(
    core: &crate::App,
    protected: &HashSet<String>,
    now: DateTime<Utc>,
) -> io::Result<Option<CleanupStatus>> {
    let settings = core.config.get().storage.clone();
    if !settings.automatic || !settings.has_rules() || core.config.last_error().is_some() {
        return Ok(None);
    }
    let Some(_lock) = cleanup_lock(&core.paths)? else { return Ok(None) };
    let mut status = read_status(&core.paths)?;
    if status.next_run(&settings).is_some_and(|next| next > now) {
        return Ok(None);
    }
    let plan = preview(&core.paths, &settings, protected, now.into())?;
    let still_enabled = || core.config.get().storage == settings && core.config.last_error().is_none();
    if !still_enabled() {
        return Ok(None);
    }
    // 先记下认领时间，进程中途退出后也不会在重启时立刻重复执行当期规则。
    status.last_automatic = Some(now);
    save_status(&core.paths, &status)?;
    status.last_run = Some(execute(core, plan, protected, true, still_enabled)?);
    save_status(&core.paths, &status)?;
    Ok(Some(status))
}

fn execute(
    core: &crate::App,
    plan: CleanupPlan,
    protected: &HashSet<String>,
    automatic: bool,
    still_allowed: impl Fn() -> bool,
) -> io::Result<CleanupResult> {
    let dir = core.paths.sessions_dir();
    if !real_dir(&dir)? {
        return Err(io::Error::new(io::ErrorKind::NotFound, "missing sessions directory"));
    }
    let mut result = CleanupResult { automatic, skipped: plan.skipped, failed: plan.failed, ..Default::default() };
    core.harness.release_idle_sessions();
    // 一次重读整批的会话族。预览后新增或消失的子任务交给下次重新预览，避免使用过期的删除范围。
    let current: std::collections::HashMap<_, _> = scan_sessions(&dir)?
        .into_iter()
        .map(|mut usage| {
            usage.family.sort_unstable();
            (usage.id.clone(), usage)
        })
        .collect();
    for SessionCleanup { mut usage, action } in plan.sessions {
        usage.family.sort_unstable();
        let id = &usage.id;
        if !still_allowed() || protected.contains(id) || current.get(id).is_none_or(|now| now.family != usage.family) {
            result.skipped += 1;
            continue;
        }
        let children: Vec<_> = usage.family.iter().filter(|cid| *cid != id).cloned().collect();
        let delete = matches!(action, Action::Delete { .. });
        let mut freed = 0;
        let eligible = |meta: &djg_core::SessionMeta| {
            still_allowed()
                && !meta.storage_needs_repair
                && meta.pending_inputs.is_empty()
                && match action {
                    Action::Delete { archived_only: true } => {
                        !meta.pinned
                            && meta.archived_at == usage.archived_at
                            && meta.is_scheduled() == usage.scheduled
                            && Some(meta.updated_at) == usage.updated_at
                    }
                    Action::Delete { archived_only: false } => Some(meta.updated_at) == usage.updated_at,
                    Action::Attachments(_) => true,
                }
        };
        match core.harness.maintain_idle_session(id, &children, eligible, delete, || {
            if let Action::Attachments(cutoffs) = action {
                freed = clean_attachments(&dir, &usage.family, cutoffs)?;
            }
            Ok(())
        }) {
            Ok(true) => {
                if delete {
                    result.deleted += 1;
                    result.deleted_ids.push(id.clone());
                    freed = current[id].total();
                    if let Err(e) = core.workbench.purge_notifications_of_session(id) {
                        log::warn!("清理会话 {id} 的提醒失败：{e}");
                    }
                }
                result.freed += freed;
            }
            Ok(false) => result.skipped += 1,
            Err(e) => {
                result.failed += 1;
                log::warn!("清理会话 {id} 失败：{e}");
            }
        }
    }
    if let Some(before) = plan.log {
        if !still_allowed() {
            result.skipped += 1;
        } else {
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
            // DirEntry::metadata 只检查链接本身。清理时也只会 unlink 链接。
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

fn attachment_sizes(dir: &Path, family: &[String], cutoffs: Cutoffs) -> io::Result<[u64; 3]> {
    let mut sizes = [0; 3];
    for artifacts in artifact_dirs(dir, family)? {
        if cutoffs[..2].iter().any(Option::is_some) {
            visit_files(&artifacts, true, |_, name, meta| {
                if let Some(ix) = attachment_index(name)
                    && old_file(meta, cutoffs[ix])
                {
                    sizes[ix] += meta.len();
                }
                Ok(())
            })?;
        }
        if cutoffs[2].is_some() && real_dir(&artifacts)? {
            visit_files(&artifacts.join("checkpoints"), false, |_, name, meta| {
                if (name.ends_with(".json") || name.ends_with(".base")) && old_file(meta, cutoffs[2]) {
                    sizes[2] += meta.len();
                }
                Ok(())
            })?;
        }
    }
    Ok(sizes)
}

pub(super) fn clean_attachments(dir: &Path, family: &[String], cutoffs: Cutoffs) -> io::Result<u64> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store_jsonl::JsonlStore;
    use djg_core::store::SessionStore;

    struct Fixture {
        core: crate::App,
        _runtime: tokio::runtime::Runtime,
    }

    impl Fixture {
        fn new() -> Self {
            let paths = AppPaths::at(std::env::temp_dir().join(djg_core::new_id()));
            let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            Self { core: crate::boot_at(paths, rt.handle().clone()), _runtime: rt }
        }

        fn store(&self) -> JsonlStore {
            JsonlStore::new(self.core.paths.sessions_dir()).unwrap()
        }

        fn archived(&self, id: &str, parent: Option<&str>) -> djg_core::SessionMeta {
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

        fn file(&self, relative: &str, days_old: u32) -> PathBuf {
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
}
