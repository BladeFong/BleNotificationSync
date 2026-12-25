use ble_notification_core::ble::DeviceInfo;
use ble_notification_core::storage::{self, PairedDevice};
use ble_notification_core::CoreHandle;
use tauri::State;

// ── Tauri 命令：薄包装，业务逻辑在共享核心 ──

#[tauri::command]
pub fn start_gatt_server(core: State<'_, CoreHandle>) -> Result<String, String> {
    core.start_service()?;
    Ok("GATT server started".to_string())
}

#[tauri::command]
pub fn stop_gatt_server(core: State<'_, CoreHandle>) -> Result<String, String> {
    core.stop_service()?;
    Ok("GATT server stopped".to_string())
}

#[tauri::command]
pub fn get_status(core: State<'_, CoreHandle>) -> Result<String, String> {
    Ok(if core.is_service_running() { "Running" } else { "Stopped" }.to_string())
}

#[tauri::command]
pub fn get_mac_address(core: State<'_, CoreHandle>) -> Result<String, String> {
    Ok(core.mac_address())
}

#[tauri::command]
pub fn get_device_info(core: State<'_, CoreHandle>) -> Result<DeviceInfo, String> {
    Ok(core.device_info())
}

#[tauri::command]
pub fn get_paired_devices(core: State<'_, CoreHandle>) -> Result<Vec<PairedDevice>, String> {
    core.paired_devices()
}

#[tauri::command]
pub fn add_paired_device(
    core: State<'_, CoreHandle>,
    device_id: String,
    device_name: String,
    app_name: String,
    package_name: String,
    key_hex: String,
) -> Result<String, String> {
    core.add_paired_device(&device_id, &device_name, &app_name, &package_name, &key_hex)
}

#[tauri::command]
pub fn remove_paired_device(
    core: State<'_, CoreHandle>,
    device_id: String,
    package_name: String,
) -> Result<String, String> {
    core.remove_paired_device(&device_id, &package_name)
}

#[tauri::command]
pub fn get_device_key(
    core: State<'_, CoreHandle>,
    device_id: String,
    package_name: String,
) -> Result<String, String> {
    core.device_key(&device_id, &package_name)
}

#[tauri::command]
pub fn set_autostart(enabled: bool) -> Result<String, String> {
    storage::set_autostart(enabled)
}

#[tauri::command]
pub fn get_autostart() -> Result<bool, String> {
    storage::get_autostart()
}

#[tauri::command]
pub fn set_silent_mode(core: State<'_, CoreHandle>, enabled: bool) -> Result<String, String> {
    core.set_silent_mode(enabled)
}

#[tauri::command]
pub fn get_silent_mode(core: State<'_, CoreHandle>) -> Result<bool, String> {
    core.silent_mode()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{IsolatedConfigDir, NoopNotifier, ParkedRuntime};
    use std::sync::Arc;
    use tauri::test::{mock_context, noop_assets, MockRuntime};
    use tauri::{Manager, WebviewUrl};

    /// 托管了共享核心的 MockRuntime 应用：不需要窗口与显示环境，可经 IPC 驱动命令；
    /// 核心持有的运行时只入队不调度，启停命令的状态不随蓝牙硬件环境变化
    fn app_with_core() -> (tauri::App<MockRuntime>, ParkedRuntime) {
        let runtime = ParkedRuntime::new();
        let core = CoreHandle::new(Arc::new(NoopNotifier), runtime.handle());
        let app = tauri::test::mock_builder()
            .manage(core)
            .invoke_handler(tauri::generate_handler![
                start_gatt_server,
                stop_gatt_server,
                get_status,
                get_device_info,
                add_paired_device,
                remove_paired_device,
                get_device_key,
                set_silent_mode,
                get_silent_mode,
                get_paired_devices,
            ])
            .build(mock_context(noop_assets()))
            .expect("构建测试应用失败");
        (app, runtime)
    }

    /// 经 IPC 调用命令，返回 JSON 形式的结果（Err 为命令返回的错误字符串）
    fn invoke(
        webview: &tauri::WebviewWindow<MockRuntime>,
        cmd: &str,
        args: serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        tauri::test::get_ipc_response(
            webview,
            tauri::webview::InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: tauri::ipc::InvokeBody::Json(args),
                headers: Default::default(),
                invoke_key: tauri::test::INVOKE_KEY.to_string(),
            },
        )
        .map(|body| body.deserialize::<serde_json::Value>().unwrap())
    }

    #[test]
    fn service_wrappers_report_status_strings_and_pass_errors_through() {
        let (app, _runtime) = app_with_core();

        assert_eq!(get_status(app.state()), Ok("Stopped".to_string()));
        // 未运行时停止：错误原样交给前端
        assert_eq!(
            stop_gatt_server(app.state()),
            Err("Server not running".to_string())
        );

        assert_eq!(
            start_gatt_server(app.state()),
            Ok("GATT server started".to_string())
        );
        assert_eq!(get_status(app.state()), Ok("Running".to_string()));

        assert_eq!(
            stop_gatt_server(app.state()),
            Ok("GATT server stopped".to_string())
        );
        assert_eq!(get_status(app.state()), Ok("Stopped".to_string()));
    }

    #[test]
    fn commands_accept_camel_case_argument_keys_over_ipc() {
        let _env = IsolatedConfigDir::acquire();
        let (app, _runtime) = app_with_core();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", WebviewUrl::default())
            .build()
            .expect("创建测试 webview 失败");

        // 错误信息来自核心的密钥校验，说明 5 个参数都按前端的 camelCase 键名取到了值
        let err = invoke(
            &webview,
            "add_paired_device",
            serde_json::json!({
                "deviceId": "dev-1",
                "deviceName": "Pixel 9",
                "appName": "聊天",
                "packageName": "com.example.chat",
                "keyHex": "zz",
            }),
        )
        .expect_err("非法 keyHex 应被拒绝");
        assert!(
            err.as_str().unwrap().starts_with("key hex 解码失败"),
            "实际: {}",
            err
        );

        let removed = invoke(
            &webview,
            "remove_paired_device",
            serde_json::json!({ "deviceId": "dev-1", "packageName": "com.example.chat" }),
        )
        .unwrap();
        assert_eq!(removed, serde_json::json!("Device dev-1 package com.example.chat removed"));

        let err = invoke(
            &webview,
            "get_device_key",
            serde_json::json!({ "deviceId": "dev-1", "packageName": "com.example.chat" }),
        )
        .expect_err("未绑定设备不应有密钥");
        assert_eq!(err, serde_json::json!("Device not found"));

        // 返回形状须与前端读取方式一致：布尔、设备数组、含 name 字段的对象
        let result = invoke(&webview, "set_silent_mode", serde_json::json!({ "enabled": true }))
            .unwrap();
        assert_eq!(result, serde_json::json!("Silent mode enabled"));
        assert_eq!(
            invoke(&webview, "get_silent_mode", serde_json::json!({})).unwrap(),
            serde_json::json!(true)
        );
        assert_eq!(
            invoke(&webview, "get_paired_devices", serde_json::json!({})).unwrap(),
            serde_json::json!([])
        );

        let info = invoke(&webview, "get_device_info", serde_json::json!({})).unwrap();
        assert_eq!(info.as_object().map(|o| o.len()), Some(1));
        assert!(info["name"].is_string());
    }
}
