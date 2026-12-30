//! 检查有没有新版本：Windows 与 Linux 用（macOS 的更新由 Sparkle 负责）。
//!
//! 更新源（`releases/<系统>-<架构>.json`）由 GitHub Releases 发布，经 Cloudflare Worker
//! 保持在 `https://dajieguo.dev/releases` 对外转发。
//! 这里只负责取到它、和当前版本比一比；下载与安装由用户到下载页自己完成。

use std::time::Duration;

use serde::Deserialize;

/// 更新源所在的目录。
pub const FEED_BASE: &str = "https://dajieguo.dev/releases";

/// 官网上的最新版本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: String,
}

#[derive(Deserialize)]
struct Feed {
    version: String,
}

/// 当前平台在更新源里的名字：`windows-x64`、`linux-x64`、`linux-arm64`、`macos-arm64`、`macos-x64`。
pub fn platform() -> String {
    let os = match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    };
    let arch = if std::env::consts::ARCH == "aarch64" { "arm64" } else { "x64" };
    format!("{os}-{arch}")
}

/// 取官网上这个平台的最新版本。`proxy` 是设置里的代理地址，没有就按环境变量走。
pub async fn latest(platform: &str, proxy: Option<&str>) -> Result<Release, String> {
    crate::llm_http::ensure_tls_provider();
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .user_agent(format!("dajieguo/{}", env!("CARGO_PKG_VERSION")));
    if let Some(proxy) = proxy.map(str::trim).filter(|p| !p.is_empty()) {
        builder = builder.proxy(reqwest::Proxy::all(proxy).map_err(|e| e.to_string())?);
    }
    let client = builder.build().map_err(|e| e.to_string())?;
    let url = format!("{FEED_BASE}/{platform}.json");
    let request = client.get(&url).build().map_err(|e| e.to_string())?;
    let mut pending = crate::netlog::begin_reqwest(crate::netlog::NetworkSource::Update, "update_feed", &request);
    let response = match client.execute(request).await {
        Ok(resp) => resp,
        Err(e) => {
            if let Some(p) = pending.take() {
                p.finish_error(e.to_string());
            }
            return Err(e.to_string());
        }
    };
    let status = response.status();
    if let Some(p) = pending.as_mut() {
        p.set_response_meta(status.as_u16(), response.headers());
    }
    let bytes = match response.bytes().await {
        Ok(b) => b,
        Err(e) => {
            if let Some(p) = pending.take() {
                p.finish_error(e.to_string());
            }
            return Err(e.to_string());
        }
    };
    if !status.is_success() {
        let err = format!("HTTP {}", status.as_u16());
        if let Some(p) = pending.take() {
            p.finish_error_with_body(err.clone(), &bytes);
        }
        return Err(err);
    }
    if let Some(p) = pending.take() {
        p.finish_with_body(&bytes);
    }
    let feed: Feed = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if parse(&feed.version).is_none() {
        return Err(::djg_l10n::t!("更新源里的版本号不对：{version}"; version: feed.version));
    }
    Ok(Release { version: feed.version })
}

/// `candidate` 比 `current` 新吗。版本号是 `X.Y.Z`，后面可以跟预发布后缀（`-rc.1`）：同一个 X.Y.Z 下，正式版比预发布版新。
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse(candidate), parse(current)) {
        (Some((a, a_release)), Some((b, b_release))) => (a, a_release) > (b, b_release),
        _ => false,
    }
}

fn parse(version: &str) -> Option<([u64; 3], bool)> {
    let version = version.split('+').next()?;
    // 第二项表示是不是正式版（没有预发布后缀）：true 比 false 大
    let (numbers, release) = match version.split_once('-') {
        Some((numbers, _)) => (numbers, false),
        None => (version, true),
    };
    let mut parts = numbers.split('.').map(|part| part.parse::<u64>().ok());
    let triple = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some((triple, release))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 新版本比当前版本新() {
        assert!(is_newer("0.10.0", "0.9.1"));
        assert!(is_newer("0.9.2", "0.9.1"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.9.1", "0.9.1"));
        assert!(!is_newer("0.9.0", "0.9.1"));
        assert!(!is_newer("0.9.9", "0.10.0"));
    }

    #[test]
    fn 正式版比预发布版新() {
        assert!(is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer("1.0.0-rc.2", "1.0.0-rc.1"));
    }

    #[test]
    fn 看不懂的版本号一律不算新() {
        assert!(!is_newer("", "0.9.1"));
        assert!(!is_newer("1.0", "0.9.1"));
        assert!(!is_newer("1.0.0.1", "0.9.1"));
        assert!(!is_newer("x.y.z", "0.9.1"));
        assert!(!is_newer("1.0.0", "bad"));
    }

    #[test]
    fn 平台名由系统和架构组成() {
        let name = platform();
        assert!(["windows", "linux", "macos"].iter().any(|os| name.starts_with(os)));
        assert!(name.ends_with("-x64") || name.ends_with("-arm64"));
    }
}
