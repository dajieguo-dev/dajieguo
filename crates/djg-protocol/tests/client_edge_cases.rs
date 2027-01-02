use djg_protocol::{
    CLIENT_VERSION, ClientApprovalDecision, ClientError, ClientErrorCode, ClientNotification, ClientRequest,
    ClientResponse, ClientRunTarget, FinishReason, ProtocolVersion, SessionSummary, WireRevision,
};
use serde_json::{Value, json};

fn target() -> ClientRunTarget {
    ClientRunTarget {
        root_session_id: "root-1".into(),
        run_id: "run-1".into(),
        expected_revision: WireRevision((1_u64 << 53) + 99),
    }
}

#[test]
fn wire_revision_accepts_decimal_strings_and_rejects_non_strings() {
    for value in [0, 1, (1_u64 << 53) - 1, 1_u64 << 53, u64::MAX - 1, u64::MAX] {
        let rev = WireRevision(value);
        let wire = serde_json::to_value(rev).unwrap();
        assert_eq!(wire, json!(value.to_string()));
        assert_eq!(serde_json::from_value::<WireRevision>(wire).unwrap(), rev);
    }
    for bad in [
        Value::Null,
        json!(0),
        json!(u64::MAX),
        json!(true),
        json!([]),
        json!({}),
        json!(""),
        json!("-1"),
        json!(" 1"),
        json!("1.0"),
        json!("0x10"),
        json!("18446744073709551616"),
        json!("99999999999999999999999999999"),
    ] {
        assert!(serde_json::from_value::<WireRevision>(bad.clone()).is_err(), "accepted {bad}");
    }
    let non_canonical: WireRevision = serde_json::from_value(json!("007")).unwrap();
    assert_eq!(non_canonical, WireRevision(7));
    assert_eq!(serde_json::to_value(non_canonical).unwrap(), json!("7"));
}

#[test]
fn client_request_canonical_methods_and_aliases() {
    let cases = vec![
        (ClientRequest::Ping, json!({"method": "ping"}), None),
        (ClientRequest::Shutdown, json!({"method": "shutdown"}), None),
        (
            ClientRequest::Initialize { protocol_version: CLIENT_VERSION, client_name: None },
            json!({"method": "initialize", "params": {"protocol_version": {"major": 1, "minor": 0}}}),
            None,
        ),
        (
            ClientRequest::Initialize {
                protocol_version: ProtocolVersion { major: 2, minor: 1 },
                client_name: Some("sdk".into()),
            },
            json!({"method": "initialize", "params": {
                "protocol_version": {"major": 2, "minor": 1}, "client_name": "sdk"
            }}),
            None,
        ),
        (
            ClientRequest::SessionCreate { workspace: "/tmp/工作区".into() },
            json!({"method": "session/create", "params": {"workspace": "/tmp/工作区"}}),
            Some("session_create"),
        ),
        (ClientRequest::SessionList, json!({"method": "session/list"}), Some("session_list")),
        (
            ClientRequest::SessionResume { session_id: "s1".into() },
            json!({"method": "session/resume", "params": {"session_id": "s1"}}),
            Some("session_resume"),
        ),
        (
            ClientRequest::RunStart { session_id: "s1".into(), text: "hi".into(), idempotency_key: None },
            json!({"method": "run/start", "params": {"session_id": "s1", "text": "hi"}}),
            Some("run_start"),
        ),
        (
            ClientRequest::RunStart { session_id: "s1".into(), text: "hi".into(), idempotency_key: Some("k-1".into()) },
            json!({"method": "run/start", "params": {"session_id": "s1", "text": "hi", "idempotency_key": "k-1"}}),
            None,
        ),
        (
            ClientRequest::RunStatus { run_id: "r1".into(), session_id: Some("s1".into()) },
            json!({"method": "run/status", "params": {"run_id": "r1", "session_id": "s1"}}),
            Some("run_status"),
        ),
        (
            ClientRequest::RunResult { run_id: "r1".into(), session_id: None },
            json!({"method": "run/result", "params": {"run_id": "r1"}}),
            Some("run_result"),
        ),
        (
            ClientRequest::RunCancel { target: target() },
            json!({"method": "run/cancel", "params": {"target": {
                "root_session_id": "root-1", "run_id": "run-1", "expected_revision": ((1_u64 << 53) + 99).to_string()
            }}}),
            Some("run_cancel"),
        ),
        (
            ClientRequest::RunPause { target: target() },
            json!({"method": "run/pause", "params": {"target": {
                "root_session_id": "root-1", "run_id": "run-1", "expected_revision": ((1_u64 << 53) + 99).to_string()
            }}}),
            Some("run_pause"),
        ),
        (
            ClientRequest::RunResume { target: target() },
            json!({"method": "run/resume", "params": {"target": {
                "root_session_id": "root-1", "run_id": "run-1", "expected_revision": ((1_u64 << 53) + 99).to_string()
            }}}),
            Some("run_resume"),
        ),
        (
            ClientRequest::ApprovalResolve {
                interaction_id: "i".into(),
                call_id: "c".into(),
                root_session_id: "r".into(),
                policy_revision: WireRevision(42),
                decision: ClientApprovalDecision::AllowOnce,
            },
            json!({"method": "approval/resolve", "params": {
                "interaction_id": "i", "call_id": "c", "root_session_id": "r", "policy_revision": "42", "decision": "allow_once"
            }}),
            Some("approval_resolve"),
        ),
        (
            ClientRequest::QuestionResolve {
                interaction_id: "q".into(),
                call_id: "c".into(),
                root_session_id: "r".into(),
                answers: Some(vec![vec!["A".into(), "B".into()], vec![]]),
            },
            json!({"method": "question/resolve", "params": {
                "interaction_id": "q", "call_id": "c", "root_session_id": "r", "answers": [["A", "B"], []]
            }}),
            Some("question_resolve"),
        ),
        (
            ClientRequest::EventSubscribe {
                session_id: "s".into(),
                after_seq: Some(WireRevision(u64::MAX)),
                replay_until_seq: None,
                replay_limit: None,
                run_id: None,
                subscription_id: None,
            },
            json!({"method": "event/subscribe", "params": {
                "session_id": "s", "after_seq": u64::MAX.to_string()
            }}),
            Some("event_subscribe"),
        ),
        (
            ClientRequest::EventSubscribe {
                session_id: "s".into(),
                after_seq: None,
                replay_until_seq: None,
                replay_limit: None,
                run_id: Some("r1".into()),
                subscription_id: Some("sub-9".into()),
            },
            json!({"method": "event/subscribe", "params": {
                "session_id": "s", "run_id": "r1", "subscription_id": "sub-9"
            }}),
            None,
        ),
        (
            ClientRequest::EventUnsubscribe { subscription_id: Some("sub-9".into()), session_id: None },
            json!({"method": "event/unsubscribe", "params": {"subscription_id": "sub-9"}}),
            Some("event_unsubscribe"),
        ),
    ];

    for (request, canonical, alias) in cases {
        assert_eq!(serde_json::to_value(&request).unwrap(), canonical);
        assert_eq!(serde_json::from_value::<ClientRequest>(canonical.clone()).unwrap(), request);
        if let Some(alias) = alias {
            let mut aliased = canonical.clone();
            aliased["method"] = json!(alias);
            assert_eq!(serde_json::from_value::<ClientRequest>(aliased).unwrap(), request);
        }
    }
}

#[test]
fn approval_and_optional_question_fields_follow_serde_rules() {
    let deny = ClientApprovalDecision::Deny { feedback: None };
    assert_eq!(serde_json::to_value(&deny).unwrap(), json!({"deny": {}}));
    assert_eq!(serde_json::from_value::<ClientApprovalDecision>(json!({"deny": {}})).unwrap(), deny);
    let feedback = ClientApprovalDecision::Deny { feedback: Some("先解释".into()) };
    assert_eq!(serde_json::to_value(&feedback).unwrap(), json!({"deny": {"feedback": "先解释"}}));
    assert_eq!(
        serde_json::from_value::<ClientApprovalDecision>(serde_json::to_value(&feedback).unwrap()).unwrap(),
        feedback
    );
    assert!(serde_json::from_value::<ClientApprovalDecision>(json!("deny")).is_err());
    assert!(serde_json::from_value::<ClientApprovalDecision>(json!("allow")).is_err());

    let without_answers: ClientRequest = serde_json::from_value(json!({
        "method": "question/resolve",
        "params": {"interaction_id": "i", "call_id": "c", "root_session_id": "r"}
    }))
    .unwrap();
    assert_eq!(
        without_answers,
        ClientRequest::QuestionResolve {
            interaction_id: "i".into(),
            call_id: "c".into(),
            root_session_id: "r".into(),
            answers: None,
        }
    );
    assert_eq!(
        serde_json::to_value(&without_answers).unwrap(),
        json!({
            "method": "question/resolve",
            "params": {"interaction_id": "i", "call_id": "c", "root_session_id": "r"}
        })
    );

    let null_answers: ClientRequest = serde_json::from_value(json!({
        "method": "question_resolve",
        "params": {"interaction_id": "i", "call_id": "c", "root_session_id": "r", "answers": null}
    }))
    .unwrap();
    assert_eq!(null_answers, without_answers);
}

#[test]
fn client_requests_reject_missing_required_fields_and_bad_revisions() {
    let bad_requests = [
        json!({"method": "future/method"}),
        json!({"method": "session/create", "params": {}}),
        json!({"method": "session/create"}),
        json!({"method": "run/start", "params": {"session_id": "s"}}),
        json!({"method": "run/cancel", "params": {"target": {
            "root_session_id": "r", "run_id": "run", "expected_revision": 1
        }}}),
        json!({"method": "approval/resolve", "params": {
            "interaction_id": "i", "call_id": "c", "root_session_id": "r", "policy_revision": "-1", "decision": "allow_once"
        }}),
    ];
    for bad in bad_requests {
        assert!(serde_json::from_value::<ClientRequest>(bad.clone()).is_err(), "accepted {bad}");
    }
    let additive: ClientRequest = serde_json::from_value(json!({"method": "ping", "extra": true})).unwrap();
    assert_eq!(additive, ClientRequest::Ping);
}

#[test]
fn client_error_codes_and_responses_wire_shapes() {
    let codes = [
        (ClientErrorCode::InvalidRequest, "invalid_request"),
        (ClientErrorCode::UnsupportedVersion, "unsupported_version"),
        (ClientErrorCode::NotFound, "not_found"),
        (ClientErrorCode::StaleRevision, "stale_revision"),
        (ClientErrorCode::ReadOnly, "read_only"),
        (ClientErrorCode::Unauthorized, "unauthorized"),
        (ClientErrorCode::NotSupported, "not_supported"),
        (ClientErrorCode::Internal, "internal"),
        (ClientErrorCode::RunNotFound, "run_not_found"),
        (ClientErrorCode::ResultExpired, "result_expired"),
        (ClientErrorCode::TaskFailed, "task_failed"),
    ];
    for (code, wire) in codes {
        assert_eq!(serde_json::to_value(code).unwrap(), json!(wire));
        assert_eq!(serde_json::from_value::<ClientErrorCode>(json!(wire)).unwrap(), code);
    }
    assert!(serde_json::from_value::<ClientErrorCode>(json!("forbidden")).is_err());

    let cases = vec![
        (ClientResponse::Pong { pong: false }, json!({"type": "pong", "pong": false})),
        (
            ClientResponse::Initialized {
                protocol_version: CLIENT_VERSION,
                capabilities: vec!["events".into(), "pause".into()],
            },
            json!({"type": "initialized", "protocol_version": {"major": 1, "minor": 0}, "capabilities": ["events", "pause"]}),
        ),
        (
            ClientResponse::Session { session_id: "s".into(), title: None, last_seq: None },
            json!({"type": "session", "session_id": "s"}),
        ),
        (
            ClientResponse::Session {
                session_id: "s".into(),
                title: Some("标题".into()),
                last_seq: Some(WireRevision(9)),
            },
            json!({"type": "session", "session_id": "s", "title": "标题", "last_seq": "9"}),
        ),
        (
            ClientResponse::Sessions {
                sessions: vec![SessionSummary { session_id: "s".into(), title: "t".into(), last_seq: WireRevision(0) }],
                next_cursor: None,
            },
            json!({"type": "sessions", "sessions": [{"session_id": "s", "title": "t", "last_seq": "0"}]}),
        ),
        (
            ClientResponse::RunAccepted { session_id: "s".into(), run_id: None, target: None },
            json!({"type": "run_accepted", "session_id": "s"}),
        ),
        (
            ClientResponse::RunAccepted { session_id: "s".into(), run_id: Some("r".into()), target: Some(target()) },
            json!({"type": "run_accepted", "session_id": "s", "run_id": "r", "target": {
                "root_session_id": "root-1", "run_id": "run-1", "expected_revision": ((1_u64 << 53) + 99).to_string()
            }}),
        ),
        (ClientResponse::Control { result: "paused".into() }, json!({"type": "control", "result": "paused"})),
        (
            ClientResponse::Subscribed {
                session_id: "s".into(),
                watermark_seq: WireRevision(123),
                subscription_id: None,
                replay: None,
            },
            json!({"type": "subscribed", "session_id": "s", "watermark_seq": "123"}),
        ),
        (ClientResponse::Ok, json!({"type": "ok"})),
        (
            ClientResponse::Error { error: ClientError { code: ClientErrorCode::NotFound, message: "missing".into() } },
            json!({"type": "error", "error": {"code": "not_found", "message": "missing"}}),
        ),
    ];
    for (resp, expected) in cases {
        assert_eq!(serde_json::to_value(&resp).unwrap(), expected);
        assert_eq!(serde_json::from_value::<ClientResponse>(expected).unwrap(), resp);
    }
    assert!(serde_json::from_value::<ClientResponse>(json!({"type": "unknown"})).is_err());
    assert!(serde_json::from_value::<ClientResponse>(json!({"type": "pong", "pong": "yes"})).is_err());
}

#[test]
fn client_notifications_roundtrip_and_payload_null_semantics() {
    let big = WireRevision((1_u64 << 60) + 1);
    let cases = vec![
        ClientNotification::CommittedEvent {
            session_id: "s".into(),
            seq: big,
            run_id: None,
            kind: "message".into(),
            payload: Some(json!({"nested": [1, null]})),
        },
        ClientNotification::CommittedEvent {
            session_id: "s".into(),
            seq: WireRevision(0),
            run_id: Some("r".into()),
            kind: "tool".into(),
            payload: None,
        },
        ClientNotification::LiveTextDelta { session_id: "s".into(), delta: "片段\n".into(), run_id: None },
        ClientNotification::LiveTextDelta { session_id: "s".into(), delta: "片段".into(), run_id: Some("r".into()) },
        ClientNotification::LiveReset { session_id: "s".into() },
        ClientNotification::ApprovalRequested {
            interaction_id: "i".into(),
            session_id: "child".into(),
            root_session_id: "root".into(),
            call_id: "c".into(),
            tool: "bash".into(),
            policy_revision: big,
        },
        ClientNotification::QuestionRequested {
            interaction_id: "q".into(),
            session_id: "s".into(),
            root_session_id: "s".into(),
            call_id: "c".into(),
        },
        ClientNotification::RunFinished {
            session_id: "s".into(),
            run_id: Some("r".into()),
            status: "failed".into(),
            finish_reason: Some(FinishReason::LoopAborted),
            text: Some("部分输出".into()),
            request_count: Some(2),
            model_reply_count: Some(2),
            model_request_count: Some(3),
            retry_count: Some(1),
            failed_request_count: Some(1),
            input_tokens: Some(100),
            output_tokens: Some(20),
            total_tokens: Some(120),
            cost: Some(0.0012),
            currency: Some("USD".into()),
            restrictions: vec!["loop".into()],
            failure: Some("loop".into()),
        },
        ClientNotification::RunFinished {
            session_id: "s".into(),
            run_id: None,
            status: "interrupted".into(),
            finish_reason: None,
            text: None,
            request_count: None,
            model_reply_count: None,
            model_request_count: None,
            retry_count: None,
            failed_request_count: None,
            input_tokens: None,
            output_tokens: None,
            total_tokens: None,
            cost: None,
            currency: None,
            restrictions: Vec::new(),
            failure: None,
        },
    ];
    for notification in &cases {
        let wire = serde_json::to_value(notification).unwrap();
        assert_eq!(serde_json::from_value::<ClientNotification>(wire).unwrap(), *notification);
    }

    let omitted = serde_json::to_value(&cases[1]).unwrap();
    assert_eq!(omitted.get("payload"), None);
    assert_eq!(omitted.get("run_id"), Some(&json!("r")));
    assert_eq!(serde_json::to_value(&cases[0]).unwrap()["seq"], json!(big.0.to_string()));

    let null_payload: ClientNotification = serde_json::from_value(json!({
        "event": "committed_event", "session_id": "s", "seq": "1", "kind": "x", "payload": null
    }))
    .unwrap();
    assert!(matches!(null_payload, ClientNotification::CommittedEvent { payload: None, .. }));

    for bad in [
        json!({"event": "future_event"}),
        json!({"event": "live_text_delta", "session_id": "s"}),
        json!({"event": "approval_requested", "interaction_id": "i", "session_id": "s", "root_session_id": "s",
            "call_id": "c", "tool": "read", "policy_revision": 12}),
        json!({"event": "run_finished", "session_id": "s", "status": "done", "finish_reason": "future"}),
    ] {
        assert!(
            serde_json::from_value::<ClientNotification>(bad.clone()).is_err(),
            "unexpected valid notification: {bad}"
        );
    }
    assert_eq!(
        serde_json::from_value::<ClientNotification>(json!({"event": "live_reset", "session_id": "s", "future": 1}))
            .unwrap(),
        ClientNotification::LiveReset { session_id: "s".into() }
    );
}
