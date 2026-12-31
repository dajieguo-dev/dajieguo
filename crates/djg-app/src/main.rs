//! Dajieguo 桌面应用：引擎（`djg-core` + `djg-plugins`）之上的 GPUI 界面。

// Windows 的发布版是纯图形程序，不带控制台窗口（日志写在数据目录里）；开发版保留控制台，方便看输出。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod activity;
mod assets;
mod automation;
mod batch_sessions;
mod browserview;
mod capability;
mod chat;
mod checks;
mod comparison_dialog;
mod composer;
mod context_manager;
mod cost_center;
mod deliverables;
mod demo;
mod diagnostics;
mod diffview;
mod editor;
mod export_dialog;
mod files;
mod git;
mod gitpanel;
mod harness_monitor;
mod import_tools;
mod keymap;
mod kit;
mod links;
mod loginitem;
mod memory_manager;
mod metrics;
mod model;
mod modelpicker;
mod network_monitor;
mod notice_center;
mod notifications;
mod pending;
mod prelude;
mod progress;
mod project;
mod project_settings;
mod result_card;
mod review_dialog;
mod rightpanel;
mod roles_manager;
mod routing_bar;
mod routing_manager;
mod rows;
mod run_compare;
mod schedule_history;
mod schedules;
mod search;
mod session_health;
mod sessionpanel;
mod settings;
mod shell;
mod side_question;
mod sidebar;
mod tabs;
mod tabstrip;
mod task_center;
mod templates_dialog;
mod terminal;
mod terminaldock;
mod terminalview;
mod theme;
mod updates;
mod verification;
mod welcome;
mod workbench;
mod workspace_dialog;
mod worktree_dialog;

#[cfg(test)]
mod testkit;

use std::fs::{self, File, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::Path;

use gpui_kit::*;

use crate::assets::AppAssets;
use crate::model::Model;

/// 日志文件超过这个大小，下次启动时换成新的，旧的留一份 `.1`。
const LOG_LIMIT: u64 = 4 * 1024 * 1024;

fn main() {
    if std::env::args().skip(1).any(|a| matches!(a.as_str(), "--version" | "-V")) {
        println!("dajieguo {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    init_logging(&djg_plugins::paths::AppPaths::discover().logs_dir());

    // 引擎的异步任务跑在自己的 tokio 运行时上，和界面线程分开；运行时一直活到进程结束。
    let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .thread_name("djg-engine")
            .enable_all()
            .build()
            .expect("failed to create the async runtime"),
    ));
    let core = djg_plugins::boot(runtime.handle().clone());
    if let Some(center) = &core.community {
        runtime.spawn(djg_plugins::community::Center::monitor(std::sync::Arc::downgrade(center)));
    }
    core.sync.start();
    if core.config.get().network.disable_background_requests {
        log::info!("已开启「禁止后台自动联网」，跳过启动时的价格库自动刷新");
    } else {
        core.prices.start_live_refresh();
    }
    // 改名之前写的登录启动项指向旧的应用路径，趁启动修好
    loginitem::repair();
    // 定时任务到点自己运行：不依赖窗口，应用一启动就开始看表
    core.schedules.start();
    // 登录时自动启动会带这个参数：有定时任务就只在后台待命，不弹窗口
    let background = std::env::args().skip(1).any(|a| a == loginitem::BACKGROUND_FLAG);

    let app = gpui_kit::application().with_assets(AppAssets);
    // 窗口都关了、应用还留在 Dock 里时，点 Dock 图标把窗口再打开
    app.on_reopen(shell::reopen);
    app.run(move |cx| {
        gpui_kit::init(cx);
        gpui_kit::component::set_locale(djg_l10n::component_locale());
        theme::install(cx);
        let model = cx.new(|cx| {
            let model = Model::new(core, cx);
            Model::start_storage_cleanup(cx);
            model
        });
        shell::install(model.clone(), cx);
        if !(background && model.read(cx).stays_in_background()) {
            shell::open(model, cx);
        }
        updates::start(cx);
    });
}

/// 日志写到 `<数据目录>/logs/dajieguo.log`，从终端启动时同时打到 stderr。
/// 从 Finder 或程序坞打开的应用没有终端，没有这个文件出了问题就无从查起。
fn init_logging(dir: &Path) {
    let sink = LogSink { file: open_log_file(dir), stderr: io::stderr().is_terminal() };
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,djg_core=info,djg_plugins=info,dajieguo=info"),
    )
    .target(env_logger::Target::Pipe(Box::new(sink)))
    .init();

    // 崩溃时把原因留在日志里，再交给默认的处理（打印到 stderr）。
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        log::error!("程序崩溃（线程 {}）：{info}", thread.name().unwrap_or("未命名"));
        default_hook(info);
    }));
}

fn open_log_file(dir: &Path) -> Option<File> {
    fs::create_dir_all(dir).ok()?;
    let path = dir.join("dajieguo.log");
    if fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let _ = fs::rename(&path, dir.join("dajieguo.log.1"));
    }
    OpenOptions::new().create(true).append(true).open(path).ok()
}

struct LogSink {
    file: Option<File>,
    stderr: bool,
}

impl Write for LogSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // 日志写不进去不该拖垮程序：两边都忽略错误。
        if let Some(file) = &mut self.file {
            let _ = file.write_all(buf);
        }
        if self.stderr {
            let _ = io::stderr().write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            let _ = file.flush();
        }
        Ok(())
    }
}
