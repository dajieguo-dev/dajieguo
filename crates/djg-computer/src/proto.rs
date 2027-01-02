//! 主程序与电脑操作辅助进程之间的协议：本机 Unix socket 上，一行一个 JSON。
//!
//! 请求 `{"token","id","method","params"}`，响应 `{"id","ok","result"|"error":{"code","message"}}`。
//! 字段一律小写加下划线。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// v3 新增窗口绑定、切换窗口和条件等待。旧辅助程序不会在输入前核对窗口。
/// v4 新增来源观测：截图与界面快照签发 `observation_id`，坐标与元素动作必须带回 `_observation`，
/// 旧辅助程序不会在原生输入前核对观测是否仍然有效。
pub const PROTOCOL_VERSION: u32 = 4;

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
    #[serde(default)]
    pub screen_locked: bool,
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
    /// 动作已发出但未拿到所需观测，调用方应停止批处理，只重新观察。
    #[serde(default)]
    pub observation_failed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ImageData>,
    /// 动作完成后当前有效的来源观测 ID；之后的坐标与元素动作必须以 `_observation` 带回。
    /// 重新截图、读取界面、切换窗口或会话都会换新 ID，旧 ID 随即失效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation_id: Option<String>,
}

#[cfg(test)]
mod wire_edge_tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn 常量与路径名保持稳定且互不冲突() {
        assert_eq!(PROTOCOL_VERSION, 4);
        assert_eq!(HELPER_APP_NAME, "大结果 Computer.app");
        assert!(HELPER_APP_NAME.ends_with(".app"));
        assert_eq!(HELPER_BUNDLE_ID, "com.xwzy.dajieguo.computer");
        assert_eq!(HELPER_EXECUTABLE, "dajieguo-computer");

        let files = [SOCKET_FILE, TOKEN_FILE, LOCK_FILE, LOG_FILE];
        assert_eq!(files, ["helper.sock", "token", "helper.lock", "helper.log"]);
        for name in files {
            assert!(!name.contains('/') && !name.contains('\\'));
        }
        let unique = std::collections::HashSet::from(files);
        assert_eq!(unique.len(), files.len());

        assert_eq!(
            [method::HELLO, method::STATUS, method::REQUEST_PERMISSION, method::RUN, method::SHUTDOWN],
            ["hello", "status", "request_permission", "run", "shutdown"]
        );
        assert_eq!(
            [
                code::UNAUTHORIZED,
                code::BAD_REQUEST,
                code::NEED_SCREEN_RECORDING,
                code::NEED_ACCESSIBILITY,
                code::BLOCKED,
                code::FAILED,
                code::UNSUPPORTED
            ],
            [
                "unauthorized",
                "bad_request",
                "need_screen_recording",
                "need_accessibility",
                "blocked",
                "failed",
                "unsupported"
            ]
        );
    }

    #[test]
    fn 请求默认参数与序列化边界() {
        let req: Request = serde_json::from_value(json!({
            "token": "abc", "id": u64::MAX, "method": "run", "future": 1
        }))
        .unwrap();
        assert_eq!(req.id, u64::MAX);
        assert_eq!(req.params, Value::Null);
        assert_eq!(
            serde_json::to_value(&req).unwrap(),
            json!({
                "token": "abc", "id": u64::MAX, "method": "run", "params": null
            })
        );

        let explicit =
            Request { token: "t".into(), id: 9, method: method::RUN.into(), params: json!({"action": "click"}) };
        let wire = serde_json::to_value(&explicit).unwrap();
        assert_eq!(wire["params"], json!({"action": "click"}));

        for bad in [
            json!({"token": "t", "id": 1}),
            json!({"token": "t", "id": -1, "method": "run"}),
            json!({"token": "t", "id": "1", "method": "run"}),
            json!({"token": "t", "id": u64::MAX.to_string(), "method": "run"}),
        ] {
            assert!(serde_json::from_value::<Request>(bad).is_err());
        }
    }

    #[test]
    fn 响应构造器与可选字段省略规则() {
        let ok = Response::success(7, json!({"text": "完成"}));
        let ok_wire = serde_json::to_value(&ok).unwrap();
        assert_eq!(ok_wire, json!({"id": 7, "ok": true, "result": {"text": "完成"}}));
        let ok_back: Response = serde_json::from_value(ok_wire).unwrap();
        assert!(ok_back.ok && ok_back.error.is_none());
        assert_eq!(ok_back.result.unwrap(), json!({"text": "完成"}));

        let failed = Response::failure(u64::MAX, code::BLOCKED, "已锁屏");
        let failed_wire = serde_json::to_value(&failed).unwrap();
        assert_eq!(
            failed_wire,
            json!({
                "id": u64::MAX,
                "ok": false,
                "error": {"code": "blocked", "message": "已锁屏"}
            })
        );
        let failed_back: Response = serde_json::from_value(failed_wire).unwrap();
        assert!(!failed_back.ok && failed_back.result.is_none());
        let err = failed_back.error.unwrap();
        assert_eq!((err.code.as_str(), err.message.as_str()), ("blocked", "已锁屏"));

        let empty: Response = serde_json::from_value(json!({"id": 1, "ok": false})).unwrap();
        assert!(empty.result.is_none() && empty.error.is_none());
        assert!(serde_json::from_value::<Response>(json!({"id": 1})).is_err());
        assert!(serde_json::from_value::<ErrorBody>(json!({"code": "x"})).is_err());
    }

    #[test]
    fn 权限枚举与状态默认值和截图结果() {
        assert_eq!(serde_json::to_value(Permission::ScreenRecording).unwrap(), json!("screen_recording"));
        assert_eq!(serde_json::to_value(Permission::Accessibility).unwrap(), json!("accessibility"));
        assert_eq!(serde_json::from_value::<Permission>(json!("accessibility")).unwrap(), Permission::Accessibility);
        assert!(serde_json::from_value::<Permission>(json!("full_disk")).is_err());
        assert_eq!(Permission::ScreenRecording.label(), ::djg_l10n::t!("屏幕录制"));
        assert_eq!(Permission::Accessibility.label(), ::djg_l10n::t!("辅助功能"));

        let hello = Hello::default();
        assert_eq!(hello, Hello { protocol: 0, version: String::new(), pid: 0 });
        let status: Status = serde_json::from_value(json!({
            "protocol": 1, "version": "0.24.0", "pid": 123, "screen_recording": true,
            "accessibility": false, "os_version": "15.0"
        }))
        .unwrap();
        assert!(status.displays.is_empty());
        assert_eq!(status.frontmost_app, None);
        let status_wire = serde_json::to_value(&status).unwrap();
        assert_eq!(status_wire["frontmost_app"], Value::Null);
        let roundtrip: Status = serde_json::from_value(status_wire).unwrap();
        assert_eq!(roundtrip, status);

        let run = RunResult {
            observation_failed: true,
            text: "ok".into(),
            image: Some(ImageData { media_type: "image/png".into(), data: "aGVsbG8=".into(), width: 800, height: 600 }),
            observation_id: Some("4242:7".into()),
        };
        let run_wire = serde_json::to_value(&run).unwrap();
        assert_eq!(run_wire["observation_id"], json!("4242:7"));
        let run_back: RunResult = serde_json::from_value(run_wire).unwrap();
        assert!(run_back.observation_failed);
        assert_eq!(run_back.text, "ok");
        assert_eq!(run_back.observation_id.as_deref(), Some("4242:7"));
        let img = run_back.image.unwrap();
        assert_eq!((img.width, img.height, img.media_type.as_str()), (800, 600, "image/png"));
        // 旧辅助程序的结果没有 observation_id：读回为 None，序列化时整个键省略。
        let no_image: RunResult = serde_json::from_value(json!({"text": "纯文本"})).unwrap();
        assert!(no_image.image.is_none() && !no_image.observation_failed && no_image.observation_id.is_none());
        assert!(serde_json::to_value(&no_image).unwrap().get("observation_id").is_none());
        assert!(serde_json::from_value::<RunResult>(json!({})).is_err());
    }
}
