//! 项目身份：目录路径只是当前的位置，`project_id` 才是身份。
//! 同一个目录经由符号链接、大小写不同的路径打开，得到同一个项目；
//! 目录被改名或移动（Unix 上按设备号加 inode 识别）后沿用原来的项目。

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, params};

use super::{Workbench, db, now_ms};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    /// 目录现在还在不在。
    pub present: bool,
}

/// 目录已经不在了：把还存在的最深一级祖先规范化，再接上剩下的部分，
/// 这样丢失目录的路径和它还在时登记的路径写法一致（例如 macOS 的 `/var` 与 `/private/var`）。
fn canonical_missing(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            rest.push(name.to_owned());
        }
        if let Ok(mut real) = std::fs::canonicalize(parent) {
            real.extend(rest.iter().rev());
            return real;
        }
        cur = parent;
    }
    path.to_path_buf()
}

/// 规范化路径：解析符号链接与大小写；Windows 上去掉 `\\?\` 前缀。
pub fn canonical(path: &Path) -> PathBuf {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| canonical_missing(path));
    #[cfg(windows)]
    {
        let text = resolved.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    resolved
}

pub(super) fn fs_identity(path: &Path) -> Option<(i64, i64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).ok()?;
        meta.is_dir().then(|| (meta.dev() as i64, meta.ino() as i64))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

impl Workbench {
    /// 取得（必要时登记）路径对应的项目。
    pub fn project_for(&self, path: &Path) -> Result<String, String> {
        // 应用自建目录的身份来自 UUID；成员目录和普通项目仍按原有规则识别。
        if let Some(id) = path.file_name().and_then(|name| name.to_str())
            && self.managed_workspace_path(id).is_ok_and(|dir| canonical(path) == dir)
            && self.read(|conn| {
                conn.query_row("SELECT independent FROM workspaces WHERE project_id=?1", [id], |row| {
                    row.get::<_, bool>(0)
                })
                .optional()
            })? == Some(true)
        {
            return Ok(id.to_owned());
        }
        let canonical = canonical(path);
        let key = canonical.to_string_lossy().into_owned();
        let ident = fs_identity(&canonical);
        let exists = canonical.is_dir();
        // 先用只读连接核对实际目录。跨进程重新绑定后，下一次查询也会看到新身份。
        let lookup = |conn: &rusqlite::Connection, table: &str| -> rusqlite::Result<_> {
            conn.query_row(&format!("SELECT project_id, fs_dev, fs_ino FROM {table} WHERE path = ?1"), [&key], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?.zip(row.get::<_, Option<i64>>(2)?)))
            })
            .optional()
        };
        let same = |stored| if cfg!(unix) { !exists || stored == ident } else { true };
        let lookup_project = |conn: &rusqlite::Connection| -> rusqlite::Result<_> {
            if let Some((id, stored)) = lookup(conn, "projects")? {
                return Ok(same(stored).then_some(id));
            }
            if let Some((id, stored)) = lookup(conn, "project_aliases")?
                && same(stored)
            {
                return Ok(Some(id));
            }
            Ok(None)
        };
        if let Some(id) = self.read(lookup_project)? {
            return Ok(id);
        }
        let now = now_ms();
        self.write(|tx| {
            if let Some(id) = lookup_project(tx).map_err(db)? {
                return Ok(id);
            }
            // 旧版独立目录没有存 inode，通过 Git 管理目录与所有权标记恢复别名。
            if exists && let Some((id, None)) = lookup(tx, "project_aliases").map_err(db)? {
                let legacy: Vec<(String, String, String, String)> = tx.prepare(
                    "SELECT path, subdir, admin_dir, owner_marker FROM worktrees WHERE project_id = ?1 AND state <> 'removed'",
                ).map_err(db)?.query_map([&id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                }).map_err(db)?.collect::<Result<_, _>>().map_err(db)?;
                for (root, subdir, admin, owner) in legacy {
                    let root = Path::new(&root);
                    let admin = Path::new(&admin);
                    if canonical == self::canonical(&root.join(subdir))
                        && std::fs::read_to_string(admin.join("djg-owner")).is_ok_and(|marker| marker.trim() == owner)
                        && std::fs::read_to_string(root.join(".git")).is_ok_and(|link| {
                            link.trim().strip_prefix("gitdir: ").is_some_and(|dir| self::canonical(&root.join(dir)) == admin)
                        })
                    {
                        tx.execute("UPDATE project_aliases SET fs_dev = ?2, fs_ino = ?3 WHERE path = ?1",
                            params![key, ident.map(|v| v.0), ident.map(|v| v.1)]).map_err(db)?;
                        return Ok(id);
                    }
                }
            }
            if let Some((id, None)) = lookup(tx, "projects").map_err(db)? {
                // 目录原先未出现过，第一次取得身份时把它绑定下来。
                tx.execute("UPDATE projects SET fs_dev = ?2, fs_ino = ?3 WHERE project_id = ?1",
                    params![id, ident.map(|v| v.0), ident.map(|v| v.1)]).map_err(db)?;
                return Ok(id);
            }
            if let Some((id, Some(_))) = lookup(tx, "projects").map_err(db)? {
                // 原路径现在属于别的目录。保留原身份及数据，以便按 inode 找回或手动重新绑定。
                tx.execute("UPDATE projects SET path = ?2 WHERE project_id = ?1",
                    params![id, format!("dajieguo:missing:{id}")]).map_err(db)?;
            }
            tx.execute("DELETE FROM project_aliases WHERE path = ?1", [&key]).map_err(db)?;
            if let Some((dev, ino)) = ident {
                let moved: Option<(String, String)> = tx
                    .query_row(
                        "SELECT project_id, path FROM projects WHERE fs_dev = ?1 AND fs_ino = ?2 AND project_id NOT IN (SELECT project_id FROM workspaces WHERE independent=1)",
                        params![dev, ino],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(db)?;
                // 旧路径已经不是同一个目录了（被改名、移动）才认作同一个项目。
                if let Some((id, _)) = moved.filter(|(_, old)| fs_identity(Path::new(old)) != Some((dev, ino))) {
                    tx.execute(
                        "UPDATE projects SET path = ?2, name = ?3, last_seen_at = ?4 WHERE project_id = ?1",
                        params![id, key, display_name(&canonical), now],
                    )
                    .map_err(db)?;
                    return Ok(id);
                }
            }
            let id = uuid::Uuid::now_v7().to_string();
            tx.execute(
                "INSERT INTO projects (project_id, path, fs_dev, fs_ino, name, created_at, last_seen_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                params![id, key, ident.map(|i| i.0), ident.map(|i| i.1), display_name(&canonical), now],
            )
            .map_err(db)?;
            Ok(id)
        })
    }

    /// 已登记的全部项目。
    pub fn projects(&self) -> Result<Vec<Project>, String> {
        self.read(|conn| {
            let mut stmt = conn.prepare("SELECT project_id, path, name FROM projects ORDER BY last_seen_at DESC")?;
            stmt.query_map([], |row| {
                let path = PathBuf::from(row.get::<_, String>(1)?);
                Ok(Project { id: row.get(0)?, present: path.is_dir(), path, name: row.get(2)? })
            })?
            .collect()
        })
    }

    pub fn project(&self, id: &str) -> Result<Option<Project>, String> {
        self.read(|conn| {
            conn.query_row("SELECT project_id, path, name FROM projects WHERE project_id = ?1", [id], |row| {
                let path = PathBuf::from(row.get::<_, String>(1)?);
                Ok(Project { id: row.get(0)?, present: path.is_dir(), path, name: row.get(2)? })
            })
            .optional()
        })
    }

    /// 目录丢了之后，用户指定新的位置：项目身份、历史和费用都沿用。目标目录已属于别的项目就拒绝。
    pub fn rebind_project(&self, id: &str, new_path: &Path) -> Result<(), String> {
        let canonical = canonical(new_path);
        if !canonical.is_dir() {
            return Err(::djg_l10n::t!("这个位置不是文件夹。").into());
        }
        let key = canonical.to_string_lossy().into_owned();
        let ident = fs_identity(&canonical);
        self.write(|tx| {
            let managed: bool = tx
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM workspaces WHERE independent=1 AND project_id=?1)",
                    [id],
                    |row| row.get(0),
                )
                .map_err(db)?;
            if managed {
                return Err(::djg_l10n::t!("独立工作区由应用管理，请在工作区设置中修改关联目录。").into());
            }
            let old: Option<String> = tx
                .query_row("SELECT path FROM projects WHERE project_id = ?1", [id], |r| r.get(0))
                .optional()
                .map_err(db)?;
            let Some(old) = old else { return Err(::djg_l10n::t!("没有找到这个项目。").into()) };
            let other: Option<String> = tx
                .query_row(
                    "SELECT project_id FROM projects WHERE path = ?1 AND project_id <> ?2 \
                     UNION SELECT project_id FROM project_aliases WHERE path = ?1 AND project_id <> ?2",
                    params![key, id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?;
            if other.is_some() {
                return Err(::djg_l10n::t!("这个文件夹已经属于另一个项目。").into());
            }
            // 新位置不再是别名；旧位置变成别名，会话里记着的旧路径还能找到这个项目。
            tx.execute("DELETE FROM project_aliases WHERE path = ?1", [&key]).map_err(db)?;
            if old != key {
                tx.execute(
                    "INSERT OR REPLACE INTO project_aliases (path, project_id) VALUES (?1, ?2)",
                    params![old, id],
                )
                .map_err(db)?;
            }
            let changed = tx
                .execute(
                    "UPDATE projects SET path = ?2, name = ?3, fs_dev = ?4, fs_ino = ?5, last_seen_at = ?6 \
                     WHERE project_id = ?1",
                    params![id, key, display_name(&canonical), ident.map(|i| i.0), ident.map(|i| i.1), now_ms()],
                )
                .map_err(db)?;
            if changed == 0 {
                return Err(::djg_l10n::t!("没有找到这个项目。").into());
            }
            Ok(())
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("djg-proj-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn 同一目录得到同一个项目不同目录各自独立() {
        let wb = Workbench::in_memory();
        let a = temp("a");
        let b = temp("b");
        let id = wb.project_for(&a).unwrap();
        assert_eq!(wb.project_for(&a).unwrap(), id);
        assert_ne!(wb.project_for(&b).unwrap(), id);
        std::fs::remove_dir_all(a).ok();
        std::fs::remove_dir_all(b).ok();
    }

    #[cfg(unix)]
    #[test]
    fn 符号链接和原目录是同一个项目() {
        let wb = Workbench::in_memory();
        let real = temp("real");
        let link = std::env::temp_dir().join(format!("djg-proj-link-{}", uuid::Uuid::new_v4()));
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(wb.project_for(&real).unwrap(), wb.project_for(&link).unwrap());
        std::fs::remove_file(link).ok();
        std::fs::remove_dir_all(real).ok();
    }

    #[cfg(unix)]
    #[test]
    fn 目录改名后沿用原来的项目() {
        let wb = Workbench::in_memory();
        let before = temp("rename");
        let id = wb.project_for(&before).unwrap();
        let after = before.with_file_name(format!("djg-proj-renamed-{}", uuid::Uuid::new_v4()));
        std::fs::rename(&before, &after).unwrap();
        assert_eq!(wb.project_for(&after).unwrap(), id);
        assert_eq!(wb.project(&id).unwrap().unwrap().path, canonical(&after));
        std::fs::remove_dir_all(after).ok();
    }

    #[test]
    fn 重新绑定后旧路径仍然指向原来的项目() {
        let wb = Workbench::in_memory();
        let old = temp("alias-old");
        let new = temp("alias-new");
        let id = wb.project_for(&old).unwrap();
        std::fs::remove_dir_all(&old).unwrap();
        wb.rebind_project(&id, &new).unwrap();
        // 会话里记着的还是旧路径，再登记也不会冒出第二个项目。
        assert_eq!(wb.project_for(&old).unwrap(), id);
        assert_eq!(wb.project_for(&new).unwrap(), id);
        assert_eq!(wb.projects().unwrap().len(), 1);
        std::fs::remove_dir_all(new).ok();
    }

    #[test]
    fn 丢失的目录和它还在时登记的路径写法一致() {
        let wb = Workbench::in_memory();
        let dir = temp("missing");
        let id = wb.project_for(&dir).unwrap();
        let before = canonical(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(canonical(&dir), before);
        assert_eq!(wb.project_for(&dir).unwrap(), id);
        assert!(!wb.project(&id).unwrap().unwrap().present);
    }

    #[test]
    fn 重新绑定丢失的目录并拒绝占用别人的目录() {
        let wb = Workbench::in_memory();
        let a = temp("rebind-a");
        let b = temp("rebind-b");
        let c = temp("rebind-c");
        let id_a = wb.project_for(&a).unwrap();
        let _id_b = wb.project_for(&b).unwrap();
        assert!(wb.rebind_project(&id_a, &b).is_err());
        wb.rebind_project(&id_a, &c).unwrap();
        assert_eq!(wb.project(&id_a).unwrap().unwrap().path, canonical(&c));
        assert_eq!(wb.project_for(&c).unwrap(), id_a);
        for d in [a, b, c] {
            std::fs::remove_dir_all(d).ok();
        }
    }

    #[cfg(unix)]
    #[test]
    fn 目录被替换后新项目不继承记忆() {
        let wb = Workbench::in_memory();
        let old_path = temp("replaced");
        let moved = old_path.with_extension("moved");
        let old = wb.project_for(&old_path).unwrap();
        wb.add_memory(&old, djg_core::MemoryKind::Fact, "old project marker", None).unwrap();
        std::fs::rename(&old_path, &moved).unwrap();
        std::fs::create_dir(&old_path).unwrap();
        let new = wb.project_for(&old_path).unwrap();
        assert_ne!(old, new);
        assert!(wb.memories(&new).unwrap().is_empty());
        assert_eq!(wb.project_for(&moved).unwrap(), old);
        std::fs::remove_dir(old_path).unwrap();
        std::fs::remove_dir(moved).unwrap();
    }
}
