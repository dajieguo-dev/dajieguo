//! 消息、附件解析、用量/步时、模型与 Key 配置、错误分类与记账类型的补充契约测试。
use std::path::PathBuf;
use std::sync::Once;
use std::time::Duration;

use djg_core::billing::{LedgerError, Money, Quote, RequestPurpose, RequestTiming};
use djg_core::error::Error;
use djg_core::failure::FailureKind;
use djg_core::llm::{CacheHint, EmptyProviders, LlmAdapter, OutputLimit, PrefixReuse};
use djg_core::*;
use serde_json::{Value, json};

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = PathBuf::from("/tmp/djg-test-core-agent");
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只执行一次，写入的目录固定且在 /tmp 下。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

#[test]
fn 消息serde默认值与跳过空字段保持兼容() {
    ensure_home();
    let m: Message = serde_json::from_value(json!({"role": "user"})).unwrap();
    assert_eq!(m.role, Role::User);
    assert!(m.parts.is_empty() && m.tool_calls.is_empty());
    assert_eq!(m.reasoning, None);
    assert_eq!(m.tool_call_id, None);
    assert_eq!(m.provider_data, None);
    let v = serde_json::to_value(&m).unwrap();
    assert_eq!(v, json!({"role": "user", "parts": []}));

    let call = ToolCall { id: "c1".into(), name: "read".into(), arguments: json!({"path": "a"}) };
    let m2 = Message {
        role: Role::Assistant,
        parts: vec![Part::text("前"), Part::text("后")],
        reasoning: Some("想".into()),
        tool_calls: vec![call.clone()],
        tool_call_id: None,
        provider_data: Some(json!({"sig": 1})),
    };
    assert_eq!(m2.text(), "前\n后");
    let back: Message = serde_json::from_str(&serde_json::to_string(&m2).unwrap()).unwrap();
    assert_eq!(back, m2);
    assert!(!call.args_invalid());

    let bad_call = ToolCall { id: "c2".into(), name: "read".into(), arguments: json!("{broken") };
    assert!(bad_call.args_invalid());
    assert_eq!(serde_json::to_value(&bad_call).unwrap(), json!({"id":"c2","name":"read","arguments":"{broken"}));

    // 空文本片段与图片片段在 text() 拼接时的边界
    let empty_then_text = Message::user_parts(vec![Part::text(""), Part::text("b")]);
    assert_eq!(empty_then_text.text(), "b");
    let text_image_text = Message::user_parts(vec![
        Part::text("a"),
        Part::Image { media_type: "image/png".into(), data: "AA==".into(), name: None },
        Part::text("b"),
    ]);
    assert_eq!(text_image_text.text(), "a\nb");

    let with_images = Message::tool_result_with_images(
        "call-1",
        "看图",
        [djg_core::tool::ToolImage { file: "a.png".into(), media_type: "image/png".into(), width: 10, height: 20 }],
    );
    assert_eq!(with_images.role, Role::Tool);
    assert_eq!(with_images.tool_call_id.as_deref(), Some("call-1"));
    assert_eq!(with_images.text(), "看图");
    assert_eq!(with_images.parts.len(), 2);
    let img_back: Message = serde_json::from_str(&serde_json::to_string(&with_images).unwrap()).unwrap();
    assert_eq!(img_back, with_images);

    assert_eq!(serde_json::to_value(Role::Tool).unwrap(), json!("tool"));
    assert!(serde_json::from_value::<Role>(json!("unknown")).is_err());
    assert!(serde_json::from_value::<Part>(json!({"type":"audio","text":"x"})).is_err());
}

#[test]
fn usage累加与缓存命中率边界() {
    ensure_home();
    let mut u = Usage::default();
    assert!(u.is_empty() && !u.knows_cache_hit());
    assert_eq!(u.cache_hit_ratio(), 0.0);

    u.add(&Usage {
        input_tokens: 100,
        output_tokens: 20,
        cache_read_tokens: 50,
        cache_read_reported: Some(true),
        ..Default::default()
    });
    assert!(!u.is_empty() && u.knows_cache_hit());
    assert!((u.cache_hit_ratio() - 0.5).abs() < 1e-6);

    // input_tokens == 0 的纯输出增量不会改写 cache_read_reported
    u.add(&Usage { output_tokens: 5, ..Default::default() });
    assert_eq!(u.cache_read_reported, Some(true));
    assert_eq!(u.output_tokens, 25);

    // 第二次输入未报告缓存命中时，合并后不再声称知道缓存命中
    let mut v = Usage { input_tokens: 10, cache_read_reported: Some(false), ..Default::default() };
    u.add(&v);
    assert_eq!(u.cache_read_reported, Some(false));
    assert!(!u.knows_cache_hit());
    assert_eq!(u.cache_read_tokens, 50);

    // 服务商回报 cache_read_tokens 大于 input_tokens 时比例不封顶
    let over = Usage { input_tokens: 10, cache_read_tokens: 20, ..Default::default() };
    assert!(over.knows_cache_hit(), "未显式标记时按 cache_read_tokens > 0 推断命中");
    assert!((over.cache_hit_ratio() - 2.0).abs() < 1e-6);
    v.cache_read_tokens = 5;
    assert!(!v.knows_cache_hit());
}

#[test]
fn step_timing_tps阈值与四舍五入() {
    ensure_home();
    assert_eq!(StepTiming { ttft_ms: 10, gen_ms: 299, tokens: 100 }.tps(), None);
    assert_eq!(StepTiming { ttft_ms: 0, gen_ms: 300, tokens: 7 }.tps(), None);
    let tps = StepTiming { ttft_ms: 0, gen_ms: 500, tokens: 10 }.tps().unwrap();
    assert!((tps - 20.0).abs() < 1e-4);
}

#[test]
fn 附件块属性转义无bytes旧格式与非法头处理() {
    ensure_home();
    // 无 bytes 的旧格式也能解析，空正文合法
    let legacy = "<file name=\"a.txt\" type=\"text\">\n正文含\n</file>字样\n</file>\n后续问题";
    let (files, rest) = extract_attached_files(legacy);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].content, "正文含\n</file>字样");
    assert_eq!(rest, "后续问题");

    let legacy_empty = "<file name=\"a\" type=\"t\">\n</file>";
    let (files, rest) = extract_attached_files(legacy_empty);
    assert!(files.len() == 1 && files[0].content.is_empty());
    assert!(rest.is_empty());

    // &apos; 反转义，未知实体原样保留
    let entity = "<file name=\"a&apos;&unknown;.txt\" type=\"text\" path=\"/tmp/&apos;.txt\" bytes=\"0\">\n\n</file>";
    let (files, _) = extract_attached_files(entity);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].name, "a'&unknown;.txt");
    assert_eq!(files[0].source_path.as_deref(), Some("/tmp/'.txt"));

    // 重复属性、未知属性、空名称、前导空格属性一律拒绝
    for bad in [
        "<file name=\"a\" type=\"t\" bytes=\"1\" bytes=\"1\">\nx\n</file>",
        "<file name=\"a\" type=\"t\" extra=\"1\">\n\n</file>",
        "<file name=\"\" type=\"t\">\n\n</file>",
        "<file name=\"a\" type=\"t\"  bytes=\"0\">\n\n</file>",
        "<file name=\"a\" type=\"t\">\nabc</file>",
    ] {
        let (files, rest) = extract_attached_files(bad);
        assert!(files.is_empty(), "不应解析成功: {bad}");
        assert_eq!(rest, bad);
    }

    // CRLF 头的块可以解析（头尾 trim_end_matches('\r')），但 bytes 模式闭合标签前要求 \n</file>，CRLF 的 \r\n</file> 匹配不上
    let lf_block = format_attached_file_block("n", "k", "值", None);
    let (files, rest) = extract_attached_files(&format!("\r\n{lf_block}\r\n正文"));
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].content, "值");
    assert_eq!(rest, "正文");

    let crlf_block = lf_block.replace('\n', "\r\n");
    let (files, rest) = extract_attached_files(&crlf_block);
    assert!(files.is_empty(), "bytes 模式闭合标签不支持 CRLF");
    assert_eq!(rest, crlf_block);
}

#[test]
fn reasoning_effort解析serde与贴合档位() {
    ensure_home();
    use ReasoningEffort::*;
    assert_eq!(XHigh.as_str(), "xhigh");
    assert_eq!(serde_json::to_value(XHigh).unwrap(), json!("xhigh"));
    assert_eq!(serde_json::from_value::<ReasoningEffort>(json!("x_high")).unwrap(), XHigh);
    assert_eq!(serde_json::from_value::<ReasoningEffort>(json!("xhigh")).unwrap(), XHigh);
    assert_eq!(ReasoningEffort::default(), High);
    assert!(serde_json::from_value::<ReasoningEffort>(json!("default")).is_err());

    for (s, want) in [
        ("off", Off),
        (" none ", Off),
        ("DISABLED", Off),
        ("minimal", Low),
        ("Low", Low),
        ("medium", Medium),
        ("high", High),
        ("x-high", XHigh),
        ("X_HIGH", XHigh),
        ("max", Max),
    ] {
        assert_eq!(ReasoningEffort::from_api_str(s), Some(want), "{s}");
    }
    assert_eq!(ReasoningEffort::from_api_str("ultra"), None);
    assert_eq!(ReasoningEffort::ALL.map(|e| e.rank()), [0, 1, 2, 3, 4, 5]);
    assert!(Off.rank() < Low.rank() && Max.rank() > XHigh.rank());

    // 列表为空或已包含时原样返回；等距偏向更强一档
    assert_eq!(Medium.clamp_to(&[]), Medium);
    assert_eq!(High.clamp_to(&[Low, High]).rank(), High.rank());
    assert_eq!(Low.clamp_to(&[Off, Medium]), Medium);
    assert_eq!(High.clamp_to(&[Medium, XHigh]), XHigh);
    assert_eq!(Off.clamp_to(&[High, Max]), High);
    for e in ReasoningEffort::ALL {
        assert!(!e.label().is_empty() && !e.short_label().is_empty());
    }
}

#[test]
fn output_limit与model_info默认和serde兼容() {
    ensure_home();
    assert_eq!(OutputLimit::Listed(1024).tokens(), 1024);
    assert_eq!(OutputLimit::Configured(2048).tokens(), 2048);
    assert_eq!(OutputLimit::Guessed(4096).tokens(), 4096);
    assert_eq!(OutputLimit::Default.tokens(), DEFAULT_MAX_OUTPUT_TOKENS);
    assert!(!OutputLimit::Listed(1).is_estimated() && !OutputLimit::Configured(1).is_estimated());
    assert!(OutputLimit::Guessed(1).is_estimated() && OutputLimit::Default.is_estimated());
    assert_eq!(BUDGET_OUTPUT_FALLBACK, 4096);

    let m = ModelInfo::new("m1");
    assert_eq!(m.display_name(), "m1");
    assert!(m.tools && !m.images && !m.reasoning);
    let mut m_named = m.clone();
    m_named.name = Some("自定义".into());
    assert_eq!(m_named.display_name(), "自定义");

    let parsed: ModelInfo = serde_json::from_value(json!({"id":"old"})).unwrap();
    assert!(parsed.tools, "旧配置未写 tools 默认支持工具");
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        json!({"id":"old","reasoning":false,"images":false}),
        "tools 默认 true 不落盘"
    );
    let no_tools: ModelInfo = serde_json::from_value(json!({"id":"old","tools":false})).unwrap();
    assert!(!no_tools.tools);
    assert_eq!(serde_json::to_value(&no_tools).unwrap().get("tools"), Some(&json!(false)));

    let quirks: ProviderQuirks = serde_json::from_value(json!({})).unwrap();
    assert_eq!(quirks, ProviderQuirks::default());
    assert!(quirks.stream_usage);
    assert_eq!(quirks.max_tokens_field, "max_tokens");
    let custom: ProviderQuirks =
        serde_json::from_value(json!({"stream_usage":false,"max_tokens_field":"max_completion_tokens"})).unwrap();
    assert!(!custom.stream_usage);
    assert_eq!(custom.max_tokens_field, "max_completion_tokens");
}

#[test]
fn key_account序列化不泄露api_key且display_name边界() {
    ensure_home();
    let k = KeyAccount {
        id: "abcdef123456".into(),
        name: String::new(),
        api_key_env: Some("MY_KEY".into()),
        api_key: Some("sk-secret-super-private".into()),
        off: false,
        weight: 3,
        protocol: None,
    };
    let v = serde_json::to_value(&k).unwrap();
    assert!(v.get("api_key").is_none(), "密钥绝不落盘");
    assert_eq!(v.get("weight"), Some(&json!(3)));
    assert_eq!(k.display_name(), "$MY_KEY");

    let k2: KeyAccount = serde_json::from_value(json!({"id":"123456789","api_key":"sk-x","weight":2})).unwrap();
    assert_eq!(k2.api_key, None, "反序列化也不从配置读明文密钥");
    assert_eq!(k2.weight, 2);
    assert_eq!(k2.display_name(), "#123456");
    let k3 = KeyAccount { id: "short".into(), name: "  ".into(), api_key_env: Some("".into()), ..Default::default() };
    assert_eq!(k3.display_name(), "#short");
    let k4 = KeyAccount { id: "".into(), name: "主账号".into(), ..Default::default() };
    assert_eq!(k4.display_name(), "主账号");

    // 多字节 UTF-8 id 按字符截断前 6 个字符，不能按字节切导致 panic
    let bad = KeyAccount { id: "a密钥".into(), ..Default::default() };
    assert_eq!(bad.display_name(), "#a密钥");
    let long_utf8 = KeyAccount { id: "密钥一二三四五六七八".into(), ..Default::default() };
    assert_eq!(long_utf8.display_name(), "#密钥一二三四");
}

#[test]
fn provider_same_except_active_key与output_limit默认实现() {
    ensure_home();
    let mut other = ProviderConfig {
        id: "p".into(),
        name: "P".into(),
        protocol: "openai-chat".into(),
        base_url: "https://api.example.com/v1".into(),
        api_key: Some("key-b".into()),
        api_key_env: None,
        headers: Default::default(),
        model_headers: Default::default(),
        keys: vec![
            KeyAccount {
                id: "k1".into(),
                api_key: Some("key-a".into()),
                protocol: Some("openai-chat".into()),
                ..Default::default()
            },
            KeyAccount { id: "k2".into(), api_key: Some("key-off".into()), off: true, ..Default::default() },
            KeyAccount {
                id: "k3".into(),
                api_key: Some("key-other-proto".into()),
                protocol: Some("anthropic".into()),
                ..Default::default()
            },
        ],
        models: vec![ModelInfo {
            id: "m".into(),
            listed_max_output_tokens: Some(100),
            max_output_tokens: Some(200),
            ..ModelInfo::new("m")
        }],
        quirks: ProviderQuirks::default(),
        local: false,
    };
    let mut me = other.clone();
    me.api_key = Some("key-a".into());
    assert!(me.same_except_active_key(&other));

    me.api_key = Some("key-off".into());
    assert!(!me.same_except_active_key(&other), "停用账号的密钥不算等价");
    me.api_key = Some("key-other-proto".into());
    assert!(!me.same_except_active_key(&other), "协议不符账号的密钥不算等价");
    me.api_key = Some("key-a".into());
    other.base_url = "https://other.example.com".into();
    assert!(!me.same_except_active_key(&other));
    other.base_url = "https://api.example.com/v1".into();

    struct Dir(Vec<ProviderConfig>);
    impl ProviderDirectory for Dir {
        fn providers(&self) -> Vec<ProviderConfig> {
            self.0.clone()
        }
    }
    let dir = Dir(vec![other.clone()]);
    assert_eq!(dir.output_limit("p", "m"), Some(OutputLimit::Listed(100)));
    assert_eq!(dir.output_limit("p", "missing"), None);
    assert_eq!(dir.provider("p").unwrap().model("m").unwrap().id, "m");
    assert_eq!(EmptyProviders.output_limit("p", "m"), None);
    assert!(EmptyProviders.provider("p").is_none());
    assert!(dir.provider("missing").is_none());
}

#[test]
fn llm_error重试分类_failurekind映射与error包装() {
    ensure_home();
    use FailureKind as F;
    use LlmError as E;
    let cases = vec![
        (E::Auth("a".into()), F::Auth, false),
        (E::RateLimit { message: "r".into(), retry_after: Some(Duration::from_secs(3)) }, F::RateLimit, true),
        (E::ContextOverflow("c".into()), F::ContextOverflow, false),
        (E::Server { status: 503, message: "s".into() }, F::Server, true),
        (E::BadRequest { status: 400, message: "b".into() }, F::BadRequest, false),
        (E::Network("n".into()), F::Network, true),
        (E::Protocol("p".into()), F::Protocol, false),
        (E::IdleTimeout, F::Timeout, true),
        (E::Config("cf".into()), F::Config, false),
        (E::Budget("bg".into()), F::Budget, false),
        (E::Cancelled, F::Unknown, false),
    ];
    for (err, kind, retryable) in cases {
        assert_eq!(err.retryable(), retryable, "{err:?}");
        assert_eq!(FailureKind::from_llm(&err), kind, "{err:?}");
        assert!(!err.to_string().is_empty());
    }
    assert_eq!(E::RateLimit { message: "x".into(), retry_after: None }.retry_after(), None);
    assert_eq!(
        E::RateLimit { message: "x".into(), retry_after: Some(Duration::from_millis(250)) }.retry_after(),
        Some(Duration::from_millis(250))
    );
    assert_eq!(E::Server { status: 503, message: "x".into() }.retry_after(), None);
    assert!(E::Server { status: 503, message: "x".into() }.to_string().contains("503"));

    assert!(F::Budget.neutral() && F::Platform.neutral());
    assert!(F::ALL.iter().all(|k| k.neutral() == matches!(k, F::Budget | F::Platform)));
    assert_eq!(F::parse("unknown"), Some(F::Unknown));
    assert_eq!(F::parse("Auth"), None);
    assert!(
        F::ALL.iter().all(|k| serde_json::from_str::<FailureKind>(&serde_json::to_string(k).unwrap()).unwrap() == *k)
    );

    let io_err = Error::from(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"));
    assert!(std::error::Error::source(&io_err).is_some());
    assert!(io_err.to_string().contains("missing"));
    let json_err = Error::from(serde_json::from_str::<Value>("{").unwrap_err());
    assert!(std::error::Error::source(&json_err).is_some());
    let llm_err = Error::from(E::IdleTimeout);
    assert!(std::error::Error::source(&llm_err).is_none());
    assert_eq!(llm_err.to_string(), E::IdleTimeout.to_string());
    let msg = Error::msg("plain message");
    assert_eq!(msg.to_string(), "plain message");
    assert!(std::error::Error::source(&msg).is_none());
}

#[test]
fn looks_like_image_unsupported大小写与误报边界() {
    ensure_home();
    for yes in [
        "MODEL DOES NOT SUPPORT IMAGE",
        "Image is not supported here",
        "This is not a vision model",
        "expected STRING, GOT array",
        "不支持图像",
        "unknown variant 'image'",
    ] {
        assert!(looks_like_image_unsupported(yes), "{yes}");
    }
    for no in ["", "invalid api key", "context length exceeded", "support image generation", "图片生成失败"] {
        assert!(!looks_like_image_unsupported(no), "{no}");
    }
}

struct DummyAdapter(&'static str);
#[async_trait::async_trait]
impl LlmAdapter for DummyAdapter {
    fn protocol(&self) -> &str {
        self.0
    }
    async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> Result<ChunkStream, LlmError> {
        Err(LlmError::Config("not used".into()))
    }
}

#[tokio::test]
async fn llm_adapter默认方法按协议给压缩前缀与原生压缩() {
    ensure_home();
    assert_eq!(DummyAdapter("anthropic").compaction_prefix(&dummy_provider(), "m"), PrefixReuse::ReadWrite);
    assert_eq!(DummyAdapter("openai-chat").compaction_prefix(&dummy_provider(), "m"), PrefixReuse::Read);
    assert_eq!(DummyAdapter("openai-responses").compaction_prefix(&dummy_provider(), "m"), PrefixReuse::Read);
    assert_eq!(DummyAdapter("gemini").compaction_prefix(&dummy_provider(), "m"), PrefixReuse::Disabled);
    let a = DummyAdapter("anthropic");
    assert!(!a.supports_native_compaction(&dummy_provider(), "m"));
    let r = a.native_compaction_stream(&dummy_provider(), dummy_request()).await;
    assert!(matches!(r, Err(LlmError::Config(_))));
    assert!(a.list_models(&dummy_provider()).await.unwrap().is_empty());
}

fn dummy_provider() -> ProviderConfig {
    serde_json::from_value(
        json!({"id":"p","name":"p","protocol":"anthropic","base_url":"http://127.0.0.1:1","models":[]}),
    )
    .unwrap()
}

fn dummy_request() -> LlmRequest {
    LlmRequest {
        model: "m".into(),
        system: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: None,
        limit_source: None,
        cache_hint: CacheHint::Default,
        cache_key: None,
        temperature: None,
        reasoning_effort: ReasoningEffort::High,
    }
}

#[test]
fn billing用途与错误和金额基础契约() {
    ensure_home();
    let mut codes = std::collections::HashSet::new();
    for p in RequestPurpose::ALL {
        assert!(codes.insert(p.as_str()));
        assert_eq!(RequestPurpose::parse(p.as_str()), Some(p));
        assert!(!p.label().is_empty());
        let ser = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<RequestPurpose>(&ser).unwrap(), p);
    }
    assert_eq!(RequestPurpose::parse("unknown"), None);

    let e1: LedgerError = "写账本失败".to_string().into();
    assert!(matches!(e1, LedgerError::Unavailable(_)));
    assert_eq!(e1.to_string(), "写账本失败");
    assert_eq!(LedgerError::Refused("超预算".into()).to_string(), "超预算");

    let q = Quote::default();
    assert!(q.input.is_none() && q.at_most.is_none() && q.refused.is_none());
    let money = Money { units: -1_i128, currency: "USD".into() };
    assert_eq!(money.clone(), money);
    let t = RequestTiming { ttft_ms: Some(120), gen_ms: Some(800), duration_ms: 920 };
    assert_eq!(t.duration_ms, 920);
}
