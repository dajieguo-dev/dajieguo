//! 浏览器下载只接受当前标签的一次性授权，目标固定到系统下载目录，不自动打开。
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use super::ViewEvent;

#[derive(Clone, Default)]
pub(super) struct Downloads(Rc<RefCell<State>>);

#[derive(Default)]
struct State {
    armed: Option<Instant>,
    pending: Option<(String, PathBuf)>,
    message: String,
}

fn destination(folder: &Path, suggested: &Path) -> Option<PathBuf> {
    let name = suggested.file_name()?.to_str()?;
    if !folder.is_absolute()
        || suggested.components().any(|c| matches!(c, std::path::Component::Prefix(_)))
        || name.starts_with('.')
        || name.contains(['/', '\\', ':'])
        || name.chars().any(char::is_control)
    {
        return None;
    }
    let path = folder.join(name);
    // 同名文件或符号链接一律不覆盖。
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(path),
        _ => None,
    }
}

impl Downloads {
    pub(super) fn arm(&self) {
        let mut state = self.0.borrow_mut();
        if state.pending.is_none() {
            state.armed = if state.armed.is_some_and(|t| t > Instant::now()) {
                None
            } else {
                Some(Instant::now() + Duration::from_secs(60))
            };
            state.message.clear();
        }
    }
    pub(super) fn revoke(&self) {
        self.0.borrow_mut().armed = None;
    }
    pub(super) fn status(&self) -> String {
        let state = self.0.borrow();
        if let Some(until) = state.armed {
            if until > Instant::now() {
                return ::djg_l10n::t!("已允许本页在一分钟内下载一次，再点可取消。").into();
            }
            return ::djg_l10n::t!("下载授权已过期。").into();
        }
        state.message.clone()
    }

    fn begin(&self, url: String, path: &mut PathBuf, allowed: bool) -> bool {
        let mut state = self.0.borrow_mut();
        if state.pending.is_some() {
            return false;
        }
        if !state.armed.take().is_some_and(|t| t > Instant::now()) || !allowed {
            state.message = ::djg_l10n::t!("下载已阻止。请检查网址规则，点击工具栏下载图标授权后重试。").into();
            return false;
        }
        let Some(target) = dirs::download_dir().and_then(|dir| destination(&dir, path)) else {
            state.message = ::djg_l10n::t!("无法使用下载目录或文件已存在，请检查后重试。").into();
            return false;
        };
        state.message = ::djg_l10n::t!("正在下载 {}", target.file_name().unwrap_or_default().to_string_lossy());
        state.pending = Some((url, target.clone()));
        *path = target;
        true
    }

    fn finish(&self, url: &str, success: bool) {
        let mut state = self.0.borrow_mut();
        if state.pending.as_ref().is_none_or(|(expected, _)| expected != url) {
            return;
        }
        let Some((_, path)) = state.pending.take() else { return };
        state.message = if success && path.is_file() {
            ::djg_l10n::t!("已下载到 {}", path.display())
        } else {
            ::djg_l10n::t!("下载未完成，请检查下载目录。").into()
        };
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn attach<'a>(
        &self,
        builder: wry::WebViewBuilder<'a>,
        events: async_channel::Sender<ViewEvent>,
        allowed: impl Fn(&str) -> bool + 'static,
    ) -> wry::WebViewBuilder<'a> {
        let start = self.clone();
        let end = self.clone();
        let finished = events.clone();
        builder
            .with_download_started_handler(move |url, path| {
                let valid = allowed(&url);
                let ok = start.begin(url, path, valid);
                let _ = events.try_send(ViewEvent::DownloadStarted);
                ok
            })
            .with_download_completed_handler(move |url, _, success| {
                end.finish(&url, success);
                let _ = finished.try_send(ViewEvent::DownloadFinished);
            })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn attach(
        &self,
        wv: &wry::WebView,
        events: async_channel::Sender<ViewEvent>,
        allowed: impl Fn(&str) -> bool + 'static,
    ) {
        use gtk::glib::prelude::ObjectExt;
        use webkit2gtk::gio::prelude::FileExt;
        use webkit2gtk::{DownloadExt, URIRequestExt, WebContextExt, WebViewExt};
        use wry::WebViewExtUnix;
        let view = wv.webview();
        let Some(context) = view.context() else { return };
        // WebKitGTK 的下载信号属于共享上下文，需要按发起视图过滤并在视图销毁时解除。
        let owner = view.downgrade();
        let downloads = self.clone();
        let allowed = Rc::new(allowed);
        let signal = context.connect_download_started(move |_, download| {
            let Some(view) = owner.upgrade() else { return };
            if download.web_view().as_ref() != Some(&view) {
                return;
            }
            let Some(uri) = download.request().and_then(|r| r.uri()) else {
                download.cancel();
                return;
            };
            let src = uri.to_string();
            let dest = downloads.clone();
            let cb = events.clone();
            let allowed = allowed.clone();
            download.connect_decide_destination(move |dl, name| {
                let mut path = PathBuf::from(name);
                if dest.begin(src.clone(), &mut path, allowed(&src)) {
                    dl.set_destination(&webkit2gtk::gio::File::for_path(path).uri());
                } else {
                    dl.cancel();
                }
                let _ = cb.try_send(ViewEvent::DownloadStarted);
                true
            });
            let failure = Rc::new(std::cell::Cell::new(false));
            let failed = failure.clone();
            download.connect_failed(move |_, _| failed.set(true));
            let done = downloads.clone();
            let cb = events.clone();
            download.connect_finished(move |_| {
                done.finish(&uri, !failure.get());
                let _ = cb.try_send(ViewEvent::DownloadFinished);
            });
        });
        let signal = RefCell::new(Some(signal));
        gtk::prelude::WidgetExt::connect_destroy(&view, move |_| {
            if let Some(id) = signal.borrow_mut().take() {
                context.disconnect(id);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn 只允许下载目录内的新文件() {
        let dir = std::env::temp_dir();
        let name = format!("djg-{}.pdf", uuid::Uuid::new_v4());
        assert_eq!(destination(&dir, Path::new("../x").join(&name).as_path()), Some(dir.join(name)));
        assert!(destination(&dir, Path::new(".env")).is_none());
        assert!(destination(&dir, Path::new("a:b")).is_none());
        let exe = std::env::current_exe().unwrap();
        assert!(destination(exe.parent().unwrap(), &exe).is_none());
    }
    #[test]
    fn 未授权和过期都不开始下载() {
        let d = Downloads::default();
        let mut path = PathBuf::from("file.pdf");
        assert!(!d.begin(String::new(), &mut path, true));
        d.0.borrow_mut().armed = Some(Instant::now());
        assert!(!d.begin(String::new(), &mut path, true));
        d.arm();
        assert!(!d.begin(String::new(), &mut path, false));
        assert!(d.0.borrow().armed.is_none());
        d.arm();
        d.revoke();
        assert!(!d.begin(String::new(), &mut path, true));
    }
}
