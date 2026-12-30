//! 路由组、调度策略、健康冷却与速度跟踪（借鉴 magpie `internal/routes`、`internal/provider/group.go` 与 `internal/gateway`）。
//!
//! 路由组是用户当作一个模型来选的虚拟模型（`group/<id>`），背后可以挂多个真实模型甚至嵌套的路由组，
//! 支持多种确定性的调度策略（智能、顺序、轮询、加权平滑轮询、最少使用、最快、最便宜、最小窗口）
//! 以及运行时的健康冷却（Rest 阶梯）、首字延迟与生成速度 EMA、会话提示词缓存亲和。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::llm::{ModelRef, ReasoningEffort};

/// 路由组虚拟模型的服务商前缀：`group/<id>`。
pub const GROUP_PROVIDER: &str = "group";
/// 嵌套路由组最大展开深度。
pub const MAX_GROUP_DEPTH: usize = 4;
/// 速度 EMA 半衰期（20 分钟）。
pub const SPEED_HALF_LIFE: Duration = Duration::from_secs(20 * 60);
/// 速度采样过期时间（1 小时）。
pub const SPEED_STALE: Duration = Duration::from_secs(60 * 60);
/// 提示词缓存亲和默认过期时间（5 分钟）。
pub const AFFINITY_TTL: Duration = Duration::from_secs(5 * 60);
/// 会话级提示词缓存亲和过期时间（1 小时，用于 `AffinityMode::Session` 与多 API Key 会话粘性）。
pub const SESSION_AFFINITY_TTL: Duration = Duration::from_secs(60 * 60);
/// 冷却阶梯（参考 magpie `rest_probe.go`：1m → 2m → 5m → 10m → 30m）。
const COOLDOWN_LADDER_SECS: [u64; 5] = [60, 120, 300, 600, 1800];

/// 路由组的调度策略。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteStrategy {
    /// 智能：优先健康且用得少、未冷却、速度稳定的成员，平局保持原序以保提示词缓存。
    #[default]
    Smart,
    /// 顺序：严格按列表顺序使用第一个健康成员。
    Ordered,
    /// 轮询：每次切换下一个成员。
    Rotate,
    /// 平滑加权轮询（NGINX WRR）。
    Weighted,
    /// 最少使用：优先已用请求数最少的成员。
    LeastUsed,
    /// 最快：按 TTFT + 200*1000/TPS 估时排序（10% 分档，每 5 次探测一个未测成员）。
    Fastest,
    /// 最便宜：按估算价格从低到高排序。
    Cheapest,
    /// 最小窗口：优先能装下当前请求的最小上下文窗口模型（省钱省算力）。
    SmallFirst,
}

impl RouteStrategy {
    pub const ALL: [RouteStrategy; 8] = [
        Self::Smart,
        Self::Ordered,
        Self::Rotate,
        Self::Weighted,
        Self::LeastUsed,
        Self::Fastest,
        Self::Cheapest,
        Self::SmallFirst,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Smart => ::djg_l10n::t!("智能"),
            Self::Ordered => ::djg_l10n::t!("顺序"),
            Self::Rotate => ::djg_l10n::t!("轮询"),
            Self::Weighted => ::djg_l10n::t!("加权"),
            Self::LeastUsed => ::djg_l10n::t!("最少使用"),
            Self::Fastest => ::djg_l10n::t!("最快"),
            Self::Cheapest => ::djg_l10n::t!("最便宜"),
            Self::SmallFirst => ::djg_l10n::t!("小窗口优先"),
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Smart => ::djg_l10n::t!("优先健康且额度宽裕的成员，平局保持原序以复用缓存"),
            Self::Ordered => ::djg_l10n::t!("严格按成员顺序使用第一个可用模型"),
            Self::Rotate => ::djg_l10n::t!("每次请求轮换到下一个成员"),
            Self::Weighted => ::djg_l10n::t!("按权重做平滑加权轮询"),
            Self::LeastUsed => ::djg_l10n::t!("优先使用累计调用最少的成员"),
            Self::Fastest => ::djg_l10n::t!("按实测首字延迟和输出速度动态排序，并定期探测新成员"),
            Self::Cheapest => ::djg_l10n::t!("优先使用单价更低的模型"),
            Self::SmallFirst => ::djg_l10n::t!("优先选择能放下当前上下文的最小窗口模型"),
        }
    }
}

/// 提示词缓存亲和模式。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AffinityMode {
    /// 自动：缓存未冷且成员健康时留在同一成员。
    #[default]
    Auto,
    /// 会话级：整个会话尽量粘在同一个成员上。
    Session,
    /// 单轮级：仅在一轮工具调用循环内粘在同一个成员。
    Turn,
    /// 关闭：每次都重新按策略选。
    Off,
    /// 严格：只要成员没被禁用就一直用它。
    Strict,
}

impl AffinityMode {
    pub const ALL: [AffinityMode; 5] = [Self::Auto, Self::Session, Self::Turn, Self::Off, Self::Strict];

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => ::djg_l10n::t!("自动"),
            Self::Session => ::djg_l10n::t!("会话粘性"),
            Self::Turn => ::djg_l10n::t!("单轮粘性"),
            Self::Off => ::djg_l10n::t!("关闭"),
            Self::Strict => ::djg_l10n::t!("严格粘性"),
        }
    }

    /// 该亲和模式使用的过期时长。
    pub fn ttl(self) -> Duration {
        match self {
            Self::Session | Self::Strict => SESSION_AFFINITY_TTL,
            _ => AFFINITY_TTL,
        }
    }
}

/// 路由组中的一个成员。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupMember {
    /// `provider/model` 或嵌套路由组 `group/<id>`。
    pub model: String,
    /// 可选：覆盖成员的思考强度。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<ReasoningEffort>,
    /// 权重（用于 [`RouteStrategy::Weighted`]，默认 1）。
    pub weight: u32,
    /// 是否暂时禁用该成员。
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub off: bool,
}

impl Default for GroupMember {
    fn default() -> Self {
        Self { model: String::new(), effort: None, weight: 1, off: false }
    }
}

impl GroupMember {
    pub fn new(model: impl Into<String>) -> Self {
        Self { model: model.into(), effort: None, weight: 1, off: false }
    }

    /// 解析为 `ModelRef`（要求形如 `provider/model`）。
    pub fn model_ref(&self) -> Option<ModelRef> {
        let (provider, model) = self.model.split_once('/')?;
        if provider.is_empty() || model.is_empty() {
            return None;
        }
        Some(ModelRef::new(provider, model))
    }
}

/// 一个路由组定义（在 `config/models.toml` 的 `[[routing_groups]]` 中保存，旧版在 `config.toml`）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoutingGroup {
    /// 唯一标识（不包含 `group/` 前缀），例如 `daily-coding`。
    pub id: String,
    /// 展示名，例如 `日常编码组`。
    pub name: String,
    /// 可选说明。
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
    pub strategy: RouteStrategy,
    pub affinity: AffinityMode,
    /// 是否启用该路由组。
    pub enabled: bool,
    /// 成员列表。
    pub members: Vec<GroupMember>,
}

impl Default for RoutingGroup {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            description: String::new(),
            strategy: RouteStrategy::Smart,
            affinity: AffinityMode::Auto,
            enabled: true,
            members: Vec::new(),
        }
    }
}

impl RoutingGroup {
    /// 作为虚拟模型引用：`group/<id>`。
    pub fn as_model_ref(&self) -> ModelRef {
        ModelRef::new(GROUP_PROVIDER, self.id.clone())
    }
}

/// 判断一个 `ModelRef` 是否指向路由组。
pub fn is_group_ref(model: &ModelRef) -> bool {
    model.provider == GROUP_PROVIDER
}

/// 校验路由组配置（重名、空 ID、循环嵌套、空成员等）。
pub fn validate_groups(groups: &[RoutingGroup]) -> Vec<String> {
    let mut errors = Vec::new();
    let mut ids = HashSet::new();
    let map: HashMap<&str, &RoutingGroup> = groups.iter().map(|g| (g.id.as_str(), g)).collect();

    for group in groups {
        let id = group.id.trim();
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
            errors.push(::djg_l10n::t!("路由组 ID「{id}」无效，只能包含字母、数字、-、_、.。"; id: id));
            continue;
        }
        if !ids.insert(id) {
            errors.push(::djg_l10n::t!("路由组 ID「{id}」重复。"; id: id));
        }
        if group.members.is_empty() {
            errors.push(::djg_l10n::t!("路由组「{name}」还没有添加成员。"; name: group.name));
        }
        let mut stack = vec![id];
        if has_cycle(id, &map, &mut stack, 0) {
            errors.push(::djg_l10n::t!("路由组「{name}」存在循环嵌套。"; name: group.name));
        }
    }
    errors
}

fn has_cycle<'a>(
    id: &'a str,
    map: &HashMap<&'a str, &'a RoutingGroup>,
    stack: &mut Vec<&'a str>,
    depth: usize,
) -> bool {
    // 与 expand_inner 的深度口径一致：超过展开深度的成员本就不展开，不能当成循环误报；
    // 真正的环由下面 stack.contains 判定。
    if depth > MAX_GROUP_DEPTH {
        return false;
    }
    let Some(group) = map.get(id) else { return false };
    for member in &group.members {
        if let Some(sub_id) = member.model.strip_prefix("group/") {
            if stack.contains(&sub_id) {
                return true;
            }
            stack.push(sub_id);
            if has_cycle(sub_id, map, stack, depth + 1) {
                return true;
            }
            stack.pop();
        }
    }
    false
}

/// 展开嵌套的路由组，返回去重后的真实模型成员列表（跳过禁用成员与环）。
pub fn expand_group(group_id: &str, groups: &[RoutingGroup]) -> Vec<(ModelRef, Option<ReasoningEffort>, u32)> {
    let map: HashMap<&str, &RoutingGroup> = groups.iter().map(|g| (g.id.as_str(), g)).collect();
    let mut out = Vec::new();
    let mut seen_models = HashSet::new();
    let mut visiting = HashSet::new();
    expand_inner(group_id, &map, &mut visiting, &mut seen_models, &mut out, 0);
    out
}

fn expand_inner<'a>(
    id: &'a str,
    map: &HashMap<&'a str, &'a RoutingGroup>,
    visiting: &mut HashSet<&'a str>,
    seen_models: &mut HashSet<String>,
    out: &mut Vec<(ModelRef, Option<ReasoningEffort>, u32)>,
    depth: usize,
) {
    if depth > MAX_GROUP_DEPTH || !visiting.insert(id) {
        return;
    }
    if let Some(group) = map.get(id)
        && group.enabled
    {
        for member in &group.members {
            if member.off {
                continue;
            }
            if let Some(sub_id) = member.model.strip_prefix("group/") {
                expand_inner(sub_id, map, visiting, seen_models, out, depth + 1);
            } else if let Some(mref) = member.model_ref() {
                let key = mref.label();
                if seen_models.insert(key) {
                    out.push((mref, member.effort, member.weight.max(1)));
                }
            }
        }
    }
    visiting.remove(id);
}

/// 参与排序的候选座位（纯数据，便于独立测试）。
#[derive(Clone, Debug)]
pub struct Seat {
    pub key: String,
    /// 权重（默认 1）。
    pub weight: u32,
    /// 是否处于冷却期。
    pub resting: bool,
    /// 累计调用次数（用于 LeastUsed）。
    pub usage_count: u64,
    /// 已估价时的每百万 token 单价（越低越便宜）。
    pub price: Option<f64>,
    /// 上下文窗口大小。
    pub context_window: Option<u64>,
    /// 实测首字延迟（毫秒）。
    pub ttft_ms: Option<f64>,
    /// 实测生成速度（token/s）。
    pub tps: Option<f64>,
}

impl Seat {
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            weight: 1,
            resting: false,
            usage_count: 0,
            price: None,
            context_window: None,
            ttft_ms: None,
            tps: None,
        }
    }

    /// 参考 magpie `fastest.go`：估算生成 200 token 的总耗时（毫秒）。
    pub fn estimated_ms(&self) -> Option<f64> {
        let ttft = self.ttft_ms?;
        let tps = self.tps.filter(|&v| v > 0.1)?;
        Some(ttft + 200.0 * 1000.0 / tps)
    }
}

/// 池子的轮询与平滑加权状态。
#[derive(Default)]
struct PoolState {
    rotate_cursor: usize,
    /// 成员 key → 当前平滑加权值。
    current_weights: HashMap<String, i64>,
    /// Fastest 探测计数。
    fastest_ticks: u64,
}

/// 按策略计算候选座位的排列索引。冷却中的座位总是排在健康座位之后。
pub fn order_seats(pool_id: &str, strategy: RouteStrategy, seats: &[Seat], health: Option<&ModelHealth>) -> Vec<usize> {
    if seats.len() <= 1 {
        return (0..seats.len()).collect();
    }

    let mut healthy: Vec<usize> = seats.iter().enumerate().filter(|(_, s)| !s.resting).map(|(i, _)| i).collect();
    let resting: Vec<usize> = seats.iter().enumerate().filter(|(_, s)| s.resting).map(|(i, _)| i).collect();

    if healthy.len() > 1 {
        match strategy {
            RouteStrategy::Ordered => {}
            RouteStrategy::Smart => {
                // 健康座位按调用次数低优先级排序，平局维持原序保缓存
                healthy.sort_by_key(|&i| (seats[i].usage_count / 8, i));
            }
            RouteStrategy::Rotate => {
                let len = healthy.len();
                let start = health.map_or(0, |h| h.next_rotate(pool_id, len));
                healthy.rotate_left(start % len);
            }
            RouteStrategy::Weighted => {
                if let Some(pick) = health.and_then(|h| h.next_weighted(pool_id, seats, &healthy))
                    && let Some(pos) = healthy.iter().position(|&i| i == pick)
                {
                    let chosen = healthy.remove(pos);
                    healthy.insert(0, chosen);
                }
            }
            RouteStrategy::LeastUsed => {
                healthy.sort_by_key(|&i| (seats[i].usage_count, i));
            }
            RouteStrategy::Fastest => {
                let probe = health.is_some_and(|h| h.should_probe_fastest(pool_id));
                // 按 1.1 倍对数分桶保持传递性与严格弱序，避免 10% 容差环触发 driftsort panic。
                let log_base = 1.1_f64.ln();
                let bucket = |ms: f64| -> i64 {
                    if !ms.is_finite() || ms <= 0.0 { i64::MIN } else { (ms.ln() / log_base).floor() as i64 }
                };
                healthy.sort_by_key(|&i| match seats[i].estimated_ms() {
                    Some(v) => (u8::from(probe), bucket(v), i),
                    None => (u8::from(!probe), 0i64, i),
                });
            }
            RouteStrategy::Cheapest => {
                healthy.sort_by(|&a, &b| match (seats[a].price, seats[b].price) {
                    (Some(pa), Some(pb)) => pa.total_cmp(&pb).then_with(|| a.cmp(&b)),
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => a.cmp(&b),
                });
            }
            RouteStrategy::SmallFirst => {
                healthy.sort_by_key(|&i| (seats[i].context_window.unwrap_or(u64::MAX), i));
            }
        }
    }

    healthy.extend(resting);
    healthy
}

/// 判断 HTTP 状态码是否适合在路由组/多 Key 间自动重试/故障转移。
/// 参考 magpie `retry_rules.go`：401/402/403/413/451 等明确拒绝不盲目重试。
pub fn status_may_retry(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504 | 522 | 524)
}

#[derive(Clone, Debug)]
struct RestEntry {
    until: Instant,
    level: usize,
    reason: String,
}

/// 速度 EMA 采样。
#[derive(Clone, Debug)]
pub struct SpeedSnapshot {
    pub ttft_ms: f64,
    pub tps: f64,
    pub updated_at: Instant,
}

/// 亲和记录。
#[derive(Clone, Debug)]
struct AffinityEntry {
    model: String,
    updated_at: Instant,
}

/// 运行态的模型健康、速度统计、轮询状态与缓存亲和跟踪器。
#[derive(Default)]
pub struct ModelHealth {
    inner: Mutex<HealthInner>,
}

#[derive(Default)]
struct HealthInner {
    rests: HashMap<String, RestEntry>,
    speeds: HashMap<String, SpeedSnapshot>,
    usage_counts: HashMap<String, u64>,
    pools: HashMap<String, PoolState>,
    affinities: HashMap<String, AffinityEntry>,
}

impl ModelHealth {
    pub fn new() -> Self {
        Self::default()
    }

    /// 标记某个模型或 Key（例如 `provider/model` 或 `provider#key_id`）进入冷却。
    pub fn mark_failed(&self, key: &str, reason: impl Into<String>) {
        let mut inner = self.inner.lock();
        let level = inner.rests.get(key).map_or(0, |r| (r.level + 1).min(COOLDOWN_LADDER_SECS.len() - 1));
        let secs = COOLDOWN_LADDER_SECS[level];
        inner.rests.insert(
            key.to_string(),
            RestEntry { until: Instant::now() + Duration::from_secs(secs), level, reason: reason.into() },
        );
    }

    /// 请求成功后立即解除冷却并累加调用次数。
    pub fn mark_success(&self, key: &str) {
        let mut inner = self.inner.lock();
        inner.rests.remove(key);
        *inner.usage_counts.entry(key.to_string()).or_insert(0) += 1;
    }

    /// 是否仍在冷却期；返回剩余秒数和原因。
    pub fn rest_info(&self, key: &str) -> Option<(u64, String)> {
        let mut inner = self.inner.lock();
        let entry = inner.rests.get(key)?;
        let now = Instant::now();
        if now >= entry.until {
            inner.rests.remove(key);
            return None;
        }
        Some(((entry.until - now).as_secs().max(1), entry.reason.clone()))
    }

    pub fn is_resting(&self, key: &str) -> bool {
        self.rest_info(key).is_some()
    }

    /// 更新 TTFT（毫秒）与 TPS（token/s）的指数滑动平均。
    pub fn record_speed(&self, key: &str, ttft_ms: f64, tps: f64) {
        if !ttft_ms.is_finite() || ttft_ms < 0.0 || !tps.is_finite() || tps <= 0.0 {
            return;
        }
        let now = Instant::now();
        let mut inner = self.inner.lock();
        match inner.speeds.get_mut(key) {
            Some(prev) if now.saturating_duration_since(prev.updated_at) < SPEED_STALE => {
                let dt = now.saturating_duration_since(prev.updated_at).as_secs_f64();
                let alpha = 1.0 - (-dt / SPEED_HALF_LIFE.as_secs_f64()).exp2();
                let alpha = alpha.clamp(0.15, 0.85);
                prev.ttft_ms = prev.ttft_ms * (1.0 - alpha) + ttft_ms * alpha;
                prev.tps = prev.tps * (1.0 - alpha) + tps * alpha;
                prev.updated_at = now;
            }
            _ => {
                inner.speeds.insert(key.to_string(), SpeedSnapshot { ttft_ms, tps, updated_at: now });
            }
        }
    }

    pub fn speed(&self, key: &str) -> Option<SpeedSnapshot> {
        let inner = self.inner.lock();
        let snap = inner.speeds.get(key)?;
        if Instant::now().saturating_duration_since(snap.updated_at) > SPEED_STALE {
            return None;
        }
        Some(snap.clone())
    }

    pub fn usage_count(&self, key: &str) -> u64 {
        self.inner.lock().usage_counts.get(key).copied().unwrap_or(0)
    }

    /// 记住某个会话或路由组最近使用的成员（用于提示词缓存亲和）。
    pub fn stick(&self, affinity_key: &str, model: &str) {
        let mut inner = self.inner.lock();
        inner
            .affinities
            .insert(affinity_key.to_string(), AffinityEntry { model: model.to_string(), updated_at: Instant::now() });
    }

    /// 获取未过期的亲和成员。
    pub fn stuck(&self, affinity_key: &str, ttl: Duration) -> Option<String> {
        let mut inner = self.inner.lock();
        let entry = inner.affinities.get(affinity_key)?;
        if Instant::now().saturating_duration_since(entry.updated_at) > ttl {
            inner.affinities.remove(affinity_key);
            return None;
        }
        Some(entry.model.clone())
    }

    /// 手动解除某个成员的冷却。
    pub fn clear_rest(&self, key: &str) {
        self.inner.lock().rests.remove(key);
    }

    /// 手动解除全部冷却。
    pub fn clear_all_rests(&self) {
        self.inner.lock().rests.clear();
    }

    /// 当前处于冷却中的所有键及其 `(剩余秒数, 原因)`。
    pub fn active_rests(&self) -> Vec<(String, u64, String)> {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        inner.rests.retain(|_, entry| now < entry.until);
        let mut list: Vec<(String, u64, String)> =
            inner.rests.iter().map(|(k, v)| (k.clone(), (v.until - now).as_secs().max(1), v.reason.clone())).collect();
        list.sort_by(|a, b| a.0.cmp(&b.0));
        list
    }

    fn next_rotate(&self, pool_id: &str, len: usize) -> usize {
        let mut inner = self.inner.lock();
        let state = inner.pools.entry(pool_id.to_string()).or_default();
        let idx = state.rotate_cursor % len.max(1);
        state.rotate_cursor = state.rotate_cursor.wrapping_add(1);
        idx
    }

    /// NGINX 平滑加权轮询。
    fn next_weighted(&self, pool_id: &str, seats: &[Seat], healthy: &[usize]) -> Option<usize> {
        if healthy.is_empty() {
            return None;
        }
        let mut inner = self.inner.lock();
        let state = inner.pools.entry(pool_id.to_string()).or_default();
        let mut total: i64 = 0;
        let mut best_idx = healthy[0];
        let mut best_weight = i64::MIN;
        for &i in healthy {
            let w = i64::from(seats[i].weight.max(1));
            total += w;
            let cw = state.current_weights.entry(seats[i].key.clone()).or_insert(0);
            *cw += w;
            if *cw > best_weight {
                best_weight = *cw;
                best_idx = i;
            }
        }
        if let Some(cw) = state.current_weights.get_mut(&seats[best_idx].key) {
            *cw -= total;
        }
        Some(best_idx)
    }

    fn should_probe_fastest(&self, pool_id: &str) -> bool {
        let mut inner = self.inner.lock();
        let state = inner.pools.entry(pool_id.to_string()).or_default();
        state.fastest_ticks = state.fastest_ticks.wrapping_add(1);
        state.fastest_ticks.is_multiple_of(5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 冷却阶梯与恢复正常生效() {
        let health = ModelHealth::new();
        health.mark_failed("a/m1", "429");
        let (secs1, _) = health.rest_info("a/m1").unwrap();
        assert!(secs1 <= 60);

        health.mark_failed("a/m1", "429");
        let (secs2, _) = health.rest_info("a/m1").unwrap();
        assert!(secs2 > 60 && secs2 <= 120);

        health.mark_success("a/m1");
        assert!(health.rest_info("a/m1").is_none());
        assert_eq!(health.usage_count("a/m1"), 1);
    }

    #[test]
    fn 平滑加权轮询按比例分配() {
        let health = ModelHealth::new();
        let mut a = Seat::new("a");
        a.weight = 3;
        let mut b = Seat::new("b");
        b.weight = 1;
        let seats = vec![a, b];

        let mut counts = [0usize; 2];
        for _ in 0..8 {
            let order = order_seats("p", RouteStrategy::Weighted, &seats, Some(&health));
            counts[order[0]] += 1;
        }
        assert_eq!(counts, [6, 2]);
    }

    #[test]
    fn 冷却座位永远排在健康座位后面() {
        let mut a = Seat::new("a");
        a.resting = true;
        let b = Seat::new("b");
        let order = order_seats("p", RouteStrategy::Ordered, &[a, b], None);
        assert_eq!(order, vec![1, 0]);
    }

    #[test]
    fn 嵌套路由组展开并检测循环() {
        let g1 = RoutingGroup {
            id: "outer".into(),
            name: "Outer".into(),
            members: vec![GroupMember::new("group/inner"), GroupMember::new("openai/gpt-4o")],
            ..Default::default()
        };
        let g2 = RoutingGroup {
            id: "inner".into(),
            name: "Inner".into(),
            members: vec![GroupMember::new("anthropic/claude-sonnet-4")],
            ..Default::default()
        };
        assert!(validate_groups(&[g1.clone(), g2.clone()]).is_empty());
        let expanded = expand_group("outer", &[g1, g2]);
        assert_eq!(expanded.len(), 2);
        assert_eq!(expanded[0].0.label(), "anthropic/claude-sonnet-4");
        assert_eq!(expanded[1].0.label(), "openai/gpt-4o");

        let c1 = RoutingGroup {
            id: "a".into(),
            name: "A".into(),
            members: vec![GroupMember::new("group/b")],
            ..Default::default()
        };
        let c2 = RoutingGroup {
            id: "b".into(),
            name: "B".into(),
            members: vec![GroupMember::new("group/a")],
            ..Default::default()
        };
        assert!(!validate_groups(&[c1, c2]).is_empty());
    }

    #[test]
    fn 最快策略按实测耗时排序且冷却忽略() {
        let mut slow = Seat::new("slow");
        slow.ttft_ms = Some(1200.0);
        slow.tps = Some(20.0);
        let mut fast = Seat::new("fast");
        fast.ttft_ms = Some(300.0);
        fast.tps = Some(100.0);
        let order = order_seats("p", RouteStrategy::Fastest, &[slow, fast], None);
        assert_eq!(order, vec![1, 0]);
    }

    #[test]
    fn 最便宜_最少使用_小窗口优先_与全部解除冷却() {
        let mut expensive = Seat::new("expensive");
        expensive.price = Some(10.0);
        expensive.usage_count = 5;
        expensive.context_window = Some(1_000_000);

        let mut cheap = Seat::new("cheap");
        cheap.price = Some(1.0);
        cheap.usage_count = 2;
        cheap.context_window = Some(32_000);

        assert_eq!(order_seats("p", RouteStrategy::Cheapest, &[expensive.clone(), cheap.clone()], None), vec![1, 0]);
        assert_eq!(order_seats("p", RouteStrategy::LeastUsed, &[expensive.clone(), cheap.clone()], None), vec![1, 0]);
        assert_eq!(order_seats("p", RouteStrategy::SmallFirst, &[expensive, cheap], None), vec![1, 0]);

        let health = ModelHealth::new();
        health.mark_failed("a/m1", "429");
        health.mark_failed("b/m2", "500");
        assert_eq!(health.active_rests().len(), 2);
        health.clear_all_rests();
        assert!(health.active_rests().is_empty());
    }
}
