//! 终端：一个伪终端里跑着用户自己的 shell。
//!
//! 终端模拟（屏幕、滚动历史、选区、各种模式）和伪终端的读写都交给 `alacritty_terminal`；
//! 这里管的是：起 shell、把它的事件接到界面、改大小、前台命令与工作目录的探测。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::event_loop::{EventLoop, EventLoopSender, Msg};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::cell::Flags;
use alacritty_terminal::term::{Config, Term, TermMode};
use alacritty_terminal::tty;
use alacritty_terminal::vte::ansi::Rgb;
use gpui_kit::*;

/// 滚动历史最多留多少行。
const HISTORY: usize = 10_000;

/// 终端里最大的行数、列数（再大也只是白占内存）。
const MAX_CELLS: usize = 1000;

/// 终端的文字区：多少列、多少行，以及一格占多少像素（伪终端要知道，有的程序拿它算图片大小）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Metrics {
    pub cols: usize,
    pub rows: usize,
    pub cell_width: f32,
    pub cell_height: f32,
}

impl Metrics {
    fn window_size(&self) -> WindowSize {
        WindowSize {
            num_lines: self.rows as u16,
            num_cols: self.cols as u16,
            cell_width: self.cell_width.round() as u16,
            cell_height: self.cell_height.round() as u16,
        }
    }
}

impl Dimensions for Metrics {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

/// 把读写线程里发生的事送回界面线程。
#[derive(Clone)]
pub struct Listener {
    tx: async_channel::Sender<Event>,
    wakeup_queued: Arc<AtomicBool>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        if matches!(event, Event::Wakeup) {
            // Wakeup 语义只是「网格有新内容该重画了」，多个 Wakeup 等价于一个，合并后通道不会被洪峰塞满。
            if self.wakeup_queued.swap(true, Ordering::SeqCst) {
                return;
            }
        }
        let _ = self.tx.try_send(event);
    }
}

pub type Grid = Arc<FairMutex<Term<Listener>>>;

/// 给界面的通知。
#[derive(Clone, Debug)]
pub enum TerminalEvent {
    /// 标题、前台命令、工作目录之类变了，标签上的字要跟着换。
    Meta,
    /// shell 结束了；带退出码（被信号杀掉等拿不到时为空）。
    Exited(Option<i32>),
}

impl EventEmitter<TerminalEvent> for Terminal {}

/// 屏幕上的一个网址：地址本身，以及它占的格子（行、起列、止列；折行的网址占好几行）。
#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub url: String,
    pub spans: Vec<(usize, usize, usize)>,
}

pub struct Terminal {
    pub id: u64,
    grid: Grid,
    sender: EventLoopSender,
    metrics: Metrics,
    shell_pid: u32,
    /// 伪终端主端的一份副本，用来问「现在是谁在前台」；不在子进程里继承。（Windows 的 ConPTY 没有这个概念）
    #[cfg(unix)]
    master: Option<std::os::fd::OwnedFd>,
    /// 程序用转义序列设的标题。
    title: Option<String>,
    /// 前台正在跑的命令名（只有 shell 自己在前台时为空）。
    foreground: Option<String>,
    /// shell 当前所在的目录。
    cwd: PathBuf,
    /// shell 已经结束：`Some(退出码)`。
    exit: Option<Option<i32>>,
    /// 界面的前景色与背景色，程序用 OSC 10/11 问的时候照实回答。
    colors: (Rgb, Rgb),
    _tasks: [Task<()>; 2],
}

impl Terminal {
    /// 在 `dir` 里起一个 shell。
    pub fn start(id: u64, dir: &Path, cx: &mut App) -> Result<Entity<Self>, String> {
        let metrics = Metrics { cols: 80, rows: 24, cell_width: 8., cell_height: 16. };
        let dir = if dir.is_dir() { dir.to_path_buf() } else { home_dir() };

        let mut env: HashMap<String, String> = HashMap::new();
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert("COLORTERM".into(), "truecolor".into());
        env.insert("TERM_PROGRAM".into(), "Dajieguo".into());
        env.insert("TERM_PROGRAM_VERSION".into(), env!("CARGO_PKG_VERSION").into());
        // 从访达启动的应用没有 LANG，shell 里中文、符号就会乱码（Windows 的 ConPTY 一律是 UTF-8，不用管）
        let utf8 = ["LC_ALL", "LC_CTYPE", "LANG"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
            .is_some_and(|v| v.to_ascii_uppercase().contains("UTF-8") || v.to_ascii_uppercase().contains("UTF8"));
        if !utf8 && cfg!(unix) {
            env.insert("LANG".into(), "en_US.UTF-8".into());
        }

        // 直接起用户的 shell（不经 login）：这样记下的进程号就是 shell 本身，
        // 才问得到它在哪个目录、前台跑着什么。
        let (program, args) = login_shell();
        env.insert("SHELL".into(), program.clone());
        let options = tty::Options {
            shell: Some(tty::Shell::new(program, args)),
            working_directory: Some(dir.clone()),
            drain_on_exit: true,
            env,
            #[cfg(windows)]
            escape_args: true,
        };
        let pty =
            tty::new(&options, metrics.window_size(), id).map_err(|e| ::djg_l10n::t!("无法启动终端：{e}"; e: e))?;
        #[cfg(unix)]
        let shell_pid = pty.child().id();
        #[cfg(windows)]
        let shell_pid = pty.child_watcher().pid().map_or(0, |pid| pid.get());
        #[cfg(unix)]
        let master = dup_cloexec(&pty);

        let (tx, rx) = async_channel::unbounded();
        let wakeup_queued = Arc::new(AtomicBool::new(false));
        let listener = Listener { tx, wakeup_queued: wakeup_queued.clone() };
        let config = Config { scrolling_history: HISTORY, ..Config::default() };
        let grid: Grid = Arc::new(FairMutex::new(Term::new(config, &metrics, listener.clone())));
        let event_loop = EventLoop::new(grid.clone(), listener, pty, true, false)
            .map_err(|e| ::djg_l10n::t!("无法启动终端：{e}"; e: e))?;
        let sender = event_loop.channel();
        // 读写线程自己跑到 shell 结束；它的句柄不用管
        drop(event_loop.spawn());

        Ok(cx.new(|cx: &mut Context<Self>| {
            let events = cx.spawn(async move |this, cx| {
                while let Ok(first) = rx.recv().await {
                    // 与聊天区一样按约 16ms 一帧合批；先放掉 Wakeup 合并标志再排空队列，保证不漏刷新。
                    cx.background_executor().timer(Duration::from_millis(16)).await;
                    let mut batch = vec![first];
                    wakeup_queued.store(false, Ordering::SeqCst);
                    while let Ok(more) = rx.try_recv() {
                        batch.push(more);
                    }
                    if this.update(cx, |this, cx| this.handle(batch, cx)).is_err() {
                        break;
                    }
                }
            });
            // 前台命令与工作目录没有事件可听，隔一会儿问一次；shell 退出后即停止轮询避免空转。
            let watch = cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(1200)).await;
                    match this.update(cx, |this, cx| this.probe(cx)) {
                        Ok(true) => {}
                        _ => break,
                    }
                }
            });
            Self {
                id,
                grid,
                sender,
                metrics,
                shell_pid,
                #[cfg(unix)]
                master,
                title: None,
                foreground: None,
                cwd: dir,
                exit: None,
                colors: (Rgb { r: 0x1f, g: 0x23, b: 0x28 }, Rgb { r: 0xff, g: 0xff, b: 0xff }),
                _tasks: [events, watch],
            }
        }))
    }

    fn handle(&mut self, events: Vec<Event>, cx: &mut Context<Self>) {
        let mut meta = false;
        let mut redraw = false;
        for event in events {
            match event {
                Event::Wakeup => redraw = true,
                Event::Title(title) => {
                    self.title = Some(title).filter(|t| !t.trim().is_empty());
                    meta = true;
                }
                Event::ResetTitle => {
                    self.title = None;
                    meta = true;
                }
                // 程序问的问题（光标在哪、窗口多大、颜色是什么），答案要写回去
                Event::PtyWrite(text) => self.write(text.into_bytes()),
                Event::TextAreaSizeRequest(format) => {
                    let text = format(self.metrics.window_size());
                    self.write(text.into_bytes());
                }
                Event::ColorRequest(index, format) => {
                    let rgb = match index {
                        256 => self.colors.0,
                        257 => self.colors.1,
                        i => {
                            let (r, g, b) = palette(i.min(255) as u8, !is_dark(self.colors.1));
                            Rgb { r, g, b }
                        }
                    };
                    self.write(format(rgb).into_bytes());
                }
                // 程序要求写进剪贴板（OSC 52）
                Event::ClipboardStore(_, text) => {
                    // 限制大小，防止程序用超大载荷刷剪贴板
                    if text.len() <= 64 * 1024 {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                }
                Event::ChildExit(status) => {
                    redraw = true;
                    self.finish(status.code(), cx);
                }
                Event::Exit => {
                    redraw = true;
                    self.finish(None, cx);
                }
                Event::Bell | Event::MouseCursorDirty | Event::CursorBlinkingChange | Event::ClipboardLoad(..) => {}
            }
        }
        if meta {
            cx.emit(TerminalEvent::Meta);
        }
        if redraw {
            cx.notify();
        }
    }

    fn finish(&mut self, code: Option<i32>, cx: &mut Context<Self>) {
        if self.exit.is_some() {
            return;
        }
        self.exit = Some(code);
        self.foreground = None;
        #[cfg(unix)]
        {
            // 终端退出后尽早释放 dup 出来的 PTY master fd，避免异常退出保留标签页时长期占用句柄。
            self.master = None;
        }
        cx.emit(TerminalEvent::Exited(code));
    }

    /// 问一下前台是谁、shell 在哪个目录。返回 `false` 表示终端已退出，可停止定时轮询。
    fn probe(&mut self, cx: &mut Context<Self>) -> bool {
        if self.exit.is_some() {
            return false;
        }
        // 组长已经退出、组里别的进程还在跑时（`seq 1 9 | less`）问不到名字，但确实有命令在前台
        let foreground = self
            .foreground_pid()
            .map(|pid| sys::process_name(pid).unwrap_or_else(|| ::djg_l10n::t!("命令").to_string()));
        let cwd = sys::process_cwd(self.shell_pid);
        let mut changed = false;
        if foreground != self.foreground {
            self.foreground = foreground;
            changed = true;
        }
        if let Some(cwd) = cwd
            && cwd != self.cwd
        {
            self.cwd = cwd;
            changed = true;
        }
        if changed {
            cx.emit(TerminalEvent::Meta);
            cx.notify();
        }
        true
    }

    /// 前台进程组的组长；shell 自己在前台（没有命令在跑）时为空。
    fn foreground_pid(&self) -> Option<i32> {
        #[cfg(unix)]
        {
            let master = self.master.as_ref()?;
            let group = sys::foreground_group(master)?;
            (group > 0 && group as u32 != self.shell_pid).then_some(group)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    // ---- 读 ----------------------------------------------------------------------------------

    pub fn grid(&self) -> &Grid {
        &self.grid
    }

    pub fn mode(&self) -> TermMode {
        *self.grid.lock().mode()
    }

    /// 往上翻了多少行（0 就是停在最底下）。
    pub fn display_offset(&self) -> usize {
        self.grid.lock().grid().display_offset()
    }

    pub fn exit(&self) -> Option<Option<i32>> {
        self.exit
    }

    /// 前台有命令在跑（不是 shell 自己在等输入）。
    pub fn busy(&self) -> bool {
        self.exit.is_none() && self.foreground.is_some()
    }

    pub fn foreground(&self) -> Option<&str> {
        self.foreground.as_deref()
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// 标签上的名字：有命令在跑时用程序设的标题（没设就用命令名），闲着时用所在目录的名字
    /// （shell 自己设的标题多是“用户@主机:路径”，太长，没有信息量）。
    pub fn label(&self) -> String {
        if let Some(command) = &self.foreground {
            return match &self.title {
                Some(title) if !title.trim().is_empty() => title.trim().to_string(),
                _ => command.clone(),
            };
        }
        if self.cwd == home_dir() {
            return "~".to_string();
        }
        self.cwd
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| ::djg_l10n::t!("终端").to_string())
    }

    pub fn set_colors(&mut self, fg: Rgb, bg: Rgb) {
        self.colors = (fg, bg);
    }

    // ---- 写 ----------------------------------------------------------------------------------

    pub fn write(&self, bytes: impl Into<std::borrow::Cow<'static, [u8]>>) {
        if self.exit.is_none() {
            let _ = self.sender.send(Msg::Input(bytes.into()));
        }
    }

    /// 用户敲的字：先回到最底下（滚在历史里时也一样）、取消选区，再交给 shell。
    pub fn input(&self, bytes: impl Into<std::borrow::Cow<'static, [u8]>>) {
        {
            let mut term = self.grid.lock();
            term.selection = None;
            term.scroll_display(Scroll::Bottom);
        }
        self.write(bytes);
    }

    /// 粘贴：程序开了括号粘贴模式（vim、zsh 都会）就用转义序列把它包起来，让对方知道这是整段贴进来的。
    pub fn paste(&self, text: &str) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        if self.mode().contains(TermMode::BRACKETED_PASTE) {
            // 里面不许再出现结束标记，不然会提前结束
            let text = text.replace('\x1b', "");
            self.input(format!("\x1b[200~{text}\x1b[201~").into_bytes());
        } else {
            self.input(text.into_bytes());
        }
    }

    /// 窗口大小变了。
    pub fn resize(&mut self, metrics: Metrics) {
        let metrics =
            Metrics { cols: metrics.cols.clamp(2, MAX_CELLS), rows: metrics.rows.clamp(1, MAX_CELLS), ..metrics };
        if metrics == self.metrics {
            return;
        }
        self.metrics = metrics;
        self.grid.lock().resize(metrics);
        let _ = self.sender.send(Msg::Resize(metrics.window_size()));
    }

    // ---- 滚动、选区 --------------------------------------------------------------------------

    pub fn scroll(&self, scroll: Scroll) {
        self.grid.lock().scroll_display(scroll);
    }

    pub fn begin_selection(&self, kind: SelectionType, point: Point, side: Side) {
        self.grid.lock().selection = Some(Selection::new(kind, point, side));
    }

    pub fn update_selection(&self, point: Point, side: Side) {
        if let Some(selection) = self.grid.lock().selection.as_mut() {
            selection.update(point, side);
        }
    }

    pub fn clear_selection(&self) {
        self.grid.lock().selection = None;
    }

    pub fn has_selection(&self) -> bool {
        self.grid.lock().selection.as_ref().is_some_and(|s| !s.is_empty())
    }

    /// 选中的文字；没选或只选了空白的一格时为空。
    pub fn selected_text(&self) -> Option<String> {
        self.grid.lock().selection_to_string().filter(|t| !t.is_empty())
    }

    pub fn select_all(&self) {
        let mut term = self.grid.lock();
        let top = term.topmost_line();
        let bottom = term.bottommost_line();
        let last = term.last_column();
        let mut selection = Selection::new(SelectionType::Simple, Point::new(top, Column(0)), Side::Left);
        selection.update(Point::new(bottom, last), Side::Right);
        term.selection = Some(selection);
    }

    /// 屏幕上第 `row` 行第 `col` 列的字属于一个网址的话，返回它（⌘ 点击打开用）。
    /// 一个很长的网址会被屏幕折成几行，这里把折开的行接回去再找。
    pub fn url_at(&self, row: usize, col: usize) -> Option<Link> {
        let term = self.grid.lock();
        let grid = term.grid();
        let (rows, cols) = (grid.screen_lines() as i32, grid.columns());
        let offset = grid.display_offset() as i32;
        let line = |r: i32| Line(r - offset);
        let wraps = |r: i32| (0..rows).contains(&r) && grid[line(r)][Column(cols - 1)].flags.contains(Flags::WRAPLINE);
        let row = row as i32;
        if !(0..rows).contains(&row) {
            return None;
        }
        let (mut first, mut last) = (row, row);
        while first > 0 && wraps(first - 1) {
            first -= 1;
        }
        while last + 1 < rows && wraps(last) {
            last += 1;
        }

        // 接起来的一整段文字，每个字记着它在屏幕上的位置
        let mut chars: Vec<(char, usize, usize)> = Vec::new();
        for r in first..=last {
            for c in 0..cols {
                let cell = &grid[line(r)][Column(c)];
                if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                    continue;
                }
                chars.push((if cell.c == '\0' { ' ' } else { cell.c }, r as usize, c));
            }
        }
        let at = chars.partition_point(|&(_, r, c)| (r, c) <= (row as usize, col)).checked_sub(1)?;
        let part = |c: char| !(c.is_whitespace() || c.is_control() || "<>\"'`\\│┃║".contains(c));
        if !part(chars[at].0) {
            return None;
        }
        let mut from = at;
        while from > 0 && part(chars[from - 1].0) {
            from -= 1;
        }
        let mut to = at + 1;
        while to < chars.len() && part(chars[to].0) {
            to += 1;
        }
        let token: Vec<char> = chars[from..to].iter().map(|c| c.0).collect();
        let rel = at - from;

        // 点到的位置之前最近的一个 http(s)://
        let starts = |p: usize, scheme: &str| {
            token.len() >= p + scheme.len()
                && token[p..p + scheme.len()].iter().collect::<String>().eq_ignore_ascii_case(scheme)
        };
        let begin = (0..=rel.min(token.len().saturating_sub(1)))
            .rev()
            .find(|&p| starts(p, "http://") || starts(p, "https://"))?;

        // 句末的标点不算网址；右括号只有在里面有配对的左括号时才算
        let mut end = token.len();
        while end > begin {
            let tail = token[end - 1];
            let open = match tail {
                ')' => Some('('),
                ']' => Some('['),
                '}' => Some('{'),
                _ => None,
            };
            let trim = match open {
                Some(open) => {
                    let count = |ch: char| token[begin..end].iter().filter(|&&c| c == ch).count();
                    count(tail) > count(open)
                }
                None => ".,;:!?".contains(tail),
            };
            if !trim {
                break;
            }
            end -= 1;
        }
        let scheme = if starts(begin, "https://") { 8 } else { 7 };
        if end <= begin + scheme || rel >= end {
            return None;
        }

        let mut spans: Vec<(usize, usize, usize)> = Vec::new();
        for &(_, r, c) in &chars[from + begin..from + end] {
            match spans.last_mut() {
                Some(span) if span.0 == r => span.2 = c + 1,
                _ => spans.push((r, c, c + 1)),
            }
        }
        Some(Link { url: token[begin..end].iter().collect(), spans })
    }

    /// 清屏并丢掉滚动历史（⌘K）。
    pub fn clear(&self) {
        {
            let mut term = self.grid.lock();
            term.selection = None;
            term.grid_mut().clear_history();
        }
        // 让 shell 重画提示符：Ctrl-L
        self.input(b"\x0c".as_slice());
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.sender.send(Msg::Shutdown);
    }
}

/// Windows 的默认 shell：装了 PowerShell 7（pwsh）就用它，否则用系统自带的 Windows PowerShell，再不行 cmd。
#[cfg(windows)]
fn login_shell() -> (String, Vec<String>) {
    let in_path = |name: &str| {
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    };
    if let Some(pwsh) = in_path("pwsh.exe") {
        return (pwsh.to_string_lossy().to_string(), vec!["-NoLogo".to_string()]);
    }
    let system_root = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let powershell = system_root.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    if powershell.is_file() {
        return (powershell.to_string_lossy().to_string(), vec!["-NoLogo".to_string()]);
    }
    (std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".to_string()), Vec::new())
}

/// 用户的登录 shell 和启动参数：环境变量 SHELL，没有就查系统的用户记录，再不行用 zsh。
/// 常见的 shell 都带 `-l` 当登录 shell 跑（这样 `~/.zprofile` 里设的 PATH 才生效）。
#[cfg(unix)]
fn login_shell() -> (String, Vec<String>) {
    let program = std::env::var("SHELL")
        .ok()
        .filter(|s| Path::new(s).is_file())
        .or_else(sys::user_shell)
        .filter(|s| Path::new(s).is_file())
        .unwrap_or_else(|| if cfg!(target_os = "macos") { "/bin/zsh".into() } else { "/bin/sh".into() });
    let name = Path::new(&program).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let login = ["sh", "bash", "zsh", "fish", "dash", "ksh", "tcsh", "csh", "nu", "xonsh"].contains(&name.as_str());
    let args = if login { vec!["-l".to_string()] } else { Vec::new() };
    (program, args)
}

fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from(if cfg!(windows) { r"C:\" } else { "/" }))
}

fn is_dark(bg: Rgb) -> bool {
    (u32::from(bg.r) * 299 + u32::from(bg.g) * 587 + u32::from(bg.b) * 114) / 1000 < 128
}

#[cfg(unix)]
fn dup_cloexec(pty: &tty::Pty) -> Option<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    // SAFETY: 复制一个有效的文件描述符；成功时得到一个归我们所有的新描述符。
    let fd = unsafe { libc::fcntl(pty.file().as_raw_fd(), libc::F_DUPFD_CLOEXEC, 3) };
    (fd >= 0).then(|| unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

// ---- 调色板 ------------------------------------------------------------------------------------

/// 256 色里第 `index` 号的颜色。前 16 个按界面深浅各用一套，其余是 xterm 的标准色立方和灰阶。
pub fn palette(index: u8, light: bool) -> (u8, u8, u8) {
    const DARK: [u32; 16] = [
        0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, 0x666666, 0xf14c4c, 0x23d18b,
        0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
    ];
    const LIGHT: [u32; 16] = [
        0x000000, 0xcd3131, 0x00a000, 0x949800, 0x0451a5, 0xbc05bc, 0x0598bc, 0x555555, 0x666666, 0xcd3131, 0x14ce14,
        0xb5ba00, 0x0451a5, 0xbc05bc, 0x0598bc, 0xa5a5a5,
    ];
    let rgb = |hex: u32| (((hex >> 16) & 0xff) as u8, ((hex >> 8) & 0xff) as u8, (hex & 0xff) as u8);
    match index {
        0..=15 => rgb(if light { LIGHT[index as usize] } else { DARK[index as usize] }),
        16..=231 => {
            let i = index - 16;
            let level = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
            (level(i / 36), level((i / 6) % 6), level(i % 6))
        }
        232..=255 => {
            let v = 8 + (index - 232) * 10;
            (v, v, v)
        }
    }
}

// ---- 向系统问进程的事 --------------------------------------------------------------------------

#[cfg(not(unix))]
mod sys {
    use std::path::PathBuf;

    /// Windows 的 ConPTY 不提供前台进程和工作目录的查询：标签上只显示起始目录。
    pub fn process_name(_pid: i32) -> Option<String> {
        None
    }

    pub fn process_cwd(_pid: u32) -> Option<PathBuf> {
        None
    }
}

#[cfg(unix)]
mod sys {
    use std::os::fd::OwnedFd;
    use std::path::PathBuf;

    /// 系统用户记录里登记的登录 shell。
    pub fn user_shell() -> Option<String> {
        use std::ffi::CStr;
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut buf = vec![0 as libc::c_char; 4096];
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: 缓冲区与长度如实给出，成功时结果指针指向 `pwd`，字符串都在 `buf` 里。
        let status =
            unsafe { libc::getpwuid_r(libc::getuid(), pwd.as_mut_ptr(), buf.as_mut_ptr(), buf.len(), &mut found) };
        if status != 0 || found.is_null() {
            return None;
        }
        // SAFETY: 上面成功了，`pw_shell` 是以 0 结尾的字符串。
        let shell = unsafe { CStr::from_ptr((*found).pw_shell) }.to_string_lossy().to_string();
        (!shell.is_empty()).then_some(shell)
    }

    /// 伪终端前台进程组。
    pub fn foreground_group(master: &OwnedFd) -> Option<i32> {
        use std::os::fd::AsRawFd;
        // SAFETY: 只读地问一个有效描述符。
        let group = unsafe { libc::tcgetpgrp(master.as_raw_fd()) };
        (group > 0).then_some(group)
    }

    #[cfg(target_os = "macos")]
    pub fn process_name(pid: i32) -> Option<String> {
        let mut buf = [0u8; 256];
        // SAFETY: 缓冲区足够大，`proc_name` 只会写进去不超过给定长度的内容。
        let n = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
        (n > 0).then(|| String::from_utf8_lossy(&buf[..n as usize]).to_string())
    }

    #[cfg(target_os = "macos")]
    pub fn process_cwd(pid: u32) -> Option<PathBuf> {
        use std::ffi::CStr;
        use std::mem::MaybeUninit;
        let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
        // SAFETY: 缓冲区是一个完整的 `proc_vnodepathinfo`，大小也如实告知。
        let n =
            unsafe { libc::proc_pidinfo(pid as i32, libc::PROC_PIDVNODEPATHINFO, 0, info.as_mut_ptr().cast(), size) };
        if n < size {
            return None;
        }
        // SAFETY: 系统已经把它填满了。
        let info = unsafe { info.assume_init() };
        // SAFETY: `vip_path` 是以 0 结尾的路径。
        let path = unsafe { CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
        let path = path.to_string_lossy();
        (!path.is_empty()).then(|| PathBuf::from(path.as_ref()))
    }

    #[cfg(not(target_os = "macos"))]
    pub fn process_name(pid: i32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/comm")).ok().map(|s| s.trim().to_string())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn process_cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
}
