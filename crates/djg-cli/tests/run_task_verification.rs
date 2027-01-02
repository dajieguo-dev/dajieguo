//! `djg run` 统一验证参数集成测试：本地 OpenAI SSE mock + 独立临时 DAJIEGUO_HOME。

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct MockServer {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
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

fn write_sse(stream: &mut TcpStream, body: &Value) -> bool {
    stream.write_all(format!("data: {body}\n\n").as_bytes()).is_ok()
}

fn model_conn(mut stream: TcpStream, tool_calls: &AtomicUsize) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let req = read_http_request(&mut stream);
    if !req.starts_with("POST") {
        return;
    }
    let is_slow = req.contains("SLOW_MODEL_REPLY");
    // 非对话标题/辅助请求保持快速返回文本；SLOW 模式延迟首块触发单轮超时。
    let want_tool = req.contains("USE_TOOL_ONCE") && tool_calls.fetch_add(1, Ordering::SeqCst) == 0;
    if is_slow {
        std::thread::sleep(Duration::from_secs(4));
    }
    if stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").is_err() {
        return;
    }
    if want_tool {
        let _ = write_sse(
            &mut stream,
            &json!({
                "id": "fixture", "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {"tool_calls": [{
                    "index": 0, "id": "call_1", "type": "function",
                    "function": {"name": "read", "arguments": "{\"path\":\"a.txt\"}"}
                }]}, "finish_reason": null}]
            }),
        );
        let _ = write_sse(
            &mut stream,
            &json!({"id": "fixture", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        );
    } else {
        let _ = write_sse(
            &mut stream,
            &json!({"id": "fixture", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {"content": "模型回复完成"}}]}),
        );
        let _ = write_sse(
            &mut stream,
            &json!({"id": "fixture", "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]}),
        );
        let _ = write_sse(
            &mut stream,
            &json!({"id": "fixture", "object": "chat.completion.chunk", "choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 4, "total_tokens": 14}}),
        );
    }
    let _ = stream.write_all(b"data: [DONE]\n\n");
}

fn start_model_server() -> (MockServer, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let thread_stop = stop.clone();
    std::thread::spawn(move || {
        while !thread_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let tool_calls = tool_calls.clone();
                    std::thread::spawn(move || model_conn(stream, &tool_calls));
                }
                Err(_) => std::thread::sleep(Duration::from_millis(5)),
            }
        }
    });
    let config = format!(
        "[defaults]\nprovider = \"fixture\"\nmodel = \"fixture\"\n[agent]\nauto_title = false\n[providers.fixture]\nprotocol = \"openai-chat\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\n[[providers.fixture.models]]\nid = \"fixture\"\n"
    );
    (MockServer { port, stop }, config)
}

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let p = std::env::temp_dir().join(format!("djg-run-verify-{tag}-{}", djg_core::new_id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_djg(home: &Path, cwd: &Path, extra: &[&str], prompt: &str) -> Output {
    let mut args = vec!["run", "--mode", "auto", "--json"];
    args.extend_from_slice(extra);
    args.push(prompt);
    Command::new(env!("CARGO_BIN_EXE_djg"))
        .env("DAJIEGUO_HOME", home)
        .env_remove("DAJIEGUO_LOGIN_CODE")
        .current_dir(cwd)
        .args(&args)
        .output()
        .expect("run djg")
}

fn finished_line(out: &Output) -> Value {
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines().rev() {
        if let Ok(v) = serde_json::from_str::<Value>(line)
            && v.get("type").and_then(Value::as_str) == Some("run_finished")
        {
            return v;
        }
    }
    panic!("no run_finished line in stdout={} stderr={}", stdout, String::from_utf8_lossy(&out.stderr));
}

fn setup(tag: &str) -> (TempDir, MockServer) {
    let dir = TempDir::new(tag);
    let home = dir.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let (server, config) = start_model_server();
    fs::write(home.join("config.toml"), config).unwrap();
    (dir, server)
}

#[test]
fn 验证通过失败与未配置验证器的退出码和_json_字段分离() {
    let (dir, _server) = setup("codes");
    let home = dir.path().join("home");
    let cwd = dir.path();

    let ok = run_djg(&home, cwd, &["--verify-cmd", "ok=exit 0", "--require-verification"], "run ok");
    assert_eq!(ok.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&ok.stderr));
    let line = finished_line(&ok);
    assert_eq!(line["status"], json!("done"));
    assert_eq!(line["verification_status"], json!("passed"));
    assert_eq!(line["verification_grade"], json!("passed"));
    assert_eq!(line["verified_delivered"], json!(true));
    let run_id = line["run_id"].as_str().expect("run_id 输出").to_owned();
    assert!(line.get("model_reply_count").is_some(), "保留旧 JSON 字段");
    assert!(line.get("model_request_count").is_some(), "账本派发数可用时输出");

    // 证据落盘按精确 run_id 可读且验证报告一致。
    let mut found_evidence = false;
    fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
        for e in fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_file() && p.file_name().and_then(|s| s.to_str()) == Some(name) {
                return Some(p);
            }
            if p.is_dir()
                && let Some(hit) = find_file(&p, name)
            {
                return Some(hit);
            }
        }
        None
    }
    if let Some(p) = find_file(&home, &format!("{run_id}.json")) {
        let v: Value = serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap();
        assert!(v.get("session_id").is_some(), "文件应是运行证据 JSON");
        assert_eq!(v["run_id"].as_str(), Some(run_id.as_str()));
        assert_eq!(v["verification"]["status"].as_str(), Some("passed"));
        found_evidence = true;
    }
    assert!(found_evidence, "应按精确 run_id 找到落盘证据");

    // 模型回复完成（Done），但验证命令退出码不符 -> 退出码 3，验证 Failed。
    let bad = run_djg(&home, cwd, &["--verify-cmd", "exit 5"], "run bad verify");
    assert_eq!(
        bad.status.code(),
        Some(3),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&bad.stdout),
        String::from_utf8_lossy(&bad.stderr)
    );
    let bad_line = finished_line(&bad);
    assert_eq!(bad_line["status"], json!("done"));
    assert_eq!(bad_line["verification_status"], json!("failed"));
    assert_eq!(bad_line["verification_grade"], json!("failed"));
    assert_eq!(bad_line["verified_delivered"], json!(false));

    // 预期文件存在性：不存在时失败，补齐后通过。
    let missing_file = run_djg(&home, cwd, &["--expect-file", "deliverable.txt"], "need file");
    assert_eq!(missing_file.status.code(), Some(3));
    fs::write(cwd.join("deliverable.txt"), "payload\n").unwrap();
    let has_file = run_djg(&home, cwd, &["--expect-file", "deliverable.txt"], "check file now");
    assert_eq!(has_file.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&has_file.stderr));

    // 无验证器且未要求验证：保持执行终态退出码 0，验证等级 unverified。
    let plain = run_djg(&home, cwd, &[], "plain run");
    assert_eq!(plain.status.code(), Some(0));
    let plain_line = finished_line(&plain);
    assert_eq!(plain_line["verification_status"], json!("unverified"));
    assert_eq!(plain_line["verification_grade"], json!("unverified"));
    assert_eq!(plain_line["verified_delivered"], json!(false));

    // --require-verification 缺验证条件 -> 前置参数错误码 2。
    let missing = run_djg(&home, cwd, &["--require-verification"], "no verifier");
    assert_eq!(missing.status.code(), Some(2));
}

#[test]
fn 内置检查项与未知检查项映射到对应验证结论() {
    let (dir, _server) = setup("checks");
    let home = dir.path().join("home");
    let cwd = dir.path();
    fs::write(cwd.join("ok.json"), "{\"hello\":1}").unwrap();
    let ok = run_djg(&home, cwd, &["--check-item", "json_valid:{\"path\":\"ok.json\"}"], "check json");
    assert_eq!(ok.status.code(), Some(0), "stderr={}", String::from_utf8_lossy(&ok.stderr));

    let unknown = run_djg(&home, cwd, &["--check-item", "no_such_host_check"], "unknown check");
    assert_eq!(unknown.status.code(), Some(3), "未注册检查项非零退出且不冒充 Failed");
    let line = finished_line(&unknown);
    assert_eq!(line["verification_status"], json!("needs_review"));
    assert_eq!(line["verification_grade"], json!("needs_review"));
}

#[test]
fn 单轮超时与最大步数上限生效() {
    let (dir, _server) = setup("limits");
    let home = dir.path().join("home");
    let cwd = dir.path();
    fs::write(cwd.join("a.txt"), "hello\n").unwrap();

    let start = Instant::now();
    let timed = run_djg(&home, cwd, &["--timeout-secs", "1"], "SLOW_MODEL_REPLY please");
    assert!(start.elapsed() < Duration::from_secs(15), "单轮超时应及时结束");
    assert_eq!(
        timed.status.code(),
        Some(130),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&timed.stdout),
        String::from_utf8_lossy(&timed.stderr)
    );
    let tline = finished_line(&timed);
    assert_eq!(tline["status"], json!("interrupted"));
    assert_eq!(tline["verified_delivered"], json!(false));
    assert_eq!(tline["verification_grade"], json!("unverified"));

    let capped = run_djg(&home, cwd, &["--max-steps", "1"], "USE_TOOL_ONCE now");
    let out = String::from_utf8_lossy(&capped.stdout);
    let hit_step_limit = out
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .any(|v| v["event"]["type"] == json!("turn_finished") && v["event"]["failure"] == json!("step_limit"));
    assert!(
        hit_step_limit,
        "max_steps=1 应在第一步工具后触发上限：stdout={out} stderr={}",
        String::from_utf8_lossy(&capped.stderr)
    );
    assert_ne!(capped.status.code(), Some(0), "触发步数上限不能按成功退出");
}
