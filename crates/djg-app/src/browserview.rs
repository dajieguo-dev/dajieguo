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

use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use djg_plugins::browser::snapshot_js::INIT_SCRIPT;
use djg_plugins::browser::{BrowserBackend, BrowserCommand, BrowserReply, normalize_url};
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
    let (tx, rx) = async_channel::unbounded::<BrowserRequest>();
    let browser_host = model.read(cx).core.browser.clone();
    browser_host.attach(Arc::new(BrowserChannel { tx }));

    let data_dir = browser_host.data_dir().clone();
    cx.set_global(SharedWebContext::new(model.clone(), data_dir));
    Root::register_plugin::<BrowserLayerPlugin>(cx, BrowserLayerPlugin::new);

    cx.spawn(async move |cx| {
        while let Ok(req) = rx.recv().await {
            let model = model.clone();
            let cmd = req.cmd;
            let reply = req.reply;
            cx.update(|cx| handle_command(model, cmd, reply, cx));
        }
    })
    .detach();
}

/// 共享的持久化 `WebContext`（Windows / Linux 共享 Cookie 与缓存目录）与全局模型引用。
struct SharedWebContext {
    model: Entity<Model>,
    #[allow(dead_code)]
    data_dir: PathBuf,
    context: WebContext,
}

impl SharedWebContext {
    fn new(model: Entity<Model>, data_dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&data_dir);
        let context = WebContext::new(Some(data_dir.clone()));
        Self { model, data_dir, context }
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
    UrlChanged(String),
    LoadStarted(String),
    LoadFinished(String),
}

pub struct BrowserView {
    tab_id: TabId,
    url_input: Entity<InputState>,
    current_url: String,
    page_title: String,
    loading: bool,
    agent_busy: bool,
    last_error: Option<String>,
    pending_url: Option<String>,
    webview: Option<WebView>,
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
            loading: false,
            agent_busy: false,
            last_error: None,
            pending_url: Some(start_url),
            webview: None,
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

    /// 导航到已规范化的 URL。
    pub fn navigate_to(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        self.current_url = url.clone();
        self.last_error = None;
        self.loading = url != DEFAULT_URL;
        self.url_input.update(cx, |s, cx| s.set_value(url.clone(), window, cx));
        if let Some(wv) = &self.webview {
            if let Err(e) = wv.load_url(&url) {
                self.last_error = Some(e.to_string());
                self.loading = false;
            }
        } else {
            self.pending_url = Some(url);
        }
        cx.notify();
    }

    /// 无窗口引用时（Agent 工具调用）更新目标 URL，由下一次挂载/渲染或已有 webview 直接加载。
    pub fn navigate_headless(&mut self, url: String, cx: &mut Context<Self>) -> Result<(), String> {
        self.current_url = url.clone();
        self.last_error = None;
        self.loading = url != DEFAULT_URL;
        if let Some(wv) = &self.webview {
            wv.load_url(&url).map_err(|e| e.to_string())?;
        } else {
            self.pending_url = Some(url);
        }
        cx.notify();
        Ok(())
    }

    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        if let Some(wv) = &self.webview {
            let _ = wv.go_back();
            cx.notify();
        }
    }

    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(wv) = &self.webview {
            let _ = wv.go_forward();
            cx.notify();
        }
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        if let Some(wv) = &self.webview {
            self.loading = true;
            let _ = wv.reload();
            cx.notify();
        }
    }

    pub fn open_external(&self, cx: &App) {
        if self.current_url != DEFAULT_URL {
            cx.open_url(&self.current_url);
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
            }
            ViewEvent::UrlChanged(url) => {
                self.current_url = url.clone();
                if url != DEFAULT_URL {
                    self.url_input.update(cx, |s, cx| s.set_value(url, window, cx));
                }
            }
            ViewEvent::LoadStarted(url) => {
                self.loading = true;
                if !url.is_empty() && url != DEFAULT_URL {
                    self.current_url = url.clone();
                    self.url_input.update(cx, |s, cx| s.set_value(url, window, cx));
                }
            }
            ViewEvent::LoadFinished(url) => {
                self.loading = false;
                if !url.is_empty() && url != DEFAULT_URL {
                    self.current_url = url.clone();
                    self.url_input.update(cx, |s, cx| s.set_value(url, window, cx));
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
        if self.webview.is_some() {
            return;
        }
        let rect = to_wry_rect(bounds);
        let initial = self.pending_url.take().unwrap_or_else(|| self.current_url.clone());
        let tx_title = self.events_tx.clone();
        let tx_load = self.events_tx.clone();
        let tx_nav = self.events_tx.clone();

        let builder = {
            let shared = cx.global_mut::<SharedWebContext>();
            WebViewBuilder::new_with_web_context(&mut shared.context)
                .with_url(&initial)
                .with_bounds(rect)
                .with_initialization_script(INIT_SCRIPT)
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
                    let lower = url.to_ascii_lowercase();
                    let allowed = url == DEFAULT_URL || lower.starts_with("http://") || lower.starts_with("https://");
                    if allowed {
                        let _ = tx_nav.try_send(ViewEvent::UrlChanged(url));
                    }
                    allowed
                })
        };

        match builder.build_as_child(window) {
            Ok(wv) => {
                self.webview = Some(wv);
                self.last_bounds = Some(bounds);
                self.last_viewport = Some(viewport);
                self.last_visible = Some(true);
            }
            Err(e) => {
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
            let _ = wv.set_visible(false);
            let _ = wv.focus_parent();
            self.last_visible = Some(false);
        }
    }

    /// 窗口关闭时释放原生 WebView，保留当前地址以便窗口重开时重新挂载。
    pub fn detach_webview(&mut self) {
        if let Some(wv) = self.webview.take() {
            let _ = wv.set_visible(false);
        }
        self.pending_url = Some(self.current_url.clone());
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
            let _ = wv.set_visible(true);
            self.last_visible = Some(true);
        }
    }
}

impl Drop for BrowserView {
    fn drop(&mut self) {
        if let Some(wv) = self.webview.take() {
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
                    .tooltip(::djg_l10n::t!("后退"))
                    .on_click(cx.listener(|this, _, _, cx| this.go_back(cx))),
            )
            .child(
                Button::new(("browser-forward", self.tab_id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::ArrowRight)
                    .tooltip(::djg_l10n::t!("前进"))
                    .on_click(cx.listener(|this, _, _, cx| this.go_forward(cx))),
            )
            .child(
                Button::new(("browser-reload", self.tab_id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::Redo2)
                    .tooltip(::djg_l10n::t!("刷新"))
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
            )
            .child(div().flex_1().min_w_0().child(Input::new(&self.url_input).xsmall()))
            .child(
                Button::new(("browser-open-ext", self.tab_id))
                    .ghost()
                    .xsmall()
                    .icon(IconName::ExternalLink)
                    .tooltip(::djg_l10n::t!("在系统浏览器中打开"))
                    .on_click(cx.listener(|this, _, _, cx| this.open_external(cx))),
            );

        let agent_bar = self.agent_busy.then(|| {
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
                .child(div().flex_1().text_xs().child(::djg_l10n::t!("Agent 正在操作此页面…")))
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
            .children(err_bar)
            .child(div().flex_1().min_h_0().min_w_0().w_full().child(host_canvas))
    }
}

// ---- Agent 指令分发 ---------------------------------------------------------------------------

fn find_browser_tab(model: &Entity<Model>, requested_id: Option<u64>, cx: &App) -> Option<(TabId, u64)> {
    let m = model.read(cx);
    if let Some(num) = requested_id {
        return m.tabs.list().iter().find_map(|t| match t.kind {
            TabKind::Browser(n) if n == num => Some((t.id, n)),
            _ => None,
        });
    }
    if let Some(t) = m.tabs.active()
        && let TabKind::Browser(n) = t.kind
    {
        return Some((t.id, n));
    }
    m.tabs.list().iter().rev().find_map(|t| match t.kind {
        TabKind::Browser(n) => Some((t.id, n)),
        _ => None,
    })
}

fn handle_command(
    model: Entity<Model>,
    cmd: BrowserCommand,
    reply: oneshot::Sender<Result<BrowserReply, String>>,
    cx: &mut App,
) {
    let tab_id_arg = cmd.args.get("tab_id").and_then(Value::as_u64);
    let action = cmd.action.as_str();

    match action {
        "list_tabs" => {
            let tabs: Vec<Value> = model
                .read(cx)
                .tabs
                .list()
                .iter()
                .filter_map(|t| {
                    let TabKind::Browser(num) = t.kind else { return None };
                    let (url, title) = workbench::browser_entity(t.id, cx)
                        .map(|e| {
                            let v = e.read(cx);
                            (v.current_url().to_string(), v.page_title().to_string())
                        })
                        .unwrap_or_default();
                    Some(json!({ "tab_id": num, "url": url, "title": title }))
                })
                .collect();
            let _ = reply.send(Ok(BrowserReply::text(serde_json::to_string_pretty(&tabs).unwrap_or_default())));
        }
        "open_tab" => {
            let url = cmd.args.get("url").and_then(Value::as_str).map(str::to_string);
            let (_, num) = model.update(cx, |m, cx| m.open_browser(url.clone(), cx));
            let _ = reply.send(Ok(BrowserReply::text(format!(
                "Opened browser tab #{num}{}",
                url.map(|u| format!(" at {u}")).unwrap_or_default()
            ))));
        }
        "close_tab" => {
            let Some((tab_id, num)) = find_browser_tab(&model, tab_id_arg, cx) else {
                let _ = reply.send(Err(::djg_l10n::t!("没有找到要关闭的浏览器标签。").to_string()));
                return;
            };
            model.update(cx, |m, cx| m.close_tabs(vec![tab_id], cx));
            let _ = reply.send(Ok(BrowserReply::text(format!("Closed browser tab #{num}."))));
        }
        "navigate" => {
            let Some(url) = cmd.args.get("url").and_then(Value::as_str).map(str::to_string) else {
                let _ = reply.send(Err(::djg_l10n::t!("缺少必填参数 `url`（字符串）").to_string()));
                return;
            };
            if let Some((tab_id, num)) = find_browser_tab(&model, tab_id_arg, cx)
                && let Some(view) = workbench::browser_entity(tab_id, cx)
            {
                let res = view.update(cx, |v, cx| v.navigate_headless(url.clone(), cx));
                match res {
                    Ok(()) => {
                        let _ = reply.send(Ok(BrowserReply::text(format!(
                            "Navigated tab #{num} to {url}. Call `snapshot` after it loads to inspect the page."
                        ))));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e));
                    }
                }
            } else {
                let (_, num) = model.update(cx, |m, cx| m.open_browser(Some(url.clone()), cx));
                let _ = reply.send(Ok(BrowserReply::text(format!(
                    "Opened browser tab #{num} at {url}. Call `snapshot` after it loads to inspect the page."
                ))));
            }
        }
        _ => {
            let Some((tab_id, _)) = find_browser_tab(&model, tab_id_arg, cx) else {
                let _ = reply
                    .send(Err(
                        ::djg_l10n::t!("当前没有打开的浏览器标签，请先调用 `navigate` 或 `open_tab`。").to_string()
                    ));
                return;
            };
            let Some(view) = workbench::browser_entity(tab_id, cx) else {
                let _ = reply.send(Err(::djg_l10n::t!("浏览器标签尚未完成渲染，请稍后重试。").to_string()));
                return;
            };
            run_on_view(view, cmd, reply, cx);
        }
    }
}

fn run_on_view(
    view: Entity<BrowserView>,
    cmd: BrowserCommand,
    reply: oneshot::Sender<Result<BrowserReply, String>>,
    cx: &mut App,
) {
    match cmd.action.as_str() {
        "back" => {
            view.update(cx, |v, cx| v.go_back(cx));
            let _ = reply.send(Ok(BrowserReply::text("Navigated back.")));
        }
        "forward" => {
            view.update(cx, |v, cx| v.go_forward(cx));
            let _ = reply.send(Ok(BrowserReply::text("Navigated forward.")));
        }
        "reload" => {
            view.update(cx, |v, cx| v.reload(cx));
            let _ = reply.send(Ok(BrowserReply::text("Reloaded page.")));
        }
        "snapshot" | "screenshot" => {
            let note = if cmd.action == "screenshot" {
                "Note: native bitmap screenshot capture is not yet available on this backend; returning DOM snapshot instead.\n\n"
            } else {
                ""
            };
            eval_and_reply(
                view,
                cmd.action,
                "window.__djg_snapshot ? window.__djg_snapshot() : JSON.stringify({ok:false,error:'snapshot helper missing'})"
                    .to_string(),
                reply,
                note.to_string(),
                cx,
            );
        }
        "console_logs" => {
            let clear = cmd.args.get("clear").and_then(Value::as_bool).unwrap_or(false);
            let script = format!("window.__djg_logs_read ? window.__djg_logs_read({clear}) : '[]'");
            eval_and_reply(view, cmd.action, script, reply, String::new(), cx);
        }
        "click" => {
            let target = cmd.args.get("ref").or_else(|| cmd.args.get("selector")).and_then(Value::as_str).unwrap_or("");
            let target_json = serde_json::to_string(target).unwrap_or_else(|_| "\"\"".into());
            let script = format!(
                "window.__djg_click ? window.__djg_click({target_json}) : JSON.stringify({{ok:false,error:'browser helper missing'}})"
            );
            eval_and_reply(view, cmd.action, script, reply, String::new(), cx);
        }
        "type" => {
            let target = cmd.args.get("ref").or_else(|| cmd.args.get("selector")).and_then(Value::as_str).unwrap_or("");
            let text = cmd.args.get("text").and_then(Value::as_str).unwrap_or("");
            let submit = cmd.args.get("submit").and_then(Value::as_bool).unwrap_or(false);
            let target_json = serde_json::to_string(target).unwrap_or_else(|_| "\"\"".into());
            let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
            let script = format!(
                "window.__djg_type ? window.__djg_type({target_json}, {text_json}, {submit}) : JSON.stringify({{ok:false,error:'browser helper missing'}})"
            );
            eval_and_reply(view, cmd.action, script, reply, String::new(), cx);
        }
        "select" => {
            let target = cmd.args.get("ref").or_else(|| cmd.args.get("selector")).and_then(Value::as_str).unwrap_or("");
            let val = cmd.args.get("value").and_then(Value::as_str).unwrap_or("");
            let target_json = serde_json::to_string(target).unwrap_or_else(|_| "\"\"".into());
            let val_json = serde_json::to_string(val).unwrap_or_else(|_| "\"\"".into());
            let script = format!(
                "window.__djg_select ? window.__djg_select({target_json}, {val_json}) : JSON.stringify({{ok:false,error:'browser helper missing'}})"
            );
            eval_and_reply(view, cmd.action, script, reply, String::new(), cx);
        }
        "press_key" => {
            let key = cmd.args.get("key").and_then(Value::as_str).unwrap_or("Enter");
            let key_json = serde_json::to_string(key).unwrap_or_else(|_| "\"Enter\"".into());
            let script = format!(
                "window.__djg_press_key ? window.__djg_press_key({key_json}) : JSON.stringify({{ok:false,error:'browser helper missing'}})"
            );
            eval_and_reply(view, cmd.action, script, reply, String::new(), cx);
        }
        "scroll" => {
            let dir = cmd.args.get("direction").and_then(Value::as_str).unwrap_or("down");
            let amount = cmd.args.get("amount").and_then(Value::as_u64).unwrap_or(500);
            let dir_json = serde_json::to_string(dir).unwrap_or_else(|_| "\"down\"".into());
            let script = format!(
                "window.__djg_scroll ? window.__djg_scroll({dir_json}, {amount}) : JSON.stringify({{ok:false,error:'browser helper missing'}})"
            );
            eval_and_reply(view, cmd.action, script, reply, String::new(), cx);
        }
        "eval_js" => {
            let Some(script) = cmd.args.get("script").and_then(Value::as_str) else {
                let _ = reply.send(Err(::djg_l10n::t!("缺少必填参数 `script`（字符串）").to_string()));
                return;
            };
            eval_and_reply(view, cmd.action, script.to_string(), reply, String::new(), cx);
        }
        "wait_for" => {
            let selector = cmd.args.get("selector").and_then(Value::as_str).map(str::to_string);
            let text = cmd.args.get("text").and_then(Value::as_str).map(str::to_string);
            let timeout_ms = cmd.args.get("timeout_ms").and_then(Value::as_u64).unwrap_or(5000).clamp(100, 15000);
            wait_for_impl(view, selector, text, timeout_ms, reply, cx);
        }
        other => {
            let _ = reply.send(Err(::djg_l10n::t!("未知的浏览器操作：{other}"; other: other)));
        }
    }
}

fn eval_and_reply(
    view: Entity<BrowserView>,
    action: String,
    script: String,
    reply: oneshot::Sender<Result<BrowserReply, String>>,
    prefix: String,
    cx: &mut App,
) {
    let (js_tx, js_rx) = oneshot::channel();
    view.update(cx, |v, cx| {
        v.set_agent_busy(true, cx);
        v.eval_js(&script, js_tx);
    });
    let view_done = view.clone();
    cx.spawn(async move |cx| {
        let timer = cx.background_executor().timer(Duration::from_secs(10));
        let res = tokio::select! {
            biased;
            r = js_rx => Some(r),
            _ = timer => None,
        };
        cx.update(|cx| {
            view_done.update(cx, |v, cx| v.set_agent_busy(false, cx));
        });
        match res {
            Some(Ok(Ok(val))) => {
                if let Err(err) = djg_plugins::browser::check_action_payload(&action, &val) {
                    let _ = reply.send(Err(err));
                } else {
                    let _ = reply.send(Ok(BrowserReply::text(format!("{prefix}{val}"))));
                }
            }
            Some(Ok(Err(e))) => {
                let _ = reply.send(Err(e));
            }
            _ => {
                let _ = reply.send(Err(::djg_l10n::t!("脚本执行超时或页面无响应。").to_string()));
            }
        }
    })
    .detach();
}

fn wait_for_impl(
    view: Entity<BrowserView>,
    selector: Option<String>,
    text: Option<String>,
    timeout_ms: u64,
    reply: oneshot::Sender<Result<BrowserReply, String>>,
    cx: &mut App,
) {
    let sel_js = serde_json::to_string(&selector.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    let text_js = serde_json::to_string(&text.unwrap_or_default()).unwrap_or_else(|_| "\"\"".into());
    let probe = format!(
        "(function(){{var s={sel_js},t={text_js};if(s&&document.querySelector(s))return 'found';if(t&&document.body&&(document.body.innerText||'').includes(t))return 'found';return 'pending';}})()"
    );
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    let probe = Rc::new(probe);
    cx.spawn(async move |cx| {
        view.update(cx, |v, cx| v.set_agent_busy(true, cx));
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                cx.update(|cx| view.update(cx, |v, cx| v.set_agent_busy(false, cx)));
                let _ = reply.send(Err(::djg_l10n::t!("等待页面元素或文字超时。").to_string()));
                return;
            }
            let (tx, rx) = oneshot::channel();
            let script = probe.clone();
            cx.update(|cx| {
                view.read(cx).eval_js(&script, tx);
            });
            let timer = cx.background_executor().timer(remaining);
            let matched = tokio::select! {
                biased;
                r = rx => matches!(r, Ok(Ok(res)) if res.contains("found")),
                _ = timer => {
                    cx.update(|cx| view.update(cx, |v, cx| v.set_agent_busy(false, cx)));
                    let _ = reply.send(Err(::djg_l10n::t!("等待页面元素或文字超时。").to_string()));
                    return;
                }
            };
            if matched {
                cx.update(|cx| view.update(cx, |v, cx| v.set_agent_busy(false, cx)));
                let _ = reply.send(Ok(BrowserReply::text("Condition matched.")));
                return;
            }
            let sleep_for =
                deadline.saturating_duration_since(std::time::Instant::now()).min(Duration::from_millis(200));
            if sleep_for.is_zero() {
                cx.update(|cx| view.update(cx, |v, cx| v.set_agent_busy(false, cx)));
                let _ = reply.send(Err(::djg_l10n::t!("等待页面元素或文字超时。").to_string()));
                return;
            }
            cx.background_executor().timer(sleep_for).await;
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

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
