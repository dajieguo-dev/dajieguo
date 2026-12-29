//! 把 MCP 服务的一个工具变成大结果的工具：名字、说明、参数照服务给的，调用走权限管线再转给连接。

use std::sync::Weak;

use async_trait::async_trait;
use base64::Engine;
use djg_core::{Tool, ToolContext, ToolImageData, ToolIntent, ToolKind, ToolOutput};
use serde_json::{Value, json};

use super::host::Inner;
use super::wire::{CallResult, ToolDef};

/// 给模型看的工具名最长多少（各家模型接口都限制在 64 个字符以内）。
const MAX_ALIAS_LEN: usize = 64;
/// 一次结果里最多带几张图。
const MAX_IMAGES: usize = 4;
/// 单张图片最大多少字节。
const MAX_IMAGE_BYTES: usize = 8 << 20;
/// 审批卡片里展示参数的最大字数。
const MAX_DETAIL_CHARS: usize = 4000;

/// 给模型看的工具名：`mcp__<服务 ID>__<工具名>`。工具名里模型接口不认的字符换成 `_`，
/// 太长就截断，两种情况都在末尾加上原名的摘要，不同的原名不会得到同一个名字。
pub fn alias(server_id: &str, tool: &str) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    let budget = MAX_ALIAS_LEN - "mcp__".len() - server_id.len() - "__".len();
    if tool.chars().all(allowed) && tool.len() <= budget {
        return format!("mcp__{server_id}__{tool}");
    }
    let digest = djg_core::tool::content_digest(tool.as_bytes());
    let clean: String = tool.chars().map(|c| if allowed(c) { c } else { '_' }).take(budget - 9).collect();
    format!("mcp__{server_id}__{clean}-{}", &digest[..8])
}

pub struct McpTool {
    pub(super) host: Weak<Inner>,
    pub(super) server_id: String,
    pub(super) server_name: String,
    /// 这个工具是在服务配置的哪一版上接入的（`McpServer::fingerprint`）：会运行什么改过就不再能调用。
    pub(super) identity: String,
    /// 给模型看的名字。
    pub(super) alias: String,
    pub(super) def: ToolDef,
}

impl McpTool {
    pub fn tool_name(&self) -> &str {
        &self.def.name
    }

    pub fn digest(&self) -> &str {
        &self.def.digest
    }

    pub fn title(&self) -> &str {
        self.def.title.as_deref().unwrap_or(&self.def.name)
    }

    /// 界面上用的名字：服务名 · 工具名。
    pub fn label(&self) -> String {
        format!("{} · {}", self.server_name, self.title())
    }

    pub fn info(&self) -> ToolInfo {
        ToolInfo {
            alias: self.alias.clone(),
            name: self.def.name.clone(),
            title: self.title().to_string(),
            description: self.def.description.clone(),
            digest: self.def.digest.clone(),
            hint: Hint::of(self.def.annotations.as_ref()),
        }
    }
}

#[async_trait]
impl Tool for McpTool {
    fn name(&self) -> &str {
        &self.alias
    }

    fn description(&self) -> String {
        // 说明前面标出它来自哪个外部服务；说明本身是服务写的，不当作大结果的话
        let about = if self.def.description.trim().is_empty() { self.title() } else { self.def.description.trim() };
        format!("[MCP server \"{}\", tool \"{}\"] {about}", self.server_name, self.def.name)
    }

    fn parameters(&self) -> Value {
        self.def.input_schema.clone()
    }

    fn kind(&self) -> ToolKind {
        ToolKind::Mcp
    }

    fn intent(&self, args: &Value, _cx: &ToolContext) -> ToolIntent {
        let mut detail = serde_json::to_string_pretty(args).unwrap_or_default();
        if detail.chars().count() > MAX_DETAIL_CHARS {
            detail = detail.chars().take(MAX_DETAIL_CHARS).collect::<String>() + "…";
        }
        ToolIntent::new(self.label()).detail(detail)
    }

    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let Some(host) = self.host.upgrade() else {
            return ToolOutput::err(::djg_l10n::t!("MCP 已经关闭，这个工具不能再用了。"));
        };
        host.call(self, args, &cx).await
    }
}

// ---------------------------------------------------------------- 调用结果

fn push_line(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push('\n');
    }
    text.push_str(line);
}

/// 图片的像素尺寸，只认模型接口收的几种格式。读不出来就当不是合格的图片。
fn image_size(bytes: &[u8]) -> Option<(u32, u32)> {
    let be32 = |at: usize| bytes.get(at..at + 4).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
    let le16 = |at: usize| bytes.get(at..at + 2).map(|b| u32::from(u16::from_le_bytes([b[0], b[1]])));
    let le24 = |at: usize| bytes.get(at..at + 3).map(|b| u32::from_le_bytes([b[0], b[1], b[2], 0]));
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if bytes.starts_with(&[0xFF, 0xD8]) {
        // 逐段找 SOF（帧头）
        let mut at = 2;
        while at + 4 <= bytes.len() {
            if bytes[at] != 0xFF {
                return None;
            }
            let marker = bytes[at + 1];
            if marker == 0xFF {
                at += 1;
                continue;
            }
            let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
            if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
                let height = u32::from(u16::from_be_bytes([*bytes.get(at + 5)?, *bytes.get(at + 6)?]));
                let width = u32::from(u16::from_be_bytes([*bytes.get(at + 7)?, *bytes.get(at + 8)?]));
                return Some((width, height));
            }
            at += 2 + length;
        }
        return None;
    }
    if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        return match bytes.get(12..16)? {
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            b"VP8 " => Some((le16(26)? & 0x3FFF, le16(28)? & 0x3FFF)),
            b"VP8L" => {
                let bits = u32::from_le_bytes(bytes.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1))
            }
            _ => None,
        };
    }
    None
}

fn media_type_ok(media_type: &str) -> bool {
    matches!(media_type, "image/png" | "image/jpeg" | "image/webp" | "image/gif")
}

/// 一块 `image` 内容变成模型能收的图片；不行的给出原因。
fn read_image(item: &Value) -> Result<ToolImageData, String> {
    let media_type = item.get("mimeType").and_then(Value::as_str).unwrap_or("").to_ascii_lowercase();
    if !media_type_ok(&media_type) {
        return Err(::djg_l10n::t!("不支持的图片格式 {media_type}"; media_type: media_type));
    }
    let data = item.get("data").and_then(Value::as_str).unwrap_or("");
    if data.len() > MAX_IMAGE_BYTES * 4 / 3 + 4 {
        return Err(::djg_l10n::t!("图片超过 {mb} MiB"; mb: MAX_IMAGE_BYTES >> 20));
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|_| ::djg_l10n::t!("图片数据不是合法的 Base64").to_string())?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(::djg_l10n::t!("图片超过 {mb} MiB"; mb: MAX_IMAGE_BYTES >> 20));
    }
    let (width, height) = image_size(&bytes).ok_or_else(|| ::djg_l10n::t!("读不出图片的尺寸").to_string())?;
    Ok(ToolImageData { media_type, bytes, width, height })
}

/// 调用结果变成给模型的输出：文字原样拼起来，图片带上，其余的类型各用一行说明替代。
pub fn render(result: CallResult) -> ToolOutput {
    let mut text = String::new();
    let mut images: Vec<ToolImageData> = Vec::new();
    for item in &result.content {
        match item.get("type").and_then(Value::as_str) {
            Some("text") => push_line(&mut text, item.get("text").and_then(Value::as_str).unwrap_or("")),
            Some("image") => match read_image(item) {
                Ok(_) if images.len() >= MAX_IMAGES => {
                    push_line(&mut text, &::djg_l10n::t!("[还有图片没有带上：一次最多 {n} 张]"; n: MAX_IMAGES));
                }
                Ok(image) => images.push(image),
                Err(reason) => push_line(&mut text, &::djg_l10n::t!("[有一张图片没有带上：{reason}]"; reason: reason)),
            },
            Some("audio") => push_line(&mut text, ::djg_l10n::t!("[服务返回了一段音频，大结果不处理音频]")),
            Some("resource_link") => {
                let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                let uri = item.get("uri").and_then(Value::as_str).unwrap_or("");
                push_line(&mut text, format!("[resource] {name} {uri}").trim_end());
            }
            Some("resource") => {
                let resource = item.get("resource").cloned().unwrap_or(Value::Null);
                let uri = resource.get("uri").and_then(Value::as_str).unwrap_or("");
                match resource.get("text").and_then(Value::as_str) {
                    Some(body) => push_line(&mut text, &format!("[resource {uri}]\n{body}")),
                    None => push_line(&mut text, &::djg_l10n::t!("[资源 {uri} 是二进制内容，没有带上]"; uri: uri)),
                }
            }
            Some(other) => push_line(&mut text, &::djg_l10n::t!("[不认识的内容类型 {other}，没有带上]"; other: other)),
            None => {}
        }
    }
    // 服务可以只给结构化结果；带了文字的话以文字为准
    if text.trim().is_empty()
        && let Some(structured) = &result.structured
    {
        text = serde_json::to_string_pretty(structured).unwrap_or_default();
    }
    if text.trim().is_empty() && images.is_empty() {
        text = if result.is_error {
            ::djg_l10n::t!("服务报告了错误，但没有给出说明。").to_string()
        } else {
            ::djg_l10n::t!("（服务没有返回内容）").to_string()
        };
    }
    let mut output = if result.is_error { ToolOutput::err(text) } else { ToolOutput::ok(text) };
    for image in images {
        output = output.image(image);
    }
    output
}

/// 工具参数是不是一个 JSON 对象（模型有时会给出别的）。
pub fn arguments_object(args: Value) -> Result<Value, String> {
    match args {
        Value::Null => Ok(json!({})),
        Value::Object(_) => Ok(args),
        _ => Err(::djg_l10n::t!("工具参数必须是 JSON 对象。").to_string()),
    }
}

impl std::fmt::Debug for McpTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpTool").field("alias", &self.alias).field("server", &self.server_id).finish()
    }
}

/// 一个服务当前发布的工具（给界面和权限判断看）。
#[derive(Clone, Debug)]
pub struct ToolInfo {
    pub alias: String,
    pub name: String,
    pub title: String,
    pub description: String,
    pub digest: String,
    /// 服务自己声明的提示（只读 / 有破坏性）。没有任何验证，只当参考。
    pub hint: Hint,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Hint {
    #[default]
    None,
    ReadOnly,
    Destructive,
}

impl Hint {
    pub fn of(annotations: Option<&Value>) -> Self {
        let flag = |key: &str| annotations.and_then(|a| a.get(key)).and_then(Value::as_bool);
        if flag("destructiveHint") == Some(true) {
            Self::Destructive
        } else if flag("readOnlyHint") == Some(true) {
            Self::ReadOnly
        } else {
            Self::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 工具别名_合规的原样_不合规的换字符加摘要_不会撞名() {
        assert_eq!(alias("files", "read_file"), "mcp__files__read_file");
        assert_eq!(alias("files", "Read-File9"), "mcp__files__Read-File9");
        let dotted = alias("files", "fs.read");
        assert!(dotted.starts_with("mcp__files__fs_read-"), "{dotted}");
        assert_ne!(dotted, alias("files", "fs_read"), "the dotted name must not collide with the plain one");
        assert_ne!(alias("files", "fs.read"), alias("files", "fs:read"));
        assert_eq!(alias("files", "fs.read"), alias("files", "fs.read"), "stable between refreshes");
        // 太长：截断，仍然不超过 64，不同的长名字不同
        let long_a = format!("{}a", "x".repeat(100));
        let long_b = format!("{}b", "x".repeat(100));
        for name in [alias(&"i".repeat(20), &long_a), alias("f", &long_a), alias("f", "ünïcode名字")] {
            assert!(name.len() <= MAX_ALIAS_LEN, "{name}");
            assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')), "{name}");
        }
        assert_ne!(alias("f", &long_a), alias("f", &long_b));
        // 刚好放得下的不动
        let exact = "t".repeat(MAX_ALIAS_LEN - "mcp__".len() - "files".len() - 2);
        assert_eq!(alias("files", &exact), format!("mcp__files__{exact}"));
        assert!(alias("files", &format!("{exact}t")).len() <= MAX_ALIAS_LEN);
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes
    }

    #[test]
    fn 图片尺寸_四种格式都能读_坏的读不出() {
        assert_eq!(image_size(&png(640, 480)), Some((640, 480)));
        let mut gif = b"GIF89a".to_vec();
        gif.extend([0x80, 0x02, 0xE0, 0x01]);
        assert_eq!(image_size(&gif), Some((640, 480)));
        // JPEG：SOI，一个 JFIF 段，再是 SOF0（高 480 宽 640）
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        jpeg.extend([0u8; 14]);
        jpeg.extend([0xFF, 0xC0, 0x00, 0x11, 0x08, 0x01, 0xE0, 0x02, 0x80]);
        assert_eq!(image_size(&jpeg), Some((640, 480)));
        // WebP 的三种编码
        let riff = |chunk: &[u8; 4], body: &[u8]| {
            let mut bytes = b"RIFF\0\0\0\0WEBP".to_vec();
            bytes.extend(chunk);
            bytes.extend((body.len() as u32).to_le_bytes());
            bytes.extend(body);
            bytes
        };
        let mut vp8x = vec![0u8; 4];
        vp8x.extend([0x7F, 0x02, 0x00, 0xDF, 0x01, 0x00]);
        assert_eq!(image_size(&riff(b"VP8X", &vp8x)), Some((640, 480)));
        // 有损编码：3 字节帧标记，3 字节起始码，然后是宽和高（各 14 位）
        let mut vp8 = vec![0x00, 0x00, 0x00, 0x9D, 0x01, 0x2A];
        vp8.extend([0x80, 0x02, 0xE0, 0x01]);
        assert_eq!(image_size(&riff(b"VP8 ", &vp8)), Some((640, 480)));
        let bits: u32 = 639 | (479 << 14);
        let mut vp8l = vec![0x2F];
        vp8l.extend(bits.to_le_bytes());
        assert_eq!(image_size(&riff(b"VP8L", &vp8l)), Some((640, 480)));
        for bad in [&b""[..], b"not an image", b"\x89PNG\r\n\x1a\n", &[0xFF, 0xD8, 0xFF], b"RIFF"] {
            assert_eq!(image_size(bad), None, "{bad:?}");
        }
    }

    fn encoded(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn 结果转成输出_文字拼起来_图片带上_不能带的说明原因() {
        let out = render(CallResult {
            content: vec![
                json!({ "type": "text", "text": "line one" }),
                json!({ "type": "image", "mimeType": "image/png", "data": encoded(&png(2, 3)) }),
                json!({ "type": "image", "mimeType": "image/bmp", "data": "AAAA" }),
                json!({ "type": "image", "mimeType": "image/png", "data": "!!!" }),
                json!({ "type": "audio", "mimeType": "audio/wav", "data": "AAAA" }),
                json!({ "type": "resource_link", "name": "doc", "uri": "file:///a.md" }),
                json!({ "type": "resource", "resource": { "uri": "file:///b.txt", "text": "body" } }),
                json!({ "type": "resource", "resource": { "uri": "file:///c.bin", "blob": "AAAA" } }),
                json!({ "type": "hologram" }),
                json!({ "text": "no type" }),
            ],
            structured: Some(json!({ "ignored": true })),
            is_error: false,
        });
        assert!(!out.is_error);
        assert_eq!(out.images.len(), 1);
        assert_eq!((out.images[0].width, out.images[0].height, out.images[0].media_type.as_str()), (2, 3, "image/png"));
        for expected in
            ["line one", "file:///a.md", "[resource file:///b.txt]\nbody", "file:///c.bin", "hologram", "bmp", "Base64"]
        {
            assert!(out.text.contains(expected), "missing {expected:?} in {}", out.text);
        }
        assert!(!out.text.contains("ignored"), "structured content is only used when there is no text");
    }

    #[test]
    fn 结果转成输出_只有结构化内容就用它_空的结果有说明_出错标记保留() {
        let structured = render(CallResult { content: vec![], structured: Some(json!({ "n": 1 })), is_error: false });
        assert!(structured.text.contains("\"n\": 1") && !structured.is_error);
        let empty = render(CallResult::default());
        assert!(!empty.text.trim().is_empty() && !empty.is_error);
        let failed = render(CallResult {
            content: vec![json!({ "type": "text", "text": "boom" })],
            structured: None,
            is_error: true,
        });
        assert!(failed.is_error && failed.text == "boom");
        let silent = render(CallResult { is_error: true, ..Default::default() });
        assert!(silent.is_error && !silent.text.trim().is_empty());
        let many = render(CallResult {
            content: (0..MAX_IMAGES + 2)
                .map(|_| json!({ "type": "image", "mimeType": "image/png", "data": encoded(&png(1, 1)) }))
                .collect(),
            structured: None,
            is_error: false,
        });
        assert_eq!(many.images.len(), MAX_IMAGES);
        assert!(!many.text.is_empty(), "the extra images are mentioned");
        let big = render(CallResult {
            content: vec![json!({ "type": "image", "mimeType": "image/png", "data": "A".repeat(MAX_IMAGE_BYTES * 2) })],
            structured: None,
            is_error: false,
        });
        assert!(big.images.is_empty() && !big.text.is_empty());
    }

    #[test]
    fn 参数必须是对象_空的当作没有参数() {
        assert_eq!(arguments_object(Value::Null).unwrap(), json!({}));
        assert_eq!(arguments_object(json!({ "a": 1 })).unwrap(), json!({ "a": 1 }));
        for bad in [json!([1]), json!("x"), json!(3)] {
            assert!(arguments_object(bad).is_err());
        }
    }

    #[test]
    fn 服务自己声明的提示_破坏性优先() {
        assert_eq!(Hint::of(None), Hint::None);
        assert_eq!(Hint::of(Some(&json!({ "readOnlyHint": true }))), Hint::ReadOnly);
        assert_eq!(Hint::of(Some(&json!({ "readOnlyHint": true, "destructiveHint": true }))), Hint::Destructive);
        assert_eq!(Hint::of(Some(&json!({ "readOnlyHint": false, "destructiveHint": false }))), Hint::None);
    }
}
