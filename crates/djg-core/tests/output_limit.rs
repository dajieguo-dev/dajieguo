//! 模型单次输出的上限：请求里带多少、这个数从哪来、什么时候压到上下文窗口放得下的范围。
use async_trait::async_trait;
use djg_core::billing::RequestPurpose;
use djg_core::store::MemoryStore;
use djg_core::*;
use parking_lot::Mutex;
use std::sync::Arc;

/// 每次请求记下的一行：模型、输出上限、上限的来源。
type Seen = (String, Option<u32>, Option<OutputLimit>);

/// 把每次请求的模型、输出上限和上限的来源记下来，固定回一句话。
struct Recording(Mutex<Vec<Seen>>);

impl ProviderDirectory for Recording {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![serde_json::from_value(serde_json::json!({
            "id": "test", "name": "test", "protocol": "local", "base_url": "local",
            "models": [
                {"id": "configured", "context_window": 128000, "max_output_tokens": 32768},
                {"id": "listed", "context_window": 128000, "max_output_tokens": 32768, "listed_max_output_tokens": 8192},
                {"id": "unknown"},
                {"id": "small", "context_window": 8000, "max_output_tokens": 32768}
            ]
        })).unwrap()]
    }
}

#[async_trait]
impl LlmAdapter for Recording {
    fn protocol(&self) -> &str {
        "local"
    }

    async fn stream(&self, _: &ProviderConfig, r: LlmRequest) -> std::result::Result<ChunkStream, LlmError> {
        self.0.lock().push((r.model.clone(), r.max_tokens, r.limit_source));
        let chunks = [StreamChunk::Text("ok".into()), StreamChunk::Finish(FinishReason::Stop)];
        Ok(Box::pin(futures::stream::iter(chunks.into_iter().map(Ok))))
    }
}

#[tokio::test]
async fn 请求里的输出上限按模型来_最多不超过窗口里剩下的() {
    let recording = Arc::new(Recording(Mutex::default()));
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(recording.clone())
        .settings(|| RuntimeSettings { auto_title: false, ..Default::default() });
    builder.adapter(recording.clone());
    let h = builder.build();
    let session = h.new_session(std::env::temp_dir()).unwrap();

    for model in ["configured", "listed", "unknown", "small"] {
        let done = h
            .complete_text(
                &session,
                &ModelRef::new("test", model),
                RequestPurpose::Chat,
                String::new(),
                vec![Message::user("hi")],
                None,
                ReasoningEffort::Off,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
        let text = done.unwrap_or_else(|e| panic!("{model}: {e}"));
        assert_eq!(text, "ok", "{model}");
    }

    let seen = recording.0.lock().clone();
    let limit_of =
        |model: &str| seen.iter().find(|(m, _, _)| m == model).map(|(_, limit, source)| (*limit, *source)).unwrap();
    // 配置里填的照用
    assert_eq!(limit_of("configured"), (Some(32_768), Some(OutputLimit::Configured(32_768))));
    // 服务端的模型列表报了就以它为准
    assert_eq!(limit_of("listed"), (Some(8_192), Some(OutputLimit::Listed(8_192))));
    // 都没有：用默认值，但窗口只有 128k，要的不能超过窗口里剩下的
    let (limit, source) = limit_of("unknown");
    assert_eq!(source, Some(OutputLimit::Default));
    assert!(limit.is_some_and(|limit| (100_000..128_000).contains(&limit)), "{limit:?}");
    assert!(limit.unwrap() < DEFAULT_MAX_OUTPUT_TOKENS);
    // 填的上限比窗口还大：压到窗口放得下的
    let (limit, source) = limit_of("small");
    assert_eq!(source, Some(OutputLimit::Configured(32_768)));
    assert!(limit.is_some_and(|limit| limit > 0 && limit < 8_000), "{limit:?}");

    // 给输出留的位置：知道上限的按上限算（最多占窗口的四分之一）；只能用默认值的照旧只留 4096，
    // 默认的 256k 是向服务端要的上限，不代表模型真能输出那么多
    let reserve = |model: &str| h.context_budget(&session.meta(), &ModelRef::new("test", model)).reserve;
    assert_eq!(reserve("configured"), 32_000);
    assert_eq!(reserve("listed"), 8_192);
    assert_eq!(reserve("small"), 2_000);
    assert_eq!(reserve("unknown"), 4_096);
}

/// 设了 Token 预算的会话：每次请求按「输入 + 输出上限」预留，累加到跑完才退，所以只有用户填的上限拿来预留（和以前一样）。
/// 服务端报的、默认的 256k 都不算：按它们留，一次请求就把预算占满，同一个任务的下一次请求直接被拒。
#[tokio::test]
async fn 有_token_预算的会话只按填的输出上限预留() {
    let recording = Arc::new(Recording(Mutex::default()));
    let mut builder = Harness::builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(recording.clone())
        .settings(|| RuntimeSettings { auto_title: false, session_token_budget: Some(20_000), ..Default::default() });
    builder.adapter(recording.clone());
    let h = builder.build();

    /// 用一个新会话向 `model` 连着发 `times` 次请求：预算是按会话累加的。
    async fn ask(h: &Harness, model: &str, times: usize) {
        let session = h.new_session(std::env::temp_dir()).unwrap();
        for _ in 0..times {
            let done = h
                .complete_text(
                    &session,
                    &ModelRef::new("test", model),
                    RequestPurpose::Chat,
                    String::new(),
                    vec![Message::user("hi")],
                    None,
                    ReasoningEffort::Off,
                    &tokio_util::sync::CancellationToken::new(),
                )
                .await;
            done.unwrap_or_else(|e| panic!("{model}: {e}"));
        }
    }
    for model in ["unknown", "listed"] {
        ask(&h, model, 3).await;
    }
    // 填了 32768 的只发一次：它照常按填的预留，预算 2 万一次就要走 4096 以上，第二次就没得用了（一直是这样的）
    ask(&h, "configured", 1).await;

    let seen = recording.0.lock().clone();
    let limits = |model: &str| {
        seen.iter().filter(|(m, _, _)| m == model).map(|(_, limit, _)| limit.unwrap()).collect::<Vec<_>>()
    };
    // 没填上限的（用默认值的、服务端报了的）：每次照旧只按 4096 预留，请求带的上限也压到 4096 以内，三次都发得出去
    for model in ["unknown", "listed"] {
        let sent = limits(model);
        assert_eq!(sent.len(), 3, "{model}");
        assert!(sent.iter().all(|limit| *limit > 0 && *limit <= 4_096), "{model}: {sent:?}");
    }
    let sent = limits("configured");
    assert_eq!(sent.len(), 1);
    assert!(sent[0] > 4_096, "{sent:?}");
}
