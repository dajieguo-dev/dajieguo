//! Windows：把图标、版本号和名字嵌进 exe，资源管理器、任务栏、任务管理器、SmartScreen 弹窗里都会用到。
//! 别的系统什么也不做。
//!
//! 这里不嵌应用清单（manifest）：GPUI 自己会嵌一份（高分屏逐显示器缩放、Windows 10 兼容声明、通用控件 6.0），
//! 再嵌一份会在链接时报「duplicate resource MANIFEST」。

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../assets/icons/icon.ico");

    // 只有在 Windows 上编译 Windows 版时才需要（Mac 上用 cargo xwin check 做语法检查时没有资源编译器）
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource
            .set_icon("../../assets/icons/icon.ico")
            .set("ProductName", "Dajieguo")
            // l10n:ignore 嵌进 exe 的文件说明，不是界面文字
            .set("FileDescription", "Dajieguo 大结果")
            .set("CompanyName", "Dajieguo")
            .set("LegalCopyright", "Copyright © xwzy (Dajieguo)")
            .set("OriginalFilename", "dajieguo.exe")
            .set("InternalName", "dajieguo");
        resource.compile().expect("failed to compile the Windows resources");
    }
}
