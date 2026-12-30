//! 会话批量导出：把选中的会话写成一个文件夹里的 Markdown 文件，再加一份索引清单。
//!
//! 导出是给人读的，不能代替完整备份：不含恢复点、设置、凭据，也不含模型服务要求原样回传的私有数据，
//! 推理过程也不导出。几条约束：
//!
//! - 只读：不占会话的写锁，会话文件和元数据一个字节都不动；
//! - 默认只有用户消息和 Agent 回复的正文；工具记录、路径、图片由调用者逐类选择（`Include`）；
//! - 先写进目标文件夹下的临时文件夹，全部写完才改成最终名字；取消、磁盘写满、写不进去就只把这个临时文件夹清掉；
//! - 文件一律 `create_new`：不覆盖已有文件，也不会顺着链接写到别处；文件名只留安全字符，并带上会话 ID 的后缀；
//! - 每个会话从开始导出的那一刻起算：之后才追加的事件不进文件，文件头里写明导出到第几号事件。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use base64::Engine as _;
use chrono::{DateTime, Local, Utc};
use djg_core::event::{ApprovalOutcome, EventKind, SessionEvent};
use djg_core::schedule::RunStatus;
use djg_core::session::{SessionMeta, display_title};
use djg_core::{Harness, Part};

/// 临时文件夹里的标记文件：清理时只动带这个标记、而且是自己刚建的文件夹。
const MARKER: &str = ".dajieguo-export";
/// 文件名里的标题最多留这么多个字符。
const NAME_CHARS: usize = 40;
/// 文件名里会话 ID 的后缀长度。ID 是时间序的，前面的字符大批会话都一样，后面才是随机的。
const ID_SUFFIX: usize = 12;
/// 单张图片超过这个大小就不导出。
const IMAGE_LIMIT: u64 = 32 << 20;

/// 逐类选择要不要带上的内容。正文（用户消息和 Agent 回复）永远在。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Include {
    /// 工具调用的参数、结果全文和审批记录。
    pub tools: bool,
    /// 项目文件夹和主目录的绝对路径。不带时，正文和工具记录里的这些路径写成 `<project>` 和 `~`。
    pub paths: bool,
    /// 图片：用户附上的；带上工具记录时也包括工具带回的截图。
    pub images: bool,
}

/// 渲染要用到的、不属于会话本身的信息。
#[derive(Clone, Debug, Default)]
pub struct Context {
    /// 项目文件夹 → 显示名；没登记的用文件夹名。
    pub labels: HashMap<PathBuf, String>,
    /// 用户主目录；路径不导出时，它下面的路径写成 `~`。
    pub home: Option<PathBuf>,
}

impl Context {
    fn label(&self, workspace: &Path) -> String {
        self.labels.get(workspace).cloned().unwrap_or_else(|| folder_name(workspace))
    }
}

fn folder_name(path: &Path) -> String {
    path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
}

pub struct Request {
    /// 要导出的顶层会话，按这个顺序处理、列进索引。
    pub sessions: Vec<String>,
    pub include: Include,
    /// 一个已经存在的文件夹；结果放在它下面新建的子文件夹里。
    pub parent: PathBuf,
    pub context: Context,
}

#[derive(Clone, Debug)]
pub struct Progress {
    /// 已经处理完几个。
    pub done: usize,
    pub total: usize,
    /// 正在处理的那个的标题。
    pub title: String,
}

/// 一个会话的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Exported {
        /// 文件夹里的文件名。
        file: String,
        /// 用户消息和 Agent 回复一共几条。
        messages: usize,
        tool_calls: usize,
        images: usize,
        /// 想导出、没导出成的图片数。
        images_skipped: usize,
        /// 导出到第几号事件。
        through_seq: u64,
        /// 记录文件有异常，只导出了能读出来的部分。
        damaged: bool,
    },
    /// 没有用户消息和 Agent 回复，没什么可导的。
    Empty,
    Failed(String),
    /// 取消或中止了，没轮到。
    NotRun,
}

#[derive(Clone, Debug)]
pub struct Item {
    pub id: String,
    pub title: String,
    pub project: String,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finish {
    Done,
    /// 用户取消了。临时文件夹已清掉，什么都没留下。
    Cancelled,
    /// 磁盘写满、目标不能写、改名失败等：说明原因。
    Aborted(String),
}

#[derive(Clone, Debug)]
pub struct Report {
    /// 最终的导出文件夹。取消和中止时是 `None`（临时文件夹已清掉）；只有最后一步改名失败时是留下来的那个文件夹。
    pub folder: Option<PathBuf>,
    /// 与 `Request::sessions` 同序，逐个会话一条。
    pub items: Vec<Item>,
    pub finish: Finish,
}

impl Report {
    pub fn count(&self, pick: impl Fn(&Outcome) -> bool) -> usize {
        self.items.iter().filter(|item| pick(&item.outcome)).count()
    }

    pub fn exported(&self) -> usize {
        self.count(|o| matches!(o, Outcome::Exported { .. }))
    }
}

/// 对话框里给一个会话看的预览。
pub struct Preview {
    pub markdown: String,
    /// 内容比预览长，被截掉了后面。
    pub truncated: bool,
    pub messages: usize,
    pub tool_calls: usize,
}

// ---- 渲染 ------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Speaker {
    User,
    Agent,
}

enum Piece {
    Text(String),
    /// 第几张待写出的图片；写出之后换成图片引用，没写成就换成一句说明。
    Image(usize),
}

enum Source {
    /// 用户附上的图片，base64 在事件里。
    Inline(String),
    /// 工具带回的截图，文件在会话的 artifacts 目录里。
    Artifact(String),
}

struct PendingImage {
    source: Source,
    media_type: String,
    label: String,
}

struct Rendered {
    header: String,
    pieces: Vec<Piece>,
    images: Vec<PendingImage>,
    messages: usize,
    tool_calls: usize,
    through_seq: u64,
    damaged: bool,
}

impl Rendered {
    fn assemble(self, mut resolve: impl FnMut(usize, &PendingImage) -> String) -> String {
        let mut out = self.header;
        for piece in self.pieces {
            match piece {
                Piece::Text(text) => out.push_str(&text),
                Piece::Image(ix) => out.push_str(&resolve(ix, &self.images[ix])),
            }
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        out
    }
}

/// 把项目文件夹和主目录的绝对路径换成占位符。只认整段路径：`/Users/me/app` 不会误伤 `/Users/me/app2`。
struct Scrub {
    rules: Vec<(String, &'static str)>,
}

impl Scrub {
    fn new(workspace: &Path, home: Option<&Path>) -> Self {
        let mut rules = Vec::new();
        for (path, token) in [(Some(workspace), "<project>"), (home, "~")] {
            let Some(path) = path else { continue };
            let text = path.to_string_lossy().into_owned();
            if text.chars().count() < 2 {
                continue;
            }
            let slashed = text.replace('\\', "/");
            if slashed != text {
                rules.push((slashed, token));
            }
            // 工具参数是以 JSON 文本导出的：Windows 路径里的反斜杠在里面写成 `\\`
            let escaped = text.replace('\\', "\\\\");
            if escaped != text {
                rules.push((escaped, token));
            }
            rules.push((text, token));
        }
        Self { rules }
    }

    fn apply(&self, text: &str) -> String {
        self.rules.iter().fold(text.to_owned(), |text, (prefix, token)| replace_path(&text, prefix, token))
    }
}

fn replace_path(text: &str, prefix: &str, token: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (start, _) in text.match_indices(prefix) {
        let end = start + prefix.len();
        if start < copied {
            continue;
        }
        let word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
        let before_ok = text[..start].chars().next_back().is_none_or(|c| !word(c));
        // 后面是 `.扩展名` 这样的也算同一个名字的一部分；句末的句号不算
        let after_ok = match text[end..].chars().next() {
            None => true,
            Some('.') => !text[end + 1..].chars().next().is_some_and(word),
            Some(c) => !word(c),
        };
        if before_ok && after_ok {
            out.push_str(&text[copied..start]);
            out.push_str(token);
            copied = end;
        }
    }
    out.push_str(&text[copied..]);
    out
}

struct Doc {
    include: Include,
    scrub: Option<Scrub>,
    started: DateTime<Utc>,
    pieces: Vec<Piece>,
    images: Vec<PendingImage>,
    speaker: Option<Speaker>,
    messages: usize,
    tool_calls: usize,
    through_seq: u64,
}

impl Doc {
    fn new(meta: &SessionMeta, include: Include, ctx: &Context, started: DateTime<Utc>) -> Self {
        Self {
            include,
            scrub: (!include.paths).then(|| Scrub::new(&meta.workspace, ctx.home.as_deref())),
            started,
            pieces: Vec::new(),
            images: Vec::new(),
            speaker: None,
            messages: 0,
            tool_calls: 0,
            through_seq: 0,
        }
    }

    fn scrubbed(&self, text: &str) -> String {
        self.scrub.as_ref().map_or_else(|| text.to_owned(), |scrub| scrub.apply(text))
    }

    /// 一段正文（会按设置抹掉路径），后面空一行。
    fn text(&mut self, text: &str) {
        let text = self.scrubbed(text.trim_end());
        self.pieces.push(Piece::Text(format!("{text}\n\n")));
    }

    /// 我们自己写的说明，不用抹路径。
    fn note(&mut self, text: String) {
        self.pieces.push(Piece::Text(format!("{text}\n\n")));
    }

    fn speak(&mut self, who: Speaker) {
        if self.speaker == Some(who) {
            return;
        }
        self.speaker = Some(who);
        let name = match who {
            Speaker::User => ::djg_l10n::t!("用户"),
            Speaker::Agent => "Agent",
        };
        self.note(format!("## {name}"));
    }

    fn image(&mut self, media_type: &str, label: &str, source: Source) {
        let label = label.replace(['[', ']', '\n', '\r'], " ");
        self.images.push(PendingImage { source, media_type: media_type.to_owned(), label });
        self.pieces.push(Piece::Image(self.images.len() - 1));
    }

    fn feed(&mut self, event: &SessionEvent) {
        // 导出开始之后才追加的事件不算
        if event.ts > self.started {
            return;
        }
        self.through_seq = self.through_seq.max(event.seq);
        match &event.kind {
            EventKind::UserMessage { parts, injected, .. } => {
                if *injected {
                    // 后台任务完成之类的系统通知，不是用户写的：只在带上工具记录时留
                    if self.include.tools {
                        let text = parts_text(parts);
                        if !text.trim().is_empty() {
                            self.note(format!("### {}", ::djg_l10n::t!("系统通知")));
                            self.text(&text);
                        }
                    }
                    return;
                }
                self.user_message(parts);
            }
            EventKind::AssistantMessage { text, .. } => {
                if !text.trim().is_empty() {
                    self.speak(Speaker::Agent);
                    self.text(text);
                    self.messages += 1;
                }
            }
            EventKind::ToolCall { name, arguments, .. } => {
                self.tool_calls += 1;
                if self.include.tools {
                    let body = match arguments {
                        serde_json::Value::String(raw) => raw.clone(),
                        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
                    };
                    let title = ::djg_l10n::t!("工具调用：{name}"; name: name);
                    self.note(format!("### {title}"));
                    let body = self.scrubbed(&body);
                    self.note(fenced("json", &body));
                }
            }
            EventKind::ToolResult { name, content, is_error, images, .. } => {
                if self.include.tools {
                    let title = if *is_error {
                        ::djg_l10n::t!("工具结果：{name}（出错）"; name: name)
                    } else {
                        ::djg_l10n::t!("工具结果：{name}"; name: name)
                    };
                    self.note(format!("### {title}"));
                    let body = self.scrubbed(content);
                    self.note(fenced("text", &body));
                    for image in images {
                        if self.include.images {
                            self.image(&image.media_type, &image.file, Source::Artifact(image.file.clone()));
                        } else {
                            self.note(::djg_l10n::t!("[图片未导出：{name}]"; name: image.file.as_str()));
                        }
                    }
                }
            }
            EventKind::ApprovalResolved { summary, outcome, .. } => {
                if self.include.tools {
                    let outcome = match outcome {
                        ApprovalOutcome::AllowedOnce => ::djg_l10n::t!("已批准这一次"),
                        ApprovalOutcome::AllowedSession => ::djg_l10n::t!("本会话内已批准"),
                        ApprovalOutcome::AllowedAlways => ::djg_l10n::t!("已设为始终允许"),
                        ApprovalOutcome::Denied => ::djg_l10n::t!("已拒绝"),
                    };
                    let line = ::djg_l10n::t!("审批：{summary} → {outcome}"; summary: summary, outcome: outcome);
                    let line = self.scrubbed(&line);
                    self.note(format!("> {line}"));
                }
            }
            EventKind::TurnFinished { status, .. } => {
                if matches!(status, RunStatus::Failed | RunStatus::Interrupted) {
                    self.note(format!("> {}", ::djg_l10n::t!("（这一轮没有完成：{status}）"; status: status.label())));
                }
            }
            // 压缩的摘要、设置变更、标题变更和提示都不是对话内容；原始消息本来就还在事件里
            _ => {}
        }
    }

    fn user_message(&mut self, parts: &[Part]) {
        let mut any = false;
        for part in parts {
            match part {
                Part::Text { text } if !text.trim().is_empty() => {
                    if !any {
                        self.speak(Speaker::User);
                        any = true;
                    }
                    self.text(text);
                }
                Part::Image { media_type, data, name } => {
                    if !any {
                        self.speak(Speaker::User);
                        any = true;
                    }
                    let label = name.clone().unwrap_or_else(|| media_type.clone());
                    if self.include.images {
                        self.image(media_type, &label, Source::Inline(data.clone()));
                    } else {
                        self.note(::djg_l10n::t!("[图片未导出：{name}]"; name: label.as_str()));
                    }
                }
                _ => {}
            }
        }
        if any {
            self.messages += 1;
        }
    }
}

fn parts_text(parts: &[Part]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            Part::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 用围栏代码块装一段原文。围栏比内容里最长的连续反引号还长，内容里有 ``` 也不会提前结束。
fn fenced(lang: &str, body: &str) -> String {
    let longest = body.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat((longest + 1).max(3));
    format!("{fence}{lang}\n{}\n{fence}", body.trim_end_matches('\n'))
}

fn local_time(time: DateTime<Utc>) -> String {
    time.with_timezone(&Local).format("%Y-%m-%d %H:%M").to_string()
}

fn title_of(meta: &SessionMeta) -> String {
    let title = display_title(&meta.title).trim();
    if title.is_empty() { ::djg_l10n::t!("未命名对话").to_owned() } else { title.to_owned() }
}

/// 从头到尾读一遍这个会话，渲染成文档。读的过程不占写锁；会话在内存里时读的是内存里的快照。
fn render(
    harness: &Harness,
    meta: &SessionMeta,
    include: Include,
    ctx: &Context,
    started: DateTime<Utc>,
) -> Result<Rendered, String> {
    let mut doc = Doc::new(meta, include, ctx, started);
    let latest = harness.read_session(&meta.id, |event| doc.feed(event)).map_err(|e| e.to_string())?;
    let damaged = latest.storage_needs_repair;

    let mut header = format!("# {}\n\n", doc.scrubbed(&title_of(&latest)));
    let mut line = |text: String| header.push_str(&format!("- {text}\n"));
    line(::djg_l10n::t!("会话 ID：{id}"; id: latest.id.as_str()));
    line(::djg_l10n::t!("项目：{name}"; name: ctx.label(&latest.workspace)));
    if include.paths {
        line(::djg_l10n::t!("路径：{path}"; path: latest.workspace.display()));
    }
    line(::djg_l10n::t!("创建时间：{time}"; time: local_time(latest.created_at)));
    line(::djg_l10n::t!("最后更新：{time}"; time: local_time(latest.updated_at)));
    line(::djg_l10n::t!("导出范围：到第 {seq} 号事件，共 {n} 条消息"; seq: doc.through_seq, n: doc.messages));
    line(if include.tools {
        ::djg_l10n::t!("工具记录：已包含（{n} 次调用）"; n: doc.tool_calls)
    } else {
        ::djg_l10n::t!("工具记录：未包含（共 {n} 次调用）"; n: doc.tool_calls)
    });
    header.push('\n');
    if damaged {
        header.push_str(&format!("> {}\n\n", ::djg_l10n::t!("记录文件有异常，下面是能读出来的部分，可能不完整。")));
    }

    Ok(Rendered {
        header,
        pieces: doc.pieces,
        images: doc.images,
        messages: doc.messages,
        tool_calls: doc.tool_calls,
        through_seq: doc.through_seq,
        damaged,
    })
}

/// 取一个会话导出后的样子，给对话框预览。图片不写出，只显示将会出现的引用。
pub fn preview(
    harness: &Harness,
    id: &str,
    include: Include,
    ctx: &Context,
    max_chars: usize,
) -> Result<Preview, String> {
    let meta = harness.cached_meta(id).ok_or_else(|| ::djg_l10n::t!("会话不存在或已被删除").to_owned())?;
    let rendered = render(harness, &meta, include, ctx, Utc::now())?;
    let (messages, tool_calls) = (rendered.messages, rendered.tool_calls);
    let full = rendered.assemble(|ix, image| format!("![{}](images/{:03})\n\n", image.label, ix + 1));
    let truncated = full.chars().count() > max_chars;
    let markdown = if truncated { full.chars().take(max_chars).collect() } else { full };
    Ok(Preview { markdown, truncated, messages, tool_calls })
}

// ---- 文件名 ----------------------------------------------------------------------------------------

/// 标题里只留字母、数字（任何语言）、`-` 和 `_`，其余各种符号折成一个 `-`；
/// 路径分隔符、冒号、引号、控制字符、emoji 这些都在「其余」里，Windows 和各种文件系统都认。
fn slug(title: &str) -> String {
    let mut out = String::new();
    let mut dash = true;
    for c in title.chars() {
        if out.chars().count() >= NAME_CHARS {
            break;
        }
        if c.is_alphanumeric() || c == '_' {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

/// `20261215-标题-<ID 后缀>`：日期在前，文件管理器里按名字排就是按时间排；重名时在后面加序号。
fn unique_stem(meta: &SessionMeta, used: &mut HashSet<String>) -> String {
    let date = meta.created_at.with_timezone(&Local).format("%Y%m%d");
    let slug = slug(&title_of(meta));
    let slug = if slug.is_empty() { "session".to_owned() } else { slug };
    let start = meta.id.chars().count().saturating_sub(ID_SUFFIX);
    let id: String = meta.id.chars().skip(start).filter(|c| c.is_ascii_alphanumeric()).collect();
    let base = format!("{date}-{slug}-{id}");
    let mut stem = base.clone();
    let mut n = 1;
    while !used.insert(stem.to_lowercase()) {
        n += 1;
        stem = format!("{base}-{n}");
    }
    stem
}

// ---- 写文件 ----------------------------------------------------------------------------------------

type WriteFn = fn(&Path, &[u8]) -> io::Result<()>;

/// 只建新文件：已经有同名的（包括指向别处的链接）就报错，不覆盖、不跟随。
fn write_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    file.write_all(bytes)
}

fn disk_full(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded)
}

/// 整个导出都得停下来的错误（磁盘写满），区别于只影响一个会话的错误。
struct Fatal(String);

fn stop(error: &io::Error) -> Fatal {
    Fatal(::djg_l10n::t!("磁盘空间不足，写不下了：{e}"; e: error))
}

fn extension(media_type: &str) -> &'static str {
    match media_type {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "bin",
    }
}

/// 读会话 artifacts 目录里的一张截图。只认目录下的普通文件：不跟随链接，也不接受带路径分隔符的名字。
fn read_artifact(dir: &Path, file: &str) -> Result<Vec<u8>, String> {
    let mut parts = Path::new(file).components();
    let (Some(Component::Normal(name)), None) = (parts.next(), parts.next()) else {
        return Err(::djg_l10n::t!("图片的位置不安全，已跳过").to_owned());
    };
    let path = dir.join(name);
    let meta = fs::symlink_metadata(&path).map_err(|_| ::djg_l10n::t!("图片文件已经不在了").to_owned())?;
    if !meta.is_file() {
        return Err(::djg_l10n::t!("图片不是普通文件，已跳过").to_owned());
    }
    if meta.len() > IMAGE_LIMIT {
        return Err(::djg_l10n::t!("图片太大，已跳过").to_owned());
    }
    fs::read(&path).map_err(|e| ::djg_l10n::t!("读取图片失败：{e}"; e: e))
}

/// 把图片写进 `<folder>/<rel_dir>/`，返回每张的结果：成功是相对路径，失败是原因。
fn write_images(
    images: &[PendingImage],
    artifacts: &Path,
    folder: &Path,
    rel_dir: &str,
    write: WriteFn,
) -> Result<Vec<Result<String, String>>, Fatal> {
    let mut results = Vec::with_capacity(images.len());
    if images.is_empty() {
        return Ok(results);
    }
    let dir = folder.join(rel_dir);
    if let Err(e) = fs::create_dir_all(&dir) {
        if disk_full(&e) {
            return Err(stop(&e));
        }
        let reason = ::djg_l10n::t!("写入失败：{e}"; e: e);
        return Ok(images.iter().map(|_| Err(reason.clone())).collect());
    }
    for (n, image) in images.iter().enumerate() {
        let bytes = match &image.source {
            Source::Inline(data) => base64::engine::general_purpose::STANDARD
                .decode(data.trim())
                .map_err(|_| ::djg_l10n::t!("图片数据无法解码").to_owned()),
            Source::Artifact(file) => read_artifact(artifacts, file),
        };
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(reason) => {
                results.push(Err(reason));
                continue;
            }
        };
        let name = format!("{:03}.{}", n + 1, extension(&image.media_type));
        match write(&dir.join(&name), &bytes) {
            Ok(()) => results.push(Ok(format!("{rel_dir}/{name}"))),
            Err(e) if disk_full(&e) => return Err(stop(&e)),
            Err(e) => results.push(Err(::djg_l10n::t!("写入失败：{e}"; e: e))),
        }
    }
    Ok(results)
}

// ---- 批量导出 --------------------------------------------------------------------------------------

/// 建临时文件夹：`<parent>/.dajieguo-export-<随机>.partial`，里面放一个标记文件。
fn create_partial(parent: &Path) -> Result<PathBuf, String> {
    let shown = parent.display();
    match fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(::djg_l10n::t!("{path} 不是文件夹"; path: shown)),
        Err(e) => return Err(::djg_l10n::t!("打不开目标文件夹 {path}：{e}"; path: shown, e: e)),
    }
    let partial = parent.join(format!(".dajieguo-export-{}.partial", djg_core::new_id()));
    fs::create_dir(&partial).map_err(|e| ::djg_l10n::t!("没法在 {path} 里新建文件夹：{e}"; path: shown, e: e))?;
    // 确认建出来的真是我们要的那个目录：不是链接，也确实在目标文件夹里面
    let genuine = fs::symlink_metadata(&partial).is_ok_and(|m| m.is_dir() && !m.is_symlink())
        && matches!((partial.canonicalize(), parent.canonicalize()), (Ok(p), Ok(q)) if p.parent() == Some(q.as_path()));
    if !genuine {
        let _ = fs::remove_dir(&partial);
        return Err(::djg_l10n::t!("临时文件夹的位置不对，已放弃导出").to_owned());
    }
    if let Err(e) = fs::write(partial.join(MARKER), "dajieguo export in progress\n") {
        let _ = fs::remove_dir_all(&partial);
        return Err(::djg_l10n::t!("没法在 {path} 里写文件：{e}"; path: shown, e: e));
    }
    Ok(partial)
}

/// 只清自己建的临时文件夹：是真目录（不是链接）、就在预期的父目录下、里面有我们放的标记。
fn remove_partial(partial: &Path, parent: &Path) {
    let Ok(meta) = fs::symlink_metadata(partial) else { return };
    if !meta.is_dir() || meta.is_symlink() || partial.parent() != Some(parent) || !partial.join(MARKER).is_file() {
        log::warn!("没有清理导出的临时文件夹（不是自己建的）：{}", partial.display());
        return;
    }
    if let Err(e) = fs::remove_dir_all(partial) {
        log::warn!("清理导出的临时文件夹失败：{}：{e}", partial.display());
    }
}

fn final_folder(parent: &Path, at: DateTime<Utc>) -> PathBuf {
    let stamp = at.with_timezone(&Local).format("%Y%m%d-%H%M%S");
    let first = parent.join(format!("Dajieguo-export-{stamp}"));
    let mut path = first.clone();
    let mut n = 1;
    while fs::symlink_metadata(&path).is_ok() {
        n += 1;
        path = parent.join(format!("Dajieguo-export-{stamp}-{n}"));
    }
    path
}

/// 导出选中的会话。会一直阻塞到结束，调用者放在后台线程里；`cancel` 置位就在下一个会话开始前停下。
pub fn run(harness: &Harness, request: &Request, cancel: &AtomicBool, progress: impl FnMut(Progress)) -> Report {
    run_with(harness, request, cancel, progress, write_new)
}

fn run_with(
    harness: &Harness,
    request: &Request,
    cancel: &AtomicBool,
    mut progress: impl FnMut(Progress),
    write: WriteFn,
) -> Report {
    let started = Utc::now();
    let ctx = &request.context;
    let metas: HashMap<String, SessionMeta> = harness.list_sessions().into_iter().map(|m| (m.id.clone(), m)).collect();
    let mut items: Vec<Item> = request
        .sessions
        .iter()
        .map(|id| {
            let meta = metas.get(id);
            Item {
                id: id.clone(),
                title: meta.map_or_else(|| id.clone(), title_of),
                project: meta.map(|m| ctx.label(&m.workspace)).unwrap_or_default(),
                created_at: meta.map(|m| m.created_at),
                updated_at: meta.map(|m| m.updated_at),
                outcome: Outcome::NotRun,
            }
        })
        .collect();

    let partial = match create_partial(&request.parent) {
        Ok(partial) => partial,
        Err(reason) => return Report { folder: None, items, finish: Finish::Aborted(reason) },
    };

    let total = items.len();
    let mut used = HashSet::new();
    let mut stopped = None;
    for (ix, item) in items.iter_mut().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            stopped = Some(Finish::Cancelled);
            break;
        }
        progress(Progress { done: ix, total, title: item.title.clone() });
        let outcome = match metas.get(&item.id) {
            None => Ok(Outcome::Failed(::djg_l10n::t!("会话不存在或已被删除").to_owned())),
            Some(meta) => export_one(harness, meta, request, started, &partial, &mut used, write),
        };
        match outcome {
            Ok(outcome) => item.outcome = outcome,
            Err(Fatal(reason)) => {
                item.outcome = Outcome::Failed(reason.clone());
                stopped = Some(Finish::Aborted(reason));
                break;
            }
        }
    }
    if stopped.is_none() {
        progress(Progress { done: total, total, title: String::new() });
        let index = index_markdown(&items, request.include, started);
        if let Err(e) = write(&partial.join("index.md"), index.as_bytes()) {
            let reason = if disk_full(&e) { stop(&e).0 } else { ::djg_l10n::t!("写入索引失败：{e}"; e: e) };
            stopped = Some(Finish::Aborted(reason));
        } else if cancel.load(Ordering::Relaxed) {
            stopped = Some(Finish::Cancelled);
        }
    }
    if let Some(finish) = stopped {
        remove_partial(&partial, &request.parent);
        return Report { folder: None, items, finish };
    }

    // 全部写完，去掉标记，再改成最终名字
    let _ = fs::remove_file(partial.join(MARKER));
    let folder = final_folder(&request.parent, started);
    match fs::rename(&partial, &folder) {
        Ok(()) => Report { folder: Some(folder), items, finish: Finish::Done },
        Err(e) => {
            let reason =
                ::djg_l10n::t!("文件都写好了，但改名失败：{e}。结果留在 {path}"; e: e, path: partial.display());
            Report { folder: Some(partial), items, finish: Finish::Aborted(reason) }
        }
    }
}

fn export_one(
    harness: &Harness,
    meta: &SessionMeta,
    request: &Request,
    started: DateTime<Utc>,
    partial: &Path,
    used: &mut HashSet<String>,
    write: WriteFn,
) -> Result<Outcome, Fatal> {
    let stem = unique_stem(meta, used);
    let image_dir = format!("images/{stem}");
    let rendered = match render(harness, meta, request.include, &request.context, started) {
        Ok(rendered) => rendered,
        Err(reason) => return Ok(Outcome::Failed(::djg_l10n::t!("读取失败：{e}"; e: reason))),
    };
    if rendered.messages == 0 {
        return Ok(Outcome::Empty);
    }
    let (messages, tool_calls, through_seq, damaged) =
        (rendered.messages, rendered.tool_calls, rendered.through_seq, rendered.damaged);
    let written = write_images(&rendered.images, &harness.artifact_dir(&meta.id), partial, &image_dir, write)?;
    let images = written.iter().filter(|r| r.is_ok()).count();
    let images_skipped = written.len() - images;

    let markdown = rendered.assemble(|ix, image| match &written[ix] {
        Ok(path) => format!("![{}]({path})\n\n", image.label),
        Err(reason) => format!("{}\n\n", ::djg_l10n::t!("[图片未导出：{reason}]"; reason: reason.as_str())),
    });
    let file = format!("{stem}.md");
    let path = partial.join(&file);
    if let Err(e) = write(&path, markdown.as_bytes()) {
        let _ = fs::remove_file(&path);
        if disk_full(&e) {
            return Err(stop(&e));
        }
        return Ok(Outcome::Failed(::djg_l10n::t!("写入失败：{e}"; e: e)));
    }
    Ok(Outcome::Exported { file, messages, tool_calls, images, images_skipped, through_seq, damaged })
}

// ---- 索引 ------------------------------------------------------------------------------------------

/// 表格单元格里不能有 `|` 和换行。
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\n', '\r'], " ")
}

fn yes_no(on: bool) -> &'static str {
    if on { ::djg_l10n::t!("是") } else { ::djg_l10n::t!("否") }
}

fn index_markdown(items: &[Item], include: Include, at: DateTime<Utc>) -> String {
    let exported = items.iter().filter(|i| matches!(i.outcome, Outcome::Exported { .. })).count();
    let empty = items.iter().filter(|i| i.outcome == Outcome::Empty).count();
    let failed = items.iter().filter(|i| matches!(i.outcome, Outcome::Failed(_))).count();

    let mut out = format!("# {}\n\n", ::djg_l10n::t!("大结果会话导出"));
    out.push_str(&format!("- {}\n", ::djg_l10n::t!("导出时间：{time}"; time: local_time(at))));
    out.push_str(&format!(
        "- {}\n",
        ::djg_l10n::t!(
            "共 {total} 个会话：已导出 {exported}，没有对话内容 {empty}，失败 {failed}";
            total: items.len(), exported: exported, empty: empty, failed: failed
        )
    ));
    out.push_str(&format!(
        "- {}\n",
        ::djg_l10n::t!(
            "内容：对话正文；工具记录：{tools}；路径：{paths}；图片：{images}";
            tools: yes_no(include.tools), paths: yes_no(include.paths), images: yes_no(include.images)
        )
    ));
    out.push_str(&format!(
        "- {}\n\n",
        ::djg_l10n::t!(
            "这份导出供阅读，不能代替完整备份：不含恢复点、设置、密钥，也不含模型服务要求原样回传的私有数据。正文可能包含私人信息，分享之前请先检查。"
        )
    ));

    if exported > 0 {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n| --- | --- | --- | --- | --- | --- |\n",
            ::djg_l10n::t!("会话"),
            ::djg_l10n::t!("项目"),
            ::djg_l10n::t!("创建时间"),
            ::djg_l10n::t!("最后更新"),
            ::djg_l10n::t!("消息"),
            ::djg_l10n::t!("说明"),
        ));
    }
    for item in items {
        let Outcome::Exported { file, messages, images_skipped, damaged, .. } = &item.outcome else { continue };
        let mut notes = Vec::new();
        if *damaged {
            notes.push(::djg_l10n::t!("记录有异常，可能不完整").to_owned());
        }
        if *images_skipped > 0 {
            notes.push(::djg_l10n::t!("{n} 张图片没有导出"; n: images_skipped));
        }
        out.push_str(&format!(
            "| [{}]({}) | {} | {} | {} | {} | {} |\n",
            cell(&item.title).replace(['[', ']'], " "),
            file,
            cell(&item.project),
            item.created_at.map(local_time).unwrap_or_default(),
            item.updated_at.map(local_time).unwrap_or_default(),
            messages,
            cell(&notes.join(::djg_l10n::t!("；"))),
        ));
    }

    if empty + failed > 0 {
        out.push_str(&format!("\n## {}\n\n", ::djg_l10n::t!("没有导出的会话")));
        for item in items {
            let reason = match &item.outcome {
                Outcome::Empty => ::djg_l10n::t!("没有对话内容").to_owned(),
                Outcome::Failed(reason) => ::djg_l10n::t!("失败：{reason}"; reason: reason.as_str()),
                _ => continue,
            };
            let tail: String = {
                let n = item.id.chars().count().saturating_sub(ID_SUFFIX);
                item.id.chars().skip(n).collect()
            };
            let line =
                ::djg_l10n::t!("{title}（{id}）：{reason}"; title: cell(&item.title), id: tail, reason: cell(&reason));
            out.push_str(&format!("- {line}\n"));
        }
    }
    out
}

// ---- 单段回答导出与交付物打包 ----------------------------------------------------------------------

/// 回答导出格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextExportFormat {
    Docx,
    Markdown,
}

/// ZIP 内解压后的总字节上限（200 MiB）。
const ZIP_MAX_BYTES: u64 = 200 * 1024 * 1024;

/// 取首个非空、非分隔标记行，去掉开头的 `#`/`>` 后只留字母数字（含中文）、`-`、`_`，其余折成 `-`，最多 24 字。
fn answer_stem(markdown: &str) -> String {
    for line in markdown.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("<!--")
            || trimmed.chars().all(|c| matches!(c, '-' | '*' | '_' | '='))
        {
            continue;
        }
        let title = trimmed.trim_start_matches('#').trim_start_matches('>').trim();
        let mut out = String::new();
        for c in title.chars() {
            if out.chars().count() >= 24 {
                break;
            }
            if c.is_alphanumeric() || matches!(c, '-' | '_') {
                out.push(c);
            } else if !out.is_empty() && !out.ends_with('-') {
                out.push('-');
            }
        }
        let stem = out.trim_matches('-');
        if !stem.is_empty() {
            return stem.to_owned();
        }
    }
    ::djg_l10n::t!("回答").to_owned()
}

/// 把 Markdown 回答导出为 Word（.docx）或 Markdown（.md），原子写入且绝不覆盖已有文件。
pub fn export_markdown_text(markdown: &str, target_dir: &Path, format: TextExportFormat) -> Result<PathBuf, String> {
    if markdown.trim().is_empty() {
        return Err(::djg_l10n::t!("没有可导出的回答内容").to_owned());
    }
    let (bytes, ext) = match format {
        TextExportFormat::Docx => {
            let mut writer = std::io::Cursor::new(Vec::new());
            office_oxide::create::create_from_markdown_to_writer(
                markdown,
                office_oxide::format::DocumentFormat::Docx,
                &mut writer,
            )
            .map_err(|e| ::djg_l10n::t!("生成 Word 文档失败：{e}"; e: e))?;
            let bytes = writer.into_inner();
            if bytes.is_empty() {
                return Err(::djg_l10n::t!("生成 Word 文档失败：内容为空").to_owned());
            }
            (bytes, "docx")
        }
        TextExportFormat::Markdown => (markdown.as_bytes().to_vec(), "md"),
    };
    fs::create_dir_all(target_dir)
        .map_err(|e| ::djg_l10n::t!("无法创建保存目录 {path}：{e}"; path: target_dir.display(), e: e))?;

    let base = format!("{}-{}", answer_stem(markdown), Local::now().format("%Y%m%d-%H%M%S"));
    for attempt in 0..=100 {
        let name = match attempt {
            0 => format!("{base}.{ext}"),
            1..=99 => format!("{base}-{suffix}.{ext}", suffix = attempt + 1),
            _ => format!("{base}-{}.{ext}", djg_core::new_id()),
        };
        let path = target_dir.join(name);
        match djg_core::tool::save_file(&path, None, &bytes) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(::djg_l10n::t!("保存导出文件失败：{e}"; e: e)),
        }
    }
    Err(::djg_l10n::t!("保存导出文件失败：同名文件过多").to_owned())
}

/// 清洗包内相对路径：统一 `/`，去掉盘符、前导 `/` 与 `..` 分量，只留普通文件/目录名分量。
pub fn safe_archive_path(raw: &str, fallback_index: usize) -> String {
    let normalized = raw.replace('\\', "/");
    let mut parts = Vec::new();
    for part in normalized.split('/') {
        let part = part.trim();
        if part.is_empty() || part == "." || part == ".." {
            continue;
        }
        // 去掉盘符（C:）或盘符开头的写法（C:foo）
        let body = if part.len() >= 2 && part.as_bytes()[0].is_ascii_alphabetic() && part.as_bytes()[1] == b':' {
            &part[2..]
        } else {
            part
        };
        let cleaned: String = body.chars().filter(|c| !c.is_control() && *c != ':' && *c != '/').collect();
        let cleaned = cleaned.trim();
        if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
            continue;
        }
        parts.push(cleaned.to_owned());
    }
    if parts.is_empty() { ::djg_l10n::t!("文件-{index}"; index: fallback_index) } else { parts.join("/") }
}

/// 包内重名时在扩展名前加 `-2`、`-3`（保留目录前缀），确保不重复。
fn unique_archive_name(raw: &str, used: &mut HashSet<String>) -> String {
    let key = |s: &str| s.to_lowercase();
    if used.insert(key(raw)) {
        return raw.to_owned();
    }
    let (dir, file) = match raw.rfind('/') {
        Some(i) => (&raw[..i + 1], &raw[i + 1..]),
        None => ("", raw),
    };
    let (stem, ext) = match file.rfind('.').filter(|i| *i > 0) {
        Some(i) => (&file[..i], &file[i..]),
        None => (file, ""),
    };
    for n in 2u32.. {
        let candidate = format!("{dir}{stem}-{n}{ext}");
        if used.insert(key(&candidate)) {
            return candidate;
        }
    }
    unreachable!()
}

struct PartFileGuard(Option<PathBuf>);

impl Drop for PartFileGuard {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn unique_zip_target(target_dir: &Path) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let prefix = ::djg_l10n::t!("大结果交付物");
    for n in 1u32.. {
        let name = if n == 1 { format!("{prefix}-{stamp}.zip") } else { format!("{prefix}-{stamp}-{n}.zip") };
        let candidate = target_dir.join(name);
        if fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    unreachable!()
}

/// 把若干交付物流式打包成 ZIP（Deflate 压缩），并附一份 UTF-8 `清单.md`；绝不留下半截 `.part` 文件。
pub fn zip_deliverables(files: &[(PathBuf, String)], target_dir: &Path) -> Result<PathBuf, String> {
    use std::io::Read as _;

    struct Entry {
        src: PathBuf,
        archive_name: String,
        size: u64,
        present: bool,
    }

    let manifest_entry = ::djg_l10n::t!("清单.md").to_string();
    let mut used = HashSet::new();
    used.insert(manifest_entry.to_lowercase());
    let mut entries = Vec::with_capacity(files.len());
    let mut total_bytes = 0u64;
    let mut present_count = 0usize;
    for (ix, (src, display)) in files.iter().enumerate() {
        let archive_name = unique_archive_name(&safe_archive_path(display, ix + 1), &mut used);
        match fs::metadata(src).ok().filter(|m| m.is_file()) {
            Some(meta) => {
                total_bytes = total_bytes
                    .checked_add(meta.len())
                    .ok_or_else(|| ::djg_l10n::t!("文件总大小超出上限，无法打包").to_owned())?;
                if total_bytes > ZIP_MAX_BYTES {
                    return Err(::djg_l10n::t!("文件总大小超过 200 MiB，无法打包").to_owned());
                }
                present_count += 1;
                entries.push(Entry { src: src.clone(), archive_name, size: meta.len(), present: true });
            }
            None => entries.push(Entry { src: src.clone(), archive_name, size: 0, present: false }),
        }
    }
    if present_count == 0 {
        return Err(::djg_l10n::t!("没有可打包的文件").to_owned());
    }

    fs::create_dir_all(target_dir)
        .map_err(|e| ::djg_l10n::t!("无法创建保存目录 {path}：{e}"; path: target_dir.display(), e: e))?;
    let part_path = target_dir.join(format!(".dajieguo-zip-{}.zip.part", djg_core::new_id()));
    let mut part_guard = PartFileGuard(Some(part_path.clone()));
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .map_err(|e| ::djg_l10n::t!("无法创建临时压缩文件：{e}"; e: e))?;

    let mut zip = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut copied_total = 0u64;
    for entry in &entries {
        if !entry.present {
            continue;
        }
        zip.start_file(&entry.archive_name, opts).map_err(|e| ::djg_l10n::t!("写入压缩包失败：{e}"; e: e))?;
        let input = fs::File::open(&entry.src)
            .map_err(|e| ::djg_l10n::t!("读取文件失败 {path}：{e}"; path: entry.src.display(), e: e))?;
        let remaining = ZIP_MAX_BYTES.saturating_sub(copied_total).saturating_add(1);
        let mut limited = input.take(remaining);
        let copied = io::copy(&mut limited, &mut zip)
            .map_err(|e| ::djg_l10n::t!("压缩写入失败 {path}：{e}"; path: entry.src.display(), e: e))?;
        copied_total = copied_total.saturating_add(copied);
        if copied_total > ZIP_MAX_BYTES {
            return Err(::djg_l10n::t!("文件总大小超过 200 MiB，无法打包").to_owned());
        }
    }

    let mut manifest = format!("# {}\n\n", ::djg_l10n::t!("交付物清单"));
    manifest.push_str(&format!(
        "- {}\n",
        ::djg_l10n::t!("导出时间：{time}"; time: Local::now().format("%Y-%m-%d %H:%M:%S"))
    ));
    manifest.push_str(&format!(
        "- {}\n\n",
        ::djg_l10n::t!(
            "共 {} 个文件：已打包 {} 个，未找到已跳过 {} 个",
            files.len(),
            present_count,
            files.len() - present_count
        )
    ));
    manifest.push_str(&format!(
        "| {} | {} | {} | {} |\n| --- | --- | --- | --- |\n",
        ::djg_l10n::t!("包内文件名"),
        ::djg_l10n::t!("原始路径"),
        ::djg_l10n::t!("大小（字节）"),
        ::djg_l10n::t!("状态"),
    ));
    for entry in &entries {
        let status = if entry.present { ::djg_l10n::t!("已打包") } else { ::djg_l10n::t!("未找到已跳过") };
        let size = if entry.present { entry.size.to_string() } else { "-".to_owned() };
        let name = if entry.present { entry.archive_name.as_str() } else { "-" };
        manifest.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            cell(name),
            cell(&entry.src.to_string_lossy()),
            size,
            status
        ));
    }
    zip.start_file(&manifest_entry, opts).map_err(|e| ::djg_l10n::t!("写入压缩包清单失败：{e}"; e: e))?;
    zip.write_all(manifest.as_bytes()).map_err(|e| ::djg_l10n::t!("写入压缩包清单失败：{e}"; e: e))?;
    let file = zip.finish().map_err(|e| ::djg_l10n::t!("完成压缩包失败：{e}"; e: e))?;
    file.sync_all().map_err(|e| ::djg_l10n::t!("保存压缩包失败：{e}"; e: e))?;
    drop(file);

    let final_path = unique_zip_target(target_dir);
    fs::rename(&part_path, &final_path).map_err(|e| ::djg_l10n::t!("重命名压缩包失败：{e}"; e: e))?;
    part_guard.0 = None;
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use djg_core::event::FinishReason;
    use djg_core::tool::{ToolImage, ToolKind};
    use serde_json::json;

    use super::*;
    use crate::store_jsonl::JsonlStore;

    struct Rig {
        dir: PathBuf,
        harness: Harness,
    }

    impl Rig {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(djg_core::new_id());
            fs::create_dir_all(dir.join("out")).unwrap();
            let harness = Self::open(&dir);
            Self { dir, harness }
        }

        fn open(dir: &Path) -> Harness {
            let store = JsonlStore::new(dir.join("sessions")).unwrap();
            Harness::builder(tokio::runtime::Handle::current()).store(Arc::new(store)).build()
        }

        /// 另开一个读同一个目录的引擎：会话都还没加载进内存，导出走存储的逐条读取。
        fn reopen(&self) -> Harness {
            Self::open(&self.dir)
        }

        fn project(&self, name: &str) -> PathBuf {
            let dir = self.dir.join(name);
            fs::create_dir_all(&dir).unwrap();
            dir
        }

        fn out(&self) -> PathBuf {
            self.dir.join("out")
        }

        fn session(&self, project: &str, title: &str) -> Arc<djg_core::Session> {
            let session = self.harness.new_session(self.project(project)).unwrap();
            if !title.is_empty() {
                self.harness.rename_session(&session.id, title).unwrap();
            }
            session
        }

        /// 一个有若干轮「用户说、Agent 回」的会话。
        fn chat(&self, project: &str, title: &str, turns: &[(&str, &str)]) -> String {
            let session = self.session(project, title);
            for (user, agent) in turns {
                say(&session, user);
                reply(&session, agent);
            }
            session.id.clone()
        }

        fn request(&self, sessions: Vec<String>, include: Include) -> Request {
            Request {
                sessions,
                include,
                parent: self.out(),
                context: Context { labels: HashMap::new(), home: Some(self.dir.join("home")) },
            }
        }
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn say(session: &djg_core::Session, text: &str) {
        session.append(EventKind::UserMessage {
            parts: vec![Part::text(text)],
            injected: false,
            queued_id: None,
            model: None,
        });
    }

    fn reply(session: &djg_core::Session, text: &str) {
        session.append(EventKind::AssistantMessage {
            text: text.into(),
            reasoning: None,
            tool_calls: vec![],
            usage: None,
            finish: FinishReason::Stop,
            model: None,
            provider_data: None,
            timing: None,
        });
    }

    fn call(session: &djg_core::Session, name: &str, arguments: serde_json::Value) {
        session.append(EventKind::ToolCall {
            call_id: "c1".into(),
            name: name.into(),
            arguments,
            tool_kind: ToolKind::Read,
            summary: String::new(),
        });
    }

    fn result(session: &djg_core::Session, name: &str, content: &str, images: Vec<ToolImage>) {
        session.append(EventKind::ToolResult {
            call_id: "c1".into(),
            name: name.into(),
            content: content.into(),
            is_error: false,
            status: None,
            display: None,
            duration_ms: 3,
            images,
        });
    }

    fn go(rig: &Rig, ids: Vec<String>, include: Include) -> Report {
        run(&rig.harness, &rig.request(ids, include), &AtomicBool::new(false), |_| {})
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    fn read(folder: &Path, file: &str) -> String {
        fs::read_to_string(folder.join(file)).unwrap()
    }

    fn exported_file(report: &Report, id: &str) -> String {
        match &report.items.iter().find(|i| i.id == id).unwrap().outcome {
            Outcome::Exported { file, .. } => file.clone(),
            other => panic!("session {id} was not exported: {other:?}"),
        }
    }

    #[tokio::test]
    async fn 默认只导出用户消息和回复的正文() {
        let rig = Rig::new();
        let ws = rig.project("web");
        let ws_text = ws.display().to_string();
        let session = rig.session("web", "修一个登录的问题");
        say(&session, &format!("请看看 {ws_text}/src/main.rs 里的登录"));
        session.append(EventKind::AssistantMessage {
            text: "我先读一下文件。".into(),
            reasoning: Some("PRIVATE-REASONING".into()),
            tool_calls: vec![],
            usage: None,
            finish: FinishReason::ToolCalls,
            model: None,
            provider_data: Some(json!({"signature": "PRIVATE-PROTOCOL-DATA"})),
            timing: None,
        });
        call(&session, "read", json!({"path": format!("{ws_text}/src/main.rs"), "note": "SECRET-TOOL-ARGS"}));
        result(&session, "read", "SECRET-TOOL-OUTPUT", vec![]);
        session.append(EventKind::ApprovalResolved {
            call_id: "c1".into(),
            summary: "SECRET-APPROVAL-SUMMARY".into(),
            outcome: ApprovalOutcome::AllowedOnce,
            feedback: None,
        });
        reply(&session, "问题出在第 12 行，已经修好。");

        let report = go(&rig, vec![session.id.clone()], Include::default());
        assert_eq!(report.finish, Finish::Done);
        let folder = report.folder.clone().unwrap();
        let text = read(&folder, &exported_file(&report, &session.id));

        assert!(text.starts_with("# 修一个登录的问题\n"), "{text}");
        assert!(text.contains("## Agent"));
        assert!(text.contains("请看看 <project>/src/main.rs 里的登录"), "paths in the body are scrubbed:\n{text}");
        assert!(text.contains("问题出在第 12 行，已经修好。"));
        for hidden in [
            "PRIVATE-REASONING",
            "PRIVATE-PROTOCOL-DATA",
            "SECRET-TOOL-ARGS",
            "SECRET-TOOL-OUTPUT",
            "SECRET-APPROVAL-SUMMARY",
        ] {
            assert!(!text.contains(hidden), "{hidden} must not be exported by default:\n{text}");
        }
        assert!(!text.contains(&ws_text), "the project path stays out by default:\n{text}");
        assert!(text.contains(&::djg_l10n::t!("工具记录：未包含（共 {n} 次调用）"; n: 1)));
        assert_eq!(text.matches("## Agent").count(), 1, "consecutive Agent messages share one heading");
        assert!(!folder.join("images").exists());
        assert_eq!(files(&folder).len(), 2, "one session file and the index");
    }

    #[tokio::test]
    async fn 工具记录路径和图片逐类选择() {
        let rig = Rig::new();
        let ws = rig.project("web");
        let ws_text = ws.display().to_string();
        // 工具参数导出成 JSON 文本：Windows 路径里的反斜杠在里面是 `\\`
        let ws_json = ws_text.replace('\\', "\\\\");
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        let shot = vec![0x89, b'P', b'N', b'G', 9, 9];

        let session = rig.session("web", "看图");
        session.append(EventKind::UserMessage {
            parts: vec![
                Part::text("这张图是什么"),
                Part::Image {
                    media_type: "image/png".into(),
                    data: base64::engine::general_purpose::STANDARD.encode(&png),
                    name: Some("a.png".into()),
                },
            ],
            injected: false,
            queued_id: None,
            model: None,
        });
        fs::create_dir_all(rig.harness.artifact_dir(&session.id)).unwrap();
        fs::write(rig.harness.artifact_dir(&session.id).join("shot.png"), &shot).unwrap();
        call(&session, "read", json!({"path": format!("{ws_text}/src/lib.rs")}));
        result(
            &session,
            "read",
            "代码里有 ```rust\nfn main() {}\n``` 这样的块",
            vec![ToolImage { file: "shot.png".into(), media_type: "image/png".into(), width: 1, height: 1 }],
        );
        reply(&session, "看完了。");
        let id = session.id.clone();

        // 只带工具记录：参数和结果全文在，路径仍被抹掉，图片只留说明
        let report = go(&rig, vec![id.clone()], Include { tools: true, ..Include::default() });
        let folder = report.folder.clone().unwrap();
        let text = read(&folder, &exported_file(&report, &id));
        assert!(text.contains(&format!("### {}", ::djg_l10n::t!("工具调用：{name}"; name: "read"))), "{text}");
        assert!(text.contains("<project>/src/lib.rs"), "{text}");
        assert!(!text.contains(&ws_text) && !text.contains(&ws_json), "{text}");
        assert!(text.contains("````text\n代码里有 ```rust"), "a longer fence wraps content that has fences:\n{text}");
        assert!(text.contains(&::djg_l10n::t!("[图片未导出：{name}]"; name: "a.png")));
        assert!(text.contains(&::djg_l10n::t!("[图片未导出：{name}]"; name: "shot.png")));
        assert!(!folder.join("images").exists());

        // 全都带上：路径原样，两张图片按出现顺序编号写成文件，文件内容一字不差
        let all = Include { tools: true, paths: true, images: true };
        let report = go(&rig, vec![id.clone()], all);
        let folder = report.folder.clone().unwrap();
        let file = exported_file(&report, &id);
        let text = read(&folder, &file);
        assert!(text.contains(&format!("{ws_json}/src/lib.rs")), "{text}");
        assert!(text.contains(&::djg_l10n::t!("路径：{path}"; path: ws_text.as_str())));
        let stem = file.trim_end_matches(".md");
        assert!(text.contains(&format!("![a.png](images/{stem}/001.png)")), "{text}");
        assert!(text.contains(&format!("![shot.png](images/{stem}/002.png)")), "{text}");
        assert_eq!(fs::read(folder.join(format!("images/{stem}/001.png"))).unwrap(), png);
        assert_eq!(fs::read(folder.join(format!("images/{stem}/002.png"))).unwrap(), shot);

        // 不带工具记录时，只导出用户附上的那一张
        let report = go(&rig, vec![id.clone()], Include { images: true, ..Include::default() });
        let folder = report.folder.clone().unwrap();
        let stem = exported_file(&report, &id).trim_end_matches(".md").to_owned();
        assert_eq!(files(&folder.join(format!("images/{stem}"))), ["001.png"]);
    }

    #[test]
    fn 路径只按整段替换() {
        let scrub = Scrub::new(Path::new("/Users/me/app"), Some(Path::new("/Users/me")));
        assert_eq!(
            scrub.apply("读 /Users/me/app/src/a.rs 和 /Users/me/notes.txt"),
            "读 <project>/src/a.rs 和 ~/notes.txt"
        );
        assert_eq!(
            scrub.apply("/Users/me/app2/x /Users/me/app.bak/x /Users/me/app-old"),
            "~/app2/x ~/app.bak/x ~/app-old"
        );
        assert_eq!(scrub.apply("目录是 /Users/me/app。"), "目录是 <project>。");
        assert_eq!(scrub.apply("file:///Users/me/app/x"), "file://<project>/x");
        assert_eq!(scrub.apply("/mnt/Users/me/app/x"), "/mnt/Users/me/app/x");
        assert_eq!(scrub.apply("没有路径"), "没有路径");

        let windows = Scrub::new(Path::new(r"C:\Users\me\app"), None);
        assert_eq!(
            windows.apply(r"C:\Users\me\app\src\a.rs 与 C:/Users/me/app/b.rs"),
            r"<project>\src\a.rs 与 <project>/b.rs"
        );
        // 工具参数导出成 JSON 文本，反斜杠在里面写成 `\\`
        assert_eq!(
            windows.apply(r#"{"path": "C:\\Users\\me\\app\\src\\a.rs"}"#),
            r#"{"path": "<project>\\src\\a.rs"}"#
        );
        // 根目录这样太短的路径不替换，免得把所有斜杠都换掉
        assert_eq!(Scrub::new(Path::new("/"), None).apply("/etc/hosts"), "/etc/hosts");
    }

    #[test]
    fn 围栏比内容里最长的反引号还长() {
        assert_eq!(fenced("text", "abc"), "```text\nabc\n```");
        assert_eq!(fenced("text", "a ``` b"), "````text\na ``` b\n````");
        assert_eq!(fenced("json", "``````x\n"), "```````json\n``````x\n```````");
    }

    #[tokio::test]
    async fn 文件名安全且不重名() {
        let rig = Rig::new();
        let long = "很长的标题".repeat(60);
        let titles = [
            "a/b:c*?\"<>|d",
            "../../etc/passwd",
            "CON",
            "同一个标题",
            "同一个标题",
            "日本語のタイトル 🎉 emoji",
            "Привет, мир",
            "   ",
            long.as_str(),
        ];
        let ids: Vec<String> = titles.iter().map(|t| rig.chat("web", t, &[("问", "答")])).collect();
        let report = go(&rig, ids.clone(), Include::default());
        assert_eq!(report.finish, Finish::Done);
        let folder = report.folder.clone().unwrap();

        let names: Vec<String> = ids.iter().map(|id| exported_file(&report, id)).collect();
        let unique: HashSet<_> = names.iter().map(|n| n.to_lowercase()).collect();
        assert_eq!(unique.len(), names.len(), "every file name is different: {names:?}");
        for (id, name) in ids.iter().zip(&names) {
            assert!(name.ends_with(".md") && folder.join(name).is_file(), "{name}");
            assert!(!name.chars().any(|c| "/\\:*?\"<>|".contains(c)), "{name}");
            assert!(!name.starts_with('.'), "{name}");
            assert!(name.len() < 200, "{name}");
            let suffix: String = id.chars().skip(id.len() - ID_SUFFIX).collect();
            assert!(name.contains(&suffix), "the id suffix is part of the name: {name}");
        }
        // 所有文件都直接在导出文件夹里：标题里的斜杠没有建出子目录，也没有写到文件夹外面
        assert_eq!(files(&folder).len(), titles.len() + 1);
        assert_eq!(files(&rig.out()), [folder.file_name().unwrap().to_string_lossy().into_owned()]);
        // 空标题用默认的名字
        assert!(read(&folder, &names[7]).starts_with(&format!("# {}\n", djg_core::session::default_title())));
    }

    #[tokio::test]
    async fn 同名时加序号() {
        let rig = Rig::new();
        let meta = rig.session("web", "重复").meta();
        let mut used = HashSet::new();
        let first = unique_stem(&meta, &mut used);
        let second = unique_stem(&meta, &mut used);
        let third = unique_stem(&meta, &mut used);
        assert_eq!([second.strip_prefix(&first), third.strip_prefix(&first)], [Some("-2"), Some("-3")]);
    }

    #[tokio::test]
    async fn 索引逐个列出导出的没内容的和失败的() {
        let rig = Rig::new();
        let good = rig.chat("web", "好的会话", &[("你好", "你好，有什么可以帮你")]);
        let empty = rig.session("web", "空的会话").id.clone();
        let report =
            go(&rig, vec![good.clone(), empty.clone(), "ghost0000000000000000000000000000".into()], Include::default());
        assert_eq!(report.finish, Finish::Done);
        assert_eq!(report.items.len(), 3);
        assert!(matches!(report.items[0].outcome, Outcome::Exported { messages: 2, .. }));
        assert_eq!(report.items[1].outcome, Outcome::Empty);
        assert!(
            matches!(&report.items[2].outcome, Outcome::Failed(reason) if reason == ::djg_l10n::t!("会话不存在或已被删除"))
        );

        let folder = report.folder.clone().unwrap();
        let index = read(&folder, "index.md");
        let file = exported_file(&report, &good);
        assert!(index.contains(&format!("[好的会话]({file})")), "{index}");
        assert!(index.contains(&::djg_l10n::t!(
            "共 {total} 个会话：已导出 {exported}，没有对话内容 {empty}，失败 {failed}";
            total: 3, exported: 1, empty: 1, failed: 1
        )));
        assert!(index.contains(&format!("## {}", ::djg_l10n::t!("没有导出的会话"))));
        assert!(index.contains(&::djg_l10n::t!(
            "{title}（{id}）：{reason}";
            title: "空的会话",
            id: &empty[empty.len() - ID_SUFFIX..],
            reason: ::djg_l10n::t!("没有对话内容")
        )));
        assert!(index.contains(&::djg_l10n::t!("失败：{reason}"; reason: ::djg_l10n::t!("会话不存在或已被删除"))));
        assert!(index.contains(::djg_l10n::t!(
            "这份导出供阅读，不能代替完整备份：不含恢复点、设置、密钥，也不含模型服务要求原样回传的私有数据。正文可能包含私人信息，分享之前请先检查。"
        )));
        // 空会话没有文件
        assert_eq!(files(&folder).len(), 2);
    }

    #[tokio::test]
    async fn 取消后临时文件夹整个清掉别的文件不动() {
        let rig = Rig::new();
        fs::write(rig.out().join("keep.txt"), "mine").unwrap();
        fs::create_dir(rig.out().join("old-export")).unwrap();
        let ids: Vec<String> = (0..4).map(|n| rig.chat("web", &format!("会话{n}"), &[("问", "答")])).collect();
        let before = files(&rig.out());

        let cancel = AtomicBool::new(false);
        let mut seen = Vec::new();
        let report = run(&rig.harness, &rig.request(ids, Include::default()), &cancel, |p| {
            seen.push((p.done, p.total));
            if p.done == 1 {
                cancel.store(true, Ordering::Relaxed);
            }
        });

        assert_eq!(report.finish, Finish::Cancelled);
        assert!(report.folder.is_none());
        let outcomes: Vec<bool> = report.items.iter().map(|i| matches!(i.outcome, Outcome::Exported { .. })).collect();
        assert_eq!(outcomes, [true, true, false, false]);
        assert!(report.items[2..].iter().all(|i| i.outcome == Outcome::NotRun));
        assert_eq!(seen, [(0, 4), (1, 4)]);
        assert_eq!(files(&rig.out()), before, "only the temporary folder is cleaned, nothing else is touched");
        assert_eq!(fs::read_to_string(rig.out().join("keep.txt")).unwrap(), "mine");
    }

    #[tokio::test]
    async fn 取消得早什么都没建时也干净() {
        let rig = Rig::new();
        let id = rig.chat("web", "会话", &[("问", "答")]);
        let report = run(&rig.harness, &rig.request(vec![id], Include::default()), &AtomicBool::new(true), |_| {});
        assert_eq!(report.finish, Finish::Cancelled);
        assert_eq!(report.items[0].outcome, Outcome::NotRun);
        assert!(files(&rig.out()).is_empty());
    }

    static WRITES: AtomicUsize = AtomicUsize::new(0);

    /// 写到第三个文件时磁盘满了。
    fn full_at_the_third(path: &Path, bytes: &[u8]) -> io::Result<()> {
        if WRITES.fetch_add(1, Ordering::SeqCst) == 2 {
            return Err(io::Error::from(io::ErrorKind::StorageFull));
        }
        write_new(path, bytes)
    }

    #[tokio::test]
    async fn 磁盘写满时停下来清掉临时文件夹并列清已做的和没做的() {
        let rig = Rig::new();
        let ids: Vec<String> = (0..4).map(|n| rig.chat("web", &format!("会话{n}"), &[("问", "答")])).collect();
        WRITES.store(0, Ordering::SeqCst);

        let report = run_with(
            &rig.harness,
            &rig.request(ids, Include::default()),
            &AtomicBool::new(false),
            |_| {},
            full_at_the_third,
        );

        let expected = ::djg_l10n::t!("磁盘空间不足，写不下了：{e}"; e: io::Error::from(io::ErrorKind::StorageFull));
        assert_eq!(report.finish, Finish::Aborted(expected));
        assert!(report.folder.is_none());
        assert!(matches!(report.items[0].outcome, Outcome::Exported { .. }));
        assert!(matches!(report.items[1].outcome, Outcome::Exported { .. }));
        assert!(matches!(report.items[2].outcome, Outcome::Failed(_)));
        assert_eq!(report.items[3].outcome, Outcome::NotRun);
        assert!(files(&rig.out()).is_empty(), "the temporary folder is gone");
    }

    #[test]
    fn 写文件只建新的不覆盖也不跟随链接() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.md");
        fs::write(&file, "mine").unwrap();
        let error = write_new(&file, b"new").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&file).unwrap(), "mine");

        #[cfg(unix)]
        {
            let outside = dir.join("outside.txt");
            fs::write(&outside, "outside").unwrap();
            let link = dir.join("link.md");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(write_new(&link, b"new").is_err());
            assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
            // 指向不存在的地方的链接也不能借着写出去
            let dangling = dir.join("dangling.md");
            std::os::unix::fs::symlink(dir.join("nowhere.txt"), &dangling).unwrap();
            assert!(write_new(&dangling, b"new").is_err());
            assert!(!dir.join("nowhere.txt").exists());
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn 最终文件夹重名时加序号() {
        let dir = std::env::temp_dir().join(djg_core::new_id());
        fs::create_dir_all(&dir).unwrap();
        let at = Utc::now();
        let first = final_folder(&dir, at);
        fs::create_dir(&first).unwrap();
        let second = final_folder(&dir, at);
        assert_ne!(first, second);
        assert!(second.to_string_lossy().ends_with("-2"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn 目标不是文件夹或不存在时整体放弃() {
        let rig = Rig::new();
        let id = rig.chat("web", "会话", &[("问", "答")]);
        let file = rig.dir.join("plain.txt");
        fs::write(&file, "x").unwrap();
        for parent in [file.clone(), rig.dir.join("nowhere")] {
            let mut request = rig.request(vec![id.clone()], Include::default());
            request.parent = parent;
            let report = run(&rig.harness, &request, &AtomicBool::new(false), |_| {});
            assert!(matches!(report.finish, Finish::Aborted(_)), "{:?}", report.finish);
            assert_eq!(report.items[0].outcome, Outcome::NotRun);
        }
        assert_eq!(fs::read_to_string(&file).unwrap(), "x");
    }

    #[tokio::test]
    async fn 损坏的会话尽量导出读不了的单独列为失败() {
        let rig = Rig::new();
        let torn = rig.chat("web", "记录有坏行", &[("第一句", "第一个回答")]);
        let unreadable = rig.chat("web", "读不了", &[("问", "答")]);
        let fine = rig.chat("web", "完好", &[("问", "答")]);
        let sessions = rig.dir.join("sessions");
        {
            // 最后多出一行写了一半的记录
            let mut log = fs::OpenOptions::new().append(true).open(sessions.join(format!("{torn}.jsonl"))).unwrap();
            log.write_all(b"{\"seq\": 99, \"ts\": \"oops").unwrap();
            // 日志文件的位置被一个文件夹占了，读不出来
            let path = sessions.join(format!("{unreadable}.jsonl"));
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
        }

        // 另开一个引擎，会话都没加载，走存储的读取
        let harness = rig.reopen();
        let request = rig.request(vec![torn.clone(), unreadable.clone(), fine.clone()], Include::default());
        let report = run(&harness, &request, &AtomicBool::new(false), |_| {});

        assert_eq!(report.finish, Finish::Done);
        assert!(
            matches!(report.items[0].outcome, Outcome::Exported { damaged: true, messages: 2, .. }),
            "{:?}",
            report.items[0]
        );
        assert!(
            matches!(&report.items[1].outcome, Outcome::Failed(reason) if !reason.is_empty()),
            "{:?}",
            report.items[1]
        );
        assert!(matches!(report.items[2].outcome, Outcome::Exported { damaged: false, .. }));
        let folder = report.folder.clone().unwrap();
        let text = read(&folder, &exported_file(&report, &torn));
        assert!(text.contains("第一个回答"));
        assert!(text.contains(::djg_l10n::t!("记录文件有异常，下面是能读出来的部分，可能不完整。")));
        let index = read(&folder, "index.md");
        assert!(index.contains(::djg_l10n::t!("记录有异常，可能不完整")));
        let unreadable_reason = match &report.items[1].outcome {
            Outcome::Failed(reason) => ::djg_l10n::t!("失败：{reason}"; reason: reason.as_str()),
            other => panic!("expected Failed outcome, got {other:?}"),
        };
        assert!(index.contains(&::djg_l10n::t!(
            "{title}（{id}）：{reason}";
            title: "读不了",
            id: &unreadable[unreadable.len() - ID_SUFFIX..],
            reason: cell(&unreadable_reason)
        )));
    }

    fn snapshot(dir: &Path) -> Vec<(String, Vec<u8>)> {
        let mut all = Vec::new();
        for name in files(dir) {
            let path = dir.join(&name);
            all.push((name, if path.is_file() { fs::read(&path).unwrap() } else { Vec::new() }));
        }
        all
    }

    #[tokio::test]
    async fn 导出不改动源会话() {
        let rig = Rig::new();
        let ids: Vec<String> = (0..3).map(|n| rig.chat("web", &format!("会话{n}"), &[("问", "答")])).collect();
        let harness = rig.reopen();
        let sessions = rig.dir.join("sessions");
        let before = snapshot(&sessions);

        let request = rig.request(ids, Include { tools: true, paths: true, images: true });
        let report = run(&harness, &request, &AtomicBool::new(false), |_| {});
        assert_eq!(report.exported(), 3);

        assert_eq!(snapshot(&sessions), before, "no session file is created, changed or locked by an export");
    }

    #[tokio::test]
    async fn 开始导出之后追加的事件不进文件() {
        let rig = Rig::new();
        let session = rig.session("web", "会话");
        say(&session, "第一句");
        reply(&session, "第一个回答");
        let early = session.events().last().unwrap().seq;
        let started = Utc::now();
        std::thread::sleep(std::time::Duration::from_millis(5));
        say(&session, "导出开始之后才说的");

        let meta = session.meta();
        let rendered = render(&rig.harness, &meta, Include::default(), &Context::default(), started).unwrap();
        assert_eq!(rendered.through_seq, early);
        assert_eq!(rendered.messages, 2);
        let text = rendered.assemble(|_, _| String::new());
        assert!(text.contains("第一个回答") && !text.contains("导出开始之后才说的"), "{text}");
        assert!(text.contains(&::djg_l10n::t!("导出范围：到第 {seq} 号事件，共 {n} 条消息"; seq: early, n: 2)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn 截图是链接或路径不安全时不导出() {
        let rig = Rig::new();
        let session = rig.session("web", "截图");
        say(&session, "看一下");
        let artifacts = rig.harness.artifact_dir(&session.id);
        fs::create_dir_all(&artifacts).unwrap();
        let outside = rig.dir.join("outside.png");
        fs::write(&outside, b"not for export").unwrap();
        std::os::unix::fs::symlink(&outside, artifacts.join("link.png")).unwrap();
        fs::write(artifacts.join("fine.png"), b"fine").unwrap();
        let image = |file: &str| ToolImage { file: file.into(), media_type: "image/png".into(), width: 1, height: 1 };
        call(&session, "screenshot", json!({}));
        result(
            &session,
            "screenshot",
            "ok",
            vec![image("link.png"), image("../outside.png"), image("fine.png"), image("gone.png")],
        );
        reply(&session, "看完了");

        let report = go(&rig, vec![session.id.clone()], Include { tools: true, paths: true, images: true });
        let Outcome::Exported { images, images_skipped, .. } = report.items[0].outcome.clone() else {
            panic!("{:?}", report.items[0])
        };
        assert_eq!((images, images_skipped), (1, 3));
        let folder = report.folder.clone().unwrap();
        let stem = exported_file(&report, &session.id).trim_end_matches(".md").to_owned();
        let written = files(&folder.join(format!("images/{stem}")));
        assert_eq!(written, ["003.png"]);
        assert_eq!(fs::read(folder.join(format!("images/{stem}/003.png"))).unwrap(), b"fine");
        let text = read(&folder, &exported_file(&report, &session.id));
        assert!(
            text.contains(
                &::djg_l10n::t!("[图片未导出：{reason}]"; reason: ::djg_l10n::t!("图片不是普通文件，已跳过"))
            ),
            "{text}"
        );
        assert!(
            text.contains(
                &::djg_l10n::t!("[图片未导出：{reason}]"; reason: ::djg_l10n::t!("图片的位置不安全，已跳过"))
            ),
            "{text}"
        );
        assert!(!text.contains("not for export"));
        assert!(read(&folder, "index.md").contains(&::djg_l10n::t!("{n} 张图片没有导出"; n: 3)));
    }

    #[tokio::test]
    async fn 预览和导出的文件是同一份渲染() {
        let rig = Rig::new();
        let id = rig.chat("web", "预览", &[("第一个问题", "第一个回答"), ("第二个问题", "第二个回答")]);
        let include = Include::default();
        let report = go(&rig, vec![id.clone()], include);
        let folder = report.folder.clone().unwrap();
        let file = read(&folder, &exported_file(&report, &id));

        let context = Context { labels: HashMap::new(), home: Some(rig.dir.join("home")) };
        let preview = preview(&rig.harness, &id, include, &context, 100_000).unwrap();
        assert!(!preview.truncated);
        assert_eq!((preview.messages, preview.tool_calls), (4, 0));
        assert_eq!(preview.markdown, file);

        let short = super::preview(&rig.harness, &id, include, &context, 30).unwrap();
        assert!(short.truncated);
        assert_eq!(short.markdown.chars().count(), 30);
        assert!(super::preview(&rig.harness, "nope", include, &context, 30).is_err());
    }

    #[tokio::test]
    async fn 大批量逐个处理进度从零走到总数() {
        let rig = Rig::new();
        let ids: Vec<String> = (0..60)
            .map(|n| rig.chat(if n % 2 == 0 { "web" } else { "api" }, "每天一样的标题", &[("问", "答")]))
            .collect();
        let mut seen = Vec::new();
        let report =
            run(&rig.harness, &rig.request(ids, Include::default()), &AtomicBool::new(false), |p| seen.push(p.done));
        assert_eq!(report.finish, Finish::Done);
        assert_eq!(report.exported(), 60);
        assert_eq!(seen, (0..=60).collect::<Vec<_>>());
        let folder = report.folder.clone().unwrap();
        assert_eq!(files(&folder).len(), 61, "60 files with the same title all keep their own file, plus the index");
    }

    #[tokio::test]
    async fn 项目显示名取自调用者给的对照表() {
        let rig = Rig::new();
        let id = rig.chat("web", "会话", &[("问", "答")]);
        let mut request = rig.request(vec![id.clone()], Include::default());
        request.context.labels.insert(rig.project("web"), "官网".into());
        let report = run(&rig.harness, &request, &AtomicBool::new(false), |_| {});
        let folder = report.folder.clone().unwrap();
        assert!(read(&folder, &exported_file(&report, &id)).contains(&::djg_l10n::t!("项目：{name}"; name: "官网")));
        assert_eq!(report.items[0].project, "官网");
    }
}

#[cfg(test)]
mod answer_zip_tests {
    use std::io::Read as _;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!("djg-{tag}-{}", djg_core::new_id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn 导出docx可回读且markdown逐字一致() {
        let dir = TempDir::new("answer-export");
        let md = "# 季度总结报告\n\n- 第一项任务\n- 第二项任务\n\n| 名称 | 数量 |\n| --- | --- |\n| 苹果 | 12 |\n";

        let docx = export_markdown_text(md, &dir.0, TextExportFormat::Docx).unwrap();
        assert_eq!(docx.extension().and_then(|s| s.to_str()), Some("docx"));
        assert!(docx.file_name().unwrap().to_string_lossy().starts_with("季度总结报告-"));
        let raw = fs::read(&docx).unwrap();
        assert!(!raw.is_empty() && raw.starts_with(b"PK"), "docx 必须是合法的 zip 包");
        let doc = office_oxide::Document::open(&docx).unwrap();
        let parsed = doc.to_markdown();
        for needle in ["季度总结报告", "第一项任务", "第二项任务", "苹果", "12"] {
            assert!(parsed.contains(needle), "缺少 {needle}：\n{parsed}");
        }

        let exported_md = export_markdown_text(md, &dir.0, TextExportFormat::Markdown).unwrap();
        assert_eq!(exported_md.extension().and_then(|s| s.to_str()), Some("md"));
        assert_eq!(fs::read_to_string(&exported_md).unwrap(), md);

        assert!(export_markdown_text("   \n  ", &dir.0, TextExportFormat::Docx).is_err());
        assert!(export_markdown_text("", &dir.0, TextExportFormat::Markdown).is_err());
        // 只有标记行时退回默认文件名
        let fallback = export_markdown_text("---\n***\n", &dir.0, TextExportFormat::Markdown).unwrap();
        assert!(fallback.file_name().unwrap().to_string_lossy().starts_with(&format!("{}-", ::djg_l10n::t!("回答"))));
    }

    #[test]
    fn 导出同名不覆盖已有文件() {
        let dir = TempDir::new("answer-unique");
        let md = "# 同名报告\n\n第一版内容";
        let first = export_markdown_text(md, &dir.0, TextExportFormat::Markdown).unwrap();
        let second = export_markdown_text("# 同名报告\n\n第二版内容", &dir.0, TextExportFormat::Markdown).unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read_to_string(&first).unwrap(), md);
        assert_eq!(fs::read_to_string(&second).unwrap(), "# 同名报告\n\n第二版内容");

        let md2 = "纯标题无时间冲突".to_owned();
        let a = export_markdown_text(&md2, &dir.0, TextExportFormat::Markdown).unwrap();
        let b = export_markdown_text(&md2, &dir.0, TextExportFormat::Markdown).unwrap();
        assert_ne!(a, b);
        assert_eq!(fs::read_to_string(a).unwrap(), md2);
    }

    #[test]
    fn 包内路径清洗安全() {
        assert_eq!(safe_archive_path("../../evil.sh", 1), "evil.sh");
        assert_eq!(safe_archive_path(r"C:\Users\me\报告.docx", 1), "Users/me/报告.docx");
        assert_eq!(safe_archive_path(r"/abs/../x.txt", 2), "abs/x.txt");
        assert_eq!(safe_archive_path("D:evil.txt", 3), "evil.txt");
        assert_eq!(safe_archive_path("", 7), ::djg_l10n::t!("文件-{index}"; index: 7));
        assert_eq!(safe_archive_path("../..", 8), ::djg_l10n::t!("文件-{index}"; index: 8));
        assert_eq!(safe_archive_path("a/./b/../c.txt", 1), "a/b/c.txt");
    }

    #[test]
    fn zip打包去重清单与路径安全() {
        let dir = TempDir::new("zip-pack");
        let src_a = dir.0.join("src-a");
        let src_b = dir.0.join("src-b");
        fs::create_dir_all(&src_a).unwrap();
        fs::create_dir_all(&src_b).unwrap();
        let f1 = src_a.join("同名.txt");
        let f2 = src_b.join("同名.txt");
        let bin = dir.0.join("数据.bin");
        let evil = dir.0.join("脚本.sh");
        let text1 = "中文报告内容".as_bytes().to_vec();
        let text2 = "另一份同名文件".as_bytes().to_vec();
        let bytes_bin = vec![0u8, 159, 146, 150, 0xff, 0x00, 0x7f];
        fs::write(&f1, &text1).unwrap();
        fs::write(&f2, &text2).unwrap();
        fs::write(&bin, &bytes_bin).unwrap();
        fs::write(&evil, b"echo hello").unwrap();
        let missing = dir.0.join("不存在.txt");

        let target = dir.0.join("out");
        let list = vec![
            (f1.clone(), "同名.txt".to_owned()),
            (f2.clone(), "同名.txt".to_owned()),
            (bin.clone(), "子目录/数据.bin".to_owned()),
            (evil.clone(), "../../evil.sh".to_owned()),
            (missing.clone(), "missing/不存在.txt".to_owned()),
        ];
        let zip_path = zip_deliverables(&list, &target).unwrap();
        assert!(zip_path.is_file());
        assert!(zip_path.file_name().unwrap().to_string_lossy().starts_with(::djg_l10n::t!("大结果交付物")));
        assert!(zip_path.extension().is_some_and(|e| e == "zip"));

        // 删掉源文件后，包里的内容仍然完整可读
        for p in [&f1, &f2, &bin, &evil] {
            fs::remove_file(p).unwrap();
        }

        let mut archive = zip::ZipArchive::new(fs::File::open(&zip_path).unwrap()).unwrap();
        let mut names = Vec::new();
        for i in 0..archive.len() {
            names.push(archive.by_index(i).unwrap().name().unwrap().into_owned());
        }
        let unique: HashSet<_> = names.iter().collect();
        assert_eq!(unique.len(), names.len(), "ZIP 内不能有重名条目：{names:?}");
        for name in &names {
            assert!(!name.starts_with('/') && !name.contains('\\'), "路径分隔符非法：{name}");
            assert!(name.split('/').all(|seg| seg != ".."), "不能有 .. 分量：{name}");
            assert!(!name.contains(':'), "不能有盘符：{name}");
        }
        let manifest_name = ::djg_l10n::t!("清单.md");
        assert!(names.contains(&manifest_name.to_owned()));

        let read_entry = |archive: &mut zip::ZipArchive<fs::File>, name: &str| {
            let mut buf = Vec::new();
            archive.by_name(name).unwrap().read_to_end(&mut buf).unwrap();
            buf
        };
        assert_eq!(read_entry(&mut archive, "同名.txt"), text1);
        assert_eq!(read_entry(&mut archive, "同名-2.txt"), text2);
        assert_eq!(read_entry(&mut archive, "子目录/数据.bin"), bytes_bin);
        assert_eq!(read_entry(&mut archive, "evil.sh"), b"echo hello");
        let manifest = String::from_utf8(read_entry(&mut archive, manifest_name)).unwrap();
        assert!(manifest.contains(::djg_l10n::t!("未找到已跳过")), "{manifest}");
        assert!(manifest.contains(&missing.display().to_string()), "{manifest}");
        assert!(manifest.contains("同名-2.txt"), "{manifest}");
        assert!(manifest.contains(&f2.display().to_string()), "{manifest}");

        // 目标目录里只留下最终 zip，没有任何临时文件
        let leftovers: Vec<_> = fs::read_dir(&target).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(leftovers.len(), 1);
    }

    #[test]
    fn zip空全不存在或超限均报错且无残留() {
        let dir = TempDir::new("zip-empty");
        let target = dir.0.join("out");
        assert!(zip_deliverables(&[], &target).is_err());
        let missing = dir.0.join("nope.md");
        assert!(zip_deliverables(&[(missing, "nope.md".into())], &target).is_err());

        // 稀疏文件不占真实磁盘，用来验证 200 MiB 上限
        let sparse = dir.0.join("huge.bin");
        let f = fs::File::create(&sparse).unwrap();
        f.set_len(200 * 1024 * 1024 + 1).unwrap();
        drop(f);
        assert!(zip_deliverables(&[(sparse, "huge.bin".into())], &target).is_err());

        if let Ok(rd) = fs::read_dir(&target) {
            let entries: Vec<_> = rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
            assert!(entries.is_empty(), "不应留下 zip 或 .part 残留：{entries:?}");
        }
    }
}
