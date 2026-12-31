use std::path::PathBuf;

use djg_core::{KeyAccount, ModelInfo, OutputLimit, ProviderConfig, ProviderDirectory};
use djg_plugins::AppPaths;
use djg_plugins::config::{
    AppMode, Config, ConfigShard, ConfigStore, KeySource, PROTOCOL_OPENAI_CHAT, ProviderEntry, guess_limits,
    guess_model_info, guess_reasoning, guess_vision, is_sensitive_header, output_limit, preset_entry, presets,
    protocol_label, protocol_short, protocols, secret_header_credential_key,
};
use indexmap::IndexMap;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("djg-plugins-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn key_account(id: &str, off: bool) -> KeyAccount {
    KeyAccount {
        id: id.to_string(),
        name: String::new(),
        api_key_env: None,
        api_key: None,
        off,
        weight: 1,
        protocol: None,
    }
}

#[test]
fn 分片元数据与应用路径布局一致() {
    let expected = [
        (ConfigShard::Models, 0, "models.toml"),
        (ConfigShard::Agent, 1, "agent.toml"),
        (ConfigShard::Security, 2, "security.toml"),
        (ConfigShard::App, 3, "app.toml"),
        (ConfigShard::Ui, 4, "ui.toml"),
    ];
    assert_eq!(ConfigShard::ALL.len(), expected.len());
    for (shard, (expected_id, index, file)) in ConfigShard::ALL.into_iter().zip(expected) {
        assert_eq!(shard, expected_id);
        assert_eq!(shard.index(), index);
        assert_eq!(shard.file_name(), file);
        assert_eq!(shard.relative_path(), format!("config/{file}"));
    }

    let temp = TempDir::new("paths");
    let home = temp.0.join("data-home");
    let paths = AppPaths::at(home.clone());
    assert_eq!(paths.config_file(), home.join("config.toml"));
    assert_eq!(paths.config_dir(), home.join("config"));
    assert_eq!(paths.config_version_file(), home.join("config/.version"));
    assert_eq!(paths.config_shard_file("ui.toml"), home.join("config/ui.toml"));
    assert_eq!(paths.config_lock_file(), home.join("config.lock"));
    assert_eq!(paths.audit_log_file(), home.join("audit/events.jsonl"));
    assert_eq!(paths.network_log_file(), home.join("network/requests.jsonl"));
    assert_eq!(paths.workbench_db(), home.join("workbench/state.sqlite3"));
    assert_eq!(paths.templates_file(), home.join("workflow_templates.json"));

    paths.ensure().unwrap();
    for dir in [paths.home.clone(), paths.sessions_dir(), paths.skills_dir(), paths.logs_dir()] {
        assert!(dir.is_dir(), "应创建目录 {dir:?}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&paths.home).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    let discovered = AppPaths::discover();
    assert!(!discovered.home.as_os_str().is_empty());
    if let Some(env_home) = std::env::var_os("DAJIEGUO_HOME").filter(|v| !v.is_empty()) {
        assert_eq!(discovered.home, PathBuf::from(env_home));
    }
}

#[test]
fn 旧配置迁移遇到已有备份时递增编号且不覆盖首份() {
    let temp = TempDir::new("migrate-backup");
    let paths = AppPaths::at(temp.0.join("home"));
    std::fs::create_dir_all(&paths.home).unwrap();
    let legacy = "[defaults]\nmodel = \"legacy-model\"\n\n[ui]\ntheme = \"dark\"\n";
    std::fs::write(paths.config_file(), legacy).unwrap();
    std::fs::write(paths.home.join("config.toml.v1.bak"), "earlier backup").unwrap();

    let store = ConfigStore::open(paths.clone());
    assert!(!store.is_migrated());
    assert!(store.migrate().unwrap());
    assert!(store.is_migrated());
    assert!(!paths.config_file().exists());
    assert_eq!(std::fs::read_to_string(paths.config_version_file()).unwrap(), "1\n");
    assert_eq!(std::fs::read_to_string(paths.home.join("config.toml.v1.bak")).unwrap(), "earlier backup");
    assert_eq!(std::fs::read_to_string(paths.home.join("config.toml.v1.1.bak")).unwrap(), legacy);
    for shard in ConfigShard::ALL {
        assert!(paths.config_shard_file(shard.file_name()).is_file(), "缺少分片 {shard:?}");
    }

    let reopened = ConfigStore::open(paths.clone());
    assert_eq!(reopened.get().defaults.model.as_deref(), Some("legacy-model"));
    assert_eq!(reopened.get().ui.theme, "dark");
    assert!(!reopened.migrate().unwrap());
    let backups = std::fs::read_dir(&paths.home)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("config.toml.v1"))
        .count();
    assert_eq!(backups, 2);
}

#[test]
fn 手工分片布局以version为标记并最小化重写() {
    let temp = TempDir::new("manual-shards");
    let paths = AppPaths::at(temp.0.join("home"));
    std::fs::create_dir_all(paths.config_dir()).unwrap();
    std::fs::write(paths.config_version_file(), "1\n").unwrap();
    std::fs::write(paths.config_shard_file("security.toml"), "[permissions]\nallow = [\"bash:pwd\"]\n").unwrap();
    // .version 存在时，同名旧 config.toml 不再被读取。
    std::fs::write(paths.config_file(), "[ui]\ntheme = \"dark\"\n").unwrap();

    let store = ConfigStore::open(paths.clone());
    assert!(store.is_migrated());
    assert_eq!(store.config_paths().len(), 5);
    assert!(store.config_paths().iter().all(|p| p.parent() == Some(paths.config_dir().as_path())));
    assert_eq!(store.get().permissions.allow, vec!["bash:pwd".to_string()]);
    assert_eq!(store.get().ui.theme, "system");
    assert_eq!(store.last_error(), None);

    let returned = store
        .update(|c| {
            c.ui.sidebar_width = Some(280);
            123usize
        })
        .unwrap();
    assert_eq!(returned, 123);
    assert_eq!(store.get().ui.sidebar_width, Some(280));
    // 未变化的缺失分片保持按默认值处理，不会被顺手补写；ui.toml 会被写出。
    assert!(!paths.config_shard_file("models.toml").exists());
    assert!(paths.config_shard_file("ui.toml").is_file());
    assert_eq!(store.get().permissions.allow, vec!["bash:pwd".to_string()]);

    // 未迁移的全新目录调用 migrate：返回 false 表示没有旧文件可迁移，但当前实现仍会落盘分片并置 .version。
    let fresh_paths = AppPaths::at(temp.0.join("fresh-home"));
    let fresh = ConfigStore::open(fresh_paths.clone());
    assert!(!fresh.migrate().unwrap());
    assert!(fresh_paths.config_version_file().is_file() && fresh.is_migrated());
}

#[test]
fn 默认工作目录与运行时参数边界() {
    let temp = TempDir::new("workspace-runtime");
    let paths = AppPaths::at(temp.0.join("home"));
    let store = ConfigStore::open(paths.clone());

    assert_eq!(store.default_workspace(), paths.default_workspace());
    assert!(!paths.default_workspace().exists());

    let explicit = temp.0.join("explicit-work-dir");
    store
        .update(|c| {
            c.ui.app_mode = Some(AppMode::Work);
            // 办公模式也必须显式指向 /tmp 下的测试目录，不能落到真实文稿目录。
            c.workspace.default_dir = Some(explicit.to_string_lossy().into_owned());
        })
        .unwrap();
    assert_eq!(store.default_workspace(), explicit);
    assert!(!explicit.exists(), "default_workspace 只算路径不建目录");
    let ensured = store.ensure_default_workspace().unwrap();
    assert_eq!(ensured, explicit);
    assert!(explicit.is_dir());

    store
        .update(|c| {
            c.ui.app_mode = Some(AppMode::Coding);
            c.workspace.default_dir = Some("   ".to_string());
            c.agent.effective_context_cap = Some(0);
            c.defaults.provider = Some("p".into());
            c.defaults.model = None;
        })
        .unwrap();
    assert_eq!(store.default_workspace(), paths.default_workspace());
    let rt = store.runtime_settings();
    assert_eq!(rt.effective_context_cap, None);
    assert_eq!(rt.default_model, None);

    store
        .update(|c| {
            c.agent.effective_context_cap = None;
            c.defaults.model = Some("m".into());
        })
        .unwrap();
    let rt = store.runtime_settings();
    assert_eq!(rt.effective_context_cap, Some(djg_core::settings::DEFAULT_EFFECTIVE_CONTEXT_CAP));
    assert!(rt.default_model.is_some());

    store.update(|c| c.agent.effective_context_cap = Some(123_456)).unwrap();
    assert_eq!(store.runtime_settings().effective_context_cap, Some(123_456));

    let blank_mode = AppMode::ALL;
    assert_eq!(blank_mode.len(), 2);
    assert!(AppMode::Work.is_work() && !AppMode::Work.is_coding());
    assert!(AppMode::Coding.is_coding());
    assert!(!AppMode::Coding.label().is_empty() && !AppMode::Coding.description().is_empty());
}

#[test]
fn 密钥来源与多账号回退及敏感请求头解析() {
    let temp = TempDir::new("keys-headers");
    let paths = AppPaths::at(temp.0.join("home"));
    let store = ConfigStore::open(paths.clone());

    let mut model_headers = IndexMap::new();
    model_headers.insert("m1".to_string(), IndexMap::from([("X-Model".to_string(), "1".to_string())]));
    store
        .update(|c| {
            c.providers.insert(
                "relay".into(),
                ProviderEntry {
                    name: None,
                    protocol: Some(String::new()),
                    base_url: Some("http://127.0.0.1:8080/v1".into()),
                    secret_headers: vec!["X-Custom-Auth".into()],
                    keys: vec![key_account("off-key", true), key_account("live-key", false)],
                    model_headers,
                    max_tokens_field: Some(String::new()),
                    prompt_cache_retention: Some("  ".into()),
                    ..Default::default()
                },
            );
            c.providers.insert(
                "other".into(),
                ProviderEntry {
                    base_url: Some("https://other.invalid/v1".into()),
                    api_key_env: Some("PATH".into()),
                    ..Default::default()
                },
            );
        })
        .unwrap();

    let creds = store.credentials();
    creds.set("relay#off-key", "secret-off-account").unwrap();
    creds.set("relay#live-key", "secret-live-account").unwrap();
    let header_store_key = secret_header_credential_key("relay", "  x-CUSTOM-auth ");
    assert_eq!(header_store_key, "relay@header:x-custom-auth");
    creds.set(&header_store_key, "header-secret-value").unwrap();

    let providers: Vec<ProviderConfig> = store.providers();
    let relay = providers.iter().find(|p| p.id == "relay").unwrap();
    assert_eq!(relay.api_key.as_deref(), Some("secret-live-account"), "主 Key 缺失时跳过停用账号取第一个启用 Key");
    assert_eq!(relay.name, "relay");
    assert_eq!(relay.protocol, PROTOCOL_OPENAI_CHAT);
    assert_eq!(relay.quirks.max_tokens_field, "max_tokens");
    assert_eq!(relay.quirks.prompt_cache_retention, None);
    assert!(relay.local, "127.0.0.1 应识别为本地服务");
    assert_eq!(relay.headers.get("X-Custom-Auth").map(String::as_str), Some("header-secret-value"));
    assert_eq!(relay.model_headers["m1"]["X-Model"], "1");
    assert_eq!(store.key_source("relay"), KeySource::None);
    // PATH 在测试环境中非空，用来在不修改进程环境变量的前提下覆盖 Env 分支。
    assert_eq!(store.key_source("other"), KeySource::Env("PATH".into()));
    assert_eq!(store.provider_base_url("relay"), "http://127.0.0.1:8080/v1");
    assert_eq!(store.provider_base_url("missing"), "");
    assert_eq!(store.provider_ids().len(), 2);
    assert_eq!(store.providers().len(), 2);

    creds.set("relay", "main-secret-key").unwrap();
    assert_eq!(store.key_source("relay"), KeySource::Stored);
    let relay = store.providers().into_iter().find(|p| p.id == "relay").unwrap();
    assert_eq!(relay.api_key.as_deref(), Some("main-secret-key"));

    let models_text = std::fs::read_to_string(paths.config_shard_file("models.toml")).unwrap();
    for secret in ["main-secret-key", "secret-live-account", "secret-off-account", "header-secret-value"] {
        assert!(!models_text.contains(secret), "配置文件不得落盘密钥内容 {secret}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(paths.credentials_file()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    creds.set("other", "other-stored-key").unwrap();
    store.remove_provider_credentials("relay").unwrap();
    assert_eq!(creds.get("relay"), None);
    assert_eq!(creds.get(&header_store_key), None);
    assert_eq!(creds.get("relay#off-key"), None);
    assert_eq!(creds.get("relay#live-key"), None);
    assert_eq!(creds.get("other").as_deref(), Some("other-stored-key"));
    let relay = store.providers().into_iter().find(|p| p.id == "relay").unwrap();
    assert_eq!(relay.headers.get("X-Custom-Auth"), None);
}

#[test]
fn 模型猜测输出上限与敏感请求头边界() {
    assert!(guess_vision("OpenAI/o3"));
    assert!(!guess_vision("o3-mini"));
    assert!(!guess_vision("o3-mini-high"));
    assert!(guess_vision("qwen3-vl-32b"));
    assert!(!guess_vision("deepseek-v4-pro"));

    assert!(guess_reasoning("claude-3-7-sonnet"));
    assert!(!guess_reasoning("claude-3-5-haiku"));
    assert!(guess_reasoning("gemini-2.5-pro"));
    assert!(!guess_reasoning("gemini-2.0-flash"));
    assert!(!guess_reasoning("gemini-2.5-flash-image"));
    assert!(!guess_reasoning("gpt-5-chat"));
    assert!(guess_reasoning("gpt-5.2"));
    assert!(!guess_reasoning("o1-mini"));

    assert_eq!(guess_limits("anthropic/claude-3-5-sonnet"), (Some(200_000), Some(8_192)));
    assert_eq!(guess_limits("claude-opus-4-5"), (Some(200_000), Some(64_000)));
    assert_eq!(guess_limits("gemini-2.0-flash"), (Some(1_048_576), Some(8_192)));
    assert_eq!(guess_limits("gpt-5-chat"), (None, None));
    assert_eq!(guess_limits("unknown-model-xyz"), (None, None));
    let info = guess_model_info("deepseek-v4-flash");
    assert_eq!(info.id, "deepseek-v4-flash");
    assert!(info.tools && info.reasoning && !info.images);

    let mut m = ModelInfo::new("gpt-4o");
    assert_eq!(output_limit(None, "gpt-4o"), OutputLimit::Guessed(16_384));
    assert_eq!(output_limit(Some(&m), "gpt-4o"), OutputLimit::Guessed(16_384));
    assert!(output_limit(Some(&m), "gpt-4o").is_estimated());
    m.max_output_tokens = Some(2048);
    assert_eq!(output_limit(Some(&m), "gpt-4o"), OutputLimit::Configured(2048));
    assert!(!output_limit(Some(&m), "gpt-4o").is_estimated());
    m.listed_max_output_tokens = Some(4096);
    assert_eq!(output_limit(Some(&m), "gpt-4o"), OutputLimit::Listed(4096));

    for header in ["Authorization", " set-cookie ", "X-Api-Key", "X-Auth-Token", "X-Custom-Signature"] {
        assert!(is_sensitive_header(header, "plain"), "{header} 应判为敏感头");
    }
    assert!(!is_sensitive_header("X-Request-Id", "req-123"));
    assert!(is_sensitive_header("X-Note", "Bearer abc.def"));
    assert!(is_sensitive_header("X-Note", "ghp_abcdefghijkl"));
    assert!(is_sensitive_header("X-Note", "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.sig"));
    assert!(!is_sensitive_header("X-Note", "eyJonly.one"));

    assert_eq!(protocol_label("unknown-proto"), "unknown-proto");
    assert_eq!(protocol_short("unknown-proto"), "unknown-proto");
    assert_eq!(protocols().len(), 4);
    for (id, _, _) in protocols() {
        assert!(!protocol_label(id).is_empty() && !protocol_short(id).is_empty());
    }
    let all = presets();
    let mut ids: Vec<_> = all.iter().map(|p| p.id).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), all.len(), "预设 id 不应重复");
    assert!(all.windows(2).all(|w| w[0].id < w[1].id), "预设按 id 排序，无厂商优先");
    let ds = all.iter().find(|p| p.id == "deepseek").unwrap();
    let entry = preset_entry(ds);
    assert_eq!(entry.protocol.as_deref(), Some(PROTOCOL_OPENAI_CHAT));
    assert_eq!(entry.max_tokens_field.as_deref(), None);
    assert!(entry.models.is_empty());
}

#[test]
fn 配置聚合结构序列化往返一致() {
    let cfg = Config::default();
    let text = toml_edit::ser::to_string(&cfg).unwrap();
    let back: Config = toml_edit::de::from_str(&text).unwrap();
    assert_eq!(back, cfg);
}
