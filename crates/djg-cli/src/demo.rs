//! 在独立演示内核中演示全自动执行或逐步审批，并核对文件恢复。进入这里之前不能启动正式内核。
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use djg_core::{
    AllowScope, ApprovalDecision, EventKind, HarnessEvent, LiveEvent, Part, PermissionMode, SandboxMode, SendMode,
    SessionPatch,
};
use djg_plugins::App;
use djg_plugins::demo::{Demo, Sample};

pub fn run(rt: tokio::runtime::Runtime, auto: bool) -> Result<()> {
    let (app, demo) = djg_plugins::demo::boot(rt.handle().clone())?;
    let outcome = rt.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), walkthrough(&app, &demo, auto))
            .await
            .context(::djg_l10n::t!("离线演示超时，请重试。"))
    });
    app.harness.shutdown();
    drop(app);
    drop(rt);
    demo.cleanup_blocking()?;
    outcome?
}

async fn walkthrough(app: &App, demo: &Demo, auto: bool) -> Result<()> {
    let h = &app.harness;
    let failed = ::djg_l10n::t!("离线演示结果与预期不符。");
    let original = std::fs::read(demo.sample_path())?;
    println!("{}", ::djg_l10n::t!("离线演示 · 模拟模型，真实文件操作。只修改临时目录里的 message.txt。"));
    println!("- Hello, worl!\n+ Hello, world!");
    let prompt = ::djg_l10n::t!("请把 message.txt 里的拼写错误改正。");
    if auto {
        return unattended(app, demo, prompt, &original).await;
    }
    let session = h.new_session(demo.workspace.clone())?;
    let events = h.subscribe();
    for approve in [false, true] {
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

/// 两个独立会话使用相同的输入。只改变沙箱设置，不代答任何交互。
async fn unattended(app: &App, demo: &Demo, prompt: &str, original: &[u8]) -> Result<()> {
    let h = &app.harness;
    let failed = ::djg_l10n::t!("离线演示结果与预期不符。");
    for sandbox in [SandboxMode::WorkspaceWrite, SandboxMode::ReadOnly] {
        let session = h.new_session(demo.workspace.clone())?;
        h.update_session(
            &session.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(sandbox),
                ..Default::default()
            },
        )?;
        let events = h.subscribe();
        h.send_message(&session.id, vec![Part::text(prompt)], SendMode::Queue)?;
        let mut edits = 0;
        loop {
            match events.recv().await? {
                HarnessEvent::Live {
                    event: LiveEvent::ApprovalRequested(_) | LiveEvent::QuestionRequested(_), ..
                } => {
                    anyhow::bail!("{}", failed);
                }
                HarnessEvent::Session { session_id, event } if session_id == session.id => match &event.kind {
                    EventKind::ToolResult { name, is_error, content, .. } if name == "edit" => {
                        edits += 1;
                        ensure!(*is_error == (sandbox == SandboxMode::ReadOnly), failed);
                        if *is_error {
                            ensure!(content.contains(::djg_l10n::t!("当前是只读沙箱，不能修改文件。")), failed);
                        }
                    }
                    EventKind::TurnFinished { status, .. } => {
                        ensure!(*status == djg_core::schedule::RunStatus::Done && edits == 1, failed);
                        break;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
        h.agent(&session).wait_idle().await;
        if sandbox == SandboxMode::WorkspaceWrite {
            ensure!(std::fs::read(demo.sample_path())? == b"Hello, world!\n", failed);
            println!("{}", ::djg_l10n::t!("1/3  工作区可写，已自动修正文件，未请求审批。"));
            demo.restore_sample(&session).map_err(anyhow::Error::msg)?;
            ensure!(std::fs::read(demo.sample_path())? == original, failed);
            println!("{}", ::djg_l10n::t!("2/3  已从恢复点还原，逐字节核对通过。"));
        } else {
            ensure!(std::fs::read(demo.sample_path())? == original, failed);
            println!("{}", ::djg_l10n::t!("3/3  只读沙箱自动拒绝了相同的修改，文件保持原样。"));
        }
    }
    Ok(())
}
