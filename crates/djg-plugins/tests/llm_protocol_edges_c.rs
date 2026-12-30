use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use djg_core::llm::CacheHint;
use djg_core::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, Message, ModelRef, Part, ProviderConfig,
    ReasoningEffort, StreamChunk, ToolCall, ToolSchema, Usage,
};
use djg_plugins::anthropic::Anthropic;
use djg_plugins::config::guess_model_info;
use djg_plugins::gemini::Gemini;
use djg_plugins::openai_chat::{OpenAiChat, parse_model_list};
use djg_plugins::openai_responses::OpenAiResponses;
use djg_plugins::{AppPaths, ConfigStore};
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-llm-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn config_store(tag: &str) -> (TempDir, Arc<ConfigStore>) {
    let tmp = TempDir::new(tag);
    let paths = AppPaths::at(tmp.0.clone());
    paths.ensure().unwrap();
    (tmp, ConfigStore::open(paths))
}

struct Reply {
    status: u16,
    content_type: &'static str,
    headers: Vec<(&'static str, String)>,
    parts: Vec<(u64, Vec<u8>)>,
}

impl Reply {
    fn sse(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream",
            headers: Vec::new(),
            parts: vec![(0, body.into().into_bytes())],
        }
    }

    fn json(status: u16, v: &Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            headers: Vec::new(),
            parts: vec![(0, v.to_string().into_bytes())],
        }
    }

    fn raw(status: u16, content_type: &'static str, body: impl Into<String>) -> Self {
        Self { status, content_type, headers: Vec::new(), parts: vec![(0, body.into().into_bytes())] }
    }

    fn with_header(mut self, k: &'static str, v: &str) -> Self {
        self.headers.push((k, v.to_string()));
        self
    }

    fn stages(mut self, first: &str, rest: &str, gap_ms: u64) -> Self {
        self.parts = vec![(0, first.as_bytes().to_vec()), (gap_ms, rest.as_bytes().to_vec())];
        self
    }
}

#[derive(Clone, Debug)]
struct Seen {
    request_line: String,
    headers: String,
    body: Value,
}

struct Fake {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Fake {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<Seen> {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    let (head_end, length) = loop {
        let n = socket.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&data[..end]).to_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                .unwrap_or(0);
            break (end + 4, length);
        }
    };
    while data.len() < head_end + length {
        let n = socket.read(&mut buf).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&data[..head_end - 4]).into_owned();
    let (request_line, headers) = head.split_once("\r\n").unwrap_or((&head, ""));
    let body = serde_json::from_slice(&data[head_end..head_end + length]).unwrap_or(Value::Null);
    Some(Seen { request_line: request_line.to_owned(), headers: headers.to_lowercase(), body })
}

async fn serve(replies: Vec<Reply>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let task = tokio::spawn(async move {
        for reply in replies {
            let Ok((mut socket, _)) = listener.accept().await else { break };
            let Some(request) = read_request(&mut socket).await else { continue };
            log.lock().unwrap().push(request);
            let mut head = format!(
                "HTTP/1.1 {} Test\r\ncontent-type: {}\r\nconnection: close\r\n",
                reply.status, reply.content_type
            );
            for (k, v) in &reply.headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            let total: usize = reply.parts.iter().map(|(_, b)| b.len()).sum();
            head.push_str(&format!("content-length: {total}\r\n\r\n"));
            let _ = socket.write_all(head.as_bytes()).await;
            for (delay_ms, bytes) in &reply.parts {
                if *delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(*delay_ms)).await;
                }
                if socket.write_all(bytes).await.is_err() {
                    break;
                }
                let _ = socket.flush().await;
            }
        }
    });
    Fake { addr, seen, task }
}

fn provider(protocol: &str, base_url: &str) -> ProviderConfig {
    serde_json::from_value(json!({
        "id": "p1",
        "name": "P1",
        "protocol": protocol,
        "base_url": base_url,
        "api_key": "sk-test-fake",
        "models": [{ "id": "m" }],
    }))
    .unwrap()
}

fn request(model: &str) -> LlmRequest {
    LlmRequest {
        model: model.to_string(),
        system: "sys".to_string(),
        messages: vec![Message::user("hi")],
        tools: Vec::new(),
        max_tokens: Some(256),
        limit_source: None,
        cache_hint: CacheHint::Default,
        cache_key: None,
        temperature: None,
        reasoning_effort: ReasoningEffort::Off,
    }
}

#[derive(Debug, Default)]
struct Out {
    chunks: Vec<StreamChunk>,
    error: Option<LlmError>,
}

impl Out {
    fn text(&self) -> String {
        self.chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Text(t) if !t.is_empty() => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    fn empty_texts(&self) -> usize {
        self.chunks.iter().filter(|c| matches!(c, StreamChunk::Text(t) if t.is_empty())).count()
    }

    fn reasoning(&self) -> String {
        self.chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Reasoning(t) => Some(t.as_str()),
                _ => None,
            })
            .collect()
    }

    fn deltas(&self) -> Vec<(usize, Option<&str>, Option<&str>, &str)> {
        self.chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::ToolCallDelta { index, id, name, arguments } => {
                    Some((*index, id.as_deref(), name.as_deref(), arguments.as_str()))
                }
                _ => None,
            })
            .collect()
    }

    fn tool_args(&self, index: usize) -> String {
        self.deltas().into_iter().filter(|d| d.0 == index).map(|d| d.3).collect()
    }

    fn finish(&self) -> Vec<FinishReason> {
        self.chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Finish(r) => Some(*r),
                _ => None,
            })
            .collect()
    }

    fn usages(&self) -> Vec<&Usage> {
        self.chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::Usage(u) => Some(u),
                _ => None,
            })
            .collect()
    }

    fn provider_data(&self) -> Vec<&Value> {
        self.chunks
            .iter()
            .filter_map(|c| match c {
                StreamChunk::ProviderData(v) => Some(v),
                _ => None,
            })
            .collect()
    }
}

async fn collect_stream(mut stream: ChunkStream) -> Out {
    let mut out = Out::default();
    while let Some(item) = stream.next().await {
        match item {
            Ok(c) => out.chunks.push(c),
            Err(e) => {
                out.error = Some(e);
                break;
            }
        }
    }
    out
}

async fn run_stream(adapter: &dyn LlmAdapter, p: &ProviderConfig, req: LlmRequest) -> Result<Out, LlmError> {
    tokio::time::timeout(Duration::from_secs(2), async {
        let stream = adapter.stream(p, req).await?;
        Ok(collect_stream(stream).await)
    })
    .await
    .expect("stream within 2s")
}

async fn capture(adapter: &dyn LlmAdapter, p: &ProviderConfig, req: LlmRequest) -> Seen {
    capture_base(adapter, p, req, "").await
}

async fn capture_base(adapter: &dyn LlmAdapter, p: &ProviderConfig, req: LlmRequest, base_path: &str) -> Seen {
    let fake = serve(vec![Reply::json(400, &json!({"error": {"message": "capture"}}))]).await;
    let mut local_p = p.clone();
    local_p.base_url = format!("{}{}", fake.url(), base_path);
    let result =
        tokio::time::timeout(Duration::from_secs(2), adapter.stream(&local_p, req)).await.expect("request within 2s");
    assert!(result.is_err(), "capture server returns 400");
    let mut seen = fake.seen();
    assert_eq!(seen.len(), 1);
    seen.remove(0)
}

fn sse_of(values: &[Value]) -> String {
    values.iter().map(|v| format!("data: {v}\n\n")).collect()
}

#[test]
fn 模型列表_parse_model_list键优先级模态档位与guess开关() {
    let v = json!({"data": [
        {
            "id": "z-model",
            "context_length": 1000,
            "context_window": 2000,
            "max_model_len": 3000,
            "reasoning_efforts": ["high", "low", "minimal", "none", "bogus", "low"],
            "architecture": {"input_modalities": ["text"]},
            "max_output_tokens": 5_000_000_000u64
        },
        {
            "id": "gpt-4o",
            "top_provider": {"max_output_tokens": 4096},
            "supported_reasoning_efforts": ["max", "medium"]
        },
        {"id": 123},
        {"name": "no-id"}
    ]});
    let listed = parse_model_list(&v, false);
    assert_eq!(listed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gpt-4o", "z-model"]);
    let z = listed.iter().find(|m| m.id == "z-model").unwrap();
    assert_eq!(z.context_window, Some(1000));
    assert_eq!(z.max_output_tokens, None);
    assert_eq!(z.listed_max_output_tokens, None);
    assert!(!z.images);
    assert_eq!(z.reasoning_efforts, [ReasoningEffort::Off, ReasoningEffort::Low, ReasoningEffort::High]);

    let g = listed.iter().find(|m| m.id == "gpt-4o").unwrap();
    assert_eq!(g.listed_max_output_tokens, Some(4096));
    assert_eq!(g.reasoning_efforts, [ReasoningEffort::Medium, ReasoningEffort::Max]);

    let no_guess = parse_model_list(&json!({"data": [{"id": "gpt-4o"}]}), false);
    assert_eq!(no_guess[0].context_window, None);
    assert_eq!(no_guess[0].max_output_tokens, None);
    let yes_guess = parse_model_list(&json!({"data": [{"id": "gpt-4o"}]}), true);
    let guessed = guess_model_info("gpt-4o");
    assert_eq!(yes_guess[0].context_window, guessed.context_window);
    assert_eq!(yes_guess[0].max_output_tokens, guessed.max_output_tokens);
    assert_eq!(yes_guess[0].listed_max_output_tokens, None, "估出来的上限不算服务端报的");

    let alt = parse_model_list(
        &json!({"data": [{"id": "t", "thinking_levels": ["x-high", "HIGH"], "architecture": {"input_modalities": ["image"]}}]}),
        false,
    );
    assert_eq!(alt[0].reasoning_efforts, [ReasoningEffort::High, ReasoningEffort::XHigh]);
    assert!(alt[0].images);

    let bare = parse_model_list(&json!([{"id": "b"}, {"id": "a"}]), false);
    assert_eq!(bare.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    assert!(parse_model_list(&json!({"data": "bad"}), true).is_empty());
    assert!(parse_model_list(&Value::Null, true).is_empty());
}

#[test]
fn 本机地址判断与错误地址脱敏边界() {
    djg_plugins::ensure_tls_provider();
    djg_plugins::ensure_tls_provider();
    assert!(djg_plugins::is_local_model_url("http://0.0.0.0:8080/v1"));
    assert!(djg_plugins::is_local_model_url("http://127.0.0.2:8080"));
    assert!(djg_plugins::is_local_model_url("http://[::1]:8080"));
    assert!(!djg_plugins::is_local_model_url("http://[::]:8080"));
    assert!(!djg_plugins::is_local_model_url("https://127.0.0.1.evil.com"));
    assert!(!djg_plugins::is_local_model_url("https://localhost.evil.com"));

    assert_eq!(
        djg_plugins::redacted_origin(" https://user:pw@Example.com:8443/v1?api_key=k#f "),
        "https://example.com:8443"
    );
    assert_eq!(djg_plugins::redacted_origin("https://example.com/path"), "https://example.com");
    for bad in ["file:///tmp/secret", "not a url", "https://"] {
        let red = djg_plugins::redacted_origin(bad);
        assert!(!red.is_empty() && !red.contains("secret") && !red.contains("file:"), "{bad} -> {red}");
    }
}

#[tokio::test]
async fn 错误分类_余额限流与重试间隔解析与上下文超限() {
    let (_tmp, cfg) = config_store("classify");
    let adapter = OpenAiChat::new(cfg);
    let cases: Vec<(Reply, u8)> = vec![
        (Reply::json(429, &json!({"error": {"message": "insufficient quota"}})), 1),
        (Reply::json(429, &json!({"error": {"message": "余额不足，请充值"}})), 1),
        (Reply::json(402, &json!({"error": {"message": "pay"}})), 1),
        (Reply::json(404, &json!({"error": {"message": "missing"}})), 1),
        (Reply::json(400, &json!({"error": {"message": "prompt is too long"}})), 2),
        (Reply::json(413, &json!({"error": {"message": "too many tokens"}})), 2),
        (Reply::json(422, &json!({"error": {"message": "超出最大上下文长度"}})), 2),
        (Reply::json(500, &json!({"error": {"message": "context window exceeded"}})), 3),
        (Reply::json(503, &json!({"error": {"message": "down"}})), 3),
    ];
    for (reply, kind) in cases {
        let fake = serve(vec![reply]).await;
        let err = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap_err();
        match kind {
            1 => assert!(matches!(err, LlmError::BadRequest { .. }) && !err.retryable(), "{err:?}"),
            2 => assert!(matches!(err, LlmError::ContextOverflow(_)) && !err.retryable(), "{err:?}"),
            3 => assert!(matches!(err, LlmError::Server { .. }) && err.retryable(), "{err:?}"),
            _ => unreachable!(),
        }
    }

    let fake =
        serve(vec![Reply::json(429, &json!({"error": {"message": "slow down"}})).with_header("retry-after", " 3 ")])
            .await;
    let err = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap_err();
    assert!(matches!(err, LlmError::RateLimit { .. }) && err.retryable());
    assert_eq!(err.retry_after(), Some(Duration::from_secs(3)));

    let fake =
        serve(vec![Reply::json(429, &json!({"error": {"message": "slow down"}})).with_header("retry-after", "1.5")])
            .await;
    let err = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap_err();
    assert!(matches!(err, LlmError::RateLimit { retry_after: None, .. }), "{err:?}");
}

#[tokio::test]
async fn 错误消息_html标题_detail_gemini数组与500字截断() {
    let (_tmp, cfg) = config_store("errmsg");
    let adapter = OpenAiChat::new(cfg);
    let bodies = [
        (
            Reply::raw(502, "text/html", "<html><head><title>502 Bad Gateway</title></head><body>bad</body></html>"),
            502,
            Some("502 Bad Gateway"),
        ),
        (Reply::raw(400, "text/html", "<HTML><BODY>oops</BODY></HTML>"), 400, None),
        (Reply::raw(422, "application/json", r#"{"detail":"invalid param"}"#), 422, Some("invalid param")),
        (
            Reply::raw(500, "application/json", r#"[{"error":{"message":"gemini array err"}}]"#),
            500,
            Some("gemini array err"),
        ),
    ];
    for (reply, status, expect_text) in bodies {
        let fake = serve(vec![reply]).await;
        let err = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap_err();
        match &err {
            LlmError::Server { status: s, message } if *s == status => {
                assert_eq!(*s, status);
                if let Some(t) = expect_text {
                    assert!(message.contains(t), "{message}");
                }
                assert!(!message.to_lowercase().contains("<html") && !message.contains("<body"), "{message}");
            }
            LlmError::BadRequest { status: s, message } => {
                assert_eq!(*s, status);
                if let Some(t) = expect_text {
                    assert_eq!(message, t);
                } else {
                    assert!(!message.contains("<body"));
                }
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    let long = "x".repeat(700);
    let fake = serve(vec![Reply::raw(400, "text/plain", long)]).await;
    let err = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap_err();
    assert!(matches!(err, LlmError::BadRequest { ref message, .. } if message.chars().count() == 500));
}

#[tokio::test]
async fn 缺密钥与空地址在发请求前返回配置错误() {
    let (_tmp, cfg) = config_store("prepare");
    let adapter = OpenAiChat::new(cfg);
    let mut p = provider("openai-chat", "https://api.openai.com/v1");
    p.api_key = None;
    p.api_key_env = Some("MY_TEST_KEY".into());
    let err = adapter.stream(&p, request("m")).await.err().expect("expected config error");
    assert!(matches!(err, LlmError::Config(_)));
    assert!(err.to_string().contains("MY_TEST_KEY"));

    let mut p2 = p.clone();
    p2.api_key = Some("k".into());
    p2.base_url = "  ".into();
    let err2 = adapter.stream(&p2, request("m")).await.err().expect("expected config error");
    assert!(matches!(err2, LlmError::Config(_)));

    let mut local = p;
    local.base_url = "http://127.0.0.1:9/v1".into();
    let err3 = adapter.stream(&local, request("m")).await.err().expect("expected network error");
    assert!(matches!(err3, LlmError::Network(_)), "回环地址不要求密钥: {err3:?}");
}

#[tokio::test]
async fn chatsse_多行data与crlf分隔与注释心跳与done截断() {
    let (_tmp, cfg) = config_store("chat-sse");
    let adapter = OpenAiChat::new(cfg);
    let body = concat!(
        "data: {\"choices\":[{\"delta\":\ndata: {\"content\":\"中\"}}]}\r\n\r\n",
        ": ping\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"尾\"}}]}\n\r\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2}}\n\n",
        "data: [DONE]\n\n",
        "data: {broken\n\n"
    );
    let fake = serve(vec![Reply::sse(body)]).await;
    let out = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap();
    assert!(out.error.is_none(), "{:?}", out.error);
    assert_eq!(out.text(), "中尾");
    assert_eq!(out.finish(), [FinishReason::Stop]);
    assert_eq!(out.usages().len(), 1);
    assert_eq!((out.usages()[0].input_tokens, out.usages()[0].output_tokens), (5, 2));

    let fake2 = serve(vec![Reply::sse("data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\n").stages(
        ": ping\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\ndata: [DONE]\n\n",
        60,
    )])
    .await;
    let out2 = run_stream(&adapter, &provider("openai-chat", &fake2.url()), request("m")).await.unwrap();
    assert!(out2.error.is_none());
    assert_eq!(out2.empty_texts(), 1);
    assert!(matches!(out2.chunks.first(), Some(StreamChunk::Text(t)) if t.is_empty()));
    assert_eq!(out2.text(), "OK");
}

#[tokio::test]
async fn chat流内错误与结束原因映射与工具index回退() {
    let (_tmp, cfg) = config_store("chat-end");
    let adapter = OpenAiChat::new(cfg);

    for (reason, expected) in [
        ("content_filter", Some(FinishReason::ContentFilter)),
        ("length", Some(FinishReason::Length)),
        ("function_call", Some(FinishReason::ToolCalls)),
        ("mystery", None),
    ] {
        let body = sse_of(&[json!({"choices": [{"delta": {"content": "x"}, "finish_reason": reason}]})]);
        let fake = serve(vec![Reply::sse(body)]).await;
        let out = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap();
        if let Some(f) = expected {
            assert!(out.error.is_none() && out.finish() == [f], "{reason}: {out:?}");
        } else {
            assert!(
                matches!(out.error, Some(LlmError::Server { status: 503, .. })) && out.finish().is_empty(),
                "{reason}"
            );
        }
    }

    let fake = serve(vec![Reply::sse("data: {\"error\":\"string err\"}\n\n")]).await;
    let out = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap();
    assert!(matches!(out.error, Some(LlmError::Server { status: 500, .. })) && out.finish().is_empty());

    let fake = serve(vec![Reply::sse("data: {\"error\":{\"message\":\"context length exceeded\"}}\n\n")]).await;
    let out = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap();
    assert!(matches!(out.error, Some(LlmError::ContextOverflow(_))) && out.finish().is_empty());

    let fake = serve(vec![Reply::sse("data: not-json\n\n")]).await;
    let out = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap();
    assert!(matches!(out.error, Some(LlmError::Protocol(_))) && out.finish().is_empty());

    let tools = sse_of(&[
        json!({"choices": [{"delta": {"tool_calls": [{"id": "c1", "function": {"name": "f1", "arguments": "{\"a\""}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"id": "c1", "function": {"arguments": ":1}"}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"id": "c2", "function": {"name": "f2", "arguments": "{\"b\":2}"}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ]);
    let fake = serve(vec![Reply::sse(tools)]).await;
    let out = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap();
    assert!(out.error.is_none());
    assert_eq!(out.tool_args(0), "{\"a\":1}");
    assert_eq!(out.tool_args(1), "{\"b\":2}");
    assert_eq!(out.finish(), [FinishReason::ToolCalls]);
}

#[tokio::test]
async fn chat请求体_deepseek思考映射与上限字段与工具图片合并与reasoning回传() {
    let (_tmp, cfg) = config_store("chat-body");
    let adapter = OpenAiChat::new(cfg);
    let mut p = provider("openai-chat", "http://127.0.0.1:1/v1");
    p.quirks.thinking_param = true;
    p.quirks.max_tokens_field = "max_completion_tokens".into();
    p.quirks.stream_usage = false;
    p.quirks.send_reasoning = true;

    let mut assistant = Message::assistant("thinking out");
    assistant.reasoning = Some("hidden-r".into());
    assistant.tool_calls = vec![ToolCall { id: "call-1".into(), name: "read".into(), arguments: json!({"p": 1}) }];
    let mut tool_img = Message::tool_result("call-1", "ok");
    tool_img.parts.push(Part::Image { media_type: "image/png".into(), data: "AAAA".into(), name: None });
    let tool_empty = Message::tool_result("call-2", "");
    let mut req = request("deepseek-v3");
    req.reasoning_effort = ReasoningEffort::Medium;
    req.messages = vec![Message::user("q"), assistant, tool_img, tool_empty, Message::user("next")];

    let seen = capture(&adapter, &p, req).await;
    assert!(seen.request_line.starts_with("POST /chat/completions "));
    let body = &seen.body;
    assert_eq!(body["thinking"], json!({"type": "enabled"}));
    assert_eq!(body["reasoning_effort"], "high", "DeepSeek Medium 映射成 high");
    assert_eq!(body["max_completion_tokens"], 256);
    assert!(body.get("max_tokens").is_none() && body.get("stream_options").is_none());

    let msgs = body["messages"].as_array().unwrap();
    let tool_positions: Vec<usize> =
        msgs.iter().enumerate().filter(|(_, m)| m["role"] == "tool").map(|(i, _)| i).collect();
    assert_eq!(tool_positions.len(), 2);
    assert_eq!(tool_positions[1], tool_positions[0] + 1);
    assert!(msgs[tool_positions[1]]["content"].as_str().is_some_and(|s| !s.is_empty()));
    let img_msg = &msgs[tool_positions[1] + 1];
    assert_eq!(img_msg["role"], "user");
    assert_eq!(img_msg["content"][0]["type"], "text");
    assert_eq!(img_msg["content"][1]["image_url"]["url"], "data:image/png;base64,AAAA");
    assert_eq!(msgs[tool_positions[1] + 2]["content"], "next");
    assert!(msgs.iter().any(|m| m["reasoning_content"] == "hidden-r"));

    let mut req_off = request("deepseek-v3");
    req_off.reasoning_effort = ReasoningEffort::Off;
    req_off.messages = vec![Message::assistant("no img")];
    let seen_off = capture(&adapter, &p, req_off).await;
    assert_eq!(seen_off.body["thinking"], json!({"type": "disabled"}));
    assert!(seen_off.body.get("reasoning_effort").is_none());
}

#[tokio::test]
async fn 模型列表接口_responses过滤非文本与chat错误处理() {
    let (_tmp, cfg) = config_store("list-models");
    let resp = OpenAiResponses::new(cfg.clone());
    let fake = serve(vec![Reply::json(
        200,
        &json!({"data": [
            {"id": "text-embedding-3-large"},
            {"id": "whisper-1"},
            {"id": "tts-1"},
            {"id": "dall-e-3"},
            {"id": "gpt-image-1"},
            {"id": "gpt-4o-realtime-preview"},
            {"id": "sora-1"},
            {"id": "davinci-002"},
            {"id": "whisper-transcribe"},
            {"id": "gpt-4o"}
        ]}),
    )])
    .await;
    let models = resp.list_models(&provider("openai-responses", &fake.url())).await.unwrap();
    assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["gpt-4o"]);
    assert!(models[0].context_window.is_some(), "Responses 列表用 guess=true 补上下文");

    let chat = OpenAiChat::new(cfg.clone());
    let bad = serve(vec![Reply::raw(200, "application/json", "not json")]).await;
    assert!(matches!(chat.list_models(&provider("openai-chat", &bad.url())).await, Err(LlmError::Protocol(_))));
    let denied = serve(vec![Reply::json(500, &json!({"error": {"message": "boom"}}))]).await;
    assert!(matches!(
        chat.list_models(&provider("openai-chat", &denied.url())).await,
        Err(LlmError::Server { status: 500, .. })
    ));
}

#[tokio::test]
async fn anthropic模型列表解析能力与思考档位() {
    let (_tmp, cfg) = config_store("ant-models");
    let adapter = Anthropic::new(cfg);
    let fake = serve(vec![Reply::json(
        200,
        &json!({"data": [
            {
                "id": "claude-x",
                "display_name": "Claude X",
                "max_input_tokens": 500_000,
                "max_tokens": 8192,
                "capabilities": {
                    "image_input": {"supported": true},
                    "thinking": {"supported": true},
                    "effort": {"low": true, "high": {"supported": true}, "max": false}
                }
            },
            {"id": "plain", "max_tokens": 0}
        ]}),
    )])
    .await;
    let p = provider("anthropic", &format!("{}/v1", fake.url()));
    let models = adapter.list_models(&p).await.unwrap();
    assert!(fake.seen()[0].request_line.starts_with("GET /v1/models?limit=1000 "));
    assert_eq!(models.len(), 2);
    let c = &models[0];
    assert_eq!(c.name.as_deref(), Some("Claude X"));
    assert_eq!(c.context_window, Some(500_000));
    assert_eq!(c.listed_max_output_tokens, Some(8192));
    assert!(c.images && c.reasoning);
    assert_eq!(c.reasoning_efforts, [ReasoningEffort::Off, ReasoningEffort::Low, ReasoningEffort::High]);
    assert_eq!(models[1].listed_max_output_tokens, None);
}

#[tokio::test]
async fn responses原生压缩支持严格匹配官方地址且不联网回退() {
    let (_tmp, cfg) = config_store("compact-url");
    cfg.update(|c| c.native_compaction_models.push(ModelRef::new("p1", "m"))).unwrap();
    let adapter = OpenAiResponses::new(cfg);
    let ok = provider("openai-responses", "https://api.openai.com/v1");
    assert!(adapter.supports_native_compaction(&ok, "m"));
    let ok_slash = provider("openai-responses", "https://api.openai.com/v1/");
    assert!(adapter.supports_native_compaction(&ok_slash, "m"));

    for bad in [
        "http://api.openai.com/v1",
        "https://api.openai.com:8443/v1",
        "https://api.openai.com/v1beta",
        "https://api.openai.com/v1?x=1",
        "https://api.openai.com/v1#frag",
        "https://api.openai.com.evil.example/v1",
    ] {
        let p = provider("openai-responses", bad);
        assert!(!adapter.supports_native_compaction(&p, "m"), "{bad}");
    }
    assert!(!adapter.supports_native_compaction(&ok, "other-model"));

    let local_bad = provider("openai-responses", "http://127.0.0.1:9/v1");
    let err = adapter.native_compaction_stream(&local_bad, request("m")).await.err();
    assert!(matches!(err, Some(LlmError::Config(_))));
}

#[tokio::test]
async fn responses思考摘要被拒自动重试并记忆后续不带() {
    let (_tmp, cfg) = config_store("resp-summary");
    let adapter = OpenAiResponses::new(cfg);
    let done_sse = sse_of(&[
        json!({"type": "response.completed", "response": {"usage": {"input_tokens": 2, "output_tokens": 1}}}),
    ]);
    let fake = serve(vec![
        Reply::json(400, &json!({"error": {"message": "Unsupported parameter: reasoning.summary"}})),
        Reply::sse(done_sse.clone()),
        Reply::sse(done_sse),
    ])
    .await;
    let mut p = provider("openai-responses", &fake.url());
    p.models = vec![serde_json::from_value(json!({"id": "m", "reasoning": true})).unwrap()];
    let mut req = request("m");
    req.reasoning_effort = ReasoningEffort::High;

    let first = run_stream(&adapter, &p, req.clone()).await.unwrap();
    assert!(first.error.is_none() && first.finish() == [FinishReason::Stop]);
    let seen = fake.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body["reasoning"]["summary"], "auto");
    assert_eq!(seen[1].body["reasoning"]["summary"], Value::Null);
    assert_eq!(seen[1].body["reasoning"]["effort"], "high");
    assert!(seen[1].body["reasoning"].get("summary").is_none());
    assert_eq!(seen[1].body["include"], json!(["reasoning.encrypted_content"]));

    let second = run_stream(&adapter, &p, req).await.unwrap();
    assert!(second.error.is_none());
    let seen = fake.seen();
    assert_eq!(seen.len(), 3, "后续请求直接不带 summary");
    assert!(seen[2].body["reasoning"].get("summary").is_none());
}

#[tokio::test]
async fn responses流_推理摘要分段与加密项与消息项回传顺序与用量细节() {
    let (_tmp, cfg) = config_store("resp-stream1");
    let adapter = OpenAiResponses::new(cfg);
    let body = sse_of(&[
        json!({"type": "response.reasoning_summary_part.added", "output_index": 0, "summary_index": 0}),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "s1"}),
        json!({"type": "response.reasoning_summary_part.added", "output_index": 0, "summary_index": 1}),
        json!({"type": "response.reasoning_summary_text.delta", "output_index": 0, "delta": "s2"}),
        json!({"type": "response.reasoning_summary_part.added", "output_index": 0, "summary_index": 1}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "reasoning", "encrypted_content": "ENC", "summary": []}}),
        json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "message", "content": [{"type": "output_text", "text": "答"}]}}),
        json!({"type": "response.completed", "response": {"usage": {
            "input_tokens": 10, "output_tokens": 4,
            "input_tokens_details": {"cached_tokens": 6},
            "output_tokens_details": {"reasoning_tokens": 2}
        }}}),
    ]);
    let fake = serve(vec![Reply::sse(body)]).await;
    let out = run_stream(&adapter, &provider("openai-responses", &fake.url()), request("m")).await.unwrap();
    assert!(out.error.is_none());
    assert_eq!(out.reasoning(), "s1\n\ns2");
    let pd = out.provider_data();
    assert_eq!(pd.len(), 1);
    assert_eq!(pd[0]["protocol"], "openai-responses");
    assert_eq!(pd[0]["items"][0]["encrypted_content"], "ENC");
    assert_eq!(pd[0]["items"][1]["type"], "message");
    assert_eq!(out.finish(), [FinishReason::Stop]);
    let u = out.usages()[0];
    assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens, u.reasoning_tokens), (10, 4, 6, 2));
    assert_eq!(u.cache_read_reported, Some(true));

    let pos = |f: fn(&StreamChunk) -> bool| out.chunks.iter().position(f).unwrap();
    let pd_i = pos(|c| matches!(c, StreamChunk::ProviderData(_)));
    let u_i = pos(|c| matches!(c, StreamChunk::Usage(_)));
    let f_i = pos(|c| matches!(c, StreamChunk::Finish(_)));
    assert!(pd_i < u_i && u_i < f_i);
}

#[tokio::test]
async fn responses流_工具无added补齐与未知下标增量丢弃与incomplete原因() {
    let (_tmp, cfg) = config_store("resp-tools");
    let adapter = OpenAiResponses::new(cfg);

    let body = sse_of(&[
        json!({"type": "response.function_call_arguments.delta", "output_index": 9, "delta": "orphan"}),
        json!({"type": "response.output_item.done", "output_index": 9, "item": {"type": "function_call", "call_id": "c9", "name": "f", "arguments": ""}}),
        json!({"type": "response.completed", "response": {}}),
    ]);
    let fake = serve(vec![Reply::sse(body)]).await;
    let out = run_stream(&adapter, &provider("openai-responses", &fake.url()), request("m")).await.unwrap();
    assert!(out.error.is_none());
    assert_eq!(out.deltas().len(), 2, "未知下标的 delta 丢弃，done 补一次 start 和一次空参数");
    assert_eq!(out.tool_args(0), "{}");
    assert_eq!(out.finish(), [FinishReason::ToolCalls]);
    assert!(out.provider_data().is_empty(), "没有加密推理项不发 ProviderData");

    for (reason, expected) in
        [("content_filter", FinishReason::ContentFilter), ("max_output_tokens", FinishReason::Length)]
    {
        let body = sse_of(&[
            json!({"type": "response.refusal.delta", "delta": "拒"}),
            json!({"type": "response.output_text.delta", "delta": "答"}),
            json!({"type": "response.incomplete", "response": {"incomplete_details": {"reason": reason}}}),
        ]);
        let fake = serve(vec![Reply::sse(body)]).await;
        let out = run_stream(&adapter, &provider("openai-responses", &fake.url()), request("m")).await.unwrap();
        assert!(out.error.is_none());
        assert_eq!(out.text(), "拒答");
        assert_eq!(out.finish(), [expected]);
    }

    let no_detail = sse_of(&[json!({"type": "response.incomplete", "response": {}})]);
    let fake = serve(vec![Reply::sse(no_detail)]).await;
    let out = run_stream(&adapter, &provider("openai-responses", &fake.url()), request("m")).await.unwrap();
    assert_eq!(out.finish(), [FinishReason::Length]);
}

#[tokio::test]
async fn responses流_错误事件分类表与done默认结束() {
    let (_tmp, cfg) = config_store("resp-err");
    let adapter = OpenAiResponses::new(cfg);
    let cases: Vec<(Value, u8)> = vec![
        (
            json!({"type": "response.failed", "response": {"error": {"code": "context_length_exceeded", "message": "too long"}}}),
            2,
        ),
        (json!({"type": "error", "code": "rate_limit_exceeded", "message": "slow"}), 3),
        (json!({"type": "error", "error": {"code": "insufficient_quota", "message": "no money"}}), 1),
        (json!({"type": "error", "code": "invalid_api_key", "message": "bad key"}), 4),
        (
            json!({"type": "response.failed", "response": {"error": {"code": "service_unavailable", "message": "down"}}}),
            5,
        ),
        (json!({"type": "error", "code": "invalid_request_error", "message": "maximum context length exceeded"}), 2),
        (json!({"type": "error", "code": "other_code", "message": "context window full"}), 2),
        (json!({"type": "error", "code": "other_code", "message": "weird"}), 5),
    ];
    for (ev, kind) in cases {
        let fake = serve(vec![Reply::sse(sse_of(&[ev]))]).await;
        let out = run_stream(&adapter, &provider("openai-responses", &fake.url()), request("m")).await.unwrap();
        assert!(out.finish().is_empty());
        match kind {
            1 => assert!(matches!(out.error, Some(LlmError::BadRequest { status: 429, .. })), "{:?}", out.error),
            2 => assert!(matches!(out.error, Some(LlmError::ContextOverflow(_))), "{:?}", out.error),
            3 => assert!(matches!(out.error, Some(LlmError::RateLimit { .. })), "{:?}", out.error),
            4 => assert!(matches!(out.error, Some(LlmError::Auth(_))), "{:?}", out.error),
            5 => assert!(matches!(out.error, Some(LlmError::Server { .. })), "{:?}", out.error),
            _ => unreachable!(),
        }
    }

    let fake = serve(vec![Reply::sse("data: [DONE]\n\ndata: {bad\n\n")]).await;
    let out = run_stream(&adapter, &provider("openai-responses", &fake.url()), request("m")).await.unwrap();
    assert!(out.error.is_none() && out.finish() == [FinishReason::Stop]);
}

#[tokio::test]
async fn anthropic请求_端点认证与思考预算与温度互斥与adaptive() {
    let (_tmp, cfg) = config_store("ant-body1");
    let adapter = Anthropic::new(cfg);

    let mut p = provider("anthropic", "http://127.0.0.1:1");
    p.models = vec![serde_json::from_value(json!({"id": "m", "reasoning": true})).unwrap()];
    let mut r = request("m");
    r.max_tokens = Some(1500);
    r.temperature = Some(0.4);
    r.reasoning_effort = ReasoningEffort::Low;
    let fake = serve(vec![Reply::json(400, &json!({"error": {"message": "stop"}}))]).await;
    p.base_url = fake.url();
    let seen = capture(&adapter, &p, r).await;
    assert!(seen.request_line.starts_with("POST /v1/messages "));
    assert!(
        seen.headers.contains("x-api-key: sk-test-fake") && seen.headers.contains("authorization: bearer sk-test-fake")
    );
    assert!(seen.headers.contains("anthropic-version: 2023-06-01"));
    assert_eq!(seen.body["max_tokens"], 1500);
    assert!(seen.body.get("thinking").is_none(), "预算不足 1024 不开思考");
    assert!((seen.body["temperature"].as_f64().unwrap() - 0.4).abs() < 1e-6);

    let mut r2 = request("m");
    r2.max_tokens = Some(4000);
    r2.temperature = Some(0.4);
    r2.reasoning_effort = ReasoningEffort::Low;
    let seen2 = capture_base(&adapter, &p, r2, "/v1").await;
    assert!(seen2.request_line.starts_with("POST /v1/messages "), "base 已带 /v1 不重复拼");
    assert_eq!(seen2.body["thinking"], json!({"type": "enabled", "budget_tokens": 2048}));
    assert!(seen2.body.get("temperature").is_none(), "开思考不带温度");

    let mut p_ad = provider("anthropic", "http://127.0.0.1:1");
    p_ad.models = vec![serde_json::from_value(json!({"id": "claude-sonnet-4-6", "reasoning": true})).unwrap()];
    let fake3 = serve(vec![Reply::json(400, &json!({"error": {"message": "stop"}}))]).await;
    p_ad.base_url = fake3.url();
    let mut r3 = request("claude-sonnet-4-6");
    r3.reasoning_effort = ReasoningEffort::Medium;
    let seen3 = capture(&adapter, &p_ad, r3).await;
    assert_eq!(seen3.body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(seen3.body["output_config"], json!({"effort": "medium"}));
}

#[tokio::test]
async fn anthropic请求_缓存拆分与can_think与安全id与结果排序() {
    let (_tmp, cfg) = config_store("ant-body2");
    let adapter = Anthropic::new(cfg);
    let mut p = provider("anthropic", "http://127.0.0.1:1");
    p.quirks.anthropic_cache_ttl_1h = true;

    let fake = serve(vec![Reply::json(400, &json!({"error": {"message": "stop"}}))]).await;
    p.base_url = fake.url();
    let mut r_bad = request("m");
    r_bad.system = "中文内容abc".into();
    r_bad.cache_hint = CacheHint::SystemPrefix(1);
    let seen_bad = capture(&adapter, &p, r_bad).await;
    assert_eq!(seen_bad.body["system"].as_array().unwrap().len(), 1, "切在非 UTF-8 边界不拆");

    let mut r_split = request("m");
    r_split.system = "STABLE-DYNAMIC".into();
    r_split.cache_hint = CacheHint::SystemPrefix(6);
    r_split.messages = vec![];
    let seen_split = capture(&adapter, &p, r_split).await;
    let sys = seen_split.body["system"].as_array().unwrap();
    assert_eq!(sys.len(), 2);
    assert_eq!(sys[0]["cache_control"]["ttl"], "1h");
    assert_eq!(sys[1]["cache_control"]["type"], "ephemeral");
    assert!(sys[1]["cache_control"].get("ttl").is_none(), "动态尾部固定 5m 不带 ttl");

    let mut asst = Message::assistant("");
    asst.tool_calls =
        vec![ToolCall { id: "call.1:x".into(), name: "read".into(), arguments: Value::String("bad json".into()) }];
    let mut r = request("m");
    r.max_tokens = Some(8000);
    r.reasoning_effort = ReasoningEffort::Low;
    r.temperature = Some(0.2);
    r.messages = vec![Message::user("开始"), asst.clone(), Message::tool_result("call.1:x", "")];
    p.models = vec![serde_json::from_value(json!({"id": "m", "reasoning": true})).unwrap()];
    let seen_no_think = capture(&adapter, &p, r.clone()).await;
    assert!(seen_no_think.body.get("thinking").is_none(), "当前轮工具调用缺思考签名不开思考");
    assert!(seen_no_think.body.get("temperature").is_some());

    let mut asst_with_think = asst.clone();
    asst_with_think.provider_data = Some(json!({
        "protocol": "anthropic", "model": "m",
        "thinking": [{"type": "thinking", "thinking": "prev", "signature": "S"}]
    }));
    r.messages = vec![Message::user("开始"), asst_with_think, Message::tool_result("call.1:x", "")];
    let seen_think = capture(&adapter, &p, r).await;
    assert!(seen_think.body.get("thinking").is_some());
    let a_blocks =
        seen_think.body["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap()["content"]
            .as_array()
            .unwrap();
    assert_eq!(a_blocks[0]["type"], "thinking");
    let tool_use = a_blocks.iter().find(|b| b["type"] == "tool_use").unwrap();
    assert_eq!(tool_use["id"], "call_1_x");
    assert_eq!(tool_use["input"], json!({}));

    let mut r_order = request("m");
    r_order.messages = vec![Message::user("追加文本"), Message::tool_result("call.1:x", "")];
    let seen_order = capture(&adapter, &p, r_order).await;
    let u_blocks = seen_order.body["messages"][0]["content"].as_array().unwrap();
    assert_eq!(u_blocks.len(), 2);
    assert_eq!(u_blocks[0]["type"], "tool_result", "同一用户消息里 tool_result 排在文字前");
    assert_eq!(u_blocks[0]["tool_use_id"], "call_1_x");
    assert_eq!(u_blocks[1]["type"], "text");

    let mut r_new_turn = request("m");
    r_new_turn.max_tokens = Some(8000);
    r_new_turn.reasoning_effort = ReasoningEffort::Low;
    r_new_turn.messages =
        vec![Message::user("开始"), asst, Message::tool_result("call.1:x", ""), Message::user("新一轮")];
    let seen_new_turn = capture(&adapter, &p, r_new_turn).await;
    assert!(seen_new_turn.body.get("thinking").is_some(), "新用户消息后旧工具轮缺签名不挡思考");
}

#[tokio::test]
async fn anthropic流_签名思考块回传与无签名丢弃与工具参数() {
    let (_tmp, cfg) = config_store("ant-stream1");
    let adapter = Anthropic::new(cfg);
    let body = sse_of(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "cache_read_input_tokens": 4, "cache_creation_input_tokens": 2}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "t1"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "t2"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "thinking", "thinking": "u"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "content_block_start", "index": 2, "content_block": {"type": "redacted_thinking", "data": "RED"}}),
        json!({"type": "content_block_stop", "index": 2}),
        json!({"type": "content_block_start", "index": 3, "content_block": {"type": "tool_use", "id": "t1", "name": "read", "input": {"a": 1}}}),
        json!({"type": "content_block_stop", "index": 3}),
        json!({"type": "content_block_start", "index": 4, "content_block": {"type": "tool_use", "id": "t2", "name": "noop", "input": {}}}),
        json!({"type": "content_block_stop", "index": 4}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 7}}),
        json!({"type": "message_stop"}),
    ]);
    let mut p = provider("anthropic", "http://127.0.0.1:1");
    p.models = vec![serde_json::from_value(json!({"id": "m", "reasoning": true})).unwrap()];
    let mut r = request("m");
    r.max_tokens = Some(8000);
    r.reasoning_effort = ReasoningEffort::Low;

    let fake = serve(vec![Reply::sse(body.clone())]).await;
    p.base_url = fake.url();
    let out = run_stream(&adapter, &p, r.clone()).await.unwrap();
    assert!(out.error.is_none());
    assert_eq!(out.reasoning(), "t1t2u");
    assert_eq!(out.tool_args(0), "{\"a\":1}");
    assert_eq!(out.tool_args(1), "{}");
    let pd = out.provider_data();
    assert_eq!(pd.len(), 1);
    let th = pd[0]["thinking"].as_array().unwrap();
    assert_eq!(th.len(), 2, "无签名思考块不回传");
    assert_eq!(th[0], json!({"type": "thinking", "thinking": "t1t2", "signature": "SIG"}));
    assert_eq!(th[1]["type"], "redacted_thinking");
    let u = out.usages()[0];
    assert_eq!((u.input_tokens, u.output_tokens, u.cache_read_tokens, u.cache_write_tokens), (16, 7, 4, 2));
    assert_eq!(u.cache_read_reported, Some(true));
    assert_eq!(out.finish(), [FinishReason::ToolCalls]);

    r.reasoning_effort = ReasoningEffort::Off;
    let fake2 = serve(vec![Reply::sse(body)]).await;
    p.base_url = fake2.url();
    let off = run_stream(&adapter, &p, r).await.unwrap();
    assert!(off.error.is_none() && off.provider_data().is_empty());
    assert_eq!(off.reasoning(), "t1t2u", "思考文字照常流式展示");

    let only_out_usage = sse_of(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}}),
        json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 1}}),
        json!({"type": "message_stop"}),
    ]);
    let fake3 = serve(vec![Reply::sse(only_out_usage)]).await;
    p.base_url = fake3.url();
    let out3 = run_stream(&adapter, &p, request("m")).await.unwrap();
    assert_eq!(out3.usages()[0].cache_read_reported, None);
}

#[tokio::test]
async fn anthropic流_错误事件分类与stop_reason映射与无message_stop收尾() {
    let (_tmp, cfg) = config_store("ant-stream2");
    let adapter = Anthropic::new(cfg);
    let err_cases: Vec<(Value, u8)> = vec![
        (json!({"type": "overloaded_error", "message": "busy"}), 1),
        (json!({"type": "rate_limit_error", "message": "limit"}), 2),
        (json!({"type": "authentication_error", "message": "auth"}), 3),
        (json!({"type": "permission_error", "message": "perm"}), 3),
        (json!({"type": "invalid_request_error", "message": "context length exceeded"}), 4),
        (json!({"type": "not_found_error", "message": "no model"}), 5),
        (json!({"type": "mystery_error", "message": "?" }), 6),
    ];
    for (err_obj, kind) in err_cases {
        let body = sse_of(&[json!({"type": "error", "error": err_obj})]);
        let fake = serve(vec![Reply::sse(body)]).await;
        let out = run_stream(&adapter, &provider("anthropic", &fake.url()), request("m")).await.unwrap();
        match kind {
            1 => assert!(matches!(out.error, Some(LlmError::Server { status: 529, .. })), "{:?}", out.error),
            2 => assert!(matches!(out.error, Some(LlmError::RateLimit { .. })), "{:?}", out.error),
            3 => assert!(matches!(out.error, Some(LlmError::Auth(_))), "{:?}", out.error),
            4 => assert!(matches!(out.error, Some(LlmError::ContextOverflow(_))), "{:?}", out.error),
            5 => assert!(matches!(out.error, Some(LlmError::BadRequest { status: 400, .. })), "{:?}", out.error),
            6 => assert!(matches!(out.error, Some(LlmError::Server { status: 500, .. })), "{:?}", out.error),
            _ => unreachable!(),
        }
    }

    for (stop, expected) in [
        ("model_context_window_exceeded", Some(FinishReason::Length)),
        ("refusal", Some(FinishReason::ContentFilter)),
        ("pause_turn", Some(FinishReason::Stop)),
        ("custom_stop", None),
    ] {
        let body = sse_of(&[json!({"type": "message_delta", "delta": {"stop_reason": stop}})]);
        let fake = serve(vec![Reply::sse(body)]).await;
        let out = run_stream(&adapter, &provider("anthropic", &fake.url()), request("m")).await.unwrap();
        if let Some(f) = expected {
            assert!(out.error.is_none() && out.finish() == [f], "无 message_stop 但有结束原因应完整收尾: {stop}");
        } else {
            assert!(matches!(out.error, Some(LlmError::Server { status: 503, .. })) && out.finish().is_empty());
        }
    }
}

#[tokio::test]
async fn gemini模型列表分页过滤与五页上限() {
    let (_tmp, cfg) = config_store("gem-list");
    let adapter = Gemini::new(cfg);
    let fake = serve(vec![
        Reply::json(200, &json!({
            "models": [
                {"name": "models/b-model", "supportedGenerationMethods": ["generateContent"], "inputTokenLimit": 100, "supportedThinkingLevels": ["high", "low", "minimal", "bogus"]},
                {"name": "models/embed-1", "supportedGenerationMethods": ["embedContent"]},
                {"name": "models/imagen-3"},
                {"name": "models/gemini-live-x"},
                {"name": "models/gemini-tts-y"}
            ],
            "nextPageToken": "t+/中"
        })),
        Reply::json(200, &json!({"models": [{"name": "models/a-model"}]})),
    ])
    .await;
    let models = adapter.list_models(&provider("gemini", &fake.url())).await.unwrap();
    assert_eq!(models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["a-model", "b-model"]);
    assert_eq!(models[1].context_window, Some(100));
    assert_eq!(models[1].reasoning_efforts, [ReasoningEffort::Low, ReasoningEffort::High]);
    let seen = fake.seen();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].request_line.contains("pageToken=t%2B%2F%E4%B8%AD"), "{}", seen[1].request_line);

    let page_with_more = || Reply::json(200, &json!({"models": [{"name": "models/m"}], "nextPageToken": "more"}));
    let fake5 = serve((0..6).map(|_| page_with_more()).collect()).await;
    let models5 = adapter.list_models(&provider("gemini", &fake5.url())).await.unwrap();
    assert_eq!(models5.len(), 5);
    assert_eq!(fake5.seen().len(), 5, "最多翻 5 页");
}

#[tokio::test]
async fn gemini请求_url编码与schema清理与工具id规则() {
    let (_tmp, cfg) = config_store("gem-body1");
    let adapter = Gemini::new(cfg);
    let p = provider("gemini", "http://127.0.0.1:1/v1beta");

    let mut r = request("models/组/a+b");
    r.tools = vec![
        ToolSchema {
            name: "complex".into(),
            description: "d".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "s": {"type": ["string", "null"], "enum": ["a", 1, true], "format": "email", "minimum": 5},
                    "n": {"type": "integer", "format": "int64", "minimum": 1, "maximum": 9},
                    "arr": {"type": "array", "minItems": 1},
                    "choice": {"anyOf": [{"type": "string"}, {"type": "integer"}], "type": "object"},
                    "unt": {"description": "no type"}
                },
                "required": ["s", "missing"]
            }),
        },
        ToolSchema {
            name: "empty".into(),
            description: "e".into(),
            parameters: json!({"type": "object", "properties": {}}),
        },
    ];
    let mut asst = Message::assistant("");
    asst.tool_calls = vec![
        ToolCall { id: "gcall_1".into(), name: "f1".into(), arguments: Value::String("bad".into()) },
        ToolCall { id: "srv9".into(), name: "f2".into(), arguments: json!({}) },
    ];
    r.model = "gemini-3-pro".into();
    r.messages = vec![asst, Message::tool_result("gcall_1", "out1"), Message::tool_result("srv9", "out2")];
    let seen = capture(&adapter, &p, r).await;
    assert!(
        seen.request_line.starts_with("POST /models/gemini-3-pro:streamGenerateContent?alt=sse "),
        "{}",
        seen.request_line
    );
    assert!(seen.headers.contains("x-goog-api-key: sk-test-fake"));

    let decls = seen.body["tools"][0]["functionDeclarations"].as_array().unwrap();
    let params = &decls[0]["parameters"];
    assert_eq!(params["properties"]["s"]["type"], "string");
    assert_eq!(params["properties"]["s"]["nullable"], true);
    assert_eq!(params["properties"]["s"]["enum"], json!(["a", "1", "true"]));
    assert!(params["properties"]["s"].get("format").is_none() && params["properties"]["s"].get("minimum").is_none());
    assert_eq!(params["properties"]["n"]["format"], "int64");
    assert_eq!(params["properties"]["n"]["minimum"], 1);
    assert_eq!(params["properties"]["arr"]["items"], json!({"type": "string"}));
    assert!(params["properties"]["choice"].get("type").is_none());
    assert_eq!(params["properties"]["choice"]["anyOf"].as_array().unwrap().len(), 2);
    assert!(params["properties"]["unt"].get("type").is_none());
    assert_eq!(params["required"], json!(["s"]));
    assert!(decls[1].get("parameters").is_none(), "空 properties 不带 parameters");

    let contents = seen.body["contents"].as_array().unwrap();
    let model_parts = contents.iter().find(|c| c["role"] == "model").unwrap()["parts"].as_array().unwrap();
    let fc: Vec<&Value> = model_parts.iter().filter(|p| p.get("functionCall").is_some()).collect();
    assert!(fc[0]["functionCall"].get("id").is_none());
    assert_eq!(fc[0]["thoughtSignature"], "skip_thought_signature_validator");
    assert!(fc[1].get("thoughtSignature").is_none());
    assert_eq!(fc[1]["functionCall"]["id"], "srv9");

    let mut r2 = request("models/组/a+b");
    r2.messages = vec![];
    let seen2 = capture(&adapter, &p, r2).await;
    assert!(
        seen2.request_line.contains("/models/%E7%BB%84%2Fa%2Bb:streamGenerateContent?alt=sse"),
        "{}",
        seen2.request_line
    );

    let mut tool_only_msgs = vec![
        Message::tool_result("gcall_1", "a"),
        Message::tool_result("srv9", "b"),
        Message::tool_result("orphan", "c"),
    ];
    tool_only_msgs.push(Message::user("end"));
    let mut r3 = request("m");
    r3.messages = tool_only_msgs;
    let seen3 = capture(&adapter, &p, r3).await;
    let contents3 = seen3.body["contents"].as_array().unwrap();
    let frs: Vec<&Value> = contents3
        .iter()
        .flat_map(|c| c["parts"].as_array().unwrap().iter())
        .filter(|p| p.get("functionResponse").is_some())
        .map(|p| &p["functionResponse"])
        .collect();
    assert_eq!(frs.len(), 3);
    assert_eq!(frs[0]["name"], "tool", "找不到函数名时回退 tool");
    assert!(frs[0].get("id").is_none(), "gcall_ 前缀不回传 id");
    assert_eq!(frs[1]["name"], "tool");
    assert_eq!(frs[1]["id"], "srv9");
    assert_eq!(frs[2]["name"], "tool");
}

#[tokio::test]
async fn gemini历史工具函数名映射回传() {
    let (_tmp, cfg) = config_store("gem-body2");
    let adapter = Gemini::new(cfg);
    let p = provider("gemini", "http://127.0.0.1:1");
    let mut asst = Message::assistant("");
    asst.tool_calls = vec![ToolCall { id: "srv9".into(), name: "lookup".into(), arguments: json!({}) }];
    let mut r = request("m");
    r.messages = vec![asst, Message::tool_result("srv9", "found")];
    let seen = capture(&adapter, &p, r).await;
    let contents = seen.body["contents"].as_array().unwrap();
    let fr = contents
        .iter()
        .flat_map(|c| c["parts"].as_array().unwrap().iter())
        .find(|p| p.get("functionResponse").is_some())
        .unwrap();
    assert_eq!(fr["functionResponse"]["name"], "lookup");
    assert_eq!(fr["functionResponse"]["id"], "srv9");
}

#[tokio::test]
async fn gemini请求_思考预算与thinkinglevel差异() {
    let (_tmp, cfg) = config_store("gem-think");
    let adapter = Gemini::new(cfg);
    let cases = [
        ("gemini-3-pro", ReasoningEffort::Off, json!({"includeThoughts": false, "thinkingLevel": "low"})),
        ("gemini-3-flash", ReasoningEffort::Off, json!({"includeThoughts": false, "thinkingLevel": "minimal"})),
        ("gemini-3-flash", ReasoningEffort::XHigh, json!({"includeThoughts": true, "thinkingLevel": "xhigh"})),
        ("gemini-2.5-pro", ReasoningEffort::Off, json!({"includeThoughts": false, "thinkingBudget": 128})),
        ("gemini-2.5-flash", ReasoningEffort::Max, json!({"includeThoughts": true, "thinkingBudget": 24576})),
    ];
    for (model, effort, expected) in cases {
        let mut p = provider("gemini", "http://127.0.0.1:1");
        p.models = vec![serde_json::from_value(json!({"id": model, "reasoning": true})).unwrap()];
        let mut r = request(model);
        r.reasoning_effort = effort;
        r.temperature = Some(0.5);
        let seen = capture(&adapter, &p, r).await;
        assert_eq!(seen.body["generationConfig"]["thinkingConfig"], expected, "{model} {effort:?}");
        assert!((seen.body["generationConfig"]["temperature"].as_f64().unwrap() - 0.5).abs() < 1e-6);
    }

    let mut p2 = provider("gemini", "http://127.0.0.1:1");
    p2.models = vec![serde_json::from_value(json!({"id": "plain", "reasoning": false})).unwrap()];
    let mut r2 = request("plain");
    r2.temperature = Some(0.3);
    let seen2 = capture(&adapter, &p2, r2).await;
    assert!(seen2.body["generationConfig"].get("thinkingConfig").is_none());
    assert!((seen2.body["generationConfig"]["temperature"].as_f64().unwrap() - 0.3).abs() < 1e-6);
}

#[tokio::test]
async fn gemini错误_429retrydelay与流内错误与安全拦截() {
    let (_tmp, cfg) = config_store("gem-err");
    let adapter = Gemini::new(cfg);

    let fake = serve(vec![Reply::json(
        429,
        &json!({"error": {"code": 429, "message": "exhausted", "details": [{"retryDelay": "34.5s"}]}}),
    )])
    .await;
    let err = adapter.stream(&provider("gemini", &fake.url()), request("m")).await.err().expect("expected rate limit");
    assert!(matches!(err, LlmError::RateLimit { .. }));
    assert_eq!(err.retry_after().map(|d| d.as_secs_f64()), Some(34.5));

    let fake_h = serve(vec![
        Reply::json(429, &json!({"error": {"message": "m", "details": [{"retryDelay": "9s"}]}}))
            .with_header("retry-after", "7"),
    ])
    .await;
    let err_h =
        adapter.stream(&provider("gemini", &fake_h.url()), request("m")).await.err().expect("expected rate limit");
    assert_eq!(err_h.retry_after(), Some(Duration::from_secs(7)));

    let fake_clamp =
        serve(vec![Reply::json(429, &json!({"error": {"message": "m", "details": [{"retryDelay": "500s"}]}}))]).await;
    let err_c =
        adapter.stream(&provider("gemini", &fake_clamp.url()), request("m")).await.err().expect("expected rate limit");
    assert_eq!(err_c.retry_after(), Some(Duration::from_secs(120)));

    let fake_arr = serve(vec![Reply::raw(
        429,
        "application/json",
        r#"[{"error":{"code":429,"message":"arr-msg","details":[{"retryDelay":"2s"}]}}]"#,
    )])
    .await;
    let err_arr =
        adapter.stream(&provider("gemini", &fake_arr.url()), request("m")).await.err().expect("expected rate limit");
    assert!(err_arr.to_string().contains("arr-msg") && err_arr.retry_after() == Some(Duration::from_secs(2)));

    let fake_neg =
        serve(vec![Reply::json(429, &json!({"error": {"message": "m", "details": [{"retryDelay": "-2s"}]}}))]).await;
    let err_neg =
        adapter.stream(&provider("gemini", &fake_neg.url()), request("m")).await.err().expect("expected rate limit");
    assert!(matches!(err_neg, LlmError::RateLimit { retry_after: None, .. }));

    let fake_in_rate = serve(vec![Reply::sse(concat!(
        r#"data: [{"error":{"code":429,"message":"in-stream","details":[{"retryDelay":"3s"}]}}]"#,
        "\n\n"
    ))])
    .await;
    let out_rate = run_stream(&adapter, &provider("gemini", &fake_in_rate.url()), request("m")).await.unwrap();
    assert!(matches!(out_rate.error, Some(LlmError::RateLimit { .. })), "{:?}", out_rate.error);
    assert!(
        matches!(out_rate.error, Some(LlmError::RateLimit { retry_after, .. }) if retry_after == Some(Duration::from_secs(3)))
    );

    let fake_in_ctx =
        serve(vec![Reply::sse("data: {\"error\":{\"code\":400,\"message\":\"too many tokens\"}}\n\n")]).await;
    let out_ctx = run_stream(&adapter, &provider("gemini", &fake_in_ctx.url()), request("m")).await.unwrap();
    assert!(matches!(out_ctx.error, Some(LlmError::ContextOverflow(_))));

    let fake_block =
        serve(vec![Reply::sse("data: {\"promptFeedback\":{\"blockReason\":\"PROHIBITED_CONTENT\"}}\n\n")]).await;
    let out_block = run_stream(&adapter, &provider("gemini", &fake_block.url()), request("m")).await.unwrap();
    assert!(
        matches!(out_block.error, Some(LlmError::BadRequest { status: 400, ref message }) if message.contains("PROHIBITED_CONTENT"))
    );
    assert!(out_block.finish().is_empty());
}

#[tokio::test]
async fn gemini流_签名保留与gcall前缀与finishreason映射与用量() {
    let (_tmp, cfg) = config_store("gem-stream");
    let adapter = Gemini::new(cfg);
    let body = sse_of(&[
        json!({"candidates": [{"content": {"parts": [{"text": "思考", "thought": true}, {"text": "a"}, {"text": "b"}]}}]}),
        json!({
            "candidates": [{
                "content": {"parts": [
                    {"text": "c", "thoughtSignature": "sig1"},
                    {"functionCall": {"name": "f", "args": {"x": 1}}},
                    {"functionCall": {"name": "g", "id": "srv", "args": {}}}
                ]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {"promptTokenCount": 10, "candidatesTokenCount": 4, "thoughtsTokenCount": 3, "cachedContentTokenCount": 2}
        }),
    ]);
    let fake = serve(vec![Reply::sse(body)]).await;
    let out = run_stream(&adapter, &provider("gemini", &fake.url()), request("m")).await.unwrap();
    assert!(out.error.is_none());
    assert_eq!(out.text(), "abc");
    assert_eq!(out.reasoning(), "思考");
    assert_eq!(out.finish(), [FinishReason::ToolCalls], "有工具调用时 STOP 归为 ToolCalls");
    let d = out.deltas();
    assert_eq!(d.len(), 2);
    assert!(d[0].1.is_some_and(|id| id.starts_with("gcall_")));
    assert_eq!(d[1].1, Some("srv"));

    let pd = out.provider_data();
    assert_eq!(pd.len(), 1);
    let parts = pd[0]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], json!({"text": "abc", "thoughtSignature": "sig1"}), "相邻文字合并并带上签名");
    assert!(parts[1]["functionCall"].get("id").is_none());
    assert_eq!(parts[2]["functionCall"]["id"], "srv");
    assert!(!pd[0].to_string().contains("思考"), "思考摘要文本不回传");

    let u = out.usages()[0];
    assert_eq!((u.input_tokens, u.output_tokens, u.reasoning_tokens, u.cache_read_tokens), (10, 7, 3, 2));
    assert_eq!(u.cache_read_reported, Some(true));

    for (reason, expected) in [
        ("MAX_TOKENS", Some(FinishReason::Length)),
        ("SAFETY", Some(FinishReason::ContentFilter)),
        ("IMAGE_SAFETY", Some(FinishReason::ContentFilter)),
        ("OTHER", Some(FinishReason::Stop)),
        ("FINISH_REASON_UNSPECIFIED", Some(FinishReason::Stop)),
        ("STOP", Some(FinishReason::Stop)),
        ("UNKNOWN_STOP", None),
    ] {
        let body = sse_of(&[json!({"candidates": [{"content": {"parts": [{"text": "hi"}]}, "finishReason": reason}]})]);
        let fake = serve(vec![Reply::sse(body)]).await;
        let out = run_stream(&adapter, &provider("gemini", &fake.url()), request("m")).await.unwrap();
        if let Some(f) = expected {
            assert!(out.error.is_none() && out.finish() == [f], "{reason}");
            assert!(out.provider_data().is_empty(), "无签名不发 ProviderData");
        } else {
            assert!(matches!(out.error, Some(LlmError::Server { status: 503, .. })) && out.finish().is_empty());
        }
    }
}

#[tokio::test]
async fn 工具回传历史中的函数名与输出非空兜底跨协议() {
    let (_tmp, cfg) = config_store("tool-out-fallback");
    let adapter = OpenAiChat::new(cfg);
    let p = provider("openai-chat", "http://127.0.0.1:1");
    let mut r = request("m");
    r.messages = vec![Message::tool_result("c-empty", "")];
    let seen = capture(&adapter, &p, r).await;
    let msgs = seen.body["messages"].as_array().unwrap();
    let tool = msgs.iter().find(|m| m["role"] == "tool").unwrap();
    assert_eq!(tool["tool_call_id"], "c-empty");
    assert!(tool["content"].as_str().is_some_and(|s| !s.is_empty()));
}

#[tokio::test]
async fn chat无index工具调用交错续片应按id归回原下标() {
    let (_tmp, cfg) = config_store("chat-interleave");
    let adapter = OpenAiChat::new(cfg);
    let body = sse_of(&[
        json!({"choices": [{"delta": {"tool_calls": [{"id": "c1", "function": {"name": "f1", "arguments": "{"}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"id": "c2", "function": {"name": "f2", "arguments": "{"}}]}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{"id": "c1", "function": {"arguments": "\"x\":1}"}}]}}]}),
        json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
    ]);
    let fake = serve(vec![Reply::sse(body)]).await;
    let out = run_stream(&adapter, &provider("openai-chat", &fake.url()), request("m")).await.unwrap();
    assert!(out.error.is_none());
    assert_eq!(out.deltas()[2].0, 0, "id=c1 的续片应回到 c1 的 index 0");
    assert_eq!(out.tool_args(0), "{\"x\":1}");
    assert_eq!(out.tool_args(1), "{");
}
