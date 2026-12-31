//! 诊断包导出：默认脱敏，包含版本、数据目录统计、配置结构（不含明文值）、运行状态与日志错误摘要。
//! 脱敏器全部为纯函数，不依赖正则 crate。

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::kit::{self, card, hint, note};
use crate::model::Model;
use crate::prelude::*;
use crate::theme::Tone;
use gpui_kit::component::scroll::ScrollableElement as _;

const MAX_LINE_CHARS: usize = 500;
const MAX_ERROR_LINES: usize = 50;
const LOG_TAIL_BYTES: u64 = 96 * 1024;

fn is_hex(b: u8) -> bool {
    b.is_ascii_hexdigit()
}

fn is_secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    matches!(
        k.as_str(),
        "api_key"
            | "apikey"
            | "api-key"
            | "api_secret"
            | "access_token"
            | "refresh_token"
            | "auth_token"
            | "token"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "credential"
            | "credentials"
            | "authorization"
            | "private_key"
            | "key"
    )
}

const SENSITIVE_INLINE_KEYS: [&str; 17] = [
    "api_key",
    "apikey",
    "api-key",
    "api_secret",
    "access_token",
    "refresh_token",
    "auth_token",
    "token",
    "secret",
    "client_secret",
    "password",
    "passwd",
    "credential",
    "authorization",
    "private_key",
    "credentials",
    "client-password",
];

fn matches_at_lower(bytes: &[u8], pos: usize, needle: &str) -> bool {
    let n = needle.as_bytes();
    pos + n.len() <= bytes.len() && bytes[pos..pos + n.len()].eq_ignore_ascii_case(n)
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn is_delim(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b']' | b',' | b';')
}

/// 把文本里的家目录前缀替换为 `~`，并兜底替换 `/Users/<用户>`、`/home/<用户>`、`C:\Users\<用户>`。
pub fn scrub_paths(input: &str, home_dirs: &[String]) -> String {
    let mut s = input.to_owned();
    for home in home_dirs {
        let home = home.trim_end_matches(['/', '\\']);
        if home.len() > 2 && home.contains(['/', '\\']) {
            s = s.replace(home, "~");
        }
    }
    // 通用兜底：把 /Users/<name>、/home/<name>、\Users\<name> 里的用户名部分去掉
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let prefix_len = if s[i..].starts_with("/Users/") {
            Some(7)
        } else if s[i..].starts_with("/home/") {
            Some(6)
        } else if s[i..].starts_with("\\Users\\") {
            Some(7)
        } else {
            None
        };
        if let Some(plen) = prefix_len {
            // 确认前一个字符不是路径的一部分（避免 /a/home/... 误判，/home 在开头或空白/引号后）
            let at_root = i == 0 || is_delim(bytes[i - 1]) || bytes[i - 1] == b'=' || bytes[i - 1] == b'(';
            if at_root {
                let name_start = i + plen;
                let mut end = name_start;
                while end < bytes.len() && !is_delim(bytes[end]) && bytes[end] != b'/' && bytes[end] != b'\\' {
                    end += 1;
                }
                if end > name_start {
                    out.push('~');
                    i = end;
                    continue;
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn redact_line(line: &str, home_dirs: &[String]) -> String {
    let scrubbed = scrub_paths(line, home_dirs);
    let bytes = scrubbed.as_bytes();
    let mut out = String::with_capacity(scrubbed.len());
    let mut i = 0usize;

    while i < bytes.len() {
        // 1. sk-... API Key
        if bytes[i..].starts_with(b"sk-") && (i == 0 || !is_word_byte(bytes[i - 1]) && bytes[i - 1] != b'-') {
            let mut end = i + 3;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end - i >= 8 {
                out.push_str("<redacted-api-key>");
                i = end;
                continue;
            }
        }

        // 2. Bearer <token>
        if matches_at_lower(bytes, i, "bearer") && (i == 0 || !is_word_byte(bytes[i - 1])) {
            let mut j = i + 6;
            while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            let token_start = j;
            while j < bytes.len()
                && !bytes[j].is_ascii_whitespace()
                && !matches!(bytes[j], b'"' | b'\'' | b',' | b';' | b')' | b']')
            {
                j += 1;
            }
            if j > token_start {
                out.push_str("Bearer <redacted>");
                i = j;
                continue;
            }
        }

        // 3. api_key = "..." / token: "..." 形式键值
        if i == 0 || !is_word_byte(bytes[i - 1]) {
            let mut matched_key_end = None;
            for key in SENSITIVE_INLINE_KEYS {
                if matches_at_lower(bytes, i, key) {
                    let kend = i + key.len();
                    if kend >= bytes.len() || !is_word_byte(bytes[kend]) && bytes[kend] != b'-' {
                        matched_key_end = Some(kend);
                        break;
                    }
                }
            }
            if let Some(kend) = matched_key_end {
                let mut j = kend;
                while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'=' || bytes[j] == b':') {
                    j += 1;
                    while j < bytes.len() && (bytes[j] == b' ' || bytes[j] == b'\t') {
                        j += 1;
                    }
                    if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                        let quote = bytes[j];
                        let quote_pos = j;
                        let mut close = j + 1;
                        while close < bytes.len() {
                            if bytes[close] == b'\\' {
                                close += 2;
                                continue;
                            }
                            if bytes[close] == quote {
                                break;
                            }
                            close += 1;
                        }
                        out.push_str(&scrubbed[i..=quote_pos]);
                        out.push_str("<redacted>");
                        if close < bytes.len() {
                            out.push(quote as char);
                        }
                        i = if close < bytes.len() { close + 1 } else { bytes.len() };
                        continue;
                    } else {
                        let val_start = j;
                        if matches_at_lower(bytes, val_start, "bearer") {
                            let mut k = val_start + 6;
                            while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
                                k += 1;
                            }
                            while k < bytes.len()
                                && !bytes[k].is_ascii_whitespace()
                                && !matches!(bytes[k], b'"' | b'\'' | b',' | b';' | b')' | b']')
                            {
                                k += 1;
                            }
                            out.push_str(&scrubbed[i..val_start]);
                            out.push_str("Bearer <redacted>");
                            i = k;
                            continue;
                        }
                        while j < bytes.len()
                            && !bytes[j].is_ascii_whitespace()
                            && !matches!(bytes[j], b',' | b'}' | b';' | b')' | b']')
                        {
                            j += 1;
                        }
                        if j > val_start {
                            out.push_str(&scrubbed[i..val_start]);
                            out.push_str("<redacted>");
                            i = j;
                            continue;
                        }
                    }
                }
            }
        }

        // 5. 邮箱
        if bytes[i].is_ascii_alphanumeric()
            && (i == 0
                || !matches!(bytes[i - 1], b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' | b'%' | b'+' | b'-'))
        {
            let mut at = i;
            while at < bytes.len()
                && (bytes[at].is_ascii_alphanumeric() || matches!(bytes[at], b'.' | b'_' | b'%' | b'+' | b'-'))
            {
                at += 1;
            }
            if at < bytes.len() && bytes[at] == b'@' {
                let domain_start = at + 1;
                let mut end = domain_start;
                while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'.' | b'-')) {
                    end += 1;
                }
                let domain = &scrubbed[domain_start..end];
                if domain.contains('.') && !domain.ends_with('.') && !domain.starts_with('.') {
                    out.push_str("<redacted-email>");
                    i = end;
                    continue;
                }
            }
        }

        // 4. 长 hex token（>= 32 位）
        if is_hex(bytes[i]) {
            let mut end = i;
            while end < bytes.len() && is_hex(bytes[end]) {
                end += 1;
            }
            if end - i >= 32 {
                out.push_str("<redacted-hex>");
                i = end;
                continue;
            }
            out.push_str(&scrubbed[i..end]);
            i = end;
            continue;
        }

        let ch = scrubbed[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    if out.chars().count() > MAX_LINE_CHARS {
        let cut: String = out.chars().take(MAX_LINE_CHARS).collect();
        format!("{cut}…")
    } else {
        out
    }
}

/// 多行文本整体脱敏：抹掉 API Key、Bearer token、键值秘密、邮箱、长 hex 与家目录路径，并截断超长行。
pub fn redact_text(input: &str, home_dirs: &[String]) -> String {
    let mut out = Vec::new();
    for line in input.split('\n') {
        out.push(redact_line(line, home_dirs));
    }
    out.join("\n")
}

/// 配置结构：只保留键层级、类型与字符串长度；敏感键整值标记 `"<redacted>"`，任何字符串都不导出明文。
pub fn config_structure(value: &Value) -> Value {
    config_structure_with_key(value, None)
}

fn config_structure_with_key(value: &Value, key: Option<&str>) -> Value {
    if key.is_some_and(is_secret_key) {
        return Value::String("<redacted>".to_owned());
    }
    match value {
        Value::Null => json!({ "type": "null" }),
        Value::Bool(_) => json!({ "type": "bool" }),
        Value::Number(_) => json!({ "type": "number" }),
        Value::String(s) => json!({ "type": "string", "chars": s.chars().count() }),
        Value::Array(items) => json!({
            "type": "array",
            "len": items.len(),
            "items": items.first().map(|v| config_structure_with_key(v, None)).unwrap_or(Value::Null),
        }),
        Value::Object(map) => {
            let out: Map<String, Value> =
                map.iter().map(|(k, v)| (k.clone(), config_structure_with_key(v, Some(k)))).collect();
            Value::Object(out)
        }
    }
}

/// 从日志末尾内容里挑出 ERROR/WARN/error 行最后 50 行，逐行脱敏后返回。
pub fn extract_error_lines(log_tail: &str, home_dirs: &[String]) -> Vec<String> {
    let matched: Vec<&str> =
        log_tail.lines().filter(|l| l.contains("ERROR") || l.contains("WARN") || l.contains("error")).collect();
    let start = matched.len().saturating_sub(MAX_ERROR_LINES);
    matched[start..].iter().map(|line| redact_text(line, home_dirs)).collect()
}

fn walk_stats(root: &Path) -> (u64, u64, BTreeMap<String, (u64, u64)>) {
    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut top: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut stack = vec![(root.to_path_buf(), None::<String>, 0usize)];
    while let Some((dir, bucket, depth)) = stack.pop() {
        if depth > 8 || files > 100_000 {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_symlink() {
                continue;
            }
            let b = bucket.clone().or_else(|| path.file_name().map(|n| n.to_string_lossy().into_owned()));
            if ft.is_dir() {
                stack.push((path, b, depth + 1));
            } else if ft.is_file() {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                files += 1;
                bytes += size;
                if let Some(name) = &b {
                    let slot = top.entry(name.clone()).or_insert((0, 0));
                    slot.0 += 1;
                    slot.1 += size;
                }
            }
        }
    }
    (files, bytes, top)
}

fn read_log_tail(path: &Path, max_bytes: u64) -> String {
    let Ok(mut file) = std::fs::File::open(path) else { return String::new() };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max_bytes {
        let _ = file.seek(SeekFrom::End(-(max_bytes as i64)));
    }
    let mut buf = Vec::with_capacity(max_bytes.min(len) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

#[derive(Clone, Debug)]
pub struct DiagnosticsBundle {
    pub json: String,
    pub file_count: u64,
    pub total_bytes: u64,
    pub session_total: usize,
    pub active_sessions: usize,
    pub paused_sessions: usize,
    pub queued_sessions: usize,
    pub error_lines: usize,
}

pub fn collect_diagnostics(core: &djg_plugins::App) -> std::io::Result<DiagnosticsBundle> {
    let home = dirs::home_dir();
    let mut home_dirs = vec![core.paths.home.to_string_lossy().into_owned()];
    if let Some(h) = &home {
        home_dirs.push(h.to_string_lossy().into_owned());
    }

    let (file_count, total_bytes, top_stats) = walk_stats(&core.paths.home);
    let top_json: Map<String, Value> =
        top_stats.into_iter().map(|(name, (n, b))| (name, json!({ "files": n, "bytes": b }))).collect();

    let config_value = serde_json::to_value(core.config.get().as_ref()).unwrap_or(Value::Null);
    let config_shape = config_structure(&config_value);

    let harness = &core.harness;
    let sessions = harness.list_sessions();
    let session_total = sessions.len();
    let active_sessions = sessions.iter().filter(|m| harness.agent_status(&m.id).is_busy()).count();
    let paused_sessions = sessions.iter().filter(|m| harness.queue_paused(&m.id)).count();
    let queued_sessions =
        sessions.iter().filter(|m| !m.pending_inputs.is_empty() || !harness.queued_messages(&m.id).is_empty()).count();

    let mut all_runs = Vec::new();
    let mut seen = HashSet::new();
    for task in core.schedules.list() {
        for run in task.recent_runs.iter().chain(&task.last_run) {
            let key = run.id.clone().unwrap_or_else(|| format!("{}:{}", run.session_id, run.at));
            if seen.insert(key) {
                all_runs.push(run.clone());
            }
        }
    }
    all_runs.sort_by_key(|r| std::cmp::Reverse(r.at));

    let grade_ix = |g: djg_core::VerificationGrade| match g {
        djg_core::VerificationGrade::Passed => 0,
        djg_core::VerificationGrade::Failed => 1,
        djg_core::VerificationGrade::Unverified => 2,
        djg_core::VerificationGrade::NeedsReview => 3,
    };
    let mut dist = [0u64; 4];
    for run in all_runs.iter().take(100) {
        let grade = harness.task_run_verification_grade(run).unwrap_or(djg_core::VerificationGrade::Unverified);
        dist[grade_ix(grade)] += 1;
    }
    let recent: Vec<Value> = all_runs
        .iter()
        .take(20)
        .map(|run| {
            let grade = harness.task_run_verification_grade(run).unwrap_or(djg_core::VerificationGrade::Unverified);
            json!({
                "at_ms": run.at,
                "status": run.status,
                "grade": grade,
                "has_session": !run.session_id.is_empty(),
            })
        })
        .collect();

    let log_tail = read_log_tail(&core.paths.logs_dir().join("dajieguo.log"), LOG_TAIL_BYTES);
    let errors = extract_error_lines(&log_tail, &home_dirs);
    let error_count = errors.len();

    let data_dir_display = redact_text(&core.paths.home.to_string_lossy(), &home_dirs);
    let bundle = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "redacted_by_default": true,
        "data_dir": {
            "path": data_dir_display,
            "files": file_count,
            "total_bytes": total_bytes,
            "top_level": Value::Object(top_json),
        },
        "config_structure": config_shape,
        "runtime": {
            "sessions_total": session_total,
            "sessions_active": active_sessions,
            "sessions_queue_paused": paused_sessions,
            "sessions_with_queued_messages": queued_sessions,
            "recent_runs_grade_distribution_100": {
                "passed": dist[0],
                "failed": dist[1],
                "unverified": dist[2],
                "needs_review": dist[3],
            },
            "recent_runs": recent,
        },
        "error_summary": errors,
    });
    let text = serde_json::to_string_pretty(&bundle).map_err(std::io::Error::other)?;
    Ok(DiagnosticsBundle {
        json: text,
        file_count,
        total_bytes,
        session_total,
        active_sessions,
        paused_sessions,
        queued_sessions,
        error_lines: error_count,
    })
}

pub fn open_export(model: Entity<Model>, window: &mut Window, cx: &mut App) {
    let view = cx.new(|cx| DiagnosticsDialog::new(model, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let view = view.clone();
        dialog
            .title(kit::dialog_title(::djg_l10n::t!("导出诊断包（默认脱敏）")))
            .w(px(820.))
            .h(px(680.))
            .p_0()
            .content(move |content, _, _| content.h_full().child(view.clone()))
    });
}

struct DiagnosticsDialog {
    bundle: Option<Result<DiagnosticsBundle, String>>,
    exporting: bool,
}

impl DiagnosticsDialog {
    fn new(model: Entity<Model>, cx: &mut Context<Self>) -> Self {
        let core = model.read(cx).core.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { collect_diagnostics(&core).map_err(|e| e.to_string()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.bundle = Some(result);
                cx.notify();
            });
        })
        .detach();
        Self { bundle: None, exporting: false }
    }

    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Ok(bundle)) = &self.bundle else { return };
        let text = bundle.json.clone();
        let dir = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let picked = cx.prompt_for_new_path(&dir, Some("dajieguo-diagnostics.json"));
        let handle = window.window_handle();
        self.exporting = true;
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(file))) = picked.await {
                let save = cx.background_executor().spawn(async move { std::fs::write(&file, text.as_bytes()) }).await;
                let _ = handle.update(cx, |_, window, cx| match save {
                    Ok(()) => kit::ok(window, cx, ::djg_l10n::t!("诊断包已导出（已默认脱敏）")),
                    Err(e) => kit::fail(window, cx, e.to_string()),
                });
            }
            let _ = this.update(cx, |this, cx| {
                this.exporting = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for DiagnosticsDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let this = cx.entity();
        let body: AnyElement = match &self.bundle {
            None => v_flex().p_8().child(hint(::djg_l10n::t!("正在后台整理并脱敏诊断信息…"), cx)).into_any_element(),
            Some(Err(e)) => {
                v_flex().p_4().child(hint(::djg_l10n::t!("整理诊断包失败：{e}"; e: e.as_str()), cx)).into_any_element()
            }
            Some(Ok(b)) => {
                let facts = [
                    (::djg_l10n::t!("数据目录文件"), format!("{} · {}", b.file_count, kit::file_size(b.total_bytes))),
                    (
                        ::djg_l10n::t!("会话统计"),
                        ::djg_l10n::t!(
                            "共 {total} 个（活动 {active}、暂停队列 {paused}、有排队消息 {queued}）"
                            ; total: b.session_total, active: b.active_sessions, paused: b.paused_sessions, queued: b.queued_sessions
                        ),
                    ),
                    (::djg_l10n::t!("错误摘要"), ::djg_l10n::t!("已脱敏的日志错误/警告 {n} 行"; n: b.error_lines)),
                ];
                let preview: String = b.json.chars().take(12000).collect();
                v_flex()
                    .gap_3()
                    .child(
                        card(cx)
                            .gap_1p5()
                            .children(facts.into_iter().map(|(k, v)| {
                                h_flex()
                                    .gap_3()
                                    .items_center()
                                    .justify_between()
                                    .child(div().text_sm().text_color(theme.muted_foreground).child(k))
                                    .child(div().text_sm().child(v))
                                    .into_any_element()
                            }))
                            .child(h_flex().gap_2().items_center().pt_1().child(kit::tag(
                                Tone::Good,
                                ::djg_l10n::t!("已默认脱敏"),
                                cx,
                            ))),
                    )
                    .child(note(::djg_l10n::t!("预览前 12000 字符（导出文件包含全部内容，不含会话正文）"), cx))
                    .child(
                        div()
                            .p_3()
                            .rounded(px(8.))
                            .bg(theme.muted.opacity(0.4))
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .child(preview),
                    )
                    .into_any_element()
            }
        };

        let can_export = matches!(self.bundle, Some(Ok(_))) && !self.exporting;
        v_flex()
            .size_full()
            .child(
                div()
                    .px_4()
                    .pt_3()
                    .pb_2()
                    .child(
                        kit::note(
                            ::djg_l10n::t!("导出前已默认脱敏：配置只保留键结构与类型（不导出字符串明文值），秘密字段一律标记 <redacted>，密钥、Token、邮箱、长 hex 与家目录路径均已抹除。"),
                            cx,
                        ),
                    ),
            )
            .child(div().flex_1().min_h_0().overflow_y_scrollbar().px_4().pb_3().child(body))
            .child(
                h_flex()
                    .p_4()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("diag-cancel")
                            .label(::djg_l10n::t!("关闭"))
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("diag-save")
                            .primary()
                            .label(::djg_l10n::t!("导出 JSON…"))
                            .disabled(!can_export)
                            .on_click({
                                let this = this.clone();
                                move |_, window, cx| this.update(cx, |this, cx| this.export(window, cx))
                            }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ERROR_LINES, MAX_LINE_CHARS, config_structure, extract_error_lines, redact_text};
    use serde_json::{Value, json};

    #[test]
    fn 脱敏器抹掉密钥令牌邮箱与家目录但保留错误码() {
        let homes = vec!["/Users/realuser".to_owned(), "/Users/realuser/.dajieguo".to_owned()];
        let raw = concat!(
            "[ERROR] http status 401 EACCES exit code 17 auth failed: ",
            "key=sk-ant-secret123456 ",
            "Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.sigpart ",
            "api_key = \"abc-secret-value-999\" ",
            "token: \"tok_live_abcdef123\" ",
            "contact me at foo.bar+test@example.com ",
            "digest 0123456789abcdef0123456789abcdef01234567 ",
            "open /Users/realuser/Documents/project/src/main.rs and /Users/otherperson/.dajieguo/sessions/a.jsonl"
        );
        let redacted = redact_text(raw, &homes);
        for secret in [
            "sk-ant-secret123456",
            "secret123456",
            "eyJhbGciOi",
            "sigpart",
            "abc-secret-value-999",
            "tok_live_abcdef123",
            "foo.bar+test@example.com",
            "0123456789abcdef0123456789abcdef",
            "/Users/realuser",
            "/Users/otherperson",
            "realuser",
            "otherperson",
        ] {
            assert!(!redacted.contains(secret), "leaked {secret} in {redacted}");
        }
        for keep in ["401", "EACCES", "17", "http status"] {
            assert!(redacted.contains(keep), "lost readable error info {keep}: {redacted}");
        }
        assert!(redacted.contains("~"), "home path should become tilde: {redacted}");
    }

    #[test]
    fn 配置结构只留类型长度并整体打码敏感字段() {
        let cfg = json!({
            "providers": [{ "api_key": "sk-live-supersecret", "base_url": "https://private.internal.example/v1" }],
            "password": "hunter2",
            "nested": { "access_token": "tok-secret-123", "port": 8080, "enabled": true }
        });
        let shape = config_structure(&cfg);
        let text = serde_json::to_string(&shape).unwrap();
        for secret in ["sk-live-supersecret", "hunter2", "tok-secret-123", "private.internal.example"] {
            assert!(!text.contains(secret), "config leaked {secret}: {text}");
        }
        assert_eq!(shape["password"], Value::String("<redacted>".to_owned()));
        assert_eq!(shape["nested"]["access_token"], Value::String("<redacted>".to_owned()));
        assert_eq!(shape["nested"]["port"], json!({ "type": "number" }));
        assert_eq!(
            shape["providers"]["items"]["base_url"]["chars"],
            "https://private.internal.example/v1".chars().count()
        );
    }

    #[test]
    fn 错误摘要只取最后50行且先脱敏() {
        let mut log = String::new();
        for i in 0..60 {
            log.push_str(&format!("[INFO] ok {i}\n[ERROR] code E{i} sk-ant-secret123456 /Users/alice/file.rs\n"));
        }
        let lines = extract_error_lines(&log, &["/Users/alice".into()]);
        assert_eq!(lines.len(), MAX_ERROR_LINES);
        let joined = lines.join("\n");
        assert!(joined.contains("E59") && joined.contains("E10"));
        assert!(!joined.contains("E9]") && !joined.contains("E0]"));
        assert!(!joined.contains("sk-ant") && !joined.contains("alice") && !joined.contains("[INFO]"));
    }

    #[test]
    fn 超长行被截断() {
        let long = format!("ERROR {}", "x".repeat(2000));
        let out = redact_text(&long, &[]);
        assert_eq!(out.chars().count(), MAX_LINE_CHARS + 1);
        assert!(out.ends_with('…'));
    }
}
