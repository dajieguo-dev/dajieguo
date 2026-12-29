//! MCP（Model Context Protocol）：让大结果用上外部服务提供的工具。
//!
//! 默认关闭。用户在设置里加一个服务（本机程序或远端地址）、确认「会运行什么 / 连到哪里」，
//! 并指定它在哪些项目里可用，它的工具才会出现在那些项目的主对话里；每个工具默认每次调用都要用户批准，
//! 批准绑定工具说明的摘要，服务把工具换了就得重新批准。子任务、定时任务、规划模式里一律没有 MCP 工具。
//!
//! 分层：`wire`（消息、版本、工具定义的解析与摘要）→ `stdio` / `http`（传输）→ `client`（握手、列工具、调工具）
//! → `host`（按配置管理一批服务、提供工具）→ `tool`（一个工具）。

mod client;
mod host;
mod http;
pub mod oauth;
pub mod search;
pub mod settings;
mod stdio;
mod tool;
pub mod wire;

pub use host::{McpHost, McpTarget, ServerStatus, State, parse_session_rule, session_rule};
pub use search::{MCP_CALL_NAME, MCP_TOOL_SEARCH_NAME, resolve_mcp_call_alias};
pub use settings::*;
pub use tool::{Hint, ToolInfo};
pub use wire::short_digest;

#[cfg(test)]
pub(crate) mod tests;
