//! 可选的账号与配置同步（默认不登录也能完整本地使用，登录仅用于同步用户勾选的内容）。
//!
//! - 配置按条目白名单同步，权限/沙箱/MCP/本机路径永不进同步；
//! - 游标与基准快照放在 `<数据目录>/sync/state.json`，不放进 `Config`；
//! - 凭据密钥同步是独立开关（默认关），启用时走 Argon2id + XChaCha20-Poly1305 端到端加密。

pub mod assets;
pub mod auth;
pub mod crypto;
pub mod merge;
pub mod scope;
mod service;
pub mod state;

pub use auth::{AccountDevice, AccountProfile, AuthError};
pub use scope::SyncCategories;
pub use service::{KeyEnvelopeDto, PairChoice, SyncRunState, SyncService, SyncStatus};
pub use state::SyncState;

pub const DEFAULT_ACCOUNT_URL: &str = "https://account.dajieguo.dev";
pub const ACCOUNT_URL_ENV: &str = "DAJIEGUO_ACCOUNT_URL";
pub const CRED_DEK: &str = "account:dek";

pub fn env_account_url() -> Option<String> {
    std::env::var(ACCOUNT_URL_ENV).ok().map(|s| s.trim().trim_end_matches('/').to_string()).filter(|s| !s.is_empty())
}

pub fn account_base_url() -> String {
    env_account_url().unwrap_or_else(|| DEFAULT_ACCOUNT_URL.to_string())
}

/// 校验同步服务地址：非回环地址强制 HTTPS，且不允许内嵌账号、密码、查询串或片段。
pub fn validate_server_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let u =
        reqwest::Url::parse(trimmed).map_err(|e| ::djg_l10n::t!("同步服务地址格式不正确：{e}"; e: e).to_string())?;
    if !u.username().is_empty() || u.password().is_some() {
        return Err(::djg_l10n::t!("同步服务地址不能包含用户名或密码").to_string());
    }
    if u.query().is_some() || u.fragment().is_some() {
        return Err(::djg_l10n::t!("同步服务地址不能包含查询参数或片段").to_string());
    }
    let host = u.host_str().unwrap_or_default();
    let loopback = matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
    if u.scheme() == "https" || (u.scheme() == "http" && loopback) {
        Ok(u.as_str().trim_end_matches('/').to_string())
    } else {
        Err(::djg_l10n::t!("账号服务地址必须使用 HTTPS（本机回环测试地址除外）").to_string())
    }
}

pub fn device_name() -> String {
    for var in ["COMPUTERNAME", "HOSTNAME"] {
        if let Ok(v) = std::env::var(var) {
            let t = v.trim();
            if !t.is_empty() && t.len() <= 64 {
                return t.to_string();
            }
        }
    }
    format!("Dajieguo ({})", std::env::consts::OS)
}
