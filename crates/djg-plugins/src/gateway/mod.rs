//! 本地模型 API 网关（参考 magpie `internal/gateway` 与 `internal/access`）。
//!
//! 将本软件已配置的所有服务商、多 API Key 账号池、路由组、隐私脱敏与账本预算
//! 以标准 OpenAI Chat、OpenAI Responses、Anthropic Messages、Google Gemini 及 Ollama 协议
//! 暴露给本机或局域网内的其他软件；支持主端口共享、按协议独立端口并行启动与热切换，
//! 以及持久化脱敏审计日志、定时清理与永久数值统计压缩。

pub mod audit;
pub mod auth;
pub mod passthrough;
pub mod protocol;
pub mod resolve;
pub mod server;
pub mod settings;
pub mod translate;

pub use audit::{
    GatewayAuditEvent, GatewayAuditEventKind, GatewayAuditStorageStats, GatewayAuditStore, GatewayMaintenanceReport,
    GatewayRollupStore, GatewayUsageBucket, GatewayUsageDay, GatewayUsageGroup, GatewayUsageQuery, GatewayUsageSummary,
    GatewayUsageTotals, apply_usage_to_event, sanitize_audit_text,
};
pub use auth::{
    AuthError, CallerAuth, create_key, create_key_with_expiry, delete_key, is_loopback_host, is_loopback_origin,
    model_allowed, set_key_enabled,
};
pub use protocol::WireProtocol;
pub use protocol::catalog::{CatalogModel, build_catalog};
pub use settings::{
    DEFAULT_GATEWAY_BIND, DEFAULT_GATEWAY_PORT, GATEWAY_CRED_PREFIX, GATEWAY_KEY_PREFIX, GatewayAuditSettings,
    GatewayKeyEntry, GatewayProtocol, GatewaySettings, PlannedListener, ProtocolEndpointSettings,
    ProtocolEndpointsSettings, gateway_credential_key,
};

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use djg_core::billing::{RequestReceipt, RequestTiming};
use djg_core::harness::RequestPermit;
use djg_core::{Harness, Usage};
use parking_lot::{Mutex, RwLock};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::billing::BillingLedger;
use crate::config::ConfigStore;
use crate::llm_http::Http;
use crate::netlog::PendingRequest;
use crate::paths::AppPaths;

/// 后台定期检查审计清理与压缩的轮询间隔。
const MAINTENANCE_POLL_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// 单个监听器的运行状态。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GatewayRunState {
    #[default]
    Stopped,
    Starting,
    Running {
        addr: SocketAddr,
    },
    Failed(String),
}

/// 单个监听器的状态摘要（对外展示与查询用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerStatus {
    pub bind_spec: String,
    pub protocols: Vec<GatewayProtocol>,
    pub state: GatewayRunState,
}

/// 网关实时状态快照（含全部并行监听器、累计数值统计、存储占用与最近脱敏事件）。
#[derive(Clone, Debug)]
pub struct GatewaySnapshot {
    pub state: GatewayRunState,
    pub listeners: Vec<ListenerStatus>,
    pub active_requests: u64,
    pub total_requests: u64,
    pub failed_requests: u64,
    pub lifetime_usage: GatewayUsageTotals,
    pub audit_stats: GatewayAuditStorageStats,
    pub recent: Vec<GatewayAuditEvent>,
}

impl GatewaySnapshot {
    /// 查询某个协议当前所在的监听器状态。
    pub fn status_for(&self, proto: GatewayProtocol) -> Option<&ListenerStatus> {
        self.listeners.iter().find(|l| l.protocols.contains(&proto))
    }
}

/// 活跃请求计数守卫（随流结束或客户端断开时自动归还）。
pub(crate) struct ActiveRequestGuard {
    counter: Arc<AtomicU64>,
    tx: watch::Sender<u64>,
}

impl ActiveRequestGuard {
    pub(crate) fn acquire(counter: Arc<AtomicU64>, tx: watch::Sender<u64>) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        tx.send_modify(|v| *v = v.wrapping_add(1));
        Self { counter, tx }
    }
}

impl Drop for ActiveRequestGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::Relaxed);
        self.tx.send_modify(|v| *v = v.wrapping_add(1));
    }
}

/// 流式响应收尾守卫：确保并发许可、账本回执、透明监控与审计记录在流正常结束、异常终止
/// 或客户端中途断开（`Drop`）时都能完整结算，绝不泄漏。
pub(crate) struct StreamFinalizeGuard {
    pub(crate) _permit: Option<RequestPermit>,
    pub(crate) _active: Option<ActiveRequestGuard>,
    pub(crate) receipt: Option<Box<dyn RequestReceipt>>,
    pub(crate) pending: Option<PendingRequest>,
    pub(crate) audit: Arc<GatewayAuditStore>,
    pub(crate) event: GatewayAuditEvent,
    pub(crate) usage: Usage,
    pub(crate) ttft_ms: Option<u64>,
    pub(crate) started: Instant,
    pub(crate) netlog_buf: Vec<u8>,
    pub(crate) finalized: bool,
}

impl StreamFinalizeGuard {
    pub(crate) fn finish(mut self, status: u16, error_code: Option<&str>, error: Option<String>, complete: bool) {
        self.finalized = true;
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let gen_ms = self.ttft_ms.map(|t| elapsed_ms.saturating_sub(t));
        if let Some(p) = self.pending.take() {
            if let Some(err) = &error {
                p.finish_error_with_body(err.clone(), &self.netlog_buf);
            } else {
                p.finish_with_body(&self.netlog_buf);
            }
        }
        if let Some(r) = self.receipt.take() {
            if !complete {
                r.record_failure();
            }
            r.record_timing(RequestTiming { ttft_ms: self.ttft_ms, gen_ms, duration_ms: elapsed_ms });
            r.finish(if self.usage.is_empty() { None } else { Some(self.usage) }, complete);
        }
        let mut ev = std::mem::take(&mut self.event);
        ev.status = status;
        ev.error_code = error_code.map(str::to_string);
        ev.error = error;
        ev.ttft_ms = self.ttft_ms;
        ev.latency_ms = elapsed_ms;
        apply_usage_to_event(&mut ev, &self.usage);
        self.audit.record(ev);
    }
}

impl Drop for StreamFinalizeGuard {
    fn drop(&mut self) {
        if self.finalized {
            return;
        }
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        let gen_ms = self.ttft_ms.map(|t| elapsed_ms.saturating_sub(t));
        if let Some(p) = self.pending.take() {
            p.finish_error_with_body("client_disconnected".to_string(), &self.netlog_buf);
        }
        if let Some(r) = self.receipt.take() {
            r.record_failure();
            r.record_timing(RequestTiming { ttft_ms: self.ttft_ms, gen_ms, duration_ms: elapsed_ms });
            r.finish(if self.usage.is_empty() { None } else { Some(self.usage) }, false);
        }
        let mut ev = std::mem::take(&mut self.event);
        ev.status = 499;
        ev.cancelled = true;
        ev.error_code = Some("client_disconnected".to_string());
        ev.error = Some("client disconnected before stream completed".to_string());
        ev.ttft_ms = self.ttft_ms;
        ev.latency_ms = elapsed_ms;
        apply_usage_to_event(&mut ev, &self.usage);
        self.audit.record(ev);
    }
}

struct ManagedListener {
    id: u64,
    bind_spec: String,
    enabled_protocols: Arc<RwLock<Vec<GatewayProtocol>>>,
    state: GatewayRunState,
    cancel: Option<CancellationToken>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

struct RuntimeState {
    next_id: u64,
    listeners: Vec<ManagedListener>,
}

type PendingSpawn =
    (u64, PlannedListener, Arc<RwLock<Vec<GatewayProtocol>>>, CancellationToken, Option<tokio::task::JoinHandle<()>>);

fn summarize_state(listeners: &[ManagedListener]) -> GatewayRunState {
    if let Some(running) = listeners.iter().find(|l| matches!(l.state, GatewayRunState::Running { .. })) {
        return running.state.clone();
    }
    if let Some(starting) = listeners.iter().find(|l| matches!(l.state, GatewayRunState::Starting)) {
        return starting.state.clone();
    }
    if let Some(failed) = listeners.iter().find(|l| matches!(l.state, GatewayRunState::Failed(_))) {
        return failed.state.clone();
    }
    GatewayRunState::Stopped
}

/// 进程级网关宿主（挂载在 `djg_plugins::App` 上，生命周期与桌面应用同步，支持多端口并行监听与热切换）。
pub struct GatewayHost {
    harness: Harness,
    config: Arc<ConfigStore>,
    billing: Arc<BillingLedger>,
    rt: tokio::runtime::Handle,
    http: Arc<Http>,
    audit: Arc<GatewayAuditStore>,
    active_requests: Arc<AtomicU64>,
    runtime: Arc<Mutex<RuntimeState>>,
    tx: watch::Sender<u64>,
    maintenance_started: AtomicBool,
    maintenance_cancel: CancellationToken,
}

impl GatewayHost {
    pub fn new(
        harness: Harness,
        config: Arc<ConfigStore>,
        billing: Arc<BillingLedger>,
        paths: &AppPaths,
        rt: tokio::runtime::Handle,
    ) -> Arc<Self> {
        let (tx, _) = watch::channel(0u64);
        let http = Arc::new(Http::new(config.clone()));
        let audit = GatewayAuditStore::new(config.clone(), paths, tx.clone());
        let maintenance_cancel = CancellationToken::new();

        Arc::new(Self {
            harness,
            config,
            billing,
            rt,
            http,
            audit,
            active_requests: Arc::new(AtomicU64::new(0)),
            runtime: Arc::new(Mutex::new(RuntimeState { next_id: 1, listeners: Vec::new() })),
            tx,
            maintenance_started: AtomicBool::new(false),
            maintenance_cancel,
        })
    }

    /// 懒启动后台定时清理与压缩任务（仅在网关实际启用时启动，避免默认关闭时产生后台唤醒）。
    fn ensure_maintenance_loop(&self) {
        if self.maintenance_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let audit_bg = self.audit.clone();
        let maint_cancel = self.maintenance_cancel.clone();
        self.rt.spawn(async move {
            let startup_audit = audit_bg.clone();
            let _ = tokio::task::spawn_blocking(move || startup_audit.maybe_run_scheduled_maintenance()).await;
            let mut ticker = tokio::time::interval(MAINTENANCE_POLL_INTERVAL);
            ticker.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = maint_cancel.cancelled() => break,
                    _ = ticker.tick() => {
                        let a = audit_bg.clone();
                        let _ = tokio::task::spawn_blocking(move || a.maybe_run_scheduled_maintenance()).await;
                    }
                }
            }
        });
    }

    /// 获取网关审计与永久数值统计存储。
    pub fn audit(&self) -> &Arc<GatewayAuditStore> {
        &self.audit
    }

    /// 订阅状态或请求日志变更，供界面实时刷新。
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    /// 当前是否有任意监听器处于运行中。
    pub fn is_running(&self) -> bool {
        self.runtime.lock().listeners.iter().any(|l| matches!(l.state, GatewayRunState::Running { .. }))
    }

    /// 获取当前快照（总体状态、全部监听器状态、累计数值统计、磁盘占用与最近脱敏事件）。
    pub fn snapshot(&self) -> GatewaySnapshot {
        let (state, listeners) = {
            let guard = self.runtime.lock();
            let state = summarize_state(&guard.listeners);
            let listeners = guard
                .listeners
                .iter()
                .map(|l| ListenerStatus {
                    bind_spec: l.bind_spec.clone(),
                    protocols: l.enabled_protocols.read().clone(),
                    state: l.state.clone(),
                })
                .collect();
            (state, listeners)
        };
        let lifetime_usage = self.audit.lifetime_totals();
        let audit_stats = self.audit.storage_stats();
        let recent = self.audit.recent(50, None);
        GatewaySnapshot {
            state,
            listeners,
            active_requests: self.active_requests.load(Ordering::Relaxed),
            total_requests: lifetime_usage.requests,
            failed_requests: lifetime_usage.failed_requests.saturating_add(lifetime_usage.cancelled_requests),
            lifetime_usage,
            audit_stats,
            recent,
        }
    }

    /// 根据当前配置增量协调全部监听器：
    /// - 同 `bind_spec` 的监听器**原地热更新**协议集合（零中断、无端口重绑竞态）；
    /// - 新增监听器并行启动；
    /// - 移除的监听器优雅停止。
    pub fn reconcile(&self) {
        let gw = self.config.get().gateway.clone();
        if !gw.enabled {
            self.stop();
            return;
        }
        self.ensure_maintenance_loop();
        let planned = gw.planned_listeners();
        let mut to_cancel: Vec<(String, CancellationToken, Option<tokio::task::JoinHandle<()>>)> = Vec::new();
        let mut to_spawn: Vec<PendingSpawn> = Vec::new();
        let mut hot_swapped: Vec<(String, Vec<GatewayProtocol>)> = Vec::new();

        {
            let mut guard = self.runtime.lock();
            let mut kept: Vec<ManagedListener> = Vec::new();
            let mut matched = vec![false; planned.len()];

            for listener in guard.listeners.drain(..) {
                let keep_idx = planned.iter().enumerate().position(|(i, p)| {
                    !matched[i]
                        && p.bind_spec == listener.bind_spec
                        && matches!(listener.state, GatewayRunState::Running { .. } | GatewayRunState::Starting)
                });
                if let Some(i) = keep_idx {
                    matched[i] = true;
                    let changed = {
                        let mut cur = listener.enabled_protocols.write();
                        if *cur != planned[i].protocols {
                            *cur = planned[i].protocols.clone();
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        hot_swapped.push((listener.bind_spec.clone(), planned[i].protocols.clone()));
                    }
                    kept.push(listener);
                } else {
                    if let Some(c) = listener.cancel {
                        to_cancel.push((listener.bind_spec, c, listener.handle));
                    }
                }
            }

            for (i, plan) in planned.into_iter().enumerate() {
                if matched[i] {
                    continue;
                }
                let id = guard.next_id;
                guard.next_id = guard.next_id.wrapping_add(1).max(1);
                let cancel = CancellationToken::new();
                let enabled_protocols = Arc::new(RwLock::new(plan.protocols.clone()));
                // 若有刚被取消的同地址监听器，等待其退出释放端口后再重新绑定
                let wait_prev = to_cancel.iter().position(|(spec, _, _)| spec == &plan.bind_spec).and_then(|pos| {
                    let (_, tok, h) = to_cancel.remove(pos);
                    tok.cancel();
                    h
                });
                kept.push(ManagedListener {
                    id,
                    bind_spec: plan.bind_spec.clone(),
                    enabled_protocols: enabled_protocols.clone(),
                    state: GatewayRunState::Starting,
                    cancel: Some(cancel.clone()),
                    handle: None,
                });
                to_spawn.push((id, plan, enabled_protocols, cancel, wait_prev));
            }
            guard.listeners = kept;
        }

        for (spec, c, _) in to_cancel {
            c.cancel();
            self.audit.record(GatewayAuditEvent {
                kind: GatewayAuditEventKind::Listener,
                status: 200,
                error: Some(format!("stopped listener {spec}")),
                ..Default::default()
            });
        }
        for (spec, protos) in hot_swapped {
            let names = protos.iter().map(|p| p.as_str()).collect::<Vec<_>>().join(",");
            self.audit.record(GatewayAuditEvent {
                kind: GatewayAuditEventKind::Listener,
                status: 200,
                error: Some(format!("hot-swapped protocols on {spec}: [{names}]")),
                ..Default::default()
            });
        }
        for (id, plan, enabled_protocols, cancel, wait_prev) in to_spawn {
            self.spawn_listener(id, plan, enabled_protocols, None, cancel, wait_prev);
        }
        self.notify();
    }

    /// 强制按当前配置重启全部监听器。
    pub fn restart(&self) {
        let prev: Vec<(String, CancellationToken, Option<tokio::task::JoinHandle<()>>)> = {
            let mut guard = self.runtime.lock();
            guard.listeners.drain(..).filter_map(|l| l.cancel.map(|c| (l.bind_spec, c, l.handle))).collect()
        };
        for (_, c, _) in &prev {
            c.cancel();
        }
        let gw = self.config.get().gateway.clone();
        if !gw.enabled {
            self.notify();
            return;
        }
        let planned = gw.planned_listeners();
        let mut to_spawn = Vec::new();
        {
            let mut guard = self.runtime.lock();
            let mut prev_pool = prev;
            for plan in planned {
                let id = guard.next_id;
                guard.next_id = guard.next_id.wrapping_add(1).max(1);
                let cancel = CancellationToken::new();
                let enabled_protocols = Arc::new(RwLock::new(plan.protocols.clone()));
                let wait_prev = prev_pool
                    .iter()
                    .position(|(spec, _, _)| spec == &plan.bind_spec)
                    .and_then(|pos| prev_pool.remove(pos).2);
                guard.listeners.push(ManagedListener {
                    id,
                    bind_spec: plan.bind_spec.clone(),
                    enabled_protocols: enabled_protocols.clone(),
                    state: GatewayRunState::Starting,
                    cancel: Some(cancel.clone()),
                    handle: None,
                });
                to_spawn.push((id, plan, enabled_protocols, cancel, wait_prev));
            }
        }
        for (id, plan, enabled_protocols, cancel, wait_prev) in to_spawn {
            self.spawn_listener(id, plan, enabled_protocols, None, cancel, wait_prev);
        }
        self.notify();
    }

    fn spawn_listener(
        &self,
        id: u64,
        plan: PlannedListener,
        enabled_protocols: Arc<RwLock<Vec<GatewayProtocol>>>,
        require_auth_override: Option<bool>,
        cancel: CancellationToken,
        wait_prev: Option<tokio::task::JoinHandle<()>>,
    ) {
        let bind_addr = plan.bind_spec.clone();
        let state = self.router_state(enabled_protocols, require_auth_override);
        let rt_ref = self.runtime.clone();
        let tx = self.tx.clone();
        let audit = self.audit.clone();
        let task_cancel = cancel.clone();

        let handle = self.rt.spawn(async move {
            if let Some(prev) = wait_prev {
                let _ = prev.await;
            }
            if task_cancel.is_cancelled() {
                let mut guard = rt_ref.lock();
                if let Some(pos) = guard.listeners.iter().position(|l| l.id == id) {
                    guard.listeners.remove(pos);
                }
                drop(guard);
                tx.send_modify(|v| *v = v.wrapping_add(1));
                return;
            }
            match TcpListener::bind(&bind_addr).await {
                Ok(listener) => match listener.local_addr() {
                    Ok(addr) => {
                        log::info!("模型 API 网关监听器已启动：http://{addr}");
                        audit.record(GatewayAuditEvent {
                            kind: GatewayAuditEventKind::Listener,
                            status: 200,
                            error: Some(format!("started listener http://{addr}")),
                            ..Default::default()
                        });
                        {
                            let mut guard = rt_ref.lock();
                            let Some(slot) = guard.listeners.iter_mut().find(|l| l.id == id) else {
                                return;
                            };
                            slot.state = GatewayRunState::Running { addr };
                        }
                        tx.send_modify(|v| *v = v.wrapping_add(1));
                        server::serve_with_listener(listener, state, task_cancel).await;
                        let mut guard = rt_ref.lock();
                        if let Some(pos) = guard.listeners.iter().position(|l| l.id == id) {
                            guard.listeners.remove(pos);
                        }
                        drop(guard);
                        tx.send_modify(|v| *v = v.wrapping_add(1));
                    }
                    Err(e) => {
                        log::warn!("获取模型 API 网关监听地址失败：{e}");
                        audit.record(GatewayAuditEvent {
                            kind: GatewayAuditEventKind::Listener,
                            status: 500,
                            error: Some(format!("local_addr failed for {bind_addr}: {e}")),
                            ..Default::default()
                        });
                        let mut guard = rt_ref.lock();
                        if let Some(slot) = guard.listeners.iter_mut().find(|l| l.id == id) {
                            slot.state = GatewayRunState::Failed(e.to_string());
                            slot.cancel = None;
                            slot.handle = None;
                        }
                        drop(guard);
                        tx.send_modify(|v| *v = v.wrapping_add(1));
                    }
                },
                Err(e) => {
                    let msg = ::djg_l10n::t!("无法绑定 {addr}：{e}"; addr: bind_addr, e: e);
                    log::warn!("{msg}");
                    audit.record(GatewayAuditEvent {
                        kind: GatewayAuditEventKind::Listener,
                        status: 500,
                        error: Some(msg.clone()),
                        ..Default::default()
                    });
                    let mut guard = rt_ref.lock();
                    if let Some(slot) = guard.listeners.iter_mut().find(|l| l.id == id) {
                        slot.state = GatewayRunState::Failed(msg);
                        slot.cancel = None;
                        slot.handle = None;
                    }
                    drop(guard);
                    tx.send_modify(|v| *v = v.wrapping_add(1));
                }
            }
        });

        let mut guard = self.runtime.lock();
        if let Some(slot) = guard.listeners.iter_mut().find(|l| l.id == id) {
            slot.handle = Some(handle);
        }
    }

    fn router_state(
        &self,
        enabled_protocols: Arc<RwLock<Vec<GatewayProtocol>>>,
        require_auth_override: Option<bool>,
    ) -> server::RouterState {
        server::RouterState {
            harness: self.harness.clone(),
            config: self.config.clone(),
            billing: self.billing.clone(),
            http: self.http.clone(),
            audit: self.audit.clone(),
            active_requests: self.active_requests.clone(),
            tx: self.tx.clone(),
            require_auth_override,
            enabled_protocols,
        }
    }

    /// 停止全部后台监听器。
    pub fn stop(&self) {
        let cancels: Vec<CancellationToken> = {
            let mut guard = self.runtime.lock();
            guard.listeners.drain(..).filter_map(|l| l.cancel).collect()
        };
        for c in cancels {
            c.cancel();
        }
        self.notify();
    }

    /// 退出前同步停止网关及后台定时清理任务。
    pub fn shutdown_blocking(&self) {
        self.maintenance_cancel.cancel();
        self.stop();
    }

    /// 单端口前台启动（将全部已启用协议绑定到指定 `bind_addr`，供集成测试或单端口调用）。
    pub async fn bind_and_serve(
        &self,
        bind_addr: &str,
        require_auth_override: Option<bool>,
        cancel: CancellationToken,
    ) -> Result<(SocketAddr, tokio::task::JoinHandle<()>), String> {
        let gw = self.config.get().gateway.clone();
        let protocols: Vec<GatewayProtocol> =
            GatewayProtocol::ALL.into_iter().filter(|p| gw.protocols.is_enabled(*p)).collect();
        let protocols = if protocols.is_empty() { GatewayProtocol::ALL.to_vec() } else { protocols };
        let plan = PlannedListener { bind_spec: bind_addr.to_string(), port: 0, is_main: true, protocols };
        let mut started = self.bind_and_serve_planned(&[plan], require_auth_override, cancel).await?;
        let (status, handle) = started.pop().ok_or_else(|| ::djg_l10n::t!("至少需要启用一个协议接口。").to_string())?;
        let addr = match status.state {
            GatewayRunState::Running { addr } => addr,
            _ => unreachable!("bind_and_serve_planned returns Running statuses"),
        };
        Ok((addr, handle))
    }

    /// 按规划并行绑定并启动全部监听器：任一端口绑定失败时直接返回错误且不残留已绑定端口。
    pub async fn bind_and_serve_planned(
        &self,
        planned: &[PlannedListener],
        require_auth_override: Option<bool>,
        cancel: CancellationToken,
    ) -> Result<Vec<(ListenerStatus, tokio::task::JoinHandle<()>)>, String> {
        if planned.is_empty() {
            return Err(::djg_l10n::t!("至少需要启用一个协议接口。").to_string());
        }
        let mut bound = Vec::with_capacity(planned.len());
        for plan in planned {
            let listener = TcpListener::bind(&plan.bind_spec)
                .await
                .map_err(|e| ::djg_l10n::t!("无法绑定 {addr}：{e}"; addr: plan.bind_spec, e: e))?;
            let addr = listener.local_addr().map_err(|e| ::djg_l10n::t!("获取网关监听地址失败：{e}"; e: e))?;
            bound.push((plan.clone(), listener, addr));
        }

        let mut results = Vec::with_capacity(bound.len());
        let mut guard = self.runtime.lock();
        guard.listeners.clear();
        for (plan, listener, addr) in bound {
            let id = guard.next_id;
            guard.next_id = guard.next_id.wrapping_add(1).max(1);
            let enabled_protocols = Arc::new(RwLock::new(plan.protocols.clone()));
            let status = ListenerStatus {
                bind_spec: plan.bind_spec.clone(),
                protocols: plan.protocols.clone(),
                state: GatewayRunState::Running { addr },
            };
            guard.listeners.push(ManagedListener {
                id,
                bind_spec: plan.bind_spec,
                enabled_protocols: enabled_protocols.clone(),
                state: GatewayRunState::Running { addr },
                cancel: Some(cancel.clone()),
                handle: None,
            });
            let state = self.router_state(enabled_protocols, require_auth_override);
            let task_cancel = cancel.clone();
            let rt_ref = self.runtime.clone();
            let tx = self.tx.clone();
            let handle = self.rt.spawn(async move {
                server::serve_with_listener(listener, state, task_cancel).await;
                let mut guard = rt_ref.lock();
                if let Some(pos) = guard.listeners.iter().position(|l| l.id == id) {
                    guard.listeners.remove(pos);
                }
                drop(guard);
                tx.send_modify(|v| *v = v.wrapping_add(1));
            });
            results.push((status, handle));
        }
        drop(guard);
        self.notify();
        Ok(results)
    }

    fn notify(&self) {
        self.tx.send_modify(|v| *v = v.wrapping_add(1));
    }
}
