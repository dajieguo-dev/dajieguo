//! `djg run --json` 与 `--preview-profile` 的机器字段及中英文一致性快照测试（T02/T03/T23）。

use std::fs;
use std::process::Command;

#[test]
fn preview_profile_outputs_expected_effective_rules() {
    let dir = std::env::temp_dir().join(format!("djg-preview-{}", djg_core::new_id()));
    fs::create_dir_all(&dir).unwrap();
    let custom_path = dir.join("custom.json");
    fs::write(
        &custom_path,
        r#"{
            "version": 1,
            "name": "shipping-t09",
            "allow_tools": ["read", "edit"],
            "max_steps": 5,
            "max_parallel_tools": 2
        }"#,
    )
    .unwrap();

    let preview = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(env!("CARGO_BIN_EXE_djg"))
            .env("DAJIEGUO_HOME", dir.join("unused"))
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    };

    let def = preview(&["run", "--profile", "reviewer", "--preview-profile"]);
    assert_eq!(def["effective_only"], serde_json::json!(["grep", "ls", "read"]));
    assert_eq!(def["profile"]["driver"], "reviewer");

    let narrow = preview(&["run", "--profile", "reviewer", "--allow-tool", "read", "--preview-profile"]);
    assert_eq!(narrow["effective_only"], serde_json::json!(["read"]));

    let empty = preview(&["run", "--profile", "reviewer", "--allow-tool", "edit", "--preview-profile"]);
    assert_eq!(empty["effective_only"], serde_json::json!([]));

    let custom = preview(&["run", "--profile", custom_path.to_str().unwrap(), "--preview-profile"]);
    assert_eq!(custom["profile"]["name"], "shipping-t09");
    assert_eq!(custom["effective_only"], serde_json::json!(["edit", "read"]));
    assert_eq!(custom["profile"]["max_steps"], 5);
    assert_eq!(custom["profile"]["max_parallel_tools"], 2);

    let _ = fs::remove_dir_all(dir);
}

#[test]
fn run_json_failure_machine_fields_are_locale_invariant() {
    let dir = std::env::temp_dir().join(format!("djg-json-locale-{}", djg_core::new_id()));
    fs::create_dir_all(&dir).unwrap();
    let mut snapshots = Vec::new();
    for lang in ["zh_CN.UTF-8", "en_US.UTF-8"] {
        let out = Command::new(env!("CARGO_BIN_EXE_djg"))
            .env("DAJIEGUO_HOME", dir.join(lang))
            .env("LANG", lang)
            .env("LC_ALL", lang)
            .args(["run", "--json", "--cwd", dir.to_str().unwrap(), "hello"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "expected missing-model exit 2 for {lang}");
        let line = String::from_utf8(out.stdout).unwrap();
        let val: serde_json::Value = serde_json::from_str(line.trim()).expect("valid JSON line");
        assert_eq!(val["type"], "run_finished");
        assert_eq!(val["status"], "failed");
        assert!(val["message"].is_string());
        snapshots.push((val["type"].clone(), val["status"].clone()));
    }
    assert_eq!(snapshots[0], snapshots[1]);
    let _ = fs::remove_dir_all(dir);
}
