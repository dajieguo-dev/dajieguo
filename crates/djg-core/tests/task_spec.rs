//! 统一 `TaskRunSpec`、验证执行与纯验证等级的单元测试（全部使用临时目录，不碰真实数据目录）。

use std::path::{Path, PathBuf};
use std::time::Duration;

use djg_core::evidence::{VerificationCase, VerificationReport, VerificationStatus};
use djg_core::schedule::RunStatus;
use djg_core::task_spec::{
    BudgetSpec, CheckItemSpec, CommandCheckSpec, ExpectedFileSpec, ScopeSpec, TaskRunSummary, VerificationSpec,
    builtin_check_item, evaluate_verification, pure_verification_grade, register_task_scope,
};
use djg_core::{HarnessProfile, VerificationGrade};

fn temp_ws(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("djg-task-spec-{tag}-{}", djg_core::new_id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn cmd(program: &str, args: &[&str]) -> CommandCheckSpec {
    CommandCheckSpec {
        name: program.into(),
        program: program.into(),
        args: args.iter().map(|s| s.to_string()).collect(),
        expected_exit_code: 0,
        timeout_secs: 10,
        cwd: None,
    }
}

#[test]
fn validate_拒绝空验证集越界路径非法摘要和非法预算() {
    let ws = temp_ws("validate");
    assert!(VerificationSpec::default().validate(&ws).is_err(), "显式空验证集必须报错");
    let outside_cwd = VerificationSpec {
        commands: vec![CommandCheckSpec { cwd: Some(PathBuf::from("..")), ..cmd("echo", &["hi"]) }],
        ..VerificationSpec::default()
    };
    assert!(outside_cwd.validate(&ws).is_err(), "cwd 越界必须拒绝");

    let escape_file = VerificationSpec {
        expected_files: vec![ExpectedFileSpec::must_be_nonempty("../escape.txt")],
        ..VerificationSpec::default()
    };
    assert!(escape_file.validate(&ws).is_err(), "../ 越界必须拒绝");
    let abs_file = VerificationSpec {
        expected_files: vec![ExpectedFileSpec::must_be_nonempty(ws.join("a.txt"))],
        ..VerificationSpec::default()
    };
    assert!(abs_file.validate(&ws).is_err(), "绝对路径预期文件必须拒绝");

    for bad in ["abcd", &"z".repeat(64), &"a".repeat(63)] {
        let mut f = ExpectedFileSpec::must_be_nonempty("a.txt");
        f.sha256 = Some(bad.to_string());
        let spec = VerificationSpec { expected_files: vec![f], ..VerificationSpec::default() };
        assert!(spec.validate(&ws).is_err(), "非法 sha256 必须拒绝: {bad}");
    }
    for micros in [0, -5] {
        assert!(BudgetSpec { budget_micros: Some(micros), ..BudgetSpec::default() }.validate().is_err());
    }
    assert!(BudgetSpec { token_budget: Some(0), ..BudgetSpec::default() }.validate().is_err());
    assert!(ScopeSpec { allowed_hosts: Some(vec![" ".into()]), ..ScopeSpec::default() }.validate().is_err());

    // 符号链接指向工作区外同样拒绝。
    #[cfg(unix)]
    {
        let outside_dir = temp_ws("validate-outside");
        std::os::unix::fs::symlink(&outside_dir, ws.join("link")).unwrap();
        let symlink_spec = VerificationSpec {
            expected_files: vec![ExpectedFileSpec::must_be_nonempty("link/secret.txt")],
            ..VerificationSpec::default()
        };
        assert!(symlink_spec.validate(&ws).is_err(), "符号链接越界必须拒绝");
        let _ = std::fs::remove_dir_all(outside_dir);
    }
    let _ = std::fs::remove_dir_all(ws);
}

#[test]
fn 旧格式序列化向后兼容且只增可选字段() {
    let task_json =
        serde_json::json!({"id":"t1","name":"n","prompt":"p","schedule":{"kind":"daily","hour":9,"minute":0}});
    let task: djg_core::schedule::Task = serde_json::from_value(task_json).unwrap();
    assert!(task.task_spec.is_none());
    let serialized = serde_json::to_string(&task).unwrap();
    assert!(!serialized.contains("task_spec"), "None 的可选字段不应落盘");
    let meta: djg_core::SessionMeta = serde_json::from_value(serde_json::json!({
        "id": "s1", "title": "t", "workspace": "/tmp", "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now()
    }))
    .unwrap();
    assert!(meta.run_budget.is_none());
    let _ = task;
}

#[tokio::test]
async fn 文件断言各种组合与二进制文本限制() {
    let ws = temp_ws("files");
    std::fs::write(ws.join("ok.txt"), "hello world\n").unwrap();
    std::fs::write(ws.join("empty.txt"), "").unwrap();
    std::fs::write(ws.join("bin.dat"), [0xff, 0xfe, 0x00]).unwrap();

    let mut sha_ok = ExpectedFileSpec::must_be_nonempty("ok.txt");
    sha_ok.sha256 = Some(djg_core::sha256_file_hex(&ws.join("ok.txt")).unwrap());
    sha_ok.contains = vec!["world".into()];
    sha_ok.not_contains = vec!["bad".into()];

    let spec = VerificationSpec {
        expected_files: vec![
            sha_ok,
            ExpectedFileSpec {
                path: PathBuf::from("optional.txt"),
                must_exist: false,
                ..ExpectedFileSpec::must_be_nonempty("x")
            },
        ],
        ..VerificationSpec::default()
    };
    let report = evaluate_verification(&spec, &ws, None, Duration::from_secs(5)).await;
    assert_eq!(report.status, VerificationStatus::Passed, "{report:?}");

    let mut cases = Vec::new();
    for mut f in [
        ExpectedFileSpec::must_be_nonempty("missing.txt"),
        ExpectedFileSpec {
            path: "empty.txt".into(),
            non_empty: true,
            ..ExpectedFileSpec::must_be_nonempty("empty.txt")
        },
    ] {
        f.must_exist = true;
        cases.push(f);
    }
    let mut bad_text = ExpectedFileSpec::must_be_nonempty("ok.txt");
    bad_text.contains = vec!["not-present".into()];
    bad_text.not_contains = vec!["hello".into()];
    let mut binary_contains = ExpectedFileSpec::must_be_nonempty("bin.dat");
    binary_contains.contains = vec!["x".into()];
    let mut bad_sha = ExpectedFileSpec::must_be_nonempty("ok.txt");
    bad_sha.sha256 = Some("0".repeat(64));
    cases.extend([bad_text, binary_contains, bad_sha]);
    let report = evaluate_verification(
        &VerificationSpec { expected_files: cases, ..VerificationSpec::default() },
        &ws,
        None,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(report.status, VerificationStatus::Failed);
    assert!(report.cases.iter().all(|c| !c.passed));
    assert!(report.cases.iter().any(|c| c.detail.contains("UTF-8")));
    let _ = std::fs::remove_dir_all(ws);
}

#[tokio::test]
async fn 命令退出码超时与进程清理() {
    let ws = temp_ws("cmds");
    #[cfg(unix)]
    let pass = cmd("sh", &["-c", "echo out; printf err >&2; exit 0"]);
    #[cfg(windows)]
    let pass = cmd("cmd", &["/C", "echo out"]);
    let report = evaluate_verification(
        &VerificationSpec { commands: vec![pass], ..VerificationSpec::default() },
        &ws,
        None,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(report.status, VerificationStatus::Passed, "{report:?}");

    #[cfg(unix)]
    let mut fail = cmd("sh", &["-c", "exit 7"]);
    #[cfg(windows)]
    let mut fail = cmd("cmd", &["/C", "exit 7"]);
    fail.expected_exit_code = 7;
    let report = evaluate_verification(
        &VerificationSpec { commands: vec![fail.clone()], ..VerificationSpec::default() },
        &ws,
        None,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(report.status, VerificationStatus::Passed, "预期非 0 退出码匹配也应通过");
    fail.expected_exit_code = 0;
    let report = evaluate_verification(
        &VerificationSpec { commands: vec![fail], ..VerificationSpec::default() },
        &ws,
        None,
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(report.status, VerificationStatus::Failed);

    // 超时命令派生孙进程并写心跳文件：超时后心跳必须停止增长（进程组被清理）。
    #[cfg(unix)]
    {
        let marker = ws.join("heartbeat.log");
        let mut timeout_cmd =
            cmd("sh", &["-c", "(while true; do echo tick >> heartbeat.log; sleep 0.1; done) & sleep 30"]);
        timeout_cmd.timeout_secs = 1;
        let start = std::time::Instant::now();
        let report = evaluate_verification(
            &VerificationSpec { commands: vec![timeout_cmd], ..VerificationSpec::default() },
            &ws,
            None,
            Duration::from_secs(8),
        )
        .await;
        assert_eq!(report.status, VerificationStatus::NeedsReview, "{report:?}");
        assert!(start.elapsed() < Duration::from_secs(6), "超时杀进程不应卡住");
        tokio::time::sleep(Duration::from_millis(400)).await;
        let len1 = std::fs::metadata(&marker).map(|m| m.len()).unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let len2 = std::fs::metadata(&marker).map(|m| m.len()).unwrap_or(0);
        assert_eq!(len1, len2, "超时后孙进程仍在写心跳，说明进程组未清理干净");
    }
    let _ = std::fs::remove_dir_all(ws);
}

#[tokio::test]
async fn 命令不存在与检查项未知均为需人工检查而非默认通过() {
    let ws = temp_ws("review");
    let missing_cmd = cmd("djg-definitely-not-existing-program-xyz", &[]);
    let spec = VerificationSpec {
        commands: vec![missing_cmd],
        check_items: vec![CheckItemSpec { id: "unknown_check_xyz".into(), params: serde_json::json!({}) }],
        ..VerificationSpec::default()
    };
    let report = evaluate_verification(&spec, &ws, None, Duration::from_secs(5)).await;
    assert_eq!(report.status, VerificationStatus::NeedsReview, "{report:?}");
    assert_eq!(pure_verification_grade(&report), VerificationGrade::NeedsReview);
    assert_eq!(pure_verification_grade(&VerificationReport::unverified()), VerificationGrade::Unverified);
    assert_eq!(pure_verification_grade(&VerificationReport::passed("ok", Vec::new())), VerificationGrade::Passed);
    let _ = std::fs::remove_dir_all(ws);
}

#[tokio::test]
async fn 自定义检查注册表与内置检查器可用() {
    let ws = temp_ws("checks");
    std::fs::write(ws.join("data.json"), "{\"a\": 1}").unwrap();
    std::fs::write(ws.join("clean.txt"), "hello\n").unwrap();
    std::fs::write(ws.join("conflict.txt"), "<<<<<<< HEAD\na\n=======\nb\n>>>>>>> other\n").unwrap();

    let custom = |id: &str, _params: &serde_json::Value, _ws: &Path| -> Option<VerificationCase> {
        if id == "always_ok" {
            Some(VerificationCase {
                name: "always_ok".into(),
                passed: true,
                detail: "host ok".into(),
                ..Default::default()
            })
        } else {
            None
        }
    };
    let spec = VerificationSpec {
        check_items: vec![
            CheckItemSpec { id: "json_valid".into(), params: serde_json::json!({"path": "data.json"}) },
            CheckItemSpec { id: "text_file_nonempty".into(), params: serde_json::json!({"path": "clean.txt"}) },
            CheckItemSpec { id: "always_ok".into(), params: serde_json::json!({}) },
        ],
        ..VerificationSpec::default()
    };
    let report = evaluate_verification(&spec, &ws, Some(&custom), Duration::from_secs(5)).await;
    assert_eq!(report.status, VerificationStatus::Passed, "{report:?}");

    assert!(
        builtin_check_item("no_conflict_markers", &serde_json::json!({"paths": ["clean.txt"]}), &ws).unwrap().passed
    );
    assert!(
        !builtin_check_item("no_conflict_markers", &serde_json::json!({"paths": ["conflict.txt"]}), &ws)
            .unwrap()
            .passed
    );
    let _ = std::fs::remove_dir_all(ws);
}

#[test]
fn 纯验证等级不依赖执行终态_summary_区分执行失败与未验证() {
    let failed_exec = TaskRunSummary::new(
        "s".into(),
        uuid::Uuid::new_v4(),
        RunStatus::Failed,
        Some(djg_core::FailureKind::Unknown),
        Some("boom".into()),
        VerificationReport::unverified(),
        0,
        None,
    );
    assert_eq!(failed_exec.status, RunStatus::Failed);
    assert_eq!(failed_exec.grade, VerificationGrade::Unverified);
    assert!(!failed_exec.is_delivered());

    // 即使执行 Failed，若报告 Passed，纯等级也是 Passed（合并方按需在更高层处理冲突）。
    let passed = VerificationReport::passed("ok", Vec::new());
    let s = TaskRunSummary::new("s".into(), uuid::Uuid::new_v4(), RunStatus::Done, None, None, passed, 1, None);
    assert_eq!(s.grade, VerificationGrade::Passed);
    assert!(s.is_delivered());
}

#[test]
fn 会话级预算叠加与范围注册不影响其他根会话() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _guard = rt.enter();
    let harness = djg_core::Harness::builder(rt.handle().clone()).build();
    let mut meta: djg_core::SessionMeta = serde_json::from_value(serde_json::json!({
        "id": "s-budget", "title": "t", "workspace": "/tmp", "created_at": chrono::Utc::now(), "updated_at": chrono::Utc::now()
    }))
    .unwrap();
    meta.run_budget = Some(BudgetSpec {
        max_steps: Some(7),
        timeout_secs: Some(12),
        max_parallel_tools: Some(2),
        token_budget: Some(5000),
        budget_micros: None,
    });
    let settings = harness.settings_for(&meta);
    assert_eq!(settings.max_steps, 7);
    assert_eq!(settings.turn_timeout_secs, 12);
    assert_eq!(settings.max_parallel_tools, 2);
    assert_eq!(settings.session_token_budget, Some(5000));
    // 全局更严格时保持更严格者。
    let global_tight = harness.settings();
    meta.run_budget =
        Some(BudgetSpec { timeout_secs: Some(global_tight.turn_timeout_secs.max(99_999)), ..BudgetSpec::default() });
    if global_tight.turn_timeout_secs > 0 {
        assert_eq!(harness.settings_for(&meta).turn_timeout_secs, global_tight.turn_timeout_secs);
    }

    let root_a = format!("scope-a-{}", djg_core::new_id());
    let root_b = format!("scope-b-{}", djg_core::new_id());
    let g = register_task_scope(&root_a, ScopeSpec::default());
    assert!(djg_core::task_spec::task_scope_for_root(&root_a).is_some());
    assert!(djg_core::task_spec::task_scope_for_root(&root_b).is_none());
    drop(g);
    assert!(djg_core::task_spec::task_scope_for_root(&root_a).is_none());
    rt.shutdown_timeout(Duration::from_secs(1));
}

#[test]
fn plan_execute_verify_说明如实声明不附带验证器且格式无新增字段() {
    let p = HarnessProfile::builtin_plan_execute_verify();
    let desc = p.description();
    assert!(desc.contains("不附带独立验证器"), "{desc}");
    assert!(desc.contains("VerificationSpec") && desc.contains("未验证"));
    let json = serde_json::to_value(&p).unwrap();
    assert!(json.get("description").is_none(), "description 不能落盘进 Profile JSON");
}
