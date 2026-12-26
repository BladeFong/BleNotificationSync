//! `TrayHostNotifier`：经宿主弹出通知，并把过程日志写回核心事件总线。

mod common;

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use ble_notification_core::{CoreEvent, EventBus, Notifier, NotifyLog};
use ble_notification_sync_web::notify::{TrayHostNotifier, NOTIFY_EXPIRE_AFTER_MS};
use serde_json::Value;
use tokio::runtime::Handle;

use common::{fast_timing, start_fake, wait_for_received, IsolatedHome, TestDir, EVENT_TIMEOUT};

async fn next_log(rx: &mut tokio::sync::broadcast::Receiver<CoreEvent>) -> String {
    loop {
        match tokio::time::timeout(EVENT_TIMEOUT, rx.recv()).await {
            Ok(Ok(CoreEvent::Log(message))) => return message,
            Ok(Ok(other)) => panic!("期望日志事件，实际 {:?}", other),
            Ok(Err(error)) => panic!("事件总线已关闭: {}", error),
            Err(_) => panic!("等待通知日志超时"),
        }
    }
}

#[tokio::test]
async fn notifier_sends_notify_and_logs_success() {
    let dir = TestDir::new("notifier-ok");
    let host = start_fake(&dir, fast_timing()).await;
    let bus = EventBus::new(16);
    let mut rx = bus.subscribe();
    let notifier = TrayHostNotifier::new(host.clone(), Handle::current());

    notifier.send(
        NotifyLog::new(bus.clone()),
        "同步完成",
        "已同步 3 条通知",
        None,
    );

    let message = next_log(&mut rx).await;
    assert_eq!(message, "通知已发送: 同步完成 - 已同步 3 条通知");

    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    let value: Value = serde_json::from_str(&lines[0]).expect("宿主应收到 JSON 行");
    assert_eq!(value["type"], "notify");
    assert_eq!(value["title"], "同步完成");
    assert_eq!(value["body"], "已同步 3 条通知");
    assert!(
        value.get("icon").is_none(),
        "未提供 package 时不应带 icon 字段"
    );
    assert_eq!(
        value["expireAfter"], NOTIFY_EXPIRE_AFTER_MS,
        "通知应携带操作中心停留时长 expireAfter"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn notifier_passes_absolute_icon_path_for_known_package() {
    let env = IsolatedHome::acquire("notifier-icon");
    let package = "com.example.app";
    fs::create_dir_all(env.icons_dir()).expect("创建隔离图标目录失败");
    let icon_path = env.icons_dir().join(format!("{}.png", package));
    fs::write(&icon_path, b"fake-png").expect("写入隔离图标失败");
    let expected = PathBuf::from(&icon_path);
    assert!(expected.is_absolute());

    let dir = TestDir::new("notifier-icon");
    let host = start_fake(&dir, fast_timing()).await;
    let bus = EventBus::new(16);
    let mut rx = bus.subscribe();
    let notifier = TrayHostNotifier::new(host.clone(), Handle::current());

    notifier.send(NotifyLog::new(bus.clone()), "标题", "正文", Some(package));

    let message = next_log(&mut rx).await;
    assert_eq!(message, "通知已发送: 标题 - 正文");

    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    let value: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(
        value["icon"].as_str().map(PathBuf::from),
        Some(expected),
        "宿主收到的通知应携带图标绝对路径"
    );
    host.shutdown().await;
}

#[tokio::test]
async fn notifier_omits_icon_for_package_without_cached_icon() {
    let _env = IsolatedHome::acquire("notifier-no-icon");
    let dir = TestDir::new("notifier-no-icon");
    let host = start_fake(&dir, fast_timing()).await;
    let bus = EventBus::new(16);
    let mut rx = bus.subscribe();
    let notifier = TrayHostNotifier::new(host.clone(), Handle::current());

    notifier.send(
        NotifyLog::new(bus.clone()),
        "标题",
        "正文",
        Some("com.example.missing"),
    );

    assert_eq!(next_log(&mut rx).await, "通知已发送: 标题 - 正文");
    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    let value: Value = serde_json::from_str(&lines[0]).unwrap();
    assert!(value.get("icon").is_none(), "缓存中无图标时不应带 icon");
    host.shutdown().await;
}

#[tokio::test]
async fn notifier_logs_failure_reason_when_host_unavailable() {
    let dir = TestDir::new("notifier-unavailable");
    let host = start_fake(&dir, fast_timing()).await;
    host.shutdown().await;

    let bus = EventBus::new(16);
    let mut rx = bus.subscribe();
    let notifier = TrayHostNotifier::new(host.clone(), Handle::current());
    notifier.send(NotifyLog::new(bus.clone()), "标题", "正文", None);

    let message = next_log(&mut rx).await;
    assert_eq!(message, "通知发送失败: 托盘宿主已停止");
    let lines = dir.received_lines(1);
    assert_eq!(lines.len(), 1, "停止后只应收到 shutdown，不应再收到通知");
    assert_eq!(lines[0], r#"{"type":"shutdown"}"#);
}

#[tokio::test]
async fn notifier_logs_validation_failure_without_contacting_host() {
    let dir = TestDir::new("notifier-blank");
    let host = start_fake(&dir, fast_timing()).await;
    let bus = EventBus::new(16);
    let mut rx = bus.subscribe();
    let notifier = TrayHostNotifier::new(host.clone(), Handle::current());

    notifier.send(NotifyLog::new(bus.clone()), "   ", "正文", None);

    assert_eq!(
        next_log(&mut rx).await,
        "通知发送失败: 通知的标题与正文不能是空白"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        dir.received_lines(1).is_empty(),
        "本地校验失败不应向宿主写入消息"
    );
    host.shutdown().await;
}
