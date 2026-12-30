use std::collections::HashSet;
use std::future::Future;
use std::task::{Context, Poll, Waker};

use djg_protocol::{
    AgentDriver, ContextMessage, DriverError, DriverEvent, DriverRequest, FinishReason, HostAction, ModelRef,
    ProtocolVersion, ToolCall, ToolCapabilities, ToolDescriptor, ToolEffect, ToolIdentity, ToolRequest, ToolResult,
    ToolSchema, Transition, VERSION,
};
use serde_json::{Value, json};

fn identity() -> ToolIdentity {
    ToolIdentity {
        plugin_id: "builtin".into(),
        source_id: "local".into(),
        name: "read".into(),
        revision: "rev-1".into(),
    }
}

fn descriptor() -> ToolDescriptor {
    ToolDescriptor {
        identity: identity(),
        capabilities: ToolCapabilities {
            effects: vec![ToolEffect::Read],
            parallel: true,
            plan_only: false,
            lists_tree: false,
        },
        schema: ToolSchema {
            name: "read".into(),
            description: "读取文件".into(),
            parameters: json!({"type": "object"}),
        },
    }
}

fn block_on<F: Future>(fut: F) -> F::Output {
    let mut cx = Context::from_waker(Waker::noop());
    let mut fut = std::pin::pin!(fut);
    loop {
        match fut.as_mut().poll(&mut cx) {
            Poll::Ready(out) => return out,
            Poll::Pending => std::thread::yield_now(),
        }
    }
}

#[test]
fn protocol_version_boundaries_and_serde() {
    assert_eq!(serde_json::to_value(VERSION).unwrap(), json!({"major": 1, "minor": 0}));
    let max = ProtocolVersion { major: u16::MAX, minor: u16::MAX };
    assert!(max.supports(ProtocolVersion { major: u16::MAX, minor: 0 }));
    assert!(!max.supports(ProtocolVersion { major: 0, minor: u16::MAX }));
    assert!(!max.supports(ProtocolVersion { major: 1, minor: u16::MAX }));

    let from_extra: ProtocolVersion = serde_json::from_value(json!({"major": 1, "minor": 2, "extra": true})).unwrap();
    assert_eq!(from_extra, ProtocolVersion { major: 1, minor: 2 });
    for bad in [
        json!({"major": -1, "minor": 0}),
        json!({"major": 0, "minor": 65536}),
        json!({"major": "1", "minor": 0}),
        json!({"major": 1}),
        json!(null),
    ] {
        assert!(serde_json::from_value::<ProtocolVersion>(bad).is_err());
    }
}

#[test]
fn model_ref_label_and_roundtrip_with_unusual_strings() {
    for (provider, model, label) in [
        ("openai", "gpt-5", "openai/gpt-5"),
        ("", "m", "/m"),
        ("p", "", "p/"),
        ("a/b", "c/d", "a/b/c/d"),
        ("本地", "模型甲", "本地/模型甲"),
    ] {
        let r = ModelRef::new(provider, model);
        assert_eq!(r.label(), label);
        assert_eq!(r, ModelRef::new(provider.to_string(), model.to_string()));
        let wire = serde_json::to_value(&r).unwrap();
        assert_eq!(serde_json::from_value::<ModelRef>(wire).unwrap(), r);
    }
    let mut set = HashSet::new();
    set.insert(ModelRef::new("p", "m"));
    assert!(set.contains(&ModelRef::new("p", "m")));
}

#[test]
fn tool_call_args_invalid_only_for_strings_and_preserves_values() {
    let args_cases = [
        (json!({"path": "a"}), false),
        (json!(null), false),
        (json!(0), false),
        (json!(false), false),
        (json!([]), false),
        (json!("{broken"), true),
        (json!(""), true),
        (json!("{\"already\":\"json\"}"), true),
    ];
    for (arguments, invalid) in args_cases {
        let call = ToolCall { id: "c1".into(), name: "read".into(), arguments };
        assert_eq!(call.args_invalid(), invalid, "arguments = {}", call.arguments);
        let wire = serde_json::to_value(&call).unwrap();
        assert_eq!(serde_json::from_value::<ToolCall>(wire).unwrap(), call);
    }
    assert!(serde_json::from_value::<ToolCall>(json!({"id": "c", "name": "read"})).is_err());
}

#[test]
fn tool_effect_names_and_query_capability_exhaustive_subsets() {
    let effects = [
        (ToolEffect::Read, "read"),
        (ToolEffect::Write, "write"),
        (ToolEffect::Execute, "execute"),
        (ToolEffect::Network, "network"),
        (ToolEffect::Computer, "computer"),
        (ToolEffect::Browser, "browser"),
        (ToolEffect::External, "external"),
        (ToolEffect::Interactive, "interactive"),
        (ToolEffect::Delegate, "delegate"),
        (ToolEffect::Office, "office"),
    ];
    for (effect, wire) in effects {
        assert_eq!(serde_json::to_value(effect).unwrap(), json!(wire));
        assert_eq!(serde_json::from_value::<ToolEffect>(json!(wire)).unwrap(), effect);
    }
    assert!(serde_json::from_value::<ToolEffect>(json!("admin")).is_err());

    for mask in 0_u32..(1 << effects.len()) {
        let selected: Vec<ToolEffect> =
            effects.iter().enumerate().filter(|(i, _)| mask & (1 << i) != 0).map(|(_, (e, _))| *e).collect();
        let expected = !selected.is_empty()
            && selected.iter().all(|e| matches!(e, ToolEffect::Read | ToolEffect::Network | ToolEffect::Office))
            && (selected.contains(&ToolEffect::Read) || selected.contains(&ToolEffect::Network));
        for parallel in [false, true] {
            let caps = ToolCapabilities { effects: selected.clone(), parallel, plan_only: parallel, lists_tree: false };
            assert_eq!(caps.is_query(), expected, "effects = {selected:?}");
            for effect in effects.iter().map(|(e, _)| e) {
                assert_eq!(caps.has(*effect), selected.contains(effect));
            }
            let encoded = serde_json::to_value(&caps).unwrap();
            assert_eq!(serde_json::from_value::<ToolCapabilities>(encoded).unwrap(), caps);
        }
    }
}

#[test]
fn tool_descriptor_and_identity_roundtrip_and_additive_fields() {
    let desc = descriptor();
    let mut wire = serde_json::to_value(&desc).unwrap();
    wire["identity"]["future"] = json!(123);
    wire["capabilities"]["future"] = json!({"x": 1});
    wire["schema"]["future"] = json!(null);
    let back: ToolDescriptor = serde_json::from_value(wire).unwrap();
    assert_eq!(back, desc);
    assert!(
        serde_json::from_value::<ToolIdentity>(json!({
            "plugin_id": "p", "source_id": "s", "name": "n"
        }))
        .is_err()
    );
}

#[test]
fn all_driver_events_roundtrip_and_reject_unknown_tags() {
    let model = ModelRef::new("mock", "m");
    let events = vec![
        DriverEvent::Started { input: "开始".into(), model: Some(model.clone()), tools: vec![descriptor()] },
        DriverEvent::Started { input: String::new(), model: None, tools: vec![] },
        DriverEvent::Model {
            text: "调用".into(),
            finish: FinishReason::ToolCalls,
            calls: vec![ToolCall { id: "c".into(), name: "read".into(), arguments: json!({"x": 1}) }],
        },
        DriverEvent::Tools {
            results: vec![ToolResult {
                call_id: "c".into(),
                name: "read".into(),
                content: "坏".into(),
                is_error: true,
            }],
        },
        DriverEvent::Context {
            system: "sys".into(),
            messages: vec![ContextMessage { role: "user".into(), text: "hi".into() }],
            tools: vec![descriptor()],
        },
        DriverEvent::Compacted { error: None },
        DriverEvent::Compacted { error: Some("overflow".into()) },
        DriverEvent::Checkpoint { sequence: u64::MAX },
        DriverEvent::Waited,
        DriverEvent::Continue { instruction: "继续".into() },
    ];
    for event in events {
        let wire = serde_json::to_value(&event).unwrap();
        assert_eq!(serde_json::from_value::<DriverEvent>(wire).unwrap(), event);
    }
    for bad in [
        json!({"type": "future_event"}),
        json!({"type": "checkpoint"}),
        json!({"type": "model", "text": "x", "finish": "future_reason", "calls": []}),
        json!({"type": "started", "input": "x", "model": null, "tools": [{}]}),
    ] {
        assert!(serde_json::from_value::<DriverEvent>(bad.clone()).is_err(), "unexpected valid event: {bad}");
    }
}

#[test]
fn driver_request_defaults_injected_and_checks_integer_bounds() {
    let wire = json!({
        "protocol": {"major": 1, "minor": 0},
        "session_id": "s",
        "run_id": "r",
        "step": 0,
        "max_steps": u32::MAX,
        "state": [1, "two"],
        "event": {"type": "waited"},
        "extra": {"ignored": true}
    });
    let req: DriverRequest = serde_json::from_value(wire.clone()).unwrap();
    assert!(req.injected.is_empty());
    assert_eq!(req.max_steps, u32::MAX);
    assert_eq!(serde_json::to_value(&req).unwrap()["injected"], json!([]));

    let mut with_injected = wire.clone();
    with_injected["injected"] = json!(["记住这一点"]);
    let req: DriverRequest = serde_json::from_value(with_injected).unwrap();
    assert_eq!(req.injected, vec!["记住这一点"]);

    for (field, bad_value) in [
        ("step", json!(-1)),
        ("step", json!(u64::from(u32::MAX) + 1)),
        ("max_steps", json!("10")),
        ("session_id", json!(null)),
        ("protocol", json!({"major": 1})),
    ] {
        let mut bad = wire.clone();
        bad[field] = bad_value;
        assert!(serde_json::from_value::<DriverRequest>(bad).is_err(), "field {field} should be rejected");
    }
}

#[test]
fn all_host_actions_have_stable_wire_shapes() {
    let model = ModelRef::new("p", "m");
    let calls = vec![ToolRequest { identity: identity(), arguments: json!({"a": 1}) }];
    let cases = vec![
        (
            HostAction::RequestModel { model: Some(model), instruction: Some("verify".into()) },
            json!({"type": "request_model", "model": {"provider": "p", "model": "m"}, "instruction": "verify"}),
        ),
        (
            HostAction::RequestModel { model: None, instruction: None },
            json!({"type": "request_model", "model": null, "instruction": null}),
        ),
        (HostAction::ExecutePending, json!({"type": "execute_pending"})),
        (HostAction::RejectPending { reason: "危险".into() }, json!({"type": "reject_pending", "reason": "危险"})),
        (
            HostAction::CallTools { calls },
            json!({
                "type": "call_tools",
                "calls": [{"identity": {
                    "plugin_id": "builtin", "source_id": "local", "name": "read", "revision": "rev-1"
                }, "arguments": {"a": 1}}]
            }),
        ),
        (HostAction::BuildContext, json!({"type": "build_context"})),
        (
            HostAction::Compact { focus: "diff".into(), local: true },
            json!({"type": "compact", "focus": "diff", "local": true}),
        ),
        (HostAction::Checkpoint, json!({"type": "checkpoint"})),
        (HostAction::Wait { millis: u64::MAX }, json!({"type": "wait", "millis": u64::MAX})),
        (HostAction::Finish { text: None }, json!({"type": "finish", "text": null})),
        (HostAction::Finish { text: Some("done".into()) }, json!({"type": "finish", "text": "done"})),
        (HostAction::Fail { message: "boom".into() }, json!({"type": "fail", "message": "boom"})),
    ];
    for (action, expected) in cases {
        assert_eq!(serde_json::to_value(&action).unwrap(), expected);
        assert_eq!(serde_json::from_value::<HostAction>(expected).unwrap(), action);
    }

    assert_eq!(
        serde_json::from_value::<HostAction>(json!({"type": "execute_pending", "future": true})).unwrap(),
        HostAction::ExecutePending
    );
    for bad in [
        json!({"type": "wait", "millis": -1}),
        json!({"type": "wait", "millis": "10"}),
        json!({"type": "compact", "focus": "x"}),
        json!({"type": "EXECUTE_PENDING"}),
        json!({}),
    ] {
        assert!(serde_json::from_value::<HostAction>(bad.clone()).is_err(), "unexpected valid action: {bad}");
    }
}

#[test]
fn transition_and_driver_error_wire_values() {
    for (err, wire) in [
        (DriverError::InvalidState, "invalid_state"),
        (DriverError::Unavailable, "unavailable"),
        (DriverError::Internal, "internal"),
    ] {
        assert_eq!(serde_json::to_value(err).unwrap(), json!(wire));
        assert_eq!(serde_json::from_value::<DriverError>(json!(wire)).unwrap(), err);
    }
    assert!(serde_json::from_value::<DriverError>(json!("timeout")).is_err());

    let tr = Transition { state: json!({"nested": [true, null]}), action: HostAction::BuildContext };
    let wire = serde_json::to_value(&tr).unwrap();
    assert_eq!(serde_json::from_value::<Transition>(wire).unwrap(), tr);
    assert!(serde_json::from_value::<Transition>(json!({"state": {}, "action": {"type": "nope"}})).is_err());
}

struct TestDriver {
    version: Option<ProtocolVersion>,
}

#[async_trait::async_trait]
impl AgentDriver for TestDriver {
    fn id(&self) -> &str {
        "test-driver"
    }

    fn protocol_version(&self) -> ProtocolVersion {
        self.version.unwrap_or(VERSION)
    }

    async fn advance(&self, request: DriverRequest) -> Result<Transition, DriverError> {
        if request.step >= request.max_steps {
            return Err(DriverError::InvalidState);
        }
        Ok(Transition { state: json!({"next_step": request.step + 1}), action: HostAction::Checkpoint })
    }
}

#[test]
fn agent_driver_trait_default_version_and_dispatch() {
    let default_driver = TestDriver { version: None };
    assert_eq!(default_driver.id(), "test-driver");
    assert_eq!(default_driver.protocol_version(), VERSION);

    let custom = ProtocolVersion { major: 2, minor: 3 };
    let custom_driver = TestDriver { version: Some(custom) };
    assert_eq!(custom_driver.protocol_version(), custom);

    let req = DriverRequest {
        protocol: VERSION,
        session_id: "s".into(),
        run_id: "r".into(),
        step: 0,
        max_steps: 1,
        state: Value::Null,
        event: DriverEvent::Waited,
        injected: vec![],
    };
    let tr = block_on(custom_driver.advance(req.clone())).unwrap();
    assert_eq!(tr.state, json!({"next_step": 1}));
    assert_eq!(
        block_on(custom_driver.advance(DriverRequest { step: 1, ..req })).unwrap_err(),
        DriverError::InvalidState
    );
}
