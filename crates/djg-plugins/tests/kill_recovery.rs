//! T27 真实子进程 `SIGKILL` 中断恢复与跨进程文件锁释放测试。
//!
//! 子进程通过重跑当前测试可执行文件（`--exact` 指定本测试名 + 环境变量角色）充当真实独立进程；
//! 子进程在指定边界写就绪标记并永久挂起，父进程确认边界标记与各锁已被子进程占用后用 `libc::kill` 发送 `SIGKILL`。
//! 覆盖工具 execute 前（仅 intent）、文件已写未回执、回执已落盘但 intent 未关闭三个中断点，
//! 外加权限版本失效拒绝恢复；以及 `<session>.lock`、`config.lock`、`schedules.lock` 的跨进程强杀释放
//! 与调度器 `Running` → `Interrupted` 恢复。
#![cfg(unix)]

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write as _;
use std::os::unix::process::ExitStatusExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use djg_core::recovery::{RecoveryAction, WriteExpectation, WriteIntentRecord, begin_write_intent};
use djg_core::schedule::{RunRecord, RunStatus, Schedule, Task};
use djg_core::store::SessionStore as _;
use djg_core::{EventKind, Harness, NoticeLevel, PermissionMode, SandboxMode, SessionEvent};
use djg_plugins::paths::AppPaths;
use djg_plugins::scheduler::Scheduler;
use djg_plugins::store_jsonl::JsonlStore;
use djg_plugins::workbench::Workbench;
use serde::{Deserialize, Serialize};
use serde_json::json;

const ROLE_ENV: &str = "DJG_KILL_TEST_ROLE";
const DIR_ENV: &str = "DJG_KILL_TEST_DIR";
const CHILD_TIMEOUT: Duration = Duration::from_secs(25);

struct RigGuard {
    child: Child,
    root: PathBuf,
}

impl Drop for RigGuard {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("djg-kill-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_child(role: &str, test_name: &str, root: &Path) -> RigGuard {
    let stdout = File::create(root.join("child.stdout")).unwrap();
    let stderr = File::create(root.join("child.stderr")).unwrap();
    let child = Command::new(std::env::current_exe().unwrap())
        .arg(test_name)
        .arg("--exact")
        .arg("--nocapture")
        .arg("--test-threads=1")
        .env(ROLE_ENV, role)
        .env(DIR_ENV, root)
        .env("DAJIEGUO_HOME", root.join("isolated-home"))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("spawn child test process");
    RigGuard { child, root: root.to_path_buf() }
}

fn wait_for_marker(guard: &mut RigGuard, marker: &Path) {
    let deadline = Instant::now() + CHILD_TIMEOUT;
    while Instant::now() < deadline {
        if marker.is_file() {
            return;
        }
        if let Some(status) = guard.child.try_wait().expect("poll child status") {
            let stderr = fs::read_to_string(guard.root.join("child.stderr")).unwrap_or_default();
            panic!("子进程在就绪标记前退出：{status}\n{stderr}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let stderr = fs::read_to_string(guard.root.join("child.stderr")).unwrap_or_default();
    panic!("等待子进程就绪标记超时（{}s）：{stderr}", CHILD_TIMEOUT.as_secs());
}

fn sigkill_and_reap(guard: &mut RigGuard) {
    let pid = guard.child.id() as libc::pid_t;
    // SAFETY: pid 来自刚 spawn 且尚未回收的子进程句柄，发送 SIGKILL 后立刻 waitpid 回收。
    let rc = unsafe { libc::kill(pid, libc::SIGKILL) };
    assert_eq!(rc, 0, "发送 SIGKILL 失败：{}", std::io::Error::last_os_error());
    let status = guard.child.wait().expect("wait killed child");
    assert_eq!(status.signal(), Some(libc::SIGKILL), "子进程必须确实死于 SIGKILL：{status:?}");
}

fn assert_lock_held_elsewhere(lock_path: &Path) {
    let f = OpenOptions::new().read(true).write(true).open(lock_path).unwrap();
    match f.try_lock() {
        Err(TryLockError::WouldBlock) => {}
        other => panic!("预期 {} 正被子进程持有 flock，实际探测：{other:?}", lock_path.display()),
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct IntentCase {
    session_id: String,
    call_id: String,
    target: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct IntentChildState {
    cases: Vec<IntentCase>,
}

fn write_sync(path: &Path, bytes: &[u8]) {
    let mut f = File::create(path).unwrap();
    f.write_all(bytes).unwrap();
    f.sync_all().unwrap();
}

fn run_intent_child(root: &Path) {
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let sessions_dir = root.join("sessions");
    let store = Arc::new(JsonlStore::new(sessions_dir).unwrap());
    let harness = Harness::builder(rt.handle().clone()).store(store.clone()).build();
    let ws = root.join("workspace");
    fs::create_dir_all(&ws).unwrap();

    // 四个会话分别覆盖四个预期恢复结论；每个会话都持有真实 <id>.lock 写锁句柄直到被 SIGKILL。
    let mut held_locks = Vec::new();
    let mut cases = Vec::new();
    for (tag, content_after, write_disk, write_receipt, bad_policy) in [
        ("unknown", "after-one", false, false, false),
        ("perm", "after-perm", false, false, true),
        ("confirmed", "after-confirmed", true, false, false),
        ("recorded", "after-recorded", true, true, false),
    ] {
        let session = harness.new_session(ws.clone()).unwrap();
        let session_id = session.id.clone();
        let target = ws.join(format!("{tag}.txt"));
        let before = format!("before-{tag}");
        fs::write(&target, &before).unwrap();
        let call_id = format!("kill-call-{tag}");
        let mut policy_revision = harness.policy_revision(&session.id);
        if bad_policy {
            policy_revision ^= 0x5a5a_1234;
        }
        let record = WriteIntentRecord {
            session_id: session_id.clone(),
            run_id: None,
            call_id: call_id.clone(),
            tool: "write".into(),
            path: Some(target.clone()),
            expected: Some(WriteExpectation::for_bytes(content_after.as_bytes())),
            policy_revision,
            permission_mode: session.meta().permission_mode,
            created_at_ms: chrono::Utc::now().timestamp_millis(),
            closed: false,
            resolution: None,
        };
        begin_write_intent(&session.artifact_dir(), &record).unwrap();
        if write_disk {
            fs::write(&target, content_after).unwrap();
        }
        if write_receipt {
            session.append(EventKind::ToolResult {
                call_id: call_id.clone(),
                name: "write".into(),
                content: "写入完成".into(),
                is_error: false,
                status: Some(djg_core::schedule::RunStatus::Done),
                display: None,
                duration_ms: 5,
                images: Vec::new(),
            });
            session.flush_meta();
        }
        held_locks.push(store.claim(&session_id).unwrap());
        cases.push(IntentCase { session_id, call_id, target });
    }

    write_sync(&root.join("state.json"), &serde_json::to_vec_pretty(&IntentChildState { cases }).unwrap());
    write_sync(&root.join("READY"), b"ready");
    // 保持写锁与未关闭意图现场，直到父进程发送 SIGKILL。
    loop {
        std::thread::sleep(Duration::from_secs(5));
        let _ = held_locks.len();
    }
}

#[test]
fn sigkill_tool_intent_recovery_boundaries() {
    if let Ok(role) = std::env::var(ROLE_ENV) {
        assert_eq!(role, "intent");
        run_intent_child(&PathBuf::from(std::env::var_os(DIR_ENV).unwrap()));
        return;
    }

    let root = temp_root("intent");
    let mut guard = spawn_child("intent", "sigkill_tool_intent_recovery_boundaries", &root);
    wait_for_marker(&mut guard, &root.join("READY"));

    let state: IntentChildState = serde_json::from_slice(&fs::read(root.join("state.json")).unwrap()).unwrap();
    assert_eq!(state.cases.len(), 4);
    let sessions_dir = root.join("sessions");
    for case in &state.cases {
        assert_lock_held_elsewhere(&sessions_dir.join(format!("{}.lock", case.session_id)));
    }

    sigkill_and_reap(&mut guard);

    // 父进程在子进程被强杀后重新打开存储与 Harness；子进程持有的 <session>.lock 必须已立即释放。
    let store = Arc::new(JsonlStore::new(sessions_dir.clone()).unwrap());
    let rt_parent = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let harness = Harness::builder(rt_parent.handle().clone()).store(store.clone()).build();
    let expected = [
        RecoveryAction::OutcomeUnknown,
        RecoveryAction::PermissionRejected,
        RecoveryAction::ConfirmedFromDisk,
        RecoveryAction::AlreadyRecorded,
    ];
    let mtime_before: Vec<_> =
        state.cases.iter().map(|c| fs::metadata(&c.target).unwrap().modified().unwrap()).collect();

    for (case, action) in state.cases.iter().zip(expected) {
        let outcomes = harness.recover_interrupted_tools(&case.session_id, None).unwrap();
        assert_eq!(outcomes.len(), 1, "{} 应恰好恢复一条未关闭意图：{outcomes:?}", case.call_id);
        assert_eq!(outcomes[0].action, action, "{} 恢复动作不符预期：{outcomes:?}", case.call_id);
        assert_eq!(outcomes[0].call_id, case.call_id);

        // 再次执行恢复：意图已关闭，必须幂等空结果，绝不重复补写 ToolResult。
        let second = harness.recover_interrupted_tools(&case.session_id, None).unwrap();
        assert!(second.is_empty(), "重复恢复必须幂等返回空：{second:?}");

        let session = harness.session(&case.session_id).unwrap();
        let receipts = session
            .events()
            .iter()
            .filter(|ev| matches!(&ev.kind, EventKind::ToolResult { call_id, .. } if call_id == &case.call_id))
            .count();
        assert_eq!(receipts, 1, "{} 的 ToolResult 必须恰好一条、不重复", case.call_id);
    }

    assert_eq!(harness.recover_interrupted_tools(&state.cases[2].session_id, None).unwrap().len(), 0);
    assert_eq!(fs::read_to_string(&state.cases[0].target).unwrap(), "before-unknown");
    assert_eq!(fs::read_to_string(&state.cases[1].target).unwrap(), "before-perm");
    assert_eq!(fs::read_to_string(&state.cases[2].target).unwrap(), "after-confirmed");
    assert_eq!(fs::read_to_string(&state.cases[3].target).unwrap(), "after-recorded");
    // 恢复只补回执，不重写文件：内容时间戳保持不变。
    for (i, case) in state.cases.iter().enumerate() {
        assert_eq!(fs::metadata(&case.target).unwrap().modified().unwrap(), mtime_before[i]);
    }

    // 会话可继续 append 新事件，丢弃内存实例后从 .jsonl 重新打开仍完整。
    let confirmed_id = state.cases[2].session_id.clone();
    let session = harness.session(&confirmed_id).unwrap();
    let appended = session.append(EventKind::Notice { level: NoticeLevel::Info, text: "after-crash-continue".into() });
    harness.shutdown();
    drop(session);
    drop(harness);
    drop(store);

    let reopened_store = Arc::new(JsonlStore::new(sessions_dir).unwrap());
    let rt2 = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let reopened_harness = Harness::builder(rt2.handle().clone()).store(reopened_store).build();
    let reopened_session = reopened_harness.session(&confirmed_id).unwrap();
    let events = reopened_session.events();
    assert!(events.iter().any(|ev| ev.seq == appended.seq
        && matches!(&ev.kind, EventKind::Notice { text, .. } if text == "after-crash-continue")));
    let receipt_count = events
        .iter()
        .filter(|ev| matches!(&ev.kind, EventKind::ToolResult { call_id, .. } if call_id == &state.cases[2].call_id))
        .count();
    assert_eq!(receipt_count, 1);
    reopened_harness.shutdown();
    drop(reopened_session);
    drop(reopened_harness);
    drop(rt2);
    rt_parent.shutdown_timeout(Duration::from_secs(2));
    fs::remove_dir_all(&root).unwrap();
}

fn run_locks_child(root: &Path) {
    let data_home = root.join("data-home");
    let paths = AppPaths::at(data_home);
    paths.ensure().unwrap();
    let sessions_dir = paths.sessions_dir();
    let store = JsonlStore::new(sessions_dir).unwrap();
    let session_id = "lock-child-session";
    let meta = serde_json::from_value(json!({
        "id": session_id,
        "title": "lock child",
        "workspace": root,
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
    }))
    .unwrap();
    store.create(&meta).unwrap();
    let writer_guard = store.claim(session_id).unwrap();

    let config_lock =
        OpenOptions::new().create(true).truncate(false).read(true).write(true).open(paths.config_lock_file()).unwrap();
    config_lock.lock().unwrap();

    let schedules_lock_path = paths.schedules_file().with_extension("lock");
    let schedules_lock =
        OpenOptions::new().create(true).truncate(false).read(true).write(true).open(&schedules_lock_path).unwrap();
    schedules_lock.lock().unwrap();

    write_sync(
        &root.join("lock-paths.json"),
        serde_json::to_vec_pretty(&json!({
            "session_lock": paths.sessions_dir().join(format!("{session_id}.lock")),
            "config_lock": paths.config_lock_file(),
            "schedules_lock": schedules_lock_path,
            "session_id": session_id,
        }))
        .unwrap()
        .as_slice(),
    );
    write_sync(&root.join("READY"), b"ready");

    loop {
        std::thread::sleep(Duration::from_secs(5));
        let _ = &writer_guard;
        let _ = (&config_lock, &schedules_lock);
    }
}

#[test]
fn sigkill_cross_process_locks_released_and_scheduler_interrupted() {
    if std::env::var_os(ROLE_ENV).is_some() {
        run_locks_child(&PathBuf::from(std::env::var_os(DIR_ENV).unwrap()));
        return;
    }

    let root = temp_root("locks");
    let data_home = root.join("data-home");
    fs::create_dir_all(&data_home).unwrap();

    // 先在父进程用真实 Task 序列化准备调度清单：一条上次 Running 的任务 + 一条未审阅的高权限任务。
    let now = chrono::Utc::now().timestamp_millis();
    let mut running_task = Task::new("上次运行被强杀的任务", "检查磁盘报告", Schedule::Every { minutes: 60 }, now);
    running_task.id = "task-was-running".into();
    running_task.enabled = false;
    running_task.reviewed_policy = true;
    running_task.permission_mode = PermissionMode::Plan;
    running_task.sandbox_mode = SandboxMode::ReadOnly;
    running_task.last_run = Some(RunRecord {
        id: Some("run-killed-1".into()),
        agent_run_id: None,
        scheduled_for: Some(now - 10_000),
        retry_of: None,
        at: now - 10_000,
        reserved_daily: 0,
        budget_day: None,
        session_id: "lock-child-session".into(),
        status: RunStatus::Running,
        finished_at: None,
        message: String::new(),
        template: None,
        platform_blocked: false,
        commands: None,
    });
    let mut high_priv_task = Task::new("旧高权限任务", "执行高权限操作", Schedule::Every { minutes: 45 }, now);
    high_priv_task.id = "task-high-priv".into();
    high_priv_task.enabled = true;
    high_priv_task.reviewed_policy = false;
    high_priv_task.permission_mode = PermissionMode::Auto;
    high_priv_task.sandbox_mode = SandboxMode::DangerFullAccess;
    high_priv_task.next_run = Some(now + 3_600_000);
    let original_prompts = [running_task.prompt.clone(), high_priv_task.prompt.clone()];
    fs::write(
        data_home.join("schedules.json"),
        serde_json::to_vec_pretty(&json!({ "tasks": [running_task, high_priv_task] })).unwrap(),
    )
    .unwrap();

    let mut guard = spawn_child("locks", "sigkill_cross_process_locks_released_and_scheduler_interrupted", &root);
    wait_for_marker(&mut guard, &root.join("READY"));

    let lock_info: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("lock-paths.json")).unwrap()).unwrap();
    for key in ["session_lock", "config_lock", "schedules_lock"] {
        assert_lock_held_elsewhere(Path::new(lock_info[key].as_str().unwrap()));
    }

    sigkill_and_reap(&mut guard);

    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let paths = AppPaths::at(data_home.clone());

    // 1) 会话锁：<session>.lock 在短超时内可立即 claim 并追加事件。
    let store = JsonlStore::new(paths.sessions_dir()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let writer = loop {
        match store.claim("lock-child-session") {
            Ok(w) => break w,
            Err(e) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(20));
                let _ = e;
            }
            Err(e) => panic!("SIGKILL 后 3 秒内仍拿不到 <session>.lock：{e}"),
        }
    };
    drop(writer);
    store
        .append(
            "lock-child-session",
            &SessionEvent {
                seq: 1,
                ts: chrono::Utc::now(),
                run_id: None,
                kind: EventKind::Notice { level: NoticeLevel::Info, text: "lock-after-kill".into() },
            },
        )
        .unwrap();
    assert!(matches!(store.writer_state("lock-child-session"), djg_core::store::WriterState::Free));

    // 2) config.lock：ConfigStore 在短超时内可正常拿锁并完成一次 update（open_lock_file + lock_with_grace）。
    let config = djg_plugins::config::ConfigStore::open(paths.clone());
    let update_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match config.update(|c| c.agent.max_steps = 77) {
            Ok(()) => break,
            Err(_e) if Instant::now() < update_deadline => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("SIGKILL 后 config.lock 仍不可用：{e}"),
        }
    }
    assert_eq!(config.get().agent.max_steps, 77);
    assert!(paths.config_version_file().is_file(), "首次 update 触发配置分片迁移");

    // 3) schedules.lock + 调度器重启恢复：start() 内部 500ms 拿锁宽限，拿到锁后 open() 修正 Running 与高权限规则。
    let harness = Harness::builder(rt.handle().clone()).build();
    let workbench = Workbench::open(&paths);
    let scheduler = Scheduler::new(harness.clone(), config.clone(), workbench.clone());
    scheduler.start();
    assert!(scheduler.storage_error().is_none(), "调度锁应立即获取成功：{:?}", scheduler.storage_error());

    let recovered_running = scheduler.get("task-was-running").expect("running task still exists");
    let last_run = recovered_running.last_run.unwrap();
    assert_eq!(last_run.status, RunStatus::Interrupted, "上次 Running 必须在重启后改为 Interrupted");
    assert!(last_run.finished_at.is_some(), "Interrupted 必须补上结束时间");
    assert!(!last_run.message.is_empty(), "Interrupted 必须写明原因");
    assert_eq!(recovered_running.prompt, original_prompts[0]);

    let recovered_high_priv = scheduler.get("task-high-priv").expect("high priv task still exists");
    assert!(!recovered_high_priv.enabled, "未审阅 Auto 高权限任务必须停用");
    assert!(recovered_high_priv.next_run.is_none());
    assert_eq!(recovered_high_priv.prompt, original_prompts[1]);
    assert_eq!(recovered_high_priv.schedule, Schedule::Every { minutes: 45 });
    assert_eq!(recovered_high_priv.permission_mode, PermissionMode::Auto);

    // 持久化文件里同步落盘了 Interrupted。
    let on_disk: serde_json::Value = serde_json::from_slice(&fs::read(paths.schedules_file()).unwrap()).unwrap();
    let saved_tasks = on_disk["tasks"].as_array().unwrap();
    let saved_run = saved_tasks.iter().find(|t| t["id"] == "task-was-running").unwrap();
    assert_eq!(saved_run["last_run"]["status"], "interrupted");

    scheduler.stop();
    drop(scheduler);
    harness.shutdown();
    drop(harness);
    drop(workbench);
    drop(config);
    drop(store);
    rt.shutdown_timeout(Duration::from_secs(2));
    fs::remove_dir_all(&root).unwrap();
}
