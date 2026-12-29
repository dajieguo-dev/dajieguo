//! 办公模式专用的原生 Office / PDF 文档工具。

pub(crate) mod sheets;
mod tools;
pub(crate) mod word_ppt;

pub(crate) use tools::register;

use std::path::{Path, PathBuf};

use djg_core::tool::resolve_path;
use djg_core::{RestoreForecast, ToolContext, ToolDisplay, ToolOutput};
use similar::{ChangeTag, TextDiff};

use crate::config::ConfigStore;

pub(crate) const MAX_OFFICE_FILE_BYTES: u64 = 50 * 1024 * 1024;
pub(crate) const DEFAULT_RETURN_CHARS: usize = 24_000;
pub(crate) const MAX_RETURN_CHARS: usize = 60_000;
const MAX_DIFF_CHARS: usize = 60_000;
const MAX_DIFF_LINES: usize = 400;

pub(crate) fn office_tools_enabled(config: &ConfigStore) -> bool {
    config.get().ui.app_mode.is_some_and(|mode| mode.is_work())
}

pub(crate) fn tool_paths(args: &serde_json::Value, workspace: &Path, keys: &[&str]) -> Vec<PathBuf> {
    keys.iter()
        .filter_map(|key| args.get(*key).and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
        .map(|raw| resolve_path(workspace, raw))
        .collect()
}

pub(crate) fn read_document_bytes(path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| ::djg_l10n::t!("无法读取文件信息 {}：{e}", path.display(); e: e))?;
    if !meta.is_file() {
        return Err(::djg_l10n::t!("{} 不是普通文件，只支持读取文档文件。", path.display()));
    }
    if meta.len() > MAX_OFFICE_FILE_BYTES {
        return Err(::djg_l10n::t!("文档 {} 超过 50 MB 上限，请先拆分或压缩后再读取。", path.display()));
    }
    std::fs::read(path).map_err(|e| ::djg_l10n::t!("读取 {} 失败：{e}", path.display(); e: e))
}

/// 生成结果字节之前先检查覆盖规则、read-before-write 和「没有恢复点就不写」。
pub(crate) fn prepare_target_write(cx: &ToolContext, path: &Path, overwrite: bool) -> Result<Option<Vec<u8>>, String> {
    let exists = path.try_exists().map_err(|e| e.to_string())?;
    if exists && !overwrite {
        return Err(::djg_l10n::t!(
            "文件 {} 已存在。若确实要覆盖，请设置 overwrite=true；为保留原件也可以换一个新文件名。",
            path.display()
        ));
    }
    let expected = if exists { Some(cx.observer.read_bytes_for_edit(path)?) } else { None };
    // Office 工具用内存生成新包后原子替换，二进制内容不进文本检查点。
    if cx.harness.settings().require_restore_point {
        return Err(::djg_l10n::t!(
            "已开启「没有恢复点就不写」，二进制办公文档暂不支持恢复版本，本次未写入：{}",
            path.display()
        ));
    }
    Ok(expected)
}

pub(crate) fn atomic_write_checked(
    path: &Path,
    expected: Option<&[u8]>,
    bytes: &[u8],
    cx: &ToolContext,
) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ::djg_l10n::t!("无法创建目录 {}：{e}", parent.display(); e: e))?;
    }
    djg_core::tool::save_file(path, expected, bytes)
        .map_err(|e| ::djg_l10n::t!("写入 {} 失败：{e}", path.display(); e: e))?;
    cx.observer.record_content(path, bytes);
    Ok(())
}

pub(crate) fn paginate_chars(text: &str, offset: usize, max_chars: usize) -> (String, usize, usize, bool) {
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    let start = offset.min(total);
    let end = start.saturating_add(max_chars.clamp(1000, MAX_RETURN_CHARS)).min(total);
    (chars[start..end].iter().collect(), start, end, end < total)
}

pub(crate) fn diff_output(shown: &str, old_text: &str, new_text: &str, summary: String) -> ToolOutput {
    let diff = TextDiff::from_lines(old_text, new_text);
    let mut added = 0u32;
    let mut removed = 0u32;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added = added.saturating_add(1),
            ChangeTag::Delete => removed = removed.saturating_add(1),
            ChangeTag::Equal => {}
        }
    }
    let raw_patch = diff.unified_diff().context_radius(2).header("before", "after").to_string();
    let clipped: String = raw_patch.lines().take(MAX_DIFF_LINES).collect::<Vec<_>>().join("\n");
    let mut patch: String = clipped.chars().take(MAX_DIFF_CHARS).collect();
    if raw_patch.lines().count() > MAX_DIFF_LINES || raw_patch.chars().count() > MAX_DIFF_CHARS {
        patch.push_str(::djg_l10n::t!("\n…[diff 已截断]"));
    }
    ToolOutput::ok(summary).display(ToolDisplay::Diff {
        path: shown.to_string(),
        diff: patch,
        added,
        removed,
        checkpoint: None,
        unprotected: Some(RestoreForecast::Unsupported),
    })
}

#[cfg(test)]
mod tests {
    use djg_core::{ModelRef, PermissionMode};

    use crate::config::AppMode;
    use crate::paths::AppPaths;

    #[test]
    fn office_tools_are_work_mode_only_and_respect_plan_mode() {
        let root = std::env::temp_dir().join(format!("djg-office-mode-{}", djg_core::new_id()));
        let home = root.join("home");
        let workspace = root.join("docs");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        let paths = AppPaths::at(home);
        paths.ensure().expect("create app home");
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("runtime");
        let app = crate::boot_at(paths, runtime.handle().clone());
        let session = app.harness.new_session(workspace).expect("session");

        let names_for = |meta: &djg_core::SessionMeta| -> Vec<String> {
            app.harness.visible_tools(meta).into_iter().map(|t| t.name().to_string()).collect()
        };
        let office_names = ["office_read", "office_write", "office_edit", "office_convert"];
        let default_names = names_for(&session.meta());
        for name in office_names {
            assert!(!default_names.iter().any(|n| n == name), "未选模式默认编程模式，不应看到 {name}");
        }

        app.config.update(|c| c.ui.app_mode = Some(AppMode::Coding)).expect("set coding mode");
        let coding_names = names_for(&session.meta());
        for name in office_names {
            assert!(!coding_names.iter().any(|n| n == name), "编程模式不应看到 {name}");
        }

        app.config.update(|c| c.ui.app_mode = Some(AppMode::Work)).expect("set work mode");
        let work_meta = session.meta();
        let work_names = names_for(&work_meta);
        for name in office_names {
            assert!(work_names.iter().any(|n| n == name), "办公模式应看到 {name}");
        }

        let mut plan_meta = work_meta.clone();
        plan_meta.permission_mode = PermissionMode::Plan;
        let plan_names = names_for(&plan_meta);
        assert!(plan_names.iter().any(|n| n == "office_read"));
        for name in ["office_write", "office_edit", "office_convert"] {
            assert!(!plan_names.iter().any(|n| n == name), "Plan 模式不应看到写工具 {name}");
        }

        // 确保模型请求 schema 列表同步过滤（提示词工具列表与工具表一致）。
        let schemas = app.harness.tool_schemas_for(&work_meta, &ModelRef::new("deepseek", "deepseek-v4-flash"));
        for name in office_names {
            assert!(schemas.iter().any(|s| s.name == name), "办公模式 schema 应包含 {name}");
        }
        app.config.update(|c| c.ui.app_mode = Some(AppMode::Coding)).expect("back to coding");
        let coding_schemas = app.harness.tool_schemas_for(&work_meta, &ModelRef::new("deepseek", "deepseek-v4-flash"));
        for name in office_names {
            assert!(!coding_schemas.iter().any(|s| s.name == name), "编程模式 schema 不应包含 {name}");
        }

        let _ = std::fs::remove_dir_all(root);
    }
}
