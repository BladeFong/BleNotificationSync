mod commands;
mod event_handler;
mod notify;
#[cfg(test)]
mod test_support;

use std::sync::{Arc, Mutex};
use ble_notification_core::{locale, storage, CoreEvent, CoreHandle};
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem},
    tray::{TrayIcon, TrayIconBuilder, TrayIconEvent, MouseButton, MouseButtonState},
    Emitter, Manager, WindowEvent,
};

/// 托盘菜单项 id：菜单构建与事件分派共用同一份
pub(crate) const MENU_SHOW: &str = "show";
pub(crate) const MENU_BLE_SERVICE: &str = "ble_service";
pub(crate) const MENU_AUTOSTART: &str = "autostart";
pub(crate) const MENU_SILENT: &str = "silent";
pub(crate) const MENU_QUIT: &str = "quit";

/// Global state for menu updates
pub struct AppState {
    pub ble_service_item: Arc<Mutex<Option<CheckMenuItem<tauri::Wry>>>>,
    pub autostart_item: Arc<Mutex<Option<CheckMenuItem<tauri::Wry>>>>,
    pub silent_item: Arc<Mutex<Option<CheckMenuItem<tauri::Wry>>>>,
    pub _tray_icon: Mutex<Option<TrayIcon>>,
}

/// # Safety
///
/// AppState 的所有字段都通过 Mutex 保护，CheckMenuItem 和 TrayIcon
/// 只在主线程（setup 阶段）创建，其他线程只通过 Mutex 同步访问。
/// Tauri 的状态管理系统需要 Send + Sync，因此手动实现是安全的。
unsafe impl Send for AppState {}
unsafe impl Sync for AppState {}

impl AppState {
    pub fn new() -> Self {
        Self {
            ble_service_item: Arc::new(Mutex::new(None)),
            autostart_item: Arc::new(Mutex::new(None)),
            silent_item: Arc::new(Mutex::new(None)),
            _tray_icon: Mutex::new(None),
        }
    }

    pub fn set_ble_service_checked(&self, checked: bool) {
        if let Ok(guard) = self.ble_service_item.lock() {
            if let Some(item) = &*guard {
                let _ = item.set_checked(checked);
            }
        }
    }

    pub fn set_autostart_checked(&self, checked: bool) {
        if let Ok(guard) = self.autostart_item.lock() {
            if let Some(item) = &*guard {
                let _ = item.set_checked(checked);
            }
        }
    }

    pub fn set_silent_checked(&self, checked: bool) {
        if let Ok(guard) = self.silent_item.lock() {
            if let Some(item) = &*guard {
                let _ = item.set_checked(checked);
            }
        }
    }
}

/// 把核心事件转发到前端与托盘菜单
fn forward_core_events(
    app_handle: tauri::AppHandle,
    core: CoreHandle,
    mut rx: tokio::sync::broadcast::Receiver<CoreEvent>,
) {
    tauri::async_runtime::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(event) => event,
                // 订阅方处理过慢时有事件被丢弃：其中可能含最后一条状态，按核心当前状态补一次同步
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    apply_ble_status(&app_handle, core.is_service_running());
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            match event {
                CoreEvent::Log(message) => {
                    let _ = app_handle.emit("log-message", message);
                }
                CoreEvent::BleStatus(running) => apply_ble_status(&app_handle, running),
                CoreEvent::DeviceRegistered(payload) => {
                    let _ = app_handle.emit("device-registered", payload);
                }
            }
        }
    });
}

/// 把 BLE 服务状态同步到前端与托盘“启动服务”的勾选
fn apply_ble_status(app_handle: &tauri::AppHandle, running: bool) {
    let _ = app_handle.emit("ble-status-sync", running);
    if let Some(app_state) = app_handle.try_state::<AppState>() {
        app_state.set_ble_service_checked(running);
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            commands::start_gatt_server,
            commands::stop_gatt_server,
            commands::get_status,
            commands::get_mac_address,
            commands::get_device_info,
            commands::get_paired_devices,
            commands::add_paired_device,
            commands::remove_paired_device,
            commands::get_device_key,
            commands::set_autostart,
            commands::get_autostart,
            commands::set_silent_mode,
            commands::get_silent_mode,
        ])
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let _ = window.hide();
                api.prevent_close();
            }
        })
        .setup(|app| {
            // 共享业务核心：通知实现与异步运行时由本版注入
            let runtime = tauri::async_runtime::handle().inner().clone();
            let notifier = Arc::new(notify::TauriNotifier::new(
                app.config().identifier.clone(),
                runtime.clone(),
            ));
            let core = CoreHandle::new(notifier, runtime);
            app.manage(core.clone());
            forward_core_events(app.handle().clone(), core.clone(), core.events().subscribe());

            // Check settings
            let silent_enabled = core.silent_mode().unwrap_or(false);
            let autostart_enabled = storage::get_autostart().unwrap_or(false);

            // i18n menu text
            let mt = locale::tray_menu_text();

            // Create menu items
            let show_item = MenuItem::with_id(app, MENU_SHOW, mt.show, true, None::<&str>)?;
            let ble_service_item = CheckMenuItem::with_id(app, MENU_BLE_SERVICE, mt.start_service, true, false, None::<&str>)?;
            let auto_start_item = CheckMenuItem::with_id(app, MENU_AUTOSTART, mt.autostart, true, autostart_enabled, None::<&str>)?;
            let silent_item = CheckMenuItem::with_id(app, MENU_SILENT, mt.silent, true, silent_enabled, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, MENU_QUIT, mt.quit, true, None::<&str>)?;

            // Save references for dynamic updates
            let ble_service_ref = ble_service_item.clone();
            let autostart_ref = auto_start_item.clone();
            let silent_ref = silent_item.clone();

            let menu = Menu::with_items(app, &[
                &show_item, &ble_service_item,
                &auto_start_item, &silent_item,
                &quit_item,
            ])?;

            // Store in AppState
            let app_state = app.state::<AppState>();
            *app_state.ble_service_item.lock().unwrap() = Some(ble_service_ref);
            *app_state.autostart_item.lock().unwrap() = Some(autostart_ref);
            *app_state.silent_item.lock().unwrap() = Some(silent_ref);

            // Build tray with menu（保存 handle 防止被 drop）
            let tray = TrayIconBuilder::new()
                .icon(app.default_window_icon().cloned().unwrap())
                .menu(&menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app_handle, event| {
                    event_handler::handle_menu_event(app_handle, event.id().0.as_str());
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        event_handler::show_window(tray.app_handle());
                    }
                })
                .build(app)?;
            *app_state._tray_icon.lock().unwrap() = Some(tray);

            // Handle silent mode on startup
            if silent_enabled {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
                event_handler::start_ble_service(app.handle());
            } else {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.set_focus();
                }
            }

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|_app_handle, _event| {});
}

#[cfg(test)]
mod tests {
    // 用例仅限 Windows 与 Linux：其余平台上导入与辅助函数会被编译掉而无人使用
    #![allow(dead_code, unused_imports)]

    use super::*;
    use crate::test_support::{
        can_create_wry_app, headless_app, record_payloads, IsolatedConfigDir, NoopNotifier,
        ParkedRuntime,
    };
    use ble_notification_core::CoreEvent;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;
    use tauri::Listener;

    /// 依赖真实 `tauri::AppHandle` 的外壳接线检查的唯一用例入口：`AppHandle` 绑定 Wry 运行时，
    /// 而 Wry 应用在一个进程内只能创建一次（Linux 的 GTK 应用对象与主上下文是进程级单例），
    /// 所以事件转发与托盘菜单分派共用同一个应用、在这里依次进行。
    /// 仅限 Windows 与 Linux：这两个平台的 Wry 运行时允许在非主线程创建；
    /// Linux 上没有显示服务（`DISPLAY` 与 `WAYLAND_DISPLAY` 均未设置）时跳过，
    /// 这部分检查需在有显示服务的环境里运行才能生效
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn shell_wiring_with_real_app_handle() {
        if !can_create_wry_app() {
            eprintln!("已跳过：创建 Wry 应用需要显示服务，请设置 DISPLAY 或 WAYLAND_DISPLAY 后重跑");
            return;
        }
        // 菜单里的静默开关会落盘：整个用例期间配置目录都指向临时目录
        let _env = IsolatedConfigDir::acquire();
        let app = headless_app();
        // 服务状态只随启停调用变化，不依赖蓝牙硬件
        let runtime = ParkedRuntime::new();
        let core = CoreHandle::new(Arc::new(NoopNotifier), runtime.handle());
        app.manage(core.clone());

        // 先核对菜单分派：此时还没有事件转发任务，ble-status-sync 只会来自“显示窗口”
        let ble_status = crate::event_handler::tests::tray_menu_ids_dispatch_to_matching_actions(
            &app, &core,
        );
        forwards_core_events_and_resyncs_after_lagged(&app, &core, ble_status);
    }

    fn forwards_core_events_and_resyncs_after_lagged(
        app: &tauri::App,
        core: &CoreHandle,
        ble_status: mpsc::Receiver<String>,
    ) {
        let device_registered = record_payloads(app.handle(), "device-registered");

        // 监听回调在转发任务所在线程同步执行：让首条日志卡住回调，即可确定性地制造积压
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let first_log = AtomicBool::new(true);
        app.handle().listen("log-message", move |_event| {
            if first_log.swap(false, Ordering::SeqCst) {
                entered_tx.send(()).unwrap();
                // 等测试线程灌完积压再放行
                let _ = release_rx.recv();
            }
        });

        // 服务此时处于运行中（菜单分派阶段留下）
        assert!(core.is_service_running());
        forward_core_events(
            app.handle().clone(),
            core.clone(),
            core.events().subscribe(),
        );

        core.events().emit(CoreEvent::Log("首条日志".to_string()));
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("转发任务应处理首条日志");

        // 转发任务被卡住期间灌入超过总线容量（256）的事件
        for i in 0..300 {
            core.events().emit(CoreEvent::Log(format!("积压 {}", i)));
        }
        release_tx.send(()).unwrap();

        // 订阅方落后、丢掉了部分事件：按核心当前状态补发一次同步
        let resync = ble_status
            .recv_timeout(Duration::from_secs(10))
            .expect("Lagged 后应补发 ble-status-sync");
        assert_eq!(resync, "true", "补发的状态应取自核心当前的运行状态");

        // 转发循环没有因 Lagged 退出：其后的事件照常转发
        core.events().emit(CoreEvent::DeviceRegistered(
            r#"{"device_id":"d1"}"#.to_string(),
        ));
        let registered = device_registered
            .recv_timeout(Duration::from_secs(10))
            .expect("Lagged 之后的事件仍应转发");
        assert_eq!(registered, r#""{\"device_id\":\"d1\"}""#);
    }
}
