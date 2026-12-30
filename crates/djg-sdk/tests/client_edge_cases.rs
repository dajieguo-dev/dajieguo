use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use djg_sdk::shipping::{MODEL_ID, PROTOCOL, PROVIDER_ID, ScriptBehavior, ScriptedModel, WaitGate};
use djg_sdk::{
    ChunkStream, Client, ControlResult, EventKind, FailureKind, FinishReason, LlmAdapter, LlmError, LlmRequest,
    Message, ModelRef, Part, ProviderConfig, ProviderDirectory, Role, RunAction, RunStatus, RunTarget, RuntimeSettings,
    SendMode, StreamChunk, minimal_builder,
};
use uuid::Uuid;

struct ConfigDirectory;

impl ProviderDirectory for ConfigDirectory {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![ScriptedModel::provider_config()]
    }
}

#[derive(Clone, Default)]
struct RecordingAdapter {
    requests: Arc<Mutex<Vec<LlmRequest>>>,
}

#[async_trait::async_trait]
impl LlmAdapter for RecordingAdapter {
    fn protocol(&self) -> &str {
        PROTOCOL
    }

    async fn list_models(&self, _: &ProviderConfig) -> Result<Vec<djg_sdk::ModelInfo>, LlmError> {
        Ok(ScriptedModel::provider_config().models)
    }

    async fn stream(&self, _: &ProviderConfig, request: LlmRequest) -> Result<ChunkStream, LlmError> {
        self.requests.lock().unwrap().push(request);
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamChunk::Text("reply".into())),
            Ok(StreamChunk::Finish(FinishReason::Stop)),
        ])))
    }
}

struct AuthFailAdapter;

#[async_trait::async_trait]
impl LlmAdapter for AuthFailAdapter {
    fn protocol(&self) -> &str {
        PROTOCOL
    }

    async fn list_models(&self, _: &ProviderConfig) -> Result<Vec<djg_sdk::ModelInfo>, LlmError> {
        Ok(ScriptedModel::provider_config().models)
    }

    async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> Result<ChunkStream, LlmError> {
        Err(LlmError::Auth("invalid test credential".into()))
    }
}

fn scripted_client(adapter: Arc<dyn LlmAdapter>) -> Client {
    let mut builder = minimal_builder(tokio::runtime::Handle::current())
        .store(Arc::new(djg_sdk::MemoryStore::default()))
        .providers(Arc::new(ConfigDirectory))
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
            auto_title: false,
            max_retries: 0,
            ..Default::default()
        });
    builder.adapter(adapter);
    Client::from_harness(builder.build())
}

fn temp_workspace(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("djg-sdk-client-{}-{tag}-{}", std::process::id(), Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn session_for(client: &Client, workspace: &Path) -> Arc<djg_sdk::Session> {
    let session = client.new_session(workspace.to_path_buf()).unwrap();
    client
        .harness()
        .update_session(
            &session.id,
            djg_sdk::SessionPatch { model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)), ..Default::default() },
        )
        .unwrap();
    session
}

#[tokio::test]
async fn 无效会话的各公开client方法明确失败或返回已结束() {
    let client = scripted_client(Arc::new(RecordingAdapter::default()));
    let run_id = Uuid::new_v4();
    let missing = "session-does-not-exist";

    assert!(client.run_snapshot(missing).is_none());
    let err = tokio::time::timeout(Duration::from_secs(2), client.run_text(missing, "hi")).await.unwrap().unwrap_err();
    assert!(!err.to_string().is_empty());
    assert!(client.send_text(missing, "hi", SendMode::Queue).is_err());
    assert!(client.send_text(missing, "hi", SendMode::Interrupt).is_err());
    assert!(client.send_message(missing, vec![Part::text("hi")], SendMode::Queue).is_err());
    assert_eq!(client.cancel_run(missing, run_id), ControlResult::AlreadyDone);
    for action in [RunAction::Stop, RunAction::StopAndClear, RunAction::Pause, RunAction::Resume] {
        let target = RunTarget { root_session_id: missing.into(), run_id, expected_revision: 0 };
        assert_eq!(client.control(&target, action), ControlResult::AlreadyDone, "{action:?}");
    }
    let queue_target = RunTarget { root_session_id: missing.into(), run_id, expected_revision: 0 };
    assert_eq!(client.control(&queue_target, RunAction::PauseQueue), ControlResult::AlreadyDone);
    assert_eq!(client.control(&queue_target, RunAction::ResumeQueue), ControlResult::AlreadyDone);
    let diag = client.run_diagnostics(missing);
    assert_eq!(diag.root_session_id, missing);
    assert_eq!(client.subscriber_count(), 0);
}

#[tokio::test]
async fn send_text与send_message完整传递分段文本并等待完成() {
    let adapter = RecordingAdapter::default();
    let seen = adapter.requests.clone();
    let client = Client::from_harness({
        let mut builder = minimal_builder(tokio::runtime::Handle::current())
            .store(Arc::new(djg_sdk::MemoryStore::default()))
            .providers(Arc::new(ConfigDirectory))
            .settings(|| RuntimeSettings {
                default_model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
                auto_title: false,
                max_retries: 0,
                ..Default::default()
            });
        builder.adapter(Arc::new(adapter));
        builder.build()
    });
    let workspace = temp_workspace("parts");
    let session = session_for(&client, &workspace);

    client.send_text(&session.id, "第一段文本", SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(5), client.harness().agent(&session).wait_idle()).await.unwrap();

    client.send_message(&session.id, vec![Part::text("part A"), Part::text("part B")], SendMode::Queue).unwrap();
    tokio::time::timeout(Duration::from_secs(5), client.harness().agent(&session).wait_idle()).await.unwrap();

    let requests = seen.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let user_texts: Vec<Vec<String>> = requests
        .iter()
        .map(|req| req.messages.iter().filter(|m| m.role == Role::User).map(Message::text).collect())
        .collect();
    assert_eq!(user_texts[0], vec!["第一段文本"]);
    assert!(user_texts[1].contains(&"part A\npart B".to_string()), "{:?}", user_texts[1]);

    let events = session.events();
    let finished = events.iter().filter(|e| matches!(e.kind, EventKind::TurnFinished { .. })).count();
    assert_eq!(finished, 2);
    let diagnostics = client.run_diagnostics(&session.id);
    assert_eq!(diagnostics.root_session_id, session.id);

    std::fs::remove_dir_all(&workspace).unwrap();
}

#[tokio::test]
async fn run_text把适配器认证失败映射为failed_outcome而非悬挂() {
    let client = scripted_client(Arc::new(AuthFailAdapter));
    let workspace = temp_workspace("auth-fail");
    let session = session_for(&client, &workspace);

    let outcome = tokio::time::timeout(Duration::from_secs(10), client.run_text(&session.id, "authenticate"))
        .await
        .expect("failed turn must finish")
        .expect("turn failure is reported as outcome");
    assert_eq!(outcome.session_id, session.id);
    assert_eq!(outcome.status, RunStatus::Failed);
    assert_eq!(outcome.failure, Some(FailureKind::Auth));
    assert!(!outcome.loop_aborted);
    assert!(!outcome.message.is_empty());
    assert_eq!(client.subscriber_count(), 0);

    std::fs::remove_dir_all(&workspace).unwrap();
}

#[tokio::test]
async fn 活跃运行的过期pause被拒绝而恢复与停止按状态处理() {
    let gate = WaitGate::new();
    let model = ScriptedModel::new(ScriptBehavior::HoldOnly).with_gate(gate.clone());
    let client = scripted_client(model);
    let workspace = temp_workspace("control");
    let session = session_for(&client, &workspace);

    let control_flow = async {
        tokio::time::timeout(Duration::from_secs(5), gate.wait_entered()).await.unwrap();
        let snap = client.run_snapshot(&session.id).expect("active snapshot");
        assert_eq!(client.run_snapshot(&session.id).unwrap().run_id, snap.run_id);

        let stale_target = RunTarget {
            root_session_id: session.id.clone(),
            run_id: snap.run_id,
            expected_revision: snap.revision.wrapping_add(1),
        };
        assert_eq!(client.control(&stale_target, RunAction::Pause), ControlResult::Stale);
        assert_eq!(client.run_snapshot(&session.id).unwrap().revision, snap.revision);

        let fresh_target =
            RunTarget { root_session_id: session.id.clone(), run_id: snap.run_id, expected_revision: snap.revision };
        assert_eq!(client.control(&fresh_target, RunAction::Pause), ControlResult::Accepted);

        let paused = client.run_snapshot(&session.id).unwrap();
        assert_eq!(
            client.control(
                &RunTarget {
                    root_session_id: session.id.clone(),
                    run_id: paused.run_id,
                    expected_revision: paused.revision
                },
                RunAction::Resume,
            ),
            ControlResult::Accepted
        );
        let resumed = client.run_snapshot(&session.id).unwrap();
        assert_eq!(
            client.control(
                &RunTarget {
                    root_session_id: session.id.clone(),
                    run_id: resumed.run_id,
                    expected_revision: resumed.revision
                },
                RunAction::Resume,
            ),
            ControlResult::AlreadyDone
        );

        assert_eq!(client.cancel_run(&session.id, Uuid::new_v4()), ControlResult::AlreadyDone);
        assert_eq!(client.cancel_run(&session.id, resumed.run_id), ControlResult::Accepted);
        assert_eq!(client.cancel_run(&session.id, resumed.run_id), ControlResult::AlreadyDone);
    };

    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(client.run_text(&session.id, "hold"), control_flow)
    })
    .await
    .expect("controlled run should finish");
    gate.release();
    let outcome = outcome.unwrap();
    assert_eq!(outcome.status, RunStatus::Interrupted);

    std::fs::remove_dir_all(&workspace).unwrap();
}

#[tokio::test]
async fn run_text排队项被取消后返回专门错误且不影响当前运行() {
    let gate = WaitGate::new();
    let model = ScriptedModel::new(ScriptBehavior::HoldOnly).with_gate(gate.clone());
    let client = scripted_client(model);
    let workspace = temp_workspace("queued-cancel");
    let session = session_for(&client, &workspace);
    let agent = client.harness().agent(&session);

    let active = agent.try_start_user(vec![Part::text("active")]).unwrap().unwrap();
    let queued_client = client.clone();
    let sid = session.id.clone();
    let queued_task = tokio::spawn(async move { queued_client.run_text(&sid, "queued item").await });

    tokio::time::timeout(Duration::from_secs(5), async {
        while agent.queued_messages().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let queued_id = agent.queued_messages()[0].id;
    agent.cancel_queued(queued_id).unwrap();

    let queued_err = tokio::time::timeout(Duration::from_secs(5), queued_task).await.unwrap().unwrap().unwrap_err();
    assert_eq!(queued_err.to_string(), "queued message cancelled before start");

    assert_eq!(client.cancel_run(&session.id, active.run_id), ControlResult::Accepted);
    gate.release();
    tokio::time::timeout(Duration::from_secs(5), agent.wait_idle()).await.unwrap();
    assert!(agent.queued_messages().is_empty());

    std::fs::remove_dir_all(&workspace).unwrap();
}
