//! 官网上的几个固定地址：菜单、关于页和检查更新共用。

use std::path::PathBuf;

use crate::prelude::*;

pub const HELP: &str = "https://dajieguo.dev/help";

pub const SITE: &str = "https://dajieguo.dev";
/// 下载与更新信息。
pub const DOWNLOAD: &str = "https://dajieguo.dev/download";
pub const PRIVACY: &str = "https://dajieguo.dev/privacy";
/// 第三方开源组件的许可。
pub const LICENSES: &str = "https://dajieguo.dev/licenses";

/// 安装包里自带的许可清单：macOS 在 .app 的 `Contents/Resources/`，Windows 与 Linux 的便携包放在程序旁边，
/// Linux 装进 `/usr`、`/opt` 之后在 `../share/dajieguo/`。开发版没有它。
fn bundled_licenses() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [
        dir.parent()?.join("Resources/licenses.html"),
        dir.join("licenses.html"),
        dir.parent()?.join("share/dajieguo/licenses.html"),
    ]
    .into_iter()
    .find(|path| path.is_file())
}

/// 本地文件的 `file://` 地址：非 ASCII 与特殊字符按百分号编码，Windows 的盘符与反斜杠也换成 URL 的写法。
#[cfg(not(target_os = "macos"))]
fn file_url(path: &std::path::Path) -> String {
    let mut url = String::from("file://");
    let text = path.to_string_lossy().replace('\\', "/");
    if !text.starts_with('/') {
        url.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b':' | b'-' | b'_' | b'.' | b'~') {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    url
}

/// 打开第三方许可清单：安装包里自带一份，开发版没有它，就打开官网上的同一份。
pub fn open_licenses(cx: &App) {
    if let Some(path) = bundled_licenses() {
        #[cfg(target_os = "macos")]
        if std::process::Command::new("open").arg(&path).spawn().is_ok() {
            return;
        }
        #[cfg(not(target_os = "macos"))]
        {
            cx.open_url(&file_url(&path));
            return;
        }
    }
    cx.open_url(LICENSES);
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    use std::path::Path;

    use super::file_url;

    #[test]
    fn 本地路径换成_file_地址() {
        assert_eq!(file_url(Path::new("/opt/dajieguo/licenses.html")), "file:///opt/dajieguo/licenses.html");
        assert_eq!(
            file_url(Path::new(r"C:\Program Files\大结果\licenses.html")),
            "file:///C:/Program%20Files/%E5%A4%A7%E7%BB%93%E6%9E%9C/licenses.html"
        );
    }
}

#[cfg(test)]
mod links_extra_tests {
    use std::collections::HashSet;

    use super::{DOWNLOAD, HELP, LICENSES, PRIVACY, SITE, bundled_licenses};

    #[test]
    fn fixed_site_urls_are_distinct_https_pages_under_the_same_origin() {
        let urls = [SITE, HELP, DOWNLOAD, PRIVACY, LICENSES];
        assert_eq!(urls.iter().collect::<HashSet<_>>().len(), urls.len());
        for url in urls {
            let path = url.strip_prefix("https://dajieguo.dev").expect("固定官网地址应使用 HTTPS 同源");
            assert!(path.is_empty() || path.starts_with('/'), "{url}");
            assert!(!path.contains(' ') && !path.contains('\\'), "{url}");
        }
    }

    #[test]
    fn bundled_license_probe_never_returns_non_files() {
        if let Some(path) = bundled_licenses() {
            assert!(path.is_file());
            assert_eq!(path.file_name().and_then(|s| s.to_str()), Some("licenses.html"));
        }
    }
}
