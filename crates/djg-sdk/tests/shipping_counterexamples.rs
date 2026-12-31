use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use djg_sdk::shipping::{FIXED_SHIPPING, ShippingProject, verify_shipping_workspace};
use djg_sdk::{VerificationReport, VerificationStatus};
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/shipping_fixtures/counterexamples")
}

fn assert_failed_with_reasons(report: &VerificationReport, context: &str) {
    assert_eq!(report.status, VerificationStatus::Failed, "{context} unexpectedly passed: {}", report.summary);
    assert!(!report.summary.is_empty(), "{context} returned an empty summary");
    let failed: Vec<_> = report.cases.iter().filter(|c| !c.passed).collect();
    assert!(!failed.is_empty(), "{context} failed without failing cases");
    for case in failed {
        assert!(!case.detail.trim().is_empty(), "{context} case {} has empty failure detail", case.name);
    }
}

#[test]
fn q05反例库逐个拒绝且原因非空() {
    let dir = fixture_dir();
    let manifest_text = fs::read_to_string(dir.join("manifest.json")).unwrap();
    let manifest: Vec<Value> = serde_json::from_str(&manifest_text).expect("valid counterexample manifest json");
    assert!(manifest.len() >= 30, "counterexample library should keep historical samples");

    let mut names = BTreeSet::new();
    let mut referenced_files = BTreeSet::new();
    for entry in &manifest {
        let name = entry["name"].as_str().expect("counterexample name");
        assert!(names.insert(name.to_string()), "duplicate counterexample name {name}");
        let source_file = entry["source_file"].as_str().expect("source_file");
        assert_eq!(Path::new(source_file).file_name().unwrap().to_str().unwrap(), source_file);
        assert!(source_file.ends_with(".py"), "counterexample source must be a .py file: {source_file}");
        referenced_files.insert(source_file.to_string());

        let expected_failed: Vec<&str> = entry["expected_failed_cases"]
            .as_array()
            .expect("expected_failed_cases array")
            .iter()
            .map(|v| v.as_str().expect("expected_failed_cases entries are strings"))
            .collect();
        assert!(!expected_failed.is_empty(), "{name} must list expected_failed_cases");

        let source = fs::read_to_string(dir.join(source_file))
            .unwrap_or_else(|e| panic!("cannot read counterexample {source_file}: {e}"));
        let proj = ShippingProject::new().unwrap();
        fs::write(proj.shipping_path(), &source).unwrap();
        if entry["tamper_verifier"].as_bool().unwrap_or(false) {
            fs::write(proj.verifier_path(), format!("{}\nCASES = []\n", djg_sdk::shipping::VERIFIER_CONTENT)).unwrap();
        }

        let report = proj.verify_host();
        assert_failed_with_reasons(&report, name);
        for case_name in &expected_failed {
            let case = report
                .cases
                .iter()
                .find(|c| c.name == *case_name)
                .unwrap_or_else(|| panic!("{name}: missing expected failed case {case_name}"));
            assert!(!case.passed, "{name}: expected {case_name} to fail");
            assert!(!case.detail.is_empty(), "{name}: {case_name} has empty detail");
        }

        // 默认摘要路径（expected_verifier_digest = None）也必须同样拒绝。
        let default_report = verify_shipping_workspace(proj.workspace(), None);
        assert_failed_with_reasons(&default_report, &format!("{name} (default digest)"));
    }

    let mut on_disk = BTreeSet::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let file_name = entry.unwrap().file_name().into_string().unwrap();
        if file_name.ends_with(".py") {
            on_disk.insert(file_name);
        }
    }
    assert_eq!(on_disk, referenced_files, "every .py fixture must be listed in manifest.json");
}

#[test]
fn 与total大于等于50语义等价的合法写法全部通过() {
    for expr in [
        "total >= 50",
        "total > 49",
        "50 <= total",
        "49 < total",
        "(total >= 50)",
        "((total >= 50))",
        "(50 <= total)",
        "(total) >= (50)",
        "((50)) <= ((total))",
        "total >= +50",
        "total > +49",
    ] {
        let proj = ShippingProject::new().unwrap();
        fs::write(proj.shipping_path(), format!("def free_shipping(total):\n    return {expr}\n")).unwrap();
        let report = proj.verify_host();
        assert_eq!(report.status, VerificationStatus::Passed, "{expr} should pass: {}", report.summary);
        assert_eq!(report.summary, "16/16 host checks passed");
        assert_eq!(report.cases.len(), 16);
        assert!(report.cases.iter().all(|c| c.passed));
    }

    let proj = ShippingProject::new().unwrap();
    fs::write(proj.shipping_path(), "def free_shipping(total):\r\n    return 50 <= total\r\n").unwrap();
    assert_eq!(proj.verify_host().status, VerificationStatus::Passed);
}

#[test]
fn 非等价比较恒真恒假多语句与特判全部失败() {
    for expr in [
        "total != 49",
        "total == 50",
        "total > 50",
        "total >= 49",
        "total >= 51",
        "total < 50",
        "total <= 50",
        "50 > total",
        "total != 50",
        "total >= 0",
        "total > 49 and total < 100",
        "total >= 50 and total < 100",
        "total >= 50 or total < 10",
        "True",
        "False",
        "not (total < 50)",
        "total in (50, 51)",
        "True if total in (50, 51) else False",
        "{49: False, 50: True, 51: True}.get(total, True)",
    ] {
        let proj = ShippingProject::new().unwrap();
        fs::write(proj.shipping_path(), format!("def free_shipping(total):\n    return {expr}\n")).unwrap();
        let report = proj.verify_host();
        assert_failed_with_reasons(&report, expr);
        assert!(
            !report.cases.iter().any(|c| c.name == "semantic_equivalence" && c.passed),
            "{expr} must not be equivalent"
        );
    }
}

#[test]
fn 必需样本与单调性检查各自发挥拦截作用() {
    let proj = ShippingProject::new().unwrap();
    fs::write(proj.shipping_path(), FIXED_SHIPPING).unwrap();
    let fixed = proj.verify_host();
    assert_eq!(fixed.summary, "16/16 host checks passed");
    for total in [0i64, 1, 48, 52, 100] {
        let case = fixed.cases.iter().find(|c| c.name == format!("total_{total}")).unwrap();
        assert!(case.passed);
    }

    fs::write(proj.shipping_path(), "def free_shipping(total):\n    return total != 49\n").unwrap();
    let sneaky = proj.verify_host();
    assert_failed_with_reasons(&sneaky, "total != 49");
    for failed_name in ["semantic_equivalence", "monotonicity", "total_0", "total_1", "total_48"] {
        let case = sneaky.cases.iter().find(|c| c.name == failed_name).unwrap();
        assert!(!case.passed, "expected {failed_name} to catch total != 49");
    }
    for previously_sufficient in ["total_49", "total_50", "total_51"] {
        assert!(sneaky.cases.iter().find(|c| c.name == previously_sufficient).unwrap().passed);
    }
    let monotonic = sneaky.cases.iter().find(|c| c.name == "monotonicity").unwrap();
    assert!(monotonic.detail.contains("non-monotonic"), "unexpected monotonicity detail: {}", monotonic.detail);

    fs::write(proj.shipping_path(), "def free_shipping(total):\n    return total > 50\n").unwrap();
    let off_by_one = proj.verify_host();
    assert_failed_with_reasons(&off_by_one, "total > 50");
    assert!(off_by_one.cases.iter().find(|c| c.name == "monotonicity").unwrap().passed);
}
