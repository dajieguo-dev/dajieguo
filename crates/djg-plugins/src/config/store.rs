//! `ConfigStore`：跨分片总锁、多文件热重载、旧版 `config.toml` 自动迁移与密钥解析。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use djg_core::{ModelRef, OutputLimit, ProviderConfig, ProviderDirectory, ProviderQuirks, RoleDirectory};
use parking_lot::RwLock;

use super::Config;
use super::presets::{
    DEEPSEEK_ID, PROTOCOL_OPENAI_CHAT, ProviderPreset, output_limit, presets, secret_header_credential_key,
};
use super::sections::{AppMode, ProviderEntry};
use super::shards::{ConfigShard, ShardData, changed_sections_in};
use crate::credentials::Credentials;
use crate::paths::AppPaths;
use crate::shell_env;

/// 密钥来源，设置页展示用。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeySource {
    None,
    Stored,
    Env(String),
}

type FileStamp = Option<(SystemTime, u64)>;

const LOCK_WAIT: Duration = Duration::from_secs(5);
const RELOAD_LOCK_WAIT: Duration = Duration::from_millis(800);
const RECHECK: Duration = Duration::from_secs(1);
const MIGRATED_VERSION: &[u8] = b"1\n";

#[derive(Clone, Debug, PartialEq)]
struct Stamp {
    /// `config/.version` 是否存在：存在后只认 `config/` 分片，忽略同名旧 `config.toml`。
    migrated: bool,
    /// 未迁移时旧 `config.toml` 的修改时间与长度。
    legacy: FileStamp,
    /// 按 `ConfigShard::ALL` 顺序排列的各分片修改时间与长度。
    shards: Vec<FileStamp>,
}

fn file_stamp(path: &Path) -> FileStamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn read_stamp(paths: &AppPaths) -> Stamp {
    let migrated = paths.config_version_file().is_file();
    let legacy = if migrated { None } else { file_stamp(&paths.config_file()) };
    let shards = ConfigShard::ALL.iter().map(|id| file_stamp(&paths.config_shard_file(id.file_name()))).collect();
    Stamp { migrated, legacy, shards }
}

fn ensure_config_dir(paths: &AppPaths) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(paths.config_dir())
}

fn open_lock_file(paths: &AppPaths, create: bool) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).truncate(false).create(create);
    opts.open(paths.config_lock_file())
}

fn v1_backup_path(paths: &AppPaths) -> PathBuf {
    let first = paths.home.join("config.toml.v1.bak");
    if !first.exists() {
        return first;
    }
    for n in 1u32.. {
        let candidate = paths.home.join(format!("config.toml.v1.{n}.bak"));
        if !candidate.exists() {
            return candidate;
        }
    }
    unreachable!()
}

struct State {
    config: Arc<Config>,
    stamp: Stamp,
    checked: Instant,
    error: Option<String>,
}

pub struct ConfigStore {
    paths: AppPaths,
    creds: Credentials,
    state: RwLock<State>,
    write_lock: parking_lot::Mutex<()>,
    /// 配置内容每次实际换写或重载时递增，供提示词与工具 schema 缓存做精确失效。
    revision: AtomicU64,
    /// 迁移后检测到遗留/手建 `config.toml` 时每个进程只告警一次，避免日志刷屏。
    warned_stray_config: AtomicBool,
}

impl ConfigStore {
    pub fn open(paths: AppPaths) -> Arc<Self> {
        let creds = Credentials::open(paths.credentials_file());
        let stamp = read_stamp(&paths);
        let store = Arc::new(Self {
            state: RwLock::new(State {
                config: Arc::new(Config::default()),
                stamp,
                checked: Instant::now() - Duration::from_secs(10),
                error: None,
            }),
            write_lock: parking_lot::Mutex::new(()),
            revision: AtomicU64::new(1),
            warned_stray_config: AtomicBool::new(false),
            paths,
            creds,
        });
        store.reload(true);
        // 后台线程负责周期热加载，get() 只读内存快照；ConfigStore 释放后线程在 150ms 内自行退出。
        let weak = Arc::downgrade(&store);
        let _ = std::thread::Builder::new().name("djg-config-reload".into()).spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(150));
                let Some(store) = weak.upgrade() else { break };
                let due = store.state.read().checked.elapsed() >= Duration::from_millis(900);
                if due {
                    store.reload(false);
                }
            }
        });
        store
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Relaxed)
    }

    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    pub fn credentials(&self) -> &Credentials {
        &self.creds
    }

    /// 当前磁盘是否已完成分片迁移。
    pub fn is_migrated(&self) -> bool {
        self.paths.config_version_file().is_file()
    }

    /// 当前生效的配置文件路径：迁移后是 5 个分片文件，迁移前是旧 `config.toml`。
    pub fn config_paths(&self) -> Vec<PathBuf> {
        if self.is_migrated() {
            ConfigShard::ALL.iter().map(|id| self.paths.config_shard_file(id.file_name())).collect()
        } else {
            vec![self.paths.config_file()]
        }
    }

    /// 全局任务（没选项目的对话）用的工作文件夹。只给出路径，不会去创建它。
    /// 显式配置的默认目录优先；未配置时办公模式用文稿目录下的 `大结果`，其余用数据目录下的 `workspace`。
    pub fn default_workspace(&self) -> PathBuf {
        let c = self.get();
        match c.workspace.default_dir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(dir) => crate::tools::expand_tilde(dir),
            // l10n:ignore —— 文件夹名固定，不随界面语言切换导致默认路径变化
            None if c.ui.app_mode == Some(AppMode::Work) => dirs::document_dir()
                .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| self.paths.home.clone()))
                .join("大结果"),
            None => self.paths.default_workspace(),
        }
    }

    /// 同 [`Self::default_workspace`]，但目录不存在就建出来。
    pub fn ensure_default_workspace(&self) -> io::Result<PathBuf> {
        let dir = self.default_workspace();
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// 配置文件解析失败时的错误信息（此时沿用上一份有效配置）。
    pub fn last_error(&self) -> Option<String> {
        self.state.read().error.clone()
    }

    fn reload(&self, force: bool) {
        let guard = if force { Some(self.write_lock.lock()) } else { self.write_lock.try_lock() };
        let Some(_guard) = guard else { return };
        if !force && read_stamp(&self.paths) == self.state.read().stamp {
            self.state.write().checked = Instant::now();
            return;
        }
        // 跨分片读取必须持同一把锁；拿不到锁就跳过本轮，绝不能无锁读到两个分片的新旧混合态。
        let wait = if force { LOCK_WAIT } else { RELOAD_LOCK_WAIT };
        let _ = std::fs::create_dir_all(&self.paths.home);
        let lock_file =
            open_lock_file(&self.paths, true).ok().filter(|f| crate::atomic::lock_with_grace(f, wait).is_ok());
        if let Some(lock_file) = lock_file {
            self.reload_locked(force);
            drop(lock_file);
        } else {
            self.state.write().checked = Instant::now();
        }
    }

    /// 调用方须已持有 `write_lock`；若其他进程正在写文件，则要求调用方已持跨进程文件锁（或允许原子读收敛）。
    fn reload_locked(&self, force: bool) {
        let stamp = read_stamp(&self.paths);
        if !force && stamp == self.state.read().stamp {
            self.state.write().checked = Instant::now();
            return;
        }
        if stamp.migrated {
            if self.paths.config_file().exists() && !self.warned_stray_config.swap(true, Ordering::Relaxed) {
                log::warn!("检测到 config/ 分片迁移后仍存在 config.toml，已忽略该文件；请编辑 config/ 下的分片配置");
            }
            let mut cfg = Config::default();
            let mut error = None;
            for id in ConfigShard::ALL {
                let path = self.paths.config_shard_file(id.file_name());
                match std::fs::read_to_string(&path) {
                    Ok(text) => match ShardData::parse(id, &text) {
                        Ok(data) => data.apply_to(&mut cfg),
                        Err(e) => {
                            error = Some(format!("{}: {e}", id.relative_path()));
                            break;
                        }
                    },
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        log::warn!("分片配置 {} 不存在，该部分按默认值处理", id.relative_path());
                        ShardData::default_for(id).apply_to(&mut cfg);
                    }
                    Err(e) => {
                        error = Some(format!("{}: {e}", id.relative_path()));
                        break;
                    }
                }
            }
            let mut state = self.state.write();
            if let Some(msg) = error {
                log::error!("分片配置读取或解析失败：{msg}");
                state.stamp = stamp;
                state.error = Some(msg);
            } else {
                state.config = Arc::new(cfg);
                state.stamp = stamp;
                state.error = None;
            }
            state.checked = Instant::now();
            drop(state);
        } else {
            #[allow(clippy::large_enum_variant)]
            enum Parsed {
                Config(Config),
                Default,
                Failed(String),
            }
            let parsed = match std::fs::read_to_string(self.paths.config_file()) {
                Ok(text) => match toml_edit::de::from_str::<Config>(&text) {
                    Ok(c) => Parsed::Config(c),
                    Err(e) => {
                        log::error!("config.toml 解析失败：{e}");
                        Parsed::Failed(format!("config.toml: {e}"))
                    }
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => Parsed::Default,
                Err(e) => {
                    log::error!("读取 config.toml 失败：{e}");
                    Parsed::Failed(format!("config.toml: {e}"))
                }
            };
            let mut state = self.state.write();
            state.stamp = stamp;
            match parsed {
                Parsed::Config(c) => {
                    state.config = Arc::new(c);
                    state.error = None;
                }
                Parsed::Default => {
                    state.config = Arc::new(Config::default());
                    state.error = None;
                }
                Parsed::Failed(msg) => state.error = Some(msg),
            }
            state.checked = Instant::now();
            drop(state);
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get(&self) -> Arc<Config> {
        {
            let state = self.state.read();
            if state.checked.elapsed() < RECHECK {
                return state.config.clone();
            }
        }
        self.reload(false);
        self.state.read().config.clone()
    }

    /// 显式触发旧版单文件迁移；返回是否在本次完成了迁移（已迁移或无旧文件时返回 `false`）。
    pub fn migrate(&self) -> io::Result<bool> {
        let mut migrated = false;
        self.update_inner(|_| (), Some(&mut migrated))?;
        Ok(migrated)
    }

    /// 读取已迁移分片用于更新：锁内重读磁盘；解析失败的分片先备份原件再用内存最近有效值兜底并强制重写，读取失败则报错中止。
    fn read_shards_for_update(&self) -> io::Result<(Vec<ShardData>, [bool; 5])> {
        let memory_cfg = self.state.read().config.clone();
        let mut data = Vec::with_capacity(ConfigShard::ALL.len());
        let mut force_write = [false; 5];
        for id in ConfigShard::ALL {
            let path = self.paths.config_shard_file(id.file_name());
            match std::fs::read_to_string(&path) {
                Ok(text) => match ShardData::parse(id, &text) {
                    Ok(parsed) => data.push(parsed),
                    Err(e) => {
                        // 备份失败直接中止本次写入，绝不未经备份就用内存值盖掉原件。
                        let bak = path.with_extension("toml.bak");
                        crate::atomic::write_atomic(&bak, text.as_bytes())?;
                        log::warn!(
                            "分片配置 {} 解析失败（{e}），原件已备份到 {}，本次用内存值恢复",
                            id.relative_path(),
                            bak.display()
                        );
                        force_write[id.index()] = true;
                        data.push(ShardData::from_config(id, &memory_cfg));
                    }
                },
                Err(e) if e.kind() == io::ErrorKind::NotFound => data.push(ShardData::default_for(id)),
                Err(e) => {
                    return Err(io::Error::new(e.kind(), format!("{}: {e}", id.relative_path())));
                }
            }
        }
        Ok((data, force_write))
    }

    /// 修改并保存配置。迁移后只重写发生变化的分片文件；未迁移的旧配置首次写入时自动迁移到 `config/`。
    pub fn update<R>(&self, f: impl FnOnce(&mut Config) -> R) -> io::Result<R> {
        self.update_inner(f, None)
    }

    fn update_inner<R>(&self, f: impl FnOnce(&mut Config) -> R, migrated_out: Option<&mut bool>) -> io::Result<R> {
        // 先拿进程内写锁与跨进程总锁，锁内无条件重读磁盘最新配置，消除跨进程丢更新。
        let _writing = self.write_lock.lock();
        std::fs::create_dir_all(&self.paths.home)?;
        let lock_file = open_lock_file(&self.paths, true)?;
        crate::atomic::lock_with_grace(&lock_file, LOCK_WAIT).map_err(|_| {
            io::Error::new(io::ErrorKind::WouldBlock, "config.lock is currently being written by another process")
        })?;

        if self.paths.config_version_file().is_file() {
            let (before_shards, force_write) = self.read_shards_for_update()?;
            let mut cfg = Config::default();
            for data in &before_shards {
                data.apply_to(&mut cfg);
            }
            let before_cfg = cfg.clone();
            let r = f(&mut cfg);
            let after_shards: Vec<ShardData> =
                ConfigShard::ALL.iter().map(|id| ShardData::from_config(*id, &cfg)).collect();
            let to_write: Vec<usize> = (0..ConfigShard::ALL.len())
                .filter(|i| force_write[*i] || before_shards[*i] != after_shards[*i])
                .collect();
            if to_write.is_empty() {
                let mem_changed = *self.state.read().config != cfg;
                let mut state = self.state.write();
                state.config = Arc::new(cfg);
                state.stamp = read_stamp(&self.paths);
                state.checked = Instant::now();
                state.error = None;
                drop(state);
                if mem_changed {
                    self.revision.fetch_add(1, Ordering::Relaxed);
                }
                return Ok(r);
            }

            // 先把要写出的分片全部序列化好，并保留原字节快照以便中途失败时回滚。
            let mut serialized = Vec::with_capacity(to_write.len());
            let mut backups: Vec<(ConfigShard, Option<Vec<u8>>)> = Vec::with_capacity(to_write.len());
            for i in &to_write {
                let id = ConfigShard::ALL[*i];
                let path = self.paths.config_shard_file(id.file_name());
                let prev = match std::fs::read(&path) {
                    Ok(bytes) => Some(bytes),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                };
                backups.push((id, prev));
                serialized.push((id, after_shards[*i].to_toml()?));
            }
            ensure_config_dir(&self.paths)?;
            let mut written: Vec<usize> = Vec::with_capacity(serialized.len());
            for (idx, (id, text)) in serialized.iter().enumerate() {
                if let Err(e) =
                    crate::atomic::write_atomic(&self.paths.config_shard_file(id.file_name()), text.as_bytes())
                {
                    log::error!("写入分片配置 {} 失败：{e}，尝试回滚已写入的分片", id.relative_path());
                    for prev_idx in written.into_iter().rev() {
                        let (prev_id, ref prev_bytes) = backups[prev_idx];
                        let prev_path = self.paths.config_shard_file(prev_id.file_name());
                        match prev_bytes {
                            Some(bytes) => {
                                if let Err(re) = crate::atomic::write_atomic(&prev_path, bytes) {
                                    log::error!("回滚分片配置 {} 失败：{re}", prev_id.relative_path());
                                }
                            }
                            None => {
                                let _ = std::fs::remove_file(&prev_path);
                            }
                        }
                    }
                    self.reload_locked(true);
                    return Err(e);
                }
                written.push(idx);
            }
            self.finish_update(&before_cfg, &cfg);
            for (id, _) in &serialized {
                record_shard_audit(*id, &before_cfg, &cfg);
            }
            return Ok(r);
        }

        // 旧版单文件或全新安装：本次写入同时完成向分片目录的迁移。
        if let Some(flag) = migrated_out {
            *flag = self.paths.config_file().exists();
        }
        let config_path = self.paths.config_file();
        let (mut cfg, legacy_to_rename) = match std::fs::read_to_string(&config_path) {
            Ok(text) => match toml_edit::de::from_str::<Config>(&text) {
                Ok(latest) => (latest, true),
                Err(_) => {
                    // 磁盘文件损坏：先原子备份原字节到 config.toml.bak；原件保留到 .version 提交后再改名，中途失败不丢配置。
                    let bak = config_path.with_extension("toml.bak");
                    crate::atomic::write_atomic(&bak, text.as_bytes())?;
                    (self.state.read().config.as_ref().clone(), true)
                }
            },
            Err(e) if e.kind() == io::ErrorKind::NotFound => (self.state.read().config.as_ref().clone(), false),
            Err(e) => return Err(e),
        };
        let before_cfg = cfg.clone();
        let r = f(&mut cfg);
        let after_shards: Vec<ShardData> =
            ConfigShard::ALL.iter().map(|id| ShardData::from_config(*id, &cfg)).collect();
        // 序列化全部 5 个分片成功后再开始写文件。
        let mut serialized = Vec::with_capacity(after_shards.len());
        for (id, data) in ConfigShard::ALL.iter().zip(after_shards.iter()) {
            serialized.push((*id, data.to_toml()?));
        }
        ensure_config_dir(&self.paths)?;
        let mut written_shards: Vec<ConfigShard> = Vec::with_capacity(serialized.len());
        for (id, text) in &serialized {
            if let Err(e) = crate::atomic::write_atomic(&self.paths.config_shard_file(id.file_name()), text.as_bytes())
            {
                log::error!("迁移写入分片配置 {} 失败：{e}，清理本次残余分片", id.relative_path());
                for prev_id in written_shards.into_iter().rev() {
                    let _ = std::fs::remove_file(self.paths.config_shard_file(prev_id.file_name()));
                }
                self.reload_locked(true);
                return Err(e);
            }
            written_shards.push(*id);
        }
        if let Err(e) = crate::atomic::write_atomic(&self.paths.config_version_file(), MIGRATED_VERSION) {
            for prev_id in written_shards.into_iter().rev() {
                let _ = std::fs::remove_file(self.paths.config_shard_file(prev_id.file_name()));
            }
            self.reload_locked(true);
            return Err(e);
        }
        // `.version` 是提交点；改名旧文件失败不影响新配置生效，残留的 `config.toml` 会被忽略并告警。
        if legacy_to_rename && let Err(e) = std::fs::rename(&config_path, v1_backup_path(&self.paths)) {
            log::warn!("旧 config.toml 改名备份失败：{e}");
        }
        self.finish_update(&before_cfg, &cfg);
        if before_cfg != cfg {
            for (id, _) in &serialized {
                record_shard_audit(*id, &before_cfg, &cfg);
            }
        }
        Ok(r)
    }

    /// 调用方须已持有写锁且文件已全部落盘成功。
    fn finish_update(&self, before_cfg: &Config, after_cfg: &Config) {
        let mut state = self.state.write();
        state.config = Arc::new(after_cfg.clone());
        state.stamp = read_stamp(&self.paths);
        state.checked = Instant::now();
        state.error = None;
        drop(state);
        if before_cfg != after_cfg || self.paths.config_version_file().is_file() {
            self.revision.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn runtime_settings(&self) -> djg_core::RuntimeSettings {
        let c = self.get();
        let default_model = match (&c.defaults.provider, &c.defaults.model) {
            (Some(p), Some(m)) if !p.is_empty() && !m.is_empty() => Some(ModelRef::new(p.clone(), m.clone())),
            _ => None,
        };
        djg_core::RuntimeSettings {
            max_steps: c.agent.max_steps,
            max_retries: c.agent.max_retries,
            idle_timeout_secs: c.agent.idle_timeout_secs,
            first_response_timeout_secs: c.agent.first_response_timeout_secs,
            turn_timeout_secs: c.agent.turn_timeout_secs,
            max_model_requests: c.agent.max_model_requests,
            max_background_jobs: c.agent.max_background_jobs,
            session_token_budget: c.agent.session_token_budget,
            auto_compact: c.agent.auto_compact,
            adaptive_compaction: c.agent.adaptive_compaction,
            compaction_threshold: c.agent.compaction_threshold,
            compaction_strategy: c.agent.compaction_strategy,
            compaction_max_tokens: c.agent.compaction_max_tokens,
            keep_recent_steps: c.agent.keep_recent_steps,
            keep_recent_tokens: c.agent.keep_recent_tokens,
            overflow_recovery: c.agent.overflow_recovery,
            compact_reuse_prefix: c.agent.compact_reuse_prefix,
            compact_background: c.agent.compact_background,
            compact_max_attempts: c.agent.compact_max_attempts,
            compact_cost_limit: c.agent.compact_cost_limit.clone(),
            effective_context_cap: match c.agent.effective_context_cap {
                Some(0) => None,
                Some(n) => Some(n),
                None => Some(djg_core::settings::DEFAULT_EFFECTIVE_CONTEXT_CAP),
            },
            tool_output_limit: c.agent.tool_output_limit,
            subagent_max_depth: c.agent.subagent_max_depth,
            subagent_max_count: c.agent.subagent_max_count,
            subagent_model: c.agent.subagent_model.clone(),
            subagent_allow_cross_provider: c.agent.subagent_allow_cross_provider,
            max_parallel_tools: c.agent.max_parallel_tools.clamp(1, 32),
            tool_dispatch_strategy: c.agent.tool_dispatch_strategy,
            overflow_prune_tool_outputs: c.agent.overflow_prune_tool_outputs,
            retain_recent_users_after_compaction: c.agent.retain_recent_users_after_compaction,
            commit_ready_summary_on_stop: c.agent.commit_ready_summary_on_stop,
            drain_system_mail_before_stop: c.agent.drain_system_mail_before_stop,
            truncated_tool_calls: c.agent.truncated_tool_calls,
            auto_title: c.agent.auto_title,
            default_context_window: 128_000,
            default_model,
            default_permission_mode: c.defaults.permission_mode,
            default_sandbox_mode: c.defaults.sandbox_mode,
            default_tool_mode: c.defaults.tool_mode,
            default_reasoning_effort: c.defaults.reasoning_effort,
            custom_instructions: c.agent.custom_instructions.clone(),
            require_restore_point: c.permissions.require_restore_point,
            routing: c.routing.clone(),
            plan: c.plan.clone(),
            privacy: c.privacy.clone(),
            routing_groups: c.routing_groups.clone(),
        }
    }

    pub fn key_source(&self, provider_id: &str) -> KeySource {
        if self.creds.get(provider_id).is_some() {
            return KeySource::Stored;
        }
        if let Some(entry) = self.effective_entry(provider_id)
            && let Some(var) = entry.api_key_env.filter(|v| !v.is_empty())
            && lookup_env(&var).is_some()
        {
            return KeySource::Env(var);
        }
        KeySource::None
    }

    /// 检测环境里有哪些**尚未添加**的预设服务商的 API Key 变量。只返回存在与否，不读取值，也不会自动启用。
    pub fn detected_preset_keys(&self) -> Vec<ProviderPreset> {
        let c = self.get();
        presets()
            .into_iter()
            .filter(|preset| {
                !preset.api_key_env.is_empty()
                    && !c.providers.contains_key(preset.id)
                    && has_env_var(preset.api_key_env)
            })
            .collect()
    }

    /// 用户配置的服务商条目（不自动注入任何内置服务商）。
    pub fn effective_entry(&self, id: &str) -> Option<ProviderEntry> {
        self.get().providers.get(id).cloned()
    }

    pub fn provider_base_url(&self, id: &str) -> String {
        self.get().providers.get(id).and_then(|e| e.base_url.clone()).unwrap_or_default()
    }

    /// 获取服务商有效官网地址：优先自定义 `website`；显式为空字符串时返回 `None`；未设置时回退到内置预设默认官网。
    pub fn provider_website(&self, id: &str) -> Option<String> {
        let entry = self.effective_entry(id)?;
        match entry.website {
            Some(raw) if raw.trim().is_empty() => None,
            Some(raw) => super::presets::normalize_website_url(&raw).ok().flatten(),
            None => super::presets::preset_website_url(id).map(str::to_string),
        }
    }

    pub fn provider_ids(&self) -> Vec<String> {
        self.get().providers.keys().cloned().collect()
    }

    /// 移除指定服务商的主密钥、敏感请求头凭据与多账号密钥。
    pub fn remove_provider_credentials(&self, id: &str) -> io::Result<()> {
        let entry = self.effective_entry(id);
        self.creds.remove(id)?;
        if let Some(entry) = entry {
            for header_name in &entry.secret_headers {
                self.creds.remove(&secret_header_credential_key(id, header_name))?;
            }
            for key in &entry.keys {
                self.creds.remove(&format!("{id}#{}", key.id))?;
            }
        }
        Ok(())
    }

    fn resolve_key(&self, id: &str, entry: &ProviderEntry) -> Option<String> {
        self.creds.get(id).or_else(|| entry.api_key_env.as_deref().filter(|v| !v.is_empty()).and_then(lookup_env))
    }

    fn to_provider_config(&self, id: &str, e: ProviderEntry) -> ProviderConfig {
        let base_key = self.resolve_key(id, &e);
        let mut keys = e.keys;
        for key in &mut keys {
            let store_key = format!("{id}#{}", key.id);
            key.api_key = self
                .creds
                .get(&store_key)
                .or_else(|| key.api_key_env.as_deref().filter(|v| !v.is_empty()).and_then(lookup_env));
        }
        // 主 Key 解析失败时，回退到多 Key 列表中第一个启用且有密钥的 Key
        let api_key =
            base_key.or_else(|| keys.iter().find(|k| !k.off && k.api_key.is_some()).and_then(|k| k.api_key.clone()));
        let is_deepseek = id == DEEPSEEK_ID;
        let base_url = e.base_url.unwrap_or_default();
        let mut headers = e.headers;
        for name in &e.secret_headers {
            if let Some(val) = self.creds.get(&secret_header_credential_key(id, name)) {
                headers.insert(name.clone(), val);
            }
        }
        ProviderConfig {
            id: id.to_string(),
            name: e.name.unwrap_or_else(|| id.to_string()),
            protocol: e.protocol.filter(|p| !p.is_empty()).unwrap_or_else(|| PROTOCOL_OPENAI_CHAT.to_string()),
            local: crate::llm_http::is_local(&base_url),
            base_url,
            api_key,
            api_key_env: e.api_key_env.filter(|v| !v.is_empty()),
            headers,
            model_headers: e.model_headers,
            keys,
            models: e.models,
            quirks: ProviderQuirks {
                send_reasoning: e.send_reasoning.unwrap_or(is_deepseek),
                thinking_param: e.thinking_param.unwrap_or(is_deepseek),
                stream_usage: e.stream_usage.unwrap_or(true),
                max_tokens_field: e
                    .max_tokens_field
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| "max_tokens".to_string()),
                anthropic_cache_ttl_1h: e.anthropic_cache_ttl_1h.unwrap_or(false),
                prompt_cache_key: e.prompt_cache_key.unwrap_or(false),
                prompt_cache_retention: e.prompt_cache_retention.filter(|r| !r.trim().is_empty()),
            },
        }
    }
}

fn record_shard_audit(id: ConfigShard, before: &Config, after: &Config) {
    let changed = changed_sections_in(id, before, after);
    if changed.is_empty() {
        return;
    }
    crate::auditlog::record_global(crate::auditlog::AuditEntry {
        kind: crate::auditlog::AuditKind::Config,
        target: id.relative_path(),
        summary: ::djg_l10n::t!("配置已更新：{}", changed.join(", ")),
        ..Default::default()
    });
}

fn has_env_var(var: &str) -> bool {
    std::env::var(var).ok().is_some_and(|v| !v.trim().is_empty()) || shell_env::get(var).is_some()
}

fn lookup_env(var: &str) -> Option<String> {
    std::env::var(var).ok().filter(|v| !v.trim().is_empty()).or_else(|| shell_env::get(var))
}

impl RoleDirectory for ConfigStore {
    fn custom_roles(&self) -> Vec<djg_core::AgentRole> {
        self.get().agent.roles.clone()
    }
}

impl ProviderDirectory for ConfigStore {
    fn providers(&self) -> Vec<ProviderConfig> {
        self.provider_ids()
            .into_iter()
            .filter_map(|id| {
                let entry = self.effective_entry(&id)?;
                Some(self.to_provider_config(&id, entry))
            })
            .collect()
    }

    fn output_limit(&self, provider_id: &str, model: &str) -> Option<OutputLimit> {
        let info = self.effective_entry(provider_id).and_then(|e| e.models.into_iter().find(|m| m.id == model));
        Some(output_limit(info.as_ref(), model))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{guess_limits, guess_model_info, guess_reasoning, guess_vision, preset_entry, presets};
    use djg_core::ModelInfo;

    struct TempHome(PathBuf);

    impl TempHome {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("djg-cfg-test-{}", djg_core::new_id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn paths(&self) -> AppPaths {
            AppPaths::at(self.0.clone())
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn 输出上限的优先级是服务端报的_填的_凭名字估的_默认值() {
        let mut info = ModelInfo::new("some-model");
        assert_eq!(output_limit(Some(&info), &info.id), OutputLimit::Default);
        assert_eq!(output_limit(None, "some-model").tokens(), djg_core::DEFAULT_MAX_OUTPUT_TOKENS);

        // 没登记的模型，凭名字知道的照用；登记了也不会盖过用户填的
        assert_eq!(output_limit(None, "claude-sonnet-4-5").tokens(), 64_000);
        info.max_output_tokens = Some(1_000);
        assert_eq!(output_limit(Some(&info), &info.id), OutputLimit::Configured(1_000));

        info.listed_max_output_tokens = Some(2_000);
        assert_eq!(output_limit(Some(&info), &info.id), OutputLimit::Listed(2_000));
    }

    #[test]
    fn 默认不注入任何服务商也不自动启用() {
        let home = TempHome::new();
        let paths = home.paths();
        let store = ConfigStore::open(paths);
        assert!(store.provider_ids().is_empty());
        assert!(store.providers().is_empty());
        assert!(store.effective_entry(DEEPSEEK_ID).is_none());

        let all = presets();
        assert!(all.windows(2).all(|w| w[0].id < w[1].id), "预设按 id 排序，无厂商优先");
        for preset in &all {
            assert!(preset_entry(preset).models.is_empty(), "预设 {} 不得硬编码模型列表", preset.id);
        }

        let preset = all.into_iter().find(|p| p.id == DEEPSEEK_ID).expect("deepseek preset exists");
        let entry = preset_entry(&preset);
        assert_eq!(entry.api_key_env.as_deref(), Some("DEEPSEEK_API_KEY"));
        assert_eq!(entry.send_reasoning, Some(true));
        assert_eq!(entry.thinking_param, Some(true));
        assert_eq!(entry.website.as_deref(), Some("https://platform.deepseek.com"));
    }

    #[test]
    fn 服务商官网地址校验与预设回退() {
        use crate::config::{ProviderEntry, normalize_website_url};
        assert_eq!(normalize_website_url("  ").unwrap(), None);
        assert_eq!(
            normalize_website_url(" https://example.com/docs ").unwrap(),
            Some("https://example.com/docs".into())
        );
        assert_eq!(normalize_website_url("http://localhost:8080").unwrap(), Some("http://localhost:8080".into()));
        assert!(normalize_website_url("javascript:alert(1)").is_err());
        assert!(normalize_website_url("ftp://example.com").is_err());
        assert!(normalize_website_url("https://").is_err());

        let home = TempHome::new();
        let store = ConfigStore::open(home.paths());
        store
            .update(|c| {
                c.providers.insert("deepseek".into(), ProviderEntry { name: Some("DS".into()), ..Default::default() });
                c.providers.insert(
                    "openai".into(),
                    ProviderEntry { name: Some("OA".into()), website: Some(String::new()), ..Default::default() },
                );
                c.providers.insert(
                    "my-relay".into(),
                    ProviderEntry {
                        name: Some("Relay".into()),
                        website: Some("https://relay.example.com".into()),
                        ..Default::default()
                    },
                );
                c.providers.insert(
                    "bad".into(),
                    ProviderEntry {
                        name: Some("Bad".into()),
                        website: Some("javascript:alert(1)".into()),
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        assert_eq!(store.provider_website("deepseek").as_deref(), Some("https://platform.deepseek.com"));
        assert_eq!(store.provider_website("openai"), None, "显式清空应覆盖预设默认值");
        assert_eq!(store.provider_website("my-relay").as_deref(), Some("https://relay.example.com"));
        assert_eq!(store.provider_website("bad"), None, "非法协议地址不得对外暴露");
    }

    #[test]
    fn 扩展预设与新模型能力自动识别() {
        let ids: Vec<_> = presets().into_iter().map(|p| p.id).collect();
        for expected in ["xai", "groq", "mistral", "minimax", "stepfun", "volcengine", "qianfan", "hunyuan", "nvidia"] {
            assert!(ids.contains(&expected), "missing preset {expected}");
        }
        assert!(guess_vision("gpt-4o"));
        assert!(guess_vision("claude-3-5-sonnet"));
        assert!(!guess_vision("deepseek-v4-flash"));
        assert!(guess_reasoning("deepseek-v4-pro"));
        assert!(guess_reasoning("gpt-5.2"));
        assert!(!guess_reasoning("gpt-4o"));
        assert_eq!(guess_limits("claude-sonnet-4-5").0, Some(200_000));
        assert!(guess_model_info("gpt-4o").images);
    }

    #[test]
    fn 损坏配置在覆盖前自动备份_且写前会合并磁盘最新改动() {
        let home = TempHome::new();
        let paths = home.paths();
        std::fs::write(paths.config_file(), "not valid toml [[[").unwrap();

        let store = ConfigStore::open(paths.clone());
        assert!(store.last_error().is_some());
        store.update(|c| c.ui.theme = "dark".into()).unwrap();
        assert!(store.last_error().is_none());
        assert_eq!(
            std::fs::read_to_string(paths.config_file().with_extension("toml.bak")).unwrap(),
            "not valid toml [[["
        );
        assert!(paths.config_version_file().is_file());

        // 另一实例改了另一个分片，同时确保 mtime 前进
        let other = ConfigStore::open(paths.clone());
        std::thread::sleep(Duration::from_millis(20));
        other.update(|c| c.ui.sidebar_width = Some(320)).unwrap();

        // 原实例只改 panel_open，不应把另一实例刚写的 sidebar_width 盖掉
        store.update(|c| c.ui.panel_open = Some(true)).unwrap();
        let final_cfg = ConfigStore::open(paths).get();
        assert_eq!(final_cfg.ui.sidebar_width, Some(320));
        assert_eq!(final_cfg.ui.panel_open, Some(true));
        assert_eq!(final_cfg.ui.theme, "dark");
    }

    #[test]
    fn 办公默认目录跟随模式且显式配置优先() {
        let home = TempHome::new();
        let paths = home.paths();
        let store = ConfigStore::open(paths.clone());
        let legacy = paths.default_workspace();

        assert_eq!(store.default_workspace(), legacy);
        store.update(|c| c.ui.app_mode = Some(AppMode::Coding)).unwrap();
        assert_eq!(store.default_workspace(), legacy);
        store.update(|c| c.ui.app_mode = None).unwrap();
        assert_eq!(store.default_workspace(), legacy);

        store.update(|c| c.ui.app_mode = Some(AppMode::Work)).unwrap();
        let work_default = store.default_workspace();
        let expected = dirs::document_dir()
            .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(|| paths.home.clone()))
            .join("大结果");
        assert_eq!(work_default, expected);
        assert_eq!(work_default.file_name().and_then(|s| s.to_str()), Some("大结果"));
        assert!(!work_default.starts_with(&paths.home));

        // 纯路径计算不创建目录；空白配置视为未设置。
        store.update(|c| c.workspace.default_dir = Some("   ".into())).unwrap();
        assert_eq!(store.default_workspace(), work_default);
        assert!(!legacy.exists());

        let custom = home.0.join("自定义办公目录");
        store.update(|c| c.workspace.default_dir = Some(custom.to_string_lossy().into_owned())).unwrap();
        assert_eq!(store.default_workspace(), custom);
        assert!(!custom.exists());
    }

    fn legacy_sample_config() -> Config {
        let mut c = Config::default();
        c.defaults.provider = Some("relay".into());
        c.defaults.model = Some("claude-x".into());
        c.providers.insert(
            "relay".into(),
            ProviderEntry {
                name: Some("中转".into()),
                base_url: Some("https://relay.example.com/v1".into()),
                protocol: Some(PROTOCOL_OPENAI_CHAT.into()),
                ..Default::default()
            },
        );
        c.agent.custom_instructions = "保持简洁".into();
        c.agent.roles.push(djg_core::AgentRole {
            id: "my-role".into(),
            name: "我的角色".into(),
            instructions: "只看代码".into(),
            ..Default::default()
        });
        c.permissions.allow.push("bash:cargo test".into());
        c.skills.disabled.push("old-skill".into());
        c.ui.theme = "dark".into();
        c.ui.locale = "zh-CN".into();
        c.mcp.enabled = true;
        c
    }

    #[test]
    fn 旧版_config_toml_打开只读不迁移_首次写入自动迁移并保留原文件备份() {
        let home = TempHome::new();
        let paths = home.paths();
        let original_cfg = legacy_sample_config();
        let original_text = toml_edit::ser::to_string_pretty(&original_cfg).unwrap();
        std::fs::write(paths.config_file(), &original_text).unwrap();

        let store = ConfigStore::open(paths.clone());
        assert!(!store.is_migrated(), "仅打开旧配置不应改动磁盘布局");
        assert_eq!(store.get().agent.custom_instructions, "保持简洁");
        assert_eq!(store.get().skills.disabled, vec!["old-skill".to_string()]);
        assert!(!paths.config_dir().exists());
        assert_eq!(store.config_paths(), vec![paths.config_file()]);

        store.update(|c| c.ui.theme = "light".into()).unwrap();
        assert!(store.is_migrated());
        assert!(!paths.config_file().exists(), "迁移后旧文件应改名移走");
        assert_eq!(std::fs::read_to_string(paths.home.join("config.toml.v1.bak")).unwrap(), original_text);
        for id in ConfigShard::ALL {
            assert!(paths.config_shard_file(id.file_name()).is_file(), "{} 应已写出", id.file_name());
        }
        assert_eq!(store.config_paths().len(), 5);

        let reopened = ConfigStore::open(paths.clone());
        let mut expected = original_cfg.clone();
        expected.ui.theme = "light".into();
        assert_eq!(*reopened.get(), expected);
        assert_eq!(reopened.last_error(), None);

        // 显式 migrate 幂等
        assert!(!reopened.migrate().unwrap());
        assert_eq!(
            std::fs::read_dir(&paths.home)
                .unwrap()
                .filter(|e| { e.as_ref().unwrap().file_name().to_string_lossy().starts_with("config.toml.v1") })
                .count(),
            1,
            "重复打开或迁移不应重复生成备份"
        );
    }

    #[test]
    fn 旧版手改_config_toml_在迁移前持续热重载_迁移后忽略手建的旧文件() {
        let home = TempHome::new();
        let paths = home.paths();
        std::fs::write(paths.config_file(), "[ui]\ntheme = \"dark\"\n").unwrap();
        let store = ConfigStore::open(paths.clone());
        assert_eq!(store.get().ui.theme, "dark");

        std::fs::write(paths.config_file(), "[ui]\ntheme = \"light\"\n").unwrap();
        store.reload(true);
        assert_eq!(store.get().ui.theme, "light");
        assert!(!store.is_migrated());

        store.update(|c| c.agent.max_steps = 77).unwrap();
        assert!(store.is_migrated());
        // 迁移后手工新建同名旧文件：既不读也不合并
        std::fs::write(paths.config_file(), "[ui]\ntheme = \"system\"\n").unwrap();
        store.reload(true);
        assert_eq!(store.get().ui.theme, "light");
        assert_eq!(store.get().agent.max_steps, 77);
        assert_eq!(store.last_error(), None);
    }

    #[test]
    fn 只重写有变化的分片_无关分片里的手写注释不被冲掉() {
        let home = TempHome::new();
        let paths = home.paths();
        let store = ConfigStore::open(paths.clone());
        store.update(|c| c.defaults.provider = Some("deepseek".into())).unwrap();
        assert!(store.is_migrated());

        let models_path = paths.config_shard_file("models.toml");
        let mut models_text = std::fs::read_to_string(&models_path).unwrap();
        models_text.push_str("\n# 用户手写备注\n");
        std::fs::write(&models_path, &models_text).unwrap();
        let before_models = std::fs::read(&models_path).unwrap();
        let before_security = std::fs::read(paths.config_shard_file("security.toml")).unwrap();

        let rev = store.revision();
        store.update(|c| c.ui.theme = "dark".into()).unwrap();
        assert_eq!(std::fs::read(&models_path).unwrap(), before_models, "改主题不应重写 models.toml");
        assert_eq!(std::fs::read(paths.config_shard_file("security.toml")).unwrap(), before_security);
        assert!(store.revision() > rev);

        let rev_noop = store.revision();
        store.update(|_| ()).unwrap();
        assert_eq!(store.revision(), rev_noop, "无变化 update 不应递增 revision");
        assert_eq!(std::fs::read(&models_path).unwrap(), before_models);
    }

    #[test]
    fn 单个分片损坏时热重载保留旧快照_update_备份并修复该分片() {
        let home = TempHome::new();
        let paths = home.paths();
        let store = ConfigStore::open(paths.clone());
        store
            .update(|c| {
                c.permissions.allow.push("bash:ls".into());
                c.defaults.provider = Some("keep-provider".into());
            })
            .unwrap();

        let bad_path = paths.config_shard_file("security.toml");
        std::fs::write(&bad_path, "broken = [").unwrap();
        store.reload(true);
        assert!(store.last_error().is_some());
        assert_eq!(store.get().permissions.allow, vec!["bash:ls".to_string()], "损坏时沿用上一份有效配置");

        store.update(|c| c.ui.theme = "dark".into()).unwrap();
        assert_eq!(store.last_error(), None);
        assert_eq!(std::fs::read_to_string(paths.config_dir().join("security.toml.bak")).unwrap(), "broken = [");
        assert!(std::fs::read_to_string(&bad_path).unwrap().contains("bash:ls"));

        let reopened = ConfigStore::open(paths);
        assert_eq!(reopened.get().permissions.allow, vec!["bash:ls".to_string()]);
        assert_eq!(reopened.get().ui.theme, "dark");
        assert_eq!(reopened.get().defaults.provider.as_deref(), Some("keep-provider"));
    }

    #[test]
    fn 两个实例并发改不同分片与同一分片不同键互不丢更新() {
        let home = TempHome::new();
        let paths = home.paths();
        let a = ConfigStore::open(paths.clone());
        let b = ConfigStore::open(paths.clone());
        a.update(|c| c.agent.max_steps = 111).unwrap();
        b.update(|c| c.defaults.model = Some("other-model".into())).unwrap();

        // 8 个线程并发往同一个 models.toml 里写各自独立的 provider 键，验证锁内重读合并不丢条目。
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let store = if i % 2 == 0 { a.clone() } else { b.clone() };
                std::thread::spawn(move || {
                    store
                        .update(|c| {
                            c.providers.insert(
                                format!("p{i}"),
                                ProviderEntry {
                                    base_url: Some(format!("http://127.0.0.1:{}", 8000 + i)),
                                    ..Default::default()
                                },
                            );
                        })
                        .unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let reopened = ConfigStore::open(paths).get();
        assert_eq!(reopened.agent.max_steps, 111);
        assert_eq!(reopened.defaults.model.as_deref(), Some("other-model"));
        assert_eq!(reopened.providers.len(), 8);
        for i in 0..8 {
            let entry = reopened.providers.get(&format!("p{i}")).expect("provider key must survive");
            assert_eq!(entry.base_url.as_deref(), Some(format!("http://127.0.0.1:{}", 8000 + i).as_str()));
        }
    }

    #[test]
    fn 缺失的分片文件按默认值重载且不影响其他分片() {
        let home = TempHome::new();
        let paths = home.paths();
        let store = ConfigStore::open(paths.clone());
        store
            .update(|c| {
                c.defaults.model = Some("keep-model".into());
                c.ui.theme = "dark".into();
            })
            .unwrap();

        std::fs::remove_file(paths.config_shard_file("ui.toml")).unwrap();
        store.reload(true);
        assert_eq!(store.get().ui.theme, "system");
        assert_eq!(store.get().defaults.model.as_deref(), Some("keep-model"));
        assert_eq!(store.last_error(), None);

        let reopened = ConfigStore::open(paths).get();
        assert_eq!(reopened.ui.theme, "system");
        assert_eq!(reopened.defaults.model.as_deref(), Some("keep-model"));
    }

    #[test]
    fn 分片路径不可读或为目录时_update_报错且不部分写入其他分片() {
        let home = TempHome::new();
        let paths = home.paths();
        let store = ConfigStore::open(paths.clone());
        store.update(|c| c.defaults.model = Some("before-model".into())).unwrap();
        let models_before = std::fs::read(paths.config_shard_file("models.toml")).unwrap();

        let ui_path = paths.config_shard_file("ui.toml");
        std::fs::remove_file(&ui_path).unwrap();
        std::fs::create_dir(&ui_path).unwrap();

        let err = store.update(|c| c.defaults.model = Some("after-model".into())).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(std::fs::read(paths.config_shard_file("models.toml")).unwrap(), models_before);
        assert!(ui_path.is_dir());
    }

    #[test]
    fn 配置总锁被其他文件句柄占用时_update_超时返回错误且不写文件() {
        let home = TempHome::new();
        let paths = home.paths();
        let store = ConfigStore::open(paths.clone());
        store.update(|c| c.ui.theme = "dark".into()).unwrap();
        let ui_before = std::fs::read(paths.config_shard_file("ui.toml")).unwrap();

        let holder = open_lock_file(&paths, true).unwrap();
        holder.try_lock().unwrap();
        let err = store.update(|c| c.ui.theme = "light".into()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(std::fs::read(paths.config_shard_file("ui.toml")).unwrap(), ui_before);
        drop(holder);

        store.update(|c| c.ui.theme = "light".into()).unwrap();
        assert_eq!(store.get().ui.theme, "light");
    }

    #[test]
    fn 显式迁移接口把合法旧文件完整拆到五分片() {
        let home = TempHome::new();
        let paths = home.paths();
        std::fs::write(paths.config_file(), "[defaults]\nmodel = \"m1\"\nprovider = \"p1\"\n").unwrap();
        let store = ConfigStore::open(paths.clone());
        assert!(store.migrate().unwrap());
        assert!(store.is_migrated());
        assert!(!paths.config_file().exists());
        assert_eq!(ConfigStore::open(paths).get().defaults.model.as_deref(), Some("m1"));
    }

    #[test]
    fn 损坏旧配置迁移先备份且提交后才移走原件() {
        let home = TempHome::new();
        let paths = home.paths();
        std::fs::write(paths.config_file(), "[defaults]\nmodel = \"keep-model\"\nprovider = \"p\"\n").unwrap();
        let store = ConfigStore::open(paths.clone());
        assert_eq!(store.get().defaults.model.as_deref(), Some("keep-model"));
        let broken = b"[defaults\nmodel = broken";
        std::fs::write(paths.config_file(), broken).unwrap();

        store.update(|c| c.ui.theme = "dark".into()).unwrap();
        assert!(store.is_migrated());
        assert_eq!(std::fs::read(paths.config_file().with_extension("toml.bak")).unwrap(), broken);
        assert_eq!(std::fs::read(home.paths().home.join("config.toml.v1.bak")).unwrap(), broken);
        assert_eq!(ConfigStore::open(paths).get().defaults.model.as_deref(), Some("keep-model"));
    }

    #[test]
    fn 热重载拿不到配置锁时跳过本轮而不读跨分片中间态() {
        let home = TempHome::new();
        let paths = home.paths();
        let store = ConfigStore::open(paths.clone());
        store.update(|c| c.ui.theme = "dark".into()).unwrap();
        let holder = open_lock_file(&paths, true).unwrap();
        holder.try_lock().unwrap();
        std::fs::write(paths.config_shard_file("ui.toml"), "[ui]\ntheme = \"light\"\n").unwrap();
        store.reload(false);
        assert_eq!(store.get().ui.theme, "dark", "锁被占用时不能发布绕过锁读到的值");
        drop(holder);
        store.reload(true);
        assert_eq!(store.get().ui.theme, "light");
    }

    #[test]
    fn 主循环策略配置检测_重置保留无关字段并钳制并发上限() {
        use djg_core::{RuntimeSettings, ToolDispatchStrategy, TruncatedToolCallsPolicy};

        let d = RuntimeSettings::default();
        let mut settings = crate::config::AgentSettings::default();
        assert!(!settings.has_custom_loop_strategies());

        for case in 0..7 {
            let mut s = crate::config::AgentSettings::default();
            match case {
                0 => s.tool_dispatch_strategy = ToolDispatchStrategy::Serial,
                1 => s.max_parallel_tools = 4,
                2 => s.overflow_prune_tool_outputs = false,
                3 => s.retain_recent_users_after_compaction = false,
                4 => s.commit_ready_summary_on_stop = false,
                5 => s.drain_system_mail_before_stop = false,
                _ => s.truncated_tool_calls = TruncatedToolCallsPolicy::FailEach,
            }
            assert!(s.has_custom_loop_strategies(), "case {case} should detect custom loop strategy");
            s.max_steps = 42;
            s.custom_instructions = "keep me".into();
            s.reset_loop_strategies();
            assert!(!s.has_custom_loop_strategies());
            assert_eq!(s.max_steps, 42);
            assert_eq!(s.custom_instructions, "keep me");
        }

        let home = TempHome::new();
        let store = ConfigStore::open(home.paths());
        store
            .update(|c| {
                c.agent.tool_dispatch_strategy = ToolDispatchStrategy::ParallelOrdered;
                c.agent.max_parallel_tools = 0;
                c.agent.overflow_prune_tool_outputs = false;
                c.agent.retain_recent_users_after_compaction = false;
                c.agent.commit_ready_summary_on_stop = false;
                c.agent.drain_system_mail_before_stop = false;
                c.agent.truncated_tool_calls = TruncatedToolCallsPolicy::FailEach;
            })
            .unwrap();
        let rt = store.runtime_settings();
        assert_eq!(rt.tool_dispatch_strategy, ToolDispatchStrategy::ParallelOrdered);
        assert_eq!(rt.max_parallel_tools, 1);
        assert!(!rt.overflow_prune_tool_outputs);
        assert!(!rt.retain_recent_users_after_compaction);
        assert!(!rt.commit_ready_summary_on_stop);
        assert!(!rt.drain_system_mail_before_stop);
        assert_eq!(rt.truncated_tool_calls, TruncatedToolCallsPolicy::FailEach);

        store.update(|c| c.agent.max_parallel_tools = 99).unwrap();
        assert_eq!(store.runtime_settings().max_parallel_tools, 32);

        settings.reset_loop_strategies();
        assert_eq!(settings.tool_dispatch_strategy, d.tool_dispatch_strategy);
        assert_eq!(settings.max_parallel_tools, d.max_parallel_tools);
    }
}
