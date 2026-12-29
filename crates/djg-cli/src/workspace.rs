//! 不启动模型、MCP 或日志服务，直接管理本机工作区。
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use djg_plugins::workbench::workspace::Workspace;
use djg_plugins::workbench::{Workbench, canonical};

#[derive(Args)]
pub struct WorkspaceArgs {
    #[arg(long, global=true, conflicts_with="id", help=::djg_l10n::t!("主项目目录，默认当前目录"))]
    cwd: Option<PathBuf>,
    #[arg(long, global=true, help=::djg_l10n::t!("工作区 ID"))]
    id: Option<String>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    #[command(about=::djg_l10n::t!("创建独立工作区，可选关联目录"))]
    Create {
        #[arg(long, help=::djg_l10n::t!("工作区名称"))]
        name: String,
        folders: Vec<PathBuf>,
    },
    #[command(about=::djg_l10n::t!("列出本机工作区"))]
    List,
    #[command(about=::djg_l10n::t!("启用或重命名工作区，保留已有记忆"))]
    Init {
        #[arg(long, help=::djg_l10n::t!("工作区名称"))]
        name: Option<String>,
    },
    #[command(about=::djg_l10n::t!("关联一个或多个目录并启用工作区"))]
    Add {
        #[arg(required = true)]
        folders: Vec<PathBuf>,
    },
    #[command(about=::djg_l10n::t!("解除目录关联，保留磁盘上的文件"))]
    Remove {
        #[arg(required = true)]
        folders: Vec<PathBuf>,
    },
    #[command(about=::djg_l10n::t!("停用工作区，保留目录列表和记忆"))]
    Disable,
    #[command(about=::djg_l10n::t!("删除独立工作区及其记忆，保留所有关联目录"))]
    Delete,
    #[command(about=::djg_l10n::t!("查看工作区、目录状态和记忆文件路径"))]
    Show,
}

pub fn run(args: WorkspaceArgs) -> Result<()> {
    let paths = djg_plugins::AppPaths::discover();
    let wb = Workbench::open(&paths);
    let action = args.action.unwrap_or(Action::Show);
    if matches!(action, Action::List) {
        let entries: Vec<_> = wb
            .workspaces()
            .map_err(anyhow::Error::msg)?
            .into_iter()
            .map(|entry| {
                serde_json::json!({
                    "id": entry.id,
                    "name": entry.name,
                    "enabled": entry.enabled,
                    "independent": entry.independent,
                    "folder_count": entry.folders.len(),
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }
    if matches!(action, Action::Delete) {
        let Some(id) = args.id else {
            bail!("{}", ::djg_l10n::t!("删除工作区需要指定 --id。"));
        };
        wb.delete_workspace(&id).map_err(anyhow::Error::msg)?;
        println!("{}", serde_json::to_string_pretty(&serde_json::json!({"id": id, "deleted": true}))?);
        return Ok(());
    }
    if let Action::Create { name, folders } = action {
        let cwd = args.cwd.unwrap_or(std::env::current_dir()?);
        let mut ws = wb.new_workspace().map_err(anyhow::Error::msg)?;
        ws.name = name;
        for folder in folders {
            ws.add(&cwd.join(folder)).map_err(anyhow::Error::msg)?;
        }
        wb.save_workspace(&ws, None).map_err(anyhow::Error::msg)?;
        return print_workspace(&wb, &ws);
    }
    let mut ws = if let Some(id) = args.id {
        wb.workspace_by_id(&id).map_err(anyhow::Error::msg)?
    } else {
        let primary = canonical(&std::path::absolute(args.cwd.unwrap_or_else(|| PathBuf::from(".")))?);
        if !primary.is_dir() {
            bail!("{}", ::djg_l10n::t!("这个位置不是文件夹。"));
        }
        let global = djg_plugins::ConfigStore::open(paths).default_workspace();
        if primary == canonical(&global) {
            bail!("{}", ::djg_l10n::t!("请先选择主项目目录，全局任务不支持关联目录。"));
        }
        wb.workspace(&primary).map_err(anyhow::Error::msg)?
    };
    let base = if ws.independent { std::env::current_dir()? } else { ws.primary.clone() };
    let save = !matches!(action, Action::Show);
    match action {
        Action::Show => {}
        Action::Create { .. } | Action::List | Action::Delete => unreachable!("handled before selecting workspace"),
        Action::Init { name } => {
            ws.enabled = true;
            if let Some(name) = name {
                ws.name = name.trim().into();
            }
        }
        Action::Add { folders } => {
            for folder in folders {
                ws.add(&base.join(folder)).map_err(anyhow::Error::msg)?;
            }
        }
        Action::Remove { folders } => {
            for folder in folders {
                // 失效的关联也能按原路径移除，不能跟随替换后的符号链接误删另一项。
                let target = std::path::absolute(base.join(folder))?;
                let exact = ws.folders.iter().position(|f| f.path == target);
                let Some(ix) = exact.or_else(|| {
                    let path = canonical(Path::new(&target));
                    ws.folders.iter().position(|f| f.path == path)
                }) else {
                    bail!("{}", ::djg_l10n::t!("未关联此目录：{}", target.display()));
                };
                ws.folders.remove(ix);
            }
        }
        Action::Disable => ws.enabled = false,
    }
    if save {
        wb.save_workspace(&ws, None).map_err(anyhow::Error::msg)?;
    }
    print_workspace(&wb, &ws)
}

fn print_workspace(wb: &Workbench, ws: &Workspace) -> Result<()> {
    let file = wb.workspace_file(&ws.id).map_err(anyhow::Error::msg)?;
    let folders: Vec<_> =
        ws.folders.iter().map(|f| serde_json::json!({"path":f.path,"available":f.available()})).collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "id":ws.id,"enabled":ws.enabled,"primary":(!ws.independent).then_some(&ws.primary),"working_directory":ws.primary,"independent":ws.independent,"name":ws.name,"folders":folders,"memory_file":file
        }))?
    );
    Ok(())
}
