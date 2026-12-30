//! MCP 的集成测试。本机程序那一路用真的子进程：测试程序自己，按环境变量扮演一个服务；
//! 远端那一路用本机上手写的一个小 HTTP 服务。

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use djg_core::schedule::{Schedule, Task};
use djg_core::session::ParentLink;
use djg_core::{Harness, PermissionMode, SessionMeta, Tool, ToolContext, ToolSource};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use super::client::{Era, McpClient};
use super::host::{McpHost, State};
use super::settings::{McpServer, RULE_DENY, TRANSPORT_HTTP, TRANSPORT_STDIO};
use super::stdio::{Launch, alive};
use super::wire::{self, CallResult, McpError};
use crate::config::ConfigStore;
use crate::paths::AppPaths;
use crate::workbench::Workbench;

const FAKE_MODE: &str = "DJG_FAKE_MCP";
const FAKE_LOG: &str = "DJG_FAKE_LOG";
pub(crate) const T: Duration = Duration::from_secs(20);

// ---------------------------------------------------------------- 扮演服务的子进程

fn tool_defs(revision: u32) -> Value {
    let echo =
        if revision == 1 { "Echo the text back." } else { "Echo the text back, now with a changed description." };
    json!([
        {
            "name": "echo", "description": echo, "annotations": { "readOnlyHint": true },
            "inputSchema": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] }
        },
        { "name": "fail", "description": "Always reports an error.", "inputSchema": { "type": "object" } },
        { "name": "hang", "description": "Never answers.", "inputSchema": { "type": "object" } },
        { "name": "mutate", "description": "Changes the tool list.", "inputSchema": { "type": "object" } },
        { "name": "die", "description": "Exits without answering.", "inputSchema": { "type": "object" } },
    ])
}

fn plain_tool(name: &str) -> Value {
    json!({ "name": name, "description": "A tool.", "inputSchema": { "type": "object" } })
}

/// 子进程的入口：`Fake::launch` 用环境变量重新启动测试程序、只跑这一个测试，它就扮演一个 MCP 服务，直到输入关闭。
/// 平时（没有环境变量）什么都不做。
#[test]
fn fake_server_entry() {
    let Ok(mode) = std::env::var(FAKE_MODE) else { return };
    fake_server(&mode);
    std::process::exit(0);
}

fn fake_server(mode: &str) {
    fn log(line: &str) {
        if let Ok(path) = std::env::var(FAKE_LOG) {
            let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
            writeln!(file, "{line}").unwrap();
        }
    }
    fn send(value: &Value) {
        let mut out = std::io::stdout().lock();
        writeln!(out, "{value}").unwrap();
        out.flush().unwrap();
    }

    log(&format!("start {} {mode}", std::process::id()));
    // 测试框架开跑时先打印了「test … ... 」而且不换行：补一个换行，免得它粘在第一条消息前面
    println!();
    match mode {
        "crash" => {
            eprintln!("boom: cannot start");
            std::process::exit(3);
        }
        #[cfg(unix)]
        "stubborn" => {
            // SAFETY: 只是把 SIGTERM 设成忽略，没有别的副作用。
            unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };
            // 不理关输入，不理 SIGTERM，还派生一个后台进程：只有按进程组强杀才收拾得干净
            #[allow(clippy::zombie_processes)] // 故意不管它：测试要看它被按组强杀
            let child = std::process::Command::new("sleep").arg("300").spawn().unwrap();
            log(&format!("child {}", child.id()));
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        "silent" => {
            // 记下收到什么，但什么都不回；输入一关就退出
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if let Ok(message) = serde_json::from_str::<Value>(&line) {
                    log(message["method"].as_str().unwrap_or(""));
                }
            }
            return;
        }
        "noisy" => {
            println!("welcome to the fake server");
            println!("{{ not json");
        }
        _ => {}
    }

    // future：探测的回答里只有大结果不认识的新版，之后按旧版握手；badversion：握手时选了不认识的旧版本
    let legacy = matches!(mode, "legacy" | "future" | "badversion");
    let mut revision = 1u32;
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // 客户端对服务发出的请求的回复
            let outcome = match message.get("error") {
                Some(error) => format!("error {}", error["code"]),
                None => "ok".to_string(),
            };
            log(&format!("reply {} {outcome}", message["id"]));
            continue;
        };
        log(method);
        let Some(id) = message.get("id").cloned() else {
            if legacy && method == "notifications/initialized" {
                // 旧版的服务可以反过来向客户端发请求：客户端只该回 ping，别的都拒绝
                send(&json!({ "jsonrpc": "2.0", "id": "srv-1", "method": "ping" }));
                send(&json!({ "jsonrpc": "2.0", "id": "srv-2", "method": "roots/list" }));
            }
            continue;
        };
        let params = &message["params"];
        let ok = |result: Value| send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        let err = |code: i64, text: &str| {
            send(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": text } }))
        };
        if !legacy && method != "ping" && params["_meta"][wire::META_VERSION] != wire::MODERN {
            log(&format!("bad-meta {method}"));
            err(-32602, "missing _meta");
            continue;
        }
        match method {
            "server/discover" if mode == "future" => ok(json!({
                "resultType": "complete",
                "supportedVersions": ["2099-01-01"],
                "capabilities": { "tools": {} },
                "_meta": { wire::META_SERVER_INFO: { "name": "fake-future", "version": "9" } },
            })),
            "server/discover" if !legacy => ok(json!({
                "resultType": "complete",
                "supportedVersions": [wire::MODERN],
                "capabilities": { "tools": {} },
                "_meta": { wire::META_SERVER_INFO: { "name": "fake", "version": "1.0" } },
            })),
            "initialize" if legacy => ok(json!({
                "protocolVersion": if mode == "badversion" { "1999-01-01" } else { "2025-06-18" },
                "capabilities": { "tools": { "listChanged": true } },
                "serverInfo": { "name": "fake-legacy", "version": "0.9" },
            })),
            "ping" => ok(json!({})),
            "tools/list" => match mode {
                // 一页里就超过个数上限
                "many" => ok(json!({
                    "tools": (0..wire::MAX_TOOLS + 100).map(|n| plain_tool(&format!("t{n}"))).collect::<Vec<_>>()
                })),
                "dups" => ok(json!({ "tools": [plain_tool("same"), plain_tool("same"), plain_tool("other")] })),
                // 第二个工具的名字恰好是第一个工具给模型看的名字（`a.b` 会被换成 `a_b-<摘要>`）：
                // 两个不同的名字得到同一个别名
                "clash" => {
                    let second = super::tool::alias("fake", "a.b");
                    let second = second.strip_prefix("mcp__fake__").unwrap();
                    ok(json!({ "tools": [plain_tool("a.b"), plain_tool(second), plain_tool("fine")] }))
                }
                // 每页都说下一页是同一个游标：在绕圈子
                "same-cursor" => ok(json!({ "tools": [plain_tool("same")], "nextCursor": "same" })),
                // 永远有下一页，每页一个新工具
                "endless" => {
                    let page: u32 =
                        params["cursor"].as_str().and_then(|c| c.strip_prefix('c')?.parse().ok()).unwrap_or(0);
                    ok(json!({ "tools": [plain_tool(&format!("t{page}"))], "nextCursor": format!("c{}", page + 1) }))
                }
                _ => ok(json!({ "tools": tool_defs(revision) })),
            },
            // 参数必须是对象：客户端把 null 换成空对象才对
            "tools/call" if !params["arguments"].is_object() => err(-32602, "arguments must be an object"),
            "tools/call" => match params["name"].as_str().unwrap_or("") {
                "echo" => ok(json!({ "content": [{ "type": "text", "text": params["arguments"]["text"] }] })),
                "fail" => ok(json!({ "content": [{ "type": "text", "text": "it failed" }], "isError": true })),
                "mutate" => {
                    revision += 1;
                    send(&json!({ "jsonrpc": "2.0", "method": "notifications/tools/list_changed" }));
                    ok(json!({ "content": [{ "type": "text", "text": "mutated" }] }));
                }
                "die" => std::process::exit(7),
                "hang" => {}
                _ => err(-32602, "unknown tool"),
            },
            _ => err(wire::ERR_METHOD_NOT_FOUND, "method not found"),
        }
    }
}

// ---------------------------------------------------------------- 测试用的小工具

/// 轮询到条件成立，超时就失败。
pub(crate) async fn until<T>(what: &str, limit: Duration, mut probe: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(start.elapsed() < limit, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// 假服务的进程和它的记录文件。
pub(crate) struct Fake {
    dir: PathBuf,
    log: PathBuf,
}

impl Fake {
    pub(crate) fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("djg-mcp-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self { log: dir.join("fake.log"), dir }
    }

    fn args() -> Vec<String> {
        ["--exact", "mcp::tests::fake_server_entry", "--nocapture", "--test-threads=1"].map(String::from).to_vec()
    }

    fn env(&self, mode: &str) -> Vec<(String, String)> {
        vec![(FAKE_MODE.to_string(), mode.to_string()), (FAKE_LOG.to_string(), self.log.display().to_string())]
    }

    fn launch(&self, mode: &str) -> Launch {
        Launch {
            label: "fake".to_string(),
            program: std::env::current_exe().unwrap(),
            args: Self::args(),
            env: self.env(mode),
            cwd: self.dir.clone(),
        }
    }

    /// 一份运行假服务的配置：开着、确认过，只对给定的项目开放。
    pub(crate) fn server(&self, id: &str, mode: &str, projects: &[&str]) -> McpServer {
        let mut server = McpServer {
            server_id: id.to_string(),
            name: format!("Fake {id}"),
            transport: TRANSPORT_STDIO.to_string(),
            enabled: true,
            command: std::env::current_exe().unwrap().display().to_string(),
            args: Self::args(),
            env: self.env(mode).into_iter().collect(),
            project_allowlist: projects.iter().map(|p| p.to_string()).collect(),
            timeout_secs: 20,
            ..McpServer::default()
        };
        server.confirm();
        server
    }

    /// 假服务记下的每一行（启动、收到的方法、对它发出的请求的回复）。
    pub(crate) fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log).unwrap_or_default().lines().map(str::to_string).collect()
    }

    /// 收到的方法（不含启动记录和回复）。
    fn methods(&self) -> Vec<String> {
        self.lines().into_iter().filter(|line| !line.starts_with("start ") && !line.starts_with("reply ")).collect()
    }

    /// 记录里某个前缀后面的进程号（`start` 是假服务自己，`child` 是它派生的）。
    fn pids(&self, prefix: &str) -> Vec<u32> {
        self.lines()
            .iter()
            .filter_map(|line| line.strip_prefix(prefix)?.split_whitespace().next()?.parse().ok())
            .collect()
    }

    fn count(&self, line: &str) -> usize {
        self.lines().iter().filter(|seen| seen.as_str() == line).count()
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

async fn connect(fake: &Fake, mode: &str) -> McpClient {
    match McpClient::connect_stdio(fake.launch(mode), T).await {
        Ok(client) => client,
        Err(e) => panic!("cannot connect to the fake server ({mode}): {} / {}", e.error, e.stderr),
    }
}

fn text_of(result: &CallResult) -> String {
    result.content.iter().filter_map(|item| item["text"].as_str()).collect::<Vec<_>>().join("\n")
}

async fn dies(pid: u32) {
    until("the process to be gone", Duration::from_secs(8), || (!alive(pid)).then_some(())).await;
}

// ---------------------------------------------------------------- 本机程序

#[tokio::test]
async fn 本机新版服务_不握手直接探测_列工具_调用_出错有标记() {
    let fake = Fake::new();
    let client = connect(&fake, "modern").await;
    assert_eq!(client.era(), Era::Modern);
    assert_eq!(client.version(), wire::MODERN);
    assert_eq!(client.info().name, "fake");
    assert_eq!(client.info().version, "1.0");
    let pid = client.pid().expect("a local program has a pid");

    let list = client.list_tools(T).await.unwrap();
    let names: Vec<&str> = list.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["echo", "fail", "hang", "mutate", "die"]);
    assert!(list.skipped.is_empty());
    let tool = |name: &str| list.tools.iter().find(|tool| tool.name == name).unwrap();
    let cancel = CancellationToken::new();
    // l10n:ignore 测试数据：非 ASCII 的文字原样往返
    let echoed = client.call_tool(tool("echo"), json!({ "text": "héllo 你好" }), T, &cancel).await.unwrap();
    assert!(!echoed.is_error);
    assert_eq!(text_of(&echoed), "héllo 你好");
    let failed = client.call_tool(tool("fail"), json!({}), T, &cancel).await.unwrap();
    assert!(failed.is_error);
    assert_eq!(text_of(&failed), "it failed");

    // 新版没有握手；每个请求都带元数据（没带的话假服务会记一条 bad-meta 并拒绝）
    assert_eq!(fake.methods(), ["server/discover", "tools/list", "tools/call", "tools/call"]);

    client.shutdown().await;
    assert!(client.closed().is_some(), "a stopped connection reports itself closed");
    dies(pid).await;
    assert!(client.list_tools(T).await.is_err(), "no requests after shutdown");
}

#[tokio::test]
async fn 本机旧版服务_回退到初始化握手_服务反过来发的请求只回_ping() {
    let fake = Fake::new();
    let client = connect(&fake, "legacy").await;
    assert_eq!(client.era(), Era::Legacy);
    assert_eq!(client.version(), "2025-06-18");
    assert_eq!(client.info().name, "fake-legacy");

    let list = client.list_tools(T).await.unwrap();
    assert_eq!(list.tools.len(), 5);
    let echo = list.tools.iter().find(|tool| tool.name == "echo").unwrap();
    let result = client.call_tool(echo, json!({ "text": "old" }), T, &CancellationToken::new()).await.unwrap();
    assert_eq!(text_of(&result), "old");

    // 先试新版探测（旧版不认），再初始化，再告诉服务初始化完成，然后才是正常请求
    assert_eq!(
        fake.methods(),
        ["server/discover", "initialize", "notifications/initialized", "tools/list", "tools/call"]
    );
    until("the replies to the server's own requests", T, || {
        let lines = fake.lines();
        (lines.contains(&"reply \"srv-1\" ok".to_string())
            && lines.contains(&"reply \"srv-2\" error -32601".to_string()))
        .then_some(())
    })
    .await;
    client.shutdown().await;
}

#[tokio::test]
async fn 本机服务在标准输出里夹杂的非协议内容_不影响通信() {
    let fake = Fake::new();
    let client = connect(&fake, "noisy").await;
    assert_eq!(client.era(), Era::Modern);
    assert_eq!(client.list_tools(T).await.unwrap().tools.len(), 5);
    client.shutdown().await;
}

#[tokio::test]
async fn 服务只支持别的新版本_改走旧版握手_握手选了不认识的版本_不接受() {
    // 探测的回答里没有大结果认识的新版：不能硬按新版来
    let fake = Fake::new();
    let client = connect(&fake, "future").await;
    assert_eq!(client.era(), Era::Legacy);
    assert_eq!(client.version(), "2025-06-18");
    until("the notice that the handshake is done", T, || (fake.count("notifications/initialized") == 1).then_some(()))
        .await;
    assert_eq!(fake.methods(), ["server/discover", "initialize", "notifications/initialized"]);
    client.shutdown().await;

    // 握手时服务选了一个不认识的旧版本：连接失败，程序也停掉
    let fake = Fake::new();
    let Err(e) = McpClient::connect_stdio(fake.launch("badversion"), T).await else {
        panic!("a protocol version we do not speak must be refused")
    };
    assert!(matches!(e.error, McpError::Unsupported(_)), "{}", e.error);
    dies(fake.pids("start ")[0]).await;
}

#[tokio::test]
async fn 工具清单有上限_个数_重名_游标绕圈子_页数() {
    // 一页里就超过个数上限：多出来的丢掉，并记下原因
    let fake = Fake::new();
    let client = connect(&fake, "many").await;
    let list = client.list_tools(T).await.unwrap();
    assert_eq!(list.tools.len(), wire::MAX_TOOLS);
    assert_eq!(list.skipped.len(), 100);
    client.shutdown().await;

    // 重名的只留第一个
    let fake = Fake::new();
    let client = connect(&fake, "dups").await;
    let list = client.list_tools(T).await.unwrap();
    assert_eq!(list.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["same", "other"]);
    assert_eq!(list.skipped.len(), 1);
    client.shutdown().await;

    // 服务总说下一页是同一个游标：第二次拿到同样的游标就停，不再翻
    let fake = Fake::new();
    let client = connect(&fake, "same-cursor").await;
    let list = client.list_tools(T).await.unwrap();
    assert_eq!(list.tools.len(), 1);
    assert_eq!(fake.count("tools/list"), 2);
    client.shutdown().await;

    // 永远有下一页：最多翻 20 页
    let fake = Fake::new();
    let client = connect(&fake, "endless").await;
    let list = client.list_tools(T).await.unwrap();
    assert_eq!(list.tools.len(), 20);
    assert_eq!(fake.count("tools/list"), 20);
    client.shutdown().await;
}

#[tokio::test]
async fn 参数是_null_按空对象发给服务() {
    let fake = Fake::new();
    let client = connect(&fake, "modern").await;
    let list = client.list_tools(T).await.unwrap();
    let fail = list.tools.iter().find(|tool| tool.name == "fail").unwrap();
    // 假服务要求 arguments 是对象，不是就回错误
    let result = client.call_tool(fail, Value::Null, T, &CancellationToken::new()).await.unwrap();
    assert_eq!(text_of(&result), "it failed");
    client.shutdown().await;
}

#[tokio::test]
async fn 启动就退出的程序_报出退出的原因和它最后输出的内容() {
    let fake = Fake::new();
    let Err(e) = McpClient::connect_stdio(fake.launch("crash"), T).await else {
        panic!("a program that exits at once must not connect");
    };
    assert!(matches!(e.error, McpError::Closed(_)), "{}", e.error);
    assert!(e.error.to_string().contains("boom: cannot start"), "{}", e.error);
    assert!(e.stderr.contains("boom: cannot start"), "{}", e.stderr);

    let missing = Launch { program: fake.dir.join("no-such-program"), ..fake.launch("modern") };
    let Err(e) = McpClient::connect_stdio(missing, T).await else { panic!("a missing program must not connect") };
    assert!(matches!(e.error, McpError::Transport(_)), "{}", e.error);
}

#[tokio::test]
async fn 握手没有回应_超时报错_进程也停掉() {
    let fake = Fake::new();
    let started = Instant::now();
    let Err(e) = McpClient::connect_stdio(fake.launch("silent"), Duration::from_millis(600)).await else {
        panic!("a program that never answers must not connect");
    };
    assert!(matches!(e.error, McpError::Timeout(_)), "{}", e.error);
    assert!(started.elapsed() < Duration::from_secs(10));
    let pid = fake.pids("start ")[0];
    assert!(!alive(pid), "the program is stopped before the error is reported");
    // 超时之后只告诉服务不用再等了，不会换旧版再试
    assert_eq!(fake.methods(), ["server/discover", "notifications/cancelled"]);
}

#[tokio::test]
async fn 调用超时_丢掉这次请求并通知服务_取消也一样() {
    let fake = Fake::new();
    let client = connect(&fake, "modern").await;
    let list = client.list_tools(T).await.unwrap();
    let hang = list.tools.iter().find(|tool| tool.name == "hang").unwrap();

    let started = Instant::now();
    let outcome = client.call_tool(hang, json!({}), Duration::from_millis(300), &CancellationToken::new()).await;
    assert!(matches!(outcome, Err(McpError::Timeout(_))), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    until("the cancellation notice", T, || (fake.count("notifications/cancelled") == 1).then_some(())).await;

    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        stop.cancel();
    });
    let outcome = client.call_tool(hang, json!({}), T, &cancel).await;
    assert!(matches!(outcome, Err(McpError::Cancelled)), "{outcome:?}");
    until("the second cancellation notice", T, || (fake.count("notifications/cancelled") == 2).then_some(())).await;

    // 超时和取消之后连接照常可用
    let echo = list.tools.iter().find(|tool| tool.name == "echo").unwrap();
    let result = client.call_tool(echo, json!({ "text": "still here" }), T, &CancellationToken::new()).await.unwrap();
    assert_eq!(text_of(&result), "still here");
    client.shutdown().await;
}

#[tokio::test]
async fn 程序在调用中途退出_等着的调用立刻收到断开的原因() {
    let fake = Fake::new();
    let client = connect(&fake, "modern").await;
    let list = client.list_tools(T).await.unwrap();
    let die = list.tools.iter().find(|tool| tool.name == "die").unwrap();
    let mut closed = client.watch_closed().expect("a local program can be watched");
    let outcome = client.call_tool(die, json!({}), T, &CancellationToken::new()).await;
    assert!(matches!(outcome, Err(McpError::Closed(_))), "{outcome:?}");
    tokio::time::timeout(T, closed.wait_for(|gone| *gone)).await.expect("the closed signal").unwrap();
    assert!(client.closed().is_some());
    assert!(matches!(client.list_tools(T).await, Err(McpError::Closed(_))));
}

#[cfg(unix)]
#[tokio::test]
async fn 不肯退出的程序_先请它退_再按进程组强杀_派生的进程一起收拾() {
    let fake = Fake::new();
    // 给测试程序留启动时间，确保它已经设置了信号处理并派生子进程。
    // 它不会回答握手，测试继续验证超时后的清理。
    let started = Instant::now();
    let Err(_) = McpClient::connect_stdio(fake.launch("stubborn"), Duration::from_secs(2)).await else {
        panic!("a program that never answers must not connect");
    };
    assert!(started.elapsed() < Duration::from_secs(12));
    let main = *fake.pids("start ").first().expect("the fake server must have started before the handshake deadline");
    let child = *fake.pids("child ").first().expect("the fake server must have spawned its child");
    assert!(!alive(main), "the program ignoring SIGTERM must be killed");
    dies(child).await;
}

// ---------------------------------------------------------------- 远端服务

#[derive(Clone, Debug)]
struct Seen {
    http_method: String,
    headers: HashMap<String, String>,
    body: Value,
}

impl Seen {
    fn rpc(&self) -> &str {
        self.body["method"].as_str().unwrap_or("")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    /// 对这个请求的 JSON-RPC 成功回应。
    fn answer(&self, result: Value) -> Value {
        json!({ "jsonrpc": "2.0", "id": self.body["id"], "result": result })
    }

    fn wants_hang(&self) -> bool {
        self.body["params"]["arguments"]["hang"] == true
    }
}

enum Reply {
    Json { status: u16, headers: Vec<(&'static str, &'static str)>, body: Value },
    Text { status: u16, body: &'static str },
    Sse(Vec<Value>),
    Empty(u16),
    Hang,
}

impl Reply {
    fn ok(body: Value) -> Self {
        Self::Json { status: 200, headers: Vec::new(), body }
    }
}

struct MiniHttp {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl MiniHttp {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().clone()
    }
}

type Handler = Arc<dyn Fn(&Seen) -> Reply + Send + Sync>;

async fn mini_http(handler: impl Fn(&Seen) -> Reply + Send + Sync + 'static) -> MiniHttp {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let handler: Handler = Arc::new(handler);
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else { return };
            tokio::spawn(serve(socket, log.clone(), handler.clone()));
        }
    });
    MiniHttp { url: format!("http://127.0.0.1:{port}/mcp"), seen }
}

async fn serve(mut socket: TcpStream, seen: Arc<Mutex<Vec<Seen>>>, handler: Handler) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if let Some(at) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.lines();
    let http_method = lines.next().unwrap_or("").split(' ').next().unwrap_or("").to_string();
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let length: usize = headers.get("content-length").and_then(|value| value.parse().ok()).unwrap_or(0);
    let body_at = head_end + 4;
    while buf.len() < body_at + length {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = serde_json::from_slice(&buf[body_at.min(buf.len())..]).unwrap_or(Value::Null);
    let request = Seen { http_method, headers, body };
    seen.lock().push(request.clone());
    match handler(&request) {
        Reply::Json { status, headers, body } => {
            respond(&mut socket, status, &headers, "application/json", &body.to_string()).await;
        }
        Reply::Text { status, body } => respond(&mut socket, status, &[], "text/plain", body).await,
        Reply::Empty(status) => respond(&mut socket, status, &[], "text/plain", "").await,
        Reply::Sse(events) => {
            let mut text = String::new();
            for event in events {
                text += &format!("event: message\ndata: {event}\n\n");
            }
            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(text.as_bytes()).await;
        }
        Reply::Hang => tokio::time::sleep(Duration::from_secs(60)).await,
    }
    let _ = socket.shutdown().await;
}

async fn respond(socket: &mut TcpStream, status: u16, headers: &[(&str, &str)], content_type: &str, body: &str) {
    let mut head = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (key, value) in headers {
        head += &format!("{key}: {value}\r\n");
    }
    head += "\r\n";
    let _ = socket.write_all(head.as_bytes()).await;
    let _ = socket.write_all(body.as_bytes()).await;
}

/// 和应用里用的一样：不跟随重定向。
fn http_client() -> reqwest::Client {
    crate::llm_http::ensure_tls_provider();
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap()
}

fn remote_tools() -> Value {
    json!({ "tools": [{
        "name": "echo",
        "description": "Echo.",
        "inputSchema": {
            "type": "object",
            "properties": { "text": { "type": "string" }, "region": { "type": "string", "x-mcp-header": "Region" } },
        },
    }] })
}

fn modern_server(seen: &Seen) -> Reply {
    match seen.rpc() {
        "server/discover" => Reply::ok(seen.answer(json!({
            "supportedVersions": [wire::MODERN],
            "capabilities": {},
            "_meta": { wire::META_SERVER_INFO: { "name": "remote", "version": "2" } },
        }))),
        "tools/list" => Reply::ok(seen.answer(remote_tools())),
        "tools/call" if seen.wants_hang() => Reply::Hang,
        "tools/call" => Reply::ok(
            seen.answer(json!({ "content": [{ "type": "text", "text": seen.body["params"]["arguments"]["text"] }] })),
        ),
        _ => Reply::Empty(404),
    }
}

/// 旧版的远端服务：会话号 `session-1`，会话过期之后一律 404；`tools/call` 用流式回应，先发一条通知。
fn legacy_server(expired: Arc<AtomicBool>) -> impl Fn(&Seen) -> Reply + Send + Sync + 'static {
    move |seen: &Seen| {
        match seen.rpc() {
            "server/discover" => return Reply::Text { status: 400, body: "unknown method" },
            "initialize" => {
                return Reply::Json {
                    status: 200,
                    headers: vec![("Mcp-Session-Id", "session-1")],
                    body: seen.answer(json!({
                        "protocolVersion": "2025-06-18",
                        "capabilities": {},
                        "serverInfo": { "name": "old", "version": "1" },
                    })),
                };
            }
            _ => {}
        }
        if seen.header("mcp-session-id") != Some("session-1")
            || seen.header("mcp-protocol-version") != Some("2025-06-18")
        {
            return Reply::Text { status: 400, body: "bad session" };
        }
        if expired.load(Ordering::Relaxed) {
            return Reply::Empty(404);
        }
        match seen.rpc() {
            "notifications/initialized" | "notifications/cancelled" => Reply::Empty(202),
            "tools/list" => Reply::ok(seen.answer(remote_tools())),
            "tools/call" if seen.wants_hang() => Reply::Hang,
            "tools/call" => Reply::Sse(vec![
                json!({ "jsonrpc": "2.0", "method": "notifications/message", "params": { "level": "info", "data": "working" } }),
                seen.answer(json!({ "content": [{ "type": "text", "text": "done" }] })),
            ]),
            _ => Reply::Empty(404),
        }
    }
}

#[tokio::test]
async fn 远端新版服务_每个请求带齐头_参数镜像进头_令牌只发给它() {
    let server = mini_http(modern_server).await;
    let client = match McpClient::connect_http(http_client(), &server.url, Some("secret-token".into()), T).await {
        Ok(client) => client,
        Err(e) => panic!("cannot connect: {}", e.error),
    };
    assert_eq!(client.era(), Era::Modern);
    assert_eq!(client.info().name, "remote");
    assert!(client.pid().is_none() && client.watch_closed().is_none(), "a remote server has no process");

    let list = client.list_tools(T).await.unwrap();
    let echo = list.tools.iter().find(|tool| tool.name == "echo").unwrap();
    let result = client
        .call_tool(echo, json!({ "text": "hi", "region": "us-west" }), T, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(text_of(&result), "hi");
    // 非 ASCII 的参数值按规则编码后再放进头（l10n:ignore 测试数据）
    client.call_tool(echo, json!({ "text": "x", "region": "东京" }), T, &CancellationToken::new()).await.unwrap();

    let seen = server.seen();
    assert_eq!(
        seen.iter().map(Seen::rpc).collect::<Vec<_>>(),
        ["server/discover", "tools/list", "tools/call", "tools/call"]
    );
    for request in &seen {
        assert_eq!(request.http_method, "POST");
        assert_eq!(request.header("mcp-protocol-version"), Some(wire::MODERN));
        assert_eq!(request.header("authorization"), Some("Bearer secret-token"));
        assert_eq!(request.header("mcp-method"), Some(request.rpc()), "the method is mirrored into a header");
        assert_eq!(request.body["params"]["_meta"][wire::META_VERSION], wire::MODERN);
        assert!(request.header("mcp-session-id").is_none(), "the modern protocol has no sessions");
    }
    assert_eq!(seen[2].header("mcp-name"), Some("echo"));
    assert_eq!(seen[2].header("mcp-param-region"), Some("us-west"));
    // l10n:ignore 测试数据
    assert_eq!(seen[3].header("mcp-param-region"), Some(wire::encode_header_value("东京").as_str()));
    assert!(seen[1].header("mcp-name").is_none());
}

#[tokio::test]
async fn 远端旧版服务_会话和版本头_流式回应里的通知_会话过期要重新连() {
    let expired = Arc::new(AtomicBool::new(false));
    let server = mini_http(legacy_server(expired.clone())).await;
    let client = match McpClient::connect_http(http_client(), &server.url, None, T).await {
        Ok(client) => client,
        Err(e) => panic!("cannot connect: {}", e.error),
    };
    assert_eq!(client.era(), Era::Legacy);
    assert_eq!(client.version(), "2025-06-18");
    assert_eq!(client.info().name, "old");

    let mut notes = client.notes();
    let list = client.list_tools(T).await.unwrap();
    let echo = list.tools.iter().find(|tool| tool.name == "echo").unwrap();
    let result = client.call_tool(echo, json!({ "text": "x" }), T, &CancellationToken::new()).await.unwrap();
    assert_eq!(text_of(&result), "done");
    let note = tokio::time::timeout(T, notes.recv()).await.expect("a notification").unwrap();
    assert_eq!(note.method, "notifications/message");

    let seen = server.seen();
    assert_eq!(
        seen.iter().map(Seen::rpc).collect::<Vec<_>>(),
        ["server/discover", "initialize", "notifications/initialized", "tools/list", "tools/call"]
    );
    assert!(seen[0].header("mcp-session-id").is_none() && seen[1].header("mcp-session-id").is_none());
    assert_eq!(
        seen[1].body["params"]["protocolVersion"],
        wire::LEGACY[0],
        "initialize offers the newest legacy version"
    );
    for request in &seen[2..] {
        assert_eq!(request.header("mcp-session-id"), Some("session-1"));
        assert!(request.header("mcp-method").is_none(), "legacy requests do not carry the modern headers");
        assert!(request.body["params"]["_meta"].is_null(), "legacy requests do not carry _meta");
    }

    // 会话过期（404）：这条连接不能再用，上一层据此重新连接
    expired.store(true, Ordering::Relaxed);
    let outcome = client.call_tool(echo, json!({ "text": "x" }), T, &CancellationToken::new()).await;
    assert!(matches!(outcome, Err(McpError::Closed(_))), "{outcome:?}");
    assert!(client.closed().is_some());
}

#[tokio::test]
async fn 远端服务_认证失败不回退旧版_重定向不跟随_错误体里的错误码照常解析() {
    let server = mini_http(|_| Reply::Text { status: 401, body: "no token" }).await;
    let Err(e) = McpClient::connect_http(http_client(), &server.url, None, T).await else { panic!("401 must fail") };
    assert!(matches!(e.error, McpError::Http { status: 401, .. }), "{}", e.error);
    assert_eq!(server.seen().len(), 1, "a rejected token is not retried as an older protocol");

    let server = mini_http(|_| Reply::Json {
        status: 302,
        headers: vec![("Location", "http://127.0.0.1:9/elsewhere")],
        body: json!({}),
    })
    .await;
    let Err(e) = McpClient::connect_http(http_client(), &server.url, Some("t".into()), T).await else {
        panic!("a redirect must fail")
    };
    assert!(matches!(e.error, McpError::Transport(_)), "{}", e.error);
    assert_eq!(server.seen().len(), 1, "the redirect is not followed, so the token goes nowhere else");

    // 版本不支持：新版服务用 HTTP 400 带着 JSON-RPC 错误回应（id 是 null），要按错误解析，而不是当成「不是新版」
    let server = mini_http(|_| Reply::Json {
        status: 400,
        headers: Vec::new(),
        body: json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32022, "message": "unsupported", "data": { "supported": ["2099-01-01"] } } }),
    })
    .await;
    let Err(e) = McpClient::connect_http(http_client(), &server.url, None, T).await else {
        panic!("unsupported versions must fail")
    };
    assert!(matches!(&e.error, McpError::Rpc(rpc) if rpc.code == wire::ERR_UNSUPPORTED_VERSION), "{}", e.error);
    // 新版探测被拒之后会再按旧版试一次，这里同样被拒
    assert_eq!(server.seen().iter().map(Seen::rpc).collect::<Vec<_>>(), ["server/discover", "initialize"]);
}

#[tokio::test]
async fn 远端服务的超时和取消_旧版补发取消通知_新版丢掉回应流就够了() {
    let expired = Arc::new(AtomicBool::new(false));
    let legacy = mini_http(legacy_server(expired)).await;
    let client = McpClient::connect_http(http_client(), &legacy.url, None, T).await.ok().expect("legacy connect");
    let list = client.list_tools(T).await.unwrap();
    let echo = list.tools.iter().find(|tool| tool.name == "echo").unwrap();
    let outcome =
        client.call_tool(echo, json!({ "hang": true }), Duration::from_millis(300), &CancellationToken::new()).await;
    assert!(matches!(outcome, Err(McpError::Timeout(_))), "{outcome:?}");
    let call_id = legacy.seen().iter().rev().find(|s| s.rpc() == "tools/call").unwrap().body["id"].clone();
    let notice = until("the legacy cancellation notice", T, || {
        legacy.seen().into_iter().find(|s| s.rpc() == "notifications/cancelled")
    })
    .await;
    assert_eq!(notice.body["params"]["requestId"], call_id);

    let modern = mini_http(modern_server).await;
    let client = McpClient::connect_http(http_client(), &modern.url, None, T).await.ok().expect("modern connect");
    let list = client.list_tools(T).await.unwrap();
    let echo = list.tools.iter().find(|tool| tool.name == "echo").unwrap();
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        stop.cancel();
    });
    let started = Instant::now();
    let outcome = client.call_tool(echo, json!({ "hang": true }), T, &cancel).await;
    assert!(matches!(outcome, Err(McpError::Cancelled)), "{outcome:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        modern.seen().iter().all(|s| s.rpc() != "notifications/cancelled"),
        "the modern protocol cancels by dropping the stream"
    );
}

// ---------------------------------------------------------------- 一批服务：对账、工具、调用

/// 一个完整的小环境：配置、工作台、MCP 管理器和装了它的引擎，外加一个项目目录。
pub(crate) struct Rig {
    pub dir: PathBuf,
    pub config: Arc<ConfigStore>,
    pub host: Arc<McpHost>,
    pub harness: Harness,
    pub workspace: PathBuf,
    pub project: String,
    pub fake: Fake,
}

impl Rig {
    pub(crate) async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("djg-mcp-rig-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::at(dir.join("home"));
        let workspace = dir.join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = ConfigStore::open(paths.clone());
        let workbench = Workbench::open(&paths);
        let runtime = tokio::runtime::Handle::current();
        let host = McpHost::new(config.clone(), workbench.clone(), paths, runtime.clone());
        let mut builder = Harness::builder(runtime);
        builder.tool_source(host.clone());
        let harness = builder.build();
        let project = workbench.project_for(&workspace).unwrap();
        Self { dir, config, host, harness, workspace, project, fake: Fake::new() }
    }

    /// 总开关打开，把一个运行假服务的配置写进去（确认过，只对这个项目开放），并对账。
    pub(crate) fn add(&self, id: &str, mode: &str) {
        let server = self.fake.server(id, mode, &[&self.project]);
        self.config
            .update(|config| {
                config.mcp.enabled = true;
                config.mcp.servers.push(server);
            })
            .unwrap();
        self.host.reconcile();
    }

    pub(crate) fn tweak(&self, id: &str, change: impl FnOnce(&mut McpServer)) {
        self.config
            .update(|config| {
                let server = config.mcp.servers.iter_mut().find(|server| server.server_id == id).unwrap();
                change(server);
            })
            .unwrap();
    }

    pub(crate) async fn ready(&self, id: &str) {
        until("the server to be ready", Duration::from_secs(60), || {
            (self.host.status(id).state == State::Ready).then_some(())
        })
        .await;
    }

    /// 在项目目录里开一个主会话。
    pub(crate) fn context(&self) -> ToolContext {
        self.context_in(&self.workspace)
    }

    pub(crate) fn context_in(&self, workspace: &std::path::Path) -> ToolContext {
        ToolContext {
            harness: self.harness.clone(),
            session: self.harness.new_session(workspace.to_path_buf()).unwrap(),
            workspace: workspace.to_path_buf(),
            call_id: "test".into(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Default::default(),
        }
    }

    /// 在项目目录里开一个定时任务的会话。
    pub(crate) fn scheduled_context(&self) -> ToolContext {
        let task = Task::new("test", "test", Schedule::Every { minutes: 1 }, 0);
        ToolContext {
            session: self.harness.new_scheduled_session(self.workspace.clone(), &task, "test".into()).unwrap(),
            ..self.context()
        }
    }

    /// 这个会话里模型看得到的 MCP 工具名。
    pub(crate) fn names(&self, meta: &SessionMeta) -> Vec<String> {
        let mut names: Vec<String> = self
            .harness
            .visible_tools(meta)
            .iter()
            .map(|tool| tool.name().to_string())
            .filter(|name| name.starts_with("mcp__"))
            .collect();
        names.sort();
        names
    }

    pub(crate) fn tool(&self, cx: &ToolContext, alias: &str) -> Arc<dyn Tool> {
        self.harness.session_tool(alias, &cx.session.meta()).unwrap_or_else(|| panic!("no tool {alias}"))
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.host.shutdown_blocking();
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

fn all_tools(server: &str) -> Vec<String> {
    let mut names: Vec<String> =
        ["echo", "fail", "hang", "mutate", "die"].iter().map(|n| format!("mcp__{server}__{n}")).collect();
    names.sort();
    names
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 工具只给开放了的项目里的主对话() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let cx = rig.context();
    let meta = cx.session.meta();
    assert_eq!(rig.names(&meta), all_tools("fake"));
    let tool = rig.tool(&cx, "mcp__fake__echo");
    assert_eq!(tool.kind(), djg_core::ToolKind::Mcp);
    assert!(tool.description().contains("Fake fake"), "the description says which server the tool is from");

    // 没开放的项目看不到
    let other = rig.dir.join("other");
    std::fs::create_dir_all(&other).unwrap();
    assert!(rig.names(&rig.context_in(&other).session.meta()).is_empty());

    // 子任务、定时任务、只读的探索子任务、规划模式：一律没有
    let mut child = meta.clone();
    child.parent = Some(ParentLink {
        session_id: "parent".into(),
        root_session_id: "root".into(),
        call_id: "call".into(),
        depth: 1,
        root_run_id: None,
    });
    let mut scheduled = meta.clone();
    scheduled.schedule_task_id = Some("task".into());
    let mut explore = meta.clone();
    explore.profile = Some("explore".into());
    let mut plan = meta.clone();
    plan.permission_mode = PermissionMode::Plan;
    for (what, meta) in [("child", &child), ("scheduled", &scheduled), ("explore", &explore), ("plan", &plan)] {
        assert!(rig.names(meta).is_empty(), "{what} sessions get no MCP tools");
    }
    // 管理器自己也不给（引擎那一层之外再挡一道）；规划模式只有引擎那一层管
    assert!(!ToolSource::tools_for(&*rig.host, &meta).is_empty());
    for (what, meta) in [("child", &child), ("scheduled", &scheduled), ("explore", &explore)] {
        assert!(ToolSource::tools_for(&*rig.host, meta).is_empty(), "the host itself refuses {what} sessions");
    }

    // 你禁止的工具不给模型
    rig.tweak("fake", |server| server.set_rule("die", RULE_DENY, ""));
    let mut expected = all_tools("fake");
    expected.retain(|name| name != "mcp__fake__die");
    assert_eq!(rig.names(&meta), expected);
    assert!(rig.harness.session_tool("mcp__fake__die", &meta).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 总开关关掉就撤下工具并停掉进程_再打开重新启动() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let meta = rig.context().session.meta();
    let pid = rig.host.status("fake").pid.expect("running");
    assert!(alive(pid));

    rig.config.update(|config| config.mcp.enabled = false).unwrap();
    assert!(rig.names(&meta).is_empty());
    dies(pid).await;
    assert_eq!(rig.host.status("fake").state, State::Stopped);

    rig.config.update(|config| config.mcp.enabled = true).unwrap();
    rig.names(&meta);
    rig.ready("fake").await;
    assert_ne!(rig.host.status("fake").pid, Some(pid), "a fresh process");
    assert_eq!(rig.names(&meta), all_tools("fake"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 没确认_确认之后改过_没有项目_都不运行() {
    let rig = Rig::new().await;
    let mut server = rig.fake.server("fake", "modern", &[&rig.project]);
    server.confirmed_fingerprint.clear();
    rig.config
        .update(|config| {
            config.mcp.enabled = true;
            config.mcp.servers.push(server);
        })
        .unwrap();
    rig.host.reconcile();
    let meta = rig.context().session.meta();
    assert!(rig.names(&meta).is_empty());
    assert_eq!(rig.host.status("fake").pid, None, "an unconfirmed server is never started");
    assert!(rig.fake.lines().is_empty());

    rig.tweak("fake", |server| server.confirm());
    rig.names(&meta);
    rig.ready("fake").await;
    let pid = rig.host.status("fake").pid.unwrap();

    // 改了会运行什么、没重新确认（不管是不是通过设置页改的）：停下来
    rig.tweak("fake", |server| server.args.push("--quiet".into()));
    assert!(rig.names(&meta).is_empty());
    dies(pid).await;

    // 确认之后再启动；去掉项目（空表示哪个项目都不开放）又停
    rig.tweak("fake", |server| server.confirm());
    rig.names(&meta);
    rig.ready("fake").await;
    let pid = rig.host.status("fake").pid.unwrap();
    rig.tweak("fake", |server| server.project_allowlist.clear());
    assert!(rig.names(&meta).is_empty());
    dies(pid).await;

    // 单个服务关掉也一样
    rig.tweak("fake", |server| {
        server.project_allowlist = vec![rig.project.clone()];
        server.enabled = false;
    });
    assert!(rig.names(&meta).is_empty());
    assert_eq!(rig.host.status("fake").state, State::Stopped);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 手改配置文件换了程序_确认还是旧的_不会运行新的() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let meta = rig.context().session.meta();
    let pid = rig.host.status("fake").pid.expect("running");

    // 用编辑器（或者别的程序）把程序换掉，别的一个字不动，包括「用户确认过」的记录
    let path = rig.config.paths().config_shard_file("security.toml");
    let mut doc: toml_edit::DocumentMut = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert!(doc["mcp"]["servers"][0]["confirmed_fingerprint"].is_str(), "the confirmation is in the file");
    doc["mcp"]["servers"][0]["command"] = toml_edit::value("/bin/sh");
    std::fs::write(&path, doc.to_string()).unwrap();

    // 配置文件每秒才重新看一次：看到之后，旧的程序停掉，新的程序不会被启动
    until("the edit to be noticed", T, || rig.names(&meta).is_empty().then_some(())).await;
    dies(pid).await;
    let status = rig.host.status("fake");
    assert_eq!((status.state, status.pid), (State::Stopped, None), "the new program was never started");
    let server = rig.config.get().mcp.server("fake").cloned().unwrap();
    assert_eq!(server.command, "/bin/sh");
    assert!(!server.confirmed(), "the old confirmation does not cover the new program");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 调用的结果和出错都带回来_次数有上限() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let cx = rig.context();
    let echo = rig.tool(&cx, "mcp__fake__echo");
    let out = echo.execute(json!({ "text": "hi" }), cx.clone()).await;
    assert!(!out.is_error);
    assert_eq!(out.text, "hi");
    let fail = rig.tool(&cx, "mcp__fake__fail").execute(json!({}), cx.clone()).await;
    assert!(fail.is_error);
    assert_eq!(fail.text, "it failed");
    // 参数不是对象：不会发给服务，也不算次数
    assert!(echo.execute(json!("not an object"), cx.clone()).await.is_error);
    assert_eq!(rig.fake.count("tools/call"), 2);

    rig.tweak("fake", |server| server.call_budget = 3);
    assert!(!echo.execute(json!({ "text": "third" }), cx.clone()).await.is_error);
    assert!(echo.execute(json!({ "text": "fourth" }), cx.clone()).await.is_error, "over the budget");
    assert_eq!(rig.fake.count("tools/call"), 3, "the refused call never reaches the server");
    // 次数按会话算：另一个会话不受影响
    let other = rig.context();
    assert!(!rig.tool(&other, "mcp__fake__echo").execute(json!({ "text": "fresh" }), other.clone()).await.is_error);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 执行时再核对一遍_不是主对话_没开放的项目_你禁止了_都不执行() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let cx = rig.context();
    let echo = rig.tool(&cx, "mcp__fake__echo");
    let args = json!({ "text": "hi" });

    let child = ToolContext { depth: 1, ..cx.clone() };
    assert!(echo.execute(args.clone(), child).await.is_error, "subtasks never call MCP tools");
    assert!(echo.execute(args.clone(), rig.scheduled_context()).await.is_error, "scheduled tasks never call MCP tools");
    let other = rig.dir.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let elsewhere =
        ToolContext { workspace: other.clone(), session: rig.harness.new_session(other).unwrap(), ..cx.clone() };
    assert!(echo.execute(args.clone(), elsewhere).await.is_error, "the project is not allowed to use it");
    rig.tweak("fake", |server| server.set_rule("echo", RULE_DENY, ""));
    assert!(echo.execute(args.clone(), cx.clone()).await.is_error, "denied after the tool was handed out");
    assert_eq!(rig.fake.count("tools/call"), 0, "none of the refused calls reached the server");
    rig.tweak("fake", |server| server.clear_rule("echo"));
    assert!(!echo.execute(args.clone(), cx.clone()).await.is_error);

    // 总开关关掉、服务关掉、配置改过（换了一版）：拿着旧工具也不能调
    rig.config.update(|config| config.mcp.enabled = false).unwrap();
    assert!(echo.execute(args.clone(), cx.clone()).await.is_error, "master switch off");
    rig.config.update(|config| config.mcp.enabled = true).unwrap();
    assert!(!echo.execute(args.clone(), cx.clone()).await.is_error);
    rig.tweak("fake", |server| server.enabled = false);
    assert!(echo.execute(args.clone(), cx.clone()).await.is_error, "the server is switched off");
    rig.tweak("fake", |server| server.enabled = true);
    assert!(!echo.execute(args.clone(), cx.clone()).await.is_error);
    rig.tweak("fake", |server| {
        server.args.push("--quiet".into());
        server.confirm();
    });
    assert!(echo.execute(args, cx).await.is_error, "the tool was handed out for what the server ran before");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 审批之后工具的说明变了_旧的那份不执行_新的可以() {
    let rig = Rig::new().await;
    rig.add("fake", "legacy");
    rig.ready("fake").await;
    let cx = rig.context();
    let approved = rig.tool(&cx, "mcp__fake__echo");
    let before = rig.host.target("mcp__fake__echo").unwrap();
    assert_eq!(before.tool, "echo");
    assert_eq!(before.server_id, "fake");
    assert_eq!(before.hint, super::Hint::ReadOnly);

    // 服务改了工具的说明并通知清单变了：管理器会自己重新取
    let mutate = rig.tool(&cx, "mcp__fake__mutate").execute(json!({}), cx.clone()).await;
    assert!(!mutate.is_error, "{}", mutate.text);
    until("the refreshed tool list", T, || {
        (rig.host.target("mcp__fake__echo").unwrap().digest != before.digest).then_some(())
    })
    .await;

    let args = json!({ "text": "hi" });
    let old = approved.execute(args.clone(), cx.clone()).await;
    assert!(old.is_error, "the version the user approved is gone: {}", old.text);
    assert_eq!(rig.fake.count("tools/call"), 1, "only the mutate call reached the server");
    let current = rig.tool(&cx, "mcp__fake__echo").execute(args, cx.clone()).await;
    assert_eq!(current.text, "hi");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 程序中途退出_状态变成失败_下一次调用自动重新连接() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let cx = rig.context();
    let pid = rig.host.status("fake").pid.unwrap();
    let echo = rig.tool(&cx, "mcp__fake__echo");

    assert!(rig.tool(&cx, "mcp__fake__die").execute(json!({}), cx.clone()).await.is_error);
    let status = rig.host.status("fake");
    assert_eq!(status.state, State::Failed);
    assert!(!status.message.is_empty());
    assert!(
        rig.names(&cx.session.meta()).contains(&"mcp__fake__echo".to_string()),
        "tools stay listed while it is down"
    );

    let out = echo.execute(json!({ "text": "again" }), cx.clone()).await;
    assert_eq!(out.text, "again");
    let status = rig.host.status("fake");
    assert_eq!(status.state, State::Ready);
    assert_ne!(status.pid, Some(pid), "a new process");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 取消正在进行的调用() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let cx = rig.context();
    let hang = rig.tool(&cx, "mcp__fake__hang");
    let stop = cx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        stop.cancel();
    });
    let started = Instant::now();
    let out = hang.execute(json!({}), cx.clone()).await;
    assert!(out.is_error);
    assert!(started.elapsed() < Duration::from_secs(10));
    until("the server to hear about it", T, || (rig.fake.count("notifications/cancelled") == 1).then_some(())).await;
    assert_eq!(rig.host.status("fake").state, State::Ready, "cancelling a call keeps the connection");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 手动重启和退出时的清理() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let first = rig.host.status("fake").pid.unwrap();
    rig.host.restart("fake");
    let second = until("a restarted process", Duration::from_secs(60), || {
        let status = rig.host.status("fake");
        (status.state == State::Ready && status.pid != Some(first)).then_some(status.pid)
    })
    .await
    .unwrap();
    dies(first).await;
    assert!(alive(second));

    rig.host.shutdown_blocking();
    assert!(!alive(second), "quitting stops every program");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 改了会运行什么并重新确认_旧进程停掉_新的接上() {
    let rig = Rig::new().await;
    rig.add("fake", "modern");
    rig.ready("fake").await;
    let meta = rig.context().session.meta();
    let first = rig.host.status("fake").pid.expect("running");

    // 设置页的做法：改了会运行什么，用户确认新的一版
    rig.tweak("fake", |server| {
        server.args.push("--quiet".into());
        server.confirm();
    });
    rig.names(&meta);
    let second = until("a process for the new version", Duration::from_secs(60), || {
        let status = rig.host.status("fake");
        (status.state == State::Ready && status.pid != Some(first)).then_some(status.pid)
    })
    .await
    .unwrap();
    dies(first).await;
    assert!(alive(second));
    assert_eq!(rig.names(&meta), all_tools("fake"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 移除服务时_令牌和密钥变量从凭据库里删掉_别的服务和模型的密钥不动() {
    let rig = Rig::new().await;
    let credentials = rig.config.credentials();
    for (key, value) in [
        ("mcp:web", "token"),
        ("mcp:web:env:API_KEY", "secret"),
        ("mcp:other", "other-token"),
        ("mcp:other:env:API_KEY", "other-secret"),
        ("deepseek", "sk-model-key"),
    ] {
        credentials.set(key, value).unwrap();
    }
    let web = McpServer {
        server_id: "web".into(),
        secret_env: vec!["API_KEY".into()],
        credential_ref: Some("mcp:web".into()),
        ..McpServer::default()
    };
    rig.host.purge_credentials(&web);
    assert_eq!(credentials.get("mcp:web"), None);
    assert_eq!(credentials.get("mcp:web:env:API_KEY"), None);
    assert_eq!(credentials.get("mcp:other").as_deref(), Some("other-token"));
    assert_eq!(credentials.get("mcp:other:env:API_KEY").as_deref(), Some("other-secret"));
    assert_eq!(credentials.get("deepseek").as_deref(), Some("sk-model-key"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 两个工具得到同一个给模型看的名字_只接入第一个() {
    let rig = Rig::new().await;
    rig.add("fake", "clash");
    rig.ready("fake").await;
    let status = rig.host.status("fake");
    let names: Vec<&str> = status.tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["a.b", "fine"], "the first of the clashing tools wins");
    assert_eq!(status.skipped.len(), 1, "{:?}", status.skipped);
    assert_eq!(rig.names(&rig.context().session.meta()).len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 远端服务_令牌从凭据库取_不进配置文件() {
    let server = mini_http(modern_server).await;
    let rig = Rig::new().await;
    rig.config.credentials().set("mcp:web", "tok-123").unwrap();
    let mut remote = McpServer {
        server_id: "web".into(),
        name: "Web".into(),
        transport: TRANSPORT_HTTP.into(),
        enabled: true,
        url: server.url.clone(),
        credential_ref: Some("mcp:web".into()),
        project_allowlist: vec![rig.project.clone()],
        ..McpServer::default()
    };
    remote.confirm();
    rig.config
        .update(|config| {
            config.mcp.enabled = true;
            config.mcp.servers.push(remote);
        })
        .unwrap();
    rig.host.reconcile();
    rig.ready("web").await;
    let status = rig.host.status("web");
    assert_eq!(status.server_name, "remote");
    assert_eq!(status.protocol, wire::MODERN);
    assert_eq!(status.pid, None);
    assert!(server.seen().iter().all(|request| request.header("authorization") == Some("Bearer tok-123")));

    let cx = rig.context();
    let out = rig.tool(&cx, "mcp__web__echo").execute(json!({ "text": "remote" }), cx.clone()).await;
    assert_eq!(out.text, "remote");
    let saved: String =
        rig.config.config_paths().iter().map(|p| std::fs::read_to_string(p).unwrap_or_default()).collect();
    assert!(!saved.contains("tok-123"), "the token only lives in the credentials store");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 远端服务_令牌的键指到别的密钥上_不启动_模型的_api_key_不会发出去() {
    let server = mini_http(modern_server).await;
    let rig = Rig::new().await;
    // 手改配置文件，让服务的令牌指向模型服务的密钥
    rig.config.credentials().set("deepseek", "sk-model-key").unwrap();
    let mut remote = McpServer {
        server_id: "web".into(),
        name: "Web".into(),
        transport: TRANSPORT_HTTP.into(),
        enabled: true,
        url: server.url.clone(),
        credential_ref: Some("deepseek".into()),
        project_allowlist: vec![rig.project.clone()],
        ..McpServer::default()
    };
    remote.confirm();
    rig.config
        .update(|config| {
            config.mcp.enabled = true;
            config.mcp.servers.push(remote);
        })
        .unwrap();
    rig.host.reconcile();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.host.status("web").state, State::Stopped, "a server with a foreign token key never runs");
    assert!(server.seen().is_empty(), "nothing was sent: {:?}", server.seen().len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 远端旧版服务丢了会话_后台发现之后_下一次调用重新握手() {
    let expired = Arc::new(AtomicBool::new(false));
    let server = mini_http(legacy_server(expired.clone())).await;
    let rig = Rig::new().await;
    let mut remote = McpServer {
        server_id: "web".into(),
        name: "Web".into(),
        transport: TRANSPORT_HTTP.into(),
        enabled: true,
        url: server.url.clone(),
        project_allowlist: vec![rig.project.clone()],
        ..McpServer::default()
    };
    remote.confirm();
    rig.config
        .update(|config| {
            config.mcp.enabled = true;
            config.mcp.servers.push(remote);
        })
        .unwrap();
    rig.host.reconcile();
    rig.ready("web").await;
    let cx = rig.context();
    let echo = rig.tool(&cx, "mcp__web__echo");
    assert_eq!(echo.execute(json!({ "text": "x" }), cx.clone()).await.text, "done");

    // 会话过期了，是后台重新取工具清单时发现的：那条连接记为已断，但服务的状态还停在「就绪」
    expired.store(true, Ordering::Relaxed);
    let lists = || server.seen().iter().filter(|seen| seen.rpc() == "tools/list").count();
    rig.host.refresh("web");
    until("the refresh to reach the server", T, || (lists() >= 2).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    expired.store(false, Ordering::Relaxed);

    // 服务又肯接受了：下一次调用要先重新握手，而不是继续用丢了会话的那条连接
    let out = echo.execute(json!({ "text": "x" }), cx.clone()).await;
    assert_eq!(out.text, "done", "{}", out.text);
    let handshakes = server.seen().iter().filter(|seen| seen.rpc() == "initialize").count();
    assert_eq!(handshakes, 2, "the dead session was replaced by a new connection");
}

#[tokio::test]
async fn 远端服务_认证失败的错误体里有错误码也按认证失败说_回应超过上限就丢弃() {
    // 401 的回应体恰好是 JSON-RPC 错误：认证失败就是认证失败，不能当成协议问题再换旧版试一次
    let server = mini_http(|_| Reply::Json {
        status: 401,
        headers: Vec::new(),
        body: json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32001, "message": "who are you" } }),
    })
    .await;
    let Err(e) = McpClient::connect_http(http_client(), &server.url, None, T).await else { panic!("401 must fail") };
    assert!(matches!(e.error, McpError::Http { status: 401, .. }), "{}", e.error);
    assert_eq!(server.seen().len(), 1, "an authentication failure is not retried as an older protocol");

    // 回应超过上限：整块的 JSON 和流式的都一样，丢掉并报错
    let huge = "x".repeat(wire::MAX_MESSAGE_BYTES + 1024);
    for streamed in [false, true] {
        let text = huge.clone();
        let server = mini_http(move |seen| match seen.rpc() {
            "tools/call" => {
                let answer = seen.answer(json!({ "content": [{ "type": "text", "text": text }] }));
                if streamed { Reply::Sse(vec![answer]) } else { Reply::ok(answer) }
            }
            _ => modern_server(seen),
        })
        .await;
        let client = McpClient::connect_http(http_client(), &server.url, None, T).await.ok().expect("connect");
        let list = client.list_tools(T).await.unwrap();
        let echo = list.tools.iter().find(|tool| tool.name == "echo").unwrap();
        let outcome = client.call_tool(echo, json!({ "text": "x" }), T, &CancellationToken::new()).await;
        assert!(matches!(outcome, Err(McpError::TooLarge)), "streamed = {streamed}: {outcome:?}");
    }
}
