//! 电脑动作绑定来源观测（工具层）：用模拟辅助进程核对 `_observation` 的注入、缓存、批次继承与恢复日志。
//! 模拟进程与真实辅助进程遵循同一规则——坐标/元素动作带回的观测必须是当前有效的那一个，否则不发原生输入。
//! 真实辅助进程的拒绝逻辑在 `djg-computer-helper` 的单元测试里覆盖；这里证明工具层把正确的观测送到了它手上。
//! 电脑操作只有 macOS 有（其他平台的 `ComputerHost` 是「不支持」占位），Windows 也没有 Unix socket：整份测试只在 macOS 编译。
#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use djg_computer::ComputerHost;
use djg_computer::proto::{PROTOCOL_VERSION, SOCKET_FILE};
use djg_core::{Harness, PermissionMode, SandboxMode, Session, SessionPatch, Tool, ToolContext};
use djg_plugins::AppPaths;
use djg_plugins::config::ConfigStore;
use djg_plugins::tools::ComputerTool;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

const VERSION: &str = "0.0.0-observation-test";

fn ensure_env() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        // `availability()` 只要求找得到辅助程序；这里指向一个不会被执行的占位文件，真正的应答由模拟进程提供。
        let dummy = std::env::temp_dir().join(format!("djg-computer-helper-dummy-{}", std::process::id()));
        std::fs::write(&dummy, b"not executed").unwrap();
        // SAFETY: 每个测试二进制内只在首次初始化时写入一次。
        unsafe { std::env::set_var("DAJIEGUO_COMPUTER_HELPER", &dummy) };
    });
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        // Unix socket 路径有长度上限（macOS 104 字节），用 /tmp 下的短路径。
        let p = std::path::Path::new("/tmp").join(format!(
            "djgco-{}-{:x}",
            tag,
            uuid::Uuid::new_v4().as_u128() & 0xffff_ffff
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 模拟辅助进程看到的请求与它实际「动手」的次数。
struct FakeState {
    requests: Mutex<Vec<Value>>,
    /// 已发给原生输入层的输入动作次数。
    native_inputs: std::sync::atomic::AtomicUsize,
    /// 当前有效观测；`None` 表示刚重启、换了窗口或换了会话。
    current: Mutex<Option<String>>,
    next: std::sync::atomic::AtomicU64,
}

impl FakeState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            requests: Mutex::new(Vec::new()),
            native_inputs: std::sync::atomic::AtomicUsize::new(0),
            current: Mutex::new(None),
            next: std::sync::atomic::AtomicU64::new(1),
        })
    }

    fn inputs(&self) -> usize {
        self.native_inputs.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// 模拟辅助进程重启：进程内观测状态清空，主程序缓存的旧 ID 不再有效。
    fn restart(&self) {
        *self.current.lock().unwrap() = None;
    }
}

fn is_input(action: &str) -> bool {
    matches!(
        action,
        "left_click"
            | "right_click"
            | "middle_click"
            | "double_click"
            | "triple_click"
            | "mouse_move"
            | "left_click_drag"
            | "scroll"
            | "type"
            | "key"
            | "set_value"
            | "menu"
            | "open_app"
    )
}

fn uses_observation(p: &Value) -> bool {
    p.get("coordinate").is_some()
        || p.get("start_coordinate").is_some()
        || p.get("element").is_some()
        || p.get("to_element").is_some()
}

/// 与真实辅助进程相同的判定：坐标/元素动作的 `_observation` 必须等于当前有效观测。
fn judge(state: &FakeState, params: &Value) -> Result<Option<String>, (&'static str, String)> {
    let action = params["action"].as_str().unwrap_or_default();
    let observe = params["observe"].as_str().unwrap_or("snapshot");
    if is_input(action) {
        if uses_observation(params) {
            let current = state.current.lock().unwrap().clone();
            match (params["_observation"].as_str(), current.as_deref()) {
                (Some(given), Some(current)) if given == current => {}
                (_, Some(_)) => {
                    return Err((
                        "blocked",
                        "来源观测已失效：截图或界面已被更新、窗口或会话已切换，或辅助程序已重启。".into(),
                    ));
                }
                (_, None) => return Err(("blocked", "没有可用的来源观测。".into())),
            }
        }
        state.native_inputs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let mut minted = None;
    let produces = matches!(action, "screenshot" | "snapshot" | "wait_for") || (is_input(action) && observe != "none");
    if produces {
        let id = format!("fake:{}", state.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
        *state.current.lock().unwrap() = Some(id.clone());
        minted = Some(id);
    }
    Ok(minted.or_else(|| state.current.lock().unwrap().clone()))
}

async fn serve(state: Arc<FakeState>, listener: tokio::net::UnixListener) {
    loop {
        let Ok((stream, _)) = listener.accept().await else { break };
        let state = state.clone();
        tokio::spawn(async move {
            let (read, mut write) = stream.into_split();
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return;
            }
            let Ok(req) = serde_json::from_str::<Value>(&line) else { return };
            let id = req["id"].clone();
            let reply = match req["method"].as_str() {
                Some("hello") => {
                    json!({"id": id, "ok": true, "result": {"protocol": PROTOCOL_VERSION, "version": VERSION, "pid": 4242}})
                }
                Some("run") => {
                    state.requests.lock().unwrap().push(req["params"].clone());
                    match judge(&state, &req["params"]) {
                        Ok(observation) => {
                            json!({"id": id, "ok": true, "result": {"text": "ok", "observation_id": observation}})
                        }
                        Err((code, message)) => {
                            json!({"id": id, "ok": false, "error": {"code": code, "message": message}})
                        }
                    }
                }
                _ => json!({"id": id, "ok": false, "error": {"code": "unsupported", "message": "unexpected method"}}),
            };
            let _ = write.write_all((serde_json::to_string(&reply).unwrap() + "\n").as_bytes()).await;
            let _ = write.flush().await;
        });
    }
}

struct Fixture {
    tool: Arc<ComputerTool>,
    state: Arc<FakeState>,
    harness: Harness,
    workspace: PathBuf,
    _base: TempDir,
    _server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn new(tag: &str) -> Self {
        ensure_env();
        let base = TempDir::new(tag);
        let paths = AppPaths::at(base.0.join("data"));
        let config = ConfigStore::open(paths.clone());
        config.update(|c| c.computer.enabled = true).unwrap();
        let host = Arc::new(ComputerHost::new(paths.computer_dir(), VERSION));
        let state = FakeState::new();
        // 先同步 bind 再起任务：客户端握手不能跑到监听之前。
        let listener = tokio::net::UnixListener::bind(paths.computer_dir().join(SOCKET_FILE)).unwrap();
        let server = tokio::spawn(serve(state.clone(), listener));
        let tool = Arc::new(ComputerTool::new(config.clone(), host));
        let workspace = base.0.join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let harness = Harness::builder(tokio::runtime::Handle::current()).build();
        Self { tool, state, harness, workspace, _base: base, _server: server }
    }

    fn session(&self) -> Arc<Session> {
        let session = self.harness.new_session(self.workspace.clone()).unwrap();
        self.harness
            .update_session(
                &session.id,
                SessionPatch {
                    permission_mode: Some(PermissionMode::Ask),
                    sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                    ..Default::default()
                },
            )
            .unwrap();
        session
    }

    fn ctx(&self, session: &Arc<Session>) -> ToolContext {
        ToolContext {
            harness: self.harness.clone(),
            session: session.clone(),
            call_id: format!("call-{}", uuid::Uuid::new_v4()),
            cancel: CancellationToken::new(),
            workspace: self.workspace.clone(),
            observer: Default::default(),
            depth: 0,
            root_run_id: None,
        }
    }

    /// 按引擎的顺序：先 `prepare`（注入观测，也是审批摘要所覆盖的参数），再 `execute`。
    async fn run(&self, cx: &ToolContext, args: Value) -> djg_core::ToolOutput {
        let args = self.prepared(cx, args).await;
        tokio::time::timeout(Duration::from_secs(10), self.tool.execute(args, cx.clone()))
            .await
            .expect("tool call finishes")
    }

    async fn prepared(&self, cx: &ToolContext, mut args: Value) -> Value {
        self.tool.prepare(&mut args, cx).await.unwrap();
        args
    }

    async fn observe(&self, cx: &ToolContext) -> String {
        let out = self.run(cx, json!({"action": "snapshot", "observe": "none"})).await;
        assert!(!out.is_error, "{}", out.text);
        self.state.current.lock().unwrap().clone().expect("snapshot mints an observation")
    }
}

#[tokio::test]
async fn 工具层_观测随坐标动作注入_模型自带的被清除_非坐标动作与别的会话不注入() {
    let f = Fixture::new("inject").await;
    let session = f.session();
    let cx = f.ctx(&session);
    let id = f.observe(&cx).await;

    let click = f.prepared(&cx, json!({"action": "left_click", "coordinate": [10, 20]})).await;
    assert_eq!(click["_observation"], json!(id));
    // 模型自己编一个观测：被丢掉，换成辅助进程签发的那个。
    let forged =
        f.prepared(&cx, json!({"action": "left_click", "coordinate": [10, 20], "_observation": "forged"})).await;
    assert_eq!(forged["_observation"], json!(id));
    let batch =
        f.prepared(&cx, json!({"action": "batch", "steps": [{"action": "left_click", "coordinate": [1, 1]}]})).await;
    assert_eq!(batch["_observation"], json!(id), "整批绑定同一个观测");
    // 不以坐标/元素指定目标的动作不需要观测。
    let key = f.prepared(&cx, json!({"action": "key", "text": "cmd+s"})).await;
    assert!(key.get("_observation").is_none());
    // 别的会话还没有观察过：不注入，辅助进程会要求先观察。
    let other = f.session();
    let other_cx = f.ctx(&other);
    let unobserved = f.prepared(&other_cx, json!({"action": "left_click", "coordinate": [10, 20]})).await;
    assert!(unobserved.get("_observation").is_none());
    let out = f.run(&other_cx, unobserved).await;
    assert!(out.is_error);
    assert_eq!(f.state.inputs(), 0, "没有观测就不会发出输入");
    f._server.abort();
}

#[tokio::test]
async fn 模拟辅助进程_批次中间步不观察则全程沿用同一观测_步骤内重新观察则后续坐标步骤被拒() {
    let f = Fixture::new("batch").await;
    let session = f.session();
    let cx = f.ctx(&session);
    let id = f.observe(&cx).await;

    // 批次开始前观察一次；中间步不观察，三步都带着同一个观测，全部派发。
    let out = f
        .run(
            &cx,
            json!({"action": "batch", "steps": [
                {"action": "left_click", "coordinate": [10, 20]},
                {"action": "type", "text": "hello"},
                {"action": "key", "text": "Return"}
            ], "observe": "snapshot"}),
        )
        .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(f.state.inputs(), 3);
    let requests = f.state.requests.lock().unwrap().clone();
    let steps: Vec<&Value> = requests.iter().filter(|p| p["_continue_batch"].is_boolean()).collect();
    assert_eq!(steps.len(), 3);
    assert!(steps.iter().all(|p| p["_observation"] == json!(id)), "{steps:?}");
    let after = f.state.current.lock().unwrap().clone().unwrap();
    assert_ne!(after, id, "最后一步 observe 换了新观测");

    // 批次里先截图再点击：截图换了观测，后面按旧截图给的坐标必须被拒，批次在第 2 步停下，输入次数不变。
    let before = f.state.inputs();
    let bound = after.clone();
    let out = f
        .run(
            &cx,
            json!({"action": "batch", "steps": [
                {"action": "screenshot"},
                {"action": "left_click", "coordinate": [10, 20]}
            ], "observe": "none"}),
        )
        .await;
    assert!(out.is_error, "{}", out.text);
    assert!(out.text.contains("[Step 2 `left_click` FAILED]"), "{}", out.text);
    assert!(out.text.contains("来源观测已失效"), "{}", out.text);
    assert_eq!(f.state.inputs(), before, "被拒的点击不发原生输入");
    let requests = f.state.requests.lock().unwrap().clone();
    let clicks: Vec<&Value> =
        requests.iter().filter(|p| p["action"] == "left_click" && p["_continue_batch"] == true).collect();
    assert_eq!(clicks.last().unwrap()["_observation"], json!(bound), "第 2 步沿用批次开始前的观测");
    // 恢复日志记下了这批绑定的观测，并报告它已不是当前有效的那一个。
    let recover = f.run(&cx, json!({"action": "recover"})).await;
    assert!(!recover.is_error, "{}", recover.text);
    let record: Value = serde_json::from_str(&recover.text).unwrap();
    assert_eq!(record["observation"], json!(bound));
    assert_eq!(record["observation_current"], json!(false));
    assert_eq!(record["completed_steps"], json!(1));
    assert_eq!(record["state"], json!("unconfirmed"));
    f._server.abort();
}

#[tokio::test]
async fn 模拟辅助进程重启或换窗后_缓存的旧观测被拒_重新观察后恢复() {
    let f = Fixture::new("restart").await;
    let session = f.session();
    let cx = f.ctx(&session);
    let first = f.observe(&cx).await;
    let out = f.run(&cx, json!({"action": "left_click", "coordinate": [10, 20], "observe": "none"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(f.state.inputs(), 1);

    // 辅助进程重启（或窗口切换）：它不再认识这个观测，拒绝且不动鼠标。
    f.state.restart();
    let out = f.run(&cx, json!({"action": "left_click", "coordinate": [10, 20], "observe": "none"})).await;
    assert!(out.is_error);
    assert!(out.text.contains("没有可用的来源观测"), "{}", out.text);
    assert_eq!(f.state.inputs(), 1, "拒绝不发原生输入");
    // 重新观察后拿到新观测，同样的点击放行。
    let second = f.observe(&cx).await;
    assert_ne!(second, first);
    let out = f.run(&cx, json!({"action": "left_click", "coordinate": [10, 20], "observe": "none"})).await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(f.state.inputs(), 2);
    f._server.abort();
}
