//! `djg serve --stdio` 补充协议测试：非法帧、通知、UTF-8 拆包、超长帧恢复与本地会话错误路径。
//! 子进程通过 RAII 守护，测试 panic 时也会 kill/wait 并清理临时目录；所有读行带超时。

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct ServeProc {
    child: Child,
    input: Option<ChildStdin>,
    rx: Receiver<String>,
    dir: PathBuf,
}

impl ServeProc {
    fn spawn() -> Self {
        Self::spawn_in_workspace(".")
    }

    fn spawn_in_workspace(sub: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-stdio-extra-{}", djg_core::new_id()));
        let root = if sub == "." { dir.join("ws") } else { dir.join("ws").join(sub) };
        fs::create_dir_all(&root).unwrap();
        let home = dir.join("home");
        let err_file = fs::File::create(dir.join("stderr.log")).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_djg"));
        cmd.env_clear();
        for key in ["PATH", "SystemRoot"] {
            if let Some(v) = std::env::var_os(key) {
                cmd.env(key, v);
            }
        }
        for key in ["TMPDIR", "TMP", "TEMP"] {
            cmd.env(key, &dir);
        }
        let mut child = cmd
            .args(["serve", "--stdio"])
            .current_dir(&root)
            .env("HOME", &dir)
            .env("USERPROFILE", &dir)
            .env("DAJIEGUO_HOME", &home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(err_file))
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Self { child, input: Some(input), rx, dir }
    }

    fn root(&self) -> PathBuf {
        // current_dir 可能为子目录，因此通过当前目录不可知时保存工作根；测试只使用 "." 与已建子目录名。
        self.dir.join("ws")
    }

    fn write_raw(&mut self, bytes: &[u8]) {
        self.input.as_mut().unwrap().write_all(bytes).unwrap();
        self.input.as_mut().unwrap().flush().unwrap();
    }

    fn send_value(&mut self, v: &Value) {
        self.write_raw(format!("{v}\n").as_bytes());
    }

    fn next_value(&self) -> Value {
        let line = self.rx.recv_timeout(Duration::from_secs(20)).expect("超时未收到 stdio 响应行");
        serde_json::from_str(&line).unwrap_or_else(|e| panic!("响应不是合法 JSON: {e}: {line}"))
    }

    fn assert_no_response(&self) {
        match self.rx.recv_timeout(Duration::from_millis(250)) {
            Err(RecvTimeoutError::Timeout) => {}
            other => panic!("不应收到响应，实际收到：{other:?}"),
        }
    }

    fn request(&mut self, id: impl Into<Value>, method: &str, params: Option<Value>) -> Value {
        let mut v = json!({"jsonrpc": "2.0", "id": id.into(), "method": method});
        if let Some(p) = params {
            v["params"] = p;
        }
        self.send_value(&v);
        self.next_value()
    }

    fn initialize(&mut self) -> Value {
        let r = self.request(100, "initialize", None);
        assert_eq!(r["id"], 100, "initialize 失败: {r}");
        r
    }

    fn shutdown_and_finish(mut self) {
        let r = self.request(999, "shutdown", None);
        assert_eq!(r["result"], json!({"type": "ok", "ok": true}), "shutdown 响应异常: {r}");
        drop(self.input.take());
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "serve 退出码非 0: {status}");
                assert!(self.rx.recv_timeout(Duration::from_millis(100)).is_err(), "shutdown 后不应再有输出");
                let stderr = fs::read_to_string(self.dir.join("stderr.log")).unwrap_or_default();
                assert!(!stderr.contains("panicked"), "服务 stderr 不应有 panic: {stderr}");
                return;
            }
            if Instant::now() > deadline {
                panic!("shutdown 后进程未在超时内退出");
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for ServeProc {
    fn drop(&mut self) {
        drop(self.input.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn err_code(v: &Value) -> i64 {
    v["error"]["code"].as_i64().unwrap_or_else(|| panic!("缺少 error.code: {v}"))
}

#[test]
fn 未初始化前的_ping_与空行_错误帧与通知不响应() {
    let mut s = ServeProc::spawn();
    // 空行与纯空白行直接忽略，无响应
    s.write_raw(b"\n   \t  \n");
    s.assert_no_response();

    // ping 在 initialize 之前也允许
    let pong = s.request(1, "ping", None);
    assert_eq!(pong, json!({"jsonrpc": "2.0", "id": 1, "result": {"type": "pong", "pong": true}}));

    // 未初始化业务请求返回 -32002
    let r = s.request(2, "session/list", None);
    assert_eq!(err_code(&r), -32002);
    assert_eq!(r["error"]["data"]["client_code"], "invalid_request");

    // 非对象 JSON -> -32600
    for body in ["[1,2]", "\"text\"", "123", "true"] {
        s.write_raw(format!("{body}\n").as_bytes());
        let r = s.next_value();
        assert_eq!(err_code(&r), -32600, "body={body}");
        assert_eq!(r["id"], Value::Null);
    }

    // 非法 JSON 不泄漏原文内容
    s.write_raw(b"{\"broken\": \"SECRET_LEAK_CHECK\n");
    let r = s.next_value();
    assert_eq!(err_code(&r), -32700);
    assert!(!r.to_string().contains("SECRET_LEAK_CHECK"));

    // jsonrpc 版本错误 / 缺 method -> -32600
    s.send_value(&json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}));
    let r = s.next_value();
    assert_eq!(err_code(&r), -32600);
    assert_eq!(r["id"], 1);

    s.send_value(&json!({"jsonrpc": "2.0", "id": 7}));
    assert_eq!(err_code(&s.next_value()), -32600);

    // 显式 id: null 是合法请求，响应 id 也为 null
    s.send_value(&json!({"jsonrpc": "2.0", "id": null, "method": "ping"}));
    let r = s.next_value();
    assert!(r.get("id").is_some_and(Value::is_null), "应回显 id:null: {r}");
    assert_eq!(r["result"]["pong"], true);

    // 字符串 id 与布尔/数组非法 id
    let pong = s.request("str-id-中文", "ping", None);
    assert_eq!(pong["id"], "str-id-中文");
    for bad_id in [json!(true), json!([1]), json!({"k": 1})] {
        s.send_value(&json!({"jsonrpc": "2.0", "id": bad_id, "method": "ping"}));
        let r = s.next_value();
        assert_eq!(err_code(&r), -32600);
        assert!(r["id"].is_null());
    }

    // 通知（无 id）一律不产生响应；随后带 id 请求正常响应证明服务仍存活
    s.send_value(&json!({"jsonrpc": "2.0", "method": "ping"}));
    s.send_value(&json!({"jsonrpc": "2.0", "method": "unknown/notify"}));
    s.send_value(&json!({"jsonrpc": "2.0", "method": "not-jsonrpc"}));
    // 无 id 且 jsonrpc 错误 -> 不响应
    s.write_raw(b"{\"jsonrpc\":\"1.0\",\"method\":\"ping\"}\n");
    s.assert_no_response();
    let pong = s.request(42, "ping", None);
    assert_eq!(pong["id"], 42);

    s.shutdown_and_finish();
}

#[test]
fn 分帧边界_utf8_多字节拆包_crlf_非utf8_与超长帧恢复() {
    let mut s = ServeProc::spawn();
    let init = s.initialize();
    let caps = init["result"]["capabilities"].as_array().unwrap().clone();
    for expected in ["session/create", "session/list", "session/resume", "run/start", "run/cancel"] {
        assert!(caps.iter().any(|c| c.as_str() == Some(expected)), "capabilities 缺少 {expected}");
    }
    // 重复初始化拒绝
    let dup = s.request(101, "initialize", None);
    assert_eq!(err_code(&dup), -32600);
    assert_eq!(dup["error"]["message"], "already initialized");

    // 同一写缓冲连续多帧 + CRLF + 跨多字节 UTF-8 字符分段写入
    let mut frame = Vec::new();
    frame.extend_from_slice(b"\r\n");
    let f1 = "{\"jsonrpc\":\"2.0\",\"id\":201,\"method\":\"ping\"}\r\n";
    let f2 = "{\"jsonrpc\":\"2.0\",\"id\":\"请求-🚀\",\"method\":\"ping\"}\n";
    frame.extend_from_slice(f1.as_bytes());
    let emoji_pos = f2.find('🚀').unwrap();
    let emoji = &f2.as_bytes()[emoji_pos..emoji_pos + 4];
    frame.extend_from_slice(&f2.as_bytes()[..emoji_pos]);
    s.write_raw(&frame);
    // 先把 emoji 的 UTF-8 序列拆成 1 + 3 字节写入，再补行尾
    s.write_raw(&emoji[..1]);
    thread::sleep(Duration::from_millis(50));
    s.write_raw(&emoji[1..]);
    s.write_raw(&f2.as_bytes()[emoji_pos + 4..]);
    let r1 = s.next_value();
    let r2 = s.next_value();
    assert_eq!(r1["id"], 201);
    assert_eq!(r2["id"], "请求-🚀");

    // 非 UTF-8 字节行返回 -32700 invalid utf-8，服务继续处理后续帧
    s.write_raw(&[0xff, 0xfe, 0x80, b'\n']);
    let r = s.next_value();
    assert_eq!(err_code(&r), -32700);
    assert_eq!(r["error"]["message"], "invalid utf-8");

    // 超长帧（超过 1 MiB 且无换行部分被丢弃）后紧跟合法 ping，不发生帧错位
    let mut payload = vec![b'x'; 1024 * 1024 + 128];
    payload.extend_from_slice(b"\n{\"jsonrpc\":\"2.0\",\"id\":202,\"method\":\"ping\"}\n");
    s.write_raw(&payload);
    let too_big = s.next_value();
    assert_eq!(err_code(&too_big), -32600);
    assert_eq!(too_big["error"]["message"], "message exceeds maximum line size");
    assert_eq!(too_big["id"], Value::Null);
    let pong = s.next_value();
    assert_eq!(pong["id"], 202);
    assert_eq!(pong["result"]["pong"], true);

    s.shutdown_and_finish();
}

#[test]
fn 初始化后_未知方法_参数校验_工作区越界与会话运行本地错误() {
    let mut s = ServeProc::spawn();
    // 在根目录下建一个合法子目录
    let sub_dir = s.root().join("subproj");
    fs::create_dir_all(&sub_dir).unwrap();

    let init = s.initialize();
    assert_eq!(init["result"]["type"], "initialized");

    // 未知方法 -> -32601；已知方法参数错误 -> -32602
    let unknown = s.request(1, "no/such/method", None);
    assert_eq!(err_code(&unknown), -32601);
    assert_eq!(unknown["error"]["data"]["client_code"], "not_supported");
    // run/pause 属于 ClientRequest 但未在 serve 暴露列表 METHODS 中 -> -32601
    let pause = s.request(2, "run/pause", Some(json!({})));
    assert_eq!(err_code(&pause), -32601);

    for params in [Some(json!({})), Some(json!({"workspace": 123})), Some(Value::Null), None] {
        let r = s.request(3, "session/create", params);
        assert_eq!(err_code(&r), -32602, "params 校验应失败: {r}");
    }

    // workspace 为空、纯空白、越界 ".." 或不存在子目录均返回 -32010 + unauthorized
    for ws in ["", "   ", "..", "missing-subdir"] {
        let r = s.request(4, "session/create", Some(json!({"workspace": ws})));
        assert_eq!(err_code(&r), -32010, "ws={ws:?} r={r}");
        assert_eq!(r["error"]["data"]["client_code"], "unauthorized");
        assert_eq!(r["error"]["message"], "workspace unavailable");
    }

    // session/list 支持省略 params 或传 {}，传非空 params 报 -32602
    let empty_list = s.request(5, "session/list", Some(json!({})));
    assert_eq!(empty_list["result"]["type"], "sessions");
    assert_eq!(empty_list["result"]["sessions"], json!([]));
    let bad_list = s.request(6, "session/list", Some(json!({"extra": 1})));
    assert_eq!(err_code(&bad_list), -32602);

    // 在 "." 与 "subproj" 创建会话成功，随后 resume 与 list 一致
    let c1 = s.request(7, "session/create", Some(json!({"workspace": "subproj"})));
    assert_eq!(c1["result"]["type"], "session");
    let sid = c1["result"]["session_id"].as_str().unwrap().to_string();
    let resumed = s.request(8, "session/resume", Some(json!({"session_id": sid})));
    assert_eq!(resumed["result"]["session_id"], sid);
    let not_found = s.request(9, "session/resume", Some(json!({"session_id": "no-such-session"})));
    assert_eq!(err_code(&not_found), -32010);
    assert_eq!(not_found["error"]["data"]["client_code"], "not_found");

    // run/start：未知会话 not_found；空白文本 invalid_request
    let start_unknown = s.request(10, "run/start", Some(json!({"session_id": "no-such", "text": "hi"})));
    assert_eq!(err_code(&start_unknown), -32010);
    assert_eq!(start_unknown["error"]["data"]["client_code"], "not_found");
    let start_empty = s.request(11, "run/start", Some(json!({"session_id": sid, "text": "  \n "})));
    assert_eq!(err_code(&start_empty), -32010);
    assert_eq!(start_empty["error"]["message"], "empty text");
    assert_eq!(start_empty["error"]["data"]["client_code"], "invalid_request");

    // run/cancel：expected_revision 需为字符串（数字会被参数解析拒绝）
    let bad_rev_type = s.request(
        12,
        "run/cancel",
        Some(json!({"target": {"root_session_id": sid, "run_id": "x", "expected_revision": 0}})),
    );
    assert_eq!(err_code(&bad_rev_type), -32602);
    let cancel_bad_uuid = s.request(
        13,
        "run/cancel",
        Some(json!({"target": {"root_session_id": sid, "run_id": "not-a-uuid", "expected_revision": "0"}})),
    );
    assert_eq!(err_code(&cancel_bad_uuid), -32010);
    assert_eq!(cancel_bad_uuid["error"]["message"], "invalid run id");
    let cancel_unknown_sid = s.request(
        14,
        "run/cancel",
        Some(json!({"target": {"root_session_id": "missing", "run_id": "not-a-uuid", "expected_revision": "0"}})),
    );
    assert_eq!(cancel_unknown_sid["error"]["data"]["client_code"], "not_found");

    s.shutdown_and_finish();
}

#[test]
fn 未初始化直接_shutdown_退出码为_0_且关闭输出流() {
    let mut s = ServeProc::spawn();
    let r = s.request("bye", "shutdown", None);
    assert_eq!(r["id"], "bye");
    assert_eq!(r["result"], json!({"type": "ok", "ok": true}));
    drop(s.input.take());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(Instant::now() < deadline, "未初始化 shutdown 超时未退出");
        thread::sleep(Duration::from_millis(20));
    }
    // 进程退出后读端收到 EOF（rx 在 reader 线程结束后断开）
    match s.rx.recv_timeout(Duration::from_secs(2)) {
        Err(RecvTimeoutError::Disconnected) => {}
        other => panic!("期望 stdout EOF 通道断开，实际 {other:?}"),
    }
}
