//! 首次上手端到端验收：全新数据目录 → 配置模型服务商 → 重启配置仍在 → 经真实 localhost HTTP
//! 跑通「读文件 → 改文件 → 总结」→ 审查差异 → 从检查点还原 → JSONL 持久化重开可读，以及模型地址不可达负例。
//!
//! 模型请求全部打到本测试用标准库 `TcpListener` 起的 OpenAI 兼容 SSE 服务，不使用 ScriptedModel 注入；
//! 数据目录与工作区都在 `/tmp`（系统临时目录）下的独立临时目录里，绝不碰真实 `~/.dajieguo`。

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use djg_core::schedule::RunStatus;
use djg_core::{EventKind, Harness, Part, PermissionMode, SandboxMode, SendMode, Session, SessionPatch, ToolDisplay};
use djg_plugins::config::{Config, PROTOCOL_OPENAI_CHAT, ProviderEntry};
use djg_plugins::paths::AppPaths;
use djg_plugins::review::{self, Change, Disk, FileState, Turn};
use djg_plugins::{App, boot_with_plugins, checkpoint, default_plugins};
use serde_json::{Value, json};

const PROVIDER_ID: &str = "onboard-local";
const MODEL_ID: &str = "onboard-chat-model";
const FAKE_KEY: &str = "test-onboarding-key";
const SAMPLE_FILE: &str = "message.txt";
const ORIGINAL_BYTES: &[u8] = b"Hello, worl!\nSecond line untouched.\n";
const EXPECTED_BYTES: &[u8] = b"Hello, world!\nSecond line untouched.\n";
const SUMMARY_TEXT: &str = "已把 message.txt 里的拼写改正为 Hello, world!。";

/// 测试结束（含断言失败 panic）自动清理临时数据目录与工作区。
struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("djg-onboarding-{tag}-{}", djg_core::new_id()));
        fs::create_dir_all(&path).expect("创建临时根目录");
        Self(path)
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.0.join(rel)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct SeenRequest {
    request_line: String,
    authorization: Option<String>,
    body: Value,
}

/// 按对话进度应答的假模型：未读文件先调 `read`（真实 `edit` 工具要求本会话先读过文件），
/// 读完调 `edit`，改完回复简短总结；全部走真实 OpenAI Chat SSE 协议。
struct MockModel {
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    seen: Arc<Mutex<Vec<SeenRequest>>>,
}

impl MockModel {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定随机本地端口");
        let addr = listener.local_addr().expect("读取本地端口");
        listener.set_nonblocking(true).expect("设置非阻塞 accept");
        let stop = Arc::new(AtomicBool::new(false));
        let seen: Arc<Mutex<Vec<SeenRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let stop_flag = stop.clone();
        let log = seen.clone();
        let thread = std::thread::spawn(move || {
            while !stop_flag.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // BSD/macOS 的 accept 会继承监听 socket 的 O_NONBLOCK；必须改回阻塞模式，
                        // 否则请求字节尚未到达时 read 会立刻返回 WouldBlock 被误判为断连。
                        if let Err(e) = stream.set_nonblocking(false) {
                            log::error!("onboarding mock 恢复阻塞模式失败：{e}");
                            continue;
                        }
                        let log = log.clone();
                        std::thread::spawn(move || serve_one(stream, log));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self { addr, stop, thread: Some(thread), seen }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn requests(&self) -> Vec<(String, Option<String>, Value)> {
        self.seen
            .lock()
            .expect("请求记录锁")
            .iter()
            .map(|s| (s.request_line.clone(), s.authorization.clone(), s.body.clone()))
            .collect()
    }
}

impl Drop for MockModel {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // 主动连一次唤醒可能阻塞在 accept 上的监听器（非阻塞模式下也只是保险）。
        let _ = TcpStream::connect(self.addr);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<(String, Option<String>, Value)> {
    stream.set_read_timeout(Some(Duration::from_secs(15))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
    let mut content_length = 0usize;
    let mut authorization = None;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = Some(value.trim().to_owned());
            }
        }
    }
    while buf.len() < head_end + content_length {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let body: Value = serde_json::from_slice(&buf[head_end..head_end + content_length]).ok()?;
    Some((request_line, authorization, body))
}

fn sse_chunk(payload: &Value) -> String {
    format!("data: {payload}\n\n")
}

fn tool_sse(tool_id: &str, name: &str, args_json: &str) -> String {
    let mid = args_json.len() / 2;
    // 只在字符边界切分，保证 UTF-8 安全（这里的参数都是 ASCII）。
    let mid = (0..=mid).rev().find(|i| args_json.is_char_boundary(*i)).unwrap_or(0);
    let (part1, part2) = (&args_json[..mid], &args_json[mid..]);
    let mut out = String::new();
    out.push_str(&sse_chunk(&json!({
        "id": "chatcmpl-onboard",
        "object": "chat.completion.chunk",
        "model": MODEL_ID,
        "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": [{
            "index": 0, "id": tool_id, "type": "function",
            "function": {"name": name, "arguments": part1}
        }]}}]
    })));
    out.push_str(&sse_chunk(&json!({
        "id": "chatcmpl-onboard",
        "object": "chat.completion.chunk",
        "model": MODEL_ID,
        "choices": [{"index": 0, "delta": {"tool_calls": [{
            "index": 0, "function": {"arguments": part2}
        }]}}]
    })));
    out.push_str(&sse_chunk(&json!({
        "id": "chatcmpl-onboard",
        "object": "chat.completion.chunk",
        "model": MODEL_ID,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]
    })));
    out.push_str("data: [DONE]\n\n");
    out
}

fn text_sse(text: &str) -> String {
    let mut out = String::new();
    for piece in [text.chars().take(5).collect::<String>(), text.chars().skip(5).collect::<String>()] {
        if !piece.is_empty() {
            out.push_str(&sse_chunk(&json!({
                "id": "chatcmpl-onboard",
                "object": "chat.completion.chunk",
                "model": MODEL_ID,
                "choices": [{"index": 0, "delta": {"content": piece}}]
            })));
        }
    }
    out.push_str(&sse_chunk(&json!({
        "id": "chatcmpl-onboard",
        "object": "chat.completion.chunk",
        "model": MODEL_ID,
        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
    })));
    out.push_str(&sse_chunk(&json!({
        "id": "chatcmpl-onboard",
        "object": "chat.completion.chunk",
        "model": MODEL_ID,
        "choices": [],
        "usage": {"prompt_tokens": 20, "completion_tokens": 8}
    })));
    out.push_str("data: [DONE]\n\n");
    out
}

fn serve_one(mut stream: TcpStream, log: Arc<Mutex<Vec<SeenRequest>>>) {
    let Some((request_line, authorization, body)) = read_http_request(&mut stream) else {
        return;
    };
    let is_chat = request_line.starts_with("POST ") && request_line.contains("/v1/chat/completions");
    let (status, content_type, payload) = if is_chat {
        let reply = next_reply(&body);
        ("200 OK", "text/event-stream; charset=utf-8", reply)
    } else {
        ("404 Not Found", "application/json", "{\"error\":{\"message\":\"unexpected endpoint\"}}".to_owned())
    };
    log.lock().expect("请求记录锁").push(SeenRequest { request_line, authorization, body });
    // 用 Connection: close + EOF 定帧（不带 Content-Length），客户端读到 EOF 才结束，不会把流复用回连接池；
    // 合并成一次 write_all 后直接正常 drop 关连接（不调用 shutdown(SHUT_RDWR)，避免对端收到 RST 影响后续请求）。
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{payload}"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// 找到最后一条工具结果对应的工具名，决定下一步回 `read`、`edit` 还是总结文本。
fn next_reply(body: &Value) -> String {
    let empty = Vec::new();
    let all = body.get("messages").and_then(Value::as_array).unwrap_or(&empty);
    // 只看本轮（最后一条真实用户消息之后）的工具往来，忽略上一轮历史里的工具结果。
    let user_idx = all
        .iter()
        .rposition(|m| {
            m.get("role").and_then(Value::as_str) == Some("user")
                && m.get("content").and_then(Value::as_str).is_some_and(|t| !t.is_empty())
        })
        .map_or(0, |i| i + 1);
    let messages = &all[user_idx.min(all.len())..];
    let last_tool = messages.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("tool"));
    let last_tool_name = last_tool
        .and_then(|m| m.get("tool_call_id").and_then(Value::as_str))
        .and_then(|call_id| {
            messages.iter().rev().find_map(|m| {
                m.get("tool_calls").and_then(Value::as_array).and_then(|calls| {
                    calls
                        .iter()
                        .find(|c| c.get("id").and_then(Value::as_str) == Some(call_id))
                        .and_then(|c| c.pointer("/function/name"))
                        .and_then(Value::as_str)
                })
            })
        })
        .map(str::to_owned);
    match last_tool_name.as_deref() {
        Some("edit") => text_sse(SUMMARY_TEXT),
        Some("read") => tool_sse(
            "call_onboard_edit",
            "edit",
            &json!({"path": SAMPLE_FILE, "old_string": "Hello, worl!", "new_string": "Hello, world!"}).to_string(),
        ),
        _ => tool_sse("call_onboard_read", "read", &json!({"path": SAMPLE_FILE}).to_string()),
    }
}

fn write_provider_config(app: &App, base_url: &str) {
    let mut entry = ProviderEntry {
        name: Some("本地上手验收模型".into()),
        protocol: Some(PROTOCOL_OPENAI_CHAT.to_owned()),
        base_url: Some(base_url.to_owned()),
        ..ProviderEntry::default()
    };
    entry.models = vec![
        serde_json::from_value(json!({
            "id": MODEL_ID,
            "name": "本地验收模型",
            "context_window": 32_000,
            "max_output_tokens": 4_000,
        }))
        .expect("模型条目 JSON 合法"),
    ];
    app.config
        .update(move |c: &mut Config| {
            c.defaults.provider = Some(PROVIDER_ID.to_owned());
            c.defaults.model = Some(MODEL_ID.to_owned());
            c.defaults.permission_mode = PermissionMode::Auto;
            c.defaults.sandbox_mode = SandboxMode::WorkspaceWrite;
            c.agent.auto_title = false;
            c.agent.max_retries = 0;
            c.providers.insert(PROVIDER_ID.to_owned(), entry);
        })
        .expect("持久化模型配置");
    app.config.credentials().set(PROVIDER_ID, FAKE_KEY).expect("写入测试假密钥到临时凭据库");
}

fn shutdown_app(app: &App) {
    app.harness.shutdown();
    app.mcp.shutdown_blocking();
    app.computer.shutdown_blocking();
}

async fn run_turn(harness: &Harness, session: &Arc<Session>, prompt: &str) -> (RunStatus, String) {
    let events = harness.subscribe();
    harness.send_message(&session.id, vec![Part::text(prompt)], SendMode::Queue).expect("发送用户提示词");
    let turn = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            match events.recv().await {
                Ok(djg_core::HarnessEvent::Session { session_id, event }) if session_id == session.id => {
                    if let EventKind::TurnFinished { status, message, .. } = &event.kind {
                        break (*status, message.clone());
                    }
                }
                Ok(_) => {}
                Err(e) => panic!("订阅事件通道异常关闭：{e}"),
            }
        }
    });
    let outcome = turn.await.expect("等待本轮 TurnFinished 超时");
    tokio::time::timeout(Duration::from_secs(15), harness.agent(session).wait_idle())
        .await
        .expect("等待 Agent 空闲超时");
    outcome
}

fn setup_session(harness: &Harness, workspace: &Path) -> Arc<Session> {
    let workspace = workspace.canonicalize().expect("工作区已存在");
    let session = harness.new_session(workspace).expect("新建会话");
    harness
        .update_session(
            &session.id,
            SessionPatch {
                model: Some(djg_core::ModelRef::new(PROVIDER_ID, MODEL_ID)),
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..SessionPatch::default()
            },
        )
        .expect("设置会话权限与沙箱");
    session
}

fn workspace_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    fn walk(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(dir).expect("读取工作区目录").flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, root, out);
            } else {
                out.push(path.strip_prefix(root).expect("相对路径").to_path_buf());
            }
        }
    }
    walk(root, root, &mut files);
    files.sort();
    files
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn 全新安装连接本地模型_跑小任务_看差异_还原_重启历史仍在() {
    let root = TempRoot::new("happy");
    let data_dir = root.join("fresh-data");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("创建工作区");
    fs::write(workspace.join(SAMPLE_FILE), ORIGINAL_BYTES).expect("写入初始文件");
    let sample_path = workspace.join(SAMPLE_FILE).canonicalize().expect("解析示例文件路径");
    let before_files = workspace_files(&workspace);

    let mock = MockModel::start();
    let paths = AppPaths::at(data_dir.clone());
    let rt = tokio::runtime::Handle::current();

    // 1a：全新空数据目录首次 boot；此时还没有任何用户服务商条目。
    let app1 = boot_with_plugins(paths.clone(), rt.clone(), default_plugins()).expect("首次组装真实内核");
    assert!(app1.config.get().providers.is_empty(), "全新数据目录不应预置用户服务商配置");
    assert_eq!(app1.config.runtime_settings().default_model, None);

    // 持久化服务商配置与测试密钥后关闭内核，模拟退出重启。
    write_provider_config(&app1, &mock.base_url());
    shutdown_app(&app1);
    drop(app1);

    // 1b：重新组装同一数据目录，模型配置、默认模型与密钥仍从磁盘读到。
    let app2 = boot_with_plugins(paths.clone(), rt.clone(), default_plugins()).expect("重启后重新组装内核");
    assert_eq!(app2.config.get().defaults.provider.as_deref(), Some(PROVIDER_ID));
    assert_eq!(app2.config.get().defaults.model.as_deref(), Some(MODEL_ID));
    assert_eq!(app2.config.get().defaults.permission_mode, PermissionMode::Auto);
    let persisted = app2.harness.provider(PROVIDER_ID).expect("重启后能读到服务商");
    assert_eq!(persisted.base_url, mock.base_url());
    assert_eq!(persisted.protocol, PROTOCOL_OPENAI_CHAT);
    assert!(persisted.api_key.as_deref() == Some(FAKE_KEY), "凭据库里的测试密钥在重启后仍能解析");

    // 2：发提示词 → 真实 HTTP 收到请求 → read + edit 真实修改工作区 → Agent 正常 Done。
    let session = setup_session(&app2.harness, &workspace);
    let (status, message) = run_turn(&app2.harness, &session, "请把 message.txt 里的 worl 拼写错误改成 world。").await;
    assert_eq!(status, RunStatus::Done, "本轮应正常完成：{message}");
    assert_eq!(fs::read(&sample_path).expect("读取修改后文件"), EXPECTED_BYTES, "edit 工具应写入期望字节");
    assert_eq!(workspace_files(&workspace), before_files, "工作区文件清单没有多出意外文件");

    let requests = mock.requests();
    assert!(requests.len() >= 3, "至少经历 read、edit、总结三次模型 HTTP 请求，实际 {}", requests.len());
    for (line, auth, body) in &requests {
        assert!(line.contains("POST ") && line.contains("/v1/chat/completions"), "请求打到 chat/completions：{line}");
        assert!(auth.as_deref() == Some("Bearer test-onboarding-key"), "模型请求携带正确 Bearer 头（不打印具体密钥）");
        assert_eq!(body.get("model").and_then(Value::as_str), Some(MODEL_ID), "请求体指定配置的模型");
        assert_eq!(body.get("stream").and_then(Value::as_bool), Some(true), "OpenAI Chat 适配器使用流式请求");
    }
    let events_now = session.events();
    let assistant_text: String = events_now
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(assistant_text.contains(SUMMARY_TEXT), "助手回复包含模型 SSE 总结文本：{assistant_text}");

    // 3：「看差异」—— 会话 Diff 事件、检查点前后内容与整轮 review 接口一致，变更清单恰好只有目标文件。
    let mut diff_checkpoint = None;
    for event in &events_now {
        if let EventKind::ToolResult { name, is_error, display, .. } = &event.kind
            && name == "edit"
            && !*is_error
            && let Some(ToolDisplay::Diff { path, diff, checkpoint, .. }) = display
        {
            assert_eq!(path, SAMPLE_FILE, "Diff 展示路径是相对工作区的文件名");
            assert!(diff.contains("-Hello, worl!") && diff.contains("+Hello, world!"), "Diff 事件含前后行差异：{diff}");
            diff_checkpoint = checkpoint.clone();
        }
    }
    let checkpoint_id = diff_checkpoint.expect("edit 工具结果带检查点编号");
    assert!(checkpoint::available(&session, &checkpoint_id), "检查点文件已落盘");

    let cp = checkpoint::read(&session.artifact_dir(), &checkpoint_id).expect("读取检查点内容");
    assert_eq!(cp.path, sample_path, "检查点记录的是目标文件路径");
    assert_eq!(cp.before.as_deref().map(str::as_bytes), Some(ORIGINAL_BYTES), "检查点变更前字节 == 原字节");
    assert_eq!(cp.after.as_bytes(), EXPECTED_BYTES, "检查点变更后字节 == 期望字节");

    let review_before = review::build(&app2.harness, &session.id, &Turn::Latest).expect("构建整轮审查");
    assert_eq!(review_before.files.len(), 1, "整轮只改动了一个文件");
    assert!(review_before.commands == 0 && review_before.subtasks.is_empty(), "本轮没有跑命令或子任务");
    let file_review = &review_before.files[0];
    assert_eq!(file_review.path.canonicalize().expect("审查路径可解析"), sample_path);
    assert_eq!(file_review.change, Change::Modified);
    assert_eq!(file_review.before_text(), Some(std::str::from_utf8(ORIGINAL_BYTES).unwrap()));
    assert_eq!(file_review.state(), FileState::Restorable);
    assert_eq!(file_review.disk, Disk::AtAfter);
    assert!(
        !file_review.patch.is_empty() && file_review.patch.contains("+Hello, world!"),
        "净差异非空：{}",
        file_review.patch
    );

    // 4：「还原」—— 用检查点恢复公开 API 恢复本轮修改，逐字节核对原文，恢复后再 diff 无残留改动。
    checkpoint::restore(&session, &checkpoint_id).expect("从检查点恢复目标文件");
    assert_eq!(fs::read(&sample_path).expect("读取还原后文件"), ORIGINAL_BYTES, "还原后逐字节回到原文");
    assert_eq!(workspace_files(&workspace), before_files, "还原后工作区文件清单仍与开始前一致");

    let review_after = review::build(&app2.harness, &session.id, &Turn::Latest).expect("恢复后再次构建审查");
    let after_file = review_after.files.iter().find(|f| f.path == file_review.path).expect("同一文件仍在记录中");
    assert_eq!(after_file.disk, Disk::AtBefore, "恢复后磁盘状态回到本轮开始前");
    assert_eq!(after_file.state(), FileState::AlreadyBefore, "恢复后该文件已无需再次恢复");
    let restored_text = fs::read_to_string(&sample_path).unwrap();
    let diff = similar::TextDiff::from_lines(std::str::from_utf8(ORIGINAL_BYTES).unwrap(), &restored_text);
    let content_diff: Vec<_> = diff.iter_all_changes().filter(|c| c.tag() != similar::ChangeTag::Equal).collect();
    assert!(content_diff.is_empty(), "恢复后再次 diff 没有任何增删残留");

    // 再验证一次 review::restore 批量恢复公开入口在「再改一轮」时同样可用。
    let (status2, _) = run_turn(&app2.harness, &session, "再改一次").await;
    assert_eq!(status2, RunStatus::Done);
    assert_eq!(fs::read(&sample_path).unwrap(), EXPECTED_BYTES);
    let review_again = review::build(&app2.harness, &session.id, &Turn::Latest).expect("第二轮审查");
    let paths_to_restore: Vec<PathBuf> = review_again.files.iter().map(|f| f.path.clone()).collect();
    let batch = review::restore(&app2.harness, &review_again, &paths_to_restore, &HashSet::new(), |_, _, _| {})
        .expect("批量恢复调用成功");
    assert!(batch.is_ok(), "批量恢复预检与写入通过：{:?}", batch.error(&workspace));
    assert_eq!(fs::read(&sample_path).unwrap(), ORIGINAL_BYTES, "批量恢复同样回到原字节");

    // 5：会话 JSONL 持久化事件存在且逐行可解析；关闭后重开 Harness 历史可读。
    let log_file = paths.sessions_dir().join(format!("{}.jsonl", session.id));
    assert!(log_file.is_file(), "会话 JSONL 文件存在：{}", log_file.display());
    let jsonl_text = fs::read_to_string(&log_file).expect("读取 JSONL 文本");
    let jsonl_lines: Vec<&str> = jsonl_text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(jsonl_lines.len() > 5, "JSONL 里有本轮持久化事件，实际 {} 行", jsonl_lines.len());
    for line in &jsonl_lines {
        let _: Value = serde_json::from_str(line).expect("每行都是合法 JSON");
    }
    assert!(jsonl_text.contains("turn_finished") && jsonl_text.contains("tool_result"), "JSONL 含工具结果与终态事件");

    let session_id = session.id.clone();
    shutdown_app(&app2);
    drop((session, app2));

    let app3 = boot_with_plugins(paths, rt, default_plugins()).expect("第二次重启内核");
    let listed = app3.harness.list_sessions();
    assert!(listed.iter().any(|m| m.id == session_id), "重启后会话列表里仍有该会话");
    let mut reopened_types = HashSet::new();
    let meta = app3
        .harness
        .read_session(&session_id, |event| match &event.kind {
            EventKind::UserMessage { .. } => {
                reopened_types.insert("user");
            }
            EventKind::ToolResult { .. } => {
                reopened_types.insert("tool_result");
            }
            EventKind::TurnFinished { .. } => {
                reopened_types.insert("turn_finished");
            }
            _ => {}
        })
        .expect("重开 Harness 后从 JSONL 读取会话历史");
    assert_eq!(
        reopened_types,
        HashSet::from(["user", "tool_result", "turn_finished"]),
        "重启后历史事件类型完整：{:?}",
        meta.title
    );
    let review_reopened = review::build(&app3.harness, &session_id, &Turn::Latest).expect("重开后审查历史轮次");
    assert!(review_reopened.files.iter().all(|f| f.state() == FileState::AlreadyBefore), "重开后仍看到文件已恢复原文");

    shutdown_app(&app3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 模型地址不可达时终态失败且无文件写入不崩溃() {
    // 先占一个随机端口再立刻释放，拿到一个当前无人监听的本地端口。
    let closed = TcpListener::bind("127.0.0.1:0").expect("临时占用端口");
    let dead_port = closed.local_addr().expect("读取端口").port();
    drop(closed);
    let base_url = format!("http://127.0.0.1:{dead_port}/v1");

    let root = TempRoot::new("unreachable");
    let data_dir = root.join("data");
    let workspace = root.join("workspace");
    fs::create_dir_all(&workspace).expect("创建工作区");
    fs::write(workspace.join(SAMPLE_FILE), ORIGINAL_BYTES).expect("写入初始文件");
    let before_files = workspace_files(&workspace);

    let paths = AppPaths::at(data_dir);
    let rt = tokio::runtime::Handle::current();
    let app = boot_with_plugins(paths, rt, default_plugins()).expect("全新数据目录组装内核");
    write_provider_config(&app, &base_url);

    let session = setup_session(&app.harness, &workspace);
    let (status, message) = run_turn(&app.harness, &session, "请修改 message.txt。").await;
    assert!(
        status == RunStatus::Failed || status == RunStatus::Interrupted,
        "不可达地址应失败或中断，实际 {status:?}：{message}"
    );
    assert!(!message.trim().is_empty(), "失败终态带可读的说明文字");
    assert!(!message.contains(FAKE_KEY), "错误信息里不能泄露测试 API Key：{message}");

    assert_eq!(fs::read(workspace.join(SAMPLE_FILE)).unwrap(), ORIGINAL_BYTES, "负例下目标文件未被改动");
    assert_eq!(workspace_files(&workspace), before_files, "负例下工作区没有产生任何新文件写入");

    shutdown_app(&app);
}
