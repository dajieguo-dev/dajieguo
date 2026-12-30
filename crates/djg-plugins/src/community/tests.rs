use super::*;
use async_trait::async_trait;
use djg_core::plugin::Workflow;
use djg_core::{
    ChunkStream, FinishReason, Harness, LlmAdapter, LlmError, LlmRequest, ModelRef, Part, PermissionMode,
    ProviderConfig, ProviderDirectory, RuntimeSettings, SendMode, StreamChunk, ToolMode,
};
use serde_json::json;

struct Rig {
    paths: AppPaths,
    center: Arc<Center>,
}

impl Rig {
    fn new() -> Self {
        let paths = AppPaths::at(std::env::temp_dir().join(djg_core::new_id()));
        let center = Center::open(&paths);
        Self { paths, center }
    }

    fn apply(&self, action: Action, id: &str) {
        self.center.apply(&self.center.snapshot(), action, id).unwrap();
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.paths.home);
    }
}

#[test]
fn 清单必须完整无重复且相同版本内容不可变() {
    let rig = Rig::new();
    let original = rig.center.snapshot();
    let catalog = Catalog::parse(BUNDLED).unwrap();
    for case in 0..7 {
        let mut invalid = catalog.clone();
        match case {
            0 => invalid.schema += 1,
            1 => invalid.plugins.push(invalid.plugins[0].clone()),
            2 => invalid.plugins[0].sha256.clear(),
            3 => invalid.plugins[0].prompts.clear(),
            4 => invalid.plugins[0].name.push('!'),
            5 => {
                invalid.plugins[0].wasm = STANDARD.encode(b"not wasm");
                invalid.plugins[0].sha256 = djg_core::sha256_hex(b"not wasm");
            }
            _ => invalid.plugins[0].id = "../other".into(),
        }
        assert!(rig.center.import_catalog(&original, &serde_json::to_vec(&invalid).unwrap()).is_err());
    }
    assert!(rig.center.import_catalog(&original, &vec![0; MAX_CATALOG + 1]).is_err());
    assert!(Arc::ptr_eq(&original, &rig.center.snapshot()));
}

#[tokio::test]
async fn 更新先预检再切换_在途回合保留快照_重启可回退() {
    let rig = Rig::new();
    rig.apply(Action::Enable, "codex");
    let live = &rig.center.live;
    let h = rig.center.register(Harness::builder(tokio::runtime::Handle::current())).build();
    let meta = h.new_session(rig.paths.home.clone()).unwrap().meta();
    let active = live.begin(&meta);
    assert_eq!(live.limits(&meta).parallel, Some(6));
    active.after_tools(false, false, true);
    assert_eq!(live.limits(&meta).parallel, Some(2));
    active.after_tools(true, false, false);
    assert_eq!(live.limits(&meta).parallel, Some(1));
    let mut catalog = Catalog::parse(BUNDLED).unwrap();
    let mut replacement = catalog.plugins.iter().find(|p| p.id == "dsh").unwrap().clone();
    replacement.id = "codex".into();
    replacement.version = [1, 0, 1];
    catalog.plugins[0] = replacement;
    let shown = rig.center.snapshot();
    rig.center.import_catalog(&shown, &serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert_eq!(rig.center.snapshot().active().unwrap().version, [1, 0, 0]);
    assert!(rig.center.apply(&shown, Action::Update, "codex").is_err());
    rig.apply(Action::Update, "codex");
    assert_eq!(live.limits(&meta).parallel, Some(1));
    drop(active);
    assert_eq!(live.limits(&meta).parallel, Some(3));
    let restarted = Center::open(&rig.paths);
    assert_eq!(restarted.live.limits(&meta).output_chars, Some(8192));
    restarted.apply(&restarted.snapshot(), Action::Rollback, "codex").unwrap();
    assert_eq!(restarted.live.limits(&meta).parallel, Some(6));
    assert!(rig.center.apply(&rig.center.snapshot(), Action::Default, "").is_err());
    rig.center.reload().unwrap();
    assert_eq!(live.limits(&meta).parallel, Some(6));
}

#[tokio::test]
async fn 工具限制与默认权限取交集_父子共享版本_可以恢复() {
    let rig = Rig::new();
    let app = crate::boot_at(rig.paths.clone(), tokio::runtime::Handle::current());
    let center = app.community.as_ref().unwrap();
    let h = &app.harness;
    let mut meta = h.new_session(rig.paths.home.clone()).unwrap().meta();
    meta.tool_mode = ToolMode::Full;
    let visible = |name: &str| h.visible_tools(&meta).iter().any(|t| t.name() == name);
    assert!(visible("grep") && visible("bash"));
    for id in ["pi", "evidence", "no-exec"] {
        center.apply(&center.snapshot(), Action::Enable, id).unwrap();
    }
    assert!(visible("read") && !visible("grep") && !visible("bash"));
    assert!(h.build_system_prompt(&meta, &ModelRef::new("demo", "demo")).contains("Report what you verified"));
    let turn = center.live.begin(&meta);
    center.apply(&center.snapshot(), Action::Enable, "dsh").unwrap();
    center.apply(&center.snapshot(), Action::Disable, "no-exec").unwrap();
    let child = h.create_child_session(&meta, "call", "child".into(), "general", PermissionMode::Ask).unwrap().meta();
    let child_turn = center.live.begin(&child);
    drop(turn);
    assert!(visible("grep") && visible("bash"));
    assert!(!h.tool_visible(h.tools().get("bash").unwrap().as_ref(), &child));
    drop(child_turn);
    let next = center.live.begin(&meta);
    next.after_tools(false, true, false);
    assert_eq!(h.settings_for(&meta).tool_output_limit, 2048);
    drop(next);
    center.apply(&center.snapshot(), Action::Default, "").unwrap();
    assert!(center.snapshot().installed.iter().all(|i| !i.enabled));
    center.apply(&center.snapshot(), Action::Remove, "pi").unwrap();
    assert!(center.snapshot().local("pi").is_none());
    meta.tool_mode = ToolMode::Chat;
    assert!(h.visible_tools(&meta).is_empty());
    h.shutdown();
}

#[tokio::test]
async fn 桌面监听其他进程的切换并通知界面() {
    let rig = Rig::new();
    let desktop = Center::open(&rig.paths);
    let mut updates = desktop.subscribe();
    let task = tokio::spawn(Center::monitor(Arc::downgrade(&desktop)));
    for id in ["codex", "dsh"] {
        rig.apply(Action::Enable, id);
        tokio::time::timeout(Duration::from_secs(5), updates.changed()).await.unwrap().unwrap();
        assert_eq!(desktop.snapshot().active().unwrap().id, id);
    }
    drop(desktop);
    tokio::time::timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
}

#[test]
fn 损坏文件保留到明确恢复() {
    let rig = Rig::new();
    rig.apply(Action::Enable, "no-exec");
    let dir = rig.paths.home.join("plugins");
    std::fs::write(dir.join("state.json"), b"{").unwrap();
    assert!(rig.center.reload().is_err());
    assert!(rig.center.snapshot().local("no-exec").unwrap().enabled);
    let restarted = Center::open(&rig.paths);
    assert!(restarted.problem().is_some());
    assert!(restarted.apply(&restarted.snapshot(), Action::Enable, "pi").is_err());
    restarted.recover().unwrap();
    assert!(restarted.problem().is_none());
    assert!(std::fs::read_dir(dir).unwrap().flatten().any(|f| f.path().extension().is_some_and(|e| e == "bad")));
}

// 在模型第一步返回前切换，验证后续工具执行和第二次请求均使用旧版本。
struct Replay {
    center: Arc<Center>,
    systems: Mutex<Vec<String>>,
}

impl ProviderDirectory for Replay {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(
                json!({"id":"test","name":"test","protocol":"local","base_url":"local","models":[{"id":"test"}]}),
            )
            .unwrap(),
        ]
    }
}

#[async_trait]
impl LlmAdapter for Replay {
    fn protocol(&self) -> &str {
        "local"
    }
    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        let mut systems = self.systems.lock();
        systems.push(request.system);
        let chunks = if systems.len() == 1 {
            self.center.apply(&self.center.snapshot(), Action::Enable, "pi").unwrap();
            vec![
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some("miss".into()),
                    name: Some("missing".into()),
                    arguments: "{}".into(),
                },
                StreamChunk::Finish(FinishReason::ToolCalls),
            ]
        } else {
            vec![StreamChunk::Text("done".into()), StreamChunk::Finish(FinishReason::Stop)]
        };
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn 模型请求中途切换_错误恢复与下一轮按各自版本执行() {
    let rig = Rig::new();
    rig.apply(Action::Enable, "codex");
    let model = Arc::new(Replay { center: rig.center.clone(), systems: Mutex::default() });
    let mut builder = rig
        .center
        .register(Harness::builder(tokio::runtime::Handle::current()))
        .providers(model.clone())
        .settings(|| RuntimeSettings { auto_title: false, ..Default::default() });
    builder.adapter(model.clone());
    let h = builder.build();
    let session = h.new_session(rig.paths.home.clone()).unwrap();
    for _ in 0..2 {
        h.send_message(&session.id, vec![Part::text("run")], SendMode::Queue).unwrap();
        tokio::time::timeout(Duration::from_secs(5), h.agent(&session).wait_idle()).await.unwrap();
    }
    let requests = model.systems.lock();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].contains("short progress plan"));
    assert!(requests[1].contains("diagnostic approach"));
    assert!(requests[2].contains("available core tools"));
}
