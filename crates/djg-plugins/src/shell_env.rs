//! 登录 shell 环境解析。
//!
//! 从 Finder/Dock 启动的 GUI 应用拿不到用户在 `.zshrc`/`.zprofile` 里配置的 PATH 与环境变量
//! （Homebrew、nvm、cargo……）。启动时跑一次 `$SHELL -ilc env`，缓存结果，
//! 之后所有子进程、API Key 的环境变量查找都用它。
//!
//! Windows 没有登录 shell 这回事：直接用进程自己的环境；命令交给 Git Bash 执行（没装就退回 PowerShell）。

use std::collections::HashMap;
use std::sync::OnceLock;

static ENV: OnceLock<HashMap<String, String>> = OnceLock::new();

#[cfg(not(windows))]
const BEGIN: &str = "__DJG_ENV_BEGIN__";
#[cfg(not(windows))]
const END: &str = "__DJG_ENV_END__";

/// Windows：创建进程时不要弹出控制台窗口（应用自己没有控制台，不加它每个子进程都会闪一个黑窗口）。
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 后台预热，避免第一次执行命令时卡住。
pub fn prewarm() {
    std::thread::spawn(|| {
        let _ = env();
    });
}

/// 完整环境（首次调用会阻塞到解析完成，最多约 6 秒）。
pub fn env() -> &'static HashMap<String, String> {
    ENV.get_or_init(resolve)
}

pub fn get(name: &str) -> Option<String> {
    let map = env();
    // Windows 的变量名不分大小写，系统里存的常常是 `Path` 而不是 `PATH`
    let found = map.get(name).or_else(|| {
        if cfg!(windows) {
            map.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value)
        } else {
            None
        }
    });
    found.cloned().filter(|v| !v.is_empty())
}

/// 能不能让用户在设置里放行给 Agent 命令的变量：会改变 shell / 动态库加载行为的不行。
pub fn can_share_with_agent(name: &str) -> bool {
    !matches!(name, "ENV" | "BASH_ENV" | "ZDOTDIR" | "SHELLOPTS")
        && !name.starts_with("DYLD_")
        && !name.starts_with("LD_")
}

/// Agent 的命令默认继承的变量：语言、工具链的安装位置、代理、证书路径这类配置，不含密钥。
/// 缺了它们，rustup / pnpm / Homebrew / 要走代理的 git 与包管理器会在命令里直接失败。
/// 其余变量（API Key、令牌……）要用户在设置里按工作区逐个放行。
const INHERITED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TMPDIR",
    "LANG",
    "LANGUAGE",
    "TZ",
    "PAGER",
    "GIT_PAGER",
    "GIT_TERMINAL_PROMPT",
    "NO_COLOR",
    "TERM",
    // 工具链的安装位置
    "CARGO_HOME",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "GOPATH",
    "GOROOT",
    "GOBIN",
    "JAVA_HOME",
    "ANDROID_HOME",
    "ANDROID_SDK_ROOT",
    "PNPM_HOME",
    "BUN_INSTALL",
    "NVM_DIR",
    "VOLTA_HOME",
    "FNM_DIR",
    "FNM_MULTISHELL_PATH",
    "PYENV_ROOT",
    "HOMEBREW_PREFIX",
    "HOMEBREW_CELLAR",
    "HOMEBREW_REPOSITORY",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    // 代理与证书
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
];

/// Windows 上命令也要继承的系统变量：缺了 SystemRoot 之类，很多程序（Python、网络库）会直接失败。
const WINDOWS_ENV: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "USERNAME",
    "USERDOMAIN",
    "COMPUTERNAME",
    "APPDATA",
    "LOCALAPPDATA",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "CommonProgramW6432",
    "TEMP",
    "TMP",
    "HOMEDRIVE",
    "HOMEPATH",
    "PUBLIC",
    "ALLUSERSPROFILE",
    "OS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "NUMBER_OF_PROCESSORS",
    "CHERE_INVOKING",
];

fn inherited(name: &str) -> bool {
    if cfg!(windows) {
        INHERITED_ENV.iter().chain(WINDOWS_ENV).any(|known| known.eq_ignore_ascii_case(name))
    } else {
        INHERITED_ENV.contains(&name)
    }
}

pub fn agent_env(extra: &[String]) -> Vec<(String, String)> {
    command_env()
        .into_iter()
        .filter(|(name, _)| {
            inherited(name)
                || name.starts_with("LC_")
                || can_share_with_agent(name) && extra.iter().any(|allowed| allowed == name)
        })
        .collect()
}

/// 子进程环境：登录 shell 环境 + 适合无 TTY 的非交互设置。
pub fn command_env() -> Vec<(String, String)> {
    let mut map = env().clone();
    for (k, v) in
        [("PAGER", "cat"), ("GIT_PAGER", "cat"), ("GIT_TERMINAL_PROMPT", "0"), ("NO_COLOR", "1"), ("TERM", "dumb")]
    {
        map.insert(k.to_string(), v.to_string());
    }
    if cfg!(windows) {
        // Git Bash 的登录 shell 默认会 cd 到主目录；要留在命令指定的工作目录里
        map.insert("CHERE_INVOKING".to_string(), "1".to_string());
    }
    map.into_iter().collect()
}

/// 运行一条命令用的 shell：程序，以及放在命令本身前面的参数。
pub fn command_shell() -> (String, Vec<String>) {
    let program = user_shell();
    let args: &[&str] = if cfg!(windows) {
        if is_powershell(&program) { &["-NoProfile", "-NonInteractive", "-Command"] } else { &["-lc"] }
    } else if program.ends_with("/zsh") {
        &["-f", "-c"]
    } else {
        &["-c"]
    };
    (program, args.iter().map(|arg| arg.to_string()).collect())
}

/// 命令是不是交给 PowerShell 执行（只有 Windows 上没装 Git Bash 时才会）：给模型的提示要换成 PowerShell 的写法。
pub fn is_powershell(program: &str) -> bool {
    let name = std::path::Path::new(program).file_name().map(|n| n.to_string_lossy().to_ascii_lowercase());
    name.is_some_and(|n| n.starts_with("pwsh") || n.starts_with("powershell"))
}

/// Windows：Git Bash（Git for Windows 自带）。不能用 System32 里的 bash.exe，那是 WSL 的入口，看不到 Windows 的路径。
#[cfg(windows)]
fn git_bash() -> Option<String> {
    use std::path::PathBuf;
    let env_dir = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(custom) = env_dir("DAJIEGUO_SHELL").filter(|p| p.is_file()) {
        return Some(custom.to_string_lossy().to_string());
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for var in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        candidates.extend(env_dir(var).map(|dir| dir.join(r"Git\bin\bash.exe")));
    }
    candidates.extend(env_dir("LOCALAPPDATA").map(|dir| dir.join(r"Programs\Git\bin\bash.exe")));
    // 装在别处的 Git：从 PATH 里的 git.exe 推出安装目录（<安装目录>\cmd\git.exe → <安装目录>\bin\bash.exe）
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            if dir.join("git.exe").is_file()
                && let Some(root) = dir.parent()
            {
                candidates.push(root.join(r"bin\bash.exe"));
            }
        }
    }
    candidates.into_iter().find(|path| path.is_file()).map(|path| path.to_string_lossy().to_string())
}

#[cfg(windows)]
fn powershell() -> String {
    let in_path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).map(|dir| dir.join("pwsh.exe")).find(|candidate| candidate.is_file())
    });
    if let Some(pwsh) = in_path {
        return pwsh.to_string_lossy().to_string();
    }
    let root = std::env::var_os("SystemRoot").map_or_else(|| std::path::PathBuf::from(r"C:\Windows"), Into::into);
    root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe").to_string_lossy().to_string()
}

/// 用户使用的 shell：优先 `$SHELL`（仅接受 bash/zsh），否则 zsh/bash。Windows 上是 Git Bash，没装就是 PowerShell。
#[cfg(windows)]
pub fn user_shell() -> String {
    static SHELL: OnceLock<String> = OnceLock::new();
    SHELL.get_or_init(|| git_bash().unwrap_or_else(powershell)).clone()
}

/// 用户使用的 shell：优先 `$SHELL`（仅接受 bash/zsh），否则 zsh/bash。
#[cfg(not(windows))]
pub fn user_shell() -> String {
    let from_env = std::env::var("SHELL").ok().filter(|s| {
        let name = s.rsplit('/').next().unwrap_or("");
        (name == "zsh" || name == "bash") && std::path::Path::new(s).exists()
    });
    from_env.unwrap_or_else(|| {
        // 没有 zsh、bash 的精简系统（Alpine 之类）退到 sh
        ["/bin/zsh", "/bin/bash", "/usr/bin/bash", "/bin/sh"]
            .into_iter()
            .find(|path| std::path::Path::new(path).exists())
            .unwrap_or("/bin/sh")
            .to_string()
    })
}

#[cfg(windows)]
fn resolve() -> HashMap<String, String> {
    std::env::vars().collect()
}

#[cfg(not(windows))]
fn resolve() -> HashMap<String, String> {
    let mut map: HashMap<String, String> = std::env::vars().collect();
    if let Some(shell_vars) = run_login_shell() {
        for (k, v) in shell_vars {
            map.insert(k, v);
        }
    } else {
        // 解析失败：至少补上常见的 PATH。
        let mut paths: Vec<String> =
            map.get("PATH").map(|p| p.split(':').map(str::to_string).collect()).unwrap_or_default();
        let home = dirs::home_dir();
        let mut extra =
            vec!["/opt/homebrew/bin".to_string(), "/opt/homebrew/sbin".to_string(), "/usr/local/bin".to_string()];
        if let Some(h) = home {
            extra.push(h.join(".cargo/bin").to_string_lossy().to_string());
            extra.push(h.join(".local/bin").to_string_lossy().to_string());
        }
        for e in extra {
            if !paths.contains(&e) {
                paths.push(e);
            }
        }
        map.insert("PATH".to_string(), paths.join(":"));
    }
    for k in ["_", "SHLVL", "PWD", "OLDPWD"] {
        map.remove(k);
    }
    map
}

#[cfg(not(windows))]
fn run_login_shell() -> Option<Vec<(String, String)>> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const MAX_ENV_BYTES: usize = 2 * 1024 * 1024;
    let shell = user_shell();
    let script = format!("echo {BEGIN}; /usr/bin/env -0; echo; echo {END}");
    let mut cmd = Command::new(&shell);
    cmd.args(["-ilc", &script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).process_group(0);
    let mut child = cmd.spawn().ok()?;
    let pid = child.id();
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let end_bytes = END.as_bytes();
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let take = n.min(MAX_ENV_BYTES.saturating_sub(buf.len()));
                    buf.extend_from_slice(&chunk[..take]);
                    if buf.windows(end_bytes.len()).any(|w| w == end_bytes) || buf.len() >= MAX_ENV_BYTES {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = tx.send(buf);
    });

    let kill_group = |pid: u32| {
        if pid > 0 && pid <= i32::MAX as u32 {
            // SAFETY: pid 是本函数通过 process_group(0) 创建的子进程组长，killpg 仅清理该进程组。
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
        }
    };

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut out = None;
    loop {
        if let Ok(buf) = rx.try_recv() {
            out = Some(buf);
            let _ = child.try_wait();
            break;
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(40));
            }
            Err(_) => {
                kill_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = match out {
        Some(buf) => buf,
        None => match rx.recv_timeout(Duration::from_millis(300)) {
            Ok(buf) => buf,
            Err(_) => {
                // shell 已退出但后台子孙进程仍占着 stdout 写端：强杀进程组避免阻塞全局 OnceLock。
                kill_group(pid);
                rx.recv_timeout(Duration::from_millis(200)).ok()?
            }
        },
    };
    let text = String::from_utf8_lossy(&out);
    let start = text.find(BEGIN)? + BEGIN.len();
    let end = text.rfind(END)?;
    if end <= start {
        return None;
    }
    let body = text[start..end].trim_start_matches(['\n', '\r']);
    let vars: Vec<(String, String)> = body
        .split('\0')
        .filter_map(|kv| {
            let kv = kv.trim_matches(['\n', '\r']);
            let (k, v) = kv.split_once('=')?;
            if k.is_empty() || k.contains(char::is_whitespace) {
                return None;
            }
            Some((k.to_string(), v.to_string()))
        })
        .collect();
    if vars.iter().any(|(k, _)| k == "PATH") { Some(vars) } else { None }
}
