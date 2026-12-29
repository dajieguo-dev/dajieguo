//! 独立工作目录（方案 P02）的登记：每个目录一行，记下它从哪个仓库的哪个提交建出来、分支和目录是什么、
//! 为哪个会话建的，以及所有权标记。清理时认的是这张表和目录里的标记，不是「目录长得像」。
//!
//! 目录清理之后记录还留着（状态是 `removed`），会话里记着的旧路径仍然找得到它属于哪个项目。

use std::path::{Path, PathBuf};

use rusqlite::{OptionalExtension, Row, params};

use super::{Workbench, db, now_ms};

/// 一个独立工作目录现在的归宿。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorktreeState {
    /// 目录和分支都在用。
    Active,
    /// 分支已经合进了原分支；目录和分支都还在，等用户清理。
    Merged,
    /// 目录已经清理（或用户自己删了）；分支保留。
    Removed,
}

impl WorktreeState {
    pub fn code(self) -> &'static str {
        match self {
            WorktreeState::Active => "active",
            WorktreeState::Merged => "merged",
            WorktreeState::Removed => "removed",
        }
    }

    fn parse(code: &str) -> Self {
        match code {
            "merged" => WorktreeState::Merged,
            "removed" => WorktreeState::Removed,
            _ => WorktreeState::Active,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeRecord {
    pub id: String,
    /// 原项目（它和整个独立目录共用项目身份：费用、记忆、上下文规则都算在它名下）。
    pub project_id: String,
    /// 同一个仓库的所有独立目录共用的标识（公共 git 目录的摘要）。
    pub repo_id: String,
    /// 创建它的那个工作目录的仓库顶层；合入时要改的就是它。
    pub repo_root: PathBuf,
    pub common_dir: PathBuf,
    /// git 在公共目录里给这个工作树建的管理目录（`<公共目录>/worktrees/<名字>`），所有权标记也放在里面。
    pub admin_dir: PathBuf,
    /// 基线：创建时原工作目录 HEAD 指向的提交（完整哈希）。
    pub base_oid: String,
    /// 创建时原工作目录所在的分支；游离 HEAD 时没有。合入就是合回这个分支。
    pub base_branch: Option<String>,
    pub branch: String,
    /// 独立目录的顶层（仓库根）。
    pub path: PathBuf,
    /// 项目文件夹在仓库里的相对位置（项目就是仓库根时为空）；会话的工作文件夹是 `path` 加上它。
    pub subdir: PathBuf,
    pub session_id: Option<String>,
    /// 这个会话的第一次运行。
    pub run_id: Option<String>,
    pub owner_marker: String,
    pub state: WorktreeState,
    pub merged_oid: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// 创建它的那个文件夹，原样记下（用户在侧栏里看到的项目路径）：侧栏把这个目录里的会话归进这个项目。
    pub origin_dir: PathBuf,
}

impl WorktreeRecord {
    /// 会话在这个独立目录里的工作文件夹。
    pub fn workspace(&self) -> PathBuf {
        if self.subdir.as_os_str().is_empty() { self.path.clone() } else { self.path.join(&self.subdir) }
    }

    /// 这个路径在不在独立目录里面。
    pub fn contains(&self, path: &Path) -> bool {
        path.starts_with(&self.path)
    }
}

const COLUMNS: &str = "worktree_id, project_id, repo_id, repo_root, common_dir, admin_dir, base_oid, base_branch, \
                       branch, path, subdir, session_id, run_id, owner_marker, state, merged_oid, created_at, updated_at, \
                       origin_dir";

fn record(row: &Row<'_>) -> rusqlite::Result<WorktreeRecord> {
    let text = |ix: usize| row.get::<_, String>(ix);
    Ok(WorktreeRecord {
        id: text(0)?,
        project_id: text(1)?,
        repo_id: text(2)?,
        repo_root: PathBuf::from(text(3)?),
        common_dir: PathBuf::from(text(4)?),
        admin_dir: PathBuf::from(text(5)?),
        base_oid: text(6)?,
        base_branch: row.get(7)?,
        branch: text(8)?,
        path: PathBuf::from(text(9)?),
        subdir: PathBuf::from(text(10)?),
        session_id: row.get(11)?,
        run_id: row.get(12)?,
        owner_marker: text(13)?,
        state: WorktreeState::parse(&text(14)?),
        merged_oid: row.get(15)?,
        created_at: row.get(16)?,
        updated_at: row.get(17)?,
        origin_dir: PathBuf::from(text(18)?),
    })
}

impl Workbench {
    pub fn worktree_insert(&self, rec: &WorktreeRecord) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                &format!("INSERT INTO worktrees ({COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)"),
                params![
                    rec.id,
                    rec.project_id,
                    rec.repo_id,
                    rec.repo_root.to_string_lossy(),
                    rec.common_dir.to_string_lossy(),
                    rec.admin_dir.to_string_lossy(),
                    rec.base_oid,
                    rec.base_branch,
                    rec.branch,
                    rec.path.to_string_lossy(),
                    rec.subdir.to_string_lossy(),
                    rec.session_id,
                    rec.run_id,
                    rec.owner_marker,
                    rec.state.code(),
                    rec.merged_oid,
                    rec.created_at,
                    rec.updated_at,
                    rec.origin_dir.to_string_lossy(),
                ],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    pub fn worktree(&self, id: &str) -> Result<Option<WorktreeRecord>, String> {
        self.read(|conn| {
            conn.query_row(&format!("SELECT {COLUMNS} FROM worktrees WHERE worktree_id = ?1"), [id], record).optional()
        })
    }

    /// 没清理的独立目录，新的在前。
    pub fn worktrees(&self) -> Result<Vec<WorktreeRecord>, String> {
        self.read(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COLUMNS} FROM worktrees WHERE state <> 'removed' ORDER BY created_at DESC, worktree_id DESC"
            ))?;
            stmt.query_map([], record)?.collect()
        })
    }

    /// 全部登记，含已经清理的：侧栏要靠它把独立目录里的会话归回原项目，已清理的目录里的旧会话也一样。
    pub fn worktrees_all(&self) -> Result<Vec<WorktreeRecord>, String> {
        self.read(|conn| {
            let mut stmt =
                conn.prepare(&format!("SELECT {COLUMNS} FROM worktrees ORDER BY created_at DESC, worktree_id DESC"))?;
            stmt.query_map([], record)?.collect()
        })
    }

    /// 这个路径落在哪个没清理的独立目录里（会话的工作文件夹可能是它下面的子目录）。
    pub fn worktree_at(&self, path: &Path) -> Result<Option<WorktreeRecord>, String> {
        Ok(self.worktrees()?.into_iter().find(|rec| rec.contains(path)))
    }

    pub fn worktree_bind_session(&self, id: &str, session: &str) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "UPDATE worktrees SET session_id = ?2, updated_at = ?3 WHERE worktree_id = ?1",
                params![id, session, now_ms()],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    /// 会话的第一次运行开始了：记在它的独立目录名下（已经记过的不动）。
    pub fn worktree_note_run(&self, session: &str, run: &str) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "UPDATE worktrees SET run_id = ?2, updated_at = ?3 WHERE session_id = ?1 AND run_id IS NULL",
                params![session, run, now_ms()],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    pub fn worktree_set_state(&self, id: &str, state: WorktreeState, merged_oid: Option<&str>) -> Result<(), String> {
        self.write(|tx| {
            tx.execute(
                "UPDATE worktrees SET state = ?2, merged_oid = COALESCE(?3, merged_oid), updated_at = ?4 \
                 WHERE worktree_id = ?1",
                params![id, state.code(), merged_oid, now_ms()],
            )
            .map_err(db)?;
            Ok(())
        })
    }

    /// 把一个路径登记成项目的别名：以后 `project_for` 认出它属于这个项目。
    /// 路径已经是别的项目的正式位置或别名时不覆盖（独立目录的路径是新建的，不会撞上）。
    pub fn alias_project(&self, path: &Path, project: &str) -> Result<(), String> {
        let path = super::project::canonical(path);
        let identity = super::project::fs_identity(&path);
        let key = path.to_string_lossy();
        self.write(|tx| {
            tx.execute(
                "INSERT OR IGNORE INTO project_aliases (path, project_id, fs_dev, fs_ino) VALUES (?1, ?2, ?3, ?4)",
                params![key, project, identity.map(|v| v.0), identity.map(|v| v.1)],
            )
            .map_err(db)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, path: &str, project: &str, created_at: i64) -> WorktreeRecord {
        WorktreeRecord {
            id: id.into(),
            project_id: project.into(),
            repo_id: "repo".into(),
            repo_root: PathBuf::from("/work/app"),
            common_dir: PathBuf::from("/work/app/.git"),
            admin_dir: PathBuf::from(format!("/work/app/.git/worktrees/{id}")),
            base_oid: "a".repeat(40),
            base_branch: Some("main".into()),
            branch: format!("djg/{id}"),
            path: PathBuf::from(path),
            subdir: PathBuf::new(),
            session_id: None,
            run_id: None,
            owner_marker: format!("marker-{id}"),
            state: WorktreeState::Active,
            merged_oid: None,
            created_at,
            updated_at: created_at,
            origin_dir: PathBuf::from("/work/app"),
        }
    }

    #[test]
    fn 登记之后字段原样读回() {
        let wb = Workbench::in_memory();
        let mut rec = sample("w1", "/data/worktrees/app-1/w1", "p1", 100);
        rec.base_branch = None;
        rec.subdir = PathBuf::from("crates/app");
        wb.worktree_insert(&rec).unwrap();
        assert_eq!(wb.worktree("w1").unwrap(), Some(rec));
        assert_eq!(wb.worktree("nobody").unwrap(), None);
    }

    #[test]
    fn 同一个目录不能登记两次() {
        let wb = Workbench::in_memory();
        wb.worktree_insert(&sample("w1", "/data/wt/a", "p1", 100)).unwrap();
        assert!(wb.worktree_insert(&sample("w2", "/data/wt/a", "p1", 200)).is_err());
    }

    #[test]
    fn 列表只含没清理的_全部登记含已清理的_新的在前() {
        let wb = Workbench::in_memory();
        wb.worktree_insert(&sample("old", "/data/wt/old", "p1", 100)).unwrap();
        wb.worktree_insert(&sample("new", "/data/wt/new", "p1", 300)).unwrap();
        wb.worktree_insert(&sample("other", "/data/wt/other", "p2", 200)).unwrap();
        wb.worktree_insert(&sample("gone", "/data/wt/gone", "p1", 400)).unwrap();
        wb.worktree_set_state("gone", WorktreeState::Removed, None).unwrap();
        let ids = |list: Vec<WorktreeRecord>| -> Vec<String> { list.into_iter().map(|r| r.id).collect() };
        assert_eq!(ids(wb.worktrees().unwrap()), ["new", "other", "old"]);
        assert_eq!(
            ids(wb.worktrees_all().unwrap()),
            ["gone", "new", "other", "old"],
            "removed ones are still registered"
        );
        assert_eq!(wb.worktree("gone").unwrap().unwrap().state, WorktreeState::Removed, "the row stays");
    }

    #[test]
    fn 按路径找落在哪个独立目录里_子目录也算_兄弟目录不算() {
        let wb = Workbench::in_memory();
        wb.worktree_insert(&sample("w1", "/data/wt/app", "p1", 100)).unwrap();
        wb.worktree_insert(&sample("w2", "/data/wt/app-2", "p1", 200)).unwrap();
        let found = |path: &str| wb.worktree_at(Path::new(path)).unwrap().map(|r| r.id);
        assert_eq!(found("/data/wt/app"), Some("w1".into()));
        assert_eq!(found("/data/wt/app/crates/x"), Some("w1".into()));
        assert_eq!(found("/data/wt/app-2"), Some("w2".into()));
        assert_eq!(found("/data/wt/ap"), None, "a name prefix is not a parent directory");
        assert_eq!(found("/work/app"), None);
    }

    #[test]
    fn 清理过的目录不再被按路径认出来() {
        let wb = Workbench::in_memory();
        wb.worktree_insert(&sample("w1", "/data/wt/app", "p1", 100)).unwrap();
        wb.worktree_set_state("w1", WorktreeState::Removed, None).unwrap();
        assert_eq!(wb.worktree_at(Path::new("/data/wt/app")).unwrap(), None);
    }

    #[test]
    fn 绑定会话_第一次运行只记一次() {
        let wb = Workbench::in_memory();
        wb.worktree_insert(&sample("w1", "/data/wt/a", "p1", 100)).unwrap();
        wb.worktree_bind_session("w1", "s1").unwrap();
        wb.worktree_note_run("s1", "run-1").unwrap();
        wb.worktree_note_run("s1", "run-2").unwrap();
        wb.worktree_note_run("other-session", "run-3").unwrap();
        let rec = wb.worktree("w1").unwrap().unwrap();
        assert_eq!(rec.session_id.as_deref(), Some("s1"));
        assert_eq!(rec.run_id.as_deref(), Some("run-1"));
    }

    #[test]
    fn 合入之后状态和合入后的提交都记下() {
        let wb = Workbench::in_memory();
        wb.worktree_insert(&sample("w1", "/data/wt/a", "p1", 100)).unwrap();
        wb.worktree_set_state("w1", WorktreeState::Merged, Some("abc")).unwrap();
        let rec = wb.worktree("w1").unwrap().unwrap();
        assert_eq!((rec.state, rec.merged_oid.as_deref()), (WorktreeState::Merged, Some("abc")));
        // 之后清理：状态变了，合入记录不丢
        wb.worktree_set_state("w1", WorktreeState::Removed, None).unwrap();
        let rec = wb.worktree("w1").unwrap().unwrap();
        assert_eq!((rec.state, rec.merged_oid.as_deref()), (WorktreeState::Removed, Some("abc")));
    }

    #[test]
    fn 别名让独立目录归入原项目() {
        let wb = Workbench::in_memory();
        let dir = std::env::temp_dir().join(format!("djg-wt-alias-{}", uuid::Uuid::new_v4()));
        let (original, linked) = (dir.join("app"), dir.join("linked"));
        std::fs::create_dir_all(&original).unwrap();
        std::fs::create_dir_all(&linked).unwrap();
        let project = wb.project_for(&original).unwrap();
        wb.alias_project(&linked, &project).unwrap();
        assert_eq!(wb.project_for(&linked).unwrap(), project);
        // 重复登记没有副作用
        wb.alias_project(&linked, &project).unwrap();
        assert_eq!(wb.project_for(&linked).unwrap(), project);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 路径已经属于别的项目时_别名不覆盖() {
        let wb = Workbench::in_memory();
        let dir = std::env::temp_dir().join(format!("djg-wt-alias-{}", uuid::Uuid::new_v4()));
        let (first, second, linked) = (dir.join("a"), dir.join("b"), dir.join("linked"));
        for path in [&first, &second, &linked] {
            std::fs::create_dir_all(path).unwrap();
        }
        let (a, b) = (wb.project_for(&first).unwrap(), wb.project_for(&second).unwrap());
        assert_ne!(a, b);

        // 已经是 a 的别名：想把它改成 b 的，不理
        wb.alias_project(&linked, &a).unwrap();
        wb.alias_project(&linked, &b).unwrap();
        assert_eq!(wb.project_for(&linked).unwrap(), a, "the first one wins");
        // 本来就是 b 的正式位置：别名也改不了它属于谁
        wb.alias_project(&second, &a).unwrap();
        assert_eq!(wb.project_for(&second).unwrap(), b);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
