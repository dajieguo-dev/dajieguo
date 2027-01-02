//! 后台同步服务：三路合并、冲突收敛重试、首次配对、E2EE 凭据同步、后台自动循环与实时唤醒。

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::assets;
use super::auth::{AccountAuth, AccountDevice, AccountProfile, AuthError, TokenResponse};
use super::crypto;
use super::merge::{MergeAction, WireItem, decide, valid_item_key, value_fits};
use super::scope::{SyncCategories, apply_config_item, extract_config};
use super::state::{
    SecretShadow, ShadowEntry, SyncState, bind_account, load_state, reset_for_new_epoch, save_state, sync_dir,
    unbind_account,
};
use crate::config::ConfigStore;
use crate::credentials::CredentialStatus;
use crate::paths::AppPaths;
use crate::skill_manager::effective_hub_dir;
use crate::templates::TemplateStore;
use crate::workbench::Workbench;

pub type LoginTaskHandle = tokio::task::JoinHandle<Result<AccountProfile, String>>;
pub type PrepareLoginHandle = tokio::task::JoinHandle<Result<(String, LoginTaskHandle), String>>;

const MAX_PUSH_BATCH: usize = 200;
const MAX_PUSH_BODY_BYTES: usize = 3_800_000;
const MAX_PUSH_ROUNDS: usize = 3;
const PULL_PAGE_LIMIT: u64 = 100;
const MAX_PULL_PAGES: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairChoice {
    /// 合并双方配置：本机仍是默认值的项采用云端，本机改过自定义的同名冲突项保留本机。
    MergeLocalWins,
    /// 合并双方配置：同名冲突项采用云端，本机独有的项推上云端。
    MergeCloudWins,
    /// 用本机已自定义（非默认值）的项强制覆盖云端同名项，其余照常合并，绝不因默认值删除云端项。
    PushLocalCustomized,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncRunState {
    Idle,
    Syncing,
    Paused,
    NeedsPairing,
    SignedOut,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncStatus {
    pub logged_in: bool,
    pub account_id: Option<String>,
    pub account_label: String,
    pub run_state: SyncRunState,
    pub paired: bool,
    pub categories: SyncCategories,
    pub e2ee_unlocked: bool,
    pub last_sync_ms: i64,
    pub last_error: Option<String>,
    pub last_note: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct PullResponse {
    #[serde(default)]
    pub(crate) items: Vec<WireItem>,
    pub(crate) next_cursor: u64,
    #[serde(default)]
    pub(crate) has_more: bool,
    #[serde(default)]
    pub(crate) epoch: u64,
    #[serde(default)]
    pub(crate) reset_seq: u64,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct PushItemWire {
    pub(crate) key: String,
    pub(crate) base_rev: u64,
    pub(crate) deleted: bool,
    pub(crate) value: Option<Value>,
}

#[derive(Deserialize)]
pub(crate) struct PushResponse {
    #[serde(default)]
    pub(crate) applied: Vec<AppliedItem>,
    #[serde(default)]
    pub(crate) conflicts: Vec<WireItem>,
}

#[derive(Deserialize)]
pub(crate) struct AppliedItem {
    pub(crate) key: String,
    pub(crate) rev: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyEnvelopeDto {
    pub salt: String,
    pub wrapped_dek: String,
}

#[derive(Deserialize)]
struct KeyEnvelopeResponse {
    key: Option<KeyEnvelopeDto>,
}

#[derive(Default)]
pub(crate) struct MergePlan {
    pub take_remote: Vec<(String, Option<Value>)>,
    pub push: BTreeMap<String, (u64, Option<Value>)>,
    pub shadow_after: BTreeMap<String, ShadowEntry>,
    pub remote_keys: BTreeSet<String>,
}

pub(crate) fn plan_merge(
    shadow: &BTreeMap<String, ShadowEntry>,
    local: &BTreeMap<String, Value>,
    remote_items: &[WireItem],
    cats: &SyncCategories,
    pairing: Option<PairChoice>,
    include_local_only: bool,
) -> MergePlan {
    let mut plan = MergePlan::default();
    let mut shadow_map = shadow.clone();
    let default_map =
        if pairing.is_some() { extract_config(&crate::config::Config::default(), cats) } else { BTreeMap::new() };
    for item in remote_items {
        if item.key.starts_with("secret:") || !cats.enabled_for_key(&item.key) {
            continue;
        }
        plan.remote_keys.insert(item.key.clone());
        let remote_val = item.value_opt();
        let local_val = local.get(&item.key).cloned();
        let local_wins = pairing != Some(PairChoice::MergeCloudWins);
        let action = match pairing {
            None => decide(
                shadow.get(&item.key).and_then(|e| e.value.clone()).as_ref(),
                local_val.as_ref(),
                remote_val.as_ref(),
                true,
            ),
            Some(choice) => {
                let local_is_default = local_val == default_map.get(&item.key).cloned();
                match choice {
                    PairChoice::PushLocalCustomized => {
                        if local_val.is_some() && !local_is_default {
                            MergeAction::PushLocal(local_val.clone())
                        } else if local_val == remote_val {
                            MergeAction::Noop
                        } else {
                            MergeAction::TakeRemote(remote_val.clone())
                        }
                    }
                    PairChoice::MergeLocalWins | PairChoice::MergeCloudWins => {
                        if local_val == remote_val {
                            MergeAction::Noop
                        } else if local_val.is_none() || (local_is_default && remote_val.is_some()) {
                            MergeAction::TakeRemote(remote_val.clone())
                        } else if remote_val.is_none() || local_wins {
                            MergeAction::PushLocal(local_val.clone())
                        } else {
                            MergeAction::TakeRemote(remote_val.clone())
                        }
                    }
                }
            }
        };
        match action {
            MergeAction::TakeRemote(v) => {
                shadow_map.insert(item.key.clone(), ShadowEntry { rev: item.rev, value: v.clone() });
                plan.take_remote.push((item.key.clone(), v));
            }
            MergeAction::PushLocal(v) => {
                plan.push.insert(item.key.clone(), (item.rev, v));
            }
            MergeAction::Noop => {
                shadow_map.insert(item.key.clone(), ShadowEntry { rev: item.rev, value: local_val });
            }
        }
    }

    if include_local_only {
        collect_local_deltas(&shadow_map, local, &plan.remote_keys, cats, &mut plan.push);
    }
    plan.shadow_after = shadow_map;
    plan
}

pub(crate) fn collect_local_deltas(
    shadow: &BTreeMap<String, ShadowEntry>,
    local: &BTreeMap<String, Value>,
    remote_keys: &BTreeSet<String>,
    cats: &SyncCategories,
    push: &mut BTreeMap<String, (u64, Option<Value>)>,
) {
    for (key, val) in local {
        if key.starts_with("secret:") || !cats.enabled_for_key(key) || remote_keys.contains(key) {
            continue;
        }
        if shadow.get(key).map(|s| &s.value) != Some(&Some(val.clone())) {
            let rev = shadow.get(key).map(|s| s.rev).unwrap_or(0);
            push.entry(key.clone()).or_insert((rev, Some(val.clone())));
        }
    }
    for (key, sh) in shadow {
        if sh.value.is_some()
            && cats.enabled_for_key(key)
            && !key.starts_with("secret:")
            && !local.contains_key(key)
            && !remote_keys.contains(key)
        {
            push.entry(key.clone()).or_insert((sh.rev, None));
        }
    }
}

pub(crate) fn plan_conflict_merge(
    current_shadow: &BTreeMap<String, ShadowEntry>,
    local_now: &BTreeMap<String, Value>,
    conflicts: &[WireItem],
    cats: &SyncCategories,
) -> MergePlan {
    let retry_base: BTreeMap<String, ShadowEntry> = conflicts
        .iter()
        .map(|c| {
            (c.key.clone(), ShadowEntry { rev: c.rev, value: current_shadow.get(&c.key).and_then(|s| s.value.clone()) })
        })
        .collect();
    plan_merge(&retry_base, local_now, conflicts, cats, None, false)
}

struct ConflictAllPlan {
    plan: MergePlan,
    shadow_remove: Vec<String>,
    extra_push: BTreeMap<String, (u64, Option<Value>)>,
}

/// 处理冲突回执；`rev == 0` 的墓碑代表服务端已无此行（例如云端被重置过），绝不能当成远端删除来删本地内容。
fn plan_conflict_all(
    current_shadow: &BTreeMap<String, ShadowEntry>,
    local_now: &BTreeMap<String, Value>,
    conflicts: &[WireItem],
    cats: &SyncCategories,
    unsyncable: &BTreeSet<String>,
) -> ConflictAllPlan {
    let (missing, present): (Vec<_>, Vec<_>) = conflicts.iter().cloned().partition(|c| c.rev == 0);
    let mut shadow_remove = Vec::new();
    let mut extra_push = BTreeMap::new();
    for c in missing {
        shadow_remove.push(c.key.clone());
        if !c.deleted {
            continue;
        }
        if let Some(v) = local_now.get(&c.key).filter(|v| value_fits(v))
            && cats.enabled_for_key(&c.key)
            && !unsyncable.contains(&c.key)
            && !c.key.starts_with("secret:")
        {
            extra_push.insert(c.key.clone(), (0, Some(v.clone())));
        }
    }
    let plan = plan_conflict_merge(current_shadow, local_now, &present, cats);
    ConflictAllPlan { plan, shadow_remove, extra_push }
}

fn apply_take_remote_to_config(
    cfg_store: &ConfigStore,
    ops: &[(String, Option<Value>)],
    cats: &SyncCategories,
) -> BTreeSet<String> {
    let mut ok = Vec::new();
    if ops.is_empty() {
        return BTreeSet::new();
    }
    let res = cfg_store.update(|c| {
        for (k, v) in ops {
            if apply_config_item(c, k, v.as_ref(), cats) {
                ok.push(k.clone());
            }
        }
    });
    match res {
        Ok(()) => ok.into_iter().collect(),
        Err(e) => {
            log::error!("写回远端配置失败：{e}");
            BTreeSet::new()
        }
    }
}

/// 按服务端条数上限（200）和序列化字节预算（3.8 MiB < 4 MiB）同时切批，杜绝大批配置因体积超 4 MiB 整批 400。
fn build_push_chunks(items: Vec<PushItemWire>) -> Vec<Vec<PushItemWire>> {
    let mut chunks: Vec<Vec<PushItemWire>> = Vec::new();
    let mut cur: Vec<PushItemWire> = Vec::new();
    let mut cur_bytes = 0usize;
    for item in items {
        let sz = serde_json::to_vec(&item).map(|b| b.len() + 1).unwrap_or(MAX_PUSH_BODY_BYTES);
        if !cur.is_empty() && (cur.len() >= MAX_PUSH_BATCH || cur_bytes.saturating_add(sz) > MAX_PUSH_BODY_BYTES) {
            chunks.push(std::mem::take(&mut cur));
            cur_bytes = 0;
        }
        cur_bytes += sz;
        cur.push(item);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }
    chunks
}

pub struct SyncService {
    paths: AppPaths,
    config: Arc<ConfigStore>,
    templates: Arc<TemplateStore>,
    workbench: Arc<Workbench>,
    rt: tokio::runtime::Handle,
    auth: Arc<AccountAuth>,
    state: RwLock<SyncState>,
    status_tx: watch::Sender<SyncStatus>,
    pass_lock: tokio::sync::Mutex<()>,
    started: AtomicBool,
    skills_invalidate: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl SyncService {
    pub fn new(
        paths: AppPaths,
        config: Arc<ConfigStore>,
        templates: Arc<TemplateStore>,
        workbench: Arc<Workbench>,
        rt: tokio::runtime::Handle,
        base_url: String,
    ) -> Arc<Self> {
        let st = load_state(&paths);
        let effective_url = if super::env_account_url().is_some() || base_url != super::DEFAULT_ACCOUNT_URL {
            base_url
        } else if let Some(saved) = st.server_url.as_deref().and_then(|s| super::validate_server_url(s).ok()) {
            saved
        } else {
            base_url
        };
        let auth = Arc::new(AccountAuth::new(
            config.clone(),
            effective_url,
            st.device_id.clone(),
            sync_dir(&paths).join("auth.lock"),
        ));
        let status = build_status(&st, false, SyncRunState::Idle, false);
        let (status_tx, _) = watch::channel(status);
        Arc::new(Self {
            paths,
            config,
            templates,
            workbench,
            rt,
            auth,
            state: RwLock::new(st),
            status_tx,
            pass_lock: tokio::sync::Mutex::new(()),
            started: AtomicBool::new(false),
            skills_invalidate: Mutex::new(None),
        })
    }

    pub fn set_skills_invalidate(&self, f: Arc<dyn Fn() + Send + Sync>) {
        *self.skills_invalidate.lock() = Some(f);
    }

    pub fn auth(&self) -> &Arc<AccountAuth> {
        &self.auth
    }

    pub fn server_url(&self) -> String {
        self.auth.base_url()
    }

    pub fn custom_server_url(&self) -> Option<String> {
        self.state.read().server_url.clone()
    }

    pub fn server_url_from_env(&self) -> bool {
        super::env_account_url().is_some()
    }

    pub fn set_server_url(&self, raw: &str) -> Result<String, String> {
        if self.server_url_from_env() {
            return Err(::djg_l10n::t!("当前通过环境变量 DAJIEGUO_ACCOUNT_URL 指定了服务地址，请取消环境变量后再修改")
                .to_string());
        }
        if self.auth.has_local_session() || self.state.read().account_id.is_some() {
            return Err(::djg_l10n::t!("请先退出当前账号，再修改同步服务地址").to_string());
        }
        let next_custom = if raw.trim().is_empty() { None } else { Some(super::validate_server_url(raw)?) };
        let effective = next_custom.clone().unwrap_or_else(|| super::DEFAULT_ACCOUNT_URL.to_string());
        let mut st = load_state(&self.paths);
        st.server_url = next_custom;
        save_state(&self.paths, &st).map_err(|e| e.to_string())?;
        self.auth.set_base_url(effective.clone());
        *self.state.write() = st;
        self.publish_status(SyncRunState::SignedOut);
        Ok(effective)
    }

    pub fn status(&self) -> SyncStatus {
        // UI 重绘热路径直接读取内存缓存，避免每帧同步读盘 state.json。
        let st = self.state.read().clone();
        let prev = self.status_tx.borrow().clone();
        let logged_in = self.auth.has_local_session();
        let base = if prev.run_state == SyncRunState::Syncing { SyncRunState::Syncing } else { SyncRunState::Idle };
        let mut s = build_status(&st, logged_in, base, self.dek().is_some());
        s.run_state = match s.run_state {
            SyncRunState::Syncing => SyncRunState::Syncing,
            _ if !logged_in => SyncRunState::SignedOut,
            _ if !s.paired => SyncRunState::NeedsPairing,
            _ if s.last_error.is_some() => SyncRunState::Error,
            _ if self.config.get().network.disable_background_requests => SyncRunState::Paused,
            _ => SyncRunState::Idle,
        };
        s
    }

    pub fn subscribe(&self) -> watch::Receiver<SyncStatus> {
        self.status_tx.subscribe()
    }

    pub fn state_snapshot(&self) -> SyncState {
        let st = load_state(&self.paths);
        *self.state.write() = st.clone();
        st
    }

    fn publish_status(&self, run_state: SyncRunState) {
        let st = self.state.read().clone();
        let logged_in = self.auth.has_local_session();
        let unlocked = self.dek().is_some();
        let effective = match run_state {
            SyncRunState::Idle if logged_in && !st.paired => SyncRunState::NeedsPairing,
            SyncRunState::Idle if logged_in && st.last_error.is_some() => SyncRunState::Error,
            SyncRunState::Idle if logged_in && self.config.get().network.disable_background_requests => {
                SyncRunState::Paused
            }
            SyncRunState::Idle if !logged_in => SyncRunState::SignedOut,
            other => other,
        };
        let next = build_status(&st, logged_in, effective, unlocked);
        if *self.status_tx.borrow() != next {
            self.status_tx.send_replace(next);
        }
    }

    fn save_and_publish(&self, st: SyncState, run_state: SyncRunState) -> io::Result<()> {
        save_state(&self.paths, &st)?;
        *self.state.write() = st;
        self.publish_status(run_state);
        Ok(())
    }

    pub fn start(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        self.rt.spawn(async move {
            let Some(s0) = weak.upgrade() else { return };
            let lock_path = sync_dir(&s0.paths).join("daemon.lock");
            drop(s0);
            let daemon_file = (|| -> Option<std::fs::File> {
                std::fs::create_dir_all(lock_path.parent()?).ok()?;
                let f = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(&lock_path)
                    .ok()?;
                f.try_lock().ok()?;
                Some(f)
            })();
            let Some(_daemon_guard) = daemon_file else {
                log::info!("另一个进程已持有同步后台锁，本进程仅提供手动同步");
                return;
            };

            if let Some(svc) = weak.upgrade() {
                svc.spawn_event_listener();
            }

            tokio::time::sleep(Duration::from_secs(4)).await;
            let mut last_config_rev = u64::MAX;
            let mut last_files_fp = 0u64;
            let mut dirty_since: Option<tokio::time::Instant> = None;
            let mut last_pass = tokio::time::Instant::now() - Duration::from_secs(120);

            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(svc) = weak.upgrade() else { break };
                if !svc.auth.has_local_session() {
                    last_config_rev = svc.config.revision();
                    dirty_since = None;
                    continue;
                }
                let current_rev = svc.config.revision();
                let files_fp = svc.local_files_fingerprint();
                if current_rev != last_config_rev || (last_files_fp != 0 && files_fp != last_files_fp) {
                    dirty_since = Some(tokio::time::Instant::now());
                }
                last_config_rev = current_rev;
                last_files_fp = files_fp;
                let st = load_state(&svc.paths);
                let can_auto = svc.auto_sync_allowed(&st);
                if !can_auto {
                    dirty_since = None;
                    if !matches!(svc.status().run_state, SyncRunState::Error) {
                        svc.publish_status(SyncRunState::Idle);
                    }
                    continue;
                }
                let quiet_due = dirty_since.is_some_and(|t| t.elapsed() >= Duration::from_secs(3));
                let periodic_due = last_pass.elapsed() >= Duration::from_secs(60);
                if !quiet_due && !periodic_due {
                    continue;
                }
                last_pass = tokio::time::Instant::now();
                match svc.run_pass(None, false).await {
                    Ok(msg) if !msg.is_empty() => {
                        dirty_since = None;
                        if load_state(&svc.paths).last_error.is_some() {
                            svc.publish_status(SyncRunState::Error);
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!("后台同步失败：{e}");
                        svc.publish_status(SyncRunState::Error);
                        tokio::time::sleep(Duration::from_secs(20)).await;
                    }
                }
            }
        });
    }

    /// 轻量探测本地 AGENTS.md、模板库、凭据文件、工作台数据库与技能目录（含子目录 SKILL.md）的 mtime，
    /// 使这些非 ConfigStore 改动也能触发防抖同步。
    fn local_files_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let hub = effective_hub_dir(&self.paths, &self.config.get().skills);
        let wb = self.paths.home.join("workbench").join("state.sqlite3");
        let files = [
            self.paths.global_instructions(),
            self.paths.templates_file(),
            self.paths.credentials_file(),
            wb,
            hub.clone(),
        ];
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for f in files {
            f.hash(&mut h);
            if let Ok(meta) = std::fs::metadata(&f) {
                meta.len().hash(&mut h);
                if let Ok(m) = meta.modified() {
                    m.hash(&mut h);
                }
            }
        }
        // 纳入技能子目录内 SKILL.md 的元数据，修改已有技能内容也会触发同步。
        if let Ok(entries) = std::fs::read_dir(&hub) {
            let mut skill_files: Vec<std::path::PathBuf> =
                entries.flatten().map(|e| e.path().join("SKILL.md")).filter(|p| p.is_file()).collect();
            skill_files.sort();
            for sf in skill_files {
                sf.hash(&mut h);
                if let Ok(meta) = std::fs::metadata(&sf) {
                    meta.len().hash(&mut h);
                    if let Ok(m) = meta.modified() {
                        m.hash(&mut h);
                    }
                }
            }
        }
        h.finish()
    }

    fn auto_sync_allowed(&self, st: &SyncState) -> bool {
        st.account_id.is_some()
            && st.paired
            && (st.categories.models || st.categories.agent || st.categories.files || st.categories.secrets)
            && self.auth.has_local_session()
            && !self.config.get().network.disable_background_requests
    }

    fn spawn_event_listener(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        self.rt.spawn(async move {
            let mut err_streak: u32 = 0;
            loop {
                let Some(svc) = weak.upgrade() else { break };
                let st = load_state(&svc.paths);
                if !svc.auto_sync_allowed(&st) {
                    drop(svc);
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
                let path = format!("/sync/v1/events?since_seq={}&timeout_ms=20000", st.cursor);
                let res = svc.auth.authed_value(reqwest::Method::GET, &path, None, Duration::from_secs(30)).await;
                match res {
                    Ok(v) => {
                        err_streak = 0;
                        let seq = v.get("seq").and_then(|x| x.as_u64()).unwrap_or(st.cursor);
                        let st_now = load_state(&svc.paths);
                        let epoch_changed = st_now.cloud_epoch != 0
                            && v.get("epoch").and_then(|x| x.as_u64()).is_some_and(|ep| ep != st_now.cloud_epoch);
                        if (seq > st.cursor || epoch_changed) && svc.auto_sync_allowed(&st_now) {
                            match svc.run_pass(None, false).await {
                                Err(_) => {
                                    err_streak = err_streak.saturating_add(1);
                                    let wait_secs = (8u64 << err_streak.min(3)).min(60);
                                    drop(svc);
                                    tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                                }
                                Ok(msg) if msg.is_empty() => {
                                    // 另一手动/自动 pass 持有锁导致本次 try_lock 跳过：服务端仍 seq>cursor 会立即回包，必须歇一下防空转
                                    drop(svc);
                                    tokio::time::sleep(Duration::from_millis(800)).await;
                                }
                                Ok(_) => {
                                    err_streak = 0;
                                }
                            }
                        } else if !svc.auto_sync_allowed(&st_now) {
                            drop(svc);
                            tokio::time::sleep(Duration::from_secs(2)).await;
                        }
                    }
                    Err(AuthError::SignedOut(_)) => {
                        err_streak = 0;
                        drop(svc);
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                    Err(_) => {
                        err_streak = err_streak.saturating_add(1);
                        let wait_secs = (5u64 << err_streak.min(4)).min(60);
                        drop(svc);
                        tokio::time::sleep(Duration::from_secs(wait_secs)).await;
                    }
                }
            }
        });
    }

    pub fn sync_now(self: &Arc<Self>) -> tokio::task::JoinHandle<Result<String, String>> {
        let this = self.clone();
        self.rt.spawn(async move {
            let r = this.run_pass(None, true).await;
            let has_err = load_state(&this.paths).last_error.is_some();
            this.publish_status(match &r {
                Ok(_) if !has_err => SyncRunState::Idle,
                _ => SyncRunState::Error,
            });
            r
        })
    }

    pub fn pair(self: &Arc<Self>, choice: PairChoice) -> tokio::task::JoinHandle<Result<String, String>> {
        let this = self.clone();
        self.rt.spawn(async move {
            let r = this.run_pass(Some(choice), true).await;
            let has_err = load_state(&this.paths).last_error.is_some();
            this.publish_status(match &r {
                Ok(_) if !has_err => SyncRunState::Idle,
                _ => SyncRunState::Error,
            });
            r
        })
    }

    pub fn prepare_browser_login(self: &Arc<Self>) -> PrepareLoginHandle {
        let this = self.clone();
        self.rt.spawn(async move {
            let (url, inner) = this.auth.begin_browser_login().await.map_err(|e| e.to_string())?;
            let me = this.clone();
            let wrapped = tokio::spawn(async move {
                let tr = inner.await.map_err(|e| e.to_string())?.map_err(|e| e.to_string())?;
                let profile = me.auth.profile_for_access_token(&tr.access_token).await.map_err(|e| e.to_string())?;
                me.complete_login(&tr, &profile).await?;
                Ok(profile)
            });
            Ok((url, wrapped))
        })
    }

    pub fn login_with_code(self: &Arc<Self>, code: String) -> tokio::task::JoinHandle<Result<AccountProfile, String>> {
        let this = self.clone();
        self.rt.spawn(async move {
            let tr = this.auth.login_with_code_tokens(&code).await.map_err(|e| e.to_string())?;
            let profile = this.auth.profile_for_access_token(&tr.access_token).await.map_err(|e| e.to_string())?;
            this.complete_login(&tr, &profile).await?;
            Ok(profile)
        })
    }

    /// 先验证完新 token 对应的用户资料，再在 pass_lock + op.lock 内提交 token 与账号绑定状态，消除串号窗口。
    async fn complete_login(&self, tr: &TokenResponse, profile: &AccountProfile) -> Result<(), String> {
        let _pass_guard = self.pass_lock.lock().await;
        let _op_file = self.op_file_lock().await?;
        let mut st = load_state(&self.paths);
        let account_changed = st.account_id.as_deref() != Some(profile.id.as_str());
        bind_account(&mut st, &profile.id, &profile.label);
        if account_changed {
            let _ = self.config.credentials().remove_force(super::CRED_DEK);
            st.categories.secrets = false;
        }
        st.last_error = None;
        self.auth.commit_tokens(tr).await.map_err(|e| e.to_string())?;
        self.save_and_publish(st, SyncRunState::Idle).map_err(|e| e.to_string())
    }

    pub fn logout(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let this = self.clone();
        self.rt.spawn(async move {
            let _pass_guard = this.pass_lock.lock().await;
            let _op_file = this.op_file_lock().await.ok();
            this.auth.logout().await;
            let mut st = load_state(&this.paths);
            unbind_account(&mut st);
            let _ = this.save_and_publish(st, SyncRunState::SignedOut);
        })
    }

    pub fn set_categories(self: &Arc<Self>, cats: SyncCategories) -> tokio::task::JoinHandle<Result<(), String>> {
        let this = self.clone();
        self.rt.spawn(async move {
            let _pass_guard = this.pass_lock.lock().await;
            let _op_file = this.op_file_lock().await?;
            let mut st = load_state(&this.paths);
            let newly_on = (cats.models && !st.categories.models)
                || (cats.agent && !st.categories.agent)
                || (cats.files && !st.categories.files)
                || (cats.secrets && !st.categories.secrets);
            if newly_on {
                st.cursor = 0;
            }
            st.deferred.retain(|k, _| cats.enabled_for_key(k));
            st.categories = cats;
            this.save_and_publish(st, SyncRunState::Idle).map_err(|e| e.to_string())
        })
    }

    pub fn list_devices(&self) -> tokio::task::JoinHandle<Result<Vec<AccountDevice>, String>> {
        let auth = self.auth.clone();
        self.rt.spawn(async move { auth.list_devices().await.map_err(|e| e.to_string()) })
    }

    pub fn revoke_device(self: &Arc<Self>, device_id: String) -> tokio::task::JoinHandle<Result<(), String>> {
        let this = self.clone();
        self.rt.spawn(async move {
            this.auth.revoke_device(&device_id).await.map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    pub fn delete_cloud_data(self: &Arc<Self>) -> tokio::task::JoinHandle<Result<(), String>> {
        let this = self.clone();
        self.rt.spawn(async move {
            let _pass_guard = this.pass_lock.lock().await;
            let val = this
                .auth
                .authed_value(reqwest::Method::DELETE, "/sync/v1", None, Duration::from_secs(30))
                .await
                .map_err(|e| e.to_string())?;
            let epoch = val.get("epoch").and_then(|v| v.as_u64());
            let reset_seq = val.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
            let _op_file = this.op_file_lock().await?;
            let _ = this.config.credentials().remove_force(super::CRED_DEK);
            let mut st = load_state(&this.paths);
            st.cursor = reset_seq;
            if let Some(ep) = epoch {
                st.cloud_epoch = ep;
            }
            st.shadow.clear();
            st.secret_shadow.clear();
            st.deferred.clear();
            st.categories.secrets = false;
            st.paired = false;
            st.last_error = None;
            st.last_note = Some(::djg_l10n::t!("云端同步数据已删除，本机配置已保留").to_string());
            this.save_and_publish(st, SyncRunState::NeedsPairing).map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    fn dek(&self) -> Option<[u8; 32]> {
        crypto::dek_from_stored(&self.config.credentials().get(super::CRED_DEK)?)
    }

    pub fn enable_secret_sync(self: &Arc<Self>, passphrase: String) -> tokio::task::JoinHandle<Result<(), String>> {
        let this = self.clone();
        self.rt.spawn(async move {
            let account_id = this.auth.current_token_user_id().await.map_err(|e| e.to_string())?;
            let initial_state = load_state(&this.paths);
            if initial_state.account_id.is_some() && initial_state.account_id.as_deref() != Some(account_id.as_str()) {
                return Err(::djg_l10n::t!("本机登录凭据与同步状态所属账号不一致，请重新登录后再操作").to_string());
            }
            let existing: Value = this
                .auth
                .authed_value(reqwest::Method::GET, "/sync/v1/keys", None, Duration::from_secs(30))
                .await
                .map_err(|e| e.to_string())?;
            let parsed: KeyEnvelopeResponse =
                serde_json::from_value(existing).map_err(|_| ::djg_l10n::t!("读取云端密钥包失败").to_string())?;
            let dek = match parsed.key {
                Some(env) => {
                    let salt_vec = crypto::b64_decode(&env.salt)?;
                    let salt: [u8; 16] =
                        salt_vec.try_into().map_err(|_| ::djg_l10n::t!("云端密钥盐长度不正确").to_string())?;
                    let kek = crypto::derive_kek(passphrase, salt).await?;
                    crypto::unwrap_dek(&kek, &env.wrapped_dek, &account_id)?
                }
                None => {
                    let salt = crypto::generate_salt();
                    let dek = zeroize::Zeroizing::new(crypto::generate_dek());
                    let kek = crypto::derive_kek(passphrase, salt).await?;
                    let body = serde_json::json!({
                        "salt": crypto::b64_encode(&salt),
                        "wrapped_dek": crypto::wrap_dek(&kek, &dek, &account_id),
                        "replace": false,
                    });
                    let put_res = this
                        .auth
                        .authed_value(reqwest::Method::PUT, "/sync/v1/keys", Some(body), Duration::from_secs(30))
                        .await;
                    if let Err(AuthError::Server { status: 409, .. }) = put_res {
                        return Err(::djg_l10n::t!("另一台设备刚刚设置了密钥同步，请重试一次").to_string());
                    }
                    put_res.map_err(|e| e.to_string())?;
                    dek
                }
            };
            let _pass_guard = this.pass_lock.lock().await;
            let _op_file = this.op_file_lock().await?;
            let mut st = load_state(&this.paths);
            if st.account_id.as_deref() != Some(account_id.as_str())
                || this.auth.current_token_user_id().await.map_err(|e| e.to_string())? != account_id
            {
                return Err(::djg_l10n::t!("设置密钥同步期间账号已切换，请在新账号下重新开启").to_string());
            }
            this.config
                .credentials()
                .set_force(super::CRED_DEK, &crypto::dek_to_stored(&dek))
                .map_err(|e| e.to_string())?;
            if !st.categories.secrets {
                st.categories.secrets = true;
                st.cursor = 0;
            }
            st.secret_shadow.clear();
            st.deferred.retain(|k, _| !k.starts_with("secret:"));
            this.save_and_publish(st, SyncRunState::Idle).map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    pub fn disable_secret_sync(self: &Arc<Self>) -> tokio::task::JoinHandle<Result<(), String>> {
        let this = self.clone();
        self.rt.spawn(async move {
            let _pass_guard = this.pass_lock.lock().await;
            let _op_file = this.op_file_lock().await?;
            let mut st = load_state(&this.paths);
            st.categories.secrets = false;
            st.deferred.retain(|k, _| !k.starts_with("secret:"));
            this.save_and_publish(st, SyncRunState::Idle).map_err(|e| e.to_string())
        })
    }

    async fn op_file_lock(&self) -> Result<std::fs::File, String> {
        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || -> io::Result<std::fs::File> {
            let dir = sync_dir(&paths);
            std::fs::create_dir_all(&dir)?;
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join("op.lock"))?;
            crate::atomic::lock_with_grace(&f, Duration::from_secs(20))?;
            Ok(f)
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|_| ::djg_l10n::t!("另一个进程正在同步，请稍后重试").to_string())
    }

    /// 提取本地可同步项；超出单条值上限或非法键的本机项归入 `unsyncable`，绝不误当删除推墓碑。
    fn extract_all_local(&self, cats: &SyncCategories) -> (BTreeMap<String, Value>, BTreeSet<String>) {
        let cfg = self.config.get();
        let hub = effective_hub_dir(&self.paths, &cfg.skills);
        let mut map = extract_config(&cfg, cats);
        let (asset_map, mut unsyncable) =
            assets::extract_assets(&self.paths, &self.templates, &self.workbench, cats, &hub);
        for (k, v) in asset_map {
            map.insert(k, v);
        }
        map.retain(|k, v| {
            let ok = valid_item_key(k) && value_fits(v);
            if !ok {
                unsyncable.insert(k.clone());
            }
            ok
        });
        (map, unsyncable)
    }

    async fn run_pass(&self, pair_choice: Option<PairChoice>, manual: bool) -> Result<String, String> {
        let is_auto = pair_choice.is_none() && !manual;
        let _pass_guard = if is_auto {
            match self.pass_lock.try_lock() {
                Ok(g) => g,
                Err(_) => return Ok(String::new()),
            }
        } else {
            self.pass_lock.lock().await
        };
        let _op_file = self.op_file_lock().await?;
        self.publish_status(SyncRunState::Syncing);
        let result = self.run_pass_locked(pair_choice, manual).await;
        if let Err(ref msg) = result {
            let mut st = load_state(&self.paths);
            st.last_error = Some(msg.clone());
            let _ = save_state(&self.paths, &st);
            *self.state.write() = st;
            self.publish_status(SyncRunState::Error);
        }
        result
    }

    async fn run_pass_locked(&self, pair_choice: Option<PairChoice>, manual: bool) -> Result<String, String> {
        if !self.auth.has_local_session() {
            return Err(::djg_l10n::t!("尚未登录账号").to_string());
        }
        let mut st = load_state(&self.paths);
        // 每次同步前核对当前 access token 的 sub 与 state.account_id 一致，跨进程/异常切换账号也绝不会串号同步。
        let token_uid = self.auth.current_token_user_id().await.map_err(|e| e.to_string())?;
        if let Some(bound) = st.account_id.as_deref() {
            if bound != token_uid {
                return Err(::djg_l10n::t!("本机登录凭据与同步状态所属账号不一致，请重新登录后再同步").to_string());
            }
        } else {
            let profile = self.auth.fetch_profile().await.map_err(|e| e.to_string())?;
            if profile.id != token_uid {
                return Err(::djg_l10n::t!("账号资料与登录令牌不匹配，请重新登录").to_string());
            }
            bind_account(&mut st, &profile.id, &profile.label);
        }

        let pairing = if st.paired { pair_choice } else { Some(pair_choice.unwrap_or(PairChoice::MergeLocalWins)) };
        let cats = st.categories.clone();
        let account_id = token_uid;

        // 1. 分页拉取增量变更，并把上次未成功处理的 deferred 项合并回工作集（游标推进也不会漏项）。
        let mut cursor = st.cursor;
        let mut work_map: BTreeMap<String, WireItem> =
            st.deferred.iter().filter(|(k, _)| cats.enabled_for_key(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
        let mut pull_completed = false;
        for page_idx in 0..MAX_PULL_PAGES {
            let prev_cursor = cursor;
            let url = format!("/sync/v1/pull?cursor={cursor}&limit={PULL_PAGE_LIMIT}");
            let raw = self
                .auth
                .authed_value(reqwest::Method::GET, &url, None, Duration::from_secs(30))
                .await
                .map_err(|e| e.to_string())?;
            let page: PullResponse =
                serde_json::from_value(raw).map_err(|e| ::djg_l10n::t!("解析同步拉取响应失败：{e}"; e: e))?;
            let page_epoch = page.epoch.max(1);
            if st.cloud_epoch != 0 && st.cloud_epoch != page_epoch {
                reset_for_new_epoch(
                    &mut st,
                    page_epoch,
                    page.reset_seq,
                    ::djg_l10n::t!("云端同步数据已被重置，本机配置未改动，请重新选择首次同步方式"),
                );
                let _ = self.config.credentials().remove_force(super::CRED_DEK);
                self.save_and_publish(st, SyncRunState::NeedsPairing).map_err(|e| e.to_string())?;
                return Ok(::djg_l10n::t!("云端同步数据已被重置，本机配置保持不变，请重新选择首次同步方式").to_string());
            }
            if page_idx == 0 && st.cloud_epoch == 0 {
                st.cloud_epoch = page_epoch;
            }
            for item in page.items {
                if item.rev > prev_cursor {
                    work_map.insert(item.key.clone(), item);
                }
            }
            if page.has_more {
                if page.next_cursor <= prev_cursor {
                    return Err(::djg_l10n::t!("同步服务端分页游标未前进，已中止本轮以避免丢数据").to_string());
                }
                cursor = page.next_cursor;
            } else {
                cursor = cursor.max(page.next_cursor);
                pull_completed = true;
                break;
            }
        }
        if !pull_completed {
            return Err(::djg_l10n::t!("本轮待拉取变更过多，未推进游标，请稍后重试").to_string());
        }

        // 2. 普通配置与资产项合并（本机超限/不可同步项隔离，既不推删除也不让远端覆盖）。
        let secret_remote: Vec<WireItem> =
            work_map.values().filter(|i| i.key.starts_with("secret:")).cloned().collect();
        let normal_work: Vec<WireItem> =
            work_map.into_values().filter(|i| !i.key.starts_with("secret:") && cats.enabled_for_key(&i.key)).collect();
        let remote_lookup: BTreeMap<String, WireItem> =
            normal_work.iter().map(|i| (i.key.clone(), i.clone())).collect();

        let (local_before, unsyncable_before) = self.extract_all_local(&cats);
        let remote_for_plan: Vec<WireItem> =
            normal_work.iter().filter(|i| !unsyncable_before.contains(&i.key)).cloned().collect();
        let mut next_deferred: BTreeMap<String, WireItem> = normal_work
            .iter()
            .filter(|i| unsyncable_before.contains(&i.key))
            .map(|i| (i.key.clone(), i.clone()))
            .collect();

        let mut plan = plan_merge(&st.shadow, &local_before, &remote_for_plan, &cats, pairing, false);
        let mut config_take = Vec::new();
        let mut asset_take = Vec::new();
        for (k, v) in &plan.take_remote {
            if assets::is_asset_key(k) {
                asset_take.push((k.clone(), v.clone()));
            } else {
                config_take.push((k.clone(), v.clone()));
            }
        }
        let mut applied_remote_keys = apply_take_remote_to_config(&self.config, &config_take, &cats);
        let hub = effective_hub_dir(&self.paths, &self.config.get().skills);
        let mut skills_changed = false;
        for (k, v) in &asset_take {
            if assets::apply_asset_item(k, v.as_ref(), &self.paths, &self.templates, &self.workbench, &cats, &hub) {
                applied_remote_keys.insert(k.clone());
                if k.starts_with("skill:") {
                    skills_changed = true;
                }
            } else {
                log::warn!("应用远端资产项被拒绝或失败：{k}");
            }
        }
        if skills_changed {
            self.invalidate_skills();
        }

        let local_after_take = self.extract_all_local(&cats).0;
        for (k, _) in &plan.take_remote {
            if let Some(sh) = plan.shadow_after.get_mut(k) {
                sh.value = local_after_take.get(k).cloned();
            }
            if !applied_remote_keys.contains(k)
                && let Some(item) = remote_lookup.get(k)
            {
                // 本地暂未接受（校验拒绝/写盘失败/超限）：记入 deferred 下轮重试，同时影子记本地实际值避免误判成本地删除反推。
                next_deferred.insert(k.clone(), item.clone());
            }
        }

        let (local_now_for_push, mut unsyncable_all) = self.extract_all_local(&cats);
        unsyncable_all.extend(unsyncable_before);
        collect_local_deltas(&plan.shadow_after, &local_now_for_push, &plan.remote_keys, &cats, &mut plan.push);

        let mut next_shadow = plan.shadow_after;
        let mut push_map = std::mem::take(&mut plan.push);
        push_map.retain(|k, (_, v)| {
            cats.enabled_for_key(k)
                && !k.starts_with("secret:")
                && !unsyncable_all.contains(k)
                && valid_item_key(k)
                && v.as_ref().is_none_or(value_fits)
        });
        let mut total_pushed = 0usize;
        let mut conflicts_seen = Vec::new();

        for _round in 0..MAX_PUSH_ROUNDS {
            if push_map.is_empty() {
                break;
            }
            let items: Vec<PushItemWire> = push_map
                .iter()
                .map(|(k, (base_rev, val))| PushItemWire {
                    key: k.clone(),
                    base_rev: *base_rev,
                    deleted: val.is_none(),
                    value: val.clone(),
                })
                .collect();
            let mut pushed_snapshot: BTreeMap<String, Option<Value>> = BTreeMap::new();
            for it in &items {
                pushed_snapshot.insert(it.key.clone(), it.value.clone());
            }

            let mut applied = Vec::new();
            let mut conflicts = Vec::new();
            for chunk in build_push_chunks(items) {
                let body = json!({ "device_id": st.device_id, "items": chunk });
                let resp_val = self
                    .auth
                    .authed_value(reqwest::Method::POST, "/sync/v1/push", Some(body), Duration::from_secs(45))
                    .await
                    .map_err(|e| e.to_string())?;
                let resp: PushResponse =
                    serde_json::from_value(resp_val).map_err(|e| ::djg_l10n::t!("解析同步推送响应失败：{e}"; e: e))?;
                applied.extend(resp.applied);
                conflicts.extend(resp.conflicts);
            }

            let mut applied_keys = BTreeSet::new();
            for a in applied {
                // 只认本次实际发送过的 key，防止异常回执污染影子表
                if let Some(snap) = pushed_snapshot.get(&a.key) {
                    next_shadow.insert(a.key.clone(), ShadowEntry { rev: a.rev, value: snap.clone() });
                    applied_keys.insert(a.key);
                    total_pushed += 1;
                }
            }
            // 冲突只处理本次推送涉及的 key，按 key 去重
            let mut conflict_dedup: BTreeMap<String, WireItem> = BTreeMap::new();
            for c in conflicts {
                if pushed_snapshot.contains_key(&c.key)
                    && cats.enabled_for_key(&c.key)
                    && !c.key.starts_with("secret:")
                    && !unsyncable_all.contains(&c.key)
                {
                    conflicts_seen.push(c.key.clone());
                    conflict_dedup.insert(c.key.clone(), c);
                }
            }
            let conflicts: Vec<WireItem> = conflict_dedup.into_values().collect();
            push_map.retain(|k, _| !applied_keys.contains(k));
            if conflicts.is_empty() {
                break;
            }

            let (local_for_retry, mut retry_unsyncable) = self.extract_all_local(&cats);
            retry_unsyncable.extend(unsyncable_all.iter().cloned());
            let retry = plan_conflict_all(&next_shadow, &local_for_retry, &conflicts, &cats, &retry_unsyncable);
            let removed_shadow: BTreeSet<String> = retry.shadow_remove.iter().cloned().collect();
            for k in &retry.shadow_remove {
                next_shadow.remove(k);
            }

            let mut cfg_ops = Vec::new();
            let mut failed_conflict_keys = BTreeSet::new();
            let conflict_lookup: BTreeMap<&str, &WireItem> = conflicts.iter().map(|c| (c.key.as_str(), c)).collect();
            for (k, v) in &retry.plan.take_remote {
                if assets::is_asset_key(k) {
                    let ok = assets::apply_asset_item(
                        k,
                        v.as_ref(),
                        &self.paths,
                        &self.templates,
                        &self.workbench,
                        &cats,
                        &hub,
                    );
                    if !ok {
                        log::warn!("应用冲突远端资产项失败：{k}");
                        failed_conflict_keys.insert(k.clone());
                        if let Some(item) = conflict_lookup.get(k.as_str()) {
                            next_deferred.insert(k.clone(), (*item).clone());
                        }
                    } else if k.starts_with("skill:") {
                        skills_changed = true;
                    }
                } else {
                    cfg_ops.push((k.clone(), v.clone()));
                }
            }
            let applied_conflict_cfg = apply_take_remote_to_config(&self.config, &cfg_ops, &cats);
            for (k, _) in &cfg_ops {
                if !applied_conflict_cfg.contains(k) {
                    failed_conflict_keys.insert(k.clone());
                    if let Some(item) = conflict_lookup.get(k.as_str()) {
                        next_deferred.insert(k.clone(), (*item).clone());
                    }
                }
            }
            if skills_changed {
                self.invalidate_skills();
            }
            let local_after_conflict = self.extract_all_local(&cats).0;
            for (k, sh) in &retry.plan.shadow_after {
                if removed_shadow.contains(k) || failed_conflict_keys.contains(k) {
                    continue;
                }
                let mut sh = sh.clone();
                if retry.plan.take_remote.iter().any(|(tk, _)| tk == k) {
                    sh.value = local_after_conflict.get(k).cloned();
                }
                if !retry.plan.push.contains_key(k) {
                    next_shadow.insert(k.clone(), sh);
                }
            }
            push_map = retry.plan.push;
            for (k, v) in retry.extra_push {
                push_map.insert(k, v);
            }
            push_map.retain(|k, (_, v)| {
                cats.enabled_for_key(k)
                    && !k.starts_with("secret:")
                    && !retry_unsyncable.contains(k)
                    && valid_item_key(k)
                    && v.as_ref().is_none_or(value_fits)
            });
        }

        // 3. 可选 E2EE 密钥同步：失败项进 deferred，游标推进也不丢
        let remaining_push = push_map.len();
        let mut has_issues = false;
        let mut note = if !next_deferred.is_empty() {
            has_issues = true;
            ::djg_l10n::t!("部分远端项暂未能在本机应用，已保留待下轮重试（{} 项）", next_deferred.len())
        } else if remaining_push > 0 {
            has_issues = true;
            ::djg_l10n::t!("部分本机变更因并发冲突尚未完成推送（{} 项），将在下轮同步继续", remaining_push)
        } else if conflicts_seen.is_empty() {
            ::djg_l10n::t!("同步完成（本次推送 {} 项）", total_pushed)
        } else {
            ::djg_l10n::t!("已按最新同步顺序自动合并 {} 个并发修改项", conflicts_seen.len())
        };
        if cats.secrets {
            match self.dek() {
                Some(dek) => match self.sync_secrets(&account_id, &dek, &secret_remote, &mut st.secret_shadow).await {
                    Ok((s_pulled, s_pushed, unhandled)) => {
                        total_pushed += s_pushed;
                        let failed_count = unhandled.len();
                        for (k, item) in unhandled {
                            next_deferred.insert(k, item);
                        }
                        if failed_count > 0 {
                            has_issues = true;
                            note = ::djg_l10n::t!("密钥部分同步完成（拉取 {s_pulled} 项、推送 {s_pushed} 项，另有 {failed_count} 项待重试）"; s_pulled: s_pulled, s_pushed: s_pushed, failed_count: failed_count);
                        } else if !has_issues {
                            note = ::djg_l10n::t!("配置与密钥同步完成（密钥拉取 {s_pulled} 项、推送 {s_pushed} 项）"; s_pulled: s_pulled, s_pushed: s_pushed);
                        }
                    }
                    Err(e) => {
                        log::warn!("密钥同步失败：{e}");
                        for item in &secret_remote {
                            if creds_key_valid(&item.key) {
                                next_deferred.entry(item.key.clone()).or_insert_with(|| item.clone());
                            }
                        }
                        has_issues = true;
                        note = e;
                    }
                },
                None => {
                    for item in &secret_remote {
                        if creds_key_valid(&item.key) {
                            next_deferred.entry(item.key.clone()).or_insert_with(|| item.clone());
                        }
                    }
                    has_issues = true;
                    note = ::djg_l10n::t!("密钥同步已开启但本机尚未解锁，请先在「账号与同步」输入同步口令解锁")
                        .to_string();
                }
            }
        }

        if skills_changed {
            self.invalidate_skills();
        }
        next_shadow.retain(|k, _| !k.starts_with("secret:"));
        st.deferred = next_deferred;
        st.shadow = next_shadow;
        st.cursor = cursor;
        if pairing.is_some() || manual {
            st.paired = true;
        }
        st.last_sync_ms = chrono::Utc::now().timestamp_millis();
        st.last_error = if has_issues { Some(note.clone()) } else { None };
        st.last_note = Some(note);
        st.conflicts = conflicts_seen.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
        let rs = if has_issues { SyncRunState::Error } else { SyncRunState::Idle };
        self.save_and_publish(st, rs).map_err(|e| e.to_string())?;
        Ok(::djg_l10n::t!("同步完成（本次推送 {} 项）", total_pushed))
    }

    fn invalidate_skills(&self) {
        if let Some(f) = self.skills_invalidate.lock().as_ref() {
            f();
        }
    }

    async fn sync_secrets(
        &self,
        account_id: &str,
        dek: &[u8; 32],
        secret_remote: &[WireItem],
        secret_shadow: &mut BTreeMap<String, SecretShadow>,
    ) -> Result<(usize, usize, BTreeMap<String, WireItem>), String> {
        let creds = self.config.credentials();
        creds.refresh_now();
        if creds.status() != CredentialStatus::Ready {
            return Err(::djg_l10n::t!("本机密钥文件当前不可读取，已暂停密钥同步以免误删云端密钥").to_string());
        }
        let local_plain: BTreeMap<String, String> =
            creds.all().into_iter().filter(|(k, _)| !k.starts_with("account:")).collect();
        secret_shadow.retain(|k, _| creds_key_valid(k));

        let mut unhandled: BTreeMap<String, WireItem> = BTreeMap::new();
        let mut secret_push: BTreeMap<String, (u64, Option<String>)> = BTreeMap::new();
        let mut to_apply_local: Vec<(String, Option<String>, u64)> = Vec::new();
        let mut valid_remote_keys = BTreeSet::new();

        for item in secret_remote {
            if !creds_key_valid(&item.key) {
                continue;
            }
            valid_remote_keys.insert(item.key.clone());
            let remote_plain = match item.value_opt() {
                Some(v) => match crypto::decrypt_secret_value(dek, &secret_aad(account_id, &item.key), &v) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        log::warn!("密钥条目解密失败（保留待重试）：{} {e}", item.key);
                        unhandled.insert(item.key.clone(), item.clone());
                        continue;
                    }
                },
                None => None,
            };
            let remote_h = remote_plain.as_deref().map(|s| crypto::sha256_hex(s.as_bytes()));
            let cred_key = &item.key["secret:cred:".len()..];
            let local_cur = local_plain.get(cred_key).cloned();
            let local_h = local_cur.as_deref().map(|s| crypto::sha256_hex(s.as_bytes()));
            let base_h = secret_shadow.get(&item.key).and_then(|s| s.plain_hash.clone());

            let base_v = base_h.as_ref().map(|s| json!(s));
            let local_v = local_h.as_ref().map(|s| json!(s));
            let remote_v = remote_h.as_ref().map(|s| json!(s));
            match decide(base_v.as_ref(), local_v.as_ref(), remote_v.as_ref(), true) {
                MergeAction::TakeRemote(_) => to_apply_local.push((item.key.clone(), remote_plain, item.rev)),
                MergeAction::PushLocal(_) => {
                    secret_push.insert(item.key.clone(), (item.rev, local_cur));
                }
                MergeAction::Noop => {
                    secret_shadow.insert(item.key.clone(), SecretShadow { rev: item.rev, plain_hash: local_h });
                }
            }
        }

        let mut pulled = 0usize;
        let remote_item_by_key: BTreeMap<&str, &WireItem> = secret_remote.iter().map(|i| (i.key.as_str(), i)).collect();
        for (key, plain_opt, rev) in to_apply_local {
            let cred_key = &key["secret:cred:".len()..];
            let write_res = match &plain_opt {
                Some(p) => creds.set(cred_key, p),
                None => creds.remove(cred_key),
            };
            match write_res {
                Ok(()) => {
                    let h = plain_opt.as_deref().map(|s| crypto::sha256_hex(s.as_bytes()));
                    secret_shadow.insert(key, SecretShadow { rev, plain_hash: h });
                    pulled += 1;
                }
                Err(e) => {
                    log::warn!("密钥写回本地被拒绝，留待下轮重试：{e}");
                    if let Some(item) = remote_item_by_key.get(key.as_str()) {
                        unhandled.insert(key, (*item).clone());
                    }
                }
            }
        }

        let mut skipped_invalid_local = false;
        for (ck, plain) in &local_plain {
            let key = format!("secret:cred:{ck}");
            if !creds_key_valid(&key) {
                skipped_invalid_local = true;
                continue;
            }
            if valid_remote_keys.contains(&key) {
                continue;
            }
            let h = crypto::sha256_hex(plain.as_bytes());
            if secret_shadow.get(&key).map(|s| &s.plain_hash) != Some(&Some(h)) {
                let rev = secret_shadow.get(&key).map(|s| s.rev).unwrap_or(0);
                secret_push.entry(key).or_insert((rev, Some(plain.clone())));
            }
        }
        if skipped_invalid_local {
            log::warn!("部分凭据键含不支持同步的字符，已跳过（不影响其余密钥同步）");
        }

        for (item_key, sh) in secret_shadow.iter() {
            if !creds_key_valid(item_key) {
                continue;
            }
            if sh.plain_hash.is_some() && !valid_remote_keys.contains(item_key) {
                let ck = &item_key["secret:cred:".len()..];
                if !local_plain.contains_key(ck) {
                    secret_push.entry(item_key.clone()).or_insert((sh.rev, None));
                }
            }
        }

        let mut pushed = 0usize;
        for _round in 0..MAX_PUSH_ROUNDS {
            // 加密后体积超服务端单值上限的密钥不毒化整批，留到本地缩减后再推
            secret_push.retain(|k, (_, plain_opt)| {
                let fits = plain_opt
                    .as_ref()
                    .map(|p| value_fits(&crypto::encrypt_secret_value(dek, &secret_aad(account_id, k), p)))
                    .unwrap_or(true);
                if !fits {
                    log::warn!("单条密钥密文超过服务端上限，跳过同步：{k}");
                }
                fits
            });
            if secret_push.is_empty() {
                break;
            }
            let mut wire_items = Vec::new();
            let mut snapshot_plain: BTreeMap<String, Option<String>> = BTreeMap::new();
            for (k, (rev, plain_opt)) in &secret_push {
                let val = plain_opt.as_ref().map(|p| crypto::encrypt_secret_value(dek, &secret_aad(account_id, k), p));
                snapshot_plain.insert(k.clone(), plain_opt.clone());
                wire_items.push(PushItemWire {
                    key: k.clone(),
                    base_rev: *rev,
                    deleted: plain_opt.is_none(),
                    value: val,
                });
            }
            let mut applied = Vec::new();
            let mut conflicts = Vec::new();
            for chunk in build_push_chunks(wire_items) {
                let body = json!({ "device_id": self.state.read().device_id, "items": chunk });
                let resp_val = self
                    .auth
                    .authed_value(reqwest::Method::POST, "/sync/v1/push", Some(body), Duration::from_secs(45))
                    .await
                    .map_err(|e| e.to_string())?;
                let resp: PushResponse = serde_json::from_value(resp_val).map_err(|e| e.to_string())?;
                applied.extend(resp.applied);
                conflicts.extend(resp.conflicts);
            }
            let mut applied_keys = BTreeSet::new();
            for a in applied {
                if let Some(snap) = snapshot_plain.get(&a.key) {
                    let h = snap.as_ref().map(|s| crypto::sha256_hex(s.as_bytes()));
                    secret_shadow.insert(a.key.clone(), SecretShadow { rev: a.rev, plain_hash: h });
                    applied_keys.insert(a.key);
                    pushed += 1;
                }
            }
            secret_push.retain(|k, _| !applied_keys.contains(k));
            let mut conflict_map: BTreeMap<String, WireItem> = BTreeMap::new();
            for c in conflicts {
                if snapshot_plain.contains_key(&c.key) && creds_key_valid(&c.key) {
                    conflict_map.insert(c.key.clone(), c);
                }
            }
            if conflict_map.is_empty() {
                break;
            }
            secret_push.clear();
            for (_, c) in conflict_map {
                let remote_plain = match c.value_opt() {
                    Some(v) => match crypto::decrypt_secret_value(dek, &secret_aad(account_id, &c.key), &v) {
                        Ok(p) => Some(p),
                        Err(_) => {
                            unhandled.insert(c.key.clone(), c.clone());
                            continue;
                        }
                    },
                    None => None,
                };
                let remote_h = remote_plain.as_deref().map(|s| crypto::sha256_hex(s.as_bytes()));
                let ck = &c.key["secret:cred:".len()..];
                let cur_local = creds.get(ck);
                let local_h = cur_local.as_deref().map(|s| crypto::sha256_hex(s.as_bytes()));
                if local_h == remote_h {
                    secret_shadow.insert(c.key.clone(), SecretShadow { rev: c.rev, plain_hash: remote_h });
                    continue;
                }
                let shadow_h = secret_shadow.get(&c.key).and_then(|s| s.plain_hash.clone());
                if local_h == shadow_h {
                    let write_res = match &remote_plain {
                        Some(p) => creds.set(ck, p),
                        None => creds.remove(ck),
                    };
                    if write_res.is_ok() {
                        secret_shadow.insert(c.key.clone(), SecretShadow { rev: c.rev, plain_hash: remote_h });
                    } else {
                        unhandled.insert(c.key.clone(), c.clone());
                    }
                } else {
                    secret_push.insert(c.key.clone(), (c.rev, cur_local));
                }
            }
        }
        Ok((pulled, pushed, unhandled))
    }
}

fn secret_aad(account_id: &str, item_key: &str) -> String {
    format!("{account_id}:{item_key}")
}

fn creds_key_valid(item_key: &str) -> bool {
    let Some(rest) = item_key.strip_prefix("secret:cred:") else { return false };
    !rest.is_empty()
        && rest.len() <= 160
        && !rest.starts_with("account:")
        && !rest.starts_with("gateway:")
        && valid_item_key(item_key)
}

fn build_status(st: &SyncState, logged_in: bool, run_state: SyncRunState, e2ee_unlocked: bool) -> SyncStatus {
    SyncStatus {
        logged_in,
        account_id: st.account_id.clone(),
        account_label: st.account_label.clone(),
        run_state,
        paired: st.paired,
        categories: st.categories.clone(),
        e2ee_unlocked,
        last_sync_ms: st.last_sync_ms,
        last_error: st.last_error.clone(),
        last_note: st.last_note.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderEntry;

    struct FakeServer {
        seq: u64,
        items: BTreeMap<String, WireItem>,
    }

    impl FakeServer {
        fn new() -> Self {
            Self { seq: 0, items: BTreeMap::new() }
        }

        fn pull(&self, cursor: u64) -> (Vec<WireItem>, u64) {
            let mut list: Vec<WireItem> = self.items.values().filter(|i| i.rev > cursor).cloned().collect();
            list.sort_by_key(|i| i.rev);
            let next = list.last().map(|i| i.rev).unwrap_or(cursor);
            (list, next)
        }

        fn push(&mut self, items: &[(String, u64, Option<Value>)]) -> (Vec<AppliedItem>, Vec<WireItem>) {
            let mut applied = Vec::new();
            let mut conflicts = Vec::new();
            for (k, base_rev, val) in items {
                let cur_rev = self.items.get(k).map(|i| i.rev).unwrap_or(0);
                if *base_rev != cur_rev {
                    if let Some(cur) = self.items.get(k) {
                        conflicts.push(cur.clone());
                    } else {
                        conflicts.push(WireItem::tombstone(k.clone(), 0));
                    }
                    continue;
                }
                self.seq += 1;
                let rev = self.seq;
                let w = match val {
                    Some(v) => WireItem::present(k.clone(), rev, v.clone()),
                    None => WireItem::tombstone(k.clone(), rev),
                };
                self.items.insert(k.clone(), w);
                applied.push(AppliedItem { key: k.clone(), rev });
            }
            (applied, conflicts)
        }
    }

    struct SimClient {
        cfg: crate::config::Config,
        shadow: BTreeMap<String, ShadowEntry>,
        cursor: u64,
    }

    impl SimClient {
        fn new() -> Self {
            Self { cfg: crate::config::Config::default(), shadow: BTreeMap::new(), cursor: 0 }
        }

        fn pass(&mut self, server: &mut FakeServer, cats: &SyncCategories, pairing: Option<PairChoice>) {
            let (remote, next_cursor) = server.pull(self.cursor);
            self.cursor = self.cursor.max(next_cursor);
            let local_before = extract_config(&self.cfg, cats);
            let mut plan = plan_merge(&self.shadow, &local_before, &remote, cats, pairing, false);

            for (k, v) in &plan.take_remote {
                apply_config_item(&mut self.cfg, k, v.as_ref(), cats);
            }
            let local_after_take = extract_config(&self.cfg, cats);
            for (k, _) in &plan.take_remote {
                if let Some(sh) = plan.shadow_after.get_mut(k) {
                    sh.value = local_after_take.get(k).cloned();
                }
            }
            let local_now = extract_config(&self.cfg, cats);
            collect_local_deltas(&plan.shadow_after, &local_now, &plan.remote_keys, cats, &mut plan.push);

            let mut next_shadow = plan.shadow_after;
            let mut push_map = plan.push;
            for _round in 0..4 {
                if push_map.is_empty() {
                    break;
                }
                let batch: Vec<(String, u64, Option<Value>)> =
                    push_map.iter().map(|(k, (r, v))| (k.clone(), *r, v.clone())).collect();
                let mut snapshot: BTreeMap<String, Option<Value>> = BTreeMap::new();
                for (k, _, v) in &batch {
                    snapshot.insert(k.clone(), v.clone());
                }
                let (applied, conflicts) = server.push(&batch);
                for a in applied {
                    let snap_val = snapshot.get(&a.key).cloned().flatten();
                    next_shadow.insert(a.key, ShadowEntry { rev: a.rev, value: snap_val });
                }
                if conflicts.is_empty() {
                    push_map.clear();
                    break;
                }
                let local_now = extract_config(&self.cfg, cats);
                let retry = plan_conflict_all(&next_shadow, &local_now, &conflicts, cats, &BTreeSet::new());
                for k in &retry.shadow_remove {
                    next_shadow.remove(k);
                }
                for (k, v) in &retry.plan.take_remote {
                    apply_config_item(&mut self.cfg, k, v.as_ref(), cats);
                }
                let after_conflict = extract_config(&self.cfg, cats);
                for (k, sh) in &retry.plan.shadow_after {
                    if !retry.plan.push.contains_key(k) {
                        let mut sh = sh.clone();
                        if retry.plan.take_remote.iter().any(|(tk, _)| tk == k) {
                            sh.value = after_conflict.get(k).cloned();
                        }
                        next_shadow.insert(k.clone(), sh);
                    }
                }
                push_map = retry.plan.push;
                for (k, v) in retry.extra_push {
                    push_map.insert(k, v);
                }
            }
            self.shadow = next_shadow;
        }
    }

    #[test]
    fn 两台客户端并发不同字段合并_同字段冲突收敛_角色删除不复活() {
        let cats = SyncCategories::default();
        let mut server = FakeServer::new();
        let mut a = SimClient::new();
        let mut b = SimClient::new();

        a.cfg.defaults.provider = Some("deepseek".into());
        a.cfg.defaults.model = Some("m-a".into());
        a.cfg.agent.roles.push(djg_core::AgentRole {
            id: "r1".into(),
            name: "R1".into(),
            instructions: "v1".into(),
            ..Default::default()
        });
        for _ in 0..3 {
            a.pass(&mut server, &cats, if a.cursor == 0 { Some(PairChoice::MergeLocalWins) } else { None });
        }
        b.pass(&mut server, &cats, Some(PairChoice::MergeLocalWins));
        assert_eq!(b.cfg.defaults.model.as_deref(), Some("m-a"));
        assert_eq!(b.cfg.agent.roles.len(), 1);
        for _ in 0..3 {
            b.pass(&mut server, &cats, None);
            a.pass(&mut server, &cats, None);
        }

        a.cfg.defaults.model = Some("m-from-a".into());
        a.cfg
            .providers
            .insert("pa".into(), ProviderEntry { base_url: Some("http://a.local/v1".into()), ..Default::default() });
        b.cfg.agent.custom_instructions = "instr from B".into();
        b.cfg.agent.roles.push(djg_core::AgentRole {
            id: "rb".into(),
            name: "RB".into(),
            instructions: "b".into(),
            ..Default::default()
        });

        for _ in 0..4 {
            a.pass(&mut server, &cats, None);
            b.pass(&mut server, &cats, None);
        }
        assert_eq!(
            extract_config(&a.cfg, &cats),
            extract_config(&b.cfg, &cats),
            "不同条目并发修改后两台机器必须收敛一致"
        );
        assert_eq!(a.cfg.agent.custom_instructions, "instr from B");
        assert_eq!(a.cfg.defaults.model.as_deref(), Some("m-from-a"));

        a.cfg.agent.custom_instructions = "from A".into();
        b.cfg.agent.custom_instructions = "from B".into();
        a.pass(&mut server, &cats, None);
        b.pass(&mut server, &cats, None);
        for _ in 0..4 {
            a.pass(&mut server, &cats, None);
            b.pass(&mut server, &cats, None);
        }
        assert_eq!(extract_config(&a.cfg, &cats), extract_config(&b.cfg, &cats), "同字段冲突重试必须收敛到一致结果");
        assert_eq!(
            server.items.get("agent.instructions").unwrap().value_opt().and_then(|v| v.as_str().map(str::to_string)),
            Some(a.cfg.agent.custom_instructions.clone())
        );

        a.cfg.agent.roles.retain(|r| r.id != "r1");
        a.pass(&mut server, &cats, None);
        b.pass(&mut server, &cats, None);
        for _ in 0..3 {
            a.pass(&mut server, &cats, None);
            b.pass(&mut server, &cats, None);
        }
        assert!(a.cfg.agent.roles.iter().all(|r| r.id != "r1"));
        assert!(b.cfg.agent.roles.iter().all(|r| r.id != "r1"));
        assert!(server.items.get("agent.role:r1").map(|i| i.deleted).unwrap_or(false));

        a.cfg.providers.insert(
            "custom-p".into(),
            ProviderEntry { base_url: Some("http://local-a/v1".into()), ..Default::default() },
        );
        b.cfg.providers.insert(
            "custom-p".into(),
            ProviderEntry { base_url: Some("http://cloud-b/v1".into()), ..Default::default() },
        );
        b.cfg.providers.insert(
            "cloud-only".into(),
            ProviderEntry { base_url: Some("http://only-cloud/v1".into()), ..Default::default() },
        );
        b.pass(&mut server, &cats, None);
        a.pass(&mut server, &cats, Some(PairChoice::PushLocalCustomized));
        assert_eq!(
            a.cfg.providers.get("custom-p").and_then(|p| p.base_url.clone()).as_deref(),
            Some("http://local-a/v1")
        );
        assert_eq!(
            a.cfg.providers.get("cloud-only").and_then(|p| p.base_url.clone()).as_deref(),
            Some("http://only-cloud/v1")
        );
    }

    #[test]
    fn 云端缺失行冲突rev0重新推本地而不删本地值() {
        let mut shadow = BTreeMap::new();
        shadow.insert("agent.instructions".into(), ShadowEntry { rev: 99, value: Some(json!("local-keeps")) });
        let mut local = BTreeMap::new();
        local.insert("agent.instructions".into(), json!("local-keeps"));
        let conflicts = vec![WireItem::tombstone("agent.instructions", 0)];
        let retry = plan_conflict_all(&shadow, &local, &conflicts, &SyncCategories::default(), &BTreeSet::new());
        assert!(retry.plan.take_remote.is_empty(), "rev=0 缺失行不能被当成远端删除拉取墓碑");
        assert_eq!(retry.extra_push.get("agent.instructions"), Some(&(0, Some(json!("local-keeps")))));
        assert!(retry.shadow_remove.contains(&"agent.instructions".to_string()));
    }

    #[test]
    fn 推送切批同时满足条数与大体积字节预算() {
        let big = json!("汉".repeat(40_000)); // 120 KB UTF-8 每条约 121 KB JSON
        let items: Vec<PushItemWire> = (0..100)
            .map(|i| PushItemWire {
                key: format!("provider:p{i}"),
                base_rev: 0,
                deleted: false,
                value: Some(big.clone()),
            })
            .collect();
        let chunks = build_push_chunks(items);
        assert!(chunks.len() >= 3, "100 条约 12 MB 必须拆成多批，实际 {} 批", chunks.len());
        let mut total = 0;
        for c in &chunks {
            assert!(c.len() <= MAX_PUSH_BATCH);
            let body = json!({"device_id": "d", "items": c}).to_string();
            assert!(body.len() <= 4 * 1024 * 1024, "每批服务端 JSON 必须小于 4 MiB");
            total += c.len();
        }
        assert_eq!(total, 100);
    }

    #[test]
    fn 密钥条目键严格排除内部键和非法字符但支持请求头与多账号键() {
        assert!(!creds_key_valid("secret:cred:account:refresh_token"));
        assert!(!creds_key_valid("secret:cred:account:dek"));
        assert!(!creds_key_valid("secret:cred:gateway:k1"));
        assert!(creds_key_valid("secret:cred:deepseek"));
        assert!(creds_key_valid("secret:cred:mcp:web"));
        assert!(creds_key_valid("secret:cred:deepseek@header:x-api-key"));
        assert!(creds_key_valid("secret:cred:deepseek#key1"));
        assert!(!creds_key_valid("secret:cred:bad key"));
        assert!(!creds_key_valid("secret:cred:中文"));
    }

    #[test]
    fn 本地拒绝远端项时影子回填本地值不会反向推回覆盖云端() {
        let cats = SyncCategories::default();
        let mut local_cfg = crate::config::Config::default();
        for i in 0..20 {
            local_cfg.agent.roles.push(djg_core::AgentRole {
                id: format!("role-{i:02}"),
                name: format!("Role {i}"),
                instructions: "ok".into(),
                ..Default::default()
            });
        }
        let remote_role = djg_core::AgentRole {
            id: "extra-role".into(),
            name: "Extra".into(),
            instructions: "cloud".into(),
            ..Default::default()
        };
        let remote = vec![WireItem::present("agent.role:extra-role", 7, serde_json::to_value(&remote_role).unwrap())];
        let local_map = extract_config(&local_cfg, &cats);
        let plan = plan_merge(&BTreeMap::new(), &local_map, &remote, &cats, None, false);

        let mut applied_cfg = local_cfg.clone();
        for (k, v) in &plan.take_remote {
            assert!(!apply_config_item(&mut applied_cfg, k, v.as_ref(), &cats));
        }
        let local_after = extract_config(&applied_cfg, &cats);
        let mut next_shadow = plan.shadow_after;
        for (k, _) in &plan.take_remote {
            if let Some(sh) = next_shadow.get_mut(k) {
                sh.value = local_after.get(k).cloned();
            }
        }
        let mut push = plan.push;
        collect_local_deltas(&next_shadow, &local_after, &plan.remote_keys, &cats, &mut push);
        assert!(!push.contains_key("agent.role:extra-role"), "被拒绝的远端项绝不能变成删除墓碑推回云端");
    }

    #[test]
    fn 校验并持久化自定义同步服务地址() {
        use crate::sync::validate_server_url;

        assert_eq!(validate_server_url("https://sync.example.com/").unwrap(), "https://sync.example.com");
        assert_eq!(validate_server_url("http://127.0.0.1:8787/").unwrap(), "http://127.0.0.1:8787");
        assert_eq!(validate_server_url("http://localhost:8787").unwrap(), "http://localhost:8787");
        assert_eq!(validate_server_url("http://[::1]:8787").unwrap(), "http://[::1]:8787");
        assert!(validate_server_url("http://sync.example.com").is_err());
        assert!(validate_server_url("https://user:pass@sync.example.com").is_err());
        assert!(validate_server_url("https://sync.example.com?a=1").is_err());
        assert!(validate_server_url("https://sync.example.com#frag").is_err());

        if crate::sync::env_account_url().is_some() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("djg-sync-url-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let paths = AppPaths::at(dir.clone());
        let cfg = ConfigStore::open(paths.clone());
        let tpl = TemplateStore::open(&paths);
        let wb = Workbench::open(&paths);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let svc = SyncService::new(
            paths.clone(),
            cfg.clone(),
            tpl.clone(),
            wb.clone(),
            rt.handle().clone(),
            crate::sync::DEFAULT_ACCOUNT_URL.into(),
        );
        assert_eq!(svc.server_url(), crate::sync::DEFAULT_ACCOUNT_URL);
        assert_eq!(svc.set_server_url("https://sync.example.com/").unwrap(), "https://sync.example.com");
        assert_eq!(svc.server_url(), "https://sync.example.com");
        assert_eq!(svc.custom_server_url().as_deref(), Some("https://sync.example.com"));

        // 重建 SyncService 应从 state.json 恢复自定义地址
        let reloaded = SyncService::new(
            paths.clone(),
            cfg.clone(),
            tpl,
            wb,
            rt.handle().clone(),
            crate::sync::DEFAULT_ACCOUNT_URL.into(),
        );
        assert_eq!(reloaded.server_url(), "https://sync.example.com");

        // 登录后禁止修改服务地址
        cfg.credentials().set(crate::sync::auth::CRED_REFRESH_TOKEN, "tok").unwrap();
        assert!(reloaded.set_server_url("https://other.example.com").is_err());
        cfg.credentials().remove_force(crate::sync::auth::CRED_REFRESH_TOKEN).unwrap();

        // 留空恢复默认
        assert_eq!(reloaded.set_server_url("  ").unwrap(), crate::sync::DEFAULT_ACCOUNT_URL);
        assert_eq!(reloaded.custom_server_url(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
