//! 授权拖拽助手。
//!
//! 屏幕录制、辅助功能两项授权要在「系统设置 → 隐私与安全性」的列表里给辅助程序打勾。列表里有时找不到它
//! （系统没有登记、或者被一堆相似的名字埋住），用户就卡在这一步。所以点「授权…」打开系统设置的时候，
//! 顺手在系统设置窗口的下方浮出一个小窗，里面是要授权的 App 的图标：直接把它拖进上面的列表就加进去了，
//! 不用再找；列表里已经有它的话，照常在列表里点开关就行。
//!
//! 要授权的 App 是辅助程序自己（正式安装时它是 .app 包）；开发时直接跑的可执行文件没有自己的身份，
//! 授权算在启动它的 App（终端、编辑器）头上，那就把那一个放进小窗。
//!
//! 小窗属于辅助进程自己，不抢焦点，跟着系统设置的窗口走；
//! 授权成功、系统设置关掉、用户点「完成」，或者一直没人理（十分钟）就自己消失。

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use block2::RcBlock;
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowListExcludeDesktopElements,
    kCGWindowListOptionOnScreenOnly, kCGWindowOwnerPID,
};
use djg_computer::proto::Permission;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBackingStoreType, NSButton, NSColor, NSCursor, NSDragOperation, NSDraggingContext, NSDraggingItem,
    NSDraggingSession, NSDraggingSource, NSEvent, NSFloatingWindowLevel, NSFont, NSImage, NSImageView, NSLineBreakMode,
    NSPanel, NSRunningApplication, NSScreen, NSTextField, NSVisualEffectBlendingMode, NSVisualEffectMaterial,
    NSVisualEffectState, NSVisualEffectView, NSWindowCollectionBehavior, NSWindowStyleMask, NSWorkspace,
};
use objc2_foundation::{NSArray, NSFileManager, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSTimer, NSURL};

use crate::display::Rect;
use crate::perms;

const SETTINGS_BUNDLE_ID: &str = "com.apple.systempreferences";
const PANEL_W: f64 = 540.0;
const ICON: f64 = 56.0;
const PAD: f64 = 16.0;
const DONE_W: f64 = 64.0;
const DONE_H: f64 = 28.0;
const TEXT_X: f64 = PAD + ICON + 14.0;
const TEXT_W: f64 = PANEL_W - TEXT_X - 12.0 - DONE_W - PAD;
const TITLE_H: f64 = 18.0;
/// 说明文字一行多高，最多占几行：译文再长也不能把小窗撑得比系统设置还高。
const HINT_LINE_H: f64 = 16.0;
const HINT_MAX_H: f64 = HINT_LINE_H * 5.0;
/// 小窗和系统设置窗口之间的空隙。
const GAP: f64 = 10.0;
/// 多久没人理就自己收起来。
const MAX_OPEN: Duration = Duration::from_secs(10 * 60);
/// 系统设置的窗口消失多久（轮询的次数，每次 0.4 秒）才收起来：窗口切换的瞬间可能短暂查不到。
const MISSING_TICKS: u32 = 8;

// ---------------------------------------------------------------- 把任务交给主线程

// SAFETY: 参数都是有效对象，返回值按系统接口约定的引用规则处理。
unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(queue: *const c_void, context: *mut c_void, work: extern "C" fn(*mut c_void));
}

/// 在主线程上排队执行：界面只能在主线程上动，而请求是在 socket 服务线程里处理的。
fn on_main(work: impl FnOnce() + Send + 'static) {
    extern "C" fn run(context: *mut c_void) {
        // SAFETY: context 来自下面的 Box::into_raw，且只会被执行一次。
        let work = unsafe { Box::from_raw(context.cast::<Box<dyn FnOnce() + Send>>()) };
        work();
    }
    let work: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(work));
    // SAFETY: 主队列一直存在；run 与 context 配套。
    unsafe { dispatch_async_f(&raw const _dispatch_main_q, Box::into_raw(work).cast(), run) };
}

// ---------------------------------------------------------------- 可以拖出去的图标

struct IconState {
    /// 拖出去的东西：要授权的 App 的 .app 包。
    url: Retained<NSURL>,
    /// 这一次按下之后是不是已经开始拖了（拖动过程中会不断收到 mouseDragged，只在第一次开始）。
    dragging: Cell<bool>,
}

define_class!(
    /// 要授权的 App 的图标：按住拖出去，拖的就是这个 .app，丢进系统设置的列表里就是授权对象。
    #[unsafe(super(NSImageView))]
    #[thread_kind = MainThreadOnly]
    #[name = "DjgAssistIcon"]
    #[ivars = IconState]
    struct AssistIcon;

    impl AssistIcon {
        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, _event: &NSEvent) {
            self.ivars().dragging.set(false);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            if !self.ivars().dragging.replace(true) {
                self.begin_drag(event);
            }
        }

        /// 小窗不是前台窗口时，第一下点击也算数，不然得先点一下再拖。
        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        /// 鼠标移到图标上变成张开的手：告诉用户它能拖。
        #[unsafe(method(resetCursorRects))]
        fn reset_cursor_rects(&self) {
            self.addCursorRect_cursor(self.bounds(), &NSCursor::openHandCursor());
        }

        /// 小窗可以按住背景挪动，但按在图标上是拖出去，不是挪窗口。
        #[unsafe(method(mouseDownCanMoveWindow))]
        fn mouse_down_can_move_window(&self) -> bool {
            false
        }
    }

    // SAFETY: 参数都是有效对象，返回值按系统接口约定的引用规则处理。
    unsafe impl NSObjectProtocol for AssistIcon {}

    // SAFETY: 参数都是有效对象，返回值按系统接口约定的引用规则处理。
    unsafe impl NSDraggingSource for AssistIcon {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn source_operation_mask(&self, _session: &NSDraggingSession, _context: NSDraggingContext) -> NSDragOperation {
            // 系统设置收的是哪一种，我们都给得出
            NSDragOperation::Copy | NSDragOperation::Link | NSDragOperation::Generic
        }
    }
);

impl AssistIcon {
    fn new(mtm: MainThreadMarker, frame: NSRect, url: Retained<NSURL>, image: &NSImage) -> Retained<Self> {
        let this = mtm.alloc::<Self>().set_ivars(IconState { url, dragging: Cell::new(false) });
        // SAFETY: NSView 的指定初始化方法。
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        this.setImage(Some(image));
        this
    }

    fn begin_drag(&self, event: &NSEvent) {
        let url = &self.ivars().url;
        let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), ProtocolObject::from_ref(&**url));
        if let Some(image) = self.image() {
            let image: &AnyObject = &image;
            // SAFETY: contents 可以是 NSImage。
            unsafe { item.setDraggingFrame_contents(self.bounds(), Some(image)) };
        } else {
            item.setDraggingFrame(self.bounds());
        }
        let items = NSArray::from_slice(&[&*item]);
        let _session = self.beginDraggingSessionWithItems_event_source(&items, event, ProtocolObject::from_ref(self));
    }
}

// ---------------------------------------------------------------- 小窗

struct Assist {
    panel: Retained<NSPanel>,
    icon_view: Retained<AssistIcon>,
    title: Retained<NSTextField>,
    hint: Retained<NSTextField>,
    done: Retained<NSButton>,
    timer: Retained<NSTimer>,
    /// 小窗现在的高度：跟着说明文字的行数走（各种语言的译文长短差很多）。
    height: f64,
    /// 要授权的 App 在系统设置列表里显示的名字。
    app_name: String,
    permission: Permission,
    opened: Instant,
    /// 见过系统设置的窗口：之后它消失才说明用户关掉了系统设置。
    seen_settings: bool,
    missing: u32,
    /// 我们上一次摆放的位置：现在的位置对不上，就是用户自己挪过了，别再替他挪回去。
    placed: Option<NSPoint>,
    moved_by_user: bool,
}

thread_local! {
    /// 只在主线程上用。
    static ASSIST: RefCell<Option<Assist>> = const { RefCell::new(None) };
}

/// 要授权的 App 的 .app 包：本进程自己住在 .app 里就是它（`X.app/Contents/MacOS/可执行文件`）。
/// 否则是开发时直接跑的可执行文件，系统把授权记在启动它的 App 头上：沿着父进程往上找第一个住在 .app 里的，
/// 取它最外层的 .app（编辑器的终端进程住在编辑器的 `Frameworks/xxx Helper.app` 里，认的是最外面的编辑器）。
fn target_app() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    if let Some(app) = own_app_bundle(&exe) {
        return Some(app);
    }
    let mut pid = i32::try_from(std::process::id()).ok()?;
    for _ in 0..64 {
        pid = parent_pid(pid)?;
        if pid <= 1 {
            return None;
        }
        let path = process_path(pid)?;
        if let Some(bundle) = outer_app_bundle(&path) {
            return Some(bundle);
        }
    }
    None
}

fn own_app_bundle(exe: &std::path::Path) -> Option<PathBuf> {
    exe.ancestors().nth(3).filter(|p| p.extension().is_some_and(|e| e == "app")).map(PathBuf::from)
}

fn outer_app_bundle(path: &str) -> Option<PathBuf> {
    path.find(".app/").map(|end| PathBuf::from(&path[..end + ".app".len()]))
}

fn parent_pid(pid: i32) -> Option<i32> {
    // SAFETY: proc_bsdinfo 全是整数字段，清零是合法的值；缓冲区大小就是结构体的大小。
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    (got == size).then_some(info.pbi_ppid as i32)
}

fn process_path(pid: i32) -> Option<String> {
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: 缓冲区有效，长度如实传入。
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    buf.truncate(usize::try_from(len).ok().filter(|n| *n > 0)?);
    String::from_utf8(buf).ok()
}

/// 在系统设置旁边显示拖拽助手（已经显示着就换成这一项授权的说明，并拉到最前）。
/// 可以在任何线程调用；找不到要授权的 App（比如在没有图形界面的会话里）时什么也不做。
pub fn show(permission: Permission) {
    on_main(move || {
        let Some(mtm) = MainThreadMarker::new() else { return };
        ASSIST.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_none() {
                *slot = Assist::open(mtm, permission);
            }
            if let Some(assist) = slot.as_mut() {
                assist.refresh(mtm, permission);
            }
        });
    });
}

impl Assist {
    fn open(mtm: MainThreadMarker, permission: Permission) -> Option<Assist> {
        let bundle = target_app()?;
        let path = NSString::from_str(bundle.to_str()?);
        // 系统设置的列表里显示的是本地化之后的名字（Finder 里看到的那个），不一定等于文件名
        let shown = NSFileManager::defaultManager().displayNameAtPath(&path).to_string();
        let app_name = shown.strip_suffix(".app").unwrap_or(&shown).to_string();
        let url = NSURL::fileURLWithPath(&path);
        let icon = NSWorkspace::sharedWorkspace().iconForFile(&path);
        // 系统给的图标默认只有 32 点，图片视图又只缩小、不放大
        icon.setSize(NSSize::new(ICON, ICON));

        let height = ICON + 2.0 * PAD;
        let bounds = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(PANEL_W, height));
        let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
        let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
            mtm.alloc(),
            bounds,
            style,
            NSBackingStoreType::Buffered,
            false,
        );
        // SAFETY: 我们自己持有这个窗口，关闭时不要再替我们释放一次。
        unsafe { panel.setReleasedWhenClosed(false) };
        panel.setFloatingPanel(true);
        panel.setLevel(NSFloatingWindowLevel);
        // 辅助进程永远不是前台应用，面板默认会在这时候藏起来
        panel.setHidesOnDeactivate(false);
        panel.setBecomesKeyOnlyIfNeeded(true);
        panel.setOpaque(false);
        panel.setBackgroundColor(Some(&NSColor::clearColor()));
        panel.setHasShadow(true);
        panel.setMovableByWindowBackground(true);
        panel.setCollectionBehavior(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );

        // 半透明的圆角底板
        // SAFETY: NSView 的指定初始化方法。
        let backdrop: Retained<NSVisualEffectView> =
            unsafe { msg_send![mtm.alloc::<NSVisualEffectView>(), initWithFrame: bounds] };
        backdrop.setMaterial(NSVisualEffectMaterial::Popover);
        backdrop.setBlendingMode(NSVisualEffectBlendingMode::BehindWindow);
        backdrop.setState(NSVisualEffectState::Active);
        backdrop.setWantsLayer(true);
        // SAFETY: 开了 wantsLayer 之后 layer 是 CALayer，这两个属性它都有。
        unsafe {
            let layer: Option<Retained<AnyObject>> = msg_send![&*backdrop, layer];
            if let Some(layer) = layer {
                let _: () = msg_send![&*layer, setCornerRadius: 16.0_f64];
                let _: () = msg_send![&*layer, setMasksToBounds: true];
            }
        }
        panel.setContentView(Some(&backdrop));

        // 各个控件的位置都由 relayout 按文字的高度排，这里只管建出来
        let icon_view = AssistIcon::new(mtm, NSRect::ZERO, url, &icon);
        icon_view.setToolTip(Some(&NSString::from_str(::djg_l10n::t!("按住拖到系统设置的列表里"))));
        backdrop.addSubview(&icon_view);

        let title = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        title.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
        title.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        backdrop.addSubview(&title);

        let hint = NSTextField::wrappingLabelWithString(&NSString::from_str(""), mtm);
        hint.setFont(Some(&NSFont::systemFontOfSize(12.0)));
        hint.setTextColor(Some(&NSColor::secondaryLabelColor()));
        hint.setMaximumNumberOfLines((HINT_MAX_H / HINT_LINE_H) as isize);
        backdrop.addSubview(&hint);

        // 「完成」直接关小窗；close 不带参数也能当按钮的动作
        let target: &AnyObject = &panel;
        // SAFETY: target 与 action 配套：NSWindow 响应 close。
        let done = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(::djg_l10n::t!("完成")),
                Some(target),
                Some(sel!(close)),
                mtm,
            )
        };
        backdrop.addSubview(&done);

        // 每 0.4 秒看一眼：跟着系统设置的窗口走、授权成功就收起来
        let block = RcBlock::new(|_timer: NonNull<NSTimer>| tick());
        // SAFETY: block 不借用任何东西；定时器挂在主线程的 run loop 上。
        let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.4, true, &block) };

        Some(Assist {
            panel,
            icon_view,
            title,
            hint,
            done,
            timer,
            height,
            app_name,
            permission,
            opened: Instant::now(),
            seen_settings: false,
            missing: 0,
            placed: None,
            moved_by_user: false,
        })
    }

    /// 换成这一项授权的说明，摆到系统设置旁边，拉到最前。
    fn refresh(&mut self, mtm: MainThreadMarker, permission: Permission) {
        self.permission = permission;
        self.seen_settings = false;
        self.missing = 0;
        self.moved_by_user = false;
        self.placed = None;
        self.title.setStringValue(&NSString::from_str(&::djg_l10n::t!("授权「{}」", permission.label())));
        self.hint.setStringValue(&NSString::from_str(&::djg_l10n::t!(
            "列表里没有「{}」？\n把左边的图标拖进去，再打开开关。",
            self.app_name
        )));
        self.relayout();
        self.opened = Instant::now();
        self.place(mtm, settings_window());
        self.panel.orderFrontRegardless();
    }

    /// 按说明文字的行数决定小窗多高，并把各个控件在竖直方向上居中摆好。
    fn relayout(&mut self) {
        let fit = self.hint.sizeThatFits(NSSize::new(TEXT_W, 1000.0));
        let (height, hint_h, title_y) = relayout_metrics(fit.height);
        self.height = height;

        let rect = |x: f64, y: f64, w: f64, h: f64| NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
        self.title.setFrame(rect(TEXT_X, title_y, TEXT_W, TITLE_H));
        self.hint.setFrame(rect(TEXT_X, title_y - 4.0 - hint_h, TEXT_W, hint_h));
        self.icon_view.setFrame(rect(PAD, (self.height - ICON) / 2.0, ICON, ICON));
        self.done.setFrame(rect(PANEL_W - PAD - DONE_W, (self.height - DONE_H) / 2.0, DONE_W, DONE_H));
    }

    fn granted(&self) -> bool {
        match self.permission {
            Permission::ScreenRecording => perms::screen_recording(),
            Permission::Accessibility => perms::accessibility(),
        }
    }

    /// 摆在系统设置窗口的正下方；下面放不下就放上面，再不行盖在它的底部。找不到系统设置就放在屏幕底部中间。
    fn place(&mut self, mtm: MainThreadMarker, window: Option<Rect>) {
        if self.moved_by_user {
            return;
        }
        let screens = NSScreen::screens(mtm);
        let primary_h = screens.iter().next().map_or(0.0, |s| s.frame().size.height);
        // Cocoa 的坐标原点在主屏左下角、y 向上；窗口列表的坐标原点在左上角、y 向下。统一换成后者来算。
        let to_top_left = |r: NSRect| Rect {
            x: r.origin.x,
            y: primary_h - (r.origin.y + r.size.height),
            w: r.size.width,
            h: r.size.height,
        };
        let center = window.map(|w| (w.x + w.w / 2.0, w.y + w.h / 2.0));
        let visible = screens
            .iter()
            .map(|s| to_top_left(s.visibleFrame()))
            .find(|v| center.is_some_and(|(cx, cy)| v.contains(cx, cy)))
            .or_else(|| screens.iter().next().map(|s| to_top_left(s.visibleFrame())));
        let Some(visible) = visible else { return };

        let (x, y) = panel_position_top_left(window, visible, PANEL_W, self.height);
        let origin = NSPoint::new(x, primary_h - (y + self.height));
        self.panel.setFrame_display(NSRect::new(origin, NSSize::new(PANEL_W, self.height)), true);
        self.panel.invalidateShadow();
        // 系统可能把窗口再夹进屏幕里，记下实际的位置
        self.placed = Some(self.panel.frame().origin);
    }

    fn close(&mut self) {
        self.timer.invalidate();
        self.panel.orderOut(None);
        self.panel.close();
    }
}

/// 定时检查：该收就收，不该收就跟着系统设置的窗口走。
fn tick() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    ASSIST.with(|cell| {
        let mut slot = cell.borrow_mut();
        let Some(assist) = slot.as_mut() else { return };

        // 用户点了「完成」
        let finished = !assist.panel.isVisible()
            || assist.granted()
            || assist.opened.elapsed() > MAX_OPEN
            || (assist.seen_settings && assist.missing >= MISSING_TICKS);
        if finished {
            assist.close();
            *slot = None;
            return;
        }

        if let Some(placed) = assist.placed {
            let now = assist.panel.frame().origin;
            if (now.x - placed.x).abs() > 2.0 || (now.y - placed.y).abs() > 2.0 {
                assist.moved_by_user = true;
            }
        }
        match settings_window() {
            Some(window) => {
                assist.seen_settings = true;
                assist.missing = 0;
                assist.place(mtm, Some(window));
            }
            None => {
                assist.missing += 1;
                if !assist.seen_settings {
                    // 系统设置还没出来（或者永远不会出来）：先放在屏幕底部，出来之后再跟过去
                    assist.place(mtm, None);
                }
            }
        }
    });
}

// ---------------------------------------------------------------- 找系统设置的窗口

/// 系统设置主窗口的位置：全局坐标（主显示器左上角为原点）、单位是点。
/// 窗口列表里的位置和大小不需要任何授权就能读到。
fn settings_window() -> Option<Rect> {
    let pids: Vec<i32> =
        NSRunningApplication::runningApplicationsWithBundleIdentifier(&NSString::from_str(SETTINGS_BUNDLE_ID))
            .iter()
            .map(|app| app.processIdentifier())
            .collect();
    if pids.is_empty() {
        return None;
    }
    let windows =
        copy_window_info(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID)?;
    // SAFETY: 这几个键是系统导出的常量字符串。
    let (pid_key, layer_key, bounds_key) = unsafe {
        (
            CFString::wrap_under_get_rule(kCGWindowOwnerPID),
            CFString::wrap_under_get_rule(kCGWindowLayer),
            CFString::wrap_under_get_rule(kCGWindowBounds),
        )
    };
    let mut best: Option<Rect> = None;
    for item in windows.iter() {
        // SAFETY: 数组里装的都是窗口信息字典；get 规则会自己再加一次引用。
        let info: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(*item as CFDictionaryRef) };
        let number = |key: &CFString| info.find(key).and_then(|v| v.downcast::<CFNumber>());
        let Some(pid) = number(&pid_key).and_then(|n| n.to_i32()) else { continue };
        // 层级 0 是普通窗口；菜单、浮层在更高的层级
        if !pids.contains(&pid) || number(&layer_key).and_then(|n| n.to_i32()) != Some(0) {
            continue;
        }
        let Some(bounds) = info.find(&bounds_key).filter(|v| v.instance_of::<CFDictionary>()) else { continue };
        // SAFETY: 刚确认过它是字典。
        let bounds: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(bounds.as_CFTypeRef() as CFDictionaryRef) };
        let field = |name: &str| {
            bounds.find(CFString::new(name)).and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_f64())
        };
        let (Some(x), Some(y), Some(w), Some(h)) = (field("X"), field("Y"), field("Width"), field("Height")) else {
            continue;
        };
        // 主窗口才有这么大；更小的是弹窗、提示条
        if w < 300.0 || h < 200.0 {
            continue;
        }
        if best.is_none_or(|b| w * h > b.w * b.h) {
            best = Some(Rect { x, y, w, h });
        }
    }
    best
}

/// 由说明文字原始拟合高度算（小窗总高、说明区高度、标题框 y），坐标系 y 向上。
fn relayout_metrics(hint_fit_height: f64) -> (f64, f64, f64) {
    let hint_h = hint_fit_height.ceil().clamp(HINT_LINE_H, HINT_MAX_H);
    let content_h = TITLE_H + 4.0 + hint_h;
    let height = (content_h + 2.0 * PAD).max(ICON + 2.0 * PAD);
    let title_y = height - (height - content_h) / 2.0 - TITLE_H;
    (height, hint_h, title_y)
}

/// 计算小窗左上角坐标（主屏左上角为原点、y 向下）。优先放系统设置下方，其次上方，再不行盖在底部。
fn panel_position_top_left(window: Option<Rect>, visible: Rect, panel_w: f64, height: f64) -> (f64, f64) {
    match window {
        Some(w) => {
            let width = panel_w.min(visible.w);
            let x = (w.x + (w.w - width) / 2.0).clamp(visible.x, visible.x + visible.w - width);
            let below = w.y + w.h + GAP;
            let above = w.y - GAP - height;
            let y = if below + height <= visible.y + visible.h {
                below
            } else if above >= visible.y {
                above
            } else {
                (visible.y + visible.h - height - GAP).min(w.y + w.h - height - GAP)
            };
            (x, y)
        }
        None => (visible.x + (visible.w - panel_w) / 2.0, visible.y + visible.h - height - 24.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 自身_app_包路径定位() {
        assert_eq!(
            own_app_bundle(std::path::Path::new("/Applications/大结果 Computer.app/Contents/MacOS/dajieguo-computer")),
            Some(PathBuf::from("/Applications/大结果 Computer.app"))
        );
        assert_eq!(own_app_bundle(std::path::Path::new("/tmp/plain-bin")), None);
        assert_eq!(own_app_bundle(std::path::Path::new("/tmp/Foo.app")), None);
        assert_eq!(own_app_bundle(std::path::Path::new("/tmp/Foo.app/Contents")), None);
        assert_eq!(
            own_app_bundle(std::path::Path::new("/Foo.app/Contents/MacOS/Bar.app/Contents/MacOS/bar")),
            Some(PathBuf::from("/Foo.app/Contents/MacOS/Bar.app"))
        );
    }

    #[test]
    fn 外层_app_路径提取() {
        assert_eq!(
            outer_app_bundle("/Applications/Editor.app/Contents/Frameworks/Helper.app/Contents/MacOS/helper"),
            Some(PathBuf::from("/Applications/Editor.app"))
        );
        assert_eq!(
            outer_app_bundle("/Applications/Terminal.app/Contents/MacOS/Terminal"),
            Some(PathBuf::from("/Applications/Terminal.app"))
        );
        assert_eq!(outer_app_bundle("/usr/bin/zsh"), None);
        assert_eq!(outer_app_bundle("/Applications/Tool.app"), None);
        assert_eq!(outer_app_bundle("/tmp/.app/hidden"), Some(PathBuf::from("/tmp/.app")));
    }

    #[test]
    fn relayout_metrics_行高夹取与小窗总高() {
        // HINT_LINE_H=16，TITLE_H=18，PAD=16，ICON=56 → 最小高度 ICON+2*PAD=88
        let (h1, hh1, ty1) = relayout_metrics(1.0);
        assert_eq!((h1, hh1), (88.0, 16.0));
        assert!((ty1 - (88.0 - 25.0 - 18.0)).abs() < 1e-9);
        // 单行正好 16，ceil 不改变
        assert_eq!(relayout_metrics(16.0), (h1, hh1, ty1));
        // 非整数高度向上取整
        assert_eq!(relayout_metrics(16.2).1, 17.0);
        // 两行：content=54，总高仍被 88 下限兜底
        let (h2, hh2, _) = relayout_metrics(32.0);
        assert_eq!((h2, hh2), (88.0, 32.0));
        // 超长文本封顶在 HINT_MAX_H=80：content=102，height=max(134,88)=134
        let (h_max, hh_max, ty_max) = relayout_metrics(1000.0);
        assert_eq!((h_max, hh_max), (134.0, 80.0));
        assert!((ty_max - 100.0).abs() < 1e-9);
        // 非正高度也夹到最小行高
        assert_eq!(relayout_metrics(-5.0), (h1, hh1, ty1));
    }

    #[test]
    fn panel_position_优先下方再上方再覆盖底部() {
        let visible = Rect { x: 0.0, y: 0.0, w: 1440.0, h: 900.0 };
        let height = 120.0;
        // 下方空间充足：水平居中于窗口（100 + (800-540)/2 = 230），y = 100 + 400 + 10 = 510
        let win = Some(Rect { x: 100.0, y: 100.0, w: 800.0, h: 400.0 });
        assert_eq!(panel_position_top_left(win, visible, PANEL_W, height), (230.0, 510.0));

        // 下方放不下但上方够：y = above = 700 - 10 - 120 = 570
        let low_win = Some(Rect { x: 100.0, y: 700.0, w: 800.0, h: 150.0 });
        assert_eq!(panel_position_top_left(low_win, visible, PANEL_W, height), (230.0, 570.0));

        // 上下都放不下：盖在底部，取屏幕内与窗口底部两种候选的较小 y
        let tall_win = Some(Rect { x: 100.0, y: 100.0, w: 800.0, h: 700.0 });
        let (x, y) = panel_position_top_left(tall_win, visible, PANEL_W, height);
        assert_eq!(x, 230.0);
        assert_eq!(y, (900.0_f64 - 120.0 - 10.0).min(800.0 - 120.0 - 10.0));
    }

    #[test]
    fn panel_position_水平夹取与副屏可见区与兜底位置() {
        let visible = Rect { x: -1440.0, y: -50.0, w: 1440.0, h: 800.0 };
        let height = 100.0;
        // 窗口贴着副屏最左边，水平位置被夹到 visible.x
        let left_win = Some(Rect { x: -1500.0, y: 50.0, w: 200.0, h: 200.0 });
        assert_eq!(panel_position_top_left(left_win, visible, PANEL_W, height).0, -1440.0);
        // 窗口超出副屏右边缘，水平位置被夹到 visible 右边界内
        let right_win = Some(Rect { x: -10.0, y: 50.0, w: 400.0, h: 200.0 });
        assert_eq!(panel_position_top_left(right_win, visible, PANEL_W, height).0, -1440.0 + 1440.0 - PANEL_W);
        // 无窗口时放在可见区底部中间偏上 24 点
        let (x, y) = panel_position_top_left(None, visible, PANEL_W, height);
        assert!((x - (-1440.0 + (1440.0 - PANEL_W) / 2.0)).abs() < 1e-9);
        assert!((y - (-50.0 + 800.0 - height - 24.0)).abs() < 1e-9);
        // 可见区比小窗窄时也不 panic（clamp 的 min <= max 成立）
        let narrow = Rect { x: 0.0, y: 0.0, w: 300.0, h: 600.0 };
        let (nx, _) =
            panel_position_top_left(Some(Rect { x: -100.0, y: 0.0, w: 50.0, h: 50.0 }), narrow, PANEL_W, height);
        assert_eq!(nx, 0.0);
    }

    #[test]
    fn 系统设置窗口查询_只读且尺寸过滤一致() {
        if let Some(r) = settings_window() {
            assert!(r.w >= 300.0 && r.h >= 200.0);
        }
    }
}
