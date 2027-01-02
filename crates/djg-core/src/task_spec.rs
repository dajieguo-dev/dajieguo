//! 统一的任务范围、预算、时限与宿主验证规格（`TaskRunSpec`），以及纯验证等级与统一运行摘要。
//!
//! 验证条件由宿主配置并直接执行：命令属于宿主验收命令，不交给模型调用，也不走模型的交互审批。
//! 执行终态（`RunStatus`）与验证等级（`VerificationGrade`）分开表达；没有配置验证器时验证等级恒为
//! [`VerificationGrade::Unverified`]，不会因为执行失败或成功而推断验证结论。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::evidence::{
    CostSummary, RunDeliveryTotals, RunEvidence, VerificationCase, VerificationGrade, VerificationReport,
    VerificationStatus,
};
use crate::schedule::RunStatus;
use crate::session::Session;
use crate::tool::{Tool, ToolKind};
use crate::{EventKind, FailureKind, FinishReason, Harness, RestrictionDetail, ToolDisplay, ToolEffect, Usage};

/// 验证器整体默认超时时间。
pub const DEFAULT_VERIFY_TIMEOUT: Duration = Duration::from_secs(30);
/// 每条验证命令默认超时秒数。
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 60;
/// 命令 stdout / stderr 各自保留的尾部字节上限。
pub const COMMAND_OUTPUT_TAIL_BYTES: usize = 4 * 1024;
/// 文本包含断言读取文件的最大字节数，避免超大二进制把内存打满。
const MAX_TEXT_ASSERT_BYTES: u64 = 32 * 1024 * 1024;

/// 规格校验错误（中文说明，可直接展示或写入日志）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskSpecError(pub String);

impl std::fmt::Display for TaskSpecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for TaskSpecError {}

fn default_true() -> bool {
    true
}
fn default_exit_code() -> i32 {
    0
}
fn default_command_timeout() -> u64 {
    DEFAULT_COMMAND_TIMEOUT_SECS
}

/// 按根会话隔离的任务范围。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSpec {
    /// `None` 不额外收窄；`Some([])` 禁止所有编辑；非空只允许这些路径或目录（相对路径基于工作区）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writable_paths: Option<Vec<PathBuf>>,
    /// `None` 不额外收窄；`Some([])` 禁止联网；非空只允许这些域名及其子域名。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_hosts: Option<Vec<String>>,
    /// 禁止向用户提问/提交计划审批。默认 `true` 面向无人值守运行器；交互式 `djg run` 显式传 `false`。
    #[serde(default = "default_true")]
    pub forbid_interaction: bool,
}

impl Default for ScopeSpec {
    fn default() -> Self {
        Self { writable_paths: None, allowed_hosts: None, forbid_interaction: true }
    }
}

impl ScopeSpec {
    pub fn validate(&self) -> Result<(), TaskSpecError> {
        if let Some(hosts) = &self.allowed_hosts
            && hosts.iter().any(|h| h.trim().is_empty() || h.chars().any(char::is_whitespace))
        {
            return Err(TaskSpecError(::djg_l10n::t!("允许访问的域名不能为空或包含空白字符。").into()));
        }
        if let Some(paths) = &self.writable_paths
            && paths.iter().any(|p| p.as_os_str().is_empty())
        {
            return Err(TaskSpecError(::djg_l10n::t!("可写路径不能为空字符串。").into()));
        }
        Ok(())
    }
}

/// 单次任务预算与步数/并发/时限上限；所有字段只收窄不放宽。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    /// 单次运行金额上限，单位为百万分之一货币单位（micros）；币种取本机 billing 配置。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_micros: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel_tools: Option<u32>,
}

impl BudgetSpec {
    pub fn validate(&self) -> Result<(), TaskSpecError> {
        if self.token_budget.is_some_and(|n| n == 0) {
            return Err(TaskSpecError(::djg_l10n::t!("token 预算必须大于 0。").into()));
        }
        if self.budget_micros.is_some_and(|n| n <= 0) {
            return Err(TaskSpecError(::djg_l10n::t!("单次运行金额上限必须大于 0（单位：micros）。").into()));
        }
        if self.max_steps.is_some_and(|n| n == 0) {
            return Err(TaskSpecError(::djg_l10n::t!("最大步数必须大于 0。").into()));
        }
        if self.timeout_secs.is_some_and(|n| n == 0) {
            return Err(TaskSpecError(::djg_l10n::t!("运行超时秒数必须大于 0。").into()));
        }
        if self.max_parallel_tools.is_some_and(|n| n == 0) {
            return Err(TaskSpecError(::djg_l10n::t!("最大并发工具数必须大于 0。").into()));
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.token_budget.is_none()
            && self.budget_micros.is_none()
            && self.max_steps.is_none()
            && self.timeout_secs.is_none()
            && self.max_parallel_tools.is_none()
    }
}

/// 一条宿主验收命令：`program` + `args` 直接 exec，不经模型；shell 字符串由调用方显式包装。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCheckSpec {
    pub name: String,
    pub program: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default = "default_exit_code")]
    pub expected_exit_code: i32,
    #[serde(default = "default_command_timeout")]
    pub timeout_secs: u64,
    /// 相对 workspace 的目录；解析后必须位于 workspace 内。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

/// 解析可选的 `name=命令` 前缀：仅当 `=` 出现在第一个空白字符之前、且前缀是干净的标识符时才视为名称。
pub fn split_named_command(input: &str) -> (Option<String>, &str) {
    let trimmed = input.trim();
    if let Some(eq) = trimmed.find('=') {
        let prefix = &trimmed[..eq];
        let body = trimmed[eq + 1..].trim_start();
        let clean = !prefix.is_empty()
            && prefix.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
            && !body.is_empty();
        if clean {
            return (Some(prefix.to_owned()), body);
        }
    }
    (None, trimmed)
}

impl CommandCheckSpec {
    /// 把宿主给出的命令行字符串包装成平台 shell 调用（Unix `sh -c`，Windows `cmd /C`）。
    pub fn from_shell_command(name: Option<String>, command: &str) -> Self {
        let command = command.trim().to_owned();
        let label = name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| {
            let short: String = command.chars().take(40).collect();
            short
        });
        #[cfg(windows)]
        let (program, args) = ("cmd", vec!["/C".to_owned(), command]);
        #[cfg(not(windows))]
        let (program, args) = ("sh", vec!["-c".to_owned(), command]);
        Self {
            name: label,
            program: program.to_owned(),
            args,
            expected_exit_code: default_exit_code(),
            timeout_secs: default_command_timeout(),
            cwd: None,
        }
    }
}

/// 一个预期文件断言：路径相对 workspace 且解析后不得越界。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedFileSpec {
    pub path: PathBuf,
    #[serde(default = "default_true")]
    pub must_exist: bool,
    #[serde(default)]
    pub non_empty: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub contains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_contains: Vec<String>,
}

impl ExpectedFileSpec {
    /// 常用预设：文件必须存在且非空。
    pub fn must_be_nonempty(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            must_exist: true,
            non_empty: true,
            sha256: None,
            contains: Vec::new(),
            not_contains: Vec::new(),
        }
    }
}

/// 宿主预注册检查项：按 `id` 调宿主检查器，`params` 为该检查器的参数。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckItemSpec {
    pub id: String,
    #[serde(default)]
    pub params: serde_json::Value,
}

/// 宿主验证条件集合；显式提供时至少含一项条件，避免空集误判 `Passed`。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VerificationSpec {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<CommandCheckSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_files: Vec<ExpectedFileSpec>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_items: Vec<CheckItemSpec>,
}

impl VerificationSpec {
    pub fn is_conditions_empty(&self) -> bool {
        self.commands.is_empty() && self.expected_files.is_empty() && self.check_items.is_empty()
    }

    pub fn validate(&self, workspace: &Path) -> Result<(), TaskSpecError> {
        if self.is_conditions_empty() {
            return Err(TaskSpecError(
                ::djg_l10n::t!("已指定验证配置，但至少需要一项验证命令、预期文件或检查项。").into(),
            ));
        }
        for cmd in &self.commands {
            if cmd.program.trim().is_empty() {
                return Err(TaskSpecError(::djg_l10n::t!("验证命令的可执行程序不能为空。").into()));
            }
            if cmd.timeout_secs == 0 {
                return Err(TaskSpecError(::djg_l10n::t!("验证命令超时秒数必须大于 0。").into()));
            }
            resolve_command_cwd(workspace, cmd.cwd.as_deref()).map_err(TaskSpecError)?;
        }
        for file in &self.expected_files {
            resolve_file_in_workspace(workspace, &file.path).map_err(TaskSpecError)?;
            if let Some(sum) = &file.sha256 {
                let ok = sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit());
                if !ok {
                    return Err(TaskSpecError(::djg_l10n::t!(
                        "预期文件的 sha256 必须是 64 位十六进制摘要：{}",
                        file.path.display()
                    )));
                }
            }
        }
        for item in &self.check_items {
            if item.id.trim().is_empty() {
                return Err(TaskSpecError(::djg_l10n::t!("检查项 ID 不能为空。").into()));
            }
        }
        Ok(())
    }
}

/// 统一的任务运行规格：范围、预算与验证条件均可选。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskRunSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ScopeSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<BudgetSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<VerificationSpec>,
}

impl TaskRunSpec {
    pub fn validate(&self, workspace: &Path) -> Result<(), TaskSpecError> {
        if let Some(scope) = &self.scope {
            scope.validate()?;
        }
        if let Some(budget) = &self.budget {
            budget.validate()?;
        }
        if let Some(verification) = &self.verification {
            verification.validate(workspace)?;
        }
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.scope.is_none() && self.budget.as_ref().is_none_or(BudgetSpec::is_empty) && self.verification.is_none()
    }
}

/// 纯验证等级：只映射验证报告本身，不用执行终态推导验证失败。
pub fn pure_verification_grade(report: &VerificationReport) -> VerificationGrade {
    match report.status {
        VerificationStatus::Passed => VerificationGrade::Passed,
        VerificationStatus::Failed => VerificationGrade::Failed,
        VerificationStatus::Unverified => VerificationGrade::Unverified,
        VerificationStatus::NeedsReview => VerificationGrade::NeedsReview,
    }
}

/// 统一结果摘要：执行终态 `status` 与验证结论 `verification`/`grade` 并列。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TaskRunSummary {
    pub session_id: String,
    pub run_id: Uuid,
    pub status: RunStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<FailureKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    pub verification: VerificationReport,
    pub grade: VerificationGrade,
    #[serde(default)]
    pub model_reply_count: u64,
    /// 账本确认已派发的模型请求数（含子任务与重试）；账本不支持时为 `None`，不拿回复数冒充。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_request_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_request_count: Option<u64>,
}

impl TaskRunSummary {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        session_id: String,
        run_id: Uuid,
        status: RunStatus,
        failure: Option<FailureKind>,
        message: Option<String>,
        verification: VerificationReport,
        model_reply_count: u64,
        counts: Option<crate::billing::RunRequestCounts>,
    ) -> Self {
        let grade = pure_verification_grade(&verification);
        Self {
            session_id,
            run_id,
            status,
            failure,
            message,
            verification,
            grade,
            model_reply_count,
            model_request_count: counts.map(|c| c.dispatched),
            retry_count: counts.map(|c| c.retried),
            failed_request_count: counts.map(|c| c.failed),
        }
    }

    /// 只有执行完成且独立验证通过才算交付。
    pub fn is_delivered(&self) -> bool {
        self.status == RunStatus::Done && self.grade == VerificationGrade::Passed
    }
}

/// 自定义宿主检查器：输入检查项 `id`、参数与工作区，返回 `Some(case)` 表示该 ID 已注册并执行。
/// 返回 `None` 会继续查内置检查器，仍找不到时判为 `NeedsReview`。
pub type CheckItemFn = dyn Fn(&str, &serde_json::Value, &Path) -> Option<VerificationCase> + Send + Sync;

// ---- 范围与金额预算的运行期注册（按根会话 ID 隔离） --------------------------------------------

static TASK_SCOPES: OnceLock<RwLock<HashMap<String, Vec<ScopeSpec>>>> = OnceLock::new();
static SCOPE_REVISION: AtomicU64 = AtomicU64::new(1);

fn scope_map() -> &'static RwLock<HashMap<String, Vec<ScopeSpec>>> {
    TASK_SCOPES.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 查询某个根会话当前生效的范围规则；同进程其他根会话互不影响。
pub fn task_scope_for_root(root_session_id: &str) -> Option<ScopeSpec> {
    scope_map().read().get(root_session_id).and_then(|stack| stack.last().cloned())
}

/// 范围注册表版本号，供权限版本哈希感知动态变化。
pub fn task_scope_revision() -> u64 {
    SCOPE_REVISION.load(Ordering::SeqCst)
}

/// RAII 范围注册守卫：Drop 时弹出本层规则，异常返回路径也不会泄漏范围到后续运行。
pub struct TaskScopeGuard {
    root_session_id: String,
}

impl Drop for TaskScopeGuard {
    fn drop(&mut self) {
        let mut map = scope_map().write();
        if let Some(stack) = map.get_mut(&self.root_session_id) {
            stack.pop();
            if stack.is_empty() {
                map.remove(&self.root_session_id);
            }
        }
        SCOPE_REVISION.fetch_add(1, Ordering::SeqCst);
    }
}

/// 为根会话（及其子任务）注册范围，直到返回的守卫被丢弃。应在发送消息前调用、验证完成且树空闲后丢弃。
pub fn register_task_scope(root_session_id: &str, scope: ScopeSpec) -> TaskScopeGuard {
    SCOPE_REVISION.fetch_add(1, Ordering::SeqCst);
    scope_map().write().entry(root_session_id.to_owned()).or_default().push(scope);
    TaskScopeGuard { root_session_id: root_session_id.to_owned() }
}

/// 模型可见性快速过滤（与 `ScopeRules::allows` 一致）；执行层仍逐参数 fail-closed 校验。
pub fn scope_hides_tool(scope: &ScopeSpec, tool: &dyn Tool) -> bool {
    if scope.forbid_interaction && crate::tool::capabilities(tool, false).has(ToolEffect::Interactive) {
        return true;
    }
    if scope.writable_paths.as_ref().is_some_and(Vec::is_empty) && tool.kind() == ToolKind::Edit {
        return true;
    }
    scope.allowed_hosts.as_ref().is_some_and(Vec::is_empty) && tool.kind() == ToolKind::Fetch
}

static RUN_COST_LIMITS: OnceLock<RwLock<HashMap<String, Vec<i64>>>> = OnceLock::new();

fn cost_limit_map() -> &'static RwLock<HashMap<String, Vec<i64>>> {
    RUN_COST_LIMITS.get_or_init(|| RwLock::new(HashMap::new()))
}

/// 查询根会话当前单次运行的金额上限（micros）。
pub fn run_cost_limit_micros(root_session_id: Option<&str>) -> Option<i64> {
    root_session_id.and_then(|id| cost_limit_map().read().get(id).and_then(|stack| stack.last().copied()))
}

/// 单次金额上限的 RAII 守卫，覆盖根任务及并发子任务的整个生命周期。
pub struct RunCostLimitGuard {
    root_session_id: String,
}

impl Drop for RunCostLimitGuard {
    fn drop(&mut self) {
        let mut map = cost_limit_map().write();
        if let Some(stack) = map.get_mut(&self.root_session_id) {
            stack.pop();
            if stack.is_empty() {
                map.remove(&self.root_session_id);
            }
        }
    }
}

pub fn register_run_cost_limit(root_session_id: &str, amount_micros: i64) -> Result<RunCostLimitGuard, TaskSpecError> {
    if amount_micros <= 0 {
        return Err(TaskSpecError(::djg_l10n::t!("单次运行金额上限必须大于 0（单位：micros）。").into()));
    }
    cost_limit_map().write().entry(root_session_id.to_owned()).or_default().push(amount_micros);
    Ok(RunCostLimitGuard { root_session_id: root_session_id.to_owned() })
}

// ---- 路径解析（词法 + canonicalize 双重防越界） --------------------------------------------------

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn canonical_workspace(workspace: &Path) -> Result<PathBuf, String> {
    let canon = std::fs::canonicalize(workspace)
        .map_err(|e| ::djg_l10n::t!("工作区目录无法解析（{}）：{e}", workspace.display(); e: e))?;
    if !canon.is_dir() {
        return Err(::djg_l10n::t!("工作区路径不是目录：{}", canon.display()));
    }
    Ok(canon)
}

fn resolve_command_cwd(workspace: &Path, cwd: Option<&Path>) -> Result<PathBuf, String> {
    let ws = canonical_workspace(workspace)?;
    let Some(cwd) = cwd else { return Ok(ws) };
    let candidate = if cwd.is_absolute() { lexical_normalize(cwd) } else { lexical_normalize(&ws.join(cwd)) };
    if !candidate.starts_with(&ws) {
        return Err(::djg_l10n::t!("验证命令工作目录越出工作区：{}", cwd.display()));
    }
    let canon = std::fs::canonicalize(&candidate)
        .map_err(|e| ::djg_l10n::t!("验证命令工作目录不存在或不可访问（{}）：{e}", candidate.display(); e: e))?;
    if !canon.starts_with(&ws) || !canon.is_dir() {
        return Err(::djg_l10n::t!("验证命令工作目录越出工作区或不是目录：{}", cwd.display()));
    }
    Ok(canon)
}

fn resolve_file_in_workspace(workspace: &Path, path: &Path) -> Result<PathBuf, String> {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return Err(::djg_l10n::t!("预期文件路径必须是相对工作区的非空路径：{}", path.display()));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(::djg_l10n::t!("预期文件路径不能包含 .. 越界段：{}", path.display()));
    }
    let ws = canonical_workspace(workspace)?;
    let candidate = lexical_normalize(&ws.join(path));
    if !candidate.starts_with(&ws) {
        return Err(::djg_l10n::t!("预期文件路径越出工作区：{}", path.display()));
    }
    if candidate.exists() {
        let canon = std::fs::canonicalize(&candidate)
            .map_err(|e| ::djg_l10n::t!("无法解析预期文件路径（{}）：{e}", path.display(); e: e))?;
        if !canon.starts_with(&ws) {
            return Err(::djg_l10n::t!("预期文件符号链接指向工作区之外：{}", path.display()));
        }
        return Ok(canon);
    }
    // 目标尚不存在：检查最近的已存在祖先（防父目录符号链接越界）。
    let mut ancestor = candidate.parent();
    while let Some(dir) = ancestor {
        if dir.exists() {
            let canon_dir = std::fs::canonicalize(dir)
                .map_err(|e| ::djg_l10n::t!("无法解析预期文件父目录（{}）：{e}", dir.display(); e: e))?;
            if !canon_dir.starts_with(&ws) {
                return Err(::djg_l10n::t!("预期文件父目录越出工作区：{}", path.display()));
            }
            break;
        }
        ancestor = dir.parent();
    }
    Ok(candidate)
}

// ---- 内置宿主检查器 -------------------------------------------------------------------------------

/// 内置检查器：`json_valid`、`no_conflict_markers`、`text_file_nonempty`。
/// 只读工作区内文件，不信任也不执行工作区里模型可改的脚本。
pub fn builtin_check_item(id: &str, params: &serde_json::Value, workspace: &Path) -> Option<VerificationCase> {
    match id {
        "json_valid" => Some(check_json_valid(params, workspace)),
        "no_conflict_markers" => Some(check_no_conflict_markers(params, workspace)),
        "text_file_nonempty" => Some(check_text_file_nonempty(params, workspace)),
        _ => None,
    }
}

fn item_path_param(params: &serde_json::Value, workspace: &Path) -> Result<PathBuf, String> {
    let raw = params
        .get("path")
        .and_then(|v| v.as_str())
        .ok_or_else(|| ::djg_l10n::t!("检查项缺少字符串参数 path").to_string())?;
    resolve_file_in_workspace(workspace, Path::new(raw))
}

fn check_json_valid(params: &serde_json::Value, workspace: &Path) -> VerificationCase {
    let name = "json_valid".to_owned();
    let path = match item_path_param(params, workspace) {
        Ok(p) => p,
        Err(detail) => return VerificationCase { name, passed: false, detail, ..Default::default() },
    };
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Ok(_) => VerificationCase {
                name: format!("json_valid:{}", path.display()),
                passed: true,
                detail: ::djg_l10n::t!("JSON 语法有效：{}", path.display()),
                ..Default::default()
            },
            Err(e) => VerificationCase {
                name: format!("json_valid:{}", path.display()),
                passed: false,
                detail: ::djg_l10n::t!("JSON 语法错误（{}）：{e}", path.display(); e: e),
                ..Default::default()
            },
        },
        Err(e) => VerificationCase {
            name: format!("json_valid:{}", path.display()),
            passed: false,
            detail: ::djg_l10n::t!("无法读取 JSON 文件（{}）：{e}", path.display(); e: e),
            ..Default::default()
        },
    }
}

fn check_text_file_nonempty(params: &serde_json::Value, workspace: &Path) -> VerificationCase {
    let name = "text_file_nonempty".to_owned();
    let path = match item_path_param(params, workspace) {
        Ok(p) => p,
        Err(detail) => return VerificationCase { name, passed: false, detail, ..Default::default() },
    };
    match std::fs::read_to_string(&path) {
        Ok(text) if !text.trim().is_empty() => VerificationCase {
            name: format!("text_file_nonempty:{}", path.display()),
            passed: true,
            detail: ::djg_l10n::t!("文本文件非空：{}", path.display()),
            ..Default::default()
        },
        Ok(_) => VerificationCase {
            name: format!("text_file_nonempty:{}", path.display()),
            passed: false,
            detail: ::djg_l10n::t!("文本文件为空或只有空白：{}", path.display()),
            ..Default::default()
        },
        Err(e) => VerificationCase {
            name: format!("text_file_nonempty:{}", path.display()),
            passed: false,
            detail: ::djg_l10n::t!("无法按 UTF-8 文本读取（{}）：{e}", path.display(); e: e),
            ..Default::default()
        },
    }
}

fn check_no_conflict_markers(params: &serde_json::Value, workspace: &Path) -> VerificationCase {
    let case_name = "no_conflict_markers".to_owned();
    let mut inputs: Vec<String> = Vec::new();
    if let Some(arr) = params.get("paths").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(s) = item.as_str() {
                inputs.push(s.to_owned());
            }
        }
    }
    if let Some(s) = params.get("path").and_then(|v| v.as_str()) {
        inputs.push(s.to_owned());
    }
    if inputs.is_empty() {
        inputs.push(".".to_owned());
    }
    let mut files = Vec::new();
    for input in &inputs {
        let path = match resolve_file_in_workspace(workspace, Path::new(input)) {
            Ok(p) => p,
            Err(detail) => return VerificationCase { name: case_name, passed: false, detail, ..Default::default() },
        };
        if path.is_dir() {
            collect_scan_files(&path, &mut files, 0);
        } else if path.is_file() {
            files.push(path);
        } else {
            return VerificationCase {
                name: case_name,
                passed: false,
                detail: ::djg_l10n::t!("检查路径不存在：{input}"; input: input),
                ..Default::default()
            };
        }
    }
    files.sort();
    let mut hits = Vec::new();
    for file in files.iter().take(2000) {
        let Ok(meta) = std::fs::metadata(file) else { continue };
        if meta.len() > 2 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = std::fs::read(file) else { continue };
        let Ok(text) = std::str::from_utf8(&bytes) else { continue };
        for (idx, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if line.starts_with("<<<<<<< ") || trimmed == "=======" || line.starts_with(">>>>>>> ") {
                hits.push(format!("{}:{}", file.display(), idx + 1));
                if hits.len() >= 5 {
                    break;
                }
            }
        }
        if hits.len() >= 5 {
            break;
        }
    }
    if hits.is_empty() {
        VerificationCase {
            name: case_name,
            passed: true,
            detail: ::djg_l10n::t!("未发现合并冲突标记（检查 {} 个文件）", files.len().min(2000)),
            ..Default::default()
        }
    } else {
        VerificationCase {
            name: case_name,
            passed: false,
            detail: ::djg_l10n::t!("发现合并冲突标记：{}", hits.join(", ")),
            ..Default::default()
        }
    }
}

fn collect_scan_files(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 16 || out.len() >= 2000 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if out.len() >= 2000 {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "target" | "node_modules") {
            continue;
        }
        if let Ok(ft) = entry.file_type() {
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                collect_scan_files(&path, out, depth + 1);
            } else if ft.is_file() {
                out.push(path);
            }
        }
    }
}

// ---- 文件与命令验证执行 ---------------------------------------------------------------------------

enum CheckOutcome {
    Passed(VerificationCase),
    Failed(VerificationCase),
    Review(VerificationCase),
}

impl CheckOutcome {
    fn into_case(self) -> (VerificationCase, u8) {
        match self {
            Self::Passed(c) => (c, 0),
            Self::Failed(c) => (c, 1),
            Self::Review(c) => (c, 2),
        }
    }
}

fn evaluate_expected_file(spec: &ExpectedFileSpec, workspace: &Path) -> CheckOutcome {
    let display = spec.path.display().to_string();
    let name = format!("file:{display}");
    let path = match resolve_file_in_workspace(workspace, &spec.path) {
        Ok(p) => p,
        Err(detail) => {
            return CheckOutcome::Review(VerificationCase { name, passed: false, detail, ..Default::default() });
        }
    };
    if !path.exists() {
        if spec.must_exist {
            return CheckOutcome::Failed(VerificationCase {
                name,
                passed: false,
                detail: ::djg_l10n::t!("预期文件不存在：{display}"; display: display),
                ..Default::default()
            });
        }
        return CheckOutcome::Passed(VerificationCase {
            name,
            passed: true,
            detail: ::djg_l10n::t!("文件不存在（must_exist=false，允许缺失）：{display}"; display: display),
            ..Default::default()
        });
    }
    let Ok(meta) = std::fs::metadata(&path) else {
        return CheckOutcome::Review(VerificationCase {
            name,
            passed: false,
            detail: ::djg_l10n::t!("无法读取预期文件元数据：{display}"; display: display),
            ..Default::default()
        });
    };
    if !meta.is_file() {
        return CheckOutcome::Failed(VerificationCase {
            name,
            passed: false,
            detail: ::djg_l10n::t!("预期路径不是普通文件：{display}"; display: display),
            ..Default::default()
        });
    }
    let mut problems = Vec::new();
    if spec.non_empty && meta.len() == 0 {
        problems.push(::djg_l10n::t!("文件为空").to_string());
    }
    if let Some(expected_sum) = &spec.sha256 {
        match crate::sha256_file_hex(&path) {
            Ok(actual) if actual.eq_ignore_ascii_case(expected_sum) => {}
            Ok(actual) => problems.push(::djg_l10n::t!("sha256 不符（实际 {actual}）"; actual: actual)),
            Err(e) => {
                return CheckOutcome::Review(VerificationCase {
                    name,
                    passed: false,
                    detail: ::djg_l10n::t!("计算 sha256 失败：{e}"; e: e),
                    ..Default::default()
                });
            }
        }
    }
    if !spec.contains.is_empty() || !spec.not_contains.is_empty() {
        if meta.len() > MAX_TEXT_ASSERT_BYTES {
            return CheckOutcome::Review(VerificationCase {
                name,
                passed: false,
                detail: ::djg_l10n::t!("文件过大，无法做文本包含断言：{display}"; display: display),
                ..Default::default()
            });
        }
        match std::fs::read(&path).and_then(|bytes| {
            String::from_utf8(bytes).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        }) {
            Ok(text) => {
                for needle in &spec.contains {
                    if !text.contains(needle.as_str()) {
                        problems.push(::djg_l10n::t!("缺少预期文本「{needle}」"; needle: needle));
                    }
                }
                for needle in &spec.not_contains {
                    if text.contains(needle.as_str()) {
                        problems.push(::djg_l10n::t!("包含禁止文本「{needle}」"; needle: needle));
                    }
                }
            }
            Err(e) => {
                return CheckOutcome::Failed(VerificationCase {
                    name,
                    passed: false,
                    detail: ::djg_l10n::t!("文件不是有效 UTF-8 文本，无法执行 contains 断言（{display}）：{e}"; display: display, e: e),
                    ..Default::default()
                });
            }
        }
    }
    if problems.is_empty() {
        CheckOutcome::Passed(VerificationCase {
            name,
            passed: true,
            detail: ::djg_l10n::t!("预期文件断言全部通过：{display}"; display: display),
            ..Default::default()
        })
    } else {
        CheckOutcome::Failed(VerificationCase {
            name,
            passed: false,
            detail: problems.join("; "),
            ..Default::default()
        })
    }
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    if pid > 0 && pid <= i32::MAX as u32 {
        // SAFETY: 子进程以 process_group(0) 启动为独立进程组长；killpg 只向该组发送 SIGKILL，用于超时或取消清理。
        unsafe {
            libc::killpg(pid as i32, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// 兜底守卫：即使外层整体超时直接 drop 子进程 future，也会把子进程所在进程组清掉。
struct ProcessGroupGuard(Option<u32>);

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0.take() {
            kill_process_group(pid);
        }
    }
}

async fn read_output_tail<R>(mut reader: R) -> Vec<u8>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut tail: Vec<u8> = Vec::with_capacity(COMMAND_OUTPUT_TAIL_BYTES);
    let mut buf = vec![0u8; COMMAND_OUTPUT_TAIL_BYTES];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if n >= COMMAND_OUTPUT_TAIL_BYTES {
                    tail.clear();
                    tail.extend_from_slice(&buf[..n][n - COMMAND_OUTPUT_TAIL_BYTES..]);
                } else {
                    if tail.len() + n > COMMAND_OUTPUT_TAIL_BYTES {
                        let excess = tail.len() + n - COMMAND_OUTPUT_TAIL_BYTES;
                        tail.drain(..excess);
                    }
                    tail.extend_from_slice(&buf[..n]);
                }
            }
        }
    }
    tail
}

async fn join_reader(mut handle: tokio::task::JoinHandle<Vec<u8>>) -> Vec<u8> {
    match tokio::time::timeout(Duration::from_secs(2), &mut handle).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) | Err(_) => {
            handle.abort();
            Vec::new()
        }
    }
}

fn lossy_tail(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    text.trim().to_owned()
}

async fn run_command_check(cmd: &CommandCheckSpec, workspace: &Path) -> CheckOutcome {
    let name = if cmd.name.trim().is_empty() { cmd.program.clone() } else { cmd.name.clone() };
    let cwd = match resolve_command_cwd(workspace, cmd.cwd.as_deref()) {
        Ok(dir) => dir,
        Err(detail) => {
            return CheckOutcome::Review(VerificationCase { name, passed: false, detail, ..Default::default() });
        }
    };
    let mut builder = tokio::process::Command::new(&cmd.program);
    builder
        .args(&cmd.args)
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    builder.process_group(0);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW：桌面应用内跑验收命令不弹黑窗。
        builder.creation_flags(0x0800_0000);
    }
    let mut child = match builder.spawn() {
        Ok(child) => child,
        Err(e) => {
            return CheckOutcome::Review(VerificationCase {
                name,
                passed: false,
                detail: ::djg_l10n::t!("无法启动验证命令（{}）：{e}", cmd.program; e: e),
                ..Default::default()
            });
        }
    };
    let mut group_guard = ProcessGroupGuard(child.id());
    let stdout_task = child.stdout.take().map(|s| tokio::spawn(read_output_tail(s)));
    let stderr_task = child.stderr.take().map(|s| tokio::spawn(read_output_tail(s)));
    let timeout = Duration::from_secs(cmd.timeout_secs.max(1));
    let wait_result = tokio::time::timeout(timeout, child.wait()).await;
    match wait_result {
        Ok(Ok(status)) => {
            group_guard.0 = None;
            let out = match stdout_task {
                Some(h) => join_reader(h).await,
                None => Vec::new(),
            };
            let err = match stderr_task {
                Some(h) => join_reader(h).await,
                None => Vec::new(),
            };
            let code = status.code().unwrap_or(-1);
            let mut detail =
                ::djg_l10n::t!("退出码 {code}（预期 {expected}）"; code: code, expected: cmd.expected_exit_code);
            let out_s = lossy_tail(&out);
            let err_s = lossy_tail(&err);
            if !out_s.is_empty() {
                detail.push_str(&format!("; stdout: {out_s}"));
            }
            if !err_s.is_empty() {
                detail.push_str(&format!("; stderr: {err_s}"));
            }
            if code == cmd.expected_exit_code {
                CheckOutcome::Passed(VerificationCase { name, passed: true, detail, ..Default::default() })
            } else {
                CheckOutcome::Failed(VerificationCase { name, passed: false, detail, ..Default::default() })
            }
        }
        Ok(Err(e)) => {
            group_guard.0 = None;
            if let Some(h) = stdout_task {
                h.abort();
            }
            if let Some(h) = stderr_task {
                h.abort();
            }
            CheckOutcome::Review(VerificationCase {
                name,
                passed: false,
                detail: ::djg_l10n::t!("等待验证命令退出失败：{e}"; e: e),
                ..Default::default()
            })
        }
        Err(_) => {
            kill_process_group(child.id().unwrap_or(0));
            group_guard.0 = None;
            let _ = child.kill().await;
            let _ = child.wait().await;
            if let Some(h) = stdout_task {
                h.abort();
            }
            if let Some(h) = stderr_task {
                h.abort();
            }
            CheckOutcome::Review(VerificationCase {
                name: format!("command_timeout:{name}"),
                passed: false,
                detail: ::djg_l10n::t!("验证命令超时（{secs} 秒），已终止子进程。"; secs: cmd.timeout_secs),
                ..Default::default()
            })
        }
    }
}

async fn evaluate_inner(
    spec: &VerificationSpec,
    workspace: &Path,
    check_registry: Option<&CheckItemFn>,
) -> VerificationReport {
    let mut cases = Vec::new();
    let mut definite_failed = 0usize;
    let mut review_count = 0usize;
    for outcome in spec.expected_files.iter().map(|f| evaluate_expected_file(f, workspace)) {
        let (case, kind) = outcome.into_case();
        match kind {
            1 => definite_failed += 1,
            2 => review_count += 1,
            _ => {}
        }
        cases.push(case);
    }
    for item in &spec.check_items {
        let name = format!("check:{}", item.id);
        let custom = check_registry.and_then(|reg| reg(&item.id, &item.params, workspace));
        match custom.or_else(|| builtin_check_item(&item.id, &item.params, workspace)) {
            Some(mut case) => {
                if case.name.trim().is_empty() {
                    case.name = item.id.clone();
                }
                if case.passed {
                    cases.push(case);
                } else {
                    definite_failed += 1;
                    cases.push(case);
                }
            }
            None => {
                review_count += 1;
                cases.push(VerificationCase {
                    name,
                    passed: false,
                    detail: ::djg_l10n::t!("未注册的宿主检查项 ID：{}", item.id),
                    ..Default::default()
                });
            }
        }
    }
    for cmd in &spec.commands {
        let (case, kind) = run_command_check(cmd, workspace).await.into_case();
        match kind {
            1 => definite_failed += 1,
            2 => review_count += 1,
            _ => {}
        }
        cases.push(case);
    }
    if definite_failed > 0 {
        VerificationReport::failed(
            ::djg_l10n::t!("验证未通过：{failed} 项失败，{review} 项需人工检查，共 {total} 项。"; failed: definite_failed, review: review_count, total: cases.len()),
            cases,
        )
    } else if review_count > 0 {
        VerificationReport::needs_review(
            ::djg_l10n::t!("验证结果需人工检查：{review} 项无法自动确认，共 {total} 项。"; review: review_count, total: cases.len()),
            cases,
        )
    } else {
        VerificationReport::passed(::djg_l10n::t!("全部 {total} 项验证检查已通过。"; total: cases.len()), cases)
    }
}

/// 根据命令超时推算外层验证超时时长，保证单条命令自身超时先于外层整体超时触发。
pub fn recommended_verify_timeout(spec: &VerificationSpec) -> Duration {
    let max_cmd = spec.commands.iter().map(|c| c.timeout_secs).max().unwrap_or(DEFAULT_VERIFY_TIMEOUT.as_secs());
    Duration::from_secs(max_cmd.max(30).saturating_add(15))
}

/// 执行宿主验证规格，汇总 `VerificationReport`。校验不通过或整体超时也返回报告而不 panic：
/// 整体超时返回 `NeedsReview`，不会把未跑完的集合判成 `Passed`。
pub async fn evaluate_verification(
    spec: &VerificationSpec,
    workspace: &Path,
    check_registry: Option<&CheckItemFn>,
    verify_timeout: Duration,
) -> VerificationReport {
    if let Err(err) = spec.validate(workspace) {
        return VerificationReport::needs_review(
            ::djg_l10n::t!("验证配置无效：{err}"; err: err),
            vec![VerificationCase {
                name: "verification_spec".into(),
                passed: false,
                detail: err.0,
                ..Default::default()
            }],
        );
    }
    let timeout = if verify_timeout.is_zero() { DEFAULT_VERIFY_TIMEOUT } else { verify_timeout };
    match tokio::time::timeout(timeout, evaluate_inner(spec, workspace, check_registry)).await {
        Ok(report) => report,
        Err(_) => VerificationReport::needs_review(
            ::djg_l10n::t!("验证器整体超时（{ms} 毫秒）。"; ms: timeout.as_millis()),
            vec![VerificationCase {
                name: "verifier_timeout".into(),
                passed: false,
                detail: ::djg_l10n::t!("验证未在限定时间内完成，请人工核对。").to_owned(),
                ..Default::default()
            }],
        ),
    }
}

// ---- 运行事实与统一 RunEvidence 落盘辅助 ------------------------------------------------------------

/// 从会话事件里按精确 `run_id` 汇总的事实（回复步数、用量、工具与写入等）。
#[derive(Clone, Debug, Default)]
pub struct RunEventFacts {
    pub model_reply_count: u64,
    pub usage: Usage,
    pub cost: Option<CostSummary>,
    pub edited_files: Vec<String>,
    pub checkpoints: Vec<String>,
    pub tool_calls: u64,
    pub write_calls: u64,
    pub restrictions: Vec<String>,
    pub started_at_ms: i64,
    pub finished_at_ms: i64,
    pub last_event_seq: u64,
    pub loop_aborted: bool,
    pub status: Option<RunStatus>,
    pub message: String,
    pub failure: Option<FailureKind>,
}

fn push_last_str(list: &mut Vec<String>, value: &str) {
    list.retain(|item| item != value);
    list.push(value.to_owned());
}

/// 只统计 `ev.run_id == run_id` 的事件，避免把同会话上一轮的结果算进本轮。
pub fn run_event_facts(harness: &Harness, session: &Session, run_id: Uuid) -> RunEventFacts {
    let mut facts = RunEventFacts::default();
    let fallback_model = session.meta().model;
    for ev in session.events() {
        if ev.run_id != Some(run_id) {
            continue;
        }
        facts.last_event_seq = facts.last_event_seq.max(ev.seq);
        if facts.started_at_ms == 0 {
            facts.started_at_ms = ev.ts.timestamp_millis();
        }
        match &ev.kind {
            EventKind::AssistantMessage { finish, usage, model, .. } => {
                facts.model_reply_count += 1;
                if *finish == FinishReason::LoopAborted {
                    facts.loop_aborted = true;
                }
                if let Some(u) = usage {
                    facts.usage.add(u);
                    if let Some(m) = model.as_ref().or(fallback_model.as_ref())
                        && let Some(money) = harness.estimate_usage_cost(m, u)
                    {
                        crate::evidence::accumulate_cost(&mut facts.cost, money);
                    }
                }
            }
            EventKind::ToolCall { .. } => facts.tool_calls += 1,
            EventKind::ToolResult { name, content, is_error, display, .. } => {
                if *is_error {
                    facts.restrictions.push(format!("{name}: {content}"));
                } else if let Some(ToolDisplay::Diff { path, checkpoint, .. }) = display {
                    facts.write_calls += 1;
                    push_last_str(&mut facts.edited_files, path);
                    if let Some(cp) = checkpoint {
                        push_last_str(&mut facts.checkpoints, cp);
                    }
                } else if matches!(name.as_str(), "edit" | "write") {
                    facts.write_calls += 1;
                }
            }
            EventKind::TurnFinished { status, message, failure } => {
                facts.status = Some(*status);
                facts.message = message.clone();
                facts.failure = *failure;
                facts.finished_at_ms = ev.ts.timestamp_millis();
            }
            _ => {}
        }
    }
    facts
}

/// 统一的 `RunEvidence` 构造入参，供 SDK、CLI 与调度器共用同一落盘口径。
#[derive(Clone, Debug)]
pub struct TaskEvidenceInput {
    pub session_id: String,
    pub run_id: Uuid,
    pub workspace: PathBuf,
    pub prompt: String,
    pub status: RunStatus,
    pub failure: Option<FailureKind>,
    pub message: String,
    pub loop_aborted: bool,
    pub usage: Usage,
    pub cost: Option<CostSummary>,
    pub model_reply_count: u64,
    pub edited_files: Vec<String>,
    pub checkpoints: Vec<String>,
    pub tool_calls: u64,
    pub write_calls: u64,
    pub restrictions: Vec<String>,
    pub restriction_details: Vec<RestrictionDetail>,
    pub started_at_ms: i64,
    pub finished_at_ms: i64,
    pub last_event_seq: u64,
    pub verification: Option<VerificationReport>,
}

impl TaskEvidenceInput {
    pub fn from_facts(session: &Session, prompt: &str, run_id: Uuid, facts: &RunEventFacts) -> Self {
        let meta = session.meta();
        Self {
            session_id: meta.id,
            run_id,
            workspace: meta.workspace,
            prompt: prompt.to_owned(),
            status: facts.status.unwrap_or(RunStatus::Interrupted),
            failure: facts.failure,
            message: facts.message.clone(),
            loop_aborted: facts.loop_aborted,
            usage: facts.usage,
            cost: facts.cost.clone(),
            model_reply_count: facts.model_reply_count,
            edited_files: facts.edited_files.clone(),
            checkpoints: facts.checkpoints.clone(),
            tool_calls: facts.tool_calls,
            write_calls: facts.write_calls,
            restrictions: facts.restrictions.clone(),
            restriction_details: Vec::new(),
            started_at_ms: facts.started_at_ms,
            finished_at_ms: facts.finished_at_ms,
            last_event_seq: facts.last_event_seq,
            verification: None,
        }
    }
}

pub fn build_task_run_evidence(harness: &Harness, input: &TaskEvidenceInput) -> RunEvidence {
    let subtasks = harness.collect_subtask_evidence(&input.session_id, input.run_id);
    let workspace_conflicts = crate::WorkspaceWriteTracker::global().conflicts_for_run(&input.session_id, input.run_id);
    let mut needs_review = workspace_conflicts.iter().any(|c| !c.blocked);
    if input.verification.as_ref().is_some_and(|report| report.status == VerificationStatus::NeedsReview) {
        needs_review = true;
    }
    let totals_with_subtasks = RunDeliveryTotals::compute(
        &input.edited_files,
        &input.checkpoints,
        &input.usage,
        input.cost.as_ref(),
        input.tool_calls,
        input.write_calls,
        input.model_reply_count,
        &subtasks,
    );
    let (prompt_sha256, prompt_chars, prompt_excerpt) = RunEvidence::prompt_fingerprint(&input.prompt);
    let verification_timed_out = input.verification.as_ref().is_some_and(|v| {
        v.cases.iter().any(|c| c.name == "verifier_timeout" || c.name.starts_with("command_timeout:"))
    });
    let now_ms = chrono::Utc::now().timestamp_millis();
    RunEvidence {
        schema_version: 1,
        session_id: input.session_id.clone(),
        run_id: input.run_id,
        workspace: input.workspace.clone(),
        prompt_sha256,
        prompt_chars,
        prompt_excerpt,
        status: input.status,
        failure: input.failure,
        termination_reason: input.message.clone(),
        loop_aborted: input.loop_aborted,
        edited_files: input.edited_files.clone(),
        checkpoints: input.checkpoints.clone(),
        verification: input.verification.clone(),
        verification_timed_out,
        usage: input.usage,
        request_count: input.model_reply_count,
        cost: input.cost.clone(),
        tool_calls: input.tool_calls,
        write_calls: input.write_calls,
        restrictions: input.restrictions.clone(),
        restriction_details: input.restriction_details.clone(),
        subtasks: subtasks.clone(),
        totals_with_subtasks,
        workspace_conflicts,
        needs_review,
        started_at_ms: if input.started_at_ms > 0 { input.started_at_ms } else { now_ms },
        finished_at_ms: if input.finished_at_ms > 0 { input.finished_at_ms } else { now_ms },
        last_event_seq: input.last_event_seq,
        requirements: Vec::new(),
    }
}

pub fn save_task_run_evidence(harness: &Harness, input: &TaskEvidenceInput) -> std::io::Result<PathBuf> {
    let evidence = build_task_run_evidence(harness, input);
    harness.save_run_evidence(&evidence)
}

impl Default for TaskEvidenceInput {
    fn default() -> Self {
        Self {
            session_id: String::new(),
            run_id: Uuid::nil(),
            workspace: PathBuf::new(),
            prompt: String::new(),
            status: RunStatus::Interrupted,
            failure: None,
            message: String::new(),
            loop_aborted: false,
            usage: Usage::default(),
            cost: None,
            model_reply_count: 0,
            edited_files: Vec::new(),
            checkpoints: Vec::new(),
            tool_calls: 0,
            write_calls: 0,
            restrictions: Vec::new(),
            restriction_details: Vec::new(),
            started_at_ms: 0,
            finished_at_ms: 0,
            last_event_seq: 0,
            verification: None,
        }
    }
}

pub(crate) fn min_nonzero(a: u64, b: u64) -> u64 {
    match (a, b) {
        (0, x) | (x, 0) => x,
        (x, y) => x.min(y),
    }
}
