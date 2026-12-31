//! 结构化的执行限制原因：在工具管线、权限、预算与取消边界记录机器可读分类，
//! 同时保留原有字符串描述供模型与旧调用方使用。

use std::collections::{HashMap, VecDeque};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{FailureKind, LlmError};

/// 限制原因分类，序列化为 `snake_case` 字符串标签。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitationKind {
    PermissionDenied,
    BudgetExceeded,
    InvalidArguments,
    #[default]
    ExecutionFailed,
    Cancelled,
    WorkspaceConflict,
}

/// 兼容清单中的另一种命名。
pub type RestrictionReason = LimitationKind;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestrictionDetail {
    pub tool: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub kind: LimitationKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Uuid>,
}

const MAX_TRACKED_RUNS: usize = 1024;
const MAX_PER_RUN: usize = 512;

struct Registry {
    order: VecDeque<(String, Uuid)>,
    entries: HashMap<(String, Uuid), Vec<RestrictionDetail>>,
}

static REGISTRY: LazyLock<Mutex<Registry>> =
    LazyLock::new(|| Mutex::new(Registry { order: VecDeque::new(), entries: HashMap::new() }));

pub fn classify_tool_error(_tool: &str, content: &str, cancelled: bool) -> LimitationKind {
    if cancelled {
        return LimitationKind::Cancelled;
    }
    let lower = content.to_ascii_lowercase();
    let contains_any = |words: &[&str]| words.iter().any(|w| content.contains(w) || lower.contains(w));
    // l10n:ignore：匹配原始工具错误文本的关键字
    if contains_any(&["预算", "budget", "token 额度", "额度不足", "已达上限的费用", "spending limit", "cost limit"])
    {
        return LimitationKind::BudgetExceeded;
    }
    if contains_any(&[
        // l10n:ignore：匹配原始工具错误文本的关键字
        "权限",
        "permission",
        "denied",
        "deny",
        "禁止",
        "拒绝",
        "只读沙箱",
        "沙箱外",
        "不在允许",
        "未授权",
        // l10n:ignore：匹配原始工具错误文本的关键字
        "无权",
        "forbidden",
        "forbid",
        "out of scope",
        "超出范围",
        "不可写",
        "只读模式",
        "read-only",
        "只读",
        "审批未通过",
        "确认被拒绝",
    ]) {
        return LimitationKind::PermissionDenied;
    }
    if contains_any(&[
        // l10n:ignore：匹配原始工具错误文本的关键字
        "参数",
        "invalid argument",
        "invalid json",
        "invalid tool",
        "json 参数",
        "old_string not found",
        "缺少必填参数",
        "参数错误",
        "bad request",
        "missing required",
        "工具定义已变化",
    ]) {
        return LimitationKind::InvalidArguments;
    }
    // l10n:ignore：匹配原始工具错误文本的关键字
    if contains_any(&["已中断", "取消", "cancelled", "canceled", "interrupted"]) {
        return LimitationKind::Cancelled;
    }
    LimitationKind::ExecutionFailed
}

pub fn from_llm_error(tool: &str, err: &LlmError, call_id: Option<String>, run_id: Option<Uuid>) -> RestrictionDetail {
    let kind = match err {
        LlmError::Budget(_) => LimitationKind::BudgetExceeded,
        LlmError::Cancelled => LimitationKind::Cancelled,
        LlmError::BadRequest { .. } | LlmError::Protocol(_) => LimitationKind::InvalidArguments,
        LlmError::Auth(_) => LimitationKind::PermissionDenied,
        _ => LimitationKind::ExecutionFailed,
    };
    RestrictionDetail { tool: tool.to_owned(), call_id, kind, message: err.to_string(), run_id }
}

pub fn from_failure(
    failure: FailureKind,
    tool: &str,
    message: &str,
    run_id: Option<Uuid>,
) -> Option<RestrictionDetail> {
    let kind = match failure {
        FailureKind::Budget => LimitationKind::BudgetExceeded,
        FailureKind::Platform => LimitationKind::PermissionDenied,
        FailureKind::ToolFailed => LimitationKind::ExecutionFailed,
        _ => return None,
    };
    Some(RestrictionDetail { tool: tool.to_owned(), call_id: None, kind, message: message.to_owned(), run_id })
}

/// 由工具管线在明确知道错误来源的边界调用，登记结构化原因。
pub fn record_restriction(session_id: &str, run_id: Option<Uuid>, detail: RestrictionDetail) {
    let Some(run_id) = run_id else { return };
    let key = (session_id.to_owned(), run_id);
    let mut reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    if !reg.entries.contains_key(&key) {
        while reg.order.len() >= MAX_TRACKED_RUNS {
            if let Some(oldest) = reg.order.pop_front() {
                reg.entries.remove(&oldest);
            }
        }
        reg.order.push_back(key.clone());
    }
    let list = reg.entries.entry(key).or_default();
    if let Some(cid) = detail.call_id.as_deref()
        && let Some(existing) = list.iter_mut().find(|item| item.call_id.as_deref() == Some(cid))
    {
        *existing = detail;
        return;
    }
    if list.len() < MAX_PER_RUN {
        list.push(detail);
    }
}

/// 读取一次运行已登记的结构化限制（不会消费，方便 SDK 与落盘证据同时读取）。
pub fn restrictions_for_run(session_id: &str, run_id: Uuid) -> Vec<RestrictionDetail> {
    let reg = REGISTRY.lock().unwrap_or_else(|e| e.into_inner());
    reg.entries.get(&(session_id.to_owned(), run_id)).cloned().unwrap_or_default()
}

/// 工具错误文本到分类的边界包装：给已持久化、无法回溯源头的 `ToolResult` 使用。
pub fn restriction_from_tool_result(
    call_id: &str,
    name: &str,
    content: &str,
    status: Option<crate::schedule::RunStatus>,
    run_id: Option<Uuid>,
) -> RestrictionDetail {
    // l10n:ignore：匹配原始工具错误文本的关键字
    let cancelled = status == Some(crate::schedule::RunStatus::Interrupted) || content.contains("已中断");
    RestrictionDetail {
        tool: name.to_owned(),
        call_id: Some(call_id.to_owned()),
        kind: classify_tool_error(name, content, cancelled),
        message: content.to_owned(),
        run_id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 分类覆盖权限预算参数执行失败与取消且序列化为snake_case() {
        assert_eq!(
            classify_tool_error("edit", "permission denied by sandbox scope", false),
            LimitationKind::PermissionDenied
        );
        assert_eq!(classify_tool_error("bash", "预算不足，已达到本次费用上限", false), LimitationKind::BudgetExceeded);
        assert_eq!(classify_tool_error("edit", "工具参数不是合法的 JSON", false), LimitationKind::InvalidArguments);
        assert_eq!(classify_tool_error("bash", "command exited with status 1", false), LimitationKind::ExecutionFailed);
        assert_eq!(classify_tool_error("bash", "anything", true), LimitationKind::Cancelled);
        for (kind, expected) in [
            (LimitationKind::PermissionDenied, "\"permission_denied\""),
            (LimitationKind::BudgetExceeded, "\"budget_exceeded\""),
            (LimitationKind::InvalidArguments, "\"invalid_arguments\""),
            (LimitationKind::ExecutionFailed, "\"execution_failed\""),
            (LimitationKind::Cancelled, "\"cancelled\""),
        ] {
            assert_eq!(serde_json::to_string(&kind).unwrap(), expected);
        }
        let budget = from_llm_error("model", &LlmError::Budget("limit".into()), None, None);
        assert_eq!(budget.kind, LimitationKind::BudgetExceeded);
        let fail = from_failure(FailureKind::Budget, "model", "budget", None).unwrap();
        assert_eq!(fail.kind, LimitationKind::BudgetExceeded);
    }
}
