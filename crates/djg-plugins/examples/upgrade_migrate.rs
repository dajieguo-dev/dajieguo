//! 升级演练辅助：在指定数据目录上执行真实的配置分片迁移、调度器启动恢复与 SQLite 完整性检查。
//! 供 `scripts/upgrade_smoke.py` 通过 `--example upgrade_migrate` 调用（风格对齐 `storage_smoke` 示例）。
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use djg_plugins::{AppPaths, boot_at};
use rusqlite::Connection;
use serde_json::{Value, json};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut dir: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        if arg == "--dir" {
            dir = args.next().map(PathBuf::from);
        } else if arg == "-h" || arg == "--help" {
            println!("Usage: upgrade_migrate --dir DATA_HOME");
            return ExitCode::SUCCESS;
        }
    }
    let Some(dir) = dir else {
        eprintln!("upgrade_migrate: missing required --dir <DATA_HOME>");
        return ExitCode::from(2);
    };
    match run(dir) {
        Ok(summary) => {
            println!("UPGRADE_MIGRATE_JSON={summary}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("upgrade_migrate failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(dir: PathBuf) -> Result<Value, String> {
    let paths = AppPaths::at(dir);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let app = boot_at(paths.clone(), rt.handle().clone());
    let before_migrated = app.config.is_migrated();
    let migrated_now = app.config.migrate().map_err(|e| e.to_string())?;
    app.config.update(|c| c.ui.sidebar_width = Some(321)).map_err(|e| e.to_string())?;
    let cfg = app.config.get();

    app.schedules.start();
    let scheduler_error = app.schedules.storage_error();
    let tasks: Vec<Value> = app
        .schedules
        .list()
        .into_iter()
        .map(|t| {
            json!({
                "id": t.id,
                "enabled": t.enabled,
                "next_run": t.next_run,
                "reviewed_policy": t.reviewed_policy,
                "permission_mode": t.permission_mode,
                "last_run_status": t.last_run.as_ref().map(|r| serde_json::to_value(r.status).unwrap_or(Value::Null)),
                "last_run_finished_at": t.last_run.as_ref().and_then(|r| r.finished_at),
                "prompt": t.prompt,
            })
        })
        .collect();
    app.schedules.stop();

    let conn = Connection::open(paths.workbench_db()).map_err(|e| e.to_string())?;
    let integrity: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).map_err(|e| e.to_string())?;
    drop(conn);

    let summary = json!({
        "before_migrated": before_migrated,
        "migrated_now": migrated_now,
        "is_migrated": app.config.is_migrated(),
        "config_version_file": paths.config_version_file().is_file(),
        "config_toml_exists": paths.config_file().exists(),
        "backup_exists": paths.home.join("config.toml.v1.bak").is_file(),
        "sidebar_width": cfg.ui.sidebar_width,
        "max_steps": cfg.agent.max_steps,
        "custom_instructions": cfg.agent.custom_instructions,
        "checkpoint_days": cfg.storage.checkpoint_days,
        "archived_days": cfg.storage.archived_days,
        "default_provider": cfg.defaults.provider,
        "scheduler_error": scheduler_error,
        "tasks": tasks,
        "sqlite_integrity_check": integrity,
    });

    app.harness.shutdown();
    drop(app);
    rt.shutdown_timeout(Duration::from_secs(3));
    Ok(summary)
}
