//! 后台任务：后台命令与后台子 Agent 的统一抽象。

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use parking_lot::{Mutex, RwLock};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::event::{Bus, HarnessEvent, LiveEvent};

const MAX_OUTPUT_BYTES: usize = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Command,
    Subagent,
}

#[derive(Clone, Debug, PartialEq)]
pub enum JobStatus {
    Running,
    Completed { exit_code: Option<i32> },
    Failed(String),
    Killed,
}

impl JobStatus {
    pub fn is_running(&self) -> bool {
        matches!(self, JobStatus::Running)
    }

    pub fn label(&self) -> String {
        match self {
            JobStatus::Running => ::djg_l10n::t!("运行中").to_string(),
            JobStatus::Completed { exit_code: Some(0) } | JobStatus::Completed { exit_code: None } => {
                ::djg_l10n::t!("已完成").to_string()
            }
            JobStatus::Completed { exit_code: Some(c) } => ::djg_l10n::t!("已结束（退出码 {c}）"; c: c),
            JobStatus::Failed(e) => ::djg_l10n::t!("失败：{e}"; e: e),
            JobStatus::Killed => ::djg_l10n::t!("已终止").to_string(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct JobInfo {
    pub id: String,
    pub session_id: String,
    pub run_id: Option<uuid::Uuid>,
    pub label: String,
    pub kind: JobKind,
    pub status: JobStatus,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct Output {
    text: String,
    read_upto: usize,
}

struct Job {
    info: Mutex<JobInfo>,
    output: Mutex<Output>,
    cancel: CancellationToken,
    status_tx: watch::Sender<JobStatus>,
    /// 每次追加新输出时递增的版本号（watch），供 `job_output` 按「新输出或结束」唤醒。
    output_ver: watch::Sender<u64>,
    /// 正在 `wait` 这个任务的调用数。任务结束时有人在等，就不再另发完成通知
    /// （等待者会直接拿到结果）。
    waiters: AtomicUsize,
}

/// 与完成分支共用 `job.info` 锁来增减 `waiters`：保证完成方读到 `waiters == 0` 与之后唤醒等待者之间不会插入新的 wait。
struct WaitGuard(Arc<Job>);

impl WaitGuard {
    fn new(job: &Arc<Job>) -> Self {
        let _info = job.info.lock();
        job.waiters.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(job))
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let _info = self.0.info.lock();
        self.0.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 交给任务执行体的句柄。
#[derive(Clone)]
pub struct JobHandle {
    job: Arc<Job>,
    pub cancel: CancellationToken,
}

impl JobHandle {
    pub fn append(&self, s: &str) {
        if s.is_empty() {
            return;
        }
        {
            let mut out = self.job.output.lock();
            out.text.push_str(s);
            if out.text.len() > MAX_OUTPUT_BYTES {
                let mut cut = out.text.len() / 2;
                while !out.text.is_char_boundary(cut) {
                    cut += 1;
                }
                out.text.drain(..cut);
                out.read_upto = out.read_upto.saturating_sub(cut);
            }
        }
        self.job.output_ver.send_modify(|v| *v = v.wrapping_add(1));
    }
}

pub type FinishHook = Arc<dyn Fn(&JobInfo, &str) + Send + Sync>;

pub type LimitFn = Arc<dyn Fn() -> usize + Send + Sync>;

pub struct JobManager {
    jobs: Mutex<IndexMap<String, Arc<Job>>>,
    max_jobs: LimitFn,
    bus: Bus,
    rt: tokio::runtime::Handle,
    on_finish: RwLock<Option<FinishHook>>,
}

impl JobManager {
    pub fn new(bus: Bus, rt: tokio::runtime::Handle, max_jobs: usize) -> Self {
        let fixed = max_jobs.max(1);
        Self::with_limit(bus, rt, Arc::new(move || fixed))
    }

    pub fn with_limit(bus: Bus, rt: tokio::runtime::Handle, max_jobs: LimitFn) -> Self {
        Self { max_jobs, jobs: Mutex::new(IndexMap::new()), bus, rt, on_finish: RwLock::new(None) }
    }

    /// 任务结束时的回调（参数：任务信息、输出末尾）。
    pub fn set_on_finish(&self, f: FinishHook) {
        *self.on_finish.write() = Some(f);
    }

    pub fn spawn<F, Fut>(
        &self,
        session_id: &str,
        run_id: Option<uuid::Uuid>,
        caller_cancel: &CancellationToken,
        label: impl Into<String>,
        kind: JobKind,
        f: F,
    ) -> Result<String, String>
    where
        F: FnOnce(JobHandle) -> Fut + Send + 'static,
        Fut: Future<Output = JobStatus> + Send + 'static,
    {
        let id = format!("job_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let (status_tx, _rx) = watch::channel(JobStatus::Running);
        let (output_ver, _) = watch::channel(0u64);
        let job = Arc::new(Job {
            info: Mutex::new(JobInfo {
                id: id.clone(),
                session_id: session_id.to_string(),
                run_id,
                label: label.into(),
                kind,
                status: JobStatus::Running,
                started_at: Utc::now(),
                finished_at: None,
            }),
            output: Mutex::new(Output::default()),
            cancel: CancellationToken::new(),
            status_tx,
            output_ver,
            waiters: AtomicUsize::new(0),
        });
        {
            let mut jobs = self.jobs.lock();
            if caller_cancel.is_cancelled() {
                return Err(::djg_l10n::t!("任务已中断。").into());
            }
            let limit = (self.max_jobs)().max(1);
            if jobs.values().filter(|j| j.info.lock().status.is_running()).count() >= limit {
                return Err(::djg_l10n::t!("后台任务数量已达上限，请等待已有任务结束。").into());
            }
            prune_finished_jobs(&mut jobs, session_id);
            jobs.insert(id.clone(), job.clone());
        }
        self.bus.emit(HarnessEvent::Live { session_id: session_id.to_string(), event: LiveEvent::JobsChanged });

        let handle = JobHandle { job: job.clone(), cancel: job.cancel.clone() };
        let bus = self.bus.clone();
        let on_finish = self.on_finish.read().clone();
        let session_id = session_id.to_string();
        self.rt.spawn(async move {
            struct JobPanicGuard {
                job: Arc<Job>,
                bus: Bus,
                session_id: String,
                done: bool,
            }
            impl Drop for JobPanicGuard {
                fn drop(&mut self) {
                    if self.done {
                        return;
                    }
                    let failed = JobStatus::Failed("background job panicked".into());
                    {
                        let mut info = self.job.info.lock();
                        if info.status.is_running() {
                            info.status = failed.clone();
                            info.finished_at = Some(Utc::now());
                        }
                    }
                    self.job.status_tx.send_replace(failed);
                    self.bus.emit(HarnessEvent::Live {
                        session_id: self.session_id.clone(),
                        event: LiveEvent::JobsChanged,
                    });
                }
            }

            let mut guard =
                JobPanicGuard { job: job.clone(), bus: bus.clone(), session_id: session_id.clone(), done: false };
            let mut status = f(handle).await;
            if job.cancel.is_cancelled() {
                status = JobStatus::Killed;
            }
            // 读 waiters 与写终态放在同一把 info 锁里（wait 登记 waiters 也用这把锁），消除先读后写的竞态窗口。
            let (info, had_waiters) = {
                let mut info = job.info.lock();
                info.status = status.clone();
                info.finished_at = Some(Utc::now());
                let had = job.waiters.load(Ordering::SeqCst) > 0;
                (info.clone(), had)
            };
            guard.done = true;
            job.status_tx.send_replace(status);
            bus.emit(HarnessEvent::Live { session_id, event: LiveEvent::JobsChanged });
            if !had_waiters && let Some(cb) = on_finish {
                let tail = {
                    let out = job.output.lock();
                    tail_chars(&out.text, 4000)
                };
                cb(&info, &tail);
            }
        });
        Ok(id)
    }

    pub fn info(&self, id: &str) -> Option<JobInfo> {
        self.jobs.lock().get(id).map(|j| j.info.lock().clone())
    }

    /// 读取自上次读取以来的新输出。
    pub fn read_output(&self, id: &str) -> Option<(String, JobInfo)> {
        let job = self.jobs.lock().get(id).cloned()?;
        let text = {
            let mut out = job.output.lock();
            let from = out.read_upto.min(out.text.len());
            let new = out.text[from..].to_string();
            out.read_upto = out.text.len();
            new
        };
        let info = job.info.lock().clone();
        Some((text, info))
    }

    /// 等待任务结束或超时，返回最新状态。
    pub async fn wait(&self, id: &str, timeout: Duration) -> Option<JobInfo> {
        let job = self.jobs.lock().get(id).cloned()?;
        let mut rx = job.status_tx.subscribe();
        {
            let _guard = WaitGuard::new(&job);
            let _ = tokio::time::timeout(timeout, rx.wait_for(|s| !s.is_running())).await;
        }
        let info = job.info.lock().clone();
        Some(info)
    }

    /// 等到「有新输出」或「任务结束」或超时：满足任一立即返回最新任务信息。
    pub async fn wait_new_output(&self, id: &str, timeout: Duration) -> Option<JobInfo> {
        let job = self.jobs.lock().get(id).cloned()?;
        let mut out_rx = job.output_ver.subscribe();
        let mut status_rx = job.status_tx.subscribe();
        let has_new = |job: &Job| {
            let out = job.output.lock();
            let info = job.info.lock();
            out.read_upto < out.text.len() || !info.status.is_running()
        };
        let fut = async {
            while !has_new(&job) {
                tokio::select! {
                    r = out_rx.changed() => { if r.is_err() { break; } }
                    r = status_rx.changed() => { if r.is_err() { break; } }
                }
            }
        };
        let _ = tokio::time::timeout(timeout, fut).await;
        let info = job.info.lock().clone();
        Some(info)
    }

    pub fn kill(&self, id: &str) -> bool {
        match self.jobs.lock().get(id) {
            Some(job) => {
                job.cancel.cancel();
                true
            }
            None => false,
        }
    }

    /// 任务先更新状态，再投递结束通知。投递完之前执行体一直持有自己的引用。
    pub(crate) fn active_sessions(&self) -> std::collections::HashSet<String> {
        self.jobs
            .lock()
            .values()
            .filter(|job| Arc::strong_count(job) > 1)
            .map(|job| job.info.lock().session_id.clone())
            .collect()
    }

    pub fn running_count(&self) -> usize {
        self.jobs.lock().values().filter(|job| job.info.lock().status.is_running()).count()
    }

    pub fn active_run_ids(&self) -> std::collections::HashSet<uuid::Uuid> {
        self.jobs
            .lock()
            .values()
            .filter_map(|job| {
                let info = job.info.lock();
                if info.status.is_running() { info.run_id } else { None }
            })
            .collect()
    }

    pub fn list_run(&self, run_id: uuid::Uuid) -> Vec<JobInfo> {
        self.jobs
            .lock()
            .values()
            .filter_map(|job| {
                let info = job.info.lock();
                (info.run_id == Some(run_id)).then(|| info.clone())
            })
            .collect()
    }

    pub fn kill_run(&self, run_id: uuid::Uuid) {
        for job in self.jobs.lock().values() {
            if job.info.lock().run_id == Some(run_id) {
                job.cancel.cancel();
            }
        }
    }

    pub fn list(&self, session_id: &str) -> Vec<JobInfo> {
        self.jobs.lock().values().map(|j| j.info.lock().clone()).filter(|i| i.session_id == session_id).collect()
    }

    pub fn kill_all_for(&self, session_id: &str) {
        for job in self.jobs.lock().values() {
            if job.info.lock().session_id == session_id {
                job.cancel.cancel();
            }
        }
    }

    /// 终止所有任务（退出应用时用）。
    pub fn kill_all(&self) {
        for job in self.jobs.lock().values() {
            job.cancel.cancel();
        }
    }

    /// 会话删掉之后：终止它的任务，连任务记录（含最多 1MB 的输出）一起清掉。
    pub fn forget_session(&self, session_id: &str) {
        self.kill_all_for(session_id);
        self.jobs.lock().retain(|_, job| job.info.lock().session_id != session_id);
    }

    /// 只终止后台子 Agent（用户点「停止」时：开发服务器之类的后台命令应保留）。
    pub fn kill_subagents_for(&self, session_id: &str) {
        for job in self.jobs.lock().values() {
            let info = job.info.lock();
            if info.session_id == session_id && info.kind == JobKind::Subagent {
                job.cancel.cancel();
            }
        }
    }
}

/// 每个会话最多保留的已完成后台任务记录数，避免长会话无界堆积（每条输出缓冲上限 1 MiB）。
const MAX_FINISHED_PER_SESSION: usize = 32;

fn prune_finished_jobs(jobs: &mut IndexMap<String, Arc<Job>>, session_id: &str) {
    let mut finished_ids = Vec::new();
    for (id, job) in jobs.iter() {
        let info = job.info.lock();
        if info.session_id == session_id && !info.status.is_running() && Arc::strong_count(job) == 1 {
            finished_ids.push(id.clone());
        }
    }
    if finished_ids.len() >= MAX_FINISHED_PER_SESSION {
        let drop_count = finished_ids.len() + 1 - MAX_FINISHED_PER_SESSION;
        for id in finished_ids.into_iter().take(drop_count) {
            jobs.shift_remove(&id);
        }
    }
}

fn tail_chars(s: &str, n: usize) -> String {
    let total = s.chars().count();
    if total <= n { s.to_string() } else { s.chars().skip(total - n).collect() }
}
