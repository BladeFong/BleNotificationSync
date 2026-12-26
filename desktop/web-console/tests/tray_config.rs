//! 托盘资源生成：配置符合 simple-tray-host 的校验规则，图标落盘且内容未变时不重写。

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use ble_notification_core::locale;
use ble_notification_sync_web::tray_config::{self, TrayConfigError, TrayMenuChecks};
use serde_json::Value;

use common::TestDir;

const CONSOLE_URL: &str = "http://127.0.0.1:8080/console";

fn read_config(path: &Path) -> Value {
    let content = fs::read_to_string(path).expect("配置文件应存在");
    serde_json::from_str(&content).expect("配置文件应是合法 JSON")
}

fn set_readonly(path: &Path, readonly: bool) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if readonly { 0o444 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("设置文件权限失败");
    }
    #[cfg(windows)]
    {
        let mut permissions = fs::metadata(path)
            .expect("读取文件元数据失败")
            .permissions();
        permissions.set_readonly(readonly);
        fs::set_permissions(path, permissions).expect("设置文件权限失败");
    }
}

#[test]
fn write_generates_host_compliant_five_item_menu_with_initial_checks() {
    let dir = TestDir::new("config-menu");
    let output_dir = dir.path().join("resources");
    let checks = TrayMenuChecks {
        service_running: true,
        autostart: false,
        silent: true,
    };

    let config_path =
        tray_config::write(&output_dir, CONSOLE_URL, checks).expect("生成托盘资源失败");
    assert_eq!(config_path, output_dir.join("tray-config.json"));
    assert!(output_dir.join("tray-icon.png").is_file());

    let config = read_config(&config_path);
    assert_eq!(config["icon"], "tray-icon.png");
    assert_eq!(config["tooltip"], "BLE Notification Sync");

    let text = locale::tray_menu_text();
    let menu = config["menu"].as_array().expect("menu 应为数组");
    assert_eq!(menu.len(), 5, "菜单固定五项");

    // 首项：打开控制台的 URL 项，无 id、无 checked、不上报点击
    let console = menu[0].as_object().expect("URL 项应为对象");
    assert_eq!(
        console.get("text").and_then(Value::as_str),
        Some(text.open_console)
    );
    assert_eq!(
        console.get("url").and_then(Value::as_str),
        Some(CONSOLE_URL)
    );
    assert!(!console.contains_key("id"), "URL 项不能带 id");
    assert!(!console.contains_key("checked"), "URL 项不能带 checked");
    assert!(!console.contains_key("submenu"));
    assert!(!console.contains_key("disabled"));

    // 三个复选项：按固定顺序，各自带 id、文案与初始勾选态
    let expected_checks = [
        ("ble_service", text.start_service, checks.service_running),
        ("autostart", text.autostart, checks.autostart),
        ("silent", text.silent, checks.silent),
    ];
    for (offset, (id, label, checked)) in expected_checks.into_iter().enumerate() {
        let item = menu[offset + 1].as_object().expect("复选项应为对象");
        assert_eq!(item.get("id").and_then(Value::as_str), Some(id));
        assert_eq!(item.get("text").and_then(Value::as_str), Some(label));
        assert_eq!(
            item.get("checked").and_then(Value::as_bool),
            Some(checked),
            "{}",
            id
        );
        assert!(!item.contains_key("url"));
        assert!(!item.contains_key("submenu"));
    }

    // 末项：退出动作项，无 checked
    let quit = menu[4].as_object().expect("退出项应为对象");
    assert_eq!(quit.get("id").and_then(Value::as_str), Some("quit"));
    assert_eq!(quit.get("text").and_then(Value::as_str), Some(text.quit));
    assert!(!quit.contains_key("checked"), "退出项不能带 checked");
    assert!(!quit.contains_key("url"));

    // 菜单项 id 全局唯一
    let ids: Vec<&str> = menu
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .collect();
    let unique: BTreeSet<&str> = ids.iter().copied().collect();
    assert_eq!(ids.len(), 4);
    assert_eq!(unique.len(), ids.len(), "菜单项 id 不能重复");
}

#[test]
fn write_rewrites_config_when_checks_change() {
    let dir = TestDir::new("config-rewrite");
    let output_dir = dir.path().join("resources");

    let first = TrayMenuChecks {
        service_running: false,
        autostart: false,
        silent: false,
    };
    let path = tray_config::write(&output_dir, CONSOLE_URL, first).unwrap();
    let menu = read_config(&path)["menu"].as_array().unwrap().clone();
    for index in 1..=3 {
        assert_eq!(menu[index]["checked"], false);
    }

    let second = TrayMenuChecks {
        service_running: true,
        autostart: true,
        silent: false,
    };
    let path_again = tray_config::write(&output_dir, CONSOLE_URL, second).unwrap();
    assert_eq!(path, path_again);
    let config = read_config(&path);
    let menu = config["menu"].as_array().unwrap();
    assert_eq!(menu.len(), 5);
    assert_eq!(menu[1]["checked"], true);
    assert_eq!(menu[2]["checked"], true);
    assert_eq!(menu[3]["checked"], false);
    // 菜单结构保持不变
    assert_eq!(menu[0]["url"], CONSOLE_URL);
    assert_eq!(menu[4]["id"], "quit");
}

#[test]
fn write_rejects_console_urls_host_would_refuse() {
    let invalid = [
        "",
        "127.0.0.1:8080",
        "example.com/console",
        "ftp://example.com/console",
        "file:///tmp/index.html",
        "http://",
        "https://",
        "https:///console",
        "http://?query=1",
        "http://#fragment",
        "http:example.com",
        "javascript:alert(1)",
    ];
    for (index, url) in invalid.into_iter().enumerate() {
        let dir = TestDir::new(&format!("config-invalid-{}", index));
        let output_dir = dir.path().join("resources");
        let result = tray_config::write(&output_dir, url, TrayMenuChecks::default());
        match result {
            Err(TrayConfigError::InvalidConsoleUrl(rejected)) => {
                assert_eq!(rejected, url, "错误应携带被拒绝的地址");
            }
            other => panic!("非法控制台地址 {:?} 应被拒绝，实际 {:?}", url, other),
        }
        assert!(
            !output_dir.exists(),
            "校验失败时不应创建资源目录或写文件: {:?}",
            url
        );
    }
}

#[test]
fn write_accepts_absolute_http_and_https_urls_with_host() {
    let valid = [
        "http://example.com",
        "https://example.com",
        "http://127.0.0.1:8080/console",
        "https://example.com:8443/console?x=1#section",
        "HTTP://Example.COM/Console",
    ];
    for (index, url) in valid.into_iter().enumerate() {
        let dir = TestDir::new(&format!("config-valid-{}", index));
        let output_dir = dir.path().join("resources");
        let path = tray_config::write(&output_dir, url, TrayMenuChecks::default())
            .unwrap_or_else(|error| panic!("合法控制台地址 {:?} 被拒绝: {}", url, error));
        let config = read_config(&path);
        assert_eq!(config["menu"][0]["url"], url);
    }
}

#[test]
fn icon_written_once_and_restored_if_content_changes() {
    let dir = TestDir::new("config-icon");
    let output_dir = dir.path().join("resources");
    let path = tray_config::write(&output_dir, CONSOLE_URL, TrayMenuChecks::default()).unwrap();
    let icon_path = output_dir.join("tray-icon.png");
    let original = fs::read(&icon_path).expect("图标应已写入");
    assert!(original.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));

    // 图标内容未变时再次生成：设为只读，若被重写就会失败
    set_readonly(&icon_path, true);
    let new_url = "https://example.com/console";
    let result = tray_config::write(&output_dir, new_url, TrayMenuChecks::default());
    set_readonly(&icon_path, false);
    assert!(
        result.is_ok(),
        "图标内容未变时不应重写已有图标: {:?}",
        result.err()
    );
    assert_eq!(fs::read(&icon_path).unwrap(), original);
    // 配置本身照常更新
    assert_eq!(read_config(&path)["menu"][0]["url"], new_url);

    // 图标内容被破坏时重新写入正确内容
    fs::write(&icon_path, b"broken").unwrap();
    tray_config::write(&output_dir, CONSOLE_URL, TrayMenuChecks::default()).unwrap();
    assert_eq!(fs::read(&icon_path).unwrap(), original);
}

#[test]
fn io_failure_reports_operation_and_path_context() {
    let dir = TestDir::new("config-io");
    let blocked = dir.path().join("resource-root");
    fs::write(&blocked, b"not a directory").unwrap();

    let result = tray_config::write(&blocked, CONSOLE_URL, TrayMenuChecks::default());
    match result {
        Err(TrayConfigError::Io { operation, source }) => {
            assert!(operation.contains("创建托盘资源目录"));
            assert!(!source.to_string().is_empty());
        }
        other => panic!("目录被普通文件占用时应返回 Io 错误，实际 {:?}", other),
    }
    // 错误文案包含操作与底层原因
    let error = TrayConfigError::Io {
        operation: "创建托盘资源目录".to_string(),
        source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "拒绝访问"),
    };
    let text = error.to_string();
    assert!(text.contains("创建托盘资源目录"));
    assert!(text.contains("拒绝访问"));
}
