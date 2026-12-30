use std::path::Path;

use djg_core::memory::{
    MAX_MEMORY_CHARS, MEMORY_TOKEN_BUDGET, Memory, MemoryKind, MemoryMode, MemoryOrigin, MemoryState, ProjectMemory,
    clean_memory_text, explicit_preference, memory_prompt, memory_states,
};
use djg_core::prompt::{ContextTarget, PartIssue};
use djg_core::template::{
    Bindings, Code, OutputField, ParamType, Parameter, Problem, SCHEMA_VERSION, Step, TemplateRef, WorkflowTemplate,
};
use djg_core::{Part, ProviderConfig};
use serde_json::json;

fn memory(id: &str, kind: MemoryKind, text: &str, created_at: i64) -> Memory {
    Memory {
        id: id.into(),
        kind,
        text: text.into(),
        revision: 1,
        preferred: false,
        enabled: true,
        origin: None,
        created_at,
        updated_at: created_at,
        expires_at: None,
    }
}

fn provider() -> ProviderConfig {
    serde_json::from_value(json!({
        "id": "p1", "name": "本地", "protocol": "openai-chat", "base_url": "http://127.0.0.1:1"
    }))
    .unwrap()
}

#[test]
fn memory_mode_serde_proposes_labels_and_default() {
    assert_eq!(MemoryMode::default(), MemoryMode::Suggest);
    assert!(!MemoryMode::Off.proposes());
    assert!(!MemoryMode::ReadOnly.proposes());
    assert!(MemoryMode::Suggest.proposes());
    assert!(MemoryMode::Explicit.proposes());
    assert!(MemoryMode::AutoSaveExplicit.proposes());

    for (mode, s) in [
        (MemoryMode::Off, "off"),
        (MemoryMode::ReadOnly, "read_only"),
        (MemoryMode::Suggest, "suggest"),
        (MemoryMode::Explicit, "explicit"),
        (MemoryMode::AutoSaveExplicit, "auto_save_explicit"),
    ] {
        assert_eq!(serde_json::to_string(&mode).unwrap(), format!("\"{s}\""));
        let back: MemoryMode = serde_json::from_str(&format!("\"{s}\"")).unwrap();
        assert_eq!(back, mode);
        assert!(!mode.label().is_empty());
    }
}

#[test]
fn explicit_preference_recognizes_supported_prefixes_and_rejects_unsafe_input() {
    let cases = [
        ("remember: use pnpm", "use pnpm"),
        ("REMEMBER: Small commits", "Small commits"),
        ("remember this: 保持简洁", "保持简洁"),
        ("请记住：提交前跑测试", "提交前跑测试"),
        ("  记住：中文  回复  ", "中文 回复"),
    ];
    for (input, want) in cases {
        let parts = [Part::text(input)];
        assert_eq!(explicit_preference(&parts).as_deref(), Some(want), "{input}");
    }

    let bad: Vec<String> = vec![
        "记住：第一行\n第二行".into(),
        "remember: https://example.com/page".into(),
        "remember: use `cargo test`".into(),
        "记住：".into(),
        "请记住：   ".into(),
        "记住:半角冒号不匹配中文前缀".into(),
        "remember no colon".into(),
        format!("记住：sk-{}", "abcdefghijklmnopqrstuvwxyz0123"),
    ];
    for input in &bad {
        assert_eq!(explicit_preference(&[Part::text(input.as_str())]), None, "{input} 不应提取");
    }
    assert_eq!(explicit_preference(&[]), None);
    assert_eq!(explicit_preference(&[Part::text("记住：a"), Part::text("b")]), None);
    assert_eq!(
        explicit_preference(&[Part::Image { media_type: "image/png".into(), data: "AAAA".into(), name: None }]),
        None
    );
}

#[test]
fn clean_memory_text_secret_boundaries_and_allowed_values() {
    // 前缀后长度不足不算密钥；够长度算
    assert!(clean_memory_text(&format!("sk-{}", "a".repeat(15))).is_ok());
    assert!(clean_memory_text(&format!("sk-{}", "a".repeat(16))).is_err());
    assert!(clean_memory_text(&format!("glpat-{}", "b".repeat(12))).is_err());
    assert!(clean_memory_text(&format!("xoxb-{}", "c".repeat(9))).is_ok());
    assert!(clean_memory_text(&format!("AIza{}", "d".repeat(30))).is_err());

    // 关键词后接值的长度与数字条件
    assert!(clean_memory_text("password: abcdefgh").is_ok(), "8 个纯字母且无数字不拦");
    assert!(clean_memory_text("password: abcdefghijkl").is_err(), "12 个字符以上即使无数字也拦");
    assert!(clean_memory_text("password: 12345678").is_err());
    assert!(clean_memory_text("password: hunter2").is_ok(), "7 个字符长度不够");
    assert!(clean_memory_text("口令：abcd1234").is_err());
    assert!(clean_memory_text("token = \"abcdefgh12345678\", next").is_err());

    // 长随机串：40/64 位纯十六进制（提交号、SHA-256）与 UUID 放行；48 位混合十六进制拦截；纯数字放行
    assert!(clean_memory_text(&"a1b2".repeat(10)).is_ok(), "40 位 hex 放行");
    assert!(clean_memory_text(&"a1b2".repeat(16)).is_ok(), "64 位 hex 放行");
    assert!(clean_memory_text(&"a1".repeat(24)).is_err(), "48 位带字母数字 hex 拦截");
    assert!(clean_memory_text(&"1".repeat(32)).is_ok(), "32 位纯数字没有字母放行");
    assert!(clean_memory_text("ID: 123E4567-E89B-12D3-A456-426614174000").is_ok(), "大写 UUID 放行");

    // 网址：有 user:pass@ 拦截，只有 user@ 放行
    assert!(clean_memory_text("https://user@example.com/path").is_ok());
    assert!(clean_memory_text("redis://:pwd12345@localhost:6379").is_err());
    assert!(clean_memory_text("PRIVATE KEY 这几个字出现也拦").is_err());
    assert_eq!(MAX_MEMORY_CHARS, 300);
}

#[test]
fn memory_kind_label_line_expiry_tokens_and_unicode_label_truncation() {
    let mut m = memory("m1", MemoryKind::Decision, "这是一个决定", 10);
    assert_eq!(m.line(), "- [decision] 这是一个决定");
    assert_eq!(m.label(), "[决定] 这是一个决定");
    assert!(!m.expired(i64::MAX));
    m.expires_at = Some(100);
    assert!(m.expired(100) && m.expired(101) && !m.expired(99));
    assert_eq!(m.tokens(), djg_core::compaction::estimate_text_tokens(&m.line()) + 1);

    let long_cjk = "记".repeat(30);
    m.text = long_cjk;
    assert_eq!(m.label(), format!("[决定] {}…", "记".repeat(24)), "按字符数截断而非字节数");
    assert!(!m.label().contains(&"记".repeat(25)));

    for kind in MemoryKind::ALL {
        assert!(!kind.label().is_empty());
    }
}

#[test]
fn memory_states_preferred_priority_tie_break_and_greedy_backfill() {
    // preferred 优先于 updated_at：4 条较老 preferred 全部保留，超预算时丢掉非 preferred 中 updated_at 最小的一条
    let mut mems: Vec<Memory> = Vec::new();
    for i in 0..4 {
        mems.push(memory(&format!("p{i}"), MemoryKind::Fact, &"字".repeat(150), i));
        mems[i as usize].preferred = true;
        mems[i as usize].updated_at = i;
    }
    for i in 0..15 {
        let mut m = memory(&format!("n{i:02}"), MemoryKind::Fact, &"字".repeat(150), 100 + i);
        m.updated_at = 100 + i;
        mems.push(m);
    }
    let states = memory_states(&mems, 0);
    for state in states.iter().take(4) {
        assert_eq!(*state, MemoryState::Sent, "preferred 优先保留");
    }
    let over: Vec<usize> =
        states.iter().enumerate().filter(|(_, s)| **s == MemoryState::OverLimit).map(|(i, _)| i).collect();
    assert_eq!(over, vec![4], "非 preferred 中 updated_at 最小（100）的那条被挤掉");
    assert!(
        mems.iter().zip(&states).filter(|(_, s)| **s == MemoryState::Sent).map(|(m, _)| m.tokens()).sum::<u64>()
            <= MEMORY_TOKEN_BUDGET
    );

    // updated_at 与 created_at 相同时按 id 字典序升序优先：剩余预算只够一条候选时，id="a" 赢过 id="b"
    let unit = memory("u", MemoryKind::Fact, &"字".repeat(150), 50).tokens();
    let mut cand_a = memory("a", MemoryKind::Fact, &"ab".repeat(10), 50);
    cand_a.updated_at = 50;
    let cand_tokens = cand_a.tokens();
    let base_used = 17 * unit;
    let medium = (0..=1_000u32)
        .find_map(|n| {
            let m = memory("mid", MemoryKind::Fact, &"a".repeat(n as usize), 60);
            let used = base_used + m.tokens();
            let rem = MEMORY_TOKEN_BUDGET.saturating_sub(used);
            (m.tokens() < 1_000 && (cand_tokens..2 * cand_tokens).contains(&rem)).then_some(m)
        })
        .expect("应能找到凑出恰好剩余一条候选空间的填充项");
    let mut cand_b = memory("b", MemoryKind::Fact, &"ab".repeat(10), 50);
    cand_b.updated_at = 50;
    let mut tie_mems = Vec::new();
    for i in 0..17 {
        tie_mems.push(memory(&format!("fill{i:02}"), MemoryKind::Fact, &"字".repeat(150), 100 + i));
    }
    tie_mems.push(medium);
    tie_mems.push(cand_b);
    tie_mems.push(cand_a);
    let tie_states = memory_states(&tie_mems, 0);
    assert_eq!(tie_states[tie_mems.len() - 1], MemoryState::Sent, "同分按 id 升序先挑 a");
    assert_eq!(tie_states[tie_mems.len() - 2], MemoryState::OverLimit, "剩余额度只够一条，b 落选");
}

#[test]
fn memory_states_exact_greedy_backfill_with_tiny_last_item() {
    // 每条 150 字记忆 tokens = m.tokens()，计算预算能装下几条同规格记忆
    let unit = memory("u", MemoryKind::Fact, &"字".repeat(150), 100).tokens();
    let fit_u64 = MEMORY_TOKEN_BUDGET / unit;
    let fit = fit_u64 as usize;
    assert!(fit >= 2 && fit_u64 * unit + unit > MEMORY_TOKEN_BUDGET);

    // 造 fit 条满规格（updated_at 100..），再塞 1 条满规格（排在它们后面、tiny 前面）+ 1 条 tiny（排最末）
    let mut mems: Vec<Memory> =
        (0..fit).map(|i| memory(&format!("big{i:02}"), MemoryKind::Fact, &"字".repeat(150), 500 - i as i64)).collect();
    let mut big_extra = memory("extra_big", MemoryKind::Fact, &"字".repeat(150), 10);
    big_extra.updated_at = 10;
    mems.push(big_extra);
    let mut tiny = memory("tiny", MemoryKind::Fact, "ab", 1);
    tiny.updated_at = 1;
    mems.push(tiny);

    let tiny_tokens = mems.last().unwrap().tokens();
    assert!((fit as u64) * unit + tiny_tokens <= MEMORY_TOKEN_BUDGET, "剩余空间足够放下 tiny");

    let states = memory_states(&mems, 0);
    for s in &states[..fit] {
        assert_eq!(*s, MemoryState::Sent);
    }
    assert_eq!(states[fit], MemoryState::OverLimit, "第 fit+1 条大记忆放不下");
    assert_eq!(states[fit + 1], MemoryState::Sent, "更小的低优先记忆回填剩余预算");

    // 发送顺序仍按 created_at 升序（先记的在前）
    let mut m1 = memory("b", MemoryKind::Fact, "较早记", 10);
    let mut m2 = memory("a", MemoryKind::Fact, "较晚记但 id 小", 20);
    m1.created_at = 10;
    m2.created_at = 20;
    let (text, parts) = memory_prompt(&[m2.clone(), m1.clone()], 0);
    assert!(text.find("较早记").unwrap() < text.find("较晚记但 id 小").unwrap());
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].issue, None);
    assert_eq!(parts[0].target, Some(ContextTarget::Memory("b".into())));
    let _ = PartIssue::OverLimit;
}

struct MinimalMemorySource;

impl ProjectMemory for MinimalMemorySource {
    fn memories(&self, _workspace: &Path) -> Result<Vec<Memory>, String> {
        Ok(Vec::new())
    }
    fn propose(
        &self,
        _workspace: &Path,
        _kind: MemoryKind,
        _text: &str,
        _origin: Option<MemoryOrigin>,
    ) -> Result<Option<djg_core::MemoryDraft>, String> {
        Ok(None)
    }
}

#[test]
fn project_memory_trait_default_methods() {
    let src = MinimalMemorySource;
    let p = provider();
    assert!(src.applies(Path::new("/tmp/proj")));
    assert_eq!(src.project_id(Path::new("/tmp/proj")), Ok(None));
    assert_eq!(src.mode(Path::new("/tmp/proj")), MemoryMode::Suggest);
    assert!(src.permits_recipient(Path::new("/tmp/proj"), &p));
    assert!(src.global_preferences(None, &p).is_empty());
    assert_eq!(src.save_explicit(Path::new("/tmp/proj"), MemoryKind::Fact, "abc", None), Ok(false));
}

// ---------------------------------------------------------------- 模板额外测试

fn param(id: &str, kind: ParamType) -> Parameter {
    Parameter { id: id.into(), label: id.into(), kind, required: true, default: None, options: vec![], max_chars: None }
}

fn base_template() -> WorkflowTemplate {
    WorkflowTemplate {
        template_id: "daily".into(),
        schema_version: SCHEMA_VERSION,
        revision: 3,
        name: "每日检查".into(),
        description: String::new(),
        parameters: vec![param("project", ParamType::Project)],
        steps: vec![
            Step::Check {
                step_id: "scan".into(),
                project: "project".into(),
                prompt: "检查 {project}".into(),
                token_budget: None,
            },
            Step::Summary { step_id: "report".into(), inputs: vec!["scan".into()] },
        ],
        output_fields: vec![],
    }
}

#[test]
fn template_labels_refs_display_and_helpers() {
    let t = base_template();
    assert_eq!(t.reference(), TemplateRef { id: "daily".into(), name: "每日检查".into(), revision: 3 });
    assert!(t.reference().label().contains("每日检查"));
    assert!(t.parameter("project").is_some());
    assert!(t.parameter("missing").is_none());
    assert_eq!(t.checks().count(), 1);
    assert_eq!(t.checks().next().unwrap().0, "scan");
    assert_eq!(t.confirm_message(), None);

    assert_eq!(t.steps[0].id(), "scan");
    assert_eq!(t.steps[1].id(), "report");
    assert_eq!(t.steps[0].kind_label(), "检查");
    assert_eq!(t.steps[1].kind_label(), "汇总");
    let confirm = Step::Confirm { step_id: "ack".into(), after: "report".into(), message: "ok?".into() };
    assert_eq!(confirm.id(), "ack");
    assert_eq!(confirm.kind_label(), "人工确认");

    for f in [OutputField::Summary, OutputField::Duration, OutputField::Commands] {
        assert!(!f.label().is_empty());
        let s = serde_json::to_string(&f).unwrap();
        let back: OutputField = serde_json::from_str(&s).unwrap();
        assert_eq!(back, f);
    }
    for pt in [ParamType::Project, ParamType::Choice, ParamType::Date, ParamType::Text] {
        assert!(!pt.label().is_empty());
    }

    let mut p = param("note", ParamType::Text);
    assert_eq!(p.text_limit(), 100);
    p.max_chars = Some(30);
    assert_eq!(p.text_limit(), 30);

    let with_at = Problem { at: "steps[0]".into(), code: Code::Invalid, what: "写错了".into() };
    let disp = with_at.to_string();
    assert!(disp.starts_with("steps[0]") && disp.contains("写错了") && disp.len() > "steps[0]写错了".len());
    let no_at = Problem { at: String::new(), code: Code::Invalid, what: "整体错误".into() };
    assert_eq!(no_at.to_string(), "整体错误");
}

#[test]
fn template_parameter_and_template_serde_defaults_and_unknown_fields() {
    let p: Parameter = serde_json::from_value(json!({"id": "p", "label": "项目", "type": "project"})).unwrap();
    assert_eq!(p.kind, ParamType::Project);
    assert!(p.required, "required 缺省默认 true");
    assert_eq!(p.text_limit(), 100);

    let val: serde_json::Value = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
    assert_eq!(val["type"], json!("project"), "kind 字段序列化为 type");
    assert!(val.get("kind").is_none());
    assert!(val.get("default").is_none() && val.get("options").is_none() && val.get("max_chars").is_none());

    // 未知字段拒绝（Parameter 与 WorkflowTemplate 与 Step 都有 deny_unknown_fields）
    assert!(serde_json::from_value::<Parameter>(json!({"id":"p","label":"p","type":"text","bogus":1})).is_err());
    let mut t_json: serde_json::Value = serde_json::from_str(&base_template().to_json()).unwrap();
    assert!(t_json.get("description").is_some());
    t_json["steps"][0]["command"] = json!("rm -rf");
    let errs = WorkflowTemplate::from_json(&t_json.to_string()).unwrap_err();
    assert_eq!(errs[0].code, Code::Privileged);

    // from_json 的 schema_version 分支：缺失 -> Missing，字符串类型 -> Format，0 -> Version
    let mut missing_v = serde_json::to_value(base_template()).unwrap();
    missing_v.as_object_mut().unwrap().remove("schema_version");
    assert_eq!(WorkflowTemplate::from_json(&missing_v.to_string()).unwrap_err()[0].code, Code::Missing);

    let mut str_v = serde_json::to_value(base_template()).unwrap();
    str_v["schema_version"] = json!("1");
    assert_eq!(WorkflowTemplate::from_json(&str_v.to_string()).unwrap_err()[0].code, Code::Format);

    let mut zero_v = serde_json::to_value(base_template()).unwrap();
    zero_v["schema_version"] = json!(0);
    assert_eq!(WorkflowTemplate::from_json(&zero_v.to_string()).unwrap_err()[0].code, Code::Version);
}

#[test]
fn template_same_content_output_dup_local_paths_and_literal_brace_rendering() {
    let mut a = base_template();
    a.output_fields = vec![OutputField::Summary, OutputField::Summary];
    assert!(a.check().iter().any(|p| p.at == "output_fields[1]" && p.code == Code::Duplicate));
    a.output_fields = vec![OutputField::Duration, OutputField::Commands];

    let mut b = a.clone();
    b.revision = 99;
    assert!(a.same_content(&b));
    b.name = "另一个名字".into();
    assert!(!a.same_content(&b));

    // 本机路径更多变体：C:/ 正斜杠、~\\、/opt 精确根目录、大小写混合 /Users
    for text in ["看 C:/work/app", r"看 ~\work\app", "看 /opt", "看 /Users/dev/code", "看 /srv/internal/app"] {
        let mut t = base_template();
        t.description = text.to_string();
        assert!(t.check().iter().any(|p| p.at == "description" && p.code == Code::Local), "{text} 应识别为本机路径");
    }
    // /a 单段斜杠命令、网址、相对路径不算
    let mut ok_t = base_template();
    ok_t.description = "运行 /help 并参考 https://example.com/a/b 或 src/main.rs".to_string();
    assert!(ok_t.check().is_empty(), "{:?}", ok_t.check());

    // 文本字数上限 max_chars 生效
    let mut t = base_template();
    t.parameters.push(Parameter { required: false, max_chars: Some(5), ..param("note", ParamType::Text) });
    t.steps[0] = Step::Check {
        step_id: "scan".into(),
        project: "project".into(),
        prompt: "{project} {note}".into(),
        token_budget: None,
    };
    assert!(t.check().is_empty());
    let b = |v: &str| -> Bindings {
        [("project".into(), "/work/mydir/".to_string()), ("note".into(), v.to_string())].into_iter().collect()
    };
    assert!(t.expand(&b("123456")).is_err(), "超过 max_chars=5 拒绝");
    let plan = t.expand(&b("12345")).unwrap();
    assert_eq!(plan.checks[0].project_name, "mydir", "文件夹路径末尾斜杠不影响显示名");
    assert_eq!(plan.checks[0].project, "/work/mydir/");

    // {{{project}}} 渲染成字面 {项目名}
    let mut t2 = base_template();
    t2.steps[0] = Step::Check {
        step_id: "scan".into(),
        project: "project".into(),
        prompt: "字面 {{{project}}} 和 {{x}}".into(),
        token_budget: None,
    };
    let plan2 = t2.expand(&[("project".into(), "/tmp/demo".into())].into_iter().collect()).unwrap();
    assert_eq!(plan2.checks[0].prompt, "字面 {demo} 和 {x}");
}
