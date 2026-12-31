use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use djg_core::tool::FileObserver;
use djg_core::{ExclusionKind, Session, Tool, ToolContext, ToolDisplay};
use djg_plugins::{App, AppPaths};
use serde_json::json;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("djg-fs-extra-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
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
async fn read_窗口参数边界与二进制目录图片扩展拒绝() {
    let (_root, app, ws) = boot_env("read");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let read = tool(&app, "read");

    write(&ws.join("lines.txt"), "l1\nl2\nl3\nl4\n");
    let out =
        read.execute(json!({"path": "lines.txt", "offset": 0, "limit": 0}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        matches!(out.display, Some(ToolDisplay::FileRead { from_line: 1, to_line: 1, total_lines: 4, .. })),
        "{:?}",
        out.display
    );

    let out = read
        .execute(json!({"path": "lines.txt", "offset": "3", "limit": 2.0}), cx(&app, &session, &ws, obs.clone()))
        .await;
    assert!(!out.is_error, "{}", out.text);
    assert!(
        matches!(out.display, Some(ToolDisplay::FileRead { from_line: 3, to_line: 4, total_lines: 4, .. })),
        "{:?}",
        out.display
    );
    assert!(out.text.contains("l3") && out.text.contains("l4"));

    let negative_string =
        read.execute(json!({"path": "lines.txt", "offset": "-5"}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(!negative_string.is_error);
    assert!(matches!(
        negative_string.display,
        Some(ToolDisplay::FileRead { from_line: 1, to_line: 4, total_lines: 4, .. })
    ));

    let oob = read.execute(json!({"path": "lines.txt", "offset": 5}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(oob.is_error);

    write(&ws.join("empty.txt"), "");
    let empty = read.execute(json!({"path": "empty.txt"}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(
        !empty.is_error
            && matches!(empty.display, Some(ToolDisplay::FileRead { from_line: 0, to_line: 0, total_lines: 0, .. }))
    );
    let empty_oob = read.execute(json!({"path": "empty.txt", "offset": 2}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(empty_oob.is_error);

    fs::write(ws.join("bin.dat"), [b'a', 0, b'b']).unwrap();
    assert!(read.execute(json!({"path": "bin.dat"}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    write(&ws.join("fake.bmp"), "plain text in bmp extension");
    assert!(read.execute(json!({"path": "fake.bmp"}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    assert!(read.execute(json!({"path": "."}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    assert!(read.execute(json!({"path": "missing.txt"}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    assert!(read.execute(json!({}), cx(&app, &session, &ws, obs)).await.is_error);

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_edit_读前校验外部修改检测与_crlf_replace_all() {
    let (_root, app, ws) = boot_env("edit");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let read = tool(&app, "read");
    let write_tool = tool(&app, "write");
    let edit = tool(&app, "edit");

    write(&ws.join("plain.txt"), "first\nsecond\n");
    let unread_write = write_tool
        .execute(json!({"path": "plain.txt", "content": "overwrite"}), cx(&app, &session, &ws, obs.clone()))
        .await;
    assert!(unread_write.is_error);
    let unread_edit = edit
        .execute(
            json!({"path": "plain.txt", "old_string": "first", "new_string": "new"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(unread_edit.is_error);
    assert_eq!(fs::read_to_string(ws.join("plain.txt")).unwrap(), "first\nsecond\n");

    assert!(!read.execute(json!({"path": "plain.txt"}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    write(&ws.join("plain.txt"), "changed outside\nsecond\n");
    let stale_edit = edit
        .execute(
            json!({"path": "plain.txt", "old_string": "changed", "new_string": "ok"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(stale_edit.is_error);
    let stale_write =
        write_tool.execute(json!({"path": "plain.txt", "content": "ok\n"}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(stale_write.is_error);
    assert_eq!(fs::read_to_string(ws.join("plain.txt")).unwrap(), "changed outside\nsecond\n");

    assert!(!read.execute(json!({"path": "plain.txt"}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    let edited = edit
        .execute(
            json!({"path": "plain.txt", "old_string": "changed outside", "new_string": "after"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!edited.is_error, "{}", edited.text);
    assert_eq!(fs::read_to_string(ws.join("plain.txt")).unwrap(), "after\nsecond\n");

    let overwrite_after_edit = write_tool
        .execute(json!({"path": "plain.txt", "content": "final\n"}), cx(&app, &session, &ws, obs.clone()))
        .await;
    assert!(!overwrite_after_edit.is_error, "{}", overwrite_after_edit.text);
    assert_eq!(fs::read_to_string(ws.join("plain.txt")).unwrap(), "final\n");

    let created = write_tool
        .execute(json!({"path": "nested/deep/new.txt", "content": "fresh"}), cx(&app, &session, &ws, obs.clone()))
        .await;
    assert!(!created.is_error, "{}", created.text);
    assert!(matches!(
        created.display,
        Some(ToolDisplay::Diff { checkpoint: Some(_), unprotected: None, added: 1, removed: 0, .. })
    ));

    let crlf_path = ws.join("crlf.txt");
    fs::write(&crlf_path, "a\r\nb\r\nb\r\n").unwrap();
    assert!(!read.execute(json!({"path": "crlf.txt"}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    let ambiguous = edit
        .execute(
            json!({"path": "crlf.txt", "old_string": "b", "new_string": "c"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(ambiguous.is_error);
    assert_eq!(fs::read(&crlf_path).unwrap(), b"a\r\nb\r\nb\r\n");

    let cross_line = edit
        .execute(
            json!({"path": "crlf.txt", "old_string": "a\nb", "new_string": "A\nB\nb"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!cross_line.is_error, "{}", cross_line.text);
    assert_eq!(fs::read(&crlf_path).unwrap(), b"A\r\nB\r\nb\r\nb\r\n");

    let replace_all = edit
        .execute(
            json!({"path": "crlf.txt", "old_string": "b", "new_string": "c", "replace_all": "true"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!replace_all.is_error, "{}", replace_all.text);
    assert_eq!(fs::read(&crlf_path).unwrap(), b"A\r\nB\r\nc\r\nc\r\n");

    for bad in [
        json!({"path": "crlf.txt", "old_string": "", "new_string": "x"}),
        json!({"path": "crlf.txt", "old_string": "c", "new_string": "c"}),
        json!({"path": "crlf.txt", "old_string": "not present line", "new_string": "x"}),
    ] {
        assert!(edit.execute(bad, cx(&app, &session, &ws, obs.clone())).await.is_error);
    }
    assert_eq!(fs::read(&crlf_path).unwrap(), b"A\r\nB\r\nc\r\nc\r\n");
    assert!(
        edit.execute(json!({"path": "absent.txt", "old_string": "a", "new_string": "b"}), cx(&app, &session, &ws, obs))
            .await
            .is_error
    );

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_output_按字符分页软链接拒绝与上下文规则限制() {
    let (_root, app, ws) = boot_env("read-output");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let read_output = tool(&app, "read_output");

    let id = djg_core::new_id();
    write(&session.artifact_dir().join(format!("{id}.txt")), "a🌿bécdéf");
    let page1 = read_output
        .execute(json!({"output_id": id, "offset": 1, "limit": 3}), cx(&app, &session, &ws, obs.clone()))
        .await;
    assert!(!page1.is_error, "{}", page1.text);
    assert!(page1.text.starts_with("🌿bé"), "{}", page1.text);
    assert!(page1.text.contains("offset=4"), "{}", page1.text);

    let page2 = read_output
        .execute(json!({"output_id": id, "offset": 4, "limit": 100}), cx(&app, &session, &ws, obs.clone()))
        .await;
    assert_eq!(page2.text, "cdéf", "{page2:?}");
    assert!(
        read_output.execute(json!({"output_id": "../escape"}), cx(&app, &session, &ws, obs.clone())).await.is_error
    );
    assert!(
        read_output.execute(json!({"output_id": "g".repeat(32)}), cx(&app, &session, &ws, obs.clone())).await.is_error
    );
    assert!(
        read_output
            .execute(json!({"output_id": djg_core::new_id()}), cx(&app, &session, &ws, obs.clone()))
            .await
            .is_error
    );

    #[cfg(unix)]
    {
        let linked_id = djg_core::new_id();
        std::os::unix::fs::symlink(
            session.artifact_dir().join(format!("{id}.txt")),
            session.artifact_dir().join(format!("{linked_id}.txt")),
        )
        .unwrap();
        assert!(
            read_output.execute(json!({"output_id": linked_id}), cx(&app, &session, &ws, obs.clone())).await.is_error
        );
    }

    assert!(app.harness.can_read_output(&session, &id).unwrap());
    write(&ws.join("secret.txt"), "secret\n");
    let project_id = app.workbench.project_for(&ws).unwrap();
    let roots: Vec<PathBuf> = app.harness.context_rules(&ws).unwrap().roots().to_vec();
    app.workbench.add_context_exclusion(&project_id, &roots, ExclusionKind::Path, "secret.txt").unwrap();
    assert!(!app.harness.can_read_output(&session, &id).unwrap());
    let blocked = read_output.execute(json!({"output_id": id}), cx(&app, &session, &ws, obs)).await;
    assert!(blocked.is_error, "存在路径排除规则时缺少来源记录的工具输出不应放行");

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ls_glob_grep_忽略规则深度上限二进制与超大文件过滤() {
    let (_root, app, ws) = boot_env("search");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());

    write(&ws.join(".git/hidden_repo_file.rs"), "fn RepoNeedle() {}");
    write(&ws.join("node_modules/pkg/mod.rs"), "fn NodeNeedle() {}");
    write(&ws.join(".DS_Store"), "meta");
    write(&ws.join(".hidden"), "hidden");
    write(&ws.join(".gitignore"), "ignored.txt\n");
    write(&ws.join("ignored.txt"), "AlphaNeedle ignored");
    write(&ws.join("src/a.rs"), "fn AlphaNeedle() {}\n");
    write(&ws.join("count.txt"), "x\nX\nx\n");
    write(&ws.join("a/b/c/depth4_marker.txt"), "d4");
    write(&ws.join("a/b/c/d/depth5_marker.txt"), "d5");
    write(&ws.join("bin.dat"), "BinNeedle\0tail");

    let big = ws.join("big.txt");
    let mut big_bytes = b"HugeNeedle\n".to_vec();
    big_bytes.extend(std::iter::repeat_n(b'x', 5 * 1024 * 1024));
    fs::write(&big, big_bytes).unwrap();

    let ls = tool(&app, "ls");
    let listed = ls.execute(json!({"depth": 10}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(!listed.is_error, "{}", listed.text);
    assert!(listed.text.contains("depth4_marker.txt"), "{}", listed.text);
    assert!(!listed.text.contains("depth5_marker.txt"), "{}", listed.text);
    assert!(listed.text.contains(".hidden"));
    let listed_text = listed.text.replace('\\', "/");
    assert!(!listed_text.contains(".git/") && !listed_text.contains("node_modules/"), "{}", listed.text);
    assert!(ls.execute(json!({"path": "src/a.rs"}), cx(&app, &session, &ws, obs.clone())).await.text.contains("a.rs"));
    assert!(ls.execute(json!({"path": "no_such_dir"}), cx(&app, &session, &ws, obs.clone())).await.is_error);

    let glob = tool(&app, "glob");
    let rs = glob.execute(json!({"pattern": "**/*.rs"}), cx(&app, &session, &ws, obs.clone())).await;
    let rs_text = rs.text.replace('\\', "/");
    assert!(!rs.is_error && rs_text.contains("src/a.rs"), "{}", rs.text);
    assert!(!rs_text.contains(".git/") && !rs_text.contains("node_modules/"), "{}", rs.text);
    assert!(!listed.text.contains("ignored.txt"), "ls 无 glob 覆盖时应遵守 .gitignore：{}", listed.text);
    assert!(glob.execute(json!({"pattern": "["}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    assert!(
        glob.execute(json!({"pattern": "*", "path": "missing_root"}), cx(&app, &session, &ws, obs.clone()))
            .await
            .is_error
    );

    let grep = tool(&app, "grep");
    let content = grep
        .execute(
            json!({"pattern": "alpha", "case_insensitive": true, "glob": "*.rs", "output_mode": "content"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!content.is_error && content.text.contains("AlphaNeedle"), "{}", content.text);
    assert!(!content.text.contains("ignored.txt"), "glob 只匹配 .rs 时不应命中 ignored.txt：{}", content.text);
    let base_grep = grep.execute(json!({"pattern": "AlphaNeedle"}), cx(&app, &session, &ws, obs.clone())).await;
    let base_grep_text = base_grep.text.replace('\\', "/");
    assert!(
        base_grep_text.contains("src/a.rs") && !base_grep_text.contains("ignored.txt"),
        "无 glob 覆盖时 grep 应遵守 .gitignore：{}",
        base_grep.text
    );

    let count = grep
        .execute(
            json!({"pattern": "x", "path": "count.txt", "output_mode": "count"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(
        matches!(count.display, Some(ToolDisplay::Matches { ref lines, .. }) if lines == &vec!["count.txt:2".to_string()]),
        "{:?}",
        count.display
    );

    for skipped_pattern in ["HugeNeedle", "BinNeedle"] {
        let none = grep.execute(json!({"pattern": skipped_pattern}), cx(&app, &session, &ws, obs.clone())).await;
        assert!(!none.is_error, "{}", none.text);
        assert!(
            matches!(none.display, Some(ToolDisplay::Matches { ref lines, .. }) if lines.is_empty()),
            "超大/二进制文件应跳过：{none:?}"
        );
    }
    assert!(grep.execute(json!({"pattern": "("}), cx(&app, &session, &ws, obs)).await.is_error);

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[cfg(unix)]
async fn batch_read_符号链接别名不能读取受保护凭据文件() {
    let (root, app, ws) = boot_env("batch-symlink-protected");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let cred = root.0.join("data").join("credentials.json");
    write(&cred, "{\"token\":\"SUPER_FAKE_CREDENTIAL_12345\"}");
    std::os::unix::fs::symlink(&cred, ws.join("alias.txt")).unwrap();
    let out =
        tool(&app, "batch_read").execute(json!({"files": [{"path": "alias.txt"}]}), cx(&app, &session, &ws, obs)).await;
    assert!(!out.text.contains("SUPER_FAKE_CREDENTIAL_12345"), "符号链接别名不得泄露受保护文件内容：{}", out.text);
}
