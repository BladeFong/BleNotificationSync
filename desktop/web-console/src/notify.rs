//! Web 版系统通知实现：通知经伴生托盘宿主弹出

use std::path::PathBuf;
use tokio::runtime::Handle;

use ble_notification_core::config;
use ble_notification_core::{Notifier, NotifyLog};

use crate::tray_host::{TrayHost, TrayNotification};

/// 通知在 Windows 操作中心的停留时长：与 Tauri 版“Toast 展示 3 分钟后清理操作中心”对齐。
/// 宿主仅在 WinRT Toast 路径（传入 `--aumid` 且已注册）应用，其他通知路径忽略
pub const NOTIFY_EXPIRE_AFTER_MS: u32 = 180_000;

/// 经伴生托盘宿主弹出系统通知的 Notifier 实现
pub struct TrayHostNotifier {
    /// 宿主客户端，与托盘菜单共用同一个宿主进程
    tray: TrayHost,
    /// 发送通知所用的异步运行时
    runtime: Handle,
}

impl TrayHostNotifier {
    pub fn new(tray: TrayHost, runtime: Handle) -> Self {
        Self { tray, runtime }
    }
}

impl Notifier for TrayHostNotifier {
    /// 弹出系统通知（图标取 package 对应的缓存 PNG）
    fn send(&self, log: NotifyLog, title: &str, body: &str, package: Option<&str>) {
        let tray = self.tray.clone();
        let sent = format!("通知已发送: {} - {}", title, body);
        let title = title.to_string();
        let body = body.to_string();
        let package = package.map(str::to_string);
        // 图标路径的查询要碰文件系统，放进任务里做，不占通知调用方的线程
        self.runtime.spawn(async move {
            let notification = TrayNotification {
                title,
                body,
                icon: notification_icon(package.as_deref()),
                expire_after: Some(NOTIFY_EXPIRE_AFTER_MS),
            };
            match tray.notify(notification).await {
                Ok(()) => log.log(sent),
                Err(e) => log.log(format!("通知发送失败: {}", e)),
            }
        });
    }
}

/// package 对应的缓存图标（存在时），转成绝对路径：宿主是另一个进程，按它自己的工作目录解析相对路径
fn notification_icon(package: Option<&str>) -> Option<PathBuf> {
    let path = config::get_app_icon_path(package?)?;
    std::path::absolute(path).ok()
}
