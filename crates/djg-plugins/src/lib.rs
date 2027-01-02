//! Dajieguo 内置插件：模型适配器、工具、沙箱、权限、提示词、技能、配置与会话存储，
//! 以及把它们拼成 `Harness` 的默认组装（`boot`）。

pub mod anthropic;
pub(crate) mod atomic;
pub mod auditlog;
pub mod balance;
pub mod billing;
pub mod boot;
pub mod browser;
pub mod community;
pub mod config;
pub mod credentials;
pub mod demo;
pub mod export;
pub mod file_parse;
pub mod gateway;
pub mod gemini;
pub mod git;
mod llm_http;
pub use llm_http::ensure_tls_provider;
pub mod mcp;
pub mod netlog;
pub mod openai_chat;
pub mod openai_responses;
pub mod paths;
pub mod permission;
pub mod plugins;
pub mod pricing;
pub mod protocol_detect;
pub mod prompts;
pub mod review;
pub mod sandbox;
pub mod scheduler;
pub mod shell_env;
pub mod skill_manager;
pub mod skills;
pub mod storage;
pub mod store_jsonl;
pub mod sync;
pub mod templates;
pub(crate) mod text_search;
pub mod tool_import;
pub mod tools;
pub mod update_feed;
pub mod workbench;
pub mod worktree;

/// 按设置里的界面语言切换当前语言（`auto` 就按系统语言）。每次读取配置之后都调一遍：
/// 启动时在 `boot` 里，用户在设置里改了之后在应用这边再调。
pub fn apply_locale(config: &Config) -> usize {
    let ix = djg_l10n::released_setting(Some(config.ui.locale.as_str()));
    djg_l10n::set_index(ix);
    ix
}

pub use boot::{App, boot, boot_at, boot_with_plugins};
pub use config::{Config, ConfigStore, KeySource, ProviderEntry};
pub use paths::AppPaths;
pub use plugins::{AppPlugin, AppPlugins, Services, default_plugins};

pub use llm_http::is_local as is_local_model_url;
pub use llm_http::redacted_origin;

pub mod checkpoint;
