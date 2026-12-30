//! 桌面和 CLI 的默认插件组。宿主资源属于一次启动，插件不保存在全局变量里。
use std::sync::Arc;

use djg_computer::ComputerHost;
use djg_core::{Error, Result};

use crate::permission::PermissionPolicy;
use crate::{AppPaths, ConfigStore, prompts, tools};

pub type AppPlugin = djg_core::Plugin<Services>;
pub type AppPlugins = djg_core::PluginSet<Services>;

/// 只在组装时传入。宿主使用相同实例连接界面、工具和配置热更新。
pub struct Services {
    pub paths: AppPaths,
    pub config: Arc<ConfigStore>,
    pub workbench: Arc<crate::workbench::Workbench>,
    pub skills: Arc<crate::skills::FsSkillCatalog>,
    pub computer: Arc<ComputerHost>,
    pub browser: Arc<crate::browser::BrowserHost>,
    pub mcp: Arc<crate::mcp::McpHost>,
    pub(crate) community: Option<Arc<crate::community::Center>>,
    pub(crate) policies: Vec<Arc<dyn PermissionPolicy>>,
}

impl Services {
    pub fn restrict(&mut self, policy: Arc<dyn PermissionPolicy>) -> Result<()> {
        let id = policy.id();
        if id.trim().is_empty() || id.trim() != id || self.policies.iter().any(|p| p.id() == id) {
            return Err(Error::msg(::djg_l10n::t!("组件名称无效或重复：{} / {}", "policy", id)));
        }
        self.policies.push(policy);
        Ok(())
    }
}

/// 默认组件按原顺序安装。独立协议、工具组和工作台数据源可按名字显式替换。
pub fn default_plugins() -> AppPlugins {
    let mut set = AppPlugins::default();
    let mut add = |p| set.add(p).expect("duplicate built-in plugin");
    add(AppPlugin::new("sessions", |b, s| match crate::store_jsonl::JsonlStore::new(s.paths.sessions_dir()) {
        Ok(store) => Ok(b.store(Arc::new(store))),
        Err(e) => {
            log::error!("无法打开会话存储，本次运行的会话不会被保存：{e}");
            Ok(b.store(Arc::new(djg_core::store::MemoryStore::default())))
        }
    }));
    add(AppPlugin::new("sandbox", |b, s| Ok(b.sandbox(crate::sandbox::detect_sandbox(s.paths.home.clone())))));
    add(AppPlugin::new("settings", |b, s| {
        let config = s.config.clone();
        Ok(b.settings(move || config.runtime_settings()))
    }));
    add(AppPlugin::new("providers", |b, s| Ok(b.providers(s.config.clone()))));
    add(AppPlugin::new("roles", |b, s| Ok(b.roles(s.config.clone()))));
    add(AppPlugin::new("skills", |b, s| Ok(b.skills(s.skills.clone()))));
    add(AppPlugin::new("project.models", |b, s| Ok(b.project_models(s.workbench.clone()))));
    add(AppPlugin::new("project.context", |b, s| Ok(b.project_context(s.workbench.clone()))));
    add(AppPlugin::new("workspace", |b, s| Ok(b.workspaces(s.workbench.clone()))).requires(&["project.context"]));
    add(AppPlugin::new("project.memory", |b, s| {
        Ok(b.project_memory(Arc::new(crate::workbench::memory::ProjectMemorySource::new(
            s.workbench.clone(),
            s.config.clone(),
        ))))
    }));
    add(AppPlugin::new("project.compaction", |b, s| {
        let config = s.config.clone();
        Ok(b.project_compaction(move |project| config.get().project_compaction.get(project).cloned()))
    }));
    add(AppPlugin::new("history.comparisons", |b, s| Ok(b.comparison_store(s.workbench.clone()))));
    add(AppPlugin::new("history.search", |b, s| Ok(b.message_search(s.workbench.clone()))).requires(&["sessions"]));
    add(AppPlugin::new("image.cache", |b, s| {
        Ok(b.image_support_cache(Arc::new(djg_core::ImageSupportCache::open(s.paths.image_support_cache_file()))))
    }));
    add(AppPlugin::new("llm.openai-chat", |mut b, s| {
        b.adapter(Arc::new(crate::openai_chat::OpenAiChat::new(s.config.clone())));
        Ok(b)
    }));
    add(AppPlugin::new("llm.openai-responses", |mut b, s| {
        b.adapter(Arc::new(crate::openai_responses::OpenAiResponses::new(s.config.clone())));
        Ok(b)
    }));
    add(AppPlugin::new("llm.anthropic", |mut b, s| {
        b.adapter(Arc::new(crate::anthropic::Anthropic::new(s.config.clone())));
        Ok(b)
    }));
    add(AppPlugin::new("llm.gemini", |mut b, s| {
        b.adapter(Arc::new(crate::gemini::Gemini::new(s.config.clone())));
        Ok(b)
    }));
    for &(id, register) in tools::GROUPS {
        let plugin = AppPlugin::new(id, move |mut b, s| {
            register(&mut b, &tools::Resources::from(&*s));
            Ok(b)
        });
        add(if id == "tools.shell" { plugin.requires(&["sandbox"]) } else { plugin });
    }
    add(AppPlugin::new("mcp", |mut b, s| {
        b.tool_source(s.mcp.clone());
        Ok(b)
    }));
    add(AppPlugin::new("prompts", |mut b, s| {
        prompts::register(&mut b, s.config.clone(), s.paths.clone());
        Ok(b)
    }));
    add(AppPlugin::new("community", |b, s| {
        let center = crate::community::Center::open(&s.paths);
        let b = center.register(b);
        s.community = Some(center);
        Ok(b)
    }));
    set
}
