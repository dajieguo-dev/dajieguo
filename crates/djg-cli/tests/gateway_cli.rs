//! `djg gateway` 命令行子命令测试（全程使用独立临时 `DAJIEGUO_HOME`）。

use std::process::Command;

use serde_json::Value;

fn djg(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_djg")).env("DAJIEGUO_HOME", home).args(args).output().expect("run djg")
}

#[test]
fn gateway_status_models_and_key_lifecycle() {
    let home = std::env::temp_dir().join(format!("djg-cli-gw-{}", djg_core::new_id()));
    std::fs::create_dir_all(&home).unwrap();

    // status --json
    let out = djg(&home, &["gateway", "status", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["enabled"], false);
    assert_eq!(st["port"], 3426);
    assert_eq!(st["keys_total"], 0);
    let protos = st["protocols"].as_object().expect("protocols object");
    for name in ["openai_chat", "openai_responses", "anthropic", "gemini", "ollama"] {
        assert_eq!(protos[name]["enabled"], true, "missing protocol {name}");
        assert_eq!(protos[name]["effective_port"], 3426);
    }
    let listeners = st["listeners"].as_array().expect("listeners array");
    assert_eq!(listeners.len(), 1);
    assert_eq!(listeners[0]["is_main"], true);
    assert_eq!(listeners[0]["protocols"].as_array().unwrap().len(), 5);

    // models --json
    let out = djg(&home, &["gateway", "models", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let models: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(models["object"], "list");

    // key add --json
    let out =
        djg(&home, &["gateway", "key", "add", "TestClient", "--model", "oa/*", "--alias", "fast=oa/m1", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let created: Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = created["entry"]["id"].as_str().unwrap().to_string();
    let secret = created["secret"].as_str().unwrap().to_string();
    assert!(secret.starts_with("sk-djg-"));
    assert_eq!(created["entry"]["allowed_models"][0], "oa/*");
    assert_eq!(created["entry"]["aliases"]["fast"], "oa/m1");

    // key list --json (must NOT contain plaintext secret)
    let out = djg(&home, &["gateway", "key", "list", "--json"]);
    assert!(out.status.success());
    let list_text = String::from_utf8(out.stdout).unwrap();
    assert!(!list_text.contains(&secret), "list must never leak secret");
    let list: Value = serde_json::from_str(&list_text).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["enabled"], true);

    // key disable / enable / revoke
    assert!(djg(&home, &["gateway", "key", "disable", &id]).status.success());
    let list: Value = serde_json::from_slice(&djg(&home, &["gateway", "key", "list", "--json"]).stdout).unwrap();
    assert_eq!(list[0]["enabled"], false);

    assert!(djg(&home, &["gateway", "key", "enable", &id]).status.success());
    let list: Value = serde_json::from_slice(&djg(&home, &["gateway", "key", "list", "--json"]).stdout).unwrap();
    assert_eq!(list[0]["enabled"], true);

    assert!(djg(&home, &["gateway", "key", "revoke", &id]).status.success());
    let list: Value = serde_json::from_slice(&djg(&home, &["gateway", "key", "list", "--json"]).stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 0);

    // key add --expires-days
    let out = djg(&home, &["gateway", "key", "add", "TempClient", "--expires-days", "7", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let temp_key: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(temp_key["entry"]["expires_at_ms"].as_i64().is_some(), "expected expires_at_ms");

    // audit stats / summary / list / compact --json
    let out = djg(&home, &["gateway", "audit", "stats", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let astats: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(astats["policy"]["keep_rollups_forever"], true);
    assert!(astats["stats"]["detail_entries"].as_u64().unwrap() >= 1);

    let out = djg(&home, &["gateway", "audit", "summary", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let asum: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(asum["totals"].is_object());

    let out = djg(&home, &["gateway", "audit", "list", "--limit", "10", "--kind", "key_lifecycle", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let alist: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(!alist.as_array().unwrap().is_empty(), "expected key_lifecycle audit entries");

    let out = djg(&home, &["gateway", "audit", "compact", "--all", "--json"]);
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let crep: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(crep["kept_detail_events"], 0);
    assert!(crep["dropped_noise"].as_u64().unwrap() >= 1);

    let _ = std::fs::remove_dir_all(&home);
}
