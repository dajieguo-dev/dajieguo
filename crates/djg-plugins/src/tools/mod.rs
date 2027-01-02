//! 内置工具集。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use djg_computer::ComputerHost;
use djg_core::HarnessBuilder;
use serde_json::Value;

use crate::browser::BrowserHost;
use crate::config::ConfigStore;
use crate::workbench::Workbench;

mod agent;
mod bash;
mod batch_read;
mod browser;
mod compact_obs;
mod computer;
#[cfg(test)]
mod context_tests;
pub(crate) mod fs;
mod memory;
mod misc;
mod office;
mod recovery;
pub use computer::ComputerTool;
pub use recovery::{Record as AutomationRecord, acknowledge_checkpoint, automation_checkpoints};
pub(crate) use recovery::{reactivate_timeline, retire_timeline};
#[cfg(test)]
mod role_tests;
mod search;
pub(crate) mod web_search;

/// 注册全部内置工具。注册顺序固定（影响提示词前缀缓存）。
pub fn register_all(
    b: &mut HarnessBuilder,
    config: Arc<ConfigStore>,
    computer: Arc<ComputerHost>,
    browser: Arc<BrowserHost>,
    workbench: Arc<Workbench>,
) {
    let services = Resources { config: &config, computer: &computer, browser: &browser, workbench: &workbench };
    for (_, register) in GROUPS {
        register(b, &services);
    }
}

pub(crate) struct Resources<'a> {
    pub config: &'a Arc<ConfigStore>,
    pub computer: &'a Arc<ComputerHost>,
    pub browser: &'a Arc<BrowserHost>,
    pub workbench: &'a Arc<Workbench>,
}

impl<'a> From<&'a crate::Services> for Resources<'a> {
    fn from(s: &'a crate::Services) -> Self {
        Self { config: &s.config, computer: &s.computer, browser: &s.browser, workbench: &s.workbench }
    }
}

type Register = fn(&mut HarnessBuilder, &Resources<'_>);

// 顺序影响提示词前缀缓存，新增工具组接在最后。
pub(crate) const GROUPS: &[(&str, Register)] = &[
    ("tools.shell", |b, s| {
        b.tool(Arc::new(bash::BashTool::new(s.config.clone(), s.workbench.clone())));
    }),
    ("tools.read", |b, _| {
        b.tool(Arc::new(fs::ReadTool));
        b.tool(Arc::new(fs::ReadOutputTool));
    }),
    ("tools.write", |b, _| {
        b.tool(Arc::new(fs::WriteTool));
        b.tool(Arc::new(fs::EditTool));
    }),
    ("tools.search", |b, s| {
        b.tool(Arc::new(fs::LsTool::new(s.config.paths().home.clone())));
        b.tool(Arc::new(search::GlobTool::new(s.config.paths().home.clone())));
        b.tool(Arc::new(search::GrepTool::new(s.config.paths().home.clone())));
    }),
    ("tools.interaction", |b, _| {
        b.tool(Arc::new(misc::TodoWriteTool));
        b.tool(Arc::new(misc::AskUserQuestionTool));
    }),
    ("tools.fetch", |b, s| {
        b.tool(Arc::new(misc::WebFetchTool::new(s.config.clone())));
    }),
    ("tools.computer", |b, s| {
        b.tool(Arc::new(computer::ComputerTool::new(s.config.clone(), s.computer.clone())));
    }),
    ("tools.skill", |b, _| {
        b.tool(Arc::new(misc::SkillTool));
    }),
    ("tools.agents", |b, _| {
        b.tool(Arc::new(agent::SubagentTool));
        b.tool(Arc::new(agent::JobOutputTool));
        b.tool(Arc::new(agent::JobKillTool));
    }),
    ("tools.plan", |b, _| {
        b.tool(Arc::new(agent::ExitPlanModeTool));
    }),
    ("tools.memory", |b, _| {
        b.tool(Arc::new(memory::ProposeMemoryTool));
    }),
    ("tools.browser", |b, s| {
        b.tool(Arc::new(browser::BrowserTool::new(s.browser.clone(), s.config.clone())));
    }),
    ("tools.web-search", |b, s| {
        b.tool(Arc::new(web_search::WebSearchTool::new(s.config.clone())));
    }),
    ("tools.office", |b, s| {
        office::register(b, s.config.clone());
    }),
    ("tools.batch-read", |b, s| {
        b.tool(Arc::new(batch_read::BatchReadTool::new(s.config.paths().home.clone())));
    }),
    ("tools.skill-search", |b, _| {
        b.tool(Arc::new(misc::SkillSearchTool));
    }),
];

/// 离线演示只给模拟模型读文件和改文件两个工具，别的碰不到。
pub(crate) fn register_demo(b: &mut HarnessBuilder) {
    b.tool(Arc::new(fs::ReadTool));
    b.tool(Arc::new(fs::EditTool));
}

pub(crate) fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| ::djg_l10n::t!("缺少必填参数 `{key}`（字符串）"; key: key))
}

pub(crate) fn opt_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str).filter(|s| !s.is_empty())
}

pub(crate) fn opt_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64))
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    })
}

pub(crate) fn opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool().or_else(|| v.as_str().map(|s| s.eq_ignore_ascii_case("true"))))
}

/// 参数 `path` 解析成的绝对路径（相对路径按工作区算）；没给就是 `default`（没有默认值就没有路径）。
/// 工具用它回答「这次调用会碰哪些路径」，项目的上下文排除规则据此判断。
pub(crate) fn path_arg(args: &Value, workspace: &Path, default: Option<&Path>) -> Vec<PathBuf> {
    match opt_str(args, "path") {
        Some(raw) => vec![djg_core::tool::resolve_path(workspace, raw)],
        None => default.map(|path| vec![path.to_path_buf()]).unwrap_or_default(),
    }
}

/// 展示用路径：工作区内用相对路径，家目录下用 `~`。
pub(crate) fn display_path(workspace: &Path, p: &Path) -> String {
    if let Ok(rel) = p.strip_prefix(workspace) {
        let s = rel.to_string_lossy().to_string();
        return if s.is_empty() { ".".to_string() } else { s };
    }
    if let Some(home) = dirs::home_dir()
        && let Ok(rel) = p.strip_prefix(&home)
    {
        return format!("~/{}", rel.to_string_lossy());
    }
    p.to_string_lossy().to_string()
}

pub(crate) fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return dirs::home_dir().unwrap_or_default();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return dirs::home_dir().unwrap_or_default().join(rest);
    }
    PathBuf::from(raw)
}
