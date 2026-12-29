//! 主程序与电脑操作辅助进程之间的协议：本机 Unix socket 上，一行一个 JSON。
//!
//! 请求 `{"token","id","method","params"}`，响应 `{"id","ok","result"|"error":{"code","message"}}`。
//! 字段一律小写加下划线。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 协议版本；不兼容的改动才加一。
pub const PROTOCOL_VERSION: u32 = 1;

/// 辅助进程的 App 包名与 Bundle ID（包名是文件名；系统弹窗里显示的名字走各语言的 InfoPlist.strings）。系统设置里的授权记录挂在它身上，所以名字和签名都要稳定。
pub const HELPER_APP_NAME: &str = "大结果 Computer.app";
pub const HELPER_BUNDLE_ID: &str = "com.xwzy.dajieguo.computer";
pub const HELPER_EXECUTABLE: &str = "dajieguo-computer";

/// 数据目录（`<home>/computer`）里的文件名。
pub const SOCKET_FILE: &str = "helper.sock";
pub const TOKEN_FILE: &str = "token";
pub const LOCK_FILE: &str = "helper.lock";
pub const LOG_FILE: &str = "helper.log";

pub mod method {
    pub const HELLO: &str = "hello";
    pub const STATUS: &str = "status";
    pub const REQUEST_PERMISSION: &str = "request_permission";
    pub const RUN: &str = "run";
    pub const SHUTDOWN: &str = "shutdown";
}

/// 错误码：主程序据此给用户和模型不同的提示。
pub mod code {
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const BAD_REQUEST: &str = "bad_request";
    pub const NEED_SCREEN_RECORDING: &str = "need_screen_recording";
    pub const NEED_ACCESSIBILITY: &str = "need_accessibility";
    /// 出于安全被拒绝（锁屏、退出登录、安全输入框……）。
    pub const BLOCKED: &str = "blocked";
    pub const FAILED: &str = "failed";
    pub const UNSUPPORTED: &str = "unsupported";
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub token: String,
    pub id: u64,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

impl Response {
    pub fn success(id: u64, result: Value) -> Self {
        Self { id, ok: true, result: Some(result), error: None }
    }

    pub fn failure(id: u64, code: &str, message: impl Into<String>) -> Self {
        Self { id, ok: false, result: None, error: Some(ErrorBody { code: code.to_string(), message: message.into() }) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    ScreenRecording,
    Accessibility,
}

impl Permission {
    pub fn label(&self) -> &'static str {
        match self {
            Self::ScreenRecording => ::djg_l10n::t!("屏幕录制"),
            Self::Accessibility => ::djg_l10n::t!("辅助功能"),
        }
    }
}

/// `hello` 的结果：辅助进程是谁、什么版本。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Hello {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    /// 逻辑点（不是像素）。
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub main: bool,
}

/// 辅助进程眼下的状态。授权是按进程算的，所以必须由它自己回答。
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Status {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
    pub screen_recording: bool,
    pub accessibility: bool,
    pub os_version: String,
    #[serde(default)]
    pub displays: Vec<DisplayInfo>,
    /// 最前面的应用名。
    #[serde(default)]
    pub frontmost_app: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImageData {
    pub media_type: String,
    /// base64（不含 data: 前缀）。
    pub data: String,
    pub width: u32,
    pub height: u32,
}

/// `run` 的结果：给模型看的文字，加上（模型能看图时的）一张截图。
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RunResult {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageData>,
}
