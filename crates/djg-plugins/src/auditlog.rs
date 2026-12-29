//! 运行操作审计记录（默认关闭）。
//!
//! 开启后把应用在本地执行的关键动作（工具调用与结果、权限审批、配置变更、上下文压缩、
//! 路由与设置切换、系统提醒、轮次结束等）追加写入 `<数据目录>/audit/events.jsonl`，
//! 供「透明监控」面板查看，并按配置自动做内容截断与过期/超量清理。

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use djg_core::Harness;
use djg_core::event::{ApprovalOutcome, EventKind, HarnessEvent, NoticeLevel};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::atomic::write_atomic;
use crate::config::ConfigStore;
use crate::netlog::{NetworkLogStats, PruneResult, now_ms, truncate_bytes};
use crate::paths::AppPaths;

/// 审计事件分类。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditKind {
    /// 工具调用（含文件读写、命令执行、网页抓取、MCP、电脑操作等）
    ToolCall,
    /// 工具返回结果
    ToolResult,
    /// 权限审批决策
    Permission,
    /// 配置文件变更
    Config,
    /// 系统事件（压缩、路由/设置切换、提醒、轮次结束等）
    #[default]
    System,
}

impl AuditKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::ToolCall => ::djg_l10n::t!("工具调用"),
            Self::ToolResult => ::djg_l10n::t!("工具结果"),
            Self::Permission => ::djg_l10n::t!("权限审批"),
            Self::Config => ::djg_l10n::t!("配置变更"),
            Self::System => ::djg_l10n::t!("系统事件"),
        }
    }
}

/// 一条运行审计记录。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AuditEntry {
    pub id: String,
    pub timestamp_ms: i64,
    pub kind: AuditKind,
    /// 来源或工具名（例如 `bash`、`read_file`、`mcp__...`、`config.toml`）。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub target: String,
    /// 简短摘要。
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub detail: String,
    pub detail_bytes: usize,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub detail_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub is_error: bool,
}

/// 当前生效的审计策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AuditPolicy {
    pub enabled: bool,
    pub max_entries: u32,
    pub max_age_days: u32,
    pub max_storage_mb: u32,
    pub max_body_kb: u32,
}

impl AuditPolicy {
    pub fn from_config(config: &ConfigStore) -> Self {
        let a = config.get().audit.clone();
        Self {
            enabled: a.enabled,
            max_entries: a.max_entries,
            max_age_days: a.max_age_days,
            max_storage_mb: a.max_storage_mb,
            max_body_kb: a.max_body_kb,
        }
    }

    pub fn max_body_bytes(self) -> Option<usize> {
        (self.max_body_kb > 0).then(|| (self.max_body_kb as usize).saturating_mul(1024))
    }

    pub fn max_storage_bytes(self) -> Option<u64> {
        (self.max_storage_mb > 0).then(|| u64::from(self.max_storage_mb).saturating_mul(1024 * 1024))
    }
}

static GLOBAL_AUDITLOG: OnceLock<Arc<AuditLog>> = OnceLock::new();

/// 进程级运行审计记录器。
pub struct AuditLog {
    config: Arc<ConfigStore>,
    file: PathBuf,
    write_lock: Mutex<()>,
    revision: AtomicU64,
    writes_since_prune: AtomicU64,
    pruning: AtomicBool,
}

impl AuditLog {
    pub fn new(config: Arc<ConfigStore>, paths: &AppPaths) -> Arc<Self> {
        Arc::new(Self {
            config,
            file: paths.audit_log_file(),
            write_lock: Mutex::new(()),
            revision: AtomicU64::new(0),
            writes_since_prune: AtomicU64::new(0),
            pruning: AtomicBool::new(false),
        })
    }

    pub fn install_global(self: &Arc<Self>) {
        let _ = GLOBAL_AUDITLOG.set(self.clone());
    }

    pub fn global() -> Option<Arc<AuditLog>> {
        GLOBAL_AUDITLOG.get().cloned()
    }

    pub fn file_path(&self) -> &Path {
        &self.file
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn policy(&self) -> AuditPolicy {
        AuditPolicy::from_config(&self.config)
    }

    pub fn is_enabled(&self) -> bool {
        self.policy().enabled
    }

    /// 写入一条审计事件（关闭时直接跳过，按配置自动截断 `detail`）。
    pub fn record(&self, mut entry: AuditEntry) {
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
        if !entry.detail.is_empty() {
            let (text, orig, trunc) = truncate_bytes(entry.detail.as_bytes(), policy.max_body_bytes());
            entry.detail = text;
            entry.detail_bytes = orig;
            entry.detail_truncated = trunc;
        }
        self.append_line(&entry, policy);
    }

    fn append_line(&self, entry: &AuditEntry, policy: AuditPolicy) {
        let Ok(line) = serde_json::to_string(entry) else {
            return;
        };
        let should_prune = {
            let _guard = self.write_lock.lock();
            if let Some(parent) = self.file.parent()
                && let Err(e) = ensure_private_dir(parent)
            {
                log::warn!("创建审计目录失败：{e}");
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
                log::warn!("打开审计记录文件失败：{}", self.file.display());
                return;
            };
            if let Err(e) = writeln!(f, "{line}") {
                log::warn!("写入审计记录失败：{e}");
                return;
            }
            let file_bytes = f.metadata().map(|m| m.len()).unwrap_or(0);
            self.revision.fetch_add(1, Ordering::Relaxed);
            let writes = self.writes_since_prune.fetch_add(1, Ordering::Relaxed) + 1;
            let over_storage = policy.max_storage_bytes().is_some_and(|cap| file_bytes > cap);
            over_storage || writes >= 50
        };

        if should_prune && !self.pruning.swap(true, Ordering::SeqCst) {
            self.writes_since_prune.store(0, Ordering::Relaxed);
            let _ = self.prune();
            self.pruning.store(false, Ordering::SeqCst);
        }
    }

    /// 读取最近的审计记录（最新在前）。
    pub fn load_recent(&self, limit: usize) -> Vec<AuditEntry> {
        let _guard = self.write_lock.lock();
        let Ok(file) = fs::File::open(&self.file) else {
            return Vec::new();
        };
        let reader = BufReader::new(file);
        let mut ring: VecDeque<AuditEntry> = if limit > 0 { VecDeque::with_capacity(limit) } else { VecDeque::new() };
        for line in reader.lines().map_while(Result::ok) {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<AuditEntry>(line) {
                if limit > 0 && ring.len() >= limit {
                    ring.pop_front();
                }
                ring.push_back(entry);
            }
        }
        ring.into_iter().rev().collect()
    }

    pub fn stats(&self) -> NetworkLogStats {
        let _guard = self.write_lock.lock();
        let Ok(file) = fs::File::open(&self.file) else {
            return NetworkLogStats::default();
        };
        let bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        let count = BufReader::new(file).lines().map_while(Result::ok).filter(|l| !l.trim().is_empty()).count();
        NetworkLogStats { count, bytes }
    }

    /// 按当前配置清理过期、超条数、超体积的记录。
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
        let mut kept: VecDeque<String> = VecDeque::new();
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
            kept.push_back(trimmed.to_string());
        }

        if let Some(max) = max_entries {
            while kept.len() > max {
                kept.pop_front();
            }
        }

        let mut total_bytes: u64 = kept.iter().map(|l| l.len() as u64 + 1).sum();
        if let Some(cap) = max_bytes {
            while total_bytes > cap && !kept.is_empty() {
                if let Some(old) = kept.pop_front() {
                    total_bytes = total_bytes.saturating_sub(old.len() as u64 + 1);
                }
            }
        }

        let removed = original_count.saturating_sub(kept.len());
        if removed == 0 {
            return Ok(PruneResult { removed_entries: 0, kept_entries: kept.len(), bytes_after: total_bytes });
        }

        let mut out = String::with_capacity(total_bytes as usize);
        for line in &kept {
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

/// 若全局审计记录器已启用，写入一条记录。
pub fn record_global(entry: AuditEntry) {
    if let Some(log) = AuditLog::global() {
        log.record(entry);
    }
}

/// 订阅引擎低频事件总线，把工具调用、审批决策、压缩、路由切换、提示和轮次结束写入审计日志。
pub fn spawn_recorder(harness: Harness, audit: Arc<AuditLog>) {
    let rx = harness.bus().subscribe_low_freq();
    harness.runtime().spawn(async move {
        while let Ok(event) = rx.recv().await {
            if !audit.is_enabled() {
                continue;
            }
            if let Some(entry) = from_harness_event(event) {
                audit.record(entry);
            }
        }
    });
}

fn from_harness_event(event: HarnessEvent) -> Option<AuditEntry> {
    let HarnessEvent::Session { session_id, event } = event else {
        return None;
    };
    let run_id = event.run_id.map(|id| id.to_string());
    let ts_ms = event.ts.timestamp_millis();
    match &event.kind {
        EventKind::ToolCall { name, arguments, summary, .. } => {
            let detail = serde_json::to_string_pretty(arguments).unwrap_or_else(|_| arguments.to_string());
            Some(AuditEntry {
                timestamp_ms: ts_ms,
                kind: AuditKind::ToolCall,
                target: name.clone(),
                summary: summary.clone(),
                session_id: Some(session_id),
                run_id,
                detail,
                ..Default::default()
            })
        }
        EventKind::ToolResult { name, content, is_error, duration_ms, .. } => Some(AuditEntry {
            timestamp_ms: ts_ms,
            kind: AuditKind::ToolResult,
            target: name.clone(),
            summary: if *is_error {
                ::djg_l10n::t!("{name} 失败 ({duration})"; name: name, duration: ::djg_l10n::units::duration_ms(*duration_ms))
            } else {
                ::djg_l10n::t!("{name} 完成 ({duration})"; name: name, duration: ::djg_l10n::units::duration_ms(*duration_ms))
            },
            session_id: Some(session_id),
            run_id,
            detail: content.clone(),
            duration_ms: Some(*duration_ms),
            is_error: *is_error,
            ..Default::default()
        }),
        EventKind::ApprovalResolved { summary, outcome, feedback, .. } => {
            let outcome_label = match outcome {
                ApprovalOutcome::AllowedOnce => ::djg_l10n::t!("允许本次"),
                ApprovalOutcome::AllowedSession => ::djg_l10n::t!("本会话允许"),
                ApprovalOutcome::AllowedAlways => ::djg_l10n::t!("始终允许"),
                ApprovalOutcome::Denied => ::djg_l10n::t!("已拒绝"),
            };
            Some(AuditEntry {
                timestamp_ms: ts_ms,
                kind: AuditKind::Permission,
                target: outcome_label.to_string(),
                summary: summary.clone(),
                session_id: Some(session_id),
                run_id,
                detail: feedback.clone().unwrap_or_default(),
                is_error: matches!(outcome, ApprovalOutcome::Denied),
                ..Default::default()
            })
        }
        EventKind::Compaction { summary, tokens_before, tokens_after, .. } => Some(AuditEntry {
            timestamp_ms: ts_ms,
            kind: AuditKind::System,
            target: "compaction".to_string(),
            summary: match tokens_after {
                Some(after) => {
                    ::djg_l10n::t!("上下文压缩：{tokens_before} → {after} tokens"; tokens_before: ::djg_l10n::units::tokens(*tokens_before), after: ::djg_l10n::units::tokens(*after))
                }
                None => {
                    ::djg_l10n::t!("上下文压缩：{tokens_before} tokens"; tokens_before: ::djg_l10n::units::tokens(*tokens_before))
                }
            },
            session_id: Some(session_id),
            run_id,
            detail: summary.clone(),
            ..Default::default()
        }),
        EventKind::SettingsChanged { model, reasoning_effort, permission_mode, sandbox_mode, tool_mode, route } => {
            let mut parts = Vec::new();
            if let Some(m) = model {
                parts.push(format!("model={}/{}", m.provider, m.model));
            }
            if let Some(r) = reasoning_effort {
                parts.push(format!("effort={r:?}"));
            }
            if let Some(p) = permission_mode {
                parts.push(format!("permission={p:?}"));
            }
            if let Some(s) = sandbox_mode {
                parts.push(format!("sandbox={s:?}"));
            }
            if let Some(t) = tool_mode {
                parts.push(format!("tools={}", t.as_str()));
            }
            let detail =
                route.as_ref().map(|rt| serde_json::to_string_pretty(rt).unwrap_or_default()).unwrap_or_default();
            Some(AuditEntry {
                timestamp_ms: ts_ms,
                kind: AuditKind::System,
                target: "settings_changed".to_string(),
                summary: parts.join(" · "),
                session_id: Some(session_id),
                run_id,
                detail,
                ..Default::default()
            })
        }
        EventKind::Notice { level, text } => Some(AuditEntry {
            timestamp_ms: ts_ms,
            kind: AuditKind::System,
            target: "notice".to_string(),
            summary: text.clone(),
            session_id: Some(session_id),
            run_id,
            is_error: matches!(level, NoticeLevel::Error),
            ..Default::default()
        }),
        EventKind::TurnFinished { status, message, failure } => Some(AuditEntry {
            timestamp_ms: ts_ms,
            kind: AuditKind::System,
            target: "turn_finished".to_string(),
            summary: ::djg_l10n::t!("轮次结束：{status}"; status: format!("{status:?}")),
            session_id: Some(session_id),
            run_id,
            detail: match failure {
                Some(f) => format!("{f:?}\n{message}"),
                None => message.clone(),
            },
            is_error: format!("{status:?}").eq_ignore_ascii_case("failed"),
            ..Default::default()
        }),
        EventKind::SleepStarted { raw, total_secs, .. } => Some(AuditEntry {
            timestamp_ms: ts_ms,
            kind: AuditKind::System,
            target: "sleep_started".to_string(),
            summary: if raw.is_empty() {
                ::djg_l10n::t!("开始延迟等待（{}）", ::djg_l10n::units::duration_secs(*total_secs))
            } else {
                ::djg_l10n::t!("开始延迟等待：{raw}"; raw: raw)
            },
            session_id: Some(session_id),
            run_id,
            ..Default::default()
        }),
        EventKind::SleepFinished { outcome, elapsed_secs, .. } => Some(AuditEntry {
            timestamp_ms: ts_ms,
            kind: AuditKind::System,
            target: "sleep_finished".to_string(),
            summary: ::djg_l10n::t!(
                "延迟等待结束（{outcome}，已等 {elapsed}）";
                outcome: format!("{outcome:?}"),
                elapsed: ::djg_l10n::units::duration_secs(*elapsed_secs)
            ),
            session_id: Some(session_id),
            run_id,
            ..Default::default()
        }),
        _ => None,
    }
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
            let p = std::env::temp_dir().join(format!("djg-auditlog-test-{}", Uuid::new_v4()));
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

    fn test_log(dir: &Path) -> (Arc<ConfigStore>, Arc<AuditLog>) {
        let paths = AppPaths::at(dir.to_path_buf());
        let config = ConfigStore::open(paths.clone());
        let log = AuditLog::new(config.clone(), &paths);
        (config, log)
    }

    #[test]
    fn 默认关闭时不记录审计事件() {
        let dir = TestDir::new();
        let (_config, log) = test_log(dir.path());
        assert!(!log.is_enabled());
        log.record(AuditEntry { kind: AuditKind::ToolCall, summary: "bash ls".into(), ..Default::default() });
        assert!(!log.file_path().exists());
    }

    #[test]
    fn 开启后记录并按上限截断和自动清理() {
        let dir = TestDir::new();
        let (config, log) = test_log(dir.path());
        config
            .update(|c| {
                c.audit.enabled = true;
                c.audit.max_entries = 2;
                c.audit.max_body_kb = 1;
            })
            .unwrap();

        let big = "x".repeat(2048);
        for i in 1..=3 {
            log.record(AuditEntry {
                id: format!("a-{i}"),
                timestamp_ms: now_ms() + i,
                kind: AuditKind::ToolCall,
                target: "bash".into(),
                summary: format!("cmd {i}"),
                detail: big.clone(),
                ..Default::default()
            });
        }
        let res = log.prune().unwrap();
        assert_eq!(res.kept_entries, 2);
        assert_eq!(res.removed_entries, 1);
        let rows = log.load_recent(10);
        assert_eq!(rows[0].id, "a-3");
        assert!(rows[0].detail_truncated);
        assert_eq!(rows[0].detail.len(), 1024);
        assert_eq!(rows[0].detail_bytes, 2048);
    }
}
