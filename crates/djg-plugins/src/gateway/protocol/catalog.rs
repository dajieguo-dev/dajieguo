//! 网关模型目录输出：兼容 OpenAI `/v1/models`、Gemini `/v1beta/models` 与 Ollama `/api/{version,tags,show}`。

use std::collections::HashSet;

use djg_core::{Harness, ModelInfo, ReasoningEffort};
use serde_json::{Value, json};

use crate::config::{
    ConfigStore, PROTOCOL_ANTHROPIC, PROTOCOL_GEMINI, PROTOCOL_OPENAI_CHAT, PROTOCOL_OPENAI_RESPONSES,
};
use crate::gateway::auth::CallerAuth;

/// 对外暴露的一条目录记录。
#[derive(Clone, Debug)]
pub struct CatalogModel {
    pub id: String,
    pub display_name: String,
    pub owned_by: String,
    pub is_group: bool,
    pub context_window: Option<u64>,
    pub max_output_tokens: Option<u32>,
    pub reasoning: bool,
    pub reasoning_levels: Vec<String>,
    pub images: bool,
    pub tools: bool,
    pub native_endpoints: Vec<&'static str>,
}

fn native_endpoint_for(protocol: &str) -> Vec<&'static str> {
    match protocol {
        PROTOCOL_OPENAI_CHAT => vec!["/v1/chat/completions"],
        PROTOCOL_OPENAI_RESPONSES => vec!["/v1/responses"],
        PROTOCOL_ANTHROPIC => vec!["/v1/messages"],
        PROTOCOL_GEMINI => vec!["/v1beta/models"],
        _ => Vec::new(),
    }
}

fn efforts_of(info: &ModelInfo) -> Vec<String> {
    if !info.reasoning {
        return Vec::new();
    }
    if info.reasoning_efforts.is_empty() {
        vec!["low".into(), "medium".into(), "high".into()]
    } else {
        info.reasoning_efforts.iter().filter(|e| **e != ReasoningEffort::Off).map(|e| e.as_str().to_string()).collect()
    }
}

/// 生成当前调用方可见的完整模型目录（按服务商模型、已启用路由组、可选裸模型名排序）。
pub fn build_catalog(harness: &Harness, config: &ConfigStore, caller: &CallerAuth) -> Vec<CatalogModel> {
    let cfg = config.get();
    let providers = harness.providers();
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // 1) 服务商模型：`provider/model`
    for p in &providers {
        for m in &p.models {
            let id = format!("{}/{}", p.id, m.id);
            if !caller.allows(&id) || !seen.insert(id.clone()) {
                continue;
            }
            out.push(CatalogModel {
                id,
                display_name: m.display_name().to_string(),
                owned_by: p.id.clone(),
                is_group: false,
                context_window: m.context_window,
                max_output_tokens: m.listed_max_output_tokens.or(m.max_output_tokens),
                reasoning: m.reasoning,
                reasoning_levels: efforts_of(m),
                images: m.images,
                tools: m.tools,
                native_endpoints: native_endpoint_for(&p.protocol),
            });
        }
    }

    // 2) 已启用的路由组：`group/<id>`
    for g in &cfg.routing_groups {
        if !g.enabled {
            continue;
        }
        let id = format!("group/{}", g.id);
        if !caller.allows(&id) || !seen.insert(id.clone()) {
            continue;
        }
        let expanded = djg_core::routing_group::expand_group(&g.id, &cfg.routing_groups);
        let mut reasoning = false;
        let mut images = false;
        let mut tools = false;
        let mut min_ctx: Option<u64> = None;
        let mut min_out: Option<u32> = None;
        let mut common_levels: Option<Vec<String>> = None;

        for (mref, _, _) in expanded {
            if let Some(info) = providers.iter().find(|p| p.id == mref.provider).and_then(|p| p.model(&mref.model)) {
                images |= info.images;
                tools |= info.tools;
                if let Some(ctx) = info.context_window {
                    min_ctx = Some(min_ctx.map_or(ctx, |c| c.min(ctx)));
                }
                if let Some(mo) = info.listed_max_output_tokens.or(info.max_output_tokens) {
                    min_out = Some(min_out.map_or(mo, |c| c.min(mo)));
                }
                if info.reasoning {
                    reasoning = true;
                    let lvls = efforts_of(info);
                    if !lvls.is_empty() {
                        common_levels = Some(match common_levels {
                            None => lvls,
                            Some(prev) => prev.into_iter().filter(|l| lvls.contains(l)).collect(),
                        });
                    }
                }
            }
        }
        out.push(CatalogModel {
            id,
            display_name: if g.name.trim().is_empty() { g.id.clone() } else { g.name.clone() },
            owned_by: "group".to_string(),
            is_group: true,
            context_window: min_ctx,
            max_output_tokens: min_out,
            reasoning,
            reasoning_levels: common_levels.unwrap_or_default(),
            images,
            tools,
            native_endpoints: Vec::new(),
        });
    }

    // 3) 可选：暴露裸模型名
    if cfg.gateway.expose_bare_models {
        for p in &providers {
            for m in &p.models {
                let full_id = format!("{}/{}", p.id, m.id);
                if !caller.allows(&full_id) || !seen.insert(m.id.clone()) {
                    continue;
                }
                out.push(CatalogModel {
                    id: m.id.clone(),
                    display_name: m.display_name().to_string(),
                    owned_by: p.id.clone(),
                    is_group: false,
                    context_window: m.context_window,
                    max_output_tokens: m.listed_max_output_tokens.or(m.max_output_tokens),
                    reasoning: m.reasoning,
                    reasoning_levels: efforts_of(m),
                    images: m.images,
                    tools: m.tools,
                    native_endpoints: native_endpoint_for(&p.protocol),
                });
            }
        }
    }

    // 4) 密钥别名（若配置了，确保客户端选择器里可见）
    if let Some(aliases) = caller.aliases() {
        for (alias, target) in aliases {
            if !seen.insert(alias.clone()) {
                continue;
            }
            out.push(CatalogModel {
                id: alias.clone(),
                display_name: alias.clone(),
                owned_by: target.split('/').next().unwrap_or("alias").to_string(),
                is_group: target.starts_with("group/"),
                context_window: None,
                max_output_tokens: None,
                reasoning: false,
                reasoning_levels: Vec::new(),
                images: false,
                tools: true,
                native_endpoints: Vec::new(),
            });
        }
    }

    // 5) 全局别名（仅展示当前调用方有权访问目标模型的别名）
    for (alias, target) in &cfg.gateway.aliases {
        if !caller.allows(target) || !seen.insert(alias.clone()) {
            continue;
        }
        out.push(CatalogModel {
            id: alias.clone(),
            display_name: alias.clone(),
            owned_by: target.split('/').next().unwrap_or("alias").to_string(),
            is_group: target.starts_with("group/"),
            context_window: None,
            max_output_tokens: None,
            reasoning: false,
            reasoning_levels: Vec::new(),
            images: false,
            tools: true,
            native_endpoints: Vec::new(),
        });
    }

    out
}

pub fn openai_model_json(m: &CatalogModel) -> Value {
    let supported: Vec<Value> = m.reasoning_levels.iter().map(|e| json!({ "effort": e })).collect();
    let mut obj = json!({
        "id": m.id,
        "object": "model",
        "created": 0,
        "owned_by": m.owned_by,
        "display_name": m.display_name,
        "reasoning": m.reasoning,
        "reasoning_levels": m.reasoning_levels,
        "supported_reasoning_levels": supported,
        "images": m.images,
        "tools": m.tools,
    });
    if let Some(ctx) = m.context_window {
        obj["context_window"] = json!(ctx);
    }
    if let Some(mo) = m.max_output_tokens {
        obj["max_output_tokens"] = json!(mo);
    }
    if !m.native_endpoints.is_empty() {
        obj["native_endpoints"] = json!(m.native_endpoints);
    }
    obj
}

pub fn openai_models_list(models: &[CatalogModel]) -> Value {
    json!({
        "object": "list",
        "data": models.iter().map(openai_model_json).collect::<Vec<_>>(),
    })
}

pub fn gemini_models_list(models: &[CatalogModel]) -> Value {
    let data: Vec<Value> = models
        .iter()
        .map(|m| {
            let mut obj = json!({
                "name": format!("models/{}", m.id),
                "displayName": m.display_name,
                "supportedGenerationMethods": ["generateContent", "streamGenerateContent", "countTokens"],
                "thinking": m.reasoning,
            });
            if let Some(ctx) = m.context_window {
                obj["inputTokenLimit"] = json!(ctx);
            }
            if let Some(mo) = m.max_output_tokens {
                obj["outputTokenLimit"] = json!(mo);
            }
            obj
        })
        .collect();
    json!({ "models": data })
}

pub fn ollama_version() -> Value {
    json!({ "version": env!("CARGO_PKG_VERSION") })
}

pub fn ollama_tags(models: &[CatalogModel]) -> Value {
    let data: Vec<Value> = models
        .iter()
        .map(|m| {
            json!({
                "name": m.id,
                "model": m.id,
                "modified_at": "1970-01-01T00:00:00Z",
                "size": 0,
                "digest": "",
                "details": {
                    "parent_model": "",
                    "format": "dajieguo",
                    "family": m.owned_by,
                    "parameter_size": "",
                    "quantization_level": ""
                }
            })
        })
        .collect();
    json!({ "models": data })
}

pub fn ollama_show(model: &CatalogModel) -> Value {
    let mut caps = vec!["completion"];
    if model.tools {
        caps.push("tools");
    }
    if model.images {
        caps.push("vision");
    }
    if model.reasoning {
        caps.push("thinking");
    }
    let ctx = model.context_window.unwrap_or(128_000);
    json!({
        "license": "",
        "modelfile": "",
        "parameters": "",
        "template": "",
        "details": {
            "parent_model": "",
            "format": "dajieguo",
            "family": model.owned_by,
            "parameter_size": "",
            "quantization_level": ""
        },
        "model_info": {
            "general.context_length": ctx,
        },
        "capabilities": caps,
    })
}
