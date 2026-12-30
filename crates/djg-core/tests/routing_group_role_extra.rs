//! 任务路由纯函数、路由组校验/展开/排序/健康度、子 Agent 角色校验的补充测试。
use std::path::PathBuf;
use std::sync::Once;
use std::time::Duration;

use djg_core::billing::Quote;
use djg_core::routing::{Missing, RuleProblem, SkippedTrace};
use djg_core::routing_group::{
    AFFINITY_TTL, AffinityMode, GROUP_PROVIDER, ModelHealth, RouteStrategy, Seat, expand_group, is_group_ref,
    order_seats, status_may_retry, validate_groups,
};
use djg_core::subagent::{EXPLORE_ROLE, MAX_CUSTOM_ROLES, check_custom_roles};
use djg_core::*;
use serde_json::json;

fn ensure_home() {
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let dir = PathBuf::from("/tmp/djg-test-core-agent");
        std::fs::create_dir_all(&dir).ok();
        // SAFETY: 每个测试二进制内只执行一次。
        unsafe { std::env::set_var("DAJIEGUO_HOME", &dir) };
    });
}

fn mref(provider: &str, model: &str) -> ModelRef {
    ModelRef::new(provider, model)
}

fn need(kind: TaskKind) -> Need {
    Need { kind, tools: true, images: false, context_tokens: 100, local_only: false, recipient: None }
}

fn facts_ok() -> Facts {
    Facts {
        unsupported_protocol: None,
        has_key: true,
        tools: true,
        images: true,
        context_budget: 1000,
        recipient: "r1".into(),
        local: false,
        quote: Quote::default(),
    }
}

fn rule(kind: TaskKind, models: &[&str]) -> RouteRule {
    RouteRule {
        kind,
        reasoning_effort: None,
        models: models
            .iter()
            .map(|m| {
                let (p, n) = m.split_once('/').unwrap();
                mref(p, n)
            })
            .collect(),
    }
}

#[test]
fn routing_config检查排序与版本号边界() {
    ensure_home();
    // 默认关闭、序列化空规则省略字段
    let cfg = RoutingConfig::default();
    assert!(!cfg.enabled && cfg.revision == 0 && cfg.check().is_empty());
    assert_eq!(serde_json::to_value(&cfg).unwrap(), json!({"enabled": false, "revision": 0}));

    // 四种问题一次报出；重复 kind 的第二条只报 DuplicateKind 不再报其内部 NoModels
    let bad = RoutingConfig {
        enabled: true,
        revision: 3,
        rules: vec![
            rule(TaskKind::Plan, &[]),
            RouteRule {
                kind: TaskKind::Edit,
                reasoning_effort: None,
                models: vec![mref("a", "1"), mref("a", "1"), mref("a", "2"), mref("a", "3")],
            },
            rule(TaskKind::Edit, &[]),
        ],
    };
    let probs = bad.check();
    assert_eq!(probs.len(), 4, "{probs:?}");
    assert_eq!(probs[0], RuleProblem::NoModels(TaskKind::Plan));
    assert_eq!(probs[1], RuleProblem::TooManyModels(TaskKind::Edit));
    assert_eq!(probs[2], RuleProblem::DuplicateModel(TaskKind::Edit, mref("a", "1")));
    assert_eq!(probs[3], RuleProblem::DuplicateKind(TaskKind::Edit));
    for p in &probs {
        assert!(!p.to_string().is_empty());
    }

    // updated 按固定任务顺序排序；只切开关不加版本；规则内容变化才加版本
    let base = RoutingConfig {
        enabled: false,
        revision: 5,
        rules: vec![rule(TaskKind::Summarize, &["a/1"]), rule(TaskKind::Plan, &["a/2"])],
    };
    let sorted_once = base.updated(true, base.rules.clone());
    assert!(sorted_once.enabled && sorted_once.revision == 6, "原 rules 未排序，排序后不同则加版本");
    let same_rules =
        sorted_once.updated(false, vec![rule(TaskKind::Summarize, &["a/1"]), rule(TaskKind::Plan, &["a/2"])]);
    assert_eq!(same_rules.revision, 6, "规则集合与顺序不变只切开关不加版本");
    let permuted_same =
        sorted_once.updated(true, vec![rule(TaskKind::Plan, &["a/2"]), rule(TaskKind::Summarize, &["a/1"])]);
    assert_eq!(permuted_same.revision, 6, "传入乱序但排序后一致也不加版本");
    assert_eq!(
        permuted_same.rules.iter().map(|r| r.kind).collect::<Vec<_>>(),
        vec![TaskKind::Plan, TaskKind::Summarize]
    );
    let saturated = RoutingConfig { enabled: true, revision: u32::MAX, rules: vec![] }
        .updated(true, vec![rule(TaskKind::Plan, &["a/1"])]);
    assert_eq!(saturated.revision, u32::MAX, "版本号饱和不溢出");
    assert_eq!(sorted_once.rule(TaskKind::Plan).unwrap().models[0], mref("a", "2"));
}

#[test]
fn choose与alternatives纯函数边界与缺项顺序() {
    ensure_home();
    let cfg = RoutingConfig { enabled: true, revision: 9, rules: vec![rule(TaskKind::Edit, &["p/m1", "p/m2"])] };

    assert_eq!(choose(&RoutingConfig::default(), &need(TaskKind::Edit), &|_| None), Outcome::Unrouted(Unrouted::Off));
    let no_rule = choose(&cfg, &need(TaskKind::Plan), &|_| None);
    assert_eq!(no_rule, Outcome::Unrouted(Unrouted::NoRule));

    // 单候选缺全部条件时按固定顺序列出全部缺项；context_tokens == budget 不算缺
    let full_missing = |m: &ModelRef| {
        assert_eq!(m, &mref("p", "m1"));
        Some(Facts {
            unsupported_protocol: Some("weird".into()),
            has_key: false,
            tools: false,
            images: false,
            context_budget: 100,
            recipient: "r2".into(),
            local: false,
            quote: Quote { refused: Some("超预算".into()), ..Quote::default() },
        })
    };
    let mut n = need(TaskKind::Edit);
    n.images = true;
    n.local_only = true;
    n.context_tokens = 100; // 恰好等于 budget，不因上下文被拒
    let outcome = choose(&cfg, &n, &|m| if m.model == "m1" { full_missing(m) } else { None });
    let Outcome::Blocked(b) = &outcome else { panic!("expected Blocked, got {outcome:?}") };
    assert_eq!(b.revision, 9);
    assert_eq!(b.rejected.len(), 2);
    assert_eq!(b.rejected[1].missing, vec![Missing::Gone]);
    let codes: Vec<&str> = b.rejected[0].missing.iter().map(Missing::code).collect();
    assert_eq!(codes, vec!["protocol", "key", "local_only", "tools", "images", "price"]);
    assert!(!b.text().is_empty());

    // 第二个候选通过：Choice.index = 1，skipped 带第一个候选的缺失原因，recipient_changes 反映接收方变化
    n.recipient = Some("other-recipient".into());
    n.local_only = false;
    let outcome2 = choose(&cfg, &n, &|m| if m.model == "m1" { full_missing(m) } else { Some(facts_ok()) });
    let Outcome::Chosen(c) = outcome2 else { panic!("expected Chosen") };
    assert_eq!(c.index, 1);
    assert_eq!(c.model, mref("p", "m2"));
    assert_eq!(c.skipped.len(), 1);
    assert!(c.recipient_changes && !c.local);
    assert_eq!(c.revision, 9);
    let trace = RouteTrace::of(&c);
    assert_eq!(trace.skipped.len(), 1);
    assert!(trace.skipped[0].missing.contains(&"price".to_string()));
    assert!(trace.text().contains("m2"));
    let trace_rt: RouteTrace = serde_json::from_str(&serde_json::to_string(&trace).unwrap()).unwrap();
    assert_eq!(trace_rt, trace);
    let _ = SkippedTrace { model: mref("a", "b"), missing: vec![] };

    // 上下文超预算 1 token 即拒绝
    let mut tight = need(TaskKind::Edit);
    tight.context_tokens = 1001;
    assert!(matches!(choose(&cfg, &tight, &|_| Some(facts_ok())), Outcome::Blocked(_)));

    // alternatives 过滤掉指定服务商，不要求 config.enabled，且 skipped 为空
    let disabled = RoutingConfig { enabled: false, ..cfg.clone() };
    let alts = alternatives(&disabled, &need(TaskKind::Edit), "p", &|_| Some(facts_ok()));
    assert!(alts.is_empty(), "两个候选都属于被排除的服务商 p");
    let cfg_mixed = RoutingConfig { enabled: true, revision: 1, rules: vec![rule(TaskKind::Edit, &["p/m1", "q/m2"])] };
    let alts_mixed =
        alternatives(&RoutingConfig { enabled: false, ..cfg_mixed }, &need(TaskKind::Edit), "p", &|_| Some(facts_ok()));
    assert_eq!(alts_mixed.len(), 1);
    assert_eq!(alts_mixed[0].model, mref("q", "m2"));
    assert_eq!(alts_mixed[0].index, 1);
    assert!(alts_mixed[0].skipped.is_empty());

    for code in ["gone", "protocol", "key", "local_only", "tools", "images", "context", "price"] {
        assert_ne!(Missing::code_label(code), code, "已知代码有本地化名称 {code}");
    }
    assert_eq!(Missing::code_label("brand_new"), "brand_new");

    for k in TaskKind::ALL {
        assert_eq!(serde_json::from_str::<TaskKind>(&serde_json::to_string(&k).unwrap()).unwrap(), k);
        assert!(!k.label().is_empty() && !k.description().is_empty());
    }
    assert!(TaskKind::Plan.needs_tools() && !TaskKind::Summarize.needs_tools());
}

#[test]
fn 路由组引用成员解析与validate_groups边界() {
    ensure_home();
    assert!(is_group_ref(&ModelRef::new(GROUP_PROVIDER, "x")));
    assert!(!is_group_ref(&ModelRef::new("group2", "x")));

    assert_eq!(GroupMember::new("p/m").model_ref(), Some(mref("p", "m")));
    assert_eq!(GroupMember::new("group/sub").model_ref(), Some(mref("group", "sub")));
    assert_eq!(GroupMember::new("p/a/b").model_ref(), Some(mref("p", "a/b")));
    assert_eq!(GroupMember::new("/m").model_ref(), None);
    assert_eq!(GroupMember::new("p/").model_ref(), None);
    assert_eq!(GroupMember::new("plain").model_ref(), None);

    // strategy / affinity serde 与默认值
    for s in RouteStrategy::ALL {
        let txt = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<RouteStrategy>(&txt).unwrap(), s);
        assert!(!s.label().is_empty() && !s.description().is_empty());
    }
    assert_eq!(RouteStrategy::default(), RouteStrategy::Smart);
    assert_eq!(serde_json::to_string(&RouteStrategy::SmallFirst).unwrap(), "\"small_first\"");
    for a in AffinityMode::ALL {
        assert_eq!(serde_json::from_str::<AffinityMode>(&serde_json::to_string(&a).unwrap()).unwrap(), a);
        assert!(!a.label().is_empty());
    }
    assert_eq!(AffinityMode::Session.ttl(), Duration::from_secs(3600));
    assert_eq!(AffinityMode::Strict.ttl(), Duration::from_secs(3600));
    assert_eq!(AffinityMode::Auto.ttl(), AFFINITY_TTL);
    assert_eq!(AffinityMode::Off.ttl(), AFFINITY_TTL);

    // 成员默认值 weight = 1、enabled = true
    let g: RoutingGroup = serde_json::from_value(json!({"id":"g","members":[{"model":"p/m"}]})).unwrap();
    assert!(g.enabled && g.members[0].weight == 1 && !g.members[0].off);
    assert_eq!(g.as_model_ref(), mref("group", "g"));

    // ID 合法字符与重名/空成员；首尾空格按 trim 后校验（map 仍用原 id）
    let mk = |id: &str, members: Vec<&str>| RoutingGroup {
        id: id.into(),
        name: id.into(),
        members: members.into_iter().map(GroupMember::new).collect(),
        ..Default::default()
    };
    assert!(validate_groups(&[mk("Valid_1.x-", vec!["p/m"])]).is_empty());
    for bad_id in ["", "has space", "slash/id", "中文", "a+b"] {
        assert!(!validate_groups(&[mk(bad_id, vec!["p/m"])]).is_empty(), "{bad_id}");
    }
    assert!(!validate_groups(&[mk("dup", vec!["p/m"]), mk("dup", vec!["p/n"])]).is_empty());
    assert!(!validate_groups(&[mk("empty", vec![])]).is_empty());
    assert!(validate_groups(&[mk(" pad ", vec!["p/m"])]).is_empty(), "id 先 trim 再校验");

    // 校验与 expand_inner 深度口径一致：4/5 组链均无环，真正成环仍被拒绝
    let chain4 =
        vec![mk("c0", vec!["group/c1"]), mk("c1", vec!["group/c2"]), mk("c2", vec!["group/c3"]), mk("c3", vec!["p/m"])];
    assert!(validate_groups(&chain4).is_empty(), "4 层组链无环");
    let mut chain5 = chain4.clone();
    chain5[3] = mk("c3", vec!["group/c4"]);
    chain5.push(mk("c4", vec!["p/m"]));
    let errs = validate_groups(&chain5);
    assert!(errs.is_empty(), "5 组链无环不应报错：{errs:?}");
    assert_eq!(expand_group("c0", &chain5), vec![(mref("p", "m"), None, 1)], "校验通过即可正常展开");
    let cycle = vec![mk("x0", vec!["group/x1"]), mk("x1", vec!["group/x0"])];
    assert!(validate_groups(&cycle).iter().any(|e| e.contains("循环")), "真正循环仍须识别");
}

#[test]
fn expand_group去重禁用权重与循环安全() {
    ensure_home();
    let g_sub = RoutingGroup {
        id: "sub".into(),
        name: "s".into(),
        members: vec![
            GroupMember { model: "p/m1".into(), effort: Some(ReasoningEffort::Low), weight: 0, off: false },
            GroupMember { model: "p/m1".into(), effort: None, weight: 5, off: false }, // 与 m1 重复，先出现的生效
            GroupMember { model: "p/off".into(), effort: None, weight: 2, off: true },
            GroupMember { model: "invalid-no-slash".into(), effort: None, weight: 1, off: false },
        ],
        ..Default::default()
    };
    let mut g_main = RoutingGroup {
        id: "main".into(),
        name: "m".into(),
        members: vec![
            GroupMember::new("group/sub"),
            GroupMember::new("group/disabled-sub"),
            GroupMember::new("group/main"), // 自环：不应死循环
            GroupMember { model: "p/m1".into(), effort: Some(ReasoningEffort::Max), weight: 9, off: false },
            GroupMember::new("q/m2"),
        ],
        ..Default::default()
    };
    let g_disabled = RoutingGroup {
        id: "disabled-sub".into(),
        name: "d".into(),
        enabled: false,
        members: vec![GroupMember::new("p/hidden")],
        ..Default::default()
    };
    let expanded = expand_group("main", &[g_main.clone(), g_sub, g_disabled]);
    assert_eq!(expanded.len(), 2);
    assert_eq!(expanded[0].0, mref("p", "m1"));
    assert_eq!(expanded[0].1, Some(ReasoningEffort::Low));
    assert_eq!(expanded[0].2, 1, "weight 0 归一化为 1，且重复成员第一次出现优先");
    assert_eq!(expanded[1].0, mref("q", "m2"));

    g_main.enabled = false;
    assert!(expand_group("main", &[g_main]).is_empty(), "顶层组 disabled 时展开为空");
    assert!(expand_group("missing", &[]).is_empty());
}

#[test]
fn order_seats各策略排序与fastest探测节奏() {
    ensure_home();
    let seat = |key: &str, resting: bool| Seat { key: key.into(), resting, ..Seat::new(key) };
    assert_eq!(order_seats("p", RouteStrategy::Ordered, &[], None), Vec::<usize>::new());
    assert_eq!(order_seats("p", RouteStrategy::Ordered, &[seat("a", true)], None), vec![0]);

    let seats = vec![seat("a", false), seat("b", true), seat("c", false)];
    let ordered = order_seats("p", RouteStrategy::Ordered, &seats, None);
    assert_eq!(ordered, vec![0, 2, 1], "健康在前冷却在后，同组内保持原序");

    // Rotate 游标按 pool_id 独立递增
    let health = ModelHealth::new();
    let three = vec![seat("a", false), seat("b", false), seat("c", false)];
    assert_eq!(order_seats("pool-r", RouteStrategy::Rotate, &three, Some(&health)), vec![0, 1, 2]);
    assert_eq!(order_seats("pool-r", RouteStrategy::Rotate, &three, Some(&health)), vec![1, 2, 0]);
    assert_eq!(order_seats("pool-r", RouteStrategy::Rotate, &three, Some(&health)), vec![2, 0, 1]);
    assert_eq!(order_seats("other-pool", RouteStrategy::Rotate, &three, Some(&health)), vec![0, 1, 2]);
    // 无 health 时 Rotate 从 0 开始不推进
    assert_eq!(order_seats("pool-x", RouteStrategy::Rotate, &three, None), vec![0, 1, 2]);

    // Smart 按 usage/8 桶排，桶内保持原序
    let mut s0 = seat("s0", false);
    s0.usage_count = 7;
    let mut s1 = seat("s1", false);
    s1.usage_count = 0;
    assert_eq!(order_seats("p", RouteStrategy::Smart, &[s0.clone(), s1.clone()], None), vec![0, 1]);
    s0.usage_count = 8;
    assert_eq!(order_seats("p", RouteStrategy::Smart, &[s0, s1], None), vec![1, 0]);

    // Cheapest 未报价排最后，价格相同保持索引顺序
    let mut c0 = seat("c0", false);
    c0.price = Some(2.0);
    let mut c1 = seat("c1", false);
    c1.price = None;
    let mut c2 = seat("c2", false);
    c2.price = Some(1.0);
    assert_eq!(order_seats("p", RouteStrategy::Cheapest, &[c0, c1, c2], None), vec![2, 0, 1]);

    // SmallFirst 未知窗口视为最大
    let mut w0 = seat("w0", false);
    w0.context_window = Some(128_000);
    let mut w1 = seat("w1", false);
    w1.context_window = None;
    let mut w2 = seat("w2", false);
    w2.context_window = Some(32_000);
    assert_eq!(order_seats("p", RouteStrategy::SmallFirst, &[w0, w1, w2], None), vec![2, 0, 1]);

    // Fastest：前 4 次实测座位在前未测在后，第 5 次探测未测座位提前
    let fh = ModelHealth::new();
    let mut f0 = seat("f0", false);
    f0.ttft_ms = Some(100.0);
    f0.tps = Some(100.0);
    let f1 = seat("f1", false); // 未测
    let f_seats = vec![f0, f1];
    for tick in 1..=6 {
        let order = order_seats("fast-pool", RouteStrategy::Fastest, &f_seats, Some(&fh));
        if tick == 5 {
            assert_eq!(order, vec![1, 0], "第 5 次触发探测未测座位排第一");
        } else {
            assert_eq!(order, vec![0, 1], "第 {tick} 次正常按实测耗时排");
        }
    }
    assert_eq!(Seat::new("x").estimated_ms(), None);
    let low_tps = Seat { ttft_ms: Some(10.0), tps: Some(0.05), ..Seat::new("y") };
    assert_eq!(low_tps.estimated_ms(), None);

    assert!(status_may_retry(429) && status_may_retry(408) && status_may_retry(524) && status_may_retry(503));
    for code in [200, 301, 400, 401, 402, 403, 404, 413, 422, 451, 418, 599, 0] {
        assert!(!status_may_retry(code), "{code} 不应盲目重试");
    }
}

#[test]
fn model_health冷却速度采样与亲和过期() {
    ensure_home();
    let h = ModelHealth::new();
    h.mark_failed("k1", "r1");
    assert!(h.is_resting("k1"));
    let (secs1, reason) = h.rest_info("k1").unwrap();
    assert!((1..=60).contains(&secs1) && reason == "r1");
    h.mark_failed("k1", "r2");
    assert!(h.rest_info("k1").unwrap().0 > 60, "连续失败冷却升级");
    h.mark_failed("k2", "other");
    assert_eq!(h.active_rests().len(), 2);
    h.clear_rest("k1");
    assert!(!h.is_resting("k1") && h.is_resting("k2"));

    assert!(h.speed("s").is_none());
    for bad in [(f64::NAN, 10.0), (-1.0, 10.0), (10.0, 0.0), (10.0, -1.0), (f64::INFINITY, 10.0), (10.0, f64::NAN)] {
        h.record_speed("s", bad.0, bad.1);
    }
    assert!(h.speed("s").is_none(), "非法速度样本被忽略");
    h.record_speed("s", 100.0, 50.0);
    let snap = h.speed("s").unwrap();
    assert_eq!((snap.ttft_ms, snap.tps), (100.0, 50.0));

    h.stick("sess", "p/m");
    assert_eq!(h.stuck("sess", AFFINITY_TTL).as_deref(), Some("p/m"));
    assert_eq!(h.stuck("sess", Duration::ZERO), None, "零 TTL 立即过期并移除记录");
    assert_eq!(h.stuck("sess", AFFINITY_TTL), None);

    h.mark_success("k2");
    assert_eq!(h.usage_count("k2"), 1);
    assert!(!h.is_resting("k2"));
}

#[test]
fn 子角色校验边界与自建目录配额和去重() {
    ensure_home();
    for b in AgentRole::builtins() {
        assert!(b.builtin && b.validate().is_ok(), "内置角色 {:?} 应合法", b.id);
        assert_eq!(AgentRole::builtin(&b.id).unwrap().id, b.id);
    }
    assert_eq!(AgentRole::BUILTIN_IDS.len(), 5);
    assert!(AgentRole::builtin("missing").is_none());
    assert!(AgentRole::builtin(EXPLORE_ROLE).unwrap().read_only);

    let valid = AgentRole {
        id: "my-role_1".into(),
        name: "我的角色".into(),
        description: "说明".into(),
        instructions: "指令".into(),
        max_steps: Some(1),
        budget: Some(1000),
        max_depth: Some(0),
        tools: Some(vec![]),
        ..Default::default()
    };
    assert!(valid.validate().is_ok());
    assert_eq!(valid.tools, Some(vec![]));

    for bad_id in ["", "1abc", "-abc", "_abc", "Abc", "a-b.c", "含中文", &"a".repeat(33)] {
        assert!(AgentRole { id: bad_id.to_string(), ..valid.clone() }.validate().is_err(), "id {bad_id:?}");
    }
    assert!(AgentRole { id: "a".repeat(32), ..valid.clone() }.validate().is_ok());
    assert!(AgentRole { name: "  ".into(), ..valid.clone() }.validate().is_err());
    assert!(AgentRole { name: "带\n换行".into(), ..valid.clone() }.validate().is_err());
    assert!(AgentRole { name: "中".repeat(40), ..valid.clone() }.validate().is_ok());
    assert!(AgentRole { name: "中".repeat(41), ..valid.clone() }.validate().is_err());
    assert!(AgentRole { description: "a\nb".into(), ..valid.clone() }.validate().is_err());
    assert!(AgentRole { instructions: "字".repeat(4001), ..valid.clone() }.validate().is_err());

    for bad_tool in ["", "Bash", "my-tool", "tool.name", &"a".repeat(65)] {
        assert!(
            AgentRole { tools: Some(vec![bad_tool.to_string()]), ..valid.clone() }.validate().is_err(),
            "tool {bad_tool}"
        );
    }
    assert!(AgentRole { tools: Some(vec!["a".repeat(64), "tool_2".into()]), ..valid.clone() }.validate().is_ok());

    for (steps, ok) in [(0, false), (1, true), (1000, true), (1001, false)] {
        assert_eq!(AgentRole { max_steps: Some(steps), ..valid.clone() }.validate().is_ok(), ok);
    }
    for (budget, ok) in [(999, false), (1000, true)] {
        assert_eq!(AgentRole { budget: Some(budget), ..valid.clone() }.validate().is_ok(), ok);
    }
    for (depth, ok) in [(0, true), (5, true), (6, false)] {
        assert_eq!(AgentRole { max_depth: Some(depth), ..valid.clone() }.validate().is_ok(), ok);
    }
    assert!(AgentRole { revision: 0, ..valid.clone() }.validate().is_err());

    // same_content 忽略版本、builtin 和工具顺序，但不忽略工具集合差异
    let a = AgentRole { tools: Some(vec!["read".into(), "bash".into()]), revision: 1, builtin: false, ..valid.clone() };
    let mut b =
        AgentRole { tools: Some(vec!["bash".into(), "read".into()]), revision: 9, builtin: true, ..valid.clone() };
    assert!(a.same_content(&b));
    b.tools = Some(vec!["read".into()]);
    assert!(!a.same_content(&b));

    // check_custom_roles：内置占用、重复、无效不占名额、20 上限
    let mut custom = vec![
        AgentRole { id: EXPLORE_ROLE.into(), name: "撞内置".into(), ..valid.clone() },
        AgentRole { id: "BAD".into(), name: "非法".into(), ..valid.clone() },
    ];
    for i in 0..(MAX_CUSTOM_ROLES + 1) {
        custom.push(AgentRole { id: format!("role{i}"), name: format!("角色{i}"), ..valid.clone() });
    }
    custom.push(AgentRole { id: "role0".into(), name: "重复".into(), ..valid.clone() });
    let checks = check_custom_roles(&custom);
    assert!(checks[0].is_some(), "内置 ID 被占");
    assert!(checks[1].is_some(), "非法 ID");
    assert!(checks[2..2 + MAX_CUSTOM_ROLES].iter().all(Option::is_none), "非法角色不占 20 个名额");
    assert!(checks[2 + MAX_CUSTOM_ROLES].is_some(), "第 21 个有效角色超限");
    assert!(checks[2 + MAX_CUSTOM_ROLES + 1].is_some(), "重复 role0 被拒");

    assert!(NoRoles.custom_roles().is_empty());
}
