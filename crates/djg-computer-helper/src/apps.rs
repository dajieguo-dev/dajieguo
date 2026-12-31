//! 应用：运行中的列表、最前面的是谁、按名字或 Bundle ID 打开。

use std::ffi::c_void;
use std::time::{Duration, Instant};

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication, NSWorkspace};

#[link(name = "System")]
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_sync_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// 在主线程同步执行 AppKit 查询（当前已在主线程时直接执行，避免主队列自死锁）。
pub(crate) fn on_main_sync<R: Send, F: FnOnce() -> R + Send>(f: F) -> R {
    if MainThreadMarker::new().is_some() {
        return objc2::rc::autoreleasepool(|_| f());
    }
    struct Payload<F, R> {
        func: Option<F>,
        out: Option<R>,
    }
    extern "C" fn trampoline<F: FnOnce() -> R, R>(ctx: *mut c_void) {
        // SAFETY: ctx 指向调用方栈上的 Payload，dispatch_sync_f 在返回前仅同步调用一次。
        let payload = unsafe { &mut *ctx.cast::<Payload<F, R>>() };
        if let Some(func) = payload.func.take() {
            payload.out = Some(objc2::rc::autoreleasepool(|_| func()));
        }
    }
    let mut payload = Payload { func: Some(f), out: None };
    // SAFETY: 主队列在辅助进程主线程运行 NSApplication::run()；dispatch_sync_f 同步返回前 payload 始终有效。
    unsafe {
        dispatch_sync_f(
            std::ptr::addr_of!(_dispatch_main_q),
            std::ptr::from_mut(&mut payload).cast(),
            trampoline::<F, R>,
        );
    }
    payload.out.expect("main thread dispatch_sync_f produced no result")
}

#[derive(Clone, Debug)]
pub struct AppInfo {
    pub name: String,
    pub bundle_id: Option<String>,
    pub pid: i32,
    pub active: bool,
    pub hidden: bool,
}

impl AppInfo {
    pub fn label(&self) -> String {
        match &self.bundle_id {
            Some(b) => format!("{} ({b})", self.name),
            None => self.name.clone(),
        }
    }
}

fn info(app: &NSRunningApplication) -> AppInfo {
    AppInfo {
        name: app.localizedName().map(|n| n.to_string()).unwrap_or_default(),
        bundle_id: app.bundleIdentifier().map(|b| b.to_string()),
        pid: app.processIdentifier(),
        active: app.isActive(),
        hidden: app.isHidden(),
    }
}

/// 有 Dock 图标的运行中应用（后台进程不列）。
pub fn running() -> Vec<AppInfo> {
    let me = std::process::id() as i32;
    on_main_sync(move || {
        NSWorkspace::sharedWorkspace()
            .runningApplications()
            .iter()
            .filter(|a| a.activationPolicy() == NSApplicationActivationPolicy::Regular)
            .map(|a| info(&a))
            .filter(|a| a.pid != me)
            .collect()
    })
}

/// 最前面的应用（辅助进程自己不算）。
pub fn frontmost() -> Option<AppInfo> {
    let me = std::process::id() as i32;
    on_main_sync(move || {
        NSWorkspace::sharedWorkspace().frontmostApplication().map(|a| info(&a)).filter(|a| a.pid != me)
    })
}

/// 按 Bundle ID（不区分大小写）、完整名字、名字片段的顺序找运行中的应用。
pub fn find(query: &str) -> Option<AppInfo> {
    find_in(&running(), query)
}

fn find_in(apps: &[AppInfo], query: &str) -> Option<AppInfo> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let lower = q.to_lowercase();
    apps.iter()
        .find(|a| a.bundle_id.as_deref().is_some_and(|b| b.eq_ignore_ascii_case(q)))
        .or_else(|| apps.iter().find(|a| a.name.to_lowercase() == lower))
        .or_else(|| {
            let mut matches = apps.iter().filter(|a| a.name.to_lowercase().contains(&lower));
            let first = matches.next()?;
            matches.next().is_none().then_some(first)
        })
        .cloned()
}

/// 启动（或切到）一个应用，等它到最前面。
pub fn open(query: &str) -> Result<AppInfo, String> {
    let q = query.trim();
    if q.is_empty() {
        return Err(::djg_l10n::t!("缺少应用名").to_string());
    }
    let mut cmd = std::process::Command::new("/usr/bin/open");
    if looks_like_bundle_id(q) {
        cmd.arg("-b").arg(q);
    } else {
        cmd.arg("-a").arg(q);
    }
    let out = cmd.output().map_err(|e| ::djg_l10n::t!("无法运行 open：{e}"; e: e))?;
    if !out.status.success() {
        let why = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(if why.is_empty() {
            ::djg_l10n::t!("找不到或打不开应用「{q}」"; q: q)
        } else {
            ::djg_l10n::t!("打不开应用「{q}」：{why}"; q: q, why: why)
        });
    }
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        if let Some(app) = find(q).filter(|a| a.active) {
            return Ok(app);
        }
        if Instant::now() > deadline {
            return Err(::djg_l10n::t!("应用「{q}」未能在预期时间内切到前台。"; q: q));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn looks_like_bundle_id(q: &str) -> bool {
    q.contains('.') && !q.contains(' ') && !q.ends_with(".app")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str, bundle_id: Option<&str>, pid: i32) -> AppInfo {
        AppInfo { name: name.into(), bundle_id: bundle_id.map(str::to_string), pid, active: false, hidden: false }
    }

    #[test]
    fn label_有无_bundle_id() {
        assert_eq!(app("Safari", Some("com.apple.Safari"), 1).label(), "Safari (com.apple.Safari)");
        assert_eq!(app("Terminal", None, 2).label(), "Terminal");
    }

    #[test]
    fn find_in_匹配优先级与大小写() {
        let apps = vec![
            app("Code Helper", Some("com.example.helper"), 10),
            app("com.example.app", Some("com.other.bundle"), 11),
            app("Code", Some("com.example.app"), 12),
            app("Visual Studio Code", None, 13),
        ];
        // Bundle ID 优先于名字，且不区分大小写
        assert_eq!(find_in(&apps, "COM.EXAMPLE.APP").unwrap().pid, 12);
        // 完整名字不区分大小写优先于片段
        assert_eq!(find_in(&apps, "  code  ").unwrap().pid, 12);
        assert_eq!(find_in(&apps, "helper").unwrap().pid, 10);
        assert_eq!(find_in(&apps, "visual studio").unwrap().pid, 13);
        assert!(find_in(&apps, "cod").is_none());
        assert!(find_in(&apps, "").is_none());
        assert!(find_in(&apps, "   ").is_none());
        assert!(find_in(&apps, "不存在的应用").is_none());
        // 无 bundle_id 的应用也能按名字找到
        assert_eq!(find_in(&apps, "Visual Studio Code").unwrap().pid, 13);
    }

    #[test]
    fn bundle_id_形态判断() {
        assert!(looks_like_bundle_id("com.apple.Safari"));
        assert!(looks_like_bundle_id("org.gnu.Emacs"));
        assert!(!looks_like_bundle_id("Safari"));
        assert!(!looks_like_bundle_id("Safari.app"));
        assert!(!looks_like_bundle_id("My App.foo"));
        assert!(!looks_like_bundle_id("a.b c"));
    }

    #[test]
    fn open_空应用名在调用_open_前拒绝() {
        assert!(open("   ").is_err());
        assert!(open("").is_err());
    }
}
