//! BLE Notification Sync 桌面接收端 Web 控制台版本：不含 UI 框架的后台进程。
//! 托盘与系统通知交给伴生进程 simple-tray-host，共享业务经 `ble-notification-core` 驱动

pub mod app;
pub mod http;
pub mod notify;
pub mod tray_config;
pub mod tray_host;
pub mod tray_menu;

mod tray_protocol;
