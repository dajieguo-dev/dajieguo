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
#[derive(Clone, PartialEq)]
pub struct Ax(CFType);

impl Ax {
    pub fn try_application(pid: i32) -> Option<Ax> {
        // SAFETY: Create 规则：返回的是 +1 引用，先判空再交给 CFType 管理。
        let raw = unsafe { sys::AXUIElementCreateApplication(pid) };
        (!raw.is_null()).then(|| Ax(unsafe { CFType::wrap_under_create_rule(raw) }))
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

    pub fn sensitive(&self) -> bool {
        self.subrole() == "AXSecureTextField"
            || (matches!(self.role().as_str(), "AXTextField" | "AXTextArea" | "AXComboBox")
                && sensitive_label(&self.label()))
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

fn sensitive_label(label: &str) -> bool {
    let label = label.trim().to_lowercase();
    // l10n:ignore —— 系统和网站提供的控件名，不能随界面语言切换。
    [
        "密码",
        "验证码",
        "动态口令",
        "安全码",
        "password",
        "one-time code",
        "verification code",
        "security code",
        "passcode",
        "card number",
        "cvv",
        "cvc",
    ]
    .iter()
    .any(|s| label.contains(s))
        || label == "otp"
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
    pub window: Option<WindowStamp>,
    pub identities: Vec<(String, String)>,
    pub elements: Vec<Ax>,
}

/// 窗口对象、标题和文档用于识别同一进程里的窗口或标签变化。坐标还要核对窗口位置。
#[derive(Clone)]
pub struct WindowStamp {
    pub window: Ax,
    title: String,
    document: Option<String>,
    frame: Option<Rect>,
}

impl WindowStamp {
    fn read(window: Ax) -> Self {
        let title = window.string("AXTitle").unwrap_or_default();
        let document = window.string("AXDocument");
        let frame = window.frame();
        Self { window, title, document, frame }
    }

    pub fn matches(&self, other: &Self, coordinates: bool) -> bool {
        self.window == other.window
            && self.title == other.title
            && self.document == other.document
            && (!coordinates || self.frame == other.frame)
    }
}

fn root(pid: i32) -> Option<Ax> {
    let app = Ax::try_application(pid)?;
    app.set_timeout(0.6);
    Some(app)
}

pub fn window(pid: i32) -> Option<WindowStamp> {
    let root = root(pid)?;
    root.element("AXFocusedWindow").or_else(|| root.element("AXMainWindow")).map(WindowStamp::read)
}

/// 在真正点击前检查命中的是哪个应用，避免把鼠标事件送到遮挡窗口。
pub fn hit_test(pid: i32, window: Option<&WindowStamp>, x: f64, y: f64) -> bool {
    // SAFETY: Create/Copy 返回的非空对象均为 +1 引用；out 和 actual 均指向本地有效存储。
    unsafe {
        let system = sys::AXUIElementCreateSystemWide();
        if system.is_null() {
            return false;
        }
        let system = Ax(CFType::wrap_under_create_rule(system));
        system.set_timeout(0.5);
        let mut out = std::ptr::null();
        if sys::AXUIElementCopyElementAtPosition(system.raw(), x as f32, y as f32, &mut out) != sys::AX_OK
            || out.is_null()
        {
            return false;
        }
        let hit = Ax(CFType::wrap_under_create_rule(out));
        let mut actual = 0;
        if sys::AXUIElementGetPid(hit.raw(), &mut actual) != sys::AX_OK || actual != pid {
            return false;
        }
        // 当控件不提供 AXWindow 时，也要核对命中对象本身或顶层窗口。
        window.is_none_or(|expected| {
            hit == expected.window
                || hit
                    .element("AXWindow")
                    .or_else(|| hit.element("AXTopLevelUIElement"))
                    .is_some_and(|win| win == expected.window)
        })
    }
}

pub fn windows(pid: i32) -> impl Iterator<Item = (String, Ax)> {
    // 列表展示可以截断，按标题切换时须在全部窗口中排除同名项。
    root(pid)
        .map(|root| root.element_list("AXWindows"))
        .unwrap_or_default()
        .into_iter()
        .map(|el| (el.string("AXTitle").unwrap_or_default(), el))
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
    identities: Vec<(String, String)>,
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
        let protected = subrole == "AXSecureTextField"
            || (matches!(role.as_str(), "AXTextField" | "AXTextArea" | "AXComboBox") && sensitive_label(&label));
        let value = if protected || !VALUE_ROLES.contains(&role.as_str()) {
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
            self.identities.push((info.role.clone(), info.label.clone()));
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

/// 重新读取与快照一致的标识，动态列表可能把原控件复用于别的记录。
pub fn same_element(el: &Ax, identity: &(String, String)) -> bool {
    let values = el.attrs(&["AXRole", "AXTitle", "AXDescription", "AXPlaceholderValue", "AXHelp"]);
    let strings: Vec<_> = values
        .iter()
        .map(|v| v.as_ref().and_then(|v| v.downcast::<CFString>()).map(|s| s.to_string()).unwrap_or_default())
        .collect();
    let label = strings.iter().skip(1).find(|s| !s.trim().is_empty()).map(String::as_str).unwrap_or_default();
    strings.first() == Some(&identity.0) && label == identity.1
}

/// 读取一个应用的界面结构：前台窗口的元素树（带编号）、其他窗口的标题、菜单栏。
pub fn snapshot(app: &AppInfo, max_elements: usize, budget: Duration) -> Snapshot {
    let Some(root) = Ax::try_application(app.pid) else {
        return Snapshot {
            text: format!("App: {}\n(accessibility unavailable)\n", app.label()),
            elements: Vec::new(),
            window: None,
            identities: Vec::new(),
        };
    };
    root.set_timeout(1.5);
    // Electron、Chromium 默认不暴露界面结构，设了这个开关它们才会去建（要一小会儿）
    let _ = root.set_attr("AXManualAccessibility", &CFBoolean::true_value().as_CFType());
    let start = Instant::now();
    let first = walk(app, &root, max_elements, budget);
    // 第一轮已经拿够元素或已经耗尽预算时不再休眠并重跑第二轮，避免超时翻倍。
    if first.elements.len() >= 8 || start.elapsed() + Duration::from_millis(600) >= budget {
        return first;
    }
    std::thread::sleep(Duration::from_millis(600));
    let second = walk(app, &root, max_elements, budget.saturating_sub(start.elapsed()));
    if second.elements.len() > first.elements.len() { second } else { first }
}

fn walk(app: &AppInfo, root: &Ax, max_elements: usize, budget: Duration) -> Snapshot {
    let mut w = Walker {
        out: String::new(),
        elements: Vec::new(),
        identities: Vec::new(),
        max: max_elements,
        deadline: Instant::now() + budget,
        cut: false,
    };
    let _ = writeln!(w.out, "App: {}{}", app.label(), if app.active { " — frontmost" } else { "" });

    let windows = root.element_list("AXWindows");
    let focused =
        root.element("AXFocusedWindow").or_else(|| root.element("AXMainWindow")).or_else(|| windows.first().cloned());
    let window = focused.clone().map(WindowStamp::read);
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
        .take(20)
        .take_while(|_| Instant::now() < w.deadline)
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
    if !w.cut
        && Instant::now() < w.deadline
        && let Some(bar) = root.element("AXMenuBar")
    {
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
    Snapshot { text: w.out, elements: w.elements, window, identities: w.identities }
}

// ---- 菜单 ----------------------------------------------------------------------------------

fn normalize_title(s: &str) -> String {
    s.trim().trim_end_matches(['…', '.']).trim().to_lowercase()
}

/// 按路径（如 `["文件", "导出为", "PDF"]`）执行菜单命令。
pub fn press_menu(app: &AppInfo, path: &[String], check: impl Fn() -> Result<(), String>) -> Result<String, String> {
    let root = Ax::try_application(app.pid).ok_or_else(|| ::djg_l10n::t!("{} 没有可访问的菜单栏", app.name))?;
    root.set_timeout(2.0);
    let bar = root.element("AXMenuBar").ok_or_else(|| ::djg_l10n::t!("{} 没有可访问的菜单栏", app.name))?;
    let mut level = bar.children();
    let mut walked: Vec<String> = Vec::new();
    for (i, want) in path.iter().enumerate() {
        check()?;
        let wanted = normalize_title(want);
        let titles: Vec<(Ax, String)> =
            level.iter().map(|m| (m.clone(), m.string("AXTitle").unwrap_or_default())).collect();
        let mut matches = titles.iter().filter(|(_, t)| !wanted.is_empty() && normalize_title(t) == wanted);
        let item = matches.next().cloned();
        if matches.next().is_some() {
            return Err(::djg_l10n::t!("菜单项名称重复，请换用元素编号。").into());
        }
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
            check()?;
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

/// 返回实际键盘焦点，无法确认时由调用方停止输入。
pub fn focused(app: &AppInfo) -> Option<Ax> {
    let root = Ax::try_application(app.pid)?;
    root.set_timeout(1.0);
    root.element("AXFocusedUIElement")
}

#[cfg(test)]
mod tests {
    use core_foundation::data::CFData;

    use super::*;

    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXValueCreate(value_type: u32, value_ptr: *const c_void) -> CFTypeRef;
    }

    fn ax_value(type_id: u32, ptr: *const c_void) -> CFType {
        // SAFETY: ptr 指向与 type_id 对应的结构体，AXValueCreate 复制其内容并返回 +1 引用。
        let raw = unsafe { AXValueCreate(type_id, ptr) };
        assert!(!raw.is_null());
        // SAFETY: 上面非空且为 Create 规则返回值。
        unsafe { CFType::wrap_under_create_rule(raw) }
    }

    fn info(role: &str) -> Info {
        Info {
            role: role.into(),
            subrole: String::new(),
            label: String::new(),
            value: None,
            enabled: true,
            focused: false,
            selected: false,
            expanded: None,
            zero_size: false,
        }
    }

    fn walker() -> Walker {
        Walker {
            out: String::new(),
            elements: Vec::new(),
            identities: Vec::new(),
            max: 10,
            deadline: Instant::now() + Duration::from_secs(10),
            cut: false,
        }
    }

    #[test]
    fn 敏感输入控件不回传值() {
        for label in ["验证码", "Verification code", "CVV", "Password", "otp"] {
            assert!(sensitive_label(label));
        }
        assert!(!sensitive_label("Search"));
    }

    #[test]
    fn clip_换行替换与按字符截断() {
        assert_eq!(clip("hello", 5), "hello");
        assert_eq!(clip("abcdef", 3), "abc…");
        assert_eq!(clip("你好世界", 2), "你好…");
        assert_eq!(clip("a\nb\rc\r\nd", 20), "a⏎b⏎c⏎⏎d");
        assert_eq!(clip("abc", 0), "…");
        assert_eq!(clip("", 5), "");
    }

    #[test]
    fn normalize_title_省略号句号与大小写() {
        assert_eq!(normalize_title("  Save As…  "), "save as");
        assert_eq!(normalize_title("Export..."), "export");
        assert_eq!(normalize_title("Export…"), "export");
        assert_eq!(normalize_title("..."), "");
        assert_eq!(normalize_title(""), "");
        assert_eq!(normalize_title("v1.2"), "v1.2");
        assert_eq!(normalize_title("另存为…"), "另存为");
    }

    #[test]
    fn value_text_字符串数字布尔与其他类型() {
        assert_eq!(value_text(&CFString::new("abc").as_CFType()).as_deref(), Some("abc"));
        assert_eq!(value_text(&CFString::new("").as_CFType()).as_deref(), Some(""));
        assert_eq!(value_text(&CFNumber::from(-42i64).as_CFType()).as_deref(), Some("-42"));
        assert_eq!(value_text(&CFBoolean::true_value().as_CFType()).as_deref(), Some("true"));
        assert_eq!(value_text(&CFBoolean::false_value().as_CFType()).as_deref(), Some("false"));
        let frac = value_text(&CFNumber::from(0.75f64).as_CFType());
        assert_eq!(frac.as_deref(), Some("0.75"));
        assert_eq!(value_text(&CFData::from_buffer(b"raw").as_CFType()), None);
    }

    #[test]
    fn rect_from_读取_axvalue_坐标尺寸与类型不匹配() {
        let pos = CGPoint::new(12.5, -30.0);
        let size = CGSize::new(200.0, 88.0);
        let p = ax_value(sys::AX_VALUE_CGPOINT, (&raw const pos).cast());
        let s = ax_value(sys::AX_VALUE_CGSIZE, (&raw const size).cast());
        assert_eq!(rect_from(&p, &s), Some(Rect { x: 12.5, y: -30.0, w: 200.0, h: 88.0 }));

        // 类型互换或传非 AXValue 都返回 None
        assert_eq!(rect_from(&s, &p), None);
        assert_eq!(rect_from(&CFString::new("pos").as_CFType(), &s), None);
        assert_eq!(rect_from(&p, &CFNumber::from(3i32).as_CFType()), None);
    }

    #[test]
    fn is_ax_error_识别错误占位值() {
        let code: i32 = -25211;
        let err_val = ax_value(sys::AX_VALUE_AXERROR, (&raw const code).cast());
        assert!(is_ax_error(&err_val));
        assert!(!is_ax_error(&CFNumber::from(-25211i32).as_CFType()));
        assert!(!is_ax_error(&CFString::new("err").as_CFType()));
    }

    #[test]
    fn role_name_特殊映射与回退() {
        assert_eq!(role_name("AXTextField", "AXSearchField", ""), "search field");
        assert_eq!(role_name("AXTextField", "AXSecureTextField", ""), "secure text field");
        assert_eq!(role_name("AXCheckBox", "AXSwitch", ""), "switch");
        assert_eq!(role_name("AXCheckBox", "AXToggle", ""), "switch");
        assert_eq!(role_name("AXRadioButton", "", "AXTabGroup"), "tab");
        assert_eq!(role_name("AXRadioButton", "", "AXGroup"), "radio button");
        assert_eq!(role_name("AXButton", "AXCloseButton", ""), "close button");
        assert_eq!(role_name("AXButton", "AXUnknownSubrole", ""), "button");
        assert_eq!(role_name("AXStaticText", "", ""), "text");
        assert_eq!(role_name("AXScrollArea", "", ""), "scroll area");
        assert_eq!(role_name("AXCustomThing", "", ""), "customthing");
        assert_eq!(role_name("AX", "", ""), "");
        assert_eq!(role_name("", "", ""), "");
    }

    #[test]
    fn should_print_过滤装饰零尺寸与重复文本() {
        let w = walker();
        assert!(!w.should_print(&info(""), ""));
        assert!(!w.should_print(&info("AXScrollBar"), ""));
        assert!(!w.should_print(&info("AXHandle"), ""));

        let mut tiny = info("AXButton");
        tiny.zero_size = true;
        assert!(!w.should_print(&tiny, ""));
        let mut tiny_menu = info("AXMenuItem");
        tiny_menu.zero_size = true;
        assert!(w.should_print(&tiny_menu, ""));
        assert!(w.should_print(&info("AXWindow"), ""));

        let mut txt = info("AXStaticText");
        txt.label = "Hello".into();
        assert!(w.should_print(&txt, ""));
        assert!(!w.should_print(&txt, "Hello"));
        txt.label = "   ".into();
        assert!(!w.should_print(&txt, ""));
        // 有非空 value 时优先看 value
        txt.label = "Label".into();
        txt.value = Some("Value".into());
        assert!(w.should_print(&txt, "Label"));

        let mut group = info("AXGroup");
        assert!(!w.should_print(&group, ""));
        group.label = "工具栏".into();
        assert!(w.should_print(&group, ""));

        let mut img = info("AXImage");
        img.label = "图标".into();
        assert!(w.should_print(&img, ""));
        assert!(!w.should_print(&img, "图标"));
    }

    #[test]
    fn should_descend_密码框菜单折叠与跳过项() {
        let w = walker();
        assert!(w.should_descend(&info("AXGroup")));
        assert!(!w.should_descend(&info("AXSplitter")));
        assert!(!w.should_descend(&info("AXMenuBarItem")));
        assert!(!w.should_descend(&info("AXMenuItem")));

        let mut open_menu = info("AXMenuItem");
        open_menu.selected = true;
        assert!(w.should_descend(&open_menu));

        let mut secure = info("AXTextField");
        secure.subrole = "AXSecureTextField".into();
        assert!(!w.should_descend(&secure));
    }

    #[test]
    fn describe_格式标签值与状态标志() {
        let mut i = info("AXButton");
        i.label = "Save".into();
        assert_eq!(describe(3, &i, ""), "[3] button \"Save\"");

        let mut cb = info("AXCheckBox");
        cb.value = Some("1".into());
        assert_eq!(describe(1, &cb, ""), "[1] checkbox (checked)");
        cb.value = Some("0".into());
        assert_eq!(describe(2, &cb, ""), "[2] checkbox (unchecked)");
        cb.value = Some("2".into());
        assert_eq!(describe(3, &cb, ""), "[3] checkbox (mixed)");

        // value 与 label 相同或为空时不重复输出
        let mut dup = info("AXTextField");
        dup.label = "abc".into();
        dup.value = Some("abc".into());
        assert_eq!(describe(4, &dup, ""), "[4] text field \"abc\"");

        let mut flags = info("AXSwitch");
        flags.label = "开关".into();
        flags.enabled = false;
        flags.focused = true;
        flags.selected = true;
        flags.expanded = Some(false);
        assert_eq!(describe(5, &flags, ""), "[5] switch \"开关\" (disabled, focused, selected, collapsed)");
        flags.expanded = Some(true);
        assert_eq!(describe(6, &flags, ""), "[6] switch \"开关\" (disabled, focused, selected, expanded)");

        let mut long_label = info("AXButton");
        long_label.label = "a".repeat(90);
        let line = describe(7, &long_label, "");
        assert!(line.contains(&format!("\"{}…\"", "a".repeat(80))));
        let mut long_val = info("AXTextArea");
        long_val.value = Some("b".repeat(120));
        let vline = describe(8, &long_val, "");
        assert!(vline.contains(&format!("value=\"{}…\"", "b".repeat(100))));
    }
}
