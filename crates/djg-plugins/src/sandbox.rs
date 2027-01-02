//! macOS Seatbelt 沙箱：用 `/usr/bin/sandbox-exec` 把 bash 命令关进 OS 级隔离里。
//!
//! 基础策略（`sandbox/*.sbpl`）改编自 OpenAI Codex CLI（Apache-2.0）。
//! 思路：默认拒绝一切；整盘只读；只有工作区与临时/缓存目录可写；可选联网；
//! 凭据目录（`~/.ssh`、`~/.aws`、本应用的配置目录等）无论读写一律拒绝；
//! 工作区里的 `.git/hooks` 与 `.git/config` 只读，避免沙箱内命令埋下之后会在沙箱外执行的代码；
//! 独立工作目录里的 git 要写原仓库的对象库和引用，那一份的 `hooks`、`config` 同样只读（见 `worktree::sandbox_grants`）。

use std::path::{Path, PathBuf};

// Windows 沙箱预研探针：只验证 AppContainer API 可用性，尚未接入执行路径（见文件内说明）。
#[cfg(windows)]
pub(crate) mod windows_spike;

use djg_core::SandboxMode;
use djg_core::sandbox::{CommandSpec, Sandbox, SandboxPolicy};

const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";
const BASE_POLICY: &str = include_str!("sandbox/base.sbpl");
const NETWORK_POLICY: &str = include_str!("sandbox/network.sbpl");
const PREFERENCES_POLICY: &str = include_str!("sandbox/preferences.sbpl");
const TLS_TRUST_POLICY: &str = "(allow mach-lookup (global-name \"com.apple.TrustEvaluationAgent\"))\n";

pub struct SeatbeltSandbox {
    available: bool,
    app_home: PathBuf,
}

impl SeatbeltSandbox {
    /// 探测当前环境能否真正使用 Seatbelt（嵌套在另一层沙箱里时会失败）。
    pub fn detect(app_home: PathBuf) -> Self {
        let available = cfg!(target_os = "macos") && probe();
        if !available {
            if cfg!(target_os = "macos") {
                log::warn!("Seatbelt 沙箱不可用：bash 命令将不被隔离，权限判断会更严格");
            } else {
                log::info!("这个系统没有命令沙箱：bash 命令直接运行，由权限模式把关");
            }
        }
        Self { available, app_home }
    }
}

/// 按当前操作系统探测可用的命令沙箱实现（macOS Seatbelt / Linux Bubblewrap）。
pub fn detect_sandbox(app_home: PathBuf) -> std::sync::Arc<dyn Sandbox> {
    #[cfg(target_os = "linux")]
    {
        std::sync::Arc::new(BubblewrapSandbox::detect(app_home))
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::sync::Arc::new(SeatbeltSandbox::detect(app_home))
    }
}

#[allow(dead_code)]
pub struct BubblewrapSandbox {
    available: bool,
    app_home: PathBuf,
}

#[allow(dead_code)]
impl BubblewrapSandbox {
    pub fn detect(app_home: PathBuf) -> Self {
        let available = bwrap_available();
        if cfg!(target_os = "linux") && !available {
            log::warn!("Bubblewrap (bwrap) 沙箱不可用：bash 命令将不被隔离，权限判断会更严格");
        }
        Self { available, app_home }
    }
}

#[allow(dead_code)]
fn probe_bwrap() -> bool {
    std::process::Command::new("bwrap")
        .args(["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--", "/bin/true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Bubblewrap 在本进程内是否可用（仅 Linux 有意义）。结果缓存：宿主机在一次运行中途
/// 装上或卸下 `bwrap` 不改变当前进程的沙箱装配，默认配置与沙箱探测共用同一结论。
pub(crate) fn bwrap_available() -> bool {
    static CACHE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHE.get_or_init(|| cfg!(target_os = "linux") && probe_bwrap())
}

#[allow(dead_code)]
fn bwrap_args(policy: &SandboxPolicy, app_home: &Path) -> Vec<String> {
    let mut args = vec![
        "--die-with-parent".to_string(),
        "--new-session".to_string(),
        "--ro-bind".to_string(),
        "/".to_string(),
        "/".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--proc".to_string(),
        "/proc".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
    ];
    if !policy.network {
        args.push("--unshare-net".to_string());
    }
    if policy.mode == SandboxMode::WorkspaceWrite {
        let ws = canonical(&policy.workspace);
        if ws.exists() {
            let s = ws.to_string_lossy().to_string();
            args.extend(["--bind".to_string(), s.clone(), s]);
        }
        for extra in &policy.extra_writable {
            let p = canonical(extra);
            if p.exists() {
                let s = p.to_string_lossy().to_string();
                args.extend(["--bind".to_string(), s.clone(), s]);
            }
        }
        // 工作区内的 .git/hooks 与 .git/config 保持只读；还不存在的用 /dev/null 占位，
        // 这样命令也没法新建它们。
        let git_dir = ws.join(".git");
        for git_ro in [git_dir.join("hooks"), git_dir.join("config")] {
            let s = git_ro.to_string_lossy().to_string();
            if git_ro.exists() {
                args.extend(["--ro-bind".to_string(), s.clone(), s]);
            } else if git_dir.is_dir() {
                args.extend(["--ro-bind".to_string(), "/dev/null".to_string(), s]);
            }
        }
        // shell 启动文件与 git 全局配置：可读不可写；位于可写根下但尚不存在的用 /dev/null 占位
        let writable_roots: Vec<PathBuf> =
            std::iter::once(ws.clone()).chain(policy.extra_writable.iter().map(|e| canonical(e))).collect();
        let inside_writable = |p: &Path| writable_roots.iter().any(|r| path_starts_with(p, r));
        for p in read_only_paths() {
            let s = p.to_string_lossy().to_string();
            if p.exists() {
                args.extend(["--ro-bind".to_string(), s.clone(), s]);
            } else if inside_writable(&p) && p.parent().is_some_and(|parent| parent.is_dir()) {
                args.extend(["--ro-bind".to_string(), "/dev/null".to_string(), s]);
            }
        }
        for prot in &policy.extra_protected {
            let p = canonical(prot);
            let s = p.to_string_lossy().to_string();
            if p.exists() {
                args.extend(["--ro-bind".to_string(), s.clone(), s]);
            } else if p.parent().is_some_and(|parent| parent.is_dir()) {
                args.extend(["--ro-bind".to_string(), "/dev/null".to_string(), s]);
            }
        }
    }
    let writable_roots: Vec<PathBuf> = if policy.mode == SandboxMode::WorkspaceWrite {
        std::iter::once(canonical(&policy.workspace))
            .chain(policy.extra_writable.iter().map(|e| canonical(e)))
            .collect()
    } else {
        Vec::new()
    };
    let inside_writable = |p: &Path| writable_roots.iter().any(|r| path_starts_with(p, r));
    for s in sensitive_paths(app_home) {
        let path_str = s.to_string_lossy().to_string();
        if !s.exists() {
            if inside_writable(&s) && s.parent().is_some_and(|parent| parent.is_dir()) {
                args.extend(["--ro-bind".to_string(), "/dev/null".to_string(), path_str]);
            }
            continue;
        }
        if s.is_dir() {
            args.extend(["--tmpfs".to_string(), path_str]);
        } else {
            args.extend(["--ro-bind".to_string(), "/dev/null".to_string(), path_str]);
        }
    }
    args
}

impl Sandbox for BubblewrapSandbox {
    fn name(&self) -> &'static str {
        "bwrap"
    }

    fn available(&self) -> bool {
        self.available
    }

    fn wrap(&self, spec: CommandSpec, policy: &SandboxPolicy) -> CommandSpec {
        if !self.available {
            return spec;
        }
        let mut args = bwrap_args(policy, &self.app_home);
        args.push("--".to_string());
        args.push(spec.program);
        args.extend(spec.args);
        let mut env = spec.env;
        env.push(("DAJIEGUO_SANDBOX".to_string(), "bwrap".to_string()));
        CommandSpec { program: "bwrap".to_string(), args, cwd: spec.cwd, env }
    }
}

fn probe() -> bool {
    if !Path::new(SANDBOX_EXEC).exists() {
        return false;
    }
    std::process::Command::new(SANDBOX_EXEC)
        .args(["-p", "(version 1)(allow default)", "/usr/bin/true"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn canonical(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// 沙箱内的命令既不能读也不能写的路径（凭据与历史会话）。
pub(crate) fn sensitive_paths(app_home: &Path) -> Vec<PathBuf> {
    let app_home = canonical(app_home);
    let mut v = [
        "credentials.json",
        "credentials.json.tmp",
        "credentials.lock",
        "credential-staging",
        "config",
        "config.toml",
        "config.lock",
        "plugins",
        "config.toml.v1.bak",
        "sessions",
        "computer",
        "logs",
        "network",
        "gateway",
        "audit",
        "browser",
        "mcp",
        "schedules.json",
        "workbench",
        "workspaces",
        "sync",
    ]
    .into_iter()
    .map(|name| app_home.join(name))
    .collect::<Vec<_>>();
    if let Some(home) = dirs::home_dir() {
        for rel in [
            ".ssh",
            ".aws",
            ".gnupg",
            ".kube",
            ".docker",
            ".netrc",
            ".config/gh",
            "Library/Keychains",
            // Linux：桌面的密钥环、pass 密码库、云服务的登录信息
            ".local/share/keyrings",
            ".password-store",
            ".config/gcloud",
            ".azure",
            // Windows：netrc 的另一种叫法、GnuPG 与 GitHub CLI 的配置、系统保存的凭据
            "_netrc",
            "AppData/Roaming/gnupg",
            "AppData/Roaming/GitHub CLI",
            "AppData/Roaming/Microsoft/Credentials",
            "AppData/Roaming/Microsoft/Protect",
            "AppData/Local/Microsoft/Credentials",
        ] {
            v.push(home.join(rel));
        }
    }
    v
}

/// 命令真正适用的沙箱模式：规划模式一律按只读沙箱运行。
pub(crate) fn effective_sandbox(mode: djg_core::PermissionMode, sandbox: SandboxMode) -> SandboxMode {
    if mode == djg_core::PermissionMode::Plan { SandboxMode::ReadOnly } else { sandbox }
}

/// 沙箱里的命令能不能联网：设置允许、这个任务允许联网，并且是工作区可写的沙箱（只读沙箱一律断网）。
pub(crate) fn sandbox_network(setting: bool, task_allowed: bool, effective: SandboxMode) -> bool {
    setting && task_allowed && effective == SandboxMode::WorkspaceWrite
}

pub(crate) fn credential_path(path: &Path, app_home: &Path) -> bool {
    let home = canonical(app_home);
    let path = &canonical_lossy(path);
    let ci = cfg!(any(target_os = "macos", windows));
    [
        "credentials.json",
        "credentials.json.tmp",
        "credentials.lock",
        "credential-staging",
        "network",
        "browser",
        "workspaces",
    ]
    .iter()
    .any(|name| {
        let target = home.join(name);
        path.starts_with(&target)
            || ci
                && PathBuf::from(path.to_string_lossy().to_lowercase())
                    .starts_with(target.to_string_lossy().to_lowercase())
    })
}

/// `c` 是否在 `base` 之下；macOS / Windows 上不区分大小写。
pub(crate) fn path_starts_with(c: &Path, base: &Path) -> bool {
    if c.starts_with(base) {
        return true;
    }
    if cfg!(any(target_os = "macos", windows)) {
        let lc = PathBuf::from(c.to_string_lossy().to_lowercase());
        let lb = PathBuf::from(base.to_string_lossy().to_lowercase());
        return lc.starts_with(lb);
    }
    false
}

/// 词法归一化：折叠 `.` 与 `..`，不访问文件系统。
fn lexical_normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Prefix(pre) => out.push(pre.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::Normal(name) => out.push(name),
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) | Some(Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
        }
    }
    out
}

/// 解析符号链接；路径还不存在时先做词法归一化（处理 `.` 与 `..`），
/// 再解析最近的已存在祖先并接上剩余部分，防止 `nonexistent/../../` 绕过边界检查。
pub(crate) fn canonical_lossy(p: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(p) {
        return c;
    }
    let normalized = lexical_normalize(p);
    if let Ok(c) = std::fs::canonicalize(&normalized) {
        return c;
    }
    let mut tail = Vec::new();
    let mut cur = normalized.clone();
    while let Some(name) = cur.file_name().map(|n| n.to_os_string()) {
        tail.push(name);
        if !cur.pop() {
            break;
        }
        if let Ok(mut c) = std::fs::canonicalize(&cur) {
            c.extend(tail.iter().rev());
            return c;
        }
    }
    normalized
}

/// 可以读、但不能写的路径（shell 启动文件与 git 全局配置：改了就能在沙箱外持久化执行代码）。
fn read_only_paths() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    [".zshrc", ".zshenv", ".zprofile", ".zlogin", ".bashrc", ".bash_profile", ".profile", ".gitconfig"]
        .into_iter()
        .map(|f| home.join(f))
        .collect()
}

fn build_policy(p: &SandboxPolicy, app_home: &Path) -> (String, Vec<(String, PathBuf)>) {
    let mut params: Vec<(String, PathBuf)> = Vec::new();
    let mut policy = String::new();
    policy.push_str(BASE_POLICY);
    policy.push('\n');
    // 整盘可读：编译器、解释器、Xcode、证书配置、各种版本管理器散落在系统和家目录各处，
    // 只列白名单会让 git、cargo、curl 这些最常用的命令直接失败；凭据和历史会话由下面的 deny 挡住。
    policy.push_str("; whole disk readable\n(allow file-read*)\n");
    policy.push_str(PREFERENCES_POLICY);
    policy.push('\n');

    // 可写目录：临时目录总是可写（shell 的 here-doc、编译器中间文件都要用）。
    let mut roots: Vec<PathBuf> = Vec::new();
    let add_root = |roots: &mut Vec<PathBuf>, path: PathBuf| {
        let c = canonical(&path);
        if c.exists() && !roots.contains(&c) {
            roots.push(c);
        }
    };
    add_root(&mut roots, std::env::temp_dir());
    // 很多脚本和文档里直接写 /tmp。
    add_root(&mut roots, PathBuf::from("/private/tmp"));
    if p.mode == SandboxMode::WorkspaceWrite {
        add_root(&mut roots, p.workspace.clone());
        for extra in &p.extra_writable {
            add_root(&mut roots, extra.clone());
        }
    }
    let mut write_rules = String::new();
    for (i, root) in roots.iter().enumerate() {
        let key = format!("WRITABLE_ROOT_{i}");
        write_rules.push_str(&format!("  (subpath (param \"{key}\"))\n"));
        params.push((key, root.clone()));
    }
    policy.push_str(&format!("(allow file-write*\n{write_rules})\n"));

    if p.mode == SandboxMode::ReadOnly {
        policy.push_str("(deny file-write* (subpath (param \"READONLY_WORKSPACE\")))\n");
        params.push(("READONLY_WORKSPACE".to_string(), canonical(&p.workspace)));
    }

    // 之后的 deny 优先于前面的 allow。
    if p.mode == SandboxMode::WorkspaceWrite {
        let ws = canonical(&p.workspace);
        for (i, rel) in [".git/hooks", ".git/config"].iter().enumerate() {
            let key = format!("PROTECTED_{i}");
            policy.push_str(&format!("(deny file-write* (subpath (param \"{key}\")))\n"));
            params.push((key, ws.join(rel)));
        }
    }
    // 只读模式下还需覆盖位于临时目录中的关联目录。
    for (i, path) in p.extra_protected.iter().enumerate() {
        let key = format!("EXTRA_PROTECTED_{i}");
        policy.push_str(&format!("(deny file-write* (subpath (param \"{key}\")))\n"));
        params.push((key, canonical(path)));
    }
    for (i, path) in sensitive_paths(app_home).into_iter().enumerate() {
        let key = format!("SENSITIVE_{i}");
        policy.push_str(&format!("(deny file-read* file-write* (subpath (param \"{key}\")))\n"));
        params.push((key, path));
    }
    for (i, path) in read_only_paths().into_iter().enumerate() {
        let key = format!("READONLY_{i}");
        policy.push_str(&format!("(deny file-write* (subpath (param \"{key}\")))\n"));
        params.push((key, path));
    }

    if p.network {
        policy.push_str("(allow network-outbound)\n(allow network-inbound)\n");
        policy.push_str(NETWORK_POLICY);
        policy.push('\n');
        policy.push_str(TLS_TRUST_POLICY);
    }
    policy.push_str("(deny mach-lookup (xpc-service-name-prefix \"\"))\n");
    // 这两个 fcntl 能绕过只读描述符修改文件。
    policy.push_str("(deny system-fcntl (fcntl-command 80 110))\n");
    (policy, params)
}

impl Sandbox for SeatbeltSandbox {
    fn name(&self) -> &str {
        "seatbelt"
    }

    fn available(&self) -> bool {
        self.available
    }

    fn wrap(&self, spec: CommandSpec, policy: &SandboxPolicy) -> CommandSpec {
        if !self.available {
            return spec;
        }
        let (text, params) = build_policy(policy, &self.app_home);
        let mut args = vec!["-p".to_string(), text];
        args.extend(params.into_iter().map(|(k, v)| format!("-D{k}={}", v.to_string_lossy())));
        args.push("--".to_string());
        args.push(spec.program);
        args.extend(spec.args);
        let mut env = spec.env;
        env.push(("DAJIEGUO_SANDBOX".to_string(), "seatbelt".to_string()));
        CommandSpec { program: SANDBOX_EXEC.to_string(), args, cwd: spec.cwd, env }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn 只读项目内的沙箱命令无法写入() {
        let path = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(&path).unwrap();
        let sandbox = SeatbeltSandbox::detect(path.join("data"));
        if !sandbox.available() {
            std::fs::remove_dir_all(path).unwrap();
            return;
        }
        let probe = |mode, program: &str, arg: &str| {
            let policy = SandboxPolicy {
                mode,
                workspace: path.clone(),
                extra_writable: vec![],
                extra_protected: vec![],
                network: false,
            };
            let request =
                CommandSpec { program: program.into(), args: vec![arg.into()], cwd: path.clone(), env: vec![] };
            let command = sandbox.wrap(request, &policy);
            std::process::Command::new(command.program).args(command.args).current_dir(command.cwd).output().unwrap()
        };
        let editable = probe(SandboxMode::WorkspaceWrite, "/usr/bin/touch", "normal");
        assert!(editable.status.success(), "{}: {}", editable.status, String::from_utf8_lossy(&editable.stderr));
        assert!(path.join("normal").is_file());
        let readonly = probe(SandboxMode::ReadOnly, "/usr/bin/touch", "blocked");
        assert!(!readonly.status.success());
        assert!(!path.join("blocked").exists());
        std::fs::remove_dir_all(path).unwrap();
    }

    /// 回归：只列读取白名单曾让 git（Xcode 里的 libxcrun）、cargo、curl（/private/etc/ssl）在沙箱里直接失败。
    #[test]
    fn 沙箱内可以读工作区之外但读不到凭据() {
        let path = std::env::temp_dir().join(djg_core::new_id());
        let data = path.join("data");
        let workspace = path.join("workspace");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::create_dir_all(data.join("network")).unwrap();
        std::fs::create_dir_all(data.join("browser")).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(data.join("credentials.json"), "secret").unwrap();
        std::fs::write(data.join("network/requests.jsonl"), "secret-header").unwrap();
        std::fs::write(data.join("browser/cookies"), "secret-cookie").unwrap();
        let sandbox = SeatbeltSandbox::detect(data.clone());
        if !sandbox.available() {
            std::fs::remove_dir_all(path).unwrap();
            return;
        }
        let cat = |mode, target: &str| {
            let policy = SandboxPolicy {
                mode,
                workspace: workspace.clone(),
                extra_writable: vec![],
                extra_protected: vec![],
                network: false,
            };
            let request = CommandSpec {
                program: "/bin/cat".into(),
                args: vec![target.into()],
                cwd: workspace.clone(),
                env: vec![],
            };
            let command = sandbox.wrap(request, &policy);
            std::process::Command::new(command.program).args(command.args).current_dir(command.cwd).output().unwrap()
        };
        for mode in [SandboxMode::WorkspaceWrite, SandboxMode::ReadOnly] {
            let hosts = cat(mode, "/etc/hosts");
            assert!(hosts.status.success(), "{mode:?}: {}", String::from_utf8_lossy(&hosts.stderr));
            for rel in ["credentials.json", "network/requests.jsonl", "browser/cookies"] {
                let secret = cat(mode, data.join(rel).to_str().unwrap());
                assert!(!secret.status.success(), "{mode:?}: {rel} must not be readable");
                assert!(secret.stdout.is_empty(), "{mode:?}: {rel} leaked content");
            }
        }
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[cfg(test)]
mod protected_tests {
    use super::*;

    #[test]
    fn 工作台数据库及其备份和辅助文件都在受保护路径里() {
        let home = std::env::temp_dir().join(djg_core::new_id());
        std::fs::create_dir_all(&home).unwrap();
        let protected = sensitive_paths(&home);
        let home = canonical(&home);
        for file in [
            "workbench/state.sqlite3",
            "workbench/state.sqlite3-wal",
            "workbench/state.sqlite3-shm",
            "workbench/state.sqlite3.v2.bak",
            "sessions/some.jsonl",
            "schedules.json",
            "credentials.json",
            "config/security.toml",
            "config.toml",
            "config.lock",
            "config.toml.v1.bak",
            "network/requests.jsonl",
            "audit/events.jsonl",
            "gateway/audit.jsonl",
            "gateway/usage-rollups.json",
            "browser/Cookies",
            "mcp/demo/state.json",
            "sync/state.json",
            "sync/backups/1/SKILL.md",
        ] {
            assert!(protected.iter().any(|dir| home.join(file).starts_with(dir)), "{file} must be protected");
        }
        assert!(credential_path(&home.join("network/requests.jsonl"), &home));
        assert!(credential_path(&home.join("browser/Cookies"), &home));
        assert!(!credential_path(&home.join("workspace/a.txt"), &home));
        assert!(read_only_paths().iter().any(|p| p.file_name().is_some_and(|n| n == ".gitconfig")));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn 词法归一化阻止不存在目录加点点绕过边界() {
        let root = std::env::temp_dir().join(djg_core::new_id());
        let ws = root.join("ws");
        let secret = root.join("secret");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&secret).unwrap();
        let ws_canon = canonical(&ws);
        let secret_canon = canonical(&secret);
        let attempt = ws.join("nonexistent").join("..").join("..").join("secret").join("authorized_keys");
        let resolved = canonical_lossy(&attempt);
        assert!(!path_starts_with(&resolved, &ws_canon), "不能被误判在工作区内：{resolved:?}");
        assert!(path_starts_with(&resolved, &secret_canon), "应归一化到真实目标目录：{resolved:?}");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bwrap参数包含只读根_工作区可写_断网与屏蔽凭据() {
        let root = std::env::temp_dir().join(djg_core::new_id());
        let ws = root.join("ws");
        let home = root.join("home");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("credentials.json"), "{}").unwrap();
        let policy = SandboxPolicy {
            mode: SandboxMode::WorkspaceWrite,
            workspace: ws.clone(),
            extra_writable: vec![],
            extra_protected: vec![],
            network: false,
        };
        let args = bwrap_args(&policy, &home);
        assert!(args.windows(3).any(|w| w == ["--ro-bind", "/", "/"]));
        assert!(args.contains(&"--unshare-net".to_string()));
        let ws_canon = canonical(&ws).to_string_lossy().to_string();
        assert!(args.windows(3).any(|w| w == ["--bind", &ws_canon, &ws_canon]));
        let cred_canon = canonical(&home.join("credentials.json")).to_string_lossy().to_string();
        assert!(args.windows(3).any(|w| w == ["--ro-bind", "/dev/null", &cred_canon]));
        std::fs::remove_dir_all(root).unwrap();
    }
}
