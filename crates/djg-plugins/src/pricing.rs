//! 大模型 API 自动价格库：数据源用 models.dev（开源模型数据库，`https://models.dev/api.json`），
//! 匹配算法借鉴 magpie（MIT，`yetone/magpie` 的 `SameModel` 与 `catalog/pricelike.go` 思路）：
//!
//! 1. 先按用户配置的 provider id 或 `base_url` 主机名找到 models.dev 对应服务商，在该服务商内做精确 / 归一化匹配；
//! 2. 找不到时跨原厂目录匹配：去掉厂商前缀、Bedrock 地域前缀、渠道标签、`[窗口]` 标记、`:variant`、快照日期和常见
//!    中继后缀（如 `-thinking`、`-cc`、渠道词前缀）后命中已知价格的模型，视为高置信匹配；
//! 3. 同系列前缀 / 相邻版本猜测（`longestBefore` / `nearestKin`）只作为建议展示或填入编辑框，由用户一键确认，
//!    不直接写进账本计价，避免给未发布的新版本模型套错价格。
//!
//! 账本计价优先级：用户在 `billing.prices` 里手动设置的价格最高，其次是 `billing.mappings` 里手动关联的价格库参考条目，
//! 都没有时才用本模块的高置信自动价。
//! 数据默认用打进程序的内置快照（离线可用）；桌面端启动后每 20 小时后台拉一次最新 `models.dev/api.json`
//! 缓存到数据目录，解析与索引重建都在后台线程完成，不阻塞主线程。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use regex::Regex;
use serde::Deserialize;

use crate::billing::ModelRate;

/// models.dev 的计价币种都是美元（即使人民币计价的厂商，models.dev 存的也是折算后的美元，见 magpie `yuan.go`）。
const PRICE_CURRENCY: &str = "USD";
const BUNDLED: &str = include_str!("../assets/model_prices_modelsdev.json");
const REFRESH_AFTER: Duration = Duration::from_secs(20 * 3600);

/// 原厂优先顺序（对应 magpie `makerCatalogs` 的常见模型厂商，过滤掉 models.dev 的 `*-plan` 订阅套餐）。
const MAKER_ORDER: [&str; 20] = [
    "openai",
    "anthropic",
    "google",
    "deepseek",
    "xai",
    "mistral",
    "groq",
    "cohere",
    "moonshotai",
    "moonshotai-cn",
    "alibaba",
    "zai",
    "zhipuai",
    "minimax",
    "minimax-cn",
    "meta",
    "nvidia",
    "amazon-bedrock",
    "azure",
    "openrouter",
];

#[derive(Clone, Copy, Debug, PartialEq)]
struct Cost4 {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
}

impl Cost4 {
    fn all_zero(self) -> bool {
        self.input == 0.0 && self.output == 0.0
    }

    fn to_micros(self) -> [u64; 4] {
        [self.input, self.cache_read, self.cache_write, self.output].map(|v| (v.max(0.0) * 1_000_000.0).round() as u64)
    }
}

type RawSnapshot = HashMap<String, (String, String, HashMap<String, [f64; 4]>)>;

#[derive(Deserialize)]
struct LiveProvider {
    name: Option<String>,
    api: Option<String>,
    #[serde(default)]
    models: HashMap<String, LiveModel>,
}

#[derive(Deserialize)]
struct LiveModel {
    cost: Option<LiveCost>,
}

#[derive(Deserialize)]
struct LiveCost {
    input: Option<f64>,
    output: Option<f64>,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
}

struct ProviderSection {
    name: String,
    models: HashMap<String, Cost4>,
    sorted_keys: Vec<String>,
}

/// 手动匹配时从价格库里挑的一条参考价格。
#[derive(Clone, Debug)]
pub struct CatalogPrice {
    pub source: String,
    pub provider_id: String,
    pub provider_name: String,
    pub model_id: String,
    pub rate: ModelRate,
}

struct MadeEntry {
    bare_id: String,
    source: String,
    cost: Cost4,
}

struct CatalogIndex {
    providers: HashMap<String, ProviderSection>,
    by_host: HashMap<String, Vec<String>>,
    made: Vec<MadeEntry>,
    by_id: HashMap<String, usize>,
    by_same: HashMap<String, usize>,
}

impl CatalogIndex {
    fn from_raw(raw: &RawSnapshot) -> Self {
        let mut providers = HashMap::with_capacity(raw.len());
        let mut by_host: HashMap<String, Vec<String>> = HashMap::new();
        for (key, (name, host, models)) in raw {
            let map: HashMap<String, Cost4> = models
                .iter()
                .map(|(k, a)| (k.clone(), Cost4 { input: a[0], output: a[1], cache_read: a[2], cache_write: a[3] }))
                .collect();
            let mut keys: Vec<String> = map.keys().cloned().collect();
            keys.sort();
            let host_l = host.to_lowercase();
            if !host_l.is_empty() {
                by_host.entry(host_l).or_default().push(key.clone());
            }
            providers.insert(key.clone(), ProviderSection { name: name.clone(), models: map, sorted_keys: keys });
        }
        for list in by_host.values_mut() {
            list.sort();
        }

        // 跨原厂匹配池：按 MAKER_ORDER 顺序收录非零价格的模型，按 SameModel 去重（先到先得），再按 id 排序。
        let mut made: Vec<MadeEntry> = Vec::new();
        let mut seen_same = HashSet::new();
        for key in MAKER_ORDER {
            let Some(sec) = providers.get(key) else { continue };
            for mid in &sec.sorted_keys {
                let cost = sec.models[mid];
                if cost.all_zero() {
                    continue;
                }
                let b = bare_id(mid);
                let sk = same_model(&b);
                if sk.is_empty() || !seen_same.insert(sk) {
                    continue;
                }
                made.push(MadeEntry { bare_id: b, source: format!("{key}/{mid}"), cost });
            }
        }
        made.sort_by(|a, b| a.bare_id.cmp(&b.bare_id));
        let mut by_id = HashMap::new();
        let mut by_same = HashMap::new();
        for (i, m) in made.iter().enumerate() {
            by_id.entry(m.bare_id.to_lowercase()).or_insert(i);
            let sm = same_model(&m.bare_id);
            if !sm.is_empty() {
                by_same.entry(sm).or_insert(i);
            }
        }
        Self { providers, by_host, made, by_id, by_same }
    }

    fn match_in_section(&self, sec_key: &str, model_id: &str) -> Option<(String, Cost4)> {
        let sec = self.providers.get(sec_key)?;
        // 原样命中或忽略大小写命中优先。
        if let Some(cost) = sec.models.get(model_id) {
            return Some((format!("{sec_key}/{model_id}"), *cost));
        }
        let lower = model_id.to_lowercase();
        if let Some(k) = sec.sorted_keys.iter().find(|k| k.to_lowercase() == lower) {
            return Some((format!("{sec_key}/{k}"), sec.models[k]));
        }
        let target_bare = bare_id(model_id);
        if let Some(k) = sec.sorted_keys.iter().find(|k| bare_id(k) == target_bare) {
            return Some((format!("{sec_key}/{k}"), sec.models[k]));
        }
        let target_same = same_model(model_id);
        if target_same.is_empty() {
            return None;
        }
        sec.sorted_keys.iter().find(|k| same_model(k) == target_same).map(|k| (format!("{sec_key}/{k}"), sec.models[k]))
    }

    fn find_by_source(&self, source: &str) -> Option<(String, Cost4)> {
        let (sec_key, model_id) = source.split_once('/')?;
        let sec = self.providers.get(sec_key)?;
        if let Some(cost) = sec.models.get(model_id) {
            return Some((format!("{sec_key}/{model_id}"), *cost));
        }
        let lower = model_id.to_lowercase();
        sec.sorted_keys.iter().find(|k| k.to_lowercase() == lower).map(|k| (format!("{sec_key}/{k}"), sec.models[k]))
    }

    fn search(&self, query: &str, limit: usize) -> Vec<CatalogPrice> {
        if limit == 0 {
            return Vec::new();
        }
        struct Hit<'a> {
            rank: u8,
            maker_rank: usize,
            sec_key: &'a str,
            sec: &'a ProviderSection,
            model_id: &'a str,
            pos: usize,
        }
        let q = query.trim().to_lowercase();
        let tokens: Vec<&str> = q.split_whitespace().collect();
        let mut hits = Vec::new();
        for (sec_key, sec) in &self.providers {
            let maker_rank = MAKER_ORDER.iter().position(|m| *m == sec_key).unwrap_or(MAKER_ORDER.len());
            for (pos, model_id) in sec.sorted_keys.iter().enumerate() {
                let ml = model_id.to_lowercase();
                let full = format!("{sec_key}/{model_id}").to_lowercase();
                if !tokens.iter().all(|t| full.contains(t)) {
                    continue;
                }
                let rank = if tokens.is_empty() {
                    2
                } else if ml == q || full == q {
                    0
                } else if ml.starts_with(&q) {
                    1
                } else if ml.contains(&q) {
                    2
                } else {
                    3
                };
                hits.push(Hit { rank, maker_rank, sec_key, sec, model_id, pos });
            }
        }
        hits.sort_by(|a, b| {
            let order = if tokens.is_empty() {
                a.pos.cmp(&b.pos).then(a.maker_rank.cmp(&b.maker_rank))
            } else {
                a.rank.cmp(&b.rank).then(a.maker_rank.cmp(&b.maker_rank))
            };
            order.then(a.sec_key.cmp(b.sec_key)).then(a.model_id.cmp(b.model_id))
        });
        hits.into_iter()
            .take(limit)
            .map(|hit| {
                let cost = hit.sec.models[hit.model_id];
                let source = format!("{}/{}", hit.sec_key, hit.model_id);
                let mut rate = make_rate(&source, &cost, hit.model_id);
                rate.provider_id = hit.sec_key.to_string();
                CatalogPrice {
                    source,
                    provider_id: hit.sec_key.to_string(),
                    provider_name: if hit.sec.name.is_empty() { hit.sec_key.to_string() } else { hit.sec.name.clone() },
                    model_id: hit.model_id.to_string(),
                    rate,
                }
            })
            .collect()
    }

    fn find(&self, provider_id: &str, base_url_host: &str, model_id: &str) -> Option<PriceMatch> {
        let pid = provider_id.trim().to_lowercase();
        let mut tried: HashSet<&str> = HashSet::new();
        let mut section_keys: Vec<String> = Vec::new();
        if self.providers.contains_key(&pid) {
            section_keys.push(pid.clone());
            tried.insert(self.providers.get_key_value(&pid).map(|(k, _)| k.as_str()).unwrap_or(pid.as_str()));
        }
        if !base_url_host.is_empty()
            && let Some(keys) = self.by_host.get(base_url_host)
        {
            for k in keys {
                if !tried.contains(k.as_str()) {
                    tried.insert(k.as_str());
                    section_keys.push(k.clone());
                }
            }
        }
        for sec_key in section_keys {
            if let Some((source, cost)) = self.match_in_section(&sec_key, model_id) {
                return Some(PriceMatch {
                    rate: make_rate(&source, &cost, model_id),
                    source,
                    kind: MatchKind::ExactProvider,
                });
            }
        }

        let (entry, kind) = self.find_in_made(model_id)?;
        let cost = entry.cost;
        Some(PriceMatch { rate: make_rate(&entry.source, &cost, model_id), source: entry.source.clone(), kind })
    }

    fn find_in_made(&self, model_id: &str) -> Option<(&MadeEntry, MatchKind)> {
        let look = |c: &str| -> Option<&MadeEntry> {
            let cl = c.to_lowercase();
            if let Some(&i) = self.by_id.get(&cl) {
                return Some(&self.made[i]);
            }
            let sm = same_model(&cl);
            if let Some(&i) = self.by_same.get(&sm) {
                return Some(&self.made[i]);
            }
            if let Some(und) = strip_dashed_date(&sm)
                && let Some(&i) = self.by_same.get(&und).or_else(|| self.by_id.get(&und))
            {
                return Some(&self.made[i]);
            }
            None
        };

        let mut b = bare_id(model_id);
        if let Some(r) = unprofiled(&b) {
            b = r;
        }
        if let Some(t) = untagged(&b) {
            b = t;
        }
        b = unmarked(&b).0;
        if let Some(i) = b.find('(')
            && i > 0
            && b.ends_with(')')
        {
            b.truncate(i);
        }
        if let Some(i) = b.find(':')
            && i > 0
        {
            b.truncate(i);
        }
        let b = b.trim_matches([' ', '-', '_', '.']).to_string();
        if b.is_empty() {
            return None;
        }
        if let Some(e) = look(&b) {
            return Some((e, MatchKind::ExactMaker));
        }
        // 依次去掉常见中继/思考档位后缀，再对每种形式试去掉渠道词前缀。
        let re = like_tail_re();
        let mut forms: Vec<String> = Vec::new();
        let mut cur = b.clone();
        loop {
            forms.push(cur.clone());
            match re.find(&cur) {
                Some(m) if m.start() > 0 => cur = cur[..m.start()].to_string(),
                _ => break,
            }
        }
        for c in &forms {
            if let Some(e) = look(c) {
                return Some((e, MatchKind::ExactMaker));
            }
        }
        for c in &forms {
            let channel = channel_prefix(c);
            for pre in ["claude-", channel.as_str()] {
                if !pre.is_empty()
                    && let Some(rest) = c.strip_prefix(pre)
                    && rest.bytes().any(|b| b.is_ascii_digit())
                    && let Some(e) = look(rest)
                {
                    return Some((e, MatchKind::ExactMaker));
                }
            }
        }
        // 下面是带版本猜测的部分：只给建议，不直接自动入账。
        if let Some(e) = longest_before(&self.made, &forms) {
            return Some((e, MatchKind::KeywordGuess));
        }
        if let Some(last) = forms.last()
            && let Some(e) = nearest_kin(&self.made, last)
        {
            return Some((e, MatchKind::KeywordGuess));
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MatchKind {
    /// 在用户服务商（按 provider id 或 base_url 主机名）的 models.dev 条目内命中。
    ExactProvider,
    /// 跨原厂按精确/归一化或去掉后缀关键词命中。
    ExactMaker,
    /// 按前缀或相邻版本猜测出的相近型号：只展示建议，由用户确认后才采用。
    KeywordGuess,
}

#[derive(Clone, Debug)]
pub struct PriceMatch {
    pub rate: ModelRate,
    /// 实际采用价格的 models.dev 条目（如 `anthropic/claude-...`），方便用户核对来源。
    pub source: String,
    pub kind: MatchKind,
}

fn make_rate(source: &str, cost: &Cost4, model_id: &str) -> ModelRate {
    let _ = source;
    let [input, cache_read, cache_write, output] = cost.to_micros();
    ModelRate {
        provider_id: String::new(),
        model_id: model_id.to_string(),
        currency: PRICE_CURRENCY.to_string(),
        input,
        cache_read,
        cache_write,
        output,
        confirmed_on: None,
        images_as_input: true,
    }
}

/// 共享价格目录：读多写少，`lookup` 结果记忆化，更新索引时原子换 `Arc` 并清空缓存。
pub struct PriceCatalog {
    index: RwLock<Arc<CatalogIndex>>,
    memo: Mutex<HashMap<String, Option<PriceMatch>>>,
    revision: std::sync::atomic::AtomicU64,
    cache_path: Option<PathBuf>,
    rt: Option<tokio::runtime::Handle>,
}

impl PriceCatalog {
    /// 只含内置快照、不联网也不读盘：给单元测试和纯匹配测试用。
    pub fn bundled() -> Arc<Self> {
        let raw = parse_bundled();
        Arc::new(Self {
            index: RwLock::new(Arc::new(CatalogIndex::from_raw(&raw))),
            memo: Mutex::new(HashMap::new()),
            revision: std::sync::atomic::AtomicU64::new(1),
            cache_path: None,
            rt: None,
        })
    }

    /// 应用启动用：内置快照打底，磁盘缓存有效就叠加，缓存超过 20 小时由 `start_live_refresh` 后台更新。
    pub fn open_with_cache(cache_path: PathBuf, rt: tokio::runtime::Handle) -> Arc<Self> {
        let cat = Arc::new(Self {
            index: RwLock::new(Arc::new(CatalogIndex::from_raw(&parse_bundled()))),
            memo: Mutex::new(HashMap::new()),
            revision: std::sync::atomic::AtomicU64::new(1),
            cache_path: Some(cache_path.clone()),
            rt: Some(rt),
        });
        let raw_text = std::fs::read_to_string(&cache_path).ok();
        if let Some(text) = raw_text
            && let Some(raw) = parse_live(text.as_bytes())
            && !raw.is_empty()
        {
            cat.replace_index(raw);
        }
        cat
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn lookup(&self, provider_id: &str, base_url: &str, model_id: &str) -> Option<PriceMatch> {
        let host = url_host(base_url);
        let key = format!("{}|{}|{}", provider_id.to_lowercase(), host, model_id.to_lowercase());
        if let Some(hit) = self.memo.lock().get(&key) {
            return hit.clone();
        }
        let found = self.index.read().find(provider_id, &host, model_id).map(|m| {
            let mut m = m;
            m.rate.provider_id = provider_id.to_string();
            m
        });
        let mut memo = self.memo.lock();
        if memo.len() >= 1024 {
            memo.clear();
        }
        memo.insert(key, found.clone());
        found
    }

    /// 直接给账本用的高置信自动价（`KeywordGuess` 不自动入账，由 UI 提供一键采用）。
    pub fn rate_for(&self, provider_id: &str, base_url: &str, model_id: &str) -> Option<ModelRate> {
        self.lookup(provider_id, base_url, model_id).and_then(|m| (m.kind != MatchKind::KeywordGuess).then_some(m.rate))
    }

    /// 取价格库中 `source`（`<provider>/<model_id>`）的单价，套到目标服务商与模型上。
    pub fn rate_by_source(&self, source: &str, provider_id: &str, model_id: &str) -> Option<ModelRate> {
        let (canonical_source, cost) = self.index.read().find_by_source(source)?;
        let mut rate = make_rate(&canonical_source, &cost, model_id);
        rate.provider_id = provider_id.to_string();
        Some(rate)
    }

    /// 按模型 id 或 `<provider>/<model_id>` 搜索价格库；空查询返回常见原厂的前列条目。
    pub fn search(&self, query: &str, limit: usize) -> Vec<CatalogPrice> {
        self.index.read().search(query, limit)
    }

    /// 为未计价的模型从价格库里挑出一组最相关的非零价候选条目，供免费模型二次挑选。
    pub fn candidates_for(&self, provider_id: &str, base_url: &str, model_id: &str, limit: usize) -> Vec<CatalogPrice> {
        if limit == 0 {
            return Vec::new();
        }
        let idx = self.index.read();
        let host = url_host(base_url);
        let mut out: Vec<CatalogPrice> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        let push_source = |source: &str, out: &mut Vec<CatalogPrice>, seen: &mut HashSet<String>| {
            if out.len() >= limit || seen.contains(source) {
                return;
            }
            let Some((canonical, cost)) = idx.find_by_source(source) else { return };
            if cost.all_zero() || !seen.insert(canonical.clone()) {
                return;
            }
            let Some((sec_key, mid)) = canonical.split_once('/') else { return };
            let provider_id = sec_key.to_string();
            let model_id = mid.to_string();
            let provider_name = idx
                .providers
                .get(sec_key)
                .map(|s| if s.name.is_empty() { provider_id.clone() } else { s.name.clone() })
                .unwrap_or_else(|| provider_id.clone());
            let mut rate = make_rate(&canonical, &cost, &model_id);
            rate.provider_id = provider_id.clone();
            out.push(CatalogPrice { source: canonical, provider_id, provider_name, model_id, rate });
        };

        // 1. 现有的 lookup 建议（如果有，特别是 KeywordGuess）排最前。
        if let Some(m) = idx.find(provider_id, &host, model_id) {
            push_source(&m.source, &mut out, &mut seen);
        }

        // 2. 对 model_id 清洗并分词，按词元命中度 + 原厂优先级打分。
        let mut cleaned = bare_id(model_id);
        if let Some(r) = unprofiled(&cleaned) {
            cleaned = r;
        }
        if let Some(t) = untagged(&cleaned) {
            cleaned = t;
        }
        cleaned = unmarked(&cleaned).0;
        if let Some(i) = cleaned.find(':')
            && i > 0
        {
            cleaned.truncate(i);
        }
        let same = same_model(&cleaned);
        let tokens = model_tokens(&cleaned);
        if !tokens.is_empty() {
            struct Scored {
                score: u32,
                maker_rank: usize,
                source: String,
            }
            let mut scored: Vec<Scored> = Vec::new();
            let mut seen_same: HashSet<String> = HashSet::new();
            for (sec_key, sec) in &idx.providers {
                let maker_rank = MAKER_ORDER.iter().position(|m| *m == sec_key).unwrap_or(MAKER_ORDER.len());
                for mid in &sec.sorted_keys {
                    let cost = sec.models[mid];
                    if cost.all_zero() {
                        continue;
                    }
                    let mid_l = mid.to_lowercase();
                    let mid_same = same_model(mid);
                    let mut score = 0u32;
                    if !same.is_empty() && mid_same == same {
                        score += 100;
                    }
                    let mut matched_any = false;
                    for tok in &tokens {
                        if mid_l.contains(tok) || mid_same.contains(tok) {
                            matched_any = true;
                            score += if tok.bytes().any(|b| b.is_ascii_alphabetic()) { 10 } else { 4 };
                        }
                    }
                    if !matched_any {
                        continue;
                    }
                    // 同一归一化模型名只留原厂顺序靠前的一份，避免候选被中转站重复塞满。
                    let dedup_key = if mid_same.is_empty() { format!("{sec_key}/{mid_l}") } else { mid_same };
                    if seen_same.contains(&dedup_key) && maker_rank > 0 {
                        continue;
                    }
                    seen_same.insert(dedup_key);
                    // 原厂条目小幅加分
                    if maker_rank < MAKER_ORDER.len() {
                        score += 5;
                    }
                    scored.push(Scored { score, maker_rank, source: format!("{sec_key}/{mid}") });
                }
            }
            scored.sort_by(|a, b| {
                b.score.cmp(&a.score).then(a.maker_rank.cmp(&b.maker_rank)).then(a.source.cmp(&b.source))
            });
            for item in scored {
                if out.len() >= limit {
                    break;
                }
                push_source(&item.source, &mut out, &mut seen);
            }
        }
        out
    }

    fn replace_index(&self, raw: RawSnapshot) {
        if raw.is_empty() {
            return;
        }
        let next = Arc::new(CatalogIndex::from_raw(&raw));
        *self.index.write() = next;
        self.memo.lock().clear();
        self.revision.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// 后台检查磁盘缓存年龄，必要时从 `https://models.dev/api.json` 拉最新价格并换入索引。
    /// 只在桌面主程序启动时调用，测试与离线场景不触发网络请求。
    pub fn start_live_refresh(self: &Arc<Self>) {
        let Some(cache_path) = self.cache_path.clone() else { return };
        let stale = cache_age(&cache_path).is_none_or(|age| age >= REFRESH_AFTER);
        if !stale {
            return;
        }
        let Some(rt) = self.rt.clone() else { return };
        let weak: Weak<Self> = Arc::downgrade(self);
        rt.spawn(async move {
            let fetched = tokio::time::timeout(Duration::from_secs(60), async {
                crate::llm_http::ensure_tls_provider();
                let client = reqwest::Client::builder()
                    .timeout(Duration::from_secs(45))
                    .user_agent(format!("dajieguo/{}", env!("CARGO_PKG_VERSION")))
                    .build()
                    .ok()?;
                let request = client.get("https://models.dev/api.json").build().ok()?;
                let mut pending =
                    crate::netlog::begin_reqwest(crate::netlog::NetworkSource::Pricing, "models.dev", &request);
                let resp = match client.execute(request).await {
                    Ok(r) => r,
                    Err(e) => {
                        if let Some(p) = pending.take() {
                            p.finish_error(e.to_string());
                        }
                        return None;
                    }
                };
                let status = resp.status();
                if let Some(p) = pending.as_mut() {
                    p.set_response_meta(status.as_u16(), resp.headers());
                }
                match resp.bytes().await {
                    Ok(bytes) => {
                        if let Some(p) = pending.take() {
                            if status.is_success() {
                                p.finish_with_body(&bytes);
                            } else {
                                p.finish_error_with_body(format!("HTTP {}", status.as_u16()), &bytes);
                            }
                        }
                        status.is_success().then_some(bytes)
                    }
                    Err(e) => {
                        if let Some(p) = pending.take() {
                            p.finish_error(e.to_string());
                        }
                        None
                    }
                }
            })
            .await
            .ok()
            .flatten();
            let Some(bytes) = fetched else { return };
            let parsed = tokio::task::spawn_blocking(move || {
                let raw = parse_live(&bytes)?;
                std::fs::write(&cache_path, &bytes).ok();
                Some(raw)
            })
            .await
            .ok()
            .flatten();
            let Some(raw) = parsed else { return };
            if let Some(this) = weak.upgrade() {
                this.replace_index(raw);
            }
        });
    }
}

fn cache_age(path: &PathBuf) -> Option<Duration> {
    std::fs::metadata(path).ok()?.modified().ok()?.elapsed().ok()
}

fn url_host(base_url: &str) -> String {
    reqwest::Url::parse(base_url.trim()).ok().and_then(|u| u.host_str().map(str::to_lowercase)).unwrap_or_default()
}

fn parse_bundled() -> RawSnapshot {
    serde_json::from_str(BUNDLED).unwrap_or_default()
}

fn parse_live(bytes: &[u8]) -> Option<RawSnapshot> {
    let live: HashMap<String, LiveProvider> = serde_json::from_slice(bytes).ok()?;
    let mut out = RawSnapshot::new();
    for (pid, p) in live {
        let host = p.api.as_deref().map(url_host).unwrap_or_default();
        let mut models = HashMap::new();
        for (mid, m) in p.models {
            if let Some(c) = m.cost {
                let input = c.input.unwrap_or(0.0);
                models.insert(
                    mid,
                    [input, c.output.unwrap_or(0.0), c.cache_read.unwrap_or(input), c.cache_write.unwrap_or(input)],
                );
            }
        }
        if !models.is_empty() {
            out.insert(pid, (p.name.unwrap_or_else(|| "models.dev".to_string()), host, models));
        }
    }
    Some(out)
}

fn like_tail_re() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[-_](?:cc|format|compat|openai|anthropic|claude|gemini|oai|thinking|think|nothinking|nothink|non-thinking|no-thinking|reasoning|reasoner|nonreasoning|none|minimal|low|medium|high|xhigh|max|extra|fast|turbo-mode|free|search|online|latest|beta|preview|exp|experimental|std|standard|official|direct|api|chat|cc-format)$")
            .expect("valid likeTail regex")
    })
}

fn bare_id(id: &str) -> String {
    let l = id.trim().to_lowercase();
    match l.rfind('/') {
        Some(i) => l[i + 1..].to_string(),
        None => l,
    }
}

fn snapshot_date(s: &str) -> bool {
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match s.len() {
        8 => s.starts_with("20"),
        6 => {
            let num = |r: &str| r.parse::<u32>().unwrap_or(0);
            let yy = num(&s[0..2]);
            let mm = num(&s[2..4]);
            let dd = num(&s[4..6]);
            (23..=39).contains(&yy) && (1..=12).contains(&mm) && (1..=31).contains(&dd)
        }
        _ => false,
    }
}

/// magpie `SameModel`：去厂商前缀、统一分隔符、版本点/`p` 统一成 `-`、去掉快照日期；保留 `-flash`、`:batch`、四位型号日期等变体。
fn same_model(id: &str) -> String {
    let mut k = id.trim().to_lowercase();
    if let Some(i) = k.rfind('/') {
        k = k[i + 1..].to_string();
    }
    static GAPS: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let gaps = GAPS.get_or_init(|| Regex::new(r"[\s\p{Zs}_-]+").expect("gaps regex"));
    k = gaps.replace_all(&k, "-").trim_matches('-').to_string();
    let bytes = k.as_bytes();
    let mut chars: Vec<char> = k.chars().collect();
    // 只处理 ASCII 版本号段（非 ASCII 原样保留）
    for i in 1..bytes.len().saturating_sub(1) {
        if (bytes[i] == b'.' || bytes[i] == b'p') && bytes[i - 1].is_ascii_digit() && bytes[i + 1].is_ascii_digit() {
            chars[i] = '-';
        }
    }
    k = chars.into_iter().collect();
    if let Some(pos) = k.rfind(['-', '@'])
        && pos > 0
        && snapshot_date(&k[pos + 1..])
    {
        k.truncate(pos);
    }
    k
}

fn strip_dashed_date(k: &str) -> Option<String> {
    // OpenAI 的 -YYYY-MM-DD 快照日期
    if k.len() <= 11 || !k.ends_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let tail = k.get(k.len() - 11..)?;
    let bytes = tail.as_bytes();
    if bytes[0] != b'-'
        || bytes[5] != b'-'
        || bytes[8] != b'-'
        || !bytes[1..5].iter().all(u8::is_ascii_digit)
        || !bytes[6..8].iter().all(u8::is_ascii_digit)
        || !bytes[9..11].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let month: u32 = tail[6..8].parse().ok()?;
    let day: u32 = tail[9..11].parse().ok()?;
    if !(2000..=2100).contains(&tail[1..5].parse::<u32>().unwrap_or(0))
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
    {
        return None;
    }
    Some(k[..k.len() - 11].to_string())
}

fn unprofiled(b: &str) -> Option<String> {
    let dot = b.find('.')?;
    let head = &b[..=dot];
    if matches!(head, "global." | "us." | "us-gov." | "eu." | "apac." | "jp." | "au." | "ca." | "in.") {
        let rest = &b[dot + 1..];
        if rest.contains('.') {
            return Some(rest.to_string());
        }
    }
    None
}

fn unmarked(b: &str) -> (String, u64) {
    if !b.ends_with(']') {
        return (b.to_string(), 0);
    }
    let Some(i) = b.rfind('[') else { return (b.to_string(), 0) };
    if i == 0 {
        return (b.to_string(), 0);
    }
    let mark = &b[i + 1..b.len() - 1];
    let (num, mult) = if let Some(n) = mark.strip_suffix('k') {
        (n, 1_000.0)
    } else if let Some(n) = mark.strip_suffix('m') {
        (n, 1_000_000.0)
    } else {
        return (b.to_string(), 0);
    };
    let Ok(n) = num.parse::<f64>() else { return (b.to_string(), 0) };
    if n <= 0.0 {
        return (b.to_string(), 0);
    }
    (b[..i].to_string(), (n * mult) as u64)
}

fn untagged(b: &str) -> Option<String> {
    let mut t = b.trim().to_string();
    if unmarked(&t).0 != t {
        return None;
    }
    // l10n:ignore —— 以下是解析渠道标签用的括号字面量，不是界面文字。
    #[rustfmt::skip]
    let tag_pairs = [("(", ")"), ("[", "]"), ("\u{ff08}", "\u{ff09}"), ("\u{3010}", "\u{3011}"), ("\u{300c}", "\u{300d}")];
    for (open, close) in tag_pairs {
        if t.ends_with(close)
            && let Some(i) = t.rfind(open)
            && i > 0
            && (open != "[" || t.as_bytes()[i - 1] == b' ')
        {
            t = t[..i].trim().to_string();
            break;
        }
        if t.starts_with(open)
            && let Some(i) = t.find(close)
            && i > 0
            && i + close.len() < t.len()
        {
            t = t[i + close.len()..].trim().to_string();
            break;
        }
    }
    let cleaned = t.trim_matches([' ', '-', '_', '·', '.']).to_string();
    if cleaned.is_empty() || !cleaned.chars().any(char::is_alphabetic) || cleaned == b {
        return None;
    }
    Some(cleaned)
}

fn model_tokens(s: &str) -> Vec<String> {
    const NOISE: [&str; 12] = [
        "free",
        "latest",
        "beta",
        "preview",
        "exp",
        "experimental",
        "official",
        "direct",
        "api",
        "chat",
        "thinking",
        "reasoning",
    ];
    let mut out: Vec<String> = Vec::new();
    for raw in s.split(|c: char| !c.is_ascii_alphanumeric()) {
        let tok = raw.trim().to_lowercase();
        if tok.len() < 2 || NOISE.contains(&tok.as_str()) {
            continue;
        }
        if !out.contains(&tok) {
            out.push(tok);
        }
    }
    out
}

/// 从模型回复中提取候选价格库条目 `<provider>/<model_id>`，只接受 `allowed` 列表里真实存在的条目。
pub fn parse_free_match_reply(reply: &str, allowed: &[CatalogPrice]) -> Option<String> {
    let trimmed = reply.trim();
    if trimmed.is_empty() {
        return None;
    }
    let upper = trimmed.to_ascii_uppercase();
    if upper == "NONE" || upper == "NULL" || upper == "N/A" {
        return None;
    }
    let find = |candidate: &str| -> Option<String> {
        let c = candidate.trim().trim_matches(['`', '"', '\'', '.', ',', '。', '，', ';', '；']);
        let cl = c.to_lowercase();
        allowed.iter().find(|item| item.source.to_lowercase() == cl).map(|item| item.source.clone())
    };
    if let Some(hit) = find(trimmed) {
        return Some(hit);
    }
    // 兼容模型输出了 JSON 或简短解释文字：按行或空白片段寻找精确候选 source。
    if let Some(val) = serde_json::from_str::<serde_json::Value>(trimmed).ok()
        && let Some(s) = val.get("source").or_else(|| val.get("match")).and_then(|v| v.as_str())
    {
        return find(s);
    }
    for line in trimmed.lines() {
        if let Some(hit) = find(line) {
            return Some(hit);
        }
    }
    // 在全文里找最长且被边界分隔的候选 source。
    let lower_reply = trimmed.to_lowercase();
    let mut best: Option<&CatalogPrice> = None;
    for item in allowed {
        let needle = item.source.to_lowercase();
        if let Some(pos) = lower_reply.find(&needle) {
            // 型号里的连字符、下划线、点号、斜杠属于名称组成部分，不能当成词边界（防止 gpt-4 误配 gpt-4-turbo）
            let is_sep = |b: u8| !(b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'));
            let before_ok = pos == 0 || is_sep(lower_reply.as_bytes()[pos - 1]);
            let after_pos = pos + needle.len();
            let after_ok = after_pos >= lower_reply.len() || is_sep(lower_reply.as_bytes()[after_pos]);
            if before_ok && after_ok && best.is_none_or(|b| item.source.len() > b.source.len()) {
                best = Some(item);
            }
        }
    }
    best.map(|item| item.source.clone())
}

fn channel_prefix(s: &str) -> String {
    for (i, b) in s.bytes().enumerate() {
        if i > 24 {
            return String::new();
        }
        if b.is_ascii_lowercase() {
            continue;
        }
        if b == b'-' && i >= 2 {
            return s[..=i].to_string();
        }
        return String::new();
    }
    String::new()
}

fn longest_before<'a>(made: &'a [MadeEntry], forms: &[String]) -> Option<&'a MadeEntry> {
    let mut best_idx: Option<usize> = None;
    let mut best_len = 0usize;
    for c in forms {
        for (i, m) in made.iter().enumerate() {
            let l = m.bare_id.len();
            if l >= c.len()
                || l <= best_len
                || !c.starts_with(&m.bare_id)
                || !m.bare_id.bytes().any(|b| b.is_ascii_digit())
            {
                continue;
            }
            let next = c.as_bytes()[l];
            let after_sep_ok =
                matches!(next, b'-' | b'_' | b'.') && c.as_bytes().get(l + 1).is_some_and(|b| b.is_ascii_lowercase());
            let inline_ok = next.is_ascii_lowercase() && m.bare_id.as_bytes()[l - 1].is_ascii_digit();
            if after_sep_ok || inline_ok {
                best_len = l;
                best_idx = Some(i);
            }
        }
    }
    best_idx.map(|i| &made[i])
}

fn versions_of(s: &str) -> Vec<f64> {
    s.split('-')
        .filter_map(|part| {
            let v = part.strip_prefix('v').unwrap_or(part);
            if v.is_empty()
                || !v.starts_with(|c: char| c.is_ascii_digit())
                || !v.bytes().all(|b| b.is_ascii_digit() || b == b'.')
            {
                return None;
            }
            v.parse::<f64>().ok()
        })
        .collect()
}

fn versionless(s: &str) -> Option<String> {
    let mut versioned = false;
    let mut named = false;
    let mut out = Vec::new();
    for p in s.split('-') {
        let v = p.strip_prefix('v').unwrap_or(p);
        if !v.is_empty() && !v.starts_with('.') && v.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            versioned = true;
            out.push("#");
        } else {
            named = true;
            out.push(p);
        }
    }
    (versioned && named).then(|| out.join("-"))
}

fn nearest_kin<'a>(made: &'a [MadeEntry], b: &str) -> Option<&'a MadeEntry> {
    let shape = versionless(b)?;
    let want = versions_of(b);
    let mut best: Option<(usize, f64, Vec<f64>)> = None;
    for (i, m) in made.iter().enumerate() {
        if versionless(&m.bare_id).as_deref() != Some(shape.as_str()) {
            continue;
        }
        let v = versions_of(&m.bare_id);
        if v.len() != want.len() {
            continue;
        }
        let d: f64 = v.iter().zip(&want).map(|(a, b)| (a - b).abs()).sum();
        let better = match &best {
            None => true,
            Some((bi, bd, bv)) => d < *bd || (d == *bd && (v > *bv || (v == *bv && m.bare_id < made[*bi].bare_id))),
        };
        if better {
            best = Some((i, d, v));
        }
    }
    best.map(|(i, _, _)| &made[i])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn same_model_与_magpie_规则一致() {
        assert_eq!(same_model("anthropic/claude-opus-5.5"), "claude-opus-5-5");
        assert_eq!(same_model("deepseek-v4p1"), "deepseek-v4-1");
        assert_eq!(same_model("GPT-6 Sol"), "gpt-6-sol");
        assert_eq!(same_model("claude-opus-5-5-20260801"), "claude-opus-5-5");
        assert_eq!(same_model("deepseek-v4-1-flash@261214"), "deepseek-v4-1-flash");
        assert_eq!(same_model("gpt-4o-2024-08-06"), "gpt-4o-2024-08-06");
        assert_eq!(same_model("foo/kimi-k2-0905"), "kimi-k2-0905");
    }

    #[test]
    fn 清洗辅助与渠道前缀() {
        assert_eq!(unprofiled("us.anthropic.claude-opus-5"), Some("anthropic.claude-opus-5".into()));
        assert_eq!(unprofiled("us.foo"), None);
        assert_eq!(unmarked("deepseek-v4.1-flash[1m]").0, "deepseek-v4.1-flash");
        assert_eq!(untagged("[WB] deepseek-v4.1-flash"), Some("deepseek-v4.1-flash".into()));
        assert_eq!(untagged("deepseek-v4.1-flash (wb)"), Some("deepseek-v4.1-flash".into()));
        assert_eq!(untagged("deepseek-v4.1-flash[fast]"), None);
        assert_eq!(channel_prefix("nyro-gpt-5.5"), "nyro-");
        assert_eq!(channel_prefix("gpt-5.5"), "gpt-");
        assert_eq!(channel_prefix("5gpt-x"), "");
    }

    #[test]
    fn 内置快照与精确_后缀_猜测分级() {
        let cat = PriceCatalog::bundled();
        // 用户直接配 openai 服务商（含 base_url 为空）时在本厂命中。
        let m = cat.lookup("openai", "", "gpt-5.4-nano").expect("bundled gpt-5.4-nano");
        assert_eq!(m.kind, MatchKind::ExactProvider);
        assert!(m.rate.input > 0 && m.rate.output > 0);
        // 深度求索按 base_url 主机名也能对上 provider。
        let m2 =
            cat.lookup("my-deepseek", "https://api.deepseek.com/v1", "deepseek-v4-pro").expect("deepseek host match");
        assert_eq!(m2.kind, MatchKind::ExactProvider);
        assert!(cat.rate_for("openai", "", "gpt-5.4-nano").is_some());
        // 不存在的模型不应乱配价格
        assert!(cat.rate_for("nobody-provider", "", "zzzz-nonexistent-model-9999").is_none());
    }

    #[test]
    fn 中继后缀与渠道词走关键词匹配并区分自动价与猜测() {
        let mut raw = RawSnapshot::new();
        raw.insert(
            "openai".to_string(),
            (
                "OpenAI".to_string(),
                "api.openai.com".to_string(),
                HashMap::from([
                    ("gpt-9-test".to_string(), [2.0, 8.0, 0.2, 2.0]),
                    ("mimo-2-5-pro".to_string(), [1.0, 4.0, 0.1, 1.0]),
                    ("mimo-2-6-pro".to_string(), [2.0, 8.0, 0.2, 2.0]),
                ]),
            ),
        );
        let syn = PriceCatalog {
            index: RwLock::new(Arc::new(CatalogIndex::from_raw(&raw))),
            memo: Mutex::new(HashMap::new()),
            revision: std::sync::atomic::AtomicU64::new(1),
            cache_path: None,
            rt: None,
        };
        // 思考/档位后缀剥离 -> ExactMaker，自动入账
        let m = syn.lookup("relay", "https://relay.invalid/v1", "gpt-9-test-high-thinking").expect("suffix strip");
        assert_eq!(m.kind, MatchKind::ExactMaker);
        assert!(m.source.ends_with("gpt-9-test"));
        assert_eq!(m.rate.input, 2_000_000);
        // 渠道前缀剥离 -> ExactMaker
        let m2 = syn.lookup("relay", "https://relay.invalid/v1", "nyro-gpt-9-test").expect("channel prefix");
        assert_eq!(m2.kind, MatchKind::ExactMaker);
        // 相邻版本猜测 -> KeywordGuess，不自动入账
        let g = syn.lookup("relay", "https://relay.invalid/v1", "mimo-2-4-pro").expect("nearest kin");
        assert_eq!(g.kind, MatchKind::KeywordGuess);
        assert!(syn.rate_for("relay", "https://relay.invalid/v1", "mimo-2-4-pro").is_none());
        assert!(g.source.contains("mimo"));
    }

    #[test]
    fn 价格库搜索与按来源取价() {
        let cat = PriceCatalog::bundled();
        let hits = cat.search("openai/gpt-5.4-nano", 5);
        assert!(hits.iter().any(|h| h.source == "openai/gpt-5.4-nano"));
        assert!(!cat.search("anthropic/claude", 5).is_empty());
        let popular = cat.search("", 8);
        assert_eq!(popular.len(), 8);
        assert!(popular.iter().any(|p| p.provider_id != "openai"));
        let rate = cat.rate_by_source("openai/gpt-5.4-nano", "my-relay", "custom-model").unwrap();
        assert_eq!(rate.provider_id, "my-relay");
        assert_eq!(rate.model_id, "custom-model");
        assert_eq!(rate.currency, "USD");
        assert!(rate.input > 0 && rate.output > 0);
        assert!(cat.rate_by_source("openai/no-such-model-999", "p", "m").is_none());
    }

    #[test]
    fn 候选筛选与免费模型回复解析() {
        let cat = PriceCatalog::bundled();
        let candidates = cat.candidates_for("relay", "https://relay.invalid/v1", "my-gpt-5.4-nano-custom", 15);
        assert!(!candidates.is_empty());
        assert!(candidates.iter().any(|c| c.source == "openai/gpt-5.4-nano"));
        assert_eq!(parse_free_match_reply("openai/gpt-5.4-nano", &candidates).as_deref(), Some("openai/gpt-5.4-nano"));
        assert_eq!(
            parse_free_match_reply("`OPENAI/GPT-5.4-NANO`", &candidates).as_deref(),
            Some("openai/gpt-5.4-nano")
        );
        assert_eq!(
            parse_free_match_reply("{\"source\":\"openai/gpt-5.4-nano\"}", &candidates).as_deref(),
            Some("openai/gpt-5.4-nano")
        );
        assert_eq!(parse_free_match_reply("NONE", &candidates), None);
        assert_eq!(parse_free_match_reply("openai/not-in-candidates-9999", &candidates), None);
    }
}
