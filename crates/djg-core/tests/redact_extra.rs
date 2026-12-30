use std::sync::Arc;

use djg_core::llm::StreamChunk;
use djg_core::message::{Message, Part, Usage};
use djg_core::redact::{CustomRedactRule, MAX_CUSTOM_RULES, RedactAction, RedactConfig, Redactor};
use djg_core::{FinishReason, ToolCall};
use indexmap::IndexMap;
use serde_json::json;

fn enabled_cfg() -> RedactConfig {
    RedactConfig { enabled: true, skip_local: false, ..Default::default() }
}

fn custom(kind: &str, regex: &str) -> CustomRedactRule {
    CustomRedactRule { kind: kind.to_string(), prefix: String::new(), regex: regex.to_string() }
}

#[test]
fn redact_action_labels_config_defaults_and_accessors() {
    assert_eq!(RedactAction::ALL.len(), 3);
    let labels: Vec<_> = RedactAction::ALL.iter().map(|a| a.label()).collect();
    assert!(labels.iter().all(|l| !l.is_empty()));
    assert_eq!(labels.iter().collect::<std::collections::HashSet<_>>().len(), 3);

    let def = RedactConfig::default();
    assert!(!def.enabled);
    assert!(def.secrets);
    assert!(!def.pii);
    assert_eq!(def.default_action, RedactAction::Mask);
    assert!(def.skip_local);
    assert!(def.custom_rules.is_empty());
    assert!(def.validate().is_empty());

    let mut actions = IndexMap::new();
    actions.insert("EMAIL".to_string(), RedactAction::Block);
    let cfg = RedactConfig {
        default_action: RedactAction::Warn,
        actions,
        allowlist: vec!["MySecretToken".into()],
        ..Default::default()
    };
    assert_eq!(cfg.action_for("EMAIL"), RedactAction::Block);
    assert_eq!(cfg.action_for("API_KEY"), RedactAction::Warn);
    assert!(cfg.is_allowed("mysecrettoken"), "白名单大小写不敏感");
    assert!(cfg.is_allowed("MYSECRETTOKEN"));
    assert!(!cfg.is_allowed("other"));

    // 旧版配置缺少部分字段时 serde(default) 补齐
    let partial: RedactConfig = serde_json::from_value(json!({"enabled": true})).unwrap();
    assert!(partial.enabled && partial.secrets && partial.skip_local);
    assert_eq!(serde_json::to_string(&RedactAction::Block).unwrap(), "\"block\"");
    let rule = CustomRedactRule::default();
    assert_eq!(rule.kind, "CUSTOM");
    assert!(rule.prefix.is_empty() && rule.regex.is_empty());
}

#[test]
fn validate_rejects_bad_kinds_count_and_empty_or_invalid_regex() {
    let mut cfg = RedactConfig {
        custom_rules: vec![
            custom("GOOD_KIND_1", "secret-[0-9]{4}"),
            custom("BAD KIND", "x{3}"),
            custom("BAD-DASH", "y{3}"),
            custom("EMPTY_MATCH", "a*"),
            custom("INVALID_RE", "("),
        ],
        ..Default::default()
    };
    let errors = cfg.validate();
    assert_eq!(errors.len(), 4, "4 条不合法规则各报 1 错: {errors:?}");

    cfg.custom_rules = (0..=MAX_CUSTOM_RULES).map(|i| custom(&format!("K{i}"), "z{5}")).collect();
    let errors = cfg.validate();
    assert_eq!(errors.len(), 1, "超过条数上限只多报一条总数错误: {errors:?}");
    cfg.custom_rules.pop();
    assert!(cfg.validate().is_empty());
    // 纯字母小写类型名与数字组合合法
    cfg.custom_rules = vec![custom("corp_token2", "tok_[a-z]{5}")];
    assert!(cfg.validate().is_empty());
}

#[test]
fn builtin_secret_rules_mask_every_supported_format_and_restore() {
    let sk_plain = concat!("sk-", "abcdefghijklmnopqrstuvwxyz0123");
    let sk_proj = concat!("sk-proj-", "abcdefghijklmnopqrstuvwxyz0123");
    let sk_under = concat!("prod_sk_", "abcdefghijklmnopqrstuvwxyz0123");
    let ark = concat!("ark-", "abcdef0123456789abcdef");
    let ghp = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345");
    let gho = concat!("gho_", "abcdefghijklmnopqrstuvwxyz012345");
    let pat = concat!("github_pat_", "abcdefghijklmnopqrstuvwxyz0123456789ABCD_1234");
    let glpat = concat!("glpat-", "abcdefghijklmnopqrstuvwx");
    let google = concat!("AIza", "abcdefghijklmnopqrstuvwxyz012345678"); // 4 + 35
    let aws = "AKIAIOSFODNN7EXAMPLE";
    let asia = "ASIAIOSFODNN7EXAMPLE";
    let slack = concat!("xoxb-", "123456789012345678901234");
    let oauth = concat!("ya29.", "abcdefghijklmnopqrstuvwxyz");
    let jwt =
        concat!("eyJhbGciOiJIUzI1NiJ9.", "eyJzdWIiOiIxMjM0NTY3ODkwIn0.", "SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c");
    let hf = concat!("hf_", "abcdefghijklmnopqrstuvwxyz1234567");
    let bearer = concat!("Bearer ", "abcdefghijklmnopqrstuvwxyz0123456789._-+/=");
    let conn1 = "postgresql://dbuser:pgpassword123@db.internal:5432/app";
    let conn2 = "mongodb+srv://root:mongoPass99@cluster0.example.mongodb.net/test";
    let conn3 = "rediss://default:redisPass123@redis.example.com:6380";
    let pem = concat!(
        "-----BEGIN ",
        "OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END ",
        "OPENSSH PRIVATE KEY-----"
    );
    let rsa = concat!("-----BEGIN ", "RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA7\n-----END ", "RSA PRIVATE KEY-----");

    assert_eq!(google.len(), 39);
    let cases = [
        (sk_plain, "API_KEY"),
        (sk_proj, "API_KEY"),
        (sk_under, "API_KEY"),
        (ark, "API_KEY"),
        (ghp, "GITHUB_TOKEN"),
        (gho, "GITHUB_TOKEN"),
        (pat, "GITHUB_TOKEN"),
        (glpat, "GITLAB_TOKEN"),
        (google, "GOOGLE_KEY"),
        (aws, "AWS_KEY"),
        (asia, "AWS_KEY"),
        (slack, "SLACK_TOKEN"),
        (oauth, "OAUTH_TOKEN"),
        (jwt, "JWT"),
        (hf, "HF_TOKEN"),
        (bearer, "BEARER_TOKEN"),
        (conn1, "CONN_SECRET"),
        (conn2, "CONN_SECRET"),
        (conn3, "CONN_SECRET"),
        (pem, "PRIVATE_KEY"),
        (rsa, "PRIVATE_KEY"),
    ];
    let r = Redactor::new();
    let cfg = enabled_cfg();
    for (secret, expected_kind) in cases {
        let input = format!("前缀 [{secret}] 后缀");
        let out = r.redact_text(&cfg, &input, false);
        assert!(!out.blocked, "{expected_kind} 默认不应拦截");
        assert_eq!(out.hits.len(), 1, "{expected_kind} 应命中一次: {}", out.text);
        assert_eq!(out.hits[0].kind, expected_kind, "secret={secret}");
        assert_eq!(out.hits[0].by, "builtin");
        assert_eq!(out.hits[0].action, RedactAction::Mask);
        // CONN_SECRET 正则只匹配到 user:pass@ 为止，连接主机名和库名保留；其余类型整条密钥都被替换
        let expected_len =
            if expected_kind == "CONN_SECRET" { secret.find('@').unwrap() + 1 } else { secret.chars().count() };
        assert_eq!(out.hits[0].len, expected_len, "{expected_kind}");
        assert!(!out.text.contains(secret), "{expected_kind} 脱敏后仍包含原值: {}", out.text);
        assert!(!serde_json::to_string(&out.hits).unwrap().contains(secret), "审计记录泄漏原值: {secret}");
        assert_eq!(r.unredact_text(&out.text), input, "{expected_kind} 还原失败");
    }
}

#[test]
fn pii_rules_gating_example_domains_and_short_or_invalid_numbers() {
    let r = Redactor::new();
    let secrets_only = enabled_cfg();
    let phone_and_mail = "联系 13912345678 或 dev@real-company.cn";
    let out = r.redact_text(&secrets_only, phone_and_mail, false);
    assert_eq!(out.text, phone_and_mail, "pii 关闭时不脱敏邮箱手机号");
    assert!(out.hits.is_empty());

    let pii_only_cfg = RedactConfig { pii: true, secrets: false, ..enabled_cfg() };
    let key = concat!("sk-", "abcdefghijklmnopqrstuvwxyz012345");
    let out = r.redact_text(&pii_only_cfg, &format!("{key} 13912345678"), false);
    assert!(out.text.contains(key), "secrets=false 时密钥不脱敏");
    assert!(!out.text.contains("13912345678"), "pii=true 时手机号应脱敏");

    // is_example_email 对白名单域名的处理：example.org / example.net 仅精确域名豁免，只有 .example.com 子域豁免
    let sample = "a@sub.example.com b@example.org c@example.net d@foo.test e@bar.invalid f@x.localhost b2@foo.example.org c2@foo.example.net g@example.com.evil.org 12800138000 1380013800 19912345678";
    let out = r.redact_text(&pii_only_cfg, sample, false);
    for allowed in [
        "a@sub.example.com",
        "b@example.org",
        "c@example.net",
        "d@foo.test",
        "e@bar.invalid",
        "f@x.localhost",
        "12800138000",
        "1380013800",
    ] {
        assert!(out.text.contains(allowed), "{allowed} 不应脱敏");
    }
    for masked in ["b2@foo.example.org", "c2@foo.example.net", "g@example.com.evil.org"] {
        assert!(!out.text.contains(masked), "{masked} 按当前 is_example_email 规则会被脱敏");
    }
    assert!(!out.text.contains("19912345678"), "199 号段合法手机号应脱敏");
    assert_eq!(r.unredact_text(&out.text), sample);
}

#[test]
fn action_overrides_warn_block_and_disabled_or_local_skip() {
    let r = Redactor::new();
    let secret = concat!("sk-ant-", "1234567890abcdefghijklmnop");
    let input = format!("key={secret}");

    // Warn：不改原文，但记录命中
    let warn_cfg = RedactConfig {
        default_action: RedactAction::Warn,
        actions: IndexMap::from([("API_KEY".to_string(), RedactAction::Warn)]),
        ..enabled_cfg()
    };
    let out = r.redact_text(&warn_cfg, &input, false);
    assert_eq!(out.text, input);
    assert!(!out.blocked);
    assert_eq!(out.hits.len(), 1);
    assert_eq!(out.hits[0].action, RedactAction::Warn);
    assert_eq!(r.unredact_text(&out.text), input);

    // 按类型覆盖：API_KEY 用 Block，其他类型用 default Mask
    let mixed_cfg = RedactConfig {
        default_action: RedactAction::Mask,
        actions: IndexMap::from([("API_KEY".to_string(), RedactAction::Block)]),
        ..enabled_cfg()
    };
    let other = concat!("hf_", "abcdefghijklmnopqrstuvwxyz12345");
    let out = r.redact_text(&mixed_cfg, &format!("{secret} 和 {other}"), false);
    assert!(out.blocked);
    assert!(!out.text.contains(secret) && !out.text.contains(other));
    assert_eq!(out.hits.iter().find(|h| h.kind == "API_KEY").unwrap().action, RedactAction::Block);
    assert_eq!(out.hits.iter().find(|h| h.kind == "HF_TOKEN").unwrap().action, RedactAction::Mask);

    // enabled=false 或 skip_local 且 is_local=true 时原样返回
    let mut off = enabled_cfg();
    off.enabled = false;
    assert_eq!(r.redact_text(&off, &input, false).text, input);
    assert!(r.redact_text(&off, &input, false).hits.is_empty());
    let local_cfg = RedactConfig { skip_local: true, ..enabled_cfg() };
    assert_eq!(r.redact_text(&local_cfg, &input, true).text, input);
    assert_eq!(r.redact_text(&enabled_cfg(), "", false).text, "");
}

#[test]
fn custom_rules_prefix_filter_priority_allowlist_and_cap() {
    let r = Redactor::new();
    let mut cfg = enabled_cfg();
    cfg.custom_rules =
        vec![CustomRedactRule { kind: "  CORP_ID  ".into(), prefix: "CORP-".into(), regex: r"CORP-\d{6}".into() }];
    let out = r.redact_text(&cfg, "编号 CORP-123456 和 CORP-123456", false);
    assert_eq!(out.hits.len(), 2, "重复出现两次记两条命中，但占位符相同");
    assert_eq!(out.hits[0].placeholder, out.hits[1].placeholder);
    assert_eq!(out.hits[0].kind, "CORP_ID", "自定义规则类型名两端空白被裁剪");
    assert_eq!(out.hits[0].by, "custom");
    assert!(!out.text.contains("123456"));
    assert_eq!(r.unredact_text(&out.text), "编号 CORP-123456 和 CORP-123456");

    // prefix 预检不含时不匹配（即使正则可以匹配别的东西）
    let mut prefix_cfg = enabled_cfg();
    prefix_cfg.custom_rules = vec![CustomRedactRule {
        kind: "ONLY_WITH_PREFIX".into(),
        prefix: "SECRET_MARKER".into(),
        regex: r"\d{8}".into(),
    }];
    assert!(r.redact_text(&prefix_cfg, "没有标记的 12345678", false).hits.is_empty());
    assert_eq!(r.redact_text(&prefix_cfg, "SECRET_MARKER 12345678", false).hits.len(), 1);

    // 自定义规则也遵守白名单与动作覆盖
    let allow_cfg = RedactConfig {
        allowlist: vec!["CORP-999999".into()],
        actions: IndexMap::from([("CORP_ID".to_string(), RedactAction::Block)]),
        ..prefix_cfg.clone()
    };
    let mut allow_cfg = allow_cfg;
    allow_cfg.custom_rules = cfg.custom_rules.clone();
    let out = r.redact_text(&allow_cfg, "CORP-999999 与 CORP-888888", false);
    assert!(out.text.contains("CORP-999999"));
    assert!(!out.text.contains("CORP-888888"));
    assert!(out.blocked);

    // 自定义规则最多生效 MAX_CUSTOM_RULES 条；非法正则与匹配空串的正则静默跳过不 panic
    let mut many = enabled_cfg();
    many.custom_rules =
        (0..=MAX_CUSTOM_RULES).map(|i| custom(&format!("RULE_{i}"), &format!("custom-val-{i:03}"))).collect();
    many.custom_rules.push(custom("BROKEN", "("));
    many.custom_rules.push(custom("EMPTY_RE", "a*"));
    let input: String = (0..=MAX_CUSTOM_RULES).map(|i| format!("custom-val-{i:03} ")).collect();
    let out = r.redact_text(&many, &input, false);
    assert_eq!(out.hits.len(), MAX_CUSTOM_RULES, "第 33 条自定义规则不参与脱敏");
    assert!(out.text.contains(&format!("custom-val-{MAX_CUSTOM_RULES:03}")));

    // 脱敏后含自定义占位符的普通文本仍能正常 unredact
    let short_cfg = RedactConfig { custom_rules: vec![custom("SHORT", "abcd")], ..enabled_cfg() };
    let out = r.redact_text(&short_cfg, "值是 abcd 而已", false);
    assert_eq!(out.hits[0].hint, "****", "长度不超过 4 的值提示只给星号");
    assert_eq!(out.hits[0].len, 4);
    assert_eq!(r.unredact_text(&out.text), "值是 abcd 而已");
}

#[test]
fn hits_audit_order_cap_and_clear_keeps_mappings() {
    let r = Redactor::new();
    let cfg = enabled_cfg();
    let secret = concat!("sk-", "abcdefghijklmnopqrstuvwxyz012345");
    let ph = r.redact_text(&cfg, secret, false).text;

    for i in 0..250 {
        let s = format!("postgres://user{i}:password{i}@host/db");
        r.redact_text(&cfg, &s, false);
    }
    let hits = r.recent_hits();
    assert_eq!(hits.len(), 200, "审计记录上限 200 条");
    assert!(hits[0].at >= hits[1].at, "最近命中排在最前");

    r.clear_hits();
    assert!(r.recent_hits().is_empty());
    assert_eq!(r.unredact_text(&ph), secret, "清空命中记录不影响已登记的原值映射");
}

#[test]
fn different_redactors_have_independent_vaults_and_unredact_handles_unknown() {
    let r1 = Redactor::new();
    let r2 = Redactor::new();
    let cfg = enabled_cfg();
    let secret = concat!("sk-", "abcdefghijklmnopqrstuvwxyz012345");
    let ph1 = r1.redact_text(&cfg, secret, false).text;
    assert_eq!(r2.unredact_text(&ph1), ph1, "另一个 Redactor 没有该映射，占位符原样保留");
    assert_eq!(r1.unredact_text(&ph1), secret);
    assert_eq!(r1.unredact_text("没有占位符的文本"), "没有占位符的文本");
    assert_eq!(r1.unredact_text("{{UNKNOWN_abcdefgh}}"), "{{UNKNOWN_abcdefgh}}", "格式像但未知的占位符原样保留");

    // 同一文本中多次出现同一占位符全部还原
    let doubled = format!("{ph1} 再次 {ph1}");
    assert_eq!(r1.unredact_text(&doubled), format!("{secret} 再次 {secret}"));
}

#[test]
fn redact_messages_covers_text_reasoning_and_tool_arguments() {
    let r = Redactor::new();
    let cfg = enabled_cfg();
    let s1 = concat!("sk-", "abcdefghijklmnopqrstuvwxyz012345");
    let s2 = concat!("ghp_", "abcdefghijklmnopqrstuvwxyz012345");
    let s3 = concat!("hf_", "abcdefghijklmnopqrstuvwxyz12345");

    let m1 = Message::user(format!("文本里有 {s1}"));
    let mut m2 = Message::assistant("ok");
    m2.reasoning = Some(format!("思考里出现 {s2}"));
    m2.tool_calls = vec![
        ToolCall { id: "c1".into(), name: "bash".into(), arguments: json!({ "command": format!("export K={s3}") }) },
        ToolCall { id: "c2".into(), name: "raw".into(), arguments: json!(format!("原始字符串 {s1}")) },
    ];
    let mut messages = vec![m1, m2];
    assert!(!r.redact_messages(&cfg, &mut messages, false), "默认 Mask 不触发拦截");

    assert!(!messages[0].text().contains(s1));
    assert!(!messages[1].reasoning.as_ref().unwrap().contains(s2));
    assert!(!messages[1].tool_calls[0].arguments.to_string().contains(s3));
    assert!(!messages[1].tool_calls[1].arguments.to_string().contains(s1));
    assert!(messages[1].tool_calls[0].arguments.is_object(), "JSON 对象参数脱敏后仍是合法 JSON 对象");
    assert!(messages[1].tool_calls[1].arguments.is_string());

    // 还原脱敏后的文本与参数
    let restored_reason = r.unredact_text(messages[1].reasoning.as_deref().unwrap());
    assert!(restored_reason.contains(s2));
    let args0: String = serde_json::to_string(&messages[1].tool_calls[0].arguments).unwrap();
    assert!(r.unredact_text(&args0).contains(s3));

    // 拦截配置返回 true，skip_local / 关闭时返回 false
    let block_cfg = RedactConfig { default_action: RedactAction::Block, ..enabled_cfg() };
    let mut m3 = vec![Message::user(s1.to_string())];
    assert!(r.redact_messages(&block_cfg, &mut m3, false));
    assert!(!r.redact_messages(&block_cfg, &mut m3, true), "skip_local 且 is_local 时不处理也不拦截");
    m3[0].parts = vec![Part::text("普通文字")];
    assert!(!r.redact_messages(&block_cfg, &mut m3, false), "没有命中不拦截");
}

#[test]
fn streaming_unredactor_chunk_boundaries_and_literal_braces() {
    let r = Redactor::new();
    let cfg = enabled_cfg();
    let secret = concat!("sk-proj-", "1234567890abcdefghijklmnop");
    let text = r.redact_text(&cfg, &format!("K={secret}"), false).text;

    // 在每个字节边界切开（都是 ASCII）结果一致；两个收尾右花括号之间的切点是已知 bug，单独在下方 ignore 测试中复现
    let close_split = text.len() - 1;
    for cut1 in 1..text.len() {
        for cut2 in cut1 + 1..text.len() {
            if cut1 == close_split || cut2 == close_split {
                continue;
            }
            let mut u = r.streaming_unredactor();
            let mut got = String::new();
            for chunk in [text[..cut1].to_string(), text[cut1..cut2].to_string(), text[cut2..].to_string()] {
                for emitted in u.push(StreamChunk::Text(chunk)) {
                    if let StreamChunk::Text(t) = emitted {
                        got.push_str(&t);
                    }
                }
            }
            for emitted in u.flush() {
                if let StreamChunk::Text(t) = emitted {
                    got.push_str(&t);
                }
            }
            assert_eq!(got, format!("K={secret}"), "切点 {cut1}, {cut2}");
        }
    }

    // 单独左花括号结尾的跨 chunk 拼接 + 中文多字节字符 + 未闭合占位符前缀 flush 原样吐出
    let ph = text.strip_prefix("K=").unwrap();
    let mut u = r.streaming_unredactor();
    let mut got = String::new();
    for c in ["{\"a\": \"", "{", "{", &ph[2..], "\"}", " 尾部未闭合 {{KIND_ab"] {
        for emitted in u.push(StreamChunk::Text(c.to_string())) {
            if let StreamChunk::Text(t) = emitted {
                got.push_str(&t);
            }
        }
    }
    for emitted in u.flush() {
        if let StreamChunk::Text(t) = emitted {
            got.push_str(&t);
        }
    }
    assert_eq!(got, format!("{{\"a\": \"{secret}\"}} ") + "尾部未闭合 {{KIND_ab");
}

#[test]
fn streaming_placeholder_split_between_two_closing_braces() {
    let r = Redactor::new();
    let cfg = enabled_cfg();
    let secret = concat!("sk-proj-", "1234567890abcdefghijklmnop");
    let text = r.redact_text(&cfg, &format!("K={secret}"), false).text;
    // 在 ph 的倒数第二个字符（第一个 '}'）之后切一刀：chunk2 以单个 '}' 结尾
    let split = text.len() - 1;
    let mut u = r.streaming_unredactor();
    let mut got = String::new();
    for ch in [text[..split].to_string(), text[split..].to_string(), String::new()] {
        for emitted in u.push(StreamChunk::Text(ch)) {
            if let StreamChunk::Text(t) = emitted {
                got.push_str(&t);
            }
        }
    }
    for emitted in u.push(StreamChunk::Finish(FinishReason::Stop)) {
        if let StreamChunk::Text(t) = emitted {
            got.push_str(&t);
        }
    }
    assert_eq!(got, format!("K={secret}"));
}

#[test]
fn streaming_finish_flushes_in_order_and_passes_other_chunks() {
    let r = Redactor::new();
    let cfg = enabled_cfg();
    let s1 = concat!("sk-", "abcdefghijklmnopqrstuvwxyz012345");
    let ph1 = r.redact_text(&cfg, s1, false).text;

    let mut u = r.streaming_unredactor();
    // 先推入只有一半占位符的数据让缓冲非空，同时混入 ProviderData 与 Usage
    let pd = StreamChunk::ProviderData(json!({"sig": 1}));
    assert!(
        matches!(u.push(pd), v if v.len() == 1 && matches!(&v[0], StreamChunk::ProviderData(v2) if v2["sig"] == 1))
    );
    let us = StreamChunk::Usage(Usage::default());
    assert!(matches!(u.push(us), v if v.len() == 1 && matches!(&v[0], StreamChunk::Usage(_))));

    assert!(u.push(StreamChunk::Text(ph1[..10].into())).is_empty(), "半个占位符被完整扣住");
    let tc_first = u.push(StreamChunk::ToolCallDelta {
        index: 3,
        id: Some("t3".into()),
        name: Some("bash".into()),
        arguments: ph1[..8].into(),
    });
    assert_eq!(tc_first.len(), 1, "带 id/name 的 delta 即使参数被扣住也要发出 id/name");
    assert!(
        matches!(&tc_first[0], StreamChunk::ToolCallDelta { id, arguments, .. } if id.as_deref() == Some("t3") && arguments.is_empty())
    );

    let out = u.push(StreamChunk::Finish(FinishReason::Stop));
    // flush 顺序：Text -> Reasoning -> Tool(按 index 升序) -> Finish
    // 这里只推过半截占位符，未能配成完整占位符的部分按原文保留输出
    assert_eq!(out.len(), 3, "flush 后还有 Finish: {}", out.len());
    assert!(matches!(&out[0], StreamChunk::Text(t) if t == &ph1[..10]));
    assert!(matches!(&out[1], StreamChunk::ToolCallDelta { index: 3, .. }));
    assert!(matches!(&out[2], StreamChunk::Finish(FinishReason::Stop)));

    // 完整推完时占位符在补齐的那次 push 就立即还原发出；Flush 再把残余半截缓冲按 index 升序吐在最后
    let mut u2 = r.streaming_unredactor();
    let mut restored_tools: Vec<(usize, String)> = Vec::new();
    for idx in [2usize, 0, 1] {
        for ch in [ph1[..7].to_string(), ph1[7..].to_string()] {
            for emitted in u2.push(StreamChunk::ToolCallDelta { index: idx, id: None, name: None, arguments: ch }) {
                if let StreamChunk::ToolCallDelta { index, arguments, .. } = emitted {
                    assert!(!arguments.is_empty());
                    restored_tools.push((index, arguments));
                }
            }
        }
    }
    restored_tools.sort_by_key(|(i, _)| *i);
    assert_eq!(restored_tools.iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![0, 1, 2]);
    assert!(restored_tools.iter().all(|(_, a)| a == s1));

    for idx in [5usize, 2] {
        assert!(
            u2.push(StreamChunk::ToolCallDelta { index: idx, id: None, name: None, arguments: ph1[..6].into() })
                .is_empty()
        );
    }
    let out2 = u2.push(StreamChunk::Finish(FinishReason::Stop));
    assert_eq!(out2.len(), 3);
    let residual_indices: Vec<usize> = out2
        .iter()
        .filter_map(|c| if let StreamChunk::ToolCallDelta { index, .. } = c { Some(*index) } else { None })
        .collect();
    assert_eq!(residual_indices, vec![2, 5], "残余半截缓冲按 index 升序输出");
    assert!(matches!(out2.last(), Some(StreamChunk::Finish(FinishReason::Stop))));

    // Arc 版 OwnedStreamingUnredactor 同样工作
    let arc = Arc::new(r);
    let mut owned = arc.owned_streaming_unredactor();
    let mut combined = String::new();
    for ch in [
        StreamChunk::Text(ph1[..15].into()),
        StreamChunk::Text(ph1[15..].into()),
        StreamChunk::Finish(FinishReason::Stop),
    ] {
        for out in owned.push(ch) {
            if let StreamChunk::Text(t) = out {
                combined.push_str(&t);
            }
        }
    }
    assert_eq!(combined, s1);
}

#[test]
fn builtin_rules_case_and_boundary_negative_samples_not_over_masked() {
    let r = Redactor::new();
    let cfg = RedactConfig { pii: true, ..enabled_cfg() };
    // 太短的 key 前缀、普通英文单词 AKIA 后长度不对、非 sk- 开头等不应误报
    let safe = [
        "sk-short",
        "sk-proj-123",
        "AKIA123",
        "akiaiosfodnn7example",
        "ghp_short",
        "xoxb-12345",
        "Bearer short",
        "eyJabc.def.ghi",
        "普通文本没有秘密",
    ];
    for s in safe {
        let out = r.redact_text(&cfg, s, false);
        assert_eq!(out.text, s, "不应误脱敏 {s}");
        assert!(out.hits.is_empty(), "{s} 不应有命中");
    }
}

#[test]
fn custom_rule_invalid_kind_chars_are_skipped_safely() {
    let secret = "tok_abcdefghij";
    // 情形 1：kind 带连字符，validate 报错但 redact_text 仍执行，生成 unredact_text 无法识别的占位符
    let r1 = Redactor::new();
    let cfg1 = RedactConfig {
        enabled: true,
        skip_local: false,
        custom_rules: vec![CustomRedactRule {
            kind: "MY-KIND".into(),
            prefix: "".into(),
            regex: "tok_[a-z0-9]{10}".into(),
        }],
        ..Default::default()
    };
    let out1 = r1.redact_text(&cfg1, secret, false);
    assert_eq!(r1.unredact_text(&out1.text), secret);

    // 情形 2：kind 带双引号，JSON 对象工具参数替换后 JSON 解析失败，redact_messages 静默保留原明文参数
    let r2 = Redactor::new();
    let cfg2 = RedactConfig {
        enabled: true,
        skip_local: false,
        custom_rules: vec![CustomRedactRule {
            kind: "BAD\"KIND".into(),
            prefix: "".into(),
            regex: "tok_[a-z0-9]{10}".into(),
        }],
        ..Default::default()
    };
    let mut msgs = vec![Message::assistant("调用工具")];
    msgs[0].tool_calls = vec![ToolCall { id: "c1".into(), name: "run".into(), arguments: json!({"token": secret}) }];
    r2.redact_messages(&cfg2, &mut msgs, false);
    assert!(!msgs[0].tool_calls[0].arguments.to_string().contains(secret));
}
