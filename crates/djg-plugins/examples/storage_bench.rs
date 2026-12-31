use std::path::PathBuf;
use std::process::ExitCode;

use djg_plugins::storage::bench::{BenchOptions, run_benchmark};

fn main() -> ExitCode {
    match parse_args(std::env::args().skip(1)) {
        Ok(Some(options)) => match run_benchmark(options) {
            Ok(report) => {
                match serde_json::to_string_pretty(&report) {
                    Ok(json) => println!("{json}"),
                    Err(e) => {
                        eprintln!("failed to serialize benchmark report: {e}");
                        return ExitCode::FAILURE;
                    }
                }
                println!(
                    "summary: sessions={} files={} generate_ms={:.2} cold_scan_ms={:.2} warm_scan_ms={:.2} cache_hits={} scanned_sessions={} peak_rss_mib={:.1}",
                    report.sessions_found,
                    report.attachments_written,
                    report.generate_ms,
                    report.cold_scan_ms,
                    report.warm_scan_ms,
                    report.cache_hits,
                    report.scanned_sessions,
                    report.peak_rss_mib
                );
                for op in &report.list_ops {
                    println!(
                        "list_op {} iterations={} mean_us={:.2} p95_us={:.2}",
                        op.name, op.iterations, op.mean_us, op.p95_us
                    );
                }
                println!("note: {}", report.list_proxy_note);
                println!("cleaned={}", report.cleaned);
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("storage benchmark failed: {e}");
                ExitCode::FAILURE
            }
        },
        Ok(None) => {
            print_help();
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("argument error: {e}");
            print_help();
            ExitCode::from(2)
        }
    }
}

fn print_help() {
    println!(
        "Usage: storage_bench [--sessions N] [--files M] [--dir PATH] [--list-iterations K]\n\
         Defaults: --sessions 10000 --files 100000 --list-iterations 200.\n\
         Without --dir an isolated temporary directory is created and deleted at exit (cleaned=true).\n\
         With --dir PATH generated data is kept in PATH for inspection (cleaned=false)."
    );
}

fn parse_args(args: impl Iterator<Item = String>) -> Result<Option<BenchOptions>, String> {
    let mut options = BenchOptions::default();
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--sessions" => {
                let value = args.next().ok_or_else(|| "--sessions needs a value".to_owned())?;
                options.sessions = value.parse().map_err(|_| format!("invalid --sessions value: {value}"))?;
            }
            "--files" => {
                let value = args.next().ok_or_else(|| "--files needs a value".to_owned())?;
                options.files = value.parse().map_err(|_| format!("invalid --files value: {value}"))?;
            }
            "--dir" => {
                let value = args.next().ok_or_else(|| "--dir needs a path".to_owned())?;
                options.dir = Some(PathBuf::from(value));
            }
            "--list-iterations" => {
                let value = args.next().ok_or_else(|| "--list-iterations needs a value".to_owned())?;
                options.list_iterations =
                    value.parse().map_err(|_| format!("invalid --list-iterations value: {value}"))?;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(Some(options))
}
