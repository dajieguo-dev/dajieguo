//! `project` 与 Harness 模型/接收方公开接口的补充边界测试。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use djg_core::project::{MIN_CONTEXT_LIMIT, ModelPreference, PreferenceProblem, ProjectModels, limited_window};
use djg_core::routing_group::{AffinityMode, GroupMember, RouteStrategy, RoutingGroup};
use djg_core::*;
use parking_lot::Mutex;
use serde_json::json;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "djg-core-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Providers(Mutex<Vec<ProviderConfig>>);

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        self.0.lock().clone()
    }
}

#[derive(Default)]
struct Prefs {
    value: Mutex<Option<ModelPreference>>,
    error: Mutex<Option<String>>,
}

impl ProjectModels for Prefs {
    fn preference(&self, _: &Path) -> std::result::Result<Option<ModelPreference>, String> {
        if let Some(reason) = self.error.lock().clone() {
            return Err(reason);
        }
        Ok(self.value.lock().clone())
    }
}

fn provider(id: &str, protocol: &str, base_url: &str, models: &[(&str, u64)]) -> ProviderConfig {
    let models: Vec<_> = models.iter().map(|(m, window)| json!({"id": m, "context_window": window})).collect();
    serde_json::from_value(json!({
        "id": id,
        "name": id,
        "protocol": protocol,
        "base_url": base_url,
        "models": models,
    }))
    .unwrap()
}

fn preference(model: ModelRef, recipient: &str) -> ModelPreference {
    ModelPreference {
        model,
        reasoning_effort: Some(ReasoningEffort::Low),
        context_limit: Some(12_000),
        recipient: recipient.to_owned(),
    }
}

#[test]
fn limited_window_clamps_limit_before_min_with_nominal() {
    assert_eq!(limited_window(32_000, None), 32_000);
    assert_eq!(limited_window(20_000, Some(16_000)), 16_000);
    assert_eq!(limited_window(10_000, Some(50_000)), 10_000, "偏好上限不能超过模型自身窗口");
    assert_eq!(limited_window(20_000, Some(1)), MIN_CONTEXT_LIMIT);
    assert_eq!(limited_window(20_000, Some(0)), MIN_CONTEXT_LIMIT);
    assert_eq!(limited_window(4_000, Some(100)), 4_000, "名义窗口本身小于下限时仍不能超过名义窗口");
    assert_eq!(limited_window(0, None), 0);
}

#[test]
fn preference_problem_display_variants_include_context_and_implement_error() {
    let model = ModelRef::new("provider-x", "model-y");
    let problems = [
        PreferenceProblem::ProviderGone(model.clone()),
        PreferenceProblem::ModelGone(model.clone()),
        PreferenceProblem::RecipientChanged(model.clone()),
        PreferenceProblem::Unreadable("disk-cause".to_owned()),
    ];
    for problem in &problems {
        let text = problem.to_string();
        assert!(!text.is_empty());
        let err: &dyn std::error::Error = problem;
        assert!(err.source().is_none());
    }
    assert!(problems[0].to_string().contains("provider-x"));
    assert!(problems[1].to_string().contains("model-y"));
    assert!(problems[1].to_string().contains("provider-x"));
    assert!(problems[2].to_string().contains("provider-x"));
    assert!(problems[3].to_string().contains("disk-cause"));
    let unique: BTreeSet<_> = problems.iter().map(ToString::to_string).collect();
    assert_eq!(unique.len(), 4, "四种问题的说明文案应能区分原因");
}

#[tokio::test]
async fn project_preference_returns_raw_value_and_maps_read_errors() {
    let dir = TempDir::new("project-raw");
    let local = ModelRef::new("local-p", "m1");
    let providers =
        Providers(Mutex::new(vec![provider("local-p", "fixture", "http://127.0.0.1:1/v1", &[("m1", 64_000)])]));
    let prefs = Arc::new(Prefs::default());
    let h = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(providers))
        .project_models(prefs.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new("cloud-p", "remote")),
            default_reasoning_effort: ReasoningEffort::Medium,
            auto_title: false,
            ..Default::default()
        })
        .build();

    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    assert_eq!(h.project_preference(dir.path()).unwrap(), None);
    let global_start = h.starting_model(dir.path()).unwrap();
    assert_eq!(global_start.model, Some(ModelRef::new("cloud-p", "remote")));
    assert_eq!(global_start.reasoning_effort, ReasoningEffort::Medium);
    assert!(!global_start.from_project);

    let p = preference(local.clone(), "stale-recipient");
    *prefs.value.lock() = Some(p.clone());
    // 原样读取不核对可用性；starting_model 才核对。
    assert_eq!(h.project_preference(dir.path()).unwrap(), Some(p));

    *prefs.value.lock() = Some(preference(ModelRef::new("gone-p", "m9"), "whatever"));
    assert_eq!(h.starting_model(dir.path()), Err(PreferenceProblem::ProviderGone(ModelRef::new("gone-p", "m9"))));
    assert_eq!(h.recipient_for(None, Some(dir.path())), None);

    *prefs.value.lock() = Some(preference(local.clone(), "stale-recipient"));
    *prefs.error.lock() = Some("broken-store".into());
    assert_eq!(h.project_preference(dir.path()), Err(PreferenceProblem::Unreadable("broken-store".into())));
    assert_eq!(h.starting_model(dir.path()), Err(PreferenceProblem::Unreadable("broken-store".into())));
    assert_eq!(h.context_window_for(&session.meta(), &local), 64_000, "偏好读取失败时上下文窗口按模型名义窗口计算");
    h.shutdown();
}

#[tokio::test]
async fn starting_model_precedence_and_fallback_to_global_effort() {
    let dir = TempDir::new("project-effort");
    let model = ModelRef::new("local-p", "m1");
    let mut providers = provider("local-p", "fixture", "http://localhost:1234/v1", &[("m1", 32_000)]);
    providers.local = true;
    let prefs = Arc::new(Prefs::default());
    let h = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(vec![providers]))))
        .project_models(prefs.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new("cloud-p", "remote")),
            default_reasoning_effort: ReasoningEffort::Max,
            ..Default::default()
        })
        .build();

    let recipient = h.recipient_for(Some(&model), None).unwrap();
    let mut pref = preference(model.clone(), &recipient);
    pref.reasoning_effort = None;
    *prefs.value.lock() = Some(pref);
    let start = h.starting_model(dir.path()).unwrap();
    assert_eq!(start.model, Some(model));
    assert_eq!(start.reasoning_effort, ReasoningEffort::Max);
    assert!(start.from_project);
    assert_eq!(h.recipient_for(None, Some(dir.path())), Some(recipient));
    h.shutdown();
}

#[tokio::test]
async fn recipient_fingerprint_normalizes_url_and_resolves_group_first_member() {
    let _dir = TempDir::new("recipient-group");
    let providers = vec![
        provider("p1", "proto-a", "https://one.example/v1/", &[("m1", 32_000)]),
        provider("p2", "proto-b", "https://two.example/v1", &[("m2", 32_000)]),
    ];
    let group = RoutingGroup {
        id: "pair".into(),
        name: "pair".into(),
        strategy: RouteStrategy::Ordered,
        affinity: AffinityMode::Off,
        enabled: true,
        members: vec![
            GroupMember { effort: Some(ReasoningEffort::Low), ..GroupMember::new("p1/m1") },
            GroupMember::new("p2/m2"),
        ],
        ..Default::default()
    };
    let settings = RuntimeSettings { routing_groups: vec![group.clone()], ..Default::default() };
    let h = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(providers))))
        .settings(move || settings.clone())
        .build();

    let first = ModelRef::new("p1", "m1");
    let second = ModelRef::new("p2", "m2");
    let first_recipient = h.recipient_for(Some(&first), None).unwrap();
    let second_recipient = h.recipient_for(Some(&second), None).unwrap();
    assert_ne!(first_recipient, second_recipient);

    assert_eq!(h.resolve_effective_model(None, &group.as_model_ref()), (first.clone(), Some(ReasoningEffort::Low)));
    assert_eq!(h.effective_recipient(None, &group.as_model_ref()), Some(first_recipient.clone()));
    assert_eq!(h.recipient_for(Some(&group.as_model_ref()), None), Some(first_recipient));

    // 基地址首尾空白和末尾斜杠不参与接收方指纹；协议变化会改变指纹。
    let h_slash = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(vec![provider(
            "p1",
            "proto-a",
            "https://one.example/v1///",
            &[("m1", 32_000)],
        )]))))
        .build();
    let h_trimmed = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(vec![provider(
            "p1",
            "proto-a",
            "  https://one.example/v1  ",
            &[("m1", 32_000)],
        )]))))
        .build();
    assert_eq!(h_slash.recipient_for(Some(&first), None), h_trimmed.recipient_for(Some(&first), None));

    let h_proto = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(vec![provider(
            "p1",
            "proto-other",
            "https://one.example/v1",
            &[("m1", 32_000)],
        )]))))
        .build();
    assert_ne!(h_proto.recipient_for(Some(&first), None), h_trimmed.recipient_for(Some(&first), None));
}

#[tokio::test]
async fn fallback_model_and_image_and_tool_capability_helpers() {
    let dir = TempDir::new("capabilities");
    let mut keyed = provider("keyed", "p-keyed", "local", &[("m-key", 16_000)]);
    keyed.api_key = Some("dummy-key".into());
    let no_key = provider("no-key", "p-plain", "local", &[("m-plain", 16_000), ("no-tools", 16_000)]);
    let h = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(Providers(Mutex::new(vec![no_key.clone(), keyed.clone()]))))
        .settings(|| RuntimeSettings { default_model: None, ..Default::default() })
        .build();

    assert_eq!(h.fallback_model(), Some(ModelRef::new("keyed", "m-key")));
    assert_eq!(h.protocols(), Vec::<String>::new());
    assert_eq!(h.provider("keyed").unwrap().id, "keyed");
    assert!(h.provider("absent").is_none());
    assert_eq!(h.output_limit(&ModelRef::new("keyed", "unknown")), OutputLimit::Default);

    let listed_dir = Providers(Mutex::new(vec![provider("cap", "cap-proto", "local", &[("m", 16_000)])]));
    listed_dir.0.lock()[0].models[0].max_output_tokens = Some(4096);
    listed_dir.0.lock()[0].models[0].listed_max_output_tokens = Some(2048);
    listed_dir.0.lock()[0].models[0].tools = false;
    let cap_h = Harness::builder(tokio::runtime::Handle::current()).providers(Arc::new(listed_dir)).build();
    assert_eq!(cap_h.output_limit(&ModelRef::new("cap", "m")), OutputLimit::Listed(2048));
    assert!(!cap_h.model_uses_tools(&ModelRef::new("cap", "m")));
    assert!(cap_h.model_uses_tools(&ModelRef::new("cap", "unlisted")));
    assert!(cap_h.model_uses_tools(&ModelRef::new("absent", "m")));

    let model = ModelRef::new("keyed", "m-key");
    let session = h.new_session(dir.path().to_path_buf()).unwrap();
    let mut meta = session.meta();
    meta.model = Some(model.clone());
    assert!(h.sees_images(&meta));
    h.mark_model_image_unsupported(&model);
    assert!(h.model_lacks_images(&model));
    assert!(!h.sees_images(&meta));
    assert!(!cap_h.model_lacks_images(&model), "不同 Harness 默认内存缓存互不影响");

    meta.model = None;
    assert!(!h.sees_images(&meta), "没有任何可解析模型时不支持图片");
    let no_model_h = Harness::builder(tokio::runtime::Handle::current()).build();
    assert!(no_model_h.resolve_model(&meta).is_none());
    assert!(!no_model_h.sees_images(&meta));
    h.shutdown();
    cap_h.shutdown();
    no_model_h.shutdown();
}

#[tokio::test]
async fn child_sessions_include_grandchildren_and_explore_sandbox_is_readonly() {
    let dir = TempDir::new("child-family");
    let h = Harness::builder(tokio::runtime::Handle::current())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new("local-p", "m1")),
            default_sandbox_mode: SandboxMode::WorkspaceWrite,
            ..Default::default()
        })
        .build();
    let root = h.new_session(dir.path().to_path_buf()).unwrap();
    let root_meta = root.meta();
    let explore = h
        .create_child_session(&root_meta, "call-e", "explore".into(), subagent::EXPLORE_ROLE, PermissionMode::Auto)
        .unwrap();
    let custom =
        h.create_child_session(&root_meta, "call-c", "custom".into(), "custom-profile", PermissionMode::Plan).unwrap();
    let grandchild =
        h.create_child_session(&explore.meta(), "call-g", "grand".into(), "general", PermissionMode::Ask).unwrap();

    assert_eq!(explore.meta().sandbox_mode, SandboxMode::ReadOnly);
    assert_eq!(explore.meta().permission_mode, PermissionMode::Auto);
    assert_eq!(custom.meta().sandbox_mode, SandboxMode::WorkspaceWrite);
    assert_eq!(explore.meta().model, root_meta.model);
    assert_eq!(explore.meta().depth(), 1);
    assert_eq!(grandchild.meta().depth(), 2);
    assert_eq!(grandchild.meta().root_id(), root.id);
    assert!(grandchild.meta().title_locked);

    let children = h.child_sessions(&root.id);
    let child_ids: BTreeSet<_> = children.iter().map(|m| m.id.clone()).collect();
    assert_eq!(child_ids, BTreeSet::from([explore.id.clone(), custom.id.clone(), grandchild.id.clone()]));
    assert_eq!(h.list_sessions().len(), 1);
    assert!(h.list_sessions()[0].id == root.id);

    h.delete_session(&root.id).unwrap();
    assert!(h.child_sessions(&root.id).is_empty());
    assert!(h.list_sessions().is_empty());
    h.shutdown();
}
