//! 会话存储：每个会话一个追加写的 `.jsonl` 事件日志 + 一个小的 `.meta.json`（列表用）。

use std::collections::HashMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use djg_core::SessionEvent;
use djg_core::session::SessionMeta;
use djg_core::store::{SessionStore, WriterState};
use parking_lot::Mutex;

/// 写锁被占着时最多再等这么久才放弃。
/// 留足宽限以扛住高负载下子进程 fork-exec 短暂继承锁句柄或磁盘 fsync 尖峰。
const LOCK_GRACE: Duration = Duration::from_millis(1000);

/// 遇到 `Interrupted`（系统调用被信号打断）时自动重试。
fn retry_interrupted<T>(mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let mut attempts = 0;
    loop {
        match op() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted && attempts < 3 => attempts += 1,
            other => return other,
        }
    }
}

/// 取写锁，被占着就最多再等 `grace` 才放弃（短退避轮询，减少高负载 CPU 空转）。
///
/// 上一个持有者在本进程里刚放手（或子进程 fork-exec 窗口短暂继承了句柄）时，
/// 锁可能延迟一小会儿才释放；真被别的进程长占着，等满这段时间仍拿不到就报错。
fn lock_with_grace(file: &File, grace: Duration) -> Result<(), TryLockError> {
    let deadline = Instant::now() + grace;
    let mut backoff = Duration::from_millis(2);
    loop {
        match file.try_lock() {
            Err(TryLockError::WouldBlock) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(TryLockError::WouldBlock);
                }
                std::thread::sleep(backoff.min(deadline - now));
                backoff = (backoff * 2).min(Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

#[derive(Default)]
struct State {
    writer: Weak<File>,
    /// 与 `writer`（.lock 文件 Arc）同生命周期的 `.jsonl` 追加句柄；`Weak` 不再指向当前 writer 时自动重开。
    log_file: Option<(Weak<File>, Arc<File>)>,
    /// 上次载入或写入的日志长度和元数据摘要。接管写锁时不能用过期快照覆盖别的进程。
    snapshot: Option<(u64, String)>,
    deleted: bool,
}

/// 每个会话的状态与首次接管锁。锁顺序严格为 `claim_lock` → `states` → `state`，绝不反向：
/// - 快速路径（本进程已持写锁）与 `writer_state()` 只锁 `state`，零阻塞。
/// - 慢速路径（从空闲向 OS 申请 `flock`）由 `claim_lock` 串行化，防止同进程多线程同时
///   `open` 两个 `.lock` 句柄互相 `flock` 阻塞而误报「其他窗口正在写入」。
#[derive(Default)]
struct SessionEntry {
    claim_lock: Mutex<()>,
    state: Mutex<State>,
}

pub struct JsonlStore {
    dir: PathBuf,
    states: Mutex<HashMap<String, Arc<SessionEntry>>>,
    /// 写锁被占着时再等多久（测试里改，别的地方一律是 `LOCK_GRACE`）。
    lock_grace: Duration,
    automation_paths: Option<crate::AppPaths>,
}

impl JsonlStore {
    pub fn new(dir: PathBuf) -> io::Result<Self> {
        std::fs::create_dir_all(&dir)?;
        Ok(Self { dir, states: Default::default(), lock_grace: LOCK_GRACE, automation_paths: None })
    }

    pub(crate) fn with_automation_cleanup(mut self, paths: crate::AppPaths) -> Self {
        self.automation_paths = Some(paths);
        self
    }

    fn entry(&self, id: &str) -> Arc<SessionEntry> {
        let mut states = self.states.lock();
        // 长驻运行（定时任务/后台常驻）时清理已回收且无活跃引用和快照的旧条目，防止内存只增不减
        if states.len() > 256 && !states.contains_key(id) {
            states.retain(|_, e| {
                Arc::strong_count(e) > 1
                    || e.state.try_lock().is_none_or(|s| s.writer.strong_count() > 0 || s.snapshot.is_some())
            });
        }
        states.entry(id.to_owned()).or_default().clone()
    }

    /// 获取本进程共享的写锁文件句柄。flock 等待与快照磁盘核对都放在 `state` 互斥锁之外做，
    /// 避免别的线程为探测写锁状态被阻塞；同时用 `claim_lock` 串行化同进程的首次抢锁，
    /// 避免两个线程各自 `open` 同一 `.lock` 文件互相 `flock` 导致假冲突。
    fn writer(&self, id: &str) -> io::Result<Arc<File>> {
        check_id(id)?;
        let entry = self.entry(id);
        {
            let s = entry.state.lock();
            if s.deleted {
                return Err(io::ErrorKind::NotFound.into());
            }
            if let Some(writer) = s.writer.upgrade() {
                return Ok(writer);
            }
        }
        let _claiming = entry.claim_lock.lock();
        let snapshot = {
            let s = entry.state.lock();
            if s.deleted {
                return Err(io::ErrorKind::NotFound.into());
            }
            if let Some(writer) = s.writer.upgrade() {
                return Ok(writer);
            }
            s.snapshot.clone()
        };
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.dir.join(format!("{id}.lock")))?;
        lock_with_grace(&file, self.lock_grace).map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                ::djg_l10n::t!("此会话正在其他窗口或进程中写入。可以只读查看，或创建分支继续。"),
            )
        })?;
        if let Some((len, digest)) = &snapshot
            && (std::fs::metadata(self.log_path(id))?.len() != *len
                || djg_core::tool::content_digest(&std::fs::read(self.meta_path(id))?) != *digest)
        {
            return Err(io::Error::other(::djg_l10n::t!("其他进程已修改此会话，请重新打开应用加载最新记录。")));
        }
        let mut s = entry.state.lock();
        if s.deleted {
            return Err(io::ErrorKind::NotFound.into());
        }
        if let Some(writer) = s.writer.upgrade() {
            return Ok(writer);
        }
        let arc = Arc::new(file);
        s.writer = Arc::downgrade(&arc);
        Ok(arc)
    }

    fn scan_internal(
        &self,
        id: &str,
        visit: &mut dyn FnMut(SessionEvent),
        record_snapshot: bool,
    ) -> io::Result<Option<SessionMeta>> {
        check_id(id)?;
        // 磁盘流式扫描在 state 锁之外执行，避免长对话扫描期间阻塞同会话的 writer_state 探测和写入。
        let mut bytes = 0;
        let meta_text = match std::fs::read_to_string(self.meta_path(id)) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let mut meta: SessionMeta =
            serde_json::from_str(&meta_text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let mut emit = |event: SessionEvent| {
            if let djg_core::EventKind::UserMessage { queued_id: Some(id), .. } = event.kind {
                meta.pending_inputs.retain(|message| message.id != id);
            }
            visit(event);
        };
        match File::open(self.log_path(id)) {
            Ok(f) => {
                let mut previous_seq = 0;
                let mut reader = BufReader::new(f);
                let mut line = Vec::new();
                while reader.read_until(b'\n', &mut line)? > 0 {
                    bytes += line.len() as u64;
                    if !line.iter().all(u8::is_ascii_whitespace) {
                        match serde_json::from_slice::<SessionEvent>(&line) {
                            Ok(event) if event.seq > previous_seq && line.last() == Some(&b'\n') => {
                                previous_seq = event.seq;
                                emit(event);
                            }
                            Ok(mut event) => {
                                // 旧版并发写入可能使序号重复。原件保持只读，在分支中按物理顺序恢复可解析的行。
                                meta.storage_needs_repair = true;
                                if let Some(next) = previous_seq.checked_add(1) {
                                    event.seq = next.max(event.seq);
                                    previous_seq = event.seq;
                                    emit(event);
                                }
                            }
                            Err(_) => meta.storage_needs_repair = true,
                        }
                    }
                    line.clear();
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        // 仅在真正载入内存会话（load）且本进程未持写锁、扫描期间磁盘未变时刷新快照
        // （即使遇到损坏也记录原始快照，以便后续 `repair` 持锁复核磁盘是否已被其他实例更新）；
        // 纯只读扫描（预览、索引回填、导出）不种快照，避免后续外部修改触发假冲突。
        if record_snapshot {
            let entry = self.entry(id);
            let mut state = entry.state.lock();
            if state.writer.upgrade().is_none() {
                let digest = djg_core::tool::content_digest(meta_text.as_bytes());
                let meta_same = std::fs::read(self.meta_path(id))
                    .ok()
                    .is_some_and(|now| djg_core::tool::content_digest(&now) == digest);
                let log_same = match std::fs::metadata(self.log_path(id)) {
                    Ok(m) => m.len() == bytes,
                    Err(e) if e.kind() == io::ErrorKind::NotFound => bytes == 0,
                    Err(_) => false,
                };
                if meta_same && log_same {
                    state.snapshot = Some((bytes, digest));
                }
            }
        }
        Ok(Some(meta))
    }

    fn log_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    fn meta_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.meta.json"))
    }

    /// 为自动修复生成带递增版本号的备份路径（`{id}.jsonl.bak.v1`、`v2`…），绝不覆盖旧备份。
    fn next_backup_path(&self, id: &str) -> PathBuf {
        let prefix = format!("{id}.jsonl.bak.v");
        let mut max_ver = 0u64;
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if let Some(rest) = name.strip_prefix(&prefix)
                    && let Ok(v) = rest.parse::<u64>()
                {
                    max_ver = max_ver.max(v);
                }
            }
        }
        self.dir.join(format!("{prefix}{}", max_ver + 1))
    }

    /// 枚举指定会话的所有历史修复备份（含旧版固定 `.jsonl.bak` 与带版本号 `.jsonl.bak.v*`）。
    fn backup_paths(&self, id: &str) -> Vec<PathBuf> {
        let exact = format!("{id}.jsonl.bak");
        let prefix = format!("{id}.jsonl.bak.");
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&self.dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if name == exact || name.starts_with(&prefix) {
                    out.push(entry.path());
                }
            }
        }
        out
    }
}

// 只识别本程序写出的固定行首。字段换序、旧格式或行首跨缓冲区时走完整解析，
// 不在任意位置搜索 type，避免把消息正文和嵌套参数误当作事件类型。
fn tool_record(buf: &[u8]) -> bool {
    let mut fields = buf[..buf.len().min(128)].split(|&b| b == b',' || b == b'\n');
    let Some(seq) = fields.next().and_then(|f| f.strip_prefix(br#"{"seq":"#)) else { return false };
    if !seq.iter().all(u8::is_ascii_digit) {
        return false;
    }
    let Some(ts) = fields.next().and_then(|f| f.strip_prefix(br#""ts":""#)).and_then(|f| f.strip_suffix(b"\"")) else {
        return false;
    };
    !ts.contains(&b'"') && matches!(fields.next(), Some(br#""type":"tool_result""# | br#""type":"tool_call""#))
}

pub(crate) fn valid_session_id(id: &str) -> bool {
    !id.is_empty() && id != "." && id != ".." && !id.chars().any(|c| matches!(c, '/' | '\\' | ':' | '\0'))
}

fn check_id(id: &str) -> io::Result<()> {
    if valid_session_id(id) {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid session id: {id:?}")))
    }
}

fn write_batch_and_sync(f: &File, bytes: &[u8]) -> io::Result<()> {
    #[cfg(test)]
    if test_faults::partial_write_failure() {
        // 模拟 ENOSPC 中途写失败：先把半个批次（含半截 JSON 行）真实落盘，再返回错误交给上层回滚。
        let half = (bytes.len() / 2).clamp(1, bytes.len());
        let _ = (&*f).write_all(&bytes[..half]);
        return Err(io::Error::other("injected partial write failure (ENOSPC)"));
    }
    #[cfg(test)]
    if test_faults::fail_write_all() {
        return Err(io::Error::other("injected write_all failure (ENOSPC)"));
    }
    retry_interrupted(|| (&*f).write_all(bytes)).and_then(|_| {
        #[cfg(test)]
        if test_faults::fail_sync_data() {
            return Err(io::Error::other("injected sync_data failure (ENOSPC)"));
        }
        retry_interrupted(|| f.sync_data())
    })
}

fn rollback_batch_len(f: &File, path: &Path, previous_len: u64) -> io::Result<()> {
    #[cfg(test)]
    if test_faults::fail_rollback_set_len() {
        return Err(io::Error::other("injected rollback set_len failure"));
    }
    #[cfg(windows)]
    {
        let _ = f;
        // Windows 上 append(true) 句柄只有 FILE_APPEND_DATA，调用 set_len 会被拒绝；另开 write 句柄回滚。
        let rw = OpenOptions::new().write(true).open(path)?;
        return rw.set_len(previous_len);
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        f.set_len(previous_len)
    }
}

#[cfg(test)]
pub(crate) mod test_faults {
    use std::cell::RefCell;

    #[derive(Default, Clone, Copy, Debug)]
    pub(crate) struct FaultConfig {
        pub fail_write_all: bool,
        pub partial_write_failure: bool,
        pub fail_sync_data: bool,
        pub fail_rollback_set_len: bool,
        pub fail_save_meta: bool,
    }

    thread_local! {
        static FAULTS: RefCell<FaultConfig> = const { RefCell::new(FaultConfig::new()) };
    }

    impl FaultConfig {
        const fn new() -> Self {
            Self {
                fail_write_all: false,
                partial_write_failure: false,
                fail_sync_data: false,
                fail_rollback_set_len: false,
                fail_save_meta: false,
            }
        }
    }

    pub(crate) struct FaultGuard;

    impl FaultGuard {
        pub(crate) fn set(config: FaultConfig) -> Self {
            FAULTS.with(|f| *f.borrow_mut() = config);
            Self
        }
    }

    impl Drop for FaultGuard {
        fn drop(&mut self) {
            FAULTS.with(|f| *f.borrow_mut() = FaultConfig::default());
        }
    }

    fn with<T>(f: impl FnOnce(&FaultConfig) -> T) -> T {
        FAULTS.with(|cell| f(&cell.borrow()))
    }

    pub(crate) fn fail_write_all() -> bool {
        with(|c| c.fail_write_all)
    }

    pub(crate) fn partial_write_failure() -> bool {
        with(|c| c.partial_write_failure)
    }

    pub(crate) fn fail_sync_data() -> bool {
        with(|c| c.fail_sync_data)
    }

    pub(crate) fn fail_rollback_set_len() -> bool {
        with(|c| c.fail_rollback_set_len)
    }

    pub(crate) fn fail_save_meta() -> bool {
        with(|c| c.fail_save_meta)
    }
}

fn remove_session_path(path: &std::path::Path) -> io::Result<()> {
    let result = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(meta) if meta.file_type().is_symlink() => {
            // Windows 的目录链接要用 remove_dir；两种操作都只移除链接本身。
            std::fs::remove_file(path).or_else(|_| std::fs::remove_dir(path))
        }
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match result {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

impl SessionStore for JsonlStore {
    fn writer_state(&self, id: &str) -> WriterState {
        if !valid_session_id(id) {
            return WriterState::Free;
        }
        if self.entry(id).state.lock().writer.upgrade().is_some() {
            return WriterState::HeldHere;
        }
        // 不创建锁文件；探测完立刻放开，不影响真正要写的人。
        let Ok(file) = OpenOptions::new().read(true).write(true).open(self.dir.join(format!("{id}.lock"))) else {
            return WriterState::Free;
        };
        match file.try_lock() {
            Ok(()) => WriterState::Free,
            Err(std::fs::TryLockError::WouldBlock) => WriterState::HeldElsewhere,
            Err(std::fs::TryLockError::Error(_)) => WriterState::Free,
        }
    }

    fn claim(&self, id: &str) -> io::Result<djg_core::store::WriterGuard> {
        self.writer(id).map(|w| w as djg_core::store::WriterGuard)
    }

    fn create(&self, meta: &SessionMeta) -> io::Result<()> {
        let _writer = self.claim(&meta.id)?;
        if let Some(paths) = &self.automation_paths
            && !self.meta_path(&meta.id).try_exists()?
        {
            crate::browser::session_data::reactivate(paths, &meta.id)?;
        }
        File::create_new(self.log_path(&meta.id))?;
        self.save_meta(meta)
    }

    fn append(&self, id: &str, event: &SessionEvent) -> io::Result<()> {
        self.append_batch(id, std::slice::from_ref(event)).1
    }

    fn append_batch(&self, id: &str, events: &[SessionEvent]) -> (usize, io::Result<()>) {
        if let Err(e) = check_id(id) {
            return (0, Err(e));
        }
        if events.is_empty() {
            return (0, Ok(()));
        }
        // 先在锁外把整批序列化到同一块缓冲里，写盘时只做一次 write_all + 一次 sync_data。
        let mut bytes = Vec::new();
        for event in events {
            if let Err(e) = serde_json::to_writer(&mut bytes, event) {
                return (0, Err(io::Error::other(e)));
            }
            bytes.push(b'\n');
        }
        let writer = match self.writer(id) {
            Ok(w) => w,
            Err(e) => return (0, Err(e)),
        };
        let entry = self.entry(id);
        let mut state = entry.state.lock();
        if state.deleted {
            return (events.len(), Ok(()));
        }
        // 复用与当前 .lock 句柄绑定的 .jsonl 追加句柄，省去每条事件 open/close。
        // repair / delete 替换文件时会清掉这份缓存，绝不会写到已被替换掉的旧 inode。
        let f = match state.log_file.as_ref() {
            Some((weak, f)) if weak.upgrade().is_some_and(|w| Arc::ptr_eq(&w, &writer)) => f.clone(),
            _ => match OpenOptions::new().append(true).open(self.log_path(id)) {
                Ok(f) => {
                    let f = Arc::new(f);
                    state.log_file = Some((Arc::downgrade(&writer), f.clone()));
                    f
                }
                Err(e) => return (0, Err(e)),
            },
        };
        let previous_len = match f.metadata() {
            Ok(m) => m.len(),
            Err(e) => return (0, Err(e)),
        };
        let written = write_batch_and_sync(&f, &bytes);
        if let Err(e) = written {
            state.log_file = None;
            let log_path = self.log_path(id);
            if let Err(rollback) = rollback_batch_len(&f, &log_path, previous_len) {
                log::warn!("回滚会话 {id} 日志长度失败（保留原始写入错误）：{rollback}");
            }
            return (0, Err(e));
        }
        if let Some((len, _)) = &mut state.snapshot {
            *len = previous_len + bytes.len() as u64;
        }
        (events.len(), Ok(()))
    }

    fn meta(&self, id: &str) -> io::Result<Option<SessionMeta>> {
        check_id(id)?;
        let path = self.meta_path(id);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid session metadata file")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str::<SessionMeta>(&text)
                .map(Some)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn save_meta(&self, meta: &SessionMeta) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(meta).map_err(io::Error::other)?;
        let writer = self.writer(&meta.id)?;
        let entry = self.entry(&meta.id);
        let mut state = entry.state.lock();
        if state.deleted {
            return Ok(());
        }
        let len = std::fs::metadata(self.log_path(&meta.id))?.len();
        #[cfg(test)]
        if test_faults::fail_save_meta() {
            return Err(io::Error::other("injected save_meta failure"));
        }
        crate::atomic::write_atomic(&self.meta_path(&meta.id), &json)?;
        state.snapshot = Some((len, djg_core::tool::content_digest(&json)));
        drop(state);
        drop(writer);
        Ok(())
    }

    fn load(&self, id: &str) -> io::Result<Option<(SessionMeta, Vec<SessionEvent>)>> {
        let mut events = Vec::new();
        let Some(meta) = self.scan_internal(id, &mut |event| events.push(event), true)? else { return Ok(None) };
        if meta.storage_needs_repair {
            // 旧切点有歧义时从可读原文重建，避免分支跳过消息。
            events.retain(|e| !matches!(e.kind, djg_core::EventKind::Compaction { .. }));
        }
        Ok(Some((meta, events)))
    }

    fn scan(&self, id: &str, visit: &mut dyn FnMut(SessionEvent)) -> io::Result<Option<SessionMeta>> {
        self.scan_internal(id, visit, false)
    }

    fn first_matching_event(
        &self,
        id: &str,
        matches: &dyn Fn(&SessionEvent) -> bool,
    ) -> io::Result<Option<SessionEvent>> {
        // 只读搜索不记录 snapshot：大项目搜索会扫过大量未打开的会话，不能给它们种下陈旧快照导致后续写入假冲突。
        let file = File::open(self.log_path(id))?;
        let mut reader = BufReader::with_capacity(128 * 1024, file);
        let mut line = Vec::new();
        loop {
            if tool_record(reader.fill_buf()?) {
                reader.skip_until(b'\n')?;
                continue;
            }
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                return Ok(None);
            }
            if let Ok(event) = serde_json::from_slice(&line)
                && matches(&event)
            {
                return Ok(Some(event));
            }
        }
    }

    fn list(&self) -> io::Result<Vec<SessionMeta>> {
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.ends_with(".meta.json") {
                continue;
            }
            match std::fs::read_to_string(entry.path()).ok().and_then(|t| serde_json::from_str::<SessionMeta>(&t).ok())
            {
                Some(m) => out.push(m),
                None => log::warn!("无法读取会话元数据：{name}"),
            }
        }
        Ok(out)
    }

    fn delete(&self, id: &str) -> io::Result<()> {
        let writer = self.writer(id)?;
        let entry = self.entry(id);
        let mut state = entry.state.lock();
        if state.deleted {
            return Ok(());
        }
        if let Some(paths) = &self.automation_paths {
            crate::browser::session_data::retire(paths, id)?;
        }
        let artifacts = self.artifact_dir(id);
        remove_session_path(&artifacts)?;
        // 最后删元数据；前面的操作如果失败，列表仍能找到这个会话并重试。
        for p in self
            .backup_paths(id)
            .into_iter()
            .chain([self.dir.join(format!("{id}.jsonl.repair.tmp")), self.dir.join(format!("{id}.meta.json.tmp"))])
        {
            remove_session_path(&p)?;
        }
        for p in [self.log_path(id), self.meta_path(id)] {
            match std::fs::remove_file(p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        state.deleted = true;
        state.log_file = None;
        state.snapshot = None;
        drop(state);
        drop(writer);
        self.states.lock().remove(id);
        Ok(())
    }

    fn force_delete(&self, id: &str) -> io::Result<()> {
        check_id(id)?;
        let entry = self.entry(id);
        let mut state = entry.state.lock();
        state.deleted = true;
        state.snapshot = None;
        state.log_file = None;
        let mut files = vec![
            self.log_path(id),
            self.dir.join(format!("{id}.jsonl.repair.tmp")),
            self.meta_path(id),
            self.dir.join(format!("{id}.meta.json.tmp")),
        ];
        files.extend(self.backup_paths(id));
        for path in files {
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                // 某些异常残留（如同名目录占用 .tmp）也一并清掉
                Err(_) if path.is_dir() => {
                    let _ = std::fs::remove_dir_all(&path);
                }
                Err(e) => {
                    log::warn!("强制删除会话文件 {} 失败：{e}", path.display());
                }
            }
        }
        // 仅当无其他进程持锁时才顺手清理 .lock，避免 Unix 下 unlink 活跃锁文件破坏跨进程写互斥。
        let lock_path = self.dir.join(format!("{id}.lock"));
        if let Ok(lock_file) = OpenOptions::new().read(true).write(true).open(&lock_path)
            && lock_file.try_lock().is_ok()
        {
            drop(lock_file);
            let _ = std::fs::remove_file(&lock_path);
        }
        if let Some(paths) = &self.automation_paths
            && let Err(error) = crate::browser::session_data::retire(paths, id)
        {
            log::warn!("强制删除会话 {id} 的浏览器和操作数据失败：{error}");
        }
        let artifacts = self.artifact_dir(id);
        if artifacts.exists()
            && let Err(e) = std::fs::remove_dir_all(&artifacts)
        {
            log::warn!("强制删除会话附件目录 {} 失败：{e}", artifacts.display());
        }
        drop(state);
        self.states.lock().remove(id);
        Ok(())
    }

    fn repair(&self, meta: &SessionMeta, events: &[SessionEvent]) -> io::Result<()> {
        let id = &meta.id;
        check_id(id)?;
        let json = serde_json::to_vec_pretty(meta).map_err(io::Error::other)?;
        let entry = self.entry(id);
        // 如果确实有其他进程正在写这个会话，拒绝覆盖；本进程自己持锁或空闲时允许原子重建。
        // flock 等待放在 `state` 互斥锁之外，避免阻塞同会话的 `writer_state` 探测；用 `claim_lock` 防止同进程自锁。
        let _writer = {
            if let Some(writer) = entry.state.lock().writer.upgrade() {
                writer
            } else {
                let _claiming = entry.claim_lock.lock();
                if let Some(writer) = entry.state.lock().writer.upgrade() {
                    writer
                } else {
                    let file = OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .read(true)
                        .write(true)
                        .open(self.dir.join(format!("{id}.lock")))?;
                    lock_with_grace(&file, self.lock_grace).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::WouldBlock,
                            ::djg_l10n::t!("此会话正在其他窗口或进程中写入，暂时无法修复。请先关闭其他窗口后再试。"),
                        )
                    })?;
                    let mut s = entry.state.lock();
                    if let Some(writer) = s.writer.upgrade() {
                        writer
                    } else {
                        let writer = Arc::new(file);
                        s.writer = Arc::downgrade(&writer);
                        writer
                    }
                }
            }
        };
        if let Some(paths) = &self.automation_paths
            && !self.meta_path(id).try_exists()?
        {
            crate::browser::session_data::reactivate(paths, id)?;
        }
        let mut state = entry.state.lock();

        // 持锁状态下重新核对磁盘版本：如果其他窗口/进程已经更新过该会话，拒绝覆盖，避免丢失新消息。
        let log_path = self.log_path(id);
        let meta_path = self.meta_path(id);
        if let Some((expected_len, expected_digest)) = &state.snapshot {
            let current_len = match std::fs::metadata(&log_path) {
                Ok(m) => m.len(),
                Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
                Err(e) => return Err(e),
            };
            let current_digest = match std::fs::read(&meta_path) {
                Ok(bytes) => djg_core::tool::content_digest(&bytes),
                Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e),
            };
            if current_len != *expected_len || current_digest != *expected_digest {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    ::djg_l10n::t!(
                        "其他窗口或进程已更新此会话，已拒绝覆盖。请创建分支保留当前视图，或重新打开应用加载最新记录。"
                    ),
                ));
            }
        }

        // 用独立版本号备份原日志文件；备份失败时立即停止修复，绝不覆盖原始数据。
        if log_path.exists() {
            let bak = self.next_backup_path(id);
            if let Err(e) = std::fs::copy(&log_path, &bak) {
                return Err(io::Error::new(e.kind(), ::djg_l10n::t!("备份原会话日志失败，已中止修复：{e}"; e: e)));
            }
        }

        // 用唯一临时文件和大缓冲区原子重写健康日志，避免固定临时文件名冲突。
        let log_tmp = self.dir.join(format!(".{id}.jsonl.{}.{}.repair.tmp", std::process::id(), djg_core::new_id()));
        let mut written_len = 0u64;
        let write_log = (|| -> io::Result<()> {
            let file = File::create(&log_tmp)?;
            let mut writer = BufWriter::with_capacity(256 * 1024, file);
            for event in events {
                let line = serde_json::to_vec(event).map_err(io::Error::other)?;
                retry_interrupted(|| writer.write_all(&line))?;
                retry_interrupted(|| writer.write_all(b"\n"))?;
                written_len += line.len() as u64 + 1;
            }
            retry_interrupted(|| writer.flush())?;
            let file = writer.into_inner().map_err(|e| e.into_error())?;
            retry_interrupted(|| file.sync_all())?;
            drop(file);
            std::fs::rename(&log_tmp, &log_path)
        })();
        if let Err(e) = write_log {
            let _ = std::fs::remove_file(&log_tmp);
            return Err(e);
        }

        // 清理旧版本可能卡住的异常 .meta.json.tmp（例如被目录占用），再用唯一临时文件原子写回健康元数据。
        let legacy_meta_tmp = self.dir.join(format!("{id}.meta.json.tmp"));
        if legacy_meta_tmp.is_dir() {
            let _ = std::fs::remove_dir_all(&legacy_meta_tmp);
        }
        crate::atomic::write_atomic(&self.meta_path(id), &json)?;

        state.deleted = false;
        state.log_file = None;
        state.snapshot = Some((written_len, djg_core::tool::content_digest(&json)));
        log::info!("已自动修复会话 {id}（共 {} 条事件，{written_len} 字节）", events.len());
        Ok(())
    }

    fn artifact_dir(&self, id: &str) -> PathBuf {
        if !valid_session_id(id) {
            return self.dir.join(".invalid.artifacts");
        }
        self.dir.join(format!("{id}.artifacts"))
    }

    fn clear_snapshot(&self, id: &str) {
        let mut states = self.states.lock();
        let Some(entry) = states.get(id).cloned() else { return };
        let mut state = entry.state.lock();
        if state.writer.upgrade().is_none() {
            state.snapshot = None;
            state.log_file = None;
            if !state.deleted && Arc::strong_count(&entry) == 2 {
                // 只有 states map 与这里的局部 clone 持有它，顺手清理以防长期运行后 map 膨胀。
                drop(state);
                states.remove(id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::{EventKind, Harness, NoticeLevel, Part, SendMode};

    #[test]
    fn 跳过工具日志只认行首字段且不受正文干扰() {
        let record = SessionEvent {
            seq: 1,
            ts: chrono::Utc::now(),
            run_id: None,
            kind: EventKind::ToolResult {
                call_id: "a".into(),
                name: "read".into(),
                content: "a".repeat(256 * 1024),
                is_error: false,
                display: None,
                duration_ms: 0,
                images: vec![],
                status: None,
            },
        };
        let bytes = serde_json::to_vec(&record).unwrap();
        assert!(tool_record(&bytes));
        assert!(!tool_record(&bytes[..16]));
        assert!(!tool_record(br#"{"seq":1,"ts":"t","type":"assistant_message","extra":{"type":"tool_call"}}"#));
        assert!(!tool_record(br#"{"type":"user_message","parts":[]}"#));
    }

    #[tokio::test]
    async fn 浏览和搜索不缓存完整事件且不改变附件和工具原文() {
        use djg_core::transcript::{Item, Transcript};
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let store = Arc::new(JsonlStore::new(dir.clone()).unwrap());
        let open = || Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let session = open().new_session(dir.clone()).unwrap();
        let id = &session.id;
        let parts = vec![
            Part::text("visible"),
            Part::Image { media_type: "image/png".into(), name: None, data: "AAAA".repeat(16384) },
        ];
        session.append(EventKind::UserMessage { queued_id: None, injected: false, parts: parts.clone(), model: None });
        session.append(EventKind::ToolResult {
            call_id: "call".into(),
            name: "read".into(),
            content: "hidden".repeat(8192),
            is_error: false,
            display: Some(djg_core::ToolDisplay::Text { text: "card".into() }),
            duration_ms: 20,
            images: vec![],
            status: None,
        });
        session.append(EventKind::UserMessage {
            queued_id: None,
            injected: true,
            parts: vec![Part::text("injected")],
            model: None,
        });
        session.append(EventKind::UserMessage {
            queued_id: None,
            injected: false,
            parts: vec![Part::text("Résumé\nend")],
            model: None,
        });
        session.flush_meta();
        let reader = open();
        let mut view = Transcript::default();
        reader.read_session(id, |e| view.apply_display_event(e)).unwrap();
        assert!(
            matches!(&view.items[0], Item::User {parts, ..} if matches!(&parts[1], Part::Image {data, ..} if data.is_empty()))
        );
        assert!(matches!(&view.items[1], Item::Tool(t) if t.display.is_some() && t.output.is_none()));
        assert!(reader.search_session_messages("VISIBLE").contains(id));
        assert!(reader.search_session_messages("hidden").is_empty());
        assert!(reader.search_session_messages("injected").is_empty());
        assert!(reader.search_session_messages("RÉSUMÉ\nend").contains(id));
        reader.set_session_unread(id, true).unwrap();
        assert!(reader.list_sessions()[0].unread);
        reader.set_session_unread(id, false).unwrap();
        assert!(!reader.list_sessions()[0].unread);
        assert!(reader.loaded_meta(id).is_none());
        let full = reader.session(id).unwrap().events();
        assert!(matches!(&full[0].kind, EventKind::UserMessage {parts: saved, ..} if *saved == parts));
        assert!(matches!(&full[1].kind, EventKind::ToolResult {content, ..} if content == &"hidden".repeat(8192)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 双端可只读查看但不能覆盖或重复编号() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let open = || {
            Harness::builder(tokio::runtime::Handle::current())
                .store(Arc::new(JsonlStore::new(dir.clone()).unwrap()))
                .build()
        };
        let store = Arc::new(JsonlStore::new(dir.clone()).unwrap());
        let a = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let b = open();
        let one = a.new_session(dir.clone()).unwrap();
        let writer = store.claim(&one.id).unwrap();
        let two = b.session(&one.id).unwrap();
        assert!(b.send_message(&two.id, vec![Part::text("b")], SendMode::Queue).is_err());
        one.append(EventKind::Notice { level: NoticeLevel::Info, text: "a".into() });
        drop(writer);
        assert!(b.send_message(&two.id, vec![Part::text("b")], SendMode::Queue).is_err());
        let c = open();
        let three = c.session(&two.id).unwrap();
        assert_eq!(three.event_count(), 1);
        assert!(!three.meta().storage_needs_repair);
        c.rename_session(&two.id, "ok").unwrap();
        let d = open();
        d.pin_session(&two.id, true).unwrap();
        d.delete_session(&two.id).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 写锁刚被放开时取得到_一直被占着就在宽限期后报错() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let mut store = JsonlStore::new(dir.clone()).unwrap();
        assert!(store.lock_grace >= Duration::from_millis(100), "by default it waits a little for a closing holder");
        // 另开一个文件描述符占着锁：和本进程里「上一个持有者的文件还没关完」是同一回事
        let hold = |id: &str| {
            let path = dir.join(format!("{id}.lock"));
            let file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path).unwrap();
            file.try_lock().unwrap();
            file
        };

        // 对方在宽限期内放手：等到之后取得到，不当成「别的窗口在写」
        // （宽限期放得很长：睡眠到点的快慢随机器忙闲，不能让测试跟着时间走）
        store.lock_grace = Duration::from_secs(30);
        let holder = hold("soon");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            drop(holder);
        });
        let started = Instant::now();
        let guard = store.claim("soon").expect("the holder let go within the grace period");
        assert!(started.elapsed() >= Duration::from_millis(30), "it waited for the holder instead of racing it");
        release.join().unwrap();
        drop(guard);

        // 一直占着：等满宽限期报错，不会一直挂着
        store.lock_grace = Duration::from_millis(50);
        let _holder = hold("forever");
        let started = Instant::now();
        let err = store.claim("forever").err().expect("still held after the grace period");
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert!(started.elapsed() >= Duration::from_millis(50), "it kept trying for the whole grace period");
        assert!(started.elapsed() < Duration::from_secs(10), "and then gave up");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// 一行 Notice 事件的日志原文（带换行）。
    fn notice(seq: u64, text: &str) -> Vec<u8> {
        let event = SessionEvent {
            seq,
            ts: chrono::Utc::now(),
            run_id: None,
            kind: EventKind::Notice { level: NoticeLevel::Info, text: text.into() },
        };
        let mut line = serde_json::to_vec(&event).unwrap();
        line.push(b'\n');
        line
    }

    /// 手写一个会话：元数据只有老版本就有的必填字段，日志是传进来的原文。
    fn plant(dir: &std::path::Path, id: &str, log: &[u8]) {
        let meta = serde_json::json!({
            "id": id,
            "title": "legacy",
            "workspace": dir,
            "created_at": "2025-01-01T00:00:00Z",
            "updated_at": "2025-01-01T00:00:00Z",
        });
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{id}.meta.json")), serde_json::to_vec_pretty(&meta).unwrap()).unwrap();
        std::fs::write(dir.join(format!("{id}.jsonl")), log).unwrap();
    }

    fn open_at(dir: &std::path::Path) -> Harness {
        Harness::builder(tokio::runtime::Handle::current())
            .store(Arc::new(JsonlStore::new(dir.to_path_buf()).unwrap()))
            .build()
    }

    fn notices(session: &djg_core::Session) -> Vec<String> {
        session
            .events()
            .into_iter()
            .filter_map(|event| match event.kind {
                EventKind::Notice { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn 老版本只有必填字段的会话照常读出_续写后编号接着走() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        plant(&dir, "legacy", &[notice(1, "a"), notice(2, "b")].concat());
        let harness = open_at(&dir);
        let session = harness.session("legacy").unwrap();
        assert_eq!(notices(&session), ["a", "b"]);
        assert!(!session.meta().storage_needs_repair);

        session.append(EventKind::Notice { level: NoticeLevel::Info, text: "c".into() });
        session.flush_meta();
        assert!(session.save_error().is_none());
        let reopened = open_at(&dir).session("legacy").unwrap();
        assert_eq!(reopened.events().iter().map(|event| event.seq).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(notices(&reopened), ["a", "b", "c"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 日志有坏行和写了一半的尾行时_能读的照常读出_原文件不改_不能续写但能分支() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let half = {
            let line = notice(4, "d");
            line[..line.len() / 2].to_vec()
        };
        let log = [notice(1, "a"), notice(2, "b"), b"{not json}\n".to_vec(), notice(3, "c"), half].concat();
        plant(&dir, "torn", &log);
        let harness = open_at(&dir);
        let session = harness.session("torn").unwrap();
        assert_eq!(notices(&session), ["a", "b", "c"], "everything readable is still shown");
        assert!(session.meta().storage_needs_repair);

        // 不能在坏日志后面接着写：新记录会和写了一半的那行粘在一起；原文件一个字节都不能变
        assert!(harness.send_message("torn", vec![Part::text("more")], SendMode::Queue).is_err());
        assert_eq!(std::fs::read(dir.join("torn.jsonl")).unwrap(), log, "the damaged original is never rewritten");

        // 要继续就从分支走：分支带着能读出的消息，自己是健康的
        let fork = harness.fork_session("torn").unwrap();
        assert!(!fork.meta().storage_needs_repair);
        assert_eq!(notices(&fork), ["a", "b", "c"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 重复的序号按物理顺序重新编号_原文件不改() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let log = [notice(1, "a"), notice(2, "b"), notice(2, "c"), notice(2, "d"), notice(3, "e")].concat();
        plant(&dir, "dup", &log);
        let session = open_at(&dir).session("dup").unwrap();
        assert_eq!(notices(&session), ["a", "b", "c", "d", "e"], "no record is dropped or reordered");
        assert_eq!(session.events().iter().map(|event| event.seq).collect::<Vec<_>>(), [1, 2, 3, 4, 5]);
        assert!(session.meta().storage_needs_repair, "the duplicate numbers are reported, not silently fixed");
        assert_eq!(std::fs::read(dir.join("dup.jsonl")).unwrap(), log);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 队列写入失败保留原顺序且异常退出后去重() {
        use djg_core::QueuedMessage;
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let store = Arc::new(JsonlStore::new(dir.clone()).unwrap());
        let open = || {
            Harness::builder(tokio::runtime::Handle::current())
                .store(Arc::new(JsonlStore::new(dir.clone()).unwrap()))
                .build()
        };
        let mut meta = open().new_session(dir.clone()).unwrap().meta();
        let id = &meta.id;
        meta.pending_inputs = [u64::MAX, 2, 3]
            .into_iter()
            .map(|id| QueuedMessage { id, parts: vec![Part::text(id.to_string())], model: None, sleep: None })
            .collect();
        // 并行的测试在 fork 子进程，fork 到 exec 之间子进程会短暂持有同一个文件描述，上一个写锁晚一瞬才真正释放。
        let mut attempts = 0;
        while let Err(e) = store.save_meta(&meta) {
            attempts += 1;
            assert!(e.kind() == io::ErrorKind::WouldBlock && attempts < 100, "{e}");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let h = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let order = |h: &Harness| h.queued_messages(id).iter().map(|m| m.id).collect::<Vec<_>>();
        assert_eq!(order(&h), [u64::MAX, 2, 3]);
        let meta_path = dir.join(format!("{id}.meta.json"));
        let saved_meta = std::fs::read(&meta_path).unwrap();
        std::fs::remove_file(&meta_path).unwrap();
        std::fs::create_dir(&meta_path).unwrap();
        assert!(h.reorder_queued(id, 3, u64::MAX).is_err());
        assert_eq!(order(&h), [u64::MAX, 2, 3]);
        std::fs::remove_dir(&meta_path).unwrap();
        std::fs::write(&meta_path, saved_meta).unwrap();
        h.reorder_queued(id, 3, u64::MAX).unwrap();
        assert_eq!(order(&open()), [3, u64::MAX, 2]);
        // 模拟事件写完但还没来得及更新元数据就退出。
        store
            .append(
                id,
                &SessionEvent {
                    seq: 1,
                    ts: chrono::Utc::now(),
                    run_id: None,
                    kind: EventKind::UserMessage {
                        queued_id: Some(3),
                        injected: false,
                        parts: vec![Part::text("3")],
                        model: None,
                    },
                },
            )
            .unwrap();
        let recovered = open();
        let replayed = recovered.read_session(id, |_| {}).unwrap();
        assert_eq!(replayed.pending_inputs.iter().map(|m| m.id).collect::<Vec<_>>(), [u64::MAX, 2]);
        assert!(recovered.queue_paused(id));
        assert_eq!(order(&recovered), [u64::MAX, 2]);
        recovered.start_queued(id, Some(u64::MAX)).unwrap();
        let session = recovered.session(id).unwrap();
        recovered.agent(&session).wait_idle().await;
        let reopened = open();
        assert_eq!(order(&reopened), [2]);
        assert!(!reopened.session(id).unwrap().meta().storage_needs_repair);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 自动修复会备份原日志并重建健康会话与清除异常临时目录() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let half = {
            let line = notice(4, "d");
            line[..line.len() / 2].to_vec()
        };
        let log = [notice(1, "a"), notice(2, "b"), notice(2, "dup"), b"{bad json}\n".to_vec(), half].concat();
        plant(&dir, "broken", &log);
        // 模拟残留的同名目录堵住了 .meta.json.tmp
        std::fs::create_dir(dir.join("broken.meta.json.tmp")).unwrap();

        let harness = open_at(&dir);
        let session = harness.session("broken").unwrap();
        assert!(session.meta().storage_needs_repair);
        assert!(harness.storage_warning().is_some());
        assert_eq!(harness.problematic_session().map(|(id, _, repair)| (id, repair)), Some(("broken".into(), true)));

        harness.repair_session("broken").unwrap();
        assert!(!session.meta().storage_needs_repair);
        assert!(session.save_error().is_none());
        assert!(harness.storage_warning().is_none());
        assert!(dir.join("broken.jsonl.bak.v1").exists(), "original log is backed up with version before rewriting");

        // 修复后可以正常续写，重新打开也是健康的
        session.append(EventKind::Notice { level: NoticeLevel::Info, text: "after".into() });
        session.flush_meta();
        assert!(session.save_error().is_none());
        let reopened = open_at(&dir).session("broken").unwrap();
        assert!(!reopened.meta().storage_needs_repair);
        assert_eq!(notices(&reopened), ["a", "b", "dup", "after"]);
        assert_eq!(reopened.events().iter().map(|e| e.seq).collect::<Vec<_>>(), [1, 2, 3, 4]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 强制删除可清除无法正常加锁或快照失步的会话() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let store = Arc::new(JsonlStore::new(dir.clone()).unwrap());
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let session = harness.new_session(dir.clone()).unwrap();
        let id = session.id.clone();

        // 模拟外部修改导致快照失步，普通删除会失败
        let other = open_at(&dir);
        other.session(&id).unwrap().append(EventKind::Notice { level: NoticeLevel::Info, text: "ext".into() });
        assert!(harness.delete_session(&id).is_err());

        // 强制删除可以直接清掉内存与磁盘残留
        harness.force_delete_session(&id).unwrap();
        assert!(harness.loaded_meta(&id).is_none());
        assert!(!dir.join(format!("{id}.jsonl")).exists());
        assert!(!dir.join(format!("{id}.meta.json")).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 搜索未打开会话不会种下陈旧快照导致后续假冲突() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let store_a = Arc::new(JsonlStore::new(dir.clone()).unwrap());
        let a = Harness::builder(tokio::runtime::Handle::current()).store(store_a.clone()).build();
        let b = open_at(&dir);

        let created = b.new_session(dir.clone()).unwrap();
        let id = created.id.clone();
        created.append(EventKind::UserMessage {
            queued_id: None,
            injected: false,
            parts: vec![Part::text("needle")],
            model: None,
        });
        created.flush_meta();

        // a 先通过搜索扫过这个未打开的会话
        assert!(a.search_session_messages("needle").contains(&id));
        // 随后 b 继续往这个会话写入
        created.append(EventKind::Notice { level: NoticeLevel::Info, text: "more".into() });
        created.flush_meta();
        drop(created);
        drop(b);

        // a 现在真正打开并写入，不应因为之前搜索过而报“其他进程已修改此会话”
        let loaded = a.session(&id).unwrap();
        loaded.append(EventKind::Notice { level: NoticeLevel::Info, text: "from-a".into() });
        loaded.flush_meta();
        assert!(loaded.save_error().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 同进程多线程并发抢占写锁与高频写入不会自锁误报() {
        use std::sync::Barrier;

        let dir = std::env::temp_dir().join(djg_core::new_id());
        let mut raw_store = JsonlStore::new(dir.clone()).unwrap();
        // 刻意把宽限期设短，确保如果发生同进程 flock 自锁会立刻暴露出来。
        raw_store.lock_grace = Duration::from_millis(30);
        let store = Arc::new(raw_store);
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let session = harness.new_session(dir.clone()).unwrap();
        let id = session.id.clone();

        // 模拟多轮「写锁从空闲被同进程多个线程同时争抢」：线程 0 持锁超过 lock_grace，其余线程同时抢锁写入。
        for round in 0..8 {
            let workers = 10;
            let barrier = Arc::new(Barrier::new(workers));
            let mut handles = Vec::with_capacity(workers);
            for t in 0..workers {
                let b = barrier.clone();
                let s = session.clone();
                let st = store.clone();
                let sid = id.clone();
                handles.push(std::thread::spawn(move || {
                    b.wait();
                    if t == 0 {
                        let _guard = st.claim(&sid).expect("holder thread should claim writer");
                        std::thread::sleep(Duration::from_millis(60));
                        s.append(EventKind::Notice { level: NoticeLevel::Info, text: format!("r{round}-holder") });
                    } else {
                        let _guard = st.claim(&sid).expect("peer thread in same process must share writer");
                        s.append(EventKind::Notice { level: NoticeLevel::Info, text: format!("r{round}-t{t}") });
                        if t % 3 == 0 {
                            s.set_unread(t % 2 == 0);
                        }
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
            assert!(session.save_error().is_none(), "round {round} should have no save error");
        }

        session.flush_meta();
        assert!(session.save_error().is_none());
        let reopened = open_at(&dir).session(&id).unwrap();
        assert!(!reopened.meta().storage_needs_repair);
        assert_eq!(reopened.event_count(), 8 * 10);
        let seqs: Vec<u64> = reopened.events().iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=80).collect::<Vec<_>>());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 只读扫描与索引回填不会种下陈旧快照导致后续写入假冲突() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let a = open_at(&dir);
        let b = open_at(&dir);

        let created = b.new_session(dir.clone()).unwrap();
        let id = created.id.clone();
        created.append(EventKind::Notice { level: NoticeLevel::Info, text: "b1".into() });
        created.flush_meta();

        // 模拟启动时索引回填 / 历史预览 / 导出对未打开会话做 read_session（走 store.scan）
        let mut seen = 0usize;
        a.read_session(&id, |_| seen += 1).unwrap();
        assert_eq!(seen, 1);

        // 外部进程 b 继续写入并释放
        created.append(EventKind::Notice { level: NoticeLevel::Info, text: "b2".into() });
        created.flush_meta();
        drop(created);
        drop(b);

        // a 现在真正打开并续写，不应因为此前的只读 scan 报陈旧快照冲突
        let loaded = a.session(&id).unwrap();
        assert_eq!(notices(&loaded), ["b1", "b2"]);
        loaded.append(EventKind::Notice { level: NoticeLevel::Info, text: "a3".into() });
        loaded.flush_meta();
        assert!(loaded.save_error().is_none());

        let reopened = open_at(&dir).session(&id).unwrap();
        assert!(!reopened.meta().storage_needs_repair);
        assert_eq!(notices(&reopened), ["b1", "b2", "a3"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 闲置会话回收后被外部进程修改_重新打开继续写入不报陈旧快照冲突() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let a = open_at(&dir);

        let s_a = a.new_session(dir.clone()).unwrap();
        let id = s_a.id.clone();
        s_a.append(EventKind::Notice { level: NoticeLevel::Info, text: "a1".into() });
        s_a.flush_meta();
        drop(s_a);

        // 回收空闲会话后，a 的内存中不再持有该 Session，磁盘快照也应同步清掉
        a.release_idle_sessions();
        assert!(a.loaded_meta(&id).is_none());

        // 外部进程（如另一个窗口 / CLI / 定时任务）修改该会话
        {
            let b = open_at(&dir);
            let s_b = b.session(&id).unwrap();
            s_b.append(EventKind::Notice { level: NoticeLevel::Info, text: "b2".into() });
            s_b.flush_meta();
            assert!(s_b.save_error().is_none());
        }

        // a 重新打开该会话，应加载到最新内容并能顺利续写
        let reloaded = a.session(&id).unwrap();
        assert_eq!(notices(&reloaded), ["a1", "b2"]);
        reloaded.append(EventKind::Notice { level: NoticeLevel::Info, text: "a3".into() });
        reloaded.flush_meta();
        assert!(reloaded.save_error().is_none());

        let reopened = open_at(&dir).session(&id).unwrap();
        assert!(!reopened.meta().storage_needs_repair);
        assert_eq!(notices(&reopened), ["a1", "b2", "a3"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 未载入会话做置顶归档标未读后被外部修改_再次操作与打开不报假冲突() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let a = open_at(&dir);
        let b = open_at(&dir);

        let s_b = b.new_session(dir.clone()).unwrap();
        let id = s_b.id.clone();
        s_b.append(EventKind::Notice { level: NoticeLevel::Info, text: "init".into() });
        s_b.flush_meta();

        // a 在未载入会话时做轻量元数据修改（置顶、标未读、归档再恢复）
        a.pin_session(&id, true).unwrap();
        a.set_session_unread(&id, true).unwrap();
        a.archive_session(&id, true).unwrap();
        a.archive_session(&id, false).unwrap();
        assert!(a.loaded_meta(&id).is_none());

        // 外部进程 b 重新加载并追加新事件
        drop(s_b);
        drop(b);
        {
            let c = open_at(&dir);
            let s_c = c.session(&id).unwrap();
            s_c.append(EventKind::Notice { level: NoticeLevel::Info, text: "from-c".into() });
            s_c.flush_meta();
            assert!(s_c.save_error().is_none());
        }

        // a 再次做轻量修改并打开续写，全部应成功且不报陈旧快照冲突
        a.pin_session(&id, false).unwrap();
        let loaded = a.session(&id).unwrap();
        assert_eq!(notices(&loaded), ["init", "from-c"]);
        loaded.append(EventKind::Notice { level: NoticeLevel::Info, text: "from-a".into() });
        loaded.flush_meta();
        assert!(loaded.save_error().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 高强度多会话并发混合读写与扫描_不丢事件不损坏() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let store = Arc::new(JsonlStore::new(dir.clone()).unwrap());
        let harness = Harness::builder(tokio::runtime::Handle::current()).store(store.clone()).build();
        let sessions: Vec<_> = (0..4).map(|_| harness.new_session(dir.clone()).unwrap()).collect();
        let ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();

        let mut handles = Vec::new();
        for (idx, session) in sessions.iter().enumerate() {
            for writer_idx in 0..3 {
                let s = session.clone();
                handles.push(std::thread::spawn(move || {
                    for step in 0..20 {
                        if step % 4 == 0 {
                            s.append_many(vec![
                                EventKind::Notice {
                                    level: NoticeLevel::Info,
                                    text: format!("s{idx}-w{writer_idx}-{step}-a"),
                                },
                                EventKind::Notice {
                                    level: NoticeLevel::Info,
                                    text: format!("s{idx}-w{writer_idx}-{step}-b"),
                                },
                            ]);
                        } else {
                            s.append(EventKind::Notice {
                                level: NoticeLevel::Info,
                                text: format!("s{idx}-w{writer_idx}-{step}"),
                            });
                        }
                        if step % 5 == 0 {
                            s.flush_meta();
                        }
                    }
                }));
            }
            // 同时并发只读扫描与状态探测
            let h = harness.clone();
            let st = store.clone();
            let sid = session.id.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..25 {
                    let _ = h.read_session(&sid, |_| {});
                    let _ = st.writer_state(&sid);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        // 每个会话 3 个写线程 × (5 次双事件 + 15 次单事件 = 25 条) = 75 条事件
        for (idx, session) in sessions.iter().enumerate() {
            session.flush_meta();
            assert!(session.save_error().is_none(), "session {idx} should have no save error");
            let reopened = open_at(&dir).session(&ids[idx]).unwrap();
            assert!(!reopened.meta().storage_needs_repair);
            assert_eq!(reopened.event_count(), 75);
            let seqs: Vec<u64> = reopened.events().iter().map(|e| e.seq).collect();
            assert_eq!(seqs, (1..=75).collect::<Vec<_>>());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 外部进程持锁时自动修复不阻塞状态探测且拒绝覆盖() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let mut raw_store = JsonlStore::new(dir.clone()).unwrap();
        raw_store.lock_grace = Duration::from_millis(120);
        let store = Arc::new(raw_store);
        plant(&dir, "locked", &notice(1, "a"));

        // 模拟外部进程持有 .lock
        let lock_file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("locked.lock"))
            .unwrap();
        lock_file.try_lock().unwrap();

        let (meta, events) = store.load("locked").unwrap().unwrap();
        let store_for_repair = store.clone();
        let repair_handle = std::thread::spawn(move || store_for_repair.repair(&meta, &events));

        // 稍微等 repair 进入 lock_with_grace 等待，期间 writer_state 必须立刻返回，不被阻塞
        std::thread::sleep(Duration::from_millis(20));
        let probe_start = Instant::now();
        assert_eq!(store.writer_state("locked"), WriterState::HeldElsewhere);
        assert!(probe_start.elapsed() < Duration::from_millis(60), "writer_state must not be blocked by repair()");

        let err = repair_handle.join().unwrap().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(lock_file);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 双实例打开同一会话时自动修复拒绝覆盖另一实例的新消息() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let harness_a = open_at(&dir);
        let session_a = harness_a.new_session(dir.clone()).unwrap();
        let id = session_a.id.clone();

        // 两个独立实例同时打开同一个 0 事件会话
        let harness_b = open_at(&dir);
        let session_b = harness_b.session(&id).unwrap();
        assert_eq!(session_b.event_count(), 0);

        // 实例 A 追加消息并落盘
        session_a.append(EventKind::Notice { level: NoticeLevel::Info, text: "from-instance-a".into() });
        session_a.flush_meta();
        assert!(session_a.save_error().is_none());

        // 实例 B 持有旧快照尝试自动修复：必须拒绝覆盖，保留实例 A 的新消息
        let err = harness_b.repair_session(&id).unwrap_err();
        assert!(
            err.to_string().contains("其他窗口或进程已更新")
                || err.to_string().contains("updated by another window")
                || err.to_string().contains("Another window or process updated"),
            "unexpected repair error: {err}"
        );

        let reopened = open_at(&dir).session(&id).unwrap();
        assert_eq!(reopened.event_count(), 1);
        assert_eq!(notices(&reopened), ["from-instance-a"]);

        // 实例 B 可以通过创建恢复分支保存自己的视图，且不影响原会话
        let forked = harness_b.fork_session(&id).unwrap();
        assert_ne!(forked.id, id);
        let reopened_after_fork = open_at(&dir).session(&id).unwrap();
        assert_eq!(notices(&reopened_after_fork), ["from-instance-a"]);

        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 自动修复备份使用递增版本号且备份失败时中止覆盖() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let log_v1 = [notice(1, "first"), b"{corrupt}\n".to_vec()].concat();
        plant(&dir, "ver", &log_v1);

        let harness = open_at(&dir);
        let session = harness.session("ver").unwrap();
        harness.repair_session("ver").unwrap();
        let bak1 = dir.join("ver.jsonl.bak.v1");
        assert!(bak1.exists());
        assert_eq!(std::fs::read(&bak1).unwrap(), log_v1);

        // 追加一条消息后再次修复，应产出 v2 且保留 v1 原样
        session.append(EventKind::Notice { level: NoticeLevel::Info, text: "second".into() });
        session.flush_meta();
        let log_before_v2 = std::fs::read(dir.join("ver.jsonl")).unwrap();
        harness.repair_session("ver").unwrap();
        let bak2 = dir.join("ver.jsonl.bak.v2");
        assert!(bak2.exists());
        assert_eq!(std::fs::read(&bak1).unwrap(), log_v1, "旧备份 v1 不应被覆盖");
        assert_eq!(std::fs::read(&bak2).unwrap(), log_before_v2);

        // 模拟备份失败：预先建一个名为 ver.jsonl.bak.v3 的只读/非空目录，或让目标目录不可写
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let orig_bytes = std::fs::read(dir.join("ver.jsonl")).unwrap();
            // 持有锁文件需要提前打开：先确保 .lock 已存在，再把目录设为 0o500 令新建备份文件失败
            let lock_path = dir.join("ver.lock");
            assert!(lock_path.exists());
            let prev_perm = std::fs::metadata(&dir).unwrap().permissions();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            // Docker 容器内以 root（uid 0）运行时 0o500 不会拦截写入，探测确认受阻后再验证失败中止。
            let probe = dir.join(".perm-probe");
            if std::fs::File::create(&probe).is_ok() {
                let _ = std::fs::remove_file(&probe);
                std::fs::set_permissions(&dir, prev_perm).unwrap();
            } else {
                let err = harness.repair_session("ver");
                std::fs::set_permissions(&dir, prev_perm).unwrap();
                assert!(err.is_err(), "备份失败必须中止修复");
                assert_eq!(std::fs::read(dir.join("ver.jsonl")).unwrap(), orig_bytes, "备份失败时原日志不得被覆盖");
            }
        }

        std::fs::remove_dir_all(dir).unwrap();
    }

    fn batch_event(seq: u64, text: &str) -> SessionEvent {
        SessionEvent {
            seq,
            ts: chrono::Utc::now(),
            run_id: None,
            kind: EventKind::Notice { level: NoticeLevel::Info, text: text.into() },
        }
    }

    fn batch_rig(tag: &str) -> (PathBuf, JsonlStore, SessionMeta) {
        let dir = std::env::temp_dir().join(format!("djg-jsonl-fault-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = JsonlStore::new(dir.clone()).unwrap();
        let meta: SessionMeta = serde_json::from_value(serde_json::json!({
            "id": "faults",
            "title": "faults",
            "workspace": dir,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap();
        store.create(&meta).unwrap();
        (dir, store, meta)
    }

    fn assert_clean_lines(raw: &[u8]) -> Vec<SessionEvent> {
        assert!(raw.ends_with(b"\n"), "日志末尾必须是完整换行，不能有半行残留");
        raw.split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).expect("每一行都是合法 JSON"))
            .collect()
    }

    #[test]
    fn 追加日志部分写失败_sync失败_整批失败均回滚原字节并可继续追加() {
        for mode in ["partial", "sync", "write_all"] {
            let (dir, store, _meta) = batch_rig(mode);
            let initial = vec![batch_event(1, "alpha"), batch_event(2, "beta"), batch_event(3, "gamma")];
            let (n, r) = store.append_batch("faults", &initial);
            assert_eq!(n, 3);
            r.unwrap();
            let log_path = dir.join("faults.jsonl");
            let meta_path = dir.join("faults.meta.json");
            let before_raw = std::fs::read(&log_path).unwrap();
            let before_meta = std::fs::read(&meta_path).unwrap();

            {
                let cfg = match mode {
                    "partial" => test_faults::FaultConfig { partial_write_failure: true, ..Default::default() },
                    "sync" => test_faults::FaultConfig { fail_sync_data: true, ..Default::default() },
                    _ => test_faults::FaultConfig { fail_write_all: true, ..Default::default() },
                };
                let _guard = test_faults::FaultGuard::set(cfg);
                let next = vec![batch_event(4, "delta"), batch_event(5, "epsilon")];
                let (n, err) = store.append_batch("faults", &next);
                assert_eq!(n, 0, "{mode} 失败时不应报告已写入条数");
                assert!(err.is_err());
                assert_eq!(std::fs::read(&log_path).unwrap(), before_raw, "{mode} 失败后必须回滚到原字节");
                assert_eq!(std::fs::read(&meta_path).unwrap(), before_meta, "{mode} 失败不应改动 .meta.json");
            }

            // 故障解除后同一实例继续 append（走快照核对与重新打开句柄），不留半行也不丢原行。
            let next = vec![batch_event(4, "delta"), batch_event(5, "epsilon")];
            let (n, r) = store.append_batch("faults", &next);
            assert_eq!(n, 2);
            r.unwrap();
            let after_raw = std::fs::read(&log_path).unwrap();
            assert!(after_raw.starts_with(&before_raw));
            let events = assert_clean_lines(&after_raw);
            assert_eq!(events.len(), 5);
            let loaded = store.load("faults").unwrap().unwrap().1;
            assert_eq!(loaded.len(), 5);

            // 新实例重新打开同样能继续 append。
            drop(store);
            let reopened = JsonlStore::new(dir.clone()).unwrap();
            let (n, r) = reopened.append_batch("faults", &[batch_event(6, "zeta")]);
            assert_eq!(n, 1);
            r.unwrap();
            assert_eq!(assert_clean_lines(&std::fs::read(&log_path).unwrap()).len(), 6);
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn 回滚set_len自身失败时快照保护拒绝继续盲写且原前缀完整() {
        let (dir, store, _meta) = batch_rig("rollback-fail");
        let initial = vec![batch_event(1, "one"), batch_event(2, "two")];
        let (n, r) = store.append_batch("faults", &initial);
        assert_eq!(n, 2);
        r.unwrap();
        let log_path = dir.join("faults.jsonl");
        let before_raw = std::fs::read(&log_path).unwrap();
        {
            let _guard = test_faults::FaultGuard::set(test_faults::FaultConfig {
                partial_write_failure: true,
                fail_rollback_set_len: true,
                ..Default::default()
            });
            let (n, err) = store.append_batch("faults", &[batch_event(3, "three-long-payload")]);
            assert_eq!(n, 0);
            assert!(err.is_err());
        }
        let torn_raw = std::fs::read(&log_path).unwrap();
        assert!(torn_raw.len() > before_raw.len() && torn_raw.starts_with(&before_raw));
        assert_ne!(torn_raw.len(), before_raw.len());

        // 回滚失败导致文件长度与缓存快照不一致：同一实例再次 append 必须拒绝而不是接着撕裂尾巴盲写。
        let (n, retry_err) = store.append_batch("faults", &[batch_event(4, "four")]);
        assert_eq!(n, 0);
        assert!(retry_err.is_err(), "快照长度不匹配时必须拒绝继续盲写");
        assert_eq!(std::fs::read(&log_path).unwrap(), torn_raw, "拒绝盲写后文件不再被追加破坏");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_meta失败不损坏日志与旧元数据且后续追加正常() {
        let (dir, store, meta) = batch_rig("meta-fail");
        let (n, r) = store.append_batch("faults", &[batch_event(1, "m1")]);
        assert_eq!(n, 1);
        r.unwrap();
        let meta_path = dir.join("faults.meta.json");
        let meta_before = std::fs::read(&meta_path).unwrap();
        let mut updated = meta.clone();
        updated.title = "renamed-title".into();
        {
            let _guard =
                test_faults::FaultGuard::set(test_faults::FaultConfig { fail_save_meta: true, ..Default::default() });
            assert!(store.save_meta(&updated).is_err());
        }
        assert_eq!(std::fs::read(&meta_path).unwrap(), meta_before);
        let (n, r) = store.append_batch("faults", &[batch_event(2, "m2")]);
        assert_eq!(n, 1);
        r.unwrap();
        assert_eq!(store.load("faults").unwrap().unwrap().1.len(), 2);
        store.save_meta(&updated).unwrap();
        assert_eq!(store.meta("faults").unwrap().unwrap().title, "renamed-title");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
