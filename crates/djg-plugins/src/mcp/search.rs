//! MCP 延迟加载：当会话可见的 MCP 工具数量或 Schema 体积超过阈值时，
//! 只向模型暴露两个固定 Schema 的代理工具 `mcp_tool_search`（客户端本地 BM25 + 正则检索）与 `mcp_call`（经由权限管线转发调用），
//! 既大幅减少静态 Token 占用，又保证工具列表固定不击穿 Prompt Cache 前缀。

use std::collections::HashMap;
use std::sync::Weak;

use async_trait::async_trait;
use djg_core::{Tool, ToolContext, ToolIntent, ToolKind, ToolOutput};
use serde_json::{Value, json};

use super::host::Inner;
use super::tool::{McpTool, alias, arguments_object};
use crate::text_search::bm25_scores;

pub const MCP_TOOL_SEARCH_NAME: &str = "mcp_tool_search";
pub const MCP_CALL_NAME: &str = "mcp_call";

const DEFAULT_LIMIT: usize = 10;
const MAX_LIMIT: usize = 25;
const MAX_DETAIL_CHARS: usize = 4000;

/// 从 `mcp_call` 的参数中解析目标 MCP 工具别名（`mcp__<server_id>__<tool>`）。
/// 支持两种写法：直接给 `tool`（完整别名），或分别给 `server_id` + `tool_name`（或 `tool` 短名）。
pub fn resolve_mcp_call_alias(args: &Value) -> Option<String> {
    let tool = args.get("tool").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let server = args.get("server_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    let name = args.get("tool_name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if let Some(t) = tool
        && t.starts_with("mcp__")
    {
        return Some(t.to_string());
    }
    match (server, name.or(tool)) {
        (Some(s), Some(n)) => Some(alias(s, n)),
        _ => None,
    }
}

/// 构造单个工具的索引文本（别名、服务、工具名、标题、说明、顶层参数名）。
fn tool_document(tool: &McpTool) -> String {
    let mut doc = String::new();
    doc.push_str(&tool.alias);
    doc.push(' ');
    doc.push_str(&tool.server_id);
    doc.push(' ');
    doc.push_str(&tool.server_name);
    doc.push(' ');
    doc.push_str(tool.tool_name());
    doc.push(' ');
    doc.push_str(tool.title());
    doc.push(' ');
    doc.push_str(&tool.def.description);
    if let Some(props) = tool.def.input_schema.get("properties").and_then(Value::as_object) {
        for (k, v) in props {
            doc.push(' ');
            doc.push_str(k);
            if let Some(desc) = v.get("description").and_then(Value::as_str) {
                doc.push(' ');
                doc.push_str(desc);
            }
        }
    }
    doc
}

/// 客户端本地 BM25 + 正则/子串加权检索。
pub(super) fn rank_tools<'a>(
    tools: &'a [std::sync::Arc<McpTool>],
    raw_query: &str,
    server_filter: Option<&str>,
    limit: usize,
) -> Vec<&'a std::sync::Arc<McpTool>> {
    // 支持在查询中写 `server:<id>` 快捷过滤服务
    let mut explicit_server = server_filter.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    let mut query_parts = Vec::new();
    for word in raw_query.split_whitespace() {
        if let Some(rest) = word.strip_prefix("server:") {
            let trimmed = rest.trim().to_ascii_lowercase();
            if !trimmed.is_empty() && explicit_server.is_none() {
                explicit_server = Some(trimmed);
                continue;
            }
        }
        query_parts.push(word);
    }
    let query = query_parts.join(" ");
    let query_trimmed = query.trim();

    let filtered: Vec<&std::sync::Arc<McpTool>> = tools
        .iter()
        .filter(|tool| {
            explicit_server.as_ref().is_none_or(|s| {
                tool.server_id.eq_ignore_ascii_case(s) || tool.server_name.to_ascii_lowercase().contains(s)
            })
        })
        .collect();

    if query_trimmed.is_empty() || query_trimmed == "*" {
        return filtered.into_iter().take(limit).collect();
    }

    let query_lower = query_trimmed.to_ascii_lowercase();
    let regex_matcher =
        regex::RegexBuilder::new(query_trimmed).case_insensitive(true).size_limit(64 * 1024).build().ok();
    let doc_texts: Vec<String> = filtered.iter().map(|tool| tool_document(tool)).collect();
    let bm25 = bm25_scores(&doc_texts, query_trimmed);

    let mut scored: Vec<(f64, usize)> = Vec::new();
    for (idx, tool) in filtered.iter().enumerate() {
        let full_text = &doc_texts[idx];
        let mut score = bm25[idx];

        // 名称精确/子串/正则命中加权，确保准确工具名排在最前
        let name_lower = tool.tool_name().to_ascii_lowercase();
        let alias_lower = tool.alias.to_ascii_lowercase();
        if alias_lower == query_lower || name_lower == query_lower {
            score += 20.0;
        } else if name_lower.contains(&query_lower) || alias_lower.contains(&query_lower) {
            score += 8.0;
        }
        if let Some(re) = &regex_matcher
            && (re.is_match(tool.tool_name()) || re.is_match(&tool.alias) || re.is_match(full_text))
        {
            score += 4.0;
        }

        if score > 0.0 {
            scored.push((score, idx));
        }
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| filtered[a.1].alias.cmp(&filtered[b.1].alias)));
    scored.into_iter().take(limit).map(|(_, idx)| filtered[idx]).collect()
}

/// 代理搜索工具：按需发现延迟加载的 MCP 工具定义。
pub(super) struct McpToolSearchTool {
    pub(super) host: Weak<Inner>,
}

#[async_trait]
impl Tool for McpToolSearchTool {
    fn name(&self) -> &str {
        MCP_TOOL_SEARCH_NAME
    }

    fn description(&self) -> String {
        "Search available external MCP tools by keyword, capability, regex, or `server:<id>`. \
External MCP tool schemas are deferred to save context tokens and keep prompt caching stable. \
Use this tool first to inspect matching MCP tool aliases and JSON parameter schemas, then invoke them with `mcp_call`. \
Pass `query: \"*\"` to list available MCP servers and a sample of tools."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search keywords, regex pattern, or \"*\" to browse. Supports `server:<server_id>` filter."
                },
                "server_id": {
                    "type": "string",
                    "description": "Optional MCP server ID to restrict the search."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of tool definitions to return (default 10, max 25)."
                }
            },
            "required": ["query"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Search
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        let q = args.get("query").and_then(Value::as_str).unwrap_or("*");
        ToolIntent::new(::djg_l10n::t!("搜索 MCP 工具：{q}"; q: q))
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let Some(host) = self.host.upgrade() else {
            return ToolOutput::err(::djg_l10n::t!("MCP 已经关闭，无法搜索外部工具。"));
        };
        let query = args.get("query").and_then(Value::as_str).unwrap_or("*").trim();
        let server_filter = args.get("server_id").and_then(Value::as_str);
        let limit =
            args.get("limit").and_then(Value::as_u64).map_or(DEFAULT_LIMIT, |n| (n as usize).clamp(1, MAX_LIMIT));

        let tools = host.raw_tools_for(&cx.session.meta());
        if tools.is_empty() {
            return ToolOutput::ok(::djg_l10n::t!("当前项目没有可用的 MCP 工具。"));
        }

        // 先汇总各可用服务的工具数，方便模型知道有哪些服务可查
        let mut by_server: HashMap<&str, (&str, usize)> = HashMap::new();
        for tool in &tools {
            let entry = by_server.entry(tool.server_id.as_str()).or_insert((tool.server_name.as_str(), 0));
            entry.1 += 1;
        }
        let mut server_lines: Vec<String> =
            by_server.into_iter().map(|(id, (name, count))| format!("- `{id}` ({name}): {count} tools")).collect();
        server_lines.sort();

        let matches = rank_tools(&tools, query, server_filter, limit);
        let mut out = format!(
            "Available MCP servers ({total} tools total):\n{}\n\n",
            server_lines.join("\n"),
            total = tools.len()
        );

        if matches.is_empty() {
            out.push_str(&format!(
                "No MCP tools matched `{query}`. Try broader keywords, another server_id, or `query: \"*\"`."
            ));
            return ToolOutput::ok(out);
        }

        out.push_str(&format!("Matched {} tool(s) — invoke via `mcp_call`:\n\n", matches.len()));
        for tool in matches {
            let about = if tool.def.description.trim().is_empty() { tool.title() } else { tool.def.description.trim() };
            let schema = serde_json::to_string(&tool.def.input_schema).unwrap_or_else(|_| "{}".to_string());
            out.push_str(&format!(
                "### `{alias}`\n- Server: `{server_id}` ({server_name})\n- Tool: `{name}`\n- Description: {about}\n- Parameters JSON Schema: {schema}\n\n",
                alias = tool.alias,
                server_id = tool.server_id,
                server_name = tool.server_name,
                name = tool.tool_name(),
            ));
        }
        ToolOutput::ok(out)
    }
}

/// 代理调用工具：按别名或 `(server_id, tool_name)` 转发到目标 MCP 工具，权限、审批、指纹和预算校验完全沿用直调。
pub(super) struct McpCallTool {
    pub(super) host: Weak<Inner>,
}

#[async_trait]
impl Tool for McpCallTool {
    fn name(&self) -> &str {
        MCP_CALL_NAME
    }

    fn description(&self) -> String {
        "Invoke a deferred external MCP tool discovered via `mcp_tool_search`. \
Pass the exact tool `alias` (e.g. `mcp__github__list_issues`) in `tool`, or pass `server_id` and `tool_name`, \
along with an `arguments` JSON object matching the tool's schema."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "tool": {
                    "type": "string",
                    "description": "Full MCP tool alias returned by `mcp_tool_search` (e.g. `mcp__server__tool_name`)."
                },
                "server_id": {
                    "type": "string",
                    "description": "Optional MCP server ID when passing a short `tool_name` instead of full alias."
                },
                "tool_name": {
                    "type": "string",
                    "description": "Optional raw tool name when `server_id` is specified."
                },
                "arguments": {
                    "type": "object",
                    "description": "JSON object of arguments for the target MCP tool (defaults to `{}`)."
                }
            },
            "required": ["tool"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Mcp
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        let alias_str = resolve_mcp_call_alias(args);
        let label = alias_str
            .as_deref()
            .and_then(|a| self.host.upgrade()?.find_tool(a))
            .map(|t| t.label())
            .or(alias_str)
            .unwrap_or_else(|| ::djg_l10n::t!("MCP 工具调用").to_string());
        let inner_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let mut detail = serde_json::to_string_pretty(&inner_args).unwrap_or_default();
        if detail.chars().count() > MAX_DETAIL_CHARS {
            detail = detail.chars().take(MAX_DETAIL_CHARS).collect::<String>() + "…";
        }
        ToolIntent::new(label).detail(detail)
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let Some(host) = self.host.upgrade() else {
            return ToolOutput::err(::djg_l10n::t!("MCP 已经关闭，这个工具不能再用了。"));
        };
        let Some(target_alias) = resolve_mcp_call_alias(&args) else {
            return ToolOutput::err(::djg_l10n::t!(
                "请提供有效的 MCP 工具别名（如 mcp__服务__工具），可先用 mcp_tool_search 查询。"
            ));
        };
        let Some(tool) = host.find_tool(&target_alias) else {
            return ToolOutput::err(::djg_l10n::t!(
                "找不到 MCP 工具「{alias}」：服务未连接或未提供该工具，请先用 mcp_tool_search 确认。";
                alias: target_alias
            ));
        };
        let inner_args = match arguments_object(args.get("arguments").cloned().unwrap_or_else(|| json!({}))) {
            Ok(v) => v,
            Err(e) => return ToolOutput::err(e),
        };
        host.call(&tool, inner_args, &cx).await
    }
}
