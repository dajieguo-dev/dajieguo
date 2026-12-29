//! 在独立演示内核中真实执行两轮审批和一次恢复。进入这里之前不能启动正式内核。
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use djg_core::{AllowScope, ApprovalDecision, HarnessEvent, LiveEvent, Part, SendMode};
use djg_plugins::App;
use djg_plugins::demo::{Demo, Sample};

pub fn run(rt: tokio::runtime::Runtime) -> Result<()> {
    let (app, demo) = djg_plugins::demo::boot(rt.handle().clone())?;
    let outcome = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), walkthrough(&app, &demo))
            .await
            .context(::djg_l10n::t!("离线演示超时，请重试。"))
    });
    app.harness.shutdown();
    drop(app);
    drop(rt);
    demo.cleanup_blocking()?;
    outcome?
}

async fn walkthrough(app: &App, demo: &Demo) -> Result<()> {
    let h = &app.harness;
    let session = h.new_session(demo.workspace.clone())?;
    let events = h.subscribe();
    let failed = ::djg_l10n::t!("离线演示结果与预期不符。");
    let original = std::fs::read(demo.sample_path())?;
    println!("{}", ::djg_l10n::t!("离线演示 · 模拟模型，真实文件操作。只修改临时目录里的 message.txt。"));
    println!("- Hello, worl!\n+ Hello, world!");
    for approve in [false, true] {
        let prompt = ::djg_l10n::t!("请把 message.txt 里的拼写错误改正。");
        h.send_message(&session.id, vec![Part::text(prompt)], SendMode::Queue)?;
        let request = loop {
            if let HarnessEvent::Live { event: LiveEvent::ApprovalRequested(req), .. } = events.recv().await? {
                break req;
            }
        };
        ensure!(request.session_id == session.id && request.tool == "edit", failed);
        ensure!(std::fs::read(demo.sample_path())? == original, failed);
        let decision =
            if approve { ApprovalDecision::Allow(AllowScope::Once) } else { ApprovalDecision::Deny { feedback: None } };
        ensure!(h.resolve_approval(&request.id, decision), failed);
        h.agent(&session).wait_idle().await;
        if approve {
            ensure!(demo.sample() == Sample::Fixed, failed);
            println!("{}", ::djg_l10n::t!("2/3  允许一次，文件已改为 Hello, world!"));
        } else {
            ensure!(std::fs::read(demo.sample_path())? == original, failed);
            println!("{}", ::djg_l10n::t!("1/3  拒绝修改，文件保持原样。"));
        }
    }
    demo.restore_sample(&session).map_err(anyhow::Error::msg)?;
    ensure!(std::fs::read(demo.sample_path())? == original, failed);
    println!("{}", ::djg_l10n::t!("3/3  已从恢复点还原，逐字节核对通过。"));
    Ok(())
}
