//! 输入区：输入框 + 权限模式、沙箱、模型、思考强度的选择 + 发送/停止。
//!
//! 没有会话时（新对话）选择改的是草稿，发出第一条消息时带进新会话；
//! 有会话时选择直接改这个会话。
//!
//! 助手还在工作时再发消息：按设置里的「连续发送」，要么排队（等当前任务做完再依次处理），
//! 要么打断（立刻停下当前任务，马上处理）；按 ⌘↵ 这一条临时用另一种。排着队的消息列在输入框上方，
//! 可以撤回修改、改成立即发送或删掉。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use djg_core::{
    Choice, ModelRef, Outcome, Part, PermissionMode, QueuedMessage, ReasoningEffort, RouteError, SandboxMode, SendMode,
    TaskKind,
};
use gpui_kit::component::Side;
use gpui_kit::component::input::{InputEvent, Paste, Textarea, TextareaState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::{ClipboardEntry, ExternalPaths, ImageFormat, ObjectFit, PathPromptOptions, img};

use crate::kit;
use crate::model::{ComposerFileDraft, ComposerImageDraft, Model, ModelEvent};
use crate::modelpicker::ModelPicker;
use crate::prelude::*;
use crate::rows::COLUMN;

/// 对话区窄于这个宽度（逻辑像素）时，权限模式和思考强度只剩图标，把地方让给模型名。
const COMPACT_BELOW: f32 = 560.;

/// 单条消息最多附带的附件数（图片 + 文档）与单张图片上限。
const MAX_IMAGES: usize = 10;
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone)]
struct DraftFile {
    id: u64,
    parsed: djg_plugins::file_parse::ParsedFile,
    source_path: Option<std::path::PathBuf>,
}

/// 办公模式下带原路径的超长附件只注入前 24,000 字节选，引导模型用 `office_read` 分页读剩余部分。
pub(crate) fn attachment_context_text(text: &str, has_source_path: bool, work_mode: bool) -> String {
    const WORK_ATTACHMENT_PREVIEW_CHARS: usize = 24_000;
    if work_mode && has_source_path && text.chars().count() > WORK_ATTACHMENT_PREVIEW_CHARS {
        let mut cut: String = text.chars().take(WORK_ATTACHMENT_PREVIEW_CHARS).collect();
        cut.push_str(::djg_l10n::t!(
            "\n\n（以上为附件前 24000 字预览节选；完整文件路径见 file 标签的 path 属性，请用 office_read 按 offset 分页读取剩余内容。）"
        ));
        cut
    } else {
        text.to_string()
    }
}

impl DraftFile {
    fn to_context_block(&self, work_mode: bool) -> String {
        let text = attachment_context_text(&self.parsed.text, self.source_path.is_some(), work_mode);
        djg_core::format_attached_file_block(&self.parsed.name, &self.parsed.kind, &text, self.source_path.as_deref())
    }

    fn icon(&self) -> IconName {
        match self.parsed.kind.as_str() {
            "xlsx" | "xlsm" | "xlsb" | "xls" | "ods" | "csv" | "tsv" => IconName::FileSpreadsheet,
            "markdown" | "text" | "docx" | "odt" | "pdf" | "pptx" | "odp" => IconName::FileText,
            _ => IconName::File,
        }
    }
}

#[derive(Clone)]
enum DraftAttachment {
    Image(DraftImage),
    File(DraftFile),
}

impl DraftAttachment {
    fn id(&self) -> u64 {
        match self {
            Self::Image(img) => img.id,
            Self::File(file) => file.id,
        }
    }
}

#[derive(Clone)]
struct DraftImage {
    id: u64,
    name: Option<String>,
    media_type: String,
    data: String,
    preview: Arc<gpui_kit::Image>,
}

impl DraftImage {
    fn from_bytes(id: u64, format: ImageFormat, bytes: Vec<u8>, name: Option<String>) -> Result<Self, String> {
        if bytes.is_empty() {
            return Err(::djg_l10n::t!("图片文件是空的").to_string());
        }
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err(::djg_l10n::t!("单张图片不能超过 20 MB").to_string());
        }
        let media_type = format.mime_type().to_string();
        let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
        let preview = Arc::new(gpui_kit::Image::from_bytes(format, bytes));
        Ok(Self { id, name, media_type, data, preview })
    }

    fn to_part(&self) -> Part {
        Part::Image { media_type: self.media_type.clone(), data: self.data.clone(), name: self.name.clone() }
    }
}

fn image_format_from_ext(path: &Path) -> Option<ImageFormat> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(ImageFormat::Png),
        "jpg" | "jpeg" => Some(ImageFormat::Jpeg),
        "gif" => Some(ImageFormat::Gif),
        "webp" => Some(ImageFormat::Webp),
        _ => None,
    }
}

fn detect_image_format(bytes: &[u8], path: Option<&Path>) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ImageFormat::Png)
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some(ImageFormat::Gif)
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some(ImageFormat::Webp)
    } else {
        path.and_then(image_format_from_ext)
    }
}

const SLASH_COMMANDS: [&str; 15] = [
    "/btw",
    "/sleep",
    "/tools",
    "/pi",
    "/chat",
    "/compact",
    "/new",
    "/stop",
    "/plan",
    "/ask",
    "/auto-edit",
    "/auto",
    "/memory",
    "/temporary",
    "/help",
];

fn slash_command_label(key: &str) -> &'static str {
    match key {
        "/btw" => ::djg_l10n::t!("旁白提问（不打断当前任务）"),
        "/sleep" => ::djg_l10n::t!("延迟等待后再执行后续消息"),
        "/tools" => ::djg_l10n::t!("切换工具模式（full / code / minimal / chat）"),
        "/pi" => ::djg_l10n::t!("切换到极简 Pi 模式（仅 4 个核心工具，省 Token）"),
        "/chat" => ::djg_l10n::t!("切换到纯对话模式（不加载工具）"),
        "/compact" => ::djg_l10n::t!("压缩上下文"),
        "/new" => ::djg_l10n::t!("新建对话"),
        "/memory" => ::djg_l10n::t!("设置本次对话的记忆"),
        "/temporary" => ::djg_l10n::t!("新建无记忆对话"),
        "/stop" => ::djg_l10n::t!("停止当前任务"),
        "/plan" => ::djg_l10n::t!("切换到规划模式"),
        "/ask" => ::djg_l10n::t!("切换到每次询问模式"),
        "/auto-edit" => ::djg_l10n::t!("切换到自动编辑模式"),
        "/auto" => ::djg_l10n::t!("切换到全自动模式"),
        "/help" => ::djg_l10n::t!("查看斜杠命令说明"),
        _ => "",
    }
}

enum CommandResult {
    HandledClear,
    HandledKeep,
    NotACommand,
}

fn active_at_query(text: &str) -> Option<(usize, &str)> {
    let pos = text.rfind('@')?;
    if pos > 0 && !text[..pos].ends_with(char::is_whitespace) {
        return None;
    }
    let query = &text[pos + 1..];
    if query.chars().any(char::is_whitespace) {
        return None;
    }
    Some((pos, query))
}

fn scan_workspace_files(roots: &[std::path::PathBuf]) -> Vec<String> {
    let mut files = Vec::new();
    for (ix, root) in roots.iter().enumerate() {
        let limit = (800 - files.len()) / (roots.len() - ix);
        if limit == 0 {
            break;
        }
        files.extend(scan_folder(root, ix == 0, limit));
    }
    files
}

fn scan_folder(root: &std::path::Path, relative: bool, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::from([root.to_path_buf()]);
    while let Some(dir) = queue.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name == ".git"
                || name == "node_modules"
                || name == "target"
                || name == ".DS_Store"
                || name == ".venv"
                || name == "dist"
                || name == "build"
                || name == "vendor"
                || name == ".next"
                || name == ".cache"
            {
                continue;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                queue.push_back(path);
            } else if ft.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                let shown = if relative { rel } else { &path };
                out.push(shown.to_string_lossy().replace('\\', "/"));
                if out.len() >= limit {
                    out.sort();
                    return out;
                }
            }
        }
    }
    out.sort();
    out
}

pub struct Composer {
    model: Entity<Model>,
    input: Entity<TextareaState>,
    /// 输入框里的文字属于哪个会话（或哪个项目的新对话）的草稿。
    key: crate::model::DraftKey,
    /// 当前对话框里待发送的附件（图片或已解析的文档/文本文件）。
    attachments: Vec<DraftAttachment>,
    /// 按会话隔离的未发送附件草稿。
    draft_images: HashMap<crate::model::DraftKey, Vec<DraftAttachment>>,
    next_image_id: u64,
    file_cache: Option<(Vec<std::path::PathBuf>, Vec<String>)>,
    file_scanning: Option<Vec<std::path::PathBuf>>,
    /// 当前被用户主动点「×」忽略的工具模式切换提醒（输入清空、切换会话或切模式后自动重置）。
    dismissed_tool_gap: Option<(djg_core::ToolMode, djg_core::ToolGapKind)>,
    _subs: Vec<Subscription>,
}

impl Composer {
    pub fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(1, 9)
                .placeholder(::djg_l10n::t!("提个小要求…（Enter 发送，Shift+Enter 换行，/ 开头是命令）"))
                .submit_on_enter(true)
        });
        let subs = vec![
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
                // ⌘↵（别的系统是 Ctrl↵）：助手忙着时，这一条用另一种连续发送方式
                InputEvent::PressEnter { secondary, shift: false } => {
                    this.submit(*secondary, window, cx);
                }
                InputEvent::Change => {
                    if this.input.read(cx).value().trim().is_empty() {
                        this.dismissed_tool_gap = None;
                    }
                    this.refresh_file_cache(cx);
                    cx.notify();
                }
                _ => {}
            }),
            cx.observe_in(&model, window, |this, _, window, cx| {
                this.follow_selection(window, cx);
                this.probe_worktree(cx);
            }),
            cx.subscribe_in(&model, window, |this, _, event: &ModelEvent, window, cx| match event {
                ModelEvent::FocusComposer => this.focus(window, cx),
                ModelEvent::Fill(text) => {
                    let text = text.clone();
                    this.input.update(cx, |input, cx| input.set_value(text, window, cx));
                    this.focus(window, cx);
                }
                ModelEvent::FillDraft { text, files, images } => {
                    this.fill_draft(text.clone(), files.clone(), images.clone(), window, cx);
                }
                ModelEvent::Insert(text) => {
                    let text = text.clone();
                    this.input.update(cx, |input, cx| input.insert(text, window, cx));
                    this.focus(window, cx);
                }
                ModelEvent::Restore(text) => this.restore(text.clone(), window, cx),
                ModelEvent::ScrollToEnd
                | ModelEvent::OpenSettings(_)
                | ModelEvent::FocusTerminal
                | ModelEvent::NewTerminal(_)
                | ModelEvent::Notice(_)
                | ModelEvent::OpenSearch
                | ModelEvent::FindInChat
                | ModelEvent::ToggleSessionInfo
                | ModelEvent::OversizedInstructions { .. } => {}
            }),
        ];
        let key = model.read(cx).chat_key();
        let this = Self {
            model,
            input,
            key,
            attachments: Vec::new(),
            draft_images: HashMap::new(),
            next_image_id: 1,
            file_cache: None,
            file_scanning: None,
            dismissed_tool_gap: None,
            _subs: subs,
        };
        this.probe_worktree(cx);
        this
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    /// 新对话里看一眼当前项目能不能放进独立工作目录（后台做，同一个项目 30 秒内不重复看）。
    fn probe_worktree(&self, cx: &mut Context<Self>) {
        if self.model.read(cx).selected().is_none() {
            self.model.update(cx, |m, cx| m.probe_worktree(cx));
        }
    }

    fn refresh_file_cache(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        if active_at_query(&text).is_none() {
            return;
        }
        let ws = self.model.read(cx).workspace_paths();
        if self.file_cache.as_ref().is_some_and(|(p, _)| *p == ws)
            || self.file_scanning.as_ref().is_some_and(|p| *p == ws)
        {
            return;
        }
        // 将目录树扫描卸载到后台线程池，避免在大仓库或网络卷上输入 `@` 时冻结 UI 主线程。
        self.file_scanning = Some(ws.clone());
        cx.spawn(async move |this, cx| {
            let dir = ws.clone();
            let files = cx.background_executor().spawn(async move { scan_workspace_files(&dir) }).await;
            let _ = this.update(cx, |this, cx| {
                if this.file_scanning.as_ref() == Some(&ws) {
                    this.file_scanning = None;
                }
                if this.model.read(cx).workspace_paths() == ws {
                    this.file_cache = Some((ws, files));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn apply_slash_command(&mut self, cmd: &'static str, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(cmd, "/sleep" | "/btw" | "/tools") {
            self.input.update(cx, |input, cx| input.set_value(format!("{cmd} "), window, cx));
            self.focus(window, cx);
            cx.notify();
            return;
        }
        self.input.update(cx, |input, cx| input.set_value("", window, cx));
        let _ = self.run_command(cmd, false, window, cx);
        self.focus(window, cx);
    }

    fn apply_sleep_suggestion(&mut self, command: String, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_value(command, window, cx));
        self.focus(window, cx);
        cx.notify();
    }

    fn apply_file_ref(&mut self, start: usize, path: String, window: &mut Window, cx: &mut Context<Self>) {
        let cur = self.input.read(cx).value().to_string();
        let prefix = cur.get(..start).unwrap_or("");
        let next = format!("{prefix}{path} ");
        self.input.update(cx, |input, cx| input.set_value(next, window, cx));
        self.focus(window, cx);
    }

    fn completion_strip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let text = self.input.read(cx).value().to_string();
        let theme = cx.theme();
        let this = cx.entity();
        if let Some(after_sleep) = text.strip_prefix("/sleep")
            && !text.contains('\n')
            && after_sleep.starts_with(char::is_whitespace)
        {
            let now_local = chrono::Local::now();
            let arg = after_sleep.trim();
            let parsed = if arg.is_empty() { None } else { Some(djg_core::sleep::parse_sleep(arg, now_local)) };
            let suggestions = djg_core::sleep::sleep_suggestions(arg, now_local);
            let header = match &parsed {
                Some(Ok(p)) => {
                    let target = djg_core::sleep::format_target_time(p.wake_at, now_local);
                    let dur = ::djg_l10n::units::duration_secs(p.duration_secs);
                    Some(
                        h_flex()
                            .px_2p5()
                            .py_1()
                            .gap_2()
                            .items_center()
                            .text_xs()
                            .text_color(theme.primary)
                            .child(Icon::new(IconName::Timer).size_3p5())
                            .child(::djg_l10n::t!(
                                "将于 {target} 继续（{dur} 后）· 按 Enter 发送";
                                target: target,
                                dur: dur
                            ))
                            .into_any_element(),
                    )
                }
                Some(Err(err)) => Some(
                    h_flex()
                        .px_2p5()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(IconName::Timer).size_3p5())
                        .child(err.clone())
                        .into_any_element(),
                ),
                None => Some(
                    h_flex()
                        .px_2p5()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(IconName::Timer).size_3p5())
                        .child(::djg_l10n::t!("输入时长（如 30s、15m、1h30m）或时刻（如 09:00、明天 09:00）"))
                        .into_any_element(),
                ),
            };
            if header.is_none() && suggestions.is_empty() {
                return None;
            }
            return Some(
                v_flex()
                    .mx_2()
                    .mt_2()
                    .p_1()
                    .gap_0p5()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.4))
                    .children(header)
                    .children(suggestions.into_iter().enumerate().map(|(ix, item)| {
                        let this = this.clone();
                        let command = item.command.clone();
                        h_flex()
                            .id(("sleep-hit", ix))
                            .px_2p5()
                            .py_1()
                            .gap_3()
                            .items_center()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.accent))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| this.apply_sleep_suggestion(command.clone(), window, cx));
                            })
                            .child(div().text_xs().font_family(theme.mono_font_family.clone()).child(item.display))
                            .child(div().text_xs().text_color(theme.muted_foreground).child(item.detail))
                    }))
                    .into_any_element(),
            );
        }
        if let Some(after_tools) = text.strip_prefix("/tools")
            && !text.contains('\n')
            && after_tools.starts_with(char::is_whitespace)
        {
            let arg = after_tools.trim().to_ascii_lowercase();
            let current = self.model.read(cx).current_tool_mode();
            let hits: Vec<_> = djg_core::ToolMode::ALL
                .into_iter()
                .filter(|mode| {
                    arg.is_empty()
                        || mode.as_str().starts_with(&arg)
                        || mode.label().to_lowercase().contains(&arg)
                        || (arg == "pi" && *mode == djg_core::ToolMode::Minimal)
                })
                .collect();
            if !hits.is_empty() {
                return Some(
                    v_flex()
                        .mx_2()
                        .mt_2()
                        .p_1()
                        .gap_0p5()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.muted.opacity(0.4))
                        .children(hits.into_iter().enumerate().map(|(ix, mode)| {
                            let this = this.clone();
                            let is_cur = mode == current;
                            h_flex()
                                .id(("tools-hit", ix))
                                .px_2p5()
                                .py_1()
                                .gap_2p5()
                                .items_center()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.accent))
                                .on_click(move |_, window, cx| {
                                    this.update(cx, |this, cx| {
                                        this.model.update(cx, |m, cx| m.set_tool_mode(mode, cx));
                                        this.dismissed_tool_gap = None;
                                        this.input.update(cx, |input, cx| input.set_value("", window, cx));
                                        kit::ok(
                                            window,
                                            cx,
                                            ::djg_l10n::t!("已切换工具模式为「{label}」"; label: mode.label()),
                                        );
                                        this.focus(window, cx);
                                    });
                                })
                                .child(
                                    div()
                                        .text_xs()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(if is_cur { theme.primary } else { theme.foreground })
                                        .child(format!("/tools {}", mode.as_str())),
                                )
                                .child(div().text_xs().font_medium().child(mode.label()))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(mode.description()),
                                )
                                .when(is_cur, |row| {
                                    row.child(div().text_xs().text_color(theme.primary).child(::djg_l10n::t!("当前")))
                                })
                        }))
                        .into_any_element(),
                );
            }
        }
        if text.starts_with('/') && !text.contains('\n') && !text.contains(' ') {
            let prefix = text.as_str();
            let hits: Vec<_> = SLASH_COMMANDS.iter().copied().filter(|cmd| cmd.starts_with(prefix)).collect();
            if hits.is_empty() {
                return None;
            }
            return Some(
                v_flex()
                    .mx_2()
                    .mt_2()
                    .p_1()
                    .gap_0p5()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.4))
                    .children(hits.into_iter().enumerate().map(|(ix, cmd_str)| {
                        let this = this.clone();
                        h_flex()
                            .id(("slash-hit", ix))
                            .px_2p5()
                            .py_1()
                            .gap_3()
                            .items_center()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.accent))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| this.apply_slash_command(cmd_str, window, cx));
                            })
                            .child(div().text_xs().font_family(theme.mono_font_family.clone()).child(cmd_str))
                            .child(
                                div().text_xs().text_color(theme.muted_foreground).child(slash_command_label(cmd_str)),
                            )
                    }))
                    .into_any_element(),
            );
        }
        if let Some((start, query)) = active_at_query(&text)
            && let Some((cached_ws, files)) = &self.file_cache
            && *cached_ws == self.model.read(cx).workspace_paths()
        {
            let q = query.to_lowercase();
            let hits: Vec<_> =
                files.iter().filter(|f| q.is_empty() || f.to_lowercase().contains(&q)).take(8).cloned().collect();
            if hits.is_empty() {
                return None;
            }
            return Some(
                v_flex()
                    .mx_2()
                    .mt_2()
                    .p_1()
                    .gap_0p5()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.4))
                    .children(hits.into_iter().enumerate().map(|(ix, path)| {
                        let this = this.clone();
                        let p = path.clone();
                        h_flex()
                            .id(("at-hit", ix))
                            .px_2p5()
                            .py_1()
                            .gap_2()
                            .items_center()
                            .rounded(px(6.))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.accent))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| this.apply_file_ref(start, p.clone(), window, cx));
                            })
                            .child(Icon::new(IconName::File).size_3p5().text_color(theme.muted_foreground))
                            .child(div().text_xs().font_family(theme.mono_font_family.clone()).truncate().child(path))
                    }))
                    .into_any_element(),
            );
        }
        None
    }

    /// 基于当前草稿文本做纯本地关键词缺口识别，若用户处于精简/无工具模式且明显需要更完整工具集则给出切换建议。
    fn active_tool_mode_suggestion(
        &self,
        tool_mode: djg_core::ToolMode,
        is_work: bool,
        cx: &App,
    ) -> Option<djg_core::ToolModeSuggestion> {
        if tool_mode == djg_core::ToolMode::Full {
            return None;
        }
        let text = self.input.read(cx).value();
        let cfg = self.model.read(cx).core.config.get();
        let computer_enabled = cfg!(target_os = "macos") && cfg.computer.enabled;
        let mcp_enabled = cfg.mcp.enabled;
        let mut mcp_names = Vec::new();
        if mcp_enabled {
            for server in &cfg.mcp.servers {
                if server.enabled && !server.confirmed_fingerprint.is_empty() {
                    if !server.name.is_empty() {
                        mcp_names.push(server.name.clone());
                    }
                    if !server.server_id.is_empty() {
                        mcp_names.push(server.server_id.clone());
                    }
                }
            }
        }
        let suggestion = djg_core::ToolMode::suggest_upgrade(&djg_core::ToolSuggestContext {
            current: tool_mode,
            input: &text,
            is_work_mode: is_work,
            computer_enabled,
            mcp_enabled,
            mcp_names: &mcp_names,
        })?;
        if self.dismissed_tool_gap == Some((tool_mode, suggestion.kind)) {
            return None;
        }
        Some(suggestion)
    }

    /// 输入框上方的一键工具模式切换建议条（仅在精简模式下识别到明确能力缺口时出现，不打断输入）。
    fn tool_mode_suggestion_strip(
        &self,
        tool_mode: djg_core::ToolMode,
        is_work: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let suggestion = self.active_tool_mode_suggestion(tool_mode, is_work, cx)?;
        let theme = cx.theme();
        let this = cx.entity();
        let rec = suggestion.recommended;
        let alt = suggestion.alternative;
        let kind = suggestion.kind;
        let primary_btn = {
            let this = this.clone();
            Button::new("tool-suggest-primary")
                .xsmall()
                .outline()
                .icon(tool_mode_icon(rec))
                .label(::djg_l10n::t!("切到{mode}"; mode: rec.short_label()))
                .tooltip(::djg_l10n::t!("工具模式：{} — {}", rec.label(), rec.description()))
                .on_click(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        this.model.update(cx, |m, cx| m.set_tool_mode(rec, cx));
                        this.dismissed_tool_gap = None;
                        kit::ok(window, cx, ::djg_l10n::t!("已切换工具模式为「{label}」"; label: rec.label()));
                        this.focus(window, cx);
                    });
                })
        };
        let alt_btn = alt.map(|alt_mode| {
            let this = this.clone();
            Button::new("tool-suggest-alt")
                .xsmall()
                .ghost()
                .label(::djg_l10n::t!("切到{mode}"; mode: alt_mode.short_label()))
                .tooltip(::djg_l10n::t!("工具模式：{} — {}", alt_mode.label(), alt_mode.description()))
                .on_click(move |_, window, cx| {
                    this.update(cx, |this, cx| {
                        this.model.update(cx, |m, cx| m.set_tool_mode(alt_mode, cx));
                        this.dismissed_tool_gap = None;
                        kit::ok(window, cx, ::djg_l10n::t!("已切换工具模式为「{label}」"; label: alt_mode.label()));
                        this.focus(window, cx);
                    });
                })
        });
        let dismiss_btn = {
            let this = this.clone();
            Button::new("tool-suggest-dismiss")
                .xsmall()
                .ghost()
                .icon(IconName::X)
                .tooltip(::djg_l10n::t!("忽略这条提示"))
                .on_click(move |_, _, cx| {
                    this.update(cx, |this, cx| {
                        this.dismissed_tool_gap = Some((tool_mode, kind));
                        cx.notify();
                    });
                })
        };
        Some(
            h_flex()
                .w_full()
                .px_3()
                .py_1p5()
                .gap_2()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(0.35))
                .child(Icon::new(tool_mode_icon(rec)).size_3p5().flex_shrink_0().text_color(theme.primary))
                .child(div().flex_1().min_w_0().text_xs().text_color(theme.foreground).child(suggestion.reason))
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1()
                        .items_center()
                        .child(primary_btn)
                        .children(alt_btn)
                        .child(dismiss_btn),
                )
                .into_any_element(),
        )
    }

    /// 切到别的会话时：把没发出去的字存给原来的会话，换出新会话的草稿。
    fn follow_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.model.read(cx).chat_key();
        if selected == self.key {
            return;
        }
        self.dismissed_tool_gap = None;
        let text = self.input.read(cx).value().to_string();
        let old = std::mem::replace(&mut self.key, selected.clone());
        let old_images = std::mem::take(&mut self.attachments);
        if old_images.is_empty() {
            self.draft_images.remove(&old);
        } else {
            self.draft_images.insert(old.clone(), old_images);
        }
        self.attachments = self.draft_images.remove(&selected).unwrap_or_default();
        let next = self.model.update(cx, |m, _| {
            m.keep_draft_text(old, text);
            // 标的任务类型只管那个对话的下一条消息，不带去别的对话
            m.clear_task_mark();
            m.draft_text(&selected)
        });
        self.input.update(cx, |input, cx| input.set_value(next, window, cx));
    }

    fn alloc_image_id(&mut self) -> u64 {
        let id = self.next_image_id;
        self.next_image_id += 1;
        id
    }

    fn push_image(&mut self, format: ImageFormat, bytes: Vec<u8>, name: Option<String>) -> Result<(), String> {
        if self.attachments.len() >= MAX_IMAGES {
            return Err(::djg_l10n::t!("单条消息最多附带 {MAX_IMAGES} 个附件"; MAX_IMAGES: MAX_IMAGES));
        }
        let id = self.alloc_image_id();
        let item = DraftImage::from_bytes(id, format, bytes, name)?;
        self.attachments.push(DraftAttachment::Image(item));
        Ok(())
    }

    fn push_file(
        &mut self,
        parsed: djg_plugins::file_parse::ParsedFile,
        source_path: Option<std::path::PathBuf>,
    ) -> Result<(), String> {
        if self.attachments.len() >= MAX_IMAGES {
            return Err(::djg_l10n::t!("单条消息最多附带 {MAX_IMAGES} 个附件"; MAX_IMAGES: MAX_IMAGES));
        }
        let id = self.alloc_image_id();
        self.attachments.push(DraftAttachment::File(DraftFile { id, parsed, source_path }));
        Ok(())
    }

    fn remove_image(&mut self, id: u64, cx: &mut Context<Self>) {
        self.attachments.retain(|item| item.id() != id);
        cx.notify();
    }

    fn attach_paths(&mut self, paths: Vec<std::path::PathBuf>, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let files: Vec<std::path::PathBuf> = paths.into_iter().filter(|p| p.is_file()).collect();
        if files.is_empty() {
            return false;
        }
        let mut added = 0usize;
        let mut first_err: Option<String> = None;
        for path in files {
            if image_format_from_ext(&path).is_some() {
                if let Ok(meta) = std::fs::metadata(&path)
                    && meta.len() > MAX_IMAGE_BYTES as u64
                {
                    first_err.get_or_insert_with(|| ::djg_l10n::t!("单张图片不能超过 20 MB").to_string());
                    continue;
                }
                let name = path.file_name().map(|s| s.to_string_lossy().into_owned());
                let bytes = match std::fs::read(&path) {
                    Ok(b) => b,
                    Err(e) => {
                        first_err.get_or_insert_with(|| ::djg_l10n::t!("读取图片失败：{e}"; e: e));
                        continue;
                    }
                };
                let Some(format) = detect_image_format(&bytes, Some(&path)) else {
                    first_err.get_or_insert_with(|| ::djg_l10n::t!("不支持的图片格式").to_string());
                    continue;
                };
                match self.push_image(format, bytes, name) {
                    Ok(()) => added += 1,
                    Err(e) => {
                        first_err.get_or_insert(e);
                        break;
                    }
                }
            } else {
                match djg_plugins::file_parse::parse_file(&path) {
                    Ok(parsed) => {
                        let source_path = std::fs::canonicalize(&path).or_else(|_| std::path::absolute(&path)).ok();
                        match self.push_file(parsed, source_path) {
                            Ok(()) => added += 1,
                            Err(e) => {
                                first_err.get_or_insert(e);
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        first_err.get_or_insert(e);
                    }
                }
            }
        }
        if let Some(err) = first_err {
            if added > 0 {
                kit::warn(window, cx, err);
            } else {
                kit::fail(window, cx, err);
            }
        }
        if added > 0 {
            self.focus(window, cx);
            cx.notify();
        }
        added > 0
    }

    fn pick_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(::djg_l10n::t!("选择图片或文件").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.attach_paths(paths, window, cx) {
                    kit::warn(window, cx, ::djg_l10n::t!("请选择图片或可解析的文本、Office、PDF 文件"));
                }
            });
        })
        .detach();
    }

    fn drop_paths(&mut self, paths: &ExternalPaths, window: &mut Window, cx: &mut Context<Self>) {
        let list = paths.paths().to_vec();
        if list.is_empty() {
            return;
        }
        self.attach_paths(list, window, cx);
    }

    fn handle_paste(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else { return };
        let mut raw_images = Vec::new();
        let mut file_paths = Vec::new();
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => raw_images.push(image.clone()),
                ClipboardEntry::ExternalPaths(paths) => file_paths.extend(paths.paths().iter().cloned()),
                _ => {}
            }
        }
        if !raw_images.is_empty() {
            let mut added = 0usize;
            let mut first_err: Option<String> = None;
            for image in raw_images {
                let format = match image.format {
                    ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::Webp => image.format,
                    _ => match detect_image_format(&image.bytes, None) {
                        Some(f) => f,
                        None => {
                            first_err.get_or_insert_with(|| ::djg_l10n::t!("不支持的图片格式").to_string());
                            continue;
                        }
                    },
                };
                match self.push_image(format, image.bytes, None) {
                    Ok(()) => added += 1,
                    Err(e) => {
                        first_err.get_or_insert(e);
                        break;
                    }
                }
            }
            if let Some(err) = first_err {
                kit::fail(window, cx, err);
            }
            if added > 0 {
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        if self.attach_paths(file_paths, window, cx) {
            cx.stop_propagation();
        }
    }

    fn attachment_strip(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if self.attachments.is_empty() {
            return None;
        }
        let theme = cx.theme();
        let this = cx.entity();
        let cards = self.attachments.iter().map(|item| match item {
            DraftAttachment::Image(item) => {
                let id = item.id;
                let preview = item.preview.clone();
                let tip = item.name.clone().unwrap_or_else(|| ::djg_l10n::t!("已附带图片").to_string());
                let this = this.clone();
                div()
                    .id(("draft-image", id))
                    .relative()
                    .size(px(56.))
                    .flex_shrink_0()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.4))
                    .overflow_hidden()
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .child(img(preview).size_full().object_fit(ObjectFit::Cover))
                    .child(
                        div()
                            .id(("draft-image-remove", id))
                            .absolute()
                            .top(px(2.))
                            .right(px(2.))
                            .size(px(18.))
                            .rounded_full()
                            .bg(theme.background.opacity(0.88))
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.accent))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                this.update(cx, |this, cx| this.remove_image(id, cx));
                            })
                            .child(Icon::new(IconName::X).size(px(11.)).text_color(theme.foreground)),
                    )
                    .into_any_element()
            }
            DraftAttachment::File(file) => {
                let id = file.id;
                let chars = file.parsed.text.chars().count();
                let tip = if file.parsed.truncated {
                    ::djg_l10n::t!(
                        "{name}（{kind}，已截取前 {chars} 字）";
                        name: file.parsed.name,
                        kind: file.parsed.kind.to_ascii_uppercase(),
                        chars: chars
                    )
                } else {
                    ::djg_l10n::t!(
                        "{name}（{kind}，{chars} 字）";
                        name: file.parsed.name,
                        kind: file.parsed.kind.to_ascii_uppercase(),
                        chars: chars
                    )
                };
                let label = file.parsed.name.clone();
                let badge = file.parsed.kind.to_ascii_uppercase();
                let this = this.clone();
                h_flex()
                    .id(("draft-file", id))
                    .h(px(34.))
                    .max_w(px(220.))
                    .flex_shrink_0()
                    .pl_2p5()
                    .pr_1p5()
                    .gap_1p5()
                    .items_center()
                    .rounded(px(8.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.muted.opacity(0.45))
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                    })
                    .child(Icon::new(file.icon()).size_3p5().flex_shrink_0().text_color(theme.muted_foreground))
                    .child(div().min_w_0().truncate().text_xs().font_medium().child(label))
                    .child(div().flex_shrink_0().text_xs().text_color(theme.muted_foreground).child(badge))
                    .child(
                        div()
                            .id(("draft-file-remove", id))
                            .size(px(18.))
                            .flex_shrink_0()
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.accent))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                this.update(cx, |this, cx| this.remove_image(id, cx));
                            })
                            .child(Icon::new(IconName::X).size(px(11.)).text_color(theme.muted_foreground)),
                    )
                    .into_any_element()
            }
        });
        Some(h_flex().w_full().px_3().pt_2p5().gap_2().flex_wrap().items_center().children(cards).into_any_element())
    }

    fn compose_payload(&self, text: &str, cx: &App) -> (String, Vec<Part>) {
        let is_work = self.model.read(cx).is_work_mode();
        let mut blocks: Vec<String> = Vec::new();
        let mut images: Vec<Part> = Vec::new();
        for item in &self.attachments {
            match item {
                DraftAttachment::File(file) => blocks.push(file.to_context_block(is_work)),
                DraftAttachment::Image(img) => images.push(img.to_part()),
            }
        }
        let trimmed = text.trim();
        let merged = if blocks.is_empty() {
            text.to_string()
        } else if trimmed.is_empty() {
            blocks.join("\n\n")
        } else {
            format!("{}\n\n{trimmed}", blocks.join("\n\n"))
        };
        (merged, images)
    }

    /// 发送输入框里的内容。`flip`：助手忙着时这一条用另一种连续发送方式（排队 ↔ 打断）。
    fn submit(&mut self, flip: bool, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        let trimmed = text.trim();
        let has_attachments = !self.attachments.is_empty();
        if trimmed.is_empty() && !has_attachments {
            return;
        }
        if !has_attachments && trimmed.starts_with('/') {
            match self.run_command(trimmed, flip, window, cx) {
                CommandResult::HandledClear => {
                    self.input.update(cx, |input, cx| input.set_value("", window, cx));
                    return;
                }
                CommandResult::HandledKeep => return,
                CommandResult::NotACommand => {}
            }
        }
        // 标了任务类型：先按规则选模型（可能要确认），再发
        match self.model.read(cx).route_marked() {
            Some(kind) => self.submit_routed(kind, text, flip, window, cx),
            None => self.dispatch(text, flip, None, window, cx),
        }
    }

    /// 真正发出去；发成功了才清空输入框和附件。`route` 是任务路由选出的模型。
    fn dispatch(
        &mut self,
        text: String,
        flip: bool,
        route: Option<Choice>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (merged_text, images) = self.compose_payload(&text, cx);
        let result = self.model.update(cx, |m, cx| m.send_parts(merged_text, images, flip, route, cx));
        match result {
            Ok(()) => {
                self.attachments.clear();
                self.dismissed_tool_gap = None;
                self.input.update(cx, |input, cx| input.set_value("", window, cx));
                cx.notify();
            }
            Err(e) => kit::fail(window, cx, e),
        }
    }

    /// 标了任务类型的消息：按真正要发的内容重新按规则选一遍。
    /// 选好了就换模型发（接收方变了先确认）；没有能用的候选，问一句要不要用现在选的模型；
    /// 助手忙着或没规则，这一条沿用现在的模型；选不出来（项目偏好用不了之类）不发，把原因告诉用户。
    fn submit_routed(&mut self, kind: TaskKind, text: String, flip: bool, window: &mut Window, cx: &mut Context<Self>) {
        let (merged_text, images) = self.compose_payload(&text, cx);
        let mut route_parts = Vec::with_capacity(images.len() + 1);
        if !merged_text.trim().is_empty() {
            route_parts.push(Part::text(merged_text));
        }
        route_parts.extend(images);
        let plan = self.model.read(cx).plan_route(kind, &route_parts);
        match plan {
            Ok(Outcome::Chosen(choice)) => {
                let choice = *choice;
                let session = self.model.read(cx).selected().map(str::to_owned);
                let switching = session.as_ref().is_some_and(|id| {
                    self.model.read(cx).core.harness.needs_model_recipient_confirmation(id, &choice.model)
                });
                let Some(session) = session.filter(|_| switching) else {
                    return self.dispatch(text, flip, Some(choice), window, cx);
                };
                // 路由换到了另一个接收方：和手动换服务商一样，先让用户确认
                let message = {
                    let m = self.model.read(cx);
                    let lead = ::djg_l10n::t!(
                        "按任务路由的规则，这一条要换用 {model}，它的服务商和这个会话现在用的不同。";
                        model: model_label(&self.model, &Some(choice.model.clone()), cx)
                    );
                    format!("{lead}\n\n{}", switch_warning(m, &session, &choice.model))
                };
                let this = cx.entity();
                kit::confirm(
                    window,
                    cx,
                    ::djg_l10n::t!("切换模型服务商？"),
                    message,
                    ::djg_l10n::t!("带历史继续"),
                    false,
                    move |window, cx| {
                        this.update(cx, |this, cx| {
                            this.send_confirmed(&session, text.clone(), flip, choice.clone(), window, cx)
                        })
                    },
                );
            }
            Ok(Outcome::Blocked(blocked)) => {
                let message = format!("{}\n\n{}", blocked.text(), ::djg_l10n::t!("这一条要不要改用现在选的模型发送？"));
                let this = cx.entity();
                kit::confirm(
                    window,
                    cx,
                    ::djg_l10n::t!("没有能用的候选"),
                    message,
                    ::djg_l10n::t!("用现在选的模型发送"),
                    false,
                    move |window, cx| this.update(cx, |this, cx| this.dispatch(text.clone(), flip, None, window, cx)),
                );
            }
            Ok(Outcome::Unrouted(_)) | Err(RouteError::Child) => {
                kit::info(window, cx, ::djg_l10n::t!("这种任务现在没有规则，这一条用现在选的模型。"));
                self.dispatch(text, flip, None, window, cx);
            }
            Err(RouteError::Busy) => {
                kit::info(window, cx, ::djg_l10n::t!("助手还在忙：这一条先排队，沿用现在的模型。"));
                self.dispatch(text, flip, None, window, cx);
            }
            Err(RouteError::Failed(reason)) => kit::fail(window, cx, reason),
        }
    }

    /// 用户在「换服务商」的确认框里点了确认：对话还停在弹出确认时的那个、也没有在忙，才替他确认新的接收方并发出去；
    /// 确认框开着的时候对话换了或者又忙起来，就什么也不做（不能把别的会话的历史发给没确认过的接收方）。
    fn send_confirmed(
        &mut self,
        session: &str,
        text: String,
        flip: bool,
        choice: Choice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ready = {
            let m = self.model.read(cx);
            m.selected() == Some(session) && !m.current_busy()
        };
        if !ready {
            return;
        }
        if let Err(e) = self.model.read(cx).core.harness.confirm_model_recipient(session, &choice.model) {
            return kit::fail(window, cx, e.to_string());
        }
        self.dispatch(text, flip, Some(choice), window, cx);
    }

    /// 把没发出去的文字还给输入框：输入框里已经有字，就接在它们前面（先发的在前），不覆盖。
    pub(crate) fn restore(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let current = self.input.read(cx).value().to_string();
        let merged = if current.trim().is_empty() { text } else { format!("{text}\n\n{current}") };
        self.input.update(cx, |input, cx| input.set_value(merged, window, cx));
        self.focus(window, cx);
    }

    /// 用一条消息的正文与附件替换当前输入框草稿（「编辑并重发」、队列撤回修改）。
    fn fill_draft(
        &mut self,
        text: String,
        files: Vec<ComposerFileDraft>,
        images: Vec<ComposerImageDraft>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.attachments.clear();
        self.dismissed_tool_gap = None;
        for file in files {
            let parsed = djg_plugins::file_parse::ParsedFile {
                name: file.name,
                kind: file.kind,
                text: file.text,
                truncated: false,
            };
            if let Err(e) = self.push_file(parsed, file.source_path) {
                log::warn!("恢复文件附件失败：{e}");
            }
        }
        for image in images {
            let format = detect_image_format(&image.bytes, image.name.as_deref().map(Path::new)).or(
                match image.media_type.as_str() {
                    "image/png" => Some(ImageFormat::Png),
                    "image/jpeg" => Some(ImageFormat::Jpeg),
                    "image/gif" => Some(ImageFormat::Gif),
                    "image/webp" => Some(ImageFormat::Webp),
                    _ => None,
                },
            );
            let Some(format) = format else {
                log::warn!("恢复图片附件失败：不支持的图片格式 {}", image.media_type);
                continue;
            };
            if let Err(e) = self.push_image(format, image.bytes, image.name) {
                log::warn!("恢复图片附件失败：{e}");
            }
        }
        self.input.update(cx, |input, cx| input.set_value(text, window, cx));
        self.focus(window, cx);
        cx.notify();
    }

    /// 把排着队的一条撤回输入框里接着改。
    fn take_back(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        // unqueue 只返回文字，先取出完整项以便恢复文件、图片附件或 `/sleep` 指令
        let queued = self.model.read(cx).queued().into_iter().find(|q| q.id == id);
        if let Some(text) = self.model.update(cx, |m, cx| m.unqueue(id, window, cx)) {
            if let Some(q) = queued
                && q.sleep.is_none()
            {
                let (body, files, images) = crate::rows::composer_draft_from_parts(&q.parts);
                self.fill_draft(body, files, images, window, cx);
            } else {
                self.restore(text, window, cx);
            }
        }
    }

    /// 斜杠命令。返回处理结果（清空输入 / 保留输入 / 非内置命令）。
    fn run_command(&mut self, text: &str, flip: bool, window: &mut Window, cx: &mut Context<Self>) -> CommandResult {
        let model = self.model.clone();
        let word = text.split_whitespace().next().unwrap_or("");
        match word {
            "/btw" => {
                let question = text.strip_prefix("/btw").unwrap_or_default().trim().to_string();
                // 仅复用与当前会话、项目身份和模型接收方完全一致且空闲的旁白标签；任意一项变化时默认新建标签，
                // 绝不把其他会话/项目的上下文快照或历史问答静默发往当前模型。
                let candidate_ids = model.read(cx).side_question_tab_ids();
                let reusable_id = candidate_ids.into_iter().find(|&tid| {
                    let Some(view) = crate::workbench::existing_side_question_view(tid, cx) else {
                        return false;
                    };
                    let m = model.read(cx);
                    view.read(cx).matches_current_scope(m)
                });
                let tab_id = match reusable_id {
                    Some(tid) => {
                        model.update(cx, |m, cx| m.focus_side_question_tab(tid, cx));
                        tid
                    }
                    None => model.update(cx, |m, cx| m.open_side_question_tab(cx)),
                };
                let sq = crate::workbench::side_question_view(&model, tab_id, window, cx);
                let accepted = sq.update(cx, |view, cx| view.ask_btw(question.clone(), window, cx));
                if !accepted {
                    // 当前旁白标签正忙，另开一个新旁白标签并行回答，绝不阻塞
                    let new_id = model.update(cx, |m, cx| m.open_side_question_tab(cx));
                    let sq2 = crate::workbench::side_question_view(&model, new_id, window, cx);
                    sq2.update(cx, |view, cx| {
                        let _ = view.ask_btw(question, window, cx);
                    });
                }
                return CommandResult::HandledClear;
            }
            "/tools" => {
                let arg = text.strip_prefix("/tools").unwrap_or_default().trim();
                if arg.is_empty() {
                    let cur = model.read(cx).current_tool_mode();
                    kit::info(
                        window,
                        cx,
                        ::djg_l10n::t!(
                            "当前工具模式：{label}。可用 /tools full（完整）、/tools code（纯编程，无浏览器）、/tools minimal（极简 Pi 4 工具）、/tools chat（纯对话无工具）。";
                            label: cur.label()
                        ),
                    );
                } else if let Some(next) = djg_core::ToolMode::parse(arg) {
                    model.update(cx, |m, cx| m.set_tool_mode(next, cx));
                    self.dismissed_tool_gap = None;
                    kit::ok(window, cx, ::djg_l10n::t!("已切换工具模式为「{label}」"; label: next.label()));
                } else {
                    kit::warn(
                        window,
                        cx,
                        ::djg_l10n::t!("未知的工具模式「{s}」，可选 full | code | minimal | chat"; s: arg),
                    );
                    return CommandResult::HandledKeep;
                }
            }
            "/pi" => {
                let next = djg_core::ToolMode::Minimal;
                model.update(cx, |m, cx| m.set_tool_mode(next, cx));
                self.dismissed_tool_gap = None;
                kit::ok(window, cx, ::djg_l10n::t!("已切换工具模式为「{label}」"; label: next.label()));
            }
            "/chat" => {
                let next = djg_core::ToolMode::Chat;
                model.update(cx, |m, cx| m.set_tool_mode(next, cx));
                self.dismissed_tool_gap = None;
                kit::ok(window, cx, ::djg_l10n::t!("已切换工具模式为「{label}」"; label: next.label()));
            }
            "/sleep" => {
                let arg = text.strip_prefix("/sleep").unwrap_or_default().trim();
                match djg_core::sleep::parse_sleep(arg, chrono::Local::now()) {
                    Ok(parsed) => match model.update(cx, |m, cx| m.send_sleep(parsed.spec, parsed.raw, flip, cx)) {
                        Ok(()) => return CommandResult::HandledClear,
                        Err(e) => {
                            kit::fail(window, cx, e);
                            return CommandResult::HandledKeep;
                        }
                    },
                    Err(e) => {
                        kit::warn(window, cx, e);
                        return CommandResult::HandledKeep;
                    }
                }
            }
            "/compact" => {
                let result = model.update(cx, |m, cx| match m.selected().map(str::to_string) {
                    Some(id) => {
                        let focus = text.strip_prefix("/compact").unwrap_or_default().trim();
                        if focus.is_empty() {
                            m.compact(&id, cx)
                        } else {
                            m.core.harness.compact_with_focus(&id, focus, focus == "--local").map_err(|e| e.to_string())
                        }
                    }
                    None => Err(::djg_l10n::t!("还没有会话可以压缩").to_string()),
                });
                if let Err(e) = result {
                    kit::warn(window, cx, e);
                }
            }
            "/new" => model.update(cx, |m, cx| m.new_chat(cx)),
            "/temporary" => {
                if let Err(e) = model.update(cx, |m, cx| {
                    m.new_chat(cx);
                    m.set_chat_memory(Some(djg_core::memory::MemoryMode::Off), cx)
                }) {
                    kit::warn(window, cx, e);
                }
            }
            "/memory" => {
                use djg_core::memory::MemoryMode;
                let mode = match text.split_whitespace().nth(1) {
                    Some("off") => Some(MemoryMode::Off),
                    Some("read") => Some(MemoryMode::ReadOnly),
                    Some("inherit") => None,
                    _ => {
                        kit::info(
                            window,
                            cx,
                            ::djg_l10n::t!(
                                "使用 /memory off 关闭、/memory read 只读、/memory inherit 继承。历史中已出现的内容仍可能随请求发送。"
                            ),
                        );
                        return CommandResult::HandledClear;
                    }
                };
                if let Err(e) = model.update(cx, |m, cx| m.set_chat_memory(mode, cx)) {
                    kit::warn(window, cx, e);
                }
            }
            "/stop" => model.update(cx, |m, cx| m.interrupt(cx)),
            "/plan" => model.update(cx, |m, cx| m.set_mode(PermissionMode::Plan, cx)),
            "/ask" => model.update(cx, |m, cx| m.set_mode(PermissionMode::Ask, cx)),
            "/auto-edit" => model.update(cx, |m, cx| m.set_mode(PermissionMode::AutoEdit, cx)),
            "/auto" => model.update(cx, |m, cx| m.set_mode(PermissionMode::Auto, cx)),
            "/help" => kit::info(
                window,
                cx,
                ::djg_l10n::t!(
                    "/btw 旁白提问 · /tools 工具模式（/pi 极简 · /chat 纯对话） · /sleep 延迟等待 · /compact 压缩上下文 · /new 新对话 · /stop 停止 · /plan /ask /auto-edit /auto 切换权限模式"
                ),
            ),
            _ => return CommandResult::NotACommand,
        }
        CommandResult::HandledClear
    }
}

// ---- 选择器 -----------------------------------------------------------------------------------

fn mode_icon(mode: PermissionMode) -> IconName {
    match mode {
        PermissionMode::Plan => IconName::ListChecks,
        PermissionMode::Ask => IconName::ShieldCheck,
        PermissionMode::AutoEdit => IconName::FilePen,
        PermissionMode::Auto => IconName::Zap,
    }
}

/// 菜单里的一项：名字加一行灰色说明。
pub(crate) fn described(label: &'static str, description: &'static str, checked: bool, cx: &App) -> PopupMenuItem {
    let muted = cx.theme().muted_foreground;
    PopupMenuItem::element(move |_, _| {
        v_flex()
            .py_0p5()
            .child(div().text_sm().child(label))
            .child(div().text_xs().text_color(muted).child(description))
    })
    .checked(checked)
}

fn mode_picker(model: &Entity<Model>, current: PermissionMode, compact: bool) -> impl IntoElement {
    let model = model.clone();
    let button = Button::new("pick-mode").ghost().small().icon(mode_icon(current));
    // 窄的时候只剩图标（每种模式的图标不一样；只有图标的按钮放不下下拉的小箭头），名字放进提示里
    let button = if compact {
        button.tooltip(current.label())
    } else {
        button.label(current.label()).tooltip(::djg_l10n::t!("权限模式：决定哪些操作要先问你")).dropdown_caret(true)
    };
    button.dropdown_menu(move |menu, _, cx| {
        // 每项左边已经是模式图标了，「当前是哪个」的对勾放右边
        let mut menu = menu.min_w(px(280.)).check_side(Side::Right);
        for mode in PermissionMode::ALL {
            let model = model.clone();
            menu = menu.item(
                described(mode.label(), mode.description(), mode == current, cx)
                    .icon(mode_icon(mode))
                    .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_mode(mode, cx))),
            );
        }
        menu
    })
}

fn sandbox_picker(model: &Entity<Model>, current: SandboxMode, available: bool) -> impl IntoElement {
    let model = model.clone();
    let icon = match current {
        SandboxMode::ReadOnly => IconName::Lock,
        SandboxMode::WorkspaceWrite => IconName::Box,
        SandboxMode::DangerFullAccess => IconName::ShieldAlert,
    };
    let tip = if available {
        ::djg_l10n::t!("命令沙箱：{}", current.label())
    } else {
        ::djg_l10n::t!("这个系统上没有可用的命令沙箱").to_string()
    };
    let btn = Button::new("pick-sandbox").ghost().small().icon(icon).tooltip(tip);
    if !available {
        return btn.disabled(true).into_any_element();
    }
    btn.dropdown_menu(move |menu, _, cx| {
        let mut menu = menu.min_w(px(260.));
        for mode in SandboxMode::ALL {
            let model = model.clone();
            menu = menu.item(
                described(mode.label(), mode.description(), mode == current, cx)
                    .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_sandbox(mode, cx))),
            );
        }
        menu
    })
    .into_any_element()
}

fn tool_mode_icon(mode: djg_core::ToolMode) -> IconName {
    match mode {
        djg_core::ToolMode::Full => IconName::Sparkles,
        djg_core::ToolMode::Code => IconName::FileText,
        djg_core::ToolMode::Minimal => IconName::Zap,
        djg_core::ToolMode::Chat => IconName::MessageSquare,
    }
}

fn tool_mode_picker(model: &Entity<Model>, current: djg_core::ToolMode, compact: bool) -> impl IntoElement {
    let model = model.clone();
    let trimmed = current != djg_core::ToolMode::Full;
    let button = Button::new("pick-tool-mode").ghost().small().icon(tool_mode_icon(current)).selected(trimmed);
    let tip = ::djg_l10n::t!("工具模式：{} — {}", current.label(), current.description());
    // 非完整模式时优先展示短标签并高亮状态，提醒当前处于精简省 Token 模式
    let button = if compact && !trimmed {
        button.tooltip(tip)
    } else {
        button.label(current.short_label()).tooltip(tip).dropdown_caret(true)
    };
    button.dropdown_menu(move |menu, _, cx| {
        let mut menu = menu.min_w(px(300.)).check_side(Side::Right);
        for mode in djg_core::ToolMode::ALL {
            let model = model.clone();
            menu = menu.item(
                described(mode.label(), mode.description(), mode == current, cx)
                    .icon(tool_mode_icon(mode))
                    .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_tool_mode(mode, cx))),
            );
        }
        // 已安装的工作流可以直接切换；新插件先去中心审阅。
        if let Some(center) = model.read(cx).core.community.clone() {
            use djg_plugins::community::{Action, Kind};
            let state = center.snapshot();
            menu = menu.separator();
            let installed = state.installed.iter().filter(|i| i.package.kind == Kind::Harness);
            let active = state.active();
            let builtin = installed.clone().next().map(|_| {
                (::djg_l10n::t!("主版本"), active.is_none(), Action::Disable, active.map_or("", |p| p.id.as_str()))
            });
            for (name, checked, action, id) in builtin
                .into_iter()
                .chain(installed.map(|i| (i.package.name.as_str(), i.enabled, Action::Enable, i.package.id.as_str())))
            {
                let center = center.clone();
                let id = id.to_owned();
                let shown = state.clone();
                let model = model.clone();
                let name = state
                    .local(&id)
                    .and_then(|i| i.package.upstream.as_ref())
                    .map_or_else(|| name.to_string(), |u| format!("{name} {}", u.version()));
                let label = ::djg_l10n::t!("本机工作流 · {}", name);
                menu = menu.item(PopupMenuItem::new(label).checked(checked).on_click(move |_, window, cx| {
                    if checked {
                        return;
                    }
                    let handle = window.window_handle();
                    let (center, shown, id, model) = (center.clone(), shown.clone(), id.clone(), model.clone());
                    cx.spawn(async move |cx| {
                        let result =
                            cx.background_executor().spawn(async move { center.apply(&shown, action, &id) }).await;
                        let _ = handle.update(cx, |_, window, cx| match result {
                            Ok(()) => {
                                model.update(cx, |m, cx| m.config_changed(cx));
                                kit::ok(window, cx, ::djg_l10n::t!("已保存，从下一轮开始生效。"));
                            }
                            Err(e) => kit::fail(window, cx, e),
                        });
                    })
                    .detach();
                }));
            }
            let model = model.clone();
            menu = menu.item(PopupMenuItem::new(::djg_l10n::t!("插件中心")).icon(IconName::Blocks).on_click(
                move |_, _, cx| {
                    model.update(cx, |m, cx| m.show_settings_tab(crate::settings::SettingsTab::Community, cx))
                },
            ));
        }
        menu
    })
}

/// 当前选中的模型的显示名。
pub(crate) fn model_label(model: &Entity<Model>, current: &Option<ModelRef>, cx: &App) -> String {
    let Some(current) = current else { return ::djg_l10n::t!("选择模型").to_string() };
    model
        .read(cx)
        .provider(&current.provider)
        .and_then(|p| p.model(&current.model).map(|info| info.display_name().to_string()))
        .unwrap_or_else(|| current.model.clone())
}

struct MessageTooltip {
    text: String,
    files: Vec<String>,
    images: usize,
    model_name: Option<String>,
}

impl Render for MessageTooltip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let has_body = !self.text.is_empty() || !self.files.is_empty() || self.images > 0;
        v_flex()
            .max_w(px(400.))
            .px_2p5()
            .py_2()
            .gap_1p5()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.popover_foreground)
            .shadow_md()
            .when(!self.files.is_empty(), |this| {
                let names = self.files.join(", ");
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(::djg_l10n::t!("附带文件：{names}"; names: names)),
                )
            })
            .when(!self.text.is_empty(), |this| {
                this.child(div().text_xs().line_height(relative(1.5)).whitespace_normal().child(self.text.clone()))
            })
            .when(self.images > 0, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(::djg_l10n::t!("附带 {images} 张图片"; images: self.images)),
                )
            })
            .when_some(self.model_name.clone(), |this, name| {
                this.child(
                    h_flex()
                        .when(has_body, |row| row.pt_1p5().border_t_1().border_color(theme.border.opacity(0.6)))
                        .gap_1()
                        .items_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(Icon::new(IconName::Sparkles).size_3())
                        .child(format!("{} · {name}", ::djg_l10n::t!("模型"))),
                )
            })
    }
}

/// 悬停在消息上时显示完整内容、附带文件与对应的模型。
pub(crate) fn message_tooltip(
    text: String,
    files: Vec<String>,
    images: usize,
    model_name: Option<String>,
    cx: &mut App,
) -> AnyView {
    cx.new(|_| MessageTooltip { text, files, images, model_name }).into()
}

/// 模型选择：点开后有搜索框，输入关键字只留名字匹配的模型。向上展开（输入区在窗口底部）。
/// `problem` 不空，是这个项目选定的模型现在用不了：按钮上换成警告图标，悬停说明原因。
fn model_picker(
    model: &Entity<Model>,
    current: Option<ModelRef>,
    label: String,
    problem: Option<String>,
) -> impl IntoElement {
    let has_problem = problem.is_some();
    let tip = problem.unwrap_or_else(|| format!("{} · {label}", ::djg_l10n::t!("模型")));
    let trigger = Button::new("pick-model")
        .ghost()
        .small()
        .icon(if has_problem { IconName::TriangleAlert } else { IconName::Sparkles })
        .label(label)
        .tooltip(tip)
        .dropdown_caret(true);
    let on_pick = {
        let model = model.clone();
        move |choice: Option<ModelRef>, window: &mut Window, cx: &mut App| {
            let Some(choice) = choice else { return };
            let m = model.read(cx);
            let selected = m.selected().map(str::to_owned);
            let switching_provider =
                selected.as_ref().is_some_and(|id| m.core.harness.needs_model_recipient_confirmation(id, &choice));
            // 切换接收方之前，把这个项目的记忆也列出来：它们会一起发给新的服务商
            let message =
                selected.as_ref().filter(|_| switching_provider).map(|id| switch_warning(m, id, &choice)).or_else(
                    || {
                        let provider = m.core.harness.provider(&choice.provider)?;
                        if provider.local
                            || selected.is_some()
                            || m.current_model().is_some_and(|model| model.provider == choice.provider)
                            || m.chat_memory_mode() == Some(djg_core::memory::MemoryMode::Off)
                        {
                            return None;
                        }
                        let h = &m.core.harness;
                        let project = h
                            .project_memory()
                            .is_some_and(|source| source.permits_recipient(&m.workspace, &provider))
                            .then(|| crate::memory_manager::handover(h, &m.workspace))
                            .flatten();
                        let personal = h.global_memory_prompt(&m.workspace, &provider);
                        let lead = ::djg_l10n::t!("此模型会接收新对话的记忆。可用 /memory off 在这个对话中禁用。");
                        (project.is_some() || !personal.is_empty())
                            .then(|| [lead.to_owned(), project.unwrap_or_default(), personal].join("\n\n"))
                    },
                );
            let model = model.clone();
            let apply = move |window: &mut Window, cx: &mut App| {
                if model.read(cx).selected() != selected.as_deref() {
                    return;
                }
                if switching_provider
                    && let Some(id) = selected.as_ref()
                    && let Err(e) = model.read(cx).core.harness.confirm_model_recipient(id, &choice)
                {
                    kit::fail(window, cx, e.to_string());
                    return;
                }
                model.update(cx, |m, cx| m.pick_model(choice.clone(), cx));
            };
            if let Some(message) = message {
                kit::confirm(
                    window,
                    cx,
                    ::djg_l10n::t!("切换模型服务商？"),
                    message,
                    ::djg_l10n::t!("带历史继续"),
                    false,
                    apply,
                );
            } else {
                apply(window, cx);
            }
        }
    };
    ModelPicker::new("model-picker", model, trigger, current, on_pick).ready_only().anchor(Anchor::BottomLeft)
}

/// 换到另一个接收方之前给用户看的说明：已有的对话、文件内容、命令输出和近期截图可能发给新服务商；
/// 这个项目的记忆（有的话）也一起发，一并列出来。
pub(crate) fn switch_warning(m: &Model, session: &str, target: &ModelRef) -> String {
    let warning = ::djg_l10n::t!(
        "继续使用当前会话时，已有对话、文件内容、命令输出和近期截图可能发给新服务商。如需从空白开始，请取消并新建对话。"
    );
    let memory = m
        .core
        .harness
        .session(session)
        .ok()
        .and_then(|session| crate::memory_manager::handover_for(&m.core.harness, &session.meta(), target));
    match memory {
        Some(memory) => format!("{warning}\n\n{memory}"),
        None => warning.to_string(),
    }
}

fn effort_picker(model: &Entity<Model>, current: ReasoningEffort, compact: bool) -> impl IntoElement {
    let model = model.clone();
    let button = Button::new("pick-effort").ghost().small().icon(IconName::Brain).dropdown_caret(true);
    // 窄的时候去掉「思考：」二字，只留强度
    let button = if compact {
        button.label(current.short_label()).tooltip(current.label())
    } else {
        button.label(current.label()).tooltip(::djg_l10n::t!("思考强度"))
    };
    button.dropdown_menu(move |menu, _, cx| {
        let mut menu = menu.min_w(px(160.));
        let efforts: Vec<ReasoningEffort> = {
            let m = model.read(cx);
            m.current_model()
                .and_then(|r| {
                    let p = m.core.harness.provider(&r.provider)?;
                    let info = p.models.iter().find(|info| info.id == r.model)?;
                    (!info.reasoning_efforts.is_empty()).then(|| info.reasoning_efforts.clone())
                })
                .unwrap_or_else(|| ReasoningEffort::ALL.to_vec())
        };
        for effort in efforts {
            let model = model.clone();
            menu = menu.item(
                PopupMenuItem::new(effort.label())
                    .checked(effort == current)
                    .on_click(move |_, _, cx| model.update(cx, |m, cx| m.set_effort(effort, cx))),
            );
        }
        menu
    })
}

// ---- 排队 -------------------------------------------------------------------------------------

/// 让这一条临时换一种连续发送方式的键：⌘↵（别的系统是 Ctrl+↵）。
pub const SECONDARY_ENTER: &str = if cfg!(target_os = "macos") { "⌘↵" } else { "Ctrl+↵" };

fn send_icon(mode: SendMode) -> IconName {
    match mode {
        SendMode::Queue => IconName::ListPlus,
        SendMode::Interrupt => IconName::Zap,
    }
}

#[derive(Clone)]
struct QueueDrag {
    session: String,
    id: u64,
    index: usize,
    label: SharedString,
}

impl Render for QueueDrag {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        h_flex()
            .max_w(px(300.))
            .px_3()
            .py_1()
            .bg(theme.background)
            .rounded(px(6.))
            .shadow_md()
            .border_1()
            .border_color(theme.border)
            .text_sm()
            .text_color(theme.foreground)
            .child(div().truncate().child(self.label.clone()))
    }
}

/// 输入框上方：还排着队、没轮到处理的消息。每条可以撤回来改、改成立即发送，或者删掉。
fn queue_strip(
    queued: &[QueuedMessage],
    this: &Entity<Composer>,
    model: &Entity<Model>,
    cx: &App,
) -> impl IntoElement + use<> {
    let (muted, hover, border) = {
        let theme = cx.theme();
        (theme.muted_foreground, theme.muted.opacity(0.5), theme.border)
    };
    let primary = cx.theme().primary;
    let session = model.read(cx).selected().unwrap_or_default().to_owned();
    let paused = model.read(cx).core.harness.queue_paused(&session);
    let rows = queued.iter().enumerate().map(|(index, q)| {
        let id = q.id;
        let is_sleep = q.sleep.is_some();
        let text = q.text();
        let (attached_files, body_text) = djg_core::extract_attached_files(&text);
        let tip_files: Vec<String> = attached_files.iter().map(|f| f.name.clone()).collect();
        let images = q.parts.iter().filter(|p| matches!(p, Part::Image { .. })).count();
        let bound_model = if is_sleep { None } else { q.model.clone().or_else(|| model.read(cx).current_model()) };
        let bound_label = bound_model.as_ref().map(|_| model_label(model, &bound_model, cx));
        let shown = if let Some(sleep) = &q.sleep {
            let label =
                if sleep.raw.is_empty() { sleep.spec.short_label(chrono::Local::now()) } else { sleep.raw.clone() };
            ::djg_l10n::t!("延迟等待：{label}"; label: label)
        } else {
            let mut lines = body_text.lines().map(str::trim).filter(|l| !l.is_empty());
            let first = lines.next().unwrap_or_default().to_string();
            if !first.is_empty() {
                if lines.next().is_some() { format!("{first} …") } else { first }
            } else if !tip_files.is_empty() {
                tip_files.join(", ")
            } else {
                String::new()
            }
        };
        let tip_text = if is_sleep { shown.clone() } else { body_text };
        let tip_model = bound_label.clone();

        let edit = {
            let this = this.clone();
            Button::new(SharedString::from(format!("queued-edit-{id}")))
                .ghost()
                .xsmall()
                .icon(IconName::Pencil)
                .tooltip(::djg_l10n::t!("撤回，放回输入框里修改"))
                .on_click(move |_, window, cx| this.update(cx, |this, cx| this.take_back(id, window, cx)))
        };
        let now = {
            let model = model.clone();
            Button::new(SharedString::from(format!("queued-now-{id}")))
                .ghost()
                .xsmall()
                .icon(IconName::Zap)
                .tooltip(::djg_l10n::t!("立即发送：停下当前任务，先处理这一条"))
                .on_click(move |_, window, cx| model.update(cx, |m, cx| m.start_queued(Some(id), window, cx)))
        };
        let remove = {
            let model = model.clone();
            Button::new(SharedString::from(format!("queued-remove-{id}")))
                .ghost()
                .xsmall()
                .icon(IconName::X)
                .tooltip(::djg_l10n::t!("不发了"))
                .on_click(move |_, window, cx| {
                    model.update(cx, |m, cx| {
                        m.unqueue(id, window, cx);
                    })
                })
        };

        let drop_model = model.clone();
        let source = session.clone();
        let drag = QueueDrag { session: source.clone(), id, index, label: shown.clone().into() };
        h_flex()
            .id(SharedString::from(format!("queued-{id}")))
            .flex_shrink_0()
            .drag_over::<QueueDrag>(move |s, item, _, _| {
                if source != item.session || item.id == id {
                    s
                } else if item.index > index {
                    s.border_t_2().border_color(primary)
                } else {
                    s.border_b_2().border_color(primary)
                }
            })
            .on_drop(move |item: &QueueDrag, window, cx| {
                drop_model.update(cx, |m, cx| {
                    if m.selected() != Some(item.session.as_str()) {
                        return;
                    }
                    if let Err(e) = m.core.harness.reorder_queued(&item.session, item.id, id) {
                        kit::fail(window, cx, e.to_string());
                    }
                    cx.notify();
                });
            })
            .w_full()
            .h(px(26.))
            .gap_1p5()
            .pl_1()
            .pr_0p5()
            .items_center()
            .rounded(px(6.))
            .hover(move |style| style.bg(hover))
            .child(
                h_flex()
                    .id(SharedString::from(format!("queue-drag-{id}")))
                    .flex_1()
                    .min_w_0()
                    .gap_1p5()
                    .when(queued.len() > 1, |row| {
                        row.cursor_grab().on_drag(drag, |item, _, _, cx| cx.new(|_| item.clone()))
                    })
                    .tooltip(move |_, cx| {
                        message_tooltip(tip_text.clone(), tip_files.clone(), images, tip_model.clone(), cx)
                    })
                    .child(div().text_xs().text_color(muted).child(if queued.len() > 1 {
                        format!("⠿  {}", index + 1)
                    } else {
                        "1".into()
                    }))
                    .when(is_sleep, |row| row.child(Icon::new(IconName::Timer).size_3p5().text_color(primary)))
                    .child(div().flex_1().min_w_0().truncate().text_sm().child(shown))
                    .when_some(bound_label, |row, name| {
                        row.child(
                            div().flex_shrink_0().max_w(px(140.)).truncate().text_xs().text_color(muted).child(name),
                        )
                    }),
            )
            .child(h_flex().flex_shrink_0().gap_0p5().child(edit).child(now).child(remove))
    });

    v_flex()
        .w_full()
        .px_2()
        .pt_2()
        .pb_1()
        .gap_0p5()
        .border_b_1()
        .border_color(border)
        .child(
            h_flex()
                .px_1()
                .gap_1p5()
                .text_xs()
                .text_color(muted)
                .child(::djg_l10n::t!("排队中 · {} 条", queued.len()))
                .when(queued.len() > 1, |row| row.child(::djg_l10n::t!("拖动可排序")))
                .when(!paused, |row| row.child(::djg_l10n::t!("当前任务做完后依次处理")))
                .when(paused, |row| {
                    let model = model.clone();
                    row.child(
                        Button::new("resume-queue")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Play)
                            .label(::djg_l10n::t!("继续队列"))
                            .on_click(move |_, window, cx| model.update(cx, |m, cx| m.start_queued(None, window, cx))),
                    )
                }),
        )
        .child(v_flex().id("queued-rows").max_h(px(26. * 5.)).overflow_y_scroll().children(rows))
}

// ---- 渲染 -------------------------------------------------------------------------------------

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.clone();
        let (
            busy,
            sleeping,
            mode,
            sandbox,
            tool_mode,
            effort,
            current_model,
            sandbox_ok,
            send_mode,
            queued,
            model_problem,
            is_work,
        ) = {
            let m = self.model.read(cx);
            let status = m.current_status();
            let sleeping = status == djg_core::AgentStatus::Sleeping;
            (
                m.current_busy(),
                sleeping,
                m.current_mode(),
                m.current_sandbox(),
                m.current_tool_mode(),
                m.current_effort(),
                m.current_model(),
                m.core.harness.sandbox().available(),
                if sleeping { SendMode::Queue } else { m.send_mode() },
                m.queued(),
                m.draft_problem().map(ToString::to_string),
                m.is_work_mode(),
            )
        };
        if let Some((dismissed_mode, _)) = self.dismissed_tool_gap
            && (dismissed_mode != tool_mode || self.input.read(cx).value().trim().is_empty())
        {
            self.dismissed_tool_gap = None;
        }
        // 任务路由：配了规则才有任务类型按钮；标了任务类型就有预览；上一轮因服务商出了问题就问要不要换一家
        let (kinds, marked, preview, retry) = {
            let m = self.model.read(cx);
            let session = m.selected().map(str::to_owned);
            let retry = session
                .as_deref()
                .and_then(|id| m.core.harness.retry_hint(id).map(|hint| (id.to_owned(), hint)))
                .filter(|_| !busy);
            (m.routable_kinds(), m.route_marked(), m.route_preview(), retry)
        };
        let label = model_label(&model, &current_model, cx);
        // 对话区被拖窄了：模式和思考强度收成图标，别把右边的按钮挤出去
        let compact = crate::shell::chat_width(window, self.model.read(cx)) < COMPACT_BELOW;
        let focused = self.input.focus_handle(cx).contains_focused(window, cx);
        let progress_strip = crate::progress::strip(&model, window, cx);
        let theme = cx.theme();
        let dark = theme.is_dark();

        let stop = busy.then(|| {
            let model = model.clone();
            Button::new("stop")
                .small()
                .outline()
                .icon(IconName::CircleStop)
                .label(::djg_l10n::t!("停止"))
                .on_click(move |_, _, cx| model.update(cx, |m, cx| m.interrupt(cx)))
        });
        // 助手忙着时，发送键写明这一条会怎么处理（排队 / 打断）；⌘↵ 或按住 ⌘ 点它，这一条用另一种
        let send = {
            let this = cx.entity();
            let button = Button::new("send").small().primary();
            let button = if busy {
                let other = send_mode.other();
                let label = if sleeping { ::djg_l10n::t!("等待后发送") } else { send_mode.label() };
                button.icon(send_icon(send_mode)).label(label).tooltip(
                    ::djg_l10n::t!("{}：{}\n{SECONDARY_ENTER} 这一条改为{}：{}",
                    send_mode.label(),
                    send_mode.description(),
                    other.label(),
                    other.description()
                ; SECONDARY_ENTER: SECONDARY_ENTER),
                )
            } else {
                button.icon(IconName::ArrowUp).tooltip(::djg_l10n::t!("发送"))
            };
            button.on_click(move |event, window, cx| {
                let flip = event.modifiers().secondary(cx);
                this.update(cx, |this, cx| this.submit(flip, window, cx))
            })
        };
        let queue = (!queued.is_empty()).then(|| queue_strip(&queued, &cx.entity(), &model, cx));
        let retry = retry.map(|(id, hint)| crate::routing_bar::retry_strip(&model, &id, &hint, cx));
        let route = preview.map(|preview| crate::routing_bar::preview_strip(&model, &preview, cx));
        // 独立工作目录：新对话在能用的项目里才有开关（开着时一直显示，方便关掉）；开着或已经在里面时有提示条
        let (worktree_chip, worktree_on) = {
            let m = self.model.read(cx);
            (m.worktree_offer().is_some() || m.draft.worktree, m.draft.worktree)
        };
        let worktree = crate::worktree_dialog::strip(&model, cx);

        let primary = theme.primary;
        let attach_btn = {
            let this = cx.entity();
            Button::new("attach-image")
                .ghost()
                .small()
                .icon(IconName::Plus)
                .tooltip(::djg_l10n::t!("添加图片或文件"))
                .on_click(move |_, window, cx| this.update(cx, |this, cx| this.pick_images(window, cx)))
        };

        v_flex()
            .key_context("Composer")
            .w_full()
            .max_w(px(COLUMN))
            .rounded(px(16.))
            .border_1()
            .border_color(if focused { theme.ring } else { theme.border })
            .bg(theme.background)
            .when(!dark, |this| this.shadow_sm())
            .drag_over::<ExternalPaths>(move |s, _, _, _| s.border_color(primary))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| this.drop_paths(paths, window, cx)))
            .capture_action(cx.listener(|this, _: &Paste, window, cx| this.handle_paste(window, cx)))
            // 点输入框周围的空白处也算点进输入框
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    // 外层（Shell）点一下会把焦点拿走，这里先拦住
                    window.prevent_default();
                    this.input.update(cx, |input, cx| input.focus(window, cx));
                }),
            )
            .children(progress_strip)
            .children(retry)
            .children(route)
            .children(worktree)
            .children(queue)
            .children(self.tool_mode_suggestion_strip(tool_mode, is_work, cx))
            .children(self.completion_strip(cx))
            .children(self.attachment_strip(cx))
            .child(div().px_3().pt_2p5().pb_1().child(Textarea::new(&self.input).appearance(false).bordered(false)))
            .child(
                h_flex()
                    .pl_2()
                    .pr_3()
                    .pb_2()
                    .gap_0p5()
                    .items_end()
                    // 窗口窄的时候左边控制区自动折行，右边的发送按钮始终固定在右下角
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .flex_wrap()
                            .gap_0p5()
                            .items_center()
                            .child(attach_btn)
                            .child(mode_picker(&model, mode, compact))
                            .when(!is_work, |row| row.child(sandbox_picker(&model, sandbox, sandbox_ok)))
                            .child(tool_mode_picker(&model, tool_mode, compact))
                            .child(crate::capability::button(&model, window, cx))
                            .when(!is_work && worktree_chip, |row| {
                                row.child(crate::worktree_dialog::chip(&model, worktree_on, compact))
                            })
                            .when(!is_work && !kinds.is_empty(), |row| {
                                row.child(crate::routing_bar::kind_picker(&model, kinds, marked, compact))
                            })
                            .child(model_picker(&model, current_model, label, model_problem))
                            .children(model.read(cx).chat_memory_mode().map(|mode| kit::note(mode.label(), cx)))
                            .child(effort_picker(&model, effort, compact)),
                    )
                    .child(h_flex().flex_shrink_0().gap_1().ml_1().children(stop).child(send)),
            )
    }
}

#[cfg(test)]
mod tests {
    use djg_core::{Choice, FailureKind, Missing, ModelRef, Outcome, Part, RouteError, RouteTrace, SendMode, TaskKind};
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    // 不能写 `use super::*`：它会把界面的 prelude 里的 `gpui::test` 一并带进来，盖掉内置的 `#[test]`
    use super::Composer;
    use crate::kit::LAST_CONFIRM;
    use crate::routing_bar::fixture::{World, flash, llama, llama2, local_provider, pro, world};
    use crate::testkit::{Repo, accept_dialog, dialog_open, draw, open, toasts};

    #[test]
    fn 多目录补全保留主目录相对路径并区分同名文件() {
        let tmp = std::env::temp_dir().join(djg_core::new_id());
        let roots = [tmp.join("app"), tmp.join("docs")];
        for dir in &roots {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("README.md"), "").unwrap();
        }
        let files = super::scan_workspace_files(&roots);
        assert_eq!(files.len(), 2);
        assert_eq!(files[0], "README.md");
        assert!(files[1].ends_with("/docs/README.md"));
        std::fs::remove_dir_all(tmp).unwrap();
    }

    fn composer(cx: &mut TestAppContext, w: &World) -> (AnyWindowHandle, Entity<Composer>) {
        let model = w.model.clone();
        let (window, view) = open(cx, move |window, cx| cx.new(|cx| Composer::new(model, window, cx)));
        cx.run_until_parked();
        draw(cx, window);
        (window, view)
    }

    fn type_text(cx: &mut TestAppContext, window: AnyWindowHandle, view: &Entity<Composer>, text: &str) {
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |v, cx| v.input.update(cx, |input, cx| input.set_value(text.to_string(), window, cx)));
        })
        .unwrap();
    }

    fn submit(cx: &mut TestAppContext, window: AnyWindowHandle, view: &Entity<Composer>) {
        cx.update_window(window, |_, window, cx| view.update(cx, |v, cx| v.submit(false, window, cx))).unwrap();
        cx.run_until_parked();
    }

    fn input(cx: &mut TestAppContext, view: &Entity<Composer>) -> String {
        view.read_with(cx, |v, cx| v.input.read(cx).value().to_string())
    }

    #[gpui_kit::test]
    fn 标了任务类型的消息按规则换模型再发并留下带规则版本的记录(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        // 新对话草稿上选的是云端模型；总结任务的规则只有本机模型
        assert_eq!(w.model.read_with(cx, |m, _| m.current_model()), Some(flash()));
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Summarize), cx));
        draw(cx, window);
        type_text(cx, window, &view, "总结一下这个项目");
        submit(cx, window, &view);

        let id = w.selected(cx).expect("a session was opened");
        let session = w.core.harness.session(&id).unwrap();
        assert_eq!(session.meta().model, Some(llama()), "the routed model, not the draft's cloud model");
        let traces = w.traces(&id);
        assert_eq!(
            traces,
            [RouteTrace { kind: TaskKind::Summarize, revision: 1, index: 0, model: llama(), skipped: Vec::new() }]
        );
        // 标记只管这一条，输入框清空了
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), None);
        assert_eq!(input(cx, &view), "");
        // 这一条发给了本机的服务商：会话记下的接收方就是它，云端服务商一个字都没收到
        w.wait_idle(&id);
        assert_eq!(session.meta().model_recipient, w.core.harness.recipient_for(Some(&llama()), None));
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn 候选都不能用时先问一句不会悄悄发出去也不会换模型(cx: &mut TestAppContext) {
        let w = world(cx);
        // 代码修改的规则里只有云端模型；把密钥删了，它缺 API Key
        w.core.config.credentials().remove("deepseek").unwrap();
        w.configure(cx, |_| {});
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Edit), cx));
        let preview = w.model.read_with(cx, |m, _| m.route_preview()).unwrap();
        match preview.outcome {
            Ok(Outcome::Blocked(blocked)) => {
                assert_eq!(blocked.rejected.len(), 1);
                assert_eq!(blocked.rejected[0].missing, [Missing::Key]);
            }
            other => panic!("expected blocked, got {other:?}"),
        }
        let (window, view) = composer(cx, &w);
        draw(cx, window);

        type_text(cx, window, &view, "改一下");
        submit(cx, window, &view);
        assert!(dialog_open(cx, window), "asks whether to send with the current model");
        assert!(w.core.harness.list_sessions().is_empty(), "nothing was sent, no session was opened");
        assert_eq!(input(cx, &view), "改一下", "the text is still there");
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), Some(TaskKind::Edit), "and so is the mark");
    }

    #[gpui_kit::test]
    fn 换了服务商的会话路由发送前要先确认没确认引擎也不会放行(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        // 先在本机服务商 ollama 上聊一轮（连不上，失败收场，但这一条已经发给了它，会话有了历史和接收方）
        w.model.update(cx, |m, cx| m.set_model(llama(), cx));
        type_text(cx, window, &view, "你好");
        submit(cx, window, &view);
        let id = w.selected(cx).unwrap();
        w.wait_idle(&id);
        let before = w.core.harness.session(&id).unwrap().messages().len();

        // 审查任务的规则第一个候选是另一个本机服务商 ollama2：接收方变了
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Review), cx));
        let choice = match w.model.read_with(cx, |m, _| m.route_preview()).unwrap().outcome {
            Ok(Outcome::Chosen(choice)) => *choice,
            other => panic!("expected a choice, got {other:?}"),
        };
        assert_eq!(choice.model, llama2());
        assert!(choice.recipient_changes);
        draw(cx, window);

        // 界面：弹出确认，什么都还没发生
        type_text(cx, window, &view, "审查一下");
        submit(cx, window, &view);
        assert!(dialog_open(cx, window));
        let session = w.core.harness.session(&id).unwrap();
        assert_eq!((session.meta().model, session.messages().len()), (Some(llama()), before));
        assert!(w.traces(&id).is_empty());

        // 引擎：不带确认的路由请求被拒绝，会话原样不动；确认之后才放行
        let refused = w.model.update(cx, |m, cx| m.send_with("审查一下".into(), false, Some(choice.clone()), cx));
        assert!(refused.is_err());
        assert_eq!((session.meta().model, session.messages().len()), (Some(llama()), before));
        w.core.harness.confirm_model_recipient(&id, &llama2()).unwrap();
        w.model.update(cx, |m, cx| m.send_with("审查一下".into(), false, Some(choice), cx)).unwrap();
        assert_eq!(session.meta().model, Some(llama2()));
        assert_eq!(w.traces(&id).len(), 1);
        w.wait_idle(&id);
    }

    #[gpui_kit::test]
    fn 换了对话或手动选了模型标记就作废(cx: &mut TestAppContext) {
        let w = world(cx);
        let (_window, _view) = composer(cx, &w);
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), Some(TaskKind::Plan));

        // 去了别的对话：标记不带过去，回来也不会复活
        let other = w.core.harness.new_session(w.dir.clone()).unwrap();
        w.model.update(cx, |m, cx| m.select(Some(other.id.clone()), cx));
        cx.run_until_parked();
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), None);
        w.model.update(cx, |m, cx| m.select(None, cx));
        cx.run_until_parked();
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), None, "it does not come back");

        // 标上之后手动选模型：这一条不再按规则选
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        w.model.update(cx, |m, cx| m.pick_model(llama2(), cx));
        assert_eq!(w.model.read_with(cx, |m, _| (m.route_marked(), m.current_model())), (None, Some(llama2())));
    }

    #[gpui_kit::test]
    fn 项目限定在本机时路由跳过云端候选项目偏好用不了时标了任务类型也不发(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        // 这个项目的偏好是本机模型
        let project = w.core.workbench.project_for(&w.dir).unwrap();
        w.core
            .workbench
            .set_project_model(&djg_plugins::workbench::models::ProjectModel {
                project_id: project,
                provider_id: "ollama".into(),
                model_id: "llama3".into(),
                reasoning_effort: None,
                context_limit: None,
                recipient: w.core.harness.recipient_for(Some(&llama()), None).unwrap(),
                updated_at: 0,
            })
            .unwrap();
        w.model.update(cx, |m, cx| m.project_model_changed(cx));
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        let choice = match w.model.read_with(cx, |m, _| m.route_preview()).unwrap().outcome {
            Ok(Outcome::Chosen(choice)) => *choice,
            other => panic!("expected a choice, got {other:?}"),
        };
        assert_eq!(choice.model, llama(), "the cloud candidate is never picked for a local-only project");
        assert_eq!(choice.skipped[0].model, pro());
        assert_eq!(choice.skipped[0].missing, [Missing::LocalOnly]);
        let (window, view) = composer(cx, &w);
        draw(cx, window);

        // 偏好里的本机服务商从设置里删了：选不出来，不能当作没有偏好悄悄去云端
        w.configure(cx, |c| {
            c.providers.shift_remove("ollama");
        });
        let preview = w.model.read_with(cx, |m, _| m.route_preview()).unwrap();
        assert!(matches!(preview.outcome, Err(RouteError::Failed(_))), "{:?}", preview.outcome);
        draw(cx, window);
        type_text(cx, window, &view, "规划一下");
        submit(cx, window, &view);
        assert!(w.core.harness.list_sessions().is_empty(), "nothing was sent");
        assert_eq!(input(cx, &view), "规划一下");
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), Some(TaskKind::Plan));
    }

    #[gpui_kit::test]
    fn 助手忙着时标了任务类型也不换模型这一条照常排队(cx: &mut TestAppContext) {
        let w = world(cx);
        // 一个只接连接、不回话的本机服务：这一轮一直在做
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        w.configure(cx, |c| {
            c.providers.insert("slow".into(), local_provider("Slow", &format!("http://127.0.0.1:{port}/v1")));
            c.agent.send_mode = SendMode::Queue;
        });
        let slow = ModelRef::new("slow", "llama3");
        let (window, view) = composer(cx, &w);
        w.model.update(cx, |m, cx| m.set_model(slow.clone(), cx));
        type_text(cx, window, &view, "先做这个");
        submit(cx, window, &view);
        let id = w.selected(cx).unwrap();
        assert!(w.core.harness.agent_status(&id).is_busy());

        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        let preview = w.model.read_with(cx, |m, _| m.route_preview()).unwrap();
        assert!(matches!(preview.outcome, Err(RouteError::Busy)), "{:?}", preview.outcome);
        draw(cx, window);
        type_text(cx, window, &view, "再做这个");
        submit(cx, window, &view);
        assert_eq!(w.core.harness.agent_queue(&id).unwrap().len(), 1, "queued as usual");
        assert_eq!(w.core.harness.session(&id).unwrap().meta().model, Some(slow), "the model was not switched");
        assert!(w.traces(&id).is_empty());
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), None);
        w.core.harness.interrupt(&id);
        w.wait_idle(&id);
    }

    #[gpui_kit::test]
    fn 服务商那边失败后提示换一家重试确认后换模型再发一条请继续(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        // 审查任务：先试 ollama2（连不上，网络错误），再试 ollama
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Review), cx));
        type_text(cx, window, &view, "审查一下");
        submit(cx, window, &view);
        let id = w.selected(cx).unwrap();
        w.wait_idle(&id);
        let session = w.core.harness.session(&id).unwrap();
        assert_eq!(session.meta().model, Some(llama2()));

        let hint = w.core.harness.retry_hint(&id).expect("a retry hint");
        assert_eq!((hint.failure, hint.trace.model.clone()), (FailureKind::Network, llama2()));
        draw(cx, window);
        // 候选里同一家服务商的不列
        let options = w.core.harness.retry_options(&id).unwrap();
        assert_eq!(options.iter().map(|c| c.model.clone()).collect::<Vec<_>>(), [llama()]);

        // 点了菜单里的候选：先弹确认，说清楚会再收一次费、历史会发给谁；确认之前什么都没变
        cx.update_window(window, |_, window, cx| crate::routing_bar::confirm_retry(&w.model, &id, llama(), window, cx))
            .unwrap();
        assert!(dialog_open(cx, window), "asks first");
        let (title, message) = LAST_CONFIRM.with(|last| last.borrow().clone()).expect("a confirmation was opened");
        assert_eq!(title, ::djg_l10n::t!("换一家服务商重试？"));
        assert_eq!(message, w.model.read_with(cx, |m, _| crate::routing_bar::retry_warning(m, &id, &llama())));
        assert!(
            message.starts_with(::djg_l10n::t!("失败的那次请求可能已经计费，换一家会再收一次费。")),
            "the double charge comes first: {message}"
        );
        assert_eq!(session.meta().model, Some(llama2()));
        assert_eq!(w.traces(&id).len(), 1);

        // 确认之后：换成这个候选，再发一条「请继续」
        accept_dialog(cx, window);
        w.wait_idle(&id);
        assert_eq!(session.meta().model, Some(llama()));
        let traces = w.traces(&id);
        assert_eq!(
            traces.iter().map(|t| (t.model.clone(), t.index)).collect::<Vec<_>>(),
            [(llama2(), 0), (llama(), 1)]
        );
        let last_user = session.messages().into_iter().rev().find(|m| m.role == djg_core::Role::User).unwrap();
        assert_eq!(last_user.text(), djg_core::routing::retry_text());
        draw(cx, window);
    }

    /// 先在本机的 ollama 上聊一轮（连不上，失败收场，但这一条已经发给了它，会话有了历史和接收方），
    /// 再标上审查任务、写好内容、发送：审查的第一个候选是另一个服务商 ollama2，弹出确认。
    fn ask_to_switch(
        cx: &mut TestAppContext,
        w: &World,
        window: AnyWindowHandle,
        view: &Entity<Composer>,
    ) -> (String, usize) {
        w.model.update(cx, |m, cx| m.set_model(llama(), cx));
        type_text(cx, window, view, "你好");
        submit(cx, window, view);
        let id = w.selected(cx).unwrap();
        w.wait_idle(&id);
        let before = w.core.harness.session(&id).unwrap().messages().len();
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Review), cx));
        draw(cx, window);
        type_text(cx, window, view, "审查一下");
        submit(cx, window, view);
        assert!(dialog_open(cx, window), "asks before sending the history to another provider");
        (id, before)
    }

    #[gpui_kit::test]
    fn 确认之后才换模型发送并记下新的接收方(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        let (id, before) = ask_to_switch(cx, &w, window, &view);
        let session = w.core.harness.session(&id).unwrap();
        assert_eq!((session.meta().model, session.messages().len()), (Some(llama()), before), "nothing yet");

        accept_dialog(cx, window);
        assert_eq!(session.meta().model, Some(llama2()), "switched to the routed model");
        assert_eq!(
            session.meta().model_recipient,
            w.core.harness.recipient_for(Some(&llama2()), None),
            "and the new recipient was confirmed"
        );
        let traces = w.traces(&id);
        assert_eq!(traces.len(), 1);
        assert_eq!((traces[0].kind, traces[0].model.clone()), (TaskKind::Review, llama2()));
        assert_eq!(session.messages().len(), before + 1, "the message went out");
        assert_eq!(input(cx, &view), "", "the box is empty again");
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), None);
        w.wait_idle(&id);
    }

    /// 按现在选中的对话重新选一遍，取出选中的结果（只用来凑一个 `Choice`）。
    fn route_choice(w: &World, cx: &mut TestAppContext, kind: TaskKind, text: &str) -> Choice {
        match w.model.read_with(cx, |m, _| m.plan_route(kind, &[Part::text(text)])) {
            Ok(Outcome::Chosen(choice)) => *choice,
            other => panic!("expected a choice, got {other:?}"),
        }
    }

    #[gpui_kit::test]
    fn 确认前换了对话这一条不发出去也不动任何会话(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        let (id, before) = ask_to_switch(cx, &w, window, &view);
        let session = w.core.harness.session(&id).unwrap();
        // 对话框开着的时候对话换到了另一个（换对话会把焦点交给输入框，确认动作到不了对话框，
        // 这里直接走点「确认」之后的那一步）
        let other = w.core.harness.new_session(w.dir.clone()).unwrap();
        w.model.update(cx, |m, cx| m.select(Some(other.id.clone()), cx));
        cx.run_until_parked();
        let choice = route_choice(&w, cx, TaskKind::Review, "审查一下");
        assert_eq!(choice.model, llama2());
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |v, cx| v.send_confirmed(&id, "审查一下".into(), false, choice, window, cx))
        })
        .unwrap();

        assert_eq!((session.meta().model, session.messages().len()), (Some(llama()), before), "the first chat");
        assert_eq!(session.meta().model_recipient, w.core.harness.recipient_for(Some(&llama()), None));
        assert!(other.messages().is_empty() && other.meta().model != Some(llama2()), "the chat it moved to");
        assert!(w.traces(&id).is_empty() && w.traces(&other.id).is_empty());
        assert_eq!(toasts(cx, window), 0, "nothing to complain about, it just does not go out");
    }

    #[gpui_kit::test]
    fn 确认前助手又忙起来了这一条不发出去也不报错(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        let (id, before) = ask_to_switch(cx, &w, window, &view);
        let session = w.core.harness.session(&id).unwrap();
        let choice = route_choice(&w, cx, TaskKind::Review, "审查一下");
        // 对话框开着的时候，助手又接了一件事（界面已经知道它在忙）
        w.model.update(cx, |m, _| m.pretend_busy(&id));
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |v, cx| v.send_confirmed(&id, "审查一下".into(), false, choice, window, cx))
        })
        .unwrap();

        assert_eq!((session.meta().model, session.messages().len()), (Some(llama()), before), "nothing was sent");
        assert_eq!(session.meta().model_recipient, w.core.harness.recipient_for(Some(&llama()), None));
        assert!(w.traces(&id).is_empty());
        assert_eq!(toasts(cx, window), 0, "it just does not go out, nothing to complain about");
    }

    #[gpui_kit::test]
    fn 选不出模型时标了任务类型的消息不发出去(cx: &mut TestAppContext) {
        let w = world(cx);
        // 项目的上下文规则里有一条这个版本不认识的类型：读不出规则，路由选不了模型，
        // 平时发消息也会在第一步就停下来，不过那样会先建好会话、存下这一条
        let project = w.core.workbench.project_for(&w.dir).unwrap();
        w.core
            .workbench
            .write(|tx| {
                tx.execute(
                    "INSERT INTO context_exclusions (exclusion_id, project_id, kind, pattern, created_at) \
                     VALUES ('future', ?1, 'from-a-newer-version', 'x', 0)",
                    [project],
                )
                .map(|_| ())
                .map_err(|e| e.to_string())
            })
            .unwrap();
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        let (window, view) = composer(cx, &w);
        let preview = w.model.read_with(cx, |m, _| m.route_preview()).unwrap();
        assert!(matches!(preview.outcome, Err(RouteError::Failed(_))), "{:?}", preview.outcome);

        type_text(cx, window, &view, "规划一下");
        submit(cx, window, &view);
        assert!(w.core.harness.list_sessions().is_empty(), "nothing was sent, no session was opened");
        assert_eq!(input(cx, &view), "规划一下");
        assert_eq!(w.model.read_with(cx, |m, _| m.route_marked()), Some(TaskKind::Plan));
        assert_eq!(toasts(cx, window), 1, "the reason is shown");
    }

    #[gpui_kit::test]
    fn 子任务不参与路由时说一声再照常发送(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        let parent = w.core.harness.new_session(w.dir.clone()).unwrap();
        let child = w
            .core
            .harness
            .create_child_session(&parent.meta(), "call", "child".into(), "general", djg_core::PermissionMode::Ask)
            .unwrap();
        w.model.update(cx, |m, cx| m.select(Some(child.id.clone()), cx));
        cx.run_until_parked();
        w.model.update(cx, |m, cx| m.mark_task(Some(TaskKind::Plan), cx));
        draw(cx, window);
        type_text(cx, window, &view, "接着做");
        submit(cx, window, &view);
        assert_eq!(toasts(cx, window), 1, "tells the user routing does not apply here");
        assert!(w.traces(&child.id).is_empty(), "and the model was not switched");
        assert_eq!(child.messages().len(), 1, "the message was still sent as usual");
        w.wait_idle(&child.id);
    }

    #[gpui_kit::test]
    fn 切到别的项目时重新探测独立目录_输入框跟着有没有开关(cx: &mut TestAppContext) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let offer = |cx: &mut TestAppContext| {
            w.model.read_with(cx, |m, _| m.worktree_offer().map(|branch| branch.map(str::to_owned)))
        };
        // 默认文件夹是全局任务的，不提供
        let (window, _view) = composer(cx, &w);
        assert_eq!(offer(cx), None);
        // 输入框已经开着，换到一个仓库里开新对话：不用谁去调探测，输入框自己看一眼
        w.model.update(cx, |m, cx| m.set_workspace(repo.dir.clone(), cx));
        cx.run_until_parked();
        draw(cx, window);
        assert_eq!(offer(cx), Some(Some("main".to_string())));
        // 换去不是仓库的文件夹：不再提供
        let plain = repo.parent.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        w.model.update(cx, |m, cx| m.set_workspace(plain, cx));
        cx.run_until_parked();
        assert_eq!(offer(cx), None);
    }

    #[gpui_kit::test]
    fn 独立目录没建成时文字回到输入框_原因留在上方_挪开障碍再发就成功(
        cx: &mut TestAppContext,
    ) {
        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        w.model.update(cx, |m, cx| m.set_workspace(repo.dir.clone(), cx));
        let (window, view) = composer(cx, &w);
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        draw(cx, window);

        // 放独立目录的地方被一个文件占了
        let blocked = w.core.paths.worktrees_dir();
        std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
        std::fs::write(&blocked, "in the way").unwrap();
        type_text(cx, window, &view, "接着修那个 bug");
        submit(cx, window, &view);
        assert_eq!(input(cx, &view), "接着修那个 bug", "nothing was sent: the text is back in the box");
        assert!(w.selected(cx).is_none() && w.core.harness.list_sessions().is_empty());
        w.model.read_with(cx, |m, _| {
            assert!(m.worktree_error().is_some() && m.draft.worktree, "the reason stays, the switch stays on");
        });
        draw(cx, window);

        // 挪开障碍再发
        std::fs::remove_file(&blocked).unwrap();
        submit(cx, window, &view);
        let id = w.selected(cx).expect("the session starts in the worktree");
        w.wait_idle(&id);
        assert_eq!(input(cx, &view), "", "sent this time");
        w.model.read_with(cx, |m, _| {
            assert!(m.worktree_error().is_none() && !m.draft.worktree);
            let record = m.worktree_of(&id).expect("it lives in a worktree");
            assert_eq!(m.sessions().iter().find(|meta| meta.id == id).unwrap().workspace, record.workspace());
        });
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn 独立目录的提示条_准备中_已开始_已合入_已清理各有说法_普通会话没有(
        cx: &mut TestAppContext,
    ) {
        use djg_plugins::workbench::WorktreeState;

        let w = world(cx);
        let Some(repo) = Repo::new() else { return };
        let strip = |cx: &mut TestAppContext| cx.update(|cx| crate::worktree_dialog::strip(&w.model, cx).is_some());
        w.model.update(cx, |m, cx| m.set_workspace(repo.dir.clone(), cx));
        let (window, view) = composer(cx, &w);
        assert!(!strip(cx), "a new conversation with the switch off has no strip");

        // 打开开关：说明会发生什么；发出去后目录还在后台建，条上写着正在创建
        w.model.update(cx, |m, cx| m.set_worktree_draft(true, cx));
        cx.run_until_parked();
        draw(cx, window);
        assert!(strip(cx));
        type_text(cx, window, &view, "开始吧");
        cx.update_window(window, |_, window, cx| view.update(cx, |v, cx| v.submit(false, window, cx))).unwrap();
        w.model.read_with(cx, |m, _| assert!(m.worktree_preparing()));
        assert!(strip(cx), "preparing");
        draw(cx, window);
        cx.run_until_parked();
        let id = w.selected(cx).expect("the session started");
        w.wait_idle(&id);

        // 会话在独立目录里：条上有分支和入口；合入、清理之后各换一种说法，都画得出来
        let record = w.model.read_with(cx, |m, _| m.worktree_of(&id).cloned().unwrap());
        for state in [WorktreeState::Active, WorktreeState::Merged, WorktreeState::Removed] {
            w.core.workbench.worktree_set_state(&record.id, state, None).unwrap();
            w.model.update(cx, |m, cx| m.reload_worktrees(cx));
            assert!(strip(cx), "{state:?}");
            draw(cx, window);
        }

        // 同一个项目里的普通会话没有这条
        w.model.update(cx, |m, cx| m.new_chat(cx));
        w.model.update(cx, |m, cx| m.send("普通对话".into(), false, cx)).unwrap();
        cx.run_until_parked();
        let plain = w.selected(cx).expect("a plain session");
        w.wait_idle(&plain);
        assert_ne!(plain, id);
        assert!(!strip(cx));
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn 不同项目的新对话草稿互相隔离且各自保留(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        let proj_a = w.dir.clone();
        let proj_b = w.dir.parent().unwrap().join("proj-b");
        std::fs::create_dir_all(&proj_b).unwrap();

        let text = |cx: &TestAppContext| view.read_with(cx, |v, cx| v.input.read(cx).value().to_string());
        let set_text = |value: &str, cx: &mut TestAppContext| {
            let value = value.to_string();
            cx.update_window(window, |_, window, cx| {
                view.update(cx, |v, cx| v.input.update(cx, |i, cx| i.set_value(value, window, cx)));
            })
            .unwrap();
        };

        // 在项目 A 的新对话输入草稿但不发送
        w.model.update(cx, |m, cx| m.set_workspace(proj_a.clone(), cx));
        cx.run_until_parked();
        set_text("项目 A 的新要求", cx);
        assert_eq!(text(cx), "项目 A 的新要求");

        // 切到其他正在进行的对话
        let ongoing = w.core.harness.new_session(proj_a.clone()).unwrap();
        w.model.update(cx, |m, cx| m.select(Some(ongoing.id.clone()), cx));
        cx.run_until_parked();
        assert_eq!(text(cx), "");

        // 再点项目 B 的加号：不应带入项目 A 的草稿
        w.model.update(cx, |m, cx| m.set_workspace(proj_b.clone(), cx));
        cx.run_until_parked();
        assert_eq!(text(cx), "");

        // 在项目 B 的新对话也留一份草稿
        set_text("项目 B 的新要求", cx);

        // 切回项目 A 的加号：恢复项目 A 的草稿
        w.model.update(cx, |m, cx| m.set_workspace(proj_a.clone(), cx));
        cx.run_until_parked();
        assert_eq!(text(cx), "项目 A 的新要求");

        // 再切回项目 B 的加号：恢复项目 B 的草稿
        w.model.update(cx, |m, cx| m.set_workspace(proj_b.clone(), cx));
        cx.run_until_parked();
        assert_eq!(text(cx), "项目 B 的新要求");

        // 发送项目 B 的草稿后：项目 B 的新对话草稿清空，项目 A 的不受影响
        cx.update_window(window, |_, window, cx| view.update(cx, |v, cx| v.submit(false, window, cx))).unwrap();
        cx.run_until_parked();
        let started = w.selected(cx).expect("a session started for project B");
        w.wait_idle(&started);

        w.model.update(cx, |m, cx| m.set_workspace(proj_b, cx));
        cx.run_until_parked();
        assert_eq!(text(cx), "");

        w.model.update(cx, |m, cx| m.set_workspace(proj_a, cx));
        cx.run_until_parked();
        assert_eq!(text(cx), "项目 A 的新要求");
    }

    #[gpui_kit::test]
    fn sleep指令自动补全_非法保留原文_等待期间后续消息默认排队(cx: &mut TestAppContext) {
        let w = world(cx);
        // 即使用户全局设置为「打断」，在 /sleep 倒计时期间发送后续消息也应排队而非取消倒计时
        w.configure(cx, |c| {
            c.agent.send_mode = SendMode::Interrupt;
        });
        let (window, view) = composer(cx, &w);
        w.model.update(cx, |m, cx| m.set_model(llama(), cx));

        // 自动补全条：输入 /sleep 前缀均能正常渲染
        for draft in ["/sleep ", "/sleep 10", "/sleep 1h30", "/sleep 明天"] {
            type_text(cx, window, &view, draft);
            draw(cx, window);
        }

        // 非法参数：提示并保留原文，不创建会话
        type_text(cx, window, &view, "/sleep 10");
        submit(cx, window, &view);
        assert_eq!(input(cx, &view), "/sleep 10");
        assert!(w.core.harness.list_sessions().is_empty());

        // 合法 /sleep：开始倒计时，清空输入框
        type_text(cx, window, &view, "/sleep 60s");
        submit(cx, window, &view);
        assert_eq!(input(cx, &view), "");
        let id = w.selected(cx).expect("session created by /sleep");
        assert_eq!(w.core.harness.agent_status(&id), djg_core::AgentStatus::Sleeping);

        // 紧接着连发两条消息：应进入队列，不打断倒计时
        type_text(cx, window, &view, "后续任务一");
        submit(cx, window, &view);
        type_text(cx, window, &view, "后续任务二");
        submit(cx, window, &view);
        assert_eq!(w.core.harness.agent_status(&id), djg_core::AgentStatus::Sleeping);
        let queued = w.core.harness.queued_messages(&id);
        assert_eq!(
            queued.iter().map(djg_core::QueuedMessage::text).collect::<Vec<_>>(),
            vec!["后续任务一", "后续任务二"]
        );
        draw(cx, window);

        // 清理：停止倒计时并等待空闲
        w.core.harness.interrupt(&id);
        w.wait_idle(&id);
    }

    #[gpui_kit::test]
    fn 工具模式补全与关键词切换提醒按需触发并可忽略或一键切换(cx: &mut TestAppContext) {
        let w = world(cx);
        let (window, view) = composer(cx, &w);
        assert_eq!(w.model.read_with(cx, |m, _| m.current_tool_mode()), djg_core::ToolMode::Full);

        // /tools 二级补全：渲染不报错，/pi 与 /chat 命令可直接切模式
        for draft in ["/tools ", "/tools c", "/tools pi"] {
            type_text(cx, window, &view, draft);
            draw(cx, window);
        }
        type_text(cx, window, &view, "/pi");
        submit(cx, window, &view);
        assert_eq!(w.model.read_with(cx, |m, _| m.current_tool_mode()), djg_core::ToolMode::Minimal);
        assert_eq!(input(cx, &view), "");

        type_text(cx, window, &view, "/tools code");
        submit(cx, window, &view);
        assert_eq!(w.model.read_with(cx, |m, _| m.current_tool_mode()), djg_core::ToolMode::Code);

        // 纯编程模式下输入浏览器关键词 -> 触发切回完整工具建议；普通代码提问不触发
        type_text(cx, window, &view, "帮我重构这个模块的数据结构");
        let none = view.read_with(cx, |v, cx| v.active_tool_mode_suggestion(djg_core::ToolMode::Code, false, cx));
        assert!(none.is_none());

        type_text(cx, window, &view, "打开浏览器检查 localhost:3000 首页样式");
        draw(cx, window);
        let sug = view
            .read_with(cx, |v, cx| v.active_tool_mode_suggestion(djg_core::ToolMode::Code, false, cx))
            .expect("browser keyword should trigger upgrade suggestion in Code mode");
        assert_eq!(sug.kind, djg_core::ToolGapKind::BrowserOrWeb);
        assert_eq!(sug.recommended, djg_core::ToolMode::Full);

        // 忽略该条提示后不再显示；清空输入再重新输入会恢复提示
        view.update(cx, |v, cx| {
            v.dismissed_tool_gap = Some((djg_core::ToolMode::Code, sug.kind));
            cx.notify();
        });
        assert!(
            view.read_with(cx, |v, cx| v.active_tool_mode_suggestion(djg_core::ToolMode::Code, false, cx)).is_none()
        );
        type_text(cx, window, &view, "");
        draw(cx, window);
        type_text(cx, window, &view, "打开浏览器看 localhost:3000");
        draw(cx, window);
        assert!(
            view.read_with(cx, |v, cx| v.active_tool_mode_suggestion(djg_core::ToolMode::Code, false, cx)).is_some()
        );

        // 切到 /chat 后，提到修改代码文件时推荐极简或纯编程模式
        type_text(cx, window, &view, "/chat");
        submit(cx, window, &view);
        assert_eq!(w.model.read_with(cx, |m, _| m.current_tool_mode()), djg_core::ToolMode::Chat);
        type_text(cx, window, &view, "帮我修改 src/main.rs 并跑测试");
        draw(cx, window);
        let chat_sug = view
            .read_with(cx, |v, cx| v.active_tool_mode_suggestion(djg_core::ToolMode::Chat, false, cx))
            .expect("local code work should trigger suggestion in Chat mode");
        assert_eq!(chat_sug.recommended, djg_core::ToolMode::Minimal);
        assert_eq!(chat_sug.alternative, Some(djg_core::ToolMode::Code));
    }
}

#[cfg(test)]
mod attachment_context_tests {
    use super::{DraftFile, attachment_context_text};

    #[test]
    fn 办公模式超长附件有路径时截到两万四千字并提示分页读取() {
        let long = "文".repeat(30_000);
        let out = attachment_context_text(&long, true, true);
        assert!(out.contains("office_read"));
        assert!(out.contains("24000"));
        let head = out.split("\n\n").next().unwrap_or("");
        assert_eq!(head.chars().count(), 24_000);

        // DraftFile 走 context block 时也带节选与 path 属性
        let file = DraftFile {
            id: 1,
            parsed: djg_plugins::file_parse::ParsedFile {
                name: "年报.docx".to_string(),
                kind: "docx".to_string(),
                text: long,
                truncated: false,
            },
            source_path: Some(std::path::PathBuf::from("/tmp/年报.docx")),
        };
        let block = file.to_context_block(true);
        assert!(block.contains("office_read"));
        assert!(block.contains("path=\"/tmp/年报.docx\""));
        let full_block = file.to_context_block(false);
        assert!(!full_block.contains("office_read"));
    }

    #[test]
    fn 编程模式或无原路径或短文本附件不截断() {
        let long = "文".repeat(30_000);
        assert_eq!(attachment_context_text(&long, true, false), long);
        assert_eq!(attachment_context_text(&long, false, true), long);
        let short = "短附件内容".repeat(100);
        assert_eq!(attachment_context_text(&short, true, true), short);
    }
}
