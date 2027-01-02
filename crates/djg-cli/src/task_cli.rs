//! `djg run` 任务范围/预算/验证参数转换与运行期守卫（纯逻辑便于单测）。

use std::sync::Arc;

use djg_core::evidence::{VerificationGrade, VerificationStatus};
use djg_core::task_spec::{
    BudgetSpec, CheckItemSpec, CommandCheckSpec, ExpectedFileSpec, ScopeSpec, VerificationSpec,
    register_run_cost_limit, register_task_scope, split_named_command,
};
use djg_core::{RunCostLimitGuard, Session, SessionBudgetSnapshot, TaskScopeGuard};
use djg_sdk::TaskRunSpec;

use crate::RunArgs;

pub fn build_task_run_spec(args: &RunArgs) -> Result<TaskRunSpec, String> {
    let scope = if !args.writable_path.is_empty() || !args.allow_host.is_empty() {
        Some(ScopeSpec {
            writable_paths: (!args.writable_path.is_empty()).then(|| args.writable_path.clone()),
            allowed_hosts: (!args.allow_host.is_empty()).then(|| args.allow_host.clone()),
            // `djg run` 保留既有交互兼容，不强制 forbid_interaction。
            forbid_interaction: false,
        })
    } else {
        None
    };

    let budget = BudgetSpec {
        token_budget: args.token_budget,
        budget_micros: args.budget_micros,
        max_steps: args.max_steps,
        timeout_secs: args.timeout_secs,
        max_parallel_tools: args.max_parallel_tools,
    };
    budget.validate().map_err(|e| e.0)?;
    let budget = (!budget.is_empty()).then_some(budget);

    let mut commands = Vec::new();
    for raw in &args.verify_cmd {
        let (name, body) = split_named_command(raw);
        if body.is_empty() {
            return Err(::djg_l10n::t!("验证命令不能为空：{}", raw).to_string());
        }
        commands.push(CommandCheckSpec::from_shell_command(name, body));
    }

    let mut expected_files: Vec<ExpectedFileSpec> =
        args.expect_file.iter().map(|p| ExpectedFileSpec::must_be_nonempty(p.clone())).collect();
    for item in &args.expect_sha256 {
        let Some((path, sha)) = item.split_once('=') else {
            return Err(::djg_l10n::t!("--expect-sha256 需要 PATH=SHA256 格式：{item}"; item: item).to_string());
        };
        if path.trim().is_empty() || sha.trim().is_empty() {
            return Err(::djg_l10n::t!("--expect-sha256 的路径和摘要都不能为空：{item}"; item: item).to_string());
        }
        let path_buf = std::path::PathBuf::from(path.trim());
        let digest = sha.trim().to_ascii_lowercase();
        if let Some(existing) = expected_files.iter_mut().find(|f| f.path == path_buf) {
            existing.sha256 = Some(digest);
        } else {
            expected_files.push(ExpectedFileSpec {
                path: path_buf,
                must_exist: true,
                non_empty: false,
                sha256: Some(digest),
                contains: Vec::new(),
                not_contains: Vec::new(),
            });
        }
    }

    let mut check_items = Vec::new();
    for item in &args.check_item {
        let (id, params) = match item.split_once(':') {
            Some((id, json_text)) => (
                id.trim(),
                serde_json::from_str::<serde_json::Value>(json_text.trim())
                    .map_err(|e| ::djg_l10n::t!("检查项参数 JSON 无效（{item}）：{e}"; e: e, item: item).to_string())?,
            ),
            None => (item.trim(), serde_json::json!({})),
        };
        if id.is_empty() {
            return Err(::djg_l10n::t!("--check-item 的 ID 不能为空。").to_string());
        }
        check_items.push(CheckItemSpec { id: id.to_owned(), params });
    }

    let verification = if commands.is_empty() && expected_files.is_empty() && check_items.is_empty() {
        if args.require_verification {
            return Err(
                ::djg_l10n::t!("已指定 --require-verification，请至少再提供一个验证条件（--verify-cmd / --expect-file / --check-item）。")
                    .to_string(),
            );
        }
        None
    } else {
        Some(VerificationSpec { commands, expected_files, check_items })
    };

    Ok(TaskRunSpec { scope, budget, verification })
}

pub fn verification_status_code(status: VerificationStatus) -> &'static str {
    match status {
        VerificationStatus::Passed => "passed",
        VerificationStatus::Failed => "failed",
        VerificationStatus::Unverified => "unverified",
        VerificationStatus::NeedsReview => "needs_review",
    }
}

pub fn verification_grade_code(grade: VerificationGrade) -> &'static str {
    match grade {
        VerificationGrade::Passed => "passed",
        VerificationGrade::Failed => "failed",
        VerificationGrade::Unverified => "unverified",
        VerificationGrade::NeedsReview => "needs_review",
    }
}

pub fn verification_grade_label(grade: VerificationGrade) -> &'static str {
    match grade {
        VerificationGrade::Passed => ::djg_l10n::t!("已通过"),
        VerificationGrade::Failed => ::djg_l10n::t!("未通过"),
        VerificationGrade::Unverified => ::djg_l10n::t!("未验证"),
        VerificationGrade::NeedsReview => ::djg_l10n::t!("需人工检查"),
    }
}

/// 会话级运行守卫：预算在释放取证窗口前恢复，范围/金额上限在守卫 drop 时清理。
pub struct RunContextGuards {
    session: Arc<Session>,
    budget_snapshot: Option<SessionBudgetSnapshot>,
    scope: Option<TaskScopeGuard>,
    cost: Option<RunCostLimitGuard>,
}

impl RunContextGuards {
    pub fn install(session: Arc<Session>, spec: &TaskRunSpec) -> Result<Self, String> {
        let budget_snapshot = session.set_run_budget(spec.budget.clone()).map_err(|e| e.to_string())?;
        let root_id = session.meta().root_id();
        let scope = spec.scope.clone().map(|s| register_task_scope(&root_id, s));
        let cost = match spec.budget.as_ref().and_then(|b| b.budget_micros) {
            Some(micros) => Some(register_run_cost_limit(&root_id, micros).map_err(|e| e.0)?),
            None => None,
        };
        Ok(Self { session, budget_snapshot: Some(budget_snapshot), scope, cost })
    }

    pub fn finish(mut self) {
        if let Some(snapshot) = self.budget_snapshot.take() {
            let _ = self.session.restore_run_budget(snapshot);
        }
        // 范围与金额上限留到调用方验证完成后再随 self 其余字段 drop。
        let _ = self.scope.take();
        let _ = self.cost.take();
    }
}

impl Drop for RunContextGuards {
    fn drop(&mut self) {
        if let Some(snapshot) = self.budget_snapshot.take() {
            let _ = self.session.restore_run_budget(snapshot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::evidence::{VerificationReport, VerificationStatus};

    fn empty_args() -> RunArgs {
        RunArgs {
            access: crate::AccessArgs { allow_tool: Vec::new(), deny_tool: Vec::new(), confirm_tool: Vec::new() },
            prompt: Some("hi".into()),
            cwd: None,
            workspace: None,
            model: None,
            mode: None,
            sandbox: None,
            tools: None,
            no_tools: false,
            effort: None,
            profile: None,
            preview_profile: false,
            resume: None,
            allow_history_transfer: false,
            no_memory: false,
            memory_read_only: false,
            compact_local: false,
            yes: false,
            json: false,
            verbose: false,
            writable_path: Vec::new(),
            allow_host: Vec::new(),
            max_steps: None,
            token_budget: None,
            budget_micros: None,
            timeout_secs: None,
            max_parallel_tools: None,
            verify_cmd: Vec::new(),
            expect_file: Vec::new(),
            expect_sha256: Vec::new(),
            check_item: Vec::new(),
            require_verification: false,
        }
    }

    #[test]
    fn 参数转_task_run_spec_与验证自动开关() {
        let args = empty_args();
        let spec = build_task_run_spec(&args).unwrap();
        assert!(spec.is_empty() && spec.verification.is_none());
        assert!(spec.scope.is_none(), "未传范围参数时普通 djg run 行为不变");

        let mut args = empty_args();
        args.writable_path = vec!["src".into()];
        args.allow_host = vec!["example.com".into()];
        args.max_steps = Some(12);
        args.timeout_secs = Some(30);
        args.verify_cmd = vec!["unit=echo ok".into(), "printf hi".into()];
        args.expect_file = vec!["out.txt".into()];
        args.check_item = vec!["json_valid:{\"path\":\"a.json\"}".into()];
        let spec = build_task_run_spec(&args).unwrap();
        assert!(!spec.scope.as_ref().unwrap().forbid_interaction);
        assert_eq!(spec.budget.as_ref().unwrap().max_steps, Some(12));
        let v = spec.verification.unwrap();
        assert_eq!(v.commands.len(), 2);
        assert_eq!(v.commands[0].name, "unit");
        assert_eq!(v.expected_files.len(), 1);
        assert_eq!(v.check_items[0].id, "json_valid");
    }

    #[test]
    fn require_verification_空条件与非法参数报错() {
        let mut args = empty_args();
        args.require_verification = true;
        assert!(build_task_run_spec(&args).is_err());
        args.verify_cmd = vec!["true".into()];
        assert!(build_task_run_spec(&args).is_ok());
        args.budget_micros = Some(0);
        assert!(build_task_run_spec(&args).is_err());
        let mut args = empty_args();
        args.expect_sha256 = vec!["bad-format".into()];
        assert!(build_task_run_spec(&args).is_err());
    }

    #[test]
    fn 机器状态码不随语言变化() {
        assert_eq!(verification_status_code(VerificationStatus::NeedsReview), "needs_review");
        assert_eq!(verification_grade_code(VerificationGrade::Unverified), "unverified");
        let _ = VerificationReport::unverified();
    }
}
