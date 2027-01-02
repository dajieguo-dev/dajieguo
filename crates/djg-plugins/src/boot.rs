//! 默认组装：把引擎与内置插件拼成一个可用的 `Harness`。

use std::sync::Arc;

use djg_computer::ComputerHost;
use djg_core::Harness;

use crate::config::ConfigStore;
use crate::paths::AppPaths;
use crate::permission::PermissionHook;
use crate::scheduler::Scheduler;
use crate::skills::FsSkillCatalog;
use crate::{AppPlugins, Services, default_plugins, shell_env};

/// 组装好的应用内核。
#[derive(Clone)]
pub struct App {
    pub harness: Harness,
    /// 演示或定制宿主可不加载社区插件。
    pub community: Option<Arc<crate::community::Center>>,
    pub config: Arc<ConfigStore>,
    pub paths: AppPaths,
    /// 电脑操作辅助进程的客户端（设置页的授权、状态也走它）。
    pub computer: Arc<ComputerHost>,
    /// 内置浏览器的后端注册表（桌面端窗口启动后挂载 `wry` 后端）。
    pub browser: Arc<crate::browser::BrowserHost>,
    /// 定时任务。组装好以后不会自己运行，桌面应用要调用 `schedules.start()`。
    pub schedules: Scheduler,
    /// 工作流模板库：内置的加上用户自己的。
    pub templates: Arc<crate::templates::TemplateStore>,
    pub billing: Arc<crate::billing::BillingLedger>,
    /// 自动模型价格库（models.dev 快照 + 关键词匹配 + 后台更新）。
    pub prices: Arc<crate::pricing::PriceCatalog>,
    /// 工作台状态库：项目身份、运行记录、请求账本。
    pub workbench: Arc<crate::workbench::Workbench>,
    /// 权限判断；界面用它把当前的权限边界解释成能力摘要。
    pub permissions: Arc<PermissionHook>,
    /// MCP 外部服务：设置页看状态、重启，退出时停掉它们都走它。
    pub mcp: Arc<crate::mcp::McpHost>,
    /// 本地模型 API 网关：默认关闭，开启后供其他软件调用本软件配置的模型。
    pub gateway: Arc<crate::gateway::GatewayHost>,
    /// 网络访问监控记录器（默认关闭，开启后记录全部网络请求）。
    pub netlog: Arc<crate::netlog::NetworkLog>,
    /// 运行操作审计记录器（默认关闭，开启后记录工具调用、权限审批、配置变更与系统事件）。
    pub auditlog: Arc<crate::auditlog::AuditLog>,
    /// 技能目录索引（供设置页修改或同步后立即刷新缓存）。
    pub skills: Arc<FsSkillCatalog>,
    /// 可选的账号与配置同步服务（组装后不自动联网，桌面端 main 里调 `start()`）。
    pub sync: Arc<crate::sync::SyncService>,
}

pub fn boot(rt: tokio::runtime::Handle) -> App {
    boot_at(AppPaths::discover(), rt)
}

pub fn boot_at(paths: AppPaths, rt: tokio::runtime::Handle) -> App {
    boot_with_plugins(paths, rt, default_plugins()).expect("invalid built-in plugins")
}

/// 定制宿主入口。先验证依赖，所有插件成功后才启动记录器与 MCP。
pub fn boot_with_plugins(paths: AppPaths, rt: tokio::runtime::Handle, plugins: AppPlugins) -> djg_core::Result<App> {
    plugins.order()?;
    if let Err(e) = paths.ensure() {
        log::warn!("无法创建数据目录 {}：{e}", paths.home.display());
    }
    #[cfg(unix)]
    {
        let paths = paths.clone();
        rt.spawn_blocking(move || crate::browser::session_data::finish_retirements(&paths));
    }
    let config = ConfigStore::open(paths.clone());
    let workbench = crate::workbench::Workbench::open(&paths);
    let mcp = crate::mcp::McpHost::new(config.clone(), workbench.clone(), paths.clone(), rt.clone());
    let builder = Harness::builder(rt.clone());
    // 预算提醒记下来时要告诉界面，所以账本得先拿到事件总线
    let prices = crate::pricing::PriceCatalog::open_with_cache(paths.home.join("model-prices-cache.json"), rt.clone());
    let billing = Arc::new(
        crate::billing::BillingLedger::new(config.clone(), workbench.clone())
            .with_bus(builder.bus())
            .with_price_catalog(prices.clone()),
    );
    let skills = Arc::new(FsSkillCatalog::with_config(paths.clone(), config.clone()));
    let computer = Arc::new(ComputerHost::new(paths.computer_dir(), env!("CARGO_PKG_VERSION")));
    let browser = Arc::new(crate::browser::BrowserHost::new(paths.browser_dir()));
    let mut services = Services {
        paths: paths.clone(),
        config: config.clone(),
        workbench: workbench.clone(),
        skills: skills.clone(),
        computer: computer.clone(),
        browser: browser.clone(),
        mcp: mcp.clone(),
        community: None,
        policies: vec![],
    };
    let builder = plugins.install(builder, &mut services)?;
    // 宿主最后绑定账本、权限版本及唯一审批钩子，避免可选组件覆盖强制边界。
    let mut permissions = PermissionHook::new(config.clone()).with_policies(services.policies);
    if builder.has_tool_source(&(mcp.clone() as Arc<dyn djg_core::ToolSource>)) {
        permissions = permissions.with_mcp(mcp.clone());
    }
    let permissions = Arc::new(permissions);
    let mut builder = builder.ledger(billing.clone()).policy(permissions.clone());
    builder.hook(permissions.clone());
    let harness = builder.try_build()?;
    shell_env::prewarm();

    crate::apply_locale(&config.get());
    let netlog = crate::netlog::NetworkLog::new(config.clone(), &paths);
    netlog.install_global();
    // 启动时按当前配置清理一次过期/超量监控记录
    let _ = netlog.prune();
    let auditlog = crate::auditlog::AuditLog::new(config.clone(), &paths);
    auditlog.install_global();
    let _ = auditlog.prune();
    crate::workbench::runs::spawn_recorder(harness.clone(), workbench.clone(), config.clone());
    crate::auditlog::spawn_recorder(harness.clone(), auditlog.clone());
    let schedules = Scheduler::new(harness.clone(), config.clone(), workbench.clone());
    let templates = crate::templates::TemplateStore::open(&paths);
    let sync = crate::sync::SyncService::new(
        paths.clone(),
        config.clone(),
        templates.clone(),
        workbench.clone(),
        rt.clone(),
        crate::sync::account_base_url(),
    );
    {
        let catalog = skills.clone();
        sync.set_skills_invalidate(std::sync::Arc::new(move || catalog.invalidate()));
    }
    let gateway =
        crate::gateway::GatewayHost::new(harness.clone(), config.clone(), billing.clone(), &paths, rt.clone());
    // 开着的服务现在就启动；总开关默认关，什么都不会发生
    if permissions.has_mcp() {
        mcp.reconcile();
    }
    gateway.reconcile();
    Ok(App {
        community: services.community,
        harness,
        config,
        paths,
        computer,
        browser,
        schedules,
        templates,
        billing,
        workbench,
        permissions,
        mcp,
        gateway,
        netlog,
        auditlog,
        prices,
        skills,
        sync,
    })
}

/// stdio 预览会话落盘到 `sessions_dir()`，支持进程重启后恢复历史与终态。
/// 复用接收方、模型、权限和账本，不注册工具、工作区提示、外部服务或桌面生命周期任务。
pub fn headless(paths: AppPaths, rt: tokio::runtime::Handle) -> djg_core::Result<Harness> {
    paths.ensure().map_err(|e| djg_core::Error::msg(e.to_string()))?;
    let store =
        crate::store_jsonl::JsonlStore::new(paths.sessions_dir()).map_err(|e| djg_core::Error::msg(e.to_string()))?;
    let config = ConfigStore::open(paths.clone());
    let workbench = crate::workbench::Workbench::open(&paths);
    let permissions = Arc::new(PermissionHook::new(config.clone()));
    let b = Harness::builder(rt).store(Arc::new(store));
    let billing = crate::billing::BillingLedger::new(config.clone(), workbench.clone())
        .with_bus(b.bus())
        .with_price_catalog(crate::pricing::PriceCatalog::bundled());
    let settings = config.clone();
    let mut b = b
        .providers(config.clone())
        .project_models(workbench)
        .policy(permissions.clone())
        .ledger(Arc::new(billing))
        .settings(move || {
            let mut s = settings.runtime_settings();
            s.auto_title = false;
            s
        });
    b.hook(permissions);
    b.adapter(Arc::new(crate::openai_chat::OpenAiChat::new(config.clone())));
    b.adapter(Arc::new(crate::openai_responses::OpenAiResponses::new(config.clone())));
    b.adapter(Arc::new(crate::anthropic::Anthropic::new(config.clone())));
    b.adapter(Arc::new(crate::gemini::Gemini::new(config)));
    b.try_build()
}
