//! 快捷键的写法：界面文案里统一按 macOS 的样子写（⌘⇧E、⌥⌘B、⌃`、⌘↵），
//! 在 Windows 和 Linux 上显示时换成 Ctrl+Shift+E、Ctrl+Alt+B、Ctrl+`、Ctrl+Enter。
//!
//! 换算只看符号：⌘ 和 ⌃ 都是 Ctrl（应用里 ⌘ 的快捷键在别的系统上就绑在 Ctrl 上），⌥ 是 Alt，⇧ 是 Shift；
//! 修饰键之后紧跟的那个键保持原样（`N`、`Enter`、`,`、`[`），回车、退格这些符号换成键名。

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// macOS 上写在快捷键里的四个修饰键符号。
const MODIFIERS: [char; 4] = ['⌘', '⌃', '⌥', '⇧'];

/// 把文字里 macOS 写法的快捷键换成 Windows / Linux 的写法；没有快捷键的文字原样返回。
/// 不看当前是什么系统，所以在哪里都能测。
pub fn convert(text: &str) -> Cow<'_, str> {
    if !text.contains(MODIFIERS) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while let Some(at) = rest.find(MODIFIERS) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // 一串连着的修饰键
        let (mut ctrl, mut alt, mut shift) = (false, false, false);
        let mut end = 0;
        for (i, c) in rest.char_indices() {
            match c {
                '⌘' | '⌃' => ctrl = true,
                '⌥' => alt = true,
                '⇧' => shift = true,
                _ => break,
            }
            end = i + c.len_utf8();
        }
        let mut parts: Vec<&str> = Vec::new();
        if ctrl {
            parts.push("Ctrl");
        }
        if alt {
            parts.push("Alt");
        }
        if shift {
            parts.push("Shift");
        }
        rest = &rest[end..];
        // 修饰键后面的键：英文、数字连着的一串（N、Enter、PageUp、1），符号键或特殊键只取一个字符；
        // 后面不是键（「按住 ⌘ 点击」）就只有修饰键
        let key_len = match rest.chars().next() {
            Some(c) if c.is_ascii_alphanumeric() => {
                rest.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(rest.len())
            }
            Some(c) if is_key_symbol(c) => c.len_utf8(),
            _ => 0,
        };
        let key = &rest[..key_len];
        rest = &rest[key_len..];
        out.push_str(&parts.join("+"));
        if !key.is_empty() {
            out.push('+');
            out.push_str(key_name(key));
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// 能当快捷键用的非字母数字字符：标点和几个特殊键的符号。
fn is_key_symbol(c: char) -> bool {
    matches!(c, ',' | '.' | '/' | ';' | '\'' | '[' | ']' | '\\' | '`' | '-' | '=' | '↵' | '⌫' | '⌦' | '⎋' | '⇥' | '␣')
        || matches!(c, '←' | '→' | '↑' | '↓')
}

/// 特殊键的符号换成键名；其余原样。
fn key_name(key: &str) -> &str {
    match key {
        "↵" => "Enter",
        "⌫" => "Backspace",
        "⌦" => "Delete",
        "⎋" => "Esc",
        "⇥" => "Tab",
        "␣" => "Space",
        other => other,
    }
}

/// 当前系统上这句话里的快捷键怎么写：macOS 原样，其他系统换成 Ctrl 的写法。
/// 返回 `'static`，和 `t!` 一样可以直接塞进界面；换算过的结果存起来，同一句只算一次。
pub fn platform(text: &'static str) -> &'static str {
    if cfg!(target_os = "macos") || !text.contains(MODIFIERS) {
        return text;
    }
    static CACHE: OnceLock<Mutex<HashMap<&'static str, &'static str>>> = OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    cache.entry(text).or_insert_with(|| Box::leak(convert(text).into_owned().into_boxed_str()))
}

#[cfg(test)]
mod tests {
    use super::convert;

    #[test]
    fn 修饰键和键换成_ctrl_写法() {
        assert_eq!(convert("⌘N"), "Ctrl+N");
        assert_eq!(convert("⌘⇧E"), "Ctrl+Shift+E");
        assert_eq!(convert("⌥⌘B"), "Ctrl+Alt+B");
        assert_eq!(convert("⌃⇧G"), "Ctrl+Shift+G");
        assert_eq!(convert("⌃`"), "Ctrl+`");
        assert_eq!(convert("⌘,"), "Ctrl+,");
        assert_eq!(convert("⌘["), "Ctrl+[");
    }

    #[test]
    fn 特殊键换成键名() {
        assert_eq!(convert("⌘↵"), "Ctrl+Enter");
        assert_eq!(convert("⌘Enter"), "Ctrl+Enter");
        assert_eq!(convert("⌘⌫"), "Ctrl+Backspace");
        assert_eq!(convert("⌘←"), "Ctrl+←");
    }

    #[test]
    fn 句子里的快捷键只换快捷键() {
        assert_eq!(convert("关闭（⌘W）"), "关闭（Ctrl+W）");
        assert_eq!(convert("提交说明（⌘Enter 提交）"), "提交说明（Ctrl+Enter 提交）");
        assert_eq!(convert("Show (⌥⌘B) or ⌘K"), "Show (Ctrl+Alt+B) or Ctrl+K");
        assert_eq!(convert("按住 ⌘ 点击"), "按住 Ctrl 点击");
        assert_eq!(convert("⌘Q 才会真的退出"), "Ctrl+Q 才会真的退出");
    }

    #[test]
    fn 没有快捷键的文字原样返回() {
        assert_eq!(convert("新对话"), "新对话");
        assert_eq!(convert("Ctrl+N"), "Ctrl+N");
    }
}

#[cfg(test)]
mod shortcut_edge_tests {
    use std::borrow::Cow;

    use super::*;

    #[test]
    fn 无修饰键时零拷贝且修饰键独占时仍输出键名前缀() {
        assert!(matches!(convert("普通文本"), Cow::Borrowed(_)));
        assert!(matches!(convert(""), Cow::Borrowed(_)));
        assert_eq!(convert("⌘"), "Ctrl");
        assert_eq!(convert("⇧⌥"), "Alt+Shift");
        assert_eq!(convert("⌘⇧"), "Ctrl+Shift");
        assert_eq!(convert("⇧⌥⌘N"), "Ctrl+Alt+Shift+N");
        assert_eq!(convert("⌘⌃⌘⇧⇧N"), "Ctrl+Shift+N");
    }

    #[test]
    fn 特殊键符号与标点键映射完整() {
        for (symbol, name) in [
            ("↵", "Enter"),
            ("⌫", "Backspace"),
            ("⌦", "Delete"),
            ("⎋", "Esc"),
            ("⇥", "Tab"),
            ("␣", "Space"),
            ("←", "←"),
            ("→", "→"),
            ("↑", "↑"),
            ("↓", "↓"),
            ("`", "`"),
            ("\\", "\\"),
            ("'", "'"),
            ("=", "="),
            ("-", "-"),
        ] {
            assert_eq!(convert(&format!("⌥{symbol}")), format!("Alt+{name}"), "symbol {symbol}");
        }
    }

    #[test]
    fn 连续英文数字作为一个键且非键字符留在后面() {
        assert_eq!(convert("⌘PageUp"), "Ctrl+PageUp");
        assert_eq!(convert("⌥F12"), "Alt+F12");
        assert_eq!(convert("⌘N2"), "Ctrl+N2");
        assert_eq!(convert("⌘!"), "Ctrl!");
        assert_eq!(convert("⌘中文"), "Ctrl中文");
        assert_eq!(convert("按 ⌘C、⌘V 或 ⌥⌘Z。"), "按 Ctrl+C、Ctrl+V 或 Ctrl+Alt+Z。");
        assert_eq!(convert("⌘N!⌘B"), "Ctrl+N!Ctrl+B");
        assert!(matches!(convert("⌘N"), Cow::Owned(_)));
    }

    #[test]
    fn platform缓存与系统分支一致() {
        static INPUT: &str = "导出（⌥⌘E）";
        let out = platform(INPUT);
        if cfg!(target_os = "macos") {
            assert_eq!(out, INPUT);
            assert_eq!(platform("纯文本"), "纯文本");
        } else {
            assert_eq!(out, "导出（Ctrl+Alt+E）");
            assert_eq!(platform(INPUT).as_ptr(), out.as_ptr());
        }
    }
}
