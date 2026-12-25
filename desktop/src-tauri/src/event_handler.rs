use ble_notification_core::CoreHandle;
use tauri::{AppHandle, Emitter, Manager};

use crate::{MENU_AUTOSTART, MENU_BLE_SERVICE, MENU_QUIT, MENU_SHOW, MENU_SILENT};

// ── 菜单事件分派（数据驱动） ──

type MenuHandler = fn(&AppHandle);

static MENU_HANDLERS: &[(&str, MenuHandler)] = &[
    (MENU_SHOW, show_window as MenuHandler),
    (MENU_BLE_SERVICE, toggle_ble_service as MenuHandler),
    (MENU_AUTOSTART, toggle_autostart as MenuHandler),
    (MENU_SILENT, toggle_silent_mode as MenuHandler),
    (MENU_QUIT, quit_app as MenuHandler),
];

pub fn handle_menu_event(app_handle: &AppHandle, event_id: &str) {
    for (id, handler) in MENU_HANDLERS {
        if *id == event_id {
            handler(app_handle);
            return;
        }
    }
}

// ── 窗口 ──

/// 显示主窗口并同步当前 BLE 状态到前端
pub fn show_window(app_handle: &AppHandle) {
    if let Some(window) = app_handle.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
    let is_running = app_handle.state::<CoreHandle>().is_service_running();
    let _ = app_handle.emit("ble-status-sync", is_running);
}

// ── BLE 服务 ──

/// 托盘菜单：切换 BLE 服务启停（日志由 start_service/stop_service 统一发出）
pub fn toggle_ble_service(app_handle: &AppHandle) {
    app_handle.state::<CoreHandle>().toggle_service();
}

/// 静默模式：直接启动 BLE 服务
pub fn start_ble_service(app_handle: &AppHandle) {
    let _ = app_handle.state::<CoreHandle>().start_service();
}

// ── 设置 ──

fn toggle_autostart(app_handle: &AppHandle) {
    let enabled = app_handle.state::<CoreHandle>().toggle_autostart();
    // 写入失败时把托盘勾选恢复为实际状态
    if let Some(app_state) = app_handle.try_state::<crate::AppState>() {
        app_state.set_autostart_checked(enabled);
    }
}

fn toggle_silent_mode(app_handle: &AppHandle) {
    let enabled = app_handle.state::<CoreHandle>().toggle_silent_mode();
    // 更新托盘勾选
    if let Some(app_state) = app_handle.try_state::<crate::AppState>() {
        app_state.set_silent_checked(enabled);
    }
}

// ── 退出 ──

fn quit_app(app_handle: &AppHandle) {
    let _ = app_handle.state::<CoreHandle>().stop_service();
    std::process::exit(0);
}

#[cfg(test)]
pub(crate) mod tests {
    /// 托盘创建的每个菜单项都必须有处理函数：菜单构建与分派表共用同一组 id 常量，
    /// 新增菜单项却漏登记处理函数（点击后无反应）、留下重复登记或托盘并不创建的处理函数，
    /// 都在这里暴露
    #[test]
    fn tray_menu_ids_match_the_dispatch_table() {
        use super::MENU_HANDLERS;
        use crate::{MENU_AUTOSTART, MENU_BLE_SERVICE, MENU_QUIT, MENU_SHOW, MENU_SILENT};

        let mut tray_ids = [MENU_SHOW, MENU_BLE_SERVICE, MENU_AUTOSTART, MENU_SILENT, MENU_QUIT];
        tray_ids.sort_unstable();
        let mut handled_ids: Vec<&str> = MENU_HANDLERS.iter().map(|(id, _)| *id).collect();
        handled_ids.sort_unstable();

        assert_eq!(handled_ids, tray_ids);
    }

    /// 托管了核心与 `AppState` 的 Wry 应用由调用方创建并传入：一个进程内只能存在一个 Wry 应用
    /// （Linux 的 GTK 应用对象与主上下文都是进程级单例），所以这里不标 `#[test]`，
    /// 由 `crate::tests::shell_wiring_with_real_app_handle` 统一驱动。
    ///
    /// 逐个核对菜单 id 实际触发的动作。`autostart`（Windows 上直接写注册表）与 `quit`
    /// （结束进程）不能在单元测试里触发，它们只由上面的 id 对应用例覆盖。
    /// 返回 `ble-status-sync` 的订阅通道（其中的载荷已取空），服务停在运行中
    #[cfg(any(windows, target_os = "linux"))]
    pub(crate) fn tray_menu_ids_dispatch_to_matching_actions(
        app: &tauri::App,
        core: &ble_notification_core::CoreHandle,
    ) -> std::sync::mpsc::Receiver<String> {
        use crate::event_handler::{handle_menu_event, start_ble_service};
        use crate::test_support::record_payloads;
        use crate::{MENU_BLE_SERVICE, MENU_SHOW, MENU_SILENT};
        use std::time::Duration;

        let ble_status = record_payloads(app.handle(), "ble-status-sync");

        // “启动服务”：切换服务启停
        handle_menu_event(app.handle(), MENU_BLE_SERVICE);
        assert!(core.is_service_running(), "点击“启动服务”后应启动");
        handle_menu_event(app.handle(), MENU_BLE_SERVICE);
        assert!(!core.is_service_running(), "再次点击应停止");

        // “静默启动服务”：切换静默开关
        assert_eq!(core.silent_mode(), Ok(false));
        handle_menu_event(app.handle(), MENU_SILENT);
        assert_eq!(core.silent_mode(), Ok(true), "点击“静默启动服务”后应开启");

        // “显示窗口”：向前端同步当前服务状态
        handle_menu_event(app.handle(), MENU_SHOW);
        let synced = ble_status
            .recv_timeout(Duration::from_secs(10))
            .expect("显示窗口时应同步一次 ble-status-sync");
        assert_eq!(synced, "false");

        // 未登记的 id 不触发任何动作
        handle_menu_event(app.handle(), "not-a-menu-id");
        assert!(!core.is_service_running());
        assert_eq!(core.silent_mode(), Ok(true));

        // 静默启动时直接拉起服务
        start_ble_service(app.handle());
        assert!(core.is_service_running());
        ble_status
    }
}
