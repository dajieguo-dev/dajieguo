//! 终端：右侧栏里每个终端标签背后的东西——启动、关闭、重新开始、还有没有命令在跑，以及前台终端的内容。
//!
//! 每个终端在右侧栏里是一个标签（`TabKind::Terminal`），标签栏、拖动排序、右键菜单都归右侧栏的标签栏；
//! 这里只管终端本身。切走标签、收起右侧栏，终端仍在后台跑着；真正关掉标签才会结束里面的 shell。

use std::path::PathBuf;

use gpui_kit::component::ActiveTheme;

use crate::kit;
use crate::model::{Model, ModelEvent};
use crate::prelude::*;
use crate::tabs::{TabId, TabKind};
use crate::terminal::{Terminal, TerminalEvent};
use crate::terminalview::{CloseTerminal, NextTerminal, PrevTerminal, TerminalView};

/// 全局的终端句柄：退出前要问问还有没有命令在跑，关标签时要它结束对应的终端。
pub struct DockHandle(pub Entity<TerminalDock>);

impl Global for DockHandle {}

struct Item {
    terminal: Entity<Terminal>,
    view: Entity<TerminalView>,
    _sub: Subscription,
}

pub struct TerminalDock {
    model: Entity<Model>,
    items: Vec<Item>,
    next_id: u64,
    /// 下一次画完之后把键盘焦点给前台的终端（新建、切到终端标签时）。
    focus_pending: bool,
    _subs: Vec<Subscription>,
}

impl TerminalDock {
    pub fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let subs = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            cx.subscribe_in(&model, window, |this, _, event, window, cx| match event {
                ModelEvent::FocusTerminal => {
                    this.focus_pending = true;
                    cx.notify();
                }
                ModelEvent::NewTerminal(dir) => this.add(dir.clone(), window, cx),
                _ => {}
            }),
        ];
        Self { model, items: Vec::new(), next_id: 1, focus_pending: false, _subs: subs }
    }

    /// 在 `dir` 里开一个新终端，在右侧栏里给它开个标签并切过去。
    fn add(&mut self, dir: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.next_id;
        self.next_id += 1;
        match Terminal::start(id, &dir, cx) {
            Ok(terminal) => {
                let view = cx.new(|cx| TerminalView::new(terminal.clone(), window, cx));
                let sub = cx.subscribe(&terminal, |this, terminal, event, cx| this.on_terminal(&terminal, event, cx));
                self.items.push(Item { terminal, view, _sub: sub });
                self.focus_pending = true;
                self.model.update(cx, |m, cx| m.terminal_started(id, cx));
            }
            Err(error) => kit::fail(window, cx, error),
        }
        cx.notify();
    }

    fn on_terminal(&mut self, terminal: &Entity<Terminal>, event: &TerminalEvent, cx: &mut Context<Self>) {
        match event {
            TerminalEvent::Meta => cx.notify(),
            // 正常退出（`exit`、Ctrl-D）：标签跟着关掉；异常退出留着，让人看到最后的输出与退出码
            TerminalEvent::Exited(Some(0)) => {
                let id = terminal.read(cx).id;
                self.remove(&[id], cx);
            }
            TerminalEvent::Exited(_) => cx.notify(),
        }
    }

    fn item(&self, id: u64, cx: &App) -> Option<&Item> {
        self.items.iter().find(|item| item.terminal.read(cx).id == id)
    }

    /// 真正把这些终端拿掉（里面的 shell 随之结束），它们的标签一起关掉。
    fn remove(&mut self, ids: &[u64], cx: &mut Context<Self>) {
        self.items.retain(|item| !ids.contains(&item.terminal.read(cx).id));
        let tabs: Vec<TabId> = self
            .model
            .read(cx)
            .tabs
            .list()
            .iter()
            .filter(|tab| matches!(tab.kind, TabKind::Terminal(id) if ids.contains(&id)))
            .map(|tab| tab.id)
            .collect();
        self.model.update(cx, |m, cx| m.close_tabs(tabs, cx));
        cx.notify();
    }

    /// 关闭终端；里面还有命令在跑就先确认。
    pub fn close(&mut self, ids: Vec<u64>, window: &mut Window, cx: &mut Context<Self>) {
        let busy: Vec<String> = self
            .items
            .iter()
            .filter(|item| ids.contains(&item.terminal.read(cx).id))
            .filter_map(|item| {
                let terminal = item.terminal.read(cx);
                terminal.busy().then(|| terminal.foreground().unwrap_or(::djg_l10n::t!("命令")).to_string())
            })
            .collect();
        if busy.is_empty() {
            self.remove(&ids, cx);
            return;
        }
        let message = match busy.as_slice() {
            [one] => ::djg_l10n::t!("「{one}」还在运行，关闭终端会终止它。"; one: one),
            many => ::djg_l10n::t!("有 {} 个终端里的命令还在运行，关闭它们会终止这些命令。", many.len()),
        };
        let dock = cx.entity();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("关闭终端？"),
            message,
            ::djg_l10n::t!("关闭"),
            true,
            move |_, cx| {
                let ids = ids.clone();
                dock.update(cx, |this, cx| this.remove(&ids, cx));
            },
        );
    }

    /// 在前台终端所在的终端标签之间往后（>0）或往前（<0）切。
    fn cycle(&mut self, delta: isize, cx: &mut Context<Self>) {
        let (tabs, current) = {
            let m = self.model.read(cx);
            let tabs: Vec<TabId> =
                m.tabs.list().iter().filter(|t| matches!(t.kind, TabKind::Terminal(_))).map(|t| t.id).collect();
            (tabs, m.tabs.active_id())
        };
        if tabs.len() < 2 {
            return;
        }
        let at = current.and_then(|id| tabs.iter().position(|t| *t == id)).unwrap_or(0) as isize;
        let next = tabs[(at + delta).rem_euclid(tabs.len() as isize) as usize];
        self.model.update(cx, |m, cx| m.activate_tab(next, cx));
    }

    /// shell 异常退出后，在原来的目录里重新开一个（沿用原来的编号，标签不变）。
    fn restart(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.items.iter().position(|item| item.terminal.read(cx).id == id) else { return };
        let dir = self.items[ix].terminal.read(cx).cwd().to_path_buf();
        match Terminal::start(id, &dir, cx) {
            Ok(terminal) => {
                let view = cx.new(|cx| TerminalView::new(terminal.clone(), window, cx));
                let sub = cx.subscribe(&terminal, |this, terminal, event, cx| this.on_terminal(&terminal, event, cx));
                self.items[ix] = Item { terminal, view, _sub: sub };
                self.focus_pending = true;
            }
            Err(error) => kit::fail(window, cx, error),
        }
        cx.notify();
    }

    /// 还有命令在前台跑着的终端有几个（退出前要提醒）。
    pub fn running(&self, cx: &App) -> usize {
        self.items.iter().filter(|item| item.terminal.read(cx).busy()).count()
    }

    // ---- 给标签栏用的信息 ----------------------------------------------------------------------

    /// 标签上的名字：工作目录名或正在跑的命令。
    pub fn label(&self, id: u64, cx: &App) -> Option<String> {
        self.item(id, cx).map(|item| item.terminal.read(cx).label())
    }

    /// 有命令在前台跑着。
    pub fn busy(&self, id: u64, cx: &App) -> bool {
        self.item(id, cx).is_some_and(|item| item.terminal.read(cx).busy())
    }

    /// shell 已经退出了。
    pub fn exited(&self, id: u64, cx: &App) -> bool {
        self.item(id, cx).is_some_and(|item| item.terminal.read(cx).exit().is_some())
    }

    pub fn cwd(&self, id: u64, cx: &App) -> Option<PathBuf> {
        self.item(id, cx).map(|item| item.terminal.read(cx).cwd().to_path_buf())
    }

    /// 还活着的终端现在所在的目录，以及有没有命令在前台跑：清理独立工作目录前要查有没有终端停在里面。
    pub fn cwds(&self, cx: &App) -> Vec<(PathBuf, bool)> {
        self.items
            .iter()
            .map(|item| item.terminal.read(cx))
            .filter(|terminal| terminal.exit().is_none())
            .map(|terminal| (terminal.cwd().to_path_buf(), terminal.busy()))
            .collect()
    }

    // ---- 界面 --------------------------------------------------------------------------------

    /// shell 退出后留在屏幕上的提示条。
    fn exit_bar(&self, id: u64, code: Option<i32>, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let dock = cx.entity();
        let message = match code {
            Some(code) => ::djg_l10n::t!("进程已退出（退出码 {code}）"; code: code),
            None => ::djg_l10n::t!("进程已结束").to_string(),
        };
        h_flex()
            .absolute()
            .left_0()
            .right_0()
            .bottom_0()
            .px_3()
            .py_1p5()
            .gap_2()
            .items_center()
            .bg(theme.popover)
            .border_t_1()
            .border_color(theme.border)
            .child(Icon::new(IconName::CircleAlert).size_4().text_color(theme.danger))
            .child(div().flex_1().text_sm().child(message))
            .child(Button::new("term-restart").small().label(::djg_l10n::t!("重新开始")).on_click({
                let dock = dock.clone();
                move |_, window, cx| dock.update(cx, |this, cx| this.restart(id, window, cx))
            }))
            .child(
                Button::new("term-dismiss")
                    .small()
                    .ghost()
                    .label(::djg_l10n::t!("关闭"))
                    .on_click(move |_, window, cx| dock.update(cx, |this, cx| this.close(vec![id], window, cx))),
            )
    }
}

impl Render for TerminalDock {
    /// 画前台的那个终端标签的内容；前台不是终端就什么也不画（右侧栏不会这样用它）。
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let background = theme.background;
        let front = match self.model.read(cx).tabs.active().map(|t| &t.kind) {
            Some(TabKind::Terminal(id)) => Some(*id),
            _ => None,
        };
        // 要给焦点的请求留到真有终端在画的时候再兑现
        let focus = front.is_some_and(|id| self.item(id, cx).is_some()) && std::mem::take(&mut self.focus_pending);
        let item = front.and_then(|id| self.item(id, cx));

        if focus && let Some(item) = item {
            let handle = item.view.read(cx).focus_handle(cx);
            window.defer(cx, move |window, cx| handle.focus(window, cx));
        }

        let body = match item {
            Some(item) => {
                let (id, exit) = {
                    let terminal = item.terminal.read(cx);
                    (terminal.id, terminal.exit())
                };
                div()
                    .relative()
                    .size_full()
                    .child(item.view.clone())
                    .when_some(exit, |this, code| this.child(self.exit_bar(id, code, cx)))
                    .into_any_element()
            }
            None => div().size_full().into_any_element(),
        };

        v_flex()
            .id("terminal-dock")
            .key_context("TerminalDock")
            .size_full()
            .min_h_0()
            .bg(background)
            .on_action(cx.listener(|this, _: &CloseTerminal, window, cx| {
                let front = match this.model.read(cx).tabs.active().map(|t| &t.kind) {
                    Some(TabKind::Terminal(id)) => Some(*id),
                    _ => None,
                };
                if let Some(id) = front {
                    this.close(vec![id], window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NextTerminal, _, cx| this.cycle(1, cx)))
            .on_action(cx.listener(|this, _: &PrevTerminal, _, cx| this.cycle(-1, cx)))
            .child(body)
    }
}
