//! 内置浏览器视图（基于 `wry` 原生 WebView 子视图）与 Agent 桥接后端。
//!
//! 关键设计：
//! - **持久化登录态**：数据目录统一指向 `<DAJIEGUO_HOME>/browser/`（Windows/Linux 通过
//!   `wry::WebContext::new(Some(dir))`，macOS 使用系统默认持久化 `WKWebsiteDataStore`）。
//! - **浮层与标签避让**：原生 WebView 子视图在操作系统层总是盖在 GPUI 自绘内容之上，
//!   且不能依赖 `BrowserView::render` 自身去隐藏（切走标签、收起右侧栏或被 GPUI 缓存跳过渲染时
//!   `BrowserView::render` 根本不会执行）。因此通过 `RootPlugin` 在每一帧绘制阶段统一对账：
//!   只允许「右侧栏展开、当前前台标签就是自己、且窗口内没有 Dialog / Sheet / 弹出菜单」的那一个
//!   浏览器标签显示原生 WebView，其余一律 `set_visible(false)` 并归还焦点。
//! - **主线程调度**：`wry::WebView` 必须在 UI 线程创建与调用；`BrowserChannel` 通过
//!   `async_channel` 把工具层的异步指令转发到 GPUI 前台任务执行。

mod capture;
mod downloads;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use std::sync::Arc;
use std::time::{Duration, Instant};

use djg_plugins::browser::snapshot_js::INIT_SCRIPT;
use djg_plugins::browser::{
    BrowserBackend, BrowserCommand, BrowserReply, decode_result, denied_host, display_url, normalize_url,
};
use gpui_kit::base::{GlobalState, Root, RootPlugin};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, Sizable, WindowExt};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use wry::dpi::{LogicalPosition, LogicalSize};
use wry::{PageLoadEvent, Rect, WebContext, WebView, WebViewBuilder};

use crate::model::Model;
use crate::prelude::*;
use crate::tabs::{TabId, TabKind};
use crate::workbench;

/// 默认新建浏览器标签时的占位地址。
const DEFAULT_URL: &str = "about:blank";

struct BrowserRequest {
    cmd: BrowserCommand,
    reply: oneshot::Sender<Result<BrowserReply, String>>,
}

/// 挂到 `core.browser` 上的后端实现：把异步工具调用转给 GPUI 主线程。
struct BrowserChannel {
    tx: async_channel::Sender<BrowserRequest>,
}

#[async_trait::async_trait]
impl BrowserBackend for BrowserChannel {
    async fn run(&self, cmd: BrowserCommand) -> Result<BrowserReply, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.tx
            .send(BrowserRequest { cmd, reply: reply_tx })
            .await
            .map_err(|_| ::djg_l10n::t!("内置浏览器窗口已关闭。").to_string())?;
        reply_rx.await.map_err(|_| ::djg_l10n::t!("内置浏览器未能完成这次操作。").to_string())?
    }
}

/// 进程级安装：把 `BrowserChannel` 挂到 `model.core.browser`，并启动前台调度任务。
pub fn install(model: Entity<Model>, cx: &mut App) {
    #[cfg(target_os = "linux")]
    if let Err(e) = gtk::init() {
        log::error!("无法初始化内置浏览器：{e}");
        return;
    }
    #[cfg(target_os = "linux")]
    cx.spawn(async move |cx| {
        loop {
            for _ in 0..16 {
                if !gtk::events_pending() {
                    break;
                }
                gtk::main_iteration_do(false);
            }
            let active = cx.update(|cx| !workbench::all_browsers(cx).is_empty());
            cx.background_executor().timer(Duration::from_millis(if active { 16 } else { 200 })).await;
        }
    })
    .detach();
    let (tx, rx) = async_channel::bounded::<BrowserRequest>(32);
    let browser_host = model.read(cx).core.browser.clone();
    browser_host.attach(Arc::new(BrowserChannel { tx }));

    let data_dir = browser_host.data_dir().clone();
    cx.set_global(SharedWebContext::new(model.clone(), data_dir));
    Root::register_plugin::<BrowserLayerPlugin>(cx, BrowserLayerPlugin::new);

    cx.spawn(async move |cx| {
        while let Ok(req) = rx.recv().await {
            let BrowserRequest { cmd, mut reply } = req;
            let result = tokio::select! {
                biased;
                _ = reply.closed() => None,
                result = dispatch(&model, cmd, cx) => Some(result),
            };
            cx.update(|cx| {
                for (_, v) in workbench::all_browsers(cx) {
                    v.update(cx, |v, cx| v.set_agent_busy(false, cx));
                }
            });
            if let Some(result) = result {
                let _ = reply.send(result);
            }
        }
    })
    .detach();
}

/// 共享的持久化 `WebContext`（Windows / Linux 共享 Cookie 与缓存目录）与全局模型引用。
struct SharedWebContext {
    model: Entity<Model>,
    data_dir: PathBuf,
    context: Option<WebContext>,
    owners: HashMap<TabId, String>,
    targets: HashMap<String, TabId>,
}

impl SharedWebContext {
    fn new(model: Entity<Model>, data_dir: PathBuf) -> Self {
        Self { model, data_dir, context: None, owners: HashMap::new(), targets: HashMap::new() }
    }
}

impl Global for SharedWebContext {}

/// 挂在窗口根视图上的插件：每一帧在所有内容与弹出层布局完成后，统一对账所有原生 WebView 的显隐与边界。
struct BrowserLayerPlugin;

impl BrowserLayerPlugin {
    fn new(_window: &mut Window, _cx: &mut Context<Self>) -> Self {
        Self
    }
}

impl Render for BrowserLayerPlugin {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl RootPlugin for BrowserLayerPlugin {
    fn decorate(&self, surface: AnyElement, _root: &Root, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        // 放在 `surface` 之后的零尺寸画布：`paint` 阶段所有子视图（含 BrowserView、Dialog、Sheet、
        // 以及 deferred 弹出菜单）均已完成布局与 prepaint，在这里对账最准确且不受子视图缓存影响。
        let sync = canvas(
            |_, _, _| {},
            |_, _, window, cx| {
                reconcile_webviews(window, cx);
            },
        )
        .absolute()
        .size_0();
        div().relative().size_full().child(surface).child(sync)
    }
}

/// 每一帧统一对账所有原生 WebView：
/// 1. 清理已经关掉的浏览器标签（即使右侧栏收起，也要立刻释放原生 WebView）；
/// 2. 最多只允许当前前台的浏览器标签在无遮挡浮层时显示；
/// 3. 其余所有浏览器标签强制隐藏，前台标签按最新布局边界与窗口尺寸对齐后再显示。
fn reconcile_webviews(window: &mut Window, cx: &mut App) {
    let Some(model) = cx.try_global::<SharedWebContext>().map(|s| s.model.clone()) else {
        return;
    };
    let live_browsers: HashSet<TabId> = model
        .read(cx)
        .tabs
        .list()
        .iter()
        .filter_map(|t| matches!(t.kind, TabKind::Browser(_)).then_some(t.id))
        .collect();
    workbench::prune_browsers(&live_browsers, cx);
    let shared = cx.global_mut::<SharedWebContext>();
    shared.owners.retain(|id, _| live_browsers.contains(id));
    shared.targets.retain(|_, id| live_browsers.contains(id));

    let has_overlay =
        window.has_active_dialog(cx) || window.has_active_sheet(cx) || GlobalState::is_in_deferred_context(cx);
    let active_browser: Option<TabId> = if has_overlay {
        None
    } else {
        let m = model.read(cx);
        if m.panel_open {
            m.tabs.active().and_then(|t| matches!(t.kind, TabKind::Browser(_)).then_some(t.id))
        } else {
            None
        }
    };

    let views = workbench::all_browsers(cx);
    let viewport = window.viewport_size();
    for (tab_id, view) in views {
        if Some(tab_id) == active_browser {
            view.update(cx, |v, cx| v.sync_active_webview(viewport, window, cx));
        } else {
            view.update(cx, |v, _| v.hide_webview());
        }
    }
}

/// 一条来自 `WebView` 的异步事件（主线程回调写进队列，渲染或定时轮询时消费）。
#[derive(Clone)]
enum ViewEvent {
    TitleChanged(String),
    SameDocument,
    DownloadStarted,
    DownloadFinished,
    Blocked(String),
    Popup(String),
    #[cfg(target_os = "linux")]
    Close,
    LoadStarted(String),
    LoadFinished(String),
}

pub struct BrowserView {
    tab_id: TabId,
    url_input: Entity<InputState>,
    current_url: String,
    page_title: String,
    loading: bool,
    awaiting_history: bool,
    agent_busy: bool,
    downloads: downloads::Downloads,
    control_epoch: u64,
    document_epoch: u64,
    needs_snapshot: bool,
    last_error: Option<String>,
    pending_url: Option<String>,
    webview: Option<WebView>,
    #[cfg(target_os = "linux")]
    popup: Option<gtk::Window>,
    /// 由 `host_canvas` 在每次布局/prepaint 时记录的最新宿主区域。
    host_bounds: Option<Bounds<Pixels>>,
    last_bounds: Option<Bounds<Pixels>>,
    last_viewport: Option<Size<Pixels>>,
    last_visible: Option<bool>,
    events_tx: async_channel::Sender<ViewEvent>,
    _sub: Subscription,
}

impl BrowserView {
    pub fn new(
        _model: Entity<Model>,
        tab_id: TabId,
        _number: u64,
        initial_url: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let start_url =
            initial_url.as_deref().and_then(|u| normalize_url(u).ok()).unwrap_or_else(|| DEFAULT_URL.to_string());
        let url_input = cx.new(|cx| {
            let mut state = InputState::new(window, cx).placeholder(::djg_l10n::t!("https://... 或 localhost:3000"));
            if start_url != DEFAULT_URL {
                state.set_value(start_url.clone(), window, cx);
            }
            state
        });
        let _sub = cx.subscribe_in(&url_input, window, |this, _, event, window, cx| {
            if let InputEvent::PressEnter { .. } = event {
                let raw = this.url_input.read(cx).value().to_string();
                match normalize_url(&raw) {
                    Ok(url) => {
                        this.last_error = None;
                        this.navigate_to(url, window, cx);
                    }
                    Err(err) => {
                        this.last_error = Some(err);
                        cx.notify();
                    }
                }
            }
        });
        let (events_tx, events_rx) = async_channel::unbounded();
        // 实时消费来自原生 WebView 的标题 / 地址 / 加载事件，不必等到下一次界面交互才刷新地址栏
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(ev) = events_rx.recv().await {
                if this
                    .update_in(cx, |this, window, cx| {
                        this.apply_event(ev, window, cx);
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            tab_id,
            url_input,
            current_url: start_url.clone(),
            page_title: String::new(),
            loading: true,
            awaiting_history: false,
            agent_busy: false,
            downloads: downloads::Downloads::default(),
            control_epoch: 0,
            document_epoch: 0,
            needs_snapshot: false,
            last_error: None,
            pending_url: Some(start_url),
            webview: None,
            #[cfg(target_os = "linux")]
            popup: None,
            host_bounds: None,
            last_bounds: None,
            last_viewport: None,
            last_visible: None,
            events_tx,
            _sub,
        }
    }

    pub fn current_url(&self) -> &str {
        &self.current_url
    }

    pub fn page_title(&self) -> &str {
        &self.page_title
    }

    pub fn set_agent_busy(&mut self, busy: bool, cx: &mut Context<Self>) {
        if self.agent_busy != busy {
            self.agent_busy = busy;
            cx.notify();
        }
    }

    // 手工打开的页面默认不共享。接管时让仍在途的读取、等待和截图结果失效。
    fn toggle_control(&mut self, cx: &mut Context<Self>) {
        let shared = cx.global::<SharedWebContext>();
        let session = shared.model.read(cx).selected().map(str::to_owned);
        let shared = cx.global_mut::<SharedWebContext>();
        self.control_epoch = self.control_epoch.wrapping_add(1);
        self.needs_snapshot = true;
        self.downloads.revoke();
        self.agent_busy = false;
        if shared.owners.remove(&self.tab_id).is_some() {
            shared.targets.retain(|_, id| *id != self.tab_id);
        } else if let Some(session) = session {
            shared.targets.insert(session.clone(), self.tab_id);
            shared.owners.insert(self.tab_id, session);
        }
        cx.notify();
    }

    /// 导航到已规范化的 URL。
    pub fn navigate_to(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        self.url_input.update(cx, |s, cx| s.set_value(url.clone(), window, cx));
        let _ = self.navigate_headless(url, cx);
    }

    /// 无窗口引用时（Agent 工具调用）更新目标 URL，由下一次挂载/渲染或已有 webview 直接加载。
    pub fn navigate_headless(&mut self, url: String, cx: &mut Context<Self>) -> Result<(), String> {
        self.document_epoch = self.document_epoch.wrapping_add(1);
        self.awaiting_history = self.current_url.split('#').next() == url.split('#').next() && self.current_url != url;
        self.current_url = url.clone();
        self.last_error = None;
        self.loading = url != DEFAULT_URL;
        if let Some(wv) = &self.webview {
            if let Err(err) = wv.load_url(&url) {
                self.loading = false;
                self.last_error = Some(err.to_string());
                cx.notify();
                return Err(err.to_string());
            }
        } else {
            self.pending_url = Some(url);
        }
        cx.notify();
        Ok(())
    }

    fn history(&mut self, action: &str, cx: &mut Context<Self>) -> Result<(), String> {
        let wv = self.webview.as_ref().ok_or_else(unavailable)?;
        let result = match action {
            "back" if wv.can_go_back().unwrap_or(false) => wv.go_back(),
            "forward" if wv.can_go_forward().unwrap_or(false) => wv.go_forward(),
            "reload" => wv.reload(),
            _ => return Err(::djg_l10n::t!("没有可前进或后退的页面。").into()),
        };
        result.map_err(|e| e.to_string())?;
        self.document_epoch = self.document_epoch.wrapping_add(1);
        self.awaiting_history = action != "reload";
        self.last_error = None;
        self.loading = true;
        cx.notify();
        Ok(())
    }

    fn history_ui(&mut self, action: &str, cx: &mut Context<Self>) {
        if self.webview.is_none() && action == "reload" {
            self.last_error = None;
        } else if let Err(err) = self.history(action, cx) {
            self.last_error = Some(err);
        }
        cx.notify();
    }

    pub fn open_external(&self, cx: &App) {
        if (self.current_url.starts_with("https://") || self.current_url.starts_with("http://"))
            && let Ok(url) = normalize_url(&self.current_url)
            && let Some(shared) = cx.try_global::<SharedWebContext>()
            && denied_host(&url, &shared.model.read(cx).core.config.get().permissions.deny).is_none()
        {
            cx.open_url(&url);
        }
    }

    /// 异步执行一段 JS，通过 `oneshot` 把结果带回。
    pub fn eval_js(&self, script: &str, reply: oneshot::Sender<Result<String, String>>) {
        let Some(wv) = &self.webview else {
            let _ = reply.send(Err(::djg_l10n::t!("浏览器视图尚未初始化，请先打开或等待页面加载。").to_string()));
            return;
        };
        let tx = Arc::new(std::sync::Mutex::new(Some(reply)));
        let tx_cb = tx.clone();
        if let Err(e) = wv.evaluate_script_with_callback(script, move |result| {
            if let Some(sender) = tx_cb.lock().ok().and_then(|mut g| g.take()) {
                let _ = sender.send(Ok(result));
            }
        }) && let Some(sender) = tx.lock().ok().and_then(|mut g| g.take())
        {
            let _ = sender.send(Err(e.to_string()));
        }
    }

    fn apply_event(&mut self, ev: ViewEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            ViewEvent::TitleChanged(title) => {
                self.page_title = title;
                cx.global::<SharedWebContext>().model.clone().update(cx, |_, cx| cx.notify());
            }
            // 下载完成可能晚于下一次导航，不能清除新页面的加载状态。
            ViewEvent::DownloadFinished => {}
            ViewEvent::DownloadStarted => {
                if self.loading {
                    self.loading = false;
                    if let Some(url) = self.webview.as_ref().and_then(|wv| wv.url().ok()) {
                        self.current_url = url.clone();
                        self.url_input.update(cx, |s, cx| s.set_value(url, window, cx));
                    }
                }
            }
            ViewEvent::SameDocument => {
                // 页内历史和锚点跳转可能没有加载完成事件。地址只从原生视图取，不接受网页传值。
                if (!self.loading || self.awaiting_history)
                    && let Some(url) = self.webview.as_ref().and_then(|wv| wv.url().ok())
                    && normalize_url(&url).is_ok()
                {
                    if self.current_url != url {
                        self.document_epoch = self.document_epoch.wrapping_add(1);
                    }
                    self.current_url = url.clone();
                    self.url_input.update(cx, |s, cx| s.set_value(url, window, cx));
                    self.loading = false;
                    self.awaiting_history = false;
                }
            }
            ViewEvent::Blocked(url) => {
                self.loading = false;
                self.last_error = Some(::djg_l10n::t!("浏览器已阻止访问 {url}。";url:display_url(&url)));
            }
            #[cfg(target_os = "linux")]
            ViewEvent::Close => {
                cx.global::<SharedWebContext>().model.clone().update(cx, |m, cx| m.close_tabs(vec![self.tab_id], cx));
            }
            ViewEvent::Popup(url) => {
                let shared = cx.global::<SharedWebContext>();
                let owner = shared.owners.get(&self.tab_id).cloned();
                let model = shared.model.clone();
                let (id, _) = model.update(cx, |m, cx| m.open_browser(Some(url), cx));
                if let Some(owner) = owner {
                    let shared = cx.global_mut::<SharedWebContext>();
                    shared.owners.insert(id, owner);
                    // 新窗口不改变已批准的后续步骤的目标，需显式切换。
                }
            }
            ViewEvent::LoadStarted(url) => {
                self.document_epoch = self.document_epoch.wrapping_add(1);
                self.downloads.revoke();
                self.awaiting_history = false;
                self.last_error = None;
                self.loading = true;
                if !url.is_empty() {
                    self.current_url = url.clone();
                    let address = if url == DEFAULT_URL { String::new() } else { url };
                    self.url_input.update(cx, |s, cx| s.set_value(address, window, cx));
                }
            }
            ViewEvent::LoadFinished(url) => {
                self.awaiting_history = false;
                self.loading = false;
                self.last_error = None;
                if !url.is_empty() {
                    self.current_url = url.clone();
                    let address = if url == DEFAULT_URL { String::new() } else { url };
                    self.url_input.update(cx, |s, cx| s.set_value(address, window, cx));
                }
            }
        }
    }

    fn ensure_webview(
        &mut self,
        bounds: Bounds<Pixels>,
        viewport: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.webview.is_some() || self.last_error.is_some() {
            return;
        }
        let rect = to_wry_rect(bounds);
        let initial = self.pending_url.take().unwrap_or_else(|| self.current_url.clone());
        let tx_title = self.events_tx.clone();
        let tx_load = self.events_tx.clone();
        let tx_location = self.events_tx.clone();
        let tx_nav = self.events_tx.clone();
        let tx_popup = self.events_tx.clone();
        let Some(shared) = cx.try_global::<SharedWebContext>() else {
            self.last_error = Some(unavailable());
            cx.notify();
            return;
        };
        let config = shared.model.read(cx).core.config.clone();
        let allowed = move |url: &str| {
            url == DEFAULT_URL
                || ((url.starts_with("http://") || url.starts_with("https://"))
                    && normalize_url(url).is_ok()
                    && denied_host(url, &config.get().permissions.deny).is_none())
        };
        if !allowed(&initial) {
            self.last_error = Some(::djg_l10n::t!("浏览器已阻止访问 {url}。";url:display_url(&initial)));
            self.loading = false;
            cx.notify();
            return;
        }
        let allow_popup = allowed.clone();
        let check_download = allowed.clone();
        let allow_download = move |url: &str| {
            let source = url.strip_prefix("blob:").unwrap_or(url);
            source != DEFAULT_URL && check_download(source)
        };

        let builder = {
            let shared = cx.global_mut::<SharedWebContext>();
            let context = shared.context.get_or_insert_with(|| {
                // 无头测试可以检查标签页状态，只有挂载原生视图时才初始化 WebKit。
                let _ = std::fs::create_dir_all(&shared.data_dir);
                WebContext::new(Some(shared.data_dir.clone()))
            });
            WebViewBuilder::new_with_web_context(context)
                .with_url(&initial)
                .with_bounds(rect)
                .with_initialization_script(INIT_SCRIPT.as_str())
                .with_ipc_handler(move |request| {
                    if request.body() == "djg-location" {
                        let _ = tx_location.try_send(ViewEvent::SameDocument);
                    }
                })
                .with_document_title_changed_handler(move |title| {
                    let _ = tx_title.try_send(ViewEvent::TitleChanged(title));
                })
                .with_on_page_load_handler(move |ev, url| match ev {
                    PageLoadEvent::Started => {
                        let _ = tx_load.try_send(ViewEvent::LoadStarted(url));
                    }
                    PageLoadEvent::Finished => {
                        let _ = tx_load.try_send(ViewEvent::LoadFinished(url));
                    }
                })
                .with_navigation_handler(move |url| {
                    if allowed(&url) || url.strip_prefix("blob:").is_some_and(&allowed) {
                        return true;
                    }
                    let _ = tx_nav.try_send(ViewEvent::Blocked(url));
                    false
                })
                .with_new_window_req_handler(move |url, _| {
                    let event = if allow_popup(&url) && url != DEFAULT_URL {
                        ViewEvent::Popup(url)
                    } else {
                        ViewEvent::Blocked(url)
                    };
                    let _ = tx_popup.try_send(event);
                    wry::NewWindowResponse::Deny
                })
        };

        #[cfg(target_os = "linux")]
        let result = linux_view(builder, window, &mut self.popup, self.events_tx.clone());
        #[cfg(not(target_os = "linux"))]
        let result = self.downloads.attach(builder, self.events_tx.clone(), allow_download).build_as_child(window);
        match result {
            Ok(wv) => {
                #[cfg(target_os = "linux")]
                self.downloads.attach(&wv, self.events_tx.clone(), allow_download);
                self.webview = Some(wv);
                self.last_bounds = Some(bounds);
                self.last_viewport = Some(viewport);
                self.last_visible = Some(true);
            }
            Err(e) => {
                self.loading = false;
                cx.notify();
                log::error!("创建内置浏览器 WebView 失败：{e}");
                self.last_error = Some(::djg_l10n::t!("无法启动内置浏览器：{e}"; e: e));
            }
        }
    }

    /// 隐藏原生 WebView，并把系统输入焦点交还给主窗口。
    pub fn hide_webview(&mut self) {
        if let Some(wv) = &self.webview
            && self.last_visible != Some(false)
        {
            #[cfg(target_os = "linux")]
            if let Some(win) = &self.popup {
                gtk::prelude::WidgetExt::hide(win);
            }
            let _ = wv.set_visible(false);
            let _ = wv.focus_parent();
            self.last_visible = Some(false);
        }
    }

    /// 窗口关闭时释放原生 WebView，保留当前地址以便窗口重开时重新挂载。
    pub fn detach_webview(&mut self) {
        self.document_epoch = self.document_epoch.wrapping_add(1);
        if let Some(wv) = self.webview.take() {
            #[cfg(target_os = "linux")]
            if let Some(win) = &self.popup {
                gtk::prelude::WidgetExt::hide(win);
            }
            let _ = wv.set_visible(false);
        }
        self.pending_url = Some(self.current_url.clone());
        self.last_error = None;
        self.loading = true;
        self.host_bounds = None;
        self.last_bounds = None;
        self.last_viewport = None;
        self.last_visible = None;
    }

    /// 前台浏览器标签同步：先对齐最新边界（含窗口尺寸变化），再显示，避免旧位置闪烁。
    fn sync_active_webview(&mut self, viewport: Size<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(bounds) = self.host_bounds else {
            self.hide_webview();
            return;
        };
        if bounds.size.width <= px(2.) || bounds.size.height <= px(2.) {
            self.hide_webview();
            return;
        }
        self.ensure_webview(bounds, viewport, window, cx);
        let Some(wv) = &self.webview else { return };
        if self.last_bounds != Some(bounds) || self.last_viewport != Some(viewport) {
            let _ = wv.set_bounds(to_wry_rect(bounds));
            self.last_bounds = Some(bounds);
            self.last_viewport = Some(viewport);
        }
        if self.last_visible != Some(true) {
            #[cfg(target_os = "linux")]
            if let Some(win) = &self.popup {
                gtk::prelude::WidgetExt::show_all(win);
            }
            let _ = wv.set_visible(true);
            self.last_visible = Some(true);
        }
    }
}

impl Drop for BrowserView {
    fn drop(&mut self) {
        if let Some(wv) = self.webview.take() {
            #[cfg(target_os = "linux")]
            if let Some(win) = &self.popup {
                gtk::prelude::WidgetExt::hide(win);
            }
            let _ = wv.set_visible(false);
            let _ = wv.focus_parent();
        }
    }
}

fn to_wry_rect(bounds: Bounds<Pixels>) -> Rect {
    let x = f32::from(bounds.origin.x).max(0.0);
    let y = f32::from(bounds.origin.y).max(0.0);
    let w = f32::from(bounds.size.width).max(0.0);
    let h = f32::from(bounds.size.height).max(0.0);
    let left = x.round();
    let top = y.round();
    let right = (x + w).round().max(left);
    let bottom = (y + h).round().max(top);
    Rect {
        position: LogicalPosition::new(left as f64, top as f64).into(),
        size: LogicalSize::new((right - left) as f64, (bottom - top) as f64).into(),
    }
}

impl Render for BrowserView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();

        let view_entity = cx.entity().clone();
        let host_canvas = canvas(
            move |bounds, _, cx| {
                view_entity.update(cx, |this, _| {
                    this.host_bounds = Some(bounds);
                });
            },
            |_, _, _, _| {},
        )
        .size_full();

        let shared = cx.try_global::<SharedWebContext>();
        let controlled = shared.is_some_and(|s| s.owners.contains_key(&self.tab_id));
        let has_session = shared.is_some_and(|s| s.model.read(cx).selected().is_some());
        let download = self.downloads.status();
        let toolbar = h_flex()
            .w_full()
            .h(px(40.))
            .px_2()
            .gap_1p5()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                Button::new(("browser-back", self.tab_id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::ArrowLeft)
                    .disabled(!self.webview.as_ref().is_some_and(|wv| wv.can_go_back().unwrap_or(false)))
                    .tooltip(::djg_l10n::t!("后退"))
                    .on_click(cx.listener(|this, _, _, cx| this.history_ui("back", cx))),
            )
            .child(
                Button::new(("browser-forward", self.tab_id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::ArrowRight)
                    .disabled(!self.webview.as_ref().is_some_and(|wv| wv.can_go_forward().unwrap_or(false)))
                    .tooltip(::djg_l10n::t!("前进"))
                    .on_click(cx.listener(|this, _, _, cx| this.history_ui("forward", cx))),
            )
            .child(
                Button::new(("browser-reload", self.tab_id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Redo2)
                    .tooltip(::djg_l10n::t!("刷新"))
                    .on_click(cx.listener(|this, _, _, cx| this.history_ui("reload", cx))),
            )
            .child(
                Button::new(("browser-control", self.tab_id))
                    .xsmall()
                    .outline()
                    .disabled(!controlled && !has_session)
                    .label(if controlled {
                        ::djg_l10n::t!("我来接管")
                    } else {
                        ::djg_l10n::t!("交给当前对话")
                    })
                    .tooltip(if controlled {
                        ::djg_l10n::t!("暂停此标签的自动操作，登录或选择文件后可重新交给对话。")
                    } else {
                        ::djg_l10n::t!("允许当前对话读取和操作此标签。请先确认登录账号。")
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_control(cx))),
            )
            .child(div().flex_1().min_w_0().child(Input::new(&self.url_input).xsmall()))
            .child(
                Button::new(("browser-download", self.tab_id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Download)
                    .tooltip(::djg_l10n::t!("允许此标签在一分钟内下载一次到系统下载目录，再点取消。"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.downloads.arm();
                        cx.notify();
                        cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(Duration::from_secs(60)).await;
                            let _ = this.update(cx, |_, cx| cx.notify());
                        })
                        .detach();
                    })),
            )
            .child(
                Button::new(("browser-open-ext", self.tab_id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::ExternalLink)
                    .tooltip(::djg_l10n::t!("在系统浏览器中打开"))
                    .on_click(cx.listener(|this, _, _, cx| this.open_external(cx))),
            );

        let agent_bar = (self.loading || self.agent_busy).then(|| {
            h_flex()
                .w_full()
                .px_3()
                .py_1()
                .gap_2()
                .items_center()
                .bg(theme.accent)
                .border_b_1()
                .border_color(theme.border)
                .child(Icon::new(IconName::Bot).size_3p5().text_color(theme.foreground))
                .child(div().flex_1().text_xs().child(if self.agent_busy {
                    ::djg_l10n::t!("Agent 正在操作此页面…")
                } else {
                    ::djg_l10n::t!("正在加载…")
                }))
        });

        let err_bar = self.last_error.clone().map(|err| {
            h_flex()
                .w_full()
                .px_3()
                .py_1p5()
                .items_center()
                .bg(theme.danger.opacity(0.12))
                .border_b_1()
                .border_color(theme.danger.opacity(0.3))
                .child(div().text_xs().text_color(theme.danger).child(err))
        });

        v_flex()
            .id(("browser-view", self.tab_id))
            .size_full()
            .min_w_0()
            .bg(theme.background)
            .child(toolbar)
            .children(agent_bar)
            .when(!download.is_empty(), |bar| bar.child(div().px_3().py_1().text_xs().truncate().child(download)))
            .children(err_bar)
            .child(div().flex_1().min_h_0().min_w_0().w_full().child(host_canvas))
    }
}

// ---- Agent 指令分发 ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn linux_view<'a>(
    builder: WebViewBuilder<'a>,
    window: &Window,
    popup: &mut Option<gtk::Window>,
    events: async_channel::Sender<ViewEvent>,
) -> wry::Result<WebView> {
    use gtk::prelude::{GtkWindowExt, WidgetExt};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle, WindowHandle, XlibWindowHandle};
    use wry::WebViewBuilderExtUnix;
    // XCB 与 Xlib 表示的是同一个 X11 窗口编号。wry 的子视图只接受 Xlib。
    if let RawWindowHandle::Xcb(x) = HasWindowHandle::window_handle(window)?.as_raw()
        && gtk::gdk::Display::default().is_some_and(|display| {
            use gtk::glib::prelude::ObjectExt;
            display.type_().name().contains("X11")
        })
    {
        // SAFETY: 只借用现有宿主的 XID，不持有连接；构造期间 GPUI 窗口始终存活。
        let handle = unsafe { WindowHandle::borrow_raw(XlibWindowHandle::new(x.window.get().into()).into()) };
        return builder.build_as_child(&handle);
    }
    // Wayland 不允许把 GTK 窗口嵌进 GPUI，单独承载同一标签的网页。
    let win = gtk::Window::new(gtk::WindowType::Toplevel);
    win.set_title(::djg_l10n::t!("浏览器"));
    win.set_default_size(1000, 760);
    win.connect_delete_event(move |win, _| {
        let _ = events.try_send(ViewEvent::Close);
        win.hide();
        gtk::glib::Propagation::Stop
    });
    let wv = builder.build_gtk(&win)?;
    win.show_all();
    *popup = Some(win);
    Ok(wv)
}

fn unavailable() -> String {
    ::djg_l10n::t!("浏览器视图尚未初始化，请先打开或等待页面加载。").into()
}

fn missing_tab() -> String {
    ::djg_l10n::t!("找不到可操作的浏览器标签，请用 list_tabs 核对编号或用 open_tab 新建。").into()
}

fn manual_tab() -> String {
    ::djg_l10n::t!("此标签由用户控制。请在页面上完成操作，再点「交给当前对话」。不要索取密码或验证码。").into()
}

fn select_tab(model: &Entity<Model>, cmd: &BrowserCommand, cx: &mut App) -> Result<(TabId, u64, bool), String> {
    let requested = cmd.args.get("tab_id").and_then(Value::as_u64);
    let shared = cx.global::<SharedWebContext>();
    let tabs = &model.read(cx).tabs;
    let target = if let Some(n) = requested {
        Some(tabs.find(&TabKind::Browser(n)).ok_or_else(missing_tab)?)
    } else {
        shared.targets.get(&cmd.session_id).copied()
    };
    let url = cmd.args.get("url").and_then(Value::as_str).map(str::to_owned);
    let (id, n, created) =
        if cmd.action == "open_tab" || cmd.args["_new_tab"] == true || (cmd.action == "navigate" && target.is_none()) {
            let (id, n) = model.update(cx, |m, cx| m.open_browser(url, cx));
            (id, n, true)
        } else {
            let id = target.ok_or_else(missing_tab)?;
            if !shared.owners.contains_key(&id) {
                return Err(manual_tab());
            }
            if shared.owners.get(&id).is_some_and(|owner| owner != &cmd.session_id) {
                return Err(missing_tab());
            }
            let TabKind::Browser(n) = tabs.get(id).ok_or_else(missing_tab)?.kind else { return Err(missing_tab()) };
            (id, n, false)
        };
    // 复核只读已挂载的目标标签，不改变可见标签或后续动作的默认目标。
    if cmd.action == "snapshot" && cmd.args["review_only"] == true {
        if workbench::browser_entity(id, cx).is_none() {
            return Err(unavailable());
        }
        return Ok((id, n, created));
    }
    let shared = cx.global_mut::<SharedWebContext>();
    shared.owners.insert(id, cmd.session_id.clone());
    if cmd.action != "close_tab" {
        shared.targets.insert(cmd.session_id.clone(), id);
    }
    if !created && cmd.action != "close_tab" {
        model.update(cx, |m, cx| {
            m.panel_open = true;
            m.activate_tab(id, cx);
            cx.notify();
        });
    }
    Ok((id, n, created))
}

/// 等待原生视图完成挂载和导航。只轮询状态，绝不重发可能有副作用的指令。
async fn ready(
    model: &Entity<Model>,
    id: TabId,
    session: &str,
    epoch: u64,
    cx: &mut AsyncApp,
) -> Result<Entity<BrowserView>, String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let view = cx.update(|cx| {
            if cx.global::<SharedWebContext>().owners.get(&id).map(String::as_str) != Some(session) {
                return Err(manual_tab());
            }
            if model.read(cx).tabs.get(id).is_none() {
                return Err(missing_tab());
            }
            let Some(view) = workbench::browser_entity(id, cx) else { return Ok(None) };
            if view.read(cx).control_epoch != epoch {
                return Err(manual_tab());
            }
            view.update(cx, |v, cx| v.set_agent_busy(true, cx));
            let v = view.read(cx);
            if let Some(err) = &v.last_error {
                return Err(err.clone());
            }
            if denied_host(v.current_url(), &model.read(cx).core.config.get().permissions.deny).is_some() {
                return Err(::djg_l10n::t!("浏览器已阻止访问 {url}。";url:display_url(v.current_url())));
            }
            Ok((!v.loading && v.webview.is_some()).then_some(view))
        })?;
        if let Some(view) = view {
            return Ok(view);
        }
        if Instant::now() >= deadline {
            let err = ::djg_l10n::t!("等待页面加载超时，请检查网址和网络后刷新。").to_string();
            cx.update(|cx| {
                if let Some(view) = workbench::browser_entity(id, cx) {
                    view.update(cx, |v, cx| {
                        v.loading = false;
                        v.last_error = Some(err.clone());
                        cx.notify();
                    });
                }
            });
            return Err(err);
        }
        cx.background_executor().timer(Duration::from_millis(50)).await;
    }
}

fn target_stamp(view: &BrowserView) -> Value {
    let url = view.webview.as_ref().and_then(|wv| wv.url().ok()).unwrap_or_else(|| view.current_url.clone());
    json!({"control":view.control_epoch,"document":view.document_epoch,
           "location":djg_core::tool::content_digest(url.as_bytes())})
}

fn check_target(view: &BrowserView, expected: &Value) -> Result<(), String> {
    if expected.is_null() {
        return Ok(());
    }
    let actual = target_stamp(view);
    if actual["control"] != expected["control"] || (expected.get("document").is_some() && actual != *expected) {
        return Err(target_changed());
    }
    Ok(())
}

fn target_changed() -> String {
    ::djg_l10n::t!("浏览器目标或控制权已变化，请重新读取页面后发起操作。").into()
}

async fn dispatch(model: &Entity<Model>, mut cmd: BrowserCommand, cx: &mut AsyncApp) -> Result<BrowserReply, String> {
    if cmd.action == "list_tabs" {
        return Ok(cx.update(|cx| {
            let m = model.read(cx);
            let shared = cx.global::<SharedWebContext>();
            let mut rows = Vec::new();
            for t in m.tabs.list() {
                let TabKind::Browser(n) = t.kind else { continue };
                if shared.owners.get(&t.id).is_some_and(|owner| owner != &cmd.session_id) {
                    continue;
                }
                if !shared.owners.contains_key(&t.id) {
                    rows.push(json!({"tab_id":n,"active":m.tabs.active_id()==Some(t.id),"manual":true}));
                    continue;
                }
                let view = workbench::browser_entity(t.id, cx);
                let v = view.as_ref().map(|v| v.read(cx));
                rows.push(json!({
                    "tab_id":n,
                    "active":m.tabs.active_id()==Some(t.id),
                    "target":shared.targets.get(&cmd.session_id)==Some(&t.id),
                    "url":v.map(|v|display_url(v.current_url())),
                    "manual":false,
                    "title":v.map(|v|v.page_title()),
                    "loading":v.is_none_or(|v|v.loading),
                    "error":v.and_then(|v|v.last_error.as_deref())
                }));
            }
            BrowserReply::text(json!(rows).to_string())
        }));
    }
    if cmd.action == "_target" {
        return cx.update(|cx| {
            let n = cmd.args["tab_id"].as_u64().ok_or_else(missing_tab)?;
            let id = model.read(cx).tabs.find(&TabKind::Browser(n)).ok_or_else(missing_tab)?;
            if cx.global::<SharedWebContext>().owners.get(&id) != Some(&cmd.session_id) {
                return Err(manual_tab());
            }
            let view = workbench::browser_entity(id, cx).ok_or_else(unavailable)?;
            let view = view.read(cx);
            Ok(BrowserReply::text(
                json!({"stamp":target_stamp(view),"url":display_url(view.current_url())}).to_string(),
            ))
        });
    }
    let (id, n, created) = cx.update(|cx| {
        if !cmd.args["_target"].is_null() {
            let number = cmd.args["tab_id"].as_u64().ok_or_else(target_changed)?;
            let id = model.read(cx).tabs.find(&TabKind::Browser(number)).ok_or_else(target_changed)?;
            let view = workbench::browser_entity(id, cx).ok_or_else(target_changed)?;
            check_target(view.read(cx), &cmd.args["_target"])?;
        }
        select_tab(model, &cmd, cx)
    })?;
    if cmd.action == "close_tab" {
        cx.update(|cx| {
            model.update(cx, |m, cx| m.close_tabs(vec![id], cx));
            let shared = cx.global_mut::<SharedWebContext>();
            if shared.targets.get(&cmd.session_id) == Some(&id) {
                shared.targets.remove(&cmd.session_id);
            }
            shared.owners.remove(&id);
        });
        return Ok(BrowserReply::text(format!("Closed tab #{n}")));
    }
    if !created && matches!(cmd.action.as_str(), "navigate" | "back" | "forward" | "reload") {
        cx.update(|cx| {
            let Some(view) = workbench::browser_entity(id, cx) else {
                if cmd.action == "navigate" {
                    let url = cmd.args["url"].as_str().ok_or_else(unavailable)?.to_owned();
                    model.update(cx, |m, _| {
                        m.pending_browser_urls.insert(n, url);
                    });
                    return Ok(());
                }
                return Err(unavailable());
            };
            view.update(cx, |v, cx| {
                if cmd.action == "navigate" {
                    v.navigate_headless(cmd.args["url"].as_str().ok_or_else(unavailable)?.to_owned(), cx)
                } else {
                    v.history(&cmd.action, cx)
                }
            })
        })?;
    }
    if matches!(cmd.action.as_str(), "handoff" | "download_status") {
        return cx.update(|cx| {
            let view = workbench::browser_entity(id, cx).ok_or_else(unavailable)?;
            if cmd.action == "handoff" {
                view.update(cx, |v, cx| v.toggle_control(cx));
                return Ok(BrowserReply::text(manual_tab()));
            }
            Ok(BrowserReply::text(json!({"tab_id":n,"download":view.read(cx).downloads.status()}).to_string()))
        });
    }
    // 加载期间也可能先接管再交还，同一会话重新取得控制权不应恢复旧动作。
    let epoch = cx.update(|cx| workbench::browser_entity(id, cx).map_or(0, |view| view.read(cx).control_epoch));
    let view = ready(model, id, &cmd.session_id, epoch, cx).await?;
    if matches!(cmd.action.as_str(), "click" | "type" | "select" | "press_key" | "hover" | "scroll" | "eval_js")
        && cx.update(|cx| view.read(cx).needs_snapshot)
    {
        return Err(::djg_l10n::t!("交还控制后请先用 snapshot 重新读取页面，旧元素编号已失效。").into());
    }
    let verify = |cx: &App| -> Result<(), String> {
        if model.read(cx).tabs.get(id).is_none() {
            return Err(missing_tab());
        }
        let v = view.read(cx);
        if v.control_epoch != epoch || cx.global::<SharedWebContext>().owners.get(&id) != Some(&cmd.session_id) {
            return Err(manual_tab());
        }
        if denied_host(v.current_url(), &model.read(cx).core.config.get().permissions.deny).is_some() {
            return Err(::djg_l10n::t!("浏览器已阻止访问 {url}。";url:display_url(v.current_url())));
        }
        if let Some(err) = &v.last_error {
            return Err(err.clone());
        }
        Ok(())
    };
    if matches!(cmd.action.as_str(), "navigate" | "open_tab" | "switch_tab" | "back" | "forward" | "reload") {
        return Ok(cx.update(|cx| {
            BrowserReply::text(
                json!({"tab_id":n,"url":display_url(view.read(cx).current_url()),"title":view.read(cx).page_title()})
                    .to_string(),
            )
        }));
    }
    if cmd.action == "screenshot" && cmd.want_image {
        let (tx, rx) = oneshot::channel();
        cx.update(|cx| {
            verify(cx)?;
            let view = view.read(cx);
            check_target(view, &cmd.args["_target"])?;
            capture::start(view.webview.as_ref().ok_or_else(unavailable)?, tx)
        })?;
        let data = tokio::select! {
            r = rx => r.map_err(|_|unavailable())??,
            _ = cx.background_executor().timer(Duration::from_secs(10)) => return Err(unavailable()),
        };
        let image = cx.background_executor().spawn(async move { capture::encode(data) }).await?;
        cx.update(|cx| {
            verify(cx)?;
            check_target(view.read(cx), &cmd.args["_target"])
        })?;
        return Ok(BrowserReply::with_image(format!("Tab #{n}, {}×{} px", image.width, image.height), image));
    }
    if cmd.action == "screenshot" {
        cmd.action = "snapshot".into();
    }
    let wait = cmd.action == "wait_for";
    let timeout = if wait { cmd.args["timeout_ms"].as_u64().unwrap_or(5000) } else { 10000 };
    let deadline = Instant::now() + Duration::from_millis(timeout);
    let mut script = if cmd.action == "eval_js" {
        cmd.args["script"].as_str().ok_or_else(unavailable)?.to_owned()
    } else {
        let mut args = json!({"action":cmd.action,"control_epoch":epoch});
        for key in [
            "ref",
            "selector",
            "key",
            "text",
            "submit",
            "value",
            "direction",
            "amount",
            "clear",
            "offset",
            "url_contains",
            "state",
        ] {
            if let Some(value) = cmd.args.get(key) {
                args[key] = value.clone();
            }
        }
        format!("window.__djg_action ? window.__djg_action({args}) : ({{ok:false,error:'Browser helper missing'}})")
    };
    if !cmd.args["_target"]["document"].is_null() {
        let expected_url = cx.update(|cx| {
            let v = view.read(cx);
            check_target(v, &cmd.args["_target"])?;
            v.webview.as_ref().and_then(|wv| wv.url().ok()).ok_or_else(unavailable)
        })?;
        let expected_url = json!(expected_url);
        // 在 WebView 端再次核对地址，防止异步派发期间加载了另一个页面。
        script = format!("if (location.href !== {expected_url}) throw Error('Browser document changed');\n{script}");
    }
    let interaction = matches!(cmd.action.as_str(), "hover" | "click" | "type" | "select" | "press_key");
    let unconfirmed = |err: String| {
        if interaction || cmd.action == "eval_js" {
            ::djg_l10n::t!("动作已发出，页面状态尚未确认。请先检查结果，避免重复提交。{}", err)
        } else {
            err
        }
    };
    let timeout_error = || {
        if wait {
            ::djg_l10n::t!("等待页面元素或文字超时。").to_string()
        } else {
            ::djg_l10n::t!("脚本执行超时或页面无响应。").to_string()
        }
    };
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error());
        }
        let (tx, rx) = oneshot::channel();
        cx.update(|cx| {
            verify(cx)?;
            check_target(view.read(cx), &cmd.args["_target"])?;
            view.read(cx).eval_js(&script, tx);
            Ok::<(), String>(())
        })?;
        let raw = tokio::select! {
            r=rx=>r.map_err(|_|unconfirmed(unavailable()))?.map_err(unconfirmed)?,
            _=cx.background_executor().timer(remaining)=>return Err(unconfirmed(timeout_error())),
        };
        cx.update(|cx| verify(cx)).map_err(unconfirmed)?;
        if cmd.action == "eval_js" {
            if raw.trim().is_empty() {
                return Err(unconfirmed(::djg_l10n::t!("脚本未返回结果，请检查控制台日志。").into()));
            }
            return Ok(BrowserReply::text(raw));
        }
        let mut data = decode_result(&raw).map_err(unconfirmed)?;
        if data.get("ok") == Some(&Value::Bool(false)) {
            return Err(data["error"].as_str().map(str::to_owned).unwrap_or_else(unavailable));
        }
        if wait {
            match data.get("matched").and_then(Value::as_bool) {
                Some(false) => {
                    cx.background_executor().timer(remaining.min(Duration::from_millis(150))).await;
                    continue;
                }
                None => return Err(unavailable()),
                Some(true) => {}
            }
        }
        if interaction {
            cx.background_executor().timer(Duration::from_millis(120)).await;
            cx.update(|cx| verify(cx)).map_err(unconfirmed)?;
            if cx.update(|cx| view.read(cx).loading) {
                ready(model, id, &cmd.session_id, epoch, cx).await.map_err(unconfirmed)?;
                cx.update(|cx| verify(cx)).map_err(unconfirmed)?;
            }
        }
        if let Some(obj) = data.as_object_mut() {
            obj.insert("tab_id".into(), json!(n));
        }
        let text = data.to_string();
        djg_plugins::browser::check_action_payload(&cmd.action, &text)?;
        if cmd.action == "snapshot" {
            cx.update(|cx| view.update(cx, |v, _| v.needs_snapshot = false));
        }
        return Ok(BrowserReply::text(text));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Bounds, BrowserView, LogicalPosition, LogicalSize, Model, SharedWebContext, check_target, point, px, size,
        target_stamp, to_wry_rect,
    };
    use gpui_kit::AppContext as _;

    #[::gpui_kit::test]
    fn approval_target_rejects_old_document_and_reshared_tab(cx: &mut gpui_kit::TestAppContext) {
        use crate::testkit::{boot, open};
        let (rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let session = model.read_with(cx, |m, _| m.core.harness.new_session(rig.dir.clone()).unwrap());
        model.update(cx, |m, cx| m.select(Some(session.id.clone()), cx));
        cx.update(|cx| cx.set_global(SharedWebContext::new(model.clone(), rig.dir.join("browser"))));
        let (id, tab) = model.update(cx, |m, cx| m.open_browser(None, cx));
        let (_, view) = open(cx, |window, cx| cx.new(|cx| BrowserView::new(model.clone(), id, tab, None, window, cx)));
        view.update(cx, |v, cx| v.toggle_control(cx));
        let stamp = view.read_with(cx, |v, _| target_stamp(v));
        view.update(cx, |v, cx| {
            assert!(check_target(v, &stamp).is_ok());
            v.navigate_headless("https://example.test/next".into(), cx).unwrap();
            assert!(check_target(v, &stamp).is_err());
            let stamp = target_stamp(v);
            v.toggle_control(cx);
            v.toggle_control(cx);
            assert!(check_target(v, &stamp).is_err());
            assert!(v.needs_snapshot);
        });
    }

    #[::core::prelude::v1::test]
    fn to_wry_rect_对齐像素边界且钳制负值() {
        let rect = to_wry_rect(Bounds { origin: point(px(500.4), px(76.2)), size: size(px(419.6), px(743.8)) });
        assert_eq!(rect.position, LogicalPosition::new(500.0, 76.0).into());
        assert_eq!(rect.size, LogicalSize::new(420.0, 744.0).into());

        let clamped = to_wry_rect(Bounds { origin: point(px(-10.0), px(-5.0)), size: size(px(-3.0), px(120.4)) });
        assert_eq!(clamped.position, LogicalPosition::new(0.0, 0.0).into());
        assert_eq!(clamped.size, LogicalSize::new(0.0, 120.0).into());
    }
}
