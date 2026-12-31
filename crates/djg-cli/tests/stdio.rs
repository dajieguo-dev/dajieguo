//! 通过真实子进程核对公开客户端类型、会话隔离与帧边界。
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use djg_protocol::{CLIENT_VERSION, ClientNotification, ClientRequest, ClientResponse};
use serde_json::{Value, json};

fn request(req: ClientRequest) -> String {
    let mut v = json!(req);
    v["id"] = json!(1);
    v["jsonrpc"] = json!("2.0");
    format!("{v}\n")
}

#[test]
fn stdio_uses_public_protocol_and_exits_without_eof() {
    let dir = std::env::temp_dir().join(djg_core::new_id());
    std::fs::create_dir(&dir).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_djg"));
    // 不继承用户可能配置的模型密钥，保留启动进程必需的系统目录。
    cmd.env_clear();
    for key in ["PATH", "SystemRoot", "TEMP", "TMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    let mut child = cmd
        .args(["serve", "--stdio"])
        .current_dir(&dir)
        .env("HOME", &dir)
        .env("USERPROFILE", &dir)
        .env("DAJIEGUO_HOME", dir.join("home"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next = || serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
    writeln!(input, "{}", "x".repeat(1024 * 1024 + 8)).unwrap();
    assert_eq!(next()["error"]["code"], -32600);
    writeln!(input, "{}", json!({"id":1,"jsonrpc":"2.0","method":"initialize","params":{"protocol_version":"oops"}}))
        .unwrap();
    assert_eq!(next()["error"]["code"], -32602);
    assert!(!dir.join("home").exists());
    let init = request(ClientRequest::Initialize { protocol_version: CLIENT_VERSION, client_name: None });
    input.write_all(&init.as_bytes()[..7]).unwrap();
    input.write_all(&init.as_bytes()[7..]).unwrap();
    let parse = |v: Value| serde_json::from_value::<ClientResponse>(v["result"].clone()).unwrap();
    assert!(
        matches!(parse(next()), ClientResponse::Initialized{capabilities,..} if capabilities.contains(&"session/list".to_owned()))
    );
    let mut send = |r| input.write_all(request(r).as_bytes()).unwrap();
    send(ClientRequest::SessionCreate { workspace: "..".into() });
    assert_eq!(next()["error"]["data"]["client_code"], "unauthorized");
    send(ClientRequest::SessionCreate { workspace: ".".into() });
    let ClientResponse::Session { session_id, .. } = parse(next()) else { panic!("missing session") };
    send(ClientRequest::SessionList);
    assert!(
        matches!(parse(next()),ClientResponse::Sessions{sessions,..} if sessions.len()==1 && sessions[0].session_id==session_id)
    );
    send(ClientRequest::SessionResume { session_id: "unknown".into() });
    assert_eq!(next()["error"]["data"]["client_code"], "not_found");
    send(ClientRequest::SessionResume { session_id: session_id.clone() });
    assert!(matches!(parse(next()),ClientResponse::Session{session_id:s,..} if s==session_id));
    send(ClientRequest::RunStart { session_id: session_id.clone(), text: "test".into(), idempotency_key: None });
    let ClientResponse::RunAccepted { target: Some(target), .. } = parse(next()) else { panic!("missing run target") };
    let done = next();
    assert_eq!(done["method"], "run/finished");
    let event: ClientNotification = serde_json::from_value(done["params"].clone()).unwrap();
    assert!(
        matches!(event,ClientNotification::RunFinished{run_id:Some(id),status,..} if id==target.run_id && status=="failed")
    );
    send(ClientRequest::RunCancel { target });
    assert!(matches!(parse(next()),ClientResponse::Control{result} if result=="already_done"));
    send(ClientRequest::Shutdown);
    assert_eq!(parse(next()), ClientResponse::Ok);
    assert!(child.wait().unwrap().success());
    assert!(lines.next().is_none());
    std::fs::remove_dir_all(dir).unwrap();
}
