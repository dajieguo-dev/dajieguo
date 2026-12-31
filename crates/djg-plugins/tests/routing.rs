//! 任务路由的完整路径（方案 P07）：真实的配置文件、账本和引擎装配。
//! 规则存进配置文件再读回来、规则每改一次版本号加一；服务商是不是在本机按服务地址算；
//! 账本的预算会让云端候选被跳过；项目选了本机模型就绝不路由到云端。

use std::path::PathBuf;

use djg_core::{
    Missing, ModelInfo, ModelRef, Outcome, Part, ReasoningEffort, RouteQuery, RouteRule, RoutingConfig, TaskKind,
};
use djg_plugins::billing::{Budget, BudgetMode, BudgetPeriod, BudgetScope, ModelRate};
use djg_plugins::workbench::models::ProjectModel;
use djg_plugins::{AppPaths, ConfigStore, ProviderEntry, boot_at};

const SECRET: &str = concat!("sk-", "p07-secret-0123456789");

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

fn rule(kind: TaskKind, effort: Option<ReasoningEffort>, models: &[ModelRef]) -> RouteRule {
    RouteRule { kind, reasoning_effort: effort, models: models.to_vec() }
}

/// 设置里有一个本机的服务商和一个有密钥的云端服务商。
fn home() -> (Home, AppPaths) {
    let dir = std::env::temp_dir().join(format!("djg-p07-{}", djg_core::new_id()));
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
                ProviderEntry {
                    base_url: Some("http://localhost:11434/v1".into()),
                    models: vec![ModelInfo::new("llama3")],
                    ..Default::default()
                },
            );
        })
        .unwrap();
    config.credentials().set("deepseek", SECRET).unwrap();
    (Home(dir), paths)
}

#[test]
fn 规则存进配置文件再读回来而且每改一次规则版本号加一() {
    let (home, paths) = home();
    let config = ConfigStore::open(paths.clone());
    assert_eq!(config.get().routing, RoutingConfig::default(), "off until the user turns it on");

    let plan = rule(TaskKind::Plan, Some(ReasoningEffort::Max), &[cloud(), local()]);
    let review = rule(TaskKind::Review, None, &[local()]);
    config.update(|c| c.routing = c.routing.updated(true, vec![review.clone(), plan.clone()])).unwrap();
    let saved = config.get().routing.clone();
    assert_eq!((saved.enabled, saved.revision), (true, 1));
    assert_eq!(saved.rules, [plan.clone(), review.clone()], "stored in the fixed task order");
    assert!(saved.check().is_empty());

    // 只切开关：规则没变，版本不变
    config.update(|c| c.routing = c.routing.updated(false, c.routing.rules.clone())).unwrap();
    assert_eq!((config.get().routing.enabled, config.get().routing.revision), (false, 1));
    // 改了规则：版本加一
    let plan2 = rule(TaskKind::Plan, Some(ReasoningEffort::Max), &[local(), cloud()]);
    config.update(|c| c.routing = c.routing.updated(true, vec![plan2.clone(), review.clone()])).unwrap();
    assert_eq!(config.get().routing.revision, 2);

    // 配置文件里是看得懂的 TOML；重新打开读回来一模一样，引擎读到的也是它；密钥不在里面
    assert!(!paths.config_file().exists(), "legacy config.toml should be renamed after first update");
    let text = std::fs::read_to_string(paths.config_shard_file("models.toml")).unwrap();
    for expected in ["[routing]", "enabled = true", "revision = 2", "[[routing.rules]]", "kind = \"plan\""] {
        assert!(text.contains(expected), "{expected} is missing:\n{text}");
    }
    assert!(!text.contains(SECRET));
    let reopened = ConfigStore::open(paths);
    assert_eq!(reopened.get().routing, config.get().routing);
    assert_eq!(reopened.runtime_settings().routing, config.get().routing);
    drop(home);
}

#[test]
fn 老配置没有任务路由时默认关而且模型默认支持工具() {
    let (home, paths) = home();
    // 老版本写下的配置：没有 routing 一节，模型里也没有 tools
    std::fs::write(
        paths.config_file(),
        "[providers.ollama]\nbase_url = \"http://localhost:11434/v1\"\n\n[[providers.ollama.models]]\nid = \"llama3\"\n",
    )
    .unwrap();
    let config = ConfigStore::open(paths.clone());
    assert_eq!(config.get().routing, RoutingConfig::default());
    assert!(config.get().providers["ollama"].models[0].tools, "an existing model is assumed to use tools");
    assert!(config.provider_ids().contains(&"ollama".to_string()));

    // 默认的不写出来（不弄脏老配置）；标成不支持工具的写出来，读回来还是不支持
    config.update(|c| c.providers.get_mut("ollama").unwrap().models.push(ModelInfo::new("plain"))).unwrap();
    config
        .update(|c| {
            let model = c.providers.get_mut("ollama").unwrap().models.last_mut().unwrap();
            model.tools = false;
        })
        .unwrap();
    let text = std::fs::read_to_string(paths.config_shard_file("models.toml")).unwrap();
    assert_eq!(text.matches("tools = false").count(), 1, "{text}");
    assert!(!text.contains("tools = true"), "{text}");
    let reopened = ConfigStore::open(paths);
    let models = &reopened.get().providers["ollama"].models;
    assert_eq!((models[0].tools, models[1].tools), (true, false));
    drop(home);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 服务商在不在本机按服务地址算() {
    let (home, paths) = home();
    let config = ConfigStore::open(paths.clone());
    config
        .update(|c| {
            for (id, url) in [
                ("loopback", "http://127.0.0.1:8080/v1"),
                ("v6", "http://[::1]:8080/v1"),
                ("named", "http://localhost/v1"),
                ("lan", "http://192.168.1.20:11434/v1"),
                ("tunnel", "https://my-box.example.com/v1"),
                ("tricky", "https://localhost.evil.example/v1"),
            ] {
                c.providers.insert(
                    id.into(),
                    ProviderEntry {
                        base_url: Some(url.into()),
                        models: vec![ModelInfo::new("m")],
                        ..Default::default()
                    },
                );
            }
        })
        .unwrap();
    let app = boot_at(paths, tokio::runtime::Handle::current());
    let local_of = |id: &str| app.harness.provider(id).unwrap_or_else(|| panic!("{id} is configured")).local;
    assert_eq!(
        ["loopback", "v6", "named", "ollama", "lan", "tunnel", "tricky", "deepseek"].map(local_of),
        [true, true, true, true, false, false, false, false],
        "only addresses that stay on this machine count as local"
    );
    drop(home);
}

fn prefer(app: &djg_plugins::App, dir: &std::path::Path, model: &ModelRef) {
    std::fs::create_dir_all(dir).unwrap();
    let project_id = app.workbench.project_for(dir).unwrap();
    let recipient = app.harness.recipient_for(Some(model), None).expect("the provider exists");
    app.workbench
        .set_project_model(&ProjectModel {
            project_id,
            provider_id: model.provider.clone(),
            model_id: model.model.clone(),
            reasoning_effort: None,
            context_limit: None,
            recipient,
            updated_at: 0,
        })
        .unwrap();
}

fn codes(outcome: &Outcome) -> Vec<Vec<&'static str>> {
    match outcome {
        Outcome::Blocked(blocked) => {
            blocked.rejected.iter().map(|r| r.missing.iter().map(Missing::code).collect()).collect()
        }
        other => panic!("expected no usable candidate: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 账本的预算会让云端候选被跳过项目选了本机模型就绝不转云() {
    let (home, paths) = home();
    let app = boot_at(paths, tokio::runtime::Handle::current());
    let project = home.0.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let input = [Part::text("plan it")];
    let plan = |session: Option<&str>| {
        app.harness
            .plan_route(&RouteQuery { kind: TaskKind::Plan, workspace: &project, session, input: &input })
            .unwrap()
    };
    app.config
        .update(|c| {
            c.routing = c.routing.updated(true, vec![rule(TaskKind::Plan, None, &[cloud(), local()])]);
            // 云端有单价，本地模型的单价填 0；一个极小的「停止」预算：任何收费的请求都放不下
            for (provider, model, price) in [("deepseek", "deepseek-v4-flash", 1_000_000), ("ollama", "llama3", 0)] {
                c.billing.prices.push(ModelRate {
                    provider_id: provider.into(),
                    model_id: model.into(),
                    currency: "CNY".into(),
                    input: price,
                    cache_read: price,
                    cache_write: price,
                    output: price,
                    confirmed_on: None,
                    images_as_input: true,
                });
            }
            c.billing.budgets.push(Budget {
                id: "tiny".into(),
                name: "tiny".into(),
                scope: BudgetScope::Global,
                target: None,
                period: BudgetPeriod::Day,
                currency: "CNY".into(),
                amount_micros: 1,
                mode: BudgetMode::Stop,
                utc: false,
            });
        })
        .unwrap();

    // 云端候选的预留放不进预算：被跳过，缺的条件是「价格/预算」；本地的单价是 0，放得下
    let Outcome::Chosen(choice) = plan(None) else { panic!("the free local model fits") };
    assert_eq!(choice.model, local());
    assert_eq!(choice.skipped.len(), 1);
    assert_eq!(choice.skipped[0].model, cloud());
    assert!(matches!(choice.skipped[0].missing.as_slice(), [Missing::Price(_)]), "{:?}", choice.skipped);
    // 估价没有登记任何请求
    assert_eq!(app.billing.workbench().totals(&Default::default()).unwrap().requests, 0);

    // 预算放宽了：云端排在前面，选云端；这笔估价是个具体的金额
    app.config.update(|c| c.billing.budgets[0].amount_micros = 1_000_000_000).unwrap();
    let Outcome::Chosen(choice) = plan(None) else { panic!("the cloud model fits now") };
    assert_eq!(choice.model, cloud());
    let at_most = choice.quote.at_most.expect("a priced model has an estimate");
    assert_eq!((at_most.currency.as_str(), at_most.units > 0), ("CNY", true));

    // 项目选了本机模型：云端候选一律不要，不管预算多宽
    prefer(&app, &project, &local());
    let Outcome::Chosen(choice) = plan(None) else { panic!("the local model is the only candidate") };
    assert_eq!(choice.model, local());
    assert_eq!(choice.skipped[0].missing, [Missing::LocalOnly]);
    app.config.update(|c| c.routing = c.routing.updated(true, vec![rule(TaskKind::Plan, None, &[cloud()])])).unwrap();
    assert_eq!(codes(&plan(None)), [["local_only"]], "better no answer than sending a local project to the cloud");
    drop(home);
}
