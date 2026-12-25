//! 绑定设备列表的读取，以及增删查在触达系统凭据库之前的输入校验。
//!
//! `add_paired_device` / `remove_paired_device` / `device_key` 的成功路径都会直达系统凭据库
//! （Windows 凭据管理器 / macOS Keychain / Linux Secret Service），核心没有提供可替换的出口，
//! 测试只覆盖凭据库之前的分支，成功路径留待有注入点后补齐。

mod common;

use common::TestCore;

const CONFIG_JSON: &str = r#"{
  "silent_mode": true,
  "devices": [
    {
      "device_id": "android-id-1",
      "device_name": "Pixel 9",
      "app_name": "聊天",
      "package_name": "com.example.chat",
      "paired_at": "2026-01-02T03:04:05+00:00"
    }
  ]
}"#;

#[test]
fn silent_mode_and_devices_are_loaded_from_config() {
    let t = TestCore::new(Some(CONFIG_JSON));

    assert_eq!(t.core.silent_mode(), Ok(true));
    let devices = t.core.paired_devices().expect("读取绑定设备列表失败");
    assert_eq!(devices.len(), 1);
    // 前端按 snake_case 字段名读取设备列表
    assert_eq!(
        serde_json::to_value(&devices[0]).unwrap(),
        serde_json::json!({
            "device_id": "android-id-1",
            "device_name": "Pixel 9",
            "app_name": "聊天",
            "package_name": "com.example.chat",
            "paired_at": "2026-01-02T03:04:05+00:00",
        })
    );

    // 切换静默开关只改开关位，不能把设备列表冲掉
    assert!(!t.core.toggle_silent_mode());
    let saved: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(t.env.config_file()).expect("配置文件应仍存在"),
    )
    .unwrap();
    assert_eq!(saved["silent_mode"], serde_json::json!(false));
    assert_eq!(saved["devices"].as_array().unwrap().len(), 1);
}

#[test]
fn add_paired_device_rejects_bad_key_hex_before_touching_storage() {
    let t = TestCore::new(None);

    let err = t
        .core
        .add_paired_device("dev-1", "Pixel 9", "聊天", "com.example.chat", "zz")
        .expect_err("非法的 key hex 应被拒绝");

    assert!(err.starts_with("key hex 解码失败"), "实际错误: {}", err);
    assert!(t.core.paired_devices().unwrap().is_empty());
    assert!(
        !t.env.config_file().exists(),
        "密钥校验失败不应登记设备，也不应落盘"
    );
}

/// key hex 能解码但长度不是 32 字节时必须返回错误，不能 panic：
/// 该函数可由前端经 IPC 直接调用，panic 会发生在持有设备表锁的期间
#[test]
fn add_paired_device_rejects_wrong_length_key_with_error() {
    let t = TestCore::new(None);
    let too_long = "ab".repeat(33);

    for (key_hex, len) in [("aabb", 2usize), (too_long.as_str(), 33)] {
        let err = t
            .core
            .add_paired_device("dev-1", "Pixel 9", "聊天", "com.example.chat", key_hex)
            .expect_err("长度不是 32 字节的 key 应被拒绝");
        assert_eq!(err, format!("密钥长度错误: {}", len));
    }

    // 被拒绝后设备表锁不能处于毒化状态，设备表与配置文件都不留痕迹
    assert!(t.core.paired_devices().unwrap().is_empty());
    assert!(
        !t.env.config_file().exists(),
        "长度非法的密钥不应登记设备，也不应落盘"
    );
}

#[test]
fn unknown_device_queries_are_rejected_before_reaching_keyring() {
    let t = TestCore::new(None);

    assert_eq!(
        t.core.device_key("dev-none", "com.example.none"),
        Err("Device not found".to_string())
    );

    // 未登记的设备不存在的密钥无需擦除：不报错，列表保持为空
    assert_eq!(
        t.core.remove_paired_device("dev-none", "com.example.none"),
        Ok("Device dev-none package com.example.none removed".to_string())
    );
    assert!(t.core.paired_devices().unwrap().is_empty());
}
