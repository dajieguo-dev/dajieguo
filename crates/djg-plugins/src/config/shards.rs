//! 磁盘分片定义：`Config` 的每个顶级键恰好归属一个分片文件，文件内的 TOML 键路径与旧版一致。

use std::io;

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use super::Config;
use super::sections::{
    AgentSettings, AuditSettings, ComputerSettings, Defaults, MemorySettings, NetworkSettings, NotificationSettings,
    PermissionSettings, ProviderEntry, SandboxSettings, ScheduleSettings, SkillsSettings, UiSettings,
    WorkspaceSettings, WorktreeSettings,
};

/// 5 个配置分片；数组下标即 `ConfigShard::index()`。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConfigShard {
    Models,
    Agent,
    Security,
    App,
    Ui,
}

impl ConfigShard {
    pub const ALL: [ConfigShard; 5] = [Self::Models, Self::Agent, Self::Security, Self::App, Self::Ui];

    pub fn index(self) -> usize {
        match self {
            Self::Models => 0,
            Self::Agent => 1,
            Self::Security => 2,
            Self::App => 3,
            Self::Ui => 4,
        }
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Models => "models.toml",
            Self::Agent => "agent.toml",
            Self::Security => "security.toml",
            Self::App => "app.toml",
            Self::Ui => "ui.toml",
        }
    }

    /// 供日志与审计记录使用的相对路径（不含数据目录前缀，形如 `config/models.toml`）。
    pub fn relative_path(self) -> String {
        format!("config/{}", self.file_name())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct ModelsShard {
    pub providers: IndexMap<String, ProviderEntry>,
    pub routing: djg_core::RoutingConfig,
    pub plan: djg_core::PlanModeConfig,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub routing_groups: Vec<djg_core::RoutingGroup>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<djg_core::ModelProfile>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct AgentShard {
    pub defaults: Defaults,
    pub agent: AgentSettings,
    pub memory: MemorySettings,
    pub project_compaction: IndexMap<String, djg_core::settings::ProjectCompaction>,
    pub privacy: djg_core::RedactConfig,
    pub native_compaction_models: Vec<djg_core::ModelRef>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct SecurityShard {
    pub permissions: PermissionSettings,
    pub sandbox: SandboxSettings,
    pub computer: ComputerSettings,
    pub mcp: crate::mcp::McpSettings,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct AppShard {
    pub workspace: WorkspaceSettings,
    pub schedule: ScheduleSettings,
    pub notifications: NotificationSettings,
    pub billing: crate::billing::BillingSettings,
    pub network: NetworkSettings,
    pub gateway: crate::gateway::GatewaySettings,
    pub audit: AuditSettings,
    pub worktree: WorktreeSettings,
    pub skills: SkillsSettings,
    pub storage: super::CleanupSettings,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub(crate) struct UiShard {
    pub ui: UiSettings,
}

/// 某个分片序列化/反序列化后的数据：应用时只写该分片负责的字段，绝不把缺省值覆盖到其他分片。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ShardData {
    Models(ModelsShard),
    Agent(AgentShard),
    Security(SecurityShard),
    App(AppShard),
    Ui(UiShard),
}

impl ShardData {
    pub(crate) fn from_config(id: ConfigShard, c: &Config) -> Self {
        match id {
            ConfigShard::Models => Self::Models(ModelsShard {
                providers: c.providers.clone(),
                routing: c.routing.clone(),
                plan: c.plan.clone(),
                routing_groups: c.routing_groups.clone(),
                profiles: c.profiles.clone(),
            }),
            ConfigShard::Agent => Self::Agent(AgentShard {
                defaults: c.defaults.clone(),
                agent: c.agent.clone(),
                memory: c.memory.clone(),
                project_compaction: c.project_compaction.clone(),
                privacy: c.privacy.clone(),
                native_compaction_models: c.native_compaction_models.clone(),
            }),
            ConfigShard::Security => Self::Security(SecurityShard {
                permissions: c.permissions.clone(),
                sandbox: c.sandbox.clone(),
                computer: c.computer.clone(),
                mcp: c.mcp.clone(),
            }),
            ConfigShard::App => Self::App(AppShard {
                workspace: c.workspace.clone(),
                schedule: c.schedule.clone(),
                notifications: c.notifications.clone(),
                billing: c.billing.clone(),
                network: c.network.clone(),
                gateway: c.gateway.clone(),
                audit: c.audit.clone(),
                worktree: c.worktree.clone(),
                skills: c.skills.clone(),
                storage: c.storage.clone(),
            }),
            ConfigShard::Ui => Self::Ui(UiShard { ui: c.ui.clone() }),
        }
    }

    pub(crate) fn default_for(id: ConfigShard) -> Self {
        Self::from_config(id, &Config::default())
    }

    pub(crate) fn apply_to(&self, c: &mut Config) {
        match self {
            Self::Models(s) => {
                c.providers = s.providers.clone();
                c.routing = s.routing.clone();
                c.plan = s.plan.clone();
                c.routing_groups = s.routing_groups.clone();
                c.profiles = s.profiles.clone();
            }
            Self::Agent(s) => {
                c.defaults = s.defaults.clone();
                c.agent = s.agent.clone();
                c.memory = s.memory.clone();
                c.project_compaction = s.project_compaction.clone();
                c.privacy = s.privacy.clone();
                c.native_compaction_models = s.native_compaction_models.clone();
            }
            Self::Security(s) => {
                c.permissions = s.permissions.clone();
                c.sandbox = s.sandbox.clone();
                c.computer = s.computer.clone();
                c.mcp = s.mcp.clone();
            }
            Self::App(s) => {
                c.workspace = s.workspace.clone();
                c.schedule = s.schedule.clone();
                c.notifications = s.notifications.clone();
                c.billing = s.billing.clone();
                c.network = s.network.clone();
                c.gateway = s.gateway.clone();
                c.audit = s.audit.clone();
                c.worktree = s.worktree.clone();
                c.skills = s.skills.clone();
                c.storage = s.storage.clone();
            }
            Self::Ui(s) => c.ui = s.ui.clone(),
        }
    }

    pub(crate) fn parse(id: ConfigShard, text: &str) -> Result<Self, toml_edit::de::Error> {
        match id {
            ConfigShard::Models => toml_edit::de::from_str::<ModelsShard>(text).map(Self::Models),
            ConfigShard::Agent => toml_edit::de::from_str::<AgentShard>(text).map(Self::Agent),
            ConfigShard::Security => toml_edit::de::from_str::<SecurityShard>(text).map(Self::Security),
            ConfigShard::App => toml_edit::de::from_str::<AppShard>(text).map(Self::App),
            ConfigShard::Ui => toml_edit::de::from_str::<UiShard>(text).map(Self::Ui),
        }
    }

    pub(crate) fn to_toml(&self) -> io::Result<String> {
        let result = match self {
            Self::Models(s) => toml_edit::ser::to_string_pretty(s),
            Self::Agent(s) => toml_edit::ser::to_string_pretty(s),
            Self::Security(s) => toml_edit::ser::to_string_pretty(s),
            Self::App(s) => toml_edit::ser::to_string_pretty(s),
            Self::Ui(s) => toml_edit::ser::to_string_pretty(s),
        };
        result.map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }
}

/// 对比指定分片负责的配置段，返回变化的顶级段名（不含值与密钥）。
pub(crate) fn changed_sections_in(id: ConfigShard, before: &Config, after: &Config) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut push = |key: &'static str, changed: bool| {
        if changed {
            out.push(key);
        }
    };
    match id {
        ConfigShard::Models => {
            push("providers", before.providers != after.providers);
            push("routing", before.routing != after.routing);
            push("plan", before.plan != after.plan);
            push("routing_groups", before.routing_groups != after.routing_groups);
            push("profiles", before.profiles != after.profiles);
        }
        ConfigShard::Agent => {
            push("defaults", before.defaults != after.defaults);
            push("agent", before.agent != after.agent);
            push("memory", before.memory != after.memory);
            push("project_compaction", before.project_compaction != after.project_compaction);
            push("privacy", before.privacy != after.privacy);
            push("native_compaction_models", before.native_compaction_models != after.native_compaction_models);
        }
        ConfigShard::Security => {
            push("permissions", before.permissions != after.permissions);
            push("sandbox", before.sandbox != after.sandbox);
            push("computer", before.computer != after.computer);
            push("mcp", before.mcp != after.mcp);
        }
        ConfigShard::App => {
            push("workspace", before.workspace != after.workspace);
            push("schedule", before.schedule != after.schedule);
            push("notifications", before.notifications != after.notifications);
            push("billing", before.billing != after.billing);
            push("network", before.network != after.network);
            push("gateway", before.gateway != after.gateway);
            push("audit", before.audit != after.audit);
            push("worktree", before.worktree != after.worktree);
            push("skills", before.skills != after.skills);
            push("storage", before.storage != after.storage);
        }
        ConfigShard::Ui => {
            push("ui", before.ui != after.ui);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::AgentRole;

    fn populated_config() -> Config {
        let mut c = Config {
            providers: IndexMap::from([(
                "deepseek".to_string(),
                ProviderEntry {
                    name: Some("DeepSeek".into()),
                    base_url: Some("https://api.deepseek.com".into()),
                    headers: IndexMap::from([("X-Team".into(), "alpha".into())]),
                    model_headers: IndexMap::from([(
                        "deepseek-v4-pro".into(),
                        IndexMap::from([("X-Trace".into(), "1".into())]),
                    )]),
                    models: vec![djg_core::ModelInfo::new("deepseek-v4-pro")],
                    ..Default::default()
                },
            )]),
            routing: djg_core::RoutingConfig {
                enabled: true,
                revision: 2,
                rules: vec![djg_core::routing::RouteRule {
                    kind: djg_core::routing::TaskKind::Plan,
                    reasoning_effort: Some(djg_core::ReasoningEffort::Max),
                    models: vec![djg_core::ModelRef::new("deepseek", "deepseek-v4-pro")],
                }],
            },
            routing_groups: vec![djg_core::RoutingGroup {
                id: "daily".into(),
                name: "日常组".into(),
                ..Default::default()
            }],
            profiles: vec![djg_core::ModelProfile { id: "fast".into(), name: "快速".into(), ..Default::default() }],
            native_compaction_models: vec![djg_core::ModelRef::new("deepseek", "deepseek-v4-flash")],
            ..Default::default()
        };
        c.defaults.provider = Some("deepseek".into());
        c.defaults.model = Some("deepseek-v4-pro".into());
        c.defaults.permission_mode = djg_core::PermissionMode::AutoEdit;
        c.agent.custom_instructions = "中文回复".into();
        c.agent.roles.push(AgentRole { id: "mine".into(), name: "我的角色".into(), ..Default::default() });
        c.project_compaction.insert(
            "proj-1".into(),
            djg_core::settings::ProjectCompaction { automatic: Some(false), ..Default::default() },
        );
        c.memory.global_cloud = true;
        c.privacy.enabled = true;
        c.permissions.allow.push("bash:cargo test".into());
        c.sandbox.network_access = false;
        c.computer.enabled = true;
        c.mcp.enabled = true;
        c.workspace.default_dir = Some("/tmp/ws".into());
        c.schedule.keep_running = false;
        c.notifications.system = true;
        c.billing.mappings.push(crate::billing::PriceMapping {
            provider_id: "deepseek".into(),
            model_id: "deepseek-v4-pro".into(),
            source: "deepseek/deepseek-chat".into(),
        });
        c.network.proxy = Some("http://127.0.0.1:7890".into());
        c.audit.enabled = true;
        c.worktree.enabled = false;
        c.skills.disabled = vec!["demo".into()];
        c.storage.archived_days = 180;
        c.ui.theme = "dark".into();
        c.ui.sidebar_width = Some(310);
        c.routing.enabled = true;
        c.plan.auto_switch = false;
        c
    }

    #[test]
    fn 分片顶级键互不重叠且完整覆盖_config_的顶级键() {
        let cfg = populated_config();
        let full_doc: toml_edit::DocumentMut = toml_edit::ser::to_string(&cfg).unwrap().parse().unwrap();
        let expected_keys: Vec<String> = full_doc.iter().map(|(k, _)| k.to_string()).collect();
        assert_eq!(expected_keys.len(), 26, "顶级键数量应与 Config 字段数一致：{expected_keys:?}");

        let mut seen = Vec::new();
        for id in ConfigShard::ALL {
            let data = ShardData::from_config(id, &cfg);
            let doc: toml_edit::DocumentMut = data.to_toml().unwrap().parse().unwrap();
            for (k, _) in doc.iter() {
                assert!(!seen.contains(&k.to_string()), "顶级键 {k} 被重复写进多个分片");
                seen.push(k.to_string());
            }
        }
        for key in expected_keys {
            assert!(seen.contains(&key), "顶级键 {key} 没有归属任何分片");
        }
        assert_eq!(seen.len(), 26);
    }

    #[test]
    fn 各分片序列化再合并后与原始_config_完全一致() {
        let cfg = populated_config();
        let mut rebuilt = Config::default();
        for id in ConfigShard::ALL {
            let data = ShardData::from_config(id, &cfg);
            let parsed = ShardData::parse(id, &data.to_toml().unwrap()).unwrap();
            parsed.apply_to(&mut rebuilt);
        }
        assert_eq!(rebuilt, cfg);
        let models_toml = ShardData::from_config(ConfigShard::Models, &cfg).to_toml().unwrap();
        for expected in [
            "[providers.deepseek]",
            "[[providers.deepseek.models]]",
            "[[routing.rules]]",
            "[[routing_groups]]",
            "[[profiles]]",
        ] {
            assert!(models_toml.contains(expected), "models.toml 缺少 {expected}:\n{models_toml}");
        }

        let mut default_rebuilt = Config::default();
        for id in ConfigShard::ALL {
            let data = ShardData::default_for(id);
            ShardData::parse(id, &data.to_toml().unwrap()).unwrap().apply_to(&mut default_rebuilt);
        }
        assert_eq!(default_rebuilt, Config::default());
    }

    #[test]
    fn 分片内变更段名覆盖该分片全部顶级键() {
        let before = Config::default();
        for id in ConfigShard::ALL {
            let mut after = before.clone();
            match id {
                ConfigShard::Models => {
                    after.providers.insert("p".into(), ProviderEntry::default());
                    after.routing.enabled = true;
                    after.plan.auto_switch = false;
                    after.routing_groups.push(djg_core::RoutingGroup { id: "g".into(), ..Default::default() });
                    after.profiles.push(djg_core::ModelProfile { id: "p".into(), ..Default::default() });
                }
                ConfigShard::Agent => {
                    after.defaults.model = Some("m".into());
                    after.agent.max_steps = 123;
                    after.memory.global_enabled = false;
                    after.project_compaction.insert("k".into(), djg_core::settings::ProjectCompaction::default());
                    after.privacy.enabled = true;
                    after.native_compaction_models.push(djg_core::ModelRef::new("p", "m"));
                }
                ConfigShard::Security => {
                    after.permissions.allow.push("bash:ls".into());
                    after.sandbox.network_access = false;
                    after.computer.enabled = true;
                    after.mcp.enabled = true;
                }
                ConfigShard::App => {
                    after.workspace.default_dir = Some("/tmp".into());
                    after.schedule.keep_running = false;
                    after.notifications.system = true;
                    after.billing.mappings.push(crate::billing::PriceMapping {
                        provider_id: "p".into(),
                        model_id: "m".into(),
                        source: "p/m".into(),
                    });
                    after.network.proxy = Some("http://127.0.0.1:1".into());
                    after.audit.enabled = true;
                    after.worktree.enabled = false;
                    after.skills.disabled.push("x".into());
                    after.storage.archived_days = 180;
                }
                ConfigShard::Ui => after.ui.theme = "dark".into(),
            }
            let keys = changed_sections_in(id, &before, &after);
            assert!(!keys.is_empty());
            let other_keys: Vec<&str> = ConfigShard::ALL
                .iter()
                .filter(|other| **other != id)
                .flat_map(|other| changed_sections_in(*other, &before, &after))
                .collect();
            assert!(other_keys.is_empty(), "{id:?} 的变化泄漏到了其他分片的变更段名：{other_keys:?}");
        }
    }
}
