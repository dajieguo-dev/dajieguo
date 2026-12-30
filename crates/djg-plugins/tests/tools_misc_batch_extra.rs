use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use djg_core::tool::FileObserver;
use djg_core::{ExclusionKind, Session, TodoStatus, Tool, ToolContext, ToolDisplay};
use djg_plugins::{App, AppPaths};
use serde_json::json;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("djg-misc-batch-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn boot_env(tag: &str) -> (TempRoot, App, PathBuf) {
    let root = TempRoot::new(tag);
    let ws = root.0.join("workspace");
    fs::create_dir_all(&ws).unwrap();
    let app = djg_plugins::boot_at(AppPaths::at(root.0.join("data")), tokio::runtime::Handle::current());
    (root, app, ws)
}

fn tool(app: &App, name: &str) -> Arc<dyn Tool> {
    app.harness.tools().get(name).unwrap_or_else(|| panic!("缺少工具 {name}"))
}

fn cx(app: &App, session: &Arc<Session>, ws: &Path, observer: Arc<FileObserver>) -> ToolContext {
    ToolContext {
        harness: app.harness.clone(),
        session: session.clone(),
        call_id: djg_core::new_id(),
        cancel: Default::default(),
        workspace: ws.to_path_buf(),
        observer,
        depth: 0,
        root_run_id: None,
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_read_完整读取可接续编辑而排除文件不泄露也不解锁编辑() {
    let (_root, app, ws) = boot_env("batch-edit");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let batch = tool(&app, "batch_read");
    let edit = tool(&app, "edit");

    write(&ws.join("visible.txt"), "alpha\nbeta\ngamma\n");
    write(&ws.join("excluded.txt"), "EXCLUDED_SECRET_CONTENT\n");
    #[cfg(unix)]
    std::os::unix::fs::symlink(ws.join("excluded.txt"), ws.join("excluded_alias.txt")).unwrap();

    let project_id = app.workbench.project_for(&ws).unwrap();
    let roots: Vec<PathBuf> = app.harness.context_rules(&ws).unwrap().roots().to_vec();
    app.workbench.add_context_exclusion(&project_id, &roots, ExclusionKind::Path, "excluded.txt").unwrap();

    #[cfg(unix)]
    let batch_files = vec![
        json!({"path": "visible.txt"}),
        json!({"path": "excluded.txt"}),
        json!({"path": "excluded_alias.txt", "offset": 1, "limit": 10}),
    ];
    #[cfg(not(unix))]
    let batch_files = vec![json!({"path": "visible.txt"}), json!({"path": "excluded.txt"})];
    let out = batch
        .execute(
            json!({
                "files": batch_files
            }),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("alpha"), "{}", out.text);
    assert!(!out.text.contains("EXCLUDED_SECRET_CONTENT"), "排除文件及其符号链接别名都不得泄露：{}", out.text);

    let edit_visible = edit
        .execute(
            json!({"path": "visible.txt", "old_string": "beta", "new_string": "BETA"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!edit_visible.is_error, "完整交付的 batch_read 应登记摘要供后续 edit 使用：{}", edit_visible.text);
    assert_eq!(fs::read_to_string(ws.join("visible.txt")).unwrap(), "alpha\nBETA\ngamma\n");

    let edit_excluded = edit
        .execute(
            json!({"path": "excluded.txt", "old_string": "EXCLUDED", "new_string": "X"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(edit_excluded.is_error, "未交付内容的排除文件不应被 batch_read 登记为已读");

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_read_二十文件上限多字节预算与参数错误() {
    let (_root, app, ws) = boot_env("batch-limits");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let batch = tool(&app, "batch_read");

    let files: Vec<_> = (0..22).map(|i| json!({"path": format!("f{i:02}.txt")})).collect();
    for i in 0..22 {
        write(&ws.join(format!("f{i:02}.txt")), &format!("body {i}\n"));
    }
    let capped = batch.execute(json!({"files": files}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(!capped.is_error, "{}", capped.text);
    assert_eq!(capped.text.matches("=== ").count(), 20, "显式列表最多处理 20 个文件：{}", capped.text);
    assert!(!capped.text.contains("f20.txt") && !capped.text.contains("f21.txt"));

    let mut emoji_lines = String::new();
    for i in 0..80 {
        emoji_lines.push_str(&format!("{i:02}: {}\n", "🌿文".repeat(20)));
    }
    write(&ws.join("emoji.txt"), &emoji_lines);
    let budgeted = batch
        .execute(
            json!({"files": [{"path": "emoji.txt", "limit": 1000}], "max_chars": 1000}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!budgeted.is_error, "{}", budgeted.text);
    assert!(budgeted.text.chars().count() <= 1000, "字符预算必须按字符而非字节且截断不越界");
    assert!(budgeted.text.contains("Output budget reached (1000 chars)"), "{}", budgeted.text);

    let no_args = batch.execute(json!({}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(no_args.is_error);
    let bad_re = batch
        .execute(json!({"files": [{"path": "f00.txt", "pattern": "("}]}), cx(&app, &session, &ws, obs.clone()))
        .await;
    assert!(bad_re.is_error);
    let bad_glob = batch.execute(json!({"glob": "["}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(bad_glob.is_error);
    let missing_root =
        batch.execute(json!({"glob": "*.txt", "path": "missing-dir"}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(missing_root.is_error);
    let no_match = batch
        .execute(
            json!({"files": [{"path": "f00.txt", "pattern": "never_matches_token"}]}),
            cx(&app, &session, &ws, obs),
        )
        .await;
    assert!(!no_match.is_error && no_match.text.contains("Checked 1 file(s); no lines matched"), "{}", no_match.text);

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn todo_write_清洗空项计数与格式错误() {
    let (_root, app, ws) = boot_env("todo");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let todo_tool = tool(&app, "todo_write");

    let out = todo_tool
        .execute(
            json!({
                "todos": [
                    {"content": "  第一步  ", "status": "completed", "active_form": "   "},
                    {"content": "   ", "status": "pending"},
                    {"content": "第二步", "status": "in_progress", "active_form": "正在做第二步"},
                    {"content": "第三步", "status": "in_progress"}
                ]
            }),
            cx(&app, &session, &ws, Default::default()),
        )
        .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(out.text.contains("(1/3 completed)"), "{}", out.text);
    assert!(out.text.contains("more than one task is in_progress"), "{}", out.text);
    let Some(ToolDisplay::Todos { items }) = out.display else {
        panic!("应返回 Todos 展示信息：{out:?}");
    };
    assert_eq!(items.len(), 3);
    assert_eq!(
        (items[0].content.as_str(), items[0].status, items[0].active_form.is_none()),
        ("第一步", TodoStatus::Completed, true)
    );
    assert_eq!(items[1].active_form.as_deref(), Some("正在做第二步"));

    assert!(todo_tool.execute(json!({}), cx(&app, &session, &ws, Default::default())).await.is_error);
    assert!(
        todo_tool
            .execute(
                json!({"todos": [{"content": "x", "status": "doing"}]}),
                cx(&app, &session, &ws, Default::default())
            )
            .await
            .is_error
    );

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_user_question_空问题与预取消不残留交互() {
    let (_root, app, ws) = boot_env("ask");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let ask = tool(&app, "ask_user_question");

    assert!(ask.execute(json!({"questions": []}), cx(&app, &session, &ws, Default::default())).await.is_error);

    let cancelled_cx = cx(&app, &session, &ws, Default::default());
    cancelled_cx.cancel.cancel();
    let valid = json!({
        "questions": [{
            "question": "继续吗？",
            "options": [{"label": "继续"}, {"label": "停止"}]
        }]
    });
    let result = tokio::time::timeout(Duration::from_secs(2), ask.execute(valid, cancelled_cx)).await;
    let out = result.expect("已取消的提问必须立即返回，不能挂起");
    assert!(out.is_error);
    assert!(app.harness.pending_interactions(&session.id).is_empty(), "取消后不应残留待回答交互");

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_fetch_非_http_scheme_直接拒绝不触网() {
    let (_root, app, ws) = boot_env("fetch");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let fetch = tool(&app, "web_fetch");

    for url in ["file:///tmp/djg-should-never-open", "ftp://127.0.0.1/doc", "javascript:alert(1)", "example.com"] {
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            fetch.execute(json!({"url": url}), cx(&app, &session, &ws, Default::default())),
        )
        .await;
        let out = result.unwrap_or_else(|_| panic!("非 http 地址应立即拒绝：{url}"));
        assert!(out.is_error, "非 http(s) scheme 必须报错：{url}");
    }

    app.harness.shutdown();
}
