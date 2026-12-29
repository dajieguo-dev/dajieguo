//! 定时任务的本地通知，仅显示状态。

#[cfg(target_os = "macos")]
pub fn request_permission() {
    use objc2_user_notifications::{UNAuthorizationOptions, UNUserNotificationCenter};

    if crate::loginitem::app_bundle().is_none() {
        return;
    }
    let completion = block2::RcBlock::new(|_: objc2::runtime::Bool, _: *mut objc2_foundation::NSError| {});
    UNUserNotificationCenter::currentNotificationCenter()
        .requestAuthorizationWithOptions_completionHandler(UNAuthorizationOptions::Alert, &completion);
}

#[cfg(target_os = "macos")]
pub fn send(id: &str, body: &str) {
    use objc2_foundation::NSString;
    use objc2_user_notifications::{UNMutableNotificationContent, UNNotificationRequest, UNUserNotificationCenter};

    if crate::loginitem::app_bundle().is_none() {
        return;
    }
    let content = UNMutableNotificationContent::new();
    content.setTitle(&NSString::from_str(djg_l10n::app_name()));
    content.setBody(&NSString::from_str(body));
    let request = UNNotificationRequest::requestWithIdentifier_content_trigger(&NSString::from_str(id), &content, None);
    UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&request, None);
}

#[cfg(target_os = "linux")]
pub fn request_permission() {}

#[cfg(target_os = "linux")]
pub fn send(_id: &str, body: &str) {
    // 单个工作线程 + 有界队列，队列满了直接丢弃
    use std::sync::{OnceLock, mpsc};
    static TX: OnceLock<mpsc::SyncSender<String>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = mpsc::sync_channel::<String>(16);
        std::thread::spawn(move || {
            for body in rx {
                let _ = std::process::Command::new("notify-send")
                    .args(["--", djg_l10n::app_name(), &body])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        });
        tx
    });
    let _ = tx.try_send(body.to_string());
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn request_permission() {}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn send(_: &str, _: &str) {}
