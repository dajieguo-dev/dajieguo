//! 带搜索的模型选择器。
//!
//! 点开后弹层最上面是搜索框，下面按服务商分组列出模型；输入关键字，下面只留名字里带这些词的模型
//! （空格隔开的词要全部命中，不分大小写，显示名和模型 id 都算）。↑↓ 移动，回车选中，Esc 关掉。
//! 对话框里的模型选择和设置页里的默认模型共用它。

use std::rc::Rc;

use djg_core::ModelRef;
use gpui_kit::component::IndexPath;
use gpui_kit::component::list::{List, ListDelegate, ListState};
use gpui_kit::component::popover::{Popover, PopoverState};
use gpui_kit::component::searchable_list::SearchableListItemElement;
use gpui_kit::component::tooltip::Tooltip;

use crate::model::{Model, is_local};
use crate::prelude::*;

/// 弹层的宽度范围，和最高多高；宽高都按内容算，不超过上限也不超出窗口。
const MIN_WIDTH: f32 = 300.;
const MAX_WIDTH: f32 = 520.;
const MAX_HEIGHT: f32 = 380.;
/// 弹层左右留给窗口边缘的最小边距。
const VIEWPORT_MARGIN: f32 = 32.;
/// 下面三个量要和渲染出来的实际尺寸对上，列表才刚好装得下：搜索框那一行、服务商小标题、一行模型。
const SEARCH_ROW: f32 = 33.;
const HEADER_ROW: f32 = 24.;
const MODEL_ROW: f32 = 30.;
/// 列表上下留的边：`p_1` 的 8，再多留 4 做余量。内容刚好顶满时，差一两像素就会冒出一条用不上的滚动条。
const LIST_PADDING: f32 = 12.;
/// 宽度计算时的横向余量：列表 `p_1`(8) + 行内 `px_2`(16) + 勾选图标与间距(16) + 滚动条与安全余量(20)。
const ROW_CHROME_W: f32 = 60.;
/// 服务商标题行的横向余量：列表 `p_1`(8) + 行内 `px_2`(16) + 滚动条与安全余量(16)。
const HEADER_CHROME_W: f32 = 40.;

type PickHandler = dyn Fn(Option<ModelRef>, &mut Window, &mut App);

#[derive(IntoElement)]
pub struct ModelPicker {
    id: ElementId,
    model: Entity<Model>,
    trigger: Button,
    current: Option<ModelRef>,
    on_pick: Rc<PickHandler>,
    auto: bool,
    ready_only: bool,
    anchor: Anchor,
}

impl ModelPicker {
    /// `trigger` 是点开弹层的那个按钮；选中某个模型时调用 `on_pick`（选「自动选择」时参数是 `None`）。
    pub fn new(
        id: impl Into<ElementId>,
        model: &Entity<Model>,
        trigger: Button,
        current: Option<ModelRef>,
        on_pick: impl Fn(Option<ModelRef>, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            model: model.clone(),
            trigger,
            current,
            on_pick: Rc::new(on_pick),
            auto: false,
            ready_only: false,
            anchor: Anchor::TopLeft,
        }
    }

    /// 最前面多一项「自动选择」（设置页里的默认模型用）。
    pub fn with_auto(mut self) -> Self {
        self.auto = true;
        self
    }

    /// 还没配密钥的服务商，模型灰着不能选（对话里用；设置页里什么都可以先选好）。
    pub fn ready_only(mut self) -> Self {
        self.ready_only = true;
        self
    }

    /// 弹层向哪边展开：`TopLeft` 在按钮下面，`BottomLeft` 在按钮上面。
    pub fn anchor(mut self, anchor: Anchor) -> Self {
        self.anchor = anchor;
        self
    }
}

/// 弹层开着期间的列表状态；关掉就丢，下次打开搜索框又是空的。
#[derive(Default)]
struct Slot {
    list: Option<Entity<ListState<ModelList>>>,
}

impl RenderOnce for ModelPicker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let slot =
            window.use_keyed_state(SharedString::from(format!("{:?}-slot", self.id)), cx, |_, _| Slot::default());
        let Self { id, model, trigger, current, on_pick, auto, ready_only, anchor } = self;

        Popover::new(id)
            .anchor(anchor)
            .appearance(true)
            .p_0()
            .trigger(trigger)
            .on_open_change({
                let slot = slot.clone();
                move |open, _, cx| {
                    if !*open {
                        slot.update(cx, |slot, _| slot.list = None);
                    }
                }
            })
            .content(move |_, window, cx| {
                let list = match slot.read(cx).list.clone() {
                    Some(list) => list,
                    None => {
                        let groups = groups_of(model.read(cx), &current, auto, ready_only);
                        let height = height_of(&groups);
                        let width = width_of(&groups, window, cx);
                        let delegate = ModelList::new(groups, cx.entity(), on_pick.clone(), width, height);
                        let list = cx.new(|cx| ListState::new(delegate, window, cx).searchable(true));
                        // 光标先停在当前选中的模型上，列表长的话也滚到它
                        let cursor = list.read(cx).delegate().cursor;
                        list.update(cx, |list, cx| {
                            list.set_selected_index(cursor, window, cx);
                            list.scroll_to_selected_item(window, cx);
                            list.focus(window, cx);
                        });
                        slot.update(cx, |slot, _| slot.list = Some(list.clone()));
                        list
                    }
                };
                let (width, height) = {
                    let delegate = list.read(cx).delegate();
                    (delegate.width, delegate.height)
                };
                List::new(&list).p_1().w(px(width)).h(px(height)).search_placeholder(::djg_l10n::t!("搜索模型…"))
            })
    }
}

// ---- 数据 -------------------------------------------------------------------------------------

struct Row {
    label: SharedString,
    /// 小写的显示名和 id，搜索时拿来比对。
    haystack: String,
    /// `None` 是「自动选择」那一行。
    choice: Option<ModelRef>,
    checked: bool,
    disabled: bool,
}

struct Group {
    title: SharedString,
    rows: Vec<Row>,
}

fn groups_of(model: &Model, current: &Option<ModelRef>, auto: bool, ready_only: bool) -> Vec<Group> {
    let mut groups = Vec::new();
    if auto {
        groups.push(Group {
            title: ::djg_l10n::t!("默认").into(),
            rows: vec![Row {
                label: ::djg_l10n::t!("自动选择").into(),
                haystack: ::djg_l10n::t!("自动选择 auto").to_string(),
                choice: None,
                checked: current.is_none(),
                disabled: false,
            }],
        });
    }
    // 路由组作为虚拟模型排在服务商前面，用户可以直接当作单个模型来选。
    let active_groups: Vec<_> =
        model.core.config.get().routing_groups.iter().filter(|g| g.enabled && !g.members.is_empty()).cloned().collect();
    if !active_groups.is_empty() {
        let rows = active_groups
            .iter()
            .map(|g| {
                let choice = g.as_model_ref();
                let display = if g.name.trim().is_empty() { g.id.clone() } else { g.name.clone() };
                Row {
                    label: ::djg_l10n::t!("{name}（{strategy}）"; name: display, strategy: g.strategy.label()).into(),
                    haystack: format!("group/{} {} {}", g.id, g.name, g.strategy.label()).to_lowercase(),
                    checked: current.as_ref() == Some(&choice),
                    choice: Some(choice),
                    disabled: false,
                }
            })
            .collect();
        groups.push(Group { title: ::djg_l10n::t!("路由组").into(), rows });
    }
    for provider in model.providers().iter().filter(|p| !p.models.is_empty()) {
        let ready = !ready_only || provider.api_key.is_some() || is_local(provider);
        let title = if ready { provider.name.clone() } else { ::djg_l10n::t!("{} · 未配置密钥", provider.name) };
        let rows = provider
            .models
            .iter()
            .map(|info| {
                let choice = ModelRef::new(provider.id.clone(), info.id.clone());
                Row {
                    label: info.display_name().to_string().into(),
                    haystack: format!("{} {}", info.display_name(), info.id).to_lowercase(),
                    checked: current.as_ref() == Some(&choice),
                    choice: Some(choice),
                    disabled: !ready,
                }
            })
            .collect();
        groups.push(Group { title: title.into(), rows });
    }
    groups
}

/// 弹层的高度：按全部内容算好，输入关键字筛选时不跟着变，搜索框不会跳。
fn height_of(groups: &[Group]) -> f32 {
    let models: usize = groups.iter().map(|g| g.rows.len()).sum();
    let content = groups.len() as f32 * HEADER_ROW + models as f32 * MODEL_ROW;
    // 一个都没有时留出放提示的地方
    let least = HEADER_ROW + MODEL_ROW * 2.;
    (SEARCH_ROW + LIST_PADDING + content.max(least)).min(MAX_HEIGHT)
}

/// 弹层的宽度：按全部模型名和服务商标题的实际渲染宽度算好，筛选时不跟着跳，也不超过上限或窗口宽度。
fn width_of(groups: &[Group], window: &Window, cx: &App) -> f32 {
    let theme = cx.theme();
    let text_system = window.text_system();
    let base_font = theme.font_family.clone();
    let row_font_size = px(14.);
    let header_font_size = px(12.);
    let color = theme.foreground;

    let measure = |text: &SharedString, font_size: Pixels| -> f32 {
        let run = gpui_kit::TextRun {
            len: text.len(),
            font: gpui_kit::Font { family: base_font.clone(), ..Default::default() },
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        f32::from(text_system.shape_line(text.clone(), font_size, &[run], None).width)
    };

    let mut needed = MIN_WIDTH;
    for group in groups {
        needed = needed.max(measure(&group.title, header_font_size) + HEADER_CHROME_W);
        for row in &group.rows {
            needed = needed.max(measure(&row.label, row_font_size) + ROW_CHROME_W);
        }
    }
    clamp_width(needed, f32::from(window.viewport_size().width))
}

fn clamp_width(needed: f32, viewport_width: f32) -> f32 {
    let viewport_max = (viewport_width - VIEWPORT_MARGIN).max(MIN_WIDTH);
    needed.clamp(MIN_WIDTH, MAX_WIDTH.min(viewport_max)).ceil()
}

fn row_tooltip(row: &Row) -> SharedString {
    match &row.choice {
        Some(model) if model.model != row.label.as_ref() => {
            SharedString::from(format!("{} ({})", row.label, model.model))
        }
        _ => row.label.clone(),
    }
}

struct ModelList {
    groups: Vec<Group>,
    /// 当前搜索结果：（第几组，该组里留下的第几行们）。只有留下了行的组。
    shown: Vec<(usize, Vec<usize>)>,
    /// 键盘光标停在哪一行。
    cursor: Option<IndexPath>,
    width: f32,
    height: f32,
    popover: Entity<PopoverState>,
    pick: Rc<PickHandler>,
}

impl ModelList {
    fn new(groups: Vec<Group>, popover: Entity<PopoverState>, pick: Rc<PickHandler>, width: f32, height: f32) -> Self {
        let mut list = Self { groups, shown: Vec::new(), cursor: None, width, height, popover, pick };
        list.filter("");
        // 当前选中的那一行；都没选中就停在第一个能选的
        let at = |pred: &dyn Fn(&Row) -> bool| {
            list.shown.iter().enumerate().find_map(|(section, (g, rows))| {
                rows.iter()
                    .position(|r| pred(&list.groups[*g].rows[*r]))
                    .map(|row| IndexPath::new(row).section(section))
            })
        };
        list.cursor = at(&|r| r.checked).or_else(|| at(&|r| !r.disabled));
        list
    }

    /// 按关键字重新筛一遍：空格隔开的每个词都要出现在显示名或 id 里。
    fn filter(&mut self, query: &str) {
        let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        self.shown = self
            .groups
            .iter()
            .enumerate()
            .filter_map(|(g, group)| {
                let rows: Vec<usize> = group
                    .rows
                    .iter()
                    .enumerate()
                    .filter(|(_, row)| words.iter().all(|w| row.haystack.contains(w.as_str())))
                    .map(|(r, _)| r)
                    .collect();
                (!rows.is_empty()).then_some((g, rows))
            })
            .collect();
    }

    fn row(&self, ix: IndexPath) -> Option<&Row> {
        let (g, rows) = self.shown.get(ix.section)?;
        self.groups[*g].rows.get(*rows.get(ix.row)?)
    }
}

impl ListDelegate for ModelList {
    type Item = SearchableListItemElement;

    fn perform_search(&mut self, query: &str, _: &mut Window, _: &mut Context<ListState<Self>>) -> Task<()> {
        self.filter(query);
        Task::ready(())
    }

    fn sections_count(&self, _: &App) -> usize {
        self.shown.len()
    }

    fn items_count(&self, section: usize, _: &App) -> usize {
        self.shown.get(section).map_or(0, |(_, rows)| rows.len())
    }

    fn render_item(&mut self, ix: IndexPath, _: &mut Window, _: &mut Context<ListState<Self>>) -> Option<Self::Item> {
        let row = self.row(ix)?;
        let tip = row_tooltip(row);
        Some(
            SearchableListItemElement::new(ix.row).checked(row.checked).disabled(row.disabled).child(
                div()
                    .id(SharedString::from(format!("model-row-{}-{}", ix.section, ix.row)))
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .child(row.label.clone()),
            ),
        )
    }

    fn render_section_header(
        &mut self,
        section: usize,
        _: &mut Window,
        cx: &mut Context<ListState<Self>>,
    ) -> Option<impl IntoElement> {
        let (g, _) = self.shown.get(section)?;
        let title = self.groups[*g].title.clone();
        Some(
            div()
                .h(px(HEADER_ROW))
                .px_2()
                .flex()
                .items_center()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(
                    div()
                        .id(SharedString::from(format!("model-section-{section}")))
                        .min_w_0()
                        .truncate()
                        .tooltip(move |window, cx| Tooltip::new(title.clone()).build(window, cx))
                        .child(self.groups[*g].title.clone()),
                ),
        )
    }

    fn render_empty(&mut self, _: &mut Window, cx: &mut Context<ListState<Self>>) -> impl IntoElement {
        let text = if self.groups.is_empty() {
            ::djg_l10n::t!("还没有可用的模型，先到设置里添加")
        } else {
            ::djg_l10n::t!("没有匹配的模型")
        };
        h_flex()
            .size_full()
            .items_center()
            .justify_center()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(text)
    }

    fn set_selected_index(&mut self, ix: Option<IndexPath>, _: &mut Window, _: &mut Context<ListState<Self>>) {
        self.cursor = ix;
    }

    fn confirm(&mut self, _: bool, window: &mut Window, cx: &mut Context<ListState<Self>>) {
        let Some(row) = self.cursor.and_then(|ix| self.row(ix)) else { return };
        if row.disabled {
            return;
        }
        let choice = row.choice.clone();
        let (popover, pick) = (self.popover.clone(), self.pick.clone());
        // 晚一拍再关弹层、交回选择：别在列表自己的更新里去动别的实体
        window.defer(cx, move |window, cx| {
            popover.update(cx, |popover, cx| popover.dismiss(window, cx));
            pick(choice, window, cx);
        });
    }
}

#[cfg(test)]
mod tests {
    use djg_core::ModelRef;

    use super::{MAX_WIDTH, MIN_WIDTH, Row, clamp_width, row_tooltip};

    #[test]
    fn clamp_width_respects_bounds_and_viewport() {
        assert_eq!(clamp_width(120., 1280.), MIN_WIDTH);
        assert_eq!(clamp_width(412.2, 1280.), 413.);
        assert_eq!(clamp_width(800., 1280.), MAX_WIDTH);
        assert_eq!(clamp_width(500., 420.), 388.);
        assert_eq!(clamp_width(500., 280.), MIN_WIDTH);
    }

    #[test]
    fn row_tooltip_includes_model_id_when_different() {
        let same = Row {
            label: "claude-sonnet-4-5".into(),
            haystack: String::new(),
            choice: Some(ModelRef::new("anthropic", "claude-sonnet-4-5")),
            checked: false,
            disabled: false,
        };
        assert_eq!(row_tooltip(&same).as_ref(), "claude-sonnet-4-5");

        let diff = Row {
            label: "Claude Sonnet 4.5".into(),
            haystack: String::new(),
            choice: Some(ModelRef::new("anthropic", "claude-sonnet-4-5-20250929")),
            checked: false,
            disabled: false,
        };
        assert_eq!(row_tooltip(&diff).as_ref(), "Claude Sonnet 4.5 (claude-sonnet-4-5-20250929)");

        let auto =
            Row {
                label: "自动选择".into(), haystack: String::new(), choice: None, checked: false, disabled: false
            };
        assert_eq!(row_tooltip(&auto).as_ref(), "自动选择");
    }
}
