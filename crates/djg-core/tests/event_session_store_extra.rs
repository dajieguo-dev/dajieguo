//! 事件总线、SessionEvent serde、会话投影与压缩恢复、SessionStore 默认方法及 MemoryStore 边界的测试。
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Once};
use std::time::Duration;

use chrono::Utc;
use djg_core::event::{Bus, NoticeLevel};
use djg_core::session::{
    COMPACTION_PREFIX, ParentLink, Session, SessionMeta, default_title, derive_messages, display_title,
    is_default_title, repair_messages,
};
use djg_core::store::{MemoryStore, SessionStore, WriterState};
use djg_core::*;
use serde_json::json;
use tokio::time::timeout;
use uuid::Uuid;

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = PathBuf::from("/tmp/djg-test-core-agent");
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只执行一次，写入固定 /tmp 目录。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

fn meta(id: &str) -> SessionMeta {
    serde_json::from_value(json!({
        "id": id, "title": default_title(), "workspace": "/tmp/djg-test-core-agent/ws",
        "created_at": Utc::now(), "updated_at": Utc::now()
    }))
    .unwrap()
}

fn ev(seq: u64, run_id: Option<Uuid>, kind: EventKind) -> SessionEvent {
    SessionEvent { seq, ts: Utc::now(), run_id, kind }
}

fn user(text: &str) -> EventKind {
    EventKind::UserMessage { parts: vec![Part::text(text)], injected: false, queued_id: None, model: None }
}

fn assistant(text: &str, calls: Vec<ToolCall>) -> EventKind {
    let finish = if calls.is_empty() { FinishReason::Stop } else { FinishReason::ToolCalls };
    EventKind::AssistantMessage {
        text: text.into(),
        reasoning: None,
        tool_calls: calls,
        usage: None,
        finish,
        model: None,
        provider_data: None,
        timing: None,
    }
}

fn call(id: &str) -> ToolCall {
    ToolCall { id: id.into(), name: "read".into(), arguments: json!({}) }
}

fn tool_res(id: &str, text: &str) -> EventKind {
    EventKind::ToolResult {
        call_id: id.into(),
        name: "read".into(),
        content: text.into(),
        is_error: false,
        status: None,
        display: None,
        duration_ms: 1,
        images: Vec::new(),
    }
}

#[test]
fn agent_status与session_event扁平serde兼容() {
    ensure_home();
    assert!(!AgentStatus::Idle.is_busy());
    for s in [
        AgentStatus::Thinking,
        AgentStatus::RunningTools,
        AgentStatus::WaitingUser,
        AgentStatus::Compacting,
        AgentStatus::Sleeping,
    ] {
        assert!(s.is_busy());
    }

    let now = Utc::now();
    let run = Uuid::new_v4();
    let se = SessionEvent {
        seq: 42,
        ts: now,
        run_id: Some(run),
        kind: EventKind::UserMessage {
            parts: vec![Part::text("hi")],
            injected: false,
            queued_id: Some(9),
            model: None,
        },
    };
    let v = serde_json::to_value(&se).unwrap();
    assert_eq!(v["type"], json!("user_message"));
    assert_eq!(v["seq"], json!(42));
    assert_eq!(v["run_id"], json!(run.to_string()));
    assert!(v.get("kind").is_none());
    assert_eq!(v["queued_id"], json!(9));
    let back: SessionEvent = serde_json::from_value(v).unwrap();
    assert_eq!(back.seq, 42);
    assert!(matches!(back.kind, EventKind::UserMessage { queued_id: Some(9), .. }));

    // 老日志缺省字段走 default
    let old_a: SessionEvent = serde_json::from_value(json!({
        "seq": 1, "ts": now, "type": "assistant_message"
    }))
    .unwrap();
    match old_a.kind {
        EventKind::AssistantMessage { text, finish, tool_calls, .. } => {
            assert_eq!(text, "");
            assert_eq!(finish, FinishReason::Stop);
            assert!(tool_calls.is_empty());
        }
        _ => panic!("expected assistant_message"),
    }
    let old_t: SessionEvent = serde_json::from_value(json!({
        "seq": 2, "ts": now, "type": "tool_result", "call_id": "c", "name": "read", "content": "ok"
    }))
    .unwrap();
    match old_t.kind {
        EventKind::ToolResult { is_error, duration_ms, images, .. } => {
            assert!(!is_error && duration_ms == 0 && images.is_empty());
        }
        _ => panic!("expected tool_result"),
    }
    assert!(serde_json::from_value::<SessionEvent>(json!({"seq":1,"ts":now,"type":"nonexistent"})).is_err());
    // 未知额外字段被忽略
    assert!(
        serde_json::from_value::<SessionEvent>(
            json!({"seq":1,"ts":now,"type":"notice","level":"info","text":"ok","extra":1})
        )
        .is_ok()
    );

    let comp = SessionEvent {
        seq: 3,
        ts: now,
        run_id: None,
        kind: EventKind::Compaction {
            summary: "s".into(),
            first_kept_seq: 5,
            tokens_before: 0,
            tokens_after: None,
            native: None,
            protected_user_seq: None,
            pruned_outputs: BTreeMap::new(),
        },
    };
    let cv = serde_json::to_value(&comp).unwrap();
    assert!(cv.get("run_id").is_none() && cv.get("tokens_after").is_none() && cv.get("pruned_outputs").is_none());
    assert!(cv.get("protected_user_seq").is_none());
}

#[tokio::test]
async fn bus合并规则跨会话隔离与丢弃bus后尾包排空() {
    ensure_home();
    let bus = Bus::default();
    let rx = bus.subscribe();
    let low = bus.subscribe_low_freq();
    assert_eq!(bus.subscriber_count(), 2);

    let live = |sid: &str, ev: LiveEvent| HarnessEvent::Live { session_id: sid.into(), event: ev };
    bus.emit(live("s1", LiveEvent::TextDelta("a".into())));
    bus.emit(live("s1", LiveEvent::TextDelta("b".into())));
    bus.emit(live("s2", LiveEvent::TextDelta("x".into())));
    bus.emit(live("s2", LiveEvent::TextDelta("y".into())));
    bus.emit(live("s1", LiveEvent::ToolArgs { index: 0, call_id: None, name: None, delta: "{\"a\"".into() }));
    bus.emit(live(
        "s1",
        LiveEvent::ToolArgs { index: 0, call_id: Some("id1".into()), name: Some("fn".into()), delta: ":1}".into() },
    ));
    bus.emit(live("s1", LiveEvent::ToolProgress { call_id: "c1".into(), chunk: "p1".into() }));
    bus.emit(live("s1", LiveEvent::ToolProgress { call_id: "c1".into(), chunk: "p2".into() }));
    bus.emit(live("s1", LiveEvent::Throughput { tps: 1.0, tokens: 1 }));
    bus.emit(live("s1", LiveEvent::Throughput { tps: 9.0, tokens: 9 }));
    bus.emit(live("s1", LiveEvent::Status(AgentStatus::Thinking)));
    bus.emit(HarnessEvent::NotesChanged);

    // 低频订阅者只收 Status 与 NotesChanged
    assert!(matches!(low.try_recv(), Ok(HarnessEvent::Live { event: LiveEvent::Status(AgentStatus::Thinking), .. })));
    assert!(matches!(low.try_recv(), Ok(HarnessEvent::NotesChanged)));
    assert!(low.try_recv().is_err());

    drop(bus);
    // Bus 释放后队列里已入队的事件仍应全部按序取出，随后才报关闭
    let mut got = Vec::new();
    while let Ok(ev) = timeout(Duration::from_secs(2), rx.recv()).await.unwrap() {
        got.push(ev);
    }
    assert_eq!(got.len(), 7, "相邻可合并项各合并成一条：{got:?}");
    assert!(matches!(&got[0], HarnessEvent::Live { event: LiveEvent::TextDelta(t), .. } if t == "ab"));
    assert!(matches!(&got[1], HarnessEvent::Live { event: LiveEvent::TextDelta(t), .. } if t == "xy"));
    match &got[2] {
        HarnessEvent::Live { event: LiveEvent::ToolArgs { index, call_id, name, delta }, .. } => {
            assert_eq!(*index, 0);
            assert_eq!(call_id.as_deref(), Some("id1"));
            assert_eq!(name.as_deref(), Some("fn"));
            assert_eq!(delta, "{\"a\":1}");
        }
        other => panic!("expected ToolArgs, got {other:?}"),
    }
    assert!(
        matches!(&got[3], HarnessEvent::Live { event: LiveEvent::ToolProgress { chunk, .. }, .. } if chunk == "p1p2")
    );
    assert!(
        matches!(&got[4], HarnessEvent::Live { event: LiveEvent::Throughput { tps, tokens }, .. } if *tps == 9.0 && *tokens == 9)
    );
    assert!(matches!(&got[5], HarnessEvent::Live { event: LiveEvent::Status(_), .. }));
    assert!(matches!(&got[6], HarnessEvent::NotesChanged));

    let bus2 = Bus::default();
    let rx2 = bus2.subscribe();
    bus2.emit(live("s1", LiveEvent::Throughput { tps: 1.0, tokens: 1 }));
    bus2.emit(live("s1", LiveEvent::Throughput { tps: 9.0, tokens: 9 }));
    drop(bus2);
    let first = rx2.recv_blocking().unwrap();
    assert!(matches!(first, HarnessEvent::Live { event: LiveEvent::Throughput { tps: 9.0, .. }, .. }));
    assert!(rx2.recv_blocking().is_err());
    assert!(rx2.try_recv().is_err());
}

#[test]
fn bus不同index工具参数不合并且弱引用自动清理() {
    ensure_home();
    let bus = Bus::default();
    let rx = bus.subscribe();
    {
        let _short = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);
    }
    assert_eq!(bus.subscriber_count(), 1);
    let live = |ev: LiveEvent| HarnessEvent::Live { session_id: "s".into(), event: ev };
    bus.emit(live(LiveEvent::ToolArgs { index: 0, call_id: Some("a".into()), name: None, delta: "x".into() }));
    bus.emit(live(LiveEvent::ToolArgs { index: 1, call_id: Some("b".into()), name: None, delta: "y".into() }));
    assert!(rx.try_recv().is_ok());
    assert!(rx.try_recv().is_ok());
    assert!(matches!(rx.try_recv(), Err(async_channel::TryRecvError::Empty)));
}

#[test]
fn repair_messages补孤儿结果丢孤儿结果保顺序() {
    ensure_home();
    let msgs = vec![
        Message::assistant("start"),
        Message {
            role: Role::Assistant,
            parts: Vec::new(),
            reasoning: None,
            tool_calls: vec![call("a"), call("b")],
            tool_call_id: None,
            provider_data: None,
        },
        Message::tool_result("b", "result-b"),
        // 重复 b 结果是孤儿结果，应丢弃
        Message::tool_result("b", "dup-b"),
        // 孤儿 tool 结果丢弃
        Message::tool_result("never-called", "orphan"),
        Message { role: Role::Tool, parts: vec![Part::text("no-id")], tool_call_id: None, ..Message::user("") },
        Message::user("next user"),
        // 末尾未闭环的调用在结尾补结果
        Message {
            role: Role::Assistant,
            parts: Vec::new(),
            reasoning: None,
            tool_calls: vec![call("c")],
            tool_call_id: None,
            provider_data: None,
        },
    ];
    let out = repair_messages(msgs);
    let kinds: Vec<(Role, String)> = out.iter().map(|m| (m.role, m.tool_call_id.clone().unwrap_or_default())).collect();
    assert_eq!(
        kinds,
        vec![
            (Role::Assistant, String::new()),
            (Role::Assistant, String::new()),
            (Role::Tool, "b".into()),
            (Role::Tool, "a".into()),
            (Role::User, String::new()),
            (Role::Assistant, String::new()),
            (Role::Tool, "c".into()),
        ]
    );
    let synthesized = &out[3];
    assert!(synthesized.text().contains("中断"), "合成结果说明被中断：{}", synthesized.text());
}

#[test]
fn derive_messages压缩切点受保护用户消息与空助手丢弃() {
    ensure_home();
    let events = vec![
        ev(1, None, user("早期问题")),
        ev(2, None, assistant("早期回答", vec![])),
        ev(3, None, EventKind::Notice { level: NoticeLevel::Info, text: "提示".into() }),
        ev(
            4,
            None,
            EventKind::Compaction {
                summary: "摘要正文".into(),
                first_kept_seq: 6,
                tokens_before: 500,
                tokens_after: Some(50),
                native: None,
                protected_user_seq: Some(1),
                pruned_outputs: BTreeMap::new(),
            },
        ),
        ev(5, None, assistant("", vec![])), // 空文本且无工具调用的助手事件被跳过
        ev(6, None, user("保留问题")),
        ev(7, None, assistant("保留回答", vec![])),
    ];
    let msgs = derive_messages(&events);
    assert_eq!(msgs.len(), 4);
    assert_eq!(msgs[0].text(), format!("{COMPACTION_PREFIX}摘要正文"));
    assert_eq!(msgs[1].text(), "早期问题");
    assert_eq!(msgs[2].text(), "保留问题");
    assert_eq!(msgs[3].text(), "保留回答");
    assert!(msgs.iter().all(|m| m.text() != "提示"));

    // 摘要为空时不插入摘要消息
    let empty_summary = vec![ev(
        1,
        None,
        EventKind::Compaction {
            summary: String::new(),
            first_kept_seq: 10,
            tokens_before: 0,
            tokens_after: None,
            native: None,
            protected_user_seq: None,
            pruned_outputs: BTreeMap::new(),
        },
    )];
    assert!(derive_messages(&empty_summary).is_empty());
}

#[test]
fn session创建追加元数据持久化与pre_plan状态() {
    ensure_home();
    let store = Arc::new(MemoryStore::default());
    let bus = Bus::default();
    let s = Session::create(meta("s1"), store.clone(), bus).unwrap();
    assert_eq!(s.event_count(), 0);
    assert_eq!(s.meta().root_id(), "s1");
    assert!(!s.meta().is_child() && !s.meta().is_archived() && !s.meta().is_scheduled());

    let rev0 = s.events_revision();
    assert!(s.append_many(Vec::new()).is_empty());
    assert_eq!(s.events_revision(), rev0);

    let a = s.append(user("第一条"));
    let b = s.append_many(vec![assistant("回答", vec![]), tool_res("orphan", "orphan")]);
    assert_eq!(a.seq, 1);
    assert_eq!(b.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 3]);
    assert!(s.events_revision() > rev0);
    let stored = store.load("s1").unwrap().unwrap().1;
    assert_eq!(stored.len(), 3);

    let before_flags_updated = s.meta().updated_at;
    s.set_pinned(true);
    s.set_unread(true);
    s.set_archived(Some(Utc::now()));
    let completed = Utc::now();
    s.mark_completed(completed);
    let saved = store.meta("s1").unwrap().unwrap();
    assert!(saved.pinned && saved.unread && saved.is_archived() && saved.last_completed_at.is_some());
    assert_eq!(saved.updated_at, before_flags_updated, "置顶/未读/归档不改 updated_at");

    s.set_pre_plan_state(Some(ModelRef::new("p", "m")), Some(ReasoningEffort::Low));
    assert_eq!(s.meta().pre_plan_model, Some(ModelRef::new("p", "m")));
    assert_eq!(s.take_pre_plan_state(), (Some(ModelRef::new("p", "m")), Some(ReasoningEffort::Low)));
    assert_eq!(s.take_pre_plan_state(), (None, None));
    assert_eq!(s.meta().pre_plan_model, None);

    assert!(is_default_title(default_title()));
    assert!(!is_default_title("自定义标题"));
    assert_eq!(display_title("自定义标题"), "自定义标题");
    assert_eq!(display_title(default_title()), default_title());
}

#[test]
fn session_restore队列去重损坏保护与父子元数据() {
    ensure_home();
    let store = Arc::new(MemoryStore::default());
    let bus = Bus::default();
    let mut m = meta("child");
    m.parent = Some(ParentLink {
        session_id: "p1".into(),
        root_session_id: "root".into(),
        call_id: "c".into(),
        depth: 2,
        root_run_id: None,
    });
    m.schedule_task_id = Some("task-1".into());
    assert_eq!(m.root_id(), "root");
    assert_eq!(m.depth(), 2);
    assert!(m.is_child() && m.is_scheduled() && !m.read_only());

    // 角色只读或旧 explore profile 都算只读
    m.role = Some(serde_json::from_value(json!({"id":"r","name":"R","revision":1,"read_only":true})).unwrap());
    assert!(m.read_only());
    m.role = None;
    m.profile = Some("explore".into());
    assert!(m.read_only());
    m.profile = None;

    let q =
        |id: u64, text: &str| djg_core::QueuedMessage { id, parts: vec![Part::text(text)], model: None, sleep: None };
    m.pending_inputs = vec![q(10, "已入日志"), q(11, "睡眠已入日志"), q(12, "仍在队列")];
    let events = vec![
        SessionEvent {
            seq: 1,
            ts: Utc::now(),
            run_id: None,
            kind: EventKind::UserMessage {
                parts: vec![Part::text("a")],
                injected: false,
                queued_id: Some(10),
                model: None,
            },
        },
        SessionEvent {
            seq: 2,
            ts: Utc::now(),
            run_id: None,
            kind: EventKind::SleepStarted {
                sleep_id: "sl".into(),
                raw: String::new(),
                wake_at: Utc::now(),
                total_secs: 60,
                queued_id: Some(11),
            },
        },
    ];
    m.storage_needs_repair = true;
    let s = Session::restore(m, events, store, bus);
    assert_eq!(s.meta().pending_inputs.iter().map(|p| p.id).collect::<Vec<_>>(), vec![12]);
    assert_eq!(s.event_count(), 2);
    assert!(s.save_error().is_some());
    assert!(s.claim_writer().is_err(), "需要修复的会话拒绝抢写锁");

    // storage_needs_repair 是运行时字段，不随 serde 落盘
    let v = serde_json::to_value(s.meta()).unwrap();
    assert!(v.get("storage_needs_repair").is_none());
}

struct PartialFailStore {
    inner: MemoryStore,
    fail_at: std::sync::atomic::AtomicUsize,
    fail_now: std::sync::atomic::AtomicBool,
}

impl SessionStore for PartialFailStore {
    fn create(&self, m: &SessionMeta) -> io::Result<()> {
        self.inner.create(m)
    }
    fn append(&self, id: &str, e: &SessionEvent) -> io::Result<()> {
        let n = self.fail_at.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail_now.load(std::sync::atomic::Ordering::SeqCst) && n == 1 {
            return Err(io::Error::other("disk full"));
        }
        self.inner.append(id, e)
    }
    fn save_meta(&self, m: &SessionMeta) -> io::Result<()> {
        self.inner.save_meta(m)
    }
    fn load(&self, id: &str) -> io::Result<Option<(SessionMeta, Vec<SessionEvent>)>> {
        self.inner.load(id)
    }
    fn list(&self) -> io::Result<Vec<SessionMeta>> {
        self.inner.list()
    }
    fn delete(&self, id: &str) -> io::Result<()> {
        self.inner.delete(id)
    }
    fn artifact_dir(&self, id: &str) -> PathBuf {
        self.inner.artifact_dir(id)
    }
}

#[test]
fn session_store默认批量追加部分失败与修复和检索() {
    ensure_home();
    let store = PartialFailStore {
        inner: MemoryStore::default(),
        fail_at: std::sync::atomic::AtomicUsize::new(0),
        fail_now: std::sync::atomic::AtomicBool::new(true),
    };
    assert!(store.durable());
    assert_eq!(store.writer_state("any"), WriterState::Free);
    store.create(&meta("s")).unwrap();

    let batch: Vec<SessionEvent> = (1..=4).map(|i| ev(i, None, user(&format!("m{i}")))).collect();
    let (written, res) = store.append_batch("s", &batch);
    assert_eq!(written, 1);
    assert!(res.is_err());
    assert_eq!(store.load("s").unwrap().unwrap().1.len(), 1);

    // 关闭故障后走默认 repair 重建全部事件
    store.fail_now.store(false, std::sync::atomic::Ordering::SeqCst);
    store.repair(&meta("s"), &batch).unwrap();
    let loaded = store.load("s").unwrap().unwrap().1;
    assert_eq!(loaded.len(), 4);
    assert_eq!(store.meta("s").unwrap().unwrap().id, "s");

    let found = store
        .first_matching_event(
            "s",
            &|e| matches!(&e.kind, EventKind::UserMessage { parts, .. } if parts.first() == Some(&Part::text("m3"))),
        )
        .unwrap()
        .unwrap();
    assert_eq!(found.seq, 3);
    assert!(store.any_message("s", &|e| matches!(e.kind, EventKind::UserMessage { .. })).unwrap());
    assert!(!store.any_message("s", &|e| matches!(e.kind, EventKind::TurnFinished { .. })).unwrap());
    assert!(store.first_matching_event("s", &|_| true).unwrap().unwrap().seq == 1);
    assert_eq!(store.list().unwrap().len(), 1);

    store.force_delete("s").unwrap();
    assert!(store.load("s").unwrap().is_none());
    assert!(store.scan("s", &mut |_| {}).unwrap().is_none());
}

#[test]
fn memory_store对不存在会话的追加返回错误且不写入() {
    ensure_home();
    let store = MemoryStore::default();
    let e = ev(1, None, user("x"));
    assert_eq!(store.append("missing", &e).unwrap_err().kind(), std::io::ErrorKind::NotFound);
    let (n, res) = store.append_batch("missing", &[e.clone(), e.clone()]);
    assert_eq!(n, 0);
    assert_eq!(res.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    assert!(store.load("missing").unwrap().is_none());
    assert!(store.meta("missing").unwrap().is_none());
    assert!(store.delete("missing").is_ok());

    // create 同 id 会覆盖已有事件
    store.create(&meta("dup")).unwrap();
    store.append("dup", &e).unwrap();
    assert_eq!(store.load("dup").unwrap().unwrap().1.len(), 1);
    store.create(&meta("dup")).unwrap();
    assert_eq!(store.load("dup").unwrap().unwrap().1.len(), 0);
}

#[test]
fn 权限沙箱工具模式serde命名与会话元数据默认值及准入() {
    ensure_home();
    use djg_core::{PermissionMode, SandboxMode, ToolMode};
    assert_eq!(PermissionMode::default(), PermissionMode::Ask);
    assert_eq!(serde_json::to_value(PermissionMode::AutoEdit).unwrap(), json!("auto_edit"));
    assert_eq!(SandboxMode::default(), SandboxMode::WorkspaceWrite);
    assert_eq!(serde_json::to_value(SandboxMode::ReadOnly).unwrap(), json!("read-only"), "沙箱模式用 kebab-case 落盘");
    assert_eq!(serde_json::to_value(SandboxMode::WorkspaceWrite).unwrap(), json!("workspace-write"));
    assert_eq!(serde_json::to_value(SandboxMode::DangerFullAccess).unwrap(), json!("danger-full-access"));
    for sb in SandboxMode::ALL {
        assert_eq!(
            sb.as_str(),
            match sb {
                SandboxMode::ReadOnly => "read-only",
                SandboxMode::WorkspaceWrite => "workspace-write",
                SandboxMode::DangerFullAccess => "danger-full-access",
            }
        );
        assert_eq!(serde_json::from_str::<SandboxMode>(&serde_json::to_string(&sb).unwrap()).unwrap(), sb);
        assert!(!sb.label().is_empty() && !sb.description().is_empty());
    }
    assert!(serde_json::from_value::<SandboxMode>(json!("read_only")).is_err(), "旧 snake_case 拼写不被接受");

    let m = meta("defaults-check");
    assert_eq!(m.permission_mode, PermissionMode::Ask);
    assert_eq!(m.sandbox_mode, SandboxMode::WorkspaceWrite);
    assert_eq!(m.tool_mode, ToolMode::Full);
    assert_eq!(m.reasoning_effort, ReasoningEffort::High);

    use djg_core::tool::ToolKind;
    assert!(ToolMode::Full.allows_tool("anything", ToolKind::Computer));
    assert!(!ToolMode::Chat.allows_tool("read", ToolKind::Read));
    assert!(ToolMode::Code.allows_tool("bash", ToolKind::Execute));
    assert!(!ToolMode::Code.allows_tool("web_search", ToolKind::Fetch));
    assert!(!ToolMode::Code.allows_tool("office_read", ToolKind::Read), "Code 模式排除 office_ 前缀");
    assert!(!ToolMode::Code.allows_tool("mcp_tool_search", ToolKind::Other), "mcp_tool_search 在 Code 模式显式排除");
    assert!(
        ToolMode::Minimal.allows_tool("exit_plan_mode", ToolKind::Other),
        "Minimal 放行 exit_plan_mode 避免 Plan 卡死"
    );
    assert!(!ToolMode::Minimal.allows_tool("glob", ToolKind::Search));
}
