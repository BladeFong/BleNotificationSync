//! 配对二维码依赖的本机标识：设备名与 GATT 服务 UUID。

mod common;

use ble_notification_core::ble;
use common::TestCore;

#[test]
fn device_info_reports_computer_name_and_falls_back() {
    let t = TestCore::new(None);
    let original = std::env::var_os("COMPUTERNAME");

    std::env::set_var("COMPUTERNAME", "V-TEST-PC");
    // 前端读取返回值的 name 字段拼装配对二维码
    assert_eq!(
        serde_json::to_value(t.core.device_info()).unwrap(),
        serde_json::json!({ "name": "V-TEST-PC" })
    );

    std::env::remove_var("COMPUTERNAME");
    assert_eq!(
        serde_json::to_value(t.core.device_info()).unwrap(),
        serde_json::json!({ "name": "UnknownPC" })
    );

    match original {
        Some(value) => std::env::set_var("COMPUTERNAME", value),
        None => std::env::remove_var("COMPUTERNAME"),
    }
}

#[test]
fn service_uuid_matches_the_pairing_contract() {
    // Android 客户端按该 UUID 查找 GATT 服务，前端二维码内容也写死同一个值
    assert_eq!(ble::SERVICE_UUID, "9e1d51a4-9c86-4447-9759-f6222b0f4b36");
}
