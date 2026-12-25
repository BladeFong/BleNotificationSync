//! 静默启动与开机自启动两个开关的切换：内存状态、落盘结果、日志文案与返回值。
//!
//! 全部用例都会写配置目录，统一经 `TestCore` 隔离到临时目录。

mod common;

use std::path::Path;

use common::TestCore;

fn read_config_json(path: &Path) -> serde_json::Value {
    let content = std::fs::read_to_string(path).expect("配置文件应已写入");
    serde_json::from_str(&content).expect("配置文件应是合法 JSON")
}

#[test]
fn toggle_silent_mode_flips_flag_persists_and_logs() {
    let mut t = TestCore::new(None);
    // 隔离目录内没有配置文件，初始为关闭
    assert_eq!(t.core.silent_mode(), Ok(false));

    assert!(t.core.toggle_silent_mode(), "返回切换后的状态");
    assert_eq!(t.core.silent_mode(), Ok(true));
    assert_eq!(t.take_logs(), ["静默启动服务已开启"]);
    assert_eq!(
        read_config_json(&t.env.config_file())["silent_mode"],
        serde_json::json!(true)
    );

    assert!(!t.core.toggle_silent_mode(), "返回切换后的状态");
    assert_eq!(t.core.silent_mode(), Ok(false));
    assert_eq!(t.take_logs(), ["静默启动服务已关闭"]);
    assert_eq!(
        read_config_json(&t.env.config_file())["silent_mode"],
        serde_json::json!(false)
    );
}

#[test]
fn set_silent_mode_persists_and_reports_result() {
    let t = TestCore::new(None);

    assert_eq!(
        t.core.set_silent_mode(true),
        Ok("Silent mode enabled".to_string())
    );
    assert_eq!(t.core.silent_mode(), Ok(true));
    assert_eq!(
        read_config_json(&t.env.config_file())["silent_mode"],
        serde_json::json!(true)
    );

    assert_eq!(
        t.core.set_silent_mode(false),
        Ok("Silent mode disabled".to_string())
    );
    assert_eq!(t.core.silent_mode(), Ok(false));
}

#[cfg(not(target_os = "windows"))]
#[test]
fn toggle_autostart_failure_keeps_old_state_and_logs_reason() {
    use ble_notification_core::storage;

    let mut t = TestCore::new(None);
    // 非 Windows 平台恒为关闭
    assert_eq!(storage::get_autostart(), Ok(false));

    // 非 Windows 上自启动不可用，写入必然失败：返回切换前的状态而不是目标状态
    assert!(!t.core.toggle_autostart());

    assert_eq!(
        t.take_logs(),
        ["设置失败：Autostart is only supported on Windows"]
    );
}
