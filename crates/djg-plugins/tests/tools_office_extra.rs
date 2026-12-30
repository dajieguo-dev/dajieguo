use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use djg_core::schedule::{Schedule, Task};
use djg_core::tool::{FileObserver, resolve_path};
use djg_core::{Session, Tool, ToolContext};
use djg_plugins::config::AppMode;
use djg_plugins::{App, AppPaths};
use serde_json::json;

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("djg-office-extra-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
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
    let ws = root.0.join("办公目录");
    fs::create_dir_all(&ws).unwrap();
    let app = djg_plugins::boot_at(AppPaths::at(root.0.join("data")), tokio::runtime::Handle::current());
    app.config
        .update(|c| {
            c.ui.app_mode = Some(AppMode::Work);
            c.workspace.default_dir = Some(ws.to_string_lossy().into_owned());
        })
        .unwrap();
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn office_模式开关_csv_覆盖保护与读后外部修改拒绝() {
    let (_root, app, ws) = boot_env("csv");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let fresh = || cx(&app, &session, &ws, Arc::new(FileObserver::default()));
    let shared = || cx(&app, &session, &ws, obs.clone());

    let write_tool = tool(&app, "office_write");
    let read_tool = tool(&app, "office_read");
    for name in ["office_read", "office_write", "office_edit", "office_convert"] {
        assert!(tool(&app, name).available(), "办公模式下 {name} 应可用");
    }
    app.config.update(|c| c.ui.app_mode = Some(AppMode::Coding)).unwrap();
    assert!(!read_tool.available() && !write_tool.available());
    app.config.update(|c| c.ui.app_mode = Some(AppMode::Work)).unwrap();
    assert!(read_tool.available());

    let md1 = "| 名称 | 数值 |\n| --- | --- |\n| 甲 | 10 |\n";
    let created = write_tool.execute(json!({"path": "表.csv", "markdown": md1}), shared()).await;
    assert!(!created.is_error, "{}", created.text);
    let orig_bytes = fs::read(ws.join("表.csv")).unwrap();

    let default_blocked = write_tool.execute(json!({"path": "表.csv", "markdown": "# 覆盖"}), shared()).await;
    assert!(default_blocked.is_error && fs::read(ws.join("表.csv")).unwrap() == orig_bytes);

    let unread_overwrite =
        write_tool.execute(json!({"path": "表.csv", "markdown": md1, "overwrite": true}), fresh()).await;
    assert!(unread_overwrite.is_error && fs::read(ws.join("表.csv")).unwrap() == orig_bytes);

    assert!(!read_tool.execute(json!({"path": "表.csv"}), shared()).await.is_error);
    fs::write(ws.join("表.csv"), "外部改动,99\n").unwrap();
    let external_bytes = fs::read(ws.join("表.csv")).unwrap();
    let stale = write_tool.execute(json!({"path": "表.csv", "markdown": md1, "overwrite": true}), shared()).await;
    assert!(stale.is_error, "读取后又被外部修改的文件不能直接覆盖");
    assert_eq!(fs::read(ws.join("表.csv")).unwrap(), external_bytes);

    assert!(!read_tool.execute(json!({"path": "表.csv"}), shared()).await.is_error);
    let md2 = "| 名称 | 数值 |\n| --- | --- |\n| 乙 | 20 |\n";
    let overwrite1 = write_tool.execute(json!({"path": "表.csv", "markdown": md2, "overwrite": true}), shared()).await;
    assert!(!overwrite1.is_error, "{}", overwrite1.text);
    let after1 = fs::read(ws.join("表.csv")).unwrap();
    assert_ne!(after1, external_bytes);

    let md3 = "| 名称 | 数值 |\n| --- | --- |\n| 丙 | 30 |\n";
    let overwrite2 = write_tool.execute(json!({"path": "表.csv", "markdown": md3, "overwrite": true}), shared()).await;
    assert!(!overwrite2.is_error, "office_write 成功后已更新 observer，紧接着再次覆盖应成功：{}", overwrite2.text);
    assert_ne!(fs::read(ws.join("表.csv")).unwrap(), after1);

    let legacy_doc = write_tool.execute(json!({"path": "legacy.doc", "markdown": "# x"}), shared()).await;
    assert!(legacy_doc.is_error && !ws.join("legacy.doc").exists());
    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn office_xlsx_公式单元格编辑不假设缓存重算() {
    let (_root, app, ws) = boot_env("xlsx");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let write_tool = tool(&app, "office_write");
    let read_tool = tool(&app, "office_read");
    let edit_tool = tool(&app, "office_edit");

    let sheets = json!([{
        "name": "明细",
        "rows": [["项目", "金额"], ["甲", 10], ["乙", 20], ["合计", {"formula": "SUM(B2:B3)", "value": 30}]]
    }]);
    let created =
        write_tool.execute(json!({"path": "预算.xlsx", "sheets": sheets}), cx(&app, &session, &ws, obs.clone())).await;
    assert!(!created.is_error, "{}", created.text);

    let read_with_formula = read_tool
        .execute(
            json!({"path": "预算.xlsx", "sheet": "明细", "include_formulas": true}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!read_with_formula.is_error && read_with_formula.text.contains("SUM"), "{}", read_with_formula.text);

    let edited = edit_tool
        .execute(
            json!({"path": "预算.xlsx", "cells": [{"sheet": "明细", "cell": "B2", "value": 25}]}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!edited.is_error, "{}", edited.text);

    let cell = read_tool
        .execute(
            json!({"path": "预算.xlsx", "sheet": "明细", "range": "B2", "format": "tsv"}),
            cx(&app, &session, &ws, obs.clone()),
        )
        .await;
    assert!(!cell.is_error && cell.text.contains("25"), "{}", cell.text);

    let replacements_on_sheet = edit_tool
        .execute(
            json!({"path": "预算.xlsx", "replacements": [{"find": "甲", "replace": "丙"}]}),
            cx(&app, &session, &ws, obs),
        )
        .await;
    assert!(replacements_on_sheet.is_error);
    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn office_edit_docx_参数矩阵副本输出与目标覆盖双重门槛() {
    let (_root, app, ws) = boot_env("docx-edit");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let shared = || cx(&app, &session, &ws, obs.clone());
    let write_tool = tool(&app, "office_write");
    let read_tool = tool(&app, "office_read");
    let edit_tool = tool(&app, "office_edit");

    assert!(
        !write_tool
            .execute(json!({"path": "doc/report.docx", "markdown": "# 报告\n\nAlpha beta gamma\n"}), shared())
            .await
            .is_error
    );
    assert!(!read_tool.execute(json!({"path": "doc/report.docx"}), shared()).await.is_error);

    fs::write(ws.join("existing.csv"), "sentinel,1\n").unwrap();
    let bad_cases = [
        json!({"path": "doc/report.docx", "cells": [{"sheet": 0, "cell": "A1", "value": 1}]}),
        json!({"path": "doc/report.docx"}),
        json!({"path": "doc/report.docx", "replacements": []}),
        json!({"path": "doc/report.docx", "replacements": [{"find": "", "replace": "x"}]}),
        json!({"path": "doc/report.docx", "replacements": [{"find": "完全不存在词", "replace": "x"}]}),
        json!({"path": "doc/report.docx", "output_path": "existing.csv", "replacements": [{"find": "Alpha", "replace": "x"}]}),
    ];
    let original = fs::read(ws.join("doc/report.docx")).unwrap();
    for args in bad_cases {
        let out = edit_tool.execute(args, shared()).await;
        assert!(out.is_error, "非法参数或零匹配必须失败");
        assert_eq!(fs::read(ws.join("doc/report.docx")).unwrap(), original, "失败时源文件不得改动");
    }
    assert_eq!(fs::read_to_string(ws.join("existing.csv")).unwrap(), "sentinel,1\n");
    assert!(!ws.join("doc/report.docx").is_dir());

    assert!(
        !edit_tool
            .execute(
                json!({"path": "doc/report.docx", "replacements": [{"find": "Alpha", "replace": "Bravo"}]}),
                shared()
            )
            .await
            .is_error
    );
    assert!(
        !edit_tool
            .execute(
                json!({"path": "doc/report.docx", "replacements": [{"find": "Bravo", "replace": "Charlie"}]}),
                shared()
            )
            .await
            .is_error
    );

    let before_copy = fs::read(ws.join("doc/report.docx")).unwrap();
    let copy1 = edit_tool
        .execute(
            json!({"path": "doc/report.docx", "output_path": "doc/copy.docx", "replacements": [{"find": "Charlie", "replace": "Delta"}]}),
            shared(),
        )
        .await;
    assert!(!copy1.is_error, "{}", copy1.text);
    assert_eq!(fs::read(ws.join("doc/report.docx")).unwrap(), before_copy, "写副本不得改动源文件");

    let no_overwrite = edit_tool
        .execute(
            json!({"path": "doc/report.docx", "output_path": "doc/copy.docx", "replacements": [{"find": "Delta", "replace": "Omega"}]}),
            shared(),
        )
        .await;
    assert!(no_overwrite.is_error, "即使 observer 有记录，output_path 已存在且默认 overwrite=false 仍应拒绝");

    let fresh_obs = Arc::new(FileObserver::default());
    assert!(
        !read_tool
            .execute(json!({"path": "doc/report.docx"}), cx(&app, &session, &ws, fresh_obs.clone()))
            .await
            .is_error
    );
    let target_unread = edit_tool
        .execute(
            json!({"path": "doc/report.docx", "output_path": "doc/copy.docx", "overwrite": true, "replacements": [{"find": "Charlie", "replace": "Omega"}]}),
            cx(&app, &session, &ws, fresh_obs),
        )
        .await;
    assert!(target_unread.is_error, "overwrite=true 也不能替代目标副本本身的已读要求");

    let overwrite_copy = edit_tool
        .execute(
            json!({"path": "doc/report.docx", "output_path": "doc/copy.docx", "overwrite": true, "replacements": [{"find": "Charlie", "replace": "Omega"}]}),
            shared(),
        )
        .await;
    assert!(!overwrite_copy.is_error, "{}", overwrite_copy.text);

    let csv = ws.join("plain.csv");
    fs::write(&csv, "a,b\n1,2\n").unwrap();
    assert!(
        edit_tool
            .execute(json!({"path": "plain.csv", "replacements": [{"find": "a", "replace": "b"}]}), shared())
            .await
            .is_error
    );
    assert_eq!(fs::read_to_string(csv).unwrap(), "a,b\n1,2\n");

    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn office_convert_文本目标覆盖需可读工具读取及严格恢复点无痕迹拒绝() {
    let (_root, app, ws) = boot_env("convert");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let shared = || cx(&app, &session, &ws, obs.clone());
    let convert = tool(&app, "office_convert");
    let read_office = tool(&app, "office_read");
    let read_text = tool(&app, "read");

    fs::write(ws.join("src.csv"), "name,value\na,1\nb,2\n").unwrap();
    let csv_before = fs::read(ws.join("src.csv")).unwrap();
    let md_out = convert.execute(json!({"path": "src.csv", "output_path": "导出/data.md"}), shared()).await;
    assert!(!md_out.is_error, "{}", md_out.text);
    assert_eq!(fs::read(ws.join("src.csv")).unwrap(), csv_before, "转换不能改动源文件");

    assert!(convert.execute(json!({"path": "src.csv", "output_path": "src.csv"}), shared()).await.is_error);
    assert_eq!(fs::read(ws.join("src.csv")).unwrap(), csv_before);
    assert!(convert.execute(json!({"path": "src.csv", "output_path": "导出/data.pdf"}), shared()).await.is_error);
    assert!(!ws.join("导出/data.pdf").exists());

    fs::write(ws.join("existing.md"), "old text\n").unwrap();
    let default_no = convert.execute(json!({"path": "src.csv", "output_path": "existing.md"}), shared()).await;
    assert!(default_no.is_error && fs::read_to_string(ws.join("existing.md")).unwrap() == "old text\n");

    let office_read_md = read_office.execute(json!({"path": "existing.md"}), shared()).await;
    assert!(office_read_md.is_error, "office_read 本身不支持 .md 扩展名");
    assert!(
        convert
            .execute(json!({"path": "src.csv", "output_path": "existing.md", "overwrite": true}), shared())
            .await
            .is_error
    );

    assert!(!read_text.execute(json!({"path": "existing.md"}), shared()).await.is_error);
    let unlocked =
        convert.execute(json!({"path": "src.csv", "output_path": "existing.md", "overwrite": true}), shared()).await;
    assert!(!unlocked.is_error, "通用 read 读取目标文本后应通过摘要校验：{}", unlocked.text);
    assert!(fs::read_to_string(ws.join("existing.md")).unwrap().contains("name"));

    let docx_path = ws.join("keep.docx");
    assert!(
        !tool(&app, "office_write")
            .execute(json!({"path": "keep.docx", "markdown": "# Keep\n\nOriginal"}), shared())
            .await
            .is_error
    );
    assert!(!read_office.execute(json!({"path": "keep.docx"}), shared()).await.is_error);
    let docx_before = fs::read(&docx_path).unwrap();

    app.config.update(|c| c.permissions.require_restore_point = true).unwrap();
    assert!(app.harness.settings().require_restore_point);

    let write_strict = tool(&app, "office_write")
        .execute(json!({"path": "strict/new/sub/a.docx", "markdown": "# Strict"}), shared())
        .await;
    assert!(write_strict.is_error && !ws.join("strict").exists(), "严格恢复点拒绝时不得创建新目录或文件");

    let edit_strict = tool(&app, "office_edit")
        .execute(json!({"path": "keep.docx", "replacements": [{"find": "Original", "replace": "Changed"}]}), shared())
        .await;
    assert!(edit_strict.is_error && fs::read(&docx_path).unwrap() == docx_before);

    let convert_strict = convert.execute(json!({"path": "src.csv", "output_path": "strict_out.md"}), shared()).await;
    assert!(convert_strict.is_error && !ws.join("strict_out.md").exists());

    app.config.update(|c| c.permissions.require_restore_point = false).unwrap();
    app.harness.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn office_路径声明无人值守越界源与软链接目标及取消读取() {
    let (root, app, ws) = boot_env("paths");
    let session = app.harness.new_session(ws.clone()).unwrap();
    let obs = Arc::new(FileObserver::default());
    let edit_tool = tool(&app, "office_edit");
    let write_tool = tool(&app, "office_write");
    let read_tool = tool(&app, "office_read");

    let outside_dir = root.0.join("outside");
    fs::create_dir_all(&outside_dir).unwrap();
    let outside_csv = outside_dir.join("source.csv");
    fs::write(&outside_csv, "x,y\n1,2\n").unwrap();

    let args = json!({"path": "../outside/source.csv", "output_path": "sub/../copy.csv", "cells": [{"cell": "A1", "value": 9}]});
    let paths = edit_tool.context_paths(&args, &ws);
    assert_eq!(paths, vec![resolve_path(&ws, "../outside/source.csv"), resolve_path(&ws, "sub/../copy.csv")]);

    let normal_intent = edit_tool.intent(&args, &cx(&app, &session, &ws, obs.clone()));
    assert_eq!(normal_intent.paths, vec![resolve_path(&ws, "sub/../copy.csv")]);

    let task = Task::new("night", "check", Schedule::Every { minutes: 1 }, 0);
    let scheduled = app.harness.new_scheduled_session(ws.clone(), &task, "night".into()).unwrap();
    let unattended_cx = cx(&app, &scheduled, &ws, obs.clone());
    let unattended_intent = edit_tool.intent(&args, &unattended_cx);
    assert_eq!(
        unattended_intent.paths.len(),
        2,
        "无人值守时 intent 必须额外附上越界源路径供策略拒绝：{unattended_intent:?}"
    );
    assert!(unattended_intent.paths.contains(&outside_csv));

    #[cfg(unix)]
    {
        let real_target = outside_dir.join("real.csv");
        fs::write(&real_target, "a,b\nold,1\n").unwrap();
        let link = ws.join("link.csv");
        std::os::unix::fs::symlink(&real_target, &link).unwrap();

        let blocked = write_tool
            .execute(
                json!({"path": "link.csv", "markdown": "| a | b |\n| --- | --- |\n| new | 9 |"}),
                cx(&app, &session, &ws, obs.clone()),
            )
            .await;
        assert!(blocked.is_error);
        assert_eq!(fs::read_to_string(&real_target).unwrap(), "a,b\nold,1\n");

        assert!(!read_tool.execute(json!({"path": "link.csv"}), cx(&app, &session, &ws, obs.clone())).await.is_error);
        let via_link = write_tool
            .execute(
                json!({"path": "link.csv", "markdown": "| a | b |\n| --- | --- |\n| new | 9 |", "overwrite": true}),
                cx(&app, &session, &ws, obs.clone()),
            )
            .await;
        assert!(!via_link.is_error, "{}", via_link.text);
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink(), "save_file 语义应保持符号链接本身");
        assert_ne!(fs::read_to_string(&real_target).unwrap(), "a,b\nold,1\n");
    }

    let corrupt = ws.join("corrupt.docx");
    fs::write(&corrupt, b"not a zip archive at all").unwrap();
    assert!(read_tool.execute(json!({"path": "corrupt.docx"}), cx(&app, &session, &ws, obs.clone())).await.is_error);
    assert!(
        write_tool
            .execute(
                json!({"path": "docx_with_sheets.docx", "sheets": [{"name": "S", "rows": [[1]]}]}),
                cx(&app, &session, &ws, obs.clone())
            )
            .await
            .is_error
    );
    assert!(!ws.join("docx_with_sheets.docx").exists());

    let csv_for_cancel = ws.join("cancel.csv");
    fs::write(&csv_for_cancel, "a,b\n3,4\n").unwrap();
    let cancelled_cx = cx(&app, &session, &ws, obs.clone());
    cancelled_cx.cancel.cancel();
    assert!(read_tool.execute(json!({"path": "cancel.csv"}), cancelled_cx).await.is_error);
    assert!(obs.read_bytes_for_edit(&csv_for_cancel).is_err(), "取消的读取不得登记可读摘要");

    app.harness.shutdown();
}
