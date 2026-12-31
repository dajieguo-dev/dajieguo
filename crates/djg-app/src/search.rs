//! 会话搜索：顶栏上的放大镜（⌘K）弹出的小窗。
//!
//! 输入时按标题与项目名筛选，↑↓ 选、回车打开。要搜对话内容，就选中最后一行「在对话内容里搜索」按回车——
//! 那要读每个会话的记录，所以不在每敲一个字时跑。

use std::cell::Cell;
use std::collections::HashMap;

use djg_core::{MessageSearchHit, SessionMeta};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::spinner::Spinner;

use crate::kit;
use crate::model::Model;
use crate::prelude::*;

const WIDTH: f32 = 580.;
/// 搜索框空着时列出最近的这么多个会话。
const RECENT: usize = 10;
/// 搜出来的结果最多列这么多行。
const LIMIT: usize = 50;
const ROW_HEIGHT: f32 = 38.;

/// 弹出会话搜索；已经有别的模态框开着（设置、确认框…）就不弹。
pub fn open(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let palette = cx.new(|cx| SearchPalette::new(model, window, cx));
    let first_open = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        // 对话框每次重绘都会走到这里，只在第一次把焦点给输入框
        if first_open.replace(false) {
            palette.update(cx, |palette, cx| palette.focus(window, cx));
        }
        let palette = palette.clone();
        dialog
            .w(px(WIDTH))
            .p_0()
            .margin_top(px(88.))
            .close_button(false)
            .content(move |content, _, _| content.child(palette.clone()))
    });
}

enum Hit {
    Session {
        meta: Box<SessionMeta>,
        body_hit: Option<MessageSearchHit>,
    },
    /// 末尾那一行：在对话内容里搜索。
    Body,
}

/// 标题/目录匹配排在前，纯内容命中排在后；未查过正文时末尾附「在对话内容里搜索」。
fn rank_hits(metas: &[SessionMeta], raw_query: &str, body: Option<&HashMap<String, MessageSearchHit>>) -> Vec<Hit> {
    let query = raw_query.trim().to_lowercase();
    if query.is_empty() {
        return metas
            .iter()
            .filter(|meta| !meta.is_archived())
            .take(RECENT)
            .map(|meta| Hit::Session { meta: Box::new(meta.clone()), body_hit: None })
            .collect();
    }
    let mut by_title = Vec::new();
    let mut by_body = Vec::new();
    for meta in metas {
        if meta.title.to_lowercase().contains(&query)
            || meta.workspace.to_string_lossy().to_lowercase().contains(&query)
        {
            by_title.push(Hit::Session { meta: Box::new(meta.clone()), body_hit: None });
            if by_title.len() == LIMIT {
                break;
            }
        } else if by_body.len() < LIMIT
            && let Some(hit) = body.and_then(|hits| hits.get(&meta.id))
        {
            by_body.push(Hit::Session { meta: Box::new(meta.clone()), body_hit: Some(hit.clone()) });
        }
    }
    by_title.extend(by_body);
    by_title.truncate(LIMIT);
    if body.is_none() {
        by_title.push(Hit::Body);
    }
    by_title
}

struct SearchPalette {
    model: Entity<Model>,
    input: Entity<InputState>,
    /// 回车查对话内容的结果；`None` 是没查过（或者查询又改了）。
    body: Option<HashMap<String, MessageSearchHit>>,
    search_gen: u64,
    searching_gen: Option<u64>,
    selected: usize,
    scroll: ScrollHandle,
    _subs: Vec<Subscription>,
}

impl SearchPalette {
    fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("搜索会话，按回车打开")));
        let subs = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            cx.subscribe_in(&input, window, |this, _, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    this.search_gen += 1;
                    this.searching_gen = None;
                    this.body = None;
                    this.selected = 0;
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.activate(window, cx),
                _ => {}
            }),
        ];
        Self {
            model,
            input,
            body: None,
            search_gen: 0,
            searching_gen: None,
            selected: 0,
            scroll: ScrollHandle::new(),
            _subs: subs,
        }
    }

    fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn query(&self, cx: &App) -> String {
        self.input.read(cx).value().trim().to_string()
    }

    /// 现在列出的行：搜索框空着是最近的会话；否则是标题或项目名对得上的，加上查过内容之后对得上的。
    fn hits(&self, cx: &App) -> Vec<Hit> {
        let m = self.model.read(cx);
        rank_hits(m.sessions(), &self.query(cx), self.body.as_ref())
    }

    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.hits(cx).len();
        if len == 0 {
            return;
        }
        self.selected = (self.selected as isize + delta).clamp(0, len as isize - 1) as usize;
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }

    /// 回车或点击：打开选中的会话，或者去查对话内容。
    fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let hits = self.hits(cx);
        match hits.get(self.selected) {
            Some(Hit::Session { meta, body_hit }) => {
                self.open_session(meta.id.clone(), body_hit.as_ref().map(|h| h.seq), window, cx);
            }
            Some(Hit::Body) => self.search_body(window, cx),
            None => {}
        }
    }

    fn open_session(&mut self, id: String, at_seq: Option<u64>, window: &mut Window, cx: &mut Context<Self>) {
        window.close_dialog(cx);
        self.model.update(cx, |m, cx| match at_seq {
            Some(seq) => m.open_at(id, seq, cx),
            None => m.select(Some(id), cx),
        });
    }

    fn search_body(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.query(cx);
        if query.is_empty() || self.searching_gen == Some(self.search_gen) {
            return;
        }
        let ticket = self.search_gen;
        self.searching_gen = Some(ticket);
        cx.notify();
        let harness = self.model.read(cx).core.harness.clone();
        let search = query.clone();
        cx.spawn_in(window, async move |this, cx| {
            let hits = cx.background_executor().spawn(async move { harness.search_session_hits(&search) }).await;
            let _ = this.update_in(cx, |this, _, cx| {
                if this.searching_gen == Some(ticket) {
                    this.searching_gen = None;
                }
                // 等的这段时间里查询改了，结果就作废
                if this.search_gen == ticket && this.query(cx) == query {
                    this.body = Some(hits);
                    this.selected = 0;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn row(&self, ix: usize, hit: Hit, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let selected = ix == self.selected;
        let muted = theme.muted_foreground;
        let base = h_flex()
            .id(("search-hit", ix))
            .h(px(ROW_HEIGHT))
            .w_full()
            .flex_shrink_0()
            .px_2()
            .gap_2()
            .items_center()
            .rounded(px(8.))
            .cursor_pointer()
            .when(selected, |this| this.bg(theme.accent))
            .when(!selected, |this| this.hover(|style| style.bg(theme.accent.opacity(0.5))));
        match hit {
            Hit::Session { meta, body_hit } => {
                let (m, id) = (self.model.read(cx), meta.id.clone());
                let project = m.project_label(&meta.workspace);
                let status: Option<AnyElement> = if m.waiting_user(&meta.id) {
                    Some(kit::tone_dot(crate::theme::Tone::Warn, cx).into_any_element())
                } else if m.is_busy(&meta.id) {
                    Some(Spinner::new().xsmall().color(theme.primary).into_any_element())
                } else {
                    None
                };
                let (at_seq, note) = if meta.is_archived() {
                    (body_hit.as_ref().map(|h| h.seq), ::djg_l10n::t!("已归档").to_string())
                } else if let Some(hit) = body_hit {
                    (Some(hit.seq), hit.snippet)
                } else {
                    (None, kit::rel_time(meta.updated_at))
                };
                base.on_click(cx.listener(move |this, _, window, cx| {
                    this.open_session(id.clone(), at_seq, window, cx);
                }))
                .child(Icon::new(IconName::MessageSquare).size_4().flex_shrink_0().text_color(muted))
                .child(div().flex_1().min_w_0().truncate().text_sm().child(meta.title.clone()))
                .children(status)
                .child(div().max_w(px(140.)).truncate().text_xs().text_color(muted).child(project))
                .child(div().max_w(px(190.)).truncate().flex_shrink_0().text_xs().text_color(muted).child(note))
                .into_any_element()
            }
            Hit::Body => {
                let query = self.query(cx);
                base.on_click(cx.listener(|this, _, window, cx| this.search_body(window, cx)))
                    .child(Icon::new(IconName::FileSearch).size_4().flex_shrink_0().text_color(muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_sm()
                            .child(::djg_l10n::t!("在对话内容里搜索「{query}」"; query: query)),
                    )
                    .child(if self.searching_gen == Some(self.search_gen) {
                        Spinner::new().xsmall().color(theme.primary).into_any_element()
                    } else {
                        div().text_xs().text_color(muted).child("↵").into_any_element()
                    })
                    .into_any_element()
            }
        }
    }
}

impl Render for SearchPalette {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hits = self.hits(cx);
        self.selected = self.selected.min(hits.len().saturating_sub(1));
        let empty = hits.is_empty();
        let query_empty = self.query(cx).is_empty();
        let rows: Vec<AnyElement> = hits.into_iter().enumerate().map(|(ix, hit)| self.row(ix, hit, cx)).collect();
        let theme = cx.theme();

        v_flex()
            .w_full()
            // 输入框自己会吃掉 ↑↓，所以在它之前先拦下来，拿来选结果
            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| {
                this.step(-1, cx);
                cx.stop_propagation();
            }))
            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| {
                this.step(1, cx);
                cx.stop_propagation();
            }))
            .child(
                h_flex()
                    .px_4()
                    .py_1p5()
                    .gap_2()
                    .items_center()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(Icon::new(IconName::Search).size_4().flex_shrink_0().text_color(theme.muted_foreground))
                    .child(div().flex_1().child(Input::new(&self.input).appearance(false).bordered(false))),
            )
            .child(
                v_flex()
                    .id("search-hits")
                    .w_full()
                    .max_h(px(ROW_HEIGHT * 9. + 16.))
                    .p_2()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .children(rows)
                    .when(empty, |this| {
                        let text = if query_empty {
                            ::djg_l10n::t!("还没有会话")
                        } else {
                            ::djg_l10n::t!("没有找到匹配的会话。")
                        };
                        this.child(kit::hint(text, cx).px_2().py_2())
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{Hit, SearchPalette};
    use crate::model::Model;
    use crate::testkit::{boot, draw, open};

    #[gpui_kit::test]
    fn search_palette_filters_and_renders_body_hits(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));

        let (window, palette) = open(cx, |window, cx| cx.new(|cx| SearchPalette::new(model, window, cx)));
        draw(cx, window);

        cx.update_window(window, |_, window, cx| {
            palette.update(cx, |p, cx| {
                p.input.update(cx, |input, cx| input.set_value("needle", window, cx));
            });
        })
        .unwrap();
        cx.run_until_parked();
        palette.update(cx, |p, cx| {
            assert!(p.hits(cx).iter().any(|h| matches!(h, Hit::Body)));
            p.body = Some(std::collections::HashMap::new());
            assert!(p.hits(cx).is_empty());
            cx.notify();
        });
        draw(cx, window);
    }
}

#[cfg(test)]
mod search_extra_tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use chrono::Utc;
    use djg_core::{MessageSearchHit, SessionMeta};

    use super::{Hit, LIMIT, RECENT, rank_hits};

    fn meta(id: &str, title: &str, workspace: &str) -> SessionMeta {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "title": title,
            "workspace": workspace,
            "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-01T00:00:00Z"
        }))
        .unwrap()
    }

    fn body_hit(id: &str, seq: u64, snippet: &str) -> MessageSearchHit {
        MessageSearchHit { session_id: id.into(), seq, snippet: snippet.into() }
    }

    fn ids(hits: &[Hit]) -> Vec<String> {
        hits.iter()
            .filter_map(|hit| match hit {
                Hit::Session { meta, .. } => Some(meta.id.clone()),
                Hit::Body => None,
            })
            .collect()
    }

    #[test]
    fn empty_or_whitespace_query_lists_recent_unarchived_sessions_in_order() {
        let mut metas = Vec::new();
        for i in 0..12 {
            let mut m = meta(&format!("s{i}"), &format!("title {i}"), "/tmp/ws");
            if i == 2 || i == 5 {
                m.archived_at = Some(Utc::now());
            }
            metas.push(m);
        }
        let hits = rank_hits(&metas, "  \n ", None);
        assert_eq!(hits.len(), RECENT);
        assert_eq!(
            ids(&hits),
            (0..12).filter(|i| *i != 2 && *i != 5).take(RECENT).map(|i| format!("s{i}")).collect::<Vec<_>>()
        );
        assert!(!hits.iter().any(|hit| matches!(hit, Hit::Body)));
    }

    #[test]
    fn title_and_workspace_matches_precede_body_hits_without_duplicates() {
        let metas = vec![
            meta("body-first", "完全不相关", "/tmp/other"),
            meta("ws-hit", "标题无关", "/tmp/My-Rust-Work"),
            meta("title-hit", "Rust 入门", "/tmp/plain"),
        ];
        let mut body = HashMap::new();
        body.insert("body-first".to_string(), body_hit("body-first", 9, "正文片段"));
        body.insert("title-hit".to_string(), body_hit("title-hit", 3, "标题里也有"));
        let hits = rank_hits(&metas, " RUST ", Some(&body));
        assert_eq!(ids(&hits), ["ws-hit", "title-hit", "body-first"]);
        let mut body_flags: Vec<bool> = hits
            .iter()
            .filter_map(|hit| match hit {
                Hit::Session { body_hit, .. } => Some(body_hit.is_some()),
                Hit::Body => None,
            })
            .collect();
        body_flags.sort_unstable();
        assert_eq!(body_flags, [false, false, true]);
        assert!(!hits.iter().any(|hit| matches!(hit, Hit::Body)));
    }

    #[test]
    fn archived_sessions_are_searchable_by_query_but_not_listed_when_empty() {
        let mut archived = meta("arch", "UniqueArchivedTitle", "/tmp/ws");
        archived.archived_at = Some(Utc::now());
        assert!(rank_hits(std::slice::from_ref(&archived), "", None).is_empty());
        assert_eq!(ids(&rank_hits(&[archived], "uniquearchived", None)), ["arch"]);
    }

    #[test]
    fn body_search_state_controls_action_row_and_body_snippets() {
        let metas =
            vec![meta("s1", "Title", "/tmp/ws"), meta("s2", "Other", PathBuf::from("/tmp/ws2").to_str().unwrap())];
        assert!(matches!(rank_hits(&metas, "none-of-these", None).as_slice(), [Hit::Body]));
        let empty = HashMap::new();
        assert!(rank_hits(&metas, "none-of-these", Some(&empty)).is_empty());

        let mut body = HashMap::new();
        body.insert("s2".to_string(), body_hit("s2", 42, "needle snippet"));
        let hits = rank_hits(&metas, "needle", Some(&body));
        assert_eq!(hits.len(), 1);
        match &hits[0] {
            Hit::Session { meta, body_hit } => {
                assert_eq!(meta.id, "s2");
                assert_eq!(body_hit.as_ref().map(|h| (h.seq, h.snippet.as_str())), Some((42, "needle snippet")));
            }
            Hit::Body => panic!("expected session hit"),
        }
    }

    #[test]
    fn session_results_respect_the_limit_and_skip_title_matches_when_filling_body() {
        let metas: Vec<_> = (0..70).map(|i| meta(&format!("m{i}"), "needle title", "/tmp/ws")).collect();
        let mut body = HashMap::new();
        for m in &metas {
            body.insert(m.id.clone(), body_hit(&m.id, 1, "needle in body"));
        }
        let hits = rank_hits(&metas, "needle", Some(&body));
        assert_eq!(hits.len(), LIMIT);
        assert!(hits.iter().all(|hit| matches!(hit, Hit::Session { body_hit: None, .. })));
    }
}
