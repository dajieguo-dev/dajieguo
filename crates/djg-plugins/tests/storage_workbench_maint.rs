//! S10 工作台数据库维护：占用明细、完整性检查、安全 VACUUM 空间回收与数据完整性验证。

use std::fs;
use std::path::PathBuf;

use djg_plugins::AppPaths;
use djg_plugins::workbench::Workbench;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("djg-wb-maint-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn 工作台占用明细完整性检查与_vacuum_回收后数据完整() {
    let tmp = TempDir::new();
    let paths = AppPaths::at(tmp.0.join("data"));
    paths.ensure().unwrap();
    let wb = Workbench::open(&paths);
    wb.status().unwrap();

    // 写入足够的可释放页：200 条 8KB 记录 + 1 条标记记录，随后删掉 190 条制造空闲页。
    wb.write(|tx| {
        for i in 0..200 {
            let summary = format!("run-{i}-{}", "x".repeat(8192));
            tx.execute(
                "INSERT INTO runs (run_id, session_id, root_session_id, origin, started_at, summary) VALUES (?1, 's', 's', 'manual', 1000, ?2)",
                rusqlite::params![format!("run-{i}"), summary],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.execute(
            "INSERT INTO runs (run_id, session_id, root_session_id, origin, started_at, summary) VALUES ('keep-row', 's', 's', 'manual', 1000, 'keep-payload')",
            [],
        )
        .map_err(|e| e.to_string())?;
        for i in 0..190 {
            tx.execute("DELETE FROM runs WHERE run_id = ?1", rusqlite::params![format!("run-{i}")]).map_err(|e| e.to_string())?;
        }
        Ok(())
    })
    .unwrap();

    let usage = wb.storage_usage().unwrap();
    assert!(usage.db_file_bytes > 0, "主库文件大小非零：{usage:?}");
    assert!(usage.page_count > 0);
    assert_eq!(usage.freelist_count > 0, usage.free_pages_bytes > 0);
    assert!(usage.dbstat_available, "bundled SQLite 开启 dbstat 虚拟表");
    assert!(usage.tables.iter().any(|t| t.name == "runs" && t.kind == "table" && t.bytes > 0));
    assert!(usage.tables_bytes > 0);

    let integrity = wb.integrity_check().unwrap();
    assert!(integrity.ok, "回收前库健康：{:?}", integrity.messages);
    assert_eq!(integrity.foreign_key_violations, 0);

    let report = wb.reclaim_space().unwrap();
    assert!(report.integrity_ok);
    assert!(
        report.db_size_after + report.wal_size_after < report.db_size_before + report.wal_size_before,
        "VACUUM + checkpoint 后（主库 + WAL）总占用应下降：{report:?}"
    );
    assert!(report.freed_bytes > 0);
    assert!(report.db_size_after > 0);

    // 数据完整性：保留的标记行和未删的 10 条记录原样还在，表结构正常
    let (kept, remaining): (String, i64) = wb
        .read(|conn| {
            let summary: String =
                conn.query_row("SELECT summary FROM runs WHERE run_id = 'keep-row'", [], |r| r.get(0))?;
            let count: i64 = conn.query_row("SELECT COUNT(*) FROM runs", [], |r| r.get(0))?;
            Ok((summary, count))
        })
        .unwrap();
    assert_eq!(kept, "keep-payload");
    assert_eq!(remaining, 11);

    // 成功后不残留 vacuum-backup 临时备份文件
    for entry in fs::read_dir(paths.workbench_dir()).unwrap().flatten() {
        assert!(!entry.file_name().to_string_lossy().contains("vacuum-backup"));
    }
    // 回收后再次查询占用与完整性也正常
    let after_usage = wb.storage_usage().unwrap();
    assert!(after_usage.db_file_bytes + after_usage.wal_bytes < usage.db_file_bytes + usage.wal_bytes);
    assert!(wb.integrity_check().unwrap().ok);
}

#[test]
fn 内存工作台库拒绝文件回收但完整性检查可用() {
    let wb = Workbench::in_memory();
    assert!(wb.integrity_check().unwrap().ok);
    assert!(wb.reclaim_space().is_err());
}
