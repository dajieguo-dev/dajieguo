//! 对运行中的本地（或测试环境）账号同步 Worker 做真实端到端测试。
//!
//! 运行方式（先启动 `wrangler dev --local` 并应用本地 D1 迁移，测试机开启 `DEV_AUTH_ENABLED:1`）：
//!   DAJIEGUO_ACCOUNT_URL=http://127.0.0.1:18791 cargo test -p djg-plugins --test sync_live -- --nocapture
//! 未设置 `DAJIEGUO_ACCOUNT_URL` 时自动跳过（常规离线 `cargo test --workspace` 不依赖外部服务）。

use std::sync::Arc;
use std::time::{Duration, Instant};

use djg_plugins::paths::AppPaths;
use djg_plugins::sync::{PairChoice, SyncService};
use djg_plugins::templates::TemplateStore;
use djg_plugins::workbench::Workbench;
use serde_json::json;

const LIVE_RELAY_SECRET: &str = concat!("sk-", "live-rust-e2e-plaintext-secret");
const LIVE_MULTI_KEY: &str = concat!("sk-", "multi-key-live");
const LIVE_HEADER_KEY: &str = concat!("sk-", "custom-header-live");
const LIVE_AFTER_BAD: &str = concat!("sk-", "after-bad-item");

fn unique_email() -> String {
    format!("rust-e2e-{}@example.com", djg_core::new_id().replace('-', "").chars().take(12).collect::<String>())
}

async fn mint_login_codes_for(client: &reqwest::Client, base: &str, email: &str, count: usize) -> Vec<String> {
    let send: serde_json::Value = client
        .post(format!("{base}/auth/email/send"))
        .json(&serde_json::json!({ "email": email }))
        .send()
        .await
        .expect("send code request")
        .json()
        .await
        .expect("send code json");
    let dev_code = send.get("dev_code").and_then(|v| v.as_str()).expect("dev server returns dev_code").to_string();
    let verify = client
        .post(format!("{base}/auth/email/verify"))
        .json(&serde_json::json!({ "email": email, "code": dev_code }))
        .send()
        .await
        .expect("verify request");
    assert_eq!(verify.status(), reqwest::StatusCode::OK, "verify code failed");
    let cookie = verify
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .expect("set-cookie header")
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let mut codes = Vec::new();
    for _ in 0..count {
        let page: serde_json::Value = client
            .get(format!("{base}/auth/code?format=json"))
            .header("cookie", &cookie)
            .send()
            .await
            .expect("csrf request")
            .json()
            .await
            .expect("csrf json");
        let csrf = page.get("csrf").and_then(|v| v.as_str()).expect("csrf field").to_string();
        let minted: serde_json::Value = client
            .post(format!("{base}/auth/code/mint"))
            .header("cookie", &cookie)
            .json(&serde_json::json!({ "csrf": csrf }))
            .send()
            .await
            .expect("mint code request")
            .json()
            .await
            .expect("mint code json");
        codes.push(minted.get("code").and_then(|v| v.as_str()).expect("code field").to_string());
    }
    codes
}

async fn mint_login_codes(client: &reqwest::Client, base: &str, count: usize) -> Vec<String> {
    mint_login_codes_for(client, base, &unique_email(), count).await
}

struct TempHome(std::path::PathBuf);
impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_service(
    home: &std::path::Path,
    rt: tokio::runtime::Handle,
    base_url: &str,
) -> (Arc<djg_plugins::config::ConfigStore>, Arc<SyncService>) {
    let paths = AppPaths::at(home.to_path_buf());
    paths.ensure().unwrap();
    let config = djg_plugins::config::ConfigStore::open(paths.clone());
    let templates = TemplateStore::open(&paths);
    let workbench = Workbench::open(&paths);
    let service = SyncService::new(paths, config.clone(), templates, workbench, rt, base_url.to_string());
    (config, service)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 真实服务端上的后台自动同步_权限隔离与端到端密钥同步() {
    let Some(base) = std::env::var("DAJIEGUO_ACCOUNT_URL")
        .ok()
        .map(|s| s.trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
    else {
        eprintln!("skip live sync test: DAJIEGUO_ACCOUNT_URL not set");
        return;
    };
    let rt = tokio::runtime::Handle::current();
    djg_plugins::ensure_tls_provider();
    let http = reqwest::Client::new();

    let dir_a = TempHome(std::env::temp_dir().join(format!("djg-live-a-{}", djg_core::new_id())));
    let dir_b = TempHome(std::env::temp_dir().join(format!("djg-live-b-{}", djg_core::new_id())));
    let dir_c = TempHome(std::env::temp_dir().join(format!("djg-live-c-{}", djg_core::new_id())));
    std::fs::create_dir_all(&dir_a.0).unwrap();
    std::fs::create_dir_all(&dir_b.0).unwrap();
    std::fs::create_dir_all(&dir_c.0).unwrap();

    let codes = mint_login_codes(&http, &base, 2).await;
    let (cfg_a, svc_a) = make_service(&dir_a.0, rt.clone(), &base);
    let (cfg_b, svc_b) = make_service(&dir_b.0, rt.clone(), &base);

    svc_a.login_with_code(codes[0].clone()).await.unwrap().unwrap();
    svc_b.login_with_code(codes[1].clone()).await.unwrap().unwrap();

    cfg_a
        .update(|c| {
            c.defaults.provider = Some("relay".into());
            c.defaults.model = Some("model-a".into());
            c.agent.custom_instructions = "initial instructions".into();
            c.permissions.allow.push("bash:only-a-allow-rule".into());
            c.providers.insert(
                "relay".into(),
                djg_plugins::config::ProviderEntry {
                    base_url: Some("https://relay.live-e2e.example.com/v1".into()),
                    ..Default::default()
                },
            );
        })
        .unwrap();
    cfg_b
        .update(|c| {
            c.permissions.allow.push("bash:only-b-allow-rule".into());
            c.ui.theme = "dark".into();
        })
        .unwrap();

    svc_a.pair(PairChoice::MergeLocalWins).await.unwrap().unwrap();
    svc_b.pair(PairChoice::MergeLocalWins).await.unwrap().unwrap();

    let b_cfg = cfg_b.get();
    assert_eq!(b_cfg.defaults.model.as_deref(), Some("model-a"));
    assert_eq!(b_cfg.agent.custom_instructions, "initial instructions");
    assert!(b_cfg.permissions.allow.contains(&"bash:only-b-allow-rule".to_string()));
    assert!(!b_cfg.permissions.allow.iter().any(|r| r == "bash:only-a-allow-rule"));

    svc_a.start();
    svc_b.start();
    tokio::time::sleep(Duration::from_secs(2)).await;
    cfg_a.update(|c| c.agent.custom_instructions = "auto-propagated-without-manual-sync".into()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if cfg_b.get().agent.custom_instructions == "auto-propagated-without-manual-sync" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    assert_eq!(
        cfg_b.get().agent.custom_instructions,
        "auto-propagated-without-manual-sync",
        "background auto sync and event wake did not propagate"
    );

    cfg_a
        .update(|c| {
            c.network.disable_background_requests = true;
            c.agent.custom_instructions = "paused-auto".into();
        })
        .unwrap();
    tokio::time::sleep(Duration::from_secs(7)).await;
    assert_ne!(cfg_b.get().agent.custom_instructions, "paused-auto");
    svc_a.sync_now().await.unwrap().unwrap();
    let dl2 = Instant::now() + Duration::from_secs(15);
    while Instant::now() < dl2 && cfg_b.get().agent.custom_instructions != "paused-auto" {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    assert_eq!(cfg_b.get().agent.custom_instructions, "paused-auto");

    // E2EE：含 @ 和 # 的真实凭据键（敏感请求头、多账号 Key）也能过服务端 KEY_PATTERN 并同步
    cfg_a.credentials().set("relay", LIVE_RELAY_SECRET).unwrap();
    cfg_a.credentials().set("relay#key-1", LIVE_MULTI_KEY).unwrap();
    cfg_a.credentials().set("relay@header:x-custom-key", LIVE_HEADER_KEY).unwrap();
    svc_a.enable_secret_sync("passphrase-for-rust-e2e".into()).await.unwrap().unwrap();
    svc_a.sync_now().await.unwrap().unwrap();
    svc_b.enable_secret_sync("passphrase-for-rust-e2e".into()).await.unwrap().unwrap();
    svc_b.sync_now().await.unwrap().unwrap();
    assert_eq!(cfg_b.credentials().get("relay").as_deref(), Some(LIVE_RELAY_SECRET));
    assert_eq!(cfg_b.credentials().get("relay#key-1").as_deref(), Some(LIVE_MULTI_KEY));
    assert_eq!(cfg_b.credentials().get("relay@header:x-custom-key").as_deref(), Some(LIVE_HEADER_KEY));

    let state_raw = std::fs::read_to_string(dir_a.0.join("sync/state.json")).unwrap();
    assert!(!state_raw.contains(LIVE_RELAY_SECRET));

    // 单个损坏密文不阻塞同批后续合法密钥、游标可推进且坏项进 deferred 重试；远端清理墓碑后 deferred 清空
    let bad_push = svc_a
        .auth()
        .authed_value(
            reqwest::Method::POST,
            "/sync/v1/push",
            Some(json!({
                "device_id": "inject-bad",
                "items": [{ "key": "secret:cred:aaa-broken", "base_rev": 0, "deleted": false, "value": { "enc": "xchacha20-v1", "data": "bad" } }]
            })),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    let bad_rev = bad_push["applied"][0]["rev"].as_u64().unwrap();
    cfg_a.credentials().set("zzz-valid-after-bad", LIVE_AFTER_BAD).unwrap();
    svc_a.sync_now().await.unwrap().unwrap();

    let b_res = svc_b.sync_now().await.unwrap().unwrap();
    assert!(!b_res.is_empty());
    assert_eq!(cfg_b.credentials().get("zzz-valid-after-bad").as_deref(), Some(LIVE_AFTER_BAD));
    assert!(
        svc_b.state_snapshot().deferred.contains_key("secret:cred:aaa-broken"),
        "undecryptable ciphertext must be deferred"
    );

    svc_a
        .auth()
        .authed_value(
            reqwest::Method::POST,
            "/sync/v1/push",
            Some(json!({
                "device_id": "cleanup-bad",
                "items": [{ "key": "secret:cred:aaa-broken", "base_rev": bad_rev, "deleted": true }]
            })),
            Duration::from_secs(30),
        )
        .await
        .unwrap();
    svc_b.sync_now().await.unwrap().unwrap();
    assert!(
        !svc_b.state_snapshot().deferred.contains_key("secret:cred:aaa-broken"),
        "deferred entry must clear after tombstone"
    );
    assert!(svc_b.state_snapshot().last_error.is_none());

    // 跨账号防护：把另一个账号 C 的 refresh token 塞进 A，A 的旧 state 绝不能把数据同步到 C 云端
    let orig_a_rt = cfg_a.credentials().get("account:refresh_token").unwrap();
    let c_codes = mint_login_codes_for(&http, &base, &unique_email(), 1).await;
    let (cfg_c, svc_c) = make_service(&dir_c.0, rt.clone(), &base);
    svc_c.login_with_code(c_codes[0].clone()).await.unwrap().unwrap();
    let c_rt = cfg_c.credentials().get("account:refresh_token").unwrap();
    cfg_a.credentials().set_force("account:refresh_token", &c_rt).unwrap();
    let cross = svc_a.sync_now().await.unwrap();
    assert!(cross.is_err(), "account mismatch between token and state must reject sync");
    let c_pull = svc_c
        .auth()
        .authed_value(reqwest::Method::GET, "/sync/v1/pull?cursor=0&limit=100", None, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(c_pull["items"].as_array().map(Vec::len), Some(0), "account A data leaked into account C cloud");
    cfg_a.credentials().set_force("account:refresh_token", &orig_a_rt).unwrap();
    svc_a.sync_now().await.unwrap().unwrap();

    // 云端重置代际传播：另一台设备收到 epoch 变化后保留本地文件/配置、进入待配对，绝不自动把云端重新填满
    svc_a.delete_cloud_data().await.unwrap().unwrap();
    let dl_epoch = Instant::now() + Duration::from_secs(20);
    while Instant::now() < dl_epoch && svc_b.state_snapshot().paired {
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let b_after_reset = svc_b.state_snapshot();
    assert!(!b_after_reset.paired, "peer must leave auto sync and require pairing after cloud reset");
    assert_eq!(cfg_b.get().agent.custom_instructions, "paused-auto", "cloud reset must not clear local settings");
    assert_eq!(
        cfg_b.credentials().get("relay").as_deref(),
        Some(LIVE_RELAY_SECRET),
        "cloud reset must keep local API keys"
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    let cloud_pull = svc_a
        .auth()
        .authed_value(reqwest::Method::GET, "/sync/v1/pull?cursor=0&limit=100", None, Duration::from_secs(30))
        .await
        .unwrap();
    assert_eq!(
        cloud_pull["items"].as_array().map(Vec::len),
        Some(0),
        "peer must not auto re-upload deleted cloud data"
    );

    // 显式重新配对后正常恢复同步
    svc_a.pair(PairChoice::MergeLocalWins).await.unwrap().unwrap();
    svc_b.pair(PairChoice::MergeLocalWins).await.unwrap().unwrap();
    cfg_a.update(|c| c.agent.custom_instructions = "after-cloud-reset".into()).unwrap();
    svc_a.sync_now().await.unwrap().unwrap();
    svc_b.sync_now().await.unwrap().unwrap();
    assert_eq!(cfg_b.get().agent.custom_instructions, "after-cloud-reset");

    let _ = svc_a.logout().await;
    let _ = svc_b.logout().await;
    assert!(cfg_a.credentials().get("relay").is_some());
    assert!(cfg_a.credentials().get("account:refresh_token").is_none());
}
