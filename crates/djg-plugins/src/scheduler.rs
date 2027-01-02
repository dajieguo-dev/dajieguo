//! 定时任务的调度：任务清单存在 `~/.dajieguo/schedules.json`，一个后台循环在最近的下一次运行之前睡着，
//! 到点（或清单有了变化）就醒来看一眼，开一个新会话（带小钟标记）把提示词交给 Agent，做完把结果记回任务上。
//!
//! 只在应用进程活着、电脑醒着的时候运行：错过的时间点按任务自己的设置，要么回来补跑一次，要么跳过。

use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use chrono::{Local, Utc};
use djg_core::report::{self, CommandCount, SessionFacts};
use djg_core::runstate::{self, RunDigest};
use djg_core::schedule::{RunRecord, RunStatus, Schedule, SkipKind, SkippedRun, Task, WorkflowMember};
use djg_core::template::Expansion;
use djg_core::{Harness, HarnessEvent, Part, SendMode, Session, SessionPatch};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::config::ConfigStore;
use crate::workbench::Workbench;
use crate::workbench::notify::{Notification, RetryClaim};
use crate::workbench::runs::{RunOrigin, RunRow};

/// 有到点的任务在等空位、或有排着队的事没处理完时，隔多久再看一次。
const TICK: Duration = Duration::from_secs(10);
/// 晚了这么久还没跑上，就算「错过」了（电脑睡着、软件没开），要不要补跑看任务自己的设置。
const LATE_GRACE_MS: i64 = 2 * 60_000;
/// 两次到点之间最多睡多久。系统睡着的时候计时器也跟着停，醒来以后最多还要再等这么久才会看到到点的任务，
/// 所以它得明显短于「错过」的宽限（`LATE_GRACE_MS`）：否则只是合一下盖再打开，不补跑的任务就会被算成错过。
const LONGEST_NAP: Duration = Duration::from_secs(60);
const REPORT_HISTORY_LIMIT: usize = 100;
/// 一个检查组同时最多跑几项。
const GROUP_PARALLEL: usize = 2;

/// 每日预算分成几份：没有单独设置 token 预算的任务，每次运行最多预留其中一份。
const DAILY_SHARES: u64 = 4;
/// 一份至少这么多，每日预算很小的时候也能让一个任务跑起来。
const MIN_DAILY_SHARE: u64 = 50_000;

/// 设了每日预算（`limit`）时，一个没有单独预算的任务每次运行预留多少：预算的一份，但不少于下限、不超过预算本身。
pub fn run_reservation(limit: u64) -> u64 {
    (limit / DAILY_SHARES).max(MIN_DAILY_SHARE).min(limit)
}

#[derive(Default, Serialize, Deserialize)]
struct FileData {
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(default)]
    daily_budget: DailyBudget,
}

/// 写到磁盘上的样子（读回来用 [`FileData`]）：清单是借来的，序列化时不必为了它再深拷贝一整张。
#[derive(Serialize)]
struct Saved<'a> {
    tasks: &'a [Task],
    daily_budget: &'a DailyBudget,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct DailyBudget {
    day: String,
    reserved: u64,
}

/// 没能开始一次运行。`recorded` 为真说明已经把它记成了一次失败的运行（会话没开出来），
/// 为假是什么都没发生（占任务那一步就被挡住了）。
struct NotStarted {
    reason: String,
    recorded: bool,
}

/// 占下任务的那一步里，会话开到了哪一步。
enum Opened {
    /// 还没走到开会话这一步：前面的检查没过。
    NotTried,
    /// 开了，没开出来（工作文件夹没了、项目的模型偏好用不了……）。
    Failed,
    /// 开出来了。
    Ready(Arc<Session>),
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// 这个任务运行时会把内容发给谁：任务自己选的模型；没选就按工作文件夹所在项目的偏好（和开新会话一样），
/// 再没有才是全局默认。项目偏好改了，这里的结果跟着变，任务就停下来等用户重新确认。
fn recipient_of_task(harness: &Harness, task: &Task) -> Option<String> {
    let workspace = task.workspace.as_deref().map(str::trim).filter(|dir| !dir.is_empty()).map(Path::new);
    harness.recipient_for(task.model.as_ref(), workspace)
}

struct Inner {
    harness: Harness,
    config: Arc<ConfigStore>,
    workbench: Arc<Workbench>,
    /// 用户点了「立即运行整组」后排队等着开跑的任务；同一个组同时最多跑两项。
    manual_queue: Mutex<VecDeque<String>>,
    file: PathBuf,
    tasks: Mutex<Vec<Task>>,
    daily_budget: Mutex<DailyBudget>,
    wake: Notify,
    stop: tokio_util::sync::CancellationToken,
    started: AtomicBool,
    owner: Mutex<Option<File>>,
    storage_error: Mutex<Option<String>>,
    pending_results: Mutex<Vec<(String, String, RunStatus, String)>>,
    paused_after_write_error: Mutex<std::collections::HashSet<String>>,
    /// 把每一次修改从头到尾排成一条队：修改是「复制清单 → 改 → 落盘 → 换上」，中间不一直拿着清单的锁，
    /// 没有它的话两次修改各拿一份旧清单，后写的会把先写的盖掉。
    writes: Mutex<()>,
    /// 清单换上去过几次：界面拿它判断自己缓存的展示是不是旧的。
    revision: AtomicU64,
    /// 按会话编号记下的命令数和「被平台挡下过」，给运行记录里没记这些的旧会话用；算过一遍就不再读磁盘。
    facts: Mutex<HashMap<String, SessionFacts>>,
}

/// 定时任务的清单与调度。可廉价克隆。
#[derive(Clone)]
pub struct Scheduler(Arc<Inner>);

impl Scheduler {
    pub fn new(harness: Harness, config: Arc<ConfigStore>, workbench: Arc<Workbench>) -> Self {
        let file = config.paths().schedules_file();
        Self(Arc::new(Inner {
            harness,
            config,
            workbench,
            manual_queue: Mutex::new(VecDeque::new()),
            file,
            tasks: Mutex::new(Vec::new()),
            daily_budget: Mutex::new(DailyBudget::default()),
            wake: Notify::new(),
            stop: tokio_util::sync::CancellationToken::new(),
            started: AtomicBool::new(false),
            owner: Mutex::new(None),
            storage_error: Mutex::new(None),
            pending_results: Mutex::new(Vec::new()),
            paused_after_write_error: Mutex::new(std::collections::HashSet::new()),
            writes: Mutex::new(()),
            revision: AtomicU64::new(0),
            facts: Mutex::new(HashMap::new()),
        }))
    }

    pub fn storage_error(&self) -> Option<String> {
        self.0.storage_error.lock().clone()
    }

    /// 开始到点执行。只在桌面应用里调用；命令行一次性的运行不需要它。重复调用没有副作用。
    pub fn start(&self) {
        if self.0.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = self.0.clone();
        if let Err(err) = inner.open() {
            // 启动打开失败（例如锁暂被占用）时放开 started，允许之后通过 retry_storage() 重新启动。
            inner.started.store(false, Ordering::SeqCst);
            *inner.storage_error.lock() = Some(err);
            inner.changed();
            return;
        }
        *inner.storage_error.lock() = None;
        self.spawn_loop(inner);
    }

    fn spawn_loop(&self, inner: Arc<Inner>) {
        self.0.harness.spawn(async move {
            loop {
                if inner.stop.is_cancelled() {
                    break;
                }
                let tick_inner = inner.clone();
                let _ = tokio::task::spawn_blocking(move || tick_inner.tick(now_ms())).await;
                if inner.stop.is_cancelled() {
                    break;
                }
                // 睡到最近的下一次运行；没有启用的任务就一直睡着。中途有了变化会被 `wake` 叫醒
                if let Some(nap) = inner.nap(now_ms()) {
                    tokio::select! {
                        _ = inner.stop.cancelled() => break,
                        _ = tokio::time::sleep(nap) => {}
                        _ = inner.wake.notified() => {}
                    }
                } else {
                    tokio::select! {
                        _ = inner.stop.cancelled() => break,
                        _ = inner.wake.notified() => {}
                    }
                }
            }
        });
    }

    /// 通知后台调度循环优雅退出。
    pub fn stop(&self) {
        self.0.stop.cancel();
        self.0.wake.notify_one();
    }

    /// 重试定时任务存储：启动失败时重新打开并启动调度循环；已启动时把未落盘改动和待写入结果补写到磁盘。
    pub fn retry_storage(&self) {
        if self.0.owner.lock().is_none() {
            self.start();
            return;
        }
        // 把已暂停等待保存的任务清单重新落盘，并唤醒调度循环排空 pending_results。
        let res = self.0.update(|_, _| Ok(()));
        if res.is_ok() {
            self.0.paused_after_write_error.lock().clear();
            let pending = std::mem::take(&mut *self.0.pending_results.lock());
            for (id, session, status, message) in pending {
                self.0.record(&id, &session, status, message);
            }
            if self.0.pending_results.lock().is_empty() && self.0.paused_after_write_error.lock().is_empty() {
                *self.0.storage_error.lock() = None;
            }
            self.0.changed();
        }
    }

    pub fn list(&self) -> Vec<Task> {
        self.0.tasks.lock().clone()
    }

    /// 启用着的任务有几个。侧栏每一帧都要显示这个数，不必为此复制整张清单。
    pub fn enabled_count(&self) -> usize {
        self.0.tasks.lock().iter().filter(|task| task.enabled).count()
    }

    /// 清单换上去过几次：变了说明界面缓存的任务展示该重做了。
    pub fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::SeqCst)
    }

    pub fn get(&self, id: &str) -> Option<Task> {
        self.0.tasks.lock().iter().find(|t| t.id == id).cloned()
    }

    /// 会话此刻的事实：还在跑吗、执行过几条命令、命令被「没有沙箱」挡下过吗。「有没有审批在等」由界面补上。
    pub fn session_facts(&self, session_id: &str) -> SessionFacts {
        self.0.session_facts(session_id)
    }

    /// 这一次运行的事实，报告和界面用。运行结束时记在记录里的那几项（命令数、被平台挡下）直接读记录，不碰会话；
    /// 还没结束的运行、和旧版本没记过这些的记录才去看会话。
    pub fn run_facts(&self, run: &RunRecord) -> SessionFacts {
        self.0.facts_of(run)
    }

    /// 这次运行的结局已经由站内提醒说过了（失败、平台不支持，或检查组的汇总），系统通知不要再单独发一条。
    /// 只读运行记录里记下的结果：界面收到「定时任务有变化」时会在主线程上逐个任务问，这里不能去翻会话日志。
    pub fn reported_in_notes(&self, task: &Task, run: &RunRecord) -> bool {
        run.status == RunStatus::Failed
            || (task.workflow.is_some() && run.scheduled_for.is_some())
            || run.platform_blocked
    }

    /// 有没有会自己到点运行的任务（启用且还有下一次）。
    pub fn has_active(&self) -> bool {
        self.0.tasks.lock().iter().any(|t| t.is_running() || t.enabled && t.next_run.is_some())
    }

    /// 新增或修改（按 `id`）。运行记录沿用已有的，下一次运行时间按新规则重算。
    pub fn upsert(&self, mut task: Task) -> Result<(), String> {
        task.name = task.name.trim().to_string();
        task.prompt = task.prompt.trim().to_string();
        if task.name.is_empty() {
            return Err(::djg_l10n::t!("给任务起个名字").to_string());
        }
        if task.prompt.is_empty() {
            return Err(::djg_l10n::t!("写一下要让 Agent 做什么").to_string());
        }
        task.schedule.validate()?;
        task.reviewed_policy = true;
        task.reviewed_recipient = recipient_of_task(&self.0.harness, &task);
        let now = now_ms();
        task.next_run = if task.enabled { task.schedule.next_after(now) } else { None };
        if task.enabled && task.next_run.is_none() {
            return Err(::djg_l10n::t!("按这个规则不会再有下一次运行，请检查时间").to_string());
        }
        self.0.update_tasks(|tasks| {
            match tasks.iter_mut().find(|t| t.id == task.id) {
                Some(old) => {
                    task.created_at = old.created_at;
                    task.last_run = old.last_run.clone();
                    task.last_skip = old.last_skip.clone();
                    task.recent_runs = old.recent_runs.clone();
                    task.recent_skips = old.recent_skips.clone();
                    task.workflow = old.workflow.clone();
                    if task.workflow.is_some() && (!report_is_read_only(&task) || task.schedule != old.schedule) {
                        return Err(::djg_l10n::t!("请先移出检查组，再更改本任务的时间或权限。").into());
                    }
                    // 只改了名字、提示词这类内容，不动已经排好的下一次：否则改一下字，排队等位的这一轮就被挪到明天
                    if task.enabled && task.schedule == old.schedule && old.enabled && old.next_run.is_some() {
                        task.next_run = old.next_run;
                    }
                    *old = task;
                }
                None => {
                    if task.created_at == 0 {
                        task.created_at = now;
                    }
                    tasks.push(task);
                }
            }
            Ok(())
        })
    }

    pub fn remove(&self, id: &str) -> Result<(), String> {
        let result = self.0.update_tasks(|tasks| {
            if tasks.iter().any(|task| task.id == id && task.is_running()) {
                return Err(::djg_l10n::t!("请先停止这次运行，再删除定时任务。").into());
            }
            tasks.retain(|t| t.id != id);
            Ok(())
        });
        self.0.handle_pause_write(id, &result, false);
        result
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        let result = self.0.update_tasks(|tasks| {
            let task = tasks.iter_mut().find(|t| t.id == id).ok_or_else(|| ::djg_l10n::t!("任务不存在").to_string())?;
            if enabled
                && !task.reviewed_policy
                && (task.permission_mode == djg_core::PermissionMode::Auto
                    || task.sandbox_mode == djg_core::SandboxMode::DangerFullAccess)
            {
                return Err(::djg_l10n::t!("请检查任务权限并重新保存。").into());
            }
            let next = if enabled { task.schedule.next_after(now_ms()) } else { None };
            if enabled && next.is_none() {
                return Err(::djg_l10n::t!("这个任务按规则不会再运行了，请编辑它重新设置时间").to_string());
            }
            task.enabled = enabled;
            task.next_run = next;
            Ok(())
        });
        self.0.handle_pause_write(id, &result, enabled);
        result
    }

    /// 立刻运行一次，不影响原定的下一次。返回开出来的会话 id。
    pub fn run_now(&self, id: &str) -> Result<String, String> {
        self.0.fire(id, now_ms(), None, None).map_err(|e| e.reason)
    }
    /// 把已有只读任务编入同一个每日计划，使用原有的任务标识和触发器。
    pub fn group_daily(&self, name: String, time: chrono::NaiveTime, ids: &[String]) -> Result<(), String> {
        let name = name.trim().to_owned();
        if name.is_empty() || ids.len() < 2 {
            return Err(::djg_l10n::t!("请填写检查组名称，并选择至少两个项目的任务。").into());
        }
        use chrono::Timelike as _;
        let schedule = Schedule::Daily { hour: time.hour() as u8, minute: time.minute() as u8 };
        let next = schedule.next_after(now_ms());
        let member = WorkflowMember::new(djg_core::new_id(), name);
        self.0.update_tasks(|tasks| {
            let mut workspaces = std::collections::HashSet::new();
            let mut count = 0;
            for task in tasks.iter_mut().filter(|task| ids.contains(&task.id)) {
                let directory = task.workspace.as_deref().and_then(|p| std::fs::canonicalize(p).ok());
                if task.is_running()
                    || task.workflow.is_some()
                    || !report_is_read_only(task)
                    || directory.is_none_or(|p| !p.is_dir() || !workspaces.insert(p))
                {
                    return Err(::djg_l10n::t!("检查组只接受未分组、未运行且使用不同项目目录的断网只读任务。").into());
                }
                task.workflow = Some(member.clone());
                task.schedule = schedule.clone();
                task.next_run = task.enabled.then_some(next).flatten();
                count += 1;
            }
            if count != ids.len() {
                return Err(::djg_l10n::t!("任务清单已变化，请刷新后重试。").into());
            }
            Ok(())
        })
    }

    pub fn detach_from_group(&self, id: &str) -> Result<(), String> {
        self.0.update_tasks(|tasks| {
            let task = tasks.iter_mut().find(|t| t.id == id).ok_or_else(|| ::djg_l10n::t!("任务不存在").to_owned())?;
            task.workflow = None;
            Ok(())
        })
    }

    /// 这次失败的运行能不能一键重试；不能就说为什么。只有当前这一次失败、任务仍是断网只读、
    /// 并且会话里能证明没写过文件、没跑过命令的检查才可以：重试不能把有副作用的事再做一遍。
    /// 模型服务的地址或服务商自上次保存任务后变了：要用户重新确认接收方（保存一次任务），任务才会再运行。
    pub fn recipient_changed(&self, task: &Task) -> bool {
        self.0.recipient_blocker(task).is_some()
    }

    pub fn retry_blocker(&self, task: &Task, previous: &RunRecord) -> Option<String> {
        if previous.id.is_none() {
            return Some(::djg_l10n::t!("这条记录太旧，无法重试。").into());
        }
        if previous.status != RunStatus::Failed || task.last_run.as_ref() != Some(previous) {
            return Some(::djg_l10n::t!("只能重试当前失败的断网只读检查。").into());
        }
        if !report_is_read_only(task) {
            return Some(::djg_l10n::t!("这个任务的权限已不是断网只读，请重新确认后再运行。").into());
        }
        if previous.session_id.is_empty() {
            return None;
        }
        // 顺着日志流式读，只为点一下重试把整个会话加载进内存、再复制一遍事件不值得
        let mut fold = runstate::SessionFold::new();
        if self.0.harness.read_session(&previous.session_id, |event| fold.push(event)).is_err() {
            return Some(
                ::djg_l10n::t!("找不到这次运行的会话，无法确认它没有改动过任何东西，所以不会自动重试。").into(),
            );
        }
        let digest = fold.finish();
        if digest.platform_blocked > 0 {
            Some(::djg_l10n::t!("这个系统没有命令沙箱，重试也无法执行其中的命令。").into())
        } else if !digest.proven_read_only() {
            Some(::djg_l10n::t!("这次运行写过文件或执行过命令，不会自动重试，请打开会话确认后再决定。").into())
        } else {
            None
        }
    }

    /// 重试一次失败的只读检查：创建新的运行，旧的结果保留。`action_id` 是用户这一次点击的编号，
    /// 同一个编号重复提交（连点、界面重连）只会发起一次，后面的拿到第一次开出来的会话。
    pub fn retry_read_only(&self, id: &str, previous: &RunRecord, action_id: &str) -> Result<String, String> {
        let original = previous.id.clone().ok_or_else(|| ::djg_l10n::t!("这条记录太旧，无法重试。").to_owned())?;
        match self.0.workbench.claim_retry(&original, action_id)? {
            RetryClaim::Existing { session_id: Some(session), .. } if !session.is_empty() => return Ok(session),
            RetryClaim::Existing { .. } => {
                return Err(::djg_l10n::t!("这次重试已经发起过，但没能开出会话，请看任务的失败原因。").into());
            }
            RetryClaim::Fresh => {}
        }
        let blocked = match self.get(id) {
            Some(task) => self.retry_blocker(&task, previous),
            None => Some(::djg_l10n::t!("任务不存在").into()),
        };
        if let Some(reason) = blocked {
            let _ = self.0.workbench.release_retry(&original, action_id);
            return Err(reason);
        }
        let started = self.0.fire(id, now_ms(), None, Some(previous));
        // 这次重试落下的那条运行记录（重试的是不是原来那一次，记录里写着）
        let retried = self
            .get(id)
            .and_then(|task| task.last_run)
            .filter(|run| run.retry_of.as_deref() == Some(original.as_str()))
            .and_then(|run| run.id);
        if let Some(run_id) = retried.as_deref() {
            let session = started.as_deref().unwrap_or("");
            if let Err(e) = self.0.workbench.finish_retry(&original, action_id, Some(run_id), session) {
                log::warn!("记录重试失败：{e}");
            }
        } else {
            // 这次重试没有落下任何记录（占任务那一步就被挡住了）：这个点击编号不算用过
            let _ = self.0.workbench.release_retry(&original, action_id);
        }
        started.map_err(|e| e.reason)
    }

    /// 立即运行整个检查组：成员排队开跑，每组同时最多两项；不动各自原定的下一次。返回排了几项。
    pub fn run_group_now(&self, group_id: &str) -> Result<usize, String> {
        let members: Vec<Task> = self
            .0
            .tasks
            .lock()
            .iter()
            .filter(|task| task.workflow.as_ref().is_some_and(|member| member.id == group_id))
            .cloned()
            .collect();
        if members.is_empty() {
            return Err(::djg_l10n::t!("没有找到这个检查组。").into());
        }
        if let Some(task) = members.iter().find(|task| !report_is_read_only(task)) {
            return Err(::djg_l10n::t!("「{name}」的权限已不是断网只读，请先重新确认。"; name: task.name.clone()));
        }
        let mut queue = self.0.manual_queue.lock();
        let mut added = 0;
        for task in members.iter().filter(|task| !task.is_running()) {
            if !queue.contains(&task.id) {
                queue.push_back(task.id.clone());
                added += 1;
            }
        }
        drop(queue);
        if added == 0 {
            return Err(::djg_l10n::t!("这个检查组正在运行。").into());
        }
        self.0.wake.notify_one();
        Ok(added)
    }

    /// 按模板建一个检查组（方案 P05）：`expansion` 是模板展开后的结果（模板自己的校验在展开时已经做过）。
    /// 一项检查建一个断网只读的任务，一起写入、要么全成要么全不成；**建出来都是停用的**，用户看过设置再用
    /// `set_group_enabled` 打开。模板之后改了、删了都不影响建好的组，组里只记着建的时候用的是哪个模板的哪一版。
    pub fn create_from_template(
        &self,
        expansion: &Expansion,
        name: &str,
        time: chrono::NaiveTime,
    ) -> Result<String, String> {
        use chrono::Timelike as _;
        let name = name.trim().to_owned();
        if name.is_empty() || name.chars().count() > 60 {
            return Err(::djg_l10n::t!("请给检查组起个名字（最多 60 个字）。").into());
        }
        if expansion.checks.is_empty() {
            return Err(::djg_l10n::t!("模板里没有检查步骤。").into());
        }
        let schedule = Schedule::Daily { hour: time.hour() as u8, minute: time.minute() as u8 };
        let now = now_ms();
        let mut member = WorkflowMember::new(djg_core::new_id(), name.clone());
        member.template = Some(expansion.template.clone());
        member.confirm = expansion.confirm.clone();
        member.fields = expansion.output_fields.clone();
        let mut directories = std::collections::HashSet::new();
        let mut created = Vec::new();
        for check in &expansion.checks {
            let folder = check.project.trim();
            let canonical = std::fs::canonicalize(folder)
                .ok()
                .filter(|dir| dir.is_dir())
                .ok_or_else(|| ::djg_l10n::t!("项目文件夹不存在或不是文件夹：{folder}"; folder: folder.to_owned()))?;
            if !directories.insert(canonical) {
                return Err(::djg_l10n::t!("两项检查选了同一个项目文件夹：{folder}"; folder: folder.to_owned()));
            }
            let title = ::djg_l10n::t!("{group} · {project}"; group: name.clone(), project: check.project_name.clone());
            let mut task = Task::new(title, check.prompt.clone(), schedule.clone(), now);
            task.workspace = Some(folder.to_owned());
            task.enabled = false;
            task.token_budget = check.token_budget;
            task.reviewed_policy = true;
            task.reviewed_recipient = recipient_of_task(&self.0.harness, &task);
            task.workflow = Some(member.clone());
            created.push(task);
        }
        let group_id = member.id.clone();
        self.0.update_tasks(|tasks| {
            tasks.extend(created);
            Ok(())
        })?;
        Ok(group_id)
    }

    /// 整组一起启用或停用。启用要求每个成员仍是断网只读，并且都算得出下一次运行；有一个不行就都不改。
    pub fn set_group_enabled(&self, group_id: &str, enabled: bool) -> Result<usize, String> {
        let ids: Vec<String> = self
            .0
            .tasks
            .lock()
            .iter()
            .filter(|task| task.workflow.as_ref().is_some_and(|member| member.id == group_id))
            .map(|task| task.id.clone())
            .collect();
        let result = self.0.update_tasks(|tasks| {
            let members: Vec<&mut Task> = tasks
                .iter_mut()
                .filter(|task| task.workflow.as_ref().is_some_and(|member| member.id == group_id))
                .collect();
            if members.is_empty() {
                return Err(::djg_l10n::t!("没有找到这个检查组。").into());
            }
            let now = now_ms();
            let count = members.len();
            for task in members {
                if !enabled {
                    task.enabled = false;
                    task.next_run = None;
                    continue;
                }
                if !report_is_read_only(task) {
                    return Err(
                        ::djg_l10n::t!("「{name}」的权限已不是断网只读，请先重新确认。"; name: task.name.clone()),
                    );
                }
                let next = task.schedule.next_after(now).ok_or_else(
                    || ::djg_l10n::t!("「{name}」按规则不会再运行了，请编辑它重新设置时间。"; name: task.name.clone()),
                )?;
                task.enabled = true;
                task.next_run = Some(next);
            }
            Ok(count)
        });
        let outcome = result.as_ref().map(|_| ()).map_err(Clone::clone);
        for id in &ids {
            self.0.handle_pause_write(id, &outcome, enabled);
        }
        result
    }

    /// 在报告里点「确认」：这一批（`at` 是它的计划时刻）看过了。每个成员各记一份，重复点只算一次。
    /// 只有模板里有「人工确认」步骤、并且这一批都有了结局才能确认。确认只是一条记录，不会触发任何后续动作。
    pub fn confirm_batch(&self, group_id: &str, at: i64) -> Result<(), String> {
        let members: Vec<Task> = self
            .0
            .tasks
            .lock()
            .iter()
            .filter(|task| task.workflow.as_ref().is_some_and(|member| member.id == group_id))
            .cloned()
            .collect();
        if members.is_empty() {
            return Err(::djg_l10n::t!("没有找到这个检查组。").into());
        }
        if members.iter().all(|task| task.workflow.as_ref().is_some_and(|member| member.confirm.is_none())) {
            return Err(::djg_l10n::t!("这个检查组没有设置人工确认。").into());
        }
        let date = chrono::TimeZone::timestamp_millis_opt(&Local, at)
            .single()
            .map(|time| time.date_naive())
            .ok_or_else(|| ::djg_l10n::t!("找不到这一批。").to_owned())?;
        let lines = report::day_lines(&members, date, |run| self.run_facts(run));
        let batch = report::batches(&lines)
            .into_iter()
            .find(|batch| batch.scheduled_for == at && batch.group_id == group_id)
            .ok_or_else(|| ::djg_l10n::t!("找不到这一批。").to_owned())?;
        if !batch.finished() || members.iter().any(|task| task.enabled && task.next_run == Some(at)) {
            return Err(::djg_l10n::t!("这一批还没有全部跑完，等报告出来再确认。").into());
        }
        self.0.update_tasks(|tasks| {
            for member in tasks.iter_mut().filter_map(|task| task.workflow.as_mut()).filter(|m| m.id == group_id) {
                if !member.confirmed.contains(&at) {
                    push_recent(&mut member.confirmed, at);
                }
            }
            Ok(())
        })
    }

    /// 解散检查组：成员变回独立的任务，保留各自的时间与记录。
    pub fn dissolve_group(&self, group_id: &str) -> Result<(), String> {
        self.0.update_tasks(|tasks| {
            for task in tasks.iter_mut().filter(|task| task.workflow.as_ref().is_some_and(|m| m.id == group_id)) {
                task.workflow = None;
            }
            Ok(())
        })
    }
}

/// 断网只读：计划模式、只读沙箱、不联网，并且用户确认过权限。检查组只接受这样的任务。
pub fn report_is_read_only(task: &Task) -> bool {
    task.reviewed_policy
        && task.permission_mode == djg_core::PermissionMode::Plan
        && task.sandbox_mode == djg_core::SandboxMode::ReadOnly
        && !task.allow_network
}

impl Inner {
    fn handle_pause_write(&self, id: &str, result: &Result<(), String>, enabled: bool) {
        if result.is_ok() {
            self.paused_after_write_error.lock().remove(id);
        } else if !enabled && self.storage_error.lock().is_some() {
            self.paused_after_write_error.lock().insert(id.to_string());
            *self.storage_error.lock() =
                Some(::djg_l10n::t!("停用未能写入磁盘。任务已在本次运行中暂停，请重试保存。").into());
        }
        self.changed();
    }

    fn changed(&self) {
        self.harness.bus().emit(HarnessEvent::SchedulesChanged);
        self.wake.notify_one();
    }

    fn open(&self) -> Result<(), String> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.file.with_extension("lock"))
            .map_err(|e| ::djg_l10n::t!("无法打开调度锁：{e}"; e: e))?;
        crate::atomic::lock_with_grace(&lock, Duration::from_millis(500))
            .map_err(|e| ::djg_l10n::t!("无法取得调度锁：{e}"; e: e))?;
        let FileData { mut tasks, daily_budget } = load(&self.file)?;
        let before = tasks.clone();
        let now = now_ms();
        for task in &mut tasks {
            if let Some(run) = task.last_run.as_mut()
                && run.status == RunStatus::Running
            {
                run.status = RunStatus::Interrupted;
                run.finished_at = Some(now);
                run.message = ::djg_l10n::t!("软件退出时，这次运行还没做完").into();
                if run.agent_run_id.is_none() {
                    run.agent_run_id = run.id.as_deref().and_then(|id| uuid::Uuid::parse_str(id).ok());
                }
            }
            // 老版本存下的任务没有记过接收方：按现在的认下来，升级不会让所有任务都停下；以后再变就要重新确认
            if task.reviewed_recipient.is_none() {
                task.reviewed_recipient = recipient_of_task(&self.harness, task);
            }
            if !task.reviewed_policy
                && (task.permission_mode == djg_core::PermissionMode::Auto
                    || task.sandbox_mode == djg_core::SandboxMode::DangerFullAccess)
            {
                task.enabled = false;
                task.next_run = None;
            } else if task.enabled && task.next_run.is_none() {
                task.next_run = task.schedule.next_after(now);
            }
        }
        if tasks != before {
            self.persist(&tasks, &daily_budget)?;
        }
        *self.daily_budget.lock() = daily_budget;
        *self.tasks.lock() = tasks;
        self.revision.fetch_add(1, Ordering::SeqCst);
        *self.owner.lock() = Some(lock);
        Ok(())
    }

    fn persist(&self, tasks: &[Task], budget: &DailyBudget) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(&Saved { tasks, daily_budget: budget }).map_err(|e| e.to_string())?;
        crate::atomic::write_atomic(&self.file, &text).map_err(|e| ::djg_l10n::t!("保存定时任务失败：{e}"; e: e))
    }

    fn update_tasks<R>(&self, update: impl FnOnce(&mut Vec<Task>) -> Result<R, String>) -> Result<R, String> {
        self.update(|tasks, _| update(tasks))
    }

    /// 改清单的唯一入口：复制一份、在上面改、写进磁盘之后才换上去；写不进去就什么都不变。
    ///
    /// 清单的锁只在头尾各拿一下，落盘的那段时间里界面照常能读；串行靠的是 `writes`（见那里的说明）。
    fn update<R>(
        &self,
        update: impl FnOnce(&mut Vec<Task>, &mut DailyBudget) -> Result<R, String>,
    ) -> Result<R, String> {
        let _serial = self.writes.lock();
        if self.owner.lock().is_none() {
            return Err(self.storage_error.lock().clone().unwrap_or_else(|| ::djg_l10n::t!("调度器尚未启动。").into()));
        }
        let mut draft = self.tasks.lock().clone();
        let mut draft_budget = self.daily_budget.lock().clone();
        let value = update(&mut draft, &mut draft_budget)?;
        if let Err(e) = self.persist(&draft, &draft_budget) {
            *self.storage_error.lock() = Some(e.clone());
            self.harness.bus().emit(HarnessEvent::SchedulesChanged);
            return Err(e);
        }
        *self.tasks.lock() = draft;
        *self.daily_budget.lock() = draft_budget;
        self.revision.fetch_add(1, Ordering::SeqCst);
        if self.pending_results.lock().is_empty() && self.paused_after_write_error.lock().is_empty() {
            *self.storage_error.lock() = None;
        }
        self.changed();
        Ok(value)
    }

    /// 把一个任务占下来准备运行：立刻记成「运行中」，别处就不会同时再开一次。
    /// `scheduled_for` 有值是到点触发的，要同时排好下一次；手动「立即运行」不动原来的时间表。
    ///
    /// 前面的检查都过了、确定要跑，才调 `open` 开出这次运行的会话：它的编号和「运行中」写在同一笔里落盘，
    /// 一次触发只写一次盘。`open` 没开出来时什么都不改，原因原样返回（和检查没过一样）。
    fn claim(
        &self,
        id: &str,
        now: i64,
        scheduled_for: Option<i64>,
        retry: Option<&RunRecord>,
        open: impl FnOnce(&Task) -> Result<String, String>,
    ) -> Result<Task, String> {
        let daily_limit = self.config.get().schedule.daily_token_budget;
        self.update(|tasks, ledger| {
            if self.paused_after_write_error.lock().contains(id) {
                return Err(::djg_l10n::t!("任务已临时暂停，请先保存任务设置。").into());
            }
            // 定时触发在 writes 临界区内原子检查同检查组并发上限，避免与并发触发一起突破 GROUP_PARALLEL。
            if scheduled_for.is_some()
                && let Some(group) = tasks.iter().find(|t| t.id == id).and_then(|t| t.workflow.as_ref())
            {
                let group_id = group.id.clone();
                let running = tasks
                    .iter()
                    .filter(|other| {
                        other.id != id
                            && other.is_running()
                            && other.workflow.as_ref().is_some_and(|member| member.id == group_id)
                    })
                    .count();
                if running >= GROUP_PARALLEL {
                    return Err(::djg_l10n::t!("上一次运行还没结束").into());
                }
            }
            let task = tasks.iter_mut().find(|t| t.id == id).ok_or_else(|| ::djg_l10n::t!("任务不存在").to_string())?;
            if scheduled_for.is_some_and(|at| !task.enabled || task.next_run != Some(at) || at > now) {
                return Err(::djg_l10n::t!("定时任务已停用或尚未到期。").into());
            }
            if !task.reviewed_policy
                && (task.permission_mode == djg_core::PermissionMode::Auto
                    || task.sandbox_mode == djg_core::SandboxMode::DangerFullAccess)
            {
                return Err(::djg_l10n::t!("请检查任务权限并重新保存。").into());
            }
            if task.is_running() {
                return Err(::djg_l10n::t!("上一次运行还没结束").into());
            }
            if let Some(reason) = self.recipient_blocker(task) {
                return Err(reason);
            }
            if task.workflow.is_some() && !report_is_read_only(task) {
                return Err(::djg_l10n::t!("这个任务的权限已不是断网只读，请重新确认后再运行检查组。").into());
            }
            if let Some(previous) = retry
                && (!report_is_read_only(task)
                    || task.last_run.as_ref() != Some(previous)
                    || previous.status != RunStatus::Failed)
            {
                return Err(::djg_l10n::t!("只能重试当前失败的断网只读检查。").into());
            }
            let mut claimed_budget = task.token_budget;
            let mut reserved_daily = 0;
            let mut budget_day = None;
            if let Some(limit) = daily_limit {
                let today = Local::now().format("%Y-%m-%d").to_string();
                if ledger.day != today {
                    *ledger = DailyBudget { day: today, reserved: 0 };
                }
                let remaining = limit.saturating_sub(ledger.reserved);
                if remaining == 0 {
                    return Err(::djg_l10n::t!("定时任务的每日预计 token 预算已用完。").into());
                }
                // 没有自己预算的任务只预留一份：第一个任务不能把当天剩下的额度全占了，让后面的任务一律被跳过。
                // 跑完后用不完的会退回（见 `record`）。
                let share = run_reservation(limit);
                let reserve = task.token_budget.unwrap_or(share).min(remaining);
                ledger.reserved += reserve;
                claimed_budget = Some(reserve);
                reserved_daily = reserve;
                budget_day = Some(ledger.day.clone());
            }
            task.last_skip = None;
            if let Some(previous) = task.last_run.take() {
                push_recent(&mut task.recent_runs, previous);
            }
            let record_id = djg_core::new_id();
            task.last_run = Some(RunRecord {
                // 首轮 agent::begin 直接采用 schedule_run_id（即这里的 id 解析值），随占下记录同笔落盘，不额外增加写盘次数
                agent_run_id: uuid::Uuid::parse_str(&record_id).ok(),
                id: Some(record_id),
                scheduled_for,
                retry_of: retry.and_then(|previous| previous.id.clone()),
                at: now,
                reserved_daily,
                budget_day,
                session_id: String::new(),
                status: RunStatus::Running,
                finished_at: None,
                message: String::new(),
                // 这次运行开始时检查组用的是哪个模板的哪个版本：之后组怎么变，这条记录都不变
                template: task.workflow.as_ref().and_then(|member| member.template.clone()),
                platform_blocked: false,
                commands: None,
            });
            if scheduled_for.is_some() {
                task.next_run = task.schedule.next_after(now);
                if task.next_run.is_none() {
                    task.enabled = false;
                }
            }
            let mut claimed = task.clone();
            claimed.token_budget = claimed_budget;
            let session_id = open(&claimed)?;
            for run in [&mut task.last_run, &mut claimed.last_run].into_iter().flatten() {
                run.session_id.clone_from(&session_id);
            }
            Ok(claimed)
        })
    }

    fn tick(self: &Arc<Self>, now: i64) {
        let results = std::mem::take(&mut *self.pending_results.lock());
        for (id, session, status, message) in results {
            self.record(&id, &session, status, message);
        }
        self.drain_manual_queue(now);
        // 只复制到期的任务，等待期间不反复复制全部提示词。
        let candidates: Vec<_> = self
            .tasks
            .lock()
            .iter()
            .filter(|task| task.enabled && task.next_run.is_some_and(|at| at <= now))
            .cloned()
            .collect();
        for task in candidates {
            let Some(at) = task.next_run else { continue };
            // 同一个检查组同时最多跑两项，其余的等下一轮（不算错过）
            if !task.is_running() && self.group_running(&task) >= GROUP_PARALLEL {
                continue;
            }
            let skipped: Option<(SkipKind, String)> = if task.is_running() {
                Some((SkipKind::Overlap, ::djg_l10n::t!("已跳过，因为上一次运行尚未结束。").into()))
            } else if now - at > LATE_GRACE_MS && !task.catch_up {
                Some((SkipKind::Missed, ::djg_l10n::t!("已错过时间，本次未补跑。").into()))
            } else {
                match self.fire(&task.id, now, Some(at), None) {
                    Ok(_) => None,
                    // 会话没开出来：已经记成一次失败的运行了，不再算「没有运行」
                    Err(e) if e.recorded => None,
                    Err(e) if self.storage_error.lock().is_none() => Some((SkipKind::Blocked, e.reason)),
                    Err(_) => None,
                }
            };
            if let Some((kind, reason)) = skipped {
                let recorded = self.update_tasks(|tasks| {
                    if let Some(live) = tasks.iter_mut().find(|live| live.id == task.id)
                        && live.next_run == Some(at)
                        && live.enabled
                    {
                        live.next_run = live.schedule.next_after(now);
                        live.enabled = live.next_run.is_some();
                        push_recent(
                            &mut live.recent_skips,
                            SkippedRun { at, reason: reason.clone(), kind: Some(kind) },
                        );
                        live.last_skip = Some(reason.clone());
                        return Ok(true);
                    }
                    Ok(false)
                });
                if recorded == Ok(true) {
                    self.after_skip(&task, at, kind, &reason);
                }
            }
        }
    }

    /// 同一个检查组里正在运行的任务数（不含自己）。
    fn group_running(&self, task: &Task) -> usize {
        let Some(group) = &task.workflow else { return 0 };
        self.tasks
            .lock()
            .iter()
            .filter(|other| {
                other.id != task.id
                    && other.is_running()
                    && other.workflow.as_ref().is_some_and(|member| member.id == group.id)
            })
            .count()
    }

    /// 「立即运行整组」排的队：每轮按每组两项的并发上限放行。
    fn drain_manual_queue(self: &Arc<Self>, now: i64) {
        let queued: Vec<String> = self.manual_queue.lock().iter().cloned().collect();
        for id in queued {
            let task = self.tasks.lock().iter().find(|t| t.id == id).cloned();
            let Some(task) = task.filter(|t| !t.is_running()) else {
                self.manual_queue.lock().retain(|queued| *queued != id);
                continue;
            };
            if self.group_running(&task) >= GROUP_PARALLEL {
                continue;
            }
            self.manual_queue.lock().retain(|queued| *queued != id);
            if let Err(e) = self.fire(&id, now, None, None) {
                log::info!("检查组里的任务没能开始：{}", e.reason);
            }
        }
    }

    /// 这一轮之后睡多久再看一次；`None` 是没有要等的，一直睡到被叫醒。
    ///
    /// 到点的任务还在等空位（同组同时最多跑两项）、排着队的运行、没写进去的结果，都靠再来看一眼才能推进，
    /// 这时照旧隔 [`TICK`] 看一次。否则睡到最近的下一次运行，但不超过 [`LONGEST_NAP`]（那里说了为什么）。
    fn nap(&self, now: i64) -> Option<Duration> {
        let (due, next) = {
            let tasks = self.tasks.lock();
            (
                tasks.iter().any(|task| task.enabled && task.next_run.is_some_and(|at| at <= now)),
                tasks.iter().filter(|task| task.enabled).filter_map(|task| task.next_run).min(),
            )
        };
        if due || !self.manual_queue.lock().is_empty() || !self.pending_results.lock().is_empty() {
            return Some(TICK);
        }
        let wait = Duration::from_millis(next?.saturating_sub(now).max(0) as u64);
        Some(wait.min(LONGEST_NAP))
    }

    /// 记一条站内提醒；是新的就通知界面（弹系统通知、更新未读数）。
    fn add_note(&self, note: &Notification) {
        let note = note.clone().silenced_by(&self.config.get().notifications.muted);
        match self.workbench.notify(&note) {
            Ok(true) => {
                self.harness.bus().emit(HarnessEvent::NotesChanged);
                self.changed();
            }
            Ok(false) => {}
            Err(e) => log::warn!("记录提醒失败：{e}"),
        }
    }

    /// 没跑成的那一次也记一行，汇总时看得到；预算用尽还要提醒一声。
    fn after_skip(&self, task: &Task, at: i64, kind: SkipKind, reason: &str) {
        let mut row = RunRow::started(format!("skip-{}-{at}", task.id), "", at);
        row.origin = RunOrigin::Scheduled;
        row.task_id = Some(task.id.clone());
        row.scheduled_for = Some(at);
        row.finished_at = Some(at);
        row.status = Some("skipped".into());
        row.failure = Some(
            match kind {
                SkipKind::Missed => "missed",
                SkipKind::Overlap => "overlap",
                SkipKind::Blocked => "blocked",
            }
            .into(),
        );
        row.summary = Some(reason.to_owned());
        row.project_id = task.workspace.as_deref().and_then(|dir| self.workbench.project_for(dir.as_ref()).ok());
        if let Err(e) = self.workbench.upsert_run(&row) {
            log::warn!("记录跳过的运行失败：{e}");
        }
        if kind == SkipKind::Blocked {
            let budget = reason == ::djg_l10n::t!("定时任务的每日预计 token 预算已用完。");
            let mut note = Notification::new(
                format!("skip:{}:{at}", task.id),
                if budget { "budget" } else { "failure" },
                ::djg_l10n::t!("「{name}」这次没有运行"; name: task.name.clone()),
            );
            note.reason_code = Some(if budget { "budget" } else { "blocked" }.into());
            note.body = reason.to_owned();
            note.project_id = row.project_id.clone();
            self.add_note(&note);
        }
        if let Some(group) = &task.workflow {
            self.notify_batch(&group.id, at);
        }
    }

    /// 一次运行有了结局之后的收尾：补记运行索引、发提醒、检查组这一批都完成了就发一条汇总。
    /// `digest` 是结束时报上来的那次会话的摘要（见 `record`）；会话已经找不到时是 `None`。
    fn after_finish(&self, task: &Task, run: &RunRecord, digest: Option<&RunDigest>) {
        if !run.session_id.is_empty() {
            let previous = run
                .retry_of
                .as_ref()
                .and_then(|id| task.recent_runs.iter().find(|r| r.id.as_ref() == Some(id)))
                .map(|r| r.session_id.as_str())
                .filter(|sid| !sid.is_empty());
            if let Err(e) = self.workbench.annotate_run(&run.session_id, run.scheduled_for, previous) {
                log::warn!("补记运行信息失败：{e}");
            }
        }
        let blocked = run.platform_blocked;
        let grouped = task.workflow.is_some() && run.scheduled_for.is_some();
        if (run.status == RunStatus::Failed || blocked) && !grouped {
            let failure = digest.as_ref().and_then(|d| d.failure);
            let code = if blocked { "platform" } else { failure.map_or("unknown", |f| f.code()) };
            let name = task.name.clone();
            let mut note = Notification::new(
                format!("failure:{}:{code}", run.id.as_deref().unwrap_or(&run.session_id)),
                "failure",
                if blocked {
                    ::djg_l10n::t!("「{name}」在这个系统上无法执行检查"; name: name)
                } else {
                    ::djg_l10n::t!("「{name}」运行失败"; name: name)
                },
            );
            note.reason_code = Some(code.into());
            note.body = if blocked {
                ::djg_l10n::t!("这个系统没有命令沙箱，定时任务不能运行命令。").to_owned()
            } else {
                failure.map_or(::djg_l10n::t!("未知原因"), |f| f.label()).to_owned()
            };
            note.run_id = run.id.clone();
            note.session_id = Some(run.session_id.clone()).filter(|s| !s.is_empty());
            note.project_id = task.workspace.as_deref().and_then(|dir| self.workbench.project_for(dir.as_ref()).ok());
            self.add_note(&note);
        }
        if let (Some(group), Some(at)) = (&task.workflow, run.scheduled_for) {
            self.notify_batch(&group.id, at);
        }
    }

    /// 接收方指纹和用户上次确认的不一样（服务商、协议或地址变了）。当前没有可用的模型时不拦，让运行自己报「没有模型」。
    fn recipient_blocker(&self, task: &Task) -> Option<String> {
        let reviewed = task.reviewed_recipient.as_deref()?;
        let current = recipient_of_task(&self.harness, task)?;
        (current != reviewed).then(|| {
            ::djg_l10n::t!(
                "模型服务的地址或服务商自上次确认后变了。为避免把项目内容发到没确认过的地方，这次没有运行；请打开任务，确认接收方后重新保存。"
            )
            .into()
        })
    }

    /// 这次运行的事实：记录里记下的命令数和「被平台挡下」直接用；还在跑的运行没有记录可读，
    /// 旧版本的记录里也没有这几项，这两种才去看会话。
    fn facts_of(&self, run: &RunRecord) -> SessionFacts {
        match run.commands {
            Some(commands) => SessionFacts {
                waiting: false,
                alive: self.harness.agent_status(&run.session_id).is_busy(),
                platform_blocked: run.platform_blocked,
                commands: Some(commands),
            },
            None => self.session_facts(&run.session_id),
        }
    }

    /// 一个会话的事实：此刻还在跑吗，加上它的静态事实（命令数、被平台挡下过）。
    fn session_facts(&self, session_id: &str) -> SessionFacts {
        if session_id.is_empty() {
            return SessionFacts::default();
        }
        SessionFacts { alive: self.harness.agent_status(session_id).is_busy(), ..self.recorded(session_id) }
    }

    /// 一个会话的静态事实：命令数和「被平台挡下过」。
    ///
    /// 旧版本的运行记录没带这几项，报告和汇总却还要用；又不想每看一眼就把会话整个加载进内存，
    /// 所以对已经回收的会话只从磁盘流式读一遍，留下这几个数。还在内存里的会话（还在跑、等人审批、正开着）
    /// 事实可能还在变，每次现读，不记。
    fn recorded(&self, session_id: &str) -> SessionFacts {
        if let Some(facts) = self.facts.lock().get(session_id) {
            return *facts;
        }
        let facts = self.scan(session_id);
        if self.harness.loaded_meta(session_id).is_some() {
            return facts;
        }
        let mut map = self.facts.lock();
        if map.len() >= 512 && !map.contains_key(session_id) {
            map.clear();
        }
        *map.entry(session_id.to_owned()).or_insert(facts)
    }

    /// 顺着日志读一遍会话，只留下命令数和「被平台挡下过」。会话还在内存里就直接读，不碰磁盘；
    /// 已经回收的流式读，不加载进来。会话已经找不到时命令数不知道（`None`）。
    fn scan(&self, session_id: &str) -> SessionFacts {
        if session_id.is_empty() {
            return SessionFacts::default();
        }
        let mut fold = runstate::SessionFold::new();
        let Ok(_) = self.harness.read_session(session_id, |event| fold.push(event)) else {
            return SessionFacts::default();
        };
        let digest = fold.finish();
        SessionFacts {
            waiting: false,
            alive: false,
            platform_blocked: digest.platform_blocked > 0,
            commands: Some(CommandCount {
                total: digest.commands.len() as u32,
                failed: digest.failed_commands() as u32,
            }),
        }
    }

    /// 检查组这一批都有了结局，就发一条汇总提醒（同一批只发一次）。
    fn notify_batch(&self, group_id: &str, at: i64) {
        let tasks: Vec<Task> = self
            .tasks
            .lock()
            .iter()
            .filter(|task| task.workflow.as_ref().is_some_and(|member| member.id == group_id))
            .cloned()
            .collect();
        // 还有成员排着队没轮到（next_run 仍是这个时刻），这一批就还没完
        if tasks.iter().any(|task| task.enabled && task.next_run == Some(at)) {
            return;
        }
        let Some(date) = chrono::TimeZone::timestamp_millis_opt(&Local, at).single().map(|t| t.date_naive()) else {
            return;
        };
        let lines = report::day_lines(&tasks, date, |run| self.facts_of(run));
        let Some(batch) = report::batches(&lines).into_iter().find(|b| b.scheduled_for == at && b.group_id == group_id)
        else {
            return;
        };
        if !batch.finished() {
            return;
        }
        let mut note = Notification::new(
            format!("summary:{group_id}:{at}"),
            "summary",
            ::djg_l10n::t!("检查组「{name}」结果已拿到"; name: batch.group_name.clone()),
        );
        let mut body = report::summary_line(&batch.totals);
        for line in lines.iter().filter(|l| l.scheduled_for == Some(at) && l.outcome.needs_attention()) {
            body.push('\n');
            body.push_str(&::djg_l10n::t!("{name}：{outcome}"; name: line.task_name, outcome: line.outcome.label()));
        }
        if let Some(confirm) = batch.confirm.as_ref().filter(|confirm| !confirm.done) {
            body.push('\n');
            body.push_str(&::djg_l10n::t!("等你确认：{message}"; message: confirm.message.clone()));
        }
        note.body = body;
        note.run_id = Some(group_id.to_owned());
        note.reason_code = Some(at.to_string());
        self.add_note(&note);
    }

    /// 开一个会话，把提示词交给 Agent，并在它做完时回来记结果。失败也会记在任务上。
    /// 占下任务（检查都过了才开会话，见 [`Self::claim`]），把提示词交给 Agent，并在它做完时回来记结果。
    /// 会话开不出来也会把这次失败记在任务上。
    fn fire(
        self: &Arc<Self>,
        id: &str,
        now: i64,
        scheduled_for: Option<i64>,
        retry: Option<&RunRecord>,
    ) -> Result<String, NotStarted> {
        let mut opened = Opened::NotTried;
        let claimed = self.claim(id, now, scheduled_for, retry, |task| {
            opened = Opened::Failed;
            match self.open_session(task) {
                Ok(session) => {
                    let sid = session.id.clone();
                    opened = Opened::Ready(session);
                    Ok(sid)
                }
                Err(reason) => Err(reason),
            }
        });
        let task = match claimed {
            Ok(task) => task,
            Err(reason) => {
                return Err(match opened {
                    // 占任务那一步就被挡住了：什么都没发生
                    Opened::NotTried => NotStarted { reason, recorded: false },
                    // 会话开出来了，却没能写进磁盘：删掉它，不留一个没跑过的空会话
                    Opened::Ready(session) => {
                        let _ = self.harness.delete_session(&session.id);
                        NotStarted { reason, recorded: false }
                    }
                    // 会话没开出来（工作文件夹没了、项目的模型偏好用不了……）：和开始以后失败一样，记一次失败的运行
                    Opened::Failed => {
                        let recorded =
                            if let Ok(task) = self.claim(id, now, scheduled_for, retry, |_| Ok(String::new())) {
                                self.record(&task.id, "", RunStatus::Failed, reason.clone());
                                true
                            } else {
                                false
                            };
                        NotStarted { reason, recorded }
                    }
                });
            }
        };
        let session = match opened {
            Opened::Ready(session) => session,
            // 占下了任务就一定开过会话
            _ => unreachable!("a claimed task always carries its session"),
        };
        let sid = session.id.clone();
        let previous_latest = session.meta().latest_run.as_ref().map(|run| run.id);
        let run_id_hint = session
            .meta()
            .schedule_run_id
            .or_else(|| task.last_run.as_ref().and_then(|run| run.id.as_ref()?.parse().ok()));
        // 在发消息前注册范围与金额上限；守卫随后移入收尾任务，在树空闲且验证完成后才释放。
        let scope_guard = task
            .task_spec
            .as_ref()
            .and_then(|spec| spec.scope.clone())
            .map(|scope| djg_core::task_spec::register_task_scope(&session.meta().root_id(), scope));
        let cost_guard =
            match task.task_spec.as_ref().and_then(|spec| spec.budget.as_ref()).and_then(|budget| budget.budget_micros)
            {
                Some(micros) => match djg_core::task_spec::register_run_cost_limit(&session.meta().root_id(), micros) {
                    Ok(guard) => Some(guard),
                    Err(e) => {
                        let _ = self.harness.delete_session(&sid);
                        self.record(&task.id, "", RunStatus::Failed, e.0.clone());
                        return Err(NotStarted { reason: e.0, recorded: true });
                    }
                },
                None => None,
            };
        let harness = &self.harness;
        if let Err(e) = harness.send_message(&sid, vec![Part::text(task.prompt.clone())], SendMode::Queue) {
            let _ = harness.delete_session(&sid);
            // 会话已删除：清掉运行记录里的 session_id，否则 record 会把预留的每日额度当成已经花掉
            let _ = self.update_tasks(|tasks| {
                if let Some(run) = tasks.iter_mut().find(|t| t.id == task.id).and_then(|t| t.last_run.as_mut())
                    && run.session_id == sid
                {
                    run.session_id.clear();
                }
                Ok(())
            });
            self.record(&task.id, "", RunStatus::Failed, e.to_string());
            return Err(NotStarted { reason: e.to_string(), recorded: true });
        }
        log::debug!("定时任务开始运行");

        let inner = self.clone();
        let task_id = task.id.clone();
        let task_spec = task.task_spec.clone();
        let prompt_text = task.prompt.clone();
        harness.spawn(async move {
            inner.harness.wait_tree_idle(&session.id).await;
            let meta_after = session.meta();
            let run_id = meta_after
                .latest_run
                .as_ref()
                .map(|run| run.id)
                .filter(|id| Some(*id) != previous_latest)
                .or(run_id_hint);
            let (status, message) = if let Some(error) = session.save_error() {
                (RunStatus::Failed, ::djg_l10n::t!("会话记录未保存，请核对运行结果：{error}"; error: error))
            } else {
                session.run_outcome()
            };
            // 仅配置了 task_spec 的任务写执行证据与验证报告；旧任务行为不变，不伪造验证结论。
            if let Some(spec) = &task_spec
                && let Some(run_id) = run_id
            {
                let verification = match &spec.verification {
                    Some(vspec) => Some(
                        djg_core::task_spec::evaluate_verification(
                            vspec,
                            &meta_after.workspace,
                            None,
                            djg_core::task_spec::recommended_verify_timeout(vspec),
                        )
                        .await,
                    ),
                    None => None,
                };
                let mut facts = djg_core::task_spec::run_event_facts(&inner.harness, &session, run_id);
                facts.status = Some(status);
                facts.message = message.clone();
                if facts.failure.is_none() {
                    facts.failure =
                        meta_after.latest_run.as_ref().filter(|run| run.id == run_id).and_then(|run| run.failure);
                }
                let mut input =
                    djg_core::task_spec::TaskEvidenceInput::from_facts(&session, &prompt_text, run_id, &facts);
                input.status = status;
                input.message = message.clone();
                input.verification = verification;
                if let Err(e) = djg_core::task_spec::save_task_run_evidence(&inner.harness, &input) {
                    log::warn!("定时任务执行证据落盘失败（任务 {task_id}，运行 {run_id}）：{e}");
                }
            }
            drop(scope_guard);
            drop(cost_guard);
            inner.record(&task_id, &session.id, status, message);
        });
        Ok(sid)
    }

    /// 开出一次运行的会话：按任务定好模型、权限和沙箱。`task` 是已经占下来的任务，带着这次的运行记录。
    fn open_session(&self, task: &Task) -> Result<Arc<Session>, String> {
        if let Some(error) = self.harness.scheduled_storage_warning() {
            return Err(error);
        }
        let workspace = match task.workspace.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => self
                .config
                .ensure_default_workspace()
                .map_err(|e| ::djg_l10n::t!("无法创建默认工作文件夹：{e}"; e: e))?,
        };
        if !workspace.is_dir() {
            return Err(::djg_l10n::t!("工作文件夹不存在：{}", workspace.display()));
        }
        if let Some(spec) = &task.task_spec {
            spec.validate(&workspace).map_err(|e| e.0)?;
        }
        let title = format!("{} · {}", task.name, Local::now().format("%m-%d %H:%M"));
        let session = self.harness.new_scheduled_session(workspace, task, title).map_err(|e| e.to_string())?;
        // 这一步没成时会话已经建出来了：删掉再报错
        if let Err(e) = self.harness.update_session(
            &session.id,
            SessionPatch {
                model: task.model.clone(),
                reasoning_effort: task.reasoning_effort,
                permission_mode: Some(task.permission_mode),
                sandbox_mode: Some(task.sandbox_mode),
                tool_mode: None,
            },
        ) {
            let _ = self.harness.delete_session(&session.id);
            return Err(e.to_string());
        }
        Ok(session)
    }

    fn record(&self, task_id: &str, session_id: &str, status: RunStatus, message: String) {
        let session = (!session_id.is_empty()).then(|| self.harness.session(session_id).ok()).flatten();
        let used = session.as_ref().map(|session| session.meta().reserved_tokens);
        // 结束时从会话里读出的几项事实（执行了几条命令、有没有被平台挡下）跟着结局一起写进运行记录；
        // 之后的汇报、报告、通知都读记录，不再回扫会话日志
        let digest = session.as_ref().map(|session| session.with_events(runstate::digest_session));
        let mut finished: Option<(Task, RunRecord)> = None;
        let result = self.update(|tasks, ledger| {
            if let Some(task) = tasks.iter_mut().find(|t| t.id == task_id)
                && let Some(run) = task.last_run.as_mut()
                && run.status == RunStatus::Running
                && (session_id.is_empty() || run.session_id == session_id)
            {
                if run.budget_day.as_deref() == Some(ledger.day.as_str()) {
                    let charged = used.unwrap_or(if run.session_id.is_empty() { 0 } else { run.reserved_daily });
                    ledger.reserved = ledger.reserved.saturating_sub(run.reserved_daily.saturating_sub(charged));
                }
                run.status = status;
                run.finished_at = Some(now_ms());
                run.message = message.clone();
                if run.agent_run_id.is_none() {
                    run.agent_run_id = session
                        .as_ref()
                        .and_then(|s| s.meta().schedule_run_id)
                        .or_else(|| run.id.as_deref().and_then(|id| uuid::Uuid::parse_str(id).ok()));
                }
                if let Some(digest) = digest.as_ref() {
                    run.platform_blocked = digest.platform_blocked > 0;
                    run.commands = Some(CommandCount {
                        total: digest.commands.len() as u32,
                        failed: digest.failed_commands() as u32,
                    });
                }
                let run = run.clone();
                finished = Some((task.clone(), run));
            }
            Ok(())
        });
        if result.is_err() {
            self.pending_results.lock().push((task_id.into(), session_id.into(), status, message));
        } else {
            if !session_id.is_empty() {
                self.prune(task_id, session_id);
            }
            if let Some((task, run)) = finished {
                self.after_finish(&task, &run, digest.as_ref());
            }
        }
    }

    fn prune(&self, task_id: &str, current: &str) {
        let keep = self.config.get().schedule.keep_runs as usize;
        if keep == 0 {
            return;
        }
        let mut runs: Vec<_> = self
            .harness
            .list_sessions()
            .into_iter()
            .filter(|m| m.schedule_task_id.as_deref() == Some(task_id) && !m.is_archived() && !m.pinned)
            .collect();
        runs.sort_by_key(|m| std::cmp::Reverse(m.created_at));
        for meta in runs.into_iter().skip(keep) {
            if meta.id == current
                || !meta.pending_inputs.is_empty()
                || meta.last_completed_at.is_none()
                || self.harness.agent_status(&meta.id).is_busy()
                || self.harness.jobs_of(&meta.id).iter().any(|j| j.status.is_running())
            {
                continue;
            }
            if let Err(e) = self.harness.archive_old_run(&meta.id) {
                log::warn!("归档过期定时记录失败：{e}");
            }
        }
    }
}

fn push_recent<T>(items: &mut Vec<T>, value: T) {
    items.push(value);
    if items.len() > REPORT_HISTORY_LIMIT {
        items.drain(..items.len() - REPORT_HISTORY_LIMIT);
    }
}

fn load(file: &std::path::Path) -> Result<FileData, String> {
    match std::fs::read_to_string(file) {
        Ok(text) => serde_json::from_str::<FileData>(&text)
            .map_err(|e| ::djg_l10n::t!("定时任务清单无法解析，已保留原文件：{e}"; e: e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(FileData::default()),
        Err(e) => Err(::djg_l10n::t!("读取定时任务清单失败：{e}"; e: e)),
    }
}

#[cfg(test)]
mod flow_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::schedule::Schedule;

    #[tokio::test]
    async fn 历史轮换保护置顶和手动续聊且允许全部保留() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let paths = crate::AppPaths::at(dir.clone());
        paths.ensure().unwrap();
        let config = ConfigStore::open(paths);
        let h = Harness::builder(tokio::runtime::Handle::current()).build();
        let scheduler = Scheduler::new(h.clone(), config.clone(), Workbench::in_memory());
        let task = Task::new("test", "test", Schedule::Every { minutes: 3 }, now_ms());
        let create = || {
            let s = h.new_scheduled_session(dir.clone(), &task, "run".into()).unwrap();
            s.append(djg_core::EventKind::UserMessage {
                parts: vec![Part::text("start")],
                injected: false,
                queued_id: None,
                model: None,
            });
            s.mark_completed(Utc::now());
            s
        };
        let old = create();
        let pinned = create();
        h.pin_session(&pinned.id, true).unwrap();
        let kept = create();
        kept.append(djg_core::EventKind::UserMessage {
            parts: vec![Part::text("again")],
            injected: false,
            queued_id: None,
            model: None,
        });
        let current = create();
        config.update(|c| c.schedule.keep_runs = 0).unwrap();
        scheduler.0.prune(&task.id, &current.id);
        assert!(!old.meta().is_archived());
        config.update(|c| c.schedule.keep_runs = 1).unwrap();
        scheduler.0.prune(&task.id, &current.id);
        assert!(old.meta().is_archived());
        assert!(!pinned.meta().is_archived() && !kept.meta().is_archived() && !current.meta().is_archived());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 保留运行中一次性任务并保护调度状态() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let paths = crate::AppPaths::at(dir.clone());
        paths.ensure().unwrap();
        let harness = Harness::builder(tokio::runtime::Handle::current()).build();
        let config = ConfigStore::open(paths);
        let scheduler = Scheduler::new(harness.clone(), config.clone(), Workbench::in_memory());
        scheduler.0.open().unwrap();
        let now = now_ms();
        let task = Task::new("test", "test", Schedule::Once { at: now + 60_000 }, now);
        scheduler.upsert(task.clone()).unwrap();
        let claimed =
            scheduler.0.claim(&task.id, now + 60_000, Some(now + 60_000), None, |_| Ok(String::new())).unwrap();
        assert!(!claimed.enabled && claimed.next_run.is_none());
        assert!(scheduler.has_active());
        let second = Scheduler::new(harness, config, Workbench::in_memory());
        assert!(second.0.open().is_err());
        assert!(scheduler.remove(&task.id).is_err());
        scheduler.0.record(&task.id, "", RunStatus::Done, String::new());
        assert!(!scheduler.has_active());

        // 写入失败的新任务不能留在内存里。
        std::fs::remove_file(&scheduler.0.file).unwrap();
        std::fs::create_dir(&scheduler.0.file).unwrap();
        let second = Task::new("test", "test", Schedule::Every { minutes: 1 }, now);
        assert!(scheduler.upsert(second.clone()).is_err());
        assert!(scheduler.get(&second.id).is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 旧版无沙箱任务仍须复核才能启用并保留原配置() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let paths = crate::AppPaths::at(dir.clone());
        paths.ensure().unwrap();
        let mut unreviewed = Task::new("unsandboxed", "pwd", Schedule::Every { minutes: 5 }, now_ms());
        unreviewed.sandbox_mode = djg_core::SandboxMode::DangerFullAccess;
        std::fs::write(
            paths.schedules_file(),
            serde_json::to_vec(&serde_json::json!({ "tasks": [unreviewed] })).unwrap(),
        )
        .unwrap();

        let harness = Harness::builder(tokio::runtime::Handle::current()).build();
        let config = ConfigStore::open(paths);
        let scheduler = Scheduler::new(harness, config, Workbench::in_memory());
        scheduler.0.open().unwrap();

        let task = scheduler.get(&unreviewed.id).unwrap();
        assert!(!task.enabled);
        assert!(scheduler.set_enabled(&task.id, true).is_err());
        assert!(scheduler.0.claim(&task.id, now_ms(), None, None, |_| Ok(String::new())).is_err());

        let mut reviewed = task;
        reviewed.enabled = true;
        scheduler.upsert(reviewed.clone()).unwrap();
        let saved = scheduler.get(&reviewed.id).unwrap();
        assert!(saved.reviewed_policy);
        assert_eq!(saved.sandbox_mode, djg_core::SandboxMode::DangerFullAccess);
        let claimed = scheduler.0.claim(&saved.id, now_ms(), None, None, |_| Ok(String::new())).unwrap();
        assert_eq!(claimed.sandbox_mode, djg_core::SandboxMode::DangerFullAccess);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
