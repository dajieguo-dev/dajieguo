use std::path::PathBuf;

use crate::settings::SandboxMode;

#[derive(Clone, Debug)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    pub workspace: PathBuf,
    /// workspace-write 额外可写目录（缓存、临时目录等）。
    pub extra_writable: Vec<PathBuf>,
    /// workspace-write 下额外只读的路径：哪怕它落在可写目录里面，命令也改不了
    /// （独立工作目录里指向管理目录的 `.git` 文件、公共仓库的 `hooks` 与 `config`）。
    pub extra_protected: Vec<PathBuf>,
    pub network: bool,
}

/// 把命令包进操作系统级沙箱。
pub trait Sandbox: Send + Sync {
    fn name(&self) -> &str;
    /// 当前平台是否真的能提供隔离。
    fn available(&self) -> bool;
    fn wrap(&self, spec: CommandSpec, policy: &SandboxPolicy) -> CommandSpec;
}

/// 无隔离实现：不可用时的占位。
pub struct NoSandbox;

impl Sandbox for NoSandbox {
    fn name(&self) -> &str {
        "none"
    }

    fn available(&self) -> bool {
        false
    }

    fn wrap(&self, spec: CommandSpec, _policy: &SandboxPolicy) -> CommandSpec {
        spec
    }
}
