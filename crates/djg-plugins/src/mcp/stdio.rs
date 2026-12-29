//! stdio 传输：把服务当子进程运行，标准输入输出上一行一条 JSON-RPC 消息。
//!
//! 进程自成一个进程组：停止时先关掉它的标准输入（规范里的正常退出方式），等一会儿还没退就按组发 SIGTERM，
//! 再不行 SIGKILL，连它派生的进程（`npx` 拉起的 node 之类）一起收拾干净。

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use super::wire::{self, Incoming, McpError, Note};

/// 怎么启动一个服务。
pub(super) struct Launch {
    /// 日志里用的名字（服务 ID）。
    pub label: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
}

enum Out {
    Line(Vec<u8>),
    /// 关掉服务的标准输入。
    Close,
}

/// 保留多少行 stderr 给界面看。
const STDERR_LINES: usize = 40;
/// stderr 一行最多留多少字节。
const STDERR_LINE_BYTES: usize = 2000;
/// 正常退出（关掉输入之后）给服务多长时间。
const GRACE: Duration = Duration::from_millis(1500);

struct Shared {
    label: String,
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>,
    out: mpsc::Sender<Out>,
    closed: Mutex<Option<String>>,
    /// 断开的那一刻变成真，给想等着看的人用。
    closed_signal: watch::Sender<bool>,
    notes: broadcast::Sender<Note>,
    stderr: Mutex<VecDeque<String>>,
    /// stderr 读到头了：说明断开的原因之前，要等它把最后几行读完。
    stderr_done: watch::Sender<bool>,
    exit: Mutex<Option<String>>,
    /// 输出里不是协议消息的行数（只在前几条里提醒）。
    noise: AtomicU64,
}

impl Shared {
    fn close(&self, reason: String) {
        {
            let mut closed = self.closed.lock();
            if closed.is_some() {
                return;
            }
            *closed = Some(reason.clone());
        }
        self.closed_signal.send_replace(true);
        let pending: Vec<_> = self.pending.lock().drain().collect();
        for (_, tx) in pending {
            let _ = tx.send(Err(McpError::Closed(reason.clone())));
        }
    }

    fn fail_pending(&self, error: impl Fn() -> McpError) {
        let pending: Vec<_> = self.pending.lock().drain().collect();
        for (_, tx) in pending {
            let _ = tx.send(Err(error()));
        }
    }

    fn stderr_tail(&self, lines: usize) -> String {
        let stderr = self.stderr.lock();
        let skip = stderr.len().saturating_sub(lines);
        stderr.iter().skip(skip).cloned().collect::<Vec<_>>().join("\n")
    }

    /// 断开时给用户看的原因：退出情况加上最后几行 stderr。
    fn reason(&self) -> String {
        let exit = self.exit.lock().clone();
        let tail = self.stderr_tail(6);
        match (exit, tail.is_empty()) {
            (Some(exit), true) => ::djg_l10n::t!("程序已退出（{exit}）。"; exit: exit),
            (Some(exit), false) => {
                ::djg_l10n::t!("程序已退出（{exit}）。它最后输出的内容：{tail}"; exit: exit, tail: tail)
            }
            (None, true) => ::djg_l10n::t!("程序关闭了它的输出。").to_string(),
            (None, false) => ::djg_l10n::t!("程序关闭了它的输出。它最后输出的内容：{tail}"; tail: tail),
        }
    }

    fn send_line(&self, message: &Value) {
        let mut bytes = serde_json::to_vec(message).unwrap_or_default();
        bytes.push(b'\n');
        // 通道满了就丢：这只用在给服务的回复和取消通知上，不值得为它们等
        let _ = self.out.try_send(Out::Line(bytes));
    }
}

pub(super) struct StdioLink {
    shared: Arc<Shared>,
    pid: u32,
    exited: watch::Receiver<bool>,
}

impl StdioLink {
    /// 启动进程。要在 tokio 运行时里调用。
    pub fn spawn(launch: Launch) -> Result<Self, McpError> {
        let mut command = Command::new(&launch.program);
        command
            .args(&launch.args)
            .current_dir(&launch.cwd)
            .env_clear()
            .envs(launch.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        command.process_group(0);
        // 应用本身没有控制台：不加这个标志，每个服务都会闪出一个黑色的控制台窗口
        #[cfg(windows)]
        command.creation_flags(crate::shell_env::CREATE_NO_WINDOW);
        let mut child = command.spawn().map_err(|e| {
            McpError::Transport(::djg_l10n::t!("无法启动程序 {program}：{e}"; program: launch.program.display(), e: e))
        })?;
        let pid = child.id().unwrap_or(0);
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(McpError::Transport("the child process has no standard streams".to_string()));
        };

        let (out, out_rx) = mpsc::channel(64);
        let (notes, _) = broadcast::channel(32);
        let shared = Arc::new(Shared {
            label: launch.label,
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            out,
            closed: Mutex::new(None),
            closed_signal: watch::channel(false).0,
            notes,
            stderr: Mutex::new(VecDeque::new()),
            stderr_done: watch::channel(false).0,
            exit: Mutex::new(None),
            noise: AtomicU64::new(0),
        });
        let (exit_tx, exited) = watch::channel(false);
        tokio::spawn(write_loop(stdin, out_rx, shared.clone(), exited.clone()));
        tokio::spawn(read_loop(stdout, shared.clone(), exited.clone()));
        tokio::spawn(stderr_loop(stderr, shared.clone()));
        tokio::spawn(wait_loop(child, pid, shared.clone(), exit_tx));
        Ok(Self { shared, pid, exited })
    }

    pub fn pid(&self) -> u32 {
        if *self.exited.borrow() { 0 } else { self.pid }
    }

    pub fn notes(&self) -> broadcast::Receiver<Note> {
        self.shared.notes.subscribe()
    }

    /// 已经断开的话，原因是什么。
    pub fn closed(&self) -> Option<String> {
        self.shared.closed.lock().clone()
    }

    /// 断开的那一刻变成真。
    pub fn watch_closed(&self) -> watch::Receiver<bool> {
        self.shared.closed_signal.subscribe()
    }

    pub fn stderr_tail(&self) -> String {
        self.shared.stderr_tail(STDERR_LINES)
    }

    /// 发一个请求，等回应。调用方负责超时和取消：future 被丢掉时，这里会自动告诉服务别做了。
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        let shared = &self.shared;
        let id = shared.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        // 先登记再查有没有断开：断开的那一刻会清空登记表，晚一步登记的这里查得到
        shared.pending.lock().insert(id, tx);
        let mut guard = PendingGuard { shared: shared.clone(), id, done: false };
        if let Some(reason) = shared.closed.lock().clone() {
            guard.done = true;
            shared.pending.lock().remove(&id);
            return Err(McpError::Closed(reason));
        }
        let mut bytes = serde_json::to_vec(&wire::request(id, method, params))
            .map_err(|e| McpError::Protocol(format!("cannot encode the request: {e}")))?;
        bytes.push(b'\n');
        if shared.out.send(Out::Line(bytes)).await.is_err() {
            guard.done = true;
            shared.pending.lock().remove(&id);
            let reason = shared.closed.lock().clone().unwrap_or_else(|| shared.reason());
            return Err(McpError::Closed(reason));
        }
        let outcome = rx.await;
        guard.done = true;
        match outcome {
            Ok(result) => result,
            Err(_) => Err(McpError::Closed(shared.closed.lock().clone().unwrap_or_else(|| shared.reason()))),
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        let mut bytes = serde_json::to_vec(&wire::notification(method, params))
            .map_err(|e| McpError::Protocol(format!("cannot encode the notification: {e}")))?;
        bytes.push(b'\n');
        self.shared
            .out
            .send(Out::Line(bytes))
            .await
            .map_err(|_| McpError::Closed(self.closed().unwrap_or_else(|| self.shared.reason())))
    }

    /// 停掉服务：关输入 → 等它自己退 → SIGTERM → SIGKILL。
    pub async fn shutdown(&self) {
        // 用非阻塞 try_send 避免子进程卡死写满 stdin 管道时 shutdown() 永久死锁。
        let _ = self.shared.out.try_send(Out::Close);
        if !self.wait_exit(GRACE).await && self.pid != 0 {
            signal_group(self.pid, SIG_TERM);
            if !self.wait_exit(GRACE).await {
                signal_group(self.pid, SIG_KILL);
                self.wait_exit(Duration::from_secs(1)).await;
            }
        } else if self.pid != 0 {
            // 主进程已退，但可能仍有子孙进程占着管道，按进程组兜底清理（不回退单 PID 避免误杀）。
            signal_group_only(self.pid, SIG_KILL);
        }
        self.shared.close(::djg_l10n::t!("已停止。").to_string());
    }

    async fn wait_exit(&self, limit: Duration) -> bool {
        let mut exited = self.exited.clone();
        tokio::time::timeout(limit, exited.wait_for(|gone| *gone)).await.is_ok()
    }
}

impl Drop for StdioLink {
    fn drop(&mut self) {
        // 没走正常的停止流程就丢掉了：至少别把它和它派生的进程留在后台
        if self.pid != 0 {
            if !*self.exited.borrow() {
                signal_group(self.pid, SIG_KILL);
            } else {
                signal_group_only(self.pid, SIG_KILL);
            }
        }
        self.shared.close(::djg_l10n::t!("已停止。").to_string());
    }
}

/// 请求的 future 被丢掉（超时、取消）时：撤掉登记，并通知服务不用再做了。
struct PendingGuard {
    shared: Arc<Shared>,
    id: u64,
    done: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        self.shared.pending.lock().remove(&self.id);
        if self.shared.closed.lock().is_none() {
            self.shared.send_line(&wire::notification(
                "notifications/cancelled",
                json!({ "requestId": self.id, "reason": "the client stopped waiting" }),
            ));
        }
    }
}

// ---------------------------------------------------------------- 读写与监视

async fn write_loop(
    mut stdin: ChildStdin,
    mut rx: mpsc::Receiver<Out>,
    shared: Arc<Shared>,
    exited: watch::Receiver<bool>,
) {
    let mut closed = shared.closed_signal.subscribe();
    loop {
        // 同时监听 closed_signal，打破 write_loop 持有 Arc<Shared>（含 Sender<Out>）导致的强引用环泄漏。
        let item = tokio::select! {
            biased;
            _ = closed.wait_for(|done| *done) => break,
            item = rx.recv() => match item {
                Some(item) => item,
                None => break,
            },
        };
        match item {
            Out::Line(bytes) => {
                let sent = tokio::select! {
                    biased;
                    _ = closed.wait_for(|done| *done) => break,
                    res = async {
                        stdin.write_all(&bytes).await?;
                        stdin.flush().await
                    } => res,
                };
                if let Err(e) = sent {
                    // 写不进去多半是程序已经退出了：先等退出状态和它最后的输出，免得原因只剩一句「管道已断开」
                    settle(&shared, exited).await;
                    let reason = if shared.exit.lock().is_some() {
                        shared.reason()
                    } else {
                        ::djg_l10n::t!("写入程序的标准输入失败：{e}"; e: e)
                    };
                    shared.close(reason);
                    break;
                }
            }
            Out::Close => break,
        }
    }
    // 丢掉 stdin 就是关闭输入
    drop(stdin);
}

enum Line {
    Eof,
    /// 读到了一整行（在 `line` 里，不含换行）。
    Data,
    /// 这一行超过上限，已经读到换行为止丢掉了。
    TooLong,
}

/// 读一行，最多留 `cap` 字节；超过的部分读掉丢弃。
async fn read_line_capped<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    line: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<Line> {
    line.clear();
    let mut overflow = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            // 最后一行没有换行也算一行
            return Ok(if overflow {
                Line::TooLong
            } else if line.is_empty() {
                Line::Eof
            } else {
                Line::Data
            });
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let take = newline.unwrap_or(chunk.len());
        if !overflow {
            if line.len() + take > cap {
                overflow = true;
                line.clear();
            } else {
                line.extend_from_slice(&chunk[..take]);
            }
        }
        let used = newline.map_or(chunk.len(), |at| at + 1);
        reader.consume(used);
        if newline.is_some() {
            return Ok(if overflow { Line::TooLong } else { Line::Data });
        }
    }
}

async fn read_loop(stdout: ChildStdout, shared: Arc<Shared>, exited: watch::Receiver<bool>) {
    let mut reader = BufReader::with_capacity(64 * 1024, stdout);
    let mut line = Vec::new();
    let mut closed = shared.closed_signal.subscribe();
    loop {
        let res = tokio::select! {
            biased;
            _ = closed.wait_for(|done| *done) => break,
            res = read_line_capped(&mut reader, &mut line, wire::MAX_MESSAGE_BYTES) => res,
        };
        match res {
            Ok(Line::Data) => handle_line(&shared, &line),
            Ok(Line::TooLong) => {
                log::warn!("MCP 服务 {} 发来了超过上限的消息，已丢弃", shared.label);
                shared.fail_pending(|| McpError::TooLarge);
            }
            Ok(Line::Eof) => break,
            Err(e) => {
                log::debug!("读取 MCP 服务 {} 的输出出错：{e}", shared.label);
                break;
            }
        }
    }
    // 输出到头了：多半是进程退出了
    settle(&shared, exited).await;
    let reason = shared.reason();
    shared.close(reason);
}

/// 说明断开的原因之前，等一下进程的退出状态和 stderr 的最后几行（都有上限，不会一直等）。
async fn settle(shared: &Shared, mut exited: watch::Receiver<bool>) {
    let _ = tokio::time::timeout(Duration::from_secs(1), exited.wait_for(|gone| *gone)).await;
    let mut stderr_done = shared.stderr_done.subscribe();
    let _ = tokio::time::timeout(Duration::from_millis(500), stderr_done.wait_for(|done| *done)).await;
}

fn handle_line(shared: &Shared, line: &[u8]) {
    let Ok(text) = std::str::from_utf8(line) else {
        noise(shared, "(not UTF-8)");
        return;
    };
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    match wire::parse_incoming(text) {
        Ok(Incoming::Response { id, outcome }) => {
            match wire::id_number(&id).and_then(|number| shared.pending.lock().remove(&number)) {
                Some(tx) => {
                    let _ = tx.send(outcome.map_err(McpError::Rpc));
                }
                None => log::debug!("MCP 服务 {} 回了一个没人等的结果（id {id}），已忽略", shared.label),
            }
        }
        Ok(Incoming::Request { id, method }) => {
            // 旧版的服务可以反过来给客户端发请求。大结果只回 ping，别的都说不支持
            if method == "ping" {
                shared.send_line(&json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
            } else {
                log::info!("MCP 服务 {} 请求了 {method}，大结果没有提供这类能力，已拒绝", shared.label);
                shared.send_line(&wire::error_response(
                    &id,
                    wire::ERR_METHOD_NOT_FOUND,
                    "method not supported by the client",
                ));
            }
        }
        Ok(Incoming::Notification { method, params }) => {
            let _ = shared.notes.send(Note { method, params });
        }
        Err(_) => noise(shared, text),
    }
}

fn noise(shared: &Shared, text: &str) {
    let count = shared.noise.fetch_add(1, Ordering::Relaxed);
    let shown: String = text.chars().take(200).collect();
    if count < 5 {
        log::warn!("MCP 服务 {} 在标准输出里写了不是协议消息的内容：{shown}", shared.label);
    } else {
        log::debug!("MCP 服务 {} 的非协议输出：{shown}", shared.label);
    }
}

async fn stderr_loop(stderr: ChildStderr, shared: Arc<Shared>) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut closed = shared.closed_signal.subscribe();
    loop {
        let res = tokio::select! {
            biased;
            _ = closed.wait_for(|done| *done) => break,
            res = read_line_capped(&mut reader, &mut line, STDERR_LINE_BYTES) => res,
        };
        match res {
            Ok(Line::Data) => push_stderr(&shared, String::from_utf8_lossy(&line).trim_end().to_string()),
            Ok(Line::TooLong) => push_stderr(&shared, "…".to_string()),
            Ok(Line::Eof) | Err(_) => break,
        }
    }
    shared.stderr_done.send_replace(true);
}

fn push_stderr(shared: &Shared, line: String) {
    if line.is_empty() {
        return;
    }
    log::debug!("[mcp {}] {line}", shared.label);
    let mut stderr = shared.stderr.lock();
    stderr.push_back(line);
    while stderr.len() > STDERR_LINES {
        stderr.pop_front();
    }
}

async fn wait_loop(mut child: Child, pid: u32, shared: Arc<Shared>, exit_tx: watch::Sender<bool>) {
    let text = match child.wait().await {
        Ok(status) => describe_exit(&status),
        Err(e) => e.to_string(),
    };
    *shared.exit.lock() = Some(text);
    let _ = exit_tx.send(true);
    // 进程退了但输出还被它派生的进程占着：过几秒按进程组兜底清理并关闭通道，避免孤儿进程与读协程泄漏。
    tokio::time::sleep(Duration::from_secs(3)).await;
    if pid != 0 {
        signal_group_only(pid, SIG_KILL);
    }
    let reason = shared.reason();
    shared.close(reason);
}

fn describe_exit(status: &std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return ::djg_l10n::t!("被信号 {signal} 终止"; signal: signal);
        }
    }
    match status.code() {
        Some(code) => ::djg_l10n::t!("退出码 {code}"; code: code),
        None => ::djg_l10n::t!("原因不明").to_string(),
    }
}

// ---------------------------------------------------------------- 进程与路径

#[cfg(unix)]
pub(super) const SIG_TERM: i32 = libc::SIGTERM;
#[cfg(unix)]
pub(super) const SIG_KILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
pub(super) const SIG_TERM: i32 = 15;
#[cfg(not(unix))]
pub(super) const SIG_KILL: i32 = 9;

/// 给进程组发信号：子进程是自己进程组的组长（`process_group(0)`），按组发可以连带它派生的进程。
#[cfg(unix)]
pub(super) fn signal_group(pid: u32, signal: i32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: killpg / kill 只是向一个进程号发信号，不涉及内存；pid 是我们自己启动并且还没回收的子进程，
    // 调用方已经确认它没有退出。
    unsafe {
        if libc::killpg(pid as i32, signal) != 0 {
            libc::kill(pid as i32, signal);
        }
    }
}

/// 仅按进程组发信号，绝不回退 `kill(pid)`：用于主进程已被 `wait` 回收后清理残留子孙进程，防止 PID 复用误杀。
#[cfg(unix)]
pub(super) fn signal_group_only(pid: u32, signal: i32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: 仅向独立进程组发信号，即使原组长 PID 已被回收复用，killpg 也不会误伤非同组新进程。
    unsafe {
        libc::killpg(pid as i32, signal);
    }
}

#[cfg(not(unix))]
pub(super) fn signal_group_only(_pid: u32, _signal: i32) {}

/// Windows 没有进程组：用 `taskkill /T` 把这个进程连同它派生的所有进程一起结束（不分信号，一律强制）。
#[cfg(windows)]
pub(super) fn signal_group(pid: u32, _signal: i32) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .creation_flags(crate::shell_env::CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(any(unix, windows)))]
pub(super) fn signal_group(_pid: u32, _signal: i32) {}

/// 进程还活着吗（只用来在退出时决定要不要补一刀）。
#[cfg(unix)]
pub(super) fn alive(pid: u32) -> bool {
    // SAFETY: 信号 0 只检查进程号存不存在，不会发出任何信号。
    if unsafe { libc::kill(pid as i32, 0) != 0 } {
        return false;
    }
    // Linux 容器内若 PID 1 未回收孤儿僵尸子进程，kill(pid, 0) 仍会返回 0；Z/X 状态进程已死亡。
    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status"))
        && let Some(state) = status.lines().find_map(|line| line.strip_prefix("State:"))
    {
        let code = state.trim().chars().next();
        if matches!(code, Some('Z' | 'X')) {
            return false;
        }
    }
    true
}

/// Windows：打开进程对象，等 0 毫秒。进程对象在进程结束的那一刻变成有信号，还超时就是还在跑；
/// 打不开（进程号已经没有了）就当它不在。
#[cfg(windows)]
pub(super) fn alive(pid: u32) -> bool {
    use std::ffi::c_void;

    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_TIMEOUT: u32 = 258;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    // SAFETY: 三个都是 kernel32 里的标准函数，签名和 Win32 文档一致；句柄只在这里打开、用完立刻关掉，
    // 打不开（返回空指针）就不会再碰它。
    unsafe {
        let handle = OpenProcess(SYNCHRONIZE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let running = WaitForSingleObject(handle, 0) == WAIT_TIMEOUT;
        CloseHandle(handle);
        running
    }
}

#[cfg(not(any(unix, windows)))]
pub(super) fn alive(_pid: u32) -> bool {
    false
}

/// 把用户填的程序名找成一个具体的文件：带路径的直接用（支持 `~`），否则在给服务的环境里的 PATH 里找。
/// 图形程序拿到的 PATH 很短，所以不能让系统去找；Windows 上还要试 `PATHEXT` 里的后缀（`npx` 其实是 `npx.cmd`）。
pub(super) fn resolve_program(command: &str, env: &[(String, String)]) -> Result<PathBuf, McpError> {
    let command = command.trim();
    if command.contains('/') || cfg!(windows) && command.contains('\\') || command.starts_with('~') {
        let path = crate::tools::expand_tilde(command);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(McpError::Transport(::djg_l10n::t!("找不到程序 {path}。"; path: path.display())))
        };
    }
    let lookup =
        |name: &str| env.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.clone());
    let search = lookup("PATH").unwrap_or_default();
    let suffixes: Vec<String> = if cfg!(windows) {
        let mut list: Vec<String> = lookup("PATHEXT")
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string())
            .split(';')
            .filter(|ext| !ext.is_empty())
            .map(str::to_lowercase)
            .collect();
        list.insert(0, String::new());
        list
    } else {
        vec![String::new()]
    };
    for dir in std::env::split_paths(&search) {
        for suffix in &suffixes {
            let candidate = dir.join(format!("{command}{suffix}"));
            if is_program(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(McpError::Transport(::djg_l10n::t!(
        "在 PATH 里找不到程序「{command}」。请先安装它，或者填写它的完整路径。"; command: command
    )))
}

#[cfg(unix)]
fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_program(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lines_of(input: &[u8], cap: usize) -> Vec<String> {
        let mut reader = BufReader::with_capacity(8, input);
        let mut line = Vec::new();
        let mut out = Vec::new();
        loop {
            match read_line_capped(&mut reader, &mut line, cap).await.unwrap() {
                Line::Eof => return out,
                Line::Data => out.push(String::from_utf8_lossy(&line).into_owned()),
                Line::TooLong => out.push("<too long>".to_string()),
            }
        }
    }

    #[tokio::test]
    async fn 按行读_超长的行丢掉_后面的行照常() {
        assert_eq!(lines_of(b"one\ntwo\n", 100).await, ["one", "two"]);
        assert_eq!(lines_of(b"one\ntwo", 100).await, ["one", "two"], "the last line may lack a newline");
        assert_eq!(lines_of(b"\n\nx\n", 100).await, ["", "", "x"]);
        // 缓冲区只有 8 字节：一行要分好几次读
        assert_eq!(
            lines_of(b"a-line-much-longer-than-the-buffer\nok\n", 100).await,
            ["a-line-much-longer-than-the-buffer", "ok"]
        );
        assert_eq!(lines_of(b"short\n0123456789\nafter\n", 5).await, ["short", "<too long>", "after"]);
        assert_eq!(lines_of(b"0123456789", 5).await, ["<too long>"], "an unterminated oversized line is dropped too");
        assert_eq!(lines_of(b"", 5).await, Vec::<String>::new());
    }

    #[test]
    fn 找程序_带路径的直接用_没有的报清楚() {
        let dir = std::env::temp_dir().join(format!("djg-mcp-prog-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join(if cfg!(windows) { "tool.exe" } else { "tool" });
        std::fs::write(&tool, "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let env = vec![("PATH".to_string(), dir.display().to_string())];
        // 绝对路径
        assert_eq!(resolve_program(&tool.display().to_string(), &[]).unwrap(), tool);
        // 在 PATH 里找（Windows 上不带后缀也找得到）
        assert_eq!(resolve_program("tool", &env).unwrap(), tool);
        // 找不到
        let missing = resolve_program("no-such-tool", &env).unwrap_err().to_string();
        assert!(missing.contains("no-such-tool"), "{missing}");
        let missing = resolve_program(&dir.join("gone").display().to_string(), &env).unwrap_err().to_string();
        assert!(missing.contains("gone"), "{missing}");
        // PATH 里没有这个目录就不会去别处找
        assert!(resolve_program("tool", &[("PATH".to_string(), String::new())]).is_err());
        #[cfg(unix)]
        {
            // 存在但没有执行权限的不算
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(resolve_program("tool", &env).is_err());
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
