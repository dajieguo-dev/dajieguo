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
fn 随包清单只包含功能性附加插件并拒绝篡改清单() {
    let rig = Rig::new();
    let original = rig.center.snapshot();
    let ids: Vec<_> = original.packages().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["evidence", "no-exec", "tdd", "concise"]);
    assert!(original.packages().all(|p| p.kind == Kind::Addon));
    assert!(original.active().is_none());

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
    rig.apply(Action::Enable, "evidence");
    let h = rig.center.register(Harness::builder(tokio::runtime::Handle::current())).build();
    let meta = h.new_session(rig.paths.home.clone()).unwrap().meta();
    let active = rig.center.live.begin(&meta);
    let model = ModelRef::new("demo", "demo");
    assert!(h.build_system_prompt(&meta, &model).contains("Report what you verified"));

    let mut catalog = Catalog::parse(BUNDLED).unwrap();
    let mut updated = catalog.plugins[0].clone();
    updated.version = [1, 1, 0];
    updated.prompts = vec!["Report exact command outputs and remaining risks.".into()];
    catalog.plugins[0] = updated;
    let shown = rig.center.snapshot();
    rig.center.import_catalog(&shown, &serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert_eq!(rig.center.snapshot().local("evidence").unwrap().package.version, [1, 0, 0]);
    assert!(rig.center.apply(&shown, Action::Update, "evidence").is_err());
    rig.apply(Action::Update, "evidence");

    // 在途回合仍使用旧版本提示词
    assert!(h.build_system_prompt(&meta, &model).contains("Report what you verified"));
    drop(active);
    assert!(h.build_system_prompt(&meta, &model).contains("Report exact command outputs"));

    let restarted = Center::open(&rig.paths);
    assert_eq!(restarted.snapshot().local("evidence").unwrap().package.version, [1, 1, 0]);
    restarted.apply(&restarted.snapshot(), Action::Rollback, "evidence").unwrap();
    assert_eq!(restarted.snapshot().local("evidence").unwrap().package.version, [1, 0, 0]);
    assert!(rig.center.apply(&rig.center.snapshot(), Action::Default, "").is_err());
    rig.center.reload().unwrap();
    assert_eq!(rig.center.snapshot().local("evidence").unwrap().package.version, [1, 0, 0]);
}

#[tokio::test]
async fn 附加插件提示与工具限制叠加_父子共享版本_可以停用和移除() {
    let rig = Rig::new();
    let app = crate::boot_at(rig.paths.clone(), tokio::runtime::Handle::current());
    let center = app.community.as_ref().unwrap();
    let h = &app.harness;
    let mut meta = h.new_session(rig.paths.home.clone()).unwrap().meta();
    meta.tool_mode = ToolMode::Full;
    let visible = |name: &str| h.visible_tools(&meta).iter().any(|t| t.name() == name);
    assert!(visible("grep") && visible("bash"));
    for id in ["evidence", "tdd", "concise", "no-exec"] {
        center.apply(&center.snapshot(), Action::Enable, id).unwrap();
    }
    assert!(visible("read") && visible("grep") && !visible("bash"));
    let prompt = h.build_system_prompt(&meta, &ModelRef::new("demo", "demo"));
    assert!(prompt.contains("Report what you verified"));
    assert!(prompt.contains("failing test"));
    assert!(prompt.contains("concise and direct"));

    let turn = center.live.begin(&meta);
    center.apply(&center.snapshot(), Action::Disable, "no-exec").unwrap();
    let child = h.create_child_session(&meta, "call", "child".into(), "general", PermissionMode::Ask).unwrap().meta();
    let child_turn = center.live.begin(&child);
    drop(turn);
    assert!(visible("bash"));
    assert!(!h.tool_visible(h.tools().get("bash").unwrap().as_ref(), &child));
    drop(child_turn);

    center.apply(&center.snapshot(), Action::Default, "").unwrap();
    assert!(center.snapshot().installed.iter().all(|i| !i.enabled));
    center.apply(&center.snapshot(), Action::Remove, "tdd").unwrap();
    assert!(center.snapshot().local("tdd").is_none());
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
    for id in ["evidence", "tdd"] {
        rig.apply(Action::Enable, id);
        tokio::time::timeout(Duration::from_secs(5), updates.changed()).await.unwrap().unwrap();
        assert!(desktop.snapshot().local(id).is_some_and(|item| item.enabled));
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
    assert!(restarted.apply(&restarted.snapshot(), Action::Enable, "evidence").is_err());
    restarted.recover().unwrap();
    assert!(restarted.problem().is_none());
    assert!(std::fs::read_dir(dir).unwrap().flatten().any(|f| f.path().extension().is_some_and(|e| e == "bad")));
}

#[test]
fn 旧状态与远端清单中的退役工作流被平滑过滤且保留附加插件() {
    let rig = Rig::new();
    let dir = rig.paths.home.join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    let mut catalog = Catalog::bundled();
    let retired_harness = Package {
        id: "codex".into(),
        name: "Codex".into(),
        kind: Kind::Harness,
        version: [2, 0, 0],
        upstream: Some(Upstream {
            repo: "openai/codex".into(),
            tag: "rust-v0.180.0".into(),
            commit: "cc8ab2ea5654c15673ca3095fee461c88429a0c3".into(),
        }),
        zh: "Retired".into(),
        en: "Retired".into(),
        prompts: vec!["p1".into(), "p2".into(), "p3".into(), "p4".into()],
        sha256: "b7d1129d3e7669a92fdaf53dc05f462d968a6059ec07e2983232ab0189b80f06".into(),
        wasm: "AGFzbQEAAAABDAJgAn9/AX9gAX8BfwMDAgABBQMBAAEHHwMGbWVtb3J5AgAJZGpnX2RyaXZlAAAGZGpnX3YxAAEK0gECpgEBAn8CQCABQQ5NDQBBfw8LQY0CIQJBASEDAkACQAJAAkACQAJAAkACQAJAAkACQAJAIAEtAICggIAADg8KAAEJAgMDBAUGBQsLBwgKCyAAQf8BcUEBRw0IC0ECIQMMCAtBBSEDDAcLQQchAwwGC0ELIQMMBQtBDCEDDAQLQQkhAwwDC0EQIQMMAgtBDw8LQQAhAwsgAyAAQQh0QYD+A3FyIQILIAILKAACQCAAQQhxRQ0AQQEPCwJAIABBA3FFDQBBAg8LQQNBBCAAQQRxGwsLFgEAQYAgCw8AAQIDBAUGBwgJCgsMDQ4=".into(),
    };
    let evidence = catalog.plugins.iter().find(|p| p.id == "evidence").unwrap().clone();
    catalog.plugins.retain(|p| p.id == "evidence" || p.id == "no-exec");
    catalog.plugins.insert(0, retired_harness.clone());
    let legacy_state = Snapshot {
        schema: 1,
        catalog: catalog.clone(),
        installed: vec![
            Installed { package: retired_harness.clone(), enabled: true, previous: None },
            Installed { package: evidence.clone(), enabled: true, previous: None },
        ],
        refreshed: false,
    };
    std::fs::write(dir.join("state.json"), serde_json::to_vec(&legacy_state).unwrap()).unwrap();

    // 旧 state.json 平滑迁移：不报错、不清掉用户已启用的 evidence、移除 codex、补齐内置新 addon
    let migrated = Center::open(&rig.paths);
    assert!(migrated.problem().is_none());
    let snap = migrated.snapshot();
    assert!(snap.active().is_none());
    assert!(snap.local("codex").is_none());
    assert!(snap.packages().all(|p| !matches!(p.id.as_str(), "codex" | "dsh" | "pi")));
    assert!(snap.local("evidence").is_some_and(|i| i.enabled));
    assert!(snap.packages().any(|p| p.id == "tdd"));
    assert!(snap.packages().any(|p| p.id == "concise"));

    // 刷新到仍包含退役 codex 的远端旧清单时同样过滤，且保留内置 tdd / concise
    migrated.import_catalog(&snap, &serde_json::to_vec(&catalog).unwrap()).unwrap();
    let refreshed = migrated.snapshot();
    assert!(refreshed.packages().all(|p| !matches!(p.id.as_str(), "codex" | "dsh" | "pi")));
    assert!(refreshed.packages().any(|p| p.id == "tdd"));
    assert!(refreshed.packages().any(|p| p.id == "concise"));

    // refreshed: true 的旧 state.json 同样移除退役工作流并补齐内置附加插件
    let refreshed_legacy = Snapshot { refreshed: true, ..legacy_state };
    std::fs::write(dir.join("state.json"), serde_json::to_vec(&refreshed_legacy).unwrap()).unwrap();
    let migrated_refreshed = Center::open(&rig.paths);
    assert!(migrated_refreshed.problem().is_none());
    let snap2 = migrated_refreshed.snapshot();
    assert!(snap2.active().is_none());
    assert!(snap2.local("codex").is_none());
    assert!(snap2.packages().all(|p| !matches!(p.id.as_str(), "codex" | "dsh" | "pi")));
    assert!(snap2.local("evidence").is_some_and(|i| i.enabled));
    assert!(snap2.packages().any(|p| p.id == "tdd"));
    assert!(snap2.packages().any(|p| p.id == "concise"));
}

// 在模型第一步返回前切换，验证后续请求才应用新附加插件提示。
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
            self.center.apply(&self.center.snapshot(), Action::Enable, "concise").unwrap();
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
async fn 模型请求中途切换附加插件_在途回合不受影响且下一轮生效() {
    let rig = Rig::new();
    rig.apply(Action::Enable, "evidence");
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
    assert!(requests[0].contains("Report what you verified") && !requests[0].contains("concise and direct"));
    assert!(requests[1].contains("Report what you verified") && !requests[1].contains("concise and direct"));
    assert!(requests[2].contains("concise and direct"));
}

#[test]
fn 拒绝未知仓库路径及非法上游提交() {
    let rig = Rig::new();
    let original = rig.center.snapshot();
    let mut catalog = original.catalog.clone();
    catalog.schema = 2;
    let bad = Package {
        id: "custom-h".into(),
        name: "Custom".into(),
        kind: Kind::Harness,
        version: [1, 0, 0],
        upstream: Some(Upstream {
            repo: "bad/../path".into(),
            tag: "../main".into(),
            commit: "a".repeat(40),
        }),
        zh: "Test".into(),
        en: "Test".into(),
        prompts: vec!["p".into()],
        sha256: "b7d1129d3e7669a92fdaf53dc05f462d968a6059ec07e2983232ab0189b80f06".into(),
        wasm: "AGFzbQEAAAABDAJgAn9/AX9gAX8BfwMDAgABBQMBAAEHHwMGbWVtb3J5AgAJZGpnX2RyaXZlAAAGZGpnX3YxAAEK0gECpgEBAn8CQCABQQ5NDQBBfw8LQY0CIQJBASEDAkACQAJAAkACQAJAAkACQAJAAkACQAJAIAEtAICggIAADg8KAAEJAgMDBAUGBQsLBwgKCyAAQf8BcUEBRw0IC0ECIQMMCAtBBSEDDAcLQQchAwwGC0ELIQMMBQtBDCEDDAQLQQkhAwwDC0EQIQMMAgtBDw8LQQAhAwsgAyAAQQh0QYD+A3FyIQILIAILKAACQCAAQQhxRQ0AQQEPCwJAIABBA3FFDQBBAg8LQQNBBCAAQQRxGwsLFgEAQYAgCw8AAQIDBAUGBwgJCgsMDQ4=".into(),
    };
    catalog.plugins.push(bad);
    assert!(rig.center.import_catalog(&original, &serde_json::to_vec(&catalog).unwrap()).is_err());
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
