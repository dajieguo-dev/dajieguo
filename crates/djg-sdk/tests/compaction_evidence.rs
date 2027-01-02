//! 强制压缩后的回读：验收条件、未决动作与证据引用在压缩后仍能回到原始记录核对。
//! 压缩摘要有界地带上未关闭的写前意图，模型不会丢掉「有写入尚未确认」这一事实。全部使用临时目录。

use std::path::Path;
use std::sync::{Arc, Once};
use std::time::Duration;

use djg_core::{
    ChunkStream, FinishReason, LlmAdapter, LlmError, LlmRequest, ProviderConfig, ProviderDirectory, StreamChunk,
};
use djg_sdk::shipping::{FIXED_SHIPPING, ShippingProject};
use djg_sdk::*;
use parking_lot::Mutex;
use serde_json::{Value, json};

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = std::env::temp_dir().join(format!("djg-sdk-home-compact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只在首次初始化时写入一次临时测试目录。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

/// 把证据放进真实目录的存储，压缩与回读都走磁盘。
struct DirStore {
    inner: MemoryStore,
    root: std::path::PathBuf,
}

impl djg_core::store::SessionStore for DirStore {
    fn durable(&self) -> bool {
        false
    }
    fn create(&self, meta: &djg_core::SessionMeta) -> std::io::Result<()> {
        self.inner.create(meta)
    }
    fn append(&self, id: &str, event: &djg_core::SessionEvent) -> std::io::Result<()> {
        self.inner.append(id, event)
    }
    fn save_meta(&self, meta: &djg_core::SessionMeta) -> std::io::Result<()> {
        self.inner.save_meta(meta)
    }
    fn load(&self, id: &str) -> std::io::Result<Option<(djg_core::SessionMeta, Vec<djg_core::SessionEvent>)>> {
        self.inner.load(id)
    }
    fn list(&self) -> std::io::Result<Vec<djg_core::SessionMeta>> {
        self.inner.list()
    }
    fn delete(&self, id: &str) -> std::io::Result<()> {
        self.inner.delete(id)
    }
    fn artifact_dir(&self, id: &str) -> std::path::PathBuf {
        self.root.join(format!("{id}.artifacts"))
    }
}

struct MiniEdit;

#[async_trait::async_trait]
impl Tool for MiniEdit {
    fn name(&self) -> &str {
        "edit"
    }
    fn description(&self) -> String {
        "edit file".into()
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"path": {"type": "string"}}})
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    async fn execute(&self, args: Value, cx: ToolContext) -> ToolOutput {
        let rel = args.get("path").and_then(Value::as_str).unwrap_or_default();
        let old = args.get("old_string").and_then(Value::as_str).unwrap_or_default();
        let new = args.get("new_string").and_then(Value::as_str).unwrap_or_default();
        let path = cx.workspace.join(rel);
        let Ok(content) = std::fs::read_to_string(&path) else { return ToolOutput::err("cannot read") };
        if !content.contains(old) {
            return ToolOutput::err("old_string not found");
        }
        if let Err(e) = std::fs::write(&path, content.replacen(old, new, 1)) {
            return ToolOutput::err(e.to_string());
        }
        ToolOutput::ok("edited").display(ToolDisplay::Diff {
            path: rel.to_string(),
            diff: String::new(),
            added: 1,
            removed: 1,
            checkpoint: None,
            unprotected: None,
        })
    }
}

/// 按轮次给剧本；剧本耗尽后一律回一句纯文本（压缩摘要请求也因此得到纯文本）。
struct SeqModel {
    replies: Mutex<std::collections::VecDeque<Vec<StreamChunk>>>,
}

impl SeqModel {
    fn new(replies: Vec<Vec<StreamChunk>>) -> Arc<Self> {
        Arc::new(Self { replies: Mutex::new(replies.into()) })
    }
}

impl ProviderDirectory for SeqModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![serde_json::from_value(json!({
            "id": PROVIDER_ID, "name": "compact-mock", "protocol": "compact-mock", "base_url": "local", "local": true,
            "models": [{"id": MODEL_ID, "context_window": 32768}]
        }))
        .unwrap()]
    }
}

#[async_trait::async_trait]
impl LlmAdapter for SeqModel {
    fn protocol(&self) -> &str {
        "compact-mock"
    }
    async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> Result<ChunkStream, LlmError> {
        let chunks = self.replies.lock().pop_front().unwrap_or_else(|| {
            // 像真实长任务一样每轮带回一段有分量的内容，压缩才有可缩小的空间。
            let filler =
                "Reviewed the shipping rule and the surrounding call sites; nothing else needs to change right now. "
                    .repeat(12);
            vec![StreamChunk::Text(filler), StreamChunk::Finish(FinishReason::Stop)]
        });
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

const PROVIDER_ID: &str = "compact-mock";
const MODEL_ID: &str = "m";

fn client_for(model: Arc<SeqModel>, root: &Path, tools: Vec<Arc<dyn Tool>>) -> Client {
    ensure_home();
    let mut builder = minimal_builder(tokio::runtime::Handle::current())
        .store(Arc::new(DirStore { inner: MemoryStore::default(), root: root.to_path_buf() }))
        .providers(model.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
            default_permission_mode: PermissionMode::Auto,
            auto_title: false,
            max_retries: 0,
            ..Default::default()
        });
    builder.adapter(model);
    for tool in tools {
        builder.tool(tool);
    }
    Client::from_harness(builder.build())
}

fn session_for(client: &Client, workspace: &Path) -> Arc<Session> {
    let session = client.new_session(workspace.to_path_buf()).unwrap();
    client
        .harness()
        .update_session(
            &session.id,
            SessionPatch {
                model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
                permission_mode: Some(PermissionMode::Auto),
                ..Default::default()
            },
        )
        .unwrap();
    session
}

/// 一笔「效果已发生、回执未落盘」的写入：意图打开，磁盘内容与预期一致。
fn pending_write(client: &Client, session: &Session, workspace: &Path, call_id: &str) {
    let path = workspace.join(format!("{call_id}.txt"));
    std::fs::write(&path, "pending-content").unwrap();
    let record = djg_core::WriteIntentRecord {
        session_id: session.id.clone(),
        run_id: None,
        call_id: call_id.into(),
        tool: "write".into(),
        path: Some(path),
        expected: Some(djg_core::WriteExpectation::for_bytes(b"pending-content")),
        policy_revision: client.harness().policy_revision(&session.meta().root_id()),
        permission_mode: session.meta().permission_mode,
        created_at_ms: 1,
        closed: false,
        resolution: None,
    };
    djg_core::begin_write_intent(&session.artifact_dir(), &record).unwrap();
}

async fn compact(client: &Client, session: &Arc<Session>) -> djg_core::SessionEvent {
    let agent = client.harness().agent(session);
    djg_core::compaction::compact(&agent, &djg_core::CancellationToken::new()).await.expect("compaction succeeds");
    session
        .events()
        .into_iter()
        .rev()
        .find(|e| matches!(e.kind, EventKind::Compaction { .. }))
        .expect("compaction event")
}

#[tokio::test]
async fn 强制压缩后_验收条件与证据引用可回读_未决写入仍可核对_摘要有界地带上未决动作() {
    let root = std::env::temp_dir().join(format!("djg-compact-store-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let model = SeqModel::new(vec![vec![
        StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("c-read".into()),
            name: Some("edit".into()),
            arguments:
                json!({"path": "shipping.py", "old_string": "return total > 50", "new_string": "return total >= 50"})
                    .to_string(),
        },
        StreamChunk::Finish(FinishReason::ToolCalls),
    ]]);
    let client = client_for(model, &root, vec![Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());

    let report = tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance(&session.id, "fix shipping", ShippingProject::acceptance(), |ctx| {
            proj.verify_host_with_evidence(ctx)
        }),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds");
    assert_eq!(report.verification.status, VerificationStatus::Passed);
    let run_id = report.outcome.run_id.unwrap();
    let cited: Vec<String> = report
        .verification
        .cases
        .iter()
        .flat_map(|c| c.evidence.iter())
        .filter(|e| e.kind == EvidenceKind::ToolCall)
        .map(|e| e.target.clone())
        .collect();
    assert!(!cited.is_empty());

    // 把任务拉长到超过保留的最近步数（默认 6 步），压缩才有东西可切。
    for _ in 0..10 {
        tokio::time::timeout(Duration::from_secs(20), client.run_text(&session.id, "continue"))
            .await
            .expect("turn finishes")
            .expect("turn succeeds");
    }
    // 两笔未决写入后强制压缩。
    pending_write(&client, &session, proj.workspace(), "pending-a");
    pending_write(&client, &session, proj.workspace(), "pending-b");
    let cut = compact(&client, &session).await;
    let EventKind::Compaction { summary, first_kept_seq, .. } = &cut.kind else { unreachable!() };

    // 模型侧：摘要带上未决动作，压缩后仍知道「有写入尚未确认，先核对别重跑」。
    assert!(summary.contains("pending-a") && summary.contains("pending-b"), "{summary}");
    assert!(summary.contains("recover"), "{summary}");

    // 宿主侧：验收条件、每条要求的判定与证据引用都能回到原始记录。
    let saved = client.run_evidence(&session.id, run_id).unwrap().unwrap();
    assert_eq!(saved.requirements, ShippingProject::requirements());
    let results = saved.requirement_results();
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|r| r.grade == VerificationGrade::Passed));
    assert!(client.harness().recheck_evidence(&session.id, run_id).unwrap().is_empty(), "工具回执与产物引用仍成立");
    // 按序号补读压缩前的历史，引用的工具回执都在。
    let page = client.replay_events(&session.id, 1, cut.seq).unwrap();
    for call_id in &cited {
        assert!(
            page.events.iter().any(|e| matches!(&e.kind, EventKind::ToolResult { call_id: cid, .. } if cid == call_id)),
            "{call_id}"
        );
    }
    assert!(*first_kept_seq > 1, "确实切掉了历史");

    // 未决动作可核对：按磁盘确认，不重写、不重跑。
    let outcomes = client.recover_interrupted_tools(&session.id, None).unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|o| o.action == djg_core::RecoveryAction::ConfirmedFromDisk));
    assert_eq!(std::fs::read_to_string(proj.shipping_path()).unwrap(), FIXED_SHIPPING);

    // 证据被清理时回读显式报出缺失，而不是静默通过。
    std::fs::remove_file(proj.shipping_path()).unwrap();
    let issues = client.harness().recheck_evidence(&session.id, run_id).unwrap();
    assert!(!issues.is_empty() && issues.iter().all(|i| i.problem.contains("unavailable")));

    // 再拉长对话并压缩一次：此时没有未决意图，摘要不附带交接段。
    for _ in 0..10 {
        tokio::time::timeout(Duration::from_secs(20), client.run_text(&session.id, "continue"))
            .await
            .expect("turn finishes")
            .expect("turn succeeds");
    }
    let clean = compact(&client, &session).await;
    let EventKind::Compaction { summary, .. } = &clean.kind else { unreachable!() };
    assert!(!summary.contains("pending-a"), "{summary}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn 交接摘要有界_未决写入超过八笔只列八笔并报数量() {
    let root = std::env::temp_dir().join(format!("djg-compact-store-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let model = SeqModel::new(vec![vec![
        StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("c-read".into()),
            name: Some("edit".into()),
            arguments:
                json!({"path": "shipping.py", "old_string": "return total > 50", "new_string": "return total >= 50"})
                    .to_string(),
        },
        StreamChunk::Finish(FinishReason::ToolCalls),
    ]]);
    let client = client_for(model, &root, vec![Arc::new(MiniEdit)]);
    let proj = ShippingProject::new().unwrap();
    let session = session_for(&client, proj.workspace());
    let _ = tokio::time::timeout(
        Duration::from_secs(20),
        client.run_unattended_with_acceptance(&session.id, "fix shipping", ShippingProject::acceptance(), |ctx| {
            proj.verify_host_with_evidence(ctx)
        }),
    )
    .await
    .expect("run finishes")
    .expect("unattended run succeeds");
    for _ in 0..10 {
        tokio::time::timeout(Duration::from_secs(20), client.run_text(&session.id, "continue"))
            .await
            .expect("turn finishes")
            .expect("turn succeeds");
    }
    for i in 0..12 {
        pending_write(&client, &session, proj.workspace(), &format!("pending-{i:02}"));
    }
    let cut = compact(&client, &session).await;
    let EventKind::Compaction { summary, .. } = &cut.kind else { unreachable!() };
    assert!(summary.contains("12"), "{summary}");
    let listed = (0..12).filter(|i| summary.contains(&format!("pending-{i:02}"))).count();
    assert_eq!(listed, 8, "{summary}");
    assert!(summary.contains("另有 4 笔"), "{summary}");
    let _ = std::fs::remove_dir_all(&root);
}
