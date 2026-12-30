//! 自动更新。
//!
//! macOS 上用打进 .app 的 Sparkle 2：更新源、验签公钥与检查周期写在 Info.plist 里，
//! `releases/appcast-<架构>.xml` 由 GitHub Releases 发布并经 Cloudflare 转发在原域名 `dajieguo.dev` 下，指向签过名的更新包；检查、下载、验签、安装与重启的界面都是 Sparkle 自带的。
//!
//! Sparkle.framework 只有 `scripts/macos/package.sh --sparkle` 打出来的包里才有。
//! `cargo run` 的开发版没有它：这时「检查更新」改为打开官网的下载页。
//!
//! Windows 与 Linux 没有 Sparkle：启动时和之后每天一次，从 `releases/<系统>-<架构>.json`（由 GitHub Releases 发布并经 Cloudflare 转发）看最新版本号，
//! 比当前版本新就问用户要不要去下载页（同一个新版本只自动问一次）。安装包由用户自己下载安装，应用不会改动自己。

#[cfg(target_os = "macos")]
use crate::links;
use crate::model::Model;
use crate::prelude::*;

#[cfg(target_os = "macos")]
mod sparkle {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    use gpui_kit::Global;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, Bool};
    use objc2::{AnyThread, MainThreadMarker, define_class, msg_send};
    use objc2_foundation::{NSError, NSObject, NSObjectProtocol, NSString, NSURL};

    use djg_plugins::netlog::{NetworkEntry, NetworkSource, record_global};

    fn updater_feed_url(updater: *mut AnyObject) -> String {
        if updater.is_null() {
            return String::new();
        }
        // SAFETY: 调用方已确认 `updater` 非空，且其指向 Sparkle 的 `SPUUpdater` 实例；读取 `feedURL` 属性返回可空 `NSURL` 指针。
        let url: *mut NSURL = unsafe { msg_send![updater, feedURL] };
        if url.is_null() {
            return String::new();
        }
        // SAFETY: 上一步已确认 `url` 非空；读取 `NSURL` 的 `absoluteString` 属性返回可空的 `NSString`。
        let s: Option<Retained<NSString>> = unsafe { msg_send![url, absoluteString] };
        s.map(|ns| ns.to_string()).unwrap_or_default()
    }

    fn record_sparkle(updater: *mut AnyObject, label: &str, status: Option<u16>, body: String, error: Option<String>) {
        let url = updater_feed_url(updater);
        record_global(NetworkEntry {
            source: NetworkSource::Update,
            label: label.to_string(),
            method: "GET".to_string(),
            url: if url.is_empty() { "sparkle://appcast".to_string() } else { url },
            status,
            response_bytes: body.len(),
            response_body: body,
            error,
            ..Default::default()
        });
    }

    define_class!(
        // SAFETY: NSObject has no subclassing restrictions and we add no interior mutability fields.
        #[unsafe(super(NSObject))]
        #[name = "DajieguoSparkleDelegate"]
        struct SparkleDelegate;

        // SAFETY: `NSObjectProtocol` 由基类 `NSObject` 正确实现，本子类未覆写破坏协议语义的方法。
        unsafe impl NSObjectProtocol for SparkleDelegate {}

        impl SparkleDelegate {
            // SAFETY: 签名与 Sparkle `SPUUpdaterDelegate` 的回调 `updater:didFinishLoadingAppcast:` 一致。
            #[unsafe(method(updater:didFinishLoadingAppcast:))]
            fn did_finish_loading_appcast(&self, updater: *mut AnyObject, _appcast: *mut AnyObject) {
                record_sparkle(
                    updater,
                    "Sparkle appcast",
                    Some(200),
                    "appcast loaded".to_string(),
                    None,
                );
            }

            // SAFETY: 签名与 Sparkle `SPUUpdaterDelegate` 的回调 `updater:didFindValidUpdate:` 一致。
            #[unsafe(method(updater:didFindValidUpdate:))]
            fn did_find_valid_update(&self, updater: *mut AnyObject, item: *mut AnyObject) {
                let version = if !item.is_null() {
                    // SAFETY: 已确认 `item` 非空且来自 Sparkle 的 `SUAppcastItem` 实例，读取 `displayVersionString`。
                    let s: Option<Retained<NSString>> = unsafe { msg_send![item, displayVersionString] };
                    s.map(|ns| ns.to_string()).unwrap_or_default()
                } else {
                    String::new()
                };
                let body = if version.is_empty() {
                    "update available".to_string()
                } else {
                    format!("update available: {version}")
                };
                record_sparkle(updater, "Sparkle update found", Some(200), body, None);
            }

            // SAFETY: 签名与 Sparkle `SPUUpdaterDelegate` 的回调 `updaterDidNotFindUpdate:` 一致。
            #[unsafe(method(updaterDidNotFindUpdate:))]
            fn did_not_find_update(&self, updater: *mut AnyObject) {
                record_sparkle(updater, "Sparkle up-to-date", Some(200), "no update found".to_string(), None);
            }

            // SAFETY: 签名与 Sparkle `SPUUpdaterDelegate` 的回调 `updater:didAbortWithError:` 一致。
            #[unsafe(method(updater:didAbortWithError:))]
            fn did_abort_with_error(&self, updater: *mut AnyObject, error: *mut NSError) {
                let msg = if !error.is_null() {
                    // SAFETY: 已确认 `error` 非空且为 `NSError` 实例，调用 `localizedDescription` 返回非空 `NSString`。
                    let s: Retained<NSString> = unsafe { msg_send![error, localizedDescription] };
                    s.to_string()
                } else {
                    "unknown Sparkle error".to_string()
                };
                record_sparkle(updater, "Sparkle error", None, String::new(), Some(msg));
            }
        }
    );

    impl SparkleDelegate {
        fn new() -> Retained<Self> {
            let this = Self::alloc();
            // SAFETY: `this` 刚由 `Self::alloc()` 分配，调用 `NSObject` 的指定初始化器 `init`。
            unsafe { msg_send![this, init] }
        }
    }

    /// Sparkle 的标准更新控制器（`SPUStandardUpdaterController`）。
    pub struct Updater {
        controller: Retained<AnyObject>,
        _delegate: Retained<SparkleDelegate>,
    }

    impl Global for Updater {}

    impl Updater {
        pub fn check(&self) {
            // SAFETY: `self.controller` 为有效的 `SPUStandardUpdaterController` 实例，传入空 sender 调用 `checkForUpdates:`。
            let _: () = unsafe { msg_send![&*self.controller, checkForUpdates: std::ptr::null::<AnyObject>()] };
        }

        /// 控制器持有的 `SPUUpdater`，生命周期跟着控制器走。
        fn updater(&self) -> *mut AnyObject {
            // SAFETY: `self.controller` 为有效的 `SPUStandardUpdaterController`，其 `updater` 属性返回由控制器持有的 `SPUUpdater`。
            unsafe { msg_send![&*self.controller, updater] }
        }

        pub fn auto_check(&self) -> bool {
            // SAFETY: `self.updater()` 返回控制器持有的 `SPUUpdater`，读取 `automaticallyChecksForUpdates` 布尔属性。
            let on: Bool = unsafe { msg_send![self.updater(), automaticallyChecksForUpdates] };
            on.as_bool()
        }

        pub fn set_auto_check(&self, on: bool) {
            // SAFETY: `self.updater()` 返回控制器持有的 `SPUUpdater`，设置 `automaticallyChecksForUpdates` 布尔属性。
            let _: () = unsafe { msg_send![self.updater(), setAutomaticallyChecksForUpdates: Bool::new(on)] };
        }
    }

    /// 从 `Contents/Frameworks` 里加载 Sparkle 并启动它；不在 .app 里（没有这个框架）就返回 `None`。
    pub fn start() -> Option<Updater> {
        MainThreadMarker::new()?;
        let executable = std::env::current_exe().ok()?;
        let contents = executable.parent()?.parent()?;
        let framework = contents.join("Frameworks/Sparkle.framework/Sparkle");
        let path = CString::new(framework.as_os_str().as_bytes()).ok()?;
        // 框架要一直留在进程里：AppKit 持有它的类，Sparkle 的后台检查也靠它，所以不 dlclose。
        // SAFETY: `path` 是合法的 NUL 结尾路径；仅加载应用包内 `Contents/Frameworks/Sparkle.framework/Sparkle` 且常驻不卸载。
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return None;
        }
        let class = AnyClass::get(c"SPUStandardUpdaterController")?;
        let delegate = SparkleDelegate::new();
        let delegate_ptr: *const AnyObject = Retained::as_ptr(&delegate).cast();
        // SAFETY: `class` 已确认是加载后的 `SPUStandardUpdaterController`，调用 `alloc` 分配实例。
        let controller: *mut AnyObject = unsafe { msg_send![class, alloc] };
        // SAFETY: `controller` 为刚分配的 `SPUStandardUpdaterController`；`delegate_ptr` 由本函数及返回的 `Updater._delegate` 持续持有。
        let controller: *mut AnyObject = unsafe {
            msg_send![
                controller,
                initWithStartingUpdater: true,
                updaterDelegate: delegate_ptr,
                userDriverDelegate: std::ptr::null::<AnyObject>()
            ]
        };
        // SAFETY: `initWithStartingUpdater:...` 遵循 Cocoa 命名约定，返回的非空对象拥有 +1 引用计数，交由 `Retained` 接管。
        unsafe { Retained::from_raw(controller) }.map(|controller| Updater { controller, _delegate: delegate })
    }
}

/// 启动时调用一次（主线程）：macOS 有 Sparkle 就让它开始按周期检查；Windows、Linux 开始查官网。
pub fn start(cx: &mut App) {
    #[cfg(target_os = "macos")]
    match sparkle::start() {
        Some(updater) => cx.set_global(updater),
        None => log::info!("没有 Sparkle，自动更新不可用（不是从安装包启动的）"),
    }
    #[cfg(not(target_os = "macos"))]
    feed::start(cx);
}

/// 立刻检查更新；macOS 上没有 Sparkle（开发版）就打开官网的下载页。
pub fn check(cx: &mut App) {
    #[cfg(target_os = "macos")]
    {
        if let Some(updater) = cx.try_global::<sparkle::Updater>() {
            updater.check();
            return;
        }
        djg_plugins::netlog::record_global(djg_plugins::netlog::NetworkEntry {
            source: djg_plugins::netlog::NetworkSource::Update,
            label: "Open download page".to_string(),
            method: "OPEN".to_string(),
            url: links::DOWNLOAD.to_string(),
            ..Default::default()
        });
        cx.open_url(links::DOWNLOAD);
    }
    #[cfg(not(target_os = "macos"))]
    feed::check(cx);
}

/// 自动检查更新现在开着吗；`None` 表示这个版本没有自动更新。`model` 是读配置用的：
/// 设置页自己就持有它，不去找进程里的全局句柄（界面测试里没有那个全局）。
pub fn auto_check(model: &Entity<Model>, cx: &App) -> Option<bool> {
    #[cfg(target_os = "macos")]
    {
        let _ = model;
        cx.try_global::<sparkle::Updater>().map(|updater| updater.auto_check())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Some(feed::enabled(model, cx))
    }
}

/// 开关自动检查更新（macOS：Sparkle 把它记在应用自己的偏好设置里；其他系统记在配置里。下次启动仍然有效）。
pub fn set_auto_check(model: &Entity<Model>, cx: &App, on: bool) {
    #[cfg(target_os = "macos")]
    {
        let _ = model;
        if let Some(updater) = cx.try_global::<sparkle::Updater>() {
            updater.set_auto_check(on);
        }
    }
    #[cfg(not(target_os = "macos"))]
    feed::set_enabled(model, cx, on);
}

#[cfg(not(target_os = "macos"))]
mod feed {
    use std::time::Duration;

    use djg_plugins::update_feed::{self, Release};

    use crate::model::Model;
    use crate::prelude::*;
    use crate::{kit, links, shell};

    /// 启动之后隔多久再查一次。
    const EVERY: Duration = Duration::from_secs(24 * 60 * 60);

    pub fn enabled(model: &Entity<Model>, cx: &App) -> bool {
        model.read(cx).core.config.get().ui.auto_check_updates
    }

    pub fn set_enabled(model: &Entity<Model>, cx: &App, on: bool) {
        if let Err(e) = model.read(cx).core.config.update(|config| config.ui.auto_check_updates = on) {
            log::warn!("保存「自动检查更新」设置失败：{e}");
        }
    }

    static CHECKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    struct CheckingGuard;
    impl Drop for CheckingGuard {
        fn drop(&mut self) {
            CHECKING.store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn start(cx: &mut App) {
        let model = shell::model_of(cx);
        cx.spawn(async move |cx| {
            loop {
                let allowed = cx.update(|cx| {
                    enabled(&model, cx) && !model.read(cx).core.config.get().network.disable_background_requests
                });
                if allowed && !CHECKING.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let _guard = CheckingGuard;
                    run(&model, false, cx).await;
                }
                cx.background_executor().timer(EVERY).await;
            }
        })
        .detach();
    }

    pub fn check(cx: &mut App) {
        // 自动与手动检查共享去重锁，并用 RAII 守卫避免异常退出永久卡死。
        if CHECKING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let model = shell::model_of(cx);
        cx.spawn(async move |cx| {
            let _guard = CheckingGuard;
            run(&model, true, cx).await;
        })
        .detach();
    }

    /// 查一次官网。`manual` 是用户自己点的「检查更新」：不管有没有新版本都要有个说法，也不受「只提示一次」限制。
    async fn run(model: &Entity<Model>, manual: bool, cx: &mut AsyncApp) {
        let (runtime, proxy, notified) = cx.update(|cx| {
            let m = model.read(cx);
            let config = m.core.config.get();
            (m.core.harness.runtime().clone(), config.network.proxy.clone(), config.ui.notified_update.clone())
        });
        let platform = update_feed::platform();
        let fetched = runtime.spawn(async move { update_feed::latest(&platform, proxy.as_deref()).await }).await;
        let latest = fetched.map_err(|e| e.to_string()).and_then(|result| result);
        let current = env!("CARGO_PKG_VERSION");
        let Some(window) = cx.update(|cx| cx.active_window().or_else(|| cx.windows().first().copied())) else { return };
        match latest {
            Ok(release) if update_feed::is_newer(&release.version, current) => {
                if !manual && notified.as_deref() == Some(release.version.as_str()) {
                    return;
                }
                let model = model.clone();
                let _ = window.update(cx, move |_, window, cx| offer(&model, release, window, cx));
            }
            Ok(_) if manual => {
                let _ = window.update(cx, |_, window, cx| {
                    kit::ok(window, cx, ::djg_l10n::t!("已经是最新版本（{version}）"; version: current))
                });
            }
            Err(e) if manual => {
                let _ = window
                    .update(cx, move |_, window, cx| kit::fail(window, cx, ::djg_l10n::t!("检查更新失败：{e}"; e: e)));
            }
            Ok(_) => {}
            Err(e) => log::info!("检查更新没有成功：{e}"),
        }
    }

    /// 告诉用户有新版本，问要不要去下载页。
    fn offer(model: &Entity<Model>, release: Release, window: &mut Window, cx: &mut App) {
        let shown = release.version.clone();
        if let Err(e) = model.read(cx).core.config.update(|config| config.ui.notified_update = Some(shown)) {
            log::warn!("记录已提示的新版本失败：{e}");
        }
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("发现新版本 {version}"; version: release.version),
            ::djg_l10n::t!(
                "你现在用的是 {current}。点「前往下载」打开官网，下载新版安装包安装就是升级，会话和设置都会保留。";
                current: env!("CARGO_PKG_VERSION")
            ),
            ::djg_l10n::t!("前往下载"),
            false,
            |_, cx| cx.open_url(links::DOWNLOAD),
        );
    }
}

#[cfg(test)]
mod updates_extra_tests {
    use djg_plugins::update_feed::{self, Release};

    #[derive(serde::Deserialize)]
    struct FeedProbe {
        version: String,
    }

    #[test]
    fn offline_version_comparison_handles_numeric_segments_and_invalid_input() {
        assert!(update_feed::is_newer("0.10.0", "0.9.99"));
        assert!(update_feed::is_newer("1.0.0", "0.99.99"));
        assert!(update_feed::is_newer("1.2.3", "1.2.2"));
        assert!(!update_feed::is_newer("1.2.3", "1.2.3"));
        assert!(!update_feed::is_newer("1.2.2", "1.2.3"));
        for bad in ["", "1.2", "1.2.3.4", "v1.2.3", "abc", "1.2.x", "-1.2.3"] {
            assert!(!update_feed::is_newer(bad, "0.1.0"), "candidate {bad:?} should not be newer");
            assert!(!update_feed::is_newer("1.0.0", bad), "current {bad:?} should make comparison false");
        }
    }

    #[test]
    fn offline_version_comparison_handles_prerelease_and_build_metadata() {
        assert!(update_feed::is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(!update_feed::is_newer("1.0.0-rc.1", "1.0.0"));
        assert!(!update_feed::is_newer("1.0.0-rc.2", "1.0.0-rc.1"));
        assert!(!update_feed::is_newer("1.2.3+build.9", "1.2.3+build.1"));
        assert!(update_feed::is_newer("1.2.3+build.1", "1.2.2"));
    }

    #[test]
    fn feed_json_is_parsed_offline_before_comparing_versions() {
        let bytes = br#"{"version":"99.0.1","notes":"ignored"}"#;
        let feed: FeedProbe = serde_json::from_slice(bytes).unwrap();
        assert!(update_feed::is_newer(&feed.version, env!("CARGO_PKG_VERSION")));
        let release = Release { version: feed.version.clone() };
        assert_eq!(release.version, "99.0.1");

        assert!(serde_json::from_slice::<FeedProbe>(br#"{"version":42}"#).is_err());
        assert!(serde_json::from_slice::<FeedProbe>(br#"{"latest":"1.0.0"}"#).is_err());
        assert!(serde_json::from_slice::<FeedProbe>(b"not json").is_err());
        let bad = Release { version: "latest".to_string() };
        assert!(!update_feed::is_newer(&bad.version, env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn feed_platform_name_matches_release_artifact_target() {
        let platform = update_feed::platform();
        let expected = format!(
            "{}-{}",
            if cfg!(target_os = "macos") {
                "macos"
            } else if cfg!(target_os = "windows") {
                "windows"
            } else {
                "linux"
            },
            if std::env::consts::ARCH == "aarch64" { "arm64" } else { "x64" }
        );
        assert_eq!(platform, expected);
        assert!(update_feed::FEED_BASE.starts_with("https://"));
        assert_eq!(crate::links::DOWNLOAD, "https://dajieguo.dev/download");
    }
}
