//! 命令行入口：`cargo run -p djg-strategy-bench [-- --json]`。

use djg_strategy_bench::run_all;

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let json = std::env::args().any(|arg| arg == "--json");
    let report = run_all().await;
    if json {
        println!("{}", serde_json::to_string_pretty(&report).expect("serialize report"));
        return;
    }

    println!("# Dajieguo Main-Loop Strategy Benchmark\n");

    println!("## 1. Tool Dispatch Strategy (`tool_dispatch_strategy`)\n");
    println!(
        "| Scenario | Strategy | Default | Wall (ms) | Ordered Commit | Ordered Approval | Overlapping Approvals |"
    );
    println!("| --- | --- | :---: | ---: | :---: | :---: | ---: |");
    for r in &report.tool_dispatch {
        println!(
            "| {} | `{}` | {} | {} | {} | {} | {} |",
            r.scenario,
            r.strategy,
            if r.is_default { "YES" } else { "" },
            r.wall_ms,
            r.ordered_commit,
            r.ordered_approval,
            r.overlapping_approvals,
        );
    }

    println!("\n## 2. Overflow Tool Output Pruning (`overflow_prune_tool_outputs`)\n");
    println!("| Prune Enabled | Default | LLM Requests | Head/Tail Preserved | Token Reduction | Disk Events Intact |");
    println!("| :---: | :---: | ---: | :---: | ---: | :---: |");
    for r in &report.overflow_prune {
        println!(
            "| {} | {} | {} | {} | {:.1}% | {} |",
            r.prune_enabled,
            if r.is_default { "YES" } else { "" },
            r.llm_requests,
            r.head_tail_preserved,
            r.token_reduction_pct,
            r.disk_events_intact,
        );
    }

    println!("\n## 3. Retain Recent Users After Compaction (`retain_recent_users_after_compaction`)\n");
    println!("| Retain Enabled | Default | Kept / Total | Extra Tokens | Respects Turn Floor |");
    println!("| :---: | :---: | :---: | ---: | :---: |");
    for r in &report.retain_users {
        println!(
            "| {} | {} | {}/{} | {} | {} |",
            r.retain_enabled,
            if r.is_default { "YES" } else { "" },
            r.user_instructions_kept,
            r.total_user_instructions,
            r.extra_tokens,
            r.respects_turn_floor,
        );
    }

    println!("\n## 4. Commit Ready Background Summary On Stop (`commit_ready_summary_on_stop`)\n");
    println!("| Commit On Stop | Default | Installed At Turn End | Extra LLM Calls On Stop |");
    println!("| :---: | :---: | :---: | ---: |");
    for r in &report.commit_summary_on_stop {
        println!(
            "| {} | {} | {} | {} |",
            r.commit_on_stop,
            if r.is_default { "YES" } else { "" },
            r.installed_at_turn_end,
            r.extra_llm_calls_on_stop,
        );
    }

    println!("\n## 5. Drain System Mail Before Stop (`drain_system_mail_before_stop`)\n");
    println!("| Drain Before Stop | Default | Turn Handling Mail | User Queue Preserved |");
    println!("| :---: | :---: | ---: | :---: |");
    for r in &report.drain_mail_before_stop {
        println!(
            "| {} | {} | {} | {} |",
            r.drain_before_stop,
            if r.is_default { "YES" } else { "" },
            r.turns_for_mail,
            r.user_queue_preserved,
        );
    }

    println!("\n## 6. Truncated Tool Calls Policy (`truncated_tool_calls`)\n");
    println!("| Policy | Default | Error Tool Results | Recovery Requests | Recovered Cleanly |");
    println!("| --- | :---: | ---: | ---: | :---: |");
    for r in &report.truncated_tool_calls {
        println!(
            "| `{}` | {} | {} | {} | {} |",
            r.policy,
            if r.is_default { "YES" } else { "" },
            r.error_tool_results,
            r.recovery_requests,
            r.recovered_cleanly,
        );
    }
}
