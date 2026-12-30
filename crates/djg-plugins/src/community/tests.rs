use super::*;
use async_trait::async_trait;
use djg_core::plugin::Workflow;
use djg_core::plugin::driver::{Command, Signal};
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
    let mut active = live.begin(&meta);
    assert_eq!(active.drive(Signal::ParallelIdle), Command::Spawn);
    assert_eq!(active.drive(Signal::Pressure), Command::Inherit);
    assert_eq!(active.drive(Signal::ToolsDone), Command::Sample);
    assert_eq!(active.drive(Signal::Pressure), Command::Summarize);
    let mut catalog = Catalog::parse(BUNDLED).unwrap();
    let mut replacement = catalog.plugins.iter().find(|p| p.id == "dsh").unwrap().clone();
    replacement.id = "codex".into();
    replacement.upstream = catalog.plugins[0].upstream.clone();
    catalog.variants.retain(|p| p.id != "codex");
    replacement.version = [2, 0, 1];
    catalog.plugins[0] = replacement;
    let shown = rig.center.snapshot();
    rig.center.import_catalog(&shown, &serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert_eq!(rig.center.snapshot().active().unwrap().version, [2, 0, 0]);
    assert!(rig.center.apply(&shown, Action::Update, "codex").is_err());
    rig.apply(Action::Update, "codex");
    assert_eq!(active.drive(Signal::ParallelIdle), Command::Spawn);
    drop(active);
    assert_eq!(live.begin(&meta).drive(Signal::ParallelIdle), Command::Prepare);
    let restarted = Center::open(&rig.paths);
    assert_eq!(restarted.live.begin(&meta).drive(Signal::Overflow), Command::PruneRetry);
    restarted.apply(&restarted.snapshot(), Action::Rollback, "codex").unwrap();
    assert_eq!(restarted.live.begin(&meta).drive(Signal::ParallelIdle), Command::Spawn);
    assert!(rig.center.apply(&rig.center.snapshot(), Action::Default, "").is_err());
    rig.center.reload().unwrap();
    assert_eq!(live.begin(&meta).drive(Signal::ParallelIdle), Command::Spawn);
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
    let mut next = center.live.begin(&meta);
    assert_eq!(next.drive(Signal::Overflow), Command::PruneRetry);
    assert_eq!(next.drive(Signal::Overflow), Command::Summarize);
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

#[path = "traces.rs"]
mod traces;

#[tokio::test]
async fn 指定上游精确切换_标签漂移拒绝_同版驱动可回退() {
    let rig = Rig::new();
    rig.apply(Action::Enable, "no-exec");
    rig.apply(Action::Enable, "pi");
    let state = rig.center.snapshot();
    let legacy = state.release("pi", "0.67.0").unwrap();
    assert_eq!(legacy, state.release("pi", "v0.67.0").unwrap());
    assert!(state.release("pi", "0.67").is_none());
    assert!(state.release("pi", "../../main").is_none());
    let host = Harness::builder(tokio::runtime::Handle::current()).build();
    let meta = host.new_session(rig.paths.home.clone()).unwrap().meta();
    let mut active = rig.center.live.begin(&meta);
    assert!(rig.center.activate_verified(&state, legacy, "bad").is_err());
    assert!(Arc::ptr_eq(&state, &rig.center.snapshot()));
    rig.center.activate_verified(&state, legacy, &legacy.upstream.as_ref().unwrap().commit).unwrap();
    assert_eq!(active.drive(Signal::TruncatedCalls), Command::FailCalls);
    drop(active);
    let restarted = Center::open(&rig.paths);
    let restored = restarted.snapshot();
    assert_eq!(restored.active().unwrap().tag(), Some("v0.67.0"));
    assert_eq!(restarted.live.begin(&meta).drive(Signal::TruncatedCalls), Command::Inherit);
    assert!(restored.local("no-exec").unwrap().enabled);
    assert!(restored.update_for("pi").is_none());
    restarted.apply(&restored, Action::Rollback, "pi").unwrap();
    assert_eq!(restarted.snapshot().active().unwrap().tag(), Some("v1.12.0"));
    assert_eq!(restarted.live.begin(&meta).drive(Signal::TruncatedCalls), Command::FailCalls);
}

#[test]
fn 拒绝未知仓库路径及变更已发布的上游提交() {
    let rig = Rig::new();
    let original = rig.center.snapshot();
    for case in 0..4 {
        let mut catalog = original.catalog.clone();
        let source = catalog.variants[0].upstream.as_mut().unwrap();
        match case {
            0 => source.repo = "bad/../path".into(),
            1 => source.tag = "../main".into(),
            2 => source.commit = "a".repeat(40),
            _ => catalog.variants.push(catalog.variants[0].clone()),
        }
        assert!(rig.center.import_catalog(&original, &serde_json::to_vec(&catalog).unwrap()).is_err());
    }
    assert!(Arc::ptr_eq(&original, &rig.center.snapshot()));
}

#[test]
fn 精确解析普通标签和附注标签_拒绝同前缀与不完整响应() {
    let sha = "a".repeat(40);
    let other = "b".repeat(40);
    let pkt = |line: String| format!("{:04x}{line}", line.len() + 4);
    let plain = pkt(format!("{sha} refs/tags/v1\n"));
    let longer = pkt(format!("{other} refs/tags/v10\n"));
    let annotated = pkt(format!("{other} refs/tags/v2 peeled:{sha}\n"));
    let refs = format!("{longer}{plain}{annotated}0000");
    assert_eq!(resolve_tag(refs.as_bytes(), "v1"), Some(sha.as_str()));
    assert_eq!(resolve_tag(refs.as_bytes(), "v2"), Some(sha.as_str()));
    assert_eq!(resolve_tag(refs.as_bytes(), "v"), None);
    assert_eq!(resolve_tag(plain.as_bytes(), "v1"), None);
    assert_eq!(resolve_tag(b"0001", "v1"), None);
    assert_eq!(resolve_tag(format!("{plain}{plain}0000").as_bytes(), "v1"), None);
}
