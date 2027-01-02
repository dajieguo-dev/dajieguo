//! 统一 SDK 任务运行器：范围/预算/时限 + 取证窗口内宿主验证 + 精确 `run_id` 证据落盘。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use djg_core::agent::VerificationOffer;
use djg_core::schedule::RunStatus;
use djg_core::task_spec::{
    CheckItemFn, TaskRunSpec, TaskRunSummary, evaluate_verification, recommended_verify_timeout,
    register_run_cost_limit, register_task_scope,
};
use djg_core::{Error, Result, Session, SessionBudgetSnapshot};

use crate::Client;

/// `run_task` 的可选参数；默认使用会话自身工作区、内置检查器与按命令超时推算的整体超时。
#[derive(Clone, Copy, Default)]
pub struct RunTaskOptions<'a> {
    pub workspace: Option<&'a Path>,
    pub check_registry: Option<&'a CheckItemFn>,
    pub verify_timeout: Option<Duration>,
    /// 默认 `false`：执行终态非 `Done` 时跳过验证器（验证记 `Unverified`，执行状态保留真实终态）。
    pub verify_on_non_done: bool,
}

/// 保证提前返回或 panic 时恢复会话原来的预算字段。
struct SessionBudgetGuard {
    session: Arc<Session>,
    snapshot: Option<SessionBudgetSnapshot>,
}

impl SessionBudgetGuard {
    fn restore_now(&mut self) -> Result<()> {
        if let Some(snapshot) = self.snapshot.take() {
            self.session.restore_run_budget(snapshot)?;
        }
        Ok(())
    }
}

impl Drop for SessionBudgetGuard {
    fn drop(&mut self) {
        let _ = self.restore_now();
    }
}

impl Client {
    /// 运行一轮受 `TaskRunSpec` 约束的任务并在同会话下一轮开始前完成宿主验证。
    ///
    /// `grade` 始终是验证报告自身的纯验证等级；没有配置 `verification` 时恒为 `Unverified`。
    /// 证据以精确 `target.run_id` 写入，桌面/CLI/SDK 都能按该 `run_id` 读回同一份 `verification`。
    pub async fn run_task(
        &self,
        session_id: &str,
        prompt: &str,
        spec: &TaskRunSpec,
        check_registry: Option<&CheckItemFn>,
    ) -> Result<TaskRunSummary> {
        self.run_task_with_options(
            session_id,
            prompt,
            spec,
            RunTaskOptions { check_registry, ..RunTaskOptions::default() },
        )
        .await
    }

    pub async fn run_task_with_options(
        &self,
        session_id: &str,
        prompt: &str,
        spec: &TaskRunSpec,
        options: RunTaskOptions<'_>,
    ) -> Result<TaskRunSummary> {
        let session = self.harness.session(session_id)?;
        let workspace: PathBuf = options.workspace.map(Path::to_path_buf).unwrap_or_else(|| session.meta().workspace);
        spec.validate(&workspace).map_err(|e| Error::msg(e.0))?;
        let root_id = session.meta().root_id();

        // 先注册范围/预算再提交消息，确保首轮及所有子任务的请求都受限。
        let budget_snapshot = session.set_run_budget(spec.budget.clone())?;
        let mut budget_guard = SessionBudgetGuard { session: session.clone(), snapshot: Some(budget_snapshot) };
        let scope_guard = spec.scope.clone().map(|scope| register_task_scope(&root_id, scope));
        let cost_guard = match spec.budget.as_ref().and_then(|b| b.budget_micros) {
            Some(micros) => Some(register_run_cost_limit(&root_id, micros).map_err(|e| Error::msg(e.0))?),
            None => None,
        };

        let has_verifier = spec.verification.is_some();
        let (mut collected, offer, target) =
            self.collect_unattended(session_id, prompt.to_owned(), has_verifier).await?;

        let should_verify = has_verifier && (options.verify_on_non_done || collected.outcome.status == RunStatus::Done);
        let verification = if !should_verify {
            // 验证被跳过：先恢复预算再交还取证窗口，避免下一轮读到本轮临时限制；范围留到树空闲后清理。
            budget_guard.restore_now()?;
            drop(offer);
            self.harness.wait_tree_idle(session_id).await;
            drop(scope_guard);
            drop(cost_guard);
            djg_core::VerificationReport::unverified()
        } else if let Some(vspec) = &spec.verification {
            match offer.and_then(VerificationOffer::claim) {
                Some(guard) => {
                    let timeout = options.verify_timeout.unwrap_or_else(|| recommended_verify_timeout(vspec));
                    // guard 留在当前异步任务里，跨整个 await 持有会话写权，防止下一轮在验证完成前起跑。
                    let report = evaluate_verification(vspec, guard.workspace(), options.check_registry, timeout).await;
                    budget_guard.restore_now()?;
                    drop(guard);
                    // 注意必须在 drop(guard) 之后等树空闲：guard 未释放时 Agent 状态仍占写锁，提前等待会自锁。
                    self.harness.wait_tree_idle(session_id).await;
                    drop(scope_guard);
                    drop(cost_guard);
                    report
                }
                None => {
                    budget_guard.restore_now()?;
                    drop(scope_guard);
                    drop(cost_guard);
                    djg_core::VerificationReport::needs_review(
                        ::djg_l10n::t!("运行证据不可用，无法执行宿主验证。"),
                        Vec::new(),
                    )
                }
            }
        } else {
            drop(offer);
            djg_core::VerificationReport::unverified()
        };
        drop(budget_guard);

        let report = self.finish_unattended(prompt, &mut collected, target.run_id, verification, None).await;
        let counts = self.harness.run_request_counts(target.run_id);
        let message = if report.outcome.message.is_empty() { None } else { Some(report.outcome.message.clone()) };
        Ok(TaskRunSummary::new(
            session_id.to_owned(),
            target.run_id,
            report.outcome.status,
            report.outcome.failure,
            message,
            report.verification,
            report.request_count,
            counts,
        ))
    }

    /// 在指定工作区新建会话并运行统一任务（等价于新建会话后调用 `run_task`）。
    pub async fn run_task_in_workspace(
        &self,
        workspace: &Path,
        prompt: &str,
        spec: &TaskRunSpec,
        check_registry: Option<&CheckItemFn>,
    ) -> Result<TaskRunSummary> {
        let session = self.new_session(workspace.to_path_buf())?;
        self.run_task(&session.id, prompt, spec, check_registry).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, ModelInfo, ModelRef, ProviderConfig,
        ProviderDirectory, StreamChunk,
    };
    use djg_core::VerificationStatus;
    use djg_core::store::MemoryStore;
    use djg_core::task_spec::{CommandCheckSpec, ExpectedFileSpec, ScopeSpec, VerificationSpec};
    use djg_core::{PermissionMode, RuntimeSettings, Tool, ToolContext, ToolKind, ToolOutput};

    struct MockProviders;
    impl ProviderDirectory for MockProviders {
        fn providers(&self) -> Vec<ProviderConfig> {
            vec![ProviderConfig {
                id: "mock".into(),
                name: "Mock".into(),
                protocol: "scripted".into(),
                base_url: "http://127.0.0.1".into(),
                api_key: None,
                api_key_env: None,
                headers: Default::default(),
                model_headers: Default::default(),
                keys: Vec::new(),
                models: vec![ModelInfo {
                    id: "m".into(),
                    name: Some("M".into()),
                    context_window: Some(32_768),
                    max_output_tokens: Some(1024),
                    listed_max_output_tokens: None,
                    reasoning: false,
                    images: false,
                    tools: false,
                    reasoning_efforts: Vec::new(),
                    input_price_per_m: None,
                    output_price_per_m: None,
                }],
                local: true,
                quirks: Default::default(),
            }]
        }
    }

    struct OkAdapter;
    #[async_trait::async_trait]
    impl LlmAdapter for OkAdapter {
        fn protocol(&self) -> &str {
            "scripted"
        }
        async fn list_models(&self, _: &ProviderConfig) -> std::result::Result<Vec<ModelInfo>, LlmError> {
            Ok(Vec::new())
        }
        async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            Ok(Box::pin(futures::stream::iter([
                Ok(StreamChunk::Text("完成".into())),
                Ok(StreamChunk::Finish(FinishReason::Stop)),
            ])))
        }
    }

    fn client() -> Client {
        let mut b = crate::minimal_builder(tokio::runtime::Handle::current())
            .store(Arc::new(MemoryStore::default()))
            .providers(Arc::new(MockProviders))
            .settings(|| RuntimeSettings {
                default_model: Some(ModelRef::new("mock", "m")),
                auto_title: false,
                max_retries: 0,
                ..Default::default()
            });
        b.adapter(Arc::new(OkAdapter));
        Client::from_harness(b.build())
    }

    fn cmd_spec(exit_code: i32) -> CommandCheckSpec {
        #[cfg(unix)]
        let (program, args) = ("sh", vec!["-c".to_owned(), format!("exit {exit_code}")]);
        #[cfg(windows)]
        let (program, args) = ("cmd", vec!["/C".to_owned(), format!("exit {exit_code}")]);
        CommandCheckSpec {
            name: format!("exit-{exit_code}"),
            program: program.into(),
            args,
            expected_exit_code: 0,
            timeout_secs: 5,
            cwd: None,
        }
    }

    #[tokio::test]
    async fn 连续两轮验证与运行号各自独立且精确落盘() {
        let dir = std::env::temp_dir().join(format!("djg-sdk-task-{}", djg_core::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let client = client();
        let session = client.new_session(dir.clone()).unwrap();
        let sid = session.id.clone();

        std::fs::write(dir.join("a.txt"), "a").unwrap();
        let spec_a = TaskRunSpec {
            verification: Some(VerificationSpec {
                expected_files: vec![ExpectedFileSpec::must_be_nonempty("a.txt")],
                commands: vec![cmd_spec(0)],
                check_items: Vec::new(),
            }),
            ..TaskRunSpec::default()
        };
        let a = client.run_task(&sid, "第一轮", &spec_a, None).await.unwrap();
        assert_eq!(a.status, RunStatus::Done);
        assert_eq!(a.grade, djg_core::VerificationGrade::Passed);
        assert!(a.is_delivered());

        std::fs::remove_file(dir.join("a.txt")).unwrap();
        let spec_b = TaskRunSpec {
            verification: Some(VerificationSpec { commands: vec![cmd_spec(1)], ..VerificationSpec::default() }),
            ..TaskRunSpec::default()
        };
        let b = client.run_task(&sid, "第二轮", &spec_b, None).await.unwrap();
        assert_ne!(a.run_id, b.run_id);
        assert_eq!(b.status, RunStatus::Done, "执行本身已完成，验证失败不改执行终态");
        assert_eq!(b.verification.status, VerificationStatus::Failed);
        assert_eq!(b.grade, djg_core::VerificationGrade::Failed);
        assert!(!b.is_delivered());

        // 无验证器：即使执行 Done，验证等级仍是 Unverified。
        let c = client.run_task(&sid, "第三轮", &TaskRunSpec::default(), None).await.unwrap();
        assert_eq!(c.status, RunStatus::Done);
        assert_eq!(c.grade, djg_core::VerificationGrade::Unverified);
        assert!(!c.is_delivered());
        assert_eq!(session.meta().run_budget, None);

        let ea = client.run_evidence(&sid, a.run_id).unwrap().expect("A 证据存在");
        let eb = client.run_evidence(&sid, b.run_id).unwrap().expect("B 证据存在");
        assert_eq!(ea.run_id, a.run_id);
        assert_eq!(eb.run_id, b.run_id);
        assert_eq!(ea.verification.as_ref().unwrap().status, a.verification.status);
        assert_eq!(eb.verification.as_ref().unwrap().status, b.verification.status);
        let _ = std::fs::remove_dir_all(&dir);
    }

    struct DummyEdit;
    #[async_trait::async_trait]
    impl Tool for DummyEdit {
        fn name(&self) -> &str {
            "edit"
        }
        fn description(&self) -> String {
            "edit".into()
        }
        fn parameters(&self) -> serde_json::Value {
            serde_json::json!({})
        }
        fn kind(&self) -> ToolKind {
            ToolKind::Edit
        }
        async fn execute(&self, _: serde_json::Value, _: ToolContext) -> ToolOutput {
            ToolOutput::ok("ok")
        }
    }

    #[tokio::test]
    async fn 子任务继承根会话范围且不扩权() {
        let client = client();
        let root = client.new_session(std::env::temp_dir()).unwrap();
        let child = client
            .harness()
            .create_child_session(&root.meta(), "call-1", "子任务".into(), "general", PermissionMode::Ask)
            .unwrap();
        let child_meta = child.meta();
        assert_eq!(child_meta.root_id(), root.id);
        let guard = register_task_scope(
            &root.id,
            ScopeSpec { writable_paths: Some(Vec::new()), allowed_hosts: None, forbid_interaction: true },
        );
        assert!(!client.harness().tool_visible(&DummyEdit, &child_meta), "子任务必须继承根会话的写入限制");
        drop(guard);
        assert!(client.harness().tool_visible(&DummyEdit, &child_meta), "根任务范围清理后子会话不再受限");
    }

    #[test]
    fn 执行失败与验证等级分离() {
        let summary = TaskRunSummary::new(
            "s".into(),
            uuid::Uuid::new_v4(),
            RunStatus::Failed,
            Some(djg_core::FailureKind::Budget),
            Some("预算不足".into()),
            djg_core::VerificationReport::unverified(),
            1,
            None,
        );
        assert_eq!(summary.status, RunStatus::Failed);
        assert_eq!(summary.grade, djg_core::VerificationGrade::Unverified);
        assert_eq!(summary.model_request_count, None);
    }
}

#[cfg(test)]
mod run_budget_effect_tests {
    use super::*;
    use crate::{ChunkStream, LlmAdapter, LlmError, LlmRequest, ModelInfo, ModelRef, ProviderConfig, StreamChunk};
    use djg_core::billing::{Grant, LedgerError, RequestLedger, RequestPlan};
    use djg_core::store::MemoryStore;
    use djg_core::task_spec::{BudgetSpec, TaskRunSpec};
    use futures::StreamExt as _;
    use std::time::Duration;

    struct RefusingLedger;
    impl RequestLedger for RefusingLedger {
        fn begin(&self, _: RequestPlan) -> std::result::Result<Grant, LedgerError> {
            Err(LedgerError::Refused("任务金额上限已达到".into()))
        }
    }

    struct PendingAdapter;
    #[async_trait::async_trait]
    impl LlmAdapter for PendingAdapter {
        fn protocol(&self) -> &str {
            "pending-proto"
        }
        async fn list_models(&self, _: &ProviderConfig) -> std::result::Result<Vec<ModelInfo>, LlmError> {
            Ok(Vec::new())
        }
        async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            Ok(Box::pin(
                futures::stream::once(async { Ok(StreamChunk::Text("开始".into())) }).chain(futures::stream::pending()),
            ))
        }
    }

    #[tokio::test]
    async fn 金额预算拒绝产生_failure_budget_且运行状态与验证分开() {
        struct PDir;
        impl djg_core::ProviderDirectory for PDir {
            fn providers(&self) -> Vec<ProviderConfig> {
                vec![ProviderConfig {
                    id: "p".into(),
                    name: "P".into(),
                    protocol: "pending-proto".into(),
                    base_url: "http://127.0.0.1".into(),
                    api_key: None,
                    api_key_env: None,
                    headers: Default::default(),
                    model_headers: Default::default(),
                    keys: Vec::new(),
                    models: vec![ModelInfo {
                        id: "m".into(),
                        name: None,
                        context_window: Some(32768),
                        max_output_tokens: Some(1024),
                        listed_max_output_tokens: None,
                        reasoning: false,
                        images: false,
                        tools: false,
                        reasoning_efforts: Vec::new(),
                        input_price_per_m: None,
                        output_price_per_m: None,
                    }],
                    local: true,
                    quirks: Default::default(),
                }]
            }
        }
        let mut b = crate::minimal_builder(tokio::runtime::Handle::current())
            .store(Arc::new(MemoryStore::default()))
            .providers(Arc::new(PDir))
            .ledger(Arc::new(RefusingLedger))
            .settings(|| djg_core::RuntimeSettings {
                default_model: Some(ModelRef::new("p", "m")),
                auto_title: false,
                max_retries: 0,
                ..Default::default()
            });
        b.adapter(Arc::new(PendingAdapter));
        let client = Client::from_harness(b.build());
        let session = client.new_session(std::env::temp_dir()).unwrap();
        let summary = client.run_task(&session.id, "花钱", &TaskRunSpec::default(), None).await.unwrap();
        assert_eq!(summary.status, RunStatus::Failed);
        assert_eq!(summary.failure, Some(djg_core::FailureKind::Budget));
        assert_eq!(summary.grade, djg_core::VerificationGrade::Unverified);
        assert!(!summary.is_delivered());
    }

    #[tokio::test]
    async fn 单轮_timeout_budget_覆盖全局并在运行后恢复() {
        struct PDir;
        impl djg_core::ProviderDirectory for PDir {
            fn providers(&self) -> Vec<ProviderConfig> {
                vec![ProviderConfig {
                    id: "p".into(),
                    name: "P".into(),
                    protocol: "pending-proto".into(),
                    base_url: "http://127.0.0.1".into(),
                    api_key: None,
                    api_key_env: None,
                    headers: Default::default(),
                    model_headers: Default::default(),
                    keys: Vec::new(),
                    models: vec![ModelInfo {
                        id: "m".into(),
                        name: None,
                        context_window: Some(32768),
                        max_output_tokens: Some(1024),
                        listed_max_output_tokens: None,
                        reasoning: false,
                        images: false,
                        tools: false,
                        reasoning_efforts: Vec::new(),
                        input_price_per_m: None,
                        output_price_per_m: None,
                    }],
                    local: true,
                    quirks: Default::default(),
                }]
            }
        }
        let mut b = crate::minimal_builder(tokio::runtime::Handle::current())
            .store(Arc::new(MemoryStore::default()))
            .providers(Arc::new(PDir))
            .settings(|| djg_core::RuntimeSettings {
                default_model: Some(ModelRef::new("p", "m")),
                auto_title: false,
                max_retries: 0,
                turn_timeout_secs: 0,
                ..Default::default()
            });
        b.adapter(Arc::new(PendingAdapter));
        let client = Client::from_harness(b.build());
        let session = client.new_session(std::env::temp_dir()).unwrap();
        let spec = TaskRunSpec {
            budget: Some(BudgetSpec { timeout_secs: Some(1), token_budget: Some(50_000), ..Default::default() }),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        let summary = tokio::time::timeout(Duration::from_secs(8), client.run_task(&session.id, "hang", &spec, None))
            .await
            .expect("单轮预算超时必须在几秒内结束")
            .unwrap();
        assert_eq!(summary.status, RunStatus::Interrupted, "{summary:?}");
        assert_eq!(summary.grade, djg_core::VerificationGrade::Unverified);
        assert!(start.elapsed() < Duration::from_secs(6));
        let meta = session.meta();
        assert_eq!(meta.run_budget, None);
        assert_eq!(meta.token_budget, None);
    }
}
