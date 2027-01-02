//! stdio 有界队列声明、跨进程持久恢复、Running 孤儿中断终态与并发会话/取消隔离集成测试。
//! 全程使用系统临时目录与回环 HTTP 模型，不读写真实 `~/.dajieguo`。

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct TempTree(PathBuf);

impl TempTree {
    fn new(label: &str) -> Self {
        let p = std::env::temp_dir().join(format!("djg-{label}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Loopback {
    port: u16,
    stop: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl Loopback {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let s = thread_stop.clone();
                        thread::spawn(move || serve_http(stream, s));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });
        Self { port, stop, accept_thread: Some(handle) }
    }

    fn write_config(&self, home: &Path) {
        std::fs::create_dir_all(home).unwrap();
        std::fs::write(
            home.join("config.toml"),
            format!(
                r#"
[defaults]
provider = "fixture"
model = "fixture"
[providers.fixture]
protocol = "openai-chat"
base_url = "http://127.0.0.1:{}/v1"
[[providers.fixture.models]]
id = "fixture"
"#,
                self.port
            ),
        )
        .unwrap();
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.accept_thread.take() {
            let _ = h.join();
        }
    }
}

fn sse_body(text: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = text.chars().collect();
    for chunk in chars.chunks(4) {
        let part: String = chunk.iter().collect();
        let payload = json!({
            "id": "fixture", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {"content": part}}],
        });
        out.push_str(&format!("data: {payload}\n\n"));
    }
    out.push_str(&format!(
        "data: {}\n\n",
        json!({
            "id": "fixture", "object": "chat.completion.chunk",
            "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
        })
    ));
    out.push_str(&format!(
        "data: {}\n\ndata: [DONE]\n\n",
        json!({
            "id": "fixture", "object": "chat.completion.chunk", "choices": [],
            "usage": {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15},
        })
    ));
    out
}

fn serve_http(mut stream: TcpStream, stop: Arc<AtomicBool>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if buf.len() > 1024 * 1024 {
                    return;
                }
            }
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_len = headers
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") { v.trim().parse::<usize>().ok() } else { None }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        match stream.read(&mut tmp) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }
    let req: Value =
        serde_json::from_slice(&buf[header_end..(header_end + content_len).min(buf.len())]).unwrap_or_default();
    let prompt = req["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "user")
        .filter_map(|m| m["content"].as_str())
        .next_back()
        .unwrap_or("")
        .to_owned();

    if prompt.contains("hang") {
        let started = Instant::now();
        while !stop.load(Ordering::SeqCst) && started.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_millis(20));
        }
        return;
    }
    let body = sse_body(&format!("reply-for-{prompt}"));
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

struct Proc {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Value>,
    notes: Vec<Value>,
    next_id: u64,
    stderr_path: PathBuf,
}

impl Proc {
    fn spawn(ws: &Path, home: &Path, extra_env: &[(&str, &str)]) -> Self {
        let stderr_path = home.join(format!("serve-stderr-{}.log", djg_core::new_id()));
        let err_file = std::fs::File::create(&stderr_path).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_djg"));
        cmd.args(["serve", "--stdio"])
            .current_dir(ws)
            .env_clear()
            .env("HOME", home.parent().unwrap_or(home))
            .env("USERPROFILE", home.parent().unwrap_or(home))
            .env("DAJIEGUO_HOME", home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(err_file));
        for key in ["PATH", "SystemRoot", "COMSPEC", "PATHEXT", "TMPDIR", "TMP", "TEMP"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(v) = serde_json::from_str::<Value>(&line)
                            && tx.send(v).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });
        Self { child: Some(child), stdin: Some(input), rx, notes: Vec::new(), next_id: 0, stderr_path }
    }

    fn send_raw(&mut self, v: &Value) {
        let line = format!("{}\n", v);
        self.stdin.as_mut().unwrap().write_all(line.as_bytes()).unwrap();
        self.stdin.as_mut().unwrap().flush().unwrap();
    }

    fn recv_one(&self, timeout: Duration) -> Value {
        self.rx.recv_timeout(timeout).unwrap_or_else(|e| {
            panic!("stdio 响应超时: {e}, stderr={}", self.stderr_tail());
        })
    }

    fn next_for_id(&mut self, id: u64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "等待 id={id} 响应超时; stderr={}", self.stderr_tail());
            let v = self.recv_one(remaining);
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v;
            }
            self.notes.push(v);
        }
    }

    fn call_raw(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        let id = self.next_id;
        self.send_raw(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.next_for_id(id, Duration::from_secs(25))
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let r = self.call_raw(method, params);
        assert!(r.get("error").is_none(), "{method} 返回错误: {r}; stderr={}", self.stderr_tail());
        r["result"].clone()
    }

    fn initialize(&mut self) -> Value {
        self.call("initialize", json!({"protocol_version": {"major": 1, "minor": 0}, "client_name": "recovery-test"}))
    }

    fn pump_for(&mut self, dur: Duration) {
        let deadline = Instant::now() + dur;
        while let Some(rem) = deadline.checked_duration_since(Instant::now()) {
            match self.rx.recv_timeout(rem) {
                Ok(v) => self.notes.push(v),
                Err(_) => break,
            }
        }
    }

    fn status(&mut self, run_id: &str, session_id: Option<&str>) -> Value {
        let mut params = json!({"run_id": run_id});
        if let Some(sid) = session_id {
            params["session_id"] = json!(sid);
        }
        self.call("run/status", params)
    }

    fn wait_terminal(&mut self, run_id: &str, sid: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let st = self.status(run_id, Some(sid));
            if st["status"] != "running" {
                return st;
            }
            assert!(Instant::now() < deadline, "运行 {run_id} 超时未完成: {st}");
            thread::sleep(Duration::from_millis(40));
        }
    }

    fn kill_now(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        drop(self.stdin.take());
    }

    fn stderr_tail(&self) -> String {
        std::fs::read_to_string(&self.stderr_path).unwrap_or_default().chars().take(2000).collect()
    }

    fn shutdown(mut self) {
        let r = self.call("shutdown", Value::Null);
        assert_eq!(r["ok"], true, "shutdown 异常: {r}");
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.as_mut().unwrap().try_wait().unwrap() {
                assert!(status.success(), "serve 退出码非 0: {status}; stderr={}", self.stderr_tail());
                self.child = None;
                return;
            }
            assert!(Instant::now() < deadline, "serve shutdown 未退出; stderr={}", self.stderr_tail());
            thread::sleep(Duration::from_millis(30));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn restart_restores_completed_runs_history_and_interrupted_orphan() {
    let tree = TempTree::new("restart");
    let ws = tree.0.join("ws");
    let home = tree.0.join("home");
    std::fs::create_dir_all(&ws).unwrap();
    let model = Loopback::start();
    model.write_config(&home);

    let mut p1 = Proc::spawn(&ws, &home, &[]);
    let init = p1.initialize();
    assert_eq!(init["queue_limits"]["max_event_queue_bytes"], 4 * 1024 * 1024);
    assert_eq!(init["queue_limits"]["max_event_queue_items"], 1024);
    assert_eq!(init["queue_limits"]["max_transient_queued"], 512);
    assert!(init["capabilities"].as_array().unwrap().contains(&json!("approval/resolve")));

    let created = p1.call("session/create", json!({"workspace": "."}));
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let r1 = p1.call("run/start", json!({"session_id": sid, "text": "first-prompt"}));
    let t1 = r1["target"].clone();
    let run1_id = t1["run_id"].as_str().unwrap().to_owned();
    let done1 = p1.wait_terminal(&run1_id, &sid, Duration::from_secs(15));
    assert_eq!(done1["status"], "done", "首轮完成终态异常: {done1}");
    assert!(done1["text"].as_str().unwrap_or("").contains("first-prompt"));

    // 第二轮让模型挂起，确认 Running 后直接 kill 子进程模拟异常退出（无 TurnFinished 落盘）。
    let r2 = p1.call("run/start", json!({"session_id": sid, "text": "hang-second"}));
    let run2_id = r2["target"]["run_id"].as_str().unwrap().to_owned();
    let mut running_seen = false;
    for _ in 0..100 {
        if p1.status(&run2_id, Some(&sid))["status"] == "running" {
            running_seen = true;
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(running_seen, "挂起轮次应处于 running");
    p1.kill_now();

    let mut p2 = Proc::spawn(&ws, &home, &[]);
    p2.initialize();
    let resumed = p2.call("session/resume", json!({"session_id": sid}));
    assert_eq!(resumed["session_id"], sid);
    let restored1 = p2.status(&run1_id, None);
    assert_eq!(restored1["status"], "done", "重启后已完成轮次终态丢失: {restored1}");
    assert_eq!(restored1["text"], done1["text"]);
    let restored1_by_result = p2.call("run/result", json!({"session_id": sid, "run_id": run1_id}));
    assert_eq!(restored1_by_result["status"], "done");
    let orphan = p2.status(&run2_id, None);
    assert_eq!(orphan["status"], "interrupted", "孤儿 Running 必须返回中断终态: {orphan}");
    assert_eq!(orphan["failure"], "process_interrupted");
    // 带 session_id 也一致。
    assert_eq!(p2.status(&run2_id, Some(&sid))["status"], "interrupted");

    // 按 replay_limit=2 固定上界分页补读历史：游标前进且不重复，所有回放帧在应答之后到达。
    let mut cursor = "0".to_owned();
    let mut pages = 0;
    let mut all_seqs: Vec<u64> = Vec::new();
    loop {
        pages += 1;
        assert!(pages < 100, "补读游标未推进");
        let ack = p2.call(
            "event/subscribe",
            json!({
                "session_id": sid, "after_seq": cursor,
                "replay_until_seq": "1000000000", "replay_limit": 2,
                "subscription_id": format!("bf-{pages}"),
            }),
        );
        let window = &ack["replay"];
        let count = window["count"].as_u64().unwrap() as usize;
        assert!(count <= 2, "replay_limit 未生效: {window}");
        for _ in 0..count {
            let frame = p2.recv_one(Duration::from_secs(5));
            assert_eq!(frame["method"], "session/event", "应答后应先收到回放帧: {frame}");
            all_seqs.push(frame["params"]["seq"].as_str().unwrap().parse::<u64>().unwrap());
        }
        match window.get("next_after_seq").and_then(Value::as_str) {
            Some(next) => cursor = next.to_owned(),
            None => break,
        }
    }
    assert!(pages > 1, "应有多页历史，实际 {pages} 页");
    for w in all_seqs.windows(2) {
        assert!(w[0] < w[1], "补读序号应严格递增且不重复: {all_seqs:?}");
    }

    // run_id 过滤补读只返回对应轮次的已提交投影。
    let filtered_ack = p2.call(
        "event/subscribe",
        json!({
            "session_id": sid, "run_id": run1_id, "after_seq": "0",
            "replay_until_seq": "1000000000", "replay_limit": 50,
        }),
    );
    let filtered_count = filtered_ack["replay"]["count"].as_u64().unwrap();
    assert!(filtered_count >= 1);
    for _ in 0..filtered_count {
        let frame = p2.recv_one(Duration::from_secs(5));
        assert_eq!(frame["params"]["run_id"], run1_id);
    }

    // 重启后同一会话继续实时订阅并跑新轮次：旧终态不串、新持久序号接在水位之后。
    let live_ack = p2.call("event/subscribe", json!({"session_id": sid, "subscription_id": "live-s1"}));
    let watermark = live_ack["watermark_seq"].as_str().unwrap().parse::<u64>().unwrap();
    let r3 = p2.call("run/start", json!({"session_id": sid, "text": "third-prompt"}));
    let run3_id = r3["target"]["run_id"].as_str().unwrap().to_owned();
    let done3 = p2.wait_terminal(&run3_id, &sid, Duration::from_secs(15));
    assert_eq!(done3["status"], "done");
    assert!(done3["text"].as_str().unwrap_or("").contains("third-prompt"));
    assert_eq!(p2.status(&run1_id, Some(&sid))["status"], "done");
    assert_eq!(p2.status(&run2_id, Some(&sid))["status"], "interrupted");

    p2.pump_for(Duration::from_millis(200));
    let has_live_after_watermark = p2.notes.iter().any(|n| {
        n["method"] == "session/event"
            && n["params"]["subscription_id"] == "live-s1"
            && n["params"]["seq"].as_str().and_then(|s| s.parse::<u64>().ok()).is_some_and(|seq| seq > watermark)
    });
    assert!(has_live_after_watermark, "重启后实时订阅未收到水位之后的持久事件");
    p2.shutdown();
}

#[test]
fn two_concurrent_sessions_do_not_cross_streams_and_cancel_stays_scoped() {
    let tree = TempTree::new("concurrent");
    let ws = tree.0.join("ws");
    let home = tree.0.join("home");
    std::fs::create_dir_all(&ws).unwrap();
    let model = Loopback::start();
    model.write_config(&home);

    let mut p = Proc::spawn(&ws, &home, &[]);
    p.initialize();
    let s_a = p.call("session/create", json!({"workspace": "."}))["session_id"].as_str().unwrap().to_owned();
    let s_b = p.call("session/create", json!({"workspace": "."}))["session_id"].as_str().unwrap().to_owned();
    assert_ne!(s_a, s_b);
    p.call("event/subscribe", json!({"session_id": s_a, "subscription_id": "sub-a"}));
    p.call("event/subscribe", json!({"session_id": s_b, "subscription_id": "sub-b"}));

    let t_a = p.call("run/start", json!({"session_id": s_a, "text": "alpha-task"}))["target"].clone();
    let t_b = p.call("run/start", json!({"session_id": s_b, "text": "beta-task"}))["target"].clone();
    let r_a_id = t_a["run_id"].as_str().unwrap().to_owned();
    let r_b_id = t_b["run_id"].as_str().unwrap().to_owned();

    let done_a = p.wait_terminal(&r_a_id, &s_a, Duration::from_secs(15));
    let done_b = p.wait_terminal(&r_b_id, &s_b, Duration::from_secs(15));
    assert_eq!(done_a["status"], "done");
    assert_eq!(done_b["status"], "done");
    assert!(
        done_a["text"].as_str().unwrap().contains("alpha-task")
            && !done_a["text"].as_str().unwrap().contains("beta-task")
    );
    assert!(
        done_b["text"].as_str().unwrap().contains("beta-task")
            && !done_b["text"].as_str().unwrap().contains("alpha-task")
    );

    p.pump_for(Duration::from_millis(200));
    let frames_for = |sub_id: &str| -> Vec<&Value> {
        p.notes.iter().filter(|n| n["method"] == "session/event" && n["params"]["subscription_id"] == sub_id).collect()
    };
    let sub_a_frames = frames_for("sub-a");
    let sub_b_frames = frames_for("sub-b");
    assert!(!sub_a_frames.is_empty() && !sub_b_frames.is_empty(), "两个订阅都应收到事件");
    assert!(sub_a_frames.iter().all(|f| f["params"]["session_id"] == s_a), "sub-a 混入其他会话事件");
    assert!(sub_b_frames.iter().all(|f| f["params"]["session_id"] == s_b), "sub-b 混入其他会话事件");
    assert!(sub_a_frames.iter().any(|f| f["params"]["category"] == "result" && f["params"]["run_id"] == r_a_id));
    assert!(!sub_b_frames.iter().any(|f| f["params"]["run_id"] == r_a_id && f["params"]["category"] == "result"));

    // 两个会话各自挂起一个运行：伪造跨会话 target 不能取消 B；取消 A 不影响 B，取消 B 才停 B。
    let h_a = p.call("run/start", json!({"session_id": s_a, "text": "hang-A"}))["target"].clone();
    let h_b = p.call("run/start", json!({"session_id": s_b, "text": "hang-B"}))["target"].clone();
    for (t, sid) in [(&h_a, &s_a), (&h_b, &s_b)] {
        let rid = t["run_id"].as_str().unwrap();
        let mut ok = false;
        for _ in 0..100 {
            if p.status(rid, Some(sid))["status"] == "running" {
                ok = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(ok, "挂起运行应处于 running");
    }

    let wrong_target = json!({
        "root_session_id": s_a,
        "run_id": h_b["run_id"],
        "expected_revision": h_b["expected_revision"],
    });
    let wrong_cancel = p.call("run/cancel", json!({"target": wrong_target}));
    assert_ne!(wrong_cancel["result"], "accepted", "跨会话归属错误的 run_id 不应受理取消: {wrong_cancel}");
    p.pump_for(Duration::from_millis(200));
    assert_eq!(p.status(h_b["run_id"].as_str().unwrap(), Some(&s_b))["status"], "running", "错误 target 影响了 B 会话");

    let cancel_a = p.call("run/cancel", json!({"target": h_a}));
    assert_eq!(cancel_a["result"], "accepted");
    let term_a = p.wait_terminal(h_a["run_id"].as_str().unwrap(), &s_a, Duration::from_secs(10));
    assert_eq!(term_a["status"], "interrupted");
    assert_eq!(p.status(h_b["run_id"].as_str().unwrap(), Some(&s_b))["status"], "running", "取消 A 串到了 B");

    let cancel_b = p.call("run/cancel", json!({"target": h_b}));
    assert_eq!(cancel_b["result"], "accepted");
    assert_eq!(
        p.wait_terminal(h_b["run_id"].as_str().unwrap(), &s_b, Duration::from_secs(10))["status"],
        "interrupted"
    );
    p.shutdown();
}
