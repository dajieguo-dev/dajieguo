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
