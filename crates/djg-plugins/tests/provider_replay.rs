//! 四种协议的回放测试（方案 Q02）：本机起一个假的模型服务，把录好的流原样回放给真正的适配器，
//! 核对文本、并行工具、缺参、异常结束、传输中断、限流、认证失败和缺用量。
//!
//! 不碰网络和真实数据目录；密钥只用假的，并检查它不会进到请求地址和错误文字里。

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use djg_core::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, Message, OutputLimit, ProviderConfig, ReasoningEffort,
    StreamChunk, Usage,
};
use djg_plugins::anthropic::Anthropic;
use djg_plugins::gemini::Gemini;
use djg_plugins::openai_chat::OpenAiChat;
use djg_plugins::openai_responses::OpenAiResponses;
use djg_plugins::{AppPaths, ConfigStore};
use futures::StreamExt;
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const FAKE_KEY: &str = "sk-replay-secret-123";

// ---- 假的模型服务 ----------------------------------------------------------------------------

/// 一次应答。
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
    /// 分块编码、声明的块比实际发的长，然后直接断开：模拟传输中途出错。
    reset: bool,
}

impl Reply {
    /// 正常的 SSE：每个事件一条 `data:` 行。
    fn sse(events: &[Value]) -> Self {
        let body = events.iter().map(|e| format!("data: {e}\n\n")).collect();
        Self { status: 200, headers: vec![("content-type", "text/event-stream".into())], body, reset: false }
    }

    /// 在 `[DONE]` 之类的非 JSON 结尾前追加原文。
    fn with_tail(mut self, tail: &str) -> Self {
        self.body.push_str(tail);
        self
    }

    fn error(status: u16, body: Value, extra: &[(&'static str, &str)]) -> Self {
        let mut headers = vec![("content-type", "application/json".to_owned())];
        headers.extend(extra.iter().map(|(k, v)| (*k, (*v).to_owned())));
        Self { status, headers, body: body.to_string(), reset: false }
    }

    fn reset(events: &[Value]) -> Self {
        Self { reset: true, ..Self::sse(events) }
    }
}

/// 假服务收到的一次请求。
#[derive(Clone, Debug)]
struct Seen {
    request_line: String,
    headers: String,
    body: String,
}

struct Fake {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Fake {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Seen {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    let (head_end, length) = loop {
        let n = socket.read(&mut buf).await.expect("read request");
        assert!(n > 0, "client closed before sending a full request");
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
        let n = socket.read(&mut buf).await.expect("read body");
        assert!(n > 0, "client closed mid-body");
        data.extend_from_slice(&buf[..n]);
    }
    let head = String::from_utf8_lossy(&data[..head_end - 4]).into_owned();
    let (request_line, headers) = head.split_once("\r\n").unwrap_or((&head, ""));
    Seen {
        request_line: request_line.to_owned(),
        headers: headers.to_lowercase(),
        body: String::from_utf8_lossy(&data[head_end..]).into_owned(),
    }
}

/// 按顺序回答每一个请求，答完就不再接受连接。
async fn serve(replies: Vec<Reply>) -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind a local port");
    let addr = listener.local_addr().expect("local address");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        for reply in replies {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let request = read_request(&mut socket).await;
            log.lock().push(request);
            let mut head = format!("HTTP/1.1 {} Replay\r\nconnection: close\r\n", reply.status);
            for (name, value) in &reply.headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            let payload = if reply.reset {
                head.push_str("transfer-encoding: chunked\r\n\r\n");
                // 声明的块比实际发出去的多 64 字节，随后断开
                format!("{:x}\r\n{}", reply.body.len() + 64, reply.body)
            } else {
                head.push_str("\r\n");
                reply.body
            };
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(payload.as_bytes()).await;
            let _ = socket.flush().await;
            drop(socket);
        }
    });
    Fake { addr, seen }
}

// ---- 四种协议各自的录像 ------------------------------------------------------------------------

/// 一种协议：适配器，和这套协议下每个场景的流。
struct Proto {
    name: &'static str,
    protocol: &'static str,
    adapter: Arc<dyn LlmAdapter>,
    /// 密钥应该出现在哪个请求头里。
    key_header: &'static str,
    /// 这套协议的流末尾要不要有 `[DONE]`。
    /// 请求体里输出上限所在的路径。
    done: &'static str,
    limit: &'static str,
    /// 文字 + 用量：「你好」，输入 11（缓存命中 4），输出 7。
    text: fn() -> Vec<Value>,
    /// 同样的文字，但服务端没有给用量。
    text_without_usage: fn() -> Vec<Value>,
    /// 两个并行的工具调用：read {"path":"a.rs"}、grep {"q":"x"}。
    tools: fn() -> Vec<Value>,
    /// 一个没有参数的工具调用。
    tool_without_args: fn() -> Vec<Value>,
    /// 说到一半，没有任何结束标志就断了。
    cut_off_text: fn() -> Vec<Value>,
    /// 工具调用说到一半就断了。
    cut_off_tools: fn() -> Vec<Value>,
    /// 限流的错误体。
    rate_limit_body: fn() -> Value,
}

fn provider(proto: &Proto, base_url: &str) -> ProviderConfig {
    serde_json::from_value(json!({
        "id": "replay",
        "name": "replay",
        "protocol": proto.protocol,
        "base_url": base_url,
        "api_key": FAKE_KEY,
        "models": [{ "id": "m" }],
    }))
    .expect("provider config")
}

fn request() -> LlmRequest {
    LlmRequest {
        model: "m".into(),
        system: "system".into(),
        messages: vec![Message::user("hi")],
        tools: Vec::new(),
        max_tokens: Some(256),
        limit_source: None,
        cache_hint: djg_core::llm::CacheHint::Default,
        cache_key: None,
        temperature: None,
        reasoning_effort: ReasoningEffort::Off,
    }
}

fn protos(config: &Arc<ConfigStore>) -> Vec<Proto> {
    vec![
        Proto {
            name: "openai-chat",
            protocol: "openai-chat",
            adapter: Arc::new(OpenAiChat::new(config.clone())),
            key_header: "authorization: bearer sk-replay-secret-123",
            done: "data: [DONE]\n\n",
            limit: "/max_tokens",
            text: || {
                vec![
                    json!({"choices":[{"index":0,"delta":{"role":"assistant","content":"Hel"}}]}),
                    json!({"choices":[{"index":0,"delta":{"content":"lo"}}]}),
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                    json!({"choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,
                        "prompt_tokens_details":{"cached_tokens":4}}}),
                ]
            },
            text_without_usage: || {
                vec![
                    json!({"choices":[{"index":0,"delta":{"content":"Hello"}}]}),
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                ]
            },
            tools: || {
                vec![
                    json!({"choices":[{"delta":{"tool_calls":[
                        {"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":""}}]}}]}),
                    json!({"choices":[{"delta":{"tool_calls":[
                        {"index":1,"id":"call_b","type":"function","function":{"name":"grep","arguments":""}}]}}]}),
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}}]}),
                    json!({"choices":[{"delta":{"tool_calls":[{"index":1,"function":{"arguments":"{\"q\":\"x\"}"}}]}}]}),
                    json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}],
                        "usage":{"prompt_tokens":11,"completion_tokens":7}}),
                ]
            },
            tool_without_args: || {
                vec![
                    json!({"choices":[{"delta":{"tool_calls":[
                        {"index":0,"id":"call_a","type":"function","function":{"name":"list","arguments":""}}]}}]}),
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                ]
            },
            cut_off_text: || vec![json!({"choices":[{"index":0,"delta":{"content":"Hel"}}]})],
            cut_off_tools: || {
                vec![json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":"{\"pa"}}]}}]})]
            },
            rate_limit_body: || json!({"error":{"message":"slow down","type":"rate_limit_exceeded"}}),
        },
        Proto {
            name: "openai-responses",
            protocol: "openai-responses",
            adapter: Arc::new(OpenAiResponses::new(config.clone())),
            key_header: "authorization: bearer sk-replay-secret-123",
            done: "data: [DONE]\n\n",
            limit: "/max_output_tokens",
            text: || {
                vec![
                    json!({"type":"response.output_text.delta","output_index":0,"delta":"Hel"}),
                    json!({"type":"response.output_text.delta","output_index":0,"delta":"lo"}),
                    json!({"type":"response.completed","response":{"usage":{"input_tokens":11,"output_tokens":7,
                        "input_tokens_details":{"cached_tokens":4}}}}),
                ]
            },
            text_without_usage: || {
                vec![
                    json!({"type":"response.output_text.delta","output_index":0,"delta":"Hello"}),
                    json!({"type":"response.completed","response":{}}),
                ]
            },
            tools: || {
                vec![
                    json!({"type":"response.output_item.added","output_index":0,
                        "item":{"type":"function_call","call_id":"call_a","name":"read","arguments":""}}),
                    json!({"type":"response.output_item.added","output_index":1,
                        "item":{"type":"function_call","call_id":"call_b","name":"grep","arguments":""}}),
                    json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"path\":"}),
                    json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"q\":\"x\"}"}),
                    json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"\"a.rs\"}"}),
                    json!({"type":"response.output_item.done","output_index":0,
                        "item":{"type":"function_call","call_id":"call_a","name":"read","arguments":"{\"path\":\"a.rs\"}"}}),
                    json!({"type":"response.output_item.done","output_index":1,
                        "item":{"type":"function_call","call_id":"call_b","name":"grep","arguments":"{\"q\":\"x\"}"}}),
                    json!({"type":"response.completed","response":{"usage":{"input_tokens":11,"output_tokens":7}}}),
                ]
            },
            tool_without_args: || {
                vec![
                    json!({"type":"response.output_item.added","output_index":0,
                        "item":{"type":"function_call","call_id":"call_a","name":"list","arguments":""}}),
                    json!({"type":"response.output_item.done","output_index":0,
                        "item":{"type":"function_call","call_id":"call_a","name":"list","arguments":""}}),
                    json!({"type":"response.completed","response":{}}),
                ]
            },
            cut_off_text: || vec![json!({"type":"response.output_text.delta","output_index":0,"delta":"Hel"})],
            cut_off_tools: || {
                vec![
                    json!({"type":"response.output_item.added","output_index":0,
                        "item":{"type":"function_call","call_id":"call_a","name":"read","arguments":""}}),
                    json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"pa"}),
                ]
            },
            rate_limit_body: || json!({"error":{"message":"slow down","code":"rate_limit_exceeded"}}),
        },
        Proto {
            name: "anthropic",
            protocol: "anthropic",
            adapter: Arc::new(Anthropic::new(config.clone())),
            key_header: "x-api-key: sk-replay-secret-123",
            done: "",
            limit: "/max_tokens",
            text: || {
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":7,"cache_read_input_tokens":4,
                        "output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"lo"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
                    json!({"type":"message_stop"}),
                ]
            },
            text_without_usage: || {
                vec![
                    json!({"type":"message_start","message":{}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                    json!({"type":"message_stop"}),
                ]
            },
            tools: || {
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":7,"cache_read_input_tokens":4,
                        "output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,
                        "content_block":{"type":"tool_use","id":"call_a","name":"read","input":{}}}),
                    json!({"type":"content_block_start","index":1,
                        "content_block":{"type":"tool_use","id":"call_b","name":"grep","input":{}}}),
                    json!({"type":"content_block_delta","index":0,
                        "delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}),
                    json!({"type":"content_block_delta","index":1,
                        "delta":{"type":"input_json_delta","partial_json":"{\"q\":\"x\"}"}}),
                    json!({"type":"content_block_delta","index":0,
                        "delta":{"type":"input_json_delta","partial_json":"\"a.rs\"}"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"content_block_stop","index":1}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
                    json!({"type":"message_stop"}),
                ]
            },
            tool_without_args: || {
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,
                        "content_block":{"type":"tool_use","id":"call_a","name":"list","input":{}}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}),
                    json!({"type":"message_stop"}),
                ]
            },
            cut_off_text: || {
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hel"}}),
                ]
            },
            cut_off_tools: || {
                vec![
                    json!({"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}),
                    json!({"type":"content_block_start","index":0,
                        "content_block":{"type":"tool_use","id":"call_a","name":"read","input":{}}}),
                    json!({"type":"content_block_delta","index":0,
                        "delta":{"type":"input_json_delta","partial_json":"{\"pa"}}),
                ]
            },
            rate_limit_body: || json!({"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}),
        },
        Proto {
            name: "gemini",
            protocol: "gemini",
            adapter: Arc::new(Gemini::new(config.clone())),
            key_header: "x-goog-api-key: sk-replay-secret-123",
            done: "",
            limit: "/generationConfig/maxOutputTokens",
            text: || {
                vec![
                    json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Hel"}]}}]}),
                    json!({"candidates":[{"content":{"role":"model","parts":[{"text":"lo"}]},"finishReason":"STOP"}],
                        "usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":7,"cachedContentTokenCount":4}}),
                ]
            },
            text_without_usage: || {
                vec![json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Hello"}]},
                    "finishReason":"STOP"}]})]
            },
            tools: || {
                vec![json!({"candidates":[{"content":{"role":"model","parts":[
                        {"functionCall":{"name":"read","args":{"path":"a.rs"},"id":"call_a"}},
                        {"functionCall":{"name":"grep","args":{"q":"x"},"id":"call_b"}}]},"finishReason":"STOP"}],
                        "usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":7}})]
            },
            tool_without_args: || {
                vec![json!({"candidates":[{"content":{"role":"model","parts":[
                    {"functionCall":{"name":"list","id":"call_a"}}]},"finishReason":"STOP"}]})]
            },
            cut_off_text: || vec![json!({"candidates":[{"content":{"role":"model","parts":[{"text":"Hel"}]}}]})],
            cut_off_tools: || {
                vec![json!({"candidates":[{"content":{"role":"model","parts":[
                    {"functionCall":{"name":"read","args":{"path":"a.rs"},"id":"call_a"}}]}}]})]
            },
            rate_limit_body: || json!({"error":{"code":429,"message":"slow down","status":"RESOURCE_EXHAUSTED"}}),
        },
    ]
}

// ---- 把流收拢成方便断言的样子 ------------------------------------------------------------------

#[derive(Default, Debug)]
struct Collected {
    text: String,
    /// （下标, id, 名字, 拼好的参数）
    tools: Vec<(usize, String, String, String)>,
    usage: Option<Usage>,
    finish: Option<FinishReason>,
    error: Option<LlmError>,
}

async fn collect(mut stream: ChunkStream) -> Collected {
    let mut out = Collected::default();
    while let Some(item) = stream.next().await {
        match item {
            Ok(StreamChunk::Text(t)) => out.text.push_str(&t),
            Ok(StreamChunk::ToolCallDelta { index, id, name, arguments }) => {
                let slot = match out.tools.iter().position(|t| t.0 == index) {
                    Some(at) => at,
                    None => {
                        out.tools.push((index, String::new(), String::new(), String::new()));
                        out.tools.len() - 1
                    }
                };
                let tool = &mut out.tools[slot];
                if let Some(id) = id {
                    tool.1 = id;
                }
                if let Some(name) = name {
                    tool.2 = name;
                }
                tool.3.push_str(&arguments);
            }
            Ok(StreamChunk::Usage(u)) => out.usage = Some(u),
            Ok(StreamChunk::Finish(reason)) => out.finish = Some(reason),
            Ok(_) => {}
            Err(e) => {
                out.error = Some(e);
                break;
            }
        }
    }
    out
}

async fn replay(proto: &Proto, reply: Reply) -> (Result<Collected, LlmError>, Fake) {
    let fake = serve(vec![reply]).await;
    let result = match proto.adapter.stream(&provider(proto, &fake.url()), request()).await {
        Ok(stream) => Ok(collect(stream).await),
        Err(e) => Err(e),
    };
    (result, fake)
}

fn config() -> (Arc<ConfigStore>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(djg_core::new_id());
    let paths = AppPaths::at(dir.clone());
    paths.ensure().expect("create the data directory");
    (ConfigStore::open(paths), dir)
}

// ---- 场景 ------------------------------------------------------------------------------------

#[tokio::test]
async fn 文字与用量四种协议结果一致() {
    let (config, dir) = config();
    for proto in protos(&config) {
        let (got, fake) = replay(&proto, Reply::sse(&(proto.text)()).with_tail(proto.done)).await;
        let got = got.unwrap_or_else(|e| panic!("{}: {e}", proto.name));
        assert_eq!(got.text, "Hello", "{}", proto.name);
        assert_eq!(got.finish, Some(FinishReason::Stop), "{}", proto.name);
        let usage = got.usage.unwrap_or_else(|| panic!("{}: usage is missing", proto.name));
        assert_eq!((usage.input_tokens, usage.output_tokens, usage.cache_read_tokens), (11, 7, 4), "{}", proto.name);
        assert_eq!(usage.cache_read_reported, Some(true), "{}", proto.name);

        // 密钥只在请求头里，不在地址里
        let seen = fake.seen.lock().clone();
        assert_eq!(seen.len(), 1, "{}", proto.name);
        assert!(seen[0].headers.contains(proto.key_header), "{}: key header", proto.name);
        assert!(!seen[0].request_line.contains("sk-replay"), "{}: key leaked into the URL", proto.name);
        let body: Value = serde_json::from_str(&seen[0].body).expect("request body is JSON");
        assert!(!body.to_string().contains("sk-replay"), "{}: key leaked into the body", proto.name);
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn 服务端没给用量就是没有用量而不是零() {
    let (config, dir) = config();
    for proto in protos(&config) {
        let (got, _) = replay(&proto, Reply::sse(&(proto.text_without_usage)()).with_tail(proto.done)).await;
        let got = got.unwrap_or_else(|e| panic!("{}: {e}", proto.name));
        assert_eq!(got.text, "Hello", "{}", proto.name);
        assert_eq!(got.usage, None, "{}: unknown usage must not be reported as zero", proto.name);
        assert_eq!(got.finish, Some(FinishReason::Stop), "{}", proto.name);
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn 并行工具调用按下标拼出各自完整的参数() {
    let (config, dir) = config();
    for proto in protos(&config) {
        let (got, _) = replay(&proto, Reply::sse(&(proto.tools)()).with_tail(proto.done)).await;
        let got = got.unwrap_or_else(|e| panic!("{}: {e}", proto.name));
        assert_eq!(got.finish, Some(FinishReason::ToolCalls), "{}", proto.name);
        let tools: Vec<_> = got.tools.iter().map(|t| (t.1.as_str(), t.2.as_str(), t.3.as_str())).collect();
        assert_eq!(
            tools,
            [("call_a", "read", r#"{"path":"a.rs"}"#), ("call_b", "grep", r#"{"q":"x"}"#)],
            "{}",
            proto.name
        );
        for (_, _, _, args) in &got.tools {
            assert!(serde_json::from_str::<Value>(args).is_ok_and(|v| v.is_object()), "{}: {args}", proto.name);
        }
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn 没有参数的工具调用要么空要么是空对象() {
    let (config, dir) = config();
    for proto in protos(&config) {
        let (got, _) = replay(&proto, Reply::sse(&(proto.tool_without_args)()).with_tail(proto.done)).await;
        let got = got.unwrap_or_else(|e| panic!("{}: {e}", proto.name));
        assert_eq!(got.finish, Some(FinishReason::ToolCalls), "{}", proto.name);
        assert_eq!(got.tools.len(), 1, "{}", proto.name);
        assert_eq!(got.tools[0].2, "list", "{}", proto.name);
        let args = got.tools[0].3.trim();
        assert!(args.is_empty() || args == "{}", "{}: unexpected arguments {args:?}", proto.name);
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn 没有结束标志的流是网络错误且不给结束原因() {
    let (config, dir) = config();
    for proto in protos(&config) {
        for (what, events) in [("text", (proto.cut_off_text)()), ("tools", (proto.cut_off_tools)())] {
            let (got, _) = replay(&proto, Reply::sse(&events)).await;
            let got = got.unwrap_or_else(|e| panic!("{} {what}: {e}", proto.name));
            assert!(
                matches!(got.error, Some(LlmError::Network(_))),
                "{} {what}: expected a network error, got {:?}",
                proto.name,
                got.error
            );
            // 没有结束原因，引擎就不会去执行这一批里说到一半的工具
            assert_eq!(got.finish, None, "{} {what}: a cut-off stream must not look finished", proto.name);
            assert_eq!(got.usage, None, "{} {what}", proto.name);
        }
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn 传输中途断开是网络错误() {
    let (config, dir) = config();
    for proto in protos(&config) {
        let (got, _) = replay(&proto, Reply::reset(&(proto.cut_off_text)())).await;
        let got = got.unwrap_or_else(|e| panic!("{}: {e}", proto.name));
        assert!(matches!(got.error, Some(LlmError::Network(_))), "{}: {:?}", proto.name, got.error);
        assert_eq!(got.finish, None, "{}", proto.name);
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn 限流带着重试时间_认证失败不重试() {
    let (config, dir) = config();
    for proto in protos(&config) {
        let limited = Reply::error(429, (proto.rate_limit_body)(), &[("retry-after", "7")]);
        let (got, _) = replay(&proto, limited).await;
        match got {
            Err(LlmError::RateLimit { retry_after, .. }) => {
                assert_eq!(retry_after, Some(Duration::from_secs(7)), "{}", proto.name);
            }
            other => panic!("{}: expected a rate limit, got {other:?}", proto.name),
        }

        let denied = Reply::error(401, json!({"error":{"message":"bad key"}}), &[]);
        let (got, _) = replay(&proto, denied).await;
        let error = got.err().unwrap_or_else(|| panic!("{}: expected an error", proto.name));
        assert!(matches!(error, LlmError::Auth(_)), "{}: {error:?}", proto.name);
        assert!(!error.retryable(), "{}: a bad key must not be retried", proto.name);
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn 连不上时报错里没有密钥也没有查询参数() {
    let (config, dir) = config();
    for proto in protos(&config) {
        // 端口 1 没有人监听
        let url = "http://user:hunter2@127.0.0.1:1/v1?api_key=sk-in-the-query&x=1";
        let error = match proto.adapter.stream(&provider(&proto, url), request()).await {
            Ok(_) => panic!("{}: nothing should be listening", proto.name),
            Err(e) => e.to_string(),
        };
        for secret in ["hunter2", "sk-in-the-query", "api_key", "x=1", "sk-replay"] {
            assert!(!error.contains(secret), "{}: {secret:?} leaked into the error: {error}", proto.name);
        }
        assert!(error.contains("127.0.0.1"), "{}: the host is still shown: {error}", proto.name);
    }
    std::fs::remove_dir_all(dir).ok();
}

// ---- 输出上限 ---------------------------------------------------------------------------------

/// 请求体里某个路径上的数字。
fn limit_in(body: &str, pointer: &str) -> Option<u64> {
    serde_json::from_str::<Value>(body).expect("request body is JSON").pointer(pointer).and_then(Value::as_u64)
}

#[tokio::test]
async fn 服务端拒了估出来的输出上限就去掉重发_以后也不再带() {
    let (config, dir) = config();
    for proto in protos(&config) {
        // Anthropic 必须带 max_tokens，退让时换成各家都接受的值；别的协议是不带这个字段
        let fallback: Option<u64> = if proto.name == "anthropic" { Some(8192) } else { None };
        let mut req = request();
        req.max_tokens = Some(256_000);
        req.limit_source = Some(OutputLimit::Default);

        let denied = Reply::error(400, json!({"error":{"message":"max_tokens is too large: 256000"}}), &[]);
        let fake = serve(vec![denied, Reply::sse(&(proto.text)()).with_tail(proto.done)]).await;
        let got = match proto.adapter.stream(&provider(&proto, &fake.url()), req.clone()).await {
            Ok(stream) => collect(stream).await,
            Err(e) => panic!("{}: {e}", proto.name),
        };
        assert_eq!(got.text, "Hello", "{}", proto.name);
        let seen = fake.seen.lock().clone();
        assert_eq!(seen.len(), 2, "{}: sent again once without our estimate", proto.name);
        assert_eq!(limit_in(&seen[0].body, proto.limit), Some(256_000), "{}", proto.name);
        assert_eq!(limit_in(&seen[1].body, proto.limit), fallback, "{}", proto.name);

        // 这个模型已经拒过：之后一发就不带估出来的上限
        let fake = serve(vec![Reply::sse(&(proto.text)()).with_tail(proto.done)]).await;
        let got = match proto.adapter.stream(&provider(&proto, &fake.url()), req).await {
            Ok(stream) => collect(stream).await,
            Err(e) => panic!("{}: {e}", proto.name),
        };
        assert_eq!(got.text, "Hello", "{}", proto.name);
        let seen = fake.seen.lock().clone();
        assert_eq!(seen.len(), 1, "{}", proto.name);
        assert_eq!(
            limit_in(&seen[0].body, proto.limit),
            fallback,
            "{}: the refused estimate is still sent",
            proto.name
        );
    }
    std::fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn 服务端拒了用户填的输出上限不重发_报错里说明去哪里改() {
    let (config, dir) = config();
    for proto in protos(&config) {
        let mut req = request();
        req.max_tokens = Some(256_000);
        req.limit_source = Some(OutputLimit::Configured(256_000));
        let denied = Reply::error(400, json!({"error":{"message":"max_tokens is too large: 256000"}}), &[]);
        let (got, fake) = replay(&proto, denied).await;
        let error = got.err().unwrap_or_else(|| panic!("{}: expected an error", proto.name));
        assert_eq!(fake.seen.lock().len(), 1, "{}: a limit the user chose is not retried without it", proto.name);
        let text = error.to_string();
        assert!(text.contains("max_tokens is too large"), "{}: {text}", proto.name);
        let hint =
            ::djg_l10n::t!("服务端不接受这个输出上限：可以在「设置 → 模型服务」里点开这个模型，把最大输出留空或者改小");
        assert!(text.contains(hint), "{}: {text}", proto.name);
    }
    std::fs::remove_dir_all(dir).ok();
}
