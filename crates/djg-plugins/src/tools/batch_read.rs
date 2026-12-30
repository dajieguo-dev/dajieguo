//! `batch_read`：纯 Rust 只读批量文件读取、正则过滤与聚合工具。
//!
//! 一次调用即可完成多个文件片段读取，或按 `glob` 筛选文件并在本地过滤出匹配行（带行号与上下文），
//! 避免多轮往返并将海量无关行消化在工具侧。严格遵守项目上下文排除规则、受保护路径与 `FileObserver` 摘要校验。

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use async_trait::async_trait;
use djg_core::{ContextRules, Tool, ToolContext, ToolIntent, ToolKind, ToolOutput};
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};

use super::{display_path, opt_bool, opt_str, opt_u64};

const MAX_FILES: usize = 20;
const DEFAULT_MAX_FILES: usize = 12;
const DEFAULT_LIMIT_PER_FILE: usize = 200;
const MAX_LIMIT_PER_FILE: usize = 1000;
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 500;
const DEFAULT_TOTAL_CHARS: usize = 24_000;
const MAX_TOTAL_CHARS: usize = 48_000;
const MAX_SCANNED_FILES: usize = 20_000;

pub struct BatchReadTool {
    app_home: PathBuf,
}

impl BatchReadTool {
    pub fn new(app_home: PathBuf) -> Self {
        Self { app_home }
    }
}

struct FileSpec {
    path: PathBuf,
    offset: usize,
    limit: usize,
    pattern: Option<String>,
    context_lines: usize,
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { format!("{}…", s.chars().take(max).collect::<String>()) }
}

fn read_text_with_digest(path: &Path) -> Result<(Vec<String>, [u8; 32]), String> {
    let meta = std::fs::metadata(path).map_err(|e| ::djg_l10n::t!("无法读取 {}：{e}", path.display(); e: e))?;
    if !meta.is_file() {
        return Err(::djg_l10n::t!("{} 不是普通文件。", path.display()));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(::djg_l10n::t!("文件 {} 超过 5 MiB 上限，已跳过。", path.display()));
    }
    let file = File::open(path).map_err(|e| ::djg_l10n::t!("无法打开 {}：{e}", path.display(); e: e))?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_FILE_BYTES as usize));
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ::djg_l10n::t!("读取 {} 失败：{e}", path.display(); e: e))?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(::djg_l10n::t!("文件 {} 超过 5 MiB 上限，已跳过。", path.display()));
    }
    // 跳过二进制文件（前 8 KiB 含 NUL 字节）
    let probe = &bytes[..bytes.len().min(8192)];
    if probe.contains(&0) {
        return Err(::djg_l10n::t!("{} 是二进制文件，已跳过。", path.display()));
    }
    let mut hasher = djg_core::tool::FileDigest::default();
    hasher.update(&bytes);
    let digest = hasher.finish();
    let reader = BufReader::new(bytes.as_slice());
    let mut lines = Vec::new();
    for line in reader.lines() {
        let l = line.unwrap_or_default();
        lines.push(l);
    }
    Ok((lines, digest))
}

fn format_file_extract(
    label: &str,
    lines: &[String],
    offset: usize,
    limit: usize,
    re: Option<&regex::Regex>,
    context_lines: usize,
) -> (String, usize) {
    let total = lines.len();
    let mut out = String::new();
    if let Some(re) = re {
        let mut hit_indices = Vec::new();
        for (idx, line) in lines.iter().enumerate() {
            if re.is_match(line) {
                hit_indices.push(idx);
            }
        }
        if hit_indices.is_empty() {
            return (String::new(), 0);
        }
        out.push_str(&format!("=== {label} ({} match(es), {total} lines) ===\n", hit_indices.len()));
        // 合并重叠的上下文窗口，按行号升序输出
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for &idx in &hit_indices {
            let lo = idx.saturating_sub(context_lines);
            let hi = (idx + context_lines + 1).min(total);
            if let Some(last) = ranges.last_mut()
                && lo <= last.1
            {
                last.1 = last.1.max(hi);
            } else {
                ranges.push((lo, hi));
            }
        }
        let mut emitted = 0usize;
        for (r_idx, (lo, hi)) in ranges.into_iter().enumerate() {
            if emitted >= limit {
                out.push_str("... (per-file line limit reached)\n");
                break;
            }
            if r_idx > 0 {
                out.push_str("--\n");
            }
            for (line_idx, text) in lines.iter().enumerate().take(hi).skip(lo) {
                if emitted >= limit {
                    break;
                }
                let mark = if re.is_match(text) { ">" } else { " " };
                out.push_str(&format!("{mark}{:>5} | {}\n", line_idx + 1, truncate_chars(text, MAX_LINE_CHARS)));
                emitted += 1;
            }
        }
        (out, hit_indices.len())
    } else {
        let start = offset.saturating_sub(1).min(total);
        let end = (start + limit).min(total);
        out.push_str(&format!("=== {label} (lines {}..{} of {total}) ===\n", start + 1, end));
        for (idx, text) in lines.iter().enumerate().take(end).skip(start) {
            out.push_str(&format!("{:>6} | {}\n", idx + 1, truncate_chars(text, MAX_LINE_CHARS)));
        }
        if end < total {
            out.push_str(&format!("... ({} more lines)\n", total - end));
        }
        (out, end.saturating_sub(start))
    }
}

fn discover_glob_files(
    root: &Path,
    pattern: &str,
    max_files: usize,
    protected: &[PathBuf],
    rules: &Arc<ContextRules>,
) -> Result<Vec<PathBuf>, String> {
    if !root.exists() {
        return Err(::djg_l10n::t!("路径 {} 不存在", root.display()));
    }
    let protected_owned = protected.to_vec();
    let rules_cloned = rules.clone();
    let mut b = WalkBuilder::new(root);
    b.hidden(false).require_git(false).follow_links(false).filter_entry(move |e| {
        let n = e.file_name();
        n != ".git"
            && n != "node_modules"
            && n != ".DS_Store"
            && !protected_owned.iter().any(|p| e.path().starts_with(p))
            && !rules_cloned.path_excluded_lexical(e.path())
    });
    let mut ob = OverrideBuilder::new(root);
    ob.add(pattern).map_err(|e| ::djg_l10n::t!("无效的 glob `{g}`：{e}"; g: pattern, e: e))?;
    let ov = ob.build().map_err(|e| ::djg_l10n::t!("无效的 glob `{g}`：{e}"; g: pattern, e: e))?;
    b.overrides(ov);

    let mut heap = BinaryHeap::with_capacity(max_files + 1);
    let mut scanned = 0usize;
    for entry in b.build().flatten() {
        if entry.file_type().is_some_and(|t| t.is_file()) {
            scanned += 1;
            let mtime = entry.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(UNIX_EPOCH);
            heap.push((Reverse(mtime), entry.into_path()));
            if heap.len() > max_files {
                heap.pop();
            }
            if scanned >= MAX_SCANNED_FILES {
                break;
            }
        }
    }
    Ok(heap.into_sorted_vec().into_iter().map(|(_, p)| p).collect())
}

#[async_trait]
impl Tool for BatchReadTool {
    fn name(&self) -> &str {
        "batch_read"
    }

    fn description(&self) -> String {
        "Read and optionally regex-filter multiple text files in a single tool call to avoid multi-turn round-trips \
and keep irrelevant lines out of the context window.\n\
\n\
Two ways to use it:\n\
1. Explicit file list: pass `files: [{ path, offset?, limit?, pattern?, context_lines? }, ...]` (up to 20 files).\n\
2. Glob batch extract: pass `glob` (e.g. \"src/**/*.rs\"), optional `path` root, optional `pattern` regex, and \
`max_files` (default 12, max 20) to pull matching hunks or file headers across matching files at once.\n\
\n\
Files read with `batch_read` also record their content digest so subsequent `edit`/`write` calls recognize them. \
Respects .gitignore, protected directories, and project context exclusion rules."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "files": {
                    "type": "array",
                    "maxItems": 20,
                    "description": "Explicit list of files to read/filter (up to 20).",
                    "items": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "File path (relative to workspace or absolute)." },
                            "offset": { "type": "integer", "description": "1-based start line (default 1; ignored when pattern is set)." },
                            "limit": { "type": "integer", "description": "Max lines to return for this file (default 200, max 1000)." },
                            "pattern": { "type": "string", "description": "Optional per-file regex to filter matching lines." },
                            "context_lines": { "type": "integer", "description": "Context lines before/after each match (default 2, max 10)." }
                        },
                        "required": ["path"]
                    }
                },
                "glob": {
                    "type": "string",
                    "description": "Optional glob pattern (e.g. \"**/*.rs\") to discover files automatically."
                },
                "path": {
                    "type": "string",
                    "description": "Optional root directory for `glob` (defaults to workspace)."
                },
                "pattern": {
                    "type": "string",
                    "description": "Optional default regex applied to every file unless overridden per-file."
                },
                "ignore_case": {
                    "type": "boolean",
                    "description": "Case-insensitive regex matching (default false)."
                },
                "context_lines": {
                    "type": "integer",
                    "description": "Default context lines around regex matches (default 2, max 10)."
                },
                "limit": {
                    "type": "integer",
                    "description": "Default max lines per file (default 200, max 1000)."
                },
                "max_files": {
                    "type": "integer",
                    "description": "Max files to read when using `glob` (default 12, max 20)."
                },
                "max_chars": {
                    "type": "integer",
                    "description": "Total character budget across all files (default 24000, max 48000)."
                }
            }
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn lists_tree(&self) -> bool {
        true
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        if let Some(root) = opt_str(args, "path") {
            paths.push(djg_core::tool::resolve_path(workspace, root));
        } else if opt_str(args, "glob").is_some() {
            paths.push(workspace.to_path_buf());
        }
        if let Some(files) = args.get("files").and_then(Value::as_array) {
            for item in files {
                if let Some(p) = item.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    paths.push(djg_core::tool::resolve_path(workspace, p));
                }
            }
        }
        paths
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let paths = self.context_paths(args, &cx.workspace);
        let summary = if let Some(g) = opt_str(args, "glob") {
            ::djg_l10n::t!("批量读取匹配 `{g}` 的文件"; g: g)
        } else {
            let n = args.get("files").and_then(Value::as_array).map_or(0, Vec::len);
            ::djg_l10n::t!("批量读取 {n} 个文件"; n: n)
        };
        let mut intent = ToolIntent::new(summary);
        for p in paths {
            intent = intent.path(p);
        }
        intent
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let default_limit =
            opt_u64(&args, "limit").map_or(DEFAULT_LIMIT_PER_FILE, |n| (n as usize).clamp(1, MAX_LIMIT_PER_FILE));
        let default_ctx = opt_u64(&args, "context_lines").map_or(2, |n| (n as usize).min(10));
        let default_pattern = opt_str(&args, "pattern").map(str::to_string);
        let ignore_case = opt_bool(&args, "ignore_case").unwrap_or(false);
        let max_chars =
            opt_u64(&args, "max_chars").map_or(DEFAULT_TOTAL_CHARS, |n| (n as usize).clamp(1000, MAX_TOTAL_CHARS));
        let max_files = opt_u64(&args, "max_files").map_or(DEFAULT_MAX_FILES, |n| (n as usize).clamp(1, MAX_FILES));

        let mut specs: Vec<FileSpec> = Vec::new();
        if let Some(files) = args.get("files").and_then(Value::as_array) {
            for item in files.iter().take(MAX_FILES) {
                let Some(raw_path) = item.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                    continue;
                };
                let path = djg_core::tool::resolve_path(&cx.workspace, raw_path);
                let offset = opt_u64(item, "offset").map_or(1, |n| (n as usize).max(1));
                let limit = opt_u64(item, "limit").map_or(default_limit, |n| (n as usize).clamp(1, MAX_LIMIT_PER_FILE));
                let pattern = opt_str(item, "pattern").map(str::to_string).or_else(|| default_pattern.clone());
                let context_lines = opt_u64(item, "context_lines").map_or(default_ctx, |n| (n as usize).min(10));
                specs.push(FileSpec { path, offset, limit, pattern, context_lines });
            }
        }

        let glob_opt = opt_str(&args, "glob").map(str::to_string);
        if specs.is_empty() && glob_opt.is_none() {
            return ToolOutput::err(::djg_l10n::t!("请提供 `files` 文件列表或 `glob` 匹配模式。"));
        }

        let workspace = cx.workspace.clone();
        let root = opt_str(&args, "path")
            .map(|p| djg_core::tool::resolve_path(&workspace, p))
            .unwrap_or_else(|| workspace.clone());
        let app_home = self.app_home.clone();
        let rules = match cx.context_rules() {
            Ok(rules) => rules,
            Err(e) => return ToolOutput::err(e),
        };
        let observer = cx.observer.clone();
        let cancel = cx.cancel.clone();

        let task = tokio::task::spawn_blocking(move || -> Result<String, String> {
            let protected: Vec<PathBuf> =
                crate::sandbox::sensitive_paths(&app_home).iter().map(|p| crate::sandbox::canonical_lossy(p)).collect();

            if let Some(glob_pat) = glob_opt {
                let discovered = discover_glob_files(&root, &glob_pat, max_files, &protected, &rules)?;
                for p in discovered {
                    if specs.len() >= MAX_FILES {
                        break;
                    }
                    if !specs.iter().any(|s| s.path == p) {
                        specs.push(FileSpec {
                            path: p,
                            offset: 1,
                            limit: default_limit,
                            pattern: default_pattern.clone(),
                            context_lines: default_ctx,
                        });
                    }
                }
            }

            if specs.is_empty() {
                return Ok(::djg_l10n::t!("没有匹配到可读取的文件。").to_string());
            }

            let mut out = String::new();
            let mut out_chars = 0usize;
            let mut files_emitted = 0usize;
            let mut total_matches = 0usize;
            let mut budget_hit = false;

            for spec in &specs {
                if cancel.is_cancelled() {
                    return Err(::djg_l10n::t!("任务已中断。").to_string());
                }
                let label = display_path(&workspace, &spec.path);
                let spec_real = crate::sandbox::canonical_lossy(&spec.path);
                if protected.iter().any(|p| crate::sandbox::path_starts_with(&spec_real, p))
                    || rules.path_excluded(&spec.path)
                {
                    let note = format!("=== {label} (skipped: excluded or protected) ===\n\n");
                    let note_chars = note.chars().count();
                    if out_chars + note_chars <= max_chars {
                        out.push_str(&note);
                        out_chars += note_chars;
                    }
                    continue;
                }
                let re = match &spec.pattern {
                    Some(pat) => {
                        match RegexBuilder::new(pat).case_insensitive(ignore_case).size_limit(256 * 1024).build() {
                            Ok(r) => Some(r),
                            Err(e) => return Err(::djg_l10n::t!("无效的正则表达式 `{pat}`：{e}"; pat: pat, e: e)),
                        }
                    }
                    None => None,
                };
                match read_text_with_digest(&spec.path) {
                    Ok((lines, digest)) => {
                        let (chunk, count) = format_file_extract(
                            &label,
                            &lines,
                            spec.offset,
                            spec.limit,
                            re.as_ref(),
                            spec.context_lines,
                        );
                        if chunk.is_empty() {
                            continue;
                        }
                        let chunk_chars = chunk.chars().count();
                        // 为尾部预算提示预留空间，保证最终输出严格不超过 max_chars
                        let footer_reserve = 140usize.min(max_chars / 2);
                        let body_cap = max_chars.saturating_sub(footer_reserve);
                        if out_chars + chunk_chars + 1 > body_cap {
                            budget_hit = true;
                            if files_emitted == 0 && body_cap > out_chars {
                                let avail = body_cap.saturating_sub(out_chars + 2);
                                if avail > 0 {
                                    let clipped: String = chunk.chars().take(avail).collect();
                                    out.push_str(&clipped);
                                    if !clipped.ends_with('\n') {
                                        out.push('\n');
                                    }
                                    out.push('\n');
                                    files_emitted += 1;
                                }
                            }
                            // 未完整交付该文件片段，不写入 observer.record_digest，防止后续误判已完整读取
                            break;
                        }
                        observer.record_digest(&spec.path, digest);
                        out.push_str(&chunk);
                        out.push('\n');
                        out_chars += chunk_chars + 1;
                        files_emitted += 1;
                        total_matches += count;
                    }
                    Err(e) => {
                        let err_line = format!("=== {label} (error: {e}) ===\n\n");
                        let err_chars = err_line.chars().count();
                        if out_chars + err_chars <= max_chars {
                            out.push_str(&err_line);
                            out_chars += err_chars;
                        }
                    }
                }
            }

            if out.trim().is_empty() && !budget_hit {
                return Ok(format!("Checked {} file(s); no lines matched the given pattern.", specs.len()));
            }
            if budget_hit {
                let footer = format!(
                    "[Output budget reached ({max_chars} chars); showed {files_emitted}/{} file(s). Narrow `pattern` or `limit` for the rest.]",
                    specs.len()
                );
                if out.chars().count() + footer.chars().count() <= max_chars {
                    out.push_str(&footer);
                } else {
                    let keep = max_chars.saturating_sub(footer.chars().count() + 1);
                    let mut trimmed: String = out.chars().take(keep).collect();
                    if !trimmed.is_empty() && !trimmed.ends_with('\n') {
                        trimmed.push('\n');
                    }
                    trimmed.push_str(&footer);
                    out = trimmed.chars().take(max_chars).collect();
                }
            } else {
                let summary = format!(
                    "[Batch summary: {} file(s) returned out of {} inspected, {} line(s)/match(es).]",
                    files_emitted,
                    specs.len(),
                    total_matches
                );
                if out.chars().count() + summary.chars().count() <= max_chars {
                    out.push_str(&summary);
                }
            }
            Ok(out)
        });

        match task.await {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(::djg_l10n::t!("批量读取任务异常：{e}"; e: e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 批量提取支持正则上下文合并与行范围截取() {
        let lines: Vec<String> = (1..=15).map(|i| format!("line {i}: value_{i}")).collect();
        let re = RegexBuilder::new("value_(3|5)").build().unwrap();
        let (chunk, hits) = format_file_extract("demo.rs", &lines, 1, 50, Some(&re), 1);
        assert_eq!(hits, 2);
        // 第 3 行和第 5 行各自上下 1 行（2..=4 与 4..=6）应合并成一个连续窗口，不出现重复第 4 行
        assert!(chunk.contains(">    3 | line 3: value_3"));
        assert!(chunk.contains("     4 | line 4: value_4"));
        assert!(chunk.contains(">    5 | line 5: value_5"));
        assert_eq!(chunk.matches("line 4: value_4").count(), 1);

        let (slice, count) = format_file_extract("demo.rs", &lines, 10, 3, None, 0);
        assert_eq!(count, 3);
        assert!(slice.contains("10 | line 10: value_10"));
        assert!(slice.contains("12 | line 12: value_12"));
        assert!(slice.contains("3 more lines"));
    }

    #[tokio::test]
    async fn 批量读取首个大文件也严格遵守字符预算且不误记未完整交付文件摘要() {
        use djg_core::Harness;
        use djg_core::store::MemoryStore;
        use djg_core::tool::FileObserver;
        use tokio_util::sync::CancellationToken;

        let dir = std::env::temp_dir().join(format!("djg-batch-read-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.txt");
        let small = dir.join("small.txt");
        let big_body = (1..=300).map(|i| format!("line {i:03}: {}", "x".repeat(40))).collect::<Vec<_>>().join("\n");
        std::fs::write(&big, &big_body).unwrap();
        std::fs::write(&small, "small line\n").unwrap();

        let harness =
            Harness::builder(tokio::runtime::Handle::current()).store(Arc::new(MemoryStore::default())).build();
        let session = harness.new_session(dir.clone()).unwrap();
        let observer = Arc::new(FileObserver::default());
        let cx = ToolContext {
            workspace: dir.clone(),
            session,
            harness,
            cancel: CancellationToken::new(),
            depth: 0,
            call_id: "call-br".into(),
            observer: observer.clone(),
            root_run_id: None,
        };

        let tool = BatchReadTool::new(dir.join(".home"));
        let out = tool
            .execute(
                json!({
                    "files": [
                        { "path": "big.txt", "offset": 1, "limit": 300 },
                        { "path": "small.txt", "offset": 1, "limit": 10 }
                    ],
                    "max_chars": 1000
                }),
                cx,
            )
            .await;

        assert!(!out.is_error, "unexpected error: {}", out.text);
        assert!(
            out.text.chars().count() <= 1000,
            "output must respect max_chars=1000, got {} chars",
            out.text.chars().count()
        );
        assert!(out.text.contains("Output budget reached (1000 chars)"));
        // 截断的首文件与未输出的第二个文件均不得被误记为已完整读取
        assert!(observer.read_bytes_for_edit(&big).is_err());
        assert!(observer.read_bytes_for_edit(&small).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
