//! `TrayMenuId` 的标识映射、解析与排序契约：托盘配置生成与宿主事件共用同一份标识。

use std::collections::BTreeSet;
use std::str::FromStr;

use ble_notification_sync_web::tray_menu::{TrayMenuId, ALL_MENU_IDS};

#[test]
fn menu_ids_map_to_host_protocol_names_and_parse_back() {
    let expected = [
        (TrayMenuId::BleService, "ble_service"),
        (TrayMenuId::Autostart, "autostart"),
        (TrayMenuId::Silent, "silent"),
        (TrayMenuId::Quit, "quit"),
    ];
    assert_eq!(ALL_MENU_IDS.len(), expected.len());
    for (index, (id, name)) in expected.into_iter().enumerate() {
        assert_eq!(ALL_MENU_IDS[index], id, "ALL_MENU_IDS 顺序应与菜单顺序一致");
        assert_eq!(id.as_str(), name);
        assert_eq!(TrayMenuId::from_str(name), Ok(id));
    }
}

#[test]
fn unknown_menu_id_strings_are_rejected() {
    for raw in [
        "",
        "BleService",
        "ble-service",
        " ble_service",
        "ble_service ",
        "show",
        "open_console",
        "quit_all",
    ] {
        assert_eq!(
            TrayMenuId::from_str(raw),
            Err(()),
            "未登记的菜单标识不应被解析: {:?}",
            raw
        );
    }
}

#[test]
fn only_quit_is_not_checkable() {
    assert!(TrayMenuId::BleService.is_checkable());
    assert!(TrayMenuId::Autostart.is_checkable());
    assert!(TrayMenuId::Silent.is_checkable());
    assert!(!TrayMenuId::Quit.is_checkable());
}

#[test]
fn menu_id_order_follows_menu_order_and_is_unique() {
    let mut sorted = ALL_MENU_IDS.to_vec();
    sorted.sort();
    assert_eq!(sorted, ALL_MENU_IDS.to_vec(), "Ord 顺序应与菜单项顺序一致");
    assert!(TrayMenuId::BleService < TrayMenuId::Autostart);
    assert!(TrayMenuId::Autostart < TrayMenuId::Silent);
    assert!(TrayMenuId::Silent < TrayMenuId::Quit);

    let names: BTreeSet<&str> = ALL_MENU_IDS.iter().map(|id| id.as_str()).collect();
    assert_eq!(names.len(), ALL_MENU_IDS.len());
}
