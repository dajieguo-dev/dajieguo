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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_contains_边界左闭右开() {
        let r = Rect { x: 10.0, y: 20.0, w: 100.0, h: 50.0 };
        assert!(r.contains(10.0, 20.0));
        assert!(r.contains(109.99, 69.99));
        assert!(!r.contains(9.999, 20.0));
        assert!(!r.contains(10.0, 19.999));
        assert!(!r.contains(110.0, 20.0));
        assert!(!r.contains(10.0, 70.0));
    }

    #[test]
    fn rect_contains_负坐标与零尺寸与非数() {
        let neg = Rect { x: -200.0, y: -100.0, w: 50.0, h: 40.0 };
        assert!(neg.contains(-200.0, -100.0));
        assert!(neg.contains(-150.001, -60.001));
        assert!(!neg.contains(-150.0, -60.0));

        let zero = Rect { x: 0.0, y: 0.0, w: 0.0, h: 10.0 };
        assert!(!zero.contains(0.0, 5.0));
        assert!(!Rect { x: 0.0, y: 0.0, w: 0.0, h: 0.0 }.contains(0.0, 0.0));

        let r = Rect { x: 0.0, y: 0.0, w: 10.0, h: 10.0 };
        assert!(!r.contains(f64::NAN, 1.0));
        assert!(!r.contains(1.0, f64::NAN));
    }

    #[test]
    fn 显示器列表主屏在前且坐标查询一致() {
        let all = all();
        assert!(!all.is_empty());
        assert!(all[0].main);
        assert!(all[0].scale >= 1.0);
        let main = main();
        assert_eq!(main.id, all[0].id);
        assert_eq!(main.bounds, all[0].bounds);
        assert!(containing(main.bounds.x, main.bounds.y).is_some());
        assert!(containing(main.bounds.x + main.bounds.w - 0.5, main.bounds.y + main.bounds.h - 0.5).is_some());
        // 远离所有屏幕的点不属于任何显示器
        assert!(containing(-1_000_000.0, -1_000_000.0).is_none());
    }
}
