use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use djg_plugins::storage::{DiagnosticCategory, SessionUsage, StorageDiagnostics};
use djg_plugins::workbench::TableSpaceUsage;

pub const MB_BYTES: u64 = 1024 * 1024;
pub const MAX_SAFE_MB: u64 = (i64::MAX as u64) / MB_BYTES;

pub fn parse_mb_bytes(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(::djg_l10n::t!("请输入非负整数 MB，0 表示关闭或不限").to_string());
    }
    if !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err(::djg_l10n::t!("只接受非负整数 MB（不支持小数或符号），0 表示关闭或不限").to_string());
    }
    match trimmed.parse::<u64>() {
        Ok(0) => Ok(0),
        Ok(mb) if mb <= MAX_SAFE_MB => Ok(mb * MB_BYTES),
        Ok(_) => Err(::djg_l10n::t!("数值过大，请输入不超过 {max} 的整数 MB"; max: MAX_SAFE_MB)),
        Err(_) => Err(::djg_l10n::t!("只接受非负整数 MB（不支持小数或符号），0 表示关闭或不限").to_string()),
    }
}

pub fn bytes_to_mb_text(bytes: u64) -> String {
    let mb = bytes.saturating_add(MB_BYTES / 2) / MB_BYTES;
    mb.to_string()
}

pub fn skip_code_label(code: &str) -> &'static str {
    match code {
        "recovered_files" => ::djg_l10n::t!("含用户恢复文件已跳过"),
        "never_auto_clean" => ::djg_l10n::t!("永不自动清理"),
        "protected_session" | "busy_or_active" => ::djg_l10n::t!("受保护或使用中"),
        "session_changed" => ::djg_l10n::t!("会话已变化"),
        _ => ::djg_l10n::t!("其他原因"),
    }
}

pub fn aggregate_counts<'a>(items: impl Iterator<Item = (&'a str, usize)>) -> Vec<(&'static str, usize)> {
    let mut map = BTreeMap::<&'static str, usize>::new();
    for (code, count) in items {
        *map.entry(skip_code_label(code)).or_insert(0) += count;
    }
    let mut out: Vec<_> = map.into_iter().collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    out
}

pub fn history_category_label(code: &str) -> String {
    match code {
        "archived_sessions" => ::djg_l10n::t!("归档会话").to_string(),
        "screenshots" => ::djg_l10n::t!("截图").to_string(),
        "outputs" => ::djg_l10n::t!("完整工具输出").to_string(),
        "checkpoints" => ::djg_l10n::t!("恢复版本").to_string(),
        "logs" => ::djg_l10n::t!("轮换日志").to_string(),
        other => other.to_string(),
    }
}

pub fn stale_code_label(code: &str) -> &'static str {
    match code {
        "expired" => ::djg_l10n::t!("预览已过期"),
        "root_replaced" => ::djg_l10n::t!("数据目录已替换"),
        "mass_invalidated" => ::djg_l10n::t!("多数候选文件已变化"),
        _ => ::djg_l10n::t!("预览条件已变化"),
    }
}

pub fn stale_code_from_message(message: &str) -> Option<&'static str> {
    // l10n:ignore —— 匹配后端 StalePlanError 的 Display 文案里的括号错误码（兼容中英文括号）
    let markers = [
        ("(expired)", "expired"),
        ("（expired）", "expired"),
        ("(root_replaced)", "root_replaced"),
        ("（root_replaced）", "root_replaced"),
        ("(mass_invalidated)", "mass_invalidated"),
        ("（mass_invalidated）", "mass_invalidated"),
    ];
    markers.into_iter().find(|(mark, _)| message.contains(mark)).map(|(_, code)| code)
}

pub fn filter_sessions<'a>(sessions: &[&'a SessionUsage], query: &str) -> Vec<&'a SessionUsage> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return sessions.to_vec();
    }
    sessions
        .iter()
        .copied()
        .filter(|u| u.title.to_lowercase().contains(&q) || u.id.to_lowercase().contains(&q))
        .collect()
}

pub fn preview_ttl_text(expires_at: Option<SystemTime>, now: SystemTime) -> Option<String> {
    let expires = expires_at?;
    if now >= expires {
        return Some(::djg_l10n::t!("预览已过期，请重新扫描后再执行").to_string());
    }
    let secs = expires.duration_since(now).map(|d| d.as_secs()).unwrap_or(0);
    if secs < 60 {
        return Some(::djg_l10n::t!("预览即将过期，请尽快执行").to_string());
    }
    Some(::djg_l10n::t!("预览剩余有效期约 {mins} 分钟"; mins: secs.div_ceil(60)))
}

pub fn short_path_label(path: &Path) -> String {
    let parts: Vec<_> = path.components().rev().take(2).map(|c| c.as_os_str().to_string_lossy()).collect();
    if parts.is_empty() {
        return path.display().to_string();
    }
    parts.into_iter().rev().collect::<Vec<_>>().join("/")
}

pub fn recovered_save_dir(default_root: &Path, session_id: &str, preserved: &[PathBuf]) -> PathBuf {
    if let Some(first) = preserved.first().and_then(|p| p.parent()) {
        if preserved.iter().all(|p| p.parent() == Some(first)) {
            return first.to_path_buf();
        }
        return default_root.to_path_buf();
    }
    default_root.join(session_id)
}

pub fn diagnostic_group_stats(report: &StorageDiagnostics, category: DiagnosticCategory) -> (usize, usize, u64) {
    let mut total = 0;
    let mut safe_count = 0;
    let mut safe_bytes = 0u64;
    for item in report.by_category(category) {
        total += 1;
        if item.safe_to_clean {
            safe_count += 1;
            safe_bytes = safe_bytes.saturating_add(item.bytes);
        }
    }
    (total, safe_count, safe_bytes)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthLevel {
    Ok,
    Warn,
    Bad,
}

pub fn config_health_items(
    config_error: Option<&str>,
    model_count: usize,
    write_error: Option<&str>,
) -> Vec<(HealthLevel, String, Option<String>)> {
    let config_item = match config_error {
        Some(err) => (HealthLevel::Bad, ::djg_l10n::t!("配置文件解析异常").to_string(), Some(err.to_string())),
        None => (HealthLevel::Ok, ::djg_l10n::t!("配置可正常加载解析").to_string(), None),
    };
    let model_item = if model_count == 0 {
        (
            HealthLevel::Warn,
            ::djg_l10n::t!("未配置可用模型").to_string(),
            Some(::djg_l10n::t!("模型列表为空，请到模型设置添加服务商或模型").to_string()),
        )
    } else {
        (HealthLevel::Ok, ::djg_l10n::t!("已配置 {count} 个可用模型"; count: model_count), None)
    };
    let write_item = match write_error {
        Some(err) => (HealthLevel::Bad, ::djg_l10n::t!("数据目录写入探测失败").to_string(), Some(err.to_string())),
        None => (HealthLevel::Ok, ::djg_l10n::t!("数据目录可正常写入").to_string(), None),
    };
    vec![config_item, model_item, write_item]
}

pub fn top_table_usage(tables: &[TableSpaceUsage], limit: usize) -> Vec<(String, String, u64)> {
    let mut sorted: Vec<_> = tables.iter().collect();
    sorted.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    sorted.into_iter().take(limit).map(|t| (t.name.clone(), t.kind.clone(), t.bytes)).collect()
}

#[cfg(test)]
mod tests {
    use std::time::UNIX_EPOCH;

    use super::*;
    use djg_plugins::storage::DiagnosticItem;

    #[test]
    fn mb_input_parsing_validates_integers_and_bounds() {
        assert_eq!(parse_mb_bytes("0").unwrap(), 0);
        assert_eq!(parse_mb_bytes(" 512 ").unwrap(), 512 * MB_BYTES);
        assert_eq!(bytes_to_mb_text(0), "0");
        assert_eq!(bytes_to_mb_text(3 * MB_BYTES), "3");
        assert!(parse_mb_bytes("").is_err());
        assert!(parse_mb_bytes("-1").is_err());
        assert!(parse_mb_bytes("+5").is_err());
        assert!(parse_mb_bytes("1.5").is_err());
        assert!(parse_mb_bytes("abc").is_err());
        assert!(parse_mb_bytes(&format!("{}", MAX_SAFE_MB + 1)).is_err());
        assert!(parse_mb_bytes(&MAX_SAFE_MB.to_string()).is_ok());
    }

    #[test]
    fn skip_codes_map_to_localized_labels_and_aggregate() {
        let codes = [
            "protected_session",
            "busy_or_active",
            "recovered_files",
            "never_auto_clean",
            "session_changed",
            "mystery",
        ];
        let agg = aggregate_counts(codes.into_iter().map(|code| (code, 1)));
        let map: BTreeMap<_, _> = agg.into_iter().collect();
        assert_eq!(map.get(skip_code_label("protected_session")), Some(&2));
        assert_eq!(map.get(skip_code_label("never_auto_clean")), Some(&1));
        assert_eq!(map.len(), 5);
    }

    #[test]
    fn stale_message_fallback_extracts_codes() {
        assert_eq!(stale_code_from_message("清理预览已失效（expired）：超时"), Some("expired"));
        assert_eq!(stale_code_from_message("清理预览已失效（mass_invalidated）：变了"), Some("mass_invalidated"));
        assert_eq!(
            stale_code_from_message("Cleanup preview is no longer valid (root_replaced): changed"),
            Some("root_replaced")
        );
        assert_eq!(stale_code_from_message("磁盘写入失败"), None);
        assert_eq!(history_category_label("screenshots"), ::djg_l10n::t!("截图"));
        assert_eq!(history_category_label("unknown"), "unknown");
    }

    #[test]
    fn session_filter_matches_title_or_id_case_insensitively() {
        let a = SessionUsage { id: "abc-123".into(), title: "Rust 编译优化".into(), ..Default::default() };
        let b = SessionUsage { id: "def-456".into(), title: "Cooking".into(), ..Default::default() };
        let list = vec![&a, &b];
        assert_eq!(filter_sessions(&list, "").len(), 2);
        assert_eq!(filter_sessions(&list, "rust").len(), 1);
        assert_eq!(filter_sessions(&list, "DEF-4")[0].id, "def-456");
        assert!(filter_sessions(&list, "zzz").is_empty());
    }

    #[test]
    fn ttl_and_path_helpers_format_expected_values() {
        let now = UNIX_EPOCH + std::time::Duration::from_secs(1000);
        assert_eq!(preview_ttl_text(None, now), None);
        assert!(preview_ttl_text(Some(now - std::time::Duration::from_secs(1)), now).is_some());
        let ttl = preview_ttl_text(Some(now + std::time::Duration::from_secs(300)), now).unwrap();
        assert!(ttl.contains('5'));
        assert_eq!(short_path_label(Path::new("/data/sessions/abc.artifacts/foo.tmp")), "abc.artifacts/foo.tmp");

        let root = Path::new("/data/recovered");
        let preserved = vec![PathBuf::from("/data/recovered/s1/a"), PathBuf::from("/data/recovered/s1/b")];
        assert_eq!(recovered_save_dir(root, "s1", &preserved), PathBuf::from("/data/recovered/s1"));
        assert_eq!(recovered_save_dir(root, "s1", &[]), PathBuf::from("/data/recovered/s1"));
    }

    #[test]
    fn diagnostic_group_and_config_health_and_top_tables() {
        let mut report = StorageDiagnostics::default();
        report.items.push(DiagnosticItem {
            category: DiagnosticCategory::TempLeftovers,
            path: PathBuf::from("/tmp/a.tmp"),
            reason: String::new(),
            bytes: 10,
            safe_to_clean: true,
            session_id: None,
        });
        report.items.push(DiagnosticItem {
            category: DiagnosticCategory::TempLeftovers,
            path: PathBuf::from("/tmp/b.tmp"),
            reason: String::new(),
            bytes: 20,
            safe_to_clean: false,
            session_id: None,
        });
        assert_eq!(diagnostic_group_stats(&report, DiagnosticCategory::TempLeftovers), (2, 1, 10));
        assert_eq!(diagnostic_group_stats(&report, DiagnosticCategory::CorruptedMetadata), (0, 0, 0));

        let items = config_health_items(None, 2, None);
        assert!(items.iter().all(|(level, _, _)| *level == HealthLevel::Ok));
        let bad = config_health_items(Some("bad toml"), 0, Some("readonly"));
        assert_eq!(bad[0].0, HealthLevel::Bad);
        assert_eq!(bad[1].0, HealthLevel::Warn);
        assert_eq!(bad[2].0, HealthLevel::Bad);

        let tables = vec![
            TableSpaceUsage { name: "t1".into(), kind: "table".into(), bytes: 10 },
            TableSpaceUsage { name: "i1".into(), kind: "index".into(), bytes: 50 },
            TableSpaceUsage { name: "t2".into(), kind: "table".into(), bytes: 30 },
        ];
        let top = top_table_usage(&tables, 2);
        assert_eq!(top[0].0, "i1");
        assert_eq!(top[1].0, "t2");
    }
}
