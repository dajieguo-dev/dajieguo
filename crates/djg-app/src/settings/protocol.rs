//! 服务商卡片上的协议选择与「检测协议」：手动切换或探测支持的推理协议（多个支持时优先 Anthropic）。

use std::collections::HashMap;

use djg_plugins::config::{
    PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES, protocol_label, protocol_short, protocols,
};
use djg_plugins::protocol_detect::{ProtocolDetection, detect_provider_protocols};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};

use super::{SettingsView, update_config};
use crate::kit::{self, note, tag};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;

pub(super) struct ProtocolPanel {
    model: Entity<Model>,
    states: HashMap<String, State>,
    gens: HashMap<String, u64>,
}

enum State {
    Running,
    Done(Result<String, String>),
}

/// 该协议适配器拼地址的常见习惯；用来在手动切协议而地址可能不匹配时给出提示（Anthropic 两种地址都能自己处理）。
pub(super) fn base_matches_protocol(protocol: &str, base_url: &str) -> bool {
    let b = base_url.trim().trim_end_matches('/');
    match protocol {
        PROTOCOL_OPENAI_CHAT | PROTOCOL_OPENAI_RESPONSES => b.ends_with("/v1"),
        PROTOCOL_GEMINI => b.ends_with("/v1beta"),
        _ => true,
    }
}

/// 切换协议时更新 `ProviderEntry`；非 Chat Completions 协议不保留聊天专属兼容开关。
pub(super) fn apply_protocol_choice(entry: &mut djg_plugins::ProviderEntry, protocol: &str, base_url: Option<&str>) {
    entry.protocol = Some(protocol.to_string());
    if let Some(b) = base_url {
        entry.base_url = Some(b.to_string());
    }
    if protocol != PROTOCOL_OPENAI_CHAT {
        entry.send_reasoning = None;
        entry.thinking_param = None;
    }
}

/// 只保留 harness 里实际安装了适配器的协议。
pub(super) fn filter_installed(det: ProtocolDetection, installed: &[String]) -> ProtocolDetection {
    ProtocolDetection { supported: det.supported.into_iter().filter(|s| installed.contains(&s.protocol)).collect() }
}

pub(super) fn supported_names(ids: &[String]) -> String {
    ids.iter().map(|id| protocol_short(id)).collect::<Vec<_>>().join(" / ")
}

impl ProtocolPanel {
    pub fn new(model: Entity<Model>) -> Self {
        Self { model, states: HashMap::new(), gens: HashMap::new() }
    }

    /// 协议标签改成的下拉按钮：可以在已安装协议里手动切换。
    pub fn protocol_button(
        &self,
        current: &str,
        provider_id: &str,
        view: &Entity<SettingsView>,
        cx: &App,
    ) -> impl IntoElement {
        let selected = current.to_string();
        let id = provider_id.to_string();
        let view = view.clone();
        let model = self.model.clone();
        let label = protocol_short(&selected).to_string();
        let base_now = self.model.read(cx).provider(&id).map(|p| p.base_url.clone()).unwrap_or_default();
        let mut installed = self.model.read(cx).core.harness.protocols();
        let builtins = protocols();
        installed.sort_by_key(|name| builtins.iter().position(|(pid, _, _)| pid == name).unwrap_or(usize::MAX));
        let mut options: Vec<(String, String)> =
            installed.into_iter().map(|pid| (pid.clone(), protocol_label(&pid).to_string())).collect();
        if !options.iter().any(|(pid, _)| pid == &selected) {
            options.push((selected.clone(), protocol_label(&selected).to_string()));
        }

        Button::new(SharedString::from(format!("proto-pick-{id}")))
            .ghost()
            .small()
            .label(label)
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.min_w(px(260.));
                for (pid, plabel) in &options {
                    let (view, model, id, pid_c, plabel_c, base_now_item) =
                        (view.clone(), model.clone(), id.clone(), pid.clone(), plabel.clone(), base_now.clone());
                    menu = menu.item(
                        PopupMenuItem::new(plabel.clone())
                            .checked(*pid == selected)
                            .on_click(move |_, window, cx| {
                                let proto_for_cfg = pid_c.clone();
                                let cid = id.clone();
                                update_config(&model, window, cx, move |c| {
                                    if let Some(entry) = c.providers.get_mut(&cid) {
                                        apply_protocol_choice(entry, &proto_for_cfg, None);
                                    }
                                });
                                view.update(cx, |v, cx| {
                                    v.probes.remove(&id);
                                    cx.notify();
                                });
                                if !base_matches_protocol(&pid_c, &base_now_item) {
                                    kit::warn(
                                        window,
                                        cx,
                                        ::djg_l10n::t!("已切换为 {name}；当前接口地址可能不匹配该协议，建议点「检测协议」自动校准地址";
                                            name: plabel_c
                                        ),
                                    );
                                }
                            }),
                    );
                }
                menu
            })
    }

    pub fn detect_button(&self, provider_id: &str, view: &Entity<SettingsView>) -> Button {
        let running = matches!(self.states.get(provider_id), Some(State::Running));
        let id = provider_id.to_string();
        let view = view.clone();
        Button::new(SharedString::from(format!("detect-proto-{provider_id}")))
            .small()
            .outline()
            .icon(IconName::Globe)
            .label(::djg_l10n::t!("检测协议"))
            .tooltip(::djg_l10n::t!("探测接口支持的推理协议，多个协议支持时优先使用 Anthropic"))
            .disabled(running)
            .on_click(move |_, window, cx| {
                view.update(cx, |v, cx| v.protocol_panel.query(&id, window, cx));
            })
    }

    pub fn query(&mut self, id: &str, window: &Window, cx: &mut Context<SettingsView>) {
        let ticket = {
            let entry = self.gens.entry(id.to_string()).or_insert(0);
            *entry += 1;
            *entry
        };
        let (provider, config, runtime) = {
            let m = self.model.read(cx);
            let Some(provider) = m.provider(id).cloned() else {
                self.states.insert(id.to_string(), State::Done(Err(::djg_l10n::t!("找不到这个服务商").to_string())));
                cx.notify();
                return;
            };
            (provider, m.core.config.clone(), m.core.harness.runtime().clone())
        };
        self.states.insert(id.to_string(), State::Running);
        cx.notify();
        let id = id.to_string();
        cx.spawn_in(window, async move |this, cx| {
            let out = cx
                .background_executor()
                .spawn(async move { runtime.block_on(detect_provider_protocols(config, &provider)) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.protocol_panel.gens.get(&id).copied() != Some(ticket)
                    || this.model.read(cx).provider(&id).is_none()
                {
                    return;
                }
                let state = match out {
                    Ok(det) => {
                        let installed = this.model.read(cx).core.harness.protocols();
                        let det = filter_installed(det, &installed);
                        let current = this.model.read(cx).provider(&id).map(|p| p.protocol.clone()).unwrap_or_default();
                        match det.preferred(&current).cloned() {
                            Some(pref) => {
                                let supported_names = supported_names(&det.protocol_ids());
                                let chosen_label = protocol_label(&pref.protocol).to_string();
                                let base_url = pref.base_url.clone();
                                let protocol = pref.protocol.clone();
                                let cid = id.clone();
                                update_config(&this.model, window, cx, move |c| {
                                    if let Some(entry) = c.providers.get_mut(&cid) {
                                        apply_protocol_choice(entry, &protocol, Some(&base_url));
                                    }
                                });
                                this.probes.remove(&id);
                                State::Done(Ok(::djg_l10n::t!(
                                    "支持：{supported}；已选 {chosen}";
                                    supported: supported_names,
                                    chosen: chosen_label
                                )))
                            }
                            None => State::Done(Err(::djg_l10n::t!(
                                "未检测到支持的推理协议，请检查接口地址、密钥权限或模型分组"
                            )
                            .to_string())),
                        }
                    }
                    Err(e) => State::Done(Err(e)),
                };
                this.protocol_panel.states.insert(id, state);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn render_status(&self, provider_id: &str, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme();
        let el = match self.states.get(provider_id)? {
            State::Running => h_flex().gap_2().child(note(::djg_l10n::t!("正在检测协议…"), cx)).into_any_element(),
            State::Done(Err(msg)) => h_flex()
                .gap_2()
                .items_start()
                .child(tag(Tone::Bad, ::djg_l10n::t!("协议检测失败"), cx))
                .child(div().flex_1().min_w_0().text_xs().text_color(theme.danger).child(msg.clone()))
                .into_any_element(),
            State::Done(Ok(text)) => h_flex()
                .gap_2()
                .items_start()
                .child(tag(Tone::Info, ::djg_l10n::t!("协议"), cx))
                .child(div().flex_1().min_w_0().text_xs().text_color(theme.muted_foreground).child(text.clone()))
                .into_any_element(),
        };
        Some(el)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use djg_plugins::config::{PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, ProviderEntry};
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{State, apply_protocol_choice, base_matches_protocol};
    use crate::model::Model;
    use crate::settings::{AddProvider, SettingsTab, SettingsView};
    use crate::testkit::{boot, draw, open};

    struct MockHttp {
        origin: String,
        stop: Arc<AtomicBool>,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Drop for MockHttp {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
        }
    }

    fn serve_probe_conn(mut stream: TcpStream, seen: Arc<std::sync::Mutex<Vec<String>>>) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut buf = [0u8; 16384];
        let mut n = 0;
        let header_end = loop {
            if let Some(pos) = buf[..n].windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if n == buf.len() {
                return;
            }
            match stream.read(&mut buf[n..]) {
                Ok(0) | Err(_) => return,
                Ok(k) => n += k,
            }
        };
        let head_so_far = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut content_len = 0usize;
        for line in head_so_far.split("\r\n").skip(1) {
            if let Some((k, v)) = line.split_once(':')
                && k.eq_ignore_ascii_case("content-length")
            {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
        while n < header_end + content_len {
            if n == buf.len() {
                break;
            }
            match stream.read(&mut buf[n..]) {
                Ok(0) | Err(_) => break,
                Ok(k) => n += k,
            }
        }
        let head = String::from_utf8_lossy(&buf[..n]).to_string();
        let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
        seen.lock().unwrap().push(path.clone());
        let (status, body) = match path.as_str() {
            "/v1/messages" => (
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"model: invalid type"}}"#
                    .to_string(),
            ),
            "/v1/chat/completions" => (400, r#"{"error":{"message":"field model must be a string"}}"#.to_string()),
            _ => (404, r#"{"error":{"message":"Invalid URL (POST)"}}"#.to_string()),
        };
        let status_text = if status == 400 { "Bad Request" } else { "Not Found" };
        let resp = format!(
            "HTTP/1.1 {status} {status_text}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
    }

    fn start_mock() -> MockHttp {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_t = seen.clone();
        thread::spawn(move || {
            let start = Instant::now();
            while !flag.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(30) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let s2 = seen_t.clone();
                        thread::spawn(move || serve_probe_conn(stream, s2));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(3)),
                }
            }
        });
        MockHttp { origin, stop, seen }
    }

    #[test]
    fn protocol_choice_and_base_matching_rules() {
        assert!(base_matches_protocol(PROTOCOL_OPENAI_CHAT, "https://h.example.com/v1"));
        assert!(!base_matches_protocol(PROTOCOL_OPENAI_CHAT, "https://h.example.com"));
        assert!(base_matches_protocol(PROTOCOL_GEMINI, "https://h.example.com/v1beta"));
        assert!(!base_matches_protocol(PROTOCOL_GEMINI, "https://h.example.com/v1"));
        assert!(base_matches_protocol("anthropic", "https://h.example.com"));

        let mut e = djg_plugins::ProviderEntry {
            protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
            send_reasoning: Some(true),
            thinking_param: Some(true),
            ..Default::default()
        };
        apply_protocol_choice(&mut e, "anthropic", Some("https://h.example.com/v1"));
        assert_eq!(e.protocol.as_deref(), Some("anthropic"));
        assert_eq!(e.base_url.as_deref(), Some("https://h.example.com/v1"));
        assert_eq!(e.send_reasoning, None);
        assert_eq!(e.thinking_param, None);
    }

    #[gpui_kit::test]
    fn card_detect_protocol_switches_entry_to_anthropic_and_draws(cx: &mut TestAppContext) {
        let mock = start_mock();
        let (_rig, core) = boot(&[]);
        core.config
            .update(|c| {
                c.providers.insert(
                    "proto-relay".into(),
                    ProviderEntry {
                        name: Some("协议中转".into()),
                        protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                        base_url: Some(format!("{}/v1", mock.origin)),
                        send_reasoning: Some(true),
                        thinking_param: Some(true),
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        core.config.credentials().set("proto-relay", "sk-proto-test").unwrap();
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, view) = open(cx, |window, cx| cx.new(|cx| SettingsView::new(model.clone(), window, cx)));
        view.update(cx, |v, cx| v.select(SettingsTab::Models, cx));
        cx.update_window(window, |_, window, cx| {
            view.update(cx, |v, cx| v.protocol_panel.query("proto-relay", window, cx))
        })
        .unwrap();
        for _ in 0..500 {
            cx.run_until_parked();
            if !view.read_with(cx, |v, _| matches!(v.protocol_panel.states.get("proto-relay"), Some(State::Running))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let (proto, entry) = model.update(cx, |m, _| {
            let p = m.provider("proto-relay").unwrap().clone();
            let e = m.core.config.effective_entry("proto-relay").unwrap();
            (p.protocol.clone(), e)
        });
        assert_eq!(proto, PROTOCOL_ANTHROPIC);
        assert_eq!(entry.protocol.as_deref(), Some(PROTOCOL_ANTHROPIC));
        assert_eq!(entry.send_reasoning, None);
        assert_eq!(entry.thinking_param, None);
        view.update(cx, |v, _| match v.protocol_panel.states.get("proto-relay") {
            Some(State::Done(Ok(msg))) => assert!(msg.contains("Anthropic"), "msg={msg}"),
            _ => panic!("协议检测应成功"),
        });
        draw(cx, window);
        cx.run_until_parked();
        draw(cx, window);
    }

    #[gpui_kit::test]
    fn add_provider_dialog_detect_protocol_prefers_anthropic(cx: &mut TestAppContext) {
        let mock = start_mock();
        let (_rig, core) = boot(&[]);
        cx.update(gpui_kit::init);
        let model = cx.update(|cx| cx.new(|cx| Model::new(core, cx)));
        let (window, form) = open(cx, move |window, cx| cx.new(|cx| AddProvider::new(model, window, cx)));
        cx.update_window(window, |_, window, cx| {
            form.update(cx, |f, cx| {
                f.base_url.update(cx, |i, cx| i.set_value(mock.origin.clone(), window, cx));
                f.key.update(cx, |i, cx| i.set_value("sk-key", window, cx));
                f.detect_protocol(window, cx);
            })
        })
        .unwrap();
        for _ in 0..500 {
            cx.run_until_parked();
            if !form.read_with(cx, |f, _| f.proto_busy) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        form.read_with(cx, |f, _| {
            let detail = match &f.proto_status {
                Some(Ok(s)) => format!("Ok({s})"),
                Some(Err(e)) => format!("Err({e})"),
                None => "None".to_string(),
            };
            assert_eq!(f.protocol, PROTOCOL_ANTHROPIC, "proto_status={detail} seen={:?}", mock.seen.lock().unwrap());
            assert!(matches!(f.proto_status, Some(Ok(_))), "status={detail}");
        });
        draw(cx, window);
    }
}
