//! 注入鼠标与键盘事件（CGEvent）。需要「辅助功能」授权；没有授权时事件会被系统悄悄丢掉，
//! 所以调用方要先检查授权。

use std::thread::sleep;
use std::time::Duration;

use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGKeyCode, CGMouseButton, EventField, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;

const KEY_RETURN: CGKeyCode = 0x24;
const KEY_TAB: CGKeyCode = 0x30;

fn ms(n: u64) {
    sleep(Duration::from_millis(n));
}

fn source() -> Result<CGEventSource, String> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState).map_err(|_| ::djg_l10n::t!("无法创建事件源").to_string())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

impl Button {
    fn cg(self) -> CGMouseButton {
        match self {
            Self::Left => CGMouseButton::Left,
            Self::Right => CGMouseButton::Right,
            Self::Middle => CGMouseButton::Center,
        }
    }

    fn down(self) -> CGEventType {
        match self {
            Self::Left => CGEventType::LeftMouseDown,
            Self::Right => CGEventType::RightMouseDown,
            Self::Middle => CGEventType::OtherMouseDown,
        }
    }

    fn up(self) -> CGEventType {
        match self {
            Self::Left => CGEventType::LeftMouseUp,
            Self::Right => CGEventType::RightMouseUp,
            Self::Middle => CGEventType::OtherMouseUp,
        }
    }
}

fn post_mouse(
    kind: CGEventType,
    x: f64,
    y: f64,
    button: Button,
    click_state: i64,
    flags: CGEventFlags,
) -> Result<(), String> {
    let ev = CGEvent::new_mouse_event(source()?, kind, CGPoint::new(x, y), button.cg())
        .map_err(|_| ::djg_l10n::t!("无法创建鼠标事件").to_string())?;
    if click_state > 0 {
        ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
    }
    if !flags.is_empty() {
        ev.set_flags(flags);
    }
    ev.post(CGEventTapLocation::HID);
    Ok(())
}

/// 鼠标现在的位置（全局坐标，点）。
pub fn cursor() -> Option<(f64, f64)> {
    let ev = CGEvent::new(source().ok()?).ok()?;
    let p = ev.location();
    Some((p.x, p.y))
}

pub fn move_to(x: f64, y: f64) -> Result<(), String> {
    post_mouse(CGEventType::MouseMoved, x, y, Button::Left, 0, CGEventFlags::empty())
}

/// 点击 `count` 次（2 是双击，3 是三击）。`flags` 是点击时按住的修饰键。
pub fn click(x: f64, y: f64, button: Button, count: u32, flags: CGEventFlags) -> Result<(), String> {
    move_to(x, y)?;
    ms(40);
    for n in 1..=count {
        post_mouse(button.down(), x, y, button, i64::from(n), flags)?;
        ms(30);
        post_mouse(button.up(), x, y, button, i64::from(n), flags)?;
        if n < count {
            ms(60);
        }
    }
    Ok(())
}

/// 按住左键从 `from` 拖到 `to`，中间分很多小步，免得应用来不及反应。
pub fn drag(from: (f64, f64), to: (f64, f64), flags: CGEventFlags) -> Result<(), String> {
    move_to(from.0, from.1)?;
    ms(80);
    post_mouse(CGEventType::LeftMouseDown, from.0, from.1, Button::Left, 1, flags)?;
    // 确保中途任何一步失败或 panic 时都会补发 LeftMouseUp，避免系统左键永久卡死在按下态。
    struct MouseUpGuard {
        pos: (f64, f64),
        flags: CGEventFlags,
        released: bool,
    }
    impl Drop for MouseUpGuard {
        fn drop(&mut self) {
            if !self.released {
                let _ = post_mouse(CGEventType::LeftMouseUp, self.pos.0, self.pos.1, Button::Left, 1, self.flags);
            }
        }
    }
    let mut guard = MouseUpGuard { pos: from, flags, released: false };
    ms(120);
    let dist = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt();
    let steps = (dist / 20.0).clamp(10.0, 60.0) as u32;
    for i in 1..=steps {
        let t = f64::from(i) / f64::from(steps);
        let (x, y) = (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
        guard.pos = (x, y);
        post_mouse(CGEventType::LeftMouseDragged, x, y, Button::Left, 0, flags)?;
        ms(10);
    }
    ms(80);
    guard.released = true;
    post_mouse(CGEventType::LeftMouseUp, to.0, to.1, Button::Left, 1, flags)
}

/// 在 (x, y) 处滚动。`dx`/`dy` 以「行」为单位，向右、向下为正。
pub fn scroll(x: f64, y: f64, dx: i32, dy: i32, flags: CGEventFlags) -> Result<(), String> {
    move_to(x, y)?;
    ms(30);
    let src = source()?;
    let (mut rx, mut ry) = (dx, dy);
    while rx != 0 || ry != 0 {
        let sx = rx.clamp(-3, 3);
        let sy = ry.clamp(-3, 3);
        rx -= sx;
        ry -= sy;
        // 滚轮事件里正数是向上/向左，和「向下/向右为正」相反
        let ev = CGEvent::new_scroll_event(src.clone(), ScrollEventUnit::LINE, 2, -sy, -sx, 0)
            .map_err(|_| ::djg_l10n::t!("无法创建滚动事件").to_string())?;
        if !flags.is_empty() {
            ev.set_flags(flags);
        }
        ev.post(CGEventTapLocation::HID);
        ms(12);
    }
    Ok(())
}

fn flush_text(buf: &mut Vec<u16>) -> Result<(), String> {
    if buf.is_empty() {
        return Ok(());
    }
    let src = source()?;
    for down in [true, false] {
        let ev = CGEvent::new_keyboard_event(src.clone(), 0, down)
            .map_err(|_| ::djg_l10n::t!("无法创建键盘事件").to_string())?;
        ev.set_string_from_utf16_unchecked(buf);
        ev.post(CGEventTapLocation::HID);
    }
    buf.clear();
    ms(8);
    Ok(())
}

/// 逐字输入一段文字。任意 Unicode 都行（不依赖键盘布局）；换行和制表符用回车、Tab 键。
pub fn type_text(text: &str) -> Result<(), String> {
    let mut buf: Vec<u16> = Vec::new();
    for ch in text.chars() {
        match ch {
            '\n' | '\r' => {
                flush_text(&mut buf)?;
                tap(KEY_RETURN, CGEventFlags::empty())?;
            }
            '\t' => {
                flush_text(&mut buf)?;
                tap(KEY_TAB, CGEventFlags::empty())?;
            }
            c => {
                let mut units = [0u16; 2];
                buf.extend_from_slice(c.encode_utf16(&mut units));
                // 一个事件最多带 20 个 UTF-16 单位；整字符压入后再判断，不会把代理对拆开
                if buf.len() >= 16 {
                    flush_text(&mut buf)?;
                }
            }
        }
    }
    flush_text(&mut buf)
}

fn tap(code: CGKeyCode, flags: CGEventFlags) -> Result<(), String> {
    let src = source()?;
    for down in [true, false] {
        let ev = CGEvent::new_keyboard_event(src.clone(), code, down)
            .map_err(|_| ::djg_l10n::t!("无法创建键盘事件").to_string())?;
        ev.set_flags(flags);
        ev.post(CGEventTapLocation::HID);
        if down {
            ms(15);
        }
    }
    ms(10);
    Ok(())
}

/// 一个按键组合：按住的修饰键 + 一个键。
#[derive(Clone, Debug)]
pub struct Chord {
    pub flags: CGEventFlags,
    pub code: CGKeyCode,
    /// 规整后的写法，用于回报。
    pub label: String,
}

/// 把 `"cmd+shift+t"`、`"Return"`、`"cmd+a Delete"`（空格分隔表示依次按下）解析成按键序列。
pub fn parse_keys(spec: &str) -> Result<Vec<Chord>, String> {
    let chords: Result<Vec<Chord>, String> = spec.split_whitespace().map(parse_chord).collect();
    let chords = chords?;
    if chords.is_empty() {
        return Err(::djg_l10n::t!("没有指定按键").to_string());
    }
    Ok(chords)
}

pub fn parse_modifiers(spec: &str) -> Result<CGEventFlags, String> {
    let mut flags = CGEventFlags::empty();
    for part in spec.split(['+', ' ', ',']).map(str::trim).filter(|s| !s.is_empty()) {
        flags |= modifier(part).ok_or_else(
            || ::djg_l10n::t!("不认识的修饰键「{part}」（可用：cmd、ctrl、alt/option、shift、fn）"; part: part),
        )?;
    }
    Ok(flags)
}

fn modifier(name: &str) -> Option<CGEventFlags> {
    Some(match name.to_lowercase().as_str() {
        "cmd" | "command" | "super" | "meta" | "win" => CGEventFlags::CGEventFlagCommand,
        "ctrl" | "control" => CGEventFlags::CGEventFlagControl,
        "alt" | "option" | "opt" => CGEventFlags::CGEventFlagAlternate,
        "shift" => CGEventFlags::CGEventFlagShift,
        "fn" => CGEventFlags::CGEventFlagSecondaryFn,
        _ => return None,
    })
}

fn parse_chord(spec: &str) -> Result<Chord, String> {
    // 「+」本身是个键：`cmd++` 或单独的 `+`
    let (mods, key) = match spec.rfind('+') {
        Some(0) if spec.len() == 1 => ("", "+"),
        Some(i) if i + 1 == spec.len() => (spec[..i].trim_end_matches('+'), "+"),
        Some(i) => (&spec[..i], &spec[i + 1..]),
        None => ("", spec),
    };
    let flags = if mods.is_empty() { CGEventFlags::empty() } else { parse_modifiers(mods)? };
    let name = key.to_lowercase();
    let code = key_code(&name)
        .ok_or_else(|| ::djg_l10n::t!("不认识的按键「{key}」。要输入文字请用 type；功能键请用 f1–f12、return、tab 等名字"; key: key))?;
    Ok(Chord { flags, code, label: spec.to_string() })
}

fn key_code(name: &str) -> Option<CGKeyCode> {
    Some(match name {
        "a" => 0x00,
        "s" => 0x01,
        "d" => 0x02,
        "f" => 0x03,
        "h" => 0x04,
        "g" => 0x05,
        "z" => 0x06,
        "x" => 0x07,
        "c" => 0x08,
        "v" => 0x09,
        "b" => 0x0B,
        "q" => 0x0C,
        "w" => 0x0D,
        "e" => 0x0E,
        "r" => 0x0F,
        "y" => 0x10,
        "t" => 0x11,
        "1" => 0x12,
        "2" => 0x13,
        "3" => 0x14,
        "4" => 0x15,
        "6" => 0x16,
        "5" => 0x17,
        "=" | "+" | "equal" | "equals" | "plus" => 0x18,
        "9" => 0x19,
        "7" => 0x1A,
        "-" | "minus" => 0x1B,
        "8" => 0x1C,
        "0" => 0x1D,
        "]" | "rightbracket" => 0x1E,
        "o" => 0x1F,
        "u" => 0x20,
        "[" | "leftbracket" => 0x21,
        "i" => 0x22,
        "p" => 0x23,
        "return" | "enter" => KEY_RETURN,
        "l" => 0x25,
        "j" => 0x26,
        "'" | "quote" => 0x27,
        "k" => 0x28,
        ";" | "semicolon" => 0x29,
        "\\" | "backslash" => 0x2A,
        "," | "comma" => 0x2B,
        "/" | "slash" => 0x2C,
        "n" => 0x2D,
        "m" => 0x2E,
        "." | "period" | "dot" => 0x2F,
        "tab" => KEY_TAB,
        "space" => 0x31,
        "`" | "grave" | "backtick" => 0x32,
        // Mac 上标着 Delete 的键其实是退格
        "backspace" | "delete" => 0x33,
        "escape" | "esc" => 0x35,
        "forwarddelete" | "del" => 0x75,
        "home" => 0x73,
        "end" => 0x77,
        "pageup" | "page_up" | "pgup" => 0x74,
        "pagedown" | "page_down" | "pgdn" => 0x79,
        "left" | "arrowleft" | "leftarrow" => 0x7B,
        "right" | "arrowright" | "rightarrow" => 0x7C,
        "down" | "arrowdown" | "downarrow" => 0x7D,
        "up" | "arrowup" | "uparrow" => 0x7E,
        "f1" => 0x7A,
        "f2" => 0x78,
        "f3" => 0x63,
        "f4" => 0x76,
        "f5" => 0x60,
        "f6" => 0x61,
        "f7" => 0x62,
        "f8" => 0x64,
        "f9" => 0x65,
        "f10" => 0x6D,
        "f11" => 0x67,
        "f12" => 0x6F,
        _ => return None,
    })
}

/// 会锁屏、退出登录、强制退出的组合键：不替用户按。
pub fn blocked_reason(chord: &Chord) -> Option<&'static str> {
    use CGEventFlags as F;
    let cmd = chord.flags.contains(F::CGEventFlagCommand);
    let ctrl = chord.flags.contains(F::CGEventFlagControl);
    let alt = chord.flags.contains(F::CGEventFlagAlternate);
    let shift = chord.flags.contains(F::CGEventFlagShift);
    match chord.code {
        0x0C if cmd && ctrl => Some(::djg_l10n::t!("这个组合键会锁定屏幕")),
        0x0C if cmd && shift => Some(::djg_l10n::t!("这个组合键会退出当前用户的登录")),
        0x35 if cmd && alt => Some(::djg_l10n::t!("这个组合键会打开强制退出窗口")),
        _ => None,
    }
}

/// 依次按下一串组合键。
pub fn press(chords: &[Chord]) -> Result<(), String> {
    for c in chords {
        tap(c.code, c.flags)?;
        ms(40);
    }
    Ok(())
}
