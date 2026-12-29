//! 从本机其他 AI 工具（Codex、Claude Code、OpenCode、Gemini CLI 等）的配置文件或环境变量中
//! 发现自定义模型 API，并在用户确认后导入到 `config/models.toml`（未迁移时为 `config.toml`）与凭据库。
//!
//! 只读配置、绝不改写来源文件；扫描不联网。密钥只保存在内存与凭据库里，不打印日志、不写进配置文件。

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use djg_core::ModelInfo;
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;

use crate::config::{
    ConfigStore, PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES, ProviderEntry,
    guess_model_info, is_sensitive_header, preset_entry, presets, secret_header_credential_key,
};
use crate::is_local_model_url;
use crate::shell_env;

const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const OFFICIAL_OPENAI_BASE: &str = "https://api.openai.com/v1";
const OFFICIAL_ANTHROPIC_BASE: &str = "https://api.anthropic.com";
const OFFICIAL_GEMINI_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";

/// 候选来源工具。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolSource {
    Codex,
    ClaudeCode,
    OpenCode,
    GeminiCli,
    File,
}

impl ToolSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::ClaudeCode => "Claude Code",
            Self::OpenCode => "OpenCode",
            Self::GeminiCli => "Gemini CLI",
            Self::File => ::djg_l10n::t!("配置文件"),
        }
    }
}

/// 一个可导入的模型服务候选。明文密钥私有保存，界面只能拿到脱敏形式。
#[derive(Clone, PartialEq)]
pub struct ImportCandidate {
    /// 本次扫描结果内的唯一标识（供列表勾选状态用）。
    pub key: String,
    pub tool: ToolSource,
    /// 来源位置说明（配置文件路径或环境变量名），不含密钥。
    pub origin: String,
    pub suggested_id: String,
    pub name: String,
    pub protocol: String,
    pub base_url: String,
    pub headers: IndexMap<String, String>,
    pub models: Vec<ModelInfo>,
    /// 是否建议默认勾选（例如来源工具当前正在使用的那一个）。
    pub recommended: bool,
    api_key: Option<String>,
}

impl std::fmt::Debug for ImportCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportCandidate")
            .field("key", &self.key)
            .field("tool", &self.tool)
            .field("origin", &self.origin)
            .field("suggested_id", &self.suggested_id)
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("models", &self.models.len())
            .field("recommended", &self.recommended)
            .field("has_api_key", &self.api_key.is_some())
            .finish()
    }
}

impl ImportCandidate {
    pub fn masked_key(&self) -> Option<String> {
        self.api_key.as_deref().map(mask_key)
    }
}

/// 密钥脱敏：只保留末 4 位。
pub fn mask_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 8 {
        return "••••".to_string();
    }
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("••••{tail}")
}

/// 各工具默认的配置目录（尊重 CODEX_HOME / CLAUDE_CONFIG_DIR / XDG_*）。
#[derive(Clone, Debug)]
pub struct ScanPaths {
    pub codex_home: PathBuf,
    pub claude_dir: PathBuf,
    pub opencode_config_dir: PathBuf,
    pub opencode_data_dir: PathBuf,
    pub gemini_dir: PathBuf,
}

impl ScanPaths {
    pub fn detect() -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let env_dir = |name: &str| {
            shell_env::get(name).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).map(PathBuf::from)
        };
        let config_root = env_dir("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let data_root = env_dir("XDG_DATA_HOME").unwrap_or_else(|| home.join(".local").join("share"));
        Self {
            codex_home: env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex")),
            claude_dir: env_dir("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home.join(".claude")),
            opencode_config_dir: config_root.join("opencode"),
            opencode_data_dir: data_root.join("opencode"),
            gemini_dir: home.join(".gemini"),
        }
    }
}

/// 扫描默认位置（后台线程调用；读盘与登录 shell 环境解析都在这里做）。
pub fn scan_default() -> Vec<ImportCandidate> {
    scan(&ScanPaths::detect(), &shell_env::get)
}

/// 扫描给定位置与环境来源，返回去重后的候选（只含已有密钥或本机地址、可直接使用的项）。
pub fn scan(paths: &ScanPaths, env: &dyn Fn(&str) -> Option<String>) -> Vec<ImportCandidate> {
    let mut out: Vec<ImportCandidate> = Vec::new();

    let codex_config = paths.codex_home.join("config.toml");
    let auth_path = paths.codex_home.join("auth.json");
    let auth_text = read_small(&auth_path);
    if let Some(text) = read_small(&codex_config)
        && let Ok(mut items) = codex_candidates(&text, auth_text.as_deref(), env, &tilde_path(&codex_config))
    {
        out.append(&mut items);
    } else if let Some(key) = auth_json_key(auth_text.as_deref(), "OPENAI_API_KEY") {
        out.push(make_candidate(
            ToolSource::Codex,
            tilde_path(&auth_path),
            "openai",
            "OpenAI".to_string(),
            PROTOCOL_OPENAI_RESPONSES,
            OFFICIAL_OPENAI_BASE.to_string(),
            Some(key),
            Vec::new(),
            true,
            IndexMap::new(),
        ));
    }

    let claude_settings = paths.claude_dir.join("settings.json");
    if let Some(settings_text) = read_small(&claude_settings) {
        out.extend(claude_candidates(Some(&settings_text), env, Some(&tilde_path(&claude_settings))));
    }
    // 用户在 shell rc 里 export 的 Claude Code 变量（配置文件里没写时也要能发现）
    out.extend(claude_candidates(None, env, None));

    out.extend(opencode_candidates_in(paths, env));

    if let Some(dotenv_text) = read_small(&paths.gemini_dir.join(".env")) {
        let vars = parse_dotenv(&dotenv_text);
        out.extend(gemini_candidates(&vars, Some(&paths.gemini_dir), &tilde_path(&paths.gemini_dir.join(".env"))));
    } else if let Some(key) = env_get(env, "GOOGLE_API_KEY") {
        out.push(make_candidate(
            ToolSource::GeminiCli,
            "GOOGLE_API_KEY".to_string(),
            "gemini",
            "Google Gemini".to_string(),
            PROTOCOL_GEMINI,
            OFFICIAL_GEMINI_BASE.to_string(),
            Some(key),
            Vec::new(),
            true,
            IndexMap::new(),
        ));
    }

    finalize_candidates(&mut out);
    out
}

/// 手动选择的配置文件解析：支持 Codex TOML/JSON、Claude Code settings.json、OpenCode JSON/JSONC、
/// `.env` 文件以及常见单服务商 JSON（`apiKey`/`baseURL`/`model`）。
pub fn parse_file(path: &Path) -> Result<Vec<ImportCandidate>, String> {
    let text = read_small(path)
        .ok_or_else(|| ::djg_l10n::t!("读取文件失败，或文件不是普通文本文件 / 超过 2 MB。").to_string())?;
    parse_file_text(&text, path, &shell_env::get)
}

fn parse_file_text(
    text: &str,
    path: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<ImportCandidate>, String> {
    let origin = tilde_path(path);
    let mut out: Vec<ImportCandidate> = Vec::new();
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();

    if let Ok(cfg) = toml_edit::de::from_str::<CodexFile>(text)
        && (!cfg.model_providers.is_empty() || (ext == "toml" && cfg.model.is_some()))
    {
        let auth_text = path.parent().map(|dir| dir.join("auth.json")).and_then(|p| read_small(&p));
        out.extend(codex_from_config(cfg, auth_text.as_deref(), env, &origin));
    }

    let json_value = if ext == "toml" {
        None
    } else {
        serde_json::from_str::<Value>(text).ok().or_else(|| serde_json::from_str::<Value>(&strip_jsonc(text)).ok())
    };
    if let Some(value) = &json_value {
        if value.get("model_providers").and_then(Value::as_object).is_some_and(|m| !m.is_empty()) {
            if let Ok(cfg) = serde_json::from_value::<CodexFile>(value.clone()) {
                let auth_text = path.parent().map(|dir| dir.join("auth.json")).and_then(|p| read_small(&p));
                out.extend(codex_from_config(cfg, auth_text.as_deref(), env, &origin));
            }
        } else if value.get("provider").and_then(Value::as_object).is_some_and(|m| !m.is_empty()) {
            let auth_text = path
                .parent()
                .map(|dir| dir.join("auth.json"))
                .and_then(|p| read_small(&p))
                .or_else(|| read_small(&ScanPaths::detect().opencode_data_dir.join("auth.json")));
            out.extend(opencode_candidates(text, auth_text.as_deref(), &origin, env));
        } else if value.get("env").and_then(Value::as_object).is_some()
            && value["env"].as_object().is_some_and(|m| m.keys().any(|k| k.starts_with("ANTHROPIC_")))
        {
            out.extend(claude_candidates(Some(text), env, Some(&origin)));
        } else if let Some(item) = generic_json_candidate(value, &origin, env) {
            out.push(item);
        }
    }

    if out.is_empty() {
        let vars = parse_dotenv(text);
        if !vars.is_empty() {
            out.extend(dotenv_candidates(&vars, &origin));
        }
    }

    finalize_candidates(&mut out);
    for (ix, item) in out.iter_mut().enumerate() {
        item.key = format!("file-{ix}");
    }
    if out.is_empty() {
        Err(::djg_l10n::t!("在文件里没有找到可导入的模型 API 配置（需要有 API Key 或本机服务地址）。").to_string())
    } else {
        Ok(out)
    }
}

fn finalize_candidates(items: &mut Vec<ImportCandidate>) {
    items.retain(|item| key_usable(item.api_key.as_deref(), &item.base_url));
    dedup_candidates(items);
    for (ix, item) in items.iter_mut().enumerate() {
        item.key = format!("{}-{ix}", item.key);
    }
}

/// 导入结果：新服务商（id、初始模型列表）与写密钥失败的服务商 id（供界面提示与拉取模型）。
pub struct ImportApplied {
    pub added: Vec<(String, Vec<ModelInfo>)>,
    pub key_failures: Vec<String>,
}

/// 把用户勾选的服务写进配置与凭据库。绝不覆盖已有服务商：id 冲突时自动换 `-2`、`-3`。
///
/// - 认证类/敏感请求头统一存入凭据库，普通请求头才写入 `config/models.toml`；
/// - 凭据写入失败的服务不会成为默认模型；
/// - 若配置文件写入失败，自动回滚本次写入的所有凭据。
pub fn apply_to_store(store: &ConfigStore, items: &[ImportCandidate]) -> io::Result<ImportApplied> {
    let mut taken: HashSet<String> = store.get().providers.keys().cloned().collect();
    let mut planned: Vec<(String, &ImportCandidate)> = Vec::with_capacity(items.len());
    for item in items {
        let id = unique_id(&taken, &item.suggested_id);
        taken.insert(id.clone());
        planned.push((id, item));
    }

    let mut key_failures: Vec<String> = Vec::new();
    let mut written_creds: Vec<String> = Vec::new();
    let mut entries: Vec<(String, ProviderEntry)> = Vec::with_capacity(planned.len());
    for (id, item) in &planned {
        let mut cred_failed = false;
        if let Some(key) = item.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
            match store.credentials().set(id, key) {
                Ok(()) => written_creds.push(id.clone()),
                Err(e) => {
                    log::warn!("导入的服务商 {} 写入密钥失败：{e}", item.name);
                    cred_failed = true;
                }
            }
        }

        let mut plain_headers = IndexMap::new();
        let mut secret_headers = Vec::new();
        for (hk, hv) in &item.headers {
            if is_sensitive_header(hk, hv) {
                let cred_key = secret_header_credential_key(id, hk);
                match store.credentials().set(&cred_key, hv) {
                    Ok(()) => {
                        written_creds.push(cred_key);
                        if !secret_headers.iter().any(|existing: &String| existing.eq_ignore_ascii_case(hk)) {
                            secret_headers.push(hk.clone());
                        }
                    }
                    Err(e) => {
                        log::warn!("导入的服务商 {} 写入认证请求头 {} 失败：{e}", item.name, hk);
                        cred_failed = true;
                    }
                }
            } else {
                plain_headers.insert(hk.clone(), hv.clone());
            }
        }

        if cred_failed {
            key_failures.push(id.clone());
        }
        entries.push((id.clone(), entry_for(item, plain_headers, secret_headers)));
    }

    let failed_set: HashSet<&str> = key_failures.iter().map(String::as_str).collect();
    let added: Vec<(String, Vec<ModelInfo>)> =
        entries.iter().map(|(id, entry)| (id.clone(), entry.models.clone())).collect();
    let default_pair = added
        .iter()
        .find(|(id, models)| !failed_set.contains(id.as_str()) && !models.is_empty())
        .map(|(id, models)| (id.clone(), models[0].id.clone()));

    if let Err(e) = store.update(move |c| {
        for (id, entry) in entries {
            c.providers.entry(id).or_insert(entry);
        }
        if c.defaults.provider.is_none()
            && let Some((pid, mid)) = default_pair
        {
            c.defaults.provider = Some(pid);
            c.defaults.model = Some(mid);
        }
    }) {
        // 配置写入失败：回滚本次已写入凭据库的所有密钥与认证请求头
        for cred_key in written_creds.into_iter().rev() {
            if let Err(rollback_err) = store.credentials().remove(&cred_key) {
                log::warn!("回滚导入凭据 {cred_key} 失败：{rollback_err}");
            }
        }
        return Err(e);
    }
    Ok(ImportApplied { added, key_failures })
}

fn entry_for(
    item: &ImportCandidate,
    plain_headers: IndexMap<String, String>,
    secret_headers: Vec<String>,
) -> ProviderEntry {
    let preset_base = presets()
        .into_iter()
        .find(|p| {
            (!p.base_url.is_empty() && p.base_url.trim_end_matches('/') == item.base_url)
                || (p.id == item.suggested_id && p.protocol == item.protocol)
        })
        .map(|p| preset_entry(&p))
        .unwrap_or_default();
    ProviderEntry {
        name: Some(item.name.clone()),
        protocol: Some(item.protocol.clone()),
        base_url: Some(item.base_url.clone()),
        api_key_env: None,
        headers: plain_headers,
        secret_headers,
        models: if item.models.is_empty() { preset_base.models } else { item.models.clone() },
        ..preset_base
    }
}

fn unique_id(taken: &HashSet<String>, base: &str) -> String {
    let base = if base.trim().is_empty() { "imported" } else { base.trim() };
    if !taken.contains(base) {
        return base.to_string();
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

// ---- Codex -------------------------------------------------------------------------------------

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexFile {
    model: Option<String>,
    model_provider: Option<String>,
    profile: Option<String>,
    profiles: BTreeMap<String, CodexProfile>,
    model_providers: BTreeMap<String, CodexProvider>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexProfile {
    model: Option<String>,
    model_provider: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CodexProvider {
    name: Option<String>,
    base_url: Option<String>,
    env_key: Option<String>,
    wire_api: Option<String>,
    api_key: Option<String>,
    http_headers: BTreeMap<String, String>,
}

fn codex_candidates(
    text: &str,
    auth_json: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    origin: &str,
) -> Result<Vec<ImportCandidate>, ()> {
    let cfg: CodexFile = toml_edit::de::from_str(text).map_err(|_| ())?;
    Ok(codex_from_config(cfg, auth_json, env, origin))
}

fn codex_from_config(
    cfg: CodexFile,
    auth_json: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    origin: &str,
) -> Vec<ImportCandidate> {
    let mut model = clean_str(cfg.model.as_deref());
    let mut active_provider = clean_str(cfg.model_provider.as_deref());
    if let Some(profile_name) = clean_str(cfg.profile.as_deref())
        && let Some(profile) = cfg.profiles.get(&profile_name)
    {
        if let Some(m) = clean_str(profile.model.as_deref()) {
            model = Some(m);
        }
        if let Some(p) = clean_str(profile.model_provider.as_deref()) {
            active_provider = Some(p);
        }
    }
    let effective_active = active_provider.clone().unwrap_or_else(|| "openai".to_string());
    let mut out = Vec::new();

    let mut pids: Vec<&String> = cfg.model_providers.keys().collect();
    pids.sort_by_key(|pid| if pid.as_str() == effective_active { 0 } else { 1 });

    for pid in pids {
        let mp = &cfg.model_providers[pid];
        let base_url = clean_base_url(mp.base_url.as_deref().unwrap_or("")).or_else(|| match pid.as_str() {
            "openai" => Some(OFFICIAL_OPENAI_BASE.to_string()),
            "ollama" => Some("http://localhost:11434/v1".to_string()),
            "lmstudio" => Some("http://localhost:1234/v1".to_string()),
            _ => None,
        });
        let Some(base_url) = base_url else { continue };
        let key = codex_provider_key(pid, mp, auth_json, env);
        if !key_usable(key.as_deref(), &base_url) {
            continue;
        }
        let protocol =
            if mp.wire_api.as_deref() == Some("chat") { PROTOCOL_OPENAI_CHAT } else { PROTOCOL_OPENAI_RESPONSES };
        let name = clean_str(mp.name.as_deref())
            .unwrap_or_else(|| if pid == "openai" { "OpenAI".into() } else { pid.clone() });
        let models =
            if pid == &effective_active { model.iter().map(|m| guess_model_info(m)).collect() } else { Vec::new() };
        let recommended = if active_provider.is_some() { pid == &effective_active } else { true };
        out.push(make_candidate(
            ToolSource::Codex,
            origin.to_string(),
            &slug(pid),
            name,
            protocol,
            base_url,
            key,
            models,
            recommended,
            mp.http_headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        ));
    }

    // 默认 OpenAI 服务商没写在 model_providers 里，但 auth.json 或环境变量里有 Key
    if !cfg.model_providers.contains_key("openai")
        && let Some(key) = auth_json_key(auth_json, "OPENAI_API_KEY").or_else(|| env_get(env, "OPENAI_API_KEY"))
        && key_usable(Some(&key), OFFICIAL_OPENAI_BASE)
    {
        let models =
            if effective_active == "openai" { model.iter().map(|m| guess_model_info(m)).collect() } else { Vec::new() };
        out.push(make_candidate(
            ToolSource::Codex,
            origin.to_string(),
            "openai",
            "OpenAI".to_string(),
            PROTOCOL_OPENAI_RESPONSES,
            OFFICIAL_OPENAI_BASE.to_string(),
            Some(key),
            models,
            effective_active == "openai",
            IndexMap::new(),
        ));
    }
    out
}

fn codex_provider_key(
    pid: &str,
    mp: &CodexProvider,
    auth_json: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(key) = clean_str(mp.api_key.as_deref()) {
        return Some(key);
    }
    if let Some(var) = clean_str(mp.env_key.as_deref()) {
        if let Some(v) = env_get(env, &var).or_else(|| auth_json_key(auth_json, &var)) {
            return Some(v);
        }
        // 容错：有人把密钥本体直接粘进了 env_key
        if var.len() >= 24 && !var.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
            return Some(var);
        }
    }
    if pid == "openai" {
        return env_get(env, "OPENAI_API_KEY").or_else(|| auth_json_key(auth_json, "OPENAI_API_KEY"));
    }
    None
}

// ---- Claude Code -------------------------------------------------------------------------------

fn claude_candidates(
    settings_text: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
    file_origin: Option<&str>,
) -> Vec<ImportCandidate> {
    let root: Value = settings_text.and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
    let file_env = root.get("env").and_then(Value::as_object);
    let from_file = |name: &str| -> Option<String> {
        file_env
            .and_then(|m| m.get(name))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let get = |name: &str| -> Option<String> { from_file(name).or_else(|| env_get(env, name)) };

    let base_url = get("ANTHROPIC_BASE_URL")
        .and_then(|s| clean_base_url(&s))
        .unwrap_or_else(|| OFFICIAL_ANTHROPIC_BASE.to_string());
    let official = base_url.trim_end_matches('/') == OFFICIAL_ANTHROPIC_BASE;
    let auth_token = get("ANTHROPIC_AUTH_TOKEN");
    let api_key = get("ANTHROPIC_API_KEY");
    let key = auth_token.clone().or_else(|| api_key.clone());
    let in_file = from_file("ANTHROPIC_AUTH_TOKEN").is_some()
        || from_file("ANTHROPIC_API_KEY").is_some()
        || from_file("ANTHROPIC_BASE_URL").is_some();

    // 普通 ANTHROPIC_API_KEY 环境变量已由「检测环境变量」卡片覆盖，这里只报 Claude Code 特有的令牌或自定义地址
    if !key_usable(key.as_deref(), &base_url) || !(auth_token.is_some() || !official || in_file) {
        return Vec::new();
    }

    let mut model_ids: Vec<String> = Vec::new();
    for candidate in [get("ANTHROPIC_MODEL"), clean_str(root.get("model").and_then(Value::as_str))] {
        if let Some(m) = candidate.filter(|m| !is_model_alias(m)) {
            push_unique(&mut model_ids, m);
        }
    }
    for var in ["ANTHROPIC_DEFAULT_SONNET_MODEL", "ANTHROPIC_DEFAULT_OPUS_MODEL", "ANTHROPIC_DEFAULT_HAIKU_MODEL"] {
        if let Some(m) = get(var).filter(|m| !is_model_alias(m)) {
            push_unique(&mut model_ids, m);
        }
    }
    let models = model_ids.iter().map(|m| guess_model_info(m)).collect();
    let host = host_label(&base_url);
    let (suggested_id, name) = if official {
        ("anthropic".to_string(), ::djg_l10n::t!("Anthropic（Claude）").to_string())
    } else {
        (slug(host.trim_start_matches("api.").split('.').next().unwrap_or("claude")), format!("Claude Code ({host})"))
    };
    let origin =
        file_origin.map(str::to_string).unwrap_or_else(|| "ANTHROPIC_BASE_URL / ANTHROPIC_AUTH_TOKEN".to_string());
    vec![make_candidate(
        ToolSource::ClaudeCode,
        origin,
        &suggested_id,
        name,
        PROTOCOL_ANTHROPIC,
        base_url,
        key,
        models,
        true,
        IndexMap::new(),
    )]
}

fn is_model_alias(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    m.is_empty()
        || m.contains(char::is_whitespace)
        || matches!(
            m.as_str(),
            "default" | "sonnet" | "opus" | "haiku" | "sonnet[1m]" | "opus[1m]" | "opusplan" | "best" | "inherit"
        )
}

// ---- OpenCode ----------------------------------------------------------------------------------

fn opencode_candidates_in(paths: &ScanPaths, env: &dyn Fn(&str) -> Option<String>) -> Vec<ImportCandidate> {
    let auth_text = read_small(&paths.opencode_data_dir.join("auth.json"));
    let mut files: Vec<PathBuf> = Vec::new();
    if let Some(custom) = env_get(env, "OPENCODE_CONFIG").map(PathBuf::from).filter(|p| p.is_file()) {
        files.push(custom);
    }
    for name in ["opencode.json", "opencode.jsonc", "config.json"] {
        let p = paths.opencode_config_dir.join(name);
        if p.is_file() && !files.contains(&p) {
            files.push(p);
        }
    }
    let mut out = Vec::new();
    for file in files {
        if let Some(text) = read_small(&file) {
            out.extend(opencode_candidates(&text, auth_text.as_deref(), &tilde_path(&file), env));
        }
    }
    out
}

fn opencode_candidates(
    text: &str,
    auth_json: Option<&str>,
    origin: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<ImportCandidate> {
    let clean = strip_jsonc(text);
    let Ok(root) = serde_json::from_str::<Value>(&clean) else { return Vec::new() };
    let Some(providers) = root.get("provider").and_then(Value::as_object) else { return Vec::new() };
    let auth: Option<Value> = auth_json.and_then(|s| serde_json::from_str(s).ok());
    let global_model = clean_str(root.get("model").and_then(Value::as_str));
    let (active_pid, active_mid) = global_model
        .as_deref()
        .and_then(|s| s.split_once('/'))
        .map(|(p, m)| (Some(p.to_string()), Some(m.to_string())))
        .unwrap_or((None, None));

    let preset_list = presets();
    let mut out = Vec::new();
    for (pid, pv) in providers {
        let npm = pv.get("npm").and_then(Value::as_str).unwrap_or("");
        let options = pv.get("options");
        let preset = preset_list.iter().find(|p| p.id == pid);
        let raw_base = ["baseURL", "baseUrl", "base_url"]
            .iter()
            .find_map(|k| options.and_then(|o| o.get(*k)).and_then(Value::as_str))
            .map(str::to_string)
            .or_else(|| preset.map(|p| p.base_url.to_string()))
            .or_else(|| match pid.as_str() {
                "anthropic" => Some(OFFICIAL_ANTHROPIC_BASE.to_string()),
                "openai" => Some(OFFICIAL_OPENAI_BASE.to_string()),
                "google" | "gemini" => Some(OFFICIAL_GEMINI_BASE.to_string()),
                _ => None,
            });
        let Some(base_url) = raw_base.and_then(|s| clean_base_url(&s)) else { continue };

        let mut key = options.and_then(|o| o.get("apiKey")).and_then(|v| resolve_api_key_value(v, env));
        if key.is_none()
            && let Some(entry) = auth.as_ref().and_then(|a| a.get(pid))
            && entry.get("type").and_then(Value::as_str).is_none_or(|t| t == "api")
        {
            key = entry.get("key").and_then(Value::as_str).and_then(|s| clean_str(Some(s)));
        }
        if !key_usable(key.as_deref(), &base_url) {
            continue;
        }

        let protocol = if npm.contains("anthropic") {
            PROTOCOL_ANTHROPIC
        } else if npm.contains("google") || pid == "google" || pid == "gemini" {
            PROTOCOL_GEMINI
        } else if let Some(p) = preset {
            p.protocol
        } else if npm == "@ai-sdk/openai" || npm == "openai" {
            PROTOCOL_OPENAI_RESPONSES
        } else {
            PROTOCOL_OPENAI_CHAT
        };

        let mut models: Vec<ModelInfo> = Vec::new();
        if active_pid.as_deref() == Some(pid.as_str())
            && let Some(mid) = active_mid.as_deref()
        {
            push_unique_model(&mut models, guess_model_info(mid));
        }
        if let Some(map) = pv.get("models").and_then(Value::as_object) {
            for mid in map.keys() {
                if !mid.trim().is_empty() {
                    push_unique_model(&mut models, guess_model_info(mid));
                }
            }
        }
        let name = clean_str(pv.get("name").and_then(Value::as_str))
            .or_else(|| preset.map(|p| p.name.to_string()))
            .unwrap_or_else(|| pid.clone());
        let headers = options
            .and_then(|o| o.get("headers"))
            .and_then(Value::as_object)
            .map(|map| map.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string()))).collect())
            .unwrap_or_default();
        out.push(make_candidate(
            ToolSource::OpenCode,
            origin.to_string(),
            &slug(pid),
            name,
            protocol,
            base_url,
            key,
            models,
            active_pid.as_deref().is_none_or(|active| active == pid),
            headers,
        ));
    }
    out
}

fn resolve_api_key_value(v: &Value, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    match v {
        Value::String(s) => {
            let s = s.trim();
            if let Some(var) = s.strip_prefix("{env:").and_then(|r| r.strip_suffix('}')) {
                env_get(env, var.trim())
            } else if let Some(file) = s.strip_prefix("{file:").and_then(|r| r.strip_suffix('}')) {
                let path = expand_home(file.trim());
                read_small(&path).and_then(|t| clean_str(Some(t.trim())))
            } else {
                clean_str(Some(s))
            }
        }
        Value::Object(_) => v.get("env").and_then(Value::as_str).and_then(|var| env_get(env, var)),
        _ => None,
    }
}

// ---- Gemini CLI --------------------------------------------------------------------------------

fn gemini_candidates(vars: &BTreeMap<String, String>, gemini_dir: Option<&Path>, origin: &str) -> Vec<ImportCandidate> {
    let key = vars
        .get("GEMINI_API_KEY")
        .or_else(|| vars.get("GOOGLE_API_KEY"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let base_url = vars
        .get("GOOGLE_GEMINI_BASE_URL")
        .or_else(|| vars.get("GEMINI_BASE_URL"))
        .and_then(|s| clean_base_url(s))
        .unwrap_or_else(|| OFFICIAL_GEMINI_BASE.to_string());
    if !key_usable(key.as_deref(), &base_url) {
        return Vec::new();
    }
    let model_name = gemini_dir
        .map(|d| d.join("settings.json"))
        .and_then(|p| read_small(&p))
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.get("model")?.get("name")?.as_str().map(str::to_string))
        .and_then(|s| clean_str(Some(&s)));
    let models = model_name.into_iter().map(|m| guess_model_info(&m)).collect();
    vec![make_candidate(
        ToolSource::GeminiCli,
        origin.to_string(),
        "gemini",
        "Google Gemini".to_string(),
        PROTOCOL_GEMINI,
        base_url,
        key,
        models,
        true,
        IndexMap::new(),
    )]
}

// ---- 通用 .env 与 JSON -------------------------------------------------------------------------

fn dotenv_candidates(vars: &BTreeMap<String, String>, origin: &str) -> Vec<ImportCandidate> {
    let env = |name: &str| vars.get(name).cloned().filter(|s| !s.trim().is_empty());
    let mut out = claude_candidates(None, &env, Some(origin));

    for preset in presets() {
        if preset.api_key_env.is_empty() || preset.id == "custom" {
            continue;
        }
        let Some(key) = env(preset.api_key_env) else { continue };
        let mut base_url = preset.base_url.to_string();
        let mut protocol = preset.protocol;
        if preset.id == "openai"
            && let Some(custom_base) = env("OPENAI_BASE_URL")
            && let Some(cleaned) = clean_base_url(&custom_base)
        {
            base_url = cleaned;
            if !base_url.contains("api.openai.com") {
                protocol = PROTOCOL_OPENAI_CHAT;
            }
        }
        if preset.id == "anthropic"
            && let Some(custom_base) = env("ANTHROPIC_BASE_URL")
            && let Some(cleaned) = clean_base_url(&custom_base)
        {
            base_url = cleaned;
        }
        let models = preset_entry(&preset).models;
        out.push(make_candidate(
            ToolSource::File,
            origin.to_string(),
            preset.id,
            preset.name.to_string(),
            protocol,
            base_url,
            Some(key),
            models,
            true,
            IndexMap::new(),
        ));
    }
    out
}

fn generic_json_candidate(
    value: &Value,
    origin: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<ImportCandidate> {
    let pick = |keys: &[&str]| {
        keys.iter().find_map(|k| value.get(*k)).and_then(Value::as_str).and_then(|s| clean_str(Some(s)))
    };
    let key = pick(&["apiKey", "api_key", "key", "token"])
        .or_else(|| value.get("apiKey").and_then(|v| resolve_api_key_value(v, env)));
    let kind = pick(&["protocol", "type", "wire_api"]).unwrap_or_default().to_ascii_lowercase();
    let base_url = pick(&["baseURL", "baseUrl", "base_url", "url"]).and_then(|s| clean_base_url(&s)).or_else(|| {
        match kind.as_str() {
            "anthropic" => Some(OFFICIAL_ANTHROPIC_BASE.to_string()),
            "gemini" | "google" => Some(OFFICIAL_GEMINI_BASE.to_string()),
            "openai" => Some(OFFICIAL_OPENAI_BASE.to_string()),
            _ => None,
        }
    })?;
    let protocol = if kind.contains("anthropic") || base_url.contains("anthropic") {
        PROTOCOL_ANTHROPIC
    } else if kind.contains("gemini") || base_url.contains("generativelanguage") {
        PROTOCOL_GEMINI
    } else if kind.contains("responses") {
        PROTOCOL_OPENAI_RESPONSES
    } else {
        PROTOCOL_OPENAI_CHAT
    };
    if !key_usable(key.as_deref(), &base_url) {
        return None;
    }
    let mut models = Vec::new();
    if let Some(m) = pick(&["model", "model_id", "modelId"]) {
        push_unique_model(&mut models, guess_model_info(&m));
    }
    if let Some(list) = value.get("models").and_then(Value::as_array) {
        for item in list {
            if let Some(id) = item.as_str().or_else(|| item.get("id").and_then(Value::as_str))
                && !id.trim().is_empty()
            {
                push_unique_model(&mut models, guess_model_info(id.trim()));
            }
        }
    }
    let host = host_label(&base_url);
    Some(make_candidate(
        ToolSource::File,
        origin.to_string(),
        &slug(host.split('.').next().unwrap_or("imported")),
        host,
        protocol,
        base_url,
        key,
        models,
        true,
        IndexMap::new(),
    ))
}

// ---- 小工具函数 -------------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn make_candidate(
    tool: ToolSource,
    origin: String,
    suggested_id: &str,
    name: String,
    protocol: &str,
    base_url: String,
    api_key: Option<String>,
    models: Vec<ModelInfo>,
    recommended: bool,
    headers: IndexMap<String, String>,
) -> ImportCandidate {
    let base_url = base_url.trim_end_matches('/').to_string();
    let key = format!("{tool:?}:{suggested_id}");
    ImportCandidate {
        key,
        tool,
        origin,
        suggested_id: if suggested_id.is_empty() { "imported".to_string() } else { suggested_id.to_string() },
        name,
        protocol: protocol.to_string(),
        base_url,
        headers,
        models,
        recommended,
        api_key,
    }
}

fn dedup_candidates(items: &mut Vec<ImportCandidate>) {
    let mut seen: HashSet<(String, String, Option<String>)> = HashSet::new();
    items.retain(|item| seen.insert((item.base_url.clone(), item.protocol.clone(), item.api_key.clone())));
}

fn key_usable(key: Option<&str>, base_url: &str) -> bool {
    key.is_some_and(|k| !k.trim().is_empty()) || is_local_model_url(base_url)
}

fn clean_base_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let url = reqwest::Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(trimmed.to_string())
}

fn clean_str(s: Option<&str>) -> Option<String> {
    s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn env_get(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<String> {
    env(name).and_then(|s| clean_str(Some(&s)))
}

fn auth_json_key(auth_json: Option<&str>, name: &str) -> Option<String> {
    let map: BTreeMap<String, Value> = serde_json::from_str(auth_json?).ok()?;
    map.get(name).and_then(Value::as_str).and_then(|s| clean_str(Some(s)))
}

fn slug(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for c in raw.trim().to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() { "imported".to_string() } else { trimmed.to_string() }
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

fn push_unique_model(list: &mut Vec<ModelInfo>, info: ModelInfo) {
    if !list.iter().any(|m| m.id == info.id) {
        list.push(info);
    }
}

fn host_label(base_url: &str) -> String {
    reqwest::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_else(|| base_url.to_string())
}

fn expand_home(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn tilde_path(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rel) = path.strip_prefix(&home)
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

fn read_small(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

/// 解析 `.env` 文本（支持 `export ` 前缀、单双引号与行尾注释）。
pub fn parse_dotenv(text: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for raw in text.lines() {
        let mut line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("export ") {
            line = rest.trim_start();
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let key = k.trim();
        if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            continue;
        }
        let mut val = v.trim();
        let quoted = if val.len() >= 2 {
            let b = val.as_bytes();
            if (b[0] == b'"' && b[val.len() - 1] == b'"') || (b[0] == b'\'' && b[val.len() - 1] == b'\'') {
                val = &val[1..val.len() - 1];
                true
            } else {
                false
            }
        } else {
            false
        };
        if !quoted && let Some((head, _)) = val.split_once(" #") {
            val = head.trim_end();
        }
        if !val.is_empty() {
            out.entry(key.to_string()).or_insert_with(|| val.to_string());
        }
    }
    out
}

/// 去掉 JSONC 的 `//`、`/* */` 注释和尾逗号（不碰字符串里的 `https://` 等内容）。
pub fn strip_jsonc(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut no_comments = String::with_capacity(text.len());
    let mut i = 0;
    let mut in_string = false;
    let mut escaped = false;
    while i < chars.len() {
        let c = chars[i];
        if in_string {
            no_comments.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_string = false;
            }
            i += 1;
        } else if c == '"' {
            in_string = true;
            no_comments.push(c);
            i += 1;
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
        } else {
            no_comments.push(c);
            i += 1;
        }
    }

    let chars: Vec<char> = no_comments.chars().collect();
    let mut out = String::with_capacity(no_comments.len());
    let mut in_str = false;
    let mut esc = false;
    let mut idx = 0;
    while idx < chars.len() {
        let c = chars[idx];
        if in_str {
            out.push(c);
            if esc {
                esc = false;
            } else if c == '\\' {
                esc = true;
            } else if c == '"' {
                in_str = false;
            }
            idx += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            idx += 1;
            continue;
        }
        if c == ',' {
            let mut j = idx + 1;
            while j < chars.len() && chars[j].is_whitespace() {
                j += 1;
            }
            if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                idx += 1;
                continue;
            }
        }
        out.push(c);
        idx += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::AppPaths;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "djg-import-test-{}-{}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn paths_in(dir: &TestDir) -> ScanPaths {
        ScanPaths {
            codex_home: dir.0.join(".codex"),
            claude_dir: dir.0.join(".claude"),
            opencode_config_dir: dir.0.join("opencode"),
            opencode_data_dir: dir.0.join("opencode-data"),
            gemini_dir: dir.0.join(".gemini"),
        }
    }

    #[test]
    fn codex_toml_auth_env_key_与_wire_api() {
        let dir = TestDir::new();
        let codex = dir.0.join(".codex");
        fs::create_dir_all(&codex).unwrap();
        fs::write(
            codex.join("config.toml"),
            r#"
model = "gpt-5.2-codex"
model_provider = "relay"

[model_providers.relay]
name = "Relay One"
base_url = "https://relay.example.com/v1/"
env_key = "RELAY_KEY"
wire_api = "chat"

[model_providers.other]
base_url = "https://other.example.com/v1"
env_key = "OTHER_KEY"
"#,
        )
        .unwrap();
        fs::write(codex.join("auth.json"), r#"{"OPENAI_API_KEY": "sk-official-1234567890"}"#).unwrap();

        let env = |name: &str| match name {
            "RELAY_KEY" => Some("sk-relay-abcdef123456".to_string()),
            _ => None,
        };
        let items = scan(&paths_in(&dir), &env);
        assert_eq!(items.len(), 2);
        let active = &items[0];
        assert_eq!(active.tool, ToolSource::Codex);
        assert_eq!(active.suggested_id, "relay");
        assert_eq!(active.base_url, "https://relay.example.com/v1");
        assert_eq!(active.protocol, PROTOCOL_OPENAI_CHAT);
        assert!(active.recommended);
        assert_eq!(active.models[0].id, "gpt-5.2-codex");
        assert_eq!(active.masked_key().as_deref(), Some("••••3456"));
        assert!(!format!("{:?}", active).contains("sk-relay-abcdef123456"));
        assert!(!items[1].recommended);
    }

    #[test]
    fn claude_code_令牌与自定义地址_普通_anthropic_key_不重复报() {
        let dir = TestDir::new();
        let claude = dir.0.join(".claude");
        fs::create_dir_all(&claude).unwrap();
        fs::write(
            claude.join("settings.json"),
            r#"{
  "model": "sonnet",
  "env": {
    "ANTHROPIC_BASE_URL": "https://claude-relay.example.com",
    "ANTHROPIC_AUTH_TOKEN": "cr_token_987654321",
    "ANTHROPIC_DEFAULT_SONNET_MODEL": "claude-sonnet-4-5"
  }
}"#,
        )
        .unwrap();
        let items = scan(&paths_in(&dir), &no_env);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].tool, ToolSource::ClaudeCode);
        assert_eq!(items[0].protocol, PROTOCOL_ANTHROPIC);
        assert_eq!(items[0].models[0].id, "claude-sonnet-4-5");
        assert!(!items[0].models.iter().any(|m| m.id == "sonnet"));

        // 只有普通 ANTHROPIC_API_KEY 时不重复提示（交给原有环境变量预设检测）
        let plain_env = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| concat!("sk-ant-", "12345678").to_string());
        assert!(claude_candidates(None, &plain_env, None).is_empty());

        // shell 环境里的自定义地址 + Key 也能识别
        let relay_env = |name: &str| match name {
            "ANTHROPIC_BASE_URL" => Some("https://custom-anth.example.com".to_string()),
            "ANTHROPIC_API_KEY" => Some(concat!("sk-ant-", "12345678").to_string()),
            _ => None,
        };
        assert_eq!(claude_candidates(None, &relay_env, None).len(), 1);
    }

    #[test]
    fn opencode_jsonc_注释尾逗号_env_引用与_auth_json() {
        let dir = TestDir::new();
        let cfg_dir = dir.0.join("opencode");
        let data_dir = dir.0.join("opencode-data");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            cfg_dir.join("opencode.jsonc"),
            r#"{
  // 顶栏注释，里面有引号 " 也不能扰乱状态
  "model": "myrelay/qwen-max", /* 块注释 */
  "provider": {
    "myrelay": {
      "npm": "@ai-sdk/openai-compatible",
      "name": "我的中转", // 行尾注释 https://example.com 不影响
      "options": {
        "baseURL": "https://oc.example.com/v1", // 含 https://
        "apiKey": "{env:OC_KEY}",
      },
      "models": {
        "qwen-max": {},
        "deepseek-v4": {},
      },
    },
    "fromauth": {
      "npm": "@ai-sdk/anthropic",
      "options": { "baseURL": "https://anth.example.com" },
      "models": { "claude-sonnet-4-5": {} },
    },
    "oauthonly": {
      "npm": "@ai-sdk/openai",
      "options": { "baseURL": "https://oauth.example.com/v1" },
    },
  },
}"#,
        )
        .unwrap();
        fs::write(
            data_dir.join("auth.json"),
            r#"{"fromauth": {"type": "api", "key": "sk-auth-abcdefgh"}, "oauthonly": {"type": "oauth", "access": "tok"}}"#,
        )
        .unwrap();

        let env = |name: &str| (name == "OC_KEY").then(|| concat!("sk-", "from-env-123456").to_string());
        let items = scan(&paths_in(&dir), &env);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].name, "我的中转");
        assert_eq!(items[0].protocol, PROTOCOL_OPENAI_CHAT);
        assert_eq!(items[0].models[0].id, "qwen-max");
        assert!(items[0].recommended);
        assert_eq!(items[1].protocol, PROTOCOL_ANTHROPIC);
        assert_eq!(items[1].masked_key().as_deref(), Some("••••efgh"));
    }

    #[test]
    fn gemini_cli_dotenv_与手选配置文件() {
        let dir = TestDir::new();
        let gem = dir.0.join(".gemini");
        fs::create_dir_all(&gem).unwrap();
        fs::write(gem.join(".env"), concat!("# 注释\nexport GEMINI_API_KEY='", "AIza", "-test-key-123456'\n")).unwrap();
        fs::write(gem.join("settings.json"), r#"{"model": {"name": "gemini-3-pro"}}"#).unwrap();
        let items = scan(&paths_in(&dir), &no_env);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].protocol, PROTOCOL_GEMINI);
        assert_eq!(items[0].models[0].id, "gemini-3-pro");

        // 手选 .env 文件：OPENAI_BASE_URL 自定义走 chat 协议，也能识别预设 DEEPSEEK_API_KEY
        let env_file = dir.0.join("custom.env");
        fs::write(
            &env_file,
            concat!(
                "OPENAI_API_KEY=",
                "sk-",
                "abc123456789\n",
                "OPENAI_BASE_URL=https://my-openai.example.com/v1\n",
                "DEEPSEEK_API_KEY=",
                "sk-",
                "ds1234567890\n",
            ),
        )
        .unwrap();
        let parsed = parse_file_text(&fs::read_to_string(&env_file).unwrap(), &env_file, &no_env).unwrap();
        assert_eq!(parsed.len(), 2);
        let openai = parsed.iter().find(|p| p.suggested_id == "openai").unwrap();
        assert_eq!(openai.protocol, PROTOCOL_OPENAI_CHAT);
        assert_eq!(openai.base_url, "https://my-openai.example.com/v1");

        let bad = dir.0.join("bad.txt");
        fs::write(&bad, "hello world").unwrap();
        assert!(parse_file_text("hello world", &bad, &no_env).is_err());
    }

    #[test]
    fn 导入不覆盖已有服务_密钥进凭据库且保留默认值() {
        let dir = TestDir::new();
        let paths = AppPaths::at(dir.0.join("data"));
        let store = ConfigStore::open(paths);
        store
            .update(|c| {
                c.providers
                    .insert("openai".to_string(), ProviderEntry { name: Some("原有".into()), ..Default::default() });
            })
            .unwrap();

        let a = make_candidate(
            ToolSource::Codex,
            "test".into(),
            "openai",
            "OpenAI".into(),
            PROTOCOL_OPENAI_RESPONSES,
            OFFICIAL_OPENAI_BASE.into(),
            Some("sk-new-1234567890".to_string()),
            vec![guess_model_info("gpt-5.2")],
            true,
            IndexMap::new(),
        );
        let b = make_candidate(
            ToolSource::ClaudeCode,
            "test".into(),
            "anthropic",
            "Claude".into(),
            PROTOCOL_ANTHROPIC,
            OFFICIAL_ANTHROPIC_BASE.into(),
            Some("sk-ant-new123456".to_string()),
            Vec::new(),
            true,
            IndexMap::new(),
        );

        let applied = apply_to_store(&store, &[a, b]).unwrap();
        assert_eq!(applied.added[0].0, "openai-2");
        assert_eq!(applied.added[1].0, "anthropic");
        assert!(applied.key_failures.is_empty());
        let cfg = store.get();
        assert_eq!(cfg.providers["openai"].name.as_deref(), Some("原有"));
        assert_eq!(store.credentials().get("openai-2").as_deref(), Some("sk-new-1234567890"));
        assert_eq!(store.credentials().get("anthropic").as_deref(), Some("sk-ant-new123456"));
        assert!(cfg.providers["openai-2"].api_key_env.is_none());
        assert_eq!(cfg.defaults.provider.as_deref(), Some("openai-2"));
        assert_eq!(cfg.defaults.model.as_deref(), Some("gpt-5.2"));
    }

    #[test]
    fn jsonc_保留字符串里的网址与尾逗号清理() {
        let text = "{\"url\": \"https://a.com/x\", /* c */ \"list\": [1, 2,], // end\n}";
        let stripped = strip_jsonc(text);
        let v: Value = serde_json::from_str(&stripped).unwrap();
        assert_eq!(v["url"], "https://a.com/x");
        assert_eq!(v["list"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn 导入认证请求头只进凭据库不进普通配置() {
        use djg_core::ProviderDirectory;

        let dir = TestDir::new();
        let paths = AppPaths::at(dir.0.join("data"));
        let config_path = paths.config_shard_file("models.toml");
        let store = ConfigStore::open(paths.clone());

        let mut headers = IndexMap::new();
        headers.insert("X-Tenant".to_string(), "team-alpha".to_string());
        headers.insert("Authorization".to_string(), "Bearer fake-header-secret-xyz".to_string());
        headers.insert("X-Gateway-Token".to_string(), "gw-tok-998877".to_string());
        headers.insert("X-Custom-Value".to_string(), "Bearer inline-bearer-val".to_string());

        let item = make_candidate(
            ToolSource::Codex,
            "test".into(),
            "relay",
            "Relay".into(),
            PROTOCOL_OPENAI_CHAT,
            "https://relay.example.com/v1".into(),
            Some("sk-main-key-123456".to_string()),
            vec![guess_model_info("gpt-5.2")],
            true,
            headers,
        );

        let applied = apply_to_store(&store, &[item]).unwrap();
        assert!(applied.key_failures.is_empty());

        let raw_toml = fs::read_to_string(&config_path).unwrap();
        assert!(raw_toml.contains("team-alpha"), "普通请求头应写入 models.toml");
        let mut all_toml = String::new();
        for entry in fs::read_dir(paths.config_dir()).unwrap().flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "toml") {
                all_toml.push_str(&fs::read_to_string(entry.path()).unwrap());
            }
        }
        for secret in ["fake-header-secret-xyz", "gw-tok-998877", "inline-bearer-val", "sk-main-key-123456"] {
            assert!(!all_toml.contains(secret), "密钥绝不能写入任何配置文件：{secret}");
        }

        let providers = store.providers();
        let relay = providers.iter().find(|p| p.id == "relay").unwrap();
        assert_eq!(relay.headers.get("X-Tenant").map(String::as_str), Some("team-alpha"));
        assert_eq!(relay.headers.get("Authorization").map(String::as_str), Some("Bearer fake-header-secret-xyz"));
        assert_eq!(relay.headers.get("X-Gateway-Token").map(String::as_str), Some("gw-tok-998877"));
        assert_eq!(relay.headers.get("X-Custom-Value").map(String::as_str), Some("Bearer inline-bearer-val"));

        // 删除服务商凭据时一并清理敏感请求头凭据
        store.remove_provider_credentials("relay").unwrap();
        assert!(store.credentials().get("relay").is_none());
        assert!(store.credentials().get(&secret_header_credential_key("relay", "Authorization")).is_none());
    }

    #[test]
    fn 凭据写入失败的服务不能成为默认模型() {
        let dir = TestDir::new();
        let data_dir = dir.0.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        // 故意写入损坏的凭据文件，使 credentials().set 报错
        fs::write(data_dir.join("credentials.json"), "not-valid-json").unwrap();
        let store = ConfigStore::open(AppPaths::at(data_dir));

        let cloud = make_candidate(
            ToolSource::Codex,
            "test".into(),
            "relay",
            "Relay".into(),
            PROTOCOL_OPENAI_CHAT,
            "https://relay.example.com/v1".into(),
            Some("sk-will-fail-123456".to_string()),
            vec![guess_model_info("gpt-5.2")],
            true,
            IndexMap::new(),
        );
        let local = make_candidate(
            ToolSource::Codex,
            "test".into(),
            "ollama",
            "Ollama".into(),
            PROTOCOL_OPENAI_CHAT,
            "http://127.0.0.1:11434/v1".into(),
            None,
            vec![guess_model_info("qwen2.5")],
            true,
            IndexMap::new(),
        );

        let applied = apply_to_store(&store, &[cloud, local]).unwrap();
        assert_eq!(applied.key_failures, vec!["relay".to_string()]);
        let cfg = store.get();
        // relay 写密钥失败，不能成为默认服务商，应落到正常的 ollama
        assert_eq!(cfg.defaults.provider.as_deref(), Some("ollama"));
        assert_eq!(cfg.defaults.model.as_deref(), Some("qwen2.5"));
    }

    #[test]
    fn 配置写入失败时自动回滚已写入凭据() {
        let dir = TestDir::new();
        let data_dir = dir.0.join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let paths = AppPaths::at(data_dir.clone());
        let store = ConfigStore::open(paths.clone());
        // 让 models.toml 变成目录，强制 store.update 在迁移写入分片时 rename/写入失败
        fs::create_dir_all(paths.config_shard_file("models.toml")).unwrap();

        let mut headers = IndexMap::new();
        headers.insert("Authorization".to_string(), "Bearer rollback-test-secret".to_string());
        let item = make_candidate(
            ToolSource::Codex,
            "test".into(),
            "rollback-p",
            "Rollback".into(),
            PROTOCOL_OPENAI_CHAT,
            "https://relay.example.com/v1".into(),
            Some("sk-rollback-123456".to_string()),
            vec![guess_model_info("gpt-5.2")],
            true,
            headers,
        );

        assert!(apply_to_store(&store, &[item]).is_err());
        assert!(store.credentials().get("rollback-p").is_none(), "主密钥应被回滚");
        assert!(
            store.credentials().get(&secret_header_credential_key("rollback-p", "Authorization")).is_none(),
            "认证请求头凭据应被回滚"
        );
    }
}
