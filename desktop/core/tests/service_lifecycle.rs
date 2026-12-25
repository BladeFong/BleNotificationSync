//! 服务启停的状态机与事件序列。
//!
//! 前端按 `ble-status-sync` 的载荷、托盘按 `BleStatus` 同步“启动服务”的勾选，
//! 日志行与状态事件的先后顺序以及“已处于目标状态时不动作”都属于对外契约。

mod common;

use ble_notification_core::CoreEvent;
use common::TestCore;

fn start_sequence() -> Vec<CoreEvent> {
    vec![
        CoreEvent::Log("正在启动服务...".to_string()),
        CoreEvent::BleStatus(true),
    ]
}

fn stop_sequence() -> Vec<CoreEvent> {
    vec![
        CoreEvent::Log("GATT 服务已停止".to_string()),
        CoreEvent::BleStatus(false),
    ]
}

#[test]
fn start_service_emits_log_then_running_status() {
    let mut t = TestCore::new(None);
    assert!(!t.core.is_service_running());

    t.core.start_service().expect("未运行时应能启动");

    assert!(t.core.is_service_running());
    assert_eq!(t.take_events(), start_sequence());
}

#[test]
fn stop_service_emits_log_then_stopped_status() {
    let mut t = TestCore::new(None);
    t.core.start_service().expect("未运行时应能启动");
    t.take_events();

    t.core.stop_service().expect("运行中应能停止");

    assert!(!t.core.is_service_running());
    assert_eq!(t.take_events(), stop_sequence());
}

#[test]
fn stop_service_when_not_running_fails_without_events() {
    let mut t = TestCore::new(None);

    assert_eq!(t.core.stop_service(), Err("Server not running".to_string()));

    assert!(t.take_events().is_empty(), "未运行时停止不应发出日志或状态事件");
    assert!(!t.core.is_service_running());
}

#[test]
fn set_service_running_only_acts_when_state_differs() {
    let mut t = TestCore::new(None);

    // 已停止时请求停止：不动作
    t.core.set_service_running(false);
    assert!(t.take_events().is_empty());
    assert!(!t.core.is_service_running());

    t.core.set_service_running(true);
    assert!(t.core.is_service_running());
    assert_eq!(t.take_events(), start_sequence());

    // 运行中时请求启动：不动作，也不把服务当作重启
    t.core.set_service_running(true);
    assert!(t.take_events().is_empty());
    assert!(t.core.is_service_running());

    t.core.set_service_running(false);
    assert!(!t.core.is_service_running());
    assert_eq!(t.take_events(), stop_sequence());
}

#[test]
fn toggle_service_flips_state_on_each_call() {
    let mut t = TestCore::new(None);

    t.core.toggle_service();
    assert!(t.core.is_service_running());
    assert_eq!(t.take_events(), start_sequence());

    t.core.toggle_service();
    assert!(!t.core.is_service_running());
    assert_eq!(t.take_events(), stop_sequence());
}

#[test]
fn start_service_while_running_restarts_instead_of_failing() {
    let mut t = TestCore::new(None);
    t.core.start_service().expect("未运行时应能启动");
    t.take_events();

    // 托盘与前端都可能在运行中再次请求启动：按重启处理，不对外报“已在运行”
    t.core.start_service().expect("运行中再次启动应按重启处理");
    assert!(t.core.is_service_running());
    assert_eq!(t.take_events(), start_sequence());

    t.core.stop_service().expect("重启后的服务应能停止");
    assert!(!t.core.is_service_running());
}
