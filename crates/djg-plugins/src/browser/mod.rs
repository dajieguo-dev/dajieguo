//! 内置浏览器的后端抽象与注册表。
//!
//! 引擎和工具层（`djg-plugins`）不直接依赖 GPUI 或 `wry`：桌面应用启动时把自己的
//! `BrowserBackend` 挂到 `BrowserHost` 上；命令行 `djg` 没有窗口，未挂载时调用会给出明确提示。

pub mod snapshot_js;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::RwLock;
use serde_json::Value;

/// 发往内置浏览器的一条操作指令。
#[derive(Clone, Debug)]
pub struct BrowserCommand {
    pub action: String,
    pub args: Value,
    /// 当前会话是否允许接收图片（模型不支持识图时为 `false`，截图自动退回 DOM 快照）。
    pub want_image: bool,
}

/// 浏览器截图（原始图像字节，交给现有 `ToolImageData` / `ImageRef` 管线保存与回传）。
#[derive(Clone, Debug)]
pub struct BrowserImage {
    pub media_type: String,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// 浏览器操作结果。
#[derive(Clone, Debug)]
pub struct BrowserReply {
    pub text: String,
    pub image: Option<BrowserImage>,
}

impl BrowserReply {
    pub fn text(text: impl Into<String>) -> Self {
        Self { text: text.into(), image: None }
    }

    pub fn with_image(text: impl Into<String>, image: BrowserImage) -> Self {
        Self { text: text.into(), image: Some(image) }
    }
}

/// 由桌面端（`djg-app`）实现的内置浏览器执行后端。
#[async_trait]
pub trait BrowserBackend: Send + Sync {
    async fn run(&self, cmd: BrowserCommand) -> Result<BrowserReply, String>;
}

/// 全局浏览器宿主句柄：保存持久化数据目录与当前挂载的后端。
pub struct BrowserHost {
    data_dir: PathBuf,
    backend: RwLock<Option<Arc<dyn BrowserBackend>>>,
}

impl BrowserHost {
    pub fn new(data_dir: PathBuf) -> Self {
        Self { data_dir, backend: RwLock::new(None) }
    }

    /// 浏览器 Cookie / localStorage / 缓存所在的持久化目录。
    pub fn data_dir(&self) -> &PathBuf {
        &self.data_dir
    }

    /// 桌面端启动窗口系统后挂载后端。
    pub fn attach(&self, backend: Arc<dyn BrowserBackend>) {
        *self.backend.write() = Some(backend);
    }

    /// 卸载后端。
    pub fn detach(&self) {
        *self.backend.write() = None;
    }

    /// 当前是否已挂载可用的桌面内置浏览器后端。
    pub fn is_attached(&self) -> bool {
        self.backend.read().is_some()
    }

    /// 执行一条浏览器指令。
    pub async fn run(&self, cmd: BrowserCommand) -> Result<BrowserReply, String> {
        let backend = self
            .backend
            .read()
            .clone()
            .ok_or_else(|| ::djg_l10n::t!("内置浏览器当前不可用（仅在桌面端窗口可用）。").to_string())?;
        backend.run(cmd).await
    }
}

/// 校验浏览器注入脚本返回的结构化结果：
/// 若 `click` / `type` / `select` / `scroll` / `press_key` / `snapshot` 等动作返回 `{"ok": false, ...}`
/// 或明确 `error` 字段，统一判为失败并返回可读错误信息，避免外层误包装成成功继续执行后续批处理。
pub fn check_action_payload(action: &str, raw: &str) -> Result<(), String> {
    let is_structured = matches!(
        action,
        "click" | "type" | "select" | "scroll" | "press_key" | "console_logs" | "snapshot" | "screenshot"
    );
    if !is_structured {
        return Ok(());
    }
    let trimmed = raw.trim();
    if trimmed == "{}" && matches!(action, "click" | "type" | "select" | "scroll" | "press_key") {
        return Err("Browser helper script not initialized in page.".to_string());
    }
    let parsed = serde_json::from_str::<Value>(trimmed).ok().and_then(|v| match v {
        Value::String(inner) => serde_json::from_str::<Value>(inner.trim()).ok(),
        other => Some(other),
    });
    let Some(obj) = parsed.as_ref().and_then(Value::as_object) else {
        return Ok(());
    };
    if obj.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg = obj
            .get("error")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| trimmed.to_string());
        return Err(msg);
    }
    if matches!(action, "snapshot" | "screenshot")
        && let Some(err) = obj.get("error").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
    {
        return Err(err.to_string());
    }
    Ok(())
}

/// 校验并规范化 Agent 或地址栏传入的 URL。
///
/// 仅允许 `http://` 与 `https://`；若省略协议且看起来是 `localhost` / `127.0.0.1` / 域名，
/// 自动补全 `http://`（本地地址）或 `https://`。拦截 `javascript:`、`file:`、`data:` 等危险协议。
pub fn normalize_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(::djg_l10n::t!("网址不能为空。").to_string());
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some((scheme, _)) = lower.split_once(':') {
        // 如果包含 `://` 或是已知危险协议（`javascript:` / `data:` / `vbscript:` / `file:`）
        if lower.contains("://") || matches!(scheme, "javascript" | "data" | "vbscript" | "file" | "blob" | "about") {
            if scheme == "http" || scheme == "https" {
                return Ok(trimmed.to_string());
            }
            return Err(::djg_l10n::t!("不支持的协议 `{scheme}:`，仅允许 http:// 和 https://。"; scheme: scheme));
        }
    }
    let host_part = trimmed.split('/').next().unwrap_or(trimmed);
    let host_only = host_part.split(':').next().unwrap_or(host_part).to_ascii_lowercase();
    let is_local =
        host_only == "localhost" || host_only == "127.0.0.1" || host_only == "[::1]" || host_only.ends_with(".local");
    let scheme = if is_local { "http" } else { "https" };
    Ok(format!("{scheme}://{trimmed}"))
}

#[cfg(test)]
mod tests {
    use super::normalize_url;

    #[test]
    fn normalizes_http_and_local_urls() {
        assert_eq!(normalize_url("https://example.com").unwrap(), "https://example.com");
        assert_eq!(normalize_url("http://localhost:3000/app").unwrap(), "http://localhost:3000/app");
        assert_eq!(normalize_url("localhost:5173").unwrap(), "http://localhost:5173");
        assert_eq!(normalize_url("127.0.0.1:8080/api").unwrap(), "http://127.0.0.1:8080/api");
        assert_eq!(normalize_url("example.com/docs").unwrap(), "https://example.com/docs");
    }

    #[test]
    fn rejects_dangerous_schemes() {
        assert!(normalize_url("javascript:alert(1)").is_err());
        assert!(normalize_url("file:///etc/passwd").is_err());
        assert!(normalize_url("data:text/html,<h1>x</h1>").is_err());
        assert!(normalize_url("   ").is_err());
    }
}
