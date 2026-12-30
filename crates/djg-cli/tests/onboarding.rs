//! 只在子进程里指定隔离目录，避免修改并发测试的环境变量。
use std::fs;
use std::process::Command;

#[test]
fn 离线演示不启动正式内核并同步清理() {
    let root = std::env::temp_dir().join(format!("djg-cli-demo-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    for args in [&["demo"][..], &["demo", "--auto"]] {
        let result = Command::new(env!("CARGO_BIN_EXE_djg"))
            .env("DAJIEGUO_HOME", root.join("unused"))
            .env("TMPDIR", &root)
            .env("TMP", &root)
            .env("TEMP", &root)
            .current_dir(&root)
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{:?}", result);
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(text.contains("1/3") && text.contains("2/3") && text.contains("3/3"));
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    }
    fs::remove_dir(root).unwrap();
}

#[test]
fn 诊断只返回公开字段() {
    let root = std::env::temp_dir().join(format!("djg-cli-doctor-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    fs::write(root.join("config.toml"), "invalid_private_marker = [").unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_djg")).env("DAJIEGUO_HOME", &root).arg("doctor").output().unwrap();
    fs::remove_dir_all(root).unwrap();
    assert!(result.status.success());
    let report: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["config_ok"], false);
    assert_eq!(report["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(report["arch"], std::env::consts::ARCH);
    assert_eq!(report["os"], std::env::consts::OS);
    for key in ["config_ok", "config_migrated", "sandbox_available"] {
        assert!(report[key].is_boolean());
    }
    assert_eq!(report.as_object().unwrap().len(), 6);
}

#[test]
fn 发现插件和拒绝错误规则不启动真实应用() {
    let root = std::env::temp_dir().join(format!("djg-discovery-{}", std::process::id()));
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_djg")).env("DAJIEGUO_HOME", &root).args(args).output().unwrap()
    };
    let list = run(&["plugins"]);
    assert!(list.status.success());
    let names = String::from_utf8(list.stdout).unwrap();
    assert_eq!(names.lines().collect::<Vec<_>>(), djg_plugins::default_plugins().order().unwrap());
    for args in [
        vec!["run", "unused", "--allow-tool", "*"],
        vec!["exec", "run", "unused", "--confirm-tool", "read,edit"],
        vec!["exec", "review", "--deny-tool", " "],
    ] {
        assert!(!run(&args).status.success());
    }
    assert!(!root.exists());
}

#[test]
fn 工作区命令支持批量关联与停用_不输出记忆正文() {
    let base = std::env::temp_dir().join(djg_core::new_id());
    for name in ["app", "api", "docs"] {
        fs::create_dir_all(base.join(name)).unwrap();
    }
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_djg"))
            .env("DAJIEGUO_HOME", base.join("state"))
            .current_dir(base.join("app"))
            .arg("workspace")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", String::from_utf8_lossy(&out.stderr));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("memo-body"));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    assert_eq!(run(&["init", "--name", "shop"])["name"], "shop");
    let added = run(&["add", "../api", "../docs"]);
    assert_eq!(added["folders"].as_array().unwrap().len(), 2);
    let file = added["memory_file"].as_str().unwrap();
    assert!(std::path::Path::new(file).is_file());
    fs::write(file, "memo-body").unwrap();
    assert_eq!(run(&["remove", "../api"])["folders"].as_array().unwrap().len(), 1);
    assert_eq!(run(&["disable"])["enabled"], false);
    assert_eq!(run(&["init"])["enabled"], true);
    assert_eq!(fs::read_to_string(file).unwrap(), "memo-body");
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn 命令行独立工作区不依赖当前项目() {
    let base = std::env::temp_dir().join(djg_core::new_id());
    let member = base.join("shared");
    fs::create_dir_all(&member).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_djg"))
            .env("DAJIEGUO_HOME", base.join("state"))
            .current_dir(&base)
            .arg("workspace")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    let first = run(&["create", "--name", "Design"]);
    let second = run(&["create", "--name", "Engineering", "shared"]);
    let id = first["id"].as_str().unwrap();
    assert_eq!(first["independent"], true);
    assert!(first["primary"].is_null());
    assert_eq!(first["folders"].as_array().unwrap().len(), 0);
    assert_ne!(first["memory_file"], second["memory_file"]);
    assert_eq!(run(&["add", "--id", id, "shared"])["folders"], second["folders"]);
    assert_eq!(run(&["list"]).as_array().unwrap().len(), 2);
    assert_eq!(run(&["disable", "--id", id])["enabled"], false);
    assert_eq!(run(&["init", "--id", id, "--name", "Architecture"])["name"], "Architecture");
    assert_eq!(run(&["show", "--id", id])["memory_file"], first["memory_file"]);
    fs::remove_dir_all(base).unwrap();
}
