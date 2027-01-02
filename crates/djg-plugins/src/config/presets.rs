//! 模型服务协议与预设、模型能力猜测，以及敏感请求头识别。

use djg_core::{ModelInfo, OutputLimit};
use indexmap::IndexMap;

use super::sections::ProviderEntry;

pub const DEEPSEEK_ID: &str = "deepseek";

pub const PROTOCOL_OPENAI_CHAT: &str = "openai-chat";
pub const PROTOCOL_OPENAI_RESPONSES: &str = "openai-responses";
pub const PROTOCOL_ANTHROPIC: &str = "anthropic";
pub const PROTOCOL_GEMINI: &str = "gemini";

/// 可选的协议：（协议名，选择时的完整名字，标签上的短名）。
pub fn protocols() -> [(&'static str, &'static str, &'static str); 4] {
    [
        (PROTOCOL_OPENAI_CHAT, ::djg_l10n::t!("OpenAI Chat Completions（兼容接口）"), "Chat Completions"),
        (PROTOCOL_OPENAI_RESPONSES, "OpenAI Responses", "Responses"),
        (PROTOCOL_ANTHROPIC, ::djg_l10n::t!("Anthropic Messages（Claude）"), "Anthropic"),
        (PROTOCOL_GEMINI, "Google Gemini", "Gemini"),
    ]
}

/// 协议在选择列表里的名字；认不得的协议原样返回。
pub fn protocol_label(protocol: &str) -> &str {
    protocols().iter().find(|(id, _, _)| *id == protocol).map(|(_, label, _)| *label).unwrap_or(protocol)
}

/// 协议在标签上的短名；认不得的协议原样返回。
pub fn protocol_short(protocol: &str) -> &str {
    protocols().iter().find(|(id, _, _)| *id == protocol).map(|(_, _, short)| *short).unwrap_or(protocol)
}

/// 预设对应的官方控制台密钥页；只收录确定的地址，未收录的预设不显示「获取 API Key」按钮。
pub fn api_key_console_url(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        "anthropic" => Some("https://console.anthropic.com/settings/keys"),
        "openai" => Some("https://platform.openai.com/api-keys"),
        "gemini" => Some("https://aistudio.google.com/app/apikey"),
        "openrouter" => Some("https://openrouter.ai/keys"),
        "deepseek" => Some("https://platform.deepseek.com/api_keys"),
        "groq" => Some("https://console.groq.com/keys"),
        "xai" => Some("https://console.x.ai/"),
        _ => None,
    }
}

/// 凭模型名猜它能不能看图。猜「能」而实际不能，请求会被服务端拒绝；猜「不能」只是少了截图——
/// 所以只认确实知道的名字，其余留给用户在设置里自己打开。
pub fn guess_vision(model_id: &str) -> bool {
    let id = model_id.to_lowercase();
    const MARKERS: [&str; 28] = [
        "gpt-4o",
        "gpt-4.1",
        "gpt-4-turbo",
        "gpt-4-vision",
        "gpt-5",
        "o4-mini",
        "claude-3",
        "claude-sonnet",
        "claude-opus",
        "claude-haiku",
        "gemini",
        "grok-4",
        "grok-2-vision",
        "kimi-k2.5",
        "vision",
        "-vl",
        "vl-",
        "llava",
        "pixtral",
        "glm-4v",
        "glm-4.1v",
        "glm-4.5v",
        "glm-4.6v",
        "internvl",
        "minicpm-v",
        "llama-4",
        "qwen-omni",
        "qwen3-omni",
    ];
    // 「o3」太短，只认整个名字（可能带 `openai/` 之类的前缀）；o3-mini 不能看图
    let base = id.rsplit('/').next().unwrap_or(&id);
    base == "o3" || (base.starts_with("o3-") && !base.starts_with("o3-mini")) || MARKERS.iter().any(|m| id.contains(m))
}

/// 凭模型名猜它支不支持「思考」参数。Anthropic、OpenAI Responses 与 Gemini 的协议只有在模型支持时才能带思考参数，
/// 带了不支持的会被拒绝；所以只认确实知道的名字，其余留给用户在设置里自己打开。
pub fn guess_reasoning(model_id: &str) -> bool {
    let id = model_id.to_lowercase();
    let base = id.rsplit('/').next().unwrap_or(&id);
    if base.starts_with("claude") {
        // 3.7 与 4 代以后能思考；3 / 3.5 与更早的不能
        const OLD: [&str; 8] = [
            "claude-3-opus",
            "claude-3-sonnet",
            "claude-3-haiku",
            "claude-3-5",
            "claude-2",
            "claude-instant",
            "claude-v1",
            "claude-1",
        ];
        return !OLD.iter().any(|o| base.starts_with(o));
    }
    if base.starts_with("gemini") {
        return !["gemini-1", "gemini-2.0", "gemini-pro", "gemini-exp"].iter().any(|o| base.starts_with(o))
            && !base.contains("embedding")
            && !base.contains("-tts")
            && !base.contains("-image");
    }
    // OpenAI：o 系列与 gpt-5（`-chat` 是不思考的聊天版；o1-mini / o1-preview 没有思考强度参数）
    if base.starts_with("gpt-5") {
        return !base.contains("chat");
    }
    if base.starts_with("o1-mini") || base.starts_with("o1-preview") {
        return false;
    }
    if base.starts_with("o1") || base.starts_with("o3") || base.starts_with("o4") || base.starts_with("gpt-oss") {
        return true;
    }
    base.contains("deepseek-v4")
        || base.contains("reasoner")
        || base.contains("thinking")
        || base.contains("-r1")
        || base.starts_with("qwen3")
        || base.starts_with("qvq")
        || base.starts_with("grok-3-mini")
        || base.starts_with("grok-4")
        || base.starts_with("kimi-k2")
        || base.starts_with("kimi-k3")
        || base.starts_with("glm-4.5")
        || base.starts_with("glm-5")
        || base.starts_with("minimax-m1")
        || base.starts_with("minimax-m2")
}

/// 凭模型名猜（上下文窗口，单次输出上限）。只认确实知道的；其余是 `None`，用默认值。
pub fn guess_limits(model_id: &str) -> (Option<u64>, Option<u32>) {
    let id = model_id.to_lowercase();
    let base = id.rsplit('/').next().unwrap_or(&id);
    if base.starts_with("claude") {
        let out = if base.starts_with("claude-3-opus")
            || base.starts_with("claude-3-sonnet")
            || base.starts_with("claude-3-haiku")
        {
            4_096
        } else if base.starts_with("claude-3-5") {
            8_192
        } else if base.starts_with("claude-opus-4-0")
            || base.starts_with("claude-opus-4-1")
            || base.starts_with("claude-opus-4-2")
            || base == "claude-opus-4"
        {
            32_000
        } else if base.starts_with("claude-3-7")
            || base.starts_with("claude-sonnet-4")
            || base.starts_with("claude-haiku-4")
            || base.starts_with("claude-opus-4-5")
        {
            64_000
        } else {
            // 以后新出的 Claude：32k 对哪一代都不会超
            32_000
        };
        return (Some(200_000), Some(out));
    }
    if base.starts_with("gemini") {
        let out = if base.starts_with("gemini-1") || base.starts_with("gemini-2.0") { 8_192 } else { 65_536 };
        return (Some(1_048_576), Some(out));
    }
    if base.starts_with("gpt-5") && !base.contains("chat") {
        return (Some(400_000), Some(128_000));
    }
    if base.starts_with("gpt-4.1") {
        return (Some(1_047_576), Some(32_768));
    }
    if base.starts_with("gpt-4o") {
        return (Some(128_000), Some(16_384));
    }
    if base.starts_with("o1") || base.starts_with("o3") || base.starts_with("o4") {
        return (Some(200_000), Some(100_000));
    }
    if base.starts_with("deepseek-v4") {
        return (Some(1_000_000), Some(65_536));
    }
    if base.starts_with("deepseek-r1") || base.starts_with("deepseek-reasoner") {
        return (Some(128_000), Some(65_536));
    }
    if base.starts_with("kimi-k2") || base.starts_with("kimi-k3") {
        return (Some(256_000), Some(65_536));
    }
    if base.starts_with("grok-4") || base.starts_with("grok-3") {
        return (Some(256_000), Some(65_536));
    }
    if base.starts_with("glm-5") || base.starts_with("glm-4.5") || base.starts_with("glm-4.6") {
        return (Some(200_000), Some(65_536));
    }
    if base.starts_with("qwen3") {
        return (Some(128_000), Some(32_768));
    }
    (None, None)
}

/// 只知道模型 id 时，凭名字尽量填一份像样的信息（看图、思考、上下文与输出上限）。
pub fn guess_model_info(model_id: &str) -> ModelInfo {
    let (context_window, max_output_tokens) = guess_limits(model_id);
    ModelInfo {
        id: model_id.to_string(),
        name: None,
        context_window,
        max_output_tokens,
        listed_max_output_tokens: None,
        reasoning: guess_reasoning(model_id),
        reasoning_efforts: Vec::new(),
        images: guess_vision(model_id),
        tools: true,
        input_price_per_m: None,
        output_price_per_m: None,
    }
}

/// 模型单次输出的上限和它的来源：服务端模型列表报的 > 配置里填的 > 凭模型名知道的 > 默认值。
/// `info` 是配置里这个模型的条目，没登记的模型是 `None`。
pub fn output_limit(info: Option<&ModelInfo>, model_id: &str) -> OutputLimit {
    info.and_then(|m| m.listed_max_output_tokens)
        .map(OutputLimit::Listed)
        .or_else(|| info.and_then(|m| m.max_output_tokens).map(OutputLimit::Configured))
        .or_else(|| guess_limits(model_id).1.map(OutputLimit::Guessed))
        .unwrap_or(OutputLimit::Default)
}

/// 根据预设生成一份可直接写入 `config.providers` 的条目。
/// 预设只填协议、地址、环境变量与兼容开关，不预置具体模型；模型列表在添加或导入后从服务商拉取。
pub fn preset_entry(preset: &ProviderPreset) -> ProviderEntry {
    let chat_quirks = preset.protocol == PROTOCOL_OPENAI_CHAT;
    ProviderEntry {
        name: Some(preset.name.to_string()),
        protocol: Some(preset.protocol.to_string()),
        base_url: (!preset.base_url.is_empty()).then(|| preset.base_url.to_string()),
        website: (!preset.website.is_empty()).then(|| preset.website.to_string()),
        api_key_env: (!preset.api_key_env.is_empty()).then(|| preset.api_key_env.to_string()),
        headers: IndexMap::new(),
        secret_headers: Vec::new(),
        model_headers: IndexMap::new(),
        keys: Vec::new(),
        models: Vec::new(),
        send_reasoning: chat_quirks.then_some(preset.send_reasoning),
        thinking_param: chat_quirks.then_some(preset.thinking_param),
        stream_usage: None,
        max_tokens_field: None,
        anthropic_cache_ttl_1h: None,
        prompt_cache_key: None,
        prompt_cache_retention: None,
    }
}

/// 校验并规范化服务商官网地址：仅允许 `http://` 或 `https://` 且必须包含主机名；留空返回 `Ok(None)`。
pub fn normalize_website_url(raw: &str) -> Result<Option<String>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed = reqwest::Url::parse(trimmed)
        .map_err(|_| ::djg_l10n::t!("官网地址要以 http:// 或 https:// 开头").to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(|h| h.trim().is_empty()) {
        return Err(::djg_l10n::t!("官网地址要以 http:// 或 https:// 开头").to_string());
    }
    Ok(Some(trimmed.to_string()))
}

/// 查找内置预设的默认官网地址。
pub fn preset_website_url(provider_id: &str) -> Option<&'static str> {
    presets().into_iter().find(|p| p.id == provider_id && !p.website.is_empty()).map(|p| p.website)
}

/// 「添加 Provider」时可选的预设。
#[derive(Clone, Debug)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub name: &'static str,
    pub protocol: &'static str,
    pub base_url: &'static str,
    pub website: &'static str,
    pub api_key_env: &'static str,
    pub send_reasoning: bool,
    pub thinking_param: bool,
}

pub fn presets() -> Vec<ProviderPreset> {
    let p = |id, name, base_url, website, api_key_env| ProviderPreset {
        id,
        name,
        protocol: PROTOCOL_OPENAI_CHAT,
        base_url,
        website,
        api_key_env,
        send_reasoning: false,
        thinking_param: false,
    };
    let mut list = vec![
        ProviderPreset {
            send_reasoning: true,
            thinking_param: true,
            ..p("deepseek", "DeepSeek", "https://api.deepseek.com", "https://platform.deepseek.com", "DEEPSEEK_API_KEY")
        },
        ProviderPreset {
            protocol: PROTOCOL_ANTHROPIC,
            ..p(
                "anthropic",
                ::djg_l10n::t!("Anthropic（Claude）"),
                "https://api.anthropic.com",
                "https://console.anthropic.com",
                "ANTHROPIC_API_KEY",
            )
        },
        ProviderPreset {
            protocol: PROTOCOL_OPENAI_RESPONSES,
            ..p("openai", "OpenAI", "https://api.openai.com/v1", "https://platform.openai.com", "OPENAI_API_KEY")
        },
        ProviderPreset {
            protocol: PROTOCOL_GEMINI,
            ..p(
                "gemini",
                "Google Gemini",
                "https://generativelanguage.googleapis.com/v1beta",
                "https://aistudio.google.com",
                "GEMINI_API_KEY",
            )
        },
        p("openrouter", "OpenRouter", "https://openrouter.ai/api/v1", "https://openrouter.ai", "OPENROUTER_API_KEY"),
        p(
            "moonshot",
            ::djg_l10n::t!("Moonshot（Kimi）"),
            "https://api.moonshot.cn/v1",
            "https://platform.moonshot.cn",
            "MOONSHOT_API_KEY",
        ),
        p(
            "qwen",
            ::djg_l10n::t!("通义千问（DashScope）"),
            "https://dashscope.aliyuncs.com/compatible-mode/v1",
            "https://bailian.console.aliyun.com",
            "DASHSCOPE_API_KEY",
        ),
        p(
            "zhipu",
            ::djg_l10n::t!("智谱 GLM"),
            "https://open.bigmodel.cn/api/paas/v4",
            "https://open.bigmodel.cn",
            "ZHIPUAI_API_KEY",
        ),
        p("minimax", "MiniMax", "https://api.minimax.chat/v1", "https://platform.minimaxi.com", "MINIMAX_API_KEY"),
        p(
            "stepfun",
            ::djg_l10n::t!("阶跃星辰（StepFun）"),
            "https://api.stepfun.com/v1",
            "https://platform.stepfun.com",
            "STEPFUN_API_KEY",
        ),
        p(
            "volcengine",
            ::djg_l10n::t!("火山方舟（Ark）"),
            "https://ark.cn-beijing.volces.com/api/v3",
            "https://console.volcengine.com/ark",
            "ARK_API_KEY",
        ),
        p(
            "qianfan",
            ::djg_l10n::t!("百度千帆"),
            "https://qianfan.baidubce.com/v2",
            "https://console.bce.baidu.com/qianfan",
            "QIANFAN_API_KEY",
        ),
        p(
            "hunyuan",
            ::djg_l10n::t!("腾讯云混元"),
            "https://api.hunyuan.cloud.tencent.com/v1",
            "https://console.cloud.tencent.com/hunyuan",
            "HUNYUAN_API_KEY",
        ),
        p("xai", "xAI (Grok)", "https://api.x.ai/v1", "https://console.x.ai", "XAI_API_KEY"),
        p("groq", "Groq", "https://api.groq.com/openai/v1", "https://console.groq.com", "GROQ_API_KEY"),
        p("mistral", "Mistral", "https://api.mistral.ai/v1", "https://console.mistral.ai", "MISTRAL_API_KEY"),
        p("together", "Together AI", "https://api.together.xyz/v1", "https://api.together.ai", "TOGETHER_API_KEY"),
        p(
            "fireworks",
            "Fireworks AI",
            "https://api.fireworks.ai/inference/v1",
            "https://fireworks.ai",
            "FIREWORKS_API_KEY",
        ),
        p("nvidia", "NVIDIA NIM", "https://integrate.api.nvidia.com/v1", "https://build.nvidia.com", "NVIDIA_API_KEY"),
        p(
            "modelscope",
            ::djg_l10n::t!("魔搭（ModelScope）"),
            "https://api-inference.modelscope.cn/v1",
            "https://modelscope.cn",
            "MODELSCOPE_API_KEY",
        ),
        p(
            "siliconflow",
            "SiliconFlow",
            "https://api.siliconflow.cn/v1",
            "https://cloud.siliconflow.cn",
            "SILICONFLOW_API_KEY",
        ),
        p("ollama", ::djg_l10n::t!("Ollama（本地）"), "http://localhost:11434/v1", "https://ollama.com", ""),
        p("lmstudio", ::djg_l10n::t!("LM Studio（本地）"), "http://localhost:1234/v1", "https://lmstudio.ai", ""),
        p("custom", ::djg_l10n::t!("自定义（OpenAI 兼容）"), "", "", ""),
    ];
    list.sort_by_key(|preset| preset.id);
    list
}

/// 敏感请求头在凭据库中的键名。
pub fn secret_header_credential_key(provider_id: &str, header_name: &str) -> String {
    format!("{provider_id}@header:{}", header_name.trim().to_ascii_lowercase())
}

/// 判断一个 HTTP 请求头是否包含认证/敏感信息，需要存入凭据库而不是普通 `config.toml`。
pub fn is_sensitive_header(name: &str, value: &str) -> bool {
    let lower_name = name.trim().to_ascii_lowercase();
    if matches!(
        lower_name.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "api-key"
            | "apikey"
            | "x-auth-token"
            | "auth-token"
            | "x-goog-api-key"
            | "x-access-token"
            | "access-token"
            | "x-secret-key"
            | "x-token"
            | "private-token"
            | "ocp-apim-subscription-key"
    ) {
        return true;
    }
    if ["auth", "token", "secret", "key", "pass", "credential", "cookie", "bearer", "signature", "sign"]
        .iter()
        .any(|kw| lower_name.contains(kw))
    {
        return true;
    }
    let trimmed_val = value.trim();
    let lower_val = trimmed_val.to_ascii_lowercase();
    if ["bearer ", "basic ", "token ", "apikey ", "sk-", "pk-", "ghp_", "github_pat_", "xox", "aiza"]
        .iter()
        .any(|prefix| lower_val.starts_with(prefix))
    {
        return true;
    }
    // JWT 形态（eyJ... 且包含两处 '.'）
    trimmed_val.starts_with("eyJ") && trimmed_val.matches('.').count() == 2
}
