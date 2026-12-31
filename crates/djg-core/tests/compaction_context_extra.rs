use std::path::{Path, PathBuf};
use std::sync::Arc;

use djg_core::compaction::{
    AdaptiveRetention, NOTHING_TO_COMPACT, RetentionPolicy, estimate_text_tokens, estimate_tokens,
};
use djg_core::context::{
    ContextBudget, ContextEntry, ContextGroup, ContextReport, ContextRules, Exclusion, ExclusionKind, MAX_PIN_TOKENS,
    PinRead, PinnedFile, normalize_pattern, pin_parts,
};
use djg_core::message::{Message, Part, ToolCall};
use djg_core::prompt::{ContextTarget, PartIssue, PromptPart};
use djg_core::settings::RuntimeSettings;
use djg_core::{ModelRef, new_id};
use serde_json::json;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("djg-core-{tag}-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn exclusion(pattern: &str, created_at: i64) -> Exclusion {
    Exclusion {
        id: format!("ex-{created_at}-{pattern}"),
        kind: ExclusionKind::Path,
        pattern: pattern.into(),
        created_at,
    }
}

#[test]
fn compaction_public_constant_and_token_estimation_components() {
    assert!(!NOTHING_TO_COMPACT.is_empty());
    assert_eq!(estimate_tokens(&[]), 0);
    // 纯文本消息：正文估算 + 4 token 消息开销
    assert_eq!(estimate_tokens(&[Message::user("abcd")]), estimate_text_tokens("abcd") + 4);

    // 内嵌图片固定 800，图片引用固定 100，与图片字节大小无关
    let img =
        Message::user_parts(vec![Part::Image { media_type: "image/png".into(), data: "QUJD".into(), name: None }]);
    assert_eq!(estimate_tokens(&[img]), 800 + 4);
    let img_ref = Message::tool_result_with_images(
        "c1",
        "",
        [djg_core::tool::ToolImage { file: "a.png".into(), media_type: "image/png".into(), width: 10, height: 10 }],
    );
    // 一条空文本 part（estimate_text_tokens("")）+ ImageRef 的 100，外加整条消息开销 4
    let text_part_cost = estimate_text_tokens("");
    assert_eq!(estimate_tokens(&[img_ref]), text_part_cost + 100 + 4);

    // reasoning 与 tool_calls 增量：工具名 "bash"(2) + JSON {"a":1}(2) = 4
    let mut m = Message::user("hi");
    let base = estimate_tokens(&[m.clone()]);
    m.reasoning = Some("abcd".into());
    assert_eq!(estimate_tokens(&[m.clone()]), base + estimate_text_tokens("abcd"));
    m.tool_calls.push(ToolCall { id: "1".into(), name: "bash".into(), arguments: json!({"a": 1}) });
    assert_eq!(estimate_tokens(&[m]), base + estimate_text_tokens("abcd") + 4);

    // provider_data.native_compaction 参与 max：大则覆盖普通 parts 估算，小则保持原估算
    let mut small_native = Message::user("abcd");
    small_native.provider_data = Some(json!({"native_compaction": 1}));
    assert_eq!(estimate_tokens(&[small_native]), estimate_text_tokens("abcd") + 4);

    let big_value = json!({"data": "z".repeat(4_000)});
    let mut big_native = Message::user("abcd");
    big_native.provider_data = Some(json!({"native_compaction": big_value.clone()}));
    let expected_native = estimate_text_tokens(&big_value.to_string());
    assert_eq!(estimate_tokens(&[big_native]), expected_native);

    // ASCII 与中日韩、emoji 混合的比例符合文档公式（按 UTF-8 首字节计非 ASCII 字符）
    let mixed = "abcd中文🚀efgh";
    assert_eq!(estimate_text_tokens(mixed), 8 / 4 + 3 * 7 / 10 + 1);
}

#[test]
fn adaptive_retention_policy_formula_and_gates() {
    let budget =
        ContextBudget { nominal: 200_000, window: 180_000, reserve: 16_000, safety_margin: 4_000, budget: 180_000 };
    // input_capacity = 180000 - 16000 - 4000 = 160000
    assert_eq!(budget.input_capacity(), 160_000);
    let policy = AdaptiveRetention;
    let settings = RuntimeSettings::default();

    // capacity=160000：summary = min(160000*8/100=12800, 4096) = 4096；growth 下限 capacity/10 = 16000
    let keep = policy.keep_tokens(&settings, budget, 5_000, 10_000).unwrap();
    assert_eq!(keep, 180_000 - 16_000 - 10_000 - 4_096);

    // growth 超过 capacity/10 时按 growth 扣
    let keep_big_growth = policy.keep_tokens(&settings, budget, 50_000, 10_000).unwrap();
    assert_eq!(keep_big_growth, 180_000 - 50_000 - 10_000 - 4_096);

    // compaction_max_tokens 比 4096 小时用它；Some(0) 时为 0
    let mut s_small_summary = settings.clone();
    s_small_summary.compaction_max_tokens = Some(1_000);
    assert_eq!(policy.keep_tokens(&s_small_summary, budget, 0, 0), Some(180_000 - 16_000 - 1_000));
    let mut s_zero_summary = settings.clone();
    s_zero_summary.compaction_max_tokens = Some(0);
    assert_eq!(policy.keep_tokens(&s_zero_summary, budget, 0, 0), Some(180_000 - 16_000));

    // 扣减溢出饱和到 0 不 panic
    assert_eq!(policy.keep_tokens(&settings, budget, u64::MAX, u64::MAX), Some(0));

    // 用户改了 keep_recent_steps 或关了 adaptive_compaction 则不接管
    let mut custom_steps = settings.clone();
    custom_steps.keep_recent_steps += 1;
    assert!(policy.keep_tokens(&custom_steps, budget, 0, 0).is_none());
    let mut off = settings;
    off.adaptive_compaction = false;
    assert!(policy.keep_tokens(&off, budget, 0, 0).is_none());

    // 以 dyn Trait 调用验证对象安全
    let boxed: Box<dyn RetentionPolicy> = Box::new(AdaptiveRetention);
    assert!(boxed.keep_tokens(&RuntimeSettings::default(), budget, 0, 0).is_some());
}

#[test]
fn context_budget_and_report_helpers_boundaries() {
    let mut budget = ContextBudget { nominal: 100, window: 100, reserve: 120, safety_margin: 10, budget: 90 };
    assert_eq!(budget.input_capacity(), 0, "预留与余量超过窗口时饱和为 0");
    budget.reserve = 20;
    budget.safety_margin = 10;
    assert_eq!(budget.input_capacity(), 70);

    let rules = Arc::new(ContextRules::empty(Path::new("/tmp")));
    let mut report = ContextReport {
        model: ModelRef::new("p", "m"),
        budget: ContextBudget { nominal: 100, window: 100, reserve: 10, safety_margin: 10, budget: 80 },
        growth: 5,
        auto_compact: true,
        has_compaction: false,
        entries: vec![ContextEntry {
            group: ContextGroup::Base,
            label: "base".into(),
            tokens: 60,
            target: None,
            issue: None,
        }],
        system_tokens: 50,
        tools_tokens: 20,
        history_tokens: 30,
        history_messages: 4,
        measured: Some(100),
        masked_results: 0,
        summary_exposed: false,
        rules,
    };
    assert_eq!(report.fixed_tokens(), 70);
    assert_eq!(report.estimated_total(), 100);
    assert_eq!(report.budget.input_capacity(), 80);
    assert!(!report.fixed_overflow(), "fixed 70 <= capacity 80 不溢出");
    report.budget.window = 90; // input_capacity = 70，fixed_tokens = 70 刚好等于不算溢出（严格大于）
    assert_eq!(report.budget.input_capacity(), 70);
    assert!(!report.fixed_overflow());
    report.budget.window = 89; // capacity 69 < fixed 70 -> 溢出
    assert!(report.fixed_overflow());

    assert!(!report.needs_clean_session());
    report.masked_results = 1;
    assert!(report.needs_clean_session());
    report.masked_results = 0;
    report.summary_exposed = true;
    assert!(report.needs_clean_session());
}

#[test]
fn normalize_pattern_extra_paths_globs_and_root_prefix() {
    let tmp = TempDir::new("norm");
    std::fs::create_dir_all(tmp.path().join("docs/sub")).unwrap();
    std::fs::write(tmp.path().join("docs/sub/a.txt"), b"hi").unwrap();
    let roots = [tmp.path().to_path_buf()];

    assert_eq!(normalize_pattern(&roots, "./secrets").unwrap(), "/secrets");
    assert_eq!(normalize_pattern(&roots, "docs\\private").unwrap(), "docs/private");
    assert_eq!(normalize_pattern(&roots, "docs//private/").unwrap(), "docs/private/");
    assert_eq!(normalize_pattern(&roots, "  *.pem  ").unwrap(), "*.pem");

    let abs = tmp.path().join("docs/sub/a.txt");
    assert_eq!(normalize_pattern(&roots, abs.to_str().unwrap()).unwrap(), "/docs/sub/a.txt");

    for bad in [
        "",
        "   ",
        "*",
        "**",
        ".",
        "..",
        "/",
        "./",
        "a/../b",
        "../a",
        "C:\\work\\x",
        "a/[b",
        tmp.path().to_str().unwrap(),
    ] {
        assert!(normalize_pattern(&roots, bad).is_err(), "{bad:?} 应被拒绝");
    }
    // 项目根目录外的绝对路径拒绝（Unix 用 /etc，Windows 用盘符系统目录，均不在 tmp 项目里）
    #[cfg(unix)]
    let outside = Path::new("/etc");
    #[cfg(windows)]
    let outside = Path::new(r"C:\Windows\System32");
    assert!(normalize_pattern(&roots, outside.to_str().unwrap()).is_err());
}

#[test]
fn context_rules_extra_methods_and_relative_display() {
    let tmp = TempDir::new("rules");
    std::fs::create_dir_all(tmp.path().join("skills")).unwrap();
    std::fs::create_dir_all(tmp.path().join("secret")).unwrap();
    let skill_path = tmp.path().join("secret/SKILL.md");
    std::fs::write(&skill_path, "body").unwrap();

    let mut rules_ex = vec![exclusion("secret", 100), exclusion("*.pem", 300), exclusion("private", 200)];
    rules_ex.push(Exclusion {
        id: "sk1".into(),
        kind: ExclusionKind::Skill,
        pattern: "AlphaSkill".into(),
        created_at: 999,
    });
    rules_ex.push(Exclusion {
        id: "g1".into(),
        kind: ExclusionKind::GlobalInstructions,
        pattern: String::new(),
        created_at: 888,
    });
    let rules = ContextRules::new(tmp.path(), Vec::new(), rules_ex).unwrap();

    assert!(!rules.is_empty());
    assert!(rules.has_path_rules());
    assert_eq!(rules.newest_path_rule_at(), Some(300), "只统计路径规则的最新时间，忽略技能和全局指令规则");
    assert!(rules.skill_excluded("AlphaSkill"));
    assert!(!rules.skill_excluded("alphaskill"), "技能排除按名字精确匹配");
    assert!(rules.global_instructions_excluded());
    assert!(rules.skill_blocked("AlphaSkill", &tmp.path().join("other/SKILL.md")), "按名字排除");
    assert!(rules.skill_blocked("OtherSkill", &skill_path), "技能文件路径在排除目录里");
    assert!(!rules.skill_blocked("OtherSkill", &tmp.path().join("ok/SKILL.md")));

    // 只有技能规则时 is_empty 为 false、has_path_rules 为 false、newest_path_rule_at 为 None
    let only_skill = ContextRules::new(
        tmp.path(),
        Vec::new(),
        vec![Exclusion { id: "s".into(), kind: ExclusionKind::Skill, pattern: "a".into(), created_at: 1 }],
    )
    .unwrap();
    assert!(!only_skill.is_empty());
    assert!(!only_skill.has_path_rules());
    assert_eq!(only_skill.newest_path_rule_at(), None);

    // relative_display：根内绝对/相对路径都变相对斜杠路径，根外保持原样
    let inside = tmp.path().join("skills/SKILL.md");
    assert_eq!(rules.relative_display(&inside), "skills/SKILL.md");
    assert_eq!(rules.relative_display(Path::new("skills/SKILL.md")), "skills/SKILL.md");
    assert_eq!(rules.relative_display(Path::new("/nonexistent-outside/x.txt")), "/nonexistent-outside/x.txt");
}

#[test]
fn pinned_file_label_expiry_and_read_selection_edges() {
    let tmp = TempDir::new("pinread");
    std::fs::write(tmp.path().join("a.txt"), "第一行\n第二行\n第三行\n第四行\n").unwrap();

    let pin = PinnedFile::create(tmp.path(), "a.txt", Some(2), Some(3), Some(500)).unwrap();
    assert_eq!(pin.label(), "a.txt:2-3");
    assert_eq!(pin.path, "a.txt");
    assert!(!pin.expired(499));
    assert!(pin.expired(500), "expires_at == now 即过期");

    match pin.read(tmp.path()) {
        PinRead::Ready { text, first_line, truncated, .. } => {
            assert_eq!(text, "第二行\n第三行");
            assert_eq!(first_line, 2);
            assert!(!truncated);
        }
        other => panic!("期望读到区段，实际 {other:?}"),
    }

    // 结束行超过文件长度时按文件末尾算
    let tail = PinnedFile::create(tmp.path(), "a.txt", Some(3), Some(99), None).unwrap();
    assert!(matches!(tail.read(tmp.path()), PinRead::Ready { text, .. } if text == "第三行\n第四行"));

    // 起始行超出文件行数时不可读；只有起始没有结束时 create 拒绝
    assert!(PinnedFile::create(tmp.path(), "a.txt", Some(10), Some(12), None).is_err());
    let mut beyond = pin.clone();
    beyond.start_line = Some(10);
    beyond.end_line = Some(12);
    assert!(matches!(beyond.read(tmp.path()), PinRead::Unreadable(_)));
    assert!(PinnedFile::create(tmp.path(), "a.txt", Some(3), Some(2), None).is_err());
    assert!(PinnedFile::create(tmp.path(), "目录不存在/x.txt", None, None, None).is_err());
    assert!(!PinnedFile::create(tmp.path(), " ", None, None, None).unwrap_err().is_empty());

    let no_range = PinnedFile::create(tmp.path(), "a.txt", None, None, None).unwrap();
    assert_eq!(no_range.label(), "a.txt");
}

#[test]
fn pin_parts_covers_ready_changed_expired_excluded_missing_unreadable() {
    let tmp = TempDir::new("pinparts");
    std::fs::write(tmp.path().join("good.txt"), "alpha\nbeta\ngamma\n").unwrap();
    std::fs::write(tmp.path().join("changed.txt"), "old content\n").unwrap();
    std::fs::write(tmp.path().join("secret.txt"), "secret body\n").unwrap();
    std::fs::write(tmp.path().join("bad.bin"), [0xff, 0xfe, 0x00]).unwrap();

    let mut changed = PinnedFile::create(tmp.path(), "changed.txt", None, None, None).unwrap();
    std::fs::write(tmp.path().join("changed.txt"), "new content\n").unwrap();
    // 确认改动确实改变摘要
    assert_ne!(djg_core::sha256_hex(b"new content"), changed.digest);
    changed.pinned_at = 1;

    let good = PinnedFile::create(tmp.path(), "good.txt", Some(1), Some(2), None).unwrap();
    let expired = PinnedFile::create(tmp.path(), "good.txt", None, None, Some(1)).unwrap();
    let secret_pin = PinnedFile::create(tmp.path(), "secret.txt", None, None, None).unwrap();
    let missing = PinnedFile {
        id: "missing-id".into(),
        path: "missing.txt".into(),
        start_line: None,
        end_line: None,
        digest: "d".into(),
        pinned_at: 0,
        expires_at: None,
    };
    let unreadable = PinnedFile {
        id: "unreadable-id".into(),
        path: "bad.bin".into(),
        start_line: None,
        end_line: None,
        digest: "d".into(),
        pinned_at: 0,
        expires_at: None,
    };

    let pins = vec![good.clone(), changed.clone(), expired, secret_pin, missing, unreadable];
    let rules = ContextRules::new(tmp.path(), pins, vec![exclusion("secret.txt", 10)]).unwrap();
    let parts: Vec<PromptPart> = pin_parts(&rules);
    assert_eq!(parts.len(), 6);

    assert_eq!(parts[0].issue, None);
    assert!(parts[0].text.contains("<pinned-file>") && parts[0].text.contains("alpha"));
    assert_eq!(parts[0].label, "good.txt:1-2");
    assert_eq!(parts[0].target, Some(ContextTarget::Pin(good.id.clone())));

    assert_eq!(parts[1].issue, Some(PartIssue::Changed));
    assert!(parts[1].text.contains("new content"));

    assert_eq!(parts[2].issue, Some(PartIssue::Expired));
    assert!(parts[2].text.is_empty());

    assert_eq!(parts[3].issue, Some(PartIssue::Excluded));
    assert!(parts[3].text.is_empty() && !parts[3].text.contains("secret body"));

    assert_eq!(parts[4].issue, Some(PartIssue::Missing));
    assert!(parts[4].text.is_empty());

    assert!(matches!(parts[5].issue, Some(PartIssue::Unreadable(_))));
    assert!(parts[5].text.is_empty());

    // 空文本区段（例如空文件）返回空 text 且 issue 为 None
    std::fs::write(tmp.path().join("empty.txt"), "").unwrap();
    let empty_pin = PinnedFile {
        id: "e".into(),
        path: "empty.txt".into(),
        start_line: None,
        end_line: None,
        digest: djg_core::sha256_hex(b""),
        pinned_at: 0,
        expires_at: None,
    };
    let rules2 = ContextRules::new(tmp.path(), vec![empty_pin], Vec::new()).unwrap();
    let parts2 = pin_parts(&rules2);
    assert_eq!(parts2.len(), 1);
    assert_eq!(parts2[0].text, "");
    assert_eq!(parts2[0].issue, None);

    assert_eq!(MAX_PIN_TOKENS, 12_000);
}
