//! 网关鉴权与密钥生命周期管理（借鉴 magpie `internal/access`）。
//!
//! 规则：
//! - 支持本机回环免鉴权（默认），同时对免鉴权回环请求强制校验 `Host`、`Sec-Fetch-Site` 与 `Origin`，防止 DNS 重绑定与跨站网页滥用；
//! - 携带 `X-Forwarded-For` / `Forwarded` / `X-Real-IP` / `X-Forwarded-Host` / `X-Forwarded-Proto` / `CF-Connecting-IP` / `True-Client-IP` / `Via` 的请求一律视作外部代理流量，必须持有效网关密钥；
//! - 支持 IPv4-mapped IPv6（如 `::ffff:127.0.0.1`）归一化判定；
//! - 未知、已停用或已过期的 `sk-djg-*` 托管密钥即使来自本机也返回 401；
//! - 明文密钥仅在创建时返回一次，平时以 `sk-djg-ab12…cd34` 形式展示，真实值只存 `credentials.json`（0600）。

use std::net::IpAddr;

use chrono::Utc;
use http::{HeaderMap, StatusCode};
use indexmap::IndexMap;
use uuid::Uuid;

use crate::auditlog::{AuditEntry, AuditKind, AuditLog};
use crate::config::ConfigStore;

use super::settings::{GATEWAY_KEY_PREFIX, GatewayKeyEntry, MAX_GATEWAY_KEYS, gateway_credential_key};

/// 鉴权通过后的调用方身份。
#[derive(Clone, Debug)]
pub enum CallerAuth {
    /// 通过了具名托管密钥验证。
    Key(GatewayKeyEntry),
    /// 本机回环直接访问（未开启 `require_auth_on_loopback`）。
    Loopback { label: String },
}

impl CallerAuth {
    pub fn label(&self) -> String {
        match self {
            Self::Key(entry) => entry.display_name().to_string(),
            Self::Loopback { label } => label.clone(),
        }
    }

    pub fn key_id(&self) -> Option<&str> {
        match self {
            Self::Key(entry) => Some(entry.id.as_str()),
            Self::Loopback { .. } => None,
        }
    }

    pub fn auth_mode(&self) -> &'static str {
        match self {
            Self::Key(_) => "key",
            Self::Loopback { .. } => "loopback",
        }
    }

    pub fn allows(&self, target: &str) -> bool {
        match self {
            Self::Key(entry) => model_allowed(&entry.allowed_models, target),
            Self::Loopback { .. } => true,
        }
    }

    pub fn aliases(&self) -> Option<&IndexMap<String, String>> {
        match self {
            Self::Key(entry) if !entry.aliases.is_empty() => Some(&entry.aliases),
            _ => None,
        }
    }
}

/// 鉴权失败详情（供 HTTP 响应与审计日志使用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    pub via_proxy: bool,
    pub key_id: Option<String>,
    pub caller_hint: String,
}

/// 判断目标模型是否被密钥允许列表放行。
/// `allowed_models` 为空表示全部放行；支持 `*`、`provider/*`、`group/*` 或精确匹配（忽略大小写）。
pub fn model_allowed(allowed_models: &[String], target: &str) -> bool {
    if allowed_models.is_empty() {
        return true;
    }
    let t = target.trim().to_ascii_lowercase();
    allowed_models.iter().any(|raw| {
        let pat = raw.trim().to_ascii_lowercase();
        if pat.is_empty() {
            return false;
        }
        if pat == "*" || pat == t {
            return true;
        }
        if let Some(prefix) = pat.strip_suffix("/*") {
            return t.split_once('/').is_some_and(|(p, _)| p == prefix);
        }
        false
    })
}

/// 从请求头或查询参数中收集全部候选凭证（保序去重，兼容多头共存场景）。
pub fn extract_caller_tokens(headers: &HeaderMap, query: Option<&str>) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut push_unique = |raw: &str| {
        let tok = raw.trim();
        if !tok.is_empty() && !tokens.iter().any(|existing: &String| existing == tok) {
            tokens.push(tok.to_string());
        }
    };

    for val in headers.get_all(http::header::AUTHORIZATION) {
        if let Ok(text) = val.to_str() {
            let trimmed = text.trim();
            if trimmed.len() > 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
                push_unique(&trimmed[7..]);
            }
        }
    }
    for name in ["x-api-key", "x-goog-api-key", "api-key"] {
        for val in headers.get_all(name) {
            if let Ok(text) = val.to_str() {
                push_unique(text);
            }
        }
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some((k, v)) = pair.split_once('=')
                && k == "key"
                && !v.trim().is_empty()
            {
                push_unique(&pct_decode(v.trim()));
            }
        }
    }
    tokens
}

/// 兼容单令牌读取场景。
pub fn extract_caller_token(headers: &HeaderMap, query: Option<&str>) -> Option<String> {
    extract_caller_tokens(headers, query).into_iter().next()
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 常量时间字节比较，避免时序侧信道。
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 检测是否携带反向代理转发头（一旦携带即视作外部流量，不允许回环免鉴权）。
pub fn has_proxy_forwarding_headers(headers: &HeaderMap) -> bool {
    [
        "x-forwarded-for",
        "forwarded",
        "x-real-ip",
        "x-forwarded-host",
        "x-forwarded-proto",
        "cf-connecting-ip",
        "true-client-ip",
        "via",
    ]
    .iter()
    .any(|name| headers.contains_key(*name))
}

fn is_loopback_hostname(host: &str) -> bool {
    let clean = host.trim().trim_matches(['[', ']']);
    if clean.eq_ignore_ascii_case("localhost") || clean.ends_with(".localhost") {
        return true;
    }
    clean.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
}

/// 校验 HTTP `Host` 请求头是否为本机回环地址（防 DNS 重绑定攻击）。
pub fn is_loopback_host(host_header: &str) -> bool {
    let trimmed = host_header.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((ip, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() && !after.starts_with(':') {
            return false;
        }
        return is_loopback_hostname(ip);
    }
    // 处理 `127.0.0.1:3426` 或 `localhost:3426`；同时兼容裸 IPv6 `::1`
    if trimmed.matches(':').count() == 1
        && let Some((host, port)) = trimmed.split_once(':')
    {
        return port.chars().all(|c| c.is_ascii_digit()) && is_loopback_hostname(host);
    }
    is_loopback_hostname(trimmed)
}

/// 校验浏览器 `Origin` 请求头是否为本机回环来源。
pub fn is_loopback_origin(origin: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(origin.trim()) else {
        return false;
    };
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    url.host_str().is_some_and(is_loopback_hostname)
}

fn client_label(headers: &HeaderMap, token: Option<&str>) -> String {
    if let Some(tok) = token
        && let Some(agent) = tok.strip_prefix("dajieguo-").or_else(|| tok.strip_prefix("djg-"))
        && !agent.trim().is_empty()
    {
        return agent.trim().chars().take(32).collect();
    }
    if let Some(ua) = headers.get(http::header::USER_AGENT).and_then(|v| v.to_str().ok()) {
        let first = ua.trim().split(['/', ' ']).next().unwrap_or("").trim();
        if !first.is_empty() {
            return first.chars().take(32).collect();
        }
    }
    "local".to_string()
}

/// 校验一个入站 HTTP 请求。
pub fn authenticate(
    remote_ip: IpAddr,
    headers: &HeaderMap,
    query: Option<&str>,
    config: &ConfigStore,
    require_auth_override: Option<bool>,
) -> Result<CallerAuth, AuthError> {
    let cfg = config.get();
    let gw = &cfg.gateway;
    let canon_ip = remote_ip.to_canonical();
    let via_proxy = has_proxy_forwarding_headers(headers);
    let is_local = canon_ip.is_loopback() && !via_proxy;
    let require_auth = !is_local || require_auth_override.unwrap_or(gw.require_auth_on_loopback);
    let tokens = extract_caller_tokens(headers, query);
    let caller_hint = client_label(headers, tokens.first().map(String::as_str));

    if !tokens.is_empty() {
        let creds = config.credentials();
        let now = Utc::now().timestamp_millis();
        let mut matched_enabled: Option<GatewayKeyEntry> = None;
        let mut matched_disabled: Option<GatewayKeyEntry> = None;
        let mut matched_expired: Option<GatewayKeyEntry> = None;
        let saw_managed_prefix = tokens.iter().any(|t| t.starts_with(GATEWAY_KEY_PREFIX));

        // 完整遍历所有密钥，避免提前返回泄漏匹配位置
        for entry in &gw.keys {
            let Some(secret) = creds.get(&gateway_credential_key(&entry.id)) else {
                continue;
            };
            let matched = tokens.iter().any(|tok| ct_eq(tok.as_bytes(), secret.as_bytes()));
            if !matched {
                continue;
            }
            if !entry.enabled {
                if matched_disabled.is_none() {
                    matched_disabled = Some(entry.clone());
                }
            } else if entry.is_expired(now) {
                if matched_expired.is_none() {
                    matched_expired = Some(entry.clone());
                }
            } else if matched_enabled.is_none() {
                matched_enabled = Some(entry.clone());
            }
        }

        if let Some(entry) = matched_enabled {
            return Ok(CallerAuth::Key(entry));
        }
        if let Some(entry) = matched_expired {
            return Err(AuthError {
                status: StatusCode::UNAUTHORIZED,
                code: "key_expired",
                message: ::djg_l10n::t!("该网关密钥已过期，请重新创建。").to_string(),
                via_proxy,
                key_id: Some(entry.id.clone()),
                caller_hint: entry.display_name().to_string(),
            });
        }
        if let Some(entry) = matched_disabled {
            return Err(AuthError {
                status: StatusCode::UNAUTHORIZED,
                code: "key_disabled",
                message: ::djg_l10n::t!("该网关密钥已被停用。").to_string(),
                via_proxy,
                key_id: Some(entry.id.clone()),
                caller_hint: entry.display_name().to_string(),
            });
        }
        if saw_managed_prefix {
            return Err(AuthError {
                status: StatusCode::UNAUTHORIZED,
                code: "invalid_api_key",
                message: ::djg_l10n::t!("无效或已吊销的网关密钥。").to_string(),
                via_proxy,
                key_id: None,
                caller_hint,
            });
        }
    }

    if require_auth {
        return Err(AuthError {
            status: StatusCode::UNAUTHORIZED,
            code: "unauthorized",
            message: ::djg_l10n::t!("缺少有效的网关密钥，请在「设置 → API 网关」中创建密钥。").to_string(),
            via_proxy,
            key_id: None,
            caller_hint,
        });
    }

    // 本机免密模式下的浏览器与 DNS 重绑定防护：非回环 Host、cross-site 请求与外部网页 Origin 一律拦截。
    if let Some(host) = headers.get(http::header::HOST).and_then(|v| v.to_str().ok())
        && !is_loopback_host(host)
    {
        return Err(AuthError {
            status: StatusCode::FORBIDDEN,
            code: "invalid_host",
            message: ::djg_l10n::t!("本机免密模式拒绝非回环 Host 请求，请改用网关密钥或通过 127.0.0.1 访问。")
                .to_string(),
            via_proxy,
            key_id: None,
            caller_hint,
        });
    }
    if let Some(sfs) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok())
        && sfs.trim().eq_ignore_ascii_case("cross-site")
    {
        return Err(AuthError {
            status: StatusCode::FORBIDDEN,
            code: "cross_site_blocked",
            message: ::djg_l10n::t!("本机免密模式已拦截跨站浏览器请求，请携带有效网关密钥。").to_string(),
            via_proxy,
            key_id: None,
            caller_hint,
        });
    }
    if let Some(origin) = headers.get(http::header::ORIGIN).and_then(|v| v.to_str().ok())
        && !is_loopback_origin(origin)
    {
        return Err(AuthError {
            status: StatusCode::FORBIDDEN,
            code: "cross_origin_blocked",
            message: ::djg_l10n::t!("本机免密模式拒绝来自外部网页 Origin 的请求，请携带有效网关密钥。").to_string(),
            via_proxy,
            key_id: None,
            caller_hint,
        });
    }

    Ok(CallerAuth::Loopback { label: caller_hint })
}

/// 生成一条新的高熵网关密钥明文与脱敏前缀。
fn generate_secret() -> Result<(String, String), String> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|e| ::djg_l10n::t!("生成随机密钥失败：{e}"; e: e))?;
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let secret = format!("{GATEWAY_KEY_PREFIX}{hex}");
    let prefix = format!("{GATEWAY_KEY_PREFIX}{}…{}", &hex[..6], &hex[hex.len() - 4..]);
    Ok((secret, prefix))
}

fn record_global_key_event(action: &str, id: &str, name: &str) {
    if let Some(global) = AuditLog::global() {
        global.record(AuditEntry {
            id: String::new(),
            timestamp_ms: Utc::now().timestamp_millis(),
            kind: AuditKind::Config,
            target: "gateway:key".to_string(),
            summary: format!("{action}: {name} ({id})"),
            ..Default::default()
        });
    }
}

/// 创建一条网关密钥（无过期时间）。真实密钥仅存 `credentials.json`，明文仅在此处返回一次。
pub fn create_key(
    config: &ConfigStore,
    name: impl Into<String>,
    allowed_models: Vec<String>,
    aliases: IndexMap<String, String>,
) -> Result<(GatewayKeyEntry, String), String> {
    create_key_with_expiry(config, name, allowed_models, aliases, None)
}

/// 创建一条带可选过期时间的网关密钥。
pub fn create_key_with_expiry(
    config: &ConfigStore,
    name: impl Into<String>,
    allowed_models: Vec<String>,
    aliases: IndexMap<String, String>,
    expires_at_ms: Option<i64>,
) -> Result<(GatewayKeyEntry, String), String> {
    let name = name.into().trim().to_string();
    if name.is_empty() {
        return Err(::djg_l10n::t!("密钥名称不能为空。").to_string());
    }
    if config.get().gateway.keys.len() >= MAX_GATEWAY_KEYS {
        return Err(::djg_l10n::t!("网关密钥数量已达上限（{max} 个）。"; max: MAX_GATEWAY_KEYS));
    }
    let id = format!("k_{}", Uuid::new_v4().simple());
    let (secret, key_prefix) = generate_secret()?;
    let cred_key = gateway_credential_key(&id);
    config.credentials().set(&cred_key, &secret).map_err(|e| ::djg_l10n::t!("保存网关密钥失败：{e}"; e: e))?;

    let allowed_models: Vec<String> =
        allowed_models.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let entry = GatewayKeyEntry {
        id: id.clone(),
        name: name.clone(),
        key_prefix,
        enabled: true,
        allowed_models,
        aliases,
        expires_at_ms,
        created_at_ms: Utc::now().timestamp_millis(),
    };
    let entry_clone = entry.clone();
    if let Err(e) = config.update(move |c| c.gateway.keys.push(entry_clone)) {
        let _ = config.credentials().remove_force(&cred_key);
        return Err(::djg_l10n::t!("写入网关配置失败：{e}"; e: e));
    }
    record_global_key_event("created", &id, &name);
    Ok((entry, secret))
}

/// 切换某条网关密钥的启用状态。
pub fn set_key_enabled(config: &ConfigStore, id: &str, enabled: bool) -> Result<bool, String> {
    let target = id.to_string();
    let mut found_name: Option<String> = None;
    config
        .update(|c| {
            if let Some(entry) = c.gateway.keys.iter_mut().find(|k| k.id == target) {
                entry.enabled = enabled;
                found_name = Some(entry.name.clone());
            }
        })
        .map_err(|e| ::djg_l10n::t!("更新网关密钥状态失败：{e}"; e: e))?;
    if let Some(name) = found_name {
        record_global_key_event(if enabled { "enabled" } else { "disabled" }, id, &name);
        Ok(true)
    } else {
        Ok(false)
    }
}

/// 吊销并删除某条网关密钥（同时删除配置元数据与 `credentials.json` 中的密钥）。
pub fn delete_key(config: &ConfigStore, id: &str) -> Result<bool, String> {
    let target = id.to_string();
    let mut removed_name: Option<String> = None;
    config
        .update(|c| {
            if let Some(pos) = c.gateway.keys.iter().position(|k| k.id == target) {
                let entry = c.gateway.keys.remove(pos);
                removed_name = Some(entry.name);
            }
        })
        .map_err(|e| ::djg_l10n::t!("删除网关密钥配置失败：{e}"; e: e))?;
    let _ = config.credentials().remove_force(&gateway_credential_key(id));
    if let Some(name) = removed_name {
        record_global_key_event("revoked", id, &name);
        Ok(true)
    } else {
        Ok(false)
    }
}
