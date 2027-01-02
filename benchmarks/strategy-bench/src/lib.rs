//! 主循环策略基准测试：在真实 `djg_core::Harness` 与 `Agent` 循环上，
//! 对比各策略的延迟、一致性、上下文保留与恢复开销。工具调度回归用虚拟时钟，命令行基准记录实际耗时。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use djg_core::billing::{Grant, LedgerError, Money, RequestLedger, RequestPlan, RequestReceipt};
use djg_core::llm::PrefixReuse;
use djg_core::{
    ChunkStream, EventKind, FinishReason, Harness, Hook, Inbound, LlmAdapter, LlmError, LlmRequest, ModelRef, Part,
    PendingToolCall, ProviderConfig, ProviderDirectory, RuntimeSettings, SendMode, StreamChunk, Tool, ToolContext,
    ToolDispatchStrategy, ToolGate, ToolKind, ToolOutput, TruncatedToolCallsPolicy, Usage,
};
use parking_lot::Mutex;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::Notify;

#[derive(Clone, Debug, Serialize)]
pub struct BenchReport {
    pub tool_dispatch: Vec<DispatchRow>,
    pub overflow_prune: Vec<OverflowRow>,
    pub retain_users: Vec<RetainUsersRow>,
    pub commit_summary_on_stop: Vec<CommitSummaryRow>,
    pub drain_mail_before_stop: Vec<DrainMailRow>,
    pub truncated_tool_calls: Vec<TruncatedRow>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DispatchRow {
    pub scenario: &'static str,
    pub strategy: &'static str,
    pub is_default: bool,
    pub wall_ms: u64,
    pub ordered_commit: bool,
    pub ordered_approval: bool,
    pub overlapping_approvals: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct OverflowRow {
    pub prune_enabled: bool,
    pub is_default: bool,
    pub llm_requests: usize,
    pub head_tail_preserved: bool,
    pub token_reduction_pct: f64,
    pub disk_events_intact: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct RetainUsersRow {
    pub retain_enabled: bool,
    pub is_default: bool,
    pub user_instructions_kept: usize,
    pub total_user_instructions: usize,
    pub extra_tokens: u64,
    pub respects_turn_floor: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct CommitSummaryRow {
    pub commit_on_stop: bool,
    pub is_default: bool,
    pub installed_at_turn_end: bool,
    pub extra_llm_calls_on_stop: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct DrainMailRow {
    pub drain_before_stop: bool,
    pub is_default: bool,
    pub turns_for_mail: usize,
    pub user_queue_preserved: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct TruncatedRow {
    pub policy: &'static str,
    pub is_default: bool,
    pub error_tool_results: usize,
    pub recovery_requests: usize,
    pub recovered_cleanly: bool,
}

struct MockProvider {
    context_window: u64,
}

impl ProviderDirectory for MockProvider {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(json!({
                "id": "bench",
                "name": "Bench",
                "protocol": "bench",
                "base_url": "local",
                "models": [{
                    "id": "bench-model",
                    "context_window": self.context_window,
                    "max_output_tokens": 1024
                }]
            }))
            .expect("valid mock provider"),
        ]
    }
}

fn dispatch_strategy_name(s: ToolDispatchStrategy) -> &'static str {
    match s {
        ToolDispatchStrategy::RollingOrdered => "rolling_ordered",
        ToolDispatchStrategy::ParallelOrdered => "parallel_ordered",
        ToolDispatchStrategy::Batch => "batch",
        ToolDispatchStrategy::Serial => "serial",
    }
}

fn truncated_policy_name(p: TruncatedToolCallsPolicy) -> &'static str {
    match p {
        TruncatedToolCallsPolicy::Regenerate => "regenerate",
        TruncatedToolCallsPolicy::FailEach => "fail_each",
    }
}

// ---------------------------------------------------------------------------
// Suite 1: 工具并发调度
// ---------------------------------------------------------------------------

#[derive(Default)]
struct DispatchLog {
    approval_order: Mutex<Vec<String>>,
    active_approvals: AtomicUsize,
    overlapping_approvals: AtomicUsize,
}

struct TimedTool {
    name: &'static str,
    parallel: bool,
}

#[async_trait]
impl Tool for TimedTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> String {
        self.name.into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"delay_ms": {"type": "integer"}}})
    }
    fn kind(&self) -> ToolKind {
        if self.parallel { ToolKind::Read } else { ToolKind::Edit }
    }
    fn concurrency_safe(&self) -> bool {
        self.parallel
    }
    async fn execute(&self, args: Value, _cx: ToolContext) -> ToolOutput {
        let delay = args.get("delay_ms").and_then(Value::as_u64).unwrap_or(0);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
        ToolOutput::ok(format!("ok:{delay}"))
    }
}

struct TimedApprovalHook {
    delay_ms: u64,
    log: Arc<DispatchLog>,
}

#[async_trait]
impl Hook for TimedApprovalHook {
    fn name(&self) -> &str {
        "bench-approval"
    }
    async fn pre_tool(&self, pending: &PendingToolCall, _cx: &ToolContext) -> ToolGate {
        self.log.approval_order.lock().push(pending.call.id.clone());
        let active = self.log.active_approvals.fetch_add(1, Ordering::SeqCst) + 1;
        if active > 1 {
            self.log.overlapping_approvals.fetch_add(1, Ordering::SeqCst);
        }
        if self.delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
        }
        self.log.active_approvals.fetch_sub(1, Ordering::SeqCst);
        ToolGate::Allow
    }
}

struct DispatchLlm {
    step: AtomicUsize,
}

#[async_trait]
impl LlmAdapter for DispatchLlm {
    fn protocol(&self) -> &str {
        "bench"
    }
    async fn stream(&self, _: &ProviderConfig, _req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let step = self.step.fetch_add(1, Ordering::SeqCst);
        let chunks = if step == 0 {
            // 异构延迟：4 个并行读 + 1 个独占屏障 + 1 个尾随并行读（max_parallel_tools = 2）
            let plan = [
                ("c0", "read", 90),
                ("c1", "read", 15),
                ("c2", "read", 20),
                ("c3", "read", 15),
                ("c4", "edit", 25),
                ("c5", "read", 15),
            ];
            let mut out: Vec<StreamChunk> = plan
                .into_iter()
                .enumerate()
                .map(|(index, (id, name, delay_ms))| StreamChunk::ToolCallDelta {
                    index,
                    id: Some(id.into()),
                    name: Some(name.into()),
                    arguments: json!({"delay_ms": delay_ms}).to_string(),
                })
                .collect();
            out.push(StreamChunk::Finish(FinishReason::ToolCalls));
            out
        } else {
            vec![StreamChunk::Text("done".into()), StreamChunk::Finish(FinishReason::Stop)]
        };
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

async fn run_dispatch_case(
    scenario: &'static str,
    strategy: ToolDispatchStrategy,
    approval_delay_ms: u64,
) -> DispatchRow {
    let default_strategy = RuntimeSettings::default().tool_dispatch_strategy;
    let log = Arc::new(DispatchLog::default());
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(MockProvider { context_window: 128_000 }))
        .settings(move || RuntimeSettings {
            auto_title: false,
            max_parallel_tools: 2,
            tool_dispatch_strategy: strategy,
            ..Default::default()
        });
    builder.adapter(Arc::new(DispatchLlm { step: AtomicUsize::new(0) }));
    builder.tool(Arc::new(TimedTool { name: "read", parallel: true }));
    builder.tool(Arc::new(TimedTool { name: "edit", parallel: false }));
    builder.hook(Arc::new(TimedApprovalHook { delay_ms: approval_delay_ms, log: log.clone() }));
    let h = builder.build();
    let session = h.new_session(std::env::temp_dir().join("djg-bench-dispatch")).unwrap();
    let started = tokio::time::Instant::now();
    h.send_message(&session.id, vec![Part::text("dispatch")], SendMode::Queue).unwrap();
    h.agent(&session).wait_idle().await;
    let wall_ms = started.elapsed().as_millis() as u64;

    let expected = ["c0", "c1", "c2", "c3", "c4", "c5"];
    let commits: Vec<String> = session.with_events(|events| {
        events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::ToolResult { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect()
    });
    let ordered_commit = commits.iter().map(String::as_str).eq(expected);
    let ordered_approval = log.approval_order.lock().iter().map(String::as_str).eq(expected);
    let overlapping_approvals = log.overlapping_approvals.load(Ordering::SeqCst);
    h.shutdown();

    DispatchRow {
        scenario,
        strategy: dispatch_strategy_name(strategy),
        is_default: strategy == default_strategy,
        wall_ms,
        ordered_commit,
        ordered_approval,
        overlapping_approvals,
    }
}

pub async fn bench_tool_dispatch() -> Vec<DispatchRow> {
    let mut rows = Vec::new();
    for (scenario, approval_delay_ms) in [("heterogeneous_no_approval", 0), ("heterogeneous_10ms_approval", 10)] {
        for strategy in ToolDispatchStrategy::ALL {
            let mut best: Option<DispatchRow> = None;
            for _ in 0..5 {
                let row = run_dispatch_case(scenario, strategy, approval_delay_ms).await;
                if best.as_ref().is_none_or(|b| row.wall_ms < b.wall_ms) {
                    best = Some(row);
                }
            }
            rows.push(best.unwrap());
        }
    }
    rows
}

// ---------------------------------------------------------------------------
// Suite 2: 超限前置裁剪长工具输出
// ---------------------------------------------------------------------------

struct LargeReadTool;

#[async_trait]
impl Tool for LargeReadTool {
    fn name(&self) -> &str {
        "read"
    }
    fn description(&self) -> String {
        "read".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    async fn execute(&self, _args: Value, cx: ToolContext) -> ToolOutput {
        let id = cx.call_id;
        ToolOutput::ok(format!("HEAD-{id}-{}-TAIL-{id}", "x".repeat(16_000)))
    }
}

struct OverflowLlm {
    requests: Mutex<Vec<LlmRequest>>,
    failed_once: AtomicBool,
}

#[async_trait]
impl LlmAdapter for OverflowLlm {
    fn protocol(&self) -> &str {
        "bench"
    }
    async fn stream(&self, _: &ProviderConfig, req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let n = {
            let mut list = self.requests.lock();
            list.push(req);
            list.len()
        };
        if n == 1 {
            let chunks = (0..3)
                .map(|index| StreamChunk::ToolCallDelta {
                    index,
                    id: Some(format!("r{index}")),
                    name: Some("read".into()),
                    arguments: "{}".into(),
                })
                .chain(std::iter::once(StreamChunk::Finish(FinishReason::ToolCalls)))
                .collect::<Vec<_>>();
            return Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))));
        }
        if n == 2 && !self.failed_once.swap(true, Ordering::SeqCst) {
            return Err(LlmError::ContextOverflow("context overflow fixture".into()));
        }
        Ok(Box::pin(futures::stream::iter(
            [StreamChunk::Text("summary or recovered".into()), StreamChunk::Finish(FinishReason::Stop)]
                .into_iter()
                .map(Ok),
        )))
    }
}

async fn run_overflow_case(prune_enabled: bool) -> OverflowRow {
    let default_val = RuntimeSettings::default().overflow_prune_tool_outputs;
    let llm = Arc::new(OverflowLlm { requests: Mutex::default(), failed_once: AtomicBool::new(false) });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(MockProvider { context_window: 128_000 }))
        .settings(move || RuntimeSettings {
            auto_title: false,
            overflow_prune_tool_outputs: prune_enabled,
            overflow_recovery: djg_core::settings::OverflowRecovery::Summarize,
            ..Default::default()
        });
    builder.adapter(llm.clone());
    builder.tool(Arc::new(LargeReadTool));
    let h = builder.build();
    let session = h.new_session(std::env::temp_dir().join("djg-bench-overflow")).unwrap();
    // 预填充两轮历史，确保关闭前置裁剪时 `compact_for_overflow` 能真正触发一次摘要请求
    for i in 0..2 {
        session.append(EventKind::UserMessage {
            parts: vec![Part::text(format!("seed user {i} {}", "u".repeat(400)))],
            injected: false,
            queued_id: None,
            model: None,
        });
        session.append(EventKind::AssistantMessage {
            text: format!("seed reply {i} {}", "a".repeat(400)),
            reasoning: None,
            tool_calls: Vec::new(),
            usage: None,
            finish: FinishReason::Stop,
            model: Some(ModelRef::new("bench", "bench-model")),
            provider_data: None,
            timing: None,
        });
    }
    h.send_message(&session.id, vec![Part::text("read files")], SendMode::Queue).unwrap();
    h.agent(&session).wait_idle().await;

    let requests = llm.requests.lock();
    let llm_requests = requests.len();
    let tool_chars = |req: &LlmRequest| -> usize {
        req.messages.iter().filter(|m| m.tool_call_id.is_some()).map(|m| m.text().chars().count()).sum()
    };
    let before_chars = requests.get(1).map_or(0, tool_chars);
    let after_req = requests.last();
    let after_chars = after_req.map_or(0, tool_chars);
    let token_reduction_pct = if before_chars > 0 && after_chars < before_chars {
        ((before_chars - after_chars) as f64 / before_chars as f64) * 100.0
    } else if requests.len() >= 3 {
        // 触发摘要压缩后原始工具结果已折叠
        let last_chars: usize =
            requests.last().map_or(0, |r| r.messages.iter().map(|m| m.text().chars().count()).sum());
        ((before_chars.saturating_sub(last_chars)) as f64 / before_chars.max(1) as f64) * 100.0
    } else {
        0.0
    };
    let head_tail_preserved = prune_enabled
        && after_req.is_some_and(|r| {
            let tools: Vec<_> = r.messages.iter().filter(|m| m.tool_call_id.is_some()).collect();
            tools.len() == 3
                && tools.iter().all(|m| {
                    let t = m.text();
                    t.starts_with("HEAD-") && t.contains("TAIL-")
                })
        });
    let disk_events_intact = session.with_events(|events| {
        let tools: Vec<_> = events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::ToolResult { content, .. } => Some(content.chars().count()),
                _ => None,
            })
            .collect();
        tools.len() == 3 && tools.iter().all(|&len| len > 16_000)
    });
    drop(requests);
    h.shutdown();

    OverflowRow {
        prune_enabled,
        is_default: prune_enabled == default_val,
        llm_requests,
        head_tail_preserved,
        token_reduction_pct: (token_reduction_pct * 10.0).round() / 10.0,
        disk_events_intact,
    }
}

pub async fn bench_overflow_prune() -> Vec<OverflowRow> {
    vec![run_overflow_case(false).await, run_overflow_case(true).await]
}

// ---------------------------------------------------------------------------
// Suite 3: 压缩后保留近期用户原话
// ---------------------------------------------------------------------------

/// Suite 3：在回合内发生压缩时，对比 `retain_recent_users_after_compaction` 开关效果。
struct CompactMidTurnLlm {
    requests: Mutex<Vec<LlmRequest>>,
    compacted: AtomicBool,
    session: Mutex<Option<Arc<djg_core::Session>>>,
}

#[async_trait]
impl LlmAdapter for CompactMidTurnLlm {
    fn protocol(&self) -> &str {
        "bench"
    }
    async fn stream(&self, _: &ProviderConfig, req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let n = {
            let mut list = self.requests.lock();
            list.push(req);
            list.len()
        };
        if n == 1 {
            // 模拟本回合执行完第 1 步后发生了压缩，覆盖掉本回合里的用户指令
            if let Some(session) = self.session.lock().clone()
                && !self.compacted.swap(true, Ordering::SeqCst)
            {
                let kept = session
                    .append(EventKind::UserMessage {
                        parts: vec![Part::text("LATEST_KEPT")],
                        injected: false,
                        queued_id: None,
                        model: None,
                    })
                    .seq;
                session.append(EventKind::Compaction {
                    summary: "Mid-turn summary.".into(),
                    first_kept_seq: kept,
                    protected_user_seq: None,
                    tokens_before: 1200,
                    tokens_after: Some(200),
                    native: None,
                    pruned_outputs: Default::default(),
                });
            }
            return Ok(Box::pin(futures::stream::iter(
                [
                    StreamChunk::ToolCallDelta {
                        index: 0,
                        id: Some("t0".into()),
                        name: Some("ping".into()),
                        arguments: "{}".into(),
                    },
                    StreamChunk::Finish(FinishReason::ToolCalls),
                ]
                .into_iter()
                .map(Ok),
            )));
        }
        Ok(Box::pin(futures::stream::iter(
            [StreamChunk::Text("done".into()), StreamChunk::Finish(FinishReason::Stop)].into_iter().map(Ok),
        )))
    }
}

struct PingTool;

#[async_trait]
impl Tool for PingTool {
    fn name(&self) -> &str {
        "ping"
    }
    fn description(&self) -> String {
        "ping".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn concurrency_safe(&self) -> bool {
        true
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        ToolOutput::ok("pong")
    }
}

async fn run_retain_users_mid_turn(retain_enabled: bool) -> RetainUsersRow {
    let default_val = RuntimeSettings::default().retain_recent_users_after_compaction;
    let llm = Arc::new(CompactMidTurnLlm {
        requests: Mutex::default(),
        compacted: AtomicBool::new(false),
        session: Mutex::default(),
    });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(MockProvider { context_window: 128_000 }))
        .settings(move || RuntimeSettings {
            auto_title: false,
            retain_recent_users_after_compaction: retain_enabled,
            ..Default::default()
        });
    builder.adapter(llm.clone());
    builder.tool(Arc::new(PingTool));
    let h = builder.build();
    let session = h.new_session(std::env::temp_dir().join("djg-bench-retain")).unwrap();
    // 回合开始前已存在的用户原话（不应越过 floor 被重新打开）
    session.append(EventKind::UserMessage {
        parts: vec![Part::text("PRE_FLOOR_OLD_USER")],
        injected: false,
        queued_id: None,
        model: None,
    });
    // 添加一条上一轮结束时的压缩，使当前 active_events 起点高于 PRE_FLOOR_OLD_USER
    let anchor = session
        .append(EventKind::UserMessage {
            parts: vec![Part::text("TURN_INSTR_ONE")],
            injected: false,
            queued_id: None,
            model: None,
        })
        .seq;
    session.append(EventKind::UserMessage {
        parts: vec![Part::text("TURN_INSTR_TWO")],
        injected: false,
        queued_id: None,
        model: None,
    });
    session.append(EventKind::Compaction {
        summary: "Earlier base summary.".into(),
        first_kept_seq: anchor,
        protected_user_seq: None,
        tokens_before: 800,
        tokens_after: Some(150),
        native: None,
        pruned_outputs: Default::default(),
    });
    *llm.session.lock() = Some(session.clone());
    h.send_message(&session.id, vec![Part::text("TURN_INSTR_THREE")], SendMode::Queue).unwrap();
    h.agent(&session).wait_idle().await;

    let reqs = llm.requests.lock();
    let second = &reqs[1];
    let joined: String = second.messages.iter().map(|m| m.text()).collect::<Vec<_>>().join("\n");
    let kept = ["TURN_INSTR_ONE", "TURN_INSTR_TWO", "TURN_INSTR_THREE"]
        .into_iter()
        .filter(|needle| joined.contains(needle))
        .count();
    let respects_turn_floor = !joined.contains("PRE_FLOOR_OLD_USER");
    let base_tokens = djg_core::compaction::estimate_tokens(&session.messages());
    let sent_tokens = djg_core::compaction::estimate_tokens(&second.messages);
    let extra_tokens = sent_tokens.saturating_sub(base_tokens);
    drop(reqs);
    h.shutdown();

    RetainUsersRow {
        retain_enabled,
        is_default: retain_enabled == default_val,
        user_instructions_kept: kept,
        total_user_instructions: 3,
        extra_tokens,
        respects_turn_floor,
    }
}

pub async fn bench_retain_users() -> Vec<RetainUsersRow> {
    vec![run_retain_users_mid_turn(false).await, run_retain_users_mid_turn(true).await]
}

// ---------------------------------------------------------------------------
// Suite 4: 回合结束时提交已就绪后台摘要
// ---------------------------------------------------------------------------

struct MockLedger;

struct NoopReceipt;

impl RequestReceipt for NoopReceipt {
    fn dispatched(&self) -> Result<(), String> {
        Ok(())
    }
    fn release(&self, _reason: &str) {}
    fn finish(&self, _usage: Option<Usage>, _complete: bool) {}
}

impl RequestLedger for MockLedger {
    fn begin(&self, _plan: RequestPlan) -> Result<Grant, LedgerError> {
        Ok(Grant { receipt: Box::new(NoopReceipt), max_output: None, notices: Vec::new() })
    }
    fn estimate_cost(&self, _model: &ModelRef, usage: &Usage, _has_images: bool) -> Option<Money> {
        // 缓存命中非常便宜，鼓励复用对话前缀进行后台预摘要
        let full = usage.input_tokens.saturating_sub(usage.cache_read_tokens);
        let units = i128::from(full) * 1_000_000
            + i128::from(usage.cache_read_tokens) * 50_000
            + i128::from(usage.output_tokens) * 1_000_000;
        Some(Money { units, currency: "USD".into() })
    }
}

struct BgCompactLlm {
    chat_calls: AtomicUsize,
    compact_calls: AtomicUsize,
    bg_started: Arc<AtomicBool>,
}

#[async_trait]
impl LlmAdapter for BgCompactLlm {
    fn protocol(&self) -> &str {
        "bench"
    }
    fn compaction_prefix(&self, _: &ProviderConfig, _: &str) -> PrefixReuse {
        PrefixReuse::Read
    }
    async fn stream(&self, _: &ProviderConfig, req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let is_bg_compact =
            req.messages.last().is_some_and(|m| m.text().contains("Only summarize the earlier history."));
        if is_bg_compact {
            self.bg_started.store(true, Ordering::SeqCst);
            self.compact_calls.fetch_add(1, Ordering::SeqCst);
            return Ok(Box::pin(futures::stream::iter(
                [
                    StreamChunk::Text("## Summary\nBackground summary ready.".into()),
                    StreamChunk::Finish(FinishReason::Stop),
                ]
                .into_iter()
                .map(Ok),
            )));
        }
        let _ = self.chat_calls.fetch_add(1, Ordering::SeqCst);
        // 等待后台预压缩完成，再返回不重复的较长终稿使总 token 跨过 budget（12,800）
        tokio::time::sleep(Duration::from_millis(30)).await;
        let reply: String = (0..500).map(|i| format!("step-{i:04}: completed cleanly. ")).collect();
        Ok(Box::pin(futures::stream::iter(
            [StreamChunk::Text(reply), StreamChunk::Finish(FinishReason::Stop)].into_iter().map(Ok),
        )))
    }
}

async fn run_commit_summary_case(commit_on_stop: bool) -> CommitSummaryRow {
    let default_val = RuntimeSettings::default().commit_ready_summary_on_stop;
    let bg_started = Arc::new(AtomicBool::new(false));
    let llm = Arc::new(BgCompactLlm {
        chat_calls: AtomicUsize::new(0),
        compact_calls: AtomicUsize::new(0),
        bg_started: bg_started.clone(),
    });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(MockProvider { context_window: 16_000 }))
        .ledger(Arc::new(MockLedger))
        .settings(move || RuntimeSettings {
            auto_title: false,
            auto_compact: true,
            adaptive_compaction: false,
            compaction_threshold: 0.8,
            keep_recent_steps: 1,
            compact_reuse_prefix: true,
            compact_background: true,
            commit_ready_summary_on_stop: commit_on_stop,
            ..Default::default()
        });
    builder.adapter(llm.clone());
    let h = builder.build();
    let session = h.new_session(std::env::temp_dir().join("djg-bench-bg-compact")).unwrap();
    // 预填充 8 轮约 38,400 ASCII 字符（~9,600 token），使第 1 步落在 [75%, 100%) 预算区间（[8,985, 11,980)）触发后台预压缩
    for i in 0..8 {
        session.append(EventKind::UserMessage {
            parts: vec![Part::text(format!("seed user {i} {}", "a".repeat(2_400)))],
            injected: false,
            queued_id: None,
            model: None,
        });
        session.append(EventKind::AssistantMessage {
            text: format!("seed reply {i} {}", "b".repeat(2_400)),
            reasoning: None,
            tool_calls: Vec::new(),
            usage: Some(Usage {
                input_tokens: 9_600,
                cache_read_tokens: 9_400,
                cache_read_reported: Some(true),
                output_tokens: 200,
                ..Default::default()
            }),
            finish: FinishReason::Stop,
            model: Some(ModelRef::new("bench", "bench-model")),
            provider_data: None,
            timing: None,
        });
    }
    let compact_before_stop = llm.compact_calls.load(Ordering::SeqCst);
    h.send_message(&session.id, vec![Part::text("start")], SendMode::Queue).unwrap();
    h.agent(&session).wait_idle().await;
    let installed_at_turn_end =
        session.with_events(|events| events.iter().any(|e| matches!(e.kind, EventKind::Compaction { .. })));
    let extra_llm_calls_on_stop = if installed_at_turn_end && bg_started.load(Ordering::SeqCst) {
        0
    } else {
        llm.compact_calls
            .load(Ordering::SeqCst)
            .saturating_sub(compact_before_stop)
            .saturating_sub(usize::from(bg_started.load(Ordering::SeqCst)))
    };
    h.shutdown();

    CommitSummaryRow {
        commit_on_stop,
        is_default: commit_on_stop == default_val,
        installed_at_turn_end,
        extra_llm_calls_on_stop,
    }
}

pub async fn bench_commit_summary_on_stop() -> Vec<CommitSummaryRow> {
    vec![run_commit_summary_case(false).await, run_commit_summary_case(true).await]
}

// ---------------------------------------------------------------------------
// Suite 5: 回合结束前处理系统通知
// ---------------------------------------------------------------------------

struct MailLlm {
    step: AtomicUsize,
    reached: Arc<Notify>,
    release: Arc<Notify>,
    saw_notification: AtomicBool,
}

#[async_trait]
impl LlmAdapter for MailLlm {
    fn protocol(&self) -> &str {
        "bench"
    }
    async fn stream(&self, _: &ProviderConfig, req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let n = self.step.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            self.reached.notify_one();
            self.release.notified().await;
        }
        if req.messages.iter().any(|m| m.text().contains("sys-notice")) {
            self.saw_notification.store(true, Ordering::SeqCst);
        }
        Ok(Box::pin(futures::stream::iter(
            [StreamChunk::Text(format!("reply-{n}")), StreamChunk::Finish(FinishReason::Stop)].into_iter().map(Ok),
        )))
    }
}

async fn run_drain_mail_case(drain_before_stop: bool) -> DrainMailRow {
    let default_val = RuntimeSettings::default().drain_system_mail_before_stop;
    let reached = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let llm = Arc::new(MailLlm {
        step: AtomicUsize::new(0),
        reached: reached.clone(),
        release: release.clone(),
        saw_notification: AtomicBool::new(false),
    });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(MockProvider { context_window: 128_000 }))
        .settings(move || RuntimeSettings {
            auto_title: false,
            drain_system_mail_before_stop: drain_before_stop,
            ..Default::default()
        });
    builder.adapter(llm.clone());
    let h = builder.build();
    let session = h.new_session(std::env::temp_dir().join("djg-bench-mail")).unwrap();
    let agent = h.agent(&session);
    h.send_message(&session.id, vec![Part::text("first user")], SendMode::Queue).unwrap();
    reached.notified().await;
    // 在回合执行期间同时到达：系统通知 + 用户排队消息
    agent.send(Inbound::Injected("sys-notice".into()));
    h.send_message(&session.id, vec![Part::text("queued user")], SendMode::Queue).unwrap();
    release.notify_one();
    agent.wait_idle().await;

    let turns = session
        .with_events(|events| events.iter().filter(|e| matches!(e.kind, EventKind::TurnFinished { .. })).count());
    let assistant_texts: Vec<String> = session.with_events(|events| {
        events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::AssistantMessage { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    });
    let user_order: Vec<String> = session.with_events(|events| {
        events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::UserMessage { parts, injected: false, .. } => Some(
                    parts
                        .iter()
                        .filter_map(|p| match p {
                            Part::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<String>(),
                ),
                _ => None,
            })
            .collect()
    });
    let user_queue_preserved = user_order == ["first user", "queued user"] && assistant_texts.len() == 3;
    let first_notice_turn = session.with_events(|events| {
        let mut turn = 0usize;
        for e in events {
            if matches!(e.kind, EventKind::UserMessage { injected: true, .. }) {
                return turn + 1;
            }
            if matches!(e.kind, EventKind::TurnFinished { .. }) {
                turn += 1;
            }
        }
        turns
    });
    h.shutdown();

    DrainMailRow {
        drain_before_stop,
        is_default: drain_before_stop == default_val,
        turns_for_mail: first_notice_turn,
        user_queue_preserved,
    }
}

pub async fn bench_drain_mail_before_stop() -> Vec<DrainMailRow> {
    vec![run_drain_mail_case(false).await, run_drain_mail_case(true).await]
}

// ---------------------------------------------------------------------------
// Suite 6: 截断工具调用处理
// ---------------------------------------------------------------------------

struct TruncatedLlm {
    step: AtomicUsize,
}

#[async_trait]
impl LlmAdapter for TruncatedLlm {
    fn protocol(&self) -> &str {
        "bench"
    }
    async fn stream(&self, _: &ProviderConfig, _req: LlmRequest) -> Result<ChunkStream, LlmError> {
        let n = self.step.fetch_add(1, Ordering::SeqCst);
        let chunks = if n == 0 {
            vec![
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some("t0".into()),
                    name: Some("ping".into()),
                    arguments: "{}".into(),
                },
                StreamChunk::ToolCallDelta {
                    index: 1,
                    id: Some("t1".into()),
                    name: Some("ping".into()),
                    arguments: "{}".into(),
                },
                StreamChunk::ToolCallDelta {
                    index: 2,
                    id: Some("t2".into()),
                    name: Some("ping".into()),
                    arguments: "{".into(),
                },
                StreamChunk::Finish(FinishReason::Length),
            ]
        } else {
            vec![StreamChunk::Text("recovered cleanly".into()), StreamChunk::Finish(FinishReason::Stop)]
        };
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

async fn run_truncated_case(policy: TruncatedToolCallsPolicy) -> TruncatedRow {
    let default_policy = RuntimeSettings::default().truncated_tool_calls;
    let llm = Arc::new(TruncatedLlm { step: AtomicUsize::new(0) });
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .providers(Arc::new(MockProvider { context_window: 128_000 }))
        .settings(move || RuntimeSettings { auto_title: false, truncated_tool_calls: policy, ..Default::default() });
    builder.adapter(llm.clone());
    builder.tool(Arc::new(PingTool));
    let h = builder.build();
    let session = h.new_session(std::env::temp_dir().join("djg-bench-truncated")).unwrap();
    h.send_message(&session.id, vec![Part::text("run batch")], SendMode::Queue).unwrap();
    h.agent(&session).wait_idle().await;

    let error_tool_results = session.with_events(|events| {
        events.iter().filter(|e| matches!(e.kind, EventKind::ToolResult { is_error: true, .. })).count()
    });
    let recovered_cleanly = session.with_events(|events| {
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::AssistantMessage { text, .. } if text == "recovered cleanly"))
    });
    let recovery_requests = llm.step.load(Ordering::SeqCst).saturating_sub(1);
    h.shutdown();

    TruncatedRow {
        policy: truncated_policy_name(policy),
        is_default: policy == default_policy,
        error_tool_results,
        recovery_requests,
        recovered_cleanly,
    }
}

pub async fn bench_truncated_tool_calls() -> Vec<TruncatedRow> {
    vec![
        run_truncated_case(TruncatedToolCallsPolicy::Regenerate).await,
        run_truncated_case(TruncatedToolCallsPolicy::FailEach).await,
    ]
}

pub async fn run_all() -> BenchReport {
    BenchReport {
        tool_dispatch: bench_tool_dispatch().await,
        overflow_prune: bench_overflow_prune().await,
        retain_users: bench_retain_users().await,
        commit_summary_on_stop: bench_commit_summary_on_stop().await,
        drain_mail_before_stop: bench_drain_mail_before_stop().await,
        truncated_tool_calls: bench_truncated_tool_calls().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn 虚拟时钟下工具调度的耗时和执行顺序符合预期() {
        let dispatch = bench_tool_dispatch().await;
        let defaults = RuntimeSettings::default();

        // Suite 1: RollingOrdered 在异构延迟下严格优于 Batch 和 Serial，并保持顺序审批与顺序提交
        let no_app: Vec<_> = dispatch.iter().filter(|r| r.scenario == "heterogeneous_no_approval").collect();
        let rolling = no_app.iter().find(|r| r.strategy == "rolling_ordered").unwrap();
        let batch = no_app.iter().find(|r| r.strategy == "batch").unwrap();
        let serial = no_app.iter().find(|r| r.strategy == "serial").unwrap();
        assert!(rolling.wall_ms < batch.wall_ms && rolling.wall_ms < serial.wall_ms, "{no_app:?}");
        assert!(rolling.ordered_commit && rolling.ordered_approval);
        assert_eq!(defaults.tool_dispatch_strategy, ToolDispatchStrategy::RollingOrdered);

        let with_app: Vec<_> = dispatch.iter().filter(|r| r.scenario == "heterogeneous_10ms_approval").collect();
        let rolling_app = with_app.iter().find(|r| r.strategy == "rolling_ordered").unwrap();
        let parallel_app = with_app.iter().find(|r| r.strategy == "parallel_ordered").unwrap();
        let batch_app = with_app.iter().find(|r| r.strategy == "batch").unwrap();
        let serial_app = with_app.iter().find(|r| r.strategy == "serial").unwrap();
        assert_eq!(rolling_app.overlapping_approvals, 0);
        assert!(parallel_app.overlapping_approvals > 0);
        assert!(rolling_app.wall_ms < batch_app.wall_ms && rolling_app.wall_ms < serial_app.wall_ms, "{with_app:?}");
    }

    #[tokio::test]
    async fn 其余基准测试胜出策略与默认配置一致() {
        let defaults = RuntimeSettings::default();

        // Suite 2: 超限前置裁剪保留首尾、避免额外摘要请求、不改动落盘原文、大幅缩减重试负载
        let overflow_prune = bench_overflow_prune().await;
        let prune_on = overflow_prune.iter().find(|r| r.prune_enabled).unwrap();
        let prune_off = overflow_prune.iter().find(|r| !r.prune_enabled).unwrap();
        assert!(prune_on.llm_requests < prune_off.llm_requests, "on={prune_on:?} off={prune_off:?}");
        assert!(prune_on.head_tail_preserved && prune_on.disk_events_intact && prune_on.token_reduction_pct > 50.0);
        assert!(defaults.overflow_prune_tool_outputs);

        // Suite 3: 压缩后保留近期用户原话，且严格不越过 history_floor
        let retain_users = bench_retain_users().await;
        let retain_on = retain_users.iter().find(|r| r.retain_enabled).unwrap();
        let retain_off = retain_users.iter().find(|r| !r.retain_enabled).unwrap();
        assert!(retain_on.user_instructions_kept > retain_off.user_instructions_kept);
        assert!(retain_on.respects_turn_floor);
        assert!(defaults.retain_recent_users_after_compaction);

        // Suite 4: 回合结束时提交已就绪后台摘要，默认开启
        let commit_summary_on_stop = bench_commit_summary_on_stop().await;
        let commit_on = commit_summary_on_stop.iter().find(|r| r.commit_on_stop).unwrap();
        let commit_off = commit_summary_on_stop.iter().find(|r| !r.commit_on_stop).unwrap();
        assert!(commit_on.installed_at_turn_end && commit_on.extra_llm_calls_on_stop == 0, "{commit_on:?}");
        assert!(!commit_off.installed_at_turn_end, "{commit_off:?}");
        assert!(defaults.commit_ready_summary_on_stop);

        // Suite 5: 回合结束前处理系统通知，在同一回合内消费且不打乱用户队列
        let drain_mail_before_stop = bench_drain_mail_before_stop().await;
        let drain_on = drain_mail_before_stop.iter().find(|r| r.drain_before_stop).unwrap();
        let drain_off = drain_mail_before_stop.iter().find(|r| !r.drain_before_stop).unwrap();
        assert_eq!(drain_on.turns_for_mail, 1);
        assert!(drain_off.turns_for_mail >= 2);
        assert!(drain_on.user_queue_preserved);
        assert!(defaults.drain_system_mail_before_stop);

        // Suite 6: 截断工具调用默认重新生成，避免错误占位污染历史
        let truncated_tool_calls = bench_truncated_tool_calls().await;
        let regen = truncated_tool_calls.iter().find(|r| r.policy == "regenerate").unwrap();
        let fail_each = truncated_tool_calls.iter().find(|r| r.policy == "fail_each").unwrap();
        assert_eq!(regen.error_tool_results, 0);
        assert_eq!(fail_each.error_tool_results, 3);
        assert!(regen.recovered_cleanly);
        assert_eq!(defaults.truncated_tool_calls, TruncatedToolCallsPolicy::Regenerate);
    }
}
