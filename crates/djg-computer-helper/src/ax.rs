//! 辅助功能（Accessibility）：读取应用的界面结构，按元素点击、设值，按路径点菜单。
//!
//! 能用界面结构的地方比靠截图猜坐标可靠得多：元素有名字、有角色、不会因为缩放而点偏，
//! 而且完全不看图的模型也能用。

use std::ffi::c_void;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use core_foundation::array::CFArray;
use core_foundation::base::{CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::geometry::{CGPoint, CGSize};

use crate::apps::AppInfo;
use crate::display::Rect;
use crate::sys;

/// 一个界面元素（持有系统对象的一份引用）。
#[derive(Clone)]
pub struct Ax(CFType);

impl Ax {
    pub fn try_application(pid: i32) -> Option<Ax> {
        // SAFETY: Create 规则：返回的是 +1 引用，先判空再交给 CFType 管理。
        let raw = unsafe { sys::AXUIElementCreateApplication(pid) };
        (!raw.is_null()).then(|| Ax(unsafe { CFType::wrap_under_create_rule(raw) }))
    }

    pub fn application(pid: i32) -> Ax {
        Self::try_application(pid).expect("AXUIElementCreateApplication returned null")
    }

    fn raw(&self) -> sys::AXUIElementRef {
        self.0.as_CFTypeRef()
    }

    /// 单次读取的超时：被查询的应用卡住时不要把我们也拖死。
    pub fn set_timeout(&self, secs: f32) {
        // SAFETY: raw 是有效的元素引用。
        unsafe { sys::AXUIElementSetMessagingTimeout(self.raw(), secs) };
    }

    pub fn attr(&self, name: &str) -> Option<CFType> {
        let key = CFString::new(name);
        let mut out: CFTypeRef = std::ptr::null();
        // SAFETY: key/out 有效；成功时 out 是 +1 引用。
        let err = unsafe { sys::AXUIElementCopyAttributeValue(self.raw(), key.as_concrete_TypeRef(), &mut out) };
        if err != sys::AX_OK || out.is_null() {
            return None;
        }
        // SAFETY: 参数都是有效对象，返回值按系统接口约定的引用规则处理。
        Some(unsafe { CFType::wrap_under_create_rule(out) })
    }

    /// 一次取多个属性（一次进程间调用）。取不到的位置是 `None`。
    pub fn attrs(&self, names: &[&str]) -> Vec<Option<CFType>> {
        let keys: Vec<CFString> = names.iter().map(|n| CFString::new(n)).collect();
        let array = CFArray::from_CFTypes(&keys);
        let mut out = std::ptr::null();
        // SAFETY: array 有效；成功时 out 是 +1 的数组引用。
        let err = unsafe {
            sys::AXUIElementCopyMultipleAttributeValues(self.raw(), array.as_concrete_TypeRef(), 0, &mut out)
        };
        if err != sys::AX_OK || out.is_null() {
            return vec![None; names.len()];
        }
        // SAFETY: 参数都是有效对象，返回值按系统接口约定的引用规则处理。
        let values: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(out) };
        let mut result: Vec<Option<CFType>> = values
            .iter()
            .map(|v| {
                let v: CFType = (*v).clone();
                (!is_ax_error(&v)).then_some(v)
            })
            .collect();
        result.resize(names.len(), None);
        result
    }

    pub fn string(&self, name: &str) -> Option<String> {
        self.attr(name)?.downcast_into::<CFString>().map(|s| s.to_string())
    }

    pub fn flag(&self, name: &str) -> Option<bool> {
        self.attr(name)?.downcast_into::<CFBoolean>().map(bool::from)
    }

    pub fn element(&self, name: &str) -> Option<Ax> {
        let v = self.attr(name)?;
        (v.type_of() == self.0.type_of()).then(|| Ax(v))
    }

    pub fn element_list(&self, name: &str) -> Vec<Ax> {
        let Some(list) = self.attr(name).and_then(|v| v.downcast_into::<CFArray>()) else {
            return Vec::new();
        };
        let expected = self.0.type_of();
        list.iter()
            .filter_map(|p| {
                if p.is_null() {
                    return None;
                }
                // SAFETY: 已判空，数组元素为 CF 对象；wrap_under_get_rule 会增加引用计数，随后校验类型匹配。
                let v = unsafe { CFType::wrap_under_get_rule(*p) };
                (v.type_of() == expected).then_some(Ax(v))
            })
            .collect()
    }

    pub fn children(&self) -> Vec<Ax> {
        self.element_list("AXChildren")
    }

    pub fn frame(&self) -> Option<Rect> {
        let pos = self.attr("AXPosition")?;
        let size = self.attr("AXSize")?;
        rect_from(&pos, &size)
    }

    pub fn actions(&self) -> Vec<String> {
        let mut out = std::ptr::null();
        // SAFETY: out 有效；成功时是 +1 的数组引用。
        let err = unsafe { sys::AXUIElementCopyActionNames(self.raw(), &mut out) };
        if err != sys::AX_OK || out.is_null() {
            return Vec::new();
        }
        // SAFETY: 参数都是有效对象，返回值按系统接口约定的引用规则处理。
        let names: CFArray<CFString> = unsafe { CFArray::wrap_under_create_rule(out) };
        names.iter().map(|s| s.to_string()).collect()
    }

    pub fn perform(&self, action: &str) -> Result<(), sys::AXError> {
        let name = CFString::new(action);
        // SAFETY: 参数有效。
        let err = unsafe { sys::AXUIElementPerformAction(self.raw(), name.as_concrete_TypeRef()) };
        if err == sys::AX_OK { Ok(()) } else { Err(err) }
    }

    pub fn set_attr(&self, name: &str, value: &CFType) -> Result<(), sys::AXError> {
        let key = CFString::new(name);
        // SAFETY: 参数有效。
        let err =
            unsafe { sys::AXUIElementSetAttributeValue(self.raw(), key.as_concrete_TypeRef(), value.as_CFTypeRef()) };
        if err == sys::AX_OK { Ok(()) } else { Err(err) }
    }

    pub fn set_text(&self, text: &str) -> Result<(), sys::AXError> {
        self.set_attr("AXValue", &CFString::new(text).as_CFType())
    }

    pub fn focus(&self) -> Result<(), sys::AXError> {
        self.set_attr("AXFocused", &CFBoolean::true_value().as_CFType())
    }

    pub fn role(&self) -> String {
        self.string("AXRole").unwrap_or_default()
    }

    pub fn subrole(&self) -> String {
        self.string("AXSubrole").unwrap_or_default()
    }

    /// 给人看的名字：标题、描述、占位文字，取第一个非空的。
    pub fn label(&self) -> String {
        ["AXTitle", "AXDescription", "AXPlaceholderValue"]
            .iter()
            .filter_map(|k| self.string(k))
            .find(|s| !s.trim().is_empty())
            .unwrap_or_default()
    }
}

fn is_ax_error(v: &CFType) -> bool {
    // SAFETY: 只读类型信息。
    v.type_of() == unsafe { sys::AXValueGetTypeID() }
        && unsafe { sys::AXValueGetType(v.as_CFTypeRef()) } == sys::AX_VALUE_AXERROR
}

fn rect_from(pos: &CFType, size: &CFType) -> Option<Rect> {
    // SAFETY: 只读类型 ID。
    let ax_value_type = unsafe { sys::AXValueGetTypeID() };
    if pos.type_of() != ax_value_type || size.type_of() != ax_value_type {
        return None;
    }
    let mut p = CGPoint::new(0.0, 0.0);
    let mut s = CGSize::new(0.0, 0.0);
    // SAFETY: 已确认 pos 和 size 均为 AXValue，目标结构体与声明类型一致。
    let ok = unsafe {
        sys::AXValueGetValue(pos.as_CFTypeRef(), sys::AX_VALUE_CGPOINT, (&mut p as *mut CGPoint).cast::<c_void>())
            && sys::AXValueGetValue(size.as_CFTypeRef(), sys::AX_VALUE_CGSIZE, (&mut s as *mut CGSize).cast::<c_void>())
    };
    ok.then_some(Rect { x: p.x, y: p.y, w: s.width, h: s.height })
}

/// 元素的值（字符串、数字、布尔）转成文字。
fn value_text(v: &CFType) -> Option<String> {
    if let Some(s) = v.downcast::<CFString>() {
        return Some(s.to_string());
    }
    if let Some(n) = v.downcast::<CFNumber>() {
        return n.to_i64().map(|i| i.to_string()).or_else(|| n.to_f64().map(|f| format!("{f:.2}")));
    }
    v.downcast::<CFBoolean>().map(|b| bool::from(b).to_string())
}

fn clip(s: &str, max: usize) -> String {
    let flat: String = s.chars().map(|c| if c == '\n' || c == '\r' { '⏎' } else { c }).collect();
    if flat.chars().count() <= max {
        return flat;
    }
    let head: String = flat.chars().take(max).collect();
    format!("{head}…")
}

// ---- 快照 ----------------------------------------------------------------------------------

/// 一次界面快照：给模型看的文字，加上按编号排好的元素（之后按编号操作）。
pub struct Snapshot {
    pub text: String,
    pub elements: Vec<Ax>,
}

const ATTRS: [&str; 12] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXEnabled",
    "AXFocused",
    "AXSelected",
    "AXPlaceholderValue",
    "AXExpanded",
    "AXPosition",
    "AXSize",
    "AXHelp",
];

/// 有值可读的角色：值要另取（文本框的值可能很大，不能一股脑全取）。
const VALUE_ROLES: [&str; 11] = [
    "AXTextField",
    "AXTextArea",
    "AXComboBox",
    "AXCheckBox",
    "AXRadioButton",
    "AXSlider",
    "AXStaticText",
    "AXPopUpButton",
    "AXIncrementor",
    "AXProgressIndicator",
    "AXSwitch",
];

const INTERACTIVE: [&str; 20] = [
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXPopUpButton",
    "AXMenuButton",
    "AXComboBox",
    "AXTextField",
    "AXTextArea",
    "AXSlider",
    "AXIncrementor",
    "AXDisclosureTriangle",
    "AXLink",
    "AXMenuItem",
    "AXMenuBarItem",
    "AXColorWell",
    "AXSwitch",
    "AXTab",
    "AXSegmentedControl",
    "AXDockItem",
    "AXTabButton",
];

/// 纯装饰/布局的角色：不列，也不往里看。
const SKIP: [&str; 7] =
    ["AXScrollBar", "AXSplitter", "AXValueIndicator", "AXGrowArea", "AXMatte", "AXRuler", "AXHandle"];

/// 子元素很多的容器：只看前面一部分。
const LONG_LISTS: [&str; 5] = ["AXTable", "AXOutline", "AXList", "AXBrowser", "AXGrid"];

const MAX_DEPTH: usize = 28;

struct Info {
    role: String,
    subrole: String,
    label: String,
    value: Option<String>,
    enabled: bool,
    focused: bool,
    selected: bool,
    expanded: Option<bool>,
    zero_size: bool,
}

fn role_name(role: &str, subrole: &str, parent_role: &str) -> String {
    let name = match (role, subrole) {
        ("AXTextField", "AXSearchField") => "search field",
        ("AXTextField", "AXSecureTextField") => "secure text field",
        ("AXCheckBox", "AXToggle") | ("AXCheckBox", "AXSwitch") => "switch",
        ("AXRadioButton", _) if parent_role == "AXTabGroup" => "tab",
        ("AXButton", "AXCloseButton") => "close button",
        ("AXButton", "AXMinimizeButton") => "minimize button",
        ("AXButton", "AXFullScreenButton") | ("AXButton", "AXZoomButton") => "zoom button",
        ("AXButton", _) => "button",
        ("AXCheckBox", _) => "checkbox",
        ("AXRadioButton", _) => "radio button",
        ("AXPopUpButton", _) => "popup button",
        ("AXMenuButton", _) => "menu button",
        ("AXComboBox", _) => "combo box",
        ("AXTextField", _) => "text field",
        ("AXTextArea", _) => "text area",
        ("AXSlider", _) => "slider",
        ("AXIncrementor", _) => "stepper",
        ("AXDisclosureTriangle", _) => "disclosure triangle",
        ("AXLink", _) => "link",
        ("AXMenuItem", _) => "menu item",
        ("AXMenuBarItem", _) => "menu bar item",
        ("AXMenuBar", _) => "menu bar",
        ("AXMenu", _) => "menu",
        ("AXStaticText", _) => "text",
        ("AXImage", _) => "image",
        ("AXRow", _) => "row",
        ("AXCell", _) => "cell",
        ("AXColumn", _) => "column",
        ("AXTable", _) => "table",
        ("AXOutline", _) => "outline",
        ("AXList", _) => "list",
        ("AXGroup", _) => "group",
        ("AXToolbar", _) => "toolbar",
        ("AXTabGroup", _) => "tab group",
        ("AXScrollArea", _) => "scroll area",
        ("AXSplitGroup", _) => "split group",
        ("AXWindow", _) => "window",
        ("AXSheet", _) => "sheet",
        ("AXDrawer", _) => "drawer",
        ("AXPopover", _) => "popover",
        ("AXWebArea", _) => "web area",
        ("AXHeading", _) => "heading",
        ("AXProgressIndicator", _) => "progress",
        ("AXColorWell", _) => "color well",
        ("AXSegmentedControl", _) => "segmented control",
        (other, _) => return other.trim_start_matches("AX").to_lowercase(),
    };
    name.to_string()
}

struct Walker {
    out: String,
    elements: Vec<Ax>,
    max: usize,
    deadline: Instant,
    cut: bool,
}

impl Walker {
    fn read(&self, el: &Ax) -> Info {
        let a = el.attrs(&ATTRS);
        let text = |i: usize| a[i].as_ref().and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string());
        let flag = |i: usize| a[i].as_ref().and_then(|v| v.downcast::<CFBoolean>()).map(bool::from);
        let role = text(0).unwrap_or_default();
        let subrole = text(1).unwrap_or_default();
        let label = [text(2), text(3), text(7), text(11)]
            .into_iter()
            .flatten()
            .find(|s| !s.trim().is_empty())
            .unwrap_or_default();
        let frame = match (&a[9], &a[10]) {
            (Some(p), Some(s)) => rect_from(p, s),
            _ => None,
        };
        let value = if subrole == "AXSecureTextField" || !VALUE_ROLES.contains(&role.as_str()) {
            None
        } else if role == "AXTextArea"
            && el
                .attr("AXNumberOfCharacters")
                .and_then(|v| v.downcast::<CFNumber>())
                .and_then(|n| n.to_i64())
                .is_some_and(|n| n > 4000)
        {
            Some(::djg_l10n::t!("（内容很长，已省略）").to_string())
        } else {
            el.attr("AXValue").and_then(|v| value_text(&v))
        };
        Info {
            role,
            subrole,
            label,
            value,
            enabled: flag(4).unwrap_or(true),
            focused: flag(5).unwrap_or(false),
            selected: flag(6).unwrap_or(false),
            expanded: flag(8),
            zero_size: frame.is_some_and(|f| f.w < 1.0 || f.h < 1.0),
        }
    }

    fn should_print(&self, i: &Info, parent_label: &str) -> bool {
        let role = i.role.as_str();
        if role.is_empty() || SKIP.contains(&role) {
            return false;
        }
        if i.zero_size && role != "AXMenuItem" && role != "AXMenuBarItem" && role != "AXMenu" {
            return false;
        }
        if INTERACTIVE.contains(&role) || matches!(role, "AXWindow" | "AXSheet" | "AXPopover" | "AXDrawer") {
            return true;
        }
        match role {
            "AXStaticText" | "AXHeading" => {
                let text = i.value.as_deref().filter(|v| !v.is_empty()).unwrap_or(&i.label);
                !text.trim().is_empty() && text != parent_label
            }
            "AXImage" | "AXRow" | "AXCell" | "AXColumn" => !i.label.is_empty() && i.label != parent_label,
            // 容器：有名字才算地标
            _ => !i.label.is_empty(),
        }
    }

    fn should_descend(&self, i: &Info) -> bool {
        let role = i.role.as_str();
        if SKIP.contains(&role) || i.subrole == "AXSecureTextField" {
            return false;
        }
        // 菜单只在展开（被选中）时才往里看，不然整个菜单栏的几百项都会列出来
        !matches!(role, "AXMenuBarItem" | "AXMenuItem") || i.selected
    }

    fn visit(&mut self, el: &Ax, depth: usize, indent: usize, parent_role: &str, parent_label: &str) {
        if self.elements.len() >= self.max || Instant::now() > self.deadline {
            self.cut = true;
            return;
        }
        if depth > MAX_DEPTH {
            return;
        }
        let info = self.read(el);
        let mut child_indent = indent;
        let mut shown_label = parent_label.to_string();
        if self.should_print(&info, parent_label) {
            self.elements.push(el.clone());
            let index = self.elements.len();
            let _ = writeln!(self.out, "{}{}", "  ".repeat(indent), describe(index, &info, parent_role));
            child_indent += 1;
            shown_label = info.label.clone();
        }
        if !self.should_descend(&info) {
            return;
        }
        let kids = el.children();
        let limit = if LONG_LISTS.contains(&info.role.as_str()) { 60 } else { 400 };
        for k in kids.iter().take(limit) {
            self.visit(k, depth + 1, child_indent, &info.role, &shown_label);
            if self.cut {
                return;
            }
        }
        if kids.len() > limit {
            let _ = writeln!(
                self.out,
                "{}",
                ::djg_l10n::t!("{}（…还有 {} 项没有列出）", "  ".repeat(child_indent), kids.len() - limit)
            );
        }
    }
}

fn describe(index: usize, i: &Info, parent_role: &str) -> String {
    let mut line = format!("[{index}] {}", role_name(&i.role, &i.subrole, parent_role));
    if !i.label.is_empty() {
        let _ = write!(line, " \"{}\"", clip(&i.label, 80));
    }
    if let Some(v) = i.value.as_deref().filter(|v| !v.is_empty() && *v != i.label) {
        match (i.role.as_str(), v) {
            ("AXCheckBox" | "AXRadioButton" | "AXSwitch", "1") => line.push_str(" (checked)"),
            ("AXCheckBox" | "AXRadioButton" | "AXSwitch", "0") => line.push_str(" (unchecked)"),
            ("AXCheckBox", "2") => line.push_str(" (mixed)"),
            _ => {
                let _ = write!(line, " value=\"{}\"", clip(v, 100));
            }
        }
    }
    let mut flags: Vec<&str> = Vec::new();
    if !i.enabled {
        flags.push("disabled");
    }
    if i.focused {
        flags.push("focused");
    }
    if i.selected {
        flags.push("selected");
    }
    match i.expanded {
        Some(true) => flags.push("expanded"),
        Some(false) => flags.push("collapsed"),
        None => {}
    }
    if !flags.is_empty() {
        let _ = write!(line, " ({})", flags.join(", "));
    }
    line
}

/// 读取一个应用的界面结构：前台窗口的元素树（带编号）、其他窗口的标题、菜单栏。
pub fn snapshot(app: &AppInfo, max_elements: usize, budget: Duration) -> Snapshot {
    let Some(root) = Ax::try_application(app.pid) else {
        return Snapshot { text: format!("App: {}\n(accessibility unavailable)\n", app.label()), elements: Vec::new() };
    };
    root.set_timeout(1.5);
    // Electron、Chromium 默认不暴露界面结构，设了这个开关它们才会去建（要一小会儿）
    let _ = root.set_attr("AXManualAccessibility", &CFBoolean::true_value().as_CFType());
    let start = Instant::now();
    let first = walk(app, &root, max_elements, budget);
    // 第一轮已经拿够元素或已经耗尽预算时不再休眠并重跑第二轮，避免超时翻倍。
    if first.elements.len() >= 8 || start.elapsed() >= budget {
        return first;
    }
    std::thread::sleep(Duration::from_millis(600));
    let second = walk(app, &root, max_elements, budget);
    if second.elements.len() > first.elements.len() { second } else { first }
}

fn walk(app: &AppInfo, root: &Ax, max_elements: usize, budget: Duration) -> Snapshot {
    let mut w = Walker {
        out: String::new(),
        elements: Vec::new(),
        max: max_elements,
        deadline: Instant::now() + budget,
        cut: false,
    };
    let _ = writeln!(w.out, "App: {}{}", app.label(), if app.active { " — frontmost" } else { "" });

    let windows = root.element_list("AXWindows");
    let focused =
        root.element("AXFocusedWindow").or_else(|| root.element("AXMainWindow")).or_else(|| windows.first().cloned());
    match &focused {
        Some(win) => {
            let _ = writeln!(w.out, "Window:");
            w.visit(win, 0, 1, "", "");
        }
        None => {
            let _ = writeln!(w.out, "(no open window)");
        }
    }
    let others: Vec<String> = windows
        .iter()
        .filter(|win| focused.as_ref().is_none_or(|f| f.0 != win.0))
        .map(|win| win.string("AXTitle").unwrap_or_default())
        .filter(|t| !t.is_empty())
        .collect();
    if !others.is_empty() {
        let _ = writeln!(
            w.out,
            "Other windows: {}",
            others.iter().map(|t| format!("\"{}\"", clip(t, 60))).collect::<Vec<_>>().join(", ")
        );
    }
    if let Some(bar) = root.element("AXMenuBar") {
        w.cut = false;
        let _ = writeln!(w.out, "Menu bar (use the `menu` action for menu commands):");
        w.visit(&bar, 0, 1, "", "");
    }
    if w.cut {
        let _ = writeln!(
            w.out,
            "{}",
            ::djg_l10n::t!("（界面元素太多，列表已截断；需要更多请指定 app 或先滚动、切换到相关区域再取一次）")
        );
    }
    Snapshot { text: w.out, elements: w.elements }
}

// ---- 菜单 ----------------------------------------------------------------------------------

fn normalize_title(s: &str) -> String {
    s.trim().trim_end_matches(['…', '.']).trim().to_lowercase()
}

/// 按路径（如 `["文件", "导出为", "PDF"]`）执行菜单命令。
pub fn press_menu(app: &AppInfo, path: &[String]) -> Result<String, String> {
    let root = Ax::try_application(app.pid).ok_or_else(|| ::djg_l10n::t!("{} 没有可访问的菜单栏", app.name))?;
    root.set_timeout(2.0);
    let bar = root.element("AXMenuBar").ok_or_else(|| ::djg_l10n::t!("{} 没有可访问的菜单栏", app.name))?;
    let mut level = bar.children();
    let mut walked: Vec<String> = Vec::new();
    for (i, want) in path.iter().enumerate() {
        let wanted = normalize_title(want);
        let titles: Vec<(Ax, String)> =
            level.iter().map(|m| (m.clone(), m.string("AXTitle").unwrap_or_default())).collect();
        let item = titles
            .iter()
            .find(|(_, t)| normalize_title(t) == wanted)
            .or_else(|| titles.iter().find(|(_, t)| !wanted.is_empty() && normalize_title(t).contains(&wanted)))
            .map(|(m, t)| (m.clone(), t.clone()));
        let Some((item, title)) = item else {
            let names: Vec<&str> = titles.iter().map(|(_, t)| t.as_str()).filter(|t| !t.is_empty()).collect();
            return Err(
                ::djg_l10n::t!("找不到菜单项「{want}」。这一层有：{}", names.join(::djg_l10n::t!("、")); want: want),
            );
        };
        walked.push(title);
        if i + 1 == path.len() {
            if item.flag("AXEnabled") == Some(false) {
                return Err(::djg_l10n::t!("菜单项「{}」当前不可用（灰色）", walked.join(" > ")));
            }
            item.perform("AXPress")
                .map_err(|e| ::djg_l10n::t!("无法点击菜单项「{}」（AX 错误 {e}）", walked.join(" > "); e: e))?;
            return Ok(walked.join(" > "));
        }
        let menu = item
            .children()
            .into_iter()
            .find(|c| c.role() == "AXMenu")
            .ok_or_else(|| ::djg_l10n::t!("「{}」没有子菜单", walked.join(" > ")))?;
        level = menu.children();
    }
    Err(::djg_l10n::t!("没有指定菜单路径").to_string())
}

/// 一句话描述一个元素：`button "Save"`。
pub fn short(el: &Ax) -> String {
    let name = role_name(&el.role(), &el.subrole(), "");
    let label = el.label();
    if label.is_empty() { name } else { format!("{name} \"{}\"", clip(&label, 60)) }
}

/// 焦点所在的是不是密码输入框。
pub fn focused_is_secure(app: &AppInfo) -> bool {
    let root = Ax::application(app.pid);
    root.set_timeout(1.0);
    root.element("AXFocusedUIElement").is_some_and(|f| f.subrole() == "AXSecureTextField")
}
