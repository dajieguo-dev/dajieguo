//! 透明监控面板：统一查看「网络请求」「运行审计」「隐私与状态」。
//!
//! - 网络请求：默认关闭，开启后记录全部 HTTP 请求（含更新检查、模型服务、MCP、网页抓取、价格库），
//!   支持敏感头展示脱敏、JSON 格式化、导出、自动清理与内容截断。
//! - 运行审计：默认关闭，开启后记录工具调用、权限审批、配置变更、上下文压缩、路由切换与轮次结束等，
//!   同样支持导出、自动清理与内容截断。
//! - 隐私与状态：展示内存中脱敏命中记录（不含原值）、当前生效的代理/沙箱/权限策略及本机数据文件位置。

use std::time::Duration;

use chrono::{Local, TimeZone};
use djg_plugins::auditlog::{AuditEntry, AuditKind};
use djg_plugins::netlog::{NetworkEntry, NetworkLogStats, NetworkSource, format_json_if_valid, mask_sensitive_headers};
use gpui_kit::component::ActiveTheme;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::switch::Switch;

use crate::kit::{self, Segmented, card, field, hint, mono, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::settings::update_config;
use crate::theme::Tone;

const LOAD_LIMIT: usize = 500;

fn network_entry_matches(e: &NetworkEntry, source: Option<NetworkSource>, status: StatusFilter, query: &str) -> bool {
    if let Some(src) = source
        && e.source != src
    {
        return false;
    }
    match status {
        StatusFilter::All => {}
        StatusFilter::Ok => {
            if e.error.is_some() || e.status.is_some_and(|s| s >= 400) {
                return false;
            }
        }
        StatusFilter::Error => {
            if e.error.is_none() && e.status.is_none_or(|s| s < 400) {
                return false;
            }
        }
    }
    query.is_empty()
        || e.url.to_lowercase().contains(query)
        || e.method.to_lowercase().contains(query)
        || e.label.to_lowercase().contains(query)
        || e.request_body.to_lowercase().contains(query)
        || e.response_body.to_lowercase().contains(query)
        || e.error.as_deref().is_some_and(|s| s.to_lowercase().contains(query))
}

fn audit_entry_matches(e: &AuditEntry, kind: Option<AuditKind>, status: StatusFilter, query: &str) -> bool {
    if let Some(kind) = kind
        && e.kind != kind
    {
        return false;
    }
    match status {
        StatusFilter::All => {}
        StatusFilter::Ok if e.is_error => return false,
        StatusFilter::Error if !e.is_error => return false,
        _ => {}
    }
    query.is_empty()
        || e.target.to_lowercase().contains(query)
        || e.summary.to_lowercase().contains(query)
        || e.detail.to_lowercase().contains(query)
        || e.session_id.as_deref().is_some_and(|s| s.to_lowercase().contains(query))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MonitorTab {
    Network,
    Audit,
    Status,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StatusFilter {
    All,
    Ok,
    Error,
}

pub(crate) struct NetworkMonitor {
    model: Entity<Model>,
    tab: MonitorTab,
    // 网络请求
    entries: Vec<NetworkEntry>,
    stats: NetworkLogStats,
    last_revision: u64,
    selected_id: Option<String>,
    source_filter: Option<NetworkSource>,
    status_filter: StatusFilter,
    show_config: bool,
    mask_headers: bool,
    pretty_json: bool,
    search_input: Entity<InputState>,
    max_entries_input: Entity<InputState>,
    max_age_days_input: Entity<InputState>,
    max_storage_mb_input: Entity<InputState>,
    max_body_kb_input: Entity<InputState>,
    // 运行审计
    audit_entries: Vec<AuditEntry>,
    audit_stats: NetworkLogStats,
    audit_revision: u64,
    audit_selected_id: Option<String>,
    audit_kind_filter: Option<AuditKind>,
    audit_status_filter: StatusFilter,
    audit_show_config: bool,
    audit_search_input: Entity<InputState>,
    audit_max_entries_input: Entity<InputState>,
    audit_max_age_days_input: Entity<InputState>,
    audit_max_storage_mb_input: Entity<InputState>,
    audit_max_body_kb_input: Entity<InputState>,
    // 完整性核验（当前可执行文件 SHA-256）
    exe_sha256: Option<String>,
    exe_hashing: bool,
    exe_hash_error: Option<String>,
    _watch: Task<()>,
    _subs: Vec<Subscription>,
}

impl NetworkMonitor {
    pub(crate) fn new(model: Entity<Model>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let cfg = model.read(cx).core.config.get();
        let net = cfg.network.clone();
        let audit = cfg.audit.clone();

        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("筛选 URL、标签、正文或错误…")));
        let max_entries_input =
            cx.new(|cx| InputState::new(window, cx).default_value(net.monitor_max_entries.to_string()));
        let max_age_days_input =
            cx.new(|cx| InputState::new(window, cx).default_value(net.monitor_max_age_days.to_string()));
        let max_storage_mb_input =
            cx.new(|cx| InputState::new(window, cx).default_value(net.monitor_max_storage_mb.to_string()));
        let max_body_kb_input =
            cx.new(|cx| InputState::new(window, cx).default_value(net.monitor_max_body_kb.to_string()));

        let audit_search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(::djg_l10n::t!("筛选工具名、摘要、参数或会话 ID…")));
        let audit_max_entries_input =
            cx.new(|cx| InputState::new(window, cx).default_value(audit.max_entries.to_string()));
        let audit_max_age_days_input =
            cx.new(|cx| InputState::new(window, cx).default_value(audit.max_age_days.to_string()));
        let audit_max_storage_mb_input =
            cx.new(|cx| InputState::new(window, cx).default_value(audit.max_storage_mb.to_string()));
        let audit_max_body_kb_input =
            cx.new(|cx| InputState::new(window, cx).default_value(audit.max_body_kb.to_string()));

        let mut subs = Vec::new();
        subs.push(cx.subscribe(&search_input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        }));
        subs.push(cx.subscribe(&audit_search_input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        }));

        let watch_net = model.read(cx).core.netlog.clone();
        let watch_audit = model.read(cx).core.auditlog.clone();
        let watch = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(900)).await;
                let net_rev = watch_net.revision();
                let audit_rev = watch_audit.revision();
                let alive = this
                    .update(cx, |this, cx| {
                        let mut changed = false;
                        if this.last_revision != net_rev {
                            this.reload_network(cx);
                            changed = true;
                        }
                        if this.audit_revision != audit_rev {
                            this.reload_audit(cx);
                            changed = true;
                        }
                        if changed {
                            cx.notify();
                        }
                    })
                    .is_ok();
                if !alive {
                    break;
                }
            }
        });

        let mut this = Self {
            model,
            tab: MonitorTab::Network,
            entries: Vec::new(),
            stats: NetworkLogStats::default(),
            last_revision: u64::MAX,
            selected_id: None,
            source_filter: None,
            status_filter: StatusFilter::All,
            show_config: false,
            mask_headers: true,
            pretty_json: true,
            search_input,
            max_entries_input,
            max_age_days_input,
            max_storage_mb_input,
            max_body_kb_input,
            audit_entries: Vec::new(),
            audit_stats: NetworkLogStats::default(),
            audit_revision: u64::MAX,
            audit_selected_id: None,
            audit_kind_filter: None,
            audit_status_filter: StatusFilter::All,
            audit_show_config: false,
            audit_search_input,
            audit_max_entries_input,
            audit_max_age_days_input,
            audit_max_storage_mb_input,
            audit_max_body_kb_input,
            exe_sha256: None,
            exe_hashing: false,
            exe_hash_error: None,
            _watch: watch,
            _subs: subs,
        };
        this.reload_network(cx);
        this.reload_audit(cx);
        this
    }

    fn reload_network(&mut self, cx: &mut Context<Self>) {
        let netlog = self.model.read(cx).core.netlog.clone();
        self.last_revision = netlog.revision();
        self.stats = netlog.stats();
        self.entries = netlog.load_recent(LOAD_LIMIT);
        if let Some(sel) = self.selected_id.as_deref()
            && !self.entries.iter().any(|e| e.id == sel)
        {
            self.selected_id = None;
        }
        cx.notify();
    }

    fn reload_audit(&mut self, cx: &mut Context<Self>) {
        let auditlog = self.model.read(cx).core.auditlog.clone();
        self.audit_revision = auditlog.revision();
        self.audit_stats = auditlog.stats();
        self.audit_entries = auditlog.load_recent(LOAD_LIMIT);
        if let Some(sel) = self.audit_selected_id.as_deref()
            && !self.audit_entries.iter().any(|e| e.id == sel)
        {
            self.audit_selected_id = None;
        }
        cx.notify();
    }

    fn sync_network_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        let net = self.model.read(cx).core.config.get().network.clone();
        self.max_entries_input.update(cx, |s, cx| s.set_value(net.monitor_max_entries.to_string(), window, cx));
        self.max_age_days_input.update(cx, |s, cx| s.set_value(net.monitor_max_age_days.to_string(), window, cx));
        self.max_storage_mb_input.update(cx, |s, cx| s.set_value(net.monitor_max_storage_mb.to_string(), window, cx));
        self.max_body_kb_input.update(cx, |s, cx| s.set_value(net.monitor_max_body_kb.to_string(), window, cx));
    }

    fn sync_audit_inputs(&self, window: &mut Window, cx: &mut Context<Self>) {
        let audit = self.model.read(cx).core.config.get().audit.clone();
        self.audit_max_entries_input.update(cx, |s, cx| s.set_value(audit.max_entries.to_string(), window, cx));
        self.audit_max_age_days_input.update(cx, |s, cx| s.set_value(audit.max_age_days.to_string(), window, cx));
        self.audit_max_storage_mb_input.update(cx, |s, cx| s.set_value(audit.max_storage_mb.to_string(), window, cx));
        self.audit_max_body_kb_input.update(cx, |s, cx| s.set_value(audit.max_body_kb.to_string(), window, cx));
    }

    fn save_network_policy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parse =
            |input: &Entity<InputState>, cx: &App| -> Option<u32> { input.read(cx).value().trim().parse::<u32>().ok() };
        let (Some(max_entries), Some(max_age_days), Some(max_storage_mb), Some(max_body_kb)) = (
            parse(&self.max_entries_input, cx),
            parse(&self.max_age_days_input, cx),
            parse(&self.max_storage_mb_input, cx),
            parse(&self.max_body_kb_input, cx),
        ) else {
            kit::warn(window, cx, ::djg_l10n::t!("请输入非负整数（0 表示不限制）。"));
            return;
        };
        let model = self.model.clone();
        update_config(&model, window, cx, move |c| {
            c.network.monitor_max_entries = max_entries;
            c.network.monitor_max_age_days = max_age_days;
            c.network.monitor_max_storage_mb = max_storage_mb;
            c.network.monitor_max_body_kb = max_body_kb;
        });
        let netlog = model.read(cx).core.netlog.clone();
        let _ = netlog.prune();
        self.reload_network(cx);
        kit::ok(window, cx, ::djg_l10n::t!("已保存监控策略"));
    }

    fn save_audit_policy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let parse =
            |input: &Entity<InputState>, cx: &App| -> Option<u32> { input.read(cx).value().trim().parse::<u32>().ok() };
        let (Some(max_entries), Some(max_age_days), Some(max_storage_mb), Some(max_body_kb)) = (
            parse(&self.audit_max_entries_input, cx),
            parse(&self.audit_max_age_days_input, cx),
            parse(&self.audit_max_storage_mb_input, cx),
            parse(&self.audit_max_body_kb_input, cx),
        ) else {
            kit::warn(window, cx, ::djg_l10n::t!("请输入非负整数（0 表示不限制）。"));
            return;
        };
        let model = self.model.clone();
        update_config(&model, window, cx, move |c| {
            c.audit.max_entries = max_entries;
            c.audit.max_age_days = max_age_days;
            c.audit.max_storage_mb = max_storage_mb;
            c.audit.max_body_kb = max_body_kb;
        });
        let auditlog = model.read(cx).core.auditlog.clone();
        let _ = auditlog.prune();
        self.reload_audit(cx);
        kit::ok(window, cx, ::djg_l10n::t!("已保存审计策略"));
    }

    fn filtered_network(&self, cx: &App) -> Vec<&NetworkEntry> {
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        self.entries
            .iter()
            .filter(|e| network_entry_matches(e, self.source_filter, self.status_filter, &query))
            .collect()
    }

    fn filtered_audit(&self, cx: &App) -> Vec<&AuditEntry> {
        let query = self.audit_search_input.read(cx).value().trim().to_lowercase();
        self.audit_entries
            .iter()
            .filter(|e| audit_entry_matches(e, self.audit_kind_filter, self.audit_status_filter, &query))
            .collect()
    }

    fn render_top_tabs(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let this = cx.entity();
        let tab_ix = match self.tab {
            MonitorTab::Network => 0,
            MonitorTab::Audit => 1,
            MonitorTab::Status => 2,
        };
        h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("透明监控")))
            .child(
                Segmented::new(
                    "netmon-main-tabs",
                    [::djg_l10n::t!("网络请求"), ::djg_l10n::t!("运行审计"), ::djg_l10n::t!("隐私与状态")],
                    tab_ix,
                )
                .compact()
                .on_select(move |&ix, _, cx| {
                    this.update(cx, |this, cx| {
                        this.tab = match ix {
                            1 => MonitorTab::Audit,
                            2 => MonitorTab::Status,
                            _ => MonitorTab::Network,
                        };
                        cx.notify();
                    });
                }),
            )
    }

    // ---- Tab 1: 网络请求 -------------------------------------------------------------------------

    fn render_network_header(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let this = cx.entity();
        let enabled = self.model.read(cx).core.config.get().network.monitor_enabled;
        let netlog = self.model.read(cx).core.netlog.clone();
        let stats_text = ::djg_l10n::t!(
            "共 {count} 条 · {size}";
            count: self.stats.count,
            size: kit::file_size(self.stats.bytes)
        );
        let dir = netlog
            .file_path()
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.model.read(cx).core.paths.network_dir());

        h_flex()
            .px_3()
            .py_1p5()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(if enabled {
                        tag(Tone::Good, ::djg_l10n::t!("记录中"), cx)
                    } else {
                        tag(Tone::Quiet, ::djg_l10n::t!("已关闭"), cx)
                    })
                    .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(stats_text)),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .flex_shrink_0()
                    .child({
                        let model = self.model.clone();
                        let this = this.clone();
                        Switch::new("netmon-toggle").checked(enabled).on_click(move |on, window, cx| {
                            let on = *on;
                            update_config(&model, window, cx, move |c| {
                                c.network.monitor_enabled = on;
                            });
                            this.update(cx, |this, cx| this.reload_network(cx));
                        })
                    })
                    .child({
                        let this = this.clone();
                        let active = self.mask_headers;
                        Button::new("netmon-mask")
                            .xsmall()
                            .outline()
                            .label(if active { ::djg_l10n::t!("脱敏头") } else { ::djg_l10n::t!("原始头") })
                            .tooltip(::djg_l10n::t!("切换界面展示时是否隐藏敏感请求头（Authorization / API Key 等）"))
                            .on_click(move |_, _, cx| {
                                this.update(cx, |this, cx| {
                                    this.mask_headers = !this.mask_headers;
                                    cx.notify();
                                });
                            })
                    })
                    .child({
                        let this = this.clone();
                        Button::new("netmon-pretty")
                            .xsmall()
                            .outline()
                            .label(if self.pretty_json { "JSON✓" } else { "JSON" })
                            .tooltip(::djg_l10n::t!("切换是否自动格式化合法的 JSON 正文"))
                            .on_click(move |_, _, cx| {
                                this.update(cx, |this, cx| {
                                    this.pretty_json = !this.pretty_json;
                                    cx.notify();
                                });
                            })
                    })
                    .child({
                        let this = this.clone();
                        Button::new("netmon-config")
                            .xsmall()
                            .outline()
                            .icon(IconName::SlidersHorizontal)
                            .tooltip(::djg_l10n::t!("配置清理与截断"))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| {
                                    this.show_config = !this.show_config;
                                    if this.show_config {
                                        this.sync_network_inputs(window, cx);
                                    }
                                    cx.notify();
                                });
                            })
                    })
                    .child({
                        let this = this.clone();
                        Button::new("netmon-export")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Download)
                            .tooltip(::djg_l10n::t!("导出当前筛选结果（JSONL）"))
                            .on_click(move |_, window, cx| {
                                let (export_dir, text) = this.update(cx, |this, cx| {
                                    let dir = this.model.read(cx).core.paths.network_dir();
                                    let lines: Vec<String> = this
                                        .filtered_network(cx)
                                        .into_iter()
                                        .map(|e| {
                                            let mut copy = e.clone();
                                            if this.mask_headers {
                                                copy.request_headers = mask_sensitive_headers(&copy.request_headers);
                                                copy.response_headers = mask_sensitive_headers(&copy.response_headers);
                                            }
                                            serde_json::to_string(&copy).unwrap_or_default()
                                        })
                                        .filter(|l| !l.is_empty())
                                        .collect();
                                    (dir, lines.join("\n"))
                                });
                                let _ = std::fs::create_dir_all(&export_dir);
                                kit::save_text(&export_dir, "network-requests.jsonl", text, window, cx);
                            })
                    })
                    .child({
                        let this = this.clone();
                        Button::new("netmon-refresh")
                            .xsmall()
                            .ghost()
                            .icon(IconName::RotateCcw)
                            .tooltip(::djg_l10n::t!("刷新"))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.reload_network(cx)))
                    })
                    .child({
                        let netlog = netlog.clone();
                        let this = this.clone();
                        Button::new("netmon-prune")
                            .xsmall()
                            .outline()
                            .label(::djg_l10n::t!("清理"))
                            .tooltip(::djg_l10n::t!("按当前策略清理过期或超量记录"))
                            .on_click(move |_, window, cx| {
                                match netlog.prune() {
                                    Ok(res) => {
                                        kit::ok(window, cx, ::djg_l10n::t!("已清理 {n} 条记录"; n: res.removed_entries))
                                    }
                                    Err(e) => kit::fail(window, cx, ::djg_l10n::t!("清理失败：{e}"; e: e)),
                                }
                                this.update(cx, |this, cx| this.reload_network(cx));
                            })
                    })
                    .child({
                        let netlog = netlog.clone();
                        let this = this.clone();
                        Button::new("netmon-clear")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Trash)
                            .tooltip(::djg_l10n::t!("清空全部记录"))
                            .on_click(move |_, window, cx| {
                                let netlog = netlog.clone();
                                let this = this.clone();
                                kit::confirm(
                                    window,
                                    cx,
                                    ::djg_l10n::t!("清空网络监控记录"),
                                    ::djg_l10n::t!("确定要删除全部已记录的网络请求吗？此操作无法撤销。"),
                                    ::djg_l10n::t!("清空"),
                                    true,
                                    move |window, cx| {
                                        if let Err(e) = netlog.clear() {
                                            kit::fail(window, cx, ::djg_l10n::t!("清空失败：{e}"; e: e));
                                        }
                                        this.update(cx, |this, cx| this.reload_network(cx));
                                    },
                                );
                            })
                    })
                    .child(
                        Button::new("netmon-reveal")
                            .xsmall()
                            .ghost()
                            .icon(IconName::FolderOpen)
                            .tooltip(kit::reveal_label())
                            .on_click(move |_, window, cx| {
                                let _ = std::fs::create_dir_all(&dir);
                                if dir.exists() {
                                    cx.reveal_path(&dir);
                                } else {
                                    kit::fail(window, cx, ::djg_l10n::t!("记录目录不存在"));
                                }
                            }),
                    ),
            )
    }

    fn render_network_config_card(&self, cx: &mut Context<Self>) -> Div {
        let this = cx.entity();
        div().px_3().pt_2().child(
            card(cx)
                .child(div().text_xs().font_semibold().child(::djg_l10n::t!("自动清理与内容截断")))
                .child(note(
                    ::djg_l10n::t!("默认不开启。开启后将记录全部网络请求内容（含请求头与正文，可能包含 API Key），仅保存在本机数据目录且权限为 0600，不会上传。"),
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(div().flex_1().min_w(px(120.)).child(field(
                            ::djg_l10n::t!("最多条数（0 不限）"),
                            Input::new(&self.max_entries_input),
                        )))
                        .child(div().flex_1().min_w(px(120.)).child(field(
                            ::djg_l10n::t!("保留天数（0 不限）"),
                            Input::new(&self.max_age_days_input),
                        )))
                        .child(div().flex_1().min_w(px(120.)).child(field(
                            ::djg_l10n::t!("大小上限 MB（0 不限）"),
                            Input::new(&self.max_storage_mb_input),
                        )))
                        .child(div().flex_1().min_w(px(120.)).child(field(
                            ::djg_l10n::t!("内容截断 KB（0 不限）"),
                            Input::new(&self.max_body_kb_input),
                        ))),
                )
                .child(
                    h_flex().justify_end().gap_2().child(
                        Button::new("netmon-save-policy")
                            .xsmall()
                            .primary()
                            .label(::djg_l10n::t!("保存并应用"))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| this.save_network_policy(window, cx));
                            }),
                    ),
                ),
        )
    }

    fn render_network_filters(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let this = cx.entity();
        let source_index = match self.source_filter {
            None => 0,
            Some(NetworkSource::Llm) => 1,
            Some(NetworkSource::Gateway) => 2,
            Some(NetworkSource::Mcp) => 3,
            Some(NetworkSource::WebFetch) => 4,
            Some(NetworkSource::Update) => 5,
            Some(NetworkSource::Pricing) => 6,
            Some(NetworkSource::Other) => 7,
        };
        let status_index = match self.status_filter {
            StatusFilter::All => 0,
            StatusFilter::Ok => 1,
            StatusFilter::Error => 2,
        };
        v_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(Input::new(&self.search_input).cleanable(true)))
                    .child(
                        Segmented::new(
                            "netmon-status",
                            [::djg_l10n::t!("全部"), ::djg_l10n::t!("成功"), ::djg_l10n::t!("异常")],
                            status_index,
                        )
                        .compact()
                        .on_select({
                            let this = this.clone();
                            move |&ix, _, cx| {
                                this.update(cx, |this, cx| {
                                    this.status_filter = match ix {
                                        1 => StatusFilter::Ok,
                                        2 => StatusFilter::Error,
                                        _ => StatusFilter::All,
                                    };
                                    cx.notify();
                                });
                            }
                        }),
                    ),
            )
            .child(
                Segmented::new(
                    "netmon-source",
                    [
                        ::djg_l10n::t!("全部"),
                        ::djg_l10n::t!("模型"),
                        ::djg_l10n::t!("网关"),
                        "MCP",
                        ::djg_l10n::t!("网页"),
                        ::djg_l10n::t!("更新"),
                        ::djg_l10n::t!("价格"),
                        ::djg_l10n::t!("其他"),
                    ],
                    source_index,
                )
                .compact()
                .on_select(move |&ix, _, cx| {
                    this.update(cx, |this, cx| {
                        this.source_filter = match ix {
                            1 => Some(NetworkSource::Llm),
                            2 => Some(NetworkSource::Gateway),
                            3 => Some(NetworkSource::Mcp),
                            4 => Some(NetworkSource::WebFetch),
                            5 => Some(NetworkSource::Update),
                            6 => Some(NetworkSource::Pricing),
                            7 => Some(NetworkSource::Other),
                            _ => None,
                        };
                        cx.notify();
                    });
                }),
            )
    }

    fn render_network_row(&self, entry: &NetworkEntry, this: Entity<Self>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let selected = self.selected_id.as_deref() == Some(entry.id.as_str());
        let id = entry.id.clone();
        let status_tone = if entry.error.is_some() || entry.status.is_some_and(|s| s >= 400) {
            Tone::Bad
        } else if entry.status.is_some_and(|s| (200..300).contains(&s)) {
            Tone::Good
        } else {
            Tone::Quiet
        };
        let status_label = match (entry.status, entry.error.is_some()) {
            (Some(s), _) => s.to_string(),
            (None, true) => ::djg_l10n::t!("错误").to_string(),
            (None, false) => "—".to_string(),
        };
        let time_str = format_time(entry.timestamp_ms);
        let size_str =
            format!("{} → {}", kit::file_size(entry.request_bytes as u64), kit::file_size(entry.response_bytes as u64));
        let truncated = entry.request_truncated || entry.response_truncated;

        v_flex()
            .id(SharedString::from(format!("netmon-row-{}", entry.id)))
            .px_3()
            .py_2()
            .gap_1()
            .cursor_pointer()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .bg(if selected { theme.accent } else { theme.background })
            .hover(|s| s.bg(theme.accent.opacity(0.6)))
            .on_click(move |_, _, cx| {
                this.update(cx, |this, cx| {
                    this.selected_id =
                        if this.selected_id.as_deref() == Some(id.as_str()) { None } else { Some(id.clone()) };
                    cx.notify();
                });
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(tag(Tone::Quiet, entry.method.clone(), cx))
                    .child(tag(status_tone, status_label, cx))
                    .child(tag(Tone::Quiet, entry.source.label(), cx))
                    .child(div().flex_1().min_w_0().truncate().text_xs().child(entry.url.clone()))
                    .when(truncated, |d| d.child(tag(Tone::Warn, ::djg_l10n::t!("已截断"), cx))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().child(time_str))
                    .when(!entry.label.is_empty(), |d| d.child(div().truncate().child(entry.label.clone())))
                    .child(div().flex_1())
                    .child(div().child(kit::duration_ms(entry.duration_ms)))
                    .child(div().child(size_str)),
            )
            .into_any_element()
    }

    fn render_network_detail(&self, entry: &NetworkEntry, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let req_headers_raw = if self.mask_headers {
            mask_sensitive_headers(&entry.request_headers)
        } else {
            entry.request_headers.clone()
        };
        let resp_headers_raw = if self.mask_headers {
            mask_sensitive_headers(&entry.response_headers)
        } else {
            entry.response_headers.clone()
        };
        let req_headers = format_headers(&req_headers_raw);
        let resp_headers = format_headers(&resp_headers_raw);
        let req_body =
            if self.pretty_json { format_json_if_valid(&entry.request_body) } else { entry.request_body.clone() };
        let resp_body =
            if self.pretty_json { format_json_if_valid(&entry.response_body) } else { entry.response_body.clone() };

        let req_title = if entry.request_truncated {
            ::djg_l10n::t!("请求体（已截断，原始 {size}）"; size: kit::file_size(entry.request_bytes as u64))
        } else {
            ::djg_l10n::t!("请求体（{size}）"; size: kit::file_size(entry.request_bytes as u64))
        };
        let resp_title = if entry.response_truncated {
            ::djg_l10n::t!("响应体（已截断，原始 {size}）"; size: kit::file_size(entry.response_bytes as u64))
        } else {
            ::djg_l10n::t!("响应体（{size}）"; size: kit::file_size(entry.response_bytes as u64))
        };
        let meta = format!(
            "{} · {} · {}{}",
            format_time(entry.timestamp_ms),
            entry.source.label(),
            kit::duration_ms(entry.duration_ms),
            if entry.label.is_empty() { String::new() } else { format!(" · {}", entry.label) }
        );
        let url_copy = entry.url.clone();
        let req_copy = req_body.clone();
        let resp_copy = resp_body.clone();

        v_flex()
            .id("netmon-detail-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_3()
            .gap_3()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.25))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .child(div().text_xs().font_semibold().child(::djg_l10n::t!("请求详情")))
                    .child(
                        Button::new("netmon-copy-url").xsmall().outline().label(::djg_l10n::t!("复制 URL")).on_click(
                            move |_, window, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(url_copy.clone()));
                                kit::ok(window, cx, ::djg_l10n::t!("已复制"));
                            },
                        ),
                    ),
            )
            .child(note(meta, cx))
            .child(mono(format!("{} {}", entry.method, entry.url), cx).text_xs())
            .when_some(entry.error.as_ref(), |d, err| {
                d.child(div().text_xs().text_color(theme.danger).child(err.clone()))
            })
            .when(!req_headers.is_empty(), |d| d.child(detail_block(::djg_l10n::t!("请求头"), req_headers, None, cx)))
            .when(!req_body.is_empty(), |d| {
                d.child(detail_block(req_title, req_body, Some(("netmon-copy-req", req_copy)), cx))
            })
            .when(!resp_headers.is_empty(), |d| d.child(detail_block(::djg_l10n::t!("响应头"), resp_headers, None, cx)))
            .when(!resp_body.is_empty(), |d| {
                d.child(detail_block(resp_title, resp_body, Some(("netmon-copy-resp", resp_copy)), cx))
            })
    }

    fn render_network_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let enabled = self.model.read(cx).core.config.get().network.monitor_enabled;
        let this = cx.entity();
        let filtered: Vec<NetworkEntry> = self.filtered_network(cx).into_iter().cloned().collect();
        let rows: Vec<AnyElement> =
            filtered.iter().map(|entry| self.render_network_row(entry, this.clone(), cx)).collect();
        let selected = self.selected_id.as_deref().and_then(|id| self.entries.iter().find(|e| e.id == id)).cloned();

        v_flex()
            .flex_1()
            .min_h_0()
            .child(self.render_network_header(cx))
            .when(self.show_config, |d| d.child(self.render_network_config_card(cx)))
            .child(self.render_network_filters(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(if rows.is_empty() {
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .p_6()
                            .child(hint(
                                if !enabled && self.entries.is_empty() {
                                    ::djg_l10n::t!("网络监控默认关闭。打开右上角开关后，将记录所有网络请求（包括更新检查、模型服务、MCP、网页抓取与价格库）。")
                                } else {
                                    ::djg_l10n::t!("暂无匹配的网络请求记录。")
                                },
                                cx,
                            ))
                            .into_any_element()
                    } else {
                        div()
                            .id("netmon-list-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .children(rows)
                            .into_any_element()
                    })
                    .when_some(selected, |d, entry| {
                        d.child(
                            div()
                                .h(px(280.))
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .child(self.render_network_detail(&entry, cx)),
                        )
                    }),
            )
            .into_any_element()
    }

    // ---- Tab 2: 运行审计 -------------------------------------------------------------------------

    fn render_audit_header(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let this = cx.entity();
        let enabled = self.model.read(cx).core.config.get().audit.enabled;
        let auditlog = self.model.read(cx).core.auditlog.clone();
        let stats_text = ::djg_l10n::t!(
            "共 {count} 条 · {size}";
            count: self.audit_stats.count,
            size: kit::file_size(self.audit_stats.bytes)
        );
        let dir = auditlog
            .file_path()
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| self.model.read(cx).core.paths.audit_dir());

        h_flex()
            .px_3()
            .py_1p5()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(if enabled {
                        tag(Tone::Good, ::djg_l10n::t!("记录中"), cx)
                    } else {
                        tag(Tone::Quiet, ::djg_l10n::t!("已关闭"), cx)
                    })
                    .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(stats_text)),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .flex_shrink_0()
                    .child({
                        let model = self.model.clone();
                        let this = this.clone();
                        Switch::new("audit-toggle").checked(enabled).on_click(move |on, window, cx| {
                            let on = *on;
                            update_config(&model, window, cx, move |c| {
                                c.audit.enabled = on;
                            });
                            this.update(cx, |this, cx| this.reload_audit(cx));
                        })
                    })
                    .child({
                        let this = this.clone();
                        Button::new("audit-config")
                            .xsmall()
                            .outline()
                            .icon(IconName::SlidersHorizontal)
                            .tooltip(::djg_l10n::t!("配置清理与截断"))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| {
                                    this.audit_show_config = !this.audit_show_config;
                                    if this.audit_show_config {
                                        this.sync_audit_inputs(window, cx);
                                    }
                                    cx.notify();
                                });
                            })
                    })
                    .child({
                        let this = this.clone();
                        Button::new("audit-export")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Download)
                            .tooltip(::djg_l10n::t!("导出当前筛选结果（JSONL）"))
                            .on_click(move |_, window, cx| {
                                let (export_dir, text) = this.update(cx, |this, cx| {
                                    let dir = this.model.read(cx).core.paths.audit_dir();
                                    let lines: Vec<String> = this
                                        .filtered_audit(cx)
                                        .into_iter()
                                        .filter_map(|e| serde_json::to_string(e).ok())
                                        .collect();
                                    (dir, lines.join("\n"))
                                });
                                let _ = std::fs::create_dir_all(&export_dir);
                                kit::save_text(&export_dir, "audit-events.jsonl", text, window, cx);
                            })
                    })
                    .child({
                        let this = this.clone();
                        Button::new("audit-refresh")
                            .xsmall()
                            .ghost()
                            .icon(IconName::RotateCcw)
                            .tooltip(::djg_l10n::t!("刷新"))
                            .on_click(move |_, _, cx| this.update(cx, |this, cx| this.reload_audit(cx)))
                    })
                    .child({
                        let auditlog = auditlog.clone();
                        let this = this.clone();
                        Button::new("audit-prune").xsmall().outline().label(::djg_l10n::t!("清理")).on_click(
                            move |_, window, cx| {
                                match auditlog.prune() {
                                    Ok(res) => {
                                        kit::ok(window, cx, ::djg_l10n::t!("已清理 {n} 条记录"; n: res.removed_entries))
                                    }
                                    Err(e) => kit::fail(window, cx, ::djg_l10n::t!("清理失败：{e}"; e: e)),
                                }
                                this.update(cx, |this, cx| this.reload_audit(cx));
                            },
                        )
                    })
                    .child({
                        let auditlog = auditlog.clone();
                        let this = this.clone();
                        Button::new("audit-clear")
                            .xsmall()
                            .ghost()
                            .icon(IconName::Trash)
                            .tooltip(::djg_l10n::t!("清空全部记录"))
                            .on_click(move |_, window, cx| {
                                let auditlog = auditlog.clone();
                                let this = this.clone();
                                kit::confirm(
                                    window,
                                    cx,
                                    ::djg_l10n::t!("清空运行审计记录"),
                                    ::djg_l10n::t!("确定要删除全部已记录的运行审计事件吗？此操作无法撤销。"),
                                    ::djg_l10n::t!("清空"),
                                    true,
                                    move |window, cx| {
                                        if let Err(e) = auditlog.clear() {
                                            kit::fail(window, cx, ::djg_l10n::t!("清空失败：{e}"; e: e));
                                        }
                                        this.update(cx, |this, cx| this.reload_audit(cx));
                                    },
                                );
                            })
                    })
                    .child(
                        Button::new("audit-reveal")
                            .xsmall()
                            .ghost()
                            .icon(IconName::FolderOpen)
                            .tooltip(kit::reveal_label())
                            .on_click(move |_, window, cx| {
                                let _ = std::fs::create_dir_all(&dir);
                                if dir.exists() {
                                    cx.reveal_path(&dir);
                                } else {
                                    kit::fail(window, cx, ::djg_l10n::t!("记录目录不存在"));
                                }
                            }),
                    ),
            )
    }

    fn render_audit_config_card(&self, cx: &mut Context<Self>) -> Div {
        let this = cx.entity();
        div().px_3().pt_2().child(
            card(cx)
                .child(div().text_xs().font_semibold().child(::djg_l10n::t!("审计自动清理与内容截断")))
                .child(note(
                    ::djg_l10n::t!("默认不开启。开启后记录本机工具调用与结果、权限审批、配置分段变更及系统事件，仅保存在本机 audit/events.jsonl（权限 0600），不会上传。"),
                    cx,
                ))
                .child(
                    h_flex()
                        .gap_2()
                        .flex_wrap()
                        .child(div().flex_1().min_w(px(120.)).child(field(
                            ::djg_l10n::t!("最多条数（0 不限）"),
                            Input::new(&self.audit_max_entries_input),
                        )))
                        .child(div().flex_1().min_w(px(120.)).child(field(
                            ::djg_l10n::t!("保留天数（0 不限）"),
                            Input::new(&self.audit_max_age_days_input),
                        )))
                        .child(div().flex_1().min_w(px(120.)).child(field(
                            ::djg_l10n::t!("大小上限 MB（0 不限）"),
                            Input::new(&self.audit_max_storage_mb_input),
                        )))
                        .child(div().flex_1().min_w(px(120.)).child(field(
                            ::djg_l10n::t!("内容截断 KB（0 不限）"),
                            Input::new(&self.audit_max_body_kb_input),
                        ))),
                )
                .child(
                    h_flex().justify_end().gap_2().child(
                        Button::new("audit-save-policy")
                            .xsmall()
                            .primary()
                            .label(::djg_l10n::t!("保存并应用"))
                            .on_click(move |_, window, cx| {
                                this.update(cx, |this, cx| this.save_audit_policy(window, cx));
                            }),
                    ),
                ),
        )
    }

    fn render_audit_filters(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let this = cx.entity();
        let kind_index = match self.audit_kind_filter {
            None => 0,
            Some(AuditKind::ToolCall) => 1,
            Some(AuditKind::ToolResult) => 2,
            Some(AuditKind::Permission) => 3,
            Some(AuditKind::Config) => 4,
            Some(AuditKind::System) => 5,
        };
        let status_index = match self.audit_status_filter {
            StatusFilter::All => 0,
            StatusFilter::Ok => 1,
            StatusFilter::Error => 2,
        };
        v_flex()
            .px_3()
            .py_2()
            .gap_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().min_w_0().child(Input::new(&self.audit_search_input).cleanable(true)))
                    .child(
                        Segmented::new(
                            "audit-status",
                            [::djg_l10n::t!("全部"), ::djg_l10n::t!("正常"), ::djg_l10n::t!("异常")],
                            status_index,
                        )
                        .compact()
                        .on_select({
                            let this = this.clone();
                            move |&ix, _, cx| {
                                this.update(cx, |this, cx| {
                                    this.audit_status_filter = match ix {
                                        1 => StatusFilter::Ok,
                                        2 => StatusFilter::Error,
                                        _ => StatusFilter::All,
                                    };
                                    cx.notify();
                                });
                            }
                        }),
                    ),
            )
            .child(
                Segmented::new(
                    "audit-kind",
                    [
                        ::djg_l10n::t!("全部"),
                        ::djg_l10n::t!("调用"),
                        ::djg_l10n::t!("结果"),
                        ::djg_l10n::t!("权限"),
                        ::djg_l10n::t!("配置"),
                        ::djg_l10n::t!("系统"),
                    ],
                    kind_index,
                )
                .compact()
                .on_select(move |&ix, _, cx| {
                    this.update(cx, |this, cx| {
                        this.audit_kind_filter = match ix {
                            1 => Some(AuditKind::ToolCall),
                            2 => Some(AuditKind::ToolResult),
                            3 => Some(AuditKind::Permission),
                            4 => Some(AuditKind::Config),
                            5 => Some(AuditKind::System),
                            _ => None,
                        };
                        cx.notify();
                    });
                }),
            )
    }

    fn render_audit_row(&self, entry: &AuditEntry, this: Entity<Self>, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let selected = self.audit_selected_id.as_deref() == Some(entry.id.as_str());
        let id = entry.id.clone();
        let tone = if entry.is_error {
            Tone::Bad
        } else {
            match entry.kind {
                AuditKind::Permission => Tone::Warn,
                AuditKind::Config => Tone::Info,
                _ => Tone::Quiet,
            }
        };

        v_flex()
            .id(SharedString::from(format!("audit-row-{}", entry.id)))
            .px_3()
            .py_2()
            .gap_1()
            .cursor_pointer()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .bg(if selected { theme.accent } else { theme.background })
            .hover(|s| s.bg(theme.accent.opacity(0.6)))
            .on_click(move |_, _, cx| {
                this.update(cx, |this, cx| {
                    this.audit_selected_id =
                        if this.audit_selected_id.as_deref() == Some(id.as_str()) { None } else { Some(id.clone()) };
                    cx.notify();
                });
            })
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .min_w_0()
                    .child(tag(tone, entry.kind.label(), cx))
                    .when(!entry.target.is_empty(), |d| d.child(tag(Tone::Quiet, entry.target.clone(), cx)))
                    .child(div().flex_1().min_w_0().truncate().text_xs().child(entry.summary.clone()))
                    .when(entry.detail_truncated, |d| d.child(tag(Tone::Warn, ::djg_l10n::t!("已截断"), cx))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(div().child(format_time(entry.timestamp_ms)))
                    .when_some(entry.session_id.as_ref(), |d, sid| {
                        let short = if sid.len() > 8 { &sid[..8] } else { sid.as_str() };
                        d.child(div().child(format!("session:{short}")))
                    })
                    .child(div().flex_1())
                    .when_some(entry.duration_ms, |d, ms| d.child(div().child(kit::duration_ms(ms))))
                    .when(entry.detail_bytes > 0, |d| d.child(div().child(kit::file_size(entry.detail_bytes as u64)))),
            )
            .into_any_element()
    }

    fn render_audit_detail(&self, entry: &AuditEntry, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let detail = if self.pretty_json { format_json_if_valid(&entry.detail) } else { entry.detail.clone() };
        let copy = detail.clone();
        let title = if entry.detail_truncated {
            ::djg_l10n::t!("详情内容（已截断，原始 {size}）"; size: kit::file_size(entry.detail_bytes as u64))
        } else {
            ::djg_l10n::t!("详情内容（{size}）"; size: kit::file_size(entry.detail_bytes as u64))
        };
        let mut meta = vec![format_time(entry.timestamp_ms), entry.kind.label().to_string()];
        if !entry.target.is_empty() {
            meta.push(entry.target.clone());
        }
        if let Some(ms) = entry.duration_ms {
            meta.push(kit::duration_ms(ms));
        }
        if let Some(sid) = &entry.session_id {
            meta.push(format!("session={sid}"));
        }

        v_flex()
            .id("audit-detail-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_3()
            .gap_3()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.muted.opacity(0.25))
            .child(div().text_xs().font_semibold().child(::djg_l10n::t!("审计详情")))
            .child(note(meta.join(" · "), cx))
            .child(div().text_xs().child(entry.summary.clone()))
            .when(!detail.is_empty(), |d| d.child(detail_block(title, detail, Some(("audit-copy-detail", copy)), cx)))
    }

    fn render_audit_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let enabled = self.model.read(cx).core.config.get().audit.enabled;
        let this = cx.entity();
        let filtered: Vec<AuditEntry> = self.filtered_audit(cx).into_iter().cloned().collect();
        let rows: Vec<AnyElement> =
            filtered.iter().map(|entry| self.render_audit_row(entry, this.clone(), cx)).collect();
        let selected =
            self.audit_selected_id.as_deref().and_then(|id| self.audit_entries.iter().find(|e| e.id == id)).cloned();

        v_flex()
            .flex_1()
            .min_h_0()
            .child(self.render_audit_header(cx))
            .when(self.audit_show_config, |d| d.child(self.render_audit_config_card(cx)))
            .child(self.render_audit_filters(cx))
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(if rows.is_empty() {
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_center()
                            .p_6()
                            .child(hint(
                                if !enabled && self.audit_entries.is_empty() {
                                    ::djg_l10n::t!("运行审计默认关闭。打开右上角开关后，将记录本机工具调用、权限审批、配置变更与系统事件。")
                                } else {
                                    ::djg_l10n::t!("暂无匹配的运行审计记录。")
                                },
                                cx,
                            ))
                            .into_any_element()
                    } else {
                        div()
                            .id("audit-list-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .children(rows)
                            .into_any_element()
                    })
                    .when_some(selected, |d, entry| {
                        d.child(
                            div()
                                .h(px(260.))
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .child(self.render_audit_detail(&entry, cx)),
                        )
                    }),
            )
            .into_any_element()
    }

    fn compute_exe_sha256(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.exe_hashing {
            return;
        }
        let Ok(exe) = std::env::current_exe() else {
            self.exe_hash_error = Some(::djg_l10n::t!("无法获取当前程序路径").to_string());
            cx.notify();
            return;
        };
        self.exe_hashing = true;
        self.exe_hash_error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx.background_executor().spawn(async move { djg_core::sha256_file_hex(&exe) }).await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.exe_hashing = false;
                match result {
                    Ok(hex) => this.exe_sha256 = Some(hex),
                    Err(e) => this.exe_hash_error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    // ---- Tab 3: 隐私与状态 -----------------------------------------------------------------------

    fn render_status_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let (cfg, paths, hits, net_stats, audit_stats, account_url) = {
            let m = self.model.read(cx);
            (
                m.core.config.get(),
                m.core.paths.clone(),
                m.core.harness.redactor().recent_hits(),
                m.core.netlog.stats(),
                m.core.auditlog.stats(),
                m.core.sync.server_url(),
            )
        };
        let proxy_text = cfg.network.proxy.clone().unwrap_or_else(|| ::djg_l10n::t!("系统环境变量").to_string());
        let model = self.model.clone();
        let this = cx.entity();
        let exe_path_text =
            std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "—".to_string());
        let target_text = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        let endpoints: [(String, &'static str); 7] = [
            (
                ::djg_l10n::t!("你配置的模型服务 API").to_string(),
                ::djg_l10n::t!("仅在你发起对话、测试连接或拉取模型列表时访问"),
            ),
            (::djg_l10n::t!("你启用的 MCP 服务").to_string(), ::djg_l10n::t!("仅在你主动启用并调用工具时访问")),
            ("https://dajieguo.dev/releases/*".to_string(), ::djg_l10n::t!("更新检查（可关闭自动检查）")),
            ("https://models.dev/api.json".to_string(), ::djg_l10n::t!("开源模型价格库缓存刷新（可禁止后台联网）")),
            (
                ::djg_l10n::t!("web_fetch 网页抓取").to_string(),
                ::djg_l10n::t!("仅在权限策略允许或审批通过后访问目标 URL"),
            ),
            (
                "https://www.bing.com/search".to_string(),
                ::djg_l10n::t!("web_search 网页搜索（仅办公模式下按策略或审批触发）"),
            ),
            (account_url, ::djg_l10n::t!("账号登录与配置同步（仅在主动登录或开启同步后连接）")),
        ];

        let location_rows: [(&'static str, std::path::PathBuf); 6] = [
            (::djg_l10n::t!("应用数据目录"), paths.home.clone()),
            (
                ::djg_l10n::t!("配置文件"),
                if paths.config_version_file().is_file() { paths.config_dir() } else { paths.config_file() },
            ),
            (::djg_l10n::t!("网络监控记录"), paths.network_log_file()),
            (::djg_l10n::t!("运行审计记录"), paths.audit_log_file()),
            (::djg_l10n::t!("运行日志目录"), paths.logs_dir()),
            (::djg_l10n::t!("会话数据目录"), paths.sessions_dir()),
        ];

        div()
            .id("transparency-status-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .p_3()
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        card(cx)
                            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("当前透明状态")))
                            .child(status_kv(
                                ::djg_l10n::t!("网络访问监控"),
                                if cfg.network.monitor_enabled {
                                    ::djg_l10n::t!("已开启 · {} 条 ({})", net_stats.count, kit::file_size(net_stats.bytes))
                                } else {
                                    ::djg_l10n::t!("已关闭 · {} 条 ({})", net_stats.count, kit::file_size(net_stats.bytes))
                                },
                                cx,
                            ))
                            .child(status_kv(
                                ::djg_l10n::t!("运行操作审计"),
                                if cfg.audit.enabled {
                                    ::djg_l10n::t!("已开启 · {} 条 ({})", audit_stats.count, kit::file_size(audit_stats.bytes))
                                } else {
                                    ::djg_l10n::t!("已关闭 · {} 条 ({})", audit_stats.count, kit::file_size(audit_stats.bytes))
                                },
                                cx,
                            ))
                            .child(status_kv(
                                ::djg_l10n::t!("隐私脱敏"),
                                if cfg.privacy.enabled { ::djg_l10n::t!("已开启") } else { ::djg_l10n::t!("已关闭") },
                                cx,
                            ))
                            .child(status_kv(::djg_l10n::t!("网络代理"), proxy_text, cx))
                            .child(status_kv(
                                ::djg_l10n::t!("默认沙箱模式"),
                                format!("{:?}", cfg.defaults.sandbox_mode),
                                cx,
                            ))
                            .child(status_kv(
                                ::djg_l10n::t!("默认权限模式"),
                                format!("{:?}", cfg.defaults.permission_mode),
                                cx,
                            ))
                            .child(status_kv(
                                ::djg_l10n::t!("自动检查更新"),
                                if cfg.ui.auto_check_updates {
                                    ::djg_l10n::t!("已开启")
                                } else {
                                    ::djg_l10n::t!("已关闭")
                                },
                                cx,
                            ))
                            .child(status_kv(
                                ::djg_l10n::t!("禁止后台自动联网"),
                                if cfg.network.disable_background_requests {
                                    ::djg_l10n::t!("已开启（仅响应手动操作）")
                                } else {
                                    ::djg_l10n::t!("已关闭")
                                },
                                cx,
                            ))
                            .child(
                                h_flex()
                                    .pt_1()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(note(
                                        ::djg_l10n::t!("开启后跳过启动时的价格库自动刷新和后台自动检查更新（手动检查与对话不受影响）。"),
                                        cx,
                                    ))
                                    .child({
                                        let model = model.clone();
                                        let this = this.clone();
                                        Switch::new("transparency-disable-bg")
                                            .checked(cfg.network.disable_background_requests)
                                            .on_click(move |on, window, cx| {
                                                let on = *on;
                                                update_config(&model, window, cx, move |c| {
                                                    c.network.disable_background_requests = on;
                                                });
                                                this.update(cx, |_, cx| cx.notify());
                                            })
                                    }),
                            ),
                    )
                    .child(
                        card(cx)
                            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("内置联网域名与数据流向清单")))
                            .child(note(
                                ::djg_l10n::t!("本软件无遥测上报、无使用统计埋点，默认不登录且无强制云同步。以下为可能产生出站网络的全部来源："),
                                cx,
                            ))
                            .children(endpoints.into_iter().map(|(target, when)| {
                                v_flex()
                                    .py_1()
                                    .gap_0p5()
                                    .child(mono(target, cx).text_xs())
                                    .child(div().text_xs().text_color(theme.muted_foreground).child(when))
                            }))
                            .child(note(
                                ::djg_l10n::t!("独立核验建议：无需信任源码，你可随时开启「网络请求」记录，或配合系统防火墙 / 本地代理（如 mitmproxy、Proxyman）核对实际出站流量。"),
                                cx,
                            )),
                    )
                    .child(
                        card(cx)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("程序完整性校验（SHA-256）")))
                                    .child({
                                        let this = this.clone();
                                        Button::new("transparency-hash-exe")
                                            .xsmall()
                                            .outline()
                                            .label(if self.exe_hashing {
                                                ::djg_l10n::t!("计算中…")
                                            } else {
                                                ::djg_l10n::t!("计算 SHA-256")
                                            })
                                            .on_click(move |_, window, cx| {
                                                this.update(cx, |this, cx| this.compute_exe_sha256(window, cx));
                                            })
                                    }),
                            )
                            .child(status_kv(
                                ::djg_l10n::t!("版本与平台"),
                                format!("{} ({})", env!("CARGO_PKG_VERSION"), target_text),
                                cx,
                            ))
                            .child(status_kv(::djg_l10n::t!("可执行文件"), exe_path_text, cx))
                            .when_some(self.exe_sha256.as_ref(), |d, hex| {
                                let copy_hex = hex.clone();
                                d.child(
                                    h_flex()
                                        .gap_2()
                                        .items_center()
                                        .justify_between()
                                        .child(div().flex_1().min_w_0().child(mono(hex.clone(), cx).text_xs()))
                                        .child(
                                            Button::new("transparency-copy-sha256")
                                                .xsmall()
                                                .ghost()
                                                .label(::djg_l10n::t!("复制"))
                                                .on_click(move |_, window, cx| {
                                                    cx.write_to_clipboard(ClipboardItem::new_string(copy_hex.clone()));
                                                    kit::ok(window, cx, ::djg_l10n::t!("已复制"));
                                                }),
                                        ),
                                )
                            })
                            .when_some(self.exe_hash_error.as_ref(), |d, err| {
                                d.child(div().text_xs().text_color(theme.danger).child(err.clone()))
                            })
                            .child(note(
                                ::djg_l10n::t!("可将此处计算的 SHA-256 与官方发布页公布的校验值核对，确认本机二进制未被篡改。"),
                                cx,
                            )),
                    )
                    .child(
                        card(cx)
                            .child(div().text_sm().font_semibold().child(::djg_l10n::t!("本机数据文件位置")))
                            .child(note(
                                ::djg_l10n::t!("所有配置、会话、监控和审计数据均仅保存在本机。点击右侧按钮可直接在文件管理器中查看。"),
                                cx,
                            ))
                            .children(location_rows.into_iter().enumerate().map(|(ix, (label, path))| {
                                let display = path.display().to_string();
                                let open_path = path.clone();
                                h_flex()
                                    .gap_2()
                                    .items_center()
                                    .justify_between()
                                    .py_1()
                                    .child(
                                        v_flex()
                                            .min_w_0()
                                            .flex_1()
                                            .child(div().text_xs().font_medium().child(label))
                                            .child(div().text_xs().text_color(theme.muted_foreground).truncate().child(display)),
                                    )
                                    .child(
                                        Button::new(SharedString::from(format!("transparency-reveal-{ix}")))
                                            .xsmall()
                                            .outline()
                                            .label(kit::reveal_label())
                                            .on_click(move |_, window, cx| {
                                                if open_path.exists() {
                                                    cx.reveal_path(&open_path);
                                                } else if let Some(parent) = open_path.parent()
                                                    && parent.exists()
                                                {
                                                    cx.reveal_path(parent);
                                                } else {
                                                    kit::fail(window, cx, ::djg_l10n::t!("文件或目录尚未创建"));
                                                }
                                            }),
                                    )
                            })),
                    )
                    .child(
                        card(cx)
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("隐私脱敏命中记录（仅内存）")))
                                    .when(!hits.is_empty(), |d| {
                                        let model = model.clone();
                                        let this = cx.entity();
                                        d.child(
                                            Button::new("transparency-clear-redact")
                                                .xsmall()
                                                .ghost()
                                                .label(::djg_l10n::t!("清空"))
                                                .on_click(move |_, _, cx| {
                                                    model.read(cx).core.harness.redactor().clear_hits();
                                                    this.update(cx, |_, cx| cx.notify());
                                                }),
                                        )
                                    }),
                            )
                            .child(note(
                                ::djg_l10n::t!("仅记录命中类型、处理动作、长度与安全前缀，绝不保存原始敏感值。"),
                                cx,
                            ))
                            .child(if hits.is_empty() {
                                div().py_2().child(hint(::djg_l10n::t!("暂无命中记录。"), cx)).into_any_element()
                            } else {
                                v_flex()
                                    .gap_1()
                                    .children(hits.iter().take(50).map(|hit| {
                                        let tone = match hit.action {
                                            djg_core::RedactAction::Block => Tone::Bad,
                                            djg_core::RedactAction::Warn => Tone::Warn,
                                            djg_core::RedactAction::Mask => Tone::Good,
                                        };
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .text_xs()
                                            .child(tag(tone, hit.action.label(), cx))
                                            .child(tag(Tone::Quiet, hit.kind.clone(), cx))
                                            .child(div().flex_1().truncate().child(format!(
                                                "{} ({})",
                                                hit.hint,
                                                ::djg_l10n::t!("{n} 字符"; n: hit.len)
                                            )))
                                            .child(div().text_color(theme.muted_foreground).child(
                                                hit.at.with_timezone(&Local).format("%H:%M:%S").to_string(),
                                            ))
                                    }))
                                    .into_any_element()
                            }),
                    ),
            )
            .into_any_element()
    }
}

impl Render for NetworkMonitor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = match self.tab {
            MonitorTab::Network => self.render_network_tab(cx),
            MonitorTab::Audit => self.render_audit_tab(cx),
            MonitorTab::Status => self.render_status_tab(cx),
        };
        let top = self.render_top_tabs(cx);
        let bg = cx.theme().background;
        v_flex().size_full().bg(bg).child(top).child(body)
    }
}

fn status_kv(label: impl Into<SharedString>, value: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    h_flex()
        .gap_2()
        .items_center()
        .justify_between()
        .text_xs()
        .child(div().text_color(theme.muted_foreground).child(label.into()))
        .child(div().font_medium().truncate().child(value.into()))
}

fn detail_block(title: impl Into<SharedString>, body: String, copy: Option<(&'static str, String)>, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .gap_1()
        .child(
            h_flex()
                .justify_between()
                .items_center()
                .child(div().text_xs().font_semibold().text_color(theme.muted_foreground).child(title.into()))
                .when_some(copy, |d, (id, text)| {
                    d.child(Button::new(id).xsmall().ghost().label(::djg_l10n::t!("复制")).on_click(
                        move |_, window, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(text.clone()));
                            kit::ok(window, cx, ::djg_l10n::t!("已复制"));
                        },
                    ))
                }),
        )
        .child(
            div()
                .p_2()
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .child(mono(body, cx).text_xs()),
        )
}

fn format_headers(headers: &[(String, String)]) -> String {
    headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>().join("\n")
}

fn format_time(ms: i64) -> String {
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map(|dt| dt.format("%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "—".to_string())
}

#[cfg(test)]
mod network_monitor_extra_tests {
    use chrono::TimeZone as _;
    use djg_plugins::auditlog::{AuditEntry, AuditKind};
    use djg_plugins::netlog::{NetworkEntry, NetworkSource, format_json_if_valid, mask_sensitive_headers};

    use super::{StatusFilter, audit_entry_matches, format_headers, format_time, network_entry_matches};

    #[test]
    fn network_status_filter_treats_http_400_and_errors_consistently() {
        let ok_200 = NetworkEntry { status: Some(200), ..Default::default() };
        let ok_399 = NetworkEntry { status: Some(399), ..Default::default() };
        let err_400 = NetworkEntry { status: Some(400), ..Default::default() };
        let http_500 = NetworkEntry { status: Some(500), ..Default::default() };
        let transport_err = NetworkEntry { status: None, error: Some("timeout".into()), ..Default::default() };
        let no_response = NetworkEntry::default();

        for ok in [&ok_200, &ok_399, &no_response] {
            assert!(network_entry_matches(ok, None, StatusFilter::Ok, ""));
            assert!(!network_entry_matches(ok, None, StatusFilter::Error, ""));
        }
        for bad in [&err_400, &http_500, &transport_err] {
            assert!(!network_entry_matches(bad, None, StatusFilter::Ok, ""));
            assert!(network_entry_matches(bad, None, StatusFilter::Error, ""));
        }
    }

    #[test]
    fn network_filter_combines_source_and_case_insensitive_fields() {
        let entry = NetworkEntry {
            source: NetworkSource::Mcp,
            label: "SearchTool".into(),
            method: "POST".into(),
            url: "https://api.example.com/v1/search".into(),
            request_body: "{\"query\":\"Rust\"}".into(),
            response_body: "Result-Body".into(),
            status: Some(200),
            ..Default::default()
        };
        assert!(network_entry_matches(&entry, Some(NetworkSource::Mcp), StatusFilter::All, "searchtool"));
        assert!(network_entry_matches(&entry, None, StatusFilter::All, "post"));
        assert!(network_entry_matches(&entry, None, StatusFilter::All, "rust"));
        assert!(network_entry_matches(&entry, None, StatusFilter::All, "result-body"));
        assert!(network_entry_matches(&entry, None, StatusFilter::All, "  api.example.com ".trim()));
        assert!(!network_entry_matches(&entry, Some(NetworkSource::Llm), StatusFilter::All, "searchtool"));
        assert!(!network_entry_matches(&entry, None, StatusFilter::All, "missing-keyword"));

        let err = NetworkEntry { error: Some("Certificate Expired".into()), ..Default::default() };
        assert!(network_entry_matches(&err, None, StatusFilter::All, "expired"));
    }

    #[test]
    fn audit_filter_matches_kind_error_flag_and_supported_text_fields() {
        let entry = AuditEntry {
            kind: AuditKind::ToolCall,
            target: "Bash".into(),
            summary: "Cargo Test".into(),
            detail: "running unit tests".into(),
            session_id: Some("Session-ABC".into()),
            is_error: true,
            ..Default::default()
        };
        assert!(audit_entry_matches(&entry, Some(AuditKind::ToolCall), StatusFilter::Error, "bash"));
        assert!(audit_entry_matches(&entry, None, StatusFilter::All, "cargo"));
        assert!(audit_entry_matches(&entry, None, StatusFilter::All, "unit"));
        assert!(audit_entry_matches(&entry, None, StatusFilter::All, "session-abc"));
        assert!(!audit_entry_matches(&entry, Some(AuditKind::Config), StatusFilter::Error, ""));
        assert!(!audit_entry_matches(&entry, None, StatusFilter::Ok, ""));

        let ok = AuditEntry { is_error: false, ..Default::default() };
        assert!(audit_entry_matches(&ok, None, StatusFilter::Ok, ""));
        assert!(!audit_entry_matches(&ok, None, StatusFilter::Error, ""));
    }

    #[test]
    fn header_and_time_formatting_are_deterministic_and_safe_at_bounds() {
        assert_eq!(format_headers(&[]), "");
        let headers = vec![
            ("Content-Type".to_string(), "application/json".to_string()),
            ("X-Trace".to_string(), "a:b".to_string()),
        ];
        assert_eq!(format_headers(&headers), "Content-Type: application/json\nX-Trace: a:b");

        let dt = chrono::Local.timestamp_millis_opt(0).single().unwrap();
        assert_eq!(format_time(0), dt.format("%m-%d %H:%M:%S").to_string());
        assert_eq!(format_time(i64::MAX), "—");
    }

    #[test]
    fn sensitive_header_masking_and_json_pretty_printing_preserve_safe_content() {
        let headers = vec![
            ("Authorization".to_string(), "bearer secret-token".to_string()),
            ("X-Api-Key".to_string(), "raw-secret".to_string()),
            ("Content-Type".to_string(), "application/json".to_string()),
        ];
        let masked = mask_sensitive_headers(&headers);
        assert_eq!(masked[0].1, "Bearer ********");
        assert_eq!(masked[1].1, "********");
        assert_eq!(masked[2].1, "application/json");
        assert_eq!(headers[0].1, "bearer secret-token");

        assert_eq!(format_json_if_valid("{\"b\":2,\"a\":[1]}"), "{\n  \"b\": 2,\n  \"a\": [\n    1\n  ]\n}");
        for raw in ["{broken", "[1,", "plain text", "123"] {
            assert_eq!(format_json_if_valid(raw), raw);
        }
    }
}
