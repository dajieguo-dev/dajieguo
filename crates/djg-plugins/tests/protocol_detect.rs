use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use djg_core::ProviderConfig;
use djg_plugins::config::{PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES};
use djg_plugins::protocol_detect::{ProtocolDetection, detect_provider_protocols};
use djg_plugins::{AppPaths, ConfigStore};
use indexmap::IndexMap;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("djg-protodetect-{}", djg_core::new_id()));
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
struct Reply {
    status: u16,
    content_type: &'static str,
    body: String,
}

impl Reply {
    fn json(status: u16, v: Value) -> Self {
        Self { status, content_type: "application/json", body: v.to_string() }
    }
}

#[derive(Default)]
struct MockState {
    routes: HashMap<String, Reply>,
    requests: Vec<(String, HashMap<String, String>, Value)>,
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

    fn route(&self, path: &str, status: u16, v: Value) {
        self.state.lock().unwrap().routes.insert(path.to_string(), Reply::json(status, v));
    }

    fn openai_error(&self, path: &str, status: u16, code: &str, msg: &str) {
        self.route(path, status, json!({ "error": { "message": msg, "type": "invalid_request_error", "code": code } }));
    }

    fn anthropic_error(&self, path: &str, status: u16, etype: &str, msg: &str) {
        self.route(path, status, json!({ "type": "error", "error": { "type": etype, "message": msg } }));
    }

    fn requested(&self, path: &str) -> Vec<(HashMap<String, String>, Value)> {
        self.state
            .lock()
            .unwrap()
            .requests
            .iter()
            .filter(|(p, _, _)| p == path)
            .map(|(_, h, b)| (h.clone(), b.clone()))
            .collect()
    }

    fn protocols(&self, det: &ProtocolDetection) -> Vec<String> {
        det.protocol_ids()
    }

    fn store(&self) -> (TempDir, Arc<ConfigStore>) {
        let tmp = TempDir::new();
        let paths = AppPaths::at(tmp.0.clone());
        paths.ensure().unwrap();
        (tmp, ConfigStore::open(paths))
    }
}

async fn serve_one(mut stream: TcpStream, state: Arc<Mutex<MockState>>) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 64 * 1024 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let path = head.split_whitespace().nth(1).unwrap_or("/").split('?').next().unwrap_or("/").to_string();
    let mut headers = HashMap::new();
    let mut content_len = 0usize;
    for line in head.split("\r\n").skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.to_ascii_lowercase();
            if kl == "content-length" {
                content_len = v.trim().parse().unwrap_or(0);
            }
            headers.insert(kl, v.trim().to_string());
        }
    }
    while buf.len() < header_end + content_len {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body_val: Value =
        serde_json::from_slice(&buf[header_end..buf.len().min(header_end + content_len)]).unwrap_or(Value::Null);
    let reply = {
        let mut st = state.lock().unwrap();
        st.requests.push((path.clone(), headers, body_val));
        st.routes.get(&path).cloned()
    };
    let r = reply.unwrap_or_else(|| {
        Reply::json(
            404,
            json!({ "error": { "message": format!("Invalid URL (POST {path})"), "type": "invalid_request_error" } }),
        )
    });
    let body = r.body.as_bytes();
    let resp = format!(
        "HTTP/1.1 {} Status\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        r.status,
        r.content_type,
        body.len()
    );
    stream.write_all(resp.as_bytes()).await?;
    stream.write_all(body).await?;
    stream.shutdown().await
}

fn provider(base_url: &str) -> ProviderConfig {
    ProviderConfig {
        id: "relay".into(),
        name: "检测目标".into(),
        protocol: PROTOCOL_OPENAI_CHAT.into(),
        base_url: base_url.to_string(),
        api_key: Some("sk-probe-key".into()),
        api_key_env: None,
        headers: IndexMap::new(),
        model_headers: IndexMap::new(),
        keys: Vec::new(),
        models: Vec::new(),
        quirks: Default::default(),
        local: false,
    }
}

#[tokio::test]
async fn multi_protocol_station_prefers_anthropic_and_sends_zero_prompt_probes() {
    let srv = MockServer::start().await;
    srv.anthropic_error("/v1/messages", 400, "invalid_request_error", "model: Input should be a valid string");
    srv.openai_error("/v1/chat/completions", 400, "", "field model must be a string");
    srv.openai_error("/v1/responses", 400, "", "field model must be a string");
    // Gemini 分组显式未开放 → 不支持
    srv.route(
        "/v1beta/models/dajieguo-protocol-probe-nonexistent:generateContent",
        403,
        json!({ "error": { "code": 403, "message": "该分组未开放 Gemini 接口", "status": "PERMISSION_DENIED" } }),
    );

    let (_tmp, store) = srv.store();
    let det = detect_provider_protocols(store, &provider(&srv.origin)).await.unwrap();
    assert_eq!(srv.protocols(&det), vec![PROTOCOL_ANTHROPIC, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES]);
    let pref = det.preferred("openai-chat").unwrap();
    assert_eq!(pref.protocol, PROTOCOL_ANTHROPIC);
    assert_eq!(pref.base_url, srv.origin);

    // 校验探针体绝不含提示词内容，鉴权头齐全
    let msg_reqs = srv.requested("/v1/messages");
    assert_eq!(msg_reqs.len(), 1);
    assert_eq!(msg_reqs[0].1, json!({ "model": 123 }));
    assert_eq!(msg_reqs[0].0.get("x-api-key").map(String::as_str), Some("sk-probe-key"));
    assert_eq!(msg_reqs[0].0.get("anthropic-version").map(String::as_str), Some("2023-06-01"));
    assert!(msg_reqs[0].0.contains_key("authorization"));
    let gem_reqs = srv.requested("/v1beta/models/dajieguo-protocol-probe-nonexistent:generateContent");
    assert_eq!(gem_reqs[0].1, json!({}));
    assert_eq!(gem_reqs[0].0.get("x-goog-api-key").map(String::as_str), Some("sk-probe-key"));
}

#[tokio::test]
async fn official_openai_only_and_current_protocol_kept_without_anthropic() {
    let srv = MockServer::start().await;
    srv.openai_error("/v1/chat/completions", 400, "invalid_type", "Invalid type for 'model': expected string");
    srv.openai_error("/v1/responses", 400, "invalid_type", "Invalid type for 'model': expected string");
    srv.openai_error("/v1/messages", 404, "", "Invalid URL (POST /v1/messages)");

    let (_tmp, store) = srv.store();
    let det = detect_provider_protocols(store, &provider(&format!("{}/v1", srv.origin))).await.unwrap();
    assert!(!det.protocol_ids().contains(&PROTOCOL_ANTHROPIC.to_string()));
    assert!(det.protocol_ids().contains(&PROTOCOL_OPENAI_CHAT.to_string()));
    assert!(det.protocol_ids().contains(&PROTOCOL_OPENAI_RESPONSES.to_string()));
    assert_eq!(det.preferred("openai-responses").map(|s| s.protocol.as_str()), Some(PROTOCOL_OPENAI_RESPONSES));
    assert_eq!(det.preferred("gemini").map(|s| s.protocol.as_str()), Some(PROTOCOL_OPENAI_CHAT));
}

#[tokio::test]
async fn openai_base_without_v1_normalizes_stored_base_to_working_v1_root() {
    let srv = MockServer::start().await;
    srv.openai_error("/v1/chat/completions", 400, "", "model must be a string");

    let (_tmp, store) = srv.store();
    let det = detect_provider_protocols(store, &provider(&srv.origin)).await.unwrap();
    let chat = det.supported.iter().find(|s| s.protocol == PROTOCOL_OPENAI_CHAT).unwrap();
    assert_eq!(chat.base_url, format!("{}/v1", srv.origin));
    assert_eq!(det.preferred("openai-chat").map(|s| s.base_url.as_str()), Some(chat.base_url.as_str()));
    // Anthropic 在无 /v1 根地址下没有支持（/v1/messages 404）
    assert!(!det.protocol_ids().contains(&PROTOCOL_ANTHROPIC.to_string()));
}

#[tokio::test]
async fn gemini_model_level_404_means_route_exists_and_401_reports_auth_error() {
    let srv = MockServer::start().await;
    srv.route(
        "/v1beta/models/dajieguo-protocol-probe-nonexistent:generateContent",
        404,
        json!({ "error": { "code": 404, "message": "Model dajieguo-protocol-probe-nonexistent is not configured for any group", "status": "NOT_FOUND" } }),
    );
    let (_tmp, store) = srv.store();
    let det = detect_provider_protocols(store.clone(), &provider(&srv.origin)).await.unwrap();
    assert_eq!(det.protocol_ids(), vec![PROTOCOL_GEMINI.to_string()]);
    assert_eq!(det.supported[0].base_url, format!("{}/v1beta", srv.origin));

    // 401 全部鉴权失败 → 返回明确错误
    let auth_srv = MockServer::start().await;
    for p in ["/v1/messages", "/v1/chat/completions", "/v1/responses"] {
        auth_srv.openai_error(p, 401, "", "Invalid token provided");
    }
    let err = detect_provider_protocols(store.clone(), &provider(&auth_srv.origin)).await.unwrap_err();
    assert!(err.contains("401"), "err={err}");

    // 远端无密钥直接报错
    let mut p = provider("https://relay-no-key.invalid/v1");
    p.api_key = None;
    assert!(detect_provider_protocols(store, &p).await.is_err());
}

#[tokio::test]
async fn global_pre_route_400_validator_is_filtered_out_by_control_path() {
    let srv = MockServer::start().await;
    // 全局解析器：所有 POST（含乱写路径）都回一模一样的 400 model 类型错误
    srv.openai_error("/v1/messages", 400, "bad_type", "field model must be a string");
    srv.openai_error("/v1/chat/completions", 400, "bad_type", "field model must be a string");
    srv.openai_error("/v1/responses", 400, "bad_type", "field model must be a string");
    // 用自定义兜底拦截乱写路径：把乱写路径也配成同样的 400
    for root in ["/v1", "/v1beta"] {
        srv.openai_error(&format!("{root}/dajieguo-no-such-endpoint"), 400, "bad_type", "field model must be a string");
    }
    let (_tmp, store) = srv.store();
    let det = detect_provider_protocols(store, &provider(&srv.origin)).await.unwrap();
    assert!(det.supported.is_empty(), "全局 400 不应误判所有协议支持：{:?}", det.supported);
}

#[tokio::test]
async fn unreachable_host_fails_fast_with_transport_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let (_tmp, store) = {
        let tmp = TempDir::new();
        let paths = AppPaths::at(tmp.0.clone());
        paths.ensure().unwrap();
        (tmp, ConfigStore::open(paths))
    };
    let err = detect_provider_protocols(store, &provider(&format!("http://127.0.0.1:{port}/v1"))).await.unwrap_err();
    assert!(!err.is_empty());
}
