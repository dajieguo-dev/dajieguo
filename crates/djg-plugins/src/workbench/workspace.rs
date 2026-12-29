//! 工作区由稳定 ID 标识。独立工作区用应用自建目录承载会话，旧工作区继续使用原项目。
use std::io::Read;
use std::path::{Path, PathBuf};

use djg_core::workspace::{WorkspaceLayout, WorkspaceSource};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::project::{canonical, fs_identity};
use super::{Workbench, create_private_dir, db};
use crate::sandbox::{path_starts_with, sensitive_paths};

const MAX_LINKS: usize = 32;
const NOTES_LIMIT: usize = 16 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LinkedFolder {
    pub path: PathBuf,
    identity: Option<(i64, i64)>,
}

impl LinkedFolder {
    /// 不跟随被替换的目录和符号链接。失效的关联保留在编辑器里，方便用户移除。
    pub fn available(&self) -> bool {
        self.path.is_dir() && canonical(&self.path) == self.path && fs_identity(&self.path) == self.identity
    }
}

#[derive(Clone, Debug)]
pub struct Workspace {
    pub id: String,
    pub primary: PathBuf,
    pub enabled: bool,
    pub independent: bool,
    pub name: String,
    pub folders: Vec<LinkedFolder>,
    revision: i64,
}

#[derive(Clone, Debug)]
pub struct WorkspaceEntry {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    pub enabled: bool,
    pub independent: bool,
    pub folders: Vec<PathBuf>,
}

impl Workspace {
    pub fn add(&mut self, path: &Path) -> Result<(), String> {
        let path = canonical(path);
        if !path.is_absolute() || !path.is_dir() || path.to_str().is_none() {
            return Err(::djg_l10n::t!("无法关联目录：{}", path.display()));
        }
        if self.folders.len() >= MAX_LINKS {
            return Err(::djg_l10n::t!("最多关联 {} 个目录。", MAX_LINKS));
        }
        if std::iter::once(&self.primary)
            .chain(self.folders.iter().map(|f| &f.path))
            .any(|other| path.starts_with(other) || other.starts_with(&path))
        {
            return Err(::djg_l10n::t!("目录已存在或相互嵌套：{}", path.display()));
        }
        self.folders.push(LinkedFolder { identity: fs_identity(&path), path });
        self.enabled = true;
        Ok(())
    }
}

fn workspace_missing() -> String {
    ::djg_l10n::t!("找不到这个工作区。").into()
}

fn changed() -> String {
    ::djg_l10n::t!("工作区或记忆已在其他地方更改，请重新打开后再保存。").into()
}

fn io_error(e: std::io::Error) -> String {
    ::djg_l10n::t!("无法读写工作区记忆：{}", e)
}

fn check_size(size: usize) -> Result<(), String> {
    if size > NOTES_LIMIT {
        return Err(::djg_l10n::t!("workspace.md 超过 16 KiB，请精简后再使用。").into());
    }
    Ok(())
}

impl Workbench {
    fn data_home(&self) -> Result<&Path, String> {
        self.path()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .ok_or_else(|| ::djg_l10n::t!("工作区需要本机数据目录。").to_string())
    }

    /// 开始创建时只分配 ID。取消弹窗不会留下目录或数据库记录。
    pub fn new_workspace(&self) -> Result<Workspace, String> {
        let id = uuid::Uuid::now_v7().to_string();
        let primary = self.managed_workspace_path(&id)?;
        Ok(Workspace {
            id,
            primary,
            enabled: true,
            independent: true,
            name: String::new(),
            folders: vec![],
            revision: 0,
        })
    }

    pub(super) fn managed_workspace_path(&self, id: &str) -> Result<PathBuf, String> {
        let uuid = uuid::Uuid::parse_str(id).map_err(|_| workspace_missing())?;
        Ok(canonical(self.data_home()?).join("workspace-dirs").join(uuid.to_string()))
    }

    pub fn workspaces(&self) -> Result<Vec<WorkspaceEntry>, String> {
        self.read(|conn| {
            conn.prepare(
                "SELECT w.project_id, p.path, w.name, w.enabled, w.independent, w.folders FROM workspaces w
                 JOIN projects p USING(project_id) ORDER BY w.enabled DESC, w.name COLLATE NOCASE, w.project_id",
            )?
            .query_map([], |row| {
                let folders_json: String = row.get(5)?;
                let folders = serde_json::from_str::<Vec<LinkedFolder>>(&folders_json)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|f| f.path)
                    .collect();
                Ok(WorkspaceEntry {
                    id: row.get(0)?,
                    path: PathBuf::from(row.get::<_, String>(1)?),
                    name: row.get(2)?,
                    enabled: row.get(3)?,
                    independent: row.get(4)?,
                    folders,
                })
            })?
            .collect()
        })
    }

    pub fn workspace_by_id(&self, id: &str) -> Result<Workspace, String> {
        let project = self.project(id)?.ok_or_else(workspace_missing)?;
        let ws = self.read_workspace(id.to_owned(), project.path)?;
        if ws.revision == 0 {
            return Err(workspace_missing());
        }
        Ok(ws)
    }

    pub fn workspace(&self, primary: &Path) -> Result<Workspace, String> {
        let primary = canonical(primary);
        let id = self.project_for(&primary)?;
        self.read_workspace(id, primary)
    }

    fn read_workspace(&self, id: String, primary: PathBuf) -> Result<Workspace, String> {
        let row = self.read(|conn| {
            conn.query_row(
                "SELECT name, enabled, folders, revision, independent FROM workspaces WHERE project_id = ?1",
                [&id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .optional()
        })?;
        let (name, enabled, folders, revision, independent) = match row {
            Some((name, enabled, json, revision, independent)) => {
                (name, enabled, serde_json::from_str(&json).map_err(|e| e.to_string())?, revision, independent)
            }
            None => (primary.file_name().unwrap_or_default().to_string_lossy().into_owned(), false, vec![], 0, false),
        };
        Ok(Workspace { id, primary, enabled, name, folders, revision, independent })
    }

    pub fn workspace_file(&self, id: &str) -> Result<PathBuf, String> {
        let uuid = uuid::Uuid::parse_str(id).map_err(|_| ::djg_l10n::t!("没有找到这个项目。").to_string())?;
        let base = self.data_home()?.join("workspaces");
        let dir = base.join(uuid.to_string());
        let path = dir.join("workspace.md");
        for item in [&base, &dir, &path] {
            match item.symlink_metadata() {
                Ok(meta) if (item == &path && meta.is_file()) || (item != &path && meta.is_dir()) => {}
                Ok(_) => return Err(::djg_l10n::t!("工作区记忆路径无效，不能使用符号链接。").into()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(io_error(e)),
            }
        }
        Ok(path)
    }

    fn allowed_folder(&self, path: &Path) -> Result<bool, String> {
        let home = crate::sandbox::canonical_lossy(self.data_home()?);
        let path = &crate::sandbox::canonical_lossy(path);
        Ok(path.is_absolute()
            && path.parent().is_some()
            && !path_starts_with(path, &home)
            && !path_starts_with(&home, path)
            && !sensitive_paths(&home).iter().any(|s| path_starts_with(path, s) || path_starts_with(s, path)))
    }

    /// 调用方持有工作台写锁，外部编辑器可能不遵守这把锁，写前再比一次正文。
    pub(super) fn write_workspace_notes(&self, id: &str, before: &str, after: &str) -> Result<(), String> {
        check_size(after.len())?;
        djg_core::workspace::validate_notes(after)?;
        let path = self.workspace_file(id)?;
        if self.notes(id)? != before {
            return Err(changed());
        }
        crate::atomic::write_private_atomic(&path, after.as_bytes()).map_err(io_error)
    }

    /// 单独保存工作区的 `workspace.md` 记忆，核对工作区存在、编辑前正文与安全限制。
    pub fn save_workspace_notes(&self, id: &str, before: &str, after: &str) -> Result<(), String> {
        check_size(after.len())?;
        djg_core::workspace::validate_notes(after)?;
        let _ = self.workspace_by_id(id)?;
        self.write(|tx| {
            let exists: Option<i64> = tx
                .query_row("SELECT revision FROM workspaces WHERE project_id=?1", [id], |r| r.get(0))
                .optional()
                .map_err(db)?;
            if exists.unwrap_or(0) == 0 {
                return Err(workspace_missing());
            }
            let path = self.workspace_file(id)?;
            let dir = path.parent().expect("workspace file has parent");
            create_private_dir(dir).map_err(io_error)?;
            self.write_workspace_notes(id, before, after)?;
            super::context::bump_context_rev(tx)?;
            Ok(())
        })
    }

    /// 删除独立工作区及其 `workspace.md` 和内部工作目录，绝不触碰任何用户关联目录。
    pub fn delete_workspace(&self, id: &str) -> Result<PathBuf, String> {
        let ws = self.workspace_by_id(id)?;
        if !ws.independent {
            return Err(::djg_l10n::t!("项目工作区不支持删除，请改为停用或归档。").into());
        }
        let managed = self.managed_workspace_path(&ws.id)?;
        let notes_file = self.workspace_file(&ws.id)?;
        let notes_dir = notes_file.parent().expect("workspace file has parent").to_path_buf();
        self.write(|tx| {
            tx.execute("DELETE FROM projects WHERE project_id = ?1", [&ws.id]).map_err(db)?;
            super::context::bump_context_rev(tx)?;
            Ok(())
        })?;
        // 仅清理应用自己管理且不是符号链接的目录。
        if let Ok(meta) = notes_dir.symlink_metadata()
            && meta.is_dir()
        {
            let _ = std::fs::remove_dir_all(&notes_dir);
        }
        if ws.primary == managed
            && let Ok(meta) = ws.primary.symlink_metadata()
            && meta.is_dir()
            && canonical(&ws.primary) == managed
        {
            let _ = std::fs::remove_dir_all(&ws.primary);
        }
        Ok(ws.primary)
    }

    /// 使用同一个写锁核对配置版本和编辑前正文。停用保留正文和关联，损坏的笔记也不能阻止撤销授权。
    pub fn save_workspace(&self, ws: &Workspace, notes: Option<(&str, &str)>) -> Result<(), String> {
        if ws.independent {
            if ws.primary != self.managed_workspace_path(&ws.id)?
                || (ws.enabled && canonical(&ws.primary) != ws.primary)
            {
                return Err(changed());
            }
        } else if self.project_for(&ws.primary)? != ws.id {
            return Err(changed());
        }
        if (ws.enabled || ws.independent)
            && (ws.name.trim().is_empty() || ws.name.chars().count() > 80 || ws.name.contains(char::is_control))
        {
            return Err(::djg_l10n::t!("请填写 1 到 80 个字符的工作区名称。").into());
        }
        if ws.enabled {
            if !ws.independent && (!ws.primary.is_dir() || !self.allowed_folder(&ws.primary)?) {
                return Err(::djg_l10n::t!("不能把数据目录、受保护位置或其父目录设为工作区：{}", ws.primary.display()));
            }
            for folder in &ws.folders {
                if !self.allowed_folder(&folder.path)? {
                    return Err(::djg_l10n::t!(
                        "不能把数据目录、受保护位置或其父目录设为工作区：{}",
                        folder.path.display()
                    ));
                }
            }
        }
        if let Some((_, after)) = notes {
            check_size(after.len())?;
            djg_core::workspace::validate_notes(after)?;
        }
        let json = serde_json::to_string(&ws.folders).map_err(|e| e.to_string())?;
        const SAVE: &str = "INSERT INTO workspaces(project_id, name, enabled, folders, revision, independent)
            VALUES (?1, ?2, ?3, ?4, 1, ?5)
            ON CONFLICT(project_id) DO UPDATE SET name=excluded.name, enabled=excluded.enabled,
            folders=excluded.folders, revision=revision+1";
        self.write(|tx| {
            let current: Option<i64> = tx
                .query_row("SELECT revision FROM workspaces WHERE project_id=?1", [&ws.id], |r| r.get(0))
                .optional()
                .map_err(db)?;
            if current.unwrap_or(0) != ws.revision {
                return Err(changed());
            }
            if ws.independent && ws.enabled {
                create_private_dir(&ws.primary).map_err(io_error)?;
                if canonical(&ws.primary) != ws.primary {
                    return Err(changed());
                }
                if current.is_none() {
                    let ident = fs_identity(&ws.primary);
                    tx.execute(
                        "INSERT INTO projects(project_id, path, name, fs_dev, fs_ino, created_at, last_seen_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                        params![
                            ws.id,
                            ws.primary.to_string_lossy(),
                            ws.name.trim(),
                            ident.map(|v| v.0),
                            ident.map(|v| v.1),
                            super::now_ms()
                        ],
                    )
                    .map_err(db)?;
                }
            }
            if ws.independent {
                tx.execute("UPDATE projects SET name=?2 WHERE project_id=?1", params![ws.id, ws.name.trim()])
                    .map_err(db)?;
            }
            tx.execute(SAVE, params![ws.id, ws.name.trim(), ws.enabled, json, ws.independent]).map_err(db)?;
            super::context::bump_context_rev(tx)?;
            if ws.enabled || notes.is_some() {
                let path = self.workspace_file(&ws.id)?;
                let dir = path.parent().expect("workspace file has parent");
                create_private_dir(dir).map_err(io_error)?;
                if let Some((before, after)) = notes {
                    self.write_workspace_notes(&ws.id, before, after)?;
                } else if !path.try_exists().map_err(io_error)? {
                    let file = std::fs::File::create_new(&path).map_err(io_error)?;
                    drop(file);
                    super::restrict_permissions(&path);
                }
            }
            Ok(())
        })
    }
}

impl WorkspaceSource for Workbench {
    fn layout(&self, primary: &Path) -> Result<Option<WorkspaceLayout>, String> {
        let ws = self.workspace(primary)?;
        if !ws.enabled
            || !ws.primary.is_dir()
            || if ws.independent {
                ws.primary != self.managed_workspace_path(&ws.id)?
            } else {
                !self.allowed_folder(&ws.primary)?
            }
        {
            return Ok(None);
        }
        let mut linked = Vec::new();
        for folder in ws.folders {
            if folder.available()
                && self.allowed_folder(&folder.path)?
                && !ws.primary.starts_with(&folder.path)
                && !folder.path.starts_with(&ws.primary)
            {
                linked.push(folder.path);
            }
        }
        Ok(Some(WorkspaceLayout { id: ws.id, name: ws.name, independent: ws.independent, linked }))
    }

    fn notes(&self, id: &str) -> Result<String, String> {
        let path = self.workspace_file(id)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match opts.open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
            Err(e) => return Err(io_error(e)),
        };
        let meta = file.metadata().map_err(io_error)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() != 1 {
                return Err(::djg_l10n::t!("工作区记忆不能使用硬链接。").into());
            }
        }
        check_size(meta.len() as usize)?;
        let mut body = String::new();
        file.take(NOTES_LIMIT as u64 + 1).read_to_string(&mut body).map_err(io_error)?;
        check_size(body.len())?;
        Ok(body)
    }
}
