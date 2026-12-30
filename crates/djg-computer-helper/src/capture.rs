//! 截屏：macOS 14+ 用 ScreenCaptureKit，更老的系统退回 CoreGraphics 的老接口；
//! 统一缩放到模型看得清、又不太占上下文的尺寸，再编码成 JPEG。

use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::Duration;

use block2::RcBlock;
use core_foundation::base::{CFType, TCFType};
use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
use core_foundation::number::CFNumber;
use core_foundation::string::CFString;
use core_graphics::window::{
    copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly,
    kCGWindowOwnerPID,
};
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2::runtime::AnyClass;
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
#[allow(deprecated)]
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGDisplayCreateImage, CGDisplayCreateImageForRect, CGImage,
    CGImageAlphaInfo, CGInterpolationQuality,
};
use objc2_foundation::{NSArray, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCDisplay, SCScreenshotManager, SCShareableContent, SCStreamConfiguration, SCWindow,
};

use crate::display::{Display, Rect};

/// `SCStreamErrorUserDeclined`：没有屏幕录制授权。
const SC_ERROR_USER_DECLINED: isize = -3801;
const WAIT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub enum CaptureError {
    /// 没有「屏幕录制」授权。
    Permission,
    Failed(String),
}

impl CaptureError {
    fn failed(msg: impl Into<String>) -> Self {
        Self::Failed(msg.into())
    }
}

/// 解码后的画面：RGB，每像素 3 字节。
pub struct Frame {
    pub rgb: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// 给定逻辑大小（点），算出发给模型的图片尺寸：长边不超过 1568、总像素不超过约 115 万
/// （更大的图模型会自己再缩，坐标反而对不上），也不超过 `max_scale` 倍（原生像素）。
pub fn fit_size(w: f64, h: f64, max_scale: f64) -> (u32, u32) {
    const MAX_EDGE: f64 = 1568.0;
    const MAX_PIXELS: f64 = 1_150_000.0;
    let w = w.max(1.0);
    let h = h.max(1.0);
    let s = (MAX_EDGE / w.max(h)).min((MAX_PIXELS / (w * h)).sqrt()).min(max_scale.max(1.0));
    (((w * s).round() as u32).max(1), ((h * s).round() as u32).max(1))
}

/// 截一块显示器区域（`region` 用点，相对该显示器左上角；`None` 是整屏），输出 `out_w × out_h` 像素。
pub fn capture(display: &Display, region: Option<Rect>, out_w: u32, out_h: u32) -> Result<Frame, CaptureError> {
    let image = if AnyClass::get(c"SCScreenshotManager").is_some() {
        match capture_sck(display.id, region, out_w, out_h) {
            Ok(img) => img,
            Err(CaptureError::Permission) => return Err(CaptureError::Permission),
            Err(CaptureError::Failed(why)) => {
                crate::log(&format!("ScreenCaptureKit 截屏失败（{why}），改用 CoreGraphics"));
                // CoreGraphics 的老接口没法排除窗口：屏幕上有密码管理器窗口就拒绝（失败即关闭）
                ensure_no_private_windows()?;
                capture_cg(display.id, region).map_err(|_| CaptureError::Failed(why))?
            }
        }
    } else {
        ensure_no_private_windows()?;
        capture_cg(display.id, region)?
    };
    to_frame(&image, out_w as usize, out_h as usize)
}

/// 屏幕上有密码管理器一类的窗口时返回错误；查不到窗口列表也按有处理（失败即关闭）。
fn ensure_no_private_windows() -> Result<(), CaptureError> {
    let unknown = || CaptureError::failed(::djg_l10n::t!("无法确认屏幕上没有密码管理器窗口，为保护隐私不截屏"));
    let windows =
        copy_window_info(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID)
            .ok_or_else(unknown)?;
    // SAFETY: 这个键是系统导出的常量字符串。
    let pid_key = unsafe { CFString::wrap_under_get_rule(kCGWindowOwnerPID) };
    for item in windows.iter() {
        // SAFETY: 数组里装的都是窗口信息字典；get 规则会自己再加一次引用。
        let info: CFDictionary<CFString, CFType> =
            unsafe { CFDictionary::wrap_under_get_rule(*item as CFDictionaryRef) };
        let Some(pid) = info.find(&pid_key).and_then(|v| v.downcast::<CFNumber>()).and_then(|n| n.to_i32()) else {
            continue;
        };
        let bid = crate::apps::on_main_sync(move || {
            NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                .and_then(|app| app.bundleIdentifier())
                .map(|b| b.to_string())
        });
        if let Some(bid) = bid
            && crate::actions::PRIVATE_APPS.iter().any(|p| p.eq_ignore_ascii_case(&bid))
        {
            return Err(CaptureError::failed(::djg_l10n::t!("屏幕上有「{}」的窗口，为保护隐私不截屏", bid)));
        }
    }
    Ok(())
}

fn error_of(error: *mut NSError) -> (isize, String) {
    // SAFETY: 系统回调给出的 NSError 指针，要么为空要么有效。
    match unsafe { Retained::retain(error) } {
        Some(e) => (e.code(), e.localizedDescription().to_string()),
        None => (0, ::djg_l10n::t!("未知错误").to_string()),
    }
}

fn to_capture_error((code, message): (isize, String)) -> CaptureError {
    if code == SC_ERROR_USER_DECLINED || message.contains("TCC") {
        CaptureError::Permission
    } else {
        CaptureError::Failed(message)
    }
}

fn shareable_content() -> Result<Retained<SCShareableContent>, CaptureError> {
    let (tx, rx) = mpsc::channel::<Result<Retained<SCShareableContent>, (isize, String)>>();
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        // SAFETY: 同上，回调给出的对象指针要么为空要么有效。
        let r = match unsafe { Retained::retain(content) } {
            Some(c) => Ok(c),
            None => Err(error_of(error)),
        };
        let _ = tx.send(r);
    });
    // SAFETY: block 在调用期间存活，回调在系统队列上执行并通过 channel 回到本线程。
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&block) };
    match rx.recv_timeout(WAIT) {
        Ok(Ok(c)) => Ok(c),
        Ok(Err(e)) => Err(to_capture_error(e)),
        Err(_) => Err(CaptureError::failed(::djg_l10n::t!("获取屏幕列表超时"))),
    }
}

fn capture_sck(
    display_id: u32,
    region: Option<Rect>,
    out_w: u32,
    out_h: u32,
) -> Result<CFRetained<CGImage>, CaptureError> {
    let content = shareable_content()?;
    // SAFETY: 只读属性。
    let displays: Retained<NSArray<SCDisplay>> = unsafe { content.displays() };
    let target = displays
        .iter()
        // SAFETY: 只读属性。
        .find(|d| unsafe { d.displayID() } == display_id)
        .ok_or_else(|| CaptureError::failed(::djg_l10n::t!("找不到要截取的显示器")))?;
    // 即使密码管理器窗口不在最前，也从截屏里把它屏蔽掉，不拍进上下文。
    // SAFETY: 只读遍历系统窗口列表与所属应用的 bundle id。
    let excluded: Retained<NSArray<SCWindow>> = unsafe {
        let windows: Retained<NSArray<SCWindow>> = content.windows();
        let list: Vec<Retained<SCWindow>> = windows
            .iter()
            .filter(|w| {
                w.owningApplication().is_some_and(|app| {
                    let bid = app.bundleIdentifier().to_string();
                    crate::actions::PRIVATE_APPS.iter().any(|p| p.eq_ignore_ascii_case(&bid))
                })
            })
            .collect();
        let refs: Vec<&SCWindow> = list.iter().map(|w| &**w).collect();
        NSArray::from_slice(&refs)
    };
    // SAFETY: filter/config 是新建的对象，参数类型与系统接口一致。
    let (filter, config) = unsafe {
        let filter = SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &target, &excluded);
        let config = SCStreamConfiguration::new();
        config.setWidth(out_w as usize);
        config.setHeight(out_h as usize);
        config.setShowsCursor(true);
        if let Some(r) = region {
            config.setSourceRect(CGRect::new(CGPoint::new(r.x, r.y), CGSize::new(r.w, r.h)));
        }
        (filter, config)
    };

    let (tx, rx) = mpsc::channel::<Result<CFRetained<CGImage>, (isize, String)>>();
    let block = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        // SAFETY: 回调给出的图片指针要么为空要么有效；回调不转让所有权，所以自己加一次引用。
        let r = match NonNull::new(image) {
            Some(p) => Ok(unsafe { CFRetained::retain(p) }),
            None => Err(error_of(error)),
        };
        let _ = tx.send(r);
    });
    // SAFETY: filter/config/block 都在调用期间存活。
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(&filter, &config, Some(&block))
    };
    match rx.recv_timeout(WAIT) {
        Ok(Ok(img)) => Ok(img),
        Ok(Err(e)) => Err(to_capture_error(e)),
        Err(_) => Err(CaptureError::failed(::djg_l10n::t!("截屏超时"))),
    }
}

#[allow(deprecated)]
fn capture_cg(display_id: u32, region: Option<Rect>) -> Result<CFRetained<CGImage>, CaptureError> {
    let image = match region {
        None => CGDisplayCreateImage(display_id),
        Some(r) => CGDisplayCreateImageForRect(display_id, CGRect::new(CGPoint::new(r.x, r.y), CGSize::new(r.w, r.h))),
    };
    // 没有授权时系统返回空；其余失败原因这个接口不会告诉我们
    image.ok_or(CaptureError::Permission)
}

/// 画进一块 RGBA 位图（顺便缩放到目标尺寸），再压成 RGB。
fn to_frame(image: &CGImage, w: usize, h: usize) -> Result<Frame, CaptureError> {
    let space =
        CGColorSpace::new_device_rgb().ok_or_else(|| CaptureError::failed(::djg_l10n::t!("无法创建色彩空间")))?;
    let mut rgba = vec![0u8; w * h * 4];
    // SAFETY: 缓冲区足够大（w*h*4），在 ctx 使用期间一直存活。
    let ctx = unsafe {
        CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            w,
            h,
            8,
            w * 4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }
    .ok_or_else(|| CaptureError::failed(::djg_l10n::t!("无法创建位图")))?;
    CGContext::set_interpolation_quality(Some(&ctx), CGInterpolationQuality::High);
    CGContext::draw_image(
        Some(&ctx),
        CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64)),
        Some(image),
    );
    drop(ctx);
    let mut rgb = Vec::with_capacity(w * h * 3);
    for px in rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    Ok(Frame { rgb, width: w as u32, height: h as u32 })
}

pub fn jpeg(frame: &Frame, quality: u8) -> Result<Vec<u8>, String> {
    // image 的 JpegEncoder 遇到长度不符的缓冲会直接 panic，这里先校验宽高与字节数再编码
    let expected = u128::from(frame.width) * u128::from(frame.height) * 3;
    if frame.width == 0 || frame.height == 0 || expected != frame.rgb.len() as u128 {
        let detail = format!(
            "expected {expected} bytes for {}x{} image, got {} bytes",
            frame.width,
            frame.height,
            frame.rgb.len()
        );
        return Err(::djg_l10n::t!("编码截图失败：{e}"; e: detail));
    }
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode(&frame.rgb, frame.width, frame.height, image::ExtendedColorType::Rgb8)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_size_尺寸上限与最小倍率() {
        // 长边不超过 1568，同时受总像素约 115 万约束
        assert_eq!(fit_size(1000.0, 500.0, 2.0), (1517, 758));
        assert_eq!(fit_size(3000.0, 2000.0, 2.0), (1313, 876));
        assert_eq!(fit_size(10000.0, 10.0, 2.0), (1568, 2));
        // 小区域不会被放大超过 max_scale，max_scale 低于 1 时按 1 处理
        assert_eq!(fit_size(4.0, 4.0, 2.0), (8, 8));
        assert_eq!(fit_size(4.0, 4.0, 0.5), (4, 4));
        assert_eq!(fit_size(2000.0, 1000.0, 1.0), (1517, 758));
        // 退化输入兜底为至少 1×1
        assert_eq!(fit_size(0.0, 0.0, 2.0), (2, 2));
        assert_eq!(fit_size(-10.0, 5.0, 0.5), (1, 5));
    }

    #[test]
    fn fit_size_批量尺寸约束不变量() {
        for w in [1.0, 3.0, 50.0, 640.0, 1280.0, 1920.0, 3840.0, 7680.0] {
            for h in [1.0, 7.0, 33.0, 480.0, 1080.0, 2160.0, 4320.0] {
                for scale in [1.0, 1.5, 2.0] {
                    let (ow, oh) = fit_size(w, h, scale);
                    assert!(ow >= 1 && oh >= 1);
                    assert!(ow <= 1568 && oh <= 1568, "fit_size({w},{h},{scale}) -> ({ow},{oh})");
                    assert!((ow as f64) * (oh as f64) <= 1_150_000.0 * 1.01);
                    // 不超过原生像素（max_scale 倍）
                    assert!(ow <= (w * scale).round() as u32 && oh <= (h * scale).round() as u32);
                }
            }
        }
    }

    #[test]
    fn 截屏错误分类_权限与其他失败区分() {
        assert!(matches!(to_capture_error((-3801, "user declined".into())), CaptureError::Permission));
        assert!(matches!(to_capture_error((-1, "TCC denied".into())), CaptureError::Permission));
        assert!(matches!(to_capture_error((0, "contains TCC marker".into())), CaptureError::Permission));
        match to_capture_error((-3802, "timeout".into())) {
            CaptureError::Failed(msg) => assert_eq!(msg, "timeout"),
            CaptureError::Permission => panic!("普通失败不应归为权限错误"),
        }
    }

    #[test]
    fn jpeg_编码可解码且尺寸一致() {
        let (w, h) = (16u32, 12u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.extend_from_slice(&[(x * 15) as u8, (y * 20) as u8, 128]);
            }
        }
        let frame = Frame { rgb, width: w, height: h };
        let bytes = jpeg(&frame, 85).expect("编码 JPEG");
        assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg).expect("解码 JPEG");
        assert_eq!((decoded.width(), decoded.height()), (w, h));
        assert!(jpeg(&frame, 100).is_ok());
    }

    #[test]
    fn jpeg_像素缓冲长度不匹配时报错而非_panic() {
        let bad = Frame { rgb: vec![0u8; 10], width: 4, height: 4 };
        let err = jpeg(&bad, 80).expect_err("长度不符应返回 Err");
        assert!(err.contains("编码截图失败"), "{err}");
        // 零尺寸与超大尺寸乘法溢出都走 Err 分支
        assert!(jpeg(&Frame { rgb: Vec::new(), width: 0, height: 0 }, 80).is_err());
        assert!(jpeg(&Frame { rgb: vec![0; 12], width: u32::MAX, height: u32::MAX }, 80).is_err());
    }
}
