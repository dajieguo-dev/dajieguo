use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use djg_core::{HarnessBuilder, RestoreForecast, Tool, ToolContext, ToolIntent, ToolKind, ToolOutput};
use serde_json::{Value, json};

use super::{
    DEFAULT_RETURN_CHARS, atomic_write_checked, diff_output, office_tools_enabled, paginate_chars,
    prepare_target_write, read_document_bytes, sheets, tool_paths, word_ppt,
};
use crate::config::ConfigStore;
use crate::tools::{display_path, opt_bool, opt_str, opt_u64, req_str};

const PREVIEW_CHARS: usize = 30_000;

pub(crate) fn register(b: &mut HarnessBuilder, config: Arc<ConfigStore>) {
    b.tool(Arc::new(OfficeReadTool::new(config.clone())));
    b.tool(Arc::new(OfficeWriteTool::new(config.clone())));
    b.tool(Arc::new(OfficeEditTool::new(config.clone())));
    b.tool(Arc::new(OfficeConvertTool::new(config)));
}

fn ext_of(path: &Path) -> String {
    path.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default()
}

fn is_sheet_ext(ext: &str) -> bool {
    matches!(ext, "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" | "csv" | "tsv")
}

fn clip_preview(text: String) -> String {
    if text.chars().count() <= PREVIEW_CHARS { text } else { text.chars().take(PREVIEW_CHARS).collect() }
}

fn preview_bytes(ext: &str, bytes: &[u8]) -> String {
    let fake_path = PathBuf::from(format!("preview.{ext}"));
    let extracted = if is_sheet_ext(ext) {
        sheets::read_spreadsheet(
            &fake_path,
            bytes,
            &sheets::SheetReadOptions { sheet: None, range: None, include_formulas: true },
            "markdown",
        )
    } else {
        word_ppt::extract_document(&fake_path, bytes, "markdown")
    };
    extracted.map(clip_preview).unwrap_or_else(|e| ::djg_l10n::t!("（预览摘要不可用：{}）", e))
}

fn permission_paths(cx: &ToolContext, source: &Path, target: &Path) -> Vec<PathBuf> {
    let ws = cx.workspace.canonicalize().unwrap_or_else(|_| cx.workspace.clone());
    let source_outside = source.canonicalize().map_or(true, |p| !p.starts_with(&ws));
    let mut paths = vec![target.to_path_buf()];
    // intent.paths 对编辑类工具代表写入路径：只在无人值守时附带越界源路径，供策略拒绝越界读取。
    if cx.unattended() && source_outside && source != target {
        paths.push(source.to_path_buf());
    }
    paths
}

fn require_only_fields(input_ext: &str, has_replacements: bool, has_cells: bool) -> Result<(), String> {
    match input_ext {
        "docx" | "pptx" => {
            if has_cells {
                return Err(::djg_l10n::t!("Word/PPT 文档请使用 replacements 参数，不使用 cells。").to_string());
            }
            if !has_replacements {
                return Err(::djg_l10n::t!("缺少 replacements：请给出 {{find, replace}} 替换列表。").to_string());
            }
        }
        "xlsx" | "csv" | "tsv" => {
            if has_replacements {
                return Err(::djg_l10n::t!("表格文件请使用 cells 参数修改单元格，不使用 replacements。").to_string());
            }
            if !has_cells {
                return Err(::djg_l10n::t!("缺少 cells：请给出 {{sheet, cell, value}} 修改列表。").to_string());
            }
        }
        _ => {
            return Err(::djg_l10n::t!(
                "不支持原地编辑 .{}；支持 .docx、.pptx、.xlsx、.csv、.tsv。可先转换格式。",
                input_ext
            ));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- office_read

struct OfficeReadTool {
    config: Arc<ConfigStore>,
}

impl OfficeReadTool {
    fn new(config: Arc<ConfigStore>) -> Self {
        Self { config }
    }
}

const MAX_SELECTED_PDF_PAGES: usize = 2000;

/// 解析 PDF 页码选择（如 `"3"`、`"1-5"`、`"1-3,8"`），返回去重升序的 1 起始页码；空串表示全部页。
fn parse_page_selection(spec: &str, total_pages: usize) -> Result<Vec<usize>, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok((1..=total_pages).collect());
    }
    let parse_num = |raw: &str| -> Result<usize, String> {
        let s = raw.trim();
        if s.is_empty() || !s.chars().all(|c| c.is_ascii_digit()) {
            return Err(::djg_l10n::t!("PDF 页码「{}」无效：须为正整数，格式如 3、1-5 或 1-3,8。", s));
        }
        s.parse::<usize>().map_err(|_| ::djg_l10n::t!("PDF 页码「{}」数值过大，超出有效范围。", s))
    };
    let mut pages = std::collections::BTreeSet::new();
    for part in spec.split(',') {
        let item = part.trim();
        if item.contains('-') {
            let Some((left, right)) = item.split_once('-') else { unreachable!() };
            if right.contains('-') {
                return Err(::djg_l10n::t!("PDF 页码区间「{}」格式无效，应为 a-b（如 1-5）。", item));
            }
            let a = parse_num(left)?;
            let b = parse_num(right)?;
            if a == 0 || b == 0 {
                return Err(::djg_l10n::t!("PDF 页码从 1 开始，不能选择第 0 页（共 {} 页）。", total_pages));
            }
            if a > b {
                return Err(::djg_l10n::t!("PDF 页码区间「{}」倒序无效：起始页 {} 不能大于结束页 {}。", item, a, b));
            }
            if b > total_pages {
                return Err(::djg_l10n::t!("PDF 共 {} 页，第 {} 页超出范围（区间 {}-{}）。", total_pages, b, a, b));
            }
            for n in a..=b {
                pages.insert(n);
            }
        } else {
            let n = parse_num(item)?;
            if n == 0 {
                return Err(::djg_l10n::t!("PDF 页码从 1 开始，不能选择第 0 页（共 {} 页）。", total_pages));
            }
            if n > total_pages {
                return Err(::djg_l10n::t!("PDF 共 {} 页，第 {} 页超出范围", total_pages, n));
            }
            pages.insert(n);
        }
        if pages.len() > MAX_SELECTED_PDF_PAGES {
            return Err(::djg_l10n::t!("一次最多选择 {} 页，请缩小 pages 范围分批读取。", MAX_SELECTED_PDF_PAGES));
        }
    }
    Ok(pages.into_iter().collect())
}

/// 从已读入内存的同一份 PDF 字节按页提取文本并加上页码标记；返回 (正文, 页数说明)。
fn extract_pdf_by_pages(bytes: &[u8], pages_spec: Option<&str>, format: &str) -> Result<(String, String), String> {
    let page_texts =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| pdf_extract::extract_text_from_mem_by_pages(bytes)))
            .map_err(|_| ::djg_l10n::t!("解析 PDF 文件失败（文件可能已损坏或受密码保护）").to_string())?
            .map_err(|e| ::djg_l10n::t!("解析 PDF 文件失败（文件可能已损坏或受密码保护）：{e}"; e: e))?;
    let total_pages = page_texts.len();
    let selected = match pages_spec {
        Some(spec) => parse_page_selection(spec, total_pages)?,
        None => (1..=total_pages).collect(),
    };
    let mut full = String::new();
    for (idx, page_no) in selected.iter().enumerate() {
        if idx > 0 {
            full.push_str("\n\n\n");
        }
        let text = page_texts.get(*page_no - 1).map(|s| s.trim()).unwrap_or("");
        let body: &str = if text.is_empty() { ::djg_l10n::t!("（本页未提取到文字）") } else { text };
        full.push_str(&::djg_l10n::t!("## 第 {} 页", page_no));
        full.push_str("\n\n");
        full.push_str(body);
    }
    let full = if format == "html" {
        let escaped = full
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;");
        format!("<pre>{escaped}</pre>")
    } else {
        full
    };
    let info = if selected.is_empty() {
        ::djg_l10n::t!("PDF 共 {} 页，本次选中 0 页。", total_pages)
    } else {
        let mut nums = selected.iter().take(20).map(usize::to_string).collect::<Vec<_>>().join(", ");
        if selected.len() > 20 {
            nums.push_str(", ...");
        }
        ::djg_l10n::t!("PDF 共 {} 页，本次选中 {} 页（页码：{}）", total_pages, selected.len(), nums)
    };
    Ok((full, info))
}

#[async_trait]
impl Tool for OfficeReadTool {
    fn name(&self) -> &str {
        "office_read"
    }

    fn description(&self) -> String {
        "Read Office documents, spreadsheets, CSV and PDF text natively without external programs. Supports \
         .docx/.doc/.pptx/.ppt (markdown/text/html), spreadsheets .xlsx/.xlsm/.xlsb/.xls/.ods (markdown/tsv/json, sheet and A1 \
         range selection, formulas), .csv/.tsv and .pdf (text). For PDF only, optional `pages` selects pages (e.g. \"3\", \
         \"1-5\" or \"1-3,8\"); PDF output includes page-number headings, and by default reads all pages first. Long output \
         is then paginated by character offset/max_chars: use the returned next offset to continue. Reading also authorizes \
         a later overwrite of this exact file version."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Document path, absolute or relative to the working directory." },
                "format": { "type": "string", "enum": ["markdown", "text", "html", "tsv", "json"], "description": "Output format. Default markdown (documents use markdown/text/html; spreadsheets use markdown/tsv/json)." },
                "sheet": { "type": "string", "description": "Spreadsheet worksheet name; omit to read all sheets." },
                "range": { "type": "string", "description": "Spreadsheet A1 range such as B2:D10 or single cell A1." },
                "pages": { "type": "string", "description": "PDF only: pages to read, such as \"3\", \"1-5\" or \"1-3,8\" (omit for all pages). Output carries page-number headings and still paginates by offset/max_chars. For documents use offset, for sheets use sheet/range." },
                "include_formulas": { "type": "boolean", "description": "Include spreadsheet formulas alongside cached values (default true)." },
                "offset": { "type": "integer", "minimum": 0, "description": "Character offset to start from (default 0)." },
                "max_chars": { "type": "integer", "minimum": 1000, "maximum": 60000, "description": "Maximum characters per page (default 24000, max 60000)." }
            },
            "required": ["path"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }

    fn available(&self) -> bool {
        office_tools_enabled(&self.config)
    }

    fn concurrency_safe(&self) -> bool {
        true
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        tool_paths(args, workspace, &["path"])
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let Some(raw) = opt_str(args, "path") else {
            return ToolIntent::new(::djg_l10n::t!("读取办公文档"));
        };
        let p = cx.resolve_path(raw);
        ToolIntent::new(::djg_l10n::t!("读取文档 {}", display_path(&cx.workspace, &p))).path(p)
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let raw = match req_str(&args, "path") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let path = cx.resolve_path(raw);
        let shown = display_path(&cx.workspace, &path);
        let format = opt_str(&args, "format").unwrap_or("markdown").to_ascii_lowercase();
        let offset = opt_u64(&args, "offset").unwrap_or(0) as usize;
        let max_chars = opt_u64(&args, "max_chars").unwrap_or(DEFAULT_RETURN_CHARS as u64) as usize;
        let opts = sheets::SheetReadOptions {
            sheet: opt_str(&args, "sheet").map(str::to_owned),
            range: opt_str(&args, "range").map(str::to_owned),
            include_formulas: opt_bool(&args, "include_formulas").unwrap_or(true),
        };
        let pages_spec = opt_str(&args, "pages").map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
        let cancel = cx.cancel.clone();
        let read_path = path.clone();
        let result = tokio::task::spawn_blocking(move || {
            let path = read_path;
            if cancel.is_cancelled() {
                return Err(::djg_l10n::t!("读取已取消").to_string());
            }
            let ext = ext_of(&path);
            if ext != "pdf" && pages_spec.is_some() {
                return Err(::djg_l10n::t!(
                    "pages 参数仅用于 PDF 文件；文档请用 offset/max_chars，表格请用 sheet/range。"
                )
                .to_string());
            }
            let bytes = read_document_bytes(&path)?;
            let mut pdf_info: Option<String> = None;
            let full = if is_sheet_ext(&ext) {
                if !matches!(format.as_str(), "markdown" | "tsv" | "json") {
                    return Err(::djg_l10n::t!("表格文件 format 只支持 markdown、tsv 或 json。").to_string());
                }
                sheets::read_spreadsheet(&path, &bytes, &opts, &format)?
            } else if ext == "pdf" {
                if !matches!(format.as_str(), "markdown" | "text" | "html") {
                    return Err(::djg_l10n::t!("文档 format 只支持 markdown、text 或 html。").to_string());
                }
                let (text, info) = extract_pdf_by_pages(&bytes, pages_spec.as_deref(), &format)?;
                pdf_info = Some(info);
                text
            } else if matches!(ext.as_str(), "docx" | "doc" | "pptx" | "ppt") {
                if !matches!(format.as_str(), "markdown" | "text" | "html") {
                    return Err(::djg_l10n::t!("文档 format 只支持 markdown、text 或 html。").to_string());
                }
                word_ppt::extract_document(&path, &bytes, &format)?
            } else if matches!(ext.as_str(), "odt" | "odp") {
                crate::file_parse::parse_file(&path).map(|p| p.text)?
            } else {
                return Err(::djg_l10n::t!(
                    "暂不支持用 office_read 读取 .{}；支持 Word、Excel、PPT、PDF、CSV 和 ODT/ODP。",
                    ext
                ));
            };
            Ok::<_, String>((bytes, full, pdf_info))
        })
        .await;

        let (bytes, full, pdf_info) = match result {
            Ok(Ok(value)) => value,
            Ok(Err(e)) => return ToolOutput::err(e),
            Err(e) => return ToolOutput::err(::djg_l10n::t!("文档读取任务中断：{e}"; e: e)),
        };
        cx.observer.record_content(&path, &bytes);
        if cx.cancel.is_cancelled() {
            return ToolOutput::err(::djg_l10n::t!("读取已取消").to_string());
        }
        if full.trim().is_empty() {
            return ToolOutput::ok(::djg_l10n::t!(
                "已读取 {}，但没有提取到文字。扫描版 PDF 或纯图片幻灯片可能没有文字层，请说明这一情况，不要编造内容。",
                shown
            ));
        }
        let total = full.chars().count();
        let (page, start, end, more) = paginate_chars(&full, offset, max_chars);
        let mut header = ::djg_l10n::t!("文件：{}；字符 {}..{} / 共 {} 字符", shown, start, end, total);
        if let Some(info) = pdf_info {
            header.push('\n');
            header.push_str(&info);
        }
        if more {
            header.push('\n');
            header.push_str(&::djg_l10n::t!("（还有后续内容：下次调用请传 offset={} 继续读取。）", end));
        }
        ToolOutput::ok(format!("{header}\n\n{page}"))
    }
}

// ---------------------------------------------------------------- office_write

struct OfficeWriteTool {
    config: Arc<ConfigStore>,
}

impl OfficeWriteTool {
    fn new(config: Arc<ConfigStore>) -> Self {
        Self { config }
    }
}

fn sheet_input_schema() -> Value {
    json!({
        "type": "array",
        "description": "Structured sheets for .xlsx (or single-sheet .csv). Cell values: string, number, boolean, null, {\"text\":\"...\"}, or {\"formula\":\"SUM(B2:B10)\", \"value\":123}. Plain strings starting with '=' stay text.",
        "items": {
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "rows": { "type": "array", "items": { "type": "array", "items": {} } },
                "column_widths": { "type": "array", "items": { "type": "number" } },
                "header_rows": { "type": "integer", "minimum": 0 }
            },
            "required": ["name", "rows"]
        }
    })
}

#[async_trait]
impl Tool for OfficeWriteTool {
    fn name(&self) -> &str {
        "office_write"
    }

    fn description(&self) -> String {
        "Create native Word (.docx), PowerPoint (.pptx) or Excel (.xlsx) files (plus CSV export) directly, without Python \
         or Office installed. Pass `markdown` for Word/PowerPoint (headings, lists, tables; for slides use level-1 headings \
         to separate slides) or for a simple table-based workbook, or pass structured `sheets` for multi-sheet Excel with \
         explicit formulas. By default overwrite=false protects existing files; overwriting an existing file also \
         requires reading it with office_read in this session."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Target file path ending in .docx, .pptx, .xlsx or .csv." },
                "markdown": { "type": "string", "description": "Markdown body for .docx/.pptx, or Markdown tables for .xlsx/.csv." },
                "sheets": sheet_input_schema(),
                "overwrite": { "type": "boolean", "description": "Allow overwriting an existing target (default false). Existing files must first be read via office_read." }
            },
            "required": ["path"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }

    fn available(&self) -> bool {
        office_tools_enabled(&self.config)
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        tool_paths(args, workspace, &["path"])
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let Some(raw) = opt_str(args, "path") else {
            return ToolIntent::new(::djg_l10n::t!("生成办公文档"));
        };
        let p = cx.resolve_path(raw);
        let shown = display_path(&cx.workspace, &p);
        let verb = if p.exists() { ::djg_l10n::t!("覆盖") } else { ::djg_l10n::t!("创建") };
        ToolIntent::new(format!("{verb} {shown}"))
            .path(p)
            .detail(
                opt_str(args, "markdown")
                    .map(|s| s.chars().take(2000).collect::<String>())
                    .unwrap_or_else(|| ::djg_l10n::t!("多工作表表格数据").to_string()),
            )
            .restore(RestoreForecast::Unsupported)
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let raw = match req_str(&args, "path") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let path = cx.resolve_path(raw);
        let ext = ext_of(&path);
        if !matches!(ext.as_str(), "docx" | "pptx" | "xlsx" | "csv") {
            return ToolOutput::err(::djg_l10n::t!(
                "office_write 只支持生成 .docx、.pptx、.xlsx、.csv；旧格式请先生成新格式再用 office_convert（如需）。"
            ));
        }
        let markdown = args.get("markdown").and_then(Value::as_str).map(str::to_owned);
        let sheets_value = args.get("sheets").cloned();
        if matches!(ext.as_str(), "docx" | "pptx") && markdown.as_deref().map(str::trim).unwrap_or("").is_empty() {
            return ToolOutput::err(::djg_l10n::t!("生成 Word/PPT 需要非空 `markdown` 内容。").to_string());
        }
        if markdown.is_none() && sheets_value.is_none() {
            return ToolOutput::err(::djg_l10n::t!("请提供 `markdown` 或 `sheets` 之一作为文档内容。").to_string());
        }

        let expected = match prepare_target_write(&cx, &path, opt_bool(&args, "overwrite").unwrap_or(false)) {
            Ok(expected) => expected,
            Err(e) => return ToolOutput::err(e),
        };
        let old_preview = expected.as_deref().map(|b| preview_bytes(&ext, b)).unwrap_or_default();
        let ext_for_build = ext.clone();
        let cancel = cx.cancel.clone();
        let built = tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(::djg_l10n::t!("写入已取消").to_string());
            }
            let sheets_input = match sheets_value {
                Some(v) => Some(
                    serde_json::from_value::<Vec<sheets::SheetInput>>(v)
                        .map_err(|e| ::djg_l10n::t!("sheets 格式不正确：{e}"; e: e))?,
                ),
                None => None,
            };
            if matches!(ext_for_build.as_str(), "docx" | "pptx") {
                if sheets_input.is_some() {
                    return Err(::djg_l10n::t!("Word/PPT 请使用 `markdown` 参数，不使用 `sheets`。").to_string());
                }
                word_ppt::write_from_markdown(markdown.as_deref().unwrap_or(""), &ext_for_build)
            } else {
                sheets::write_spreadsheet(&ext_for_build, markdown.as_deref(), sheets_input.as_deref())
            }
            .and_then(|bytes| {
                if bytes.is_empty() {
                    Err(::djg_l10n::t!("生成的文件为空，已取消写入。").to_string())
                } else {
                    Ok(bytes)
                }
            })
        })
        .await;

        let bytes = match built {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => return ToolOutput::err(e),
            Err(e) => return ToolOutput::err(::djg_l10n::t!("文档生成任务中断：{e}"; e: e)),
        };
        if cx.cancel.is_cancelled() {
            return ToolOutput::err(::djg_l10n::t!("写入已取消").to_string());
        }
        if let Err(e) = atomic_write_checked(&path, expected.as_deref(), &bytes, &cx) {
            return ToolOutput::err(e);
        }
        let new_preview =
            if let Some(md) = args.get("markdown").and_then(Value::as_str).filter(|_| ext != "xlsx" && ext != "csv") {
                clip_preview(md.to_string())
            } else {
                preview_bytes(&ext, &bytes)
            };
        let shown = display_path(&cx.workspace, &path);
        let verb = if expected.is_some() { ::djg_l10n::t!("已覆盖") } else { ::djg_l10n::t!("已创建") };
        let summary = ::djg_l10n::t!("{} {}（{} 字节）。保存位置：{}", verb, shown, bytes.len(), path.display());
        diff_output(&shown, &old_preview, &new_preview, summary)
    }
}

// ---------------------------------------------------------------- office_edit

struct OfficeEditTool {
    config: Arc<ConfigStore>,
}

impl OfficeEditTool {
    fn new(config: Arc<ConfigStore>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Tool for OfficeEditTool {
    fn name(&self) -> &str {
        "office_edit"
    }

    fn description(&self) -> String {
        "Edit existing .docx, .pptx, .xlsx or .csv files natively while preserving unmodified document parts and cell \
         styles. Use `replacements` [{find, replace}] for Word/PowerPoint (DOCX matches can span text runs within a \
         paragraph and cover headers/footers/comments) or `cells` [{sheet, cell, value}] for spreadsheets (sheet is name \
         or 0-based index; value is string/number/boolean/null, {\"text\":\"...\"} or {\"formula\":\"SUM(...)\"}). Omit \
         output_path to update in place; provide a new output_path to keep the original intact. Must read the source \
         file with office_read first; overwriting a different existing output_path also requires overwrite=true and a \
         prior office_read of that target."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Source .docx/.pptx/.xlsx/.csv path. Must be read with office_read in this session first." },
                "output_path": { "type": "string", "description": "Optional destination path with the same extension. Omit to modify the source file in place." },
                "replacements": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": { "find": { "type": "string" }, "replace": { "type": "string" } },
                        "required": ["find", "replace"]
                    }
                },
                "cells": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "sheet": { "description": "Worksheet name (string) or 0-based index (integer).", "anyOf": [{ "type": "string" }, { "type": "integer" }] },
                            "cell": { "type": "string", "description": "Single cell A1 reference, e.g. B2." },
                            "value": { "description": "String, number, boolean, null, {\"text\":...} or {\"formula\":...}." }
                        },
                        "required": ["sheet", "cell", "value"]
                    }
                },
                "overwrite": { "type": "boolean", "description": "Required only when writing to a different output_path that already exists (default false)." }
            },
            "required": ["path"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }

    fn available(&self) -> bool {
        office_tools_enabled(&self.config)
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        tool_paths(args, workspace, &["path", "output_path"])
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let Some(raw) = opt_str(args, "path") else {
            return ToolIntent::new(::djg_l10n::t!("修改办公文档"));
        };
        let source = cx.resolve_path(raw);
        let target = opt_str(args, "output_path").map(|p| cx.resolve_path(p)).unwrap_or_else(|| source.clone());
        let target_shown = display_path(&cx.workspace, &target);
        let source_shown = display_path(&cx.workspace, &source);
        let summary = if source == target {
            ::djg_l10n::t!("修改 {}", source_shown)
        } else {
            ::djg_l10n::t!("读取 {} 并写入副本 {}", source_shown, target_shown)
        };
        let mut intent = ToolIntent::new(summary)
            .detail(::djg_l10n::t!(
                "替换规则 {} 项；单元格修改 {} 项",
                args.get("replacements").and_then(Value::as_array).map_or(0, Vec::len),
                args.get("cells").and_then(Value::as_array).map_or(0, Vec::len)
            ))
            .restore(RestoreForecast::Unsupported);
        for p in permission_paths(cx, &source, &target) {
            intent = intent.path(p);
        }
        intent
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let raw = match req_str(&args, "path") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let source = cx.resolve_path(raw);
        let target = opt_str(&args, "output_path").map(|p| cx.resolve_path(p)).unwrap_or_else(|| source.clone());
        let input_ext = ext_of(&source);
        let target_ext = ext_of(&target);
        if input_ext != target_ext {
            return ToolOutput::err(::djg_l10n::t!(
                "office_edit 要求输出与源文件扩展名一致（.{} ≠ .{}）；需要换格式请用 office_convert。",
                input_ext,
                target_ext
            ));
        }
        let has_replacements = args.get("replacements").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        let has_cells = args.get("cells").and_then(Value::as_array).is_some_and(|a| !a.is_empty());
        if let Err(e) = require_only_fields(&input_ext, has_replacements, has_cells) {
            return ToolOutput::err(e);
        }

        let in_place = source == target;
        let input_expected = match prepare_target_write(&cx, &source, true) {
            Ok(Some(b)) => b,
            Ok(None) => return ToolOutput::err(::djg_l10n::t!("源文件不存在：{}", source.display())),
            Err(e) => return ToolOutput::err(e),
        };
        let target_expected = if in_place {
            Some(input_expected.clone())
        } else {
            match prepare_target_write(&cx, &target, opt_bool(&args, "overwrite").unwrap_or(false)) {
                Ok(expected) => expected,
                Err(e) => return ToolOutput::err(e),
            }
        };

        let old_preview = preview_bytes(&input_ext, &input_expected);
        let replacements_json = args.get("replacements").cloned();
        let cells_json = args.get("cells").cloned();
        let input_ext_for_build = input_ext.clone();
        let cancel = cx.cancel.clone();
        let built = tokio::task::spawn_blocking(move || {
            let input_ext = input_ext_for_build;
            if cancel.is_cancelled() {
                return Err(::djg_l10n::t!("修改已取消").to_string());
            }
            if matches!(input_ext.as_str(), "docx" | "pptx") {
                let raw_items = replacements_json.and_then(|v| v.as_array().cloned()).unwrap_or_default();
                let mut pairs = Vec::with_capacity(raw_items.len());
                for item in raw_items {
                    let find = item
                        .get("find")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ::djg_l10n::t!("replacements 项缺少字符串 find"))?;
                    let replace = item
                        .get("replace")
                        .and_then(Value::as_str)
                        .ok_or_else(|| ::djg_l10n::t!("replacements 项缺少字符串 replace"))?;
                    if find.is_empty() {
                        return Err(::djg_l10n::t!("find 不能为空字符串").to_string());
                    }
                    pairs.push((find.to_string(), replace.to_string()));
                }
                let (bytes, counts) = word_ppt::replace_texts(&input_expected, &input_ext, &pairs)?;
                let total: usize = counts.iter().sum();
                if total == 0 {
                    return Err(::djg_l10n::t!(
                        "未找到任何要替换的文本，文件未改动。请先用 office_read 核对原文（注意大小写与空格）。"
                    )
                    .to_string());
                }
                let detail = counts
                    .iter()
                    .enumerate()
                    .map(|(i, n)| ::djg_l10n::t!("#{} 替换 {} 处", i + 1, n))
                    .collect::<Vec<_>>()
                    .join(::djg_l10n::t!("，"));
                Ok((bytes, ::djg_l10n::t!("已完成 {} 处替换（{}）", total, detail)))
            } else {
                let raw_cells = cells_json.and_then(|v| v.as_array().cloned()).unwrap_or_default();
                let edits: Vec<sheets::CellEdit> = serde_json::from_value(Value::Array(raw_cells))
                    .map_err(|e| ::djg_l10n::t!("cells 格式不正确：{e}"; e: e))?;
                let (bytes, summary) = sheets::edit_spreadsheet(
                    &PathBuf::from(format!("edit.{input_ext}")),
                    &input_expected,
                    &edits,
                )?;
                let note = ::djg_l10n::t!(
                    "提示：本地库不会重算公式，修改公式格时已清掉旧缓存值；Excel/WPS 打开文件时会重算。涉及合计或依赖公式的新结果，请根据原始数值自行核对后再汇报。"
                );
                Ok((bytes, format!("{summary}\n{note}")))
            }
        })
        .await;

        let (bytes, summary) = match built {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => return ToolOutput::err(e),
            Err(e) => return ToolOutput::err(::djg_l10n::t!("文档修改任务中断：{e}"; e: e)),
        };
        if cx.cancel.is_cancelled() {
            return ToolOutput::err(::djg_l10n::t!("修改已取消").to_string());
        }
        if let Err(e) = atomic_write_checked(&target, target_expected.as_deref(), &bytes, &cx) {
            return ToolOutput::err(e);
        }
        let new_preview = preview_bytes(&input_ext, &bytes);
        let shown = display_path(&cx.workspace, &target);
        let full_summary = format!("{summary}\n{}", ::djg_l10n::t!("保存位置：{}", target.display()));
        diff_output(&shown, &old_preview, &new_preview, full_summary)
    }
}

// ---------------------------------------------------------------- office_convert

struct OfficeConvertTool {
    config: Arc<ConfigStore>,
}

impl OfficeConvertTool {
    fn new(config: Arc<ConfigStore>) -> Self {
        Self { config }
    }
}

#[async_trait]
impl Tool for OfficeConvertTool {
    fn name(&self) -> &str {
        "office_convert"
    }

    fn description(&self) -> String {
        "Convert between native Office formats (DOC/DOCX to DOCX, XLS/XLSX to XLSX, PPT/PPTX to PPTX, and Office to \
         DOCX/XLSX/PPTX) or export readable documents/spreadsheets/PDF/ODF to Markdown (.md), text (.txt) or HTML \
         (.html). PDF to Office layout conversion is not supported (read PDF with office_read instead). Writes a new \
         output_path without touching the source file."
            .to_string()
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string", "description": "Source document path (.doc/.docx/.xls/.xlsx/.ppt/.pptx/.pdf/.odt/.odp/.ods/.csv/.tsv depending on output)." },
                "output_path": { "type": "string", "description": "Destination file path ending in .docx, .xlsx, .pptx, .md, .markdown, .txt or .html." },
                "overwrite": { "type": "boolean", "description": "Allow overwriting an existing output file (default false). Existing output must first be read with office_read." }
            },
            "required": ["path", "output_path"]
        })
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }

    fn available(&self) -> bool {
        office_tools_enabled(&self.config)
    }

    fn context_paths(&self, args: &Value, workspace: &Path) -> Vec<PathBuf> {
        tool_paths(args, workspace, &["path", "output_path"])
    }

    fn intent(&self, args: &Value, cx: &ToolContext) -> ToolIntent {
        let Some(raw) = opt_str(args, "path") else {
            return ToolIntent::new(::djg_l10n::t!("转换文档格式"));
        };
        let source = cx.resolve_path(raw);
        let target = opt_str(args, "output_path").map(|p| cx.resolve_path(p)).unwrap_or_else(|| source.clone());
        let summary = ::djg_l10n::t!(
            "把 {} 转换为 {}",
            display_path(&cx.workspace, &source),
            display_path(&cx.workspace, &target)
        );
        let mut intent = ToolIntent::new(summary).restore(RestoreForecast::Unsupported);
        for p in permission_paths(cx, &source, &target) {
            intent = intent.path(p);
        }
        intent
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let raw = match req_str(&args, "path") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let out_raw = match req_str(&args, "output_path") {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(e),
        };
        let source = cx.resolve_path(raw);
        let target = cx.resolve_path(out_raw);
        if source == target {
            return ToolOutput::err(
                ::djg_l10n::t!("office_convert 的输出路径不能与源文件相同，请换一个文件名或扩展名。").to_string(),
            );
        }
        let out_ext = ext_of(&target);
        if !matches!(out_ext.as_str(), "docx" | "xlsx" | "pptx" | "md" | "markdown" | "txt" | "html") {
            return ToolOutput::err(::djg_l10n::t!(
                "office_convert 目标扩展名支持 .docx、.xlsx、.pptx、.md、.txt、.html（暂不支持写出 PDF）。"
            ));
        }
        let expected = match prepare_target_write(&cx, &target, opt_bool(&args, "overwrite").unwrap_or(false)) {
            Ok(e) => e,
            Err(e) => return ToolOutput::err(e),
        };
        let old_preview = expected
            .as_deref()
            .map(|b| {
                let text_ext = if out_ext == "markdown" { "md" } else { &out_ext };
                if matches!(text_ext, "txt" | "html" | "md") {
                    String::from_utf8_lossy(b).chars().take(PREVIEW_CHARS).collect()
                } else {
                    preview_bytes(text_ext, b)
                }
            })
            .unwrap_or_default();
        let source_for_build = source.clone();
        let out_ext_for_build = out_ext.clone();
        let cancel = cx.cancel.clone();
        let built = tokio::task::spawn_blocking(move || {
            let out_ext = out_ext_for_build;
            if cancel.is_cancelled() {
                return Err(::djg_l10n::t!("转换已取消").to_string());
            }
            let input = read_document_bytes(&source_for_build)?;
            let in_ext = ext_of(&source_for_build);
            if matches!(out_ext.as_str(), "md" | "markdown" | "txt" | "html") {
                let text = if is_sheet_ext(&in_ext) {
                    sheets::read_spreadsheet(
                        &source_for_build,
                        &input,
                        &sheets::SheetReadOptions { sheet: None, range: None, include_formulas: true },
                        "markdown",
                    )?
                } else if matches!(in_ext.as_str(), "odt" | "odp") {
                    crate::file_parse::parse_file(&source_for_build).map(|p| p.text)?
                } else {
                    word_ppt::extract_document(
                        &source_for_build,
                        &input,
                        if out_ext == "html" {
                            "html"
                        } else if out_ext == "txt" {
                            "text"
                        } else {
                            "markdown"
                        },
                    )?
                };
                let body = if out_ext == "html" && !text.trim_start().starts_with('<') {
                    format!("<pre>{}</pre>", text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))
                } else {
                    text
                };
                return Ok::<_, String>(body.into_bytes());
            }
            word_ppt::convert_document(&source_for_build, &input, &out_ext)
        })
        .await;

        let bytes = match built {
            Ok(Ok(b)) => b,
            Ok(Err(e)) => return ToolOutput::err(e),
            Err(e) => return ToolOutput::err(::djg_l10n::t!("文档转换任务中断：{e}"; e: e)),
        };
        if cx.cancel.is_cancelled() {
            return ToolOutput::err(::djg_l10n::t!("转换已取消").to_string());
        }
        if let Err(e) = atomic_write_checked(&target, expected.as_deref(), &bytes, &cx) {
            return ToolOutput::err(e);
        }
        let new_preview = if matches!(out_ext.as_str(), "md" | "markdown" | "txt" | "html") {
            String::from_utf8_lossy(&bytes).chars().take(PREVIEW_CHARS).collect()
        } else {
            preview_bytes(&out_ext, &bytes)
        };
        let shown = display_path(&cx.workspace, &target);
        let summary = ::djg_l10n::t!(
            "已生成转换文件 {}（{} 字节），源文件未改动。保存位置：{}",
            shown,
            bytes.len(),
            target.display()
        );
        diff_output(&shown, &old_preview, &new_preview, summary)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use djg_core::tool::FileObserver;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::config::AppMode;
    use crate::paths::AppPaths;

    struct OfficeRig {
        root: PathBuf,
        ws: PathBuf,
        app: crate::App,
        session: Arc<djg_core::Session>,
        observer: Arc<FileObserver>,
    }

    impl OfficeRig {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!("djg-office-tools-{}", djg_core::new_id()));
            let ws = root.join("docs");
            std::fs::create_dir_all(&ws).expect("create workspace");
            let paths = AppPaths::at(root.join("home"));
            paths.ensure().expect("ensure app home");
            let app = crate::boot_at(paths, tokio::runtime::Handle::current());
            app.config.update(|c| c.ui.app_mode = Some(AppMode::Work)).expect("set work mode");
            let session = app.harness.new_session(ws.clone()).expect("new session");
            Self { root, ws, app, session, observer: Arc::new(FileObserver::default()) }
        }

        fn cx_with(&self, observer: Arc<FileObserver>) -> ToolContext {
            ToolContext {
                harness: self.app.harness.clone(),
                session: self.session.clone(),
                call_id: djg_core::new_id(),
                cancel: CancellationToken::new(),
                workspace: self.ws.clone(),
                observer,
                depth: 0,
                root_run_id: None,
            }
        }

        fn cx(&self) -> ToolContext {
            self.cx_with(self.observer.clone())
        }

        fn fresh_cx(&self) -> ToolContext {
            self.cx_with(Arc::new(FileObserver::default()))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn word_write_read_edit_overwrite_and_convert_flow() {
        let rig = OfficeRig::new();
        let write = OfficeWriteTool::new(rig.app.config.clone());
        let read = OfficeReadTool::new(rig.app.config.clone());
        let edit = OfficeEditTool::new(rig.app.config.clone());
        let convert = OfficeConvertTool::new(rig.app.config.clone());

        let created = write
            .execute(
                json!({"path": "季度报告.docx", "markdown": "# 季度报告\n\n本季度营收增长 30%。\n\n- 华北区\n- 华南区"}),
                rig.cx(),
            )
            .await;
        assert!(!created.is_error, "create docx failed: {}", created.text);
        assert!(matches!(created.display, Some(djg_core::ToolDisplay::Diff { checkpoint: None, .. })));

        // 默认不覆盖已存在文件。
        let blocked = write.execute(json!({"path": "季度报告.docx", "markdown": "# 不应写入"}), rig.cx()).await;
        assert!(blocked.is_error);

        // 换一个从未读取过该文件的上下文：即使 overwrite=true 也不能直接覆盖。
        let unread_overwrite = write
            .execute(json!({"path": "季度报告.docx", "markdown": "# 直接覆盖", "overwrite": true}), rig.fresh_cx())
            .await;
        assert!(unread_overwrite.is_error, "覆盖前必须先读");

        let reader_observer = Arc::new(FileObserver::default());
        let reader_cx = rig.cx_with(reader_observer.clone());
        let read_out = read.execute(json!({"path": "季度报告.docx"}), reader_cx.clone()).await;
        assert!(!read_out.is_error, "read docx failed: {}", read_out.text);
        assert!(read_out.text.contains("季度报告") && read_out.text.contains("30%"), "{}", read_out.text);

        let edited = edit
            .execute(json!({"path": "季度报告.docx", "replacements": [{"find": "30%", "replace": "45%"}]}), reader_cx)
            .await;
        assert!(!edited.is_error, "edit docx failed: {}", edited.text);

        let after = read.execute(json!({"path": "季度报告.docx"}), rig.fresh_cx()).await;
        assert!(after.text.contains("45%") && !after.text.contains("30%"), "{}", after.text);

        let converted =
            convert.execute(json!({"path": "季度报告.docx", "output_path": "导出/季度报告.md"}), rig.cx()).await;
        assert!(!converted.is_error, "convert docx->md failed: {}", converted.text);
        let md = std::fs::read_to_string(rig.ws.join("导出/季度报告.md")).expect("read exported md");
        assert!(md.contains("季度报告") && md.contains("45%"), "{md}");

        let _ = std::fs::remove_dir_all(&rig.root);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn spreadsheet_formula_range_and_cell_edit_flow() {
        let rig = OfficeRig::new();
        let write = OfficeWriteTool::new(rig.app.config.clone());
        let read = OfficeReadTool::new(rig.app.config.clone());
        let edit = OfficeEditTool::new(rig.app.config.clone());

        let created = write
            .execute(
                json!({
                    "path": "预算.xlsx",
                    "sheets": [
                        {"name": "明细", "rows": [["项目", "金额"], ["甲", 10], ["乙", 20], ["合计", {"formula": "SUM(B2:B3)"}]]},
                        {"name": "说明", "rows": [["备注"], ["测试数据"]]}
                    ]
                }),
                rig.cx(),
            )
            .await;
        assert!(!created.is_error, "create xlsx failed: {}", created.text);

        let sheet_read = read
            .execute(
                json!({"path": "预算.xlsx", "sheet": "明细", "range": "A1:B4", "include_formulas": true, "format": "markdown"}),
                rig.cx(),
            )
            .await;
        assert!(!sheet_read.is_error, "read range failed: {}", sheet_read.text);
        assert!(sheet_read.text.contains("明细") && sheet_read.text.contains("20"), "{}", sheet_read.text);

        let edited = edit
            .execute(json!({"path": "预算.xlsx", "cells": [{"sheet": "明细", "cell": "B3", "value": 25}]}), rig.cx())
            .await;
        assert!(!edited.is_error, "edit cell failed: {}", edited.text);

        let after =
            read.execute(json!({"path": "预算.xlsx", "sheet": "明细", "range": "B3", "format": "tsv"}), rig.cx()).await;
        assert!(!after.is_error && after.text.contains("25"), "{}", after.text);

        let other_sheet = read.execute(json!({"path": "预算.xlsx", "sheet": "说明", "format": "text"}), rig.cx()).await;
        assert!(other_sheet.is_error, "表格读取对非法 format 应明确报错");

        let _ = std::fs::remove_dir_all(&rig.root);
    }

    #[test]
    fn parse_pdf_page_selection_rules() {
        assert_eq!(parse_page_selection("1-3,5,3", 10).unwrap(), vec![1, 2, 3, 5]);
        assert_eq!(parse_page_selection(" 3 , 1 - 2 , 5 ", 5).unwrap(), vec![1, 2, 3, 5]);
        assert_eq!(parse_page_selection("4", 10).unwrap(), vec![4]);
        assert_eq!(parse_page_selection("", 4).unwrap(), vec![1, 2, 3, 4]);
        assert_eq!(parse_page_selection("   ", 2).unwrap(), vec![1, 2]);
        assert_eq!(parse_page_selection("", 0).unwrap(), Vec::<usize>::new());

        for bad in ["0", "3-1", "0-2", "1-3", "abc", "1,,2", "1.5", "-3", "1-2-3", "+2"] {
            let err = parse_page_selection(bad, 2).unwrap_err();
            assert!(!err.is_empty(), "{bad} 应返回中文错误");
        }
        let oob = parse_page_selection("3", 2).unwrap_err();
        assert!(
            (oob.contains("共 2 页") || oob.contains("has 2 pages"))
                && oob.contains('3')
                && (oob.contains("超出范围") || oob.contains("out of range")),
            "{oob}"
        );
        let empty_err = parse_page_selection("1", 0).unwrap_err();
        assert!(empty_err.contains("共 0 页") || empty_err.contains("has 0 pages"), "{empty_err}");
    }

    /// 生成 2 页合法 PDF（Helvetica 文本分别为 AlphaPageOne / BetaPageTwo），精确计算 xref 字节偏移。
    fn two_page_pdf_bytes() -> Vec<u8> {
        fn stream_obj(content: &str) -> String {
            format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len())
        }
        let objs = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>"
                .to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>"
                .to_string(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
            stream_obj("BT /F1 24 Tf 72 720 Td (AlphaPageOne) Tj ET"),
            stream_obj("BT /F1 24 Tf 72 720 Td (BetaPageTwo) Tj ET"),
        ];
        let mut out: Vec<u8> = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref_pos = out.len();
        let mut trailer = format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1);
        for off in offsets {
            trailer.push_str(&format!("{off:010} 00000 n \n"));
        }
        trailer
            .push_str(&format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n", objs.len() + 1));
        out.extend_from_slice(trailer.as_bytes());
        out
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pdf_pages_selection_extracts_requested_pages() {
        let bytes = two_page_pdf_bytes();
        let raw_pages = pdf_extract::extract_text_from_mem_by_pages(&bytes).expect("2 页 PDF 应按页解析成功");
        assert_eq!(raw_pages.len(), 2, "手工 PDF 应有 2 页：{raw_pages:?}");
        assert!(raw_pages[0].contains("AlphaPageOne") && !raw_pages[0].contains("BetaPageTwo"), "{raw_pages:?}");
        assert!(raw_pages[1].contains("BetaPageTwo") && !raw_pages[1].contains("AlphaPageOne"), "{raw_pages:?}");

        let rig = OfficeRig::new();
        std::fs::write(rig.ws.join("sample.pdf"), &bytes).unwrap();
        let read = OfficeReadTool::new(rig.app.config.clone());

        let page2 = read.execute(json!({"path": "sample.pdf", "pages": "2"}), rig.cx()).await;
        assert!(!page2.is_error, "读取第 2 页失败：{}", page2.text);
        assert!(
            (page2.text.contains("## 第 2 页") || page2.text.contains("## Page 2"))
                && page2.text.contains("BetaPageTwo"),
            "{}",
            page2.text
        );
        assert!(!page2.text.contains("AlphaPageOne"), "pages=2 不应含第 1 页内容：{}", page2.text);
        assert!(
            (page2.text.contains("共 2 页") || page2.text.contains("has 2 pages"))
                && (page2.text.contains("选中 1 页") || page2.text.contains("1 selected")),
            "{}",
            page2.text
        );

        let all_pages = read.execute(json!({"path": "sample.pdf"}), rig.cx()).await;
        assert!(!all_pages.is_error, "默认全部页读取失败：{}", all_pages.text);
        assert!(
            (all_pages.text.contains("## 第 1 页") || all_pages.text.contains("## Page 1"))
                && (all_pages.text.contains("## 第 2 页") || all_pages.text.contains("## Page 2")),
            "{}",
            all_pages.text
        );
        assert!(
            all_pages.text.contains("AlphaPageOne") && all_pages.text.contains("BetaPageTwo"),
            "{}",
            all_pages.text
        );

        let oob = read.execute(json!({"path": "sample.pdf", "pages": "3"}), rig.cx()).await;
        assert!(
            oob.is_error
                && oob.text.contains('2')
                && (oob.text.contains("超出范围") || oob.text.contains("out of range")),
            "{}",
            oob.text
        );

        let csv_path = rig.ws.join("plain.csv");
        std::fs::write(&csv_path, "name,value\na,1\n").unwrap();
        let non_pdf = read.execute(json!({"path": "plain.csv", "pages": "1"}), rig.cx()).await;
        assert!(non_pdf.is_error && non_pdf.text.contains("PDF"), "非 PDF 传 pages 应报错：{}", non_pdf.text);

        let _ = std::fs::remove_dir_all(&rig.root);
    }
}
