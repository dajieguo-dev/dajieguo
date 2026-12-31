//! CLI 参数解析、help/version、冲突与离线错误路径测试（全部隔离在临时 DAJIEGUO_HOME）。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("djg-cli-args-{tag}-{}", djg_core::new_id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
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

fn run_in(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_djg"))
        .env("DAJIEGUO_HOME", home)
        .env_remove("DAJIEGUO_LOGIN_CODE")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap()
}

fn stderr_text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_exit2(out: &Output) {
    assert_eq!(
        out.status.code(),
        Some(2),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        stderr_text(out)
    );
    assert!(out.stdout.is_empty(), "clap 解析失败不应写 stdout");
    let err = stderr_text(out);
    assert!(err.contains("error:") || err.contains("Usage:"), "stderr 应含 error 或 Usage: {err}");
}

#[test]
fn help_与_version_输出及退出码() {
    let dir = TempDir::new("help");
    let bin = env!("CARGO_BIN_EXE_djg");
    for args in [&["--help"][..], &["-h"][..]] {
        let out = Command::new(bin).env("DAJIEGUO_HOME", dir.path().join("home")).args(args).output().unwrap();
        assert!(out.status.success());
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("Usage: djg"));
        for sub in [
            "workspace",
            "plugins",
            "demo",
            "doctor",
            "serve",
            "run",
            "exec",
            "sessions",
            "config",
            "memory",
            "compact",
            "auth",
            "sync",
        ] {
            assert!(text.contains(sub), "顶层 help 缺少子命令 {sub}");
        }
    }
    for args in [
        &["run", "--help"][..],
        &["exec", "--help"],
        &["exec", "run", "--help"],
        &["exec", "review", "--help"],
        &["workspace", "--help"],
        &["workspace", "create", "--help"],
        &["serve", "--help"],
        &["plugins", "--help"],
        &["demo", "--help"],
        &["doctor", "--help"],
        &["sessions", "--help"],
        &["config", "--help"],
        &["memory", "--help"],
        &["compact", "--help"],
        &["auth", "--help"],
        &["auth", "login", "--help"],
        &["sync", "--help"],
        &["sync", "pair", "--help"],
    ] {
        let out = Command::new(bin).env("DAJIEGUO_HOME", dir.path().join("home")).args(args).output().unwrap();
        assert!(out.status.success(), "help 失败: {args:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains("Usage: djg"), "{args:?} help 缺 Usage");
    }
    for flag in ["--version", "-V"] {
        let out = Command::new(bin).env("DAJIEGUO_HOME", dir.path().join("home")).arg(flag).output().unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("djg {}\n", env!("CARGO_PKG_VERSION")));
    }
    assert!(!dir.path().join("home").exists(), "help/version 不应创建数据目录");
}

#[test]
fn clap_未知参数缺参和互斥冲突返回退出码_2() {
    let dir = TempDir::new("conflicts");
    let home = dir.path().join("home");
    let cwd = dir.path();
    for args in [
        &["badcmd"][..],
        &["run"],
        &["run", "hi", "--unknown-flag"],
        &["run", "--tools", "chat", "--no-tools", "hi"],
        &["run", "--workspace", "w1", "--cwd", "/tmp", "hi"],
        &["run", "--workspace", "w1", "--resume", "s1", "hi"],
        &["run", "--no-memory", "--memory-read-only", "hi"],
        &["exec", "review", "--access", "x"],
        &["memory"],
        &["memory", "review", "m1", "--discard", "--workspace"],
        &["compact"],
        &["workspace", "--id", "a", "--cwd", "/tmp", "list"],
        &["workspace", "add"],
        &["workspace", "create", "folder-only"],
        &["workspace", "create", "--name"],
    ] {
        assert_exit2(&run_in(&home, cwd, args));
    }
    assert!(!home.exists(), "clap 层错误不应触发内核初始化或数据目录创建");
}

#[test]
fn preview_profile_合并规则_工具裁剪与错误分支() {
    let dir = TempDir::new("profile");
    let home = dir.path().join("home");
    let run = |args: &[&str]| run_in(&home, dir.path(), args);

    // 默认 profile + 拒绝/确认规则合并
    let out = run(&[
        "run",
        "--preview-profile",
        "--allow-tool",
        "edit",
        "--allow-tool",
        "read",
        "--deny-tool",
        "read",
        "--confirm-tool",
        "edit",
    ]);
    assert!(out.status.success(), "{}", stderr_text(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["profile"]["name"], "default");
    assert_eq!(v["effective_only"], json!(["edit", "read"]));
    assert_eq!(v["effective_deny"], json!(["read"]));
    assert_eq!(v["effective_confirm"], json!(["edit"]));

    // 内置 plan-execute-verify 可直接预览且无需 prompt
    let out = run(&["run", "--profile", "plan-execute-verify", "--preview-profile"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["profile"]["name"], "plan-execute-verify");

    // 自定义 JSON 声明 reviewer 驱动时强制与 reviewer 工具集求交，保留自定义名称
    let custom = dir.path().join("custom-reviewer.json");
    fs::write(
        &custom,
        r#"{"version":1,"name":"custom-rev","driver":"reviewer","allow_tools":["edit","read"],"max_steps":7}"#,
    )
    .unwrap();
    let custom_str = custom.to_str().unwrap();
    let out = run(&["run", "--profile", custom_str, "--preview-profile"]);
    assert!(out.status.success(), "{}", stderr_text(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["profile"]["name"], "custom-rev");
    assert_eq!(v["effective_only"], json!(["read"]));
    assert_eq!(v["profile"]["max_steps"], 7);

    // exec run 子命令同样支持 --preview-profile
    let out = run(&["exec", "run", "--profile", "minimal", "--preview-profile", "--allow-tool", "read"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["effective_only"], json!(["read"]));

    // --no-tools 与 --tools chat 都把 effective_only 清空
    for extra in [&["--no-tools"][..], &["--tools", "chat"]] {
        let mut args = vec!["run", "--preview-profile"];
        args.extend_from_slice(extra);
        let out = run(&args);
        assert!(out.status.success());
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["effective_only"], json!([]));
    }

    // 非法工具名与通配符被拒绝；不存在的 profile 文件报错
    for bad in ["*", "read,edit", " ", ""] {
        let out = run(&["run", "--preview-profile", "--allow-tool", bad]);
        assert_eq!(out.status.code(), Some(1), "bad={bad:?}");
        let err = stderr_text(&out);
        assert!(err.contains("通配符") || err.contains("without wildcards"), "bad={bad:?} stderr={err}");
    }
    let out = run(&["run", "--profile", dir.path().join("missing.json").to_str().unwrap(), "--preview-profile"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_text(&out);
    assert!(err.contains("读取文件失败") || err.contains("Failed to read file"), "stderr={err}");

    let invalid_json = dir.path().join("broken.json");
    fs::write(&invalid_json, "{not valid json").unwrap();
    let out = run(&["run", "--profile", invalid_json.to_str().unwrap(), "--preview-profile"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_text(&out);
    assert!(err.contains("配置文件有错误") || err.contains("config file has an error"), "stderr={err}");
    assert!(!home.exists(), "预览 profile 不应写入数据目录");
}

#[test]
fn exec_review_非仓库_模式互斥_空改动与_json_范围输出() {
    let dir = TempDir::new("review");
    let home = dir.path().join("home");
    let repo = dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    // 非 Git 目录先报非仓库（即使同时传了互斥模式）
    let out = run_in(&home, &repo, &["exec", "review", "--staged", "--base", "main"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_text(&out);
    assert!(err.contains("不是 Git 仓库") || err.contains("not a Git repository"), "stderr={err}");

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&repo)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", stderr_text(&out));
    };
    git(&["init"]);
    git(&["commit", "--allow-empty", "-m", "init"]);

    let out = run_in(&home, &repo, &["exec", "review", "--staged", "--base", "main"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_text(&out);
    assert!(err.contains("每次只能指定一个") || err.contains("Only one of"), "stderr={err}");

    let out = run_in(&home, &repo, &["exec", "review", "--commit", "no-such-rev"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr_text(&out).contains("no-such-rev"));

    // 干净仓库默认模式无改动可审 -> 退出 1
    let out = run_in(&home, &repo, &["exec", "review"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_text(&out);
    assert!(
        err.contains("没有可供审查的改动") || err.contains("No uncommitted working-tree changes to review"),
        "stderr={err}"
    );

    // 新增未跟踪源码 + 敏感文件 + 二进制文件：review_scope 列出范围并跳过敏感/二进制
    fs::write(repo.join("feature.rs"), "fn new_code() {}\n").unwrap();
    fs::write(repo.join(".env"), "TOKEN=super-secret-value\n").unwrap();
    fs::write(repo.join("blob.bin"), [0u8, 159, 146, 150, 0]).unwrap();
    let out = run_in(&home, &repo, &["exec", "review", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(2),
        "stderr={} stdout={}",
        stderr_text(&out),
        String::from_utf8_lossy(&out.stdout)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains("super-secret-value"), "敏感内容不得出现在输出中");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "应输出 review_scope 与 run_finished 两行: {stdout}");
    let scope: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(scope["type"], "review_scope");
    assert_eq!(scope["files"], json!(["feature.rs (untracked)"]));
    let skipped = scope["skipped"].as_array().unwrap();
    assert!(skipped.iter().any(|s| s["file"] == ".env" && s["reason"] == "sensitive file skipped"));
    assert!(skipped.iter().any(|s| s["file"] == "blob.bin" && s["reason"] == "binary file skipped"));
    let finished: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(finished["type"], "run_finished");
    assert_eq!(finished["status"], "failed");
}

#[test]
fn run_提示词模型模式沙箱工具模式与恢复参数的离线错误() {
    let dir = TempDir::new("run-err");
    let home = dir.path().join("home");
    let cwd = dir.path();

    for args in [&["run", "   "][..], &["run", "--resume", "missing-session", "hi"]] {
        let out = run_in(&home, cwd, args);
        assert_eq!(out.status.code(), Some(1), "args={args:?}");
        assert!(stderr_text(&out).lines().any(|line| line.starts_with("Error:")), "stderr={}", stderr_text(&out));
    }

    let out = Command::new(env!("CARGO_BIN_EXE_djg"))
        .env("DAJIEGUO_HOME", &home)
        .current_dir(cwd)
        .args(["run", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));

    for (flag, zh, en) in [
        ("--mode", "未知的权限模式", "Unknown permission mode"),
        ("--sandbox", "未知的沙箱", "Unknown sandbox"),
        ("--tools", "未知的工具模式", "Unknown tool mode"),
        ("--effort", "未知的思考强度", "Unknown reasoning effort"),
        ("--model", "找不到模型", "not found"),
    ] {
        let out = run_in(&home, cwd, &["run", flag, "definitely-bogus", "hi"]);
        assert_eq!(out.status.code(), Some(1), "flag={flag}");
        let err = stderr_text(&out);
        assert!(err.contains(zh) || err.contains(en), "flag={flag} stderr={err}");
    }

    // 从 stdin 读取有效提示词：无模型时退出 2 并输出机器可读 JSON 行
    let mut child = Command::new(env!("CARGO_BIN_EXE_djg"))
        .env("DAJIEGUO_HOME", &home)
        .current_dir(cwd)
        .args(["run", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write;
    child.stdin.take().unwrap().write_all(b"hello from stdin").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["type"], "run_finished");
    assert_eq!(v["status"], "failed");
}

#[test]
fn doctor_config_sessions_memory_compact_plugins_的离线行为() {
    let dir = TempDir::new("misc");
    let home = dir.path().join("home");

    // doctor 不泄漏临时目录路径
    let out = run_in(&home, dir.path(), &["doctor"]);
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(!stdout.contains(dir.path().to_str().unwrap()), "doctor 不得输出本地路径");
    let v: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(v["config_ok"], true);
    assert_eq!(v.as_object().unwrap().len(), 6);

    let out = run_in(&home, dir.path(), &["config"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Provider"));

    let out = run_in(&home, dir.path(), &["sessions"]);
    assert!(out.status.success());
    assert!(!out.stdout.is_empty());

    for args in [&["memory", "list"][..], &["memory", "drafts"]] {
        let out = run_in(&home, dir.path(), args);
        assert!(out.status.success());
        assert!(out.stdout.is_empty(), "空项目不应有记忆输出");
    }
    let out = run_in(&home, dir.path(), &["memory", "disable", "no-such-id"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_text(&out);
    assert!(err.contains("没有找到这条记忆") || err.contains("That note was not found"), "stderr={err}");
    let out = run_in(&home, dir.path(), &["memory", "review", "no-such-id"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_text(&out);
    assert!(
        err.contains("没有找到这条记忆建议") || err.contains("This memory suggestion was not found"),
        "stderr={err}"
    );
    let out = run_in(&home, dir.path(), &["compact", "no-such-session", "--local"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr_text(&out);
    assert!(err.contains("找不到会话") || err.contains("Session"), "stderr={err}");

    // 社区插件本地离线操作：list 输出内置插件数组；未知 id 报错且不触网
    let out = run_in(&home, dir.path(), &["plugins", "list"]);
    assert!(out.status.success(), "{}", stderr_text(&out));
    let items: Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = items.as_array().unwrap();
    assert_eq!(arr.len(), 4);
    assert!(arr.iter().all(|p| p["enabled"] == false && p["installed"].is_null()));
    for args in [
        &["plugins", "enable", "no-such-plugin"][..],
        &["plugins", "disable", "no-such-plugin"],
        &["plugins", "update", "no-such-plugin"],
        &["plugins", "rollback", "no-such-plugin"],
        &["plugins", "remove", "no-such-plugin"],
        &["plugins", "disable", "evidence"],
    ] {
        let out = run_in(&home, dir.path(), args);
        assert_eq!(out.status.code(), Some(1), "args={args:?}");
        assert!(stderr_text(&out).starts_with("Error:"), "args={args:?} stderr={}", stderr_text(&out));
        if args[1] != "update" {
            let err = stderr_text(&out);
            assert!(err.contains("找不到插件") || err.contains("Plugin not found"), "args={args:?} stderr={err}");
        }
    }
}
