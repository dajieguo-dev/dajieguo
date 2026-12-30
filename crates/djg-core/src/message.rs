use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tool::ToolImage;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        /// base64（不含 data: 前缀）
        data: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// 工具结果里的图片：只是对 artifacts 里文件的引用，发给模型前由引擎换成 `Image`（或一句说明）。
    ImageRef {
        image: ToolImage,
    },
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Part::Text { text: text.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// 解析后的参数；模型给出非法 JSON 时保存为 `Value::String(原始文本)`。
    pub arguments: Value,
}

impl ToolCall {
    /// 参数是否是「解析失败而保留的原始文本」。
    pub fn args_invalid(&self) -> bool {
        self.arguments.is_string()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub parts: Vec<Part>,
    /// DeepSeek 的 `reasoning_content`，按 Provider 配置决定是否回传。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// 模型服务私有、必须原样回传的数据（Anthropic 的思考签名、OpenAI Responses 的加密推理项、
    /// Gemini 的 thoughtSignature……）。对引擎是不透明的 JSON，只有生成它的协议适配器认得，
    /// 适配器会核对里面记的协议与模型，换了模型就不回传。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_data: Option<Value>,
}

impl Message {
    fn base(role: Role) -> Self {
        Self {
            role,
            parts: Vec::new(),
            reasoning: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            provider_data: None,
        }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self { parts: vec![Part::text(text)], ..Self::base(Role::System) }
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self { parts: vec![Part::text(text)], ..Self::base(Role::User) }
    }

    pub fn user_parts(parts: Vec<Part>) -> Self {
        Self { parts, ..Self::base(Role::User) }
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self { parts: vec![Part::text(text)], ..Self::base(Role::Assistant) }
    }

    pub fn tool_result(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self { parts: vec![Part::text(text)], tool_call_id: Some(call_id.into()), ..Self::base(Role::Tool) }
    }

    /// 带图片的工具结果：文字在前，图片引用在后。
    pub fn tool_result_with_images(
        call_id: impl Into<String>,
        text: impl Into<String>,
        images: impl IntoIterator<Item = ToolImage>,
    ) -> Self {
        let mut m = Self::tool_result(call_id, text);
        m.parts.extend(images.into_iter().map(|image| Part::ImageRef { image }));
        m
    }

    /// 所有文本片段拼接。
    pub fn text(&self) -> String {
        let mut out = String::new();
        for p in &self.parts {
            if let Part::Text { text } = p {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
        }
        out
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// 本次请求的全部输入 token（含缓存命中部分）。
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_read_reported: Option<bool>,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl Usage {
    pub fn add(&mut self, other: &Usage) {
        if other.input_tokens > 0 {
            self.cache_read_reported =
                Some((self.input_tokens == 0 || self.knows_cache_hit()) && other.knows_cache_hit());
        }
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.reasoning_tokens += other.reasoning_tokens;
    }

    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0 && self.output_tokens == 0
    }

    pub fn knows_cache_hit(&self) -> bool {
        self.cache_read_reported.unwrap_or(self.cache_read_tokens > 0)
    }

    /// 缓存命中率（0~1），无输入时为 0。
    pub fn cache_hit_ratio(&self) -> f32 {
        if self.input_tokens == 0 { 0.0 } else { self.cache_read_tokens as f32 / self.input_tokens as f32 }
    }
}

/// 一步（一次模型调用）的耗时，用来算生成速度。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepTiming {
    /// 从发出请求到收到第一块内容（文字、思考或工具参数）的毫秒数：含网络往返、服务端排队与预填充。
    #[serde(default)]
    pub ttft_ms: u32,
    /// 第一块内容到最后一块内容之间的毫秒数。
    #[serde(default)]
    pub gen_ms: u32,
    /// 这段时间里生成的 token 数：服务商回报了输出量就按它折算，没有就按文本估算。
    #[serde(default)]
    pub tokens: u32,
}

impl StepTiming {
    /// 每秒生成的 token 数。流太短（不到 0.3 秒，或不到 8 个 token）时误差大过数字本身，不给。
    pub fn tps(&self) -> Option<f32> {
        (self.gen_ms >= 300 && self.tokens >= 8).then_some(self.tokens as f32 * 1000.0 / self.gen_ms as f32)
    }
}

/// 用户消息里以 `<file name="..." type="..." bytes="...">...</file>` 形式附带的文件块。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachedFile {
    pub name: String,
    pub kind: String,
    pub content: String,
    pub source_path: Option<String>,
}

fn escape_xml_attr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_xml_attr(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let matched = [("&amp;", "&"), ("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&apos;", "'")]
            .into_iter()
            .find(|(entity, _)| after.starts_with(entity));
        if let Some((entity, replacement)) = matched {
            out.push_str(replacement);
            rest = &after[entity.len()..];
        } else {
            out.push('&');
            rest = &after[1..];
        }
    }
    out.push_str(rest);
    out
}

/// 生成内联附件块：`bytes` 记录正文的 UTF-8 字节数，正文里即使含 `</file>` 也能精确拆回。
pub fn format_attached_file_block(
    name: &str,
    kind: &str,
    content: &str,
    source_path: Option<&std::path::Path>,
) -> String {
    let mut header = format!(
        "<file name=\"{}\" type=\"{}\" bytes=\"{}\"",
        escape_xml_attr(name),
        escape_xml_attr(kind),
        content.len()
    );
    if let Some(path) = source_path {
        header.push_str(&format!(" path=\"{}\"", escape_xml_attr(&path.to_string_lossy())));
    }
    format!("{header}>\n{content}\n</file>")
}

/// 解析 `<file ...>` 头属性，返回（反转义后的 name、kind、可选 bytes、可选 source_path）。
fn parse_file_header(header_inner: &str) -> Option<(String, String, Option<usize>, Option<String>)> {
    let (name_raw, after_name) = header_inner.split_once("\" type=\"")?;
    let kind_end = after_name.find('"')?;
    let kind_raw = &after_name[..kind_end];
    if name_raw.is_empty() || kind_raw.is_empty() {
        return None;
    }
    let mut tail = &after_name[kind_end + 1..];
    let mut bytes = None;
    let mut path = None;
    while !tail.is_empty() {
        let rest = tail.strip_prefix(' ')?;
        let eq = rest.find("=\"")?;
        let key = &rest[..eq];
        let val_start = &rest[eq + 2..];
        let end = val_start.find('"')?;
        let value = &val_start[..end];
        tail = &val_start[end + 1..];
        match key {
            "bytes" if bytes.is_none() => bytes = Some(value.parse::<usize>().ok()?),
            "path" if path.is_none() => path = Some(unescape_xml_attr(value)),
            _ => return None,
        }
    }
    Some((unescape_xml_attr(name_raw), unescape_xml_attr(kind_raw), bytes, path))
}

/// 从用户消息正文开头拆出所有 `<file ...>` 附件块，返回 `(附件列表, 剩余正文)`；不以合法附件块开头时原样返回。
pub fn extract_attached_files(text: &str) -> (Vec<AttachedFile>, String) {
    let mut files = Vec::new();
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start_matches(['\r', '\n']);
        let Some(after_open) = trimmed.strip_prefix("<file name=\"") else {
            break;
        };
        let Some(first_nl) = after_open.find('\n') else {
            break;
        };
        let header = after_open[..first_nl].trim_end_matches('\r');
        let Some(header_inner) = header.strip_suffix('>') else {
            break;
        };
        let Some((name, kind, bytes, source_path)) = parse_file_header(header_inner) else {
            break;
        };
        let body_start = &after_open[first_nl + 1..];
        let (content, after_close) = if let Some(n) = bytes {
            if body_start.len() < n || !body_start.is_char_boundary(n) {
                break;
            }
            let Some(after) = body_start[n..].strip_prefix("\n</file>") else {
                break;
            };
            if !(after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n")) {
                break;
            }
            (body_start[..n].to_string(), after)
        } else if let Some(after) = body_start.strip_prefix("</file>") {
            if after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n") {
                (String::new(), after)
            } else {
                break;
            }
        } else {
            let Some((content, after)) = find_closing_file_tag(body_start) else {
                break;
            };
            (content.to_string(), after)
        };
        files.push(AttachedFile { name, kind, content, source_path });
        rest = after_close;
    }
    if files.is_empty() {
        return (files, text.to_string());
    }
    let remaining = rest.trim_start_matches(['\r', '\n']).to_string();
    (files, remaining)
}

fn find_closing_file_tag(s: &str) -> Option<(&str, &str)> {
    let needle = "\n</file>";
    let mut search_from = 0;
    while let Some(pos) = s[search_from..].find(needle) {
        let abs = search_from + pos;
        let after = &s[abs + needle.len()..];
        if after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n") {
            let content = s[..abs].strip_suffix('\r').unwrap_or(&s[..abs]);
            return Some((content, after));
        }
        search_from = abs + needle.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_attached_files_parses_multiple_blocks_and_body() {
        let raw = "<file name=\"a.md\" type=\"markdown\">\n# 标题\n正文\n</file>\n\n<file name=\"b.rs\" type=\"rs\">\nfn main() {}\n</file>\n\n请帮我总结";
        let (files, body) = extract_attached_files(raw);
        assert_eq!(files.len(), 2);
        assert_eq!(
            files[0],
            AttachedFile {
                name: "a.md".into(),
                kind: "markdown".into(),
                content: "# 标题\n正文".into(),
                source_path: None,
            }
        );
        assert_eq!(
            files[1],
            AttachedFile { name: "b.rs".into(), kind: "rs".into(), content: "fn main() {}".into(), source_path: None }
        );
        assert_eq!(body, "请帮我总结");
    }

    #[test]
    fn extract_attached_files_handles_file_only_and_empty_file() {
        let raw = "<file name=\"empty.txt\" type=\"text\">\n</file>";
        let (files, body) = extract_attached_files(raw);
        assert_eq!(
            files,
            vec![AttachedFile {
                name: "empty.txt".into(),
                kind: "text".into(),
                content: String::new(),
                source_path: None,
            }]
        );
        assert_eq!(body, "");
    }

    #[test]
    fn attached_file_block_round_trips_closing_tag_empty_trailing_newline_and_utf8() {
        use std::path::Path;

        let cases = [
            ("含闭合标签.txt", "text", "开头\n</file>\n中间\n</file>结尾"),
            ("empty.txt", "text", ""),
            ("trailing.txt", "text", "最后一行自带换行\n"),
            ("crlf.txt", "text", "windows 换行\r\n第二行\r\n"),
            ("中文.rs", "rs", "fn main() { println!(\"你好，世界\"); }\n// </file>\n"),
        ];
        for (name, kind, content) in cases {
            let block = format_attached_file_block(name, kind, content, Some(Path::new("/tmp/目录/a & b.txt")));
            assert!(block.starts_with(&format!(
                "<file name=\"{name}\" type=\"{kind}\" bytes=\"{}\" path=\"/tmp/目录/a &amp; b.txt\">\n",
                content.len()
            )));
            let raw = format!("{block}\n\n用户正文里有 </file> 标签\n第二行");
            let (files, body) = extract_attached_files(&raw);
            assert_eq!(files.len(), 1, "{raw}");
            assert_eq!(files[0].name, name);
            assert_eq!(files[0].kind, kind);
            assert_eq!(files[0].content, content);
            assert_eq!(files[0].source_path.as_deref(), Some("/tmp/目录/a & b.txt"));
            assert_eq!(body, "用户正文里有 </file> 标签\n第二行");
        }

        let no_path = format_attached_file_block("a.txt", "text", "hi", None);
        assert_eq!(no_path, "<file name=\"a.txt\" type=\"text\" bytes=\"2\">\nhi\n</file>");
        let empty = format_attached_file_block("e.txt", "text", "", None);
        assert_eq!(empty, "<file name=\"e.txt\" type=\"text\" bytes=\"0\">\n\n</file>");
        let (files, body) = extract_attached_files(&empty);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].content, "");
        assert_eq!(files[0].source_path, None);
        assert_eq!(body, "");
    }

    #[test]
    fn attached_file_block_escapes_xml_attributes() {
        use std::path::Path;

        let name = "a\"&<b>.txt";
        let path = Path::new("/tmp/x\"&y<z>/a\"&<b>.txt");
        let block = format_attached_file_block(name, "text", "ok", Some(path));
        assert!(block.starts_with(
            "<file name=\"a&quot;&amp;&lt;b&gt;.txt\" type=\"text\" bytes=\"2\" path=\"/tmp/x&quot;&amp;y&lt;z&gt;/a&quot;&amp;&lt;b&gt;.txt\">"
        ));
        let (files, body) = extract_attached_files(&block);
        assert_eq!(body, "");
        assert_eq!(files[0].name, name);
        assert_eq!(files[0].source_path.as_deref(), path.to_str());
    }

    #[test]
    fn extract_attached_files_rejects_malformed_bytes_without_splitting() {
        let bad_num = "<file name=\"a.txt\" type=\"text\" bytes=\"abc\">\nhi\n</file>";
        let (files, body) = extract_attached_files(bad_num);
        assert!(files.is_empty());
        assert_eq!(body, bad_num);

        let out_of_range = "<file name=\"a.txt\" type=\"text\" bytes=\"999\">\nhi\n</file>";
        assert!(extract_attached_files(out_of_range).0.is_empty());
        assert_eq!(extract_attached_files(out_of_range).1, out_of_range);

        // “中文” 共 6 字节，切在 1 处不是 UTF-8 char boundary
        let bad_boundary = "<file name=\"a.txt\" type=\"text\" bytes=\"1\">\n中文\n</file>";
        let (files, body) = extract_attached_files(bad_boundary);
        assert!(files.is_empty());
        assert_eq!(body, bad_boundary);

        // 切点对了，但紧跟的不是 \n</file> 或闭合标签后接了非换行字符
        let bad_close = "<file name=\"a.txt\" type=\"text\" bytes=\"2\">\nhi\n</file>tail";
        assert!(extract_attached_files(bad_close).0.is_empty());
        assert_eq!(extract_attached_files(bad_close).1, bad_close);
        let bad_suffix = "<file name=\"a.txt\" type=\"text\" bytes=\"3\">\nhi\n</file>x";
        assert!(extract_attached_files(bad_suffix).0.is_empty());
        assert_eq!(extract_attached_files(bad_suffix).1, bad_suffix);

        // 第一个块合法、第二个畸形：只拆出第一个，畸形块原样留在正文里
        let good = format_attached_file_block("ok.txt", "text", "你好", None);
        let combined = format!("{good}\n\n{bad_num}");
        let (files, body) = extract_attached_files(&combined);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].content, "你好");
        assert_eq!(body, bad_num);
    }

    #[test]
    fn extract_attached_files_leaves_plain_and_malformed_text_untouched() {
        let plain = "普通消息 <file name=\"a\" type=\"text\">\n内容\n</file>";
        let (files, body) = extract_attached_files(plain);
        assert!(files.is_empty());
        assert_eq!(body, plain);

        let unclosed = "<file name=\"a.txt\" type=\"text\">\n未闭合";
        let (files, body) = extract_attached_files(unclosed);
        assert!(files.is_empty());
        assert_eq!(body, unclosed);
    }
}
