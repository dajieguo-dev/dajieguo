//! 本地模型 API 网关端到端集成测试：
//! 覆盖四种协议的流式/非流式透传与跨协议转换、目录接口、鉴权与 CORS/代理头安全边界、
//! 密钥范围与别名、多 Key 与路由组故障转移、账本记账与预算拦截、隐私脱敏与流式还原。

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::Bytes;
use djg_core::billing::RequestPurpose;
use djg_core::routing_group::{GroupMember, RouteStrategy, RoutingGroup};
use djg_core::{ModelInfo, RedactAction};
use djg_plugins::AppPaths;
use djg_plugins::billing::{Budget, BudgetMode, BudgetPeriod, BudgetScope, Filter};
use djg_plugins::config::{
    PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES, ProviderEntry,
};
use djg_plugins::gateway::{
    GatewayAuditEvent, GatewayAuditEventKind, GatewayProtocol, GatewayRunState, GatewayUsageQuery, PlannedListener,
    create_key, create_key_with_expiry, delete_key, set_key_enabled,
};
use http::{HeaderMap, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

struct TempHome {
    dir: std::path::PathBuf,
}

impl TempHome {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-gw-test-{tag}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn paths(&self) -> AppPaths {
        AppPaths::at(self.dir.clone())
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Clone, Debug)]
struct RecordedUpstreamReq {
    path: String,
    _query: Option<String>,
    headers: HeaderMap,
    body: String,
}

#[derive(Clone)]
struct MockReply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
}

impl MockReply {
    fn json(status: u16, v: Value) -> Self {
        Self { status, content_type: "application/json", body: serde_json::to_vec(&v).unwrap() }
    }

    fn sse(body: impl Into<String>) -> Self {
        Self { status: 200, content_type: "text/event-stream", body: body.into().into_bytes() }
    }
}

struct MockUpstream {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedUpstreamReq>>>,
    queue: Arc<Mutex<VecDeque<MockReply>>>,
    cancel: CancellationToken,
}

impl MockUpstream {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let cancel = CancellationToken::new();

        let reqs_bg = requests.clone();
        let q_bg = queue.clone();
        let cancel_bg = cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_bg.cancelled() => break,
                    Ok((stream, _)) = listener.accept() => {
                        let reqs = reqs_bg.clone();
                        let q = q_bg.clone();
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req: Request<Incoming>| {
                                let reqs = reqs.clone();
                                let q = q.clone();
                                async move {
                                    let path = req.uri().path().to_string();
                                    let _query = req.uri().query().map(str::to_string);
                                    let headers = req.headers().clone();
                                    let bytes = req.into_body().collect().await.unwrap().to_bytes();
                                    let body = String::from_utf8_lossy(&bytes).into_owned();
                                    reqs.lock().push(RecordedUpstreamReq { path, _query, headers, body });

                                    let reply = q.lock().pop_front().unwrap_or_else(|| {
                                        MockReply::json(500, json!({"error":{"message":"no mock reply queued"}}))
                                    });
                                    let resp = Response::builder()
                                        .status(reply.status)
                                        .header(header::CONTENT_TYPE, reply.content_type)
                                        .body(Full::new(Bytes::from(reply.body)))
                                        .unwrap();
                                    Ok::<_, std::convert::Infallible>(resp)
                                }
                            });
                            let _ = auto::Builder::new(TokioExecutor::new()).serve_connection(io, svc).await;
                        });
                    }
                }
            }
        });
        Self { addr, requests, queue, cancel }
    }

    fn base_v1(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn base_root(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn push(&self, reply: MockReply) {
        self.queue.lock().push_back(reply);
    }

    fn take_requests(&self) -> Vec<RecordedUpstreamReq> {
        std::mem::take(&mut *self.requests.lock())
    }
}

impl Drop for MockUpstream {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

async fn boot_gateway(
    home: &TempHome,
    configure: impl FnOnce(&djg_plugins::ConfigStore),
    require_auth_override: Option<bool>,
) -> (djg_plugins::App, SocketAddr, CancellationToken, tokio::task::JoinHandle<()>) {
    let rt = tokio::runtime::Handle::current();
    let app = djg_plugins::boot_at(home.paths(), rt);
    configure(&app.config);
    let cancel = CancellationToken::new();
    let (addr, task) = app.gateway.bind_and_serve("127.0.0.1:0", require_auth_override, cancel.clone()).await.unwrap();
    (app, addr, cancel, task)
}

fn client() -> reqwest::Client {
    djg_plugins::ensure_tls_provider();
    reqwest::Client::builder().no_proxy().build().unwrap()
}

#[tokio::test]
async fn 四协议透传与跨协议转换_流式与非流式_以及目录接口() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("protocols");
    let up_v1 = upstream.base_v1();
    let up_root = upstream.base_root();

    let (_app, gw_addr, cancel, task) = boot_gateway(
        &home,
        |cfg| {
            cfg.credentials().set("oa", "sk-oa-upstream").unwrap();
            cfg.credentials().set("ant", "sk-ant-upstream").unwrap();
            cfg.credentials().set("resp", "sk-resp-upstream").unwrap();
            cfg.credentials().set("gem", "sk-gem-upstream").unwrap();
            cfg.update(|c| {
                c.gateway.expose_bare_models = true;
                c.providers.insert(
                    "oa".into(),
                    ProviderEntry {
                        name: Some("OpenAI Mock".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![{
                            let mut m = ModelInfo::new("gpt-mock");
                            m.context_window = Some(128_000);
                            m.reasoning = true;
                            m
                        }],
                        ..Default::default()
                    },
                );
                c.providers.insert(
                    "ant".into(),
                    ProviderEntry {
                        name: Some("Anthropic Mock".into()),
                        protocol: Some(PROTOCOL_ANTHROPIC.into()),
                        base_url: Some(up_root.clone()),
                        models: vec![{
                            let mut m = ModelInfo::new("claude-mock");
                            m.context_window = Some(200_000);
                            m.reasoning = true;
                            m
                        }],
                        ..Default::default()
                    },
                );
                c.providers.insert(
                    "resp".into(),
                    ProviderEntry {
                        name: Some("Responses Mock".into()),
                        protocol: Some(PROTOCOL_OPENAI_RESPONSES.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("codex-mock")],
                        ..Default::default()
                    },
                );
                c.providers.insert(
                    "gem".into(),
                    ProviderEntry {
                        name: Some("Gemini Mock".into()),
                        protocol: Some(PROTOCOL_GEMINI.into()),
                        base_url: Some(format!("{up_root}/v1beta")),
                        models: vec![ModelInfo::new("gemini-mock")],
                        ..Default::default()
                    },
                );
                c.routing_groups.push(RoutingGroup {
                    id: "daily".into(),
                    name: "Daily Group".into(),
                    strategy: RouteStrategy::Ordered,
                    enabled: true,
                    members: vec![GroupMember::new("oa/gpt-mock"), GroupMember::new("ant/claude-mock")],
                    ..Default::default()
                });
            })
            .unwrap();
        },
        None,
    )
    .await;

    let http = client();
    let gw = format!("http://{gw_addr}");

    // 1) 目录接口：/v1/models, /v1/models/{id}, /v1beta/models, /api/version, /api/tags, /api/show
    let models: Value = http.get(format!("{gw}/v1/models")).send().await.unwrap().json().await.unwrap();
    let ids: Vec<&str> = models["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"oa/gpt-mock"));
    assert!(ids.contains(&"ant/claude-mock"));
    assert!(ids.contains(&"group/daily"));
    assert!(ids.contains(&"gpt-mock"), "expose_bare_models should include bare IDs");

    let single: Value = http.get(format!("{gw}/v1/models/oa%2Fgpt-mock")).send().await.unwrap().json().await.unwrap();
    assert_eq!(single["id"], "oa/gpt-mock");
    assert_eq!(single["native_endpoints"], json!(["/v1/chat/completions"]));

    let gmodels: Value = http.get(format!("{gw}/v1beta/models")).send().await.unwrap().json().await.unwrap();
    assert!(gmodels["models"].as_array().unwrap().iter().any(|m| m["name"] == "models/gem/gemini-mock"));

    let otags: Value = http.get(format!("{gw}/api/tags")).send().await.unwrap().json().await.unwrap();
    assert!(otags["models"].as_array().unwrap().iter().any(|m| m["model"] == "oa/gpt-mock"));
    let oshow: Value = http
        .post(format!("{gw}/api/show"))
        .json(&json!({"name": "oa/gpt-mock"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(oshow["model_info"]["general.context_length"], 128_000);
    let over: Value = http.get(format!("{gw}/api/version")).send().await.unwrap().json().await.unwrap();
    assert!(over["version"].as_str().is_some());

    // 2) OpenAI Chat 非流式透传
    upstream.push(MockReply::json(
        200,
        json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "model": "gpt-mock",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi-oa"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 5, "total_tokens": 16}
        }),
    ));
    let r: Value = http
        .post(format!("{gw}/v1/chat/completions"))
        .bearer_auth("caller-placeholder")
        .json(&json!({"model": "oa/gpt-mock", "messages": [{"role": "user", "content": "hello"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r["choices"][0]["message"]["content"], "hi-oa");
    let rec = upstream.take_requests();
    assert_eq!(rec.len(), 1);
    assert_eq!(rec[0].headers.get(header::AUTHORIZATION).unwrap(), "Bearer sk-oa-upstream");
    let sent: Value = serde_json::from_str(&rec[0].body).unwrap();
    assert_eq!(sent["model"], "gpt-mock");

    // 3) OpenAI Chat → Anthropic 跨协议转换（流式 + 思考 + 工具调用 + 用量）
    upstream.push(MockReply::sse(concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":20,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"think...\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"done!\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_1\",\"name\":\"get_time\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"tz\\\":\\\"UTC\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":12}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )));
    let sse_text = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({
            "model": "ant/claude-mock",
            "stream": true,
            "messages": [{"role": "user", "content": "what time"}],
            "tools": [{"type": "function", "function": {"name": "get_time", "parameters": {"type": "object"}}}]
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sse_text.contains("\"reasoning_content\":\"think...\""), "got: {sse_text}");
    assert!(sse_text.contains("\"content\":\"done!\""), "got: {sse_text}");
    assert!(sse_text.contains("\"name\":\"get_time\""), "got: {sse_text}");
    assert!(sse_text.contains("data: [DONE]"), "got: {sse_text}");
    let rec = upstream.take_requests();
    assert_eq!(rec[0].path, "/v1/messages");
    assert_eq!(rec[0].headers.get("x-api-key").unwrap(), "sk-ant-upstream");

    // 4) Anthropic Messages 透传（剔除 oauth-* beta）+ count_tokens
    upstream.push(MockReply::json(
        200,
        json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-mock",
            "content": [{"type": "text", "text": "hello-ant"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 10, "output_tokens": 3}
        }),
    ));
    let ant_r: Value = http
        .post(format!("{gw}/v1/messages"))
        .header("x-api-key", "caller-secret")
        .header("anthropic-beta", "oauth-2025-04-20,prompt-caching-2024-07-31")
        .json(&json!({"model": "ant/claude-mock", "max_tokens": 64, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ant_r["content"][0]["text"], "hello-ant");
    let rec = upstream.take_requests();
    assert_eq!(rec[0].headers.get("x-api-key").unwrap(), "sk-ant-upstream");
    assert_eq!(rec[0].headers.get("anthropic-beta").unwrap(), "prompt-caching-2024-07-31");

    let cnt: Value = http
        .post(format!("{gw}/v1/messages/count_tokens"))
        .json(&json!({"model": "ant/claude-mock", "messages": [{"role": "user", "content": "hello world"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cnt["input_tokens"].as_u64().unwrap() > 0);

    // 5) Anthropic Messages → OpenAI Chat 跨协议转换（流式 + 非流式）
    upstream.push(MockReply::sse(concat!(
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"via-oa\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":4}}\n\n",
        "data: [DONE]\n\n",
    )));
    let ant_sse = http
        .post(format!("{gw}/v1/messages"))
        .json(&json!({"model": "oa/gpt-mock", "max_tokens": 64, "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(ant_sse.contains("event: message_start"), "got: {ant_sse}");
    assert!(ant_sse.contains("\"text\":\"via-oa\""), "got: {ant_sse}");
    assert!(ant_sse.contains("event: message_stop"), "got: {ant_sse}");
    upstream.take_requests();

    // 6) OpenAI Responses 透传 + 跨协议 → OpenAI Chat
    upstream.push(MockReply::json(
        200,
        json!({"id": "resp_1", "object": "response", "status": "completed", "model": "codex-mock",
               "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "resp-ok"}]}],
               "usage": {"input_tokens": 6, "output_tokens": 2}}),
    ));
    let rr: Value = http
        .post(format!("{gw}/v1/responses"))
        .json(&json!({"model": "resp/codex-mock", "input": "ping"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rr["output"][0]["content"][0]["text"], "resp-ok");
    assert_eq!(upstream.take_requests()[0].path, "/v1/responses");

    upstream.push(MockReply::sse(concat!(
        "data: {\"id\":\"c2\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"xresp\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c2\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
    )));
    let xr: Value = http
        .post(format!("{gw}/v1/responses"))
        .json(&json!({"model": "oa/gpt-mock", "input": "ping"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(xr["object"], "response");
    assert_eq!(xr["output"][0]["content"][0]["text"], "xresp");
    upstream.take_requests();

    // 7) Gemini 透传 + 跨协议（含 snake_case 字段归一化）+ countTokens
    upstream.push(MockReply::json(
        200,
        json!({"candidates":[{"index":0,"content":{"role":"model","parts":[{"text":"gem-ok"}]},"finishReason":"STOP"}],
               "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":3,"totalTokenCount":8}}),
    ));
    let gr: Value = http
        .post(format!("{gw}/v1beta/models/gem%2Fgemini-mock:generateContent"))
        .header("x-goog-api-key", "caller-gem")
        .json(&json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(gr["candidates"][0]["content"]["parts"][0]["text"], "gem-ok");
    let rec = upstream.take_requests();
    assert_eq!(rec[0].path, "/v1beta/models/gemini-mock:generateContent");
    assert_eq!(rec[0].headers.get("x-goog-api-key").unwrap(), "sk-gem-upstream");

    upstream.push(MockReply::sse(concat!(
        "data: {\"id\":\"c3\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"xgem\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c3\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":3}}\n\n",
        "data: [DONE]\n\n",
    )));
    let gx_sse = http
        .post(format!("{gw}/v1beta/models/oa%2Fgpt-mock:streamGenerateContent?alt=sse"))
        .json(&json!({
            "system_instruction": {"parts": [{"text": "be brief"}]},
            "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
            "generation_config": {"max_output_tokens": 32}
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(gx_sse.contains("\"text\":\"xgem\""), "got: {gx_sse}");
    upstream.take_requests();

    let gcnt: Value = http
        .post(format!("{gw}/v1beta/models/oa%2Fgpt-mock:countTokens"))
        .json(&json!({"contents":[{"role":"user","parts":[{"text":"hello world"}]}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(gcnt["totalTokens"].as_u64().unwrap() > 0);

    cancel.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn 鉴权_代理头_cors_密钥范围与别名_以及故障转移() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("security-failover");
    let up_v1 = upstream.base_v1();

    let (app, gw_addr, cancel, task) = boot_gateway(
        &home,
        |cfg| {
            cfg.credentials().set("p1", "sk-p1-secret").unwrap();
            cfg.credentials().set("p2", "sk-p2-secret").unwrap();
            cfg.update(|c| {
                c.gateway.aliases.insert("fast".into(), "p2/m2".into());
                c.providers.insert(
                    "p1".into(),
                    ProviderEntry {
                        name: Some("P1".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("m1")],
                        ..Default::default()
                    },
                );
                c.providers.insert(
                    "p2".into(),
                    ProviderEntry {
                        name: Some("P2".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("m2")],
                        ..Default::default()
                    },
                );
                c.routing_groups.push(RoutingGroup {
                    id: "pool".into(),
                    name: "Pool".into(),
                    strategy: RouteStrategy::Ordered,
                    enabled: true,
                    members: vec![GroupMember::new("p1/m1"), GroupMember::new("p2/m2")],
                    ..Default::default()
                });
            })
            .unwrap();
        },
        None,
    )
    .await;

    let http = client();
    let gw = format!("http://{gw_addr}");

    // 1) 未知 sk-djg-* 即使本机也拒绝 401
    let res = http.get(format!("{gw}/v1/models")).bearer_auth("sk-djg-invalid000").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // 2) 携带 X-Forwarded-For 视作外部代理，无密钥返回 401
    let res = http.get(format!("{gw}/v1/models")).header("x-forwarded-for", "203.0.113.10").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    // 3) 非回环浏览器 Origin 无密钥被本机免密防跨站规则拒绝（403）
    let res = http.get(format!("{gw}/v1/models")).header("origin", "https://evil.example.com").send().await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).is_none());

    // 4) 本机回环 Origin 正常返回 CORS
    let res = http.get(format!("{gw}/v1/models")).header("origin", "http://localhost:3000").send().await.unwrap();
    assert_eq!(res.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), "http://localhost:3000");

    // 5) 创建限定范围与别名的托管密钥
    let mut aliases = indexmap::IndexMap::new();
    aliases.insert("coding".into(), "p2/m2".into());
    let (entry, secret) = create_key(&app.config, "client-a", vec!["p2/*".into()], aliases).unwrap();

    // 密钥仅在 /v1/models 中看到允许的模型与别名
    let models: Value =
        http.get(format!("{gw}/v1/models")).bearer_auth(&secret).send().await.unwrap().json().await.unwrap();
    let ids: Vec<&str> = models["data"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert!(ids.contains(&"p2/m2"));
    assert!(ids.contains(&"coding"));
    assert!(!ids.contains(&"p1/m1"));

    // 访问未授权模型返回 403
    let forbidden = http
        .post(format!("{gw}/v1/chat/completions"))
        .bearer_auth(&secret)
        .json(&json!({"model": "p1/m1", "messages": [{"role": "user", "content": "no"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

    // 密钥级别名正常解析并放行（即使带着外部代理头和外部 Origin）
    upstream.push(MockReply::json(
        200,
        json!({"id":"ok","object":"chat.completion","model":"m2",
               "choices":[{"index":0,"message":{"role":"assistant","content":"alias-ok"},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":3,"completion_tokens":2}}),
    ));
    let aliased_resp = http
        .post(format!("{gw}/v1/chat/completions"))
        .bearer_auth(&secret)
        .header("x-forwarded-for", "203.0.113.10")
        .header("origin", "https://app.example.com")
        .json(&json!({"model": "coding", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(aliased_resp.status(), StatusCode::OK);
    assert_eq!(aliased_resp.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), "https://app.example.com");
    let body: Value = aliased_resp.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "alias-ok");
    upstream.take_requests();

    // 6) 停用与吊销密钥
    assert!(set_key_enabled(&app.config, &entry.id, false).unwrap());
    let disabled = http.get(format!("{gw}/v1/models")).bearer_auth(&secret).send().await.unwrap();
    assert_eq!(disabled.status(), StatusCode::UNAUTHORIZED);
    assert!(delete_key(&app.config, &entry.id).unwrap());

    // 7) 路由组故障转移：p1/m1 返回 429 → 自动切到 p2/m2 并返回 200
    upstream.push(MockReply::json(429, json!({"error":{"message":"rate limited"}})));
    upstream.push(MockReply::json(
        200,
        json!({"id":"fo","object":"chat.completion","model":"m2",
               "choices":[{"index":0,"message":{"role":"assistant","content":"failover-ok"},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":9,"completion_tokens":4}}),
    ));
    let fo: Value = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({"model": "group/pool", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fo["choices"][0]["message"]["content"], "failover-ok");
    let rec = upstream.take_requests();
    assert_eq!(rec.len(), 2);
    assert_eq!(rec[0].headers.get(header::AUTHORIZATION).unwrap(), "Bearer sk-p1-secret");
    assert_eq!(rec[1].headers.get(header::AUTHORIZATION).unwrap(), "Bearer sk-p2-secret");

    // 8) 账本记录 purpose = gateway
    let page = app
        .workbench
        .requests(&Filter { purpose: Some(RequestPurpose::Gateway), ..Default::default() }, None, 50)
        .unwrap();
    assert!(!page.rows.is_empty(), "gateway requests should be recorded in billing ledger");

    cancel.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn 隐私脱敏_发送前替换占位符_响应中还原_流式与非流式() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("privacy");
    let up_v1 = upstream.base_v1();

    let (_app, gw_addr, cancel, task) = boot_gateway(
        &home,
        |cfg| {
            cfg.credentials().set("oa", "sk-oa-upstream").unwrap();
            cfg.update(|c| {
                c.privacy.enabled = true;
                c.privacy.secrets = true;
                c.privacy.skip_local = false;
                c.privacy.default_action = RedactAction::Mask;
                c.providers.insert(
                    "oa".into(),
                    ProviderEntry {
                        name: Some("OpenAI Mock".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("gpt-mock")],
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        },
        None,
    )
    .await;

    let http = client();
    let gw = format!("http://{gw_addr}");
    let leaked_key = concat!("sk-proj-123456789", "0abcdefghijklmnop");

    // 先触发一次非流式请求，检查发给上游的请求体不含真实密钥，并拿到占位符
    upstream.push(MockReply::json(
        200,
        json!({"id":"r1","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":2}}),
    ));
    let _ = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({"model": "oa/gpt-mock", "messages": [{"role": "user", "content": format!("my key is {leaked_key}")}]}))
        .send()
        .await
        .unwrap();
    let rec = upstream.take_requests();
    assert!(!rec[0].body.contains(leaked_key), "upstream must NOT receive raw secret: {}", rec[0].body);
    let sent: Value = serde_json::from_str(&rec[0].body).unwrap();
    let masked_content = sent["messages"][0]["content"].as_str().unwrap().to_string();
    let placeholder = masked_content.strip_prefix("my key is ").unwrap().trim().to_string();
    assert!(placeholder.starts_with("{{") && placeholder.ends_with("}}"), "unexpected placeholder: {placeholder}");

    // 再发一次流式请求，模拟上游原样回显占位符（分两片返回），验证调用方收到的是还原后的明文
    let split = placeholder.len() / 2;
    let p1 = &placeholder[..split];
    let p2 = &placeholder[split..];
    upstream.push(MockReply::sse(format!(
        "data: {{\"id\":\"r2\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"got {p1}\"}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"id\":\"r2\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{p2}!\"}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"id\":\"r2\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":4}}}}\n\n\
         data: [DONE]\n\n"
    )));
    let sse = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({"model": "oa/gpt-mock", "stream": true, "messages": [{"role": "user", "content": format!("echo {leaked_key}")}]}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(sse.contains(leaked_key), "caller stream must receive restored secret, got: {sse}");
    assert!(!sse.contains(&placeholder), "caller stream must not leak placeholder, got: {sse}");

    cancel.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn 网关请求受全局预算约束() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("budget");
    let up_v1 = upstream.base_v1();

    let (app, gw_addr, cancel, task) = boot_gateway(
        &home,
        |cfg| {
            cfg.credentials().set("oa", "sk-oa-upstream").unwrap();
            cfg.update(|c| {
                c.providers.insert(
                    "oa".into(),
                    ProviderEntry {
                        name: Some("OpenAI Mock".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("gpt-mock")],
                        ..Default::default()
                    },
                );
                c.billing.budgets.push(Budget {
                    id: "gw-daily".into(),
                    name: "Gateway Daily".into(),
                    scope: BudgetScope::Global,
                    target: None,
                    period: BudgetPeriod::Day,
                    currency: "USD".into(),
                    amount_micros: 1_000, // 0.001 USD
                    mode: BudgetMode::Stop,
                    utc: false,
                });
            })
            .unwrap();
        },
        None,
    )
    .await;

    // 确认账本确实被调用并拒绝（无单价 + require_price_for_budget）
    let _ = &app.billing;
    let res = client()
        .post(format!("http://{gw_addr}/v1/chat/completions"))
        .json(&json!({"model": "oa/gpt-mock", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYMENT_REQUIRED);
    assert!(upstream.take_requests().is_empty(), "blocked request must not reach upstream");
    let _ = Method::POST;
    cancel.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn 多协议独立端口并行监听与动态协调() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("multiport");
    let up_v1 = upstream.base_v1();
    let up_root = upstream.base_root();

    let rt = tokio::runtime::Handle::current();
    let app = djg_plugins::boot_at(home.paths(), rt);
    app.config.credentials().set("oa", "sk-oa-upstream").unwrap();
    app.config.credentials().set("ant", "sk-ant-upstream").unwrap();
    app.config
        .update(|c| {
            c.providers.insert(
                "oa".into(),
                ProviderEntry {
                    name: Some("OpenAI Mock".into()),
                    protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                    base_url: Some(up_v1.clone()),
                    models: vec![ModelInfo::new("gpt-mock")],
                    ..Default::default()
                },
            );
            c.providers.insert(
                "ant".into(),
                ProviderEntry {
                    name: Some("Anthropic Mock".into()),
                    protocol: Some(PROTOCOL_ANTHROPIC.into()),
                    base_url: Some(up_root.clone()),
                    models: vec![ModelInfo::new("claude-mock")],
                    ..Default::default()
                },
            );
        })
        .unwrap();

    // 为四组协议并行规划 4 个独立回环端口（OpenAI Chat+Responses 共用端口 A，Anthropic B，Gemini C，Ollama D）
    let planned = vec![
        PlannedListener {
            bind_spec: "127.0.0.1:0".into(),
            port: 0,
            is_main: true,
            protocols: vec![GatewayProtocol::OpenAiChat, GatewayProtocol::OpenAiResponses],
        },
        PlannedListener {
            bind_spec: "127.0.0.1:0".into(),
            port: 0,
            is_main: false,
            protocols: vec![GatewayProtocol::Anthropic],
        },
        PlannedListener {
            bind_spec: "127.0.0.1:0".into(),
            port: 0,
            is_main: false,
            protocols: vec![GatewayProtocol::Gemini],
        },
        PlannedListener {
            bind_spec: "127.0.0.1:0".into(),
            port: 0,
            is_main: false,
            protocols: vec![GatewayProtocol::Ollama],
        },
    ];
    let cancel = CancellationToken::new();
    let started = app.gateway.bind_and_serve_planned(&planned, None, cancel.clone()).await.unwrap();
    assert_eq!(started.len(), 4);
    let addrs: Vec<SocketAddr> = started
        .iter()
        .map(|(st, _)| match st.state {
            GatewayRunState::Running { addr } => addr,
            ref other => panic!("expected running, got {other:?}"),
        })
        .collect();
    let (addr_oa, addr_ant, addr_gem, addr_ollama) = (addrs[0], addrs[1], addrs[2], addrs[3]);
    let http = client();

    // 1) 每个端口的根信息仅列出本端口启用的协议与端点
    let oa_info: Value = http.get(format!("http://{addr_oa}/")).send().await.unwrap().json().await.unwrap();
    assert_eq!(oa_info["protocols"], json!(["openai_chat", "openai_responses"]));
    let ant_info: Value = http.get(format!("http://{addr_ant}/")).send().await.unwrap().json().await.unwrap();
    assert_eq!(ant_info["protocols"], json!(["anthropic"]));
    let gem_info: Value = http.get(format!("http://{addr_gem}/")).send().await.unwrap().json().await.unwrap();
    assert_eq!(gem_info["protocols"], json!(["gemini"]));
    let ol_info: Value = http.get(format!("http://{addr_ollama}/")).send().await.unwrap().json().await.unwrap();
    assert_eq!(ol_info["protocols"], json!(["ollama"]));

    // 2) 跨端口调用未启用的协议必须返回 404 protocol_disabled
    let r = http
        .post(format!("http://{addr_oa}/v1/messages"))
        .json(&json!({"model": "ant/claude-mock", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["error"]["type"], "not_found_error");
    assert!(
        body["error"]["message"].as_str().unwrap_or("").contains("Anthropic Messages"),
        "unexpected error body: {body}"
    );

    let r = http.get(format!("http://{addr_ant}/api/tags")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = http.get(format!("http://{addr_gem}/v1/models")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let r = http.get(format!("http://{addr_ollama}/v1beta/models")).send().await.unwrap();
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    // 3) 各端口正常服务自身协议
    upstream.push(MockReply::json(
        200,
        json!({"id":"oa1","object":"chat.completion","model":"gpt-mock",
               "choices":[{"index":0,"message":{"role":"assistant","content":"port-oa"},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":2,"completion_tokens":1}}),
    ));
    let oa_r: Value = http
        .post(format!("http://{addr_oa}/v1/chat/completions"))
        .json(&json!({"model": "oa/gpt-mock", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(oa_r["choices"][0]["message"]["content"], "port-oa");

    upstream.push(MockReply::json(
        200,
        json!({"id":"msg1","type":"message","role":"assistant","model":"claude-mock",
               "content":[{"type":"text","text":"port-ant"}],"stop_reason":"end_turn",
               "usage":{"input_tokens":2,"output_tokens":1}}),
    ));
    let ant_r: Value = http
        .post(format!("http://{addr_ant}/v1/messages"))
        .json(&json!({"model": "ant/claude-mock", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ant_r["content"][0]["text"], "port-ant");

    let gem_models: Value =
        http.get(format!("http://{addr_gem}/v1beta/models")).send().await.unwrap().json().await.unwrap();
    assert!(gem_models["models"].as_array().is_some());

    let ol_tags: Value = http.get(format!("http://{addr_ollama}/api/tags")).send().await.unwrap().json().await.unwrap();
    assert!(ol_tags["models"].as_array().unwrap().iter().any(|m| m["model"] == "oa/gpt-mock"));

    // 停掉手工启动的测试监听器，再测试 GatewayHost::reconcile 增量启停独立端口
    cancel.cancel();
    for (_, h) in started {
        let _ = h.await;
    }

    // 分配两个空闲端口用于 reconcile 动态启停验证
    let free_a = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    let free_b = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    app.config
        .update(|c| {
            c.gateway.enabled = true;
            c.gateway.port = free_a;
            c.gateway.protocols.anthropic.port = Some(free_b);
        })
        .unwrap();
    app.gateway.reconcile();
    wait_for_running(&app.gateway, 2).await;
    let snap = app.gateway.snapshot();
    assert_eq!(snap.listeners.len(), 2);
    assert!(
        matches!(snap.status_for(GatewayProtocol::OpenAiChat).unwrap().state, GatewayRunState::Running { addr } if addr.port() == free_a)
    );
    assert!(
        matches!(snap.status_for(GatewayProtocol::Anthropic).unwrap().state, GatewayRunState::Running { addr } if addr.port() == free_b)
    );

    // 停用 Anthropic 后，仅剩主端口监听
    app.config
        .update(|c| {
            c.gateway.protocols.anthropic.enabled = false;
        })
        .unwrap();
    app.gateway.reconcile();
    wait_for_running(&app.gateway, 1).await;
    let snap = app.gateway.snapshot();
    assert_eq!(snap.listeners.len(), 1);
    assert!(snap.status_for(GatewayProtocol::Anthropic).is_none());

    app.gateway.stop();
}

async fn wait_for_running(host: &djg_plugins::gateway::GatewayHost, expected: usize) {
    for _ in 0..50 {
        let snap = host.snapshot();
        if snap.listeners.len() == expected
            && snap.listeners.iter().all(|l| matches!(l.state, GatewayRunState::Running { .. }))
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {expected} running listeners: {:?}", host.snapshot().listeners);
}

#[tokio::test]
async fn ollama_对话与生成协议_流式ndjson_非流式_工具调用与预热() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("ollama");
    let up_v1 = upstream.base_v1();
    let up_root = upstream.base_root();

    let (_app, gw_addr, cancel, task) = boot_gateway(
        &home,
        |cfg| {
            cfg.credentials().set("oa", "sk-oa-upstream").unwrap();
            cfg.credentials().set("ant", "sk-ant-upstream").unwrap();
            cfg.update(|c| {
                c.providers.insert(
                    "oa".into(),
                    ProviderEntry {
                        name: Some("OpenAI Mock".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("gpt-mock")],
                        ..Default::default()
                    },
                );
                c.providers.insert(
                    "ant".into(),
                    ProviderEntry {
                        name: Some("Anthropic Mock".into()),
                        protocol: Some(PROTOCOL_ANTHROPIC.into()),
                        base_url: Some(up_root.clone()),
                        models: vec![ModelInfo::new("claude-mock")],
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        },
        None,
    )
    .await;

    let http = client();
    let gw = format!("http://{gw_addr}");

    // 1) 空消息预热（流式 NDJSON 与非流式 JSON）
    let warmup_stream = http
        .post(format!("{gw}/api/chat"))
        .json(&json!({"model": "oa/gpt-mock", "messages": []}))
        .send()
        .await
        .unwrap();
    assert!(
        warmup_stream.headers().get(header::CONTENT_TYPE).unwrap().to_str().unwrap().contains("application/x-ndjson")
    );
    let w_val: Value = serde_json::from_str(warmup_stream.text().await.unwrap().trim()).unwrap();
    assert_eq!(w_val["done"], true);
    assert_eq!(w_val["done_reason"], "load");

    let warmup_gen: Value = http
        .post(format!("{gw}/api/generate"))
        .json(&json!({"model": "oa/gpt-mock", "prompt": "", "stream": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(warmup_gen["done"], true);
    assert_eq!(warmup_gen["done_reason"], "load");

    // 2) /api/chat 流式 NDJSON 跨协议到 Anthropic（含 thinking、文本、对象格式 tool_calls 与用量）
    upstream.push(MockReply::sse(concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":15,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"checking\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi zed\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tu_9\",\"name\":\"lookup\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"q\\\":\\\"rust\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    )));
    let resp = http
        .post(format!("{gw}/api/chat"))
        .json(&json!({
            "model": "ant/claude-mock",
            "stream": true,
            "messages": [{"role": "user", "content": "search rust"}],
            "tools": [{"type": "function", "function": {"name": "lookup", "parameters": {"type": "object"}}}]
        }))
        .send()
        .await
        .unwrap();
    assert!(resp.headers().get(header::CONTENT_TYPE).unwrap().to_str().unwrap().contains("application/x-ndjson"));
    let lines: Vec<Value> = resp
        .text()
        .await
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(lines.iter().any(|v| v["message"]["thinking"] == "checking"), "lines: {lines:?}");
    assert!(lines.iter().any(|v| v["message"]["content"] == "hi zed"), "lines: {lines:?}");
    let tc_line = lines.iter().find(|v| v["message"]["tool_calls"].is_array()).expect("tool_calls line");
    assert_eq!(tc_line["message"]["tool_calls"][0]["function"]["name"], "lookup");
    assert_eq!(tc_line["message"]["tool_calls"][0]["function"]["arguments"], json!({"q": "rust"}));
    let last = lines.last().unwrap();
    assert_eq!(last["done"], true);
    assert_eq!(last["eval_count"], 9);
    assert_eq!(last["prompt_eval_count"], 15);
    upstream.take_requests();

    // 3) /api/chat 非流式 JSON + 无 tool_call_id 的旧版 Ollama tool 消息 FIFO 匹配
    upstream.push(MockReply::sse(concat!(
        "data: {\"id\":\"o1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"tool-ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"o1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":6,\"completion_tokens\":3}}\n\n",
        "data: [DONE]\n\n",
    )));
    let chat_r: Value = http
        .post(format!("{gw}/api/chat"))
        .json(&json!({
            "model": "oa/gpt-mock",
            "stream": false,
            "messages": [
                {"role": "user", "content": "call it"},
                {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "lookup", "arguments": {"q": "rust"}}}]},
                {"role": "tool", "content": "found 1"}
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(chat_r["done"], true);
    assert_eq!(chat_r["message"]["content"], "tool-ok");
    assert_eq!(chat_r["eval_count"], 3);
    let sent: Value = serde_json::from_str(&upstream.take_requests()[0].body).unwrap();
    let tool_msg = sent["messages"].as_array().unwrap().iter().find(|m| m["role"] == "tool").expect("tool msg");
    assert_eq!(tool_msg["tool_call_id"], "call_1_0");

    // 4) /api/generate 流式与非流式
    upstream.push(MockReply::sse(concat!(
        "data: {\"id\":\"g1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"gen-hi\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"g1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
    )));
    let gen_text = http
        .post(format!("{gw}/api/generate"))
        .json(&json!({"model": "oa/gpt-mock", "prompt": "say hi", "system": "be short"}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let glines: Vec<Value> =
        gen_text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect();
    assert!(glines.iter().any(|v| v["response"] == "gen-hi"), "glines: {glines:?}");
    assert_eq!(glines.last().unwrap()["done"], true);

    cancel.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn 本机免密防重绑定与跨站拦截_多头令牌与过期密钥() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("auth-hardening");
    let up_v1 = upstream.base_v1();

    let (app, gw_addr, cancel, task) = boot_gateway(
        &home,
        |cfg| {
            cfg.credentials().set("oa", "sk-oa-upstream").unwrap();
            cfg.update(|c| {
                c.providers.insert(
                    "oa".into(),
                    ProviderEntry {
                        name: Some("OpenAI Mock".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("gpt-mock")],
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        },
        None,
    )
    .await;

    let http = client();
    let gw = format!("http://{gw_addr}");

    // 1) 本机免密正常可用
    let ok = http.get(format!("{gw}/v1/models")).send().await.unwrap();
    assert_eq!(ok.status(), StatusCode::OK);

    // 2) DNS 重绑定：非回环 Host 在免密模式下被拒绝 403
    let bad_host = http.get(format!("{gw}/v1/models")).header("host", "evil.example.com:3426").send().await.unwrap();
    assert_eq!(bad_host.status(), StatusCode::FORBIDDEN);
    let body: Value = bad_host.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_host");

    // 3) Sec-Fetch-Site: cross-site 在免密模式下被拒绝 403
    let cross_site = http.get(format!("{gw}/v1/models")).header("sec-fetch-site", "cross-site").send().await.unwrap();
    assert_eq!(cross_site.status(), StatusCode::FORBIDDEN);
    let body: Value = cross_site.json().await.unwrap();
    assert_eq!(body["error"]["code"], "cross_site_blocked");

    // 4) 新增代理头（CF-Connecting-IP / Via）一律强制鉴权 401
    let cf = http.get(format!("{gw}/v1/models")).header("cf-connecting-ip", "203.0.113.5").send().await.unwrap();
    assert_eq!(cf.status(), StatusCode::UNAUTHORIZED);
    let via = http.get(format!("{gw}/v1/models")).header("via", "1.1 proxy").send().await.unwrap();
    assert_eq!(via.status(), StatusCode::UNAUTHORIZED);

    // 5) 多头令牌共存：Authorization 为占位符 + x-api-key 为有效密钥 -> 正常通过
    let (valid_entry, valid_secret) = create_key(&app.config, "multi-hdr", vec![], Default::default()).unwrap();
    let multi = http
        .get(format!("{gw}/v1/models"))
        .bearer_auth("dummy-placeholder")
        .header("x-api-key", &valid_secret)
        .header("host", "external.example.com")
        .header("sec-fetch-site", "cross-site")
        .header("origin", "https://app.example.com")
        .send()
        .await
        .unwrap();
    assert_eq!(multi.status(), StatusCode::OK);
    assert_eq!(multi.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), "https://app.example.com");

    // 6) 过期密钥返回 401 key_expired
    let past = chrono::Utc::now().timestamp_millis() - 60_000;
    let (exp_entry, exp_secret) =
        create_key_with_expiry(&app.config, "expired", vec![], Default::default(), Some(past)).unwrap();
    let exp_resp = http.get(format!("{gw}/v1/models")).bearer_auth(&exp_secret).send().await.unwrap();
    assert_eq!(exp_resp.status(), StatusCode::UNAUTHORIZED);
    let exp_body: Value = exp_resp.json().await.unwrap();
    assert_eq!(exp_body["error"]["code"], "key_expired");

    // 7) 跨域 OPTIONS 预检在 require_auth / allow_lan 时放行携带认证头的请求
    app.config.update(|c| c.gateway.require_auth_on_loopback = true).unwrap();
    let preflight = http
        .request(Method::OPTIONS, format!("{gw}/v1/chat/completions"))
        .header("origin", "https://app.example.com")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "authorization,content-type")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(preflight.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(), "https://app.example.com");

    assert!(delete_key(&app.config, &valid_entry.id).unwrap());
    assert!(delete_key(&app.config, &exp_entry.id).unwrap());
    cancel.cancel();
    let _ = task.await;
}

#[tokio::test]
async fn 边界条件_方法不允许_超时与超大体_别名环_流中断记账_热切换无端口冲突() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("boundaries");
    let up_v1 = upstream.base_v1();

    let (app, gw_addr, cancel, task) = boot_gateway(
        &home,
        |cfg| {
            cfg.credentials().set("oa", "sk-oa-upstream").unwrap();
            cfg.update(|c| {
                c.gateway.aliases.insert("a".into(), "b".into());
                c.gateway.aliases.insert("b".into(), "oa/gpt-mock".into());
                c.gateway.aliases.insert("x".into(), "y".into());
                c.gateway.aliases.insert("y".into(), "x".into());
                c.providers.insert(
                    "oa".into(),
                    ProviderEntry {
                        name: Some("OpenAI Mock".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("gpt-mock")],
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        },
        None,
    )
    .await;

    let http = client();
    let gw = format!("http://{gw_addr}");

    // 1) HEAD /health 与 X-Request-Id 回显
    let head = http.head(format!("{gw}/health")).header("x-request-id", "trace_abc-1").send().await.unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers().get("x-request-id").unwrap(), "trace_abc-1");

    // 2) 末尾斜杠归一化
    let slash = http.get(format!("{gw}/v1/models/")).send().await.unwrap();
    assert_eq!(slash.status(), StatusCode::OK);
    assert!(slash.headers().get("x-request-id").is_some());

    // 3) 全局别名出现在 /v1/models 目录
    let models: Value = slash.json().await.unwrap();
    assert!(models["data"].as_array().unwrap().iter().any(|m| m["id"] == "a"));

    // 4) 方法不允许返回 405 + Allow
    let bad_method = http.get(format!("{gw}/v1/chat/completions")).send().await.unwrap();
    assert_eq!(bad_method.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(bad_method.headers().get(header::ALLOW).unwrap(), "POST, OPTIONS");

    // 5) 非对象 JSON 数组返回 400
    let non_obj = http
        .post(format!("{gw}/v1/chat/completions"))
        .header(header::CONTENT_TYPE, "application/json")
        .body("[]")
        .send()
        .await
        .unwrap();
    assert_eq!(non_obj.status(), StatusCode::BAD_REQUEST);

    // 6) 空 messages 列表返回 400
    let empty_msgs = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({"model": "oa/gpt-mock", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty_msgs.status(), StatusCode::BAD_REQUEST);

    // 7) 提前拒绝超大 Content-Length（413）
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut sock = tokio::net::TcpStream::connect(gw_addr).await.unwrap();
    sock.write_all(
        b"POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: 40000000\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let mut raw_resp = Vec::new();
    let _ = sock.read_to_end(&mut raw_resp).await;
    let raw_text = String::from_utf8_lossy(&raw_resp);
    assert!(raw_text.starts_with("HTTP/1.1 413"), "expected 413, got: {raw_text}");

    // 8) 多跳别名 a -> b -> oa/gpt-mock 正常解析
    upstream.push(MockReply::json(
        200,
        json!({"id":"c1","object":"chat.completion","model":"gpt-mock",
               "choices":[{"index":0,"message":{"role":"assistant","content":"alias-chain-ok"},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":3,"completion_tokens":2}}),
    ));
    let chain_r: Value = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({"model": "a", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(chain_r["choices"][0]["message"]["content"], "alias-chain-ok");
    upstream.take_requests();

    // 9) 循环别名 x -> y -> x 返回 400 invalid_alias_cycle
    let cyc = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({"model": "x", "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(cyc.status(), StatusCode::BAD_REQUEST);
    let cyc_body: Value = cyc.json().await.unwrap();
    assert_eq!(cyc_body["error"]["code"], "invalid_alias_cycle");

    // 10) 流式响应客户端中途断开 -> 触发 StreamFinalizeGuard Drop（记录 499 / cancelled）
    let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let slow_addr = slow_listener.local_addr().unwrap();
    let slow_cancel = CancellationToken::new();
    let slow_c = slow_cancel.clone();
    tokio::spawn(async move {
        if let Ok((mut s, _)) = slow_listener.accept().await {
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await;
            let _ = s
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: keep-alive\r\n\r\ndata: {\"id\":\"s1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"part1\"}}]}\n\n",
                )
                .await;
            let _ = slow_c.cancelled().await;
        }
    });
    app.config
        .update(|c| {
            c.providers.insert(
                "slow".into(),
                ProviderEntry {
                    name: Some("Slow Mock".into()),
                    protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                    base_url: Some(format!("http://{slow_addr}/v1")),
                    models: vec![ModelInfo::new("s")],
                    ..Default::default()
                },
            );
        })
        .unwrap();
    let mut stream_resp = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({"model": "slow/s", "stream": true, "messages": [{"role": "user", "content": "hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(stream_resp.status(), StatusCode::OK);
    let _first = stream_resp.chunk().await.unwrap();
    drop(stream_resp);
    let mut saw_cancelled = false;
    for _ in 0..40 {
        if app
            .gateway
            .audit()
            .recent(20, Some(GatewayAuditEventKind::Request))
            .iter()
            .any(|e| e.cancelled && e.status == 499)
        {
            saw_cancelled = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(saw_cancelled, "expected cancelled 499 audit event after client disconnect");
    slow_cancel.cancel();

    // 11) 热切换同端口协议集合（不重绑、不报端口冲突）
    cancel.cancel();
    let _ = task.await;
    let free = TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port();
    app.config
        .update(|c| {
            c.gateway.enabled = true;
            c.gateway.port = free;
            c.gateway.protocols.ollama.enabled = true;
        })
        .unwrap();
    app.gateway.reconcile();
    wait_for_running(&app.gateway, 1).await;
    assert_eq!(http.get(format!("http://127.0.0.1:{free}/api/version")).send().await.unwrap().status(), StatusCode::OK);
    app.config.update(|c| c.gateway.protocols.ollama.enabled = false).unwrap();
    app.gateway.reconcile();
    assert_eq!(
        http.get(format!("http://127.0.0.1:{free}/api/version")).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    app.gateway.stop();
}

#[tokio::test]
async fn 审计日志持久化_老数据压缩为永久数值统计与定期清理() {
    let upstream = MockUpstream::start().await;
    let home = TempHome::new("audit-rollup");
    let up_v1 = upstream.base_v1();

    let (app, gw_addr, cancel, task) = boot_gateway(
        &home,
        |cfg| {
            cfg.credentials().set("oa", "sk-oa-upstream").unwrap();
            cfg.update(|c| {
                c.gateway.audit.enabled = true;
                c.gateway.audit.detail_retention_days = 14;
                c.gateway.audit.keep_rollups_forever = true;
                c.providers.insert(
                    "oa".into(),
                    ProviderEntry {
                        name: Some("OpenAI Mock".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(up_v1.clone()),
                        models: vec![ModelInfo::new("gpt-mock")],
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        },
        None,
    )
    .await;

    let http = client();
    let gw = format!("http://{gw_addr}");
    let secret_prompt = "TOP_SECRET_PROMPT_DO_NOT_LOG";
    let fake_key = "sk-djg-deadbeefcafebabe1234";

    // 1) 发送一次正常请求 + 一次鉴权失败
    upstream.push(MockReply::json(
        200,
        json!({"id":"r1","object":"chat.completion","model":"gpt-mock",
               "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
               "usage":{"prompt_tokens":100,"completion_tokens":25,"prompt_tokens_details":{"cached_tokens":40}}}),
    ));
    let r = http
        .post(format!("{gw}/v1/chat/completions"))
        .json(&json!({"model": "oa/gpt-mock", "messages": [{"role": "user", "content": secret_prompt}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let _ = http.get(format!("{gw}/v1/models")).bearer_auth(fake_key).send().await.unwrap();

    // 审计明细文件不得包含提示词正文或明文密钥
    let audit = app.gateway.audit();
    let raw_audit = std::fs::read_to_string(audit.audit_file_path()).unwrap();
    assert!(!raw_audit.contains(secret_prompt), "audit log must NOT contain prompt text");
    assert!(!raw_audit.contains(fake_key), "audit log must NOT contain raw key");

    // 2) 注入一条 40 天前的老请求明细 + 一条老目录噪声明细，测试按年龄自动压缩
    let old_ts = chrono::Utc::now().timestamp_millis() - 40 * 86_400_000;
    audit.record(GatewayAuditEvent {
        timestamp_ms: old_ts,
        kind: GatewayAuditEventKind::Request,
        protocol: "openai".into(),
        caller: "legacy".into(),
        routed_model: "oa/gpt-mock".into(),
        status: 200,
        input_tokens: 500,
        output_tokens: 150,
        latency_ms: 800,
        ..Default::default()
    });
    audit.record(GatewayAuditEvent {
        timestamp_ms: old_ts,
        kind: GatewayAuditEventKind::Listener,
        status: 200,
        error: Some("old listener noise".into()),
        ..Default::default()
    });

    let before = audit.usage_summary(&GatewayUsageQuery::default());
    assert_eq!(before.totals.requests, 2);
    assert_eq!(before.totals.input_tokens, 600);
    assert_eq!(before.totals.output_tokens, 175);
    assert_eq!(before.totals.auth_denied, 1);

    // 3) 按保留策略清理（40 天前的老数据被压缩进统计桶，噪声被丢弃，近期记录保留）
    let rep = audit.maintain(false).unwrap();
    assert_eq!(rep.compacted_events, 1);
    assert_eq!(rep.dropped_noise, 1);
    assert!(rep.kept_detail_events >= 2);
    assert!(audit.rollup_file_path().exists());

    let after = audit.usage_summary(&GatewayUsageQuery::default());
    assert_eq!(after.totals.requests, before.totals.requests);
    assert_eq!(after.totals.input_tokens, before.totals.input_tokens);
    assert_eq!(after.totals.output_tokens, before.totals.output_tokens);
    assert_eq!(after.totals.auth_denied, before.totals.auth_denied);
    assert_eq!(after.totals.cache_read_tokens, 40);

    // 4) 压缩全部明细：明细清零，数值统计依然完整永久留存
    let rep_all = audit.maintain(true).unwrap();
    assert_eq!(rep_all.kept_detail_events, 0);
    assert_eq!(rep_all.detail_bytes_after, 0);
    let after_all = audit.usage_summary(&GatewayUsageQuery::default());
    assert_eq!(after_all.totals.requests, 2);
    assert_eq!(after_all.totals.input_tokens, 600);
    assert_eq!(after_all.totals.output_tokens, 175);
    assert_eq!(after_all.totals.auth_denied, 1);

    // 5) 关闭永久留存并设置 30 天保留：40 天前的老统计桶被裁剪，今天的统计桶仍保留
    app.config
        .update(|c| {
            c.gateway.audit.keep_rollups_forever = false;
            c.gateway.audit.rollup_retention_days = 30;
        })
        .unwrap();
    let rep_prune = audit.maintain(false).unwrap();
    assert_eq!(rep_prune.pruned_rollup_buckets, 1);
    let after_prune = audit.usage_summary(&GatewayUsageQuery::default());
    assert_eq!(after_prune.totals.requests, 1);
    assert_eq!(after_prune.totals.input_tokens, 100);
    assert_eq!(after_prune.totals.output_tokens, 25);

    cancel.cancel();
    let _ = task.await;
}
