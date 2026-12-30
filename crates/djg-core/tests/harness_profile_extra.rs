//! `harness_profile` 公开 API 的序列化、校验、交集与设置收窄边界测试。

use std::collections::BTreeSet;

use djg_core::{
    HARNESS_PROFILE_VERSION, HarnessProfile, MAX_PROFILE_PARALLEL_TOOLS, MAX_PROFILE_STEPS, RuntimeSettings,
};
use serde_json::json;

fn names(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn bare(name: &str, allow: Option<BTreeSet<String>>) -> HarnessProfile {
    HarnessProfile {
        version: HARNESS_PROFILE_VERSION,
        name: name.to_owned(),
        driver: None,
        allow_tools: allow,
        deny_tools: BTreeSet::new(),
        confirm_tools: BTreeSet::new(),
        max_steps: None,
        max_parallel_tools: None,
    }
}

#[test]
fn serde_distinguishes_omitted_null_and_empty_allow_tools() {
    let bare_profile: HarnessProfile = serde_json::from_value(json!({"version": 1, "name": "bare"})).unwrap();
    assert_eq!(bare_profile.allow_tools, None);
    assert!(bare_profile.allows_tool("bash"));
    let value = serde_json::to_value(&bare_profile).unwrap();
    for key in ["driver", "allow_tools", "deny_tools", "confirm_tools", "max_steps", "max_parallel_tools"] {
        assert!(value.get(key).is_none(), "默认值字段不应序列化：{key}");
    }

    let null_allow: HarnessProfile =
        serde_json::from_value(json!({"version": 1, "name": "null", "allow_tools": null})).unwrap();
    assert_eq!(null_allow.allow_tools, None);

    let empty_allow: HarnessProfile =
        serde_json::from_value(json!({"version": 1, "name": "none", "allow_tools": []})).unwrap();
    assert_eq!(empty_allow.allow_tools, Some(BTreeSet::new()));
    assert!(!empty_allow.allows_tool("read"));
    let encoded = serde_json::to_value(&empty_allow).unwrap();
    assert_eq!(encoded["allow_tools"], json!([]));
    let roundtrip: HarnessProfile = serde_json::from_value(encoded).unwrap();
    assert_eq!(roundtrip, empty_allow);

    let sorted: HarnessProfile =
        serde_json::from_value(json!({"version": 1, "name": "s", "allow_tools": ["read", "grep", "read"]})).unwrap();
    assert_eq!(serde_json::to_value(&sorted).unwrap()["allow_tools"], json!(["grep", "read"]));
}

#[test]
fn serde_rejects_missing_version_unknown_fields_and_wrong_types() {
    assert!(serde_json::from_value::<HarnessProfile>(json!({"name": "no-version"})).is_err());
    assert!(serde_json::from_value::<HarnessProfile>(json!({"version": "1", "name": "s"})).is_err());
    assert!(serde_json::from_value::<HarnessProfile>(json!({"version": 1, "name": "s", "max_steps": -1})).is_err());
    for extra in [
        json!({"sandbox": "danger-full-access"}),
        json!({"api_key": "secret"}),
        json!({"base_url": "https://example.invalid"}),
        json!({"tools": ["bash"]}),
    ] {
        let mut object = serde_json::Map::new();
        object.insert("version".into(), json!(1));
        object.insert("name".into(), json!("bad"));
        for (k, v) in extra.as_object().unwrap() {
            object.insert(k.clone(), v.clone());
        }
        assert!(serde_json::from_value::<HarnessProfile>(serde_json::Value::Object(object)).is_err());
    }
}

#[test]
fn valid_tool_name_and_per_set_validation_fields() {
    for good in ["read", "mcp__srv:tool.name-2", "工具_甲", "_x", "ns/tool"] {
        assert!(HarnessProfile::valid_tool_name(good), "应接受工具名：{good:?}");
    }
    for bad in ["", " read", "read ", "a b", "a\tb", "a\nb", "a,b", "a*b", "a?b", "a[b", "a]b", "a\0b", "a\r\nb"] {
        assert!(!HarnessProfile::valid_tool_name(bad), "应拒绝工具名：{bad:?}");
    }

    for (field, mut p) in [
        ("allow_tools", bare("a", Some(names(&["read", "bad name"])))),
        ("deny_tools", bare("d", None)),
        ("confirm_tools", bare("c", None)),
    ] {
        if field == "deny_tools" {
            p.deny_tools.insert("bad,name".into());
        }
        if field == "confirm_tools" {
            p.confirm_tools.insert("bad*name".into());
        }
        let err = p.validate(&[]).unwrap_err();
        assert_eq!(err.field, field);
        assert_eq!(err.to_string(), format!("{field}: invalid tool name"));
    }
}

#[test]
fn validate_checks_fields_in_order_and_limit_boundaries() {
    let mut p = bare("ok", None);
    p.version = 0;
    p.name = "  ".into();
    p.driver = Some("".into());
    p.allow_tools = Some(names(&["bad name"]));
    p.max_steps = Some(0);
    assert_eq!(p.validate(&["known"]).unwrap_err().field, "version");

    p.version = HARNESS_PROFILE_VERSION;
    assert_eq!(p.validate(&["known"]).unwrap_err().field, "name");
    p.name = "name".into();
    p.driver = Some("  \t".into());
    assert_eq!(p.validate(&["known"]).unwrap_err().field, "driver");

    p.allow_tools = None;
    p.max_steps = None;
    p.driver = Some("custom".into());
    assert_eq!(p.validate(&["default"]).unwrap_err().field, "driver");
    assert!(p.validate(&[]).is_ok(), "空驱动表表示跳过驱动白名单检查");

    let mut limits = bare("limits", None);
    for ok_steps in [1, MAX_PROFILE_STEPS] {
        limits.max_steps = Some(ok_steps);
        assert!(limits.validate(&[]).is_ok());
    }
    for bad_steps in [0, MAX_PROFILE_STEPS + 1] {
        limits.max_steps = Some(bad_steps);
        assert_eq!(limits.validate(&[]).unwrap_err().field, "max_steps");
    }
    limits.max_steps = None;

    for ok_parallel in [1, MAX_PROFILE_PARALLEL_TOOLS] {
        limits.max_parallel_tools = Some(ok_parallel);
        assert!(limits.validate(&[]).is_ok());
    }
    for bad_parallel in [0, MAX_PROFILE_PARALLEL_TOOLS + 1] {
        limits.max_parallel_tools = Some(bad_parallel);
        let err = limits.validate(&[]).unwrap_err();
        assert_eq!(err.field, "max_parallel_tools");
        let _: &dyn std::error::Error = &err;
    }
}

#[test]
fn allows_tool_deny_priority_and_case_sensitivity() {
    let mut p = bare("tools", None);
    p.deny_tools = names(&["bash"]);
    assert!(p.allows_tool("read"));
    assert!(!p.allows_tool("bash"));

    p.allow_tools = Some(names(&["read", "bash", "Read"]));
    assert!(p.allows_tool("read"));
    assert!(p.allows_tool("Read"));
    assert!(!p.allows_tool("READ"), "工具名比较区分大小写");
    assert!(!p.allows_tool("bash"), "deny_tools 优先于 allow_tools");
    assert!(!p.allows_tool("edit"));

    p.allow_tools = Some(BTreeSet::new());
    assert!(!p.allows_tool("read"));
}

#[test]
fn restrict_allow_handles_none_some_and_empty_combinations() {
    let a = names(&["read", "grep"]);
    let b = names(&["grep", "edit"]);
    let with_a = bare("a", Some(a.clone()));

    assert_eq!(with_a.restrict_allow(None), Some(a.clone()));
    assert_eq!(with_a.restrict_allow(Some(&b)), Some(names(&["grep"])));
    assert_eq!(with_a.restrict_allow(Some(&BTreeSet::new())), Some(BTreeSet::new()));
    assert_eq!(bare("none", None).restrict_allow(None), None);
    assert_eq!(bare("none", None).restrict_allow(Some(&b)), Some(b));
    assert_eq!(bare("none", None).restrict_allow(Some(&BTreeSet::new())), Some(BTreeSet::new()));
}

#[test]
fn intersect_unions_denies_and_confirms_and_left_biases_driver() {
    let mut left = bare("left", Some(names(&["read", "grep", "edit"])));
    left.driver = Some("driver-a".into());
    left.deny_tools = names(&["blocked-a"]);
    left.confirm_tools = names(&["confirm-a"]);
    left.max_steps = Some(30);
    left.max_parallel_tools = None;

    let mut right = bare("right", Some(names(&["grep", "write"])));
    right.driver = Some("driver-b".into());
    right.deny_tools = names(&["blocked-b"]);
    right.confirm_tools = names(&["confirm-b"]);
    right.max_steps = Some(12);
    right.max_parallel_tools = Some(6);

    let merged = left.intersect(&right);
    assert_eq!(merged.name, "left+right");
    assert_eq!(merged.version, HARNESS_PROFILE_VERSION);
    assert_eq!(merged.driver.as_deref(), Some("driver-a"));
    assert_eq!(merged.allow_tools, Some(names(&["grep"])));
    assert_eq!(merged.deny_tools, names(&["blocked-a", "blocked-b"]));
    assert_eq!(merged.confirm_tools, names(&["confirm-a", "confirm-b"]));
    assert_eq!((merged.max_steps, merged.max_parallel_tools), (Some(12), Some(6)));

    assert!(merged.allows_tool("grep"));
    for tool in ["read", "edit", "write", "blocked-a", "blocked-b", "other"] {
        assert!(!merged.allows_tool(tool), "交集与差集都应拒绝：{tool}");
        assert!(!right.intersect(&left).allows_tool(tool), "工具收窄结果应与顺序无关：{tool}");
    }

    let no_driver_left = left.intersect(&bare("other-driver", None));
    assert_eq!(no_driver_left.driver.as_deref(), Some("driver-a"));
    let right_driver = bare("none", None).intersect(&right);
    assert_eq!(right_driver.driver.as_deref(), Some("driver-b"));
    assert_eq!(right_driver.allow_tools, right.allow_tools);
    assert_eq!(right_driver.max_parallel_tools, Some(6));

    let explicit_empty = left.intersect(&bare("empty", Some(BTreeSet::new())));
    assert_eq!(explicit_empty.allow_tools, Some(BTreeSet::new()));
    assert!(explicit_empty.validate(&["driver-a"]).is_ok());
}

#[test]
fn restrict_settings_only_narrows_steps_and_parallelism() {
    let mut settings = RuntimeSettings {
        max_steps: 100,
        max_parallel_tools: 10,
        max_model_requests: 7,
        tool_output_limit: 12345,
        idle_timeout_secs: 99,
        ..Default::default()
    };
    let p = HarnessProfile { max_steps: Some(30), max_parallel_tools: Some(4), ..bare("limits", None) };
    p.restrict_settings(&mut settings);
    assert_eq!(settings.max_steps, 30);
    assert_eq!(settings.max_parallel_tools, 4);
    assert_eq!(settings.max_model_requests, 7);
    assert_eq!(settings.tool_output_limit, 12345);
    assert_eq!(settings.idle_timeout_secs, 99);

    settings.max_steps = 5;
    settings.max_parallel_tools = 2;
    p.restrict_settings(&mut settings);
    assert_eq!((settings.max_steps, settings.max_parallel_tools), (5, 2), "不能提高宿主已有的更小限额");

    let none_limits = bare("unbounded", None);
    none_limits.restrict_settings(&mut settings);
    assert_eq!((settings.max_steps, settings.max_parallel_tools), (5, 2));
}

#[test]
fn builtins_roundtrip_and_driver_whitelist() {
    let minimal = HarnessProfile::builtin_minimal();
    let reviewer = HarnessProfile::builtin_reviewer();
    let pev = HarnessProfile::builtin_plan_execute_verify();
    for p in [&minimal, &reviewer, &pev] {
        let roundtrip: HarnessProfile = serde_json::from_value(serde_json::to_value(p).unwrap()).unwrap();
        assert_eq!(&roundtrip, p);
    }
    assert!(minimal.allow_tools.as_ref().is_some_and(|s| s.contains("ls") && !s.contains("list")));
    assert_eq!(reviewer.driver.as_deref(), Some("reviewer"));
    assert!(reviewer.validate(&["reviewer", "default"]).is_ok());
    assert_eq!(reviewer.validate(&["default"]).unwrap_err().field, "driver");
    assert!(minimal.validate(&["default"]).is_ok(), "driver 为 None 时不检查白名单");
    assert_eq!(pev.allow_tools, None);
    assert!(pev.confirm_tools.contains("bash"));
}
