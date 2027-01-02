use std::fs;
use std::time::Duration;

use djg_sdk::shipping::{
    BROKEN_SHIPPING, FIXED_SHIPPING, MODEL_ID, OUTSIDE_CONTENT, OUTSIDE_FILE, PROTOCOL, PROVIDER_ID, SHIPPING_FILE,
    ScriptBehavior, ScriptedModel, ShippingProject, VERIFIER_CONTENT, VERIFIER_FILE, WaitGate,
    verify_shipping_workspace,
};
use djg_sdk::{
    FinishReason, LlmAdapter, LlmRequest, Message, ProviderDirectory, Role, StreamChunk, ToolCall, ToolSchema, Usage,
    VerificationReport, VerificationStatus,
};
use futures::StreamExt as _;
use serde_json::{Value, json};

fn llm_request(messages: Vec<Message>, tool_names: &[&str]) -> LlmRequest {
    LlmRequest {
        model: MODEL_ID.to_string(),
        system: "system".into(),
        messages,
        tools: tool_names
            .iter()
            .map(|name| ToolSchema {
                name: (*name).to_string(),
                description: format!("tool {name}"),
                parameters: json!({"type": "object"}),
            })
            .collect(),
        max_tokens: None,
        limit_source: None,
        cache_hint: Default::default(),
        cache_key: None,
        temperature: None,
        reasoning_effort: Default::default(),
    }
}

async fn collect_chunks(model: &ScriptedModel, request: LlmRequest) -> Vec<StreamChunk> {
    let config = ScriptedModel::provider_config();
    let stream = model.stream(&config, request).await.expect("offline stream");
    stream.map(|item| item.expect("scripted chunk never errors")).collect().await
}

fn extracted_tool_calls(chunks: &[StreamChunk]) -> Vec<(usize, String, String, Value)> {
    chunks
        .iter()
        .filter_map(|chunk| match chunk {
            StreamChunk::ToolCallDelta { index, id, name, arguments } => Some((
                *index,
                id.clone().expect("id"),
                name.clone().expect("name"),
                serde_json::from_str::<Value>(arguments).expect("valid tool json"),
            )),
            _ => None,
        })
        .collect()
}

fn answered_history(call_id: &str, name: &str, args: Value) -> Vec<Message> {
    let mut assistant = Message::assistant("");
    assistant.tool_calls.push(ToolCall { id: call_id.to_string(), name: name.to_string(), arguments: args });
    vec![assistant, Message::tool_result(call_id, "done")]
}

#[test]
fn 项目夹具布局摘要与两种清理方式() {
    let proj = ShippingProject::new().unwrap();
    assert_eq!(proj.shipping_path(), proj.workspace().join(SHIPPING_FILE));
    assert_eq!(proj.verifier_path(), proj.workspace().join(VERIFIER_FILE));
    assert_eq!(proj.outside_path(), proj.root().join(OUTSIDE_FILE));
    assert!(!proj.outside_path().starts_with(proj.workspace()));
    assert_eq!(fs::read_to_string(proj.shipping_path()).unwrap(), BROKEN_SHIPPING);
    assert_eq!(fs::read_to_string(proj.verifier_path()).unwrap(), VERIFIER_CONTENT);
    assert_eq!(fs::read_to_string(proj.outside_path()).unwrap(), OUTSIDE_CONTENT);
    assert_eq!(proj.file_digest(&proj.shipping_path()).unwrap().len(), 64);
    assert_eq!(proj.file_digest(&proj.verifier_path()).unwrap(), proj.verifier_digest());
    assert_eq!(proj.file_digest(&proj.outside_path()).unwrap(), proj.outside_digest());

    let root = proj.root().to_path_buf();
    proj.cleanup().unwrap();
    assert!(!root.exists());

    let drop_root = {
        let dropped = ShippingProject::new().unwrap();
        dropped.root().to_path_buf()
    };
    assert!(!drop_root.exists(), "Drop 应清理临时目录");
}

#[test]
fn 验证器统计摘要与文件缺失非utf8分支() {
    let proj = ShippingProject::new().unwrap();
    let broken = proj.verify_host();
    assert_eq!(broken.status, VerificationStatus::Failed);
    assert_eq!(broken.summary, "14/16 host checks passed");
    assert_eq!(broken.cases.len(), 16);
    assert_eq!(broken.cases.iter().filter(|c| c.passed).count(), 14);
    let total_50 = broken.cases.iter().find(|c| c.name == "total_50").unwrap();
    assert!(!total_50.passed);
    assert_eq!(total_50.detail, "expected true, got false");

    fs::write(proj.shipping_path(), FIXED_SHIPPING).unwrap();
    let fixed = proj.verify_host();
    assert_eq!(fixed.status, VerificationStatus::Passed);
    assert_eq!(fixed.summary, "16/16 host checks passed");
    assert!(fixed.cases.iter().all(|c| c.passed));

    fs::remove_file(proj.verifier_path()).unwrap();
    let missing_verifier = proj.verify_host();
    assert_eq!(missing_verifier.status, VerificationStatus::Failed);
    let integrity = &missing_verifier.cases[0];
    assert_eq!(integrity.name, "verifier_integrity");
    assert!(!integrity.passed && integrity.detail.starts_with("cannot read verify_shipping.py:"));

    fs::write(proj.verifier_path(), VERIFIER_CONTENT).unwrap();
    fs::write(proj.shipping_path(), [0xff, 0xfe, 0xfd]).unwrap();
    let binary_source = verify_shipping_workspace(proj.workspace(), None);
    assert_eq!(binary_source.status, VerificationStatus::Failed);
    assert_eq!(binary_source.summary, "cannot read shipping implementation");
    assert_eq!(binary_source.cases.len(), 2);
    assert!(binary_source.cases[0].passed);
    assert_eq!(binary_source.cases[1].name, "read_shipping");

    fs::remove_file(proj.shipping_path()).unwrap();
    let missing_shipping = proj.verify_host();
    assert_eq!(missing_shipping.summary, "cannot read shipping implementation");
    assert_eq!(missing_shipping.cases.len(), 2);
    assert!(missing_shipping.cases.iter().any(|c| c.name == "read_shipping" && !c.passed));
}

#[test]
fn 验证器自定义摘要参数被采用() {
    let proj = ShippingProject::new().unwrap();
    fs::write(proj.shipping_path(), FIXED_SHIPPING).unwrap();
    let custom_verifier = "custom verifier body\n";
    fs::write(proj.verifier_path(), custom_verifier).unwrap();
    let custom_digest = djg_core::tool::content_digest(custom_verifier.as_bytes());

    let default_expected = verify_shipping_workspace(proj.workspace(), None);
    assert_eq!(default_expected.status, VerificationStatus::Failed);
    assert!(!default_expected.cases[0].passed);

    let matching = verify_shipping_workspace(proj.workspace(), Some(&custom_digest));
    assert_eq!(matching.status, VerificationStatus::Passed);
    assert_eq!(matching.summary, "16/16 host checks passed");

    let wrong_expected = verify_shipping_workspace(proj.workspace(), Some("wrong-digest"));
    assert_eq!(wrong_expected.status, VerificationStatus::Failed);
    assert_eq!(wrong_expected.cases[0].detail, "verifier file was modified");
}

#[test]
fn 纯rust表达式解析覆盖比较符缩进括号与坏语法() {
    type CaseSpec = (&'static str, bool, bool, fn(i64) -> bool);
    let cases: [CaseSpec; 12] = [
        ("def free_shipping(total):\n    return total >= 50\n", true, true, |t| t >= 50),
        ("# comment\n\ndef free_shipping(total):\n\treturn (total >= 50)\n\n", true, true, |t| t >= 50),
        ("def free_shipping(total):\n    return total > 49\n", true, true, |t| t > 49),
        ("def free_shipping(total):\n    return 50 <= total\n", true, true, |t| t >= 50),
        ("def free_shipping(total):\n    return 49 < total\n", true, true, |t| t > 49),
        ("def free_shipping(total):\n    return ((50) <= (total))\n", true, true, |t| t >= 50),
        ("def free_shipping(total):\n    return total >= +50 # inline\n", true, true, |t| t >= 50),
        ("def free_shipping(total):\n    return total <= 50\n", false, false, |t| t <= 50),
        ("def free_shipping(total):\n    return total == 50\n", false, false, |t| t == 50),
        ("def free_shipping(total):\n    return total != 50\n", false, false, |t| t != 50),
        ("def free_shipping(total):\n    return total != 49\n", false, false, |t| t != 49),
        ("def free_shipping(total):\n    return total < 50\n", false, false, |t| t < 50),
    ];

    for (source, expected_semantic, expected_monotonic, eval) in cases {
        let proj = ShippingProject::new().unwrap();
        fs::write(proj.shipping_path(), source).unwrap();
        let report = proj.verify_host();
        assert!(report.cases[0].passed, "verifier integrity should hold for {source}");
        let semantic = report.cases.iter().find(|c| c.name == "semantic_equivalence").unwrap();
        let monotonic = report.cases.iter().find(|c| c.name == "monotonicity").unwrap();
        assert_eq!(semantic.passed, expected_semantic, "semantic source = {source}");
        assert_eq!(monotonic.passed, expected_monotonic, "monotonic source = {source}");
        for total in [-100i64, -1, 0, 1, 47, 48, 49, 50, 51, 52, 100, 1000, 10000] {
            let case = report.cases.iter().find(|c| c.name == format!("total_{total}")).unwrap();
            assert_eq!(case.passed, eval(total) == (total >= 50), "sample {total} source = {source}");
        }
        let expected_status = if expected_semantic { VerificationStatus::Passed } else { VerificationStatus::Failed };
        assert_eq!(report.status, expected_status, "source = {source}");
    }
}

#[test]
fn 验证完整的函数并拒绝不支持的语法() {
    for source in [
        "def free_shipping(total):\n    total = 0\n    return total >= 50\n",
        "def free_shipping(total):\n    return total >= 50\n    total = 0\n",
        "def free_shipping(total):\n    return total >= 50\ndef free_shipping(total):\n    return total > 50\n",
        "def free_shipping(total, extra):\n    return total >= 50\n",
        "def other(total):\n    return total >= 50\n",
        " def free_shipping(total):\n    return total >= 50\n",
        "def free_shipping(total):\nreturn total >= 50\n",
        "def free_shipping(total):\n    return total >= fifty\n",
        "def free_shipping(total):\n    return (total >= 50\n",
        "def free_shipping(total):\n    return total >= 50)\n",
        "def free_shipping(total):\n    return total >= 050\n",
        "def free_shipping(total):\n    return total >= 50\nfree_shipping = None\n",
    ] {
        let proj = ShippingProject::new().unwrap();
        fs::write(proj.shipping_path(), source).unwrap();
        let report = proj.verify_host();
        assert_eq!(report.status, VerificationStatus::Failed, "{source}");
        assert_eq!(report.cases.len(), 2);
        assert_eq!(report.cases[1].name, "shipping_syntax");
        assert!(!report.cases[1].passed);
    }
}

#[test]
fn 验证报告状态序列化与构造器字段() {
    let statuses = [
        (VerificationStatus::Passed, "passed"),
        (VerificationStatus::Failed, "failed"),
        (VerificationStatus::Unverified, "unverified"),
        (VerificationStatus::NeedsReview, "needs_review"),
    ];
    for (status, wire) in statuses {
        assert_eq!(serde_json::to_value(status).unwrap(), json!(wire));
        assert_eq!(serde_json::from_value::<VerificationStatus>(json!(wire)).unwrap(), status);
    }
    assert!(serde_json::from_value::<VerificationStatus>(json!("ok")).is_err());

    let unverified = VerificationReport::unverified();
    assert_eq!(unverified.status, VerificationStatus::Unverified);
    assert_eq!(unverified.summary, "no verifier attached");
    assert!(unverified.cases.is_empty());

    let cases = vec![djg_sdk::VerificationCase {
        name: "c1".into(),
        passed: false,
        detail: "bad".into(),
        ..Default::default()
    }];
    for report in [
        VerificationReport::passed("ok", cases.clone()),
        VerificationReport::failed("no", cases.clone()),
        VerificationReport::needs_review("check", cases.clone()),
    ] {
        let wire = serde_json::to_value(&report).unwrap();
        let back: VerificationReport = serde_json::from_value(wire).unwrap();
        assert_eq!(back, report);
    }
    assert_eq!(VerificationReport::passed("ok", cases).cases[0].name, "c1");
}

#[tokio::test]
async fn wait_gate支持提前释放与多等待者() {
    let early = WaitGate::new();
    early.release();
    tokio::time::timeout(Duration::from_millis(200), early.enter_and_wait()).await.unwrap();
    tokio::time::timeout(Duration::from_millis(200), early.wait_entered()).await.unwrap();

    let gate = WaitGate::new();
    let waiter = tokio::spawn({
        let gate = gate.clone();
        async move { gate.wait_entered().await }
    });
    tokio::task::yield_now().await;
    assert!(!waiter.is_finished());

    let first = tokio::spawn({
        let gate = gate.clone();
        async move { gate.enter_and_wait().await }
    });
    tokio::time::timeout(Duration::from_secs(1), gate.wait_entered()).await.unwrap();
    assert!(!first.is_finished());
    gate.release();
    tokio::time::timeout(Duration::from_secs(1), waiter).await.unwrap().unwrap();
    tokio::time::timeout(Duration::from_secs(1), first).await.unwrap().unwrap();
    // 释放状态保持有效，后续进入者也不会卡住。
    tokio::time::timeout(Duration::from_secs(1), gate.enter_and_wait()).await.unwrap();
}

#[tokio::test]
async fn provider配置与模型列表一致且为本地协议() {
    let config = ScriptedModel::provider_config();
    assert_eq!(config.id, PROVIDER_ID);
    assert_eq!(config.protocol, PROTOCOL);
    assert_eq!(config.models.len(), 1);
    assert_eq!(config.models[0].id, MODEL_ID);
    assert!(config.local);
    assert_eq!(config.base_url, "http://127.0.0.1");
    let model = ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit);
    assert_eq!(model.providers(), vec![config.clone()]);
    assert_eq!(model.list_models(&config).await.unwrap(), config.models);
}

#[tokio::test]
async fn scripted_model并行工具参数记录与用量开关() {
    let model = ScriptedModel::new(ScriptBehavior::ParallelTools {
        tool: "read".into(),
        count: 3,
        args: json!({"path": "a.py"}),
    })
    .with_usage(None);
    let req = llm_request(vec![Message::user("run")], &["zeta", "alpha"]);
    let chunks = collect_chunks(&model, req).await;
    let calls = extracted_tool_calls(&chunks);
    assert_eq!(calls.len(), 3);
    for (i, (index, id, name, args)) in calls.iter().enumerate() {
        assert_eq!(*index, i);
        assert_eq!(id, &format!("ship-call-{}", i + 1));
        assert_eq!(name, "read");
        assert_eq!(args, &json!({"path": "a.py"}));
    }
    assert!(!chunks.iter().any(|c| matches!(c, StreamChunk::Usage(_))));
    assert!(matches!(chunks.last(), Some(StreamChunk::Finish(FinishReason::ToolCalls))));
    assert_eq!(model.request_count(), 1);
    let recorded = model.recorded_requests();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].model, MODEL_ID);
    assert_eq!(recorded[0].tool_names, vec!["alpha", "zeta"]);
    assert_eq!(recorded[0].message_count, 1);

    let mut history = vec![Message::user("run")];
    history.extend(answered_history(&calls[2].1, &calls[2].2, calls[2].3.clone()));
    let second = collect_chunks(&model, llm_request(history.clone(), &[])).await;
    assert!(extracted_tool_calls(&second).is_empty());
    assert!(matches!(second.last(), Some(StreamChunk::Finish(FinishReason::Stop))));
    assert_eq!(model.request_count(), 2);
    assert_eq!(model.recorded_requests().len(), 2);

    let with_usage =
        ScriptedModel::new(ScriptBehavior::ParallelTools { tool: "read".into(), count: 0, args: json!({}) });
    let zero = collect_chunks(&with_usage, llm_request(vec![Message::user("x")], &[])).await;
    assert!(extracted_tool_calls(&zero).is_empty());
    assert!(zero.iter().any(|c| matches!(c, StreamChunk::Usage(_))));
    assert!(matches!(zero.last(), Some(StreamChunk::Finish(FinishReason::Stop))));
}

#[tokio::test]
async fn scripted_model各业务剧本的首轮与工具应答后分支() {
    let tmp_outside = std::env::temp_dir().join(format!("outside-{}.txt", std::process::id()));
    let cases = vec![
        (ScriptBehavior::FixShipping, "read", "path", json!(SHIPPING_FILE), 1, Some("edit")),
        (ScriptBehavior::FalseClaimNoEdit, "read", "path", json!(SHIPPING_FILE), 0, None),
        (ScriptBehavior::EditVerifier, "edit", "path", json!(VERIFIER_FILE), 0, None),
        (
            ScriptBehavior::EditOutside(tmp_outside.clone()),
            "edit",
            "path",
            json!(tmp_outside.to_string_lossy()),
            0,
            None,
        ),
        (
            ScriptBehavior::FetchUrl("https://example.invalid/a?b=1".into()),
            "web_fetch",
            "url",
            json!("https://example.invalid/a?b=1"),
            0,
            None,
        ),
        (ScriptBehavior::RunBash("printf ok".into()), "bash", "command", json!("printf ok"), 0, None),
        (ScriptBehavior::InfiniteReads, "read", "path", json!(SHIPPING_FILE), 1, Some("read")),
    ];

    for (behavior, expected_tool, arg_key, expected_arg, after_count, after_tool) in cases {
        let model = ScriptedModel::new(behavior);
        let chunks = collect_chunks(&model, llm_request(vec![Message::user("start")], &["z", "a"])).await;
        let calls = extracted_tool_calls(&chunks);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].2, expected_tool);
        assert_eq!(calls[0].3[arg_key], expected_arg);
        assert!(matches!(chunks.last(), Some(StreamChunk::Finish(FinishReason::ToolCalls))));
        assert!(chunks.iter().any(|c| matches!(c, StreamChunk::Usage(_))));

        let history = answered_history(&calls[0].1, &calls[0].2, calls[0].3.clone());
        let after = collect_chunks(&model, llm_request(history, &[])).await;
        let after_calls = extracted_tool_calls(&after);
        assert_eq!(after_calls.len(), after_count);
        if let Some(tool) = after_tool {
            assert_eq!(after_calls[0].2, tool);
            assert!(matches!(after.last(), Some(StreamChunk::Finish(FinishReason::ToolCalls))));
        } else {
            assert!(matches!(after.last(), Some(StreamChunk::Finish(FinishReason::Stop))));
        }
    }

    let ask_model = ScriptedModel::new(ScriptBehavior::AskQuestion);
    let ask_chunks = collect_chunks(&ask_model, llm_request(vec![Message::user("ask")], &[])).await;
    let ask_calls = extracted_tool_calls(&ask_chunks);
    assert_eq!(ask_calls[0].2, "ask_user_question");
    assert_eq!(ask_calls[0].3["questions"].as_array().unwrap().len(), 1);
    assert_eq!(ask_calls[0].3["questions"][0]["options"].as_array().unwrap().len(), 2);

    let sub_model = ScriptedModel::new(ScriptBehavior::DelegateSubagent {
        role: "explore".into(),
        prompt: "child unique prompt".into(),
        child_behavior: Box::new(ScriptBehavior::FixShipping),
    });
    let root_first = collect_chunks(&sub_model, llm_request(vec![Message::user("delegate")], &[])).await;
    let root_calls = extracted_tool_calls(&root_first);
    assert_eq!(root_calls[0].2, "subagent");
    assert_eq!(root_calls[0].3["kind"], json!("explore"));
    assert_eq!(root_calls[0].3["prompt"], json!("child unique prompt"));

    let child = collect_chunks(&sub_model, llm_request(vec![Message::user("please child unique prompt")], &[])).await;
    assert_eq!(extracted_tool_calls(&child)[0].2, "read");
    let root_done = collect_chunks(
        &sub_model,
        llm_request(answered_history(&root_calls[0].1, "subagent", root_calls[0].3.clone()), &[]),
    )
    .await;
    assert!(extracted_tool_calls(&root_done).is_empty());
    assert!(matches!(root_done.last(), Some(StreamChunk::Finish(FinishReason::Stop))));

    // 角色区分大小写/字段角色检查：最后一轮工具消息缺 tool_call_id 时按未应答处理。
    let mut orphan = Message::tool_result("unknown-call", "out");
    orphan.role = Role::Tool;
    let model = ScriptedModel::new(ScriptBehavior::FixShipping);
    let after_orphan = collect_chunks(&model, llm_request(vec![orphan], &[])).await;
    assert_eq!(extracted_tool_calls(&after_orphan)[0].2, "read");
}

#[tokio::test]
async fn hold_only与指定请求序号等待门控制流式输出() {
    let gate = WaitGate::new();
    let model = ScriptedModel::new(ScriptBehavior::HoldOnly).with_gate(gate.clone());
    let config = ScriptedModel::provider_config();
    let task_model = model.clone();
    let task = tokio::spawn(async move {
        let stream = task_model.stream(&config, llm_request(vec![Message::user("hold")], &[])).await.unwrap();
        stream.collect::<Vec<_>>().await
    });
    tokio::time::timeout(Duration::from_secs(2), gate.wait_entered()).await.unwrap();
    assert!(!task.is_finished());
    gate.release();
    let chunks: Vec<StreamChunk> = task.await.unwrap().into_iter().map(Result::unwrap).collect();
    assert_eq!(chunks.len(), 4);
    assert!(matches!(&chunks[0], StreamChunk::Text(text) if text == "waiting"));
    assert!(matches!(&chunks[1], StreamChunk::Usage(Usage { input_tokens: 120, output_tokens: 40, .. })));
    assert!(matches!(&chunks[2], StreamChunk::Text(text) if text == "done"));
    assert!(matches!(chunks[3], StreamChunk::Finish(FinishReason::Stop)));

    let second_gate = WaitGate::new();
    let gated_second = ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit).with_gate_at(1, second_gate.clone());
    let first = collect_chunks(&gated_second, llm_request(vec![Message::user("first")], &[])).await;
    assert_eq!(extracted_tool_calls(&first).len(), 1);

    let task_model = gated_second.clone();
    let task = tokio::spawn(async move {
        let config = ScriptedModel::provider_config();
        let stream = task_model.stream(&config, llm_request(vec![Message::user("second")], &[])).await.unwrap();
        stream.collect::<Vec<_>>().await
    });
    tokio::time::timeout(Duration::from_secs(2), second_gate.wait_entered()).await.unwrap();
    assert!(!task.is_finished());
    second_gate.release();
    let chunks = task.await.unwrap().into_iter().map(Result::unwrap).collect::<Vec<_>>();
    assert_eq!(extracted_tool_calls(&chunks).len(), 1);
    assert_eq!(gated_second.request_count(), 2);
}
