//! Q03 大规模存储扫描与列表数据处理基准。
//!
//! 生成逼真的会话元数据、JSONL 事件和多样化附件文件，测量 S07 缓存冷/热扫描耗时、
//! 进程峰值 RSS，以及典型列表操作（名称过滤并排序取前 100、按编号查找）的延迟。
//! 列表操作衡量的是内存中列表模型的数据处理耗时，不包含 GPUI 渲染或屏幕绘制耗时。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::{scan, scan_with_stats};
use crate::paths::AppPaths;

/// 基准运行参数。默认 1 万会话、10 万附件、每项列表操作循环 200 次。
#[derive(Clone, Debug)]
pub struct BenchOptions {
    pub sessions: usize,
    pub files: usize,
    /// 指定后把数据写到该目录并保留供检查；为 `None` 时使用独立临时目录并在结束时删除。
    pub dir: Option<PathBuf>,
    pub list_iterations: usize,
}

impl Default for BenchOptions {
    fn default() -> Self {
        Self { sessions: 10_000, files: 100_000, dir: None, list_iterations: 200 }
    }
}

/// 一项列表模型数据处理的延迟统计（单位微秒）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ListOpStat {
    pub name: String,
    pub iterations: usize,
    pub mean_us: f64,
    pub p95_us: f64,
    pub min_us: f64,
    pub max_us: f64,
}

/// 一次基准运行的完整结果，字段全部 `snake_case`。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchReport {
    pub sessions_requested: usize,
    pub sessions_found: usize,
    pub attachments_requested: usize,
    pub attachments_written: usize,
    pub generate_ms: f64,
    pub cold_scan_ms: f64,
    pub warm_scan_ms: f64,
    pub cache_hits: usize,
    pub scanned_sessions: usize,
    pub peak_rss_bytes: u64,
    pub peak_rss_mib: f64,
    pub list_ops: Vec<ListOpStat>,
    pub list_proxy_note: String,
    pub data_dir: PathBuf,
    pub auto_temp_dir: bool,
    pub cleaned: bool,
}

/// 执行基准。未指定 `dir` 时自动创建独立临时目录，结束后连同扫描缓存一起删除并置 `cleaned = true`。
pub fn run_benchmark(options: BenchOptions) -> io::Result<BenchReport> {
    if options.sessions == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "sessions must be positive"));
    }
    let auto_temp = options.dir.is_none();
    let root = match &options.dir {
        Some(path) => path.clone(),
        None => create_unique_temp_dir()?,
    };
    fs::create_dir_all(&root)?;
    let outcome = run_inner(&root, &options);
    let cleaned = if auto_temp {
        let cache_file = root.join("cache").join("storage-scan.json");
        let _ = fs::remove_file(cache_file);
        let _ = fs::remove_dir_all(&root);
        !root.exists()
    } else {
        false
    };
    let mut report = outcome?;
    report.cleaned = cleaned;
    Ok(report)
}

fn create_unique_temp_dir() -> io::Result<PathBuf> {
    for _ in 0..16 {
        let candidate =
            std::env::temp_dir().join(format!("djg-storage-bench-{}-{}", std::process::id(), djg_core::new_id()));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, "could not create unique benchmark temp directory"))
}

fn run_inner(root: &Path, options: &BenchOptions) -> io::Result<BenchReport> {
    let paths = AppPaths::at(root.to_path_buf());
    paths.ensure()?;
    let sessions_dir = paths.sessions_dir();

    let template_meta: djg_core::session::SessionMeta = serde_json::from_value(serde_json::json!({
        "id": "bench-template",
        "title": "Benchmark template",
        "workspace": root.join("workspace"),
        "created_at": Utc::now(),
        "updated_at": Utc::now(),
    }))
    .map_err(|e| io::Error::other(format!("template meta parse failed: {e}")))?;
    let jsonl_bytes = template_jsonl()?;

    let t_gen = Instant::now();
    let written = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(1, 8));
    let sessions = options.sessions;
    let total_files = options.files;
    let base_per_session = total_files / sessions;
    let extra_sessions = total_files % sessions;

    std::thread::scope(|scope| -> io::Result<()> {
        let mut handles = Vec::with_capacity(workers);
        for w in 0..workers {
            let start = sessions * w / workers;
            let end = sessions * (w + 1) / workers;
            let written = &written;
            let template_meta = &template_meta;
            let jsonl_bytes = &jsonl_bytes;
            let sessions_dir = &sessions_dir;
            handles.push(scope.spawn(move || -> io::Result<()> {
                for i in start..end {
                    let id = session_id(i);
                    let mut meta = template_meta.clone();
                    meta.id = id.clone();
                    meta.title = session_title(i);
                    let meta_bytes = serde_json::to_vec(&meta).map_err(io::Error::other)?;
                    fs::write(sessions_dir.join(format!("{id}.meta.json")), meta_bytes)?;
                    fs::write(sessions_dir.join(format!("{id}.jsonl")), jsonl_bytes)?;

                    let artifacts = sessions_dir.join(format!("{id}.artifacts"));
                    fs::create_dir_all(&artifacts)?;
                    let count = base_per_session + usize::from(i < extra_sessions);
                    // 约 2% 的会话把五分之一附件放进 checkpoints 子目录，模拟恢复版本与普通附件混合分布。
                    let cp_count = if i % 50 == 0 { count / 5 } else { 0 };
                    let checkpoints = artifacts.join("checkpoints");
                    if cp_count > 0 {
                        fs::create_dir_all(&checkpoints)?;
                    }
                    let mut buf = vec![b'x'; 512];
                    for byte in &mut buf {
                        *byte = b'a' + (i % 26) as u8;
                    }
                    for k in 0..count {
                        let (dir, name) = if k < cp_count {
                            (&checkpoints, format!("cp-{k:05}.json"))
                        } else {
                            let ext = ["png", "jpg", "webp", "txt", "log", "bin", "json"][k % 7];
                            (&artifacts, format!("artifact-{k:05}.{ext}"))
                        };
                        let size = 128 + (k % buf.len().min(256));
                        fs::write(dir.join(name), &buf[..size])?;
                        written.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Ok(())
            }));
        }
        for handle in handles {
            handle.join().map_err(|_| io::Error::other("fixture generation worker panicked"))??;
        }
        Ok(())
    })?;
    let attachments_written = written.load(Ordering::Relaxed);
    let generate_ms = t_gen.elapsed().as_secs_f64() * 1000.0;
    if attachments_written != total_files {
        return Err(io::Error::other(format!(
            "attachment fixture count mismatch: expected {total_files}, wrote {attachments_written}"
        )));
    }

    let cache_file = paths.cache_dir().join("storage-scan.json");
    let _ = fs::remove_file(&cache_file);
    let t_cold = Instant::now();
    let cold_overview = scan(&paths);
    let cold_scan_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    let sessions_found = cold_overview.sessions.len();

    let t_warm = Instant::now();
    let (warm_overview, stats) = scan_with_stats(&paths);
    let warm_scan_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    if warm_overview.sessions.len() != sessions_found {
        return Err(io::Error::other("warm scan returned different session count from cold scan"));
    }

    let peak_rss_bytes = peak_rss_bytes();
    let list_ops = measure_list_ops(&cold_overview.sessions, options.list_iterations.max(1));

    Ok(BenchReport {
        sessions_requested: options.sessions,
        sessions_found,
        attachments_requested: total_files,
        attachments_written,
        generate_ms,
        cold_scan_ms,
        warm_scan_ms,
        cache_hits: stats.cache_hits,
        scanned_sessions: stats.scanned_sessions,
        peak_rss_bytes,
        peak_rss_mib: peak_rss_bytes as f64 / (1024.0 * 1024.0),
        list_ops,
        list_proxy_note: concat!(
            "List operations measure in-memory session list data processing ",
            "(name filter + sort top 100 and lookup by id), not GPUI rendering."
        )
        .to_owned(),
        data_dir: root.to_path_buf(),
        auto_temp_dir: options.dir.is_none(),
        cleaned: false,
    })
}

fn session_id(index: usize) -> String {
    format!("bench-sess-{index:06}")
}

fn session_title(index: usize) -> String {
    const TAGS: [&str; 6] = ["alpha", "beta", "gamma", "delta", "release-check", "storage-migration"];
    format!("Benchmark session {index:05} {}", TAGS[index % TAGS.len()])
}

fn template_jsonl() -> io::Result<Vec<u8>> {
    let now = Utc::now();
    let events = [
        serde_json::json!({
            "seq": 1, "ts": now, "type": "user_message",
            "parts": [{"type": "text", "text": "Inspect the storage layout and report findings."}]
        }),
        serde_json::json!({
            "seq": 2, "ts": now, "type": "assistant_message",
            "text": "I will inspect the storage layout and summarize the files.",
            "usage": {"input_tokens": 120, "output_tokens": 24, "cache_read_tokens": 40}
        }),
        serde_json::json!({
            "seq": 3, "ts": now, "type": "turn_finished", "status": "done", "message": "Done"
        }),
    ];
    let mut out = Vec::new();
    for ev in &events {
        serde_json::to_writer(&mut out, ev).map_err(io::Error::other)?;
        out.push(b'\n');
    }
    Ok(out)
}

fn measure_list_ops(sessions: &[super::SessionUsage], iterations: usize) -> Vec<ListOpStat> {
    let queries = ["alpha", "beta", "release", "session", "storage"];
    let mut filter_times = Vec::with_capacity(iterations);
    for round in 0..iterations {
        let query = queries[round % queries.len()];
        let start = Instant::now();
        let mut matched: Vec<&super::SessionUsage> =
            sessions.iter().filter(|s| s.title.contains(query) || s.id.contains(query)).collect();
        matched.sort_by(|a, b| b.total().cmp(&a.total()).then_with(|| a.id.cmp(&b.id)));
        let top: Vec<&super::SessionUsage> = matched.into_iter().take(100).collect();
        std::hint::black_box(&top);
        filter_times.push(start.elapsed().as_secs_f64() * 1_000_000.0);
    }

    let target_ids: Vec<String> = (0..64).map(|k| session_id((k * 151) % sessions.len())).collect();
    let mut lookup_times = Vec::with_capacity(iterations);
    for round in 0..iterations {
        let target = &target_ids[round % target_ids.len()];
        let start = Instant::now();
        let found = sessions.iter().find(|s| &s.id == target).map(|s| s.total());
        std::hint::black_box(found);
        lookup_times.push(start.elapsed().as_secs_f64() * 1_000_000.0);
    }

    vec![summarize_op("filter_name_and_sort_top_100", filter_times), summarize_op("lookup_session_by_id", lookup_times)]
}

fn summarize_op(name: &str, mut samples: Vec<f64>) -> ListOpStat {
    let iterations = samples.len();
    let mean_us = samples.iter().sum::<f64>() / iterations as f64;
    let min_us = samples.iter().copied().fold(f64::INFINITY, f64::min);
    let max_us = samples.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    samples.sort_by(|a, b| a.total_cmp(b));
    let p95_index = ((iterations as f64 * 0.95).ceil() as usize).saturating_sub(1).min(iterations - 1);
    let p95_us = samples[p95_index];
    ListOpStat { name: name.to_owned(), iterations, mean_us, p95_us, min_us, max_us }
}

#[cfg(unix)]
fn peak_rss_bytes() -> u64 {
    // SAFETY: `rusage` 为当前线程栈上有效结构体指针，getrusage 会完整写入统计字段。
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: 查询本进程资源使用，指针在调用期间一直有效。
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
        return 0;
    }
    #[cfg(target_os = "macos")]
    {
        usage.ru_maxrss.max(0) as u64
    }
    #[cfg(not(target_os = "macos"))]
    {
        (usage.ru_maxrss.max(0) as u64).saturating_mul(1024)
    }
}

#[cfg(not(unix))]
fn peak_rss_bytes() -> u64 {
    0
}
