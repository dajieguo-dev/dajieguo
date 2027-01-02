use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use djg_core::ProviderConfig;
use djg_plugins::balance::{fetch_provider_balance, format_amount};
use djg_plugins::{AppPaths, ConfigStore};
use indexmap::IndexMap;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("djg-balance-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct Route {
    status: u16,
    content_type: &'static str,
    body: String,
}

impl Route {
    fn json(v: Value) -> Self {
        Self { status: 200, content_type: "application/json", body: v.to_string() }
    }

    fn status(status: u16, body: &str) -> Self {
        Self { status, content_type: "application/json", body: body.to_string() }
    }

    fn html() -> Self {
        Self {
            status: 200,
            content_type: "text/html",
            body: "<!doctype html><html><title>控制台</title></html>".into(),
        }
    }
}

#[derive(Default)]
struct MockState {
    routes: HashMap<String, Route>,
    requests: Vec<(String, Option<String>)>,
}

struct MockServer {
    origin: String,
    state: Arc<Mutex<MockState>>,
}

impl MockServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(MockState::default()));
        let srv_state = state.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = srv_state.clone();
                tokio::spawn(async move {
                    let _ = serve_one(stream, st).await;
                });
            }
        });
        Self { origin, state }
    }

    fn route(&self, path: &str, r: Route) {
        self.state.lock().unwrap().routes.insert(path.to_string(), r);
    }

    fn requested_paths(&self) -> Vec<String> {
        self.state.lock().unwrap().requests.iter().map(|(p, _)| p.clone()).collect()
    }

    fn auth_for(&self, path: &str) -> Option<String> {
        self.state.lock().unwrap().requests.iter().find(|(p, _)| p == path).and_then(|(_, a)| a.clone())
    }
}

async fn serve_one(mut stream: TcpStream, state: Arc<Mutex<MockState>>) -> std::io::Result<()> {
    let mut buf = vec![0u8; 16384];
    let mut n = 0;
    loop {
        let read = stream.read(&mut buf[n..]).await?;
        if read == 0 {
            return Ok(());
        }
        n += read;
        if n >= 4 && buf[..n].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if n == buf.len() {
            return Ok(());
        }
    }
    let head = String::from_utf8_lossy(&buf[..n]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let path = first.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
    let mut auth = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':')
            && k.eq_ignore_ascii_case("authorization")
        {
            auth = Some(v.trim().to_string());
        }
    }
    let reply = {
        let mut st = state.lock().unwrap();
        st.requests.push((path.clone(), auth));
        st.routes.get(&path).cloned()
    };
    let route = reply.unwrap_or_else(|| Route::status(404, r#"{"error":{"message":"not found"}}"#));
    let body = route.body.as_bytes();
    let status_text = match route.status {
        200 => "OK",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        route.status,
        status_text,
        route.content_type,
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await
}

fn provider(base_url: &str) -> ProviderConfig {
    ProviderConfig {
        id: "relay".into(),
        name: "中转站".into(),
        protocol: "openai-chat".into(),
        base_url: base_url.to_string(),
        api_key: Some("sk-test-key".into()),
        api_key_env: None,
        headers: IndexMap::new(),
        model_headers: IndexMap::new(),
        keys: Vec::new(),
        models: Vec::new(),
        quirks: Default::default(),
        local: false,
    }
}

fn store(tmp: &TempDir) -> Arc<ConfigStore> {
    let paths = AppPaths::at(tmp.0.clone());
    paths.ensure().unwrap();
    ConfigStore::open(paths)
}

#[test]
fn format_amount_handles_currency_and_precision() {
    assert_eq!(format_amount(20.405925, "USD"), "$20.4059");
    assert_eq!(format_amount(20.0, "USD"), "$20.00");
    assert_eq!(format_amount(0.9999376, "USD"), "$0.9999");
    assert_eq!(format_amount(0.0000624, "USD"), "$0.000062");
    assert_eq!(format_amount(110.0, "CNY"), "¥110.00");
    assert_eq!(format_amount(12.5, "积分"), "12.50 积分");
}

#[tokio::test]
async fn usage_first_hit_parses_balance_plan_and_today_cost() {
    let srv = MockServer::start().await;
    srv.route(
        "/v1/usage",
        Route::json(serde_json::json!({
            "balance": 0.9999376,
            "remaining": 0.9999376,
            "unit": "USD",
            "planName": "钱包余额",
            "isValid": true,
            "usage": { "today": { "actual_cost": 0.0000624, "cost": 0.000096 } }
        })),
    );
    let tmp = TempDir::new();
    let p = provider(&format!("{}/v1", srv.origin));
    let b = fetch_provider_balance(store(&tmp), &p).await.unwrap();
    assert_eq!(b.remaining, Some(0.9999376));
    assert_eq!(b.unit, "USD");
    assert_eq!(b.plan_name.as_deref(), Some("钱包余额"));
    assert_eq!(b.today_cost, Some(0.0000624));
    assert_eq!(b.source_path, "/v1/usage");
    assert_eq!(srv.requested_paths(), vec!["/v1/usage"]);
    assert_eq!(srv.auth_for("/v1/usage").as_deref(), Some("Bearer sk-test-key"));
}

#[tokio::test]
async fn anthropic_base_without_v1_hits_v1_usage_and_reads_quota() {
    let srv = MockServer::start().await;
    srv.route(
        "/v1/usage",
        Route::json(serde_json::json!({
            "balance": 20.405925, "quota": { "remaining": 20.405925 }, "remaining": 20.405925
        })),
    );
    let tmp = TempDir::new();
    let b = fetch_provider_balance(store(&tmp), &provider(&srv.origin)).await.unwrap();
    assert_eq!(b.remaining, Some(20.405925));
    assert_eq!(b.unit, "USD");
}

#[tokio::test]
async fn skips_html_200_spa_fallback_and_nonzero_code_envelope() {
    let srv = MockServer::start().await;
    srv.route("/v1/usage", Route::html());
    srv.route("/v1/user/balance", Route::json(serde_json::json!({ "code": 401, "remaining": 999 })));
    srv.route("/user/balance", Route::json(serde_json::json!({ "remaining": "3.5", "unit": "CNY" })));
    let tmp = TempDir::new();
    let b = fetch_provider_balance(store(&tmp), &provider(&format!("{}/v1", srv.origin))).await.unwrap();
    assert_eq!(b.remaining, Some(3.5));
    assert_eq!(b.unit, "CNY");
    assert_eq!(b.source_path, "/user/balance");
}

#[tokio::test]
async fn deepseek_balance_infos_parses_string_amounts_and_currency() {
    let srv = MockServer::start().await;
    srv.route(
        "/user/balance",
        Route::json(serde_json::json!({
            "is_available": true,
            "balance_infos": [{
                "currency": "CNY", "total_balance": "110.00", "granted_balance": "10.00", "topped_up_balance": "100.00"
            }]
        })),
    );
    let tmp = TempDir::new();
    let b = fetch_provider_balance(store(&tmp), &provider(&format!("{}/v1", srv.origin))).await.unwrap();
    assert_eq!(b.remaining, Some(110.0));
    assert_eq!(b.unit, "CNY");
    let note = b.note.unwrap();
    assert!(note.contains("¥10.00") && note.contains("¥100.00"), "note={note}");
}

#[tokio::test]
async fn moonshot_and_siliconflow_protocols() {
    let moon = MockServer::start().await;
    moon.route(
        "/v1/users/me/balance",
        Route::json(serde_json::json!({
            "code": 0, "status": true,
            "data": { "available_balance": 49.99, "voucher_balance": 50, "cash_balance": -0.01 }
        })),
    );
    let tmp = TempDir::new();
    let b = fetch_provider_balance(store(&tmp), &provider(&format!("{}/v1", moon.origin))).await.unwrap();
    assert_eq!(b.remaining, Some(49.99));
    assert_eq!(b.unit, "CNY");
    let note = b.note.unwrap();
    assert!(note.contains("¥50.00") && note.contains("-¥0.01"), "note={note}");

    let sf = MockServer::start().await;
    sf.route(
        "/v1/user/info",
        Route::json(serde_json::json!({
            "code": 0, "status": true, "message": "ok",
            "data": { "name": "u", "balance": "12.345", "totalBalance": "12.345", "status": "normal" }
        })),
    );
    let b2 = fetch_provider_balance(store(&tmp), &provider(&format!("{}/v1", sf.origin))).await.unwrap();
    assert_eq!(b2.remaining, Some(12.345));
    assert_eq!(b2.unit, "CNY");
}

#[tokio::test]
async fn openrouter_key_and_unlimited_limit() {
    let srv = MockServer::start().await;
    srv.route(
        "/api/v1/key",
        Route::json(
            serde_json::json!({ "data": { "label": "k", "limit": 50.0, "limit_remaining": 12.5, "usage": 37.5 } }),
        ),
    );
    let tmp = TempDir::new();
    let b = fetch_provider_balance(store(&tmp), &provider(&format!("{}/api/v1", srv.origin))).await.unwrap();
    assert_eq!(b.remaining, Some(12.5));
    assert_eq!(b.total, Some(50.0));
    assert_eq!(b.used, Some(37.5));
    assert_eq!(b.source_path, "/api/v1/key");

    let unlimited = MockServer::start().await;
    unlimited.route(
        "/api/v1/key",
        Route::json(serde_json::json!({ "data": { "limit": null, "limit_remaining": null, "usage": 2.5 } })),
    );
    let b2 = fetch_provider_balance(store(&tmp), &provider(&format!("{}/api/v1", unlimited.origin))).await.unwrap();
    assert_eq!(b2.remaining, None);
    assert_eq!(b2.used, Some(2.5));
}

#[tokio::test]
async fn billing_pair_computes_remaining_and_handles_unlimited_placeholder() {
    let srv = MockServer::start().await;
    srv.route(
        "/v1/dashboard/billing/subscription",
        Route::json(serde_json::json!({ "object": "billing_subscription", "hard_limit_usd": 50.0 })),
    );
    srv.route(
        "/v1/dashboard/billing/usage",
        Route::json(serde_json::json!({ "object": "list", "total_usage": 1250.0 })),
    );
    let tmp = TempDir::new();
    let b = fetch_provider_balance(store(&tmp), &provider(&format!("{}/v1", srv.origin))).await.unwrap();
    assert_eq!(b.remaining, Some(37.5));
    assert_eq!(b.total, Some(50.0));
    assert_eq!(b.used, Some(12.5));
    assert_eq!(b.unit, "USD");

    let placeholder = MockServer::start().await;
    placeholder.route(
        "/v1/dashboard/billing/subscription",
        Route::json(serde_json::json!({ "object": "billing_subscription", "hard_limit_usd": 100000000.0 })),
    );
    placeholder.route(
        "/v1/dashboard/billing/usage",
        Route::json(serde_json::json!({ "object": "list", "total_usage": 0.34 })),
    );
    let b2 = fetch_provider_balance(store(&tmp), &provider(&format!("{}/v1", placeholder.origin))).await.unwrap();
    assert_eq!(b2.remaining, None);
    assert_eq!(b2.total, None);
    assert!((b2.used.unwrap() - 0.0034).abs() < 1e-12);
    assert!(b2.note.is_some());
}

#[tokio::test]
async fn rate_limit_remaining_alone_is_not_mistaken_for_balance() {
    let srv = MockServer::start().await;
    srv.route("/v1/usage", Route::json(serde_json::json!({ "limit": 100, "remaining": 50 })));
    srv.route("/v1/user/balance", Route::json(serde_json::json!({ "remaining": 8.25, "unit": "USD" })));
    let tmp = TempDir::new();
    let b = fetch_provider_balance(store(&tmp), &provider(&format!("{}/v1", srv.origin))).await.unwrap();
    assert_eq!(b.remaining, Some(8.25));
}

#[tokio::test]
async fn custom_authorization_header_is_not_duplicated() {
    let srv = MockServer::start().await;
    srv.route("/v1/usage", Route::json(serde_json::json!({ "balance": 1.5, "unit": "USD" })));
    let tmp = TempDir::new();
    let mut p = provider(&srv.origin);
    p.headers.insert("Authorization".into(), "Bearer custom-access-token".into());
    let b = fetch_provider_balance(store(&tmp), &p).await.unwrap();
    assert_eq!(b.remaining, Some(1.5));
    assert_eq!(srv.auth_for("/v1/usage").as_deref(), Some("Bearer custom-access-token"));
}

#[tokio::test]
async fn all_404_reports_unsupported_and_dead_port_fails_fast() {
    let srv = MockServer::start().await;
    let tmp = TempDir::new();
    let err = fetch_provider_balance(store(&tmp), &provider(&format!("{}/v1", srv.origin))).await.unwrap_err();
    assert!(err.contains("/usage"), "err={err}");
    let count = srv.requested_paths().len();
    assert!(count <= 16, "候选数量应有限，实际 {count}");

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let dead = format!("http://127.0.0.1:{port}/v1");
    let err2 = fetch_provider_balance(store(&tmp), &provider(&dead)).await.unwrap_err();
    assert!(!err2.is_empty());
}

#[tokio::test]
async fn unauthorized_endpoints_give_access_token_hint() {
    let srv = MockServer::start().await;
    let tmp = TempDir::new();
    for path in ["/v1/usage", "/user/balance", "/v1/user/balance", "/v1/users/me/balance", "/v1/user/info"] {
        srv.route(path, Route::status(401, r#"{"error":{"message":"invalid token"}}"#));
    }
    let err = fetch_provider_balance(store(&tmp), &provider(&srv.origin)).await.unwrap_err();
    assert!(err.contains("401") && err.contains("Access Token"), "err={err}");
}

#[tokio::test]
async fn cached_hint_refreshes_with_single_request_instead_of_reprobing() {
    use djg_plugins::balance::fetch_provider_balance_with_hint;

    let srv = MockServer::start().await;
    // 让前面的候选都 404，命中较靠后的 OpenRouter /v1/key
    srv.route(
        "/v1/key",
        Route::json(serde_json::json!({ "data": { "limit": 10.0, "limit_remaining": 5.5, "usage": 4.5 } })),
    );
    let tmp = TempDir::new();
    let store = store(&tmp);
    let p = provider(&format!("{}/v1", srv.origin));

    let first = fetch_provider_balance(store.clone(), &p).await.unwrap();
    assert_eq!(first.remaining, Some(5.5));
    let after_first = srv.state.lock().unwrap().requests.len();
    assert!(after_first > 3, "首次应探测多个候选，实际 {after_first}");

    // 后续用 hint 刷新：只打已验证的那一个接口
    let second = fetch_provider_balance_with_hint(store, &p, first.source_hint.as_ref()).await.unwrap();
    assert_eq!(second.remaining, Some(5.5));
    assert_eq!(second.source_hint, first.source_hint);
    let total = srv.state.lock().unwrap().requests.len();
    assert_eq!(total - after_first, 1, "缓存命中接口后每次刷新应只发 1 个请求");
}

#[tokio::test]
async fn http_429_stops_probing_immediately_and_flags_rate_limit() {
    use djg_plugins::balance::fetch_provider_balance_with_hint;

    let srv = MockServer::start().await;
    srv.route("/v1/usage", Route::status(429, r#"{"error":{"message":"Too many requests"}}"#));
    // 后面的接口本来能成功；若限流后继续打就会多消耗请求并误导结果
    srv.route("/v1/user/balance", Route::json(serde_json::json!({ "balance": 99 })));
    let tmp = TempDir::new();
    let store = store(&tmp);
    let p = provider(&format!("{}/v1", srv.origin));

    let err = fetch_provider_balance_with_hint(store.clone(), &p, None).await.unwrap_err();
    assert!(err.rate_limited, "err={err:?}");
    assert_eq!(srv.state.lock().unwrap().requests.len(), 1, "遇到 429 必须立即停止，不能继续打其他候选");

    // 带缓存 hint 时若命中接口返回 429，同样只发 1 个请求、不做全量回退
    let hint = djg_plugins::balance::fetch_provider_balance_with_hint(
        store.clone(),
        &provider(&format!("{}/v1", srv.origin)),
        None,
    )
    .await;
    assert!(hint.is_err());
    // 构造一个指向 /v1/user/balance 的缓存：先让它 200 拿到 hint，再改成 429
    let srv2 = MockServer::start().await;
    srv2.route("/v1/user/balance", Route::json(serde_json::json!({ "balance": 8.0, "unit": "USD" })));
    let ok =
        fetch_provider_balance_with_hint(store.clone(), &provider(&format!("{}/v1", srv2.origin)), None).await.unwrap();
    srv2.route("/v1/user/balance", Route::status(429, r#"{"error":{"message":"Too many requests"}}"#));
    let before = srv2.state.lock().unwrap().requests.len();
    let err2 =
        fetch_provider_balance_with_hint(store, &provider(&format!("{}/v1", srv2.origin)), ok.source_hint.as_ref())
            .await
            .unwrap_err();
    assert!(err2.rate_limited);
    assert_eq!(srv2.state.lock().unwrap().requests.len() - before, 1, "hint 接口 429 时不能回退全量探测");
}

#[test]
fn adaptive_refresh_intervals_and_backoffs() {
    use djg_plugins::balance::{
        IDLE_REFRESH_SECS, MIN_ACTIVE_REFRESH_SECS, RequestActivity, activity_interval_secs, next_refresh_due_ms,
        rate_limit_backoff_ms,
    };
    assert_eq!(IDLE_REFRESH_SECS, 6 * 3600);
    assert_eq!(MIN_ACTIVE_REFRESH_SECS, 600);
    assert_eq!(activity_interval_secs(RequestActivity { last_10m: 0, last_1h: 0 }), 6 * 3600);
    assert_eq!(activity_interval_secs(RequestActivity { last_10m: 0, last_1h: 3 }), 2 * 3600);
    assert_eq!(activity_interval_secs(RequestActivity { last_10m: 1, last_1h: 3 }), 30 * 60);
    assert_eq!(activity_interval_secs(RequestActivity { last_10m: 10, last_1h: 20 }), 20 * 60);
    assert_eq!(activity_interval_secs(RequestActivity { last_10m: 1000, last_1h: 5000 }), 10 * 60);

    let h = 3600 * 1000;
    let now = 10 * h;
    // 空闲：下次刷新 = 上次完成 + 6 小时
    assert_eq!(next_refresh_due_ms(now, RequestActivity::default(), 0, None, 0), now + 6 * h);
    // 业务突然高频：上次刷完已 30 分钟 → 按 10 分钟档位算早已到期
    let due_active =
        next_refresh_due_ms(now - 30 * 60 * 1000, RequestActivity { last_10m: 100, last_1h: 500 }, 0, None, 0);
    assert!(due_active < now);
    // 连续普通失败退避：failures=1 至少 30 分钟
    let due_fail = next_refresh_due_ms(now, RequestActivity { last_10m: 100, last_1h: 500 }, 1, None, 0);
    assert_eq!(due_fail, now + 30 * 60 * 1000);
    // 限流退避优先于业务频率：未来退避点之前一律不刷
    let rl_until = now + 2 * h;
    assert_eq!(
        next_refresh_due_ms(now, RequestActivity { last_10m: 1000, last_1h: 5000 }, 0, Some(rl_until), 0),
        rl_until
    );

    assert_eq!(rate_limit_backoff_ms(1, None), 30 * 60 * 1000);
    assert_eq!(rate_limit_backoff_ms(2, None), 60 * 60 * 1000);
    assert!(rate_limit_backoff_ms(1, Some(3600)) >= 3600 * 1000);
    assert!(rate_limit_backoff_ms(10, None) <= 6 * h);
}
