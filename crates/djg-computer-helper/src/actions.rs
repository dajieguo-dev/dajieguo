//! 执行一个电脑操作（`run`）：解析参数 → 动手 → 按需附上截图或界面快照。

use std::thread::sleep;
use std::time::Duration;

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

/// 最近一次整屏截图的几何信息：把模型给的截图坐标换算成屏幕上的点。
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
    shot: Option<Shot>,
    /// 最近一次界面快照里的元素，下标 + 1 就是对模型显示的编号。
    elements: Vec<Ax>,
}

// SAFETY: State 里的 CF 对象（AX 元素）是原子引用计数的，AX 接口可在任意线程调用；
// 所有访问都经过 server.rs 里的 Mutex，同一时刻只有一个线程在用。
unsafe impl Send for State {}

impl State {
    fn shot_display(&self) -> Option<(&Shot, Display)> {
        let shot = self.shot.as_ref()?;
        let d = display::all().into_iter().find(|d| d.id == shot.display_id && d.bounds == shot.display_bounds)?;
        Some((shot, d))
    }

    /// 全局坐标（点）写成模型看得懂的样子：有截图就用截图坐标。
    fn show_point(&self, gx: f64, gy: f64) -> String {
        match self.shot_display() {
            Some((shot, d)) if d.bounds.contains(gx, gy) => {
                let (x, y) = shot.to_image(&d, gx, gy);
                format!("({x}, {y})")
            }
            _ => ::djg_l10n::t!("屏幕坐标 ({}, {})", gx.round() as i64, gy.round() as i64),
        }
    }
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

pub fn run(state: &mut State, p: &Value) -> Res<RunResult> {
    let action = trimmed(p, "action").ok_or_else(|| bad(::djg_l10n::t!("缺少 `action`")))?.to_lowercase();
    let want_image = p.get("want_image").and_then(Value::as_bool).unwrap_or(false);
    if perms::screen_locked() && !matches!(action.as_str(), "list_apps" | "wait" | "cursor_position") {
        return Err(blocked(::djg_l10n::t!("屏幕现在是锁定状态，不会在锁屏时操作")));
    }
    let full_allowed = p.get("allow_full_screenshot").and_then(Value::as_bool).unwrap_or(true);
    let mut mode = Observe::from(p, want_image);
    if !full_allowed && mode.screenshot {
        mode.screenshot = false;
        mode.snapshot = true;
    }
    let mut text = String::new();
    let mut image: Option<ImageData> = None;

    match action.as_str() {
        "screenshot" => {
            let display = int(p, "display").map(|i| i.max(0) as usize);
            if want_image {
                require_screen()?;
                guard_private()?;
                let region = quad(p, "region")?;
                if region.is_none() && !full_allowed {
                    return Err(blocked(::djg_l10n::t!("请指定屏幕区域，或在设置中允许申请整屏截图。")));
                }
                let (img, desc) = take_screenshot(state, display, region)?;
                text = desc;
                image = Some(img);
            } else {
                text.push_str(::djg_l10n::t!("当前模型看不了图，改为返回界面结构：\n"));
                text.push_str(&snapshot_text(state, p, 500)?);
            }
        }
        "zoom" => {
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
            if want_image && mode.screenshot && perms::screen_recording() {
                guard_private()?;
                let (img, _) = take_screenshot(state, None, None)?;
                image = Some(img);
            }
        }
        "cursor_position" => {
            let (x, y) = input::cursor().ok_or_else(|| failed(::djg_l10n::t!("读取不到鼠标位置")))?;
            text = ::djg_l10n::t!("鼠标在 {}", state.show_point(x, y));
        }
        "list_apps" => text = list_apps(),
        "wait" => {
            let secs = p.get("duration").and_then(number).unwrap_or(1.0).clamp(0.1, 30.0);
            sleep(Duration::from_secs_f64(secs));
            text =
                ::djg_l10n::t!("已等待 {duration}"; duration: ::djg_l10n::units::duration_ms((secs * 1_000.) as u64));
            image = observe(state, mode, &mut text);
        }
        _ => {
            text = act(state, &action, p)?;
            image = observe(state, mode, &mut text);
        }
    }
    Ok(RunResult { text, image })
}

/// 会动鼠标键盘或切换应用的动作。
fn act(state: &mut State, action: &str, p: &Value) -> Res<String> {
    match action {
        "left_click" => click(state, p, Button::Left, 1),
        "right_click" => click(state, p, Button::Right, 1),
        "middle_click" => click(state, p, Button::Middle, 1),
        "double_click" => click(state, p, Button::Left, 2),
        "triple_click" => click(state, p, Button::Left, 3),
        "mouse_move" => mouse_move(state, p),
        "left_click_drag" => drag(state, p),
        "scroll" => scroll(state, p),
        "type" => type_text(state, p),
        "key" => key(p),
        "set_value" => set_value(state, p),
        "open_app" => open_app(state, p),
        "menu" => menu(state, p),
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
        _ => Ok(()),
    }
}

/// 动作之后的观察：等界面稳定，再附上截图和（或）界面结构。
fn observe(state: &mut State, mode: Observe, text: &mut String) -> Option<ImageData> {
    if !mode.screenshot && !mode.snapshot {
        return None;
    }
    sleep(SETTLE);
    let front = apps::frontmost();
    if let Some(app) = front.as_ref().filter(|a| is_private(a)) {
        text.push_str("\n\n");
        text.push_str(&private_note(app));
        return None;
    }
    let mut image = None;
    if mode.screenshot {
        match require_screen().and_then(|_| take_screenshot(state, None, None)) {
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
                state.elements = snap.elements;
                text.push_str(::djg_l10n::t!("\n\n操作之后的界面：\n"));
                text.push_str(&snap.text);
            }
            (Err(e), _) => {
                let _ = std::fmt::Write::write_str(text, &::djg_l10n::t!("\n\n（没能读取界面：{}）", e.message));
            }
            (Ok(()), None) => text.push_str(::djg_l10n::t!("\n\n（现在没有最前面的应用）")),
        }
    }
    image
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

fn take_screenshot(
    state: &mut State,
    display_index: Option<usize>,
    points: Option<[f64; 4]>,
) -> Res<(ImageData, String)> {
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
    let (w, h) = capture::fit_size(region.w, region.h, display.scale);
    let frame = capture::capture(&display, points.map(|_| region), w, h).map_err(map_capture)?;
    let image = encode(&frame)?;
    state.shot = Some(Shot { display_id: display.id, display_bounds: display.bounds, region, out_w: w, out_h: h });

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

/// 放大查看一块区域：区域用最近一次整屏截图的坐标；其他动作的坐标仍然以整屏截图为准。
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
    let sx = shot.region.w / f64::from(shot.out_w);
    let sy = shot.region.h / f64::from(shot.out_h);
    let region = Rect { x: shot.region.x + lx * sx, y: shot.region.y + ty * sy, w: (rx - lx) * sx, h: (by - ty) * sy };
    let (w, h) = capture::fit_size(region.w, region.h, display.scale);
    let frame = capture::capture(&display, Some(region), w, h).map_err(map_capture)?;
    let image = encode_quality(&frame, 95)?;
    let desc = ::djg_l10n::t!("放大 [{}, {}, {}, {}] 这块区域，得到 {w}×{h} 的图。注意：点击等动作的坐标仍然按整屏截图算，不是这张放大图。",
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
    let snap = ax::snapshot(&app, max, Duration::from_secs(5));
    state.elements = snap.elements;
    Ok(snap.text)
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
    let idx = usize::try_from(n).ok().filter(|i| *i >= 1);
    idx.and_then(|i| state.elements.get(i - 1).map(|e| (i, e.clone()))).ok_or_else(|| {
        bad(::djg_l10n::t!("没有编号为 {n} 的元素。元素编号只在最近一次 snapshot 里有效，请重新 snapshot 取一次"; n: n))
    })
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
    if x < 0.0 || y < 0.0 || x > f64::from(shot.out_w) || y > f64::from(shot.out_h) {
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

fn click(state: &mut State, p: &Value, button: Button, count: u32) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let t = required_target(state, p)?;
    let flags = modifiers(p)?;
    let verb = match (button, count) {
        (Button::Left, 1) => ::djg_l10n::t!("点击"),
        (Button::Right, _) => ::djg_l10n::t!("右键点击"),
        (Button::Middle, _) => ::djg_l10n::t!("中键点击"),
        (_, 2) => ::djg_l10n::t!("双击"),
        _ => ::djg_l10n::t!("三击"),
    };
    // 元素能直接「按下」的就不用鼠标：不动用户的光标，也不怕点偏
    if let Some((n, el)) = &t.element
        && count == 1
        && flags.is_empty()
    {
        let wanted = match button {
            Button::Left => Some("AXPress"),
            Button::Right => Some("AXShowMenu"),
            Button::Middle => None,
        };
        if let Some(action) = wanted
            && el.actions().iter().any(|a| a == action)
            && el.perform(action).is_ok()
        {
            return Ok(::djg_l10n::t!("{verb}了元素 [{n}] {}", ax::short(el); verb: verb, n: n));
        }
    }
    input::click(t.x, t.y, button, count, flags).map_err(failed)?;
    Ok(::djg_l10n::t!("{verb}了 {}", describe(&t, state); verb: verb))
}

fn mouse_move(state: &mut State, p: &Value) -> Res<String> {
    require_ax()?;
    let t = required_target(state, p)?;
    input::move_to(t.x, t.y).map_err(failed)?;
    Ok(::djg_l10n::t!("鼠标移到了 {}", describe(&t, state)))
}

fn drag(state: &mut State, p: &Value) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let from = target(state, p, "start_coordinate", "element")?
        .ok_or_else(|| bad(::djg_l10n::t!("拖拽需要起点：`start_coordinate` 或 `element`")))?;
    let to = target(state, p, "coordinate", "to_element")?
        .ok_or_else(|| bad(::djg_l10n::t!("拖拽需要终点：`coordinate` 或 `to_element`")))?;
    let flags = modifiers(p)?;
    input::drag((from.x, from.y), (to.x, to.y), flags).map_err(failed)?;
    Ok(::djg_l10n::t!("从 {} 拖到了 {}", describe(&from, state), describe(&to, state)))
}

fn scroll(state: &mut State, p: &Value) -> Res<String> {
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
    input::scroll(x, y, dx, dy, modifiers(p)?).map_err(failed)?;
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

fn guard_secure_focus() -> Res<()> {
    if let Some(app) = apps::frontmost()
        && ax::focused_is_secure(&app)
    {
        return Err(blocked(::djg_l10n::t!("键盘焦点在密码输入框里，不会代为输入。请让用户自己输入密码")));
    }
    Ok(())
}

fn type_text(state: &mut State, p: &Value) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let text = text_of(p, "text").filter(|t| !t.is_empty()).ok_or_else(|| bad(::djg_l10n::t!("type 需要 `text`")))?;
    let char_count = text.chars().count();
    if char_count > MAX_TYPE_CHARS {
        return Err(bad(
            ::djg_l10n::t!("单次输入不能超过 {max} 个字符（当前 {n} 个），请分段输入"; max: MAX_TYPE_CHARS, n: char_count),
        ));
    }
    if let Some((n, el)) = int(p, "element").map(|n| element_at(state, n)).transpose()? {
        if el.subrole() == "AXSecureTextField" {
            return Err(blocked(::djg_l10n::t!("这是密码输入框，不会代为输入。请让用户自己输入密码")));
        }
        // 先让它拿到键盘焦点；设置不了就点一下
        if el.focus().is_err() {
            let (x, y) = center_of(&el, n)?;
            input::click(x, y, Button::Left, 1, core_graphics::event::CGEventFlags::empty()).map_err(failed)?;
        }
        sleep(Duration::from_millis(120));
    }
    guard_secure_focus()?;
    input::type_text(text).map_err(failed)?;
    Ok(::djg_l10n::t!("输入了 {} 个字符", text.chars().count()))
}

fn key(p: &Value) -> Res<String> {
    require_ax()?;
    guard_private()?;
    guard_secure_focus()?;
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
    input::press(&chords).map_err(failed)?;
    Ok(::djg_l10n::t!("按下了 {spec}"; spec: spec))
}

fn set_value(state: &mut State, p: &Value) -> Res<String> {
    require_ax()?;
    guard_private()?;
    let n = int(p, "element").ok_or_else(|| bad(::djg_l10n::t!("set_value 需要 `element`（snapshot 里的编号）")))?;
    let text = text_of(p, "text").ok_or_else(|| bad(::djg_l10n::t!("set_value 需要 `text`")))?;
    let (idx, el) = element_at(state, n)?;
    if el.subrole() == "AXSecureTextField" {
        return Err(blocked(::djg_l10n::t!("这是密码输入框，不会代为输入。请让用户自己输入密码")));
    }
    el.set_text(text).map_err(|e| {
        failed(::djg_l10n::t!("元素 [{idx}] 不接受直接设值（AX 错误 {e}），改用 click 选中它再 type"; idx: idx, e: e))
    })?;
    Ok(::djg_l10n::t!("把元素 [{idx}] {} 的内容设成了 {} 个字符", ax::short(&el), text.chars().count(); idx: idx))
}

fn open_app(state: &mut State, p: &Value) -> Res<String> {
    let name = trimmed(p, "app")
        .or_else(|| trimmed(p, "text"))
        .ok_or_else(|| bad(::djg_l10n::t!("open_app 需要 `app`（应用名或 Bundle ID）")))?;
    let app = apps::open(name).map_err(failed)?;
    state.elements.clear();
    Ok(::djg_l10n::t!("已打开并切到 {}", app.label()))
}

fn menu(state: &mut State, p: &Value) -> Res<String> {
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
    let done = ax::press_menu(&app, &path).map_err(failed)?;
    state.elements.clear();
    Ok(::djg_l10n::t!("在 {} 里执行了菜单「{done}」", app.name; done: done))
}
