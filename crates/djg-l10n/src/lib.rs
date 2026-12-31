//! 多语言：和官网一样支持十种语言，简体中文是基准。
//!
//! 代码里写的是简体中文原文，用 `t!("原文")` 取当前语言的说法；`l10n/<语言>.json` 是「原文 → 译文」
//! 的对照表，编译时嵌进程序。某个语言缺某一条（或原文改了还没跟上译文）就显示原文，不会开天窗。
//!
//! 带变量的句子用 `t!("共 {} 个", n)` 或 `t!("共 {count} 个"; count = n)`：译文里占位符保持原样，
//! 顺序可以调（`{0}`、`{1}` 指定第几个）。
//!
//! 当前语言是进程里的一个全局值：`set` 一次，之后每次 `t!` 都按它来。桌面应用在「设置 → 通用」里改，
//! 改完立刻生效（界面每次重画都重新取文案）。

mod keys;
pub mod units;

use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

/// 一种语言：`code` 是 `l10n/` 下文件名和设置里存的值，`tag` 是 BCP 47 写法，`name` 是这种语言对自己的叫法。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Language {
    pub code: &'static str,
    pub tag: &'static str,
    pub name: &'static str,
}

/// 十种语言，和官网 `site/i18n/` 一一对应。第一种是基准语言。
pub const LANGUAGES: [Language; 10] = [
    Language { code: "zh-CN", tag: "zh-Hans-CN", name: "简体中文" },
    Language { code: "zh-TW", tag: "zh-Hant-TW", name: "繁體中文" },
    Language { code: "en", tag: "en", name: "English" },
    Language { code: "ja", tag: "ja", name: "日本語" },
    Language { code: "ko", tag: "ko", name: "한국어" },
    Language { code: "es", tag: "es", name: "Español" },
    Language { code: "fr", tag: "fr", name: "Français" },
    Language { code: "de", tag: "de", name: "Deutsch" },
    Language { code: "pt-BR", tag: "pt-BR", name: "Português (Brasil)" },
    Language { code: "ru", tag: "ru", name: "Русский" },
];

/// 基准语言（简体中文）在 `LANGUAGES` 里的序号。
const SOURCE: usize = 0;
/// 系统报的语言这十种都不是时的兜底。
const FALLBACK: usize = 2;

/// 设置里存它表示按系统语言走。
pub const AUTO: &str = "auto";

/// 软件名：中文叫「大结果」，其他语言用拼音名 Dajieguo。
pub const ZH_NAME: &str = "大结果";
pub const EN_NAME: &str = "Dajieguo";

/// 当前语言下软件叫什么。
pub fn app_name() -> &'static str {
    match current() {
        0 => ZH_NAME,
        1 => "大結果",
        _ => EN_NAME,
    }
}

/// 取一句话：`t!("原文")` 得到 `&'static str`，`t!("原文 {}", x)` 得到 `String`。
///
/// 第一个参数必须是字符串字面量（编译期就是表的键）。按顺序的参数跟在逗号后面，和 `format!` 一样；
/// 写名字的放在分号后面：`t!("共 {n} 个"; n: count)`、`t!("{} 共 {n} 个", title; n: count)`。
#[macro_export]
macro_rules! t {
    ($source:literal $(,)?) => {
        $crate::get($source)
    };
    ($source:literal ; $($name:ident : $value:expr),+ $(,)?) => {
        $crate::format(
            $crate::get($source),
            &[],
            &[$((::std::stringify!($name), ::std::string::ToString::to_string(&$value))),+],
        )
    };
    ($source:literal $(, $arg:expr)+ $(,)? ; $($name:ident : $value:expr),+ $(,)?) => {
        $crate::format(
            $crate::get($source),
            &[$(::std::string::ToString::to_string(&$arg)),+],
            &[$((::std::stringify!($name), ::std::string::ToString::to_string(&$value))),+],
        )
    };
    ($source:literal $(, $arg:expr)+ $(,)?) => {
        $crate::format($crate::get($source), &[$(::std::string::ToString::to_string(&$arg)),+], &[])
    };
}

static CURRENT: AtomicU8 = AtomicU8::new(SOURCE as u8);

thread_local! {
    static LOCALE_OVERRIDE: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// 在当前线程临时使用指定语言执行闭包（不改动其他线程的全局语言），用于断言文案的测试。
#[doc(hidden)]
pub fn with_locale<T>(code: &str, f: impl FnOnce() -> T) -> T {
    let Some(ix) = resolve(code) else { return f() };
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LOCALE_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(LOCALE_OVERRIDE.with(|c| c.replace(Some(ix))));
    f()
}

static TABLES: [OnceLock<Option<HashMap<String, String>>>; LANGUAGES.len()] =
    [const { OnceLock::new() }; LANGUAGES.len()];

/// 某种语言的对照表；基准语言没有表（原文就是它）。
fn table(ix: usize) -> Option<&'static HashMap<String, String>> {
    if ix == SOURCE || ix >= LANGUAGES.len() {
        return None;
    }
    TABLES[ix]
        .get_or_init(|| {
            let text = match ix {
                1 => include_str!("../../../l10n/zh-TW.json"),
                2 => include_str!("../../../l10n/en.json"),
                3 => include_str!("../../../l10n/ja.json"),
                4 => include_str!("../../../l10n/ko.json"),
                5 => include_str!("../../../l10n/es.json"),
                6 => include_str!("../../../l10n/fr.json"),
                7 => include_str!("../../../l10n/de.json"),
                8 => include_str!("../../../l10n/pt-BR.json"),
                _ => include_str!("../../../l10n/ru.json"),
            };
            // 只解析一次，之后一直要用，所以直接留在内存里不释放。
            let parsed: &'static mut Option<HashMap<String, String>> =
                Box::leak(Box::new(serde_json::from_str(text).ok()));
            parsed.take()
        })
        .as_ref()
}

/// 当前语言。
pub fn language() -> Language {
    LANGUAGES[current()]
}

fn current() -> usize {
    LOCALE_OVERRIDE.with(|c| c.get()).unwrap_or_else(|| CURRENT.load(Ordering::Relaxed) as usize)
}

/// 当前语言的代码（`zh-CN`、`en`、`pt-BR`……）。
pub fn code() -> &'static str {
    LANGUAGES[current()].code
}

/// 切换语言。返回是否认识这个代码。
pub fn set(code: &str) -> bool {
    match resolve(code) {
        Some(ix) => {
            set_index(ix);
            true
        }
        None => false,
    }
}

/// 切换到 `LANGUAGES` 里的第几种；超出去的不管。
pub fn set_index(ix: usize) {
    if ix < LANGUAGES.len() {
        CURRENT.store(ix as u8, Ordering::Relaxed);
    }
}

/// 界面组件库（gpui-component）认识的语言标签：它内置简中、繁中、日、韩、西、法、葡（巴西）、俄，
/// 未内置的德文按英文传；各语言条目不全时组件库自己也声明了回退英文。
pub fn component_locale() -> &'static str {
    match LANGUAGES[current()].code {
        "de" => "en",
        code => code,
    }
}

/// 把一个语言标签对到十种语言之一：先找完全一样的，没有就按主语言来——
/// 中文按繁简分（台湾、香港、澳门和「繁体」都算繁体，其余算简体），葡萄牙语算巴西葡语。
pub fn resolve(tag: &str) -> Option<usize> {
    let wanted = tag.trim().to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let is_same_language = |l: &Language| {
        let theirs = l.code.to_lowercase();
        match wanted.split('-').next() {
            Some("zh") => {
                let traditional = wanted.starts_with("zh-hant")
                    || ["tw", "hk", "mo"].iter().any(|r| wanted.contains(&format!("-{r}")));
                theirs == if traditional { "zh-tw" } else { "zh-cn" }
            }
            Some(primary) => theirs.split('-').next() == Some(primary),
            None => false,
        }
    };
    LANGUAGES
        .iter()
        .position(|l| l.code.to_lowercase() == wanted || l.tag.to_lowercase() == wanted)
        .or_else(|| LANGUAGES.iter().position(is_same_language))
}

/// 按系统首选的语言列表挑第一种我们有的。
pub fn detect() -> usize {
    detect_from(sys_locale::get_locales())
}

/// 给一串语言标签（按偏好从高到低），挑第一种我们有的；一种都认不得就用兜底的英文，列表是空的用基准语言。
pub fn detect_from(preferred: impl IntoIterator<Item = impl AsRef<str>>) -> usize {
    let mut any = false;
    for tag in preferred {
        if let Some(ix) = resolve(tag.as_ref()) {
            return ix;
        }
        any = true;
    }
    if any { FALLBACK } else { SOURCE }
}

/// 设置里的值 → 语言序号：`auto` 或没写就按系统语言。
pub fn from_setting(setting: Option<&str>) -> usize {
    match setting {
        Some(s) if !s.is_empty() && s != AUTO => resolve(s).unwrap_or_else(detect),
        _ => detect(),
    }
}

/// 只在应用设置中显示已经验收的语言。
pub fn released_languages() -> &'static [String] {
    static RELEASED: OnceLock<Vec<String>> = OnceLock::new();
    RELEASED
        .get_or_init(|| serde_json::from_str(include_str!("../../../l10n/released.json")).expect("l10n/released.json"))
}

pub fn released_setting(setting: Option<&str>) -> usize {
    let index = from_setting(setting);
    if released_languages().iter().any(|code| code == LANGUAGES[index].code) {
        return index;
    }
    sys_locale::get_locales()
        .filter_map(|tag| resolve(&tag))
        .find(|index| released_languages().iter().any(|code| code == LANGUAGES[*index].code))
        .unwrap_or(FALLBACK)
}

/// 系统首选语言里第一种我们有的（用来显示「跟随系统（简体中文）」这样的说明）。
pub fn detected_code() -> Option<&'static str> {
    sys_locale::get_locales().find_map(|tag| resolve(&tag).map(|ix| LANGUAGES[ix].code))
}

/// 当前语言下这句话怎么说；没有译文就是原文。
pub fn get(source: &'static str) -> &'static str {
    get_in(current(), source)
}

/// 指定语言下这句话怎么说；没有译文就是原文。文案里的快捷键按 macOS 的写法（⌘⇧E），
/// 在别的系统上显示时换成 Ctrl+Shift+E，见 [`shortcut`]。
pub fn get_in(ix: usize, source: &'static str) -> &'static str {
    shortcut(table(ix).and_then(|t| t.get(source).map(String::as_str)).unwrap_or(source))
}

/// 当前系统上，这段文字里的快捷键怎么写：macOS 原样（⌘⇧E），Windows 和 Linux 换成 Ctrl+Shift+E。
/// `t!` 取出的文案已经换过了；不经过 `t!` 的快捷键文字（直接写在界面里的 `"⌘N"`）要自己调用它。
pub fn shortcut(text: &'static str) -> &'static str {
    keys::platform(text)
}

/// `text` 是不是 `source` 这句话——原文本身，或者它在十种语言里任何一种的译文。
/// 存下来的文字（比如会话标题「新会话」）可能是在别的语言下生成的，判断它是不是那一句话时用。
pub fn is_translation_of(source: &str, text: &str) -> bool {
    if source == text {
        return true;
    }
    (1..LANGUAGES.len()).any(|ix| table(ix).is_some_and(|t| t.get(source).is_some_and(|v| v == text)))
}

/// 按占位符填空：`{}` 依次取 `positional`，`{0}` 取第几个，`{name}` 按名字找；`{{`、`}}` 是花括号本身。
/// 找不到值的占位符原样留着，比悄悄删掉好查。
pub fn format(template: &str, positional: &[String], named: &[(&str, String)]) -> String {
    if !template.contains('{') && !template.contains('}') {
        return template.to_string();
    }
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    let mut next = 0usize;
    while let Some(at) = rest.find(['{', '}']) {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        let (pushed, remaining) = if let Some(after) = tail.strip_prefix("{{") {
            ("{", after)
        } else if let Some(after) = tail.strip_prefix("}}") {
            ("}", after)
        } else if let Some(end) = tail[1..].find('}').map(|e| e + 1) {
            let key = &tail[1..end];
            // `{}` 是「下一个」；译文调了顺序时写 `{0}`、`{1}`
            let n = if key.is_empty() {
                next += 1;
                Some(next - 1)
            } else {
                key.parse::<usize>().ok()
            };
            let value = named
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, v)| v)
                .or_else(|| n.and_then(|n| positional.get(n)));
            match value {
                Some(v) => (v.as_str(), &tail[end + 1..]),
                None => (&tail[..=end], &tail[end + 1..]),
            }
        } else {
            (tail, "")
        };
        out.push_str(pushed);
        rest = remaining;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_tags() {
        assert_eq!(resolve("zh-CN"), Some(0));
        assert_eq!(resolve("zh"), Some(0));
        assert_eq!(resolve("zh-Hans-CN"), Some(0));
        assert_eq!(resolve("zh-SG"), Some(0));
        assert_eq!(resolve("zh-TW"), Some(1));
        assert_eq!(resolve("zh-HK"), Some(1));
        assert_eq!(resolve("zh-Hant"), Some(1));
        assert_eq!(resolve("zh-Hant-TW"), Some(1));
        assert_eq!(resolve("pt"), Some(8));
        assert_eq!(resolve("pt-BR"), Some(8));
        assert_eq!(resolve("pt-PT"), Some(8));
        assert_eq!(resolve("en-US"), Some(2));
        assert_eq!(resolve("de-DE"), Some(7));
        assert_eq!(resolve("it"), None);
        assert_eq!(resolve(""), None);
    }

    #[test]
    fn falls_back_sensibly() {
        assert_eq!(detect_from(["it-IT", "fr-FR"]), 6);
        assert_eq!(detect_from(["it-IT"]), FALLBACK);
        let none: [&str; 0] = [];
        assert_eq!(detect_from(none), 0);
        assert_eq!(from_setting(Some("ja")), 3);
    }

    #[test]
    fn fills_placeholders() {
        let p = ["A".to_string(), "B".to_string()];
        let n = [("name", "N".to_string())];
        assert_eq!(format("{} 和 {}", &p, &n), "A 和 B");
        assert_eq!(format("{1} 在 {0}", &p, &n), "B 在 A");
        assert_eq!(format("{name}：{}", &p, &n), "N：A");
        assert_eq!(format("{{}} {missing} {name}", &[], &n), "{} {missing} N");
        assert_eq!(format("没有括号", &[], &n), "没有括号");
    }

    #[test]
    fn macro_forms() {
        let count = 3;
        assert_eq!(t!("原文"), "原文");
        assert_eq!(t!("共 {} 个", count), "共 3 个");
        assert_eq!(t!("共 {count} 个"; count: count), "共 3 个");
        assert_eq!(t!("{} 和 {b}", 1; b: 2), "1 和 2");
        assert_eq!(t!("{a} 和 {b}"; a: 1, b: "x".to_string()), "1 和 x");
    }

    #[test]
    fn switches_language() {
        assert!(set("fr"));
        assert_eq!(code(), "fr");
        assert_eq!(component_locale(), "fr");
        assert!(set("zh-TW"));
        assert_eq!(component_locale(), "zh-TW");
        assert!(set("de"));
        assert_eq!(component_locale(), "en");
        assert!(set("fr"));
        assert!(!set("xx"));
        assert_eq!(code(), "fr");
        set_index(0);
        assert_eq!(component_locale(), "zh-CN");
    }

    #[test]
    fn recognises_translations() {
        assert!(is_translation_of("原文", "原文"));
        assert!(!is_translation_of("原文", "别的"));
    }

    #[test]
    fn source_is_returned_untouched() {
        assert_eq!(get_in(0, "原文"), "原文");
        assert_eq!(get_in(2, "这条肯定不在表里"), "这条肯定不在表里");
    }
}

#[cfg(test)]
mod l10n_edge_tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn 十种语言元数据唯一且代码与标签均可解析() {
        assert_eq!(LANGUAGES.len(), 10);
        assert_eq!(LANGUAGES[0].code, "zh-CN");
        let codes: HashSet<_> = LANGUAGES.iter().map(|l| l.code).collect();
        let tags: HashSet<_> = LANGUAGES.iter().map(|l| l.tag).collect();
        let names: HashSet<_> = LANGUAGES.iter().map(|l| l.name).collect();
        assert_eq!((codes.len(), tags.len(), names.len()), (10, 10, 10));
        for (ix, lang) in LANGUAGES.iter().enumerate() {
            assert_eq!(resolve(lang.code), Some(ix), "code {}", lang.code);
            assert_eq!(resolve(lang.tag), Some(ix), "tag {}", lang.tag);
        }
        assert_eq!(AUTO, "auto");
        assert_eq!(ZH_NAME, "大结果");
        assert_eq!(EN_NAME, "Dajieguo");
    }

    #[test]
    fn 语言标签裁剪大小写与繁简区域规则() {
        let cases = [
            ("  EN-US  ", Some(2)),
            ("ZH", Some(0)),
            ("zh-Hans-TW", Some(1)),
            ("zh-hant-HK", Some(1)),
            ("zh-MO", Some(1)),
            ("zh-Hant-SG", Some(1)),
            ("zh-SG", Some(0)),
            ("zh-Hans", Some(0)),
            ("pt-AO", Some(8)),
            ("PT-br", Some(8)),
            ("ru-RU", Some(9)),
            ("ko-KR", Some(4)),
            ("ja-JP", Some(3)),
            ("", None),
            ("   ", None),
            ("auto", None),
            ("zh_", None),
            ("unknown-tag", None),
        ];
        for (tag, expected) in cases {
            assert_eq!(resolve(tag), expected, "tag = {tag:?}");
        }
    }

    #[test]
    fn detect与设置解析及已验收语言回退() {
        assert_eq!(detect_from(Vec::<&str>::new()), 0);
        assert_eq!(detect_from(["", "xx-YY"]), 2);
        assert_eq!(detect_from(["", "fr-CA", "en-US"]), 6);
        assert_eq!(detect_from(["xx", "xx"]), 2);

        assert_eq!(from_setting(Some("fr-CA")), 6);
        assert_eq!(from_setting(Some("pt")), 8);
        assert_eq!(from_setting(Some("zh-Hant")), 1);
        for setting in [None, Some(""), Some(AUTO), Some("unknown"), Some(" auto ")] {
            let ix = from_setting(setting);
            assert!(ix < LANGUAGES.len());
        }

        let released = released_languages();
        let expected: Vec<String> = LANGUAGES.iter().map(|l| l.code.to_string()).collect();
        assert_eq!(released, &expected);
        assert_eq!(released_setting(Some("zh-CN")), 0);
        assert_eq!(released_setting(Some("en-US")), 2);
        assert_eq!(released_setting(Some("ja")), 3);
        assert_eq!(released_setting(Some("fr-CA")), 6);
        assert_eq!(released_setting(Some("zh-TW")), 1);
        for setting in [Some("ko"), Some("pt-BR"), None] {
            let ix = released_setting(setting);
            assert!(released.iter().any(|code| code == LANGUAGES[ix].code));
        }
        if let Some(code) = detected_code() {
            assert!(resolve(code).is_some());
        }
    }

    #[test]
    fn 嵌入译文查询与跨语言识别() {
        for ix in 1..LANGUAGES.len() {
            let map = table(ix).expect("非基准语言表应能解析");
            assert!(!map.is_empty(), "语言 {ix} 表为空");
        }
        assert_eq!(get_in(0, "新会话"), "新会话");
        assert_eq!(get_in(1, "新会话"), "新工作階段");
        assert_eq!(get_in(2, "新会话"), "New session");
        assert_eq!(get_in(3, "新会话"), "新しいワークスペース");
        assert_eq!(get_in(6, "新会话"), "Nouvelle session");
        assert_eq!(get_in(99, "不在任何表里的原文"), "不在任何表里的原文");

        assert!(is_translation_of("新会话", "新会话"));
        assert!(is_translation_of("新会话", "New session"));
        assert!(is_translation_of("新会话", "Nouvelle session"));
        assert!(is_translation_of("新会话", "新工作階段"));
        assert!(!is_translation_of("新会话", "new session"));
        assert!(!is_translation_of("New session", "新会话"));
        assert!(is_translation_of("", ""));
    }

    #[test]
    fn format混合占位符转义与残缺括号() {
        let p = ["A".to_string(), "B".to_string(), "C".to_string()];
        let n = [("name", "N".to_string())];
        assert_eq!(format("{1} {} {}", &p, &n), "B A B");
        assert_eq!(format("{0} {name} {} {}", &p, &n), "A N A B");
        assert_eq!(format("{name}/{name}/{missing}/{-1}/{01}", &p, &n), "N/N/{missing}/{-1}/B");
        assert_eq!(format("{{}} {{{0}}} {{name}}", &p, &n), "{} {A} {name}");
        assert_eq!(format("left {", &p, &n), "left {");
        assert_eq!(format("right }", &p, &n), "right }");
        assert_eq!(format("}{", &[], &[]), "}{");
        assert_eq!(format("{{{{}}}}", &[], &[]), "{{}}");
        assert_eq!(format("{}", &["中".to_string(), "🙂".to_string()], &[]), "中");
        assert_eq!(format("{} {}", &["中".to_string(), "🙂".to_string()], &[]), "中 🙂");
    }

    #[test]
    fn t宏各形态带尾逗号与命名混合参数() {
        assert_eq!(t!("测试专用不在表里的原文",), "测试专用不在表里的原文");
        assert_eq!(t!("{}-{}", 1, 2,), "1-2");
        assert_eq!(t!("{b}-{}", 1; b: "甲",), "甲-1");
        assert_eq!(t!("{a}-{}-{}", 8, true; a: "首",), "首-8-true");
    }

    #[test]
    fn shortcut公开接口遵循平台规则() {
        static TEXT: &str = "保存（⌘S）或 ⌘⇧Z";
        if cfg!(target_os = "macos") {
            assert_eq!(shortcut(TEXT), TEXT);
        } else {
            assert_eq!(shortcut(TEXT), "保存（Ctrl+S）或 Ctrl+Shift+Z");
        }
        static PLAIN: &str = "不含快捷键";
        assert_eq!(shortcut(PLAIN), PLAIN);
    }
}
