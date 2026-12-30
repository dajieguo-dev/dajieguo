//! 社区插件中心。仓库清单与安装选择分开，刷新绝不自动启用代码。
mod runtime;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::{AppPaths, ConfigStore, atomic};
use runtime::{Profile, Runtime};

pub const REPOSITORY: &str = "https://github.com/dajieguo-dev/dajieguo-plugins";
const URL: &str = "https://raw.githubusercontent.com/dajieguo-dev/dajieguo-plugins/main/catalog.json";
const BUNDLED: &[u8] = include_bytes!("bundled.json");
const MAX_CATALOG: usize = 512 * 1024;
const MAX_STATE: usize = 4 * MAX_CATALOG;

fn invalid() -> String {
    ::djg_l10n::t!("插件格式、版本或完整性校验失败，已保留原有设置。").into()
}

fn storage_error() -> String {
    ::djg_l10n::t!("无法读写插件数据，请检查磁盘空间和目录权限。").into()
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Harness,
    Addon,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    pub version: [u16; 3],
    zh: String,
    en: String,
    pub prompts: Vec<String>,
    pub sha256: String,
    wasm: String,
}

impl Package {
    pub fn version_text(&self) -> String {
        let [a, b, c] = self.version;
        format!("{a}.{b}.{c}")
    }

    pub fn description(&self) -> &str {
        if djg_l10n::code().starts_with("zh") { &self.zh } else { &self.en }
    }

    fn compile(&self, profile: &mut Profile) -> Result<(), String> {
        let text_ok = |s: &str, max: usize| !s.trim().is_empty() && s.len() <= max && !s.chars().any(char::is_control);
        if self.id.is_empty()
            || self.id.len() > 48
            || !self.id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || !text_ok(&self.name, 64)
            || !text_ok(&self.zh, 512)
            || !text_ok(&self.en, 512)
            || self.prompts.len() > 16
            || self.prompts.iter().any(|s| !text_ok(s, 2048))
            || self.wasm.len() > 24 * 1024
        {
            return Err(invalid());
        }
        let bytes = STANDARD.decode(&self.wasm).map_err(|_| invalid())?;
        if djg_core::sha256_hex(&bytes) != self.sha256 {
            return Err(invalid());
        }
        profile.add(self, &bytes)
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Catalog {
    schema: u32,
    plugins: Vec<Package>,
}

impl Catalog {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAX_CATALOG {
            return Err(invalid());
        }
        let catalog: Self = serde_json::from_slice(bytes).map_err(|_| invalid())?;
        let mut ids = BTreeSet::new();
        if catalog.schema != 1 || catalog.plugins.is_empty() || catalog.plugins.len() > 48 {
            return Err(invalid());
        }
        for package in &catalog.plugins {
            if !ids.insert(&package.id) {
                return Err(invalid());
            }
            package.compile(&mut Profile::default())?;
        }
        Ok(catalog)
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Installed {
    pub package: Package,
    pub enabled: bool,
    pub previous: Option<Package>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    schema: u32,
    catalog: Catalog,
    pub installed: Vec<Installed>,
    pub refreshed: bool,
}

impl Snapshot {
    fn initial() -> Self {
        Self {
            schema: 1,
            catalog: serde_json::from_slice(BUNDLED).expect("invalid bundled catalog"),
            installed: Vec::new(),
            refreshed: false,
        }
    }

    pub fn packages(&self) -> impl Iterator<Item = &Package> {
        self.catalog
            .plugins
            .iter()
            .chain(self.installed.iter().filter_map(|i| self.available(&i.package.id).is_none().then_some(&i.package)))
    }

    fn available(&self, id: &str) -> Option<&Package> {
        self.catalog.plugins.iter().find(|p| p.id == id)
    }

    pub fn local(&self, id: &str) -> Option<&Installed> {
        self.installed.iter().find(|i| i.package.id == id)
    }

    pub fn active(&self) -> Option<&Package> {
        self.installed.iter().find(|i| i.enabled && i.package.kind == Kind::Harness).map(|i| &i.package)
    }

    fn validate(&self) -> Result<Profile, String> {
        if self.schema != 1 || self.installed.len() > 48 {
            return Err(invalid());
        }
        let mut ids = BTreeSet::new();
        let mut harness = false;
        let mut profile = Profile::default();
        for item in &self.installed {
            let p = &item.package;
            if !ids.insert(&p.id) {
                return Err(invalid());
            }
            if item.enabled && p.kind == Kind::Harness {
                if harness {
                    return Err(invalid());
                }
                harness = true;
            }
            if let Some(candidate) = self.available(&p.id)
                && (p.kind != candidate.kind || (p.version == candidate.version && p != candidate))
            {
                return Err(invalid());
            }
            if let Some(old) = &item.previous {
                if old.id != p.id || old.kind != p.kind || old.version >= p.version {
                    return Err(invalid());
                }
                old.compile(&mut Profile::default())?;
            }
            if item.enabled {
                p.compile(&mut profile)?;
            } else {
                p.compile(&mut Profile::default())?;
            }
        }
        Ok(profile)
    }

    fn apply(&mut self, action: Action, id: &str) -> Result<(), String> {
        let index = self.installed.iter().position(|i| i.package.id == id);
        let missing = || ::djg_l10n::t!("找不到插件：{}", id);
        match action {
            Action::Default => self.installed.iter_mut().for_each(|i| i.enabled = false),
            Action::Enable => {
                if index.is_none() {
                    let package = self.available(id).ok_or_else(missing)?.clone();
                    self.installed.push(Installed { package, enabled: false, previous: None });
                }
                if self.local(id).ok_or_else(missing)?.package.kind == Kind::Harness {
                    for i in &mut self.installed {
                        if i.package.kind == Kind::Harness {
                            i.enabled = false;
                        }
                    }
                }
                self.installed.iter_mut().find(|i| i.package.id == id).ok_or_else(missing)?.enabled = true;
            }
            Action::Disable => self.installed[index.ok_or_else(missing)?].enabled = false,
            Action::Remove => {
                self.installed.remove(index.ok_or_else(missing)?);
            }
            Action::Update => {
                let candidate = self.available(id).ok_or_else(missing)?.clone();
                let item = &mut self.installed[index.ok_or_else(missing)?];
                if candidate.version <= item.package.version || candidate.kind != item.package.kind {
                    return Err(::djg_l10n::t!("没有可用的更高版本。").into());
                }
                item.previous = Some(std::mem::replace(&mut item.package, candidate));
            }
            Action::Rollback => {
                let item = &mut self.installed[index.ok_or_else(missing)?];
                item.package = item.previous.take().ok_or_else(|| ::djg_l10n::t!("没有可回退的版本。").to_string())?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub enum Action {
    Enable,
    Disable,
    Update,
    Rollback,
    Remove,
    Default,
}

pub struct Center {
    dir: PathBuf,
    live: Arc<Runtime>,
    state: RwLock<Arc<Snapshot>>,
    writer: Mutex<()>,
    problem: RwLock<Option<String>>,
    changed: tokio::sync::watch::Sender<()>,
}

impl Center {
    pub fn open(paths: &AppPaths) -> Arc<Self> {
        let center = Arc::new(Self {
            dir: paths.home.join("plugins"),
            live: Arc::default(),
            state: RwLock::new(Arc::new(Snapshot::initial())),
            writer: Mutex::new(()),
            problem: RwLock::new(None),
            changed: tokio::sync::watch::channel(()).0,
        });
        if center.reload().is_err() {
            // 避免损坏的停用命令规则在下次启动时悄悄变成允许。
            center.live.publish(Profile::blocked());
            *center.problem.write() = Some(::djg_l10n::t!("插件状态损坏，工具已暂停。可备份损坏文件并重置。").into());
        }
        center
    }

    pub(crate) fn register(&self, mut builder: djg_core::HarnessBuilder) -> djg_core::HarnessBuilder {
        builder.section(self.live.clone()).tool_filter(self.live.clone());
        builder.workflow(self.live.clone())
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.state.read().clone()
    }
    pub fn problem(&self) -> Option<String> {
        self.problem.read().clone()
    }

    fn read(&self) -> Result<Snapshot, String> {
        let file = match File::open(self.dir.join("state.json")) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Snapshot::initial()),
            Err(_) => return Err(storage_error()),
        };
        let mut bytes = Vec::new();
        file.take((MAX_STATE + 1) as u64).read_to_end(&mut bytes).map_err(|_| storage_error())?;
        if bytes.len() > MAX_STATE {
            return Err(invalid());
        }
        serde_json::from_slice(&bytes).map_err(|_| invalid())
    }

    fn publish(&self, state: Snapshot, profile: Profile) {
        let mut current = self.state.write();
        self.live.publish(profile);
        *current = Arc::new(state);
        *self.problem.write() = None;
        self.changed.send_replace(());
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changed.subscribe()
    }

    /// 仅桌面端订阅本地原子替换，命令行修改也能在下一轮生效。不在后台联网。
    pub async fn monitor(weak: std::sync::Weak<Self>) {
        let mut last = None;
        loop {
            let Some(center) = weak.upgrade() else { break };
            let stamp =
                tokio::fs::metadata(center.dir.join("state.json")).await.ok().map(|m| (m.modified().ok(), m.len()));
            if stamp != last {
                last = stamp;
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = center.reload() {
                        let mut problem = center.problem.write();
                        if problem.is_none() {
                            *problem = Some(e);
                            center.changed.send_replace(());
                        }
                    }
                })
                .await;
            } else {
                drop(center);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    pub fn reload(&self) -> Result<(), String> {
        let _guard = self.writer.lock();
        let state = self.read()?;
        if state != *self.snapshot() || self.problem().is_some() {
            Catalog::parse(&serde_json::to_vec(&state.catalog).map_err(|_| invalid())?)?;
            let profile = state.validate()?;
            self.publish(state, profile);
        }
        Ok(())
    }

    fn file_lock(&self) -> Result<File, String> {
        std::fs::create_dir_all(&self.dir).map_err(|_| storage_error())?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("center.lock"))
            .map_err(|_| storage_error())?;
        atomic::lock_with_grace(&lock, Duration::from_millis(500)).map_err(|_| storage_error())?;
        Ok(lock)
    }

    pub fn recover(&self) -> Result<(), String> {
        let _guard = self.writer.lock();
        let _lock = self.file_lock()?;
        if self.problem().is_none() {
            return Err(invalid());
        }
        // 其他进程已修复时保留它的版本。
        if let Ok(state) = self.read()
            && Catalog::parse(&serde_json::to_vec(&state.catalog).map_err(|_| invalid())?).is_ok()
            && let Ok(profile) = state.validate()
        {
            self.publish(state, profile);
            return Ok(());
        }
        let file = self.dir.join("state.json");
        if !file.is_file() {
            return Err(storage_error());
        }
        std::fs::rename(&file, self.dir.join(format!("state-{}.bad", djg_core::new_id())))
            .map_err(|_| storage_error())?;
        self.publish(Snapshot::initial(), Profile::default());
        Ok(())
    }

    fn change(
        &self,
        expected: &Arc<Snapshot>,
        operation: impl FnOnce(&mut Snapshot) -> Result<(), String>,
    ) -> Result<(), String> {
        let _guard = self.writer.lock();
        let _lock = self.file_lock()?;
        let mut next = self.read()?;
        if next != **expected || !Arc::ptr_eq(expected, &self.snapshot()) {
            return Err(::djg_l10n::t!("插件状态已变化，请重新加载后再试。").into());
        }
        operation(&mut next)?;
        let profile = next.validate()?;
        let bytes = serde_json::to_vec(&next).map_err(|_| invalid())?;
        if bytes.len() > MAX_STATE {
            return Err(invalid());
        }
        atomic::write_private_atomic(&self.dir.join("state.json"), &bytes).map_err(|_| storage_error())?;
        self.publish(next, profile);
        Ok(())
    }

    pub fn apply(&self, snapshot: &Arc<Snapshot>, action: Action, id: &str) -> Result<(), String> {
        self.change(snapshot, |s| s.apply(action, id))
    }

    pub fn import_catalog(&self, snapshot: &Arc<Snapshot>, bytes: &[u8]) -> Result<(), String> {
        let catalog = Catalog::parse(bytes)?;
        self.change(snapshot, |s| {
            for package in &catalog.plugins {
                if let Some(old) = s.available(&package.id)
                    && (old.version > package.version
                        || old.kind != package.kind
                        || old.version == package.version && old != package)
                {
                    return Err(invalid());
                }
            }
            s.catalog = catalog;
            s.refreshed = true;
            Ok(())
        })
    }

    pub async fn refresh(self: &Arc<Self>, config: Arc<ConfigStore>) -> Result<(), String> {
        let snapshot = self.snapshot();
        let bytes = fetch(config).await?;
        let center = self.clone();
        tokio::task::spawn_blocking(move || center.import_catalog(&snapshot, &bytes)).await.map_err(|_| invalid())?
    }
}

async fn fetch(config: Arc<ConfigStore>) -> Result<Vec<u8>, String> {
    let network = || ::djg_l10n::t!("无法获取 GitHub 插件清单，请检查网络或代理设置。").to_string();
    let client = crate::llm_http::Http::new(config).client().map_err(|_| network())?;
    let request = client.get(URL).timeout(Duration::from_secs(25)).build().map_err(|_| network())?;
    let mut monitor = crate::netlog::begin_reqwest(crate::netlog::NetworkSource::Update, "plugin_catalog", &request);
    let result = async {
        let mut response = client.execute(request).await.map_err(|_| network())?;
        if let Some(log) = &mut monitor {
            log.set_response_meta(response.status().as_u16(), response.headers());
        }
        if !response.status().is_success() {
            return Err(network());
        }
        let mut bytes = Vec::new();
        while let Some(part) = response.chunk().await.map_err(|_| network())? {
            if bytes.len() + part.len() > MAX_CATALOG {
                return Err(invalid());
            }
            bytes.extend_from_slice(&part);
        }
        Ok(bytes)
    }
    .await;
    if let Some(log) = monitor {
        match &result {
            Ok(bytes) => log.finish_with_body(bytes),
            Err(e) => log.finish_error(e.clone()),
        }
    }
    result
}
