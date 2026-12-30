use std::path::{Path, PathBuf};

use chrono::{TimeZone, Utc};
use djg_core::capability::{Capability, CapabilitySummary, RecipientSummary, Verdict};
use djg_core::plugin::driver::{Command, Signal};
use djg_core::profile::ModelProfile;
use djg_core::prompt::{
    ContextTarget, PartIssue, PromptBreakdown, PromptContext, PromptPart, PromptSection, SectionText,
};
use djg_core::sandbox::{CommandSpec, NoSandbox, Sandbox, SandboxPolicy};
use djg_core::settings::{
    CompactionStrategy, OverflowRecovery, PermissionMode, PlanModeConfig, ProjectCompaction, RuntimeSettings,
    SandboxMode, SendMode, ToolDispatchStrategy, ToolGapKind, ToolMode, ToolSuggestContext, TruncatedToolCallsPolicy,
};
use djg_core::skill::{format_skill_loaded_output, skill_body_digest};
use djg_core::tool::ToolKind;
use djg_core::{Harness, ModelRef, ReasoningEffort, sha256_digest, sha256_file_hex, sha256_hex};
use serde_json::json;

fn sug_ctx<'a>(current: ToolMode, input: &'a str) -> ToolSuggestContext<'a> {
    ToolSuggestContext {
        current,
        input,
        is_work_mode: false,
        computer_enabled: false,
        mcp_enabled: false,
        mcp_names: &[],
    }
}

#[test]
fn settings_enums_serde_exact_strings_and_labels() {
    assert_eq!(PermissionMode::default(), PermissionMode::Ask);
    assert_eq!(PermissionMode::ALL.len(), 4);
    for (m, s) in [
        (PermissionMode::Plan, "plan"),
        (PermissionMode::Ask, "ask"),
        (PermissionMode::AutoEdit, "auto_edit"),
        (PermissionMode::Auto, "auto"),
    ] {
        assert_eq!(serde_json::to_string(&m).unwrap(), format!("\"{s}\""));
        assert_eq!(serde_json::from_str::<PermissionMode>(&format!("\"{s}\"")).unwrap(), m);
        assert!(!m.label().is_empty() && !m.description().is_empty());
    }

    assert_eq!(SandboxMode::default(), SandboxMode::WorkspaceWrite);
    for (m, s) in [
        (SandboxMode::ReadOnly, "read-only"),
        (SandboxMode::WorkspaceWrite, "workspace-write"),
        (SandboxMode::DangerFullAccess, "danger-full-access"),
    ] {
        assert_eq!(m.as_str(), s);
        assert_eq!(serde_json::to_string(&m).unwrap(), format!("\"{s}\""));
        assert_eq!(serde_json::from_str::<SandboxMode>(&format!("\"{s}\"")).unwrap(), m);
        assert!(!m.label().is_empty() && !m.description().is_empty());
    }

    assert_eq!(SendMode::default(), SendMode::Queue);
    assert_eq!(SendMode::Queue.other(), SendMode::Interrupt);
    assert_eq!(SendMode::Interrupt.other(), SendMode::Queue);
    for m in SendMode::ALL {
        assert_eq!(m.other().other(), m);
        assert!(!m.label().is_empty() && !m.description().is_empty());
    }

    for m in CompactionStrategy::ALL {
        let s = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<CompactionStrategy>(&s).unwrap(), m);
        assert!(!m.label().is_empty() && !m.description().is_empty());
    }
    assert_eq!(serde_json::to_string(&CompactionStrategy::LocalTrim).unwrap(), "\"local_trim\"");

    assert_eq!(OverflowRecovery::default(), OverflowRecovery::Local);
    assert_eq!(serde_json::to_string(&OverflowRecovery::default()).unwrap(), "\"local\"");

    for m in TruncatedToolCallsPolicy::ALL {
        assert_eq!(serde_json::from_str::<TruncatedToolCallsPolicy>(&serde_json::to_string(&m).unwrap()).unwrap(), m);
        assert!(!m.label().is_empty() && !m.description().is_empty());
    }
    assert_eq!(TruncatedToolCallsPolicy::default(), TruncatedToolCallsPolicy::Regenerate);

    for s in ToolDispatchStrategy::ALL {
        let json_s = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<ToolDispatchStrategy>(&json_s).unwrap(), s);
        assert!(!s.label().is_empty() && !s.description().is_empty());
    }
}

#[test]
fn tool_mode_parse_aliases_and_allows_tool_matrix() {
    for (raw, want) in [
        (" full ", Some(ToolMode::Full)),
        ("ALL", Some(ToolMode::Full)),
        ("Coding", Some(ToolMode::Code)),
        ("No-Browser", Some(ToolMode::Code)),
        ("nobrowser", Some(ToolMode::Code)),
        ("PI", Some(ToolMode::Minimal)),
        ("min", Some(ToolMode::Minimal)),
        ("lean", Some(ToolMode::Minimal)),
        ("No-Tools", Some(ToolMode::Chat)),
        ("NONE", Some(ToolMode::Chat)),
        ("", None),
        ("browser", None),
    ] {
        assert_eq!(ToolMode::parse(raw), want, "{raw}");
    }
    assert_eq!(ToolMode::default(), ToolMode::Full);
    for m in ToolMode::ALL {
        assert!(!m.as_str().is_empty());
        assert_eq!(ToolMode::parse(m.as_str()), Some(m));
        assert!(!m.label().is_empty() && !m.short_label().is_empty() && !m.description().is_empty());
    }

    // Code 按 ToolKind 与特殊名字过滤
    for kind in [
        ToolKind::Read,
        ToolKind::Edit,
        ToolKind::Execute,
        ToolKind::Search,
        ToolKind::Think,
        ToolKind::Agent,
        ToolKind::Other,
    ] {
        assert!(ToolMode::Code.allows_tool("read", kind));
    }
    for kind in [ToolKind::Fetch, ToolKind::Computer, ToolKind::Browser, ToolKind::Mcp] {
        assert!(!ToolMode::Code.allows_tool("whatever", kind));
    }
    for name in ["mcp_tool_search", "office_read", "office_write", "office_edit", "office_convert", "web_search"] {
        assert!(!ToolMode::Code.allows_tool(name, ToolKind::Other), "Code 排除 {name}");
        assert!(ToolMode::Full.allows_tool(name, ToolKind::Other));
    }

    // Minimal 只放行核心 6 个名字
    for name in ["read", "write", "edit", "bash", "read_output", "exit_plan_mode"] {
        assert!(ToolMode::Minimal.allows_tool(name, ToolKind::Read), "Minimal 放行 {name}");
    }
    for name in ["grep", "glob", "skill", "task", "web_fetch"] {
        assert!(!ToolMode::Minimal.allows_tool(name, ToolKind::Read), "Minimal 拒绝 {name}");
    }
    for name in ["read", "write", "edit", "bash"] {
        assert!(!ToolMode::Chat.allows_tool(name, ToolKind::Read));
    }
}

#[test]
fn suggest_upgrade_office_mcp_gates_short_names_priority_and_chat_mentions() {
    // Office 只在办公模式下触发
    assert!(ToolMode::suggest_upgrade(&sug_ctx(ToolMode::Code, "分析 report.docx")).is_none());
    let mut work = sug_ctx(ToolMode::Code, "分析 report.docx");
    work.is_work_mode = true;
    let s = ToolMode::suggest_upgrade(&work).unwrap();
    assert_eq!((s.kind, s.recommended, s.alternative), (ToolGapKind::Office, ToolMode::Full, None));

    // MCP 名称不足 3 个字符时不按名称匹配（避免误报常见英文单词），但 "mcp" 字样本身仍匹配
    let names = vec!["go".to_string(), " ab ".to_string()];
    let mut mcp = sug_ctx(ToolMode::Code, "用 go 写个命令行");
    mcp.mcp_enabled = true;
    mcp.mcp_names = &names;
    assert!(ToolMode::suggest_upgrade(&mcp).is_none());
    mcp.input = "帮我打开 mcp 配置看看";
    assert_eq!(ToolMode::suggest_upgrade(&mcp).unwrap().kind, ToolGapKind::Mcp);

    // 优先级：浏览器 > Office > 电脑操作 > MCP
    let long_names = vec!["linear".to_string()];
    let mut all_on = sug_ctx(ToolMode::Code, "浏览器打开页面并截屏用 mcp 查 linear 的 .docx");
    all_on.is_work_mode = true;
    all_on.computer_enabled = true;
    all_on.mcp_enabled = true;
    all_on.mcp_names = &long_names;
    assert_eq!(ToolMode::suggest_upgrade(&all_on).unwrap().kind, ToolGapKind::BrowserOrWeb);

    all_on.input = "截屏操作电脑并用 mcp 查 linear，顺带看 .docx";
    assert_eq!(ToolMode::suggest_upgrade(&all_on).unwrap().kind, ToolGapKind::Office);
    all_on.input = "截屏操作电脑并用 mcp 查 linear";
    assert_eq!(ToolMode::suggest_upgrade(&all_on).unwrap().kind, ToolGapKind::Computer);

    // Chat 模式 @文件 引用与代码扩展名（没有动作关键词时也触发）
    assert!(ToolMode::suggest_upgrade(&sug_ctx(ToolMode::Chat, "解释一下 @a 是什么")).is_none());
    let at_s = ToolMode::suggest_upgrade(&sug_ctx(ToolMode::Chat, "看看 @ab 这个文件")).unwrap();
    assert_eq!(
        (at_s.kind, at_s.recommended, at_s.alternative),
        (ToolGapKind::LocalCodeWork, ToolMode::Minimal, Some(ToolMode::Code))
    );
    assert_eq!(
        ToolMode::suggest_upgrade(&sug_ctx(ToolMode::Chat, "main.rs 里有什么")).unwrap().kind,
        ToolGapKind::LocalCodeWork
    );
}

#[test]
fn tool_dispatch_strategy_command_matrix() {
    use Signal::*;
    let signals = [
        History,
        Pressure,
        Overflow,
        TruncatedCalls,
        TruncatedText,
        ParallelIdle,
        ParallelBusy,
        Saturated,
        Barrier,
        Exclusive,
        Flush,
        ToolsDone,
        ToolsFailed,
        Stop,
        Mail,
    ];
    for strategy in ToolDispatchStrategy::ALL {
        for sig in signals {
            let expected = match strategy {
                ToolDispatchStrategy::Batch => Command::Inherit,
                ToolDispatchStrategy::RollingOrdered => match sig {
                    ParallelIdle | ParallelBusy => Command::Prepare,
                    Saturated => Command::WaitAny,
                    Exclusive => Command::Serial,
                    _ => Command::Drain,
                },
                ToolDispatchStrategy::ParallelOrdered => match sig {
                    ParallelIdle | ParallelBusy => Command::Spawn,
                    Saturated => Command::WaitAny,
                    Exclusive => Command::Serial,
                    _ => Command::Drain,
                },
                ToolDispatchStrategy::Serial => match sig {
                    ParallelIdle | Exclusive => Command::Serial,
                    _ => Command::Drain,
                },
            };
            assert_eq!(strategy.command_for(sig), expected, "{strategy:?} + {sig:?}");
        }
    }
}

#[test]
fn project_compaction_apply_clamps_ignores_nonfinite_and_preserves_none() {
    let base = RuntimeSettings::default();
    assert!(base.auto_compact && base.adaptive_compaction);
    assert_eq!(base.keep_recent_steps, 6);
    assert_eq!(base.max_steps, 200);
    assert_eq!(base.compaction_threshold, 0.8);

    let p = ProjectCompaction {
        automatic: Some(false),
        adaptive: Some(false),
        threshold: Some(0.2),
        strategy: Some(CompactionStrategy::Aggressive),
        keep_tokens: Some(0),
        max_summary_tokens: Some(0),
        overflow: Some(OverflowRecovery::Summarize),
        reuse_prefix: Some(true),
    };
    let mut s = base.clone();
    p.apply(&mut s);
    assert!(!s.auto_compact && !s.adaptive_compaction);
    assert_eq!(s.compaction_threshold, 0.5, "阈值下限 0.5");
    assert_eq!(s.compaction_strategy, CompactionStrategy::Aggressive);
    assert_eq!(s.keep_recent_tokens, Some(1), "0 被抬到 1");
    assert_eq!(s.compaction_max_tokens, Some(1));
    assert_eq!(s.overflow_recovery, OverflowRecovery::Summarize);
    assert!(s.compact_reuse_prefix);
    assert_eq!(s.max_steps, base.max_steps, "未配置字段不影响其他设置");

    let mut high = s.clone();
    ProjectCompaction { threshold: Some(1.5), keep_tokens: Some(5_000), ..Default::default() }.apply(&mut high);
    assert_eq!(high.compaction_threshold, 0.99);
    assert_eq!(high.keep_recent_tokens, Some(5_000));

    let before = high.compaction_threshold;
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        ProjectCompaction { threshold: Some(bad), ..Default::default() }.apply(&mut high);
        assert_eq!(high.compaction_threshold, before, "非有限浮点不覆盖阈值");
    }

    // ProjectCompaction serde 默认全 None 且 roundtrip 一致
    let empty: ProjectCompaction = serde_json::from_value(json!({})).unwrap();
    assert_eq!(empty, ProjectCompaction::default());
    let rt: ProjectCompaction = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
    assert_eq!(rt, p);

    // PlanModeConfig 默认 auto_switch=true，空配置反序列化补齐
    let plan_def: PlanModeConfig = serde_json::from_value(json!({})).unwrap();
    assert!(plan_def.auto_switch && plan_def.planner_model.is_none());
    let plan_json = serde_json::to_string(&plan_def).unwrap();
    assert_eq!(plan_json, "{\"auto_switch\":true}", "None 字段全部跳过序列化");
}

#[test]
fn model_profile_defaults_skip_none_and_roundtrip() {
    let def = ModelProfile::default();
    assert_eq!(def.id, "");
    assert_eq!(def.description, "");
    assert!(def.default_model.is_none() && def.plan.is_none() && def.updated_at.is_none());
    let empty_json = serde_json::to_string(&def).unwrap();
    assert_eq!(empty_json, "{\"id\":\"\",\"name\":\"\"}", "空 description 与 None 字段不序列化");

    let full = ModelProfile {
        id: "strong".into(),
        name: "强力架构".into(),
        description: "规划用强模型".into(),
        default_model: Some(ModelRef::new("anthropic", "claude-test")),
        reasoning_effort: Some(ReasoningEffort::High),
        plan: Some(PlanModeConfig {
            auto_switch: true,
            planner_model: Some(ModelRef::new("anthropic", "opus")),
            planner_effort: Some(ReasoningEffort::Max),
            executor_model: Some(ModelRef::new("openai", "gpt")),
            executor_effort: Some(ReasoningEffort::Low),
        }),
        routing_enabled: Some(true),
        privacy_enabled: Some(false),
        updated_at: Some(Utc.with_ymd_and_hms(2026, 12, 31, 12, 0, 0).unwrap()),
    };
    let json_text = serde_json::to_string(&full).unwrap();
    let back: ModelProfile = serde_json::from_str(&json_text).unwrap();
    assert_eq!(back, full);
}

#[test]
fn skill_digest_and_loaded_output_format() {
    let body = "第一行\n带 `代码` 与 unicode 🚀\n";
    let d_none = skill_body_digest(None, body);
    assert_eq!(d_none.len(), 64, "sha256 hex 长度 64");
    assert_eq!(d_none, skill_body_digest(Some(""), body), "base_dir None 与空串摘要相同");
    assert_ne!(skill_body_digest(Some("/skills/a"), body), skill_body_digest(Some("/skills/b"), body));
    assert_ne!(skill_body_digest(Some("/skills/a"), body), skill_body_digest(Some("/skills/a"), "other"));

    let with_dir = format_skill_loaded_output("my-skill", Some("/skills/a"), body);
    let expected_first = format!(
        "Skill `my-skill` loaded [body:{}]. Base directory for this skill: /skills/a",
        skill_body_digest(Some("/skills/a"), body)
    );
    assert_eq!(with_dir.split_once('\n').unwrap().0, expected_first);
    assert!(with_dir.ends_with(body));

    let no_dir = format_skill_loaded_output("my-skill", None, body);
    let expected_first_none = format!("Skill `my-skill` loaded [body:{d_none}].");
    assert_eq!(no_dir.split_once('\n').unwrap().0, expected_first_none);
    assert!(no_dir.ends_with(body));
    assert_ne!(with_dir, no_dir);
}

#[test]
fn sandbox_no_sandbox_passthrough_and_trait_object() {
    let spec = CommandSpec {
        program: "echo".into(),
        args: vec!["hello world".into(), "-n".into()],
        cwd: PathBuf::from("/tmp/work dir"),
        env: vec![("B".into(), "2".into()), ("A".into(), "1".into()), ("B".into(), "3".into())],
    };
    let policy = SandboxPolicy {
        mode: SandboxMode::ReadOnly,
        workspace: PathBuf::from("/tmp/work dir"),
        extra_writable: vec![PathBuf::from("/tmp/cache")],
        extra_protected: vec![PathBuf::from("/tmp/work dir/.git")],
        network: false,
    };
    let sb = NoSandbox;
    assert_eq!(sb.name(), "none");
    assert!(!sb.available());

    let dyn_sb: &dyn Sandbox = &sb;
    let wrapped = dyn_sb.wrap(spec.clone(), &policy);
    assert_eq!(wrapped.program, "echo");
    assert_eq!(wrapped.args, vec!["hello world", "-n"]);
    assert_eq!(wrapped.cwd, PathBuf::from("/tmp/work dir"));
    assert_eq!(wrapped.env, vec![("B".into(), "2".into()), ("A".into(), "1".into()), ("B".into(), "3".into())]);
    assert_eq!(policy.extra_protected.len(), 1);
}

#[test]
fn capability_verdict_serde_summary_rows_order_and_roundtrip() {
    for (v, s) in
        [(Verdict::Allow, "allow"), (Verdict::Ask, "ask"), (Verdict::Deny, "deny"), (Verdict::Depends, "depends")]
    {
        assert_eq!(serde_json::to_string(&v).unwrap(), format!("\"{s}\""));
        assert_eq!(serde_json::from_str::<Verdict>(&format!("\"{s}\"")).unwrap(), v);
        assert!(!v.label().is_empty());
    }
    assert_eq!(Verdict::merge([Verdict::Ask]), Verdict::Ask);
    assert_eq!(Verdict::merge([Verdict::Depends, Verdict::Depends]), Verdict::Depends);
    assert_eq!(Verdict::merge([Verdict::Allow, Verdict::Allow, Verdict::Deny]), Verdict::Depends);

    let summary = CapabilitySummary {
        read_scope: Capability::new(Verdict::Allow, "r"),
        write_scope: Capability::new(Verdict::Ask, "w"),
        command_isolation: Capability::new(Verdict::Deny, "c"),
        command_network: Capability::new(Verdict::Depends, "n"),
        web_fetch: Capability::new(Verdict::Ask, "f"),
        computer: Capability::new(Verdict::Deny, "pc"),
        recipient: RecipientSummary { label: "本地模型".into(), host: "127.0.0.1".into(), local: true },
        policy_revision: 42,
    };
    let rows = summary.rows();
    assert_eq!(rows.len(), 6);
    for (idx, cap) in [
        &summary.read_scope,
        &summary.write_scope,
        &summary.command_isolation,
        &summary.command_network,
        &summary.web_fetch,
        &summary.computer,
    ]
    .iter()
    .enumerate()
    {
        assert!(std::ptr::eq(rows[idx].1, *cap), "第 {idx} 行顺序或引用不符");
        assert!(!rows[idx].0.is_empty());
    }

    let rt: CapabilitySummary = serde_json::from_str(&serde_json::to_string(&summary).unwrap()).unwrap();
    assert_eq!(rt, summary);
    assert!(!RecipientSummary::default().local);
}

#[test]
fn lib_sha256_helpers_known_vectors_and_large_file() {
    assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    let digest = sha256_digest(b"abc");
    assert_eq!(digest.len(), 32);
    assert_eq!(digest.iter().map(|b| format!("{b:02x}")).collect::<String>(), sha256_hex(b"abc"));

    // 跨 64 KiB 缓冲区的文件摘要与整段 sha256_hex 一致；Drop 自动清理临时目录
    struct DirGuard(PathBuf);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = DirGuard(std::env::temp_dir().join(format!("djg-sha256-{}", djg_core::new_id())));
    std::fs::create_dir_all(&dir.0).unwrap();
    let mut bytes = vec![0u8; 64 * 1024 * 2 + 123];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (i % 251) as u8;
    }
    let file = dir.0.join("blob.bin");
    std::fs::write(&file, &bytes).unwrap();
    assert_eq!(sha256_file_hex(&file).unwrap(), sha256_hex(&bytes));
    assert!(sha256_file_hex(&dir.0.join("missing.bin")).is_err());
}

#[test]
fn prompt_breakdown_section_lookup_and_value_types() {
    let bd = PromptBreakdown {
        text: "hello".into(),
        sections: vec![
            SectionText { id: "base".into(), text: "hello".into(), parts: Vec::new() },
            SectionText { id: "empty".into(), text: String::new(), parts: Vec::new() },
        ],
    };
    assert_eq!(bd.section("base").map(|s| s.text.as_str()), Some("hello"));
    assert!(bd.section("empty").is_some());
    assert!(bd.section("nope").is_none());
    assert!(PromptBreakdown::default().section("base").is_none());

    let target = ContextTarget::Skill("rust".into());
    assert_eq!(target.clone(), ContextTarget::Skill("rust".into()));
    assert_ne!(target, ContextTarget::Skill("go".into()));
    assert_eq!(ContextTarget::GlobalInstructions, ContextTarget::GlobalInstructions);
    let issue = PartIssue::Unreadable("权限不足".into());
    assert_eq!(issue.clone(), PartIssue::Unreadable("权限不足".into()));
}

#[tokio::test]
async fn prompt_section_default_render_with_parts_with_context() {
    struct FixedSection(&'static str, Option<&'static str>);
    impl PromptSection for FixedSection {
        fn id(&self) -> &str {
            self.0
        }
        fn order(&self) -> i32 {
            10
        }
        fn render(&self, _: &PromptContext<'_>) -> Option<String> {
            self.1.map(str::to_string)
        }
    }

    // 默认 Harness 使用内存 MemoryStore，不写磁盘也不访问网络
    let harness = Harness::builder(tokio::runtime::Handle::current()).build();
    let session = harness.new_session(PathBuf::from("/tmp")).unwrap();
    let meta = session.meta();
    let model = ModelRef::new("test-provider", "test-model");
    let tools = vec!["read".to_string()];
    let cx = PromptContext {
        harness: &harness,
        meta: &meta,
        workspace: Path::new("/tmp"),
        tools: &tools,
        model: &model,
        model_label: "Test".into(),
    };

    let s = FixedSection("custom", Some("内容正文"));
    let (text, parts): (String, Vec<PromptPart>) = s.render_with_parts(&cx).unwrap();
    assert_eq!(text, "内容正文");
    assert!(parts.is_empty(), "默认 render_with_parts 不拆 parts");

    let none_s = FixedSection("empty", None);
    assert!(none_s.render_with_parts(&cx).is_none());
}
