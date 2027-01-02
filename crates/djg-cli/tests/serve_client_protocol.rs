//! `djg serve --stdio` 扩展协议的真实子进程回归测试。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct StdioChild {
    child: Child,
    input: ChildStdin,
    lines: BufReader<std::process::ChildStdout>,
    notifications: Vec<Value>,
    next_id: u64,
}

impl StdioChild {
    fn spawn(root: &Path, extra_env: &[(&str, &str)]) -> Self {
        std::fs::create_dir_all(root).unwrap();
        let home = root.join("home");
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_djg"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot", "TEMP", "TMP", "TMPDIR", "PATHEXT", "COMSPEC", "USERPROFILE"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .args(["serve", "--stdio"])
            .current_dir(root)
            .env("HOME", root)
            .env("DAJIEGUO_HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap());
        let mut s = Self { child, input, lines, notifications: Vec::new(), next_id: 0 };
        s.request("initialize", json!({"protocol_version": {"major": 1, "minor": 0}}));
        s
    }

    fn send(&mut self, method: &str, params: Value) -> String {
        self.next_id += 1;
        let id = format!("t-{}", self.next_id);
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.input, "{line}").unwrap();
        self.input.flush().unwrap();
        id
    }

    fn read_line(&mut self) -> Value {
        let mut line = String::new();
        let n = self.lines.read_line(&mut line).unwrap();
        assert!(n > 0, "djg stdout closed unexpectedly");
        serde_json::from_str(&line).unwrap()
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        loop {
            let frame = self.read_line();
            if frame.get("id").and_then(Value::as_str) == Some(&id) {
                return frame;
            }
            self.notifications.push(frame);
        }
    }

    fn wait_finished(&mut self, run_id: &str) -> Value {
        for n in &self.notifications {
            if n["method"] == "run/finished" && n["params"]["run_id"] == json!(run_id) {
                return n["params"].clone();
            }
        }
        loop {
            let frame = self.read_line();
            if frame["method"] == "run/finished" && frame["params"]["run_id"] == json!(run_id) {
                return frame["params"].clone();
            }
            self.notifications.push(frame);
        }
    }

    fn close(mut self) {
        if self.child.try_wait().unwrap().is_none() {
            let _ = self.request("shutdown", json!({}));
        }
        let _ = self.child.wait();
    }
}

#[test]
fn result_queries_survive_client_eviction_and_report_expired_and_unknown() {
    let base = std::env::temp_dir().join(format!("djg-runs-{}", djg_core::new_id()));
    let mut s = StdioChild::spawn(&base, &[]);
    let sid =
        s.request("session/create", json!({"workspace": "."}))["result"]["session_id"].as_str().unwrap().to_owned();

    // 连续完成 140 次运行（超过客户端旧默认缓存 128 条）。
    let mut run_ids = Vec::new();
    for _ in 0..140 {
        let started = s.request("run/start", json!({"session_id": sid, "text": "offline"}));
        let rid = started["result"]["target"]["run_id"].as_str().unwrap().to_owned();
        let done = s.wait_finished(&rid);
        assert_eq!(done["status"], "failed");
        assert!(done["request_count"].is_u64());
        assert_eq!(done["model_request_count"], 0);
        assert_eq!(done["failed_request_count"], 0);
        assert!(done["input_tokens"].is_u64());
        run_ids.push(rid);
    }
    for idx in [0usize, 1, 63, 128, 139] {
        let status = s.request("run/status", json!({"session_id": sid, "run_id": run_ids[idx]}));
        assert_eq!(status["result"]["run_id"], json!(run_ids[idx]));
        assert_eq!(status["result"]["status"], "failed");
        let alias = s.request("run/result", json!({"run_id": run_ids[idx]}));
        assert_eq!(alias["result"]["status"], "failed");
        assert_eq!(alias["result"]["run_id"], status["result"]["run_id"]);
    }
    let missing = s.request("run/status", json!({"session_id": sid, "run_id": "not-a-real-run"}));
    assert_eq!(missing["error"]["data"]["client_code"], "run_not_found");
    s.close();

    // 服务端自身容量调小后，被淘汰的终态返回明确 result_expired，而不是挂起或误报 not_found。
    let mut small = StdioChild::spawn(&base, &[("DJG_SERVE_RESULT_CAPACITY", "16")]);
    let sid2 =
        small.request("session/create", json!({"workspace": "."}))["result"]["session_id"].as_str().unwrap().to_owned();
    let mut small_ids = Vec::new();
    for _ in 0..30 {
        let started = small.request("run/start", json!({"session_id": sid2, "text": "offline"}));
        let rid = started["result"]["target"]["run_id"].as_str().unwrap().to_owned();
        small.wait_finished(&rid);
        small_ids.push(rid);
    }
    let expired = small.request("run/status", json!({"session_id": sid2, "run_id": small_ids[0]}));
    assert_eq!(expired["error"]["data"]["client_code"], "result_expired");
    let kept = small.request("run/status", json!({"session_id": sid2, "run_id": small_ids[29]}));
    assert_eq!(kept["result"]["run_id"], json!(small_ids[29]));
    small.close();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn idempotent_start_dedups_concurrent_and_retry_and_paginates_sessions() {
    let base = std::env::temp_dir().join(format!("djg-idem-{}", djg_core::new_id()));
    let mut s = StdioChild::spawn(&base, &[]);
    let sid =
        s.request("session/create", json!({"workspace": "."}))["result"]["session_id"].as_str().unwrap().to_owned();

    // 10 个相同幂等键并发写到 stdin（单进程内串行去重，共享表另有互斥保护）。
    let mut ids = Vec::new();
    for _ in 0..10 {
        ids.push(s.send("run/start", json!({"session_id": sid, "text": "once", "idempotency_key": "k-1"})));
    }
    let mut run_ids = std::collections::HashSet::new();
    for id in ids {
        loop {
            let f = s.read_line();
            if f.get("id").and_then(Value::as_str) == Some(&id) {
                assert!(f.get("error").is_none(), "unexpected error: {f}");
                run_ids.insert(f["result"]["run_id"].as_str().unwrap().to_owned());
                break;
            }
            s.notifications.push(f);
        }
    }
    assert_eq!(run_ids.len(), 1);
    let original_run = run_ids.into_iter().next().unwrap();

    // 相同 key 不同参数返回参数错误。
    let conflict = s.request("run/start", json!({"session_id": sid, "text": "different", "idempotency_key": "k-1"}));
    assert_eq!(conflict["error"]["code"], -32602);
    assert_eq!(conflict["error"]["data"]["client_code"], "invalid_request");

    // 其他 key 在会话空闲时正常另起新运行。
    s.wait_finished(&original_run);
    let other = s.request("run/start", json!({"session_id": sid, "text": "once", "idempotency_key": "k-2"}));
    assert_ne!(other["result"]["run_id"], json!(original_run), "unexpected k-2 response: {other}");
    s.wait_finished(other["result"]["run_id"].as_str().unwrap());

    // 分页遍历 13 个会话不重不漏。
    for _ in 0..12 {
        s.request("session/create", json!({"workspace": "."}));
    }
    let full: Value = s.request("session/list", json!({}))["result"].clone();
    assert_eq!(full["sessions"].as_array().unwrap().len(), 13);
    assert!(full.get("next_cursor").is_none());
    let mut seen = Vec::new();
    let mut cursor = Value::Null;
    loop {
        let mut params = json!({"limit": 4});
        if !cursor.is_null() {
            params["cursor"] = cursor.clone();
        }
        let page = s.request("session/list", params)["result"].clone();
        for item in page["sessions"].as_array().unwrap() {
            seen.push(item["session_id"].as_str().unwrap().to_owned());
        }
        match page.get("next_cursor").and_then(Value::as_str) {
            Some(next) => cursor = json!(next),
            None => break,
        }
    }
    let unique: std::collections::HashSet<_> = seen.iter().cloned().collect();
    assert_eq!(seen.len(), 13);
    assert_eq!(unique.len(), 13);
    let bad_cursor = s.request("session/list", json!({"limit": 4, "cursor": "abc"}));
    assert_eq!(bad_cursor["error"]["code"], -32602);
    s.close();
    let _ = std::fs::remove_dir_all(&base);
}

struct ModelServer {
    port: u16,
    stop: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
    retry_requests: Arc<AtomicUsize>,
}

impl Drop for ModelServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn read_http_request(stream: &mut TcpStream) -> String {
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                data.extend_from_slice(&buf[..n]);
                if let Some(pos) = find_subslice(&data, b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&data[..pos]).to_lowercase();
                    let content_len = headers
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:").map(str::trim).map(str::to_owned))
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    while data.len() < pos + 4 + content_len {
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => data.extend_from_slice(&buf[..n]),
                        }
                    }
                    break;
                }
            }
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn write_sse(stream: &mut TcpStream, body: &Value) -> bool {
    let chunk = format!("data: {body}\n\n");
    stream.write_all(chunk.as_bytes()).is_ok()
}

fn model_conn(
    mut stream: TcpStream,
    stop: &AtomicBool,
    aborted: &AtomicBool,
    retry_requests: &AtomicUsize,
    done_text: &str,
    usage: bool,
) {
    // Windows 会把监听套接字的非阻塞属性继承给 accept 的连接，先切回阻塞再设超时。
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    let req = read_http_request(&mut stream);
    if !req.starts_with("POST") {
        return;
    }
    if req.contains("retry_once") && retry_requests.fetch_add(1, Ordering::SeqCst) == 0 {
        let _ = stream.write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nConnection: close\r\n\r\nbusy");
        return;
    }
    let headers = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
    if stream.write_all(headers.as_bytes()).is_err() {
        return;
    }
    if req.contains("flood") {
        // 持续推送互不重复的大量增量，避免触发复读保护，直到客户端取消断开连接（写失败）。
        for i in 0..50_000u32 {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let mut out = String::new();
            for j in 0..16 {
                let body = json!({
                    "id": "flood", "object": "chat.completion.chunk",
                    "choices": [{"index": 0, "delta": {"content": format!("{i:08}-{j:02}-0123456789abcdef")}}]
                });
                out.push_str(&format!("data: {body}\n\n"));
            }
            let bytes = out.as_bytes();
            let mut pos = 0;
            while pos < bytes.len() {
                match stream.write(&bytes[pos..]) {
                    Ok(0) => {
                        aborted.store(true, Ordering::SeqCst);
                        return;
                    }
                    Ok(n) => pos += n,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut =>
                    {
                        continue;
                    }
                    Err(_) => {
                        aborted.store(true, Ordering::SeqCst);
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        return;
    }
    for part in done_text.as_bytes().chunks(6) {
        let part_str = String::from_utf8_lossy(part);
        if !write_sse(
            &mut stream,
            &json!({"id":"fixture","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":part_str}}]}),
        ) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = write_sse(
        &mut stream,
        &json!({"id":"fixture","object":"chat.completion.chunk","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    );
    if usage {
        let _ = write_sse(
            &mut stream,
            &json!({"id":"fixture","object":"chat.completion.chunk","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":3,"total_tokens":15}}),
        );
    }
    let _ = stream.write_all(b"data: [DONE]\n\n");
}

fn start_model_server(done_text: &'static str, usage: bool) -> (ModelServer, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = ModelServer {
        port,
        stop: Arc::new(AtomicBool::new(false)),
        aborted: Arc::new(AtomicBool::new(false)),
        retry_requests: Arc::new(AtomicUsize::new(0)),
    };
    let stop = server.stop.clone();
    let aborted = server.aborted.clone();
    let retry_requests = server.retry_requests.clone();
    std::thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let (stop, aborted, retry_requests) = (stop.clone(), aborted.clone(), retry_requests.clone());
                    std::thread::spawn(move || model_conn(stream, &stop, &aborted, &retry_requests, done_text, usage));
                }
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    });
    let config = format!(
        "[defaults]\nprovider = \"fixture\"\nmodel = \"fixture\"\n[providers.fixture]\nprotocol = \"openai-chat\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\n[[providers.fixture.models]]\nid = \"fixture\"\n"
    );
    (server, config)
}

#[test]
fn streaming_subscription_and_usage_fields_match_loopback_run() {
    let base = std::env::temp_dir().join(format!("djg-stream-{}", djg_core::new_id()));
    let (model, config_toml) = start_model_server("中文增量 hello world", true);
    std::fs::create_dir_all(base.join("home")).unwrap();
    std::fs::write(base.join("home").join("config.toml"), &config_toml).unwrap();
    let mut s = StdioChild::spawn(&base, &[]);
    let sid =
        s.request("session/create", json!({"workspace": "."}))["result"]["session_id"].as_str().unwrap().to_owned();
    s.request("event/subscribe", json!({"session_id": sid, "subscription_id": "sub-main"}));
    let started = s.request("run/start", json!({"session_id": sid, "text": "echo hi"}));
    let rid = started["result"]["target"]["run_id"].as_str().unwrap().to_owned();

    let mut frames = std::mem::take(&mut s.notifications);
    let mut deltas = String::new();
    let mut saw_result = false;
    let mut checked = 0;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        while checked < frames.len() {
            let f = &frames[checked];
            checked += 1;
            if f["method"] == "session/event" && f["params"]["subscription_id"] == json!("sub-main") {
                if f["params"]["category"] == "delta"
                    && let Some(part) = f["params"]["delta"].as_str()
                {
                    deltas.push_str(part);
                }
                if f["params"]["category"] == "result" && f["params"]["run_id"] == json!(rid) {
                    saw_result = true;
                }
            }
        }
        if saw_result {
            break;
        }
        frames.push(s.read_line());
    }
    assert_eq!(deltas, "中文增量 hello world");
    assert!(saw_result);
    // 终态 `run/status` 附带本轮请求数、Token 与费用字段（未定价时 cost 省略）。
    let st = s.request("run/status", json!({"session_id": sid, "run_id": rid}));
    assert_eq!(st["result"]["request_count"], json!(1));
    assert_eq!(st["result"]["input_tokens"], json!(12));
    assert_eq!(st["result"]["output_tokens"], json!(3));
    assert_eq!(st["result"]["total_tokens"], json!(15));
    drop(model);
    s.close();
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn request_counts_distinguish_rate_limit_retry_and_model_reply() {
    let base = std::env::temp_dir().join(format!("djg-retry-count-{}", djg_core::new_id()));
    let (model, config_toml) = start_model_server("ok", true);
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("config.toml"), &config_toml).unwrap();
    let mut child = StdioChild::spawn(&base, &[]);
    let created = child.request("session/create", json!({"workspace": "."}));
    let sid = created["result"]["session_id"].as_str().unwrap();
    let started = child.request("run/start", json!({"session_id":sid,"text":"retry_once"}));
    let rid = started["result"]["target"]["run_id"].as_str().unwrap();
    let done = child.wait_finished(rid);
    assert_eq!(done["status"], "done");
    assert_eq!(model.retry_requests.load(Ordering::SeqCst), 2);
    assert_eq!(done["request_count"], 1);
    assert_eq!(done["model_reply_count"], 1);
    assert_eq!(done["model_request_count"], 2);
    assert_eq!(done["retry_count"], 1);
    assert_eq!(done["failed_request_count"], 1);
    let result = child.request("run/result", json!({"session_id":sid,"run_id":rid}));
    assert_eq!(result["result"], done);
    child.close();
    let ledger = djg_plugins::workbench::Workbench::open(&djg_plugins::AppPaths::at(home));
    let counts = ledger.run_request_counts(rid).unwrap().unwrap();
    assert_eq!((counts.dispatched, counts.retried, counts.failed), (2, 1, 1));
    drop(ledger);

    let cli_home = base.join("cli-home");
    std::fs::create_dir_all(&cli_home).unwrap();
    std::fs::write(cli_home.join("config.toml"), config_toml).unwrap();
    model.retry_requests.store(0, Ordering::SeqCst);
    let mut cli = Command::new(env!("CARGO_BIN_EXE_djg"));
    cli.env_clear();
    // Windows 环境变量名不区分大小写，用 var_os 避免漏传 SystemRoot 导致回环连接失败。
    for key in ["PATH", "SystemRoot", "TEMP", "TMP", "TMPDIR", "PATHEXT", "COMSPEC"] {
        if let Some(value) = std::env::var_os(key) {
            cli.env(key, value);
        }
    }
    let result = cli
        .env("HOME", &base)
        .env("USERPROFILE", &base)
        .env("DAJIEGUO_HOME", &cli_home)
        .current_dir(&base)
        .args(["run", "--no-tools", "--json", "retry_once"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let stdout = String::from_utf8(result.stdout).unwrap();
    let result: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    for key in ["model_reply_count", "model_request_count", "retry_count", "failed_request_count"] {
        assert_eq!(result[key], done[key], "{key}");
    }
    drop(model);
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn replay_reports_truncation_pages_history_and_hands_off_to_live_events() {
    let base = std::env::temp_dir().join(format!("djg-replay-{}", djg_core::new_id()));
    let (model, config_toml) = start_model_server("ok", true);
    std::fs::create_dir_all(base.join("home")).unwrap();
    std::fs::write(base.join("home").join("config.toml"), config_toml).unwrap();
    let mut child = StdioChild::spawn(&base, &[]);
    let created = child.request("session/create", json!({"workspace": "."}));
    let sid = created["result"]["session_id"].as_str().unwrap();
    let mut runs = Vec::new();
    for _ in 0..335 {
        let started = child.request("run/start", json!({"session_id": sid, "text": "test"}));
        let run = started["result"]["target"]["run_id"].as_str().unwrap().to_owned();
        assert_eq!(child.wait_finished(&run)["status"], "done");
        runs.push(run);
    }
    let history = |child: &mut StdioChild, params: Value| {
        let ack = child.request("event/subscribe", params);
        let result = ack["result"].clone();
        let count = result["replay"]["count"].as_u64().unwrap();
        let mut events = Vec::new();
        for _ in 0..count {
            let frame = child.read_line();
            assert_eq!(frame["method"], "session/event");
            assert_eq!(frame["params"]["subscription_id"], result["subscription_id"]);
            events.push(frame["params"].clone());
        }
        (result, events)
    };
    let (latest, tail) = history(&mut child, json!({"session_id":sid,"after_seq":"0","subscription_id":"live"}));
    assert_eq!(tail.len(), 1000);
    assert_eq!(latest["replay"]["truncated"], true);
    assert_eq!(latest["replay"]["first_seq"], tail[0]["seq"]);
    let until = (tail[0]["seq"].as_str().unwrap().parse::<u64>().unwrap() - 1).to_string();
    let (_, head) = history(
        &mut child,
        json!({"session_id":sid,"after_seq":"0","replay_until_seq":until,"subscription_id":"live"}),
    );
    assert_eq!(head.len(), 5);
    assert_eq!(head[0]["run_id"], runs[0]);
    let bound = latest["watermark_seq"].clone();
    let (first, page) = history(&mut child, json!({"session_id":sid,"after_seq":"0","replay_until_seq":bound}));
    let (last, remainder) = history(
        &mut child,
        json!({"session_id":sid,"after_seq":first["replay"]["next_after_seq"],"replay_until_seq":bound}),
    );
    assert!(last["replay"]["next_after_seq"].is_null());
    assert_eq!(
        page.iter().chain(&remainder).map(|frame| frame["seq"].clone()).collect::<Vec<_>>(),
        head.iter().chain(&tail).map(|frame| frame["seq"].clone()).collect::<Vec<_>>()
    );
    let (filtered, run) =
        history(&mut child, json!({"session_id":sid,"after_seq":"0","run_id":runs[0],"replay_until_seq":bound}));
    assert_eq!(run.len(), 3);
    assert_eq!(filtered["replay"]["truncated"], false);
    assert!(run.iter().all(|event| event["run_id"] == runs[0]));

    let started = child.request("run/start", json!({"session_id":sid,"text":"test"}));
    let rid = started["result"]["target"]["run_id"].as_str().unwrap();
    let ack = child.request(
        "event/subscribe",
        json!({"session_id":sid,"after_seq":bound,"run_id":rid,"subscription_id":"handoff"}),
    );
    let watermark = ack["result"]["watermark_seq"].as_str().unwrap().parse::<u64>().unwrap();
    let count = ack["result"]["replay"]["count"].as_u64().unwrap() as usize;
    assert_eq!(child.wait_finished(rid)["status"], "done");
    child.request("ping", json!({}));
    let mut live_count = 0;
    let mut seqs = Vec::new();
    for frame in &child.notifications {
        let params = &frame["params"];
        if frame["method"] != "session/event" || params["run_id"] != rid {
            continue;
        }
        let Some(seq) = params["seq"].as_str().map(|seq| seq.parse::<u64>().unwrap()) else { continue };
        match params["subscription_id"].as_str() {
            Some("handoff") => {
                assert_eq!(seq <= watermark, seqs.len() < count);
                seqs.push(seq);
            }
            Some("live") => live_count += 1,
            _ => {}
        }
    }
    assert_eq!(seqs.len(), 3);
    assert_eq!(live_count, 3);
    assert!(seqs.windows(2).all(|pair| pair[0] < pair[1]));

    drop(model);
    child.close();
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn slow_stdout_consumer_does_not_block_run_cancel() {
    let base = std::env::temp_dir().join(format!("djg-d10-{}", djg_core::new_id()));
    let (model, config_toml) = start_model_server("unused", false);
    std::fs::create_dir_all(base.join("home")).unwrap();
    std::fs::write(base.join("home").join("config.toml"), &config_toml).unwrap();
    let mut slow = StdioChild::spawn(&base, &[]);
    let sid2 =
        slow.request("session/create", json!({"workspace": "."}))["result"]["session_id"].as_str().unwrap().to_owned();
    slow.request("event/subscribe", json!({"session_id": sid2, "subscription_id": "sub-slow"}));
    let started = slow.request("run/start", json!({"session_id": sid2, "text": "flood"}));
    let target = started["result"]["target"].clone();
    let rid2 = target["run_id"].as_str().unwrap().to_owned();

    // 暂停读取 stdout 1.5 秒让 stdout 管道与瞬态队列积满，然后发 run/cancel。
    std::thread::sleep(Duration::from_millis(1500));
    let cancel_id = slow.send("run/cancel", json!({"target": target}));

    // stdout 仍不读的情况下，模型 HTTP 流也应因取消而中止（证明取消未被 stdout 背压阻塞）。
    let abort_deadline = Instant::now() + Duration::from_secs(5);
    while !model.aborted.load(Ordering::SeqCst) && Instant::now() < abort_deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(model.aborted.load(Ordering::SeqCst), "cancel was blocked behind slow stdout");

    // 恢复读取 stdout：取消应答与 interrupted 终态都在超时内送达。
    let unpause = Instant::now();
    let mut saw_cancel_resp = false;
    let mut saw_interrupted = false;
    while Instant::now() < unpause + Duration::from_secs(8) && !(saw_cancel_resp && saw_interrupted) {
        let frame = slow.read_line();
        if frame.get("id").and_then(Value::as_str) == Some(&cancel_id) {
            assert_eq!(frame["result"]["result"], "accepted");
            saw_cancel_resp = true;
        }
        if frame["method"] == "run/finished" && frame["params"]["run_id"] == json!(rid2) {
            assert_eq!(frame["params"]["status"], "interrupted");
            assert_eq!(frame["params"]["model_request_count"], 1);
            assert_eq!(frame["params"]["failed_request_count"], 0);
            saw_interrupted = true;
        }
    }
    assert!(saw_cancel_resp && saw_interrupted, "missing cancel response or interrupted terminal");
    assert!(unpause.elapsed() < Duration::from_secs(8));
    slow.close();
    let _ = std::fs::remove_dir_all(&base);
}
