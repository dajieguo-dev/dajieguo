//! 走真实 Agent 循环，记录模型输入、审批、工具执行与结果事件。同步点代替延时猜测。
use super::*;
use djg_core::{EventKind, Hook, PendingToolCall, Tool, ToolContext, ToolGate, ToolKind, ToolOutput};
use tokio::sync::Notify;

#[derive(Default)]
struct Trace {
    log: Mutex<Vec<String>>,
    requests: Mutex<Vec<LlmRequest>>,
    release: Notify,
    reached: Notify,
    scenario: &'static str,
}

impl Trace {
    fn add(&self, phase: &str, id: &str) {
        self.log.lock().push(format!("{phase}:{id}"));
    }
}

struct Probe(&'static str, Arc<Trace>);

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> String {
        self.0.into()
    }
    fn parameters(&self) -> serde_json::Value {
        json!({"type":"object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn concurrency_safe(&self) -> bool {
        self.0 == "read"
    }

    async fn execute(&self, _: serde_json::Value, cx: ToolContext) -> ToolOutput {
        let id = cx.call_id.as_str();
        self.1.add("start", id);
        match (self.1.scenario, id) {
            ("rolling" | "cancel", "t0") => {
                self.1.reached.notify_one();
                tokio::select! {
                    _ = self.1.release.notified() => {},
                    _ = cx.cancel.cancelled() => return ToolOutput::err("cancel"),
                }
            }
            ("rolling", "t2") => self.1.release.notify_one(),
            ("overflow", _) => return ToolOutput::ok(format!("HEAD{}TAIL", "🦀".repeat(10000))),
            _ => {}
        }
        self.1.add("end", id);
        ToolOutput::ok(id)
    }
}

#[async_trait]
impl Hook for Trace {
    fn name(&self) -> &str {
        "trace"
    }
    async fn pre_tool(&self, p: &PendingToolCall, _: &ToolContext) -> ToolGate {
        let id = p.call.id.as_str();
        self.add("pre", id);
        match (self.scenario, id) {
            ("shared", "t0") => self.release.notified().await,
            ("shared", "t1") => self.release.notify_one(),
            (_, "t4") => return ToolGate::Deny("denied".into()),
            _ => {}
        }
        ToolGate::Allow
    }
    async fn post_tool(&self, p: &PendingToolCall, _: &ToolContext, _: &mut ToolOutput) {
        self.add("post", &p.call.id);
    }
}

#[async_trait]
impl LlmAdapter for Trace {
    fn protocol(&self) -> &str {
        "local"
    }
    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        let n = {
            let mut requests = self.requests.lock();
            requests.push(request);
            requests.len()
        };
        if self.scenario == "mail" && n == 1 {
            self.reached.notify_one();
            self.release.notified().await;
        }
        if self.scenario == "overflow" && n == 2 {
            return Err(LlmError::ContextOverflow("fixture".into()));
        }
        let mut chunks = vec![];
        if n == 1 && self.scenario != "mail" {
            let count = match self.scenario {
                "overflow" => 1,
                "truncated" => 2,
                _ => 5,
            };
            for index in 0..count {
                chunks.push(StreamChunk::ToolCallDelta {
                    index,
                    id: Some(format!("t{index}")),
                    name: Some(if index == 3 { "barrier" } else { "read" }.into()),
                    arguments: if index == 1 && self.scenario == "truncated" { "{".into() } else { "{}".into() },
                });
            }
            chunks.push(StreamChunk::Finish(if self.scenario == "truncated" {
                FinishReason::Length
            } else {
                FinishReason::ToolCalls
            }));
        } else {
            chunks.push(StreamChunk::Text("done".into()));
            chunks.push(StreamChunk::Finish(FinishReason::Stop));
        }
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

async fn replay(id: &str, scenario: &'static str) -> (Arc<Trace>, Vec<(String, bool, String)>) {
    let rig = Rig::new();
    rig.apply(Action::Enable, id);
    let trace = Arc::new(Trace { scenario, ..Default::default() });
    let mut builder = rig
        .center
        .register(Harness::builder(tokio::runtime::Handle::current()))
        .providers(Arc::new(Replay { center: rig.center.clone(), systems: Mutex::default() }))
        .settings(move || RuntimeSettings {
            auto_title: false,
            max_parallel_tools: if scenario == "cancel" { 1 } else { 2 },
            ..Default::default()
        });
    builder.adapter(trace.clone());
    builder.hook(trace.clone());
    builder.tool(Arc::new(Probe("read", trace.clone())));
    builder.tool(Arc::new(Probe("barrier", trace.clone())));
    let h = builder.build();
    let session = h.new_session(rig.paths.home.clone()).unwrap();
    let agent = h.agent(&session);
    h.send_message(&session.id, vec![Part::text("run")], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        if scenario == "mail" {
            trace.reached.notified().await;
            agent.send(djg_core::Inbound::Injected("notification".into()));
            trace.release.notify_one();
        }
        if scenario == "cancel" {
            trace.reached.notified().await;
            agent.interrupt();
        }
        agent.wait_idle().await;
    })
    .await
    .unwrap_or_else(|_| panic!("scheduler stalled {:?}", trace.log.lock()));
    if scenario == "mail" {
        assert_eq!(session.events().iter().filter(|e| matches!(e.kind, EventKind::TurnFinished { .. })).count(), 1);
    }
    let results = session.with_events(|events| {
        events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::ToolResult { call_id, is_error, content, .. } => {
                    Some((call_id.clone(), *is_error, content.clone()))
                }
                _ => None,
            })
            .collect()
    });
    h.shutdown();
    (trace, results)
}

#[tokio::test]
async fn 并发审批与滚动补位分别由驱动控制_独占屏障和审批拒绝始终生效() {
    for (id, scenario) in [("codex", "shared"), ("dsh", "rolling")] {
        let (trace, results) = replay(id, scenario).await;
        let log = trace.log.lock();
        let pos = |s: &str| log.iter().position(|x| x == s).unwrap_or_else(|| panic!("{s}: {log:?}"));
        if id == "dsh" {
            assert!(pos("pre:t0") < pos("pre:t1") && pos("pre:t1") < pos("pre:t2"));
            assert!(pos("start:t2") < pos("end:t0"));
        }
        assert!(pos("post:t0") < pos("post:t1") && pos("post:t1") < pos("post:t2"));
        assert!(pos("post:t2") < pos("pre:t3") && pos("post:t3") < pos("pre:t4"));
        assert!(!log.iter().any(|x| x == "start:t4"));
        assert_eq!(results.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["t0", "t1", "t2", "t3", "t4"]);
        assert!(results[4].1);
        assert_eq!(trace.requests.lock().len(), 2);
    }
}

#[tokio::test]
async fn 溢出后只修剪模型投影_同一步重试仍保留首尾和原始事件() {
    let (trace, results) = replay("dsh", "overflow").await;
    let requests = trace.requests.lock();
    assert_eq!(requests.len(), 3);
    assert_eq!(results[0].2.chars().count(), 10008);
    let tool = |i: usize| requests[i].messages.iter().find(|m| m.tool_call_id.is_some()).unwrap().text();
    assert_eq!(tool(1), results[0].2);
    let shortened = tool(2);
    assert!(shortened.starts_with("HEAD") && shortened.ends_with("TAIL") && shortened.chars().count() < 5200);
    assert_eq!(trace.log.lock().iter().filter(|s| s.starts_with("start:")).count(), 1);
}

#[tokio::test]
async fn 截断工具批次逐项配对失败_不执行也不重生成原调用() {
    let (trace, results) = replay("pi", "truncated").await;
    assert!(trace.log.lock().is_empty());
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|x| x.1));
    let requests = trace.requests.lock();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].messages.iter().filter(|m| m.tool_call_id.is_some()).count(), 2);
}

#[tokio::test]
async fn 取消后未派发的调用逐个配对且不进入执行() {
    for id in ["dsh", "codex", "pi"] {
        let (trace, results) = replay(id, "cancel").await;
        assert_eq!(trace.log.lock().iter().filter(|s| s.starts_with("start:")).count(), 1);
        assert_eq!(results.len(), 5);
        assert_eq!(trace.requests.lock().len(), 1);
    }
}

#[tokio::test]
async fn 终止检查前接收引导_仍在同一回合() {
    for id in ["dsh", "codex", "pi"] {
        let (trace, _) = replay(id, "mail").await;
        let requests = trace.requests.lock();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].messages.last().unwrap().text(), "notification");
    }
}
