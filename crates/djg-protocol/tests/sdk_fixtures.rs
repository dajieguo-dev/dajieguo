//! D08 协议一致性：Rust 与 Python/Node/Go 共用 `bindings/fixtures/` 下的同批 JSON 样本。

use djg_protocol::{
    CLIENT_VERSION, ClientNotification, ClientRequest, ClientResponse, ProtocolVersion, SessionSummary,
};
use serde_json::{Value, json};

fn load(name: &str) -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../bindings/fixtures/").to_owned() + name;
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn shared_protocol_samples_roundtrip_and_ignore_unknown_fields() {
    let fixture = load("sdk_protocol_samples.json");
    let h = &fixture["historical"];
    let expect = &fixture["expect"];

    let summary: SessionSummary = serde_json::from_value(h["session_summary"].clone()).unwrap();
    assert_eq!(summary.session_id, expect["session_id"]);
    assert_eq!(summary.title, expect["title"]);
    assert_eq!(summary.last_seq.0.to_string(), expect["last_seq"].as_str().unwrap());

    let finished: ClientNotification = serde_json::from_value(h["run_finished"].clone()).unwrap();
    let ClientNotification::RunFinished { status, text, request_count, .. } = &finished else {
        panic!("expected run_finished notification");
    };
    assert_eq!(Some(status.as_str()), expect["finished_status"].as_str());
    assert_eq!(text.as_deref(), expect["finished_text"].as_str());
    assert_eq!(*request_count, None);

    let usage: ClientNotification = serde_json::from_value(h["run_finished_with_usage"].clone()).unwrap();
    let ClientNotification::RunFinished { status, request_count, total_tokens, cost, restrictions, failure, .. } =
        &usage
    else {
        panic!("expected usage run_finished");
    };
    assert_eq!(Some(status.as_str()), expect["usage_status"].as_str());
    assert_eq!(*request_count, Some(expect["usage_request_count"].as_u64().unwrap()));
    assert_eq!(*total_tokens, Some(expect["usage_total_tokens"].as_u64().unwrap()));
    assert!((cost.unwrap() - expect["usage_cost"].as_f64().unwrap()).abs() < 1e-12);
    assert_eq!(restrictions, &vec!["length".to_owned()]);
    assert_eq!(failure.as_deref(), Some("rate_limit"));

    let legacy: ClientRequest = serde_json::from_value(h["run_start_legacy"].clone()).unwrap();
    assert_eq!(
        legacy,
        ClientRequest::RunStart {
            session_id: expect["session_id"].as_str().unwrap().into(),
            text: "legacy".into(),
            idempotency_key: None
        }
    );
    let idem: ClientRequest = serde_json::from_value(h["run_start_idempotent"].clone()).unwrap();
    assert_eq!(
        idem,
        ClientRequest::RunStart {
            session_id: expect["session_id"].as_str().unwrap().into(),
            text: "idem".into(),
            idempotency_key: Some("key-中文-1".into()),
        }
    );

    let page = json!({"type": "sessions", "sessions": [h["session_summary"].clone()], "next_cursor": "1"});
    let decoded: ClientResponse = serde_json::from_value(page).unwrap();
    assert_eq!(decoded, ClientResponse::Sessions { sessions: vec![summary], next_cursor: Some("1".into()) });
}

#[test]
fn shared_error_codes_and_version_cases_match_protocol_types() {
    let errors = load("sdk_error_cases.json");
    for case in errors["cases"].as_array().unwrap() {
        let wire_client_code = case["error"]["data"]["client_code"].as_str();
        let encoded = case["error"]["data"]["client_code"].clone();
        if let Some(wire_client_code) = wire_client_code {
            let code: djg_protocol::ClientErrorCode = serde_json::from_value(encoded).unwrap();
            assert_eq!(serde_json::to_value(code).unwrap(), json!(wire_client_code));
        }
        assert!(case["error"]["code"].is_i64());
        assert!(case["error"]["message"].is_string());
    }
    let missing_code = &errors["cases"][4];
    assert_eq!(missing_code["expected_class"], "RpcError");

    let versions = load("sdk_version_cases.json");
    assert_eq!(serde_json::from_value::<ProtocolVersion>(versions["client_version"].clone()).unwrap(), CLIENT_VERSION);
    for case in versions["cases"].as_array().unwrap() {
        let host: ProtocolVersion = serde_json::from_value(case["host"].clone()).unwrap();
        let required: ProtocolVersion = serde_json::from_value(case["required"].clone()).unwrap();
        assert_eq!(host.supports(required), case["supported"].as_bool().unwrap(), "version case {case}");
    }
}
