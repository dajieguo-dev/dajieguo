use std::io::Cursor;
use std::path::Path;

use office_oxide::DocumentFormat;
use office_oxide::edit::EditableDocument;

fn normalized_ext(ext: &str) -> String {
    ext.trim().trim_start_matches('.').to_ascii_lowercase()
}

fn file_ext(path: &Path) -> String {
    path.extension().and_then(|s| s.to_str()).map(normalized_ext).unwrap_or_default()
}

fn extract_pdf(bytes: &[u8], format: &str) -> Result<String, String> {
    let text = std::panic::catch_unwind(|| pdf_extract::extract_text_from_mem(bytes))
        .map_err(|_| ::djg_l10n::t!("解析 PDF 文件失败（文件可能已损坏或受密码保护）").to_string())?
        .map_err(|e| ::djg_l10n::t!("解析 PDF 文件失败：{e}"; e: e))?;
    if format == "html" {
        let escaped = text
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;");
        Ok(format!("<pre>{escaped}</pre>"))
    } else {
        Ok(text)
    }
}

pub(crate) fn extract_document(path: &Path, bytes: &[u8], format: &str) -> Result<String, String> {
    let format = match format.trim().to_ascii_lowercase().as_str() {
        "" | "markdown" => "markdown",
        "text" | "txt" => "text",
        "html" => "html",
        other => {
            return Err(::djg_l10n::t!("不支持的提取格式「{other}」，仅支持 markdown、text 或 html。"; other: other));
        }
    };
    let ext = file_ext(path);
    if ext == "pdf" {
        return extract_pdf(bytes, format);
    }
    let doc_format = match ext.as_str() {
        "docx" => DocumentFormat::Docx,
        "doc" => DocumentFormat::Doc,
        "xlsx" => DocumentFormat::Xlsx,
        "xls" => DocumentFormat::Xls,
        "pptx" => DocumentFormat::Pptx,
        "ppt" => DocumentFormat::Ppt,
        _ => {
            return Err(::djg_l10n::t!(
                "无法提取文档 {}：不支持的扩展名「{ext}」，支持 docx、doc、xlsx、xls、pptx、ppt 和 pdf。",
                path.display();
                ext: ext
            ));
        }
    };
    let doc = office_oxide::Document::from_reader(Cursor::new(bytes.to_vec()), doc_format)
        .map_err(|e| ::djg_l10n::t!("无法打开文档 {}：{e}", path.display(); e: e))?;
    Ok(match format {
        "markdown" => doc.to_markdown(),
        "text" => doc.plain_text(),
        _ => doc.to_html(),
    })
}

pub(crate) fn write_from_markdown(markdown: &str, ext: &str) -> Result<Vec<u8>, String> {
    if markdown.trim().is_empty() {
        return Err(::djg_l10n::t!("Markdown 内容为空，无法生成文档").to_string());
    }
    // 库的分节规则：一级标题（#）和分隔线（---）开启新节，其余标题留在当前节内；
    // PPTX 将每个节写成一页幻灯片（节数超过上限时会自动合并压缩为不超过 250 页）。
    let format = match normalized_ext(ext).as_str() {
        "docx" => DocumentFormat::Docx,
        "pptx" => DocumentFormat::Pptx,
        other => {
            return Err(::djg_l10n::t!("不支持从 Markdown 生成 .{other}，仅支持 docx 和 pptx。"; other: other));
        }
    };
    let mut writer = Cursor::new(Vec::new());
    office_oxide::create::create_from_markdown_to_writer(markdown, format, &mut writer)
        .map_err(|e| ::djg_l10n::t!("从 Markdown 生成 {ext} 失败：{e}"; ext: ext, e: e))?;
    let bytes = writer.into_inner();
    if bytes.is_empty() {
        return Err(::djg_l10n::t!("从 Markdown 生成文档失败：输出内容为空").to_string());
    }
    Ok(bytes)
}

pub(crate) fn replace_texts(
    input: &[u8],
    ext: &str,
    replacements: &[(String, String)],
) -> Result<(Vec<u8>, Vec<usize>), String> {
    let format = match normalized_ext(ext).as_str() {
        "docx" => DocumentFormat::Docx,
        "pptx" => DocumentFormat::Pptx,
        other => {
            return Err(::djg_l10n::t!("不支持替换 .{other} 中的文本，仅支持 docx 和 pptx。"; other: other));
        }
    };
    for (index, (find, _)) in replacements.iter().enumerate() {
        if find.is_empty() {
            return Err(::djg_l10n::t!("第 {n} 项替换的查找内容为空，已拒绝执行。"; n: index + 1));
        }
    }
    let mut doc = EditableDocument::from_reader(Cursor::new(input.to_vec()), format)
        .map_err(|e| ::djg_l10n::t!("无法打开文档进行替换：{e}"; e: e))?;
    let mut counts = Vec::with_capacity(replacements.len());
    for (find, replace) in replacements {
        let count = doc.replace_text(find, replace).map_err(|e| ::djg_l10n::t!("替换文本失败：{e}"; e: e))?;
        counts.push(count);
    }
    let mut writer = Cursor::new(Vec::new());
    doc.write_to(&mut writer).map_err(|e| ::djg_l10n::t!("保存替换后的文档失败：{e}"; e: e))?;
    let bytes = writer.into_inner();
    if bytes.is_empty() {
        return Err(::djg_l10n::t!("保存替换后的文档失败：输出内容为空").to_string());
    }
    Ok((bytes, counts))
}

pub(crate) fn convert_document(path: &Path, input: &[u8], output_ext: &str) -> Result<Vec<u8>, String> {
    let input_ext = file_ext(path);
    let input_format = match input_ext.as_str() {
        "docx" => DocumentFormat::Docx,
        "doc" => DocumentFormat::Doc,
        "xlsx" => DocumentFormat::Xlsx,
        "xls" => DocumentFormat::Xls,
        "pptx" => DocumentFormat::Pptx,
        "ppt" => DocumentFormat::Ppt,
        _ => {
            return Err(::djg_l10n::t!(
                "不支持转换输入文件 {}：输入格式须为 docx、doc、xlsx、xls、pptx 或 ppt（PDF 不能转为 Office 文档）。",
                path.display()
            ));
        }
    };
    let output = normalized_ext(output_ext);
    match output.as_str() {
        "docx" | "xlsx" | "pptx" => {
            let output_format = match output.as_str() {
                "docx" => DocumentFormat::Docx,
                "xlsx" => DocumentFormat::Xlsx,
                _ => DocumentFormat::Pptx,
            };
            let doc = office_oxide::Document::from_reader(Cursor::new(input.to_vec()), input_format)
                .map_err(|e| ::djg_l10n::t!("转换前无法打开 {}：{e}", path.display(); e: e))?;
            let ir = doc.to_ir();
            let mut writer = Cursor::new(Vec::new());
            office_oxide::create::create_from_ir_to_writer(&ir, output_format, &mut writer)
                .map_err(|e| ::djg_l10n::t!("转换为 {output} 失败：{e}"; output: output, e: e))?;
            let bytes = writer.into_inner();
            if bytes.is_empty() {
                return Err(::djg_l10n::t!("转换失败：生成的 {output} 内容为空"; output: output));
            }
            Ok(bytes)
        }
        "md" | "markdown" => extract_document(path, input, "markdown").map(String::into_bytes),
        "txt" => extract_document(path, input, "text").map(String::into_bytes),
        "html" => extract_document(path, input, "html").map(String::into_bytes),
        _ => Err(::djg_l10n::t!(
            "不支持输出格式「{output}」，支持 docx、xlsx、pptx、md、markdown、txt 或 html（不支持输出 PDF）。";
            output: output
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docx_markdown_roundtrip_supports_chinese_lists_and_tables() {
        let md =
            "# 项目标题\n\n中文正文段落。\n\n- 第一项\n- 第二项\n\n| 名称 | 数量 |\n| --- | --- |\n| 苹果 | 三箱 |\n";
        let bytes = write_from_markdown(md, "docx").unwrap();
        assert!(!bytes.is_empty());
        let path = Path::new("测试.docx");
        let extracted = extract_document(path, &bytes, "markdown").unwrap();
        assert!(extracted.contains("项目标题"), "{extracted}");
        assert!(extracted.contains("中文正文段落"), "{extracted}");
        assert!(extracted.contains("第一项"), "{extracted}");
        assert!(extracted.contains("第二项"), "{extracted}");
        assert!(extracted.contains("苹果"), "{extracted}");
        assert!(extracted.contains("三箱"), "{extracted}");

        let text = extract_document(path, &bytes, "text").unwrap();
        assert!(text.contains("中文正文段落"), "{text}");
        let html = extract_document(path, &bytes, "html").unwrap();
        assert!(html.contains("项目标题"), "{html}");
    }

    #[test]
    fn pptx_markdown_splits_h1_into_slides_and_roundtrips() {
        let md = "# 封面标题\n\n汇报人：小明\n\n# 季度进展\n\n- 完成研发\n\n# 下一步计划\n\n继续推进";
        let bytes = write_from_markdown(md, ".pptx").unwrap();
        let path = Path::new("汇报.pptx");
        let extracted = extract_document(path, &bytes, "markdown").unwrap();
        assert!(extracted.contains("封面标题"), "{extracted}");
        assert!(extracted.contains("季度进展"), "{extracted}");
        assert!(extracted.contains("下一步计划"), "{extracted}");
        assert!(extracted.contains("完成研发"), "{extracted}");
    }

    #[test]
    fn replace_counts_multiple_sequential_and_cross_run_matches() {
        let md = "跨**旧**词在这里，跨旧词也在那里。";
        let input = write_from_markdown(md, "docx").unwrap();
        let original = input.clone();
        let replacements = vec![
            ("跨旧词".to_string(), "新词".to_string()),
            ("新词".to_string(), "最终词".to_string()),
            ("不存在的内容".to_string(), "无关".to_string()),
        ];
        let (output, counts) = replace_texts(&input, "docx", &replacements).unwrap();
        assert_eq!(counts, vec![2, 2, 0]);
        assert_eq!(input, original);
        let text = extract_document(Path::new("a.docx"), &output, "text").unwrap();
        assert!(text.matches("最终词").count() == 2 && !text.contains("新词"), "{text}");
        assert!(extract_document(Path::new("a.docx"), &input, "text").unwrap().contains("跨旧词"));

        assert!(replace_texts(&input, "docx", &[("".into(), "x".into())]).is_err());
        assert!(write_from_markdown("  \n", "docx").is_err());
        assert!(extract_document(Path::new("a.txt"), b"hi", "markdown").is_err());
    }

    #[test]
    fn replace_works_on_pptx() {
        let input = write_from_markdown("# 旧标题\n\n旧内容", "pptx").unwrap();
        let (output, counts) = replace_texts(&input, "pptx", &[("旧".into(), "新".into())]).unwrap();
        assert_eq!(counts, vec![2]);
        let text = extract_document(Path::new("a.pptx"), &output, "text").unwrap();
        assert!(text.contains("新标题") && text.contains("新内容"), "{text}");
    }

    #[test]
    fn convert_docx_to_markdown_and_other_office_formats() {
        let input = write_from_markdown("# 转换测试\n\n| 列A | 列B |\n| --- | --- |\n| 值1 | 值2 |\n", "docx").unwrap();
        let md = convert_document(Path::new("a.docx"), &input, "markdown").unwrap();
        let md_text = String::from_utf8(md).unwrap();
        assert!(md_text.contains("转换测试") && md_text.contains("值1"), "{md_text}");

        let pptx = convert_document(Path::new("a.docx"), &input, "pptx").unwrap();
        let pptx_text = extract_document(Path::new("out.pptx"), &pptx, "text").unwrap();
        assert!(pptx_text.contains("转换测试") || pptx_text.contains("值1"), "{pptx_text}");

        let xlsx = convert_document(Path::new("a.docx"), &input, "xlsx").unwrap();
        let xlsx_md = extract_document(Path::new("out.xlsx"), &xlsx, "markdown").unwrap();
        assert!(xlsx_md.contains("值1") || xlsx_md.contains("列A"), "{xlsx_md}");

        assert!(convert_document(Path::new("a.pdf"), b"%PDF", "docx").is_err());
        assert!(convert_document(Path::new("a.docx"), &input, "pdf").is_err());
    }
}
