//! 多模型比较纯数据类型：TargetState TPS 与本地检查、ComparisonState serde、ComparisonError 文案与 Scope/TargetStatus。
use std::path::PathBuf;
use std::sync::Once;

use djg_core::comparison::{
    Attachment, Check, ComparisonError, ComparisonState, Draft, Scope, TargetState, TargetStatus,
};
use djg_core::routing::Missing;
use djg_core::*;

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = PathBuf::from("/tmp/djg-test-core-agent");
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只执行一次。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

fn target(status: TargetStatus, text: &str) -> TargetState {
    TargetState {
        model: ModelRef::new("p", "m"),
        recipient: "r".into(),
        local: false,
        request_id: "req-1".into(),
        status,
        text: text.into(),
        truncated: false,
        failure: None,
        failure_kind: None,
        finish: Some(FinishReason::Stop),
        usage: None,
        started_at: None,
        first_ms: None,
        elapsed_ms: None,
    }
}

#[test]
fn target_state_tps阈值与output_tokens上限收敛() {
    ensure_home();
    let mut t = target(TargetStatus::Done, "hi");
    assert_eq!(t.tokens_per_second(), None);
    t.first_ms = Some(100);
    assert_eq!(t.tokens_per_second(), None);
    t.elapsed_ms = Some(600);
    assert_eq!(t.tokens_per_second(), None, "无 usage 时不给速度");
    t.usage = Some(Usage { output_tokens: 7, ..Default::default() });
    assert_eq!(t.tokens_per_second(), None, "少于 8 token 不给速度");
    t.usage = Some(Usage { output_tokens: 10, ..Default::default() });
    assert!((t.tokens_per_second().unwrap() - 20.0).abs() < 1e-4);
    t.elapsed_ms = Some(350); // gen_ms = 250 < 300
    assert_eq!(t.tokens_per_second(), None);
    t.elapsed_ms = Some(50); // elapsed < first 时用 saturating_sub 成 0，不溢出 panic
    assert_eq!(t.tokens_per_second(), None);
    t.elapsed_ms = Some(500);
    t.usage = Some(Usage { output_tokens: u64::MAX, ..Default::default() });
    let v = t.tokens_per_second().unwrap();
    assert!(v.is_finite() && v > 1e9, "output_tokens 收敛到 u32::MAX 且不溢出");

    for ts in
        [TargetStatus::Queued, TargetStatus::Running, TargetStatus::Done, TargetStatus::Failed, TargetStatus::Cancelled]
    {
        assert_eq!(ts.finished(), matches!(ts, TargetStatus::Done | TargetStatus::Failed | TargetStatus::Cancelled));
        assert!(!ts.label().is_empty());
        let s = serde_json::to_string(&ts).unwrap();
        assert_eq!(serde_json::from_str::<TargetStatus>(&s).unwrap(), ts);
    }
}

#[test]
fn target_state_checks完成度字数与代码块闭合() {
    ensure_home();
    // 未结束不做检查
    assert!(target(TargetStatus::Running, "abc").checks().is_empty());
    assert!(target(TargetStatus::Queued, "").checks().is_empty());

    // Done 空白文本 -> Empty；Failed/Cancelled 空白文本不给 Empty 项
    let empty_done = target(TargetStatus::Done, "  \n ").checks();
    assert_eq!(empty_done, vec![Check::Empty]);
    assert!(!empty_done[0].ok());
    assert!(!Check::Empty.ok());
    assert!(target(TargetStatus::Failed, "").checks().is_empty());
    assert!(target(TargetStatus::Cancelled, "   ").checks().is_empty());

    // 正常完整回答
    let ok_checks = target(TargetStatus::Done, "第一行\n第二行").checks();
    assert!(ok_checks.iter().all(Check::ok));
    assert!(matches!(ok_checks[0], Check::Complete));
    assert!(matches!(ok_checks[1], Check::Size { chars: 7, lines: 2 }), "chars 含换行符：{ok_checks:?}");

    // 代码块：成对闭合 ok，奇数个未闭合不 ok；缩进代码围栏也计入
    let closed = target(TargetStatus::Done, "```rust\nfn main() {}\n```\n  ```\nx\n  ```").checks();
    assert!(closed.iter().any(|c| matches!(c, Check::Code { blocks: 2, unclosed: false })), "{closed:?}");
    let unclosed = target(TargetStatus::Done, "```\ncode").checks();
    assert!(unclosed.iter().any(|c| matches!(c, Check::Code { blocks: 1, unclosed: true })));
    assert!(unclosed.iter().any(|c| !c.ok()));

    // 截断/Length/ContentFilter/ToolCalls/LoopAborted/Error 等原因文案非空
    for (finish, truncated) in [
        (Some(FinishReason::Length), false),
        (Some(FinishReason::ContentFilter), false),
        (Some(FinishReason::ToolCalls), false),
        (Some(FinishReason::LoopAborted), false),
        (Some(FinishReason::Stop), true),
        (None, false),
    ] {
        let mut t = target(TargetStatus::Done, "正文");
        t.finish = finish;
        t.truncated = truncated;
        let cs = t.checks();
        assert!(matches!(cs[0], Check::Incomplete { .. }));
        assert!(!cs[0].ok());
        assert!(!cs[0].text().is_empty());
    }
    let mut failed = target(TargetStatus::Failed, "半截");
    failed.finish = Some(FinishReason::Length);
    match &failed.checks()[0] {
        Check::Incomplete { reason, .. } => assert_eq!(*reason, None, "非 Done 状态不把 finish 当作完成原因展示"),
        other => panic!("expected Incomplete, got {other:?}"),
    }
}

#[test]
fn comparison_state与draft_scope及错误文案() {
    ensure_home();
    for s in Scope::ALL {
        assert!(!s.label().is_empty() && !s.description().is_empty());
        let json_s = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<Scope>(&json_s).unwrap(), s);
    }

    let state = ComparisonState {
        id: "cmp1".into(),
        session: "s1".into(),
        question_seq: 3,
        question: "问题".into(),
        scope: Scope::Recent,
        images: false,
        criteria: "标准".into(),
        digest: "abc".into(),
        messages: 2,
        tokens: 100,
        attachments: vec![Attachment { name: "a.png".into(), media_type: "image/png".into(), bytes: 12 }],
        omitted_images: 0,
        local_only: false,
        effort: ReasoningEffort::Medium,
        created_at: 1000,
        finished_at: None,
        notices: vec!["提示".into()],
        targets: vec![target(TargetStatus::Done, "ok"), target(TargetStatus::Running, "")],
    };
    assert!(!state.finished());
    let rt: ComparisonState = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
    assert_eq!(rt, state);

    // 空 targets 上 all() 为 true（vacuous truth）
    let mut empty_targets = state.clone();
    empty_targets.targets.clear();
    assert!(empty_targets.finished());

    // 最小 JSON 反序列化走 serde default（criteria、attachments、effort 等缺省）
    let minimal: ComparisonState = serde_json::from_value(serde_json::json!({
        "id":"c","session":"s","question_seq":1,"question":"q","scope":"question",
        "images":false,"digest":"d","messages":1,"tokens":1,"created_at":0,"targets":[]
    }))
    .unwrap();
    assert_eq!(minimal.effort, ReasoningEffort::High);
    assert!(minimal.criteria.is_empty() && minimal.targets.is_empty());

    let m = ModelRef::new("prov", "mod");
    let errs = vec![
        ComparisonError::Session("读不出".into()),
        ComparisonError::Child,
        ComparisonError::NoQuestion,
        ComparisonError::Compacted,
        ComparisonError::Targets,
        ComparisonError::Duplicate(m.clone()),
        ComparisonError::Criteria,
        ComparisonError::Blocked(vec![(m.clone(), vec![Missing::Key, Missing::Gone])]),
        ComparisonError::Unconfirmed(vec![m.clone()]),
        ComparisonError::Refused { model: m, reason: "没钱".into() },
        ComparisonError::Failed("失败".into()),
    ];
    for e in &errs {
        assert!(!e.to_string().is_empty());
        assert!(std::error::Error::source(e).is_none());
    }
    assert!(ComparisonError::Duplicate(mref_for_test()).to_string().contains("a/b"));

    let draft = Draft {
        session: "s".into(),
        question_seq: 1,
        scope: Scope::Full,
        images: true,
        criteria: String::new(),
        targets: vec![mref_for_test()],
    };
    assert!(draft.images && draft.targets.len() == 1);
}

fn mref_for_test() -> ModelRef {
    ModelRef::new("a", "b")
}
