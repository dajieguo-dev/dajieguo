//! 搜索工具：glob / grep。基于 `ignore`（尊重 .gitignore）与 `regex`。

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use djg_core::{ContextRules, Tool, ToolContext, ToolDisplay, ToolIntent, ToolKind, ToolOutput};
use ignore::WalkBuilder;
use ignore::overrides::OverrideBuilder;
use regex::RegexBuilder;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{display_path, opt_bool, opt_str, opt_u64, path_arg, req_str};

const MAX_FILES_SCANNED: usize = 100_000;
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 500;

/// 搜索时要跳过的路径：凭据等敏感目录，以及用户在这个项目里排除的路径（连文件名都不让模型看到）。
#[derive(Clone)]
struct Skip {
    protected: Vec<PathBuf>,
    rules: Arc<ContextRules>,
}

impl Skip {
    fn new(protected: Vec<PathBuf>, rules: Arc<ContextRules>) -> Self {
        let protected = protected.into_iter().map(|p| crate::sandbox::canonical_lossy(&p)).collect();
        Self { protected, rules }
    }

    fn hides(&self, path: &Path) -> bool {
        let norm = crate::sandbox::canonical_lossy(path);
        self.protected.iter().any(|protected| crate::sandbox::path_starts_with(&norm, protected))
            || self.rules.path_excluded_lexical(path)
    }
}

#[derive(Debug)]
enum SearchError {
    Cancelled,
    Message(String),
}

impl From<String> for SearchError {
    fn from(s: String) -> Self {
        Self::Message(s)
    }
}

fn build_walk(root: &Path, glob: Option<&str>, skip: Skip) -> Result<ignore::Walk, String> {
    let mut b = WalkBuilder::new(root);
    b.hidden(false).require_git(false).follow_links(false).filter_entry(move |e| {
        let n = e.file_name();
        n != ".git" && n != "node_modules" && n != ".DS_Store" && !skip.hides(e.path())
    });
    if let Some(g) = glob {
        let mut ob = OverrideBuilder::new(root);
        ob.add(g).map_err(|e| ::djg_l10n::t!("无效的 glob `{g}`：{e}"; g: g, e: e))?;
        let ov = ob.build().map_err(|e| ::djg_l10n::t!("无效的 glob `{g}`：{e}"; g: g, e: e))?;
        b.overrides(ov);
    }
    Ok(b.build())
}

fn mtime_of(entry: &ignore::DirEntry) -> SystemTime {
    entry.metadata().ok().and_then(|m| m.modified().ok()).unwrap_or(UNIX_EPOCH)
}

// ---------------------------------------------------------------- glob

pub struct GlobTool {
    app_home: PathBuf,
}

impl GlobTool {
    pub fn new(app_home: PathBuf) -> Self {
        Self { app_home }
    }
}

impl Default for GlobTool {
    fn default() -> Self {
        Self { app_home: crate::AppPaths::discover().home }
    }
}

fn search_roots(args: &Value, cx: &ToolContext) -> Vec<PathBuf> {
    if let Some(raw) = opt_str(args, "path") {
        return vec![cx.resolve_path(raw)];
    }
    let mut roots = vec![cx.workspace.clone()];
    for root in cx.harness.linked_roots(&cx.session.meta()) {
        if !roots.contains(&root) {
            roots.push(root);
        }
    }
    roots
}

#[cfg(test)]
fn run_glob(
    root: &Path,
    pattern: &str,
    cancel: &CancellationToken,
    skip: Skip,
) -> Result<(usize, Vec<PathBuf>), SearchError> {
    run_glob_roots(std::slice::from_ref(&root.to_path_buf()), pattern, cancel, skip)
}

fn run_glob_roots(
    roots: &[PathBuf],
    pattern: &str,
    cancel: &CancellationToken,
    skip: Skip,
) -> Result<(usize, Vec<PathBuf>), SearchError> {
    let mut existing = Vec::new();
    for root in roots {
        if root.exists() {
            existing.push(root.as_path());
        }
    }
    if existing.is_empty() {
        let missing = roots.first().map(|p| p.display().to_string()).unwrap_or_default();
        return Err(SearchError::Message(::djg_l10n::t!("路径 {} 不存在", missing)));
    }
    // 堆顶是当前展示范围里最靠后的文件。只保留会返回给模型的前 200 个。
    const LIMIT: usize = 200;
    let mut files = BinaryHeap::with_capacity(LIMIT + 1);
    let mut total = 0;
    for root in existing {
        let walk = build_walk(root, Some(pattern), skip.clone())?;
        for entry in walk.flatten() {
            if cancel.is_cancelled() {
                return Err(SearchError::Cancelled);
            }
            if entry.file_type().is_some_and(|t| t.is_file()) {
                total += 1;
                files.push((Reverse(mtime_of(&entry)), entry.into_path()));
                if files.len() > LIMIT {
                    files.pop();
                }
                if total >= MAX_FILES_SCANNED {
                    break;
                }
            }
        }
        if total >= MAX_FILES_SCANNED {
            break;
        }
    }
    Ok((total, files.into_sorted_vec().into_iter().map(|(_, path)| path).collect()))
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> String {
        "Find files by glob pattern (for example `**/*.rs`, `src/**/*.ts` or `*.{json,toml}`). Results are sorted by \
most recently modified first. Respects .gitignore. Use this to locate files by name."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Glob pattern to match file paths against." },
                "path": { "type": "string", "description": "Directory to search in (default: the working directory)." }
            },
            "required": ["pattern"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Search
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn lists_tree(&self) -> bool {
        true
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        path_arg(args, workspace, Some(workspace))
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let pattern = opt_str(args, "pattern").unwrap_or("*");
        let mut intent = ToolIntent::new(::djg_l10n::t!("查找文件 {pattern}"; pattern: pattern));
        for root in search_roots(args, cx) {
            intent = intent.path(root);
        }
        intent
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let pattern = match req_str(&args, "pattern") {
            Ok(p) => p.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let roots = search_roots(&args, &cx);
        let cancel = cx.cancel.clone();
        let p = pattern.clone();
        let rules = match cx.context_rules() {
            Ok(rules) => rules,
            Err(reason) => return ToolOutput::err(reason),
        };
        let skip = Skip::new(crate::sandbox::sensitive_paths(&self.app_home), rules);
        let res = tokio::task::spawn_blocking(move || run_glob_roots(&roots, &p, &cancel, skip)).await;
        let (total, files) = match res {
            Ok(Ok(f)) => f,
            Ok(Err(SearchError::Cancelled)) => return ToolOutput::err(::djg_l10n::t!("[已中断] 搜索被取消")),
            Ok(Err(SearchError::Message(e))) => return ToolOutput::err(e),
            Err(e) => return ToolOutput::err(::djg_l10n::t!("搜索失败：{e}"; e: e)),
        };
        if files.is_empty() {
            return ToolOutput::ok(::djg_l10n::t!("没有匹配的文件")).display(ToolDisplay::Matches {
                summary: ::djg_l10n::t!("{pattern}：0 个文件"; pattern: pattern),
                lines: vec![],
            });
        }
        let shown: Vec<String> = files.iter().map(|p| display_path(&cx.workspace, p)).collect();
        let mut text = shown.join("\n");
        if total > shown.len() {
            text.push_str(&::djg_l10n::t!("\n[... 还有 {} 个文件未显示，请缩小 pattern 或 path]", total - shown.len()));
        }
        ToolOutput::ok(text).display(ToolDisplay::Matches {
            summary: ::djg_l10n::t!("{pattern}：{total} 个文件"; pattern: pattern, total: total),
            lines: shown.into_iter().take(30).collect(),
        })
    }
}

// ---------------------------------------------------------------- grep

pub struct GrepTool {
    app_home: PathBuf,
}

impl GrepTool {
    pub fn new(app_home: PathBuf) -> Self {
        Self { app_home }
    }
}

impl Default for GrepTool {
    fn default() -> Self {
        Self { app_home: crate::AppPaths::discover().home }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Files,
    Content,
    Count,
}

struct GrepOpts {
    pattern: String,
    root: PathBuf,
    glob: Option<String>,
    mode: OutputMode,
    context: usize,
    ignore_case: bool,
    limit: usize,
}

struct GrepResult {
    lines: Vec<String>,
    files_matched: usize,
    total_matches: usize,
    truncated: bool,
}

fn read_text<'a>(path: &Path, bytes: &'a mut Vec<u8>) -> Option<std::borrow::Cow<'a, str>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let file = File::open(path).ok()?;
    bytes.clear();
    bytes.reserve((meta.len() as usize).min(MAX_FILE_BYTES as usize));
    // 用 take(MAX + 1) 强制硬上限，防止并发写入文件在 metadata 检查后膨胀耗尽内存。
    file.take(MAX_FILE_BYTES + 1).read_to_end(bytes).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let probe = &bytes[..bytes.len().min(8192)];
    if probe.contains(&0) {
        return None;
    }
    Some(String::from_utf8_lossy(bytes))
}

fn clip(line: &str) -> String {
    if line.chars().count() > MAX_LINE_CHARS {
        line.chars().take(MAX_LINE_CHARS).collect::<String>() + "…"
    } else {
        line.to_string()
    }
}

// 第二遍只走到要展示的最后一个上下文窗口，重叠窗口合并，分隔符也计入行数。
fn render_content(shown: &str, text: &str, matches: &[usize], ctx: usize, limit: usize, out: &mut Vec<String>) {
    let mut lines = text.lines().enumerate().peekable();
    for (index, &m) in matches.iter().enumerate() {
        let start = m.saturating_sub(ctx);
        let end = m + ctx;
        if index > 0 && ctx > 0 && start > matches[index - 1] + ctx {
            out.push("--".to_string());
        }
        while let Some(&(i, line)) = lines.peek() {
            if i > end || out.len() > limit {
                break;
            }
            lines.next();
            if i >= start {
                let sep = if matches.binary_search(&i).is_ok() { ':' } else { '-' };
                out.push(format!("{shown}{sep}{}{sep}{}", i + 1, clip(line)));
            }
        }
        if out.len() > limit {
            break;
        }
    }
}

#[cfg(test)]
fn run_grep(
    opts: &GrepOpts,
    workspace: &Path,
    cancel: &CancellationToken,
    skip: Skip,
) -> Result<GrepResult, SearchError> {
    run_grep_roots(opts, std::slice::from_ref(&opts.root), workspace, cancel, skip)
}

fn run_grep_roots(
    opts: &GrepOpts,
    roots: &[PathBuf],
    workspace: &Path,
    cancel: &CancellationToken,
    skip: Skip,
) -> Result<GrepResult, SearchError> {
    let re = RegexBuilder::new(&opts.pattern)
        .case_insensitive(opts.ignore_case)
        .size_limit(10 * 1024 * 1024)
        .build()
        .map_err(|e| SearchError::Message(::djg_l10n::t!("无效的正则表达式：{e}"; e: e)))?;
    let existing: Vec<&PathBuf> = roots.iter().filter(|r| r.exists()).collect();
    if existing.is_empty() {
        return Err(SearchError::Message(::djg_l10n::t!("路径 {} 不存在", opts.root.display())));
    }

    // 候选文件（按修改时间倒序，便于优先展示最近改动的文件）。
    let mut candidates: Vec<(SystemTime, PathBuf)> = Vec::new();
    for root in existing {
        if root.is_file() {
            if !skip.hides(root) {
                candidates.push((UNIX_EPOCH, root.clone()));
            }
        } else {
            let walk = build_walk(root, opts.glob.as_deref(), skip.clone())?;
            for entry in walk.flatten() {
                if cancel.is_cancelled() {
                    return Err(SearchError::Cancelled);
                }
                if entry.file_type().is_some_and(|t| t.is_file()) {
                    candidates.push((mtime_of(&entry), entry.into_path()));
                    if candidates.len() >= MAX_FILES_SCANNED {
                        break;
                    }
                }
            }
        }
        if candidates.len() >= MAX_FILES_SCANNED {
            break;
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut res = GrepResult { lines: Vec::new(), files_matched: 0, total_matches: 0, truncated: false };
    let mut bytes = Vec::new();
    let mut matches = Vec::new();
    for (_, path) in candidates {
        if cancel.is_cancelled() {
            return Err(SearchError::Cancelled);
        }
        let Some(text) = read_text(&path, &mut bytes) else { continue };
        // 计数仍覆盖全文件。只记录剩余展示范围所需的命中行号，多留一行判断是否截断。
        matches.clear();
        let keep = if opts.mode == OutputMode::Content { (opts.limit + 1).saturating_sub(res.lines.len()) } else { 0 };
        let mut count = 0;
        for (i, line) in text.lines().enumerate() {
            if re.is_match(line) {
                count += 1;
                if matches.len() < keep {
                    matches.push(i);
                }
            }
        }
        if count == 0 {
            continue;
        }
        res.files_matched += 1;
        res.total_matches += count;
        if res.lines.len() >= opts.limit {
            res.truncated = true;
            break;
        }
        let shown = display_path(workspace, &path);
        match opts.mode {
            OutputMode::Files => res.lines.push(shown),
            OutputMode::Count => res.lines.push(format!("{shown}:{count}")),
            OutputMode::Content => {
                render_content(&shown, &text, &matches, opts.context, opts.limit, &mut res.lines);
            }
        }
    }
    if res.lines.len() > opts.limit {
        res.lines.truncate(opts.limit);
        res.truncated = true;
    }
    Ok(res)
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> String {
        "Search file contents with a regular expression (Rust regex syntax). Respects .gitignore. \
`output_mode`: `files_with_matches` (default, paths only), `content` (matching lines as `path:line:text`) or `count`. \
Use `glob` to restrict which files are searched and `context` to show surrounding lines in content mode."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "pattern": { "type": "string", "description": "Regular expression to search for." },
                "path": { "type": "string", "description": "File or directory to search (default: the working directory)." },
                "glob": { "type": "string", "description": "Only search files matching this glob, e.g. `*.rs` or `src/**/*.ts`." },
                "output_mode": { "type": "string", "enum": ["files_with_matches", "content", "count"], "description": "What to return (default files_with_matches)." },
                "context": { "type": "integer", "description": "Lines of context around each match (content mode only)." },
                "case_insensitive": { "type": "boolean", "description": "Ignore case when matching." },
                "head_limit": { "type": "integer", "description": "Maximum number of result lines (default 250)." }
            },
            "required": ["pattern"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Search
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn lists_tree(&self) -> bool {
        true
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        path_arg(args, workspace, Some(workspace))
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let pattern = opt_str(args, "pattern").unwrap_or("");
        let mut intent = ToolIntent::new(::djg_l10n::t!("搜索 {pattern}"; pattern: pattern));
        for root in search_roots(args, cx) {
            intent = intent.path(root);
        }
        intent
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let pattern = match req_str(&args, "pattern") {
            Ok(p) => p.to_string(),
            Err(e) => return ToolOutput::err(e),
        };
        let mode = match opt_str(&args, "output_mode") {
            Some("content") => OutputMode::Content,
            Some("count") => OutputMode::Count,
            _ => OutputMode::Files,
        };
        let roots = search_roots(&args, &cx);
        let opts = GrepOpts {
            pattern: pattern.clone(),
            root: roots.first().cloned().unwrap_or_else(|| cx.workspace.clone()),
            glob: opt_str(&args, "glob").map(str::to_string),
            mode,
            context: opt_u64(&args, "context").unwrap_or(0).min(20) as usize,
            ignore_case: opt_bool(&args, "case_insensitive").unwrap_or(false),
            limit: opt_u64(&args, "head_limit").unwrap_or(250).clamp(1, 2000) as usize,
        };
        let workspace = cx.workspace.clone();
        let cancel = cx.cancel.clone();
        let rules = match cx.context_rules() {
            Ok(rules) => rules,
            Err(reason) => return ToolOutput::err(reason),
        };
        let skip = Skip::new(crate::sandbox::sensitive_paths(&self.app_home), rules);
        let res = tokio::task::spawn_blocking(move || run_grep_roots(&opts, &roots, &workspace, &cancel, skip)).await;
        let res = match res {
            Ok(Ok(r)) => r,
            Ok(Err(SearchError::Cancelled)) => return ToolOutput::err(::djg_l10n::t!("[已中断] 搜索被取消")),
            Ok(Err(SearchError::Message(e))) => return ToolOutput::err(e),
            Err(e) => return ToolOutput::err(::djg_l10n::t!("搜索失败：{e}"; e: e)),
        };
        let summary =
            ::djg_l10n::t!("`{pattern}`：{} 处匹配，{} 个文件", res.total_matches, res.files_matched; pattern: pattern);
        if res.files_matched == 0 {
            return ToolOutput::ok(::djg_l10n::t!("没有找到匹配"))
                .display(ToolDisplay::Matches { summary, lines: vec![] });
        }
        let mut text = res.lines.join("\n");
        if res.truncated {
            text.push_str(::djg_l10n::t!("\n[... 结果已截断，请缩小范围（path / glob / pattern）或调大 head_limit]"));
        }
        ToolOutput::ok(text).display(ToolDisplay::Matches { summary, lines: res.lines.into_iter().take(30).collect() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 搜索截断只限制展示并保留上下文和总数() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("a");
        std::fs::write(&path, "a\r\nx\nx\nb\nc\nx\nd\n").unwrap();
        let mut opts = GrepOpts {
            pattern: "^x$".into(),
            root: path.clone(),
            glob: None,
            mode: OutputMode::Content,
            context: 1,
            ignore_case: false,
            limit: 8,
        };
        let skip = || Skip::new(vec![], Arc::new(ContextRules::empty(&dir)));
        let run = |opts: &GrepOpts| run_grep(opts, &dir, &CancellationToken::new(), skip()).unwrap();
        let full = run(&opts);
        assert_eq!(full.lines, ["a-1-a", "a:2:x", "a:3:x", "a-4-b", "--", "a-5-c", "a:6:x", "a-7-d"]);
        assert!(!full.truncated);
        for limit in 1..8 {
            opts.limit = limit;
            let result = run(&opts);
            assert!(result.truncated);
            assert_eq!(result.lines, full.lines[..limit]);
            assert_eq!(result.total_matches, 3);
        }
        std::fs::write(path, "x\n".repeat(100_000)).unwrap();
        opts.limit = 4;
        assert_eq!(run(&opts).lines, ["a:1:x", "a:2:x", "a:3:x", "a:4:x"]);
        opts.mode = OutputMode::Count;
        assert_eq!(run(&opts).lines, ["a:100000"]);
        opts.mode = OutputMode::Files;
        assert_eq!(run(&opts).lines, ["a"]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn 文件查找按时间和路径取前两百个() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir(&dir).unwrap();
        let mut all = Vec::new();
        for i in 0..215 {
            let path = dir.join(format!("{i}.rs"));
            let file = File::create(&path).unwrap();
            file.set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 + i % 3)).unwrap();
            all.push((Reverse(file.metadata().unwrap().modified().unwrap()), path));
        }
        all.sort();
        let skip = Skip::new(vec![], Arc::new(ContextRules::empty(&dir)));
        let (total, shown) = run_glob(&dir, "*.rs", &CancellationToken::new(), skip).unwrap();
        assert_eq!(total, all.len());
        assert!(shown.iter().eq(all.iter().take(200).map(|(_, p)| p)));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn 独立工作区省略path时跨关联目录搜索并遵守排除规则() {
        let base = std::env::temp_dir().join(djg_core::new_id());
        let api = base.join("api");
        let docs = base.join("docs");
        std::fs::create_dir_all(&api).unwrap();
        std::fs::create_dir_all(&docs).unwrap();
        let api = crate::workbench::canonical(&api);
        let docs = crate::workbench::canonical(&docs);
        std::fs::write(api.join("server.rs"), "fn needle_api() {}\n").unwrap();
        std::fs::write(docs.join("guide.md"), "needle_docs\n").unwrap();
        std::fs::write(api.join("secret.txt"), "needle_secret\n").unwrap();

        let paths = crate::AppPaths::at(base.join("data"));
        let app = crate::boot_at(paths.clone(), tokio::runtime::Handle::current());
        app.config.update(|c| c.permissions.require_restore_point = true).unwrap();

        let mut ws = app.workbench.new_workspace().unwrap();
        ws.name = "Multi".into();
        ws.add(&api).unwrap();
        ws.add(&docs).unwrap();
        app.workbench.save_workspace(&ws, None).unwrap();
        app.workbench
            .add_context_exclusion(
                &ws.id,
                std::slice::from_ref(&ws.primary),
                djg_core::ExclusionKind::Path,
                "secret.txt",
            )
            .unwrap();

        let session = app.harness.new_session(ws.primary.clone()).unwrap();
        let cx = ToolContext {
            harness: app.harness.clone(),
            session: session.clone(),
            workspace: ws.primary.clone(),
            call_id: "search-1".into(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Default::default(),
        };

        let glob_out = GlobTool::new(paths.home.clone()).execute(json!({"pattern": "*"}), cx.clone()).await;
        assert!(!glob_out.is_error, "{}", glob_out.text);
        assert!(glob_out.text.contains("server.rs"), "{}", glob_out.text);
        assert!(glob_out.text.contains("guide.md"), "{}", glob_out.text);
        assert!(!glob_out.text.contains("secret.txt"), "{}", glob_out.text);

        let grep_out = GrepTool::new(paths.home.clone()).execute(json!({"pattern": "needle_"}), cx.clone()).await;
        assert!(!grep_out.is_error, "{}", grep_out.text);
        assert!(grep_out.text.contains("server.rs"), "{}", grep_out.text);
        assert!(grep_out.text.contains("guide.md"), "{}", grep_out.text);
        assert!(!grep_out.text.contains("secret.txt"), "{}", grep_out.text);

        let target = api.join("created.txt");
        let write_out =
            crate::tools::fs::WriteTool.execute(json!({"path": target, "content": "hello linked\n"}), cx.clone()).await;
        assert!(!write_out.is_error, "{}", write_out.text);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello linked\n");

        let edit_target = api.join("server.rs");
        let read_out = crate::tools::fs::ReadTool.execute(json!({"path": edit_target}), cx.clone()).await;
        assert!(!read_out.is_error, "{}", read_out.text);
        let edit_out = crate::tools::fs::EditTool
            .execute(json!({"path": edit_target, "old_string": "needle_api", "new_string": "needle_updated"}), cx)
            .await;
        assert!(!edit_out.is_error, "{}", edit_out.text);
        assert!(std::fs::read_to_string(&edit_target).unwrap().contains("needle_updated"));

        app.harness.shutdown();
        let _ = std::fs::remove_dir_all(&base);
    }
}
