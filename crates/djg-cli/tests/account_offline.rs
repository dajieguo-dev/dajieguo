//! `djg auth` / `djg sync` 离线分支与参数校验测试。
//! 全部使用全新临时 `DAJIEGUO_HOME`（无本地登录凭据），被测路径在触网前即返回，绝不访问真实账号。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("djg-cli-acct-{}", djg_core::new_id()));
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

fn base_cmd(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_djg"));
    cmd.env("DAJIEGUO_HOME", home)
        .env_remove("DAJIEGUO_LOGIN_CODE")
        .env_remove("DAJIEGUO_SYNC_PASSPHRASE")
        .env_remove("DAJIEGUO_ACCOUNT_URL")
        .stdin(Stdio::null());
    cmd
}

fn run_acct(home: &Path, args: &[&str]) -> Output {
    base_cmd(home).args(args).output().unwrap()
}

fn run_acct_stdin(home: &Path, args: &[&str], stdin_text: &str) -> Output {
    let mut child =
        base_cmd(home).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin_text.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn stderr_text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn 未登录状态查询_退出登录_与_sync_now_本地拒绝() {
    let dir = TempDir::new();
    let home = dir.path().join("home");

    let out = run_acct(&home, &["auth", "status"]);
    assert!(out.status.success(), "auth status: {}", stderr_text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("当前未登录账号")
            || String::from_utf8_lossy(&out.stdout).contains("Not signed in")
    );

    let out = run_acct(&home, &["sync", "status", "--json"]);
    assert!(out.status.success(), "sync status --json: {}", stderr_text(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["logged_in"], false);
    assert_eq!(v["state"], "signed_out");
    assert_eq!(v["paired"], false);
    assert_eq!(v["e2ee_unlocked"], false);
    assert!(v["account_id"].is_null());
    assert_eq!(v["last_error"], Value::Null);
    assert!(v["server"].as_str().unwrap().starts_with("https://"));

    let out = run_acct(&home, &["sync", "status"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("signed_out"));

    // 未登录手动同步：在 has_local_session 检查处直接失败，不发任何网络请求
    let out = run_acct(&home, &["sync", "now"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        (stderr_text(&out).contains("尚未登录账号") || stderr_text(&out).contains("Not signed in")),
        "stderr={}",
        stderr_text(&out)
    );

    // 失败后 last_error 落盘，但 run_state 在未登录时仍为 signed_out
    let out = run_acct(&home, &["sync", "status", "--json"]);
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["state"], "signed_out");
    assert!(v["last_error"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(fs::metadata(home.join("sync/state.json")).unwrap().len() > 0);

    // 未登录 logout 无 refresh token，纯本地清理并返回 0
    let out = run_acct(&home, &["auth", "logout"]);
    assert!(out.status.success(), "auth logout: {}", stderr_text(&out));
    let out = run_acct(&home, &["auth", "status"]);
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("当前未登录账号")
            || String::from_utf8_lossy(&out.stdout).contains("Not signed in")
    );
}

#[test]
fn sync_pair_模式大小写敏感与离线分支() {
    let dir = TempDir::new();
    let home = dir.path().join("home");

    // 默认 merge-local 与三种合法模式都通过本地模式解析，随后因未登录本地失败
    let out = run_acct(&home, &["sync", "pair"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        (stderr_text(&out).contains("尚未登录账号") || stderr_text(&out).contains("Not signed in")),
        "默认模式应合法: {}",
        stderr_text(&out)
    );

    for mode in ["merge-local", "merge-cloud", "push-local"] {
        let out = run_acct(&home, &["sync", "pair", "--mode", mode]);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            (stderr_text(&out).contains("尚未登录账号") || stderr_text(&out).contains("Not signed in")),
            "mode={mode}: {}",
            stderr_text(&out)
        );
    }

    for mode in ["bogus", "MERGE-LOCAL", "Merge-Cloud", " push-local", "push-local "] {
        let out = run_acct(&home, &["sync", "pair", "--mode", mode]);
        assert_eq!(out.status.code(), Some(1));
        assert!(
            (stderr_text(&out).contains("未知配对模式") || stderr_text(&out).contains("Unknown pair mode")),
            "mode={mode}: {}",
            stderr_text(&out)
        );
        assert!(stderr_text(&out).contains(mode));
    }
}

#[test]
fn sync_secrets_口令来源优先级_空口令拒绝与_disable_本地成功() {
    let dir = TempDir::new();
    let home = dir.path().join("home");

    // 空 stdin（EOF）：提示需提供口令
    let out = run_acct(&home, &["sync", "secrets"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr_text(&out).contains("--passphrase"), "stderr={}", stderr_text(&out));

    // stdin 只有 CRLF 换行 -> 去除换行后为空 -> 拒绝
    let out = run_acct_stdin(&home, &["sync", "secrets"], "\r\n");
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr_text(&out).contains("--passphrase"));

    // stdin 提供口令 -> 通过非空校验进入 enable_secret_sync -> 未登录本地失败（不触网）
    let out = run_acct_stdin(&home, &["sync", "secrets"], "stdin-pass-123\n");
    assert_eq!(out.status.code(), Some(1));
    assert!(
        (stderr_text(&out).contains("尚未登录账号") || stderr_text(&out).contains("Not signed in")),
        "stdin 口令应被接受: {}",
        stderr_text(&out)
    );

    // --passphrase 参数与环境变量两条分支（均因未登录在 access_token_inner 本地失败）
    let out = run_acct(&home, &["sync", "secrets", "--passphrase", "cli-pass-123"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr_text(&out).contains("尚未登录账号") || stderr_text(&out).contains("Not signed in"));

    let out =
        base_cmd(&home).env("DAJIEGUO_SYNC_PASSPHRASE", "env-pass-123").args(["sync", "secrets"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        (stderr_text(&out).contains("尚未登录账号") || stderr_text(&out).contains("Not signed in")),
        "env 口令应被接受: {}",
        stderr_text(&out)
    );

    // --disable 纯本地关闭密钥同步，立即返回 0 且不修改登录状态
    let out = run_acct(&home, &["sync", "secrets", "--disable", "--passphrase", "ignored-pass"]);
    assert!(out.status.success(), "disable: {}", stderr_text(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("已关闭端到端密钥同步")
            || String::from_utf8_lossy(&out.stdout).contains("End-to-end key sync disabled")
    );
    let state: Value = serde_json::from_str(&fs::read_to_string(home.join("sync/state.json")).unwrap()).unwrap();
    assert_eq!(state["categories"]["secrets"], json!(false));
    assert_eq!(state["paired"], json!(false));
}

#[test]
fn auth_sync_参数层错误由_clap_拦截且退出码为_2() {
    let dir = TempDir::new();
    let home = dir.path().join("home");
    for args in [
        &["auth"][..],
        &["sync"],
        &["auth", "unknown"],
        &["auth", "login", "--code"],
        &["auth", "login", "positional-code"],
        &["auth", "status", "--json"],
        &["sync", "pair", "--mode"],
        &["sync", "pair", "extra-positional"],
        &["sync", "secrets", "--passphrase"],
        &["sync", "now", "--extra"],
    ] {
        let out = run_acct(&home, args);
        assert_eq!(out.status.code(), Some(2), "args={args:?} stderr={}", stderr_text(&out));
        assert!(out.stdout.is_empty());
        let err = stderr_text(&out);
        assert!(err.contains("error:") || err.contains("Usage:"), "args={args:?} stderr={err}");
    }
    assert!(!home.exists(), "参数错误不应初始化数据目录");
}
