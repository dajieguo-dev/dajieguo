//! 主程序一侧（macOS）：找到辅助进程、必要时启动它、通过本机 socket 调用它。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Mutex;

use crate::error::HostError;
use crate::proto::{
    ErrorBody, HELPER_APP_NAME, HELPER_EXECUTABLE, Hello, PROTOCOL_VERSION, Permission, Request, Response, RunResult,
    SOCKET_FILE, Status, TOKEN_FILE, code, method,
};

/// 要求的最低系统版本：辅助进程用 ScreenCaptureKit 截屏。
const MIN_MACOS: u32 = 13;

/// 辅助程序的位置与启动方式。
#[derive(Clone, Debug)]
enum Helper {
    /// 随安装包带的 App 包（主程序 `Contents/Helpers` 里）。**不能直接从那里启动**：嵌在别的 App 包里的程序，
    /// 系统会把「屏幕录制」算到最外层的 App 头上（macOS 26 上实测：授权状态查的是「大结果」而不是
    /// 「大结果 Computer」），用户在系统设置里给辅助程序打了勾也不生效，设置页永远显示「未授权」。
    /// 所以启动前先把它复制到主程序包外面的 `installed`，再从那里交给 LaunchServices 启动，授权才记在它自己头上。
    Shipped { source: PathBuf, installed: PathBuf },
    /// 指定位置的 App 包（环境变量 `DAJIEGUO_COMPUTER_HELPER`）：原样交给 LaunchServices 启动。
    Bundle(PathBuf),
    /// 开发时 cargo 直接编出来的可执行文件：作为子进程启动，授权算在启动它的终端头上。
    Binary(PathBuf),
}

/// 辅助程序装在哪里：不能在任何 `.app` 里面（见 [`Helper::Shipped`]），也不能在隐藏目录里
/// （LaunchServices 不认隐藏目录里的 App，系统设置的授权列表里就认不出它，所以不放数据目录 `~/.dajieguo`）。
fn install_root() -> PathBuf {
    let home = std::env::var_os("HOME").filter(|h| !h.is_empty()).map_or_else(std::env::temp_dir, PathBuf::from);
    home.join("Library/Application Support/Dajieguo")
}

fn locate_helper() -> Option<Helper> {
    if let Some(p) = std::env::var_os("DAJIEGUO_COMPUTER_HELPER").map(PathBuf::from).filter(|p| p.exists()) {
        return Some(if p.is_dir() { Helper::Bundle(p) } else { Helper::Binary(p) });
    }
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    // 大结果.app/Contents/MacOS/dajieguo → 大结果.app/Contents/Helpers/大结果 Computer.app
    if let Some(contents) = exe.parent().and_then(Path::parent) {
        let source = contents.join("Helpers").join(HELPER_APP_NAME);
        if source.is_dir() {
            return Some(Helper::Shipped { source, installed: install_root().join(HELPER_APP_NAME) });
        }
    }
    // 开发：和主程序在同一个 target 目录里
    let sibling = exe.parent()?.join(HELPER_EXECUTABLE);
    sibling.is_file().then_some(Helper::Binary(sibling))
}

/// 一个 App 包里决定「是不是同一份」的文件：可执行文件、Info.plist，以及代码签名的资源清单
/// （清单里有其余所有资源的哈希，所以语言文件、图标变了它也会变）。
fn identity_files() -> [String; 3] {
    [
        format!("Contents/MacOS/{HELPER_EXECUTABLE}"),
        "Contents/Info.plist".to_string(),
        "Contents/_CodeSignature/CodeResources".to_string(),
    ]
}

/// `installed` 是不是和 `source` 一模一样。
fn same_bundle(source: &Path, installed: &Path) -> bool {
    let read = |root: &Path, rel: &str| std::fs::read(root.join(rel)).ok();
    let files = identity_files();
    read(source, &files[0]).is_some() && files.iter().all(|f| read(source, f) == read(installed, f))
}

/// 递归复制一个目录树：只带内容和权限位，不带扩展属性（隔离标记之类），符号链接原样保留。
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let meta = std::fs::symlink_metadata(from)?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        std::os::unix::fs::symlink(std::fs::read_link(from)?, to)
    } else if kind.is_dir() {
        std::fs::create_dir(to)?;
        for entry in std::fs::read_dir(from)? {
            let entry = entry?;
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        }
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(meta.mode() & 0o7777))
    } else {
        let mut src = std::fs::File::open(from)?;
        let mut dst = std::fs::OpenOptions::new().write(true).create_new(true).mode(meta.mode() & 0o7777).open(to)?;
        std::io::copy(&mut src, &mut dst)?;
        // 创建时的权限会被 umask 削掉，补回来：可执行文件要有 x 位
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(meta.mode() & 0o7777))
    }
}

/// 把随包带的辅助程序复制到 `installed`；已经是一样的就什么也不做。调用前辅助进程不能在运行
/// （换版本时 `ensure_running` 先请旧的退出）。
#[cfg(test)]
fn install_helper(source: &Path, installed: &Path) -> std::io::Result<()> {
    install_helper_locked(source, installed, None).map(|_| ())
}

fn install_helper_locked(
    source: &Path,
    installed: &Path,
    lock_dir: Option<&Path>,
) -> std::io::Result<Option<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    static INSTALL_SEQ: AtomicU64 = AtomicU64::new(1);

    let parent = installed.parent().ok_or_else(|| std::io::Error::other("no parent directory"))?;
    std::fs::create_dir_all(parent)?;
    // 跨进程安装锁放在用户私有的 computer 数据目录（无则回退按 euid 隔离的临时锁），避免多用户 /tmp 权限冲突，
    // 且由调用方持有到 open_bundle 完成，消除安装与启动之间的窗口期。
    let lock_path = match lock_dir {
        Some(dir) => {
            std::fs::create_dir_all(dir)?;
            dir.join(".install.lock")
        }
        None => {
            // SAFETY: geteuid 无参数、只读当前进程有效用户 ID。
            let uid = unsafe { libc::geteuid() };
            std::env::temp_dir().join(format!("dajieguo-helper-install-{uid}.lock"))
        }
    };
    let lock_file =
        std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).mode(0o600).open(lock_path)?;
    // SAFETY: lock_file 为有效文件描述符，阻塞式 flock 仅操作内核文件锁。
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error());
    }

    // 持锁期间顺手清理上次异常中断遗留的临时目录（含旧格式 .<pid>.new/.old）。
    let prefix = format!(".{HELPER_APP_NAME}.");
    if let Ok(entries) = std::fs::read_dir(parent) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if text.starts_with(&prefix) && (text.ends_with(".new") || text.ends_with(".old")) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    if same_bundle(source, installed) {
        return Ok(Some(lock_file));
    }
    let seq = INSTALL_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!(".{}.{}.{seq}.new", HELPER_APP_NAME, std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let backup = parent.join(format!(".{}.{}.{seq}.old", HELPER_APP_NAME, std::process::id()));
    let _ = std::fs::remove_dir_all(&backup);
    let result = copy_tree(source, &staging).and_then(|()| {
        // 旧的先改名成备份，新的换上去失败就改回来：任何时刻都不会没有可用的副本
        let had_old = match std::fs::rename(installed, &backup) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(e),
        };
        if let Err(e) = std::fs::rename(&staging, installed) {
            if had_old {
                let _ = std::fs::rename(&backup, installed);
            }
            return Err(e);
        }
        let _ = std::fs::remove_dir_all(&backup);
        Ok(())
    });
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_dir_all(&backup);
        // 别的进程抢先装好了同一份，也算成功
        if same_bundle(source, installed) {
            return Ok(Some(lock_file));
        }
    }
    result.map(|()| Some(lock_file))
}

fn os_supported() -> Result<(), HostError> {
    match macos_major() {
        Some(major) if major < MIN_MACOS => Err(HostError::Unsupported(
            ::djg_l10n::t!("电脑操作需要 macOS {MIN_MACOS} 或更高版本"; MIN_MACOS: MIN_MACOS),
        )),
        _ => Ok(()),
    }
}

fn macos_major() -> Option<u32> {
    let mut buf = [0u8; 32];
    let mut len = buf.len();
    // SAFETY: 名字是 NUL 结尾的常量；buf/len 指向有效内存，len 是缓冲区大小。
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.osproductversion".as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    let text = std::str::from_utf8(&buf[..len.min(buf.len())]).ok()?;
    text.trim_matches('\0').split('.').next()?.parse().ok()
}

fn random_hex(bytes: usize) -> Option<String> {
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut buf).ok()?;
    Some(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// 数据目录只有自己能进；令牌文件只有自己能读。
/// 令牌沿用已有的：App 和命令行可能同时开着，各自换一个新令牌会让对方的调用被拒绝。
fn prepare_dir_and_token(dir: &Path) -> Result<String, String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    static TOKEN_SEQ: AtomicU64 = AtomicU64::new(1);

    std::fs::create_dir_all(dir).map_err(|e| ::djg_l10n::t!("无法创建 {}：{e}", dir.display(); e: e))?;
    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));

    // 用跨进程锁串行化 token 初始化，并用临时文件原子 rename，防止多进程互相截断或辅助进程读到半包。
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(dir.join(".token.lock"))
        .map_err(|e| ::djg_l10n::t!("无法写入 {}：{e}", dir.join(".token.lock").display(); e: e))?;
    // SAFETY: lock_file 为有效文件描述符，flock 仅操作内核文件锁。
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(
            ::djg_l10n::t!("无法写入 {}：{e}", dir.join(TOKEN_FILE).display(); e: std::io::Error::last_os_error()),
        );
    }
    let _token_lock = lock_file;

    let path = dir.join(TOKEN_FILE);
    if let (Ok(text), Ok(meta)) = (std::fs::read_to_string(&path), std::fs::metadata(&path)) {
        let token = text.trim();
        let private = meta.mode() & 0o077 == 0;
        if private && token.len() == 32 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(token.to_string());
        }
    }
    let token = random_hex(16).ok_or_else(|| ::djg_l10n::t!("无法生成访问令牌").to_string())?;
    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{TOKEN_FILE}.{}.{seq}.tmp", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut f = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
        f.write_all(token.as_bytes())?;
        f.sync_all()?;
        drop(f);
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        std::fs::rename(&tmp, &path)
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(::djg_l10n::t!("无法写入 {}：{e}", path.display(); e: e));
    }
    Ok(token)
}

/// 电脑操作辅助进程的客户端。同一时刻只让一个调用在动鼠标键盘。
pub struct ComputerHost {
    dir: PathBuf,
    version: String,
    token: std::sync::RwLock<String>,
    init_error: Option<String>,
    helper: Option<Helper>,
    next_id: AtomicU64,
    /// 启动/重启辅助进程时互斥，免得两处同时去拉起。
    start_gate: Mutex<()>,
    /// 动鼠标键盘的调用排队执行。
    run_gate: Mutex<()>,
}

impl ComputerHost {
    /// `dir` 是数据目录里专给它用的子目录；`version` 是主程序版本，辅助进程版本对不上时会被换掉。
    pub fn new(dir: PathBuf, version: &str) -> Self {
        let (token, init_error) = match prepare_dir_and_token(&dir) {
            Ok(t) => (t, None),
            Err(e) => (String::new(), Some(e)),
        };
        Self {
            dir,
            version: version.to_string(),
            token: std::sync::RwLock::new(token),
            init_error,
            helper: locate_helper(),
            next_id: AtomicU64::new(1),
            start_gate: Mutex::new(()),
            run_gate: Mutex::new(()),
        }
    }

    fn current_token(&self) -> String {
        self.token.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn reload_token(&self) -> Option<String> {
        let fresh = prepare_dir_and_token(&self.dir).ok()?;
        let mut guard = self.token.write().unwrap_or_else(|e| e.into_inner());
        if *guard == fresh {
            return None;
        }
        *guard = fresh.clone();
        Some(fresh)
    }

    /// 这台机器上能不能用：macOS 13+，并且找得到辅助程序。
    pub fn availability(&self) -> Result<(), HostError> {
        os_supported()?;
        if let Some(e) = &self.init_error {
            return Err(HostError::Unsupported(e.clone()));
        }
        if self.helper.is_none() {
            return Err(HostError::HelperMissing);
        }
        Ok(())
    }

    /// 辅助程序实际运行的位置（设置页展示用）：安装包里的辅助程序是复制出来运行的，这里给的是复制到的地方。
    pub fn helper_path(&self) -> Option<&Path> {
        match self.helper.as_ref()? {
            Helper::Shipped { installed: p, .. } | Helper::Bundle(p) | Helper::Binary(p) => Some(p),
        }
    }

    /// 辅助程序是不是独立的 App 包（开发时直接跑可执行文件，授权要给终端）。
    pub fn helper_is_bundle(&self) -> bool {
        matches!(self.helper, Some(Helper::Shipped { .. } | Helper::Bundle(_)))
    }

    fn socket(&self) -> PathBuf {
        self.dir.join(SOCKET_FILE)
    }

    async fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, HostError> {
        match self.call_once(method, params.clone(), timeout).await {
            // 磁盘 token 被重建后，长生命周期客户端重读一次磁盘 token 自动恢复。
            Err(HostError::Remote { code, .. }) if code == code::UNAUTHORIZED && self.reload_token().is_some() => {
                self.call_once(method, params, timeout).await
            }
            other => other,
        }
    }

    async fn call_once(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, HostError> {
        let req = Request {
            token: self.current_token(),
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            method: method.to_string(),
            params,
        };
        let mut line = serde_json::to_string(&req).map_err(|e| HostError::Protocol(e.to_string()))?;
        line.push('\n');
        let socket = self.socket();
        let exchange = async {
            let stream = UnixStream::connect(&socket).await.map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused => HostError::NotRunning,
                _ => HostError::Protocol(e.to_string()),
            })?;
            let (read, mut write) = stream.into_split();
            write.write_all(line.as_bytes()).await.map_err(|e| HostError::Protocol(e.to_string()))?;
            let mut reader = BufReader::new(read);
            let mut buf = String::new();
            let n = reader.read_line(&mut buf).await.map_err(|e| HostError::Protocol(e.to_string()))?;
            if n == 0 {
                return Err(HostError::Protocol(::djg_l10n::t!("辅助程序提前断开了连接").to_string()));
            }
            let resp: Response = serde_json::from_str(buf.trim()).map_err(|e| HostError::Protocol(e.to_string()))?;
            if resp.ok {
                Ok(resp.result.unwrap_or(Value::Null))
            } else {
                let ErrorBody { code, message } = resp.error.unwrap_or(ErrorBody {
                    code: code::FAILED.to_string(),
                    message: ::djg_l10n::t!("未知错误").to_string(),
                });
                Err(HostError::Remote { code, message })
            }
        };
        tokio::time::timeout(timeout, exchange)
            .await
            .map_err(|_| HostError::Timeout(::djg_l10n::t!("等待辅助程序响应")))?
    }

    async fn hello(&self) -> Result<Hello, HostError> {
        let v = self.call(method::HELLO, Value::Null, Duration::from_secs(2)).await?;
        serde_json::from_value(v).map_err(|e| HostError::Protocol(e.to_string()))
    }

    /// 经 LaunchServices 启动一个 App 包：这样它是自己的「责任进程」，系统授权才记在它自己头上。
    /// 使用 `-n` 强制启动新实例，避免重启窗口里旧实例尚未在 LaunchServices 注销导致只投递 reopen 而超时 12 秒。
    fn open_bundle(app: &Path, dir: &Path, pid: &str) -> Result<(), HostError> {
        let status = std::process::Command::new("/usr/bin/open")
            .arg("-g")
            .arg("-n")
            .arg("-a")
            .arg(app)
            .args(["--args", "--dir"])
            .arg(dir)
            .args(["--parent-pid", pid])
            // 辅助进程是另一个程序，报错要说哪种语言得由这里告诉它
            .args(["--locale", djg_l10n::code()])
            .status()
            .map_err(|e| HostError::Launch(e.to_string()))?;
        if status.success() {
            Ok(())
        } else {
            Err(HostError::Launch(::djg_l10n::t!("open 退出码 {status}"; status: status)))
        }
    }

    fn launch_helper(helper: &Helper, dir: &Path) -> Result<(), HostError> {
        let pid = std::process::id().to_string();
        match helper {
            Helper::Shipped { source, installed } => {
                // 保持安装锁直到 open_bundle 返回，防止并发升级在 open 前把 installed 目录移走。
                let _install_lock = install_helper_locked(source, installed, Some(dir)).map_err(|e| {
                    // 系统报的原始错误（多半是英文）直接带上，方便用户和我们排查
                    HostError::Launch(::djg_l10n::t!("无法把辅助程序安装到 {}：{}", installed.display(), e))
                })?;
                Self::open_bundle(installed, dir, &pid)
            }
            Helper::Bundle(app) => Self::open_bundle(app, dir, &pid),
            Helper::Binary(exe) => {
                let mut child = std::process::Command::new(exe)
                    .arg("--dir")
                    .arg(dir)
                    .args(["--parent-pid", &pid])
                    .args(["--locale", djg_l10n::code()])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .map_err(|e| HostError::Launch(e.to_string()))?;
                // 后台回收子进程退出状态，避免开发模式下产生僵尸进程
                let _ = std::thread::Builder::new().name("djg-helper-reap".into()).spawn(move || {
                    let _ = child.wait();
                });
                Ok(())
            }
        }
    }

    /// 等辅助进程退出（socket 不再应答）；超时仍未退出返回 `false`。
    async fn wait_gone(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if matches!(self.hello().await, Err(HostError::NotRunning)) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        false
    }

    /// 确保辅助进程在运行并且版本对得上；没运行就启动，是旧版本就换掉。
    async fn ensure_running(&self) -> Result<Hello, HostError> {
        self.availability()?;
        let _gate = self.start_gate.lock().await;
        match self.hello().await {
            Ok(h) if h.protocol == PROTOCOL_VERSION && h.version == self.version => return Ok(h),
            Ok(_) => {
                // 升级之后残留的旧版本：请它退出再起新的；超时仍未退出则放弃强行覆盖安装
                let _ = self.call(method::SHUTDOWN, Value::Null, Duration::from_secs(2)).await;
                if !self.wait_gone().await {
                    return Err(HostError::Timeout(::djg_l10n::t!(
                        "旧版本辅助程序尚未退出，请稍后再试或手动关闭后重试"
                    )));
                }
            }
            Err(HostError::NotRunning) => {}
            Err(e) => return Err(e),
        }
        let helper = self.helper.clone().ok_or(HostError::HelperMissing)?;
        let dir = self.dir.clone();
        // install_helper 递归复制 .app 与 /usr/bin/open 均为同步阻塞操作，卸载到阻塞线程池避免卡住 Tokio worker。
        tokio::task::spawn_blocking(move || Self::launch_helper(&helper, &dir))
            .await
            .map_err(|e| HostError::Launch(e.to_string()))??;
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            match self.hello().await {
                Ok(h) if h.protocol == PROTOCOL_VERSION && h.version == self.version => return Ok(h),
                Ok(_) => {
                    return Err(HostError::Protocol(
                        ::djg_l10n::t!("辅助程序与主程序版本不匹配，请更新辅助程序后重试。").into(),
                    ));
                }
                Err(HostError::NotRunning) => {}
                Err(e) => return Err(e),
            }
            if Instant::now() > deadline {
                return Err(HostError::Timeout(::djg_l10n::t!("等待辅助程序启动")));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    fn parse_status(v: Value) -> Result<Status, HostError> {
        serde_json::from_value(v).map_err(|e| HostError::Protocol(e.to_string()))
    }

    /// 辅助进程的状态（必要时先把它启动起来）。
    pub async fn status(&self) -> Result<Status, HostError> {
        self.ensure_running().await?;
        Self::parse_status(self.call(method::STATUS, Value::Null, Duration::from_secs(5)).await?)
    }

    /// 只看，不启动：辅助进程没在运行时返回 `None`。
    pub async fn peek_status(&self) -> Option<Status> {
        self.availability().ok()?;
        let v = self.call(method::STATUS, Value::Null, Duration::from_secs(3)).await.ok()?;
        Self::parse_status(v).ok()
    }

    /// 让辅助进程向系统申请权限（弹系统授权框），并按需打开「系统设置」里对应的页面。
    pub async fn request_permission(&self, permission: Permission, open_settings: bool) -> Result<Status, HostError> {
        self.ensure_running().await?;
        let params = json!({ "permission": permission, "open_settings": open_settings });
        Self::parse_status(self.call(method::REQUEST_PERMISSION, params, Duration::from_secs(10)).await?)
    }

    /// 执行一个电脑操作。`params` 就是模型给的参数（加上 `want_image`）。
    pub async fn run(&self, params: Value) -> Result<RunResult, HostError> {
        // 先持 run_gate 再 ensure_running（与 restart 锁序一致），消除并发 restart 造成的 NotRunning 窗口。
        let _turn = self.run_gate.lock().await;
        self.ensure_running().await?;
        let v = self.call(method::RUN, params, Duration::from_secs(90)).await?;
        serde_json::from_value(v).map_err(|e| HostError::Protocol(e.to_string()))
    }

    /// 截一张屏存到 `path`（设置页的「测试截屏」）。返回图片的宽、高，以及辅助程序对这张图的说明。
    pub async fn preview_screenshot(&self, path: &Path) -> Result<(u32, u32, String), HostError> {
        use base64::Engine;
        let result =
            self.run(json!({ "action": "screenshot", "want_image": true, "allow_full_screenshot":true })).await?;
        let image =
            result.image.ok_or_else(|| HostError::Protocol(::djg_l10n::t!("辅助程序没有返回截图").to_string()))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(image.data.as_bytes())
            .map_err(|e| HostError::Protocol(e.to_string()))?;
        std::fs::write(path, bytes).map_err(|e| HostError::Protocol(::djg_l10n::t!("无法保存截图：{e}"; e: e)))?;
        Ok((image.width, image.height, result.text))
    }

    /// 重启辅助进程。屏幕录制授权后要重启才会生效。
    pub async fn restart(&self) -> Result<Status, HostError> {
        self.availability()?;
        {
            // 先拿 run_gate 再停辅助进程，避免打断正在进行的鼠标拖拽等原子 GUI 动作。
            let _turn = self.run_gate.lock().await;
            let _gate = self.start_gate.lock().await;
            if self.call(method::SHUTDOWN, Value::Null, Duration::from_secs(2)).await.is_ok() {
                self.wait_gone().await;
            }
        }
        self.status().await
    }

    /// 主程序退出时调用：请辅助进程一起退出。同步、最多等半秒，失败了也无妨（它会自己发现主程序没了）。
    pub fn shutdown_blocking(&self) {
        use std::os::unix::net::UnixStream as StdStream;
        let Ok(mut stream) = StdStream::connect(self.socket()) else { return };
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let req = Request {
            token: self.current_token(),
            id: self.next_id.fetch_add(1, Ordering::Relaxed),
            method: method::SHUTDOWN.to_string(),
            params: Value::Null,
        };
        let Ok(mut line) = serde_json::to_string(&req) else { return };
        line.push('\n');
        if stream.write_all(line.as_bytes()).is_ok() {
            let mut buf = [0u8; 256];
            let _ = stream.read(&mut buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "djg-computer-test-{}-{}-{name}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 造一个最小的辅助程序 App 包：可执行文件、Info.plist、签名资源清单、一个语言文件和一个符号链接。
    fn fake_bundle(root: &Path, version: &str) -> PathBuf {
        let app = root.join(HELPER_APP_NAME);
        let exe = app.join("Contents/MacOS").join(HELPER_EXECUTABLE);
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, format!("binary {version}")).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(app.join("Contents/Info.plist"), format!("<plist>{version}</plist>")).unwrap();
        std::fs::create_dir_all(app.join("Contents/_CodeSignature")).unwrap();
        std::fs::write(app.join("Contents/_CodeSignature/CodeResources"), format!("seal {version}")).unwrap();
        std::fs::create_dir_all(app.join("Contents/Resources/en.lproj")).unwrap();
        std::fs::write(app.join("Contents/Resources/en.lproj/InfoPlist.strings"), "name").unwrap();
        std::os::unix::fs::symlink("Contents/Info.plist", app.join("plist-link")).unwrap();
        app
    }

    #[test]
    fn 安装时原样复制并保留可执行权限() {
        let shipped = temp_dir("shipped");
        let outside = temp_dir("outside");
        let source = fake_bundle(&shipped, "1");
        let installed = outside.join("Support/Dajieguo").join(HELPER_APP_NAME);

        install_helper(&source, &installed).unwrap();

        assert!(same_bundle(&source, &installed));
        let exe = installed.join("Contents/MacOS").join(HELPER_EXECUTABLE);
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "binary 1");
        assert_eq!(std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(
            std::fs::read_to_string(installed.join("Contents/Resources/en.lproj/InfoPlist.strings")).unwrap(),
            "name"
        );
        assert_eq!(std::fs::read_link(installed.join("plist-link")).unwrap(), PathBuf::from("Contents/Info.plist"));
        // 装完不留临时目录
        let leftovers: Vec<_> = std::fs::read_dir(installed.parent().unwrap()).unwrap().flatten().collect();
        assert_eq!(leftovers.len(), 1);
        let _ = std::fs::remove_dir_all(shipped);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn 已经装好的同一份不会重装() {
        let shipped = temp_dir("shipped");
        let outside = temp_dir("outside");
        let source = fake_bundle(&shipped, "1");
        let installed = outside.join(HELPER_APP_NAME);
        install_helper(&source, &installed).unwrap();
        // 在装好的那份里放个记号：重装的话整个目录会被换掉，记号就没了
        std::fs::write(installed.join("marker"), "x").unwrap();

        install_helper(&source, &installed).unwrap();

        assert!(installed.join("marker").exists());
        let _ = std::fs::remove_dir_all(shipped);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn 内容变了就换成新的() {
        let shipped = temp_dir("shipped");
        let outside = temp_dir("outside");
        let installed = outside.join(HELPER_APP_NAME);
        install_helper(&fake_bundle(&shipped, "1"), &installed).unwrap();
        std::fs::write(installed.join("marker"), "x").unwrap();

        // 主程序更新之后，随包带的是新版本
        std::fs::remove_dir_all(&shipped).unwrap();
        let newer = fake_bundle(&shipped, "2");
        assert!(!same_bundle(&newer, &installed));
        install_helper(&newer, &installed).unwrap();

        assert!(same_bundle(&newer, &installed));
        assert_eq!(
            std::fs::read_to_string(installed.join("Contents/MacOS").join(HELPER_EXECUTABLE)).unwrap(),
            "binary 2"
        );
        assert!(!installed.join("marker").exists());
        let _ = std::fs::remove_dir_all(shipped);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn 被改动过的安装副本会被修复() {
        let shipped = temp_dir("shipped");
        let outside = temp_dir("outside");
        let source = fake_bundle(&shipped, "1");
        let installed = outside.join(HELPER_APP_NAME);
        install_helper(&source, &installed).unwrap();
        std::fs::write(installed.join("Contents/MacOS").join(HELPER_EXECUTABLE), "tampered").unwrap();
        assert!(!same_bundle(&source, &installed));

        install_helper(&source, &installed).unwrap();

        assert!(same_bundle(&source, &installed));
        let _ = std::fs::remove_dir_all(shipped);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn 上次中断留下的临时目录不碍事() {
        let shipped = temp_dir("shipped");
        let outside = temp_dir("outside");
        let source = fake_bundle(&shipped, "1");
        let installed = outside.join(HELPER_APP_NAME);
        let stale = outside.join(format!(".{}.{}.new", HELPER_APP_NAME, std::process::id()));
        std::fs::create_dir_all(stale.join("Contents")).unwrap();
        std::fs::write(stale.join("Contents/junk"), "half copied").unwrap();

        install_helper(&source, &installed).unwrap();

        assert!(same_bundle(&source, &installed));
        assert!(!stale.exists());
        let _ = std::fs::remove_dir_all(shipped);
        let _ = std::fs::remove_dir_all(outside);
    }

    #[test]
    fn 没有可执行文件的目录不算一份辅助程序() {
        let empty = temp_dir("empty");
        assert!(!same_bundle(&empty, &empty));
        let _ = std::fs::remove_dir_all(empty);
    }
}

#[cfg(test)]
mod socket_edge_tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "djg-comp-sock-{}-{}-{tag}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dummy_host(dir: &Path, token: String) -> ComputerHost {
        let exe = dir.join("fake-helper");
        std::fs::write(&exe, b"not executed").unwrap();
        ComputerHost {
            dir: dir.to_path_buf(),
            version: "1.0.0".into(),
            token: std::sync::RwLock::new(token),
            init_error: None,
            helper: Some(Helper::Binary(exe)),
            next_id: AtomicU64::new(1),
            start_gate: Mutex::new(()),
            run_gate: Mutex::new(()),
        }
    }

    fn valid_status_json() -> Value {
        json!({
            "protocol": PROTOCOL_VERSION, "version": "1.0.0", "pid": 42, "screen_recording": true,
            "accessibility": false, "os_version": "15.1", "displays": [{"id": 1, "width": 100, "height": 50, "scale": 2.0, "main": true}],
            "frontmost_app": "Finder"
        })
    }

    fn make_minimal_bundle(root: &Path) -> PathBuf {
        let app = root.join(HELPER_APP_NAME);
        for (rel, body) in [
            (format!("Contents/MacOS/{HELPER_EXECUTABLE}"), "bin"),
            ("Contents/Info.plist".into(), "plist"),
            ("Contents/_CodeSignature/CodeResources".into(), "seal"),
        ] {
            let path = app.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, body).unwrap();
        }
        app
    }

    #[test]
    fn 令牌目录权限与并发初始化() {
        let tmp = TestDir::new("token");
        let dir = tmp.path().join("computer");
        let token = prepare_dir_and_token(&dir).unwrap();
        assert_eq!(token.len(), 32);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(dir.join(TOKEN_FILE)).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(prepare_dir_and_token(&dir).unwrap(), token);

        std::fs::write(dir.join(TOKEN_FILE), "bad-token").unwrap();
        let repaired = prepare_dir_and_token(&dir).unwrap();
        assert_eq!(repaired.len(), 32);
        assert_ne!(repaired, token);

        std::fs::write(dir.join(TOKEN_FILE), "a".repeat(32)).unwrap();
        std::fs::set_permissions(dir.join(TOKEN_FILE), std::fs::Permissions::from_mode(0o644)).unwrap();
        let private_token = prepare_dir_and_token(&dir).unwrap();
        assert_ne!(private_token, "a".repeat(32));
        assert_eq!(std::fs::metadata(dir.join(TOKEN_FILE)).unwrap().permissions().mode() & 0o777, 0o600);

        let dir = Arc::new(dir);
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let dir = Arc::clone(&dir);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    prepare_dir_and_token(&dir).unwrap()
                })
            })
            .collect();
        let tokens: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert!(tokens.iter().all(|t| *t == tokens[0]));
        assert_eq!(std::fs::read_to_string(dir.join(TOKEN_FILE)).unwrap(), tokens[0]);

        let leftovers: Vec<_> = std::fs::read_dir(&*dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "临时文件未清理: {leftovers:?}");
    }

    #[test]
    fn 安装锁目录清理中断残留且失败不破坏旧副本() {
        let tmp = TestDir::new("install");
        let source_root = tmp.path().join("src-root");
        let outside = tmp.path().join("outside");
        let source = make_minimal_bundle(&source_root);
        let installed = outside.join(HELPER_APP_NAME);
        install_helper(&source, &installed).unwrap();

        let prefix = format!(".{HELPER_APP_NAME}.");
        for suffix in ["123.new", "124.old"] {
            let stale = outside.join(format!("{prefix}{suffix}"));
            std::fs::create_dir_all(&stale).unwrap();
        }
        let keep = outside.join(format!("{prefix}keep.me"));
        std::fs::create_dir_all(&keep).unwrap();
        let lock_dir = tmp.path().join("locks");

        {
            let _guard = install_helper_locked(&source, &installed, Some(&lock_dir)).unwrap().unwrap();
            assert!(!outside.join(format!(".{prefix}123.new")).exists());
            assert!(!outside.join(format!(".{prefix}124.old")).exists());
            assert!(keep.exists());
        }
        assert!(lock_dir.join(".install.lock").is_file());
        assert_eq!(std::fs::metadata(lock_dir.join(".install.lock")).unwrap().permissions().mode() & 0o777, 0o600);

        let missing_source = tmp.path().join("missing-source.app");
        let err = install_helper_locked(&missing_source, &installed, Some(&lock_dir)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(same_bundle(&source, &installed));
    }

    #[tokio::test]
    async fn 本机调用支持跨包分片响应与中文边界() {
        let tmp = TestDir::new("fragment");
        let token = prepare_dir_and_token(tmp.path()).unwrap();
        let host = dummy_host(tmp.path(), token.clone());
        let listener = tokio::net::UnixListener::bind(host.socket()).unwrap();

        let server = tokio::spawn(async move {
            for round in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                assert_eq!(req.token, token);
                assert_eq!(req.id, round as u64 + 1);
                assert_eq!(req.method, "run");
                assert_eq!(req.params, json!({"n": round}));

                if round == 2 {
                    continue;
                }
                let body =
                    serde_json::to_string(&Response::success(req.id, json!({"text": "中文🙂分片"}))).unwrap() + "\n";
                let bytes = body.as_bytes();
                let cut = bytes.iter().position(|b| *b >= 0x80).unwrap() + 1;
                write.write_all(&bytes[..cut]).await.unwrap();
                write.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(15)).await;
                write.write_all(&bytes[cut..]).await.unwrap();
            }
        });

        for round in 0..2 {
            let out = host.call_once("run", json!({"n": round}), Duration::from_secs(2)).await.unwrap();
            assert_eq!(out, json!({"text": "中文🙂分片"}));
        }
        let eof_err = host.call_once("run", json!({"n": 2}), Duration::from_secs(2)).await.unwrap_err();
        assert!(matches!(eof_err, HostError::Protocol(_)));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn 本机调用错误响应非法_json与超时分支() {
        let tmp = TestDir::new("errors");
        let token = prepare_dir_and_token(tmp.path()).unwrap();
        let host = dummy_host(tmp.path(), token);
        let listener = tokio::net::UnixListener::bind(host.socket()).unwrap();

        let server = tokio::spawn(async move {
            for mode in 0..4 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let req: Request = serde_json::from_str(&line).unwrap();
                match mode {
                    0 => {
                        let resp = Response::failure(req.id, code::BLOCKED, "锁屏中");
                        write.write_all(serde_json::to_string(&resp).unwrap().as_bytes()).await.unwrap();
                        write.write_all(b"\n").await.unwrap();
                    }
                    1 => {
                        write.write_all(b"{\"id\":1,\"ok\":false}\n").await.unwrap();
                    }
                    2 => {
                        write.write_all(b"not-json\n").await.unwrap();
                    }
                    _ => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let _ = write.write_all(b"{\"id\":4,\"ok\":true,\"result\":{}}\n").await;
                    }
                }
            }
        });

        let blocked = host.call_once("x", Value::Null, Duration::from_secs(2)).await.unwrap_err();
        assert_eq!(blocked.code(), Some(code::BLOCKED));
        assert!(matches!(blocked, HostError::Remote { .. }));

        let fallback = host.call_once("x", Value::Null, Duration::from_secs(2)).await.unwrap_err();
        assert_eq!(fallback.code(), Some(code::FAILED));
        assert_eq!(fallback.to_string(), ::djg_l10n::t!("未知错误"));

        let invalid = host.call_once("x", Value::Null, Duration::from_secs(2)).await.unwrap_err();
        assert!(matches!(invalid, HostError::Protocol(_)));

        let timeout = host.call_once("x", Value::Null, Duration::from_millis(40)).await.unwrap_err();
        assert_eq!(timeout.to_string(), ::djg_l10n::t!("{what}超时"; what: ::djg_l10n::t!("等待辅助程序响应")));

        drop(host);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn 磁盘令牌轮换后未授权调用自动重读并重试一次() {
        let tmp = TestDir::new("rotate");
        let old_token = prepare_dir_and_token(tmp.path()).unwrap();
        let host = dummy_host(tmp.path(), old_token.clone());
        let listener = tokio::net::UnixListener::bind(host.socket()).unwrap();
        let token_path = tmp.path().join(TOKEN_FILE);
        let new_token = concat!("0123456789abcdef", "0123456789ABCDEF").to_string();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let first: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(first.token, old_token);

            std::fs::write(&token_path, &new_token).unwrap();
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600)).unwrap();
            let denied = Response::failure(first.id, code::UNAUTHORIZED, "token changed");
            write.write_all(format!("{}\n", serde_json::to_string(&denied).unwrap()).as_bytes()).await.unwrap();
            drop(reader);
            drop(write);

            let (stream2, _) = listener.accept().await.unwrap();
            let (read2, mut write2) = stream2.into_split();
            let mut reader2 = BufReader::new(read2);
            let mut line2 = String::new();
            reader2.read_line(&mut line2).await.unwrap();
            let second: Request = serde_json::from_str(&line2).unwrap();
            assert_eq!(second.method, method::STATUS);
            let ok = Response::success(second.id, json!({"after": "reload"}));
            write2.write_all(format!("{}\n", serde_json::to_string(&ok).unwrap()).as_bytes()).await.unwrap();
            new_token
        });

        let out = host.call(method::STATUS, json!({"check": true}), Duration::from_secs(2)).await.unwrap();
        assert_eq!(out, json!({"after": "reload"}));
        let fresh = server.await.unwrap();
        assert_eq!(host.current_token(), fresh);
    }

    #[tokio::test]
    async fn peek_status只读不启动且容错错误响应() {
        let tmp = TestDir::new("peek");
        let token = prepare_dir_and_token(tmp.path()).unwrap();
        let host = dummy_host(tmp.path(), token);
        assert_eq!(ComputerHost::parse_status(valid_status_json()).unwrap().pid, 42);
        assert!(matches!(ComputerHost::parse_status(json!({"pid": "x"})), Err(HostError::Protocol(_))));

        let listener = tokio::net::UnixListener::bind(host.socket()).unwrap();
        let server = tokio::spawn(async move {
            for mode in 0..3 {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let req: Request = serde_json::from_str(&line).unwrap();
                assert_eq!(req.method, method::STATUS);
                match mode {
                    0 => {
                        let resp = Response::success(req.id, valid_status_json());
                        write
                            .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
                            .await
                            .unwrap();
                    }
                    1 => {
                        let resp = Response::success(req.id, json!({"invalid": true}));
                        write
                            .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
                            .await
                            .unwrap();
                    }
                    _ => {
                        let resp = Response::failure(req.id, code::UNAUTHORIZED, "denied");
                        write
                            .write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes())
                            .await
                            .unwrap();
                    }
                }
            }
        });

        assert_eq!(host.peek_status().await.unwrap().pid, 42);
        assert!(host.peek_status().await.is_none());
        assert!(host.peek_status().await.is_none());
        server.await.unwrap();
        assert!(host.peek_status().await.is_none(), "socket 无人监听时应返回 None 且不拉起进程");
    }

    #[test]
    fn shutdown_blocking发送关闭请求并容忍无监听socket() {
        use std::io::{BufRead, BufReader as StdBufReader, Write as _};
        use std::os::unix::net::UnixListener as StdListener;

        let tmp = TestDir::new("shutdown");
        let token = prepare_dir_and_token(tmp.path()).unwrap();
        let host = dummy_host(tmp.path(), token.clone());
        host.shutdown_blocking();

        let std_listener = StdListener::bind(host.socket()).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = std_listener.accept().unwrap();
            let mut line = String::new();
            StdBufReader::new(&mut stream).read_line(&mut line).unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            assert_eq!(req.token, token);
            assert_eq!(req.method, method::SHUTDOWN);
            assert_eq!(req.params, Value::Null);
            let resp = Response::success(req.id, Value::Null);
            stream.write_all(format!("{}\n", serde_json::to_string(&resp).unwrap()).as_bytes()).unwrap();
        });

        host.shutdown_blocking();
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn 粘包时按换行只解析当前响应行() {
        let tmp = TestDir::new("sticky");
        let token = prepare_dir_and_token(tmp.path()).unwrap();
        let host = dummy_host(tmp.path(), token);
        let listener = tokio::net::UnixListener::bind(host.socket()).unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let req: Request = serde_json::from_str(&line).unwrap();
            let first = serde_json::to_string(&Response::success(req.id, json!({"line": 1}))).unwrap();
            let second = serde_json::to_string(&Response::success(req.id, json!({"line": 2}))).unwrap();
            write.write_all(format!("{first}\n{second}\n").as_bytes()).await.unwrap();
        });

        let out = host.call_once("run", json!({}), Duration::from_secs(2)).await.unwrap();
        assert_eq!(out, json!({"line": 1}));
        server.await.unwrap();
    }
}
