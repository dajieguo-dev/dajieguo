//! Q04 长时间运行稳定性：同一会话连续多轮离线运行，核对订阅数、文件句柄、RSS 与子进程释放。
//!
//! `djg-sdk` 当前没有 `unattended` 等门控 feature（默认 `default = []`，`shipping` 与 `minimal_builder`
//! 无条件公开），因此本测试在默认特性与 `--no-default-features` 下都直接编译运行。
//! 普通测试默认跑 100 轮；`#[ignore]` 完整测试默认跑 1000 轮；两者都可用 `DJG_STABILITY_RUNS` 覆盖轮数。

#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use djg_sdk::shipping::{MODEL_ID, PROTOCOL, PROVIDER_ID, ScriptedModel};
use djg_sdk::{
    ChunkStream, Client, FinishReason, LlmAdapter, LlmError, LlmRequest, MemoryStore, ModelRef, ProviderConfig,
    ProviderDirectory, RunStatus, RuntimeSettings, SessionPatch, StreamChunk, minimal_builder,
};

// 实测校准后的 RSS 上限：本机 1000 轮纯文本运行实测总增量约 7.7~7.9 MiB（约 31 MB - 23 MB），
// 96 MiB 既能拦住真实句柄/缓存/事件堆积泄漏，又不受分配器高水位波动误报影响。
const RSS_GROWTH_LIMIT_BYTES: u64 = 96 * 1024 * 1024;
const RSS_WINDOW_TOLERANCE_BYTES: u64 = 64 * 1024 * 1024;

struct OfflineTextModel;

#[async_trait::async_trait]
impl LlmAdapter for OfflineTextModel {
    fn protocol(&self) -> &str {
        PROTOCOL
    }

    async fn list_models(&self, _: &ProviderConfig) -> Result<Vec<djg_sdk::ModelInfo>, LlmError> {
        Ok(ScriptedModel::provider_config().models)
    }

    async fn stream(&self, _: &ProviderConfig, _: LlmRequest) -> Result<ChunkStream, LlmError> {
        Ok(Box::pin(futures::stream::iter([
            Ok(StreamChunk::Text("offline reply".to_owned())),
            Ok(StreamChunk::Finish(FinishReason::Stop)),
        ])))
    }
}

impl ProviderDirectory for OfflineTextModel {
    fn providers(&self) -> Vec<ProviderConfig> {
        vec![ScriptedModel::provider_config()]
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "djg-stability-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct MetricsPoint {
    completed_runs: usize,
    subscribers: usize,
    open_fds: usize,
    rss_bytes: u64,
    child_processes: usize,
}

fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn stability_scaled_default_runs() {
    let runs = env_runs(100);
    run_stability_case(runs);
}

#[test]
#[ignore = "full 1000-run long stability test"]
fn stability_full_1000_runs() {
    let runs = env_runs(1000);
    run_stability_case(runs);
}

fn env_runs(default: usize) -> usize {
    std::env::var("DJG_STABILITY_RUNS").ok().and_then(|v| v.parse::<usize>().ok()).filter(|n| *n > 0).unwrap_or(default)
}

fn run_stability_case(runs: usize) {
    let _serial = env_lock();
    let home = TempDir::new("home");
    let workspace = TempDir::new("ws");
    // SAFETY: 测试二进制内由 `_serial` 全局互斥锁串行执行，且在创建 tokio 运行时与 Harness 之前设置。
    unsafe { std::env::set_var("DAJIEGUO_HOME", &home.0) };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("build tokio runtime");
    rt.block_on(run_cycles(runs, workspace.0.clone()));
    rt.shutdown_timeout(Duration::from_millis(500));
}

async fn run_cycles(runs: usize, workspace: PathBuf) {
    let model = Arc::new(OfflineTextModel);
    let mut builder = minimal_builder(tokio::runtime::Handle::current())
        .store(Arc::new(MemoryStore::default()))
        .providers(model.clone())
        .settings(|| RuntimeSettings {
            default_model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
            auto_title: false,
            max_retries: 0,
            ..Default::default()
        });
    builder.adapter(model);
    let client = Client::from_harness(builder.build());
    let session = client.new_session(workspace).expect("create offline session");
    client
        .harness()
        .update_session(
            &session.id,
            SessionPatch { model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)), ..Default::default() },
        )
        .expect("bind offline model to session");

    let warmup = runs.min(50);
    for i in 0..warmup {
        run_once(&client, &session.id, i).await;
    }
    client.harness().agent(&session).wait_idle().await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let bus = client.harness().bus();
    let baseline_subscribers = bus.subscriber_count();
    let baseline_fds = open_fd_count();
    let baseline_rss = current_rss_bytes();
    let baseline_children = child_process_count();
    println!(
        "baseline after {warmup} warmup runs: subscribers={baseline_subscribers} fds={baseline_fds} rss_bytes={baseline_rss} children={baseline_children}"
    );

    if cfg!(unix) {
        assert!(baseline_rss > 0, "RSS reading must work on Unix");
    }

    let mut samples = Vec::new();
    let mut rss_trace = vec![(0usize, baseline_rss)];
    for i in 1..=runs {
        run_once(&client, &session.id, warmup + i).await;
        if i % 20 == 0 || i == runs {
            rss_trace.push((i, current_rss_bytes()));
        }
        if i % 100 == 0 || i == runs {
            client.harness().agent(&session).wait_idle().await;
            tokio::task::yield_now().await;
            let point = MetricsPoint {
                completed_runs: i,
                subscribers: bus.subscriber_count(),
                open_fds: open_fd_count(),
                rss_bytes: current_rss_bytes(),
                child_processes: child_process_count(),
            };
            assert_eq!(
                point.subscribers, baseline_subscribers,
                "subscriber count diverged from baseline at run {i}: {point:?}"
            );
            assert!(
                point.open_fds <= baseline_fds + 4,
                "open FD count grew during run {}: {point:?}",
                point.completed_runs
            );
            assert_eq!(
                point.child_processes, baseline_children,
                "unexpected child processes at run {}: {point:?}",
                point.completed_runs
            );
            println!("checkpoint {point:?}");
            samples.push(point);
        }
    }

    client.harness().agent(&session).wait_idle().await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let final_subscribers = bus.subscriber_count();
    let final_fds = open_fd_count();
    let final_rss = current_rss_bytes();
    let final_children = child_process_count();
    let rss_growth = final_rss.saturating_sub(baseline_rss);

    let max_sample_rss = samples.iter().map(|s| s.rss_bytes).max().unwrap_or(baseline_rss);
    println!(
        "final: runs={runs} subscribers={final_subscribers} (baseline {baseline_subscribers}) fds={final_fds} (baseline {baseline_fds}) rss_bytes={final_rss} max_sample_rss={max_sample_rss} growth_bytes={rss_growth} children={final_children} (baseline {baseline_children})"
    );

    assert_eq!(final_subscribers, baseline_subscribers, "subscriptions must return to exact baseline after runs");

    let window = if runs >= 400 { 200 } else { (runs / 3).max(1) };
    let mid_center = runs / 2;
    let mid_mean = mean_rss_in_range(&rss_trace, mid_center.saturating_sub(window / 2), mid_center + window / 2);
    let last_mean = mean_rss_in_range(&rss_trace, runs.saturating_sub(window), runs);

    if cfg!(unix) {
        assert!(
            final_fds <= baseline_fds + 4,
            "open FD count grew too much: baseline {baseline_fds}, final {final_fds}"
        );
        assert!(
            rss_growth < RSS_GROWTH_LIMIT_BYTES,
            "RSS grew by {rss_growth} bytes, limit {RSS_GROWTH_LIMIT_BYTES} bytes"
        );
        assert!(
            last_mean <= mid_mean + RSS_WINDOW_TOLERANCE_BYTES as f64,
            "RSS shows upward trend: middle window mean {mid_mean:.0} vs last window mean {last_mean:.0}"
        );
        assert_eq!(
            final_children, baseline_children,
            "child processes must return to baseline (baseline {baseline_children}, final {final_children})"
        );
    }

    client.harness().shutdown();
}

async fn run_once(client: &Client, session_id: &str, index: usize) {
    let rx = client.subscribe();
    let outcome = client
        .run_text(session_id, format!("offline stability message {index}"))
        .await
        .expect("offline scripted run succeeds");
    assert_eq!(outcome.status, RunStatus::Done, "run must finish Done: {outcome:?}");
    while rx.try_recv().is_ok() {}
    drop(rx);
}

fn mean_rss_in_range(trace: &[(usize, u64)], from_exclusive: usize, to_inclusive: usize) -> f64 {
    let values: Vec<u64> =
        trace.iter().filter(|(run, _)| *run > from_exclusive && *run <= to_inclusive).map(|(_, rss)| *rss).collect();
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<u64>() as f64 / values.len() as f64
}

#[cfg(unix)]
fn open_fd_count() -> usize {
    let dir = if cfg!(target_os = "linux") { "/proc/self/fd" } else { "/dev/fd" };
    std::fs::read_dir(Path::new(dir)).map(|entries| entries.count()).unwrap_or(0)
}

#[cfg(not(unix))]
fn open_fd_count() -> usize {
    0
}

#[cfg(unix)]
fn current_rss_bytes() -> u64 {
    let pid = std::process::id().to_string();
    let Ok(out) = std::process::Command::new("ps").args(["-o", "rss=", "-p", &pid]).output() else { return 0 };
    if !out.status.success() {
        return 0;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse::<u64>().unwrap_or(0).saturating_mul(1024)
}

#[cfg(not(unix))]
fn current_rss_bytes() -> u64 {
    0
}

#[cfg(unix)]
fn child_process_count() -> usize {
    let pid = std::process::id().to_string();
    match std::process::Command::new("pgrep").args(["-P", &pid]).output() {
        Ok(out) if out.status.success() => {
            String::from_utf8_lossy(&out.stdout).lines().filter(|l| !l.trim().is_empty()).count()
        }
        Ok(out) if out.status.code() == Some(1) => 0,
        _ => 0,
    }
}

#[cfg(not(unix))]
fn child_process_count() -> usize {
    0
}
