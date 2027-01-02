//! 网络访问监控记录（默认关闭）。
//!
//! 开启后把应用发出的全部 HTTP 请求（模型服务、MCP、网页抓取、更新检查、价格库刷新等）
//! 追加写入 `<数据目录>/network/requests.jsonl`，供「网络监控」面板查看，
//! 并按配置自动做内容截断和过期/超量清理。

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::atomic::write_atomic;
use crate::config::ConfigStore;
use crate::paths::AppPaths;

/// 请求来源分类。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkSource {
    /// 模型服务对话、模型列表、原生压缩
    Llm,
    /// 本地模型 API 网关转发
    Gateway,
    /// MCP 外部服务
    Mcp,
    /// `web_fetch` 工具抓取网页
    WebFetch,
    /// 更新检查（update_feed / Sparkle）
    Update,
    /// 价格库后台拉取（models.dev）
    Pricing,
    /// 其他请求
    #[default]
    Other,
}

impl NetworkSource {
    pub const ALL: [NetworkSource; 7] =
        [Self::Llm, Self::Gateway, Self::Mcp, Self::WebFetch, Self::Update, Self::Pricing, Self::Other];

    pub fn label(self) -> &'static str {
        match self {
            Self::Llm => ::djg_l10n::t!("模型服务"),
            Self::Gateway => ::djg_l10n::t!("API 网关"),
            Self::Mcp => "MCP",
            Self::WebFetch => ::djg_l10n::t!("网页抓取"),
            Self::Update => ::djg_l10n::t!("更新检查"),
            Self::Pricing => ::djg_l10n::t!("价格库"),
            Self::Other => ::djg_l10n::t!("其他"),
        }
    }
}

/// 一条完整的网络访问记录。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NetworkEntry {
    pub id: String,
    pub timestamp_ms: i64,
    pub source: NetworkSource,
    /// 补充标签（例如服务商/模型名、MCP 方法、Sparkle 事件）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub label: String,
    pub method: String,
    pub url: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub request_headers: Vec<(String, String)>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub request_body: String,
    pub request_bytes: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub request_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub response_headers: Vec<(String, String)>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub response_body: String,
    pub response_bytes: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub response_truncated: bool,
    pub duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 当前生效的监控与清理策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NetworkPolicy {
    pub enabled: bool,
    pub max_entries: u32,
    pub max_age_days: u32,
    pub max_storage_mb: u32,
    pub max_body_kb: u32,
}

impl NetworkPolicy {
    pub fn from_config(config: &ConfigStore) -> Self {
        let net = config.get().network.clone();
        Self {
            enabled: net.monitor_enabled,
            max_entries: net.monitor_max_entries,
            max_age_days: net.monitor_max_age_days,
            max_storage_mb: net.monitor_max_storage_mb,
            max_body_kb: net.monitor_max_body_kb,
        }
    }

    /// 请求体/响应体截断上限（字节）；`None` 表示不截断。
    pub fn max_body_bytes(self) -> Option<usize> {
        (self.max_body_kb > 0).then(|| (self.max_body_kb as usize).saturating_mul(1024))
    }

    /// 总存储上限（字节）；`None` 表示不限制。
    pub fn max_storage_bytes(self) -> Option<u64> {
        (self.max_storage_mb > 0).then(|| u64::from(self.max_storage_mb).saturating_mul(1024 * 1024))
    }
}

/// 磁盘占用统计。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct NetworkLogStats {
    pub count: usize,
    pub bytes: u64,
}

/// 清理结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneResult {
    pub removed_entries: usize,
    pub kept_entries: usize,
    pub bytes_after: u64,
}

static GLOBAL_NETLOG: OnceLock<Arc<NetworkLog>> = OnceLock::new();

/// 进程级网络监控记录器。
pub struct NetworkLog {
    config: Arc<ConfigStore>,
    file: PathBuf,
    write_lock: Mutex<()>,
    revision: AtomicU64,
    writes_since_prune: AtomicU64,
    pruning: AtomicBool,
}

impl NetworkLog {
    pub fn new(config: Arc<ConfigStore>, paths: &AppPaths) -> Arc<Self> {
        Arc::new(Self {
            config,
            file: paths.network_log_file(),
            write_lock: Mutex::new(()),
            revision: AtomicU64::new(0),
            writes_since_prune: AtomicU64::new(0),
            pruning: AtomicBool::new(false),
        })
    }

    /// 注册为进程全局记录器（在 `boot_at` 中调用）。
    pub fn install_global(self: &Arc<Self>) {
        let _ = GLOBAL_NETLOG.set(self.clone());
    }

    /// 获取已注册的全局记录器（单测/CLI 未注册时返回 `None`）。
    pub fn global() -> Option<Arc<Self>> {
        GLOBAL_NETLOG.get().cloned()
    }

    pub fn file_path(&self) -> &Path {
        &self.file
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn policy(&self) -> NetworkPolicy {
        NetworkPolicy::from_config(&self.config)
    }

    pub fn is_enabled(&self) -> bool {
        self.policy().enabled
    }

    /// 若当前开启监控，返回一个待完成请求记录器；关闭时返回 `None`（零额外开销）。
    pub fn begin(
        &self,
        source: NetworkSource,
        label: impl Into<String>,
        method: impl Into<String>,
        url: impl Into<String>,
    ) -> Option<PendingRequest> {
        let policy = self.policy();
        if !policy.enabled {
            return None;
        }
        Some(PendingRequest {
            log: GLOBAL_NETLOG.get().cloned(),
            max_body_bytes: policy.max_body_bytes(),
            started: Instant::now(),
            entry: NetworkEntry {
                id: Uuid::new_v4().to_string(),
                timestamp_ms: now_ms(),
                source,
                label: label.into(),
                method: method.into(),
                url: url.into(),
                ..Default::default()
            },
        })
    }

    /// 直接记录一条完整条目（例如 Sparkle 回调）。
    pub fn record(&self, mut entry: NetworkEntry) {
        let policy = self.policy();
        if !policy.enabled {
            return;
        }
        if entry.id.is_empty() {
            entry.id = Uuid::new_v4().to_string();
        }
        if entry.timestamp_ms == 0 {
            entry.timestamp_ms = now_ms();
        }
        self.append_line(&entry, policy);
    }

    fn append_line(&self, entry: &NetworkEntry, policy: NetworkPolicy) {
        let Ok(line) = serde_json::to_string(entry) else {
            return;
        };
        let should_prune = {
            let _guard = self.write_lock.lock();
            if let Some(parent) = self.file.parent()
                && let Err(e) = ensure_private_dir(parent)
            {
                log::warn!("创建网络监控目录失败：{e}");
                return;
            }
            let mut opts = OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let Ok(mut f) = opts.open(&self.file) else {
                log::warn!("打开网络监控记录文件失败：{}", self.file.display());
                return;
            };
            if let Err(e) = writeln!(f, "{line}") {
                log::warn!("写入网络监控记录失败：{e}");
                return;
            }
            let file_bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
            self.revision.fetch_add(1, Ordering::Relaxed);
            let writes = self.writes_since_prune.fetch_add(1, Ordering::Relaxed) + 1;
            let over_storage = policy.max_storage_bytes().is_some_and(|cap| file_bytes > cap);
            over_storage || writes >= 25
        };

        if should_prune && !self.pruning.swap(true, Ordering::SeqCst) {
            self.writes_since_prune.store(0, Ordering::Relaxed);
            let _ = self.prune();
            self.pruning.store(false, Ordering::SeqCst);
        }
    }

    /// 读取最近的记录（最新在前）。
    pub fn load_recent(&self, limit: usize) -> Vec<NetworkEntry> {
        let _guard = self.write_lock.lock();
        let Ok(file) = fs::File::open(&self.file) else {
            return Vec::new();
        };
        let reader = BufReader::new(file);
        let mut ring: VecDeque<NetworkEntry> = if limit > 0 { VecDeque::with_capacity(limit) } else { VecDeque::new() };
        for line in reader.lines().map_while(Result::ok) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<NetworkEntry>(line) {
                if limit > 0 && ring.len() >= limit {
                    ring.pop_front();
                }
                ring.push_back(entry);
            }
        }
        ring.into_iter().rev().collect()
    }

    /// 统计当前记录条数与文件字节数。
    pub fn stats(&self) -> NetworkLogStats {
        let _guard = self.write_lock.lock();
        let Ok(file) = fs::File::open(&self.file) else {
            return NetworkLogStats::default();
        };
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        let count = BufReader::new(file).lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()).count();
        NetworkLogStats { count, bytes }
    }

    /// 按当前配置执行自动清理（按时间、按条数、按总大小）。
    pub fn prune(&self) -> io::Result<PruneResult> {
        let policy = self.policy();
        let _guard = self.write_lock.lock();
        if !self.file.exists() {
            return Ok(PruneResult::default());
        }
        let cutoff_ms =
            (policy.max_age_days > 0).then(|| now_ms().saturating_sub(i64::from(policy.max_age_days) * 86_400_000));
        let max_entries = (policy.max_entries > 0).then_some(policy.max_entries as usize);
        let max_bytes = policy.max_storage_bytes();

        let file = fs::File::open(&self.file)?;
        let reader = BufReader::new(file);
        let mut original_count = 0usize;
        let mut kept: VecDeque<(String, i64)> = VecDeque::new();
        for line in reader.lines() {
            let line = line?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            original_count += 1;
            let ts = serde_json::from_str::<TimestampOnly>(trimmed).map(|v| v.timestamp_ms).unwrap_or(0);
            if let Some(cutoff) = cutoff_ms
                && ts > 0
                && ts < cutoff
            {
                continue;
            }
            kept.push_back((trimmed.to_string(), ts));
        }

        if let Some(max) = max_entries {
            while kept.len() > max {
                kept.pop_front();
            }
        }

        let mut total_bytes: u64 = kept.iter().map(|(l, _)| l.len() as u64 + 1).sum();
        if let Some(cap) = max_bytes {
            while total_bytes > cap && !kept.is_empty() {
                if let Some((old, _)) = kept.pop_front() {
                    total_bytes = total_bytes.saturating_sub(old.len() as u64 + 1);
                }
            }
        }

        let removed = original_count.saturating_sub(kept.len());
        if removed == 0 {
            return Ok(PruneResult { removed_entries: 0, kept_entries: kept.len(), bytes_after: total_bytes });
        }

        let mut out = String::with_capacity(total_bytes as usize);
        for (line, _) in &kept {
            out.push_str(line);
            out.push('\n');
        }
        write_atomic(&self.file, out.as_bytes())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.file, fs::Permissions::from_mode(0o600));
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
        Ok(PruneResult { removed_entries: removed, kept_entries: kept.len(), bytes_after: out.len() as u64 })
    }

    /// 清空全部监控记录。
    pub fn clear(&self) -> io::Result<()> {
        let _guard = self.write_lock.lock();
        if self.file.exists() {
            fs::remove_file(&self.file)?;
        }
        self.writes_since_prune.store(0, Ordering::Relaxed);
        self.revision.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}

#[derive(Deserialize)]
struct TimestampOnly {
    #[serde(default)]
    timestamp_ms: i64,
}

/// 若全局记录器已启用，开启一条待完成记录。
pub fn begin(
    source: NetworkSource,
    label: impl Into<String>,
    method: impl Into<String>,
    url: impl Into<String>,
) -> Option<PendingRequest> {
    NetworkLog::global()?.begin(source, label, method, url)
}

/// 若全局记录器已启用，直接写入一条完整记录。
pub fn record_global(entry: NetworkEntry) {
    if let Some(log) = NetworkLog::global() {
        log.record(entry);
    }
}

/// 进行中的单次 HTTP 请求记录器。
pub struct PendingRequest {
    log: Option<Arc<NetworkLog>>,
    max_body_bytes: Option<usize>,
    started: Instant,
    entry: NetworkEntry,
}

impl PendingRequest {
    /// 创建一个绑定到指定 `NetworkLog` 实例的记录器（供单测使用）。
    #[cfg(test)]
    pub(crate) fn for_log(
        log: Arc<NetworkLog>,
        source: NetworkSource,
        label: impl Into<String>,
        method: impl Into<String>,
        url: impl Into<String>,
    ) -> Option<Self> {
        let policy = log.policy();
        if !policy.enabled {
            return None;
        }
        Some(Self {
            log: Some(log),
            max_body_bytes: policy.max_body_bytes(),
            started: Instant::now(),
            entry: NetworkEntry {
                id: Uuid::new_v4().to_string(),
                timestamp_ms: now_ms(),
                source,
                label: label.into(),
                method: method.into(),
                url: url.into(),
                ..Default::default()
            },
        })
    }

    pub fn max_body_bytes(&self) -> Option<usize> {
        self.max_body_bytes
    }

    pub fn set_request_headers(&mut self, headers: &reqwest::header::HeaderMap) {
        self.entry.request_headers = capture_headers(headers);
    }

    pub fn set_request_body_bytes(&mut self, bytes: &[u8]) {
        let (text, original, truncated) = truncate_bytes(bytes, self.max_body_bytes);
        self.entry.request_body = text;
        self.entry.request_bytes = original;
        self.entry.request_truncated = truncated;
    }

    pub fn set_response_meta(&mut self, status: u16, headers: &reqwest::header::HeaderMap) {
        self.entry.status = Some(status);
        self.entry.response_headers = capture_headers(headers);
    }

    pub fn set_response_body_bytes(&mut self, bytes: &[u8], total_bytes: usize, truncated: bool) {
        if truncated {
            let (text, _, _) = truncate_bytes(bytes, self.max_body_bytes);
            self.entry.response_body = text;
            self.entry.response_bytes = total_bytes;
            self.entry.response_truncated = true;
        } else {
            let (text, orig, trunc) = truncate_bytes(bytes, self.max_body_bytes);
            self.entry.response_body = text;
            self.entry.response_bytes = total_bytes.max(orig);
            self.entry.response_truncated = trunc;
        }
    }

    pub fn create_body_capture(&self) -> BodyCapture {
        BodyCapture::new(self.max_body_bytes)
    }

    pub fn finish_ok(mut self, body: &BodyCapture) {
        self.entry.duration_ms = self.started.elapsed().as_millis() as u64;
        self.set_response_body_bytes(&body.buf, body.total_bytes, body.truncated);
        self.flush();
    }

    pub fn finish_with_body(mut self, bytes: &[u8]) {
        self.entry.duration_ms = self.started.elapsed().as_millis() as u64;
        self.set_response_body_bytes(bytes, bytes.len(), false);
        self.flush();
    }

    pub fn finish_error(mut self, error: impl Into<String>) {
        self.entry.duration_ms = self.started.elapsed().as_millis() as u64;
        self.entry.error = Some(error.into());
        self.flush();
    }

    pub fn finish_error_with_body(mut self, error: impl Into<String>, body: &[u8]) {
        self.entry.duration_ms = self.started.elapsed().as_millis() as u64;
        self.set_response_body_bytes(body, body.len(), false);
        self.entry.error = Some(error.into());
        self.flush();
    }

    fn flush(self) {
        if let Some(log) = self.log {
            let policy = log.policy();
            log.append_line(&self.entry, policy);
        }
    }
}

/// 从已经 `build()` 好的 `reqwest::Request` 初始化监控记录。
pub fn begin_reqwest(
    source: NetworkSource,
    label: impl Into<String>,
    req: &reqwest::Request,
) -> Option<PendingRequest> {
    let mut pending = begin(source, label, req.method().as_str(), req.url().as_str())?;
    pending.set_request_headers(req.headers());
    if let Some(bytes) = req.body().and_then(|b| b.as_bytes()) {
        pending.set_request_body_bytes(bytes);
    }
    Some(pending)
}

/// 流式响应体采集器：内存里最多保留截断上限字节，但完整统计原始字节数。
pub struct BodyCapture {
    cap: Option<usize>,
    pub buf: Vec<u8>,
    pub total_bytes: usize,
    pub truncated: bool,
}

impl BodyCapture {
    pub fn new(cap: Option<usize>) -> Self {
        Self { cap, buf: Vec::new(), total_bytes: 0, truncated: false }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        match self.cap {
            None => self.buf.extend_from_slice(chunk),
            Some(cap) => {
                if self.buf.len() < cap {
                    let room = cap - self.buf.len();
                    if chunk.len() > room {
                        self.buf.extend_from_slice(&chunk[..room]);
                        self.truncated = true;
                    } else {
                        self.buf.extend_from_slice(chunk);
                    }
                } else if !chunk.is_empty() {
                    self.truncated = true;
                }
            }
        }
    }
}

/// 把 `HeaderMap` 转成可序列化的键值列表。
pub fn capture_headers(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers.iter().map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("<binary>").to_string())).collect()
}

/// 判断一个 HTTP 头是否包含敏感凭证（仅用于界面展示脱敏，落盘仍按用户开关透明记录）。
pub fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "x-api-key" | "x-goog-api-key" | "api-key" | "cookie" | "set-cookie"
    )
}

/// 把敏感头的值替换为脱敏占位（保留前缀 scheme 如 `Bearer ` 便于核对格式）。
pub fn mask_sensitive_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| {
            if is_sensitive_header(k) {
                let masked = if let Some((scheme, _)) = v.split_once(' ')
                    && scheme.eq_ignore_ascii_case("bearer")
                {
                    "Bearer ********".to_string()
                } else {
                    "********".to_string()
                };
                (k.clone(), masked)
            } else {
                (k.clone(), v.clone())
            }
        })
        .collect()
}

/// 若文本是合法 JSON，格式化为带缩进的易读版本；否则原样返回。
pub fn format_json_if_valid(text: &str) -> String {
    let trimmed = text.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return text.to_string();
    }
    serde_json::from_str::<serde_json::Value>(trimmed)
        .and_then(|v| serde_json::to_string_pretty(&v))
        .unwrap_or_else(|_| text.to_string())
}

/// 按字节上限截断，并尽量保持 UTF-8 字符边界。
pub fn truncate_bytes(bytes: &[u8], cap: Option<usize>) -> (String, usize, bool) {
    let original = bytes.len();
    match cap {
        None => (String::from_utf8_lossy(bytes).into_owned(), original, false),
        Some(limit) if original <= limit => (String::from_utf8_lossy(bytes).into_owned(), original, false),
        Some(limit) => {
            let slice = &bytes[..limit];
            let s = String::from_utf8_lossy(slice);
            // 若最后一个字符是被字节截断产生的替换字符，回退掉它
            let trimmed = s.strip_suffix('\u{FFFD}').unwrap_or(&s).to_string();
            (trimmed, original, true)
        }
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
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

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!("djg-netlog-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn test_log(dir: &Path) -> (Arc<ConfigStore>, Arc<NetworkLog>) {
        let paths = AppPaths::at(dir.to_path_buf());
        let config = ConfigStore::open(paths.clone());
        let log = NetworkLog::new(config.clone(), &paths);
        (config, log)
    }

    #[test]
    fn 默认关闭时不记录任何内容() {
        let dir = TestDir::new();
        let (_config, log) = test_log(dir.path());
        assert!(!log.is_enabled());
        assert!(
            PendingRequest::for_log(log.clone(), NetworkSource::Llm, "test", "GET", "https://example.com").is_none()
        );
        log.record(NetworkEntry { method: "GET".into(), url: "https://example.com".into(), ..Default::default() });
        assert!(!log.file_path().exists());
    }

    #[test]
    fn 开启后记录请求并按上限截断内容() {
        let dir = TestDir::new();
        let (config, log) = test_log(dir.path());
        config
            .update(|c| {
                c.network.monitor_enabled = true;
                c.network.monitor_max_body_kb = 1;
            })
            .unwrap();

        let mut req = PendingRequest::for_log(
            log.clone(),
            NetworkSource::Update,
            "update_feed",
            "GET",
            "https://dajieguo.dev/releases/macos-arm64.json",
        )
        .unwrap();
        let big = "a".repeat(2500);
        req.set_request_body_bytes(big.as_bytes());
        let mut cap = req.create_body_capture();
        cap.push(big.as_bytes());
        req.finish_ok(&cap);

        let entries = log.load_recent(10);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].source, NetworkSource::Update);
        assert!(entries[0].request_truncated);
        assert_eq!(entries[0].request_bytes, 2500);
        assert_eq!(entries[0].request_body.len(), 1024);
        assert!(entries[0].response_truncated);
        assert_eq!(entries[0].response_bytes, 2500);
        assert_eq!(entries[0].response_body.len(), 1024);
    }

    #[test]
    fn 自动清理按条数和过期时间删除旧记录() {
        let dir = TestDir::new();
        let (config, log) = test_log(dir.path());
        config
            .update(|c| {
                c.network.monitor_enabled = true;
                c.network.monitor_max_entries = 2;
                c.network.monitor_max_age_days = 7;
            })
            .unwrap();

        let old_ts = now_ms() - 10 * 86_400_000;
        let now = now_ms();
        for (i, ts) in [(1, old_ts), (2, now - 3), (3, now - 2), (4, now - 1)] {
            log.record(NetworkEntry {
                id: format!("id-{i}"),
                timestamp_ms: ts,
                source: NetworkSource::Llm,
                method: "POST".into(),
                url: format!("https://example.com/{i}"),
                ..Default::default()
            });
        }

        let res = log.prune().unwrap();
        assert_eq!(res.kept_entries, 2);
        assert_eq!(res.removed_entries, 2);
        let kept = log.load_recent(10);
        assert_eq!(kept[0].id, "id-4");
        assert_eq!(kept[1].id, "id-3");
    }

    #[test]
    fn 敏感头脱敏和json格式化() {
        let headers = vec![
            ("authorization".into(), "Bearer sk-secret-123".into()),
            ("x-api-key".into(), "my-key".into()),
            ("content-type".into(), "application/json".into()),
        ];
        let masked = mask_sensitive_headers(&headers);
        assert_eq!(masked[0].1, "Bearer ********");
        assert_eq!(masked[1].1, "********");
        assert_eq!(masked[2].1, "application/json");

        let pretty = format_json_if_valid(r#"{"a":1,"b":[2,3]}"#);
        assert!(pretty.contains('\n'));
        assert_eq!(format_json_if_valid("not json"), "not json");
    }
}
