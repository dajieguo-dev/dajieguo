//! 插件中心的无界面入口。默认只打印主版本插件，不启动模型或 MCP。
use anyhow::Result;
use clap::Subcommand;
use djg_plugins::community::{Action, Center};
use djg_plugins::{AppPaths, ConfigStore};

#[derive(Subcommand)]
pub enum Command {
    #[command(about = ::djg_l10n::t!("列出社区插件、已安装版本和启用状态"))]
    List,
    #[command(about = ::djg_l10n::t!("从 GitHub 刷新插件清单"))]
    Refresh,
    #[command(about = ::djg_l10n::t!("安装并启用插件，或切换到已安装的版本"))]
    Enable {
        id: String,
        #[arg(long,help = ::djg_l10n::t!("同步并切换到指定上游版本或完整标签"))]
        upstream: Option<String>,
    },
    #[command(about = ::djg_l10n::t!("停用插件"))]
    Disable { id: String },
    #[command(about = ::djg_l10n::t!("更新已安装的插件"))]
    Update { id: String },
    #[command(about = ::djg_l10n::t!("回退到上一个版本"))]
    Rollback { id: String },
    #[command(about = ::djg_l10n::t!("移除插件"))]
    Remove { id: String },
    #[command(about = ::djg_l10n::t!("停用全部社区插件"))]
    Default,
}

pub fn run(action: Option<Command>) -> Result<()> {
    let Some(action) = action else {
        for id in djg_plugins::default_plugins().order()? {
            println!("{id}");
        }
        return Ok(());
    };
    let paths = AppPaths::discover();
    let center = Center::open(&paths);
    if let Some(error) = center.problem() {
        anyhow::bail!("{error}");
    }
    let snapshot = center.snapshot();
    let apply = |action, id: &str| center.apply(&snapshot, action, id);
    match action {
        Command::List => Ok(()),
        Command::Refresh => tokio::runtime::Runtime::new()?.block_on(center.refresh(ConfigStore::open(paths))),
        Command::Enable { id, upstream: None } => apply(Action::Enable, &id),
        Command::Enable { id, upstream: Some(version) } => tokio::runtime::Runtime::new()?
            .block_on(center.sync_release(snapshot.clone(), ConfigStore::open(paths), &id, &version)),
        Command::Disable { id } => apply(Action::Disable, &id),
        Command::Update { id } => apply(Action::Update, &id),
        Command::Rollback { id } => apply(Action::Rollback, &id),
        Command::Remove { id } => apply(Action::Remove, &id),
        Command::Default => apply(Action::Default, ""),
    }
    .map_err(anyhow::Error::msg)?;

    let state = center.snapshot();
    let items: Vec<_> = state
        .packages()
        .map(|package| {
            let local = state.local(&package.id);
            serde_json::json!({
                "id": package.id, "name": package.name, "kind": package.kind,
                "version": package.version_text(), "description": package.description(),
                "enabled": local.is_some_and(|item| item.enabled),
                "installed": local.map(|item| item.package.version_text()),
                "previous": local.and_then(|item| item.previous.as_ref()).map(|p| p.version_text()),
                "upstream":local.and_then(|i|i.package.upstream.as_ref()),
                "previous_upstream":local.and_then(|i|i.previous.as_ref()).and_then(|p|p.upstream.as_ref()),
                "releases":state.releases(&package.id).map(|p|serde_json::json!({"upstream":p.upstream,"sha256":p.sha256,"prompts":p.prompts})).collect::<Vec<_>>(),
                "installed_sha256":local.map(|i|&i.package.sha256),
                "sha256": package.sha256, "prompts": package.prompts,
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&items)?);
    Ok(())
}

#[cfg(test)]
mod plugins_command_clap_tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct PluginsCli {
        #[command(subcommand)]
        action: Option<Command>,
    }

    #[test]
    fn 社区插件子命令参数解析与必填校验() {
        assert!(PluginsCli::try_parse_from(["djg"]).unwrap().action.is_none());
        assert!(matches!(PluginsCli::try_parse_from(["djg", "list"]).unwrap().action, Some(Command::List)));
        assert!(matches!(PluginsCli::try_parse_from(["djg", "refresh"]).unwrap().action, Some(Command::Refresh)));
        assert!(matches!(PluginsCli::try_parse_from(["djg", "default"]).unwrap().action, Some(Command::Default)));

        match PluginsCli::try_parse_from(["djg", "enable", "pkg-a"]).unwrap().action {
            Some(Command::Enable { id, upstream }) => {
                assert_eq!(id, "pkg-a");
                assert_eq!(upstream, None);
            }
            _ => panic!("解析结果应为 Enable pkg-a"),
        }
        match PluginsCli::try_parse_from(["djg", "enable", "pkg-a", "--upstream", "v1.2.3"]).unwrap().action {
            Some(Command::Enable { id, upstream }) => {
                assert_eq!(id, "pkg-a");
                assert_eq!(upstream.as_deref(), Some("v1.2.3"));
            }
            _ => panic!("解析结果应为带 upstream 的 Enable pkg-a"),
        }

        for name in ["disable", "update", "rollback", "remove"] {
            assert!(PluginsCli::try_parse_from(["djg", name]).is_err(), "{name} 缺少 id 应报错");
        }
        assert!(PluginsCli::try_parse_from(["djg", "enable", "pkg-a", "--unknown"]).is_err());
    }
}
