use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::NaiveTime;
use djg_core::schedule::{RunRecord, RunStatus, Schedule, SkipKind, Task, WorkflowMember};
use djg_core::{
    EventKind, Harness, HarnessProfile, ModelRef, PermissionMode, ProviderConfig, ProviderDirectory, RuntimeSettings,
    SandboxMode, ToolKind,
};
use djg_plugins::permission::ToolRules;
use djg_plugins::scheduler::{Scheduler, report_is_read_only, run_reservation};
use djg_plugins::{AppPaths, AppPlugin, AppPlugins, ConfigStore, default_plugins};
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-sched-c-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct ProviderDirMock {
    providers: Mutex<Vec<ProviderConfig>>,
}

impl ProviderDirectory for ProviderDirMock {
    fn providers(&self) -> Vec<ProviderConfig> {
        self.providers.lock().unwrap().clone()
    }
}

struct Rig {
    tmp: TempDir,
    harness: Harness,
    config: Arc<ConfigStore>,
    workbench: Arc<djg_plugins::workbench::Workbench>,
    scheduler: Scheduler,
}

impl Rig {
    fn new(tag: &str) -> Self {
        Self::with_providers(tag, Arc::new(ProviderDirMock { providers: Mutex::new(Vec::new()) }))
    }

    fn with_providers(tag: &str, dir: Arc<dyn ProviderDirectory>) -> Self {
        let tmp = TempDir::new(tag);
        let paths = AppPaths::at(tmp.0.clone());
        paths.ensure().unwrap();
        let config = ConfigStore::open(paths);
        let workbench = djg_plugins::workbench::Workbench::in_memory();
        let harness = Harness::builder(tokio::runtime::Handle::current())
            .providers(dir)
            .settings(|| RuntimeSettings { auto_title: false, max_retries: 0, ..Default::default() })
            .build();
        let scheduler = Scheduler::new(harness.clone(), config.clone(), workbench.clone());
        Self { tmp, harness, config, workbench, scheduler }
    }

    fn write_schedules(&self, value: &Value) {
        let file = self.config.paths().schedules_file();
        std::fs::write(file, serde_json::to_vec_pretty(value).unwrap()).unwrap();
    }

    fn ro_task(&self, name: &str, ws: &Path) -> Task {
        let mut t = Task::new(name, format!("检查 {name}"), Schedule::Every { minutes: 60 }, now_ms());
        t.workspace = Some(ws.to_string_lossy().into_owned());
        t.permission_mode = PermissionMode::Plan;
        t.sandbox_mode = SandboxMode::ReadOnly;
        t.allow_network = false;
        t
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.scheduler.stop();
        self.harness.shutdown();
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn record(status: RunStatus) -> RunRecord {
    RunRecord {
        id: Some(djg_core::new_id()),
        scheduled_for: None,
        retry_of: None,
        at: 1000,
        reserved_daily: 0,
        budget_day: None,
        session_id: String::new(),
        agent_run_id: None,
        status,
        finished_at: Some(2000),
        message: String::new(),
        template: None,
        platform_blocked: false,
        commands: None,
    }
}

fn noop_plugin(id: &'static str, deps: &'static [&'static str]) -> AppPlugin {
    AppPlugin::new(id, |b, _| Ok(b)).requires(deps)
}

#[test]
fn 调度纯函数预算预留只读判定边界() {
    assert_eq!(run_reservation(0), 0);
    assert_eq!(run_reservation(1), 1);
    assert_eq!(run_reservation(49_999), 49_999);
    assert_eq!(run_reservation(50_000), 50_000);
    assert_eq!(run_reservation(199_999), 50_000);
    assert_eq!(run_reservation(200_000), 50_000);
    assert_eq!(run_reservation(400_000), 100_000);
    assert_eq!(run_reservation(1_000_000), 250_000);
    assert_eq!(run_reservation(u64::MAX), u64::MAX / 4);

    let mut t = Task::new("t", "p", Schedule::Every { minutes: 5 }, 0);
    assert!(!report_is_read_only(&t), "未确认 reviewed_policy 不算");
    t.reviewed_policy = true;
    assert!(report_is_read_only(&t));
    let mut m1 = t.clone();
    m1.permission_mode = PermissionMode::Auto;
    let mut m2 = t.clone();
    m2.sandbox_mode = SandboxMode::WorkspaceWrite;
    let mut m3 = t.clone();
    m3.allow_network = true;
    for bad in [m1, m2, m3] {
        assert!(!report_is_read_only(&bad));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reported_in_notes失败与平台拦截与组批归属规则() {
    let rig = Rig::new("notes");
    let t = rig.ro_task("t", &rig.tmp.0);
    let failed = record(RunStatus::Failed);
    assert!(rig.scheduler.reported_in_notes(&t, &failed));

    let mut done = record(RunStatus::Done);
    assert!(!rig.scheduler.reported_in_notes(&t, &done));
    done.platform_blocked = true;
    assert!(rig.scheduler.reported_in_notes(&t, &done));

    let mut grouped_done = record(RunStatus::Done);
    grouped_done.scheduled_for = Some(123);
    let mut grouped_task = t.clone();
    grouped_task.workflow = Some(WorkflowMember::new("g1", "g"));
    assert!(rig.scheduler.reported_in_notes(&grouped_task, &grouped_done));

    let manual_done = record(RunStatus::Done);
    assert!(!rig.scheduler.reported_in_notes(&grouped_task, &manual_done), "手动运行 scheduled_for 为空不重复弹通知");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 调度器启动落盘兼容迁移与运行中断修复与未知字段忽略() {
    let rig = Rig::new("migrate");
    assert!(rig.scheduler.upsert(Task::new("a", "b", Schedule::Every { minutes: 5 }, now_ms())).is_err());

    let future_next = now_ms() + 3_600_000;
    let legacy_auto = json!({
        "id": "legacy-auto",
        "name": "旧自动任务",
        "prompt": "p",
        "enabled": true,
        "schedule": {"kind": "every", "minutes": 60},
        "next_run": future_next
    });
    let legacy_plan = json!({
        "id": "legacy-plan",
        "name": "旧计划任务",
        "prompt": "p",
        "enabled": true,
        "schedule": {"kind": "every", "minutes": 60},
        "permission_mode": "plan",
        "sandbox_mode": "read-only",
        "next_run": future_next,
        "legacy_unknown_key": {"x": 1},
        "recent_skips": [{"at": 1, "reason": "old"}]
    });
    let mut cr_task = Task::new("崩过", "p", Schedule::Every { minutes: 30 }, 1000);
    cr_task.id = "crashed".into();
    cr_task.permission_mode = PermissionMode::Plan;
    cr_task.sandbox_mode = SandboxMode::ReadOnly;
    cr_task.reviewed_policy = true;
    cr_task.enabled = true;
    cr_task.next_run = Some(future_next);
    let mut running_rec = record(RunStatus::Running);
    running_rec.finished_at = None;
    cr_task.last_run = Some(running_rec);
    let crashed = serde_json::to_value(&cr_task).unwrap();
    rig.write_schedules(
        &json!({"tasks": [legacy_auto, legacy_plan, crashed], "daily_budget": {"day": "2026-12-31", "reserved": 123}}),
    );

    rig.scheduler.start();
    assert_eq!(rig.scheduler.storage_error(), None, "{:?}", rig.scheduler.storage_error());
    assert_eq!(rig.scheduler.list().len(), 3);

    let la = rig.scheduler.get("legacy-auto").unwrap();
    assert_eq!(la.permission_mode, PermissionMode::Auto, "缺 permission_mode 的旧记录默认 auto");
    assert!(la.catch_up, "缺 catch_up 的旧记录默认 true");
    assert!(!la.enabled && la.next_run.is_none(), "未确认权限的 auto 任务启动时自动停用");
    assert!(!la.reviewed_policy);

    let lp = rig.scheduler.get("legacy-plan").unwrap();
    assert!(lp.enabled, "plan 模式旧任务不因 reviewed_policy=false 被停用");
    assert_eq!(lp.next_run, Some(future_next));
    assert_eq!(lp.recent_skips.len(), 1);
    assert_eq!(lp.recent_skips[0].kind, None);

    let cr = rig.scheduler.get("crashed").unwrap();
    assert_eq!(cr.last_run.as_ref().unwrap().status, RunStatus::Interrupted);
    assert!(cr.last_run.as_ref().unwrap().finished_at.is_some());
    assert!(!cr.is_running());
    rig.scheduler.remove("crashed").unwrap();

    let disk_bytes = std::fs::read(rig.config.paths().schedules_file()).unwrap();
    let disk_str = String::from_utf8_lossy(&disk_bytes);
    assert!(disk_str.contains("daily_budget"));
    assert!(!disk_str.contains("legacy_unknown_key"), "未知旧字段不落回新文件");
    assert!(rig.scheduler.get("legacy-auto").is_some());
    rig.scheduler.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn upsert校验去重保留历史与next_run规则及set_enabled边界() {
    let rig = Rig::new("upsert");
    rig.scheduler.start();
    let rev0 = rig.scheduler.revision();

    for mut bad in [
        Task::new("  ", "p", Schedule::Every { minutes: 5 }, 123),
        Task::new("n", "  ", Schedule::Every { minutes: 5 }, 123),
        Task::new("n", "p", Schedule::Every { minutes: 0 }, 123),
        Task::new("n", "p", Schedule::Daily { hour: 24, minute: 0 }, 123),
        Task::new("n", "p", Schedule::Weekly { days: vec![], hour: 9, minute: 0 }, 123),
        Task::new("n", "p", Schedule::Weekly { days: vec![8], hour: 9, minute: 0 }, 123),
        Task::new("n", "p", Schedule::Monthly { day: 32, hour: 9, minute: 0 }, 123),
        Task::new("n", "p", Schedule::Cron { expr: "not a cron".into() }, 123),
    ] {
        bad.id = "bad".into();
        assert!(rig.scheduler.upsert(bad).is_err());
    }
    assert!(rig.scheduler.list().is_empty() && rig.scheduler.revision() == rev0, "校验失败不改清单也不加 revision");

    let past_once = Task::new("past", "p", Schedule::Once { at: now_ms() - 10_000 }, 1000);
    assert!(rig.scheduler.upsert(past_once.clone()).is_err(), "已过期一次性任务启用时拒绝");
    let mut disabled_past = past_once.clone();
    disabled_past.enabled = false;
    rig.scheduler.upsert(disabled_past.clone()).unwrap();
    assert_eq!(rig.scheduler.get(&past_once.id).unwrap().next_run, None);

    let mut t = Task::new("  原始名  ", "  原始提示  ", Schedule::Every { minutes: 30 }, 55_555);
    t.id = "keep-id".into();
    rig.scheduler.upsert(t).unwrap();
    let first = rig.scheduler.get("keep-id").unwrap();
    assert_eq!(first.name, "原始名");
    assert_eq!(first.prompt, "原始提示");
    assert!(first.reviewed_policy);
    assert_eq!(first.created_at, 55_555);
    assert_eq!(rig.scheduler.list().iter().filter(|x| x.id == "keep-id").count(), 1);

    let mut edit = first.clone();
    edit.name = "新名字".into();
    edit.prompt = "新提示".into();
    edit.created_at = 999_999;
    edit.last_run = Some(record(RunStatus::Done));
    rig.scheduler.upsert(edit).unwrap();
    let edited = rig.scheduler.get("keep-id").unwrap();
    assert_eq!(edited.created_at, 55_555, "编辑保留原 created_at");
    assert_eq!(edited.next_run, first.next_run, "只改名字提示词不动已排定的下一次");
    assert!(edited.last_run.is_none(), "沿用库里旧 last_run 而非入参伪造");

    let mut resched = edited.clone();
    resched.schedule = Schedule::Every { minutes: 45 };
    rig.scheduler.upsert(resched).unwrap();
    assert_ne!(rig.scheduler.get("keep-id").unwrap().next_run, first.next_run, "改了 schedule 重算下一次");

    assert!(rig.scheduler.set_enabled("missing-id", true).is_err());
    rig.scheduler.set_enabled("keep-id", false).unwrap();
    assert!(!rig.scheduler.get("keep-id").unwrap().enabled);
    assert_eq!(rig.scheduler.get("keep-id").unwrap().next_run, None);

    rig.scheduler.upsert(disabled_past).unwrap();
    assert!(rig.scheduler.set_enabled(&past_once.id, true).is_err(), "过期 Once 不能重新启用");
    assert!(!rig.scheduler.get(&past_once.id).unwrap().enabled);

    rig.scheduler.remove("not-there").unwrap();
    rig.scheduler.remove("keep-id").unwrap();
    assert!(rig.scheduler.get("keep-id").is_none());
    assert!(!rig.scheduler.has_active());
    rig.scheduler.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 检查组group_daily原子校验与改时间限制及解散拆分() {
    let rig = Rig::new("group");
    rig.scheduler.start();
    let w1 = rig.tmp.0.join("w1");
    let w2 = rig.tmp.0.join("w2");
    let w3 = rig.tmp.0.join("w3");
    for w in [&w1, &w2, &w3] {
        std::fs::create_dir_all(w).unwrap();
    }

    let t1 = rig.ro_task("t1", &w1);
    let t2 = rig.ro_task("t2", &w2);
    let mut t_net = rig.ro_task("net", &w3);
    t_net.allow_network = true;
    let mut dup_ws = rig.ro_task("dup", &w1);
    dup_ws.workspace = Some(format!("{}/.", w1.display()));

    for t in [t1.clone(), t2.clone(), t_net.clone(), dup_ws.clone()] {
        rig.scheduler.upsert(t).unwrap();
    }
    let time = NaiveTime::from_hms_opt(9, 15, 0).unwrap();
    assert!(rig.scheduler.group_daily("".into(), time, &[t1.id.clone(), t2.id.clone()]).is_err());
    assert!(rig.scheduler.group_daily("g".into(), time, std::slice::from_ref(&t1.id)).is_err());
    assert!(rig.scheduler.group_daily("g".into(), time, &[t1.id.clone(), "ghost".into()]).is_err());
    assert!(rig.scheduler.group_daily("g".into(), time, &[t1.id.clone(), t_net.id.clone()]).is_err());
    assert!(rig.scheduler.group_daily("g".into(), time, &[t1.id.clone(), dup_ws.id.clone()]).is_err());
    assert!(rig.scheduler.get(&t1.id).unwrap().workflow.is_none(), "失败建组必须原子回滚");
    assert!(rig.scheduler.get(&dup_ws.id).unwrap().workflow.is_none());

    let missing_ws = rig.ro_task("missing-ws", &rig.tmp.0.join("does-not-exist"));
    rig.scheduler.upsert(missing_ws.clone()).unwrap();
    assert!(rig.scheduler.group_daily("g".into(), time, &[t1.id.clone(), missing_ws.id.clone()]).is_err());

    rig.scheduler.group_daily("  晨检  ".into(), time, &[t1.id.clone(), t2.id.clone()]).unwrap();
    let g1 = rig.scheduler.get(&t1.id).unwrap();
    let g2 = rig.scheduler.get(&t2.id).unwrap();
    assert_eq!(g1.workflow.as_ref().unwrap().id, g2.workflow.as_ref().unwrap().id);
    assert_eq!(g1.workflow.as_ref().unwrap().name, "晨检");
    assert_eq!(g1.schedule, Schedule::Daily { hour: 9, minute: 15 });
    let group_id = g1.workflow.clone().unwrap().id;

    assert!(rig.scheduler.group_daily("again".into(), time, &[t1.id.clone(), t2.id.clone()]).is_err());

    let mut edit_time = rig.scheduler.get(&t1.id).unwrap();
    edit_time.schedule = Schedule::Every { minutes: 90 };
    assert!(rig.scheduler.upsert(edit_time).is_err(), "组成员不能直接改时间");
    let mut edit_perm = rig.scheduler.get(&t1.id).unwrap();
    edit_perm.allow_network = true;
    assert!(rig.scheduler.upsert(edit_perm).is_err(), "组成员不能改成联网");
    let mut edit_name = rig.scheduler.get(&t1.id).unwrap();
    edit_name.name = "新组员名".into();
    rig.scheduler.upsert(edit_name).unwrap();

    rig.scheduler.detach_from_group(&t1.id).unwrap();
    assert!(rig.scheduler.get(&t1.id).unwrap().workflow.is_none());
    assert!(rig.scheduler.get(&t2.id).unwrap().workflow.is_some());
    assert!(rig.scheduler.detach_from_group("missing").is_err());

    rig.scheduler.dissolve_group(&group_id).unwrap();
    assert!(rig.scheduler.list().iter().all(|t| t.workflow.is_none()));
    rig.scheduler.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 损坏清单保留原文件与多实例文件锁互斥后retry_storage接管() {
    let rig = Rig::new("corrupt");
    let file = rig.config.paths().schedules_file();
    std::fs::write(&file, b"{broken json").unwrap();
    rig.scheduler.start();
    assert!(rig.scheduler.storage_error().is_some());
    assert!(rig.scheduler.list().is_empty());
    assert!(rig.scheduler.upsert(Task::new("x", "y", Schedule::Every { minutes: 5 }, 1)).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{broken json", "损坏文件不被覆盖");
    rig.scheduler.stop();
    drop(rig);

    let rig_a = Rig::new("lock");
    let sched_a = Scheduler::new(rig_a.harness.clone(), rig_a.config.clone(), rig_a.workbench.clone());
    sched_a.start();
    assert_eq!(sched_a.storage_error(), None);

    let sched_b = Scheduler::new(rig_a.harness.clone(), rig_a.config.clone(), rig_a.workbench.clone());
    sched_b.start();
    assert!(sched_b.storage_error().is_some(), "第二个实例抢不到锁");
    assert!(sched_b.upsert(Task::new("b", "p", Schedule::Every { minutes: 10 }, 1)).is_err());
    sched_b.retry_storage();
    assert!(sched_b.storage_error().is_some());

    sched_a.stop();
    drop(sched_a);
    let deadline = Instant::now() + Duration::from_secs(3);
    while sched_b.storage_error().is_some() && Instant::now() < deadline {
        sched_b.retry_storage();
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(sched_b.storage_error(), None, "持有者释放后 retry_storage 能接管");
    sched_b.upsert(Task::new("b", "p", Schedule::Every { minutes: 10 }, 1)).unwrap();
    assert_eq!(sched_b.list().len(), 1);
    sched_b.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 错过触发且不补跑合并为skip记录不启动任何模型或命令() {
    let rig = Rig::new("missed");
    let now = now_ms();
    let mut t = rig.ro_task("missed", &rig.tmp.0);
    t.catch_up = false;
    t.enabled = true;
    t.reviewed_policy = true;
    t.next_run = Some(now - 10 * 60_000);
    rig.write_schedules(&json!({"tasks": [t], "daily_budget": {"day": "", "reserved": 0}}));

    rig.scheduler.start();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let cur = rig.scheduler.get(&t.id).unwrap();
        if cur.recent_skips.len() == 1 {
            assert_eq!(cur.recent_skips[0].kind, Some(SkipKind::Missed));
            assert!(cur.last_skip.is_some());
            assert!(cur.next_run.is_some_and(|n| n > now), "跳过后排定下一次未来时间");
            assert!(cur.last_run.is_none(), "未补跑就没有新运行记录");
            break;
        }
        assert!(Instant::now() < deadline, "2s 内应记录错过跳过: {cur:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let disk: Value = serde_json::from_slice(&std::fs::read(rig.config.paths().schedules_file()).unwrap()).unwrap();
    assert_eq!(disk["tasks"][0]["recent_skips"][0]["kind"], "missed");
    rig.scheduler.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_blocker重试前置条件与会话副作用证明() {
    let rig = Rig::new("retry");
    rig.scheduler.start();

    let mut prev = record(RunStatus::Failed);
    prev.id = Some("run-old".into());
    prev.session_id = String::new();
    let mut task = rig.ro_task("rt", &rig.tmp.0);
    task.id = "task-rt".into();
    task.reviewed_policy = true;
    task.last_run = Some(prev.clone());

    assert_eq!(rig.scheduler.retry_blocker(&task, &prev), None, "断网只读且开会话前失败可重试");

    let mut no_id = prev.clone();
    no_id.id = None;
    assert!(rig.scheduler.retry_blocker(&task, &no_id).is_some(), "无记录 id 太旧不重试");

    let done_prev = record(RunStatus::Done);
    assert!(rig.scheduler.retry_blocker(&task, &done_prev).is_some());

    let mut different_task = task.clone();
    different_task.last_run = Some(record(RunStatus::Failed));
    assert!(rig.scheduler.retry_blocker(&different_task, &prev).is_some(), "不是最新那次运行记录不重试");

    let mut net_task = task.clone();
    net_task.allow_network = true;
    assert!(rig.scheduler.retry_blocker(&net_task, &prev).is_some(), "权限不再断网只读不重试");

    let mut missing_session_prev = prev.clone();
    missing_session_prev.session_id = "session-does-not-exist-at-all".into();
    assert!(rig.scheduler.retry_blocker(&task, &missing_session_prev).is_some());

    let ws = rig.tmp.0.join("sess-ws");
    std::fs::create_dir_all(&ws).unwrap();
    let session = rig.harness.new_session(ws).unwrap();
    let mut clean_prev = prev.clone();
    clean_prev.session_id = session.id.clone();
    task.last_run = Some(clean_prev.clone());
    assert_eq!(rig.scheduler.retry_blocker(&task, &clean_prev), None, "会话无任何副作用证据可重试");

    session.append(EventKind::ToolCall {
        call_id: "cmd1".into(),
        name: "bash".into(),
        arguments: json!({"command": "ls"}),
        tool_kind: ToolKind::Execute,
        summary: String::new(),
    });
    assert!(rig.scheduler.retry_blocker(&task, &clean_prev).is_some(), "会话里出现过 Execute 调用就不能自动重试");
    rig.scheduler.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recipient_changed接收方地址变更触发重新确认门槛() {
    let model_dir = Arc::new(ProviderDirMock {
        providers: Mutex::new(vec![
            serde_json::from_value(json!({
                "id": "prov", "name": "prov", "protocol": "openai-chat", "base_url": "http://127.0.0.1:1111/v1",
                "api_key": "k", "models": [{"id": "mod"}]
            }))
            .unwrap(),
        ]),
    });
    let rig = Rig::with_providers("recipient", model_dir.clone());
    rig.scheduler.start();

    let mut t = Task::new("rt", "p", Schedule::Every { minutes: 30 }, now_ms());
    t.model = Some(ModelRef::new("prov", "mod"));
    rig.scheduler.upsert(t).unwrap();
    let stored = rig.scheduler.list().into_iter().next().unwrap();
    assert!(stored.reviewed_recipient.is_some(), "upsert 记录接收方指纹");
    assert!(!rig.scheduler.recipient_changed(&stored));

    model_dir.providers.lock().unwrap()[0].base_url = "http://127.0.0.1:2222/v1".into();
    assert!(rig.scheduler.recipient_changed(&stored), "base_url 变了接收方改变");
    rig.scheduler.stop();
}

#[test]
fn 插件集_add_replace_remove_order与依赖环和缺失依赖规则() {
    let mut set: AppPlugins = AppPlugins::default();
    for bad in ["", "  ", " a", "a ", "a\tb", "a\nb"] {
        assert!(set.add(AppPlugin::new(bad, |b, _| Ok(b))).is_err(), "非法插件名 {bad:?}");
    }
    set.add(AppPlugin::new("b", |b, _| Ok(b)).requires(&["a"])).unwrap();
    set.add(AppPlugin::new("c", |b, _| Ok(b))).unwrap();
    assert!(set.add(noop_plugin("c", &[])).is_err(), "重名拒绝");
    set.add(AppPlugin::new("a", |b, _| Ok(b))).unwrap();
    assert_eq!(set.order().unwrap(), ["c", "a", "b"], "每次选最早注册且依赖齐全的插件");

    let mut replaced = set;
    assert!(replaced.replace(noop_plugin("missing", &[])).is_err(), "replace 不存在的名字报错不插入");
    replaced.replace(AppPlugin::new("b", |b, _| Ok(b)).requires(&["c"])).unwrap();
    assert_eq!(replaced.order().unwrap(), ["c", "b", "a"], "replace 保留位置槽位并应用新 requires");
    assert!(replaced.remove("missing").is_err());
    replaced.remove("c").unwrap();
    assert!(replaced.order().is_err(), "删掉仍被依赖的插件后 order 报错");

    let mut cyc: AppPlugins = AppPlugins::default();
    cyc.add(noop_plugin("x", &["y"])).unwrap();
    cyc.add(noop_plugin("y", &["x"])).unwrap();
    assert!(cyc.order().is_err(), "循环依赖报错");

    let mut self_dep: AppPlugins = AppPlugins::default();
    self_dep.add(noop_plugin("self", &["self"])).unwrap();
    assert!(self_dep.order().is_err(), "自依赖报错");

    let mut missing_dep: AppPlugins = AppPlugins::default();
    missing_dep.add(noop_plugin("m", &["ghost"])).unwrap();
    assert!(missing_dep.order().is_err(), "缺依赖报错");
}

#[test]
fn 默认插件顺序依赖完整与configure_profile校验和一次性约束() {
    let mut defaults = default_plugins();
    let order = defaults.order().unwrap();
    let pos = |list: &[&'static str], name: &str| list.iter().position(|x| *x == name).unwrap();
    for llm in ["llm.openai-chat", "llm.openai-responses", "llm.anthropic", "llm.gemini"] {
        assert!(order.contains(&llm), "{llm} 在默认插件集中");
    }
    assert!(pos(&order, "sandbox") < pos(&order, "tools.shell"));
    assert!(pos(&order, "project.context") < pos(&order, "workspace"));
    assert!(pos(&order, "sessions") < pos(&order, "history.search"));
    assert!(defaults.add(noop_plugin("sessions", &[])).is_err());

    let mut bad = HarnessProfile::builtin_plan_execute_verify();
    bad.driver = Some("unknown-driver".into());
    assert!(djg_plugins::plugins::configure_profile(&mut defaults, bad).is_err());
    assert!(!defaults.order().unwrap().contains(&"access.tools"), "profile 校验失败前不写入任何插件");

    let mut custom = HarnessProfile::builtin_plan_execute_verify();
    custom.name = "custom".into();
    custom.allow_tools = Some(BTreeSet::from(["read".to_string()]));
    djg_plugins::plugins::configure_profile(&mut defaults, custom.clone()).unwrap();
    let after = defaults.order().unwrap();
    assert!(after.contains(&"access.tools") && after.contains(&"profile.limits"));
    assert!(pos(&after, "settings") < pos(&after, "profile.limits"));
    assert!(
        djg_plugins::plugins::configure_profile(&mut defaults, custom).is_err(),
        "同集合二次 configure_profile 因 access.tools 重名失败"
    );

    let mut rules_set: AppPlugins = AppPlugins::default();
    rules_set.add(ToolRules::default().plugin()).unwrap();
    assert!(rules_set.add(ToolRules::default().plugin()).is_err());

    let mut rev_plugins = default_plugins();
    let mut rev = HarnessProfile::builtin_reviewer();
    rev.max_steps = Some(3);
    djg_plugins::plugins::configure_profile(&mut rev_plugins, rev).unwrap();
    let rev_order = rev_plugins.order().unwrap();
    assert!(rev_order.contains(&"driver.reviewer"));
    assert!(pos(&rev_order, "settings") < pos(&rev_order, "profile.limits"));
}
