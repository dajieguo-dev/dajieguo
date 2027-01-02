//! 检测一个 API 地址支持哪些推理协议（Anthropic / OpenAI Chat / OpenAI Responses / Gemini）。
//!
//! 原则：
//! - 不按站点域名特判；协议路由是否命中以「路由错误 vs 参数/模型错误」区分。
//! - 绝不消耗推理 Token：OpenAI/Anthropic 探针只带类型错误的 `{"model":123}`（没有消息内容，必在参数校验失败）；
//!   Gemini 模型名用不存在的假模型、请求体 `{}`（没有 `contents`），同样在生成前失败。
//! - 每个候选根同时探测一个乱写路径作对照，避免全局参数中间件在路由分发前统一回 400 造成假阳性。
//! - 多个协议同时支持时优先 Anthropic。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use djg_core::ProviderConfig;
use futures::future::join_all;
use serde_json::{Value, json};

use crate::config::{
    ConfigStore, PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES,
};
use crate::llm_http::{Http, host_of, is_local, with_headers};

const PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const PROBE_MODEL: &str = "dajieguo-protocol-probe-nonexistent";
const NO_SUCH_PATH: &str = "dajieguo-no-such-endpoint";

/// 内置协议的常规回退顺序（Anthropic 永远第一）。
pub const PROTOCOL_PRIORITY: [&str; 4] =
    [PROTOCOL_ANTHROPIC, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES, PROTOCOL_GEMINI];

/// 一个协议在当前服务地址下探测成功，且 `base_url` 与该协议适配器的地址拼接规则兼容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolSupport {
    pub protocol: String,
    pub base_url: String,
    pub status: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtocolDetection {
    /// 支持的协议，顺序固定为 [`PROTOCOL_PRIORITY`]（Anthropic 在最前）。
    pub supported: Vec<ProtocolSupport>,
}

impl ProtocolDetection {
    pub fn protocol_ids(&self) -> Vec<String> {
        self.supported.iter().map(|s| s.protocol.clone()).collect()
    }

    /// 选择推荐协议：支持 Anthropic 则优先 Anthropic；不支持 Anthropic 时当前协议仍受支持则保留当前协议，
    /// 否则按 OpenAI Chat → OpenAI Responses → Gemini 回退。
    pub fn preferred(&self, current: &str) -> Option<&ProtocolSupport> {
        let ids = self.protocol_ids();
        let chosen = choose_protocol(&ids, current)?;
        self.supported.iter().find(|s| s.protocol == chosen)
    }
}

/// 纯函数版的推荐协议选择，便于测试与复用。
pub fn choose_protocol(supported: &[String], current: &str) -> Option<String> {
    if supported.iter().any(|p| p == PROTOCOL_ANTHROPIC) {
        return Some(PROTOCOL_ANTHROPIC.to_string());
    }
    if !current.is_empty() && supported.iter().any(|p| p == current) {
        return Some(current.to_string());
    }
    PROTOCOL_PRIORITY.iter().skip(1).find(|p| supported.iter().any(|s| s.as_str() == **p)).map(|s| (*s).to_string())
}

pub async fn detect_provider_protocols(
    config: Arc<ConfigStore>,
    provider: &ProviderConfig,
) -> Result<ProtocolDetection, String> {
    let http = Http::new(config);
    detect_with_http(&http, provider).await
}

#[derive(Clone, Copy)]
enum ProbeKind {
    Anthropic,
    OpenAi,
    Gemini,
}

struct Candidate {
    protocol: &'static str,
    base_url: String,
    url: String,
    control_url: String,
    kind: ProbeKind,
}

struct FetchItem {
    url: String,
    label_path: String,
    body: Value,
    kind: ProbeKind,
}

struct ProbeResp {
    status: u16,
    json: Option<Value>,
    text: String,
}

async fn detect_with_http(http: &Http, provider: &ProviderConfig) -> Result<ProtocolDetection, String> {
    if provider.api_key.is_none() && !is_local(&provider.base_url) {
        return Err(::djg_l10n::t!("请先填写 API Key 再检测协议").to_string());
    }
    let candidates = build_candidates(&provider.base_url)?;
    let client = http.client().map_err(|e| e.to_string())?;

    let mut fetch_list: Vec<FetchItem> = Vec::new();
    let mut seen_urls: HashSet<String> = HashSet::new();
    for c in &candidates {
        for (url, body, kind) in [(&c.url, probe_body(c.kind), c.kind), (&c.control_url, control_body(c.kind), c.kind)]
        {
            if seen_urls.insert(url.clone()) {
                let label_path = reqwest::Url::parse(url).map(|u| u.path().to_string()).unwrap_or_default();
                fetch_list.push(FetchItem { url: url.clone(), label_path, body, kind });
            }
        }
    }

    let results = join_all(fetch_list.iter().map(|item| fetch_one(http, &client, provider, item))).await;
    let mut map: HashMap<String, Result<ProbeResp, String>> = HashMap::new();
    for (item, res) in fetch_list.into_iter().zip(results) {
        map.insert(item.url, res);
    }

    let probe_urls: HashSet<&str> = candidates.iter().map(|c| c.url.as_str()).collect();
    let mut auth_failures = 0usize;
    let mut http_responses = 0usize;
    let mut transport_errors = Vec::new();
    for (url, r) in &map {
        match r {
            Ok(resp) => {
                if probe_urls.contains(url.as_str()) {
                    http_responses += 1;
                    if is_auth_error(resp.status, &resp.text) {
                        auth_failures += 1;
                    }
                }
            }
            Err(e) => transport_errors.push(e.clone()),
        }
    }
    if http_responses == 0 && !transport_errors.is_empty() {
        return Err(transport_errors[0].clone());
    }

    let mut supported: Vec<ProtocolSupport> = Vec::new();
    for proto in PROTOCOL_PRIORITY {
        for c in candidates.iter().filter(|c| c.protocol == proto) {
            let Some(Ok(resp)) = map.get(&c.url) else { continue };
            if is_auth_error(resp.status, &resp.text) {
                continue;
            }
            let control = map.get(&c.control_url).and_then(|r| r.as_ref().ok());
            if classify_probe(resp, control) {
                supported.push(ProtocolSupport {
                    protocol: proto.to_string(),
                    base_url: c.base_url.clone(),
                    status: resp.status,
                });
                break;
            }
        }
    }

    if supported.is_empty() && auth_failures > 0 {
        return Err(::djg_l10n::t!("密钥鉴权失败（HTTP 401），请检查 API Key 后再检测协议").to_string());
    }
    Ok(ProtocolDetection { supported })
}

fn probe_body(kind: ProbeKind) -> Value {
    match kind {
        ProbeKind::Anthropic | ProbeKind::OpenAi => json!({ "model": 123 }),
        ProbeKind::Gemini => json!({}),
    }
}

fn control_body(kind: ProbeKind) -> Value {
    probe_body(kind)
}

fn build_candidates(base_url: &str) -> Result<Vec<Candidate>, String> {
    let mut u =
        reqwest::Url::parse(base_url.trim()).map_err(|_| ::djg_l10n::t!("服务地址不是有效的 URL").to_string())?;
    if u.scheme() != "http" && u.scheme() != "https" {
        return Err(::djg_l10n::t!("服务地址不是有效的 HTTP 地址").to_string());
    }
    u.set_query(None);
    u.set_fragment(None);
    let origin = u.origin().ascii_serialization();
    let path = u.path().trim_end_matches('/');
    let base = if path.is_empty() { origin.clone() } else { format!("{origin}{path}") };

    let push_unique = |list: &mut Vec<String>, s: String| {
        if !list.contains(&s) {
            list.push(s);
        }
    };

    let mut anthropic_bases = vec![base.clone()];
    if origin != base {
        push_unique(&mut anthropic_bases, origin.clone());
    }

    let mut openai_bases: Vec<String> = Vec::new();
    if base.ends_with("/v1") {
        push_unique(&mut openai_bases, base.clone());
        push_unique(&mut openai_bases, format!("{origin}/v1"));
    } else {
        push_unique(&mut openai_bases, format!("{base}/v1"));
        push_unique(&mut openai_bases, base.clone());
    }

    let mut gemini_bases: Vec<String> = Vec::new();
    if base.ends_with("/v1beta") || base.ends_with("/v1") {
        push_unique(&mut gemini_bases, base.clone());
        push_unique(&mut gemini_bases, format!("{origin}/v1beta"));
    } else {
        push_unique(&mut gemini_bases, format!("{origin}/v1beta"));
        push_unique(&mut gemini_bases, format!("{base}/v1beta"));
    }

    let mut out: Vec<Candidate> = Vec::new();
    let mut push_c = |protocol: &'static str, base_url: String, url: String, control_root: String, kind: ProbeKind| {
        let control_url = format!("{control_root}/{NO_SUCH_PATH}");
        if !out.iter().any(|c: &Candidate| c.protocol == protocol && c.url == url) {
            out.push(Candidate { protocol, base_url, url, control_url, kind });
        }
    };

    for ab in &anthropic_bases {
        let (v1_root, probe_url) = if ab.ends_with("/v1") {
            (ab.clone(), format!("{ab}/messages"))
        } else {
            (format!("{ab}/v1"), format!("{ab}/v1/messages"))
        };
        push_c(PROTOCOL_ANTHROPIC, ab.clone(), probe_url, v1_root, ProbeKind::Anthropic);
    }
    for ob in &openai_bases {
        push_c(PROTOCOL_OPENAI_CHAT, ob.clone(), format!("{ob}/chat/completions"), ob.clone(), ProbeKind::OpenAi);
        push_c(PROTOCOL_OPENAI_RESPONSES, ob.clone(), format!("{ob}/responses"), ob.clone(), ProbeKind::OpenAi);
    }
    for gb in &gemini_bases {
        push_c(
            PROTOCOL_GEMINI,
            gb.clone(),
            format!("{gb}/models/{PROBE_MODEL}:generateContent"),
            gb.clone(),
            ProbeKind::Gemini,
        );
    }
    drop(push_c);
    Ok(out)
}

/// 单 URL 拉取，传输层偶发断连（连接复用竞争、对端重置）时最多重试 1 次；HTTP 状态错误不在这里重试。
async fn fetch_one(
    http: &Http,
    client: &reqwest::Client,
    provider: &ProviderConfig,
    item: &FetchItem,
) -> Result<ProbeResp, String> {
    match fetch_once(http, client, provider, item).await {
        Ok(r) => Ok(r),
        Err(_) => {
            tokio::time::sleep(Duration::from_millis(120)).await;
            fetch_once(http, client, provider, item).await
        }
    }
}

async fn fetch_once(
    http: &Http,
    client: &reqwest::Client,
    provider: &ProviderConfig,
    item: &FetchItem,
) -> Result<ProbeResp, String> {
    let mut rb = client.post(&item.url).json(&item.body).timeout(PROBE_TIMEOUT);
    let custom_header = |name: &str| provider.headers.keys().any(|k| k.eq_ignore_ascii_case(name));
    match item.kind {
        ProbeKind::Anthropic => {
            rb = rb.header("anthropic-version", "2023-06-01");
            if let Some(key) = &provider.api_key {
                if !custom_header("x-api-key") {
                    rb = rb.header("x-api-key", key.as_str());
                }
                if host_of(&item.url) != "api.anthropic.com" && !custom_header("authorization") {
                    rb = rb.bearer_auth(key);
                }
            }
        }
        ProbeKind::OpenAi => {
            if let Some(key) = provider.api_key.as_deref().filter(|k| !k.trim().is_empty())
                && !custom_header("authorization")
            {
                rb = rb.bearer_auth(key);
            }
        }
        ProbeKind::Gemini => {
            if let Some(key) = provider.api_key.as_deref().filter(|k| !k.trim().is_empty())
                && !custom_header("x-goog-api-key")
            {
                rb = rb.header("x-goog-api-key", key);
            }
        }
    }
    let rb = with_headers(rb, provider);
    let label = format!("{} {}", provider.name, item.label_path);
    let (resp, pending) = http.send_monitored(rb, provider, label).await.map_err(|e| e.to_string())?;
    let status = resp.status().as_u16();
    let bytes = match resp.bytes().await {
        Ok(b) => b,
        Err(e) => {
            let err = crate::llm_http::map_send_error(e, provider);
            if let Some(p) = pending {
                p.finish_error(err.to_string());
            }
            return Err(err.to_string());
        }
    };
    if let Some(p) = pending {
        if (200..300).contains(&status) {
            p.finish_with_body(&bytes);
        } else {
            p.finish_error_with_body(format!("HTTP {status}"), &bytes);
        }
    }
    let full_text = String::from_utf8_lossy(&bytes);
    let text: String = full_text.chars().take(16000).collect();
    let json = serde_json::from_slice::<Value>(&bytes).ok().filter(|v| v.is_object());
    Ok(ProbeResp { status, json, text })
}

fn error_text(v: &Value) -> Option<&str> {
    v.get("error")
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .or_else(|| v.get("message").and_then(Value::as_str))
        .or_else(|| v.get("msg").and_then(Value::as_str))
}

fn is_route_missing(text: &str) -> bool {
    let l = text.to_lowercase();
    // l10n:ignore 匹配服务端返回的错误文案关键词，非界面文案
    l.contains("invalid url (post")
        || l.contains("invalid url (get")
        || l.contains("404 page not found")
        || l.contains("route not found")
        || l.contains("no such route")
        || text.contains("接口不存在")
}

fn is_model_level_404(text: &str) -> bool {
    let l = text.to_lowercase();
    // l10n:ignore 匹配服务端返回的模型级错误关键词，非界面文案
    l.contains("model_not_found")
        || l.contains("not configured for any group")
        || l.contains("不能使用模型")
        || l.contains("模型暂不可用")
        || l.contains("模型不存在")
        || l.contains("模型不可用")
        || l.contains("无可用渠道")
        || l.contains("无可用通道")
        || l.contains("当前模型")
        || (l.contains("model")
            && (l.contains("not found")
                || l.contains("unavailable")
                || l.contains("does not exist")
                || l.contains("not configured")))
        || (l.contains("not_found") && l.contains("model"))
}

fn is_group_forbidden(text: &str) -> bool {
    let l = text.to_lowercase();
    // l10n:ignore 匹配分组未开放协议的错误文案，非界面文案
    (text.contains("未开放") && (text.contains("接口") || text.contains("协议")))
        || (l.contains("not enabled") && l.contains("group"))
        || (l.contains("not allowed") && l.contains("gemini") && l.contains("group"))
}

fn is_auth_error(status: u16, text: &str) -> bool {
    let l = text.to_lowercase();
    status == 401
        || l.contains("invalid api key")
        || l.contains("invalid x-api-key")
        || l.contains("invalid token")
        || l.contains("api key not valid")
        || l.contains("api key is invalid")
}

fn error_signature(resp: &ProbeResp) -> Option<(u16, String, String, String)> {
    let v = resp.json.as_ref()?;
    let err = v.get("error").unwrap_or(v);
    let etype = err.get("type").and_then(Value::as_str).unwrap_or("").to_string();
    let ecode = match err.get("code") {
        Some(Value::String(s)) => s.clone(),
        Some(n) => n.to_string(),
        None => String::new(),
    };
    let msg = error_text(v).unwrap_or("").split("(request id").next().unwrap_or("").chars().take(80).collect();
    Some((resp.status, etype, ecode, msg))
}

/// 纯判定：当前响应是否说明「该协议路由存在且能处理这个协议族的请求」。
fn classify_probe(resp: &ProbeResp, control: Option<&ProbeResp>) -> bool {
    if resp.status == 404 {
        if is_route_missing(&resp.text) || is_group_forbidden(&resp.text) || !is_model_level_404(&resp.text) {
            return false;
        }
        return true;
    }
    if is_route_missing(&resp.text) || is_group_forbidden(&resp.text) || is_auth_error(resp.status, &resp.text) {
        return false;
    }
    // 非 404 的 JSON 参数/协议错误（400/422）或 2xx/403 JSON 才算命中协议端点；纯文本 403 拦截页（如 WAF）不算。
    if resp.json.is_none() {
        return false;
    }
    let expected = matches!(resp.status, 200..=299 | 400 | 403 | 422);
    if !expected {
        return false;
    }
    if let (Some(sig), Some(csig)) = (error_signature(resp), control.and_then(error_signature))
        && sig == csig
    {
        // 与乱写路径返回完全相同的参数校验错误：说明是路由前的全局解析器拦下的，不能证明路由存在。
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: u16, body: &str) -> ProbeResp {
        ProbeResp {
            status,
            json: serde_json::from_str::<Value>(body).ok().filter(|v| v.is_object()),
            text: body.to_string(),
        }
    }

    #[test]
    fn priority_prefers_anthropic_then_current_then_fallback_order() {
        let s = vec!["openai-chat".into(), "anthropic".into(), "openai-responses".into()];
        assert_eq!(choose_protocol(&s, "openai-responses").as_deref(), Some("anthropic"));
        assert_eq!(choose_protocol(&["openai-chat".into()], "openai-chat").as_deref(), Some("openai-chat"));
        assert_eq!(
            choose_protocol(&["openai-chat".into(), "openai-responses".into()], "openai-responses").as_deref(),
            Some("openai-responses")
        );
        assert_eq!(
            choose_protocol(&["openai-chat".into(), "openai-responses".into()], "gemini").as_deref(),
            Some("openai-chat")
        );
        assert_eq!(choose_protocol(&[], "anthropic"), None);
    }

    #[test]
    fn classifier_distinguishes_route_missing_model_errors_and_control_echo() {
        let route_404 = resp(404, r#"{"error":{"message":"Invalid URL (POST /v1/messages)"}}"#);
        assert!(!classify_probe(&route_404, None));

        let plain_404 = resp(404, "404 page not found");
        assert!(!classify_probe(&plain_404, None));

        let model_404 = resp(404, r#"{"error":{"code":"model_not_found","message":"Model x not configured"}}"#);
        assert!(classify_probe(&model_404, Some(&route_404)));

        let neko_model_404 = resp(404, r#"{"error":{"message":"当前模型暂不可用","type":"not_found_error"}}"#);
        assert!(classify_probe(&neko_model_404, Some(&route_404)));

        let anthropic_404 = resp(404, r#"{"type":"error","error":{"type":"not_found_error","message":"Not found"}}"#);
        assert!(!classify_probe(&anthropic_404, None));

        let schema_400 = resp(400, r#"{"error":{"message":"field model must be a string"}}"#);
        assert!(classify_probe(&schema_400, Some(&route_404)));
        // 乱写路径也回一模一样的 400 → 全局解析器拦截，不算命中路由
        assert!(!classify_probe(&schema_400, Some(&schema_400)));

        let group_forbidden =
            resp(403, r#"{"error":{"code":403,"message":"该分组未开放 Gemini 接口","status":"PERMISSION_DENIED"}}"#);
        assert!(!classify_probe(&group_forbidden, Some(&route_404)));

        let model_forbidden =
            resp(403, r#"{"error":{"message":"当前密钥不能使用模型 x","type":"permission_error"},"type":"error"}"#);
        assert!(classify_probe(&model_forbidden, Some(&route_404)));

        let waf = ProbeResp { status: 403, json: None, text: "error code: 1010".into() };
        assert!(!classify_probe(&waf, Some(&route_404)));
        assert!(!classify_probe(&waf_with_auth_text(), None));
    }

    fn waf_with_auth_text() -> ProbeResp {
        resp(401, r#"{"error":{"message":"invalid api key"}}"#)
    }
}
