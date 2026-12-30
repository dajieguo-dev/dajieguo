//! 跨版本协议消息样本（T03）：覆盖版本协商、工具身份、驱动转移、模型结束原因与旧工具调用。

use djg_protocol::{
    DriverEvent, FinishReason, HostAction, ProtocolVersion, ToolCall, ToolCapabilities, ToolEffect, ToolIdentity,
    ToolResult, Transition, VERSION,
};
use serde_json::json;

#[test]
fn version_negotiation_rejects_major_mismatch_and_newer_minor() {
    assert!(VERSION.supports(ProtocolVersion { major: 1, minor: 0 }));
    assert!(!VERSION.supports(ProtocolVersion { major: 2, minor: 0 }));
    assert!(!VERSION.supports(ProtocolVersion { major: 0, minor: 9 }));
    assert!(!VERSION.supports(ProtocolVersion { major: 1, minor: 1 }));
    let v12 = ProtocolVersion { major: 1, minor: 2 };
    assert!(v12.supports(ProtocolVersion { major: 1, minor: 0 }));
    assert!(v12.supports(ProtocolVersion { major: 1, minor: 2 }));
    assert!(!v12.supports(ProtocolVersion { major: 1, minor: 3 }));
}

#[test]
fn legacy_tool_call_and_invalid_args_roundtrip() {
    let valid = json!({
        "id": "call_1",
        "name": "read_file",
        "arguments": {"path": "README.md"}
    });
    let call: ToolCall = serde_json::from_value(valid.clone()).unwrap();
    assert!(!call.args_invalid());
    assert_eq!(serde_json::to_value(call).unwrap(), valid);

    let invalid = json!({
        "id": "call_2",
        "name": "edit_file",
        "arguments": "{truncated"
    });
    let call: ToolCall = serde_json::from_value(invalid.clone()).unwrap();
    assert!(call.args_invalid());
    assert_eq!(serde_json::to_value(call).unwrap(), invalid);
}

#[test]
fn finish_reason_machine_values_are_stable() {
    let cases = [
        (FinishReason::Stop, "stop"),
        (FinishReason::ToolCalls, "tool_calls"),
        (FinishReason::Length, "length"),
        (FinishReason::ContentFilter, "content_filter"),
        (FinishReason::Interrupted, "interrupted"),
        (FinishReason::Error, "error"),
        (FinishReason::LoopAborted, "loop_aborted"),
    ];
    for (reason, wire) in cases {
        assert_eq!(serde_json::to_value(reason).unwrap(), json!(wire));
        assert_eq!(serde_json::from_value::<FinishReason>(json!(wire)).unwrap(), reason);
    }
}

#[test]
fn driver_transition_and_tool_identity_roundtrip_and_reject_unknown_action() {
    let identity = ToolIdentity {
        plugin_id: "builtin".into(),
        source_id: "core".into(),
        name: "read".into(),
        revision: "1".into(),
    };
    assert_eq!(serde_json::from_value::<ToolIdentity>(serde_json::to_value(&identity).unwrap()).unwrap(), identity);

    let caps =
        ToolCapabilities { effects: vec![ToolEffect::Read], parallel: true, plan_only: false, lists_tree: false };
    assert!(caps.is_query());
    assert_eq!(serde_json::from_value::<ToolCapabilities>(serde_json::to_value(&caps).unwrap()).unwrap(), caps);

    let transition_json = json!({
        "state": {"step": 1},
        "action": {"type": "request_model", "model": null, "instruction": "verify"}
    });
    let tr: Transition = serde_json::from_value(transition_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(tr).unwrap(), transition_json);

    assert!(serde_json::from_value::<HostAction>(json!({"type": "unknown_future_action"})).is_err());

    let ev = DriverEvent::Tools {
        results: vec![ToolResult { call_id: "c1".into(), name: "read".into(), content: "ok".into(), is_error: false }],
    };
    assert_eq!(serde_json::from_value::<DriverEvent>(serde_json::to_value(&ev).unwrap()).unwrap(), ev);
}

#[test]
fn historical_json_fixtures_roundtrip_and_tolerate_additive_fields() {
    use djg_protocol::{CLIENT_VERSION, ClientNotification, ClientRequest, DriverRequest, SessionSummary};

    let req: DriverRequest =
        serde_json::from_str(include_str!("fixtures/v1_driver_request.json")).expect("v1_driver_request");
    assert_eq!(req.session_id, "s-history-1");
    assert_eq!(req.step, 1);
    assert!(matches!(req.event, DriverEvent::Tools { results } if results.len() == 1 && !results[0].is_error));

    let tr: Transition = serde_json::from_str(include_str!("fixtures/v1_transition.json")).expect("v1_transition");
    assert_eq!(tr.state, json!({"step": 2}));
    assert!(
        matches!(tr.action, HostAction::RequestModel { instruction: Some(ref s), .. } if s == "verify boundary cases")
    );

    let rpc: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/v1_client_rpc.json")).expect("v1_client_rpc");
    let init: ClientRequest = serde_json::from_value(rpc["initialize"].clone()).expect("initialize");
    assert!(matches!(init, ClientRequest::Initialize { protocol_version, .. } if protocol_version == CLIENT_VERSION));

    let summary: SessionSummary = serde_json::from_value(rpc["session_summary"].clone()).expect("session_summary");
    assert_eq!(summary.last_seq.0, (1_u64 << 53) + 1);

    let finished: ClientNotification = serde_json::from_value(rpc["run_finished"].clone()).expect("run_finished");
    assert!(matches!(finished, ClientNotification::RunFinished { finish_reason: Some(FinishReason::Stop), .. }));

    // 未知 RPC 方法和未知动作必须明确失败。
    assert!(serde_json::from_value::<ClientRequest>(json!({"method": "unknown/future_method"})).is_err());
    assert!(serde_json::from_value::<HostAction>(json!({"type": "unknown_future_action"})).is_err());

    // 客户端协议版本协商同样拒绝主版本不匹配和更高的次版本。
    assert!(CLIENT_VERSION.supports(ProtocolVersion { major: 1, minor: 0 }));
    assert!(!CLIENT_VERSION.supports(ProtocolVersion { major: 2, minor: 0 }));
    assert!(!CLIENT_VERSION.supports(ProtocolVersion { major: 0, minor: 9 }));
    assert!(!CLIENT_VERSION.supports(ProtocolVersion { major: 1, minor: 1 }));
}
