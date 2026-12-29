//! 登录时自动启动：在 `~/Library/LaunchAgents` 里放一个启动项，登录后用 `open -g -b <Bundle ID>` 在后台把应用拉起来
//! （带 `--background`，不弹窗口），定时任务就不用先手动打开应用。

/// 启动应用时带上它：只在后台待命（有定时任务时），不弹窗口。
pub const BACKGROUND_FLAG: &str = "--background";

#[cfg(target_os = "macos")]
pub use mac::*;

#[cfg(target_os = "macos")]
mod mac {
    use super::BACKGROUND_FLAG;
    use std::path::PathBuf;

    const LABEL: &str = "com.xwzy.dajieguo.login";
    /// 认 Bundle ID 而不是路径：应用改名（Dajieguo.app → 大结果.app）、被用户挪了位置，启动项都不会失效。
    const BUNDLE_ID: &str = "com.xwzy.dajieguo";

    fn plist_path() -> Option<PathBuf> {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
    }

    /// 当前运行的 `.app` 包；不是从安装包启动的（开发版）没有。
    pub fn app_bundle() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(PathBuf::from)
    }

    pub fn is_enabled() -> bool {
        plist_path().is_some_and(|p| p.exists())
    }

    /// 启动时调一次：改名之前的启动项写的是应用的路径（…/Dajieguo.app），那个路径已经不在了，就按新的写法重写一份。
    pub fn repair() {
        let Some(path) = plist_path() else { return };
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let stale = text.contains("<string>-a</string>")
            && !text.lines().any(|line| {
                let value = line.trim().trim_start_matches("<string>").trim_end_matches("</string>");
                value.ends_with(".app") && std::path::Path::new(value).exists()
            });
        if stale && let Err(e) = set_enabled(true) {
            log::warn!("更新登录启动项失败：{e}");
        }
    }

    pub fn set_enabled(on: bool) -> Result<(), String> {
        let path = plist_path().ok_or_else(|| ::djg_l10n::t!("找不到用户目录").to_string())?;
        if !on {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(::djg_l10n::t!("无法移除启动项：{e}"; e: e)),
            };
        }
        app_bundle().ok_or_else(|| ::djg_l10n::t!("只有从安装包启动的应用才能设为登录时启动").to_string())?;
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
    <!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
    <plist version="1.0">
    <dict>
      <key>Label</key>
      <string>{LABEL}</string>
      <key>ProgramArguments</key>
      <array>
        <string>/usr/bin/open</string>
        <string>-g</string>
        <string>-b</string>
        <string>{BUNDLE_ID}</string>
        <string>--args</string>
        <string>{BACKGROUND_FLAG}</string>
      </array>
      <key>RunAtLoad</key>
      <true/>
    </dict>
    </plist>
    "#,
        );
        let dir = path.parent().ok_or_else(|| ::djg_l10n::t!("找不到启动项目录").to_string())?;
        let tmp = dir.join(format!(".{LABEL}.{}.plist.tmp", std::process::id()));
        let write = std::fs::create_dir_all(dir)
            .and_then(|_| std::fs::write(&tmp, plist))
            .and_then(|_| std::fs::rename(&tmp, &path));
        if let Err(e) = write {
            let _ = std::fs::remove_file(&tmp);
            return Err(::djg_l10n::t!("无法创建启动项：{e}"; e: e));
        }
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
pub fn app_bundle() -> Option<std::path::PathBuf> {
    None
}
#[cfg(not(target_os = "macos"))]
pub fn is_enabled() -> bool {
    false
}
#[cfg(not(target_os = "macos"))]
pub fn repair() {}
#[cfg(not(target_os = "macos"))]
pub fn set_enabled(_on: bool) -> Result<(), String> {
    Err(::djg_l10n::t!("只有从安装包启动的应用才能设为登录时启动").to_string())
}
