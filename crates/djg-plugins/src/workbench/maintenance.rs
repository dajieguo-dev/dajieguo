//! 工作台数据库维护（S10）：占用明细、完整性检查与安全空间回收。
//! 空间回收先核对完整性并留一份临时备份，再执行 WAL checkpoint + VACUUM（SQLite 内部原子执行），
//! 校验通过后删除临时备份；整个过程持有本进程写连接锁与跨进程迁移锁，避免并发写冲突。

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use rusqlite::Connection;
use serde::{Deserialize, Serialize};

use super::{Workbench, db, lock_migrate, restrict_permissions};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableSpaceUsage {
    pub name: String,
    /// `table` 或 `index`。
    pub kind: String,
    pub bytes: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabaseUsage {
    /// 主库文件字节数。
    pub db_file_bytes: u64,
    pub wal_bytes: u64,
    pub shm_bytes: u64,
    pub page_size: u64,
    pub page_count: i64,
    pub freelist_count: i64,
    /// 空闲页折算字节（可被 VACUUM 回收的近似空间）。
    pub free_pages_bytes: u64,
    /// `dbstat` 虚拟表是否可用；不可用时 tables 为空，但整体页统计仍有值。
    pub dbstat_available: bool,
    pub tables_bytes: u64,
    pub indexes_bytes: u64,
    pub tables: Vec<TableSpaceUsage>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DatabaseIntegrity {
    pub ok: bool,
    pub messages: Vec<String>,
    pub foreign_key_violations: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReclaimReport {
    pub db_size_before: u64,
    pub db_size_after: u64,
    pub wal_size_before: u64,
    pub wal_size_after: u64,
    pub freed_bytes: u64,
    pub checkpointed_pages: i64,
    pub integrity_ok: bool,
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn sidecar_path(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(suffix);
    std::path::PathBuf::from(s)
}

fn integrity_on(conn: &Connection) -> rusqlite::Result<DatabaseIntegrity> {
    let mut stmt = conn.prepare("PRAGMA integrity_check")?;
    let messages: Vec<String> = stmt.query_map([], |r| r.get::<_, String>(0))?.filter_map(Result::ok).collect();
    drop(stmt);
    let ok = messages.len() == 1 && messages[0] == "ok";
    let foreign_key_violations = conn
        .prepare("PRAGMA foreign_key_check")
        .and_then(|mut s| Ok(s.query_map([], |_| Ok(()))?.count()))
        .unwrap_or(0);
    Ok(DatabaseIntegrity { ok, messages, foreign_key_violations })
}

impl Workbench {
    /// 工作台数据库占用明细（文件大小 + 页统计 + 各表/索引占用）。
    pub fn storage_usage(&self) -> Result<DatabaseUsage, String> {
        self.read(|conn| {
            let page_size: u64 =
                conn.pragma_query_value(None, "page_size", |r| r.get::<_, i64>(0)).unwrap_or(4096) as u64;
            let page_count: i64 = conn.pragma_query_value(None, "page_count", |r| r.get(0)).unwrap_or(0);
            let freelist_count: i64 = conn.pragma_query_value(None, "freelist_count", |r| r.get(0)).unwrap_or(0);

            let mut kind_map = HashMap::<String, String>::new();
            if let Ok(mut stmt) = conn.prepare("SELECT name, type FROM sqlite_master WHERE type IN ('table', 'index')")
                && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for row in rows.flatten() {
                    kind_map.insert(row.0, row.1);
                }
            }

            let mut tables = Vec::new();
            let mut tables_bytes = 0u64;
            let mut indexes_bytes = 0u64;
            let mut dbstat_available = false;
            if let Ok(mut stmt) =
                conn.prepare("SELECT name, SUM(pgsize) FROM dbstat GROUP BY name ORDER BY SUM(pgsize) DESC")
                && let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            {
                let collected: Vec<_> = rows.flatten().map(|(name, bytes)| (name, bytes.max(0) as u64)).collect();
                dbstat_available = true;
                for (name, bytes) in collected {
                    let kind = kind_map.get(&name).cloned().unwrap_or_else(|| "index".to_owned());
                    if kind == "table" {
                        tables_bytes += bytes;
                    } else {
                        indexes_bytes += bytes;
                    }
                    tables.push(TableSpaceUsage { name, kind, bytes });
                }
            }

            let db_path =
                self.path.clone().unwrap_or_else(|| conn.path().map(std::path::PathBuf::from).unwrap_or_default());
            Ok(DatabaseUsage {
                db_file_bytes: file_len(&db_path),
                wal_bytes: file_len(&sidecar_path(&db_path, "-wal")),
                shm_bytes: file_len(&sidecar_path(&db_path, "-shm")),
                page_size,
                page_count,
                freelist_count,
                free_pages_bytes: (freelist_count.max(0) as u64).saturating_mul(page_size),
                dbstat_available,
                tables_bytes,
                indexes_bytes,
                tables,
            })
        })
    }

    /// 完整性检查：`PRAGMA integrity_check` + 外键违规计数。
    pub fn integrity_check(&self) -> Result<DatabaseIntegrity, String> {
        self.read(integrity_on)
    }

    /// 安全回收工作台数据库空间：完整性预检 -> 临时备份保护 -> WAL checkpoint(TRUNCATE) -> VACUUM -> 完整性复检。
    /// 预检不过或复检失败会报错，绝不强行覆盖原库；并发写由进程内写锁、跨进程迁移锁与 SQLite 事务锁共同互斥。
    pub fn reclaim_space(&self) -> Result<ReclaimReport, String> {
        self.status()?;
        let path = self.path.clone().ok_or_else(|| ::djg_l10n::t!("内存库不支持文件空间回收。").to_owned())?;
        let _migrate_lock = lock_migrate(&path);
        let mut guard = self.conn.lock();
        let conn = guard.as_mut().map_err(|e| e.clone())?;
        conn.busy_timeout(std::time::Duration::from_secs(10)).map_err(db)?;

        let pre = integrity_on(conn).map_err(db)?;
        if !pre.ok {
            return Err(::djg_l10n::t!("数据库完整性检查未通过（{}），已取消空间回收", format!("{:?}", pre.messages)));
        }

        let db_before = file_len(&path);
        let wal_path = sidecar_path(&path, "-wal");
        let wal_before = file_len(&wal_path);
        let checkpoint_before: i64 =
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_, i64>(2)).unwrap_or(0);

        // 临时备份放在同目录，成功验证后再删除；失败时原库由 SQLite 自身回滚，备份也保留在磁盘供核对。
        let backup_path = path.with_extension(format!(
            "sqlite3.vacuum-backup-{}-{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        if backup_path.exists() {
            let _ = fs::remove_file(&backup_path);
        }
        conn.backup(rusqlite::MAIN_DB, &backup_path, None::<fn(rusqlite::backup::Progress)>)
            .map_err(|e| ::djg_l10n::t!("回收前创建临时备份失败，已取消空间回收：{}", db(e)))?;
        restrict_permissions(&backup_path);

        let vacuum_result = conn.execute_batch("VACUUM");
        if let Err(e) = vacuum_result {
            let _ = fs::remove_file(&backup_path);
            return Err(::djg_l10n::t!("执行 VACUUM 失败，原库已回滚：{}", db(e)));
        }
        let checkpointed_pages =
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_, i64>(2)).unwrap_or(checkpoint_before);
        let post = integrity_on(conn).map_err(|e| {
            ::djg_l10n::t!("回收后完整性检查执行失败：{}（备份保留于 {}）", db(e), backup_path.display())
        })?;
        if !post.ok {
            return Err(::djg_l10n::t!(
                "回收后完整性检查未通过：{}（原库未做其他写入，备份保留于 {}）",
                format!("{:?}", post.messages),
                backup_path.display()
            ));
        }
        let _ = fs::remove_file(&backup_path);
        restrict_permissions(&path);
        let db_after = file_len(&path);
        let wal_after = file_len(&wal_path);
        Ok(ReclaimReport {
            db_size_before: db_before,
            db_size_after: db_after,
            wal_size_before: wal_before,
            wal_size_after: wal_after,
            freed_bytes: (db_before + wal_before).saturating_sub(db_after + wal_after),
            checkpointed_pages,
            integrity_ok: post.ok,
        })
    }
}
