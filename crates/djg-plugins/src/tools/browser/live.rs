//! 只访问回环服务器。使用本机安装的浏览器、全新临时配置和真实工具调度，无系统输入。
use djg_core::{Harness, Tool, ToolContext, store::MemoryStore};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{BrowserCommand, BrowserHost, BrowserTool};
use crate::{AppPaths, config::ConfigStore};

struct Temp(std::path::PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "requires installed Chrome"]
async fn live_chrome() {
    run("chrome").await
}

#[tokio::test]
#[ignore = "requires installed Edge"]
async fn live_edge() {
    run("edge").await
}

async fn run(backend: &str) {
    let root = Temp(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()));
    let config = ConfigStore::open(AppPaths::at(root.0.clone()));
    let host = Arc::new(BrowserHost::new(config.paths().browser_dir()));
    let tool = BrowserTool::new(host, config.clone());
    tool.external.headless.store(true, Ordering::Relaxed);
    let harness = Harness::builder(tokio::runtime::Handle::current()).store(Arc::new(MemoryStore::default())).build();
    let cx = ToolContext {
        workspace: root.0.clone(),
        session: harness.new_session(root.0.clone()).unwrap(),
        harness,
        cancel: Default::default(),
        depth: 0,
        call_id: "browser-test".into(),
        observer: Default::default(),
        root_run_id: None,
    };
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = server.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/");
    let submitted = Arc::new(AtomicUsize::new(0));
    let count = submitted.clone();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = server.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                let mut request = [0; 4096];
                let Ok(n) = stream.read(&mut request).await else { return };
                let request = String::from_utf8_lossy(&request[..n]);
                let response = if request.starts_with("GET /redirect ") {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://localhost:{port}/forbidden\r\nConnection: close\r\n\r\n"
                    )
                } else if request.starts_with("GET /signin ") {
                    "HTTP/1.1 302 Found\r\nLocation: /profile\r\nSet-Cookie: test_identity=local; Max-Age=3600; Path=/; HttpOnly\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()
                } else if request.starts_with("GET /profile ") || request.starts_with("GET /profile?") {
                    let signed_in = request.contains("test_identity=local");
                    let html = if signed_in { "<body>Identity present</body>" } else { "<body>Identity absent</body>" };
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    )
                } else {
                    if request.starts_with("POST /save ") || request.starts_with("GET /forbidden ") {
                        count.fetch_add(1, Ordering::SeqCst);
                    }
                    let html = r#"<!doctype html><title>Shop</title>
                    <a id="new" href="/profile" target="_blank">Profile</a><form><input placeholder="Item" id="item"><select id="size"><option>Small</option><option>Large</option></select>
                    <button id="submit">Order</button></form><p id="result">Ready</p>
                    <script>document.querySelector('form').onsubmit=async e=>{
                    e.preventDefault();await fetch('/save',{method:'POST'});
                    document.querySelector('#result').textContent='Saved '+item.value+' '+size.value;
                    };</script>"#;
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                        html.len()
                    )
                };
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    let call = |mut v: Value| {
        v["backend"] = json!(backend);
        tool.execute(v, cx.clone())
    };
    let ok = |out: djg_core::ToolOutput| {
        assert!(!out.is_error, "{}", out.text);
        out.text
    };
    let dir = config.paths().browser_dir();
    crate::browser::identity::set_persistent(&dir, &cx.session.id, backend, true).unwrap();
    let signin = ok(call(json!({"action":"navigate","url":format!("{url}signin")})).await);
    assert!(signin.contains("/profile"));
    assert!(crate::browser::identity::set_persistent(&dir, &cx.session.id, backend, false).is_err());
    let open = ok(call(json!({"action":"navigate","url":url})).await);
    let tab = serde_json::from_str::<Value>(&open).unwrap()["tab_id"].as_u64().unwrap();
    let snap = ok(call(json!({"action":"snapshot","full":true})).await);
    let elements = serde_json::from_str::<Value>(&snap).unwrap();
    let field = elements["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|row| row.as_str().filter(|s| s.contains("Item")))
        .unwrap();
    let id = field.split_once(']').unwrap().0.trim_start_matches('[');
    ok(call(json!({"action":"batch","steps":[
        {"action":"type","ref":id,"text":"Books"},
        {"action":"select","selector":"#size","value":"Large"},
        {"action":"click","selector":"#submit"},
        {"action":"wait_for","selector":"#result","text":"Saved Books Large"}
    ]}))
    .await);
    assert_eq!(submitted.load(Ordering::SeqCst), 1);
    // 服务端已经收到写请求，但晚到的界面条件超时，后面的第二次提交绝不能执行。
    let failed = call(json!({"action":"batch","tab_id":tab,"steps":[
        {"action":"click","selector":"#submit"},
        {"action":"wait_for","selector":"#missing","timeout_ms":350},
        {"action":"click","selector":"#submit"}
    ]}))
    .await;
    assert!(failed.is_error);
    let mut checkpoint = String::new();
    for _ in 0..2 {
        let recovery = ok(call(json!({"action":"recover"})).await);
        let record: Value = serde_json::from_str(&recovery).unwrap();
        assert_eq!(record["completed_steps"], 1);
        assert_eq!(record["review_step"], 2);
        assert_eq!(record["first_not_started"], 3);
        assert_eq!(record["tab_id"], tab);
        assert_eq!(record["replayed"], false);
        checkpoint = record["checkpoint"].as_str().unwrap().to_owned();
        assert!(record["observation"]["text"].as_str().unwrap().contains("Saved Books Large"));
    }
    assert_eq!(submitted.load(Ordering::SeqCst), 2);
    // 取消等待后旧响应不得落到新请求上。
    let cancelled = cx.clone();
    let token = tokio_util::sync::CancellationToken::new();
    let pending = tool.execute(
        json!({"action":"wait_for","backend":backend,"selector":"#absent","timeout_ms":10000}),
        ToolContext { cancel: token.clone(), ..cancelled },
    );
    let (result, _) = tokio::join!(pending, async {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        token.cancel();
    });
    assert!(result.is_error);
    assert!(ok(call(json!({"action":"snapshot","full":true})).await).contains("Saved Books Large"));
    let other_session = cx.harness.new_session(root.0.clone()).unwrap();
    let isolated = tool
        .execute(
            json!({"action":"snapshot","backend":backend,"tab_id":tab}),
            ToolContext { session: other_session, ..cx.clone() },
        )
        .await;
    assert!(isolated.is_error);
    let image = tool
        .external
        .run(
            backend,
            BrowserCommand {
                session_id: cx.session.id.clone(),
                action: "screenshot".into(),
                args: json!({}),
                want_image: true,
            },
        )
        .await
        .unwrap()
        .image
        .unwrap();
    assert!(image.width > 100 && image.height > 100);
    let second = ok(call(json!({"action":"open_tab","url":url})).await);
    let other = serde_json::from_str::<Value>(&second).unwrap()["tab_id"].as_u64().unwrap();
    assert_ne!(tab, other);
    let history = crate::tools::automation_checkpoints(config.paths(), &cx.session.id).unwrap();
    assert!(history.iter().any(|record| record.id == checkpoint && record.needs_review()));
    let prior = ok(call(json!({"action":"recover","checkpoint":checkpoint})).await);
    let prior: Value = serde_json::from_str(&prior).unwrap();
    assert_eq!(prior["checkpoint"], checkpoint);
    assert_eq!(prior["tab_id"], tab);
    assert_eq!(prior["completed_steps"], 1);
    assert!(call(json!({"action":"type","ref":id,"text":"wrong"})).await.is_error);
    ok(call(json!({"action":"switch_tab","tab_id":tab})).await);
    ok(call(json!({"action":"handoff"})).await);
    assert!(call(json!({"action":"snapshot"})).await.is_error);
    ok(call(json!({"action":"resume","tab_id":tab})).await);
    assert!(call(json!({"action":"click","selector":"#submit"})).await.is_error);
    assert!(ok(call(json!({"action":"snapshot","full":true})).await).contains("Saved Books Large"));
    assert!(call(json!({"action":"type","ref":id,"text":"stale"})).await.is_error);
    config.update(|c| c.permissions.deny.push("fetch:localhost".into())).unwrap();
    assert!(call(json!({"action":"navigate","url":format!("{url}redirect"),"tab_id":other})).await.is_error);
    assert_eq!(submitted.load(Ordering::SeqCst), 2);
    tool.external.close_as_user(&cx.session.id, backend, other).await;
    assert!(call(json!({"action":"snapshot","tab_id":other})).await.is_error);
    let reopened = ok(call(json!({"action":"navigate","url":url})).await);
    let replacement = serde_json::from_str::<Value>(&reopened).unwrap()["tab_id"].as_u64().unwrap();
    assert_ne!(replacement, other);
    for id in [replacement, tab] {
        ok(call(json!({"action":"close_tab","tab_id":id})).await);
    }
    assert_eq!(ok(call(json!({"action":"list_tabs"})).await), "[]");
    // 真正关闭独立浏览器进程，再次读取断点不能重新打开页面或向新进程重放写入。
    let opened = ok(call(json!({"action":"navigate","url":url})).await);
    let old = serde_json::from_str::<Value>(&opened).unwrap()["tab_id"].as_u64().unwrap();
    tool.external.disconnect_for_test(&cx.session.id, backend).await;
    let recovered = ok(call(json!({"action":"recover"})).await);
    let progress: Value = serde_json::from_str(&recovered).unwrap();
    assert!(progress["observation_error"].is_string());
    assert_eq!(ok(call(json!({"action":"list_tabs"})).await), "[]");
    let reopened = ok(call(json!({"action":"navigate","url":format!("{url}profile")})).await);
    assert!(ok(call(json!({"action":"snapshot","full":true})).await).contains("Identity present"));
    let other_session = cx.harness.new_session(root.0.clone()).unwrap();
    let isolated = |mut args: Value| {
        args["backend"] = json!(backend);
        tool.execute(args, ToolContext { session: other_session.clone(), ..cx.clone() })
    };
    ok(isolated(json!({"action":"navigate","url":format!("{url}profile")})).await);
    assert!(ok(isolated(json!({"action":"snapshot","full":true})).await).contains("Identity absent"));
    ok(isolated(json!({"action":"close_tab"})).await);
    let fresh = serde_json::from_str::<Value>(&reopened).unwrap()["tab_id"].as_u64().unwrap();
    assert_ne!(old, fresh);
    assert!(call(json!({"action":"click","tab_id":old,"selector":"#submit"})).await.is_error);
    ok(call(json!({"action":"navigate","tab_id":fresh,"url":url})).await);
    let mut approved = json!({"backend":backend,"action":"snapshot"});
    tool.prepare(&mut approved, &cx).await.unwrap();
    assert_eq!(approved["tab_id"], fresh);

    // 临时 tabs、驾驶权与页面版本均在审批前绑定。
    let second = ok(call(
        json!({"action":"open_tab","url":format!("{url}profile?session_id=FAKE_SESSION&key=FAKE_KEY&code=FAKE_CODE")}),
    )
    .await);
    let second = serde_json::from_str::<Value>(&second).unwrap()["tab_id"].as_u64().unwrap();
    let pinned = ok(tool.execute(approved, cx.clone()).await);
    assert_eq!(serde_json::from_str::<Value>(&pinned).unwrap()["tab_id"], fresh);
    let snap = ok(call(json!({"action":"snapshot","tab_id":second,"full":true})).await);
    for fake in ["FAKE_SESSION", "FAKE_KEY", "FAKE_CODE"] {
        assert!(!snap.contains(fake));
    }
    let mut stale = json!({"backend":backend,"action":"click","tab_id":fresh,"selector":"#submit"});
    tool.prepare(&mut stale, &cx).await.unwrap();
    use crate::browser::ExternalControl;
    tool.host.control_external(cx.session.id.clone(), backend, ExternalControl::Handoff(fresh)).await.unwrap();
    tool.host.control_external(cx.session.id.clone(), backend, ExternalControl::Resume(fresh)).await.unwrap();
    ok(call(json!({"action":"snapshot","tab_id":fresh,"full":true})).await);
    assert!(tool.execute(stale, cx.clone()).await.is_error);
    assert_eq!(submitted.load(Ordering::SeqCst), 2);
    let mut stale_batch = json!({"action":"batch","backend":backend,"steps":[
        {"action":"snapshot","tab_id":fresh},
        {"action":"snapshot","tab_id":second},
        {"action":"click","tab_id":second,"selector":"#submit"}
    ]});
    tool.prepare(&mut stale_batch, &cx).await.unwrap();
    ok(call(json!({"action":"navigate","tab_id":second,"url":url})).await);
    let result = tool.execute(stale_batch, cx.clone()).await;
    assert!(result.is_error && result.text.contains("[Step 2"), "{}", result.text);
    assert_eq!(submitted.load(Ordering::SeqCst), 2);
    let popup = call(json!({"action":"click","selector":"#new","tab_id":fresh})).await;
    assert!(popup.is_error && popup.text.contains("open_tab"), "{}", popup.text);

    // 跨标签的失败复核包含真正提交过的页面，等待中的实例也不会挡住另一个对话。
    let failed = call(json!({"action":"batch","steps":[
        {"action":"click","tab_id":fresh,"selector":"#submit"},
        {"action":"wait_for","tab_id":second,"selector":"#missing","timeout_ms":300}
    ]}))
    .await;
    assert!(failed.is_error);
    let recovered: Value = serde_json::from_str(&ok(call(json!({"action":"recover"})).await)).unwrap();
    assert_eq!(recovered["observations"].as_array().unwrap().len(), 2);
    assert!(recovered["observations"][0]["observation"]["text"].as_str().unwrap().contains("Saved"));
    assert_eq!(submitted.load(Ordering::SeqCst), 3);
    ok(call(json!({"action":"click","tab_id":fresh,"selector":"#item"})).await);
    let records = crate::tools::automation_checkpoints(config.paths(), &cx.session.id).unwrap();
    assert!(records.iter().any(|r| r.state == "dispatched" && r.tab_id == Some(fresh)));
    let pending = call(json!({"action":"wait_for","selector":"#absent","timeout_ms":1700}));
    let (out, other) = tokio::join!(pending, async {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        tokio::time::timeout(std::time::Duration::from_millis(650), isolated(json!({"action":"list_tabs"}))).await
    });
    assert!(out.is_error);
    assert_eq!(ok(other.expect("separate conversations must not queue together")), "[]");
    assert!(crate::browser::identity::set_persistent(&dir, &cx.session.id, backend, false).is_err());
    // 删除对话时实例仍在运行。管道收到删除标记后应关闭实例并移除当前身份。
    crate::browser::session_data::retire(config.paths(), &cx.session.id).unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while crate::browser::identity::enabled(&dir, &cx.session.id, backend).unwrap() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    assert!(crate::tools::automation_checkpoints(config.paths(), &cx.session.id).unwrap().is_empty());
    let stale = call(json!({"action":"click","tab_id":tab,"selector":"#submit"})).await;
    assert!(stale.is_error);
    assert_eq!(submitted.load(Ordering::SeqCst), 3);
    crate::browser::identity::set_persistent(&dir, &cx.session.id, backend, false).unwrap();
    assert!(!crate::browser::identity::enabled(&dir, &cx.session.id, backend).unwrap());
    let isolated_sid = other_session.id.clone();
    tool.host.control_external(isolated_sid.clone(), backend, ExternalControl::Open).await.unwrap();
    let opened = tool.host.external_tab(&isolated_sid, backend).flatten().unwrap();
    assert!(opened.manual);
    assert!(tool.host.control_external(isolated_sid.clone(), backend, ExternalControl::End(0)).await.is_err());
    tool.host.control_external(isolated_sid.clone(), backend, ExternalControl::End(opened.id)).await.unwrap();
    assert_eq!(tool.host.external_tab(&isolated_sid, backend), Some(None));
    task.abort();
}
