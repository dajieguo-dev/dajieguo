//! 仅用公开接口实现自定义回合，覆盖真实模型、工具管线和宿主边界。
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use djg_core::protocol::{DriverEvent, DriverRequest, HostAction, ProtocolVersion, ToolRequest, Transition};
use djg_core::schedule::RunStatus;
use djg_core::*;
use parking_lot::Mutex;
use serde_json::{Value, json};

#[derive(Default)]
struct Replay {
    inputs: Mutex<Vec<DriverRequest>>,
    models: AtomicUsize,
    tools: AtomicUsize,
    deny: bool,
    scenario: &'static str,
}

impl ProviderDirectory for Replay {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![serde_json::from_value(json!({"id":"local","name":"local","protocol":"fixture","base_url":"local","models":[{"id":"first"},{"id":"second"}]})).unwrap()]
    }
}

#[async_trait]
impl LlmAdapter for Replay {
    fn protocol(&self) -> &str {
        "fixture"
    }
    async fn stream(&self, _: &ProviderConfig, r: LlmRequest) -> Result<ChunkStream, LlmError> {
        let n = self.models.fetch_add(1, Ordering::SeqCst);
        let chunks = if n == 0 {
            assert_eq!(r.model, "second");
            assert_eq!(r.messages.last().unwrap().text(), "plan");
            vec![
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some("a".into()),
                    name: Some("query".into()),
                    arguments: "{}".into(),
                },
                StreamChunk::Finish(FinishReason::ToolCalls),
            ]
        } else {
            assert_eq!(r.model, "first");
            assert!(r.messages.iter().any(|m| m.tool_call_id.as_deref() == Some("a")));
            vec![StreamChunk::Text("reviewed".into()), StreamChunk::Finish(FinishReason::Stop)]
        };
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

#[async_trait]
impl Tool for Replay {
    fn name(&self) -> &str {
        "query"
    }
    fn description(&self) -> String {
        "fixture".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        self.tools.fetch_add(1, Ordering::SeqCst);
        ToolOutput::ok("result")
    }
}

#[async_trait]
impl Hook for Replay {
    fn name(&self) -> &str {
        "gate"
    }
    async fn pre_tool(&self, _: &PendingToolCall, _: &ToolContext) -> ToolGate {
        if self.deny { ToolGate::Deny("blocked".into()) } else { ToolGate::Allow }
    }
}

#[async_trait]
impl AgentDriver for Replay {
    fn id(&self) -> &str {
        "fixture"
    }
    fn protocol_version(&self) -> ProtocolVersion {
        if self.scenario == "version" { ProtocolVersion { major: 2, minor: 0 } } else { protocol::VERSION }
    }
    async fn advance(&self, r: DriverRequest) -> Result<Transition, protocol::DriverError> {
        self.inputs.lock().push(r.clone());
        use HostAction::*;
        let action = match (self.scenario, r.event) {
            ("panic", _) => panic!("test driver failure"),
            ("timeout", _) => std::future::pending().await,
            ("loop", _) => Wait { millis: 0 },
            ("local", _) => Finish { text: Some("local".into()) },
            ("foreign", _) => RequestModel { model: Some(ModelRef::new("foreign", "first")), instruction: None },
            ("direct" | "stale", DriverEvent::Started { tools, .. }) => {
                let mut identity = tools[0].identity.clone();
                if self.scenario == "stale" {
                    identity.revision.clear()
                }
                CallTools { calls: vec![ToolRequest { identity, arguments: json!({}) }] }
            }
            ("direct", DriverEvent::Tools { results }) => Finish { text: Some(results[0].content.clone()) },
            ("inspect", DriverEvent::Started { .. }) => BuildContext,
            ("inspect", DriverEvent::Context { messages, tools, .. }) => {
                assert_eq!(messages.last().unwrap().text, "task");
                assert_eq!(tools[0].identity.name, "query");
                Checkpoint
            }
            ("inspect", DriverEvent::Checkpoint { sequence }) => {
                assert!(sequence > 0);
                Compact { local: true, focus: String::new() }
            }
            ("inspect", DriverEvent::Compacted { .. }) => Wait { millis: 1 },
            ("inspect", DriverEvent::Waited) => Finish { text: Some("ready".into()) },
            (_, DriverEvent::Started { .. }) => {
                RequestModel { model: Some(ModelRef::new("local", "second")), instruction: Some("plan".into()) }
            }
            ("invalid", DriverEvent::Model { .. }) => Finish { text: Some("invalid".into()) },
            ("reject", DriverEvent::Model { calls, .. }) if !calls.is_empty() => {
                RejectPending { reason: "rejected".into() }
            }
            (_, DriverEvent::Model { calls, .. }) if !calls.is_empty() => ExecutePending,
            (_, DriverEvent::Tools { .. }) => RequestModel { model: None, instruction: None },
            (_, DriverEvent::Model { .. }) => Finish { text: None },
            _ => Fail { message: "unexpected".into() },
        };
        Ok(Transition { state: json!(r.step), action })
    }
}

fn build(r: Arc<Replay>, limit: u32) -> Result<Harness> {
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .settings(move || RuntimeSettings {
            auto_title: false,
            max_steps: limit,
            turn_timeout_secs: 1,
            default_model: Some(ModelRef::new("local", "first")),
            ..Default::default()
        })
        .providers(r.clone());
    b.adapter(r.clone()).tool(r.clone()).hook(r.clone());
    let mut plugins = PluginSet::<()>::default();
    plugins.add(Plugin::new("driver", move |b, _| Ok(b.agent_driver(r))))?;
    plugins.install(b, &mut ())?.try_build()
}

async fn run(h: &Harness) -> Arc<Session> {
    let s = h.new_session(std::env::temp_dir()).unwrap();
    h.send_message(&s.id, vec![Part::text("task")], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(4), h.agent(&s).wait_idle()).await.unwrap();
    assert_eq!(s.events().iter().filter(|e| matches!(e.kind, EventKind::TurnFinished { .. })).count(), 1);
    s
}

#[tokio::test]
async fn 按回合独立推进并执行上下文检查点压缩和等待() {
    for scenario in ["local", "inspect"] {
        let r = Arc::new(Replay { scenario, ..Default::default() });
        let h = build(r.clone(), 10).unwrap();
        let (a, b) = tokio::join!(run(&h), run(&h));
        for session in [a, b] {
            assert_eq!(session.run_outcome().0, RunStatus::Done);
            let inputs = r.inputs.lock();
            let mut events = inputs.iter().filter(|e| e.session_id == session.id);
            let first = events.next().unwrap();
            assert!(first.state.is_null());
            assert!(matches!(&first.event,DriverEvent::Started{input,..} if input=="task"));
            for e in events {
                assert_eq!(e.state, json!(e.step - 1));
                assert_eq!(e.run_id, first.run_id);
            }
        }
        assert_eq!(r.models.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn 不配置模型也可以独立完成() {
    let h = Harness::builder(tokio::runtime::Handle::current())
        .agent_driver(Arc::new(Replay { scenario: "local", ..Default::default() }))
        .build();
    assert_eq!(run(&h).await.run_outcome(), (RunStatus::Done, "local".into()));
}

#[tokio::test]
async fn 多模型调用与主动调用均不能绕过宿主拒绝() {
    for (scenario, deny, executed) in
        [("model", false, 1), ("model", true, 0), ("reject", false, 0), ("direct", true, 0), ("direct", false, 1)]
    {
        let r = Arc::new(Replay { scenario, deny, ..Default::default() });
        let h = build(r.clone(), 8).unwrap();
        let s = run(&h).await;
        assert_eq!(s.run_outcome().0, RunStatus::Done, "{scenario} {:?}", s.run_outcome());
        assert_eq!(r.tools.load(Ordering::SeqCst), executed);
        assert_eq!(r.models.load(Ordering::SeqCst), if scenario == "direct" { 0 } else { 2 });
        assert!(r.inputs.lock().iter().any(
            |e| matches!(&e.event,DriverEvent::Tools{results} if results.len()==1 && results[0].is_error==(executed==0))
        ));
    }
}

#[tokio::test]
async fn 版本错误非法动作驱动异常和超时均无法越过宿主边界() {
    assert!(build(Arc::new(Replay { scenario: "version", ..Default::default() }), 5).is_err());
    for scenario in ["stale", "invalid", "foreign", "panic", "loop", "timeout"] {
        let r = Arc::new(Replay { scenario, ..Default::default() });
        let h = build(r.clone(), 3).unwrap();
        let s = run(&h).await;
        assert_eq!(
            s.run_outcome().0,
            if scenario == "timeout" { RunStatus::Interrupted } else { RunStatus::Failed },
            "{scenario}"
        );
        assert_eq!(r.tools.load(Ordering::SeqCst), 0);
        assert_eq!(r.models.load(Ordering::SeqCst), usize::from(scenario == "invalid"));
        if scenario == "invalid" {
            assert!(
                s.events()
                    .iter()
                    .any(|e| matches!(&e.kind,EventKind::ToolResult{call_id,is_error:true,..} if call_id=="a"))
            );
        }
        if scenario == "loop" {
            assert_eq!(r.inputs.lock().len(), 3);
            assert!(matches!(
                s.events().last().unwrap().kind,
                EventKind::TurnFinished { failure: Some(FailureKind::StepLimit), .. }
            ));
        }
    }
}
