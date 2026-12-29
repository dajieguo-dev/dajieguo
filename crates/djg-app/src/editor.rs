//! 文件标签：在主区域里查看、编辑一个文件。
//!
//! 文本用组件库的代码编辑器（语法高亮、行号、查找都是现成的），图片直接显示，
//! 二进制、太大、非 UTF-8 的文件不硬打开，免得存回去把它弄坏。
//! 磁盘上的文件被别的程序（比如 Agent）改了：没有未保存的修改就悄悄换成新内容，有就提示让用户选。

use std::path::{Path, PathBuf};

use gpui_kit::component::ActiveTheme;
use gpui_kit::component::button::ButtonVariants as _;
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::text::TextView;

use crate::kit::{self, Segmented, icon_button};
use crate::model::Model;
use crate::prelude::*;
use crate::project::{Project, ProjectEvent};
use crate::tabs::TabKind;
use crate::theme::{Tone, tone_colors};
use crate::workbench;

/// 超过这个大小的文件不在编辑器里打开。
const MAX_BYTES: u64 = 2 * 1024 * 1024;

enum Body {
    Loading,
    Text(Entity<EditorState>),
    Image,
    /// 办公二进制文档的只读 Markdown 预览：按工作表 / 幻灯片页 / PDF 页组拆成多节，selected 为当前节下标。
    Office {
        sections: Vec<djg_plugins::file_parse::PreviewSection>,
        selected: usize,
    },
    /// 打不开：原因（二进制、太大、不是 UTF-8、读不出来……）。
    Blocked(String),
}

enum Notice {
    /// 磁盘上的文件变了，而这里有没保存的修改；带着磁盘上的新内容。
    Changed(String),
    Deleted,
    Unavailable,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct EditorDraft {
    base: String,
    text: String,
}

enum Loaded {
    Text(String),
    Office(Vec<djg_plugins::file_parse::PreviewSection>),
    Image,
    Blocked(String),
    Missing,
}

pub struct FileView {
    model: Entity<Model>,
    project: Entity<Project>,
    path: PathBuf,
    body: Body,
    /// 磁盘上最后一次读到（或写入）的内容，用来分辨文件是不是被别的程序改过。
    disk: String,
    dirty: bool,
    wrap: bool,
    notice: Option<Notice>,
    /// 读取的世代：有新的读取发起后，旧的结果作废。
    generation: u64,
    editor_subs: Vec<Subscription>,
    /// 共享草稿代次与写删串行锁，防止后台写草稿与主线程保存删草稿并发导致旧草稿晚落地。
    draft_epoch: std::sync::Arc<std::sync::atomic::AtomicU64>,
    draft_io: std::sync::Arc<parking_lot::Mutex<()>>,
    recovered: Option<EditorDraft>,
    /// CSV / TSV 是否处于表格预览（false 为编辑原文）。
    csv_table_preview: bool,
    /// Office 预览里的「文字替换 → 另存」条状态。
    show_replace: bool,
    replace_inputs: Option<(Entity<InputState>, Entity<InputState>)>,
    replace_running: bool,
    _project_sub: Subscription,
}

impl FileView {
    pub fn new(
        model: Entity<Model>,
        project: Entity<Project>,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = cx.subscribe_in(&project, window, |this, _, event: &ProjectEvent, window, cx| {
            let ProjectEvent::Changed(paths) = event;
            if paths.iter().any(|p| this.path.starts_with(p)) {
                this.check_disk(window, cx);
            }
        });
        let mut this = Self {
            model,
            project,
            path,
            body: Body::Loading,
            disk: String::new(),
            dirty: false,
            wrap: true,
            notice: None,
            generation: 0,
            editor_subs: Vec::new(),
            draft_epoch: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
            draft_io: std::sync::Arc::new(parking_lot::Mutex::new(())),
            recovered: None,
            csv_table_preview: false,
            show_replace: false,
            replace_inputs: None,
            replace_running: false,
            _project_sub: sub,
        };
        // 办公二进制预览不参与文本草稿恢复，避免历史草稿覆盖只读预览状态。
        if !djg_plugins::file_parse::is_office_preview_ext(&this.path) {
            this.recovered =
                std::fs::read(this.draft_path(cx)).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok());
        }
        this.load(window, cx);
        this
    }

    /// 文件（或它所在的文件夹）改了名，换上新路径。
    pub fn set_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.path = path;
        self.csv_table_preview = false;
        self.show_replace = false;
        self.replace_running = false;
        self.replace_inputs = None;
        if let Body::Office { selected, .. } = &mut self.body {
            *selected = 0;
        }
        cx.notify();
    }

    // ---- 读 ----------------------------------------------------------------------------------

    fn load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.generation += 1;
        let generation = self.generation;
        let path = self.path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx.background_executor().spawn(async move { read_file(&path) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation == generation {
                    this.apply(loaded, window, cx);
                }
            });
        })
        .detach();
    }

    /// 磁盘上的文件可能变了：再读一遍，和手上的比。
    fn check_disk(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.body, Body::Loading) {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let path = self.path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let loaded = cx.background_executor().spawn(async move { read_file(&path) }).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.generation != generation {
                    return;
                }
                match loaded {
                    Loaded::Text(text) if text == this.disk => {
                        // 内容没变（比如是自己刚存的）；文件重新出现了也把「已删除」的提示收起来
                        if matches!(this.notice, Some(Notice::Deleted | Notice::Unavailable)) {
                            this.notice = None;
                        }
                    }
                    Loaded::Text(text) if !this.dirty => this.apply(Loaded::Text(text), window, cx),
                    Loaded::Text(text) => this.notice = Some(Notice::Changed(text)),
                    // Office 预览没有未保存修改：仍在预览且各节内容没变就不重绘，变了直接替换。
                    Loaded::Office(ref new_sections)
                        if matches!(&this.body, Body::Office { sections, .. } if sections == new_sections) => {}
                    Loaded::Office(sections) => this.apply(Loaded::Office(sections), window, cx),
                    Loaded::Missing if matches!(this.body, Body::Office { .. }) => {
                        this.apply(Loaded::Missing, window, cx)
                    }
                    Loaded::Missing => this.notice = Some(Notice::Deleted),
                    Loaded::Image | Loaded::Blocked(_) if this.dirty => this.notice = Some(Notice::Unavailable),
                    other => this.apply(other, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply(&mut self, loaded: Loaded, window: &mut Window, cx: &mut Context<Self>) {
        match loaded {
            Loaded::Text(text) => {
                self.notice = None;
                if let Body::Text(editor) = &self.body {
                    let (editor, value) = (editor.clone(), text.clone());
                    editor.update(cx, |e, cx| e.set_value(value, window, cx));
                } else {
                    let editor = self.new_editor(&text, window, cx);
                    self.body = Body::Text(editor);
                }
                self.disk = text;
                self.set_dirty(false, cx);
            }
            Loaded::Office(sections) => {
                self.notice = None;
                // 外部修改刷新时尽量留在原工作表 / 页标题，标题没了再夹取原下标；首次打开从 0 开始。
                let selected = match &self.body {
                    Body::Office { sections: old_sections, selected } => {
                        let keep = old_sections
                            .get(*selected)
                            .and_then(|old| sections.iter().position(|s| s.title == old.title));
                        keep.unwrap_or_else(|| (*selected).min(sections.len().saturating_sub(1)))
                    }
                    _ => 0,
                };
                self.editor_subs.clear();
                self.body = Body::Office { sections, selected };
                self.disk.clear();
                self.set_dirty(false, cx);
            }
            Loaded::Image => {
                self.body = Body::Image;
                self.editor_subs.clear();
                self.set_dirty(false, cx);
            }
            Loaded::Blocked(reason) => {
                self.body = Body::Blocked(reason);
                self.editor_subs.clear();
                self.set_dirty(false, cx);
            }
            Loaded::Missing => {
                if matches!(self.body, Body::Loading | Body::Office { .. }) {
                    self.notice = None;
                    self.body = Body::Blocked(::djg_l10n::t!("文件不存在，可能已经被移动或删除了").to_string());
                } else {
                    self.notice = Some(Notice::Deleted);
                }
            }
        }
        cx.notify();
    }

    fn new_editor(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) -> Entity<EditorState> {
        let token = language_token(&self.path);
        let (wrap, text) = (self.wrap, text.to_string());
        let editor = cx.new(|cx| {
            EditorState::new(window, cx).language(token).searchable(true).soft_wrap(wrap).default_value(text)
        });
        self.editor_subs = vec![
            cx.subscribe_in(&editor, window, |this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change)
                    && let Body::Text(editor) = &this.body
                    && editor.read(cx).value().as_ref() != this.disk
                {
                    this.set_dirty(true, cx);
                    this.queue_draft(cx);
                }
            }),
            // 光标挪动时状态栏要跟着变
            cx.observe(&editor, |_, _, cx| cx.notify()),
        ];
        editor
    }

    fn set_dirty(&mut self, dirty: bool, cx: &mut Context<Self>) {
        if self.dirty == dirty {
            return;
        }
        self.dirty = dirty;
        let path = self.path.clone();
        self.model.update(cx, |m, cx| m.set_file_dirty(&path, dirty, cx));
        cx.notify();
    }

    fn draft_path(&self, cx: &App) -> PathBuf {
        let hash = djg_core::tool::content_digest(self.path.as_os_str().as_encoded_bytes());
        self.model.read(cx).core.paths.home.join("drafts").join(format!("{hash}.json"))
    }

    fn queue_draft(&mut self, cx: &mut Context<Self>) {
        use std::sync::atomic::Ordering;
        let epoch = self.draft_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let shared_epoch = self.draft_epoch.clone();
        let draft_io = self.draft_io.clone();
        cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(std::time::Duration::from_millis(400)).await;
            let payload = weak
                .update(cx, |this, cx| {
                    if !this.dirty || this.draft_epoch.load(Ordering::SeqCst) != epoch || this.recovered.is_some() {
                        return None;
                    }
                    let Body::Text(editor) = &this.body else { return None };
                    let text = editor.read(cx).value().to_string();
                    if text.len() as u64 > MAX_BYTES {
                        return None;
                    }
                    Some((this.draft_path(cx), this.disk.clone(), text))
                })
                .ok()
                .flatten();
            let Some((path, base, text)) = payload else { return };
            // JSON 序列化与原子写盘放到后台线程池执行，并在串行锁内复核 epoch，防止覆盖保存后的删草稿操作。
            cx.background_executor()
                .spawn(async move {
                    let Some(parent) = path.parent() else { return };
                    let Ok(bytes) = serde_json::to_vec(&EditorDraft { base, text }) else { return };
                    let _io = draft_io.lock();
                    if shared_epoch.load(Ordering::SeqCst) != epoch {
                        return;
                    }
                    let previous = std::fs::read(&path).ok();
                    if let Err(e) = std::fs::create_dir_all(parent)
                        .and_then(|_| djg_core::tool::save_file(&path, previous.as_deref(), &bytes))
                    {
                        log::warn!("编辑草稿保存失败：{e}");
                    }
                })
                .await;
        })
        .detach();
    }

    // ---- 写 ----------------------------------------------------------------------------------

    pub fn save(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        if !self.dirty {
            return Ok(());
        }
        self.save_checked(false, cx)
    }

    fn save_checked(&mut self, recreate: bool, cx: &mut Context<Self>) -> Result<(), String> {
        let Body::Text(editor) = &self.body else { return Ok(()) };
        let text = editor.read(cx).value().to_string();
        let expected = (!recreate).then_some(self.disk.as_bytes());
        if let Err(e) = djg_core::tool::save_file(&self.path, expected, text.as_bytes()) {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                self.notice = match read_file(&self.path) {
                    Loaded::Text(text) => Some(Notice::Changed(text)),
                    Loaded::Missing => Some(Notice::Deleted),
                    _ => Some(Notice::Unavailable),
                };
                cx.notify();
            }
            return Err(::djg_l10n::t!("保存「{}」失败：{e}", crate::model::file_name(&self.path); e: e));
        }
        self.generation += 1;
        self.disk = text;
        self.notice = None;
        self.draft_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.recovered.is_none() {
            let path = self.draft_path(cx);
            let draft_io = self.draft_io.clone();
            cx.background_executor()
                .spawn(async move {
                    let _io = draft_io.lock();
                    let _ = std::fs::remove_file(path);
                })
                .detach();
        }
        self.set_dirty(false, cx);
        cx.notify();
        Ok(())
    }

    // ---- 渲染 --------------------------------------------------------------------------------

    fn path_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let root = self.project.read(cx).root().to_path_buf();
        let shown = match self.path.strip_prefix(&root) {
            Ok(rel) => rel.to_path_buf(),
            Err(_) => PathBuf::from(kit::tilde(&self.path)),
        };
        let parts: Vec<String> = shown.components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect();
        let last = parts.len().saturating_sub(1);
        let crumbs = h_flex().gap_1().items_center().min_w(px(0.)).overflow_hidden().text_xs().children(
            parts.into_iter().enumerate().flat_map(|(i, part)| {
                let mut items = Vec::new();
                if i > 0 {
                    items.push(
                        Icon::new(IconName::ChevronRight)
                            .size_3()
                            .text_color(theme.muted_foreground)
                            .into_any_element(),
                    );
                }
                items.push(
                    div()
                        .flex_shrink_0()
                        .text_color(if i == last { theme.foreground } else { theme.muted_foreground })
                        .when(i == last, |this| this.font_medium())
                        .child(part)
                        .into_any_element(),
                );
                items
            }),
        );

        let editable = matches!(self.body, Body::Text(_));
        let path = self.path.clone();
        h_flex()
            .h(px(30.))
            .flex_shrink_0()
            .px_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(Icon::new(kit::file_icon(&self.path)).size_4().text_color(theme.muted_foreground))
            .child(div().flex_1().min_w_0().child(crumbs))
            .when(editable, |this| {
                this.child(
                    Button::new("file-wrap")
                        .ghost()
                        .small()
                        .icon(IconName::TextWrap)
                        .tooltip(::djg_l10n::t!("自动换行"))
                        .selected(self.wrap)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.wrap = !this.wrap;
                            if let Body::Text(editor) = &this.body {
                                let wrap = this.wrap;
                                editor.update(cx, |e, cx| e.set_soft_wrap(wrap, window, cx));
                            }
                            cx.notify();
                        })),
                )
            })
            .child(icon_button("file-send-to-chat", IconName::MessageSquare, ::djg_l10n::t!("发送到对话"), {
                let model = self.model.clone();
                let path = self.path.clone();
                move |_, _, cx| {
                    model.update(cx, |m, cx| {
                        let shown = path.strip_prefix(&m.workspace).unwrap_or(&path).display();
                        m.insert_into_chat(format!("{shown} "), cx);
                    });
                }
            }))
            .child(icon_button("file-reveal", IconName::ExternalLink, kit::reveal_label(), move |_, _, cx| {
                cx.reveal_path(&path)
            }))
            .when(editable, |this| {
                this.child(
                    Button::new("file-save")
                        .small()
                        .label(::djg_l10n::t!("保存"))
                        .when(self.dirty, |b| b.primary())
                        .disabled(!self.dirty)
                        .tooltip(::djg_l10n::t!("保存（⌘S）"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if let Err(e) = this.save(cx) {
                                kit::fail(window, cx, e);
                            }
                        })),
                )
            })
    }

    fn banner(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let (bg, ink, _) = tone_colors(Tone::Warn, theme.is_dark());
        let bar = || h_flex().flex_shrink_0().px_3().py_1p5().gap_2().items_center().bg(bg).text_sm().text_color(ink);
        let save_copy = {
            let Body::Text(editor) = &self.body else { return None };
            let text = editor.read(cx).value().to_string();
            let path = self.path.clone();
            Button::new("notice-save-copy").small().label(::djg_l10n::t!("另存为…")).on_click(move |_, window, cx| {
                if let Some(parent) = path.parent() {
                    kit::save_text(parent, &crate::model::file_name(&path), text.clone(), window, cx);
                }
            })
        };
        match self.notice.as_ref()? {
            Notice::Changed(new) => {
                let new = new.clone();
                Some(
                    bar()
                        .child(div().flex_1().child(::djg_l10n::t!("文件在磁盘上被修改了，而这里还有没保存的修改。")))
                        .child(Button::new("notice-reload").small().label(::djg_l10n::t!("载入磁盘上的版本")).on_click(
                            cx.listener(move |this, _, window, cx| this.apply(Loaded::Text(new.clone()), window, cx)),
                        ))
                        .child(Button::new("notice-keep").small().label(::djg_l10n::t!("保留我的修改")).on_click(
                            cx.listener(|this, _, _, cx| {
                                if let Some(Notice::Changed(new)) = this.notice.take() {
                                    this.disk = new;
                                }
                                cx.notify();
                            }),
                        ))
                        .child(save_copy)
                        .into_any_element(),
                )
            }
            Notice::Unavailable => Some(
                bar()
                    .child(::djg_l10n::t!("暂时无法读取磁盘上的文件。你尚未保存的内容仍在编辑器里。"))
                    .child(save_copy)
                    .into_any_element(),
            ),
            Notice::Deleted => {
                let model = self.model.clone();
                let path = self.path.clone();
                Some(
                    bar()
                        .child(div().flex_1().child(::djg_l10n::t!("这个文件已经不在磁盘上了。")))
                        .child(Button::new("notice-recreate").small().label(::djg_l10n::t!("保存以重新创建")).on_click(
                            cx.listener(|this, _, window, cx| {
                                if let Err(e) = this.save_checked(true, cx) {
                                    kit::fail(window, cx, e);
                                }
                            }),
                        ))
                        .child(save_copy)
                        .child(Button::new("notice-close").small().label(::djg_l10n::t!("关闭标签")).on_click(
                            move |_, window, cx| {
                                let id = model.read(cx).tabs.find(&TabKind::File(path.clone()));
                                if let Some(id) = id {
                                    workbench::close_tabs(&model, vec![id], window, cx);
                                }
                            },
                        ))
                        .into_any_element(),
                )
            }
        }
    }

    fn status_bar(&self, editor: &Entity<EditorState>, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let position = editor.read(cx).cursor_position();
        let (state, ink) = if self.dirty {
            (::djg_l10n::t!("未保存"), tone_colors(Tone::Warn, theme.is_dark()).1)
        } else {
            (::djg_l10n::t!("已保存"), theme.muted_foreground)
        };
        h_flex()
            .h(px(24.))
            .flex_shrink_0()
            .px_3()
            .gap_4()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(::djg_l10n::t!("行 {}，列 {}", position.line + 1, position.character + 1))
            .child(language_label(&self.path))
            .child("UTF-8")
            .child(div().flex_1())
            .child(div().text_color(ink).child(state))
    }

    fn office_toolbar(&self, text: &str, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let copy_text = text.to_string();
        let open_path = self.path.clone();
        let edit_path = self.path.clone();
        let model = self.model.clone();
        let ext = self.path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        let can_replace = matches!(ext.as_str(), "docx" | "pptx");
        h_flex()
            .h(px(38.))
            .flex_shrink_0()
            .px_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(kit::tag(Tone::Info, ::djg_l10n::t!("只读预览"), cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(::djg_l10n::t!("如需编辑或核对原版式，请用默认应用打开")),
            )
            .child(
                Button::new("office-copy-preview")
                    .ghost()
                    .small()
                    .flex_shrink_0()
                    .icon(IconName::Copy)
                    .tooltip(::djg_l10n::t!("复制预览内容"))
                    .on_click(move |_, window, cx| {
                        kit::copy(window, cx, &copy_text, ::djg_l10n::t!("预览内容"));
                    }),
            )
            .when(can_replace, |bar| {
                bar.child(
                    Button::new("office-replace-toggle")
                        .ghost()
                        .small()
                        .flex_shrink_0()
                        .icon(IconName::Pencil)
                        .label(::djg_l10n::t!("文字替换"))
                        .selected(self.show_replace)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.replace_inputs.is_none() {
                                let find =
                                    cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("查找内容")));
                                let replace =
                                    cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("替换为")));
                                this.replace_inputs = Some((find, replace));
                            }
                            this.show_replace = !this.show_replace;
                            cx.notify();
                        })),
                )
            })
            .child(
                Button::new("office-ask-ai-edit")
                    .outline()
                    .small()
                    .flex_shrink_0()
                    .icon(IconName::MessageSquarePlus)
                    .label(::djg_l10n::t!("让 AI 修改"))
                    .on_click(move |_, _, cx| {
                        let prompt = ::djg_l10n::t!("请帮我修改文档「{}」：", edit_path.display());
                        model.update(cx, |m, cx| m.fill_composer(prompt, cx));
                    }),
            )
            .child(
                Button::new("office-open-system")
                    .small()
                    .primary()
                    .flex_shrink_0()
                    .icon(IconName::ExternalLink)
                    .label(::djg_l10n::t!("用默认应用打开"))
                    .on_click(move |_, _, cx| cx.open_with_system(&open_path)),
            )
            .into_any_element()
    }

    fn office_section_bar(
        &self,
        sections: &[djg_plugins::file_parse::PreviewSection],
        selected: usize,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if sections.len() <= 1 {
            return None;
        }
        let theme = cx.theme();
        let tabs = sections.iter().enumerate().map(|(ix, sec)| {
            Button::new(("office-section-tab", ix))
                .ghost()
                .small()
                .flex_shrink_0()
                .selected(ix == selected)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Body::Office { selected, .. } = &mut this.body {
                        *selected = ix;
                    }
                    cx.notify();
                }))
                .child(div().max_w(px(180.)).truncate().child(sec.title.clone()))
        });
        Some(
            div()
                .w_full()
                .max_w_full()
                .flex_shrink_0()
                .border_b_1()
                .border_color(theme.border)
                .child(
                    h_flex()
                        .id("office-section-tabs")
                        .w_full()
                        .px_2()
                        .py_1()
                        .gap_1()
                        .overflow_x_scrollbar()
                        .children(tabs),
                )
                .into_any_element(),
        )
    }

    fn replace_bar(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.show_replace {
            return None;
        }
        let (find_input, replace_input) = self.replace_inputs.clone()?;
        let theme = cx.theme();
        Some(
            h_flex()
                .flex_shrink_0()
                .px_3()
                .py_2()
                .gap_2()
                .flex_wrap()
                .items_center()
                .border_b_1()
                .border_color(theme.border)
                .child(div().w(px(200.)).max_w_full().child(Input::new(&find_input).small()))
                .child(div().w(px(200.)).max_w_full().child(Input::new(&replace_input).small()))
                .child(
                    Button::new("office-replace-save")
                        .primary()
                        .small()
                        .flex_shrink_0()
                        .label(::djg_l10n::t!("另存为新文件"))
                        .disabled(self.replace_running)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.replace_running {
                                return;
                            }
                            let Some((find_state, replace_state)) = this.replace_inputs.clone() else { return };
                            let find = find_state.read(cx).value().to_string();
                            let replace = replace_state.read(cx).value().to_string();
                            if find.trim().is_empty() {
                                kit::fail(window, cx, ::djg_l10n::t!("请先填写查找内容"));
                                return;
                            }
                            let source = this.path.clone();
                            let out_path = next_replace_output_path(&source);
                            let bg_out = out_path.clone();
                            this.replace_running = true;
                            cx.notify();
                            cx.spawn_in(window, async move |this, cx| {
                                let result = cx
                                    .background_executor()
                                    .spawn(async move {
                                        djg_plugins::file_parse::replace_text_to_new_file(
                                            &source, &bg_out, &find, &replace,
                                        )
                                    })
                                    .await;
                                let _ = this.update_in(cx, |this, window, cx| {
                                    this.replace_running = false;
                                    match result {
                                        Ok(n) => {
                                            this.show_replace = false;
                                            kit::ok(
                                                window,
                                                cx,
                                                ::djg_l10n::t!(
                                                    "已另存 {path}（替换 {n} 处）";
                                                    path: out_path.display().to_string(),
                                                    n: n
                                                ),
                                            );
                                            this.model.update(cx, |m, cx| m.open_file(out_path.clone(), false, cx));
                                        }
                                        Err(e) => kit::fail(window, cx, e),
                                    }
                                    cx.notify();
                                });
                            })
                            .detach();
                        })),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child(::djg_l10n::t!("保留原件")))
                .into_any_element(),
        )
    }

    fn office_status_bar(
        &self,
        sections: &[djg_plugins::file_parse::PreviewSection],
        selected: usize,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let ext = self.path.extension().map(|e| e.to_string_lossy().to_ascii_uppercase()).unwrap_or_default();
        let current = sections.get(selected);
        let chars = current.map(|s| s.markdown.chars().count()).unwrap_or(0);
        h_flex()
            .h(px(24.))
            .flex_shrink_0()
            .px_3()
            .gap_4()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(::djg_l10n::t!("只读预览"))
            .child(::djg_l10n::t!("{chars} 字"; chars: chars))
            .when(sections.len() > 1, |bar| bar.child(::djg_l10n::t!("第 {} / {} 节", selected + 1, sections.len())))
            .child(div().flex_1())
            .child(ext)
            .child(::djg_l10n::t!("只读"))
    }

    fn csv_toolbar(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let view = cx.entity();
        let selected = if self.csv_table_preview { 0 } else { 1 };
        h_flex()
            .h(px(34.))
            .flex_shrink_0()
            .px_3()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Segmented::new("csv-preview-mode", [::djg_l10n::t!("表格预览"), ::djg_l10n::t!("编辑原文")], selected)
                    .compact()
                    .on_select(move |ix, _, cx| {
                        let table = *ix == 0;
                        view.update(cx, |this, cx| {
                            this.csv_table_preview = table;
                            cx.notify();
                        });
                    }),
            )
            .when(self.csv_table_preview, |row| {
                row.child(
                    div().text_xs().text_color(theme.muted_foreground).child(::djg_l10n::t!("修改请切到编辑原文")),
                )
            })
            .into_any_element()
    }

    fn blocked(&self, reason: &str, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let path = self.path.clone();
        let reveal = self.path.clone();
        v_flex()
            .flex_1()
            .items_center()
            .justify_center()
            .gap_3()
            .child(Icon::new(kit::file_icon(&self.path)).size_8().text_color(theme.muted_foreground))
            .child(div().text_sm().text_color(theme.muted_foreground).child(reason.to_string()))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("blocked-open")
                            .small()
                            .label(::djg_l10n::t!("用默认应用打开"))
                            .on_click(move |_, _, cx| cx.open_with_system(&path)),
                    )
                    .child(
                        Button::new("blocked-reveal")
                            .small()
                            .label(kit::reveal_label())
                            .on_click(move |_, _, cx| cx.reveal_path(&reveal)),
                    ),
            )
            .into_any_element()
    }
}

impl Render for FileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let csv_delim = csv_delimiter(&self.path);
        // 有人要把光标交给前台的编辑器（切到这个标签、正式打开文件……）；文件还在读就等读完再给
        if let Body::Text(editor) = &self.body
            && !(self.csv_table_preview && csv_delim.is_some())
            && self.model.update(cx, |m, _| {
                matches!(m.tabs.active().map(|t| &t.kind), Some(TabKind::File(p)) if *p == self.path)
                    && m.take_editor_focus()
            })
        {
            let editor = editor.clone();
            window.defer(cx, move |window, cx| editor.update(cx, |e, cx| e.focus(window, cx)));
        }
        let theme = cx.theme();
        let body = match &self.body {
            Body::Loading => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(::djg_l10n::t!("正在读取…"))
                .into_any_element(),
            Body::Text(editor) if self.csv_table_preview && csv_delim.is_some() => {
                let raw = editor.read(cx).value().to_string();
                let md = djg_plugins::file_parse::csv_markdown_preview(&raw, csv_delim.unwrap_or(','));
                div()
                    .id("csv-preview-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(
                        div()
                            .w_full()
                            .px_6()
                            .py_4()
                            .text_sm()
                            .line_height(relative(1.6))
                            .child(TextView::markdown("csv-preview-markdown", md).selectable(true)),
                    )
                    .into_any_element()
            }
            Body::Text(editor) => div()
                .flex_1()
                .min_h_0()
                .child(Editor::new(editor).size_full().appearance(false).bordered(false))
                .into_any_element(),
            Body::Image => div()
                .flex_1()
                .min_h_0()
                .p_4()
                .flex()
                .items_center()
                .justify_center()
                .child(img(self.path.clone()).max_w_full().max_h_full().object_fit(ObjectFit::Contain))
                .into_any_element(),
            Body::Office { sections, selected } => {
                let ix = (*selected).min(sections.len().saturating_sub(1));
                let md = sections.get(ix).map(|s| s.markdown.clone()).unwrap_or_default();
                div()
                    .id("office-preview-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scrollbar()
                    .child(
                        div()
                            .w_full()
                            .px_6()
                            .py_4()
                            .text_sm()
                            .line_height(relative(1.6))
                            .child(TextView::markdown(("office-preview-md", ix), md).selectable(true)),
                    )
                    .into_any_element()
            }
            Body::Blocked(reason) => self.blocked(reason, cx),
        };
        let status = match &self.body {
            Body::Text(editor) => Some(self.status_bar(editor, cx).into_any_element()),
            Body::Office { sections, selected } => {
                let ix = (*selected).min(sections.len().saturating_sub(1));
                Some(self.office_status_bar(sections, ix, cx).into_any_element())
            }
            _ => None,
        };
        let office_bar = match &self.body {
            Body::Office { sections, selected } => {
                let ix = (*selected).min(sections.len().saturating_sub(1));
                let text = sections.get(ix).map(|s| s.markdown.as_str()).unwrap_or("");
                Some(self.office_toolbar(text, cx))
            }
            _ => None,
        };
        let office_section_bar = match &self.body {
            Body::Office { sections, selected } => {
                let ix = (*selected).min(sections.len().saturating_sub(1));
                self.office_section_bar(sections, ix, cx)
            }
            _ => None,
        };
        let csv_bar = match (&self.body, csv_delim) {
            (Body::Text(_), Some(_)) => Some(self.csv_toolbar(cx)),
            _ => None,
        };
        v_flex()
            .id("file-view")
            .key_context("FileView")
            .size_full()
            .bg(theme.background)
            .child(self.path_bar(cx))
            .children(self.banner(cx))
            .children(csv_bar)
            .children(office_bar)
            .children(office_section_bar)
            .children(self.replace_bar(cx))
            .when(self.recovered.is_some() && !matches!(self.body, Body::Loading), |view| {
                view.child(
                    h_flex()
                        .px_3()
                        .py_2()
                        .gap_2()
                        .child(div().flex_1().child(::djg_l10n::t!("找到了上次未保存的编辑草稿。")))
                        .child(
                            Button::new("restore-editor-draft")
                                .small()
                                .label(::djg_l10n::t!("恢复草稿"))
                                .disabled(self.dirty)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if this.dirty {
                                        return;
                                    }
                                    let Some(draft) = this.recovered.take() else { return };
                                    let current = read_file(&this.path);
                                    this.notice = match current {
                                        Loaded::Text(ref text) if *text == draft.base => None,
                                        Loaded::Text(text) => Some(Notice::Changed(text)),
                                        Loaded::Missing => Some(Notice::Deleted),
                                        _ => Some(Notice::Unavailable),
                                    };
                                    this.disk = draft.base;
                                    this.body = Body::Text(this.new_editor(&draft.text, window, cx));
                                    this.set_dirty(true, cx);
                                })),
                        )
                        .child(Button::new("discard-editor-draft").small().label(::djg_l10n::t!("丢弃草稿")).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.recovered = None;
                                let _ = std::fs::remove_file(this.draft_path(cx));
                                this.queue_draft(cx);
                                cx.notify();
                            }),
                        )),
                )
            })
            .child(body)
            .children(status)
    }
}

// ---- 读文件 ------------------------------------------------------------------------------------

fn read_file(path: &Path) -> Loaded {
    use std::io::ErrorKind;
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Loaded::Missing,
        Err(e) => return Loaded::Blocked(::djg_l10n::t!("读不了这个文件：{e}"; e: e)),
    };
    if meta.is_dir() {
        return Loaded::Blocked(::djg_l10n::t!("这是一个文件夹").to_string());
    }
    if is_image(path) {
        return Loaded::Image;
    }
    // Office / PDF 二进制文档交给后台解析成 Markdown 只读预览，不走文本与 2 MB 编辑器上限。
    if djg_plugins::file_parse::is_office_preview_ext(path) {
        return match djg_plugins::file_parse::preview_sections(path) {
            Ok(sections) => Loaded::Office(sections),
            Err(reason) => Loaded::Blocked(reason),
        };
    }
    if meta.len() > MAX_BYTES {
        return Loaded::Blocked(::djg_l10n::t!("文件有 {}，太大了，不在这里打开", kit::file_size(meta.len())));
    }
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Loaded::Missing,
        Err(e) => return Loaded::Blocked(::djg_l10n::t!("读不了这个文件：{e}"; e: e)),
    };
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Loaded::Blocked(::djg_l10n::t!("这是二进制文件，不能当文字打开").to_string());
    }
    match String::from_utf8(bytes) {
        Ok(text) => Loaded::Text(text),
        Err(_) => {
            Loaded::Blocked(::djg_l10n::t!("这个文件不是 UTF-8 编码的文字，直接编辑再保存可能会弄坏它").to_string())
        }
    }
}

fn is_image(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "bmp" | "ico")
}

fn csv_delimiter(path: &Path) -> Option<char> {
    match path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).as_deref() {
        Some("csv") => Some(','),
        Some("tsv") => Some('\t'),
        _ => None,
    }
}

/// 文字替换另存路径：同目录 `<stem>-已修改.<ext>`，已存在则依次尝试 `-已修改-2`、`-已修改-3`……
fn next_replace_output_path(source: &Path) -> PathBuf {
    let dir = source.parent().map(Path::to_path_buf).unwrap_or_default();
    let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "file".to_string());
    let ext = source.extension().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "docx".to_string());
    for n in 1usize.. {
        let name = if n == 1 {
            ::djg_l10n::t!("{}-已修改", stem.as_str())
        } else {
            ::djg_l10n::t!("{}-已修改-{}", stem.as_str(), n)
        };
        let candidate = dir.join(format!("{name}.{ext}"));
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
    }
    unreachable!()
}

/// 交给语法高亮的名字：扩展名，没有扩展名就用文件名（Makefile、Dockerfile…）。
fn language_token(path: &Path) -> String {
    match path.extension() {
        Some(ext) => ext.to_string_lossy().to_lowercase(),
        None => path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
    }
}

fn language_label(path: &Path) -> &'static str {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "rs" => "Rust",
        "py" => "Python",
        "js" | "mjs" | "cjs" => "JavaScript",
        "jsx" => "JSX",
        "ts" => "TypeScript",
        "tsx" => "TSX",
        "go" => "Go",
        "c" | "h" => "C",
        "cc" | "cpp" | "hpp" => "C++",
        "java" => "Java",
        "kt" => "Kotlin",
        "swift" => "Swift",
        "rb" => "Ruby",
        "php" => "PHP",
        "sh" | "zsh" | "bash" => "Shell",
        "json" => "JSON",
        "toml" => "TOML",
        "yaml" | "yml" => "YAML",
        "md" | "markdown" => "Markdown",
        "html" => "HTML",
        "css" => "CSS",
        "scss" => "SCSS",
        "sql" => "SQL",
        "xml" => "XML",
        "lock" => "Lock",
        _ => ::djg_l10n::t!("纯文本"),
    }
}

// ---- 消息附件只读预览标签 ----------------------------------------------------------------------

enum AttachmentBody {
    Text { kind: String, text: String, editor: Entity<EditorState>, _observe: Subscription },
    Image { media_type: String, image: std::sync::Arc<gpui_kit::Image> },
    Empty,
}

/// 在右侧栏标签页中只读展示对话消息里附带的文件或图片内容。
pub struct AttachmentView {
    name: String,
    wrap: bool,
    body: AttachmentBody,
}

impl AttachmentView {
    pub fn new(
        name: String,
        content: Option<crate::model::AttachmentContent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let wrap = true;
        let body = match content {
            Some(crate::model::AttachmentContent::Text { name: file_name, kind, content }) => {
                let token = attachment_language_token(&file_name, &kind);
                let initial = content.clone();
                let editor = cx.new(|cx| {
                    EditorState::new(window, cx).language(token).searchable(true).soft_wrap(wrap).default_value(initial)
                });
                let _observe = cx.observe(&editor, |_, _, cx| cx.notify());
                AttachmentBody::Text { kind, text: content, editor, _observe }
            }
            Some(crate::model::AttachmentContent::Image { media_type, image }) => {
                AttachmentBody::Image { media_type, image }
            }
            None => AttachmentBody::Empty,
        };
        Self { name, wrap, body }
    }

    fn header_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let path = PathBuf::from(&self.name);
        let badge = match &self.body {
            AttachmentBody::Text { kind, .. } if !kind.is_empty() => Some(kind.to_ascii_uppercase()),
            AttachmentBody::Image { media_type, .. } => {
                Some(media_type.strip_prefix("image/").unwrap_or(media_type).to_ascii_uppercase())
            }
            _ => None,
        };
        let copy_text = match &self.body {
            AttachmentBody::Text { text, .. } => Some(text.clone()),
            _ => None,
        };
        let is_text = matches!(self.body, AttachmentBody::Text { .. });
        h_flex()
            .h(px(30.))
            .flex_shrink_0()
            .px_3()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border)
            .child(Icon::new(kit::file_icon(&path)).size_4().text_color(theme.muted_foreground))
            .child(div().min_w_0().truncate().text_xs().font_medium().child(self.name.clone()))
            .when_some(badge, |row, b| {
                row.child(div().flex_shrink_0().text_xs().text_color(theme.muted_foreground).child(b))
            })
            .child(div().flex_1())
            .when(is_text, |row| {
                row.child(
                    Button::new("attachment-wrap")
                        .ghost()
                        .small()
                        .icon(IconName::TextWrap)
                        .tooltip(::djg_l10n::t!("自动换行"))
                        .selected(self.wrap)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.wrap = !this.wrap;
                            if let AttachmentBody::Text { editor, .. } = &this.body {
                                let wrap = this.wrap;
                                editor.update(cx, |e, cx| e.set_soft_wrap(wrap, window, cx));
                            }
                            cx.notify();
                        })),
                )
            })
            .when_some(copy_text, |row, text| {
                row.child(icon_button(
                    "attachment-copy",
                    IconName::Copy,
                    ::djg_l10n::t!("复制"),
                    move |_, window, cx| kit::copy(window, cx, &text, ::djg_l10n::t!("文件内容")),
                ))
            })
    }

    fn status_bar(&self, editor: &Entity<EditorState>, text: &str, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let position = editor.read(cx).cursor_position();
        let chars = text.chars().count();
        let path = PathBuf::from(&self.name);
        h_flex()
            .h(px(24.))
            .flex_shrink_0()
            .px_3()
            .gap_4()
            .items_center()
            .border_t_1()
            .border_color(theme.border)
            .text_xs()
            .text_color(theme.muted_foreground)
            .child(::djg_l10n::t!("行 {}，列 {}", position.line + 1, position.character + 1))
            .child(language_label(&path))
            .child(::djg_l10n::t!("{chars} 字"; chars: chars))
            .child(div().flex_1())
            .child(::djg_l10n::t!("只读"))
    }
}

impl Render for AttachmentView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (body, status) = match &self.body {
            AttachmentBody::Text { editor, text, .. } => (
                div()
                    .flex_1()
                    .min_h_0()
                    .child(Editor::new(editor).readonly(true).size_full().appearance(false).bordered(false))
                    .into_any_element(),
                Some(self.status_bar(editor, text, cx)),
            ),
            AttachmentBody::Image { image, .. } => (
                div()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(img(image.clone()).max_w_full().max_h_full().object_fit(ObjectFit::Contain))
                    .into_any_element(),
                None,
            ),
            AttachmentBody::Empty => (
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child(::djg_l10n::t!("无法加载附件内容"))
                    .into_any_element(),
                None,
            ),
        };
        v_flex()
            .id("attachment-view")
            .size_full()
            .bg(theme.background)
            .child(self.header_bar(cx))
            .child(body)
            .children(status)
    }
}

fn attachment_language_token(name: &str, kind: &str) -> String {
    let path = Path::new(name);
    if path.extension().is_some() {
        return language_token(path);
    }
    match kind.to_ascii_lowercase().as_str() {
        "markdown" => "md".into(),
        other => other.into(),
    }
}

#[cfg(test)]
mod replace_path_tests {
    use super::{csv_delimiter, next_replace_output_path};
    use std::path::Path;

    #[test]
    fn 另存新文件路径自动递增避开已存在文件() {
        let dir = std::env::temp_dir().join(format!("djg-editor-replace-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("报告.docx");

        let first = next_replace_output_path(&src);
        assert_eq!(
            first.file_name().unwrap().to_string_lossy(),
            format!("{}.docx", ::djg_l10n::t!("{}-已修改", "报告"))
        );
        std::fs::write(&first, b"occupied").unwrap();

        let second = next_replace_output_path(&src);
        assert_eq!(
            second.file_name().unwrap().to_string_lossy(),
            format!("{}.docx", ::djg_l10n::t!("{}-已修改-{}", "报告", 2))
        );
        std::fs::write(&second, b"occupied").unwrap();

        let third = next_replace_output_path(&src);
        assert_eq!(
            third.file_name().unwrap().to_string_lossy(),
            format!("{}.docx", ::djg_l10n::t!("{}-已修改-{}", "报告", 3))
        );

        assert_eq!(csv_delimiter(Path::new("a.csv")), Some(','));
        assert_eq!(csv_delimiter(Path::new("a.TSV")), Some('\t'));
        assert_eq!(csv_delimiter(Path::new("a.txt")), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
