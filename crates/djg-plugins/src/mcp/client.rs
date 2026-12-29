//! 一条到 MCP 服务的连接：握手（先试新版，不行再走旧版）、列工具、调工具。
//!
//! 大结果只做客户端该做的最小一份：不提供采样、征询、根目录这些能力，所以服务要求补充输入就明确失败。

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

use super::http::{Extra, HttpLink};
use super::stdio::{Launch, StdioLink};
use super::wire::{self, CallResult, McpError, Note, ServerInfo, ToolDef};

/// 一次最多翻多少页工具清单。
const MAX_PAGES: usize = 20;

pub(super) enum Link {
    Stdio(StdioLink),
    Http(HttpLink),
}

impl Link {
    async fn request(&self, method: &str, params: Value, extra: &Extra) -> Result<Value, McpError> {
        match self {
            Self::Stdio(link) => link.request(method, params).await,
            Self::Http(link) => link.request(method, params, extra).await,
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), McpError> {
        match self {
            Self::Stdio(link) => link.notify(method, params).await,
            Self::Http(link) => link.notify(method, params).await,
        }
    }

    fn notes(&self) -> broadcast::Receiver<Note> {
        match self {
            Self::Stdio(link) => link.notes(),
            Self::Http(link) => link.notes(),
        }
    }

    fn closed(&self) -> Option<String> {
        match self {
            Self::Stdio(link) => link.closed(),
            Self::Http(_) => None,
        }
    }

    fn stderr_tail(&self) -> String {
        match self {
            Self::Stdio(link) => link.stderr_tail(),
            Self::Http(_) => String::new(),
        }
    }

    async fn shutdown(&self) {
        match self {
            Self::Stdio(link) => link.shutdown().await,
            Self::Http(link) => link.close_session().await,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Era {
    /// `2026-07-28` 起：没有握手，每个请求自己带版本和能力。
    Modern,
    /// 先 `initialize` 再 `notifications/initialized`。
    Legacy,
}

pub struct McpClient {
    link: Link,
    era: Era,
    /// 协商好的协议版本。
    version: String,
    info: ServerInfo,
    /// 旧版 HTTP 的会话被服务丢掉了：这条连接不能再用。
    dead: AtomicBool,
}

/// 连不上：错误，加上程序最后输出的几行（只有本机程序才有）。总是装在 `Box` 里传（它比较大）。
pub struct ConnectError {
    pub error: McpError,
    pub stderr: String,
}

impl From<McpError> for Box<ConnectError> {
    fn from(error: McpError) -> Self {
        Box::new(ConnectError { error, stderr: String::new() })
    }
}

/// 一份工具清单。
#[derive(Debug, Default)]
pub struct ToolList {
    pub tools: Vec<ToolDef>,
    /// 因为定义不合规而没有接入的工具及原因。
    pub skipped: Vec<String>,
    /// 服务说这份清单能缓存多久。
    pub ttl: Option<Duration>,
}

async fn timed<T>(limit: Duration, future: impl Future<Output = Result<T, McpError>>) -> Result<T, McpError> {
    match tokio::time::timeout(limit, future).await {
        Ok(result) => result,
        Err(_) => Err(McpError::Timeout(limit)),
    }
}

impl McpClient {
    /// 启动本机程序并握手。要在 tokio 运行时里调用。
    pub async fn connect_stdio(launch: Launch, timeout: Duration) -> Result<Self, Box<ConnectError>> {
        let link = StdioLink::spawn(launch)?;
        Self::handshake(Link::Stdio(link), timeout).await
    }

    pub async fn connect_http(
        client: reqwest::Client,
        url: &str,
        token: Option<String>,
        timeout: Duration,
    ) -> Result<Self, Box<ConnectError>> {
        let link = HttpLink::new(client, url, token)?;
        Self::handshake(Link::Http(link), timeout).await
    }

    async fn handshake(link: Link, timeout: Duration) -> Result<Self, Box<ConnectError>> {
        match negotiate(&link, timeout).await {
            Ok((era, version, info)) => Ok(Self { link, era, version, info, dead: AtomicBool::new(false) }),
            Err(error) => {
                let stderr = link.stderr_tail();
                link.shutdown().await;
                Err(Box::new(ConnectError { error, stderr }))
            }
        }
    }

    pub fn era(&self) -> Era {
        self.era
    }

    /// 协商好的协议版本。
    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn info(&self) -> &ServerInfo {
        &self.info
    }

    pub fn pid(&self) -> Option<u32> {
        match &self.link {
            Link::Stdio(link) => Some(link.pid()).filter(|pid| *pid != 0),
            Link::Http(_) => None,
        }
    }

    /// 服务发来的通知（旧版的「工具清单变了」）。
    pub fn notes(&self) -> broadcast::Receiver<Note> {
        self.link.notes()
    }

    /// 本机程序退出（或者被停掉）的那一刻变成真。远端服务没有这回事。
    pub fn watch_closed(&self) -> Option<watch::Receiver<bool>> {
        match &self.link {
            Link::Stdio(link) => Some(link.watch_closed()),
            Link::Http(_) => None,
        }
    }

    /// 这条连接还能用吗。不是的话，原因是什么。
    pub fn closed(&self) -> Option<String> {
        if self.dead.load(Ordering::Relaxed) {
            return Some(::djg_l10n::t!("服务已经丢掉了这次连接的会话。").to_string());
        }
        self.link.closed()
    }

    pub fn stderr_tail(&self) -> String {
        self.link.stderr_tail()
    }

    pub async fn shutdown(&self) {
        self.link.shutdown().await;
    }

    /// 发一个请求。新版每个请求自己带版本和能力；超时就丢掉这次请求（取消通知由传输层补发）。
    async fn rpc(&self, method: &str, params: Value, extra: Extra, timeout: Duration) -> Result<Value, McpError> {
        let params = if self.era == Era::Modern { wire::with_modern_meta(params) } else { params };
        let outcome = timed(timeout, self.link.request(method, params, &extra)).await;
        if let (Err(McpError::Http { status: 404, .. }), Link::Http(link), Era::Legacy) =
            (&outcome, &self.link, self.era)
            && link.has_session()
        {
            self.dead.store(true, Ordering::Relaxed);
            return Err(McpError::Closed(
                ::djg_l10n::t!("服务已经丢掉了这次连接的会话（HTTP 404）。下次调用会自动重新连接。").to_string(),
            ));
        }
        outcome
    }

    /// 取全部工具（逐页翻完）。
    pub async fn list_tools(&self, timeout: Duration) -> Result<ToolList, McpError> {
        // 只有新版的 HTTP 要把 `x-mcp-header` 镜像进请求头，别的传输方式不看这个注解
        let mirror = self.era == Era::Modern && matches!(self.link, Link::Http(_));
        let mut list = ToolList::default();
        let mut cursor: Option<String> = None;
        let mut seen = std::collections::HashSet::new();
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.rpc("tools/list", params, Extra::default(), timeout).await?;
            let page = wire::parse_tool_page(&result, mirror)?;
            list.skipped.extend(page.skipped);
            list.ttl = match (list.ttl, page.ttl) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            for tool in page.tools {
                if list.tools.len() >= wire::MAX_TOOLS {
                    list.skipped.push(format!("{}: more than {} tools", tool.name, wire::MAX_TOOLS));
                } else if seen.insert(tool.name.clone()) {
                    list.tools.push(tool);
                } else {
                    list.skipped.push(format!("{}: duplicate tool name", tool.name));
                }
            }
            match page.next_cursor {
                // 游标重复就是服务在绕圈子
                Some(next) if list.tools.len() < wire::MAX_TOOLS && cursor.as_deref() != Some(next.as_str()) => {
                    cursor = Some(next);
                }
                _ => return Ok(list),
            }
        }
        Ok(list)
    }

    /// 调一个工具。取消（`cancel`）或超时都会丢掉这次请求。
    pub async fn call_tool(
        &self,
        tool: &ToolDef,
        arguments: Value,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<CallResult, McpError> {
        let arguments = if arguments.is_null() { json!({}) } else { arguments };
        let extra = Extra {
            name: Some(tool.name.clone()),
            headers: if self.era == Era::Modern {
                wire::mirrored_headers(&tool.header_params, &arguments)
            } else {
                Vec::new()
            },
        };
        let params = json!({ "name": tool.name, "arguments": arguments });
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(McpError::Cancelled),
            result = self.rpc("tools/call", params, extra, timeout) => result?,
        };
        wire::parse_call_result(&result)
    }
}

/// 握手：先按新版探测，服务不认再按旧版初始化。返回（流程，协议版本，服务信息）。
async fn negotiate(link: &Link, timeout: Duration) -> Result<(Era, String, ServerInfo), McpError> {
    if let Link::Http(http) = link {
        http.set_modern(true);
    }
    let probe =
        timed(timeout, link.request("server/discover", wire::with_modern_meta(json!({})), &Extra::default())).await;
    match probe {
        Ok(result) => {
            let (info, versions) = wire::parse_discover(&result)?;
            if versions.iter().any(|version| version == wire::MODERN) {
                return Ok((Era::Modern, wire::MODERN.to_string(), info));
            }
        }
        // 旧版的服务不认识 `server/discover`：怎么拒绝的都算（方法不存在、请求不合法、HTTP 400/404/405……）
        Err(McpError::Rpc(_)) => {}
        Err(McpError::Http { status, .. }) if !matches!(status, 401 | 403) => {}
        Err(other) => return Err(other),
    }

    if let Link::Http(http) = link {
        http.set_modern(false);
    }
    let params = json!({ "protocolVersion": wire::LEGACY[0], "capabilities": {}, "clientInfo": wire::client_info() });
    let result = timed(timeout, link.request("initialize", params, &Extra::default())).await?;
    let (info, version) = wire::parse_initialize(&result)?;
    if !wire::LEGACY.contains(&version.as_str()) {
        return Err(McpError::Unsupported(
            ::djg_l10n::t!("服务选定的协议版本「{version}」大结果不支持。"; version: version),
        ));
    }
    if let Link::Http(http) = link {
        http.set_legacy_version(&version);
    }
    timed(timeout, link.notify("notifications/initialized", json!({}))).await?;
    Ok((Era::Legacy, version, info))
}
