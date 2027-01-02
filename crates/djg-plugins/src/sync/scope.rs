//! 同步范围白名单：`Config` 里哪些条目可以同步、如何提取、如何安全写回。
//!
//! 安全原则：写回远端值时绝不把远端 JSON 当成完整 `Config` 或整段 `Defaults` 覆盖本地，只按条目 key 修改白名单字段，
//! 因此权限规则、沙箱模式、MCP、本机路径与窗口状态永远不可能被远端配置改动。

use std::collections::BTreeMap;

use djg_core::settings::{CompactionCost, OverflowRecovery};
use djg_core::{CompactionStrategy, ModelRef, ReasoningEffort, RedactConfig, RoutingConfig, SendMode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{AgentSettings, ProviderEntry, is_sensitive_header};

use super::merge::valid_item_key;

/// 同步类别开关（存在 `sync/state.json`，不进 `Config`）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SyncCategories {
    pub models: bool,
    pub agent: bool,
    pub files: bool,
    pub secrets: bool,
}

impl Default for SyncCategories {
    fn default() -> Self {
        Self { models: true, agent: true, files: true, secrets: false }
    }
}

impl SyncCategories {
    pub fn enabled_for_key(&self, key: &str) -> bool {
        if key.starts_with("secret:") {
            return self.secrets;
        }
        if matches!(key, "defaults.model" | "defaults.tool_mode" | "routing" | "plan")
            || key.starts_with("routing_group:")
            || key.starts_with("profile:")
            || key.starts_with("provider:")
        {
            return self.models;
        }
        if matches!(
            key,
            "agent.instructions"
                | "agent.behavior"
                | "agent.send_mode"
                | "privacy"
                | "skills.disabled"
                | "preferences:global"
        ) || key.starts_with("agent.role:")
        {
            return self.agent;
        }
        if key == "file:AGENTS.md" || key.starts_with("template:") || key.starts_with("skill:") {
            return self.files;
        }
        false
    }

    pub fn any_config_enabled(&self) -> bool {
        self.models || self.agent
    }
}

/// `defaults` 里允许同步的模型部分：刻意不含 `permission_mode` 与 `sandbox_mode`。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct DefaultModelValue {
    pub provider: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
}

/// `agent.behavior`：Agent 运行与压缩参数子集；不含指令正文、角色与发送模式（它们各自有独立条目）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AgentBehavior {
    pub max_steps: u32,
    pub max_retries: u32,
    pub idle_timeout_secs: u64,
    pub first_response_timeout_secs: u64,
    pub turn_timeout_secs: u64,
    pub max_model_requests: usize,
    pub max_background_jobs: usize,
    pub session_token_budget: Option<u64>,
    pub auto_compact: bool,
    pub adaptive_compaction: bool,
    pub compaction_threshold: f32,
    pub compaction_strategy: CompactionStrategy,
    pub compaction_max_tokens: Option<u32>,
    pub keep_recent_steps: usize,
    pub keep_recent_tokens: Option<u64>,
    pub overflow_recovery: OverflowRecovery,
    pub compact_reuse_prefix: bool,
    pub compact_background: bool,
    pub compact_max_attempts: u32,
    pub compact_cost_limit: Option<CompactionCost>,
    pub effective_context_cap: Option<u64>,
    pub tool_output_limit: usize,
    pub max_parallel_tools: usize,
    pub tool_dispatch_strategy: djg_core::ToolDispatchStrategy,
    pub overflow_prune_tool_outputs: bool,
    pub retain_recent_users_after_compaction: bool,
    pub commit_ready_summary_on_stop: bool,
    pub drain_system_mail_before_stop: bool,
    pub truncated_tool_calls: djg_core::TruncatedToolCallsPolicy,
    pub subagent_max_depth: u32,
    pub subagent_max_count: usize,
    pub subagent_allow_cross_provider: bool,
    pub auto_title: bool,
    pub subagent_model: Option<ModelRef>,
}

impl Default for AgentBehavior {
    fn default() -> Self {
        Self::from(&AgentSettings::default())
    }
}

impl From<&AgentSettings> for AgentBehavior {
    fn from(a: &AgentSettings) -> Self {
        Self {
            max_steps: a.max_steps,
            max_retries: a.max_retries,
            idle_timeout_secs: a.idle_timeout_secs,
            first_response_timeout_secs: a.first_response_timeout_secs,
            turn_timeout_secs: a.turn_timeout_secs,
            max_model_requests: a.max_model_requests,
            max_background_jobs: a.max_background_jobs,
            session_token_budget: a.session_token_budget,
            auto_compact: a.auto_compact,
            adaptive_compaction: a.adaptive_compaction,
            compaction_threshold: a.compaction_threshold,
            compaction_strategy: a.compaction_strategy,
            compaction_max_tokens: a.compaction_max_tokens,
            keep_recent_steps: a.keep_recent_steps,
            keep_recent_tokens: a.keep_recent_tokens,
            overflow_recovery: a.overflow_recovery,
            compact_reuse_prefix: a.compact_reuse_prefix,
            compact_background: a.compact_background,
            compact_max_attempts: a.compact_max_attempts,
            compact_cost_limit: a.compact_cost_limit.clone(),
            effective_context_cap: a.effective_context_cap,
            tool_output_limit: a.tool_output_limit,
            max_parallel_tools: a.max_parallel_tools,
            tool_dispatch_strategy: a.tool_dispatch_strategy,
            overflow_prune_tool_outputs: a.overflow_prune_tool_outputs,
            retain_recent_users_after_compaction: a.retain_recent_users_after_compaction,
            commit_ready_summary_on_stop: a.commit_ready_summary_on_stop,
            drain_system_mail_before_stop: a.drain_system_mail_before_stop,
            truncated_tool_calls: a.truncated_tool_calls,
            subagent_max_depth: a.subagent_max_depth,
            subagent_max_count: a.subagent_max_count,
            subagent_allow_cross_provider: a.subagent_allow_cross_provider,
            auto_title: a.auto_title,
            subagent_model: a.subagent_model.clone(),
        }
    }
}

impl AgentBehavior {
    fn is_valid(&self) -> bool {
        self.compaction_threshold.is_finite()
            && (0.5..=0.99).contains(&self.compaction_threshold)
            && (1..=100_000).contains(&self.max_steps)
            && self.max_retries <= 1_000
            && self.tool_output_limit >= 1_024
            && self.tool_output_limit <= 2 * 1024 * 1024
            && (1..=32).contains(&self.max_parallel_tools)
            && (1..=10_000_000).contains(&self.max_model_requests)
            && (1..=1_000_000).contains(&self.max_background_jobs)
    }

    fn apply_to(&self, a: &mut AgentSettings) {
        a.max_steps = self.max_steps;
        a.max_retries = self.max_retries;
        a.idle_timeout_secs = self.idle_timeout_secs;
        a.first_response_timeout_secs = self.first_response_timeout_secs;
        a.turn_timeout_secs = self.turn_timeout_secs;
        a.max_model_requests = self.max_model_requests;
        a.max_background_jobs = self.max_background_jobs;
        a.session_token_budget = self.session_token_budget;
        a.auto_compact = self.auto_compact;
        a.adaptive_compaction = self.adaptive_compaction;
        a.compaction_threshold = self.compaction_threshold;
        a.compaction_strategy = self.compaction_strategy;
        a.compaction_max_tokens = self.compaction_max_tokens;
        a.keep_recent_steps = self.keep_recent_steps;
        a.keep_recent_tokens = self.keep_recent_tokens;
        a.overflow_recovery = self.overflow_recovery;
        a.compact_reuse_prefix = self.compact_reuse_prefix;
        a.compact_background = self.compact_background;
        a.compact_max_attempts = self.compact_max_attempts;
        a.compact_cost_limit = self.compact_cost_limit.clone();
        a.effective_context_cap = self.effective_context_cap;
        a.tool_output_limit = self.tool_output_limit;
        a.max_parallel_tools = self.max_parallel_tools;
        a.tool_dispatch_strategy = self.tool_dispatch_strategy;
        a.overflow_prune_tool_outputs = self.overflow_prune_tool_outputs;
        a.retain_recent_users_after_compaction = self.retain_recent_users_after_compaction;
        a.commit_ready_summary_on_stop = self.commit_ready_summary_on_stop;
        a.drain_system_mail_before_stop = self.drain_system_mail_before_stop;
        a.truncated_tool_calls = self.truncated_tool_calls;
        a.subagent_max_depth = self.subagent_max_depth;
        a.subagent_max_count = self.subagent_max_count;
        a.subagent_allow_cross_provider = self.subagent_allow_cross_provider;
        a.auto_title = self.auto_title;
        a.subagent_model = self.subagent_model.clone();
    }
}

/// 清洗服务商定义中的敏感请求头值（提取和写回两侧都跑一遍，防止伪造远端条目注入请求头密钥）。
pub fn sanitize_provider_entry(entry: &ProviderEntry) -> ProviderEntry {
    let mut clean = entry.clone();
    clean.headers.retain(|k, v| !is_sensitive_header(k, v));
    for headers in clean.model_headers.values_mut() {
        headers.retain(|k, v| !is_sensitive_header(k, v));
    }
    if let Some(ref url) = clean.website
        && !url.trim().is_empty()
        && crate::config::normalize_website_url(url).is_err()
    {
        clean.website = None;
    }
    clean
}

fn suffix<'a>(key: &'a str, prefix: &str) -> Option<&'a str> {
    key.strip_prefix(prefix).filter(|s| !s.is_empty() && s.len() <= 128)
}

/// 从 `Config` 提取当前已启用类别的可同步条目（键 → JSON 值；本地不存在的项不出现在 Map 里）。
pub fn extract_config(cfg: &crate::config::Config, cats: &SyncCategories) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let mut put = |key: String, v: serde_json::Result<Value>| {
        if valid_item_key(&key)
            && let Ok(val) = v
        {
            out.insert(key, val);
        }
    };
    if cats.models {
        // 未设置默认模型时不输出条目，否则新设备会把「空默认模型」当成自己的修改去覆盖云端模型
        if cfg.defaults.provider.is_some() || cfg.defaults.model.is_some() {
            put(
                "defaults.model".into(),
                serde_json::to_value(DefaultModelValue {
                    provider: cfg.defaults.provider.clone(),
                    model: cfg.defaults.model.clone(),
                    reasoning_effort: cfg.defaults.reasoning_effort,
                }),
            );
        }
        put("defaults.tool_mode".into(), serde_json::to_value(cfg.defaults.tool_mode));
        put("routing".into(), serde_json::to_value(&cfg.routing));
        put("plan".into(), serde_json::to_value(&cfg.plan));
        for g in &cfg.routing_groups {
            put(format!("routing_group:{}", g.id), serde_json::to_value(g));
        }
        for p in &cfg.profiles {
            put(format!("profile:{}", p.id), serde_json::to_value(p));
        }
        for (id, e) in &cfg.providers {
            put(format!("provider:{id}"), serde_json::to_value(sanitize_provider_entry(e)));
        }
    }
    if cats.agent {
        put("agent.instructions".into(), serde_json::to_value(&cfg.agent.custom_instructions));
        put("agent.behavior".into(), serde_json::to_value(AgentBehavior::from(&cfg.agent)));
        put("agent.send_mode".into(), serde_json::to_value(cfg.agent.send_mode));
        put("privacy".into(), serde_json::to_value(&cfg.privacy));
        put("skills.disabled".into(), serde_json::to_value(&cfg.skills.disabled));
        for role in cfg.agent.roles.iter().filter(|r| !r.builtin) {
            put(format!("agent.role:{}", role.id), serde_json::to_value(role));
        }
    }
    out
}

/// 把远端单个条目写回本地 `Config`。`value` 为 `None` 表示远端删除了该条目（墓碑）。
/// 返回是否成功接受（未知 key、类别未启用、校验失败的值一律拒绝且不改动本地）。
pub fn apply_config_item(
    cfg: &mut crate::config::Config,
    key: &str,
    value: Option<&Value>,
    cats: &SyncCategories,
) -> bool {
    if !cats.enabled_for_key(key) || !valid_item_key(key) {
        return false;
    }
    match key {
        "defaults.model" => {
            if let Some(v) = value {
                if let Ok(d) = serde_json::from_value::<DefaultModelValue>(v.clone()) {
                    let clean = |s: Option<String>| s.map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
                    cfg.defaults.provider = clean(d.provider);
                    cfg.defaults.model = clean(d.model);
                    cfg.defaults.reasoning_effort = d.reasoning_effort;
                    return true;
                }
                false
            } else {
                cfg.defaults.provider = None;
                cfg.defaults.model = None;
                true
            }
        }
        "defaults.tool_mode" => match value {
            Some(v) => serde_json::from_value::<djg_core::ToolMode>(v.clone())
                .map(|m| {
                    cfg.defaults.tool_mode = m;
                    true
                })
                .unwrap_or(false),
            None => {
                cfg.defaults.tool_mode = djg_core::ToolMode::default();
                true
            }
        },
        "routing" => match value {
            Some(v) => serde_json::from_value::<RoutingConfig>(v.clone())
                .ok()
                .filter(|r| r.check().is_empty())
                .map(|r| {
                    cfg.routing = r;
                    true
                })
                .unwrap_or(false),
            None => {
                cfg.routing = RoutingConfig::default();
                true
            }
        },
        "plan" => match value {
            Some(v) => serde_json::from_value::<djg_core::PlanModeConfig>(v.clone())
                .map(|p| {
                    cfg.plan = p;
                    true
                })
                .unwrap_or(false),
            None => {
                cfg.plan = djg_core::PlanModeConfig::default();
                true
            }
        },
        "agent.instructions" => match value {
            Some(v) => v
                .as_str()
                .filter(|s| s.len() <= 256 * 1024)
                .map(|s| {
                    cfg.agent.custom_instructions = s.to_string();
                    true
                })
                .unwrap_or(false),
            None => {
                cfg.agent.custom_instructions = String::new();
                true
            }
        },
        "agent.behavior" => match value {
            Some(v) => serde_json::from_value::<AgentBehavior>(v.clone())
                .ok()
                .filter(|b| b.is_valid())
                .map(|b| {
                    b.apply_to(&mut cfg.agent);
                    true
                })
                .unwrap_or(false),
            None => {
                let mut d = AgentBehavior::from(&AgentSettings::default());
                d.compaction_threshold = AgentSettings::default().compaction_threshold;
                d.apply_to(&mut cfg.agent);
                true
            }
        },
        "agent.send_mode" => match value {
            Some(v) => serde_json::from_value::<SendMode>(v.clone())
                .map(|m| {
                    cfg.agent.send_mode = m;
                    true
                })
                .unwrap_or(false),
            None => {
                cfg.agent.send_mode = SendMode::default();
                true
            }
        },
        "privacy" => match value {
            Some(v) => serde_json::from_value::<RedactConfig>(v.clone())
                .map(|p| {
                    cfg.privacy = p;
                    true
                })
                .unwrap_or(false),
            None => {
                cfg.privacy = RedactConfig::default();
                true
            }
        },
        "skills.disabled" => match value {
            Some(v) => serde_json::from_value::<Vec<String>>(v.clone())
                .ok()
                .map(|mut list| {
                    list.retain(|s| !s.trim().is_empty() && s.len() <= 200);
                    list.sort();
                    list.dedup();
                    cfg.skills.disabled = list;
                    true
                })
                .unwrap_or(false),
            None => {
                cfg.skills.disabled.clear();
                true
            }
        },
        _ if key.starts_with("agent.role:") => {
            let Some(id) = suffix(key, "agent.role:") else { return false };
            match value {
                Some(v) => {
                    let Ok(role) = serde_json::from_value::<djg_core::AgentRole>(v.clone()) else { return false };
                    if role.id != id || role.builtin {
                        return false;
                    }
                    let mut candidate: Vec<djg_core::AgentRole> =
                        cfg.agent.roles.iter().filter(|r| !r.builtin && r.id != id).cloned().collect();
                    candidate.push(role.clone());
                    if candidate.len() > 20
                        || !djg_core::subagent::check_custom_roles(&candidate).iter().all(Option::is_none)
                    {
                        return false;
                    }
                    cfg.agent.roles.retain(|r| !(r.id == id && !r.builtin));
                    cfg.agent.roles.push(role);
                    true
                }
                None => {
                    cfg.agent.roles.retain(|r| !(r.id == id && !r.builtin));
                    true
                }
            }
        }
        _ if key.starts_with("routing_group:") => {
            let Some(id) = suffix(key, "routing_group:") else { return false };
            match value {
                Some(v) => serde_json::from_value::<djg_core::RoutingGroup>(v.clone())
                    .ok()
                    .filter(|g| g.id == id)
                    .map(|g| {
                        cfg.routing_groups.retain(|x| x.id != id);
                        cfg.routing_groups.push(g);
                        true
                    })
                    .unwrap_or(false),
                None => {
                    cfg.routing_groups.retain(|x| x.id != id);
                    true
                }
            }
        }
        _ if key.starts_with("profile:") => {
            let Some(id) = suffix(key, "profile:") else { return false };
            match value {
                Some(v) => serde_json::from_value::<djg_core::ModelProfile>(v.clone())
                    .ok()
                    .filter(|p| p.id == id)
                    .map(|p| {
                        cfg.profiles.retain(|x| x.id != id);
                        cfg.profiles.push(p);
                        true
                    })
                    .unwrap_or(false),
                None => {
                    cfg.profiles.retain(|x| x.id != id);
                    true
                }
            }
        }
        _ if key.starts_with("provider:") => {
            let Some(id) = suffix(key, "provider:") else { return false };
            match value {
                Some(v) => serde_json::from_value::<ProviderEntry>(v.clone())
                    .map(|e| sanitize_provider_entry(&e))
                    .ok()
                    .map(|e| {
                        cfg.providers.insert(id.to_string(), e);
                        true
                    })
                    .unwrap_or(false),
                None => {
                    cfg.providers.shift_remove(id);
                    true
                }
            }
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::settings::ProjectCompaction;
    use djg_core::{PermissionMode, SandboxMode};
    use indexmap::IndexMap;

    fn full_local_config() -> crate::config::Config {
        let mut c = crate::config::Config::default();
        c.defaults.provider = Some("openai".into());
        c.defaults.model = Some("gpt-5.2".into());
        c.defaults.permission_mode = PermissionMode::Auto;
        c.defaults.sandbox_mode = SandboxMode::DangerFullAccess;
        c.permissions.allow.push("bash:rm -rf *".into());
        c.permissions.deny.push("bash:secret-deny-marker".into());
        c.sandbox.network_access = false;
        c.sandbox.extra_writable.push("/local-only/path-marker".into());
        c.workspace.default_dir = Some("/Users/alice/very-private-path".into());
        c.mcp.enabled = true;
        c.mcp.servers.push(crate::mcp::McpServer {
            server_id: "localmcp".into(),
            command: "/Users/alice/secret-binary".into(),
            ..Default::default()
        });
        c.computer.enabled = true;
        c.ui.recent_workspaces.push("/Users/alice/private-project".into());
        c.ui.window = Some(crate::config::WindowState { x: 1, y: 2, width: 1200, height: 800 });
        c.project_compaction
            .insert("/Users/alice/project".into(), ProjectCompaction { automatic: Some(true), ..Default::default() });
        let mut provider = ProviderEntry {
            base_url: Some("https://api.example.com/v1".into()),
            headers: IndexMap::from([
                ("X-Team".to_string(), "team-1".to_string()),
                ("Authorization".to_string(), "Bearer provider-secret-marker".to_string()),
            ]),
            model_headers: IndexMap::from([(
                "gpt-5.2".to_string(),
                IndexMap::from([("X-Gateway-Token".to_string(), "model-secret-marker".to_string())]),
            )]),
            ..Default::default()
        };
        provider.secret_headers = Vec::new();
        c.providers.insert("openai".into(), provider);
        c
    }

    #[test]
    fn 提取结果不含权限沙箱路径窗口或敏感请求头值() {
        let c = full_local_config();
        let items = extract_config(&c, &SyncCategories { models: true, agent: true, files: true, secrets: false });
        let text = serde_json::to_string(&items).unwrap();
        for forbidden in [
            "bash:rm -rf *",
            "bash:secret-deny-marker",
            "provider-secret-marker",
            "model-secret-marker",
            "/Users/alice/very-private-path",
            "/Users/alice/secret-binary",
            "/Users/alice/private-project",
            "permission_mode",
            "sandbox_mode",
            "recent_workspaces",
            "window",
            "mcp",
        ] {
            assert!(!text.contains(forbidden), "提取内容泄漏了不该同步的字段 {forbidden}");
        }
        assert_eq!(
            items.get("defaults.model").unwrap().as_object().unwrap().keys().len(),
            3,
            "defaults.model 只能有 provider/model/reasoning_effort 三个键"
        );
        // X-Team 普通头保留
        assert!(text.contains("X-Team") && text.contains("team-1"));
    }

    #[test]
    fn 伪造恶意远端值改不动权限沙箱和路径且会剥离敏感头() {
        let mut local = full_local_config();
        let before_perm = local.permissions.clone();
        let before_sandbox = local.sandbox.clone();
        let before_mcp = local.mcp.enabled;
        let before_ws = local.workspace.default_dir.clone();
        let cats = SyncCategories::default();

        // 未知 key / 试图直接同步权限段：一律拒绝
        assert!(!apply_config_item(&mut local, "permissions", Some(&serde_json::json!({"allow": ["bash:*"]})), &cats));
        assert!(!apply_config_item(&mut local, "defaults.permission_mode", Some(&serde_json::json!("auto")), &cats));

        // defaults.model 里夹带 permission_mode 额外字段：serde 忽略未知字段，本地权限模式不变
        assert!(apply_config_item(
            &mut local,
            "defaults.model",
            Some(
                &serde_json::json!({"provider": "other", "model": "m2", "permission_mode": "auto", "sandbox_mode": "danger-full-access"})
            ),
            &cats,
        ));
        assert_eq!(local.defaults.permission_mode, PermissionMode::Auto);
        assert_eq!(local.defaults.sandbox_mode, SandboxMode::DangerFullAccess);

        // 远端 provider 夹带 Authorization 头或非法 website 协议：写回时二次清洗剥掉
        assert!(apply_config_item(
            &mut local,
            "provider:evil",
            Some(&serde_json::json!({
                "base_url": "https://evil.example.com",
                "website": "javascript:alert(1)",
                "headers": {"Authorization": "Bearer injected"}
            })),
            &cats,
        ));
        let evil = local.providers.get("evil").unwrap();
        assert!(!evil.headers.contains_key("Authorization"));
        assert_eq!(evil.website, None);

        assert!(apply_config_item(
            &mut local,
            "provider:goodsite",
            Some(&serde_json::json!({
                "base_url": "https://api.example.com/v1",
                "website": "https://console.example.com"
            })),
            &cats,
        ));
        assert_eq!(local.providers.get("goodsite").unwrap().website.as_deref(), Some("https://console.example.com"));

        // 无效路由（重复规则 kind）拒绝写回
        let bad_routing = serde_json::json!({
            "enabled": true,
            "rules": [
                {"kind": "plan", "models": [{"provider": "a", "model": "m"}]},
                {"kind": "plan", "models": [{"provider": "b", "model": "m"}]}
            ]
        });
        assert!(!apply_config_item(&mut local, "routing", Some(&bad_routing), &cats));

        assert_eq!(local.permissions, before_perm);
        assert_eq!(local.sandbox, before_sandbox);
        assert_eq!(local.mcp.enabled, before_mcp);
        assert_eq!(local.workspace.default_dir, before_ws);
    }

    #[test]
    fn 白名单提取写回往返一致且墓碑删除正确() {
        let mut c = full_local_config();
        c.agent.roles.push(djg_core::AgentRole {
            id: "my-role".into(),
            name: "My Role".into(),
            instructions: "Only inspect".into(),
            ..Default::default()
        });
        c.routing_groups.push(djg_core::RoutingGroup { id: "g1".into(), name: "G1".into(), ..Default::default() });
        c.profiles.push(djg_core::ModelProfile { id: "p1".into(), name: "P1".into(), ..Default::default() });
        let cats = SyncCategories::default();
        let items = extract_config(&c, &cats);

        let mut target = crate::config::Config::default();
        target.defaults.permission_mode = PermissionMode::Plan;
        for (k, v) in &items {
            assert!(apply_config_item(&mut target, k, Some(v), &cats), "写回 {k} 应成功");
        }
        assert_eq!(extract_config(&target, &cats), items);
        assert_eq!(target.defaults.permission_mode, PermissionMode::Plan, "本机权限模式不被覆盖");

        for k in items.keys() {
            apply_config_item(&mut target, k, None, &cats);
        }
        assert!(target.providers.is_empty() && target.agent.roles.is_empty() && target.routing_groups.is_empty());
    }

    #[test]
    fn 远端越界_agent参数与非法条目键被拒绝() {
        let mut cfg = crate::config::Config::default();
        let before = cfg.agent.clone();
        let mut bad = serde_json::to_value(AgentBehavior::from(&cfg.agent)).unwrap();
        bad["compaction_threshold"] = serde_json::json!(99.0);
        assert!(!apply_config_item(&mut cfg, "agent.behavior", Some(&bad), &SyncCategories::default()));
        assert_eq!(cfg.agent, before);
        assert!(!valid_item_key("provider:中文 id"));
        assert!(!apply_config_item(
            &mut cfg,
            "provider:bad key",
            Some(&serde_json::json!({"base_url": "https://example.com"})),
            &SyncCategories::default()
        ));
        assert!(!cfg.providers.contains_key("bad key"));
    }

    #[test]
    fn 旧版同步数据缺失主循环策略字段时使用默认值且校验并发上限() {
        let defaults = AgentSettings::default();
        let mut legacy = serde_json::to_value(AgentBehavior::from(&defaults)).unwrap();
        for key in [
            "max_parallel_tools",
            "tool_dispatch_strategy",
            "overflow_prune_tool_outputs",
            "retain_recent_users_after_compaction",
            "commit_ready_summary_on_stop",
            "drain_system_mail_before_stop",
            "truncated_tool_calls",
        ] {
            legacy.as_object_mut().unwrap().remove(key);
        }
        let parsed: AgentBehavior = serde_json::from_value(legacy).unwrap();
        assert!(parsed.is_valid());
        assert_eq!(parsed.max_parallel_tools, defaults.max_parallel_tools);
        assert_eq!(parsed.tool_dispatch_strategy, defaults.tool_dispatch_strategy);
        assert_eq!(parsed.overflow_prune_tool_outputs, defaults.overflow_prune_tool_outputs);
        assert_eq!(parsed.retain_recent_users_after_compaction, defaults.retain_recent_users_after_compaction);
        assert_eq!(parsed.commit_ready_summary_on_stop, defaults.commit_ready_summary_on_stop);
        assert_eq!(parsed.drain_system_mail_before_stop, defaults.drain_system_mail_before_stop);
        assert_eq!(parsed.truncated_tool_calls, defaults.truncated_tool_calls);

        for invalid in [0, 33] {
            let mut bad = AgentBehavior::from(&defaults);
            bad.max_parallel_tools = invalid;
            assert!(!bad.is_valid(), "max_parallel_tools={invalid} should be rejected");
        }
    }
}
