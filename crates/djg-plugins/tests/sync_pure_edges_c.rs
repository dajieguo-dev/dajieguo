use std::collections::HashSet;
use std::path::PathBuf;

use argon2::{Algorithm, Argon2, Params, Version};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use djg_plugins::sync::crypto::{
    b64_decode, b64_encode, b64url_encode, decrypt_secret_value, dek_from_stored, dek_to_stored, derive_kek,
    encrypt_secret_value, generate_dek, generate_salt, pkce_challenge, pkce_verifier, random_bytes, sha256_hex,
    unwrap_dek, wrap_dek,
};
use djg_plugins::sync::merge::{MAX_SYNC_VALUE_BYTES, MergeAction, WireItem, decide, valid_item_key, value_fits};
use djg_plugins::sync::scope::SyncCategories;
use djg_plugins::sync::state::{
    SYNC_STATE_VERSION, SecretShadow, ShadowEntry, bind_account, load_state, reset_for_new_epoch, save_state,
    state_path, unbind_account,
};
use djg_plugins::sync::{DEFAULT_ACCOUNT_URL, SyncRunState, SyncService, SyncState, validate_server_url};
use djg_plugins::templates::TemplateStore;
use djg_plugins::workbench::Workbench;
use djg_plugins::{AppPaths, ConfigStore};
use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-sync-c-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn argon2id口令派生字符数门槛独立参数核对与盐唯一性() {
    let salt = generate_salt();
    assert_eq!(salt.len(), 16);
    assert_ne!(salt, [0u8; 16]);
    assert!(derive_kek("1234567".to_string(), salt).await.is_err());
    assert!(derive_kek("密码密码密码".to_string(), salt).await.is_err(), "6 个中文字符虽 18 字节仍不足 8 字符");

    let pass = "一二三四五六七八";
    let kek = derive_kek(pass.to_string(), salt).await.unwrap();
    let params = Params::new(65_536, 3, 1, Some(32)).unwrap();
    let argon = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let mut expected = [0u8; 32];
    argon.hash_password_into(pass.as_bytes(), &salt, &mut expected).unwrap();
    assert_eq!(*kek, expected, "Argon2id m=65536,t=3,p=1 独立计算一致");

    let salt2 = generate_salt();
    assert_ne!(salt, salt2);
    let kek_other_salt = derive_kek(pass.to_string(), salt2).await.unwrap();
    assert_ne!(*kek, *kek_other_salt, "不同盐派生出不同 KEK");

    let mut salts = HashSet::new();
    for _ in 0..32 {
        salts.insert(generate_salt());
    }
    assert_eq!(salts.len(), 32);
    let mut deks = HashSet::new();
    for _ in 0..32 {
        deks.insert(generate_dek());
    }
    assert_eq!(deks.len(), 32);
}

#[test]
fn pkce与sha256与base64编码纯函数向量() {
    assert_eq!(
        pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    let v1 = pkce_verifier();
    let v2 = pkce_verifier();
    assert_ne!(v1, v2);
    assert_eq!(v1.len(), 43);
    assert!(v1.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));

    assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");

    let bytes = [0u8, 1, 127, 128, 254, 255, 42];
    assert_eq!(b64_decode(&format!("  {}\n", b64_encode(&bytes))).unwrap(), bytes);
    assert_eq!(b64_decode("").unwrap(), Vec::<u8>::new());
    assert!(b64_decode("!!!not-base64!!!").is_err());
    assert_eq!(b64url_encode(&[0xfb, 0xff, 0xef]), "-__v");
    let r: [u8; 64] = random_bytes();
    assert_ne!(r, [0u8; 64]);
}

#[test]
fn dek包裹解包随机nonce与防篡改截断边界() {
    let kek: [u8; 32] = random_bytes();
    let dek: [u8; 32] = generate_dek();
    let w1 = wrap_dek(&kek, &dek, "user-1");
    let w2 = wrap_dek(&kek, &dek, "user-1");
    assert_ne!(w1, w2, "同一 DEK 两次包裹密文不同（随机 nonce）");
    assert_eq!(STANDARD.decode(&w1).unwrap().len(), 24 + 32 + 16);
    assert_eq!(*unwrap_dek(&kek, &w1, "user-1").unwrap(), dek);

    for idx in [0usize, 23, 24, 36, 71] {
        let mut raw = STANDARD.decode(&w1).unwrap();
        raw[idx] ^= 0x40;
        let bad = STANDARD.encode(raw);
        assert!(unwrap_dek(&kek, &bad, "user-1").is_err(), "字节 {idx} 篡改必须拒绝");
    }
    for len in [0usize, 23, 24, 39, 71] {
        let raw = vec![0u8; len];
        assert!(unwrap_dek(&kek, &STANDARD.encode(raw), "user-1").is_err(), "长度 {len} 拒绝");
    }
    let mut extra = STANDARD.decode(&w1).unwrap();
    extra.push(0);
    assert!(unwrap_dek(&kek, &STANDARD.encode(extra), "user-1").is_err());
    assert!(unwrap_dek(&kek, "%%%bad%%%", "user-1").is_err());

    let wrong_kek: [u8; 32] = random_bytes();
    assert!(unwrap_dek(&wrong_kek, &w1, "user-1").is_err());
}

#[test]
fn 凭据值加解密异常字段与dek存储编码边界() {
    let dek: [u8; 32] = random_bytes();
    let aad = "user-9:secret:cred:prov";
    let v1 = encrypt_secret_value(&dek, aad, "");
    assert_eq!(decrypt_secret_value(&dek, aad, &v1).unwrap(), "");
    assert_eq!(v1["enc"], "xchacha20-v1");
    assert_eq!(v1.as_object().unwrap().len(), 2);

    let secret = "sk-多行\n密码\r\n结尾= ".repeat(20);
    let v2 = encrypt_secret_value(&dek, aad, &secret);
    assert_eq!(decrypt_secret_value(&dek, aad, &v2).unwrap(), secret);
    let v3 = encrypt_secret_value(&dek, aad, &secret);
    assert_ne!(v2["data"], v3["data"]);
    assert_eq!(decrypt_secret_value(&dek, aad, &v3).unwrap(), secret);

    for bad in [
        json!({"enc": "aes-gcm", "data": v2["data"]}),
        json!({"data": v2["data"]}),
        json!({"enc": "xchacha20-v1"}),
        json!({"enc": "xchacha20-v1", "data": 123}),
        json!({"enc": "xchacha20-v1", "data": "%%%"}),
        json!({"enc": "xchacha20-v1", "data": b64_encode(&[0u8; 39])}),
        json!({"enc": "xchacha20-v1", "data": b64_encode(&[0u8; 40])}),
    ] {
        assert!(decrypt_secret_value(&dek, aad, &bad).is_err(), "{bad} 应拒绝");
    }
    let other_dek: [u8; 32] = random_bytes();
    assert!(decrypt_secret_value(&other_dek, aad, &v2).is_err());

    let stored = dek_to_stored(&dek);
    assert_eq!(dek_from_stored(&format!(" \n{stored}\t ")).unwrap(), dek);
    for n in [0usize, 16, 31, 33, 64] {
        let bad = b64_encode(&vec![7u8; n]);
        assert!(dek_from_stored(&bad).is_none(), "{n} 字节不能当 DEK");
    }
    assert!(dek_from_stored("not base64!!").is_none());
}

#[test]
fn merge三路合并删除并发与线格式兼容与精确体积边界() {
    let b = json!("b");
    let l = json!("l");
    let r = json!("r");

    assert_eq!(decide(None, None, None, true), MergeAction::Noop);
    assert_eq!(decide(None, None, Some(&r), true), MergeAction::TakeRemote(Some(r.clone())));
    assert_eq!(decide(None, Some(&l), None, true), MergeAction::PushLocal(Some(l.clone())));
    assert_eq!(decide(Some(&b), None, None, true), MergeAction::Noop, "双方都删除到 None 一致");
    assert_eq!(decide(Some(&b), None, Some(&r), true), MergeAction::PushLocal(None));
    assert_eq!(decide(Some(&b), None, Some(&r), false), MergeAction::TakeRemote(Some(r.clone())));
    assert_eq!(decide(Some(&b), Some(&l), None, false), MergeAction::TakeRemote(None));
    assert_eq!(decide(None, Some(&l), Some(&l), false), MergeAction::Noop, "本地远端恰好改成同一值");

    let present = WireItem::present("k", 5, json!({"a": 1}));
    assert_eq!(present.value_opt(), Some(json!({"a": 1})));
    assert!(!present.deleted);
    let mut tomb_with_value = WireItem::present("k", 6, json!({"a": 1}));
    tomb_with_value.deleted = true;
    assert_eq!(tomb_with_value.value_opt(), None, "墓碑优先于残留 value");
    assert_eq!(WireItem::tombstone("k", 7).value_opt(), None);
    assert_eq!(WireItem::base_rev_for_local(None), 0);
    assert_eq!(WireItem::base_rev_for_local(Some(99)), 99);

    let from_min: WireItem = serde_json::from_value(json!({"key": "x"})).unwrap();
    assert_eq!((from_min.rev, from_min.deleted, from_min.value.is_none()), (0, false, true));
    let round: WireItem = serde_json::from_value(serde_json::to_value(&present).unwrap()).unwrap();
    assert_eq!(round.value_opt(), present.value_opt());

    assert!(valid_item_key("a"));
    assert!(valid_item_key("1"));
    assert!(valid_item_key(&"a".repeat(200)));
    assert!(!valid_item_key(&"a".repeat(201)));
    assert!(!valid_item_key(""));
    for ch in ['_', '.', ':', '#', '@', '-'] {
        assert!(valid_item_key(&format!("a{ch}z")), "允许字符 {ch}");
    }
    for ch in ['/', ' ', '%', '+', '~', '=', '\n'] {
        assert!(!valid_item_key(&format!("a{ch}z")), "禁止字符 {ch:?}");
    }

    let exact = Value::String("x".repeat(MAX_SYNC_VALUE_BYTES - 2));
    assert_eq!(serde_json::to_vec(&exact).unwrap().len(), MAX_SYNC_VALUE_BYTES);
    assert!(value_fits(&exact));
    let over = Value::String("x".repeat(MAX_SYNC_VALUE_BYTES - 1));
    assert!(!value_fits(&over));
}

#[test]
fn 同步服务地址校验_https与非回环强制与凭据参数拒绝() {
    assert_eq!(validate_server_url("  HTTPS://Example.COM/  ").unwrap(), "https://example.com");
    assert_eq!(validate_server_url("https://example.com/base/path/").unwrap(), "https://example.com/base/path");
    assert_eq!(validate_server_url("http://127.0.0.1:8787/").unwrap(), "http://127.0.0.1:8787");
    assert!(validate_server_url("http://localhost:8787").is_ok());
    assert!(validate_server_url("http://[::1]:8787/mcp").is_ok());
    assert!(validate_server_url("https://example.com/path?a=1").is_err());

    for bad in [
        "http://account.example.com",
        "http://192.168.1.5:8787",
        "http://10.0.0.1",
        "http://127.0.0.2:8787",
        "https://user@example.com",
        "https://:pass@example.com",
        "https://example.com/#frag",
        "https://example.com?x",
        "ftp://127.0.0.1",
        "ws://127.0.0.1:8787",
        "file:///tmp/sock",
        "",
        "   ",
        "example.com",
        "http://",
    ] {
        assert!(validate_server_url(bad).is_err(), "应拒绝: {bad}");
    }
}

#[test]
fn 同步状态游标deferred持久化与兼容修复与绑定代际重置() {
    let tmp = TempDir::new("state");
    let paths = AppPaths::at(tmp.0.clone());
    assert_eq!(load_state(&paths).cursor, 0);
    assert!(!state_path(&paths).exists(), "读取不存在的 state.json 不主动建文件");

    let mut s = SyncState {
        cursor: 12345,
        cloud_epoch: 3,
        paired: true,
        server_url: Some("https://sync.example.com".into()),
        ..Default::default()
    };
    s.deferred.insert("provider:a".into(), WireItem::present("provider:a", 44, json!({"k": [1, 2]})));
    s.deferred.insert("provider:b".into(), WireItem::tombstone("provider:b", 45));
    s.shadow.insert("provider:a".into(), ShadowEntry { rev: 44, value: Some(json!({"k": [1]})) });
    s.secret_shadow.insert("secret:cred:x".into(), SecretShadow { rev: 46, plain_hash: Some("deadbeef".into()) });
    save_state(&paths, &s).unwrap();
    let loaded = load_state(&paths);
    assert_eq!(loaded.cursor, 12345);
    assert_eq!(loaded.deferred.len(), 2);
    assert_eq!(loaded.deferred["provider:b"].value_opt(), None);
    assert_eq!(loaded.shadow["provider:a"].rev, 44);
    assert_eq!(loaded.secret_shadow["secret:cred:x"].plain_hash.as_deref(), Some("deadbeef"));
    assert_eq!(loaded.server_url.as_deref(), Some("https://sync.example.com"));

    let raw = json!({
        "version": 99,
        "device_id": "   ",
        "cursor": 77,
        "account_id": "u1",
        "deferred": {"skill:s1": {"key": "skill:s1", "rev": 9, "deleted": false, "value": {"x": 1}}},
        "future_field_not_known": {"keep": true}
    });
    std::fs::write(state_path(&paths), serde_json::to_vec_pretty(&raw).unwrap()).unwrap();
    let migrated = load_state(&paths);
    assert_eq!(migrated.version, SYNC_STATE_VERSION);
    assert_ne!(migrated.device_id.trim(), "");
    assert_ne!(migrated.device_id, "   ");
    assert_eq!(migrated.cursor, 77);
    assert_eq!(migrated.deferred.len(), 1);
    assert!(migrated.device_id.contains('-'));

    let default_a = SyncState::default();
    let default_b = SyncState::default();
    assert_ne!(default_a.device_id, default_b.device_id);
    assert!(
        !default_a.categories.secrets
            && default_a.categories.models
            && default_a.categories.agent
            && default_a.categories.files
    );

    let mut bound = SyncState {
        server_url: Some("https://custom.example.com".into()),
        cursor: 50,
        paired: true,
        last_error: Some("old err".into()),
        last_note: Some("note".into()),
        ..Default::default()
    };
    bound.account_id = Some("u1".into());
    bound.deferred.insert("k".into(), WireItem::present("k", 1, json!(1)));
    bind_account(&mut bound, "  u1  ", "Label 2");
    assert_eq!(bound.cursor, 50, "同账号只是两边多了空白不重置游标");
    assert_eq!(bound.account_id.as_deref(), Some("u1"));
    assert_eq!(bound.account_label, "Label 2");
    assert!(bound.paired && bound.last_error.is_some());

    bind_account(&mut bound, "u2", "other");
    assert_eq!(bound.account_id.as_deref(), Some("u2"));
    assert_eq!(bound.cursor, 0);
    assert!(bound.deferred.is_empty() && !bound.paired && bound.last_error.is_none() && bound.last_note.is_none());
    assert_eq!(bound.server_url.as_deref(), Some("https://custom.example.com"), "切账号保留自建服务地址");

    bound.cursor = 999;
    bound.cloud_epoch = 1;
    bound.paired = true;
    bound.categories.secrets = true;
    reset_for_new_epoch(&mut bound, 5, 777, "epoch reset reason");
    assert_eq!(bound.cloud_epoch, 5);
    assert_eq!(bound.cursor, 777);
    assert!(!bound.paired && !bound.categories.secrets);
    assert_eq!(bound.last_note.as_deref(), Some("epoch reset reason"));
    assert_eq!(bound.account_id.as_deref(), Some("u2"));
    assert_eq!(bound.server_url.as_deref(), Some("https://custom.example.com"));

    unbind_account(&mut bound);
    assert_eq!(bound.account_id, None);
    assert_eq!(bound.account_label, "");
    assert_eq!(bound.server_url.as_deref(), Some("https://custom.example.com"));
}

#[test]
fn 同步类别白名单危险配置键永不开启且开关映射精确() {
    let defaults = SyncCategories::default();
    assert!(defaults.enabled_for_key("defaults.model"));
    assert!(defaults.enabled_for_key("provider:deepseek"));
    assert!(defaults.enabled_for_key("agent.behavior"));
    assert!(defaults.enabled_for_key("file:AGENTS.md"));
    assert!(!defaults.enabled_for_key("secret:cred:k"));
    assert!(!defaults.enabled_for_key("secrets:k"), "前缀必须精确 secret:");

    let models_only = SyncCategories { models: true, agent: false, files: false, secrets: false };
    assert!(models_only.enabled_for_key("routing_group:g"));
    assert!(!models_only.enabled_for_key("agent.instructions"));
    assert!(!models_only.enabled_for_key("template:t"));

    for m in [false, true] {
        for a in [false, true] {
            for f in [false, true] {
                for s in [false, true] {
                    let cats = SyncCategories { models: m, agent: a, files: f, secrets: s };
                    for forbidden in [
                        "defaults.permission_mode",
                        "defaults.sandbox_mode",
                        "permission.rules",
                        "sandbox.mode",
                        "mcp.servers",
                        "mcp:server",
                        "computer",
                        "network.proxy",
                        "workspace.default_dir",
                        "provider",
                        "providers:p",
                    ] {
                        assert!(!cats.enabled_for_key(forbidden), "{forbidden} 永不进同步");
                    }
                    assert_eq!(cats.enabled_for_key("secret:x"), s);
                    assert_eq!(cats.enabled_for_key("agent.role:r"), a);
                    assert_eq!(cats.enabled_for_key("skill:x"), f);
                    assert_eq!(cats.enabled_for_key("profile:p"), m);
                    assert_eq!(cats.any_config_enabled(), m || a);
                }
            }
        }
    }
}

#[tokio::test]
async fn sync_service_set_server_url纯本地校验与落盘往返() {
    assert!(std::env::var("DAJIEGUO_ACCOUNT_URL").is_err(), "测试要求未设环境变量覆盖");
    let tmp = TempDir::new("svc-url");
    let paths = AppPaths::at(tmp.0.clone());
    paths.ensure().unwrap();
    let config = ConfigStore::open(paths.clone());
    let templates = TemplateStore::open(&paths);
    let wb = Workbench::in_memory();
    let svc = SyncService::new(
        paths.clone(),
        config,
        templates,
        wb,
        tokio::runtime::Handle::current(),
        DEFAULT_ACCOUNT_URL.to_string(),
    );
    assert_eq!(svc.server_url(), DEFAULT_ACCOUNT_URL);
    assert_eq!(svc.custom_server_url(), None);
    assert!(!svc.server_url_from_env());
    assert!(matches!(svc.status().run_state, SyncRunState::SignedOut));

    assert!(svc.set_server_url("http://example.com").is_err());
    assert_eq!(svc.custom_server_url(), None);
    assert_eq!(svc.server_url(), DEFAULT_ACCOUNT_URL);

    let local = svc.set_server_url("http://127.0.0.1:8787/sync/").unwrap();
    assert_eq!(local, "http://127.0.0.1:8787/sync");
    assert_eq!(svc.server_url(), local);
    assert_eq!(svc.custom_server_url().as_deref(), Some("http://127.0.0.1:8787/sync"));
    assert_eq!(load_state(&paths).server_url.as_deref(), Some("http://127.0.0.1:8787/sync"));
    assert_eq!(svc.state_snapshot().server_url, svc.custom_server_url());

    let reset = svc.set_server_url("   ").unwrap();
    assert_eq!(reset, DEFAULT_ACCOUNT_URL);
    assert_eq!(svc.custom_server_url(), None);
    assert_eq!(load_state(&paths).server_url, None);

    assert!(svc.set_server_url("https://u:p@example.com").is_err());
    assert_eq!(svc.server_url(), DEFAULT_ACCOUNT_URL);
}
