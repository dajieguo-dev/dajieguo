//! 界面里反复用到的小件：卡片、标签、提示条、确认框、分段控件与几个格式化函数。
//!
//! 只做「长什么样」，不碰引擎；页面把它们拼起来。字号、间距与圆角集中在这里。

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use chrono::{DateTime, Local, Utc};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::dialog::DialogButtonProps;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::tag::Tag;

use crate::prelude::*;
use crate::tabs::TabKind;
use crate::theme::{Tone, tone_colors, tone_solid};

// ---- 版面 -------------------------------------------------------------------------------------

/// 一组相关内容的底：有边、圆角。
pub fn card(cx: &App) -> Div {
    let theme = cx.theme();
    v_flex().p_4().gap_3().rounded(px(12.)).border_1().border_color(theme.border).bg(theme.background)
}

/// 次要文字：小一号、灰色。
pub fn hint(text: impl Into<SharedString>, cx: &App) -> Div {
    div().text_sm().text_color(cx.theme().muted_foreground).child(text.into())
}

/// 更小的补充说明。
pub fn note(text: impl Into<SharedString>, cx: &App) -> Div {
    div().text_xs().text_color(cx.theme().muted_foreground).child(text.into())
}

/// 等宽字（命令、路径、密钥）。
pub fn mono(text: impl Into<SharedString>, cx: &App) -> Div {
    div().font_family(cx.theme().mono_font_family.clone()).text_sm().child(text.into())
}

/// 一个纯色的小圆点，当状态灯用。
pub fn dot(color: Hsla) -> Div {
    div().flex_shrink_0().size_2().rounded_full().bg(color)
}

pub fn tone_dot(tone: Tone, cx: &App) -> Div {
    dot(tone_solid(tone, cx.theme().is_dark()))
}

/// 状态标签：很淡的一层底色上放同色的字。
pub fn tag(tone: Tone, text: impl Into<SharedString>, cx: &App) -> Tag {
    let (wash, ink, edge) = tone_colors(tone, cx.theme().is_dark());
    Tag::custom(wash, ink, edge).px_2().py_0p5().font_medium().child(text.into())
}

/// 限帧到 20fps 的旋转指示器：外观与原 `Spinner` 一致，但避免在 120Hz 屏幕上按屏幕刷新率逐帧重绘。
pub fn busy_spinner(color: Option<Hsla>) -> AnyElement {
    Icon::new(IconName::Loader)
        .xsmall()
        .when_some(color, |i, c| i.text_color(c))
        .with_animation(
            "djg-busy-spin",
            Animation::new(std::time::Duration::from_millis(800)).repeat().with_max_fps(20.),
            |this, delta| this.transform(Transformation::rotate(percentage(delta))),
        )
        .into_any_element()
}

/// 限帧到 20fps 的思考提示文字：用轻柔呼吸透明度代替逐帧扫光，节省合成开销。
pub fn thinking_label(text: impl Into<SharedString>, id: impl Into<ElementId>, color: Hsla) -> AnyElement {
    div()
        .child(text.into())
        .with_animation(
            id,
            Animation::new(std::time::Duration::from_millis(1600)).repeat().with_max_fps(20.),
            move |this, phase| {
                let wave = ((phase * std::f32::consts::TAU).sin() + 1.) * 0.5;
                this.text_color(color.opacity(0.55 + 0.45 * wave))
            },
        )
        .into_any_element()
}

/// 一节的标题行：标题 + 一句说明，右边可放动作。
pub fn section(
    title: impl Into<SharedString>,
    note_text: impl Into<SharedString>,
    actions: impl IntoElement,
    cx: &App,
) -> Div {
    let note_text: SharedString = note_text.into();
    h_flex()
        .gap_3()
        .items_end()
        .justify_between()
        .child(
            v_flex()
                .min_w_0()
                .gap_0p5()
                .child(div().text_base().font_semibold().child(title.into()))
                .when(!note_text.is_empty(), |this| this.child(hint(note_text, cx))),
        )
        .child(h_flex().flex_shrink_0().gap_2().child(actions))
}

/// 设置行：左边是名字与说明，右边是控件。
pub fn setting_row(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    control: impl IntoElement,
    cx: &App,
) -> Div {
    let description: SharedString = description.into();
    h_flex()
        .gap_6()
        .py_3()
        .items_center()
        .justify_between()
        .child(
            v_flex()
                .min_w_0()
                .flex_1()
                .gap_0p5()
                .child(div().text_sm().font_medium().child(title.into()))
                .when(!description.is_empty(), |this| this.child(note(description, cx))),
        )
        .child(div().flex_shrink_0().child(control))
}

/// 竖排的表单项：名字在上，控件在下。
pub fn field(label: impl Into<SharedString>, control: impl IntoElement) -> Div {
    v_flex().gap_1p5().child(div().text_sm().font_medium().child(label.into())).child(control)
}

/// 内容铺满、没有内边距（`p_0`）的对话框里，标题要自己留出边距，不然贴在对话框的左上角。
pub fn dialog_title(text: &'static str) -> Div {
    div().pl_4().pt(px(10.)).child(text)
}

/// 只有图标的小按钮。
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: IconName,
    tip: &'static str,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Button {
    Button::new(id).ghost().small().icon(icon).tooltip(tip).cursor_pointer().on_click(on_click)
}

/// 下拉菜单里的一项选中之后做什么。
pub type Pick = Rc<dyn Fn(&mut Window, &mut App)>;

/// 一个下拉按钮：`items` 是（文字，是不是当前值，选中后做什么）。
pub fn dropdown(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    items: Vec<(String, bool, Pick)>,
) -> impl IntoElement {
    let items = Rc::new(items);
    Button::new(id).small().outline().label(label).dropdown_caret(true).dropdown_menu(move |menu, _, _| {
        let mut menu = menu.min_w(px(220.));
        for (ix, (text, checked, _)) in items.iter().enumerate() {
            let items = items.clone();
            menu = menu.item(
                PopupMenuItem::new(text.clone())
                    .checked(*checked)
                    .on_click(move |_, window, cx| (items[ix].2)(window, cx)),
            );
        }
        menu
    })
}

// ---- 提示与对话框 ------------------------------------------------------------------------------

pub fn ok(window: &mut Window, cx: &mut App, text: impl Into<SharedString>) {
    window.push_notification(Notification::success(text), cx);
}

pub fn info(window: &mut Window, cx: &mut App, text: impl Into<SharedString>) {
    window.push_notification(Notification::info(text), cx);
}

pub fn warn(window: &mut Window, cx: &mut App, text: impl Into<SharedString>) {
    window.push_notification(Notification::warning(text), cx);
}

/// 错误文本出口统一截断：上游报错可能是一整页 HTML，直接糊上通知条会撑爆布局。
pub fn fail(window: &mut Window, cx: &mut App, text: impl Into<SharedString>) {
    let text: SharedString = text.into();
    let shown = if text.chars().count() > 300 {
        let cut: String = text.chars().take(300).collect();
        format!("{cut}…")
    } else {
        text.to_string()
    };
    window.push_notification(Notification::error(shown), cx);
}

/// 复制一段文字并提示一声。
pub fn copy(window: &mut Window, cx: &mut App, text: &str, what: &str) {
    cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
    ok(window, cx, ::djg_l10n::t!("已复制{what}"; what: what));
}

#[cfg(test)]
thread_local! {
    /// 测试里最近一次弹出的确认框（标题和说明）：对话框的内容画在窗口里，测试平台读不出来。
    pub static LAST_CONFIRM: std::cell::RefCell<Option<(String, String)>> = const { std::cell::RefCell::new(None) };
}

/// 确认对话框：`danger` 为真时确认按钮是红的（删除、清空）。
pub fn confirm(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    message: impl Into<SharedString>,
    ok_label: &'static str,
    danger: bool,
    on_ok: impl Fn(&mut Window, &mut App) + 'static,
) {
    let (title, message): (SharedString, SharedString) = (title.into(), message.into());
    #[cfg(test)]
    LAST_CONFIRM.with(|last| *last.borrow_mut() = Some((title.to_string(), message.to_string())));
    let on_ok = Rc::new(on_ok);
    window.open_alert_dialog(cx, move |alert, _, _| {
        let on_ok = on_ok.clone();
        let props = DialogButtonProps::default().ok_text(ok_label).cancel_text(::djg_l10n::t!("取消"));
        let props = if danger { props.ok_variant(gpui_kit::component::button::ButtonVariant::Danger) } else { props };
        alert.confirm().title(title.clone()).description(message.clone()).button_props(props).on_ok(
            move |_, window, cx| {
                on_ok(window, cx);
                true
            },
        )
    });
}

/// 单行输入的对话框：点「确定」或按回车时调用 `on_ok`；它返回 `Err` 就留在对话框里，并把原因提示出来。
pub fn prompt(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    placeholder: impl Into<SharedString>,
    initial: impl Into<SharedString>,
    ok_label: &'static str,
    on_ok: impl Fn(String, &mut Window, &mut App) -> Result<(), String> + 'static,
) {
    let (title, placeholder, initial): (SharedString, SharedString, SharedString) =
        (title.into(), placeholder.into(), initial.into());
    let input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder).default_value(initial));
    let first_open = Cell::new(true);
    let on_ok = Rc::new(on_ok);
    window.open_dialog(cx, move |dialog, window, cx| {
        // 对话框每次重绘都会走到这里，只在第一次把焦点给输入框
        if first_open.replace(false) {
            input.update(cx, |i, cx| i.focus(window, cx));
        }
        let save = {
            let (input, on_ok) = (input.clone(), on_ok.clone());
            move |window: &mut Window, cx: &mut App| -> bool {
                let text = input.read(cx).value().trim().to_string();
                if text.is_empty() {
                    warn(window, cx, ::djg_l10n::t!("不能为空"));
                    return false;
                }
                match on_ok(text, window, cx) {
                    Ok(()) => true,
                    Err(e) => {
                        fail(window, cx, e);
                        false
                    }
                }
            }
        };
        let on_enter = save.clone();
        dialog
            .title(title.clone())
            .w(px(420.))
            .on_ok(move |_, window, cx| on_enter(window, cx))
            .child(Input::new(&input))
            .footer(
                h_flex()
                    .gap_2()
                    .justify_end()
                    .child(
                        Button::new("prompt-cancel")
                            .label(::djg_l10n::t!("取消"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(Button::new("prompt-ok").primary().label(ok_label).on_click(move |_, window, cx| {
                        if save(window, cx) {
                            window.close_dialog(cx);
                        }
                    })),
            )
    });
}

// ---- 分段控件 ---------------------------------------------------------------------------------

/// 一组互斥的选项。
///
/// 底是文字色的一层淡影，所以放在页面上、标题栏里都合适，浅色和深色下都一样；
/// 选中的那项浮起来，其余的清楚但安静。
#[derive(IntoElement)]
pub struct Segmented {
    id: &'static str,
    labels: Vec<SharedString>,
    selected: usize,
    compact: bool,
    on_select: Option<Rc<SelectHandler>>,
}

type SelectHandler = dyn Fn(&usize, &mut Window, &mut App);

impl Segmented {
    pub fn new<S: Into<SharedString>>(id: &'static str, labels: impl IntoIterator<Item = S>, selected: usize) -> Self {
        Self { id, labels: labels.into_iter().map(Into::into).collect(), selected, compact: false, on_select: None }
    }

    /// 矮一点、字小一点。
    pub fn compact(mut self) -> Self {
        self.compact = true;
        self
    }

    /// 点中某一项时调用，参数是它的序号（已经选中的那项不调用）。
    pub fn on_select(mut self, handler: impl Fn(&usize, &mut Window, &mut App) + 'static) -> Self {
        self.on_select = Some(Rc::new(handler));
        self
    }
}

impl RenderOnce for Segmented {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let dark = theme.is_dark();
        let ink = theme.foreground;
        let track = ink.opacity(0.06);
        let edge = ink.opacity(0.09);
        let pill = if dark { ink.opacity(0.14) } else { theme.background };
        let pill_edge = ink.opacity(0.10);
        let (height, pad_x) = if self.compact { (px(26.), px(10.)) } else { (px(32.), px(14.)) };
        let inset = px(2.);
        let radius = theme.radius_lg;
        let inner = (radius - inset - px(1.)).max(px(0.));

        let (id, selected, compact, on_select) = (self.id, self.selected, self.compact, self.on_select);
        h_flex()
            .id(id)
            .flex_shrink_0()
            .h(height)
            .p(inset)
            .gap(px(2.))
            .rounded(radius)
            .border_1()
            .border_color(edge)
            .bg(track)
            .children(self.labels.into_iter().enumerate().map(|(ix, label)| {
                let on = ix == selected;
                let handler = on_select.clone();
                div()
                    .id((id, ix))
                    .flex()
                    .items_center()
                    .justify_center()
                    .h_full()
                    .px(pad_x)
                    .rounded(inner)
                    // 每一项都有边，选中哪一项都不会让别的挪位置
                    .border_1()
                    .border_color(if on { pill_edge } else { gpui_kit::transparent_black() })
                    .when(compact, |this| this.text_xs())
                    .when(!compact, |this| this.text_sm())
                    .font_medium()
                    .whitespace_nowrap()
                    .when(!on, |this| this.cursor_pointer())
                    .text_color(if on { ink } else { ink.opacity(0.62) })
                    .when(on, |this| this.bg(pill).when(!dark, |this| this.shadow_sm()))
                    .when(!on, |this| this.hover(move |this| this.text_color(ink.opacity(0.9)).bg(ink.opacity(0.05))))
                    .child(label)
                    .when_some(handler.filter(|_| !on), |this, handler| {
                        this.on_click(move |_, window, cx| handler(&ix, window, cx))
                    })
            }))
    }
}

// ---- 格式化 -----------------------------------------------------------------------------------

/// 「刚刚 / 5 分钟前 / 3 小时前 / 昨天 / 12-03」。
pub fn rel_time(t: DateTime<Utc>) -> String {
    let now = Utc::now();
    let secs = (now - t).num_seconds();
    if secs < 45 {
        return ::djg_l10n::t!("刚刚").to_string();
    }
    if secs < 3600 {
        return ::djg_l10n::t!("{} 分钟前", (secs / 60).max(1));
    }
    if secs < 86_400 {
        return ::djg_l10n::t!("{} 小时前", secs / 3600);
    }
    let local = t.with_timezone(&Local);
    let days = (Local::now().date_naive() - local.date_naive()).num_days();
    match days {
        0 => local.format("%H:%M").to_string(),
        1 => ::djg_l10n::t!("昨天").to_string(),
        2..=6 => ::djg_l10n::t!("{days} 天前"; days: days),
        _ => local.format("%m-%d").to_string(),
    }
}

/// 紧凑相对时间：侧边栏单行右侧展示（如 `刚刚` / `5m` / `14h` / `3d` / `2w` / `3mo` / `1y`）。
pub fn short_rel_time(t: DateTime<Utc>) -> String {
    short_rel_time_from(t, Utc::now())
}

pub fn short_rel_time_from(t: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let secs = (now - t).num_seconds().max(0);
    if secs < 60 {
        return ::djg_l10n::t!("刚刚").to_string();
    }
    if secs < 3_600 {
        return format!("{}m", secs / 60);
    }
    if secs < 86_400 {
        return format!("{}h", secs / 3_600);
    }
    if secs < 86_400 * 7 {
        return format!("{}d", secs / 86_400);
    }
    if secs < 86_400 * 30 {
        return format!("{}w", secs / (86_400 * 7));
    }
    if secs < 86_400 * 365 {
        return format!("{}mo", secs / (86_400 * 30));
    }
    format!("{}y", secs / (86_400 * 365))
}

/// Token 数 → 1234 显示 1.2K、1_500_000 显示 1.5M、整数倍去掉小数。
pub fn tokens(n: u64) -> String {
    ::djg_l10n::units::tokens(n)
}

/// 毫秒 → 「320ms / 4.2s / 2m05s / 1h05m」。
pub fn duration_ms(ms: u64) -> String {
    ::djg_l10n::units::duration_ms(ms)
}

/// 账本分子金额（1e-12 主单位）加币种显示。
pub fn money_units_text(units: i128, currency: &str) -> String {
    crate::routing_bar::money_text(&djg_core::billing::Money { units, currency: currency.to_owned() })
}

/// 多币种金额表显示，按币种代码排序拼接。
pub fn amounts_text(amounts: &std::collections::BTreeMap<String, i128>) -> String {
    amounts.iter().map(|(currency, units)| money_units_text(*units, currency)).collect::<Vec<_>>().join(" · ")
}

/// 文件大小：1.4 MB、312 KB。
pub fn file_size(bytes: u64) -> String {
    const KB: f64 = 1024.;
    let n = bytes as f64;
    if n >= KB * KB * KB {
        format!("{:.1} GB", n / (KB * KB * KB))
    } else if n >= KB * KB {
        format!("{:.1} MB", n / (KB * KB))
    } else if n >= KB {
        format!("{:.0} KB", n / KB)
    } else {
        format!("{bytes} B")
    }
}

/// 路径里的家目录写成 `~`。
pub fn tilde(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() {
            "~".to_string()
        } else {
            format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display())
        };
    }
    path.display().to_string()
}

/// 路径的最后一段（工作区名字）。
pub fn dir_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string())
}

// ---- 各系统里的叫法 ----------------------------------------------------------------------------
//
// 文件管理器在 macOS 上叫访达，Windows 的资源管理器、Linux 各家的文件管理器统称「文件管理器」；
// 废纸篓在 Windows 和 Linux 上叫回收站。各写一整句，翻译才能照各语言的习惯译。

/// 菜单项「在访达中显示」。
pub fn reveal_label() -> &'static str {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!("在访达中显示")
    } else {
        ::djg_l10n::t!("在文件管理器中显示")
    }
}

/// 菜单项「在访达中显示文件夹」。
pub fn reveal_folder_label() -> &'static str {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!("在访达中显示文件夹")
    } else {
        ::djg_l10n::t!("在文件管理器中显示文件夹")
    }
}

/// 菜单项「在访达中显示当前目录」。
pub fn reveal_dir_label() -> &'static str {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!("在访达中显示当前目录")
    } else {
        ::djg_l10n::t!("在文件管理器中显示当前目录")
    }
}

/// 悬停提示：完整路径加一句「点击在访达中显示」。
pub fn reveal_hint(full: &str) -> String {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!("{full}\n点击在访达中显示"; full: full)
    } else {
        ::djg_l10n::t!("{full}\n点击在文件管理器中显示"; full: full)
    }
}

/// 菜单项「移到废纸篓…」。
pub fn trash_label() -> &'static str {
    if cfg!(target_os = "macos") { ::djg_l10n::t!("移到废纸篓…") } else { ::djg_l10n::t!("移到回收站…") }
}

/// 确认框的按钮「移到废纸篓」。
pub fn trash_button() -> &'static str {
    if cfg!(target_os = "macos") { ::djg_l10n::t!("移到废纸篓") } else { ::djg_l10n::t!("移到回收站") }
}

/// 确认框的标题：把某个文件移到废纸篓。
pub fn trash_title(name: &str) -> String {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!("把「{name}」移到废纸篓？"; name: name)
    } else {
        ::djg_l10n::t!("把「{name}」移到回收站？"; name: name)
    }
}

/// 确认框里的说明：之后还能找回。
pub fn trash_note() -> &'static str {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!("之后可以在废纸篓里找回。")
    } else {
        ::djg_l10n::t!("之后可以在回收站里找回。")
    }
}

/// 放弃更改时的提醒：已有文件的修改还原、新建的文件移到废纸篓。
pub fn discard_note() -> &'static str {
    if cfg!(target_os = "macos") {
        ::djg_l10n::t!("对已有文件的修改会被还原，无法恢复；新建的文件会移到废纸篓。")
    } else {
        ::djg_l10n::t!("对已有文件的修改会被还原，无法恢复；新建的文件会移到回收站。")
    }
}

// ---- 文件与标签的图标 --------------------------------------------------------------------------

/// 按扩展名挑一个文件图标：图片、代码、文本、其他。
pub fn file_icon(path: &Path) -> IconName {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "bmp" | "icns" | "avif" => IconName::FileImage,
        "md" | "markdown" | "txt" | "log" | "rst" | "text" => IconName::FileText,
        "rs" | "py" | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "go" | "c" | "h" | "cc" | "cpp" | "hpp"
        | "java" | "kt" | "swift" | "rb" | "php" | "sh" | "zsh" | "bash" | "lua" | "sql" | "css" | "scss" | "html"
        | "vue" | "svelte" | "json" | "toml" | "yaml" | "yml" | "xml" | "zig" | "cs" | "dart" | "ex" | "exs" | "hs"
        | "scala" | "lock" => IconName::FileCode,
        _ => IconName::File,
    }
}

/// 标签左边的图标。
pub fn tab_icon(kind: &TabKind) -> IconName {
    match kind {
        TabKind::Files => IconName::FolderTree,
        TabKind::Git => IconName::GitBranch,
        TabKind::File(path) => file_icon(path),
        TabKind::Diff(_) => IconName::GitCompare,
        TabKind::Terminal(_) => IconName::SquareTerminal,
        TabKind::Browser(_) => IconName::Globe,
        TabKind::SideQuestion(_) => IconName::MessageSquarePlus,
        TabKind::CostCenter => IconName::Gauge,
        TabKind::NetworkMonitor => IconName::Server,
        TabKind::HarnessMonitor => IconName::Activity,
        TabKind::Deliverables => IconName::FileCheck,
        TabKind::Attachment(target) => file_icon(std::path::Path::new(&target.name)),
    }
}

/// 将指定文本写到用户选择的新文件，保留任何同名文件。
pub fn save_text(directory: &std::path::Path, name: &str, text: String, window: &mut Window, cx: &mut App) {
    let picked = cx.prompt_for_new_path(directory, Some(name));
    let handle = window.window_handle();
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(file))) = picked.await {
            let saved = djg_core::tool::save_file(&file, None, text.as_bytes());
            let _ = handle.update(cx, |_, window, cx| match saved {
                Ok(()) => ok(window, cx, ::djg_l10n::t!("文件已导出")),
                Err(e) => fail(window, cx, e.to_string()),
            });
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::short_rel_time_from;
    use chrono::{TimeDelta, Utc};

    #[test]
    fn 紧凑相对时间格式() {
        let now = Utc::now();
        assert_eq!(short_rel_time_from(now - TimeDelta::seconds(20), now), ::djg_l10n::t!("刚刚"));
        assert_eq!(short_rel_time_from(now - TimeDelta::minutes(5), now), "5m");
        assert_eq!(short_rel_time_from(now - TimeDelta::hours(14), now), "14h");
        assert_eq!(short_rel_time_from(now - TimeDelta::days(3), now), "3d");
        assert_eq!(short_rel_time_from(now - TimeDelta::days(14), now), "2w");
        assert_eq!(short_rel_time_from(now - TimeDelta::days(65), now), "2mo");
        assert_eq!(short_rel_time_from(now - TimeDelta::days(400), now), "1y");
    }
}
