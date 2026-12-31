//! 本机存储占用：按会话和类别统计，并清理能安全清理的附件。
//!
//! 会话记录（对话文字）只能通过删除会话清除；这里清理的是截图、完整工具输出和恢复版本，
//! 对话本身不变，只是之后看不到这些附件、恢复版本也用不了。用户自己恢复出来的新建文件
//! （`recovered-*`）、全局任务的工作目录和用户的项目都不在清理范围内。

use std::collections::HashMap;
use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use djg_core::session::SessionMeta;

use crate::paths::AppPaths;

mod cleanup;
pub use cleanup::*;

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
#[derive(Clone, Debug, Default)]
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
    /// 其他附件，例如用户恢复出来的新建文件。不会被清理。
    pub other: u64,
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

/// 统计整个数据目录。会读很多文件，放到后台线程里调用。
pub fn scan(paths: &AppPaths) -> Overview {
    Overview {
        sessions: scan_sessions(&paths.sessions_dir()).unwrap_or_default(),
        logs: dir_size(&paths.logs_dir()),
        network_logs: dir_size(&paths.network_dir()),
        audit_logs: dir_size(&paths.audit_dir()),
        workbench: dir_size(&paths.workbench_dir()),
    }
}

fn scan_sessions(dir: &Path) -> io::Result<Vec<SessionUsage>> {
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a real sessions directory"));
    }
    let entries = std::fs::read_dir(dir)?;
    let mut metas = HashMap::<String, SessionMeta>::new();
    let mut own = HashMap::<String, SessionUsage>::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Ok(kind) = entry.file_type() else { continue };
        if let Some(id) = name.strip_suffix(".artifacts") {
            let usage = own.entry(id.to_owned()).or_default();
            if kind.is_dir() {
                add_artifacts(usage, &entry.path());
            }
        } else if kind.is_file()
            && let Some(id) = name.strip_suffix(".meta.json").or_else(|| name.strip_suffix(".jsonl")).or_else(|| {
                let (id, suffix) = name.split_once(".jsonl.bak")?;
                (suffix.is_empty() || suffix.starts_with('.')).then_some(id)
            })
        {
            let usage = own.entry(id.to_owned()).or_default();
            usage.transcript += entry.metadata().map_or(0, |meta| meta.len());
            if name.ends_with(".meta.json")
                && let Some(meta) = std::fs::read(entry.path())
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<SessionMeta>(&bytes).ok())
                && meta.id == id
            {
                metas.insert(id.to_owned(), meta);
            }
        }
    }
    // 子 Agent 会话并进它的根会话；根会话的元数据读不出来时，它名下的内容单独列出，不静默丢掉
    let mut roots = HashMap::<String, SessionUsage>::new();
    for (id, usage) in own {
        let root = metas.get(&id).map_or_else(|| id.clone(), SessionMeta::root_id);
        let target = roots.entry(root.clone()).or_default();
        if target.id.is_empty() {
            target.id = root.clone();
            target.family.push(root.clone());
            if let Some(meta) = metas.get(&root) {
                target.title = meta.title.clone();
                target.archived = meta.is_archived();
                target.archived_at = meta.archived_at;
                target.pinned = meta.pinned;
                target.scheduled = meta.is_scheduled();
                target.pending = !meta.pending_inputs.is_empty() || meta.storage_needs_repair;
                target.updated_at = Some(meta.updated_at);
            }
        }
        if id != root {
            target.family.push(id);
        }
        target.transcript += usage.transcript;
        target.screenshots += usage.screenshots;
        target.outputs += usage.outputs;
        target.checkpoints += usage.checkpoints;
        target.other += usage.other;
    }
    let mut list: Vec<_> = roots.into_values().filter(|usage| usage.total() > 0).collect();
    list.sort_by(|a, b| b.total().cmp(&a.total()).then_with(|| a.id.cmp(&b.id)));
    Ok(list)
}

fn add_artifacts(usage: &mut SessionUsage, dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else { continue };
        if !kind.is_file() && !kind.is_dir() && !kind.is_symlink() {
            continue;
        }
        let size = if kind.is_dir() { dir_size(&entry.path()) } else { entry.metadata().map_or(0, |meta| meta.len()) };
        match classify(&name, kind.is_dir()) {
            Some(Kind::Screenshots) => usage.screenshots += size,
            Some(Kind::Outputs) => usage.outputs += size,
            Some(Kind::Checkpoints) => usage.checkpoints += size,
            None => usage.other += size,
        }
    }
}

/// 会话附件目录里的一项属于哪一类；认不出的不归任何一类，也就不会被清理。
fn classify(name: &str, is_dir: bool) -> Option<Kind> {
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
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return 0;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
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
/// 已经不在的文件算清理成功。某一项失败就停下并报错，已经删掉的不会恢复。
pub fn clean(sessions_dir: &Path, family: &[String], kinds: &[Kind]) -> io::Result<u64> {
    cleanup::clean_attachments(
        sessions_dir,
        family,
        [Kind::Screenshots, Kind::Outputs, Kind::Checkpoints]
            .map(|kind| kinds.contains(&kind).then_some(cleanup::Age::All)),
    )
}

/// 清理指定目录中早于 `before` 的恢复版本。调用方负责隔离正在写入的会话。
pub fn clean_old_checkpoints(sessions_dir: &Path, before: std::time::SystemTime) -> io::Result<u64> {
    if !std::fs::symlink_metadata(sessions_dir)?.is_dir() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a real sessions directory"));
    }
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(sessions_dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Some(id) = entry.file_name().to_str().and_then(|name| name.strip_suffix(".artifacts"))
            && crate::store_jsonl::valid_session_id(id)
        {
            ids.push(id.to_owned());
        }
    }
    cleanup::clean_attachments(sessions_dir, &ids, [None, None, Some(cleanup::Age::Before(before))])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![b'x'; bytes]).unwrap();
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
    fn sessions_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("root.meta.json"), meta("root", None, true)).unwrap();
        std::fs::write(dir.join("kid.meta.json"), meta("kid", Some("root"), false)).unwrap();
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
        let list = scan_sessions(&dir).unwrap();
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
        assert_eq!(root.transcript, 100 + 10 + root_meta_len(&dir));
        assert_eq!(root.total(), root.transcript + 1500 + 500 + 40 + 70);
        assert_eq!(root.reclaimable(), 2040);
        // 元数据读不出来的会话单独列出，占用不丢
        let lost = list.iter().find(|usage| usage.id == "lost").unwrap();
        assert_eq!(lost.transcript, 10);
        assert!(lost.title.is_empty());
        // 按占用从大到小
        assert_eq!(list[0].id, "root");
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn root_meta_len(dir: &Path) -> u64 {
        let size = |name: &str| std::fs::metadata(dir.join(name)).unwrap().len();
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
        let usage = scan_sessions(&dir).unwrap().into_iter().find(|usage| usage.id == "root").unwrap();
        assert_eq!((usage.screenshots, usage.outputs, usage.checkpoints, usage.other), (0, 0, 40, 70));
        // 清不存在的会话是空操作
        assert_eq!(clean(&dir, &["nothing".to_owned()], &[Kind::Checkpoints]).unwrap(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 整体统计包含日志和工作台数据库() {
        let home = std::env::temp_dir().join(djg_core::new_id());
        let paths = AppPaths::at(home.clone());
        write(&paths.logs_dir().join("dajieguo.log"), 123);
        write(&paths.workbench_dir().join("state.sqlite3"), 1000);
        write(&paths.workbench_dir().join("state.sqlite3-wal"), 24);
        std::fs::create_dir_all(paths.sessions_dir()).unwrap();
        write(&paths.sessions_dir().join("s.jsonl"), 7);
        let overview = scan(&paths);
        assert_eq!((overview.logs, overview.workbench), (123, 1024));
        assert_eq!(overview.sum(|usage| usage.transcript), 7);
        assert_eq!(overview.total(), 123 + 1024 + 7);
        std::fs::remove_dir_all(home).unwrap();
    }
}
