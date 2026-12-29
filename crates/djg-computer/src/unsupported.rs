//! 不是 macOS 的系统：电脑操作用不了。接口和 `client::ComputerHost` 一致，调用方不必分平台。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::HostError;
use crate::proto::{Permission, RunResult, Status};

/// 电脑操作辅助进程的客户端（占位）：所有调用都报「不支持」。
pub struct ComputerHost;

impl ComputerHost {
    pub fn new(_dir: PathBuf, _version: &str) -> Self {
        Self
    }

    fn unsupported() -> HostError {
        HostError::Unsupported(::djg_l10n::t!("电脑操作目前只支持 macOS").to_string())
    }

    pub fn availability(&self) -> Result<(), HostError> {
        Err(Self::unsupported())
    }

    pub fn helper_path(&self) -> Option<&Path> {
        None
    }

    pub fn helper_is_bundle(&self) -> bool {
        false
    }

    pub async fn status(&self) -> Result<Status, HostError> {
        Err(Self::unsupported())
    }

    pub async fn peek_status(&self) -> Option<Status> {
        None
    }

    pub async fn request_permission(&self, _permission: Permission, _open_settings: bool) -> Result<Status, HostError> {
        Err(Self::unsupported())
    }

    pub async fn run(&self, _params: Value) -> Result<RunResult, HostError> {
        Err(Self::unsupported())
    }

    pub async fn preview_screenshot(&self, _path: &Path) -> Result<(u32, u32, String), HostError> {
        Err(Self::unsupported())
    }

    pub async fn restart(&self) -> Result<Status, HostError> {
        Err(Self::unsupported())
    }

    pub fn shutdown_blocking(&self) {}
}
