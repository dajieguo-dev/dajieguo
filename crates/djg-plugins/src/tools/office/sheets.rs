use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read, Write};
use std::path::Path;

use calamine::{Data, Range, Reader, open_workbook_auto_from_rs};
use office_oxide::DocumentFormat;
use office_oxide::create::create_from_markdown_to_writer;
use office_oxide::edit::EditableDocument;
use office_oxide::xlsx::edit::CellValue;
use office_oxide::xlsx::write::{CellData, CellStyle, XlsxWriter};
use quick_xml::Reader as XmlReader;
use quick_xml::events::Event as XmlEvent;
use serde::Deserialize;
use serde_json::{Value, json};
use zip::read::ZipArchive;
use zip::write::{SimpleFileOptions, ZipWriter};

#[derive(Debug, Clone)]
pub(crate) struct SheetReadOptions {
    pub sheet: Option<String>,
    pub range: Option<String>,
    pub include_formulas: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SheetInput {
    pub name: String,
    pub rows: Vec<Vec<Value>>,
    #[serde(default)]
    pub column_widths: Option<Vec<f64>>,
    #[serde(default)]
    pub header_rows: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CellEdit {
    pub sheet: Value,
    pub cell: String,
    pub value: Value,
}

const MAX_READ_COLS: usize = 200;
const MAX_READ_ROWS: usize = 20_000;
const MAX_WRITE_CELLS: usize = 200_000;
const MAX_EDIT_ADD_CELLS: usize = 200_000;
const EXCEL_MAX_ROWS: u32 = 1_048_576;
const EXCEL_MAX_COLS: u32 = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct A1Range {
    r1: u32,
    c1: u32,
    r2: u32,
    c2: u32,
}

#[derive(Debug, Clone)]
struct CellOut {
    display: String,
    value: Value,
    formula: Option<String>,
}

#[derive(Debug)]
struct GridView {
    rows: Vec<Vec<CellOut>>,
    truncated_cols: bool,
    truncated_rows: bool,
}

fn col_letters(mut col1: u32) -> String {
    let mut buf = Vec::new();
    while col1 > 0 {
        col1 -= 1;
        buf.push(b'A' + (col1 % 26) as u8);
        col1 /= 26;
    }
    buf.reverse();
    String::from_utf8(buf).unwrap_or_default()
}

fn canonical_cell_ref(row0: u32, col0: u32) -> String {
    format!("{}{}", col_letters(col0 + 1), row0 + 1)
}

fn parse_a1_cell(raw: &str) -> Result<(u32, u32), String> {
    let s = raw.trim().replace('$', "");
    let upper = s.to_ascii_uppercase();
    let letters: usize = upper.bytes().take_while(|b| b.is_ascii_alphabetic()).count();
    if letters == 0 || letters == upper.len() {
        return Err(::djg_l10n::t!("无效的单元格引用「{}」，应为如 A1、B2 的单格地址。", raw));
    }
    let (col_part, row_part) = upper.split_at(letters);
    if !row_part.bytes().all(|b| b.is_ascii_digit()) {
        return Err(::djg_l10n::t!("无效的单元格引用「{}」，应为如 A1、B2 的单格地址。", raw));
    }
    let mut col1: u32 = 0;
    for b in col_part.bytes() {
        col1 = col1
            .checked_mul(26)
            .and_then(|v| v.checked_add(u32::from(b - b'A' + 1)))
            .ok_or_else(|| ::djg_l10n::t!("单元格引用「{}」超出有效列范围。", raw))?;
    }
    let row1: u32 = row_part.parse().map_err(|_| ::djg_l10n::t!("单元格引用「{}」超出有效行范围。", raw))?;
    if !(1..=EXCEL_MAX_COLS).contains(&col1) || !(1..=EXCEL_MAX_ROWS).contains(&row1) {
        return Err(::djg_l10n::t!("单元格引用「{}」超出 Excel 有效行列范围（A1:XFD1048576）。", raw));
    }
    Ok((row1 - 1, col1 - 1))
}

fn parse_a1_range(raw: &str) -> Result<A1Range, String> {
    let s = raw.trim();
    let parts: Vec<&str> = s.split(':').collect();
    match parts.as_slice() {
        [single] => {
            let (r, c) = parse_a1_cell(single)?;
            Ok(A1Range { r1: r, c1: c, r2: r, c2: c })
        }
        [a, b] => {
            let (ra, ca) = parse_a1_cell(a)?;
            let (rb, cb) = parse_a1_cell(b)?;
            Ok(A1Range { r1: ra.min(rb), c1: ca.min(cb), r2: ra.max(rb), c2: ca.max(cb) })
        }
        _ => Err(::djg_l10n::t!("无效的区域「{}」，支持如 B2:D10 或 A1 的 A1 表示法。", raw)),
    }
}

fn data_to_json(d: &Data) -> Value {
    match d {
        Data::Int(i) => json!(i),
        Data::Float(f) if f.is_finite() => json!(f),
        Data::Bool(b) => json!(b),
        Data::Empty => Value::Null,
        other => Value::String(other.to_string()),
    }
}

fn cell_out_empty(c: &CellOut) -> bool {
    if c.formula.is_some() {
        return false;
    }
    match &c.value {
        Value::Null => true,
        Value::String(s) => s.is_empty(),
        _ => false,
    }
}

fn trim_grid(rows: Vec<Vec<CellOut>>, truncated_cols: bool, truncated_rows: bool) -> GridView {
    let mut rows = rows;
    while rows.last().is_some_and(|r| r.iter().all(cell_out_empty)) {
        rows.pop();
    }
    let mut max_col = 0usize;
    let mut found = false;
    for row in &rows {
        for (idx, cell) in row.iter().enumerate() {
            if !cell_out_empty(cell) && idx >= max_col {
                max_col = idx;
                found = true;
            }
        }
    }
    if !found {
        return GridView { rows: Vec::new(), truncated_cols, truncated_rows };
    }
    for row in &mut rows {
        row.truncate(max_col + 1);
        row.resize_with(max_col + 1, || CellOut { display: String::new(), value: Value::Null, formula: None });
    }
    GridView { rows, truncated_cols, truncated_rows }
}

/// 按绝对行列坐标对齐 values 与 formulas（两者的 Range 起点都可能不是 A1，且互不相同）。
fn grid_from_ranges(values: &Range<Data>, formulas: Option<&Range<String>>, filter: Option<A1Range>) -> GridView {
    let Some((vsr, vsc)) = values.start() else {
        return GridView { rows: Vec::new(), truncated_cols: false, truncated_rows: false };
    };
    let (ver, vec_end) = values.end().unwrap_or((vsr, vsc));
    let (r1, c1, r2, c2) = match filter {
        Some(f) => (f.r1, f.c1, f.r2, f.c2),
        None => (vsr, vsc, ver, vec_end),
    };
    let last_req_row = r2;
    let last_req_col = c2;
    let row_cap = r1.saturating_add(MAX_READ_ROWS as u32 - 1);
    let col_cap = c1.saturating_add(MAX_READ_COLS as u32 - 1);
    let end_row = r2.min(row_cap);
    let end_col = c2.min(col_cap);
    let f_pos = formulas.and_then(|fr| fr.start().map(|s| (fr, s.0, s.1, fr.end().unwrap_or(s))));
    let mut rows = Vec::with_capacity((end_row.saturating_sub(r1) + 1) as usize);
    for r in r1..=end_row {
        let mut row = Vec::with_capacity((end_col.saturating_sub(c1) + 1) as usize);
        for c in c1..=end_col {
            let cell = if (vsr..=ver).contains(&r) && (vsc..=vec_end).contains(&c) {
                values.get(((r - vsr) as usize, (c - vsc) as usize))
            } else {
                None
            };
            let (display, value) = match cell {
                Some(d) => (d.to_string(), data_to_json(d)),
                None => (String::new(), Value::Null),
            };
            let formula = f_pos.and_then(|(fr, fsr, fsc, (fer, fec))| {
                if (fsr..=fer).contains(&r) && (fsc..=fec).contains(&c) {
                    fr.get(((r - fsr) as usize, (c - fsc) as usize))
                        .map(|s| s.trim().strip_prefix('=').unwrap_or(s.trim()).to_string())
                        .filter(|s| !s.is_empty())
                } else {
                    None
                }
            });
            row.push(CellOut { display, value, formula });
        }
        rows.push(row);
    }
    trim_grid(
        rows,
        last_req_col.saturating_sub(c1) >= MAX_READ_COLS as u32,
        last_req_row.saturating_sub(r1) >= MAX_READ_ROWS as u32,
    )
}

fn grid_from_strings(rows: Vec<Vec<String>>) -> GridView {
    let converted = rows
        .into_iter()
        .map(|row| {
            row.into_iter().map(|s| CellOut { display: s.clone(), value: Value::String(s), formula: None }).collect()
        })
        .collect();
    trim_grid(converted, false, false)
}

/// 轻量 RFC4180 解析器：支持 BOM、引号内分隔符/换行、`""` 转义、CRLF 与 LF。
fn parse_delimited(bytes: &[u8], delim: u8) -> Vec<Vec<String>> {
    let data = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field: Vec<u8> = Vec::new();
    let mut i = 0usize;
    let mut in_quotes = false;
    let mut field_started = false;
    let mut record_touched = false;

    let finish_field = |record: &mut Vec<String>, field: &mut Vec<u8>, started: &mut bool| {
        record.push(String::from_utf8_lossy(field).into_owned());
        field.clear();
        *started = false;
    };

    while i < data.len() {
        let b = data[i];
        if in_quotes {
            if b == b'"' {
                if data.get(i + 1) == Some(&b'"') {
                    field.push(b'"');
                    i += 2;
                    continue;
                }
                in_quotes = false;
                i += 1;
                continue;
            }
            field.push(b);
            i += 1;
            continue;
        }
        if b == b'"' && !field_started && field.is_empty() {
            in_quotes = true;
            field_started = true;
            record_touched = true;
            i += 1;
            continue;
        }
        if b == delim {
            finish_field(&mut record, &mut field, &mut field_started);
            record_touched = true;
            i += 1;
            continue;
        }
        if b == b'\r' || b == b'\n' {
            if b == b'\r' && data.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
            if record_touched || !record.is_empty() || !field.is_empty() {
                finish_field(&mut record, &mut field, &mut field_started);
                records.push(std::mem::take(&mut record));
            }
            record_touched = false;
            i += 1;
            continue;
        }
        field.push(b);
        field_started = true;
        record_touched = true;
        i += 1;
    }
    if record_touched || !record.is_empty() || !field.is_empty() {
        finish_field(&mut record, &mut field, &mut field_started);
        records.push(record);
    }
    records
}

fn write_csv_field(out: &mut String, text: &str) {
    if text.contains([',', '"', '\n', '\r']) {
        out.push('"');
        for ch in text.chars() {
            if ch == '"' {
                out.push('"');
            }
            out.push(ch);
        }
        out.push('"');
    } else {
        out.push_str(text);
    }
}

fn rows_to_csv(rows: &[Vec<String>]) -> Vec<u8> {
    let mut out = String::new();
    for (idx, row) in rows.iter().enumerate() {
        if idx > 0 {
            out.push_str("\r\n");
        }
        for (c, text) in row.iter().enumerate() {
            if c > 0 {
                out.push(',');
            }
            write_csv_field(&mut out, text);
        }
    }
    out.into_bytes()
}

fn cell_render_text(cell: &CellOut, include_formulas: bool) -> String {
    if include_formulas && let Some(f) = &cell.formula {
        return if cell.display.trim().is_empty() { format!("={f}") } else { format!("{} (={f})", cell.display) };
    }
    cell.display.clone()
}

fn md_escape(text: &str) -> String {
    text.replace('|', "\\|").replace("\r\n", "\n").replace(['\r', '\n'], "<br>")
}

fn tsv_escape(text: &str) -> String {
    text.replace('\t', " ").replace("\r\n", " ").replace(['\r', '\n'], " ")
}

pub(crate) fn read_spreadsheet(
    path: &Path,
    bytes: &[u8],
    opts: &SheetReadOptions,
    format: &str,
) -> Result<String, String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let filter = opts.range.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(parse_a1_range).transpose()?;
    let format = match format.trim().to_ascii_lowercase().as_str() {
        "" | "markdown" | "md" => "markdown",
        "tsv" => "tsv",
        "json" => "json",
        other => return Err(::djg_l10n::t!("不支持的表格输出格式「{}」，请用 markdown、tsv 或 json。", other)),
    };

    let mut sheets: Vec<(String, GridView)> = Vec::new();
    if ext == "csv" || ext == "tsv" {
        if let Some(want) = &opts.sheet {
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            if want != "Sheet1" && want != stem {
                return Err(::djg_l10n::t!("CSV/TSV 文件只有一张表「Sheet1」，没有工作表「{}」。", want));
            }
        }
        let delim = if ext == "tsv" { b'\t' } else { b',' };
        let rows = parse_delimited(bytes, delim);
        sheets.push(("Sheet1".to_string(), grid_from_strings(rows)));
    } else {
        let mut wb = open_workbook_auto_from_rs(Cursor::new(bytes.to_vec()))
            .map_err(|e| ::djg_l10n::t!("无法解析表格文件：{e}", e.to_string()))?;
        let all_names = wb.sheet_names();
        let names: Vec<String> = match &opts.sheet {
            Some(want) => {
                if !all_names.iter().any(|n| n == want) {
                    return Err(::djg_l10n::t!(
                        "工作表「{}」不存在，可用工作表：{}",
                        want,
                        if all_names.is_empty() {
                            ::djg_l10n::t!("（无）").to_string()
                        } else {
                            all_names.join(::djg_l10n::t!("、"))
                        }
                    ));
                }
                vec![want.clone()]
            }
            None => all_names,
        };
        for name in names {
            let range = wb.worksheet_range(&name).map_err(|e| ::djg_l10n::t!("读取工作表「{}」失败：{}", name, e))?;
            let formulas = if opts.include_formulas { wb.worksheet_formula(&name).ok() } else { None };
            let grid = grid_from_ranges(&range, formulas.as_ref(), filter);
            sheets.push((name, grid));
        }
    }

    match format {
        "json" => {
            let out: Vec<Value> = sheets
                .iter()
                .map(|(name, grid)| {
                    let rows: Vec<Value> = grid
                        .rows
                        .iter()
                        .map(|row| {
                            Value::Array(
                                row.iter()
                                    .map(|c| match &c.formula {
                                        Some(f) => json!({"value": c.value, "formula": format!("={f}")}),
                                        None => c.value.clone(),
                                    })
                                    .collect(),
                            )
                        })
                        .collect();
                    let mut obj = json!({"name": name, "rows": rows});
                    if grid.truncated_cols || grid.truncated_rows {
                        obj["truncated"] = Value::Bool(true);
                    }
                    obj
                })
                .collect();
            serde_json::to_string(&json!({"sheets": out})).map_err(|e| e.to_string())
        }
        "tsv" => {
            let mut out = String::new();
            for (idx, (name, grid)) in sheets.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                out.push_str(&format!("## {name}\n"));
                for row in &grid.rows {
                    let line: Vec<String> =
                        row.iter().map(|c| tsv_escape(&cell_render_text(c, opts.include_formulas))).collect();
                    out.push_str(&line.join("\t"));
                    out.push('\n');
                }
                if grid.truncated_cols || grid.truncated_rows {
                    out.push_str(&::djg_l10n::t!("（已按上限截断：最多 {} 行、{} 列）", MAX_READ_ROWS, MAX_READ_COLS));
                    out.push('\n');
                }
            }
            Ok(out)
        }
        _ => {
            let mut out = String::new();
            for (idx, (name, grid)) in sheets.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                out.push_str(&format!("## {name}\n\n"));
                if grid.rows.is_empty() {
                    out.push_str(::djg_l10n::t!("（空工作表或无匹配单元格）"));
                    out.push('\n');
                    continue;
                }
                let cols = grid.rows.iter().map(Vec::len).max().unwrap_or(0);
                let render_row = |row: &Vec<CellOut>| {
                    let cells: Vec<String> = (0..cols)
                        .map(|i| {
                            row.get(i)
                                .map(|c| md_escape(&cell_render_text(c, opts.include_formulas)))
                                .unwrap_or_default()
                        })
                        .collect();
                    format!("| {} |\n", cells.join(" | "))
                };
                out.push_str(&render_row(&grid.rows[0]));
                out.push_str(&format!("|{}|\n", vec![" --- "; cols.max(1)].join("|")));
                for row in grid.rows.iter().skip(1) {
                    out.push_str(&render_row(row));
                }
                if grid.truncated_cols || grid.truncated_rows {
                    out.push('\n');
                    out.push_str(&::djg_l10n::t!(
                        "（已按上限截断：最多显示 {} 行、{} 列）",
                        MAX_READ_ROWS,
                        MAX_READ_COLS
                    ));
                    out.push('\n');
                }
            }
            Ok(out)
        }
    }
}

fn sanitize_sheet_names(raw: &[String]) -> Vec<String> {
    let mut used: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(raw.len());
    for (idx, name) in raw.iter().enumerate() {
        let cleaned: String = name
            .chars()
            .map(|c| if matches!(c, ':' | '\\' | '/' | '?' | '*' | '[' | ']') || c.is_control() { '_' } else { c })
            .collect();
        let trimmed = cleaned.trim();
        let base: String =
            if trimmed.is_empty() { format!("Sheet{}", idx + 1) } else { trimmed.chars().take(31).collect() };
        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while used.contains(&candidate.to_lowercase()) {
            let tail = format!("_{suffix}");
            let keep = 31usize.saturating_sub(tail.chars().count());
            let head: String = base.chars().take(keep).collect();
            candidate = format!("{head}{tail}");
            suffix += 1;
        }
        used.insert(candidate.to_lowercase());
        out.push(candidate);
    }
    out
}

fn json_to_xlsx_cell(v: &Value) -> Result<CellData, String> {
    match v {
        Value::Null => Ok(CellData::Empty),
        Value::Bool(b) => Ok(CellData::Boolean(*b)),
        Value::Number(n) => {
            let f = n.as_f64().ok_or_else(|| ::djg_l10n::t!("无效的数字单元格值：{}", n))?;
            if !f.is_finite() {
                return Err(::djg_l10n::t!("不支持非有限数值（NaN/Infinity）写入单元格。").to_string());
            }
            Ok(CellData::Number(f))
        }
        // 普通字符串一律按文本写入，即使以 = 开头也不自动当公式；显式公式用对象表达。
        Value::String(s) => Ok(CellData::String(s.clone())),
        Value::Object(map) => {
            if let Some(f) = map.get("formula") {
                let raw = f
                    .as_str()
                    .ok_or_else(|| ::djg_l10n::t!("单元格对象的 formula 字段必须是字符串。").to_string())?
                    .trim();
                let formula = raw.strip_prefix('=').unwrap_or(raw).to_string();
                if formula.is_empty() {
                    return Err(::djg_l10n::t!("单元格公式不能为空。").to_string());
                }
                if let Some(val) = map.get("value").filter(|v| !v.is_null()) {
                    let cached = json_to_xlsx_cell(val)?;
                    Ok(CellData::FormulaWithValue { formula, cached: Box::new(cached) })
                } else {
                    Ok(CellData::Formula(formula))
                }
            } else if let Some(t) = map.get("text") {
                t.as_str()
                    .map(|s| CellData::String(s.to_string()))
                    .ok_or_else(|| ::djg_l10n::t!("单元格对象的 text 字段必须是字符串。").to_string())
            } else {
                Err(::djg_l10n::t!("不支持的单元格对象，请使用 formula 或 text 字段。").to_string())
            }
        }
        other => Err(::djg_l10n::t!("不支持的单元格值类型：{}", other)),
    }
}

fn estimate_text_width(v: &Value) -> usize {
    match v {
        Value::Null => 0,
        Value::String(s) => s.chars().map(|c| if (c as u32) >= 0x2E80 { 2usize } else { 1usize }).sum(),
        Value::Object(map) => {
            if let Some(t) = map.get("text").and_then(Value::as_str) {
                estimate_text_width(&Value::String(t.to_string()))
            } else {
                map.get("value").map(estimate_text_width).unwrap_or(8)
            }
        }
        other => other.to_string().len(),
    }
}

fn parse_markdown_tables(markdown: &str) -> Vec<Vec<Vec<String>>> {
    fn parse_line(line: &str) -> Vec<String> {
        let trimmed = line.trim().trim_start_matches('|').trim_end_matches('|');
        let mut cells = Vec::new();
        let mut cur = String::new();
        let mut chars = trimmed.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\\' && chars.peek() == Some(&'|') {
                cur.push('|');
                chars.next();
            } else if ch == '|' {
                cells.push(cur.trim().to_string());
                cur.clear();
            } else {
                cur.push(ch);
            }
        }
        cells.push(cur.trim().to_string());
        cells
    }
    fn is_sep(line: &str) -> bool {
        line.trim().starts_with('|')
            && parse_line(line).iter().all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':'))
    }

    let mut tables: Vec<Vec<Vec<String>>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    for line in markdown.lines() {
        if line.trim().starts_with('|') {
            current.push(line.to_string());
        } else if !current.is_empty() {
            if current.len() >= 2 && is_sep(&current[1]) {
                tables.push(current.iter().enumerate().filter(|(i, _)| *i != 1).map(|(_, l)| parse_line(l)).collect());
            }
            current.clear();
        }
    }
    if current.len() >= 2 && is_sep(&current[1]) {
        tables.push(current.iter().enumerate().filter(|(i, _)| *i != 1).map(|(_, l)| parse_line(l)).collect());
    }
    tables
}

/// 把 JSON 单元格转成 CSV 文本。普通字符串（非显式 formula 对象）若以 =、+、-、@ 开头，
/// 会被 Excel 当作公式执行（CSV 公式注入）；除纯负数（如 -12.5）外统一前置 `'` 中和。
/// 显式 `{"formula": "..."}` 对象则按用户明确要求输出以 `=` 开头的公式文本。
fn csv_cell_text(v: &Value) -> Result<String, String> {
    let (text, guard_formula) = match v {
        Value::Null => (String::new(), false),
        Value::Bool(b) => (b.to_string(), false),
        Value::Number(n) => {
            if !n.as_f64().is_some_and(f64::is_finite) {
                return Err(::djg_l10n::t!("不支持非有限数值（NaN/Infinity）写入单元格。").to_string());
            }
            (n.to_string(), false)
        }
        Value::String(s) => (s.clone(), true),
        Value::Object(map) => {
            if let Some(f) = map.get("formula") {
                let raw = f
                    .as_str()
                    .ok_or_else(|| ::djg_l10n::t!("单元格对象的 formula 字段必须是字符串。").to_string())?
                    .trim();
                let body = raw.strip_prefix('=').unwrap_or(raw);
                if body.is_empty() {
                    return Err(::djg_l10n::t!("单元格公式不能为空。").to_string());
                }
                (format!("={body}"), false)
            } else if let Some(t) = map.get("text") {
                (
                    t.as_str()
                        .ok_or_else(|| ::djg_l10n::t!("单元格对象的 text 字段必须是字符串。").to_string())?
                        .to_string(),
                    true,
                )
            } else {
                return Err(::djg_l10n::t!("不支持的单元格对象，请使用 formula 或 text 字段。").to_string());
            }
        }
        other => return Err(::djg_l10n::t!("不支持的单元格值类型：{}", other)),
    };
    let trimmed = text.trim_start();
    let dangerous = guard_formula
        && (trimmed.starts_with('=')
            || trimmed.starts_with('+')
            || trimmed.starts_with('-')
            || trimmed.starts_with('@'))
        && trimmed.parse::<f64>().is_err();
    Ok(if dangerous { format!("'{text}") } else { text })
}

pub(crate) fn write_spreadsheet(
    ext: &str,
    markdown: Option<&str>,
    sheets: Option<&[SheetInput]>,
) -> Result<Vec<u8>, String> {
    let ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let md = markdown.map(str::trim).filter(|s| !s.is_empty());
    match ext.as_str() {
        "xlsx" => {
            if let Some(inputs) = sheets.filter(|s| !s.is_empty()) {
                let mut total_cells = 0usize;
                for input in inputs {
                    for row in &input.rows {
                        total_cells = total_cells.saturating_add(row.len());
                        if row.len() > EXCEL_MAX_COLS as usize || input.rows.len() > EXCEL_MAX_ROWS as usize {
                            return Err(::djg_l10n::t!("工作表「{}」的行列规模超出 Excel 上限。", input.name));
                        }
                    }
                }
                if total_cells > MAX_WRITE_CELLS {
                    return Err(::djg_l10n::t!("单元格总数 {} 超过单次写出上限 {}。", total_cells, MAX_WRITE_CELLS));
                }
                let names = sanitize_sheet_names(&inputs.iter().map(|s| s.name.clone()).collect::<Vec<_>>());
                let mut writer = XlsxWriter::new();
                for (input, name) in inputs.iter().zip(names.iter()) {
                    let mut sheet = writer.add_sheet(name);
                    let header_rows = input.header_rows.unwrap_or(1);
                    for (r, row) in input.rows.iter().enumerate() {
                        for (c, val) in row.iter().enumerate() {
                            let data = json_to_xlsx_cell(val).map_err(|e| {
                                ::djg_l10n::t!("工作表「{}」第 {} 行第 {} 列数据有误：{}", name, r + 1, c + 1, e)
                            })?;
                            if r < header_rows {
                                sheet.set_cell_styled(r, c, data, CellStyle::new().bold());
                            } else {
                                sheet.set_cell(r, c, data);
                            }
                        }
                    }
                    if let Some(widths) = &input.column_widths {
                        for (c, w) in widths.iter().enumerate() {
                            if w.is_finite() {
                                sheet.set_column_width(c, w.clamp(5.0, 80.0));
                            }
                        }
                    } else {
                        let cols = input.rows.iter().map(Vec::len).max().unwrap_or(0).min(MAX_READ_COLS);
                        for c in 0..cols {
                            let max_w = input
                                .rows
                                .iter()
                                .take(200)
                                .map(|r| r.get(c).map(estimate_text_width).unwrap_or(0))
                                .max()
                                .unwrap_or(8);
                            sheet.set_column_width(c, ((max_w + 2) as f64).clamp(8.0, 60.0));
                        }
                    }
                }
                let mut cursor = Cursor::new(Vec::new());
                writer.write_to(&mut cursor).map_err(|e| ::djg_l10n::t!("生成 xlsx 文件失败：{}", e))?;
                return Ok(cursor.into_inner());
            }
            if let Some(md) = md {
                let mut cursor = Cursor::new(Vec::new());
                create_from_markdown_to_writer(md, DocumentFormat::Xlsx, &mut cursor)
                    .map_err(|e| ::djg_l10n::t!("从 Markdown 生成 xlsx 失败：{}", e))?;
                return Ok(cursor.into_inner());
            }
            Err(::djg_l10n::t!("生成 xlsx 需要提供非空的 sheets 或 markdown 内容。").to_string())
        }
        "csv" => {
            let rows: Vec<Vec<String>> = if let Some(inputs) = sheets.filter(|s| !s.is_empty()) {
                if inputs.len() != 1 {
                    return Err(::djg_l10n::t!(
                        "CSV 只支持单个工作表，当前提供了 {} 个，请拆分或改用 xlsx。",
                        inputs.len()
                    ));
                }
                let mut out = Vec::with_capacity(inputs[0].rows.len());
                for row in &inputs[0].rows {
                    let mut cells = Vec::with_capacity(row.len());
                    for v in row {
                        cells.push(csv_cell_text(v)?);
                    }
                    out.push(cells);
                }
                out
            } else if let Some(md) = md {
                let tables = parse_markdown_tables(md);
                if tables.len() != 1 {
                    return Err(if tables.is_empty() {
                        ::djg_l10n::t!("Markdown 中未找到表格，无法生成 CSV。").to_string()
                    } else {
                        ::djg_l10n::t!("CSV 只支持单个表格，Markdown 中检测到 {} 个表格。", tables.len())
                    });
                }
                tables.into_iter().next().unwrap_or_default()
            } else {
                return Err(::djg_l10n::t!("生成 csv 需要提供单个 sheet 或非空 markdown 表格。").to_string());
            };
            Ok(rows_to_csv(&rows))
        }
        other => Err(::djg_l10n::t!("不支持写出扩展名为 .{} 的表格，仅支持 xlsx 和 csv。", other)),
    }
}

fn resolve_sheet_index(sheet: &Value, sheet_names: &[String]) -> Result<usize, String> {
    match sheet {
        Value::String(name) => sheet_names
            .iter()
            .position(|n| n == name)
            .or_else(|| sheet_names.iter().position(|n| n.eq_ignore_ascii_case(name)))
            .ok_or_else(|| {
                ::djg_l10n::t!(
                    "工作表「{}」不存在，可用工作表：{}",
                    name,
                    if sheet_names.is_empty() {
                        ::djg_l10n::t!("（无）").to_string()
                    } else {
                        sheet_names.join(::djg_l10n::t!("、"))
                    }
                )
            }),
        Value::Number(n) => {
            let idx = n.as_u64().ok_or_else(|| ::djg_l10n::t!("工作表索引必须是非负整数：{}", n))? as usize;
            if idx < sheet_names.len() {
                Ok(idx)
            } else {
                Err(::djg_l10n::t!("工作表索引 {} 超出范围（共 {} 个工作表）。", idx, sheet_names.len()))
            }
        }
        _ => Err(::djg_l10n::t!("sheet 参数应为工作表名称字符串或从 0 开始的整数索引。").to_string()),
    }
}

fn zip_entry_bytes<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
) -> Result<Option<Vec<u8>>, String> {
    match archive.by_name(name) {
        Ok(mut f) => {
            let mut buf = Vec::new();
            f.read_to_end(&mut buf).map_err(|e| ::djg_l10n::t!("读取压缩包条目 {} 失败：{}", name, e))?;
            Ok(Some(buf))
        }
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(::djg_l10n::t!("读取压缩包条目 {} 失败：{}", name, e)),
    }
}

fn resolve_part_path(base_part: &str, target: &str) -> String {
    let raw = if let Some(abs) = target.strip_prefix('/') {
        abs.split('/').map(str::to_string).collect::<Vec<_>>()
    } else {
        let base_dir = base_part.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let mut parts: Vec<String> =
            if base_dir.is_empty() { Vec::new() } else { base_dir.split('/').map(str::to_string).collect() };
        for seg in target.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                other => parts.push(other.to_string()),
            }
        }
        return parts.join("/");
    };
    raw.join("/")
}

fn xml_attr_value(e: &quick_xml::events::BytesStart<'_>, key: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == key
            && let Ok(v) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)
        {
            return Some(v.into_owned());
        }
    }
    None
}

/// 按 workbook.xml + workbook.xml.rels 解析从 0 开始的工作表索引对应的 worksheet part 路径（zip 内路径，无前导 /）。
fn worksheet_part_paths<R: Read + std::io::Seek>(archive: &mut ZipArchive<R>) -> Result<Vec<String>, String> {
    let mut workbook_part = "xl/workbook.xml".to_string();
    if let Some(rels) = zip_entry_bytes(archive, "_rels/.rels")? {
        let mut reader = XmlReader::from_reader(rels.as_slice());
        reader.config_mut().trim_text(true);
        loop {
            match reader.read_event() {
                Ok(XmlEvent::Start(e)) | Ok(XmlEvent::Empty(e)) if e.local_name().as_ref() == "Relationship" => {
                    let is_office_doc = xml_attr_value(&e, "Type").is_some_and(|t| t.ends_with("/officeDocument"));
                    if is_office_doc && let Some(target) = xml_attr_value(&e, "Target") {
                        workbook_part = resolve_part_path("", &target);
                    }
                }
                Ok(XmlEvent::Eof) => break,
                Err(e) => return Err(::djg_l10n::t!("解析根目录关系文件失败：{}", e)),
                _ => {}
            }
        }
    }

    let wb_bytes = zip_entry_bytes(archive, &workbook_part)?
        .ok_or_else(|| ::djg_l10n::t!("xlsx 包内缺少工作簿文件 {}。", workbook_part))?;
    let mut rids: Vec<String> = Vec::new();
    let mut reader = XmlReader::from_reader(wb_bytes.as_slice());
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) | Ok(XmlEvent::Empty(e)) if e.local_name().as_ref() == "sheet" => {
                let mut rid = None;
                for attr in e.attributes().flatten() {
                    let key = attr.key.as_ref();
                    if key == "r:id" || key == "id" {
                        rid = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0).ok().map(|v| v.into_owned());
                    }
                }
                if let Some(rid) = rid {
                    rids.push(rid);
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => return Err(::djg_l10n::t!("解析 workbook.xml 失败：{}", e)),
            _ => {}
        }
    }

    let (wb_dir, wb_file) = workbook_part.rsplit_once('/').unwrap_or(("", workbook_part.as_str()));
    let rels_path =
        if wb_dir.is_empty() { format!("_rels/{wb_file}.rels") } else { format!("{wb_dir}/_rels/{wb_file}.rels") };
    let rels_bytes = zip_entry_bytes(archive, &rels_path)?
        .ok_or_else(|| ::djg_l10n::t!("xlsx 包内缺少工作簿关系文件 {}。", rels_path))?;
    let mut rid_target: HashMap<String, String> = HashMap::new();
    let mut reader = XmlReader::from_reader(rels_bytes.as_slice());
    reader.config_mut().trim_text(true);
    loop {
        match reader.read_event() {
            Ok(XmlEvent::Start(e)) | Ok(XmlEvent::Empty(e)) if e.local_name().as_ref() == "Relationship" => {
                if let (Some(id), Some(target)) = (xml_attr_value(&e, "Id"), xml_attr_value(&e, "Target")) {
                    rid_target.insert(id, resolve_part_path(&workbook_part, &target));
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(e) => return Err(::djg_l10n::t!("解析 workbook.xml.rels 失败：{}", e)),
            _ => {}
        }
    }

    let mut paths = Vec::with_capacity(rids.len());
    for rid in &rids {
        let target = rid_target.get(rid).ok_or_else(|| ::djg_l10n::t!("找不到工作表关系 {} 对应的文件。", rid))?;
        paths.push(target.clone());
    }
    Ok(paths)
}

/// 解析 `<c ...>` 开始标签的属性（跳过标签名），返回属性名与原始属性值。
fn parse_open_tag_attrs(tag: &str) -> Vec<(&str, &str)> {
    let bytes = tag.as_bytes();
    let mut i = 1usize;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }
    let mut out = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b'>' || bytes[i] == b'/' {
            break;
        }
        let name_start = i;
        while i < bytes.len() && bytes[i] != b'=' && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
            i += 1;
        }
        let name = &tag[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || (bytes[i] != b'"' && bytes[i] != b'\'') {
            continue;
        }
        let quote = bytes[i];
        i += 1;
        let val_start = i;
        while i < bytes.len() && bytes[i] != quote {
            i += 1;
        }
        let value = &tag[val_start..i.min(tag.len())];
        i += usize::from(i < bytes.len());
        if !name.is_empty() {
            out.push((name, value));
        }
    }
    out
}

fn find_open_tag_end(xml: &str, start: usize) -> Option<usize> {
    let bytes = xml.as_bytes();
    let mut quote = 0u8;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// 在 worksheet XML 中替换指定 `<c>` 的内容为 `<f>` 公式，保留 `s` 等样式属性、去掉旧 `<v>`/`<is>` 和 `t`。
fn set_formulas_in_sheet_xml(xml: &str, targets: &HashMap<String, String>) -> Result<String, String> {
    let mut out = String::with_capacity(xml.len());
    let mut last = 0usize;
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find('<') {
        let start = pos + rel;
        let rest = &xml[start + 1..];
        if rest.starts_with('/') || rest.starts_with('!') || rest.starts_with('?') {
            pos = find_open_tag_end(xml, start + 1).map(|e| e + 1).unwrap_or(xml.len());
            continue;
        }
        let name_end =
            rest.bytes().position(|b| b.is_ascii_whitespace() || b == b'>' || b == b'/').unwrap_or(rest.len());
        let tag_name = &rest[..name_end];
        let local = tag_name.rsplit(':').next().unwrap_or(tag_name);
        let open_end =
            find_open_tag_end(xml, start + 1).ok_or_else(|| ::djg_l10n::t!("工作表 XML 标签未闭合。").to_string())?;
        if local != "c" {
            pos = open_end + 1;
            continue;
        }
        let open_tag = &xml[start..=open_end];
        let self_closing = open_tag.trim_end().ends_with("/>");
        let attrs = parse_open_tag_attrs(open_tag);
        let cell_ref = attrs.iter().find(|(n, _)| *n == "r").map(|(_, v)| *v);
        let element_end = if self_closing {
            open_end + 1
        } else {
            let close_tag = format!("</{tag_name}>");
            let close_rel = xml[open_end + 1..]
                .find(&close_tag)
                .ok_or_else(|| ::djg_l10n::t!("工作表 XML 中单元格标签 {} 缺少闭合标签。", tag_name))?;
            open_end + 1 + close_rel + close_tag.len()
        };
        if let Some(cell_ref) = cell_ref
            && let Some(formula) = targets.get(cell_ref)
        {
            out.push_str(&xml[last..start]);
            out.push_str(&format!("<{tag_name} r=\"{cell_ref}\""));
            for (n, v) in &attrs {
                if *n != "r" && *n != "t" {
                    out.push_str(&format!(" {n}=\"{v}\""));
                }
            }
            out.push_str("><f>");
            out.push_str(&quick_xml::escape::escape(formula.as_str()));
            out.push_str("</f></");
            out.push_str(tag_name);
            out.push('>');
            last = element_end;
        }
        pos = element_end.max(open_end + 1);
    }
    out.push_str(&xml[last..]);
    Ok(out)
}

fn apply_xlsx_formulas(package: &[u8], formulas: &[(usize, String, String)]) -> Result<Vec<u8>, String> {
    let mut archive = ZipArchive::new(Cursor::new(package.to_vec()))
        .map_err(|e| ::djg_l10n::t!("编辑后重新打开 xlsx 压缩包失败：{}", e))?;
    let part_paths = worksheet_part_paths(&mut archive)?;
    let mut by_part: HashMap<String, HashMap<String, String>> = HashMap::new();
    for (sheet_index, cell_ref, formula) in formulas {
        let part = part_paths
            .get(*sheet_index)
            .ok_or_else(|| ::djg_l10n::t!("找不到工作表索引 {} 对应的 XML 文件。", sheet_index))?;
        by_part.entry(part.clone()).or_default().insert(cell_ref.clone(), formula.clone());
    }

    let mut replaced: HashMap<String, Vec<u8>> = HashMap::new();
    for (part, targets) in &by_part {
        let raw = zip_entry_bytes(&mut archive, part)?
            .ok_or_else(|| ::djg_l10n::t!("xlsx 包内缺少工作表 XML：{}。", part))?;
        let xml = String::from_utf8(raw).map_err(|_| ::djg_l10n::t!("工作表 XML {} 不是有效的 UTF-8。", part))?;
        let new_xml = set_formulas_in_sheet_xml(&xml, targets)?;
        replaced.insert(part.clone(), new_xml.into_bytes());
    }

    let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
    for i in 0..archive.len() {
        let file = archive.by_index(i).map_err(|e| ::djg_l10n::t!("读取压缩包条目失败：{}", e))?;
        let name = file.name().map_err(|e| ::djg_l10n::t!("读取压缩包条目失败：{}", e))?.into_owned();
        if let Some(bytes) = replaced.get(&name) {
            let opts = SimpleFileOptions::default().compression_method(file.compression());
            writer.start_file(&name, opts).map_err(|e| ::djg_l10n::t!("写入压缩包条目 {} 失败：{}", name, e))?;
            writer.write_all(bytes).map_err(|e| ::djg_l10n::t!("写入压缩包条目 {} 失败：{}", name, e))?;
        } else {
            writer.raw_copy_file(file).map_err(|e| ::djg_l10n::t!("复制压缩包条目 {} 失败：{}", name, e))?;
        }
    }
    let cursor = writer.finish().map_err(|e| ::djg_l10n::t!("完成 xlsx 重打包失败：{}", e))?;
    Ok(cursor.into_inner())
}

fn edit_csv(path: &Path, input: &[u8], edits: &[CellEdit]) -> Result<(Vec<u8>, String), String> {
    let delim = if path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("tsv")) {
        b'\t'
    } else {
        b','
    };
    let mut rows: Vec<Vec<String>> = parse_delimited(input, delim);
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("Sheet1");
    for edit in edits {
        let sheet_ok = match &edit.sheet {
            Value::Number(n) => n.as_u64() == Some(0),
            Value::String(s) => s == "Sheet1" || s == stem,
            _ => false,
        };
        if !sheet_ok {
            return Err(
                ::djg_l10n::t!("CSV/TSV 只有一张工作表（索引 0 或名称 Sheet1），请检查 sheet 参数。").to_string()
            );
        }
        let (row0, col0) = parse_a1_cell(&edit.cell)?;
        let (target_r, target_c) = (row0 as usize, col0 as usize);
        let new_len = rows.len().max(target_r + 1);
        if new_len > EXCEL_MAX_ROWS as usize {
            return Err(::djg_l10n::t!("编辑后行数超出上限。").to_string());
        }
        let max_row_width = rows.iter().map(Vec::len).max().unwrap_or(0).max(target_c + 1);
        if max_row_width > EXCEL_MAX_COLS as usize {
            return Err(::djg_l10n::t!("编辑后列数超出 Excel 上限。").to_string());
        }
        if new_len.saturating_mul(max_row_width) > MAX_EDIT_ADD_CELLS {
            return Err(::djg_l10n::t!(
                "CSV 扩展后的网格规模 {}×{} 超过 {} 格上限，请缩小编辑范围。",
                new_len,
                max_row_width,
                MAX_EDIT_ADD_CELLS
            ));
        }
        let text = match &edit.value {
            Value::Null => String::new(),
            Value::Bool(b) => b.to_string(),
            Value::Number(n) => {
                if !n.as_f64().is_some_and(f64::is_finite) {
                    return Err(::djg_l10n::t!("不支持非有限数值写入单元格。").to_string());
                }
                n.to_string()
            }
            // CSV 无单元格类型，字符串按原样写入（允许直接写以 = 开头的公式字符串）。
            Value::String(s) => s.clone(),
            Value::Object(map) => {
                if let Some(f) = map.get("formula") {
                    let raw = f
                        .as_str()
                        .ok_or_else(|| ::djg_l10n::t!("单元格对象的 formula 字段必须是字符串。").to_string())?
                        .trim();
                    format!("={}", raw.strip_prefix('=').unwrap_or(raw))
                } else if let Some(t) = map.get("text") {
                    t.as_str()
                        .ok_or_else(|| ::djg_l10n::t!("单元格对象的 text 字段必须是字符串。").to_string())?
                        .to_string()
                } else {
                    return Err(::djg_l10n::t!("不支持的单元格对象，请使用 formula 或 text 字段。").to_string());
                }
            }
            other => return Err(::djg_l10n::t!("不支持的单元格值类型：{}", other)),
        };
        if rows.len() < target_r + 1 {
            rows.resize_with(target_r + 1, Vec::new);
        }
        if rows[target_r].len() < target_c + 1 {
            rows[target_r].resize(target_c + 1, String::new());
        }
        rows[target_r][target_c] = text;
    }
    let summary = edit_summary(edits);
    Ok((rows_to_csv(&rows), summary))
}

fn edit_summary(edits: &[CellEdit]) -> String {
    let mut shown: Vec<String> = Vec::new();
    for e in edits.iter().take(20) {
        let sheet = match &e.sheet {
            Value::String(s) => s.clone(),
            other => ::djg_l10n::t!("索引{}", other),
        };
        shown.push(format!("{sheet}!{}", e.cell.trim().to_ascii_uppercase()));
    }
    let mut detail = shown.join(::djg_l10n::t!("、"));
    if edits.len() > 20 {
        detail.push_str(&::djg_l10n::t!(" 等 {} 处", edits.len()));
    }
    ::djg_l10n::t!("已修改 {} 个单元格：{}", edits.len(), detail)
}

pub(crate) fn edit_spreadsheet(path: &Path, input: &[u8], edits: &[CellEdit]) -> Result<(Vec<u8>, String), String> {
    if edits.is_empty() {
        return Err(::djg_l10n::t!("edits 不能为空，请至少提供一项单元格修改。").to_string());
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "csv" | "tsv" => edit_csv(path, input, edits),
        "xlsx" => {
            let wb = open_workbook_auto_from_rs(Cursor::new(input.to_vec()))
                .map_err(|e| ::djg_l10n::t!("无法读取 xlsx 工作表信息：{e}", e.to_string()))?;
            let sheet_names = wb.sheet_names();
            drop(wb);

            let mut doc = EditableDocument::from_reader(Cursor::new(input.to_vec()), DocumentFormat::Xlsx)
                .map_err(|e| ::djg_l10n::t!("无法打开 xlsx 进行编辑：{e}", e))?;
            let mut formulas: Vec<(usize, String, String)> = Vec::new();
            for edit in edits {
                let sheet_index = resolve_sheet_index(&edit.sheet, &sheet_names)?;
                let (row0, col0) = parse_a1_cell(&edit.cell)?;
                let cell_ref = canonical_cell_ref(row0, col0);
                let formula_value: Option<String> = match &edit.value {
                    Value::Object(map) if map.contains_key("formula") => {
                        let raw = map
                            .get("formula")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ::djg_l10n::t!("单元格对象的 formula 字段必须是字符串。").to_string())?
                            .trim();
                        let body = raw.strip_prefix('=').unwrap_or(raw);
                        if body.is_empty() {
                            return Err(::djg_l10n::t!("{} 的公式不能为空。", cell_ref));
                        }
                        Some(body.to_string())
                    }
                    Value::Object(map) => {
                        if map.contains_key("text") {
                            None
                        } else {
                            return Err(::djg_l10n::t!("单元格对象的 text 字段必须是字符串。").to_string());
                        }
                    }
                    _ => None,
                };

                let cell_value = if formula_value.is_some() {
                    // 先用数值占位写入，保证单元格节点存在且由原 set_cell 保留原样式 s 属性与行列位置。
                    CellValue::Number(0.0)
                } else {
                    match &edit.value {
                        Value::Null => CellValue::Empty,
                        Value::Bool(b) => CellValue::Boolean(*b),
                        Value::Number(n) => {
                            let f = n
                                .as_f64()
                                .filter(|v| v.is_finite())
                                .ok_or_else(|| ::djg_l10n::t!("单元格数值无效：{}", n))?;
                            CellValue::Number(f)
                        }
                        Value::String(s) => CellValue::String(s.clone()),
                        Value::Object(map) => {
                            let t = map
                                .get("text")
                                .and_then(Value::as_str)
                                .ok_or_else(|| ::djg_l10n::t!("单元格对象的 text 字段必须是字符串。").to_string())?;
                            CellValue::String(t.to_string())
                        }
                        other => return Err(::djg_l10n::t!("不支持的单元格编辑值：{}", other)),
                    }
                };
                doc.set_cell(sheet_index, &cell_ref, cell_value).map_err(|e| {
                    ::djg_l10n::t!("修改 {} 的单元格 {} 失败：{}", sheet_names[sheet_index], cell_ref, e)
                })?;
                if let Some(f) = formula_value {
                    formulas.push((sheet_index, cell_ref, f));
                }
            }

            let mut cursor = Cursor::new(Vec::new());
            doc.write_to(&mut cursor).map_err(|e| ::djg_l10n::t!("写出编辑后的 xlsx 失败：{}", e))?;
            let mut bytes = cursor.into_inner();
            if !formulas.is_empty() {
                bytes = apply_xlsx_formulas(&bytes, &formulas)?;
            }
            Ok((bytes, edit_summary(edits)))
        }
        other => Err(::djg_l10n::t!("不支持编辑扩展名为 .{} 的表格，仅支持 xlsx 和 csv。", other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{Cell, open_workbook_auto_from_rs};

    fn read_csv_grid(bytes: &[u8]) -> Vec<Vec<String>> {
        parse_delimited(bytes, b',')
    }

    #[test]
    fn non_a1_range_alignment() {
        let values = Range::from_sparse(vec![
            Cell::new((2, 1), Data::Int(10)),             // B3
            Cell::new((2, 3), Data::String("右".into())), // D3
            Cell::new((4, 1), Data::Int(20)),             // B5
        ])
        .unwrap();
        let formulas = Range::from_sparse(vec![Cell::new((2, 3), "UPPER(\"右\")".to_string())]).unwrap();
        let grid = grid_from_ranges(&values, Some(&formulas), None);
        assert_eq!(grid.rows.len(), 3);
        assert_eq!(grid.rows[0][0].value, json!(10));
        assert_eq!(grid.rows[0][2].value, json!("右"));
        assert_eq!(grid.rows[2][0].value, json!(20));
        assert_eq!(grid.rows[0][2].formula.as_deref(), Some("UPPER(\"右\")"));
        // 首列是 B（col 1），共 3 列 B..D，A 列不应出现。
        assert_eq!(grid.rows[0].len(), 3);

        let filtered = grid_from_ranges(&values, Some(&formulas), Some(parse_a1_range("C3:D3").unwrap()));
        assert_eq!(filtered.rows.len(), 1);
        assert_eq!(filtered.rows[0].len(), 2);
        assert!(filtered.rows[0][0].value.is_null());
        assert_eq!(filtered.rows[0][1].value, json!("右"));
    }

    #[test]
    fn missing_sheet_lists_available_names() {
        let sheets = vec![
            SheetInput {
                name: "汇总表".into(), rows: vec![vec![json!("列")]], column_widths: None, header_rows: None
            },
            SheetInput { name: "明细表".into(), rows: vec![vec![json!(1)]], column_widths: None, header_rows: None },
        ];
        let bytes = write_spreadsheet("xlsx", None, Some(&sheets)).unwrap();
        let opts = SheetReadOptions { sheet: Some("不存在".into()), range: None, include_formulas: false };
        let err = read_spreadsheet(Path::new("a.xlsx"), &bytes, &opts, "markdown").unwrap_err();
        assert!(err.contains("汇总表") && err.contains("明细表") && err.contains("不存在"), "{err}");
    }

    #[test]
    fn markdown_escapes_pipe_and_newline() {
        let sheets = vec![SheetInput {
            name: "数据".into(),
            rows: vec![vec![json!("名称|代号"), json!("备注")], vec![json!("甲|乙"), json!("第一行\n第二行")]],
            column_widths: None,
            header_rows: Some(1),
        }];
        let bytes = write_spreadsheet("xlsx", None, Some(&sheets)).unwrap();
        let opts = SheetReadOptions { sheet: None, range: Some("A1:B2".into()), include_formulas: false };
        let md = read_spreadsheet(Path::new("t.xlsx"), &bytes, &opts, "markdown").unwrap();
        assert!(md.contains("## 数据"), "{md}");
        assert!(md.contains("名称\\|代号"), "{md}");
        assert!(md.contains("甲\\|乙"), "{md}");
        assert!(md.contains("第一行<br>第二行"), "{md}");
        assert_eq!(md.lines().filter(|l| l.starts_with('|')).count(), 3);
    }

    #[test]
    fn csv_quoted_newline_roundtrip() {
        let raw = b"\xEF\xBB\xBFname,desc,num\r\n\"a,b\",\"line1\nline2 \"\"q\"\"\",3\nplain,-5,ok\n";
        let opts = SheetReadOptions { sheet: None, range: None, include_formulas: false };
        let md = read_spreadsheet(Path::new("t.csv"), raw, &opts, "markdown").unwrap();
        assert!(md.contains("line1<br>line2 \"q\""), "{md}");
        let sheets = vec![SheetInput {
            name: "S".into(),
            rows: vec![
                vec![json!("a,b"), json!("line1\nline2 \"q\""), json!("=危险")],
                vec![json!("plain"), json!(-5), json!(-5.25)],
            ],
            column_widths: None,
            header_rows: None,
        }];
        let out = write_spreadsheet("csv", None, Some(&sheets)).unwrap();
        let grid = read_csv_grid(&out);
        assert_eq!(grid[0][0], "a,b");
        assert_eq!(grid[0][1], "line1\nline2 \"q\"");
        assert_eq!(grid[0][2], "'=危险");
        assert_eq!(grid[1][1], "-5");
        assert_eq!(grid[1][2], "-5.25");
    }

    #[test]
    fn xlsx_multi_sheet_formula_chinese_roundtrip() {
        let long_name = "这是一个非常非常非常长的工作表名称超过三十一字符限制需要截断";
        let sheets = vec![
            SheetInput {
                name: format!("数:{long_name}"),
                rows: vec![
                    vec![json!("项目"), json!("金额"), json!("备注")],
                    vec![json!("甲"), json!(10), json!("=字面文本")],
                    vec![json!("乙"), json!(20), json!("普通")],
                    vec![
                        json!("合计"),
                        json!({"formula": "=SUM(B2:B3)", "value": 30}),
                        json!({"formula": "SUM(B2:B3)"}),
                    ],
                    vec![
                        json!("带文本"),
                        json!({"formula": "CONCAT(A2,B2)", "value": "甲10"}),
                        json!({"text": "显式文本"}),
                    ],
                ],
                column_widths: Some(vec![12.0, 200.0]),
                header_rows: Some(1),
            },
            SheetInput {
                name: format!("数?{long_name}"),
                rows: vec![vec![json!(true), Value::Null]],
                column_widths: None,
                header_rows: Some(0),
            },
        ];
        let bytes = write_spreadsheet("xlsx", None, Some(&sheets)).unwrap();
        let mut wb = open_workbook_auto_from_rs(Cursor::new(bytes.clone())).unwrap();
        assert_eq!(wb.sheet_names().len(), 2);
        assert_ne!(wb.sheet_names()[0], wb.sheet_names()[1]);
        for n in wb.sheet_names() {
            assert!(n.chars().count() <= 31, "{n}");
            assert!(!n.contains(':'));
        }
        let range = wb.worksheet_range_at(0).unwrap().unwrap();
        let formulas = wb.worksheet_formula(wb.sheet_names()[0].as_str()).unwrap();
        // 第 2 行 C 列是文本，B2 为数值，C2 以 = 开头的普通字符串必须按文本。
        assert_eq!(range.get((1, 1)).map(ToString::to_string).as_deref(), Some("10"));
        assert_eq!(range.get((1, 2)).map(ToString::to_string).as_deref(), Some("=字面文本"));
        assert_eq!(formulas.start(), Some((3, 1)));
        let f4 = formulas.get((0, 0)).cloned().unwrap_or_default();
        assert!(f4.contains("SUM(B2:B3)"), "{f4}");
        assert!(wb.sheet_names().iter().all(|n| wb.worksheet_range(n).is_ok()));

        let opts = SheetReadOptions { sheet: None, range: None, include_formulas: true };
        let js = read_spreadsheet(Path::new("t.xlsx"), &bytes, &opts, "json").unwrap();
        let parsed: Value = serde_json::from_str(&js).unwrap();
        assert_eq!(parsed["sheets"][0]["name"], json!(wb.sheet_names()[0]));
        let rows = parsed["sheets"][0]["rows"].as_array().unwrap();
        assert!(rows[3][1]["formula"].as_str().unwrap().contains("SUM(B2:B3)"));
        assert_eq!(rows[1][2], json!("=字面文本"));
        let tsv = read_spreadsheet(Path::new("t.xlsx"), &bytes, &opts, "tsv").unwrap();
        assert!(tsv.contains("## "));
        // 空 sheet 参数与 markdown 兜底也能生成有效 xlsx。
        let md_bytes = write_spreadsheet("xlsx", Some("| A | B |\n| --- | --- |\n| 1 | 2 |"), None).unwrap();
        let mut wb2 = open_workbook_auto_from_rs(Cursor::new(md_bytes)).unwrap();
        assert!(!wb2.sheet_names().is_empty());
        assert!(wb2.worksheet_range(&wb2.sheet_names()[0]).is_ok());
    }

    fn rename_sheet_part(input: &[u8], old_part: &str, new_part: &str) -> Vec<u8> {
        let mut archive = ZipArchive::new(Cursor::new(input.to_vec())).unwrap();
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for i in 0..archive.len() {
            let mut f = archive.by_index(i).unwrap();
            let name = f.name().unwrap().into_owned();
            if name == "xl/_rels/workbook.xml.rels" || name == old_part {
                let mut bytes = Vec::new();
                f.read_to_end(&mut bytes).unwrap();
                if name == "xl/_rels/workbook.xml.rels" {
                    let s = String::from_utf8(bytes)
                        .unwrap()
                        .replace("worksheets/sheet2.xml", "worksheets/custom_second.xml");
                    writer.start_file(&name, SimpleFileOptions::default()).unwrap();
                    writer.write_all(s.as_bytes()).unwrap();
                } else {
                    writer.start_file(new_part, SimpleFileOptions::default()).unwrap();
                    writer.write_all(&bytes).unwrap();
                }
            } else {
                writer.raw_copy_file(f).unwrap();
            }
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn xlsx_edit_preserves_sheets_and_writes_formulas() {
        let sheets = vec![
            SheetInput {
                name: "主表".into(),
                rows: vec![
                    vec![json!("标题"), json!("数值")],
                    vec![json!("保留我"), json!(100)],
                    vec![json!(5), json!(7)],
                ],
                column_widths: None,
                header_rows: Some(1),
            },
            SheetInput {
                name: "副表".into(),
                rows: vec![vec![json!("副表原值"), json!(42)]],
                column_widths: None,
                header_rows: None,
            },
        ];
        let mut input = write_spreadsheet("xlsx", None, Some(&sheets)).unwrap();
        // 把 sheet2 改名为非默认路径，验证按 workbook.xml + rels 解析而非假定 sheetN.xml。
        input = rename_sheet_part(&input, "xl/worksheets/sheet2.xml", "xl/worksheets/custom_second.xml");

        let edits = vec![
            CellEdit { sheet: json!("主表"), cell: "$B$2".into(), value: json!(123.5) },
            CellEdit { sheet: json!(0), cell: "C3".into(), value: json!(true) },
            CellEdit { sheet: json!("主表"), cell: "C2".into(), value: json!("新文本") },
            CellEdit { sheet: json!("主表"), cell: "A1".into(), value: json!({"formula": "=SUM(B2:B3)"}) },
            CellEdit { sheet: json!("副表"), cell: "C2".into(), value: json!({"formula": "主表!B2*2"}) },
        ];
        let (out, summary) = edit_spreadsheet(Path::new("t.xlsx"), &input, &edits).unwrap();
        assert!(
            (summary.contains("5 个单元格") || summary.contains("5 cells")) && summary.contains("主表"),
            "{summary}"
        );

        let mut wb = open_workbook_auto_from_rs(Cursor::new(out.clone())).unwrap();
        assert_eq!(wb.sheet_names(), vec!["主表".to_string(), "副表".to_string()]);
        let main_range = wb.worksheet_range("主表").unwrap();
        assert_eq!(main_range.get((1, 0)).map(ToString::to_string).as_deref(), Some("保留我"));
        assert_eq!(main_range.get((1, 1)).map(ToString::to_string).as_deref(), Some("123.5"));
        assert_eq!(main_range.get((1, 2)).map(ToString::to_string).as_deref(), Some("新文本"));
        let c3_val = main_range.get((2, 2)).map(ToString::to_string).unwrap_or_default();
        assert!(c3_val == "true" || c3_val == "1", "{c3_val}");
        let f_main = wb.worksheet_formula("主表").unwrap().get((0, 0)).cloned().unwrap_or_default();
        assert!(f_main.contains("SUM(B2:B3)"), "{f_main}");
        let f_sub = wb.worksheet_formula("副表").unwrap().get((0, 0)).cloned().unwrap_or_default();
        assert!(f_sub.contains("主表!B2*2"), "{f_sub}");
        let sub_range = wb.worksheet_range("副表").unwrap();
        assert_eq!(sub_range.get((0, 0)).map(ToString::to_string).as_deref(), Some("副表原值"));
        assert_eq!(sub_range.get((0, 1)).map(ToString::to_string).as_deref(), Some("42"));

        // 公式写在原加粗表头 A1 上，必须保留 s 样式属性。
        let mut archive = ZipArchive::new(Cursor::new(out.clone())).unwrap();
        let paths = worksheet_part_paths(&mut archive).unwrap();
        assert!(paths[1].ends_with("custom_second.xml"), "{paths:?}");
        let xml1 = String::from_utf8(zip_entry_bytes(&mut archive, &paths[0]).unwrap().unwrap()).unwrap();
        let a1_pos = xml1.find("r=\"A1\"").unwrap();
        let a1_end = xml1[a1_pos..].find("</c>").map(|i| a1_pos + i + 4).unwrap_or(xml1.len());
        let a1_xml = &xml1[a1_pos..a1_end];
        assert!(a1_xml.contains("s=\""), "{a1_xml}");

        // styles.xml 等未改部件保持原字节不变。
        let mut orig_zip = ZipArchive::new(Cursor::new(input)).unwrap();
        assert_eq!(
            zip_entry_bytes(&mut orig_zip, "xl/styles.xml").unwrap(),
            zip_entry_bytes(&mut archive, "xl/styles.xml").unwrap()
        );

        let bad_ref = edit_spreadsheet(
            Path::new("t.xlsx"),
            &out,
            &[CellEdit { sheet: json!(0), cell: "A0".into(), value: json!(1) }],
        );
        assert!(bad_ref.is_err());
        let bad_sheet = edit_spreadsheet(
            Path::new("t.xlsx"),
            &out,
            &[CellEdit { sheet: json!("幽灵"), cell: "A1".into(), value: json!(1) }],
        )
        .unwrap_err();
        assert!(bad_sheet.contains("主表") && bad_sheet.contains("副表"));
        // 公式对象未被当作普通字符串。
        let opts = SheetReadOptions { sheet: None, range: None, include_formulas: true };
        let read_back = read_spreadsheet(Path::new("t.xlsx"), &out, &opts, "markdown").unwrap();
        assert!(read_back.contains("SUM(B2:B3)"), "{read_back}");
    }

    #[test]
    fn csv_cell_edit_expands_and_writes_values() {
        let input = b"a,b\r\n1,2\r\n";
        let edits = vec![
            CellEdit { sheet: json!(0), cell: "B1".into(), value: json!("标题2") },
            CellEdit { sheet: json!("Sheet1"), cell: "D3".into(), value: json!({"formula": "SUM(B2:B2)"}) },
            CellEdit { sheet: json!(0), cell: "C2".into(), value: json!(false) },
        ];
        let (out, summary) = edit_spreadsheet(Path::new("data.csv"), input, &edits).unwrap();
        assert!(summary.contains("3 个单元格") || summary.contains("3 cells"), "{summary}");
        let grid = read_csv_grid(&out);
        assert_eq!(grid[0], vec!["a".to_string(), "标题2".to_string()]);
        assert_eq!(grid[1], vec!["1".to_string(), "2".to_string(), "false".to_string()]);
        assert_eq!(grid[2][3], "=SUM(B2:B2)");
        assert_eq!(grid[2].len(), 4);

        let huge = edit_spreadsheet(
            Path::new("data.csv"),
            input,
            &[CellEdit { sheet: json!(0), cell: "ZZ10000".into(), value: json!(1) }],
        );
        assert!(huge.is_err());
    }
}
