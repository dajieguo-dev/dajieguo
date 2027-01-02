//! 执行一个电脑操作（`run`）：解析参数 → 动手 → 按需附上截图或界面快照。

use std::thread::sleep;
use std::time::{Duration, Instant};

use base64::Engine;
use djg_computer::proto::{ImageData, RunResult, code};
use serde_json::Value;

use crate::apps::{self, AppInfo};
use crate::ax::{self, Ax};
use crate::capture::{self, CaptureError};
use crate::display::{self, Display, Rect};
use crate::input::{self, Button};
use crate::perms;

/// 动作做完后等界面稳定一会儿再去看。
const SETTLE: Duration = Duration::from_millis(450);

/// 最前面或桌面可见是这些应用时不截图、不读界面：里面是密码和密钥，不该进模型的上下文。
pub(crate) const PRIVATE_APPS: [&str; 8] = [
    "com.1password.1password",
    "com.agilebits.onepassword7",
    "com.agilebits.onepassword-osx",
    "com.apple.keychainaccess",
    "com.apple.passwords",
    "com.bitwarden.desktop",
    "org.keepassxc.keepassxc",
    "com.lastpass.lastpass",
];

pub struct ActionError {
    pub code: &'static str,
    pub message: String,
}

type Res<T> = Result<T, ActionError>;

fn err(code: &'static str, message: impl Into<String>) -> ActionError {
    ActionError { code, message: message.into() }
}

fn bad(message: impl Into<String>) -> ActionError {
    err(code::BAD_REQUEST, message)
}

fn failed(message: impl Into<String>) -> ActionError {
    err(code::FAILED, message)
}

fn blocked(message: impl Into<String>) -> ActionError {
    err(code::BLOCKED, message)
}

fn need_screen() -> ActionError {
    err(code::NEED_SCREEN_RECORDING, ::djg_l10n::t!("辅助程序没有「屏幕录制」权限"))
}

fn need_ax() -> ActionError {
    err(code::NEED_ACCESSIBILITY, ::djg_l10n::t!("辅助程序没有「辅助功能」权限"))
}

fn require_screen() -> Res<()> {
    if perms::screen_recording() { Ok(()) } else { Err(need_screen()) }
}

fn require_ax() -> Res<()> {
    if perms::accessibility() { Ok(()) } else { Err(need_ax()) }
}

fn map_capture(e: CaptureError) -> ActionError {
    match e {
        CaptureError::Permission => need_screen(),
        CaptureError::Failed(m) => failed(::djg_l10n::t!("截屏失败：{m}"; m: m)),
    }
}

fn is_private(app: &AppInfo) -> bool {
    app.bundle_id.as_deref().is_some_and(|b| PRIVATE_APPS.contains(&b.to_lowercase().as_str()))
}

fn private_note(app: &AppInfo) -> String {
    ::djg_l10n::t!(
        "最前面是「{}」，里面是密码一类的敏感内容，为保护隐私不截图、不读取界面。请让用户自己处理这一步。",
        app.name
    )
}

// ---- 参数 ----------------------------------------------------------------------------------

fn text_of<'a>(p: &'a Value, key: &str) -> Option<&'a str> {
    p.get(key)?.as_str()
}

fn trimmed<'a>(p: &'a Value, key: &str) -> Option<&'a str> {
    text_of(p, key).map(str::trim).filter(|s| !s.is_empty())
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok())).filter(|n| n.is_finite())
}

fn int(p: &Value, key: &str) -> Option<i64> {
    p.get(key).and_then(number).map(|f| f.round() as i64)
}

/// `[x, y]`、`{"x":..,"y":..}` 或 `"x,y"`。
fn pair(p: &Value, key: &str) -> Res<Option<(f64, f64)>> {
    let Some(v) = p.get(key).filter(|v| !v.is_null()) else { return Ok(None) };
    let parsed = if let Some(a) = v.as_array() {
        (a.len() == 2).then(|| (number(&a[0]), number(&a[1])))
    } else if let Some(o) = v.as_object() {
        Some((o.get("x").and_then(number), o.get("y").and_then(number)))
    } else if let Some(s) = v.as_str() {
        let mut it = s
            .split([',', ' '])
            .filter(|t| !t.is_empty())
            .map(|t| t.trim().parse::<f64>().ok().filter(|n| n.is_finite()));
        match (it.next(), it.next(), it.next()) {
            (Some(a), Some(b), None) => Some((a, b)),
            _ => None,
        }
    } else {
        None
    };
    match parsed {
        Some((Some(x), Some(y))) => Ok(Some((x, y))),
        _ => Err(bad(::djg_l10n::t!("`{key}` 应该是 [x, y] 两个数字"; key: key))),
    }
}

fn quad(p: &Value, key: &str) -> Res<Option<[f64; 4]>> {
    let Some(v) = p.get(key).filter(|v| !v.is_null()) else { return Ok(None) };
    let nums: Option<Vec<f64>> = v.as_array().filter(|a| a.len() == 4).map(|a| a.iter().filter_map(number).collect());
    match nums {
        Some(n) if n.len() == 4 => Ok(Some([n[0], n[1], n[2], n[3]])),
        _ => Err(bad(::djg_l10n::t!("`{key}` 应该是 [x1, y1, x2, y2] 四个数字"; key: key))),
    }
}

// ---- 状态 ----------------------------------------------------------------------------------

/// 最近一次截图的几何信息：把模型给的截图坐标换算成屏幕上的点。
struct Shot {
    display_id: u32,
    display_bounds: Rect,
    region: Rect,
    out_w: u32,
    out_h: u32,
}

impl Shot {
    fn to_points(&self, d: &Display, x: f64, y: f64) -> (f64, f64) {
        (
            d.bounds.x + self.region.x + x * self.region.w / f64::from(self.out_w),
            d.bounds.y + self.region.y + y * self.region.h / f64::from(self.out_h),
        )
    }

    fn to_image(&self, d: &Display, gx: f64, gy: f64) -> (i64, i64) {
        (
            ((gx - d.bounds.x - self.region.x) * f64::from(self.out_w) / self.region.w).round() as i64,
            ((gy - d.bounds.y - self.region.y) * f64::from(self.out_h) / self.region.h).round() as i64,
        )
    }
}

#[derive(Default)]
pub struct State {
    session: String,
    element_pid: Option<i32>,
    shot_pid: Option<i32>,
    front_pid: Option<i32>,
    window: Option<ax::WindowStamp>,
    focus: Option<Ax>,
    element_numbers: Vec<usize>,
    identities: Vec<(String, String)>,
    shot: Option<Shot>,
    /// 最近一次界面快照里的元素，编号不复用给别的控件。
    elements: Vec<Ax>,
    /// 当前有效的来源观测：每次截图或读取界面签发新 ID；窗口变化、切换会话或打开应用后清空。
    /// 之后的坐标与元素动作必须带回同一个 ID，否则拒绝在原生输入前继续。
    observation: Option<String>,
}

/// 签发观测 ID：进程号 + 进程内递增序号。辅助进程重启后进程号与序号都不同，旧 ID 不会撞上新的。
fn next_observation() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    format!("{}:{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

// SAFETY: State 里的 CF 对象（AX 元素）是原子引用计数的，AX 接口可在任意线程调用；
// 所有访问都经过 server.rs 里的 Mutex，同一时刻只有一个线程在用。
unsafe impl Send for State {}

/// 动作是否以截图坐标或元素编号指定目标；这类动作必须绑定来源观测。
fn uses_observation(p: &Value) -> bool {
    p.get("coordinate").is_some()
        || p.get("start_coordinate").is_some()
        || p.get("element").is_some()
        || p.get("to_element").is_some()
}

/// 核对动作带回的 `_observation` 是否就是当前有效的观测。
/// 放在所有系统查询与原生输入之前：不匹配就在这里停下，鼠标键盘不会收到任何事件。
fn check_observation(state: &State, p: &Value) -> Res<()> {
    let Some(current) = state.observation.as_deref() else {
        return Err(blocked(::djg_l10n::t!(
            "没有可用的来源观测。请先 screenshot（坐标）或 snapshot（元素编号）重新观察，再发起操作。"
        )));
    };
    match p.get("_observation").and_then(Value::as_str) {
        Some(given) if given == current => Ok(()),
        Some(_) => Err(blocked(::djg_l10n::t!(
            "来源观测已失效：截图或界面已被更新、窗口或会话已切换，或辅助程序已重启。坐标和元素编号只对发出它们的那次观测有效，请重新观察后再操作。"
        ))),
        None => {
            Err(bad(::djg_l10n::t!("用坐标或元素编号的操作缺少来源观测（`_observation`）。请先重新观察，再发起操作。")))
        }
    }
}

impl State {
    fn bind(&mut self, session: &str) {
        if self.session != session {
            *self = Self { session: session.to_owned(), ..Default::default() };
        }
    }

    /// 前台应用或窗口（含位置）是否变了。没有窗口身份时无法确认是同一扇窗口，按已变化处理。
    fn window_changed(&self, pid: i32, window: Option<&ax::WindowStamp>) -> bool {
        self.front_pid != Some(pid) || !self.window.as_ref().zip(window).is_some_and(|(a, b)| a.matches(b, true))
    }

    /// 作废之前看到的元素、截图与来源观测。
    fn invalidate_observation(&mut self) {
        self.elements.clear();
        self.element_numbers.clear();
        self.identities.clear();
        self.element_pid = None;
        self.shot = None;
        self.shot_pid = None;
        self.observation = None;
    }

    fn record_window(&mut self, pid: i32, window: Option<ax::WindowStamp>) {
        if self.window_changed(pid, window.as_ref()) {
            self.invalidate_observation();
        }
        self.front_pid = Some(pid);
        self.window = window;
        self.refresh_focus();
    }

    fn refresh_focus(&mut self) {
        self.focus = apps::frontmost().filter(|app| Some(app.pid) == self.front_pid).and_then(|app| ax::focused(&app));
    }

    fn verify_batch_window(&self, cancelled: &dyn Fn() -> bool) -> Res<()> {
        check_active(cancelled)?;
        let app = apps::frontmost().filter(|app| Some(app.pid) == self.front_pid).ok_or_else(changed_target)?;
        if !same_window(self.window.as_ref(), ax::window(app.pid).as_ref()) {
            return Err(changed_target());
        }
        Ok(())
    }

    fn verify_focus(&self) -> Res<()> {
        if let Some(expected) = &self.focus {
            let current =
                apps::frontmost().filter(|app| Some(app.pid) == self.front_pid).and_then(|app| ax::focused(&app));
            if current.as_ref() != Some(expected) {
                return Err(blocked(::djg_l10n::t!("无法确认键盘焦点，请重新读取界面并选中目标。")));
            }
        }
        Ok(())
    }

    fn record_snapshot(&mut self, pid: i32, snap: ax::Snapshot) -> String {
        self.record_window(pid, snap.window);
        self.element_pid = Some(pid);
        self.element_numbers = snap
            .elements
            .iter()
            .zip(&snap.identities)
            .map(|(element, identity)| {
                self.elements
                    .iter()
                    .zip(&self.identities)
                    .zip(&self.element_numbers)
                    .find_map(|((old, old_identity), number)| {
                        (old_identity == identity && old == element).then_some(*number)
                    })
                    .unwrap_or_else(next_element_number)
            })
            .collect();
        self.elements = snap.elements;
        self.identities = snap.identities;
        // 新的元素集合就是新的观测：之前发出的元素编号与坐标都不再可信。
        self.observation = Some(next_observation());
        format_element_numbers(&snap.text, &self.element_numbers)
    }

    fn shot_display(&self) -> Option<(&Shot, Display)> {
        let shot = self.shot.as_ref()?;
        let d = display::all().into_iter().find(|d| d.id == shot.display_id && d.bounds == shot.display_bounds)?;
        Some((shot, d))
    }

    /// 全局坐标（点）写成模型看得懂的样子：有截图就用截图坐标。
    fn show_point(&self, gx: f64, gy: f64) -> String {
        match self.shot_display() {
            Some((shot, d)) if shot.region.contains(gx - d.bounds.x, gy - d.bounds.y) => {
                let (x, y) = shot.to_image(&d, gx, gy);
                format!("({x}, {y})")
            }
            _ => ::djg_l10n::t!("屏幕坐标 ({}, {})", gx.round() as i64, gy.round() as i64),
        }
    }
}

fn next_element_number() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn format_element_numbers(raw: &str, numbers: &[usize]) -> String {
    let mut text = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        let body = line.trim_start_matches(' ');
        if let Some((number, rest)) = body.strip_prefix('[').and_then(|s| s.split_once(']'))
            && let Ok(index) = number.parse::<usize>()
            && let Some(number) = index.checked_sub(1).and_then(|i| numbers.get(i))
        {
            use std::fmt::Write;
            let _ = write!(text, "{}[{number}]{rest}", &line[..line.len() - body.len()]);
        } else {
            text.push_str(line);
        }
    }
    text
}

/// 动作之后给模型看什么。
#[derive(Clone, Copy)]
struct Observe {
    screenshot: bool,
    snapshot: bool,
}

impl Observe {
    fn from(p: &Value, want_image: bool) -> Self {
        let mode = text_of(p, "observe").unwrap_or("").trim().to_lowercase();
        let (shot, snap) = match mode.as_str() {
            "none" => (false, false),
            "screenshot" => (true, false),
            "snapshot" => (false, true),
            "both" => (true, true),
            _ => (want_image, !want_image),
        };
        if want_image {
            Self { screenshot: shot, snapshot: snap }
        } else {
            // 看不了图的模型：要截图就改给界面结构
            Self { screenshot: false, snapshot: snap || shot }
        }
    }
}

// ---- 入口 ----------------------------------------------------------------------------------

fn check_active(cancelled: &dyn Fn() -> bool) -> Res<()> {
    if cancelled() {
        return Err(blocked(::djg_l10n::t!("任务已中断。")));
    }
    if perms::screen_locked() {
        return Err(blocked(::djg_l10n::t!("屏幕现在是锁定状态，不会在锁屏时操作")));
    }
    Ok(())
}

pub fn run(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<RunResult> {
    // 设置页的本地预览不应替换会话的截图坐标或元素编号。
    let mut preview = State::default();
    let state = if p.get("session_id").is_none() && p["action"] == "screenshot" { &mut preview } else { state };
    state.bind(text_of(p, "session_id").unwrap_or_default());
    let action = trimmed(p, "action").ok_or_else(|| bad(::djg_l10n::t!("缺少 `action`")))?.to_lowercase();
    let want_image = p.get("want_image").and_then(Value::as_bool).unwrap_or(false);
    check_active(cancelled)?;
    let continuing = p["_continue_batch"] == true;
    if continuing
        && state.front_pid.is_some()
        && !matches!(action.as_str(), "open_app" | "focus_window" | "status" | "list_apps" | "list_windows")
    {
        state.verify_batch_window(cancelled)?;
        state.verify_focus()?;
    }
    let full_allowed = p.get("allow_full_screenshot").and_then(Value::as_bool).unwrap_or(false);
    let mode = Observe::from(p, want_image);
    let region = quad(p, "region")?;
    let display = int(p, "display").map(|i| i.max(0) as usize);
    let wants_capture = want_image
        && (action == "screenshot"
            || (mode.screenshot && !matches!(action.as_str(), "zoom" | "list_apps" | "cursor_position")));
    if wants_capture {
        if region.is_none() && !full_allowed {
            return Err(blocked(::djg_l10n::t!("请指定屏幕区域，或在设置中允许申请整屏截图。")));
        }
        require_screen()?;
        screenshot_area(state, display, region, full_allowed)?;
    }
    let shot_request = (display, region, full_allowed);
    let mut text = String::new();
    let mut image: Option<ImageData> = None;
    let mut observation_failed = false;

    match action.as_str() {
        "screenshot" => {
            if want_image {
                guard_private()?;
                let (img, desc) = take_screenshot(state, shot_request)?;
                text = desc;
                image = Some(img);
            } else {
                text.push_str(::djg_l10n::t!("当前模型看不了图，改为返回界面结构：\n"));
                text.push_str(&snapshot_text(state, p, 500)?);
            }
        }
        "zoom" => {
            if state.shot.is_some() {
                guard_window(state, true, cancelled)?;
            }
            if !want_image {
                text.push_str(::djg_l10n::t!("当前模型看不了图，改为返回界面结构：\n"));
                text.push_str(&snapshot_text(state, p, 500)?);
            } else {
                require_screen()?;
                guard_private()?;
                let (img, desc) = zoom(state, p)?;
                text = desc;
                image = Some(img);
            }
        }
        "snapshot" => {
            text = snapshot_text(state, p, 500)?;
            if mode.screenshot {
                guard_private()?;
                let (img, desc) = take_screenshot(state, shot_request)?;
                text.push_str(&desc);
                image = Some(img);
            }
        }
        "cursor_position" => {
            let (x, y) = input::cursor().ok_or_else(|| failed(::djg_l10n::t!("读取不到鼠标位置")))?;
            text = ::djg_l10n::t!("鼠标在 {}", state.show_point(x, y));
        }
        "list_apps" => text = list_apps(),
        "list_windows" => {
            require_ax()?;
            let app = target_app(p)?;
            if is_private(&app) {
                return Err(blocked(private_note(&app)));
            }
            let current = ax::window(app.pid);
            let rows: Vec<_> = ax::windows(app.pid)
                .take(64)
                .map(|(title, w)| {
                    serde_json::json!({
                        "title":title,"focused": current.as_ref().is_some_and(|v|v.window==w)
                    })
                })
                .collect();
            text = serde_json::json!({"app":app.label(),"active":app.active,"windows":rows}).to_string();
        }
        "wait_for" => {
            text = wait_for(state, p, cancelled)?;
            if mode.screenshot {
                check_active(cancelled)?;
                guard_private()?;
                let (img, desc) = take_screenshot(state, shot_request)?;
                image = Some(img);
                text.push_str(&desc);
            }
        }
        "wait" => {
            let secs = p.get("duration").and_then(number).unwrap_or(1.0).clamp(0.1, 30.0);
            let end = Instant::now() + Duration::from_secs_f64(secs);
            while Instant::now() < end {
                check_active(cancelled)?;
                sleep((end.saturating_duration_since(Instant::now())).min(Duration::from_millis(100)));
            }
            text =
                ::djg_l10n::t!("已等待 {duration}"; duration: ::djg_l10n::units::duration_ms((secs * 1_000.) as u64));
            (image, observation_failed) = observe(state, mode, &mut text, shot_request, cancelled);
        }
        _ => {
            text = act(state, &action, p, cancelled)?;
            if matches!(
                action.as_str(),
                "left_click"
                    | "right_click"
                    | "middle_click"
                    | "double_click"
                    | "triple_click"
                    | "key"
                    | "type"
                    | "set_value"
            ) {
                if state.verify_batch_window(cancelled).is_err() {
                    text.push_str(&format!("\n{}", changed_target().message));
                    return Ok(RunResult { text, image: None, observation_failed: true, observation_id: None });
                }
                state.refresh_focus();
            }
            (image, observation_failed) = observe(state, mode, &mut text, shot_request, cancelled);
        }
    }
    check_active(cancelled)?;
    Ok(RunResult { text, image, observation_failed, observation_id: state.observation.clone() })
}

fn changed_target() -> ActionError {
    blocked(::djg_l10n::t!("目标窗口、控件或遮挡情况已变化，请重新读取界面。"))
}

fn same_window(expected: Option<&ax::WindowStamp>, actual: Option<&ax::WindowStamp>) -> bool {
    match (expected, actual) {
        (Some(expected), Some(actual)) => expected.window == actual.window,
        (None, None) => true,
        _ => false,
    }
}

fn guard_window(state: &State, coordinates: bool, cancelled: &dyn Fn() -> bool) -> Res<i32> {
    check_active(cancelled)?;
    let app =
        apps::frontmost().filter(|a| Some(a.pid) == state.front_pid && !is_private(a)).ok_or_else(changed_target)?;
    match (&state.window, ax::window(app.pid)) {
        (Some(expected), Some(actual)) if expected.matches(&actual, coordinates) => {}
        (None, None) => {}
        _ => return Err(changed_target()),
    }
    Ok(app.pid)
}

fn guard_point(state: &State, x: f64, y: f64, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
    let pid = guard_window(state, true, cancelled).map_err(|e| e.message)?;
    if !ax::hit_test(pid, state.window.as_ref(), x, y) {
        return Err(changed_target().message);
    }
    check_active(cancelled).map_err(|e| e.message)
}

fn window_text_contains(text: &str, wanted: &str) -> bool {
    text.split_once("Window:\n").is_some_and(|(_, body)| {
        body.lines()
            .take_while(|l| !l.starts_with("Menu bar") && !l.starts_with("Other windows:"))
            .filter_map(|line| line.split_once('"').map(|(_, label)| label))
            .any(|label| label.split('"').step_by(2).any(|s| s.contains(wanted)))
    })
}

fn wait_for(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    let wanted = trimmed(p, "text").ok_or_else(|| bad(::djg_l10n::t!("请指定要等待的界面文字。")))?;
    let timeout = p.get("duration").and_then(number).unwrap_or(5.).clamp(0.1, 30.);
    let end = Instant::now() + Duration::from_secs_f64(timeout);
    let app = target_app(p)?;
    if is_private(&app) {
        return Err(blocked(private_note(&app)));
    }
    // 同一进程也可能切换文档。等待期间允许标题和布局更新，但不能换成另一扇窗口。
    let expected = ax::window(app.pid).ok_or_else(changed_target)?;
    if state.front_pid.is_some()
        && (state.front_pid != Some(app.pid) || !same_window(state.window.as_ref(), Some(&expected)))
    {
        return Err(changed_target());
    }
    loop {
        check_active(cancelled)?;
        if let Some(current) = apps::frontmost().filter(|a| a.pid == app.pid) {
            let budget = end.saturating_duration_since(Instant::now()).min(Duration::from_millis(1000));
            let snap = ax::snapshot(&current, 500, budget);
            if snap.window.as_ref().is_none_or(|w| w.window != expected.window) {
                return Err(changed_target());
            }
            if window_text_contains(&snap.text, wanted) {
                if ax::window(app.pid).is_none_or(|w| w.window != expected.window)
                    || apps::frontmost().is_none_or(|f| f.pid != app.pid)
                {
                    return Err(changed_target());
                }
                return Ok(state.record_snapshot(app.pid, snap));
            }
        } else {
            return Err(changed_target());
        }
        if Instant::now() >= end {
            return Err(failed(::djg_l10n::t!("等待界面文字超时，请检查目标窗口或重新读取界面。")));
        }
        sleep(end.saturating_duration_since(Instant::now()).min(Duration::from_millis(200)));
    }
}

fn focus_window(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    let title = trimmed(p, "text").ok_or_else(changed_target)?;
    let app = target_app(p)?;
    if !app.active || is_private(&app) {
        return Err(changed_target());
    }
    let mut matches = ax::windows(app.pid).filter(|(t, _)| t.trim() == title);
    let Some((_, win)) = matches.next().filter(|_| matches.next().is_none()) else {
        return Err(bad(::djg_l10n::t!("窗口标题不唯一或找不到窗口，请用 list_windows 核对。")));
    };
    check_active(cancelled)?;
    if !apps::frontmost().is_some_and(|a| a.pid == app.pid) {
        return Err(changed_target());
    }
    win.perform("AXRaise").map_err(|_| changed_target())?;
    let end = Instant::now() + Duration::from_secs(2);
    while Instant::now() < end {
        check_active(cancelled)?;
        if !apps::frontmost().is_some_and(|a| a.pid == app.pid) {
            return Err(changed_target());
        }
        if let Some(active) = ax::window(app.pid).filter(|w| w.window == win) {
            state.record_window(app.pid, Some(active));
            return Ok(::djg_l10n::t!("已切换到窗口「{}」。", title));
        }
        sleep(Duration::from_millis(75));
    }
    Err(changed_target())
}

/// 会动鼠标键盘或切换应用的动作。
fn act(state: &mut State, action: &str, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    if matches!(
        action,
        "left_click"
            | "right_click"
            | "middle_click"
            | "double_click"
            | "triple_click"
            | "mouse_move"
            | "left_click_drag"
            | "scroll"
            | "type"
            | "key"
            | "set_value"
            | "menu"
    ) {
        // 最先核对来源观测：坐标与元素编号只对发出它们的那次观测有效，不匹配就不碰任何系统状态。
        if uses_observation(p) {
            check_observation(state, p)?;
        }
        guard_private()?;
        let front = apps::frontmost().ok_or_else(|| failed(::djg_l10n::t!("现在没有最前面的应用")))?;
        if p.get("app").is_some() && target_app(p)?.pid != front.pid {
            return Err(changed_target());
        }
        let expected = if p.get("element").is_some() || p.get("to_element").is_some() {
            state.element_pid
        } else if p.get("coordinate").is_some() || p.get("start_coordinate").is_some() {
            state.shot_pid
        } else {
            state.front_pid
        };
        if expected != Some(front.pid)
            || ((p.get("coordinate").is_some() || p.get("start_coordinate").is_some())
                && state.shot_pid != Some(front.pid))
        {
            return Err(blocked(::djg_l10n::t!("前台应用与上次观察不符，请先切换到目标应用并重新读取界面。")));
        }
        guard_window(state, p.get("coordinate").is_some() || p.get("start_coordinate").is_some(), cancelled)?;
        state.verify_focus()?;
    }
    match action {
        "left_click" => click(state, p, Button::Left, 1, cancelled),
        "right_click" => click(state, p, Button::Right, 1, cancelled),
        "middle_click" => click(state, p, Button::Middle, 1, cancelled),
        "double_click" => click(state, p, Button::Left, 2, cancelled),
        "triple_click" => click(state, p, Button::Left, 3, cancelled),
        "mouse_move" => mouse_move(state, p, cancelled),
        "left_click_drag" => drag(state, p, cancelled),
        "scroll" => scroll(state, p, cancelled),
        "type" => type_text(state, p, cancelled),
        "key" => key(state, p, cancelled),
        "set_value" => set_value(state, p, cancelled),
        "open_app" => open_app(state, p),
        "focus_window" => focus_window(state, p, cancelled),
        "menu" => menu(state, p, cancelled),
        other => Err(bad(
            ::djg_l10n::t!("不认识的 action「{other}」。可用：screenshot、zoom、snapshot、left_click、right_click、middle_click、double_click、\
             triple_click、mouse_move、left_click_drag、scroll、type、key、set_value、menu、open_app、list_apps、wait、cursor_position"
        ; other: other),
        )),
    }
}

// ---- 观察 ----------------------------------------------------------------------------------

fn guard_private() -> Res<()> {
    match apps::frontmost() {
        Some(app) if is_private(&app) => Err(blocked(private_note(&app))),
        None => Err(changed_target()),
        _ => Ok(()),
    }
}

/// 动作之后的观察：等界面稳定，再附上截图和（或）界面结构。
type ShotRequest = (Option<usize>, Option<[f64; 4]>, bool);

fn observe(
    state: &mut State,
    mode: Observe,
    text: &mut String,
    request: ShotRequest,
    cancelled: &dyn Fn() -> bool,
) -> (Option<ImageData>, bool) {
    if !mode.screenshot && !mode.snapshot {
        return (None, false);
    }
    sleep(SETTLE);
    if let Err(e) = check_active(cancelled) {
        text.push_str(&format!("\n{}", e.message));
        return (None, true);
    }
    if state.front_pid.is_some() && state.verify_batch_window(cancelled).and_then(|_| state.verify_focus()).is_err() {
        text.push_str(&format!("\n{}", changed_target().message));
        return (None, true);
    }
    let front = apps::frontmost();
    if let Some(app) = front.as_ref().filter(|a| is_private(a)) {
        text.push_str("\n\n");
        text.push_str(&private_note(app));
        return (None, true);
    }
    let mut image = None;
    let mut snapshot_ok = !mode.snapshot;
    if mode.screenshot {
        match require_screen().and_then(|_| take_screenshot(state, request)) {
            Ok((img, desc)) => {
                text.push_str("\n\n");
                text.push_str(&desc);
                image = Some(img);
            }
            Err(e) => {
                let _ = std::fmt::Write::write_str(text, &::djg_l10n::t!("\n\n（没能截图：{}）", e.message));
            }
        }
    }
    if mode.snapshot {
        match (require_ax(), front) {
            (Ok(()), Some(app)) => {
                let snap = ax::snapshot(&app, 200, Duration::from_secs(3));
                if apps::frontmost().is_none_or(|front| front.pid != app.pid)
                    || !same_window(snap.window.as_ref(), ax::window(app.pid).as_ref())
                {
                    text.push_str(&format!("\n{}", changed_target().message));
                    return (None, true);
                }
                snapshot_ok = true;
                let tree = state.record_snapshot(app.pid, snap);
                text.push_str(::djg_l10n::t!("\n\n操作之后的界面：\n"));
                text.push_str(&tree);
            }
            (Err(e), _) => {
                let _ = std::fmt::Write::write_str(text, &::djg_l10n::t!("\n\n（没能读取界面：{}）", e.message));
            }
            (Ok(()), None) => text.push_str(::djg_l10n::t!("\n\n（现在没有最前面的应用）")),
        }
    }
    let failed = !snapshot_ok || (mode.screenshot && image.is_none());
    (image, failed)
}

fn encode(frame: &capture::Frame) -> Res<ImageData> {
    encode_quality(frame, 80)
}

fn encode_quality(frame: &capture::Frame, quality: u8) -> Res<ImageData> {
    let bytes = capture::jpeg(frame, quality).map_err(|e| failed(::djg_l10n::t!("编码截图失败：{e}"; e: e)))?;
    Ok(ImageData {
        media_type: "image/jpeg".to_string(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
        width: frame.width,
        height: frame.height,
    })
}

fn screenshot_area(
    state: &State,
    display_index: Option<usize>,
    points: Option<[f64; 4]>,
    full_allowed: bool,
) -> Res<(Vec<Display>, Display, Rect)> {
    let displays = display::all();
    let display = match display_index {
        Some(i) => displays
            .get(i.wrapping_sub(1))
            .cloned()
            .ok_or_else(|| bad(::djg_l10n::t!("没有第 {i} 个显示器（一共 {} 个）", displays.len(); i: i)))?,
        None => state
            .shot
            .as_ref()
            .and_then(|s| displays.iter().find(|d| d.id == s.display_id).cloned())
            .unwrap_or_else(|| displays[0].clone()),
    };
    let region = if let Some([x1, y1, x2, y2]) = points {
        // 和 zoom 一样，坐标写反了就交换过来
        let (x1, x2) = (x1.min(x2), x1.max(x2));
        let (y1, y2) = (y1.min(y2), y1.max(y2));
        let region = Rect { x: x1, y: y1, w: x2 - x1, h: y2 - y1 };
        if ![x1, y1, x2, y2].iter().all(|n| n.is_finite())
            || x1 < 0.0
            || y1 < 0.0
            || x2 > display.bounds.w
            || y2 > display.bounds.h
            || region.w < 4.0
            || region.h < 4.0
        {
            return Err(bad(::djg_l10n::t!("截图区域必须完整位于选定的显示器内。")));
        }
        region
    } else {
        Rect { x: 0.0, y: 0.0, w: display.bounds.w, h: display.bounds.h }
    };
    if !full_allowed && region.w >= display.bounds.w && region.h >= display.bounds.h {
        return Err(blocked(::djg_l10n::t!("请指定屏幕区域，或在设置中允许申请整屏截图。")));
    }
    Ok((displays, display, region))
}

fn take_screenshot(state: &mut State, (display_index, points, full_allowed): ShotRequest) -> Res<(ImageData, String)> {
    let (displays, display, region) = screenshot_area(state, display_index, points, full_allowed)?;
    // 从这一刻起旧截图作废：截屏失败或中途窗口变化时，不会留下一张还能用来换算坐标的旧图。
    state.shot = None;
    state.shot_pid = None;
    state.observation = None;
    let front = apps::frontmost().ok_or_else(changed_target)?;
    let window = if perms::accessibility() { ax::window(front.pid) } else { None };
    let (w, h) = capture::fit_size(region.w, region.h, display.scale);
    let frame = capture::capture(&display, points.map(|_| region), w, h).map_err(map_capture)?;
    let image = encode(&frame)?;
    if apps::frontmost().is_none_or(|a| a.pid != front.pid)
        || window.as_ref().is_some_and(|w| ax::window(front.pid).is_none_or(|v| !w.matches(&v, true)))
    {
        return Err(changed_target());
    }
    state.record_window(front.pid, window);
    state.shot_pid = Some(front.pid);
    state.shot = Some(Shot { display_id: display.id, display_bounds: display.bounds, region, out_w: w, out_h: h });
    state.observation = Some(next_observation());

    let index = displays.iter().position(|d| d.id == display.id).map_or(1, |i| i + 1);
    let mut desc = ::djg_l10n::t!("截图：显示器 {index}{}，{w}×{h} 像素。之后所有坐标都以这张图为准。",
        if display.main { ::djg_l10n::t!("（主显示器）") } else { "" }
    ; index: index, w: w, h: h);
    if points.is_some() {
        desc.push_str(::djg_l10n::t!(" 截图仅包含指定区域。"));
    }
    if let Some(app) = apps::frontmost() {
        desc.push_str(&::djg_l10n::t!(" 最前面的应用：{}。", app.label()));
    }
    if displays.len() > 1 {
        let list: Vec<String> = displays
            .iter()
            .enumerate()
            .map(|(i, d)| ::djg_l10n::t!("{}：{}×{}", i + 1, d.bounds.w.round() as i64, d.bounds.h.round() as i64))
            .collect();
        desc.push_str(&::djg_l10n::t!(
            " 共 {} 个显示器（{}），用 `display` 参数切换。",
            displays.len(),
            list.join(::djg_l10n::t!("，"))
        ));
    }
    Ok((image, desc))
}

/// 放大查看一块区域：区域用最近一次截图的坐标；其他动作的坐标仍然以上一次截图为准。
fn zoom(state: &mut State, p: &Value) -> Res<(ImageData, String)> {
    let [x1, y1, x2, y2] =
        quad(p, "region")?.ok_or_else(|| bad(::djg_l10n::t!("zoom 需要 `region`：[x1, y1, x2, y2]")))?;
    let (shot, display) =
        state.shot_display().ok_or_else(|| bad(::djg_l10n::t!("先用 screenshot 截一张图，再指定要放大的区域")))?;
    let (lx, rx) = (x1.min(x2), x1.max(x2));
    let (ty, by) = (y1.min(y2), y1.max(y2));
    if rx - lx < 4.0 || by - ty < 4.0 {
        return Err(bad(::djg_l10n::t!("区域太小")));
    }
    if lx < 0.0 || ty < 0.0 || rx > f64::from(shot.out_w) || by > f64::from(shot.out_h) {
        return Err(bad(::djg_l10n::t!("区域超出截图范围（截图是 {}×{}）", shot.out_w, shot.out_h)));
    }
    if p.get("allow_full_screenshot").and_then(Value::as_bool) != Some(true)
        && shot.region.w >= display.bounds.w
        && shot.region.h >= display.bounds.h
        && rx - lx >= f64::from(shot.out_w)
        && by - ty >= f64::from(shot.out_h)
    {
        return Err(blocked(::djg_l10n::t!("请指定屏幕区域，或在设置中允许申请整屏截图。")));
    }
    let sx = shot.region.w / f64::from(shot.out_w);
    let sy = shot.region.h / f64::from(shot.out_h);
    let region = Rect { x: shot.region.x + lx * sx, y: shot.region.y + ty * sy, w: (rx - lx) * sx, h: (by - ty) * sy };
    let (w, h) = capture::fit_size(region.w, region.h, display.scale);
    let frame = capture::capture(&display, Some(region), w, h).map_err(map_capture)?;
    let image = encode_quality(&frame, 95)?;
    let desc = ::djg_l10n::t!("放大 [{}, {}, {}, {}] 这块区域，得到 {w}×{h} 的图。注意：点击等动作的坐标仍然按上一次 screenshot 算，不是这张放大图。",
        lx.round() as i64,
        ty.round() as i64,
        rx.round() as i64,
        by.round() as i64
    ; w: w, h: h);
    Ok((image, desc))
}

fn target_app(p: &Value) -> Res<AppInfo> {
    match trimmed(p, "app") {
        Some(q) => apps::find(q).ok_or_else(|| {
            bad(::djg_l10n::t!("没有在运行的应用「{q}」（先用 open_app 打开它，或用 list_apps 看看有哪些）"; q: q))
        }),
        None => apps::frontmost().ok_or_else(|| failed(::djg_l10n::t!("现在没有最前面的应用"))),
    }
}

fn snapshot_text(state: &mut State, p: &Value, max: usize) -> Res<String> {
    require_ax()?;
    let app = target_app(p)?;
    if is_private(&app) {
        return Err(blocked(private_note(&app)));
    }
    if p["_continue_batch"] == true && state.front_pid.is_some() && state.front_pid != Some(app.pid) {
        return Err(changed_target());
    }
    let snap = ax::snapshot(&app, max, Duration::from_secs(5));
    Ok(state.record_snapshot(app.pid, snap))
}

fn list_apps() -> String {
    let apps = apps::running();
    if apps.is_empty() {
        return ::djg_l10n::t!("没有运行中的应用").to_string();
    }
    let mut out = String::from(::djg_l10n::t!("运行中的应用：\n"));
    for a in apps {
        out.push_str(&format!(
            "- {}{}{}\n",
            a.label(),
            if a.active { ::djg_l10n::t!(" — 最前面") } else { "" },
            if a.hidden { ::djg_l10n::t!("（已隐藏）") } else { "" }
        ));
    }
    out
}

// ---- 目标解析 ------------------------------------------------------------------------------

struct Target {
    /// 全局坐标（点）。
    x: f64,
    y: f64,
    /// 如果是按元素编号指定的：编号与元素。
    element: Option<(usize, Ax)>,
}

fn element_at(state: &State, n: i64) -> Res<(usize, Ax)> {
    let found = usize::try_from(n).ok().and_then(|n| {
        let index = state.element_numbers.iter().position(|number| *number == n)?;
        Some((n, state.elements.get(index)?, state.identities.get(index)))
    });
    if let Some((number, element, identity)) = found {
        if identity.is_some_and(|identity| !ax::same_element(element, identity)) {
            return Err(changed_target());
        }
        return Ok((number, element.clone()));
    }
    Err(bad(
        ::djg_l10n::t!("没有编号为 {n} 的元素。元素编号只在最近一次 snapshot 里有效，请重新 snapshot 取一次"; n: n),
    ))
}

fn center_of(el: &Ax, n: usize) -> Res<(f64, f64)> {
    let f = el
        .frame()
        .filter(|f| f.w >= 1.0 && f.h >= 1.0)
        .ok_or_else(|| failed(::djg_l10n::t!("元素 [{n}] 没有位置信息，没法点击"; n: n)))?;
    let (cx, cy) = (f.x + f.w / 2.0, f.y + f.h / 2.0);
    if display::containing(cx, cy).is_none() {
        return Err(failed(::djg_l10n::t!("元素 [{n}] 在屏幕之外，先把它滚动到可见位置"; n: n)));
    }
    Ok((cx, cy))
}

/// 按元素编号或截图坐标找目标；两个都没给就是 `None`。
fn target(state: &State, p: &Value, coord_key: &str, elem_key: &str) -> Res<Option<Target>> {
    if let Some(n) = int(p, elem_key) {
        let (idx, el) = element_at(state, n)?;
        let (x, y) = center_of(&el, idx)?;
        return Ok(Some(Target { x, y, element: Some((idx, el)) }));
    }
    let Some((x, y)) = pair(p, coord_key)? else { return Ok(None) };
    let (shot, d) = state.shot_display().ok_or_else(|| {
        bad(::djg_l10n::t!("用坐标之前要先 screenshot 一次，坐标以最近一张截图为准（或者用元素编号）"))
    })?;
    if x < 0.0 || y < 0.0 || x >= f64::from(shot.out_w) || y >= f64::from(shot.out_h) {
        return Err(bad(::djg_l10n::t!(
            "坐标 ({}, {}) 超出截图范围（截图是 {}×{}）",
            x as i64,
            y as i64,
            shot.out_w,
            shot.out_h
        )));
    }
    let (gx, gy) = shot.to_points(&d, x, y);
    Ok(Some(Target { x: gx, y: gy, element: None }))
}

fn required_target(state: &State, p: &Value) -> Res<Target> {
    target(state, p, "coordinate", "element")?
        .ok_or_else(|| bad(::djg_l10n::t!("需要 `coordinate`（[x, y]）或 `element`（snapshot 里的编号）")))
}

fn modifiers(p: &Value) -> Res<core_graphics::event::CGEventFlags> {
    match trimmed(p, "text") {
        Some(spec) => input::parse_modifiers(spec).map_err(bad),
        None => Ok(core_graphics::event::CGEventFlags::empty()),
    }
}

fn describe(target: &Target, state: &State) -> String {
    match &target.element {
        Some((n, el)) => ::djg_l10n::t!("元素 [{n}] {}", ax::short(el); n: n),
        None => state.show_point(target.x, target.y),
    }
}

// ---- 动作 ----------------------------------------------------------------------------------

const MAX_TYPE_CHARS: usize = 4_096;
const MAX_KEY_CHORDS: usize = 32;

fn click(state: &mut State, p: &Value, button: Button, count: u32, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let flags = modifiers(p)?;
    let verb = match (button, count) {
        (Button::Left, 1) => ::djg_l10n::t!("点击"),
        (Button::Right, _) => ::djg_l10n::t!("右键点击"),
        (Button::Middle, _) => ::djg_l10n::t!("中键点击"),
        (_, 2) => ::djg_l10n::t!("双击"),
        _ => ::djg_l10n::t!("三击"),
    };
    // 元素能直接「按下」的就不用鼠标：不动用户的光标，也不怕点偏
    if let Some(n) = int(p, "element") {
        let (n, el) = element_at(state, n)?;
        if el.flag("AXEnabled") == Some(false) {
            return Err(blocked(::djg_l10n::t!("目标控件已禁用。")));
        }
        let wanted = match button {
            Button::Left => Some("AXPress"),
            Button::Right => Some("AXShowMenu"),
            Button::Middle => None,
        };
        if count == 1
            && flags.is_empty()
            && let Some(action) = wanted
            && el.actions().iter().any(|a| a == action)
        {
            guard_window(state, false, cancelled)?;
            el.perform(action).map_err(|_| failed(::djg_l10n::t!("无法确认点击结果，请先重新读取界面。")))?;
            return Ok(::djg_l10n::t!("{verb}了元素 [{n}] {}", ax::short(&el); verb: verb, n: n));
        }
    }
    let t = required_target(state, p)?;
    input::click(t.x, t.y, button, count, flags, || guard_point(state, t.x, t.y, cancelled)).map_err(failed)?;
    Ok(::djg_l10n::t!("{verb}了 {}", describe(&t, state); verb: verb))
}

fn mouse_move(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    let t = required_target(state, p)?;
    guard_point(state, t.x, t.y, cancelled).map_err(blocked)?;
    input::move_to(t.x, t.y).map_err(failed)?;
    Ok(::djg_l10n::t!("鼠标移到了 {}", describe(&t, state)))
}

fn drag(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let from = target(state, p, "start_coordinate", "element")?
        .ok_or_else(|| bad(::djg_l10n::t!("拖拽需要起点：`start_coordinate` 或 `element`")))?;
    let to = target(state, p, "coordinate", "to_element")?
        .ok_or_else(|| bad(::djg_l10n::t!("拖拽需要终点：`coordinate` 或 `to_element`")))?;
    let flags = modifiers(p)?;
    guard_point(state, from.x, from.y, cancelled).map_err(blocked)?;
    guard_point(state, to.x, to.y, cancelled).map_err(blocked)?;
    input::drag((from.x, from.y), (to.x, to.y), flags, || {
        guard_window(state, true, cancelled).map(|_| ()).map_err(|e| e.message)
    })
    .map_err(failed)?;
    Ok(::djg_l10n::t!("从 {} 拖到了 {}", describe(&from, state), describe(&to, state)))
}

fn scroll(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    let dir = trimmed(p, "scroll_direction").unwrap_or("down").to_lowercase();
    let amount = int(p, "scroll_amount").unwrap_or(5).clamp(1, 50) as i32;
    let (dx, dy) = match dir.as_str() {
        "down" => (0, amount),
        "up" => (0, -amount),
        "right" => (amount, 0),
        "left" => (-amount, 0),
        other => {
            return Err(bad(
                ::djg_l10n::t!("`scroll_direction` 不能是「{other}」，可用 up、down、left、right"; other: other),
            ));
        }
    };
    let (x, y) = match target(state, p, "coordinate", "element")? {
        Some(t) => (t.x, t.y),
        None => input::cursor().unwrap_or_else(|| {
            let d = display::main();
            (d.bounds.x + d.bounds.w / 2.0, d.bounds.y + d.bounds.h / 2.0)
        }),
    };
    input::scroll(x, y, dx, dy, modifiers(p)?, || guard_point(state, x, y, cancelled)).map_err(failed)?;
    Ok(::djg_l10n::t!("在 {} 向{}滚动了 {amount} 行",
        state.show_point(x, y),
        match dir.as_str() {
            "down" => ::djg_l10n::t!("下"),
            "up" => ::djg_l10n::t!("上"),
            "left" => ::djg_l10n::t!("左"),
            _ => ::djg_l10n::t!("右"),
        }
    ; amount: amount))
}

fn guard_focus(expected_pid: Option<i32>, expected_element: Option<&Ax>, cancelled: &dyn Fn() -> bool) -> Res<()> {
    check_active(cancelled)?;
    guard_private()?;
    let lost = || blocked(::djg_l10n::t!("无法确认键盘焦点，请重新读取界面并选中目标。"));
    let app = apps::frontmost().filter(|app| Some(app.pid) == expected_pid).ok_or_else(lost)?;
    let focus = ax::focused(&app).ok_or_else(lost)?;
    if focus.sensitive() {
        return Err(blocked(::djg_l10n::t!("键盘焦点在密码输入框里，不会代为输入。请让用户自己输入密码")));
    }
    if focus.role().is_empty() || expected_element.is_some_and(|el| el != &focus) {
        return Err(lost());
    }
    Ok(())
}

fn type_text(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let text = text_of(p, "text").filter(|t| !t.is_empty()).ok_or_else(|| bad(::djg_l10n::t!("type 需要 `text`")))?;
    let char_count = text.chars().count();
    if char_count > MAX_TYPE_CHARS {
        return Err(bad(
            ::djg_l10n::t!("单次输入不能超过 {max} 个字符（当前 {n} 个），请分段输入"; max: MAX_TYPE_CHARS, n: char_count),
        ));
    }
    let target = int(p, "element").map(|n| element_at(state, n)).transpose()?;
    if let Some((n, el)) = &target {
        if el.flag("AXEnabled") == Some(false) {
            return Err(blocked(::djg_l10n::t!("目标控件已禁用。")));
        }
        if el.sensitive() {
            return Err(blocked(::djg_l10n::t!("这是密码输入框，不会代为输入。请让用户自己输入密码")));
        }
        // 先让它拿到键盘焦点；设置不了就点一下
        if el.focus().is_err() {
            let (x, y) = center_of(el, *n)?;
            input::click(x, y, Button::Left, 1, core_graphics::event::CGEventFlags::empty(), || {
                guard_point(state, x, y, cancelled)
            })
            .map_err(failed)?;
        }
        sleep(Duration::from_millis(120));
    }
    let pid = if target.is_some() { state.element_pid } else { state.front_pid };
    let expected = target
        .as_ref()
        .map(|(_, el)| el)
        .or(state.focus.as_ref())
        .ok_or_else(|| blocked(::djg_l10n::t!("无法确认键盘焦点，请重新读取界面并选中目标。")))?;
    input::type_text(text, || {
        guard_window(state, false, cancelled).map_err(|e| e.message)?;
        guard_focus(pid, Some(expected), cancelled).map_err(|e| e.message)
    })
    .map_err(failed)?;
    Ok(::djg_l10n::t!("输入了 {} 个字符", text.chars().count()))
}

fn key(state: &State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let spec = trimmed(p, "text")
        .ok_or_else(|| bad(::djg_l10n::t!("key 需要 `text`，例如 \"cmd+s\"、\"Return\"、\"cmd+a Delete\"")))?;
    let chords = input::parse_keys(spec).map_err(bad)?;
    if chords.len() > MAX_KEY_CHORDS {
        return Err(bad(
            ::djg_l10n::t!("单次按键序列不能超过 {max} 组（当前 {n} 组），请分批发送"; max: MAX_KEY_CHORDS, n: chords.len()),
        ));
    }
    if let Some((c, why)) = chords.iter().find_map(|c| input::blocked_reason(c).map(|w| (c, w))) {
        return Err(blocked(::djg_l10n::t!("「{}」：{why}", c.label; why: why)));
    }
    let expected =
        state.focus.as_ref().ok_or_else(|| blocked(::djg_l10n::t!("无法确认键盘焦点，请重新读取界面并选中目标。")))?;
    for chord in &chords {
        guard_window(state, false, cancelled)?;
        guard_focus(state.front_pid, Some(expected), cancelled)?;
        input::press(chord).map_err(failed)?;
    }
    Ok(::djg_l10n::t!("按下了 {spec}"; spec: spec))
}

fn set_value(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let n = int(p, "element").ok_or_else(|| bad(::djg_l10n::t!("set_value 需要 `element`（snapshot 里的编号）")))?;
    let text = text_of(p, "text").ok_or_else(|| bad(::djg_l10n::t!("set_value 需要 `text`")))?;
    let (idx, el) = element_at(state, n)?;
    if el.flag("AXEnabled") == Some(false) {
        return Err(blocked(::djg_l10n::t!("目标控件已禁用。")));
    }
    if el.sensitive() {
        return Err(blocked(::djg_l10n::t!("这是密码输入框，不会代为输入。请让用户自己输入密码")));
    }
    guard_window(state, false, cancelled)?;
    el.set_text(text).map_err(|e| {
        failed(::djg_l10n::t!("元素 [{idx}] 不接受直接设值（AX 错误 {e}），改用 click 选中它再 type"; idx: idx, e: e))
    })?;
    if el.string("AXValue").is_some_and(|value| value != text) {
        return Err(failed(::djg_l10n::t!("控件返回的内容不符，请先检查界面再决定是否重试。")));
    }
    Ok(::djg_l10n::t!("把元素 [{idx}] {} 的内容设成了 {} 个字符", ax::short(&el), text.chars().count(); idx: idx))
}

fn open_app(state: &mut State, p: &Value) -> Res<String> {
    let name = trimmed(p, "app")
        .or_else(|| trimmed(p, "text"))
        .ok_or_else(|| bad(::djg_l10n::t!("open_app 需要 `app`（应用名或 Bundle ID）")))?;
    let app = apps::open(name).map_err(failed)?;
    state.record_window(app.pid, if perms::accessibility() { ax::window(app.pid) } else { None });
    state.invalidate_observation();
    Ok(::djg_l10n::t!("已打开并切到 {}", app.label()))
}

fn menu(state: &mut State, p: &Value, cancelled: &dyn Fn() -> bool) -> Res<String> {
    require_ax()?;
    let spec =
        trimmed(p, "text").ok_or_else(|| bad(::djg_l10n::t!("menu 需要 `text`：菜单路径，如 \"File > Save As…\"")))?;
    let path: Vec<String> = spec.split('>').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if path.is_empty() {
        return Err(bad(::djg_l10n::t!("菜单路径是空的")));
    }
    let app = target_app(p)?;
    if is_private(&app) {
        return Err(blocked(private_note(&app)));
    }
    if Some(app.pid) != state.front_pid || !app.active {
        return Err(changed_target());
    }
    let done = ax::press_menu(&app, &path, || guard_window(state, false, cancelled).map(|_| ()).map_err(|e| e.message))
        .map_err(failed)?;
    state.elements.clear();
    state.observation = None;
    Ok(::djg_l10n::t!("在 {} 里执行了菜单「{done}」", app.name; done: done))
}

#[cfg(test)]
mod tests {
    use core_graphics::event::CGEventFlags as F;
    use serde_json::json;

    use super::*;

    fn ok<T>(r: Result<T, ActionError>) -> T {
        match r {
            Ok(v) => v,
            Err(e) => panic!("期望成功，实际返回 {}: {}", e.code, e.message),
        }
    }

    fn err_of<T>(r: Result<T, ActionError>) -> ActionError {
        match r {
            Err(e) => e,
            Ok(_) => panic!("期望失败，实际成功"),
        }
    }

    fn app(bundle_id: Option<&str>) -> AppInfo {
        AppInfo { name: "Demo".into(), bundle_id: bundle_id.map(str::to_string), pid: 1, active: false, hidden: false }
    }

    fn real_shot() -> (Shot, Display) {
        let d = crate::display::all().into_iter().next().expect("至少一个显示器");
        let region = Rect { x: 0.0, y: 0.0, w: d.bounds.w, h: d.bounds.h };
        let shot = Shot { display_id: d.id, display_bounds: d.bounds, region, out_w: 1000, out_h: 800 };
        (shot, d)
    }

    #[test]
    fn 参数取值_text_trim_number_int() {
        let p = json!({"s": "  hi  ", "blank": "   ", "n": " 12.5 ", "f": 2.4, "bad": "NaN", "inf": f64::INFINITY, "b": true});
        assert_eq!(text_of(&p, "s"), Some("  hi  "));
        assert_eq!(text_of(&p, "missing"), None);
        assert_eq!(trimmed(&p, "s"), Some("hi"));
        assert_eq!(trimmed(&p, "blank"), None);
        assert_eq!(trimmed(&p, "n"), Some("12.5"));

        assert_eq!(number(&p["n"]), Some(12.5));
        assert_eq!(number(&json!("-3.25")), Some(-3.25));
        assert_eq!(number(&p["bad"]), None);
        assert_eq!(number(&p["inf"]), None);
        assert_eq!(number(&p["b"]), None);
        assert_eq!(number(&json!(null)), None);

        assert_eq!(int(&p, "f"), Some(2));
        assert_eq!(int(&json!({"x": 2.6}), "x"), Some(3));
        assert_eq!(int(&p, "n"), Some(13));
        assert_eq!(int(&p, "missing"), None);
    }

    #[test]
    fn pair_支持三种格式并拒绝非法值() {
        assert_eq!(ok(pair(&json!({}), "coordinate")), None);
        assert_eq!(ok(pair(&json!({"coordinate": null}), "coordinate")), None);
        assert_eq!(ok(pair(&json!({"coordinate": [10, "20.5"]}), "coordinate")), Some((10.0, 20.5)));
        assert_eq!(ok(pair(&json!({"coordinate": {"x": 1, "y": -2}}), "coordinate")), Some((1.0, -2.0)));
        assert_eq!(ok(pair(&json!({"coordinate": " 3, 4 "}), "coordinate")), Some((3.0, 4.0)));
        assert_eq!(ok(pair(&json!({"coordinate": "3  4"}), "coordinate")), Some((3.0, 4.0)));

        for bad_v in [
            json!([1]),
            json!([1, 2, 3]),
            json!({"x": 1}),
            json!("1,2,3"),
            json!("1,a"),
            json!("NaN,2"),
            json!(5),
            json!(true),
        ] {
            let e = err_of(pair(&json!({"pt": bad_v}), "pt"));
            assert_eq!(e.code, code::BAD_REQUEST);
            assert!(e.message.contains("pt"), "错误提示应含参数名：{}", e.message);
        }
    }

    #[test]
    fn quad_四元数组校验() {
        assert_eq!(ok(quad(&json!({}), "region")), None);
        assert_eq!(ok(quad(&json!({"region": null}), "region")), None);
        assert_eq!(ok(quad(&json!({"region": [4, 3, 2, 1]}), "region")), Some([4.0, 3.0, 2.0, 1.0]));
        assert_eq!(ok(quad(&json!({"region": ["1", "2.5", "3", "4"]}), "region")), Some([1.0, 2.5, 3.0, 4.0]));
        for bad_v in [json!([1, 2, 3]), json!([1, 2, 3, 4, 5]), json!("1,2,3,4"), json!([1, "x", 3, 4])] {
            assert_eq!(err_of(quad(&json!({"region": bad_v}), "region")).code, code::BAD_REQUEST);
        }
    }

    #[test]
    fn shot_图像与全局点坐标互换及显示格式() {
        let (shot, d) = real_shot();
        // 图像中心 (500, 400) 对应 region 中点
        let gx = d.bounds.x + shot.region.x + shot.region.w * 0.5;
        let gy_expected = d.bounds.y + shot.region.y + shot.region.h * 0.5;
        let (px, py) = shot.to_points(&d, 500.0, 400.0);
        assert!((px - gx).abs() < 1e-6);
        assert!((py - gy_expected).abs() < 1e-6);
        let (ix, iy) = shot.to_image(&d, gx, gy_expected);
        assert_eq!((ix, iy), (500, 400));

        // 带偏移区域的缩放映射
        let offset_shot = Shot {
            display_id: d.id,
            display_bounds: d.bounds,
            region: Rect { x: 100.0, y: 50.0, w: 400.0, h: 200.0 },
            out_w: 200,
            out_h: 100,
        };
        assert_eq!(offset_shot.to_points(&d, 100.0, 50.0), (d.bounds.x + 300.0, d.bounds.y + 150.0));
        assert_eq!(offset_shot.to_image(&d, d.bounds.x + 300.0, d.bounds.y + 150.0), (100, 50));

        // State::show_point：截图范围内用截图坐标，范围外用屏幕点坐标
        let mut state = State {
            shot: Some(Shot { display_id: d.id, display_bounds: d.bounds, region: d.bounds, out_w: 1000, out_h: 1000 }),
            ..Default::default()
        };
        if let Some((shot_ref, d_now)) = state.shot_display() {
            let gx = d_now.bounds.x + 0.5 * d_now.bounds.w;
            let gy = d_now.bounds.y + 0.5 * d_now.bounds.h;
            assert_eq!(shot_ref.to_image(&d_now, gx, gy), (500, 500));
            assert_eq!(state.show_point(gx, gy), "(500, 500)");
        }
        state.shot = None;
        assert_eq!(state.show_point(123.4, 567.6), ::djg_l10n::t!("屏幕坐标 ({}, {})", 123, 568));
    }

    #[test]
    fn observe_模式与纯文本模型回退() {
        let flags = |p: Value, want_image: bool| {
            let o = Observe::from(&p, want_image);
            (o.screenshot, o.snapshot)
        };
        assert_eq!(flags(json!({}), true), (true, false));
        assert_eq!(flags(json!({}), false), (false, true));
        assert_eq!(flags(json!({"observe": " NONE "}), true), (false, false));
        assert_eq!(flags(json!({"observe": "SCREENSHOT"}), true), (true, false));
        assert_eq!(flags(json!({"observe": "snapshot"}), true), (false, true));
        assert_eq!(flags(json!({"observe": "both"}), true), (true, true));
        assert_eq!(flags(json!({"observe": "unknown"}), true), (true, false));
        // want_image=false 时即使指定 screenshot/both 也转成 snapshot
        assert_eq!(flags(json!({"observe": "screenshot"}), false), (false, true));
        assert_eq!(flags(json!({"observe": "both"}), false), (false, true));
        assert_eq!(flags(json!({"observe": "snapshot"}), false), (false, true));
        assert_eq!(flags(json!({"observe": "none"}), false), (false, false));
    }

    #[test]
    fn 隐私应用判定_大小写与未列出应用() {
        for bid in PRIVATE_APPS {
            assert!(is_private(&app(Some(&bid.to_uppercase()))), "应识别隐私应用 {bid}");
            assert!(is_private(&app(Some(bid))));
        }
        assert!(!is_private(&app(Some("com.apple.Safari"))));
        assert!(!is_private(&app(None)));
        assert!(!is_private(&app(Some("com.1password"))));
        let note = private_note(&app(Some("com.apple.passwords")));
        assert!(note.contains("Demo"));
    }

    #[test]
    fn 错误码映射_捕获错误转动作错误() {
        assert_eq!(map_capture(CaptureError::Permission).code, code::NEED_SCREEN_RECORDING);
        let f = map_capture(CaptureError::Failed("boom".into()));
        assert_eq!(f.code, code::FAILED);
        assert!(f.message.contains("boom"));
        assert_eq!(need_ax().code, code::NEED_ACCESSIBILITY);
        assert_eq!(bad("b").code, code::BAD_REQUEST);
        assert_eq!(blocked("x").code, code::BLOCKED);
    }

    #[test]
    fn 目标解析_元素编号范围与优先级() {
        let mut state = State::default();
        assert!(element_at(&state, 1).is_err());
        assert_eq!(err_of(element_at(&state, 0)).code, code::BAD_REQUEST);
        assert_eq!(err_of(element_at(&state, -3)).code, code::BAD_REQUEST);

        // 仅创建指向本进程的 AX 代理对象（不发属性请求、不弹授权框），用于测试编号查表
        if let Some(el) = crate::ax::Ax::try_application(std::process::id() as i32) {
            state.elements.push(el);
            state.element_numbers.push(1);
            assert_eq!(ok(element_at(&state, 1)).0, 1);
            assert_eq!(err_of(element_at(&state, 2)).code, code::BAD_REQUEST);
            // element 参数优先于 coordinate：element 非法时即便 coordinate 合法也报错
            let e = err_of(target(&state, &json!({"element": 99, "coordinate": [10, 10]}), "coordinate", "element"));
            assert_eq!(e.code, code::BAD_REQUEST);
            assert!(e.message.contains("99"));
        }

        // 有截图时合法截图坐标映射到全局点；越界拒绝
        let (shot, d) = real_shot();
        let region = shot.region;
        state.shot = Some(shot);
        let t = match ok(target(&state, &json!({"coordinate": [500, 400]}), "coordinate", "element")) {
            Some(t) => t,
            None => panic!("期望返回坐标目标"),
        };
        assert!(t.element.is_none());
        let expected_gx = d.bounds.x + region.x + region.w * 0.5;
        let expected_gy = d.bounds.y + region.y + region.h * 0.5;
        assert!((t.x - expected_gx).abs() < 1e-6 && (t.y - expected_gy).abs() < 1e-6);

        for coord in [json!([-1, 0]), json!([0, -0.5]), json!([1000, 0]), json!([0, 800])] {
            let e = err_of(target(&state, &json!({"coordinate": coord}), "coordinate", "element"));
            assert_eq!(e.code, code::BAD_REQUEST);
            assert!(e.message.contains("超出截图范围"), "越界提示：{}", e.message);
        }
        // 左上角像素有效，右边和下边不包含在图像内
        assert!(ok(target(&state, &json!({"coordinate": [0, 0]}), "coordinate", "element")).is_some());

        // 没给 element 也没给 coordinate 时返回 Ok(None)，required_target 转为 BAD_REQUEST
        assert!(ok(target(&state, &json!({}), "coordinate", "element")).is_none());
        assert_eq!(err_of(required_target(&state, &json!({}))).code, code::BAD_REQUEST);
        assert!(required_target(&state, &json!({"coordinate": [1, 2]})).is_ok());
    }

    #[test]
    fn 目标解析_无截图时拒绝用坐标() {
        let state = State::default();
        let e = err_of(target(&state, &json!({"coordinate": [10, 10]}), "coordinate", "element"));
        assert_eq!(e.code, code::BAD_REQUEST);
        assert!(e.message.contains("screenshot"));
    }

    #[test]
    fn modifiers_解析与错误码() {
        assert!(ok(modifiers(&json!({}))).is_empty());
        assert_eq!(ok(modifiers(&json!({"text": "cmd+shift"}))), F::CGEventFlagCommand | F::CGEventFlagShift);
        assert_eq!(err_of(modifiers(&json!({"text": "bogus-mod"}))).code, code::BAD_REQUEST);
    }

    #[test]
    fn run_与_act_参数错误在动作前返回() {
        let mut state = State::default();
        assert_eq!(err_of(run(&mut state, &json!({}), &|| false)).code, code::BAD_REQUEST);
        assert_eq!(err_of(run(&mut state, &json!({"action": "   "}), &|| false)).code, code::BAD_REQUEST);
        let e = err_of(act(&mut state, "not_a_real_action", &json!({}), &|| false));
        assert_eq!(e.code, code::BAD_REQUEST);
        assert!(e.message.contains("not_a_real_action"));
        assert!(state.shot.is_none() && state.elements.is_empty());
    }

    #[test]
    fn 等待只匹配目标窗口的控件内容() {
        let tree = "App: App\nWindow:\n [1] button \"Submit\" (enabled)\n [2] text value=\"Saved\"\nOther windows: Other\nMenu bar:\n [3] menu \"Save As\"";
        for text in ["Submit", "Saved"] {
            assert!(window_text_contains(tree, text));
        }
        for text in ["App", "Other", "Save As", "button", "enabled"] {
            assert!(!window_text_contains(tree, text));
        }
    }

    #[test]
    fn 快照刷新后旧编号不会指向新控件() {
        let old = next_element_number();
        let new = next_element_number();
        let raw = "App: Test\nWindow:\n  [1] Button\n";
        assert!(format_element_numbers(raw, &[old]).contains(&format!("[{old}]")));
        assert!(format_element_numbers(raw, &[new]).contains(&format!("[{new}]")));
        assert_ne!(old, new);
        let state = State { element_numbers: vec![new], ..Default::default() };
        assert!(element_at(&state, old as i64).is_err());
    }

    #[test]
    fn 切换会话清除旧目标与截图() {
        let mut state = State::default();
        state.bind("a");
        state.front_pid = Some(55);
        state.shot = Some(real_shot().0);
        state.bind("a");
        assert!(state.shot.is_some());
        // 模拟在本地预览开始前就取消，不向系统申请权限或截屏。
        assert!(run(&mut state, &json!({"action":"screenshot"}), &|| true).is_err());
        assert!(state.shot.is_some());
        state.bind("b");
        assert!(state.front_pid.is_none() && state.shot.is_none());
    }

    // ---- 来源观测 ------------------------------------------------------------------------------

    #[test]
    fn 观测id_进程内唯一且带进程号() {
        let a = next_observation();
        let b = next_observation();
        assert_ne!(a, b);
        assert!(a.starts_with(&format!("{}:", std::process::id())), "{a}");
    }

    #[test]
    fn 坐标与元素动作需要来源观测_按键与纯文本不需要() {
        assert!(uses_observation(&json!({"action":"left_click","coordinate":[1,2]})));
        assert!(uses_observation(&json!({"action":"left_click_drag","start_coordinate":[1,2]})));
        assert!(uses_observation(&json!({"action":"left_click","element":3})));
        assert!(uses_observation(&json!({"action":"left_click_drag","to_element":3})));
        assert!(uses_observation(&json!({"action":"type","text":"x","element":3})));
        assert!(uses_observation(&json!({"action":"set_value","element":3,"text":"x"})));
        assert!(!uses_observation(&json!({"action":"type","text":"x"})));
        assert!(!uses_observation(&json!({"action":"key","text":"cmd+s"})));
        assert!(!uses_observation(&json!({"action":"screenshot"})));
    }

    #[test]
    fn 观测核对_匹配放行_过期缺失与不带都拒绝() {
        let current = State { observation: Some("9:9".into()), ..Default::default() };
        assert!(check_observation(&current, &json!({"coordinate":[1,2],"_observation":"9:9"})).is_ok());
        // 模型试图自己编一个观测：不是当前有效的那个。
        let stale = err_of(check_observation(&current, &json!({"coordinate":[1,2],"_observation":"9:8"})));
        assert_eq!(stale.code, code::BLOCKED);
        assert!(stale.message.contains("来源观测已失效"), "{}", stale.message);
        // 没带观测：参数错误，提示重新观察。
        let missing = err_of(check_observation(&current, &json!({"coordinate":[1,2]})));
        assert_eq!(missing.code, code::BAD_REQUEST);
        assert!(missing.message.contains("缺少来源观测"), "{}", missing.message);
        // 还没有任何观测（新会话、换窗、辅助进程刚重启）：安全拒绝。
        let none = State::default();
        let e = err_of(check_observation(&none, &json!({"element":3,"_observation":"9:9"})));
        assert_eq!(e.code, code::BLOCKED);
        assert!(e.message.contains("没有可用的来源观测"), "{}", e.message);
    }

    /// 拒绝必须发生在任何系统查询与原生输入之前：用无效的 pid 让通过观测门的动作在下一道检查停下，
    /// 而被观测门拒绝的动作连「前台应用」这一步都没走到（错误是观测错误，不是前台不符）。
    #[test]
    fn 观测不匹配时在触碰系统前拒绝_不会发出输入() {
        let stale = |p: &Value| {
            act(
                &mut State { observation: Some("9:9".into()), front_pid: Some(i32::MIN), ..Default::default() },
                p["action"].as_str().unwrap(),
                p,
                &|| false,
            )
        };
        for p in [
            json!({"action":"left_click","coordinate":[1,2],"_observation":"0:1"}),
            json!({"action":"double_click","coordinate":[1,2],"_observation":"0:1"}),
            json!({"action":"scroll","coordinate":[1,2],"_observation":"0:1"}),
            json!({"action":"left_click_drag","start_coordinate":[1,2],"coordinate":[3,4],"_observation":"0:1"}),
            json!({"action":"type","text":"x","element":3,"_observation":"0:1"}),
            json!({"action":"set_value","element":3,"text":"x","_observation":"0:1"}),
            json!({"action":"left_click","coordinate":[1,2]}),
        ] {
            let e = err_of(stale(&p));
            assert!(e.message.contains("来源观测"), "{}: {} {}", p["action"], e.code, e.message);
        }
        // 观测匹配时 `check_observation` 放行（见上一个用例）；之后才轮到前台应用、窗口与焦点检查，
        // 那些需要真实系统查询，单元测试不在此触发。
    }

    #[test]
    fn 换会话或窗口变化后观测失效() {
        let mut state = State::default();
        state.bind("a");
        state.observation = Some("1:1".into());
        state.bind("a");
        assert_eq!(state.observation.as_deref(), Some("1:1"), "同会话不换观测");
        state.bind("b");
        assert!(state.observation.is_none(), "切换会话后观测失效");

        // 换了前台应用：窗口变了 → 作废。
        let mut state = State {
            front_pid: Some(7),
            observation: Some("1:2".into()),
            shot: Some(real_shot().0),
            ..Default::default()
        };
        assert!(state.window_changed(8, None));
        state.invalidate_observation();
        assert!(state.observation.is_none() && state.shot.is_none(), "换应用后截图与观测一起作废");

        // 没有窗口身份（无辅助功能权限或应用无窗口）时无法确认是同一扇窗口：同一应用也按已变化处理，保守作废。
        let state = State { front_pid: Some(7), ..Default::default() };
        assert!(state.window_changed(7, None));
    }

    #[test]
    fn 拒绝等同整屏的区域且不实际截屏() {
        let state = State::default();
        let d = display::main();
        let region = Some([0., 0., d.bounds.w, d.bounds.h]);
        assert_eq!(err_of(screenshot_area(&state, Some(1), region, false)).code, code::BLOCKED);
        assert!(screenshot_area(&state, Some(1), region, true).is_ok());
    }

    #[test]
    fn take_screenshot_非法显示器与非法区域在截屏前拒绝() {
        let mut state = State::default();
        for idx in [Some(0), Some(999), Some(usize::MAX)] {
            let e = err_of(take_screenshot(&mut state, (idx, None, false)));
            assert_eq!(e.code, code::BAD_REQUEST);
        }

        let d = display::all().into_iter().next().unwrap();
        for region in [
            [0.0, 0.0, 2.0, 10.0],
            [0.0, 0.0, 10.0, 2.0],
            [-1.0, 0.0, 100.0, 100.0],
            [0.0, -5.0, 100.0, 100.0],
            [0.0, 0.0, d.bounds.w + 1.0, 100.0],
            [0.0, 0.0, 100.0, d.bounds.h + 1.0],
            [0.0, 0.0, f64::NAN, 100.0],
        ] {
            let e = err_of(take_screenshot(&mut state, (None, Some(region), false)));
            assert_eq!(e.code, code::BAD_REQUEST);
        }
        assert!(state.shot.is_none(), "参数校验失败绝不应生成截图或修改 State.shot");
    }

    #[test]
    fn zoom_非法区域在截屏前拒绝() {
        let mut state = State::default();
        assert_eq!(err_of(zoom(&mut state, &json!({}))).code, code::BAD_REQUEST);
        let e = err_of(zoom(&mut state, &json!({"region": [0, 0, 50, 50]})));
        assert_eq!(e.code, code::BAD_REQUEST);
        assert!(e.message.contains("screenshot"));

        let (shot, _) = real_shot();
        state.shot = Some(shot);
        assert_eq!(err_of(zoom(&mut state, &json!({"region": [0, 0, 3, 50]}))).code, code::BAD_REQUEST);
        assert_eq!(err_of(zoom(&mut state, &json!({"region": [0, 0, 50, 3]}))).code, code::BAD_REQUEST);
        // 写反的坐标先归一化，再检查大小：归一化后只有 2 像素宽仍报太小
        assert_eq!(err_of(zoom(&mut state, &json!({"region": [10, 10, 8, 40]}))).message, ::djg_l10n::t!("区域太小"));
        assert!(err_of(zoom(&mut state, &json!({"region": [-1, 0, 50, 50]}))).message.contains("超出截图范围"));
        assert!(err_of(zoom(&mut state, &json!({"region": [0, 0, 1001, 50]}))).message.contains("超出截图范围"));
        assert!(err_of(zoom(&mut state, &json!({"region": [0, 0, 50, 801]}))).message.contains("超出截图范围"));
        assert!(err_of(zoom(&mut state, &json!({"region":[0,0,1000,800]}))).message.contains("整屏"));
        assert_eq!(state.shot.as_ref().map(|s| (s.out_w, s.out_h)), Some((1000, 800)), "失败不改变原截图信息");
    }
}
