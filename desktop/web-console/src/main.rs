#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
//! Web 控制台版可执行入口：发布构建不显示控制台窗口，启动流程在 `app` 模块中实现

use std::process::ExitCode;

fn main() -> ExitCode {
    ble_notification_core::crash_log::install_panic_hook();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("创建异步运行时失败: {}", error);
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(ble_notification_sync_web::app::run()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("启动失败: {}", error);
            ExitCode::FAILURE
        }
    }
}
