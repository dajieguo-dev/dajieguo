use std::path::{Path, PathBuf};

use djg_core::SandboxMode;
use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};
use djg_plugins::sandbox::{BubblewrapSandbox, SeatbeltSandbox, detect_sandbox};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("djg-plugins-{tag}-{}", djg_core::new_id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spec(dir: &Path) -> CommandSpec {
    CommandSpec {
        program: "/usr/bin/touch".into(),
        args: vec!["probe".into()],
        cwd: dir.to_path_buf(),
        env: vec![("KEEP_ME".into(), "1".into())],
    }
}

#[test]
fn 沙箱自动探测名称与平台一致() {
    let temp = TempDir::new("detect");
    let sb = detect_sandbox(temp.0.join("app-home"));
    #[cfg(windows)]
    let _ = &sb;
    #[cfg(target_os = "macos")]
    assert_eq!(sb.name(), "seatbelt");
    #[cfg(target_os = "linux")]
    assert_eq!(sb.name(), "bwrap");

    let bwrap = BubblewrapSandbox::detect(temp.0.join("bwrap-home"));
    assert_eq!(bwrap.name(), "bwrap");
    #[cfg(not(target_os = "linux"))]
    {
        assert!(!bwrap.available());
        let policy = SandboxPolicy {
            mode: SandboxMode::WorkspaceWrite,
            workspace: temp.0.clone(),
            extra_writable: vec![],
            extra_protected: vec![],
            network: false,
        };
        let expected = spec(&temp.0);
        let wrapped = bwrap.wrap(expected.clone(), &policy);
        assert_eq!(
            (wrapped.program, wrapped.args, wrapped.cwd, wrapped.env),
            (expected.program, expected.args, expected.cwd, expected.env)
        );
    }
}

#[test]
fn seatbelt包装策略参数覆盖保护目录与联网开关() {
    let temp = TempDir::new("seatbelt-policy");
    let root = temp.0.canonicalize().unwrap();
    let ws = root.join("ws");
    let extra_write = root.join("extra-write");
    let extra_prot = root.join("extra-prot");
    let app_home = root.join("app-home");
    std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
    std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();
    std::fs::create_dir_all(&extra_write).unwrap();
    std::fs::create_dir_all(&extra_prot).unwrap();

    let sandbox = SeatbeltSandbox::detect(app_home.clone());
    let policy = SandboxPolicy {
        mode: SandboxMode::WorkspaceWrite,
        workspace: ws.clone(),
        extra_writable: vec![extra_write.clone()],
        extra_protected: vec![extra_prot.clone()],
        network: false,
    };
    let wrapped = sandbox.wrap(spec(&ws), &policy);
    if !sandbox.available() {
        let expected = spec(&ws);
        assert_eq!(
            (wrapped.program, wrapped.args, wrapped.cwd, wrapped.env),
            (expected.program, expected.args, expected.cwd, expected.env),
            "沙箱不可用时原样返回命令"
        );
        return;
    }

    assert_eq!(sandbox.name(), "seatbelt");
    assert_eq!(wrapped.program, "/usr/bin/sandbox-exec");
    assert_eq!(wrapped.cwd, ws);
    assert_eq!(wrapped.env.iter().find(|(k, _)| k == "DAJIEGUO_SANDBOX").map(|(_, v)| v.as_str()), Some("seatbelt"));
    assert_eq!(wrapped.env.iter().find(|(k, _)| k == "KEEP_ME").map(|(_, v)| v.as_str()), Some("1"));

    let separator = wrapped.args.iter().position(|a| a == "--").expect("应有 -- 分隔策略与命令");
    assert_eq!(&wrapped.args[separator + 1..], ["/usr/bin/touch", "probe"]);
    assert_eq!(wrapped.args[0], "-p");
    let rules = &wrapped.args[1];
    assert!(rules.contains("(allow file-read*)"), "整盘可读但敏感路径后段拒绝");
    assert!(rules.contains("deny file-write*"), "工作区写模式下仍有受保护子路径");
    assert!(!rules.contains("(allow network-outbound)"), "network=false 不应放行网络");
    assert!(rules.contains("(deny system-fcntl (fcntl-command 80 110))"));

    let params: Vec<&String> = wrapped.args.iter().filter(|a| a.starts_with("-D")).collect();
    assert!(params.iter().any(|p| p.as_str() == format!("-DPROTECTED_0={}", ws.join(".git/hooks").display()).as_str()));
    assert!(
        params.iter().any(|p| p.as_str() == format!("-DPROTECTED_1={}", ws.join(".git/config").display()).as_str())
    );
    assert!(
        params.iter().any(|p| p.contains(extra_prot.to_string_lossy().as_ref()) && p.starts_with("-DEXTRA_PROTECTED_"))
    );
    assert!(params.iter().any(|p| p.contains(&extra_write.to_string_lossy().to_string())));
    for sensitive in ["credentials.json", "sessions", "config", "network", "sync", "workbench"] {
        let expected = format!("={}", app_home.join(sensitive).display());
        assert!(params.iter().any(|p| p.ends_with(&expected)), "敏感路径参数缺少 {sensitive}");
    }

    let online = SandboxPolicy { network: true, ..policy.clone() };
    let wrapped_online = sandbox.wrap(spec(&ws), &online);
    assert!(wrapped_online.args[1].contains("(allow network-outbound)"));

    let readonly = SandboxPolicy { mode: SandboxMode::ReadOnly, network: true, ..policy };
    let wrapped_ro = sandbox.wrap(spec(&ws), &readonly);
    assert!(wrapped_ro.args[1].contains("READONLY_WORKSPACE"));
    assert!(wrapped_ro.args.iter().any(|a| a == &format!("-DREADONLY_WORKSPACE={}", ws.display())));
}

#[test]
fn seatbelt执行时额外保护路径可读不可写() {
    let temp = TempDir::new("seatbelt-exec");
    let root = temp.0.canonicalize().unwrap();
    let ws = root.join("ws");
    let guarded = root.join("guarded");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&guarded).unwrap();
    std::fs::write(guarded.join("keep.txt"), "original").unwrap();

    let sandbox = SeatbeltSandbox::detect(root.join("app-home"));
    if !sandbox.available() {
        // 嵌套沙箱等环境下 Seatbelt 不可用，跳过执行断言。
        return;
    }

    let policy = SandboxPolicy {
        mode: SandboxMode::WorkspaceWrite,
        workspace: ws.clone(),
        extra_writable: vec![],
        extra_protected: vec![guarded.clone()],
        network: false,
    };
    let run = |program: &str, arg: &str| {
        let mut command = spec(&ws);
        command.program = program.into();
        command.args = vec![arg.into()];
        let wrapped = sandbox.wrap(command, &policy);
        std::process::Command::new(wrapped.program).args(&wrapped.args).current_dir(&wrapped.cwd).output().unwrap()
    };

    let read = run("/bin/cat", guarded.join("keep.txt").to_str().unwrap());
    assert!(read.status.success(), "受保护目录仍应可读：{}", String::from_utf8_lossy(&read.stderr));
    assert_eq!(read.stdout, b"original");

    let write = run("/usr/bin/touch", guarded.join("blocked.txt").to_str().unwrap());
    assert!(!write.status.success(), "额外保护目录不应被写入");
    assert!(!guarded.join("blocked.txt").exists());
}
