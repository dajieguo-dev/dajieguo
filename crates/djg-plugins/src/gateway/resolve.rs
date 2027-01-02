//! 请求模型解析与候选排序：支持密钥别名、全局别名、路由组（含 8 种策略、健康冷却与速度 EMA）、
//! `provider/model` 显式引用与裸模型名跨服务商自动故障转移。

use djg_core::{Harness, ModelRef, ReasoningEffort};
use http::StatusCode;

use crate::config::ConfigStore;

use super::auth::CallerAuth;

/// 模型解析结果。
#[derive(Clone, Debug)]
pub struct ResolvedTarget {
    /// 经过别名展开与默认回退后的规范目标名（用于日志与鉴权审计）。
    pub canonical: String,
    /// 若命中路由组，则保存其 ID（用于粘性亲和记录）。
    pub group_id: Option<String>,
    /// 按优先级排好序的真实模型候选列表。
    pub candidates: Vec<(ModelRef, Option<ReasoningEffort>)>,
}

/// 模型解析错误。
#[derive(Clone, Debug)]
pub struct ResolveError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
}

impl ResolveError {
    pub fn not_found(message: String) -> Self {
        Self { status: StatusCode::NOT_FOUND, code: "model_not_found", message }
    }

    pub fn forbidden(message: String) -> Self {
        Self { status: StatusCode::FORBIDDEN, code: "permission_denied", message }
    }
}

/// 解析调用方请求的模型名，返回权限校验通过后的有序真实模型候选。
pub fn resolve_candidates(
    requested: &str,
    caller: &CallerAuth,
    estimated_input: u64,
    session_hint: Option<&str>,
    harness: &Harness,
    config: &ConfigStore,
) -> Result<ResolvedTarget, ResolveError> {
    let cfg = config.get();
    let mut target = requested.trim().to_string();

    // 1) 多跳别名展开（最多 8 跳；密钥级别名优先于全局别名；检测循环引用）
    let mut visited = vec![target.to_ascii_lowercase()];
    for _ in 0..8 {
        let next =
            caller.aliases().and_then(|a| find_alias(a, &target)).or_else(|| find_alias(&cfg.gateway.aliases, &target));
        let Some(mapped) = next else {
            break;
        };
        let norm = mapped.trim().to_ascii_lowercase();
        if visited.iter().any(|v| v == &norm) {
            return Err(ResolveError {
                status: StatusCode::BAD_REQUEST,
                code: "invalid_alias_cycle",
                message: ::djg_l10n::t!("模型别名存在循环引用：「{target}」→「{mapped}」。"; target: target, mapped: mapped),
            });
        }
        visited.push(norm);
        target = mapped.trim().to_string();
    }
    if caller
        .aliases()
        .and_then(|a| find_alias(a, &target))
        .or_else(|| find_alias(&cfg.gateway.aliases, &target))
        .is_some()
    {
        return Err(ResolveError {
            status: StatusCode::BAD_REQUEST,
            code: "invalid_alias_cycle",
            message: ::djg_l10n::t!("模型别名嵌套层级过深（超过 8 层）：「{target}」。"; target: target),
        });
    }

    // 2) 空 / default / auto 回退到网关默认模型、应用默认模型或首个可用模型
    if target.is_empty() || target.eq_ignore_ascii_case("default") || target.eq_ignore_ascii_case("auto") {
        let fallback = cfg
            .gateway
            .default_model
            .clone()
            .or_else(|| match (cfg.defaults.provider.as_deref(), cfg.defaults.model.as_deref()) {
                (Some(p), Some(m)) if !p.is_empty() && !m.is_empty() => Some(ModelRef::new(p, m)),
                _ => None,
            })
            .or_else(|| harness.fallback_model())
            .ok_or_else(|| {
                ResolveError::not_found(
                    ::djg_l10n::t!("尚未配置任何可用模型，请先在「设置 → 模型服务」中添加。").to_string(),
                )
            })?;
        target = fallback.label();
    }

    // 3) 路由组：`group/<id>` 或直接按已启用路由组的 ID / 名称（忽略大小写）匹配
    let group_match = if let Some(gid) = target.strip_prefix("group/") {
        cfg.routing_groups.iter().find(|g| g.enabled && g.id == gid)
    } else {
        cfg.routing_groups
            .iter()
            .find(|g| g.enabled && (g.id.eq_ignore_ascii_case(&target) || g.name.eq_ignore_ascii_case(&target)))
    };
    if let Some(group) = group_match {
        let canonical = format!("group/{}", group.id);
        if !caller.allows(&canonical) {
            return Err(ResolveError::forbidden(
                ::djg_l10n::t!("当前网关密钥无权访问路由组「{name}」。"; name: group.name),
            ));
        }
        let mref = ModelRef::new(djg_core::routing_group::GROUP_PROVIDER, group.id.clone());
        let candidates = harness.group_candidates_for_input(session_hint, &mref, estimated_input);
        let candidates: Vec<(ModelRef, Option<ReasoningEffort>)> =
            candidates.into_iter().filter(|(m, _)| harness.provider(&m.provider).is_some()).collect();
        if candidates.is_empty() {
            return Err(ResolveError::not_found(
                ::djg_l10n::t!("路由组「{name}」没有可用的模型成员。"; name: group.name),
            ));
        }
        return Ok(ResolvedTarget { canonical, group_id: Some(group.id.clone()), candidates });
    }
    if target.starts_with("group/") {
        return Err(ResolveError::not_found(::djg_l10n::t!("找不到路由组「{target}」。"; target: target)));
    }

    // 4) 显式 `provider/model`（若另一个服务商完整声明了带 `/` 的原始模型 ID 且目标服务商未声明 `model_id`，则交由第 5 步匹配）
    let providers = harness.providers();
    if let Some((provider_id, model_id)) = target.split_once('/')
        && !provider_id.is_empty()
        && !model_id.is_empty()
        && let Some(target_provider) = providers.iter().find(|p| p.id == provider_id)
    {
        let exact_model_elsewhere = !target_provider.models.iter().any(|m| m.id == model_id)
            && providers.iter().any(|p| p.models.iter().any(|m| m.id == target));
        if !exact_model_elsewhere {
            let canonical = format!("{provider_id}/{model_id}");
            if !caller.allows(&canonical) {
                return Err(ResolveError::forbidden(
                    ::djg_l10n::t!("当前网关密钥无权访问模型「{canonical}」。"; canonical: canonical),
                ));
            }
            return Ok(ResolvedTarget {
                canonical,
                group_id: None,
                candidates: vec![(ModelRef::new(provider_id, model_id), None)],
            });
        }
    }

    // 5) 裸模型名（或带 `/` 的上游原始模型名如 `anthropic/claude-3.5-sonnet`）：收集所有包含它的服务商
    let mut matched: Vec<ModelRef> = Vec::new();
    let mut forbidden_any = false;
    for p in &providers {
        if let Some(info) = p.models.iter().find(|m| m.id == target) {
            let label = format!("{}/{}", p.id, info.id);
            if caller.allows(&label) {
                matched.push(ModelRef::new(&p.id, &info.id));
            } else {
                forbidden_any = true;
            }
        }
    }
    if matched.is_empty() {
        if forbidden_any {
            return Err(ResolveError::forbidden(
                ::djg_l10n::t!("当前网关密钥无权访问模型「{target}」。"; target: target),
            ));
        }
        return Err(ResolveError::not_found(::djg_l10n::t!("找不到模型「{target}」。"; target: target)));
    }

    // 健康成员优先，其余保持配置顺序
    let health = harness.health();
    let (healthy, resting): (Vec<ModelRef>, Vec<ModelRef>) =
        matched.into_iter().partition(|m| !health.is_resting(&m.label()));
    let mut ordered = healthy;
    ordered.extend(resting);

    let canonical = ordered[0].label();
    Ok(ResolvedTarget { canonical, group_id: None, candidates: ordered.into_iter().map(|m| (m, None)).collect() })
}

fn find_alias<'a>(aliases: &'a indexmap::IndexMap<String, String>, key: &str) -> Option<&'a str> {
    aliases
        .get(key)
        .or_else(|| aliases.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v))
        .map(String::as_str)
        .filter(|v| !v.trim().is_empty())
}
