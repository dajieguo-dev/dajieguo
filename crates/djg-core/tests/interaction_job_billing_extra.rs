//! Interactions 审批守卫、权限变更、取消清理，以及 JobManager 并发上限、输出截断、回调、取消与 panic 恢复测试。
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use djg_core::control::ControlResult;
use djg_core::event::{Bus, HarnessEvent, LiveEvent};
use djg_core::interaction::{
    AllowScope, ApprovalDecision, ApprovalRequest, QuestionItem, QuestionOption, QuestionRequest, Risk,
};
use djg_core::job::{JobKind, JobManager, JobStatus};
use djg_core::tool::ToolKind;
use tokio_util::sync::CancellationToken;

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = PathBuf::from("/tmp/djg-test-core-agent");
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只执行一次。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

fn areq(id: &str, root: &str) -> ApprovalRequest {
    ApprovalRequest {
        id: id.into(),
        session_id: format!("{root}-child"),
        root_session_id: root.into(),
        call_id: format!("call-{id}"),
        tool: "bash".into(),
        tool_kind: ToolKind::Execute,
        summary: "执行命令".into(),
        detail: Some("ls".into()),
        paths: Vec::new(),
        reason: "需要确认".into(),
        risk: Risk::Normal,
        scope_label: None,
        policy_revision: 7,
        args_digest: format!("digest-{id}"),
        restore: None,
    }
}

fn qreq(id: &str, root: &str, preview: bool) -> QuestionRequest {
    QuestionRequest {
        id: id.into(),
        session_id: root.into(),
        root_session_id: root.into(),
        call_id: format!("qcall-{id}"),
        items: vec![QuestionItem {
            question: "选哪个？".into(),
            header: None,
            options: vec![QuestionOption { label: "A".into(), description: None }],
            multi_select: false,
        }],
        preview: preview.then(|| "计划预览".into()),
    }
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !cond() {
        assert!(tokio::time::Instant::now() < deadline, "等待条件超时");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn drain_events(rx: &djg_core::BusReceiver) -> Vec<LiveEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let HarnessEvent::Live { event, .. } = ev {
            out.push(event);
        }
    }
    out
}

#[tokio::test]
async fn approval注册守卫拒绝与权限版本核对() {
    ensure_home();
    let bus = Bus::default();
    let rx = bus.subscribe();
    let interactions = Arc::new(djg_core::interaction::Interactions::new(bus.clone()));

    // still_needed 为 false 直接 Recheck，不留 pending、不发事件
    let d = interactions.request_approval(areq("a0", "r"), &CancellationToken::new(), || false).await;
    assert!(matches!(d, ApprovalDecision::Recheck));
    assert!(interactions.pending_all().is_empty());
    assert!(rx.try_recv().is_err());

    // 启动真实审批并核对 InteractionGuard 字段
    let i2 = interactions.clone();
    let task =
        tokio::spawn(async move { i2.request_approval(areq("a1", "r"), &CancellationToken::new(), || true).await });
    wait_until(|| interactions.pending_all().len() == 1).await;
    let evs = drain_events(&rx);
    assert_eq!(evs.len(), 1);
    assert!(matches!(evs[0], LiveEvent::ApprovalRequested(_)));

    let pending = &interactions.pending_all()[0];
    let guard = pending.guard();
    assert_eq!(guard.interaction_id, "a1");
    assert_eq!(guard.root_session_id, "r");
    assert_eq!(guard.args_digest, "digest-a1");
    assert_eq!(guard.policy_revision, 7);

    // 参数摘要被改 / 权限版本不一致的 Allow -> Stale 且仍 pending
    let mut bad_guard = guard.clone();
    bad_guard.args_digest = "other".into();
    assert_eq!(
        interactions.resolve_approval_checked(&bad_guard, ApprovalDecision::Allow(AllowScope::Once), 7),
        ControlResult::Stale
    );
    assert_eq!(
        interactions.resolve_approval_checked(&guard, ApprovalDecision::Allow(AllowScope::Session), 8),
        ControlResult::Stale
    );
    assert_eq!(interactions.pending_all().len(), 1);

    // 另一个守卫 CallId 不匹配时即使 Deny 也 Stale；守卫一致但权限版本前进时 Deny 仍 Accepted
    let mut bad_call = guard.clone();
    bad_call.call_id = "wrong".into();
    assert_eq!(
        interactions.resolve_approval_checked(&bad_call, ApprovalDecision::Deny { feedback: None }, 7),
        ControlResult::Stale
    );
    assert_eq!(
        interactions.resolve_approval_checked(&guard, ApprovalDecision::Deny { feedback: Some("不改了".into()) }, 99),
        ControlResult::Accepted
    );

    let got = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap();
    assert!(matches!(got, ApprovalDecision::Deny { feedback: Some(_) }));
    assert!(interactions.pending_all().is_empty());
    // 已完成再 resolve -> AlreadyDone / resolve_approval 返回 false
    assert_eq!(
        interactions.resolve_approval_checked(&guard, ApprovalDecision::Allow(AllowScope::Once), 7),
        ControlResult::AlreadyDone
    );
    assert!(!interactions.resolve_approval("a1", ApprovalDecision::Deny { feedback: None }));
    let tail = drain_events(&rx);
    assert!(tail.iter().any(|e| matches!(e, LiveEvent::InteractionResolved { id } if id == "a1")));
}

#[tokio::test]
async fn question守卫与类型交叉resolve安全() {
    ensure_home();
    let bus = Bus::default();
    let interactions = Arc::new(djg_core::interaction::Interactions::new(bus));

    let q1 = qreq("q1", "root-a", false);
    let i = interactions.clone();
    let q1c = q1.clone();
    let task = tokio::spawn(async move { i.ask(q1c, &CancellationToken::new()).await });
    wait_until(|| interactions.pending_all().len() == 1).await;

    // 不能拿审批接口去 resolve 提问
    assert!(!interactions.resolve_approval("q1", ApprovalDecision::Deny { feedback: None }));
    assert_eq!(interactions.pending_all().len(), 1);

    let real_guard = interactions.pending_all()[0].guard();
    assert_eq!(real_guard.tool, "");
    // 错误的 root_session_id -> Stale
    let mut wrong_root = real_guard.clone();
    wrong_root.root_session_id = "root-b".into();
    assert_eq!(interactions.resolve_question_checked(&wrong_root, None), ControlResult::Stale);
    assert_eq!(
        interactions.resolve_question_checked(&real_guard, Some(vec![vec!["A".into()]])),
        ControlResult::Accepted
    );
    assert_eq!(interactions.resolve_question_checked(&real_guard, None), ControlResult::AlreadyDone);

    let ans = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap().unwrap();
    assert_eq!(ans, vec![vec!["A".to_string()]]);
}

#[tokio::test]
async fn 取消cancel_root与permissions_changed行为() {
    ensure_home();
    let bus = Bus::default();
    let interactions = Arc::new(djg_core::interaction::Interactions::new(bus.clone()));

    // token 已取消：立即 Deny 且清理 pending 并广播 InteractionResolved
    let bus_rx = bus.subscribe();
    let token = CancellationToken::new();
    token.cancel();
    let d = interactions.request_approval(areq("cancel-me", "r1"), &token, || true).await;
    assert!(matches!(d, ApprovalDecision::Deny { feedback: Some(_) }));
    assert!(interactions.pending_all().is_empty());
    let evs = drain_events(&bus_rx);
    assert!(evs.iter().any(|e| matches!(e, LiveEvent::ApprovalRequested(_))));
    assert!(evs.iter().any(|e| matches!(e, LiveEvent::InteractionResolved { id } if id == "cancel-me")));

    // 并发挂 4 个交互：r1 审批、r1 带预览提问、r1 普通提问、r2 审批
    let i = interactions.clone();
    let c1 = tokio::spawn({
        let i = i.clone();
        async move { i.request_approval(areq("ap-r1", "r1"), &CancellationToken::new(), || true).await }
    });
    let q_plan = tokio::spawn({
        let i = i.clone();
        async move { i.ask(qreq("q-plan", "r1", true), &CancellationToken::new()).await }
    });
    let q_norm = tokio::spawn({
        let i = i.clone();
        async move { i.ask(qreq("q-norm", "r1", false), &CancellationToken::new()).await }
    });
    let c2 = tokio::spawn({
        let i = i.clone();
        async move { i.request_approval(areq("ap-r2", "r2"), &CancellationToken::new(), || true).await }
    });
    wait_until(|| interactions.pending_all().len() == 4).await;

    // permissions_changed(auto = true)：r1 审批 Recheck，r1 带预览提问被取消（None），普通提问与 r2 审批保留
    interactions.permissions_changed("r1", true);
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), c1).await.unwrap().unwrap(),
        ApprovalDecision::Recheck
    ));
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), q_plan).await.unwrap().unwrap(), None);
    assert_eq!(interactions.pending_all().len(), 2);
    assert_eq!(interactions.pending_for("r1").len(), 1, "普通提问不在 auto 权限变更中取消");

    assert!(interactions.resolve_question("q-norm", Some(vec![vec!["B".into()]])));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), q_norm).await.unwrap().unwrap(),
        Some(vec![vec!["B".to_string()]])
    );
    assert!(interactions.pending_for("r1").is_empty());
    interactions.permissions_changed("r1", false); // 不影响 r2
    assert_eq!(interactions.pending_all().len(), 1);
    assert!(interactions.resolve_approval("ap-r2", ApprovalDecision::Allow(AllowScope::Once)));
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), c2).await.unwrap().unwrap(),
        ApprovalDecision::Allow(AllowScope::Once)
    ));

    // cancel_root 只取消指定根会话
    let qa = tokio::spawn({
        let i = interactions.clone();
        async move { i.ask(qreq("qa", "ra", false), &CancellationToken::new()).await }
    });
    let qb = tokio::spawn({
        let i = interactions.clone();
        async move { i.request_approval(areq("qb", "rb"), &CancellationToken::new(), || true).await }
    });
    wait_until(|| interactions.pending_all().len() == 2).await;
    interactions.cancel_root("ra");
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), qa).await.unwrap().unwrap(), None);
    assert_eq!(interactions.pending_all().len(), 1);
    interactions.cancel_root("rb");
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(2), qb).await.unwrap().unwrap(),
        ApprovalDecision::Deny { feedback: Some(_) }
    ));
    assert!(interactions.pending_all().is_empty());
}

#[tokio::test]
async fn 放弃审批future时守卫清理pending并广播() {
    ensure_home();
    let bus = Bus::default();
    let rx = bus.subscribe();
    let interactions = Arc::new(djg_core::interaction::Interactions::new(bus));

    // 用超时抢占正在等待的 future，模拟调用方提前放弃（drop future）
    let token = CancellationToken::new();
    let fut = interactions.request_approval(areq("drop-it", "r"), &token, || true);
    assert!(tokio::time::timeout(Duration::from_millis(20), fut).await.is_err());
    assert!(interactions.pending_all().is_empty(), "PendingGuard Drop 应清理 pending");
    let evs = drain_events(&rx);
    assert!(evs.iter().any(|e| matches!(e, LiveEvent::InteractionResolved { id } if id == "drop-it")));
}

#[test]
fn job_status标签与running判定() {
    ensure_home();
    assert!(JobStatus::Running.is_running());
    assert!(!JobStatus::Killed.is_running());
    assert!(!JobStatus::Completed { exit_code: None }.is_running());
    for s in [
        JobStatus::Running,
        JobStatus::Completed { exit_code: Some(0) },
        JobStatus::Completed { exit_code: Some(3) },
        JobStatus::Failed("x".into()),
        JobStatus::Killed,
    ] {
        assert!(!s.label().is_empty());
    }
    assert_ne!(
        JobStatus::Completed { exit_code: Some(0) }.label(),
        JobStatus::Completed { exit_code: Some(3) }.label()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_manager并发上限预取消未知id与查询过滤() {
    ensure_home();
    let mgr = Arc::new(JobManager::new(Bus::default(), tokio::runtime::Handle::current(), 0));
    let run_a = uuid::Uuid::new_v4();
    let run_b = uuid::Uuid::new_v4();

    // max_jobs = 0 被压到 1
    let id1 = mgr
        .spawn("s1", Some(run_a), &CancellationToken::new(), "long", JobKind::Command, |h| async move {
            h.cancel.cancelled().await;
            JobStatus::Completed { exit_code: Some(0) } // 即使执行体返回 Completed，被 kill 过也改写为 Killed
        })
        .unwrap();
    assert!(
        mgr.spawn("s1", Some(run_a), &CancellationToken::new(), "second", JobKind::Command, |_| async {
            JobStatus::Completed { exit_code: Some(0) }
        })
        .is_err(),
        "已达并发上限应拒绝"
    );
    assert_eq!(mgr.running_count(), 1);
    assert_eq!(mgr.active_run_ids().into_iter().collect::<Vec<_>>(), vec![run_a]);
    assert_eq!(mgr.list_run(run_a).len(), 1);
    assert!(mgr.list_run(run_b).is_empty());
    assert_eq!(mgr.list("s1").len(), 1);
    assert!(mgr.list("other").is_empty());

    assert!(!mgr.kill("job_nonexistent"));
    assert!(mgr.info("job_nonexistent").is_none());
    assert!(mgr.read_output("job_nonexistent").is_none());
    assert!(mgr.wait("job_nonexistent", Duration::from_millis(10)).await.is_none());
    assert!(mgr.wait_new_output("job_nonexistent", Duration::from_millis(10)).await.is_none());

    assert!(mgr.kill(&id1));
    let info =
        tokio::time::timeout(Duration::from_secs(2), mgr.wait(&id1, Duration::from_secs(2))).await.unwrap().unwrap();
    assert_eq!(info.status, JobStatus::Killed);
    assert_eq!(info.label, "long");
    assert!(info.finished_at.is_some());
    assert!(!info.status.is_running());

    // caller_cancel 预先取消：拒绝且不插入记录
    let pre = CancellationToken::new();
    pre.cancel();
    assert!(mgr.spawn("s1", Some(run_b), &pre, "pre", JobKind::Command, |_| async { JobStatus::Killed }).is_err());
    assert_eq!(mgr.list("s1").len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job_output增量读取与截断正确() {
    ensure_home();
    let mgr = JobManager::new(Bus::default(), tokio::runtime::Handle::current(), 5);
    let (gate_tx, mut gate_rx) = tokio::sync::mpsc::unbounded_channel::<u8>();
    let id = mgr
        .spawn("s", None, &CancellationToken::new(), "out", JobKind::Command, move |h| async move {
            h.append("");
            h.append("第一段");
            while (gate_rx.recv().await).is_some() {}
            h.append("+第二段");
            JobStatus::Completed { exit_code: Some(0) }
        })
        .unwrap();

    let info = tokio::time::timeout(Duration::from_secs(2), mgr.wait_new_output(&id, Duration::from_secs(2)))
        .await
        .unwrap()
        .unwrap();
    assert!(info.status.is_running(), "第一次新输出时任务仍在运行");
    let (t1, _) = mgr.read_output(&id).unwrap();
    assert_eq!(t1, "第一段");
    assert_eq!(mgr.read_output(&id).unwrap().0, "");

    drop(gate_tx);
    let finished = mgr.wait(&id, Duration::from_secs(2)).await.unwrap();
    assert_eq!(finished.status, JobStatus::Completed { exit_code: Some(0) });
    assert_eq!(mgr.read_output(&id).unwrap().0, "+第二段");

    // 超限截断（1.2MB -> cut 600k）：第一段 700k 未读 + 第二段 500k，砍半后恰好剩 100k 'a' + 500k 'b'，read_upto 归零
    let id2 = mgr
        .spawn("s", None, &CancellationToken::new(), "big", JobKind::Subagent, move |h| async move {
            h.append(&"a".repeat(700_000));
            h.append(&"b".repeat(500_000));
            JobStatus::Completed { exit_code: Some(0) }
        })
        .unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), mgr.wait(&id2, Duration::from_secs(3)))
            .await
            .unwrap()
            .unwrap()
            .status,
        JobStatus::Completed { exit_code: Some(0) }
    );
    let (text, _) = mgr.read_output(&id2).unwrap();
    assert_eq!(text.len(), 600_000);
    assert!(text.starts_with("aaaa") && text.ends_with("bbbb"));

    // 多字节 UTF-8 字符跨界安全：600KB 中文（200k 个 3 字节字符）+ 600KB 中文，cut 落在字符中间会被推到边界
    let id_utf = mgr
        .spawn("s", None, &CancellationToken::new(), "utf", JobKind::Subagent, move |h| async move {
            h.append(&"甲".repeat(200_000)); // 600k 字节，其中 300k 后 cut=600k 落在偶数边界，再换一个非对齐字节数
            h.append(&"乙".repeat(200_001));
            JobStatus::Completed { exit_code: Some(0) }
        })
        .unwrap();
    mgr.wait(&id_utf, Duration::from_secs(3)).await.unwrap();
    let (utf_text, _) = mgr.read_output(&id_utf).unwrap();
    assert!(utf_text.chars().all(|c| c == '甲' || c == '乙'));

    // 空 append 不增加版本，不触发 wait_new_output 立即返回（超时返回）
    let id3 = mgr
        .spawn("s", None, &CancellationToken::new(), "quiet", JobKind::Command, |h| async move {
            h.cancel.cancelled().await;
            JobStatus::Killed
        })
        .unwrap();
    let t0 = tokio::time::Instant::now();
    mgr.wait_new_output(&id3, Duration::from_millis(40)).await.unwrap();
    assert!(t0.elapsed() >= Duration::from_millis(30));
    mgr.kill(&id3);
    mgr.wait(&id3, Duration::from_secs(2)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn job回调时机等待者抑制回调panic标记失败与批量终止() {
    ensure_home();
    // 无等待者时回调触发，tail 带输出末尾
    let mgr1 = Arc::new(JobManager::new(Bus::default(), tokio::runtime::Handle::current(), 4));
    let (cb_tx, mut cb_rx) = tokio::sync::mpsc::unbounded_channel::<(String, String)>();
    mgr1.set_on_finish(Arc::new(move |info, tail| {
        cb_tx.send((info.id.clone(), tail.to_string())).ok();
    }));
    let id_ok = mgr1
        .spawn("s", None, &CancellationToken::new(), "cb", JobKind::Command, |h| async move {
            h.append("尾巴输出");
            JobStatus::Completed { exit_code: Some(0) }
        })
        .unwrap();
    let (cb_id, tail) = tokio::time::timeout(Duration::from_secs(2), cb_rx.recv()).await.unwrap().unwrap();
    assert_eq!(cb_id, id_ok);
    assert_eq!(tail, "尾巴输出");

    // 有等待者时不发回调
    let cb_count = Arc::new(AtomicUsize::new(0));
    mgr1.set_on_finish({
        let cb_count = cb_count.clone();
        Arc::new(move |_: &djg_core::job::JobInfo, _: &str| {
            cb_count.fetch_add(1, Ordering::SeqCst);
        })
    });
    let id_waited = mgr1
        .spawn("s", None, &CancellationToken::new(), "w", JobKind::Command, |h| async move {
            h.cancel.cancelled().await;
            JobStatus::Killed
        })
        .unwrap();
    // 同步 poll 一次 wait，确保 WaitGuard 已登记 waiter 再触发完成，消除调度竞态
    let mut wait_fut = Box::pin(mgr1.wait(&id_waited, Duration::from_secs(2)));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(wait_fut.as_mut(), &mut cx).is_pending());
    mgr1.kill(&id_waited);
    let got = tokio::time::timeout(Duration::from_secs(2), wait_fut).await.unwrap().unwrap();
    assert_eq!(got.status, JobStatus::Killed);
    assert_eq!(cb_count.load(Ordering::SeqCst), 0, "有等待者时不重复发完成回调");

    // 执行体 panic 被 JobPanicGuard 标记为 Failed 而不是永远 Running
    let id_panic = mgr1
        .spawn("s", None, &CancellationToken::new(), "p", JobKind::Command, |_| async move {
            panic!("intentional job panic");
            #[allow(unreachable_code)]
            JobStatus::Killed
        })
        .unwrap();
    // 首次 panic 的 hook 在 Linux 上解析 DWARF 调试符号可能耗时数秒，超时需留足余量
    let panicked_info = mgr1.wait(&id_panic, Duration::from_secs(30)).await.unwrap();
    assert!(
        matches!(panicked_info.status, JobStatus::Failed(ref m) if m.contains("panicked")),
        "status: {:?}",
        panicked_info.status
    );
    assert!(panicked_info.finished_at.is_some());

    // kill_run / kill_subagents_for / forget_session 的范围
    let run_x = uuid::Uuid::new_v4();
    let run_y = uuid::Uuid::new_v4();
    let j_cmd_x = mgr1
        .spawn("sx", Some(run_x), &CancellationToken::new(), "cmdx", JobKind::Command, |h| async move {
            h.cancel.cancelled().await;
            JobStatus::Killed
        })
        .unwrap();
    let j_sub_x = mgr1
        .spawn("sx", Some(run_x), &CancellationToken::new(), "subx", JobKind::Subagent, |h| async move {
            h.cancel.cancelled().await;
            JobStatus::Killed
        })
        .unwrap();
    let j_cmd_y = mgr1
        .spawn("sy", Some(run_y), &CancellationToken::new(), "cmdy", JobKind::Command, |h| async move {
            h.cancel.cancelled().await;
            JobStatus::Killed
        })
        .unwrap();

    mgr1.kill_subagents_for("sx");
    let f_sub = mgr1.wait(&j_sub_x, Duration::from_secs(2)).await.unwrap();
    assert_eq!(f_sub.status, JobStatus::Killed);
    assert!(mgr1.info(&j_cmd_x).unwrap().status.is_running(), "kill_subagents_for 不动后台命令");

    mgr1.kill_run(run_x);
    assert_eq!(mgr1.wait(&j_cmd_x, Duration::from_secs(2)).await.unwrap().status, JobStatus::Killed);
    assert!(mgr1.info(&j_cmd_y).unwrap().status.is_running(), "kill_run 不动别的 run");

    mgr1.forget_session("sy");
    assert!(mgr1.info(&j_cmd_y).is_none());
    assert!(mgr1.list("sy").is_empty());
    mgr1.kill_all();
}
