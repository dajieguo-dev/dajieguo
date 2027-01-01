//! 每个对话、每种浏览器单独启动。只记录自己创建的标签，永远不枚举用户的浏览器配置。
mod pipe;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::json;
use tokio::sync::Mutex;

use super::{
    BrowserCommand, BrowserImage, BrowserReply, check_action_payload, denied_host, display_url, normalize_url,
    snapshot_js::INIT_SCRIPT,
};
use crate::config::ConfigStore;
use pipe::Pipe;

fn disconnected() -> String {
    ::djg_l10n::t!("独立浏览器连接已断开或超时。请先检查恢复记录和标签，不要重复提交。").into()
}
fn missing() -> String {
    ::djg_l10n::t!("找不到可操作的浏览器标签，请用 list_tabs 核对编号或用 open_tab 新建。").into()
}
fn allowed(url: &str, config: &ConfigStore) -> bool {
    url == "about:blank"
        || ((url.starts_with("https://") || url.starts_with("http://"))
            && normalize_url(url).is_ok()
            && denied_host(url, &config.get().permissions.deny).is_none())
}
fn blocked(url: &str) -> String {
    ::djg_l10n::t!("浏览器已阻止访问 {url}。";url:display_url(url))
}

pub(crate) struct External {
    config: Arc<ConfigStore>,
    instances: parking_lot::Mutex<HashMap<(String, String), BrowserSlot>>,
    #[cfg(test)]
    pub(crate) headless: std::sync::atomic::AtomicBool,
}

type BrowserSlot = Arc<Mutex<Option<Browser>>>;

struct Browser {
    pipe: Pipe,
    tabs: BTreeMap<u64, Tab>,
    current: Option<u64>,
}
#[derive(Clone)]
struct Tab {
    target: String,
    session: String,
    manual: bool,
    generation: u64,
    needs_snapshot: bool,
}

impl External {
    pub fn new(config: Arc<ConfigStore>) -> Self {
        Self {
            config,
            instances: Default::default(),
            #[cfg(test)]
            headless: Default::default(),
        }
    }

    fn instance(&self, session: &str, backend: &str) -> BrowserSlot {
        let mut slots = self.instances.lock();
        slots.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot.try_lock().map_or(true, |browser| browser.as_ref().is_some_and(|b| !b.pipe.closed()))
        });
        slots.entry((session.into(), backend.into())).or_default().clone()
    }

    pub fn status(&self, session: &str, backend: &str) -> Option<Option<super::ExternalTab>> {
        let slot = self.instances.lock().get(&(session.into(), backend.into())).cloned();
        let Some(slot) = slot else {
            return Some(None);
        };
        let browser = slot.try_lock().ok()?;
        Some(browser.as_ref().filter(|b| !b.pipe.closed()).and_then(|browser| {
            let id = browser.current.or_else(|| browser.tabs.keys().next().copied())?;
            let tab = browser.tabs.get(&id)?;
            Some(super::ExternalTab { id, manual: tab.manual })
        }))
    }

    pub async fn end(&self, session: &str, backend: &str, expected: Option<u64>) -> Result<(), String> {
        let slot = self.instance(session, backend);
        let mut entry = slot.lock().await;
        if let Some(id) = expected
            && entry.as_ref().is_some_and(|browser| !browser.tabs.contains_key(&id))
        {
            return Err(missing());
        }
        if let Some(browser) = entry.take() {
            browser.pipe.shutdown().await;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn disconnect_for_test(&self, session: &str, backend: &str) {
        self.end(session, backend, None).await.unwrap();
    }

    #[cfg(test)]
    pub(crate) async fn close_as_user(&self, session: &str, backend: &str, tab: u64) {
        let slot = self.instance(session, backend);
        let mut entry = slot.lock().await;
        let browser = entry.as_mut().unwrap();
        let target = browser.tabs[&tab].target.clone();
        browser.pipe.call(None, "Target.closeTarget", json!({"targetId":target})).await.unwrap();
    }

    pub async fn run(&self, backend: &str, cmd: BrowserCommand) -> Result<BrowserReply, String> {
        if !super::session_data::valid_session(&cmd.session_id)
            || super::session_data::retired_marker(&self.config.paths().browser_dir(), &cmd.session_id).exists()
        {
            return Err(disconnected());
        }
        if let Some(url) = cmd.args["url"].as_str()
            && !allowed(url, &self.config)
        {
            return Err(blocked(url));
        }
        let slot = self.instance(&cmd.session_id, backend);
        let mut entry = slot.lock().await;
        if entry.as_ref().is_some_and(|browser| browser.pipe.closed()) {
            *entry = None;
        }
        if entry.is_none() {
            if cmd.action == "list_tabs" {
                return Ok(BrowserReply::text("[]"));
            }
            if !matches!(cmd.action.as_str(), "open_tab" | "navigate") || cmd.args.get("tab_id").is_some() {
                return Err(missing());
            }
            #[cfg(test)]
            let headless = self.headless.load(std::sync::atomic::Ordering::Relaxed);
            #[cfg(not(test))]
            let headless = false;
            let mut pipe = Pipe::start(self.config.clone(), &cmd.session_id, backend, headless)?;
            pipe.call(None, "Browser.setDownloadBehavior", json!({"behavior":"deny"})).await?;
            *entry = Some(Browser { pipe, tabs: BTreeMap::new(), current: None });
        }
        let browser = entry.as_mut().ok_or_else(missing)?;
        let result = tokio::time::timeout(Duration::from_secs(30), browser.execute(cmd, &self.config))
            .await
            .unwrap_or_else(|_| Err(disconnected()));
        if browser.tabs.is_empty()
            && let Some(browser) = entry.take()
        {
            browser.pipe.shutdown().await;
        }
        result
    }
}

impl Browser {
    async fn open(&mut self) -> Result<u64, String> {
        let target = self
            .pipe
            .call(None, "Target.createTarget", json!({"url":"about:blank","newWindow":self.tabs.is_empty()}))
            .await?["targetId"]
            .as_str()
            .ok_or_else(disconnected)?
            .to_owned();
        let session = match self.attach(&target).await {
            Ok(session) => session,
            Err(error) => {
                let _ = self.pipe.call(None, "Target.closeTarget", json!({"targetId":target})).await;
                return Err(error);
            }
        };
        // 标签编号在独立进程重启后也不能意外指向新建的页面，保持在 JavaScript 安全整数范围内。
        let id = (uuid::Uuid::new_v4().as_u128() as u64 & ((1 << 52) - 1)) + 1;
        self.tabs.insert(id, Tab { target, session, manual: false, generation: 0, needs_snapshot: false });
        self.current = Some(id);
        Ok(id)
    }

    async fn attach(&mut self, target: &str) -> Result<String, String> {
        let attached = self.pipe.call(None, "Target.attachToTarget", json!({"targetId":target,"flatten":true})).await?;
        let session = attached["sessionId"].as_str().ok_or_else(disconnected)?.to_owned();
        self.pipe
            .call(
                Some(&session),
                "Fetch.enable",
                json!({"patterns":[{"resourceType":"Document","requestStage":"Request"}]}),
            )
            .await?;
        self.pipe.call(Some(&session), "Page.setInterceptFileChooserDialog", json!({"enabled":true})).await?;
        Ok(session)
    }

    async fn execute(&mut self, cmd: BrowserCommand, config: &ConfigStore) -> Result<BrowserReply, String> {
        let action = cmd.action.as_str();
        let args = &cmd.args;
        if action == "list_tabs" || (action == "navigate" && args["tab_id"].is_null()) {
            let targets = self.pipe.call(None, "Target.getTargets", json!({})).await?;
            let targets = targets["targetInfos"].as_array().ok_or_else(disconnected)?;
            let mut rows = Vec::new();
            self.tabs.retain(|id, tab| {
                let Some(info) = targets.iter().find(|t| t["targetId"] == tab.target) else { return false };
                let mut row = json!({"tab_id":id,"manual":tab.manual,"target":Some(*id)==self.current});
                if !tab.manual
                    && let Some(url) = info["url"].as_str().filter(|url| allowed(url, config))
                {
                    row["url"] = json!(display_url(url));
                }
                rows.push(row);
                true
            });
            if self.current.is_some_and(|id| !self.tabs.contains_key(&id)) {
                self.current = None;
            }
            if action == "list_tabs" {
                return Ok(BrowserReply::text(json!(rows).to_string()));
            }
        }
        let requested = args["tab_id"].as_u64();
        let id = if action == "open_tab"
            || args["_new_tab"] == true
            || (action == "navigate" && requested.or(self.current).is_none())
        {
            self.open().await?
        } else {
            requested.or(self.current).ok_or_else(missing)?
        };
        let tab = self.tabs.get(&id).ok_or_else(missing)?.clone();
        if tab.manual && !matches!(action, "resume" | "_target") {
            return Err(
                ::djg_l10n::t!("独立浏览器标签已交给用户。请等用户完成操作后用 resume 恢复，再重新读取页面。").into()
            );
        }
        if tab.needs_snapshot && matches!(action, "click" | "type" | "hover" | "press_key" | "scroll" | "select") {
            return Err(::djg_l10n::t!("交还控制后请先用 snapshot 重新读取页面，旧元素编号已失效。").into());
        }
        let sid = Some(tab.session.as_str());
        if action == "_target" || !args["_target"].is_null() {
            let live = self.pipe.call(sid, "Page.getFrameTree", json!({})).await?;
            let frame = &live["frameTree"]["frame"];
            let url = frame["url"].as_str().ok_or_else(disconnected)?;
            let stamp = json!({"control":tab.generation,"document":frame["loaderId"],
                "location":djg_core::tool::content_digest(url.as_bytes())});
            if action == "_target" {
                if !allowed(url, config) {
                    return Err(blocked(url));
                }
                return Ok(BrowserReply::text(
                    json!({"stamp":stamp,"url":if tab.manual { String::new() } else { display_url(url) }}).to_string(),
                ));
            }
            let expected = &args["_target"];
            if expected["control"] != stamp["control"] || (expected.get("document").is_some() && *expected != stamp) {
                return Err(::djg_l10n::t!("浏览器目标或控制权已变化，请重新读取页面后发起操作。").into());
            }
        }
        match action {
            "close_tab" => {
                let response = self.pipe.call(None, "Target.closeTarget", json!({"targetId":tab.target})).await?;
                if response["success"] == false {
                    return Err(disconnected());
                }
                self.tabs.remove(&id);
                if self.current == Some(id) {
                    self.current = None;
                }
                return Ok(BrowserReply::text(json!({"closed":id}).to_string()));
            }
            "handoff" | "resume" => {
                let manual = action == "handoff";
                if !manual && !tab.manual {
                    return Err(missing());
                }
                // 手动期间允许用户自己选择文件，交还后重新拦截自动化文件选择。
                self.pipe.call(sid, "Page.setInterceptFileChooserDialog", json!({"enabled":!manual})).await?;
                let target = self.tabs.get_mut(&id).ok_or_else(missing)?;
                target.manual = manual;
                target.generation = target.generation.wrapping_add(1);
                if !manual {
                    // 交还后换一套独立执行环境，让此前即使仍存在于 DOM 中的引用也失效。
                    target.needs_snapshot = true;
                }
                self.current = Some(id);
                if manual {
                    let _ = self.pipe.call(None, "Target.activateTarget", json!({"targetId":tab.target})).await;
                }
                return Ok(BrowserReply::text(
                    json!({"tab_id":id,"manual":manual,"refresh_snapshot":!manual}).to_string(),
                ));
            }
            "switch_tab" => {
                self.pipe.call(None, "Target.activateTarget", json!({"targetId":tab.target})).await?;
            }
            _ => {}
        }
        if action != "snapshot" || args["review_only"] != true {
            self.current = Some(id);
        }
        let mut loader = None;
        if matches!(action, "navigate" | "open_tab")
            && let Some(url) = args["url"].as_str()
        {
            let result = self.pipe.call(sid, "Page.navigate", json!({"url":url})).await?;
            if result.get("errorText").is_some() || result["isDownload"] == true {
                return Err(::djg_l10n::t!(
                    "独立浏览器导航失败，请检查网络、网址和禁止规则。文件下载请使用内置浏览器。"
                )
                .into());
            }
            loader = result["loaderId"].as_str().map(str::to_owned);
        }
        let wait = action == "wait_for";
        let end = Instant::now()
            + Duration::from_millis(if wait { args["timeout_ms"].as_u64().unwrap_or(5000).min(15000) } else { 15000 });
        loop {
            if Instant::now() >= end {
                return Err(::djg_l10n::t!("等待页面元素或文字超时。").into());
            }
            let frame = self.pipe.call(sid, "Page.getFrameTree", json!({})).await?;
            let frame = &frame["frameTree"]["frame"];
            let url = frame["url"].as_str().ok_or_else(disconnected)?;
            if !matches!(action, "navigate" | "open_tab")
                && let Some(document) = args["_target"].get("document")
                && (&frame["loaderId"] != document
                    || args["_target"]["location"] != djg_core::tool::content_digest(url.as_bytes()))
            {
                return Err(::djg_l10n::t!("浏览器目标或控制权已变化，请重新读取页面后发起操作。").into());
            }
            if !allowed(url, config) || frame.get("unreachableUrl").is_some() {
                return Err(blocked(url));
            }
            if loader.as_ref().is_some_and(|l| frame["loaderId"] != *l) {
                tokio::time::sleep(Duration::from_millis(80)).await;
                continue;
            }
            // 在独立执行环境使用同一套 DOM 定位规则，网页自身不能替换动作函数。
            let world = self
                .pipe
                .call(
                    sid,
                    "Page.createIsolatedWorld",
                    json!({"frameId":frame["id"],"worldName":format!("djg-{}",tab.generation)}),
                )
                .await?;
            let context = world["executionContextId"].as_u64().ok_or_else(disconnected)?;
            let expected = serde_json::to_string(url).map_err(|_| disconnected())?;
            let expression = format!(
                "document.readyState !== 'loading' && location.href.split('#')[0] === {expected}.split('#')[0]"
            );
            let ready =
                self.pipe.call(sid, "Runtime.evaluate", json!({"contextId":context,"expression":expression})).await?;
            if ready["result"]["value"] != true {
                tokio::time::sleep(Duration::from_millis(80)).await;
                continue;
            }
            if matches!(action, "navigate" | "open_tab" | "switch_tab") {
                return Ok(BrowserReply::text(json!({"tab_id":id,"url":display_url(url)}).to_string()));
            }
            if action == "screenshot" && cmd.want_image {
                let result = self
                    .pipe
                    .call(sid, "Page.captureScreenshot", json!({"format":"png","captureBeyondViewport":false}))
                    .await?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(result["data"].as_str().ok_or_else(disconnected)?)
                    .map_err(|_| disconnected())?;
                if bytes.len() < 24 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                    return Err(disconnected());
                }
                let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
                let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
                let current = self.pipe.call(sid, "Page.getFrameTree", json!({})).await?;
                if current["frameTree"]["frame"]["loaderId"] != frame["loaderId"] || !allowed(url, config) {
                    return Err(missing());
                }
                return Ok(BrowserReply::with_image(
                    format!("Tab #{id}, {width}×{height} px"),
                    BrowserImage { media_type: "image/png".into(), width, height, bytes },
                ));
            }
            let action = if action == "screenshot" { "snapshot" } else { action };
            let mut params = json!({"action":action,"managed_external":true});
            for key in [
                "ref",
                "selector",
                "key",
                "text",
                "submit",
                "value",
                "direction",
                "amount",
                "offset",
                "url_contains",
                "state",
            ] {
                if let Some(value) = args.get(key) {
                    params[key] = value.clone();
                }
            }
            let expression = format!(
                "{}\nlocation.href === {expected} ? window.__djg_action({params}) : null",
                INIT_SCRIPT.as_str()
            );
            let response = self
                .pipe
                .call(
                    sid,
                    "Runtime.evaluate",
                    json!({"contextId":context,"expression":expression,"returnByValue":true}),
                )
                .await?;
            let mut data = response["result"]["value"].clone();
            if !data.is_object() || !allowed(url, config) {
                return Err(disconnected());
            }
            if data["opens_new_tab"] == true {
                return Err(::djg_l10n::t!(
                    "此链接会打开新标签。请核对链接地址后用 open_tab 打开，或接管浏览器完成操作。"
                )
                .into());
            }
            if data["ok"] == false {
                return Err(data["error"].as_str().map(str::to_owned).unwrap_or_else(disconnected));
            }
            if wait && data["matched"] != true {
                tokio::time::sleep(Duration::from_millis(125)).await;
                continue;
            }
            if matches!(action, "click" | "press_key" | "type") {
                let targets = self.pipe.call(None, "Target.getTargets", json!({})).await?;
                if targets["targetInfos"].as_array().is_some_and(|rows| {
                    rows.iter().any(|row| {
                        row["type"] == "page"
                            && row["openerId"] == tab.target
                            && !self.tabs.values().any(|known| row["targetId"] == known.target)
                    })
                }) {
                    return Err(::djg_l10n::t!(
                        "页面打开了独立浏览器未管理的新窗口。请接管浏览器查看结果，再决定是否继续。"
                    )
                    .into());
                }
            }
            data["tab_id"] = json!(id);
            let text = data.to_string();
            check_action_payload(action, &text)?;
            if action == "snapshot" {
                self.tabs.get_mut(&id).ok_or_else(missing)?.needs_snapshot = false;
            }
            return Ok(BrowserReply::text(text));
        }
    }
}
