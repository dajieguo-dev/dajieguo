//! Dajieguo 内核：消息/事件模型、会话、Agent 循环与各类扩展点（trait）。
//!
//! 不依赖网络库与 GUI，默认实现在 `djg-plugins`。

pub mod agent;
pub mod billing;
pub mod capability;
pub mod compaction;
pub mod comparison;
pub mod context;
pub mod control;
pub mod diagnostics;
pub mod error;
pub mod event;
pub mod evidence;
pub mod failure;
pub mod harness;
pub mod harness_profile;
pub mod hook;
pub mod interaction;
pub mod job;
pub mod llm;
pub mod memory;
pub mod message;
pub mod plugin;
pub mod profile;
pub mod project;
pub mod prompt;
pub mod recovery;
pub mod redact;
pub mod report;
pub mod restriction;
pub mod routing;
pub mod routing_group;
pub mod runstate;
pub mod sandbox;
pub mod schedule;
pub mod session;
pub mod settings;
pub mod skill;
pub mod sleep;
pub mod store;
pub mod subagent;
pub mod task_spec;
pub mod template;
pub mod tool;
pub mod workspace_guard;
pub use djg_protocol as protocol;
pub use djg_protocol::{ToolCapabilities, ToolDescriptor, ToolEffect, ToolIdentity};
pub mod transcript;
pub mod workspace;

pub use agent::{Agent, Inbound, QueuedMessage, QueuedSleep, wait_backoff_or_cancel};
pub use context::{
    ContextBudget, ContextEntry, ContextGroup, ContextReport, ContextRules, Exclusion, ExclusionKind, MAX_PIN_TOKENS,
    MAX_PINS, MaskStats, PinRead, PinnedFile, ProjectContext, normalize_pattern, pin_parts,
};
pub use control::{
    ControlResult, InteractionGuard, PolicySource, RunAction, RunControl, RunOwner, RunSnapshot, RunTarget,
    revision_hash,
};
pub use diagnostics::{
    ActivityKey, ActivityKind, ActivityState, DEFAULT_ACTIVITY_CAPACITY, DataSource, DiagnosticEvent,
    DiagnosticTracker, MonitorActivity, MonitorPhase, RedactedActivity, RedactedDiagnosticSummary,
    RunDiagnosticSnapshot, ToolWaitReason, WaitTarget, classify_phase,
};
pub use error::{Error, Result};
pub use event::{
    AgentStatus, ApprovalOutcome, BusReceiver, BusStreamItem, EventGap, EventKind, FinishReason, GapBackfill,
    HarnessEvent, LiveEvent, NoticeLevel, PersistedPage, RunEventStream, RunStreamItem, SessionEvent,
    read_persisted_range,
};
pub use evidence::{
    CostSummary, EvidenceIssue, EvidenceKind, EvidenceRef, Requirement, RequirementResult, RunDeliveryTotals,
    RunEvidence, SubtaskEvidence, SubtaskEvidenceSummary, VerificationCase, VerificationGrade, VerificationReport,
    VerificationStatus, VerifierIdentity, bound_evidence_index, compute_verification_grade, list_run_evidence,
    load_run_evidence, recheck_reference, run_evidence_dir, run_evidence_path, run_record_agent_run_id,
    save_run_evidence,
};
pub use failure::FailureKind;
pub use harness::{Harness, HarnessBuilder, MessageSearchHit, SessionPatch, model_recipient_for, new_id};
pub use harness_profile::{
    HARNESS_PROFILE_VERSION, HarnessProfile, MAX_PROFILE_PARALLEL_TOOLS, MAX_PROFILE_STEPS, ProfileError,
};
pub use hook::{Hook, PendingToolCall, ToolGate, TurnVerdict};
pub use interaction::{
    AllowScope, Answers, ApprovalDecision, ApprovalRequest, PendingInteraction, QuestionItem, QuestionOption,
    QuestionRequest, Risk,
};
pub use llm::{
    BUDGET_OUTPUT_FALLBACK, CacheHint, ChunkStream, DEFAULT_MAX_OUTPUT_TOKENS, ImageSupportCache, KeyAccount,
    LlmAdapter, LlmError, LlmRequest, ModelInfo, ModelRef, OutputLimit, ProviderConfig, ProviderDirectory,
    ProviderQuirks, ReasoningEffort, StreamChunk, ToolSchema, looks_like_image_unsupported,
};
pub use memory::{
    MAX_DRAFTS, MAX_MEMORIES, MAX_MEMORY_CHARS, MEMORY_TOKEN_BUDGET, Memory, MemoryDraft, MemoryKind, MemoryOrigin,
    MemoryPreview, MemoryRevision, MemoryState, PROPOSE_MEMORY_TOOL, ProjectMemory, clean_memory_text, memory_prompt,
    memory_states,
};
pub use message::{
    AttachedFile, Message, Part, Role, StepTiming, ToolCall, Usage, extract_attached_files, format_attached_file_block,
};
pub use plugin::{AgentDriver, Plugin, PluginSet};
pub use profile::ModelProfile;
pub use project::{
    MIN_CONTEXT_LIMIT, ModelPreference, PreferenceProblem, ProjectModels, StartingModel, limited_window,
};
pub use prompt::{ContextTarget, PartIssue, PromptBreakdown, PromptContext, PromptPart, PromptSection, SectionText};
pub use recovery::{
    RecoveryAction, ToolRecoveryOutcome, WriteExpectation, WriteIntentRecord, begin_write_intent, expected_file_change,
    pending_intents_summary, recover_interrupted_tools,
};
pub use redact::{CustomRedactRule, MAX_CUSTOM_RULES, RedactAction, RedactConfig, RedactHit, RedactOutcome, Redactor};
pub use restriction::{
    LimitationKind, RestrictionDetail, RestrictionReason, classify_tool_error, restrictions_for_run,
};
pub use routing::{
    Blocked, Choice, Facts, MAX_CANDIDATES, Missing, Need, Outcome, Rejected, RetryHint, RouteError, RouteQuery,
    RouteRule, RouteTrace, RoutingConfig, RuleProblem, TaskKind, Unrouted, alternatives, choose,
};
pub use routing_group::{
    AFFINITY_TTL, AffinityMode, GROUP_PROVIDER, GroupMember, MAX_GROUP_DEPTH, ModelHealth, RouteStrategy, RoutingGroup,
    Seat, SpeedSnapshot, expand_group, is_group_ref, order_seats, status_may_retry, validate_groups,
};
pub use session::{Session, SessionBudgetSnapshot, SessionMeta};
pub use settings::{
    CompactionStrategy, PermissionMode, PlanModeConfig, RuntimeSettings, SandboxMode, SendMode, ToolDispatchStrategy,
    ToolGapKind, ToolMode, ToolModeSuggestion, ToolSuggestContext, TruncatedToolCallsPolicy,
};
pub use sleep::{ParsedSleep, SleepOutcome, SleepSpec, SleepSuggestion};
pub use store::MessageSearch;
pub use subagent::{
    AgentRole, EXPLORE_ROLE, GENERAL_ROLE, MAX_CUSTOM_ROLES, NoRoles, REVIEW_ROLE, RoleCatalog, RoleDirectory,
    RoleLaunch, RolePin, RoleProblem, TEST_ANALYSIS_ROLE, VERIFIER_ROLE,
};
pub use task_spec::{
    BudgetSpec, CheckItemFn, CheckItemSpec, CommandCheckSpec, ExpectedFileSpec, RunCostLimitGuard, ScopeSpec,
    TaskEvidenceInput, TaskRunSpec, TaskRunSummary, TaskScopeGuard, TaskSpecError, VerificationSpec,
    builtin_check_item, evaluate_verification, pure_verification_grade, recommended_verify_timeout,
    register_run_cost_limit, register_task_scope, run_cost_limit_micros, split_named_command, task_scope_for_root,
};
pub use tokio_util::sync::CancellationToken;
pub use tool::{
    RestoreForecast, TodoItem, TodoStatus, Tool, ToolContext, ToolDisplay, ToolImage, ToolImageData, ToolIntent,
    ToolKind, ToolOutput, ToolSource, has_incomplete_todos, todos_all_completed,
};
pub use workspace_guard::{WorkspaceConflictPolicy, WorkspaceConflictRecord, WorkspaceWriteTracker};

/// 计算指定文件的 SHA-256 十六进制摘要（用于本机可执行文件完整性核验）。
pub fn sha256_file_hex(path: &std::path::Path) -> std::io::Result<String> {
    use sha2::Digest;
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(hex_lower(&digest))
}

/// 计算字节串的 SHA-256 原始摘要。
pub fn sha256_digest(data: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(data).into()
}

/// 计算字节串的 SHA-256 十六进制摘要。
pub fn sha256_hex(data: &[u8]) -> String {
    hex_lower(&sha256_digest(data))
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}
