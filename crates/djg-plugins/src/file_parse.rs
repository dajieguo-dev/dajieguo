//! 常见可解析文件（纯文本、Markdown、Office、OpenDocument、PDF）的文本提取。
//!
//! 识别顺序：
//! 1. 纯文本文件（常见文本/代码/配置扩展名，或内容嗅探无 NUL 且为合法 UTF-8）直接按 UTF-8 解析；
//! 2. Office 与 PDF 等二进制文档使用纯 Rust 开源库解析（`calamine`、`zip` + `quick-xml`、`pdf-extract`）。

use std::io::{Cursor, Read};
use std::path::Path;

use calamine::{Data, Reader, open_workbook_auto};
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event as XmlEvent;
use zip::ZipArchive;

/// 允许读取的单个文件大小上限（20 MiB）。
pub const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// ZIP 内单个 XML 条目解压后的读取上限（32 MiB），避免异常压缩包撑爆内存。
const MAX_XML_BYTES: u64 = 32 * 1024 * 1024;
/// 多页文档（如 PPTX）所有 XML 条目的累计解压读取上限（64 MiB）。
const MAX_TOTAL_XML_BYTES: u64 = 64 * 1024 * 1024;
/// PPTX 最多解析的幻灯片页数。
const MAX_PPTX_SLIDES: usize = 500;
/// 表格解析每个工作表最多扫描的非空行数与列数，避免大表全量拼接后才截断。
const MAX_PARSE_SHEET_ROWS: usize = 20_000;
const MAX_PARSE_SHEET_COLS: usize = 128;
/// 解析后注入上下文的单个文件字符数上限，避免超大文档直接撑爆上下文窗口。
pub const MAX_TEXT_CHARS: usize = 200_000;

/// 常见纯文本扩展名（小写，不含点）。
const PLAIN_TEXT_EXTS: &[&str] = &[
    "txt",
    "md",
    "markdown",
    "mdown",
    "mkd",
    "rst",
    "adoc",
    "asciidoc",
    "org",
    "tex",
    "csv",
    "tsv",
    "json",
    "jsonl",
    "ndjson",
    "yaml",
    "yml",
    "toml",
    "xml",
    "xhtml",
    "html",
    "htm",
    "svg",
    "css",
    "scss",
    "sass",
    "less",
    "js",
    "mjs",
    "cjs",
    "jsx",
    "ts",
    "mts",
    "cts",
    "tsx",
    "vue",
    "svelte",
    "astro",
    "py",
    "pyi",
    "pyw",
    "rs",
    "go",
    "java",
    "kt",
    "kts",
    "scala",
    "swift",
    "m",
    "mm",
    "c",
    "cc",
    "cpp",
    "cxx",
    "h",
    "hh",
    "hpp",
    "hxx",
    "cs",
    "fs",
    "rb",
    "php",
    "lua",
    "r",
    "pl",
    "pm",
    "sh",
    "bash",
    "zsh",
    "fish",
    "ps1",
    "bat",
    "cmd",
    "sql",
    "graphql",
    "gql",
    "proto",
    "ini",
    "cfg",
    "conf",
    "env",
    "properties",
    "log",
    "diff",
    "patch",
    "gitignore",
    "gitattributes",
    "editorconfig",
];

/// 解析后的文件，可直接转为发给模型的上下文片段。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedFile {
    pub name: String,
    /// 简洁的格式标识（如 `markdown`、`text`、`docx`、`xlsx`、`pptx`、`pdf`）。
    pub kind: String,
    pub text: String,
    pub truncated: bool,
}

impl ParsedFile {
    /// 格式化为适合作为 AI 上下文发送的 XML 风格文本块。
    pub fn to_context_block(&self) -> String {
        let name = self.name.replace('"', "'");
        let suffix = if self.truncated {
            format!("\n\n{}", ::djg_l10n::t!("（文件内容过长，已截断）"))
        } else {
            String::new()
        };
        format!("<file name=\"{name}\" type=\"{}\">\n{}{suffix}\n</file>", self.kind, self.text)
    }
}

/// 按扩展名判断是否属于已知的可解析文件（不含图片）。
pub fn is_known_document_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()) else {
        return false;
    };
    PLAIN_TEXT_EXTS.contains(&ext.as_str())
        || matches!(ext.as_str(), "docx" | "pptx" | "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" | "odt" | "odp" | "pdf")
}

/// 读取并解析单个文件。
pub fn parse_file(path: &Path) -> Result<ParsedFile, String> {
    let meta = std::fs::metadata(path).map_err(|e| ::djg_l10n::t!("读取文件信息失败：{e}"; e: e))?;
    if !meta.is_file() {
        return Err(::djg_l10n::t!("只支持解析普通文件").to_string());
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(::djg_l10n::t!("单个文件不能超过 20 MB").to_string());
    }
    let name = path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "file".to_string());
    let ext = path.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default();

    // 1. 优先处理明确的 Office / PDF 格式
    match ext.as_str() {
        "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" => {
            let raw = parse_spreadsheet(path)?;
            return Ok(finish(name, ext, raw));
        }
        "docx" => {
            let bytes = std::fs::read(path).map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?;
            let raw = parse_docx(&bytes)?;
            return Ok(finish(name, "docx".into(), raw));
        }
        "pptx" => {
            let bytes = std::fs::read(path).map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?;
            let raw = parse_pptx(&bytes)?;
            return Ok(finish(name, "pptx".into(), raw));
        }
        "odt" | "odp" => {
            let bytes = std::fs::read(path).map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?;
            let raw = parse_opendocument(&bytes)?;
            return Ok(finish(name, ext, raw));
        }
        "pdf" => {
            let bytes = std::fs::read(path).map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?;
            let raw = parse_pdf(&bytes)?;
            return Ok(finish(name, "pdf".into(), raw));
        }
        _ => {}
    }

    // 2. 纯文本识别：常见文本扩展名，或内容嗅探无 NUL 且为合法 UTF-8
    let bytes = std::fs::read(path).map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?;
    if bytes.is_empty() {
        return Err(::djg_l10n::t!("文件内容是空的").to_string());
    }
    let known_text = PLAIN_TEXT_EXTS.contains(&ext.as_str()) || is_known_text_filename(&name);
    if known_text || looks_like_plain_text(&bytes) {
        let stripped = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
        let text = if let Ok(s) = std::str::from_utf8(stripped) {
            s.to_string()
        } else if known_text {
            String::from_utf8_lossy(stripped).into_owned()
        } else {
            return Err(::djg_l10n::t!("暂不支持解析该文件格式").to_string());
        };
        let kind = text_kind_label(&ext);
        return Ok(finish(name, kind, text));
    }

    Err(::djg_l10n::t!("暂不支持解析该文件格式").to_string())
}

fn is_known_text_filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "makefile" | "dockerfile" | "readme" | "license" | "changelog" | "gemfile" | "rakefile" | "procfile"
    )
}

fn text_kind_label(ext: &str) -> String {
    match ext {
        "md" | "markdown" | "mdown" | "mkd" => "markdown".to_string(),
        "txt" | "" => "text".to_string(),
        other => other.to_string(),
    }
}

/// 快速嗅探字节内容是否像纯文本（排除常见二进制魔数与 NUL 字节，要求为合法 UTF-8）。
pub fn looks_like_plain_text(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    // 排除常见二进制文件头
    const BINARY_PREFIXES: &[&[u8]] = &[
        b"PK\x03\x04",
        b"%PDF-",
        &[0xD0, 0xCF, 0x11, 0xE0], // OLE2
        b"\x89PNG\r\n\x1a\n",
        &[0xFF, 0xD8, 0xFF], // JPEG
        b"GIF87a",
        b"GIF89a",
        &[0x7F, b'E', b'L', b'F'], // ELF
        &[0xCF, 0xFA, 0xED, 0xFE], // Mach-O
        &[0xFE, 0xED, 0xFA, 0xCF],
        &[0xCA, 0xFE, 0xBA, 0xBE],
        b"MZ",
    ];
    if BINARY_PREFIXES.iter().any(|p| bytes.starts_with(p)) {
        return false;
    }
    let sample = &bytes[..bytes.len().min(8192)];
    if sample.contains(&0) {
        return false;
    }
    // 前 8 KiB 除末尾可能截断的 UTF-8 字符外必须合法
    match std::str::from_utf8(sample) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() && e.valid_up_to() + 4 >= sample.len(),
    }
}

fn finish(name: String, kind: String, raw: String) -> ParsedFile {
    let trimmed = raw.trim().to_string();
    let total_chars = trimmed.chars().count();
    if total_chars > MAX_TEXT_CHARS {
        let cut: String = trimmed.chars().take(MAX_TEXT_CHARS).collect();
        ParsedFile { name, kind, text: cut, truncated: true }
    } else {
        ParsedFile { name, kind, text: trimmed, truncated: false }
    }
}

fn parse_spreadsheet(path: &Path) -> Result<String, String> {
    let mut workbook = open_workbook_auto(path).map_err(|e| ::djg_l10n::t!("解析表格文件失败：{e}"; e: e))?;
    let sheets = workbook.sheet_names().to_vec();
    if sheets.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::new();
    let mut total_chars = 0usize;
    'sheets: for sheet in sheets {
        let Ok(range) = workbook.worksheet_range(&sheet) else { continue };
        if !out.is_empty() {
            out.push_str("\n\n");
            total_chars += 2;
        }
        let header = format!("## {sheet}\n");
        total_chars += header.chars().count();
        out.push_str(&header);
        let mut row_count = 0usize;
        for row in range.rows() {
            if row_count >= MAX_PARSE_SHEET_ROWS || total_chars > MAX_TEXT_CHARS {
                if total_chars > MAX_TEXT_CHARS {
                    break 'sheets;
                }
                break;
            }
            let cells: Vec<String> = row.iter().take(MAX_PARSE_SHEET_COLS).map(format_cell).collect();
            if cells.iter().all(|c| c.is_empty()) {
                continue;
            }
            let line = cells.join("\t");
            total_chars += line.chars().count() + 1;
            out.push_str(&line);
            out.push('\n');
            row_count += 1;
        }
    }
    Ok(out)
}

fn format_cell(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.replace(['\r', '\n', '\t'], " ").trim().to_string(),
        Data::Int(n) => n.to_string(),
        Data::Float(f) => f.to_string(),
        Data::Bool(b) => b.to_string(),
        Data::DateTime(dt) => dt.to_string(),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("#{e:?}"),
    }
}

/// 预览允许读取的单文件大小上限（64 MiB），比附件解析宽，兼顾较大的 PDF 与 Office 文档。
const MAX_PREVIEW_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// 预览输出总字符数上限，避免超长文档拖慢 Markdown 渲染。
pub const MAX_PREVIEW_CHARS: usize = 300_000;
/// 预览每个工作表最多输出的非空行数。
const MAX_PREVIEW_SHEET_ROWS: usize = 5_000;
/// 预览表格每行最多输出的列数，超出部分直接忽略。
const MAX_PREVIEW_SHEET_COLS: usize = 64;
/// 预览单元格文字长度上限，防止单个超长单元格撑宽整行。
const MAX_PREVIEW_CELL_CHARS: usize = 500;

/// 判断是否属于可在文件标签页里只读预览的办公二进制文档扩展名（csv 等纯文本不在其中）。
pub fn is_office_preview_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()) else {
        return false;
    };
    matches!(ext.as_str(), "docx" | "doc" | "pptx" | "ppt" | "pdf" | "xlsx" | "xls" | "xlsm" | "xlsb" | "ods")
}

/// 把办公二进制文档解析为适合界面只读预览的 Markdown / 纯文本。
///
/// 与模型附件用的 `parse_file` 相互独立：这里面向阅读保留 Markdown 标题、段落与表格结构，
/// Word/PPT 交给 `office_oxide` 转 Markdown，PDF 用 `pdf-extract` 提取，表格用 calamine 渲染各 sheet 的 Markdown 表格。
pub fn preview_document(path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path).map_err(|e| ::djg_l10n::t!("读取文件信息失败：{e}"; e: e))?;
    if !meta.is_file() {
        return Err(::djg_l10n::t!("只支持预览普通文件").to_string());
    }
    if meta.len() > MAX_PREVIEW_FILE_BYTES {
        return Err(::djg_l10n::t!("文件超过 64 MB，无法在应用内预览，请用默认应用打开").to_string());
    }
    let ext = path.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    let raw = match ext.as_str() {
        "docx" | "doc" | "pptx" | "ppt" => {
            let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                office_oxide::Document::open(path).map(|doc| doc.to_markdown())
            }));
            match parsed {
                Ok(Ok(md)) => md,
                Ok(Err(e)) => return Err(::djg_l10n::t!("解析 Office 文档失败：{e}"; e: e)),
                Err(_) => return Err(::djg_l10n::t!("解析 Office 文档失败，文件可能已损坏").to_string()),
            }
        }
        "pdf" => {
            let bytes = std::fs::read(path).map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?;
            parse_pdf(&bytes)?
        }
        "xlsx" | "xls" | "xlsm" | "xlsb" | "ods" => parse_spreadsheet_markdown(path)?,
        _ => return Err(::djg_l10n::t!("该格式暂不支持应用内预览，请用默认应用打开").to_string()),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(::djg_l10n::t!("文档里没有提取到可预览的文字").to_string());
    }
    Ok(truncate_preview(trimmed, MAX_PREVIEW_CHARS))
}

fn truncate_preview(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        return raw.to_string();
    }
    let mut cut: String = raw.chars().take(max_chars).collect();
    cut.push_str(&format!("\n\n> {}", ::djg_l10n::t!("（预览内容过长已截断，完整内容请点击「用默认应用打开」查看）")));
    cut
}

fn parse_spreadsheet_markdown(path: &Path) -> Result<String, String> {
    let mut workbook = open_workbook_auto(path).map_err(|e| ::djg_l10n::t!("解析表格文件失败：{e}"; e: e))?;
    let sheets = workbook.sheet_names().to_vec();
    let mut out = String::new();
    let mut total_chars = 0usize;
    for sheet in sheets {
        let Ok(range) = workbook.worksheet_range(&sheet) else { continue };
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut hit_row_limit = false;
        for row in range.rows() {
            let mut cells: Vec<String> = row.iter().take(MAX_PREVIEW_SHEET_COLS).map(format_markdown_cell).collect();
            while cells.last().is_some_and(|c| c.is_empty()) {
                cells.pop();
            }
            if cells.is_empty() {
                continue;
            }
            if rows.len() >= MAX_PREVIEW_SHEET_ROWS {
                hit_row_limit = true;
                break;
            }
            rows.push(cells);
        }
        if rows.is_empty() {
            continue;
        }
        let cols = rows.iter().map(|r| r.len()).max().unwrap_or(1).min(MAX_PREVIEW_SHEET_COLS);
        let mut block = format!("## {sheet}\n\n");
        let header_cells: Vec<String> = (0..cols)
            .map(|i| {
                let cell = rows[0].get(i).cloned().unwrap_or_default();
                if cell.is_empty() { format!("{} {}", ::djg_l10n::t!("列"), i + 1) } else { cell }
            })
            .collect();
        block.push_str(&format!("| {} |\n", header_cells.join(" | ")));
        block.push_str(&format!("| {} |\n", vec!["---"; cols].join(" | ")));
        for row in &rows[1..] {
            let cells: Vec<String> = (0..cols).map(|i| row.get(i).cloned().unwrap_or_default()).collect();
            block.push_str(&format!("| {} |\n", cells.join(" | ")));
        }
        if hit_row_limit {
            block.push_str(&format!(
                "\n*{}*\n",
                ::djg_l10n::t!("（该工作表行数过多，仅预览前 {n} 行）"; n: MAX_PREVIEW_SHEET_ROWS)
            ));
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        total_chars += block.chars().count() + 2;
        out.push_str(&block);
        if total_chars > MAX_PREVIEW_CHARS {
            break;
        }
    }
    Ok(out)
}

fn format_markdown_cell(cell: &Data) -> String {
    let raw = match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Int(n) => n.to_string(),
        Data::Float(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{f:.0}"),
        Data::Float(f) => f.to_string(),
        Data::Bool(b) => b.to_string(),
        Data::DateTime(dt) => dt.to_string(),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("#{e:?}"),
    };
    let cleaned = raw.replace('|', "\\|").replace(['\r', '\n'], " ");
    let trimmed = cleaned.trim();
    if trimmed.chars().count() > MAX_PREVIEW_CELL_CHARS {
        let mut cut: String = trimmed.chars().take(MAX_PREVIEW_CELL_CHARS).collect();
        cut.push('…');
        cut
    } else {
        trimmed.to_string()
    }
}

/// 办公预览中的一节（工作表、单页幻灯片或一组 PDF 页）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreviewSection {
    pub title: String,
    pub markdown: String,
}

/// 按工作表、幻灯片页或 PDF 页组拆分预览内容，让长文档的每一部分都能单独查看。
pub fn preview_sections(path: &Path) -> Result<Vec<PreviewSection>, String> {
    let meta = std::fs::metadata(path).map_err(|e| ::djg_l10n::t!("读取文件信息失败：{e}"; e: e))?;
    if !meta.is_file() {
        return Err(::djg_l10n::t!("只支持预览普通文件").to_string());
    }
    if meta.len() > MAX_PREVIEW_FILE_BYTES {
        return Err(::djg_l10n::t!("文件超过 64 MB，无法在应用内预览，请用默认应用打开").to_string());
    }
    let ext = path.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "xlsx" | "xls" | "xlsm" | "xlsb" | "ods" => preview_spreadsheet_sections(path),
        "pptx" | "ppt" => preview_ppt_sections(path),
        "docx" | "doc" => preview_word_sections(path),
        "pdf" => preview_pdf_sections(path),
        _ => Err(::djg_l10n::t!("该格式暂不支持应用内预览，请用默认应用打开").to_string()),
    }
}

fn preview_spreadsheet_sections(path: &Path) -> Result<Vec<PreviewSection>, String> {
    let mut workbook = open_workbook_auto(path).map_err(|e| ::djg_l10n::t!("解析表格文件失败：{e}"; e: e))?;
    let sheets = workbook.sheet_names().to_vec();
    let mut sections = Vec::new();
    for sheet in sheets {
        let Ok(range) = workbook.worksheet_range(&sheet) else { continue };
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut hit_row_limit = false;
        let mut hit_col_limit = false;
        for row in range.rows() {
            if row.iter().skip(MAX_PREVIEW_SHEET_COLS).any(|c| !format_markdown_cell(c).is_empty()) {
                hit_col_limit = true;
            }
            let mut cells: Vec<String> = row.iter().take(MAX_PREVIEW_SHEET_COLS).map(format_markdown_cell).collect();
            while cells.last().is_some_and(|c| c.is_empty()) {
                cells.pop();
            }
            if cells.is_empty() {
                continue;
            }
            if rows.len() >= MAX_PREVIEW_SHEET_ROWS {
                hit_row_limit = true;
                break;
            }
            rows.push(cells);
        }
        if rows.is_empty() {
            continue;
        }
        let cols = rows.iter().map(|r| r.len()).max().unwrap_or(1).min(MAX_PREVIEW_SHEET_COLS);
        let mut md = String::new();
        let header_cells: Vec<String> = (0..cols)
            .map(|i| {
                let cell = rows[0].get(i).cloned().unwrap_or_default();
                if cell.is_empty() { ::djg_l10n::t!("列 {}", i + 1) } else { cell }
            })
            .collect();
        md.push_str(&format!("| {} |\n", header_cells.join(" | ")));
        md.push_str(&format!("| {} |\n", vec!["---"; cols].join(" | ")));
        for row in &rows[1..] {
            let cells: Vec<String> = (0..cols).map(|i| row.get(i).cloned().unwrap_or_default()).collect();
            md.push_str(&format!("| {} |\n", cells.join(" | ")));
        }
        if hit_row_limit {
            md.push_str(&format!(
                "\n*{}\n",
                ::djg_l10n::t!("（该工作表行数过多，仅预览前 {n} 行）"; n: MAX_PREVIEW_SHEET_ROWS)
            ));
        }
        if hit_col_limit {
            md.push_str(&format!(
                "\n*{}\n",
                ::djg_l10n::t!("（列数过多，仅预览前 {n} 列）"; n: MAX_PREVIEW_SHEET_COLS)
            ));
        }
        sections.push(PreviewSection { title: sheet, markdown: truncate_preview(&md, MAX_PREVIEW_CHARS) });
    }
    if sections.is_empty() {
        sections.push(PreviewSection {
            title: ::djg_l10n::t!("预览").to_string(),
            markdown: ::djg_l10n::t!("表格里没有可预览的非空工作表").to_string(),
        });
    }
    Ok(sections)
}

fn preview_ppt_sections(path: &Path) -> Result<Vec<PreviewSection>, String> {
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<Vec<PreviewSection>, String> {
        let doc = office_oxide::Document::open(path).map_err(|e| ::djg_l10n::t!("解析 Office 文档失败：{e}"; e: e))?;
        let ir = doc.to_ir();
        if ir.sections.is_empty() {
            let md = doc.to_markdown();
            let trimmed = md.trim();
            if trimmed.is_empty() {
                return Err(::djg_l10n::t!("文档里没有提取到可预览的文字").to_string());
            }
            return Ok(vec![PreviewSection {
                title: ::djg_l10n::t!("全文").to_string(),
                markdown: truncate_preview(trimmed, MAX_PREVIEW_CHARS),
            }]);
        }
        let mut sections = Vec::with_capacity(ir.sections.len());
        for (idx, sec) in ir.sections.iter().enumerate() {
            let raw_title = sec
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    sec.elements.iter().find_map(|el| {
                        if let office_oxide::ir::Element::Heading(h) = el {
                            let text = office_oxide::ir::inline_to_text(&h.content);
                            let trimmed = text.trim();
                            if !trimmed.is_empty() {
                                return Some(trimmed.to_string());
                            }
                        }
                        None
                    })
                })
                .unwrap_or_else(|| ::djg_l10n::t!("第 {} 页", idx + 1));
            let mut short: String = raw_title.chars().take(18).collect();
            if raw_title.chars().count() > 18 {
                short.push('…');
            }
            let title = format!("{}. {}", idx + 1, short);
            let single = office_oxide::DocumentIR { metadata: ir.metadata.clone(), sections: vec![sec.clone()] };
            let md = single.to_markdown();
            let body = md.trim();
            let full =
                if body.contains(raw_title.as_str()) { body.to_string() } else { format!("# {raw_title}\n\n{body}") };
            sections.push(PreviewSection { title, markdown: truncate_preview(full.trim(), MAX_PREVIEW_CHARS) });
        }
        Ok(sections)
    }));
    match parsed {
        Ok(res) => res,
        Err(_) => Err(::djg_l10n::t!("解析 Office 文档失败，文件可能已损坏").to_string()),
    }
}

fn preview_word_sections(path: &Path) -> Result<Vec<PreviewSection>, String> {
    let parsed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        office_oxide::Document::open(path).map(|doc| doc.to_markdown())
    }));
    let raw = match parsed {
        Ok(Ok(md)) => md,
        Ok(Err(e)) => return Err(::djg_l10n::t!("解析 Office 文档失败：{e}"; e: e)),
        Err(_) => return Err(::djg_l10n::t!("解析 Office 文档失败，文件可能已损坏").to_string()),
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(::djg_l10n::t!("文档里没有提取到可预览的文字").to_string());
    }
    Ok(vec![PreviewSection {
        title: ::djg_l10n::t!("全文").to_string(),
        markdown: truncate_preview(trimmed, MAX_PREVIEW_CHARS),
    }])
}

fn preview_pdf_sections(path: &Path) -> Result<Vec<PreviewSection>, String> {
    let bytes = std::fs::read(path).map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?;
    let extracted = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem_by_pages(&bytes));
    let pages = match extracted {
        Ok(Ok(pages)) => pages,
        Ok(Err(e)) => return Err(::djg_l10n::t!("解析 PDF 文件失败：{e}"; e: e)),
        Err(_) => return Err(::djg_l10n::t!("解析 PDF 文件失败（文件可能已损坏或受密码保护）").to_string()),
    };
    if pages.iter().all(|p| p.trim().is_empty()) {
        return Err(::djg_l10n::t!("文档里没有提取到可预览的文字").to_string());
    }
    let mut sections = Vec::new();
    for (gi, group) in pages.chunks(10).enumerate() {
        let start_page = gi * 10 + 1;
        let end_page = start_page + group.len() - 1;
        let title = if start_page == end_page {
            ::djg_l10n::t!("第 {} 页", start_page)
        } else {
            ::djg_l10n::t!("第 {}–{} 页", start_page, end_page)
        };
        let mut md = String::new();
        for (offset, page) in group.iter().enumerate() {
            if offset > 0 {
                md.push_str("\n\n");
            }
            md.push_str(&format!("## {}\n\n", ::djg_l10n::t!("第 {} 页", start_page + offset)));
            let text = page.trim();
            if text.is_empty() {
                md.push_str(::djg_l10n::t!("*（本页未提取到文字，可能是扫描页）*"));
            } else {
                md.push_str(text);
            }
        }
        sections.push(PreviewSection { title, markdown: truncate_preview(&md, MAX_PREVIEW_CHARS) });
    }
    Ok(sections)
}

/// 把 CSV / TSV 文本解析为记录列表，支持 RFC4180 引号、字段内换行与分隔符、`""` 转义及 UTF-8 BOM。
fn parse_csv_records(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);
    let mut chars = text.chars().peekable();
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_touched = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() && !field_touched => {
                in_quotes = true;
                field_touched = true;
            }
            c if c == delimiter => {
                row.push(std::mem::take(&mut field));
                field_touched = false;
            }
            '\r' | '\n' => {
                if ch == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                if row.iter().any(|c| !c.trim().is_empty()) {
                    records.push(std::mem::take(&mut row));
                } else {
                    row.clear();
                }
                field_touched = false;
            }
            _ => {
                field.push(ch);
                field_touched = true;
            }
        }
    }
    if field_touched || !row.is_empty() || !field.is_empty() {
        row.push(field);
        if row.iter().any(|c| !c.trim().is_empty()) {
            records.push(row);
        }
    }
    records
}

/// 把 CSV / TSV 文本渲染为只读 Markdown 表格（首行表头，最多 2000 行数据 × 64 列，去掉全空尾列）。
pub fn csv_markdown_preview(text: &str, delimiter: char) -> String {
    const MAX_CSV_ROWS: usize = 2_000;
    const MAX_CSV_COLS: usize = 64;
    let records = parse_csv_records(text, delimiter);
    if records.is_empty() {
        return ::djg_l10n::t!("没有可预览的表格内容").to_string();
    }
    let clean =
        |s: &str| s.replace("\r\n", "\n").replace('|', "\\|").replace(['\r', '\n', '\t'], " ").trim().to_string();
    let hit_col_limit = records.iter().any(|row| row.iter().skip(MAX_CSV_COLS).any(|c| !clean(c).is_empty()));
    let mut cols = records.iter().map(|r| r.len().min(MAX_CSV_COLS)).max().unwrap_or(1).max(1);
    while cols > 1 && records.iter().all(|r| r.get(cols - 1).is_none_or(|c| clean(c).is_empty())) {
        cols -= 1;
    }

    let header = &records[0];
    let header_cells: Vec<String> = (0..cols)
        .map(|i| {
            let cell = clean(header.get(i).map(|s| s.as_str()).unwrap_or(""));
            if cell.is_empty() { ::djg_l10n::t!("列 {}", i + 1) } else { cell }
        })
        .collect();
    let mut out = String::new();
    out.push_str(&format!("| {} |\n", header_cells.join(" | ")));
    out.push_str(&format!("| {} |\n", vec!["---"; cols].join(" | ")));
    let data_rows = &records[1..];
    for row in data_rows.iter().take(MAX_CSV_ROWS) {
        let cells: Vec<String> = (0..cols).map(|i| clean(row.get(i).map(|s| s.as_str()).unwrap_or(""))).collect();
        out.push_str(&format!("| {} |\n", cells.join(" | ")));
    }
    if data_rows.len() > MAX_CSV_ROWS {
        out.push_str(&format!("\n*{}\n", ::djg_l10n::t!("（行数过多，仅预览前 {n} 行数据）"; n: MAX_CSV_ROWS)));
    }
    if hit_col_limit {
        out.push_str(&format!("\n*{}\n", ::djg_l10n::t!("（列数过多，仅预览前 {n} 列）"; n: MAX_CSV_COLS)));
    }
    truncate_preview(&out, MAX_PREVIEW_CHARS)
}

/// 在 docx / pptx 中替换文字并另存为不存在的新文件，原文件保持不变，返回替换次数。
pub fn replace_text_to_new_file(source: &Path, output: &Path, find: &str, replace: &str) -> Result<usize, String> {
    let ext_of = |p: &Path| p.extension().and_then(|s| s.to_str()).map(|s| s.to_ascii_lowercase()).unwrap_or_default();
    let src_ext = ext_of(source);
    let out_ext = ext_of(output);
    if !matches!(src_ext.as_str(), "docx" | "pptx") || src_ext != out_ext {
        return Err(::djg_l10n::t!("只支持对同格式的 docx 或 pptx 文件替换并另存").to_string());
    }
    if find.is_empty() {
        return Err(::djg_l10n::t!("请先填写查找内容").to_string());
    }
    if !source.is_file() {
        return Err(::djg_l10n::t!("找不到要替换的原文件").to_string());
    }

    let src_canon = std::fs::canonicalize(source).map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?;
    let out_abs = if output.is_absolute() {
        output.to_path_buf()
    } else {
        std::env::current_dir().map_err(|e| ::djg_l10n::t!("读取文件失败：{e}"; e: e))?.join(output)
    };
    let out_norm = match (out_abs.parent().and_then(|p| std::fs::canonicalize(p).ok()), out_abs.file_name()) {
        (Some(dir), Some(name)) => dir.join(name),
        _ => out_abs,
    };
    if src_canon == out_norm {
        return Err(::djg_l10n::t!("另存路径不能与原文件相同").to_string());
    }
    if std::fs::symlink_metadata(output).is_ok() {
        return Err(::djg_l10n::t!("目标文件已经存在，未覆盖原文件").to_string());
    }

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<usize, String> {
        let mut doc = office_oxide::edit::EditableDocument::open(source)
            .map_err(|e| ::djg_l10n::t!("打开文档失败：{e}"; e: e))?;
        let count = doc.replace_text(find, replace).map_err(|e| ::djg_l10n::t!("替换文字失败：{e}"; e: e))?;
        if count == 0 {
            return Err(::djg_l10n::t!("没有找到要替换的文字，未生成新文件。").to_string());
        }
        let mut cursor = Cursor::new(Vec::new());
        doc.write_to(&mut cursor).map_err(|e| ::djg_l10n::t!("生成新文档失败：{e}"; e: e))?;
        let bytes = cursor.into_inner();
        if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent).map_err(|e| ::djg_l10n::t!("创建目录失败：{e}"; e: e))?;
        }
        djg_core::tool::save_file(output, None, &bytes).map_err(|e| ::djg_l10n::t!("另存新文件失败：{e}"; e: e))?;
        Ok(count)
    }));
    match result {
        Ok(res) => res,
        Err(_) => Err(::djg_l10n::t!("替换文档文字失败，文件可能已损坏").to_string()),
    }
}

fn parse_docx(bytes: &[u8]) -> Result<String, String> {
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).map_err(|e| ::djg_l10n::t!("解析 DOCX 文件失败：{e}"; e: e))?;
    let mut xml = String::new();
    archive
        .by_name("word/document.xml")
        .map_err(|e| ::djg_l10n::t!("DOCX 缺少正文内容：{e}"; e: e))?
        .take(MAX_XML_BYTES)
        .read_to_string(&mut xml)
        .map_err(|e| ::djg_l10n::t!("读取 DOCX 正文失败：{e}"; e: e))?;
    extract_xml_text(&xml, &["w:t"], &["w:p", "w:tr"], &["w:br"], &["w:tab", "w:tc"])
}

fn parse_pptx(bytes: &[u8]) -> Result<String, String> {
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).map_err(|e| ::djg_l10n::t!("解析 PPTX 文件失败：{e}"; e: e))?;
    let mut slides: Vec<(usize, String)> = archive
        .file_names()
        .filter_map(|name| {
            let name = name.ok()?;
            let rest = name.strip_prefix("ppt/slides/slide")?.strip_suffix(".xml")?;
            let index = rest.parse::<usize>().ok()?;
            Some((index, name.into_owned()))
        })
        .collect();
    slides.sort_by_key(|(idx, _)| *idx);
    let mut out = String::new();
    let mut total_xml_bytes = 0u64;
    let mut total_chars = 0usize;
    for (idx, entry_name) in slides.into_iter().take(MAX_PPTX_SLIDES) {
        if total_xml_bytes >= MAX_TOTAL_XML_BYTES || total_chars > MAX_TEXT_CHARS {
            break;
        }
        let remaining = (MAX_TOTAL_XML_BYTES - total_xml_bytes).min(MAX_XML_BYTES);
        let Ok(entry) = archive.by_name(&entry_name) else { continue };
        let mut xml = String::new();
        if entry.take(remaining).read_to_string(&mut xml).is_err() {
            continue;
        }
        total_xml_bytes += xml.len() as u64;
        let body = extract_xml_text(&xml, &["a:t"], &["a:p"], &["a:br"], &["a:tab"])?;
        if body.trim().is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
            total_chars += 2;
        }
        let block = format!("## Slide {idx}\n{body}");
        total_chars += block.chars().count();
        out.push_str(&block);
    }
    Ok(out)
}

fn parse_opendocument(bytes: &[u8]) -> Result<String, String> {
    let mut archive =
        ZipArchive::new(Cursor::new(bytes)).map_err(|e| ::djg_l10n::t!("解析 OpenDocument 文件失败：{e}"; e: e))?;
    let mut xml = String::new();
    archive
        .by_name("content.xml")
        .map_err(|e| ::djg_l10n::t!("文档缺少正文内容：{e}"; e: e))?
        .take(MAX_XML_BYTES)
        .read_to_string(&mut xml)
        .map_err(|e| ::djg_l10n::t!("读取文档正文失败：{e}"; e: e))?;
    extract_xml_text(
        &xml,
        &["text:p", "text:h", "text:span"],
        &["text:p", "text:h", "table:table-row"],
        &["text:line-break"],
        &["text:tab", "table:table-cell"],
    )
}

fn parse_pdf(bytes: &[u8]) -> Result<String, String> {
    let result = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(bytes));
    match result {
        Ok(Ok(text)) => Ok(text),
        Ok(Err(e)) => Err(::djg_l10n::t!("解析 PDF 文件失败：{e}"; e: e)),
        Err(_) => Err(::djg_l10n::t!("解析 PDF 文件失败（文件可能已损坏或受密码保护）").to_string()),
    }
}

fn extract_xml_text(
    xml: &str,
    text_tags: &[&str],
    para_tags: &[&str],
    br_tags: &[&str],
    tab_tags: &[&str],
) -> Result<String, String> {
    let mut reader = XmlReader::from_str(xml);
    let mut out = String::new();
    let mut in_text = 0usize;
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) => {
                let name = e.name();
                let name = name.as_ref();
                if text_tags.contains(&name) {
                    in_text += 1;
                } else if tab_tags.contains(&name) {
                    if !out.ends_with('\n') && !out.is_empty() && !out.ends_with('\t') {
                        out.push('\t');
                    }
                } else if br_tags.contains(&name) {
                    out.push('\n');
                }
            }
            Ok(XmlEvent::Empty(e)) => {
                let name = e.name();
                let name = name.as_ref();
                if tab_tags.contains(&name) {
                    if !out.ends_with('\n') && !out.is_empty() && !out.ends_with('\t') {
                        out.push('\t');
                    }
                } else if br_tags.contains(&name) {
                    out.push('\n');
                }
            }
            Ok(XmlEvent::End(e)) => {
                let name = e.name();
                let name = name.as_ref();
                if text_tags.contains(&name) {
                    in_text = in_text.saturating_sub(1);
                }
                if para_tags.contains(&name) && !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
            }
            Ok(XmlEvent::Text(t)) if in_text > 0 => {
                out.push_str(&t);
            }
            Ok(XmlEvent::GeneralRef(r)) if in_text > 0 => {
                if let Ok(Some(ch)) = r.resolve_char_ref() {
                    out.push(ch);
                } else {
                    match &*r {
                        "amp" => out.push('&'),
                        "lt" => out.push('<'),
                        "gt" => out.push('>'),
                        "quot" => out.push('"'),
                        "apos" => out.push('\''),
                        _ => {}
                    }
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => return Err(::djg_l10n::t!("解析文档 XML 失败：{e}"; e: e)),
            _ => {}
        }
    }
    Ok(out.trim().to_string())
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn 纯文本与未知扩展名内容嗅探() {
        let dir = std::env::temp_dir().join(format!("djg-parse-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();

        let md = dir.join("notes.md");
        std::fs::write(&md, "# 标题\n\n你好世界").unwrap();
        let parsed = parse_file(&md).unwrap();
        assert_eq!(parsed.kind, "markdown");
        assert_eq!(parsed.text, "# 标题\n\n你好世界");
        assert!(!parsed.truncated);

        // 无扩展名但内容是纯文本：通过嗅探识别
        let unknown = dir.join("DATAFILE");
        std::fs::write(&unknown, "hello plain text\nline 2").unwrap();
        let parsed = parse_file(&unknown).unwrap();
        assert_eq!(parsed.kind, "text");
        assert!(parsed.to_context_block().contains("<file name=\"DATAFILE\" type=\"text\">"));

        // 含 NUL 字节的二进制文件应拒绝
        let bin = dir.join("blob.bin");
        std::fs::write(&bin, [0u8, 1, 2, 3]).unwrap();
        assert!(parse_file(&bin).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 解析docx与pptx的xml正文() {
        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("word/document.xml", opts).unwrap();
            zw.write_all(
                br#"<w:document><w:body><w:p><w:r><w:t>Hello &amp; </w:t></w:r><w:r><w:t>World</w:t></w:r></w:p><w:p><w:r><w:t>Line 2</w:t></w:r></w:p></w:body></w:document>"#,
            )
            .unwrap();
            zw.finish().unwrap();
        }
        let text = parse_docx(&buf.into_inner()).unwrap();
        assert_eq!(text, "Hello & World\nLine 2");

        let mut pbuf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut pbuf);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("ppt/slides/slide2.xml", opts).unwrap();
            zw.write_all(br#"<p:sld><a:p><a:r><a:t>Second</a:t></a:r></a:p></p:sld>"#).unwrap();
            zw.start_file("ppt/slides/slide1.xml", opts).unwrap();
            zw.write_all(br#"<p:sld><a:p><a:r><a:t>First</a:t></a:r></a:p></p:sld>"#).unwrap();
            zw.finish().unwrap();
        }
        let pptx = parse_pptx(&pbuf.into_inner()).unwrap();
        assert_eq!(pptx, "## Slide 1\nFirst\n\n## Slide 2\nSecond");
    }

    #[test]
    fn 预览表格渲染markdown表格并转义竖线与换行() {
        let dir = std::env::temp_dir().join(format!("djg-preview-xlsx-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.xlsx");

        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file("[Content_Types].xml", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
        )
        .unwrap();
        zw.start_file("_rels/.rels", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        )
        .unwrap();
        zw.start_file("xl/workbook.xml", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Sales" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        )
        .unwrap();
        zw.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#,
        )
        .unwrap();
        zw.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        zw.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>名称</t></is></c><c r="B1" t="inlineStr"><is><t>说明</t></is></c><c r="C1" t="inlineStr"><is><t></t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>甲|乙</t></is></c><c r="B2" t="inlineStr"><is><t>第一行&#10;第二行</t></is></c><c r="C2"/></row></sheetData></worksheet>"#.as_bytes(),
        )
        .unwrap();
        zw.finish().unwrap();

        assert!(is_office_preview_ext(&path));
        assert!(!is_office_preview_ext(Path::new("a.csv")));
        assert!(!is_office_preview_ext(Path::new("a.txt")));

        let preview = preview_document(&path).unwrap();
        assert!(preview.starts_with("## Sales"), "unexpected preview: {preview}");
        assert!(preview.contains("| 名称 | 说明 |"), "empty trailing column should be trimmed: {preview}");
        assert!(preview.contains("| --- | --- |"), "missing markdown separator: {preview}");
        assert!(preview.contains(r"| 甲\|乙 | 第一行 第二行 |"), "cell must escape pipe and newline: {preview}");

        // 原有 parse_file 行为保持不变：仍是制表符分隔、不按 Markdown 转义
        let parsed = parse_file(&path).unwrap();
        assert!(parsed.text.contains("甲|乙\t第一行 第二行"), "parse_file changed: {}", parsed.text);

        let txt = dir.join("plain.txt");
        std::fs::write(&txt, "hello").unwrap();
        assert!(preview_document(&txt).is_err());
        assert!(preview_document(&dir.join("missing.docx")).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 预览docx经office_oxide输出markdown() {
        let dir = std::env::temp_dir().join(format!("djg-preview-docx-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("doc.docx");

        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file("[Content_Types].xml", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/word/document.xml" ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/></Types>"#,
        )
        .unwrap();
        zw.start_file("_rels/.rels", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>"#,
        )
        .unwrap();
        zw.start_file("word/document.xml", opts).unwrap();
        zw.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?><w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>季度总结</w:t></w:r></w:p><w:p><w:r><w:t>正文第一段</w:t></w:r></w:p></w:body></w:document>"#.as_bytes(),
        )
        .unwrap();
        zw.finish().unwrap();

        let preview = preview_document(&path).unwrap();
        assert!(preview.contains("季度总结"), "docx preview missing heading text: {preview}");
        assert!(preview.contains("正文第一段"), "docx preview missing body text: {preview}");
        assert!(is_office_preview_ext(Path::new("a.doc")) && is_office_preview_ext(Path::new("a.ppt")));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 预览超长文本按字符截断并提示() {
        let raw = "中".repeat(MAX_PREVIEW_CHARS + 10);
        let cut = truncate_preview(&raw, MAX_PREVIEW_CHARS);
        assert!(cut.chars().count() > MAX_PREVIEW_CHARS);
        assert!(cut.starts_with(&"中".repeat(100)));
        assert!(cut.contains(::djg_l10n::t!("（预览内容过长已截断，完整内容请点击「用默认应用打开」查看）")));
        assert_eq!(truncate_preview("短文本", MAX_PREVIEW_CHARS), "短文本");
    }

    #[test]
    fn csv预览支持引号换行转义bom与截断提示() {
        let input = "\u{FEFF}名称,说明,\r\n\"甲,乙\",\"第一行\n第二行 \"\"引号\"\"\",\n|管道|,\"换\r\n行\",\n";
        let md = csv_markdown_preview(input, ',');
        assert!(md.starts_with("| 名称 | 说明 |\n| --- | --- |"), "unexpected header: {md}");
        assert!(md.contains("| 甲,乙 | 第一行 第二行 \"引号\" |"), "quoted field failed: {md}");
        assert!(md.contains(r"| \|管道\| | 换 行 |"), "pipe escape failed: {md}");
        assert!(!md.contains("尾空列"), "all-empty trailing column should be dropped: {md}");

        let no_header = csv_markdown_preview(",值\n甲,乙\n", ',');
        assert!(
            no_header.starts_with(&format!("| {} | 值 |", ::djg_l10n::t!("列 {}", 1))),
            "empty header should get 列 N: {no_header}"
        );

        let tsv = csv_markdown_preview("列A\t列B\n1\t\"2\t3\"\n", '\t');
        assert!(tsv.contains("| 1 | 2 3 |"), "tsv delimiter failed: {tsv}");

        let mut big = String::from("h1,h2\n");
        for i in 0..2_050 {
            big.push_str(&format!("{i},x\n"));
        }
        let big_md = csv_markdown_preview(&big, ',');
        assert!(big_md.contains("2000"), "row limit hint missing: {}", &big_md[big_md.len() - 200..]);
        assert!(!big_md.contains("| 2049 |"), "rows beyond limit should be omitted");

        let wide: String = std::iter::repeat_n("x", 70).collect::<Vec<_>>().join(",");
        let wide_md = csv_markdown_preview(&wide, ',');
        assert!(wide_md.contains("64"), "col limit hint missing");

        assert_eq!(csv_markdown_preview("", ','), ::djg_l10n::t!("没有可预览的表格内容"));
    }

    #[test]
    fn 分节预览多工作表跳过空表且每表独立() {
        let dir = std::env::temp_dir().join(format!("djg-sections-xlsx-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("multi.xlsx");

        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file("[Content_Types].xml", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/><Override PartName="/xl/worksheets/sheet3.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#,
        )
        .unwrap();
        zw.start_file("_rels/.rels", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#,
        )
        .unwrap();
        zw.start_file("xl/workbook.xml", opts).unwrap();
        zw.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="一月" sheetId="1" r:id="rId1"/><sheet name="空表" sheetId="2" r:id="rId2"/><sheet name="二月" sheetId="3" r:id="rId3"/></sheets></workbook>"#.as_bytes(),
        )
        .unwrap();
        zw.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
        zw.write_all(
            br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/><Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/><Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet3.xml"/></Relationships>"#,
        )
        .unwrap();
        zw.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
        zw.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>月份</t></is></c><c r="B1" t="inlineStr"><is><t>金额</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>一月数据</t></is></c></row></sheetData></worksheet>"#.as_bytes(),
        )
        .unwrap();
        zw.start_file("xl/worksheets/sheet2.xml", opts).unwrap();
        zw.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData/></worksheet>"#.as_bytes(),
        )
        .unwrap();
        zw.start_file("xl/worksheets/sheet3.xml", opts).unwrap();
        zw.write_all(
            r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>二月数据</t></is></c></row></sheetData></worksheet>"#.as_bytes(),
        )
        .unwrap();
        zw.finish().unwrap();

        let sections = preview_sections(&path).unwrap();
        assert_eq!(sections.len(), 2, "empty sheet must be skipped: {sections:?}");
        assert_eq!(sections[0].title, "一月");
        assert_eq!(sections[1].title, "二月");
        assert!(sections[1].markdown.contains("二月数据"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 替换文字另存新文件保留原件且不覆盖已有文件() {
        use office_oxide::DocumentFormat;

        let dir = std::env::temp_dir().join(format!("djg-replace-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("原稿.docx");
        office_oxide::create::create_from_markdown_to_writer(
            "# 季度总结\n\n收入增长了 20%，本季度收入翻倍。",
            DocumentFormat::Docx,
            std::fs::File::create(&src).unwrap(),
        )
        .unwrap();

        let original_bytes = std::fs::read(&src).unwrap();
        let out = dir.join("已修改.docx");
        let count = replace_text_to_new_file(&src, &out, "收入", "营收").unwrap();
        assert_eq!(count, 2, "expected two replacements");
        assert_eq!(std::fs::read(&src).unwrap(), original_bytes, "source bytes must not change");
        let new_md = preview_document(&out).unwrap();
        assert!(new_md.contains("营收增长了 20%"), "replaced text missing: {new_md}");
        assert!(!new_md.contains("收入增长了"), "old text still present: {new_md}");

        // 已存在的输出拒绝覆盖
        assert!(replace_text_to_new_file(&src, &out, "收入", "营收").is_err());
        assert_eq!(preview_document(&out).unwrap(), new_md);

        // 0 匹配不生成文件
        let miss = dir.join("不应生成.docx");
        assert!(replace_text_to_new_file(&src, &miss, "绝不存在的词XYZ", "替换").is_err());
        assert!(!miss.exists());

        // 同路径与不同扩展名拒绝
        assert!(replace_text_to_new_file(&src, &src, "收入", "营收").is_err());
        assert!(replace_text_to_new_file(&src, &dir.join("错扩展.pptx"), "收入", "营收").is_err());
        assert_eq!(std::fs::read(&src).unwrap(), original_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 生成带 N 页 Helvetica 文本 `PageNumber{n}` 的合法 PDF，精确计算对象偏移与 xref。
    fn n_page_pdf_bytes(count: usize) -> Vec<u8> {
        let kids = (0..count).map(|i| format!("{} 0 R", 3 + i)).collect::<Vec<_>>().join(" ");
        let mut objs = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {count} >>"),
        ];
        for i in 0..count {
            objs.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 {} 0 R >> >> /Contents {} 0 R >>",
                count + 3,
                count + 4 + i
            ));
        }
        objs.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());
        for i in 0..count {
            let stream = format!("BT /F1 24 Tf 72 720 Td (PageNumber{}) Tj ET", i + 1);
            objs.push(format!("<< /Length {} >>\nstream\n{stream}\nendstream", stream.len()));
        }
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objs.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref_pos = out.len();
        let mut tail = format!("xref\n0 {}\n0000000000 65535 f \n", objs.len() + 1);
        for off in offsets {
            tail.push_str(&format!("{off:010} 00000 n \n"));
        }
        tail.push_str(&format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n", objs.len() + 1));
        out.extend_from_slice(tail.as_bytes());
        out
    }

    #[test]
    fn 分节预览pdf按十页分组且保留页码() {
        let dir = std::env::temp_dir().join(format!("djg-pdf-sec-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pdf = dir.join("eleven.pdf");
        std::fs::write(&pdf, n_page_pdf_bytes(11)).unwrap();

        let sections = preview_sections(&pdf).expect("PDF 分节预览");
        assert_eq!(
            sections.len(),
            2,
            "11 页 PDF 应分为两组：{:?}",
            sections.iter().map(|s| &s.title).collect::<Vec<_>>()
        );
        assert!(sections[0].title.contains('1') && sections[0].title.contains("10"), "{}", sections[0].title);
        assert!(sections[1].title.contains("11"), "{}", sections[1].title);
        assert!(
            sections[0].markdown.contains(&format!("## {}", ::djg_l10n::t!("第 {} 页", 1)))
                && sections[0].markdown.contains("PageNumber10"),
            "{}",
            sections[0].markdown
        );
        assert!(!sections[0].markdown.contains("PageNumber11"), "第 11 页不应混进前 10 页组");
        assert!(
            sections[1].markdown.contains(&format!("## {}", ::djg_l10n::t!("第 {} 页", 11)))
                && sections[1].markdown.contains("PageNumber11"),
            "{}",
            sections[1].markdown
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn 分节预览pptx逐页独立成节() {
        let dir = std::env::temp_dir().join(format!("djg-ppt-sec-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pptx = dir.join("deck.pptx");
        let mut buf = std::io::Cursor::new(Vec::new());
        office_oxide::create::create_from_markdown_to_writer(
            "# 封面标题\n\n开场要点\n\n# 市场分析\n\n增长两成\n\n# 行动计划\n\n下月推进",
            office_oxide::format::DocumentFormat::Pptx,
            &mut buf,
        )
        .expect("生成三页 PPTX");
        std::fs::write(&pptx, buf.into_inner()).unwrap();

        let sections = preview_sections(&pptx).expect("PPT 分节预览");
        assert_eq!(sections.len(), 3, "三页 PPT 应有三个 section：{:?}", sections);
        assert!(sections[0].title.contains("封面"), "{}", sections[0].title);
        assert!(sections[1].title.contains("市场"), "{}", sections[1].title);
        assert!(sections[2].title.contains("行动"), "{}", sections[2].title);
        assert!(
            sections[1].markdown.contains("增长") && !sections[1].markdown.contains("下月推进"),
            "{}",
            sections[1].markdown
        );
        assert!(sections[2].markdown.contains("下月推进"), "{}", sections[2].markdown);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
