//! 项目级模型偏好（方案 P06）：新会话按项目选模型，已有会话保留快照，偏好失效时不退回全局默认。
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use djg_core::schedule::{Schedule, Task};
use djg_core::*;
use parking_lot::Mutex;
use serde_json::json;

/// 可以随时改的服务商清单：模拟「设置里删了服务商、换了地址」。
struct Providers(Mutex<Vec<ProviderConfig>>);

impl Providers {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(vec![
            provider("cloud", "https://api.cloud.example/v1", &["big", "small"]),
            provider("local", "http://localhost:11434/v1", &["llama"]),
        ])))
    }
}

impl ProviderDirectory for Providers {
    fn providers(&self) -> Vec<ProviderConfig> {
        self.0.lock().clone()
    }
}

fn provider(id: &str, base_url: &str, models: &[&str]) -> ProviderConfig {
    let models: Vec<_> = models.iter().map(|m| json!({"id": m, "context_window": 100_000})).collect();
    serde_json::from_value(json!({"id": id, "name": id, "protocol": "local", "base_url": base_url, "models": models}))
        .unwrap()
}

/// 内存里的项目偏好：按文件夹存，`broken` 有值时一律读不出来。
#[derive(Default)]
struct Prefs {
    by_dir: Mutex<HashMap<PathBuf, ModelPreference>>,
    broken: Mutex<Option<String>>,
}

impl ProjectModels for Prefs {
    fn preference(&self, workspace: &Path) -> Result<Option<ModelPreference>, String> {
        if let Some(reason) = self.broken.lock().clone() {
            return Err(reason);
        }
        Ok(self.by_dir.lock().get(workspace).cloned())
    }
}

struct Rig {
    harness: Harness,
    providers: Arc<Providers>,
    prefs: Arc<Prefs>,
    a: PathBuf,
    b: PathBuf,
}

fn rig() -> Rig {
    let providers = Providers::new();
    let prefs = Arc::new(Prefs::default());
    let harness = Harness::builder(tokio::runtime::Handle::current())
        .providers(providers.clone())
        .project_models(prefs.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new("cloud", "big")),
            default_reasoning_effort: ReasoningEffort::Max,
            auto_title: false,
            ..Default::default()
        })
        .build();
    Rig {
        harness,
        providers,
        prefs,
        a: std::env::temp_dir().join("djg-p06-a"),
        b: std::env::temp_dir().join("djg-p06-b"),
    }
}

impl Rig {
    /// 用户在设置里为项目选了这个模型：接收方指纹取当时的。
    fn prefer(&self, dir: &Path, provider: &str, model: &str, effort: Option<ReasoningEffort>, limit: Option<u64>) {
        let model = ModelRef::new(provider, model);
        let recipient = self.harness.recipient_for(Some(&model), None).unwrap();
        let preference = ModelPreference { model, reasoning_effort: effort, context_limit: limit, recipient };
        self.prefs.by_dir.lock().insert(dir.to_path_buf(), preference);
    }

    fn model_of(&self, dir: &Path) -> Option<ModelRef> {
        self.harness.new_session(dir.to_path_buf()).unwrap().meta().model
    }
}

#[tokio::test]
async fn 没有偏好时新会话用全局默认() {
    let rig = rig();
    let session = rig.harness.new_session(rig.a.clone()).unwrap();
    let meta = session.meta();
    assert_eq!(meta.model, Some(ModelRef::new("cloud", "big")));
    assert_eq!(meta.reasoning_effort, ReasoningEffort::Max);
}

#[tokio::test]
async fn 项目偏好决定新会话的模型和思考强度且互不影响() {
    let rig = rig();
    rig.prefer(&rig.a, "local", "llama", Some(ReasoningEffort::Low), None);

    let a = rig.harness.new_session(rig.a.clone()).unwrap().meta();
    assert_eq!(a.model, Some(ModelRef::new("local", "llama")));
    assert_eq!(a.reasoning_effort, ReasoningEffort::Low);
    // B 项目没有偏好：用全局默认，不受 A 影响
    let b = rig.harness.new_session(rig.b.clone()).unwrap().meta();
    assert_eq!(b.model, Some(ModelRef::new("cloud", "big")));
    assert_eq!(b.reasoning_effort, ReasoningEffort::Max);

    // 偏好里没选思考强度，就跟随全局
    rig.prefer(&rig.a, "local", "llama", None, None);
    assert_eq!(rig.harness.new_session(rig.a.clone()).unwrap().meta().reasoning_effort, ReasoningEffort::Max);

    let start = rig.harness.starting_model(&rig.a).unwrap();
    assert!(start.from_project);
    assert!(!rig.harness.starting_model(&rig.b).unwrap().from_project);
}

#[tokio::test]
async fn 已有会话保留快照分支也沿用() {
    let rig = rig();
    rig.prefer(&rig.a, "local", "llama", None, None);
    let session = rig.harness.new_session(rig.a.clone()).unwrap();

    // 项目改成了云端模型：已有会话不动，新会话才换
    rig.prefer(&rig.a, "cloud", "small", None, None);
    assert_eq!(session.meta().model, Some(ModelRef::new("local", "llama")));
    assert_eq!(rig.harness.resolve_model(&session.meta()), Some(ModelRef::new("local", "llama")));
    let branch = rig.harness.fork_session(&session.id).unwrap();
    assert_eq!(branch.meta().model, Some(ModelRef::new("local", "llama")), "a branch carries the model of its source");
    assert_eq!(rig.model_of(&rig.a), Some(ModelRef::new("cloud", "small")));

    // 偏好整个删掉也一样
    rig.prefs.by_dir.lock().clear();
    assert_eq!(session.meta().model, Some(ModelRef::new("local", "llama")));
    assert_eq!(rig.model_of(&rig.a), Some(ModelRef::new("cloud", "big")));
}

#[tokio::test]
async fn 显式选择优先于项目偏好() {
    let rig = rig();
    rig.prefer(&rig.a, "local", "llama", None, None);
    let session = rig.harness.new_session(rig.a.clone()).unwrap();
    rig.harness
        .update_session(
            &session.id,
            SessionPatch { model: Some(ModelRef::new("cloud", "small")), ..Default::default() },
        )
        .unwrap();
    assert_eq!(session.meta().model, Some(ModelRef::new("cloud", "small")));
}

#[tokio::test]
async fn 偏好失效时不退回全局默认而是要求修好() {
    let rig = rig();
    let sessions_before = rig.harness.list_sessions().len();

    // 服务商没了
    rig.prefer(&rig.a, "local", "llama", None, None);
    rig.providers.0.lock().retain(|p| p.id != "local");
    // 报错就是这个问题的说明（要去「项目设置」里修），写明是哪个服务商
    let error = rig.harness.new_session(rig.a.clone()).err().expect("refused").to_string();
    let problem = rig.harness.starting_model(&rig.a).unwrap_err();
    assert_eq!(error, problem.to_string());
    assert!(error.contains("local"), "{error}");
    assert_eq!(
        rig.harness.starting_model(&rig.a),
        Err(PreferenceProblem::ProviderGone(ModelRef::new("local", "llama")))
    );

    // 服务商回来了，但模型清单里没有这个模型
    rig.providers.0.lock().push(provider("local", "http://localhost:11434/v1", &["other"]));
    assert_eq!(rig.harness.starting_model(&rig.a), Err(PreferenceProblem::ModelGone(ModelRef::new("local", "llama"))));
    assert!(rig.harness.new_session(rig.a.clone()).is_err());

    // 模型也回来了，可是服务商的地址和确认时不一样：要重新确认
    rig.providers.0.lock().retain(|p| p.id != "local");
    rig.providers.0.lock().push(provider("local", "http://localhost:11434/v1", &["llama"]));
    assert!(rig.harness.new_session(rig.a.clone()).is_ok(), "same place again, so it works again");
    rig.providers.0.lock().retain(|p| p.id != "local");
    rig.providers.0.lock().push(provider("local", "https://elsewhere.example/v1", &["llama"]));
    assert_eq!(
        rig.harness.starting_model(&rig.a),
        Err(PreferenceProblem::RecipientChanged(ModelRef::new("local", "llama")))
    );
    let error = rig.harness.new_session(rig.a.clone()).err().expect("refused").to_string();
    assert_eq!(error, rig.harness.starting_model(&rig.a).unwrap_err().to_string());

    // 其他项目照常
    assert_eq!(rig.model_of(&rig.b), Some(ModelRef::new("cloud", "big")));
    // 失败的尝试没有留下半个会话（只多了 B 里开的那一个）
    assert_eq!(rig.harness.list_sessions().len(), sessions_before + 2);

    // 用户在设置里重新确认之后恢复
    rig.prefer(&rig.a, "local", "llama", None, None);
    assert_eq!(rig.model_of(&rig.a), Some(ModelRef::new("local", "llama")));
}

#[tokio::test]
async fn 偏好读不出来也不当作没有偏好() {
    let rig = rig();
    rig.prefer(&rig.a, "local", "llama", None, None);
    *rig.prefs.broken.lock() = Some("disk gone".into());
    let error = rig.harness.new_session(rig.a.clone()).err().expect("refused").to_string();
    assert!(error.contains("disk gone"), "{error}");
    // 读不出来时连没有偏好的项目也不能确定，所以同样不开新对话
    assert!(rig.harness.new_session(rig.b.clone()).is_err());
    *rig.prefs.broken.lock() = None;
    assert!(rig.harness.new_session(rig.b.clone()).is_ok());
}

#[tokio::test]
async fn 定时任务开出来的会话也按项目偏好并在失效时失败() {
    let rig = rig();
    let task = Task::new("nightly", "check", Schedule::Every { minutes: 60 }, 0);
    rig.prefer(&rig.a, "local", "llama", None, None);
    let session = rig.harness.new_scheduled_session(rig.a.clone(), &task, "run".into()).unwrap();
    assert_eq!(session.meta().model, Some(ModelRef::new("local", "llama")));

    rig.providers.0.lock().retain(|p| p.id != "local");
    assert!(rig.harness.new_scheduled_session(rig.a.clone(), &task, "run".into()).is_err());
}

#[tokio::test]
async fn 任务自己选了模型时项目偏好用不了也不连累它() {
    let rig = rig();
    rig.prefer(&rig.a, "local", "llama", Some(ReasoningEffort::Low), None);
    rig.providers.0.lock().retain(|p| p.id != "local");
    let mut pinned = Task::new("pinned", "check", Schedule::Every { minutes: 60 }, 0);
    pinned.model = Some(ModelRef::new("cloud", "small"));

    // 起步用全局默认（思考强度也是全局的，项目为它自己选的模型定的强度不外溢）；调度器随后把任务的模型写进去
    let session = rig.harness.new_scheduled_session(rig.a.clone(), &pinned, "run".into()).unwrap();
    let meta = session.meta();
    assert_eq!((meta.model, meta.reasoning_effort), (Some(ModelRef::new("cloud", "big")), ReasoningEffort::Max));
    // 同一个项目里没选模型的任务和手动开的新对话仍然被拒绝
    pinned.model = None;
    assert!(rig.harness.new_scheduled_session(rig.a.clone(), &pinned, "run".into()).is_err());
    assert!(rig.harness.new_session(rig.a.clone()).is_err());
}

#[tokio::test]
async fn 接收方指纹按任务的模型再按项目偏好最后才是全局默认() {
    let rig = rig();
    let cloud = rig.harness.recipient_for(Some(&ModelRef::new("cloud", "big")), None).unwrap();
    let local = rig.harness.recipient_for(Some(&ModelRef::new("local", "llama")), None).unwrap();
    assert_ne!(cloud, local);

    // 没选模型、没有项目：全局默认
    assert_eq!(rig.harness.recipient_for(None, None), Some(cloud.clone()));
    assert_eq!(rig.harness.recipient_for(None, Some(&rig.a)), Some(cloud.clone()), "no preference yet");
    // 项目偏好本地：没显式选模型的任务就发给本地
    rig.prefer(&rig.a, "local", "llama", None, None);
    assert_eq!(rig.harness.recipient_for(None, Some(&rig.a)), Some(local.clone()));
    assert_eq!(rig.harness.recipient_for(None, Some(&rig.b)), Some(cloud.clone()), "other projects are untouched");
    // 任务自己选的模型优先
    assert_eq!(rig.harness.recipient_for(Some(&ModelRef::new("cloud", "small")), Some(&rig.a)), Some(cloud));
    // 偏好失效：没有答案（运行时会报清楚的原因），不会给出全局默认的指纹
    rig.providers.0.lock().retain(|p| p.id != "local");
    assert_eq!(rig.harness.recipient_for(None, Some(&rig.a)), None);
}

#[tokio::test]
async fn 上下文上限只约束偏好里选定的模型且不会低到不能用() {
    let rig = rig();
    rig.prefer(&rig.a, "local", "llama", None, Some(16_000));
    let session = rig.harness.new_session(rig.a.clone()).unwrap();
    let meta = session.meta();
    let local = ModelRef::new("local", "llama");
    assert_eq!(rig.harness.context_window_for(&meta, &local), 16_000);
    // 会话手动换了别的模型：不再受这个上限约束
    assert_eq!(rig.harness.context_window_for(&meta, &ModelRef::new("cloud", "big")), 100_000);
    // 没有偏好的项目不受影响
    let other = rig.harness.new_session(rig.b.clone()).unwrap().meta();
    assert_eq!(rig.harness.context_window_for(&other, &local), 100_000);
    // 上限比模型自己的窗口还大：以模型为准
    rig.prefer(&rig.a, "local", "llama", None, Some(500_000));
    assert_eq!(rig.harness.context_window_for(&meta, &local), 100_000);
    // 库里被改成了离谱的小值：按下限算，不让压缩一直转圈
    rig.prefer(&rig.a, "local", "llama", None, Some(10));
    assert_eq!(rig.harness.context_window_for(&meta, &local), MIN_CONTEXT_LIMIT);
}
