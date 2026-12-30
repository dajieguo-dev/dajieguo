//! 用公开 API 组装定制内核，确保可扩展组件与宿主的强制策略同时生效。
use std::sync::Arc;

use djg_core::store::MemoryStore;
use djg_core::{Harness, Hook, PermissionMode, PromptContext, PromptSection, ToolMode};
use djg_plugins::permission::ToolRules;
use djg_plugins::{AppPaths, AppPlugin, boot_with_plugins, default_plugins};

struct Note;
impl PromptSection for Note {
    fn id(&self) -> &str {
        "identity"
    }
    fn order(&self) -> i32 {
        10
    }
    fn render(&self, _: &PromptContext<'_>) -> Option<String> {
        Some("isolated-test".into())
    }
}

struct Collision;
impl Hook for Collision {
    fn name(&self) -> &str {
        "permission"
    }
}

#[tokio::test]
async fn 公开接口可以替换存储和提示片段_移除协议_收窄父子任务的工具() {
    let dir = std::env::temp_dir().join(djg_core::new_id());
    let mut plugins = default_plugins();
    plugins.replace(AppPlugin::new("sessions", |b, _| Ok(b.store(Arc::new(MemoryStore::default()))))).unwrap();
    plugins.remove("llm.gemini").unwrap();
    plugins.replace(AppPlugin::new("mcp", |b, _| Ok(b))).unwrap();
    plugins.remove("tools.shell").unwrap();
    plugins.remove("tools.office").unwrap();
    plugins
        .add(
            AppPlugin::new("note", |mut b, _| {
                b.replace_section(Arc::new(Note))?;
                Ok(b)
            })
            .requires(&["prompts"]),
        )
        .unwrap();
    plugins
        .add(
            ToolRules {
                only: Some(["read".to_string(), "edit".to_string()].into()),
                deny: ["edit".to_string()].into(),
                ..Default::default()
            }
            .plugin(),
        )
        .unwrap();
    let expected = plugins.order().unwrap();
    let app = boot_with_plugins(AppPaths::at(dir.clone()), tokio::runtime::Handle::current(), plugins).unwrap();
    let h = &app.harness;
    assert_eq!(h.plugins(), expected);
    assert!(!app.permissions.has_mcp());
    assert!(h.tools().get("bash").is_none());
    assert!(h.tools().get("office_read").is_none());
    assert_eq!(h.protocols(), ["anthropic", "openai-chat", "openai-responses"]);
    assert_eq!(h.hooks().iter().filter(|hook| hook.name() == "permission").count(), 1);
    let root = h.new_session(dir.clone()).unwrap();
    let mut meta = root.meta();
    let child = h.create_child_session(&meta, "call", "child".into(), "general", PermissionMode::Auto).unwrap();
    for m in [&meta, &child.meta()] {
        assert_eq!(h.visible_tools(m).iter().map(|t| t.name()).collect::<Vec<_>>(), ["read"]);
        assert!(!h.tool_visible(&*h.tools().get("edit").unwrap(), m));
    }
    meta.tool_mode = ToolMode::Chat;
    assert!(h.visible_tools(&meta).is_empty());
    assert!(h.build_system_prompt(&meta, &djg_core::ModelRef::new("demo", "demo")).contains("isolated-test"));
    drop(child);
    drop(root);
    h.shutdown();
    drop(app);
    tokio::task::yield_now().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn 同名注册不再静默替换且禁止覆盖权限钩子() {
    let mut b = Harness::builder(tokio::runtime::Handle::current());
    b.section(Arc::new(Note)).section(Arc::new(Note));
    assert!(b.try_build().is_err());
    let mut plugins = default_plugins();
    plugins
        .add(AppPlugin::new("collision", |mut b, _| {
            b.hook(Arc::new(Collision));
            Ok(b)
        }))
        .unwrap();
    let dir = std::env::temp_dir().join(djg_core::new_id());
    let result = boot_with_plugins(AppPaths::at(dir.clone()), tokio::runtime::Handle::current(), plugins);
    assert!(result.is_err_and(|error| error.to_string().contains("permission")));
    std::fs::remove_dir_all(dir).unwrap();
}

struct NativeDriver;

#[async_trait::async_trait]
impl djg_core::AgentDriver for NativeDriver {
    fn id(&self) -> &str {
        "inspect"
    }
    async fn advance(
        &self,
        request: djg_core::protocol::DriverRequest,
    ) -> Result<djg_core::protocol::Transition, djg_core::protocol::DriverError> {
        use djg_core::protocol::*;
        let DriverEvent::Started { tools, .. } = request.event else { return Err(DriverError::InvalidState) };
        let names = tools.into_iter().map(|t| t.identity.name).collect::<Vec<_>>();
        Ok(Transition { state: serde_json::Value::Null, action: HostAction::Finish { text: Some(names.join(",")) } })
    }
}

struct Composite;
#[async_trait::async_trait]
impl djg_core::Tool for Composite {
    fn name(&self) -> &str {
        "composite"
    }
    fn kind(&self) -> djg_core::ToolKind {
        djg_core::ToolKind::Read
    }
    fn extra_effects(&self) -> &[djg_core::ToolEffect] {
        &[djg_core::ToolEffect::Execute]
    }
    fn description(&self) -> String {
        "test".into()
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    async fn execute(&self, _: serde_json::Value, _: djg_core::ToolContext) -> djg_core::ToolOutput {
        panic!("unexpected call")
    }
}

#[tokio::test]
async fn 完整驱动与社区策略共享可见工具和热切换边界() {
    use djg_plugins::community::Action;
    let dir = std::env::temp_dir().join(djg_core::new_id());
    let mut plugins = default_plugins();
    plugins
        .add(AppPlugin::new("native", |mut b, _| {
            b.tool(Arc::new(Composite));
            Ok(b.agent_driver(Arc::new(NativeDriver)))
        }))
        .unwrap();
    let app = boot_with_plugins(AppPaths::at(dir.clone()), tokio::runtime::Handle::current(), plugins).unwrap();
    let center = app.community.as_ref().unwrap();
    let h = &app.harness;
    let session = h.new_session(dir.clone()).unwrap();
    center.apply(&center.snapshot(), Action::Enable, "evidence").unwrap();
    for (action, visible) in [(Action::Enable, false), (Action::Disable, true)] {
        center.apply(&center.snapshot(), action, "no-exec").unwrap();
        h.send_message(&session.id, vec![djg_core::Part::text("inspect")], djg_core::SendMode::Queue).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), h.agent(&session).wait_idle()).await.unwrap();
        let reply = session
            .with_events(|events| {
                events.iter().rev().find_map(|e| match &e.kind {
                    djg_core::EventKind::AssistantMessage { text, .. } => Some(text.clone()),
                    _ => None,
                })
            })
            .unwrap();
        assert!(reply.split(',').any(|name| name == "read"));
        for tool in ["bash", "composite"] {
            assert_eq!(reply.split(',').any(|name| name == tool), visible, "{tool}");
        }
    }
    h.shutdown();
    drop(session);
    drop(app);
    tokio::task::yield_now().await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn 审查配置在父子会话都限制工具和运行上限() {
    let dir = std::env::temp_dir().join(djg_core::new_id());
    let mut plugins = default_plugins();
    plugins
        .replace(AppPlugin::new("settings", |b, _| {
            Ok(b.settings(|| djg_core::RuntimeSettings { max_steps: 2, max_parallel_tools: 8, ..Default::default() }))
        }))
        .unwrap();
    let mut profile = djg_core::HarnessProfile::builtin_reviewer();
    profile.max_steps = Some(3);
    profile.max_parallel_tools = Some(1);
    djg_plugins::plugins::configure_profile(&mut plugins, profile).unwrap();
    let app = boot_with_plugins(AppPaths::at(dir.clone()), tokio::runtime::Handle::current(), plugins).unwrap();
    let h = &app.harness;
    assert_eq!(h.agent_driver().unwrap().id(), "reviewer");
    let root = h.new_session(dir.clone()).unwrap();
    let child = h.create_child_session(&root.meta(), "call", "child".into(), "general", PermissionMode::Auto).unwrap();
    for meta in [root.meta(), child.meta()] {
        assert_eq!(h.settings_for(&meta).max_steps, 2);
        assert_eq!(h.settings_for(&meta).max_parallel_tools, 1);
        assert!(!h.tool_visible(&*h.tools().get("edit").unwrap(), &meta));
    }
    h.shutdown();
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}
