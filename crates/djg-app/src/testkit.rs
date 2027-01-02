//! 界面测试的脚手架：在临时目录里起一个真正的引擎（不碰真实的 `~/.dajieguo`），
//! 在 GPUI 的无头测试窗口里把视图画出来。

use std::path::{Path, PathBuf};

use chrono::{Local, NaiveTime, TimeDelta, TimeZone};
use djg_core::schedule::{RunRecord, RunStatus, Schedule, Task, WorkflowMember};
use djg_plugins::{App as Core, AppPaths};
use gpui_kit::component::WindowExt as _;
use gpui_kit::{AnyWindowHandle, App, AppContext as _, Entity, Render, TestAppContext, Window, px, size};

/// 临时数据目录和它上面的引擎运行时；离开作用域就清掉。
pub struct Rig {
    _runtime: tokio::runtime::Runtime,
    pub dir: PathBuf,
}

impl Drop for Rig {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

/// 先把任务（以及可选的初始 `config.toml`）写进临时数据目录，再起引擎、让调度器读进来（任务的下一次都排在明天，不会自己跑起来）。
pub fn boot_with_config(tasks: &[Task], config_toml: Option<&str>) -> (Rig, Core) {
    let dir = std::env::temp_dir().join(djg_core::new_id());
    let paths = AppPaths::at(dir.clone());
    paths.ensure().expect("create the data directory");
    let text = serde_json::to_vec_pretty(&serde_json::json!({ "tasks": tasks })).expect("serialize tasks");
    std::fs::write(paths.schedules_file(), text).expect("write schedules.json");
    if let Some(config_toml) = config_toml {
        std::fs::write(paths.config_file(), config_toml).expect("write config.toml");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().expect("runtime");
    let core = djg_plugins::boot_at(paths, runtime.handle().clone());
    core.schedules.start();
    (Rig { _runtime: runtime, dir }, core)
}

/// 先把任务写进 `schedules.json`，再起引擎、让调度器读进来（任务的下一次都排在明天，不会自己跑起来）。
pub fn boot(tasks: &[Task]) -> (Rig, Core) {
    boot_with_config(tasks, None)
}

/// 今天本地时间 `hour` 点整（毫秒）。
pub fn today_at(hour: u32) -> i64 {
    let naive = Local::now().date_naive().and_time(NaiveTime::from_hms_opt(hour, 0, 0).expect("valid hour"));
    Local.from_local_datetime(&naive).earliest().expect("local time exists").timestamp_millis()
}

/// 一个每天 9 点的断网只读检查任务。`group` 不空就已经在这个检查组里。
pub fn task(name: &str, workspace: &Path, group: Option<&str>) -> Task {
    let mut task = Task::new(name, "check", Schedule::Daily { hour: 9, minute: 0 }, today_at(8));
    task.id = format!("task-{name}");
    task.workspace = Some(workspace.to_string_lossy().into_owned());
    task.reviewed_policy = true;
    task.next_run = Some(today_at(9) + TimeDelta::days(1).num_milliseconds());
    task.workflow = group.map(|name| WorkflowMember::new(format!("group-{name}"), name));
    task
}

/// 今天 9 点计划、已经有了结局的一次运行。
pub fn run(id: &str, status: RunStatus, session: &str, message: &str) -> RunRecord {
    RunRecord {
        id: Some(id.to_owned()),
        scheduled_for: Some(today_at(9)),
        retry_of: None,
        at: today_at(9) + 1_000,
        reserved_daily: 0,
        budget_day: None,
        session_id: session.to_owned(),
        agent_run_id: None,
        status,
        finished_at: Some(today_at(9) + 60_000),
        message: message.to_owned(),
        template: None,
        platform_blocked: false,
        commands: None,
    }
}

/// 在测试平台上开一个窗口（和正式窗口一样，内容外面包着 Root，对话框、提示条才有地方放）。
pub fn open<V: Render>(
    cx: &mut TestAppContext,
    build: impl FnOnce(&mut Window, &mut App) -> Entity<V>,
) -> (AnyWindowHandle, Entity<V>) {
    // gpui_kit::open_window 改为异步且要求 'static 闭包；测试里沿用同步窗口并包同一层 Base Root。
    let mut content = None;
    let window = cx.open_window(size(px(900.), px(700.)), |window, cx| {
        let view = build(window, cx);
        content = Some(view.clone());
        gpui_kit::base::Root::new(view, window, cx)
    });
    (window.into(), content.expect("open a test window"))
}

/// 把窗口完整地画一帧：布局、绘制里有 panic 会在这里暴露。
pub fn draw(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx)).expect("window is open");
}

/// 窗口里有没有弹着的对话框。
pub fn dialog_open(cx: &mut TestAppContext, window: AnyWindowHandle) -> bool {
    cx.update_window(window, |_, window, cx| window.has_active_dialog(cx)).expect("window is open")
}

/// 在弹着的确认框上点「确定」（和按回车是同一条路：对话框收到「确认」这个动作）。
pub fn accept_dialog(cx: &mut TestAppContext, window: AnyWindowHandle) {
    assert!(dialog_open(cx, window), "there is a dialog to confirm");
    draw(cx, window);
    cx.update_window(window, |_, window, cx| {
        window.dispatch_action(Box::new(gpui_kit::component::dialog::Confirm { secondary: false }), cx)
    })
    .expect("window is open");
    cx.run_until_parked();
}

/// 窗口里现在有几条提示。
pub fn toasts(cx: &mut TestAppContext, window: AnyWindowHandle) -> usize {
    cx.update_window(window, |_, window, cx| window.notifications(cx).len()).expect("window is open")
}

/// 一个临时的 Git 仓库（`app/`，分支 `main`，有一次提交）；用完整个目录一起删掉。
pub struct Repo {
    pub parent: PathBuf,
    pub dir: PathBuf,
}

impl Drop for Repo {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.parent).ok();
    }
}

impl Repo {
    /// 没装 git 的机器上是 `None`，测试跳过。
    pub fn new() -> Option<Repo> {
        std::process::Command::new("git").arg("--version").output().ok()?;
        let parent = std::env::temp_dir().join(djg_core::new_id());
        let dir = parent.join("app");
        std::fs::create_dir_all(&dir).expect("create the repository directory");
        git(&dir, &["init", "-q", "-b", "main"]);
        // `core.autocrlf` 一定要关：Windows 上的 Git 默认会把检出的文件换成 CRLF，测试里写什么就该读到什么
        for (key, value) in [
            ("user.name", "tester"),
            ("user.email", "tester@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            git(&dir, &["config", key, value]);
        }
        write(&dir.join("a.txt"), "one\n");
        commit_all(&dir, "init");
        Some(Repo { parent, dir })
    }
}

/// 在 `dir` 里跑一条 git，失败就 panic；返回去掉首尾空白的输出。
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git").current_dir(dir).args(args).output().expect("run git");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// 写一个文件（缺的上级目录一起建）。
pub fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("a file has a parent")).expect("create the parent directory");
    std::fs::write(path, text).expect("write the file");
}

pub fn commit_all(dir: &Path, message: &str) {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", message]);
}
