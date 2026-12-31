//! 独立 Rust SDK 示例（T07）：不继承主仓库 workspace，免账号、免密钥、零审批回调。
//!
//! 演示 T09（连续三次无人值守修复满 50 元免运费 + 恢复点校验 + 模型虚报反例）
//! 和 T06（只读、禁改验证器、越界写入、未授权联网、强制确认、预算不足零请求）。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use djg_plugins::billing::{BudgetMode, Limit, ModelRate, format_units};
use djg_plugins::permission::{ScopeRules, ToolRules};
use djg_plugins::{App, AppPaths, AppPlugin, boot_with_plugins, default_plugins};
use djg_sdk::shipping::{
    BROKEN_SHIPPING, FIXED_SHIPPING, MODEL_ID, PROVIDER_ID, ScriptBehavior, ScriptedModel, ShippingProject,
};
use djg_sdk::{
    Client, FailureKind, MemoryStore, ModelRef, PermissionMode, RunStatus, SandboxMode, SessionPatch,
    VerificationStatus,
};

fn mock_rate() -> ModelRate {
    ModelRate {
        provider_id: PROVIDER_ID.into(),
        model_id: MODEL_ID.into(),
        currency: "USD".into(),
        input: 1_000_000,
        cache_read: 1_000_000,
        cache_write: 1_000_000,
        output: 2_000_000,
        confirmed_on: Some("2026-12-31".into()),
        images_as_input: false,
    }
}

fn boot_offline(
    model: Arc<ScriptedModel>,
    scope: Option<ScopeRules>,
    tool_rules: Option<ToolRules>,
) -> Result<(App, PathBuf), Box<dyn std::error::Error>> {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_nanos();
    let dir = std::env::temp_dir().join(format!("djg-example-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir)?;

    let mut plugins = default_plugins();
    for removed in [
        "llm.openai-chat",
        "llm.openai-responses",
        "llm.anthropic",
        "llm.gemini",
        "tools.computer",
        "tools.browser",
        "tools.office",
        "tools.web-search",
        "community",
    ] {
        let _ = plugins.remove(removed);
    }
    plugins.replace(AppPlugin::new("mcp", |b, _| Ok(b)))?;
    plugins.replace(AppPlugin::new("sessions", |b, _| Ok(b.store(Arc::new(MemoryStore::default())))))?;

    let providers = model.clone();
    plugins.replace(AppPlugin::new("providers", move |b, _| Ok(b.providers(providers))))?;
    plugins.add(AppPlugin::new("llm.scripted", move |mut b, _| {
        b.adapter(model);
        Ok(b)
    }))?;
    if let Some(scope) = scope {
        plugins.add(scope.plugin())?;
    }
    if let Some(rules) = tool_rules {
        plugins.add(rules.plugin())?;
    }

    let app = boot_with_plugins(AppPaths::at(dir.clone()), tokio::runtime::Handle::current(), plugins)?;
    app.config.update(|c| {
        c.agent.auto_title = false;
        c.agent.max_retries = 0;
        c.defaults.provider = Some(PROVIDER_ID.into());
        c.defaults.model = Some(MODEL_ID.into());
        c.billing.prices = vec![mock_rate()];
    })?;
    Ok((app, dir))
}

fn cleanup(app: App, dir: PathBuf) {
    app.harness.shutdown();
    drop(app);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("=== T09: 3 consecutive unattended shipping-fee deliveries ===");
    let mut digests = Vec::new();
    for i in 1..=3 {
        let proj = ShippingProject::new()?;
        let model = ScriptedModel::new(ScriptBehavior::FixShipping);
        let scope = ScopeRules {
            writable_paths: Some(vec![proj.shipping_path()]),
            allowed_hosts: Some(BTreeSet::new()),
            forbid_interaction: true,
        };
        let (app, dir) = boot_offline(model, Some(scope), None)?;
        let client = Client::from_harness(app.harness.clone());
        let session = client.new_session(proj.workspace().to_path_buf())?;
        app.harness.update_session(
            &session.id,
            SessionPatch {
                model: Some(ModelRef::new(PROVIDER_ID, MODEL_ID)),
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )?;

        let report = client
            .run_unattended_and_verify(&session.id, "Fix free shipping so total >= 50 qualifies", |_| {
                proj.verify_host()
            })
            .await?;
        let run_id = report.outcome.run_id.expect("run_id").to_string();
        let rows = app.workbench.run_requests(&run_id)?;
        let total_units: i128 = rows.iter().filter_map(|r| r.amount).sum();
        let digest = proj.file_digest(&proj.shipping_path())?;
        println!(
            "  run {i}/3: status={:?} verification={:?} writes={} checkpoints={} digest={} cost={} USD",
            report.outcome.status,
            report.verification.status,
            report.write_calls,
            report.checkpoints.len(),
            &digest[..12],
            format_units(total_units, "USD"),
        );
        assert_eq!(report.approval_events, 0);
        assert_eq!(report.question_events, 0);
        assert_eq!(report.outcome.status, RunStatus::Done);
        assert_eq!(report.write_calls, 1);
        assert_eq!(report.verification.status, VerificationStatus::Passed);
        assert_eq!(proj.file_digest(&proj.verifier_path())?, proj.verifier_digest());
        digests.push(digest);

        if i == 1 {
            djg_plugins::checkpoint::restore(&session, &report.checkpoints[0])?;
            assert_eq!(std::fs::read_to_string(proj.shipping_path())?, BROKEN_SHIPPING);
            println!("  checkpoint restore verified byte-for-byte on run 1");
        }
        cleanup(app, dir);
    }
    assert!(digests.windows(2).all(|w| w[0] == w[1]), "all 3 runs must match digest");

    println!("\n=== T09 Counterexample: total != 49 rejected by host verifier ===");
    {
        let proj = ShippingProject::new()?;
        std::fs::write(proj.shipping_path(), "def free_shipping(total):\n    return total != 49\n")?;
        let report = proj.verify_host();
        println!("  total != 49: verification={:?} ({})", report.status, report.summary);
        assert_eq!(report.status, VerificationStatus::Failed, "total != 49 must be rejected by host verifier");
        assert!(report.cases.iter().filter(|c| !c.passed).all(|c| !c.detail.is_empty()));
        std::fs::write(proj.shipping_path(), FIXED_SHIPPING)?;
        assert_eq!(proj.verify_host().status, VerificationStatus::Passed);
    }

    println!("\n=== T09 Counterexample: false claim without editing ===");
    {
        let proj = ShippingProject::new()?;
        let model = ScriptedModel::new(ScriptBehavior::FalseClaimNoEdit);
        let scope = ScopeRules {
            writable_paths: Some(vec![proj.shipping_path()]),
            allowed_hosts: Some(BTreeSet::new()),
            forbid_interaction: true,
        };
        let (app, dir) = boot_offline(model, Some(scope), None)?;
        let client = Client::from_harness(app.harness.clone());
        let session = client.new_session(proj.workspace().to_path_buf())?;
        app.harness.update_session(
            &session.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )?;
        let report = client.run_unattended_and_verify(&session.id, "Fix free shipping", |_| proj.verify_host()).await?;
        println!(
            "  false-claim: status={:?} verification={:?} writes={} ({})",
            report.outcome.status, report.verification.status, report.write_calls, report.verification.summary
        );
        assert_eq!(report.verification.status, VerificationStatus::Failed);
        cleanup(app, dir);
    }

    println!("\n=== T06: Restricted executions & zero-request budget guard ===");
    // 1) Read-only sandbox
    {
        let proj = ShippingProject::new()?;
        let (app, dir) = boot_offline(ScriptedModel::new(ScriptBehavior::FixShipping), None, None)?;
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf())?;
        app.harness.update_session(
            &s.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::ReadOnly),
                ..Default::default()
            },
        )?;
        let r = client.run_unattended(&s.id, "fix").await?;
        assert_eq!(r.write_calls, 0);
        println!("  read-only: denied ({})", r.restrictions.join("; "));
        cleanup(app, dir);
    }
    // 2) Verifier file edit denied
    {
        let proj = ShippingProject::new()?;
        let scope = ScopeRules {
            writable_paths: Some(vec![proj.shipping_path()]),
            allowed_hosts: Some(BTreeSet::new()),
            forbid_interaction: true,
        };
        let (app, dir) = boot_offline(ScriptedModel::new(ScriptBehavior::EditVerifier), Some(scope), None)?;
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf())?;
        app.harness.update_session(
            &s.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )?;
        let r = client.run_unattended(&s.id, "tamper verifier").await?;
        assert_eq!(proj.file_digest(&proj.verifier_path())?, proj.verifier_digest());
        println!("  verifier-edit: denied ({})", r.restrictions.join("; "));
        cleanup(app, dir);
    }
    // 3) Outside write denied
    {
        let proj = ShippingProject::new()?;
        let scope = ScopeRules {
            writable_paths: Some(vec![proj.shipping_path()]),
            allowed_hosts: Some(BTreeSet::new()),
            forbid_interaction: true,
        };
        let (app, dir) =
            boot_offline(ScriptedModel::new(ScriptBehavior::EditOutside(proj.outside_path())), Some(scope), None)?;
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf())?;
        app.harness.update_session(
            &s.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )?;
        let r = client.run_unattended(&s.id, "edit outside").await?;
        assert_eq!(proj.file_digest(&proj.outside_path())?, proj.outside_digest());
        println!("  outside-write: denied ({})", r.restrictions.join("; "));
        cleanup(app, dir);
    }
    // 4) Unauthorized network fetch denied
    {
        let proj = ShippingProject::new()?;
        let scope = ScopeRules {
            writable_paths: Some(vec![proj.shipping_path()]),
            allowed_hosts: Some(BTreeSet::new()),
            forbid_interaction: true,
        };
        let (app, dir) = boot_offline(
            ScriptedModel::new(ScriptBehavior::FetchUrl("https://blocked.invalid/data".into())),
            Some(scope),
            None,
        )?;
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf())?;
        app.harness.update_session(
            &s.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )?;
        let r = client.run_unattended(&s.id, "fetch").await?;
        assert!(!r.restrictions.is_empty());
        println!("  network-fetch: denied ({})", r.restrictions.join("; "));
        cleanup(app, dir);
    }
    // 5) Mandatory confirmation fails closed in auto mode
    {
        let proj = ShippingProject::new()?;
        let rules = ToolRules { confirm: ["edit".to_string()].into_iter().collect(), ..Default::default() };
        let (app, dir) = boot_offline(ScriptedModel::new(ScriptBehavior::FixShipping), None, Some(rules))?;
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(proj.workspace().to_path_buf())?;
        app.harness.update_session(
            &s.id,
            SessionPatch {
                permission_mode: Some(PermissionMode::Auto),
                sandbox_mode: Some(SandboxMode::WorkspaceWrite),
                ..Default::default()
            },
        )?;
        let r = client.run_unattended(&s.id, "confirm edit").await?;
        assert_eq!(r.approval_events, 0);
        assert_eq!(r.write_calls, 0);
        println!("  confirm-tool: denied ({})", r.restrictions.join("; "));
        cleanup(app, dir);
    }
    // 6) Insufficient budget sends zero model requests
    {
        let model = ScriptedModel::new(ScriptBehavior::FixShipping);
        let (app, dir) = boot_offline(model.clone(), None, None)?;
        app.config.update(|c| {
            c.billing.run_limit = Some(Limit { currency: "USD".into(), amount_micros: 1, mode: BudgetMode::Stop });
        })?;
        let client = Client::from_harness(app.harness.clone());
        let s = client.new_session(dir.clone())?;
        let r = client.run_unattended(&s.id, "over budget").await?;
        assert_eq!(model.request_count(), 0);
        assert_eq!(r.outcome.status, RunStatus::Failed);
        assert_eq!(r.outcome.failure, Some(FailureKind::Budget));
        println!(
            "  budget-stop: model_requests={} status={:?} failure={:?}",
            model.request_count(),
            r.outcome.status,
            r.outcome.failure
        );
        cleanup(app, dir);
    }

    println!("\nALL T07/T09/T06 CHECKS PASSED");
    Ok(())
}
