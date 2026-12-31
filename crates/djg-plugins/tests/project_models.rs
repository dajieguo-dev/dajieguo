//! 项目级模型偏好的完整路径（方案 P06）：真实的配置、工作台库和引擎装配。
//! A 项目用本地模型、B 项目用云端模型，切换、重启、分支和命令行（`djg` 用的是同一套装配、同一个 `new_session`）
//! 开出来的会话都用对；偏好里没有密钥；服务商失效时不退回全局默认。

use std::path::{Path, PathBuf};

use djg_core::{ModelInfo, ModelRef, PreferenceProblem, ReasoningEffort, SessionPatch};
use djg_plugins::workbench::models::ProjectModel;
use djg_plugins::{App, AppPaths, ConfigStore, ProviderEntry, boot_at};

const SECRET: &str = concat!("sk-", "p06-secret-0123456789");

struct Home(PathBuf);

impl Drop for Home {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

fn local() -> ModelRef {
    ModelRef::new("ollama", "llama3")
}

fn cloud() -> ModelRef {
    ModelRef::new("deepseek", "deepseek-v4-flash")
}

/// 设置里有一个本地服务商（手动加了一个模型）和一个有密钥的云端服务商。
fn home() -> (Home, AppPaths) {
    let dir = std::env::temp_dir().join(format!("djg-p06-{}", djg_core::new_id()));
    let paths = AppPaths::at(dir.clone());
    paths.ensure().unwrap();
    let config = ConfigStore::open(paths.clone());
    config
        .update(|c| {
            let preset =
                djg_plugins::config::presets().into_iter().find(|p| p.id == "deepseek").expect("deepseek preset");
            let mut entry = djg_plugins::config::preset_entry(&preset);
            entry.models = vec![djg_plugins::config::guess_model_info("deepseek-v4-flash")];
            c.providers.insert("deepseek".into(), entry);
            c.providers.insert(
                "ollama".into(),
                ProviderEntry { models: vec![ModelInfo::new("llama3")], ..Default::default() },
            );
        })
        .unwrap();
    config.credentials().set("deepseek", SECRET).unwrap();
    (Home(dir), paths)
}

fn prefer(app: &App, dir: &Path, model: &ModelRef, effort: Option<ReasoningEffort>, limit: Option<u64>) {
    std::fs::create_dir_all(dir).unwrap();
    let project_id = app.workbench.project_for(dir).unwrap();
    let recipient = app.harness.recipient_for(Some(model), None).expect("the provider exists");
    app.workbench
        .set_project_model(&ProjectModel {
            project_id,
            provider_id: model.provider.clone(),
            model_id: model.model.clone(),
            reasoning_effort: effort,
            context_limit: limit,
            recipient,
            updated_at: 0,
        })
        .unwrap();
}

/// 开一个新会话，读它的模型（命令行 `djg run` 开会话走的就是 `new_session`）。
fn model_in(app: &App, dir: &Path) -> Option<ModelRef> {
    std::fs::create_dir_all(dir).unwrap();
    app.harness.new_session(dir.to_path_buf()).expect("a session can be created").meta().model
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 本地与云端两个项目在切换重启分支和命令行开会话后都对() {
    let (home, paths) = home();
    let (a, b) = (home.0.join("project-a"), home.0.join("project-b"));
    let app = boot_at(paths.clone(), tokio::runtime::Handle::current());
    assert!(app.harness.provider("ollama").is_some_and(|p| p.model("llama3").is_some()), "the local model is set up");
    prefer(&app, &a, &local(), Some(ReasoningEffort::Low), Some(32_000));
    prefer(&app, &b, &cloud(), None, None);

    // 切换：在两个项目之间来回开新会话，各用各的
    for _ in 0..2 {
        assert_eq!(model_in(&app, &a), Some(local()));
        assert_eq!(model_in(&app, &b), Some(cloud()));
    }
    let in_a = app.harness.new_session(a.clone()).unwrap();
    assert_eq!(in_a.meta().reasoning_effort, ReasoningEffort::Low);
    assert_eq!(app.harness.context_window_for(&in_a.meta(), &local()), 32_000);

    // 分支沿用原会话的模型，哪怕项目的偏好后来改了
    prefer(&app, &a, &cloud(), None, None);
    let branch = app.harness.fork_session(&in_a.id).unwrap();
    assert_eq!(branch.meta().model, Some(local()));
    assert_eq!(in_a.meta().model, Some(local()), "an existing session keeps its snapshot");
    assert_eq!(model_in(&app, &a), Some(cloud()), "a new one follows the new preference");
    prefer(&app, &a, &local(), Some(ReasoningEffort::Low), Some(32_000));

    // 重启：同一个数据目录重新装配，偏好和已有会话都还在
    let kept = in_a.id.clone();
    drop(branch);
    drop(in_a);
    drop(app);
    let app = boot_at(paths.clone(), tokio::runtime::Handle::current());
    assert_eq!(model_in(&app, &a), Some(local()));
    assert_eq!(model_in(&app, &b), Some(cloud()));
    let reloaded = app.harness.session(&kept).unwrap();
    assert_eq!(reloaded.meta().model, Some(local()));

    // 用户在这个会话里明确换了模型：显式选择优先
    app.harness.update_session(&kept, SessionPatch { model: Some(cloud()), ..Default::default() }).unwrap();
    assert_eq!(reloaded.meta().model, Some(cloud()));
    assert_eq!(model_in(&app, &a), Some(local()), "new sessions still follow the project");

    // 恢复为跟随全局：没有偏好之后用全局默认（不再是本地模型）
    let project_id = app.workbench.project_for(&a).unwrap();
    assert!(app.workbench.clear_project_model(&project_id).unwrap());
    let global = app.harness.starting_model(&a).unwrap();
    assert!(!global.from_project);
    assert_eq!(model_in(&app, &a), global.model);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 偏好里没有密钥也不读进配置文件() {
    let (home, paths) = home();
    let a = home.0.join("project-a");
    let app = boot_at(paths.clone(), tokio::runtime::Handle::current());
    prefer(&app, &a, &cloud(), None, None);
    assert_eq!(model_in(&app, &a), Some(cloud()));

    // 把库文件（含预写日志）整个翻一遍：密钥只能在凭据文件里
    let db = app.workbench.path().expect("an on-disk database").to_path_buf();
    for file in [db.clone(), db.with_extension("sqlite3-wal")] {
        if let Ok(bytes) = std::fs::read(&file) {
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains(SECRET), "the key leaked into {}", file.display());
            assert!(!text.contains("api.deepseek.com"), "the address is not stored either: {}", file.display());
        }
    }
    let mut all_config = String::new();
    if let Ok(entries) = std::fs::read_dir(paths.config_dir()) {
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "toml") {
                all_config.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
            }
        }
    }
    all_config.push_str(&std::fs::read_to_string(paths.config_file()).unwrap_or_default());
    assert!(!all_config.contains(SECRET));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 偏好指向的服务商没了就不开新会话而不是退回全局默认() {
    let (home, paths) = home();
    let (a, b) = (home.0.join("project-a"), home.0.join("project-b"));
    let app = boot_at(paths.clone(), tokio::runtime::Handle::current());
    prefer(&app, &a, &local(), None, None);

    // 本地服务商从设置里删掉了
    let config = ConfigStore::open(paths.clone());
    config
        .update(|c| {
            c.providers.insert("ollama".into(), ProviderEntry { models: Vec::new(), ..Default::default() });
        })
        .unwrap();
    // 配置文件改动要等下一次检查才会读到
    for _ in 0..50 {
        if app.harness.starting_model(&a).is_err() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(matches!(app.harness.starting_model(&a), Err(PreferenceProblem::ModelGone(_))));
    std::fs::create_dir_all(&a).unwrap();
    let error = app.harness.new_session(a.clone()).err().expect("refused").to_string();
    assert_eq!(error, app.harness.starting_model(&a).unwrap_err().to_string(), "the refusal says what to fix");
    // 没有偏好的项目不受影响
    assert!(model_in(&app, &b).is_some());
}
