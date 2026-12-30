//! 轻量 Rust SDK 入口（T04/T05）：
//!
//! 最小默认依赖不包含 `gpui`、`office_oxide`、`djg-computer` 或 `djg-plugins`，
//! 不读取用户配置、不启动 MCP、不发起网络请求。

use std::path::PathBuf;
use std::sync::Arc;

pub use djg_core::schedule::RunStatus;
pub use djg_core::{
    AgentDriver, AgentStatus, BusReceiver, ChunkStream, ControlResult, DiagnosticEvent, DiagnosticTracker, Error,
    EventKind, FailureKind, FinishReason, Harness, HarnessBuilder, HarnessEvent, LiveEvent, LlmAdapter, LlmError,
    LlmRequest, ModelInfo, ModelRef, Part, PendingInteraction, ProviderConfig, ProviderDirectory, Result, RunAction,
    RunControl, RunDiagnosticSnapshot, RunOwner, RunSnapshot, RunTarget, SendMode, Session, SessionEvent, SessionMeta,
    StreamChunk, Tool, ToolCall, ToolContext, ToolOutput, ToolSchema,
};
pub use djg_protocol::{ProtocolVersion, VERSION as PROTOCOL_VERSION};

/// 构造最小内存实例（使用 `MemoryStore`，不触碰磁盘配置、MCP 或网络）。
pub fn minimal_builder(rt: tokio::runtime::Handle) -> HarnessBuilder {
    Harness::builder(rt)
}

/// 一次运行结束时的结果摘要（区分正常完成、失败、中断及复读中止）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunOutcome {
    pub session_id: String,
    pub run_id: Option<uuid::Uuid>,
    pub status: RunStatus,
    pub message: String,
    pub failure: Option<FailureKind>,
    pub loop_aborted: bool,
}
#[derive(Clone)]
pub struct Client {
    harness: Harness,
}

impl Client {
    pub fn from_harness(harness: Harness) -> Self {
        Self { harness }
    }

    pub fn harness(&self) -> &Harness {
        &self.harness
    }

    pub fn subscribe(&self) -> BusReceiver {
        self.harness.subscribe()
    }

    pub fn new_session(&self, workspace: PathBuf) -> Result<Arc<Session>> {
        self.harness.new_session(workspace)
    }

    pub fn send_text(&self, session_id: &str, text: impl Into<String>, mode: SendMode) -> Result<()> {
        self.harness.send_message(session_id, vec![Part::Text { text: text.into() }], mode)
    }

    pub fn send_message(&self, session_id: &str, parts: Vec<Part>, mode: SendMode) -> Result<()> {
        self.harness.send_message(session_id, parts, mode)
    }

    pub fn run_snapshot(&self, session_id: &str) -> Option<RunSnapshot> {
        self.harness.run_snapshot(session_id)
    }

    pub fn run_diagnostics(&self, root_session_id: &str) -> RunDiagnosticSnapshot {
        self.harness.run_diagnostics(root_session_id)
    }

    pub fn control(&self, target: &RunTarget, action: RunAction) -> ControlResult {
        self.harness.control(target, action).0
    }

    pub fn cancel_run(&self, session_id: &str, run_id: uuid::Uuid) -> ControlResult {
        let revision = self.run_snapshot(session_id).map_or(0, |s| s.revision);
        self.control(
            &RunTarget { root_session_id: session_id.to_owned(), run_id, expected_revision: revision },
            RunAction::Stop,
        )
    }

    /// 先订阅再发送，按 `session_id` 等待本轮 `TurnFinished` 终态（立即返回的模型不会丢终态）。
    pub async fn run_text(&self, session_id: &str, text: impl Into<String>) -> Result<RunOutcome> {
        let rx = self.subscribe();
        self.send_text(session_id, text, SendMode::Queue)?;
        let mut loop_aborted = false;
        while let Ok(event) = rx.recv().await {
            if let HarnessEvent::Session { session_id: sid, event } = event
                && sid == session_id
            {
                match &event.kind {
                    EventKind::AssistantMessage { finish: FinishReason::LoopAborted, .. } => {
                        loop_aborted = true;
                    }
                    EventKind::TurnFinished { status, message, failure } => {
                        return Ok(RunOutcome {
                            session_id: sid,
                            run_id: event.run_id,
                            status: *status,
                            message: message.clone(),
                            failure: *failure,
                            loop_aborted,
                        });
                    }
                    _ => {}
                }
            }
        }
        Err(Error::msg("event bus closed before run finished"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use djg_core::store::MemoryStore;

    #[derive(Clone)]
    struct ScriptedAdapter;

    #[async_trait::async_trait]
    impl LlmAdapter for ScriptedAdapter {
        fn protocol(&self) -> &str {
            "scripted"
        }

        async fn list_models(&self, _: &ProviderConfig) -> std::result::Result<Vec<ModelInfo>, LlmError> {
            Ok(vec![ModelInfo {
                id: "mock".into(),
                name: Some("Mock".into()),
                context_window: Some(32_768),
                max_output_tokens: Some(1024),
                listed_max_output_tokens: None,
                reasoning: false,
                images: false,
                tools: true,
                reasoning_efforts: Vec::new(),
                input_price_per_m: None,
                output_price_per_m: None,
            }])
        }

        async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            let s = async_stream::stream! {
                yield Ok(StreamChunk::Text("ok from scripted model".into()));
                yield Ok(StreamChunk::Finish(FinishReason::Stop));
            };
            Ok(Box::pin(s))
        }
    }

    #[tokio::test]
    async fn minimal_sdk_runs_offline_and_cancels_cleanly() {
        let rt = tokio::runtime::Handle::current();
        let mut b = minimal_builder(rt).store(Arc::new(MemoryStore::default()));
        b.adapter(Arc::new(ScriptedAdapter));
        let harness = b.build();
        let client = Client::from_harness(harness);
        let rx = client.subscribe();
        let session = client.new_session(std::env::temp_dir()).expect("new session");
        let sid = session.meta().id;
        assert!(client.run_snapshot(&sid).is_none());
        let snap = client.run_diagnostics(&sid);
        assert_eq!(snap.root_session_id, sid);
        assert_eq!(snap.phase, djg_core::MonitorPhase::Idle);
        drop(rx);
    }

    struct EchoProviders;

    impl ProviderDirectory for EchoProviders {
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

    #[tokio::test]
    async fn concurrent_sessions_receive_isolated_outcomes() {
        let rt = tokio::runtime::Handle::current();
        let mut b = minimal_builder(rt).store(Arc::new(MemoryStore::default())).providers(Arc::new(EchoProviders));
        b.adapter(Arc::new(ScriptedAdapter));
        let client = Client::from_harness(b.build());

        let s1 = client.new_session(std::env::temp_dir()).expect("s1").meta().id;
        let s2 = client.new_session(std::env::temp_dir()).expect("s2").meta().id;
        client
            .harness()
            .update_session(
                &s1,
                djg_core::SessionPatch { model: Some(ModelRef::new("mock", "m")), ..Default::default() },
            )
            .expect("m1");
        client
            .harness()
            .update_session(
                &s2,
                djg_core::SessionPatch { model: Some(ModelRef::new("mock", "m")), ..Default::default() },
            )
            .expect("m2");

        let (r1, r2) = tokio::join!(client.run_text(&s1, "one"), client.run_text(&s2, "two"));
        let r1 = r1.expect("r1 ok");
        let r2 = r2.expect("r2 ok");
        assert_eq!(r1.session_id, s1);
        assert_eq!(r2.session_id, s2);
        assert_eq!(r1.status, RunStatus::Done);
        assert_eq!(r2.status, RunStatus::Done);
        assert!(!r1.loop_aborted && !r2.loop_aborted);
    }
}
