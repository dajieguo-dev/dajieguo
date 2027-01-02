//! 网关持久化脱敏审计日志、定期清理与老数据压缩（保留永久数值统计）。
//!
//! 磁盘布局（已加入命令沙箱 `sensitive_paths`）：
//! - `<数据目录>/gateway/audit.jsonl`：近期脱敏审计明细（0600，绝不包含提示词正文、响应正文或密钥明文）
//! - `<数据目录>/gateway/usage-rollups.json`：按「UTC 日期 × 协议 × 调用方 × 密钥 ID × 模型」聚合的数值统计桶（可选永久留存）
//!
//! 统计口径：
//! `usage_summary` 在 `write_lock` 下同时合并 `usage-rollups.json` 中的已压缩桶与 `audit.jsonl` 中的实时明细；
//! `maintain` 在同一把锁内将待移除的明细折算进桶后，先原子写 `usage-rollups.json` 再原子重写 `audit.jsonl`，确保不重不漏。

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use chrono::{TimeZone, Utc};
use djg_core::Usage;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::atomic::write_atomic;
use crate::auditlog::{AuditEntry, AuditKind, AuditLog};
use crate::config::ConfigStore;
use crate::netlog::now_ms;
use crate::paths::AppPaths;

use super::settings::GatewayAuditSettings;

const MAX_RECENT_CACHE: usize = 100;
const MAX_AUDIT_TEXT_BYTES: usize = 512;
const MAINTENANCE_WRITE_INTERVAL: u64 = 100;
const ROLLUP_VERSION: u32 = 1;

/// 网关审计事件类别。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayAuditEventKind {
    /// 推理请求（含透传、转换、预热与流中断）
    #[default]
    Request,
    /// 模型目录、健康检查、计数等低价值查询
    Catalog,
    /// 鉴权拒绝（401：缺少、无效、停用或过期密钥）
    AuthDenied,
    /// 访问控制拒绝（403：非法 Host、跨站 Origin/Sec-Fetch-Site、模型权限不足、隐私拦截）
    AccessDenied,
    /// 协议或边界错误（400 / 404 / 405 / 408 / 413）
    ProtocolError,
    /// 托管密钥生命周期（创建、启用、停用、吊销）
    KeyLifecycle,
    /// 监听器启停、热切换与绑定失败
    Listener,
}

impl GatewayAuditEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Catalog => "catalog",
            Self::AuthDenied => "auth_denied",
            Self::AccessDenied => "access_denied",
            Self::ProtocolError => "protocol_error",
            Self::KeyLifecycle => "key_lifecycle",
            Self::Listener => "listener",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "request" => Some(Self::Request),
            "catalog" => Some(Self::Catalog),
            "auth_denied" | "auth" => Some(Self::AuthDenied),
            "access_denied" | "access" => Some(Self::AccessDenied),
            "protocol_error" | "protocol" => Some(Self::ProtocolError),
            "key_lifecycle" | "key" => Some(Self::KeyLifecycle),
            "listener" => Some(Self::Listener),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Request => ::djg_l10n::t!("推理请求"),
            Self::Catalog => ::djg_l10n::t!("目录查询"),
            Self::AuthDenied => ::djg_l10n::t!("鉴权拒绝"),
            Self::AccessDenied => ::djg_l10n::t!("访问拒绝"),
            Self::ProtocolError => ::djg_l10n::t!("协议错误"),
            Self::KeyLifecycle => ::djg_l10n::t!("密钥变更"),
            Self::Listener => ::djg_l10n::t!("监听事件"),
        }
    }
}

/// 一条脱敏后的网关审计明细记录（绝不包含提示词正文、响应正文或密钥明文）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayAuditEvent {
    pub id: String,
    pub timestamp_ms: i64,
    pub kind: GatewayAuditEventKind,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub method: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub path: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub protocol: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub remote_ip: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub via_proxy: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub auth_mode: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub caller: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub requested_model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub routed_model: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stream: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub passthrough: bool,
    #[serde(skip_serializing_if = "is_zero_u32")]
    pub attempts: u32,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub input_tokens: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub cache_read_tokens: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub cache_write_tokens: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub reasoning_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub latency_ms: u64,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub cancelled: bool,
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

impl GatewayAuditEvent {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn sanitized(mut self) -> Self {
        if self.id.is_empty() {
            self.id = format!("evt_{}", uuid::Uuid::new_v4().simple());
        }
        if self.timestamp_ms == 0 {
            self.timestamp_ms = now_ms();
        }
        if !self.path.is_empty() {
            self.path = strip_query_and_truncate(&self.path, 256);
        }
        if !self.caller.is_empty() {
            self.caller = sanitize_audit_text(&self.caller, 64);
        }
        if !self.requested_model.is_empty() {
            self.requested_model = sanitize_audit_text(&self.requested_model, 160);
        }
        if !self.routed_model.is_empty() {
            self.routed_model = sanitize_audit_text(&self.routed_model, 160);
        }
        if let Some(err) = self.error.take() {
            let clean = sanitize_audit_text(&err, MAX_AUDIT_TEXT_BYTES);
            self.error = (!clean.is_empty()).then_some(clean);
        }
        self
    }

    pub fn day_utc(&self) -> String {
        day_from_ms(self.timestamp_ms)
    }

    pub fn is_request_metric(&self) -> bool {
        matches!(
            self.kind,
            GatewayAuditEventKind::Request
                | GatewayAuditEventKind::AuthDenied
                | GatewayAuditEventKind::AccessDenied
                | GatewayAuditEventKind::ProtocolError
        )
    }
}

/// 压缩后的每日数值统计桶（仅含计数与数值汇总，不含路径/IP/错误文本/正文）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayUsageBucket {
    pub day: String,
    pub protocol: String,
    pub caller: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    pub model: String,
    pub requests: u64,
    pub success_requests: u64,
    pub failed_requests: u64,
    pub cancelled_requests: u64,
    pub passthrough_requests: u64,
    pub stream_requests: u64,
    pub auth_denied: u64,
    pub access_denied: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_latency_ms: u64,
    pub ttft_sum_ms: u64,
    pub ttft_count: u64,
}

impl GatewayUsageBucket {
    fn fold_event(&mut self, ev: &GatewayAuditEvent) {
        match ev.kind {
            GatewayAuditEventKind::Request => {
                self.requests = self.requests.saturating_add(1);
                if ev.cancelled {
                    self.cancelled_requests = self.cancelled_requests.saturating_add(1);
                } else if ev.status < 400 && ev.error.is_none() {
                    self.success_requests = self.success_requests.saturating_add(1);
                } else {
                    self.failed_requests = self.failed_requests.saturating_add(1);
                }
                if ev.passthrough {
                    self.passthrough_requests = self.passthrough_requests.saturating_add(1);
                }
                if ev.stream {
                    self.stream_requests = self.stream_requests.saturating_add(1);
                }
                self.input_tokens = self.input_tokens.saturating_add(ev.input_tokens);
                self.output_tokens = self.output_tokens.saturating_add(ev.output_tokens);
                self.cache_read_tokens = self.cache_read_tokens.saturating_add(ev.cache_read_tokens);
                self.cache_write_tokens = self.cache_write_tokens.saturating_add(ev.cache_write_tokens);
                self.reasoning_tokens = self.reasoning_tokens.saturating_add(ev.reasoning_tokens);
                self.total_latency_ms = self.total_latency_ms.saturating_add(ev.latency_ms);
                if let Some(ttft) = ev.ttft_ms {
                    self.ttft_sum_ms = self.ttft_sum_ms.saturating_add(ttft);
                    self.ttft_count = self.ttft_count.saturating_add(1);
                }
            }
            GatewayAuditEventKind::AuthDenied => {
                self.auth_denied = self.auth_denied.saturating_add(1);
                self.failed_requests = self.failed_requests.saturating_add(1);
            }
            GatewayAuditEventKind::AccessDenied => {
                self.access_denied = self.access_denied.saturating_add(1);
                self.failed_requests = self.failed_requests.saturating_add(1);
            }
            GatewayAuditEventKind::ProtocolError => {
                self.failed_requests = self.failed_requests.saturating_add(1);
            }
            GatewayAuditEventKind::Catalog | GatewayAuditEventKind::KeyLifecycle | GatewayAuditEventKind::Listener => {}
        }
    }

    fn merge_into(&self, acc: &mut TotalsAccum) {
        acc.requests = acc.requests.saturating_add(self.requests);
        acc.success_requests = acc.success_requests.saturating_add(self.success_requests);
        acc.failed_requests = acc.failed_requests.saturating_add(self.failed_requests);
        acc.cancelled_requests = acc.cancelled_requests.saturating_add(self.cancelled_requests);
        acc.passthrough_requests = acc.passthrough_requests.saturating_add(self.passthrough_requests);
        acc.stream_requests = acc.stream_requests.saturating_add(self.stream_requests);
        acc.auth_denied = acc.auth_denied.saturating_add(self.auth_denied);
        acc.access_denied = acc.access_denied.saturating_add(self.access_denied);
        acc.input_tokens = acc.input_tokens.saturating_add(self.input_tokens);
        acc.output_tokens = acc.output_tokens.saturating_add(self.output_tokens);
        acc.cache_read_tokens = acc.cache_read_tokens.saturating_add(self.cache_read_tokens);
        acc.cache_write_tokens = acc.cache_write_tokens.saturating_add(self.cache_write_tokens);
        acc.reasoning_tokens = acc.reasoning_tokens.saturating_add(self.reasoning_tokens);
        acc.total_latency_ms = acc.total_latency_ms.saturating_add(self.total_latency_ms);
        acc.ttft_sum_ms = acc.ttft_sum_ms.saturating_add(self.ttft_sum_ms);
        acc.ttft_count = acc.ttft_count.saturating_add(self.ttft_count);
    }
}

/// 落盘的数值统计汇总文件结构。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayRollupStore {
    pub version: u32,
    pub last_maintenance_ms: i64,
    pub compacted_events_total: u64,
    pub dropped_noise_total: u64,
    pub buckets: Vec<GatewayUsageBucket>,
}

impl Default for GatewayRollupStore {
    fn default() -> Self {
        Self {
            version: ROLLUP_VERSION,
            last_maintenance_ms: 0,
            compacted_events_total: 0,
            dropped_noise_total: 0,
            buckets: Vec::new(),
        }
    }
}

/// 审计明细与数值统计的磁盘占用快照。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayAuditStorageStats {
    pub detail_entries: usize,
    pub detail_bytes: u64,
    pub rollup_buckets: usize,
    pub rollup_bytes: u64,
    pub compacted_events_total: u64,
    pub dropped_noise_total: u64,
    pub last_maintenance_ms: i64,
}

/// 单次清理/压缩操作结果。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayMaintenanceReport {
    pub compacted_events: usize,
    pub dropped_noise: usize,
    pub pruned_rollup_buckets: usize,
    pub kept_detail_events: usize,
    pub detail_bytes_after: u64,
    pub rollup_buckets: usize,
    pub rollup_bytes_after: u64,
}

/// 数值统计合计。
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct GatewayUsageTotals {
    pub requests: u64,
    pub success_requests: u64,
    pub failed_requests: u64,
    pub cancelled_requests: u64,
    pub passthrough_requests: u64,
    pub stream_requests: u64,
    pub auth_denied: u64,
    pub access_denied: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    pub avg_latency_ms: u64,
    pub avg_ttft_ms: u64,
}

impl GatewayUsageTotals {
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    fn apply_event(&mut self, ev: &GatewayAuditEvent) {
        let mut acc = TotalsAccum::from_totals(*self);
        acc.fold_event(ev);
        *self = acc.finish();
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct TotalsAccum {
    requests: u64,
    success_requests: u64,
    failed_requests: u64,
    cancelled_requests: u64,
    passthrough_requests: u64,
    stream_requests: u64,
    auth_denied: u64,
    access_denied: u64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    reasoning_tokens: u64,
    total_latency_ms: u64,
    ttft_sum_ms: u64,
    ttft_count: u64,
}

impl TotalsAccum {
    fn from_totals(t: GatewayUsageTotals) -> Self {
        Self {
            requests: t.requests,
            success_requests: t.success_requests,
            failed_requests: t.failed_requests,
            cancelled_requests: t.cancelled_requests,
            passthrough_requests: t.passthrough_requests,
            stream_requests: t.stream_requests,
            auth_denied: t.auth_denied,
            access_denied: t.access_denied,
            input_tokens: t.input_tokens,
            output_tokens: t.output_tokens,
            cache_read_tokens: t.cache_read_tokens,
            cache_write_tokens: t.cache_write_tokens,
            reasoning_tokens: t.reasoning_tokens,
            total_latency_ms: t.avg_latency_ms.saturating_mul(t.requests),
            ttft_sum_ms: t.avg_ttft_ms.saturating_mul(t.success_requests),
            ttft_count: if t.avg_ttft_ms > 0 { t.success_requests } else { 0 },
        }
    }

    fn fold_event(&mut self, ev: &GatewayAuditEvent) {
        match ev.kind {
            GatewayAuditEventKind::Request => {
                self.requests = self.requests.saturating_add(1);
                if ev.cancelled {
                    self.cancelled_requests = self.cancelled_requests.saturating_add(1);
                } else if ev.status < 400 && ev.error.is_none() {
                    self.success_requests = self.success_requests.saturating_add(1);
                } else {
                    self.failed_requests = self.failed_requests.saturating_add(1);
                }
                if ev.passthrough {
                    self.passthrough_requests = self.passthrough_requests.saturating_add(1);
                }
                if ev.stream {
                    self.stream_requests = self.stream_requests.saturating_add(1);
                }
                self.input_tokens = self.input_tokens.saturating_add(ev.input_tokens);
                self.output_tokens = self.output_tokens.saturating_add(ev.output_tokens);
                self.cache_read_tokens = self.cache_read_tokens.saturating_add(ev.cache_read_tokens);
                self.cache_write_tokens = self.cache_write_tokens.saturating_add(ev.cache_write_tokens);
                self.reasoning_tokens = self.reasoning_tokens.saturating_add(ev.reasoning_tokens);
                self.total_latency_ms = self.total_latency_ms.saturating_add(ev.latency_ms);
                if let Some(ttft) = ev.ttft_ms {
                    self.ttft_sum_ms = self.ttft_sum_ms.saturating_add(ttft);
                    self.ttft_count = self.ttft_count.saturating_add(1);
                }
            }
            GatewayAuditEventKind::AuthDenied => {
                self.auth_denied = self.auth_denied.saturating_add(1);
                self.failed_requests = self.failed_requests.saturating_add(1);
            }
            GatewayAuditEventKind::AccessDenied => {
                self.access_denied = self.access_denied.saturating_add(1);
                self.failed_requests = self.failed_requests.saturating_add(1);
            }
            GatewayAuditEventKind::ProtocolError => {
                self.failed_requests = self.failed_requests.saturating_add(1);
            }
            GatewayAuditEventKind::Catalog | GatewayAuditEventKind::KeyLifecycle | GatewayAuditEventKind::Listener => {}
        }
    }

    fn finish(self) -> GatewayUsageTotals {
        GatewayUsageTotals {
            requests: self.requests,
            success_requests: self.success_requests,
            failed_requests: self.failed_requests,
            cancelled_requests: self.cancelled_requests,
            passthrough_requests: self.passthrough_requests,
            stream_requests: self.stream_requests,
            auth_denied: self.auth_denied,
            access_denied: self.access_denied,
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            reasoning_tokens: self.reasoning_tokens,
            avg_latency_ms: self.total_latency_ms.checked_div(self.requests).unwrap_or(0),
            avg_ttft_ms: self.ttft_sum_ms.checked_div(self.ttft_count).unwrap_or(0),
        }
    }
}

/// 统计查询过滤条件。
#[derive(Clone, Debug, Default)]
pub struct GatewayUsageQuery {
    pub days: Option<u32>,
    pub protocol: Option<String>,
    pub caller: Option<String>,
    pub key_id: Option<String>,
    pub model: Option<String>,
}

/// 分组数值统计项（按模型 / 协议 / 调用方）。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GatewayUsageGroup {
    pub key: String,
    pub totals: GatewayUsageTotals,
}

/// 按 UTC 日期的数值统计项。
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct GatewayUsageDay {
    pub day: String,
    pub totals: GatewayUsageTotals,
}

/// 完整使用量统计结果（合并永久压缩桶与实时明细）。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GatewayUsageSummary {
    pub totals: GatewayUsageTotals,
    pub by_model: Vec<GatewayUsageGroup>,
    pub by_protocol: Vec<GatewayUsageGroup>,
    pub by_caller: Vec<GatewayUsageGroup>,
    pub by_day: Vec<GatewayUsageDay>,
    pub compacted_events_total: u64,
    pub live_detail_events: usize,
}

/// 脱敏辅助：剥离 URL 查询参数并按 UTF-8 字符边界截断。
pub fn strip_query_and_truncate(s: &str, max_bytes: usize) -> String {
    let base = s.split_once('?').map(|(p, _)| p).unwrap_or(s);
    sanitize_audit_text(base, max_bytes)
}

/// 脱敏辅助：遮蔽 API 密钥、`Bearer` 令牌与查询参数，并安全截断至 `max_bytes`。
pub fn sanitize_audit_text(s: &str, max_bytes: usize) -> String {
    static RE_DJG: OnceLock<Regex> = OnceLock::new();
    static RE_SK: OnceLock<Regex> = OnceLock::new();
    static RE_BEARER: OnceLock<Regex> = OnceLock::new();

    let re_djg = RE_DJG.get_or_init(|| Regex::new(r"sk-djg-[A-Za-z0-9]+").expect("valid regex"));
    let re_sk = RE_SK.get_or_init(|| Regex::new(r"sk-[A-Za-z0-9_\-]{12,}").expect("valid regex"));
    let re_bearer = RE_BEARER.get_or_init(|| Regex::new(r"(?i)bearer\s+[^\s,;]+").expect("valid regex"));

    let redacted = re_djg.replace_all(s, "sk-djg-***");
    let redacted = re_sk.replace_all(&redacted, "sk-***");
    let redacted = re_bearer.replace_all(&redacted, "Bearer ***");
    truncate_utf8(&redacted, max_bytes)
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_string();
    out.push('…');
    out
}

fn day_from_ms(ts_ms: i64) -> String {
    Utc.timestamp_millis_opt(ts_ms).single().unwrap_or_else(Utc::now).format("%Y-%m-%d").to_string()
}

fn bucket_key_of(ev: &GatewayAuditEvent) -> (String, String, String, Option<String>, String) {
    let model = if !ev.routed_model.is_empty() {
        ev.routed_model.clone()
    } else if !ev.requested_model.is_empty() {
        ev.requested_model.clone()
    } else {
        String::new()
    };
    (ev.day_utc(), ev.protocol.clone(), ev.caller.clone(), ev.key_id.clone(), model)
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

fn set_private_file_mode(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn load_rollup_file(path: &Path) -> (GatewayRollupStore, u64) {
    let Ok(bytes) = fs::read(path) else {
        return (GatewayRollupStore::default(), 0);
    };
    let size = bytes.len() as u64;
    let store = serde_json::from_slice::<GatewayRollupStore>(&bytes).unwrap_or_else(|e| {
        log::warn!("网关数值统计文件损坏，已忽略重建：{}：{e}", path.display());
        GatewayRollupStore::default()
    });
    (store, size)
}

/// 进程级网关审计与统计存储。
pub struct GatewayAuditStore {
    config: Arc<ConfigStore>,
    audit_file: PathBuf,
    rollup_file: PathBuf,
    write_lock: Mutex<()>,
    recent_cache: Mutex<VecDeque<GatewayAuditEvent>>,
    lifetime_cache: Mutex<GatewayUsageTotals>,
    stats_cache: Mutex<GatewayAuditStorageStats>,
    writes_since_check: AtomicU64,
    maintaining: AtomicBool,
    tx: watch::Sender<u64>,
}

impl GatewayAuditStore {
    pub fn new(config: Arc<ConfigStore>, paths: &AppPaths, tx: watch::Sender<u64>) -> Arc<Self> {
        let audit_file = paths.gateway_audit_file();
        let rollup_file = paths.gateway_rollup_file();
        let (recent, lifetime, stats) = Self::scan_initial(&audit_file, &rollup_file);
        Arc::new(Self {
            config,
            audit_file,
            rollup_file,
            write_lock: Mutex::new(()),
            recent_cache: Mutex::new(recent),
            lifetime_cache: Mutex::new(lifetime),
            stats_cache: Mutex::new(stats),
            writes_since_check: AtomicU64::new(0),
            maintaining: AtomicBool::new(false),
            tx,
        })
    }

    fn scan_initial(
        audit_file: &Path,
        rollup_file: &Path,
    ) -> (VecDeque<GatewayAuditEvent>, GatewayUsageTotals, GatewayAuditStorageStats) {
        let (rollups, rollup_bytes) = load_rollup_file(rollup_file);
        let mut accum = TotalsAccum::default();
        for b in &rollups.buckets {
            b.merge_into(&mut accum);
        }

        let mut recent = VecDeque::with_capacity(MAX_RECENT_CACHE);
        let mut detail_entries = 0usize;
        let mut detail_bytes = 0u64;
        if let Ok(file) = fs::File::open(audit_file) {
            detail_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(ev) = serde_json::from_str::<GatewayAuditEvent>(trimmed) {
                    detail_entries += 1;
                    accum.fold_event(&ev);
                    if recent.len() >= MAX_RECENT_CACHE {
                        recent.pop_back();
                    }
                    recent.push_front(ev);
                }
            }
        }

        let stats = GatewayAuditStorageStats {
            detail_entries,
            detail_bytes,
            rollup_buckets: rollups.buckets.len(),
            rollup_bytes,
            compacted_events_total: rollups.compacted_events_total,
            dropped_noise_total: rollups.dropped_noise_total,
            last_maintenance_ms: rollups.last_maintenance_ms,
        };
        (recent, accum.finish(), stats)
    }

    pub fn audit_file_path(&self) -> &Path {
        &self.audit_file
    }

    pub fn rollup_file_path(&self) -> &Path {
        &self.rollup_file
    }

    pub fn policy(&self) -> GatewayAuditSettings {
        self.config.get().gateway.audit.clone()
    }

    /// 记录一条审计事件：自动脱敏、更新内存缓存、按策略落盘并按阈值触发清理压缩。
    pub fn record(&self, event: GatewayAuditEvent) {
        let policy = self.policy();
        let ev = event.sanitized();
        if ev.kind == GatewayAuditEventKind::Catalog && !policy.log_catalog_requests {
            return;
        }

        // 将关键安全事件镜像到全局运行审计（若用户已开启全局审计）
        if let Some(global) = AuditLog::global() {
            match ev.kind {
                GatewayAuditEventKind::AuthDenied | GatewayAuditEventKind::AccessDenied => {
                    global.record(AuditEntry {
                        id: String::new(),
                        timestamp_ms: ev.timestamp_ms,
                        kind: AuditKind::Permission,
                        target: format!("gateway:{}", ev.protocol),
                        summary: format!(
                            "{} {} ({})",
                            ev.kind.label(),
                            if ev.caller.is_empty() { "-" } else { ev.caller.as_str() },
                            ev.status
                        ),
                        detail: ev.error.clone().unwrap_or_default(),
                        is_error: true,
                        ..Default::default()
                    });
                }
                GatewayAuditEventKind::KeyLifecycle => {
                    global.record(AuditEntry {
                        id: String::new(),
                        timestamp_ms: ev.timestamp_ms,
                        kind: AuditKind::Config,
                        target: "gateway:key".to_string(),
                        summary: ev.error.clone().unwrap_or_else(|| ev.caller.clone()),
                        ..Default::default()
                    });
                }
                GatewayAuditEventKind::Listener if ev.status >= 400 || ev.error.is_some() => {
                    global.record(AuditEntry {
                        id: String::new(),
                        timestamp_ms: ev.timestamp_ms,
                        kind: AuditKind::System,
                        target: "gateway:listener".to_string(),
                        summary: ev.error.clone().unwrap_or_default(),
                        is_error: true,
                        ..Default::default()
                    });
                }
                _ => {}
            }
        }

        // 更新内存缓存（即使磁盘落盘关闭，界面仍可看到最近记录与本进程实时累计）
        {
            let mut recent = self.recent_cache.lock();
            if recent.len() >= MAX_RECENT_CACHE {
                recent.pop_back();
            }
            recent.push_front(ev.clone());
        }
        self.lifetime_cache.lock().apply_event(&ev);

        let should_maintain = if policy.enabled { self.append_to_disk(&ev, &policy) } else { false };

        self.tx.send_modify(|v| *v = v.wrapping_add(1));

        if should_maintain && !self.maintaining.swap(true, Ordering::SeqCst) {
            self.writes_since_check.store(0, Ordering::Relaxed);
            let _ = self.maintain(false);
            self.maintaining.store(false, Ordering::SeqCst);
        }
    }

    fn append_to_disk(&self, ev: &GatewayAuditEvent, policy: &GatewayAuditSettings) -> bool {
        let Ok(line) = serde_json::to_string(ev) else {
            return false;
        };
        let _guard = self.write_lock.lock();
        if let Some(parent) = self.audit_file.parent()
            && let Err(e) = ensure_private_dir(parent)
        {
            log::warn!("创建网关审计目录失败：{e}");
            return false;
        }
        let mut opts = OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let Ok(mut f) = opts.open(&self.audit_file) else {
            log::warn!("打开网关审计文件失败：{}", self.audit_file.display());
            return false;
        };
        if let Err(e) = writeln!(f, "{line}") {
            log::warn!("写入网关审计记录失败：{e}");
            return false;
        }
        let file_bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
        {
            let mut stats = self.stats_cache.lock();
            stats.detail_entries = stats.detail_entries.saturating_add(1);
            stats.detail_bytes = file_bytes;
        }
        let writes = self.writes_since_check.fetch_add(1, Ordering::Relaxed) + 1;
        let max_bytes = (policy.max_detail_storage_mb > 0)
            .then(|| u64::from(policy.max_detail_storage_mb).saturating_mul(1024 * 1024));
        let over_storage = max_bytes.is_some_and(|cap| file_bytes > cap);
        over_storage || writes >= MAINTENANCE_WRITE_INTERVAL
    }

    /// 便捷记录密钥生命周期变更。
    pub fn record_key_lifecycle(&self, action: &str, key_id: &str, key_name: &str) {
        self.record(GatewayAuditEvent {
            kind: GatewayAuditEventKind::KeyLifecycle,
            caller: key_name.to_string(),
            key_id: Some(key_id.to_string()),
            status: 200,
            error: Some(format!("{action}: {key_name} ({key_id})")),
            ..Default::default()
        });
    }

    /// 读取最近审计事件（最新在前）。
    pub fn recent(&self, limit: usize, kind: Option<GatewayAuditEventKind>) -> Vec<GatewayAuditEvent> {
        let limit = limit.max(1);
        if limit <= MAX_RECENT_CACHE && kind.is_none() {
            return self.recent_cache.lock().iter().take(limit).cloned().collect();
        }
        let _guard = self.write_lock.lock();
        let Ok(file) = fs::File::open(&self.audit_file) else {
            return self
                .recent_cache
                .lock()
                .iter()
                .filter(|e| kind.is_none_or(|k| e.kind == k))
                .take(limit)
                .cloned()
                .collect();
        };
        let mut ring: VecDeque<GatewayAuditEvent> = VecDeque::with_capacity(limit);
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(ev) = serde_json::from_str::<GatewayAuditEvent>(trimmed)
                && kind.is_none_or(|k| ev.kind == k)
            {
                if ring.len() >= limit {
                    ring.pop_front();
                }
                ring.push_back(ev);
            }
        }
        ring.into_iter().rev().collect()
    }

    /// 返回当前磁盘占用与统计快照（纯内存读取，无磁盘 I/O）。
    pub fn storage_stats(&self) -> GatewayAuditStorageStats {
        *self.stats_cache.lock()
    }

    /// 返回历史累计数值汇总（纯内存读取，无磁盘 I/O）。
    pub fn lifetime_totals(&self) -> GatewayUsageTotals {
        *self.lifetime_cache.lock()
    }

    /// 供后台定时任务调用：若距离上次维护已达到 `cleanup_interval_hours`，则执行一次清理与压缩。
    pub fn maybe_run_scheduled_maintenance(&self) -> Option<GatewayMaintenanceReport> {
        let policy = self.policy();
        if policy.cleanup_interval_hours == 0 {
            return None;
        }
        let interval_ms = i64::from(policy.cleanup_interval_hours).saturating_mul(3_600_000);
        let last = self.stats_cache.lock().last_maintenance_ms;
        let now = now_ms();
        if last > 0 && now.saturating_sub(last) < interval_ms {
            return None;
        }
        if self.maintaining.swap(true, Ordering::SeqCst) {
            return None;
        }
        let report = self.maintain(false).ok();
        self.maintaining.store(false, Ordering::SeqCst);
        report
    }

    /// 执行清理与压缩：将过期/超量（或全部）审计明细折算进 `usage-rollups.json`，并按策略裁剪旧统计桶。
    pub fn maintain(&self, compact_all_details: bool) -> io::Result<GatewayMaintenanceReport> {
        let policy = self.policy();
        let _guard = self.write_lock.lock();
        if let Some(parent) = self.audit_file.parent() {
            ensure_private_dir(parent)?;
        }

        let (mut rollups, _) = load_rollup_file(&self.rollup_file);
        let now = now_ms();
        let detail_cutoff_ms = (!compact_all_details && policy.detail_retention_days > 0)
            .then(|| now.saturating_sub(i64::from(policy.detail_retention_days).saturating_mul(86_400_000)));
        let max_entries =
            (!compact_all_details && policy.max_detail_entries > 0).then_some(policy.max_detail_entries as usize);
        let max_bytes = (!compact_all_details && policy.max_detail_storage_mb > 0)
            .then(|| u64::from(policy.max_detail_storage_mb).saturating_mul(1024 * 1024));

        let mut kept: VecDeque<(String, GatewayAuditEvent)> = VecDeque::new();
        let mut to_compact: Vec<GatewayAuditEvent> = Vec::new();
        let mut file_existed = false;

        if self.audit_file.exists() {
            file_existed = true;
            let file = fs::File::open(&self.audit_file)?;
            for line in BufReader::new(file).lines() {
                let line = line?;
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(ev) = serde_json::from_str::<GatewayAuditEvent>(trimmed) else {
                    continue;
                };
                if compact_all_details {
                    to_compact.push(ev);
                    continue;
                }
                if let Some(cutoff) = detail_cutoff_ms
                    && ev.timestamp_ms > 0
                    && ev.timestamp_ms < cutoff
                {
                    to_compact.push(ev);
                    continue;
                }
                kept.push_back((trimmed.to_string(), ev));
            }
        }

        if let Some(max) = max_entries {
            while kept.len() > max {
                if let Some((_, ev)) = kept.pop_front() {
                    to_compact.push(ev);
                }
            }
        }

        let mut kept_bytes: u64 = kept.iter().map(|(l, _)| l.len() as u64 + 1).sum();
        if let Some(cap) = max_bytes {
            while kept_bytes > cap && !kept.is_empty() {
                if let Some((line, ev)) = kept.pop_front() {
                    kept_bytes = kept_bytes.saturating_sub(line.len() as u64 + 1);
                    to_compact.push(ev);
                }
            }
        }

        // 折叠待压缩明细进数值桶
        let mut bucket_map: HashMap<(String, String, String, Option<String>, String), GatewayUsageBucket> = rollups
            .buckets
            .drain(..)
            .map(|b| ((b.day.clone(), b.protocol.clone(), b.caller.clone(), b.key_id.clone(), b.model.clone()), b))
            .collect();

        let mut compacted_events = 0usize;
        let mut dropped_noise = 0usize;
        for ev in to_compact {
            if ev.is_request_metric() {
                let key = bucket_key_of(&ev);
                let bucket = bucket_map.entry(key.clone()).or_insert_with(|| GatewayUsageBucket {
                    day: key.0,
                    protocol: key.1,
                    caller: key.2,
                    key_id: key.3,
                    model: key.4,
                    ..Default::default()
                });
                bucket.fold_event(&ev);
                compacted_events += 1;
            } else {
                dropped_noise += 1;
            }
        }

        // 可选裁剪过旧的数值统计桶（默认永久留存）
        let mut pruned_rollup_buckets = 0usize;
        if !policy.keep_rollups_forever && policy.rollup_retention_days > 0 {
            let cutoff_day =
                day_from_ms(now.saturating_sub(i64::from(policy.rollup_retention_days).saturating_mul(86_400_000)));
            let before = bucket_map.len();
            bucket_map.retain(|_, b| b.day >= cutoff_day);
            pruned_rollup_buckets = before.saturating_sub(bucket_map.len());
        }

        let mut buckets: Vec<GatewayUsageBucket> = bucket_map.into_values().collect();
        buckets.sort_by(|a, b| {
            (&a.day, &a.protocol, &a.caller, &a.key_id, &a.model).cmp(&(
                &b.day,
                &b.protocol,
                &b.caller,
                &b.key_id,
                &b.model,
            ))
        });

        rollups.version = ROLLUP_VERSION;
        rollups.last_maintenance_ms = now;
        rollups.compacted_events_total = rollups.compacted_events_total.saturating_add(compacted_events as u64);
        rollups.dropped_noise_total = rollups.dropped_noise_total.saturating_add(dropped_noise as u64);
        rollups.buckets = buckets;

        // 先原子落盘数值汇总，再重写审计明细，确保崩溃时宁可多保留不丢失统计数据。
        let rollup_json = serde_json::to_vec_pretty(&rollups)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        write_atomic(&self.rollup_file, &rollup_json)?;
        set_private_file_mode(&self.rollup_file);

        let mut detail_bytes_after = 0u64;
        if file_existed || compacted_events > 0 || dropped_noise > 0 || compact_all_details {
            let mut content = String::with_capacity(kept_bytes as usize);
            for (line, _) in &kept {
                content.push_str(line);
                content.push('\n');
            }
            detail_bytes_after = content.len() as u64;
            write_atomic(&self.audit_file, content.as_bytes())?;
            set_private_file_mode(&self.audit_file);
        }

        // 重建内存缓存
        let mut accum = TotalsAccum::default();
        for b in &rollups.buckets {
            b.merge_into(&mut accum);
        }
        let mut new_recent = VecDeque::with_capacity(MAX_RECENT_CACHE);
        for (_, ev) in kept.iter().rev() {
            if new_recent.len() < MAX_RECENT_CACHE {
                new_recent.push_back(ev.clone());
            }
        }
        for (_, ev) in &kept {
            accum.fold_event(ev);
        }
        *self.recent_cache.lock() = new_recent;
        *self.lifetime_cache.lock() = accum.finish();
        *self.stats_cache.lock() = GatewayAuditStorageStats {
            detail_entries: kept.len(),
            detail_bytes: detail_bytes_after,
            rollup_buckets: rollups.buckets.len(),
            rollup_bytes: rollup_json.len() as u64,
            compacted_events_total: rollups.compacted_events_total,
            dropped_noise_total: rollups.dropped_noise_total,
            last_maintenance_ms: rollups.last_maintenance_ms,
        };
        if file_existed || compacted_events > 0 || dropped_noise > 0 || pruned_rollup_buckets > 0 || compact_all_details
        {
            self.tx.send_modify(|v| *v = v.wrapping_add(1));
        }

        Ok(GatewayMaintenanceReport {
            compacted_events,
            dropped_noise,
            pruned_rollup_buckets,
            kept_detail_events: kept.len(),
            detail_bytes_after,
            rollup_buckets: rollups.buckets.len(),
            rollup_bytes_after: rollup_json.len() as u64,
        })
    }

    /// 汇总永久数值统计桶与当前实时明细，支持按天数、协议、调用方、密钥 ID 与模型筛选。
    pub fn usage_summary(&self, query: &GatewayUsageQuery) -> GatewayUsageSummary {
        let _guard = self.write_lock.lock();
        let (rollups, _) = load_rollup_file(&self.rollup_file);
        let cutoff_day =
            query.days.filter(|d| *d > 0).map(|d| day_from_ms(now_ms().saturating_sub(i64::from(d) * 86_400_000)));

        let mut total = TotalsAccum::default();
        let mut by_model: HashMap<String, TotalsAccum> = HashMap::new();
        let mut by_protocol: HashMap<String, TotalsAccum> = HashMap::new();
        let mut by_caller: HashMap<String, TotalsAccum> = HashMap::new();
        let mut by_day: BTreeMap<String, TotalsAccum> = BTreeMap::new();

        let matches_str = |filter: &Option<String>, val: &str| -> bool {
            filter.as_deref().is_none_or(|f| f.trim().is_empty() || val.eq_ignore_ascii_case(f.trim()))
        };

        for b in &rollups.buckets {
            if let Some(cut) = &cutoff_day
                && b.day < *cut
            {
                continue;
            }
            if !matches_str(&query.protocol, &b.protocol)
                || !matches_str(&query.caller, &b.caller)
                || !matches_str(&query.model, &b.model)
                || query.key_id.as_deref().is_some_and(|kid| b.key_id.as_deref() != Some(kid))
            {
                continue;
            }
            b.merge_into(&mut total);
            if !b.model.is_empty() {
                b.merge_into(by_model.entry(b.model.clone()).or_default());
            }
            if !b.protocol.is_empty() {
                b.merge_into(by_protocol.entry(b.protocol.clone()).or_default());
            }
            if !b.caller.is_empty() {
                b.merge_into(by_caller.entry(b.caller.clone()).or_default());
            }
            b.merge_into(by_day.entry(b.day.clone()).or_default());
        }

        let mut live_detail_events = 0usize;
        if let Ok(file) = fs::File::open(&self.audit_file) {
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(ev) = serde_json::from_str::<GatewayAuditEvent>(trimmed) else {
                    continue;
                };
                if !ev.is_request_metric() {
                    continue;
                }
                live_detail_events += 1;
                let day = ev.day_utc();
                if let Some(cut) = &cutoff_day
                    && day < *cut
                {
                    continue;
                }
                let model = if !ev.routed_model.is_empty() { &ev.routed_model } else { &ev.requested_model };
                if !matches_str(&query.protocol, &ev.protocol)
                    || !matches_str(&query.caller, &ev.caller)
                    || !matches_str(&query.model, model)
                    || query.key_id.as_deref().is_some_and(|kid| ev.key_id.as_deref() != Some(kid))
                {
                    continue;
                }
                total.fold_event(&ev);
                if !model.is_empty() {
                    by_model.entry(model.clone()).or_default().fold_event(&ev);
                }
                if !ev.protocol.is_empty() {
                    by_protocol.entry(ev.protocol.clone()).or_default().fold_event(&ev);
                }
                if !ev.caller.is_empty() {
                    by_caller.entry(ev.caller.clone()).or_default().fold_event(&ev);
                }
                by_day.entry(day).or_default().fold_event(&ev);
            }
        }

        let sort_groups = |m: HashMap<String, TotalsAccum>| -> Vec<GatewayUsageGroup> {
            let mut v: Vec<GatewayUsageGroup> =
                m.into_iter().map(|(key, acc)| GatewayUsageGroup { key, totals: acc.finish() }).collect();
            v.sort_by(|a, b| {
                b.totals
                    .total_tokens()
                    .cmp(&a.totals.total_tokens())
                    .then_with(|| b.totals.requests.cmp(&a.totals.requests))
                    .then_with(|| a.key.cmp(&b.key))
            });
            v
        };

        GatewayUsageSummary {
            totals: total.finish(),
            by_model: sort_groups(by_model),
            by_protocol: sort_groups(by_protocol),
            by_caller: sort_groups(by_caller),
            by_day: by_day.into_iter().map(|(day, acc)| GatewayUsageDay { day, totals: acc.finish() }).collect(),
            compacted_events_total: rollups.compacted_events_total,
            live_detail_events,
        }
    }
}

/// 从 `Usage` 填充审计事件的 Token 字段。
pub fn apply_usage_to_event(ev: &mut GatewayAuditEvent, usage: &Usage) {
    ev.input_tokens = usage.input_tokens;
    ev.output_tokens = usage.output_tokens;
    ev.cache_read_tokens = usage.cache_read_tokens;
    ev.cache_write_tokens = usage.cache_write_tokens;
    ev.reasoning_tokens = usage.reasoning_tokens;
}
