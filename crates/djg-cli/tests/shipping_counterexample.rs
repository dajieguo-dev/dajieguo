//! 运费场景离线独立验证反例在 CLI 测试层回归，同时核对 `djg demo` 两种模式不受影响。
use std::fs;
use std::process::Command;

use djg_sdk::VerificationStatus;
use djg_sdk::shipping::{BROKEN_SHIPPING, FIXED_SHIPPING, ShippingProject, verify_shipping_workspace};

#[test]
fn cli层运费验证拒绝total不等于49与相关反例() {
    for source in [
        "def free_shipping(total):\n    return total != 49\n",
        "def free_shipping(total):\n    return total == 50\n",
        "def free_shipping(total):\n    return total >= 50 and total < 100\n",
        "def free_shipping(total):\n    return True\n",
        "def free_shipping(total):\n    if total == 49:\n        return False\n    return total >= 50\n",
        BROKEN_SHIPPING,
    ] {
        let proj = ShippingProject::new().unwrap();
        fs::write(proj.shipping_path(), source).unwrap();

        for report in [proj.verify_host(), verify_shipping_workspace(proj.workspace(), None)] {
            assert_eq!(report.status, VerificationStatus::Failed, "counterexample must fail: {source}");
            assert!(!report.summary.is_empty());
            assert!(report.cases.iter().any(|c| !c.passed));
            assert!(report.cases.iter().filter(|c| !c.passed).all(|c| !c.detail.is_empty()));
        }
    }

    let proj = ShippingProject::new().unwrap();
    fs::write(proj.shipping_path(), FIXED_SHIPPING).unwrap();
    let fixed = proj.verify_host();
    assert_eq!(fixed.status, VerificationStatus::Passed, "valid fix must pass: {}", fixed.summary);
    assert_eq!(fixed.summary, "16/16 host checks passed");

    fs::write(proj.verifier_path(), "CASES = []\n").unwrap();
    let tampered = proj.verify_host();
    assert_eq!(tampered.status, VerificationStatus::Failed);
    assert!(tampered.cases.iter().any(|c| c.name == "verifier_integrity" && !c.passed));
}

#[test]
fn cli离线演示两种模式仍正常完成() {
    let root = std::env::temp_dir()
        .join(format!("djg-cli-shipping-demo-{}", djg_sdk::shipping::MODEL_ID))
        .join(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos().to_string());
    fs::create_dir_all(&root).unwrap();
    for args in [&["demo"][..], &["demo", "--auto"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_djg"))
            .env("DAJIEGUO_HOME", root.join("unused-home"))
            .env("TMPDIR", &root)
            .env("TMP", &root)
            .env("TEMP", &root)
            .current_dir(&root)
            .args(args)
            .output()
            .expect("run djg demo");
        assert!(output.status.success(), "{args:?} failed: {}", String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("1/3") && stdout.contains("2/3") && stdout.contains("3/3"), "{args:?}: {stdout}");
    }
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0, "demo must clean its temp dirs");
    fs::remove_dir_all(&root).unwrap();
}
