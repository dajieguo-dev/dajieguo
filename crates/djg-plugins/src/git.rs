//! 调系统的 `git`：找可执行文件、非交互地跑一条命令（带超时、限输出），以及读工作区状态。
//!
//! 桌面应用的 Git 面板、独立工作目录（`worktree`）共用这一层。全是阻塞调用，只能放在后台线程里跑；
//! 一律非交互（不弹编辑器、不问密码），带超时。
//! 读状态时加 `--no-optional-locks`：我们自己轮询状态，不能反过来抢用户命令行里 git 要用的锁。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::shell_env;
use crate::workbench::canonical;

/// 读状态、历史、Diff 这类本地命令最多等多久。
pub const LOCAL_TIMEOUT: Duration = Duration::from_secs(60);
/// 拉取、推送、抓取要联网，多给些时间。
pub const NET_TIMEOUT: Duration = Duration::from_secs(180);
/// 一条命令的输出最多留这么多字节，超出的丢掉。
pub const MAX_OUTPUT: usize = 24 * 1024 * 1024;

// ---- git 可执行文件 ----------------------------------------------------------------------------

/// 找到要用的 `git`：先看登录 shell 的 PATH（Homebrew 等），都没有才用系统自带的。
/// macOS 上 `/usr/bin/git` 只是个壳，没装开发者工具时一运行就会弹出安装窗口，所以先问一声 `xcode-select`。
/// Windows 上 PATH 里没有时，再看 Git for Windows 的默认安装位置。
fn program() -> Option<&'static Path> {
    static GIT: OnceLock<Option<PathBuf>> = OnceLock::new();
    GIT.get_or_init(|| {
        let name = if cfg!(windows) { "git.exe" } else { "git" };
        let path = shell_env::get("PATH").unwrap_or_default();
        for dir in std::env::split_paths(&path).filter(|d| !d.as_os_str().is_empty()) {
            let candidate = dir.join(name);
            if !candidate.is_file() {
                continue;
            }
            if candidate == Path::new("/usr/bin/git") && !developer_tools_installed() {
                continue;
            }
            return Some(candidate);
        }
        if cfg!(windows) {
            let program_dirs = ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"]
                .into_iter()
                .filter_map(std::env::var_os)
                .map(|dir| PathBuf::from(dir).join("Git"));
            let user_dir = std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("Programs").join("Git"));
            return program_dirs
                .chain(user_dir)
                .map(|dir| dir.join("cmd").join(name))
                .find(|candidate| candidate.is_file());
        }
        None
    })
    .as_deref()
}

/// 没找到 git 时怎么装，按系统给建议。
fn install_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!("没有找到 git：请先安装（比如 `xcode-select --install` 或 Homebrew）")
    } else if cfg!(windows) {
        ::djg_l10n::t!("没有找到 git：请先安装 Git for Windows（https://git-scm.com/download/win）")
    } else {
        ::djg_l10n::t!("没有找到 git：请先用系统的包管理器安装（比如 `apt install git` 或 `dnf install git`）")
    }
}

#[cfg(target_os = "macos")]
fn developer_tools_installed() -> bool {
    Command::new("/usr/bin/xcode-select")
        .arg("-p")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(not(target_os = "macos"))]
fn developer_tools_installed() -> bool {
    true
}

pub fn available() -> bool {
    program().is_some()
}

/// 面板上「没有找到 git」时的说明。
pub fn missing_hint() -> &'static str {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!(
            "请先安装 Git（比如在终端运行 xcode-select --install，或用 Homebrew 安装），然后重新打开这个页面。"
        )
    } else if cfg!(windows) {
        ::djg_l10n::t!("请先安装 Git for Windows（https://git-scm.com/download/win），然后重新打开这个页面。")
    } else {
        ::djg_l10n::t!("请先用系统的包管理器安装 Git（比如 apt install git），然后重新打开这个页面。")
    }
}

pub struct Run {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// 在 `dir` 里跑一条 git 命令，等它结束（超时就杀掉）。
pub fn run_in(dir: &Path, args: &[&str], timeout: Duration, network: bool) -> Result<Run, String> {
    let git = program().ok_or(install_hint())?;
    let mut command = Command::new(git);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 应用没有控制台：不加这个标志，每条 git 命令都会闪出一个黑色的控制台窗口
        command.creation_flags(shell_env::CREATE_NO_WINDOW);
    }
    command
        .current_dir(dir)
        .args(["-c", "core.quotepath=off", "--no-optional-locks"])
        .args(args)
        .envs(shell_env::command_env())
        // 合并提交、拉取时不要弹编辑器
        .env("GIT_EDITOR", "true")
        .env("GIT_MERGE_AUTOEDIT", "no")
        // 不要在终端里问用户名口令（这里没有终端，问了也只会卡住）
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if network && std::env::var_os("GIT_SSH_COMMAND").is_none() && shell_env::get("GIT_SSH_COMMAND").is_none() {
        // 连 SSH 也不要停下来问口令
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes -o ConnectTimeout=20");
    }
    let mut child = command.spawn().map_err(|e| ::djg_l10n::t!("无法运行 git：{e}"; e: e))?;
    let pid = child.id();
    let kill_group = |pid: u32| {
        #[cfg(unix)]
        if pid > 0 && pid <= i32::MAX as u32 {
            // SAFETY: pid 是本函数以 process_group(0) 创建的子进程组长，killpg 清理整个进程组（含 ssh/hook）。
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        let _ = pid;
    };
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                // 读光但只留前面一段：对方写满管道会卡住，可一个巨大的 Diff 也不该把内存吃光
                let mut chunk = [0u8; 64 * 1024];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            if buf.len() < MAX_OUTPUT {
                                buf.extend_from_slice(&chunk[..n]);
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(_) => break,
                    }
                }
            }
            let _ = tx.send(buf);
        });
        rx
    };
    let out = drain(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = drain(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code().unwrap_or(-1),
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(::djg_l10n::t!("git {} 超时，已中止", args.first().copied().unwrap_or("")));
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(e) => {
                kill_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(::djg_l10n::t!("等待 git 失败：{e}"; e: e));
            }
        }
    };
    // 限时收集管道输出：若后台 git hook/gc 继承了管道写端，避免无限期阻塞甚至锁死 git::exclusive。
    let recv = |rx: std::sync::mpsc::Receiver<Vec<u8>>| -> String {
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
            Err(_) => {
                kill_group(pid);
                String::from_utf8_lossy(&rx.recv_timeout(Duration::from_millis(200)).unwrap_or_default()).to_string()
            }
        }
    };
    Ok(Run { code, stdout: recv(out), stderr: recv(err) })
}

/// 会改仓库的命令一个一个来：连点几下「暂存」不能让两个 git 同时抢 `index.lock`。
pub fn exclusive<T>(f: impl FnOnce() -> T) -> T {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// 跑一条命令，成功返回标准输出；失败返回 git 自己的报错（去掉首尾空白）。
pub fn run(dir: &Path, args: &[&str]) -> Result<String, String> {
    let r = run_in(dir, args, LOCAL_TIMEOUT, false)?;
    if r.code == 0 { Ok(r.stdout) } else { Err(failure(&r)) }
}

pub fn run_net(dir: &Path, args: &[&str]) -> Result<String, String> {
    let r = run_in(dir, args, NET_TIMEOUT, true)?;
    if r.code == 0 { Ok(format!("{}{}", r.stdout, r.stderr)) } else { Err(failure(&r)) }
}

pub fn failure(r: &Run) -> String {
    let text = if r.stderr.trim().is_empty() { r.stdout.trim() } else { r.stderr.trim() };
    if text.is_empty() { ::djg_l10n::t!("git 退出码 {}", r.code) } else { text.to_string() }
}

// ---- 状态 --------------------------------------------------------------------------------------

/// 一个有改动的文件。`index` 是暂存区一侧的状态、`worktree` 是工作区一侧的状态，
/// 取值沿用 git 的字母：`M` 修改、`A` 新增、`D` 删除、`R` 重命名、`C` 复制、`T` 类型变化、
/// `?` 还没被跟踪、`U` 冲突、`.` 没有变化。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    /// 相对仓库根的路径。
    pub path: String,
    /// 重命名、复制前的路径。
    pub from: Option<String>,
    pub index: char,
    pub worktree: char,
}

impl Change {
    pub fn conflicted(&self) -> bool {
        self.index == 'U'
            || self.worktree == 'U'
            || (self.index == 'A' && self.worktree == 'A')
            || (self.index == 'D' && self.worktree == 'D')
    }

    pub fn untracked(&self) -> bool {
        self.index == '?'
    }

    /// 暂存区里有它的改动。
    pub fn staged(&self) -> bool {
        !self.conflicted() && !self.untracked() && self.index != '.'
    }

    /// 工作区里有它还没暂存的改动（含还没被跟踪的新文件）。
    pub fn unstaged(&self) -> bool {
        !self.conflicted() && (self.untracked() || self.worktree != '.')
    }

    /// 一个字母概括：文件树和列表右边的角标。
    pub fn badge(&self) -> char {
        if self.conflicted() {
            '!'
        } else if self.untracked() {
            'U'
        } else if self.worktree != '.' {
            self.worktree
        } else {
            self.index
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Status {
    /// 仓库根（绝对路径，按调用者给的路径写）。
    pub toplevel: PathBuf,
    /// `.git` 目录（绝对路径）；工作树、子模块里它不在仓库根下面。
    pub git_dir: PathBuf,
    /// 当前分支；游离 HEAD 时为空。
    pub branch: Option<String>,
    /// 当前提交的短哈希；还没有提交时为空。
    pub head: String,
    pub upstream: Option<String>,
    pub ahead: u32,
    pub behind: u32,
    pub changes: Vec<Change>,
    /// 被 `.gitignore` 忽略的路径（绝对路径；目录整个被忽略时就是那个目录）。
    pub ignored: Vec<PathBuf>,
}

impl Status {
    pub fn has_commits(&self) -> bool {
        !self.head.is_empty()
    }

    /// 正在合并（拉取时遇到冲突、`git merge` 中途停下）。
    pub fn merging(&self) -> bool {
        self.git_dir.join("MERGE_HEAD").exists()
    }

    pub fn change(&self, rel: &str) -> Option<&Change> {
        self.changes.iter().find(|c| c.path == rel)
    }

    pub fn staged(&self) -> impl Iterator<Item = &Change> {
        self.changes.iter().filter(|c| c.staged())
    }

    pub fn unstaged(&self) -> impl Iterator<Item = &Change> {
        self.changes.iter().filter(|c| c.unstaged())
    }

    pub fn conflicts(&self) -> impl Iterator<Item = &Change> {
        self.changes.iter().filter(|c| c.conflicted())
    }
}

/// `dir` 所在的仓库状态；不在仓库里返回 `Ok(None)`。
///
/// 状态里的路径都写成「调用者眼里的路径」：`dir` 经过符号链接（macOS 的 `/tmp` 其实是 `/private/tmp`）时，
/// git 报出来的是真实路径，不换回来的话，和文件树、标签里的路径就对不上了。
pub fn status(dir: &Path) -> Result<Option<Status>, String> {
    let probe = run_in(dir, &["rev-parse", "--show-toplevel", "--absolute-git-dir"], LOCAL_TIMEOUT, false)?;
    if probe.code != 0 {
        // 不是仓库（或者目录没了）：不算错误
        return Ok(None);
    }
    let mut lines = probe.stdout.lines();
    let (Some(real_top), Some(real_git)) = (lines.next(), lines.next()) else { return Ok(None) };
    let (real_top, real_git) = (PathBuf::from(real_top), PathBuf::from(real_git));
    // 两边都过一遍 `canonical`：Windows 上 `canonicalize` 给的是 `\\?\C:\…`，git 给的是 `C:/…`
    // （短文件名 `RUNNER~1` 也会被 git 展开成长名），直接比永远对不上
    let real_dir = canonical(dir);
    let top = match real_dir.strip_prefix(canonical(&real_top)) {
        Ok(rel) => {
            let mut top = dir.to_path_buf();
            for _ in rel.components() {
                top.pop();
            }
            top
        }
        Err(_) => real_top.clone(),
    };
    let git_dir = match real_git.strip_prefix(&real_top) {
        Ok(rest) => top.join(rest),
        Err(_) => real_git,
    };
    // 被忽略的目录整个收成一项（target/、node_modules/），未跟踪的新文件逐个列出
    let out = run(dir, &["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=all", "--ignored=matching"])?;
    Ok(Some(parse_status(&out, top, git_dir)))
}

fn parse_status(out: &str, toplevel: PathBuf, git_dir: PathBuf) -> Status {
    let mut status = Status { toplevel: toplevel.clone(), git_dir, ..Status::default() };
    let mut tokens = out.split('\0').filter(|t| !t.is_empty());
    while let Some(token) = tokens.next() {
        if let Some(header) = token.strip_prefix("# ") {
            let (key, value) = header.split_once(' ').unwrap_or((header, ""));
            match key {
                "branch.oid" => {
                    status.head = if value == "(initial)" { String::new() } else { value.chars().take(7).collect() }
                }
                "branch.head" => status.branch = (value != "(detached)").then(|| value.to_string()),
                "branch.upstream" => status.upstream = Some(value.to_string()),
                "branch.ab" => {
                    let mut it = value.split(' ');
                    status.ahead = it.next().and_then(|s| s.trim_start_matches('+').parse().ok()).unwrap_or(0);
                    status.behind = it.next().and_then(|s| s.trim_start_matches('-').parse().ok()).unwrap_or(0);
                }
                _ => {}
            }
            continue;
        }
        let kind = token.as_bytes().first().copied();
        let xy = |field: &str| {
            let mut chars = field.chars();
            (chars.next().unwrap_or('.'), chars.next().unwrap_or('.'))
        };
        match kind {
            Some(b'1') => {
                let f: Vec<&str> = token.splitn(9, ' ').collect();
                if f.len() == 9 {
                    let (index, worktree) = xy(f[1]);
                    status.changes.push(Change { path: f[8].to_string(), from: None, index, worktree });
                }
            }
            Some(b'2') => {
                // 重命名、复制：原路径是紧跟着的下一段
                let f: Vec<&str> = token.splitn(10, ' ').collect();
                let from = tokens.next().map(str::to_string);
                if f.len() == 10 {
                    let (index, worktree) = xy(f[1]);
                    status.changes.push(Change { path: f[9].to_string(), from, index, worktree });
                }
            }
            Some(b'u') => {
                let f: Vec<&str> = token.splitn(11, ' ').collect();
                if f.len() == 11 {
                    status.changes.push(Change { path: f[10].to_string(), from: None, index: 'U', worktree: 'U' });
                }
            }
            Some(b'?') => {
                if let Some(path) = token.strip_prefix("? ") {
                    status.changes.push(Change { path: path.to_string(), from: None, index: '?', worktree: '?' });
                }
            }
            Some(b'!') => {
                if let Some(path) = token.strip_prefix("! ") {
                    status.ignored.push(toplevel.join(path.trim_end_matches('/')));
                }
            }
            _ => {}
        }
    }
    status.changes.sort_by_key(|c| c.path.to_lowercase());
    status
}
