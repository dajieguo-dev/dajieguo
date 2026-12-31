//! Q03 存储基准小规模集成测试：直接调用库函数，避免在测试中嵌套 cargo。

use std::fs;
use std::path::PathBuf;

use djg_plugins::storage::bench::{BenchOptions, run_benchmark};

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("djg-bench-smoke-{tag}-{}-{}", std::process::id(), djg_core::new_id()));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn 默认自动临时目录小规模基准指标正确并清理完毕() {
    let report = run_benchmark(BenchOptions { sessions: 200, files: 2000, dir: None, ..BenchOptions::default() })
        .expect("small storage benchmark succeeds");

    assert_eq!(report.sessions_requested, 200);
    assert_eq!(report.sessions_found, 200, "scan must recognize all 200 fixture sessions");
    assert_eq!(report.attachments_requested, 2000);
    assert_eq!(report.attachments_written, 2000);
    assert_eq!(report.cache_hits, 200, "warm scan after cold scan should hit every session cache entry");
    assert_eq!(report.scanned_sessions, 0);
    assert!(report.generate_ms >= 0.0 && report.generate_ms.is_finite());
    assert!(report.cold_scan_ms >= 0.0 && report.cold_scan_ms.is_finite());
    assert!(report.warm_scan_ms >= 0.0 && report.warm_scan_ms.is_finite());
    assert!(report.peak_rss_bytes > 0 || !cfg!(unix), "peak RSS must be readable on Unix");
    assert!(report.peak_rss_mib >= 0.0);

    assert_eq!(report.list_ops.len(), 2);
    for op in &report.list_ops {
        assert_eq!(op.iterations, 200);
        assert!(op.mean_us >= 0.0 && op.p95_us >= 0.0, "list op latencies must be non-negative");
        assert!(op.min_us >= 0.0 && op.max_us >= op.min_us);
    }

    assert!(report.auto_temp_dir);
    assert!(report.cleaned, "auto temp directory must be removed: {}", report.data_dir.display());
    assert!(!report.data_dir.exists(), "temp directory still exists after benchmark");
    assert!(!report.data_dir.join("cache/storage-scan.json").exists());
}

#[test]
fn 指定目录模式保留数据且文件数精确() {
    let guard = TempDirGuard::new("explicit");
    let target = guard.0.join("bench-data");
    let report = run_benchmark(BenchOptions { sessions: 12, files: 37, dir: Some(target.clone()), list_iterations: 5 })
        .expect("explicit-dir benchmark succeeds");

    assert_eq!(report.sessions_found, 12);
    assert_eq!(report.attachments_written, 37);
    assert_eq!(report.cache_hits, 12);
    for op in &report.list_ops {
        assert_eq!(op.iterations, 5);
        assert!(op.mean_us >= 0.0 && op.p95_us >= 0.0);
    }
    assert!(!report.auto_temp_dir);
    assert!(!report.cleaned);
    assert!(target.join("sessions/bench-sess-000000.meta.json").is_file());
}
