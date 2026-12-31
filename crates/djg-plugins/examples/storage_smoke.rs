use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

use chrono::Utc;
use djg_core::store::SessionStore;
use djg_plugins::storage::{self, Kind};
use djg_plugins::store_jsonl::JsonlStore;
use djg_plugins::{AppPaths, boot_at};

const RECOVERED_BYTES: &[u8] = b"user recovered payload bytes that must survive cleanup";

fn main() -> ExitCode {
    match parse_dir(std::env::args().skip(1)) {
        Ok(explicit_dir) => match run(explicit_dir.clone()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("storage smoke failed: {e}");
                ExitCode::FAILURE
            }
        },
        Err(e) => {
            eprintln!("argument error: {e}");
            eprintln!("Usage: storage_smoke [--dir PATH]");
            ExitCode::from(2)
        }
    }
}

fn parse_dir(mut args: impl Iterator<Item = String>) -> Result<Option<PathBuf>, String> {
    let mut dir = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dir" => {
                dir = Some(PathBuf::from(args.next().ok_or_else(|| "--dir needs a path".to_owned())?));
            }
            "-h" | "--help" => {
                println!("Usage: storage_smoke [--dir PATH]");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(dir)
}

fn make_session(store: &JsonlStore, ws: &Path, id: &str, archived_days_ago: Option<i64>) -> PathBuf {
    let now = Utc::now();
    let (created, updated, archived) = match archived_days_ago {
        Some(days) => {
            let old = Utc::now() - chrono::TimeDelta::days(days);
            (old, old, json_opt(old))
        }
        None => (now, now, serde_json::Value::Null),
    };
    let meta_value = serde_json::json!({
        "id": id,
        "title": format!("smoke {id}"),
        "workspace": ws,
        "created_at": created,
        "updated_at": updated,
        "archived_at": archived,
    });
    let meta = serde_json::from_value(meta_value).expect("valid session meta fixture");
    store.create(&meta).expect("create session via JsonlStore");
    let event: djg_core::SessionEvent = serde_json::from_value(serde_json::json!({
        "seq": 1, "ts": created, "type": "user_message",
        "parts": [{"type": "text", "text": format!("conversation for {id}")}]
    }))
    .expect("valid user message event");
    store.append(id, &event).expect("append message event");
    store.artifact_dir(id)
}

fn json_opt(v: chrono::DateTime<Utc>) -> serde_json::Value {
    serde_json::to_value(v).expect("serialize timestamp")
}

fn write_aged(dir: &Path, name: &str, content: &[u8], age_secs: u64) -> PathBuf {
    let path = dir.join(name);
    fs::create_dir_all(path.parent().unwrap()).expect("create artifact parent");
    fs::write(&path, content).expect("write artifact");
    if age_secs > 0 {
        let t = SystemTime::now() - Duration::from_secs(age_secs);
        fs::File::options()
            .write(true)
            .open(&path)
            .expect("open artifact")
            .set_modified(t)
            .expect("set artifact mtime");
    }
    path
}

fn run(explicit_dir: Option<PathBuf>) -> Result<(), String> {
    let auto_temp = explicit_dir.is_none();
    let root = explicit_dir.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("djg-storage-smoke-{}-{}", std::process::id(), djg_core::new_id()))
    });
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    if auto_temp {
        // SAFETY: 示例进程刚启动、尚未创建工作线程前设置数据目录环境变量，隔离全局默认路径。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &root) };
    }

    let result = run_checks(&root);
    if auto_temp {
        let _ = fs::remove_dir_all(&root);
    }
    result
}

fn run_checks(root: &Path) -> Result<(), String> {
    let paths = AppPaths::at(root.to_path_buf());
    paths.ensure().map_err(|e| e.to_string())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let core = boot_at(paths.clone(), rt.handle().clone());
    let store = JsonlStore::new(paths.sessions_dir()).map_err(|e| e.to_string())?;
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).map_err(|e| e.to_string())?;

    // 1. 含 recovered-* 的过期归档会话在预览和到期自动清理中都保留，普通归档会话被清理。
    let arch_art = make_session(&store, &workspace, "arch-recovered", Some(40));
    let recovered_path = write_aged(&arch_art, "recovered-keep.txt", RECOVERED_BYTES, 40 * 86400);
    let plain_art = make_session(&store, &workspace, "arch-plain", Some(40));
    write_aged(&plain_art, "old.txt", b"plain archive attachment", 40 * 86400);

    core.config
        .update(|c| {
            c.storage.automatic = true;
            c.storage.interval_days = 7;
            c.storage.archived_days = 30;
            c.storage.scheduled_only = false;
            c.storage.screenshot_days = 0;
            c.storage.output_days = 0;
            c.storage.checkpoint_days = 0;
            c.storage.log_days = 0;
            c.storage.max_total_attachment_bytes = 0;
            c.storage.max_session_attachment_bytes = 0;
            c.storage.min_free_disk_bytes = 0;
        })
        .map_err(|e| e.to_string())?;

    let settings = core.config.get().storage.clone();
    let plan = storage::preview(&paths, &settings, &HashSet::new(), SystemTime::now()).map_err(|e| e.to_string())?;
    let recovered_skipped =
        plan.skip_reasons.iter().any(|s| s.session_id == "arch-recovered" && s.reason.code() == "recovered_files");
    assert!(recovered_skipped, "preview must skip archived session with recovered-* reason recovered_files");
    let planned_archives: BTreeSet<&str> = plan.archived_sessions().map(|s| s.id.as_str()).collect();
    assert!(planned_archives.contains("arch-plain") && !planned_archives.contains("arch-recovered"));

    let due_status = storage::run_due(&core, &HashSet::new(), Utc::now())
        .map_err(|e| e.to_string())?
        .expect("due cleanup runs when automatic rules enabled");
    let due_run = due_status.last_run.expect("due run result recorded");
    assert!(
        due_run.skips.iter().any(|s| s.reason.code() == "recovered_files"),
        "due run records recovered skip reason"
    );
    assert!(paths.sessions_dir().join("arch-recovered.jsonl").is_file(), "archived session transcript kept");
    assert!(paths.sessions_dir().join("arch-recovered.meta.json").is_file(), "archived session meta kept");
    assert_eq!(
        fs::read(&recovered_path).map_err(|e| e.to_string())?,
        RECOVERED_BYTES,
        "recovered file bytes must remain intact"
    );
    assert!(!paths.sessions_dir().join("arch-plain.meta.json").exists(), "plain expired archive cleaned by run_due");
    println!("PASS due-cleanup-recovered-skip: archived session kept, recovered bytes intact, plain archive removed");

    // 2. 普通附件清理计划：预览候选与实际删除完全一致，非候选文件与恢复文件不动，历史非空。
    let active_art = make_session(&store, &workspace, "active-attachments", None);
    let shot = write_aged(&active_art, "screen-old.png", &[b'p'; 300], 30 * 86400);
    let out = write_aged(&active_art, "output-old.txt", &[b't'; 200], 30 * 86400);
    let log_keep = write_aged(&active_art, "keep-other.log", b"not classified as cleanable", 30 * 86400);
    let recovered_active = write_aged(&active_art, "recovered-note.bin", b"keep me too", 30 * 86400);

    let overview = storage::scan(&paths);
    let usage = overview
        .sessions
        .into_iter()
        .find(|u| u.id == "active-attachments")
        .expect("active session found in storage scan");
    let attach_plan = storage::session_attachments(usage, &[Kind::Screenshots, Kind::Outputs]);
    let planned_paths: BTreeSet<PathBuf> = attach_plan.candidate_files().map(|c| c.path.clone()).collect();
    assert_eq!(
        planned_paths,
        BTreeSet::from([shot.clone(), out.clone()]),
        "manual preview candidates must be exactly the png and txt files"
    );
    assert_eq!((attach_plan.attachment_bytes[0], attach_plan.attachment_bytes[1]), (300, 200));

    let manual_status = storage::run_manual(&core, attach_plan, &HashSet::new()).map_err(|e| e.to_string())?;
    let manual_run = manual_status.last_run.expect("manual run result present");
    assert_eq!(manual_run.deleted_files, 2, "deleted file count matches preview candidates");
    assert_eq!(manual_run.failed_files, 0, "no candidate deletion failures");
    assert_eq!(manual_run.freed, 500, "freed bytes equal preview attachment bytes");
    assert!(!shot.exists() && !out.exists(), "planned files removed");
    assert!(log_keep.exists() && recovered_active.exists(), "non-candidate and recovered files kept");
    assert!(paths.sessions_dir().join("active-attachments.jsonl").is_file(), "conversation transcript untouched");

    let history = storage::read_history(&paths).map_err(|e| e.to_string())?;
    assert!(!history.is_empty(), "cleanup history must be non-empty");
    assert!(history.iter().all(|e| e.finished_at.is_some()));
    assert!(
        history.iter().any(|e| e.skip_reasons.iter().any(|r| r.code == "recovered_files")),
        "cleanup history retains recovered_files skip summary"
    );
    println!(
        "PASS manual-attachment-plan: previewed=2 deleted={} freed_bytes={} non_candidates_kept=true history_entries={}",
        manual_run.deleted_files,
        manual_run.freed,
        history.len()
    );
    println!("STORAGE_SMOKE PASS");

    core.harness.shutdown();
    drop(core);
    drop(store);
    drop(rt);
    Ok(())
}
