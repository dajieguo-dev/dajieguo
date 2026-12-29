//! Dajieguo Computer：电脑操作辅助进程。
//!
//! 它是一个独立的、没有界面的小 App：屏幕录制和辅助功能的授权对话框、系统设置里的开关都属于它自己，
//! 用户授权一次就长期有效（主程序更新不会让授权失效）。主程序通过本机 socket 给它下指令，
//! 它替 Agent 截屏、读取界面结构、点鼠标、敲键盘。

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("{}", ::djg_l10n::t!("dajieguo-computer 只支持 macOS"));
    std::process::exit(1);
}

#[cfg(target_os = "macos")]
mod actions;
#[cfg(target_os = "macos")]
mod apps;
#[cfg(target_os = "macos")]
mod assist;
#[cfg(target_os = "macos")]
mod ax;
#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod display;
#[cfg(target_os = "macos")]
mod input;
#[cfg(target_os = "macos")]
mod peer;
#[cfg(target_os = "macos")]
mod perms;
#[cfg(target_os = "macos")]
mod server;
#[cfg(target_os = "macos")]
mod sys;

#[cfg(target_os = "macos")]
mod app {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;

    use djg_computer::proto::{LOCK_FILE, LOG_FILE};
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

    use crate::{peer, server};

    /// 空闲这么久（秒）没人调用就自己退出，下次要用时主程序会再拉起。
    const IDLE_EXIT_SECS: u64 = 15 * 60;

    static LOG: Mutex<Option<File>> = Mutex::new(None);

    pub fn log(line: &str) {
        if let Ok(mut guard) = LOG.lock()
            && let Some(f) = guard.as_mut()
        {
            let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
            let _ = writeln!(f, "[{ts}] {line}");
        }
    }

    fn init_log(dir: &Path) {
        let path = dir.join(LOG_FILE);
        // 日志只留最近一点：超过 512 KiB 就重新开始
        let big = std::fs::metadata(&path).is_ok_and(|m| m.len() > 512 * 1024);
        let file = OpenOptions::new().create(true).append(!big).write(true).truncate(big).open(&path).ok();
        if let Ok(mut guard) = LOG.lock() {
            *guard = file;
        }
    }

    struct Args {
        dir: Option<PathBuf>,
        parent_pid: Option<i32>,
        status: bool,
        /// 主程序告诉它的界面语言；没带就按系统语言。
        locale: Option<String>,
    }

    fn parse_args() -> Args {
        let mut args = Args { dir: None, parent_pid: None, status: false, locale: None };
        let mut it = std::env::args().skip(1);
        while let Some(a) = it.next() {
            match a.as_str() {
                "--dir" => args.dir = it.next().map(PathBuf::from),
                "--parent-pid" => args.parent_pid = it.next().and_then(|v| v.parse().ok()),
                "--status" => args.status = true,
                "--locale" => args.locale = it.next(),
                _ => {}
            }
        }
        args
    }

    /// 主程序默认的数据目录：`$DAJIEGUO_HOME/computer`，没设就是 `~/.dajieguo/computer`。
    fn default_dir() -> Option<PathBuf> {
        let home = std::env::var_os("DAJIEGUO_HOME")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".dajieguo")))?;
        Some(home.join("computer"))
    }

    /// 同一时刻只留一个辅助进程。重启窗口中旧进程删掉 socket 后可能尚未完全 exit 释放 flock，
    /// 因此短暂重试避免新进程误判冲突自杀。
    fn acquire_lock(dir: &Path) -> Option<File> {
        let file = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(LOCK_FILE)).ok()?;
        let deadline = std::time::Instant::now() + Duration::from_millis(1500);
        loop {
            // SAFETY: fd 有效；flock 只读写内核里的锁状态。
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Some(file);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn watch(dir: PathBuf, parent_pid: Option<i32>) {
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                if let Some(pid) = parent_pid {
                    // SAFETY: 信号 0 只检查进程是否存在。
                    let alive = unsafe { libc::kill(pid, 0) } == 0
                        || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH);
                    if !alive && server::active_conns() == 0 {
                        server::SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
                        // 再次核对连接数：正在接入的连接会自行拒绝并减计数，下一轮再退。
                        if server::active_conns() == 0 {
                            log("主程序已经退出，辅助进程跟着退出");
                            server::cleanup(&dir);
                            std::process::exit(0);
                        }
                    }
                }
                if server::active_conns() == 0 && server::idle_secs() > IDLE_EXIT_SECS {
                    server::SHUTTING_DOWN.store(true, std::sync::atomic::Ordering::SeqCst);
                    if server::active_conns() == 0 {
                        log("长时间没有调用，辅助进程退出");
                        server::cleanup(&dir);
                        std::process::exit(0);
                    }
                    // 在置位瞬间挤进来的连接若还在处理，恢复允许后续接入，本轮不退。
                    server::SHUTTING_DOWN.store(false, std::sync::atomic::Ordering::SeqCst);
                }
            }
        });
    }

    pub fn main() {
        // 它报的错会原样显示给用户，所以和主程序说同一种语言
        djg_l10n::set_index(djg_l10n::detect());
        let args = parse_args();
        if let Some(code) = &args.locale {
            djg_l10n::set(code);
        }
        if args.status {
            let status = server::status();
            println!("{}", serde_json::to_string_pretty(&status).unwrap_or_default());
            return;
        }
        // 系统在授权后「退出并重新打开」它时不带参数：照默认位置找主程序
        let Some(dir) = args.dir.or_else(default_dir) else {
            eprintln!(
                "{}",
                ::djg_l10n::t!(
                    "用法：dajieguo-computer --dir <数据目录> [--parent-pid <主程序 pid>] [--locale <语言>]\n      dajieguo-computer --status"
                )
            );
            std::process::exit(2);
        };
        let _ = std::fs::create_dir_all(&dir);
        init_log(&dir);
        let Some(_lock) = acquire_lock(&dir) else {
            log("已经有另一个辅助进程在运行，本次启动退出");
            return;
        };
        let team = peer::own_team_id();
        let exe = std::env::current_exe().unwrap_or_default();
        log(&format!(
            "启动 pid={} 版本={} 位置={} 团队签名={}",
            std::process::id(),
            env!("CARGO_PKG_VERSION"),
            exe.display(),
            if team.is_some() {
                "有（会校验调用方签名）"
            } else {
                "无（开发构建，不校验调用方）"
            }
        ));
        // 住在别的 App 包里面时，系统会把「屏幕录制」算到最外层的 App 头上，用户给辅助程序打的勾不会生效
        // （主程序会把它复制到包外面再启动，见 djg-computer 的 client.rs）。
        if exe.ancestors().filter(|p| p.extension().is_some_and(|e| e == "app")).count() > 1 {
            log("注意：辅助程序在另一个 App 包里面运行，屏幕录制授权会被系统算在最外层的 App 头上");
        }

        server::touch();
        watch(dir.clone(), args.parent_pid);
        let serve_dir = dir.clone();
        std::thread::spawn(move || {
            if let Err(e) = server::serve(serve_dir, team) {
                log(&format!("服务退出：{e}"));
                std::process::exit(1);
            }
        });

        // 主线程跑 AppKit 事件循环：这样本进程是个正常的图形应用，系统的授权对话框才会把它当作授权对象。
        let mtm = MainThreadMarker::new().expect("must run on the main thread");
        let app = NSApplication::sharedApplication(mtm);
        app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        app.run();
    }
}

#[cfg(target_os = "macos")]
pub(crate) use app::log;

#[cfg(target_os = "macos")]
fn main() {
    app::main();
}
