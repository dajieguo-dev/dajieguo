//! 快捷键的绑定。
//!
//! 写法和 GPUI 的 `KeyBinding::new` 一样，另外认 `secondary-`：macOS 上是 ⌘，Windows 和 Linux 上是 Ctrl
//! （⌘ 在别的系统上是 Win / Super 键，系统自己要用，应用拿不到）。界面文案里的快捷键提示
//! 统一按 macOS 的写法，别的系统上显示时由 `djg_l10n::shortcut` 换成 Ctrl 的写法。

use std::rc::Rc;

use gpui_kit::{Action, App, KeyBinding, KeyBindingContextPredicate};

/// 一条快捷键；`context` 是它生效的界面范围（`None` 表示到处都生效）。写错了直接 panic：
/// 写法是程序员写死的，启动时就会暴露出来。
pub fn bind(keystrokes: &str, action: impl Action, context: Option<&str>, cx: &App) -> KeyBinding {
    let context = context.map(|source| {
        Rc::new(KeyBindingContextPredicate::parse(source).expect("invalid key context in a key binding"))
    });
    KeyBinding::load(keystrokes, Box::new(action), context, false, None, cx).expect("invalid key binding")
}
