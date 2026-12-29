//! MCP 服务的管理：按配置启动 / 停止，保存每个服务的工具清单，给会话提供工具，处理工具调用。
//!
//! 一个服务一个 `Entry`，配置里「会运行什么、连到哪里」变了（或没确认）就换一个新的。连接是惰性重连的：
//! 本机程序退出、远端会话丢了，之后有会话要用它的工具、或者有调用打过来时再启动，不会一直重试。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use djg_core::{SessionMeta, Tool, ToolContext, ToolOutput, ToolSource};
use parking_lot::Mutex;
use serde_json::Value;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::client::{Era, McpClient, ToolList};
use super::search::{McpCallTool, McpToolSearchTool};
use super::settings::{
    DEFAULT_DEFER_SCHEMA_BYTES, DEFAULT_DEFER_THRESHOLD, McpServer, McpSettings, RULE_ALLOW, RULE_DENY, env_key,
};
use super::stdio::{Launch, SIG_KILL, SIG_TERM, alive, resolve_program, signal_group};
use super::tool::{Hint, McpTool, ToolInfo, alias, arguments_object, render};
use super::wire::McpError;
use crate::config::ConfigStore;
use crate::paths::AppPaths;
use crate::workbench::Workbench;
use crate::{llm_http, shell_env};

/// 新版服务没有给出缓存时间时，多久重新取一次工具清单。
const DEFAULT_TTL: Duration = Duration::from_secs(300);

/// 连不上之后，下一次自动再试之前至少隔多久（越失败隔得越久）。
fn backoff(failures: u32) -> Duration {
    Duration::from_secs((15u64 << failures.min(6)).min(600))
}

/// 「本会话允许」的规则文字：绑定服务、工具和工具说明的摘要。
pub fn session_rule(server_id: &str, tool: &str, digest: &str) -> String {
    format!("mcp:{server_id}/{tool}@{digest}")
}

/// [`session_rule`] 的反向：拆出（服务 ID，工具名，摘要）。服务 ID 里没有 `/`，摘要里没有 `@`。
pub fn parse_session_rule(text: &str) -> Option<(&str, &str, &str)> {
    let (server, rest) = text.strip_prefix("mcp:")?.split_once('/')?;
    let (tool, digest) = rest.rsplit_once('@')?;
    (!server.is_empty() && !tool.is_empty() && !digest.is_empty()).then_some((server, tool, digest))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum State {
    #[default]
    Stopped,
    Starting,
    Ready,
    Failed,
}

/// 一个服务现在的情况，给设置页看。
#[derive(Clone, Debug, Default)]
pub struct ServerStatus {
    pub state: State,
    /// 失败的原因。
    pub message: String,
    /// 本机程序最后输出的几行。
    pub stderr: String,
    pub tools: Vec<ToolInfo>,
    /// 因为定义不合规而没有接入的工具及原因。
    pub skipped: Vec<String>,
    /// 服务自己报的名字和版本。
    pub server_name: String,
    pub server_version: String,
    /// 协商好的协议版本。
    pub protocol: String,
    pub pid: Option<u32>,
}

/// 权限判断要知道的：一个给模型的工具名对应哪个服务的哪个工具，工具现在的摘要是什么。
#[derive(Clone, Debug)]
pub struct McpTarget {
    pub server_id: String,
    pub server_name: String,
    pub tool: String,
    pub title: String,
    pub digest: String,
    pub hint: Hint,
}

#[derive(Default)]
struct EntryState {
    status: State,
    message: String,
    stderr: String,
    client: Option<Arc<McpClient>>,
    tools: Vec<Arc<McpTool>>,
    skipped: Vec<String>,
    server_name: String,
    server_version: String,
    protocol: String,
    listed_at: Option<Instant>,
    ttl: Option<Duration>,
    refreshing: bool,
    /// 连续失败了几次。
    failures: u32,
    /// 失败之后最早什么时候可以自动再试。
    retry_at: Option<Instant>,
}

struct Entry {
    id: String,
    /// 当前生效的配置：规则、超时、预算这些热更新；「会运行什么」变了就是新的 `Entry`。
    server: Mutex<McpServer>,
    /// 同一时间只有一个连接 / 重连在进行。
    gate: tokio::sync::Mutex<()>,
    state: Mutex<EntryState>,
    /// 当前这条连接的监视任务靠它停下来。
    stop: Mutex<CancellationToken>,
}

impl Entry {
    fn new(server: McpServer) -> Arc<Self> {
        Arc::new(Self {
            id: server.server_id.clone(),
            server: Mutex::new(server),
            gate: tokio::sync::Mutex::new(()),
            state: Mutex::new(EntryState::default()),
            stop: Mutex::new(CancellationToken::new()),
        })
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(u64::from(self.server.lock().timeout_secs))
    }
}

/// 这个服务现在该不该运行：开着、用户确认过当前这一版、至少给了一个项目、配置本身没问题。
fn runnable(server: &McpServer) -> bool {
    server.enabled && server.confirmed() && !server.project_allowlist.is_empty() && server.validate().is_ok()
}

struct Failure {
    message: String,
    stderr: String,
}

struct ToolsCacheEntry {
    mcp_version: u64,
    config_rev: u64,
    project: String,
    entries: Vec<Arc<Entry>>,
    tools: Vec<Arc<dyn Tool>>,
}

pub struct Inner {
    config: Arc<ConfigStore>,
    workbench: Arc<Workbench>,
    paths: AppPaths,
    rt: tokio::runtime::Handle,
    http: llm_http::Http,
    entries: Mutex<HashMap<String, Arc<Entry>>>,
    /// 上一次对账时的配置：不一样了就再对一次（不管是设置页改的还是手改了配置文件）。
    applied: Mutex<Option<McpSettings>>,
    /// （根会话，服务）→ 这个会话里已经调用的次数。
    budget: Mutex<HashMap<(String, String), u32>>,
    /// 工作文件夹 → 最近一次算好的工具列表（按 MCP version、config revision 和 project_id 失效）。
    tools_cache: Mutex<HashMap<PathBuf, ToolsCacheEntry>>,
    /// 状态有变化就加一，设置页据此刷新。
    changed: watch::Sender<u64>,
    version: AtomicU64,
    me: Weak<Inner>,
}

pub struct McpHost {
    inner: Arc<Inner>,
}

impl McpHost {
    pub fn new(
        config: Arc<ConfigStore>,
        workbench: Arc<Workbench>,
        paths: AppPaths,
        rt: tokio::runtime::Handle,
    ) -> Arc<Self> {
        let inner = Arc::new_cyclic(|me| Inner {
            http: llm_http::Http::new(config.clone()),
            config,
            workbench,
            paths,
            rt,
            entries: Mutex::new(HashMap::new()),
            applied: Mutex::new(None),
            budget: Mutex::new(HashMap::new()),
            tools_cache: Mutex::new(HashMap::new()),
            changed: watch::channel(0).0,
            version: AtomicU64::new(0),
            me: me.clone(),
        });
        Arc::new(Self { inner })
    }

    /// 按当前配置对一遍账：该启动的启动，该停的停。配置变了之后调用（也会在有会话用到工具时自动检查）。
    pub fn reconcile(&self) {
        self.inner.reconcile();
    }

    /// 重新启动一个服务（改了它的密钥、令牌之后）。
    pub fn restart(&self, server_id: &str) {
        self.inner.restart(server_id);
    }

    /// 重新取一遍工具清单。
    pub fn refresh(&self, server_id: &str) {
        let inner = self.inner.clone();
        let entry = inner.entries.lock().get(server_id).cloned();
        if let Some(entry) = entry {
            let rt = inner.rt.clone();
            rt.spawn(async move { inner.refresh(&entry).await });
        }
    }

    pub fn status(&self, server_id: &str) -> ServerStatus {
        let entry = self.inner.entries.lock().get(server_id).cloned();
        let Some(entry) = entry else { return ServerStatus::default() };
        let state = entry.state.lock();
        ServerStatus {
            state: state.status,
            message: state.message.clone(),
            stderr: state.stderr.clone(),
            tools: state.tools.iter().map(|tool| tool.info()).collect(),
            skipped: state.skipped.clone(),
            server_name: state.server_name.clone(),
            server_version: state.server_version.clone(),
            protocol: state.protocol.clone(),
            pid: state.client.as_ref().and_then(|client| client.pid()),
        }
    }

    /// 状态有变化时会收到一个新的数字。
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.inner.changed.subscribe()
    }

    /// 给模型看的工具名对应的服务和工具。服务连不上了也找得到（上一次取到的清单还留着），
    /// 这样正在进行的调用还能走完权限判断；已经被移除的服务找不到。
    pub fn target(&self, alias: &str) -> Option<McpTarget> {
        let server_id = alias.strip_prefix("mcp__")?.split_once("__")?.0;
        let entry = self.inner.entries.lock().get(server_id).cloned()?;
        let tool = entry.state.lock().tools.iter().find(|tool| tool.alias == alias).cloned()?;
        Some(McpTarget {
            server_id: tool.server_id.clone(),
            server_name: tool.server_name.clone(),
            tool: tool.tool_name().to_string(),
            title: tool.title().to_string(),
            digest: tool.digest().to_string(),
            hint: Hint::of(tool.def.annotations.as_ref()),
        })
    }

    /// 「始终允许」：记下允许，绑定工具说明的摘要。
    pub fn remember_allow(&self, server_id: &str, tool: &str, digest: &str) -> std::io::Result<()> {
        self.inner.config.update(|config| {
            if let Some(server) = config.mcp.servers.iter_mut().find(|server| server.server_id == server_id) {
                server.set_rule(tool, RULE_ALLOW, digest);
            }
        })
    }

    /// 把一个服务存在凭据库里的令牌和环境变量都删掉（移除服务时）。
    pub fn purge_credentials(&self, server: &McpServer) {
        let credentials = self.inner.config.credentials();
        let mut keys = vec![super::settings::token_key(&server.server_id)];
        keys.extend(server.secret_env.iter().map(|name| env_key(&server.server_id, name)));
        for key in keys {
            if let Err(e) = credentials.remove(&key) {
                log::warn!("删除 MCP 服务 {} 的凭据失败：{e}", server.server_id);
            }
        }
    }

    /// 应用退出时：把所有本机程序停掉（先请它们自己退出，不行再强杀）。不依赖异步运行时。
    pub fn shutdown_blocking(&self) {
        let entries: Vec<Arc<Entry>> = self.inner.entries.lock().values().cloned().collect();
        let mut pids = Vec::new();
        for entry in &entries {
            // 先取消所有进行中的 connect/watch，避免新连接在退出过程中继续拉起子进程。
            entry.stop.lock().cancel();
            if let Some(pid) = entry.state.lock().client.as_ref().and_then(|client| client.pid())
                && pid != 0
            {
                pids.push(pid);
            }
        }
        for pid in &pids {
            signal_group(*pid, SIG_TERM);
        }
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline && pids.iter().any(|pid| alive(*pid)) {
            std::thread::sleep(Duration::from_millis(50));
        }
        for pid in pids {
            if alive(pid) {
                signal_group(pid, SIG_KILL);
            }
        }
    }
}

impl ToolSource for McpHost {
    fn tools_for(&self, meta: &SessionMeta) -> Vec<Arc<dyn Tool>> {
        self.inner.tools_for(meta)
    }
}

// ---------------------------------------------------------------- 对账与连接

impl Inner {
    fn changed(&self) {
        let version = self.version.fetch_add(1, Ordering::Relaxed) + 1;
        self.changed.send_replace(version);
    }

    fn is_current(&self, entry: &Arc<Entry>) -> bool {
        self.entries.lock().get(&entry.id).is_some_and(|current| Arc::ptr_eq(current, entry))
    }

    fn reconcile(self: &Arc<Self>) {
        let mut starting = Vec::new();
        let mut stopping = Vec::new();
        {
            // 持有 entries 锁期间原子读取配置并更新 applied 与 entries，避免并发对账导致 applied 与 entries 永久漂移。
            let mut entries = self.entries.lock();
            let config = self.config.get();
            let settings = &config.mcp;
            *self.applied.lock() = Some(settings.clone());
            let wanted: Vec<&McpServer> = if settings.enabled {
                settings.servers.iter().filter(|server| runnable(server)).collect()
            } else {
                Vec::new()
            };
            let gone: Vec<String> = entries
                .iter()
                .filter(|(id, entry)| match wanted.iter().find(|server| &server.server_id == *id) {
                    Some(server) => !entry.server.lock().same_identity(server),
                    None => true,
                })
                .map(|(id, _)| id.clone())
                .collect();
            for id in gone {
                stopping.extend(entries.remove(&id));
            }
            for server in wanted {
                match entries.get(&server.server_id) {
                    Some(entry) => *entry.server.lock() = server.clone(),
                    None => {
                        let entry = Entry::new(server.clone());
                        entries.insert(entry.id.clone(), entry.clone());
                        starting.push(entry);
                    }
                }
            }
        }
        for entry in stopping {
            let inner = self.clone();
            self.rt.spawn(async move { inner.stop(&entry).await });
        }
        for entry in starting {
            self.spawn_start(entry);
        }
        self.changed();
    }

    /// 配置和上次对账时不一样了就再对一次。
    fn sync(self: &Arc<Self>) {
        let config = self.config.get();
        let drifted = self.applied.lock().as_ref().is_none_or(|applied| *applied != config.mcp);
        if drifted {
            self.reconcile();
        }
    }

    fn restart(self: &Arc<Self>, server_id: &str) {
        let entry = self.entries.lock().get(server_id).cloned();
        match entry {
            Some(entry) => {
                let inner = self.clone();
                self.rt.spawn(async move {
                    inner.stop_client(&entry).await;
                    inner.start(&entry).await;
                });
            }
            None => self.reconcile(),
        }
    }

    fn spawn_start(self: &Arc<Self>, entry: Arc<Entry>) {
        let inner = self.clone();
        self.rt.spawn(async move { inner.start(&entry).await });
    }

    /// 停掉并丢掉一个服务。
    async fn stop(&self, entry: &Arc<Entry>) {
        self.stop_client(entry).await;
        entry.state.lock().status = State::Stopped;
        self.changed();
    }

    async fn stop_client(&self, entry: &Arc<Entry>) {
        // 先取消进行中的 connect/watch，再等 gate，避免 stop/restart 干等整个连接超时。
        entry.stop.lock().cancel();
        let _gate = entry.gate.lock().await;
        entry.stop.lock().cancel();
        *entry.stop.lock() = CancellationToken::new();
        let client = {
            let mut state = entry.state.lock();
            state.status = State::Stopped;
            state.client.take()
        };
        if let Some(client) = client {
            client.shutdown().await;
        }
        self.changed();
    }

    fn live_client(&self, entry: &Arc<Entry>) -> Option<Arc<McpClient>> {
        let state = entry.state.lock();
        state.client.clone().filter(|client| state.status == State::Ready && client.closed().is_none())
    }

    /// 连接并取工具清单。已经连着就什么都不做；别人正在连就等它连完。
    async fn start(self: &Arc<Self>, entry: &Arc<Entry>) {
        let _gate = entry.gate.lock().await;
        if !self.is_current(entry) || self.live_client(entry).is_some() {
            return;
        }
        let old = {
            let mut state = entry.state.lock();
            state.status = State::Starting;
            state.message.clear();
            state.stderr.clear();
            state.retry_at = None;
            state.client.take()
        };
        entry.stop.lock().cancel();
        let stop = CancellationToken::new();
        *entry.stop.lock() = stop.clone();
        if let Some(old) = old {
            old.shutdown().await;
        }
        self.changed();

        let server = entry.server.lock().clone();
        let outcome = tokio::select! {
            _ = stop.cancelled() => {
                return;
            }
            outcome = self.connect(&server) => outcome,
        };
        // 连接期间这个服务可能已经被停掉、被换掉了
        if !self.is_current(entry) || stop.is_cancelled() {
            if let Ok((client, _)) = outcome {
                client.shutdown().await;
            }
            return;
        }
        match outcome {
            Ok((client, list)) => {
                self.install(entry, &client, list);
                log::info!(
                    "MCP 服务 {} 已就绪（协议 {}，{} 个工具）",
                    server.server_id,
                    client.version(),
                    entry.state.lock().tools.len()
                );
                self.watch(entry.clone(), client, stop);
            }
            Err(failure) => {
                log::warn!("MCP 服务 {} 启动失败：{}", server.server_id, failure.message);
                let mut state = entry.state.lock();
                state.status = State::Failed;
                state.message = failure.message;
                state.stderr = failure.stderr;
                state.failures += 1;
                state.retry_at = Some(Instant::now() + backoff(state.failures));
            }
        }
        self.changed();
    }

    async fn connect(&self, server: &McpServer) -> Result<(Arc<McpClient>, ToolList), Failure> {
        let timeout = Duration::from_secs(u64::from(server.timeout_secs));
        let fail = |message: String| Failure { message, stderr: String::new() };
        let connected = if server.is_stdio() {
            let launch = self.launch(server).map_err(|e| fail(e.to_string()))?;
            McpClient::connect_stdio(launch, timeout).await
        } else {
            let http = self.http.client().map_err(|e| fail(e.to_string()))?;
            let token = server.credential_ref.as_deref().and_then(|key| self.config.credentials().get(key));
            McpClient::connect_http(http, server.url.trim(), token, timeout).await
        };
        let client = Arc::new(connected.map_err(|e| Failure { message: e.error.to_string(), stderr: e.stderr })?);
        match client.list_tools(timeout).await {
            Ok(list) => Ok((client, list)),
            Err(e) => {
                let stderr = client.stderr_tail();
                client.shutdown().await;
                Err(Failure { message: e.to_string(), stderr })
            }
        }
    }

    /// 本机程序怎么启动：环境只有 Agent 命令默认继承的那些，加上用户明确放行或填写的。
    fn launch(&self, server: &McpServer) -> Result<Launch, McpError> {
        let mut env = shell_env::agent_env(&server.env_passthrough);
        let mut set = |name: &str, value: &str| {
            let same = |key: &str| if cfg!(windows) { key.eq_ignore_ascii_case(name) } else { key == name };
            env.retain(|(key, _)| !same(key));
            env.push((name.to_string(), value.to_string()));
        };
        for (name, value) in &server.env {
            set(name, value);
        }
        for name in &server.secret_env {
            let Some(value) = self.config.credentials().get(&env_key(&server.server_id, name)) else {
                return Err(McpError::Transport(::djg_l10n::t!("环境变量 {name} 的密钥还没有填写。"; name: name)));
            };
            set(name, &value);
        }
        let program = resolve_program(&server.command, &env)?;
        let cwd = self.paths.mcp_dir().join(&server.server_id);
        std::fs::create_dir_all(&cwd).map_err(|e| {
            McpError::Transport(::djg_l10n::t!("无法创建服务的工作目录 {path}：{e}"; path: cwd.display(), e: e))
        })?;
        Ok(Launch { label: server.server_id.clone(), program, args: server.args.clone(), env, cwd })
    }

    fn build_tools(&self, server: &McpServer, list: &ToolList) -> (Vec<Arc<McpTool>>, Vec<String>) {
        let mut skipped = list.skipped.clone();
        let mut names = std::collections::HashSet::new();
        let mut tools = Vec::new();
        for def in &list.tools {
            let alias = alias(&server.server_id, &def.name);
            if !names.insert(alias.clone()) {
                skipped.push(format!("{}: name clashes with another tool", def.name));
                continue;
            }
            tools.push(Arc::new(McpTool {
                host: self.me.clone(),
                server_id: server.server_id.clone(),
                server_name: server.name.clone(),
                identity: server.fingerprint(),
                alias,
                def: def.clone(),
            }));
        }
        (tools, skipped)
    }

    fn install(&self, entry: &Arc<Entry>, client: &Arc<McpClient>, list: ToolList) {
        let server = entry.server.lock().clone();
        let (tools, skipped) = self.build_tools(&server, &list);
        let info = client.info();
        let mut state = entry.state.lock();
        state.client = Some(client.clone());
        state.tools = tools;
        state.skipped = skipped;
        state.server_name = info.name.clone();
        state.server_version = info.version.clone();
        state.protocol = client.version().to_string();
        state.listed_at = Some(Instant::now());
        state.ttl = list.ttl;
        state.refreshing = false;
        state.status = State::Ready;
        state.message.clear();
        state.stderr.clear();
        state.failures = 0;
        state.retry_at = None;
    }

    /// 盯着一条连接：服务说工具清单变了就重新取；本机程序退出了就记下来。
    fn watch(self: &Arc<Self>, entry: Arc<Entry>, client: Arc<McpClient>, stop: CancellationToken) {
        let inner = Arc::downgrade(self);
        self.rt.spawn(async move {
            let mut notes = client.notes();
            let mut closed = client.watch_closed();
            loop {
                let exited = async {
                    match closed.as_mut() {
                        Some(closed) => {
                            let _ = closed.wait_for(|gone| *gone).await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                };
                tokio::select! {
                    _ = stop.cancelled() => return,
                    _ = exited => {
                        if let Some(inner) = inner.upgrade() {
                            inner.on_closed(&entry, &client);
                        }
                        return;
                    }
                    note = notes.recv() => {
                        let relist = match note {
                            Ok(note) => note.method == "notifications/tools/list_changed",
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => true,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                        };
                        if relist && let Some(inner) = inner.upgrade() {
                            inner.refresh(&entry).await;
                        }
                    }
                }
            }
        });
    }

    /// 连接断了。只有它还是这个服务当前的连接才算数。
    fn on_closed(&self, entry: &Arc<Entry>, client: &Arc<McpClient>) {
        let mut state = entry.state.lock();
        if !state.client.as_ref().is_some_and(|current| Arc::ptr_eq(current, client)) {
            return;
        }
        state.client = None;
        state.status = State::Failed;
        state.message = client.closed().unwrap_or_default();
        state.stderr = client.stderr_tail();
        state.failures += 1;
        state.retry_at = Some(Instant::now() + backoff(state.failures));
        drop(state);
        log::warn!("MCP 服务 {} 的连接断了", entry.id);
        self.changed();
    }

    /// 重新取工具清单；内容有变化才替换（工具的名字、说明、参数的摘要）。
    async fn refresh(self: &Arc<Self>, entry: &Arc<Entry>) {
        let Some(client) = self.live_client(entry) else {
            entry.state.lock().refreshing = false;
            return;
        };
        let timeout = entry.timeout();
        let outcome = client.list_tools(timeout).await;
        let server = entry.server.lock().clone();
        match outcome {
            Ok(list) => {
                // 先在持有 entry.state 之前校验 is_current，避免与 shutdown_blocking 形成 entries <-> entry.state AB-BA 死锁。
                let current_entry = self.is_current(entry);
                let (tools, skipped) = self.build_tools(&server, &list);
                let mut state = entry.state.lock();
                state.refreshing = false;
                let still_same_client = current_entry && state.client.as_ref().is_some_and(|c| Arc::ptr_eq(c, &client));
                if !still_same_client {
                    return;
                }
                let same = state.tools.len() == tools.len()
                    && state
                        .tools
                        .iter()
                        .zip(&tools)
                        .all(|(old, new)| old.alias == new.alias && old.digest() == new.digest());
                if !same {
                    state.tools = tools;
                    log::info!("MCP 服务 {} 的工具清单有变化，已更新", entry.id);
                }
                state.skipped = skipped;
                state.listed_at = Some(Instant::now());
                state.ttl = list.ttl;
                drop(state);
                if !same {
                    self.changed();
                }
            }
            Err(McpError::Closed(_)) => {
                entry.state.lock().refreshing = false;
                self.on_closed(entry, &client);
            }
            Err(e) => {
                log::warn!("重新取 MCP 服务 {} 的工具清单失败：{e}", entry.id);
                let mut state = entry.state.lock();
                state.refreshing = false;
                // 清单是旧的，但连接还在；下一次到期再试
                state.listed_at = Some(Instant::now());
            }
        }
    }

    /// 取一条能用的连接，没有就现连。
    async fn ensure_client(self: &Arc<Self>, entry: &Arc<Entry>) -> Result<Arc<McpClient>, String> {
        if let Some(client) = self.live_client(entry) {
            return Ok(client);
        }
        self.start(entry).await;
        self.live_client(entry).ok_or_else(|| {
            let message = entry.state.lock().message.clone();
            ::djg_l10n::t!("无法连接到 MCP 服务「{name}」：{message}"; name: entry.server.lock().name, message: message)
        })
    }
}

// ---------------------------------------------------------------- 给会话的工具

impl Inner {
    fn project_of(&self, workspace: &std::path::Path) -> Option<String> {
        self.workbench.project_for(workspace).ok()
    }

    fn tools_for(self: &Arc<Self>, meta: &SessionMeta) -> Vec<Arc<dyn Tool>> {
        let config = self.config.get();
        if !config.mcp.enabled {
            // 关着也要对一次账：刚关掉的话，要把正在运行的服务停下来
            self.sync();
            return Vec::new();
        }
        self.sync();
        if meta.depth() > 0
            || meta.is_scheduled()
            || meta.read_only()
            || meta.permission_mode == djg_core::PermissionMode::Plan
            || meta.tool_mode != djg_core::ToolMode::Full
        {
            return Vec::new();
        }
        let mcp_version = self.version.load(Ordering::Relaxed);
        let config_rev = self.config.revision();
        let Some(project) = self.project_of(&meta.workspace) else { return Vec::new() };
        {
            let cache = self.tools_cache.lock();
            if let Some(hit) = cache.get(&meta.workspace)
                && hit.mcp_version == mcp_version
                && hit.config_rev == config_rev
                && hit.project == project
            {
                let tools = hit.tools.clone();
                let entries = hit.entries.clone();
                drop(cache);
                for entry in &entries {
                    self.maintain(entry);
                }
                return tools;
            }
        }
        let (raw_tools, used_entries) = self.collect_project_tools(&config.mcp, &project, true);
        if raw_tools.is_empty() {
            return Vec::new();
        }

        let should_defer = match config.mcp.defer_threshold {
            Some(0) => false,
            Some(limit) => raw_tools.len() > limit as usize,
            None => {
                raw_tools.len() > DEFAULT_DEFER_THRESHOLD as usize
                    || estimated_schema_bytes(&raw_tools) > DEFAULT_DEFER_SCHEMA_BYTES
            }
        };

        let mut tools: Vec<Arc<dyn Tool>> = if should_defer {
            // 固定两个代理工具且顺序稳定：底层 MCP 服务增减工具不会改变 tools_digest，保护前缀缓存。
            vec![
                Arc::new(McpCallTool { host: Arc::downgrade(self) }),
                Arc::new(McpToolSearchTool { host: Arc::downgrade(self) }),
            ]
        } else {
            raw_tools.into_iter().map(|t| t as Arc<dyn Tool>).collect()
        };
        tools.sort_by(|a, b| a.name().cmp(b.name()));
        let mut cache = self.tools_cache.lock();
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(
            meta.workspace.clone(),
            ToolsCacheEntry { mcp_version, config_rev, project, entries: used_entries, tools: tools.clone() },
        );
        tools
    }

    /// 获取某个会话在当前项目下实际可用的底层 MCP 工具清单（不受延迟折叠影响，供 `mcp_tool_search` 使用）。
    pub(super) fn raw_tools_for(self: &Arc<Self>, meta: &SessionMeta) -> Vec<Arc<McpTool>> {
        let config = self.config.get();
        if !config.mcp.enabled
            || meta.depth() > 0
            || meta.is_scheduled()
            || meta.read_only()
            || meta.permission_mode == djg_core::PermissionMode::Plan
            || meta.tool_mode != djg_core::ToolMode::Full
        {
            return Vec::new();
        }
        let Some(project) = self.project_of(&meta.workspace) else { return Vec::new() };
        self.collect_project_tools(&config.mcp, &project, false).0
    }

    /// 按完整别名查找缓存的 MCP 工具。
    pub(super) fn find_tool(&self, alias: &str) -> Option<Arc<McpTool>> {
        let server_id = alias.strip_prefix("mcp__")?.split_once("__")?.0;
        let entry = self.entries.lock().get(server_id).cloned()?;
        entry.state.lock().tools.iter().find(|tool| tool.alias == alias).cloned()
    }

    fn collect_project_tools(
        self: &Arc<Self>,
        settings: &McpSettings,
        project: &str,
        maintain: bool,
    ) -> (Vec<Arc<McpTool>>, Vec<Arc<Entry>>) {
        let candidates: Vec<(Arc<Entry>, McpServer)> = {
            let entries = self.entries.lock();
            settings
                .servers
                .iter()
                .filter(|server| runnable(server))
                .filter_map(|server| entries.get(&server.server_id).map(|entry| (entry.clone(), server.clone())))
                .collect()
        };
        if candidates.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let mut tools: Vec<Arc<McpTool>> = Vec::new();
        let mut used_entries = Vec::new();
        for (entry, server) in candidates {
            if !server.project_allowlist.contains(&project.to_string()) {
                continue;
            }
            if maintain {
                self.maintain(&entry);
            }
            used_entries.push(entry.clone());
            let state = entry.state.lock();
            // 断开的服务也列出它上一次的工具：调用时会自动重新连接，连不上再明确报错。
            // 比工具凭空消失好（模型在对话里用过的工具突然没了，提示词缓存也会跟着失效）
            if !matches!(state.status, State::Ready | State::Failed | State::Starting) {
                continue;
            }
            for tool in &state.tools {
                if server.rule_for(tool.tool_name()).is_some_and(|rule| rule.mode == RULE_DENY) {
                    continue;
                }
                tools.push(tool.clone());
            }
        }
        tools.sort_by(|a, b| a.alias.cmp(&b.alias));
        (tools, used_entries)
    }

    /// 有会话要用这个服务时顺手照看一下：断了的隔一阵再连，清单过期了重新取。都在后台做。
    fn maintain(self: &Arc<Self>, entry: &Arc<Entry>) {
        let mut state = entry.state.lock();
        let now = Instant::now();
        match state.status {
            State::Failed if state.retry_at.is_some_and(|at| now >= at) => {
                state.retry_at = None;
                drop(state);
                self.spawn_start(entry.clone());
            }
            State::Ready if !state.refreshing => {
                let modern = state.client.as_ref().is_some_and(|client| client.era() == Era::Modern);
                let ttl = state.ttl.or(modern.then_some(DEFAULT_TTL));
                let due = ttl.is_some_and(|ttl| state.listed_at.is_none_or(|at| now.duration_since(at) >= ttl));
                if due {
                    state.refreshing = true;
                    drop(state);
                    let inner = self.clone();
                    let entry = entry.clone();
                    self.rt.spawn(async move { inner.refresh(&entry).await });
                }
            }
            _ => {}
        }
    }

    /// 执行一次工具调用。走到这里权限已经通过，但还要把「现在是不是还允许」再核对一遍：审批可能等了很久。
    pub(super) async fn call(self: &Arc<Self>, tool: &McpTool, args: Value, cx: &ToolContext) -> ToolOutput {
        let name = &tool.server_name;
        let unavailable = || {
            ToolOutput::err(
                ::djg_l10n::t!("MCP 服务「{name}」现在不可用：它已被关闭，或者配置在你确认之后改过。"; name: name),
            )
        };
        let config = self.config.get();
        let Some(server) = config
            .mcp
            .server(&tool.server_id)
            .filter(|server| config.mcp.enabled && runnable(server) && server.fingerprint() == tool.identity)
        else {
            return unavailable();
        };
        if cx.depth > 0 || cx.unattended() {
            return ToolOutput::err(::djg_l10n::t!("定时任务和子任务不能使用 MCP 工具。"));
        }
        let allowed_here =
            self.project_of(&cx.workspace).is_some_and(|project| server.project_allowlist.contains(&project));
        if !allowed_here {
            return ToolOutput::err(::djg_l10n::t!("MCP 服务「{name}」没有对这个项目开放。"; name: name));
        }
        if server.rule_for(tool.tool_name()).is_some_and(|rule| rule.mode == RULE_DENY) {
            return ToolOutput::err(
                ::djg_l10n::t!("你禁止了 MCP 服务「{name}」的工具「{tool}」。"; name: name, tool: tool.tool_name()),
            );
        }
        let args = match arguments_object(args) {
            Ok(args) => args,
            Err(e) => return ToolOutput::err(e),
        };
        let Some(entry) = self.entries.lock().get(&tool.server_id).cloned() else { return unavailable() };

        // 调用次数：按根会话算，子任务和主任务共用
        let root = cx.session.meta().root_id();
        let client = match self.ensure_client(&entry).await {
            Ok(client) => client,
            Err(message) => return ToolOutput::err(message),
        };
        // 连接成功才计入次数：连不上的尝试不该耗掉预算
        {
            let mut budget = self.budget.lock();
            if budget.len() >= 1024 && !budget.contains_key(&(root.clone(), tool.server_id.clone())) {
                budget.clear();
            }
            let used = budget.entry((root, tool.server_id.clone())).or_insert(0);
            if *used >= server.call_budget {
                return ToolOutput::err(::djg_l10n::t!(
                    "这个会话里调用 MCP 服务「{name}」已经达到 {n} 次的上限，不再调用。"; name: name, n: server.call_budget
                ));
            }
            *used += 1;
        }

        // 工具还得是审批时看到的那个：服务重启、更新之后说明或参数可能变了
        let current = entry.state.lock().tools.iter().find(|candidate| candidate.alias == tool.alias).cloned();
        if current.is_none_or(|current| current.digest() != tool.digest()) {
            return ToolOutput::err(::djg_l10n::t!(
                "MCP 服务「{name}」的工具「{tool}」在你审批之后发生了变化（说明或参数不一样了），没有执行。请重新发起。";
                name: name, tool: tool.tool_name()
            ));
        }
        let timeout = Duration::from_secs(u64::from(server.timeout_secs));
        match client.call_tool(&tool.def, args, timeout, &cx.cancel).await {
            Ok(result) => render(result),
            Err(McpError::Cancelled) => ToolOutput::err(::djg_l10n::t!("已取消。")),
            Err(e) => {
                if matches!(e, McpError::Closed(_)) {
                    self.on_closed(&entry, &client);
                }
                ToolOutput::err(::djg_l10n::t!("MCP 服务「{name}」调用失败：{e}"; name: name, e: e))
            }
        }
    }
}

/// 估算一批 MCP 工具定义（名称 + 说明 + JSON Schema）序列化后的总字节数，用于判断是否触发延迟加载。
fn estimated_schema_bytes(tools: &[Arc<McpTool>]) -> usize {
    tools
        .iter()
        .map(|tool| {
            tool.alias.len()
                + tool.def.description.len()
                + serde_json::to_string(&tool.def.input_schema).map_or(0, |s| s.len())
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::mcp::tests::Rig;

    #[test]
    fn 重连的间隔越失败越长_有上限() {
        let secs = |failures| backoff(failures).as_secs();
        assert_eq!([secs(0), secs(1), secs(2), secs(3), secs(4), secs(5)], [15, 30, 60, 120, 240, 480]);
        assert_eq!([secs(6), secs(7), secs(1000)], [600, 600, 600], "never longer than ten minutes");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn 断开之后_没到时间不重连_到了时间有会话用到它就在后台重连() {
        let rig = Rig::new().await;
        rig.add("fake", "modern");
        rig.ready("fake").await;
        let cx = rig.context();
        let meta = cx.session.meta();
        let pid = rig.host.status("fake").pid.expect("running");

        // 程序自己退出了
        assert!(rig.tool(&cx, "mcp__fake__die").execute(json!({}), cx.clone()).await.is_error);
        assert_eq!(rig.host.status("fake").state, State::Failed);

        // 还没到时间：有会话来取工具也不会去连
        assert!(!rig.names(&meta).is_empty(), "the tools stay listed while it is down");
        tokio::time::sleep(Duration::from_millis(400)).await;
        let status = rig.host.status("fake");
        assert_eq!(status.state, State::Failed);
        assert_eq!(status.pid, None, "it waits out the backoff");

        // 到了时间：下一个会话来取工具时，在后台重新连上，不用等有人调用
        let entry = rig.host.inner.entries.lock().get("fake").cloned().expect("the entry is kept");
        entry.state.lock().retry_at = Some(Instant::now());
        rig.names(&meta);
        rig.ready("fake").await;
        assert_ne!(rig.host.status("fake").pid, Some(pid), "a new process");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn 超过延迟阈值后只暴露固定搜索与转发工具_且权限与执行全链路一致() {
        let rig = Rig::new().await;
        rig.add("fake", "modern");
        rig.ready("fake").await;
        let cx = rig.context();
        let meta = cx.session.meta();

        // 默认阈值（24）以内：直接暴露所有工具
        let direct_names = rig.names(&meta);
        assert!(direct_names.iter().any(|n| n == "mcp__fake__echo"));
        assert!(!direct_names.iter().any(|n| n == "mcp_tool_search"));

        // 调低延迟阈值到 1：自动折叠为固定两个代理工具，不再直出 mcp__*
        rig.config.update(|c| c.mcp.defer_threshold = Some(1)).unwrap();
        let visible: Vec<String> = rig.harness.visible_tools(&meta).into_iter().map(|t| t.name().to_string()).collect();
        assert!(!visible.iter().any(|n| n.starts_with("mcp__")), "raw mcp tools should be deferred: {visible:?}");
        assert!(visible.iter().any(|n| n == "mcp_tool_search"), "missing mcp_tool_search: {visible:?}");
        assert!(visible.iter().any(|n| n == "mcp_call"), "missing mcp_call: {visible:?}");

        // 通过 mcp_tool_search 搜出 echo 的 schema
        let search_tool = rig.tool(&cx, "mcp_tool_search");
        let search_out = search_tool.execute(json!({ "query": "echo" }), cx.clone()).await;
        assert!(!search_out.is_error, "search failed: {}", search_out.text);
        assert!(search_out.text.contains("mcp__fake__echo"), "{}", search_out.text);

        // 通过 mcp_call 转发调用，走完与直调相同的执行路径
        let call_tool = rig.tool(&cx, "mcp_call");
        let call_out = call_tool
            .execute(json!({ "tool": "mcp__fake__echo", "arguments": { "text": "hello deferred" } }), cx.clone())
            .await;
        assert!(!call_out.is_error, "mcp_call failed: {}", call_out.text);
        assert!(call_out.text.contains("hello deferred"), "{}", call_out.text);

        // 设 defer_threshold = Some(0) 强制关闭延迟模式
        rig.config.update(|c| c.mcp.defer_threshold = Some(0)).unwrap();
        assert!(rig.names(&meta).iter().any(|n| n == "mcp__fake__echo"));
    }
}
