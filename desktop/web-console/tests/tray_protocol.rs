//! 宿主 JSON Lines 协议：父消息序列化、宿主消息解码、64 KiB 边界与换行转义。
//! 协议类型是私有的，这里全部经 `TrayHost` 与假宿主的真实 stdin/stdout 交互验证。

mod common;

use std::path::PathBuf;
use std::time::Duration;

use ble_notification_sync_web::tray_host::{TrayHostError, TrayHostEvent, TrayNotification};
use ble_notification_sync_web::tray_menu::TrayMenuId;
use serde_json::Value;

use common::{
    fast_timing, recv_event, start_fake, wait_for_received, wait_for_stopped, TestDir,
    EVENT_TIMEOUT,
};

fn notification(title: &str, body: &str) -> TrayNotification {
    TrayNotification {
        title: title.to_string(),
        body: body.to_string(),
        icon: None,
        expire_after: None,
    }
}

/// 让 JSON 行内容（不含结尾换行）恰好达到 `target` 字节的正文长度。
/// 按 JSON 键序无关的长度计算：把额外字节全部放进纯 ASCII 正文。
fn body_for_line_len(id: &str, target: usize) -> String {
    let base = serde_json::to_string(&serde_json::json!({
        "type": "notify",
        "id": id,
        "title": "a",
        "body": "a",
    }))
    .unwrap()
    .len();
    assert!(
        target > base,
        "目标长度 {:?} 小于最小消息长度 {}",
        target,
        base
    );
    let mut body = String::with_capacity(target - base + 1);
    body.push('a');
    for _ in 0..target - base {
        body.push('a');
    }
    body
}

#[tokio::test]
async fn parent_messages_serialize_to_expected_json_lines() {
    let dir = TestDir::new("protocol-serialize");
    let host = start_fake(&dir, fast_timing()).await;

    let mut with_icon = notification("标题", "正文");
    with_icon.icon = Some(PathBuf::from("/tmp/icon.png"));
    host.notify(with_icon).await.expect("带图标通知应成功");

    host.set_checked(TrayMenuId::Silent, true)
        .await
        .expect("勾选回写应成功");

    host.shutdown().await;
    wait_for_stopped(&dir, 1, EVENT_TIMEOUT).await;

    let lines = dir.received_lines(1);
    assert_eq!(
        lines,
        vec![
            r#"{"type":"notify","id":"notify-1","title":"标题","body":"正文","icon":"/tmp/icon.png"}"#,
            r#"{"type":"update","id":"silent","checked":true}"#,
            r#"{"type":"shutdown"}"#,
        ]
    );
}

#[tokio::test]
async fn notify_without_icon_omits_field_and_requests_get_increasing_ids() {
    let dir = TestDir::new("protocol-omit-icon");
    let host = start_fake(&dir, fast_timing()).await;

    host.notify(notification("T", "B")).await.unwrap();
    host.notify(notification("T2", "B2")).await.unwrap();
    host.shutdown().await;
    wait_for_stopped(&dir, 1, EVENT_TIMEOUT).await;

    let lines = dir.received_lines(1);
    assert_eq!(
        lines[0],
        r#"{"type":"notify","id":"notify-1","title":"T","body":"B"}"#
    );
    assert_eq!(
        lines[1],
        r#"{"type":"notify","id":"notify-2","title":"T2","body":"B2"}"#
    );
    assert!(!lines[0].contains("icon"));
}

#[tokio::test]
async fn message_size_limit_accepts_65536_and_rejects_65537() {
    let dir = TestDir::new("protocol-size-limit");
    let mut timing = fast_timing();
    timing.request_timeout = Duration::from_secs(2);
    let host = start_fake(&dir, timing).await;

    // 首次请求 id 固定为 notify-1；65 KiB 以内最大允许 65536 字节
    let at_limit = body_for_line_len("notify-1", 65536);
    host.notify(TrayNotification {
        title: "a".to_string(),
        body: at_limit.clone(),
        icon: None,
        expire_after: None,
    })
    .await
    .expect("恰好 65536 字节的消息应被接受");

    let lines = wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;
    assert_eq!(lines[0].len(), 65536);
    let value: Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(value["title"], "a");
    assert_eq!(value["body"].as_str().unwrap().len(), at_limit.len());

    // 下一条请求 id 为 notify-2，同样 8 字节，重建恰好超限 1 字节的正文
    let over_limit = body_for_line_len("notify-2", 65537);
    let result = host
        .notify(TrayNotification {
            title: "a".to_string(),
            body: over_limit,
            icon: None,
            expire_after: None,
        })
        .await;
    let error = match result {
        Err(error) => error,
        Ok(()) => panic!("65537 字节的消息应在发送前被拒绝"),
    };
    match &error {
        TrayHostError::MessageTooLarge { bytes } => assert_eq!(*bytes, 65537),
        other => panic!("期望 MessageTooLarge，实际 {:?}", other),
    }
    let text = error.to_string();
    assert!(text.contains("65537"), "{}", text);
    assert!(text.contains("65536"), "{}", text);

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(dir.received_lines(1).len(), 1, "超限消息不应写入宿主 stdin");

    // 连接不受影响，后续合法消息照常收发
    host.notify(notification("后续", "消息")).await.unwrap();
    assert_eq!(
        dir.received_lines(1)[1],
        r#"{"type":"notify","id":"notify-3","title":"后续","body":"消息"}"#
    );
    host.shutdown().await;
}

#[tokio::test]
async fn newline_in_title_and_body_is_escaped_without_splitting_messages() {
    let dir = TestDir::new("protocol-newline");
    let host = start_fake(&dir, fast_timing()).await;

    host.notify(notification("第一行\n第二行\r第三行", "正文\n尾"))
        .await
        .unwrap();
    host.set_checked(TrayMenuId::Autostart, true).await.unwrap();
    host.shutdown().await;
    wait_for_stopped(&dir, 1, EVENT_TIMEOUT).await;

    let lines = dir.received_lines(1);
    assert_eq!(lines.len(), 3, "含换行的文本不应拆成多条消息: {:?}", lines);
    let raw = &lines[0];
    assert!(raw.contains("\\n"), "换行应以转义形式出现: {}", raw);
    assert!(raw.contains("\\r"), "回车应以转义形式出现: {}", raw);
    assert!(!raw.contains('\n') && !raw.contains('\r'));
    let value: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(value["title"], "第一行\n第二行\r第三行");
    assert_eq!(value["body"], "正文\n尾");
    assert_eq!(
        lines[1],
        r#"{"type":"update","id":"autostart","checked":true}"#
    );
}

#[tokio::test]
async fn click_events_decode_checked_optional_and_ignore_unregistered_ids() {
    let dir = TestDir::new("protocol-click");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();

    dir.control("@1 click autostart true");
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::MenuClick {
            id: TrayMenuId::Autostart,
            checked: Some(true),
        } => {}
        other => panic!("期望 autostart 勾选点击，实际 {:?}", other),
    }

    dir.control("@1 click silent false");
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::MenuClick {
            id: TrayMenuId::Silent,
            checked: Some(false),
        } => {}
        other => panic!("期望 silent 取消勾选点击，实际 {:?}", other),
    }

    dir.control("@1 click quit");
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::MenuClick {
            id: TrayMenuId::Quit,
            checked: None,
        } => {}
        other => panic!("普通动作项点击不应带 checked，实际 {:?}", other),
    }

    // 未登记的 id 不产生 MenuClick，只记录说明
    dir.control("@1 click not_registered true");
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::HostLog(line) => {
            assert!(line.contains("忽略未登记的托盘菜单点击"), "{}", line);
            assert!(line.contains("not_registered"), "{}", line);
        }
        other => panic!("期望未登记点击的 HostLog，实际 {:?}", other),
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    host.shutdown().await;
}

#[tokio::test]
async fn setlocale_ack_does_not_complete_a_pending_request() {
    let dir = TestDir::new("protocol-setlocale-ack");
    dir.control("@1 no_ack");
    let mut timing = fast_timing();
    timing.request_timeout = Duration::from_secs(2);
    let host = start_fake(&dir, timing).await;

    let request_host = host.clone();
    let request =
        tokio::spawn(async move { request_host.notify(notification("标题", "正文")).await });
    wait_for_received(&dir, 1, 1, EVENT_TIMEOUT).await;

    // setLocale 的回执与当前请求 id 相同，但不应命中通知请求
    dir.control(r#"@1 stdout_raw {"type":"ack","ref":"setLocale","id":"notify-1"}"#);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!request.is_finished(), "setLocale 回执不应了结通知请求");

    dir.control(r#"@1 stdout_raw {"type":"ack","ref":"notify","id":"notify-1"}"#);
    let result = tokio::time::timeout(EVENT_TIMEOUT, request)
        .await
        .expect("等待请求完成超时")
        .expect("请求任务失败");
    assert!(result.is_ok(), "真正的 notify 回执应完成请求: {:?}", result);
    host.shutdown().await;
}

#[tokio::test]
async fn unknown_host_lines_are_reported_as_host_logs() {
    let dir = TestDir::new("protocol-unknown");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();

    dir.control("@1 stdout_raw not-json");
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::HostLog(line) => {
            assert!(line.contains("无法识别宿主消息"), "{}", line);
            assert!(line.contains("not-json"), "{}", line);
        }
        other => panic!("期望无法识别消息的 HostLog，实际 {:?}", other),
    }

    dir.control(r#"@1 stdout_raw {"type":"mystery"}"#);
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::HostLog(line) => {
            assert!(line.contains("无法识别宿主消息"), "{}", line);
            assert!(line.contains("mystery"), "{}", line);
        }
        other => panic!("期望未知类型消息的 HostLog，实际 {:?}", other),
    }
    host.shutdown().await;
}

#[tokio::test]
async fn error_messages_decode_code_message_and_fatal_flag() {
    let dir = TestDir::new("protocol-error");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();

    dir.control("@1 error INVALID_JSON false 忽略非法消息");
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::HostError {
            code,
            message,
            fatal,
        } => {
            assert_eq!(code, "INVALID_JSON");
            assert_eq!(message, "忽略非法消息");
            assert!(!fatal);
        }
        other => panic!("期望非致命错误事件，实际 {:?}", other),
    }

    dir.control("@1 error RESOURCE_NOT_FOUND false 图标文件不存在");
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::HostError {
            code,
            message,
            fatal,
        } => {
            assert_eq!(code, "RESOURCE_NOT_FOUND");
            assert_eq!(message, "图标文件不存在");
            assert!(!fatal);
        }
        other => panic!("期望图标错误事件，实际 {:?}", other),
    }
    assert!(host.is_ready(), "非致命错误不应影响连接");
    host.shutdown().await;
}

#[tokio::test]
async fn stderr_lines_are_forwarded_one_host_log_per_line() {
    let dir = TestDir::new("protocol-stderr");
    let host = start_fake(&dir, fast_timing()).await;
    let mut rx = host.subscribe();

    dir.control("@1 stderr 诊断一");
    dir.control("@1 stderr 诊断为二");
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::HostLog(line) => assert_eq!(line, "诊断一"),
        other => panic!("期望 stderr 第一行，实际 {:?}", other),
    }
    match recv_event(&mut rx, EVENT_TIMEOUT).await {
        TrayHostEvent::HostLog(line) => assert_eq!(line, "诊断为二"),
        other => panic!("期望 stderr 第二行，实际 {:?}", other),
    }
    host.shutdown().await;
}

#[tokio::test]
async fn notify_expire_after_serializes_as_camel_case_field() {
    let dir = TestDir::new("protocol-expire-after");
    let host = start_fake(&dir, fast_timing()).await;

    let mut with_expire = notification("T", "B");
    with_expire.expire_after = Some(180_000);
    host.notify(with_expire)
        .await
        .expect("带 expireAfter 的通知应成功");
    host.shutdown().await;
    wait_for_stopped(&dir, 1, EVENT_TIMEOUT).await;

    assert_eq!(
        dir.received_lines(1)[0],
        r#"{"type":"notify","id":"notify-1","title":"T","body":"B","expireAfter":180000}"#
    );
}
