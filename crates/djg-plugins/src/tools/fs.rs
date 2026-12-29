//! 文件系统工具：read / write / edit / ls。

use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use djg_core::{ContextRules, Tool, ToolContext, ToolDisplay, ToolImageData, ToolIntent, ToolKind, ToolOutput};
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};

use super::{display_path, opt_bool, opt_str, opt_u64, path_arg, req_str};
use crate::checkpoint::Capture;

const MAX_LINE_CHARS: usize = 2000;
const DEFAULT_LIMIT: usize = 2000;
const MAX_COUNT_BYTES: u64 = 50 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

fn image_media_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

fn read_image_file(path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path).map_err(|e| ::djg_l10n::t!("无法读取 {}：{e}", path.display(); e: e))?;
    if meta.is_dir() {
        return Err(::djg_l10n::t!("{} 是目录。请使用 ls 工具查看目录内容。", path.display()));
    }
    if !meta.is_file() {
        return Err(::djg_l10n::t!("{} 不是普通文件。", path.display()));
    }
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(::djg_l10n::t!(
            "图片 {} 过大（{} 字节，上限 {} 字节）。",
            path.display(),
            meta.len(),
            MAX_IMAGE_BYTES
        ));
    }
    let file = std::fs::File::open(path).map_err(|e| ::djg_l10n::t!("无法打开 {}：{e}", path.display(); e: e))?;
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(MAX_IMAGE_BYTES as usize));
    use std::io::Read;
    file.take(MAX_IMAGE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ::djg_l10n::t!("无法打开 {}：{e}", path.display(); e: e))?;
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(::djg_l10n::t!(
            "图片 {} 过大（{} 字节，上限 {} 字节）。",
            path.display(),
            bytes.len(),
            MAX_IMAGE_BYTES
        ));
    }
    Ok(bytes)
}

/// 文件现在的大小；不存在或读不到当作 0。
fn existing_len(path: &Path) -> usize {
    std::fs::metadata(path).map(|meta| meta.len() as usize).unwrap_or(0)
}

/// 用户开了「没有恢复点就不写」，而这次改动留不下恢复版本：返回拒绝的理由。
fn restore_point_refusal(cx: &ToolContext, forecast: djg_core::RestoreForecast) -> Option<String> {
    (!forecast.is_eligible() && cx.harness.settings().require_restore_point)
        .then(|| ::djg_l10n::t!("已开启「没有恢复点就不写」，没有写入。{why}"; why: forecast.label()))
}

fn workspace_roots(cx: &ToolContext) -> Vec<PathBuf> {
    let mut roots = vec![cx.workspace.clone()];
    roots.extend(cx.harness.linked_roots(&cx.session.meta()));
    roots
}

fn preview_allowed(cx: &ToolContext, path: &Path) -> bool {
    let Ok(target) = path.canonicalize() else { return false };
    workspace_roots(cx).iter().any(|root| root.canonicalize().is_ok_and(|ws| target.starts_with(ws)))
}

fn unified_diff(path: &str, old: &str, new: &str) -> (String, u32, u32) {
    let diff = TextDiff::from_lines(old, new);
    let mut added = 0u32;
    let mut removed = 0u32;
    for c in diff.iter_all_changes() {
        match c.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    let text = diff.unified_diff().context_radius(3).header(&format!("a/{path}"), &format!("b/{path}")).to_string();
    (text, added, removed)
}

fn clip_lines(text: &str, max: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max {
        return text.to_string();
    }
    let mut out = lines[..max].join("\n");
    out.push_str(&::djg_l10n::t!("\n… 还有 {} 行未显示", lines.len() - max));
    out
}

// ---------------------------------------------------------------- read

pub struct ReadTool;

struct ReadResult {
    text: String,
    from: usize,
    to: usize,
    total: Option<usize>,
    digest: [u8; 32],
}

fn read_window(path: &Path, offset: usize, limit: usize) -> Result<ReadResult, String> {
    let meta = std::fs::metadata(path).map_err(|e| ::djg_l10n::t!("无法读取 {}：{e}", path.display(); e: e))?;
    if meta.is_dir() {
        return Err(::djg_l10n::t!("{} 是目录。请使用 ls 工具查看目录内容。", path.display()));
    }
    if !meta.is_file() {
        return Err(::djg_l10n::t!("{} 不是普通文件。", path.display()));
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tiff" | "heic") {
        return Err(::djg_l10n::t!("{} 是图片文件（{} 字节），read 工具只能读取文本。", path.display(), meta.len()));
    }
    let mut file = File::open(path).map_err(|e| ::djg_l10n::t!("无法打开 {}：{e}", path.display(); e: e))?;
    let mut head = [0u8; 8192];
    let n = file.read(&mut head).map_err(|e| e.to_string())?;
    if head[..n].contains(&0) {
        return Err(::djg_l10n::t!("{} 看起来是二进制文件（{} 字节），无法作为文本读取。", path.display(), meta.len()));
    }
    file.rewind().map_err(|e| e.to_string())?;
    let mut digest = djg_core::tool::FileDigest::default();
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut chunk = Vec::new();
    let mut buf = Vec::new();
    let mut line_no = 0usize;
    let mut out = String::new();
    let mut to = 0usize;
    let mut read_bytes = 0u64;
    let mut total_known = true;
    loop {
        // 每个字符最多四字节。保留足够判断截断的前缀，尾部仍参与全文摘要和行数统计。
        const PREFIX: usize = (MAX_LINE_CHARS + 1) * 4;
        let show = (offset..offset.saturating_add(limit)).contains(&(line_no + 1));
        buf.clear();
        let mut has_line = false;
        let mut more_text = false;
        loop {
            chunk.clear();
            let n = reader.by_ref().take(65536).read_until(b'\n', &mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            has_line = true;
            digest.update(&chunk);
            read_bytes += n as u64;
            if show {
                let keep = n.min(PREFIX - buf.len());
                buf.extend_from_slice(&chunk[..keep]);
                more_text |= chunk[keep..].iter().any(|&b| !matches!(b, b'\r' | b'\n'));
            }
            if chunk.last() == Some(&b'\n') {
                break;
            }
        }
        if !has_line {
            break;
        }
        line_no += 1;
        if show {
            let raw = String::from_utf8_lossy(&buf);
            let line = if more_text { raw.as_ref() } else { raw.trim_end_matches(['\r', '\n']) };
            out.push_str(&format!("{line_no:>6}\t"));
            if let Some((end, _)) = line.char_indices().nth(MAX_LINE_CHARS) {
                out.push_str(&line[..end]);
                out.push_str(::djg_l10n::t!("…[行过长已截断]"));
            } else {
                out.push_str(line);
            }
            out.push('\n');
            to = line_no;
        } else if line_no >= offset.saturating_add(limit) && read_bytes > MAX_COUNT_BYTES {
            total_known = false;
            let mut tail = [0; 65536];
            loop {
                let n = reader.read(&mut tail).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                digest.update(&tail[..n]);
            }
            break;
        }
    }
    if offset > line_no.max(1) {
        return Err(::djg_l10n::t!("offset {offset} 超出文件总行数 {line_no}"; offset: offset, line_no: line_no));
    }
    Ok(ReadResult { digest: digest.finish(), text: out, from: offset, to, total: total_known.then_some(line_no) })
}

#[test]
fn 读取跨块长行仍校验全文并正确处理换行() {
    let path = std::env::temp_dir().join(djg_core::new_id());
    let text = format!("{}\r\nabc{}\nend", "🌿".repeat(65536), "\r".repeat(100000));
    std::fs::write(&path, &text).unwrap();
    let result = read_window(&path, 1, 2).unwrap();
    assert_eq!(result.total, Some(3));
    assert_eq!(
        result.text,
        format!("     1\t{}{}\n     2\tabc\n", "🌿".repeat(MAX_LINE_CHARS), ::djg_l10n::t!("…[行过长已截断]"))
    );
    let last = read_window(&path, 3, 1).unwrap();
    assert_eq!(last.text, "     3\tend\n");
    let mut digest = djg_core::tool::FileDigest::default();
    digest.update(text.as_bytes());
    assert_eq!(result.digest, digest.finish());
    assert_eq!(last.digest, result.digest);
    std::fs::remove_file(path).unwrap();
}

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn description(&self) -> String {
        "Read a text file or supported image (`png`, `jpg`, `jpeg`, `gif`, `webp`, when the model supports vision) from \
the local filesystem. Text content is returned with line numbers (`   12\\t<line>`). Use `offset` and `limit` to read \
a window of a large text file. Lines longer than 2000 characters are truncated. Other binary files cannot be read. \
You must read a file before you edit or overwrite it."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute path, or a path relative to the working directory." },
                "offset": { "type": "integer", "description": "1-based line number to start reading from (default 1)." },
                "limit": { "type": "integer", "description": "Maximum number of lines to read (default 2000)." }
            },
            "required": ["path"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        path_arg(args, workspace, None)
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let Some(raw) = opt_str(args, "path") else {
            return ToolIntent::new(::djg_l10n::t!("读取文件"));
        };
        let p = cx.resolve_path(raw);
        ToolIntent::new(::djg_l10n::t!("读取 {}", display_path(&cx.workspace, &p))).path(p)
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let raw = match req_str(&args, "path") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let path = cx.resolve_path(raw);
        if let Some(media_type) = image_media_type(&path) {
            if !cx.harness.sees_images(&cx.session.meta()) {
                return ToolOutput::err(::djg_l10n::t!(
                    "当前模型不支持查看图片，无法读取图片文件 {}。",
                    path.display()
                ));
            }
            let p = path.clone();
            let res = tokio::task::spawn_blocking(move || read_image_file(&p)).await;
            return match res {
                Ok(Ok(bytes)) => {
                    let shown = display_path(&cx.workspace, &path);
                    ToolOutput::ok(::djg_l10n::t!("已读取图片 {}（{} 字节）", shown, bytes.len()))
                        .image(ToolImageData { media_type: media_type.to_string(), bytes, width: 0, height: 0 })
                }
                Ok(Err(e)) => ToolOutput::err(e),
                Err(e) => ToolOutput::err(::djg_l10n::t!("读取失败：{e}"; e: e)),
            };
        }
        let offset = opt_u64(&args, "offset").unwrap_or(1).max(1) as usize;
        let limit = opt_u64(&args, "limit").unwrap_or(DEFAULT_LIMIT as u64).clamp(1, 20_000) as usize;
        let p = path.clone();
        let res = tokio::task::spawn_blocking(move || read_window(&p, offset, limit)).await;
        let res = match res {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(::djg_l10n::t!("读取失败：{e}"; e: e)),
        };
        match res {
            Err(e) => ToolOutput::err(e),
            Ok(r) => {
                cx.observer.record_digest(&path, r.digest);
                let shown = display_path(&cx.workspace, &path);
                if r.to == 0 {
                    return ToolOutput::ok(::djg_l10n::t!("(文件为空，或所选范围内没有内容)")).display(
                        ToolDisplay::FileRead {
                            path: shown,
                            from_line: 0,
                            to_line: 0,
                            total_lines: r.total.unwrap_or(0) as u32,
                        },
                    );
                }
                let mut text = r.text;
                match r.total {
                    Some(total) if r.to < total => text.push_str(&::djg_l10n::t!(
                        "\n[显示第 {}–{} 行，共 {} 行；用 offset={} 继续读取]",
                        r.from,
                        r.to,
                        total,
                        r.to + 1
                    )),
                    None => text.push_str(&::djg_l10n::t!(
                        "\n[显示第 {}–{} 行；文件很大，后面还有内容，用 offset={} 继续读取]",
                        r.from,
                        r.to,
                        r.to + 1
                    )),
                    _ => {}
                }
                ToolOutput::ok(text).display(ToolDisplay::FileRead {
                    path: shown,
                    from_line: r.from as u32,
                    to_line: r.to as u32,
                    total_lines: r.total.unwrap_or(r.to) as u32,
                })
            }
        }
    }
}

/// 仅按当前会话生成的编号读取文本附件，不向普通 read 开放会话目录。
pub struct ReadOutputTool;

fn output_slice(dir: &Path, id: &str, offset: usize, limit: usize) -> Result<String, String> {
    let invalid = || ::djg_l10n::t!("找不到本会话的工具输出。").to_string();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || !dir.symlink_metadata().is_ok_and(|m| m.is_dir())
    {
        return Err(invalid());
    }
    let path = dir.join(format!("{id}.txt"));
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Err(invalid());
    }
    let text = std::fs::read_to_string(path).map_err(|_| invalid())?;
    let mut chars = text.chars().skip(offset);
    let mut result = chars.by_ref().take(limit).collect::<String>();
    if chars.next().is_some() {
        result.push_str(&::djg_l10n::t!("\n[使用 offset={} 继续读取]", offset.saturating_add(limit)));
    }
    Ok(result)
}

#[async_trait]
impl Tool for ReadOutputTool {
    fn name(&self) -> &str {
        "read_output"
    }
    fn description(&self) -> String {
        "Read a slice of a truncated tool result in this session by output_id. offset and limit count Unicode characters, starting at zero.".into()
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    fn parameters(&self) -> Value {
        json!({"type":"object","properties":{"output_id":{"type":"string"},"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":20000}},"required":["output_id"]})
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let id = opt_str(&args, "output_id").unwrap_or_default().to_string();
        match cx.harness.can_read_output(&cx.session, &id) {
            Ok(true) => {}
            Ok(false) | Err(_) => return ToolOutput::err(::djg_l10n::t!("当前上下文规则不允许读取这个工具输出。")),
        }
        let offset = opt_u64(&args, "offset").unwrap_or(0) as usize;
        let limit = (opt_u64(&args, "limit").unwrap_or(8000).clamp(1, 20000) as usize)
            .min(cx.harness.tool_output_chars(&cx.session).saturating_sub(128).max(1));
        let dir = cx.session.artifact_dir();
        match tokio::task::spawn_blocking(move || output_slice(&dir, &id, offset, limit)).await {
            Ok(Ok(text)) => ToolOutput::ok(text),
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(e.to_string()),
        }
    }
}

#[test]
fn 只按本会话编号分段读取工具输出() {
    let dir = std::env::temp_dir().join(djg_core::new_id());
    std::fs::create_dir(&dir).unwrap();
    let id = djg_core::new_id();
    std::fs::write(dir.join(format!("{id}.txt")), "é🌿xy").unwrap();
    assert_eq!(output_slice(&dir, &id, 2, 2).unwrap(), "xy");
    assert!(output_slice(&dir, "../other", 0, 5).is_err());
    assert!(output_slice(&dir, &djg_core::new_id(), 0, 5).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

// ---------------------------------------------------------------- write

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn description(&self) -> String {
        "Create a new file or completely overwrite an existing one. If the file already exists you must have read it \
first in this session. Prefer `edit` for changing existing files; use `write` for new files or full rewrites. \
Parent directories are created automatically."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute path, or a path relative to the working directory." },
                "content": { "type": "string", "description": "The full content of the file." }
            },
            "required": ["path", "content"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        path_arg(args, workspace, None)
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let Some(raw) = opt_str(args, "path") else {
            return ToolIntent::new(::djg_l10n::t!("写入文件"));
        };
        let p = cx.resolve_path(raw);
        let shown = display_path(&cx.workspace, &p);
        let new = args.get("content").and_then(Value::as_str).unwrap_or("");
        let forecast =
            crate::checkpoint::forecast_in(&cx.session, &workspace_roots(cx), &p, existing_len(&p), new.len());
        let old = if preview_allowed(cx, &p) {
            cx.observer.read_for_edit(&p).ok()
        } else {
            return ToolIntent::new(::djg_l10n::t!("写入 {shown}"; shown: shown)).path(p).restore(forecast);
        };
        let verb = if old.is_some() { ::djg_l10n::t!("覆盖") } else { ::djg_l10n::t!("创建") };
        let (diff, _, _) = unified_diff(&shown, old.as_deref().unwrap_or(""), new);
        ToolIntent::new(format!("{verb} {shown}")).path(p).detail(diff).restore(forecast)
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let raw = match req_str(&args, "path") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let Some(content) = args.get("content").and_then(Value::as_str) else {
            return ToolOutput::err(::djg_l10n::t!("缺少必填参数 `content`（字符串）"));
        };
        let path = cx.resolve_path(raw);
        let existed = match path.try_exists() {
            Ok(exists) => exists,
            Err(e) => return ToolOutput::err(e.to_string()),
        };
        let old = if existed {
            match cx.observer.read_for_edit(&path) {
                Ok(text) => text,
                Err(e) => return ToolOutput::err(e),
            }
        } else {
            String::new()
        };
        // 要求有恢复点的话，建目录之前就先核对，拒绝时不留下任何痕迹
        let roots = workspace_roots(&cx);
        let forecast = crate::checkpoint::forecast_in(&cx.session, &roots, &path, old.len(), content.len());
        if let Some(refusal) = restore_point_refusal(&cx, forecast) {
            return ToolOutput::err(refusal);
        }
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return ToolOutput::err(::djg_l10n::t!("无法创建目录 {}：{e}", parent.display(); e: e));
        }
        let checkpoint_id = djg_core::new_id();
        let checkpoint = match crate::checkpoint::capture_in(
            &cx.session,
            &roots,
            &checkpoint_id,
            &path,
            existed.then_some(old.as_str()),
            content,
        ) {
            Ok(saved) => saved,
            Err(e) => return ToolOutput::err(::djg_l10n::t!("无法保存文件修改前的版本，已停止写入：{e}"; e: e)),
        };
        if let Capture::Skipped(why) = checkpoint
            && let Some(refusal) = restore_point_refusal(&cx, why)
        {
            return ToolOutput::err(refusal);
        }
        if let Err(e) = djg_core::tool::save_file(&path, existed.then_some(old.as_bytes()), content.as_bytes()) {
            return ToolOutput::err(::djg_l10n::t!("写入 {} 失败：{e}", path.display(); e: e));
        }
        cx.observer.record_content(&path, content.as_bytes());
        let shown = display_path(&cx.workspace, &path);
        let (diff, added, removed) = unified_diff(&shown, &old, content);
        let lines = content.lines().count();
        let verb = if existed { ::djg_l10n::t!("已覆盖") } else { ::djg_l10n::t!("已创建") };
        ToolOutput::ok(::djg_l10n::t!("{verb} {shown}（{lines} 行）"; verb: verb, shown: shown, lines: lines)).display(
            ToolDisplay::Diff {
                path: shown,
                diff: clip_lines(&diff, 400),
                added,
                removed,
                checkpoint: checkpoint.saved().then_some(checkpoint_id),
                unprotected: checkpoint.reason(),
            },
        )
    }
}

// ---------------------------------------------------------------- edit

pub struct EditTool;

fn not_found_hint(content: &str, old: &str) -> String {
    let first = old.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let mut msg = String::from(::djg_l10n::t!(
        "没有在文件中找到 old_string。请重新 read 文件，并逐字复制要替换的内容（注意缩进、空格和换行）。"
    ));
    if !first.is_empty() {
        let hits: Vec<(usize, &str)> =
            content.lines().enumerate().filter(|(_, l)| l.trim() == first || l.contains(first)).take(3).collect();
        if !hits.is_empty() {
            msg.push_str(::djg_l10n::t!("\n与 old_string 首行相近的位置："));
            for (i, l) in hits {
                let shown: String = l.chars().take(160).collect();
                msg.push_str(&::djg_l10n::t!("\n  第 {} 行: {}", i + 1, shown));
            }
        }
    }
    msg
}

/// 返回 (新内容, 替换次数, 首个改动所在行号)。
fn apply_edit(content: &str, old: &str, new: &str, replace_all: bool) -> Result<(String, usize, usize), String> {
    if old.is_empty() {
        return Err(::djg_l10n::t!("old_string 不能为空；要创建新文件请使用 write 工具。").to_string());
    }
    if old == new {
        return Err(::djg_l10n::t!("old_string 与 new_string 完全相同，无需修改。").to_string());
    }
    let crlf = content.contains("\r\n") && !old.contains("\r\n");
    let (old_n, new_n) =
        if crlf { (old.replace('\n', "\r\n"), new.replace('\n', "\r\n")) } else { (old.to_string(), new.to_string()) };
    let count = content.matches(&old_n).count();
    if count == 0 {
        return Err(not_found_hint(content, old));
    }
    if count > 1 && !replace_all {
        return Err(
            ::djg_l10n::t!("old_string 在文件中出现了 {count} 次。请带上更多上下文使其唯一，或设置 replace_all=true 替换全部。"; count: count),
        );
    }
    let first_idx = content.find(&old_n).unwrap_or(0);
    let first_line = content[..first_idx].matches('\n').count() + 1;
    let new_content = if replace_all { content.replace(&old_n, &new_n) } else { content.replacen(&old_n, &new_n, 1) };
    Ok((new_content, if replace_all { count } else { 1 }, first_line))
}

fn snippet(content: &str, around_line: usize, radius: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let from = around_line.saturating_sub(radius + 1);
    let to = (around_line + radius + 6).min(lines.len());
    lines[from..to]
        .iter()
        .enumerate()
        .map(|(i, l)| format!("{:>6}\t{}", from + i + 1, l))
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn description(&self) -> String {
        "Replace an exact string in an existing file. `old_string` must match the file content exactly \
(including indentation and line breaks) and be unique in the file; otherwise include more surrounding context, \
or set `replace_all` to replace every occurrence. You must read the file first. To create a new file use `write`."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Absolute path, or a path relative to the working directory." },
                "old_string": { "type": "string", "description": "The exact text to replace." },
                "new_string": { "type": "string", "description": "The text to replace it with (must differ from old_string)." },
                "replace_all": { "type": "boolean", "description": "Replace every occurrence instead of requiring a unique match (default false)." }
            },
            "required": ["path", "old_string", "new_string"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        path_arg(args, workspace, None)
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let Some(raw) = opt_str(args, "path") else {
            return ToolIntent::new(::djg_l10n::t!("编辑文件"));
        };
        let p = cx.resolve_path(raw);
        let shown = display_path(&cx.workspace, &p);
        let (old_len, new_len) = (
            args.get("old_string").and_then(Value::as_str).map_or(0, str::len),
            args.get("new_string").and_then(Value::as_str).map_or(0, str::len),
        );
        let before = existing_len(&p);
        let forecast = crate::checkpoint::forecast_in(
            &cx.session,
            &workspace_roots(cx),
            &p,
            before,
            (before + new_len).saturating_sub(old_len),
        );
        let mut intent =
            ToolIntent::new(::djg_l10n::t!("编辑 {shown}"; shown: shown)).path(p.clone()).restore(forecast);
        if preview_allowed(cx, &p)
            && let (Ok(content), Some(old), Some(new)) = (
                cx.observer.read_for_edit(&p),
                args.get("old_string").and_then(Value::as_str),
                args.get("new_string").and_then(Value::as_str),
            )
            && let Ok((updated, _, _)) = apply_edit(&content, old, new, opt_bool(args, "replace_all").unwrap_or(false))
        {
            let (diff, _, _) = unified_diff(&shown, &content, &updated);
            intent = intent.detail(diff);
        }
        intent
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let raw = match req_str(&args, "path") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let (old, new) =
            match (args.get("old_string").and_then(Value::as_str), args.get("new_string").and_then(Value::as_str)) {
                (Some(o), Some(n)) => (o, n),
                _ => return ToolOutput::err(::djg_l10n::t!("缺少必填参数 `old_string` / `new_string`（字符串）")),
            };
        let replace_all = opt_bool(&args, "replace_all").unwrap_or(false);
        let path = cx.resolve_path(raw);
        if !path.exists() {
            return ToolOutput::err(::djg_l10n::t!("文件 {} 不存在。创建新文件请使用 write 工具。", path.display()));
        }
        let content = match cx.observer.read_for_edit(&path) {
            Ok(text) => text,
            Err(e) => return ToolOutput::err(e),
        };
        let (updated, count, first_line) = match apply_edit(&content, old, new, replace_all) {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(e),
        };
        let checkpoint_id = djg_core::new_id();
        let roots = workspace_roots(&cx);
        let checkpoint = match crate::checkpoint::capture_in(
            &cx.session,
            &roots,
            &checkpoint_id,
            &path,
            Some(content.as_str()),
            &updated,
        ) {
            Ok(saved) => saved,
            Err(e) => return ToolOutput::err(::djg_l10n::t!("无法保存文件修改前的版本，已停止写入：{e}"; e: e)),
        };
        if let Capture::Skipped(why) = checkpoint
            && let Some(refusal) = restore_point_refusal(&cx, why)
        {
            return ToolOutput::err(refusal);
        }
        if let Err(e) = djg_core::tool::save_file(&path, Some(content.as_bytes()), updated.as_bytes()) {
            return ToolOutput::err(::djg_l10n::t!("写入 {} 失败：{e}", path.display(); e: e));
        }
        cx.observer.record_content(&path, updated.as_bytes());
        let shown = display_path(&cx.workspace, &path);
        let (diff, added, removed) = unified_diff(&shown, &content, &updated);
        ToolOutput::ok(::djg_l10n::t!("已编辑 {shown}（替换 {count} 处）。修改后的片段：\n{}",
            snippet(&updated, first_line, 3)
        ; shown: shown, count: count))
        .display(ToolDisplay::Diff {
            path: shown,
            diff: clip_lines(&diff, 400),
            added,
            removed,
            checkpoint: checkpoint.saved().then_some(checkpoint_id),
            unprotected: checkpoint.reason(),
        })
    }
}

// ---------------------------------------------------------------- ls

pub struct LsTool {
    app_home: PathBuf,
}

impl LsTool {
    pub fn new(app_home: PathBuf) -> Self {
        Self { app_home }
    }
}

impl Default for LsTool {
    fn default() -> Self {
        Self { app_home: crate::AppPaths::discover().home }
    }
}

fn human_size(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{n} B") } else { format!("{v:.1} {}", UNITS[i]) }
}

fn list_dir(
    root: &Path,
    depth: usize,
    rules: Arc<ContextRules>,
    protected: Vec<PathBuf>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(String, usize), String> {
    let meta = std::fs::metadata(root).map_err(|e| ::djg_l10n::t!("无法访问 {}：{e}", root.display(); e: e))?;
    if !meta.is_dir() {
        return Ok((::djg_l10n::t!("{}（文件，{}）", root.display(), human_size(meta.len())), 1));
    }
    let protected: Vec<PathBuf> = protected.into_iter().map(|p| crate::sandbox::canonical_lossy(&p)).collect();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .max_depth(Some(depth))
        .filter_entry(move |e| {
            let n = e.file_name();
            // 被用户排除的路径与敏感目录连名字都不让模型看到
            let norm = crate::sandbox::canonical_lossy(e.path());
            n != ".git"
                && n != "node_modules"
                && n != ".DS_Store"
                && !protected.iter().any(|p| crate::sandbox::path_starts_with(&norm, p))
                && !rules.path_excluded_lexical(e.path())
        })
        .sort_by_file_name(|a, b| a.cmp(b))
        .build();
    let mut out = String::new();
    let mut count = 0usize;
    let mut total = 0usize;
    let mut capped = false;
    const MAX_SCAN: usize = 5_000;
    for entry in walker.flatten() {
        if cancel.is_cancelled() {
            return Err(::djg_l10n::t!("任务已中断。").into());
        }
        if entry.depth() == 0 {
            continue;
        }
        total += 1;
        if total > MAX_SCAN {
            capped = true;
            break;
        }
        if count >= 500 {
            continue;
        }
        count += 1;
        let indent = "  ".repeat(entry.depth() - 1);
        let name = entry.file_name().to_string_lossy();
        let is_dir = entry.file_type().is_some_and(|t| t.is_dir());
        if is_dir {
            out.push_str(&format!("{indent}{name}/\n"));
        } else {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            out.push_str(&format!("{indent}{name}  ({})\n", human_size(size)));
        }
    }
    if capped || total > count {
        out.push_str(&::djg_l10n::t!("[... 还有 {} 项未显示]\n", total - count));
    }
    if out.is_empty() {
        out.push_str(::djg_l10n::t!("(空目录)\n"));
    }
    Ok((out, total))
}

#[async_trait]
impl Tool for LsTool {
    fn name(&self) -> &str {
        "ls"
    }

    fn description(&self) -> String {
        "List the entries of a directory (respects .gitignore). `depth` controls how many levels are shown \
(default 1, maximum 4). Directories end with `/`."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Directory to list (default: the working directory)." },
                "depth": { "type": "integer", "description": "How many levels to show, 1-4 (default 1)." }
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
        path_arg(args, workspace, Some(workspace))
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let p = opt_str(args, "path").map(|r| cx.resolve_path(r)).unwrap_or_else(|| cx.workspace.clone());
        ToolIntent::new(::djg_l10n::t!("列出 {}", display_path(&cx.workspace, &p))).path(p)
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let root: PathBuf = opt_str(&args, "path").map(|r| cx.resolve_path(r)).unwrap_or_else(|| cx.workspace.clone());
        let depth = opt_u64(&args, "depth").unwrap_or(1).clamp(1, 4) as usize;
        let rules = match cx.context_rules() {
            Ok(rules) => rules,
            Err(reason) => return ToolOutput::err(reason),
        };
        let r = root.clone();
        let cancel = cx.cancel.clone();
        let protected = crate::sandbox::sensitive_paths(&self.app_home);
        let res = tokio::task::spawn_blocking(move || list_dir(&r, depth, rules, protected, &cancel)).await;
        match res {
            Ok(Ok((text, total))) => {
                let shown = display_path(&cx.workspace, &root);
                let preview: Vec<String> = text.lines().take(40).map(str::to_string).collect();
                ToolOutput::ok(format!("{shown}:\n{text}")).display(ToolDisplay::Matches {
                    summary: ::djg_l10n::t!("{shown}（{total} 项）"; shown: shown, total: total),
                    lines: preview,
                })
            }
            Ok(Err(e)) => ToolOutput::err(e),
            Err(e) => ToolOutput::err(::djg_l10n::t!("列目录失败：{e}"; e: e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use djg_core::{Harness, RuntimeSettings, Tool, ToolContext, ToolDisplay};
    use serde_json::json;

    use super::{EditTool, WriteTool};

    fn context(strict: bool, workspace: &std::path::Path) -> ToolContext {
        let harness = Harness::builder(tokio::runtime::Handle::current())
            .settings(move || RuntimeSettings { require_restore_point: strict, ..Default::default() })
            .build();
        ToolContext {
            harness: harness.clone(),
            session: harness.new_session(workspace.to_owned()).unwrap(),
            workspace: workspace.to_owned(),
            call_id: "test".into(),
            depth: 0,
            root_run_id: None,
            cancel: Default::default(),
            observer: Arc::default(),
        }
    }

    fn checkpoint_of(output: &djg_core::ToolOutput) -> (Option<String>, Option<djg_core::RestoreForecast>) {
        match &output.display {
            Some(ToolDisplay::Diff { checkpoint, unprotected, .. }) => (checkpoint.clone(), *unprotected),
            other => panic!("expected a diff display, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn 默认照常写入并说明没留恢复版本_严格模式下拒绝且不留痕迹() {
        let workspace = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(&workspace).unwrap();
        let outside = std::env::temp_dir().join(format!("{}-outside.txt", djg_core::new_id()));

        // 默认：工作区之外照常写，结果卡片记下为什么没有恢复版本
        let cx = context(false, &workspace);
        let output = WriteTool.execute(json!({"path": outside, "content": "hello"}), cx).await;
        assert!(!output.is_error, "{output:?}");
        assert_eq!(checkpoint_of(&output), (None, Some(djg_core::RestoreForecast::Outside)));
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "hello");
        std::fs::remove_file(&outside).unwrap();

        // 严格模式：同样的写入被拒绝，文件和新目录都没有出现
        let cx = context(true, &workspace);
        let output = WriteTool.execute(json!({"path": outside, "content": "hello"}), cx).await;
        assert!(output.is_error);
        assert!(!outside.exists());
        let nested = outside.with_file_name(format!("{}-dir", djg_core::new_id())).join("a.txt");
        let cx = context(true, &workspace);
        let output = WriteTool.execute(json!({"path": nested, "content": "hello"}), cx).await;
        assert!(output.is_error);
        assert!(!nested.parent().unwrap().exists(), "a refused write must not create directories");

        // 工作区里的改动照常保存恢复版本，严格模式也放行；edit 同理
        let file = workspace.join("a.txt");
        let cx = context(true, &workspace);
        let output = WriteTool.execute(json!({"path": file, "content": "one"}), cx).await;
        assert!(!output.is_error, "{output:?}");
        assert!(checkpoint_of(&output).0.is_some());
        let cx = context(true, &workspace);
        cx.observer.record_content(&file, b"one");
        let output = EditTool.execute(json!({"path": file, "old_string": "one", "new_string": "two"}), cx).await;
        assert!(!output.is_error, "{output:?}");
        assert!(checkpoint_of(&output).0.is_some());
        std::fs::remove_dir_all(workspace).ok();
    }
}
