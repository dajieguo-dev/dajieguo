//! 主题：组件库自带的浅色与深色主题，换上 DeepSeek 蓝作为品牌色。
//!
//! 品牌色只用在主按钮、选中项、链接与进度上；其余沿用库的中性色，
//! 所以浅色和深色下的对比度都已经被库照顾过。

use std::rc::Rc;

use gpui_kit::component::{ColorName, Colorize as _, Theme, ThemeConfig, ThemeConfigColors, ThemeMode, ThemeRegistry};
use gpui_kit::*;

/// DeepSeek 蓝：按钮与选中项的底色（上面放白字）。
const BRAND: u32 = 0x4D6BFE;
/// 深色界面里用作文字的亮一档品牌色。
const BRAND_BRIGHT: u32 = 0x8FA3FF;

fn color(hex: u32) -> Hsla {
    rgb(hex).into()
}

fn hex(color: Hsla) -> SharedString {
    color.to_hex().into()
}

/// 把库登记的浅色与深色主题换成调整过的，并让当前生效的那个用上。
pub fn install(cx: &mut App) {
    let registry = ThemeRegistry::global(cx);
    let base = color(BRAND);
    let bright = color(BRAND_BRIGHT);

    let light = adjusted(registry.default_light_theme(), "Dajieguo Light", |c| {
        brand(c, base, base.darken(0.06), false);
        c.switch = Some("#949494".into());
        // 库默认浅色 muted-fg 在 muted 底上对比度偏低，小字加深一档。
        c.muted_foreground = Some("#525252".into());
    });
    let dark = adjusted(registry.default_dark_theme(), "Dajieguo Dark", |c| {
        brand(c, base, bright, true);
        c.switch = Some("#666666".into());
    });

    let mode = Theme::global(cx).mode;
    Theme::update(cx, |theme| {
        theme.light_theme = light;
        theme.dark_theme = dark;
        // 提示条放顶部居中，避免挡住右上角和右侧栏的按钮（提交 Git、关闭等）。
        theme.notification.placement = Anchor::TopCenter;
    });
    Theme::change(mode, None, cx);
}

/// 品牌色铺到各处。`text` 是用作文字的那一档。
fn brand(c: &mut ThemeConfigColors, base: Hsla, text: Hsla, dark: bool) {
    let hover = if dark { base.lighten(0.05) } else { base.darken(0.05) };
    let active = if dark { base.lighten(0.02) } else { base.darken(0.09) };
    let white: Hsla = gpui_kit::white();
    c.primary = Some(hex(base));
    c.primary_hover = Some(hex(hover));
    c.primary_active = Some(hex(active));
    c.primary_foreground = Some(hex(white));
    c.button_primary = Some(hex(base));
    c.button_primary_hover = Some(hex(hover));
    c.button_primary_active = Some(hex(active));
    c.button_primary_foreground = Some(hex(white));
    c.ring = Some(hex(base.opacity(0.55)));
    c.link = Some(hex(text));
    c.link_hover = Some(hex(if dark { text.lighten(0.06) } else { text.darken(0.06) }));
    c.link_active = Some(hex(text));
    c.progress_bar = Some(hex(base));
    c.slider_bar = Some(hex(base));
    c.selection = Some(hex(base.opacity(0.28)));
    c.caret = Some(hex(text));
    c.sidebar_primary = Some(hex(base));
    c.sidebar_primary_foreground = Some(hex(white));
    c.sidebar_accent = Some(hex(base.opacity(if dark { 0.20 } else { 0.10 })));
    c.sidebar_accent_foreground = Some(hex(text));
}

/// `stock` 换个名字（登记表就不会把它换回库自带的那个），再改它的颜色。
fn adjusted(stock: &Rc<ThemeConfig>, name: &'static str, edit: impl FnOnce(&mut ThemeConfigColors)) -> Rc<ThemeConfig> {
    let mut config = (**stock).clone();
    config.name = name.into();
    edit(&mut config.colors);
    Rc::new(config)
}

/// 用户在设置里选的外观。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    System,
    Light,
    Dark,
}

impl Appearance {
    pub const ALL: [Appearance; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn parse(s: &str) -> Self {
        match s {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::System => ::djg_l10n::t!("跟随系统"),
            Self::Light => ::djg_l10n::t!("浅色"),
            Self::Dark => ::djg_l10n::t!("深色"),
        }
    }
}

/// 按用户的选择应用主题。
pub fn apply(appearance: Appearance, window: Option<&mut Window>, cx: &mut App) {
    match appearance {
        Appearance::System => Theme::sync_system_appearance(window, cx),
        Appearance::Light => Theme::change(ThemeMode::Light, window, cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, window, cx),
    }
    Theme::update(cx, |theme| {
        theme.notification.placement = Anchor::TopCenter;
    });
}

/// 一段话说的是什么意思，用颜色表示。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Good,
    Warn,
    Bad,
    Info,
    Quiet,
}

fn tone_name(tone: Tone) -> ColorName {
    match tone {
        Tone::Good => ColorName::Green,
        Tone::Warn => ColorName::Amber,
        Tone::Bad => ColorName::Red,
        Tone::Info => ColorName::Blue,
        Tone::Quiet => ColorName::Neutral,
    }
}

/// 标签的底（很淡的一层色）、字、边，在浅色和深色界面上各一套。
pub fn tone_colors(tone: Tone, dark: bool) -> (Hsla, Hsla, Hsla) {
    let name = tone_name(tone);
    if dark {
        (name.scale(950).opacity(0.6), name.scale(300), name.scale(800).opacity(0.6))
    } else {
        (name.scale(50), name.scale(700), name.scale(200))
    }
}

/// 状态点、图标这类要一个纯色的地方用的那一档。
pub fn tone_solid(tone: Tone, dark: bool) -> Hsla {
    tone_name(tone).scale(if dark { 400 } else { 500 })
}
