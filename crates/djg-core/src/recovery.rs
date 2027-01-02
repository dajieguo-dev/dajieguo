//! 工具写入的写前意图（write-ahead intent）与中断后的安全恢复核对。
//!
//! 核心只记录预期写入后的文件内容摘要，不在恢复时重新执行工具副作用：
//! - 已有完成回执：直接复用回执，关闭意图；
//! - 磁盘与预期写入后内容一致：补写确认回执，不重写文件；
//! - 磁盘不一致、文件不存在或无法预知结果：以 `outcome_unknown` 结束并明确提示；
//! - 授权/权限版本失效：拒绝恢复执行，不触碰目标文件。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::EventKind;
use crate::evidence::write_json_atomic;
use crate::schedule::RunStatus;
use crate::settings::PermissionMode;
use crate::{Harness, Session, ToolKind};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteExpectation {
    pub sha256: String,
    pub len: u64,
}

impl WriteExpectation {
    pub fn for_bytes(bytes: &[u8]) -> Self {
        Self { sha256: crate::sha256_hex(bytes), len: bytes.len() as u64 }
    }

    pub fn matches_disk(&self, path: &Path) -> bool {
        match std::fs::read(path) {
            Ok(bytes) => bytes.len() as u64 == self.len && crate::sha256_hex(&bytes) == self.sha256,
            Err(_) => false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WriteIntentRecord {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<uuid::Uuid>,
    pub call_id: String,
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<WriteExpectation>,
    #[serde(default)]
    pub policy_revision: u64,
    #[serde(default)]
    pub permission_mode: PermissionMode,
    pub created_at_ms: i64,
    #[serde(default)]
    pub closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolution: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    ConfirmedFromDisk,
    OutcomeUnknown,
    AlreadyRecorded,
    PermissionRejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolRecoveryOutcome {
    pub call_id: String,
    pub tool: String,
    pub action: RecoveryAction,
    pub message: String,
}

pub fn intent_dir(artifact_dir: &Path) -> PathBuf {
    artifact_dir.join("tool-intents")
}

fn intent_path(artifact_dir: &Path, call_id: &str) -> PathBuf {
    let name = crate::sha256_hex(call_id.as_bytes());
    intent_dir(artifact_dir).join(format!("{name}.json"))
}

/// 计算 `write` / `edit` 调用预期写入后的文件内容摘要。
/// 其他写工具或非幂等命令返回 `None` 预期，恢复时只做「结果未知」收尾而不重跑。
pub fn expected_file_change(
    tool: &str,
    args: &Value,
    workspace: &Path,
    intent_paths: &[PathBuf],
) -> (Option<PathBuf>, Option<WriteExpectation>) {
    let path = intent_paths
        .first()
        .cloned()
        .or_else(|| args.get("path").and_then(Value::as_str).map(|raw| crate::tool::resolve_path(workspace, raw)));
    let Some(path) = path else { return (None, None) };
    match tool {
        "write" => {
            let content = args.get("content").and_then(Value::as_str).map(str::as_bytes);
            let expected = content.map(WriteExpectation::for_bytes);
            (Some(path), expected)
        }
        "edit" => {
            let expected = (|| {
                let text = std::fs::read_to_string(&path).ok()?;
                let old = args.get("old_string")?.as_str()?;
                let new = args.get("new_string")?.as_str()?;
                let replace_all = args.get("replace_all").and_then(Value::as_bool).unwrap_or(false);
                let crlf = text.contains("\r\n");
                let (old_n, new_n) = if crlf {
                    (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
                } else {
                    (old.into(), new.into())
                };
                let count = text.matches(&old_n).count();
                if count == 0 || (count > 1 && !replace_all) {
                    return None;
                }
                let updated = if replace_all { text.replace(&old_n, &new_n) } else { text.replacen(&old_n, &new_n, 1) };
                Some(WriteExpectation::for_bytes(updated.as_bytes()))
            })();
            (Some(path), expected)
        }
        _ => (Some(path), None),
    }
}

pub fn begin_write_intent(artifact_dir: &Path, record: &WriteIntentRecord) -> io::Result<PathBuf> {
    let path = intent_path(artifact_dir, &record.call_id);
    write_json_atomic(&path, record)?;
    Ok(path)
}

pub fn close_write_intent(artifact_dir: &Path, call_id: &str, resolution: &str) -> io::Result<()> {
    let path = intent_path(artifact_dir, call_id);
    let Ok(bytes) = std::fs::read(&path) else { return Ok(()) };
    let mut record: WriteIntentRecord = serde_json::from_slice(&bytes)?;
    record.closed = true;
    record.resolution = Some(resolution.to_owned());
    write_json_atomic(&path, &record)
}

pub fn load_write_intent(artifact_dir: &Path, call_id: &str) -> io::Result<Option<WriteIntentRecord>> {
    let path = intent_path(artifact_dir, call_id);
    match std::fs::read(&path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl Harness {
    /// 恢复当前会话中断遗留的未回执写入意图。默认要求权限版本与权限模式未变化。
    pub fn recover_interrupted_tools(
        &self,
        session_id: &str,
        run_id: Option<uuid::Uuid>,
    ) -> crate::Result<Vec<ToolRecoveryOutcome>> {
        let session = self.session(session_id)?;
        let root = session.meta().root_id();
        let current_policy = self.policy_revision(&root);
        let current_mode = session.meta().permission_mode;
        Ok(recover_interrupted_tools(&session, run_id, move |intent| {
            intent.policy_revision == current_policy && intent.permission_mode == current_mode
        })?)
    }
}

/// 扫描未关闭的写前意图并核对实际磁盘状态；`authorize` 返回 false 表示授权已失效，直接拒绝恢复。
pub fn recover_interrupted_tools(
    session: &Arc<Session>,
    run_id: Option<uuid::Uuid>,
    authorize: impl Fn(&WriteIntentRecord) -> bool,
) -> io::Result<Vec<ToolRecoveryOutcome>> {
    let dir = intent_dir(&session.artifact_dir());
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .collect();
    paths.sort();

    let mut results = Vec::new();
    for path in paths {
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let Ok(record) = serde_json::from_slice::<WriteIntentRecord>(&bytes) else {
            log::warn!("跳过无法解析的工具写前意图记录：{}", path.display());
            continue;
        };
        if record.session_id != session.id || record.closed {
            continue;
        }
        if let Some(filter) = run_id
            && record.run_id != Some(filter)
        {
            continue;
        }

        match session.tool_receipt_state(&record.call_id, record.run_id) {
            // 回执已落盘：直接复用已确认结果，不核对磁盘也不重写。
            crate::session::ReceiptState::Saved => {
                let mut closed = record.clone();
                closed.closed = true;
                closed.resolution = Some("already_recorded".into());
                write_json_atomic(&path, &closed)?;
                results.push(ToolRecoveryOutcome {
                    call_id: record.call_id.clone(),
                    tool: record.tool.clone(),
                    action: RecoveryAction::AlreadyRecorded,
                    message: ::djg_l10n::t!("回执已落盘，直接复用已确认结果，未重复执行").into(),
                });
                continue;
            }
            // 回执只在内存里：保留意图、不补写第二条回执，等保存成功后再按回执关闭；
            // 此刻若去核对磁盘，进程重启后内存回执消失，会留下两条互相矛盾的回执。
            crate::session::ReceiptState::Pending => {
                log::info!("工具 {} 的回执尚未落盘，保留写前意图待保存后核对", record.call_id);
                continue;
            }
            crate::session::ReceiptState::Missing => {}
        }

        if !authorize(&record) {
            let message =
                ::djg_l10n::t!("permission_denied: 写工具 {} 的恢复授权或权限版本已失效，拒绝恢复执行", record.tool);
            session.append_for_run(
                EventKind::ToolResult {
                    call_id: record.call_id.clone(),
                    name: record.tool.clone(),
                    content: message.clone(),
                    is_error: true,
                    status: Some(RunStatus::Failed),
                    display: None,
                    duration_ms: 0,
                    images: Vec::new(),
                },
                record.run_id,
            );
            let mut closed = record.clone();
            closed.closed = true;
            closed.resolution = Some("permission_rejected".into());
            write_json_atomic(&path, &closed)?;
            results.push(ToolRecoveryOutcome {
                call_id: record.call_id.clone(),
                tool: record.tool.clone(),
                action: RecoveryAction::PermissionRejected,
                message,
            });
            continue;
        }

        let confirmed = record
            .expected
            .as_ref()
            .zip(record.path.as_ref())
            .is_some_and(|(expected, path)| expected.matches_disk(path));
        if confirmed {
            let message = ::djg_l10n::t!(
                "已从磁盘核对确认 {} 的写入结果（内容摘要与预期一致），恢复过程未重复执行写入",
                record.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
            );
            session.append_for_run(
                EventKind::ToolResult {
                    call_id: record.call_id.clone(),
                    name: record.tool.clone(),
                    content: message.clone(),
                    is_error: false,
                    status: Some(RunStatus::Done),
                    display: None,
                    duration_ms: 0,
                    images: Vec::new(),
                },
                record.run_id,
            );
            let mut closed = record.clone();
            closed.closed = true;
            closed.resolution = Some("confirmed_from_disk".into());
            write_json_atomic(&path, &closed)?;
            results.push(ToolRecoveryOutcome {
                call_id: record.call_id.clone(),
                tool: record.tool.clone(),
                action: RecoveryAction::ConfirmedFromDisk,
                message,
            });
        } else {
            let message = ::djg_l10n::t!(
                "outcome_unknown: 工具 {} 写入结果未知（中断时缺少回执且磁盘状态与预期不一致或无法核对），已结束该调用且未盲目重跑",
                record.tool
            );
            session.append_for_run(
                EventKind::ToolResult {
                    call_id: record.call_id.clone(),
                    name: record.tool.clone(),
                    content: message.clone(),
                    is_error: true,
                    status: Some(RunStatus::Failed),
                    display: None,
                    duration_ms: 0,
                    images: Vec::new(),
                },
                record.run_id,
            );
            let mut closed = record.clone();
            closed.closed = true;
            closed.resolution = Some("outcome_unknown".into());
            write_json_atomic(&path, &closed)?;
            results.push(ToolRecoveryOutcome {
                call_id: record.call_id.clone(),
                tool: record.tool.clone(),
                action: RecoveryAction::OutcomeUnknown,
                message,
            });
        }
    }
    Ok(results)
}

pub fn is_file_write_tool(tool: &str, kind: ToolKind) -> bool {
    tool == "write" || tool == "edit" || kind == ToolKind::Edit
}

/// 压缩交接用：列出会话里仍未关闭的写前意图（已发起、尚无完成回执的写入）。
/// 摘要有界——最多列 8 笔，其余只报数量；压缩后模型至少知道「有写入尚未确认，先核对别重跑」。
pub fn pending_intents_summary(artifact_dir: &Path, session_id: &str) -> Option<String> {
    let dir = intent_dir(artifact_dir);
    let entries = std::fs::read_dir(&dir).ok()?;
    let mut lines: Vec<String> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| std::fs::read(&path).ok())
        .filter_map(|bytes| serde_json::from_slice::<WriteIntentRecord>(&bytes).ok())
        .filter(|r| r.session_id == session_id && !r.closed)
        .map(|r| {
            format!(
                "- {} {} ({})",
                r.call_id,
                r.tool,
                r.path.as_ref().map(|p| p.display().to_string()).unwrap_or_default()
            )
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    lines.sort();
    let total = lines.len();
    lines.truncate(8);
    let mut summary = ::djg_l10n::t!(
        "待核对的写入：以下 {} 笔写入已经发起但没有完成回执，内容可能已经落盘。恢复时先用 recover 核对磁盘，不要重复执行。",
        total
    );
    for line in &lines {
        summary.push('\n');
        summary.push_str(line);
    }
    if total > 8 {
        summary.push('\n');
        summary.push_str(&::djg_l10n::t!("另有 {} 笔未列出", total - 8));
    }
    Some(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 预期摘要按write与edit语义计算() {
        let dir = std::env::temp_dir().join(format!("djg-recovery-calc-{}", crate::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello world").unwrap();
        let (_, exp) = expected_file_change(
            "edit",
            &serde_json::json!({"path": "a.txt", "old_string": "world", "new_string": "djg"}),
            &dir,
            &[],
        );
        assert_eq!(exp.unwrap(), WriteExpectation::for_bytes(b"hello djg"));
        let (p, exp) =
            expected_file_change("write", &serde_json::json!({"path": "b.txt", "content": "xyz"}), &dir, &[]);
        assert_eq!(p.unwrap(), dir.join("b.txt"));
        assert!(!exp.unwrap().matches_disk(&dir.join("a.txt")));
        std::fs::remove_dir_all(dir).ok();
    }
}
