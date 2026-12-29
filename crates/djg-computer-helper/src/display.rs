//! 显示器：位置与大小一律用「点」（和鼠标事件同一套全局坐标，主显示器左上角是原点）。

use core_graphics::display::CGDisplay;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    pub fn contains(&self, px: f64, py: f64) -> bool {
        px >= self.x && px < self.x + self.w && py >= self.y && py < self.y + self.h
    }
}

#[derive(Clone, Debug)]
pub struct Display {
    pub id: u32,
    pub bounds: Rect,
    /// 每个点对应的物理像素数（Retina 为 2）。
    pub scale: f64,
    pub main: bool,
}

fn describe(id: u32) -> Display {
    let d = CGDisplay::new(id);
    let b = d.bounds();
    let scale = d
        .display_mode()
        .map(|m| if m.width() > 0 { m.pixel_width() as f64 / m.width() as f64 } else { 1.0 })
        .filter(|s| *s >= 1.0)
        .unwrap_or(1.0);
    Display {
        id,
        bounds: Rect { x: b.origin.x, y: b.origin.y, w: b.size.width, h: b.size.height },
        scale,
        main: d.is_main(),
    }
}

/// 所有在用的显示器，主显示器排第一。
pub fn all() -> Vec<Display> {
    let mut list: Vec<Display> = CGDisplay::active_displays().unwrap_or_default().into_iter().map(describe).collect();
    if list.is_empty() {
        list.push(describe(CGDisplay::main().id));
    }
    list.sort_by_key(|d| (!d.main, d.id));
    list
}

pub fn main() -> Display {
    all().into_iter().next().expect("at least one display")
}

/// 包含某个全局坐标点的显示器。
pub fn containing(px: f64, py: f64) -> Option<Display> {
    all().into_iter().find(|d| d.bounds.contains(px, py))
}
