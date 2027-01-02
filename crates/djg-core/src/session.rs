use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::context::{ContextFilter, MaskStats, Verdict};
use crate::event::{Bus, EventKind, HarnessEvent, SessionEvent};
use crate::llm::{ModelRef, ReasoningEffort};
use crate::message::{Message, Role, Usage};
use crate::settings::{PermissionMode, SandboxMode, ToolMode};
use crate::store::SessionStore;

/// 新会话的标题，用当前语言说。
pub fn default_title() -> &'static str {
    ::djg_l10n::t!("新会话")
}

/// 这个标题是不是「新会话」——会话可能是在别的语言下建的，所以十种语言的说法都算。
pub fn is_default_title(title: &str) -> bool {
    ::djg_l10n::is_translation_of("新会话", title) // l10n:ignore
}

/// 界面上显示会话标题：还是默认标题的话，换成当前语言的说法。
pub fn display_title(title: &str) -> &str {
    if is_default_title(title) { default_title() } else { title }
}

/// 工具调用被中断时，写在结果位置的一句话。
fn interrupted_result() -> &'static str {
    ::djg_l10n::t!("[该工具调用被中断，没有记录到结果]")
}

// l10n:ignore
pub const COMPACTION_PREFIX: &str = "之前的对话已被压缩。以下是此前工作的摘要，请基于它继续，无需向用户重复：\n\n";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ParentLink {
    pub session_id: String,
    pub root_session_id: String,
    pub call_id: String,
    pub depth: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_run_id: Option<uuid::Uuid>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LatestRun {
    pub id: uuid::Uuid,
    pub started_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<crate::schedule::RunStatus>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    /// 失败的结构化原因（旧会话没有）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<crate::FailureKind>,
}

/// `set_run_budget` 保存的会话预算快照。
#[derive(Clone, Debug)]
pub struct SessionBudgetSnapshot {
    pub run_budget: Option<crate::task_spec::BudgetSpec>,
    pub token_budget: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub title_locked: bool,
    pub workspace: PathBuf,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default)]
    pub model: Option<ModelRef>,
    /// 当前会话获准使用的数据接收方摘要。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_recipient: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub global_workspace: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mode: Option<crate::memory::MemoryMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    /// 单次运行的步数/并发/超时预算；由 `settings_for` 取最小值叠加。无人值守运行器按会话或单次运行设置并恢复。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_budget: Option<crate::task_spec::BudgetSpec>,
    #[serde(default)]
    pub reserved_tokens: u64,
    #[serde(skip)]
    pub storage_needs_repair: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_inputs: Vec<crate::QueuedMessage>,
    #[serde(default)]
    pub scheduled_network: bool,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    #[serde(default)]
    pub tool_mode: ToolMode,
    #[serde(default)]
    pub parent: Option<ParentLink>,
    /// 子 Agent 的角色标识（general / explore / 内置或自己建的角色）。
    #[serde(default)]
    pub profile: Option<String>,
    /// 子 Agent 启动时固定下来的角色（版本、说明和限制）。旧版本写下的子会话没有。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<crate::subagent::RolePin>,
    #[serde(default)]
    pub usage: Usage,
    /// 归档的时间。有值就不在会话列表里出现（记录仍留在磁盘上，可以恢复）；旧版本写下的文件里没有这个字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<DateTime<Utc>>,
    /// 由哪个定时任务开出来的（手动开的会话没有）。这样的会话是无人值守的：不能向用户提问，界面上带一个小钟标记。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_task_id: Option<String>,
    /// 任务属于哪个检查组（用于组预算和汇总）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_run_id: Option<uuid::Uuid>,
    /// 是否置顶此对话。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pinned: bool,
    /// 是否标为未读。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unread: bool,
    /// 最近一次执行完成的时间。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_completed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_run: Option<LatestRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_through_seq: Option<u64>,
    /// 进入规划模式前的模型（退出或批准计划时可恢复）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_plan_model: Option<ModelRef>,
    /// 进入规划模式前的思考强度（退出或批准计划时可恢复）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_plan_effort: Option<ReasoningEffort>,
}

impl SessionMeta {
    pub fn is_child(&self) -> bool {
        self.parent.is_some()
    }

    pub fn is_scheduled(&self) -> bool {
        self.schedule_task_id.is_some()
    }

    pub fn is_archived(&self) -> bool {
        self.archived_at.is_some()
    }

    pub fn root_id(&self) -> String {
        self.parent.as_ref().map(|p| p.root_session_id.clone()).unwrap_or_else(|| self.id.clone())
    }

    pub fn depth(&self) -> u32 {
        self.parent.as_ref().map(|p| p.depth).unwrap_or(0)
    }
}

struct Inner {
    meta: SessionMeta,
    events: Vec<SessionEvent>,
    next_seq: u64,
    saved_events: usize,
    meta_dirty: bool,
    meta_version: u64,
    /// 内存事件投影的版本号：每次事件列表实际变化时加一（含修复重建），供上下文缓存做精确失效判断，不落盘。
    events_rev: u64,
    active_start: usize,
    save_error: Option<String>,
    deleted: bool,
    /// 执行期间用户已确认可切换的目标接收方指纹：不打断在途回合，等新消息轮到执行时再写入 `meta.model_recipient`。
    confirmed_recipients: std::collections::HashSet<String>,
}

pub struct Session {
    pub id: String,
    inner: RwLock<Inner>,
    /// 元数据落盘一次只做一个，而且每次都在拿到这把锁之后才取最新的快照；
    /// 否则先取了快照、后落盘的一方会拿旧状态盖掉别人刚写好的新状态（比如刚打上的归档标记）。
    meta_save: Mutex<()>,
    store: Arc<dyn SessionStore>,
    bus: Bus,
    input_samples: Mutex<std::collections::VecDeque<InputSample>>,
    image_b64_cache: Mutex<HashMap<String, String>>,
}

struct InputSample {
    model: ModelRef,
    recipient: String,
    underestimated: u64,
}

/// 工具回执相对磁盘的状态。写入已经发生时，只有 `Saved` 才能作为关闭写前意图的依据：
/// `Pending` 的回执在进程重启后不存在，提前关闭意图会让恢复扫描跳过这笔未确认的写入。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReceiptState {
    /// 没有回执。
    Missing,
    /// 回执只在内存里，尚未落盘。
    Pending,
    /// 回执已落盘。
    Saved,
}

impl Session {
    pub fn create(meta: SessionMeta, store: Arc<dyn SessionStore>, bus: Bus) -> std::io::Result<Arc<Session>> {
        store.create(&meta)?;
        Ok(Arc::new(Session {
            id: meta.id.clone(),
            inner: RwLock::new(Inner {
                meta,
                events: Vec::new(),
                next_seq: 0,
                saved_events: 0,
                meta_dirty: false,
                meta_version: 0,
                events_rev: 1,
                active_start: 0,
                save_error: None,
                deleted: false,
                confirmed_recipients: std::collections::HashSet::new(),
            }),
            meta_save: Mutex::new(()),
            input_samples: Mutex::default(),
            image_b64_cache: Mutex::default(),
            store,
            bus,
        }))
    }

    pub fn restore(
        mut meta: SessionMeta,
        events: Vec<SessionEvent>,
        store: Arc<dyn SessionStore>,
        bus: Bus,
    ) -> Arc<Session> {
        for event in &events {
            if meta.forked_through_seq.is_none_or(|seq| event.seq > seq) {
                apply_run(&mut meta, event);
            }
        }
        if !meta.pending_inputs.is_empty() {
            for event in &events {
                if let EventKind::UserMessage { queued_id: Some(id), .. }
                | EventKind::SleepStarted { queued_id: Some(id), .. } = event.kind
                {
                    meta.pending_inputs.retain(|m| m.id != id);
                }
            }
        }
        let next_seq = events.iter().map(|e| e.seq).max().unwrap_or(0);
        let saved_events = events.len();
        let active_start = events
            .iter()
            .rev()
            .find_map(|e| match e.kind {
                EventKind::Compaction { first_kept_seq, .. } => {
                    Some(events.partition_point(|x| x.seq < first_kept_seq))
                }
                _ => None,
            })
            .unwrap_or_default();
        let save_error = meta
            .storage_needs_repair
            .then(|| ::djg_l10n::t!("会话记录异常，原文件已保留。请从侧栏创建分支以恢复可读消息，或导出文本。").into());
        Arc::new(Session {
            id: meta.id.clone(),
            inner: RwLock::new(Inner {
                meta,
                events,
                next_seq,
                saved_events,
                meta_dirty: false,
                meta_version: 0,
                events_rev: 1,
                active_start,
                save_error,
                deleted: false,
                confirmed_recipients: std::collections::HashSet::new(),
            }),
            meta_save: Mutex::new(()),
            input_samples: Mutex::default(),
            image_b64_cache: Mutex::default(),
            store,
            bus,
        })
    }

    pub fn meta(&self) -> SessionMeta {
        self.inner.read().meta.clone()
    }

    /// 在读锁内借用元数据做轻量读取，避免深拷贝整个 `SessionMeta`（尤其其中的 `pending_inputs` 正文）。
    /// 回调内不要重入会话写方法或执行磁盘 I/O。
    pub fn with_meta<R>(&self, f: impl FnOnce(&SessionMeta) -> R) -> R {
        f(&self.inner.read().meta)
    }

    pub fn events_revision(&self) -> u64 {
        self.inner.read().events_rev
    }

    /// 标记会话已删除，阻止在途后台任务继续向已删除目录落盘或广播事件。
    pub(crate) fn mark_deleted(&self) {
        let _saving = self.meta_save.lock();
        self.inner.write().deleted = true;
    }

    pub fn claim_writer(&self) -> crate::Result<crate::store::WriterGuard> {
        if self.inner.read().meta.storage_needs_repair {
            return Err(crate::Error::msg(::djg_l10n::t!(
                "会话记录异常，原文件已保留。请从侧栏创建分支以恢复可读消息，或导出文本。"
            )));
        }
        Ok(self.store.claim(&self.id)?)
    }

    pub(crate) fn save_queue(&self, queue: Vec<crate::QueuedMessage>) -> crate::Result<()> {
        let _saving = self.meta_save.lock();
        let _writer = self.claim_writer()?;
        if self.has_unsaved_events() {
            let error_changed = self.save_events_unlocked(false);
            if let Some(reason) = self.save_error() {
                if error_changed {
                    self.bus.emit(HarnessEvent::SessionsChanged);
                }
                return Err(crate::Error::msg(reason));
            }
        }
        let mut inner = self.inner.write();
        if inner.deleted {
            return Ok(());
        }
        if let Some(reason) = &inner.save_error {
            return Err(crate::Error::msg(reason));
        }
        let mut updated = inner.meta.clone();
        updated.pending_inputs = queue;
        self.retry_transient_io(|| self.store.save_meta(&updated))?;
        inner.meta = updated;
        inner.meta_version += 1;
        Ok(())
    }

    pub fn workspace(&self) -> PathBuf {
        self.inner.read().meta.workspace.clone()
    }

    pub fn events(&self) -> Vec<SessionEvent> {
        self.inner.read().events.clone()
    }

    pub fn run_outcome(&self) -> (crate::schedule::RunStatus, String) {
        crate::schedule::run_outcome(&self.inner.read().events)
    }
    pub(crate) fn last_batch_failed(&self, count: usize) -> bool {
        let inner = self.inner.read();
        inner
            .events
            .iter()
            .rev()
            .filter_map(|e| match e.kind {
                EventKind::ToolResult { is_error, .. } => Some(is_error),
                _ => None,
            })
            .take(count)
            .all(|err| err)
    }

    pub fn event_count(&self) -> usize {
        self.inner.read().events.len()
    }

    pub fn artifact_dir(&self) -> PathBuf {
        self.store.artifact_dir(&self.id)
    }

    /// 记录进入规划模式前的模型与思考强度，退出或批准计划时可恢复。
    pub fn set_pre_plan_state(&self, model: Option<ModelRef>, effort: Option<ReasoningEffort>) {
        let mut inner = self.inner.write();
        if inner.meta.pre_plan_model != model || inner.meta.pre_plan_effort != effort {
            inner.meta.pre_plan_model = model;
            inner.meta.pre_plan_effort = effort;
            inner.meta_dirty = true;
            inner.meta_version += 1;
        }
    }

    /// 取出并清除进入规划模式前记录的模型与思考强度。
    pub fn take_pre_plan_state(&self) -> (Option<ModelRef>, Option<ReasoningEffort>) {
        let mut inner = self.inner.write();
        let prev = (inner.meta.pre_plan_model.take(), inner.meta.pre_plan_effort.take());
        if prev.0.is_some() || prev.1.is_some() {
            inner.meta_dirty = true;
            inner.meta_version += 1;
        }
        prev
    }

    /// 追加事件：更新元数据 → 落盘 → 广播。
    pub fn append(&self, kind: EventKind) -> Arc<SessionEvent> {
        self.append_for_run(kind, None)
    }

    /// 异步上下文里的追加：把序列化、文件锁与 fsync 卸载到阻塞线程池，不占用 Tokio 工作线程。
    /// 与同步 `append` 一样保证同一会话内按调用顺序落盘与广播（`meta_save` 串行保护）。
    pub async fn append_async(self: &Arc<Self>, kind: EventKind) -> Arc<SessionEvent> {
        self.append_async_for_run(None, kind).await
    }

    pub(crate) async fn append_async_for_run(
        self: &Arc<Self>,
        run_id: Option<uuid::Uuid>,
        kind: EventKind,
    ) -> Arc<SessionEvent> {
        let this = Arc::clone(self);
        match tokio::runtime::Handle::try_current() {
            Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                tokio::task::spawn_blocking(move || this.append_for_run(kind, run_id))
                    .await
                    .expect("session append task")
            }
            _ => self.append_for_run(kind, run_id),
        }
    }

    /// 批量追加普通事件：一次拿 `meta_save`、一次批量写日志（单次 fsync）、至多一次写元数据，广播顺序与逐条一致。
    pub fn append_many(&self, kinds: Vec<EventKind>) -> Vec<Arc<SessionEvent>> {
        self.append_many_for_run(kinds, None)
    }

    pub(crate) fn append_many_for_run(
        &self,
        kinds: Vec<EventKind>,
        run_id: Option<uuid::Uuid>,
    ) -> Vec<Arc<SessionEvent>> {
        if kinds.is_empty() {
            return Vec::new();
        }
        let _saving = self.meta_save.lock();
        let mut inner = self.inner.write();
        if inner.deleted {
            return Vec::new();
        }
        let mut events = Vec::with_capacity(kinds.len());
        let mut meta_changed = false;
        for kind in kinds {
            let event = SessionEvent { seq: inner.next_seq + 1, ts: Utc::now(), kind, run_id };
            inner.next_seq = event.seq;
            inner.meta_dirty = true;
            inner.meta_version += 1;
            meta_changed |= apply_to_meta(&mut inner.meta, &event);
            if let EventKind::Compaction { first_kept_seq, .. } = event.kind {
                inner.active_start = inner.events.partition_point(|x| x.seq < first_kept_seq);
            }
            inner.events.push(event.clone());
            inner.events_rev += 1;
            events.push(Arc::new(event));
        }
        let had_error = inner.save_error.is_some();
        drop(inner);
        let error_changed = self.save_events_unlocked(meta_changed || had_error);
        for event in &events {
            self.bus.emit(HarnessEvent::Session { session_id: self.id.clone(), event: event.clone() });
        }
        if meta_changed || error_changed {
            self.bus.emit(HarnessEvent::SessionsChanged);
        }
        events
    }

    pub(crate) fn append_for_run(&self, kind: EventKind, run_id: Option<uuid::Uuid>) -> Arc<SessionEvent> {
        self.append_if_current(kind, run_id, None).expect("unconditional append")
    }

    pub(crate) fn append_if_current(
        &self,
        kind: EventKind,
        run_id: Option<uuid::Uuid>,
        expected_len: Option<usize>,
    ) -> Option<Arc<SessionEvent>> {
        let _saving = self.meta_save.lock();
        let mut inner = self.inner.write();
        if inner.deleted {
            if expected_len.is_some() {
                return None;
            }
            let event = SessionEvent { seq: inner.next_seq + 1, ts: Utc::now(), kind, run_id };
            return Some(Arc::new(event));
        }
        if expected_len.is_some_and(|len| len != inner.events.len()) {
            return None;
        }
        let event = SessionEvent { seq: inner.next_seq + 1, ts: Utc::now(), kind, run_id };
        // 压缩候选只有成功落盘才改变当前投影。普通事件仍保留原有的保存失败恢复机制。
        if expected_len.is_some() {
            if inner.meta.storage_needs_repair || inner.saved_events != inner.events.len() {
                return None;
            }
            if let Err(error) = self.retry_transient_io(|| self.store.append(&self.id, &event)) {
                let message = error.to_string();
                let changed = inner.save_error.as_deref() != Some(message.as_str());
                if changed {
                    log::warn!("保存会话 {} 压缩记录失败：{message}", self.id);
                }
                inner.save_error = Some(message);
                drop(inner);
                if changed {
                    self.bus.emit(HarnessEvent::SessionsChanged);
                }
                return None;
            }
            inner.saved_events += 1;
        }
        inner.next_seq = event.seq;
        inner.meta_dirty = true;
        inner.meta_version += 1;
        let meta_changed = apply_to_meta(&mut inner.meta, &event);
        if let EventKind::Compaction { first_kept_seq, .. } = event.kind {
            inner.active_start = inner.events.partition_point(|x| x.seq < first_kept_seq);
        }
        inner.events.push(event.clone());
        inner.events_rev += 1;

        let had_error = inner.save_error.is_some();
        // 先释放 inner 写锁再做磁盘 I/O，避免长对话 fsync 阻塞界面和读操作；并发写仍由 meta_save 串行保护。
        drop(inner);
        let error_changed = self.save_events_unlocked(meta_changed || had_error);

        let event = Arc::new(event);
        self.bus.emit(HarnessEvent::Session { session_id: self.id.clone(), event: event.clone() });
        if meta_changed || error_changed {
            self.bus.emit(HarnessEvent::SessionsChanged);
        }
        Some(event)
    }

    fn has_unsaved_events(&self) -> bool {
        let inner = self.inner.read();
        inner.saved_events < inner.events.len()
    }

    /// 调用方已持有 `meta_save` 锁。短暂拿读锁取出待写事件与元数据快照后即刻放锁落盘，
    /// 写完再短暂拿写锁更新 `saved_events` / `meta_dirty` / `save_error`。返回 `save_error` 是否发生变化。
    fn save_events_unlocked(&self, save_meta: bool) -> bool {
        let (pending, meta_snapshot, meta_version) = {
            let inner = self.inner.read();
            if inner.deleted || inner.meta.storage_needs_repair {
                return false;
            }
            let pending = inner.events[inner.saved_events..].to_vec();
            let meta_snapshot = save_meta.then(|| inner.meta.clone());
            (pending, meta_snapshot, inner.meta_version)
        };
        let mut written = 0usize;
        let attempt_write = || -> std::io::Result<()> {
            while written < pending.len() {
                let (n, res) = self.store.append_batch(&self.id, &pending[written..]);
                written += n;
                res?;
            }
            if let Some(meta) = &meta_snapshot {
                self.store.save_meta(meta)?;
            }
            Ok(())
        };
        let result = self.retry_transient_io(attempt_write);
        let next_error = result.err().map(|e| e.to_string());
        let mut inner = self.inner.write();
        inner.saved_events = (inner.saved_events + written).min(inner.events.len());
        if next_error.is_none() && meta_snapshot.is_some() && inner.meta_version == meta_version {
            inner.meta_dirty = false;
        }
        let changed = inner.save_error != next_error;
        if changed {
            match &next_error {
                Some(e) => log::warn!("保存会话 {} 失败：{e}", self.id),
                None => log::info!("会话 {} 已恢复保存", self.id),
            }
        }
        inner.save_error = next_error;
        changed
    }

    /// 对短时瞬态磁盘/写锁错误做退避重试，并在多线程运行时自动 `block_in_place` 避免阻塞 Tokio 工作线程。
    fn retry_transient_io<T>(&self, mut op: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
        let mut run = || -> std::io::Result<T> {
            const BACKOFF_MS: [u64; 3] = [50, 150, 300];
            let mut retry = 0;
            loop {
                match op() {
                    Err(e) if is_transient_save_error(&e) && retry < BACKOFF_MS.len() => {
                        std::thread::sleep(std::time::Duration::from_millis(BACKOFF_MS[retry]));
                        retry += 1;
                    }
                    other => return other,
                }
            }
        };
        if self.store.durable()
            && tokio::runtime::Handle::try_current()
                .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(run)
        } else {
            run()
        }
    }

    pub(crate) fn can_release(&self) -> bool {
        let inner = self.inner.read();
        !inner.meta_dirty
            && inner.saved_events == inner.events.len()
            && (inner.save_error.is_none() || inner.meta.storage_needs_repair)
    }

    /// 用内存中的可读事件和元数据原子重建磁盘文件，恢复损坏日志、快照冲突或未保存状态。
    pub fn repair(&self) -> std::io::Result<()> {
        let _saving = self.meta_save.lock();
        let mut inner = self.inner.write();
        let mut repaired_meta = inner.meta.clone();
        repaired_meta.storage_needs_repair = false;

        let mut repaired_events = inner.events.clone();
        let mut prev_seq = 0u64;
        for event in &mut repaired_events {
            if event.seq <= prev_seq {
                event.seq = prev_seq.saturating_add(1);
            }
            prev_seq = event.seq;
        }
        let write = || self.store.repair(&repaired_meta, &repaired_events);
        let result = if self.store.durable()
            && tokio::runtime::Handle::try_current()
                .is_ok_and(|h| h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(write)
        } else {
            write()
        };
        result?;

        inner.active_start = repaired_events
            .iter()
            .rev()
            .find_map(|e| match e.kind {
                EventKind::Compaction { first_kept_seq, .. } => {
                    Some(repaired_events.partition_point(|x| x.seq < first_kept_seq))
                }
                _ => None,
            })
            .unwrap_or_default();
        inner.next_seq = prev_seq;
        inner.meta = repaired_meta;
        inner.events = repaired_events;
        inner.events_rev += 1;
        inner.saved_events = inner.events.len();
        inner.meta_dirty = false;
        inner.save_error = None;
        drop(inner);
        self.bus.emit(HarnessEvent::SessionsChanged);
        Ok(())
    }

    pub(crate) fn needs_repair(&self) -> bool {
        self.inner.read().meta.storage_needs_repair
    }

    pub fn save_error(&self) -> Option<String> {
        self.inner.read().save_error.clone()
    }

    /// 某次工具调用的回执相对磁盘的状态。`run_id` 为 `None` 时不按运行过滤。
    pub(crate) fn tool_receipt_state(&self, call_id: &str, run_id: Option<uuid::Uuid>) -> ReceiptState {
        let inner = self.inner.read();
        let matches = |ev: &SessionEvent| {
            matches!(&ev.kind, EventKind::ToolResult { call_id: cid, .. } if cid == call_id)
                && (run_id.is_none() || ev.run_id == run_id)
        };
        if inner.events[..inner.saved_events].iter().any(matches) {
            ReceiptState::Saved
        } else if inner.events.iter().any(matches) {
            ReceiptState::Pending
        } else {
            ReceiptState::Missing
        }
    }

    pub(crate) fn is_model_recipient_confirmed(&self, recipient: &str) -> bool {
        self.inner.read().confirmed_recipients.contains(recipient)
    }

    pub(crate) fn allow_model_recipient(&self, recipient: &str) -> std::io::Result<()> {
        let mut inner = self.inner.write();
        if inner.meta.storage_needs_repair {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
        }
        if inner.deleted {
            return Ok(());
        }
        if inner.meta.model_recipient.as_deref() != Some(recipient) {
            inner.confirmed_recipients.insert(recipient.to_string());
        }
        Ok(())
    }

    pub(crate) fn set_model_recipient(&self, recipient: &str, confirmed: bool) -> std::io::Result<()> {
        let _saving = self.meta_save.lock();
        let inner = self.inner.read();
        let allowed = confirmed || inner.confirmed_recipients.contains(recipient);
        match inner.meta.model_recipient.as_deref() {
            Some(current) if current == recipient => return Ok(()),
            Some(_) if !allowed => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    ::djg_l10n::t!("模型服务地址或服务商已变更。请确认带历史继续，或新建空白会话。"),
                ));
            }
            _ => {}
        }
        if inner.meta.storage_needs_repair {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidData));
        }
        // 尽量把之前没落盘的事件补写出去，但不因记录暂存失败阻断后续请求（只读工具仍可继续工作）。
        let need_flush = inner.saved_events < inner.events.len();
        drop(inner);
        let error_changed = need_flush && self.save_events_unlocked(false);
        let mut inner = self.inner.write();
        if inner.deleted {
            return Ok(());
        }
        let mut updated = inner.meta.clone();
        updated.model_recipient = Some(recipient.to_string());
        self.retry_transient_io(|| self.store.save_meta(&updated))?;
        inner.meta = updated;
        inner.meta_version += 1;
        drop(inner);
        if error_changed {
            self.bus.emit(HarnessEvent::SessionsChanged);
        }
        Ok(())
    }

    /// 设了 Token 预算的会话给一次请求留位置：按「输入 + 输出上限」预留，累加到跑完才退，所以 `max_output` 只传
    /// 用户填的上限（见 `Harness::llm_stream`）；没填的按 [`crate::llm::BUDGET_OUTPUT_FALLBACK`]，请求带的上限也被它压住。
    /// 返回这次请求能带的输出上限，额度连输入都放不下就拒绝。
    pub(crate) fn reserve_tokens(&self, input: u64, max_output: Option<u32>) -> Result<Option<u32>, crate::LlmError> {
        let _saving = self.meta_save.lock();
        let error_changed = self.has_unsaved_events() && self.save_events_unlocked(false);
        let mut inner = self.inner.write();
        if inner.deleted {
            return Ok(max_output);
        }
        let Some(budget) = inner.meta.token_budget else {
            drop(inner);
            if error_changed {
                self.bus.emit(HarnessEvent::SessionsChanged);
            }
            return Ok(max_output);
        };
        let remaining = budget.saturating_sub(inner.meta.reserved_tokens);
        if remaining <= input {
            drop(inner);
            if error_changed {
                self.bus.emit(HarnessEvent::SessionsChanged);
            }
            return Err(crate::LlmError::Budget(::djg_l10n::t!("本次任务的预计 token 用量已达到预算。").into()));
        }
        let output = u64::from(max_output.unwrap_or(crate::llm::BUDGET_OUTPUT_FALLBACK)).min(remaining - input) as u32;
        let mut updated = inner.meta.clone();
        updated.reserved_tokens += input + u64::from(output);
        self.retry_transient_io(|| self.store.save_meta(&updated))
            .map_err(|e| crate::LlmError::Config(e.to_string()))?;
        inner.meta = updated;
        inner.meta_version += 1;
        drop(inner);
        if error_changed {
            self.bus.emit(HarnessEvent::SessionsChanged);
        }
        Ok(Some(output))
    }

    pub fn set_memory_mode(&self, mode: Option<crate::memory::MemoryMode>) -> crate::Result<()> {
        let _saving = self.meta_save.lock();
        let _writer = self.claim_writer()?;
        if self.has_unsaved_events() {
            self.save_events_unlocked(false);
        }
        let mut inner = self.inner.write();
        if inner.deleted {
            return Ok(());
        }
        let mut updated = inner.meta.clone();
        updated.memory_mode = mode;
        self.retry_transient_io(|| self.store.save_meta(&updated))?;
        inner.meta = updated;
        inner.meta_version += 1;
        drop(inner);
        self.bus.emit(HarnessEvent::SessionsChanged);
        Ok(())
    }

    /// 设置单次运行预算：写入 `run_budget` 并把 `token_budget` 对齐到本次运行，重置预留计数使本轮额度从零起算。
    /// 返回旧快照供运行收尾时调用 `restore_run_budget` 恢复，避免残留到同会话后续无关轮次。
    pub fn set_run_budget(&self, budget: Option<crate::task_spec::BudgetSpec>) -> crate::Result<SessionBudgetSnapshot> {
        let _saving = self.meta_save.lock();
        let _writer = self.claim_writer()?;
        let mut inner = self.inner.write();
        if inner.deleted {
            return Ok(SessionBudgetSnapshot { run_budget: None, token_budget: None });
        }
        let snapshot =
            SessionBudgetSnapshot { run_budget: inner.meta.run_budget.clone(), token_budget: inner.meta.token_budget };
        let mut updated = inner.meta.clone();
        updated.token_budget = budget.as_ref().and_then(|b| b.token_budget).or(snapshot.token_budget);
        if budget.as_ref().and_then(|b| b.token_budget).is_some() {
            updated.reserved_tokens = 0;
        }
        updated.run_budget = budget;
        self.retry_transient_io(|| self.store.save_meta(&updated))?;
        inner.meta = updated;
        inner.meta_version += 1;
        drop(inner);
        self.bus.emit(HarnessEvent::SessionsChanged);
        Ok(snapshot)
    }

    /// 恢复 `set_run_budget` 之前的预算设置（保留运行期间累计的 token 记账消耗）。
    pub fn restore_run_budget(&self, snapshot: SessionBudgetSnapshot) -> crate::Result<()> {
        let _saving = self.meta_save.lock();
        let _writer = self.claim_writer()?;
        let mut inner = self.inner.write();
        if inner.deleted {
            return Ok(());
        }
        let mut updated = inner.meta.clone();
        updated.run_budget = snapshot.run_budget;
        updated.token_budget = snapshot.token_budget;
        self.retry_transient_io(|| self.store.save_meta(&updated))?;
        inner.meta = updated;
        inner.meta_version += 1;
        drop(inner);
        self.bus.emit(HarnessEvent::SessionsChanged);
        Ok(())
    }

    pub fn retry_save(&self) {
        if self.persist_meta() {
            self.bus.emit(HarnessEvent::SessionsChanged);
        }
    }

    fn persist_meta(&self) -> bool {
        let _saving = self.meta_save.lock();
        self.save_events_unlocked(true)
    }

    /// 回合结束时落一次元数据（更新时间、累计用量）。
    pub fn flush_meta(&self) {
        if self.inner.read().deleted {
            return;
        }
        self.persist_meta();
        self.bus.emit(HarnessEvent::SessionsChanged);
    }

    /// 归档（`Some(时间)`）或恢复（`None`）。只改元数据：归档不算会话有了新活动，不动更新时间，
    /// 恢复后它回到原来的位置。
    pub fn set_archived(&self, at: Option<DateTime<Utc>>) {
        {
            let mut inner = self.inner.write();
            if inner.meta.archived_at.is_some() == at.is_some() {
                return;
            }
            inner.meta.archived_at = at;
            inner.meta_version += 1;
        }
        self.persist_meta();
        self.bus.emit(HarnessEvent::SessionsChanged);
    }

    /// 设置或取消置顶，不动更新时间。
    pub fn set_pinned(&self, pinned: bool) {
        {
            let mut inner = self.inner.write();
            if inner.meta.pinned == pinned {
                return;
            }
            inner.meta.pinned = pinned;
            inner.meta_version += 1;
        }
        self.persist_meta();
        self.bus.emit(HarnessEvent::SessionsChanged);
    }

    /// 标记未读或已读，不动更新时间。
    pub fn set_unread(&self, unread: bool) {
        {
            let mut inner = self.inner.write();
            if inner.meta.unread == unread {
                return;
            }
            inner.meta.unread = unread;
            inner.meta_version += 1;
        }
        self.persist_meta();
        self.bus.emit(HarnessEvent::SessionsChanged);
    }

    /// 记录最近一次执行完成的时间，同时把累计用量等元数据落盘。
    pub fn mark_completed(&self, at: DateTime<Utc>) {
        {
            let mut inner = self.inner.write();
            if inner.deleted {
                return;
            }
            inner.meta.last_completed_at = Some(at);
            inner.meta_version += 1;
        }
        self.persist_meta();
        self.bus.emit(HarnessEvent::SessionsChanged);
    }

    /// 导出模型上下文。
    pub fn messages(&self) -> Vec<Message> {
        let inner = self.inner.read();
        derive_messages(&inner.events)
    }

    /// 发给 `target` 模型的历史：同 [`messages`](Self::messages)，但给了 `filter` 时碰过被排除路径的工具结果换成了
    /// 占位文字；别的模型写下的思考内容和私有回传数据不带给它（见 [`derive_prefix_filtered`]）。
    pub(crate) fn request_history(
        &self,
        filter: Option<&ContextFilter<'_>>,
        target: &ModelRef,
    ) -> (Vec<Message>, MaskStats) {
        let inner = self.inner.read();
        let events = &inner.events;
        derive_prefix_filtered(events, events.len(), None, filter, Some(target))
    }

    /// 与 `request_history` 同一把读锁内读出事件版本号，供校验缓存结果时判断历史是否变化。
    pub(crate) fn request_history_rev(
        &self,
        filter: Option<&ContextFilter<'_>>,
        target: &ModelRef,
    ) -> (Vec<Message>, u64) {
        let inner = self.inner.read();
        let events = &inner.events;
        let out = derive_prefix_filtered(events, events.len(), None, filter, Some(target)).0;
        (out, inner.events_rev)
    }

    /// 会话 artifacts 里的图片文件名带唯一 UUID、写后不改；按文件名缓存 base64，避免每次请求读盘重编码。
    pub(crate) fn artifact_image_b64(&self, file: &str, load: impl FnOnce() -> Option<String>) -> Option<String> {
        if let Some(hit) = self.image_b64_cache.lock().get(file) {
            return Some(hit.clone());
        }
        let data = load()?;
        let mut cache = self.image_b64_cache.lock();
        if cache.len() >= 16 {
            cache.clear();
        }
        cache.insert(file.to_string(), data.clone());
        Some(data)
    }

    /// 到某条用户消息（含）为止的模型上下文，给多模型比较固定一份快照：之后的对话不在里面。
    /// 不带任何一家模型的思考内容和私有回传数据（`target` 留空），工具调用与结果原样保留，由调用方拍平。
    pub(crate) fn history_through(
        &self,
        seq: u64,
        filter: Option<&ContextFilter<'_>>,
    ) -> Result<Vec<Message>, PrefixError> {
        let inner = self.inner.read();
        let all = &inner.events;
        let at = all.partition_point(|e| e.seq < seq);
        if !all
            .get(at)
            .is_some_and(|e| e.seq == seq && matches!(e.kind, EventKind::UserMessage { injected: false, .. }))
        {
            return Err(PrefixError::Missing);
        }
        // 压缩把更早的内容换成了摘要：问题若在被压缩的那一段里，当时的上下文已经找不回来
        if at < inner.active_start {
            return Err(PrefixError::Compacted);
        }
        Ok(derive_prefix_filtered(all, at + 1, None, filter, None).0)
    }

    /// 只在读锁内提取需要的内容。回调不要重入会话或执行文件操作。
    pub fn with_events<R>(&self, f: impl FnOnce(&[SessionEvent]) -> R) -> R {
        f(&self.inner.read().events)
    }

    pub(crate) fn with_active_events<R>(&self, f: impl FnOnce(&[SessionEvent]) -> R) -> R {
        let inner = self.inner.read();
        f(&inner.events[inner.active_start..])
    }

    /// 当前仍在模型上下文里的技能加载结果 `(技能名, 正文摘要)`：
    /// 只统计最近一次压缩切点之后、未被微压缩归档收起的真实 `skill` 正文，供重复加载去重使用。
    pub fn loaded_skills(&self) -> Vec<(String, String)> {
        self.with_active_events(|events| {
            let pruned: std::collections::HashSet<u64> = events
                .iter()
                .rev()
                .find_map(|e| match &e.kind {
                    EventKind::Compaction { pruned_outputs, .. } => Some(pruned_outputs.keys().copied().collect()),
                    _ => None,
                })
                .unwrap_or_default();
            let mut skill_calls: std::collections::HashSet<&str> = std::collections::HashSet::new();
            for e in events {
                if let EventKind::AssistantMessage { tool_calls, .. } = &e.kind {
                    for call in tool_calls {
                        if call.name == "skill" {
                            skill_calls.insert(call.id.as_str());
                        }
                    }
                }
            }
            let mut out: Vec<(String, String)> = Vec::new();
            for e in events {
                let EventKind::ToolResult { call_id, name, content, is_error: false, .. } = &e.kind else {
                    continue;
                };
                if name != "skill" || pruned.contains(&e.seq) || !skill_calls.contains(call_id.as_str()) {
                    continue;
                }
                let Some((skill_name, digest)) = crate::skill::parse_skill_loaded_output(content) else {
                    continue;
                };
                if let Some(slot) = out.iter_mut().find(|(n, _)| n == skill_name) {
                    slot.1 = digest.to_string();
                } else {
                    out.push((skill_name.to_string(), digest.to_string()));
                }
            }
            out
        })
    }

    pub(crate) fn record_context_usage(&self, model: &ModelRef, recipient: &str, estimated: u64, actual: u64) {
        if actual == 0 {
            return;
        }
        let mut samples = self.input_samples.lock();
        if samples.len() == 64 {
            samples.pop_front();
        }
        samples.push_back(InputSample {
            model: model.clone(),
            recipient: recipient.into(),
            underestimated: actual.saturating_sub(estimated),
        });
    }

    pub(crate) fn context_uncertainty(&self, model: &ModelRef, recipient: &str) -> Option<u64> {
        let mut samples: Vec<_> = self
            .input_samples
            .lock()
            .iter()
            .filter(|sample| &sample.model == model && sample.recipient == recipient)
            .map(|sample| sample.underestimated)
            .collect();
        if samples.len() < 20 {
            return None;
        }
        samples.sort_unstable();
        Some(samples[(samples.len() * 95).div_ceil(100) - 1])
    }

    /// 最近一次模型调用后的上下文规模估计（input + output）；压缩后为 None。
    pub fn last_context_tokens(&self) -> Option<u64> {
        let inner = self.inner.read();
        let mut added = 0u64;
        for e in inner.events.iter().rev() {
            match &e.kind {
                EventKind::Compaction { .. } => return None,
                EventKind::AssistantMessage { usage: Some(u), .. } if u.input_tokens > 0 => {
                    return Some(u.input_tokens.saturating_add(u.output_tokens).saturating_add(added));
                }
                _ => added = added.saturating_add(crate::compaction::added_tokens(&e.kind)),
            }
        }
        None
    }
}

/// 拿不到某条用户消息处的历史的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrefixError {
    /// 没有这条消息，或者它不是用户自己发的。
    Missing,
    /// 这条消息之前的内容后来被压缩成了摘要。
    Compacted,
}

/// 返回元数据是否有「需要立刻落盘」的变化。
fn apply_run(meta: &mut SessionMeta, event: &SessionEvent) -> bool {
    let Some(id) = event.run_id else { return false };
    match &event.kind {
        EventKind::UserMessage { injected: false, .. } => {
            meta.latest_run = Some(LatestRun {
                id,
                started_at: event.ts,
                finished_at: None,
                status: None,
                message: String::new(),
                failure: None,
            });
            true
        }
        EventKind::TurnFinished { status, message, failure } => {
            let Some(run) = meta.latest_run.as_mut().filter(|run| run.id == id) else { return false };
            run.finished_at = Some(event.ts);
            run.status = Some(*status);
            run.message.clone_from(message);
            run.failure = *failure;
            true
        }
        _ => false,
    }
}

fn apply_to_meta(meta: &mut SessionMeta, event: &SessionEvent) -> bool {
    meta.updated_at = event.ts;
    let run_changed = apply_run(meta, event);
    match &event.kind {
        EventKind::UserMessage { queued_id: Some(id), .. } | EventKind::SleepStarted { queued_id: Some(id), .. } => {
            meta.pending_inputs.retain(|m| m.id != *id);
            true
        }
        EventKind::SettingsChanged { model, reasoning_effort, permission_mode, sandbox_mode, tool_mode, .. } => {
            if let Some(m) = model {
                meta.model = Some(m.clone());
            }
            if let Some(r) = reasoning_effort {
                meta.reasoning_effort = *r;
            }
            if let Some(p) = permission_mode {
                meta.permission_mode = *p;
            }
            if let Some(s) = sandbox_mode {
                meta.sandbox_mode = *s;
            }
            if let Some(t) = tool_mode {
                meta.tool_mode = *t;
            }
            true
        }
        EventKind::TitleChanged { title, locked } => {
            meta.title = title.clone();
            meta.title_locked |= *locked;
            true
        }
        EventKind::AssistantMessage { usage: Some(u), .. } => {
            meta.usage.add(u);
            false
        }
        _ => run_changed,
    }
}

/// 从事件日志导出模型上下文（纯函数）。
///
/// - 应用最近一次压缩：摘要 + `first_kept_seq` 之后的事件；
/// - 丢弃 notice/审批/设置等非模型可见事件；
/// - 给「有调用无结果」的孤儿 tool_call 补合成结果，丢弃孤儿结果，保证历史合法。
pub fn derive_messages(events: &[SessionEvent]) -> Vec<Message> {
    derive_prefix(events, events.len(), None)
}

/// 摘要可能写在切点之后，先从整个有效区间取最新摘要，再仅构造切点之前的消息。
pub(crate) fn derive_prefix(events: &[SessionEvent], end: usize, tool_limit: Option<usize>) -> Vec<Message> {
    derive_prefix_filtered(events, end, tool_limit, None, None).0
}

/// 同 [`derive_prefix`]；给了 `filter` 就把碰过被排除路径的工具结果换成占位文字（调用与结果的配对不变），
/// 并统计换了几条。给了 `target`（这次要发给的模型）就只保留它自己写下的思考内容和私有回传数据：
/// 别的模型的思考文字、签名之类带过去既没用，还可能让服务商报错；工具调用和结果的配对不受影响。
/// 记录里没写是哪个模型生成的（旧版本的会话）就原样保留，由各协议的适配器自己核对。
pub(crate) fn derive_prefix_filtered(
    events: &[SessionEvent],
    end: usize,
    tool_limit: Option<usize>,
    filter: Option<&ContextFilter<'_>>,
    target: Option<&ModelRef>,
) -> (Vec<Message>, MaskStats) {
    derive_context(events, end, tool_limit, filter, target, None)
}

/// 投影候选压缩结果，供提交前用与发网相同的过滤和配对规则复核。
pub(crate) fn derive_context(
    events: &[SessionEvent],
    end: usize,
    tool_limit: Option<usize>,
    filter: Option<&ContextFilter<'_>>,
    target: Option<&ModelRef>,
    candidate: Option<(u64, &str, Option<u64>)>,
) -> (Vec<Message>, MaskStats) {
    let mut stats = MaskStats::default();
    let mut verdicts: HashMap<String, Verdict> = HashMap::new();
    let mut cutoff = 0u64;
    let mut summary: Option<&str> = None;
    let mut protected = None;
    let mut pruned = None;
    for e in events.iter().rev() {
        if let EventKind::Compaction { summary: s, first_kept_seq, protected_user_seq, pruned_outputs, .. } = &e.kind {
            pruned = Some(pruned_outputs);
            if candidate.is_some() {
                break;
            }
            protected = *protected_user_seq;
            cutoff = *first_kept_seq;
            summary = Some(if filter.is_some_and(|filter| filter.omit_old_summary(e.ts)) {
                "[Previous summary omitted after a context exclusion changed.]"
            } else {
                s.as_str()
            });
            break;
        }
    }

    if let Some((seq, text, user_seq)) = candidate {
        protected = user_seq;
        cutoff = seq;
        summary = Some(text);
    }
    let mut msgs: Vec<Message> = Vec::new();
    if let Some(s) = summary.filter(|s| !s.is_empty()) {
        msgs.push(Message::user(format!("{COMPACTION_PREFIX}{s}")));
    }

    if let Some(seq) = protected.filter(|seq| *seq < cutoff)
        && let Ok(index) = events[..end].binary_search_by_key(&seq, |event| event.seq)
        && let EventKind::UserMessage { parts, injected: false, .. } = &events[index].kind
    {
        msgs.push(Message::user_parts(parts.clone()));
    }
    let start = events[..end].partition_point(|event| event.seq < cutoff);
    for e in &events[start..end] {
        match &e.kind {
            EventKind::UserMessage { parts, .. } => {
                msgs.push(Message::user_parts(parts.clone()));
            }
            EventKind::AssistantMessage { text, reasoning, tool_calls, provider_data, model, .. } => {
                if text.is_empty() && tool_calls.is_empty() {
                    continue;
                }
                let foreign = matches!((model, target), (Some(origin), Some(target)) if origin != target);
                let mut tool_calls = tool_calls.clone();
                let mut concealed = false;
                for call in &mut tool_calls {
                    concealed |= crate::memory::omit_memory_argument(call);
                }
                if let Some(filter) = filter {
                    for call in &mut tool_calls {
                        let verdict = filter.verdict(call);
                        if verdict != Verdict::Keep {
                            verdicts.insert(call.id.clone(), verdict);
                        }
                        if verdict == Verdict::Excluded {
                            call.arguments = ContextFilter::omit_arguments(&call.arguments);
                            concealed = true;
                        }
                    }
                }
                let mut m = Message {
                    role: Role::Assistant,
                    parts: Vec::new(),
                    reasoning: if foreign || concealed { None } else { reasoning.clone() },
                    tool_calls,
                    tool_call_id: None,
                    provider_data: if foreign || concealed { None } else { provider_data.clone() },
                };
                if !text.is_empty() {
                    m.parts.push(crate::message::Part::text(text.clone()));
                }
                msgs.push(m);
            }
            EventKind::ToolResult { call_id, name, content, images, .. } => {
                if name == crate::memory::PROPOSE_MEMORY_TOOL {
                    msgs.push(Message::tool_result(
                        call_id.clone(),
                        "[Memory proposal processed. Review memory settings for its status.]",
                    ));
                    continue;
                }
                if let (Some(filter), Some(verdict)) = (filter, verdicts.get(call_id))
                    && filter.masks_result(*verdict, e.ts)
                {
                    stats.results += 1;
                    msgs.push(Message::tool_result(call_id.clone(), ContextFilter::placeholder(*verdict)));
                    continue;
                }
                let text = if let Some(id) = pruned.and_then(|map| map.get(&e.seq)) {
                    crate::compaction::archived_output_text(content, id)
                } else {
                    tool_limit.map_or_else(|| content.clone(), |limit| crate::tool::limit_text(content, limit).0)
                };
                msgs.push(Message::tool_result_with_images(call_id.clone(), text, images.iter().cloned()));
            }
            _ => {}
        }
    }
    (repair_messages(msgs), stats)
}

/// 修复历史：给没有结果的 tool_call 补合成结果，丢弃没有对应调用的结果。
pub fn repair_messages(msgs: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(msgs.len());
    let mut expected: Vec<String> = Vec::new();
    for m in msgs {
        if m.role == Role::Tool {
            let id = m.tool_call_id.clone().unwrap_or_default();
            if let Some(pos) = expected.iter().position(|e| *e == id) {
                expected.remove(pos);
                out.push(m);
            }
            // 否则是孤儿结果，丢弃
            continue;
        }
        for id in std::mem::take(&mut expected) {
            out.push(Message::tool_result(id, interrupted_result()));
        }
        if m.role == Role::Assistant && !m.tool_calls.is_empty() {
            expected = m.tool_calls.iter().map(|c| c.id.clone()).collect();
        }
        out.push(m);
    }
    for id in expected {
        out.push(Message::tool_result(id, interrupted_result()));
    }
    out
}

/// 判断存储写入错误是否为短时瞬态问题（锁刚释放、系统调用被打断、短暂超时），适合原地退避重试。
fn is_transient_save_error(e: &std::io::Error) -> bool {
    matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted | std::io::ErrorKind::TimedOut)
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    use crate::{Harness, store::MemoryStore};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Default)]
    struct FaultStore {
        memory: MemoryStore,
        fail_append: AtomicBool,
    }

    impl SessionStore for FaultStore {
        fn create(&self, meta: &SessionMeta) -> std::io::Result<()> {
            self.memory.create(meta)
        }
        fn append(&self, id: &str, event: &SessionEvent) -> std::io::Result<()> {
            if self.fail_append.load(Ordering::Relaxed) {
                return Err(std::io::Error::other("write unavailable"));
            }
            self.memory.append(id, event)
        }
        fn save_meta(&self, meta: &SessionMeta) -> std::io::Result<()> {
            self.memory.save_meta(meta)
        }
        fn load(&self, id: &str) -> std::io::Result<Option<(SessionMeta, Vec<SessionEvent>)>> {
            self.memory.load(id)
        }
        fn list(&self) -> std::io::Result<Vec<SessionMeta>> {
            self.memory.list()
        }
        fn delete(&self, id: &str) -> std::io::Result<()> {
            self.memory.delete(id)
        }
        fn artifact_dir(&self, id: &str) -> PathBuf {
            self.memory.artifact_dir(id)
        }
    }

    #[tokio::test]
    async fn 回收只释放已保存且不再使用的会话() {
        let store = Arc::new(FaultStore::default());
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let session = harness.new_session(PathBuf::from("/tmp")).unwrap();
        let id = session.id.clone();
        harness.list_sessions();
        let agent = harness.agent(&session);
        session.append(EventKind::TitleChanged { title: "saved".into(), locked: false });
        drop(session);
        harness.release_idle_sessions();
        assert!(harness.loaded_meta(&id).is_some());
        let watch = agent.status_watch();
        drop(agent);
        harness.release_idle_sessions();
        assert!(harness.loaded_meta(&id).is_some());
        drop(watch);
        harness.release_idle_sessions();
        assert!(harness.loaded_meta(&id).is_none());
        assert_eq!(harness.list_sessions()[0].title, "saved");
        let session = harness.session(&id).unwrap();
        assert_eq!(session.event_count(), 1);
        store.fail_append.store(true, Ordering::Relaxed);
        session.append(EventKind::TitleChanged { title: "pending".into(), locked: true });
        drop(session);
        harness.release_idle_sessions();
        assert!(harness.storage_warning().is_some());
        assert_eq!(harness.loaded_meta(&id).unwrap().title, "pending");
        store.fail_append.store(false, Ordering::Relaxed);
        harness.retry_session_saves();
        harness.release_idle_sessions();
        assert!(harness.loaded_meta(&id).is_none());
        assert_eq!(harness.session(&id).unwrap().event_count(), 2);
    }

    #[tokio::test]
    async fn 恢复按序补写会话且不重复() {
        let store = Arc::new(FaultStore::default());
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let session = harness.new_session(PathBuf::from("/tmp")).unwrap();
        store.fail_append.store(true, Ordering::Relaxed);
        for title in ["one", "two"] {
            session.append(EventKind::TitleChanged { title: title.to_string(), locked: false });
        }
        assert!(harness.storage_warning().is_some());
        assert!(store.load(&session.id).unwrap().unwrap().1.is_empty());
        store.fail_append.store(false, Ordering::Relaxed);
        session.retry_save();
        session.retry_save();
        let (meta, entries) = store.load(&session.id).unwrap().unwrap();
        assert_eq!(entries.iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(meta.title, "two");
        assert!(harness.storage_warning().is_none());
    }

    struct TransientStore {
        memory: MemoryStore,
        remaining_failures: std::sync::atomic::AtomicUsize,
        remaining_meta_failures: std::sync::atomic::AtomicUsize,
    }

    impl SessionStore for TransientStore {
        fn create(&self, meta: &SessionMeta) -> std::io::Result<()> {
            self.memory.create(meta)
        }
        fn append(&self, id: &str, event: &SessionEvent) -> std::io::Result<()> {
            if self.remaining_failures.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok() {
                return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "busy"));
            }
            self.memory.append(id, event)
        }
        fn save_meta(&self, meta: &SessionMeta) -> std::io::Result<()> {
            if self
                .remaining_meta_failures
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .is_ok()
            {
                return Err(std::io::Error::new(std::io::ErrorKind::WouldBlock, "meta busy"));
            }
            self.memory.save_meta(meta)
        }
        fn load(&self, id: &str) -> std::io::Result<Option<(SessionMeta, Vec<SessionEvent>)>> {
            self.memory.load(id)
        }
        fn list(&self) -> std::io::Result<Vec<SessionMeta>> {
            self.memory.list()
        }
        fn delete(&self, id: &str) -> std::io::Result<()> {
            self.memory.delete(id)
        }
        fn artifact_dir(&self, id: &str) -> PathBuf {
            self.memory.artifact_dir(id)
        }
    }

    #[tokio::test]
    async fn 瞬态写入错误原地重试后自动恢复不报错() {
        let store = Arc::new(TransientStore {
            memory: MemoryStore::default(),
            remaining_failures: std::sync::atomic::AtomicUsize::new(2),
            remaining_meta_failures: std::sync::atomic::AtomicUsize::new(0),
        });
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let session = harness.new_session(PathBuf::from("/tmp")).unwrap();
        session.append(EventKind::TitleChanged { title: "ok".into(), locked: false });
        assert!(session.save_error().is_none());
        assert!(harness.storage_warning().is_none());
        assert_eq!(store.load(&session.id).unwrap().unwrap().1.len(), 1);
    }

    #[tokio::test]
    async fn 队列与元数据直写遇到瞬态锁错误自动重试恢复() {
        let store = Arc::new(TransientStore {
            memory: MemoryStore::default(),
            remaining_failures: std::sync::atomic::AtomicUsize::new(0),
            remaining_meta_failures: std::sync::atomic::AtomicUsize::new(0),
        });
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let session = harness.new_session(PathBuf::from("/tmp")).unwrap();

        // 1. 队列写入遇到 2 次瞬态 WouldBlock 后自动成功
        store.remaining_meta_failures.store(2, Ordering::Relaxed);
        session
            .save_queue(vec![crate::QueuedMessage {
                id: 1,
                parts: vec![crate::Part::text("queued")],
                model: None,
                sleep: None,
            }])
            .unwrap();
        assert_eq!(session.meta().pending_inputs.len(), 1);

        // 2. 模型数据接收方落盘遇到 2 次瞬态 WouldBlock 后自动成功
        store.remaining_meta_failures.store(2, Ordering::Relaxed);
        session.set_model_recipient("anthropic:default", false).unwrap();
        assert_eq!(session.meta().model_recipient.as_deref(), Some("anthropic:default"));

        // 3. 记忆模式修改遇到 2 次瞬态 WouldBlock 后自动成功
        store.remaining_meta_failures.store(2, Ordering::Relaxed);
        session.set_memory_mode(Some(crate::memory::MemoryMode::ReadOnly)).unwrap();
        assert_eq!(session.meta().memory_mode, Some(crate::memory::MemoryMode::ReadOnly));
    }

    #[tokio::test]
    async fn 未保存警告带上会话标题并支持定位_错误不变时不重复广播() {
        let store = Arc::new(FaultStore::default());
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let rx = harness.subscribe();
        let session = harness.new_session(PathBuf::from("/tmp")).unwrap();
        session.append(EventKind::TitleChanged { title: "关键会话".into(), locked: true });
        store.fail_append.store(true, Ordering::Relaxed);
        session.append(EventKind::Notice { level: crate::NoticeLevel::Info, text: "pending".into() });
        assert_eq!(harness.unsaved_session(), Some((session.id.clone(), "关键会话".into())));
        assert!(harness.storage_warning().unwrap().contains("关键会话"));

        // 清空已有事件后，错误没变时 retry_save 不该再刷 SessionsChanged
        while rx.try_recv().is_ok() {}
        session.retry_save();
        assert!(rx.try_recv().is_err());

        // 恢复后重试应清除警告并广播一次 SessionsChanged
        store.fail_append.store(false, Ordering::Relaxed);
        harness.retry_session_saves();
        assert!(harness.unsaved_session().is_none());
        assert!(harness.storage_warning().is_none());
        assert!(matches!(rx.try_recv(), Ok(HarnessEvent::SessionsChanged)));
    }

    #[tokio::test]
    async fn 置顶未读完成时间与分支会话() {
        let store = Arc::new(MemoryStore::default());
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let src = harness.new_session(PathBuf::from("/tmp/proj")).unwrap();
        src.append(EventKind::UserMessage {
            parts: vec![crate::message::Part::text("hello")],
            injected: false,
            queued_id: None,
            model: None,
        });
        src.append(EventKind::AssistantMessage {
            text: "world".into(),
            reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
            finish: crate::event::FinishReason::Stop,
            model: None,
            timing: None,
            provider_data: None,
        });
        let done_at = Utc::now();
        src.mark_completed(done_at);
        harness.pin_session(&src.id, true).unwrap();
        harness.set_session_unread(&src.id, true).unwrap();

        let meta = store.load(&src.id).unwrap().unwrap().0;
        assert!(meta.pinned);
        assert!(meta.unread);
        assert_eq!(meta.last_completed_at, Some(done_at));

        let forked = harness.fork_session(&src.id).unwrap();
        assert_ne!(forked.id, src.id);
        let forked_meta = forked.meta();
        assert_eq!(forked_meta.workspace, PathBuf::from("/tmp/proj"));
        assert!(!forked_meta.pinned);
        assert!(!forked_meta.unread);
        assert_eq!(forked_meta.last_completed_at, Some(done_at));
        assert_eq!(forked.events().len(), 2);
        assert_eq!(forked.messages().len(), 2);

        // 修改分支不影响原会话
        forked.append(EventKind::UserMessage {
            parts: vec![crate::message::Part::text("fork only")],
            injected: false,
            queued_id: None,
            model: None,
        });
        assert_eq!(src.events().len(), 2);
        assert_eq!(forked.events().len(), 3);
    }
}

#[cfg(test)]
mod scrub_tests {
    use super::*;
    use crate::event::FinishReason;
    use crate::message::ToolCall;
    use serde_json::json;

    fn event(seq: u64, kind: EventKind) -> SessionEvent {
        SessionEvent { seq, ts: Utc::now(), run_id: None, kind }
    }

    fn user(seq: u64, text: &str) -> SessionEvent {
        event(
            seq,
            EventKind::UserMessage {
                parts: vec![crate::message::Part::text(text)],
                injected: false,
                queued_id: None,
                model: None,
            },
        )
    }

    fn assistant(seq: u64, origin: Option<&ModelRef>, tag: &str, calls: &[&str]) -> SessionEvent {
        event(
            seq,
            EventKind::AssistantMessage {
                text: format!("text-{tag}"),
                reasoning: Some(format!("think-{tag}")),
                tool_calls: calls
                    .iter()
                    .map(|id| ToolCall { id: (*id).into(), name: "read".into(), arguments: json!({"path": "a"}) })
                    .collect(),
                usage: None,
                finish: FinishReason::Stop,
                model: origin.cloned(),
                provider_data: Some(json!({"tag": tag})),
                timing: None,
            },
        )
    }

    fn result(seq: u64, call: &str) -> SessionEvent {
        event(
            seq,
            EventKind::ToolResult {
                call_id: call.into(),
                name: "read".into(),
                content: "contents".into(),
                is_error: false,
                status: None,
                display: None,
                duration_ms: 0,
                images: Vec::new(),
            },
        )
    }

    fn history(a: &ModelRef) -> Vec<SessionEvent> {
        vec![
            user(1, "q1"),
            assistant(2, Some(a), "a1", &["c1", "c2"]),
            result(3, "c1"),
            result(4, "c2"),
            assistant(5, Some(a), "a2", &[]),
            // 旧版本写下的记录没有写是哪个模型生成的
            assistant(6, None, "old", &[]),
            user(7, "q2"),
        ]
    }

    /// 每条助手消息还带着多少思考内容和私有数据（按顺序）。
    fn carried(messages: &[Message]) -> Vec<(bool, bool)> {
        messages
            .iter()
            .filter(|m| m.role == Role::Assistant)
            .map(|m| (m.reasoning.is_some(), m.provider_data.is_some()))
            .collect()
    }

    #[test]
    fn 只保留发给的那个模型自己写下的思考内容和私有数据() {
        let a = ModelRef::new("p", "a");
        let b = ModelRef::new("p", "b");
        let events = history(&a);
        let len = events.len();

        let (for_a, _) = derive_prefix_filtered(&events, len, None, None, Some(&a));
        assert_eq!(
            carried(&for_a),
            [(true, true), (true, true), (true, true)],
            "its own, and the unlabelled old record"
        );
        let (unfiltered, _) = derive_prefix_filtered(&events, len, None, None, None);
        assert_eq!(unfiltered, for_a, "without a target nothing is removed");
        assert_eq!(derive_messages(&events), for_a);

        // 换成别的模型：别家写的去掉；旧记录没有标注，原样保留，由各协议的适配器自己核对
        let (for_b, _) = derive_prefix_filtered(&events, len, None, None, Some(&b));
        assert_eq!(carried(&for_b), [(false, false), (false, false), (true, true)]);
        // 同一个模型 ID 但不是同一家服务商，也算别家的
        let (other_provider, _) = derive_prefix_filtered(&events, len, None, None, Some(&ModelRef::new("q", "a")));
        assert_eq!(carried(&other_provider), [(false, false), (false, false), (true, true)]);
    }

    #[test]
    fn 去掉别家的私有数据不影响正文和工具调用的配对() {
        let a = ModelRef::new("p", "a");
        let b = ModelRef::new("p", "b");
        let events = history(&a);
        let (own, _) = derive_prefix_filtered(&events, events.len(), None, None, Some(&a));
        let (foreign, _) = derive_prefix_filtered(&events, events.len(), None, None, Some(&b));
        let shape = |messages: &[Message]| {
            messages
                .iter()
                .map(|m| {
                    (
                        m.role,
                        m.text(),
                        m.tool_calls.iter().map(|c| c.id.clone()).collect::<Vec<_>>(),
                        m.tool_call_id.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(&own), shape(&foreign), "only the private parts differ");
        // 两次调用各有结果、位置紧跟在调用之后
        let calls = foreign.iter().position(|m| !m.tool_calls.is_empty()).unwrap();
        assert_eq!(foreign[calls].tool_calls.len(), 2);
        assert_eq!(
            [foreign[calls + 1].tool_call_id.as_deref(), foreign[calls + 2].tool_call_id.as_deref()],
            [Some("c1"), Some("c2")]
        );
    }
}
