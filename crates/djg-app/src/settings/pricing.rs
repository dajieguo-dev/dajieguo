//! 设置里的「模型计价」页：给自动匹配不到价格的模型手动关联价格库里的参考模型，或直接填写单价。

use std::collections::HashSet;
use std::time::Duration;

use chrono::{Local, Utc};
use djg_core::ModelRef;
use djg_core::ProviderConfig;
use djg_core::billing::RequestPurpose;
use djg_plugins::billing::{ModelRate, PriceMapping, micros_text, parse_micros, valid_currency};
use djg_plugins::pricing::{CatalogPrice, MatchKind, parse_free_match_reply};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement as _;

use super::{SettingsView, update_config};
use crate::kit::{self, Segmented, card, hint, note, section, tag};
use crate::model::is_local;
use crate::modelpicker::ModelPicker;
use crate::prelude::*;
use crate::theme::Tone;

pub(super) struct PricingPanel {
    pub search_input: Entity<InputState>,
    pub query: String,
    pub target: Option<ModelRef>,
    /// 0 只看未计价，1 看全部模型。
    pub filter: usize,
    pub auto_busy: bool,
    pub auto_status: Option<String>,
    pub auto_model: Option<ModelRef>,
    _subs: Vec<Subscription>,
}

impl PricingPanel {
    pub fn new(window: &mut Window, cx: &mut Context<SettingsView>) -> Self {
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(::djg_l10n::t!("搜索参考模型或服务商，例如 gpt-5.4、claude、deepseek"))
        });
        let sub = cx.subscribe_in(&search_input, window, |this, _, event: &InputEvent, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.pricing.query = this.pricing.search_input.read(cx).value().to_string();
                cx.notify();
            }
        });
        Self {
            search_input,
            query: String::new(),
            target: None,
            filter: 0,
            auto_busy: false,
            auto_status: None,
            auto_model: None,
            _subs: vec![sub],
        }
    }
}

/// 筛选可用的、名字含有 `free`（忽略大小写）的模型，用于自动给未计价模型挑参考价格。
fn free_models(providers: &[ProviderConfig]) -> Vec<ModelRef> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for p in providers {
        if !(p.api_key.is_some() || is_local(p)) {
            continue;
        }
        for info in &p.models {
            let has_free = info.id.to_lowercase().contains("free")
                || info.name.as_deref().is_some_and(|n| n.to_lowercase().contains("free"));
            if has_free && seen.insert((p.id.clone(), info.id.clone())) {
                out.push(ModelRef::new(p.id.clone(), info.id.clone()));
            }
        }
    }
    out.sort_by_key(|m| m.label());
    out
}

fn build_free_match_prompt(target: &ModelRef, candidates: &[CatalogPrice]) -> (String, String) {
    let system = "You are a model pricing matcher. Given a target LLM model id and a numbered list of candidate pricing catalog entries (format: provider/model_id and USD prices per 1M tokens), choose the single best matching entry whose pricing should represent the target model. Reply ONLY with the exact candidate source string (provider/model_id) from the list, or reply NONE if no candidate is a reasonable match. Do not explain.".to_string();
    let mut prompt = format!("Target model: {}\n\nCandidates:\n", target.label());
    for (idx, item) in candidates.iter().enumerate() {
        prompt.push_str(&format!(
            "{}. {} ({}) — in:{}, cache_read:{}, cache_write:{}, out:{} USD/1M\n",
            idx + 1,
            item.source,
            item.provider_name,
            micros_text(item.rate.input),
            micros_text(item.rate.cache_read),
            micros_text(item.rate.cache_write),
            micros_text(item.rate.output),
        ));
    }
    (system, prompt)
}

fn rate_detail(rate: &ModelRate) -> String {
    ::djg_l10n::t!(
        "每百万 Token {currency}：输入 {input} · 缓存读 {read} · 缓存写 {write} · 输出 {output}"; currency: rate.currency,
        input: micros_text(rate.input), read: micros_text(rate.cache_read),
        write: micros_text(rate.cache_write), output: micros_text(rate.output)
    )
}

fn parse_rate_input(value: &str) -> Option<(String, [u64; 4], bool)> {
    let parts: Vec<&str> = value.split([',', '，']).map(str::trim).collect();
    let (currency, prices, images) = match parts.as_slice() {
        [c, a, b, d, e] => (c.to_uppercase(), [*a, *b, *d, *e], false),
        [c, a, b, d, e, flag] if flag.eq_ignore_ascii_case("images") => (c.to_uppercase(), [*a, *b, *d, *e], true),
        _ => return None,
    };
    if !valid_currency(&currency) {
        return None;
    }
    let parsed: Vec<u64> = prices.iter().filter_map(|p| parse_micros(p)).collect();
    let [input, cache_read, cache_write, output] = parsed.as_slice() else { return None };
    Some((currency, [*input, *cache_read, *cache_write, *output], images))
}

impl SettingsView {
    pub(super) fn open_price_matcher(
        &mut self,
        target: ModelRef,
        query: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pricing.search_input.update(cx, |input, cx| input.set_value(query.clone(), window, cx));
        self.pricing.query = query;
        self.pricing.target = Some(target);
        cx.notify();
    }

    pub(super) fn apply_price_mapping(
        &self,
        target: &ModelRef,
        source: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = target.clone();
        let source = source.to_string();
        update_config(&self.model, window, cx, move |cfg| {
            cfg.billing.prices.retain(|r| r.provider_id != target.provider || r.model_id != target.model);
            cfg.billing.mappings.retain(|m| m.provider_id != target.provider || m.model_id != target.model);
            cfg.billing.mappings.push(PriceMapping { provider_id: target.provider, model_id: target.model, source });
        });
    }

    fn edit_custom_price(&self, target: ModelRef, window: &mut Window, cx: &mut Context<Self>) {
        let cfg = self.model.read(cx).core.config.get();
        let initial_rate = cfg
            .billing
            .rate_for(&target.provider, &target.model)
            .cloned()
            .or_else(|| self.model.read(cx).core.billing.rate_for(&target.provider, &target.model));
        let initial = initial_rate
            .map(|p| {
                let mut text = format!(
                    "{}, {}, {}, {}, {}",
                    p.currency,
                    micros_text(p.input),
                    micros_text(p.cache_read),
                    micros_text(p.cache_write),
                    micros_text(p.output)
                );
                if p.images_as_input {
                    text.push_str(", images");
                }
                text
            })
            .unwrap_or_default();
        let model = self.model.clone();
        kit::prompt(
            window,
            cx,
            ::djg_l10n::t!("每百万 Token 单价 · {}", target.model),
            ::djg_l10n::t!(
                "币种, 普通输入, 缓存读, 缓存写, 输出；图片也按输入计价就在末尾加「, images」。填 0 表示免费。"
            ),
            initial,
            ::djg_l10n::t!("保存"),
            move |value, window, cx| {
                let Some((currency, [input, cache_read, cache_write, output], images)) = parse_rate_input(&value)
                else {
                    return Err(::djg_l10n::t!("请填写三字母币种和四个非负单价。").to_owned());
                };
                let rate = ModelRate {
                    provider_id: target.provider.clone(),
                    model_id: target.model.clone(),
                    currency,
                    input,
                    cache_read,
                    cache_write,
                    output,
                    confirmed_on: Some(Utc::now().with_timezone(&Local).format("%Y-%m-%d").to_string()),
                    images_as_input: images,
                };
                let target = target.clone();
                update_config(&model, window, cx, move |cfg| {
                    cfg.billing.mappings.retain(|m| m.provider_id != target.provider || m.model_id != target.model);
                    cfg.billing.prices.retain(|p| p.provider_id != target.provider || p.model_id != target.model);
                    cfg.billing.prices.push(rate);
                });
                Ok(())
            },
        );
    }

    fn start_free_auto_match(
        &mut self,
        free_model: ModelRef,
        targets: Vec<(ModelRef, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pricing.auto_busy || targets.is_empty() {
            return;
        }
        let total = targets.len();
        self.pricing.auto_busy = true;
        self.pricing.auto_status =
            Some(::djg_l10n::t!("正在使用 {model} 自动匹配 {n} 个未计价模型…"; model: free_model.label(), n: total));
        cx.notify();

        let model = self.model.clone();
        let (harness, catalog) = {
            let m = model.read(cx);
            (m.core.harness.clone(), m.core.prices.clone())
        };

        cx.spawn_in(window, async move |this, cx| {
            let mut matched = 0usize;
            let mut skipped = 0usize;
            let mut failed = 0usize;

            for (idx, (target, base_url)) in targets.into_iter().enumerate() {
                let progress = ::djg_l10n::t!(
                    "正在使用 {model} 匹配 ({i}/{total})：{target}";
                    model: free_model.label(),
                    i: idx + 1,
                    total: total,
                    target: target.label()
                );
                let _ = this.update(cx, |this, cx| {
                    this.pricing.auto_status = Some(progress);
                    cx.notify();
                });

                let candidates = catalog.candidates_for(&target.provider, &base_url, &target.model, 30);
                if candidates.is_empty() {
                    skipped += 1;
                    continue;
                }
                let (system, prompt) = build_free_match_prompt(&target, &candidates);
                let ask_harness = harness.clone();
                let ask_model = free_model.clone();
                let (send, recv) = tokio::sync::oneshot::channel();
                harness.spawn(async move {
                    let _ = send.send(
                        ask_harness
                            .ask_model(
                                &ask_model,
                                RequestPurpose::Analysis,
                                system,
                                prompt,
                                Some(128),
                                Duration::from_secs(30),
                            )
                            .await,
                    );
                });
                let reply = match recv.await {
                    Ok(Ok(text)) => text,
                    Ok(Err(e)) => {
                        log::warn!("免费模型匹配价格失败：target={} err={e}", target.label());
                        failed += 1;
                        continue;
                    }
                    Err(e) => {
                        log::warn!("免费模型匹配任务中断：target={} err={e}", target.label());
                        failed += 1;
                        continue;
                    }
                };
                let Some(source) = parse_free_match_reply(&reply, &candidates) else {
                    skipped += 1;
                    continue;
                };
                let save_target = target.clone();
                let save_source = source.clone();
                let saved = cx
                    .update(|window, cx| {
                        let cfg = model.read(cx).core.config.get();
                        // 若等待期间用户已手动设过单价或匹配，不覆盖。
                        if cfg.billing.rate_for(&save_target.provider, &save_target.model).is_some()
                            || cfg.billing.mapping_for(&save_target.provider, &save_target.model).is_some()
                        {
                            return false;
                        }
                        update_config(&model, window, cx, move |cfg| {
                            cfg.billing.mappings.push(PriceMapping {
                                provider_id: save_target.provider,
                                model_id: save_target.model,
                                source: save_source,
                            });
                        });
                        true
                    })
                    .unwrap_or(false);
                if saved {
                    matched += 1;
                } else {
                    skipped += 1;
                }
            }

            let summary = ::djg_l10n::t!(
                "自动匹配完成：已匹配 {matched} 个，未找到合适参考 {skipped} 个，失败 {failed} 个。";
                matched: matched,
                skipped: skipped,
                failed: failed
            );
            let _ = this.update_in(cx, |this, window, cx| {
                this.pricing.auto_busy = false;
                this.pricing.auto_status = Some(summary.clone());
                if matched > 0 {
                    kit::ok(window, cx, summary);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn delete_custom_price(&self, target: &ModelRef, window: &mut Window, cx: &mut App) {
        let model = self.model.clone();
        let target = target.clone();
        kit::confirm(
            window,
            cx,
            ::djg_l10n::t!("删除手动单价？"),
            ::djg_l10n::t!("之后优先使用手动匹配或自动匹配的价格。已有的历史记录保留当时的单价。"),
            ::djg_l10n::t!("删除"),
            true,
            move |window, cx| {
                let target = target.clone();
                update_config(&model, window, cx, move |cfg| {
                    cfg.billing.prices.retain(|p| p.provider_id != target.provider || p.model_id != target.model);
                });
            },
        );
    }

    pub(super) fn pricing_tab(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let model = self.model.clone();
        let (config, providers, catalog, billing) = {
            let m = self.model.read(cx);
            (m.core.config.get(), m.providers().to_vec(), m.core.prices.clone(), m.core.billing.clone())
        };

        let mut targets: Vec<ModelRef> = Vec::new();
        let mut seen = HashSet::new();
        let base_urls: std::collections::HashMap<&str, &str> =
            providers.iter().map(|p| (p.id.as_str(), p.base_url.as_str())).collect();
        for p in &providers {
            for info in &p.models {
                if seen.insert((p.id.clone(), info.id.clone())) {
                    targets.push(ModelRef::new(p.id.clone(), info.id.clone()));
                }
            }
        }

        let mut unmatched: Vec<ModelRef> =
            targets.iter().filter(|t| billing.rate_for(&t.provider, &t.model).is_none()).cloned().collect();
        unmatched.sort_by_key(|a| a.label());
        let unpriced_count = unmatched.len();

        let mut shown: Vec<ModelRef> = if self.pricing.filter == 0 { unmatched.clone() } else { targets.clone() };
        if self.pricing.filter != 0 {
            shown.sort_by(|a, b| {
                let au = billing.rate_for(&a.provider, &a.model).is_none();
                let bu = billing.rate_for(&b.provider, &b.model).is_none();
                bu.cmp(&au).then(a.label().cmp(&b.label()))
            });
        }

        let free_candidates = free_models(&providers);
        let selected_free = self
            .pricing
            .auto_model
            .as_ref()
            .filter(|m| free_candidates.contains(m))
            .cloned()
            .or_else(|| free_candidates.first().cloned());

        let auto_targets: Vec<(ModelRef, String)> = unmatched
            .iter()
            .map(|t| (t.clone(), base_urls.get(t.provider.as_str()).copied().unwrap_or("").to_string()))
            .collect();

        let filter_view = this.clone();
        let segmented = Segmented::new(
            "pricing-filter",
            [::djg_l10n::t!("未计价 ({})", unpriced_count), ::djg_l10n::t!("全部模型 ({})", targets.len())],
            self.pricing.filter,
        )
        .compact()
        .on_select(move |index, _, cx| {
            filter_view.update(cx, |this, cx| {
                this.pricing.filter = *index;
                cx.notify();
            })
        });

        let mut toolbar = h_flex().gap_2().items_center().justify_between().child(segmented);
        if unpriced_count > 0 || self.pricing.auto_busy {
            let mut right = h_flex().gap_2().items_center();
            if free_candidates.len() > 1
                && let Some(cur) = &selected_free
            {
                let cur_idx = free_candidates.iter().position(|m| m == cur).unwrap_or(0);
                let next_model = free_candidates[(cur_idx + 1) % free_candidates.len()].clone();
                let switch_view = this.clone();
                right = right.child(
                    Button::new("pricing-free-switch")
                        .small()
                        .ghost()
                        .disabled(self.pricing.auto_busy)
                        .label(cur.label())
                        .tooltip(::djg_l10n::t!("点击切换用于自动匹配的免费模型"))
                        .on_click(move |_, _, cx| {
                            let next = next_model.clone();
                            switch_view.update(cx, |this, cx| {
                                this.pricing.auto_model = Some(next);
                                cx.notify();
                            });
                        }),
                );
            }
            let auto_view = this.clone();
            let auto_model = selected_free.clone();
            let can_run = auto_model.is_some() && unpriced_count > 0 && !self.pricing.auto_busy;
            let btn = Button::new("pricing-free-auto")
                .small()
                .outline()
                .disabled(!can_run)
                .label(if self.pricing.auto_busy {
                    ::djg_l10n::t!("匹配中…")
                } else {
                    ::djg_l10n::t!("用免费模型自动匹配")
                })
                .tooltip(match &selected_free {
                    Some(m) => ::djg_l10n::t!("使用 {} 为未计价模型选择最合适的价格库条目", m.label()),
                    None => ::djg_l10n::t!("未找到名称含 free 的可用模型").to_string(),
                })
                .on_click(move |_, window, cx| {
                    let Some(free_model) = auto_model.clone() else { return };
                    let targets = auto_targets.clone();
                    auto_view.update(cx, |this, cx| {
                        this.start_free_auto_match(free_model, targets, window, cx);
                    });
                });
            right = right.child(btn);
            toolbar = toolbar.child(right);
        }

        let mut list = v_flex().gap_2().child(toolbar);
        if let Some(status) = &self.pricing.auto_status {
            list = list.child(note(status.clone(), cx));
        } else if unpriced_count > 0 && selected_free.is_none() {
            list = list.child(note(
                ::djg_l10n::t!("提示：配置一个名称含 free 的可用模型后，可一键自动为未计价模型选择参考价格。"),
                cx,
            ));
        }
        for target in shown {
            let key = format!("{}-{}", target.provider, target.model);
            let manual = config.billing.rate_for(&target.provider, &target.model).cloned();
            let mapping = config.billing.mapping_for(&target.provider, &target.model).cloned();
            let effective = billing.rate_for(&target.provider, &target.model);
            let mapped_rate =
                mapping.as_ref().and_then(|m| catalog.rate_by_source(&m.source, &target.provider, &target.model));
            let base_url = base_urls.get(target.provider.as_str()).copied().unwrap_or("");
            let guess = catalog.lookup(&target.provider, base_url, &target.model);

            let (status_label, status_tone) = if manual.is_some() {
                (::djg_l10n::t!("手动单价"), Tone::Good)
            } else if mapped_rate.is_some() {
                (::djg_l10n::t!("手动匹配"), Tone::Good)
            } else if mapping.is_some() {
                (::djg_l10n::t!("参考价格失效"), Tone::Warn)
            } else if effective.is_some() {
                (::djg_l10n::t!("自动计价"), Tone::Info)
            } else {
                (::djg_l10n::t!("未计价"), Tone::Warn)
            };

            let mut detail_lines: Vec<String> = Vec::new();
            if let Some(m) = &mapping {
                if let Some(rate) = &mapped_rate {
                    detail_lines.push(format!(
                        "{} · {}",
                        ::djg_l10n::t!("参考 {src}"; src: m.source),
                        rate_detail(rate)
                    ));
                } else {
                    detail_lines.push(::djg_l10n::t!("参考条目 {src} 已不在价格库里"; src: m.source));
                }
            }
            if let Some(rate) = manual.as_ref().or(effective.as_ref()) {
                detail_lines.push(rate_detail(rate));
            }
            if manual.is_none()
                && mapping.is_none()
                && let Some(g) = &guess
            {
                detail_lines.push(if g.kind == MatchKind::KeywordGuess {
                    ::djg_l10n::t!("相近型号建议（未自动计价）：{src}"; src: g.source)
                } else {
                    ::djg_l10n::t!("自动匹配来源：{src}"; src: g.source)
                });
            }

            let (open_view, open_target) = (this.clone(), target.clone());
            let mut buttons = h_flex().flex_shrink_0().gap_1().child(
                Button::new(SharedString::from(format!("pricing-match-{key}")))
                    .small()
                    .outline()
                    .label(if mapping.is_some() { ::djg_l10n::t!("改匹配") } else { ::djg_l10n::t!("匹配价格") })
                    .on_click(move |_, window, cx| {
                        let t = open_target.clone();
                        open_view.update(cx, |this, cx| {
                            this.open_price_matcher(t, String::new(), window, cx);
                        });
                    }),
            );
            if mapping.is_some() {
                let remove_model = model.clone();
                let remove_target = target.clone();
                buttons = buttons.child(
                    Button::new(SharedString::from(format!("pricing-unmap-{key}")))
                        .small()
                        .ghost()
                        .label(::djg_l10n::t!("取消匹配"))
                        .on_click(move |_, window, cx| {
                            let t = remove_target.clone();
                            update_config(&remove_model, window, cx, move |cfg| {
                                cfg.billing.mappings.retain(|m| m.provider_id != t.provider || m.model_id != t.model);
                            });
                        }),
                );
            } else {
                let custom_view = this.clone();
                let custom_target = target.clone();
                buttons = buttons.child(
                    Button::new(SharedString::from(format!("pricing-custom-{key}")))
                        .small()
                        .ghost()
                        .label(if manual.is_some() { ::djg_l10n::t!("改单价") } else { ::djg_l10n::t!("填单价") })
                        .on_click(move |_, window, cx| {
                            let t = custom_target.clone();
                            custom_view.update(cx, |this, cx| this.edit_custom_price(t, window, cx));
                        }),
                );
                if manual.is_some() {
                    let del_view = this.clone();
                    let del_target = target.clone();
                    buttons = buttons.child(
                        Button::new(SharedString::from(format!("pricing-del-{key}")))
                            .small()
                            .ghost()
                            .label(::djg_l10n::t!("删除"))
                            .on_click(move |_, window, cx| {
                                let t = del_target.clone();
                                del_view.update(cx, |this, cx| this.delete_custom_price(&t, window, cx));
                            }),
                    );
                }
            }

            list = list.child(
                card(cx)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .justify_between()
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .gap_1()
                                    .child(
                                        h_flex()
                                            .gap_2()
                                            .items_center()
                                            .child(div().text_sm().font_medium().child(target.label()))
                                            .child(tag(status_tone, status_label, cx)),
                                    )
                                    .children(detail_lines.into_iter().map(|line| note(line, cx))),
                            )
                            .child(buttons),
                    )
                    .into_any_element(),
            );
        }
        if self.pricing.filter == 0 && unpriced_count == 0 {
            list = list.child(card(cx).child(hint(::djg_l10n::t!("所有已配置模型都已匹配到价格。"), cx)));
        }

        let mut saved_mappings = v_flex().gap_2();
        let mut saved_seen: Vec<(&str, &str)> = Vec::new();
        let mut orphan_count = 0;
        for m in config.billing.mappings.iter().rev() {
            if saved_seen.contains(&(m.provider_id.as_str(), m.model_id.as_str())) {
                continue;
            }
            saved_seen.push((&m.provider_id, &m.model_id));
            if seen.contains(&(m.provider_id.clone(), m.model_id.clone())) {
                continue;
            }
            orphan_count += 1;
            let target = ModelRef::new(m.provider_id.clone(), m.model_id.clone());
            let open_target = target.clone();
            let open_view = this.clone();
            let rm_model = model.clone();
            let rm_target = target.clone();
            saved_mappings = saved_mappings.child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().text_sm().child(target.label()))
                            .child(note(::djg_l10n::t!("参考 {src}"; src: m.source), cx)),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(SharedString::from(format!("pricing-orphan-edit-{orphan_count}")))
                                    .small()
                                    .ghost()
                                    .label(::djg_l10n::t!("改匹配"))
                                    .on_click(move |_, window, cx| {
                                        let t = open_target.clone();
                                        open_view.update(cx, |this, cx| {
                                            this.open_price_matcher(t, String::new(), window, cx)
                                        });
                                    }),
                            )
                            .child(
                                Button::new(SharedString::from(format!("pricing-orphan-del-{orphan_count}")))
                                    .small()
                                    .ghost()
                                    .label(::djg_l10n::t!("删除"))
                                    .on_click(move |_, window, cx| {
                                        let t = rm_target.clone();
                                        update_config(&rm_model, window, cx, move |cfg| {
                                            cfg.billing
                                                .mappings
                                                .retain(|m| m.provider_id != t.provider || m.model_id != t.model);
                                        });
                                    }),
                            ),
                    ),
            );
        }

        let top_picker = ModelPicker::new(
            "pricing-top-target",
            &model,
            Button::new("pricing-top-target-btn")
                .small()
                .primary()
                .icon(IconName::Plus)
                .label(::djg_l10n::t!("手动匹配模型价格")),
            None,
            {
                let view = this.clone();
                move |selected, window, cx| {
                    if let Some(target) = selected {
                        view.update(cx, |this, cx| this.open_price_matcher(target, String::new(), window, cx));
                    }
                }
            },
        );
        v_flex()
            .w_full()
            .gap_4()
            .child(section(
                ::djg_l10n::t!("模型计价"),
                ::djg_l10n::t!("给自动匹配不到价格的模型手动关联参考价格，或直接填写单价。"),
                top_picker,
                cx,
            ))
            .child(hint(
                ::djg_l10n::t!(
                    "计价优先级：手动单价 > 手动匹配 > 自动匹配。手动匹配保存的是价格库参考条目（USD），价格库更新时跟着更新；改价只影响之后的请求。保存一种手动方式会替换该模型原来的另一种手动设置。"
                ),
                cx,
            ))
            .when_some(self.pricing.target.as_ref(), |col, target| {
                col.child(self.matcher_card_view(target, &catalog, &this, cx))
            })
            .child(list)
            .when(orphan_count > 0, |col| {
                col.child(section(
                    ::djg_l10n::t!("已保存的手动匹配（模型已不在服务商列表）"),
                    "",
                    div(),
                    cx,
                ))
                .child(
                    card(cx).child(
                        v_flex()
                            .id("pricing-saved-mappings")
                            .w_full()
                            .max_h(px(320.))
                            .pr_3()
                            .overflow_y_scrollbar()
                            .child(saved_mappings),
                    ),
                )
            })
            .into_any_element()
    }

    fn matcher_card_view(
        &self,
        target: &ModelRef,
        catalog: &djg_plugins::pricing::PriceCatalog,
        view: &Entity<SettingsView>,
        cx: &App,
    ) -> Div {
        let results = catalog.search(&self.pricing.query, 30);
        let results_empty = results.is_empty();
        let rows: Vec<AnyElement> = results
            .into_iter()
            .enumerate()
            .map(|(ix, item)| {
                let source = item.source.clone();
                let view = view.clone();
                h_flex()
                    .gap_2()
                    .py_2()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(cx.theme().border.opacity(0.5))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(div().text_sm().child(item.source.clone()))
                            .child(note(format!("{} · {}", item.provider_name, rate_detail(&item.rate)), cx)),
                    )
                    .child(Button::new(("pricing-pick", ix)).small().primary().label(::djg_l10n::t!("采用")).on_click(
                        move |_, window, cx| {
                            view.update(cx, |this, cx| {
                                if let Some(target) = this.pricing.target.clone() {
                                    this.apply_price_mapping(&target, &source, window, cx);
                                    this.pricing.target = None;
                                    cx.notify();
                                }
                            });
                            kit::ok(window, cx, ::djg_l10n::t!("已保存价格匹配"));
                        },
                    ))
                    .into_any_element()
            })
            .collect();
        let close_view = view.clone();
        card(cx)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_sm().font_semibold().child(::djg_l10n::t!("为 {} 选择参考价格", target.label())))
                    .child(
                        Button::new("pricing-match-close")
                            .small()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip(::djg_l10n::t!("关闭"))
                            .on_click(move |_, _, cx| {
                                close_view.update(cx, |this, cx| {
                                    this.pricing.target = None;
                                    cx.notify();
                                });
                            }),
                    ),
            )
            .child(Input::new(&self.pricing.search_input).small())
            .child(
                v_flex()
                    .id("pricing-catalog-results")
                    .w_full()
                    .max_h(px(320.))
                    .pr_3()
                    .overflow_y_scrollbar()
                    .children(rows),
            )
            .when(results_empty, |col| {
                col.child(hint(::djg_l10n::t!("没有找到参考模型，换个模型名或去掉厂商前缀试试。"), cx))
            })
            .when(self.pricing.query.trim().is_empty(), |col| {
                col.child(note(::djg_l10n::t!("上面显示部分常用模型，输入关键词可搜索价格库全部条目。"), cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use djg_core::ModelRef;
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::SettingsView;
    use crate::model::Model;
    use crate::settings::SettingsTab;
    use crate::testkit::{boot, draw, open};

    #[test]
    fn 单价输入解析() {
        assert_eq!(
            super::parse_rate_input("usd, 1.25, 0.125, 1.5, 10, images"),
            Some(("USD".into(), [1_250_000, 125_000, 1_500_000, 10_000_000], true))
        );
        assert!(super::parse_rate_input("US, 1, 2, 3, 4").is_none());
        assert!(super::parse_rate_input("CNY, -1, 0, 0, 0").is_none());
    }

    #[gpui_kit::test]
    fn 手动匹配价格写进配置并立即用于计价(cx: &mut TestAppContext) {
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core.clone(), cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |view, cx| view.select(SettingsTab::Pricing, cx));
        draw(cx, window);

        let target = ModelRef::new("custom-provider", "custom-model-not-in-catalog");
        assert!(core.billing.rate_for(&target.provider, &target.model).is_none());
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.open_price_matcher(target.clone(), "gpt-5.4-nano".to_string(), window, cx);
                assert_eq!(view.pricing.query, "gpt-5.4-nano");
            });
        })
        .unwrap();
        draw(cx, window);
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |view, cx| view.apply_price_mapping(&target, "openai/gpt-5.4-nano", window, cx));
        })
        .unwrap();
        draw(cx, window);
        assert!(core.billing.rate_for(&target.provider, &target.model).is_some());
        let cfg = core.config.get();
        let mapping = cfg.billing.mapping_for(&target.provider, &target.model).unwrap();
        assert_eq!(mapping.source, "openai/gpt-5.4-nano");
    }

    #[test]
    fn 筛选名称含_free_的可用模型() {
        use djg_core::{ModelInfo, ProviderConfig};
        let mk_model = |id: &str, name: &str| {
            let mut info = ModelInfo::new(id);
            info.name = Some(name.into());
            info
        };
        let providers = vec![
            ProviderConfig {
                id: "openrouter".into(),
                name: "OpenRouter".into(),
                protocol: "openai-chat".into(),
                base_url: "https://openrouter.ai/api/v1".into(),
                api_key: Some("k".into()),
                api_key_env: None,
                headers: Default::default(),
                model_headers: Default::default(),
                keys: Vec::new(),
                models: vec![
                    mk_model("deepseek/deepseek-chat:free", "DeepSeek Chat"),
                    mk_model("openai/gpt-5", "GPT-5"),
                    mk_model("qwen/qwen3", "Qwen3 Free"),
                ],
                quirks: Default::default(),
                local: false,
            },
            ProviderConfig {
                id: "unconfigured".into(),
                name: "No Key".into(),
                protocol: "openai-chat".into(),
                base_url: "https://example.com/v1".into(),
                api_key: None,
                api_key_env: None,
                headers: Default::default(),
                model_headers: Default::default(),
                keys: Vec::new(),
                models: vec![mk_model("vendor/model:free", "Model Free")],
                quirks: Default::default(),
                local: false,
            },
        ];
        let found = super::free_models(&providers);
        let labels: Vec<String> = found.into_iter().map(|m| m.label()).collect();
        assert_eq!(labels, vec!["openrouter/deepseek/deepseek-chat:free", "openrouter/qwen/qwen3"]);
    }
}
