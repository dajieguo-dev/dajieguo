//! 只截当前 WebView 的可视区，避免请求系统录屏权限或截入相邻窗口。
use djg_plugins::browser::BrowserImage;
use tokio::sync::oneshot;
use wry::WebView;

type Sender = oneshot::Sender<Result<Vec<u8>, String>>;

pub fn encode(data: Vec<u8>) -> Result<BrowserImage, String> {
    let image = image::load_from_memory_with_format(&data, image::ImageFormat::Png).map_err(|e| e.to_string())?;
    let image = if image.width().max(image.height()) > 1568 { image.thumbnail(1568, 1568) } else { image };
    let mut bytes = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90)
        .encode_image(&image.to_rgb8())
        .map_err(|e| e.to_string())?;
    Ok(BrowserImage { media_type: "image/jpeg".into(), bytes, width: image.width(), height: image.height() })
}

#[cfg(target_os = "macos")]
pub fn start(wv: &WebView, tx: Sender) -> Result<(), String> {
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
    use objc2_foundation::{NSDictionary, NSError};
    use wry::WebViewExtMacOS;

    let tx = std::cell::RefCell::new(Some(tx));
    let callback = block2::RcBlock::new(move |img: *mut NSImage, error: *mut NSError| {
        let Some(tx) = tx.borrow_mut().take() else { return };
        // SAFETY: WebKit 在主线程回调期间持有图像及错误对象，空字典不含不匹配的属性。
        let result = unsafe {
            img.as_ref()
                .and_then(|i| i.TIFFRepresentation())
                .and_then(|data| NSBitmapImageRep::imageRepWithData(&data))
                .and_then(|rep| {
                    rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
                })
                .map(|data| data.to_vec())
                .ok_or_else(|| {
                    error
                        .as_ref()
                        .map(|e| e.localizedDescription().to_string())
                        .unwrap_or_else(|| "WKWebView snapshot failed".into())
                })
        };
        let _ = tx.send(result);
    });
    // SAFETY: 主线程调用，使用默认可视区，WebKit 复制并持有回调。
    unsafe { wv.webview().takeSnapshotWithConfiguration_completionHandler(None, &callback) };
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn start(wv: &WebView, tx: Sender) -> Result<(), String> {
    use webkit2gtk::{SnapshotOptions, SnapshotRegion, WebViewExt};
    use wry::WebViewExtUnix;
    wv.webview().snapshot(
        SnapshotRegion::Visible,
        SnapshotOptions::NONE,
        None::<&webkit2gtk::gio::Cancellable>,
        move |result| {
            let result = result.map_err(|e| e.to_string()).and_then(|surface| {
                let mut bytes = Vec::new();
                surface.write_to_png(&mut bytes).map_err(|e| e.to_string())?;
                Ok(bytes)
            });
            let _ = tx.send(result);
        },
    );
    Ok(())
}

#[cfg(windows)]
pub fn start(wv: &WebView, tx: Sender) -> Result<(), String> {
    use webview2_com::{
        CapturePreviewCompletedHandler, Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
    };
    use windows::Win32::{
        System::Com::{STREAM_SEEK_END, STREAM_SEEK_SET},
        UI::Shell::SHCreateMemStream,
    };
    use wry::WebViewExtWindows;
    // SAFETY: 在创建 WebView2 的 UI 线程使用空内存流，回调持有独立的 COM 引用。
    let stream = unsafe { SHCreateMemStream(None) }.ok_or("SHCreateMemStream failed")?;
    let input = stream.clone();
    let handler = CapturePreviewCompletedHandler::create(Box::new(move |status| {
        let result = status.and_then(|_| {
            let mut size = 0;
            // SAFETY: 仅在写入完成后使用流，读取长度与已分配的缓冲区一致。
            unsafe {
                input.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
                input.Seek(0, STREAM_SEEK_SET, None)?;
                if size > 64 * 1024 * 1024 {
                    return Err(windows::core::Error::from(windows::Win32::Foundation::E_OUTOFMEMORY));
                }
                let mut bytes = vec![0; size as usize];
                let mut read = 0;
                input.Read(bytes.as_mut_ptr().cast(), size as u32, Some(&mut read)).ok()?;
                bytes.truncate(read as usize);
                Ok(bytes)
            }
        });
        let _ = tx.send(result.map_err(|e| e.to_string()));
        Ok(())
    }));
    // SAFETY: WebView2 持有流和完成处理器直到异步调用结束。
    unsafe { wv.webview().CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG, &stream, &handler) }
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn 网页截图限宽并保留比例() {
        let mut buf = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(2000, 500).write_to(&mut buf, image::ImageFormat::Png).unwrap();
        let img = super::encode(buf.into_inner()).unwrap();
        assert_eq!((img.width, img.height), (1568, 392));
        assert!(image::load_from_memory(&img.bytes).is_ok());
        assert!(super::encode(vec![]).is_err());
    }
}
