//! `djg workspace` 补充边界与生命周期测试（独立临时 DAJIEGUO_HOME）。

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("djg-cli-ws-extra-{}", djg_core::new_id()));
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

fn ws_cmd(home: &Path, cwd: &Path, args: &[&str]) -> Output {
    let mut full = vec!["workspace"];
    full.extend_from_slice(args);
    Command::new(env!("CARGO_BIN_EXE_djg")).env("DAJIEGUO_HOME", home).current_dir(cwd).args(&full).output().unwrap()
}

fn ws_ok(home: &Path, cwd: &Path, args: &[&str]) -> Value {
    let out = ws_cmd(home, cwd, args);
    assert!(out.status.success(), "args={args:?} stderr={}", String::from_utf8_lossy(&out.stderr));
    serde_json::from_slice(&out.stdout).unwrap()
}

fn assert_stderr_contains(out: &Output, zh: &str, en: &str) {
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(zh) || stderr.contains(en), "stderr 应包含 {zh:?} 或 {en:?}，实际：{stderr}");
}

#[test]
fn workspace_默认_show_名称裁剪_目录校验与关联移除边界() {
    let dir = TempDir::new();
    let home = dir.path().join("home");
    let app = dir.path().join("app");
    let extra1 = dir.path().join("extra1");
    let extra2 = dir.path().join("extra2");
    let nested = extra1.join("nested");
    for p in [&app, &extra1, &extra2, &nested] {
        fs::create_dir_all(p).unwrap();
    }

    // 默认无子命令即 show；项目工作区 primary 为 canonical 后的 app 目录
    let shown = ws_ok(&home, &app, &[]);
    assert_eq!(shown["independent"], false);
    assert_eq!(shown["primary"], serde_json::to_value(djg_plugins::workbench::canonical(&app)).unwrap());
    assert_eq!(shown["enabled"], false, "项目工作区初始未启用，init/add 后才启用");

    // Init 会 trim 名称并启用工作区，但不会保存时改变 folders
    let inited = ws_ok(&home, &app, &["init", "--name", "  项目甲  "]);
    assert_eq!(inited["name"], "项目甲");
    assert_eq!(inited["enabled"], true);

    // 关联目录：extra1 成功，随后嵌套 extra1/nested 失败，且整批不落盘
    let out = ws_cmd(&home, &app, &["add", "../extra1", "../extra1/nested"]);
    assert_eq!(out.status.code(), Some(1));
    assert_stderr_contains(&out, "相互嵌套", "Duplicate or nested folder");
    assert_eq!(ws_ok(&home, &app, &["show"])["folders"], serde_json::json!([]));

    // 不存在目录与非目录文件均拒绝关联
    fs::write(dir.path().join("plain.txt"), "x").unwrap();
    for bad in ["../missing-dir", "../plain.txt"] {
        let out = ws_cmd(&home, &app, &["add", bad]);
        assert_eq!(out.status.code(), Some(1), "bad={bad}");
        assert_stderr_contains(&out, "无法关联目录", "Cannot link folder");
    }

    // 成功关联两个目录，available 均为 true；remove 未关联目录报错且不部分生效
    let added = ws_ok(&home, &app, &["add", "../extra2", "../extra1"]);
    assert_eq!(added["folders"].as_array().unwrap().len(), 2);
    assert!(added["folders"].as_array().unwrap().iter().all(|f| f["available"] == true));

    let out = ws_cmd(&home, &app, &["remove", "../extra1", "../not-linked"]);
    assert_eq!(out.status.code(), Some(1));
    assert_stderr_contains(&out, "未关联此目录", "Folder is not linked");
    assert_eq!(ws_ok(&home, &app, &["show"])["folders"].as_array().unwrap().len(), 2);

    // 磁盘上被删掉的目录再 remove 也能移除；磁盘目录本身保留
    fs::remove_dir_all(&extra2).unwrap();
    let removed = ws_ok(&home, &app, &["remove", "../extra2"]);
    assert_eq!(removed["folders"].as_array().unwrap().len(), 1);
    assert!(extra1.exists(), "remove 不得删除磁盘上的目录");

    // --cwd 指向不存在的路径
    let out = ws_cmd(&home, dir.path(), &["--cwd", dir.path().join("no-such-cwd").to_str().unwrap(), "show"]);
    assert_eq!(out.status.code(), Some(1));
    assert_stderr_contains(&out, "不是文件夹", "isn't a folder");

    // 全局默认目录拒绝按项目工作区打开
    let global_default = home.join("workspace");
    fs::create_dir_all(&global_default).unwrap();
    let out = ws_cmd(&home, dir.path(), &["--cwd", global_default.to_str().unwrap(), "show"]);
    assert_eq!(out.status.code(), Some(1));
    assert_stderr_contains(&out, "全局任务不支持关联目录", "Global tasks cannot link folders");
}

#[test]
fn workspace_独立工作区_删除校验_记忆清理与项目工作区禁删() {
    let dir = TempDir::new();
    let home = dir.path().join("home");
    let shared = dir.path().join("shared");
    fs::create_dir_all(&shared).unwrap();

    // 创建失败时（含非法目录）不产生半成品记录
    let out = ws_cmd(&home, dir.path(), &["create", "--name", "Bad", "shared", "missing-folder"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(ws_ok(&home, dir.path(), &["list"]), serde_json::json!([]));

    let created = ws_ok(&home, dir.path(), &["create", "--name", "设计组", "shared"]);
    let id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["independent"], true);
    assert_eq!(created["folders"].as_array().unwrap().len(), 1);
    let memory_file = created["memory_file"].as_str().unwrap().to_string();
    fs::write(&memory_file, "独立工作区记忆").unwrap();

    // list 摘要字段齐全
    let list = ws_ok(&home, dir.path(), &["list"]);
    let entry = &list.as_array().unwrap()[0];
    assert_eq!(entry["id"], id);
    assert_eq!(entry["folder_count"], 1);
    assert!(entry.get("folders").is_none(), "list 只返回摘要字段");

    // 项目工作区不允许 delete；通过非独立工作区验证报错
    let proj_dir = dir.path().join("proj");
    fs::create_dir_all(&proj_dir).unwrap();
    let proj = ws_ok(&home, &proj_dir, &["init", "--name", "普通项目"]);
    assert_eq!(proj["independent"], false);
    let proj_id = proj["id"].as_str().unwrap();
    let out = ws_cmd(&home, dir.path(), &["--id", proj_id, "delete"]);
    assert_eq!(out.status.code(), Some(1));
    assert_stderr_contains(&out, "项目工作区不支持删除", "Project workspaces cannot be deleted");

    // delete 缺 --id 报错；未知 --id 报错
    let out = ws_cmd(&home, dir.path(), &["delete"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--id"));
    let out = ws_cmd(&home, dir.path(), &["--id", "nonexistent-ws-id", "show"]);
    assert_eq!(out.status.code(), Some(1));
    assert_stderr_contains(&out, "找不到这个工作区", "Workspace not found");

    // 正确删除独立工作区：返回 deleted:true，记忆文件被清理，关联目录保留
    let deleted = ws_ok(&home, dir.path(), &["--id", &id, "delete"]);
    assert_eq!(deleted, serde_json::json!({"id": id, "deleted": true}));
    assert!(!Path::new(&memory_file).exists(), "记忆文件应随独立工作区删除");
    assert!(shared.is_dir(), "关联目录必须保留在磁盘上");
    let remaining = ws_ok(&home, dir.path(), &["list"]).as_array().unwrap().len();
    assert_eq!(remaining, 1, "普通项目工作区应仍在列表中");

    // 删除后再次按 id 查询报错
    let out = ws_cmd(&home, dir.path(), &["--id", &id, "show"]);
    assert_eq!(out.status.code(), Some(1));
}
