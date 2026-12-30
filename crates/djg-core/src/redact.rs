//! 隐私脱敏与流式还原（借鉴 magpie `internal/redact`）。
//!
//! 请求发给云端模型服务前，在本地把密钥、私钥、token、可选的个人信息替换成确定性的占位符
//! `{{KIND_xxxxxxxx}}`；收到回复与工具调用参数时，再把占位符换回原值。
//!
//! 边界：
//! - 密钥与映射表只在内存中保存，永不落盘；
//! - 同一个进程内相同的值映射到相同占位符，避免破坏提示词缓存与思考签名；
//! - 命中记录（[`RedactHit`]）只保存类型、长度和脱敏前缀，绝不记录原值；
//! - 默认关闭，由用户在设置里主动开启。

use std::collections::{HashMap, VecDeque};
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::llm::StreamChunk;
use crate::message::{Message, Part};

/// 内存中最多保留多少条原值映射（超过时淘汰最老的一半）。
const MAX_VAULT_ENTRIES: usize = 8192;
/// 审计日志最多保留多少条命中记录。
const MAX_AUDIT_HITS: usize = 200;
/// 自定义规则最多条数。
pub const MAX_CUSTOM_RULES: usize = 32;

static CUSTOM_RE: LazyLock<Mutex<HashMap<String, Option<Regex>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn cached_custom_regex(pattern: &str) -> Option<Regex> {
    {
        if let Some(hit) = CUSTOM_RE.lock().get(pattern) {
            return hit.clone();
        }
    }
    let compiled = Regex::new(pattern).ok();
    let mut cache = CUSTOM_RE.lock();
    if cache.len() >= 256 {
        cache.clear();
    }
    cache.insert(pattern.to_string(), compiled.clone());
    compiled
}

/// 命中敏感信息后的处理动作。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedactAction {
    /// 替换成占位符后再发送，回复里再换回原值（默认）。
    #[default]
    Mask,
    /// 不替换，仅记录一次提醒。
    Warn,
    /// 直接拦截该请求，不向模型发送。
    Block,
}

impl RedactAction {
    pub const ALL: [RedactAction; 3] = [Self::Mask, Self::Warn, Self::Block];

    pub fn label(self) -> &'static str {
        match self {
            Self::Mask => ::djg_l10n::t!("脱敏"),
            Self::Warn => ::djg_l10n::t!("仅提醒"),
            Self::Block => ::djg_l10n::t!("拦截"),
        }
    }
}

/// 用户自定义的脱敏规则。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomRedactRule {
    /// 占位符前缀类型名（大写字母、数字、下划线），例如 `CORP_TOKEN`。
    pub kind: String,
    /// 可选的快速子串预检：不包含该前缀时跳过正则匹配。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub prefix: String,
    /// 匹配敏感值的正则表达式。
    pub regex: String,
}

impl Default for CustomRedactRule {
    fn default() -> Self {
        Self { kind: "CUSTOM".to_string(), prefix: String::new(), regex: String::new() }
    }
}

/// 隐私脱敏配置（`config/agent.toml` 的 `[privacy]`，默认关闭；旧版在 `config.toml`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RedactConfig {
    /// 总开关，默认关。
    pub enabled: bool,
    /// 检测 API Key、私钥、OAuth Token、JWT 等密钥。
    pub secrets: bool,
    /// 检测邮箱、手机号等个人信息（默认关，按需开启）。
    pub pii: bool,
    /// 默认处理动作。
    pub default_action: RedactAction,
    /// 按类型覆盖动作（键如 `API_KEY`、`PRIVATE_KEY`、`EMAIL`）。
    #[serde(skip_serializing_if = "IndexMap::is_empty")]
    pub actions: IndexMap<String, RedactAction>,
    /// 从不脱敏的白名单值（大小写不敏感完整匹配）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowlist: Vec<String>,
    /// 是否对本机服务（localhost / 127.0.0.1）跳过脱敏。
    pub skip_local: bool,
    /// 用户自定义规则。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub custom_rules: Vec<CustomRedactRule>,
}

impl Default for RedactConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            secrets: true,
            pii: false,
            default_action: RedactAction::Mask,
            actions: IndexMap::new(),
            allowlist: Vec::new(),
            skip_local: true,
            custom_rules: Vec::new(),
        }
    }
}

impl RedactConfig {
    pub fn action_for(&self, kind: &str) -> RedactAction {
        self.actions.get(kind).copied().unwrap_or(self.default_action)
    }

    pub fn is_allowed(&self, value: &str) -> bool {
        self.allowlist.iter().any(|entry| entry.eq_ignore_ascii_case(value))
    }

    /// 校验自定义规则是否合法。
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.custom_rules.len() > MAX_CUSTOM_RULES {
            errors.push(::djg_l10n::t!("自定义脱敏规则最多 {max} 条。"; max: MAX_CUSTOM_RULES));
        }
        for (i, rule) in self.custom_rules.iter().enumerate() {
            let kind = rule.kind.trim();
            if kind.is_empty() || !kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                errors.push(::djg_l10n::t!(
                    "第 {n} 条规则的类型名只能包含字母、数字和下划线。";
                    n: i + 1
                ));
            }
            match Regex::new(&rule.regex) {
                Ok(re) if re.is_match("") => {
                    errors.push(::djg_l10n::t!("第 {n} 条规则的正则不能匹配空字符串。"; n: i + 1));
                }
                Ok(_) => {}
                Err(e) => {
                    errors.push(::djg_l10n::t!("第 {n} 条规则的正则无效：{e}"; n: i + 1, e: e));
                }
            }
        }
        errors
    }
}

/// 一条脱敏命中记录（不包含原值）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactHit {
    pub kind: String,
    /// 规则来源：`builtin` 或 `custom`。
    pub by: String,
    pub placeholder: String,
    pub action: RedactAction,
    /// 安全提示：例如 `sk-...` 或首字符。
    pub hint: String,
    pub len: usize,
    pub at: DateTime<Utc>,
}

/// 单次脱敏操作的结果。
#[derive(Clone, Debug, Default)]
pub struct RedactOutcome {
    pub text: String,
    pub hits: Vec<RedactHit>,
    pub blocked: bool,
}

struct BuiltinRule {
    kind: &'static str,
    pii: bool,
    markers: &'static [&'static str],
    regex: Regex,
}

static BUILTIN_RULES: LazyLock<Vec<BuiltinRule>> = LazyLock::new(|| {
    vec![
        BuiltinRule {
            kind: "PRIVATE_KEY",
            pii: false,
            markers: &["PRIVATE KEY"],
            regex: Regex::new(
                r"-----BEGIN (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----[\s\S]+?-----END (?:[A-Z0-9]+ )*PRIVATE KEY(?: BLOCK)?-----",
            )
            .expect("valid private key regex"),
        },
        BuiltinRule {
            kind: "API_KEY",
            pii: false,
            markers: &["sk-"],
            regex: Regex::new(r"sk-(?:ant-|proj-|or-|svcacct-|admin-)?[A-Za-z0-9_-]{20,}").expect("valid sk- regex"),
        },
        BuiltinRule {
            kind: "API_KEY",
            pii: false,
            markers: &["_sk_"],
            regex: Regex::new(r"\b[a-z]{2,4}_sk_[A-Za-z0-9_-]{20,}").expect("valid _sk_ regex"),
        },
        BuiltinRule {
            kind: "API_KEY",
            pii: false,
            markers: &["ark-"],
            regex: Regex::new(r"\bark-[A-Za-z0-9][A-Za-z0-9_-]{15,}").expect("valid ark- regex"),
        },
        BuiltinRule {
            kind: "GITHUB_TOKEN",
            pii: false,
            markers: &["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_"],
            regex: Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{40,})")
                .expect("valid github regex"),
        },
        BuiltinRule {
            kind: "GITLAB_TOKEN",
            pii: false,
            markers: &["glpat-"],
            regex: Regex::new(r"\bglpat-[A-Za-z0-9_-]{20,}").expect("valid gitlab regex"),
        },
        BuiltinRule {
            kind: "GOOGLE_KEY",
            pii: false,
            markers: &["AIza"],
            regex: Regex::new(r"\bAIza[0-9A-Za-z_-]{35}").expect("valid google key regex"),
        },
        BuiltinRule {
            kind: "AWS_KEY",
            pii: false,
            markers: &["AKIA", "ASIA"],
            regex: Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").expect("valid aws key regex"),
        },
        BuiltinRule {
            kind: "SLACK_TOKEN",
            pii: false,
            markers: &["xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-"],
            regex: Regex::new(r"\bxox[baprs]-[A-Za-z0-9-]{20,}").expect("valid slack regex"),
        },
        BuiltinRule {
            kind: "OAUTH_TOKEN",
            pii: false,
            markers: &["ya29."],
            regex: Regex::new(r"\bya29\.[A-Za-z0-9_.-]{19,}[A-Za-z0-9_-]").expect("valid oauth regex"),
        },
        BuiltinRule {
            kind: "JWT",
            pii: false,
            markers: &["eyJ"],
            regex: Regex::new(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}")
                .expect("valid jwt regex"),
        },
        BuiltinRule {
            kind: "HF_TOKEN",
            pii: false,
            markers: &["hf_"],
            regex: Regex::new(r"\bhf_[A-Za-z0-9]{25,}").expect("valid huggingface regex"),
        },
        BuiltinRule {
            kind: "CONN_SECRET",
            pii: false,
            markers: &["://"],
            regex: Regex::new(r"\b(?:postgres(?:ql)?|mysql|mariadb|mongodb(?:\+srv)?|redis|rediss|amqp)://[^/\s:@]+:[^/\s@]+@")
                .expect("valid conn string regex"),
        },
        BuiltinRule {
            kind: "BEARER_TOKEN",
            pii: false,
            markers: &["Bearer "],
            regex: Regex::new(r"Bearer\s+([A-Za-z0-9._~+/=-]{24,})").expect("valid bearer regex"),
        },
        BuiltinRule {
            kind: "EMAIL",
            pii: true,
            markers: &["@"],
            regex: Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}\b").expect("valid email regex"),
        },
        BuiltinRule {
            kind: "CN_PHONE",
            pii: true,
            markers: &["1"],
            regex: Regex::new(r"\b1[3-9]\d{9}\b").expect("valid cn phone regex"),
        },
    ]
});

/// 示例域名下的邮箱不脱敏，避免误伤文档与测试代码。
fn is_example_email(value: &str) -> bool {
    let lower = value.to_lowercase();
    let Some((_, domain)) = lower.rsplit_once('@') else { return false };
    domain == "example.com"
        || domain == "example.org"
        || domain == "example.net"
        || domain.ends_with(".example.com")
        || domain.ends_with(".test")
        || domain.ends_with(".invalid")
        || domain.ends_with(".localhost")
}

/// 生成仅含安全前缀的长度提示，绝不包含完整原值。
fn safe_hint(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= 4 {
        return "*".repeat(chars.len());
    }
    if let Some(pos) = value.find(['-', '_']).filter(|&p| (2..=8).contains(&p)) {
        return format!("{}...", &value[..=pos]);
    }
    format!("{}...", chars.iter().take(2).collect::<String>())
}

/// 使用 RFC 2104 HMAC-SHA256 对 `(kind, value)` 计算 8 位小写 base32 标签。
fn hmac_sha256_tag(key: &[u8; 32], kind: &str, value: &str) -> String {
    const IPAD: u8 = 0x36;
    const OPAD: u8 = 0x5c;
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";

    let mut inner_pad = [IPAD; 64];
    let mut outer_pad = [OPAD; 64];
    for i in 0..32 {
        inner_pad[i] ^= key[i];
        outer_pad[i] ^= key[i];
    }

    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(kind.as_bytes());
    inner.update([0u8]);
    inner.update(value.as_bytes());
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_hash);
    let mac = outer.finalize();

    // 取前 5 字节（40 bit）编码成 8 个小写 base32 字符。
    let mut bits: u64 = 0;
    for &b in &mac[..5] {
        bits = (bits << 8) | u64::from(b);
    }
    let mut out = String::with_capacity(8);
    for shift in (0..8).rev() {
        let idx = ((bits >> (shift * 5)) & 0x1f) as usize;
        out.push(ALPHABET[idx] as char);
    }
    out
}

#[derive(Default)]
struct Vault {
    /// 占位符 → 原值
    to_raw: HashMap<String, String>,
    /// 插入顺序（用于满额淘汰）
    order: VecDeque<String>,
    /// 最近的命中审计记录（不含原值）
    hits: VecDeque<RedactHit>,
}

impl Vault {
    fn insert(&mut self, placeholder: String, raw: String) {
        if self.to_raw.contains_key(&placeholder) {
            return;
        }
        if self.order.len() >= MAX_VAULT_ENTRIES {
            let drop_count = MAX_VAULT_ENTRIES / 2;
            for _ in 0..drop_count {
                if let Some(old) = self.order.pop_front() {
                    self.to_raw.remove(&old);
                }
            }
        }
        self.order.push_back(placeholder.clone());
        self.to_raw.insert(placeholder, raw);
    }

    fn record_hit(&mut self, hit: RedactHit) {
        if self.hits.len() >= MAX_AUDIT_HITS {
            self.hits.pop_front();
        }
        self.hits.push_back(hit);
    }
}

/// 进程级内存脱敏器。
pub struct Redactor {
    key: [u8; 32],
    vault: Mutex<Vault>,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

impl Redactor {
    pub fn new() -> Self {
        // 用两个 UUID v4 拼出 32 字节临时密钥，仅在进程内生存。
        let mut key = [0u8; 32];
        key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
        Self { key, vault: Mutex::new(Vault::default()) }
    }

    /// 获取最近的命中记录（最新在前）。
    pub fn recent_hits(&self) -> Vec<RedactHit> {
        self.vault.lock().hits.iter().rev().cloned().collect()
    }

    /// 清空命中记录（不清除仍在对话中使用的占位符映射）。
    pub fn clear_hits(&self) {
        self.vault.lock().hits.clear();
    }

    /// 生成确定性占位符并登记原值映射。
    fn placeholder(&self, kind: &str, raw: &str) -> String {
        let tag = hmac_sha256_tag(&self.key, kind, raw);
        let ph = format!("{{{{{kind}_{tag}}}}}");
        self.vault.lock().insert(ph.clone(), raw.to_string());
        ph
    }

    /// 对一段文本执行脱敏。
    pub fn redact_text(&self, config: &RedactConfig, input: &str, is_local: bool) -> RedactOutcome {
        if !config.enabled || (config.skip_local && is_local) || input.is_empty() {
            return RedactOutcome { text: input.to_string(), hits: Vec::new(), blocked: false };
        }
        let mut text = input.to_string();
        let mut hits = Vec::new();
        let mut blocked = false;

        for rule in BUILTIN_RULES.iter() {
            if rule.pii && !config.pii {
                continue;
            }
            if !rule.pii && !config.secrets {
                continue;
            }
            if !rule.markers.iter().any(|m| text.contains(m)) {
                continue;
            }
            let action = config.action_for(rule.kind);
            let next = rule.regex.replace_all(&text, |caps: &regex::Captures<'_>| {
                let matched = caps.get(0).map_or("", |m| m.as_str());
                if config.is_allowed(matched) || (rule.kind == "EMAIL" && is_example_email(matched)) {
                    return matched.to_string();
                }
                let ph = self.placeholder(rule.kind, matched);
                let hit = RedactHit {
                    kind: rule.kind.to_string(),
                    by: "builtin".to_string(),
                    placeholder: ph.clone(),
                    action,
                    hint: safe_hint(matched),
                    len: matched.chars().count(),
                    at: Utc::now(),
                };
                hits.push(hit.clone());
                self.vault.lock().record_hit(hit);
                match action {
                    RedactAction::Mask => ph,
                    RedactAction::Warn => matched.to_string(),
                    RedactAction::Block => {
                        blocked = true;
                        ph
                    }
                }
            });
            text = next.into_owned();
        }

        for rule in config.custom_rules.iter().take(MAX_CUSTOM_RULES) {
            let raw_kind = rule.kind.trim();
            if raw_kind.is_empty() || rule.regex.is_empty() {
                continue;
            }
            // 未先过 validate 时把非法 kind 字符替换为 _：既保证占位符可还原、不破坏 JSON，又不漏掉密钥脱敏
            let kind: String =
                raw_kind.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' { c } else { '_' }).collect();
            let kind = kind.as_str();
            if !rule.prefix.is_empty() && !text.contains(&rule.prefix) {
                continue;
            }
            let Some(re) = cached_custom_regex(&rule.regex) else { continue };
            if re.is_match("") {
                continue;
            }
            let action = config.action_for(kind);
            let next = re.replace_all(&text, |caps: &regex::Captures<'_>| {
                let matched = caps.get(0).map_or("", |m| m.as_str());
                if config.is_allowed(matched) {
                    return matched.to_string();
                }
                let ph = self.placeholder(kind, matched);
                let hit = RedactHit {
                    kind: kind.to_string(),
                    by: "custom".to_string(),
                    placeholder: ph.clone(),
                    action,
                    hint: safe_hint(matched),
                    len: matched.chars().count(),
                    at: Utc::now(),
                };
                hits.push(hit.clone());
                self.vault.lock().record_hit(hit);
                match action {
                    RedactAction::Mask => ph,
                    RedactAction::Warn => matched.to_string(),
                    RedactAction::Block => {
                        blocked = true;
                        ph
                    }
                }
            });
            text = next.into_owned();
        }

        RedactOutcome { text, hits, blocked }
    }

    /// 对消息列表中的所有文本与工具调用参数执行脱敏，返回是否触发了拦截。
    pub fn redact_messages(&self, config: &RedactConfig, messages: &mut [Message], is_local: bool) -> bool {
        if !config.enabled || (config.skip_local && is_local) {
            return false;
        }
        let mut blocked = false;
        for msg in messages.iter_mut() {
            for part in msg.parts.iter_mut() {
                if let Part::Text { text } = part {
                    let out = self.redact_text(config, text, is_local);
                    if !out.hits.is_empty() {
                        *text = out.text;
                    }
                    blocked |= out.blocked;
                }
            }
            if let Some(reasoning) = msg.reasoning.as_mut() {
                let out = self.redact_text(config, reasoning, is_local);
                if !out.hits.is_empty() {
                    *reasoning = out.text;
                }
                blocked |= out.blocked;
            }
            for call in msg.tool_calls.iter_mut() {
                if let Some(raw) = call.arguments.as_str() {
                    let out = self.redact_text(config, raw, is_local);
                    if !out.hits.is_empty() {
                        call.arguments = serde_json::Value::String(out.text);
                    }
                    blocked |= out.blocked;
                } else if let Ok(s) = serde_json::to_string(&call.arguments) {
                    let out = self.redact_text(config, &s, is_local);
                    if !out.hits.is_empty()
                        && let Ok(v) = serde_json::from_str(&out.text)
                    {
                        call.arguments = v;
                    }
                    blocked |= out.blocked;
                }
            }
        }
        blocked
    }

    /// 把文本中的占位符换回原值。
    pub fn unredact_text(&self, input: &str) -> String {
        if !input.contains("{{") {
            return input.to_string();
        }
        let vault = self.vault.lock();
        if vault.to_raw.is_empty() {
            return input.to_string();
        }
        static PH_RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"\{\{[A-Za-z0-9_]+_[a-z2-7]{8}\}\}").expect("valid placeholder regex"));
        PH_RE
            .replace_all(input, |caps: &regex::Captures<'_>| {
                let ph = caps.get(0).map_or("", |m| m.as_str());
                vault.to_raw.get(ph).cloned().unwrap_or_else(|| ph.to_string())
            })
            .into_owned()
    }

    /// 创建一个流式还原器，分别缓冲文本、推理和每个工具调用参数流。
    pub fn streaming_unredactor(&self) -> StreamingUnredactor<'_> {
        StreamingUnredactor {
            redactor: self,
            text_buf: String::new(),
            reasoning_buf: String::new(),
            tool_bufs: HashMap::new(),
        }
    }

    /// 创建一个持有 `Arc<Redactor>` 的流式还原器，方便跨 async 流任务使用。
    pub fn owned_streaming_unredactor(self: &std::sync::Arc<Self>) -> OwnedStreamingUnredactor {
        OwnedStreamingUnredactor {
            redactor: self.clone(),
            text_buf: String::new(),
            reasoning_buf: String::new(),
            tool_bufs: HashMap::new(),
        }
    }
}

/// 持有 `Arc<Redactor>` 的流式还原器（可在 `'static` 流中使用）。
pub struct OwnedStreamingUnredactor {
    redactor: std::sync::Arc<Redactor>,
    text_buf: String,
    reasoning_buf: String,
    tool_bufs: HashMap<usize, String>,
}

impl OwnedStreamingUnredactor {
    pub fn push(&mut self, chunk: StreamChunk) -> Vec<StreamChunk> {
        match chunk {
            StreamChunk::Text(t) => {
                let out = StreamingUnredactor::feed_buf(&self.redactor, &mut self.text_buf, &t);
                if out.is_empty() { Vec::new() } else { vec![StreamChunk::Text(out)] }
            }
            StreamChunk::Reasoning(r) => {
                let out = StreamingUnredactor::feed_buf(&self.redactor, &mut self.reasoning_buf, &r);
                if out.is_empty() { Vec::new() } else { vec![StreamChunk::Reasoning(out)] }
            }
            StreamChunk::ToolCallDelta { index, id, name, arguments } => {
                let buf = self.tool_bufs.entry(index).or_default();
                let out = StreamingUnredactor::feed_buf(&self.redactor, buf, &arguments);
                if id.is_none() && name.is_none() && out.is_empty() {
                    Vec::new()
                } else {
                    vec![StreamChunk::ToolCallDelta { index, id, name, arguments: out }]
                }
            }
            StreamChunk::Finish(reason) => {
                let mut out = self.flush();
                out.push(StreamChunk::Finish(reason));
                out
            }
            other => vec![other],
        }
    }

    pub fn flush(&mut self) -> Vec<StreamChunk> {
        let mut out = Vec::new();
        if !self.text_buf.is_empty() {
            let s = std::mem::take(&mut self.text_buf);
            out.push(StreamChunk::Text(self.redactor.unredact_text(&s)));
        }
        if !self.reasoning_buf.is_empty() {
            let s = std::mem::take(&mut self.reasoning_buf);
            out.push(StreamChunk::Reasoning(self.redactor.unredact_text(&s)));
        }
        let mut indices: Vec<usize> = self.tool_bufs.keys().copied().collect();
        indices.sort_unstable();
        for idx in indices {
            if let Some(s) = self.tool_bufs.remove(&idx)
                && !s.is_empty()
            {
                out.push(StreamChunk::ToolCallDelta {
                    index: idx,
                    id: None,
                    name: None,
                    arguments: self.redactor.unredact_text(&s),
                });
            }
        }
        out
    }
}

/// 检查字符串末尾是否有可能是尚未接收完的 `{{KIND_xxxxxxxx}}` 占位符前缀；
/// 返回应该保留到下一个 chunk 的字节长度。
fn holdback_len(s: &str) -> usize {
    let max_lookback = 128.min(s.len());
    let start_floor = s.len() - max_lookback;
    // 从末尾向前找 `{{`，同时保证切点落在 UTF-8 字符边界上
    let bytes = s.as_bytes();
    let mut i = s.len();
    while i > start_floor {
        if i >= 2 && bytes[i - 2] == b'{' && bytes[i - 1] == b'{' {
            let candidate = &s[i - 2..];
            // 允许末尾已收到第一个右花括号（两个 `}` 被切到不同 chunk 的情形）
            let inner = &candidate[2..];
            let body = inner.strip_suffix('}').unwrap_or(inner);
            if !candidate.contains("}}") && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return candidate.len();
            }
            return 0;
        }
        i -= 1;
    }
    if s.ends_with('{') { 1 } else { 0 }
}

/// 流式占位符还原器：为文本、思考和各个并行工具调用各自维护尾部缓冲区。
pub struct StreamingUnredactor<'a> {
    redactor: &'a Redactor,
    text_buf: String,
    reasoning_buf: String,
    tool_bufs: HashMap<usize, String>,
}

impl<'a> StreamingUnredactor<'a> {
    fn feed_buf(redactor: &Redactor, buf: &mut String, incoming: &str) -> String {
        buf.push_str(incoming);
        let hold = holdback_len(buf);
        let split = buf.len() - hold;
        if split == 0 {
            return String::new();
        }
        let emit = buf.drain(..split).collect::<String>();
        redactor.unredact_text(&emit)
    }

    pub fn push(&mut self, chunk: StreamChunk) -> Vec<StreamChunk> {
        match chunk {
            StreamChunk::Text(t) => {
                let out = Self::feed_buf(self.redactor, &mut self.text_buf, &t);
                if out.is_empty() { Vec::new() } else { vec![StreamChunk::Text(out)] }
            }
            StreamChunk::Reasoning(r) => {
                let out = Self::feed_buf(self.redactor, &mut self.reasoning_buf, &r);
                if out.is_empty() { Vec::new() } else { vec![StreamChunk::Reasoning(out)] }
            }
            StreamChunk::ToolCallDelta { index, id, name, arguments } => {
                let buf = self.tool_bufs.entry(index).or_default();
                let out = Self::feed_buf(self.redactor, buf, &arguments);
                if id.is_none() && name.is_none() && out.is_empty() {
                    Vec::new()
                } else {
                    vec![StreamChunk::ToolCallDelta { index, id, name, arguments: out }]
                }
            }
            StreamChunk::Finish(reason) => {
                let mut out = self.flush();
                out.push(StreamChunk::Finish(reason));
                out
            }
            other => vec![other],
        }
    }

    pub fn flush(&mut self) -> Vec<StreamChunk> {
        let mut out = Vec::new();
        if !self.text_buf.is_empty() {
            let s = std::mem::take(&mut self.text_buf);
            out.push(StreamChunk::Text(self.redactor.unredact_text(&s)));
        }
        if !self.reasoning_buf.is_empty() {
            let s = std::mem::take(&mut self.reasoning_buf);
            out.push(StreamChunk::Reasoning(self.redactor.unredact_text(&s)));
        }
        let mut indices: Vec<usize> = self.tool_bufs.keys().copied().collect();
        indices.sort_unstable();
        for idx in indices {
            if let Some(s) = self.tool_bufs.remove(&idx)
                && !s.is_empty()
            {
                out.push(StreamChunk::ToolCallDelta {
                    index: idx,
                    id: None,
                    name: None,
                    arguments: self.redactor.unredact_text(&s),
                });
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 脱敏和还原是确定性的且不泄漏原值到命中记录() {
        let r = Redactor::new();
        let cfg = RedactConfig { enabled: true, skip_local: false, ..Default::default() };
        let secret = concat!("sk-proj-", "1234567890abcdefghijklmnop");
        let first = r.redact_text(&cfg, &format!("key={secret}"), false);
        let second = r.redact_text(&cfg, &format!("again={secret}"), false);
        assert!(!first.blocked);
        assert!(!first.text.contains(secret));
        assert_eq!(first.hits.len(), 1);
        assert_eq!(first.hits[0].placeholder, second.hits[0].placeholder, "同一值应生成相同占位符");
        assert!(!first.hits[0].hint.contains(secret));
        assert_eq!(r.unredact_text(&first.text), format!("key={secret}"));
    }

    #[test]
    fn 白名单和示例邮箱跳过脱敏() {
        let r = Redactor::new();
        let secret = concat!("sk-proj-", "1234567890abcdefghijklmnop");
        let cfg = RedactConfig {
            enabled: true,
            pii: true,
            skip_local: false,
            allowlist: vec![secret.to_string()],
            ..Default::default()
        };
        let out = r.redact_text(&cfg, &format!("{secret} user@example.com real@acme.io"), false);
        assert!(out.text.contains(secret));
        assert!(out.text.contains("user@example.com"));
        assert!(!out.text.contains("real@acme.io"));
        assert_eq!(r.unredact_text(&out.text), format!("{secret} user@example.com real@acme.io"));
    }

    #[test]
    fn 拦截模式标记_blocked() {
        let r = Redactor::new();
        let mut cfg = RedactConfig { enabled: true, skip_local: false, ..Default::default() };
        cfg.default_action = RedactAction::Block;
        let out = r.redact_text(&cfg, concat!("ghp_", "0123456789abcdefghijklmnopqrstuvwxyz"), false);
        assert!(out.blocked);
        assert!(!out.text.contains(concat!("ghp_", "0123456789")));
    }

    #[test]
    fn 流式还原正确处理被切开的占位符() {
        let r = Redactor::new();
        let cfg = RedactConfig { enabled: true, skip_local: false, ..Default::default() };
        let secret = concat!("sk-ant-", "1234567890abcdefghijklmnop");
        let redacted = r.redact_text(&cfg, &format!("token={secret}"), false).text;
        let ph = redacted.strip_prefix("token=").unwrap();
        let mid = ph.len() / 2;

        let mut u = r.streaming_unredactor();
        let mut combined = String::new();
        for chunk in [
            StreamChunk::Text("token=".into()),
            StreamChunk::Text(ph[..mid].into()),
            StreamChunk::Text(ph[mid..].into()),
            StreamChunk::Finish(crate::FinishReason::Stop),
        ] {
            for emitted in u.push(chunk) {
                if let StreamChunk::Text(t) = emitted {
                    combined.push_str(&t);
                }
            }
        }
        assert_eq!(combined, format!("token={secret}"));
    }

    #[test]
    fn 流式还原正确处理并行工具调用与思考流() {
        let r = Redactor::new();
        let cfg = RedactConfig { enabled: true, skip_local: false, ..Default::default() };
        let s1 = concat!("ghp_", "0123456789abcdefghijklmnopqrstuvwxyz");
        let s2 = concat!("hf_", "ABCDEFGHIJKLMNOPQRSTUVWXYZ012345");
        let ph1 = r.redact_text(&cfg, s1, false).text;
        let ph2 = r.redact_text(&cfg, s2, false).text;
        assert_ne!(ph1, ph2);

        let mut u = r.streaming_unredactor();
        let mut tool0 = String::new();
        let mut tool1 = String::new();
        let mut reasoning = String::new();

        let chunks = vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: Some("c0".into()),
                name: Some("bash".into()),
                arguments: ph1[..6].into(),
            },
            StreamChunk::ToolCallDelta {
                index: 1,
                id: Some("c1".into()),
                name: Some("bash".into()),
                arguments: ph2[..7].into(),
            },
            StreamChunk::Reasoning(ph1[..5].into()),
            StreamChunk::ToolCallDelta { index: 0, id: None, name: None, arguments: ph1[6..].into() },
            StreamChunk::ToolCallDelta { index: 1, id: None, name: None, arguments: ph2[7..].into() },
            StreamChunk::Reasoning(ph1[5..].into()),
            StreamChunk::Finish(crate::FinishReason::Stop),
        ];
        for c in chunks {
            for emitted in u.push(c) {
                match emitted {
                    StreamChunk::ToolCallDelta { index: 0, arguments, .. } => tool0.push_str(&arguments),
                    StreamChunk::ToolCallDelta { index: 1, arguments, .. } => tool1.push_str(&arguments),
                    StreamChunk::Reasoning(t) => reasoning.push_str(&t),
                    _ => {}
                }
            }
        }
        assert_eq!(tool0, s1);
        assert_eq!(tool1, s2);
        assert_eq!(reasoning, s1);
    }

    #[test]
    fn 新增规则识别连接串_hf_token_bearer_与手机号() {
        let r = Redactor::new();
        let cfg = RedactConfig { enabled: true, pii: true, skip_local: false, ..Default::default() };
        let conn = concat!("postgres://", "admin:supersecret", "@db.internal:5432/app");
        let hf = concat!("hf_", "abcdefghijklmnopqrstuvwxyz12345");
        let phone = "13800138000";
        let sample = format!("{conn} {hf} {phone}");
        let out = r.redact_text(&cfg, &sample, false);
        assert!(!out.text.contains("supersecret"));
        assert!(!out.text.contains(hf));
        assert!(!out.text.contains(phone));
        assert_eq!(r.unredact_text(&out.text), sample);
    }

    #[test]
    fn 自定义规则校验拒绝空匹配正则() {
        let cfg = RedactConfig {
            custom_rules: vec![CustomRedactRule { kind: "CORP".into(), prefix: "".into(), regex: "a*".into() }],
            ..Default::default()
        };
        assert!(!cfg.validate().is_empty());
    }
}
