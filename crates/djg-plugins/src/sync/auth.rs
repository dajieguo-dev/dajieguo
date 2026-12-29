//! 账号认证客户端：系统浏览器 PKCE 回环登录、手动授权码登录、令牌刷新与鉴权 HTTP 请求。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use futures::StreamExt;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::config::ConfigStore;
use crate::llm_http::Http;

use super::crypto;

pub const CLIENT_ID: &str = "dajieguo-desktop";
pub const CRED_REFRESH_TOKEN: &str = "account:refresh_token";
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOKEN_BODY: usize = 1024 * 1024;
const MAX_JSON_BODY: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountProfile {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct AccountDevice {
    pub id: String,
    pub name: String,
    pub platform: String,
    pub last_seen_ms: i64,
    pub current: bool,
    pub revoked: bool,
}

#[derive(Debug, Clone)]
pub enum AuthError {
    Network(String),
    Server { status: u16, code: String, message: String },
    SignedOut(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Network(msg) => write!(f, "{}", ::djg_l10n::t!("网络连接失败：{msg}"; msg: msg)),
            Self::Server { status, message, .. } => {
                write!(f, "{}", ::djg_l10n::t!("服务返回错误（{status}）：{message}"; status: status, message: message))
            }
            Self::SignedOut(msg) => write!(f, "{msg}"),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct TokenResponse {
    pub(crate) access_token: String,
    #[serde(default)]
    pub(crate) refresh_token: Option<String>,
    #[serde(default = "default_expires_in")]
    pub(crate) expires_in: u64,
}

fn default_expires_in() -> u64 {
    3600
}

struct CachedAccess {
    token: String,
    refresh_token: String,
    expires_at: Instant,
}

pub struct AccountAuth {
    base_url: parking_lot::RwLock<String>,
    config: Arc<ConfigStore>,
    http: Http,
    device_id: String,
    auth_lock_file: PathBuf,
    access_cache: Mutex<Option<CachedAccess>>,
    refresh_lock: tokio::sync::Mutex<()>,
}

impl AccountAuth {
    pub fn new(config: Arc<ConfigStore>, base_url: String, device_id: String, auth_lock_file: PathBuf) -> Self {
        Self {
            http: Http::new(config.clone()),
            config,
            base_url: parking_lot::RwLock::new(base_url.trim().trim_end_matches('/').to_string()),
            device_id,
            auth_lock_file,
            access_cache: Mutex::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn base_url(&self) -> String {
        self.base_url.read().clone()
    }

    pub fn set_base_url(&self, base_url: String) {
        *self.base_url.write() = base_url.trim().trim_end_matches('/').to_string();
    }

    pub fn config(&self) -> &Arc<ConfigStore> {
        &self.config
    }

    pub fn has_local_session(&self) -> bool {
        self.config.credentials().get(CRED_REFRESH_TOKEN).is_some()
    }

    pub fn client(&self) -> Result<reqwest::Client, AuthError> {
        self.http.client().map_err(|e| AuthError::Network(e.to_string()))
    }

    fn ensure_base_url_safe(&self) -> Result<(), AuthError> {
        let base = self.base_url();
        super::validate_server_url(&base).map(|_| ()).map_err(|message| AuthError::Server {
            status: 400,
            code: "invalid_base_url".into(),
            message,
        })
    }

    pub(crate) async fn auth_file_lock(&self) -> Result<std::fs::File, AuthError> {
        let path = self.auth_lock_file.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let f = std::fs::OpenOptions::new().create(true).truncate(false).read(true).write(true).open(path)?;
            crate::atomic::lock_with_grace(&f, Duration::from_secs(20))?;
            Ok(f)
        })
        .await
        .map_err(|e| AuthError::Network(e.to_string()))?
        .map_err(|e| AuthError::Network(e.to_string()))
    }

    /// 系统浏览器 PKCE 登录：返回授权 URL 和只负责换令牌的句柄（不写本机凭据，由 SyncService 验证资料后原子提交）。
    pub(crate) async fn begin_browser_login(
        self: &Arc<Self>,
    ) -> Result<(String, tokio::task::JoinHandle<Result<TokenResponse, AuthError>>), AuthError> {
        self.ensure_base_url_safe()?;
        let listener = TcpListener::bind("127.0.0.1:0").await.map_err(|e| AuthError::Network(e.to_string()))?;
        let port = listener.local_addr().map_err(|e| AuthError::Network(e.to_string()))?.port();
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        let verifier = crypto::pkce_verifier();
        let challenge = crypto::pkce_challenge(&verifier);
        let state: String = crypto::b64url_encode(&crypto::random_bytes::<24>());
        let authorize_url = format!(
            "{}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state={}",
            self.base_url(),
            url_encode(CLIENT_ID),
            url_encode(&redirect_uri),
            url_encode(&challenge),
            url_encode(&state)
        );

        let this = self.clone();
        let handle = tokio::spawn(async move {
            let code = tokio::time::timeout(Duration::from_secs(300), wait_loopback_code(listener, &state)).await;
            let code = match code {
                Ok(Ok(code)) => code,
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(AuthError::Server {
                        status: 408,
                        code: "timeout".into(),
                        message: ::djg_l10n::t!("登录等待超时，请重新点击登录").to_string(),
                    });
                }
            };
            let platform = format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH);
            let form = format!(
                "grant_type=authorization_code&client_id={}&code={}&redirect_uri={}&code_verifier={}&device_id={}&device_name={}&platform={}",
                url_encode(CLIENT_ID),
                url_encode(&code),
                url_encode(&redirect_uri),
                url_encode(&verifier),
                url_encode(&this.device_id),
                url_encode(&super::device_name()),
                url_encode(&platform),
            );
            this.token_request(&form).await
        });
        Ok((authorize_url, handle))
    }

    pub(crate) async fn login_with_code_tokens(&self, code: &str) -> Result<TokenResponse, AuthError> {
        self.ensure_base_url_safe()?;
        let body = serde_json::json!({
            "code": code.trim(),
            "device_name": super::device_name(),
            "platform": format!("{}/{}", std::env::consts::OS, std::env::consts::ARCH),
            "device_id": self.device_id,
        });
        let (status, val) =
            self.raw_json_request(reqwest::Method::POST, "/auth/code", Some(body), Duration::from_secs(30)).await?;
        if !(200..300).contains(&status) {
            return Err(parse_error_response(status, &val, None));
        }
        serde_json::from_value::<TokenResponse>(val).map_err(|_| AuthError::Server {
            status,
            code: "invalid_response".into(),
            message: ::djg_l10n::t!("登录响应格式不完整").to_string(),
        })
    }

    /// 调用方须已持有跨进程 auth_file_lock。
    fn save_tokens_locked(&self, tr: &TokenResponse) -> Result<(), AuthError> {
        if tr.access_token.trim().is_empty() {
            return Err(AuthError::Server {
                status: 200,
                code: "invalid_response".into(),
                message: "empty access token".into(),
            });
        }
        let rt = match tr.refresh_token.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(rt) => {
                self.config
                    .credentials()
                    .set_force(CRED_REFRESH_TOKEN, rt)
                    .map_err(|e| AuthError::Network(e.to_string()))?;
                rt.to_string()
            }
            None => self.config.credentials().get(CRED_REFRESH_TOKEN).unwrap_or_default(),
        };
        let ttl = tr.expires_in.saturating_sub(30).max(60);
        *self.access_cache.lock() = Some(CachedAccess {
            token: tr.access_token.clone(),
            refresh_token: rt,
            expires_at: Instant::now() + Duration::from_secs(ttl),
        });
        Ok(())
    }

    pub(crate) async fn commit_tokens(&self, tr: &TokenResponse) -> Result<(), AuthError> {
        let _file_guard = self.auth_file_lock().await?;
        self.save_tokens_locked(tr)
    }

    async fn token_request(&self, form: &str) -> Result<TokenResponse, AuthError> {
        self.ensure_base_url_safe()?;
        let client = self.client()?;
        let resp = client
            .post(format!("{}/oauth/token", self.base_url()))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form.to_string())
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| AuthError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let bytes = read_limited(resp, MAX_TOKEN_BODY).await?;
        let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(parse_error_response(status, &val, Some(&bytes)));
        }
        serde_json::from_value(val).map_err(|_| AuthError::Server {
            status,
            code: "invalid_response".into(),
            message: ::djg_l10n::t!("令牌响应格式不完整").to_string(),
        })
    }

    pub async fn access_token(&self, force_refresh: bool) -> Result<String, AuthError> {
        self.access_token_inner(force_refresh, None).await
    }

    pub async fn access_token_after_reject(&self, rejected_token: &str) -> Result<String, AuthError> {
        self.access_token_inner(true, Some(rejected_token)).await
    }

    fn cached_matches(&self, rejected: Option<&str>, force_refresh: bool) -> Option<String> {
        let guard = self.access_cache.lock();
        let c = guard.as_ref()?;
        let fresh = c.expires_at > Instant::now() + Duration::from_secs(20);
        let current_rt = self.config.credentials().get(CRED_REFRESH_TOKEN)?;
        if c.refresh_token != current_rt {
            return None;
        }
        if rejected.map(|bad| c.token != bad).unwrap_or(!force_refresh && fresh) {
            return Some(c.token.clone());
        }
        None
    }

    async fn access_token_inner(&self, force_refresh: bool, rejected: Option<&str>) -> Result<String, AuthError> {
        self.ensure_base_url_safe()?;
        if let Some(t) = self.cached_matches(rejected, force_refresh) {
            return Ok(t);
        }
        let _guard = self.refresh_lock.lock().await;
        if let Some(t) = self.cached_matches(rejected, force_refresh) {
            return Ok(t);
        }
        // 跨进程串行刷新：两个进程同时醒来只有一个真正旋转 refresh token，避免 60 秒宽限之外互相顶掉。
        let _file_guard = self.auth_file_lock().await?;
        if let Some(t) = self.cached_matches(rejected, force_refresh) {
            return Ok(t);
        }
        self.config.credentials().refresh_now();
        let refresh = self
            .config
            .credentials()
            .get(CRED_REFRESH_TOKEN)
            .ok_or_else(|| AuthError::SignedOut(::djg_l10n::t!("尚未登录账号").to_string()))?;
        let form = format!(
            "grant_type=refresh_token&client_id={}&refresh_token={}",
            url_encode(CLIENT_ID),
            url_encode(&refresh)
        );
        match self.token_request(&form).await {
            Ok(tr) => {
                self.save_tokens_locked(&tr)?;
                Ok(tr.access_token)
            }
            Err(e @ AuthError::SignedOut(_)) => {
                // 仅当本地存的还是本次拿去刷新且失败的那一枚时才清除，绝不误删并发登录刚写入的新 token
                self.config.credentials().refresh_now();
                if self.config.credentials().get(CRED_REFRESH_TOKEN).as_deref() == Some(refresh.as_str()) {
                    let _ = self.config.credentials().remove_force(CRED_REFRESH_TOKEN);
                    *self.access_cache.lock() = None;
                }
                Err(e)
            }
            Err(other) => Err(other),
        }
    }

    /// 从 access token 读取用户 ID（仅用于本机状态一致性核对，签名由服务端鉴权验证）。
    pub(crate) async fn current_token_user_id(&self) -> Result<String, AuthError> {
        let token = self.access_token(false).await?;
        let part = token.split('.').nth(1).ok_or_else(|| AuthError::Server {
            status: 401,
            code: "bad_jwt".into(),
            message: ::djg_l10n::t!("登录令牌格式不正确").to_string(),
        })?;
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(part).map_err(|_| AuthError::Server {
            status: 401,
            code: "bad_jwt".into(),
            message: ::djg_l10n::t!("登录令牌格式不正确").to_string(),
        })?;
        let val: Value = serde_json::from_slice(&raw).map_err(|_| AuthError::Server {
            status: 401,
            code: "bad_jwt".into(),
            message: ::djg_l10n::t!("登录令牌格式不正确").to_string(),
        })?;
        val.get("sub").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string).ok_or_else(|| {
            AuthError::Server { status: 401, code: "bad_jwt".into(), message: "token missing sub".into() }
        })
    }

    async fn profile_request(&self, token: &str) -> Result<AccountProfile, AuthError> {
        let client = self.client()?;
        let resp = client
            .get(format!("{}/api/me", self.base_url()))
            .bearer_auth(token)
            .timeout(DEFAULT_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(|e| AuthError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let bytes = read_limited(resp, MAX_JSON_BODY).await?;
        let val: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            return Err(parse_error_response(status, &val, Some(&bytes)));
        }
        parse_profile(status, &val)
    }

    pub async fn profile_for_access_token(&self, access_token: &str) -> Result<AccountProfile, AuthError> {
        self.ensure_base_url_safe()?;
        self.profile_request(access_token).await
    }

    pub async fn fetch_profile(&self) -> Result<AccountProfile, AuthError> {
        let token = self.access_token(false).await?;
        self.profile_request(&token).await
    }

    pub async fn list_devices(&self) -> Result<Vec<AccountDevice>, AuthError> {
        let (status, val) = self.authed_json(reqwest::Method::GET, "/api/devices", None).await?;
        if !(200..300).contains(&status) {
            return Err(parse_error_response(status, &val, None));
        }
        let arr = val.get("devices").and_then(|d| d.as_array()).cloned().unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|d| {
                Some(AccountDevice {
                    id: d.get("id")?.as_str()?.to_string(),
                    name: d.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    platform: d.get("platform").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    last_seen_ms: d.get("last_seen_at").and_then(|v| v.as_i64()).unwrap_or(0),
                    current: d.get("current").and_then(|v| v.as_bool()).unwrap_or(false),
                    revoked: d.get("revoked").and_then(|v| v.as_bool()).unwrap_or(false),
                })
            })
            .collect())
    }

    pub async fn revoke_device(&self, device_id: &str) -> Result<(), AuthError> {
        let body = serde_json::json!({ "device_id": device_id });
        let (status, val) = self.authed_json(reqwest::Method::POST, "/api/devices/revoke", Some(body)).await?;
        if (200..300).contains(&status) { Ok(()) } else { Err(parse_error_response(status, &val, None)) }
    }

    /// 退出登录：吊销服务端会话，删除本地 refresh token、缓存 DEK 与缓存 access token。
    pub async fn logout(&self) {
        let _file_guard = self.auth_file_lock().await.ok();
        self.config.credentials().refresh_now();
        if self.ensure_base_url_safe().is_ok()
            && let Some(rt) = self.config.credentials().get(CRED_REFRESH_TOKEN)
            && let Ok(client) = self.client()
        {
            let mut req = client
                .post(format!("{}/auth/logout", self.base_url()))
                .json(&serde_json::json!({ "refresh_token": rt }))
                .timeout(Duration::from_secs(5));
            if let Some(c) = self.access_cache.lock().as_ref() {
                req = req.bearer_auth(&c.token);
            }
            let _ = req.send().await;
        }
        let _ = self.config.credentials().remove_force(CRED_REFRESH_TOKEN);
        let _ = self.config.credentials().remove_force(super::CRED_DEK);
        *self.access_cache.lock() = None;
    }

    pub async fn authed_json(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Option<Value>,
    ) -> Result<(u16, Value), AuthError> {
        self.authed_json_timeout(method, path_and_query, body, DEFAULT_REQUEST_TIMEOUT).await
    }

    pub async fn authed_json_timeout(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(u16, Value), AuthError> {
        let mut last_token = String::new();
        for attempt in 0..2 {
            let token = if attempt == 0 {
                self.access_token(false).await?
            } else {
                self.access_token_after_reject(&last_token).await?
            };
            last_token = token.clone();
            let (status, text) =
                self.send_raw(method.clone(), path_and_query, Some(token), body.clone(), timeout).await?;
            if status != 401 || attempt == 1 {
                let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                return Ok((status, val));
            }
        }
        unreachable!()
    }

    pub async fn authed_value(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, AuthError> {
        let mut last_token = String::new();
        for attempt in 0..2 {
            let token = if attempt == 0 {
                self.access_token(false).await?
            } else {
                self.access_token_after_reject(&last_token).await?
            };
            last_token = token.clone();
            let (status, text) =
                self.send_raw(method.clone(), path_and_query, Some(token.clone()), body.clone(), timeout).await?;
            if !(200..300).contains(&status) {
                if status == 401 && attempt == 0 {
                    continue;
                }
                if status == 401 {
                    self.config.credentials().refresh_now();
                    *self.access_cache.lock() = None;
                    return Err(AuthError::SignedOut(::djg_l10n::t!("登录状态已失效，请重新登录").to_string()));
                }
                let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
                return Err(parse_error_response(status, &val, Some(text.as_bytes())));
            }
            return serde_json::from_str(&text).map_err(|_| AuthError::Server {
                status,
                code: "invalid_json".into(),
                message: ::djg_l10n::t!("同步服务返回了无法解析的数据").to_string(),
            });
        }
        unreachable!()
    }

    async fn raw_json_request(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(u16, Value), AuthError> {
        let (status, text) = self.send_raw(method, path_and_query, None, body, timeout).await?;
        let val = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok((status, val))
    }

    async fn send_raw(
        &self,
        method: reqwest::Method,
        path_and_query: &str,
        bearer: Option<String>,
        body: Option<Value>,
        timeout: Duration,
    ) -> Result<(u16, String), AuthError> {
        self.ensure_base_url_safe()?;
        let client = self.client()?;
        let mut req = client.request(method, format!("{}{}", self.base_url(), path_and_query)).timeout(timeout);
        if let Some(token) = bearer {
            req = req.bearer_auth(token);
        }
        if let Some(b) = body {
            req = req.json(&b);
        }
        let resp = req.send().await.map_err(|e| AuthError::Network(e.to_string()))?;
        let status = resp.status().as_u16();
        let bytes = read_limited(resp, MAX_JSON_BODY).await?;
        Ok((status, String::from_utf8_lossy(&bytes).into_owned()))
    }
}

async fn read_limited(resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, AuthError> {
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(AuthError::Server {
            status: 413,
            code: "response_too_large".into(),
            message: "response body too large".into(),
        });
    }
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| AuthError::Network(e.to_string()))?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(AuthError::Server {
                status: 413,
                code: "response_too_large".into(),
                message: "response body too large".into(),
            });
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn parse_profile(status: u16, val: &Value) -> Result<AccountProfile, AuthError> {
    let user = val.get("user").cloned().unwrap_or(Value::Null);
    let id = user.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let label = user
        .get("email")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| user.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()))
        .unwrap_or(&id)
        .to_string();
    if id.is_empty() {
        return Err(AuthError::Server {
            status,
            code: "invalid_profile".into(),
            message: ::djg_l10n::t!("账号信息缺少用户标识").to_string(),
        });
    }
    Ok(AccountProfile { id, label })
}

fn parse_error_response(status: u16, val: &Value, raw: Option<&[u8]>) -> AuthError {
    let code = val.get("error").and_then(|v| v.as_str()).unwrap_or("server_error").to_string();
    let message = val
        .get("error_description")
        .or_else(|| val.get("message"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| raw.map(|b| String::from_utf8_lossy(b).chars().take(300).collect::<String>()))
        .unwrap_or_else(|| code.clone());
    if (status == 400 || status == 401) && (code == "invalid_grant" || code == "invalid_token") {
        return AuthError::SignedOut(message);
    }
    AuthError::Server { status, code, message }
}

fn url_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(*b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn query_params(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            Some((percent_decode(k), percent_decode(v)))
        })
        .collect()
}

async fn wait_loopback_code(listener: TcpListener, expected_state: &str) -> Result<String, AuthError> {
    loop {
        let (mut stream, _) = listener.accept().await.map_err(|e| AuthError::Network(e.to_string()))?;
        match read_callback_code(&mut stream, expected_state).await {
            Ok(Some(code)) => {
                let _ = write_html(
                    &mut stream,
                    200,
                    ::djg_l10n::t!("登录成功！现在可以关闭这个页面，回到大结果继续使用。"),
                )
                .await;
                return Ok(code);
            }
            Ok(None) => {
                let _ = write_html(&mut stream, 400, ::djg_l10n::t!("这个页面无效，请回到应用重新点击登录。")).await;
            }
            // 浏览器预连接（speculative preconnect）超时或断开不应中止整个登录流程，继续等待真正回调
            Err(AuthError::Server { ref code, .. }) if code == "read_timeout" => {
                continue;
            }
            Err(AuthError::Network(_)) => {
                continue;
            }
            Err(e) => {
                let _ = write_html(&mut stream, 400, &e.to_string()).await;
                return Err(e);
            }
        }
    }
}

async fn read_callback_code(stream: &mut TcpStream, expected_state: &str) -> Result<Option<String>, AuthError> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 512];
    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .map_err(|_| AuthError::Server {
                status: 408,
                code: "read_timeout".into(),
                message: "callback read timeout".into(),
            })?
            .map_err(|e| AuthError::Network(e.to_string()))?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if buf.len() > 16 * 1024 {
            return Ok(None);
        }
    }
    let head = String::from_utf8_lossy(&buf);
    let first = head.lines().next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    if method != "GET" {
        return Ok(None);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/callback" {
        return Ok(None);
    }
    let params = query_params(query);
    let state = params.get("state").cloned().unwrap_or_default();
    if state != expected_state {
        return Ok(None);
    }
    if let Some(err) = params.get("error") {
        log::info!("浏览器授权被拒绝：{err}");
        return Err(AuthError::Server {
            status: 400,
            code: err.clone(),
            message: ::djg_l10n::t!("浏览器授权未完成或被拒绝").to_string(),
        });
    }
    let code = params.get("code").cloned().unwrap_or_default();
    Ok((!code.is_empty()).then_some(code))
}

async fn write_html(stream: &mut TcpStream, status: u16, body: &str) -> Result<(), AuthError> {
    let reason = if status == 200 { "OK" } else { "Bad Request" };
    let escaped = body.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let full = format!("<!doctype html><meta charset=\"utf-8\"><title>Dajieguo</title><p>{escaped}</p>");
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n{full}",
        full.len()
    );
    stream.write_all(resp.as_bytes()).await.map_err(|e| AuthError::Network(e.to_string()))?;
    let _ = stream.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::AppPaths;

    #[test]
    fn url编码解码与查询解析往返一致() {
        let s = "http://127.0.0.1:1234/callback?a=中文 +&b=1";
        let enc = url_encode(s);
        assert!(!enc.contains(' ') && !enc.contains('?'));
        assert_eq!(percent_decode(&enc), s);
        let q = query_params("code=abc%2Bdef&state=x%20y");
        assert_eq!(q.get("code").map(String::as_str), Some("abc+def"));
        assert_eq!(q.get("state").map(String::as_str), Some("x y"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn 无本地会话时刷新令牌返回signed_out且不误删网络故障时的凭据() {
        let dir = std::env::temp_dir().join(format!("djg-auth-test-{}", uuid::Uuid::new_v4()));
        let cfg = ConfigStore::open(AppPaths::at(dir.clone()));
        let auth = AccountAuth::new(
            cfg.clone(),
            "http://127.0.0.1:9".into(),
            "test-device-id".into(),
            dir.join("sync/auth.lock"),
        );
        let err = auth.access_token(false).await.unwrap_err();
        assert!(matches!(err, AuthError::SignedOut(_)));

        cfg.credentials().set(CRED_REFRESH_TOKEN, "keep-rt").unwrap();
        let err2 = auth.access_token(true).await.unwrap_err();
        assert!(matches!(err2, AuthError::Network(_)), "网络故障应报 Network，实际：{err2}");
        assert_eq!(cfg.credentials().get(CRED_REFRESH_TOKEN).as_deref(), Some("keep-rt"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 非回环明文http服务地址被拒绝() {
        let dir = std::env::temp_dir().join(format!("djg-auth-url-{}", uuid::Uuid::new_v4()));
        let cfg = ConfigStore::open(AppPaths::at(dir.clone()));
        let auth = AccountAuth::new(cfg, "http://example.com".into(), "dev-id".into(), dir.join("auth.lock"));
        assert!(auth.ensure_base_url_safe().is_err());
        let ok = AccountAuth::new(
            ConfigStore::open(AppPaths::at(dir.join("b"))),
            "https://account.example.com".into(),
            "dev-id".into(),
            dir.join("auth2.lock"),
        );
        assert!(ok.ensure_base_url_safe().is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
