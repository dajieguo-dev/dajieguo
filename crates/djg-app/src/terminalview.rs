//! 终端的界面：把终端模型的屏幕画出来，并把键盘、鼠标、输入法的输入交给它。
//!
//! 屏幕是自己画的（每一格的底色、文字、光标、选区），不是一堆文本控件：这样才对得齐格子，
//! 也跟得上输出的速度。制表符与方块字符直接画成色块，不依赖字体，边框才连得上。

use std::borrow::Cow;
use std::ops::Range;

use alacritty_terminal::grid::{Dimensions as _, Scroll};
use alacritty_terminal::index::{Column, Line, Point as CellPoint, Side};
use alacritty_terminal::selection::SelectionType;
use alacritty_terminal::term::TermMode;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Rgb};
use gpui_kit::component::input as text;
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};

use crate::keymap::bind;
use crate::kit;
use crate::prelude::*;
use crate::terminal::{Link, Metrics, Terminal, palette};

actions!(terminal, [ClearScreen, CloseTerminal, NextTerminal, PrevTerminal]);

/// 文字区离四边的空隙。
const PAD_X: f32 = 10.;
const PAD_TOP: f32 = 6.;
const PAD_BOTTOM: f32 = 4.;

pub fn bind_keys(cx: &mut App) {
    let mut bindings = Vec::new();
    if cfg!(target_os = "macos") {
        bindings.extend([
            bind("cmd-c", text::Copy, Some("Terminal"), cx),
            bind("cmd-v", text::Paste, Some("Terminal"), cx),
            bind("cmd-a", text::SelectAll, Some("Terminal"), cx),
            bind("cmd-k", ClearScreen, Some("Terminal"), cx),
            bind("cmd-w", CloseTerminal, Some("Terminal"), cx),
        ]);
    } else {
        // Ctrl+C、Ctrl+V 等是给 shell 的（中断、行编辑），复制粘贴用 Ctrl+Shift，和各家终端一致
        bindings.extend([
            bind("ctrl-shift-c", text::Copy, Some("Terminal"), cx),
            bind("ctrl-shift-v", text::Paste, Some("Terminal"), cx),
            bind("ctrl-shift-a", text::SelectAll, Some("Terminal"), cx),
            bind("ctrl-shift-k", ClearScreen, Some("Terminal"), cx),
            bind("ctrl-shift-w", CloseTerminal, Some("Terminal"), cx),
        ]);
        // 根视图把 Ctrl+C 绑成了复制，应用自己的快捷键在这些系统上是 Ctrl+字母，会盖掉 shell 里同样的键
        //（Ctrl+C 中断、Ctrl+K 删到行尾、Ctrl+W 删一个词、tmux 的前缀键 Ctrl+B……）：在终端里把它们让出来，原样交给 shell
        for keys in ["ctrl-c", "ctrl-q", "ctrl-s", "ctrl-w", "ctrl-n", "ctrl-o", "ctrl-b", "ctrl-k", "ctrl-[", "ctrl-]"]
        {
            bindings.push(bind(keys, NoAction, Some("Terminal"), cx));
        }
    }
    bindings.extend([
        // 根视图把 Tab / Shift+Tab 绑成了焦点切换，在终端里让出来给 shell 补全和全屏程序
        bind("tab", NoAction, Some("Terminal"), cx),
        bind("shift-tab", NoAction, Some("Terminal"), cx),
        bind("ctrl-pagedown", NextTerminal, Some("Terminal"), cx),
        bind("ctrl-pageup", PrevTerminal, Some("Terminal"), cx),
    ]);
    cx.bind_keys(bindings);
}

/// 上一次画出来的版面：把鼠标的位置换算成格子、给输入法定位都要用。
#[derive(Clone, Copy)]
struct Frame {
    origin: Point<Pixels>,
    cell: Size<Pixels>,
    cols: usize,
    rows: usize,
    cursor: Bounds<Pixels>,
}

pub struct TerminalView {
    terminal: Entity<Terminal>,
    focus: FocusHandle,
    frame: Option<Frame>,
    /// 输入法正在组字的文字（还没真正输入）。
    marked: Option<String>,
    /// 正在用鼠标拖选。
    selecting: bool,
    /// 在鼠标模式里，当前按着的键；拖动时要带上它上报。
    pressed: Option<MouseButton>,
    /// 上一次上报鼠标移动时所在的格子，同一格里的移动不重复上报。
    last_cell: Option<(usize, usize)>,
    /// 滚轮还没凑够一行的零头。
    wheel: f32,
    /// 按着 ⌘（别的系统是 Ctrl）时鼠标指着的网址（会加下划线，点击打开）。
    link: Option<Link>,
    _subs: Vec<Subscription>,
}

impl TerminalView {
    pub fn new(terminal: Entity<Terminal>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        let subs = vec![
            cx.observe(&terminal, |this, _, cx| {
                // 屏幕在变，之前量出来的网址位置作废
                this.link = None;
                cx.notify();
            }),
            // 程序开了焦点上报（vim、tmux）就告诉它们窗口得到、失去了焦点
            cx.on_focus(&focus, window, |this, _, cx| this.focus_changed(true, cx)),
            cx.on_blur(&focus, window, |this, _, cx| this.focus_changed(false, cx)),
        ];
        Self {
            terminal,
            focus,
            frame: None,
            marked: None,
            selecting: false,
            pressed: None,
            last_cell: None,
            wheel: 0.,
            link: None,
            _subs: subs,
        }
    }

    fn focus_changed(&mut self, focused: bool, cx: &mut Context<Self>) {
        let terminal = self.terminal.read(cx);
        if terminal.mode().contains(TermMode::FOCUS_IN_OUT) {
            terminal.write(if focused { b"\x1b[I".as_slice() } else { b"\x1b[O".as_slice() });
        }
        if !focused {
            // 失焦时输入法的组字就算作废了
            self.marked = None;
        }
        cx.notify();
    }

    // ---- 键盘与剪贴板 ------------------------------------------------------------------------

    fn key_down(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let keystroke = &event.keystroke;
        let mode = self.terminal.read(cx).mode();
        // ⇧PageUp/PageDown/Home/End：翻滚动历史（全屏程序里它们是普通按键）
        let m = keystroke.modifiers;
        if m.shift && !m.control && !m.alt && !m.platform && !mode.contains(TermMode::ALT_SCREEN) {
            let scroll = match keystroke.key.as_str() {
                "pageup" => Some(Scroll::PageUp),
                "pagedown" => Some(Scroll::PageDown),
                "home" => Some(Scroll::Top),
                "end" => Some(Scroll::Bottom),
                _ => None,
            };
            if let Some(scroll) = scroll {
                self.terminal.read(cx).scroll(scroll);
                cx.notify();
                cx.stop_propagation();
                return;
            }
        }
        if let Some(bytes) = encode_key(keystroke, mode) {
            self.terminal.read(cx).input(bytes);
            cx.stop_propagation();
        }
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        if let Some(selected) = self.terminal.read(cx).selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
        }
    }

    fn paste(&mut self, cx: &mut Context<Self>) {
        if let Some(item) = cx.read_from_clipboard() {
            self.paste_item(&item, cx);
        }
    }

    /// 贴文字；剪贴板里是从访达复制的文件，就贴它们的路径。
    fn paste_item(&mut self, item: &ClipboardItem, cx: &mut Context<Self>) {
        let pasted = item.text().filter(|t| !t.is_empty()).or_else(|| {
            let paths: Vec<String> = item
                .entries()
                .iter()
                .filter_map(|entry| match entry {
                    ClipboardEntry::ExternalPaths(paths) => Some(paths.paths().to_vec()),
                    _ => None,
                })
                .flatten()
                .map(|p| shell_quote(&p.to_string_lossy()))
                .collect();
            (!paths.is_empty()).then(|| paths.join(" "))
        });
        if let Some(pasted) = pasted {
            self.terminal.read(cx).paste(&pasted);
            cx.notify();
        }
    }

    fn drop_paths(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let quoted: Vec<String> = paths.paths().iter().map(|p| shell_quote(&p.to_string_lossy())).collect();
        if !quoted.is_empty() {
            self.terminal.read(cx).paste(&format!("{} ", quoted.join(" ")));
            self.focus.focus(window, cx);
        }
    }

    // ---- 输入法 ------------------------------------------------------------------------------

    fn commit(&mut self, text: &str, cx: &mut Context<Self>) {
        self.marked = None;
        if !text.is_empty() {
            self.terminal.read(cx).input(text.as_bytes().to_vec());
        }
        cx.notify();
    }

    fn set_marked(&mut self, text: &str, cx: &mut Context<Self>) {
        self.marked = (!text.is_empty()).then(|| text.to_string());
        cx.notify();
    }

    // ---- 鼠标 --------------------------------------------------------------------------------

    /// 位置落在哪一格（行、列从 0 数，夹在屏幕之内），以及落在这一格的左半还是右半。
    fn cell_at(&self, position: Point<Pixels>) -> Option<(usize, usize, Side)> {
        let frame = self.frame?;
        let x = f32::from(position.x - frame.origin.x);
        let y = f32::from(position.y - frame.origin.y);
        let (w, h) = (f32::from(frame.cell.width), f32::from(frame.cell.height));
        let col = ((x / w).floor().max(0.) as usize).min(frame.cols.saturating_sub(1));
        let row = ((y / h).floor().max(0.) as usize).min(frame.rows.saturating_sub(1));
        let side = if x - col as f32 * w > w / 2. { Side::Right } else { Side::Left };
        Some((row, col, side))
    }

    fn cell_point(&self, row: usize, col: usize, cx: &App) -> CellPoint {
        let offset = self.terminal.read(cx).display_offset() as i32;
        CellPoint::new(Line(row as i32 - offset), Column(col))
    }

    /// 程序要鼠标（vim、tmux、htop……）时，点击与滚动是交给程序的；按住 ⇧ 则仍由我们选字。
    fn reporting(&self, shift: bool, cx: &App) -> bool {
        !shift && self.terminal.read(cx).mode().intersects(TermMode::MOUSE_MODE)
    }

    /// 向程序上报一次鼠标事件。`button`：0 左 1 中 2 右，64/65 滚轮上下。
    fn report(&self, button: u8, position: Point<Pixels>, modifiers: Modifiers, release: bool, motion: bool, cx: &App) {
        let Some((row, col, _)) = self.cell_at(position) else { return };
        let terminal = self.terminal.read(cx);
        let sgr = terminal.mode().contains(TermMode::SGR_MOUSE);
        // 老式编码里没有「哪个键松开了」，一律记作 3
        let mut code = if release && !sgr { 3 } else { button };
        if modifiers.shift {
            code += 4;
        }
        if modifiers.alt {
            code += 8;
        }
        if modifiers.control {
            code += 16;
        }
        if motion {
            code += 32;
        }
        let bytes = if sgr {
            format!("\x1b[<{code};{};{}{}", col + 1, row + 1, if release { 'm' } else { 'M' }).into_bytes()
        } else {
            // 老式编码把坐标塞进一个字节，最多表示到 222
            if col >= 222 || row >= 222 {
                return;
            }
            vec![0x1b, b'[', b'M', 32 + code, 33 + col as u8, 33 + row as u8]
        };
        terminal.write(bytes);
    }

    /// 鼠标位置上的网址。
    fn link_at(&self, position: Point<Pixels>, cx: &App) -> Option<Link> {
        let (row, col, _) = self.cell_at(position)?;
        self.terminal.read(cx).url_at(row, col)
    }

    fn mouse_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window, cx);
        // ⌘ 点击网址（别的系统是 Ctrl 点击）：交给系统浏览器（程序占着鼠标时也一样）
        if event.button == MouseButton::Left
            && event.modifiers.secondary(cx)
            && let Some(link) = self.link_at(event.position, cx)
        {
            cx.open_url(&link.url);
            return;
        }
        if self.reporting(event.modifiers.shift, cx) {
            let button = match event.button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                _ => return,
            };
            self.pressed = Some(event.button);
            self.last_cell = self.cell_at(event.position).map(|(r, c, _)| (r, c));
            self.report(button, event.position, event.modifiers, false, false, cx);
            return;
        }
        if event.button != MouseButton::Left {
            return;
        }
        let Some((row, col, side)) = self.cell_at(event.position) else { return };
        let point = self.cell_point(row, col, cx);
        let terminal = self.terminal.read(cx);
        if event.modifiers.shift && terminal.has_selection() {
            terminal.update_selection(point, side);
        } else {
            let kind = match event.click_count {
                0 | 1 => SelectionType::Simple,
                2 => SelectionType::Semantic,
                _ => SelectionType::Lines,
            };
            terminal.begin_selection(kind, point, side);
        }
        self.selecting = true;
        cx.notify();
    }

    fn mouse_move(&mut self, event: &MouseMoveEvent, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        let link =
            (event.modifiers.secondary(cx) && event.pressed_button.is_none() && bounds.contains(&event.position))
                .then(|| self.link_at(event.position, cx))
                .flatten();
        if link != self.link {
            self.link = link;
            cx.notify();
        }
        if let Some(button) = self.pressed {
            // 鼠标模式里的拖动：模式 1002/1003 才上报
            let mode = self.terminal.read(cx).mode();
            if mode.intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION) {
                let cell = self.cell_at(event.position).map(|(r, c, _)| (r, c));
                if cell != self.last_cell {
                    self.last_cell = cell;
                    let code = match button {
                        MouseButton::Left => 0,
                        MouseButton::Middle => 1,
                        _ => 2,
                    };
                    self.report(code, event.position, event.modifiers, false, true, cx);
                }
            }
            return;
        }
        if self.selecting && event.pressed_button == Some(MouseButton::Left) {
            // 拖到文字区外面就顺着滚动，选区跟着延伸
            let top = bounds.top();
            let bottom = bounds.bottom();
            if event.position.y < top {
                self.terminal.read(cx).scroll(Scroll::Delta(1));
            } else if event.position.y > bottom {
                self.terminal.read(cx).scroll(Scroll::Delta(-1));
            }
            if let Some((row, col, side)) = self.cell_at(event.position) {
                let point = self.cell_point(row, col, cx);
                self.terminal.read(cx).update_selection(point, side);
                cx.notify();
            }
            return;
        }
        // 没按键的移动：程序要全部移动（模式 1003）才上报
        if event.pressed_button.is_none()
            && !event.modifiers.shift
            && self.terminal.read(cx).mode().contains(TermMode::MOUSE_MOTION)
            && bounds.contains(&event.position)
        {
            let cell = self.cell_at(event.position).map(|(r, c, _)| (r, c));
            if cell != self.last_cell {
                self.last_cell = cell;
                self.report(3, event.position, event.modifiers, false, true, cx);
            }
        }
    }

    fn mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if let Some(button) = self.pressed.take() {
            let code = match button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                _ => 2,
            };
            self.report(code, event.position, event.modifiers, true, false, cx);
            return;
        }
        if self.selecting && event.button == MouseButton::Left {
            self.selecting = false;
            // 只是点了一下（没选到字）：清掉那个空选区
            let terminal = self.terminal.read(cx);
            if terminal.selected_text().is_none() {
                terminal.clear_selection();
            }
            cx.notify();
        }
    }

    fn scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let Some(frame) = self.frame else { return };
        let cell_h = f32::from(frame.cell.height);
        let dy = f32::from(event.delta.pixel_delta(frame.cell.height).y);
        self.wheel += dy / cell_h;
        let lines = self.wheel.trunc() as i32;
        if lines == 0 {
            return;
        }
        self.wheel -= lines as f32;
        let mode = self.terminal.read(cx).mode();
        if self.reporting(event.modifiers.shift, cx) {
            let button = if lines > 0 { 64 } else { 65 };
            for _ in 0..lines.unsigned_abs().min(10) {
                self.report(button, event.position, event.modifiers, false, false, cx);
            }
        } else if mode.contains(TermMode::ALT_SCREEN) && mode.contains(TermMode::ALTERNATE_SCROLL) {
            // 全屏程序（less、vim）没开鼠标：滚轮当作方向键
            let arrow = match (lines > 0, mode.contains(TermMode::APP_CURSOR)) {
                (true, true) => b"\x1bOA".as_slice(),
                (true, false) => b"\x1b[A".as_slice(),
                (false, true) => b"\x1bOB".as_slice(),
                (false, false) => b"\x1b[B".as_slice(),
            };
            let terminal = self.terminal.read(cx);
            for _ in 0..lines.unsigned_abs().min(10) {
                terminal.write(arrow);
            }
        } else {
            self.terminal.read(cx).scroll(Scroll::Delta(lines));
            cx.notify();
        }
    }

    fn menu(&self, view: &Entity<Self>, menu: PopupMenu, cx: &App) -> PopupMenu {
        let terminal = self.terminal.read(cx);
        let has_selection = terminal.has_selection();
        let cwd = terminal.cwd().to_path_buf();
        let (copy, send_chat, paste, all, clear) =
            (view.clone(), view.clone(), view.clone(), view.clone(), view.clone());
        menu.min_w(px(180.))
            .item(
                PopupMenuItem::new(::djg_l10n::t!("拷贝"))
                    .icon(IconName::Copy)
                    .disabled(!has_selection)
                    .on_click(move |_, _, cx| copy.update(cx, |this, cx| this.copy(cx))),
            )
            .item(
                PopupMenuItem::new(::djg_l10n::t!("发送到对话"))
                    .icon(IconName::MessageSquare)
                    .disabled(!has_selection)
                    .on_click(move |_, _, cx| {
                        let selected = send_chat.read(cx).terminal.read(cx).selected_text();
                        if let Some(selected) = selected {
                            let block = format!("```\n{selected}\n```\n");
                            crate::shell::model_of(cx).update(cx, |m, cx| m.insert_into_chat(block, cx));
                        }
                    }),
            )
            .item(
                PopupMenuItem::new(::djg_l10n::t!("粘贴"))
                    .on_click(move |_, _, cx| paste.update(cx, |this, cx| this.paste(cx))),
            )
            .item(PopupMenuItem::new(::djg_l10n::t!("全选")).on_click(move |_, _, cx| {
                all.update(cx, |this, cx| {
                    this.terminal.read(cx).select_all();
                    cx.notify();
                })
            }))
            .item(PopupMenuItem::separator())
            .item(PopupMenuItem::new(::djg_l10n::t!("清屏")).on_click(move |_, _, cx| {
                clear.update(cx, |this, cx| {
                    this.terminal.read(cx).clear();
                    cx.notify();
                })
            }))
            .item(
                PopupMenuItem::new(kit::reveal_dir_label())
                    .icon(IconName::FolderOpen)
                    .on_click(move |_, _, cx| cx.reveal_path(&cwd)),
            )
    }
}

impl Render for TerminalView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let reporting = self.terminal.read(cx).mode().intersects(TermMode::MOUSE_MODE);
        let view = cx.entity();
        let base = div()
            .id(SharedString::from(format!("terminal-{}", self.terminal.read(cx).id)))
            .size_full()
            .key_context("Terminal")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(|this, _: &text::Copy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &text::Paste, _, cx| this.paste(cx)))
            .on_action(cx.listener(|this, _: &text::SelectAll, _, cx| {
                this.terminal.read(cx).select_all();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ClearScreen, _, cx| {
                this.terminal.read(cx).clear();
                cx.notify();
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.drop_paths(paths, window, cx)))
            .child(TerminalElement { view: view.clone(), focus: self.focus.clone() });
        // 程序占用了鼠标时，右键归程序，不弹菜单
        if reporting {
            base.into_any_element()
        } else {
            base.context_menu(move |menu, _, cx| view.read(cx).menu(&view, menu, cx)).into_any_element()
        }
    }
}

impl Focusable for TerminalView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// 把 `'` 之类对 shell 有特殊意义的字符包起来，路径才能原样贴进命令行。
/// Windows 的终端是 PowerShell：单引号里一切原样，里面的单引号写两个。
fn shell_quote(path: &str) -> String {
    let plain = !path.is_empty()
        && path.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '_' | '-' | '.' | '/' | '+' | ',' | ':' | '@' | '%')
                || cfg!(windows) && c == '\\'
        });
    if plain {
        path.to_string()
    } else if cfg!(windows) {
        format!("'{}'", path.replace('\'', "''"))
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

// ---- 按键编码 ----------------------------------------------------------------------------------

/// 一次按键要写给程序的字节。普通的可打印字符返回 `None`：它们走输入法通道（要支持中文等组字）。
fn encode_key(keystroke: &Keystroke, mode: TermMode) -> Option<Cow<'static, [u8]>> {
    let m = keystroke.modifiers;
    let key = keystroke.key.as_str();
    let literal = |bytes: &'static [u8]| Some(Cow::Borrowed(bytes));

    // ⌘：只认行编辑的几个；其余是应用自己的快捷键
    if m.platform {
        return match key {
            "left" => literal(b"\x01"),
            "right" => literal(b"\x05"),
            "backspace" => literal(b"\x15"),
            _ => None,
        };
    }

    // 修饰键参数：1 + ⇧(1) + ⌥(2) + ⌃(4)
    let param = 1 + u8::from(m.shift) + 2 * u8::from(m.alt) + 4 * u8::from(m.control);
    let app_cursor = mode.contains(TermMode::APP_CURSOR);
    let owned = |s: String| Some(Cow::Owned(s.into_bytes()));
    let cursor = |letter: char| {
        if param > 1 {
            owned(format!("\x1b[1;{param}{letter}"))
        } else if app_cursor {
            owned(format!("\x1bO{letter}"))
        } else {
            owned(format!("\x1b[{letter}"))
        }
    };
    let tilde = |n: u8| {
        if param > 1 { owned(format!("\x1b[{n};{param}~")) } else { owned(format!("\x1b[{n}~")) }
    };
    let function = |letter: char| {
        if param > 1 { owned(format!("\x1b[1;{param}{letter}")) } else { owned(format!("\x1bO{letter}")) }
    };

    match key {
        "up" => return cursor('A'),
        "down" => return cursor('B'),
        "right" if m.alt && param == 3 => return literal(b"\x1bf"),
        "left" if m.alt && param == 3 => return literal(b"\x1bb"),
        "right" => return cursor('C'),
        "left" => return cursor('D'),
        "home" => return cursor('H'),
        "end" => return cursor('F'),
        "pageup" => return tilde(5),
        "pagedown" => return tilde(6),
        "insert" => return tilde(2),
        "delete" => return tilde(3),
        "f1" => return function('P'),
        "f2" => return function('Q'),
        "f3" => return function('R'),
        "f4" => return function('S'),
        "f5" => return tilde(15),
        "f6" => return tilde(17),
        "f7" => return tilde(18),
        "f8" => return tilde(19),
        "f9" => return tilde(20),
        "f10" => return tilde(21),
        "f11" => return tilde(23),
        "f12" => return tilde(24),
        "enter" => return if m.alt { literal(b"\x1b\r") } else { literal(b"\r") },
        "tab" => return if m.shift { literal(b"\x1b[Z") } else { literal(b"\t") },
        "escape" => return literal(b"\x1b"),
        "backspace" => {
            return if m.control {
                literal(b"\x08")
            } else if m.alt {
                literal(b"\x1b\x7f")
            } else {
                literal(b"\x7f")
            };
        }
        "space" if m.control => return literal(b"\x00"),
        "space" if m.alt => return literal(b"\x1b "),
        _ => {}
    }

    // 单个字符配 ⌃ 或 ⌥
    let mut chars = key.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else { return None };
    if m.control {
        let byte = match c {
            'a'..='z' => c as u8 - b'a' + 1,
            '@' | '2' | ' ' => 0,
            '[' | '3' => 0x1b,
            '\\' | '4' => 0x1c,
            ']' | '5' => 0x1d,
            '^' | '6' => 0x1e,
            '_' | '7' | '/' | '-' => 0x1f,
            '?' | '8' => 0x7f,
            _ => return None,
        };
        return Some(Cow::Owned(if m.alt { vec![0x1b, byte] } else { vec![byte] }));
    }
    if m.alt && c.is_ascii_graphic() {
        // 有的键盘布局要靠 ⌥ 打 ASCII 符号（德语布局的 ⌥L 是 @）：那是在打字，交给输入法通道
        let typed = keystroke.key_char.as_deref().is_some_and(|t| {
            let mut it = t.chars();
            matches!((it.next(), it.next()), (Some(ch), None) if ch.is_ascii_graphic() && ch != c && !ch.eq_ignore_ascii_case(&c))
        });
        if typed {
            return None;
        }
        // 否则 ⌥ 当 Meta 键：加一个 ESC 前缀（⌥B、⌥F 在 shell 里按词移动）；
        // 美式布局的 ⌥B 本来是打出「∫」，终端里没人要这个
        let c = if m.shift { c.to_ascii_uppercase() } else { c };
        return Some(Cow::Owned(vec![0x1b, c as u8]));
    }
    None
}

// ---- 输入法 ------------------------------------------------------------------------------------

struct TerminalInput {
    view: Entity<TerminalView>,
    cursor: Bounds<Pixels>,
}

impl InputHandler for TerminalInput {
    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut App) -> Option<UTF16Selection> {
        Some(UTF16Selection { range: 0..0, reversed: false })
    }

    fn marked_text_range(&mut self, _: &mut Window, cx: &mut App) -> Option<Range<usize>> {
        self.view.read(cx).marked.as_ref().map(|m| 0..m.encode_utf16().count())
    }

    fn text_for_range(
        &mut self,
        _: Range<usize>,
        _: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut App,
    ) -> Option<String> {
        None
    }

    fn replace_text_in_range(&mut self, _: Option<Range<usize>>, text: &str, _: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| view.commit(text, cx));
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<Range<usize>>,
        text: &str,
        _: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut App,
    ) {
        self.view.update(cx, |view, cx| view.set_marked(text, cx));
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| view.set_marked("", cx));
    }

    fn paste(&mut self, item: ClipboardItem, _: &mut Window, cx: &mut App) {
        self.view.update(cx, |view, cx| view.paste_item(&item, cx));
    }

    fn bounds_for_range(&mut self, _: Range<usize>, _: &mut Window, _: &mut App) -> Option<Bounds<Pixels>> {
        Some(self.cursor)
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut App) -> Option<usize> {
        None
    }

    /// 按住一个键要连续输入，不要弹出带重音字母的选择框。
    fn apple_press_and_hold_enabled(&mut self) -> bool {
        false
    }
}

// ---- 画屏幕 ------------------------------------------------------------------------------------

/// 当前主题下终端要用的颜色。
#[derive(Clone, Copy)]
struct Colors {
    foreground: Hsla,
    background: Hsla,
    cursor: Hsla,
    selection: Hsla,
    light: bool,
}

fn rgb_to_hsla(color: Rgb) -> Hsla {
    rgb((u32::from(color.r) << 16) | (u32::from(color.g) << 8) | u32::from(color.b)).into()
}

fn hsla_to_rgb(color: Hsla) -> Rgb {
    let rgba: Rgba = color.into();
    Rgb { r: (rgba.r * 255.).round() as u8, g: (rgba.g * 255.).round() as u8, b: (rgba.b * 255.).round() as u8 }
}

fn indexed(index: u8, light: bool) -> Hsla {
    let (r, g, b) = palette(index, light);
    rgb_to_hsla(Rgb { r, g, b })
}

fn resolve(color: Color, colors: &Colors, bright: bool) -> Hsla {
    match color {
        Color::Spec(rgb) => rgb_to_hsla(rgb),
        Color::Indexed(i) => indexed(i, colors.light),
        Color::Named(name) => match name {
            NamedColor::Foreground | NamedColor::BrightForeground => colors.foreground,
            NamedColor::Background => colors.background,
            NamedColor::Cursor => colors.cursor,
            NamedColor::DimForeground => colors.foreground.opacity(0.65),
            named => {
                let index = named as usize;
                match index {
                    // 加粗的文字用亮色版本
                    0..=7 => indexed(if bright { index as u8 + 8 } else { index as u8 }, colors.light),
                    8..=15 => indexed(index as u8, colors.light),
                    // DimBlack … DimWhite
                    259..=266 => indexed((index - 259) as u8, colors.light).opacity(0.65),
                    _ => colors.foreground,
                }
            }
        },
    }
}

/// 一段连续的、样式相同的文字。
struct Batch {
    row: usize,
    col: usize,
    text: String,
    /// 末尾攒下的空格（后面没有同样式的字时就丢掉，不去排版）。
    blanks: usize,
    wide: bool,
    color: Hsla,
    bold: bool,
    italic: bool,
    underline: Option<bool>,
    strike: bool,
}

struct Cursor {
    bounds: Bounds<Pixels>,
    shape: CursorShape,
    color: Hsla,
}

struct Prepaint {
    hitbox: Hitbox,
    frame: Frame,
    colors: Colors,
    rects: Vec<(Bounds<Pixels>, Hsla)>,
    lines: Vec<(Point<Pixels>, ShapedLine)>,
    glyphs: Vec<(Bounds<Pixels>, char, Hsla)>,
    cursor: Option<Cursor>,
    marked: Option<(Bounds<Pixels>, ShapedLine)>,
    thumb: Option<Bounds<Pixels>>,
    /// 鼠标指着的网址的下划线。
    link: Vec<Bounds<Pixels>>,
    mouse: bool,
    bounds: Bounds<Pixels>,
}

struct TerminalElement {
    view: Entity<TerminalView>,
    focus: FocusHandle,
}

impl IntoElement for TerminalElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TerminalElement {
    type RequestLayoutState = ();
    type PrepaintState = Prepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let scale = window.scale_factor();
        let snap = |v: f32| (v * scale).round() / scale;
        let theme = cx.theme();
        let colors = Colors {
            foreground: theme.foreground,
            background: theme.background,
            cursor: theme.foreground,
            selection: theme.selection,
            light: !theme.is_dark(),
        };
        let mut base_font = font(theme.mono_font_family.clone());
        base_font.features = FontFeatures::disable_ligatures();
        let font_size = theme.mono_font_size;

        // 一格多大：宽取 m 的字宽，高取字体的上下伸展（再高就让竖线断开了）
        let system = window.text_system().clone();
        let font_id = system.resolve_font(&base_font);
        let cell_w = system.advance(font_id, font_size, 'm').map(|s| s.width).unwrap_or(font_size * 0.6);
        // 字体给的 descent 在 macOS 上是负数，取绝对值
        let cell_h = (system.ascent(font_id, font_size) + system.descent(font_id, font_size).abs()).ceil();
        let (cell_w_f, cell_h_f) = (f32::from(cell_w).max(1.), f32::from(cell_h).max(1.));

        let origin = point(bounds.origin.x + px(PAD_X), bounds.origin.y + px(PAD_TOP));
        let usable_w = f32::from(bounds.size.width) - 2. * PAD_X;
        let usable_h = f32::from(bounds.size.height) - PAD_TOP - PAD_BOTTOM;
        let cols = ((usable_w / cell_w_f).floor() as usize).max(2);
        let rows = ((usable_h / cell_h_f).floor() as usize).max(1);

        let terminal = self.view.read(cx).terminal.clone();
        terminal.update(cx, |terminal, _| {
            terminal.set_colors(hsla_to_rgb(colors.foreground), hsla_to_rgb(colors.background));
            terminal.resize(Metrics { cols, rows, cell_width: cell_w_f, cell_height: cell_h_f });
        });

        let focused = self.focus.is_focused(window);
        let marked = self.view.read(cx).marked.clone();
        let exited = terminal.read(cx).exit().is_some();
        let grid = terminal.read(cx).grid().clone();
        let term = grid.lock();
        let content = term.renderable_content();
        let offset = content.display_offset as i32;
        let selection = content.selection;
        let mode = content.mode;
        let cursor_point = content.cursor.point;
        let cursor_shape = match content.cursor.shape {
            CursorShape::Hidden => CursorShape::Hidden,
            // shell 已经退出：没有东西在等输入了
            _ if exited => CursorShape::Hidden,
            _ if !focused => CursorShape::HollowBlock,
            shape => shape,
        };
        let cursor_row = cursor_point.line.0 + offset;
        let cursor_pos = (cursor_row, cursor_point.column.0);

        let cell_x = |col: usize| snap(f32::from(origin.x) + col as f32 * cell_w_f);
        let cell_y = |row: usize| snap(f32::from(origin.y) + row as f32 * cell_h_f);
        let cell_bounds = |row: usize, col: usize, span: usize| {
            let (x0, x1) = (cell_x(col), cell_x(col + span));
            let (y0, y1) = (cell_y(row), cell_y(row + 1));
            Bounds::new(point(px(x0), px(y0)), size(px(x1 - x0), px(y1 - y0)))
        };

        let mut rects: Vec<(Bounds<Pixels>, Hsla)> = Vec::new();
        let mut glyphs: Vec<(Bounds<Pixels>, char, Hsla)> = Vec::new();
        // 持锁期间仅收集轻量文本批次，释放 FairMutex 后再统一调用 shape_line，避免阻塞 PTY 读线程。
        let mut pending_batches: Vec<Batch> = Vec::new();
        let mut cursor_cells = 1;
        // 同一行里底色相同的连续格子合成一块：(行, 起列, 止列, 颜色)
        let mut bg_run: Option<(usize, usize, usize, Hsla)> = None;
        let mut batch: Option<Batch> = None;

        let push_batch = |batch: &mut Option<Batch>, pending: &mut Vec<Batch>| {
            let Some(b) = batch.take() else { return };
            // 攒着的末尾空格不用排
            if b.text.is_empty() {
                return;
            }
            pending.push(b);
        };

        let flush_bg = |run: &mut Option<(usize, usize, usize, Hsla)>, rects: &mut Vec<(Bounds<Pixels>, Hsla)>| {
            if let Some((row, from, to, color)) = run.take() {
                rects.push((cell_bounds(row, from, to - from), color));
            }
        };

        let mut last_row = usize::MAX;
        for cell in content.display_iter {
            let row = (cell.point.line.0 + offset) as usize;
            let col = cell.point.column.0;
            if row != last_row {
                push_batch(&mut batch, &mut pending_batches);
                flush_bg(&mut bg_run, &mut rects);
                last_row = row;
            }
            let flags = cell.flags;
            if flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                continue;
            }
            let wide = flags.contains(Flags::WIDE_CHAR);
            let span = if wide { 2 } else { 1 };

            let bright = flags.contains(Flags::BOLD);
            let mut fg = resolve(cell.fg, &colors, bright);
            let mut bg = resolve(cell.bg, &colors, false);
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            if flags.contains(Flags::DIM) {
                fg = fg.opacity(0.65);
            }
            let selected = selection.is_some_and(|s| s.contains(cell.point));
            let at_cursor = cursor_pos == (row as i32, col) && cursor_shape == CursorShape::Block;
            if at_cursor {
                fg = colors.background;
                bg = colors.cursor;
                cursor_cells = span;
            } else if selected {
                bg = bg.blend(colors.selection);
            }
            if flags.contains(Flags::HIDDEN) {
                fg = bg;
            }
            if cursor_pos == (row as i32, col) {
                cursor_cells = span;
            }

            // 底色
            let painted_bg = bg != colors.background;
            match (&mut bg_run, painted_bg) {
                (Some((r, _, to, color)), true) if *r == row && *to == col && *color == bg => *to = col + span,
                _ => {
                    flush_bg(&mut bg_run, &mut rects);
                    if painted_bg {
                        bg_run = Some((row, col, col + span, bg));
                    }
                }
            }

            // 文字
            let ch = match cell.c {
                c if c.is_control() => ' ',
                c => c,
            };
            if is_custom_glyph(ch) {
                push_batch(&mut batch, &mut pending_batches);
                glyphs.push((cell_bounds(row, col, 1), ch, fg));
                continue;
            }
            let blank = ch == ' '
                && !flags.intersects(Flags::UNDERLINE | Flags::DOUBLE_UNDERLINE | Flags::UNDERCURL | Flags::STRIKEOUT);
            let underline = if flags.intersects(Flags::UNDERCURL) {
                Some(true)
            } else if flags.intersects(Flags::ALL_UNDERLINES) {
                Some(false)
            } else {
                None
            };
            let (bold, italic, strike) =
                (flags.contains(Flags::BOLD), flags.contains(Flags::ITALIC), flags.contains(Flags::STRIKEOUT));

            if blank {
                // 空白：同一段里的空格先攒着，后面还有同样式的字再补进去
                if let Some(b) = batch.as_mut() {
                    b.blanks += 1;
                }
                continue;
            }
            let same = batch.as_ref().is_some_and(|b| {
                b.row == row
                    && b.wide == wide
                    && b.color == fg
                    && b.bold == bold
                    && b.italic == italic
                    && b.underline == underline
                    && b.strike == strike
                    // 紧挨着：上一段的末尾（含攒下的空格）正好接到这一格
                    && b.col + (b.text.chars().count() + b.blanks) * if b.wide { 2 } else { 1 } == col
            });
            if !same {
                push_batch(&mut batch, &mut pending_batches);
                batch = Some(Batch {
                    row,
                    col,
                    text: String::new(),
                    blanks: 0,
                    wide,
                    color: fg,
                    bold,
                    italic,
                    underline,
                    strike,
                });
            }
            if let Some(b) = batch.as_mut() {
                for _ in 0..std::mem::take(&mut b.blanks) {
                    b.text.push(' ');
                }
                b.text.push(ch);
                if let Some(zero) = cell.zerowidth() {
                    b.text.extend(zero.iter());
                }
            }
        }
        push_batch(&mut batch, &mut pending_batches);
        flush_bg(&mut bg_run, &mut rects);

        // 光标
        let cursor_bounds = cell_bounds(cursor_row.max(0) as usize, cursor_point.column.0, cursor_cells);
        let cursor = (cursor_shape != CursorShape::Hidden && (0..rows as i32).contains(&cursor_row))
            .then_some(Cursor { bounds: cursor_bounds, shape: cursor_shape, color: colors.cursor });

        // 滚进历史里时，右边显示一条细的位置指示
        let history = term.history_size();
        let thumb = (offset > 0 && history > 0).then(|| {
            let total = (history + rows) as f32;
            let height = f32::from(bounds.size.height);
            let thumb_h = (rows as f32 / total * height).max(24.);
            let top = (history as f32 - offset as f32) / total * height;
            Bounds::new(
                point(bounds.right() - px(6.), bounds.top() + px(top.min(height - thumb_h))),
                size(px(3.), px(thumb_h)),
            )
        });
        let mouse = mode.intersects(TermMode::MOUSE_MODE);
        // 尽早释放终端状态锁，避免耗时 shape_line 阻塞后台 PTY 读线程。
        drop(term);

        let mut lines: Vec<(Point<Pixels>, ShapedLine)> = Vec::with_capacity(pending_batches.len());
        for mut b in pending_batches {
            let mut f = base_font.clone();
            if b.bold {
                f.weight = FontWeight::BOLD;
            }
            if b.italic {
                f.style = FontStyle::Italic;
            }
            let run = TextRun {
                len: b.text.len(),
                font: f,
                color: b.color,
                background_color: None,
                underline: b.underline.map(|wavy| UnderlineStyle { thickness: px(1.), color: Some(b.color), wavy }),
                strikethrough: b.strike.then(|| StrikethroughStyle { thickness: px(1.), color: Some(b.color) }),
            };
            let width = if b.wide { cell_w * 2. } else { cell_w };
            let text = SharedString::from(std::mem::take(&mut b.text));
            let shaped = window.text_system().shape_line(text, font_size, &[run], Some(width));
            lines.push((point(px(cell_x(b.col)), px(cell_y(b.row))), shaped));
        }

        // 输入法正在组的字：盖在光标处，带下划线
        let marked_line = marked.filter(|m| !m.is_empty()).map(|m| {
            let run = TextRun {
                len: m.len(),
                font: base_font.clone(),
                color: colors.foreground,
                background_color: None,
                underline: Some(UnderlineStyle { thickness: px(1.), color: Some(colors.foreground), wavy: false }),
                strikethrough: None,
            };
            let shaped = window.text_system().shape_line(SharedString::from(m), font_size, &[run], None);
            let width = shaped.width.max(cell_w);
            (Bounds::new(cursor_bounds.origin, size(width, cursor_bounds.size.height)), shaped)
        });

        let link: Vec<Bounds<Pixels>> = self
            .view
            .read(cx)
            .link
            .iter()
            .flat_map(|l| l.spans.iter())
            .filter(|&&(row, _, _)| row < rows)
            .map(|&(row, from, to)| {
                let b = cell_bounds(row, from, to - from);
                Bounds::new(point(b.origin.x, b.bottom() - px(2.)), size(b.size.width, px(1.)))
            })
            .collect();

        Prepaint {
            hitbox,
            frame: Frame { origin, cell: size(cell_w, cell_h), cols, rows, cursor: cursor_bounds },
            colors,
            rects,
            lines,
            glyphs,
            cursor,
            marked: marked_line,
            thumb,
            link,
            mouse,
            bounds,
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let colors = prepaint.colors;
        let frame = prepaint.frame;
        window.paint_quad(fill(bounds, colors.background));

        window.handle_input(&self.focus, TerminalInput { view: self.view.clone(), cursor: frame.cursor }, cx);
        self.register_mouse(&prepaint.hitbox, prepaint.bounds, window);
        let cursor_style = if !prepaint.link.is_empty() {
            CursorStyle::PointingHand
        } else if prepaint.mouse {
            CursorStyle::Arrow
        } else {
            CursorStyle::IBeam
        };
        window.set_cursor_style(cursor_style, &prepaint.hitbox);

        for (rect, color) in std::mem::take(&mut prepaint.rects) {
            window.paint_quad(fill(rect, color));
        }
        let scale = window.scale_factor();
        for (rect, ch, color) in std::mem::take(&mut prepaint.glyphs) {
            paint_glyph(window, rect, ch, color, scale, f32::from(frame.cell.height));
        }
        for (origin, line) in std::mem::take(&mut prepaint.lines) {
            let _ = line.paint(origin, frame.cell.height, TextAlign::Left, None, window, cx);
        }

        let link_color = cx.theme().primary;
        for underline in std::mem::take(&mut prepaint.link) {
            window.paint_quad(fill(underline, link_color));
        }

        if let Some(cursor) = prepaint.cursor.take() {
            let b = cursor.bounds;
            match cursor.shape {
                CursorShape::HollowBlock => window.paint_quad(outline(b, cursor.color, BorderStyle::Solid)),
                CursorShape::Beam => {
                    window.paint_quad(fill(Bounds::new(b.origin, size(px(2.), b.size.height)), cursor.color))
                }
                CursorShape::Underline => window.paint_quad(fill(
                    Bounds::new(point(b.origin.x, b.bottom() - px(2.)), size(b.size.width, px(2.))),
                    cursor.color,
                )),
                _ => {}
            }
        }
        if let Some((rect, line)) = prepaint.marked.take() {
            window.paint_quad(fill(rect, colors.background));
            let _ = line.paint(rect.origin, frame.cell.height, TextAlign::Left, None, window, cx);
        }
        if let Some(thumb) = prepaint.thumb.take() {
            window.paint_quad(quad(
                thumb,
                px(1.5),
                colors.foreground.opacity(0.35),
                px(0.),
                transparent_black(),
                BorderStyle::Solid,
            ));
        }

        self.view.update(cx, |view, _| view.frame = Some(frame));
    }
}

impl TerminalElement {
    fn register_mouse(&self, hitbox: &Hitbox, bounds: Bounds<Pixels>, window: &mut Window) {
        let view = self.view.clone();
        let hit = hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hit.is_hovered(window) {
                view.update(cx, |view, cx| view.mouse_down(event, window, cx));
            }
        });
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |view, cx| view.mouse_move(event, bounds, cx));
            }
        });
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |view, cx| view.mouse_up(event, cx));
            }
        });
        let view = self.view.clone();
        let hit = hitbox.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hit.should_handle_scroll(window) {
                view.update(cx, |view, cx| view.scroll_wheel(event, cx));
            }
        });
    }
}

// ---- 制表符与方块字符 --------------------------------------------------------------------------

/// U+2500…257F 每个字符四个方向的笔画：左、右、上、下；0 没有，1 细，2 粗，3 双线。
const BOX: [&str; 128] = [
    "1100", "2200", "0011", "0022", "1100", "2200", "0011", "0022", "1100", "2200", "0011", "0022", "0101", "0201",
    "0102", "0202", "1001", "2001", "1002", "2002", "0110", "0210", "0120", "0220", "1010", "2010", "1020", "2020",
    "0111", "0211", "0121", "0112", "0122", "0221", "0212", "0222", "1011", "2011", "1021", "1012", "1022", "2021",
    "2012", "2022", "1101", "2101", "1201", "2201", "1102", "2102", "1202", "2202", "1110", "2110", "1210", "2210",
    "1120", "2120", "1220", "2220", "1111", "2111", "1211", "2211", "1121", "1112", "1122", "2121", "1221", "2112",
    "1212", "2221", "2212", "2122", "1222", "2222", "1100", "2200", "0011", "0022", "3300", "0033", "0301", "0103",
    "0303", "3001", "1003", "3003", "0310", "0130", "0330", "3010", "1030", "3030", "0311", "0133", "0333", "3011",
    "1033", "3033", "3301", "1103", "3303", "3310", "1130", "3330", "3311", "1133", "3333", "0101", "1001", "1010",
    "0110", "0000", "0000", "0000", "1000", "0010", "0100", "0001", "2000", "0020", "0200", "0002", "1200", "0012",
    "2100", "0021",
];

/// 这个字符由我们自己画（不交给字体）：不含双线与斜线的制表符，以及方块元素。
fn is_custom_glyph(ch: char) -> bool {
    match ch as u32 {
        code @ 0x2500..=0x257F => {
            let arms = BOX[(code - 0x2500) as usize];
            arms != "0000" && !arms.contains('3')
        }
        0x2580..=0x259F => true,
        _ => false,
    }
}

fn paint_glyph(window: &mut Window, cell: Bounds<Pixels>, ch: char, color: Hsla, scale: f32, cell_h: f32) {
    let code = ch as u32;
    // 全部换算成设备像素，边缘对齐到整像素，相邻的格子才不会露缝
    let device = |v: Pixels| f32::from(v) * scale;
    let (x0, y0) = (device(cell.origin.x).round(), device(cell.origin.y).round());
    let (x1, y1) = (device(cell.right()).round(), device(cell.bottom()).round());
    let rect = |window: &mut Window, l: f32, t: f32, r: f32, b: f32, color: Hsla| {
        if r > l && b > t {
            let bounds =
                Bounds::new(point(px(l / scale), px(t / scale)), size(px((r - l) / scale), px((b - t) / scale)));
            window.paint_quad(fill(bounds, color));
        }
    };

    if (0x2580..=0x259F).contains(&code) {
        let (w, h) = (x1 - x0, y1 - y0);
        let (mx, my) = ((x0 + w / 2.).round(), (y0 + h / 2.).round());
        let eighth_y = |n: f32| (y0 + h * n / 8.).round();
        let eighth_x = |n: f32| (x0 + w * n / 8.).round();
        match code {
            0x2580 => rect(window, x0, y0, x1, my, color),
            0x2581..=0x2587 => rect(window, x0, eighth_y(8. - (code - 0x2580) as f32), x1, y1, color),
            0x2588 => rect(window, x0, y0, x1, y1, color),
            0x2589..=0x258F => rect(window, x0, y0, eighth_x(8. - (code - 0x2588) as f32), y1, color),
            0x2590 => rect(window, mx, y0, x1, y1, color),
            0x2591 => rect(window, x0, y0, x1, y1, color.opacity(0.25)),
            0x2592 => rect(window, x0, y0, x1, y1, color.opacity(0.5)),
            0x2593 => rect(window, x0, y0, x1, y1, color.opacity(0.75)),
            0x2594 => rect(window, x0, y0, x1, eighth_y(1.), color),
            0x2595 => rect(window, eighth_x(7.), y0, x1, y1, color),
            _ => {
                // 四分之一方块：上左 1、上右 2、下左 4、下右 8
                let quadrants = match code {
                    0x2596 => 4,
                    0x2597 => 8,
                    0x2598 => 1,
                    0x2599 => 1 | 4 | 8,
                    0x259A => 1 | 8,
                    0x259B => 1 | 2 | 4,
                    0x259C => 1 | 2 | 8,
                    0x259D => 2,
                    0x259E => 2 | 4,
                    _ => 2 | 4 | 8,
                };
                if quadrants & 1 != 0 {
                    rect(window, x0, y0, mx, my, color);
                }
                if quadrants & 2 != 0 {
                    rect(window, mx, y0, x1, my, color);
                }
                if quadrants & 4 != 0 {
                    rect(window, x0, my, mx, y1, color);
                }
                if quadrants & 8 != 0 {
                    rect(window, mx, my, x1, y1, color);
                }
            }
        }
        return;
    }

    let arms: Vec<u8> = BOX[(code - 0x2500) as usize].bytes().map(|b| b - b'0').collect();
    let (left, right, up, down) = (arms[0], arms[1], arms[2], arms[3]);
    let light = (cell_h * scale / 15.).round().max(1.);
    let thick = |n: u8| if n >= 2 { light * 2. } else { light };
    let (cx, cy) = ((x0 + x1) / 2., (y0 + y1) / 2.);

    // 圆角：用一小段曲线连起两个方向
    if (0x256D..=0x2570).contains(&code) {
        let r = ((x1 - x0).min(y1 - y0) / 2.).floor();
        let (cx, cy) = ((cx - light / 2.).round() + light / 2., (cy - light / 2.).round() + light / 2.);
        let p = |x: f32, y: f32| point(px(x / scale), px(y / scale));
        let (hx, hdir) = if right > 0 { (x1, 1.) } else { (x0, -1.) };
        let (vy, vdir) = if down > 0 { (y1, 1.) } else { (y0, -1.) };
        let mut path = PathBuilder::stroke(px(light / scale));
        path.move_to(p(hx, cy));
        path.line_to(p(cx + hdir * r, cy));
        path.curve_to(p(cx, cy + vdir * r), p(cx, cy));
        path.line_to(p(cx, vy));
        if let Ok(path) = path.build() {
            window.paint_path(path, color);
        }
        return;
    }

    let vertical = if up.max(down) > 0 { thick(up.max(down)) } else { 0. };
    let horizontal = if left.max(right) > 0 { thick(left.max(right)) } else { 0. };
    let span = |center: f32, n: u8| {
        let t = thick(n);
        let start = (center - t / 2.).round();
        (start, start + t)
    };
    if left > 0 {
        let (t, b) = span(cy, left);
        rect(window, x0, t, (cx + vertical / 2.).round(), b, color);
    }
    if right > 0 {
        let (t, b) = span(cy, right);
        rect(window, (cx - vertical / 2.).round(), t, x1, b, color);
    }
    if up > 0 {
        let (l, r) = span(cx, up);
        rect(window, l, y0, r, (cy + horizontal / 2.).round(), color);
    }
    if down > 0 {
        let (l, r) = span(cx, down);
        rect(window, l, (cy - horizontal / 2.).round(), r, y1, color);
    }
}
