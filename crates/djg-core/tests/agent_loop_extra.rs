//! 通过公开 Harness/Agent/Hook/Tool/LlmAdapter 接口驱动真实回合循环，覆盖工具轮次、步数上限、熔断、重试与中断队列。
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::Duration;

use async_trait::async_trait;
use djg_core::schedule::RunStatus;
use djg_core::store::MemoryStore;
use djg_core::*;
use futures::StreamExt;
use serde_json::{Value, json};

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = PathBuf::from("/tmp/djg-test-core-agent");
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只执行一次。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

type Reply = std::result::Result<Vec<StreamChunk>, LlmError>;

type Item = std::result::Result<StreamChunk, LlmError>;

struct MockModel {
    streams: Mutex<VecDeque<Vec<Item>>>,
    requests: Mutex<Vec<LlmRequest>>,
    hang_after_first: bool,
}

impl MockModel {
    fn new(replies: Vec<Reply>) -> Arc<Self> {
        let streams: Vec<Vec<Item>> = replies
            .into_iter()
            .map(|r| match r {
                Ok(chunks) => chunks.into_iter().map(Ok).collect(),
                Err(e) => vec![Err(e)],
            })
            .collect();
        Arc::new(Self {
            streams: Mutex::new(streams.into()),
            requests: Mutex::new(Vec::new()),
            hang_after_first: false,
        })
    }

    fn from_streams(streams: Vec<Vec<Item>>) -> Arc<Self> {
        Arc::new(Self {
            streams: Mutex::new(streams.into()),
            requests: Mutex::new(Vec::new()),
            hang_after_first: false,
        })
    }

    fn calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

fn tool_call_chunks(id: &str, name: &str, args: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolCallDelta { index: 0, id: Some(id.into()), name: Some(name.into()), arguments: args.into() },
        StreamChunk::Finish(FinishReason::ToolCalls),
    ]
}

fn text_chunks(text: &str) -> Vec<StreamChunk> {
    vec![StreamChunk::Text(text.into()), StreamChunk::Finish(FinishReason::Stop)]
}

impl ProviderDirectory for MockModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![
            serde_json::from_value(json!({
                "id": "local", "name": "local", "protocol": "local", "base_url": "local", "local": true,
                "models": [{"id": "test"}]
            }))
            .unwrap(),
        ]
    }
}

#[async_trait]
impl LlmAdapter for MockModel {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, req: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        let mut reqs = self.requests.lock().unwrap();
        let idx = reqs.len();
        reqs.push(req);
        drop(reqs);
        if self.hang_after_first && idx == 0 {
            let first = futures::stream::iter(vec![Ok(StreamChunk::Text("partial".into()))]);
            return Ok(Box::pin(first.chain(futures::stream::pending())) as ChunkStream);
        }
        let items = self
            .streams
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| text_chunks("fallback").into_iter().map(Ok).collect());
        Ok(Box::pin(futures::stream::iter(items)))
    }
}

struct SampleTool {
    count: AtomicUsize,
    always_fail: bool,
    constant_output: bool,
}

#[async_trait]
impl Tool for SampleTool {
    fn name(&self) -> &str {
        "sample"
    }
    fn description(&self) -> String {
        "test sample".into()
    }
    fn parameters(&self) -> Value {
        json!({"type":"object"})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Read
    }
    fn concurrency_safe(&self) -> bool {
        true
    }

    async fn execute(&self, _: Value, _: ToolContext) -> ToolOutput {
        let n = self.count.fetch_add(1, Ordering::SeqCst) + 1;
        if self.always_fail {
            ToolOutput::err("tool always fails")
        } else if self.constant_output {
            ToolOutput::ok("same-constant-output")
        } else {
            ToolOutput::ok(format!("result-{n}"))
        }
    }
}

struct HarnessOpts {
    max_steps: u32,
    max_retries: u32,
}

impl Default for HarnessOpts {
    fn default() -> Self {
        Self { max_steps: 20, max_retries: 0 }
    }
}

fn build_harness(
    model: Arc<MockModel>,
    tool: Option<Arc<SampleTool>>,
    hooks: Vec<Arc<dyn Hook>>,
    opts: HarnessOpts,
) -> Harness {
    ensure_home();
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(move || RuntimeSettings {
            auto_title: false,
            max_steps: opts.max_steps,
            max_retries: opts.max_retries,
            idle_timeout_secs: 30,
            first_response_timeout_secs: 30,
            default_model: Some(ModelRef::new("local", "test")),
            ..Default::default()
        });
    b.adapter(model);
    if let Some(t) = tool {
        b.tool(t);
    }
    for h in hooks {
        b.hook(h);
    }
    b.build()
}

async fn run_and_wait(h: &Harness, session: &Arc<Session>, text: &str) {
    let agent = h.agent(session);
    agent.send_user(vec![Part::text(text)], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(8), agent.wait_idle()).await.expect("turn should finish before timeout");
}

fn last_turn(session: &Session) -> (RunStatus, Option<FailureKind>, String) {
    session
        .events()
        .iter()
        .rev()
        .find_map(|e| match &e.kind {
            EventKind::TurnFinished { status, failure, message } => Some((*status, *failure, message.clone())),
            _ => None,
        })
        .expect("TurnFinished appended")
}

fn tool_results(session: &Session) -> Vec<(String, bool, String)> {
    session
        .events()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolResult { name, is_error, content, .. } => Some((name.clone(), *is_error, content.clone())),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn harness_builder校验重名与前后空白组件名且hooks按priority排序() {
    ensure_home();
    let model = MockModel::new(vec![]);
    struct Named(&'static str, i32);
    #[async_trait]
    impl Hook for Named {
        fn name(&self) -> &str {
            self.0
        }
        fn priority(&self) -> i32 {
            self.1
        }
    }
    let h = build_harness(
        model,
        None,
        vec![Arc::new(Named("late", 20)), Arc::new(Named("early", -5)), Arc::new(Named("mid", 0))],
        HarnessOpts::default(),
    );
    assert_eq!(h.hooks().iter().map(|x| x.name()).collect::<Vec<_>>(), vec!["early", "mid", "late"]);

    let try_hooks = |hooks: Vec<Arc<dyn Hook>>| {
        let mut b = Harness::builder(tokio::runtime::Handle::current());
        for h in hooks {
            b.hook(h);
        }
        b.try_build()
    };
    assert!(try_hooks(vec![Arc::new(Named("same", 0)), Arc::new(Named("same", 5))]).is_err());
    assert!(try_hooks(vec![Arc::new(Named(" padded ", 0))]).is_err());
    assert!(try_hooks(vec![Arc::new(Named("", 0))]).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_tool按priority执行遇deny短路且结果喂给模型_post_tool改写输出() {
    ensure_home();
    struct Gate {
        tag: &'static str,
        prio: i32,
        deny: bool,
        seen: Arc<Mutex<Vec<String>>>,
    }
    #[async_trait]
    impl Hook for Gate {
        fn name(&self) -> &str {
            self.tag
        }
        fn priority(&self) -> i32 {
            self.prio
        }
        async fn pre_tool(&self, _: &PendingToolCall, _: &ToolContext) -> ToolGate {
            self.seen.lock().unwrap().push(format!("pre:{}", self.tag));
            if self.deny { ToolGate::Deny(format!("denied by {}", self.tag)) } else { ToolGate::Allow }
        }
        async fn post_tool(&self, _: &PendingToolCall, _: &ToolContext, out: &mut ToolOutput) {
            self.seen.lock().unwrap().push(format!("post:{}", self.tag));
            if !self.deny && !out.is_error {
                out.text = format!("{}|{}", out.text, self.tag);
            }
        }
    }

    // 第二轮模型工具：被第二个 hook Deny，第三个 hook pre_tool 不执行
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(SampleTool { count: AtomicUsize::new(0), always_fail: false, constant_output: false });
    let model = MockModel::new(vec![Ok(tool_call_chunks("t1", "sample", "{}")), Ok(text_chunks("after denied"))]);
    let h = build_harness(
        model.clone(),
        Some(tool.clone()),
        vec![
            Arc::new(Gate { tag: "second", prio: 2, deny: true, seen: seen.clone() }),
            Arc::new(Gate { tag: "third", prio: 3, deny: false, seen: seen.clone() }),
            Arc::new(Gate { tag: "first", prio: 1, deny: false, seen: seen.clone() }),
        ],
        HarnessOpts::default(),
    );
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h, &s, "go").await;

    assert_eq!(tool.count.load(Ordering::SeqCst), 0, "被 hook 拒绝的工具不执行");
    assert_eq!(
        *seen.lock().unwrap(),
        vec!["pre:first", "pre:second", "post:first", "post:second", "post:third"],
        "pre_tool Deny 短路后续 pre_tool，但 post_tool 仍会跑完管线"
    );
    let res = tool_results(&s);
    assert_eq!(res.len(), 1);
    assert!(res[0].1 && res[0].2 == "denied by second", "拒绝原因原样作为错误工具结果：{res:?}");
    assert!(
        model.requests.lock().unwrap()[1]
            .messages
            .iter()
            .any(|m| m.tool_call_id.as_deref() == Some("t1") && m.text().contains("denied by second"))
    );
    assert_eq!(last_turn(&s).0, RunStatus::Done);

    // post_tool 对正常执行成功的结果可改写文本
    seen.lock().unwrap().clear();
    let model2 = MockModel::new(vec![Ok(tool_call_chunks("t2", "sample", "{}")), Ok(text_chunks("ok"))]);
    let h2 = build_harness(
        model2,
        Some(Arc::new(SampleTool { count: AtomicUsize::new(0), always_fail: false, constant_output: false })),
        vec![Arc::new(Gate { tag: "only", prio: 1, deny: false, seen: seen.clone() })],
        HarnessOpts::default(),
    );
    let s2 = h2.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h2, &s2, "go").await;
    let res2 = tool_results(&s2);
    assert_eq!(res2.len(), 1);
    assert_eq!(res2[0].2, "result-1|only");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 回合停止钩子注入继续消息且步数上限触发步数熔断() {
    ensure_home();
    struct StopOnce {
        count: AtomicUsize,
    }
    #[async_trait]
    impl Hook for StopOnce {
        fn name(&self) -> &str {
            "stop_once"
        }
        async fn turn_stopping(&self, _: &Agent) -> TurnVerdict {
            if self.count.fetch_add(1, Ordering::SeqCst) == 0 {
                TurnVerdict::Continue("请再补充一点".into())
            } else {
                TurnVerdict::Stop
            }
        }
    }
    let model = MockModel::new(vec![Ok(text_chunks("第一版")), Ok(text_chunks("补充后"))]);
    let h = build_harness(
        model.clone(),
        None,
        vec![Arc::new(StopOnce { count: AtomicUsize::new(0) })],
        HarnessOpts { max_steps: 5, max_retries: 0 },
    );
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h, &s, "go").await;

    assert_eq!(model.calls(), 2, "turn_stopping Continue 触发第二次模型请求");
    let has_hint = model.requests.lock().unwrap()[1].messages.iter().any(|m| m.text().contains("请再补充一点"));
    assert!(has_hint, "注入的继续说明进入下一轮上下文");
    let (status, failure, msg) = last_turn(&s);
    assert_eq!((status, failure), (RunStatus::Done, None));
    assert_eq!(msg, "补充后");

    // 每次工具参数不同避免 unchanged_reads 触发 Loop，达到 max_steps = 2 时第 3 步不再发模型请求
    struct DynamicArgs {
        n: AtomicUsize,
    }
    #[async_trait]
    impl LlmAdapter for DynamicArgs {
        fn protocol(&self) -> &str {
            "local"
        }
        async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
            let n = self.n.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(futures::stream::iter(
                tool_call_chunks(&format!("c{n}"), "sample", &format!("{{\"n\":{n}}}")).into_iter().map(Ok),
            )))
        }
    }
    impl ProviderDirectory for DynamicArgs {
        fn providers(&self) -> Vec<ProviderConfig> {
            vec![
                serde_json::from_value(json!({
                    "id": "local", "name": "local", "protocol": "local", "base_url": "local", "local": true,
                    "models": [{"id": "test"}]
                }))
                .unwrap(),
            ]
        }
    }
    let dyn_model = Arc::new(DynamicArgs { n: AtomicUsize::new(0) });
    let tool = Arc::new(SampleTool { count: AtomicUsize::new(0), always_fail: false, constant_output: false });
    let mut b = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(dyn_model.clone())
        .settings(|| RuntimeSettings {
            auto_title: false,
            max_steps: 2,
            max_retries: 0,
            default_model: Some(ModelRef::new("local", "test")),
            ..Default::default()
        });
    b.adapter(dyn_model.clone()).tool(tool.clone());
    let h2 = b.build();
    let s2 = h2.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h2, &s2, "go").await;
    assert_eq!(dyn_model.n.load(Ordering::SeqCst), 2, "模型只被调用 max_steps 次");
    assert_eq!(tool.count.load(Ordering::SeqCst), 2, "达到上限的那一步不执行工具");
    let (st, fail, _) = last_turn(&s2);
    assert_eq!((st, fail), (RunStatus::Failed, Some(FailureKind::StepLimit)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 同一工具连续失败三次触发工具失败熔断() {
    ensure_home();
    let tool = Arc::new(SampleTool { count: AtomicUsize::new(0), always_fail: true, constant_output: false });
    let model = MockModel::new(vec![
        Ok(tool_call_chunks("f1", "sample", "{\"x\":1}")),
        Ok(tool_call_chunks("f2", "sample", "{\"x\":1}")),
        Ok(tool_call_chunks("f3", "sample", "{\"x\":1}")),
        Ok(tool_call_chunks("f4", "sample", "{\"x\":1}")),
    ]);
    let h = build_harness(model.clone(), Some(tool.clone()), vec![], HarnessOpts { max_steps: 20, max_retries: 0 });
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h, &s, "go").await;

    assert_eq!(tool.count.load(Ordering::SeqCst), 3, "第三次失败后不再执行第四次");
    assert_eq!(model.calls(), 3);
    assert_eq!(last_turn(&s).1, Some(FailureKind::ToolFailed));
    assert_eq!(tool_results(&s).iter().filter(|r| r.1).count(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 只读查询连续五次相同参数与结果触发循环熔断() {
    ensure_home();
    let tool = Arc::new(SampleTool { count: AtomicUsize::new(0), always_fail: false, constant_output: true });
    let replies = (0..6).map(|i| Ok(tool_call_chunks(&format!("r{i}"), "sample", "{\"q\":1}"))).collect();
    let model = MockModel::new(replies);
    let h = build_harness(model.clone(), Some(tool.clone()), vec![], HarnessOpts { max_steps: 20, max_retries: 0 });
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h, &s, "go").await;

    assert_eq!(model.calls(), 5);
    assert_eq!(tool.count.load(Ordering::SeqCst), 5);
    assert_eq!(last_turn(&s).1, Some(FailureKind::Loop));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 限流与网络类错误按max_retries重试成功后恢复_不可重试错误立即失败() {
    ensure_home();
    let model = MockModel::from_streams(vec![
        vec![
            Ok(StreamChunk::Text("半截".into())),
            Err(LlmError::RateLimit { message: "slow down".into(), retry_after: Some(Duration::from_millis(1)) }),
        ],
        text_chunks("恢复后的完整回答").into_iter().map(Ok).collect(),
    ]);
    let h = build_harness(model.clone(), None, vec![], HarnessOpts { max_steps: 10, max_retries: 2 });
    let bus_rx_holder = h.subscribe();
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h, &s, "go").await;

    assert_eq!(model.calls(), 2, "流中途的限流错误触发重试");
    assert_eq!(last_turn(&s).0, RunStatus::Done);
    assert!(
        s.events()
            .iter()
            .any(|e| matches!(&e.kind, EventKind::AssistantMessage { text, .. } if text == "恢复后的完整回答"))
    );
    let mut saw_retrying = false;
    while let Ok(ev) = bus_rx_holder.try_recv() {
        if matches!(ev, HarnessEvent::Live { event: LiveEvent::Retrying { .. }, .. }) {
            saw_retrying = true;
        }
    }
    assert!(saw_retrying, "重试发出 LiveEvent::Retrying");

    // Auth 不可重试：即使 max_retries > 0 也只请求 1 次
    let auth_model = MockModel::new(vec![Err(LlmError::Auth("bad key".into())), Ok(text_chunks("should not happen"))]);
    let h_auth = build_harness(auth_model.clone(), None, vec![], HarnessOpts { max_steps: 10, max_retries: 4 });
    let s_auth = h_auth.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h_auth, &s_auth, "go").await;
    assert_eq!(auth_model.calls(), 1);
    assert_eq!(last_turn(&s_auth).0, RunStatus::Failed);
    assert_eq!(last_turn(&s_auth).1, Some(FailureKind::Auth));

    // Budget 错误归为 Budget 失败
    let budget_model = MockModel::new(vec![Err(LlmError::Budget("额度用完".into()))]);
    let h_b = build_harness(budget_model.clone(), None, vec![], HarnessOpts { max_steps: 10, max_retries: 3 });
    let s_b = h_b.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h_b, &s_b, "go").await;
    assert_eq!(budget_model.calls(), 1);
    assert_eq!(last_turn(&s_b).1, Some(FailureKind::Budget));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt取消流式挂起请求并返回排队的用户消息() {
    ensure_home();
    let model = Arc::new(MockModel {
        streams: Mutex::new(VecDeque::new()),
        requests: Mutex::new(Vec::new()),
        hang_after_first: true,
    });
    let h = build_harness(model.clone(), None, vec![], HarnessOpts { max_steps: 10, max_retries: 0 });
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    let agent = h.agent(&s);

    agent.send_user(vec![Part::text("first")], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while model.calls() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    // 排三条消息，测试重排与删除
    agent.send_user(vec![Part::text("second")], SendMode::Queue).unwrap();
    agent.send_user(vec![Part::text("third")], SendMode::Queue).unwrap();
    agent.send_user(vec![Part::text("fourth")], SendMode::Queue).unwrap();
    let q = agent.queued_messages();
    assert_eq!(q.len(), 3);
    assert_eq!((q[0].text().as_str(), q[1].text().as_str(), q[2].text().as_str()), ("second", "third", "fourth"));

    agent.reorder_queued(q[2].id, q[0].id).unwrap();
    let reordered = agent.queued_messages();
    assert_eq!(reordered.iter().map(|m| m.text()).collect::<Vec<_>>(), vec!["fourth", "second", "third"]);

    let removed = agent.cancel_queued(reordered[1].id).unwrap().unwrap();
    assert_eq!(removed.text(), "second");
    assert!(agent.cancel_queued(999_999).unwrap().is_none());
    assert_eq!(agent.queued_messages().len(), 2);

    // interrupt 清空剩余排队并取消在途请求
    let dropped = agent.interrupt();
    assert_eq!(dropped.len(), 2);
    assert!(agent.queued_messages().is_empty());
    tokio::time::timeout(Duration::from_secs(5), agent.wait_idle()).await.unwrap();
    assert_eq!(agent.status(), AgentStatus::Idle);
    let (status, _, _) = last_turn(&s);
    assert_eq!(status, RunStatus::Interrupted);

    // 空闲后 send_sleep / skip_sleep 边界：非 Sleeping 状态 skip_sleep 返回 false
    assert!(!agent.skip_sleep());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 未知工具名作为错误结果回喂模型而不直接终止回合() {
    ensure_home();
    let model = MockModel::new(vec![
        Ok(tool_call_chunks("u1", "does_not_exist", "{\"a\":1}")),
        Ok(text_chunks("已知工具不存在，换用其他方式")),
    ]);
    let h = build_harness(model.clone(), None, vec![], HarnessOpts::default());
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h, &s, "go").await;

    assert_eq!(model.calls(), 2);
    let res = tool_results(&s);
    assert_eq!(res.len(), 1);
    assert!(res[0].1 && res[0].2.contains("does_not_exist"));
    assert_eq!(last_turn(&s).0, RunStatus::Done);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 截断导致工具参数非法json时整批不执行且重生成一次() {
    ensure_home();
    // finish = ToolCalls 但参数不是合法 JSON 对象 -> malformed 批：第一次 max_retries>0 时重生成，第二次成功
    let model = MockModel::new(vec![
        Ok(tool_call_chunks("bad1", "sample", "{not-json")),
        Ok(tool_call_chunks("good1", "sample", "{\"ok\":true}")),
        Ok(text_chunks("工具完成")),
    ]);
    let tool = Arc::new(SampleTool { count: AtomicUsize::new(0), always_fail: false, constant_output: false });
    let h = build_harness(model.clone(), Some(tool.clone()), vec![], HarnessOpts { max_steps: 10, max_retries: 2 });
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h, &s, "go").await;

    assert_eq!(model.calls(), 3, "非法批次重生成 1 次后成功执行再回答");
    assert_eq!(tool.count.load(Ordering::SeqCst), 1, "非法批次里的工具没有被执行");
    assert_eq!(tool_results(&s).len(), 1);
    assert_eq!(last_turn(&s).0, RunStatus::Done);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn 同批重复call_id被finalize改写为唯一id且参数空串归一化为空对象() {
    ensure_home();
    let model = MockModel::new(vec![
        Ok(vec![
            StreamChunk::ToolCallDelta {
                index: 0,
                id: Some("dup".into()),
                name: Some("sample".into()),
                arguments: "".into(),
            },
            StreamChunk::ToolCallDelta {
                index: 1,
                id: Some("dup".into()),
                name: Some("sample".into()),
                arguments: "{\"k\":2}".into(),
            },
            StreamChunk::Finish(FinishReason::ToolCalls),
        ]),
        Ok(text_chunks("done")),
    ]);
    let tool = Arc::new(SampleTool { count: AtomicUsize::new(0), always_fail: false, constant_output: false });
    let h = build_harness(model.clone(), Some(tool.clone()), vec![], HarnessOpts::default());
    let s = h.new_session(PathBuf::from("/tmp/djg-test-core-agent")).unwrap();
    run_and_wait(&h, &s, "go").await;

    let assistant_calls: Vec<Vec<ToolCall>> = s
        .events()
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::AssistantMessage { tool_calls, .. } if !tool_calls.is_empty() => Some(tool_calls.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_calls.len(), 1);
    assert_eq!(assistant_calls[0].len(), 2);
    assert_ne!(assistant_calls[0][0].id, assistant_calls[0][1].id, "重复 call id 自动改名去重");
    assert_eq!(assistant_calls[0][0].arguments, json!({}));
    assert_eq!(tool.count.load(Ordering::SeqCst), 2);
    assert_eq!(last_turn(&s).0, RunStatus::Done);
}
