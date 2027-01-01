//! 内置浏览器的后端抽象与注册表。
//!
//! 引擎和工具层（`djg-plugins`）不直接依赖 GPUI 或 `wry`：桌面应用启动时把自己的
//! `BrowserBackend` 挂到 `BrowserHost` 上；命令行 `djg` 没有窗口，未挂载时调用会给出明确提示。

#[cfg(unix)]
pub(crate) mod external;
#[cfg(unix)]
pub mod identity;
pub(crate) mod session_data;
pub mod snapshot_js;

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use parking_lot::RwLock;
use serde_json::Value;

/// 发往内置浏览器的一条操作指令。
#[derive(Clone, Debug)]
pub struct BrowserCommand {
    pub session_id: String,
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

#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExternalTab {
    pub id: u64,
    pub manual: bool,
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub enum ExternalControl {
    Open,
    Handoff(u64),
    Resume(u64),
    End(u64),
}

/// 全局浏览器宿主句柄：保存持久化数据目录与当前挂载的后端。
pub struct BrowserHost {
    data_dir: PathBuf,
    backend: RwLock<Option<Arc<dyn BrowserBackend>>>,
    #[cfg(unix)]
    pub(crate) external: std::sync::OnceLock<Arc<external::External>>,
}

impl BrowserHost {
    pub fn new(data_dir: PathBuf) -> Self {
        Self {
            data_dir,
            backend: RwLock::new(None),
            #[cfg(unix)]
            external: Default::default(),
        }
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

    #[cfg(unix)]
    pub fn external_tab(&self, session: &str, backend: &str) -> Option<Option<ExternalTab>> {
        self.external.get()?.status(session, backend)
    }

    /// 用户在桌面面板上直接交还控制，作用范围只限所选实例和标签。
    #[cfg(unix)]
    pub async fn control_external(
        &self,
        session: String,
        backend: &str,
        control: ExternalControl,
    ) -> Result<(), String> {
        let external = self.external.get().ok_or_else(invalid_result)?;
        if !matches!(backend, "chrome" | "edge") {
            return Err(invalid_result());
        }
        let (action, id) = match control {
            ExternalControl::Open => {
                let opened = external
                    .run(
                        backend,
                        BrowserCommand {
                            session_id: session.clone(),
                            action: "open_tab".into(),
                            args: serde_json::json!({}),
                            want_image: false,
                        },
                    )
                    .await?;
                let value: Value = serde_json::from_str(&opened.text).map_err(|_| invalid_result())?;
                ("handoff", value["tab_id"].as_u64().ok_or_else(invalid_result)?)
            }

            ExternalControl::End(id) => return external.end(&session, backend, Some(id)).await,
            ExternalControl::Handoff(id) => ("handoff", id),
            ExternalControl::Resume(id) => ("resume", id),
        };
        external
            .run(
                backend,
                BrowserCommand {
                    session_id: session,
                    action: action.into(),
                    args: serde_json::json!({"tab_id":id}),
                    want_image: false,
                },
            )
            .await?;
        Ok(())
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
    let structured =
        matches!(action, "hover" | "click" | "type" | "select" | "scroll" | "press_key" | "console_logs" | "snapshot");
    if !structured {
        return Ok(());
    }
    let trimmed = raw.trim();
    let parsed = decode_result(trimmed)?;
    let obj = parsed.as_object().ok_or_else(invalid_result)?;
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
    if let Some(err) = obj.get("error").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        return Err(err.to_string());
    }
    if action == "snapshot" {
        if !obj.get("elements").is_some_and(Value::is_array) || !obj.get("url").is_some_and(Value::is_string) {
            return Err(invalid_result());
        }
    } else if obj.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(invalid_result());
    }
    Ok(())
}

fn invalid_result() -> String {
    ::djg_l10n::t!("浏览器没有返回有效结果，请先重新读取页面状态。").into()
}

pub fn decode_result(raw: &str) -> Result<Value, String> {
    let parsed: Value = serde_json::from_str(raw).map_err(|_| invalid_result())?;
    match parsed {
        Value::String(inner) => serde_json::from_str(&inner).map_err(|_| invalid_result()),
        Value::Object(_) => Ok(parsed),
        _ => Err(invalid_result()),
    }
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
    let invalid = || ::djg_l10n::t!("请输入有效的 HTTP 或 HTTPS 网址。").to_string();
    let first = trimmed.split(['/', '?', '#']).next().unwrap_or_default();
    let explicit = matches!(first.to_ascii_lowercase().as_str(), "http:" | "https:");
    if !explicit
        && !first.starts_with('[')
        && let Some((scheme, port)) = first.split_once(':')
        && (port.parse::<u16>().is_err()
            || matches!(
                scheme.to_ascii_lowercase().as_str(),
                "javascript" | "file" | "data" | "vbscript" | "blob" | "about"
            ))
    {
        return Err(invalid());
    }
    let mut url =
        if explicit { reqwest::Url::parse(trimmed) } else { reqwest::Url::parse(&format!("https://{trimmed}")) }
            .map_err(|_| invalid())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    let host = url.host_str().ok_or_else(invalid)?;
    if !explicit
        && (host == "localhost"
            || host == "[::1]"
            || host.starts_with("127.") && host.parse::<std::net::Ipv4Addr>().is_ok()
            || host.ends_with(".local"))
    {
        url = reqwest::Url::parse(&format!("http://{trimmed}")).map_err(|_| invalid())?;
    }
    let mut normalized = url.to_string();
    if url.path() == "/"
        && normalized.ends_with('/')
        && !trimmed.ends_with('/')
        && url.query().is_none()
        && url.fragment().is_none()
    {
        normalized.pop();
    }
    Ok(normalized)
}

pub(super) const SENSITIVE_PARAMETER_PARTS: &[&str] =
    &["token", "secret", "signature", "password", "api_key", "apikey", "api-key", "session", "credential"];
pub(super) const SENSITIVE_PARAMETER_NAMES: &[&str] = &["code", "auth", "key"];

/// 标签状态和错误信息不应把登录回调中的授权码、令牌等直接回传。
pub fn display_url(raw: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(raw) else { return String::new() };
    if url.scheme() != "http" && url.scheme() != "https" {
        return format!("{}:", url.scheme());
    }
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let pairs: Vec<_> = url.query_pairs().into_owned().collect();
    if !pairs.is_empty() {
        let mut out = url.query_pairs_mut();
        out.clear();
        for (name, value) in &pairs {
            let key = name.to_ascii_lowercase();
            let sensitive = SENSITIVE_PARAMETER_PARTS.iter().any(|s| key.contains(s))
                || SENSITIVE_PARAMETER_NAMES.contains(&key.as_str());
            out.append_pair(name, if sensitive { "REDACTED" } else { value });
        }
    }
    if url.fragment().is_some_and(|f| f.contains('=')) {
        url.set_fragment(None);
    }
    url.into()
}

/// 规则检查与实际加载使用同一个网址解析器，包括页面跳转和新窗口。
pub fn denied_host(raw: &str, deny: &[String]) -> Option<String> {
    let normalized = normalize_url(raw).ok()?;
    let host = crate::permission::host_of(&normalized)?;
    crate::permission::fetch_rule_matches(deny, &host).then_some(host)
}

#[cfg(test)]
mod tests {
    use super::normalize_url;

    #[test]
    fn 标签与错误信息隐藏敏感地址参数() {
        let raw = "https://example.test/cb?access_token=TEST1&code=TEST2&page=2#auth=TEST3";
        let out = super::display_url(raw);
        assert!(!out.contains("TEST") && out.contains("page=2"));
        assert_eq!(super::display_url("data:text/plain,test"), "data:");
    }

    #[test]
    fn 识别嵌套结果并拒绝空结果和异常响应() {
        for raw in ["", "null", "{}", "invalid", r#"{"ok":false}"#, r#"{"error":"changed"}"#] {
            assert!(super::check_action_payload("click", raw).is_err());
        }
        let wrapped = serde_json::to_string(r#"{"ok":true}"#).unwrap();
        assert!(super::check_action_payload("click", &wrapped).is_ok());
        assert!(super::check_action_payload("snapshot", &wrapped).is_err());
    }

    #[test]
    fn 地址解析与域名规则一致() {
        assert_eq!(normalize_url("[::1]:8080/docs").unwrap(), "http://[::1]:8080/docs");
        assert!(normalize_url("https://").is_err());
        assert!(normalize_url("https://user@example.test").is_err());
        assert_eq!(
            super::denied_host("EXAMPLE.test:456/docs", &["fetch:example.test".to_owned()]).as_deref(),
            Some("example.test")
        );
    }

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
