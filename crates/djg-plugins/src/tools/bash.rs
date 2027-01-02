//! bash 工具：在用户的 shell 里运行命令，支持沙箱、超时、取消与后台任务。

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use djg_core::job::{JobKind, JobStatus};
use djg_core::sandbox::{CommandSpec, SandboxPolicy};
use djg_core::tool::limit_text;
use djg_core::{SandboxMode, Tool, ToolContext, ToolDisplay, ToolIntent, ToolKind, ToolOutput};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{expand_tilde, opt_bool, opt_str, opt_u64, req_str};
use crate::config::ConfigStore;
use crate::shell_env;
use crate::workbench::Workbench;

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const HEAD_KEEP: usize = 200_000;
const TAIL_KEEP: usize = 800_000;
const DISPLAY_LIMIT: usize = 20_000;

pub struct BashTool {
    config: Arc<ConfigStore>,
    /// 查这个工作文件夹是不是一个登记过的独立工作目录（要不要多放开原仓库的对象库和引用）。
    workbench: Arc<Workbench>,
}

impl BashTool {
    pub fn new(config: Arc<ConfigStore>, workbench: Arc<Workbench>) -> Self {
        Self { config, workbench }
    }

    /// 构造要运行的命令；必要时用沙箱包起来。返回 (命令, 是否在沙箱内)。
    fn prepare(&self, cx: &ToolContext, command: &str, escalated: bool) -> Result<(CommandSpec, bool), String> {
        let config = self.config.get();
        let workspace = cx.workspace.canonicalize().unwrap_or_else(|_| cx.workspace.clone());
        let extra = if cx.unattended() {
            &[][..]
        } else {
            config.sandbox.workspace_environment.get(&workspace).map_or(&[][..], Vec::as_slice)
        };
        let (program, mut args) = shell_env::command_shell();
        args.push(command.to_string());
        let spec = CommandSpec { program, args, cwd: cx.workspace.clone(), env: shell_env::agent_env(extra) };
        let permission_mode = cx.permission_mode();
        let mode = crate::sandbox::effective_sandbox(permission_mode, cx.sandbox_mode());
        let sandbox = cx.harness.sandbox();
        if cx.unattended() && (escalated || cx.sandbox_mode() == SandboxMode::DangerFullAccess) {
            return Err(::djg_l10n::t!("当前任务不能在沙箱之外运行命令。").into());
        }
        if escalated || mode == SandboxMode::DangerFullAccess {
            if mode == SandboxMode::ReadOnly
                || permission_mode == djg_core::PermissionMode::Auto && mode != SandboxMode::DangerFullAccess
            {
                return Err(::djg_l10n::t!("当前任务不能在沙箱之外运行命令。").into());
            }
            return Ok((spec, false));
        }
        if !sandbox.available() {
            return Err(::djg_l10n::t!("命令沙箱不可用，已阻止执行。").into());
        }
        {
            let mut extra_writable: Vec<_> = config.sandbox.extra_writable.iter().map(|s| expand_tilde(s)).collect();
            let mut extra_protected = Vec::new();
            // 独立工作目录里的 git 要写原仓库的对象库和引用；`hooks`、`config` 照旧只读。
            // 权限来自状态库里的登记，不看目录里的 `.git` 文件说了什么
            if mode == SandboxMode::WorkspaceWrite
                && let Some(record) = self.workbench.worktree_at(&workspace).ok().flatten()
                && let Some(grants) = crate::worktree::sandbox_grants(&record)
            {
                extra_writable.extend(grants.writable);
                extra_protected = grants.protected;
            }
            if !cx.unattended() {
                for root in cx.harness.linked_roots(&cx.session.meta()) {
                    if mode == SandboxMode::WorkspaceWrite {
                        let git = root.join(".git");
                        if git.is_dir() {
                            extra_protected.extend([git.join("hooks"), git.join("config")]);
                        } else if git.is_file() {
                            extra_protected.push(git);
                        }
                        extra_writable.push(root);
                    } else {
                        extra_protected.push(root);
                    }
                }
            }
            let policy = SandboxPolicy {
                mode,
                workspace: cx.workspace.clone(),
                extra_writable,
                extra_protected,
                network: crate::sandbox::sandbox_network(config.sandbox.network_access, cx.network_allowed(), mode),
            };
            Ok((sandbox.wrap(spec, &policy), true))
        }
    }
}

fn first_line(command: &str, max: usize) -> String {
    let line = command.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    let more = command.trim().lines().count() > 1;
    let mut s: String = line.chars().take(max).collect();
    if line.chars().count() > max || more {
        s.push('…');
    }
    s
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> String {
        let sandbox = if cfg!(target_os = "macos") {
            "The command runs inside an OS sandbox by default: it can read the workspace and configured runtime paths and may only write inside the \
workspace and temporary/cache directories. If the sandbox blocks something that is genuinely needed (writing \
elsewhere, special network access, ...), retry with `require_escalated: true` and explain why in `description`; \
depending on the user's permission mode they may be asked to approve."
        } else {
            "The command runs directly on the user's computer (there is no OS sandbox on this system); depending on the \
user's permission mode they may be asked to approve it."
        };
        let dialect = if shell_env::is_powershell(&shell_env::user_shell()) {
            "\n\nOn this system the command is run by PowerShell, so use PowerShell syntax."
        } else {
            ""
        };
        format!(
            "Run a shell command in the working directory and return its combined stdout/stderr and exit code.\n\
\n\
{sandbox}{dialect}\n\
\n\
Prefer dedicated tools over shell commands: use `read` instead of cat/head/tail, `grep` instead of grep/rg, \
`glob` instead of find, `edit`/`write` instead of sed or heredocs. Quote paths that contain spaces. Avoid \
interactive commands (they cannot receive input). Use `run_in_background: true` for long-running or endless \
processes (dev servers, watchers) and poll them with `job_output`. The default timeout is 120 seconds (max 600)."
        )
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "The shell command to run." },
                "description": { "type": "string", "description": "A short (5-12 words) description of what the command does." },
                "timeout_ms": { "type": "integer", "description": "Timeout in milliseconds (default 120000, max 600000)." },
                "run_in_background": { "type": "boolean", "description": "Start the command as a background job and return immediately." },
                "require_escalated": { "type": "boolean", "description": "Run outside the sandbox. May require user approval; explain why in `description`." }
            },
            "required": ["command"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Execute
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        let command = opt_str(args, "command").unwrap_or("");
        let summary = opt_str(args, "description").map(str::to_string).unwrap_or_else(|| first_line(command, 80));
        let mut intent = ToolIntent::new(summary).command(command).detail(command);
        intent.escalated = opt_bool(args, "require_escalated").unwrap_or(false);
        intent
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let command = match req_str(&args, "command") {
            Ok(c) if !c.trim().is_empty() => c.to_string(),
            Ok(_) => return ToolOutput::err(::djg_l10n::t!("command 不能为空")),
            Err(e) => return ToolOutput::err(e),
        };
        let timeout = Duration::from_millis(
            opt_u64(&args, "timeout_ms").unwrap_or(DEFAULT_TIMEOUT_MS).clamp(1_000, MAX_TIMEOUT_MS),
        );
        let escalated = opt_bool(&args, "require_escalated").unwrap_or(false);
        let background = opt_bool(&args, "run_in_background").unwrap_or(false);
        let (spec, sandboxed) = match self.prepare(&cx, &command, escalated) {
            Ok(prepared) => prepared,
            Err(e) => return ToolOutput::err(e),
        };

        if background && cx.unattended() {
            return ToolOutput::err(::djg_l10n::t!("定时任务中的命令需等待执行结束。"));
        }
        if background {
            let label = first_line(&command, 60);
            let id = cx.harness.jobs().spawn(
                &cx.session.id,
                cx.root_run_id,
                &cx.cancel,
                label.clone(),
                JobKind::Command,
                move |h| async move {
                    let sink = h.clone();
                    let res =
                        run_command(spec, Duration::from_secs(24 * 3600), h.cancel.clone(), move |c| sink.append(c))
                            .await;
                    match res {
                        Ok(o) if o.cancelled => JobStatus::Killed,
                        Ok(o) => JobStatus::Completed { exit_code: o.exit_code },
                        Err(e) => JobStatus::Failed(e),
                    }
                },
            );
            let id = match id {
                Ok(id) => id,
                Err(e) => return ToolOutput::err(e),
            };
            return ToolOutput::ok(
                ::djg_l10n::t!("已在后台启动 {id}：{label}\n用 job_output 查看输出（可设置 wait_ms 等待新输出），用 job_kill 终止。"; id: id, label: label))
            .display(ToolDisplay::Job { job_id: id });
        }

        let progress_cx = cx.clone();
        let res = run_command(spec, timeout, cx.cancel.clone(), move |c| progress_cx.progress(c)).await;
        let outcome = match res {
            Ok(o) => o,
            Err(e) => return ToolOutput::err(e),
        };

        let (shown, truncated) = limit_text(&outcome.output, DISPLAY_LIMIT);
        let display =
            ToolDisplay::Command { command: command.clone(), output: shown, exit_code: outcome.exit_code, truncated };

        if outcome.cancelled {
            let body = if outcome.output.trim().is_empty() {
                ::djg_l10n::t!("（无输出）").to_string()
            } else {
                outcome.output
            };
            return ToolOutput::err(::djg_l10n::t!("[已中断] 命令已被终止。已有输出：\n{body}"; body: body))
                .display(display);
        }

        let mut text = outcome.output;
        if outcome.timed_out {
            text.push_str(&::djg_l10n::t!(
                "\n[命令运行超过 {}，仍未结束。如果它本来就是长时间运行的进程，请改用 run_in_background。]",
                ::djg_l10n::units::duration_ms(timeout.as_millis().min(u128::from(u64::MAX)) as u64)
            ));
            return ToolOutput::err(text).display(display);
        }
        if text.trim().is_empty() {
            text = ::djg_l10n::t!("(无输出)").to_string();
        }
        let ok = outcome.exit_code == Some(0);
        if !ok {
            match outcome.exit_code {
                Some(c) => text.push_str(&format!("\n[exit code: {c}]")),
                None => text.push_str(::djg_l10n::t!("\n[进程异常退出]")),
            }
            if sandboxed && looks_sandbox_denied(&text) {
                text.push_str(
                    ::djg_l10n::t!("\n[提示：这可能是被沙箱拦截了。若该操作确实必要，请用 require_escalated: true 重试，并在 description 中说明原因。]"),
                );
            }
        }
        let out = if ok { ToolOutput::ok(text) } else { ToolOutput::err(text) };
        out.display(display)
    }
}

fn looks_sandbox_denied(text: &str) -> bool {
    text.contains("Operation not permitted") || text.contains("Read-only file system")
}

// ---------------------------------------------------------------- 进程执行

pub(crate) struct RunOutcome {
    pub output: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
}

#[derive(Default)]
struct OutputBuf {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    dropped: usize,
}

impl OutputBuf {
    fn push(&mut self, chunk: &[u8]) {
        let mut chunk = chunk;
        if self.head.len() < HEAD_KEEP {
            let n = (HEAD_KEEP - self.head.len()).min(chunk.len());
            self.head.extend_from_slice(&chunk[..n]);
            chunk = &chunk[n..];
        }
        if chunk.is_empty() {
            return;
        }
        // 环形队列丢弃旧数据时只移动游标，不必每次搬移剩下的 80 万字节。
        self.tail.extend(chunk);
        if self.tail.len() > TAIL_KEEP {
            let cut = self.tail.len() - TAIL_KEEP;
            self.tail.drain(..cut);
            self.dropped += cut;
        }
    }

    fn into_text(mut self) -> String {
        let mut s = String::from_utf8_lossy(&self.head).into_owned();
        if self.dropped > 0 {
            s.push_str(&::djg_l10n::t!("\n[... 中间省略 {} 字节 ...]\n", self.dropped));
        }
        s.push_str(&String::from_utf8_lossy(self.tail.make_contiguous()));
        s
    }
}

fn spawn_reader<R: AsyncRead + Unpin + Send + 'static>(mut r: R, tx: mpsc::Sender<Vec<u8>>) {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 8192];
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                res = r.read(&mut buf) => match res {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if tx.send(buf[..n].to_vec()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    });
}

#[cfg(unix)]
fn signal_group(pid: u32, sig: i32) {
    // 子进程是独立进程组的组长（process_group(0)），按组发信号可以连带清理它派生的进程。
    // pid 为 0 或超出 i32 会变成「整个进程组 / 所有进程」，必须拒绝
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: pid 已确认在 1..=i32::MAX，且调用方尚未 wait 回收该子进程，只会作用于这一个进程组 / 进程。
    unsafe {
        if libc::killpg(pid as i32, sig) != 0 {
            libc::kill(pid as i32, sig);
        }
    }
}

/// 仅按进程组发信号，绝不回退 `libc::kill(pid)`：用于 `child.wait()` 回收主进程后清理残留子孙进程，防止 PID 复用误杀。
#[cfg(unix)]
fn signal_group_only(pid: u32, sig: i32) {
    if pid == 0 || pid > i32::MAX as u32 {
        return;
    }
    // SAFETY: 仅向独立进程组发信号，即使原组长 PID 已被回收复用也不会误伤非同组新进程。
    unsafe {
        libc::killpg(pid as i32, sig);
    }
}

/// Windows 没有进程组：异步卸载到阻塞线程池执行 `taskkill /T`，避免阻塞 Tokio worker。
#[cfg(windows)]
fn signal_group(pid: u32, _sig: i32) {
    use std::os::windows::process::CommandExt;
    if pid == 0 {
        return;
    }
    drop(tokio::task::spawn_blocking(move || {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(shell_env::CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }));
}

#[cfg(not(unix))]
fn signal_group_only(_pid: u32, _sig: i32) {}

#[cfg(not(any(unix, windows)))]
fn signal_group(_pid: u32, _sig: i32) {}

#[cfg(unix)]
const SIG_TERM: i32 = libc::SIGTERM;
#[cfg(unix)]
const SIG_KILL: i32 = libc::SIGKILL;
#[cfg(not(unix))]
const SIG_TERM: i32 = 15;
#[cfg(not(unix))]
const SIG_KILL: i32 = 9;

#[cfg(unix)]
fn exit_code_of(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.code().or_else(|| status.signal().map(|s| 128 + s))
}

#[cfg(not(unix))]
fn exit_code_of(status: &std::process::ExitStatus) -> Option<i32> {
    status.code()
}

/// 运行命令直至结束 / 超时 / 取消。`on_chunk` 约每 100ms 收到一批新输出。
pub(crate) async fn run_command(
    spec: CommandSpec,
    timeout: Duration,
    cancel: CancellationToken,
    mut on_chunk: impl FnMut(&str) + Send,
) -> Result<RunOutcome, String> {
    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    // 应用本身没有控制台：不加这个标志，每条命令都会闪出一个黑色的控制台窗口
    #[cfg(windows)]
    cmd.creation_flags(shell_env::CREATE_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|e| ::djg_l10n::t!("无法启动命令（{}，工作目录 {}）：{e}", spec.program, spec.cwd.display(); e: e))?;
    let pid = child.id().unwrap_or(0);

    // 限制管道到消费端之间的积压，消费者忙时让读端等待，不丢弃输出。
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(32);
    if let Some(o) = child.stdout.take() {
        spawn_reader(o, tx.clone());
    }
    if let Some(e) = child.stderr.take() {
        spawn_reader(e, tx.clone());
    }
    drop(tx);

    let mut buf = OutputBuf::default();
    const FLUSH_BYTES: usize = 128 * 1024;
    let mut pending = String::new();
    let mut last_flush = Instant::now();
    let mut readers_open = true;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut hard_kill_at: Option<tokio::time::Instant> = None;

    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let wait = child.wait();
    tokio::pin!(wait);

    let status = loop {
        tokio::select! {
            biased;
            status = &mut wait => break status,
            _ = cancel.cancelled(), if !cancelled && !timed_out => {
                cancelled = true;
                signal_group(pid, SIG_TERM);
                hard_kill_at = Some(tokio::time::Instant::now() + Duration::from_millis(1500));
            }
            _ = &mut deadline, if !cancelled && !timed_out => {
                timed_out = true;
                signal_group(pid, SIG_TERM);
                hard_kill_at = Some(tokio::time::Instant::now() + Duration::from_millis(1500));
            }
            _ = async { tokio::time::sleep_until(hard_kill_at.unwrap()).await }, if hard_kill_at.is_some() => {
                signal_group(pid, SIG_KILL);
                hard_kill_at = None;
            }
            chunk = rx.recv(), if readers_open => {
                match chunk {
                    Some(c) => {
                        buf.push(&c);
                        pending.push_str(&String::from_utf8_lossy(&c));
                        if pending.len() >= FLUSH_BYTES || last_flush.elapsed() >= Duration::from_millis(100) {
                            on_chunk(&std::mem::take(&mut pending));
                            last_flush = Instant::now();
                        }
                    }
                    None => readers_open = false,
                }
            }
            // 输出之后命令安静下来：没凑够一批的那点输出也要及时交出去，不能等下一次有输出
            _ = tokio::time::sleep(Duration::from_millis(100)), if !pending.is_empty() => {
                on_chunk(&std::mem::take(&mut pending));
                last_flush = Instant::now();
            }
        }
    };

    if cancelled || timed_out {
        // 主进程已被 wait() 回收，这里只能按进程组清理残留子孙进程，绝不能回退 kill(pid)。
        signal_group_only(pid, SIG_KILL);
    }

    // 进程已退出：把管道里剩余的输出收完（后台子孙进程可能一直占着管道，所以限时）。
    if readers_open {
        let drain_until = Instant::now() + Duration::from_secs(2);
        while Instant::now() < drain_until {
            match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
                Ok(Some(c)) => {
                    buf.push(&c);
                    pending.push_str(&String::from_utf8_lossy(&c));
                    if pending.len() >= FLUSH_BYTES {
                        on_chunk(&std::mem::take(&mut pending));
                    }
                }
                _ => break,
            }
        }
    }
    if !pending.is_empty() {
        on_chunk(&pending);
    }

    let exit_code = match status {
        Ok(s) => exit_code_of(&s),
        Err(e) => return Err(::djg_l10n::t!("等待命令结束失败：{e}"; e: e)),
    };
    Ok(RunOutcome { output: buf.into_text(), exit_code, timed_out, cancelled })
}

#[test]
fn 大量输出环绕后保留相同的首尾和省略字节数() {
    let bytes: Vec<u8> = (0..3_000_017).map(|n| b'a' + (n % 26) as u8).collect();
    let mut output = OutputBuf::default();
    for chunk in bytes.chunks(8191) {
        output.push(chunk);
    }
    assert_eq!(output.dropped, bytes.len() - HEAD_KEEP - TAIL_KEEP);
    let text = output.into_text();
    assert!(text.as_bytes().starts_with(&bytes[..HEAD_KEEP]));
    assert!(text.as_bytes().ends_with(&bytes[bytes.len() - TAIL_KEEP..]));
}

/// 独立工作目录里的命令能不能提交：沙箱的额外授权来自状态库里的登记。
/// 临时目录整个是可写的，所以仓库建在 `target/` 下面，授权有没有生效才看得出来。
#[cfg(all(test, target_os = "macos"))]
mod worktree_tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use djg_core::{Harness, RuntimeSettings, Tool, ToolContext};
    use serde_json::json;

    use super::BashTool;
    use crate::config::ConfigStore;
    use crate::git::run;
    use crate::paths::AppPaths;
    use crate::sandbox::SeatbeltSandbox;
    use crate::workbench::{Workbench, WorktreeState, canonical};

    struct Rig {
        dir: PathBuf,
        repo: PathBuf,
        paths: AppPaths,
        wb: Arc<Workbench>,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        run(dir, args).unwrap_or_else(|e| panic!("git {args:?}: {e}")).trim().to_string()
    }

    fn rig() -> Option<Rig> {
        if !crate::git::available() {
            return None;
        }
        let base = canonical(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
        let dir = base.join(format!("djg-bash-wt-{}", djg_core::new_id()));
        let repo = dir.join("app");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        for (key, value) in [("user.name", "tester"), ("user.email", "tester@example.com"), ("commit.gpgsign", "false")]
        {
            git(&repo, &["config", key, value]);
        }
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        Some(Rig { paths: AppPaths::at(dir.join("data")), wb: Workbench::in_memory(), dir, repo })
    }

    /// 用真实的 Seatbelt 沙箱和给定的状态库，在 `workspace` 里跑一条命令，返回 (成功与否, 输出)。
    async fn run_bash(rig: &Rig, wb: Arc<Workbench>, workspace: &Path, command: &str) -> Option<(bool, String)> {
        let sandbox = Arc::new(SeatbeltSandbox::detect(rig.dir.join("data")));
        if !djg_core::sandbox::Sandbox::available(sandbox.as_ref()) {
            return None;
        }
        let harness = Harness::builder(tokio::runtime::Handle::current())
            .sandbox(sandbox)
            .workspaces(wb.clone())
            .settings(RuntimeSettings::default)
            .build();
        let session = harness.new_session(workspace.to_owned()).unwrap();
        let cx = ToolContext {
            harness: harness.clone(),
            session,
            workspace: workspace.to_owned(),
            call_id: "test".into(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Arc::default(),
        };
        let config = ConfigStore::open(rig.paths.clone());
        let output = BashTool::new(config, wb).execute(json!({"command": command}), cx).await;
        Some((!output.is_error, output.text))
    }

    #[tokio::test]
    async fn 多目录工作区只开放已关联目录并保护仓库配置和记忆() {
        let Some(rig) = rig() else { return };
        let wb = Workbench::open(&rig.paths);
        let linked = rig.dir.join("linked");
        std::fs::create_dir_all(linked.join(".git")).unwrap();
        let mut ws = wb.workspace(&rig.repo).unwrap();
        ws.add(&linked).unwrap();
        wb.save_workspace(&ws, Some(("", "memo"))).unwrap();
        let Some((ok, output)) = run_bash(&rig, wb.clone(), &rig.repo, "echo yes > ../linked/file").await else {
            return;
        };
        assert!(ok, "{output}");
        let notes = wb.workspace_file(&ws.id).unwrap();
        for cmd in ["echo no > ../linked/.git/config", "echo no > ../outside", "cat ../data/workspaces/*/workspace.md"]
        {
            let (ok, _) = run_bash(&rig, wb.clone(), &rig.repo, cmd).await.unwrap();
            assert!(!ok, "{cmd}");
        }
        assert_eq!(std::fs::read_to_string(notes).unwrap(), "memo");
        let mut ws = wb.workspace(&rig.repo).unwrap();
        ws.enabled = false;
        wb.save_workspace(&ws, None).unwrap();
        let (ok, _) = run_bash(&rig, wb, &rig.repo, "echo no > ../linked/file").await.unwrap();
        assert!(!ok);
        assert_eq!(std::fs::read_to_string(linked.join("file")).unwrap(), "yes\n");
    }

    #[tokio::test]
    async fn 登记过的独立目录里_命令能提交_没登记的目录或登记已作废就不行() {
        let Some(rig) = rig() else { return };
        let rec = crate::worktree::create(&rig.wb, &rig.paths, &rig.repo).unwrap().record;
        let commit = "echo hi > f.txt && git add f.txt && git commit -q -m viabash && git log -1 --format=%s";

        // 登记过、标记和 .git 文件都对得上：能提交
        let Some((done, text)) = run_bash(&rig, rig.wb.clone(), &rec.workspace(), commit).await else { return };
        assert!(done, "{text}");
        assert!(text.contains("viabash"), "{text}");
        assert_eq!(git(&rec.path, &["log", "-1", "--format=%s"]), "viabash");
        assert_eq!(git(&rig.repo, &["rev-parse", "main"]), rec.base_oid, "the original branch was not moved");

        // 公共仓库的 hooks 照样改不了
        let hook = rec.common_dir.join("hooks/pre-commit");
        let (done, _) =
            run_bash(&rig, rig.wb.clone(), &rec.workspace(), &format!("echo x > '{}'", hook.display())).await.unwrap();
        assert!(!done && !hook.exists());
        // 指向管理目录的 `.git` 文件也一样
        let link_before = std::fs::read_to_string(rec.path.join(".git")).unwrap();
        let (done, _) =
            run_bash(&rig, rig.wb.clone(), &rec.workspace(), "echo 'gitdir: /tmp/elsewhere' > .git").await.unwrap();
        assert!(!done);
        assert_eq!(std::fs::read_to_string(rec.path.join(".git")).unwrap(), link_before);

        // 另一个状态库里没有这条登记（等于目录没登记过）：同样的命令提交不了
        let (done, _) =
            run_bash(&rig, Workbench::in_memory(), &rec.workspace(), "echo more >> f.txt && git commit -qam nope")
                .await
                .unwrap();
        assert!(!done, "no registration, no extra write permission");
        assert_eq!(git(&rec.path, &["log", "-1", "--format=%s"]), "viabash");

        // 登记作废（已清理）：也一样
        rig.wb.worktree_set_state(&rec.id, WorktreeState::Removed, None).unwrap();
        let (done, _) =
            run_bash(&rig, rig.wb.clone(), &rec.workspace(), "git commit -qam nope --allow-empty").await.unwrap();
        assert!(!done);
    }

    #[tokio::test]
    async fn 定时任务拒绝无沙箱和脱离沙箱的命令() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let paths = AppPaths::at(dir.join("data"));
        paths.ensure().unwrap();
        let config = ConfigStore::open(paths);
        let tool = BashTool::new(config, Workbench::in_memory());
        let harness = Harness::builder(tokio::runtime::Handle::current()).build();
        let mut task =
            djg_core::schedule::Task::new("test", "pwd", djg_core::schedule::Schedule::Every { minutes: 1 }, 0);
        task.permission_mode = djg_core::PermissionMode::Auto;
        task.sandbox_mode = djg_core::SandboxMode::DangerFullAccess;
        let session = harness.new_scheduled_session(workspace.clone(), &task, "test".into()).unwrap();
        let cx = ToolContext {
            harness: harness.clone(),
            session: session.clone(),
            workspace,
            call_id: "test".into(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Arc::default(),
        };
        let patch = |permission_mode, sandbox_mode| {
            harness
                .update_session(
                    &session.id,
                    djg_core::SessionPatch {
                        permission_mode: Some(permission_mode),
                        sandbox_mode: Some(sandbox_mode),
                        ..Default::default()
                    },
                )
                .unwrap();
        };

        patch(djg_core::PermissionMode::Auto, djg_core::SandboxMode::DangerFullAccess);
        assert!(tool.prepare(&cx, "pwd", false).is_err());

        patch(djg_core::PermissionMode::Plan, djg_core::SandboxMode::DangerFullAccess);
        assert!(tool.prepare(&cx, "pwd", false).is_err());

        patch(djg_core::PermissionMode::Auto, djg_core::SandboxMode::WorkspaceWrite);
        assert!(tool.prepare(&cx, "pwd", true).is_err());

        std::fs::remove_dir_all(dir).unwrap();
    }
}
