//! 电脑操作（computer use）：让 Agent 看屏幕、动鼠标、敲键盘。
//!
//! 这些能力需要 macOS 的「屏幕录制」和「辅助功能」授权。授权是按进程记的，
//! 所以真正动手的是一个独立的小 App（`大结果 Computer.app`，随安装包打在主程序的 `Contents/Helpers` 里，
//! 运行时复制到包外面再启动，原因见 `client::Helper::Shipped`）：
//! 授权对话框和系统设置里出现的是它，主程序只通过本机 socket 给它下指令。
//!
//! 本 crate 放协议（辅助进程和主程序共用），以及主程序一侧的客户端（`client` 特性）。

pub mod proto;

#[cfg(feature = "client")]
mod error;
#[cfg(feature = "client")]
pub use error::HostError;

// 真正的客户端只有 macOS 有（辅助进程是 macOS 的小 App）；其他系统用同样接口的占位，调用方不必分平台。
#[cfg(all(feature = "client", target_os = "macos"))]
mod client;
#[cfg(all(feature = "client", target_os = "macos"))]
pub use client::ComputerHost;
#[cfg(all(feature = "client", not(target_os = "macos")))]
mod unsupported;
#[cfg(all(feature = "client", not(target_os = "macos")))]
pub use unsupported::ComputerHost;
